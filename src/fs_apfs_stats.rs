//! The bookkeeping APFS keeps beside a change: folder statistics and purgeable
//! files. Part of the transaction of `fs_apfs_ops`.

use super::*;

impl Txn<'_> {
    // ---------------- folder statistics ----------------

    /// The statistics records a folder (and what is in it) counts in, the
    /// nearest first: its own, then those of the folders above it that keep
    /// statistics of their own.
    pub(super) fn stats_chain(&mut self, dir: u64) -> Result<Vec<u64>> {
        let mut keys = Vec::new();
        let mut at = dir;
        for _ in 0..MAX_TREE_DEPTH {
            if at < MIN_USER_INO {
                break;
            }
            let d = self.load(at)?;
            let Some(k) = d.stats_key() else { break };
            if !keys.contains(&k) {
                keys.push(k);
            }
            at = d.parent();
        }
        Ok(keys)
    }

    /// Notes that something below `dir` changed by `children` entries and
    /// `size` bytes; the records are written at the end of the operation.
    pub(super) fn stats_delta(&mut self, dir: u64, children: i64, size: i64) -> Result<()> {
        for k in self.stats_chain(dir)? {
            let e = self.ds.entry(k).or_default();
            e.0 = e.0.saturating_add(children);
            e.1 = e.1.saturating_add(size);
        }
        Ok(())
    }

    /// Writes the changes noted by `stats_delta` into the statistics records.
    pub fn stats_flush(&mut self) -> Result<()> {
        for (oid, (dc, dsz)) in std::mem::take(&mut self.ds) {
            if dc == 0 && dsz == 0 {
                continue;
            }
            let k = key_bytes(oid, T_DIR_STATS);
            let v = self
                .get(&k)?
                .filter(|v| v.len() == 32)
                .ok_or_else(|| corrupt(format!("folder statistics {oid} are missing")))?;
            let stored = |at| i64::try_from(le64(&v, at)).map_err(|_| corrupt(format!("folder statistics {oid} are out of range")));
            let n = stored(0)?.saturating_add(dc);
            let sz = stored(8)?.saturating_add(dsz);
            if n < 0 || sz < 0 {
                return Err(corrupt(format!("folder statistics {oid} would go negative")));
            }
            let mut nv = v.clone();
            put64(&mut nv, 0, n as u64);
            put64(&mut nv, 8, sz as u64);
            put64(&mut nv, 24, le64(&v, 24).wrapping_add(1));
            self.put(k, nv)?;
        }
        Ok(())
    }

    /// What lies below the folder `root` that is moving: the entries and
    /// bytes a folder statistics record counts for it (each inode once, and
    /// only the inodes whose primary name is inside), the inodes that count
    /// in the record of the place they leave (`rekey`), and the folders that
    /// keep statistics of their own right below that place (`nested`: their
    /// records chain to it).
    pub(super) fn stats_move_walk(&mut self, root: &Ino) -> Result<MoveWalk> {
        let hashed = self.vol().hashed;
        // Folder -> what is directly in it belongs to statistics of their
        // own (the moved folder keeps some, or one of the folders above it
        // in the walk does).
        let mut inner: BTreeMap<u64, bool> = BTreeMap::new();
        inner.insert(root.ino, root.flags() & INODE_DIR_STATS_ORIGIN != 0);
        // Inode -> (primary parent, size counted, keeps statistics of its own)
        let mut seen: BTreeMap<u64, (u64, i64, bool)> = BTreeMap::new();
        let mut todo = vec![(root.ino, 0usize)];
        while let Some((dir, depth)) = todo.pop() {
            if depth > MAX_TREE_DEPTH {
                return Err(refuse("folders nested too deep"));
            }
            let here = inner.get(&dir).copied().unwrap_or(false);
            let start = key_bytes(dir, T_DIR_REC);
            // record by record: a huge folder is not gathered in memory
            let mut children = Vec::new();
            self.scan_from(&start, &mut |k, v| {
                if let Some(d) = parse_drec(k, v, hashed)
                    && !seen.contains_key(&d.ino)
                {
                    children.push(d.ino);
                }
                Ok(true)
            })?;
            for ino in children {
                if seen.contains_key(&ino) {
                    continue;
                }
                let c = self.load(ino)?;
                let origin = c.is_dir() && c.flags() & INODE_DIR_STATS_ORIGIN != 0;
                if c.is_dir() {
                    inner.insert(c.ino, here || origin);
                    todo.push((c.ino, depth + 1));
                }
                seen.insert(c.ino, (c.parent(), c.stats_size(), origin));
            }
        }
        let mut w = MoveWalk::default();
        for (ino, (parent, size, origin)) in seen {
            // A file with several names counts where its primary name is.
            let Some(&inside) = inner.get(&parent) else { continue };
            w.count += 1;
            w.size = w.size.saturating_add(size);
            if !inside {
                if origin {
                    w.nested.push(ino);
                } else {
                    w.rekey.push(ino);
                }
            }
        }
        Ok(w)
    }

    /// Sets the chained record of a folder statistics record (the record of
    /// the nearest folder above that keeps statistics, 0 for none).
    pub(super) fn set_chained(&mut self, rec: u64, chained: u64) -> Result<()> {
        let k = key_bytes(rec, T_DIR_STATS);
        let v = self
            .get(&k)?
            .filter(|v| v.len() == 32)
            .ok_or_else(|| corrupt(format!("folder statistics {rec} are missing")))?;
        if le64(&v, 16) == chained {
            return Ok(());
        }
        let mut nv = v.clone();
        put64(&mut nv, 16, chained);
        put64(&mut nv, 24, le64(&v, 24).wrapping_add(1));
        self.put(k, nv)
    }

    /// An inode (with what is below it, for a folder) changes from counting
    /// in the statistics of the chain `old` to those of the chain `new`
    /// (nearest record first): the records only one chain has gain or lose
    /// the entries and bytes, what counted in the nearest record of the old
    /// place counts in that of the new one, and the records of folders that
    /// keep statistics of their own and chain to the place are chained to
    /// the new one. A folder that keeps statistics of its own keeps its
    /// record and what counts in it; only its chain changes.
    pub(super) fn stats_move(&mut self, i: &mut Ino, old: &[u64], new: &[u64]) -> Result<()> {
        let origin = i.flags() & INODE_DIR_STATS_ORIGIN != 0;
        let nk = new.first().copied();
        let w = if i.is_dir() {
            self.stats_move_walk(i)?
        } else {
            MoveWalk::default()
        };
        let (n, sz) = (1 + w.count, i.stats_size().saturating_add(w.size));
        for k in old.iter().filter(|k| !new.contains(k)) {
            let e = self.ds.entry(*k).or_default();
            e.0 -= n;
            e.1 = e.1.saturating_sub(sz);
        }
        for k in new.iter().filter(|k| !old.contains(k)) {
            let e = self.ds.entry(*k).or_default();
            e.0 += n;
            e.1 = e.1.saturating_add(sz);
        }
        if origin {
            let rec = i
                .stats_key()
                .ok_or_else(|| corrupt(format!("folder {} has no statistics record", i.ino)))?;
            self.set_chained(rec, nk.unwrap_or(0))?;
        } else {
            for c in w.rekey {
                let mut ci = self.load(c)?;
                ci.set_stats_key(nk);
                self.store(&ci)?;
            }
            for g in w.nested {
                let gi = self.load(g)?;
                let rec = gi
                    .stats_key()
                    .ok_or_else(|| corrupt(format!("folder {g} has no statistics record")))?;
                self.set_chained(rec, nk.unwrap_or(0))?;
            }
            i.set_stats_key(nk);
        }
        Ok(())
    }

    /// The primary name of a file with several names moved from folder
    /// `oldp` to the folder `i.parent()` now names: the file counts in the
    /// statistics of the folder of its primary name.
    pub(super) fn stats_follow(&mut self, i: &mut Ino, oldp: u64) -> Result<()> {
        let old = self.stats_chain(oldp)?;
        let new = self.stats_chain(i.parent())?;
        if old != new {
            self.stats_move(i, &old, &new)?;
        }
        Ok(())
    }

    /// The record (key and value) that names a purgeable file in the
    /// purgeable folder, found by file id: its name holds the size and owner
    /// the file had when it was marked, so it is not computed.
    pub(super) fn purge_drec(&mut self, ino: u64) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let start = key_bytes(PURGEABLE_DIR_INO, T_DIR_REC);
        let head = key_head(&start);
        let keep = move |k: &[u8]| key_head(k) == head;
        let mut found = None;
        // stops at the file: the folder is not collected first
        self.scan_from(&start, &mut |k, v| {
            if !keep(k) {
                return Ok(false);
            }
            if v.len() >= 8 && le64(v, 0) == ino {
                found = Some((k.to_vec(), v.to_vec()));
            }
            Ok(found.is_none())
        })?;
        Ok(found)
    }

    /// The file stops being purgeable (macOS does this when its data change).
    pub(super) fn purge_forget(&mut self, i: &mut Ino) -> Result<()> {
        if let Some((k, _)) = self.purge_drec(i.ino)? {
            self.remove(&k)?;
        }
        i.set_flags(i.flags() & !(INODE_IS_PURGEABLE | INODE_WANTS_PURGEABLE));
        i.drop_xf(INO_EXT_PURGEABLE);
        Ok(())
    }

    /// Keeps a purgeable file's bookkeeping in step with its number of names:
    /// macOS marks a file with several names in its record and in an extended
    /// field, and takes the marks off when one name is left.
    pub(super) fn purge_links(&mut self, i: &mut Ino) -> Result<()> {
        if i.flags() & INODE_IS_PURGEABLE == 0 {
            return Ok(());
        }
        let Some((k, mut v)) = self.purge_drec(i.ino)? else {
            return Err(corrupt(format!("purgeable inode {} has no purgeable record", i.ino)));
        };
        if v.len() < 18 {
            return Err(corrupt("purgeable record too short"));
        }
        let f = le16(&v, 16);
        if i.count() > 1 {
            let marked = u64::from(f & !PURGE_MULTI) | PURGE_MARKED;
            i.set_flags(i.flags() | INODE_WANTS_PURGEABLE);
            i.set_xf(INO_EXT_PURGEABLE, XF_DO_NOT_COPY, marked.to_le_bytes().to_vec());
            put16(&mut v, 16, f | PURGE_MULTI);
        } else {
            i.set_flags(i.flags() & !INODE_WANTS_PURGEABLE);
            i.drop_xf(INO_EXT_PURGEABLE);
            put16(&mut v, 16, f & !PURGE_MULTI);
        }
        self.put(k, v)
    }

    /// The purgeable flags a file made in (or moved into) `dir` gets, when
    /// the folder marks its children. Seen on macOS 26.7 for every verb of
    /// `apfs.util -m -pdir`: the folder keeps the flags in extended field 15
    /// (with the "marked" bit 0x10000); the record of the child has them
    /// without that bit, and low urgency (0x200) when none of medium, high or
    /// the system-urgency bit is set.
    pub(super) fn purge_children_flags(dir: &Ino) -> Option<u16> {
        if dir.flags() & INODE_PURGEABLE_CHILDREN == 0 {
            return None;
        }
        let x = dir
            .xf(INO_EXT_PURGEABLE)
            .filter(|d| d.len() >= 8)
            .map_or(PURGE_MARKED, |d| le64(d, 0));
        let mut f = (x & 0xffff) as u16;
        if f & (0x400 | 0x800 | 0x8000) == 0 {
            f |= 0x200;
        }
        Some(f)
    }

    /// Makes a regular file purgeable with `flags`: the flag in the inode and
    /// a record in the purgeable folder named after its allocated size, its
    /// number and its owner, as macOS names it.
    pub(super) fn purge_mark(&mut self, i: &mut Ino, flags: u16) -> Result<()> {
        let alloced = i.dstream().map_or(0, |d| d.1);
        let name = format!("0x{:x}-0x{:x}:{}", alloced, i.ino, le32(&i.v, 0x48));
        let v = self.vol();
        let k = drec_key(PURGEABLE_DIR_INO, name.as_bytes(), v.hashed, v.fold);
        let mut val = vec![0u8; 18];
        put64(&mut val, 0, i.ino);
        put64(&mut val, 8, self.now);
        put16(&mut val, 16, flags);
        self.put(k, val)?;
        i.set_flags(i.flags() | INODE_IS_PURGEABLE);
        Ok(())
    }
}
