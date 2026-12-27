//! Attribute blocks and value inodes. Part of `fs_ext4_write`.

use super::*;

impl Ext4Fs {
    /// Drops one reference to the external attribute block of an inode that
    /// is going away; the block is freed with the last reference.
    pub(crate) fn release_attr_block(&mut self, ino: &Inode) -> Result<()> {
        if ino.file_acl == 0 {
            return Ok(());
        }
        let block = ino.file_acl;
        let mut data = self.xattr_block(block)?;
        let refs = util::le32(&data, 4);
        if refs <= 1 {
            // The values kept in inodes of their own lose this reference.
            for (_, inum, _) in crate::fs_ext4::meta::entry_refs(&data, 32, 0)? {
                self.ea_change_refs(inum, -1)?;
            }
            return self.commit_free(&single_blocks(&[block]));
        }
        util::put32(&mut data, 4, refs - 1);
        if self.meta_csum() {
            util::put32(&mut data, 0x10, 0);
            let c = util::crc32c_raw(
                util::crc32c_raw(self.checksum_seed(), &block.to_le_bytes()),
                &data,
            );
            util::put32(&mut data, 0x10, c);
        }
        self.write_phys(block, &data)
    }

    /// Drops the references of an inode that goes away to the values kept in
    /// inodes of their own (the ones in the inode itself; the block's are
    /// dropped by `release_attr_block`).
    pub(crate) fn release_body_refs(&mut self, ino: &Inode) -> Result<()> {
        for (_, inum, _) in self.body_refs(ino)? {
            self.ea_change_refs(inum, -1)?;
        }
        Ok(())
    }

    /// Adds `delta` to the reference count of an inode that holds an
    /// attribute value; with the last reference gone the inode is freed.
    pub(crate) fn ea_change_refs(&mut self, number: u32, delta: i64) -> Result<()> {
        let mut inode = self.read_inode(number)?;
        if inode.flags & FLAG_EA_INODE == 0 {
            return Err(FsError::Corrupt(
                "an attribute value points at an inode that is not one".into(),
            ));
        }
        // The count is split in two: the high half in the change time, the
        // low half in the version.
        let held = (u64::from(util::le32(&inode.raw, 0x0C)) << 32)
            | u64::from(util::le32(&inode.raw, 0x24));
        let now = i128::from(held) + i128::from(delta);
        if now <= 0 {
            let runs = self.blocks_to_free(&inode)?;
            if !runs.is_empty() {
                self.commit_free(&runs)?;
            }
            self.blank_inode(&mut inode)?;
            return self.commit_inode_free(number);
        }
        util::put32(&mut inode.raw, 0x0C, (now >> 32) as u32);
        util::put32(&mut inode.raw, 0x24, now as u32);
        self.write_inode_full(&mut inode)
    }

    /// Stores `value` in an inode of its own, with one reference. Returns the
    /// inode number and the hash of the value (what entries point at).
    pub(crate) fn make_value_inode(&mut self, near: u32, value: &[u8]) -> Result<(u32, u32)> {
        self.want_extents()?;
        let len = value.len() as u64;
        let need = len.div_ceil(self.block_size);
        let csum = self.meta_csum();
        // A volume without extents keeps the value in a block-mapped inode.
        let mapped = !self.has_extents;
        let tree = if mapped {
            blockmap::pointer_blocks(need, self.block_size)? as usize
        } else {
            0
        };
        let (plan, nodes, runs) = self.plan_with_tree(need, tree, near)?;
        let mut reader: &[u8] = value;
        self.write_data(&runs, len, &mut reader, None)?;
        let (group, bit, number) = self.plan_inode_alloc()?;
        self.commit_alloc(&plan)?;
        self.commit_inode_alloc(group, bit)?;
        let ctx = csum.then(|| (self.checksum_seed(), number, 0));
        let (iblock, blocks) = if mapped {
            blockmap::build(&blockmap::blocks_of(&runs), &nodes, self.block_size)?
        } else {
            extents::build(&runs, &nodes, self.block_size, ctx)?
        };
        for (at, content) in &blocks {
            self.write_phys(*at, content)?;
        }
        let spare = &nodes[blocks.len()..];
        self.return_unused(spare)?;
        self.src.flush().map_err(FsError::Io)?;
        let used = plan.total - spare.len() as u64 * self.ratio;
        let hash = util::crc32c_raw(self.checksum_seed(), value);
        let mut inode = self.new_inode(number);
        inode.patch_mode(0o100600);
        inode.patch_links(1);
        inode.patch_flags(if mapped { FLAG_EA_INODE } else { FLAG_EXTENTS | FLAG_EA_INODE });
        inode.patch_size(len);
        inode.patch_blocks_512(used * self.block_size / 512);
        inode.patch_iblock(&iblock);
        // The hash of the value rides in the access time, the reference
        // count (one) in the version.
        inode.patch_times(hash, now_secs(), 0);
        util::put32(&mut inode.raw, 0x24, 1);
        self.write_inode_full(&mut inode)?;
        Ok((number, hash))
    }
}
