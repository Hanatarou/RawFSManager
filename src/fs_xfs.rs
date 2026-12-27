//! fs_xfs — XFS engine (reader and writer), user mode, no driver.
//!
//! Reading covers V4 and V5 volumes: every directory form (shortform,
//! block, leaf, node, B-tree), every data fork (local, extents, BMBT),
//! every attribute fork (shortform, leaf, node, remote values), symlinks,
//! sparse files and unwritten extents (zeros), any block and directory block
//! size, several allocation groups and 512/4096-byte sectors.
//!
//! Writing (V5 only, see `write`) runs each operation as one transaction:
//! the changed metadata blocks are logged as buffer items in real log
//! records, then written in place, then an unmount record marks the log
//! clean again. A power cut leaves either the old state or a committed
//! transaction that the kernel's log recovery replays.

#[path = "fs_xfs_alloc.rs"]
mod alloc;
#[path = "fs_xfs_attr.rs"]
mod attr;
#[path = "fs_xfs_attrw.rs"]
mod attrw;
#[path = "fs_xfs_attri.rs"]
mod attri;
#[path = "fs_xfs_bmap.rs"]
mod bmap;
#[path = "fs_xfs_btree.rs"]
mod btree;
#[path = "fs_xfs_compat.rs"]
mod compat;
#[path = "fs_xfs_dir.rs"]
mod dir;
#[path = "fs_xfs_dirw.rs"]
mod dirw;
#[path = "fs_xfs_ialloc.rs"]
mod ialloc;
#[path = "fs_xfs_inode.rs"]
mod inode;
#[path = "fs_xfs_log.rs"]
mod log;
#[path = "fs_xfs_pptr.rs"]
mod pptr;
#[path = "fs_xfs_quota.rs"]
mod quota;
#[path = "fs_xfs_rt.rs"]
mod rt;
#[path = "fs_xfs_recover.rs"]
mod recover;
#[path = "fs_xfs_reflink.rs"]
mod reflink;
#[path = "fs_xfs_sb.rs"]
mod sb;
#[path = "fs_xfs_trans.rs"]
mod trans;
#[path = "fs_xfs_undel.rs"]
mod undel;
#[path = "fs_xfs_util.rs"]
mod util;
#[path = "fs_xfs_write.rs"]
mod write;

use crate::sync_util::unpoisoned;
use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::disk::{DiskSource, be32, be64};
use crate::fs_core::{Entry, FileSystem, FsError, FsInfo, Result};
use crate::fs_engine::{Engine, WriteBlock};
use inode::Inode;
pub use sb::Sb;
pub use attri::{AttrIntent, encode_done};
#[cfg(any(test, feature = "testing"))]
pub use attri::encode_item;

/// Largest metadata buffer: patches are looked up this far back.
const MAX_BUF: u64 = 256 * 1024;

/// The block device view: the source plus the layers that change what a
/// read returns (blocks replayed from a dirty log, and the blocks of the
/// transaction being built).
pub(crate) struct Vol {
    src: Box<dyn DiskSource>,
    base: u64,
    /// The device holding an external log, and where the log starts on it.
    logdev: Option<(Box<dyn DiskSource>, u64)>,
    /// The realtime device and where the volume starts on it.
    rtdev: Option<(Box<dyn DiskSource>, u64)>,
    pub sb: Sb,
    /// Blocks as log recovery would leave them (read-only view of a dirty
    /// volume whose log holds only buffer items).
    overlay: BTreeMap<u64, Vec<u8>>,
    /// Attribute lists the unfinished logged attribute intents of a dirty log
    /// leave, by inode (shown with the overlay; the first write applies them).
    attr_patch: BTreeMap<u64, Vec<attr::Attr>>,
    /// The open transaction, if any.
    pub tx: Option<trans::Txn>,
}

/// What is said about a log that cannot be replayed.
fn dirty_text(why: &str) -> String {
    format!("the XFS log has changes that cannot be replayed here ({why}); mount it once on Linux before writing")
}

impl Vol {
    /// Reads from the realtime device.
    pub fn read_rt(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let Some((dev, at)) = &self.rtdev else {
            return Err(FsError::Unsupported("no realtime device".into()));
        };
        let off = self.sb.rt_group_address(off);
        crate::disk::read_exact_at(&**dev, at + off, buf).map_err(|e| {
            crate::fs_core::eof_or(e, || {
                FsError::Corrupt("read past the end of the realtime device".into())
            })
        })
    }

    /// Reads the log: from its own device when it has one.
    pub fn log_raw_read(&self, geo: &log::LogGeo, off: u64, buf: &mut [u8]) -> Result<()> {
        let Some((dev, at)) = self.logdev.as_ref().filter(|_| geo.external) else {
            return self.read_raw(geo.start + off, buf);
        };
        crate::disk::read_exact_at(&**dev, at + off, buf).map_err(|e| {
            crate::fs_core::eof_or(e, || {
                FsError::Corrupt("read past the end of the log device".into())
            })
        })
    }

    /// Writes the log: to its own device when it has one.
    pub fn log_raw_write(&self, geo: &log::LogGeo, off: u64, data: &[u8]) -> Result<()> {
        let Some((dev, at)) = self.logdev.as_ref().filter(|_| geo.external) else {
            return self.write_raw(geo.start + off, data);
        };
        crate::disk::write_all_at(&**dev, at + off, data)?;
        Ok(())
    }

    /// Flushes the volume and the log device.
    pub fn flush_all(&self) -> Result<()> {
        self.src.flush()?;
        if let Some((dev, _)) = &self.logdev {
            dev.flush()?;
        }
        if let Some((dev, _)) = &self.rtdev {
            dev.flush()?;
        }
        Ok(())
    }

    /// Reads straight from the source, no layer applied.
    pub fn read_raw(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        crate::disk::read_exact_at(&*self.src, self.base.saturating_add(off), buf).map_err(|e| {
            crate::fs_core::eof_or(e, || {
                FsError::Corrupt(format!("read past the end of the device at byte {off}"))
            })
        })
    }

    /// Reads with the replay overlay (`overlay`) and, if `txn`, the open
    /// transaction applied on top.
    pub fn read_with(
        &self,
        off: u64,
        buf: &mut [u8],
        overlay: Option<&BTreeMap<u64, Vec<u8>>>,
        txn: bool,
    ) -> Result<()> {
        self.read_raw(off, buf)?;
        let end = off + buf.len() as u64;
        // The part of the piece of `data` at `at` that falls in the range.
        let patch = |buf: &mut [u8], at: u64, data: &[u8]| {
            let s = at.max(off);
            let e = (at + data.len() as u64).min(end);
            if s < e {
                buf[(s - off) as usize..(e - off) as usize]
                    .copy_from_slice(&data[(s - at) as usize..(e - at) as usize]);
            }
        };
        if let Some(o) = overlay {
            for (&at, data) in o.range(off.saturating_sub(MAX_BUF)..end) {
                patch(buf, at, data);
            }
        }
        if txn && let Some(t) = &self.tx {
            for (&at, b) in t.bufs.range(off.saturating_sub(MAX_BUF)..end) {
                if at + b.data.len() as u64 <= off {
                    continue;
                }
                // Changed blocks are read with valid checksums.
                let stamped;
                let data = if b.part != 0 && self.sb.crc() {
                    // `at` is a buffer of `t`: the loop is over them.
                    stamped = t.stamped_piece(at, &self.sb).unwrap_or_else(|| b.data.clone());
                    &stamped
                } else if b.data != b.old && self.sb.crc() {
                    let mut c = b.data.clone();
                    trans::restamp(&mut c, &self.sb, t.lsn);
                    stamped = c;
                    &stamped
                } else {
                    &b.data
                };
                patch(buf, at, data);
            }
        }
        Ok(())
    }

    /// Reads what the volume holds now (overlay and transaction applied).
    pub fn read_exact(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.read_with(off, buf, Some(&self.overlay), true)
    }

    pub fn read_vec(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        let mut v = vec![0u8; len];
        self.read_exact(off, &mut v)?;
        Ok(v)
    }

    /// Reads and checks inode `ino`.
    pub fn read_inode(&self, ino: u64) -> Result<Inode> {
        if !self.sb.ino_valid(ino) {
            return Err(FsError::Corrupt(format!(
                "inode number {ino} outside the volume"
            )));
        }
        let raw = self.read_vec(self.sb.ino_byte(ino), usize::from(self.sb.inodesize))?;
        Inode::parse(&self.sb, ino, raw)
    }
}

/// What, besides the log, keeps a volume from being written.
fn mount_blockers(vol: &Vol) -> Vec<String> {
    let mut out = vol.sb.write_blockers();
    out.extend(vol.rtg_blocker());
    if vol.sb.logstart == 0 && vol.logdev.is_none() {
        out.push("volumes with an external log are opened read-only".into());
    }
    if vol.rt_geo().is_some() && vol.rtdev.is_none() {
        out.push("volumes with a realtime device are opened read-only without it".into());
    }
    out
}

/// The XFS engine.
pub struct XfsFs {
    pub(crate) vol: Vol,
    writable: bool,
    /// Why writes are refused (read-only open, unsupported feature...).
    refusal: Option<String>,
    /// The refusal is the dirty log, whose error is its own kind.
    refused_dirty: bool,
    /// The log holds changes that cannot be replayed here (whether or not
    /// the volume was opened for writing).
    dirty_why: Option<String>,
    warnings: Vec<String>,
    /// Inodes a listing could not read (said by `info`).
    unreadable: Mutex<std::collections::BTreeSet<u64>>,
    needs_recovery: bool,
    pub(crate) log_geo: Option<log::LogGeo>,
    pub(crate) log_state: Option<log::LogState>,
    /// Set when a write failed half way: the volume must be reopened.
    pub(crate) broken: Option<String>,
    /// Extent map of the last file read (inode number, map).
    map_cache: Mutex<Option<(u64, std::sync::Arc<Vec<inode::Extent>>)>>,
}

/// Opens the XFS volume at `base`.
pub fn open(src: Box<dyn DiskSource>, base: u64, writable: bool) -> Result<Box<dyn Engine>> {
    Ok(Box::new(XfsFs::open(src, base, writable)?))
}

/// The UUID of the volume at `base` of `src` when its log is on another
/// device (the superblock has no internal log).
pub fn external_log_uuid(src: &dyn DiskSource, base: u64) -> Option<[u8; 16]> {
    let mut raw = vec![0u8; 512];
    if !matches!(src.read_at(base, &mut raw), Ok(512)) {
        return None;
    }
    let sb = Sb::parse(&raw).ok()?;
    (sb.logstart == 0).then_some(sb.uuid)
}

/// Whether the device at `offset` of `src` starts with the log of the volume
/// with this UUID (a log record header: magic 0xFEEDbabe, the UUID at 304).
pub fn is_log_of(src: &dyn DiskSource, offset: u64, uuid: &[u8; 16]) -> bool {
    let mut h = vec![0u8; 320];
    matches!(src.read_at(offset, &mut h), Ok(320))
        && h[0..4] == [0xFE, 0xED, 0xBA, 0xBE]
        && &h[304..320] == uuid
}

/// Whether the volume at `base` of `src` has a realtime section (which lives
/// on a device of its own).
pub fn has_realtime(src: &dyn DiskSource, base: u64) -> bool {
    let mut raw = vec![0u8; 512];
    matches!(src.read_at(base, &mut raw), Ok(512))
        && Sb::parse(&raw).is_ok_and(|sb| sb.rblocks > 0)
}

/// Opens a volume with an external log and/or a realtime device.
pub fn open_with_devices_dev(
    src: Box<dyn DiskSource>,
    base: u64,
    log: Option<(Box<dyn DiskSource>, u64)>,
    rt: Option<(Box<dyn DiskSource>, u64)>,
    writable: bool,
) -> Result<Box<dyn Engine>> {
    Ok(Box::new(XfsFs::open_with_devices(src, base, log, rt, writable)?))
}

/// Whether a V5 remote block (symlink target or attribute value) is the one
/// expected: its kind, checksum, place in the value, length and owner.
pub(crate) fn remote_block_ok(b: &[u8], magic: u32, at: usize, len: usize, owner: u64) -> bool {
    be32(b, 0) == magic
        && util::crc_ok(b, 12)
        && be32(b, 4) as usize == at
        && be32(b, 8) as usize == len
        && be64(b, 32) == owner
}

/// Where a kind of V5 block says what it is: its own disk address, the
/// volume's UUID and the inode that owns it.
#[derive(Clone, Copy)]
pub(crate) struct SelfFields {
    daddr: usize,
    uuid: usize,
    owner: usize,
}

impl SelfFields {
    /// Directory data, block and free-index blocks.
    pub(crate) const DIR: SelfFields = SelfFields { daddr: 8, uuid: 24, owner: 40 };
    /// Directory and attribute leaf and node blocks.
    pub(crate) const DA: SelfFields = SelfFields { daddr: 16, uuid: 32, owner: 48 };
    /// Blocks of a block-map tree.
    pub(crate) const BMBT: SelfFields = SelfFields { daddr: 24, uuid: 40, owner: 56 };
    /// Remote symlink and attribute value blocks.
    pub(crate) const REMOTE: SelfFields = SelfFields { daddr: 40, uuid: 16, owner: 32 };

    pub(crate) fn stamp(self, b: &mut [u8], daddr: u64, uuid: &[u8; 16], owner: u64) {
        util::put64(b, self.daddr, daddr);
        b[self.uuid..self.uuid + 16].copy_from_slice(uuid);
        util::put64(b, self.owner, owner);
    }
}

/// What opening found in the log.
#[derive(Default)]
struct LogFound {
    state: Option<log::LogState>,
    needs_recovery: bool,
    /// Why the log cannot be replayed here.
    replay_err: Option<String>,
}

/// Reads the log and, when it is dirty, lays over `vol` (in memory) what log
/// recovery would leave.
fn recover_log(vol: &mut Vol, geo: &log::LogGeo, warnings: &mut Vec<String>) -> LogFound {
    let st = match vol.log_scan(geo) {
        Ok(st) => st,
        Err(e) => {
            warnings.push(format!("the log could not be read: {e}"));
            return LogFound { state: None, needs_recovery: true, replay_err: Some(e.to_string()) };
        }
    };
    if st.clean {
        return LogFound { state: Some(st), needs_recovery: false, replay_err: None };
    }
    let planned = vol.log_replay(geo, &st).and_then(|(overlay, attris)| {
        let blocks = overlay.len();
        vol.overlay = overlay;
        let plan = vol.attri_plan(&attris).inspect_err(|_| vol.overlay.clear())?;
        Ok((plan, blocks, attris.len()))
    });
    let replay_err = match planned {
        Ok((plan, blocks, attris)) => {
            warnings.push(format!(
                "the log holds committed changes; shown as log recovery would leave them ({blocks} blocks)"
            ));
            if attris > 0 {
                warnings.push(format!(
                    "the log holds {attris} unfinished attribute operation(s), shown as completed; \
                     the first write completes them"
                ));
            }
            vol.attr_patch = plan;
            None
        }
        Err(e) => {
            warnings.push(format!("the log needs recovery and is shown without it: {e}"));
            Some(e.to_string())
        }
    };
    LogFound { state: Some(st), needs_recovery: true, replay_err }
}

impl XfsFs {
    /// Opens the volume; writes are allowed only when `writable` and the
    /// volume passes every check (see `refusal`).
    pub fn open(src: Box<dyn DiskSource>, base: u64, writable: bool) -> Result<XfsFs> {
        Self::open_with_log(src, base, None, writable)
    }

    /// Opens a volume whose log is on another device (`log`: the device and
    /// the offset of the log on it).
    pub fn open_with_log(
        src: Box<dyn DiskSource>,
        base: u64,
        log: Option<(Box<dyn DiskSource>, u64)>,
        writable: bool,
    ) -> Result<XfsFs> {
        Self::open_with_devices(src, base, log, None, writable)
    }

    /// Opens a volume with its log and/or its realtime data on other
    /// devices (each: the device and the offset on it).
    pub fn open_with_devices(
        src: Box<dyn DiskSource>,
        base: u64,
        log: Option<(Box<dyn DiskSource>, u64)>,
        rt: Option<(Box<dyn DiskSource>, u64)>,
        writable: bool,
    ) -> Result<XfsFs> {
        crate::disk::clear_read_cache();
        let mut head = vec![0u8; 512];
        let n = src.read_at(base, &mut head)?;
        if n < 512 {
            return Err(FsError::BadImage("device too small for XFS".into()));
        }
        let probe = Sb::parse(&head)?;
        let mut raw = vec![0u8; usize::from(probe.sectsize)];
        if src.read_at(base, &mut raw)? < raw.len() {
            return Err(FsError::BadImage("device too small for XFS".into()));
        }
        if probe.crc() && !util::crc_ok(&raw, sb::SB_CRC) {
            return Err(FsError::Corrupt("XFS superblock checksum mismatch".into()));
        }
        let sb = Sb::parse(&raw)?;
        let size = src.size()?;
        let mut warnings = Vec::new();
        if size < base.saturating_add(sb.fs_bytes()) {
            warnings.push("the device is smaller than the filesystem".into());
        }
        if let Some(why) = sb.read_blocker() {
            return Err(FsError::Unsupported(why));
        }
        let mut vol = Vol {
            src,
            base,
            logdev: log,
            rtdev: rt,
            sb,
            overlay: BTreeMap::new(),
            attr_patch: BTreeMap::new(),
            tx: None,
        };
        let mut refusal = if writable {
            mount_blockers(&vol).into_iter().next()
        } else {
            Some("the volume is open read-only".into())
        };
        let log_geo = log::LogGeo::of(&vol);
        let found = log_geo.as_ref().map_or_else(LogFound::default, |geo| recover_log(&mut vol, geo, &mut warnings));
        let LogFound { state: log_state, needs_recovery, replay_err } = found;
        // A dirty log that can be replayed here is recovered by the first
        // write (the way the kernel does at mount); one that cannot is
        // refused.
        let dirty_why = (needs_recovery && (replay_err.is_some() || log_state.is_none()))
            .then(|| replay_err.unwrap_or_else(|| "the log cannot be read".into()));
        let mut refused_dirty = false;
        if writable
            && let Some(why) = &dirty_why {
                refusal = Some(format!("dirty: {why}"));
                refused_dirty = true;
            }
        if vol.sb.crc() && vol.sb.incompat & sb::IN_NEEDSREPAIR != 0 {
            warnings.push("the volume is marked as needing xfs_repair".into());
        }
        let fs = XfsFs {
            unreadable: Default::default(),
            vol,
            writable: writable && refusal.is_none(),
            refusal,
            refused_dirty,
            dirty_why,
            warnings,
            needs_recovery,
            log_geo,
            log_state,
            broken: None,
            map_cache: Mutex::new(None),
        };
        // The root must be a directory.
        let root = fs.vol.read_inode(fs.vol.sb.rootino)?;
        if !root.is_dir() {
            return Err(FsError::Corrupt("the root inode is not a directory".into()));
        }
        Ok(fs)
    }

    /// Notes about the volume found while opening it (log state...).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Whether the log holds changes not yet written in place.
    pub fn needs_recovery(&self) -> bool {
        self.needs_recovery
    }

    /// Why this volume does not accept writes (None when it does).
    pub fn write_refusal(&self) -> Option<String> {
        if self.writable {
            None
        } else {
            self.refusal.clone()
        }
    }

    /// Every reason the volume cannot be written (all of them).
    fn blocks(&self) -> Vec<WriteBlock> {
        let mut out: Vec<WriteBlock> = Vec::new();
        if let Some(why) = &self.dirty_why {
            out.push(WriteBlock::dirty(dirty_text(why)));
        }
        out.extend(mount_blockers(&self.vol).into_iter().map(|m| WriteBlock::general(format!("xfs: {m}"))));
        out
    }

    /// The error every write returns when the volume is not writable.
    pub(crate) fn require_writable(&self) -> Result<()> {
        if let Some(b) = &self.broken {
            return Err(FsError::WriteRefused(format!(
                "an earlier write failed ({b}); reopen the volume"
            )));
        }
        if self.writable {
            return Ok(());
        }
        // the dirty log keeps its own reason, apart from the other refusals
        match self.refusal.as_deref() {
            Some(_) if self.refused_dirty => Err(FsError::Dirty(dirty_text(self.dirty_why.as_deref().unwrap_or_default()))),
            Some(why) => Err(FsError::WriteRefused(format!("xfs: {why}"))),
            None => Err(FsError::WriteRefused(
                "xfs: the volume is open read-only".into(),
            )),
        }
    }

    /// Resolves an absolute path to its inode (no symlink is followed).
    pub(crate) fn resolve(&self, path: &str) -> Result<Inode> {
        self.walk_from_root(&crate::fs_core::split_path(path)?, path)
    }

    /// The inode the names lead to from the root folder.
    pub(crate) fn walk_from_root(&self, comps: &[String], path: &str) -> Result<Inode> {
        let mut cur = self.vol.read_inode(self.vol.sb.rootino)?;
        for c in comps {
            if !cur.is_dir() {
                return Err(FsError::NotADirectory(path.to_string()));
            }
            let e = self
                .vol
                .dir_lookup(&cur, c.as_bytes())?
                .ok_or_else(|| FsError::NotFound(path.to_string()))?;
            cur = self.vol.read_inode(e.ino)?;
        }
        Ok(cur)
    }

    fn entry_of(&self, name: String, i: &Inode) -> Entry {
        Entry {
            name,
            inode: i.ino,
            is_dir: i.is_dir(),
            is_symlink: i.is_symlink(),
            size: i.size(),
            mode: u32::from(i.mode()),
            marks: i.marks(),
            times: i.times(),
        }
    }

    /// The target of a symbolic link.
    pub(crate) fn link_target(&self, i: &Inode) -> Result<Vec<u8>> {
        let size = i.size() as usize;
        if size == 0 || size > write::MAX_LINK {
            return Err(FsError::Corrupt(format!("symlink {}: bad length", i.ino)));
        }
        match i.format() {
            inode::FMT_LOCAL => {
                let f = i.dfork();
                if size > f.len() {
                    return Err(FsError::Corrupt("symlink longer than its inode".into()));
                }
                Ok(f[..size].to_vec())
            }
            inode::FMT_EXTENTS | inode::FMT_BTREE => {
                let map = self.vol.fork_map(i, false)?;
                let bs = self.vol.sb.bs();
                let crc = self.vol.sb.crc();
                // One header per extent (the kernel logs a buffer per
                // mapping), then the bytes of the target.
                let mut out: Vec<u8> = Vec::with_capacity(size);
                for e in &map {
                    if out.len() >= size {
                        break;
                    }
                    let raw = self.vol.read_fork_blocks(&map, e.off, e.len)?;
                    let ebytes = e.len as usize * bs;
                    if !crc {
                        let n = (size - out.len()).min(ebytes);
                        out.extend_from_slice(&raw[..n]);
                        continue;
                    }
                    let want = (size - out.len()).min(ebytes - 56);
                    if !remote_block_ok(&raw, alloc::magic::SYMLINK, out.len(), want, i.ino) {
                        return Err(FsError::Corrupt(format!(
                            "symlink {}: bad remote block",
                            i.ino
                        )));
                    }
                    out.extend_from_slice(&raw[56..56 + want]);
                }
                if out.len() != size {
                    return Err(FsError::Corrupt(format!(
                        "symlink {}: target shorter than its size",
                        i.ino
                    )));
                }
                Ok(out)
            }
            f => Err(FsError::Corrupt(format!(
                "symlink {}: fork format {f}",
                i.ino
            ))),
        }
    }

    /// The target of the symbolic link at `path`.
    ///
    /// For the test suite (`tests/all`): the program itself does not call it.
    /// Used by the tests only.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn read_link(&self, path: &str) -> Result<String> {
        let i = self.resolve(path)?;
        if !i.is_symlink() {
            return Err(FsError::NotAFile(format!("{path} is not a symbolic link")));
        }
        Ok(String::from_utf8_lossy(&self.link_target(&i)?).into_owned())
    }

    /// Number of hard links of the entry at `path`.
    ///
    /// For the test suite (`tests/all`): the program itself does not call it.
    /// Used by the tests only.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn link_count(&self, path: &str) -> Result<u32> {
        Ok(self.resolve(path)?.nlink())
    }

    fn file_map(&self, i: &Inode) -> Result<std::sync::Arc<Vec<inode::Extent>>> {
        if self.vol.tx.is_none()
            && let Some((ino, m)) = unpoisoned(&self.map_cache).as_ref()
            && *ino == i.ino
        {
            return Ok(m.clone());
        }
        // Walked without the lock: a long map must not stall other readers.
        // Writers hold `&mut self`, so none changes it meanwhile.
        let m = std::sync::Arc::new(self.vol.fork_map(i, false)?);
        *unpoisoned(&self.map_cache) = Some((i.ino, m.clone()));
        Ok(m)
    }

    pub(crate) fn forget_maps(&self) {
        *unpoisoned(&self.map_cache) = None;
    }

    fn read_inode_range(&self, i: &Inode, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let size = i.size();
        if offset >= size {
            return Ok(0);
        }
        let n = ((size - offset).min(buf.len() as u64)) as usize;
        let rt = i.flags() & inode::DIFLAG_REALTIME != 0;
        if rt && self.vol.rtdev.is_none() {
            return Err(FsError::Unsupported(
                "the file's data is on the realtime device, which was not given".into(),
            ));
        }
        match i.format() {
            inode::FMT_LOCAL => {
                let f = i.dfork();
                let s = offset as usize;
                let e = (s + n).min(f.len());
                buf[..n].fill(0);
                if s < e {
                    buf[..e - s].copy_from_slice(&f[s..e]);
                }
            }
            inode::FMT_EXTENTS | inode::FMT_BTREE => {
                let map = self.file_map(i)?;
                self.vol.read_mapped_on(&map, offset, &mut buf[..n], rt)?;
            }
            inode::FMT_DEV => buf[..n].fill(0),
            f => {
                return Err(FsError::Corrupt(format!(
                    "inode {}: data fork format {f}",
                    i.ino
                )));
            }
        }
        Ok(n)
    }
}

impl FileSystem for XfsFs {
    fn info(&self) -> FsInfo {
        let sb = &self.vol.sb;
        let (features, unknown) = sb.describe();
        let mut warnings = self.warnings.clone();
        if let Some(why) = self.write_refusal()
            && why != "the volume is open read-only"
        {
            warnings.push(format!("writing is disabled: {why}"));
        }
        let bad = unpoisoned(&self.unreadable).len();
        if bad > 0 {
            warnings.push(format!("{bad} inode(s) could not be read: the volume is damaged"));
        }
        // Free counters as of the volume's AG headers when lazy counts may
        // be stale.
        let (free_blocks, free_inodes) = self.vol.ag_totals().unwrap_or((sb.fdblocks, sb.ifree));
        FsInfo {
            kind: "xfs".into(),
            label: sb.label.clone(),
            uuid: util::uuid_text(&sb.uuid),
            block_size: u64::from(sb.blocksize),
            block_count: sb.dblocks,
            free_blocks,
            free_inodes,
            features,
            unknown_features: unknown,
            needs_journal_recovery: self.needs_recovery,
            warnings,
        }
    }

    fn lookup(&self, path: &str) -> Result<Entry> {
        let i = self.resolve(path)?;
        let name = crate::fs_core::split_path(path)?.pop().unwrap_or_default();
        Ok(self.entry_of(name, &i))
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>> {
        let d = self.resolve(path)?;
        if !d.is_dir() {
            return Err(FsError::NotADirectory(path.into()));
        }
        let mut out = Vec::new();
        for e in self.vol.dir_entries(&d)? {
            let name = String::from_utf8_lossy(&e.name).into_owned();
            match self.vol.read_inode(e.ino) {
                Ok(i) => out.push(self.entry_of(name, &i)),
                Err(_) => {
                    unpoisoned(&self.unreadable).insert(e.ino);
                    // 2 = XFS_DIR3_FT_DIR.
                    out.push(Entry::unreadable(name, e.ino, e.ftype == 2));
                }
            }
        }
        Ok(out)
    }

    fn read_file(&self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let i = self.resolve(path)?;
        if i.is_dir() {
            return Err(FsError::NotAFile(format!("{path} is a directory")));
        }
        if i.is_symlink() {
            return Err(FsError::NotAFile(
                "path is a symbolic link; read the target directly".into(),
            ));
        }
        self.read_inode_range(&i, offset, buf)
    }

    fn read_file_all(&self, path: &str, limit: u64) -> Result<Vec<u8>> {
        let i = self.resolve(path)?;
        if i.is_dir() {
            return Err(FsError::NotAFile(format!("{path} is a directory")));
        }
        if i.is_symlink() {
            return self.link_target(&i);
        }
        crate::fs_core::read_whole(i.size(), limit, |out| self.read_inode_range(&i, 0, out))
    }
}

impl Engine for XfsFs {
    fn kind_name(&self) -> &'static str {
        "xfs"
    }

    fn undelete(&self) -> Option<&dyn crate::undel_core::Undelete> {
        Some(self)
    }

    fn writable(&self) -> bool {
        self.writable && self.broken.is_none()
    }

    fn write_blockers(&self) -> Vec<WriteBlock> {
        self.blocks()
    }

    fn write_from(&mut self, path: &str, len: u64, data: &mut dyn std::io::Read) -> Result<()> {
        self.op(|t| t.write_file(path, len, data))
    }

    fn make_dir(&mut self, path: &str) -> Result<()> {
        self.op(|t| t.make_dir(path))
    }

    fn delete(&mut self, path: &str, recursive: bool) -> Result<()> {
        self.delete_path(path, recursive)
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.op(|t| t.rename(from, to))
    }

    fn rename_over(&mut self, from: &str, to: &str) -> Result<()> {
        self.op(|t| t.rename_over(from, to))
    }

    fn hard_link(&mut self, existing: &str, new: &str) -> Result<()> {
        self.op(|t| t.hard_link(existing, new))
    }

    fn supports_reflink(&self) -> bool {
        self.can_reflink()
    }

    fn reflink(&mut self, existing: &str, new: &str) -> Result<()> {
        self.op(|t| t.reflink_copy(existing, new))
    }

    fn symlink(&mut self, path: &str, to: &str) -> Result<()> {
        self.op(|t| t.symlink(path, to))
    }

    fn set_permissions(&mut self, path: &str, mode: u16) -> Result<()> {
        self.op(|t| {
            t.change_inode(path, |i| {
                i.set_mode((i.mode() & inode::S_IFMT) | (mode & 0o7777));
                Ok(())
            })
        })
    }

    fn set_owner(&mut self, path: &str, uid: u32, gid: u32) -> Result<()> {
        self.op(|t| {
            t.change_inode(path, |i| {
                i.set_owner(uid, gid);
                Ok(())
            })
        })
    }

    fn ownership(&self, path: &str) -> Result<(u16, u32, u32)> {
        let i = self.resolve(path)?;
        Ok((i.mode(), i.uid(), i.gid()))
    }

    fn protection(&self, path: &str) -> Result<(bool, bool)> {
        let m = self.resolve(path)?.marks();
        Ok((m & 1 != 0, m & 2 != 0))
    }

    fn set_protection(&mut self, path: &str, immutable: bool, append: bool) -> Result<()> {
        self.op(|t| t.set_protection(path, immutable, append))
    }

    fn attributes(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let i = self.resolve(path)?;
        Ok(self
            .vol
            .attrs(&i)?
            .into_iter()
            .map(|a| {
                let name = a.full_name();
                let value = if name.starts_with("system.posix_acl_") {
                    attr::acl_from_disk(&a.value).unwrap_or(a.value)
                } else {
                    a.value
                };
                (name, value)
            })
            .collect())
    }

    fn set_attribute(&mut self, path: &str, name: &str, value: Option<&[u8]>) -> Result<()> {
        let step = crate::fs_acl::access_step(name, value, FileSystem::lookup(self, path)?.mode)?;
        if let Some(m) = step.mode {
            self.set_permissions(path, m as u16)?;
        }
        if !step.store {
            // An ACL that only repeats the mode is not kept (and drops an old one).
            return match self.set_attribute(path, name, None) {
                Err(FsError::NotFound(_)) => Ok(()),
                r => r,
            };
        }
        self.op(|t| t.set_attribute(path, name, value))
    }
}
