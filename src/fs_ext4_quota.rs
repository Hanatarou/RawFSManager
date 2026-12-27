//! The hidden quota files: the usage of each user, group and project follows
//! what an operation changes. Limits are not touched.

use crate::sync_util::unpoisoned;
use std::collections::BTreeMap;

use crate::fs_core::{FsError, Result};
use crate::fs_ext4::Ext4Fs;
use crate::fs_ext4::extents::Hit;
use crate::fs_ext4::inode::{Inode, ROOT_INO};
use crate::fs_ext4::super_::{RO_PROJECT, RO_QUOTA};
use crate::fs_ext4::util::le32;
use crate::quota_vfsv1;

/// Where the superblock names the user, group and project quota files.
const INODE_AT: [usize; 3] = [0x240, 0x244, 0x26C];
const BLOCK: u64 = quota_vfsv1::QBLK as u64;

/// (kind, id) -> change in (bytes, inodes).
pub(crate) type Usage = BTreeMap<(usize, u32), (i64, i64)>;

/// Whether an inode without links counts.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Unlinked {
    Skip,
    Count,
}

impl Ext4Fs {
    pub(crate) fn has_quota(&self) -> bool {
        self.sb.features.ro_compat & RO_QUOTA != 0
    }

    /// What an inode counts for, per kind of quota.
    fn charges(&self, inode: &Inode) -> Option<([Option<u32>; 3], i64)> {
        self.charges_of(inode, Unlinked::Skip)
    }

    /// What an inode counts for; `Unlinked::Count` lets an unlinked inode that is
    /// still on the orphan list count (it is released only when it is
    /// finally deleted).
    pub(crate) fn charges_of(
        &self,
        inode: &Inode,
        unlinked: Unlinked,
    ) -> Option<([Option<u32>; 3], i64)> {
        let counted = inode.number == ROOT_INO || inode.number >= self.sb.first_ino.max(11);
        // an inode that holds an attribute value is never counted itself: its
        // owner is charged through the inode that points at it
        if !counted || inode.flags & crate::fs_ext4::inode::FLAG_EA_INODE != 0 || inode.mode == 0 || (inode.links == 0 && unlinked == Unlinked::Skip) {
            return None;
        }
        let uid = inode.uid();
        let gid = inode.gid();
        let project = (self.sb.features.ro_compat & RO_PROJECT != 0 && inode.raw.len() >= 0xA0)
            .then(|| le32(&inode.raw, 0x9C));
        Some((
            [Some(uid), Some(gid), project],
            i64::try_from(inode.blocks_512).unwrap_or(i64::MAX).saturating_mul(512),
        ))
    }

    /// How many attribute values of `inode` are kept in inodes of their own
    /// (in the inode itself and in its attribute block).
    pub(crate) fn value_ref_total(&self, inode: &Inode) -> Result<usize> {
        let mut n = self.body_refs(inode)?.len();
        if inode.file_acl != 0 {
            let data = self.xattr_block(inode.file_acl)?;
            n += crate::fs_ext4::meta::entry_refs(&data, 32, 0)?.len();
        }
        Ok(n)
    }

    /// Each such value counts one inode for the owner of the inode that holds
    /// it (its blocks already count in that inode's block total).
    pub(crate) fn charge_value_refs(&self, inode: &Inode, delta: i64) {
        if delta == 0 || !self.has_quota() {
            return;
        }
        let Some((ids, _)) = self.charges_of(inode, Unlinked::Count) else {
            return;
        };
        let mut usage = unpoisoned(&self.usage);
        for (kind, id) in ids.iter().enumerate() {
            if let Some(id) = id {
                usage.entry((kind, *id)).or_default().1 += delta;
            }
        }
    }

    /// The values of an inode that goes away stop counting.
    pub(crate) fn uncharge_value_refs(&self, inode: &Inode) -> Result<()> {
        if self.has_quota() {
            let n = self.value_ref_total(inode)?;
            self.charge_value_refs(inode, -(n as i64));
        }
        Ok(())
    }

    /// Adds to `usage` what writing `inode` over the stored one changes.
    pub(crate) fn account(&self, inode: &Inode, usage: &mut Usage) -> Result<()> {
        let before = self.read_inode(inode.number)?;
        for (side, sign) in [(&before, -1i64), (inode, 1)] {
            if let Some((ids, bytes)) = self.charges(side) {
                for (kind, id) in ids.iter().enumerate() {
                    if let Some(id) = id {
                        let change = usage.entry((kind, *id)).or_default();
                        change.0 += sign * bytes;
                        change.1 += sign;
                    }
                }
            }
        }
        Ok(())
    }

    /// Writes the accumulated changes into the quota files.
    pub(crate) fn apply_usage(&mut self, usage: &Usage) -> Result<()> {
        for (&(kind, id), &(bytes, inodes)) in usage {
            if bytes == 0 && inodes == 0 {
                continue;
            }
            let number = le32(&self.sb.raw, INODE_AT[kind]);
            if number == 0 {
                continue;
            }
            self.update_record(number, id, bytes, inodes)?;
        }
        Ok(())
    }

    fn quota_block(&self, file: &Inode, n: u64) -> Result<(u64, Vec<u8>)> {
        // Quota blocks are 1 KiB; a filesystem block holds one or more.
        let per = self.block_size / BLOCK;
        let Hit::Data(phys) = self.resolve_logical(file, n / per)? else {
            return Err(FsError::Corrupt("bad quota file".into()));
        };
        let mut whole = vec![0u8; self.block_size as usize];
        self.read_phys_block(phys, &mut whole)?;
        let at = phys * self.block_size + (n % per) * BLOCK;
        let from = ((n % per) * BLOCK) as usize;
        Ok((at, whole[from..from + BLOCK as usize].to_vec()))
    }

    /// Writes one 1 KiB block of a quota file.
    fn put_quota_block(&mut self, at: u64, block: &[u8]) -> Result<()> {
        crate::disk::write_all_at(&self.src, self.base + at, block).map_err(FsError::Io)
    }

    fn update_record(&mut self, number: u32, id: u32, bytes: i64, inodes: i64) -> Result<()> {
        let now = u64::from(crate::fs_ext4::write::now_secs());
        quota_vfsv1::update(&mut QuotaFile { fs: self, number }, id, bytes, inodes, now)
    }
}

/// One quota file of the volume, block by block.
struct QuotaFile<'a> {
    fs: &'a mut Ext4Fs,
    number: u32,
}

impl quota_vfsv1::Blocks for QuotaFile<'_> {
    fn get(&mut self, n: u64) -> Result<Vec<u8>> {
        let file = self.fs.read_inode(self.number)?;
        Ok(self.fs.quota_block(&file, n)?.1)
    }

    fn put(&mut self, n: u64, block: &[u8]) -> Result<()> {
        let file = self.fs.read_inode(self.number)?;
        let at = self.fs.quota_block(&file, n)?.0;
        self.fs.put_quota_block(at, block)
    }

    fn append(&mut self, total: u64) -> Result<()> {
        let fs = &mut *self.fs;
        let mut file = fs.read_inode(self.number)?;
        let per = fs.block_size / BLOCK;
        // appending works on whole filesystem blocks
        let blocks = file.size.div_ceil(fs.block_size);
        // the file and its header must agree
        if total / per > blocks || blocks > total.div_ceil(per) {
            return Err(FsError::Corrupt("bad quota file".into()));
        }
        if total / per == blocks {
            file.patch_size(blocks * fs.block_size);
            let (_, phys) = fs.append_dir_block(&mut file)?;
            let zeros = vec![0u8; fs.block_size as usize];
            fs.put_quota_block(phys * fs.block_size, &zeros)?;
            file = fs.read_inode(self.number)?;
        }
        // the size covers exactly the blocks in use
        file.patch_size((total + 1) * BLOCK);
        fs.write_inode_full(&mut file)
    }
}
