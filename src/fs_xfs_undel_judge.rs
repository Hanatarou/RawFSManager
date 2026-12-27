//! Judging what the scan found: which blocks of each file are intact, the
//! state and the confidence of each candidate, the names and the folders.

use crate::fs_xfs::alloc::magic;
use crate::disk::lax::{be16, be32, be64};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use super::dir::{self, Entry};
use super::jrnl::Found;
use super::scan::{Raw, Scanner, Tables, index_names, stamp};
use super::space::{self, Hits};
use super::sweep::Swept;
use super::{XExt, native};
use crate::fs_core::Result;
use crate::fs_ext4::undel::{
    JournalInfo, NOTE_CONFLICT, NOTE_INCOMPLETE, NOTE_REMNANTS, NOTE_SIZE_ESTIMATED, NOTE_UNVERIFIED, placeholder_name,
};
use crate::fs_xfs::dir::{DIR3_BLOCK_MAGIC, DIR3_DATA_MAGIC, DIR3_FREE_MAGIC};
use crate::fs_xfs::inode::{DI_CRTIME, DI_INO, DINODE_MAGIC, FMT_LOCAL, Inode};
use crate::undel_core::{Candidate, Kind, Origin, Phase, Scan, State, Step};
use crate::undel_xf::{
    NOTE_KIND_GUESS, NOTE_OLD_COPY, NOTE_REALTIME, NOTE_SHARED, clip, in_ranges, link_dirs, merged,
    merge_by_key, settle_conflicts, subtract,
};

/// Largest size taken from an inode as it is.
const MAX_SIZE: u64 = 1 << 55;
/// Bytes of candidate blocks looked at for metadata of their own address.
const META_BUDGET: u64 = 4 << 30;
/// Folders read for names.
const MAX_LIVE_DIRS: usize = 1 << 21;

/// A candidate and what the judge needs of it.
struct Work {
    raw: Raw,
    cand: Candidate,
    pieces: Vec<XExt>,
    lost: Vec<(u64, u64)>,
    missing: u64,
    verified: bool,
}

/// What every block is judged against.
struct Ctx {
    /// Free extents; None when they could not be read.
    free: Option<Vec<(u64, u64)>>,
    /// Who claims blocks (reverse mapping or a walk of the live inodes).
    claims: Option<Hits>,
    shared: Vec<(u64, u64)>,
    meta_left: Cell<u64>,
    /// Live inodes that own blocks of a candidate: their creation time (0:
    /// not known) and their extents as (first block, end, block minus file
    /// offset).
    siblings: RefCell<HashMap<u64, Sibling>>,
}

/// A live inode's creation time and extents.
type Sibling = (u32, Vec<(u64, u64, i128)>);
type Claims<'a> = Vec<&'a (u64, u64, u64)>;

impl Scanner<'_> {
    pub(super) fn judge_and_name(
        &mut self,
        raws: Vec<Raw>,
        free: Option<Vec<(u64, u64)>>,
        t: &Tables,
        found: &Found,
        swept: Swept,
        transactions: Option<u32>,
    ) -> Result<Scan> {
        let vol = &self.fs.vol;
        let sb = &vol.sb;
        let mut works: Vec<Work> = raws.into_iter().map(|r| self.analyze(r)).collect();
        let want = merged(
            works
                .iter()
                .flat_map(|w| w.raw.exts.iter().filter(|e| !e.unwritten))
                .map(|e| (e.block, e.block + e.len))
                .collect(),
        );
        let mut ctx = Ctx {
            free,
            claims: None,
            shared: Vec::new(),
            meta_left: Cell::new(META_BUDGET),
            siblings: RefCell::new(HashMap::new()),
        };
        if ctx.free.is_some() && !works.is_empty() {
            let claims = if sb.has_rmapbt() {
                space::rmap_hits(vol, &want)
            } else {
                self.live_claims(t, &want)
            };
            match (claims, space::shared_hits(vol, &want)) {
                (Ok(c), Ok(s)) => {
                    ctx.claims = Some(Hits::new(c));
                    ctx.shared = s;
                }
                (Err(e), _) | (_, Err(e)) => {
                    self.warnings.push(format!("who owns the blocks could not be read, nothing is called recoverable: {e}"));
                }
            }
        }
        if !self.say(Step::Phase(Phase::Judging)) {
            return Ok(self.stopped(transactions));
        }
        for w in &mut works {
            self.judge(&ctx, w);
        }
        let mut works = merge_by_key(works, |w| (w.raw.ino, w.raw.life), |w| &mut w.cand);
        let spans: Vec<(u64, u64, usize)> = works
            .iter()
            .enumerate()
            .flat_map(|(i, w)| {
                w.pieces
                    .iter()
                    .filter(|p| !p.lost && !p.unwritten)
                    .map(move |p| (p.block, p.block + p.len, i))
            })
            .collect();
        let t_end: Vec<u32> = works
            .iter()
            .map(|w| if w.cand.dtime != 0 { w.cand.dtime } else { w.cand.ctime.max(w.cand.mtime) })
            .collect();
        let (lost, complete) = settle_conflicts(&spans, &t_end);
        if !complete {
            self.warnings.push(crate::undel_nat::TOO_MUCH_OVERLAP.into());
        }
        for (w, l) in works.iter_mut().zip(lost) {
            w.lost = l;
        }
        for w in &mut works {
            self.judge(&ctx, w);
        }
        // Names.
        if !self.say(Step::Phase(Phase::Names)) {
            return Ok(self.stopped(transactions));
        }
        let mut cands = self.name_all(works, t, found, swept);
        for (i, c) in cands.iter_mut().enumerate() {
            c.id = i;
        }
        Ok(Scan {
            candidates: cands,
            warnings: std::mem::take(&mut self.warnings),
            journal: transactions.map(|t| JournalInfo {
                transactions: t,
                fast_commit_records: 0,
            }),
            cancelled: false,
        })
    }

    /// Without reverse mapping: the extents of every live inode that touch
    /// the blocks of the candidates (a walk of all of them).
    fn live_claims(&mut self, t: &Tables, want: &[(u64, u64)]) -> Result<Vec<(u64, u64, u64)>> {
        let vol = &self.fs.vol;
        let sb = &vol.sb;
        let isz = usize::from(sb.inodesize);
        let mut out = Vec::new();
        for c in &t.chunks {
            let first = sb.agino_to_ino(c.agno, c.start);
            let buf = vol.read_vec(sb.ino_byte(first), 64 * isz)?;
            for k in 0..64u32 {
                if c.free & (1u64 << k) != 0 || c.holes & (1u64 << k) != 0 {
                    continue;
                }
                let ino = sb.agino_to_ino(c.agno, c.start + k);
                let raw = &buf[k as usize * isz..(k as usize + 1) * isz];
                let Ok(i) = Inode::parse(sb, ino, raw.to_vec()) else { continue };
                if i.mode() == 0 || i.format() == FMT_LOCAL || i.flags() & crate::fs_xfs::inode::DIFLAG_REALTIME != 0 {
                    continue;
                }
                if let Ok(map) = vol.fork_map(&i, false) {
                    out.extend(
                        map.iter()
                            .filter(|e| crate::undel_xf::touches(want, e.block, e.block + e.len))
                            .map(|e| (e.block, e.block + e.len, ino)),
                    );
                }
                if let Ok(b) = vol.bmbt_blocks(&i, false) {
                    out.extend(b.iter().filter(|&&b| in_ranges(want, b)).map(|&b| (b, b + 1, ino)));
                }
                if let Ok(map) = vol.fork_map(&i, true) {
                    out.extend(
                        map.iter()
                            .filter(|e| crate::undel_xf::touches(want, e.block, e.block + e.len))
                            .map(|e| (e.block, e.block + e.len, ino)),
                    );
                }
            }
            if !self.say(Step::Done(64 * isz as u64)) {
                break;
            }
        }
        Ok(out)
    }

    /// Works out the candidate of one raw: size, kind, notes.
    fn analyze(&self, mut raw: Raw) -> Work {
        let sb = &self.fs.vol.sb;
        let bs = sb.bs() as u64;
        let mut notes = 0u32;
        let init_end = raw
            .exts
            .iter()
            .filter(|e| !e.unwritten)
            .map(|e| (e.off + e.len).saturating_mul(bs))
            .max();
        let (size, estimated) = if raw.size_known && raw.size > 0 && raw.size <= MAX_SIZE {
            (raw.size, false)
        } else if !raw.size_known && let Some(e) = init_end {
            (e, true)
        } else {
            (0, false)
        };
        if estimated {
            notes |= NOTE_SIZE_ESTIMATED;
        }
        if raw.remnants {
            notes |= NOTE_REMNANTS;
        }
        if raw.incomplete {
            notes |= NOTE_INCOMPLETE;
        }
        if raw.origin == Origin::Log {
            notes |= NOTE_OLD_COPY;
        }
        if raw.kind_guess && raw.kind.is_none() {
            raw.kind = Some(Kind::File);
        }
        let kind = raw.kind.unwrap_or(Kind::File);
        // The volume has a realtime section: a freed inode no longer says
        // whether its data is there.
        let rt = raw.rt.unwrap_or(sb.rblocks > 0);
        if rt {
            notes |= NOTE_REALTIME;
        }
        let checkable = raw.nblocks_known && !raw.attr_blocks && raw.nblocks > 0;
        let have: u64 = raw.exts.iter().map(|e| e.len).sum::<u64>() + raw.bmbt;
        let missing = if checkable { raw.nblocks.saturating_sub(have) } else { 0 };
        let verified = checkable && missing == 0 && !raw.incomplete;
        if kind == Kind::File && !verified && !(raw.alive && size == 0 && raw.exts.is_empty()) {
            notes |= NOTE_UNVERIFIED;
        }
        let cand = Candidate {
            generation: raw.life,
            origin: raw.origin,
            kind,
            name: placeholder_name(raw.ino.min(u64::from(u32::MAX)) as u32),
            size,
            mode: if raw.mode != 0 { raw.mode } else if kind == Kind::Folder { 0o040_755 } else { 0o100_644 },
            uid: raw.uid,
            gid: raw.gid,
            atime: raw.atime,
            mtime: raw.mtime,
            ctime: raw.ctime,
            dtime: raw.dtime,
            notes,
            ..Candidate::blank()
        };
        Work {
            raw,
            cand,
            pieces: Vec::new(),
            lost: Vec::new(),
            missing,
            verified,
        }
    }

    /// Splits the extents of `w` into the blocks that can be read and those
    /// that cannot, and sets the state and the confidence.
    fn judge(&self, ctx: &Ctx, w: &mut Work) {
        let sb = &self.fs.vol.sb;
        let bs = sb.bs() as u64;
        let size_blocks = w.cand.size.div_ceil(bs);
        let rt = w.cand.has_note(NOTE_REALTIME);
        let mut pieces: Vec<XExt> = Vec::new();
        let (mut total, mut lost) = (0u64, 0u64);
        let mut shared_used = false;
        let mut meta_skipped = false;
        for e in &w.raw.exts {
            if e.off >= size_blocks {
                continue;
            }
            let len = e.len.min(size_blocks - e.off);
            if e.unwritten {
                pieces.push(XExt { off: e.off, block: e.block, len, unwritten: true, lost: false });
                continue;
            }
            total += len;
            let (s, end) = (e.block, e.block + len);
            let good = if rt { Vec::new() } else { self.good_ranges(ctx, w, s, end, &mut shared_used, &mut meta_skipped) };
            let mut at = s;
            for (gs, ge) in good.into_iter().chain(std::iter::once((end, end))) {
                if gs > at {
                    lost += gs - at;
                    pieces.push(XExt { off: e.off + (at - s), block: at, len: gs - at, unwritten: false, lost: true });
                }
                if ge > gs {
                    pieces.push(XExt { off: e.off + (gs - s), block: gs, len: ge - gs, unwritten: false, lost: false });
                }
                at = ge.max(at);
            }
        }
        let c = &mut w.cand;
        c.blocks_total = total;
        c.blocks_lost = lost + w.missing;
        c.notes &= !(NOTE_CONFLICT | NOTE_SHARED);
        if lost > 0 && !w.lost.is_empty() {
            c.notes |= NOTE_CONFLICT;
        }
        if shared_used {
            c.notes |= NOTE_SHARED;
        }
        if meta_skipped {
            c.notes |= NOTE_UNVERIFIED;
        }
        w.pieces = pieces;
        let all_gone = total > 0 && lost + w.missing >= total;
        c.state = if c.kind == Kind::Folder {
            // A folder has nothing to copy: its shell is as sure as the copy it came from.
            if w.raw.alive { State::Recoverable } else { State::MetadataOnly }
        } else {
            let empty = w.raw.alive && !w.raw.incomplete && w.missing == 0 && !rt && (c.size == 0 || w.verified);
            crate::undel_core::state_of(total, empty, all_gone, lost > 0 || w.missing > 0 || w.raw.incomplete)
        };
        c.confidence = match c.state {
            State::Recoverable => {
                let mut v = 100i32 - crate::undel_core::note_penalties(c.notes);
                if c.notes & NOTE_SHARED != 0 {
                    v -= 5;
                }
                if w.raw.origin == Origin::Log {
                    v -= 5;
                }
                if w.raw.log_unsure {
                    v -= 10;
                }
                if w.raw.origin == Origin::FreeSpace {
                    v -= crate::undel_core::PENALTY_FREE_SPACE;
                }
                if w.raw.unlinked && w.raw.on_list {
                    v += 5;
                }
                crate::undel_core::whole_confidence(v)
            }
            State::Partial => {
                let good = total.saturating_sub(lost + w.missing);
                crate::undel_core::partial_confidence(good, total)
            }
            State::MetadataOnly => 0,
        };
    }

    /// The intact parts of `[s, e)` for the file in `w`.
    fn good_ranges(
        &self,
        ctx: &Ctx,
        w: &Work,
        s: u64,
        e: u64,
        shared_used: &mut bool,
        meta_skipped: &mut bool,
    ) -> Vec<(u64, u64)> {
        let (Some(free), Some(claims)) = (&ctx.free, &ctx.claims) else {
            return Vec::new();
        };
        let ino = w.raw.ino;
        let here = [(s, e)];
        let fr = clip(free, s, e);
        let mut good = if w.raw.unlinked {
            // Still allocated: intact while nobody else owns the blocks.
            let others = merged(claims.over(s, e).filter(|c| c.2 != ino).map(|c| (c.0, c.1)).collect());
            subtract(&subtract(&here, &fr), &others)
        } else {
            // A reflinked live file that existed before the deletion and
            // holds the same blocks shares them with this one: removing
            // this file left them to it, unchanged.
            let delta = w.raw.exts.iter().find(|x| x.block == s).map(|x| i128::from(x.block) - i128::from(x.off));
            let (older, other): (Claims, Claims) = claims.over(s, e).partition(|c| {
                w.cand.dtime != 0 && delta.is_some_and(|d| self.reflinked_before(ctx, c.2, w.cand.dtime, d, (c.0, c.1)))
            });
            let taken = merged(other.iter().map(|c| (c.0, c.1)).collect());
            let mut g = subtract(&fr, &taken);
            let mut sh = clip(&ctx.shared, s, e);
            sh.extend(older.iter().flat_map(|c| clip(&[(c.0, c.1)], s, e)));
            let sh = subtract(&subtract(&merged(sh), &fr), &taken);
            if !sh.is_empty() {
                *shared_used = true;
                g.extend(sh);
                g = merged(g);
            }
            g
        };
        good = subtract(&good, &w.lost);
        if self.fs.vol.sb.crc() && !w.raw.unlinked {
            let (over, skipped) = self.overwritten_by_metadata(ctx, &good);
            *meta_skipped |= skipped;
            good = subtract(&good, &over);
        }
        good
    }

    /// Whether live inode `ino` is a reflink sibling of a file deleted at
    /// `time`: it was created before, and maps the blocks of `claim` at the
    /// same distance from the start of the file (`delta`: block minus file
    /// offset) as the deleted file did. Removing the deleted file left the
    /// blocks to it, unchanged.
    fn reflinked_before(&self, ctx: &Ctx, ino: u64, time: u32, delta: i128, claim: (u64, u64)) -> bool {
        let mut cache = ctx.siblings.borrow_mut();
        let vol = &self.fs.vol;
        let (born, exts) = cache.entry(ino).or_insert_with(|| match vol.read_inode(ino) {
            Ok(i) if i.version() == 3 => {
                let map = vol.fork_map(&i, false).unwrap_or_default();
                (
                    stamp(&i, DI_CRTIME).max(1),
                    map.iter().map(|e| (e.block, e.block + e.len, i128::from(e.block) - i128::from(e.off))).collect(),
                )
            }
            _ => (0, Vec::new()),
        });
        *born != 0 && *born < time && exts.iter().any(|&(s, e, d)| s < claim.1 && e > claim.0 && d == delta)
    }

    /// The blocks among `ranges` that now hold a metadata block of their own
    /// address (they were reused and freed again). Second value: the
    /// checking budget ran out.
    fn overwritten_by_metadata(&self, ctx: &Ctx, ranges: &[(u64, u64)]) -> (Vec<(u64, u64)>, bool) {
        let vol = &self.fs.vol;
        let sb = &vol.sb;
        let bs = sb.bs();
        let mut out = Vec::new();
        for &(s, e) in ranges {
            let mut at = s;
            while at < e {
                let n = 256u64.min(e - at);
                let need = n * bs as u64;
                if ctx.meta_left.get() < need {
                    return (out, true);
                }
                ctx.meta_left.set(ctx.meta_left.get() - need);
                let Ok(buf) = vol.read_vec(sb.fsb_to_byte(at), need as usize) else {
                    out.push((at, at + n));
                    at += n;
                    continue;
                };
                for j in 0..n {
                    let b = &buf[j as usize * bs..(j as usize + 1) * bs];
                    if is_own_metadata(sb, b, at + j) {
                        out.push((at + j, at + j + 1));
                    }
                }
                at += n;
            }
        }
        (merged(out), false)
    }

    /// Names, folders, numbers.
    fn name_all(&mut self, mut works: Vec<Work>, t: &Tables, found: &Found, swept: Swept) -> Vec<Candidate> {
        let vol = &self.fs.vol;
        let sb = &vol.sb;
        works.sort_by_key(|w| (w.raw.ino, w.raw.life));
        let wanted_low: HashSet<u32> = works.iter().map(|w| w.raw.ino as u32).collect();
        // Every name seen.
        let mut all: Vec<Entry> = Vec::new();
        all.extend(found.names.iter().cloned());
        all.extend(swept.names);
        let mut up: HashMap<u64, (u64, Vec<u8>)> = HashMap::new();
        let live_set: HashSet<u64> = t.live_dirs.iter().copied().collect();
        if t.live_dirs.len() > MAX_LIVE_DIRS {
            self.warnings.push("there are too many folders: some deleted files may be listed without their path".into());
        }
        for &d in t.live_dirs.iter().take(MAX_LIVE_DIRS) {
            let Ok(i) = vol.read_inode(d) else { continue };
            for e in vol.dir_entries(&i).unwrap_or_default() {
                if live_set.contains(&e.ino) {
                    up.insert(e.ino, (d, e.name));
                }
            }
            if i.format() == FMT_LOCAL {
                let end = (i.size() as usize).min(i.dfork().len());
                dir::scan_shortform(sb, i.dfork(), end, d, &|ino| wanted_low.contains(&(ino as u32)), &mut all);
            } else if let Ok(map) = vol.fork_map(&i, false)
                && let Ok(blocks) = vol.dir_data_blocks(&i, &map)
            {
                for (_, b) in blocks {
                    dir::scan_block(sb, &b, d, true, &mut all);
                }
            }
        }
        // What a freed short-form folder still holds in its fork.
        for w in works.iter().filter(|w| w.raw.mode == 0 && w.raw.origin == Origin::InodeTable) {
            if let Ok(i) = vol.read_inode(w.raw.ino) {
                dir::scan_shortform(sb, i.dfork(), 0, w.raw.ino, &|ino| wanted_low.contains(&(ino as u32)), &mut all);
            }
        }
        let ev = index_names(all.into_iter().filter(|e| wanted_low.contains(&(e.ino as u32))));
        // Numbers and folders.
        let owners: HashSet<u64> = swept.owners.iter().copied().collect();
        let root = sb.rootino;
        let live_path = |d: u64| {
            crate::undel_nat::path_to_root(d, 64, |d| {
                if d == root {
                    return Some(None);
                }
                let (pp, name) = up.get(&d)?;
                Some(Some((*pp, String::from_utf8_lossy(name).into_owned())))
            })
        };
        let mut live_dirs: Vec<Option<String>> = vec![None; works.len()];
        for (i, w) in works.iter_mut().enumerate() {
            w.cand.ino = (i + 1) as u32;
            if owners.contains(&w.raw.ino) && w.raw.kind.is_none_or(|k| k == Kind::File) && w.raw.kind_guess {
                w.cand.kind = Kind::Folder;
            }
        }
        let mut parents: Vec<Option<u64>> = vec![None; works.len()];
        for (i, w) in works.iter_mut().enumerate() {
            let real = w.raw.ino;
            let Some(list) = ev.get(&(real as u32)) else { continue };
            let usable: Vec<&Entry> = list.iter().filter(|e| (!e.full || e.ino == real) && e.parent != real).collect();
            if w.raw.kind_guess && let Some(e) = usable.iter().max_by_key(|e| e.weight).filter(|e| e.ftype == 1 || e.ftype == 2) {
                w.cand.kind = if e.ftype == 2 { Kind::Folder } else { Kind::File };
            }
            let want = if w.cand.kind == Kind::Folder { 2u8 } else { 1u8 };
            let pick = usable
                .iter()
                .enumerate()
                .filter(|(_, e)| e.ftype == 0 || e.ftype == want)
                .max_by_key(|(k, e)| (e.weight, *k))
                .map(|(_, e)| *e);
            if let Some(e) = pick {
                w.cand.name = String::from_utf8_lossy(&e.name).into_owned();
                w.cand.name_known = true;
                if e.weight < dir::W_OLD_BLOCK {
                    w.cand.notes |= crate::undel_xf::NOTE_NAME_GUESS;
                }
                parents[i] = (e.parent != 0).then_some(e.parent);
            }
        }
        let folder_of: HashMap<u64, usize> = works
            .iter()
            .enumerate()
            .filter(|(_, w)| w.cand.kind == Kind::Folder)
            .map(|(i, w)| (w.raw.ino, i))
            .collect();
        for (i, p) in parents.iter().enumerate() {
            let Some(p) = *p else { continue };
            if let Some(&j) = folder_of.get(&p).filter(|&&j| j != i) {
                works[i].cand.parent = (j + 1) as u32;
            } else {
                live_dirs[i] = live_path(p);
            }
        }
        let mut out: Vec<Candidate> = Vec::with_capacity(works.len());
        for w in works {
            let mut c = w.cand;
            c.native = native(w.pieces);
            if w.raw.kind_guess && w.raw.kind.is_none() {
                c.notes |= NOTE_KIND_GUESS;
            }
            out.push(c);
        }
        link_dirs(&mut out, &live_dirs);
        out
    }
}

/// Whether a block of a V5 volume holds a metadata block that names this very
/// block as its own address (so it was reused for metadata after the file).
fn is_own_metadata(sb: &crate::fs_xfs::Sb, b: &[u8], fsb: u64) -> bool {
    let daddr = sb.fsb_to_byte(fsb) >> 9;
    let at = match be32(b, 0) {
        DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC => 8,
        magic::ABTB3 | magic::ABTC3 | magic::IBT3 | magic::FIBT3 | magic::RMAP3 | magic::REFC3 => 16,
        magic::BMAP3 => 24,
        _ => 0,
    };
    if at != 0 && be64(b, at) == daddr {
        return true;
    }
    let isz = usize::from(sb.inodesize);
    let (agno, agbno) = (sb.fsb_agno(fsb), sb.fsb_agbno(fsb));
    (0..usize::from(sb.inopblock)).any(|k| {
        let raw = &b[k * isz..(k + 1) * isz];
        let ino = sb.agino_to_ino(agno, (agbno << sb.inopblog) | k as u32);
        be16(raw, 0) == DINODE_MAGIC && raw[4] == 3 && be64(raw, DI_INO) == ino
    })
}
