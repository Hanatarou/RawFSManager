//! The changes the APFS writer makes inside one transaction: files,
//! folders, links, names, owners, marks and extended attributes.
//!
//! Every function works on the in-memory copy of the file-system and
//! extent reference trees held by the [`Txn`]; nothing reaches the disk
//! before the commit, except file data written to blocks that are free in
//! the checkpoint on disk.

use crate::disk::{le16, le32, le64};
use super::obj::*;
use super::volume::{lookup_drec,
    self, DirRec, PRIV_DIR_INO, ROOT_DIR_INO, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, drec_key,
    extent_key, parse_drec, parse_extent, xattr_key,
};
use super::write::Txn;
use crate::fs_core::{FsError, OnTarget, Result};
use std::collections::BTreeMap;
use std::io::Read;

#[path = "fs_apfs_stats.rs"]
mod stats;

const MAX_NAME: usize = 255;
const MAX_LINK_TARGET: usize = 1023;
const MAX_LINKS: u32 = 0xffff;
/// First object id handed to files (the ones below are reserved).
pub(super) const MIN_USER_INO: u64 = 16;

const XF_DO_NOT_COPY: u8 = 0x02;
const XF_CHILDREN_INHERIT: u8 = 0x08;
const XF_SYSTEM_FIELD: u8 = 0x20;

const INODE_MAINTAIN_DIR_STATS: u64 = 0x2;
const INODE_DIR_STATS_ORIGIN: u64 = 0x4;
const INODE_HAS_SECURITY_EA: u64 = 0x40;
const INODE_BEING_TRUNCATED: u64 = 0x80;
const INODE_HAS_FINDER_INFO: u64 = 0x100;
const INODE_IS_SPARSE: u64 = 0x200;
const INODE_ACTIVE_FILE_TRIMMED: u64 = 0x800;
const INODE_PINNED_MAIN: u64 = 0x1000;
const INODE_PINNED_TIER2: u64 = 0x2000;
/// Volume roles whose files macOS pins to the main device, Fusion or not.
const ROLE_VM: u16 = 0x8;
const ROLE_PREBOOT: u16 = 0x10;
const INODE_HAS_RSRC_FORK: u64 = 0x4000;
const INODE_NO_RSRC_FORK: u64 = 0x8000;
const INODE_SPILLEDOVER: u64 = 0x10000;
const INODE_HAS_UNCOMPRESSED_SIZE: u64 = 0x40000;
/// The file is purgeable: a record in the purgeable folder names it.
pub(crate) const INODE_IS_PURGEABLE: u64 = 0x80000;
/// A purgeable file with several names (its flags are also in an extended field).
pub(crate) const INODE_WANTS_PURGEABLE: u64 = 0x100000;
/// On a folder: files made in it, or moved into it, become purgeable (set by
/// `apfs.util -m -pdir`; the flags they get are in the folder's extended
/// field 15, as macOS wrote them).
const INODE_PURGEABLE_CHILDREN: u64 = 0x0200_0000;
/// Number of the folder that holds the records of purgeable files.
pub(crate) const PURGEABLE_DIR_INO: u64 = 7;
/// Extended field of an inode with the purgeable flags.
pub(crate) const INO_EXT_PURGEABLE: u8 = 15;
/// In the purgeable record: the file has more than one name.
const PURGE_MULTI: u16 = 0x1000;
/// In the extended field: the file was marked purgeable.
const PURGE_MARKED: u64 = 0x10000;
/// Inode flags whose bookkeeping this writer does not do.
const INODE_UNHANDLED: u64 = INODE_BEING_TRUNCATED
    | INODE_ACTIVE_FILE_TRIMMED
    | INODE_SPILLEDOVER;

const XATTR_FS_OWNED: u16 = 0x4;
const XATTR_MAX_EMBEDDED: usize = 3804;
const SECURITY_XATTR: &str = "com.apple.system.Security";
pub const POSIX_ACL_ACCESS: &str = "system.posix_acl_access";
pub const POSIX_ACL_DEFAULT: &str = "system.posix_acl_default";
const FINDER_INFO_XATTR: &str = "com.apple.FinderInfo";

const KIND_NEW: u64 = 1;
const KIND_UPDATE: u64 = 2;
const PEXT_LEN_MASK: u64 = 0x0fff_ffff_ffff_ffff;
/// `J_FILE_EXTENT_CRYPTO_EMBEDDED` (bit 56 of a file extent's length word).
const FILE_EXTENT_CRYPTO_EMBEDDED: u64 = 1 << 56;
const OWNER_INVALID: u64 = u64::MAX;
/// Blocks read from the source and written at a time.
const BATCH_BLOCKS: usize = 256;
/// Most blocks asked of the allocator at a time.
const MAX_RUN: u64 = 32768;

use super::write::refuse;

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(refuse(format!("invalid name '{name}'")));
    }
    if name.len() > MAX_NAME {
        return Err(refuse("name too long"));
    }
    if name.contains('\0') || name.contains('/') {
        return Err(refuse("names cannot contain '/' or NUL"));
    }
    Ok(())
}

/// Deepest folder nesting followed on a volume (a loop in a damaged one
/// stops here).
const MAX_TREE_DEPTH: usize = 4096;

/// The directory record type of a mode.
fn dtype(mode: u16) -> u16 {
    (mode >> 12) & 0xf
}

// ======================= inode records =======================

/// An inode record being changed: the fixed part and the extended fields.
struct Ino {
    ino: u64,
    v: Vec<u8>,
    xf: Vec<(u8, u8, Vec<u8>)>,
}

impl Ino {
    fn parse(ino: u64, raw: &[u8]) -> Result<Ino> {
        // past the fixed part comes a count of two bytes, or nothing
        if raw.len() < 0x5c || raw.len() == 0x5d {
            return Err(corrupt(format!("inode {ino} record too short")));
        }
        let mut xf = Vec::new();
        if raw.len() > 0x5c {
            let n = usize::from(le16(raw, 0x5c));
            let list = volume::xfields(raw, 0x5c);
            if list.len() != n {
                return Err(corrupt(format!("inode {ino} has damaged extended fields")));
            }
            xf = list
                .into_iter()
                .map(|(t, f, d)| (t, f, d.to_vec()))
                .collect();
        }
        Ok(Ino {
            ino,
            v: raw[..0x5c].to_vec(),
            xf,
        })
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut out = self.v.clone();
        if self.xf.is_empty() {
            return Ok(out);
        }
        let used: usize = self.xf.iter().map(|x| x.2.len().div_ceil(8) * 8).sum();
        if used > usize::from(u16::MAX) {
            return Err(refuse("the extended fields of the inode are too large"));
        }
        out.extend_from_slice(&(self.xf.len() as u16).to_le_bytes());
        out.extend_from_slice(&(used as u16).to_le_bytes());
        for (t, f, d) in &self.xf {
            out.push(*t);
            out.push(*f);
            out.extend_from_slice(&(d.len() as u16).to_le_bytes());
        }
        for (_, _, d) in &self.xf {
            out.extend_from_slice(d);
            out.resize(out.len() + d.len().div_ceil(8) * 8 - d.len(), 0);
        }
        Ok(out)
    }

    fn u64(&self, o: usize) -> u64 {
        le64(&self.v, o)
    }
    fn set64(&mut self, o: usize, x: u64) {
        put64(&mut self.v, o, x);
    }
    fn parent(&self) -> u64 {
        self.u64(0)
    }
    fn private_id(&self) -> u64 {
        self.u64(8)
    }
    fn flags(&self) -> u64 {
        self.u64(0x30)
    }
    fn set_flags(&mut self, f: u64) {
        self.set64(0x30, f);
    }
    /// Link count of a file, child count of a folder.
    fn count(&self) -> u32 {
        le32(&self.v, 0x38)
    }
    fn set_count(&mut self, n: u32) {
        put32(&mut self.v, 0x38, n);
    }
    fn bsd(&self) -> u32 {
        le32(&self.v, 0x44)
    }
    fn mode(&self) -> u16 {
        le16(&self.v, 0x50)
    }
    fn is_dir(&self) -> bool {
        self.mode() & S_IFMT == S_IFDIR
    }
    fn is_reg(&self) -> bool {
        self.mode() & S_IFMT == S_IFREG
    }

    fn xf(&self, t: u8) -> Option<&[u8]> {
        self.xf.iter().find(|x| x.0 == t).map(|x| &x.2[..])
    }
    fn set_xf(&mut self, t: u8, flags: u8, d: Vec<u8>) {
        match self.xf.iter_mut().find(|x| x.0 == t) {
            Some(x) => {
                x.1 = flags;
                x.2 = d;
            }
            None => self.xf.push((t, flags, d)),
        }
    }
    fn drop_xf(&mut self, t: u8) {
        self.xf.retain(|x| x.0 != t);
    }
    fn set_name(&mut self, parent: u64, name: &[u8]) {
        self.set64(0, parent);
        let mut n = name.to_vec();
        n.push(0);
        self.set_xf(volume::INO_EXT_NAME, XF_DO_NOT_COPY, n);
    }
    /// (size, allocated size) of the data stream.
    fn dstream(&self) -> Option<(u64, u64)> {
        self.xf(volume::INO_EXT_DSTREAM)
            .filter(|d| d.len() >= 16)
            .map(|d| (le64(d, 0), le64(d, 8)))
    }
    /// Id of the folder statistics record this inode is counted in.
    fn stats_key(&self) -> Option<u64> {
        if self.flags() & INODE_MAINTAIN_DIR_STATS == 0 {
            return None;
        }
        self.xf(volume::INO_EXT_DIR_STATS_KEY)
            .filter(|d| d.len() >= 8)
            .map(|d| le64(d, 0))
    }
    /// Counts the inode in the statistics record `key` (or in none).
    fn set_stats_key(&mut self, key: Option<u64>) {
        if let Some(k) = key {
            self.set_flags(self.flags() | INODE_MAINTAIN_DIR_STATS);
            self.set_xf(
                volume::INO_EXT_DIR_STATS_KEY,
                XF_DO_NOT_COPY | XF_SYSTEM_FIELD,
                k.to_le_bytes().to_vec(),
            );
        } else {
            self.set_flags(self.flags() & !(INODE_MAINTAIN_DIR_STATS | INODE_DIR_STATS_ORIGIN));
            self.drop_xf(volume::INO_EXT_DIR_STATS_KEY);
        }
    }
    /// What a file adds to the total size of folder statistics: its
    /// allocated bytes minus the sparse ones.
    fn stats_size(&self) -> i64 {
        if self.is_dir() {
            return 0;
        }
        let alloc = self.dstream().map_or(0, |d| d.1);
        let sparse = self
            .xf(volume::INO_EXT_SPARSE_BYTES)
            .filter(|d| d.len() >= 8)
            .map_or(0, |d| le64(d, 0));
        // Both come from the disk: kept inside what the statistics add up.
        i64::try_from(alloc.saturating_sub(sparse)).unwrap_or(i64::MAX)
    }
    fn touch(&mut self, now: u64, modified: bool) {
        if modified {
            self.set64(0x18, now);
        }
        self.set64(0x20, now);
    }
}

/// A directory record value with an optional sibling id.
fn drec_value(ino: u64, now: u64, mode: u16, sibling: Option<u64>) -> Vec<u8> {
    let mut v = Vec::with_capacity(0x12 + 16);
    v.extend_from_slice(&ino.to_le_bytes());
    v.extend_from_slice(&now.to_le_bytes());
    v.extend_from_slice(&dtype(mode).to_le_bytes());
    if let Some(s) = sibling {
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&8u16.to_le_bytes());
        v.extend_from_slice(&[volume::DREC_EXT_SIBLING_ID, 0]);
        v.extend_from_slice(&8u16.to_le_bytes());
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

/// Refuses a name record with fields this program does not know: writing it
/// again would drop them.
fn check_drec_fields(v: &[u8]) -> Result<()> {
    if v.len() < 0x16 {
        return Ok(());
    }
    let list = volume::xfields(v, 0x12);
    if list.len() != usize::from(le16(v, 0x12)) || list.iter().any(|x| x.0 != volume::DREC_EXT_SIBLING_ID) {
        return Err(refuse("the name record has fields this program does not know"));
    }
    Ok(())
}

fn sibling_key(ino: u64, sib: u64) -> Vec<u8> {
    let mut k = key_bytes(ino, T_SIBLING_LINK);
    k.extend_from_slice(&sib.to_le_bytes());
    k
}

fn sibling_value(parent: u64, name: &[u8]) -> Vec<u8> {
    let mut v = parent.to_le_bytes().to_vec();
    v.extend_from_slice(&((name.len() + 1) as u16).to_le_bytes());
    v.extend_from_slice(name);
    v.push(0);
    v
}

/// The xdata of a stream attribute: its id and its j_dstream.
fn xattr_stream_value(id: u64, size: u64, alloced: u64, crypto: u64) -> Vec<u8> {
    let mut v = vec![0u8; 4 + 0x30];
    put16(&mut v, 0, volume::XATTR_DATA_STREAM);
    put16(&mut v, 2, 0x30);
    put64(&mut v, 4, id);
    put64(&mut v, 12, size);
    put64(&mut v, 20, alloced);
    put64(&mut v, 28, crypto);
    v
}

/// A `j_dstream_t`; `crypto` is its `default_crypto_id` (0, or `CRYPTO_SW_ID`
/// on a volume with a volume key).
fn dstream_field(size: u64, alloced: u64, crypto: u64) -> Vec<u8> {
    let mut d = vec![0u8; 40];
    put64(&mut d, 0, size);
    put64(&mut d, 8, alloced);
    put64(&mut d, 16, crypto);
    d
}

/// Reads until `buf` is full; fails if the source ends first.
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match r.read(&mut buf[done..]) {
            Ok(0) => {
                return Err(FsError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the data ended before its announced length",
                )));
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// A run of a data stream being written: logical block, physical block
/// (0 for a hole) and length in blocks.
#[derive(Clone, Copy)]
struct Run {
    lblock: u64,
    pblock: u64,
    blocks: u64,
}

/// What lies below a folder that moves, as far as folder statistics go.
#[derive(Default)]
struct MoveWalk {
    count: i64,
    size: i64,
    rekey: Vec<u64>,
    nested: Vec<u64>,
}

impl Txn<'_> {
    // ---------------- lookups ----------------

    fn load(&mut self, ino: u64) -> Result<Ino> {
        let raw = self
            .get(&key_bytes(ino, T_INODE))?
            .ok_or_else(|| corrupt(format!("inode {ino} is missing")))?;
        Ino::parse(ino, &raw)
    }

    fn store(&mut self, i: &Ino) -> Result<()> {
        self.put(key_bytes(i.ino, T_INODE), i.encode()?)
    }

    /// The directory record of `name` in `dir`, matched the way the volume
    /// compares names.
    fn find(&mut self, dir: u64, name: &[u8]) -> Result<Option<DirRec>> {
        let (hashed, fold) = (self.vol().hashed, self.vol().fold);
        lookup_drec(self, (dir, name), (hashed, fold), |t, k| t.get(k), |t, probe, visit| t.scan_from(probe, visit))
    }

    /// The inode a path names (the volume root for no components).
    fn walk(&mut self, comps: &[String]) -> Result<u64> {
        let mut at = ROOT_DIR_INO;
        for (n, c) in comps.iter().enumerate() {
            if n > 0 && !self.load(at)?.is_dir() {
                return Err(FsError::NotADirectory(comps[..n].join("/")));
            }
            at = self
                .find(at, c.as_bytes())?
                .ok_or_else(|| FsError::NotFound(comps[..=n].join("/")))?
                .ino;
        }
        Ok(at)
    }

    /// (folder, last name, its record if it exists) of a path.
    fn place(&mut self, comps: &[String]) -> Result<(u64, String, Option<DirRec>)> {
        let (name, dirs) = comps
            .split_last()
            .ok_or_else(|| refuse("the root folder cannot be changed this way"))?;
        let dir = self.walk(dirs)?;
        if !self.load(dir)?.is_dir() {
            return Err(FsError::NotADirectory(dirs.join("/")));
        }
        let rec = self.find(dir, name.as_bytes())?;
        Ok((dir, name.clone(), rec))
    }

    // ---------------- safety checks ----------------

    fn check_handled(&self, i: &Ino) -> Result<()> {
        if i.flags() & INODE_UNHANDLED != 0 {
            return Err(refuse(format!(
                "inode {} uses features this writer does not maintain (flags {:#x})",
                i.ino,
                i.flags() & INODE_UNHANDLED
            )));
        }
        Ok(())
    }

    fn check_can_add(&mut self, dir: u64) -> Result<Ino> {
        let d = self.load(dir)?;
        if !d.is_dir() {
            return Err(FsError::NotADirectory(format!("inode {dir}")));
        }
        if dir == PRIV_DIR_INO {
            return Err(refuse("the private folder cannot be changed"));
        }
        self.check_handled(&d)?;
        if d.bsd() & (volume::UF_IMMUTABLE | volume::SF_IMMUTABLE) != 0 {
            return Err(refuse(crate::refusal::FOLDER_IMMUTABLE));
        }
        Ok(d)
    }

    fn check_can_change(&self, i: &Ino) -> Result<()> {
        self.check_handled(i)?;
        if i.bsd() & (volume::UF_IMMUTABLE | volume::SF_IMMUTABLE) != 0 {
            return Err(refuse(crate::refusal::FILE_IMMUTABLE));
        }
        if i.bsd() & (volume::UF_APPEND | volume::SF_APPEND) != 0 {
            return Err(refuse(crate::refusal::FILE_APPEND_ONLY));
        }
        Ok(())
    }

    fn check_can_remove(&mut self, dir: u64, i: &Ino) -> Result<()> {
        let d = self.check_can_add(dir)?;
        if d.bsd() & (volume::UF_APPEND | volume::SF_APPEND) != 0 {
            return Err(refuse(crate::refusal::FOLDER_APPEND_ONLY));
        }
        self.check_can_change(i)
    }

    // ---------------- names ----------------

    fn count_kind(&mut self, i: &Ino, d: i64) {
        match i.mode() & S_IFMT {
            S_IFREG => self.files += d,
            S_IFDIR if i.ino >= MIN_USER_INO => self.dirs += d,
            S_IFDIR => {}
            S_IFLNK => self.symlinks += d,
            _ => self.other += d,
        }
    }

    /// Changes the child count of a folder and stamps its times.
    fn bump_dir(&mut self, dir: u64, d: i64) -> Result<()> {
        let mut i = self.load(dir)?;
        let n = i64::from(i.count()) + d;
        if n < 0 || n > i64::from(u32::MAX) {
            return Err(corrupt(format!("folder {dir} child count")));
        }
        i.set_count(n as u32);
        i.touch(self.now, true);
        self.store(&i)
    }

    fn add_drec(
        &mut self,
        dir: u64,
        name: &str,
        ino: u64,
        mode: u16,
        sib: Option<u64>,
    ) -> Result<()> {
        let v = self.vol();
        let k = drec_key(dir, name.as_bytes(), v.hashed, v.fold);
        let val = drec_value(ino, self.now, mode, sib);
        self.put(k, val)?;
        self.bump_dir(dir, 1)
    }

    fn remove_drec(&mut self, dir: u64, d: &DirRec) -> Result<()> {
        if !self.remove(&d.key)? {
            return Err(corrupt("directory record vanished"));
        }
        self.bump_dir(dir, -1)
    }

    /// Makes the inode's name and parent those of its lowest sibling link
    /// (its primary link), when it has sibling links.
    fn fix_primary(&mut self, i: &mut Ino) -> Result<()> {
        let start = key_bytes(i.ino, T_SIBLING_LINK);
        let head = key_head(&start);
        let keep = move |k: &[u8]| key_head(k) == head;
        let first = self.range(&start, &keep)?.into_iter().next();
        if let Some((_, v)) = first {
            if v.len() < 11 {
                return Err(corrupt("sibling link record too short"));
            }
            let len = usize::from(le16(&v, 8));
            let name = v
                .get(10..10 + len)
                .ok_or_else(|| corrupt("sibling link name"))?;
            let name = name.strip_suffix(&[0]).unwrap_or(name).to_vec();
            i.set_name(le64(&v, 0), &name);
        }
        Ok(())
    }

    fn new_inode(&mut self, parent: &Ino, name: &str, mode: u16) -> Ino {
        let id = self.new_obj_id();
        let now = self.now;
        let mut v = vec![0u8; 0x5c];
        put64(&mut v, 0, parent.ino);
        put64(&mut v, 8, id);
        for o in [0x10, 0x18, 0x20, 0x28] {
            put64(&mut v, o, now);
        }
        // macOS pins everything in the Preboot and VM volumes to the main device.
        let role = le16(&self.vol().sb, 0x3c4);
        let pinned = if role == ROLE_PREBOOT || role == ROLE_VM {
            INODE_PINNED_MAIN
        } else {
            0
        };
        put64(&mut v, 0x30, INODE_NO_RSRC_FORK | pinned);
        put32(&mut v, 0x38, u32::from(mode & S_IFMT != S_IFDIR));
        put32(&mut v, 0x48, le32(&parent.v, 0x48));
        put32(&mut v, 0x4c, le32(&parent.v, 0x4c));
        put16(&mut v, 0x50, mode);
        let mut i = Ino {
            ino: id,
            v,
            xf: Vec::new(),
        };
        i.set_name(parent.ino, name.as_bytes());
        if let Some(k) = parent.stats_key() {
            i.set_stats_key(Some(k));
        }
        i
    }

    /// The folder and name where something new is to be created.
    fn new_place(&mut self, comps: &[String]) -> Result<(Ino, String)> {
        let (dir, name, rec) = self.place(comps)?;
        check_name(&name)?;
        if rec.is_some() {
            return Err(refuse(format!("'{name}' already exists")));
        }
        let d = self.check_can_add(dir)?;
        Ok((d, name))
    }

    // ---------------- data streams and extents ----------------

    /// Splits the physical extent record `(k, v)` in two at block `div`.
    fn split_phys(&mut self, k: Vec<u8>, v: Vec<u8>, div: u64) -> Result<()> {
        let start = key_head(&k).0;
        let word = le64(&v, 0);
        let len = word & PEXT_LEN_MASK;
        if div <= start || div >= start + len {
            return Err(corrupt("physical extent split outside the extent"));
        }
        let mut first = v.clone();
        put64(&mut first, 0, (word & !PEXT_LEN_MASK) | (div - start));
        let mut second = v;
        put64(
            &mut second,
            0,
            (word & !PEXT_LEN_MASK) | (start + len - div),
        );
        self.extref_put(k, first)?;
        self.extref_put(key_bytes(div, T_EXTENT), second)
    }

    /// Drops one reference to every block of `start..end`. Ranges that a
    /// snapshot still holds (no record of its own in the live extent
    /// reference tree) get an UPDATE record with a reference count of -1
    /// and are never freed; blocks only the live volume uses are freed with
    /// their last reference.
    fn put_phys_range(&mut self, start: u64, end: u64) -> Result<()> {
        let mut end = end;
        let mut steps = 0u32;
        while end > start {
            steps += 1;
            if steps > 1 << 20 {
                return Err(corrupt("physical extent references do not settle"));
            }
            let found = self.extref_get_le(&key_bytes(end - 1, T_EXTENT))?;
            let Some((k, v)) = found.filter(|(k, v)| key_head(k).1 == T_EXTENT && v.len() >= 20)
            else {
                self.add_update(start, end)?;
                return Ok(());
            };
            let rs = key_head(&k).0;
            let word = le64(&v, 0);
            let rend = rs + (word & PEXT_LEN_MASK);
            if rend < end {
                // The top of the range lies in a snapshot's extent.
                let from = rend.max(start);
                self.add_update(from, end)?;
                end = from;
                continue;
            }
            if rend > end {
                self.split_phys(k, v, end)?;
                continue;
            }
            if rs < start {
                self.split_phys(k, v, start)?;
                continue;
            }
            let Some(refcnt) = le32(&v, 16).checked_sub(1) else {
                return Err(corrupt("extent reference with a count of zero"));
            };
            if refcnt == 0 {
                self.extref_remove(&k)?;
                if word >> 60 == KIND_NEW {
                    self.free_data(rs, rend - rs);
                }
            } else {
                let mut v = v;
                put32(&mut v, 16, refcnt);
                self.extref_put(k, v)?;
            }
            end = rs;
        }
        Ok(())
    }

    /// Records one dropped reference to `start..end`, blocks that only a
    /// snapshot's extent reference tree describes.
    fn add_update(&mut self, start: u64, end: u64) -> Result<()> {
        let mut v = vec![0u8; 20];
        put64(&mut v, 0, (end - start) | KIND_UPDATE << 60);
        put64(&mut v, 8, OWNER_INVALID);
        put32(&mut v, 16, u32::MAX);
        self.extref_put(key_bytes(start, T_EXTENT), v)
    }

    /// Removes every extent of stream `id`, dropping its physical extents.
    fn drop_extents(&mut self, id: u64) -> Result<()> {
        let start = key_bytes(id, T_FILE_EXTENT);
        let head = key_head(&start);
        let keep = move |k: &[u8]| key_head(k) == head;
        // The blocks already dropped for this stream: a stream counts once
        // for each physical extent however many file extents point into it.
        let mut done = crate::ranges::Ranges::default();
        for (k, v) in self.range(&start, &keep)? {
            let e = parse_extent(&k, &v).ok_or_else(|| corrupt("file extent record"))?;
            // An extent of an encrypted volume names its tweak itself (the
            // crypto id, flagged as embedded): nothing else refers to it,
            // so dropping it drops its encryption. Elsewhere an extent that
            // claims a crypto state is not understood.
            if self.xts.is_none() && (e.crypto != 0 || le64(&v, 0) >> 56 & 1 != 0) {
                return Err(refuse("encrypted extents are not supported"));
            }
            self.remove(&k)?;
            if e.pblock != 0 {
                let bs = self.c().bs as u64;
                let end = e.pblock.checked_add(e.len.div_ceil(bs)).ok_or_else(|| corrupt("extent out of range"))?;
                for (s, t) in done.take_new(e.pblock, end) {
                    self.put_phys_range(s, t)?;
                }
            }
        }
        Ok(())
    }

    /// Drops the inode's reference to its data stream; true when the
    /// stream is shared (a clone) and so stays.
    fn release_dstream(&mut self, i: &Ino) -> Result<bool> {
        let id = i.private_id();
        let key = key_bytes(id, T_DSTREAM_ID);
        match self.get(&key)? {
            Some(v) if v.len() >= 4 && le32(&v, 0) > 1 => {
                let mut v = v;
                let n = le32(&v, 0) - 1;
                put32(&mut v, 0, n);
                self.put(key, v)?;
                return Ok(true);
            }
            Some(_) => {
                self.remove(&key)?;
            }
            None => {}
        }
        self.drop_extents(id)?;
        Ok(false)
    }

    /// `default_crypto_id` of the data streams made now.
    fn default_crypto(&self) -> u64 {
        if self.xts.is_some() { volume::CRYPTO_SW_ID } else { 0 }
    }

    /// An encrypted volume keeps the crypto state of its volume key
    /// (`CRYPTO_SW_ID`) in the file-system tree, one record whose reference
    /// count macOS leaves at one however many files there are. A volume that
    /// lacks it (made by another tool) gets it before the first data is
    /// written, so every stream's `default_crypto_id` has its record.
    fn ensure_crypto_state(&mut self) -> Result<()> {
        if self.xts.is_none() {
            return Ok(());
        }
        let key = key_bytes(volume::CRYPTO_SW_ID, T_CRYPTO_STATE);
        if self.get(&key)?.is_none() {
            // refcnt 1, then wrapped_crypto_state_t of zeros (no key data)
            let mut v = vec![0u8; 24];
            put32(&mut v, 0, 1);
            self.put(key, v)?;
        }
        Ok(())
    }

    /// Records one run of a stream: the file extent and, for data, its
    /// physical extent.
    fn put_run(&mut self, id: u64, r: Run) -> Result<()> {
        let bs = self.c().bs as u64;
        let mut v = vec![0u8; 24];
        put64(&mut v, 0, r.blocks * bs);
        put64(&mut v, 8, r.pblock);
        if self.xts.is_some() && r.pblock != 0 {
            // As macOS writes them on a volume with one key: the crypto id
            // is the number of the extent's first block and the record says
            // it is embedded (J_FILE_EXTENT_CRYPTO_EMBEDDED); the tweak of
            // each 512 byte unit is then its number on the disk.
            put64(&mut v, 0, (r.blocks * bs) | FILE_EXTENT_CRYPTO_EMBEDDED);
            put64(&mut v, 16, r.pblock);
        }
        self.put(extent_key(id, r.lblock * bs), v)?;
        if r.pblock != 0 {
            let mut p = vec![0u8; 20];
            put64(&mut p, 0, r.blocks | KIND_NEW << 60);
            put64(&mut p, 8, id);
            put32(&mut p, 16, 1);
            self.extref_put(key_bytes(r.pblock, T_EXTENT), p)?;
        }
        Ok(())
    }

    /// Writes `len` bytes from `data` as stream `id`; blocks of zeros
    /// become holes when `holes` is set. Returns (allocated size, bytes
    /// in holes).
    fn write_stream(
        &mut self,
        id: u64,
        len: u64,
        data: &mut dyn Read,
        holes: bool,
    ) -> Result<(u64, u64)> {
        let bs = self.c().bs;
        let nblocks = len.div_ceil(bs as u64);
        self.ensure_crypto_state()?;
        if nblocks + super::write::META_RESERVE > self.space.free_blocks().saturating_add(self.space.free_tier2()) {
            return Err(refuse("not enough free space in the container"));
        }
        let mut buf = vec![0u8; BATCH_BLOCKS * bs];
        let mut lblock = 0u64;
        let mut cur: Option<Run> = None;
        let mut reserve = (0u64, 0u64);
        let mut sparse = 0u64;
        while lblock < nblocks {
            let take = (nblocks - lblock).min(BATCH_BLOCKS as u64) as usize;
            let bytes = (len - lblock * bs as u64).min((take * bs) as u64) as usize;
            buf[..take * bs].fill(0);
            read_full(data, &mut buf[..bytes])?;
            // Physical runs of this batch: (first block, first index, count).
            let mut writes: Vec<(u64, usize, usize)> = Vec::new();
            for i in 0..take {
                let l = lblock + i as u64;
                let blk = &buf[i * bs..(i + 1) * bs];
                let zero = holes && blk.iter().all(|&b| b == 0);
                let p = if zero {
                    sparse += bs as u64;
                    0
                } else {
                    if reserve.1 == 0 {
                        reserve = self.alloc_data((nblocks - l).min(MAX_RUN))?;
                    }
                    let p = reserve.0;
                    reserve = (reserve.0 + 1, reserve.1 - 1);
                    match writes.last_mut() {
                        Some(w) if w.0 + w.2 as u64 == p && w.1 + w.2 == i => w.2 += 1,
                        _ => writes.push((p, i, 1)),
                    }
                    p
                };
                cur = match cur {
                    Some(mut r)
                        if (p == 0) == (r.pblock == 0) && (p == 0 || r.pblock + r.blocks == p) =>
                    {
                        r.blocks += 1;
                        Some(r)
                    }
                    other => {
                        if let Some(r) = other {
                            self.put_run(id, r)?;
                        }
                        Some(Run {
                            lblock: l,
                            pblock: p,
                            blocks: 1,
                        })
                    }
                };
            }
            for (p, i, n) in writes {
                self.write_data(p, &buf[i * bs..(i + n) * bs])?;
            }
            lblock += take as u64;
        }
        if let Some(r) = cur {
            self.put_run(id, r)?;
        }
        if reserve.1 > 0 {
            self.release_data(reserve.0, reserve.1)?;
        }
        Ok((nblocks * bs as u64, sparse))
    }

    // ---------------- extended attributes ----------------

    fn xattr_flag(name: &str) -> u64 {
        match name {
            volume::RSRC_XATTR => INODE_HAS_RSRC_FORK,
            SECURITY_XATTR => INODE_HAS_SECURITY_EA,
            FINDER_INFO_XATTR => INODE_HAS_FINDER_INFO,
            _ => 0,
        }
    }

    /// Removes an attribute record (and its stream); false if absent.
    fn drop_xattr(&mut self, i: &mut Ino, name: &str) -> Result<bool> {
        let k = xattr_key(i.ino, name.as_bytes());
        let Some(v) = self.get(&k)? else {
            return Ok(false);
        };
        if let volume::XattrData::Stream { id, .. } = volume::parse_xattr(&v)? {
            self.drop_extents(id)?;
        }
        self.remove(&k)?;
        match Self::xattr_flag(name) {
            0 => {}
            INODE_HAS_RSRC_FORK => {
                i.set_flags((i.flags() & !INODE_HAS_RSRC_FORK) | INODE_NO_RSRC_FORK);
            }
            f => i.set_flags(i.flags() & !f),
        }
        Ok(true)
    }

    fn put_xattr(&mut self, i: &mut Ino, name: &str, value: &[u8], flags: u16) -> Result<()> {
        let k = xattr_key(i.ino, name.as_bytes());
        let bs = self.c().bs;
        // the record shares its node with the table of contents (64 bytes at
        // least), and a root also with the tree information
        let room = bs - NODE_HEADER - INFO_SIZE - 64;
        let v = if value.len() <= XATTR_MAX_EMBEDDED && k.len() + 4 + value.len() <= room {
            let mut v = Vec::with_capacity(4 + value.len());
            v.extend_from_slice(&(volume::XATTR_DATA_EMBEDDED | flags).to_le_bytes());
            v.extend_from_slice(&(value.len() as u16).to_le_bytes());
            v.extend_from_slice(value);
            v
        } else {
            let id = self.new_obj_id();
            let mut r: &[u8] = value;
            let (alloced, _) = self.write_stream(id, value.len() as u64, &mut r, false)?;
            let crypto = self.default_crypto();
            let mut v = xattr_stream_value(id, value.len() as u64, alloced, crypto);
            put16(&mut v, 0, volume::XATTR_DATA_STREAM | flags);
            v
        };
        self.put(k, v)?;
        match Self::xattr_flag(name) {
            0 => {}
            INODE_HAS_RSRC_FORK => {
                i.set_flags((i.flags() & !INODE_NO_RSRC_FORK) | INODE_HAS_RSRC_FORK);
            }
            f => i.set_flags(i.flags() | f),
        }
        Ok(())
    }

    // ---------------- removal ----------------

    /// Removes a name; the inode goes with its last name.
    fn unlink(&mut self, dir: u64, d: &DirRec) -> Result<()> {
        self.remove_drec(dir, d)?;
        let mut i = self.load(d.ino)?;
        if let Some(sib) = d.sibling {
            self.remove(&sibling_key(i.ino, sib))?;
            self.remove(&key_bytes(sib, T_SIBLING_MAP))?;
        }
        if !i.is_dir() && i.count() > 1 {
            if d.sibling.is_none() {
                return Err(corrupt(format!(
                    "hard link of inode {} without sibling records",
                    i.ino
                )));
            }
            let oldp = i.parent();
            i.set_count(i.count() - 1);
            self.fix_primary(&mut i)?;
            if i.parent() != oldp {
                self.stats_follow(&mut i, oldp)?;
            }
            self.purge_links(&mut i)?;
            i.touch(self.now, false);
            return self.store(&i);
        }
        if i.is_dir() && i.count() != 0 {
            return Err(refuse(crate::refusal::FOLDER_NOT_EMPTY));
        }
        if i.is_dir() {
            // a count of zero over entries that are there would orphan them
            let from = key_bytes(i.ino, T_DIR_REC);
            let head = key_head(&from);
            if !self.range_limit(&from, &move |k: &[u8]| key_head(k) == head, 1)?.is_empty() {
                return Err(corrupt("a folder holds entries its count does not show"));
            }
        }
        // The last name: every record of the inode goes.
        if i.flags() & INODE_IS_PURGEABLE != 0
            && let Some((k, _)) = self.purge_drec(i.ino)? {
                self.remove(&k)?;
            }
        if i.stats_key().is_some() {
            self.stats_delta(dir, -1, -i.stats_size())?;
        }
        if i.flags() & INODE_DIR_STATS_ORIGIN != 0 {
            // The folder that kept statistics of its own takes them along.
            if let Some(k) = i.stats_key() {
                self.ds.remove(&k);
                self.remove(&key_bytes(k, T_DIR_STATS))?;
            }
        }
        let start = key_bytes(i.ino, 0);
        let ino = i.ino;
        let keep = move |k: &[u8]| key_head(k).0 == ino;
        for (k, v) in self.range(&start, &keep)? {
            match key_head(&k).1 {
                T_INODE => {}
                T_XATTR => {
                    if let volume::XattrData::Stream { id, .. } = volume::parse_xattr(&v)? {
                        self.drop_extents(id)?;
                    }
                    self.remove(&k)?;
                }
                T_SIBLING_LINK => {
                    self.remove(&k)?;
                    if k.len() >= 16 {
                        self.remove(&key_bytes(le64(&k, 8), T_SIBLING_MAP))?;
                    }
                }
                // The data stream is dropped below, through the private id.
                T_DSTREAM_ID | T_FILE_EXTENT => {}
                t => return Err(refuse(format!("inode {ino} has records of type {t}"))),
            }
        }
        if i.dstream().is_some()
            || self
                .get(&key_bytes(i.private_id(), T_DSTREAM_ID))?
                .is_some()
        {
            self.release_dstream(&i)?;
        }
        self.remove(&key_bytes(ino, T_INODE))?;
        self.count_kind(&i, -1);
        Ok(())
    }

    /// Removes a folder's contents, depth first, with a stack of its own (a
    /// hostile image can nest folders deeper than the call stack allows).
    fn empty_dir(&mut self, dir: u64) -> Result<()> {
        // (folder being emptied, the record that names it in its parent,
        // the key to go on from)
        let first = |d: u64| key_bytes(d, T_DIR_REC);
        let mut open: Vec<(u64, Option<DirRec>, Vec<u8>)> = vec![(dir, None, first(dir))];
        let hashed = self.vol().hashed;
        while let Some((cur, _, from)) = open.last() {
            let (cur, from) = (*cur, from.clone());
            if open.len() > MAX_TREE_DEPTH {
                return Err(refuse("folders nested too deep"));
            }
            let head = key_head(&from);
            let keep = move |k: &[u8]| key_head(k) == head;
            // A batch at a time keeps memory bounded in huge folders.
            let batch: Vec<(Vec<u8>, DirRec)> = self
                .range_limit(&from, &keep, 1024)?
                .into_iter()
                .map(|(k, v)| parse_drec(&k, &v, hashed).map(|d| (k, d)).ok_or_else(|| corrupt("damaged directory record")))
                .collect::<Result<_>>()?;
            if batch.is_empty() {
                // Empty now: it goes, from the folder that holds it.
                if let Some((_, Some(rec), _)) = open.pop() {
                    let parent = open.last().map_or(dir, |p| p.0);
                    self.unlink(parent, &rec)?;
                }
                continue;
            }
            for (key, d) in batch {
                let i = self.load(d.ino)?;
                self.check_can_remove(cur, &i)?;
                // What sorts before this record is gone: the folder is not
                // scanned again from its start.
                if let Some(top) = open.last_mut() {
                    top.2 = key;
                }
                if i.is_dir() {
                    // Down into it; the rest of this batch is read again later.
                    open.push((i.ino, Some(d), first(i.ino)));
                    break;
                }
                self.unlink(cur, &d)?;
            }
        }
        Ok(())
    }

    // ---------------- operations ----------------

    pub fn write_file(&mut self, comps: &[String], len: u64, data: &mut dyn Read) -> Result<()> {
        let (dir, name, rec) = self.place(comps)?;
        check_name(&name)?;
        let mut old_size = 0i64;
        let created = rec.is_none();
        let mut i = if let Some(d) = rec {
            let mut i = self.load(d.ino)?;
            if i.is_dir() {
                return Err(FsError::NotAFile(comps.join("/")));
            }
            old_size = i.stats_size();
            if !i.is_reg() {
                return Err(refuse("only regular files can be overwritten"));
            }
            self.check_can_change(&i)?;
            if i.flags() & (INODE_IS_PURGEABLE | INODE_WANTS_PURGEABLE) != 0 {
                self.purge_forget(&mut i)?;
            }
            if i.bsd() & volume::UF_COMPRESSED != 0 {
                self.drop_xattr(&mut i, volume::DECMPFS_XATTR)?;
                self.drop_xattr(&mut i, volume::RSRC_XATTR)?;
                let f = i.bsd() & !volume::UF_COMPRESSED;
                put32(&mut i.v, 0x44, f);
                i.set_flags(i.flags() & !INODE_HAS_UNCOMPRESSED_SIZE);
                i.set64(0x54, 0);
            }
            let shared = if i.dstream().is_some()
                || self
                    .get(&key_bytes(i.private_id(), T_DSTREAM_ID))?
                    .is_some()
            {
                self.release_dstream(&i)?
            } else {
                false
            };
            if shared {
                let id = self.new_obj_id();
                i.set64(8, id);
            }
            i
        } else {
            let parent = self.check_can_add(dir)?;
            let i = self.new_inode(&parent, &name, S_IFREG | 0o644);
            self.add_drec(dir, &name, i.ino, S_IFREG | 0o644, None)?;
            self.files += 1;
            self.stats_delta(dir, 1, 0)?;
            i
        };
        i.drop_xf(volume::INO_EXT_DSTREAM);
        i.drop_xf(volume::INO_EXT_SPARSE_BYTES);
        i.set_flags(i.flags() & !INODE_IS_SPARSE);
        if len > 0 {
            let id = i.private_id();
            // A file pinned to a device of a Fusion container stays on it.
            self.pin = if i.flags() & INODE_PINNED_MAIN != 0 {
                1
            } else if i.flags() & INODE_PINNED_TIER2 != 0 {
                2
            } else {
                0
            };
            let wrote = self.write_stream(id, len, data, true);
            self.pin = 0;
            let (alloced, sparse) = wrote?;
            i.set_xf(
                volume::INO_EXT_DSTREAM,
                XF_SYSTEM_FIELD,
                dstream_field(len, alloced, self.default_crypto()),
            );
            self.put(key_bytes(id, T_DSTREAM_ID), 1u32.to_le_bytes().to_vec())?;
            if sparse > 0 {
                i.set_xf(
                    volume::INO_EXT_SPARSE_BYTES,
                    XF_SYSTEM_FIELD | XF_CHILDREN_INHERIT,
                    sparse.to_le_bytes().to_vec(),
                );
                i.set_flags(i.flags() | INODE_IS_SPARSE);
            }
        }
        i.touch(self.now, true);
        if created
            && let Some(f) = Self::purge_children_flags(&self.load(dir)?) {
                self.purge_mark(&mut i, f)?;
            }
        self.store(&i)?;
        if i.stats_key().is_some() {
            let parent = i.parent();
            self.stats_delta(parent, 0, i.stats_size() - old_size)?;
        }
        Ok(())
    }

    pub fn make_dir(&mut self, comps: &[String]) -> Result<()> {
        let (parent, name) = self.new_place(comps)?;
        let i = self.new_inode(&parent, &name, S_IFDIR | 0o755);
        self.store(&i)?;
        self.add_drec(parent.ino, &name, i.ino, S_IFDIR | 0o755, None)?;
        self.dirs += 1;
        self.stats_delta(parent.ino, 1, 0)?;
        Ok(())
    }

    pub fn symlink(&mut self, comps: &[String], target: &str) -> Result<()> {
        if target.is_empty() || target.len() > MAX_LINK_TARGET || target.contains('\0') {
            return Err(refuse("invalid link target"));
        }
        let (parent, name) = self.new_place(comps)?;
        let mut i = self.new_inode(&parent, &name, S_IFLNK | 0o755);
        let mut t = target.as_bytes().to_vec();
        t.push(0);
        self.put_xattr(&mut i, volume::SYMLINK_XATTR, &t, XATTR_FS_OWNED)?;
        self.store(&i)?;
        self.add_drec(parent.ino, &name, i.ino, S_IFLNK | 0o755, None)?;
        self.symlinks += 1;
        self.stats_delta(parent.ino, 1, 0)?;
        Ok(())
    }

    pub fn delete(&mut self, comps: &[String], recursive: bool) -> Result<()> {
        let (dir, _, rec) = self.place(comps)?;
        let d = rec.ok_or_else(|| FsError::NotFound(comps.join("/")))?;
        let i = self.load(d.ino)?;
        self.check_can_remove(dir, &i)?;
        if i.is_dir() && i.count() > 0 {
            if !recursive {
                return Err(refuse(crate::refusal::FOLDER_NOT_EMPTY));
            }
            self.empty_dir(i.ino)?;
        }
        self.unlink(dir, &d)
    }

    /// Renames or moves; an existing destination is refused (a case or
    /// normalization respelling of the same entry is allowed).
    pub fn rename(&mut self, from: &[String], to: &[String]) -> Result<()> {
        self.rename_mode(from, to, OnTarget::Refuse)
    }

    /// Renames or moves, replacing a file or link (or an empty folder) at the
    /// destination in the same checkpoint.
    pub fn rename_over(&mut self, from: &[String], to: &[String]) -> Result<()> {
        self.rename_mode(from, to, OnTarget::Replace)
    }

    fn rename_mode(&mut self, from: &[String], to: &[String], existing: OnTarget) -> Result<()> {
        if to.len() > from.len() && to[..from.len()] == from[..] {
            return Err(refuse("a folder cannot be moved into itself"));
        }
        let (sdir, _, srec) = self.place(from)?;
        let sd = srec.ok_or_else(|| FsError::NotFound(from.join("/")))?;
        let (ddir, dname, drec) = self.place(to)?;
        check_name(&dname)?;
        let mut i = self.load(sd.ino)?;
        self.check_can_remove(sdir, &i)?;
        self.check_can_add(ddir)?;
        if i.is_dir() {
            // The destination must not be inside what moves.
            let mut at = ddir;
            let mut reached = false;
            for _ in 0..MAX_TREE_DEPTH {
                if at == i.ino {
                    return Err(refuse("a folder cannot be moved into itself"));
                }
                if at == ROOT_DIR_INO {
                    reached = true;
                    break;
                }
                at = self.load(at)?.parent();
            }
            if !reached {
                return Err(corrupt("folder hierarchy too deep"));
            }
        }
        // Folder statistics follow the primary name: where it was.
        let oldp = i.parent();
        let old_chain = self.stats_chain(oldp)?;
        if let Some(t) = drec {
            if t.ino == i.ino {
                if t.key == sd.key && t.name == dname.as_bytes() {
                    return Ok(());
                }
                if t.key != sd.key {
                    if existing == OnTarget::Refuse {
                        return Err(refuse(format!("'{dname}' already exists")));
                    }
                    // Two names of one file: POSIX leaves both alone.
                    return Ok(());
                }
                // The same name with another spelling (case, form): renamed below.
            } else {
                if existing == OnTarget::Refuse {
                    return Err(refuse(format!("'{dname}' already exists")));
                }
                let ti = self.load(t.ino)?;
                self.check_can_remove(ddir, &ti)?;
                match (i.is_dir(), ti.is_dir()) {
                    (false, false) => {}
                    (true, true) if ti.count() == 0 => {}
                    (true, true) => {
                        return Err(refuse(crate::refusal::FOLDER_OVER_FULL));
                    }
                    (file_or_folder, other_kind) => {
                        if let Some(why) = crate::refusal::kinds_clash(file_or_folder, other_kind) {
                            return Err(refuse(why));
                        }
                    }
                }
                self.unlink(ddir, &t)?;
            }
        }
        if let Some(v) = self.get(&sd.key)? {
            check_drec_fields(&v)?;
        }
        self.remove_drec(sdir, &sd)?;
        self.add_drec(ddir, &dname, i.ino, i.mode(), sd.sibling)?;
        i = self.load(i.ino)?;
        match sd.sibling {
            Some(sib) => {
                self.put(
                    sibling_key(i.ino, sib),
                    sibling_value(ddir, dname.as_bytes()),
                )?;
                self.fix_primary(&mut i)?;
            }
            None => i.set_name(ddir, dname.as_bytes()),
        }
        if i.parent() != oldp {
            let new_chain = self.stats_chain(i.parent())?;
            if new_chain != old_chain {
                self.stats_move(&mut i, &old_chain, &new_chain)?;
            }
        }
        // A file moved into a folder that marks its children is marked as
        // they are (macOS replaces the flags of one that was marked).
        if sdir != ddir && i.is_reg() && i.count() == 1
            && let Some(f) = Self::purge_children_flags(&self.load(ddir)?) {
                self.purge_forget(&mut i)?;
                self.purge_mark(&mut i, f)?;
            }
        i.touch(self.now, false);
        self.store(&i)
    }

    pub fn hard_link(&mut self, existing: &[String], new: &[String]) -> Result<()> {
        let (sdir, _, srec) = self.place(existing)?;
        let sd = srec.ok_or_else(|| FsError::NotFound(existing.join("/")))?;
        let mut i = self.load(sd.ino)?;
        if i.is_dir() {
            return Err(refuse("folders cannot be hard linked"));
        }
        self.check_can_change(&i)?;
        if i.count() >= MAX_LINKS {
            return Err(refuse("too many links to the file"));
        }
        // A file counts once, in the statistics of the folder of its primary
        // name (the first one, kept by `fix_primary`): another name in a
        // folder whose statistics differ changes no record.
        let (parent, name) = self.new_place(new)?;
        if sd.sibling.is_none() {
            if i.count() != 1 {
                return Err(corrupt(format!(
                    "hard link of inode {} without sibling records",
                    i.ino
                )));
            }
            // The first name gets its sibling records now.
            let sib = self.new_obj_id();
            self.put(sibling_key(i.ino, sib), sibling_value(sdir, &sd.name))?;
            self.put(key_bytes(sib, T_SIBLING_MAP), i.ino.to_le_bytes().to_vec())?;
            let mut v = self
                .get(&sd.key)?
                .ok_or_else(|| corrupt("directory record vanished"))?;
            check_drec_fields(&v)?;
            v.truncate(0x12);
            let date = le64(&v, 8);
            let mut nv = drec_value(i.ino, date, i.mode(), Some(sib));
            put16(&mut nv, 0x10, le16(&v, 0x10));
            self.put(sd.key.clone(), nv)?;
        }
        let sib = self.new_obj_id();
        self.put(
            sibling_key(i.ino, sib),
            sibling_value(parent.ino, name.as_bytes()),
        )?;
        self.put(key_bytes(sib, T_SIBLING_MAP), i.ino.to_le_bytes().to_vec())?;
        self.add_drec(parent.ino, &name, i.ino, i.mode(), Some(sib))?;
        i.set_count(i.count() + 1);
        self.fix_primary(&mut i)?;
        self.purge_links(&mut i)?;
        i.touch(self.now, false);
        self.store(&i)
    }

    /// The inode of a path, ready to change.
    fn target(&mut self, comps: &[String]) -> Result<Ino> {
        let ino = self.walk(comps)?;
        self.load(ino)
    }

    pub fn set_permissions(&mut self, comps: &[String], mode: u16) -> Result<()> {
        let mut i = self.target(comps)?;
        self.check_can_change(&i)?;
        let m = (i.mode() & S_IFMT) | (mode & 0o7777);
        put16(&mut i.v, 0x50, m);
        i.touch(self.now, false);
        self.store(&i)
    }

    pub fn set_owner(&mut self, comps: &[String], uid: u32, gid: u32) -> Result<()> {
        let mut i = self.target(comps)?;
        self.check_can_change(&i)?;
        put32(&mut i.v, 0x48, uid);
        put32(&mut i.v, 0x4c, gid);
        i.touch(self.now, false);
        self.store(&i)
    }

    pub fn set_protection(
        &mut self,
        comps: &[String],
        immutable: bool,
        append: bool,
    ) -> Result<()> {
        let mut i = self.target(comps)?;
        self.check_handled(&i)?;
        let mut f = i.bsd()
            & !(volume::UF_IMMUTABLE
                | volume::SF_IMMUTABLE
                | volume::UF_APPEND
                | volume::SF_APPEND);
        if immutable {
            f |= volume::UF_IMMUTABLE;
        }
        if append {
            f |= volume::UF_APPEND;
        }
        put32(&mut i.v, 0x44, f);
        i.touch(self.now, false);
        self.store(&i)
    }

    pub fn set_attribute(
        &mut self,
        comps: &[String],
        name: &str,
        value: Option<&[u8]>,
    ) -> Result<()> {
        if name.is_empty() || name.len() > MAX_NAME || name.contains('\0') {
            return Err(refuse("invalid attribute name"));
        }
        if name.starts_with("com.apple.fs.") || name == volume::DECMPFS_XATTR {
            return Err(refuse(format!("'{name}' is managed by the file system")));
        }
        if name == POSIX_ACL_ACCESS || name == POSIX_ACL_DEFAULT {
            return self.set_posix_acl(comps, name, value);
        }
        let mut i = self.target(comps)?;
        self.check_can_change(&i)?;
        if name == volume::RSRC_XATTR && i.bsd() & volume::UF_COMPRESSED != 0 {
            return Err(refuse(
                "the resource fork of a compressed file holds its data",
            ));
        }
        if name == FINDER_INFO_XATTR && value.is_some_and(|v| v.len() != 32) {
            return Err(refuse("Finder information is 32 bytes long"));
        }
        if name == FINDER_INFO_XATTR && i.xf(volume::INO_EXT_FINDER_INFO).is_some() {
            return Err(refuse(
                "this file keeps its Finder information in the inode",
            ));
        }
        let existed = self.drop_xattr(&mut i, name)?;
        match value {
            Some(v) => self.put_xattr(&mut i, name, v, 0)?,
            None if !existed => return Err(FsError::NotFound(format!("attribute {name}"))),
            None => {}
        }
        i.touch(self.now, false);
        self.store(&i)
    }

    /// Sets or removes the access or default POSIX ACL by rewriting the
    /// entries of the macOS ACL (`com.apple.system.Security`) that stand for
    /// it, and, for an access ACL, the permission bits.
    fn set_posix_acl(
        &mut self,
        comps: &[String],
        name: &str,
        value: Option<&[u8]>,
    ) -> Result<()> {
        let default = name == POSIX_ACL_DEFAULT;
        let mut i = self.target(comps)?;
        self.check_can_change(&i)?;
        if default && !i.is_dir() {
            return Err(refuse("only a folder has a default ACL"));
        }
        let k = xattr_key(i.ino, SECURITY_XATTR.as_bytes());
        // The record as it is on disk: only the entries of the class being
        // set are replaced; every other entry (denies of groups, audit
        // entries, entries for other GUIDs, other rights) and the header
        // fields of the record stay as they were.
        let orig: Option<Vec<u8>> = match self.get(&k)? {
            Some(v) => match volume::parse_xattr(&v)? {
                volume::XattrData::Embedded(b) => Some(b),
                _ => return Err(refuse("the access control list is stored out of line")),
            },
            None => None,
        };
        let mut acl = match &orig {
            Some(b) => crate::fs_kauth::decode(b)?,
            None => crate::fs_kauth::Acl::default(),
        };
        let new = match value {
            None => Vec::new(),
            Some(v) if default => crate::fs_kauth::default_to_aces(v)?,
            Some(v) => {
                let (mode, aces) = crate::fs_kauth::access_to_aces(v, i.is_dir())?;
                let m = (i.mode() & !0o777) | mode as u16;
                put16(&mut i.v, 0x50, m);
                aces
            }
        };
        crate::fs_kauth::replace_class(&mut acl, default, new);
        self.drop_xattr(&mut i, SECURITY_XATTR)?;
        let owned = acl.owner != [0u8; 16] || acl.group != [0u8; 16];
        if !acl.aces.is_empty() || owned {
            let mut enc = crate::fs_kauth::encode(&acl);
            if let Some(o) = orig.as_ref().filter(|o| o.len() >= 44) {
                // the flags word after the entry count
                enc[40..44].copy_from_slice(&o[40..44]);
            }
            if acl.aces.is_empty() {
                // an owner and a group only: "no ACL" in the record
                enc[36..40].copy_from_slice(&u32::MAX.to_be_bytes());
            }
            self.put_xattr(&mut i, SECURITY_XATTR, &enc, 0)?;
        }
        i.touch(self.now, false);
        self.store(&i)
    }
}
