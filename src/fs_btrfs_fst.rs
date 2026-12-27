//! The free space tree of a transaction, planned together with the extent
//! tree: each holds the blocks of the other.

use super::*;

impl Txn<'_> {
    /// Builds the FST items for the given block group state (pure function).
    pub(super) fn fst_items(&self, bgs: &[BlockGroup]) -> Items {
        let sector = self.fs.sector_size as u64;
        let bitmap_range = sector * 1024 * 8; // 1024-byte bitmap bodies
        let mut out: Items = Vec::new();
        for b in bgs {
            let mut has_bitmap = b.using_bitmaps;
            if !has_bitmap {
                has_bitmap =
                    self.trees
                        .get(&FST_TREE)
                        .expect("fst loaded")
                        .iter()
                        .any(|(kk, _)| {
                            kk.1 == T_FREE_SPACE_BITMAP && kk.0 >= b.start && kk.0 < b.start + b.len
                        });
            }
            let runs = count_runs(b.free_after_commit());
            let flags = if has_bitmap {
                b.fst_flags | FST_USING_BITMAPS
            } else {
                b.fst_flags & !FST_USING_BITMAPS
            };
            let mut info = Vec::with_capacity(8);
            put32(&mut info, runs as u32);
            put32(&mut info, flags);
            out.push((k(b.start, T_FREE_SPACE_INFO, b.len), info));
            let free = b.free_after_commit();
            if has_bitmap {
                let mut t = b.start;
                let end = b.start + b.len;
                while t < end {
                    let tlen = (end - t).min(bitmap_range);
                    let bits = tlen.div_ceil(sector) as usize;
                    let mut body = vec![0u8; bits.div_ceil(8)];
                    for &(s, l) in &free {
                        if s + l <= t || s >= t + tlen {
                            continue;
                        }
                        let b0 = ((s.max(t) - t) / sector) as usize;
                        // the end of the window is clamped by `min(bits)` below
                        let b1 = ((s + l - t) / sector) as usize;
                        for bit in b0..b1.min(bits) {
                            body[bit / 8] |= 1 << (bit % 8);
                        }
                    }
                    out.push((k(t, T_FREE_SPACE_BITMAP, tlen), body));
                    t += tlen;
                }
            } else {
                for (s, l) in free {
                    out.push((k(s, T_FREE_SPACE_EXTENT, l), Vec::new()));
                }
            }
        }
        out.sort_by_key(|a| a.0);
        out
    }

    /// Phase 4 of a commit: plans the extent and free space trees.
    pub(super) fn plan_extent_and_fst(&mut self, queue: &mut Vec<MetaNode>) -> Result<ExtentFstPlan> {
        let node_size = self.fs.node_size as usize;
        let node_size_u = self.fs.node_size as u64;
        let skinny = self.fs.incompat & INCOMPAT_SKINNY_METADATA != 0;
        let base = self.sorted(EXTENT_TREE);
        let new_gen = self.new_gen;
        let extent_old = self.old.remove(&EXTENT_TREE).unwrap_or_default();
        let fst_old = self.old.remove(&FST_TREE).unwrap_or_default();
        let mut released: std::collections::HashSet<u64> =
            [self.old_roots[&EXTENT_TREE], self.old_roots[&FST_TREE]]
                .into_iter()
                .collect();
        let before_bgs = self.bgs.clone();
        let before_queue = queue.len();
        let (mut n_extent, mut n_fst) = (1usize, 1usize);
        // Level and first key of each new extent-tree block, from the last
        // plan: they go into the items the plan is made from, so the plan
        // and what is written agree (a level is part of a skinny key).
        let mut guess: Vec<(u8, Key)> = Vec::new();
        let mut tries = 0;
        // the trial copy of the items, its memory reused between tries
        let mut items = Items::new();
        let plan = loop {
            tries += 1;
            if tries > 200 {
                return Err(FsError::WriteRefused(
                    "internal: free space tree node count did not converge".into(),
                ));
            }
            // A tree that sits exactly at the limit of a block can flip for
            // ever: the blocks allocated for it change the free space, which
            // changes how many blocks it needs. Filling the blocks a little
            // less each time it does not settle moves it away from the limit.
            let fill = node_size - (tries - 1) / 16 * (node_size / 32);
            self.bgs.clone_from(&before_bgs);
            queue.truncate(before_queue);
            items.clone_from(&base);
            for b in extent_old.iter().chain(&fst_old) {
                if released.contains(&b.logical) {
                    let key = if skinny {
                        k(b.logical, T_METADATA_ITEM, u64::from(b.level))
                    } else {
                        k(b.logical, T_EXTENT_ITEM, node_size_u)
                    };
                    let Ok(i) = items.binary_search_by(|(kk, _)| kk.cmp(&key)) else {
                        return Err(FsError::Corrupt(format!(
                            "extent item for tree block {} not found",
                            b.logical
                        )));
                    };
                    items.remove(i);
                    self.free_range(b.logical, node_size_u);
                }
            }
            let mut allocs = Vec::with_capacity(n_extent + n_fst);
            for i in 0..n_extent + n_fst {
                let l = self.alloc_meta()?;
                allocs.push(l);
                let (level, first) = match guess.get(i) {
                    Some(&g) if i < n_extent => g,
                    _ => (0, (0, 0, 0)),
                };
                queue.push(MetaNode {
                    logical: l,
                    level,
                    owner: if i < n_extent { EXTENT_TREE } else { FST_TREE },
                    first_key: disk_key(first),
                });
            }
            let fst_allocs = allocs.split_off(n_extent);
            // block group usage from the allocations so far
            let used: Vec<(u64, u64, u64)> = self
                .bgs
                .iter()
                .map(|b| (b.start, b.len, b.len.saturating_sub(b.total_free())))
                .collect();
            if self.bg_tree == EXTENT_TREE {
                set_usage(&mut items, &used);
            }
            let fst_items = self.fst_items(&self.bgs);
            let fst_shape =
                plan_tree(&fst_items, &fst_old, &|l| !released.contains(&l), fill)?;
            let fst_blocks = fst_shape.new_blocks();
            for (q, (level, first)) in queue[before_queue + n_extent..].iter_mut().zip(&fst_blocks)
            {
                q.level = *level;
                q.first_key = disk_key(*first);
            }
            let sim = assemble(&items, queue, skinny, node_size_u, new_gen);
            let extent_shape =
                plan_tree(&sim, &extent_old, &|l| !released.contains(&l), fill)?;
            let extent_blocks = extent_shape.new_blocks();
            let mut settled = true;
            for (old, shape) in [(&extent_old, &extent_shape), (&fst_old, &fst_shape)] {
                let kept = shape.kept();
                for b in old {
                    if !kept.contains(&b.logical) && released.insert(b.logical) {
                        settled = false;
                    }
                }
            }
            if !settled || extent_blocks.len() != n_extent || fst_blocks.len() != n_fst {
                n_extent = extent_blocks.len();
                n_fst = fst_blocks.len();
                guess = extent_blocks;
                continue;
            }
            for (q, (level, first)) in queue[before_queue..before_queue + n_extent]
                .iter_mut()
                .zip(&extent_blocks)
            {
                q.level = *level;
                q.first_key = disk_key(*first);
            }
            // The level is in the key of a skinny item and the first key in
            // the body of a classic one: if they changed, the plan was made
            // from other items and is made again.
            let items = assemble(&items, queue, skinny, node_size_u, new_gen);
            if items != sim {
                guess = extent_blocks;
                continue;
            }
            break ExtentFstPlan {
                extent_items: items,
                extent_shape,
                extent_allocs: allocs,
                fst_items,
                fst_shape,
                fst_allocs,
            };
        };
        Ok(plan)
    }
}
