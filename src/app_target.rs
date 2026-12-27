//! The engine of the open volume, whichever it is.

use super::*;

/// Which filesystem engine is currently open.
pub enum Target {
    /// ext2/3/4 volume (reader and writer).
    Ext4(Box<Ext4Fs>),
    /// btrfs volume (reader and writer).
    Btrfs(Box<BtrfsFs>),
    /// XFS, F2FS, HFS+, UFS, APFS or ZFS volume (see `fs_engine`).
    Other(Box<dyn Engine>),
    /// The engine is lent to a running `Task`; only what it was is known.
    Away(Box<Away>),
}

/// A change of folder.
#[derive(Clone, Copy)]
pub enum Step {
    /// Into the folder on this row of the list.
    Open(usize),
    /// To the folder above.
    Up,
    /// To this depth of the breadcrumb (0 = root).
    Depth(usize),
}

/// What stays on screen while the engine is lent out.
pub struct Away {
    pub(super) info: FsInfo,
    pub(super) writable: bool,
    pub(super) kind: &'static str,
    /// What the user must unlock before the volume can be read (LUKS).
    pub(super) locked: Vec<crate::fs_core::LockedPart>,
}

impl FileSystem for Away {
    fn info(&self) -> FsInfo {
        self.info.clone()
    }
    fn lookup(&self, path: &str) -> FsResult<Entry> {
        Err(FsError::NotFound(path.to_string()))
    }
    fn list(&self, path: &str) -> FsResult<Vec<Entry>> {
        Err(FsError::NotFound(path.to_string()))
    }
    fn read_file(&self, path: &str, _offset: u64, _buf: &mut [u8]) -> FsResult<usize> {
        Err(FsError::NotFound(path.to_string()))
    }
    fn read_file_all(&self, path: &str, _limit: u64) -> FsResult<Vec<u8>> {
        Err(FsError::NotFound(path.to_string()))
    }
}

impl Target {
    /// Owner, mode, marks and attributes of the entry at `path`.
    pub fn metadata_at(&self, path: &str) -> Option<Metadata> {
        macro_rules! metadata {
            ($f:ident) => {{
                let (mode, uid, gid) = $f.ownership(path)?;
                let (immutable, append) = $f.protection(path)?;
                Metadata {
                    mode,
                    uid,
                    gid,
                    immutable,
                    append,
                    attributes: $f.attributes(path)?,
                    caps: $f.property_caps(),
                }
            }};
        }
        let read = || -> FsResult<Metadata> {
            Ok(match self {
                Target::Ext4(f) => metadata!(f),
                Target::Btrfs(f) => metadata!(f),
                Target::Other(f) => metadata!(f),
                Target::Away(_) => return Err(FsError::NotFound(path.to_string())),
            })
        };
        read().ok()
    }

    /// The folders inside `path`, by name (the folder chooser); `None` when
    /// there is no such folder.
    pub fn folders_in(&self, path: &str) -> Option<Vec<String>> {
        let list = self.as_fs().list(path).ok()?;
        let mut names: Vec<String> =
            list.into_iter().filter(|e| e.is_dir && !e.is_symlink).map(|e| e.name).collect();
        names.sort_by_key(|n| n.to_lowercase());
        Some(names)
    }

    /// The names of users and groups the volume knows (`/etc/passwd` and
    /// `/etc/group`), empty when it has none.
    pub fn id_names(&self) -> (IdList, IdList) {
        let read = |path: &str| {
            self.as_fs()
                .read_file_all(path, 1 << 20)
                .ok()
                .map(|b| crate::perm::parse_ids(&String::from_utf8_lossy(&b)))
                .unwrap_or_default()
        };
        (read("/etc/passwd"), read("/etc/group"))
    }

    /// Read interface (both engines implement `FileSystem`).
    pub fn as_fs(&self) -> &dyn FileSystem {
        match self {
            Target::Ext4(f) => f.as_ref(),
            Target::Btrfs(f) => f.as_ref(),
            Target::Other(f) => f.as_ref(),
            Target::Away(a) => a.as_ref(),
        }
    }

    /// Volume metadata for the info panel.
    pub fn info(&self) -> FsInfo {
        match self {
            Target::Ext4(f) => f.info(),
            Target::Btrfs(f) => f.info(),
            Target::Other(f) => f.info(),
            Target::Away(a) => a.info.clone(),
        }
    }

    /// Every reason the volume cannot be written (empty when it can).
    pub fn write_blockers(&self) -> Vec<WriteBlock> {
        match self {
            Target::Ext4(f) => f.write_blockers(),
            Target::Btrfs(f) => f.write_blockers(),
            Target::Other(f) => f.write_blockers(),
            Target::Away(_) => Vec::new(),
        }
    }

    /// Whether the engine accepts writes.
    pub fn writable(&self) -> bool {
        match self {
            Target::Ext4(f) => f.writable(),
            Target::Btrfs(f) => f.writable(),
            Target::Other(f) => f.writable(),
            Target::Away(a) => a.writable,
        }
    }

    /// The encrypted parts that are still locked.
    pub fn locked(&self) -> Vec<crate::fs_core::LockedPart> {
        match self {
            Target::Ext4(f) => FileSystem::locked(f.as_ref()),
            Target::Btrfs(f) => FileSystem::locked(f.as_ref()),
            Target::Other(f) => FileSystem::locked(f.as_ref()),
            Target::Away(a) => a.locked.clone(),
        }
    }

    /// Unlocks one part with the secret the user typed.
    pub fn unlock(&mut self, part: &str, secret: &str) -> FsResult<()> {
        match self {
            Target::Ext4(f) => FileSystem::unlock(f.as_mut(), part, secret),
            Target::Btrfs(f) => FileSystem::unlock(f.as_mut(), part, secret),
            Target::Other(f) => FileSystem::unlock(f.as_mut(), part, secret),
            Target::Away(_) => Err(FsError::NotFound(part.to_string())),
        }
    }

    /// Engine name shown in the status bar.
    pub fn kind(&self) -> &'static str {
        match self {
            Target::Ext4(f) => f.kind_name(),
            Target::Btrfs(_) => "btrfs",
            Target::Other(f) => f.kind_name(),
            Target::Away(a) => a.kind,
        }
    }
}

impl FileSystem for Target {
    fn info(&self) -> FsInfo {
        self.as_fs().info()
    }
    fn lookup(&self, path: &str) -> FsResult<Entry> {
        self.as_fs().lookup(path)
    }
    fn list(&self, path: &str) -> FsResult<Vec<Entry>> {
        self.as_fs().list(path)
    }
    fn read_file(&self, path: &str, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
        self.as_fs().read_file(path, offset, buf)
    }
    fn read_file_all(&self, path: &str, limit: u64) -> FsResult<Vec<u8>> {
        self.as_fs().read_file_all(path, limit)
    }
}
