//! Deleted file recovery for APFS. Read only.
//!
//! Where a deleted file can still be found, and how sure the result is:
//! - a **snapshot** holds the tree as it was: a file in a snapshot and not in
//!   the current tree is whole, because the snapshot pins its extents (they
//!   are marked in use and copy-on-write never overwrites them). The content
//!   is the one of the snapshot, not necessarily the last one before the
//!   deletion.
//! - an **older checkpoint** (the container superblocks that the checkpoint
//!   descriptor area still keeps) points to an older volume superblock and
//!   object map, and so to an older tree. It is walked only while every
//!   object verifies (checksum, object id, transaction); the file's extents
//!   count as intact when their blocks are free now (or waiting in the free
//!   queue), blocks that something holds now are lost.
//! - **leaf nodes in free space** (copies the copy-on-write left) and inode
//!   values in the **unused bytes of live nodes** hold records of files whose
//!   tree is gone: they are joined by the data stream id only, so nothing
//!   proves they belong together and the result never rises above "partly".
//!
//! Encrypted volumes need their key (the metadata is encrypted too).

#[path = "fs_apfs_undel_src.rs"]
mod src;

use super::volume::Snapshot;
use crate::disk::lax::le64;
use super::compress;
use super::container::Container;
use super::obj::*;
use super::volume::{self, Extent, Inode, UF_COMPRESSED, Volume, XattrData, parse_inode};
use super::write::Space;
use super::ApfsFs;
use crate::fs_core::{FsError, Result};
use crate::undel_core::{Candidate, Kind, Native, Origin, Phase, Progress, Scan, State, Step, Undelete, WriteReport};
use crate::undel_nat::{
    NOTE_AS_OF_COPY, NOTE_COMPRESSED, NOTE_REUSE_UNKNOWN, NOTE_SCATTERED, NOTE_SHARED_LIVE, Ranges, blank, finish,
    unnamed, verdict,
};
use src::{Gathered, Live, Loose, Provider};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;

/// Largest file written back.
const MAX_FILE: u64 = 1 << 44;

/// The size is a guess from the extents.
const NOTE_SIZE: u32 = crate::undel_core::NOTE_SIZE_ESTIMATED;
/// Part of the extents or attributes could not be read.
use crate::undel_core::NOTE_INCOMPLETE;
/// Blocks examined in all (bounds the work on huge files).
const MAX_BLOCKS: u64 = 1 << 27;
/// Most free runs read.
const MAX_FREE_RUNS: usize = 1 << 22;
/// Blocks read per request while scanning free space.
const BATCH: u64 = 64;
/// Bytes copied per request.
const CHUNK: u64 = 1 << 20;

/// How the blocks of a file are judged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Pinned by a snapshot: they must still be in use.
    Pinned,
    /// Must be free (or waiting in the free queue).
    Free,
}

/// What a copy needs of a candidate.
struct Content {
    /// Size of the file as shown (uncompressed size of a compressed file).
    size: u64,
    /// The data stream, without the blocks that are lost.
    exts: Vec<Extent>,
    /// The decmpfs value, when the file is compressed.
    attr: Option<Vec<u8>>,
    rsrc: Option<Rsrc>,
    slot: Option<usize>,
}

enum Rsrc {
    Bytes(Vec<u8>),
    Stream { exts: Vec<Extent>, len: u64 },
}

/// Deleted files held from all the sources together.
const MAX_FOUND: usize = 1 << 20;

/// One file found, before it is judged.
struct Found {
    vol: usize,
    ino: u64,
    origin: Origin,
    raw: Vec<u8>,
    hint: Option<(u64, Vec<u8>)>,
    damaged: bool,
    from: usize,
    keyless: bool,
}

/// The scan: everything it needs while it runs.
struct Scanner<'a> {
    fs: &'a ApfsFs,
    space: Space,
    pending: Ranges,
    budget: u64,
}

impl Scanner<'_> {
    fn used_now(&mut self, b: u64) -> bool {
        self.space.is_used(&self.fs.c, b) && !self.pending.meets(b, 1)
    }

    /// Carves the blocks that are not good out of `exts`; returns what is
    /// left, the blocks counted and the blocks lost.
    fn carve(&mut self, exts: &[Extent], mode: Mode) -> (Vec<Extent>, u64, u64) {
        let bs = self.fs.c.bs as u64;
        let (mut out, mut total, mut kept) = (Vec::new(), 0u64, 0u64);
        for e in exts.iter().filter(|e| e.pblock != 0 && e.len > 0) {
            let claimed = e.len.div_ceil(bs);
            total = total.saturating_add(claimed);
            // A damaged record may claim any length: only what the container
            // and the budget hold is walked, the rest counts as lost.
            let n = if e.off.checked_add(e.len).is_none() {
                0
            } else {
                claimed.min(self.fs.c.block_count.saturating_sub(e.pblock)).min(self.budget)
            };
            let good = crate::undel_nat::runs_where(n, |k| {
                self.budget = self.budget.saturating_sub(1);
                self.budget > 0
                    && e.pblock.checked_add(k).is_some_and(|b| b < self.fs.c.block_count)
                    && (self.used_now(e.pblock + k) == (mode == Mode::Pinned))
            });
            for (s, count) in good {
                let len = ((s + count) * bs).min(e.len) - s * bs;
                let crypto = if e.crypto == 0 || e.crypto == u64::MAX { e.crypto } else { e.crypto.saturating_add(s) };
                out.push(Extent { off: e.off + s * bs, len, pblock: e.pblock.saturating_add(s), crypto });
                kept += count;
            }
        }
        (out, total, total - kept)
    }
}

/// The attribute `name` of `ino` as bytes: embedded, or its stream.
fn attr_value(p: &Provider<'_>, c: &Container, slot: Option<usize>, x: &XattrData) -> Result<Vec<u8>> {
    match x {
        XattrData::Embedded(v) => Ok(v.clone()),
        XattrData::Stream { id, size } => {
            if *size > 64 << 20 {
                return Err(FsError::Unsupported("attribute larger than 64 MiB".into()));
            }
            let exts = p.extents(*id)?;
            let mut v = vec![0u8; *size as usize];
            volume::read_span(c, slot, &exts, 0, &mut v)?;
            Ok(v)
        }
    }
}

impl ApfsFs {
    /// Name of the folder of volume `vi` in a path (several volumes only).
    fn vol_prefix(&self, vi: usize) -> String {
        if self.vols.len() > 1 { format!("/{}", self.names[vi]) } else { String::new() }
    }

    /// The path of a folder that exists now (`""` for the root).
    fn live_path(&self, vi: usize, id: u64) -> Option<String> {
        let v = &self.vols[vi];
        let path = crate::undel_nat::path_to_root(id, crate::undel_nat::MAX_DEPTH, |id| {
            if id == volume::ROOT_DIR_INO {
                return Some(None);
            }
            let ino = v.inode(&self.c, id).ok()?;
            Some(Some((le64(&ino.raw, 0), src::inode_name(&ino.raw)?)))
        })?;
        Some(self.vol_prefix(vi) + &path)
    }

    /// Everything the content of a file needs, judged. Returns the content,
    /// blocks counted and lost, notes, and whether the file is shared with a
    /// live one.
    fn content_of(
        &self,
        sc: &mut Scanner<'_>,
        p: &Provider<'_>,
        f: &Found,
        ino: &Inode,
        vi: usize,
    ) -> (Content, u64, u64, u32, bool) {
        let v = &self.vols[vi];
        let mut notes = 0u32;
        let mode = if f.origin == Origin::Snapshot { Mode::Pinned } else { Mode::Free };
        let mut content = Content { size: ino.size(), exts: Vec::new(), attr: None, rsrc: None, slot: v.key_slot };
        let mut shared = false;
        let attr = if ino.bsd_flags & UF_COMPRESSED != 0 {
            match p.xattr(f.ino, volume::DECMPFS_XATTR) {
                Ok(Some(x)) => attr_value(p, &self.c, v.key_slot, &x).ok(),
                Ok(None) => None,
                Err(_) => {
                    notes |= NOTE_INCOMPLETE;
                    None
                }
            }
        } else {
            None
        };
        if let Some((a, (algo, size))) = attr.as_ref().and_then(|a| {
            let h = compress::header(a).ok()?;
            compress::supported(h.0).ok().map(|()| (a, h))
        }) {
            content.size = size;
            content.attr = Some(a.clone());
            notes |= NOTE_COMPRESSED;
            let (total, lost) = if compress::in_rsrc(algo) {
                match p.xattr(f.ino, volume::RSRC_XATTR) {
                    Ok(Some(XattrData::Embedded(b))) => {
                        content.rsrc = Some(Rsrc::Bytes(b));
                        (1, 0)
                    }
                    Ok(Some(XattrData::Stream { id, size: len })) => if let Ok(exts) = p.extents(id) {
                        let (kept, t, l) = sc.carve(&exts, mode);
                        // Chunks are not told apart: one lost block loses the fork.
                        if l == 0 {
                            content.rsrc = Some(Rsrc::Stream { exts: kept, len });
                        }
                        (t, if l == 0 { 0 } else { t })
                    } else {
                        notes |= NOTE_INCOMPLETE;
                        (1, 1)
                    },
                    _ => {
                        notes |= NOTE_INCOMPLETE;
                        (1, 1)
                    }
                }
            } else {
                // The data is in the attribute, in the tree itself.
                (1, 0)
            };
            return (content, total, lost, notes, shared);
        }
        let exts = if let Ok(e) = p.extents(ino.private_id) { e } else {
            notes |= NOTE_INCOMPLETE;
            Vec::new()
        };
        if ino.dstream.is_none() {
            content.size = exts.iter().map(|e| e.off.saturating_add(e.len)).max().unwrap_or(0);
            notes |= NOTE_SIZE;
        }
        // Extents that a file in the current tree holds just the same: the
        // data is shared with it (a clone), and still there.
        let live = v.extents_between(&self.c, ino.private_id, 0, u64::MAX).unwrap_or_default();
        let same = |a: &[Extent], b: &[Extent]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x.off, x.len, x.pblock) == (y.off, y.len, y.pblock))
        };
        let (total, lost);
        if f.origin != Origin::Snapshot && !exts.is_empty() && same(&exts, &live) {
            shared = true;
            notes |= NOTE_SHARED_LIVE;
            total = exts.iter().fold(0u64, |a, e| a.saturating_add(e.len.div_ceil(self.c.bs as u64)));
            lost = 0;
            content.exts = exts;
        } else {
            let (kept, t, l) = sc.carve(&exts, mode);
            content.exts = kept;
            (total, lost) = (t, l);
        }
        (content, total, lost, notes, shared)
    }
}

/// Seconds since 1970 of a time in nanoseconds.
fn secs(ns: u64) -> u32 {
    u32::try_from(ns / 1_000_000_000).unwrap_or(u32::MAX)
}

impl ApfsFs {
    fn scan_apfs(&self, progress: Progress<'_>) -> Result<Scan> {
        let mut scan = Scan::default();
        let space = Space::load(&self.c)?;
        let pending_runs = space.pending(&self.c);
        let mut pending = Ranges::default();
        pending_runs.iter().for_each(|&(s, l)| pending.add(s, l));
        let mut sc = Scanner { fs: self, space, pending, budget: MAX_BLOCKS };
        let mut found: BTreeMap<(usize, u64), Found> = BTreeMap::new();
        let mut lives: Vec<Option<Live>> = Vec::new();
        let mut stop = false;
        let warn = |scan: &mut Scan, s: String| scan.warnings.push(s);
        if !progress(Step::Phase(Phase::Live)) {
            scan.cancelled = true;
            return Ok(scan);
        }
        for (vi, v) in self.vols.iter().enumerate() {
            if v.unreadable.is_some() {
                lives.push(None);
                continue;
            }
            match src::live_set(&self.c, v) {
                Ok(l) => lives.push(Some(l)),
                Err(e) => {
                    warn(&mut scan, format!("volume {} cannot be searched: {e}", vi + 1));
                    lives.push(None);
                }
            }
        }
        let take = |found: &mut BTreeMap<(usize, u64), Found>, vi: usize, g: Gathered, origin: Origin, from: usize| {
            for (ino, (_, raw)) in g.inodes {
                let hint = g.drecs.get(&ino).cloned();
                // Every source adds its own: the total has a ceiling too.
                if found.len() >= MAX_FOUND {
                    break;
                }
                found.entry((vi, ino)).or_insert(Found { vol: vi, ino, origin, raw, hint, damaged: g.damaged, from, keyless: false });
            }
        };
        // Snapshots.
        if !progress(Step::Phase(Phase::Snapshots)) {
            stop = true;
        }
        for (vi, v) in self.vols.iter().enumerate() {
            let Some(live) = lives[vi].as_ref().filter(|_| !stop) else { continue };
            for (si, s) in v.snapshots_newest_first().iter().enumerate() {
                let state = match s.volume(&self.c) {
                    Ok(state) if state.unreadable.is_some() => continue,
                    Ok(state) => state,
                    Err(e) => {
                        warn(&mut scan, format!("a snapshot cannot be read: {e}"));
                        continue;
                    }
                };
                match src::gather(&self.c, state, live) {
                    Ok(g) => take(&mut found, vi, g, Origin::Snapshot, si),
                    Err(e) => warn(&mut scan, format!("a snapshot cannot be read: {e}")),
                }
                stop |= !progress(Step::Done(1 << 20));
            }
        }
        // Older checkpoints.
        let mut old_vols: Vec<Vec<Arc<Volume>>> = vec![Vec::new(); self.vols.len()];
        if !stop && !progress(Step::Phase(Phase::Older)) {
            stop = true;
        }
        let mut seen: HashSet<(usize, u64)> = HashSet::new();
        if !stop {
            for nx in src::older_checkpoints(&self.c) {
                if stop {
                    break;
                }
                for (vi, v) in self.vols.iter().enumerate() {
                    if stop {
                        break;
                    }
                    let Some(live) = lives[vi].as_ref() else { continue };
                    let Ok(ov) = src::volume_at(&self.c, &nx, v.oid) else { continue };
                    if ov.sb_paddr == v.sb_paddr || ov.unreadable.is_some() || !seen.insert((vi, ov.sb_paddr)) {
                        continue;
                    }
                    match src::gather(&self.c, &ov, live) {
                        Ok(g) => {
                            let from = old_vols[vi].len();
                            old_vols[vi].push(Arc::new(ov));
                            take(&mut found, vi, g, Origin::OldTree, from);
                        }
                        Err(_) => scan.warnings.push("an older checkpoint could not be read".to_string()),
                    }
                    stop |= !progress(Step::Done(1 << 20));
                }
            }
        }
        // Free space and unused node bytes.
        let mut loose = Loose::default();
        let mut loose_vi = None;
        if !stop && !progress(Step::Phase(Phase::Slack)) {
            stop = true;
        }
        if !stop {
            let readable: Vec<usize> = (0..self.vols.len()).filter(|&i| lives[i].is_some()).collect();
            if readable.len() == 1 {
                let vi = readable[0];
                loose_vi = Some(vi);
                let mut unread = 0;
                stop = !self.scan_free(&mut sc, vi, lives[vi].as_ref(), &mut loose, &mut unread, progress);
                if unread > 0 {
                    warn(&mut scan, format!("{unread} blocks of free space could not be read"));
                }
                if let Some(live) = lives[vi].as_ref()
                    && let Err(e) = src::live_slack(&self.c, &self.vols[vi], live, &mut loose)
                {
                    warn(&mut scan, format!("the unused space of the live tree cannot be read: {e}"));
                }
            } else if readable.len() > 1 {
                warn(&mut scan, "free space is not searched: its tree nodes do not say which volume they belonged to".to_string());
            }
        }
        if let Some(vi) = loose_vi {
            let mut inodes: BTreeMap<u64, (u64, Vec<u8>)> = BTreeMap::new();
            for (ino, (xid, raw)) in &loose.inodes {
                inodes.insert(*ino, (*xid, raw.clone()));
            }
            let drecs = loose.drecs.iter().map(|(k, v)| (*k, (v.1, v.2.clone()))).collect();
            take(&mut found, vi, Gathered { inodes, drecs, damaged: true }, Origin::FreeSpace, 0);
            let mut held: HashSet<u64> = found.values().filter(|f| f.vol == vi).map(|f| le64(&f.raw, 8)).collect();
            for (private_id, raw) in &loose.keyless {
                let key = (vi, *private_id);
                if !held.contains(private_id) && !found.contains_key(&key) && found.len() < MAX_FOUND {
                    held.insert(le64(raw, 8));
                    found.insert(
                        key,
                        Found { vol: vi, ino: *private_id, origin: Origin::FreeSpace, raw: raw.clone(), hint: None, damaged: true, from: 0, keyless: true },
                    );
                }
            }
        }
        scan.cancelled = stop;
        if !progress(Step::Phase(Phase::Judging)) {
            scan.cancelled = true;
        }
        scan.candidates = self.candidates_of(&mut sc, &found, &loose, &old_vols);
        Ok(scan)
    }

    /// Turns what was found into candidates, judged.
    fn candidates_of(
        &self,
        sc: &mut Scanner<'_>,
        found: &BTreeMap<(usize, u64), Found>,
        loose: &Loose,
        old_vols: &[Vec<Arc<Volume>>],
    ) -> Vec<Candidate> {
        let newest_first: Vec<_> = self.vols.iter().map(Volume::snapshots_newest_first).collect();
        let by_apfs: HashMap<(usize, u64), u32> = found.keys().enumerate().map(|(i, k)| (*k, i as u32 + 1)).collect();
        let mut list = Vec::new();
        for (n, ((vi, ino), f)) in found.iter().enumerate() {
            let Ok(inode) = parse_inode(*ino, &f.raw) else { continue };
            let kind = if inode.is_dir() { Kind::Folder } else { Kind::File };
            let provider = match f.origin {
                // Found by reading it, so it is loaded.
                Origin::Snapshot => match newest_first[*vi][f.from].loaded() {
                    Some(state) => Provider::Tree(&self.c, state),
                    None => continue,
                },
                Origin::OldTree => Provider::Tree(&self.c, &old_vols[*vi][f.from]),
                _ => Provider::Loose(loose),
            };
            let name = src::inode_name(&f.raw).or_else(|| f.hint.as_ref().map(|h| String::from_utf8_lossy(&h.1).into_owned()));
            let mut c = blank(n as u32 + 1, kind, &name.clone().unwrap_or_else(|| unnamed(*ino)), f.origin);
            c.name_known = name.is_some();
            c.mode = inode.mode;
            c.uid = inode.uid;
            c.gid = inode.gid;
            c.mtime = secs(le64(&f.raw, 0x18));
            c.ctime = secs(le64(&f.raw, 0x20));
            c.atime = secs(le64(&f.raw, 0x28));
            c.encrypted = self.vols[*vi].encrypted;
            let parent_id = f.hint.as_ref().map_or(le64(&f.raw, 0), |h| h.0);
            if let Some(&pn) = by_apfs.get(&(*vi, parent_id)) {
                c.parent = pn;
            } else {
                c.dir = self.live_path(*vi, parent_id);
            }
            let cap = match f.origin {
                Origin::Snapshot => 95,
                Origin::OldTree => 80,
                _ => 50,
            };
            let mut notes = 0u32;
            if f.origin != Origin::FreeSpace {
                notes |= NOTE_AS_OF_COPY;
            }
            if f.origin == Origin::OldTree {
                notes |= NOTE_REUSE_UNKNOWN;
            }
            if f.origin == Origin::FreeSpace {
                notes |= NOTE_SCATTERED;
            }
            if f.keyless {
                notes |= crate::undel_core::NOTE_UNVERIFIED;
            }
            if kind == Kind::File {
                let (content, total, lost, cn, shared) = self.content_of(sc, &provider, f, &inode, *vi);
                notes |= cn;
                c.size = content.size;
                c.blocks_total = total;
                c.blocks_lost = lost;
                let verified = !f.damaged && !shared && f.origin != Origin::FreeSpace;
                let (state, conf) = verdict(content.size, total, lost, verified, cap);
                c.state = if f.origin == Origin::FreeSpace && state == State::Recoverable { State::Partial } else { state };
                c.confidence = conf;
                if f.damaged && f.origin != Origin::FreeSpace {
                    notes |= NOTE_INCOMPLETE;
                }
                c.native = Native::new(content);
            } else {
                c.state = State::Recoverable;
                c.confidence = cap;
            }
            c.notes = notes;
            list.push(c);
        }
        finish(list)
    }

    /// Reads the free space for leaves of the file-system tree. Returns
    /// false when stopped. `unread` counts the blocks that could not be read.
    fn scan_free(&self, sc: &mut Scanner<'_>, vi: usize, live: Option<&Live>, loose: &mut Loose, unread: &mut u64, progress: Progress<'_>) -> bool {
        let Some(live) = live else { return true };
        let v = &self.vols[vi];
        let runs = sc.space.free_runs(&self.c, MAX_FREE_RUNS);
        let total: u64 = runs.iter().map(|r| r.1).sum();
        progress(Step::Total(total.saturating_mul(self.c.bs as u64)));
        let bs = self.c.bs;
        for (start, len) in runs {
            let mut at = 0u64;
            while at < len {
                let n = BATCH.min(len - at);
                let first = start + at;
                at += n;
                let blocks: Vec<Vec<u8>> = match v.key_slot {
                    None => match self.c.read_blocks(first, n as usize) {
                        Ok(b) => b.chunks(bs).map(<[u8]>::to_vec).collect(),
                        Err(_) => {
                            *unread += n;
                            continue;
                        }
                    },
                    Some(slot) => (0..n)
                        .filter_map(|k| {
                            let block = super::container::flag_addr(first + k, Some(slot), false).and_then(|a| self.c.block(a));
                            *unread += u64::from(block.is_err());
                            block.ok().map(|b| b.to_vec())
                        })
                        .collect(),
                };
                for b in &blocks {
                    if let Some(xid) = src::leaf_in(&self.c, b)
                        && let Ok(node) = parse_node_ro(b)
                        && node.is_leaf()
                    {
                        loose.add_leaf(b, &node, xid, live, v.hashed);
                    }
                }
                if !progress(Step::Done(n * bs as u64)) {
                    return false;
                }
            }
        }
        true
    }

    /// Writes the content of a candidate.
    fn write_apfs(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        let mut rep = WriteReport::default();
        let Some(ct) = c.content::<Content>("apfs")? else {
            return Ok(rep);
        };
        // a candidate built from stale records can claim any size
        if ct.size > MAX_FILE {
            return Err(FsError::Corrupt(format!("implausible file size ({} bytes)", ct.size)));
        }
        file.set_len(ct.size).map_err(FsError::Io)?;
        if let Some(attr) = &ct.attr {
            let (algo, size) = compress::header(attr)?;
            compress::supported(algo)?;
            if !compress::in_rsrc(algo) {
                let data = compress::inline_data(algo, attr, size)?;
                file.write_all(&data).map_err(FsError::Io)?;
                rep.written = size;
                done(size);
                return Ok(rep);
            }
            let (exts, rlen, bytes) = match &ct.rsrc {
                Some(Rsrc::Bytes(b)) => (&[][..], b.len() as u64, Some(b)),
                Some(Rsrc::Stream { exts, len }) => (&exts[..], *len, None),
                None => {
                    rep.zero_blocks = size.div_ceil(self.c.bs as u64);
                    return Ok(rep);
                }
            };
            let read = |o: u64, b: &mut [u8]| -> Result<()> {
                compress::fork_read(rlen, bytes.map(|v| &v[..]), o, b, |o, b| {
                    volume::read_span(&self.c, ct.slot, exts, o, b)
                })
            };
            // every chunk has its own entry in the fork's table
            if size > MAX_FILE || size.div_ceil(compress::CHUNK) > rlen / 4 {
                return Err(FsError::Corrupt("compressed size exceeds the resource fork".into()));
            }
            let mut read = read;
            let mut pos = 0u64;
            while pos < size {
                if cancel() {
                    rep.cancelled = true;
                    return Ok(rep);
                }
                let idx = pos / compress::CHUNK;
                let data = compress::rsrc_data(algo, idx, size, rlen, &mut read)?;
                let chunk_len = data.len();
                file.seek(SeekFrom::Start(idx * compress::CHUNK)).map_err(FsError::Io)?;
                file.write_all(&data).map_err(FsError::Io)?;
                rep.written += chunk_len as u64;
                done(chunk_len as u64);
                pos = (idx + 1) * compress::CHUNK;
            }
            return Ok(rep);
        }
        let blocks = ct.exts.iter().fold(0u64, |a, e| a.saturating_add(e.len.div_ceil(self.c.bs as u64)));
        rep.zero_blocks = c.blocks_total.saturating_sub(blocks);
        for e in ct.exts.iter().filter(|e| e.pblock != 0) {
            let mut rel = 0u64;
            while rel < e.len && e.off.saturating_add(rel) < ct.size {
                if cancel() {
                    rep.cancelled = true;
                    return Ok(rep);
                }
                let n = CHUNK.min(e.len - rel).min(ct.size - e.off - rel) as usize;
                let mut buf = vec![0u8; n];
                volume::read_extent(&self.c, ct.slot, e, rel, &mut buf)?;
                file.seek(SeekFrom::Start(e.off + rel)).map_err(FsError::Io)?;
                file.write_all(&buf).map_err(FsError::Io)?;
                rep.written += n as u64;
                done(n as u64);
                rel += n as u64;
            }
        }
        Ok(rep)
    }
}

impl Volume {
    /// The snapshots, newest first.
    fn snapshots_newest_first(&self) -> Vec<&Snapshot> {
        let mut order: Vec<&Snapshot> = self.snapshots.iter().collect();
        order.sort_by_key(|s| std::cmp::Reverse(s.xid));
        order
    }
}

impl Undelete for ApfsFs {
    fn undelete_scan(&self, progress: Progress<'_>) -> Result<Scan> {
        self.scan_apfs(progress)
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        self.write_apfs(c, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "snapshots, older checkpoints, tree nodes left in free space and unused bytes of live nodes"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::le32;
    use std::path::Path;

    /// The macOS images that have blocks waiting in the free queue.
    const REAPER: u32 = 0x11;
    const QUEUED: [&str; 5] = ["apfs-clean", "apfs-fq0", "apfs-fq1", "apfs-fq3", "apfs-fqw"];

    fn open_fixture(name: &str) -> Option<ApfsFs> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/undelete-apfs").join(format!("{name}.img"));
        let src = crate::disk::FileSource::open(p.to_str()?).ok()?;
        ApfsFs::open(Box::new(src), 0, false).ok()
    }

    /// Real macOS volumes (detached cleanly): the blocks of the free queue are
    /// still marked in use in the bitmap, their number is the queue's own
    /// count, and the judgement counts every one of them as free.
    #[test]
    fn free_queue_blocks_are_marked_used_and_judged_free() {
        let mut seen = 0;
        for name in QUEUED {
            let Some(fs) = open_fixture(name) else { continue };
            let space = Space::load(&fs.c).expect("space manager");
            let runs = space.pending(&fs.c);
            let blocks: u64 = runs.iter().map(|r| r.1).sum();
            assert!(blocks > 0, "{name}: a detached macOS volume has frees in the queue");
            assert_eq!(blocks, space.queued_count(), "{name}: the queue lists what its count says");
            let mut pending = Ranges::default();
            runs.iter().for_each(|&(s, l)| pending.add(s, l));
            let mut sc = Scanner { fs: &fs, space, pending, budget: MAX_BLOCKS };
            for &(s, l) in &runs {
                for b in s..s + l {
                    assert!(sc.space.is_used(&fs.c, b), "{name}: block {b} of the queue is marked free in the bitmap");
                    assert!(!sc.used_now(b), "{name}: block {b} of the queue must count as free");
                }
            }
            // and they show up as free space to search
            let free = sc.space.free_runs(&fs.c, MAX_FREE_RUNS);
            for &(s, l) in &runs {
                assert!(free.iter().any(|&(f, n)| f <= s && s + l <= f + n), "{name}: queue run {s}+{l} missing from the free runs");
            }
            seen += 1;
        }
        assert!(seen == 0 || seen == QUEUED.len(), "some images are missing");
    }

    /// The reaper and the other ephemeral objects of a macOS volume that had
    /// files removed hold nothing that leads to a deleted file: the reaper has
    /// no entry (it only works on volumes and snapshots being deleted), and
    /// the only other objects are the space manager and its queue nodes.
    #[test]
    fn reaper_and_ephemeral_objects_hold_no_deleted_file() {
        const OBJ_EPHEMERAL: u32 = 0x8000_0000;
        for name in QUEUED {
            let Some(fs) = open_fixture(name) else { continue };
            let reaper = fs.c.ephemeral(fs.c.nx_u64(168)).expect("reaper");
            // nr_head, nr_tail (reap list ids), nr_rlcount, nr_type: nothing is being reaped
            assert_eq!((le64(&reaper.data, 48), le64(&reaper.data, 56), le32(&reaper.data, 68), le32(&reaper.data, 72)), (0, 0, 0, 0), "{name}");
            for e in &fs.c.eph {
                let kind = e.otype & !OBJ_EPHEMERAL & OBJ_TYPE_MASK;
                assert!(matches!(kind, OBJ_SPACEMAN | REAPER | OBJ_BTREE), "{name}: object {:#x} of type {kind:#x}", e.oid);
            }
        }
    }
}
