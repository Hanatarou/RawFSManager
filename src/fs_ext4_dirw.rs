//! Writing directory entries. Part of `fs_ext4_write`.

use super::*;

impl Ext4Fs {
    // ================= directory helpers =================

    pub(crate) fn dir_block_at(&self, dir: &Inode, b: u64) -> Result<(u64, Vec<u8>)> {
        match self.resolve_logical(dir, b)? {
            extents::Hit::Data(p) => {
                let mut buf = vec![0u8; self.block_size as usize];
                self.read_phys_block(p, &mut buf)?;
                Ok((p, buf))
            }
            _ => Err(FsError::Corrupt(format!(
                "block {} of directory {} is missing",
                b, dir.number
            ))),
        }
    }

    pub(crate) fn entry_bytes(&self, name: &str, ino: u32, ftype: u8, rec_len: usize) -> Vec<u8> {
        self.entry_bytes_raw(name.as_bytes(), ino, ftype, rec_len)
    }

    /// The name as it is stored in `dir`: the bytes themselves, or their
    /// ciphertext in an encrypted folder (whose "." and ".." stay plain).
    pub(crate) fn stored_name(&self, dir: &Inode, name: &str) -> Result<Vec<u8>> {
        if !self.is_encrypted(dir) || name == "." || name == ".." {
            return Ok(name.as_bytes().to_vec());
        }
        let (_, fc) = self.fscrypt_dir_writer(dir)?;
        fc.encrypt_name(name.as_bytes(), 255).ok_or_else(|| {
            FsError::WriteRefused("the name is too long once encrypted".into())
        })
    }

    /// Like `stored_name`, for taking an entry out. A placeholder name
    /// (`<encrypted name ...>`, what a locked folder shows) names the entry
    /// whose stored bytes it was made from, so it can be removed without the
    /// key: nothing in the removal needs the plain name.
    pub(crate) fn stored_name_for_removal(&self, dir: &Inode, name: &str) -> Result<Vec<u8>> {
        if self.is_encrypted(dir) && crate::fs_crypt::is_nokey_name(name) {
            return self
                .raw_dir_names(dir)?
                .into_iter()
                .find(|(_, raw)| crate::fs_crypt::nokey_name(raw) == name)
                .map(|(_, raw)| raw)
                .ok_or_else(|| FsError::NotFound(name.to_string()));
        }
        self.stored_name(dir, name)
    }

    pub(crate) fn entry_bytes_raw(
        &self,
        nb: &[u8],
        ino: u32,
        ftype: u8,
        rec_len: usize,
    ) -> Vec<u8> {
        self.entry_bytes_hashed(nb, ino, ftype, rec_len, None)
    }

    /// Smallest `rec_len` of an entry named `nb` in `dir`: the name rounded
    /// up to 4 bytes after the 8-byte header, plus 8 bytes for the hash in a
    /// folder that keeps it with the entry. "." and ".." and an empty entry
    /// never carry one.
    pub(crate) fn min_rec_len(&self, dir: &Inode, nb: &[u8]) -> usize {
        let base = util::align4(8 + nb.len());
        if self.hash_in_dirent(dir) && !nb.is_empty() && nb != b"." && nb != b".." {
            base + 8
        } else {
            base
        }
    }

    /// An entry that may carry the hash and minor hash of its name right
    /// after the name, at the next 4-byte boundary.
    pub(crate) fn entry_bytes_hashed(
        &self,
        nb: &[u8],
        ino: u32,
        ftype: u8,
        rec_len: usize,
        hashes: Option<(u32, u32)>,
    ) -> Vec<u8> {
        // Without "filetype" the byte belongs to the name length.
        let ftype = if self.sb.features.incompat & INCOMPAT_FILETYPE != 0 {
            ftype
        } else {
            0
        };
        let mut v = vec![0u8; rec_len];
        util::put32(&mut v, 0, ino);
        util::put16(&mut v, 4, rec_len_to_disk(rec_len, self.block_size as usize));
        v[6] = nb.len() as u8;
        v[7] = ftype;
        v[8..8 + nb.len()].copy_from_slice(nb);
        if let Some((h, m)) = hashes {
            let at = util::align4(8 + nb.len());
            v[at..at + 4].copy_from_slice(&h.to_le_bytes());
            v[at + 4..at + 8].copy_from_slice(&m.to_le_bytes());
        }
        v
    }

    /// Drops the directory htree index (EXT4_INDEX_FL) before modifying it.
    /// A linear dir is always valid. With metadata_csum the index blocks
    /// carry another kind of checksum, so they are rewritten as ordinary
    /// directory blocks (the checker can rebuild the index: `e2fsck -D`).
    pub(crate) fn downgrade_index(&mut self, dir: &mut Inode) -> Result<()> {
        let indexed = dir.flags & FLAG_INDEX != 0;
        if indexed {
            let now = now_secs();
            dir.patch_flags(dir.flags & !FLAG_INDEX);
            dir.patch_times(dir.atime, now, now);
        }
        self.write_inode_full(dir)?;
        let Some(limit) = self.dir_tail_start() else {
            return Ok(());
        };
        if !indexed {
            return Ok(());
        }
        let bs = self.block_size as usize;
        let generation = util::le32(&dir.raw, 0x64);
        for b in 0..self.dir_block_count(dir)? {
            let (phys, mut data) = self.dir_block_at(dir, b)?;
            // The root is the first block of an indexed folder, whatever its
            // last bytes look like: the kernel makes it out of a linear block
            // and leaves that block's old tail behind, past the index.
            let node = b != 0 && util::le32(&data, 0) == 0 && rec_len_from_disk(util::le16(&data, 4), bs) == bs;
            if b != 0 && !node {
                continue; // a leaf: an ordinary directory block already
            }
            if b == 0 {
                // The root: "." (12 bytes), then ".." up to the tail.
                util::put16(&mut data, 16, (limit - 12) as u16);
                data[24..].fill(0);
            } else {
                // An interior index node: one empty entry.
                data.fill(0);
                util::put16(&mut data, 4, rec_len_to_disk(limit, bs));
            }
            self.update_dir_tail(&mut data, dir.number, generation);
            self.write_phys(phys, &data)?;
        }
        Ok(())
    }

    pub(crate) fn insert_entry(
        &mut self,
        dir: &mut Inode,
        name: &str,
        ino: u32,
        ftype: u8,
    ) -> Result<()> {
        let bs = self.block_size as usize;
        self.uninline(dir)?;
        let now = now_secs();
        dir.patch_times(dir.atime, now, now);
        self.write_inode_full(dir)?;
        let name_v = self.stored_name(dir, name)?;
        let name_b: &[u8] = &name_v;
        if name_b.len() > 255 {
            return Err(FsError::Unsupported("name longer than 255 bytes".into()));
        }
        let need = self.min_rec_len(dir, name_b);
        let hashes = if self.hash_in_dirent(dir) {
            Some(self.dirent_hash(dir, name)?)
        } else {
            None
        };
        if dir.flags & FLAG_INDEX != 0 {
            if self.insert_indexed(dir, name_b, ino, ftype)? {
                self.write_inode_full(dir)?;
                return Ok(());
            }
            self.downgrade_index(dir)?;
        }
        let tail_start = self.dir_tail_start();
        let limit = tail_start.unwrap_or(bs);
        // 1) try to reuse the slack of the last real entry of each block
        let nblocks = self.dir_block_count(dir)?;
        for b in 0..nblocks {
            let (phys, mut data) = self.dir_block_at(dir, b)?;
            if tail_start.is_some_and(|t| !Self::block_has_tail(&data, t)) {
                continue; // block without a tail in a csum fs: leave it alone
            }
            let lo = match records(&data, 0, limit).last() {
                Some(r) if r.off + r.rec == limit => r.off,
                _ => continue,
            };
            let last_rec = rec_len_from_disk(util::le16(&data, lo + 4), data.len());
            let last_name_len = data[lo + 6] as usize;
            let last_min = self
                .min_rec_len(dir, &data[lo + 8..lo + 8 + last_name_len.min(limit - lo - 8)])
                .max(8);
            if last_min > last_rec {
                continue;
            }
            let slack = last_rec - last_min;
            if need <= slack {
                let new_off = lo + last_min;
                let new_rec = limit - new_off;
                util::put16(&mut data, lo + 4, last_min as u16);
                let e = self.entry_bytes_hashed(name_b, ino, ftype, new_rec, hashes);
                data[new_off..new_off + new_rec].copy_from_slice(&e);
                if tail_start.is_some() {
                    self.update_dir_tail(&mut data, dir.number, util::le32(&dir.raw, 0x64));
                }
                self.write_phys(phys, &data)?;
                return Ok(());
            }
        }
        // 2) grow the directory with a new block
        let (_, phys) = self.append_dir_block(dir)?;
        let mut nb = vec![0u8; bs];
        let e = self.entry_bytes_hashed(name_b, ino, ftype, limit, hashes);
        nb[..e.len()].copy_from_slice(&e);
        self.update_dir_tail(&mut nb, dir.number, util::le32(&dir.raw, 0x64));
        self.write_phys(phys, &nb)
    }

    /// Gives the folder one more block and returns (logical, volume block);
    /// the caller writes its content.
    pub(crate) fn append_dir_block(&mut self, dir: &mut Inode) -> Result<(u64, u64)> {
        let logical = dir.size / self.block_size;
        if dir.flags & FLAG_EXTENTS == 0 {
            // clusters have no block map: the folder gets an extent tree
            if self.ratio == 1 {
                return Ok((logical, self.grow_mapped_dir(dir)?));
            }
            self.dir_to_extents(dir)?;
        }
        let old_runs = extents::collect(&dir.iblock, self.block_size, &mut |p, b| {
            self.read_phys_block(p, b)
        })?;
        let old_nodes = extents::index_blocks(&dir.iblock, self.block_size, &mut |p, b| {
            self.read_phys_block(p, b)
        })?;
        let csum = self.meta_csum();
        let nodes = extents::nodes_needed(old_runs.len() + 1, self.block_size, csum);
        // With bigalloc the next block may lie in a cluster the folder owns.
        let ratio = self.ratio;
        let room = if ratio > 1 && !logical.is_multiple_of(ratio) {
            match self.resolve_logical(dir, logical - 1)? {
                // not when the block before is the last of its cluster
                extents::Hit::Data(p) if p % ratio != ratio - 1 => Some(p + 1),
                _ => None,
            }
        } else {
            None
        };
        let units = nodes as u64 + u64::from(room.is_none());
        let plan = self.plan_alloc(units, self.group_of_ino(dir.number)?)?;
        let mut free: Vec<u64> = if ratio == 1 {
            plan.runs
                .iter()
                .flat_map(|r| r.phys..r.phys + u64::from(r.len))
                .collect()
        } else {
            plan.runs
                .iter()
                .flat_map(|r| (r.phys..r.phys + u64::from(r.len)).step_by(ratio as usize))
                .collect()
        };
        let data_phys = match room {
            Some(p) => p,
            None => free
                .pop()
                .ok_or_else(|| FsError::Corrupt("empty allocation".into()))?,
        };
        self.commit_alloc(&plan)?;
        let mut new_runs = old_runs;
        new_runs.push(ExtentRun {
            eb: dir.size / self.block_size,
            phys: data_phys,
            len: 1,
            uninit: false,
        });
        let new_runs = extents::merge(&new_runs);
        let csum_ctx = if self.meta_csum() {
            Some((self.checksum_seed(), dir.number, util::le32(&dir.raw, 0x64)))
        } else {
            None
        };
        let (ib, blocks) = extents::build(&new_runs, &free, self.block_size, csum_ctx)?;
        for (at, content) in &blocks {
            self.write_phys(*at, content)?;
        }
        // Merging may leave a reserved block without use.
        let spare = &free[blocks.len()..];
        self.return_unused(spare)?;
        let added = u64::from(room.is_none()) + blocks.len() as u64;
        // The previous tree nodes were replaced by the new one.
        self.commit_dir_growth(dir, &ib, added, &old_nodes)?;
        Ok((logical, data_phys))
    }

    /// The end of giving a folder one more block: `iblock` maps it, `added`
    /// units were taken and the nodes `replaced` go back.
    fn commit_dir_growth(&mut self, dir: &mut Inode, iblock: &[u8; 60], added: u64, replaced: &[u64]) -> Result<()> {
        dir.patch_iblock(iblock);
        dir.patch_size(dir.size + self.block_size);
        let sectors = self.unit_sectors();
        dir.patch_blocks_512(
            (dir.blocks_512 + added * sectors).saturating_sub(replaced.len() as u64 * sectors),
        );
        self.write_inode_full(dir)?;
        if !replaced.is_empty() {
            self.commit_free(&single_blocks(replaced))?;
        }
        Ok(())
    }

    /// A folder with the old block map gets one more block.
    pub(super) fn grow_mapped_dir(&mut self, dir: &mut Inode) -> Result<u64> {
        let old = self.block_map_of(dir)?;
        let count = old.data.len() as u64 + 1;
        if count != dir.size / self.block_size + 1 {
            return Err(FsError::Corrupt("directory with holes".into()));
        }
        let need = blockmap::pointer_blocks(count, self.block_size)?;
        let plan = self.plan_alloc(1 + need, self.group_of_ino(dir.number)?)?;
        let mut free = blockmap::blocks_of(&plan.runs);
        let phys = free
            .pop()
            .ok_or_else(|| FsError::Corrupt("empty allocation".into()))?;
        self.commit_alloc(&plan)?;
        let mut data = old.data;
        data.push(phys);
        let iblock = self.rebuild_map(&data, &free)?;
        // no clusters here: a unit is a block
        self.commit_dir_growth(dir, &iblock, 1 + need, &old.pointers)?;
        Ok(phys)
    }

    pub(crate) fn delete_entry(&mut self, dir: &mut Inode, name: &str) -> Result<()> {
        self.uninline(dir)?;
        let bs = self.block_size as usize;
        let name_v = self.stored_name_for_removal(dir, name)?;
        let name_b: &[u8] = &name_v;
        let now = now_secs();
        dir.patch_times(dir.atime, now, now);
        self.write_inode_full(dir)?;
        let tail_start = self.dir_tail_start();
        let limit = tail_start.unwrap_or(bs);
        let nblocks = self.dir_block_count(dir)?;
        for b in 0..nblocks {
            let (phys, mut data) = self.dir_block_at(dir, b)?;
            if tail_start.is_some_and(|t| !Self::block_has_tail(&data, t)) {
                continue;
            }
            let mut prev_off: Option<usize> = None;
            let mut found: Option<usize> = None;
            for r in records(&data, 0, limit) {
                let (p, nl) = (r.off, r.name_len);
                if r.ino != 0 && nl == name_b.len() && 8 + nl <= r.rec && &data[p + 8..p + 8 + nl] == name_b {
                    found = Some(p);
                    break;
                }
                prev_off = Some(p);
            }
            if let Some(off) = found {
                let rec = rec_len_from_disk(util::le16(&data, off + 4), data.len());
                if let Some(po) = prev_off {
                    let prev_rec = rec_len_from_disk(util::le16(&data, po + 4), data.len());
                    let merged = rec_len_to_disk(prev_rec + rec, data.len());
                    util::put16(&mut data, po + 4, merged);
                } else {
                    util::put32(&mut data, off, 0);
                    data[off + 7] = 0;
                }
                if tail_start.is_some() {
                    self.update_dir_tail(&mut data, dir.number, util::le32(&dir.raw, 0x64));
                }
                self.write_phys(phys, &data)?;
                return Ok(());
            }
        }
        Err(FsError::NotFound(name.into()))
    }
}
