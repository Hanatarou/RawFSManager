//! What the volume still holds of deleted files: node blocks and folder
//! blocks in blocks that are free now, the NAT of the older checkpoint, the
//! orphan list and the unlinked entries of live folders. Every loop is
//! bounded by the geometry or by a cap.

use crate::disk::lax::{le16, le32, le64};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use super::*;
use crate::fs_f2fs::node::nat_addr;
use crate::fs_core::Result;
use crate::undel_core::Step;

/// Most bytes of free space read by the sweep.
pub(super) const MAX_SWEEP: u64 = 16 << 30;
/// Caps on what is kept from the sweep.
const MAX_NODES: usize = 1 << 22;
const MAX_COPIES: usize = 1 << 20;
const MAX_EVIDENCE: usize = 1 << 21;
const MAX_DIRS: usize = 1 << 20;
const MAX_DIR_BLOCKS: u64 = 1 << 20;
/// Largest file size taken as real.
pub(super) const MAX_FILE: u64 = 1 << 44;

/// A copy of an inode node found in a block that is free now.
#[derive(Clone, Copy, Debug)]
pub(super) struct InodeCopy {
    pub blk: u32,
    /// Checkpoint version in the node footer.
    pub ver: u64,
    /// The block is where the older checkpoint's NAT put the inode.
    pub old_nat: bool,
}

/// A copy of a node that is not an inode.
#[derive(Clone, Copy, Debug)]
pub(super) struct NodeCopy {
    pub blk: u32,
    pub ino: u32,
    pub ver: u64,
}

/// An entry of a folder: a name for an inode.
#[derive(Clone, Debug)]
pub(super) struct Ev {
    pub ino: u32,
    pub name: Vec<u8>,
    pub ftype: u8,
    /// The folder it is in (0 = not known).
    pub dir: u32,
    /// The block of an older folder block copy (0 for live ones).
    pub blk: u32,
}

#[derive(Default)]
pub(super) struct Found {
    pub inodes: HashMap<u32, Vec<InodeCopy>>,
    pub nodes: HashMap<u32, Vec<NodeCopy>>,
    pub evidence: Vec<Ev>,
    /// Live folders: inode to (parent, name).
    pub up: HashMap<u32, (u32, String)>,
    pub orphans: Vec<u32>,
    /// The sweep stopped at its cap.
    pub limited: bool,
}

/// The segment information table as it is now.
pub(super) struct Sit {
    pub segs: Vec<Seg>,
}

/// The most entries of the older NAT that are compared.
const MAX_OLD_NIDS: usize = 1 << 22;

impl Sit {
    /// Whether block `blk` is in use now.
    pub fn valid(&self, g: &Geo, blk: u32) -> bool {
        let off = (blk - g.main_blkaddr) & (g.bps - 1);
        self.segs.get(g.segno(blk) as usize).is_some_and(|s| s.valid(off as usize))
    }
}

/// The owner of a block as its segment's summary (SSA) says.
pub(super) struct Ssa<'a> {
    vol: &'a Vol,
    /// The open segments: their summaries are in the checkpoint, the ones
    /// in the SSA are not written until the segment is full.
    logs: Vec<super::super::write::Log>,
    cache: RefCell<HashMap<u32, Vec<u8>>>,
}

/// What the summary says of a block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Owner {
    /// Nothing written: the segment's summary is not on disk yet.
    Blank,
    /// (node id, version, slot in the node).
    Is(u32, u8, u16),
}

impl<'a> Ssa<'a> {
    pub fn new(vol: &'a Vol) -> Ssa<'a> {
        Ssa { vol, logs: super::super::write::load_logs(vol).unwrap_or_default(), cache: RefCell::new(HashMap::new()) }
    }

    pub fn owner(&self, blk: u32) -> Option<Owner> {
        let g = &self.vol.g;
        if !g.in_main(blk) {
            return None;
        }
        let (segno, off) = g.seg_off(blk);
        let mut c = self.cache.borrow_mut();
        if c.len() >= 64 {
            c.clear();
        }
        if let std::collections::hash_map::Entry::Vacant(v) = c.entry(segno) {
            let s = match self.logs.iter().find(|l| l.segno == segno) {
                Some(l) => l.sum.clone(),
                None => self.vol.read_summary(segno).ok()?,
            };
            v.insert(s);
        }
        let s = c.get(&segno)?;
        let e = s.get(off * SUMMARY_SIZE..(off + 1) * SUMMARY_SIZE)?;
        let nid = le32(e, 0);
        Some(if nid == 0 && e[4] == 0 && le16(e, 5) == 0 {
            Owner::Blank
        } else {
            Owner::Is(nid, e[4], le16(e, 5))
        })
    }
}

/// An inode node that looks sane, parsed; `None` for anything else.
pub(super) fn inode_ok(g: &Geo, ino: u32, b: &[u8]) -> Option<Inode> {
    let i = Inode::parse(g, ino, b.to_vec()).ok()?;
    let kind_ok = matches!(i.mode & 0xF000, 0x1000 | 0x2000 | 0x4000 | 0x6000 | 0x8000 | 0xA000 | 0xC000);
    (kind_ok && le32(b, I_NAME_LEN) as usize <= dir::NAME_LEN && i.size <= MAX_FILE && i.links <= 0xFFFF).then_some(i)
}

/// A dentry of an area that proves itself by its name hash.
fn verified(b: &[u8], a: &Area, i: usize, max_nid: u32) -> Option<Dentry> {
    let d = a.at + a.dentries + DENTRY_SIZE * i;
    let hash = le32(b, d);
    let ino = le32(b, d + 4);
    let len = usize::from(le16(b, d + 8));
    let ftype = b[d + 10];
    if ino == 0 || ino >= max_nid || len == 0 || len > dir::NAME_LEN || ftype == 0 || ftype > 7 {
        return None;
    }
    if i + len.div_ceil(SLOT_LEN) > a.slots {
        return None;
    }
    let n = a.at + a.names + SLOT_LEN * i;
    let name = b.get(n..n + len)?;
    if name.iter().any(|&c| c == 0 || c == b'/') {
        return None;
    }
    let ok = if name == b"." || name == b".." {
        hash == 0
    } else {
        hash == dir::dentry_hash(name) || hash == dir::dentry_hash(&dir::folded_name(name))
    };
    ok.then(|| Dentry { slot: i, hash, ino, name: name.to_vec(), ftype })
}

/// The entries of an area that prove themselves, with whether each is in
/// use; with `only_unused`, only the unlinked ones.
pub(super) fn entries(b: &[u8], a: &Area, only_unused: bool, max_nid: u32) -> Vec<(Dentry, bool)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < a.slots {
        match verified(b, a, i, max_nid) {
            Some(d) => {
                let used = a.used(b, i);
                i += d.name.len().div_ceil(SLOT_LEN);
                if !only_unused || !used {
                    out.push((d, used));
                }
            }
            None => i += 1,
        }
    }
    out
}

pub(super) struct Scanner<'a> {
    pub fs: &'a F2fsFs,
    pub step: Progress<'a>,
    pub cancelled: bool,
    pub warnings: Vec<String>,
    pub sit: Sit,
    pub found: Found,
}

impl<'a> Scanner<'a> {
    pub fn new(fs: &'a F2fsFs, step: Progress<'a>) -> Result<Scanner<'a>> {
        Ok(Scanner {
            fs,
            step,
            cancelled: false,
            warnings: Vec::new(),
            sit: load_sit(&fs.vol)?,
            found: Found::default(),
        })
    }

    pub fn say(&mut self, s: Step) -> bool {
        crate::undel_core::report(&mut *self.step, &mut self.cancelled, s)
    }

    /// Bytes of work the sweep may do: the invalid blocks, up to the cap.
    pub fn sweep_bytes(&self) -> u64 {
        let g = &self.fs.vol.g;
        let blocks: u64 = self.sit.segs.iter().map(|s| u64::from(g.bps) - u64::from(s.vblocks).min(u64::from(g.bps))).sum();
        (blocks * g.bs as u64).min(MAX_SWEEP)
    }

    /// Reads every block of the main area that is free now.
    pub fn sweep(&mut self) {
        let vol = &self.fs.vol;
        let g = &vol.g;
        let (bs, bps) = (g.bs, g.bps as usize);
        let mut budget = MAX_SWEEP / bs as u64;
        let mut buf = vec![0u8; bps * bs];
        // Segments that were used first, the ones never written last.
        for pass in 0..2 {
            for segno in 0..g.main_segs {
                let s = self.sit.segs[segno as usize];
                let used = s.vblocks > 0 || s.mtime != 0;
                if used != (pass == 0) || u32::from(s.vblocks) >= g.bps {
                    continue;
                }
                let start = g.seg_start(segno);
                let mut off = 0;
                while off < bps {
                    if s.valid(off) {
                        off += 1;
                        continue;
                    }
                    let end = (off..bps).find(|&k| s.valid(k)).unwrap_or(bps);
                    let n = end - off;
                    if budget < n as u64 {
                        self.found.limited = true;
                        return;
                    }
                    budget -= n as u64;
                    let chunk = &mut buf[..n * bs];
                    if vol.read_blocks(start + off as u32, chunk).is_ok() {
                        for k in 0..n {
                            classify(g, &chunk[k * bs..(k + 1) * bs], start + (off + k) as u32, &mut self.found);
                        }
                    }
                    if !self.say(Step::Done((n * bs) as u64)) {
                        return;
                    }
                    off = end;
                }
            }
        }
    }

    /// The NAT of the older checkpoint: node blocks it knew that the NAT of
    /// now does not.
    pub fn older_checkpoint(&mut self) {
        let vol = &self.fs.vol;
        let g = &vol.g;
        let Some(old) = load_pack(&*vol.src, vol.base, g, 1 - vol.cp.pack) else {
            return;
        };
        // Versions only grow (compared as the kernel does).
        if (vol.cp.version.wrapping_sub(old.version) as i64) <= 0 {
            return;
        }
        let bitmap = old.nat_bitmap(g);
        let per = g.nat_per_block as u32;
        let blocks = g.max_nid.div_ceil(per);
        // The old NAT is its blocks with its journal on top. Where the
        // current blocks are the same ones, the current journal is what
        // differs: its entries are looked up in the old blocks.
        let mut known: HashMap<u32, NatEntry> = HashMap::new();
        let mut read: HashMap<u32, Option<Vec<u8>>> = HashMap::new();
        let mut old_block = |idx: u32| -> Option<Vec<u8>> {
            read.entry(idx).or_insert_with(|| vol.read_block(nat_addr(g, &bitmap, idx, false)).ok()).clone()
        };
        for idx in 0..blocks {
            if nat_addr(g, &bitmap, idx, false) == vol.nat_block_addr(idx, false) {
                continue;
            }
            let Some(b) = old_block(idx) else { continue };
            for k in 0..per as usize {
                let nid = u64::from(idx) * u64::from(per) + k as u64;
                if nid >= u64::from(g.max_nid) {
                    break;
                }
                if known.len() >= MAX_OLD_NIDS {
                    self.found.limited = true;
                    break;
                }
                known.insert(nid as u32, NatEntry::parse(&b[k * NAT_ENTRY_SIZE..(k + 1) * NAT_ENTRY_SIZE]));
            }
            if known.len() >= MAX_OLD_NIDS {
                break;
            }
            if !self.say(Step::Done(g.bs as u64)) {
                return;
            }
        }
        for &nid in vol.nat_journal.keys() {
            if nid >= g.max_nid || known.contains_key(&nid) {
                continue;
            }
            if let Some(b) = old_block(nid / per) {
                let at = (nid % per) as usize * NAT_ENTRY_SIZE;
                known.insert(nid, NatEntry::parse(&b[at..at + NAT_ENTRY_SIZE]));
            }
        }
        if let Ok(j) = vol.cp_journal_of(&old, false) {
            let n = usize::from(le16(&j, 0)).min((j.len().saturating_sub(2)) / 13);
            for i in 0..n {
                let at = 2 + i * 13;
                known.insert(le32(&j, at), NatEntry::parse(&j[at + 4..at + 13]));
            }
        }
        let mut known: Vec<(u32, NatEntry)> = known.into_iter().collect();
        known.sort_unstable_by_key(|k| k.0);
        for (nid, e) in known {
            if e.blk == NULL_ADDR || e.blk == NEW_ADDR || !g.in_main(e.blk) || nid == 0 || nid >= g.max_nid {
                continue;
            }
            if vol.nat_committed(nid).is_ok_and(|now| now.blk == e.blk) {
                continue;
            }
            let Ok(b) = vol.read_block(e.blk) else { continue };
            let f = g.footer();
            if le32(&b, f) != nid || le32(&b, f + 4) != e.ino {
                continue;
            }
            if nid == e.ino {
                if inode_ok(g, nid, &b).is_some() {
                    add_inode(&mut self.found, nid, InodeCopy { blk: e.blk, ver: le64(&b, f + 12), old_nat: true });
                }
            } else {
                add_node(&mut self.found, nid, NodeCopy { blk: e.blk, ino: e.ino, ver: le64(&b, f + 12) });
            }
        }
    }

    /// The orphan list of the checkpoint in use.
    pub fn orphans(&mut self) {
        let vol = &self.fs.vol;
        let g = &vol.g;
        if vol.cp.flags & CP_ORPHAN_PRESENT == 0 {
            return;
        }
        let start = vol.cp.start(g) + 1 + g.cp_payload;
        for i in 0..vol.cp.orphan_blocks(g) {
            let Ok(b) = vol.read_block(start + i) else { continue };
            let n = (le32(&b, g.bs - 12) as usize).min((g.bs - 16) / 4);
            for k in 0..n {
                let ino = le32(&b, 4 * k);
                if ino != 0 && ino < g.max_nid && !self.found.orphans.contains(&ino) {
                    self.found.orphans.push(ino);
                }
            }
        }
    }

    /// Walks the live folders: their paths, and their unlinked entries.
    pub fn live_walk(&mut self) {
        let fs = self.fs;
        let g = &fs.vol.g;
        let mut queue = VecDeque::from([g.root_ino]);
        let mut seen: HashSet<u32> = HashSet::from([g.root_ino]);
        self.found.up.insert(g.root_ino, (0, String::new()));
        while let Some(ino) = queue.pop_front() {
            if seen.len() > MAX_DIRS || !self.say(Step::Done(g.bs as u64)) {
                return;
            }
            let Ok(d) = fs.vol.read_inode(ino) else { continue };
            if !d.is_dir() {
                continue;
            }
            let enc = d.encrypted();
            for (e, used) in dir_items(fs, &d) {
                if used {
                    if e.ftype == dir::FT_DIR && e.name != b"." && e.name != b".." && seen.insert(e.ino) {
                        let name = if enc { format!("#{}", e.ino) } else { String::from_utf8_lossy(&e.name).into_owned() };
                        self.found.up.insert(e.ino, (ino, name));
                        queue.push_back(e.ino);
                    }
                } else if self.found.evidence.len() < MAX_EVIDENCE {
                    self.found.evidence.push(Ev { ino: e.ino, name: e.name, ftype: e.ftype, dir: ino, blk: 0 });
                }
            }
        }
    }

    /// Folders of older copies of folder blocks that did not say whose they
    /// were: the summary names the node, and the node the folder.
    pub fn name_owners(&mut self, ssa: &Ssa) {
        let vol = &self.fs.vol;
        let mut by_blk: HashMap<u32, u32> = HashMap::new();
        for ev in &mut self.found.evidence {
            if ev.dir != 0 || ev.blk == 0 {
                continue;
            }
            let owner = *by_blk.entry(ev.blk).or_insert_with(|| match ssa.owner(ev.blk) {
                Some(Owner::Is(nid, _, _)) => self
                    .found
                    .nodes
                    .get(&nid)
                    .and_then(|v| v.iter().max_by_key(|c| (c.ver, c.blk)))
                    .map(|c| c.ino)
                    .or_else(|| vol.nat_committed(nid).ok().map(|e| e.ino))
                    .unwrap_or(0),
                _ => 0,
            });
            ev.dir = owner;
        }
    }
}

/// The entries of a live folder, in use or not.
fn dir_items(fs: &F2fsFs, d: &Inode) -> Vec<(Dentry, bool)> {
    let g = &fs.vol.g;
    let max = g.max_nid;
    let mut out = Vec::new();
    if d.inline & INLINE_DENTRY != 0 {
        let (a, b) = d.inline_span(g);
        let area = Area::inline(a, b - a);
        out.extend(dir::parse_area(&d.raw, &area).into_iter().map(|e| (e, true)));
        out.extend(entries(&d.raw, &area, true, max));
        return out;
    }
    let area = Area::block(g);
    for i in 0..fs.vol.dir_nblocks(d).min(MAX_DIR_BLOCKS) {
        if let Ok(Some((_, b))) = fs.vol.data_block(d, i) {
            out.extend(dir::parse_area(&b, &area).into_iter().map(|e| (e, true)));
            out.extend(entries(&b, &area, true, max));
        }
    }
    out
}

/// Sorts what a block that is free now holds into the found lists.
fn classify(g: &Geo, b: &[u8], blk: u32, found: &mut Found) {
    let f = g.footer();
    let (nid, ino, next) = (le32(b, f), le32(b, f + 4), le32(b, f + 20));
    if nid != 0 && nid < g.max_nid && ino != 0 && ino < g.max_nid && (next == 0 || g.in_main(next)) {
        let ver = le64(b, f + 12);
        if nid == ino {
            if inode_ok(g, ino, b).is_some() {
                add_inode(found, ino, InodeCopy { blk, ver, old_nat: false });
            }
        } else {
            add_node(found, nid, NodeCopy { blk, ino, ver });
        }
        return;
    }
    let area = Area::block(g);
    let list = entries(b, &area, false, g.max_nid);
    if list.is_empty() {
        return;
    }
    let owner = list.iter().find(|(d, _)| d.name == b".").map_or(0, |(d, _)| d.ino);
    for (d, _) in list {
        if d.name == b"." || d.name == b".." || found.evidence.len() >= MAX_EVIDENCE {
            continue;
        }
        found.evidence.push(Ev { ino: d.ino, name: d.name, ftype: d.ftype, dir: owner, blk });
    }
}

fn add_inode(found: &mut Found, ino: u32, c: InodeCopy) {
    if found.inodes.len() >= MAX_COPIES && !found.inodes.contains_key(&ino) {
        return;
    }
    let v = found.inodes.entry(ino).or_default();
    if let Some(same) = v.iter_mut().find(|x| x.blk == c.blk) {
        same.old_nat |= c.old_nat;
    } else if v.len() < 16 {
        v.push(c);
    }
}

fn add_node(found: &mut Found, nid: u32, c: NodeCopy) {
    if found.nodes.len() >= MAX_NODES && !found.nodes.contains_key(&nid) {
        return;
    }
    let v = found.nodes.entry(nid).or_default();
    if !v.iter().any(|x| x.blk == c.blk) && v.len() < 16 {
        v.push(c);
    }
}

/// The SIT of the checkpoint in use, journal applied.
fn load_sit(vol: &Vol) -> Result<Sit> {
    // recovery takes what it can from a damaged table
    let (segs, _) = super::super::write::read_sit(vol, true)?;
    Ok(Sit { segs })
}
