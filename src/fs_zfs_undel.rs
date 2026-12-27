//! Deleted file recovery for ZFS. Read only: the pool is never written.
//!
//! ZFS never overwrites a block in place, so what a deletion removes from the
//! current object sets is often still on disk, in two places:
//!
//! - **snapshots**: a snapshot keeps every block it refers to, so a file in
//!   a snapshot that the live dataset no longer has is intact as it was;
//! - **older uberblocks**: the four labels of every device hold a ring of
//!   the last uberblocks. Each names a root of the meta object set as it was
//!   at an older transaction group; walking it (with the datasets, and the
//!   snapshots destroyed since) shows files that were deleted later. The
//!   blocks of such a state are free now and may have been reused.
//!
//! Every block is read through the pool reader, which checks the checksum
//! of the block pointer (and reads gang, embedded, compressed, mirrored and
//! RAID-Z blocks). A block that fails is never returned: the file is
//! partial, with zeros there. A file is recoverable only when every block
//! checks; nothing readable leaves metadata only.

use super::*;
use crate::undel_core::{
    Candidate, Kind, Native, Origin, Phase, Progress, Scan, State, Step, Undelete, WriteReport,
};
use dmu::Dnode;
use std::collections::HashSet;

/// Most candidates one search keeps.
const MAX_CANDIDATES: usize = 250_000;
/// Most directory entries one search looks at.
const MAX_VISITS: u64 = 8_000_000;
/// Most older states of the pool (transaction groups) one search walks.
const MAX_STATES: usize = 4096;
/// Deepest folder nesting followed.
const MAX_DEPTH: usize = 64;
/// Most blocks of one file looked at.
const MAX_BLOCKS: u64 = 1 << 22;
/// How sure a verified file is, by where it was found.
const SURE_SNAPSHOT: u8 = 99;
const SURE_OLD_STATE: u8 = 90;
/// Directory entry types (high bits of the ZAP value).
const DT_DIR: u64 = 4;
const DT_REG: u64 = 8;

impl Undelete for ZfsFs {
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
        let Some(p) = c.content::<Payload>("zfs")? else {
            return Ok(WriteReport::default());
        };
        write_payload(&self.pool, p, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "snapshots and the older uberblocks of the pool; every block checked by its checksum, failed blocks left as zeros"
    }
}

/// What the copy of one file needs: its dnode (the block tree) and size.
#[derive(Clone)]
pub(super) struct Payload {
    dn: Dnode,
    size: u64,
}

/// One block of a file as the judge sees it.
enum Piece<'a> {
    /// A hole: zeros.
    Hole,
    /// The block, verified.
    Good(&'a [u8]),
    /// The block cannot be had (checksum, missing, unreadable).
    Lost,
}

/// What reading one block gave.
enum Got {
    Hole,
    Data(Arc<Vec<u8>>),
    Lost,
}

fn fetch(pool: &Pool, dn: &Dnode, blk: u64, len: u64) -> Got {
    match dmu::find_bp(pool, dn, blk) {
        Err(_) => Got::Lost,
        Ok(None) => Got::Hole,
        Ok(Some(bp)) => match pool.read_block_k(&bp, dn.key.as_deref()) {
            Ok(b) if b.len() as u64 >= len => Got::Data(b),
            _ => Got::Lost,
        },
    }
}

/// Goes over the blocks of a file of `size` bytes: `f(offset, length, piece)`
/// for each, until it answers `false`. Returns whether it went to the end.
/// The one place that decides what is readable, for the scan and the copy.
fn pieces(pool: &Pool, dn: &Dnode, size: u64, f: &mut dyn FnMut(u64, u64, Piece) -> bool) -> bool {
    let bs = dn.datablksz;
    if size == 0 {
        return true;
    }
    if bs == 0 {
        return f(0, size, Piece::Lost);
    }
    let wanted = size.div_ceil(bs);
    // Past the last block of the object all is hole: told in one piece, so a
    // huge size (a sparse file, or damage) costs no time.
    let held = wanted.min(dn.maxblkid.saturating_add(1));
    for blk in 0..held.min(MAX_BLOCKS) {
        let off = blk * bs;
        let len = (size - off).min(bs);
        let got = fetch(pool, dn, blk, len);
        let piece = match &got {
            Got::Hole => Piece::Hole,
            Got::Data(b) => Piece::Good(&b[..len as usize]),
            Got::Lost => Piece::Lost,
        };
        if !f(off, len, piece) {
            return false;
        }
    }
    if held > MAX_BLOCKS {
        let off = MAX_BLOCKS * bs;
        return f(off, size - off, Piece::Lost);
    }
    if wanted > held {
        let off = held * bs;
        return f(off, size - off, Piece::Hole);
    }
    true
}

fn write_payload(
    pool: &Pool,
    p: &Payload,
    file: &mut std::fs::File,
    cancel: &dyn Fn() -> bool,
    done: &mut dyn FnMut(u64),
) -> Result<WriteReport> {
    use std::io::{Seek, SeekFrom, Write};
    let mut rep = WriteReport::default();
    file.set_len(p.size).map_err(FsError::Io)?;
    let bs = p.dn.datablksz.max(1);
    let mut failure: Option<std::io::Error> = None;
    pieces(pool, &p.dn, p.size, &mut |off, len, piece| {
        if cancel() {
            rep.cancelled = true;
            return false;
        }
        match piece {
            Piece::Hole => true,
            Piece::Lost => {
                rep.zero_blocks += len.div_ceil(bs);
                true
            }
            Piece::Good(data) => match file.seek(SeekFrom::Start(off)).and_then(|_| file.write_all(data)) {
                Ok(()) => {
                    rep.written += len;
                    done(len);
                    true
                }
                Err(e) => {
                    failure = Some(e);
                    false
                }
            },
        }
    });
    match failure {
        Some(e) => Err(FsError::Io(e)),
        None => Ok(rep),
    }
}

/// The generation of a file (`ZPL_GEN`): with the creation time it tells two
/// files that had one object number apart.
fn generation(z: &Znode) -> u64 {
    let Some(dn) = &z.dnode else {
        return 0;
    };
    if dn.bonustype == dmu::ot::ZNODE {
        return dn.bonus().get(64..72).map_or(0, |b| r64(b, 0, dn.be));
    }
    z.sa
        .iter()
        .find(|(n, _)| n == zpl::A_GEN)
        .filter(|(_, v)| v.len() >= 8)
        .map_or(0, |(_, v)| r64(v, 0, dn.be))
}

/// What names one file for good: generation and creation time.
fn ident(z: &Znode) -> (u64, u64) {
    (generation(z), z.crtime[0])
}

/// Whether two directory objects hold the very same blocks (so the same
/// names, pointing at the same objects).
fn same_blocks(a: &Dnode, b: &Dnode) -> bool {
    a.nblkptr == b.nblkptr
        && a.blkptr.iter().zip(&b.blkptr).all(|(x, y)| !x.is_hole() && x.words == y.words)
}

/// Where a state of a dataset sits in the pool: its identity across renames.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    ds: u64,
    obj: u64,
    gn: u64,
    crt: u64,
}

/// One deleted file or folder, before numbering.
struct Cand {
    key: Key,
    parent: Option<Key>,
    origin: Origin,
    kind: Kind,
    name: String,
    dir: String,
    size: u64,
    mode: u64,
    uid: u64,
    gid: u64,
    times: [u64; 3],
    state: State,
    confidence: u8,
    total: u64,
    lost: u64,
    /// The transaction group of the state it was read from.
    version: u64,
    payload: Option<Payload>,
}

/// One state of a dataset to compare with the live one.
struct Side<'z> {
    zpl: &'z Zpl,
    ds: u64,
    /// Where the dataset appears below the pool's root, `""` for the root.
    base: &'z str,
    origin: Origin,
    version: u64,
}

/// A dataset of an older meta object set.
struct OldDs {
    name: String,
    head: Option<DslDataset>,
    snaps: Vec<DslDataset>,
}

/// The datasets under directory `dir_obj` of an older meta object set.
fn old_datasets(
    pool: &Pool,
    mos: &Objset,
    dir_obj: u64,
    name: &str,
    out: &mut Vec<OldDs>,
    depth: usize,
    // counts one dataset; true when the search is to stop
    tick: &mut dyn FnMut() -> bool,
) -> Result<()> {
    if tick() {
        return Ok(());
    }
    if depth > MAX_DEPTH || out.len() > MAX_DATASETS {
        return Err(corrupt("dataset tree too deep or too large"));
    }
    let dir = read_dir_obj(pool, mos, dir_obj)?;
    if dir.head_dataset != 0 {
        let head = read_ds_obj(pool, mos, dir.head_dataset)?;
        let mut snaps = Vec::new();
        if head.snapnames_zap != 0 {
            for e in Zap::open_obj(pool, mos, head.snapnames_zap)?.entries()? {
                if let Ok(s) = read_ds_obj(pool, mos, e.first()) {
                    snaps.push(s);
                }
            }
        }
        out.push(OldDs { name: name.to_string(), head: Some(head), snaps });
    }
    if dir.child_zap != 0 {
        for e in Zap::open_obj(pool, mos, dir.child_zap)?.entries()? {
            let n = e.name_str();
            if n.starts_with('$') || n.contains('%') {
                continue;
            }
            // A child that cannot be read does not hide its brothers.
            let _ = old_datasets(pool, mos, e.first(), &format!("{name}/{n}"), out, depth + 1, tick);
        }
    }
    Ok(())
}

/// Names a block of an object set for the "already walked" test.
fn block_id(bp: &pool::Bp) -> (u64, u64, u64) {
    (bp.dva[0].vdev, bp.dva[0].offset, bp.birth)
}

struct Scanner<'a> {
    fs: &'a ZfsFs,
    progress: Progress<'a>,
    cands: Vec<Cand>,
    visits: u64,
    cancelled: bool,
    /// Object sets already compared.
    walked: HashSet<(u64, u64, u64)>,
    /// Datasets that could not be searched (locked, volumes, unreadable).
    skipped: u64,
    /// Older states and folders that could not be read.
    unreadable: u64,
    truncated: bool,
}

impl<'a> Scanner<'a> {
    fn new(fs: &'a ZfsFs, progress: Progress<'a>) -> Scanner<'a> {
        Scanner {
            fs,
            progress,
            cands: Vec::new(),
            visits: 0,
            cancelled: false,
            walked: HashSet::new(),
            skipped: 0,
            unreadable: 0,
            truncated: false,
        }
    }

    fn step(&mut self, s: Step) {
        if !self.cancelled && !(self.progress)(s) {
            self.cancelled = true;
        }
    }

    fn stop(&self) -> bool {
        self.cancelled || self.truncated || self.visits >= MAX_VISITS
    }

    fn run(mut self) -> Result<Scan> {
        let fs = self.fs;
        let root = fs.pool.name.clone();
        self.step(Step::Phase(Phase::Snapshots));
        let mut snapshot_guids = HashSet::new();
        for (h, d) in fs.datasets.iter().enumerate() {
            if let Ok(z) = &d.zpl {
                self.walked.insert(block_id(&d.ds.bp));
                let base = base_of(&d.name, &root);
                for (s, sn) in d.snapshots.iter().enumerate() {
                    snapshot_guids.insert(sn.ds.guid);
                    self.walked.insert(block_id(&sn.ds.bp));
                    if self.stop() {
                        continue;
                    }
                    match fs.zpl_of(View::Snap(h, s)) {
                        Ok(sz) => {
                            let side = Side { zpl: &sz, ds: d.ds.guid, base, origin: Origin::Snapshot, version: sn.ds.creation_txg };
                            self.compare(&side, Some(z));
                        }
                        Err(_) => self.skipped += 1,
                    }
                }
            } else {
                self.skipped += 1;
            }
        }
        self.step(Step::Phase(Phase::Older));
        self.old_states(&root, &snapshot_guids);
        self.step(Step::Phase(Phase::Names));
        let mut warnings = Vec::new();
        if self.skipped > 0 {
            warnings.push(format!("{} dataset(s) or snapshot(s) could not be searched (locked, volumes or unreadable)", self.skipped));
        }
        if self.unreadable > 0 {
            warnings.push(format!("{} older state(s) or folder(s) of the pool could not be read (their blocks were reused or are damaged)", self.unreadable));
        }
        if self.truncated || self.visits >= MAX_VISITS {
            warnings.push("the search stopped at its limit; not everything was looked at".into());
        }
        let cancelled = self.cancelled;
        let candidates = self.finish();
        Ok(Scan { candidates, warnings, journal: None, cancelled })
    }

    /// Walks the older uberblocks, newest first.
    fn old_states(&mut self, root: &str, snapshot_guids: &HashSet<u64>) {
        let fs = self.fs;
        let pool = &fs.pool;
        let mut ubs = pool::all_uberblocks(&pool.members, &pool.tops);
        ubs.retain(|u| u.txg < pool.ub.txg);
        ubs.sort_by_key(|u| std::cmp::Reverse(u.txg));
        ubs.dedup_by_key(|u| u.txg);
        ubs.truncate(MAX_STATES);
        for ub in ubs {
            if self.stop() {
                break;
            }
            let mut found = Vec::new();
            let listed = Objset::read(pool, &ub.rootbp).and_then(|mos| {
                let dir = Zap::open_obj(pool, &mos, 1)?.lookup_u64("root_dataset")?.ok_or_else(|| corrupt("no root dataset"))?;
                let mut tick = || {
                    self.visits += 1;
                    self.stop()
                };
                old_datasets(pool, &mos, dir, root, &mut found, 0, &mut tick)
            });
            if listed.is_err() && found.is_empty() {
                self.unreadable += 1;
                continue;
            }
            for od in &found {
                self.old_dataset(od, ub.txg, root, snapshot_guids);
            }
        }
    }

    /// Compares the head and the snapshots (gone now) of a dataset of an
    /// older state with the live dataset.
    fn old_dataset(&mut self, od: &OldDs, txg: u64, root: &str, snapshot_guids: &HashSet<u64>) {
        let fs = self.fs;
        let Some(head) = &od.head else {
            return;
        };
        // The same dataset now, even if renamed.
        let now = fs.datasets.iter().find(|d| d.ds.guid == head.guid);
        let live: Option<&Zpl> = match now {
            Some(d) => match &d.zpl {
                Ok(z) => Some(z),
                Err(_) => return,
            },
            None => None,
        };
        let name = now.map_or(od.name.as_str(), |d| d.name.as_str());
        let key = now.and_then(|d| d.key.as_ref());
        let base = base_of(name, root);
        let states = std::iter::once((head, txg)).chain(od.snaps.iter().filter(|s| !snapshot_guids.contains(&s.guid)).map(|s| (s, s.creation_txg)));
        for (ds, version) in states {
            if self.stop() {
                return;
            }
            if !self.walked.insert(block_id(&ds.bp)) {
                continue;
            }
            match Zpl::load_k(&fs.pool, &ds.bp, key) {
                Ok(z) => {
                    let side = Side { zpl: &z, ds: head.guid, base, origin: Origin::OldTree, version };
                    self.compare(&side, live);
                }
                Err(_) => self.unreadable += 1,
            }
        }
    }

    fn compare(&mut self, side: &Side, head: Option<&Zpl>) {
        self.dir(side, head, side.zpl.root, side.base, None, 0);
    }

    /// Looks at the entries of folder `obj` of the old state; `head` is the
    /// live dataset when the folder still exists there as it was.
    fn dir(&mut self, s: &Side, head: Option<&Zpl>, obj: u64, path: &str, parent: Option<Key>, depth: usize) {
        let fs = self.fs;
        let pool = &fs.pool;
        if depth > MAX_DEPTH || self.stop() {
            return;
        }
        let Ok(dn) = s.zpl.os.dnode(pool, obj) else {
            self.unreadable += 1;
            return;
        };
        let Ok(zap) = Zap::open(pool, &dn).and_then(|z| z.entries()) else {
            self.unreadable += 1;
            return;
        };
        // The live folder holds the very same blocks: every name is alive.
        let same = head.is_some_and(|h| h.os.dnode(pool, obj).is_ok_and(|hd| same_blocks(&dn, &hd)));
        let mut ents: Vec<(String, u64, u64)> = zap
            .iter()
            .map(|e| (e.name_str(), e.first() & ((1 << 48) - 1), e.first() >> 60))
            .filter(|(_, _, t)| *t == DT_DIR || *t == DT_REG)
            .collect();
        ents.sort();
        for (name, eobj, ty) in ents {
            self.visits += 1;
            if self.stop() {
                return;
            }
            let sub = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
            if same {
                if ty == DT_DIR {
                    self.dir(s, head, eobj, &sub, parent, depth + 1);
                }
                continue;
            }
            let Ok(z) = s.zpl.znode(pool, eobj) else {
                self.unreadable += 1;
                continue;
            };
            let kind_ok = if ty == DT_DIR { z.is_dir() } else { z.is_reg() };
            if !kind_ok {
                continue;
            }
            if head.is_some_and(|h| head_has(pool, h, eobj, ident(&z))) {
                if z.is_dir() {
                    self.dir(s, head, eobj, &sub, parent, depth + 1);
                }
                continue;
            }
            self.report(s, &z, name, path, parent, depth);
        }
    }

    /// Records a deleted file or folder (and everything below a folder).
    fn report(&mut self, s: &Side, z: &Znode, name: String, dir: &str, parent: Option<Key>, depth: usize) {
        if self.cands.len() >= MAX_CANDIDATES {
            self.truncated = true;
            return;
        }
        let (gn, crt) = ident(z);
        let key = Key { ds: s.ds, obj: z.obj, gn, crt };
        let sure = if s.origin == Origin::Snapshot { SURE_SNAPSHOT } else { SURE_OLD_STATE };
        let mut c = Cand {
            key,
            parent,
            origin: s.origin,
            kind: if z.is_dir() { Kind::Folder } else { Kind::File },
            name,
            dir: dir.to_string(),
            size: if z.is_dir() { 0 } else { z.size },
            mode: z.mode,
            uid: z.uid,
            gid: z.gid,
            times: [z.atime[0], z.mtime[0], z.ctime[0]],
            state: State::Recoverable,
            confidence: sure,
            total: 0,
            lost: 0,
            version: s.version,
            payload: None,
        };
        if z.is_dir() {
            let sub = if dir.is_empty() { c.name.clone() } else { format!("{dir}/{}", c.name) };
            self.cands.push(c);
            self.dir(s, None, z.obj, &sub, Some(key), depth + 1);
            return;
        }
        let Some(dn) = z.dnode.clone() else {
            return;
        };
        // Larger than any file can be (NTFS stops at 8 PiB): the size is
        // damage, and only the name and the dates are worth showing.
        if c.size > 8 << 50 {
            c.state = State::MetadataOnly;
            c.size = 0;
            self.cands.push(c);
            return;
        }
        self.step(Step::Total(c.size));
        let (mut data, mut lost_bytes, mut blocks, mut lost) = (0u64, 0u64, 0u64, 0u64);
        let mut stopped = false;
        let fs = self.fs;
        let progress = &mut self.progress;
        pieces(&fs.pool, &dn, c.size, &mut |_, len, piece| {
            blocks += 1;
            match piece {
                Piece::Good(_) => data += len,
                Piece::Hole => {}
                Piece::Lost => {
                    lost_bytes += len;
                    lost += 1;
                }
            }
            if !progress(Step::Done(len)) {
                stopped = true;
            }
            !stopped
        });
        if stopped {
            self.cancelled = true;
            return;
        }
        c.total = blocks;
        c.lost = lost;
        (c.state, c.confidence) = if lost == 0 {
            (State::Recoverable, sure)
        } else if data == 0 {
            (State::MetadataOnly, 0)
        } else {
            (State::Partial, crate::undel_core::partial_confidence(data, c.size))
        };
        c.payload = Some(Payload { dn, size: c.size });
        self.cands.push(c);
    }

    /// One entry per deleted file (the best version), numbered, with the
    /// folders above them linked.
    fn finish(&mut self) -> Vec<Candidate> {
        let score = |c: &Cand| (c.state.rank(), c.confidence, c.version);
        let mut best: HashMap<(Key, bool), usize> = HashMap::new();
        for (i, c) in self.cands.iter().enumerate() {
            let k = (c.key, c.kind == Kind::Folder);
            match best.get(&k) {
                Some(&j) if score(&self.cands[j]) >= score(c) => {}
                _ => {
                    best.insert(k, i);
                }
            }
        }
        let mut keep: Vec<usize> = best.values().copied().collect();
        keep.sort_by(|&a, &b| {
            let (x, y) = (&self.cands[a], &self.cands[b]);
            (&x.dir, &x.name, x.key.obj).cmp(&(&y.dir, &y.name, y.key.obj))
        });
        let number: HashMap<Key, u32> = keep
            .iter()
            .enumerate()
            .filter(|(_, i)| self.cands[**i].kind == Kind::Folder)
            .map(|(n, i)| (self.cands[*i].key, n as u32 + 1))
            .collect();
        let secs = |t: u64| u32::try_from(t).unwrap_or(u32::MAX);
        let mut slots: Vec<Option<Cand>> = std::mem::take(&mut self.cands).into_iter().map(Some).collect();
        let mut out = Vec::new();
        for (n, &i) in keep.iter().enumerate() {
            let Some(c) = slots[i].take() else {
                continue;
            };
            out.push(Candidate {
                id: n,
                ino: n as u32 + 1,
                generation: c.key.gn as u32,
                origin: c.origin,
                kind: c.kind,
                name: c.name,
                name_known: true,
                parent: c.parent.and_then(|k| number.get(&k).copied()).unwrap_or(0),
                dir: Some(c.dir),
                size: c.size,
                mode: (c.mode & 0xFFFF) as u16,
                uid: c.uid as u32,
                gid: c.gid as u32,
                atime: secs(c.times[0]),
                mtime: secs(c.times[1]),
                ctime: secs(c.times[2]),
                state: c.state,
                confidence: c.confidence,
                blocks_total: c.total,
                blocks_lost: c.lost,
                native: c.payload.map_or_else(Native::default, Native::new),
                ..Candidate::blank()
            });
        }
        out
    }
}

/// Whether the live dataset has object `obj` as the same file.
fn head_has(pool: &Pool, head: &Zpl, obj: u64, id: (u64, u64)) -> bool {
    match head.os.dnode(pool, obj) {
        Err(_) => true,
        Ok(d) if d.is_free() => false,
        Ok(d) => zpl::znode_from_dnode(pool, head.sa.as_ref(), obj, d).map_or(true, |z| ident(&z) == id),
    }
}

/// Where a dataset appears below the pool's root dataset (`""` for it).
fn base_of<'n>(name: &'n str, root: &str) -> &'n str {
    name.strip_prefix(root).map_or(name, |r| r.trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dnode of 512 bytes with one block pointer made of `words` (the first
    /// two are the DVA) and a bonus buffer of `bonus` bytes of type `bonustype`.
    fn dnode(words: [u64; 2], bonustype: u8, bonus: &[u8]) -> Dnode {
        let mut b = vec![0u8; 512];
        b[0] = dmu::ot::PLAIN_FILE_CONTENTS;
        b[2] = 1;
        b[3] = 1;
        b[4] = bonustype;
        b[8..10].copy_from_slice(&1u16.to_le_bytes()); // one 512-byte sector per data block
        b[10..12].copy_from_slice(&(bonus.len() as u16).to_le_bytes());
        b[64..72].copy_from_slice(&words[0].to_le_bytes());
        b[72..80].copy_from_slice(&words[1].to_le_bytes());
        b[192..192 + bonus.len()].copy_from_slice(bonus);
        Dnode::parse(&b, false).expect("dnode")
    }

    #[test]
    fn folders_with_the_same_blocks_are_the_same() {
        let a = dnode([1, 2], 0, &[]);
        assert!(same_blocks(&a, &dnode([1, 2], 0, &[])));
        assert!(!same_blocks(&a, &dnode([1, 3], 0, &[])));
        // A hole is no block: nothing says the folders agree.
        let hole = dnode([0, 0], 0, &[]);
        assert!(!same_blocks(&hole, &dnode([0, 0], 0, &[])));
    }

    #[test]
    fn the_generation_of_a_legacy_znode_is_read_from_its_bonus() {
        let mut bonus = vec![0u8; zpl::ZNODE_PHYS_SIZE];
        bonus[64..72].copy_from_slice(&0x1234_5678_9ABCu64.to_le_bytes());
        let z = Znode { dnode: Some(dnode([1, 2], dmu::ot::ZNODE, &bonus)), crtime: [77, 0], ..Znode::default() };
        assert_eq!(generation(&z), 0x1234_5678_9ABC);
        assert_eq!(ident(&z), (0x1234_5678_9ABC, 77));
        // A znode with a bonus too short to hold it, or none, has generation 0.
        let short = Znode { dnode: Some(dnode([1, 2], dmu::ot::ZNODE, &[0u8; 8])), ..Znode::default() };
        assert_eq!(generation(&short), 0);
        assert_eq!(generation(&Znode::default()), 0);
    }

    #[test]
    fn the_generation_of_an_sa_znode_is_its_attribute() {
        let z = Znode {
            dnode: Some(dnode([1, 2], dmu::ot::SA, &[])),
            sa: vec![("ZPL_MODE".into(), vec![0; 8]), (zpl::A_GEN.into(), 99u64.to_le_bytes().to_vec())],
            ..Znode::default()
        };
        assert_eq!(generation(&z), 99);
        let short = Znode { dnode: Some(dnode([1, 2], dmu::ot::SA, &[])), sa: vec![(zpl::A_GEN.into(), vec![1, 2])], ..Znode::default() };
        assert_eq!(generation(&short), 0);
    }

    #[test]
    fn a_dataset_is_named_below_the_pool() {
        assert_eq!(base_of("pool", "pool"), "");
        assert_eq!(base_of("pool/a/b", "pool"), "a/b");
        assert_eq!(base_of("other/a", "pool"), "other/a");
    }
}
