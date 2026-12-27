//! btrfs write engine — offline COW transaction.
//!
//! A transaction loads the five mutable trees (root, extent, fs, csum, free
//! space) into memory, applies item-level changes, and re-serializes every
//! changed tree with copy-on-write semantics: new nodes are allocated from
//! the free space model, both DUP stripe copies are written, the extent tree,
//! block-group counters, checksum tree and free space tree are kept
//! consistent, and the superblock is written last so that an interrupted
//! commit leaves the previous generation intact.
//!
//! Build order (bottom-up to avoid circular dependencies):
//! 1. old nodes of every changed tree are released (pinned until the commit);
//! 2. fs tree and checksum tree are planned and their nodes allocated;
//! 3. root tree nodes are planned (layout is value-independent) and allocated;
//! 4. (and 5.) the extent tree and the free space tree describe their own
//!    blocks: their nodes are allocated, the need is counted on the result,
//!    and the allocation is redone until both counts agree;
//! 6. block group usage counters are recomputed from the final model;
//! 7. the extent tree is built (self items rewritten once with the real
//!    levels/first keys, then rebuilt — sizes are unchanged so the layout is
//!    identical);
//! 8. root items are updated and the root tree is built and written;
//! 9. data blocks, all new nodes and finally the superblock hit the disk.
//!
//! On-disk formats were verified against images produced by mkfs.btrfs and
//! btrfs-convert 6.14 and are validated by `btrfs check` in CI.

use crate::fs_btrfs::{DIR_NAME_HEAD, INODE_REF_HEAD, inode, root_at as at};
use super::crc32c::{crc32c, name_hash};
use super::data::Csum;
use super::volume::{
    BG_DUP, BG_PROFILES, BG_RAID0, BG_RAID1, BG_RAID1C3, BG_RAID1C4, BG_RAID5, BG_RAID6, BG_RAID10,
};
use super::{
    BtrfsFs, DiskKey, FIRST_FREE_OBJECTID, FS_TREE_OBJECTID, INCOMPAT_MIXED_BACKREF,
    INCOMPAT_SIMPLE_QUOTA, INCOMPAT_SKINNY_METADATA, INCOMPAT_ZONED,
};
use super::{
    FT_DIR, FT_REG_FILE, KEY_ROOT_ITEM, KEY_ROOT_REF, SB_BYTES_USED, SB_CHUNK_ROOT, SB_GENERATION,
    SB_CHUNK_ROOT_LEVEL, SB_DEVICE_BYTES_USED, SB_LOG_ROOT, SB_LOG_ROOT_LEVEL, SB_ROOT, SB_ROOT_LEVEL, file_type,
};
use crate::disk::{le32 as get32, le64 as get64};
use crate::fs_core::{FsError, Result};
use std::io::Read;

#[path = "fs_btrfs_chunk.rs"]
mod chunk;

#[path = "fs_btrfs_commit.rs"]
mod commit;
#[path = "fs_btrfs_ops.rs"]
mod ops;
#[path = "fs_btrfs_cow.rs"]
mod cow;
#[path = "fs_btrfs_fst.rs"]
mod fst;
#[path = "fs_btrfs_log.rs"]
pub(super) mod log;
#[path = "fs_btrfs_meta.rs"]
mod meta;
#[path = "fs_btrfs_quota.rs"]
mod quota;
use cow::{BackRef, Block, emit, plan_tree};

use super::layout::{
    BG_METADATA, H_BYTENR, H_CHUNK_TREE_UUID, H_FLAGS, H_FSID, H_GENERATION, H_LEVEL, H_NRITEMS, H_OWNER, HEADER_SIZE,
};

// ---- key types -----------------------------------------------------------

const T_INODE_ITEM: u8 = super::KEY_INODE_ITEM;
const T_INODE_REF: u8 = super::layout::KEY_INODE_REF;
const T_INODE_EXTREF: u8 = super::layout::KEY_INODE_EXTREF;
const T_XATTR_ITEM: u8 = super::layout::KEY_XATTR_ITEM;
const T_DIR_ITEM: u8 = super::layout::KEY_DIR_ITEM;
const T_DIR_INDEX: u8 = super::KEY_DIR_INDEX;
const T_EXTENT_DATA: u8 = super::KEY_EXTENT_DATA;
const T_EXTENT_CSUM: u8 = super::KEY_EXTENT_CSUM;
const T_ROOT_BACKREF: u8 = 144;
const T_EXTENT_ITEM: u8 = super::layout::KEY_EXTENT_ITEM;
const T_METADATA_ITEM: u8 = super::layout::KEY_METADATA_ITEM;
const T_EXTENT_OWNER_REF: u8 = 172;
const T_TREE_BLOCK_REF: u8 = 176;
const T_EXTENT_DATA_REF: u8 = 178;
const T_SHARED_BLOCK_REF: u8 = 182;
const T_SHARED_DATA_REF: u8 = 184;
const T_BLOCK_GROUP_ITEM: u8 = 192;
const T_FREE_SPACE_INFO: u8 = 198;
const T_FREE_SPACE_EXTENT: u8 = 199;
const T_FREE_SPACE_BITMAP: u8 = 200;

// ---- root objectids ------------------------------------------------------

const ROOT_TREE: u64 = 1;
const EXTENT_TREE: u64 = super::layout::EXTENT_TREE_OBJECTID;
const FS_TREE: u64 = FS_TREE_OBJECTID;
const CSUM_TREE: u64 = 7;
/// The range of all keys.
const EVERY_KEY: (Key, Key) = ((0, 0, 0), (u64::MAX, u8::MAX, u64::MAX));
const FST_TREE: u64 = 10;
const BLOCK_GROUP_TREE: u64 = 11;
const T_QGROUP_STATUS: u8 = 240;
const QGROUP_INCONSISTENT: u64 = 1 << 2;
const QGROUP_SIMPLE_MODE: u64 = 1 << 3;
const T_QGROUP_INFO: u8 = 242;
const T_QGROUP_LIMIT: u8 = 244;
const T_QGROUP_RELATION: u8 = 246;
const EXTENT_FLAG_FULL_BACKREF: u64 = 1 << 8;
const CHUNK_TREE: u64 = 3;
const DEV_TREE: u64 = 4;

const T_DEV_EXTENT: u8 = 204;
const T_DEV_ITEM: u8 = 216;
const T_CHUNK_ITEM: u8 = 228;
const BG_SYSTEM: u64 = 1 << 1;
const FIRST_CHUNK_OBJECTID: u64 = 256;
/// Space each stripe of a chunk is divided into.
const STRIPE_LEN: u64 = 64 * 1024;

// ---- flags ----------------------------------------------------------------

const EXTENT_FLAG_DATA: u64 = 1;
const EXTENT_FLAG_TREE_BLOCK: u64 = 2;
const BG_DATA: u64 = 1 << 0;
const FST_USING_BITMAPS: u32 = 1;

/// Quota tree: its counters would go stale.
const QUOTA_TREE: u64 = 8;
const UUID_TREE: u64 = 9;
/// Superblock field: the generation the UUID tree was last complete at.
const SB_UUID_TREE_GENERATION: usize = 0x233;
/// Subvolume and snapshot ids run from 256 up to this one.
const LAST_FREE_OBJECTID: u64 = u64::MAX - 255;

/// Inode item flags (`btrfs_inode_item.flags`).
const INODE_NODATASUM: u64 = 1 << 0;
const INODE_APPEND: u64 = crate::fs_btrfs::INODE_APPEND;
const INODE_IMMUTABLE: u64 = crate::fs_btrfs::INODE_IMMUTABLE;

/// objectid shared by all extent checksum items (`-10` in the kernel).
const CSUM_OBJECTID: u64 = super::EXTENT_CSUM_OBJECTID;

/// Largest data extent written at once (the format allows up to 128 MiB).
const EXTENT_BYTES: u64 = 8 * 1024 * 1024;

const SUPER_COPIES: [u64; 2] = [0x400_0000, 0x40_0000_0000];

const LEAF_ITEM_SIZE: usize = 25; // key(17) + offset(4) + size(4)
/// What a leaf with one item spends besides the data of the item.
pub(super) const ONE_ITEM_OVERHEAD: usize = HEADER_SIZE + LEAF_ITEM_SIZE;
const NODE_PTR_SIZE: usize = 33; // key(17) + blockptr(8) + generation(8)

type Key = (u64, u8, u64);
type Items = Vec<(Key, Vec<u8>)>;

/// Splits a path and refuses components that no btrfs volume can hold.
fn split_checked(path: &str) -> Result<Vec<String>> {
    let comps = crate::fs_core::split_path(path)?;
    if comps.iter().any(|c| c.len() > MAX_NAME || c.contains('\0')) {
        return Err(FsError::WriteRefused("a name is longer than 255 bytes or holds a NUL".into()));
    }
    Ok(comps)
}

/// Longest name of a file or attribute.
pub(super) const MAX_NAME: usize = 255;

fn k(objectid: u64, typ: u8, offset: u64) -> Key {
    (objectid, typ, offset)
}

fn put64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}
// ---------------------------------------------------------------------------
// free space model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BlockGroup {
    start: u64,
    len: u64,
    used: u64,
    /// BTRFS_BLOCK_GROUP_* type flags (DATA/SYSTEM/METADATA | profile bits).
    flags: u64,
    /// Flags of the free space info item (bitmaps or extents mode).
    fst_flags: u32,
    using_bitmaps: bool,
    /// Free ranges [start, len), sorted, non-overlapping.
    free: Vec<(u64, u64)>,
    /// Released by this transaction: free once it commits, but the volume
    /// on disk still points there, so nothing may be written over them.
    pinned: Vec<(u64, u64)>,
}

impl BlockGroup {
    /// The free space as it will be after the commit.
    fn free_after_commit(&self) -> Vec<(u64, u64)> {
        merge_ranges(self.free.iter().chain(&self.pinned).copied().collect())
    }

    fn total_free(&self) -> u64 {
        self.free_after_commit().iter().map(|(_, l)| l).sum()
    }

    /// The free run that ends the group.
    fn tail_free(&self) -> u64 {
        match self.free.last() {
            Some(&(s, l)) if s + l == self.start + self.len => l,
            _ => 0,
        }
    }

    /// Bytes that whole, aligned blocks of `size` can still be taken from.
    fn free_blocks_of(&self, size: u64) -> u64 {
        self.free
            .iter()
            .map(|&(s, l)| ((s + l).saturating_sub(s.next_multiple_of(size)) / size) * size)
            .sum()
    }

    /// Keeps whatever is free of [start, start+len) from being allocated,
    /// while still counting it as free.
    fn reserve(&mut self, start: u64, len: u64) {
        let end = start.saturating_add(len);
        let overlaps: Vec<(u64, u64)> = self
            .free
            .iter()
            .filter(|(s, l)| *s < end && s + l > start)
            .map(|(s, l)| {
                let from = (*s).max(start);
                (from, (s + l).min(end) - from)
            })
            .collect();
        for (from, len) in overlaps {
            if self.take(from, len) {
                self.pinned.push((from, len));
            }
        }
    }

    /// Removes [start, start+len) from the free model. Fails when the range
    /// is not fully inside a single free run.
    fn take(&mut self, start: u64, len: u64) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        let mut out = Vec::with_capacity(self.free.len() + 1);
        let mut inside = false;
        for (s, l) in &self.free {
            let e = s + l;
            if end <= *s || start >= e {
                out.push((*s, *l));
                continue;
            }
            if start < *s || end > e {
                return false;
            }
            inside = true;
            if start > *s {
                out.push((*s, start - *s));
            }
            if end < e {
                out.push((end, e - end));
            }
        }
        if !inside {
            return false;
        }
        self.free = out;
        true
    }

    /// Adds [start, start+len) back to the free model, merging neighbors.
    #[cfg(test)]
    fn give(&mut self, start: u64, len: u64) {
        let mut acc = (start, len);
        let mut rest = Vec::new();
        for (s, l) in std::mem::take(&mut self.free) {
            let e = s + l;
            if e >= acc.0 && s <= acc.0 + acc.1 {
                let lo = s.min(acc.0);
                let hi = e.max(acc.0 + acc.1);
                acc = (lo, hi - lo);
            } else {
                rest.push((s, l));
            }
        }
        rest.push(acc);
        rest.sort();
        self.free = rest;
    }

    /// First-fit allocation of `size` bytes with the given alignment.
    fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let at = self.free.iter().find_map(|&(s, l)| {
            let aligned = s.div_ceil(align) * align;
            (aligned + size <= s + l).then_some(aligned)
        })?;
        self.take(at, size).then_some(at)
    }
}

/// A zoned volume's zone size: its chunks are one zone per stripe, so the
/// smallest single/mirrored chunk gives it (256 MiB for emulated zones).
fn zone_size_of(chunks: &[super::Chunk]) -> u64 {
    chunks
        .iter()
        .filter(|c| c.type_bits & BG_PROFILES & !(BG_DUP | BG_RAID1 | BG_RAID1C3 | BG_RAID1C4) == 0)
        .map(|c| c.len)
        .filter(|l| l.is_power_of_two())
        .min()
        .unwrap_or(256 << 20)
}

/// `(start, length)` ranges sorted, with those that touch joined.
fn merge_ranges(v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut set = crate::ranges::Ranges::default();
    for (s, l) in v {
        set.add(s, s + l);
    }
    set.0.into_iter().map(|(s, e)| (s, e - s)).collect()
}

fn count_runs(v: Vec<(u64, u64)>) -> usize {
    merge_ranges(v).len()
}

// ---------------------------------------------------------------------------
// tree planning / serialization
// ---------------------------------------------------------------------------

fn disk_key(kt: Key) -> DiskKey {
    DiskKey {
        objectid: kt.0,
        typ: kt.1,
        offset: kt.2,
    }
}

/// A tree block with its header filled in: the filesystem and chunk tree
/// UUIDs, where it lives, its generation and owner, how many items it holds,
/// its level, and the WRITTEN flag with the backref revision in the top bits
/// (mixed backref = 1).
/// What every tree block of one commit has in common.
#[derive(Clone, Copy)]
pub(super) struct NodeStamp<'a> {
    pub node_size: usize,
    pub generation: u64,
    pub owner: u64,
    pub fsid: &'a [u8; 16],
    pub chunk_tree_uuid: &'a [u8; 16],
    pub backref_rev: u64,
}

fn node_header(st: &NodeStamp, logical: u64, nritems: usize, level: u8) -> Vec<u8> {
    let NodeStamp { node_size, generation, owner, fsid, chunk_tree_uuid, backref_rev } = *st;
    let mut buf = vec![0u8; node_size];
    buf[H_FSID..H_FSID + 16].copy_from_slice(fsid);
    buf[H_BYTENR..H_BYTENR + 8].copy_from_slice(&logical.to_le_bytes());
    buf[H_FLAGS..H_FLAGS + 8].copy_from_slice(&(1u64 | (backref_rev << 56)).to_le_bytes());
    buf[H_CHUNK_TREE_UUID..H_CHUNK_TREE_UUID + 16].copy_from_slice(chunk_tree_uuid);
    buf[H_GENERATION..H_GENERATION + 8].copy_from_slice(&generation.to_le_bytes());
    buf[H_OWNER..H_OWNER + 8].copy_from_slice(&owner.to_le_bytes());
    buf[H_NRITEMS..H_NRITEMS + 4].copy_from_slice(&(nritems as u32).to_le_bytes());
    buf[H_LEVEL] = level;
    buf
}

fn serialize_leaf(st: &NodeStamp, items: &[(Key, Vec<u8>)], logical: u64) -> Vec<u8> {
    let node_size = st.node_size;
    let mut buf = node_header(st, logical, items.len(), 0);
    let mut key_off = HEADER_SIZE;
    let mut data_off = node_size;
    for (kt, data) in items {
        let (oid, typ, off) = *kt;
        buf[key_off..key_off + 8].copy_from_slice(&oid.to_le_bytes());
        buf[key_off + 8] = typ;
        buf[key_off + 9..key_off + 17].copy_from_slice(&off.to_le_bytes());
        data_off -= data.len();
        buf[key_off + 17..key_off + 21]
            .copy_from_slice(&((data_off - HEADER_SIZE) as u32).to_le_bytes());
        buf[key_off + 21..key_off + 25].copy_from_slice(&(data.len() as u32).to_le_bytes());
        buf[data_off..data_off + data.len()].copy_from_slice(data);
        key_off += LEAF_ITEM_SIZE;
    }
    finish_node(&mut buf);
    buf
}

fn serialize_node(st: &NodeStamp, ptrs: &[(DiskKey, u64, u64)], logical: u64, level: u8) -> Vec<u8> {
    let mut buf = node_header(st, logical, ptrs.len(), level);
    let mut off = HEADER_SIZE;
    for (kx, ptr, ptr_generation) in ptrs {
        buf[off..off + 8].copy_from_slice(&kx.objectid.to_le_bytes());
        buf[off + 8] = kx.typ;
        buf[off + 9..off + 17].copy_from_slice(&kx.offset.to_le_bytes());
        buf[off + 17..off + 25].copy_from_slice(&ptr.to_le_bytes());
        buf[off + 25..off + 33].copy_from_slice(&ptr_generation.to_le_bytes());
        off += NODE_PTR_SIZE;
    }
    finish_node(&mut buf);
    buf
}

/// Computes the CRC32C over [32..end) and stores it in the header.
fn finish_node(buf: &mut [u8]) {
    let c = crc32c(&buf[32..]);
    buf[0..4].copy_from_slice(&c.to_le_bytes());
}

// ---------------------------------------------------------------------------
// queued metadata allocations
// ---------------------------------------------------------------------------

/// One new tree block: allocated address, level, owner root and first key.
#[derive(Debug, Clone)]
struct MetaNode {
    logical: u64,
    level: u8,
    owner: u64,
    first_key: DiskKey,
}

/// Extent-tree item for a new tree block (skinny and classic layouts).
fn meta_item(q: &MetaNode, skinny: bool, node_size: u64, generation: u64) -> (Key, Vec<u8>) {
    let mut body = Vec::with_capacity(64);
    put64(&mut body, 1); // refs
    put64(&mut body, generation);
    put64(&mut body, EXTENT_FLAG_TREE_BLOCK);
    if skinny {
        body.push(T_TREE_BLOCK_REF);
        put64(&mut body, q.owner);
        (k(q.logical, T_METADATA_ITEM, q.level as u64), body)
    } else {
        body.extend_from_slice(&q.first_key.objectid.to_le_bytes());
        body.push(q.first_key.typ);
        body.extend_from_slice(&q.first_key.offset.to_le_bytes());
        body.push(q.level);
        body.push(T_TREE_BLOCK_REF);
        put64(&mut body, q.owner);
        (k(q.logical, T_EXTENT_ITEM, node_size), body)
    }
}

/// Assembles the extent-tree item set: old items plus one item per queued
/// new tree block.
fn assemble(
    base: &Items,
    queue: &[MetaNode],
    skinny: bool,
    node_size_u: u64,
    new_gen: u64,
) -> Items {
    let mut v = base.clone();
    for q in queue {
        let (kk, body) = meta_item(q, skinny, node_size_u, new_gen);
        match v.binary_search_by(|(a, _)| a.cmp(&kk)) {
            Ok(i) => v[i].1 = body,
            Err(i) => v.insert(i, (kk, body)),
        }
    }
    v
}

// ---------------------------------------------------------------------------
// transaction
// ---------------------------------------------------------------------------

/// Creates the chunks a write of `len` bytes needs, each in a transaction of
/// its own, so the volume is whole after every one of them.
pub(super) fn make_room(fs: &mut BtrfsFs, len: u64) -> Result<()> {
    // Checksums and tree items for the data, plus room to copy the trees.
    let sum = fs.csum.map_or(4, |c| c.size()) as u64;
    let metadata = (len / u64::from(fs.sector_size.max(512))).saturating_mul(sum * 2).saturating_add(8 * (1 << 20));
    // Plenty left after the last commit: no need to load the volume again.
    const SPARE: u64 = 16 << 20;
    if let Some((data, meta)) = fs.room
        && data >= len.saturating_add(SPARE) && meta >= metadata + SPARE {
            return Ok(());
        }
    // The chunk kind the last round added and what was free before it.
    let mut last: Option<(u64, u64)> = None;
    loop {
        let mut txn = Txn::new(fs)?;
        // A chunk that added no room ends the attempts.
        if let Some((kind, before)) = last.take()
            && txn.available(kind) <= before
        {
            return Ok(());
        }
        // tree blocks need whole runs: scattered sectors do not count
        let meta_free: u64 = txn
            .bgs
            .iter()
            .filter(|b| b.flags & BG_METADATA != 0)
            .map(|b| b.free_blocks_of(u64::from(txn.fs.node_size)))
            .sum();
        let kind = if meta_free < metadata {
            BG_METADATA
        } else if txn.available(BG_DATA) < len {
            BG_DATA
        } else {
            return Ok(());
        };
        let before = txn.available(kind);
        let short = if kind == BG_METADATA { metadata - meta_free } else { len - before };
        // A full device is reported by the write itself, if it does not fit.
        if !txn.add_chunk(kind)? {
            if kind == BG_METADATA && txn.available(BG_DATA) < len && txn.add_chunk(BG_DATA)? {
                txn.commit()?;
                continue;
            }
            return Ok(());
        }
        // All that is missing in one commit: each round reads the volume again.
        let mut added = txn.bgs.last().map_or(0, |b| b.len);
        while added < short && txn.add_chunk(kind)? {
            added = added.saturating_add(txn.bgs.last().map_or(0, |b| b.len));
        }
        txn.commit()?;
        last = Some((kind, before));
    }
}

pub(super) struct Txn<'a> {
    fs: &'a mut BtrfsFs,
    trees: std::collections::HashMap<u64, Items>,
    bgs: Vec<BlockGroup>,
    /// The blocks of each loaded tree, as they are on disk.
    old: std::collections::HashMap<u64, Vec<Block>>,
    /// Where the leaves of the checksum tree are in its `old` blocks, in key
    /// order. Some are read only when needed (`load_csums`).
    csum_leaves: Vec<usize>,
    /// The root block of each loaded tree.
    old_roots: std::collections::HashMap<u64, u64>,
    changed: std::collections::HashSet<u64>,
    new_gen: u64,
    fsid: [u8; 16],
    chunk_tree_uuid: [u8; 16],
    max_csum_body: usize,
    inline_max: usize,
    /// Backref revision preserved from the original filesystem (1 = mixed).
    backref_rev: u64,
    /// References gained and lost, not yet in the extent tree.
    pending: std::collections::HashMap<(u64, BackRef), i64>,
    /// The chunks this transaction creates, usable once it commits.
    new_chunks: Vec<super::Chunk>,
    /// The subvolume tree the current operation changes.
    tree: u64,
    /// Where block group items live (their own tree on newer volumes).
    bg_tree: u64,
    /// Checksum algorithm of the volume.
    csum: Csum,
    /// Zoned volume: the zone size. Space is only handed out at the end of
    /// each block group (zones are written in order).
    zone_size: Option<u64>,
    /// Simple quotas: the generation they were enabled in. Extents older
    /// than that are not counted.
    squota: Option<u64>,
    /// Bytes gained (or lost, negative) by each subvolume's qgroup.
    sq_delta: std::collections::HashMap<u64, i64>,
    /// Owner (header) of the old tree blocks seen while they are released.
    sq_owner: std::collections::HashMap<u64, u64>,
}

/// A device with the gaps of unallocated space on it.
struct Room {
    id: u64,
    item: Vec<u8>,
    gaps: Vec<(u64, u64)>,
    free: u64,
}

/// The rooms of the devices: the gaps between their extents, in units of
/// `unit`, and the total size of the devices.
fn device_rooms(fs: &BtrfsFs, chunks: &Items, dev: &Items, unit: u64) -> (Vec<Room>, u64) {
    let mut rooms = Vec::new();
    let mut total = 0u64;
    for (key, item) in chunks
        .iter()
        .filter(|(kk, d)| kk.1 == T_DEV_ITEM && d.len() >= 98)
    {
        let devid = key.2;
        if fs.device(devid).is_none() {
            continue;
        }
        let mut used: Vec<(u64, u64)> = dev
            .iter()
            .filter(|(kk, d)| kk.0 == devid && kk.1 == T_DEV_EXTENT && d.len() >= 48)
            .map(|(kk, d)| (kk.2, get64(d, 24)))
            .collect();
        used.sort_unstable();
        // never past what the device really holds
        let mut size = get64(item, 8);
        if let Some(device) = fs.device(devid)
            && let Ok(real) = device.src.size()
        {
            size = size.min(real.saturating_sub(device.base));
        }
        used.push((size / unit * unit, 0));
        total = total.saturating_add(size);
        let mut gaps = Vec::new();
        let mut at = unit;
        for (start, len) in used {
            let from = at.next_multiple_of(unit);
            if start > from {
                gaps.push((from, (start - from) / unit * unit));
            }
            at = at.max(start.saturating_add(len));
        }
        let free = gaps.iter().map(|g| g.1).sum();
        rooms.push(Room {
            id: devid,
            item: item.clone(),
            gaps,
            free,
        });
    }
    (rooms, total)
}

/// What a profile needs: (stripes per device, fewest devices, most devices).
fn layout_shape(layout: u64) -> Option<(u64, usize, usize)> {
    Some(match layout {
        0 => (1, 1, 1),
        BG_DUP => (2, 1, 1),
        BG_RAID0 => (1, 2, usize::MAX),
        BG_RAID1 => (1, 2, 2),
        BG_RAID1C3 => (1, 3, 3),
        BG_RAID1C4 => (1, 4, 4),
        BG_RAID10 => (1, 4, usize::MAX),
        BG_RAID5 => (1, 2, usize::MAX),
        BG_RAID6 => (1, 3, usize::MAX),
        _ => return None,
    })
}

/// Does `room` have room for `per_device` stripes of `size`?
fn fits(room: &Room, size: u64, per_device: u64) -> bool {
    room.gaps.iter().map(|(_, l)| l / size).sum::<u64>() >= per_device
}

/// Where the stripes go: `per_device` of `size` on each of the first `count`
/// devices that have room, as (device, offset on it).
fn stripe_places(rooms: &[Room], size: u64, per_device: u64, count: usize) -> Vec<(u64, u64)> {
    let mut places = Vec::new();
    for room in rooms
        .iter()
        .filter(|r| fits(r, size, per_device))
        .take(count)
    {
        let mut taken = 0;
        for (start, len) in &room.gaps {
            for i in 0..len / size {
                if taken == per_device {
                    break;
                }
                places.push((room.id, start + i * size));
                taken += 1;
            }
        }
    }
    places
}

/// What phase 4 of a commit plans: the extent and free space trees.
struct ExtentFstPlan {
    extent_items: Items,
    extent_shape: cow::Shape,
    extent_allocs: Vec<u64>,
    fst_items: Items,
    fst_shape: cow::Shape,
    fst_allocs: Vec<u64>,
}

/// Object id of the folder of the root tree (the "default" subvolume entry).
const ROOT_TREE_DIR: u64 = 6;

/// Seconds since 1970, for the times of the items written.
fn now_secs() -> u64 {
    crate::fs_core::now().0 as u64
}

/// The block groups the block group items describe, by start.
fn load_block_groups(items: &Items) -> Result<Vec<BlockGroup>> {
    let mut bgs: Vec<BlockGroup> = Vec::new();
    for (key, data) in items {
        if key.1 == T_BLOCK_GROUP_ITEM {
            if data.len() < 24 {
                return Err(FsError::Corrupt("truncated block group item".into()));
            }
            if key.0.checked_add(key.2).is_none() {
                return Err(FsError::Corrupt("a block group ends past the address space".into()));
            }
            bgs.push(BlockGroup {
                start: key.0,
                len: key.2,
                used: get64(data, 0),
                flags: get64(data, 16),
                fst_flags: 0,
                using_bitmaps: false,
                pinned: Vec::new(),
                free: Vec::new(),
            });
        }
    }
    if bgs.is_empty() {
        return Err(FsError::Corrupt("no block groups found".into()));
    }
    bgs.sort_by_key(|b| b.start);
    // overlapping groups would hand the same space out twice
    if bgs.windows(2).any(|w| w[0].start + w[0].len > w[1].start) {
        return Err(FsError::Corrupt("block groups overlap".into()));
    }
    Ok(bgs)
}

/// Fills in the free space of each block group from the free space tree, and
/// checks that used plus free adds up to the length of each.
/// The free runs (start, length) one free-space bitmap describes: a bit per
/// sector from `first`, nothing at or past `end`.
fn bitmap_runs(first: u64, data: &[u8], sector: u64, end: u64) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut run_start: Option<u64> = None;
    let bits = data.iter().flat_map(|byte| (0..8u32).map(move |bit| byte & (1 << bit) != 0));
    for (i, is_free) in bits.enumerate() {
        let logical = first.saturating_add((i as u64).saturating_mul(sector));
        if logical >= end {
            break;
        }
        if is_free {
            run_start.get_or_insert(logical);
        } else if let Some(rs) = run_start.take() {
            runs.push((rs, logical - rs));
        }
    }
    if let Some(rs) = run_start {
        runs.push((rs, end.saturating_sub(rs)));
    }
    runs
}

fn load_free_space(bgs: &mut [BlockGroup], fst: &Items, sector: u64) -> Result<()> {
    // free space model from the free space tree
    for b in bgs.iter_mut() {
        // the items are in key order
        let first = fst.partition_point(|(key, _)| key.0 < b.start);
        let limit = b.start.saturating_add(b.len);
        for (key, data) in fst[first..].iter().take_while(|(key, _)| key.0 < limit) {
            match key.1 {
                T_FREE_SPACE_INFO => {
                    if data.len() >= 8 {
                        b.fst_flags = get32(data, 4);
                        if b.fst_flags & FST_USING_BITMAPS != 0 {
                            b.using_bitmaps = true;
                        }
                    }
                }
                T_FREE_SPACE_EXTENT => b.free.push((key.0, key.2)),
                T_FREE_SPACE_BITMAP => {
                    b.using_bitmaps = true;
                    b.free.extend(bitmap_runs(key.0, data, sector, b.start.saturating_add(b.len)));
                }
                _ => {}
            }
        }
        // damaged records may claim anything
        let end = b.start.saturating_add(b.len);
        let inside =
            |&(s, l): &(u64, u64)| s >= b.start && s.checked_add(l).is_some_and(|e| e <= end);
        if !b.free.iter().all(inside) {
            return Err(FsError::Corrupt("implausible chunk".into()));
        }
        b.free = merge_ranges(std::mem::take(&mut b.free));
        // consistency: used + free must equal the block group length
        let free_total = b.total_free();
        if b.used.checked_add(free_total) != Some(b.len) {
            return Err(FsError::Corrupt(format!(
                "block group at {}: used {} + free {} != length {}",
                b.start, b.used, free_total, b.len
            )));
        }
    }
    Ok(())
}

/// The fsid, chunk tree uuid and backref revision, from the root node header.
fn header_ids(fs: &mut BtrfsFs) -> Result<([u8; 16], [u8; 16], u64)> {
    let root_node = checked_block(fs, fs.root, fs.root_level, None)?;
    let mut fsid = [0u8; 16];
    fsid.copy_from_slice(&root_node[H_FSID..H_FSID + 16]);
    let mut chunk_tree_uuid = [0u8; 16];
    chunk_tree_uuid.copy_from_slice(&root_node[H_CHUNK_TREE_UUID..H_CHUNK_TREE_UUID + 16]);
    // backref revision lives in the header flags top bits; modern mkfs
    // always sets mixed backref (1)
    let node_flags = get64(&root_node, H_FLAGS);
    let mut backref_rev = (node_flags >> 56) & 0xFF;
    if backref_rev == 0 {
        backref_rev = if fs.incompat & INCOMPAT_MIXED_BACKREF != 0 {
            1
        } else {
            0
        };
    }

    Ok((fsid, chunk_tree_uuid, backref_rev))
}

impl<'a> Txn<'a> {
    /// Loads all mutable trees, block groups and the free space model.
    pub(super) fn new(fs: &'a mut BtrfsFs) -> Result<Txn<'a>> {
        let mut trees: std::collections::HashMap<u64, Items> = std::collections::HashMap::new();
        let mut old: std::collections::HashMap<u64, Vec<Block>> = std::collections::HashMap::new();
        let mut old_roots = std::collections::HashMap::new();

        let (root_items, root_nodes) = collect_tree(fs, fs.root, fs.root_level)?;
        let quota = root_items
            .iter()
            .any(|(key, _)| key.1 == KEY_ROOT_ITEM && key.0 == QUOTA_TREE);
        trees.insert(ROOT_TREE, root_items);
        old.insert(ROOT_TREE, root_nodes);

        let bg_tree = if fs.compat_ro & super::COMPAT_RO_BLOCK_GROUP_TREE != 0 {
            BLOCK_GROUP_TREE
        } else {
            EXTENT_TREE
        };
        let mut wanted = vec![EXTENT_TREE, FS_TREE, CSUM_TREE, FST_TREE];
        if bg_tree != EXTENT_TREE {
            wanted.push(bg_tree);
        }
        if quota {
            wanted.push(QUOTA_TREE);
        }
        for rid in wanted {
            let (bytenr, level) = root_of(trees.get(&ROOT_TREE).ok_or_else(|| FsError::Corrupt("btrfs: the root tree was not read".into()))?, rid)?;
            // The checksum tree grows with the data of the volume (about a
            // thousandth of it): its leaves are read when a change needs them.
            let (items, nodes) = if rid == CSUM_TREE {
                let mut out = Collected::default();
                collect_rec(fs, bytenr, level, None, true, &mut out)?;
                (out.items, out.blocks)
            } else {
                collect_tree(fs, bytenr, level)?
            };
            trees.insert(rid, items);
            old.insert(rid, nodes);
            old_roots.insert(rid, bytenr);
        }

        let mut bgs = load_block_groups(&trees[&bg_tree])?;
        // A new chunk goes after the last one: no block group may lie past it.
        if bgs.iter().any(|b| {
            !fs.chunks.iter().any(|c| c.logical <= b.start && b.start + b.len <= c.logical.saturating_add(c.len))
        }) {
            return Err(FsError::Corrupt("a block group lies outside every chunk".into()));
        }
        load_free_space(&mut bgs, &trees[&FST_TREE], u64::from(fs.sector_size))?;
        let (fsid, chunk_tree_uuid, backref_rev) = header_ids(fs)?;

        let node_size = fs.node_size as usize;
        let max_csum_body = node_size.saturating_sub(HEADER_SIZE + 2 * LEAF_ITEM_SIZE);
        let csum = fs
            .csum
            .ok_or_else(|| FsError::Unsupported("unknown checksum type".into()))?;
        let inline_max = (node_size / 2).saturating_sub(512);
        // far past any real count, and the numbers after it must not wrap
        if fs.generation >= u64::MAX / 2 {
            return Err(FsError::Corrupt("generation number at the end of its range".into()));
        }

        let fs_incompat_zoned = fs.incompat & INCOMPAT_ZONED != 0;
        let mut txn = Txn {
            new_gen: fs.generation + 1,
            tree: FS_TREE,
            bg_tree,
            csum,
            fs,
            trees,
            bgs,
            csum_leaves: old.get(&CSUM_TREE).map_or_else(Vec::new, |blocks| {
                blocks.iter().enumerate().filter(|(_, b)| b.level == 0).map(|(i, _)| i).collect()
            }),
            old,
            old_roots,
            changed: std::collections::HashSet::new(),
            fsid,
            chunk_tree_uuid,
            max_csum_body,
            inline_max,
            backref_rev,
            new_chunks: Vec::new(),
            pending: std::collections::HashMap::new(),
            zone_size: None,
            squota: None,
            sq_delta: std::collections::HashMap::new(),
            sq_owner: std::collections::HashMap::new(),
        }
        .reserve_super_copies();
        if fs_incompat_zoned {
            txn.zone_size = Some(zone_size_of(&txn.fs.chunks));
            txn.append_only();
        }
        if quota {
            txn.squota = txn.simple_quota_gen();
            if txn.squota.is_none() {
                txn.distrust_quota();
            }
        }
        Ok(txn)
    }

    /// Zoned volumes only grow at the end of a block group: what lies below
    /// the last used byte stays free on disk but is not handed out (a zone
    /// is freed whole, by moving what is left). The rest is the same
    /// model: those ranges wait like the ones released by this transaction.
    fn append_only(&mut self) {
        for b in &mut self.bgs {
            let end = b.start + b.len;
            let tail = match b.free.last() {
                Some(&(s, l)) if s + l == end => b.free.pop(),
                _ => None,
            };
            let below = std::mem::take(&mut b.free);
            b.pinned.extend(below);
            if let Some(t) = tail {
                b.free.push(t);
            }
        }
    }

    /// Makes `tree` the one the operation changes.
    fn select_tree(&mut self, tree: u64) -> Result<()> {
        if !self.trees.contains_key(&tree) {
            let (bytenr, level) = root_of(self.items(ROOT_TREE), tree)?;
            let (items, blocks) = collect_tree(self.fs, bytenr, level)?;
            self.trees.insert(tree, items);
            self.old.insert(tree, blocks);
            self.old_roots.insert(tree, bytenr);
        }
        self.tree = tree;
        Ok(())
    }

    /// A read-only snapshot must not change.
    fn check_not_read_only(&self, tree: u64) -> Result<()> {
        let item = self
            .items(ROOT_TREE)
            .iter()
            .find(|(kk, _)| kk.0 == tree && kk.1 == KEY_ROOT_ITEM);
        // BTRFS_ROOT_SUBVOL_RDONLY
        if item.is_some_and(|(_, d)| d.len() >= 216 && get64(d, 208) & 1 != 0) {
            return Err(FsError::WriteRefused("the snapshot is read-only".into()));
        }
        Ok(())
    }

    /// Follows a directory entry, into another subvolume when it is one.
    fn enter(&mut self, loc: Key) -> Result<u64> {
        if loc.1 != KEY_ROOT_ITEM {
            return Ok(loc.0);
        }
        if !self.fs.is_child_subvolume(self.tree, loc.0)? {
            return Err(FsError::WriteRefused(
                "this folder only marks a subvolume left out of the snapshot".into(),
            ));
        }
        self.select_tree(loc.0)?;
        Ok(FIRST_FREE_OBJECTID)
    }

    /// The copies of the superblock sit inside chunks: nothing may be
    /// allocated over them.
    fn reserve_super_copies(mut self) -> Self {
        for b in &mut self.bgs {
            let Some(chunk) = self.fs.chunks.iter().find(|c| c.logical == b.start) else {
                continue;
            };
            for copy in SUPER_COPIES {
                for (start, len) in chunk.logical_over(copy, STRIPE_LEN) {
                    b.reserve(start, len);
                }
            }
        }
        self
    }

    /// Bytes this transaction can still allocate in block groups of `kind`.
    fn available(&self, kind: u64) -> u64 {
        self.bgs
            .iter()
            .filter(|b| b.flags & kind != 0)
            .flat_map(|b| &b.free)
            .map(|(_, l)| l)
            .sum()
    }

    // ---- item helpers -------------------------------------------------------

    fn items(&self, root: u64) -> &Items {
        &self.trees[&root]
    }

    fn items_mut(&mut self, root: u64) -> &mut Items {
        // Every tree that is changed was loaded at open; an absent one starts
        // empty and fails the checks of the commit, without a panic.
        self.trees.entry(root).or_default()
    }

    fn tree_insert(&mut self, root: u64, key: Key, data: Vec<u8>) {
        let items = self.items_mut(root);
        match items.binary_search_by(|(k2, _)| k2.cmp(&key)) {
            Ok(i) => items[i].1 = data,
            Err(i) => items.insert(i, (key, data)),
        }
    }

    fn tree_remove(&mut self, root: u64, key: Key) {
        let items = self.items_mut(root);
        if let Ok(i) = items.binary_search_by(|(k2, _)| k2.cmp(&key)) {
            items.remove(i);
        }
    }

    fn mark(&mut self, root: u64) {
        self.changed.insert(root);
    }

    // ---- extent tree maintenance -------------------------------------------

    /// Removes the extent-tree item of an old tree block and frees the range.
    fn remove_meta_extent(&mut self, logical: u64, level: u8) -> Result<()> {
        let skinny = self.fs.incompat & INCOMPAT_SKINNY_METADATA != 0;
        let node_size = self.fs.node_size as u64;
        let key = if skinny {
            k(logical, T_METADATA_ITEM, level as u64)
        } else {
            k(logical, T_EXTENT_ITEM, node_size)
        };
        let items = self.items(EXTENT_TREE);
        if let Ok(i) = items.binary_search_by(|(kk, _)| kk.cmp(&key)) {
            let len = if items[i].0.1 == T_EXTENT_ITEM {
                items[i].0.2
            } else {
                node_size
            };
            self.tree_remove(EXTENT_TREE, key);
            self.free_range(logical, len);
            self.mark(FST_TREE);
            Ok(())
        } else {
            Err(FsError::Corrupt(format!(
                "extent item for tree block {} not found",
                logical
            )))
        }
    }

    /// Adds the extent-tree item of a new data extent; its references are
    /// counted when the leaves that name it are written.
    fn add_data_extent(&mut self, logical: u64, len: u64) {
        let mut body = Vec::with_capacity(64);
        put64(&mut body, 0); // refs
        put64(&mut body, self.new_gen);
        put64(&mut body, EXTENT_FLAG_DATA);
        if self.squota.is_some() {
            // the owner is the first inline reference
            let owner = self.tree;
            body.push(T_EXTENT_OWNER_REF);
            put64(&mut body, owner);
            let born = self.new_gen;
            self.sq_account(owner, born, len as i64);
        }
        self.tree_insert(EXTENT_TREE, k(logical, T_EXTENT_ITEM, len), body);
        self.mark(EXTENT_TREE);
    }

    /// Reads the checksum leaves that can hold keys of `lo..hi`: the last one
    /// starting at or before `lo` and every one starting before `hi`.
    fn load_csums(&mut self, lo: Key, hi: Key) -> Result<()> {
        let Some(blocks) = self.old.get_mut(&CSUM_TREE) else {
            return Ok(());
        };
        let start = self.csum_leaves.partition_point(|&i| blocks[i].first <= lo).saturating_sub(1);
        let mut n = start;
        let mut stale = false;
        while let Some(&i) = self.csum_leaves.get(n) {
            if n > start && blocks[i].first >= hi {
                break;
            }
            n += 1;
            if !blocks[i].unread {
                continue;
            }
            let mut out = Collected::default();
            let (logical, generation) = (blocks[i].logical, blocks[i].generation);
            collect_rec(self.fs, logical, 0, Some(generation), false, &mut out)?;
            let Some(leaf) = out.blocks.pop() else { continue };
            let next = self.csum_leaves.get(n).map(|&j| blocks[j].first);
            if !out.items.is_sorted_by(|a, b| a.0 < b.0)
                || out.items.last().zip(next).is_some_and(|(last, next)| last.0 >= next)
            {
                return Err(FsError::Corrupt("checksum tree keys out of order".into()));
            }
            stale |= leaf.first != blocks[i].first;
            blocks[i] = leaf;
            if let (Some(first), Some(tree)) = (out.items.first().map(|i| i.0), self.trees.get_mut(&CSUM_TREE)) {
                let at = tree.partition_point(|(key, _)| *key < first);
                tree.splice(at..at, out.items);
            }
        }
        // A parent with an old key for a leaf (written by an earlier version
        // of this program): the ranges above cannot be trusted, read it all.
        if stale && (lo, hi) != (EVERY_KEY.0, EVERY_KEY.1) {
            return self.load_csums(EVERY_KEY.0, EVERY_KEY.1);
        }
        Ok(())
    }

    /// An empty checksum tree must not be left as one leaf that was not read:
    /// the root is written again, so that leaf is needed.
    fn load_last_csum_leaf(&mut self) -> Result<()> {
        let unread = self.old.get(&CSUM_TREE).map_or(0, |b| b.iter().filter(|b| b.unread).count());
        if unread == 1 && self.trees.get(&CSUM_TREE).is_some_and(Vec::is_empty) {
            self.load_csums(EVERY_KEY.0, EVERY_KEY.1)?;
        }
        Ok(())
    }

    /// Removes the checksum items covering [logical, logical+len).
    fn remove_data_csums(&mut self, logical: u64, len: u64) -> Result<()> {
        let sector = self.fs.sector_size as u64;
        let r0 = logical;
        let r1 = logical.saturating_add(len);
        self.load_csums(k(CSUM_OBJECTID, T_EXTENT_CSUM, r0), k(CSUM_OBJECTID, T_EXTENT_CSUM, r1))?;
        let mut removals: Vec<Key> = Vec::new();
        let mut replacements: Vec<(Key, Vec<u8>)> = Vec::new();
        // Only the items that can reach the range: the checksum items are
        // sorted by their start, so those are the last one starting at or
        // before `r0` and every one starting before `r1`.
        let overlapping: Vec<(Key, Vec<u8>)> = {
            let items = self.items(CSUM_TREE);
            let first = items.partition_point(|(kk, _)| *kk < k(CSUM_OBJECTID, T_EXTENT_CSUM, r0));
            let from = first.saturating_sub(1);
            items[from..]
                .iter()
                .take_while(|(kk, _)| kk.1 == T_EXTENT_CSUM && kk.2 < r1)
                .filter(|(kk, _)| kk.0 == CSUM_OBJECTID)
                .cloned()
                .collect()
        };
        for (key, data) in overlapping {
            if key.1 != T_EXTENT_CSUM {
                continue;
            }
            let s0 = key.2;
            let size = self.csum.size() as u64;
            let s1 = s0.saturating_add((data.len() as u64 / size).saturating_mul(sector));
            if s1 <= r0 || r1 <= s0 {
                continue;
            }
            let ov0 = r0.max(s0);
            let ov1 = r1.min(s1);
            let bo0 = (((ov0 - s0) / sector) * size) as usize;
            let bo1 = (((ov1 - s0) / sector) * size) as usize;
            let left = data[..bo0].to_vec();
            let right = data[bo1..].to_vec();
            removals.push(key);
            if !left.is_empty() {
                replacements.push((key, left));
            }
            if !right.is_empty() {
                replacements.push((k(CSUM_OBJECTID, T_EXTENT_CSUM, ov1), right));
            }
        }
        for key in removals {
            self.tree_remove(CSUM_TREE, key);
        }
        for (key, body) in replacements {
            self.tree_insert(CSUM_TREE, key, body);
        }
        self.mark(CSUM_TREE);
        Ok(())
    }

    /// Adds checksum items for a data extent (split so each fits a leaf).
    fn add_data_csums(&mut self, logical: u64, data: &[u8]) -> Result<()> {
        let sector = self.fs.sector_size as usize;
        let n = data.len() / sector;
        let size = self.csum.size();
        // the kernel's limit for one item
        let per_item = self.max_csum_body / size - 1;
        let end = logical.saturating_add(data.len() as u64);
        self.load_csums(k(CSUM_OBJECTID, T_EXTENT_CSUM, logical), k(CSUM_OBJECTID, T_EXTENT_CSUM, end))?;
        let mut s = 0usize;
        while s < n {
            let take = (n - s).min(per_item);
            let mut body = Vec::with_capacity(take * size);
            for i in 0..take {
                let c = self.csum.of(&data[(s + i) * sector..(s + i + 1) * sector]);
                body.extend_from_slice(&c[..size]);
            }
            let start = logical + (s as u64) * sector as u64;
            self.tree_insert(CSUM_TREE, k(CSUM_OBJECTID, T_EXTENT_CSUM, start), body);
            s += take;
        }
        self.mark(CSUM_TREE);
        Ok(())
    }

    // ---- fs tree helpers ----------------------------------------------------

    /// The header fields of a tree block of `owner` in this commit.
    fn stamp(&self, owner: u64) -> NodeStamp<'_> {
        NodeStamp {
            node_size: self.fs.node_size as usize,
            generation: self.new_gen,
            owner,
            fsid: &self.fsid,
            chunk_tree_uuid: &self.chunk_tree_uuid,
            backref_rev: self.backref_rev,
        }
    }

    fn fs_items(&self) -> &Items {
        self.items(self.tree)
    }

    /// Resolves `path` over the in-memory fs tree into
    /// (parent_oid, name, oid, location key).
    fn resolve_parts(&mut self, path: &str) -> Result<(u64, String, u64, Key)> {
        let comps = split_checked(path)?;
        if comps.is_empty() {
            return Err(FsError::WriteRefused(
                "cannot operate on the root path".into(),
            ));
        }
        self.select_tree(FS_TREE)?;
        let mut cur = FIRST_FREE_OBJECTID;
        let (last, parents) = comps.split_last().expect("checked not empty");
        for c in parents {
            let Some((loc, _idx)) = self.find_child(cur, c)? else {
                return Err(FsError::NotFound(c.clone()));
            };
            cur = self.enter(loc)?;
        }
        let Some((loc, _idx)) = self.find_child(cur, last)? else {
            return Err(FsError::NotFound(last.clone()));
        };
        // refused here, before anything is staged
        self.check_not_read_only(self.tree)?;
        // the parent directory is the one we just searched in
        Ok((cur, last.clone(), loc.0, loc))
    }

    /// The DIR_INDEX items of a directory: the items are sorted by key, so
    /// they are one contiguous run.
    fn dir_index_items(&self, dir_oid: u64) -> &[(Key, Vec<u8>)] {
        let items = self.fs_items();
        let from = items.partition_point(|(kk, _)| *kk < k(dir_oid, T_DIR_INDEX, 0));
        let len = items[from..].partition_point(|(kk, _)| kk.0 == dir_oid && kk.1 == T_DIR_INDEX);
        &items[from..from + len]
    }

    /// Finds a child by name using DIR_INDEX items → (location, index).
    pub(super) fn find_child(&self, dir_oid: u64, name: &str) -> Result<Option<(Key, u64)>> {
        for (key, data) in self.dir_index_items(dir_oid) {
            if let Some(e) = crate::fs_btrfs::dir_items(data).next()
                && String::from_utf8_lossy(e.name) == name
            {
                return Ok(Some(((e.loc.objectid, e.loc.typ, e.loc.offset), key.2)));
            }
        }
        Ok(None)
    }

    /// Resolves a directory path (possibly the root) to its objectid over
    /// the in-memory fs tree.
    pub(super) fn resolve_dir(&mut self, path: &str) -> Result<u64> {
        let comps = split_checked(path)?;
        self.select_tree(FS_TREE)?;
        let mut cur = FIRST_FREE_OBJECTID;
        for c in comps {
            match self.find_child(cur, &c)? {
                Some((loc, _)) => cur = self.enter(loc)?,
                None => return Err(FsError::NotFound(c)),
            }
        }
        let mode = self
            .inode_mode(cur)
            .ok_or_else(|| FsError::NotFound(format!("inode {}", cur)))?;
        if mode & 0xF000 != 0x4000 {
            return Err(FsError::NotADirectory(path.to_string()));
        }
        Ok(cur)
    }

    /// Lists children of a directory from DIR_INDEX items.
    pub(super) fn children(&self, dir_oid: u64) -> Vec<(String, Key, u64)> {
        let mut out = Vec::new();
        for (key, data) in self.dir_index_items(dir_oid) {
            if let Some(e) = crate::fs_btrfs::dir_items(data).next() {
                let name = String::from_utf8_lossy(e.name).into_owned();
                out.push((name, (e.loc.objectid, e.loc.typ, e.loc.offset), key.2));
            }
        }
        out
    }

    fn next_dir_index(&self, dir_oid: u64) -> Result<u64> {
        // The run is sorted, so the last one is the highest index.
        let last = self
            .dir_index_items(dir_oid)
            .last()
            .map_or(0, |(kk, _)| kk.2);
        last.max(1)
            .checked_add(1)
            .ok_or_else(|| FsError::Corrupt("implausible directory index".into()))
    }

    fn next_oid(&self) -> Result<u64> {
        // the items are in key order; the last 256 object ids are reserved
        let items = self.fs_items();
        let ordinary = items.partition_point(|(key, _)| key.0 < u64::MAX - 256);
        let max = items[..ordinary].last().map_or(0, |(key, _)| key.0).max(FIRST_FREE_OBJECTID);
        max.checked_add(1)
            .filter(|n| *n < u64::MAX - 256)
            .ok_or_else(|| FsError::Corrupt("no free object id".into()))
    }

    fn inode_mode(&self, oid: u64) -> Option<u32> {
        let items = self.fs_items();
        if let Ok(i) = items.binary_search_by(|(kk, _)| kk.cmp(&k(oid, T_INODE_ITEM, 0))) {
            let d = &items[i].1;
            if d.len() >= inode::LEN {
                return Some(get32(d, inode::MODE));
            }
        }
        None
    }

    fn make_inode_item(&self, size: u64, mode: u32, nlink: u32, nbytes: u64) -> Vec<u8> {
        let now = now_secs();
        let mut d = Vec::with_capacity(inode::LEN);
        put64(&mut d, self.new_gen); // generation
        put64(&mut d, self.new_gen); // transid
        put64(&mut d, size);
        put64(&mut d, nbytes);
        put64(&mut d, 0); // block_group
        put32(&mut d, nlink);
        put32(&mut d, 0); // uid
        put32(&mut d, 0); // gid
        put32(&mut d, mode);
        put64(&mut d, 0); // rdev
        put64(&mut d, 0); // flags
        put64(&mut d, 0); // sequence
        for _ in 0..4 {
            put64(&mut d, 0); // reserved
        }
        for _ in 0..4 {
            put64(&mut d, now);
            put32(&mut d, 0);
        }
        d
    }

    fn make_dir_entry(&self, loc: Key, ftype: u8, name: &str) -> Vec<u8> {
        super::dir_item_bytes(loc, self.new_gen, ftype, name.as_bytes())
    }

    pub(super) fn make_inode_ref(&self, index: u64, name: &[u8]) -> Vec<u8> {
        let mut d = Vec::with_capacity(10 + name.len());
        put64(&mut d, index);
        put16(&mut d, name.len() as u16);
        d.extend_from_slice(name);
        d
    }

    /// Adds a name to a directory: DIR_ITEM + DIR_INDEX + INODE_REF.
    fn add_dir_entry(&mut self, parent: u64, name: &str, loc: Key, ftype: u8) -> Result<()> {
        let index = self.next_dir_index(parent)?;
        let hash = name_hash(name.as_bytes()) as u64;
        let entry = self.make_dir_entry(loc, ftype, name);
        // names with the same hash share one item
        let mut same_hash = self
            .fs_item(k(parent, T_DIR_ITEM, hash))
            .unwrap_or_default();
        same_hash.extend_from_slice(&entry);
        // one item must fit a tree leaf (header 101 bytes, item header 25)
        let most = self.fs.node_size as usize - ONE_ITEM_OVERHEAD;
        if same_hash.len() > most {
            return Err(FsError::WriteRefused("too many names with the same hash in this folder".into()));
        }
        if loc.1 == T_INODE_ITEM
            && self.fs_item(k(loc.0, T_INODE_REF, parent)).is_some_and(|r| r.len() + 10 + name.len() > most)
        {
            return Err(FsError::WriteRefused("too many links to the file in this folder".into()));
        }
        self.tree_insert(self.tree, k(parent, T_DIR_ITEM, hash), same_hash);
        self.tree_insert(self.tree, k(parent, T_DIR_INDEX, index), entry);
        // Several names of one inode in one folder share the item. A
        // subvolume is referenced from the root tree instead.
        if loc.1 == T_INODE_ITEM {
            let mut iref = self
                .fs_item(k(loc.0, T_INODE_REF, parent))
                .unwrap_or_default();
            iref.extend_from_slice(&self.make_inode_ref(index, name.as_bytes()));
            self.tree_insert(self.tree, k(loc.0, T_INODE_REF, parent), iref);
        }
        self.bump_dir_size(parent, (name.len() * 2) as i64);
        self.mark(self.tree);
        Ok(())
    }

    fn fs_item(&self, key: Key) -> Option<Vec<u8>> {
        let items = self.fs_items();
        items
            .binary_search_by(|(kk, _)| kk.cmp(&key))
            .ok()
            .map(|i| items[i].1.clone())
    }

    /// Takes the entry called `name` out of an item that holds several
    /// (`header` bytes before each name, its length at `len_at`); the item
    /// goes away with its last entry.
    fn drop_name(&mut self, key: Key, header: usize, len_at: usize, name: &[u8]) {
        let Some(data) = self.fs_item(key) else {
            return;
        };
        let mut kept = Vec::with_capacity(data.len());
        // DIR_ITEM entries also carry data_len bytes after the name.
        if header == crate::fs_btrfs::DIR_ENTRY_HEADER {
            for e in crate::fs_btrfs::dir_items(&data).filter(|e| e.name != name) {
                kept.extend_from_slice(e.raw);
            }
        } else {
            for (head, n) in crate::fs_btrfs::named_records(&data, header, len_at).filter(|r| r.1 != name) {
                kept.extend_from_slice(head);
                kept.extend_from_slice(n);
            }
        }
        if kept.is_empty() {
            self.tree_remove(self.tree, key);
        } else {
            self.tree_insert(self.tree, key, kept);
        }
    }

    /// Takes the name `name` in `parent` out of the references of `child`
    /// (INODE_REF and INODE_EXTREF).
    fn drop_refs(&mut self, child: u64, parent: u64, name: &[u8]) {
        self.drop_name(k(child, T_INODE_REF, parent), INODE_REF_HEAD.0, INODE_REF_HEAD.1, name);
        // One EXTREF item can hold names in several folders.
        let extended: Vec<(Key, Vec<u8>)> = {
            let items = self.fs_items();
            let from = items.partition_point(|(kk, _)| *kk < k(child, T_INODE_EXTREF, 0));
            items[from..].iter().take_while(|(kk, _)| kk.0 == child && kk.1 == T_INODE_EXTREF).cloned().collect()
        };
        for (key, d) in extended {
            let records = || crate::fs_btrfs::named_records(&d, 18, 16);
            let gone = |r: &(&[u8], &[u8])| get64(r.0, 0) == parent && r.1 == name;
            if !records().any(|r| gone(&r)) {
                continue;
            }
            let mut kept = Vec::with_capacity(d.len());
            for (head, n) in records().filter(|r| !gone(r)) {
                kept.extend_from_slice(head);
                kept.extend_from_slice(n);
            }
            if kept.is_empty() {
                self.tree_remove(self.tree, key);
            } else {
                self.tree_insert(self.tree, key, kept);
            }
        }
    }

    /// Removes a name from a directory (DIR_ITEM, DIR_INDEX, INODE_REF/EXTREF).
    fn remove_dir_entry(&mut self, parent: u64, name: &str, child_oid: u64) -> Result<()> {
        // an index entry that cannot be read must not be left behind
        let idx = self.find_child(parent, name)?.map(|(_, idx)| idx);
        if let Some(idx) = idx {
            self.tree_remove(self.tree, k(parent, T_DIR_INDEX, idx));
        }
        let bytes = name.as_bytes();
        let hash = name_hash(bytes) as u64;
        self.drop_name(k(parent, T_DIR_ITEM, hash), DIR_NAME_HEAD.0, DIR_NAME_HEAD.1, bytes);
        self.drop_refs(child_oid, parent, bytes);
        self.bump_dir_size(parent, -(name.len() as i64 * 2));
        self.mark(self.tree);
        Ok(())
    }

    // ---- protected inodes ----------------------------------------------------

    fn inode_flags(&self, oid: u64) -> u64 {
        match self.fs_item(k(oid, T_INODE_ITEM, 0)) {
            Some(d) if d.len() >= inode::LEN => get64(&d, inode::FLAGS),
            _ => 0,
        }
    }

    fn inode_links(&self, oid: u64) -> u32 {
        match self.fs_item(k(oid, T_INODE_ITEM, 0)) {
            Some(d) if d.len() >= inode::LEN => get32(&d, inode::NLINK),
            _ => 1,
        }
    }

    fn check_can_add(&self, dir: u64) -> Result<()> {
        if self.inode_flags(dir) & INODE_IMMUTABLE != 0 {
            return Err(FsError::WriteRefused(
                crate::refusal::FOLDER_IMMUTABLE.into(),
            ));
        }
        Ok(())
    }

    fn check_can_change(&self, oid: u64) -> Result<()> {
        let flags = self.inode_flags(oid);
        if flags & INODE_IMMUTABLE != 0 {
            return Err(FsError::WriteRefused(crate::refusal::FILE_IMMUTABLE.into()));
        }
        if flags & INODE_APPEND != 0 {
            return Err(FsError::WriteRefused(
                crate::refusal::FILE_APPEND_ONLY.into(),
            ));
        }
        Ok(())
    }

    fn check_can_remove(&self, dir: u64, oid: u64) -> Result<()> {
        self.check_can_add(dir)?;
        if self.inode_flags(dir) & INODE_APPEND != 0 {
            return Err(FsError::WriteRefused(
                crate::refusal::FOLDER_APPEND_ONLY.into(),
            ));
        }
        self.check_can_change(oid)
    }

    fn bump_dir_size(&mut self, oid: u64, delta: i64) {
        let items = self.items_mut(self.tree);
        if let Ok(i) = items.binary_search_by(|(kk, _)| kk.cmp(&k(oid, T_INODE_ITEM, 0)))
            && items[i].1.len() >= inode::LEN {
                let size = get64(&items[i].1, inode::SIZE);
                let nsize = size.saturating_add_signed(delta);
                inode::set64(&mut items[i].1, inode::SIZE, nsize);
            }
        self.mark(self.tree);
    }

    // ---- data extents -------------------------------------------------------

    /// Whether a file of this length lives inside its tree item.
    fn is_inline(&self, len: u64) -> bool {
        len <= self.inline_max as u64 && len < u64::from(self.fs.sector_size)
    }

    /// Writes `len` bytes of `data` as extents of inode `oid`, from file
    /// offset 0. The extents go straight to free space, which nothing on the
    /// volume refers to until the commit.
    fn put_file_data(&mut self, oid: u64, len: u64, data: &mut dyn Read) -> Result<()> {
        let sector = u64::from(self.fs.sector_size);
        if len == 0 {
            return Ok(()); // an empty file has no extent item at all
        }
        // inline data must stay below one sector
        if self.is_inline(len) {
            let mut d = Vec::with_capacity(21 + len as usize);
            put64(&mut d, self.new_gen);
            put64(&mut d, len);
            d.push(0); // compression
            d.push(0); // encryption
            put16(&mut d, 0); // other_encoding
            d.push(0); // type = inline
            d.resize(21 + len as usize, 0);
            data.read_exact(&mut d[21..]).map_err(FsError::Io)?;
            self.tree_insert(self.tree, k(oid, T_EXTENT_DATA, 0), d);
            self.mark(self.tree);
            return Ok(());
        }
        let mut off = 0u64;
        let mut chunk = Vec::new();
        while off < len {
            let remaining = len - off;
            let mut best: u64 = 0;
            for b in &self.bgs {
                if b.flags & BG_DATA == 0 {
                    continue;
                }
                // What counts is what starts on a sector: a damaged free
                // space tree may have runs that do not.
                for &(s, l) in &b.free {
                    best = best.max((s + l).saturating_sub(s.next_multiple_of(sector)));
                }
            }
            // extents are sector-aligned; the final tail is rounded UP and
            // zero-padded (the file size keeps the exact length)
            let want = remaining.min(best).min(EXTENT_BYTES);
            let take = want.div_ceil(sector).min(best / sector) * sector;
            if take == 0 {
                return Err(FsError::WriteRefused(
                    "insufficient contiguous free space for a data extent".into(),
                ));
            }
            let logical = self.alloc_data(take)?;
            chunk.clear();
            chunk.resize(take as usize, 0);
            let c = remaining.min(take);
            data.read_exact(&mut chunk[..c as usize])
                .map_err(FsError::Io)?;
            self.fs.write_logical(logical, &chunk)?;
            let mut d = Vec::with_capacity(53);
            put64(&mut d, self.new_gen); // generation
            put64(&mut d, take); // ram_bytes
            d.push(0); // compression
            d.push(0); // encryption
            put16(&mut d, 0); // other_encoding
            d.push(1); // type = regular
            put64(&mut d, logical); // disk_bytenr
            put64(&mut d, take); // disk_num_bytes
            put64(&mut d, 0); // offset
            put64(&mut d, take); // num_bytes
            self.tree_insert(self.tree, k(oid, T_EXTENT_DATA, off), d);
            self.mark(self.tree);
            self.add_data_extent(logical, take);
            // checksums cover the padded extent content on disk
            if self.inode_flags(oid) & INODE_NODATASUM == 0 {
                self.add_data_csums(logical, &chunk)?;
            }
            off += c;
        }
        Ok(())
    }

    /// Removes all data of inode `oid`. The extents lose their references
    /// when the leaves that named them are released.
    fn remove_file_data(&mut self, oid: u64) {
        let tree = self.tree;
        self.items_mut(tree)
            .retain(|(kk, _)| kk.0 != oid || kk.1 != T_EXTENT_DATA);
        self.mark(self.tree);
    }

}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Stores (start, length, used) in the block group items.
fn set_usage(items: &mut Items, used: &[(u64, u64, u64)]) {
    for (key, data) in items.iter_mut() {
        if key.1 == T_BLOCK_GROUP_ITEM && data.len() >= 24
            && let Some((_, _, u)) = used.iter().find(|(s, l, _)| *s == key.0 && *l == key.2) {
                data[0..8].copy_from_slice(&u.to_le_bytes());
            }
    }
}

/// Extracts the ROOT_ITEM (bytenr, level) of root `rid` from the root tree.
fn root_of(root_items: &Items, rid: u64) -> Result<(u64, u8)> {
    let item = root_items
        .iter()
        .find(|(kk, _)| kk.0 == rid && kk.1 == KEY_ROOT_ITEM)
        .ok_or_else(|| FsError::Corrupt(format!("ROOT_ITEM {} missing", rid)))?;
    crate::fs_btrfs::root_item(&item.1).ok_or_else(|| FsError::Corrupt("truncated root item".into()))
}

/// Walks a tree collecting every block and every leaf item.
fn collect_tree(fs: &BtrfsFs, logical: u64, level: u8) -> Result<(Items, Vec<Block>)> {
    let mut out = Collected::default();
    collect_rec(fs, logical, level, None, false, &mut out)?;
    Ok((out.items, out.blocks))
}

/// A tree block for the write path: its checksum, its own address, its level
/// and, when the parent gave one, its generation.
fn checked_block(fs: &BtrfsFs, logical: u64, level: u8, generation: Option<u64>) -> Result<Vec<u8>> {
    let node = fs.read_node(logical)?;
    if node[H_LEVEL] != level || level > 7 {
        return Err(FsError::Corrupt("tree block at the wrong level".into()));
    }
    if get64(&node, H_BYTENR) != logical || generation.is_some_and(|g| get64(&node, H_GENERATION) != g) {
        return Err(FsError::Corrupt(format!("tree block {logical} is not the one its parent points to")));
    }
    Ok(node)
}

/// What a walk of a tree collects.
#[derive(Default)]
struct Collected {
    items: Items,
    blocks: Vec<Block>,
    seen: std::collections::HashSet<u64>,
}

fn collect_rec(
    fs: &BtrfsFs,
    logical: u64,
    level: u8,
    generation: Option<u64>,
    lazy_leaves: bool,
    out: &mut Collected,
) -> Result<()> {
    // Checksum, place, level and the generation the parent recorded: what is
    // written again from here must not carry damage into the new tree.
    let node = checked_block(fs, logical, level, generation)?;
    let key_at = |o: usize| (get64(&node, o), node[o + 8], get64(&node, o + 9));
    let nritems = get32(&node, H_NRITEMS) as usize;
    let mut block = Block {
        logical,
        level,
        generation: get64(&node, H_GENERATION),
        owner: get64(&node, H_OWNER),
        first: (0, 0, 0),
        items: Vec::new(),
        children: Vec::new(),
        unread: false,
    };
    if level == 0 {
        for i in 0..nritems {
            let o = HEADER_SIZE + i * LEAF_ITEM_SIZE;
            if o + LEAF_ITEM_SIZE > node.len() {
                return Err(FsError::Corrupt("leaf item out of bounds".into()));
            }
            let Some(data) = crate::fs_btrfs::leaf_data(&node, i) else {
                return Err(FsError::Corrupt("item data out of bounds".into()));
            };
            let key = key_at(o);
            if key.1 == T_INODE_ITEM && data.len() < inode::LEN {
                return Err(FsError::Corrupt(format!("inode item {} is shorter than {} bytes", key.0, inode::LEN)));
            }
            block.items.push((key, data.to_vec()));
        }
        block.first = block.items.first().map_or((0, 0, 0), |i| i.0);
        out.items.extend_from_slice(&block.items);
        out.blocks.push(block);
        return Ok(());
    }
    let mut generations = Vec::new();
    for i in 0..nritems {
        let o = HEADER_SIZE + i * NODE_PTR_SIZE;
        if o + NODE_PTR_SIZE > node.len() {
            return Err(FsError::Corrupt("key_ptr out of bounds".into()));
        }
        generations.push(get64(&node, o + 25));
        block.children.push((key_at(o), get64(&node, o + 17)));
    }
    block.first = block.children.first().map_or((0, 0, 0), |c| c.0);
    let pointers = block.children.clone();
    let owner = block.owner;
    let children: Vec<u64> = block.children.iter().map(|c| c.1).collect();
    // A tree block has one parent; a damaged tree that shares blocks would
    // be walked once per path to them.
    if !children.iter().all(|c| out.seen.insert(*c)) {
        return Err(FsError::Corrupt("a tree block is listed twice".into()));
    }
    out.blocks.push(block);
    if lazy_leaves && level == 1 {
        out.blocks.extend(pointers.into_iter().zip(generations).map(|((first, logical), generation)| Block {
            logical,
            level: 0,
            generation,
            owner,
            first,
            items: Vec::new(),
            children: Vec::new(),
            unread: true,
        }));
        return Ok(());
    }
    for (child, generation) in children.into_iter().zip(generations) {
        collect_rec(fs, child, level - 1, Some(generation), lazy_leaves, out)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_btrfs::crc32c::crc32c_seed;

    #[test]
    fn block_group_take_give() {
        let mut b = BlockGroup {
            start: 0,
            len: 100,
            used: 0,
            flags: BG_METADATA,
            fst_flags: 0,
            using_bitmaps: false,
            pinned: Vec::new(),
            free: vec![(0, 100)],
        };
        assert!(b.take(10, 10));
        assert_eq!(b.free, vec![(0, 10), (20, 80)]);
        assert!(!b.take(15, 10));
        // space that is already taken is not free either
        assert!(!b.take(12, 3));
        assert_eq!(b.free, vec![(0, 10), (20, 80)]);
        b.give(10, 10);
        assert_eq!(b.free, vec![(0, 100)]);
    }

    #[test]
    fn crc32c_seed_chain() {
        let a = crc32c_seed(b"1234", 0xFFFF_FFFF);
        let chained = crc32c_seed(b"56789", !a);
        assert_eq!(chained, crc32c(b"123456789"));
    }

    #[test]
    fn meta_item_layout() {
        let q = MetaNode {
            logical: 0x1234_5678,
            level: 2,
            owner: 5,
            first_key: DiskKey {
                objectid: 256,
                typ: 1,
                offset: 0,
            },
        };
        let (key, body) = meta_item(&q, true, 16384, 9);
        assert_eq!(key, (0x1234_5678, T_METADATA_ITEM, 2));
        assert_eq!(body.len(), 33);
        let (key2, body2) = meta_item(&q, false, 16384, 9);
        assert_eq!(key2, (0x1234_5678, T_EXTENT_ITEM, 16384));
        assert_eq!(body2.len(), 51);
    }
}
