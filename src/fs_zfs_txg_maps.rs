//! The space maps of a transaction group: what was allocated and freed,
//! written to the metaslabs. Part of `fs_zfs_txg`.

use crate::fs_zfs::feat::name as fname;
use super::*;

impl Tx<'_> {
    // ---- space maps ---------------------------------------------------------------

    pub(super) fn ms_of(&self, off: u64) -> usize {
        (off >> self.space.ms_shift) as usize
    }

    /// Space maps of every vdev the txg touched (ranges are vdev-tagged);
    /// in log mode the changes of all vdevs go into one log space map.
    /// Whether the pool keeps space map histograms, and the size of the
    /// bonus of a new space map.
    pub(super) fn sm_histogram(&self) -> (bool, usize) {
        let on = self
            .fs
            .features
            .iter()
            .any(|(n, _, _)| n == fname::SPACEMAP_HISTOGRAM);
        (on, if on { 320 } else { 24 })
    }

    pub(super) fn write_space_maps(&mut self, allocs: &[(u64, u64)], frees: &[(u64, u64)]) -> Result<()> {
        if allocs.is_empty() && frees.is_empty() {
            return Ok(());
        }
        let mut by: BTreeMap<u64, RangePair> = BTreeMap::new();
        for &(s, e) in allocs {
            by.entry(untag(s).0)
                .or_default()
                .0
                .push((untag(s).1, untag(e).1));
        }
        for &(s, e) in frees {
            by.entry(untag(s).0)
                .or_default()
                .1
                .push((untag(s).1, untag(e).1));
        }
        let mut words = Vec::new();
        let mut alloc_net = 0i64;
        for (v, (a, f)) in &by {
            self.select(*v)?;
            self.write_space_maps_one(a, f, &mut words, &mut alloc_net)?;
        }
        if let Some(zap) = self.space.log_zap {
            let (histo_enabled, sm_bonus_len) = self.sm_histogram();
            // One block of exactly the needed size (uncompressed blocks
            // are not padded to 128 KiB), or 128 KiB blocks when larger.
            let bytes = words.len() as u64 * 8;
            let blksz = if bytes <= 1 << 17 {
                bytes.div_ceil(512).max(1) * 512
            } else {
                1 << 17
            };
            let id = self.space_object(0, ot::SPACE_MAP, sm_bonus_len, blksz)?;
            if histo_enabled {
                self.feature_incr(fname::SPACEMAP_HISTOGRAM, 1);
            }
            let mut data = Vec::with_capacity(words.len() * 8);
            for w in &words {
                data.extend_from_slice(&w.to_le_bytes());
            }
            self.write_sm(id, 0, &data, alloc_net)?;
            self.zap_set_u64(Os::Mos, zap, format!("{:x}", self.txg).as_bytes(), id)?;
        }
        Ok(())
    }

    pub(super) fn write_space_maps_one(
        &mut self,
        allocs: &[(u64, u64)],
        frees: &[(u64, u64)],
        words: &mut Vec<u64>,
        alloc_net: &mut i64,
    ) -> Result<()> {
        let (histo_enabled, sm_bonus_len) = self.sm_histogram();
        // Per metaslab ranges.
        let mut per: BTreeMap<usize, RangePair> = BTreeMap::new();
        for &(s, e) in allocs {
            per.entry(self.ms_of(s)).or_default().0.push((s, e));
        }
        for &(s, e) in frees {
            per.entry(self.ms_of(s)).or_default().1.push((s, e));
        }
        let log_mode = self.space.log_zap.is_some();
        // The free space after this txg, for histograms.
        let mut alloc_after = self.space.allocated.clone();
        for &(s, e) in allocs {
            alloc_after.add(s, e);
        }
        for &(s, e) in frees {
            alloc_after.remove(s, e);
        }
        let mut new_unflushed = self.space.unflushed.clone();
        let mut ms_array_changed = false;
        let mut ms_sm = self.space.ms_sm.clone();
        for &ms in per.keys() {
            if ms_sm[ms] == 0 {
                // A metaslab used for the first time gets its space map.
                let id = self.space_object(
                    (self.space.vdev << 32) + ms as u64 + 1,
                    ot::SPACE_MAP,
                    sm_bonus_len,
                    if log_mode { 1 << 17 } else { 1 << 14 },
                )?;
                ms_sm[ms] = id;
                ms_array_changed = true;
                if histo_enabled {
                    self.feature_incr(fname::SPACEMAP_HISTOGRAM, 1);
                }
            }
            if log_mode && new_unflushed[ms] == 0 {
                new_unflushed[ms] = self.txg;
            }
        }
        if ms_array_changed {
            let mut arr = self.read_all(Os::Mos, self.space.ms_array)?;
            for (i, v) in ms_sm.iter().enumerate() {
                if (i + 1) * 8 <= arr.len() {
                    w64(&mut arr, i * 8, *v);
                }
            }
            self.rewrite_data(Os::Mos, self.space.ms_array, &arr)?;
        }
        if log_mode && new_unflushed != self.space.unflushed {
            if self.space.unflushed_obj == 0 {
                return Err(FsError::WriteRefused(format!(
                    "zfs: no unflushed-txg object for log space maps (vdev {})",
                    self.space.vdev
                )));
            }
            let mut d = self.read_all(Os::Mos, self.space.unflushed_obj)?;
            for (i, v) in new_unflushed.iter().enumerate() {
                if (i + 1) * 8 <= d.len() {
                    w64(&mut d, i * 8, *v);
                }
            }
            self.rewrite_data(Os::Mos, self.space.unflushed_obj, &d)?;
        }
        self.write_histograms(&per, &ms_sm, &alloc_after)?;
        if log_mode {
            self.log_entries(&per, words, alloc_net);
        } else {
            self.write_direct_space_maps(&per, &ms_sm)?;
        }
        Ok(())
    }

    /// The histograms of the touched metaslabs' space maps.
    pub(super) fn write_histograms(
        &mut self,
        per: &BTreeMap<usize, RangePair>,
        ms_sm: &[u64],
        alloc_after: &Ranges,
    ) -> Result<()> {
        let ashift = self.space.ashift;
        for &ms in per.keys() {
            let id = ms_sm[ms];
            let (start, ms_size) = self.space.ms_bounds(ms as u64);
            let mut free = Vec::new();
            let mut at = start;
            for (s, e) in alloc_after.clip(start, start + ms_size) {
                if s > at {
                    free.push((at, s));
                }
                at = e;
            }
            if at < start + ms_size {
                free.push((at, start + ms_size));
            }
            let h = space::histogram(&free, ashift);
            let mut b = self.bonus(Os::Mos, id)?;
            if b.len() >= 320 {
                for (i, v) in h.iter().enumerate() {
                    w64(&mut b, 64 + i * 8, *v);
                }
                self.set_bonus(Os::Mos, id, b)?;
            }
        }
        Ok(())
    }

    /// This vdev's part of the txg's log space map.
    pub(super) fn log_entries(
        &self,
        per: &BTreeMap<usize, RangePair>,
        words: &mut Vec<u64>,
        alloc_net: &mut i64,
    ) {
        // This vdev's part of the txg's log space map.
        for (a, f) in per.values() {
            if !a.is_empty() {
                let len = words.len() as u64 * 8;
                words.extend(space::encode_entries(
                    len,
                    1 << 17,
                    a,
                    false,
                    space::MapFmt { shift: 9, two_words: true, vdev: self.space.vdev },
                    self.txg,
                ));
                *alloc_net += a.iter().map(|(s, e)| (e - s) as i64).sum::<i64>();
            }
            if !f.is_empty() {
                let len = words.len() as u64 * 8;
                words.extend(space::encode_entries(
                    len,
                    1 << 17,
                    f,
                    true,
                    space::MapFmt { shift: 9, two_words: true, vdev: self.space.vdev },
                    self.txg,
                ));
                *alloc_net -= f.iter().map(|(s, e)| (e - s) as i64).sum::<i64>();
            }
        }
    }

    /// Each touched metaslab's space map is written whole.
    pub(super) fn write_direct_space_maps(
        &mut self,
        per: &BTreeMap<usize, RangePair>,
        ms_sm: &[u64],
    ) -> Result<()> {
        let ashift = self.space.ashift;
        for (&ms, (a, f)) in per {
            let id = ms_sm[ms];
            let b = self.bonus(Os::Mos, id)?;
            let len = r64(&b, 8, false);
            let alloc = r64(&b, 16, false) as i64;
            let blksz = self.dnode(Os::Mos, id)?.datablksz;
            let start = self.space.ms_bounds(ms as u64).0;
            if a.iter().chain(f.iter()).any(|&(s, e)| s < start || e < start) {
                return Err(FsError::Corrupt("zfs: a block before the metaslab that holds it".into()));
            }
            let rel = |v: &[(u64, u64)]| {
                v.iter()
                    .map(|(s, e)| (s - start, e - start))
                    .collect::<Vec<_>>()
            };
            let mut words = Vec::<u64>::new();
            let mut net = 0i64;
            if !a.is_empty() {
                words.extend(space::encode_entries(
                    len,
                    blksz,
                    &rel(a),
                    false,
                    space::MapFmt { shift: ashift, two_words: false, vdev: 0 },
                    self.txg,
                ));
                net += a.iter().map(|(s, e)| (e - s) as i64).sum::<i64>();
            }
            if !f.is_empty() {
                let l2 = len + words.len() as u64 * 8;
                words.extend(space::encode_entries(
                    l2,
                    blksz,
                    &rel(f),
                    true,
                    space::MapFmt { shift: ashift, two_words: false, vdev: 0 },
                    self.txg,
                ));
                net -= f.iter().map(|(s, e)| (e - s) as i64).sum::<i64>();
            }
            let mut data = Vec::new();
            for w in &words {
                data.extend_from_slice(&w.to_le_bytes());
            }
            self.write_sm(id, len, &data, alloc + net)?;
        }
        Ok(())
    }

    /// Creates (once per txg, same number every pass) a space map object.
    pub(super) fn space_object(&mut self, tag: u64, ty: u8, bonus_len: usize, blksz: u64) -> Result<u64> {
        let id = self.stable_id(tag)?;
        if !self.objs.contains_key(&(Os::Mos, id)) || !self.objs[&(Os::Mos, id)].new {
            let mut bonus = vec![0u8; bonus_len];
            w64(&mut bonus, 0, id);
            self.new_object_at(
                Os::Mos,
                id,
                ObjSpec::new(ty, ot::SPACE_MAP_HEADER).bonus(bonus).blocks(blksz, 14),
            )?;
        }
        Ok(id)
    }

    /// Appends `data` at `len` to a space map object and sets its header.
    pub(super) fn write_sm(&mut self, id: u64, len: u64, data: &[u8], alloc: i64) -> Result<()> {
        let blksz = self.dnode(Os::Mos, id)?.datablksz;
        let mut pos = len;
        let mut i = 0usize;
        while i < data.len() {
            let blk = pos / blksz;
            let within = (pos % blksz) as usize;
            let n = (blksz as usize - within).min(data.len() - i);
            let mut b = self
                .read_block(Os::Mos, id, blk)?
                .unwrap_or_else(|| vec![0u8; blksz as usize]);
            b.resize(blksz as usize, 0);
            b[within..within + n].copy_from_slice(&data[i..i + n]);
            self.set_block(Os::Mos, id, blk, Blk::Data(Arc::new(b)))?;
            pos += n as u64;
            i += n;
        }
        let mut b = self.bonus(Os::Mos, id)?;
        w64(&mut b, 0, id);
        w64(&mut b, 8, len + data.len() as u64);
        w64(&mut b, 16, alloc as u64);
        self.set_bonus(Os::Mos, id, b)
    }

    /// Replaces the data of a small object (same length, same blocks).
    pub fn rewrite_data(&mut self, os: Os, id: u64, data: &[u8]) -> Result<()> {
        let bs = self.dnode(os, id)?.datablksz as usize;
        if bs == 0 {
            return Err(corrupt("damaged object"));
        }
        for (i, c) in data.chunks(bs).enumerate() {
            let mut b = c.to_vec();
            b.resize(bs, 0);
            self.set_block(os, id, i as u64, Blk::Data(Arc::new(b)))?;
        }
        Ok(())
    }
}
