//! Block maps of inode forks: extent lists in the inode and BMBT trees.

use crate::disk::{be16, be32, be64};
use super::Vol;
use super::inode::*;
use super::util::*;
use crate::fs_core::{FsError, Result};

pub const BMAP_MAGIC: u32 = 0x424D_4150; // BMAP
pub const BMAP_CRC_MAGIC: u32 = 0x424D_4133; // BMA3

/// Header size of a long-pointer btree block.
pub fn lblock_hdr(crc: bool) -> usize {
    if crc { 72 } else { 24 }
}

/// Records a BMBT block of `size` bytes holds (leaf: records; node: keys+ptrs).
pub fn bmbt_maxrecs(size: usize, crc: bool) -> usize {
    let room = size - lblock_hdr(crc);
    room / 16
}

/// Records the in-inode BMBT root holds in a fork of `size` bytes.
pub fn bmdr_maxrecs(size: usize) -> usize {
    (size - 4) / 16
}

/// Upper bound on the extents read from one fork (guards corrupt counts).
const MAX_MAP: usize = 1 << 24;

impl Vol {
    /// Every mapping of the data (`attr` false) or attribute fork.
    pub fn fork_map(&self, ino: &Inode, attr: bool) -> Result<Vec<Extent>> {
        let (fork, fmt, count) = if attr {
            (ino.afork(), ino.aformat(), ino.anextents())
        } else {
            (ino.dfork(), ino.format(), ino.nextents())
        };
        if attr && !ino.has_attr_fork() {
            return Ok(Vec::new());
        }
        let mut out = match fmt {
            FMT_EXTENTS => fork_extents(fork, count)?,
            FMT_BTREE => {
                let read = |fsb, lvl| self.read_bmbt_block(fsb, lvl, ino.ino);
                self.bmbt_walk_with(ino.ino, fork, true, &read)?.0
            }
            FMT_LOCAL | FMT_DEV => Vec::new(),
            f => {
                return Err(FsError::Corrupt(format!(
                    "inode {}: fork format {f}",
                    ino.ino
                )));
            }
        };
        out.retain(|e| e.len > 0);
        // Byte offsets are computed from these; a file is under 2^63 bytes.
        let max_blocks = i64::MAX as u64 / self.sb.bs() as u64;
        if out.iter().any(|e| e.off.checked_add(e.len).is_none_or(|end| end > max_blocks)) {
            return Err(FsError::Corrupt(format!("inode {}: extent past the largest file", ino.ino)));
        }
        out.sort_by_key(|e| e.off);
        for w in out.windows(2) {
            if w[0].off + w[0].len > w[1].off {
                return Err(FsError::Corrupt(format!(
                    "inode {}: overlapping extents",
                    ino.ino
                )));
            }
        }
        // The data of a realtime file is numbered in realtime blocks (with
        // groups: `group << rgblklog | block`), not in AG blocks; the realtime
        // reader checks those against the device.
        let rt_data = !attr && ino.flags() & DIFLAG_REALTIME != 0;
        let bs = self.sb.bs() as u64;
        if rt_data && out.iter().any(|e| e.block.checked_add(e.len).and_then(|b| b.checked_mul(bs)).is_none()) {
            return Err(FsError::Corrupt(format!("inode {}: extent outside the realtime device", ino.ino)));
        }
        for e in out.iter().filter(|_| !rt_data) {
            if !self.sb.fsb_valid(e.block) || !self.sb.fsb_valid(e.block + e.len - 1) {
                return Err(FsError::Corrupt(format!(
                    "inode {}: extent outside the volume",
                    ino.ino
                )));
            }
        }
        Ok(out)
    }

    /// Reads a BMBT block and checks its header.
    pub fn read_bmbt_block(&self, fsb: u64, level: u16, owner: u64) -> Result<Vec<u8>> {
        if !self.sb.fsb_valid(fsb) {
            return Err(FsError::Corrupt("BMBT pointer outside the volume".into()));
        }
        let b = self.read_vec(self.sb.fsb_to_byte(fsb), self.sb.bs())?;
        let crc = self.sb.crc();
        let magic = if crc { BMAP_CRC_MAGIC } else { BMAP_MAGIC };
        if be32(&b, 0) != magic || be16(&b, 4) != level {
            return Err(FsError::Corrupt(format!("bad BMBT block {fsb}")));
        }
        if crc && (!crc_ok(&b, 64) || be64(&b, 56) != owner) {
            return Err(FsError::Corrupt(format!(
                "BMBT block {fsb}: checksum or owner mismatch"
            )));
        }
        if usize::from(be16(&b, 6)) > bmbt_maxrecs(b.len(), crc) {
            return Err(FsError::Corrupt(format!(
                "BMBT block {fsb}: too many records"
            )));
        }
        Ok(b)
    }

    /// Walks a block map tree rooted in the inode fork, its blocks as `read`
    /// gives them: the leaf records in order, and the blocks of the tree.
    /// Without `leaves` the leaf blocks are only listed, not read.
    pub(super) fn bmbt_walk_with(
        &self,
        ino: u64,
        fork: &[u8],
        leaves: bool,
        read: &dyn Fn(u64, u16) -> Result<Vec<u8>>,
    ) -> Result<(Vec<Extent>, Vec<u64>)> {
        let bad = || FsError::Corrupt(format!("inode {ino}: bad BMBT root"));
        if fork.len() < 4 {
            return Err(bad());
        }
        let level = be16(fork, 0);
        let n = usize::from(be16(fork, 2));
        let maxr = bmdr_maxrecs(fork.len());
        if level == 0 || level > 9 || n == 0 || n > maxr {
            return Err(bad());
        }
        let crc = self.sb.crc();
        let h = lblock_hdr(crc);
        // a stack, filled backwards so that the tree is walked left to right
        let mut todo: Vec<(u64, u16)> = (0..n).rev().map(|i| (be64(fork, 4 + maxr * 8 + i * 8), level - 1)).collect();
        let (mut out, mut blocks) = (Vec::new(), Vec::new());
        while let Some((fsb, lvl)) = todo.pop() {
            if blocks.len() >= MAX_MAP {
                return Err(FsError::Corrupt("BMBT too large".into()));
            }
            blocks.push(fsb);
            if lvl == 0 && !leaves {
                continue;
            }
            let b = read(fsb, lvl)?;
            let cnt = usize::from(be16(&b, 6));
            let max = bmbt_maxrecs(b.len(), crc);
            if cnt > max {
                return Err(FsError::Corrupt(format!("BMBT block {fsb}: too many records")));
            }
            if lvl == 0 {
                if out.len() + cnt > MAX_MAP {
                    return Err(FsError::Corrupt("too many extents".into()));
                }
                out.extend((0..cnt).map(|i| decode_extent(&b[h + i * 16..h + i * 16 + 16])));
            } else {
                todo.extend((0..cnt).rev().map(|i| (be64(&b, h + max * 8 + i * 8), lvl - 1)));
            }
        }
        Ok((out, blocks))
    }

    /// The BMBT blocks of a fork (to free them or to count them).
    pub fn bmbt_blocks(&self, ino: &Inode, attr: bool) -> Result<Vec<u64>> {
        let (fork, fmt) = if attr {
            (ino.afork(), ino.aformat())
        } else {
            (ino.dfork(), ino.format())
        };
        if fmt != FMT_BTREE || (attr && !ino.has_attr_fork()) {
            return Ok(Vec::new());
        }
        let read = |fsb, lvl| self.read_bmbt_block(fsb, lvl, ino.ino);
        Ok(self.bmbt_walk_with(ino.ino, fork, false, &read)?.1)
    }

    /// Reads `buf.len()` bytes at byte `pos` of a mapped fork; holes and
    /// unwritten extents read as zeros. `limit` is the fork's byte size.
    pub fn read_mapped(&self, map: &[Extent], pos: u64, buf: &mut [u8]) -> Result<()> {
        self.read_mapped_on(map, pos, buf, false)
    }

    /// Like `read_mapped`; `rt` reads the extents from the realtime device,
    /// where a block number counts blocks from its start.
    pub fn read_mapped_on(
        &self,
        map: &[Extent],
        pos: u64,
        buf: &mut [u8],
        rt: bool,
    ) -> Result<()> {
        let bs = self.sb.bs() as u64;
        buf.fill(0);
        let end = pos + buf.len() as u64;
        let first = pos / bs;
        let i0 = map.partition_point(|e| e.off + e.len <= first);
        for e in &map[i0..] {
            let e_start = e.off * bs;
            if e_start >= end {
                break;
            }
            if e.unwritten {
                continue;
            }
            let e_end = (e.off + e.len) * bs;
            let s = pos.max(e_start);
            let t = end.min(e_end);
            if s >= t {
                continue;
            }
            let at = (s - pos) as usize;
            if rt {
                let phys = e.block * bs + (s - e_start);
                self.read_rt(phys, &mut buf[at..at + (t - s) as usize])?;
                continue;
            }
            let phys = self.sb.fsb_to_byte(e.block) + (s - e_start);
            self.read_exact(phys, &mut buf[at..at + (t - s) as usize])?;
        }
        Ok(())
    }

    /// Reads logical block range [`blk`, `blk + count`) of a fork into one
    /// buffer (directory and attribute blocks). Fails on holes.
    pub fn read_fork_blocks(&self, map: &[Extent], blk: u64, count: u64) -> Result<Vec<u8>> {
        let bs = self.sb.bs();
        // Directory blocks, attribute values and link targets are all far
        // smaller: a longer run is damage, not something to allocate.
        const MOST: u64 = 16 << 20;
        let bytes = count
            .checked_mul(bs as u64)
            .filter(|&b| b <= MOST)
            .ok_or_else(|| FsError::Corrupt("xfs: a metadata run longer than any can be".into()))?;
        let mut out = vec![0u8; bytes as usize];
        let mut at = 0;
        for (fsb, n) in Self::fork_runs(map, blk, count)? {
            let len = n as usize * bs;
            self.read_exact(self.sb.fsb_to_byte(fsb), &mut out[at..at + len])?;
            at += len;
        }
        Ok(out)
    }

    /// Physical runs (fsb, count) of logical blocks [`blk`, `blk + count`).
    pub fn fork_runs(map: &[Extent], blk: u64, count: u64) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        let mut b = blk;
        while b < blk + count {
            let i = map.partition_point(|e| e.off + e.len <= b);
            let e = map
                .get(i)
                .filter(|e| e.off <= b)
                .ok_or_else(|| FsError::Corrupt(format!("hole at block {b} of a fork")))?;
            let n = (e.off + e.len - b).min(blk + count - b);
            out.push((e.block + (b - e.off), n));
            b += n;
        }
        Ok(out)
    }
}
