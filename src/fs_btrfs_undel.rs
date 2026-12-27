//! Deleted file recovery for btrfs. Read only: the volume is never written.
//!
//! btrfs never overwrites a tree block or a file extent in place (copy on
//! write), so what a deletion removes from the current trees is often still
//! on disk, in three places:
//!
//! - **snapshots**: a snapshot made before the deletion still holds the
//!   file; its extents are still allocated, so the content is as it was;
//! - **older trees**: the four backup roots of the superblock name the root
//!   tree of the last commits; walking them (every block checked by its
//!   checksum, its address and the generation its parent expects) shows the
//!   files that existed then;
//! - **leftover leaves**: metadata blocks no tree owns any more can still
//!   hold the inode, name and extent records of a file; every leaf found is
//!   checked by header and checksum.
//!
//! Every file is *judged* extent by extent (see `judge`): an extent still
//! allocated as it was is intact, one another allocation took is lost, and
//! one in free space is believed only where checksums confirm the bytes.
//! Recoverable means every byte is proven; anything that could have changed
//! and cannot be checked is partial; nothing readable is metadata only.

#[path = "fs_btrfs_undel_judge.rs"]
mod judge;
#[path = "fs_btrfs_undel_tree.rs"]
mod tree;

use crate::fs_btrfs::leaf_data;
use crate::disk::lax::le64;
use super::*;
use crate::undel_core::NOTE_INCOMPLETE;
use crate::undel_core::{
    Candidate, Kind, Native, Origin, Phase, Progress, Scan, State, Step, Undelete, WriteReport, NOTE_DATA_UNCHECKED, NOTE_LEAF_ONLY,
};
use judge::{Judge, Payload, Piece, SumIndex};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use tree::{Body, Ext, InodeInfo, Root, Walk, KEY_DIR_ITEM, KEY_INODE_EXTREF, KEY_INODE_REF};

/// The checksum tree.
const T_CSUM: u64 = CSUM_TREE_OBJECTID;
/// Most candidates one search keeps.
const MAX_CANDIDATES: usize = 250_000;
/// Most file extent items one search keeps.
const MAX_EXTENTS: usize = 4_000_000;
/// Most bytes of checksums kept from leftover leaves.
const MAX_SUM_BYTES: usize = 256 << 20;
/// Bytes of free metadata read at a time.
const SEGMENT: u64 = 4 << 20;
use crate::fs_btrfs::layout::BG_METADATA;
/// Backup roots are the last commits; trees above this many subvolumes are
/// not all walked.
const MAX_SUBVOLUMES: usize = 4096;

impl Undelete for BtrfsFs {
    fn undelete_scan(&self, progress: Progress<'_>) -> Result<Scan> {
        Scanner::new(self, progress).run()
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        let Some(p) = c.content::<Payload>("btrfs")? else {
            return Ok(WriteReport::default());
        };
        self.write_payload(p, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "snapshots, older tree roots of the superblock and leftover metadata leaves; data checked by allocation and checksums"
    }
}

/// The inodes of a live tree and the blocks it is made of.
struct Live {
    root: Root,
    /// (inode, generation), in inode order.
    inodes: Vec<(u64, u64)>,
    nodes: HashSet<(u64, u64)>,
}

impl Live {
    fn has(&self, ino: u64, gn: u64) -> bool {
        self.inodes.binary_search_by_key(&ino, |x| x.0).is_ok_and(|i| self.inodes[i].1 == gn)
    }
}

/// What is known of one inode while the items of a tree go by.
#[derive(Default)]
struct Rec {
    info: Option<InodeInfo>,
    names: Vec<(u64, Vec<u8>)>,
    exts: BTreeMap<u64, Ext>,
}

/// The inodes found in one tree (or in the leftover leaves of one tree).
struct Recs<'a> {
    map: HashMap<u64, Rec>,
    /// Inodes that are not deleted (they exist now, or are not inherited).
    rejected: HashSet<u64>,
    live: Option<&'a Live>,
    /// Only inodes made no later than this generation count.
    inherited: Option<u64>,
    /// Items come from unordered leaves: names also from folder entries.
    remnant: bool,
    extents: usize,
}

impl<'a> Recs<'a> {
    fn new(live: Option<&'a Live>, inherited: Option<u64>, remnant: bool) -> Recs<'a> {
        Recs { map: HashMap::new(), rejected: HashSet::new(), live, inherited, remnant, extents: 0 }
    }

    fn feed(&mut self, k: &DiskKey, d: &[u8]) {
        if self.rejected.contains(&k.objectid) {
            return;
        }
        match k.typ {
            KEY_INODE_ITEM => {
                let Some(info) = tree::parse_inode(d) else {
                    return;
                };
                let dead = self.live.is_some_and(|l| l.has(k.objectid, info.gn))
                    || self.inherited.is_some_and(|g| info.gn > g);
                if dead {
                    self.rejected.insert(k.objectid);
                    self.map.remove(&k.objectid);
                    return;
                }
                if self.map.len() >= MAX_CANDIDATES && (!self.remnant || !self.map.contains_key(&k.objectid)) {
                    return;
                }
                let rec = self.map.entry(k.objectid).or_default();
                if rec.info.is_none_or(|old| (info.nlink > 0, info.transid, info.size) > (old.nlink > 0, old.transid, old.size)) {
                    rec.info = Some(info);
                }
            }
            KEY_INODE_REF => {
                if let Some(rec) = self.entry(k.objectid) {
                    rec.names.extend(tree::inode_refs(k.offset, d));
                }
            }
            KEY_INODE_EXTREF => {
                if let Some(rec) = self.entry(k.objectid) {
                    rec.names.extend(tree::inode_extrefs(d));
                }
            }
            KEY_DIR_INDEX if self.remnant => {
                for (child, name) in tree::dir_names(d) {
                    if let Some(rec) = self.entry(child) {
                        rec.names.push((k.objectid, name));
                    }
                }
            }
            KEY_EXTENT_DATA => {
                if self.extents >= MAX_EXTENTS {
                    return;
                }
                let Some(e) = tree::parse_extent(k.offset, d) else {
                    return;
                };
                let Some(rec) = self.entry(k.objectid) else {
                    return;
                };
                let fresh = !rec.exts.contains_key(&k.offset);
                if fresh || rec.exts.get(&k.offset).is_some_and(|old| old.gn < e.gn) {
                    rec.exts.insert(k.offset, e);
                }
                if fresh {
                    self.extents += 1;
                }
            }
            _ => {}
        }
    }

    /// The record of `ino`; in an ordered walk only inodes whose item was
    /// seen first have one.
    fn entry(&mut self, ino: u64) -> Option<&mut Rec> {
        if self.remnant {
            if self.map.len() >= MAX_CANDIDATES && !self.map.contains_key(&ino) {
                return None;
            }
            Some(self.map.entry(ino).or_default())
        } else {
            self.map.get_mut(&ino)
        }
    }
}

/// One deleted file or folder, judged, before it gets its place in the list.
struct Cand {
    family: u64,
    ino: u64,
    gn: u64,
    origin: Origin,
    kind: Kind,
    name: Option<Vec<u8>>,
    dir: Option<String>,
    parent: Option<(u64, u64, u64)>,
    info: InodeInfo,
    payload: Payload,
    state: State,
    confidence: u8,
    notes: u32,
    blocks_total: u64,
    blocks_lost: u64,
}

/// Where the items of a source tree come from.
struct Source {
    origin: Origin,
    /// The tree the files were deleted from.
    family: u64,
    /// Where the live version of that tree is, when there is one.
    live_root: Option<Root>,
    judge: Arc<Judge>,
    remnant: bool,
    stats: tree::Stats,
}

struct Scanner<'a> {
    fs: &'a BtrfsFs,
    progress: Progress<'a>,
    warnings: Vec<String>,
    cancelled: bool,
    subs: Vec<tree::RootInfo>,
    lives: HashMap<u64, Option<Rc<Live>>>,
    cands: Vec<Cand>,
    judge: Judge,
}

/// What the sweep of the leftover leaves gathers.
#[derive(Default)]
struct Sweep<'a> {
    recs: HashMap<u64, Recs<'a>>,
    index: SumIndex,
    sum_bytes: usize,
    /// There were more checksums than are kept.
    limited: bool,
}

impl Sweep<'_> {
    /// Takes what a block holds, when it is a leaf of files or checksums.
    fn leaf(&mut self, fs: &BtrfsFs, csum: data::Csum, here: &[u8]) {
        let sector = u64::from(fs.sector_size.max(512));
        let h = tree::header(here);
        if h.gn > fs.generation || h.nritems > (here.len() - BtrfsFs::HEADER_ITEMS) / 25 || !csum.matches(here, &here[32..]) {
            return;
        }
        let is_fs = h.owner == FS_TREE_OBJECTID || (FIRST_FREE_OBJECTID..=u64::MAX - 256).contains(&h.owner);
        if !is_fs && h.owner != T_CSUM {
            return;
        }
        for i in 0..h.nritems {
            let o = BtrfsFs::HEADER_ITEMS + i * 25;
            let key = DiskKey::parse(here, o);
            let Some(d) = leaf_data(here, i) else {
                continue;
            };
            if h.owner == T_CSUM {
                if key.objectid == EXTENT_CSUM_OBJECTID && key.typ == KEY_EXTENT_CSUM && self.sum_bytes < MAX_SUM_BYTES {
                    self.sum_bytes += d.len();
                    self.index.push(key.offset, h.gn, d, sector, csum.size());
                } else if self.sum_bytes >= MAX_SUM_BYTES {
                    self.limited = true;
                }
            } else {
                self.recs.entry(h.owner).or_insert_with(|| Recs::new(None, None, true)).feed(&key, d);
            }
        }
    }
}

/// The metadata chunks to sweep: (logical start, length). A damaged chunk can
/// claim any length; no more is swept than the devices hold.
fn metadata_spans(fs: &BtrfsFs) -> Vec<(u64, u64)> {
    let mut left = fs.devices.iter().fold(0u64, |a, d| a.saturating_add(d.src.size().unwrap_or(0)));
    fs.chunks
        .iter()
        .filter(|c| c.type_bits & BG_METADATA != 0)
        .map(|c| {
            let len = c.len.min(left);
            left -= len;
            (c.logical, len)
        })
        .collect()
}

impl<'a> Scanner<'a> {
    fn new(fs: &'a BtrfsFs, progress: Progress<'a>) -> Scanner<'a> {
        Scanner {
            fs,
            progress,
            warnings: Vec::new(),
            cancelled: false,
            subs: Vec::new(),
            lives: HashMap::new(),
            cands: Vec::new(),
            judge: Judge::default(),
        }
    }

    fn say(&mut self, phase: Phase) {
        if !(self.progress)(Step::Phase(phase)) {
            self.cancelled = true;
        }
    }

    /// Walks a tree, telling the progress after each block.
    fn walk(&mut self, root: Root, skip: Option<&HashSet<(u64, u64)>>, record: Option<&mut HashSet<(u64, u64)>>, visit: &mut dyn FnMut(&DiskKey, &[u8], u64)) -> tree::Stats {
        let step = u64::from(self.fs.node_size);
        let progress = &mut *self.progress;
        let mut stopped = false;
        let mut tick = || {
            progress(Step::Total(step));
            let go = progress(Step::Done(step));
            stopped |= !go;
            go
        };
        let mut w = Walk::new(&mut tick);
        w.skip = skip;
        w.record = record;
        self.fs.walk_from(root, &mut w, visit);
        let stats = std::mem::take(&mut w.stats);
        drop(w);
        self.cancelled |= stopped;
        stats
    }

    fn run(mut self) -> Result<Scan> {
        let fs = self.fs;
        self.say(Phase::Live);
        let (items, stats) = fs.items_in(Root { bytenr: fs.root, level: fs.root_level, gn: None }, (0, 0, 0), (u64::MAX, u8::MAX, u64::MAX));
        if stats.bad > 0 {
            return Err(FsError::Corrupt("btrfs: the root tree cannot be read".into()));
        }
        self.subs = tree::subvolumes(&items);
        self.subs.truncate(MAX_SUBVOLUMES);
        let default = items
            .iter()
            .filter(|(k, _)| k.objectid == 6 && k.typ == KEY_DIR_ITEM)
            .find_map(|(_, d)| default_target(d))
            .unwrap_or(FS_TREE_OBJECTID);
        self.judge.extent = fs.current_root(tree::EXTENT_TREE_OBJECTID);
        self.judge.csum = fs.current_root(T_CSUM);
        let backups = fs.backup_roots();
        self.judge.old_csums = backups.iter().filter(|b| b.tree.bytenr != fs.root).filter_map(|b| b.csum).collect();
        let mut seen = HashSet::new();
        self.judge.old_csums.retain(|r| seen.insert(r.bytenr));

        if !self.cancelled {
            self.snapshots(default);
        }
        if !self.cancelled {
            self.older_trees(&backups);
        }
        if !self.cancelled {
            self.leftovers();
        }
        self.say(Phase::Names);
        let candidates = self.finish();
        Ok(Scan { candidates, warnings: self.warnings, journal: None, cancelled: self.cancelled })
    }

    /// The live tree `id`, read once.
    fn live(&mut self, id: u64) -> Option<Rc<Live>> {
        if let Some(l) = self.lives.get(&id) {
            return l.clone();
        }
        let root = self.subs.iter().find(|s| s.tree == id).map(|s| s.root);
        let live = root.map(|root| {
            let mut inodes = Vec::new();
            let mut nodes = HashSet::new();
            let stats = self.walk(root, None, Some(&mut nodes), &mut |k, d, _| {
                if k.typ == KEY_INODE_ITEM && d.len() >= 16 {
                    inodes.push((k.objectid, le64(d, 0)));
                }
            });
            if stats.bad > 0 {
                self.warnings.push("a tree of the volume has blocks that cannot be read; files may be listed that still exist".into());
            }
            Rc::new(Live { root, inodes, nodes })
        });
        self.lives.insert(id, live.clone());
        live
    }

    /// Snapshots: subvolumes made from another one, whose inherited files
    /// are gone from the one they came from.
    fn snapshots(&mut self, default: u64) {
        self.say(Phase::Snapshots);
        let subs = self.subs.clone();
        for x in &subs {
            if x.tree == default || x.refs == 0 || x.otransid == 0 || self.cancelled {
                continue;
            }
            let zero = [0u8; 16];
            let parent = (x.parent_uuid != zero)
                .then(|| subs.iter().find(|s| s.uuid == x.parent_uuid && s.tree != x.tree).map(|s| s.tree))
                .flatten()
                .unwrap_or(default);
            let Some(cmp) = self.live(parent) else {
                continue;
            };
            let mut recs = Recs::new(Some(&cmp), Some(x.otransid), false);
            let stats = self.walk(x.root, Some(&cmp.nodes), None, &mut |k, d, _| {
                recs.feed(k, d);
            });
            if recs.map.is_empty() {
                continue;
            }
            let src = Source {
                origin: Origin::Snapshot,
                family: parent,
                live_root: Some(cmp.root),
                judge: Arc::new(Judge { live: true, ..self.judge_copy() }),
                remnant: false,
                stats,
            };
            self.collect(&recs, &src);
        }
    }

    fn judge_copy(&self) -> Judge {
        Judge {
            extent: self.judge.extent,
            csum: self.judge.csum,
            old_csums: self.judge.old_csums.clone(),
            index: None,
            live: false,
        }
    }

    /// Older trees: the root tree of every backup root, and in it the
    /// subvolumes that differ from the current ones.
    fn older_trees(&mut self, backups: &[tree::Backup]) {
        self.say(Phase::Older);
        let fs = self.fs;
        let mut seen: HashSet<(u64, u64)> = HashSet::new();
        for b in backups.iter().filter(|b| b.tree.bytenr != fs.root) {
            if self.cancelled {
                return;
            }
            let (items, stats) = fs.items_in(b.tree, (0, 0, 0), (u64::MAX, u8::MAX, u64::MAX));
            if stats.bad > 0 {
                continue;
            }
            for sub in tree::subvolumes(&items).into_iter().take(MAX_SUBVOLUMES) {
                if sub.refs == 0 || self.cancelled || !seen.insert((sub.tree, sub.root.bytenr)) {
                    continue;
                }
                let now = self.subs.iter().find(|s| s.tree == sub.tree).map(|s| s.root.bytenr);
                if now == Some(sub.root.bytenr) {
                    continue;
                }
                let cmp = self.live(sub.tree);
                let mut recs = Recs::new(cmp.as_deref(), None, false);
                let stats = self.walk(sub.root, cmp.as_ref().map(|c| &c.nodes), None, &mut |k, d, _| {
                    recs.feed(k, d);
                });
                if recs.map.is_empty() {
                    continue;
                }
                let src = Source {
                    origin: Origin::OldTree,
                    family: sub.tree,
                    live_root: cmp.as_ref().map(|c| c.root),
                    judge: Arc::new(self.judge_copy()),
                    remnant: false,
                    stats,
                };
                self.collect(&recs, &src);
            }
        }
    }

    /// Leftover leaves in metadata space no tree owns.
    fn leftovers(&mut self) {
        self.say(Phase::Slack);
        let fs = self.fs;
        let (Some(csum), Some(fsid)) = (fs.csum, fs.node_fsid()) else {
            return;
        };
        let owned = self.owned_metadata();
        let (node, sector) = (u64::from(fs.node_size), u64::from(fs.sector_size.max(512)));
        let mut sweep = Sweep::default();
        let spans = metadata_spans(fs);
        let total: u64 = spans.iter().map(|s| s.1).sum();
        let _ = (self.progress)(Step::Total(total));
        'chunks: for (start, span) in spans {
            let mut at = 0u64;
            while at < span {
                if !(self.progress)(Step::Done(SEGMENT.min(span - at))) {
                    self.cancelled = true;
                    break 'chunks;
                }
                let want = (SEGMENT + node).min(span - at) as usize;
                let mut buf = vec![0u8; want];
                let step_end = SEGMENT.min(span - at);
                if fs.read_logical(start + at, &mut buf).is_err() {
                    at += SEGMENT;
                    continue;
                }
                let mut p = 0u64;
                while p < step_end && p + node <= want as u64 {
                    let logical = start + at + p;
                    let here = &buf[p as usize..(p + node) as usize];
                    p += sector;
                    if le64(here, 0x30) != logical
                        || here[0x20..0x30] != fsid[..]
                        || here[0x64] != 0
                        || owned.as_ref().is_some_and(|o| o.contains(&logical))
                    {
                        continue;
                    }
                    sweep.leaf(fs, csum, here);
                }
                at += SEGMENT;
            }
        }
        let Sweep { mut recs, mut index, limited, .. } = sweep;
        if limited {
            self.warnings.push("leftover checksums were found in more space than was read; some data cannot be checked".into());
        }
        index.sort();
        let judge = Arc::new(Judge { index: Some(Arc::new(index)), ..self.judge_copy() });
        let mut owners: Vec<u64> = recs.keys().copied().collect();
        owners.sort_unstable();
        self.say(Phase::Names);
        for owner in owners {
            let Some(mut r) = recs.remove(&owner) else {
                continue;
            };
            let live_root = fs.current_root(owner);
            r.map.retain(|ino, rec| {
                rec.info.is_some_and(|i| {
                    !live_root.is_some_and(|root| fs.inode_is_live(root, *ino, i.gn))
                })
            });
            if r.map.is_empty() {
                continue;
            }
            let src = Source {
                origin: Origin::FreeSpace,
                family: owner,
                live_root,
                judge: judge.clone(),
                remnant: true,
                stats: tree::Stats::default(),
            };
            self.collect(&r, &src);
        }
    }

    /// The blocks the extent tree says are in use, when it can be read whole.
    fn owned_metadata(&mut self) -> Option<HashSet<u64>> {
        let root = self.judge.extent?;
        let mut set = HashSet::new();
        let stats = self.walk(root, None, None, &mut |k, d, _| {
            if k.typ == tree::KEY_METADATA_ITEM || (k.typ == tree::KEY_EXTENT_ITEM && d.len() >= 24 && le64(d, 16) & 2 != 0) {
                set.insert(k.objectid);
            }
        });
        (stats.bad == 0).then_some(set)
    }

    /// Turns the inodes found in one tree into judged candidates.
    fn collect(&mut self, recs: &Recs<'_>, src: &Source) {
        let fs = self.fs;
        let mut dirs: Dirs = HashMap::new();
        for (ino, rec) in &recs.map {
            if let Some(i) = rec.info.filter(|i| i.mode & 0xF000 == 0x4000) {
                dirs.insert(*ino, (i.gn, rec.names.first().cloned()));
            }
        }
        let mut paths = Paths { fs, root: src.live_root, dirs: &dirs, cache: HashMap::new() };
        let mut inos: Vec<u64> = recs.map.keys().copied().collect();
        inos.sort_unstable();
        for ino in inos {
            if self.cands.len() >= MAX_CANDIDATES {
                self.warnings.push("too many deleted files were found; the list is cut".into());
                return;
            }
            let Some(rec) = recs.map.get(&ino) else {
                continue;
            };
            let Some(info) = rec.info else {
                continue;
            };
            let kind = match info.mode & 0xF000 {
                0x8000 => Kind::File,
                0x4000 => Kind::Folder,
                _ => continue,
            };
            // The name: one whose folder is itself deleted, else the first.
            let name = rec.names.iter().find(|(p, _)| dirs.contains_key(p)).or(rec.names.first()).cloned();
            let (dir, parent) = match &name {
                Some((p, _)) => (paths.dir_path(*p), dirs.get(p).map(|(g, _)| (src.family, *p, *g))),
                None => (None, None),
            };
            let incomplete = src.stats.gaps.iter().any(|&(lo, hi)| ino >= lo && ino <= hi);
            let (exts, conflict) = if src.remnant {
                // Items written after the version of the inode kept belong to another version.
                paint(rec.exts.values().filter(|e| e.gn <= info.transid).cloned().collect(), info.size)
            } else {
                (rec.exts.values().cloned().collect(), false)
            };
            let payload = Payload { size: info.size, exts, judge: src.judge.clone(), nodatacow: info.flags & tree::INODE_NODATACOW != 0 };
            let mut c = Cand {
                family: src.family,
                ino,
                gn: info.gn,
                origin: src.origin,
                kind,
                name: name.map(|(_, n)| n),
                dir,
                parent,
                info,
                payload,
                state: State::MetadataOnly,
                confidence: 0,
                notes: 0,
                blocks_total: 0,
                blocks_lost: 0,
            };
            if incomplete {
                c.notes |= NOTE_INCOMPLETE;
            }
            if conflict {
                c.notes |= NOTE_LEAF_ONLY;
            }
            if !(self.progress)(Step::Done(0)) {
                self.cancelled = true;
                return;
            }
            Self::judge_cand(fs, &mut c, src, incomplete || conflict);
            self.cands.push(c);
        }
    }

    /// Settles the state, confidence and counts of a candidate.
    fn judge_cand(fs: &BtrfsFs, c: &mut Cand, src: &Source, doubtful: bool) {
        let sector = u64::from(fs.sector_size.max(512));
        let (mut good, mut unchecked, mut lost) = (0u64, 0u64, 0u64);
        if c.kind == Kind::File {
            let p = &c.payload;
            // a size that could not be written back is not walked either
            if p.size > judge::MAX_FILE {
                lost = p.size.div_ceil(sector);
            }
            for e in p.exts.iter().filter(|_| p.size <= judge::MAX_FILE) {
                if !fs.extent_pieces(&p.judge, p, e, judge::AliveData::Skip, &mut |_, _, len, piece| {
                    match piece {
                        Piece::Good => good += len,
                        Piece::Unchecked => unchecked += len,
                        Piece::Lost => lost += len,
                        // a hole is known content: zeros
                        Piece::Hole => good += len,
                    }
                    true
                }) {
                    break;
                }
            }
        }
        // A leftover leaf cannot tell a hole from a record that is missing.
        let missing = if src.remnant && c.kind == Kind::File {
            let held: u64 = c.payload.exts.iter().map(|e| e.span().min(c.info.size.saturating_sub(e.off))).sum();
            c.info.size.saturating_sub(held)
        } else {
            0
        };
        lost += missing;
        if src.remnant {
            c.notes |= NOTE_LEAF_ONLY;
        }
        if unchecked > 0 {
            c.notes |= NOTE_DATA_UNCHECKED;
        }
        let total = good + unchecked + lost;
        c.blocks_total = c.info.size.div_ceil(sector);
        c.blocks_lost = lost.div_ceil(sector).min(c.blocks_total);
        // An inode already unlinked may have lost its extents: nothing says
        // whether an empty one was empty.
        let unlinked = c.info.nlink == 0;
        c.state = if c.kind == Kind::Folder {
            if src.remnant { State::Partial } else { State::Recoverable }
        } else {
            // A leftover record may be an earlier version of the file.
            let empty = c.info.size == 0 && !unlinked && !src.remnant;
            let damaged = lost > 0 || unchecked > 0 || doubtful || unlinked || src.remnant;
            crate::undel_core::state_of(total, empty, good + unchecked == 0, damaged)
        };
        c.confidence = match c.state {
            State::Recoverable => match src.origin {
                Origin::Snapshot => 99,
                Origin::OldTree => 96,
                _ => 80,
            },
            State::Partial => {
                let frac = (good * 60 + unchecked * 30) / total.max(1);
                frac.clamp(1, 59) as u8
            }
            State::MetadataOnly => 0,
        };
        if c.kind == Kind::Folder && src.remnant {
            c.confidence = 50;
        }
    }

    /// One entry per deleted file (the best version), numbered, with the
    /// folders above them linked.
    fn finish(&mut self) -> Vec<Candidate> {
        let mut best: HashMap<(u64, u64, u64, bool), usize> = HashMap::new();
        for (i, c) in self.cands.iter().enumerate() {
            let key = (c.family, c.ino, c.gn, c.kind == Kind::Folder);
            // Of two records with nothing to recover, the one that knows the size.
            let score = |c: &Cand| (c.state.rank(), if c.state == State::MetadataOnly { c.info.size } else { 0 }, c.info.transid, c.confidence);
            match best.get(&key) {
                Some(&j) if score(&self.cands[j]) >= score(c) => {}
                _ => {
                    best.insert(key, i);
                }
            }
        }
        let mut keep: Vec<usize> = best.values().copied().collect();
        keep.sort_by(|&a, &b| {
            let (x, y) = (&self.cands[a], &self.cands[b]);
            (&x.dir, &x.name, x.ino).cmp(&(&y.dir, &y.name, y.ino))
        });
        // The number of a folder, by (tree, inode, generation).
        let number: HashMap<(u64, u64, u64), u32> = keep
            .iter()
            .enumerate()
            .filter(|(_, i)| self.cands[**i].kind == Kind::Folder)
            .map(|(n, i)| ((self.cands[*i].family, self.cands[*i].ino, self.cands[*i].gn), n as u32 + 1))
            .collect();
        let secs = |t: u64| u32::try_from(t).unwrap_or(u32::MAX);
        let cands = std::mem::take(&mut self.cands);
        let mut slots: Vec<Option<Cand>> = cands.into_iter().map(Some).collect();
        let mut out = Vec::new();
        for (n, &i) in keep.iter().enumerate() {
            let Some(c) = slots[i].take() else {
                continue;
            };
            let known = c.name.is_some();
            let name = c.name.as_deref().map_or_else(|| format!("#{}", c.ino), |n| String::from_utf8_lossy(n).into_owned());
            out.push(Candidate {
                id: n,
                ino: n as u32 + 1,
                generation: c.gn as u32,
                origin: c.origin,
                kind: c.kind,
                name,
                name_known: known,
                parent: c.parent.and_then(|k| number.get(&k).copied()).unwrap_or(0),
                dir: c.dir,
                size: c.info.size,
                mode: (c.info.mode & 0xFFFF) as u16,
                uid: c.info.uid,
                gid: c.info.gid,
                atime: secs(c.info.atime),
                mtime: secs(c.info.mtime),
                ctime: secs(c.info.ctime),
                state: c.state,
                confidence: c.confidence,
                notes: c.notes,
                blocks_total: c.blocks_total,
                blocks_lost: c.blocks_lost,
                native: Native::new(c.payload),
                ..Candidate::blank()
            });
        }
        out
    }
}

/// The folders found deleted: inode -> (generation, (parent, name)).
type Dirs = HashMap<u64, (u64, Option<(u64, Vec<u8>)>)>;

/// Folder paths: the folders deleted with the file, then the live ones.
struct Paths<'a> {
    fs: &'a BtrfsFs,
    root: Option<Root>,
    dirs: &'a Dirs,
    cache: HashMap<u64, Option<String>>,
}

impl Paths<'_> {
    /// The path of folder `ino` (`""` is the top), None when a link of the
    /// chain is not known.
    fn dir_path(&mut self, ino: u64) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = ino;
        for _ in 0..256 {
            if cur == FIRST_FREE_OBJECTID {
                break;
            }
            match self.dirs.get(&cur) {
                Some((_, Some((p, name)))) => {
                    parts.push(String::from_utf8_lossy(name).into_owned());
                    cur = *p;
                }
                Some((_, None)) => return None,
                None => {
                    let base = self.live_path(cur)?;
                    parts.extend(base.split('/').rev().filter(|s| !s.is_empty()).map(str::to_string));
                    break;
                }
            }
        }
        if cur != FIRST_FREE_OBJECTID && parts.len() >= 256 {
            return None;
        }
        parts.reverse();
        Some(parts.join("/"))
    }

    /// The path of a folder that exists now, from its name links.
    fn live_path(&mut self, ino: u64) -> Option<String> {
        if let Some(p) = self.cache.get(&ino) {
            return p.clone();
        }
        let root = self.root?;
        let fs = self.fs;
        let result = crate::undel_nat::path_to_root(ino, 256, |cur| {
            if cur == FIRST_FREE_OBJECTID {
                return Some(None);
            }
            let (refs, _) = fs.items_in(root, (cur, KEY_INODE_REF, 0), (cur, KEY_INODE_REF + 1, 0));
            let link = refs
                .first()
                .and_then(|(k, d)| tree::inode_refs(k.offset, d).into_iter().next())
                .or_else(|| {
                    let (ext, _) = fs.items_in(root, (cur, KEY_INODE_EXTREF, 0), (cur, KEY_INODE_EXTREF + 1, 0));
                    ext.first().and_then(|(_, d)| tree::inode_extrefs(d).into_iter().next())
                });
            let (p, name) = link?;
            Some(Some((p, String::from_utf8_lossy(&name).into_owned())))
        })
        .map(|p| p.trim_start_matches('/').to_string());
        self.cache.insert(ino, result.clone());
        result
    }
}

impl BtrfsFs {
    /// Whether the tree at `root` has inode `ino` made in generation `gn`.
    fn inode_is_live(&self, root: Root, ino: u64, gn: u64) -> bool {
        let (items, _) = self.items_in(root, (ino, KEY_INODE_ITEM, 0), (ino, KEY_INODE_ITEM + 1, 0));
        items.first().and_then(|(_, d)| tree::parse_inode(d)).is_some_and(|i| i.gn == gn)
    }
}

/// Keeps for every stretch of a file the extent item with the newest
/// generation; returns the items (sorted) and whether one had to be cut or
/// dropped because newer ones overlap it.
fn paint(mut exts: Vec<Ext>, size: u64) -> (Vec<Ext>, bool) {
    exts.sort_by_key(|e| std::cmp::Reverse(e.gn));
    let mut covered = crate::ranges::Ranges::default();
    let mut out: Vec<Ext> = Vec::new();
    let mut cut = false;
    for e in exts {
        let (a0, b0) = (e.off, e.off.saturating_add(e.span()).min(size));
        if b0 <= a0 {
            cut |= e.span() > 0 && !matches!(e.body, Body::Data { prealloc: true, .. });
            continue;
        }
        // the parts of [a0, b0) that no newer item covers
        for (a, b) in covered.take_new(a0, b0) {
            cut |= (a, b) != (a0, b0);
            match &e.body {
                Body::Data { prealloc, bytenr, disk_len, skip, .. } => out.push(Ext {
                    off: a,
                    body: Body::Data { prealloc: *prealloc, bytenr: *bytenr, disk_len: *disk_len, skip: skip + (a - e.off), num: b - a },
                    ..e.clone()
                }),
                Body::Inline(_) if (a, b) == (e.off, e.off.saturating_add(e.span())) => out.push(e.clone()),
                _ => {}
            }
        }
    }
    out.sort_by_key(|e| e.off);
    (out, cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(off: u64, gn: u64, bytenr: u64, num: u64) -> Ext {
        Ext { off, gn, ram: num, comp: 0, body: Body::Data { prealloc: false, bytenr, disk_len: num, skip: 0, num } }
    }

    #[test]
    fn newest_extent_wins_an_overlap() {
        let (out, cut) = paint(vec![data(0, 1, 100, 8192), data(4096, 2, 900, 8192)], 12288);
        assert!(cut);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].off, out[0].span()), (0, 4096));
        assert_eq!((out[1].off, out[1].span()), (4096, 8192));
        assert!(matches!(out[1].body, Body::Data { bytenr: 900, skip: 0, .. }));
    }

    #[test]
    fn separate_extents_stay_whole() {
        let (out, cut) = paint(vec![data(0, 1, 100, 4096), data(4096, 1, 200, 4096)], 8192);
        assert!(!cut);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn extents_past_the_size_go() {
        let (out, cut) = paint(vec![data(0, 1, 100, 4096), data(8192, 1, 200, 4096)], 4096);
        assert_eq!(out.len(), 1);
        assert!(cut);
    }

    #[test]
    fn live_inodes_are_found_by_number_and_generation() {
        let l = Live { root: Root { bytenr: 0, level: 0, gn: None }, inodes: vec![(256, 6), (300, 9)], nodes: HashSet::new() };
        assert!(l.has(300, 9));
        assert!(!l.has(300, 10));
        assert!(!l.has(301, 9));
    }
}
