//! Chunks and free space of a transaction: new chunks and the blocks and
//! extents taken from them. Part of `fs_btrfs_write`.

use super::*;

/// A chunk chosen but not yet written into the trees.
struct ChunkPlan {
    /// Bytes each stripe takes on its device.
    size: u64,
    /// Bytes of the address space the chunk covers.
    length: u64,
    /// Where it starts there.
    logical: u64,
    stripes: u64,
    sub_stripes: u16,
    /// (device, offset) of each stripe.
    places: Vec<(u64, u64)>,
    rooms: Vec<Room>,
}

impl Txn<'_> {
    // ---- chunks -------------------------------------------------------------

    /// Adds a block group of `kind` in unallocated device space, with the
    /// profile of the existing ones. Returns false when the device has no
    /// room for one.
    pub(super) fn add_chunk(&mut self, kind: u64) -> Result<bool> {
        let Some(profile) = self
            .bgs
            .iter()
            .rev()
            .find(|b| b.flags & kind != 0)
            .map(|b| b.flags)
        else {
            return Ok(false);
        };
        // Never mixed data and metadata groups.
        let profile = profile & (kind | BG_PROFILES);
        let layout = profile & BG_PROFILES;
        let Some((per_device, fewest, most_devices)) = layout_shape(layout) else {
            return Ok(false);
        };

        // Read once: a transaction may add several chunks, each seeing the
        // ones before it.
        let loaded = if self.trees.contains_key(&CHUNK_TREE) {
            None
        } else {
            let (root, level) = root_of(&self.trees[&ROOT_TREE], DEV_TREE)?;
            let dev = collect_tree(self.fs, root, level)?;
            let chunks = collect_tree(self.fs, self.fs.chunk_root, self.fs.chunk_root_level)?;
            Some((dev, chunks))
        };
        let (dev, chunks) = match &loaded {
            Some((dev, chunks)) => (&dev.0, &chunks.0),
            None => (&self.trees[&DEV_TREE], &self.trees[&CHUNK_TREE]),
        };
        let Some(plan) = self.plan_chunk(kind, layout, (per_device, fewest, most_devices), dev, chunks)? else {
            return Ok(false);
        };

        if let Some(((dev, dev_nodes), (chunks, chunk_nodes))) = loaded {
            self.trees.insert(DEV_TREE, dev);
            self.old.insert(DEV_TREE, dev_nodes);
            self.trees.insert(CHUNK_TREE, chunks);
            self.old.insert(CHUNK_TREE, chunk_nodes);
        }

        self.record_dev_extents(&plan);
        self.record_chunk_item(&plan, profile)?;
        self.charge_devices(&plan)?;
        self.add_block_group(plan, profile);
        Ok(true)
    }

    /// Chooses the size, the devices and the places of a new chunk of `kind`
    /// from the device and chunk trees; `None` when there is no room.
    fn plan_chunk(
        &self,
        kind: u64,
        layout: u64,
        shape: (u64, usize, usize),
        dev: &Items,
        chunks: &Items,
    ) -> Result<Option<ChunkPlan>> {
        let (per_device, fewest, most_devices) = shape;
        // The gaps between the device extents, past the first megabyte.
        const MIB: u64 = 1 << 20;
        // Zoned: every stripe is one whole zone, on a zone boundary, and the
        // first zone (superblock) is left alone.
        let zone = self.zone_size;
        let unit = zone.unwrap_or(MIB);
        let (mut rooms, total) = device_rooms(self.fs, chunks, dev, unit);
        // The emptiest devices first.
        rooms.sort_by_key(|r| (std::cmp::Reverse(r.free), r.id));

        let most = if kind == BG_DATA {
            1024 * MIB
        } else {
            256 * MIB
        };
        let tenth = (total / 10).max(32 * MIB);
        let mut size = most.min(tenth) / MIB * MIB;
        if let Some(z) = zone {
            size = z;
        }
        // Shrink until enough devices have room for their stripes.
        let enough =
            |size: u64| rooms.iter().filter(|r| fits(r, size, per_device)).count() >= fewest;
        while zone.is_none() && size >= 8 * MIB && !enough(size) {
            size -= MIB;
        }
        if zone.is_some() && !enough(size) {
            return Ok(None);
        }
        if size < 8 * MIB {
            return Ok(None);
        }
        let mut count = rooms
            .iter()
            .filter(|r| fits(r, size, per_device))
            .count()
            .min(most_devices);
        if layout == BG_RAID10 {
            count -= count % 2;
        }
        let places = stripe_places(&rooms, size, per_device, count);
        let stripes = places.len() as u64;
        let sub_stripes = if layout == BG_RAID10 { 2 } else { 1 };
        let data_stripes = match layout {
            BG_RAID0 => stripes,
            BG_RAID10 => stripes / 2,
            BG_RAID5 => stripes - 1,
            BG_RAID6 => stripes - 2,
            _ => 1,
        };
        let length = size
            .checked_mul(data_stripes)
            .ok_or_else(|| FsError::Corrupt("a new chunk does not fit the address space".into()))?;
        let logical = self
            .fs
            .chunks
            .iter()
            .chain(&self.new_chunks)
            .map(|c| c.logical.saturating_add(c.len))
            .max()
            .ok_or_else(|| FsError::Corrupt("no chunks".into()))?;
        if logical.checked_add(length).is_none() {
            return Err(FsError::Corrupt("a new chunk does not fit the address space".into()));
        }

        Ok(Some(ChunkPlan { size, length, logical, stripes, sub_stripes, places, rooms }))
    }

    /// One device extent for each stripe.
    fn record_dev_extents(&mut self, plan: &ChunkPlan) {
        let &ChunkPlan { size, logical, ref places, .. } = plan;
        for &(devid, phys) in places {
            let mut d = Vec::with_capacity(48);
            put64(&mut d, CHUNK_TREE);
            put64(&mut d, FIRST_CHUNK_OBJECTID);
            put64(&mut d, logical);
            put64(&mut d, size);
            d.extend_from_slice(&self.chunk_tree_uuid);
            self.tree_insert(DEV_TREE, k(devid, T_DEV_EXTENT, phys), d);
        }
    }

    /// The chunk item: the map from addresses to the stripes.
    fn record_chunk_item(&mut self, plan: &ChunkPlan, profile: u64) -> Result<()> {
        let &ChunkPlan { length, logical, stripes, sub_stripes, ref places, ref rooms, .. } = plan;
        let mut item = Vec::new();
        put64(&mut item, length);
        put64(&mut item, EXTENT_TREE);
        put64(&mut item, STRIPE_LEN);
        put64(&mut item, profile);
        put32(&mut item, STRIPE_LEN as u32);
        put32(&mut item, STRIPE_LEN as u32);
        put32(&mut item, self.fs.sector_size);
        put16(&mut item, stripes as u16);
        put16(&mut item, sub_stripes);
        for &(devid, phys) in places {
            let room = rooms
                .iter()
                .find(|r| r.id == devid)
                .ok_or_else(|| FsError::Corrupt("btrfs: a device was lost while adding a chunk".into()))?;
            put64(&mut item, devid);
            put64(&mut item, phys);
            item.extend_from_slice(&room.item[66..82]);
        }
        self.tree_insert(
            CHUNK_TREE,
            k(FIRST_CHUNK_OBJECTID, T_CHUNK_ITEM, logical),
            item,
        );
        Ok(())
    }

    /// Adds the new stripes to the bytes each device has in use.
    fn charge_devices(&mut self, plan: &ChunkPlan) -> Result<()> {
        let &ChunkPlan { size, ref places, ref rooms, .. } = plan;
        for room in rooms {
            let mine = places.iter().filter(|p| p.0 == room.id).count() as u64;
            if mine == 0 {
                continue;
            }
            let mut grown = room.item.clone();
            let taken = size
                .checked_mul(mine)
                .and_then(|m| get64(&grown, 16).checked_add(m))
                .ok_or_else(|| FsError::Corrupt("implausible device usage".into()))?;
            grown[16..24].copy_from_slice(&taken.to_le_bytes());
            self.tree_insert(CHUNK_TREE, k(1, T_DEV_ITEM, room.id), grown);
        }
        Ok(())
    }

    /// The block group of the new chunk, and the chunk for later allocations.
    fn add_block_group(&mut self, plan: ChunkPlan, profile: u64) {
        let ChunkPlan { length, logical, sub_stripes, places, .. } = plan;
        let mut group = Vec::with_capacity(24);
        put64(&mut group, 0);
        put64(&mut group, FIRST_CHUNK_OBJECTID);
        put64(&mut group, profile);
        self.tree_insert(self.bg_tree, k(logical, T_BLOCK_GROUP_ITEM, length), group);
        self.mark(self.bg_tree);
        self.bgs.push(BlockGroup {
            start: logical,
            len: length,
            used: 0,
            flags: profile,
            fst_flags: 0,
            using_bitmaps: false,
            free: Vec::new(),
            pinned: vec![(logical, length)],
        });
        self.new_chunks.push(super::super::Chunk {
            logical,
            len: length,
            stripe_len: STRIPE_LEN,
            sub_stripes: u64::from(sub_stripes),
            type_bits: profile,
            stripes: places,
        });
        self.mark(DEV_TREE);
        self.mark(CHUNK_TREE);
        self.mark(FST_TREE);
    }

    // ---- free model / allocation ------------------------------------------

    /// A block for the chunk tree, which lives in the system block groups.
    pub(super) fn alloc_system(&mut self) -> Result<u64> {
        let node_size = u64::from(self.fs.node_size);
        self.bgs
            .iter_mut()
            .filter(|b| b.flags & BG_SYSTEM != 0)
            .find_map(|b| b.alloc(node_size, node_size))
            .ok_or_else(|| {
                FsError::WriteRefused("insufficient free system space for the chunk tree".into())
            })
    }

    pub(super) fn alloc_meta(&mut self) -> Result<u64> {
        let node_size = self.fs.node_size as u64;
        for b in &mut self.bgs {
            if b.flags & BG_METADATA == 0 {
                continue;
            }
            if let Some(l) = b.alloc(node_size, node_size) {
                return Ok(l);
            }
        }
        Err(FsError::WriteRefused(
            "insufficient free metadata space for a new tree block".into(),
        ))
    }

    pub(super) fn alloc_data(&mut self, size: u64) -> Result<u64> {
        let sector = self.fs.sector_size as u64;
        for b in &mut self.bgs {
            if b.flags & BG_DATA == 0 {
                continue;
            }
            if let Some(l) = b.alloc(size, sector) {
                return Ok(l);
            }
        }
        Err(FsError::WriteRefused(
            "insufficient free data space for the file contents".into(),
        ))
    }

    pub(super) fn free_range(&mut self, logical: u64, len: u64) {
        if let Some(b) = self
            .bgs
            .iter_mut()
            .find(|b| logical >= b.start && logical < b.start + b.len)
        {
            let len = len.min(b.start.saturating_add(b.len) - logical);
            b.pinned.push((logical, len));
        }
    }
}
