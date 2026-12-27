//! Quota files (`quota_ino`): the usage of each user, group and project
//! follows what an operation changes. The files are the same tree format
//! (`vfsv1`) as the ext4 ones; each change is folded into them when the
//! operation is committed, by comparing every inode with its committed
//! state. Limits are not touched and not enforced.

use crate::disk::{le16, le32, le64};
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::quota_vfsv1::{self, QBLK};


/// (kind, id) -> change in (bytes, inodes).
type Usage = BTreeMap<(usize, u32), (i64, i64)>;

/// What an inode node counts for: its owner in each kind, and its bytes.
fn charge(g: &Geo, b: &[u8]) -> Option<([u32; 3], i64)> {
    let f = g.footer();
    let (nid, ino) = (le32(b, f), le32(b, f + 4));
    if nid != ino || le16(b, 0) == 0 || le32(b, 12) == 0 {
        return None;
    }
    let project = if b[3] & EXTRA_ATTR != 0 && usize::from(le16(b, I_EXTRA)) >= 8 {
        le32(b, I_EXTRA + 4)
    } else {
        0
    };
    // the block of the inode itself is not charged
    let bytes = i64::try_from(le64(b, 24).saturating_sub(1).saturating_mul(g.bs as u64)).unwrap_or(i64::MAX);
    Some(([le32(b, 4), le32(b, 8), project], bytes))
}

impl Op<'_> {
    pub(super) fn has_quota_files(&self) -> bool {
        self.g().has(F_QUOTA_INO)
    }

    /// Folds what this operation changed into the quota files.
    pub(super) fn apply_quota(&mut self) -> Result<()> {
        if !self.has_quota_files() {
            return Ok(());
        }
        let g = self.g().clone();
        let f = g.footer();
        let mut cand: BTreeSet<u32> = self.dropped.iter().copied().collect();
        for (&nid, b) in &self.v.node_dirty {
            if le32(b, f + 4) == nid {
                cand.insert(nid);
            }
        }
        let mut usage = Usage::new();
        for nid in cand {
            if g.qf_ino.contains(&nid) || nid == g.node_ino || nid == g.meta_ino {
                continue;
            }
            let before = {
                let e = self.v.nat_committed(nid)?;
                if e.blk == NULL_ADDR || e.blk == NEW_ADDR || !g.in_main(e.blk) {
                    None
                } else {
                    charge(&g, &self.v.read_block(e.blk)?)
                }
            };
            let after = self
                .v
                .node_dirty
                .get(&nid)
                .and_then(|b| charge(&g, b));
            for (side, sign) in [(before, -1i64), (after, 1)] {
                if let Some((ids, bytes)) = side {
                    for (kind, id) in ids.iter().enumerate() {
                        let c = usage.entry((kind, *id)).or_default();
                        c.0 += sign * bytes;
                        c.1 += sign;
                    }
                }
            }
        }
        for kind in 0..3 {
            let ino = g.qf_ino[kind];
            if ino == 0 {
                continue;
            }
            let mine: Vec<(u32, (i64, i64))> = usage
                .iter()
                .filter(|((k, _), (b, n))| *k == kind && (*b != 0 || *n != 0))
                .map(|(&(_, id), &c)| (id, c))
                .collect();
            if mine.is_empty() {
                continue;
            }
            let mut file = QFile::load(self, ino)?;
            for (id, (bytes, inodes)) in mine {
                quota_vfsv1::update(&mut file, id, bytes, inodes, self.now.0)?;
            }
            file.store(self, ino)?;
        }
        Ok(())
    }
}

/// The content of one quota file, as 1 KiB blocks, plus what was loaded.
struct QFile {
    data: Vec<u8>,
    original: Vec<u8>,
}

impl quota_vfsv1::Blocks for QFile {
    fn get(&mut self, n: u64) -> Result<Vec<u8>> {
        Ok(self.data[block_at(&self.data, n)?].to_vec())
    }

    fn put(&mut self, n: u64, block: &[u8]) -> Result<()> {
        let at = block_at(&self.data, n)?;
        self.data[at].copy_from_slice(block);
        Ok(())
    }

    fn append(&mut self, total: u64) -> Result<()> {
        if total.checked_mul(QBLK as u64) != Some(self.data.len() as u64) {
            return Err(FsError::Corrupt("bad quota file".into()));
        }
        self.data.resize(self.data.len() + QBLK, 0);
        Ok(())
    }
}

/// Where block `n` lies in a file of `data`.
fn block_at(data: &[u8], n: u64) -> Result<std::ops::Range<usize>> {
    usize::try_from(n)
        .ok()
        .and_then(|n| n.checked_mul(QBLK))
        .filter(|&at| at.checked_add(QBLK).is_some_and(|end| end <= data.len()))
        .map(|at| at..at + QBLK)
        .ok_or_else(|| FsError::Corrupt("bad quota file".into()))
}

impl QFile {
    fn load(op: &mut Op<'_>, ino: u32) -> Result<QFile> {
        let inode = op.inode(ino)?;
        if inode.inline & (INLINE_DATA | INLINE_DENTRY) != 0 || inode.encrypted() {
            return Err(FsError::Corrupt("bad quota file".into()));
        }
        let bs = op.g().bs;
        // A quota file is a few blocks; a size from a damaged inode must not
        // become an allocation of that size.
        if inode.size > 64 << 20 {
            return Err(FsError::Corrupt("bad quota file".into()));
        }
        let pages = inode.size.div_ceil(bs as u64);
        let mut data = vec![0u8; pages as usize * bs];
        for idx in 0..pages {
            let (start, run) = op.v.addrs_run(&inode, idx)?;
            let a = run[(idx - start) as usize];
            if a != NULL_ADDR && a != NEW_ADDR {
                if !op.v.g.in_main(a) {
                    return Err(FsError::Corrupt("block address outside the main area".into()));
                }
                let b = op.v.read_block(a)?;
                data[idx as usize * bs..(idx as usize + 1) * bs].copy_from_slice(&b);
            }
        }
        data.truncate(inode.size as usize);
        if data.len() < 3 * QBLK {
            return Err(FsError::Corrupt("bad quota file".into()));
        }
        Ok(QFile {
            original: data.clone(),
            data,
        })
    }

    /// Stages the pages that changed (and the new size) in the operation.
    fn store(self, op: &mut Op<'_>, ino: u32) -> Result<()> {
        let bs = op.g().bs;
        let pages = self.data.len().div_ceil(bs);
        for p in 0..pages {
            let lo = p * bs;
            let mut page = vec![0u8; bs];
            let hi = (lo + bs).min(self.data.len());
            page[..hi - lo].copy_from_slice(&self.data[lo..hi]);
            let mut old = vec![0u8; bs];
            let ohi = (lo + bs).min(self.original.len());
            if lo < ohi {
                old[..ohi - lo].copy_from_slice(&self.original[lo..ohi]);
            }
            if page != old || lo >= self.original.len() {
                op.v.data_dirty.insert((ino, p as u64), page);
            }
        }
        if self.data.len() != self.original.len() {
            let n = self.data.len() as u64;
            put64(op.node_mut(ino)?, 16, n);
        }
        Ok(())
    }
}
