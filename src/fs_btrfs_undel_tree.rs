//! Reading trees that may be old: every block is checked (checksum, own
//! address, the generation its parent expects, its level) and a block that
//! fails is skipped and counted, never trusted. The records the deleted file
//! search needs (inodes, names, file extents, extent items) are parsed here
//! too.

use crate::fs_btrfs::inode;
use crate::fs_btrfs::{dir_items, extref_names, leaf_data, ref_names, root_at, root_item};
use crate::disk::lax::le64;
use super::*;
use std::collections::HashSet;

pub(super) use crate::fs_btrfs::layout::{
    EXTENT_TREE_OBJECTID, KEY_DIR_ITEM, KEY_EXTENT_ITEM, KEY_INODE_EXTREF, KEY_INODE_REF, KEY_METADATA_ITEM,
};
use crate::fs_btrfs::layout::{H_BYTENR, H_GENERATION, H_LEVEL, H_NRITEMS, H_OWNER};
/// Offset of the four backup roots in the superblock.
pub(super) const SB_BACKUP_ROOTS: usize = 0xB2B;
const BACKUP_SIZE: usize = 168;

/// Where a tree starts. `gn` is the generation its root block must have.
#[derive(Clone, Copy, Debug)]
pub(super) struct Root {
    pub bytenr: u64,
    pub level: u8,
    pub gn: Option<u64>,
}

/// The fields of a tree block header.
pub(super) struct Header {
    pub bytenr: u64,
    pub gn: u64,
    pub owner: u64,
    pub nritems: usize,
    pub level: u8,
}

pub(super) fn header(node: &[u8]) -> Header {
    Header {
        bytenr: le64(node, H_BYTENR),
        gn: le64(node, H_GENERATION),
        owner: le64(node, H_OWNER),
        nritems: le32(node, H_NRITEMS) as usize,
        level: node[H_LEVEL],
    }
}

/// What a visitor answers.
#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum Flow {
    Go,
    Stop,
}

/// How a walk went.
#[derive(Default, Debug, Clone)]
pub(super) struct Stats {
    /// Blocks that could not be used (unreadable, bad checksum, not what the
    /// parent expected).
    pub bad: u32,
    /// Blocks read.
    pub nodes: u64,
    /// Inode ranges (first, last) that blocks missing from the walk could
    /// have held.
    pub gaps: Vec<(u64, u64)>,
}

/// What a walk does besides calling the visitor.
pub(super) struct Walk<'a> {
    /// Subtrees whose root is in this set (block, generation) are not entered.
    pub skip: Option<&'a HashSet<(u64, u64)>>,
    /// Remember every block visited (block, generation).
    pub record: Option<&'a mut HashSet<(u64, u64)>>,
    pub low: (u64, u8, u64),
    pub high: (u64, u8, u64),
    pub stats: Stats,
    /// Blocks already entered by the current walk: a damaged tree that
    /// shares blocks is not walked once per path to them.
    pub seen: HashSet<u64>,
    /// Blocks left to read; a walk never reads more.
    pub budget: u64,
    /// Told after each block; `false` stops the walk.
    pub tick: &'a mut dyn FnMut() -> bool,
}

impl<'a> Walk<'a> {
    pub fn new(tick: &'a mut dyn FnMut() -> bool) -> Walk<'a> {
        Walk {
            skip: None,
            record: None,
            low: (0, 0, 0),
            high: (u64::MAX, u8::MAX, u64::MAX),
            stats: Stats::default(),
            seen: HashSet::new(),
            budget: MAX_NODES,
            tick,
        }
    }
}

/// Most blocks one walk reads (a tree of 16 TiB of metadata is far below).
const MAX_NODES: u64 = 1 << 28;
const MAX_GAPS: usize = 1024;

fn order(k: &DiskKey) -> (u64, u8, u64) {
    (k.objectid, k.typ, k.offset)
}

impl BtrfsFs {
    /// A tree block that passes every check, or None.
    pub(super) fn node_ok(&self, logical: u64, gn: Option<u64>, level: Option<u8>) -> Option<Vec<u8>> {
        let node = self.read_node(logical).ok()?;
        let h = header(&node);
        let step = if h.level == 0 { 25 } else { 33 };
        if h.bytenr != logical
            || h.level > 7
            || gn.is_some_and(|g| h.gn != g)
            || level.is_some_and(|l| h.level != l)
            || h.nritems > (node.len() - Self::HEADER_ITEMS) / step
        {
            return None;
        }
        Some(node)
    }

    /// Calls `visit(key, data, generation of the leaf)` for every item of the
    /// tree from `root` inside the range of `w`, in key order.
    pub(super) fn walk_from(
        &self,
        root: Root,
        w: &mut Walk<'_>,
        visit: &mut dyn FnMut(&DiskKey, &[u8], u64),
    ) -> Flow {
        let before = w.stats.bad;
        w.seen.clear();
        let flow = self.walk_node(root.bytenr, root.gn, Some(root.level), w, visit);
        if w.stats.bad > before && w.stats.nodes == 0 {
            w.stats.gaps.push((0, u64::MAX));
        }
        flow
    }

    fn walk_node(
        &self,
        logical: u64,
        gn: Option<u64>,
        level: Option<u8>,
        w: &mut Walk<'_>,
        visit: &mut dyn FnMut(&DiskKey, &[u8], u64),
    ) -> Flow {
        if w.budget == 0 || !(w.tick)() {
            return Flow::Stop;
        }
        w.budget -= 1;
        if !w.seen.insert(logical) {
            w.stats.bad += 1;
            return Flow::Go;
        }
        let Some(node) = self.node_ok(logical, gn, level) else {
            w.stats.bad += 1;
            return Flow::Go;
        };
        w.stats.nodes += 1;
        let h = header(&node);
        if let Some(rec) = w.record.as_deref_mut() {
            rec.insert((logical, h.gn));
        }
        if h.level == 0 {
            for i in 0..h.nritems {
                let o = Self::HEADER_ITEMS + i * 25;
                let key = DiskKey::parse(&node, o);
                if order(&key) >= w.high {
                    break;
                }
                if order(&key) < w.low {
                    continue;
                }
                let Some(data) = leaf_data(&node, i) else {
                    w.stats.bad += 1;
                    continue;
                };
                visit(&key, data, h.gn);
            }
            return Flow::Go;
        }
        for i in 0..h.nritems {
            let o = Self::HEADER_ITEMS + i * 33;
            let key = DiskKey::parse(&node, o);
            if order(&key) >= w.high {
                break;
            }
            if i + 1 < h.nritems && order(&DiskKey::parse(&node, o + 33)) <= w.low {
                continue;
            }
            let (child, child_gen) = (le64(&node, o + 17), le64(&node, o + 25));
            if w.skip.is_some_and(|s| s.contains(&(child, child_gen))) {
                continue;
            }
            let before = w.stats.bad;
            if self.walk_node(child, Some(child_gen), Some(h.level - 1), w, visit) == Flow::Stop {
                return Flow::Stop;
            }
            if w.stats.bad > before && w.stats.gaps.len() < MAX_GAPS {
                let last = if i + 1 < h.nritems { DiskKey::parse(&node, o + 33).objectid } else { u64::MAX };
                w.stats.gaps.push((key.objectid, last));
            }
        }
        Flow::Go
    }

    /// The items of `root` with `low <= key < high`, copied (for small ranges).
    pub(super) fn items_in(&self, root: Root, low: (u64, u8, u64), high: (u64, u8, u64)) -> (Vec<(DiskKey, Vec<u8>)>, Stats) {
        let mut out = Vec::new();
        let mut go = || true;
        let mut w = Walk::new(&mut go);
        w.low = low;
        w.high = high;
        self.walk_from(root, &mut w, &mut |k, d, _| {
            out.push((*k, d.to_vec()));
        });
        (out, w.stats)
    }

    /// The last item with a key not above `key`.
    pub(super) fn seek_le(&self, root: Root, key: (u64, u8, u64)) -> Option<(DiskKey, Vec<u8>)> {
        let (mut logical, mut gn, mut level) = (root.bytenr, root.gn, Some(root.level));
        for _ in 0..9 {
            let node = self.node_ok(logical, gn, level)?;
            let h = header(&node);
            if h.level == 0 {
                let mut best = None;
                for i in 0..h.nritems {
                    let o = Self::HEADER_ITEMS + i * 25;
                    let k = DiskKey::parse(&node, o);
                    if order(&k) > key {
                        break;
                    }
                    best = Some((k, i));
                }
                let (k, o) = best?;
                return Some((k, leaf_data(&node, o)?.to_vec()));
            }
            let mut pick = None;
            for i in 0..h.nritems {
                let o = Self::HEADER_ITEMS + i * 33;
                if order(&DiskKey::parse(&node, o)) > key {
                    break;
                }
                pick = Some(o);
            }
            let o = pick?;
            logical = le64(&node, o + 17);
            gn = Some(le64(&node, o + 25));
            level = Some(h.level - 1);
        }
        None
    }

    /// The root of the current tree `tree`, with the generation of its root
    /// item, from the current root tree.
    pub(super) fn current_root(&self, tree: u64) -> Option<Root> {
        let items = self.items_in(
            Root { bytenr: self.root, level: self.root_level, gn: None },
            (tree, KEY_ROOT_ITEM, 0),
            (tree, KEY_ROOT_ITEM + 1, 0),
        );
        let (_, d) = items.0.into_iter().next_back()?;
        root_of(&d)
    }

    /// The superblock copy with the newest generation among the devices; one
    /// that cannot be read is passed over.
    fn newest_super(&self) -> Option<Vec<u8>> {
        let mut best: Option<Vec<u8>> = None;
        for dev in &self.devices {
            let mut sb = vec![0u8; 4096];
            if !dev.src.read_at(dev.base.saturating_add(SUPER_OFFSET), &mut sb).is_ok_and(|n| n == 4096) {
                continue;
            }
            if best.as_ref().is_none_or(|b| le64(&sb, SB_GENERATION) > le64(b, SB_GENERATION)) {
                best = Some(sb);
            }
        }
        best
    }

    /// The header fsid of this volume's tree blocks.
    pub(super) fn node_fsid(&self) -> Option<[u8; 16]> {
        let sb = self.newest_super()?;
        let at = if self.incompat & INCOMPAT_METADATA_UUID != 0 { 0x23B } else { 0x20 };
        let mut id = [0u8; 16];
        id.copy_from_slice(&sb[at..at + 16]);
        Some(id)
    }

    /// The backup roots of the superblock that holds the newest generation.
    pub(super) fn backup_roots(&self) -> Vec<Backup> {
        self.newest_super().map_or_else(Vec::new, |sb| {
            (0..4)
                .filter_map(|i| Backup::parse(&sb[SB_BACKUP_ROOTS + i * BACKUP_SIZE..SB_BACKUP_ROOTS + (i + 1) * BACKUP_SIZE]))
                .collect()
        })
    }
}

/// One of the four backup roots: the trees of an earlier commit.
#[derive(Clone, Copy, Debug)]
pub(super) struct Backup {
    pub tree: Root,
    pub csum: Option<Root>,
}

impl Backup {
    fn parse(b: &[u8]) -> Option<Backup> {
        let (root, gn) = (le64(b, 0), le64(b, 8));
        if root == 0 || gn == 0 {
            return None;
        }
        let csum = (le64(b, 80) != 0).then(|| Root { bytenr: le64(b, 80), level: b[157], gn: Some(le64(b, 88)) });
        Some(Backup { tree: Root { bytenr: root, level: b[152], gn: Some(gn) }, csum })
    }
}

/// The tree a ROOT_ITEM names.
pub(super) fn root_of(d: &[u8]) -> Option<Root> {
    root_item(d).map(|(bytenr, level)| Root { bytenr, level, gn: Some(le64(d, root_at::GENERATION)) })
}

/// A ROOT_ITEM, as far as the search needs it.
#[derive(Clone, Debug)]
pub(super) struct RootInfo {
    pub tree: u64,
    pub root: Root,
    pub refs: u32,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub otransid: u64,
}

/// The subvolumes a root tree lists.
pub(super) fn subvolumes(items: &[(DiskKey, Vec<u8>)]) -> Vec<RootInfo> {
    let mut out = Vec::new();
    for (k, d) in items {
        let is_fs = k.objectid == FS_TREE_OBJECTID || (FIRST_FREE_OBJECTID..=u64::MAX - 256).contains(&k.objectid);
        if k.typ != KEY_ROOT_ITEM || !is_fs || d.len() < 311 {
            continue;
        }
        let Some(root) = root_of(d) else {
            continue;
        };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&d[root_at::UUID..root_at::UUID + 16]);
        let mut parent_uuid = [0u8; 16];
        parent_uuid.copy_from_slice(&d[263..279]);
        out.push(RootInfo {
            tree: k.objectid,
            root,
            refs: le32(d, root_at::REFS),
            uuid,
            parent_uuid,
            otransid: le64(d, 303),
        });
    }
    out
}

/// What an INODE_ITEM says.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct InodeInfo {
    pub gn: u64,
    pub transid: u64,
    pub size: u64,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub flags: u64,
    pub atime: u64,
    pub ctime: u64,
    pub mtime: u64,
}

pub(super) const INODE_NODATACOW: u64 = crate::fs_btrfs::INODE_NODATACOW;

pub(super) fn parse_inode(d: &[u8]) -> Option<InodeInfo> {
    (d.len() >= inode::LEN).then(|| InodeInfo {
        gn: le64(d, inode::GENERATION),
        transid: le64(d, inode::TRANSID),
        size: le64(d, inode::SIZE),
        nlink: le32(d, inode::NLINK),
        uid: le32(d, inode::UID),
        gid: le32(d, inode::GID),
        mode: le32(d, inode::MODE),
        flags: le64(d, inode::FLAGS),
        atime: le64(d, 112),
        ctime: le64(d, 124),
        mtime: le64(d, 136),
    })
}

/// The data of one file extent item.
#[derive(Clone, Debug)]
pub(super) enum Body {
    /// Kept in the leaf (compressed or not).
    Inline(Vec<u8>),
    /// A range of an extent on disk; `prealloc` ranges read as zeros.
    Data {
        prealloc: bool,
        bytenr: u64,
        disk_len: u64,
        skip: u64,
        num: u64,
    },
    /// An encoding this build does not read (encryption, other encoding).
    Unreadable,
}

/// One file extent item.
#[derive(Clone, Debug)]
pub(super) struct Ext {
    pub off: u64,
    pub gn: u64,
    pub ram: u64,
    pub comp: u8,
    pub body: Body,
}

impl Ext {
    /// Bytes of the file this item covers.
    pub fn span(&self) -> u64 {
        match &self.body {
            Body::Inline(_) => self.ram,
            Body::Data { num, .. } => *num,
            Body::Unreadable => 0,
        }
    }
}

pub(super) fn parse_extent(off: u64, d: &[u8]) -> Option<Ext> {
    if d.len() < 21 {
        return None;
    }
    let (gn, ram, comp) = (le64(d, 0), le64(d, 8), d[16]);
    let encoded = d[17] != 0 || le16(d, 18) != 0;
    let body = match d[20] {
        0 if !encoded => Body::Inline(d[21..].to_vec()),
        // the ends of the range in the file and in the extent must fit
        1 | 2 if !encoded && d.len() >= 53 && off.checked_add(le64(d, 45)).is_some() && le64(d, 37).checked_add(le64(d, 45)).is_some() => Body::Data {
            prealloc: d[20] == 2,
            bytenr: le64(d, 21),
            disk_len: le64(d, 29),
            skip: le64(d, 37),
            num: le64(d, 45),
        },
        _ => Body::Unreadable,
    };
    Some(Ext { off, gn, ram, comp, body })
}

/// The (parent folder, name) pairs of an INODE_REF item.
pub(super) fn inode_refs(parent: u64, d: &[u8]) -> Vec<(u64, Vec<u8>)> {
    ref_names(d).map(|(_, n)| (parent, n.to_vec())).collect()
}

/// The (parent folder, name) pairs of an INODE_EXTREF item.
pub(super) fn inode_extrefs(d: &[u8]) -> Vec<(u64, Vec<u8>)> {
    extref_names(d).map(|(p, _, n)| (p, n.to_vec())).collect()
}

/// The entries of a DIR_ITEM or DIR_INDEX item: (inode named, name).
pub(super) fn dir_names(d: &[u8]) -> Vec<(u64, Vec<u8>)> {
    dir_items(d)
        .filter(|e| e.loc.typ == KEY_INODE_ITEM)
        .map(|e| (e.loc.objectid, e.name.to_vec()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_items() {
        let mut d = vec![0u8; 53];
        d[0] = 7;
        d[8] = 4;
        d[20] = 1;
        d[21] = 9;
        d[29] = 8;
        d[45] = 4;
        let e = parse_extent(100, &d).expect("parsed");
        assert_eq!((e.off, e.gn, e.ram, e.span()), (100, 7, 4, 4));
        assert!(matches!(e.body, Body::Data { bytenr: 9, disk_len: 8, prealloc: false, .. }));
        d[17] = 1;
        assert!(matches!(parse_extent(0, &d).expect("parsed").body, Body::Unreadable));
        assert!(parse_extent(0, &d[..20]).is_none());
        let mut inline = vec![0u8; 21];
        inline[8] = 3;
        inline.extend_from_slice(b"abc");
        let e = parse_extent(0, &inline).expect("inline");
        assert!(matches!(&e.body, Body::Inline(b) if b == b"abc"));
        assert_eq!(e.span(), 3);
        // A data item that stops short is not read.
        d[17] = 0;
        assert!(matches!(parse_extent(0, &d[..40]).expect("parsed").body, Body::Unreadable));
    }

    #[test]
    fn names_stop_at_the_end() {
        let mut d = Vec::new();
        d.extend_from_slice(&1u64.to_le_bytes());
        d.extend_from_slice(&3u16.to_le_bytes());
        d.extend_from_slice(b"abc");
        assert_eq!(inode_refs(256, &d), vec![(256, b"abc".to_vec())]);
        assert!(inode_refs(256, &d[..12]).is_empty());
        assert!(inode_extrefs(&d).is_empty());
        let item = dir_item_bytes((300, KEY_INODE_ITEM, 0), 1, 1, b"name");
        assert_eq!(dir_names(&item), vec![(300, b"name".to_vec())]);
        assert!(dir_names(&item[..33]).is_empty());
    }

    #[test]
    fn backup_roots_need_a_root() {
        assert!(Backup::parse(&[0u8; 168]).is_none());
        let mut b = [0u8; 168];
        b[0] = 5;
        b[8] = 2;
        let r = Backup::parse(&b).expect("backup");
        assert_eq!((r.tree.bytenr, r.tree.gn), (5, Some(2)));
        assert!(r.csum.is_none());
    }
}
