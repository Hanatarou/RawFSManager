//! The F2FS writer: segment allocation, node and NAT bookkeeping, and the
//! checkpoint that commits a change.
//!
//! One change is one checkpoint, built the way the kernel builds them:
//!
//! 1. New data and node blocks go only to blocks that are free in the
//!    checkpoint in use (the rest of the current segments of the logs, free
//!    segments, or free blocks of partly used segments when free segments
//!    run short), so nothing the current checkpoint references is touched.
//! 2. Changed NAT and SIT blocks are written to their other copy; the new
//!    checkpoint's version bitmaps select those copies. The NAT and SIT
//!    journals of the checkpoint are flushed into the blocks.
//! 3. The new checkpoint pack goes to the other pack slot: checkpoint
//!    block, payload, orphan blocks, the summaries of the six logs, a flush,
//!    then the final checkpoint block and another flush. A pack is valid
//!    only when its first and last blocks agree, so until the last write the
//!    previous pack stays the newest valid one.
//!
//! The pack is written as after a clean unmount (node summaries included,
//! no NAT bits), so the kernel has nothing to recover when it mounts it.

use crate::disk::{le16, le32, le64};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::layout::*;
use super::node::{NatEntry, Vol};
use crate::fs_core::{FsError, Result};

pub const LFS: u8 = 0;
pub const SSR: u8 = 1;

/// One SIT entry.
#[derive(Clone, Copy, Debug)]
pub struct Seg {
    pub vblocks: u16,
    pub typ: u8,
    pub map: [u8; 64],
    pub mtime: u64,
}

impl Seg {
    pub fn parse(b: &[u8]) -> Seg {
        let v = le16(b, 0);
        let mut map = [0u8; 64];
        map.copy_from_slice(&b[2..66]);
        Seg {
            vblocks: v & SIT_VBLOCKS_MASK,
            typ: (v >> 10) as u8,
            map,
            mtime: le64(b, 66),
        }
    }
    fn store(&self, b: &mut [u8]) {
        put16(b, 0, (u16::from(self.typ) << 10) | self.vblocks);
        b[2..66].copy_from_slice(&self.map);
        put64(b, 66, self.mtime);
    }
    pub fn valid(&self, off: usize) -> bool {
        test_bit_be(&self.map, off)
    }
}

/// One log (current segment) with its summary entries.
#[derive(Clone, Debug)]
pub struct Log {
    pub segno: u32,
    /// Next block offset to use.
    pub next: u16,
    pub alloc: u8,
    /// Summary entries (7 bytes each, one per block of the segment).
    pub sum: Vec<u8>,
}

/// What the state of the volume allows.
pub struct Assessment {
    pub needs_recovery: bool,
    pub warnings: Vec<String>,
    /// (dirty, reason) when writing is refused.
    pub refusal: Option<(bool, String)>,
    /// Every reason writing is refused.
    pub all: Vec<crate::fs_engine::WriteBlock>,
}

/// Decides whether the volume may be written, and why not.
pub fn assess(v: &Vol) -> Result<Assessment> {
    let g = &v.g;
    let cp = &v.cp;
    let mut a = Assessment {
        needs_recovery: false,
        warnings: Vec::new(),
        refusal: None,
        all: Vec::new(),
    };
    let refuse = |dirty: bool, m: String, a: &mut Assessment| {
        a.all.push(if dirty {
            crate::fs_engine::WriteBlock::dirty(m.clone())
        } else {
            crate::fs_engine::WriteBlock::general(m.clone())
        });
        if a.refusal.is_none() || dirty {
            a.refusal = Some((dirty, m));
        }
    };
    if cp.flags & CP_UMOUNT == 0 {
        match fsync_after_checkpoint(v) {
            Ok(true) => {
                a.needs_recovery = true;
                a.warnings.push(
                    "roll-forward recovery pending: data synced after the last checkpoint shows after the first write"
                        .into(),
                );
            }
            Ok(false) => a
                .warnings
                .push("the volume was not unmounted cleanly (no data to recover)".into()),
            Err(e) => refuse(
                true,
                format!("the recovery log cannot be read: {e}"),
                &mut a,
            ),
        }
    }
    const FSCK: &str = "run fsck.f2fs first";
    for (flag, what, dirty, remedy) in [
        (CP_ERROR, "the checkpoint is marked with an error", true, FSCK),
        (CP_FSCK, "the volume asks for fsck.f2fs", true, FSCK),
        (CP_QUOTA_NEED_FSCK, "the quota files ask for fsck.f2fs", true, FSCK),
        (CP_RESIZEFS, "a resize was interrupted", true, FSCK),
        (
            CP_DISABLED | CP_DISABLED_QUICK,
            "checkpointing is disabled (checkpoint=disable)",
            true,
            "mount the volume on Linux once to close the disabled mode",
        ),
    ] {
        if cp.flags & flag != 0 {
            a.warnings.push(what.into());
            refuse(dirty, format!("{what}; {remedy}"), &mut a);
        }
    }
    let unsupported = g.features & !WRITE_OK;
    if unsupported != 0 {
        let mut names: Vec<String> = FEATURE_NAMES
            .iter()
            .filter(|(b, _)| unsupported & b != 0)
            .map(|(_, n)| n.to_string())
            .collect();
        if names.is_empty() {
            names.push(format!("0x{unsupported:x}"));
        }
        let why = format!("the writer does not support these features: {}", names.join(", "));
        a.all.push(crate::fs_engine::WriteBlock::feature(names, why.clone()));
        if a.refusal.is_none() {
            a.refusal = Some((false, why));
        }
    }
    if v.nat_journal.keys().any(|&nid| nid >= g.max_nid) {
        refuse(true, format!("the node table journal names nodes the volume cannot have; {FSCK}"), &mut a);
    }
    if g.bs < 4096 {
        refuse(false, "blocks under 4 KiB are not written".into(), &mut a);
    }
    if g.has(F_BLKZONED) {
        if v.zones.is_empty() {
            refuse(
                false,
                "a zoned volume is written only with its zoned device (metadata device first)".into(),
                &mut a,
            );
        } else if g.bs != 4096 {
            // The zoned device's pending blocks are counted in 4 KiB units.
            refuse(false, "zoned volumes with blocks over 4 KiB are not written".into(), &mut a);
        } else if g.segs_per_sec < 2 {
            refuse(false, "zoned volumes with one segment per zone are not written".into(), &mut a);
        } else if v.zones[0].start_blk < g.main_blkaddr {
            refuse(false, "the metadata area is not on the first device".into(), &mut a);
        }
    }
    if cp.flags & CP_LARGE_NAT_BITMAP != 0 && cp.checksum_offset() != CP_BITMAP_OFFSET {
        refuse(false, "deprecated large NAT bitmap layout".into(), &mut a);
    }
    if cp.pack_total() > g.bps {
        refuse(true, "checkpoint pack too large".into(), &mut a);
    }
    Ok(a)
}

/// The node blocks of the warm node log written after the checkpoint, in
/// log order, as roll-forward recovery follows them: (block address, block).
/// The chain ends at the first block that is not a node of this checkpoint.
pub fn chain_walk(v: &Vol) -> Result<Vec<(u32, Vec<u8>)>> {
    let g = &v.g;
    let cp = &v.cp;
    let (segno, off) = cp.cur(WARM_NODE);
    let mut blk = g.seg_start(segno) + u32::from(off);
    let mut ver = cp.version;
    let nocrc = cp.flags & CP_NOCRC_RECOVERY != 0;
    if !nocrc && cp.flags & CP_CRC_RECOVERY != 0 {
        ver |= u64::from(cp.crc()) << 32;
    }
    let f = g.footer();
    let mut out: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut seen = HashSet::new();
    loop {
        if !g.in_main(blk) || !seen.insert(blk) {
            return Ok(out);
        }
        // the chain is held in memory: bound it in blocks and in bytes
        if out.len() >= MAX_CHAIN.min(MAX_CHAIN_BYTES / v.g.bs.max(1)) {
            return Err(FsError::Unsupported(
                "the roll-forward chain is longer than this engine follows".into(),
            ));
        }
        let b = v.read_block(blk)?;
        let node_ver = le64(&b, f + 12);
        let matches = if nocrc {
            node_ver as u32 == ver as u32
        } else {
            node_ver == ver
        };
        if !matches {
            return Ok(out);
        }
        let next = le32(&b, f + 20);
        out.push((blk, b));
        if next == blk {
            return Ok(out);
        }
        blk = next;
    }
}

/// Most node blocks of a roll-forward chain that are followed.
const MAX_CHAIN: usize = 1 << 16;
const MAX_CHAIN_BYTES: usize = 256 << 20;

/// Whether the warm node log holds fsync-marked direct nodes written after
/// the checkpoint: the kernel would replay them on its next mount.
fn fsync_after_checkpoint(v: &Vol) -> Result<bool> {
    let f = v.g.footer();
    Ok(chain_walk(v)?.iter().any(|(_, b)| le32(b, f + 8) & 2 != 0))
}

/// The writer's view of the committed checkpoint.
pub struct Writer {
    /// SIT entries of every main segment, journal applied.
    pub sit: Vec<Seg>,
    /// Segments whose entry sits in the SIT journal: their blocks must be
    /// written at the next checkpoint, which empties the journal.
    pub sit_journal: BTreeSet<u32>,
    pub logs: Vec<Log>,
    /// Extra information of the warm data summary.
    /// Written back as it was read: the lifetime counter is kept by the
    /// kernel and fsck does not check it.
    pub kbytes_written: u64,
    /// Orphan blocks, carried into every new pack.
    pub orphans: Vec<Vec<u8>>,
}

/// The segment information table of the checkpoint in use with its journal
/// on top, and the segments the journal named. `lenient` passes over a
/// journal that is too long or names a segment out of range: recovery reads
/// what it can, the writer refuses.
pub(super) fn read_sit(v: &Vol, lenient: bool) -> Result<(Vec<Seg>, BTreeSet<u32>)> {
    let g = &v.g;
    let mut sit = Vec::with_capacity(g.main_segs as usize);
    let per = g.sit_per_block as u32;
    for idx in 0..g.main_segs.div_ceil(per) {
        let b = v.read_block(sit_block_addr(g, &v.sit_bitmap, idx, false))?;
        for k in 0..per {
            if idx * per + k >= g.main_segs {
                break;
            }
            let at = k as usize * SIT_ENTRY_SIZE;
            sit.push(Seg::parse(&b[at..at + SIT_ENTRY_SIZE]));
        }
    }
    let j = v.cp_journal(true)?;
    let mut n = usize::from(le16(&j, 0));
    if 2 + n * 78 > j.len() {
        if !lenient {
            return Err(FsError::Corrupt("SIT journal too long".into()));
        }
        n = j.len().saturating_sub(2) / 78;
    }
    let mut named = BTreeSet::new();
    for i in 0..n {
        let at = 2 + i * 78;
        let segno = le32(&j, at);
        if segno >= g.main_segs {
            if !lenient {
                return Err(FsError::Corrupt("SIT journal entry out of range".into()));
            }
            continue;
        }
        sit[segno as usize] = Seg::parse(&j[at + 4..at + 78]);
        named.insert(segno);
    }
    Ok((sit, named))
}

impl Writer {
    pub fn load(v: &Vol) -> Result<Writer> {
        let g = &v.g;
        let cp = &v.cp;
        let (sit, sit_journal) = read_sit(v, false)?;
        for (i, s) in sit.iter().enumerate() {
            let count: u32 = s.map.iter().map(|b| b.count_ones()).sum();
            if count != u32::from(s.vblocks) || u32::from(s.vblocks) > g.bps {
                return Err(FsError::Corrupt(format!(
                    "SIT entry of segment {i} does not match its bitmap"
                )));
            }
        }
        let logs = load_logs(v)?;
        let kbytes_written = if cp.flags & CP_COMPACT_SUM == 0 {
            let b = v.read_block(cp.data_sum_blk(g, WARM_DATA))?;
            le64(&b, g.entries_in_sum * SUMMARY_SIZE + 2)
        } else {
            0
        };
        let mut orphans = Vec::new();
        if cp.flags & CP_ORPHAN_PRESENT != 0 {
            let start = cp.start(g) + 1 + g.cp_payload;
            for i in 0..cp.orphan_blocks(g) {
                orphans.push(v.read_block(start + i)?);
            }
        }
        Ok(Writer {
            sit,
            sit_journal,
            logs,
            kbytes_written,
            orphans,
        })
    }

    /// Forgets the change in progress.
    pub fn rollback(&mut self, v: &mut Vol) {
        v.zone_clear();
        v.nat_dirty.clear();
        v.node_dirty.clear();
        v.data_dirty.clear();
        v.clear_caches();
    }
}

/// Address of SIT block `idx` (current copy, or the other one).
pub fn sit_block_addr(g: &Geo, bitmap: &[u8], idx: u32, other: bool) -> u32 {
    let mut a = g.sit_blkaddr + idx;
    if test_bit_be(bitmap, idx as usize) != other {
        a += g.sit_blocks;
    }
    a
}

pub(super) fn load_logs(v: &Vol) -> Result<Vec<Log>> {
    let g = &v.g;
    let cp = &v.cp;
    let entries = g.bps as usize * SUMMARY_SIZE;
    let mut logs: Vec<Log> = (0..LOGS)
        .map(|log| {
            let (segno, next) = cp.cur(log);
            Log {
                segno,
                next,
                alloc: cp.alloc_type(log),
                sum: vec![0u8; entries],
            }
        })
        .collect();
    let mut first_node = 0;
    if cp.flags & CP_COMPACT_SUM != 0 {
        let mut blk = cp.start(g) + cp.pack_start_sum();
        let mut b = v.read_block(blk)?;
        let mut at = 2 * g.sum_journal_size;
        for log in logs.iter_mut().take(3) {
            let n = if log.alloc == SSR {
                g.bps as usize
            } else {
                usize::from(log.next)
            };
            for j in 0..n {
                log.sum[j * SUMMARY_SIZE..(j + 1) * SUMMARY_SIZE]
                    .copy_from_slice(&b[at..at + SUMMARY_SIZE]);
                at += SUMMARY_SIZE;
                if at + SUMMARY_SIZE <= g.bs - 5 {
                    continue;
                }
                blk += 1;
                b = v.read_block(blk)?;
                at = 0;
            }
        }
        first_node = 3;
    }
    for (i, log) in logs.iter_mut().enumerate().skip(first_node) {
        let b = if i < 3 {
            v.read_block(cp.data_sum_blk(g, i))?
        } else if cp.has_node_summaries() {
            v.read_block(cp.node_sum_blk(g, i))?
        } else {
            // Rebuilt from the node blocks, as the kernel does.
            let mut sum = vec![0u8; g.bs];
            let start = g.seg_start(log.segno);
            for k in 0..g.bps {
                let nb = v.read_block(start + k)?;
                put32(&mut sum, k as usize * SUMMARY_SIZE, le32(&nb, g.footer()));
            }
            sum
        };
        log.sum.copy_from_slice(&b[..entries]);
    }
    Ok(logs)
}

/// The change in progress.
pub struct Txn {
    pub logs: Vec<Log>,
    /// SIT entries changed so far.
    pub sit: HashMap<u32, Seg>,
    pub d_blocks: i64,
    pub d_nodes: i64,
    pub d_inodes: i64,
    /// Node ids taken by this change.
    pub new_nids: HashSet<u32>,
    pub nid_hint: u32,
    pub max_nid_used: u32,
    /// Segments free in the checkpoint in use that no log has taken yet.
    pub free_segs: i64,
    /// Free blocks held in use for now (the fsync chain, which recovery
    /// still reads while it allocates); released before the checkpoint.
    pub held: Vec<u32>,
    /// Segments `[from, to)` that take no new blocks (the section being
    /// collected by the garbage collector).
    pub avoid: Option<(u32, u32)>,
    /// The collector may take the segments kept in reserve.
    pub use_reserve: bool,
}

impl Txn {
    pub fn new(v: &Vol, w: &Writer) -> Txn {
        Txn {
            logs: w.logs.clone(),
            sit: HashMap::new(),
            d_blocks: 0,
            d_nodes: 0,
            d_inodes: 0,
            new_nids: HashSet::new(),
            nid_hint: v.cp.next_free_nid(),
            max_nid_used: 0,
            free_segs: i64::from(v.cp.free_segment_count()),
            held: Vec::new(),
            avoid: None,
            use_reserve: false,
        }
    }

    fn avoided(&self, segno: u32) -> bool {
        self.avoid.is_some_and(|(a, b)| segno >= a && segno < b)
    }

    pub fn seg<'a>(&'a self, w: &'a Writer, segno: u32) -> &'a Seg {
        self.sit.get(&segno).unwrap_or(&w.sit[segno as usize])
    }

    fn seg_mut(&mut self, w: &Writer, segno: u32) -> &mut Seg {
        self.sit
            .entry(segno)
            .or_insert_with(|| w.sit[segno as usize])
    }

    pub fn is_log_seg_pub(&self, w: &Writer, segno: u32) -> bool {
        self.is_log_seg(w, segno)
    }

    fn is_log_seg(&self, w: &Writer, segno: u32) -> bool {
        self.logs.iter().any(|l| l.segno == segno) || w.logs.iter().any(|l| l.segno == segno)
    }

    /// Whether block `off` of `segno` is free both in the checkpoint in use
    /// and now.
    fn block_free(&self, w: &Writer, segno: u32, off: usize) -> bool {
        !w.sit[segno as usize].valid(off) && !self.seg(w, segno).valid(off)
    }

    /// Marks a block valid.
    pub fn validate(&mut self, g: &Geo, w: &Writer, blk: u32, mtime: u64) {
        let (segno, off) = g.seg_off(blk);
        let s = self.seg_mut(w, segno);
        if !s.valid(off) {
            set_bit_be(&mut s.map, off, true);
            s.vblocks += 1;
            s.mtime = mtime;
        }
    }

    /// Keeps a block that is free on disk from being allocated until
    /// `release_held`.
    pub fn hold(&mut self, g: &Geo, w: &Writer, blk: u32, mtime: u64) {
        if !g.in_main(blk) {
            return;
        }
        let (segno, off) = g.seg_off(blk);
        if !self.seg(w, segno).valid(off) {
            self.validate(g, w, blk, mtime);
            self.held.push(blk);
        }
    }

    /// Frees the blocks taken by `hold`.
    pub fn release_held(&mut self, g: &Geo, w: &Writer) -> Result<()> {
        for blk in std::mem::take(&mut self.held) {
            self.invalidate(g, w, blk)?;
        }
        Ok(())
    }

    /// Marks a block free.
    pub fn invalidate(&mut self, g: &Geo, w: &Writer, blk: u32) -> Result<()> {
        if !g.in_main(blk) {
            return Err(FsError::Corrupt(format!(
                "block 0x{blk:x} outside the main area"
            )));
        }
        let (segno, off) = g.seg_off(blk);
        let s = self.seg_mut(w, segno);
        if !s.valid(off) {
            return Err(FsError::Corrupt(format!(
                "block 0x{blk:x} is in use but free in the SIT"
            )));
        }
        set_bit_be(&mut s.map, off, false);
        s.vblocks -= 1;
        Ok(())
    }

    /// Takes a block of log `log` for a block with summary `sum` (nid,
    /// version, offset in node).
    pub fn alloc(&mut self, v: &Vol, w: &Writer, log: usize, sum: (u32, u8, u16)) -> Result<u32> {
        let g = &v.g;
        let l = &self.logs[log];
        let segno = l.segno;
        let off = usize::from(l.next);
        if off >= g.bps as usize || !self.block_free(w, segno, off) {
            return Err(FsError::Corrupt("log position is not free".into()));
        }
        let blk = g.seg_start(segno) + off as u32;
        v.zone_reserve(blk);
        let e = &mut self.logs[log].sum[off * SUMMARY_SIZE..(off + 1) * SUMMARY_SIZE];
        put32(e, 0, sum.0);
        e[4] = sum.1;
        put16(e, 5, sum.2);
        self.validate(g, w, blk, v.cp_mtime());
        // The next free position, or a new segment right away: a log never
        // stays full.
        let next = (off + 1..g.bps as usize).find(|&o| self.block_free(w, segno, o));
        match next {
            Some(o) => self.logs[log].next = o as u16,
            None => self.next_segment(v, w, log)?,
        }
        Ok(blk)
    }

    /// Moves log `log` to a new segment, after writing the summary of the
    /// one it leaves to the SSA area.
    fn next_segment(&mut self, v: &Vol, w: &Writer, log: usize) -> Result<()> {
        let g = &v.g;
        let old = self.logs[log].segno;
        let node = log >= 3;
        let rsvd = i64::from(v.cp.rsvd_segment_count());
        let fresh = if self.free_segs > rsvd + 1 || (self.use_reserve && self.free_segs > 0) {
            self.find_free_segment(g, w, old)
        } else {
            None
        };
        let (segno, alloc, next) = if let Some(s) = fresh { (s, LFS, 0u16) } else {
            let (s, o) = self.find_ssr_segment(g, w, node).ok_or_else(|| {
                FsError::WriteRefused("not enough free space on the volume".into())
            })?;
            (s, SSR, o)
        };
        // The summary of the segment left, in its SSA block.
        let mut b = vec![0u8; g.sum_blksize];
        let l = &self.logs[log];
        b[..l.sum.len()].copy_from_slice(&l.sum);
        b[g.sum_blksize - 5] = if node { SUM_TYPE_NODE } else { SUM_TYPE_DATA };
        v.write_summary(old, &b)?;
        let mut sum = vec![0u8; g.bps as usize * SUMMARY_SIZE];
        if alloc == SSR {
            let b = v.read_summary(segno)?;
            let n = sum.len();
            sum.copy_from_slice(&b[..n]);
        } else {
            self.free_segs -= 1;
        }
        let s = self.seg_mut(w, segno);
        s.typ = log as u8;
        self.logs[log] = Log {
            segno,
            next,
            alloc,
            sum,
        };
        Ok(())
    }

    /// After blocks of the segment of log `log` were taken by recovery (not
    /// by `alloc`): moves the log to its next free block, or to a new
    /// segment when none is left.
    pub fn resync_log(&mut self, v: &Vol, w: &Writer, log: usize) -> Result<()> {
        let g = &v.g;
        let segno = self.logs[log].segno;
        let from = usize::from(self.logs[log].next);
        match (from..g.bps as usize).find(|&o| self.block_free(w, segno, o)) {
            Some(o) => self.logs[log].next = o as u16,
            None => self.next_segment(v, w, log)?,
        }
        Ok(())
    }

    fn seg_free(&self, w: &Writer, segno: u32) -> bool {
        w.sit[segno as usize].vblocks == 0
            && self.seg(w, segno).vblocks == 0
            && !self.is_log_seg(w, segno)
    }

    fn find_free_segment(&self, g: &Geo, w: &Writer, after: u32) -> Option<u32> {
        let n = g.main_segs;
        let sps = g.segs_per_sec;
        if sps > 1 {
            // The next segment of the same section, else a whole free
            // section with no log in it.
            let next = after + 1;
            if !next.is_multiple_of(sps) && next < n && self.seg_free(w, next) {
                return Some(next);
            }
            let secs = n / sps;
            let start = (after / sps + 1) % secs.max(1);
            for k in 0..secs {
                let sec = (start + k) % secs;
                if (sec * sps..(sec + 1) * sps).all(|s| self.seg_free(w, s)) {
                    return Some(sec * sps);
                }
            }
            return None;
        }
        (1..=n)
            .map(|k| (after + k) % n)
            .find(|&s| self.seg_free(w, s))
    }

    /// A partly used segment of the same kind (data or node) with a block
    /// free both in the checkpoint and now: the one with most room.
    fn find_ssr_segment(&self, g: &Geo, w: &Writer, node: bool) -> Option<(u32, u16)> {
        if g.segs_per_sec > 1 || g.has(F_BLKZONED) {
            return None;
        }
        let mut best: Option<(u32, u32)> = None;
        for segno in 0..g.main_segs {
            if self.is_log_seg(w, segno) || self.avoided(segno) {
                continue;
            }
            let now = self.seg(w, segno);
            let then = &w.sit[segno as usize];
            if then.vblocks == 0 && now.vblocks == 0 {
                continue;
            }
            if (then.typ >= 3) != node || u32::from(then.vblocks) >= g.bps {
                continue;
            }
            let used: u32 = then
                .map
                .iter()
                .zip(now.map.iter())
                .map(|(a, b)| (a | b).count_ones())
                .sum();
            if used < g.bps && best.is_none_or(|(_, u)| used < u) {
                best = Some((segno, used));
            }
        }
        let (segno, _) = best?;
        let off = (0..g.bps as usize).find(|&o| self.block_free(w, segno, o))?;
        Some((segno, off as u16))
    }

    /// Whether `data` more data blocks (in log `data_log`) and `nodes` more
    /// node blocks (in log `node_log`) surely fit, so that a change can be
    /// refused before it writes anything. Counts what the logs have left,
    /// whole free segments above the reserve, and (only when those are not
    /// enough) the holes SSR can reuse; one spare block per kind, as a log
    /// moves on as soon as it fills.
    pub fn has_room(
        &self,
        v: &Vol,
        w: &Writer,
        data_log: usize,
        node_log: usize,
        data: u64,
        nodes: u64,
    ) -> bool {
        let g = &v.g;
        let bps = u64::from(g.bps);
        let left_in = |log: usize| {
            let l = &self.logs[log];
            (usize::from(l.next)..g.bps as usize)
                .filter(|&o| self.block_free(w, l.segno, o))
                .count() as u64
        };
        let mut d = left_in(data_log);
        let mut n = left_in(node_log);
        let rsvd = i64::from(v.cp.rsvd_segment_count());
        let keep = if self.use_reserve { 1 } else { rsvd + 1 };
        // Free segments; with sections of several segments only whole free
        // sections take a log.
        let free = if g.segs_per_sec > 1 {
            let sps = g.segs_per_sec;
            (0..g.main_segs / sps)
                .filter(|&sec| {
                    (sec * sps..(sec + 1) * sps).all(|s| self.seg_free(w, s) && !self.avoided(s))
                })
                .count() as i64
                * i64::from(sps)
        } else {
            self.free_segs
        };
        let lfs = (free - keep).max(0) as u64 * bps;
        let fits =
            |d: u64, n: u64| data < d + lfs && nodes < n + lfs && data + nodes + 2 <= d + n + lfs;
        if fits(d, n) {
            return true;
        }
        if g.segs_per_sec > 1 || g.has(F_BLKZONED) {
            return false;
        }
        for segno in 0..g.main_segs {
            if self.is_log_seg(w, segno) || self.avoided(segno) {
                continue;
            }
            let then = &w.sit[segno as usize];
            let now = self.seg(w, segno);
            if then.vblocks == 0 && now.vblocks == 0 {
                continue;
            }
            let used: u64 = then
                .map
                .iter()
                .zip(now.map.iter())
                .map(|(a, b)| u64::from((a | b).count_ones()))
                .sum();
            let holes = bps.saturating_sub(used);
            if then.typ >= 3 {
                n += holes;
            } else {
                d += holes;
            }
        }
        fits(d, n)
    }

    /// Takes a free node id.
    pub fn alloc_nid(&mut self, v: &Vol) -> Result<u32> {
        let g = &v.g;
        let max = g.max_nid;
        let reserved = |nid: u32| {
            nid < 3
                || nid == g.root_ino
                || nid == g.node_ino
                || nid == g.meta_ino
                || g.qf_ino.contains(&nid)
        };
        let start = self.nid_hint.clamp(3, max.saturating_sub(1).max(3));
        let mut nid = start;
        let mut scanned = 0u64;
        // A free id comes after at most as many taken ones as there are
        // nodes: looking further means the node table is damaged.
        let taken = u64::from(v.cp.valid_node_count()) + self.new_nids.len() as u64 + 4096;
        while scanned < u64::from(max).min(taken) {
            if nid >= max {
                nid = 3;
            }
            if !reserved(nid) && !self.new_nids.contains(&nid) {
                let e = v.nat(nid)?;
                if e.blk == NULL_ADDR {
                    self.new_nids.insert(nid);
                    self.nid_hint = nid.saturating_add(1);
                    self.max_nid_used = self.max_nid_used.max(nid);
                    return Ok(nid);
                }
            }
            nid = nid.saturating_add(1);
            scanned += 1;
        }
        Err(FsError::WriteRefused(
            "no free node id (inode table full)".into(),
        ))
    }
}

impl Vol {
    /// Writes the summary block of a segment.
    pub fn write_summary(&self, segno: u32, sum: &[u8]) -> Result<()> {
        let (blk, at) = self.summary_at(segno);
        if self.g.sum_blksize == self.g.bs {
            return self.write_block(blk, sum);
        }
        let mut b = self.read_block(blk)?;
        b[at..at + sum.len()].copy_from_slice(sum);
        self.write_block(blk, &b)
    }

    pub fn write_block(&self, blk: u32, data: &[u8]) -> Result<()> {
        debug_assert_eq!(data.len() % self.g.bs, 0);
        let pos = self.g.pos(self.base, blk);
        crate::disk::write_all_at(&*self.src, pos, data)?;
        Ok(())
    }

    /// A block of a zoned device that the log took: it is written, in
    /// order with the others, even if only with zeros.
    pub fn zone_reserve(&self, blk: u32) {
        if let Some(z) = self.zones.iter().find(|z| z.covers(blk)) {
            z.reserve(blk);
        }
    }

    /// Forgets the blocks waiting for the zoned devices (a change failed).
    pub fn zone_clear(&self) {
        for z in &self.zones {
            z.pending.clear();
        }
    }

    pub fn flush(&self) -> Result<()> {
        self.src.flush()?;
        Ok(())
    }

    /// Segment age written into changed SIT entries.
    pub fn cp_mtime(&self) -> u64 {
        le64(&self.cp.raw, 168)
    }

    /// Footer checkpoint version for nodes written now: the version of the
    /// checkpoint that will commit them, which no recovery of the current
    /// checkpoint ever follows.
    pub fn node_cp_ver(&self) -> u64 {
        self.cp.version.saturating_add(1)
    }
}

/// Writes every changed NAT entry and the journal into their blocks (the
/// other copy of each), and returns the new NAT version bitmap.
fn write_nat(v: &mut Vol, g: &Geo) -> Result<Vec<u8>> {
    let mut nat_blocks: BTreeMap<u32, Vec<(u32, NatEntry)>> = BTreeMap::new();
    let per = g.nat_per_block as u32;
    for (&nid, e) in v.nat_journal.iter().chain(v.nat_dirty.iter()) {
        nat_blocks.entry(nid / per).or_default().push((nid, *e));
    }
    let mut nat_bitmap = v.nat_bitmap.clone();
    for (&idx, entries) in &nat_blocks {
        let mut b = (*v.nat_block(idx)?).clone();
        // Journal first, then this change (the chain above keeps that
        // order inside each block).
        for (nid, e) in entries {
            let at = (nid % per) as usize * NAT_ENTRY_SIZE;
            e.store(&mut b[at..at + NAT_ENTRY_SIZE]);
        }
        v.write_block(v.nat_block_addr(idx, true), &b)?;
        let cur = test_bit_be(&nat_bitmap, idx as usize);
        set_bit_be(&mut nat_bitmap, idx as usize, !cur);
    }
    Ok(nat_bitmap)
}

/// Writes the SIT blocks that changed (the other copy of each), and returns
/// the whole new SIT and its version bitmap.
fn write_sit(v: &mut Vol, w: &Writer, t: &Txn, g: &Geo) -> Result<(Vec<Seg>, Vec<u8>)> {
    let bs = g.bs;
    let mut sit = w.sit.clone();
    for (&segno, s) in &t.sit {
        sit[segno as usize] = *s;
    }
    let sper = g.sit_per_block as u32;
    let mut sit_idx: BTreeSet<u32> = t.sit.keys().map(|s| s / sper).collect();
    sit_idx.extend(w.sit_journal.iter().map(|s| s / sper));
    let mut sit_bitmap = v.sit_bitmap.clone();
    for &idx in &sit_idx {
        let mut b = vec![0u8; bs];
        for k in 0..sper {
            let segno = idx * sper + k;
            if segno >= g.main_segs {
                break;
            }
            let at = k as usize * SIT_ENTRY_SIZE;
            sit[segno as usize].store(&mut b[at..at + SIT_ENTRY_SIZE]);
        }
        v.write_block(sit_block_addr(g, &sit_bitmap, idx, true), &b)?;
        let cur = test_bit_be(&sit_bitmap, idx as usize);
        set_bit_be(&mut sit_bitmap, idx as usize, !cur);
    }
    Ok((sit, sit_bitmap))
}

/// Writes the NAT, SIT and checkpoint pack for the change in `t`; on
/// success the new checkpoint is the one in use.
pub fn commit(v: &mut Vol, w: &mut Writer, t: Txn) -> Result<()> {
    let g = v.g.clone();
    let bs = g.bs;
    let nat_bitmap = write_nat(v, &g)?;
    let (sit, sit_bitmap) = write_sit(v, w, &t, &g)?;
    // ---- counters.
    let logs = &t.logs;
    let free = (0..g.main_segs)
        .filter(|&s| sit[s as usize].vblocks == 0 && logs.iter().all(|l| l.segno != s))
        .count() as u32;
    let old = &v.cp;
    let valid_blocks = old.valid_block_count() as i64 + t.d_blocks;
    let valid_nodes = i64::from(old.valid_node_count()) + t.d_nodes;
    let valid_inodes = i64::from(old.valid_inode_count()) + t.d_inodes;
    if valid_blocks < 0
        || valid_blocks as u64 > old.user_block_count()
        || valid_nodes < 0
        || valid_inodes < 0
    {
        return Err(FsError::WriteRefused(
            "not enough free space on the volume".into(),
        ));
    }
    let sit_nodes: u64 = sit
        .iter()
        .filter(|s| s.typ >= 3)
        .map(|s| u64::from(s.vblocks))
        .sum();
    if sit_nodes != valid_nodes as u64 {
        return Err(FsError::Corrupt(format!(
            "node count mismatch ({sit_nodes} in the SIT, {valid_nodes} counted)"
        )));
    }
    // ---- the checkpoint block.
    let mut cp = old.clone();
    cp.pack = 1 - old.pack;
    cp.version = old.version.saturating_add(1);
    cp.other_invalid = false;
    let raw = &mut cp.raw;
    put64(raw, CP_VERSION_AT, cp.version);
    put64(raw, CP_VALID_BLOCKS_AT, valid_blocks as u64);
    put32(raw, CP_FREE_SEGMENTS_AT, free);
    for (log, l) in logs.iter().enumerate() {
        if log < 3 {
            put32(raw, CP_DATA_SEGNO_AT + 4 * log, l.segno);
            put16(raw, CP_DATA_BLKOFF_AT + 2 * log, l.next);
        } else {
            put32(raw, CP_NODE_SEGNO_AT + 4 * (log - 3), l.segno);
            put16(raw, CP_NODE_BLKOFF_AT + 2 * (log - 3), l.next);
        }
        raw[CP_ALLOC_TYPE_AT + log] = l.alloc;
    }
    let mut flags =
        old.flags & (CP_CRC_RECOVERY | CP_NOCRC_RECOVERY | CP_LARGE_NAT_BITMAP | CP_ORPHAN_PRESENT);
    flags |= CP_UMOUNT;
    if w.orphans.is_empty() {
        flags &= !CP_ORPHAN_PRESENT;
    }
    put32(raw, CP_FLAGS_AT, flags);
    cp.flags = flags;
    let orphan_blocks = w.orphans.len() as u32;
    let start_sum = 1 + g.cp_payload + orphan_blocks;
    let total = start_sum + 6 + 1;
    if total > g.bps {
        return Err(FsError::WriteRefused("checkpoint pack too large".into()));
    }
    put32(raw, CP_PACK_TOTAL_AT, total);
    put32(raw, CP_PACK_START_SUM_AT, start_sum);
    let valid_nodes = u32::try_from(valid_nodes).map_err(|_| FsError::Corrupt("more valid node blocks than the checkpoint can count".into()))?;
    put32(raw, CP_VALID_NODES_AT, valid_nodes);
    put32(raw, CP_VALID_INODES_AT, valid_inodes as u32);
    let next_nid = if t.max_nid_used >= old.next_free_nid() {
        t.max_nid_used.saturating_add(1).min(g.max_nid.saturating_sub(1))
    } else {
        old.next_free_nid()
    };
    put32(raw, CP_NEXT_NID_AT, next_nid);
    let ((na, nl), (sa, sl)) = cp.bitmap_spans(&g);
    cp.raw[na..na + nl].copy_from_slice(&nat_bitmap[..nl]);
    cp.raw[sa..sa + sl].copy_from_slice(&sit_bitmap[..sl]);
    let ofs = cp.checksum_offset();
    let crc =
        cp_crc(&cp.raw[..bs]).ok_or_else(|| FsError::Corrupt("bad checksum offset".into()))?;
    put32(&mut cp.raw, ofs, crc);
    // ---- the pack.
    let start = g.cp_blkaddr + (cp.pack << g.log_bps);
    let mut pack: Vec<u8> = Vec::with_capacity((total as usize - 1) * bs);
    pack.extend_from_slice(&cp.raw);
    for o in &w.orphans {
        pack.extend_from_slice(o);
    }
    for (log, l) in logs.iter().enumerate() {
        let mut b = vec![0u8; bs];
        b[..l.sum.len()].copy_from_slice(&l.sum);
        let j = g.entries_in_sum * SUMMARY_SIZE;
        if log == WARM_DATA {
            put64(&mut b, j + 2, w.kbytes_written);
        }
        b[bs - 5] = if log >= 3 {
            SUM_TYPE_NODE
        } else {
            SUM_TYPE_DATA
        };
        pack.extend_from_slice(&b);
    }
    // Data first: the zoned devices take their blocks now.
    v.flush()?;
    v.write_block(start, &pack)?;
    v.flush()?;
    v.write_block(start + total - 1, &cp.raw[..bs])?;
    v.flush()?;
    // ---- the new checkpoint is in use.
    w.sit = sit;
    w.sit_journal.clear();
    w.logs = t.logs;
    v.nat_bitmap = nat_bitmap;
    v.sit_bitmap = sit_bitmap;
    v.nat_journal.clear();
    v.nat_dirty.clear();
    v.node_dirty.clear();
    v.data_dirty.clear();
    v.cp = cp;
    v.clear_caches();
    crate::disk::clear_read_cache();
    Ok(())
}
