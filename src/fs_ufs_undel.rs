//! Deleted file recovery for UFS1 and UFS2 (FreeBSD, NetBSD, OpenBSD; any
//! byte order). Read only.
//!
//! What the systems leave of a removed file: `ufs_inactive` truncates it
//! (block pointers and size go to zero), frees the inode (the mode goes to
//! zero; owner, times and generation stay) and the directory entry is
//! unlinked (its name stays in the slack of the entry before it, or, for the
//! first entry of a 512 byte chunk, with the inode number set to zero). So:
//! - the **freed inode** gives owner, times (the change time is when it was
//!   removed) and, on a system that does not clear them, its block pointers;
//! - the **directory slack** gives the name and the folder (the inode number
//!   too, unless the entry was first in its chunk);
//! - the **soft updates journal** (`.sujournal`) gives, while its records
//!   have not been overwritten, the sizes and the blocks the file had
//!   (new-block, free-block, truncate and reference records), and the inode
//!   behind a zeroed directory entry (through its offset in the folder).
//!
//! A file is "recoverable" only when it has a verified list of every block
//! and size, and all its fragments are free in the cylinder group bitmaps and
//! used by no live inode (indirect blocks and fragments included); fragments
//! taken now are zeros in the copy. With nothing else than the inode the
//! result is "metadata only", as no content pointer survives.

use super::dir::{record, reclen_ok, Raw};
use super::alloc::Cg;
use super::dir::{DIRBLKSIZ, MAXNAMLEN, dirsiz};
use super::inode::{Dinode, IFDIR, IFMT, IFREG, NDADDR};
use super::undel_log::{OldEntry, OldIno, OldLog};
use super::UfsFs;
use crate::fs_core::{FsError, Result};
use crate::undel_core::{Candidate, Kind, Native, Origin, Phase, Progress, Scan, State, Step, Undelete, WriteReport};
use crate::undel_nat::{
    Claim, Piece, Src, NOTE_AS_OF_COPY, NOTE_FROM_JOURNAL, NOTE_NAME_SLACK, NOTE_REUSE_UNKNOWN, Plan, Ranges, blank, carve, conflicts, finish,
    meets, unnamed, verdict, write_plan,
};
use std::collections::{BTreeMap, HashMap};

/// Journal operations (`JOP_*`).
const REFADD: u32 = 1;
const REFREM: u32 = 2;
const NEWBLK: u32 = 3;
const FREEBLK: u32 = 4;
const SBDIRTY: u32 = 7;
/// Bytes of one journal record and of a segment header.
const REC: usize = 32;
const JBSIZE: usize = 512;
/// Records in one block of a journal segment.
const PER_BLOCK: usize = (JBSIZE - REC) / REC;
/// Largest journal read (bytes) and largest directory scanned.
const MAX_JOURNAL: u64 = 256 << 20;
const MAX_DIR: u64 = 64 << 20;
/// Most block pointers read from one freed inode.
const MAX_PTRS: u64 = 1 << 21;

/// A directory entry that was unlinked.
#[derive(Clone)]
pub(super) struct Remnant {
    pub dir: u32,
    pub off: u64,
    pub ino: u32,
    pub name: Vec<u8>,
    pub dtype: u8,
}

/// What the journal knows of an inode.
#[derive(Default, Clone)]
struct Jino {
    /// lbn -> (frags, blkno, seq)
    blocks: BTreeMap<u64, (u32, u64, u64)>,
    parent: Option<(u64, u32)>,
    diroff: u64,
    mode: u16,
}

/// State of one walk over the pointers of an inode.
struct Walk {
    size: u64,
    lbn: u64,
    seen: u64,
    out: Vec<(u64, u64, u64)>,
    meta: Vec<(u64, u64)>,
}

impl Walk {
    /// Fragments of logical block `lbn` (a whole block when the size is gone).
    fn frags_of(&self, sb: &super::sb::Super, lbn: u64) -> u64 {
        if self.size == 0 { sb.frag } else { sb.blksize(self.size, lbn).div_ceil(sb.fsize).max(1) }
    }
}

/// Where the content of a candidate comes from.
struct Content {
    plan: Plan,
}

/// Who uses which fragments now.
struct Use<'a> {
    fs: &'a UfsFs,
    cgs: HashMap<u64, Cg>,
}

impl Use<'_> {
    /// Group `c` and its bitmaps, read once. `None` if it cannot be read.
    fn cg(&mut self, c: u64) -> Option<&Cg> {
        let sb = &self.fs.sb;
        if !self.cgs.contains_key(&c) {
            let mut raw = vec![0u8; sb.cgsize as usize];
            self.fs.read_at(sb.cgtod(c) * sb.fsize, &mut raw).ok()?;
            self.cgs.insert(c, Cg::parse(sb, c, raw, false).ok()?);
        }
        self.cgs.get(&c)
    }

    /// Whether fragment `f` is free in its group's bitmap.
    fn free(&mut self, f: u64) -> bool {
        let sb = &self.fs.sb;
        if f >= sb.size {
            return false;
        }
        let (c, at) = (f / sb.fpg, f % sb.fpg);
        self.cg(c).is_some_and(|g| g.frag_free(at))
    }

    fn inode_used(&mut self, ino: u64) -> bool {
        let sb = &self.fs.sb;
        let (c, at) = (ino / sb.ipg, ino % sb.ipg);
        self.cg(c).is_none_or(|g| g.inode_used(at))
    }
}

impl UfsFs {
    /// Every (lbn, fragment address, fragments) of the pointers of an inode,
    /// indirect blocks included (their own addresses go to `meta`). Bounded.
    pub(super) fn pointers(&self, d: &Dinode, meta: &mut Vec<(u64, u64)>, old: Option<(&OldLog, u64)>) -> Vec<(u64, u64, u64)> {
        let sb = &self.sb;
        let mut w = Walk { size: d.size(), lbn: 0, seen: 0, out: Vec::new(), meta: Vec::new() };
        for i in 0..NDADDR {
            let a = d.db(i);
            if a != 0 && a < sb.size {
                w.out.push((i as u64, a, w.frags_of(sb, i as u64)));
            }
        }
        let mut span = sb.nindir;
        let mut first = NDADDR as u64;
        for level in 0..3u32 {
            let a = d.ib(level as usize);
            if a != 0 && a < sb.size {
                w.lbn = first;
                self.walk_indirect(&mut w, a, level, old);
            }
            first = first.saturating_add(span);
            span = span.saturating_mul(sb.nindir);
        }
        meta.append(&mut w.meta);
        w.out
    }

    fn walk_indirect(&self, w: &mut Walk, addr: u64, level: u32, old: Option<(&OldLog, u64)>) {
        let sb = &self.sb;
        w.seen += 1;
        if w.seen > MAX_PTRS || addr >= sb.size {
            return;
        }
        w.meta.push((addr, sb.frag));
        let Some(blk) = self.pointer_block(addr, old) else { return };
        for i in 0..sb.nindir {
            let p = self.ptr_at(&blk, i);
            if p == 0 || p >= sb.size {
                w.lbn = w.lbn.saturating_add(sb.nindir.saturating_pow(level));
            } else if level == 0 {
                w.out.push((w.lbn, p, w.frags_of(sb, w.lbn)));
                w.lbn += 1;
            } else {
                self.walk_indirect(w, p, level - 1, old);
            }
            if w.out.len() as u64 > MAX_PTRS {
                return;
            }
        }
    }

    /// The pointer block at `addr`: with an older log, its copy (older than
    /// `before`) that has the most pointers, since a block that was cleared
    /// to be freed has none; else what is on disk.
    fn pointer_block(&self, addr: u64, old: Option<(&OldLog, u64)>) -> Option<std::sync::Arc<Vec<u8>>> {
        let sb = &self.sb;
        if let Some((log, before)) = old {
            let a = addr * sb.fsize;
            let mut best: Option<(u64, u64, Vec<u8>)> = None;
            for c in log.overlapping(a, a + sb.bsize).filter(|c| c.vol <= a && c.vol + c.len >= a + sb.bsize && c.order < before) {
                let mut b = vec![0u8; sb.bsize as usize];
                if self.read_raw(c.src + (a - c.vol), &mut b).is_err() {
                    continue;
                }
                let used = (0..sb.nindir).filter(|&i| self.ptr_at(&b, i) != 0).count() as u64;
                if best.as_ref().is_none_or(|x| (used, c.order) > (x.0, x.1)) {
                    best = Some((used, c.order, b));
                }
            }
            if let Some((used, _, b)) = best
                && used > 0
            {
                return Some(std::sync::Arc::new(b));
            }
        }
        self.indirect(addr).ok()
    }

    /// Reads a whole directory (bounded).
    fn read_dir_bytes(&self, d: &Dinode) -> Option<Vec<u8>> {
        let size = d.size();
        if size == 0 || size > MAX_DIR {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        (self.read_range(d, 0, &mut buf).ok()? == buf.len()).then_some(buf)
    }

    /// Entries (live ones as (ino, name, off)) and remnants of a directory image.
    pub(super) fn dir_scan(&self, img: &[u8], dir: u32, live: &mut Vec<(u32, Vec<u8>, u8, u64)>, gone: &mut Vec<Remnant>) {
        let e = self.sb.e;
        let old = self.old_dirs();
        let maxino = self.sb.max_inode();
        let name_ok = |c: &[u8], p: usize, n: usize| {
            n > 0 && n <= MAXNAMLEN && p + 8 + n < c.len() && c[p + 8..p + 8 + n].iter().all(|&b| b != 0 && b != b'/') && c[p + 8 + n] == 0
        };
        for (ci, chunk) in img.chunks(DIRBLKSIZ).enumerate() {
            if chunk.len() < DIRBLKSIZ {
                break;
            }
            let base = (ci * DIRBLKSIZ) as u64;
            let mut p = 0usize;
            let mut guard = 0;
            while p + 8 <= chunk.len() && guard < DIRBLKSIZ {
                guard += 1;
                let Some(Raw { ino, reclen, namlen, dtype }) = record(chunk, p, e, old) else { break };
                if !reclen_ok(p, reclen, chunk.len()) {
                    break;
                }
                let used = if ino != 0 || namlen > 0 { dirsiz(namlen).min(reclen) } else { 8 };
                if ino != 0 && name_ok(chunk, p, namlen) {
                    live.push((ino, chunk[p + 8..p + 8 + namlen].to_vec(), dtype, base + p as u64));
                } else if ino == 0 && name_ok(chunk, p, namlen) && dirsiz(namlen) <= reclen {
                    gone.push(Remnant { dir, off: base + p as u64, ino: 0, name: chunk[p + 8..p + 8 + namlen].to_vec(), dtype });
                }
                // Entries unlinked into the slack of this one.
                let mut q = p + used;
                let end = p + reclen;
                let mut inner = 0;
                while q + 12 <= end && inner < DIRBLKSIZ {
                    inner += 1;
                    let Some(Raw { ino: i2, reclen: r2, namlen: n2, dtype: t2 }) = record(chunk, q, e, old) else { break };
                    if i2 != 0
                        && u64::from(i2) < maxino
                        && r2 >= 8
                        && r2 % 4 == 0
                        && q + dirsiz(n2) <= end
                        && name_ok(chunk, q, n2)
                    {
                        gone.push(Remnant { dir, off: base + q as u64, ino: i2, name: chunk[q + 8..q + 8 + n2].to_vec(), dtype: t2 });
                        // the entries removed after it were merged into its length: go on inside
                        q += dirsiz(n2);
                    } else {
                        q += 4;
                    }
                }
                p += reclen;
            }
        }
    }

    /// The records of the soft updates journal, by inode.
    fn read_journal(&self) -> (HashMap<u32, Jino>, u32) {
        let mut out: HashMap<u32, Jino> = HashMap::new();
        let Ok(root) = self.read_inode(super::ROOT_INO) else { return (out, 0) };
        let Ok(Some(ent)) = self.find_in_dir(&root, ".sujournal") else { return (out, 0) };
        let Ok(j) = self.read_inode(u64::from(ent.ino)) else { return (out, 0) };
        if j.size() == 0 || j.size() > MAX_JOURNAL {
            return (out, 0);
        }
        let mut buf = vec![0u8; j.size() as usize];
        if self.read_range(&j, 0, &mut buf).ok() != Some(buf.len()) {
            return (out, 0);
        }
        let e = self.sb.e;
        let maxino = self.sb.max_inode();
        let (mut at, mut segs) = (0usize, 0u32);
        while at + REC <= buf.len() {
            let seq = e.g64(&buf, at);
            let cnt = usize::from(e.g16(&buf, at + 16));
            let blocks = usize::from(e.g16(&buf, at + 18));
            let len = blocks * JBSIZE;
            if seq == 0 || blocks == 0 || len > 1 << 20 || at + len > buf.len() || cnt > blocks * PER_BLOCK {
                at += JBSIZE;
                continue;
            }
            // Every 512 byte block of a segment starts with its own copy of the
            // header and holds up to 15 records; the records of the segment run
            // through the blocks in order. FreeBSD leaves the checksum field at
            // zero, so a segment is accepted by its shape: the header repeats
            // and every record has a known operation and an inode of the volume.
            let seg = &buf[at..at + len];
            let recs: Vec<&[u8]> = (0..cnt)
                .map(|r| {
                    let o = (r / PER_BLOCK) * JBSIZE + REC + (r % PER_BLOCK) * REC;
                    &seg[o..o + REC]
                })
                .collect();
            let shaped = (0..blocks).all(|b| e.g64(seg, b * JBSIZE) == seq)
                && recs.iter().all(|rec| (REFADD..=SBDIRTY).contains(&e.g32(rec, 0)) && u64::from(e.g32(rec, 4)) < maxino);
            if !shaped {
                at += JBSIZE;
                continue;
            }
            segs += 1;
            for rec in recs {
                let (op, ino) = (e.g32(rec, 0), e.g32(rec, 4));
                if u64::from(ino) >= maxino {
                    continue;
                }
                let ji = out.entry(ino).or_default();
                match op {
                    REFADD | REFREM => {
                        // op, ino, parent, nlink u16, mode u16, diroff u64
                        if ji.parent.is_none_or(|p| p.0 <= seq) {
                            ji.parent = Some((seq, e.g32(rec, 8)));
                            ji.diroff = e.g64(rec, 16);
                        }
                        ji.mode = e.g16(rec, 14);
                    }
                    NEWBLK | FREEBLK => {
                        // op, ino, blkno u64, lbn u64, frags u32
                        let (blkno, lbn, frags) = (e.g64(rec, 8), e.g64(rec, 16), e.g32(rec, 24));
                        if lbn < (1 << 40) && blkno < self.sb.size && frags > 0 && u64::from(frags) <= self.sb.frag {
                            let better = ji.blocks.get(&lbn).is_none_or(|b| (frags, seq) > (b.0, b.2));
                            if better {
                                ji.blocks.insert(lbn, (frags, blkno, seq));
                            }
                        }
                    }
                    _ => {}
                }
            }
            at += len;
        }
        (out, segs)
    }

    /// The inode of the reference at (folder, offset) the journal saw last.
    fn journal_refs(j: &HashMap<u32, Jino>) -> HashMap<(u32, u64), u32> {
        j.iter().filter_map(|(&i, v)| v.parent.map(|p| ((p.1, v.diroff), i))).collect()
    }
}

/// A file or folder that was deleted, with what is known of it.
struct Gone {
    ino: u32,
    name: Option<Vec<u8>>,
    parent: u32,
    dtype: u8,
    from_slack: bool,
    /// The name or the folder come from an older copy of a directory block.
    name_from_log: bool,
    /// The newest older copy of the inode the journal holds.
    old: Option<OldIno>,
    /// The inode number is in use again, by another file.
    reused: bool,
    /// Generation of the folder `parent` when it comes from an older copy of a directory.
    pgen: Option<u32>,
}

/// What the pass over the live inodes found.
#[derive(Default)]
struct LiveScan {
    /// Fragments in use by live files.
    live: Ranges,
    /// Name and folder of every live inode, by number.
    live_dirs: HashMap<u32, (u32, Vec<u8>)>,
    remnants: Vec<Remnant>,
    freed: Vec<(u32, Dinode)>,
    /// (fragment, fragments, folder, logical block, folder generation) of every directory block
    dirblocks: Vec<(u64, u64, u32, u64, u32)>,
    stopped: bool,
}

impl LiveScan {
    fn freed_inodes(&self) -> HashMap<u32, &Dinode> {
        self.freed.iter().map(|(i, d)| (*i, d)).collect()
    }
}

/// What the journal and the older copies on the volume say.
struct Older<'a> {
    journal: &'a HashMap<u32, Jino>,
    log: Option<&'a OldLog>,
    inodes: &'a HashMap<(u32, u32), OldIno>,
    entries: &'a [OldEntry],
}

/// The blocks a deleted file claims.
struct Entry {
    blocks: Vec<(u64, u64, u64)>,
    size: u64,
    size_known: bool,
    from_log: bool,
}

/// What is left of a deleted file's fragments.
#[derive(Default)]
struct Fragments {
    /// (file offset, length) of the data that is gone.
    lost: Vec<(u64, u64)>,
    lost_frags: u64,
    /// (file offset, offset in the source, length) of the listed blocks.
    runs: Vec<(u64, u64, u64)>,
    covered: u64,
    /// Runs the journal holds the content of (file offset, offset in the source, length).
    from_copy: Vec<(u64, u64, u64)>,
}

/// The deleted candidates and how to tell their folders.
struct Judged {
    list: Vec<Candidate>,
    /// Folder candidates by number.
    by_cand: HashMap<u32, u32>,
    /// Every folder candidate by (inode, generation).
    by_gen: HashMap<(u32, u32), u32>,
    pgens: Vec<Option<u32>>,
}

/// The freed inode of a candidate, unless it is another incarnation of the number.
fn freed_of<'a>(inode_of: &HashMap<u32, &'a Dinode>, g: &Gone) -> Option<&'a Dinode> {
    inode_of.get(&g.ino).copied().filter(|d| g.old.as_ref().is_none_or(|o| o.d.generation() == d.generation()))
}

impl UfsFs {
    fn scan_ufs(&self, progress: Progress<'_>) -> Result<Scan> {
        let mut scan = Scan::default();
        if !progress(Step::Phase(Phase::Live)) {
            scan.cancelled = true;
            return Ok(scan);
        }
        let mut u = Use { fs: self, cgs: HashMap::new() };
        let mut live = self.scan_live(&mut u, progress);
        if live.stopped {
            scan.cancelled = true;
        }
        if !progress(Step::Phase(Phase::Older)) {
            scan.cancelled = true;
        }
        let (journal, segs) = self.read_journal();
        if segs > 0 {
            scan.journal = Some(crate::undel_core::JournalInfo { transactions: segs, fast_commit_records: 0 });
        }
        // Older copies the WAPBL log or the gjournal journal still holds.
        let log = self.old_log();
        if let Some(l) = &log {
            scan.journal = Some(crate::undel_core::JournalInfo { transactions: segs + l.records, fast_commit_records: 0 });
        }
        let oldi = log.as_ref().map(|l| self.old_inodes(l)).unwrap_or_default();
        if let Some(l) = &log {
            for o in oldi.values().filter(|o| o.d.is_dir()) {
                let mut meta = Vec::new();
                for (lbn, a, n) in self.pointers(&o.d, &mut meta, Some((l, o.killed.unwrap_or(u64::MAX)))) {
                    live.dirblocks.push((a, n, o.d.ino as u32, lbn, o.d.generation()));
                }
            }
        }
        live.dirblocks.sort_unstable();
        live.dirblocks.dedup();
        let old_entries = log.as_ref().map(|l| self.old_entries(l, &live.dirblocks)).unwrap_or_default();
        let older = Older { journal: &journal, log: log.as_ref(), inodes: &oldi, entries: &old_entries };
        let gone = self.collect_gone(&mut u, &live, &older);
        if !progress(Step::Phase(Phase::Judging)) {
            scan.cancelled = true;
        }
        let mut judged = self.judge_gone(&mut u, &live, &older, &gone);
        self.wire_parents(&mut judged, &live.live_dirs);
        scan.candidates = finish(judged.list);
        Ok(scan)
    }

    /// Live inodes: their blocks, and their folders' entries.
    fn scan_live(&self, u: &mut Use<'_>, progress: Progress<'_>) -> LiveScan {
        let sb = &self.sb;
        let maxino = sb.max_inode();
        progress(Step::Total(maxino.saturating_mul(sb.isize)));
        let mut found = LiveScan::default();
        let LiveScan { live, live_dirs, remnants, freed, dirblocks, stopped } = &mut found;
        for ino in 2..maxino {
            if ino % 4096 == 0 && !progress(Step::Done(4096 * sb.isize)) {
                *stopped = true;
                break;
            }
            let c = ino / sb.ipg;
            let Ok(d) = self.read_inode_unchecked(ino) else { continue };
            if u.inode_used(ino) {
                if d.mode() == 0 {
                    continue;
                }
                let mut meta = Vec::new();
                for (lbn, a, n) in self.pointers(&d, &mut meta, None) {
                    live.add(a, n);
                    if d.is_dir() {
                        dirblocks.push((a, n, ino as u32, lbn, d.generation()));
                    }
                }
                meta.iter().for_each(|&(a, n)| live.add(a, n));
                if d.extsize() > 0 {
                    (0..crate::fs_ufs::inode::NXADDR).map(|i| d.extb(i)).filter(|&a| a != 0).for_each(|a| live.add(a, sb.frag));
                }
                if d.is_dir()
                    && let Some(img) = self.read_dir_bytes(&d)
                {
                    let mut entries = Vec::new();
                    self.dir_scan(&img, ino as u32, &mut entries, remnants);
                    for (i, name, ..) in entries {
                        if name != b"." && name != b".." {
                            live_dirs.entry(i).or_insert((ino as u32, name));
                        }
                    }
                }
            } else if d.mode() == 0 && c < u64::from(sb.ncg) {
                let t = d.times();
                if t[2].0 != 0 || t[1].0 != 0 {
                    freed.push((ino as u32, d));
                }
            }
        }
        found
    }

    /// The candidate inodes: freed ones, the journal's, the unlinked entries'.
    fn collect_gone(&self, u: &mut Use<'_>, live: &LiveScan, older: &Older<'_>) -> Vec<Gone> {
        let maxino = self.sb.max_inode();
        let Older { journal, inodes: oldi, entries: old_entries, .. } = *older;
        let refs = Self::journal_refs(journal);
        let old_at: HashMap<(u32, u64), &OldEntry> = old_entries.iter().map(|e| ((e.dir, e.off), e)).collect();
        // The inode of every unlinked entry.
        let mut by_ino: HashMap<u32, Remnant> = HashMap::new();
        for r in &live.remnants {
            let ino = if r.ino != 0 {
                r.ino
            } else {
                // an entry cleared in place: the journal's reference, or an older copy of the same entry
                let from_copy = old_at.get(&(r.dir, r.off)).filter(|e| e.name == r.name).map(|e| e.ino);
                refs.get(&(r.dir, r.off)).copied().or(from_copy).unwrap_or(0)
            };
            if ino > 2 && u64::from(ino) < maxino && !u.inode_used(u64::from(ino)) && !by_ino.contains_key(&ino) {
                by_ino.insert(ino, Remnant { ino, ..r.clone() });
            }
        }
        let mut old_of: HashMap<u32, Vec<&OldIno>> = HashMap::new();
        for ((ino, _), o) in oldi {
            old_of.entry(*ino).or_default().push(o);
        }
        // Candidate inodes: freed ones, the journal's, the unlinked entries'.
        let mut ids: Vec<u32> = live.freed.iter().map(|f| f.0).chain(by_ino.keys().copied()).collect();
        ids.extend(journal.iter().filter(|(i, j)| !j.blocks.is_empty() && **i > 2 && !u.inode_used(u64::from(**i))).map(|(i, _)| *i));
        ids.extend(old_of.keys().copied().filter(|&i| u64::from(i) < maxino));
        ids.sort_unstable();
        ids.dedup();
        let inode_of = live.freed_inodes();
        // The newest older entry of a name for an inode, from before `until`.
        let mut entries_of: HashMap<u32, Vec<&OldEntry>> = HashMap::new();
        for e in old_entries {
            entries_of.entry(e.ino).or_default().push(e);
        }
        let old_name = |ino: u32, until: u64| {
            entries_of.get(&ino).and_then(|v| v.iter().filter(|e| e.order <= until).max_by_key(|e| e.order).copied())
        };
        let mut gone: Vec<Gone> = Vec::new();
        for &ino in &ids {
            let used = u.inode_used(u64::from(ino));
            let live_gen = if used { self.read_inode_unchecked(u64::from(ino)).ok().map(|d| d.generation()) } else { None };
            let mut olds: Vec<&OldIno> = old_of.get(&ino).cloned().unwrap_or_default();
            olds.retain(|o| live_gen != Some(o.d.generation()));
            olds.sort_by_key(|o| o.order);
            let rem = if used { None } else { by_ino.get(&ino) };
            let freed_gen = inode_of.get(&ino).map(|d| d.generation());
            // one candidate per older incarnation, and the plain one when the freed inode is none of them
            let plain = !used && (olds.is_empty() || freed_gen.is_some_and(|g| olds.iter().all(|o| o.d.generation() != g)));
            let mut push = |old: Option<&OldIno>, last: bool| {
                let entry = old_name(ino, old.map_or(u64::MAX, |o| o.killed.unwrap_or(u64::MAX)));
                let slack = rem.filter(|_| last);
                gone.push(Gone {
                    ino,
                    name: slack.map(|r| r.name.clone()).or_else(|| entry.map(|e| e.name.clone())),
                    parent: slack.map(|r| r.dir).or_else(|| entry.map(|e| e.dir)).unwrap_or_else(|| {
                        journal.get(&ino).and_then(|j| j.parent).map_or(0, |p| p.1)
                    }),
                    dtype: slack.map(|r| r.dtype).or_else(|| entry.map(|e| e.dtype)).unwrap_or(0),
                    from_slack: slack.is_some(),
                    name_from_log: slack.is_none() && entry.is_some(),
                    old: old.cloned(),
                    reused: used,
                    pgen: if slack.is_none() { entry.map(|e| e.dgen) } else { None },
                });
            };
            for (k, o) in olds.iter().enumerate() {
                push(Some(o), k + 1 == olds.len() && !plain);
            }
            if plain {
                push(None, true);
            }
        }
        gone
    }

    /// The blocks a deleted file claims: by its freed inode, else by an older
    /// copy of it in the soft updates journal, else by the WAPBL journal.
    fn claimed_blocks(&self, g: &Gone, d: Option<&Dinode>, j: Option<&Jino>, log: Option<&OldLog>) -> Entry {
        let sb = &self.sb;
        let mut meta = Vec::new();
        let mut blocks: Vec<(u64, u64, u64)> = d.map(|d| self.pointers(d, &mut meta, None)).unwrap_or_default();
        let mut from_log = false;
        let mut size_ino = d.map_or(0, |d| d.size());
        if blocks.is_empty()
            && let (Some(o), Some(l)) = (&g.old, log)
        {
            blocks = self.pointers(&o.d, &mut meta, Some((l, o.killed.unwrap_or(u64::MAX))));
            from_log = !blocks.is_empty();
            size_ino = o.d.size();
        }
        if blocks.is_empty()
            && let Some(j) = j
        {
            blocks = j.blocks.iter().map(|(&l, &(f, a, _))| (l, a, u64::from(f))).collect();
            from_log = !blocks.is_empty();
        }
        let (size, size_known) = if size_ino != 0 {
            (size_ino, true)
        } else {
            let est = blocks.iter().map(|&(l, _, f)| l * sb.bsize + f * sb.fsize).max().unwrap_or(0);
            (est, false)
        };
        Entry { blocks, size, size_known, from_log }
    }

    /// Judges a deleted file's fragments and fills in `c` what can still be
    /// read of it.
    fn judge_file(
        &self,
        u: &mut Use<'_>,
        (live, log): (&Ranges, Option<&OldLog>),
        (e, taken, killed): (&Entry, &[(u64, u64)], Option<u64>),
        mut notes: u32,
        c: &mut Candidate,
    ) {
        let sb = &self.sb;
        let total_frags: u64 = e.blocks.iter().map(|b| b.2).sum();
            let Fragments { lost, lost_frags, runs, covered, from_copy } =
            self.judge_fragments(u, live, e, taken, log, killed);
        let bs = sb.bsize;
        // A file whose blocks are not all listed cannot be verified.
        let expected = e.size.div_ceil(bs);
        let whole = e.size_known && covered >= expected && !e.blocks.is_empty();
        if !whole && !e.blocks.is_empty() {
            notes |= crate::undel_core::NOTE_INCOMPLETE;
        }
        if !e.size_known {
            notes |= crate::undel_core::NOTE_SIZE_ESTIMATED;
        }
        if e.blocks.is_empty() {
            notes |= crate::undel_core::NOTE_UNVERIFIED;
        }
        if !taken.is_empty() && lost_frags > 0 {
            notes |= crate::undel_core::NOTE_CONFLICT;
        }
        let cap = if e.from_log { 80 } else { 85 };
        let (state, conf) = verdict(e.size, total_frags, lost_frags, whole, cap);
        c.size = e.size;
        c.blocks_total = total_frags;
        c.blocks_lost = lost_frags;
        c.state = if e.blocks.is_empty() { State::MetadataOnly } else { state };
        c.confidence = if e.blocks.is_empty() { 15 } else { conf };
        if c.state == State::Recoverable {
            notes |= NOTE_REUSE_UNKNOWN;
        }
        c.notes = notes;
        let mut pieces = carve(&runs, &lost);
        if !from_copy.is_empty() {
            pieces.retain(|p| !(matches!(p.src, Src::Lost) && from_copy.iter().any(|&(at, _, len)| p.at < at + len && at < p.at + p.len)));
            pieces.extend(from_copy.iter().map(|&(at, src, len)| Piece { at, len: len.min(e.size.saturating_sub(at)), src: Src::Disk(src) }));
            c.notes |= NOTE_FROM_JOURNAL | NOTE_AS_OF_COPY;
        }
        c.native = Native::new(Content { plan: Plan { size: e.size, pieces, unit: sb.fsize } });
    }

    /// Judges every candidate against what the live files and each other use.
    fn judge_gone(&self, u: &mut Use<'_>, live: &LiveScan, older: &Older<'_>, gone: &[Gone]) -> Judged {
        let Older { journal, log, .. } = *older;
        let inode_of = live.freed_inodes();
        // Claims on fragments, for the files that deleted ones fight over.
        let mut entries: Vec<Entry> = Vec::new();
        let mut claims: Vec<Claim> = Vec::new();
        for g in gone {
            let e = self.claimed_blocks(g, freed_of(&inode_of, g), journal.get(&g.ino), log);
            for &(_, a, n) in &e.blocks {
                claims.push(Claim { owner: entries.len(), start: a, len: n, time: 0 });
            }
            entries.push(e);
        }
        let (taken, _) = conflicts(&claims);
        let mut taken_by: Vec<Vec<(u64, u64)>> = vec![Vec::new(); entries.len()];
        for (cl, t) in claims.iter().zip(taken) {
            taken_by[cl.owner].extend(t);
        }
        let mut list = Vec::new();
        let mut by_cand: HashMap<u32, u32> = HashMap::new();
        // every folder candidate by (inode, generation)
        let mut by_gen: HashMap<(u32, u32), u32> = HashMap::new();
        let mut pgens: Vec<Option<u32>> = Vec::new();
        for (i, (g, e)) in gone.iter().zip(&entries).enumerate() {
            let d = freed_of(&inode_of, g).or(g.old.as_ref().map(|o| &o.d));
            let j = journal.get(&g.ino);
            let unlinked = log.and_then(|l| l.unlinked.get(&g.ino)).and_then(|m| u16::try_from(*m).ok());
            let mode = d.map(|d| d.mode()).filter(|m| *m != 0).or_else(|| j.map(|j| j.mode)).or(unlinked).unwrap_or(0);
            let is_dir = mode & IFMT == IFDIR || (mode == 0 && g.dtype == 4);
            let kind = if is_dir { Kind::Folder } else { Kind::File };
            let name = g.name.as_ref().map(|n| String::from_utf8_lossy(n).into_owned());
            let origin = if e.from_log { Origin::Log } else if d.is_some() && !e.blocks.is_empty() { Origin::InodeTable } else { Origin::Catalog };
            let mut c = blank(i as u32 + 1, kind, &name.clone().unwrap_or_else(|| unnamed(u64::from(g.ino))), origin);
            c.name_known = name.is_some();
            if !g.reused {
                by_cand.insert(g.ino, c.ino);
            }
            if kind == Kind::Folder {
                by_gen.insert((g.ino, d.map_or(0, |d| d.generation())), c.ino);
            }
            pgens.push(g.pgen);
            c.generation = d.map_or(0, |d| d.generation());
            c.mode = if mode != 0 { mode } else if is_dir { IFDIR } else { IFREG };
            if let Some(d) = d {
                c.uid = d.uid();
                c.gid = d.gid();
                let t = d.times();
                let s = |x: (i64, u32)| u32::try_from(x.0.max(0)).unwrap_or(u32::MAX);
                c.atime = s(t[0]);
                c.mtime = s(t[1]);
                c.ctime = s(t[2]);
                c.dtime = s(t[2]);
            }
            let mut notes = 0u32;
            if g.from_slack {
                notes |= NOTE_NAME_SLACK;
            }
            if e.from_log || g.name_from_log {
                notes |= NOTE_FROM_JOURNAL | NOTE_AS_OF_COPY;
            }
            c.parent = g.parent;
            c.confidence = 30;
            if kind == Kind::Folder {
                c.state = State::Recoverable;
                c.notes = notes;
                list.push(c);
                continue;
            }
            let claim = (e, &taken_by[i][..], g.old.as_ref().and_then(|o| o.killed));
            self.judge_file(u, (&live.live, log), claim, notes, &mut c);
            list.push(c);
        }
        Judged { list, by_cand, by_gen, pgens }
    }

    /// Folders above: deleted ones, or live ones.
    fn wire_parents(&self, judged: &mut Judged, live_dirs: &HashMap<u32, (u32, Vec<u8>)>) {
        let Judged { list, by_cand, by_gen, pgens } = judged;
        let path_of = |mut ino: u32| -> Option<String> {
            let mut names: Vec<String> = Vec::new();
            for _ in 0..crate::undel_nat::MAX_DEPTH {
                if u64::from(ino) == super::ROOT_INO {
                    return Some(names.iter().rev().fold(String::new(), |p, n| format!("{p}/{n}")));
                }
                let (p, n) = live_dirs.get(&ino)?;
                names.push(String::from_utf8_lossy(n).into_owned());
                ino = *p;
            }
            None
        };
        for (c, pg) in list.iter_mut().zip(pgens.iter()) {
            let up = c.parent;
            // a folder known from an older copy of a directory is that incarnation of the number
            let hit = match pg {
                Some(g) => by_gen.get(&(up, *g)),
                None => by_cand.get(&up),
            };
            match hit {
                Some(&pn) if pn != c.ino => c.parent = pn,
                _ => {
                    c.parent = 0;
                    let live_same = pg.is_none_or(|g| self.read_inode_unchecked(u64::from(up)).is_ok_and(|d| d.generation() == g));
                    c.dir = if up == 0 || !live_same { None } else { path_of(up) };
                }
            }
        }
    }

    /// Which of a candidate's fragments are still its own; `taken` are the
    /// ones another candidate has the better claim to.
    fn judge_fragments(&self, u: &mut Use<'_>, live: &Ranges, e: &Entry, taken: &[(u64, u64)], log: Option<&OldLog>, killed: Option<u64>) -> Fragments {
        let sb = &self.sb;
        let bs = sb.bsize;
        let mut lost: Vec<(u64, u64)> = Vec::new();
        let mut lost_frags = 0u64;
        let mut runs: Vec<(u64, u64, u64)> = Vec::new();
        let mut covered = 0u64;
        // Runs the journal holds the content of (file offset, offset in the source, length).
        let mut from_copy: Vec<(u64, u64, u64)> = Vec::new();
        for &(lbn, addr, n) in &e.blocks {
            let off = lbn * bs;
            let mut bad: Option<u64> = None;
            for k in 0..=n {
                let isbad = k < n && (!u.free(addr + k) || live.meets(addr + k, 1) || meets(taken, addr + k, 1));
                match (isbad, bad) {
                    (true, None) => bad = Some(k),
                    (false, Some(s)) => {
                        lost.push((off + s * sb.fsize, (k - s) * sb.fsize));
                        // gjournal journals the data too: its copy from before the removal
                        let (a, z) = ((addr + s) * sb.fsize, (addr + k) * sb.fsize);
                        let copy = log.filter(|l| l.data_in_log).zip(killed).and_then(|(l, kd)| l.copy_of(a, z, kd));
                        if let Some(cp) = copy {
                            from_copy.push((off + s * sb.fsize, cp.src + (a - cp.vol), z - a));
                        } else {
                            lost_frags += k - s;
                        }
                        bad = None;
                    }
                    _ => {}
                }
            }
            let len = (n * sb.fsize).min(e.size.saturating_sub(off));
            if len > 0 {
                runs.push((off, addr * sb.fsize, len));
                covered += len.div_ceil(bs);
            }
        }
        Fragments { lost, lost_frags, runs, covered, from_copy }
    }

    fn write_ufs(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        let Some(ct) = c.content::<Content>("ufs")? else {
            return Ok(WriteReport::default());
        };
        let read = |off: u64, buf: &mut [u8]| -> Result<()> {
            // the volume, or the journal area behind it (copies kept by gjournal)
            let end = self.src.size().map_or(self.sb.size * self.sb.fsize, |n| n.saturating_sub(self.base));
            if off.saturating_add(buf.len() as u64) > end {
                return Err(FsError::Corrupt("recovered range is outside the volume".into()));
            }
            self.read_at(off, buf)
        };
        write_plan(&ct.plan, &read, file, cancel, done)
    }
}

impl Undelete for UfsFs {
    fn undelete_scan(&self, progress: Progress<'_>) -> Result<Scan> {
        self.scan_ufs(progress)
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        self.write_ufs(c, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "freed inodes, unlinked directory entries, the soft updates journal and old WAPBL and gjournal records"
    }
}
