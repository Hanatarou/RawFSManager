//! The scan: finds the freed and unlinked inodes, the older copies in the
//! log and the inodes left in free space, then names them from directory
//! blocks and judges what can be had (`fs_xfs_undel_judge.rs`).

use crate::disk::lax::{be16, be32, be64};
use std::collections::{HashMap, HashSet};

use super::dir::{self, Entry};
use super::jrnl::{self, Copies};
use super::space::{self, Chunk};
use super::sweep;
use crate::fs_core::Result;
use crate::fs_xfs::XfsFs;
use crate::fs_xfs::Vol;
use crate::fs_xfs::inode::{
    DI_ATIME, DI_CTIME, DI_MTIME, DI_CRTIME, DI_NEXT_UNLINKED, DIFLAG2_BIGTIME, DIFLAG_REALTIME, Extent, FMT_BTREE, FMT_EXTENTS, Inode, decode_extent,
};
use crate::undel_core::{Kind, Origin, Phase, Progress, Scan, Step};

/// Deleted inodes kept.
const MAX_CANDS: usize = 1 << 19;
/// Most steps along one unlinked list.
const MAX_CHAIN: u32 = 1 << 20;

/// What is known of one deleted inode, from one or more sources.
#[derive(Clone, Debug)]
pub(super) struct Raw {
    pub ino: u64,
    /// The generation of the file (the freed inode's is one more).
    pub life: u32,
    pub origin: Origin,
    pub mode: u16,
    pub kind: Option<Kind>,
    pub kind_guess: bool,
    pub size: u64,
    pub size_known: bool,
    pub nblocks: u64,
    pub nblocks_known: bool,
    pub uid: u32,
    pub gid: u32,
    pub atime: u32,
    pub mtime: u32,
    pub ctime: u32,
    pub dtime: u32,
    pub exts: Vec<Extent>,
    /// The extents come from what the freed inode left in its fork.
    pub remnants: bool,
    /// Part of the extent list could not be read.
    pub incomplete: bool,
    /// A copy showed a live file.
    pub alive: bool,
    /// Unlinked but still allocated.
    pub unlinked: bool,
    /// On the unlinked list of its AG.
    pub on_list: bool,
    /// Data on the realtime device (None: not known).
    pub rt: Option<bool>,
    /// The inode had attribute fork blocks: its block count cannot be checked.
    pub attr_blocks: bool,
    /// The log has no checksums on this volume.
    pub log_unsure: bool,
    /// Blocks of the block map tree.
    pub bmbt: u64,
}

/// The extents of a fork and how well they could be read.
pub(super) struct Fork {
    pub exts: Vec<Extent>,
    pub incomplete: bool,
    pub bmbt: u64,
}

pub(super) fn stamp(i: &Inode, at: usize) -> u32 {
    let r = &i.raw;
    let secs = if i.flags2() & DIFLAG2_BIGTIME != 0 {
        (be64(r, at) / 1_000_000_000) as i64 - (1i64 << 31)
    } else {
        i64::from(be32(r, at) as i32)
    };
    secs.clamp(0, i64::from(u32::MAX)) as u32
}

pub(super) struct Scanner<'a> {
    pub fs: &'a XfsFs,
    pub step: Progress<'a>,
    pub cancelled: bool,
    pub warnings: Vec<String>,
}

/// What the pass over the inode chunks found.
#[derive(Default)]
pub(super) struct Tables {
    pub raws: Vec<Raw>,
    /// Generation of the live inodes the log has a copy of.
    pub alive_gen: HashMap<u64, u32>,
    pub live_dirs: Vec<u64>,
    pub chunks: Vec<Chunk>,
    pub on_list: HashSet<u64>,
}

pub(super) fn run(fs: &XfsFs, progress: Progress<'_>) -> Result<Scan> {
    let mut sc = Scanner {
        fs,
        step: progress,
        cancelled: false,
        warnings: Vec::new(),
    };
    sc.run()
}

impl Scanner<'_> {
    pub(super) fn say(&mut self, s: Step) -> bool {
        crate::undel_core::report(&mut *self.step, &mut self.cancelled, s)
    }

    fn vol(&self) -> &Vol {
        &self.fs.vol
    }

    /// A cancelled scan returns nothing.
    pub(super) fn stopped(&mut self, journal: Option<u32>) -> Scan {
        self.cancelled = true;
        Scan {
            candidates: Vec::new(),
            warnings: std::mem::take(&mut self.warnings),
            journal: journal.map(|t| crate::undel_core::JournalInfo {
                transactions: t,
                fast_commit_records: 0,
            }),
            cancelled: true,
        }
    }

    fn run(&mut self) -> Result<Scan> {
        let fs = self.fs;
        let vol = &fs.vol;
        let sb = &vol.sb;
        let log_bytes = fs.log_geo.as_ref().map_or(0, |g| g.bbs * 512);
        let inode_bytes = sb.icount.min(1 << 32) * u64::from(sb.inodesize);
        let free_bytes = sb.fdblocks.min(sweep::MAX_SWEEP / u64::from(sb.blocksize)) * u64::from(sb.blocksize);
        self.say(Step::Total(log_bytes + inode_bytes + free_bytes));
        // 1. The log.
        self.say(Step::Phase(Phase::Journal));
        let mut found = jrnl::Found::default();
        let mut have_log = false;
        if let Some(geo) = &fs.log_geo {
            let step = &mut *self.step;
            match jrnl::collect(vol, geo, step) {
                Ok(Some(f)) => {
                    found = f;
                    have_log = true;
                }
                Ok(None) => {
                    self.cancelled = true;
                    return Ok(self.stopped(None));
                }
                Err(e) => self.warnings.push(format!("the log could not be read: {e}")),
            }
        } else {
            self.warnings.push("the log is on another device that was not given".into());
        }
        let transactions = have_log.then_some(found.transactions);
        // 2. Free space (the judge of every block) and the inode chunks.
        let free = match space::free_extents(vol) {
            Ok(f) => Some(f),
            Err(e) => {
                self.warnings.push(format!("the free space cannot be read, nothing is called recoverable: {e}"));
                None
            }
        };
        self.say(Step::Phase(Phase::Tables));
        let logged: HashSet<u64> = found.inodes.keys().copied().collect();
        let mut t = self.tables(&logged);
        if self.cancelled {
            return Ok(self.stopped(transactions));
        }
        // 3. Inodes and names in the free space.
        let mut swept = sweep::Swept::default();
        if let Some(free) = &free {
            let step = &mut *self.step;
            match sweep::sweep(vol, free, step) {
                Ok(Some(s)) => swept = s,
                Ok(None) => {
                    self.cancelled = true;
                    return Ok(self.stopped(transactions));
                }
                Err(e) => self.warnings.push(format!("the free space could not be searched: {e}")),
            }
            if swept.limited {
                self.warnings.push("the free space is large: only the first part was searched for old inodes".into());
            }
        }
        for (ino, raw) in std::mem::take(&mut swept.inodes) {
            let Ok(i) = Inode::parse(&vol.sb, ino, raw) else { continue };
            if i.is_dir() && i.format() == crate::fs_xfs::inode::FMT_LOCAL {
                swept.names.extend(dir::shortform_names(&vol.sb, &i, dir::W_OLD_BLOCK));
            }
            if t.raws.len() >= MAX_CANDS {
                break;
            }
            if i.mode() == 0 {
                t.raws.extend(self.freed_raw(&i, Origin::FreeSpace));
            } else {
                // Not freed by the kernel (its chunk went whole): a live inode as it was.
                let mut r = self.live_raw(&i, Origin::FreeSpace);
                r.alive = true;
                t.raws.push(r);
            }
        }
        // 4. The log's copies.
        let mut raws = std::mem::take(&mut t.raws);
        let mut from_log: Vec<Raw> = Vec::new();
        for (&ino, copies) in &found.inodes {
            if let Some(r) = self.log_raw(ino, copies, &found.bmbt)
                && t.alive_gen.get(&ino) != Some(&r.life)
            {
                from_log.push(r);
            }
        }
        let raws = merge_sources(std::mem::take(&mut raws), from_log);
        if !self.say(Step::Phase(Phase::Live)) {
            return Ok(self.stopped(transactions));
        }
        self.judge_and_name(raws, free, &t, &found, swept, transactions)
    }

    /// One pass over every inode of every chunk.
    fn tables(&mut self, logged: &HashSet<u64>) -> Tables {
        let fs = self.fs;
        let vol = &fs.vol;
        let sb = &vol.sb;
        let isz = usize::from(sb.inodesize);
        let mut t = Tables::default();
        let mut bad_ags = 0u32;
        for agno in 0..sb.agcount {
            let mut chunks = Vec::new();
            let Ok(heads) = space::inode_chunks(vol, agno, &mut chunks) else {
                bad_ags += 1;
                continue;
            };
            for head in heads {
                let mut agino = head;
                for _ in 0..MAX_CHAIN {
                    let ino = sb.agino_to_ino(agno, agino);
                    // a list that comes back on itself is followed once
                    if !t.on_list.insert(ino) {
                        break;
                    }
                    let next = sb
                        .ino_valid(ino)
                        .then(|| vol.read_vec(sb.ino_byte(ino), usize::from(sb.inodesize)).ok())
                        .flatten()
                        .map_or(0xFFFF_FFFF, |r| be32(&r, DI_NEXT_UNLINKED));
                    if next == 0xFFFF_FFFF {
                        break;
                    }
                    agino = next;
                }
            }
            for c in chunks {
                let first = sb.agino_to_ino(agno, c.start);
                if !sb.ino_valid(first) {
                    continue;
                }
                let Ok(buf) = vol.read_vec(sb.ino_byte(first), 64 * isz) else {
                    bad_ags += 1;
                    continue;
                };
                for k in 0..64u32 {
                    if c.holes & (1u64 << k) != 0 {
                        continue;
                    }
                    let ino = sb.agino_to_ino(agno, c.start + k);
                    let raw = &buf[k as usize * isz..(k as usize + 1) * isz];
                    if be16(raw, 0) != crate::fs_xfs::inode::DINODE_MAGIC {
                        continue;
                    }
                    let Ok(i) = Inode::parse(sb, ino, raw.to_vec()) else { continue };
                    let free = c.free & (1u64 << k) != 0;
                    if free {
                        if i.mode() == 0
                            && t.raws.len() < MAX_CANDS
                            && let Some(r) = self.freed_raw(&i, Origin::InodeTable)
                        {
                            t.raws.push(r);
                        }
                    } else if i.nlink() == 0 && i.mode() != 0 && (i.is_reg() || i.is_dir()) {
                        if t.raws.len() < MAX_CANDS {
                            let mut r = self.live_raw(&i, Origin::InodeTable);
                            r.unlinked = true;
                            r.alive = true;
                            r.on_list = t.on_list.contains(&ino);
                            t.raws.push(r);
                        }
                    } else if i.mode() != 0 {
                        if i.is_dir() {
                            t.live_dirs.push(ino);
                        }
                        if logged.contains(&ino) {
                            t.alive_gen.insert(ino, i.generation());
                        }
                    }
                }
                if !self.say(Step::Done(64 * isz as u64)) {
                    return t;
                }
                t.chunks.push(c);
            }
        }
        if bad_ags > 0 {
            self.warnings.push(format!("{bad_ags} inode trees or chunks could not be read"));
        }
        t
    }

    /// The raw facts of an inode that is not free.
    pub(super) fn live_raw(&self, i: &Inode, origin: Origin) -> Raw {
        let fork = if i.is_reg() { self.fork_of(i, None) } else { Fork { exts: Vec::new(), incomplete: false, bmbt: 0 } };
        Raw {
            ino: i.ino,
            life: i.generation(),
            origin,
            mode: i.mode(),
            kind: if i.is_dir() { Some(Kind::Folder) } else { Some(Kind::File) },
            kind_guess: false,
            size: i.size(),
            size_known: true,
            nblocks: i.nblocks(),
            nblocks_known: true,
            uid: i.uid(),
            gid: i.gid(),
            atime: stamp(i, DI_ATIME),
            mtime: stamp(i, DI_MTIME),
            ctime: stamp(i, DI_CTIME),
            dtime: 0,
            exts: fork.exts,
            remnants: false,
            incomplete: fork.incomplete,
            alive: false,
            unlinked: false,
            on_list: false,
            rt: Some(i.flags() & DIFLAG_REALTIME != 0),
            attr_blocks: i.has_attr_fork() && i.anextents() > 0,
            log_unsure: false,
            bmbt: fork.bmbt,
        }
    }

    /// The extents the fork of a file that exists says. Block map tree blocks
    /// are taken from `bufs` (the images the log had) before the disk.
    pub(super) fn fork_of(&self, i: &Inode, bufs: Option<&HashMap<u64, Vec<u8>>>) -> Fork {
        let vol = self.vol();
        let res = match bufs {
            Some(b) if i.format() == FMT_BTREE && !b.is_empty() => self.bmbt_with(i, b),
            _ => vol
                .fork_map(i, false)
                .map(|m| (m, vol.bmbt_blocks(i, false).map_or(0, |b| b.len() as u64))),
        };
        match res {
            Ok((exts, bmbt)) => Fork { exts, incomplete: false, bmbt },
            Err(_) => Fork { exts: Vec::new(), incomplete: true, bmbt: 0 },
        }
    }

    /// Like `fork_map` for a block map tree, with some blocks supplied.
    fn bmbt_with(&self, i: &Inode, bufs: &HashMap<u64, Vec<u8>>) -> Result<(Vec<Extent>, u64)> {
        use crate::fs_core::FsError;
        use crate::fs_xfs::alloc::magic::{BMAP, BMAP3};
        let vol = self.vol();
        let sb = &vol.sb;
        let bad = || FsError::Corrupt("bad block map tree".into());
        let crc = sb.crc();
        let read = |fsb: u64, lvl: u16| {
            if !sb.fsb_valid(fsb) {
                return Err(bad());
            }
            let byte = sb.fsb_to_byte(fsb);
            match bufs.get(&byte) {
                Some(img) => {
                    let ok = be32(img, 0) == if crc { BMAP3 } else { BMAP }
                        && be16(img, 4) == lvl
                        && (!crc || (be64(img, 56) == i.ino && be64(img, 24) == byte >> 9));
                    if !ok {
                        return Err(bad());
                    }
                    Ok(img.clone())
                }
                None => vol.read_bmbt_block(fsb, lvl, i.ino),
            }
        };
        let (mut out, tree) = vol.bmbt_walk_with(i.ino, i.dfork(), true, &read)?;
        let blocks = tree.len() as u64;
        out.retain(|e| e.len > 0);
        out.sort_by_key(|e| e.off);
        if out.windows(2).any(|w| w[0].off + w[0].len > w[1].off)
            || out.iter().any(|e| !sb.fsb_valid(e.block) || !sb.fsb_valid(e.block + e.len - 1))
        {
            return Err(bad());
        }
        Ok((out, blocks))
    }

    /// What a freed inode left: times, generation, and the extents (or the
    /// block map root) still in its fork.
    pub(super) fn freed_raw(&self, i: &Inode, origin: Origin) -> Option<Raw> {
        let vol = self.vol();
        let fork = i.dfork();
        let mut tmp = i.clone();
        let mut f = Fork { exts: Vec::new(), incomplete: false, bmbt: 0 };
        let level = if fork.len() >= 4 { be16(fork, 0) } else { 0 };
        let recs = if fork.len() >= 4 { usize::from(be16(fork, 2)) } else { 0 };
        let mut tree_seen = false;
        if (1..=9).contains(&level) && recs >= 1 && recs <= crate::fs_xfs::bmap::bmdr_maxrecs(fork.len()) {
            tmp.set_format(FMT_BTREE);
            match vol.fork_map(&tmp, false) {
                Ok(m) if !m.is_empty() => {
                    f.bmbt = vol.bmbt_blocks(&tmp, false).map_or(0, |b| b.len() as u64);
                    f.exts = m;
                    tree_seen = true;
                }
                _ => f.incomplete = true,
            }
        }
        if !tree_seen {
            let mut n = 0u64;
            let mut prev_end = 0u64;
            for k in 0..fork.len() / 16 {
                let e = decode_extent(&fork[k * 16..k * 16 + 16]);
                let last = e.block.wrapping_add(e.len).wrapping_sub(1);
                if e.len == 0
                    || !vol.sb.fsb_valid(e.block)
                    || !vol.sb.fsb_valid(last)
                    || vol.sb.fsb_agno(e.block) != vol.sb.fsb_agno(last)
                    || e.off < prev_end
                {
                    break;
                }
                prev_end = e.off + e.len;
                n += 1;
            }
            if n > 0 {
                tmp.set_format(FMT_EXTENTS);
                tmp.set_nextents(n);
                match vol.fork_map(&tmp, false) {
                    Ok(m) => f.exts = m,
                    Err(_) => f.incomplete = true,
                }
            }
        }
        let (atime, mtime, ctime) = (stamp(i, DI_ATIME), stamp(i, DI_MTIME), stamp(i, DI_CTIME));
        let crtime = if i.version() == 3 { stamp(i, DI_CRTIME) } else { 0 };
        if f.exts.is_empty() && !f.incomplete && ctime == 0 && mtime == 0 && atime == 0 && crtime == 0 {
            return None;
        }
        let sf_parent = sf_parent_of(&vol.sb, fork);
        let remnants = !f.exts.is_empty();
        Some(Raw {
            ino: i.ino,
            life: i.generation().wrapping_sub(1),
            origin,
            mode: 0,
            kind: (sf_parent != 0 && !remnants).then_some(Kind::Folder),
            kind_guess: true,
            size: 0,
            size_known: false,
            nblocks: 0,
            nblocks_known: false,
            uid: 0,
            gid: 0,
            atime,
            mtime,
            ctime,
            dtime: ctime,
            exts: f.exts,
            remnants,
            incomplete: f.incomplete,
            alive: false,
            unlinked: false,
            on_list: false,
            rt: None,
            attr_blocks: false,
            log_unsure: false,
            bmbt: f.bmbt,
        })
    }

    /// What the log said about an inode, as one old copy.
    fn log_raw(&self, ino: u64, c: &Copies, bufs: &HashMap<u64, Vec<u8>>) -> Option<Raw> {
        let core = c.core.as_ref().or(c.last.as_ref())?;
        let mut r = self.live_raw_core(&core.inode);
        r.ino = ino;
        r.origin = Origin::Log;
        r.alive = true;
        r.log_unsure = !self.vol().sb.crc();
        if core.inode.is_reg() {
            let fork = c.fork.as_ref().map(|f| self.fork_of(&f.inode, Some(bufs)));
            match fork {
                Some(f) => {
                    r.exts = f.exts;
                    r.incomplete = f.incomplete;
                    r.bmbt = f.bmbt;
                }
                None => r.incomplete = core.inode.nextents() > 0,
            }
        }
        Some(r)
    }

    /// Like `live_raw` without reading the fork (the log supplies it).
    fn live_raw_core(&self, i: &Inode) -> Raw {
        let mut r = self.live_raw(i, Origin::Log);
        r.exts = Vec::new();
        r.incomplete = false;
        r.bmbt = 0;
        r
    }
}

/// The parent a short-form folder fork remembers, 0 when the fork does not
/// look like one.
fn sf_parent_of(sb: &crate::fs_xfs::Sb, fork: &[u8]) -> u64 {
    if fork.len() < 10 || fork[1] > 1 {
        return 0;
    }
    let p = if fork[1] == 1 { be64(fork, 2) } else { u64::from(be32(fork, 2)) };
    if p != 0 && sb.ino_valid(p) { p } else { 0 }
}

/// One entry per `(inode, life)`: a log copy is the base (it knows the mode,
/// the size, the block count), the freed inode adds the deletion time and
/// the extents when the log had none.
fn merge_sources(table: Vec<Raw>, logged: Vec<Raw>) -> Vec<Raw> {
    let mut by_key: HashMap<(u64, u32), Raw> = HashMap::new();
    for r in table {
        by_key.insert((r.ino, r.life), r);
    }
    for mut l in logged {
        if let Some(t) = by_key.remove(&(l.ino, l.life)) {
            l.dtime = if t.unlinked { 0 } else { t.dtime };
            if t.unlinked {
                // Still allocated: the inode itself is the better source.
                by_key.insert((t.ino, t.life), t);
                continue;
            }
            if l.exts.is_empty() && !t.exts.is_empty() {
                l.exts = t.exts;
                l.remnants = true;
                l.incomplete = t.incomplete;
            }
        }
        by_key.insert((l.ino, l.life), l);
    }
    let mut v: Vec<Raw> = by_key.into_values().collect();
    v.sort_by_key(|r| (r.ino, r.life));
    v
}

/// All names found for the inodes that matter, by the low half of the number.
pub(super) fn index_names(all: impl IntoIterator<Item = Entry>) -> HashMap<u32, Vec<Entry>> {
    let mut m: HashMap<u32, Vec<Entry>> = HashMap::new();
    for e in all {
        m.entry(e.ino as u32).or_default().push(e);
    }
    m
}
