//! On-disk numbers of btrfs that more than one part of the engine needs
//! (the writer, the metadata operations and the deleted file search), so
//! each is written down once.

pub(crate) const KEY_INODE_REF: u8 = 12;
pub(crate) const KEY_INODE_EXTREF: u8 = 13;
pub(crate) const KEY_XATTR_ITEM: u8 = 24;
pub(crate) const KEY_DIR_ITEM: u8 = 84;
pub(crate) const KEY_EXTENT_ITEM: u8 = 168;
pub(crate) const KEY_METADATA_ITEM: u8 = 169;
pub(crate) const EXTENT_TREE_OBJECTID: u64 = 2;

/// Block group flag: the group holds tree blocks.
pub(crate) const BG_METADATA: u64 = 1 << 2;

// Tree block header (`btrfs_header`): field offsets and size.
pub(crate) const H_FSID: usize = 32;
pub(crate) const H_BYTENR: usize = 48;
pub(crate) const H_FLAGS: usize = 56;
pub(crate) const H_CHUNK_TREE_UUID: usize = 64;
pub(crate) const H_GENERATION: usize = 80;
pub(crate) const H_OWNER: usize = 88;
pub(crate) const H_NRITEMS: usize = 96;
pub(crate) const H_LEVEL: usize = 100;
pub(crate) const HEADER_SIZE: usize = 101;
