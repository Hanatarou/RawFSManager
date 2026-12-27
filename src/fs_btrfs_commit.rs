//! The commit of a transaction. Part of `fs_btrfs_write`.

use super::*;

impl<'a> Txn<'a> {
    // ---- commit ---------------------------------------------------------------

    /// Phase 1 of a commit: the subvolume trees get their new paths, then
    /// the old ones are let go. Returns the subvolumes it handled.
    pub(super) fn commit_subvolumes(
        &mut self,
        plans: &mut std::collections::HashMap<u64, Vec<Vec<u8>>>,
        queue: &mut Vec<MetaNode>,
    ) -> Result<Vec<u64>> {
        let node_size = self.fs.node_size as usize;
        let mut subvolumes: Vec<u64> = self
            .changed
            .iter()
            .copied()
            .filter(|&t| t == FS_TREE || (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&t))
            .collect();
        subvolumes.sort_unstable();
        for &tree in &subvolumes {
            self.check_not_read_only(tree)?;
            self.tree = tree;
            let old = self.old.remove(&tree).unwrap_or_default();
            // A subvolume made in this transaction has no old root.
            let root = self.old_roots.get(&tree).copied();
            let items = self.sorted(tree);
            let shape = plan_tree(&items, &old, &|l| Some(l) != root, node_size)?;
            let kept = shape.kept();
            let allocs = self.queue_blocks(tree, &shape, queue)?;
            // What the new blocks point at gains a reference...
            for (level, slots) in shape.levels.iter().enumerate() {
                for slot in slots {
                    let cow::Slot::New { range, .. } = slot else {
                        continue;
                    };
                    if level == 0 {
                        for (extent, ino, offset) in Self::leaf_extents(&items[range.clone()]) {
                            let by = BackRef::Data {
                                root: tree,
                                ino,
                                offset,
                            };
                            self.pend(extent, by, 1);
                        }
                    } else {
                        for child in &shape.levels[level - 1][range.clone()] {
                            if let cow::Slot::Keep { logical, .. } = child {
                                self.pend(*logical, BackRef::Tree(tree), 1);
                            }
                        }
                    }
                }
            }
            // ...before the old tree loses its own.
            if let Some(root) = root {
                self.release(&old, &kept, root, BackRef::Tree(tree))?;
            }
            self.apply_refs()?;
            plans.insert(
                tree,
                emit(
                    &shape,
                    &items,
                    &allocs,
                    &self.stamp(tree),
                )?,
            );
        }

        self.sq_flush();
        Ok(subvolumes)
    }

    /// Phase 2 of a commit: the checksum, device, chunk, quota and UUID
    /// trees.
    pub(super) fn commit_other_trees(
        &mut self,
        plans: &mut std::collections::HashMap<u64, Vec<Vec<u8>>>,
        queue: &mut Vec<MetaNode>,
    ) -> Result<()> {
        let node_size = self.fs.node_size as usize;
        for tree in [CSUM_TREE, DEV_TREE, CHUNK_TREE, QUOTA_TREE, UUID_TREE] {
            if !self.changed.contains(&tree) {
                continue;
            }
            if tree == CSUM_TREE {
                self.load_last_csum_leaf()?;
            }
            let old = self.old.remove(&tree).unwrap_or_default();
            let root = self.old_roots.get(&tree).copied();
            let items = self.sorted(tree);
            let shape = plan_tree(&items, &old, &|l| Some(l) != root, node_size)?;
            let kept = shape.kept();
            for b in old.iter().filter(|b| !kept.contains(&b.logical)) {
                self.remove_meta_extent(b.logical, b.level)?;
            }
            // The chunk tree is found before it is known which tree is
            // which, so it is also described by the root block alone.
            let allocs = self.queue_blocks(tree, &shape, queue)?;
            plans.insert(
                tree,
                emit(
                    &shape,
                    &items,
                    &allocs,
                    &self.stamp(tree),
                )?,
            );
        }
        Ok(())
    }

    /// Phase 3 of a commit: the root tree and the block group tree are
    /// written whole. Their layout does not depend on values, so the blocks
    /// are taken now and filled once the values are known.
    pub(super) fn plan_whole_trees(
        &mut self,
        queue: &mut Vec<MetaNode>,
    ) -> Result<std::collections::HashMap<u64, (cow::Shape, Vec<u64>)>> {
        let node_size = self.fs.node_size as usize;
        let mut whole = vec![ROOT_TREE];
        if self.bg_tree != EXTENT_TREE {
            whole.push(self.bg_tree);
        }
        let mut whole_blocks = std::collections::HashMap::new();
        for &tree in &whole {
            for b in self.old.remove(&tree).unwrap_or_default() {
                self.remove_meta_extent(b.logical, b.level)?;
            }
            let items = self.sorted(tree);
            let shape = plan_tree(&items, &[], &|_| false, node_size)?;
            let allocs = self.queue_blocks(tree, &shape, queue)?;
            whole_blocks.insert(tree, (shape, allocs));
        }
        Ok(whole_blocks)
    }

    /// The blocks of one tree, built from its plan.
    pub(super) fn emit_tree(
        &self,
        shape: &cow::Shape,
        items: &Items,
        allocs: &[u64],
        tree: u64,
    ) -> Result<Vec<Vec<u8>>> {
        emit(
            shape,
            items,
            allocs,
            &self.stamp(tree),
        )
    }

    /// Serializes every changed tree and writes the new superblock.
    pub(in super::super::super) fn commit(&mut self) -> Result<()> {
        let mut plans: std::collections::HashMap<u64, Vec<Vec<u8>>> =
            std::collections::HashMap::new();
        let mut queue: Vec<MetaNode> = Vec::new();

        let subvolumes = self.commit_subvolumes(&mut plans, &mut queue)?;
        self.commit_other_trees(&mut plans, &mut queue)?;
        let whole_blocks = self.plan_whole_trees(&mut queue)?;

        // ---- 4. extent and free space trees --------------------------------
        // Both describe their own blocks: which old blocks can stay and how
        // many new ones are needed depend on each other. Try, look at the
        // result, and repeat until it agrees with what was assumed.
        let ExtentFstPlan {
            extent_items,
            extent_shape,
            extent_allocs,
            fst_items,
            fst_shape,
            fst_allocs,
        } = self.plan_extent_and_fst(&mut queue)?;
        plans.insert(
            FST_TREE,
            self.emit_tree(&fst_shape, &fst_items, &fst_allocs, FST_TREE)?,
        );
        plans.insert(
            EXTENT_TREE,
            self.emit_tree(&extent_shape, &extent_items, &extent_allocs, EXTENT_TREE)?,
        );
        if self.bg_tree != EXTENT_TREE {
            let used: Vec<(u64, u64, u64)> = self
                .bgs
                .iter()
                .map(|b| (b.start, b.len, b.len.saturating_sub(b.total_free())))
                .collect();
            let mut items = self.sorted(self.bg_tree);
            set_usage(&mut items, &used);
            let (shape, allocs) = &whole_blocks[&self.bg_tree];
            let bufs = self.emit_tree(shape, &items, allocs, self.bg_tree)?;
            plans.insert(self.bg_tree, bufs);
        }

        self.update_root_items(&plans, self.new_gen)?;
        {
            let items = self.sorted(ROOT_TREE);
            let (shape, allocs) = &whole_blocks[&ROOT_TREE];
            let bufs = self.emit_tree(shape, &items, allocs, ROOT_TREE)?;
            plans.insert(ROOT_TREE, bufs);
        }

        let (root_bytenr, root_level) = self.write_tree_blocks(&plans, &subvolumes)?;
        self.write_superblocks(&plans, root_bytenr, root_level)
    }

    /// Phase 5 of a commit: each written tree's root item gets the new root
    /// block, level and generation.
    pub(super) fn update_root_items(
        &mut self,
        plans: &std::collections::HashMap<u64, Vec<Vec<u8>>>,
        new_gen: u64,
    ) -> Result<()> {
        for (&tree, bufs) in plans {
            // the root block is always written, and comes last
            let Some(root) = bufs.last() else {
                continue;
            };
            let (bytenr, level) = (get64(root, H_BYTENR), root[H_LEVEL]);
            let items = self
                .trees
                .get_mut(&ROOT_TREE)
                .ok_or_else(|| FsError::Corrupt("btrfs: the root tree was not read".into()))?;
            // a snapshot's root item is keyed by its transaction
            let at = items.binary_search_by(|(kk, _)| kk.cmp(&k(tree, KEY_ROOT_ITEM, 0))).ok().or_else(|| {
                let subvolume = (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&tree);
                items.iter().position(|(kk, _)| subvolume && kk.0 == tree && kk.1 == KEY_ROOT_ITEM)
            });
            // the chunk and root trees have no root item
            let Some(d) = at.map(|i| &mut items[i].1) else {
                continue;
            };
            // one that cannot take the new root would leave the old tree in
            // use while its blocks are given to others
            if d.len() < at::GENERATION_V2 {
                return Err(FsError::Corrupt(format!("the root item of tree {tree} is cut short")));
            }
            d[at::GENERATION..at::GENERATION + 8].copy_from_slice(&new_gen.to_le_bytes());
            d[at::BYTENR..at::BYTENR + 8].copy_from_slice(&bytenr.to_le_bytes());
            d[at::LEVEL] = level;
            // items of old kernels end before these fields
            if d.len() >= at::UUID {
                d[at::GENERATION_V2..at::UUID].copy_from_slice(&new_gen.to_le_bytes());
            }
        }
        Ok(())
    }

    /// Phase 10 of a commit: the nodes of every tree, children before the
    /// root tree (the data is already written). Returns the new root tree's
    /// address and level.
    pub(super) fn write_tree_blocks(
        &mut self,
        plans: &std::collections::HashMap<u64, Vec<Vec<u8>>>,
        subvolumes: &[u64],
    ) -> Result<(u64, u8)> {
        let mut root_bytenr = 0u64;
        let mut root_level = 0u8;
        let mut order = subvolumes.to_vec();
        order.extend([CSUM_TREE, DEV_TREE, CHUNK_TREE, QUOTA_TREE, UUID_TREE]);
        if self.bg_tree != EXTENT_TREE {
            order.push(self.bg_tree);
        }
        order.extend([FST_TREE, EXTENT_TREE, ROOT_TREE]);
        for rid in order {
            if let Some(bufs) = plans.get(&rid) {
                for b in bufs {
                    let logical = get64(b, H_BYTENR);
                    // The trees are built with CRC32C; other volumes get
                    // their own checksum here.
                    if self.csum == Csum::Crc32c {
                        self.fs.write_logical(logical, b)?;
                    } else {
                        let mut block = b.clone();
                        let c = self.csum.of(&block[32..]);
                        block[..32].copy_from_slice(&c);
                        self.fs.write_logical(logical, &block)?;
                    }
                }
                if rid == ROOT_TREE && !bufs.is_empty() {
                    let last = &bufs[bufs.len() - 1];
                    root_bytenr = get64(last, H_BYTENR);
                    root_level = last[H_LEVEL];
                }
            }
        }

        // Everything above must be on the medium before the commit point.
        self.fs.flush()?;
        Ok((root_bytenr, root_level))
    }

    /// The superblocks (written last: the commit point), one per device and
    /// their copies, then the new state in memory.
    pub(super) fn write_superblocks(
        &mut self,
        plans: &std::collections::HashMap<u64, Vec<Vec<u8>>>,
        root_bytenr: u64,
        root_level: u8,
    ) -> Result<()> {
        let total_used: u64 = self
            .bgs
            .iter()
            .map(|b| b.len.saturating_sub(b.total_free()))
            .sum();
        // The chunk tree is found through the superblock itself.
        let chunk_root = plans
            .get(&CHUNK_TREE)
            .and_then(|bufs| bufs.last())
            .map(|b| (get64(b, H_BYTENR), b[H_LEVEL]));
        let mut supers = Vec::with_capacity(self.fs.devices.len());
        for device in &self.fs.devices {
            let mut sb = vec![0u8; 4096];
            let n = device
                .src
                .read_at(device.base.saturating_add(super::super::SUPER_OFFSET), &mut sb)
                .map_err(FsError::Io)?;
            if n < 4096 {
                return Err(FsError::Corrupt("short superblock read".into()));
            }
            // The UUID tree is changed with the volume: when it was in step
            // before this commit it still is.
            if get64(&sb, SB_UUID_TREE_GENERATION) == get64(&sb, SB_GENERATION) {
                sb[SB_UUID_TREE_GENERATION..SB_UUID_TREE_GENERATION + 8].copy_from_slice(&self.new_gen.to_le_bytes());
            }
            sb[SB_GENERATION..SB_GENERATION + 8].copy_from_slice(&self.new_gen.to_le_bytes());
            sb[SB_ROOT..SB_ROOT + 8].copy_from_slice(&root_bytenr.to_le_bytes());
            sb[SB_BYTES_USED..SB_BYTES_USED + 8].copy_from_slice(&total_used.to_le_bytes());
            sb[SB_ROOT_LEVEL] = root_level;
            // the log (if any) has been replayed into the trees above
            // log_root and log_root_transid
            sb[SB_LOG_ROOT..SB_LOG_ROOT + 16].fill(0);
            sb[SB_LOG_ROOT_LEVEL] = 0;
            if let Some((bytenr, level)) = chunk_root {
                sb[SB_CHUNK_ROOT..SB_CHUNK_ROOT + 8].copy_from_slice(&bytenr.to_le_bytes());
                sb[0xA4..0xAC].copy_from_slice(&self.new_gen.to_le_bytes());
                sb[SB_CHUNK_ROOT_LEVEL] = level;
                let taken = self.new_chunks.iter().try_fold(get64(&sb, SB_DEVICE_BYTES_USED), |used, chunk| {
                    let mine = chunk.stripes.iter().filter(|s| s.0 == device.id).count() as u64;
                    let per_stripe = chunk.len / chunk.data_stripes().max(1);
                    per_stripe.checked_mul(mine).and_then(|m| used.checked_add(m))
                });
                let taken = taken.ok_or_else(|| FsError::Corrupt("implausible device usage".into()))?;
                sb[SB_DEVICE_BYTES_USED..SB_DEVICE_BYTES_USED + 8].copy_from_slice(&taken.to_le_bytes());
            }
            supers.push(sb);
        }
        for (device, sb) in self.fs.devices.iter().zip(&mut supers) {
            let c = self.csum.of(&sb[32..]);
            sb[0..32].copy_from_slice(&c);
            crate::disk::write_all_at(&*device.src, device.base.saturating_add(super::super::SUPER_OFFSET), sb).map_err(FsError::Io)?;
        }
        self.fs.flush()?;
        // The primary superblocks are the commit point: from here on the new state is the volume's,
        // so a mirror that fails is reported after the state below is advanced, not before.
        let mut mirror_failed: Option<std::io::Error> = None;
        // the copies at 64 MiB and 256 GiB, each with its own address
        for (device, sb) in self.fs.devices.iter().zip(&mut supers) {
            for copy in SUPER_COPIES {
                if copy + 4096 > device.total {
                    continue;
                }
                sb[0x30..0x38].copy_from_slice(&copy.to_le_bytes());
                let c = self.csum.of(&sb[32..]);
                sb[0..32].copy_from_slice(&c);
                if let Err(e) = crate::disk::write_all_at(&*device.src, device.base.saturating_add(copy), sb) {
                    mirror_failed.get_or_insert(e);
                }
            }
        }
        let mirror_flush = self.fs.flush();

        self.fs.generation = self.new_gen;
        self.fs.root = root_bytenr;
        self.fs.root_level = root_level;
        self.fs.bytes_used = total_used;
        // on a zoned volume only the run at the end of a group can be written
        let zoned = self.zone_size.is_some();
        let left = |kind: u64| -> u64 {
            self.bgs
                .iter()
                .filter(|b| b.flags & kind != 0)
                .map(|b| if zoned { b.tail_free() } else { b.total_free() })
                .sum()
        };
        self.fs.room = Some((left(BG_DATA), left(BG_METADATA)));
        if let Some((bytenr, level)) = chunk_root {
            self.fs.chunk_root = bytenr;
            self.fs.chunk_root_level = level;
            self.fs.chunks.append(&mut self.new_chunks);
        }
        match mirror_failed {
            Some(e) => Err(FsError::Io(e)),
            None => mirror_flush,
        }
    }

    /// Allocates the new blocks of `shape` and queues their extent items.
    pub(super) fn queue_blocks(
        &mut self,
        owner: u64,
        shape: &cow::Shape,
        queue: &mut Vec<MetaNode>,
    ) -> Result<Vec<u64>> {
        let mut allocs = Vec::new();
        for (level, first) in shape.new_blocks() {
            let logical = if owner == CHUNK_TREE {
                self.alloc_system()?
            } else {
                self.alloc_meta()?
            };
            allocs.push(logical);
            let (born, nodesize) = (self.new_gen, self.fs.node_size as i64);
            self.sq_account(owner, born, nodesize);
            queue.push(MetaNode {
                logical,
                level,
                owner,
                first_key: disk_key(first),
            });
        }
        Ok(allocs)
    }

    pub(super) fn sorted(&self, root: u64) -> Items {
        let mut v = self.trees[&root].clone();
        v.sort_by_key(|a| a.0);
        v
    }
}
