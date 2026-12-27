//! The operations on files and folders. Part of `fs_btrfs_write`.

use super::*;

impl<'a> Txn<'a> {
    // ---- operations ----------------------------------------------------------

    /// i_nbytes of a file of `len` bytes: padded extents, or the bytes of an
    /// inline one.
    pub(super) fn nbytes_of(&self, len: u64) -> u64 {
        if self.is_inline(len) {
            len
        } else {
            len.checked_next_multiple_of(u64::from(self.fs.sector_size)).unwrap_or(u64::MAX)
        }
    }

    /// Creates or replaces a file.
    pub(in super::super::super) fn write_file(&mut self, path: &str, len: u64, data: &mut dyn Read) -> Result<()> {
        let comps = split_checked(path)?;
        if comps.is_empty() {
            return Err(FsError::WriteRefused("cannot write the root path".into()));
        }
        let name = comps.last().expect("checked").clone();
        let parent_path = comps[..comps.len() - 1].join("/");
        let parent = self.resolve_dir(&parent_path)?;
        let existing = self.find_child(parent, &name)?;
        let oid = match existing {
            Some((loc, _)) if loc.1 == KEY_ROOT_ITEM => {
                return Err(FsError::NotAFile(format!("{} is a directory", path)));
            }
            Some((loc, _)) => loc.0,
            None => 0,
        };
        // Before any data goes to the disk.
        self.check_not_read_only(self.tree)?;
        let mode = self.inode_mode(oid);
        if existing.is_some() && mode.is_none() {
            return Err(FsError::Corrupt("btrfs: a folder entry names a file without an inode".into()));
        }
        match mode {
            Some(m) if m & 0xF000 == 0x4000 => {
                return Err(FsError::NotAFile(format!("{} is a directory", path)));
            }
            Some(m) if m & 0xF000 == 0xA000 => {
                return Err(FsError::WriteRefused(
                    "path is a symbolic link; delete it first".into(),
                ));
            }
            Some(m) if m & 0xF000 != 0x8000 && m & 0xF000 != 0 => {
                return Err(FsError::NotAFile(format!("{path} is a special file")));
            }
            Some(_) => {
                self.check_can_change(oid)?;
                let gen_n = self.new_gen;
                let nbytes = self.nbytes_of(len);
                self.remove_file_data(oid);
                self.put_file_data(oid, len, data)?;
                let items = self.items_mut(self.tree);
                if let Ok(i) = items.binary_search_by(|(kk, _)| kk.cmp(&k(oid, T_INODE_ITEM, 0))) {
                    let d = &mut items[i].1;
                    if d.len() >= inode::LEN {
                        inode::set64(d, inode::GENERATION, gen_n);
                        inode::set64(d, inode::TRANSID, gen_n);
                        inode::set64(d, inode::SIZE, len);
                        inode::set64(d, inode::NBYTES, nbytes);
                    }
                }
                self.mark(self.tree);
            }
            None => {
                self.check_can_add(parent)?;
                let new_oid = self.next_oid()?;
                let nbytes = self.nbytes_of(len);
                let inode = self.make_inode_item(len, 0o100644, 1, nbytes);
                self.tree_insert(self.tree, k(new_oid, T_INODE_ITEM, 0), inode);
                self.put_file_data(new_oid, len, data)?;
                self.add_dir_entry(parent, &name, (new_oid, T_INODE_ITEM, 0), FT_REG_FILE)?;
            }
        }
        Ok(())
    }

    /// Creates a directory (parents are created on demand).
    pub(in super::super::super) fn make_dir(&mut self, path: &str) -> Result<()> {
        let comps = split_checked(path)?;
        if comps.is_empty() {
            return Err(FsError::WriteRefused("cannot create the root path".into()));
        }
        self.select_tree(FS_TREE)?;
        let mut cur = FIRST_FREE_OBJECTID;
        for (i, c) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            if let Some((loc, _)) = self.find_child(cur, c)? {
                if last {
                    return Err(FsError::WriteRefused(format!("'{}' already exists", c)));
                }
                cur = self.enter(loc)?;
            } else {
                self.check_not_read_only(self.tree)?;
                self.check_can_add(cur)?;
                let oid = self.next_oid()?;
                let inode = self.make_inode_item(0, 0o040755, 1, 0);
                self.tree_insert(self.tree, k(oid, T_INODE_ITEM, 0), inode);
                self.add_dir_entry(cur, c, (oid, T_INODE_ITEM, 0), FT_DIR)?;
                cur = oid;
            }
        }
        Ok(())
    }

    /// A random-looking 16-byte id: SHA-256 of the clock, the generation and
    /// the number of trees, cut to 16 bytes (version 4, variant 1 bits).
    pub(super) fn fresh_uuid(&self) -> [u8; 16] {
        use sha2::Digest;
        let (secs, nanos) = crate::fs_core::now();
        let now = secs as u128 * 1_000_000_000 + u128::from(nanos);
        let mut h = sha2::Sha256::new();
        h.update(now.to_le_bytes());
        h.update(self.new_gen.to_le_bytes());
        h.update((self.trees.len() as u64).to_le_bytes());
        h.update(self.fsid);
        h.update(std::process::id().to_le_bytes());
        let d = h.finalize();
        let mut u = [0u8; 16];
        u.copy_from_slice(&d[..16]);
        u[6] = (u[6] & 0x0F) | 0x40;
        u[8] = (u[8] & 0x3F) | 0x80;
        u
    }

    /// Registers (or forgets) a subvolume under its uuid in the UUID tree,
    /// when the volume has one (UUID_KEY_SUBVOL: key = the two halves of the
    /// uuid, value = the list of subvolume ids that carry it).
    pub(super) fn uuid_tree_update(&mut self, uuid: [u8; 16], id: u64, add: bool) -> Result<()> {
        const UUID_KEY_SUBVOL: u8 = 251;
        if uuid == [0u8; 16] || root_of(self.items(ROOT_TREE), UUID_TREE).is_err() {
            return Ok(());
        }
        let back = self.tree;
        self.select_tree(UUID_TREE)?;
        let key = k(get64(&uuid, 0), UUID_KEY_SUBVOL, get64(&uuid, 8));
        let items = self.items_mut(UUID_TREE);
        let at = items.binary_search_by(|(kk, _)| kk.cmp(&key));
        let mut ids: Vec<u64> = match at {
            Ok(i) => items[i].1.chunks_exact(8).map(|c| get64(c, 0)).collect(),
            Err(_) => Vec::new(),
        };
        if add {
            if !ids.contains(&id) {
                ids.push(id);
            }
        } else {
            ids.retain(|&x| x != id);
        }
        let mut val = Vec::new();
        for x in &ids {
            put64(&mut val, *x);
        }
        if at.is_ok() {
            self.tree_remove(UUID_TREE, key);
        }
        if !ids.is_empty() {
            self.tree_insert(UUID_TREE, key, val);
        }
        self.mark(UUID_TREE);
        self.tree = back;
        Ok(())
    }

    /// Creates an empty subvolume called as the last component of `path`
    /// inside an existing folder (of the main tree or of another subvolume).
    pub(in super::super::super) fn make_subvolume(&mut self, path: &str) -> Result<()> {
        let comps = split_checked(path)?;
        let Some((name, above)) = comps.split_last() else {
            return Err(FsError::WriteRefused("cannot create the root path".into()));
        };
        let parent = self.resolve_dir(&format!("/{}", above.join("/")))?;
        let ptree = self.tree;
        self.check_not_read_only(ptree)?;
        if self.find_child(parent, name)?.is_some() {
            return Err(FsError::WriteRefused(format!("'{}' already exists", name)));
        }
        self.check_can_add(parent)?;
        let gen_n = self.new_gen;
        let node = self.fs.node_size as u64;
        let id = self
            .items(ROOT_TREE)
            .iter()
            .filter(|(kk, _)| {
                kk.1 == KEY_ROOT_ITEM && (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&kk.0)
            })
            .map(|(kk, _)| kk.0 + 1)
            .max()
            .unwrap_or(FIRST_FREE_OBJECTID)
            .max(FIRST_FREE_OBJECTID);
        if id > LAST_FREE_OBJECTID {
            return Err(FsError::Corrupt("btrfs: no subvolume id is left".into()));
        }

        // the new tree: its root folder, which is its own parent ("..")
        let root_dir = self.make_inode_item(0, 0o040755, 1, 0);
        let up = self.make_inode_ref(0, b"..");
        let tree: Items = vec![
            (k(FIRST_FREE_OBJECTID, T_INODE_ITEM, 0), root_dir),
            (k(FIRST_FREE_OBJECTID, T_INODE_REF, FIRST_FREE_OBJECTID), up),
        ];
        self.trees.insert(id, tree);
        self.old.insert(id, Vec::new());
        self.changed.insert(id);

        // its root item (the root block's address is set when it is written)
        let mut item = self.make_inode_item(3, 0o040755, 1, node);
        item.resize(439, 0);
        item[at::GENERATION..at::GENERATION + 8].copy_from_slice(&gen_n.to_le_bytes());
        item[at::DIRID..at::DIRID + 8].copy_from_slice(&FIRST_FREE_OBJECTID.to_le_bytes());
        item[at::BYTES_USED..at::BYTES_USED + 8].copy_from_slice(&node.to_le_bytes());
        item[at::REFS..at::REFS + 4].copy_from_slice(&1u32.to_le_bytes());
        item[at::GENERATION_V2..at::UUID].copy_from_slice(&gen_n.to_le_bytes());
        let uuid = self.fresh_uuid();
        item[at::UUID..at::UUID + 16].copy_from_slice(&uuid);
        item[at::CTRANSID..at::OTRANSID].copy_from_slice(&gen_n.to_le_bytes());
        item[at::OTRANSID..at::OTRANSID + 8].copy_from_slice(&gen_n.to_le_bytes());
        let now = now_secs();
        item[at::OTIME..at::OTIME + 8].copy_from_slice(&now.to_le_bytes());
        self.tree_insert(ROOT_TREE, k(id, KEY_ROOT_ITEM, 0), item);
        self.uuid_tree_update(uuid, id, true)?;

        // the name in the parent folder, and the links between the roots
        let index = self.next_dir_index(parent)?;
        self.tree = ptree;
        self.add_dir_entry(parent, name, (id, KEY_ROOT_ITEM, u64::MAX), FT_DIR)?;
        let mut link = Vec::new();
        put64(&mut link, parent);
        put64(&mut link, index);
        put16(&mut link, name.len() as u16);
        link.extend_from_slice(name.as_bytes());
        self.tree_insert(ROOT_TREE, k(ptree, KEY_ROOT_REF, id), link.clone());
        self.tree_insert(ROOT_TREE, k(id, T_ROOT_BACKREF, ptree), link);
        self.mark(ROOT_TREE);
        Ok(())
    }

    /// Deletes a subvolume or snapshot (with everything in it) that the
    /// folder `parent` holds under `name`. What other trees still share
    /// (snapshots) stays for them.
    pub(super) fn delete_subvolume(
        &mut self,
        parent: u64,
        name: &str,
        id: u64,
        recursive: bool,
    ) -> Result<()> {
        if !recursive {
            return Err(FsError::WriteRefused(
                "a subvolume is deleted with everything in it; use recursive deletion".into(),
            ));
        }
        let ptree = self.tree;
        self.check_not_read_only(ptree)?;
        if id == FS_TREE || !(FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id) {
            return Err(FsError::WriteRefused(
                "this subvolume cannot be deleted".into(),
            ));
        }
        // the default subvolume is what the volume mounts
        let default = self
            .items(ROOT_TREE)
            .iter()
            .filter(|(kk, _)| kk.0 == ROOT_TREE_DIR && kk.1 == T_DIR_ITEM)
            .find_map(|(_, d)| super::super::default_target(d));
        if default == Some(id) {
            return Err(FsError::WriteRefused(
                "this is the default subvolume of the volume".into(),
            ));
        }
        let uuid: [u8; 16] = self
            .items(ROOT_TREE)
            .iter()
            .find(|(kk, d)| kk.0 == id && kk.1 == KEY_ROOT_ITEM && d.len() >= 263)
            .map_or([0; 16], |(_, d)| d[at::UUID..at::UUID + 16].try_into().unwrap());
        self.select_tree(id)?;
        let nested = self.trees[&id]
            .iter()
            .any(|(kk, d)| kk.1 == T_DIR_INDEX && d.len() >= 17 && d[8] == KEY_ROOT_ITEM);
        if nested {
            self.tree = ptree;
            return Err(FsError::WriteRefused(
                "the subvolume holds other subvolumes; delete those first".into(),
            ));
        }
        let old = self.old.remove(&id).unwrap_or_default();
        let root = self
            .old_roots
            .remove(&id)
            .ok_or_else(|| FsError::Corrupt(format!("root block of subvolume {id} unknown")))?;
        self.release(
            &old,
            &std::collections::HashSet::new(),
            root,
            BackRef::Tree(id),
        )?;
        self.apply_refs()?;
        self.trees.remove(&id);
        self.changed.remove(&id);
        self.tree = ptree;
        // its root item(s) and the links
        let keys: Vec<Key> = self
            .items(ROOT_TREE)
            .iter()
            .filter(|(kk, _)| {
                (kk.0 == id && (kk.1 == KEY_ROOT_ITEM || kk.1 == T_ROOT_BACKREF))
                    || (kk.0 == ptree && kk.1 == KEY_ROOT_REF && kk.2 == id)
            })
            .map(|(kk, _)| *kk)
            .collect();
        for key in keys {
            self.tree_remove(ROOT_TREE, key);
        }
        self.mark(ROOT_TREE);
        self.uuid_tree_update(uuid, id, false)?;
        self.tree = ptree;
        self.remove_dir_entry(parent, name, id)?;
        Ok(())
    }

    /// Deletes a file or a directory tree.
    pub(in super::super::super) fn delete(&mut self, path: &str, recursive: bool) -> Result<()> {
        let (parent, name, oid, loc) = self.resolve_parts(path)?;
        if loc.1 == KEY_ROOT_ITEM {
            return self.delete_subvolume(parent, &name, oid, recursive);
        }
        self.delete_oid(parent, &name, oid, recursive)
    }

    pub(in super::super::super) fn delete_oid(
        &mut self,
        parent: u64,
        name: &str,
        oid: u64,
        recursive: bool,
    ) -> Result<()> {
        self.delete_oid_in(parent, name, oid, recursive, &mut Vec::new())
    }

    /// `open` holds the folders being emptied above this one: a folder that
    /// lists one of them (a loop in a damaged volume) is refused instead of
    /// being followed for ever.
    pub(super) fn delete_oid_in(
        &mut self,
        parent: u64,
        name: &str,
        oid: u64,
        recursive: bool,
        open: &mut Vec<u64>,
    ) -> Result<()> {
        self.check_can_remove(parent, oid)?;
        let mode = self
            .inode_mode(oid)
            .ok_or_else(|| FsError::NotFound(format!("inode {}", oid)))?;
        if mode & 0xF000 == 0x4000 {
            let children = self.children(oid);
            if !children.is_empty() {
                if !recursive {
                    return Err(FsError::WriteRefused(
                        crate::refusal::NEEDS_RECURSION.into(),
                    ));
                }
                if open.contains(&oid) {
                    return Err(FsError::Corrupt("a folder holds itself".into()));
                }
                // The deletion recurses: a bound keeps the stack safe.
                if open.len() >= 1024 {
                    return Err(FsError::WriteRefused("folders nested too deep to delete at once; delete the inner ones first".into()));
                }
                open.push(oid);
                for (cname, cloc, _) in children {
                    if cloc.1 == KEY_ROOT_ITEM {
                        return Err(FsError::Unsupported(
                            "a folder holds a subvolume: delete the subvolume first".into(),
                        ));
                    }
                    self.delete_oid_in(oid, &cname, cloc.0, true, open)?;
                }
                open.pop();
            }
            self.remove_dir_entry(parent, name, oid)?;
            self.remove_inode_items(oid);
        } else {
            let links = self.inode_links(oid);
            if links > 1 {
                // another name remains: the data stays
                self.remove_dir_entry(parent, name, oid)?;
                let items = self.items_mut(self.tree);
                if let Ok(i) = items.binary_search_by(|(kk, _)| kk.cmp(&k(oid, T_INODE_ITEM, 0))) {
                    inode::set32(&mut items[i].1, inode::NLINK, links - 1);
                }
                self.mark(self.tree);
            } else {
                self.remove_dir_entry(parent, name, oid)?;
                self.remove_file_data(oid);
                self.remove_inode_items(oid);
            }
        }
        Ok(())
    }

    /// Removes INODE_ITEM, remaining refs and XATTR items of an inode.
    pub(super) fn remove_inode_items(&mut self, oid: u64) {
        let keys: Vec<Key> = self
            .fs_items()
            .iter()
            .filter(|(kk, _)| {
                kk.0 == oid
                    && (kk.1 == T_INODE_ITEM
                        || kk.1 == T_INODE_REF
                        || kk.1 == T_INODE_EXTREF
                        || kk.1 == T_XATTR_ITEM
                        || kk.1 == T_EXTENT_DATA)
            })
            .map(|(kk, _)| *kk)
            .collect();
        for kk in keys {
            self.tree_remove(self.tree, kk);
        }
        self.mark(self.tree);
    }
}
