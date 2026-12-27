//! Renaming, links, permissions, owners, protection marks and extended
//! attributes on btrfs.

use crate::fs_btrfs::inode;
use super::*;
use crate::fs_btrfs::{DIR_NAME_HEAD, DiskKey, Node};
use crate::fs_btrfs::{FT_SYMLINK, FT_XATTR, file_type};

const T_XATTR: u8 = super::super::layout::KEY_XATTR_ITEM;

fn refuse(text: &str) -> FsError {
    FsError::WriteRefused(text.into())
}

fn check_name(name: &str) -> Result<()> {
    if name.len() > MAX_NAME {
        return Err(refuse("name too long"));
    }
    if name.contains('\0') {
        return Err(refuse("a name cannot hold a NUL character"));
    }
    Ok(())
}

/// Splits a path into its folder and last name.
fn parent_of(path: &str) -> Result<(String, String)> {
    let mut comps = crate::fs_core::split_path(path)?;
    let name = comps
        .pop()
        .ok_or_else(|| refuse("cannot operate on the root path"))?;
    check_name(&name)?;
    Ok((comps.join("/"), name))
}

fn check_attribute(name: &str) -> Result<()> {
    if matches!(name, "system.posix_acl_access" | "system.posix_acl_default") {
        return Ok(());
    }
    let known = ["user.", "trusted.", "security."]
        .iter()
        .any(|p| name.len() > p.len() && name.starts_with(p));
    if name.contains('\0') {
        return Err(refuse("a name cannot hold a NUL character"));
    }
    if !known || name.len() > MAX_NAME {
        return Err(refuse(
            "only user., trusted., security. and POSIX ACL attributes can be changed",
        ));
    }
    Ok(())
}

/// (name, value) of each entry of an attribute item.
fn parse_attributes(data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    crate::fs_btrfs::dir_items(data).map(|e| (e.name.to_vec(), e.data.to_vec())).collect()
}

impl Txn<'_> {
    fn inode_data(&self, oid: u64) -> Result<Vec<u8>> {
        match self.fs_item(k(oid, T_INODE_ITEM, 0)) {
            Some(d) if d.len() >= inode::LEN => Ok(d),
            Some(_) => Err(FsError::Corrupt(format!("inode item {} is shorter than {} bytes", oid, inode::LEN))),
            None => Err(FsError::NotFound(format!("inode {}", oid))),
        }
    }

    /// Changes the inode item, stamping the change time.
    fn change_inode(&mut self, oid: u64, change: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        let mut d = self.inode_data(oid)?;
        change(&mut d);
        let now = now_secs();
        inode::set64(&mut d, inode::TRANSID, self.new_gen);
        inode::set64(&mut d, inode::CTIME, now);
        inode::set32(&mut d, inode::CTIME + 8, 0);
        self.tree_insert(self.tree, k(oid, T_INODE_ITEM, 0), d);
        self.mark(self.tree);
        Ok(())
    }

    /// The inode a path names; the root of the volume and of a subvolume
    /// are included.
    fn inode_at(&mut self, path: &str) -> Result<u64> {
        if crate::fs_core::split_path(path)?.is_empty() {
            self.select_tree(FS_TREE)?;
            return Ok(FIRST_FREE_OBJECTID);
        }
        let (_, _, _, loc) = self.resolve_parts(path)?;
        self.enter(loc)
    }

    /// The folder where `path` is to be created; the name must be free.
    fn new_place(&mut self, path: &str) -> Result<(u64, String)> {
        let (folder, name) = parent_of(path)?;
        let dir = self.resolve_dir(&folder)?;
        self.check_not_read_only(self.tree)?;
        if self.find_child(dir, &name)?.is_some() {
            return Err(FsError::WriteRefused(format!("'{}' already exists", name)));
        }
        self.check_can_add(dir)?;
        Ok((dir, name))
    }

    /// What both renames demand of the name being moved: where it is, and
    /// that it may leave. Gives its folder, name, inode and location.
    fn rename_source(&mut self, from: &str, to: &str) -> Result<(u64, String, u64, Key)> {
        let source = crate::fs_core::split_path(from)?;
        let target = crate::fs_core::split_path(to)?;
        if target.len() > source.len() && target[..source.len()] == source[..] {
            return Err(refuse("a folder cannot be moved into itself"));
        }
        let (old_dir, old_name, oid, loc) = self.resolve_parts(from)?;
        if loc.1 != T_INODE_ITEM {
            return Err(refuse("subvolumes cannot be renamed or linked"));
        }
        self.check_can_remove(old_dir, oid)?;
        Ok((old_dir, old_name, oid, loc))
    }

    pub(super) fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let (old_dir, old_name, oid, loc) = self.rename_source(from, to)?;
        let tree = self.tree;
        let (new_dir, new_name) = self.new_place(to)?;
        if self.tree != tree {
            return Err(refuse("files cannot be moved between subvolumes"));
        }
        let ftype = file_type(get32(&self.inode_data(oid)?, inode::MODE));
        self.remove_dir_entry(old_dir, &old_name, oid)?;
        self.add_dir_entry(new_dir, &new_name, loc, ftype)?;
        self.change_inode(oid, |_| {})
    }

    /// `rename` that first removes a file or link at `to`, inside the same
    /// transaction. An empty folder may replace an empty folder.
    pub(super) fn rename_over(&mut self, from: &str, to: &str) -> Result<()> {
        let (_, _, oid, _) = self.rename_source(from, to)?;
        let tree = self.tree;
        let (folder, name) = parent_of(to)?;
        let new_dir = self.resolve_dir(&folder)?;
        if self.tree != tree {
            return Err(refuse("files cannot be moved between subvolumes"));
        }
        if let Some((dst_loc, _)) = self.find_child(new_dir, &name)? {
            if dst_loc.1 != T_INODE_ITEM {
                return Err(refuse("a subvolume cannot be replaced"));
            }
            let dst = dst_loc.0;
            if dst == oid {
                return Ok(());
            }
            self.check_can_remove(new_dir, dst)?;
            let src_dir = get32(&self.inode_data(oid)?, inode::MODE) & 0xF000 == 0x4000;
            let dst_dir = get32(&self.inode_data(dst)?, inode::MODE) & 0xF000 == 0x4000;
            if let Some(why) = crate::refusal::kinds_clash(src_dir, dst_dir) {
                return Err(refuse(why));
            }
            if dst_dir && !self.children(dst).is_empty() {
                return Err(refuse(crate::refusal::FOLDER_OVER_FULL));
            }
            self.delete_oid(new_dir, &name, dst, false)?;
        }
        self.rename(from, to)
    }

    pub(super) fn hard_link(&mut self, existing: &str, new: &str) -> Result<()> {
        let (_, _, oid, loc) = self.resolve_parts(existing)?;
        if loc.1 != T_INODE_ITEM {
            return Err(refuse("subvolumes cannot be renamed or linked"));
        }
        let tree = self.tree;
        let mode = get32(&self.inode_data(oid)?, inode::MODE);
        if mode & 0xF000 == 0x4000 {
            return Err(refuse("folders cannot be hard linked"));
        }
        self.check_can_change(oid)?;
        let (dir, name) = self.new_place(new)?;
        if self.tree != tree {
            return Err(refuse("files cannot be moved between subvolumes"));
        }
        // All the names an inode has in one folder share an item, which has
        // to fit in a leaf.
        let names = self
            .fs_item(k(oid, T_INODE_REF, dir))
            .map_or(0, |d| d.len());
        if names + 10 + name.len() > self.fs.node_size as usize / 2 {
            return Err(refuse("too many links to the file"));
        }
        if self.fs_item(k(oid, T_INODE_ITEM, 0)).is_some_and(|d| d.len() >= inode::LEN && get32(&d, inode::NLINK) == u32::MAX) {
            return Err(refuse("too many links to the file"));
        }
        self.add_dir_entry(dir, &name, loc, file_type(mode))?;
        self.change_inode(oid, |d| {
            let links = get32(d, inode::NLINK).saturating_add(1);
            inode::set32(d, inode::NLINK, links);
        })
    }

    pub(super) fn symlink(&mut self, path: &str, to: &str) -> Result<()> {
        let text = to.as_bytes();
        if text.is_empty() || text.len() >= self.inline_max || text.contains(&0) {
            return Err(refuse("invalid link target"));
        }
        let (dir, name) = self.new_place(path)?;
        let oid = self.next_oid()?;
        let len = text.len() as u64;
        let inode = self.make_inode_item(len, 0o120777, 1, len);
        self.tree_insert(self.tree, k(oid, T_INODE_ITEM, 0), inode);
        let mut d = Vec::with_capacity(21 + text.len());
        put64(&mut d, self.new_gen);
        put64(&mut d, len);
        d.extend_from_slice(&[0; 5]); // no compression or encryption, inline
        d.extend_from_slice(text);
        self.tree_insert(self.tree, k(oid, T_EXTENT_DATA, 0), d);
        self.add_dir_entry(dir, &name, (oid, T_INODE_ITEM, 0), FT_SYMLINK)?;
        Ok(())
    }

    pub(super) fn set_permissions(&mut self, path: &str, mode: u16) -> Result<()> {
        let oid = self.inode_at(path)?;
        self.check_can_change(oid)?;
        self.change_inode(oid, |d| {
            let new = (get32(d, inode::MODE) & !0o7777) | u32::from(mode & 0o7777);
            inode::set32(d, inode::MODE, new);
        })
    }

    pub(super) fn set_owner(&mut self, path: &str, uid: u32, gid: u32) -> Result<()> {
        let oid = self.inode_at(path)?;
        self.check_can_change(oid)?;
        self.change_inode(oid, |d| {
            inode::set32(d, inode::UID, uid);
            inode::set32(d, inode::GID, gid);
        })
    }

    pub(super) fn set_protection(
        &mut self,
        path: &str,
        immutable: bool,
        append: bool,
    ) -> Result<()> {
        let oid = self.inode_at(path)?;
        self.change_inode(oid, |d| {
            let mut flags = get64(d, inode::FLAGS) & !(INODE_IMMUTABLE | INODE_APPEND);
            if immutable {
                flags |= INODE_IMMUTABLE;
            }
            if append {
                flags |= INODE_APPEND;
            }
            inode::set64(d, inode::FLAGS, flags);
        })
    }

    /// Sets an extended attribute, or removes it with `value` None.
    pub(super) fn set_attribute(
        &mut self,
        path: &str,
        name: &str,
        value: Option<&[u8]>,
    ) -> Result<()> {
        check_attribute(name)?;
        // btrfs keeps the ACL in the Linux xattr format itself.
        if name.starts_with("system.posix_acl_")
            && let Some(v) = value {
                crate::fs_acl::from_xattr(v)?;
            }
        let oid = self.inode_at(path)?;
        self.check_can_change(oid)?;
        let key = k(oid, T_XATTR, u64::from(name_hash(name.as_bytes())));
        let before = self.fs_item(key);
        let existed = before
            .as_deref()
            .is_some_and(|d| parse_attributes(d).iter().any(|a| a.0 == name.as_bytes()));
        if value.is_none() && !existed {
            return Err(FsError::NotFound(name.to_string()));
        }
        if existed {
            self.drop_name(key, DIR_NAME_HEAD.0, DIR_NAME_HEAD.1, name.as_bytes());
        }
        if let Some(value) = value {
            let mut d = self.fs_item(key).unwrap_or_default();
            let room = self.fs.node_size as usize - HEADER_SIZE - LEAF_ITEM_SIZE;
            if d.len() + 30 + name.len() + value.len() > room {
                return Err(refuse("the extended attributes do not fit in one block"));
            }
            d.extend_from_slice(&[0u8; 17]); // no location
            put64(&mut d, self.new_gen);
            put16(&mut d, value.len() as u16);
            put16(&mut d, name.len() as u16);
            d.push(FT_XATTR);
            d.extend_from_slice(name.as_bytes());
            d.extend_from_slice(value);
            self.tree_insert(self.tree, key, d);
        }
        self.change_inode(oid, |_| {})
    }
}

impl BtrfsFs {
    /// Runs one change as a transaction.
    fn change(&mut self, run: impl FnOnce(&mut Txn<'_>) -> Result<()>) -> Result<()> {
        self.transact(0, run)
    }

    forward! { change;
        /// Renames or moves within a subvolume. Never replaces anything.
        pub fn rename(from: &str, to: &str) = rename;
        /// Like `rename`, but replaces a file or link at the destination, in the
        /// same transaction.
        pub fn rename_over(from: &str, to: &str) = rename_over;
        /// Gives an existing file another name.
        pub fn hard_link(existing: &str, new: &str) = hard_link;
        /// Creates a symbolic link at `path` pointing to `to`.
        pub fn symlink(path: &str, to: &str) = symlink;
        pub fn set_permissions(path: &str, mode: u16) = set_permissions;
        pub fn set_owner(path: &str, uid: u32, gid: u32) = set_owner;
        /// Sets the immutable and append-only marks.
        pub fn set_protection(path: &str, immutable: bool, append: bool) = set_protection;
    }

    pub fn set_attribute(&mut self, path: &str, name: &str, value: Option<&[u8]>) -> Result<()> {
        let mode = crate::fs_core::FileSystem::lookup(self, path)?.mode;
        crate::fs_acl::set_attribute_with_acl(self, path, name, value, mode)
    }

    fn items_of(&self, node: Node, typ: u8) -> Result<Vec<(DiskKey, Vec<u8>)>> {
        let (root, level) = self.tree_root(node.tree)?;
        self.items_range(root, level, node.ino, node.ino + 1, |kk| {
            kk.objectid == node.ino && kk.typ == typ
        })
    }

    fn inode_raw(&self, path: &str) -> Result<Vec<u8>> {
        let (node, _) = self.resolve(path)?;
        self.items_of(node, T_INODE_ITEM)?
            .into_iter()
            .map(|(_, d)| d)
            .find(|d| d.len() >= inode::LEN)
            .ok_or_else(|| FsError::NotFound(path.to_string()))
    }

    /// (permission bits, owner, group).
    pub fn ownership(&self, path: &str) -> Result<(u16, u32, u32)> {
        let d = self.inode_raw(path)?;
        Ok((
            (get32(&d, inode::MODE) & 0o7777) as u16,
            get32(&d, inode::UID),
            get32(&d, inode::GID),
        ))
    }

    /// (immutable, append-only).
    pub fn protection(&self, path: &str) -> Result<(bool, bool)> {
        let flags = get64(&self.inode_raw(path)?, inode::FLAGS);
        Ok((flags & INODE_IMMUTABLE != 0, flags & INODE_APPEND != 0))
    }

    /// Extended attributes, sorted by name.
    pub fn attributes(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let (node, _) = self.resolve(path)?;
        let mut out: Vec<(String, Vec<u8>)> = self
            .items_of(node, T_XATTR)?
            .iter()
            .flat_map(|(_, d)| parse_attributes(d))
            .map(|(n, v)| (String::from_utf8_lossy(&n).into_owned(), v))
            .collect();
        out.sort();
        Ok(out)
    }
}

impl crate::fs_acl::AclSink for BtrfsFs {
    fn chmod(&mut self, path: &str, mode: u16) -> Result<()> {
        self.set_permissions(path, mode)
    }

    forward! { change;
        fn store(path: &str, name: &str, value: Option<&[u8]>) = set_attribute;
    }
}
