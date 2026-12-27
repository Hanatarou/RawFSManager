//! Where the deleted file search of APFS finds records of files that are not
//! in the current tree: a walk of any file-system tree (the current one, a
//! snapshot, an older checkpoint), the checkpoint descriptor area, and the
//! leaf nodes left in free space and in the unused bytes of live nodes.

use crate::disk::lax::{le16, le32, le64};
use super::super::container::Container;
use super::super::obj::*;
use super::super::volume::{
    self, Extent, INO_EXT_NAME, Volume, XattrData, parse_drec, parse_extent, parse_xattr, xfields,
};
use crate::fs_core::Result;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Most tree nodes read in one walk.
pub(super) const MAX_NODES: usize = 1 << 22;
/// Most records of one kind kept from one source.
pub(super) const MAX_RECS: usize = 1 << 20;
/// Most older checkpoints looked at.
pub(super) const MAX_CHECKPOINTS: usize = 64;
/// First inode number of user files.
pub(super) const FIRST_USER_INO: u64 = super::super::ops::MIN_USER_INO;
/// Bytes of an inode value without its extended fields.
const INODE_FIXED: usize = 0x5c;
/// 2001-01-01 and 2100-01-01 in nanoseconds since 1970: what a time of a
/// real inode lies between (or is zero).
const T_MIN: u64 = 978_307_200_000_000_000;
const T_MAX: u64 = 4_102_444_800_000_000_000;

/// The inodes that exist in the current tree.
#[derive(Default)]
pub(super) struct Live {
    pub inos: HashSet<u64>,
    pub privs: HashSet<u64>,
}

impl Live {
    /// Whether the inode (or the data stream) is still in the tree.
    pub fn has(&self, ino: u64, private_id: u64) -> bool {
        self.inos.contains(&ino) || (private_id == ino && self.privs.contains(&private_id))
    }
}

/// Visits every leaf record of the file-system tree of `vol`. A node that
/// cannot be read, or is newer than the tree, is skipped and the result says
/// so (`true` = damaged); only the root must be readable.
pub(super) fn walk(c: &Container, vol: &Volume, visit: &mut dyn FnMut(&[u8], &[u8])) -> Result<bool> {
    walk_leaves(c, vol, &mut |_, n| {
        for i in 0..n.recs.len() {
            visit(n.key(i), n.val(i));
        }
    })
}

/// [`walk`], a whole leaf at a time: its raw block and its parsed records.
fn walk_leaves(c: &Container, vol: &Volume, visit: &mut dyn FnMut(&[u8], &NodeView<'_>)) -> Result<bool> {
    let mut stack = vec![vol.root_oid];
    let mut seen: HashSet<u64> = HashSet::new();
    let mut damaged = false;
    let mut first = true;
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        if seen.len() > MAX_NODES {
            return Ok(true);
        }
        let raw = vol.resolve(c, oid).and_then(|a| c.object(a, Some(oid)));
        let b = match raw {
            Ok(b) => b,
            Err(e) if first => return Err(e),
            Err(_) => {
                damaged = true;
                continue;
            }
        };
        first = false;
        let h = header(&b);
        let is_node = h.otype & OBJ_TYPE_MASK == OBJ_BTREE_NODE || h.otype & OBJ_TYPE_MASK == OBJ_BTREE;
        if is_node && h.xid > vol.xid {
            damaged = true;
            continue;
        }
        let Ok(n) = parse_node_ro(&b) else {
            damaged = true;
            continue;
        };
        if n.is_leaf() {
            visit(&b, &n);
        } else {
            (0..n.recs.len()).for_each(|i| stack.push(n.child(i)));
        }
    }
    Ok(damaged)
}

/// The inodes and data streams of the current tree.
pub(super) fn live_set(c: &Container, vol: &Volume) -> Result<Live> {
    let mut live = Live::default();
    walk(c, vol, &mut |k, v| {
        let (id, t) = key_head(k);
        if t == T_INODE && v.len() >= INODE_FIXED && live.inos.len() < MAX_RECS * 4 {
            live.inos.insert(id);
            live.privs.insert(le64(v, 8));
        }
    })?;
    Ok(live)
}

/// What a source (tree, snapshot, older checkpoint) holds of files that are
/// not live: inode values and the names of directory records.
#[derive(Default)]
pub(super) struct Gathered {
    /// Inode number -> (xid of the source, inode value).
    pub inodes: BTreeMap<u64, (u64, Vec<u8>)>,
    /// Child inode -> (parent, name).
    pub drecs: HashMap<u64, (u64, Vec<u8>)>,
    /// Some node could not be read.
    pub damaged: bool,
}

/// Gathers the records of files of `vol` that are not in `live`.
pub(super) fn gather(c: &Container, vol: &Volume, live: &Live) -> Result<Gathered> {
    let mut g = Gathered::default();
    let hashed = vol.hashed;
    let xid = vol.xid;
    g.damaged = walk(c, vol, &mut |k, v| {
        let (id, t) = key_head(k);
        if t == T_INODE && v.len() >= INODE_FIXED && id >= FIRST_USER_INO {
            if !live.has(id, le64(v, 8)) && g.inodes.len() < MAX_RECS {
                g.inodes.insert(id, (xid, v.to_vec()));
            }
        } else if t == T_DIR_REC
            && let Some(d) = parse_drec(k, v, hashed)
            && !live.inos.contains(&d.ino)
            && g.drecs.len() < MAX_RECS
        {
            g.drecs.insert(d.ino, (id, d.name));
        }
    })?;
    Ok(g)
}

/// The superblocks of the older checkpoints in the descriptor area, newest
/// first (distinct transaction ids, older than the one in use).
pub(super) fn older_checkpoints(c: &Container) -> Vec<Vec<u8>> {
    let blocks = le32(&c.nxsb, 0x68);
    if blocks & 0x8000_0000 != 0 {
        return Vec::new();
    }
    let base = le64(&c.nxsb, 0x70);
    let mut found: Vec<(u64, Vec<u8>)> = Vec::new();
    for i in 0..u64::from(blocks).min(4096) {
        let Ok(b) = c.read_blocks(base + i, 1) else { continue };
        let h = header(&b);
        if &b[32..36] == super::super::container::NX_MAGIC
            && h.otype & OBJ_TYPE_MASK == OBJ_NX_SUPERBLOCK
            && h.xid < c.xid
            && checksum_ok(&b)
        {
            found.push((h.xid, b));
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    found.dedup_by_key(|f| f.0);
    found.truncate(MAX_CHECKPOINTS);
    found.into_iter().map(|f| f.1).collect()
}

/// The volume with object id `oid` as the checkpoint `nxsb` had it. Fails
/// when anything it needs (object map, volume superblock) has been
/// overwritten since: every object is verified by its checksum and id.
pub(super) fn volume_at(c: &Container, nxsb: &[u8], oid: u64) -> Result<Volume> {
    let xid = header(nxsb).xid;
    let at = le64(nxsb, 0xa0);
    let om = c.object(at, Some(at))?;
    if header(&om).otype & OBJ_TYPE_MASK != OBJ_OMAP {
        return Err(corrupt("older container object map"));
    }
    let tree = le64(&om, 0x30);
    c.object(tree, Some(tree))?;
    let (flags, _, paddr) = c
        .omap_lookup(tree, oid, xid)?
        .ok_or_else(|| corrupt("volume missing from the older object map"))?;
    if flags & volume::OMAP_VAL_DELETED != 0 {
        return Err(corrupt("volume deleted in the older checkpoint"));
    }
    let sb = c.object(paddr, Some(oid))?.to_vec();
    if header(&sb).xid > xid {
        return Err(corrupt("volume superblock newer than its checkpoint"));
    }
    Volume::from_super(c, sb, paddr, oid, xid, true)
}

/// The name in an inode value (its name field), when it has one.
pub(super) fn inode_name(v: &[u8]) -> Option<String> {
    xfields(v, INODE_FIXED)
        .into_iter()
        .find(|x| x.0 == INO_EXT_NAME)
        .and_then(|x| {
            let end = x.2.iter().position(|&b| b == 0).unwrap_or(x.2.len());
            std::str::from_utf8(&x.2[..end]).ok().filter(|s| !s.is_empty()).map(str::to_string)
        })
}

/// Records of a source that is only loose leaf nodes: no tree ties them.
#[derive(Default)]
pub(super) struct Loose {
    /// Inode number -> (xid of the node, inode value).
    pub inodes: HashMap<u64, (u64, Vec<u8>)>,
    /// The private ids of `inodes`.
    privs: HashSet<u64>,
    /// Data stream id -> inode value found without its key (the number is
    /// then unknown).
    pub keyless: HashMap<u64, Vec<u8>>,
    pub drecs: HashMap<u64, (u64, u64, Vec<u8>)>,
    pub exts: HashMap<u64, BTreeMap<u64, (u64, Extent)>>,
    pub xattrs: HashMap<(u64, Vec<u8>), (u64, Vec<u8>)>,
    count: usize,
}

impl Loose {
    /// Takes the records of a leaf node (`xid` is the one of the node) that
    /// do not belong to live files, and the inode values in its unused bytes.
    pub fn add_leaf(&mut self, raw: &[u8], n: &NodeView<'_>, xid: u64, live: &Live, hashed: bool) {
        for i in 0..n.recs.len() {
            if self.count >= MAX_RECS {
                return;
            }
            let (k, v) = (n.key(i), n.val(i));
            let (id, t) = key_head(k);
            match t {
                T_INODE if v.len() >= INODE_FIXED && id >= FIRST_USER_INO && !live.has(id, le64(v, 8)) => {
                    self.put_inode(id, xid, v);
                }
                T_DIR_REC => {
                    if let Some(d) = parse_drec(k, v, hashed)
                        && !live.inos.contains(&d.ino)
                        && self.drecs.get(&d.ino).is_none_or(|o| o.0 < xid)
                    {
                        self.drecs.insert(d.ino, (xid, id, d.name));
                        self.count += 1;
                    }
                }
                T_FILE_EXTENT if !live.privs.contains(&id) => {
                    if let Some(e) = parse_extent(k, v) {
                        let m = self.exts.entry(id).or_default();
                        if m.get(&e.off).is_none_or(|o| o.0 < xid) {
                            m.insert(e.off, (xid, e));
                            self.count += 1;
                        }
                    }
                }
                T_XATTR if k.len() > 10 && !live.inos.contains(&id) => {
                    let mut name = k[10..].to_vec();
                    if name.last() == Some(&0) {
                        name.pop();
                    }
                    let key = (id, name);
                    if self.xattrs.get(&key).is_none_or(|o| o.0 < xid) {
                        self.xattrs.insert(key, (xid, v.to_vec()));
                        self.count += 1;
                    }
                }
                _ => {}
            }
        }
        for v in unreferenced_inodes(raw, n) {
            let private_id = le64(&v, 8);
            if !live.privs.contains(&private_id)
                && !self.privs.contains(&private_id)
                && self.keyless.len() < MAX_RECS
            {
                self.keyless.entry(private_id).or_insert(v);
            }
        }
    }

    fn put_inode(&mut self, id: u64, xid: u64, v: &[u8]) {
        if self.inodes.get(&id).is_none_or(|o| o.0 < xid) {
            self.inodes.insert(id, (xid, v.to_vec()));
            if v.len() >= 16 {
                self.privs.insert(le64(v, 8));
            }
            self.count += 1;
        }
    }
}

/// Whether `v` (at least the fixed part of an inode value) is an inode that
/// a person could have made: file or folder, times that are real, and
/// extended fields that add up and carry a name.
pub(super) fn plausible_inode(v: &[u8]) -> Option<usize> {
    if v.len() < INODE_FIXED + 4 {
        return None;
    }
    let mode = le16(v, 0x50);
    if !matches!(mode & 0xf000, 0x4000 | 0x8000) {
        return None;
    }
    let (parent, private_id) = (le64(v, 0), le64(v, 8));
    if parent == 0 || parent >= 1 << 40 || !(FIRST_USER_INO..1 << 40).contains(&private_id) {
        return None;
    }
    if (0x10..0x30).step_by(8).any(|o| {
        let t = le64(v, o);
        t != 0 && !(T_MIN..T_MAX).contains(&t)
    }) {
        return None;
    }
    let n = usize::from(le16(v, INODE_FIXED));
    let used = usize::from(le16(v, INODE_FIXED + 2));
    if n == 0 || n > 16 || used == 0 || used > 2048 || INODE_FIXED + 4 + used > v.len() {
        return None;
    }
    let mut sum = 0usize;
    for i in 0..n {
        sum += usize::from(le16(v, INODE_FIXED + 4 + i * 4 + 2)).div_ceil(8) * 8;
    }
    if INODE_FIXED + 4 + n * 4 + sum != INODE_FIXED + 4 + used {
        return None;
    }
    let total = INODE_FIXED + 4 + used;
    let name = inode_name(&v[..total])?;
    (!name.contains('/') && !name.chars().any(char::is_control)).then_some(total)
}

/// Inode values found in the bytes of a leaf node that no record uses.
fn unreferenced_inodes(raw: &[u8], n: &NodeView<'_>) -> Vec<Vec<u8>> {
    let mut used = vec![false; raw.len()];
    let mut mark = |s: usize, l: usize| {
        for u in used.iter_mut().skip(s).take(l) {
            *u = true;
        }
    };
    mark(0, NODE_HEADER);
    let toc = NODE_HEADER + usize::from(le16(raw, 0x28));
    mark(toc, usize::from(le16(raw, 0x2a)));
    for &(ks, kl, vs, vl) in &n.recs {
        mark(ks, kl);
        mark(vs, vl);
    }
    if n.is_root() {
        mark(raw.len().saturating_sub(INFO_SIZE), INFO_SIZE);
    }
    let mut out = Vec::new();
    let mut o = NODE_HEADER;
    while o + INODE_FIXED + 4 <= raw.len() {
        if used[o] || !matches!(le16(raw, o + 0x50) & 0xf000, 0x4000 | 0x8000) {
            o += 1;
            continue;
        }
        match plausible_inode(&raw[o..]) {
            Some(len) if used[o..o + len].iter().all(|u| !u) => {
                out.push(raw[o..o + len].to_vec());
                o += len;
            }
            _ => o += 1,
        }
    }
    out
}

/// The unreferenced inode values of every leaf of the live tree.
pub(super) fn live_slack(c: &Container, vol: &Volume, live: &Live, loose: &mut Loose) -> Result<()> {
    walk_leaves(c, vol, &mut |b, n| {
        for v in unreferenced_inodes(b, n) {
            let private_id = le64(&v, 8);
            if !live.privs.contains(&private_id) && loose.keyless.len() < MAX_RECS {
                loose.keyless.entry(private_id).or_insert(v);
            }
        }
    })?;
    Ok(())
}

/// The transaction of a block that is a verified file-system tree node.
pub(super) fn leaf_in(c: &Container, raw: &[u8]) -> Option<u64> {
    let h = header(raw);
    (h.otype & OBJ_TYPE_MASK == OBJ_BTREE_NODE && h.subtype == OBJ_FSTREE && h.xid <= c.xid && checksum_ok(raw))
        .then_some(h.xid)
}

/// The extents of data stream `id` and the value of attribute `name` of
/// inode `ino`, from a tree or from loose records.
pub(super) enum Provider<'a> {
    Tree(&'a Container, &'a Volume),
    Loose(&'a Loose),
}

impl Provider<'_> {
    pub fn extents(&self, id: u64) -> Result<Vec<Extent>> {
        match self {
            Provider::Tree(c, v) => v.extents_between(c, id, 0, u64::MAX),
            Provider::Loose(l) => Ok(l
                .exts
                .get(&id)
                .map(|m| m.values().map(|x| x.1).collect())
                .unwrap_or_default()),
        }
    }

    pub fn xattr(&self, ino: u64, name: &str) -> Result<Option<XattrData>> {
        match self {
            Provider::Tree(c, v) => v.xattr(c, ino, name),
            Provider::Loose(l) => l
                .xattrs
                .get(&(ino, name.as_bytes().to_vec()))
                .map(|x| parse_xattr(&x.1))
                .transpose(),
        }
    }
}
