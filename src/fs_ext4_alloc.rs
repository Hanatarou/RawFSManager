//! The allocator: plans and their commits. Part of `fs_ext4_write`.

use super::*;

impl Ext4Fs {
    // ================= plans (pure) =================

    /// The block bitmap of a group. One that mkfs never wrote is worked out:
    /// superblock copies, every bitmap and inode table that lies in the group
    /// and the bits past its end are taken.
    pub(crate) fn block_bitmap_of(&self, g: u32) -> Result<Vec<u8>> {
        if self.groups[g as usize].flags() & BG_BLOCK_UNINIT == 0 {
            return self.read_group_block_bitmap(g);
        }
        let bpg = self.sb.blocks_per_group;
        let ratio = self.ratio;
        let start = u64::from(self.sb.first_data_block) + u64::from(g) * bpg;
        let end = (start + bpg).min(self.sb.blocks_count);
        let mut bmp = vec![0u8; self.block_size as usize];
        // One bit per cluster: a cluster is taken when any block of it is.
        let mut take = |from: u64, count: u64| {
            for b in from.max(start)..(from + count).min(end) {
                let bit = ((b - start) / ratio) as usize;
                bmp[bit / 8] |= 1 << (bit % 8);
            }
        };
        let per_block = self.block_size / self.groups[0].raw.len() as u64;
        let super_here = has_super_copy(&self.sb, u64::from(g));
        if crate::fs_ext4::super_::in_meta_bg(&self.sb, u64::from(g) / per_block) {
            if super_here {
                take(start, 1);
            }
            // the first, second and last group of each set keep the block
            let place = u64::from(g) % per_block;
            if place == 0 || place == 1 || place == per_block - 1 {
                take(start + u64::from(super_here), 1);
            }
        } else if super_here {
            let mut descriptors = (self.groups.len() as u64).div_ceil(per_block);
            if self.sb.features.incompat & INCOMPAT_META_BG != 0 {
                descriptors = descriptors.min(self.sb.first_meta_bg());
            }
            let reserved = self.sb.reserved_gdt_blocks();
            take(start, 1 + descriptors + reserved);
        }
        let table =
            (self.sb.inodes_per_group * u64::from(self.sb.inode_size)).div_ceil(self.block_size);
        for gd in &self.groups {
            take(gd.block_bitmap, 1);
            take(gd.inode_bitmap, 1);
            take(gd.inode_table, table);
        }
        for bit in (end - start).div_ceil(ratio)..(self.block_size * 8) {
            bmp[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        Ok(bmp)
    }

    /// Sectors a unit of allocation takes in an inode's count: a block, or a
    /// whole cluster on a volume with `bigalloc`.
    pub(crate) fn unit_sectors(&self) -> u64 {
        self.ratio * self.block_size / 512
    }

    /// Allocation plan for `n` units (blocks; clusters on a volume with
    /// `bigalloc`): the free runs of the groups in order, starting from the
    /// preferred one. Writes nothing. The runs count blocks.
    pub(crate) fn plan_alloc(&self, n: u64, prefer_group: u32) -> Result<BlockAlloc> {
        let ratio = self.ratio;
        let mut plan = BlockAlloc {
            runs: Vec::new(),
            bits: BTreeMap::new(),
            total: n
                .checked_mul(ratio)
                .ok_or_else(|| FsError::WriteRefused("insufficient space".into()))?,
        };
        let fdb = u64::from(self.sb.first_data_block);
        let bpg = self.sb.blocks_per_group;
        let ngroups = self.groups.len() as u32;
        let mut remaining = n;
        let mut logical = 0u64;
        for step in 0..ngroups {
            if remaining == 0 {
                break;
            }
            let g = (prefer_group % ngroups + step) % ngroups;
            if self.groups[g as usize].free_blocks == 0 {
                continue;
            }
            let bmp = self.block_bitmap_of(g)?;
            // a cluster that runs past the end of the volume is not used
            let inside = bpg.min(self.sb.blocks_count - fdb - u64::from(g) * bpg) / ratio;
            let free = |bit: u64| bmp[(bit / 8) as usize] & (1 << (bit % 8)) == 0;
            let longest = (u64::from(extents::MAX_LEN) / ratio).max(1);
            let mut bit = 0u64;
            while bit < inside && remaining > 0 {
                if !free(bit) {
                    bit += 1;
                    continue;
                }
                let from = bit;
                while bit < inside && free(bit) && bit - from < remaining.min(longest) {
                    bit += 1;
                }
                let len = (bit - from) * ratio;
                plan.runs.push(ExtentRun {
                    eb: logical,
                    phys: fdb + u64::from(g) * bpg + from * ratio,
                    len: len as u32,
                    uninit: false,
                });
                plan.bits.entry(g).or_default().extend(from..bit);
                logical += len;
                remaining -= bit - from;
            }
        }
        if remaining > 0 {
            return Err(FsError::WriteRefused(format!(
                "insufficient space in the filesystem: {} blocks missing",
                remaining * ratio
            )));
        }
        plan.runs = extents::merge(&plan.runs);
        Ok(plan)
    }

    /// The blocks of `need` of data and of the tree over them. `tree` is the
    /// count of pointer blocks of a block map; an extent tree starts at 0 and
    /// grows until the runs the plan came out with fit in it.
    pub(crate) fn plan_with_tree(&mut self, need: u64, mut tree: usize, near: u32) -> Result<(BlockAlloc, Vec<u64>, Vec<ExtentRun>)> {
        // Each round the tree only grows, so two or three settle it; the
        // limit is for what cannot happen.
        for _ in 0..200 {
            let (plan, nodes, runs) = self.plan_content(need, tree, near)?;
            if !self.has_extents {
                return Ok((plan, nodes, runs));
            }
            let needed = extents::nodes_needed(runs.len(), self.block_size, self.meta_csum());
            if needed <= tree {
                return Ok((plan, nodes, runs));
            }
            tree = needed;
        }
        Err(FsError::WriteRefused("the extent tree of the file did not settle".into()))
    }

    /// Room for a file's content (`data` blocks) and `tree` nodes of its
    /// extent tree: the plan, the blocks of the nodes and the runs of the
    /// content (numbered from logical block 0). On a volume with `bigalloc`
    /// every node takes a whole cluster of its own and the content takes
    /// whole clusters, the last one partly.
    pub(crate) fn plan_content(
        &self,
        data: u64,
        tree: usize,
        prefer: u32,
    ) -> Result<(BlockAlloc, Vec<u64>, Vec<ExtentRun>)> {
        let ratio = self.ratio;
        if ratio == 1 {
            let plan = self.plan_alloc(data + tree as u64, prefer)?;
            let (nodes, runs) = take_nodes(&plan.runs, tree);
            return Ok((plan, nodes, runs));
        }
        let plan = self.plan_alloc(data.div_ceil(ratio) + tree as u64, prefer)?;
        let mut units = Vec::new();
        for r in &plan.runs {
            let mut at = r.phys;
            while at < r.phys + u64::from(r.len) {
                units.push(at);
                at += ratio;
            }
        }
        let (nodes, rest) = units.split_at(tree.min(units.len()));
        let mut runs: Vec<ExtentRun> = Vec::new();
        let mut left = data;
        let mut eb = 0u64;
        for &phys in rest {
            let take = left.min(ratio);
            if take == 0 {
                break;
            }
            match runs.last_mut() {
                Some(last)
                    if last.phys + u64::from(last.len) == phys
                        && u64::from(last.len) + take <= u64::from(extents::MAX_LEN)
                        && u64::from(last.len) % ratio == 0 =>
                {
                    last.len += take as u32;
                }
                _ => runs.push(ExtentRun {
                    eb,
                    phys,
                    len: take as u32,
                    uninit: false,
                }),
            }
            eb += take;
            left -= take;
        }
        Ok((plan, nodes.to_vec(), runs))
    }

    /// The inode bitmap of a group; one never used is empty but for the bits
    /// past the last inode.
    pub(crate) fn inode_bitmap_of(&self, g: u32) -> Result<Vec<u8>> {
        if self.groups[g as usize].flags() & BG_INODE_UNINIT == 0 {
            return self.read_group_inode_bitmap(g);
        }
        let mut bmp = vec![0u8; self.block_size as usize];
        for bit in self.sb.inodes_per_group..self.block_size * 8 {
            bmp[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        Ok(bmp)
    }

    /// Inode allocation plan: the first free bit (>= s_first_ino).
    pub(crate) fn plan_inode_alloc(&self) -> Result<(u32, u64, u32)> {
        let ipg = self.sb.inodes_per_group;
        let first_ino = self.sb.first_ino.max(11) as u64;
        for g in 0..self.groups.len() as u32 {
            if self.groups[g as usize].free_inodes == 0 {
                continue;
            }
            let bmp = self.inode_bitmap_of(g)?;
            for bit in 0..ipg {
                let ino = g as u64 * ipg + bit + 1;
                if ino < first_ino || ino > self.sb.inodes_count {
                    continue;
                }
                let used = (bmp[(bit / 8) as usize] >> (bit % 8)) & 1;
                if used == 0 {
                    return Ok((g, bit, ino as u32));
                }
            }
        }
        Err(FsError::WriteRefused(
            "no free inodes in the filesystem".into(),
        ))
    }

    // ================= commits =================

    pub(crate) fn commit_alloc(&mut self, plan: &BlockAlloc) -> Result<()> {
        let groups_bits: Vec<(u32, Vec<u64>)> =
            plan.bits.iter().map(|(k, v)| (*k, v.clone())).collect();
        for (g, bits) in groups_bits {
            let mut bmp = self.block_bitmap_of(g)?;
            for &bit in &bits {
                bmp[(bit / 8) as usize] |= 1 << (bit % 8);
            }
            let gd = &mut self.groups[g as usize];
            gd.set_flags(gd.flags() & !BG_BLOCK_UNINIT);
            gd.set_free_blocks(gd.free_blocks.saturating_sub(bits.len() as u32));
            self.store_bitmap(g, &bmp, Bitmap::Block)?;
        }
        self.d_alloc_blocks += plan.total as i64;
        Ok(())
    }

    /// Gives back the planned blocks a change ended up not using.
    pub(crate) fn return_unused(&mut self, spare: &[u64]) -> Result<()> {
        if spare.is_empty() {
            return Ok(());
        }
        self.commit_free(&single_blocks(spare))
    }

    pub(crate) fn commit_free(&mut self, runs: &[ExtentRun]) -> Result<()> {
        let ratio = self.ratio;
        let fdb = self.sb.first_data_block as u64;
        let bpg = self.sb.blocks_per_group;
        // Blocks of one cluster free it once.
        let mut bits: BTreeMap<u32, std::collections::BTreeSet<u64>> = BTreeMap::new();
        for r in runs {
            // blocks come from extent trees on the disk
            if r.phys < fdb || r.phys.checked_add(r.len as u64).is_none_or(|e| e > self.sb.blocks_count) {
                return Err(FsError::Corrupt(format!("block {} to free is outside the volume", r.phys)));
            }
            for b in 0..r.len as u64 {
                let phys = r.phys + b;
                let g = self.group_of_block(phys)?;
                bits.entry(g)
                    .or_default()
                    .insert((phys - fdb - g as u64 * bpg) / ratio);
            }
        }
        let total: u64 = bits.values().map(|s| s.len() as u64 * ratio).sum();
        let groups_bits: Vec<(u32, Vec<u64>)> = bits
            .into_iter()
            .map(|(g, set)| (g, set.into_iter().collect()))
            .collect();
        for (g, gbits) in groups_bits {
            // a group never written has its bitmap worked out, not read
            let mut bmp = self.block_bitmap_of(g)?;
            for &bit in &gbits {
                bmp[(bit / 8) as usize] &= !(1 << (bit % 8));
            }
            let gd = &mut self.groups[g as usize];
            gd.set_flags(gd.flags() & !BG_BLOCK_UNINIT);
            gd.set_free_blocks(gd.free_blocks.saturating_add(gbits.len() as u32));
            self.store_bitmap(g, &bmp, Bitmap::Block)?;
        }
        self.d_free_blocks += total as i64;
        Ok(())
    }

    pub(crate) fn commit_inode_alloc(&mut self, g: u32, bit: u64) -> Result<()> {
        let mut bmp = self.inode_bitmap_of(g)?;
        bmp[(bit / 8) as usize] |= 1 << (bit % 8);
        let ipg = self.sb.inodes_per_group;
        let gd = &mut self.groups[g as usize];
        let fresh = gd.flags() & BG_INODE_UNINIT != 0;
        gd.set_flags(gd.flags() & !BG_INODE_UNINIT);
        if fresh {
            gd.set_itable_unused(ipg as u32);
        }
        gd.set_free_inodes(gd.free_inodes.saturating_sub(1));
        // the unused-inodes watermark at the end of the table can only decrease
        gd.set_itable_unused(gd.itable_unused.min((ipg - bit - 1) as u32));
        self.store_bitmap(g, &bmp, Bitmap::Inode)?;
        self.d_alloc_inodes += 1;
        Ok(())
    }

    pub(crate) fn commit_inode_free(&mut self, ino: u32) -> Result<()> {
        let g = self.group_of_ino(ino)?;
        let bit = (ino as u64 - 1) % self.sb.inodes_per_group;
        let mut bmp = self.inode_bitmap_of(g)?;
        bmp[(bit / 8) as usize] &= !(1 << (bit % 8));
        let gd = &mut self.groups[g as usize];
        gd.set_flags(gd.flags() & !BG_INODE_UNINIT);
        gd.set_free_inodes(gd.free_inodes.saturating_add(1));
        self.store_bitmap(g, &bmp, Bitmap::Inode)?;
        self.d_free_inodes += 1;
        Ok(())
    }

    /// Writes a changed bitmap of group `g`, then its descriptor with the
    /// new checksum.
    pub(crate) fn store_bitmap(&mut self, g: u32, bmp: &[u8], kind: Bitmap) -> Result<()> {
        let size = match kind {
            Bitmap::Block => self.sb.blocks_per_group / self.ratio / 8,
            Bitmap::Inode => self.sb.inodes_per_group / 8,
        } as usize;
        let checksum = self
            .meta_csum()
            .then(|| util::crc32c_raw(self.checksum_seed(), &bmp[..size]));
        let gd = &mut self.groups[g as usize];
        if let Some(c) = checksum {
            match kind {
                Bitmap::Block => gd.set_block_bitmap_csum(c),
                Bitmap::Inode => gd.set_inode_bitmap_csum(c),
            }
        }
        let at = match kind {
            Bitmap::Block => gd.block_bitmap,
            Bitmap::Inode => gd.inode_bitmap,
        };
        self.write_phys(at, bmp)?;
        self.write_gd(g)
    }
}
