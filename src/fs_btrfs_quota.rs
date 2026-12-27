//! The quota side of a transaction: what simple quotas count, and marking
//! the other quotas as needing a rescan.

use super::*;

impl Txn<'_> {
    /// With simple quotas, the generation they were enabled in.
    pub(super) fn simple_quota_gen(&self) -> Option<u64> {
        if self.fs.incompat & INCOMPAT_SIMPLE_QUOTA == 0 {
            return None;
        }
        self.items(QUOTA_TREE)
            .iter()
            .find(|(kk, d)| kk.1 == T_QGROUP_STATUS && d.len() >= 40)
            .filter(|(_, d)| get64(d, 16) & QGROUP_SIMPLE_MODE != 0)
            .map(|(_, d)| get64(d, 32))
    }

    /// A subvolume (not a system tree) owns what it allocates.
    pub(super) fn sq_is_fstree(id: u64) -> bool {
        id == FS_TREE || (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id)
    }

    /// Notes `bytes` gained or lost by the qgroup of subvolume `root`, for
    /// something created in generation `gen`.
    pub(super) fn sq_account(&mut self, root: u64, born: u64, bytes: i64) {
        if let Some(enabled) = self.squota
            && born >= enabled && Self::sq_is_fstree(root) && bytes != 0 {
                let delta = self.sq_delta.entry(root).or_insert(0);
        *delta = delta.saturating_add(bytes);
            }
    }

    /// Writes the noted changes into the quota tree: the qgroup of each
    /// subvolume and of every group above it.
    pub(super) fn sq_flush(&mut self) {
        if self.squota.is_none() {
            return;
        }
        let born = self.new_gen;
        let mut deltas: Vec<(u64, i64)> = std::mem::take(&mut self.sq_delta).into_iter().collect();
        deltas.sort_unstable();
        // new subvolumes get their qgroup even if nothing was charged yet
        let roots: Vec<u64> = self
            .items(ROOT_TREE)
            .iter()
            .filter(|(kk, _)| kk.1 == KEY_ROOT_ITEM && Self::sq_is_fstree(kk.0))
            .map(|(kk, _)| kk.0)
            .collect();
        for r in roots {
            if self.changed.contains(&r) && !deltas.iter().any(|(d, _)| *d == r) {
                deltas.push((r, 0));
            }
        }
        for (root, bytes) in deltas {
            let mut todo = vec![root];
            let mut seen = std::collections::HashSet::new();
            while let Some(q) = todo.pop() {
                if !seen.insert(q) {
                    continue;
                }
                let key = k(0, T_QGROUP_INFO, q);
                let items = self.items_mut(QUOTA_TREE);
                match items.binary_search_by(|(a, _)| a.cmp(&key)) {
                    Ok(i) => {
                        let d = &mut items[i].1;
                        if d.len() >= 40 {
                            let rfer = get64(d, 8).saturating_add_signed(bytes);
                            let excl = get64(d, 24).saturating_add_signed(bytes);
                            d[0..8].copy_from_slice(&born.to_le_bytes());
                            d[8..16].copy_from_slice(&rfer.to_le_bytes());
                            d[24..32].copy_from_slice(&excl.to_le_bytes());
                        } else {
                            // the change cannot be counted: say the counts are off
                            self.distrust_quota();
                        }
                    }
                    Err(i) => {
                        let mut d = Vec::with_capacity(40);
                        put64(&mut d, born);
                        put64(&mut d, bytes.max(0) as u64);
                        put64(&mut d, 0);
                        put64(&mut d, bytes.max(0) as u64);
                        put64(&mut d, 0);
                        items.insert(i, (key, d));
                        let lim = k(0, T_QGROUP_LIMIT, q);
                        if let Err(j) = items.binary_search_by(|(a, _)| a.cmp(&lim)) {
                            items.insert(j, (lim, vec![0u8; 104]));
                        }
                    }
                }
                // parents: relation items (child, RELATION, parent)
                let items = self.items(QUOTA_TREE);
                let from = items.partition_point(|(a, _)| *a < k(q, T_QGROUP_RELATION, 0));
                for (a, _) in &items[from..] {
                    if a.0 != q || a.1 != T_QGROUP_RELATION {
                        break;
                    }
                    todo.push(a.2);
                }
            }
        }
        if let Some((_, d)) = self
            .items_mut(QUOTA_TREE)
            .iter_mut()
            .find(|(kk, d)| kk.1 == T_QGROUP_STATUS && d.len() >= 16)
        {
            d[8..16].copy_from_slice(&born.to_le_bytes());
        }
        self.mark(QUOTA_TREE);
    }

    /// Quota numbers are not kept here: they are marked as needing a rescan,
    /// which Linux honours.
    pub(super) fn distrust_quota(&mut self) {
        let generation = self.new_gen;
        let items = self.items_mut(QUOTA_TREE);
        if let Some((_, d)) = items
            .iter_mut()
            .find(|(kk, d)| kk.1 == T_QGROUP_STATUS && d.len() >= 32)
        {
            d[8..16].copy_from_slice(&generation.to_le_bytes());
            let flags = get64(d, 16) | QGROUP_INCONSISTENT;
            d[16..24].copy_from_slice(&flags.to_le_bytes());
        }
        self.mark(QUOTA_TREE);
    }
}
