//! HFS+ writing. Every operation runs in [`HfsPlus::txn`]: the metadata it
//! changes (catalog, extents and attributes B-trees, allocation bitmap,
//! volume headers) is staged in memory and committed as one journal
//! transaction; file content is written beforehand straight into blocks
//! that are free on disk, so a cut before the commit leaves them unused.
//!
//! What is kept exact: B-tree records, links and header counts; the
//! bitmap and the free block count; valences and folder counts; file and
//! folder counts and the next catalog node id; thread records; the
//! has-attributes / has-security flags; hard link chains (Mac OS X 10.5
//! style, with the indirect node in the hidden folder); both volume
//! headers.

use std::io::Read;

use crate::disk::DiskSource;

use super::btree::{Grow, Run, Tree, TreeKind};
use super::format::*;
use super::unicode as uni;
use super::{HfsPlus, Item, Link, VolIo, record_runs};
use crate::fs_core::{FsError, Result};
use crate::fs_engine::WriteBlock;
use crate::fs_hfsplus::journal::{InfoBlock, JIB_NEED_INIT, Journal, JournalHeader};

#[path = "fs_hfsplus_dirlink.rs"]
mod dirlink;

fn refuse(why: impl Into<String>) -> FsError {
    FsError::WriteRefused(why.into())
}

/// Splits "/a/b/c" into ("/a/b", "c").
fn parent_of(path: &str) -> Result<(String, String)> {
    crate::fs_core::split_parent(path)?.ok_or_else(|| refuse("the root cannot be changed this way"))
}

const CHUNK: usize = 1 << 20;
/// As many attribute records as the reader takes for one file.
/// The attribute names this engine maps onto the catalog record.
const FINDER_INFO: &str = "com.apple.FinderInfo";
const RESOURCE_FORK: &str = "com.apple.ResourceFork";
const DECMPFS: &str = "com.apple.decmpfs";
const SECURITY: &str = "com.apple.system.Security";
pub(super) const POSIX_ACL_ACCESS: &str = "system.posix_acl_access";
pub(super) const POSIX_ACL_DEFAULT: &str = "system.posix_acl_default";

/// Why a volume without a journal is not written.
const NO_JOURNAL: &str = "no journal: a power cut could damage the catalog, so it stays read-only (on a Mac: diskutil enableJournal)";

/// Entries of a folder read at a time while it is deleted.
const DELETE_BATCH: usize = 4096;

impl HfsPlus {
    // ---- write gate ---------------------------------------------------------

    /// What in the volume header forbids writing, in the words both the
    /// report and the refusal use.
    fn header_blocks(&self) -> Vec<WriteBlock> {
        let mut out: Vec<WriteBlock> = Vec::new();
        let a = self.vh.attributes;
        if a & VOL_JOURNALED == 0 {
            out.push(WriteBlock::no_journal(NO_JOURNAL));
        } else if self.journal.is_none()
            && self
                .read_jib()
                .is_ok_and(|jib| jib.flags & JIB_NEED_INIT == 0)
        {
            // (A journal never used is set up at the first write.)
            out.push(WriteBlock::general("the journal could not be read"));
        }
        if !self.unknown.is_empty() {
            out.push(WriteBlock::feature(
                self.unknown.iter().map(ToString::to_string).collect(),
                format!("unknown volume features: {}", self.unknown.join(", ")),
            ));
        }
        for (bit, why) in [
            (VOL_HARDWARE_LOCK | VOL_SOFTWARE_LOCK, "the volume is locked"),
            (VOL_CONTENT_PROTECTION, "the volume uses content protection (encryption)"),
            (VOL_EXPANDED_TIMES, "the volume uses expanded timestamps"),
        ] {
            if a & bit != 0 {
                out.push(WriteBlock::general(why));
            }
        }
        out
    }

    /// Every reason the volume cannot be written, whether it was opened for
    /// writing or not (all of them, not the first).
    pub(super) fn blocks(&self) -> Vec<WriteBlock> {
        let kind = self.kind_name_str();
        let mut out = self.header_blocks();
        for b in &mut out {
            b.why = format!("{kind}: {}", b.why);
        }
        for why in self.dirty_all() {
            out.push(WriteBlock::dirty(why));
        }
        // A fault met while running (a commit that failed) is not in the
        // header; it is kept as it was said.
        if let Some(r) = &self.refusal {
            let said = format!("{kind}: {r}");
            if !out.iter().any(|b| b.why == said) {
                out.push(WriteBlock::general(said));
            }
        }
        out
    }

    /// Decides at open whether this volume accepts writes.
    pub(super) fn check_write(&mut self) -> Result<()> {
        if let Err(e) = self.src.inner().write_at(self.base, &[]) {
            self.refuse(&format!("the source does not accept writes ({e})"));
            return Ok(());
        }
        // an unreadable journal info block fails the open, not just writing
        if self.vh.attributes & VOL_JOURNALED != 0 && self.journal.is_none() {
            self.read_jib()?;
        }
        for b in self.header_blocks() {
            self.refuse(&b.why);
        }
        Ok(())
    }

    /// Why the volume is dirty, if it is.
    pub(super) fn dirty(&self) -> Option<String> {
        self.dirty_all().into_iter().next()
    }

    /// Every reason the volume counts as dirty.
    pub(super) fn dirty_all(&self) -> Vec<String> {
        let a = self.vh.attributes;
        let mut out = Vec::new();
        if a & (VOL_INCONSISTENT | VOL_BOOT_INCONSISTENT) != 0 {
            out.push(
                "the volume is marked inconsistent; check it with fsck_hfs or Disk Utility"
                    .to_string(),
            );
        }
        if self.vh.last_mounted == MOUNT_FSK {
            out.push(
                "the last journal replay failed (FSK!); check the volume with fsck_hfs".to_string(),
            );
        }
        if a & VOL_UNMOUNTED == 0 {
            out.push(
                "the volume was not cleanly unmounted (it may be in use); eject it properly first"
                    .to_string(),
            );
        }
        out
    }

    pub(super) fn can_write(&self) -> Result<()> {
        if !self.writable {
            return Err(refuse(format!(
                "{}: this volume is open read-only",
                self.kind_name_str()
            )));
        }
        if let Some(why) = &self.refusal {
            return Err(refuse(why.clone()));
        }
        if let Some(why) = self.dirty() {
            return Err(FsError::Dirty(why));
        }
        Ok(())
    }

    fn kind_name_str(&self) -> &'static str {
        if self.vh.is_hfsx() { "hfsx" } else { "hfs+" }
    }

    fn read_jib(&self) -> Result<InfoBlock> {
        let mut b = vec![0u8; 512];
        let at = self.vol() + self.vh.journal_info_block as u64 * self.bs;
        if self.src.inner().read_at(at, &mut b)? < 512 {
            return Err(FsError::Corrupt("journal info block".into()));
        }
        Ok(InfoBlock::parse(&b))
    }

    /// Sets up a journal that was never initialized (or was last mounted
    /// without journaling) the way xnu does, each step one sector write:
    /// header, info block flags, then the "HFSJ" mount version.
    fn prepare_journal(&mut self) -> Result<()> {
        if self.journal.is_some() && self.vh.last_mounted == MOUNT_HFSJ {
            return Ok(());
        }
        let jib = self.read_jib()?;
        let external = jib.flags & super::journal::JIB_ON_OTHER_DEVICE != 0 && self.src.has_journal_device();
        let at = self.journal_location(&jib, external, 64 * 1024)?;
        let vol = self.vol();
        let jib_at = vol + self.vh.journal_info_block as u64 * self.bs;
        let journal = if let Some(j) = self.journal.take() { j } else {
            let js = 512u32;
            // Like xnu: 1/2 of the journal at most, 16 KiB list headers.
            let header = JournalHeader {
                little: true,
                start: js as u64,
                end: js as u64,
                size: jib.size,
                blhdr_size: u32::try_from(jib.size / 4).map_or(16384, |q| q.min(16384)),
                jhdr_size: js,
                // Far from anything an older journal may hold.
                sequence: (now() ^ 0x5A5A_5A5A) & 0x00FF_FFFF,
            };
            let j = Journal { at, header };
            let jsrc = self.src.journal_src();
            // No stale list header may follow the (empty) start.
            crate::disk::write_all_at(jsrc, at + js as u64, &vec![0u8; js as usize])?;
            j.write_header(jsrc)?;
            jsrc.flush()?;
            let inner = self.src.inner();
            if jib.flags & JIB_NEED_INIT != 0 {
                let jat = jib_at;
                let mut b = vec![0u8; 512];
                inner.read_at(jat, &mut b)?;
                put32(&mut b, 0, jib.flags & !JIB_NEED_INIT);
                crate::disk::write_all_at(inner, jat, &b)?;
                inner.flush()?;
            }
            j
        };
        self.src.set_unit(journal.header.jhdr_size as u64);
        if self.vh.last_mounted != MOUNT_HFSJ {
            self.vh.last_mounted = MOUNT_HFSJ;
            let b = self.vh.bytes();
            let inner = self.src.inner();
            crate::disk::write_all_at(inner, vol + 1024, &b)?;
            inner.flush()?;
        }
        self.journal = Some(journal);
        crate::disk::clear_read_cache();
        Ok(())
    }

    /// Runs `f` as one journal transaction.
    pub(super) fn txn<T>(&mut self, f: impl FnOnce(&mut HfsPlus) -> Result<T>) -> Result<T> {
        // only a checked transaction can be turned away
        self.run_txn(f, false)?
            .ok_or_else(|| FsError::Corrupt("hfs+: a transaction did not run".into()))
    }

    /// Like `txn`, but says whether the change fits in the journal without
    /// writing anything when it does not.
    fn txn_fits<T>(&mut self, f: impl FnOnce(&mut HfsPlus) -> Result<T>) -> Result<Option<T>> {
        self.run_txn(f, true)
    }

    /// The body of both: `None` only when `check_fit` is set and the change
    /// does not fit (the volume is reloaded and nothing was written).
    fn run_txn<T>(
        &mut self,
        f: impl FnOnce(&mut HfsPlus) -> Result<T>,
        check_fit: bool,
    ) -> Result<Option<T>> {
        self.can_write()?;
        *self
            .decmpfs_cache
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.prepare_journal()?;
        self.alloc.freed.clear();
        self.src.begin();
        if check_fit {
            // stop as soon as it cannot fit, instead of gathering all of it
            self.src.limit(self.journal.as_ref().ok_or_else(|| FsError::broken("journal"))?.room());
        }
        let result = f(self).and_then(|v| {
            self.store_headers()?;
            Ok(v)
        });
        let units = self.src.take().unwrap_or_default();
        let too_big = check_fit && self.src.overflowed();
        let result = if too_big {
            Ok(None)
        } else {
            result.and_then(|v| {
                let journal = self.journal.as_mut().ok_or_else(|| FsError::broken("journal"))?;
                if check_fit && !journal.fits(&units) {
                    return Ok(None);
                }
                match journal.commit_to(self.src.journal_src(), self.src.inner(), self.base, &units) {
                    Ok(()) => Ok(Some(v)),
                    Err(e) => {
                        self.broken(&e);
                        Err(e)
                    }
                }
            })
        };
        crate::disk::clear_read_cache();
        self.alloc.freed.clear();
        if (result.is_err() || matches!(result, Ok(None)))
            && let Err(e) = self.reload()
        {
            // What is in memory can no longer be trusted; the caller is
            // told what failed first.
            self.refusal =
                Some(format!("the volume could not be read again after a failed change ({e}); open it again"));
            return result.and(Err(e));
        }
        result
    }

    /// A commit failed half-way: the journal holds what the volume needs,
    /// and only a new open (which replays it) gives a sound view.
    fn broken(&mut self, e: &FsError) {
        self.refusal = Some(format!(
            "a write to the device failed during a commit ({e}); open the volume again to replay its journal"
        ));
    }

    /// Re-reads everything from the volume (after a failed operation).
    fn reload(&mut self) -> Result<()> {
        if self.refusal.is_some() {
            return Ok(());
        }
        let mut head = vec![0u8; 512];
        if self.src.read_at(self.vol() + 1024, &mut head)? < 512 {
            return Err(FsError::Corrupt("volume header".into()));
        }
        self.vh = VolumeHeader::parse(&head)?;
        *self.decmpfs_cache.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
        self.load()
    }

    /// Writes both volume headers (staged).
    fn store_headers(&mut self) -> Result<()> {
        self.alloc.sync(&mut self.vh);
        self.vh.catalog = self.catalog.fork;
        self.vh.extents = self.extents.fork;
        if let Some(a) = &self.attributes {
            self.vh.attributes_file = a.fork;
        }
        self.vh.modify_date = now();
        self.vh.write_count = self.vh.write_count.wrapping_add(1);
        let b = self.vh.bytes();
        crate::disk::write_all_at(&self.src, self.vol() + 1024, &b)?;
        // `vol_len` is only the rest of the source when the partition's own size is not known,
        // so the alternate header is rewritten only where a volume header already is.
        let fs_len = self.vh.total_blocks as u64 * self.bs;
        let mut places = [self.vol_len, fs_len];
        if places[0] == places[1] {
            places[1] = 0;
        }
        for len in places {
            let Some(alt) = len.checked_sub(1024).filter(|a| *a >= 2048) else { continue };
            let mut sig = [0u8; 2];
            if super::read_exact(&self.src, self.vol() + alt, &mut sig).is_ok() && matches!(be16(&sig, 0), SIG_HFSPLUS | SIG_HFSX) {
                crate::disk::write_all_at(&self.src, self.vol() + alt, &b)?;
            }
        }
        Ok(())
    }

    // ---- B-tree helpers -------------------------------------------------------

    /// Creates an empty attributes B-tree on a volume that has none (like
    /// the one newfs_hfs makes: 8 KiB nodes, 16 nodes, 128 KiB).
    fn make_attributes(&mut self) -> Result<()> {
        const NS: usize = 8192;
        const NODES: u32 = 16;
        let vol = self.vol();
        let bs = self.bs;
        let size = NS as u64 * NODES as u64;
        let blocks = size.div_ceil(bs);
        if blocks as u32 as u64 != blocks {
            return Err(refuse("block size too small for an attributes file"));
        }
        let hint = self
            .vh
            .catalog
            .extents
            .iter()
            .map(|e| (e.start + e.count) as u64)
            .max()
            .unwrap_or(0);
        let got = self.alloc.alloc_raw(&self.src, vol, blocks, hint)?;
        if got.len() > 8 {
            return Err(refuse(
                "the free space is too fragmented for an attributes file",
            ));
        }
        let mut hdr = vec![0u8; 106];
        put16(&mut hdr, 18, NS as u16);
        put16(&mut hdr, 20, 266);
        put32(&mut hdr, 22, NODES);
        put32(&mut hdr, 26, NODES - 1);
        put32(&mut hdr, 32, 131072);
        put32(&mut hdr, 38, 6);
        let mut map = vec![0u8; NS - 14 - 106 - 128 - 8];
        map[0] = 0x80;
        let node = super::btree::Node {
            flink: 0,
            blink: 0,
            kind: super::btree::KIND_HEADER,
            height: 0,
            records: vec![hdr, vec![0u8; 128], map],
        };
        let first = node
            .encode(NS)
            .ok_or_else(|| refuse("attributes header node"))?;
        let mut fork = ForkData {
            logical_size: size,
            clump_size: 131072,
            total_blocks: blocks as u32,
            ..Default::default()
        };
        let mut runs = Vec::new();
        let mut file = 0u64;
        let mut img = first;
        img.resize(size as usize, 0);
        for (i, e) in got.iter().enumerate() {
            fork.extents[i] = *e;
            let at = (file * bs) as usize;
            let n = (e.count as u64 * bs) as usize;
            let mut chunk = vec![0u8; n];
            let avail = img.len().saturating_sub(at).min(n);
            chunk[..avail].copy_from_slice(&img[at..at + avail]);
            self.src.write_direct(vol + e.start as u64 * bs, &chunk)?;
            runs.push(Run {
                file,
                phys: e.start as u64,
                count: e.count as u64,
            });
            file += e.count as u64;
        }
        let io = VolIo {
            src: &self.src,
            vol,
            bs,
        };
        self.attributes = Some(Tree::open(
            &io,
            TreeKind::Attributes,
            CNID_ATTRIBUTES,
            fork,
            runs,
        )?);
        self.vh.attributes_file = fork;
        Ok(())
    }

    /// Runs `f` on a B-tree, with a grow function that allocates blocks.
    fn with_tree<T>(
        &mut self,
        which: TreeKind,
        f: impl FnOnce(&mut Tree, &VolIo, &mut Grow) -> Result<T>,
    ) -> Result<T> {
        if which == TreeKind::Attributes && self.attributes.is_none() {
            self.make_attributes()?;
        }
        let vol = self.vol();
        let bs = self.bs;
        let HfsPlus {
            src,
            alloc,
            catalog,
            extents,
            attributes,
            ..
        } = self;
        let tree: &mut Tree = match which {
            TreeKind::Catalog => catalog,
            TreeKind::Extents => extents,
            TreeKind::Attributes => attributes
                .as_mut()
                .ok_or_else(|| refuse("the volume has no attributes file"))?,
        };
        let src: &super::journal::Staged = src;
        let io = VolIo { src, vol, bs };
        let mut grow =
            |t: &mut Tree, bytes: u64| -> Result<()> { grow_tree(src, vol, bs, alloc, t, bytes) };
        f(tree, &io, &mut grow)
    }

    fn tree_insert(&mut self, which: TreeKind, rec: &[u8]) -> Result<()> {
        self.with_tree(which, |t, io, g| t.insert(io, rec, g))
    }

    fn tree_replace(&mut self, which: TreeKind, rec: &[u8]) -> Result<()> {
        self.with_tree(which, |t, io, g| t.replace(io, rec, g))
    }

    fn tree_delete(&mut self, which: TreeKind, key: &[u8]) -> Result<bool> {
        self.with_tree(which, |t, io, g| t.delete(io, key, g))
    }

    fn cat_put(&mut self, key: &CatKey, rec: &CatRecord, new: bool) -> Result<()> {
        let mut r = key.bytes();
        r.extend_from_slice(&rec.bytes());
        if new {
            self.tree_insert(TreeKind::Catalog, &r)
        } else {
            self.tree_replace(TreeKind::Catalog, &r)
        }
    }

    fn thread_put(
        &mut self,
        id: u32,
        dir: bool,
        parent: u32,
        name: &[u16],
        new: bool,
    ) -> Result<()> {
        let key = CatKey {
            parent: id,
            name: Vec::new(),
        };
        let mut r = key.bytes();
        r.extend_from_slice(&thread_bytes(
            if dir {
                REC_FOLDER_THREAD
            } else {
                REC_FILE_THREAD
            },
            parent,
            name,
        ));
        if new {
            self.tree_insert(TreeKind::Catalog, &r)
        } else {
            self.tree_replace(TreeKind::Catalog, &r)
        }
    }

    fn cat_remove(&mut self, key: &CatKey, id: u32) -> Result<()> {
        if !self.tree_delete(TreeKind::Catalog, &key.bytes())? {
            return Err(FsError::Corrupt("catalog record vanished".into()));
        }
        let thread = CatKey {
            parent: id,
            name: Vec::new(),
        };
        self.tree_delete(TreeKind::Catalog, &thread.bytes())?;
        Ok(())
    }

    /// Changes the record of node `id` in place.
    fn update(&mut self, id: u32, f: impl FnOnce(&mut CatRecord)) -> Result<CatRecord> {
        let (key, mut rec) = self
            .record_by_id(id)?
            .ok_or_else(|| FsError::Corrupt(format!("node {id} has no thread")))?;
        f(&mut rec);
        self.cat_put(&key, &rec, false)?;
        Ok(rec)
    }

    /// A folder gained or lost entries.
    fn touch_dir(&mut self, id: u32, entries: i32, folders: i32) -> Result<()> {
        let t = now();
        self.update(id, |r| {
            r.valence = r.valence.saturating_add_signed(entries);
            if r.flags & FL_HAS_FOLDER_COUNT != 0 {
                r.folder_count = r.folder_count.saturating_add_signed(folders);
            }
            r.modify = t;
            r.attr_mod = t;
        })?;
        Ok(())
    }

    /// Next catalog node id. Past the end of the id space Apple's driver sets
    /// the "ids reused" volume flag, restarts at the first user id and skips
    /// every id that still has a thread record (TN1150, Volume Header).
    fn next_id(&mut self) -> Result<u32> {
        const FIRST_USER: u32 = 16;
        if self.vh.attributes & VOL_CNIDS_REUSED == 0 && self.vh.next_cnid < u32::MAX - 1 {
            let id = self.vh.next_cnid;
            self.vh.next_cnid += 1;
            return Ok(id);
        }
        self.vh.attributes |= VOL_CNIDS_REUSED;
        let mut id = self.vh.next_cnid;
        if !(FIRST_USER..u32::MAX - 1).contains(&id) {
            id = FIRST_USER;
        }
        let start = id;
        // at most one taken id per record of the catalog
        let mut tries = 0u64;
        loop {
            tries += 1;
            if tries > u64::from(self.catalog.header.leaf_records) + 1 {
                return Err(refuse("no catalog node ids left"));
            }
            if self.thread(id)?.is_none() {
                self.vh.next_cnid = if id + 1 >= u32::MAX - 1 {
                    FIRST_USER
                } else {
                    id + 1
                };
                return Ok(id);
            }
            id = if id + 1 >= u32::MAX - 1 {
                FIRST_USER
            } else {
                id + 1
            };
            if id == start {
                return Err(refuse("no catalog node ids left"));
            }
        }
    }

    /// Adds a new folder or file record (and its thread) in `parent`.
    fn create(&mut self, parent: u32, name: &[u16], rec: &CatRecord) -> Result<()> {
        let key = CatKey {
            parent,
            name: name.to_vec(),
        };
        self.cat_put(&key, rec, true)?;
        self.thread_put(rec.id, rec.is_dir(), parent, name, true)?;
        let dir = rec.is_dir();
        self.touch_dir(parent, 1, dir as i32)?;
        if dir {
            self.vh.folder_count = self.vh.folder_count.saturating_add(1);
        } else {
            self.vh.file_count = self.vh.file_count.saturating_add(1);
        }
        Ok(())
    }

    // ---- forks ------------------------------------------------------------------

    /// Fresh blocks holding `len` bytes read from `data`.
    fn write_content(&mut self, len: u64, data: &mut dyn Read, hint: u64) -> Result<Vec<Extent>> {
        let blocks = len.div_ceil(self.bs);
        let extents = self
            .alloc
            .alloc(&self.src, self.vol(), blocks, hint, &mut self.vh)?;
        let mut left = len;
        let mut buf = vec![0u8; CHUNK];
        for e in &extents {
            let mut at = e.start as u64 * self.bs;
            let end = at + e.count as u64 * self.bs;
            while at < end {
                let n = ((end - at) as usize).min(CHUNK);
                let real = (left.min(n as u64)) as usize;
                data.read_exact(&mut buf[..real]).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        refuse("the source ended before its announced length")
                    } else {
                        FsError::Io(e)
                    }
                })?;
                buf[real..n].fill(0);
                self.src.write_direct(self.vol() + at, &buf[..n])?;
                left -= real as u64;
                at += n as u64;
            }
        }
        Ok(extents)
    }

    /// The fork record for these extents; the ones after the eighth go to
    /// extents overflow records.
    fn make_fork(
        &mut self,
        id: u32,
        fork_type: u8,
        extents: Vec<Extent>,
        len: u64,
    ) -> Result<ForkData> {
        let merged = merge_adjacent(extents);
        let mut fork = ForkData {
            logical_size: len,
            clump_size: 0,
            total_blocks: merged.iter().map(|e| e.count).sum(),
            extents: [Extent::default(); 8],
        };
        for (i, (file_block, rec)) in extent_records(&merged).into_iter().enumerate() {
            if i == 0 {
                fork.extents = rec;
            } else {
                let mut r = ExtKey {
                    fork: fork_type,
                    file: id,
                    start: file_block,
                }
                .bytes();
                let mut body = vec![0u8; 64];
                put_extents(&mut body, &rec);
                r.extend_from_slice(&body);
                self.tree_insert(TreeKind::Extents, &r)?;
            }
        }
        Ok(fork)
    }

    /// Gives `count` blocks at `phys` back to the allocation bitmap.
    fn mark_free(&mut self, phys: u64, count: u64) -> Result<()> {
        self.alloc
            .mark(&self.src, self.vol(), phys, count, false, &mut self.vh)
    }

    /// Frees the blocks of a fork and drops its overflow records.
    fn free_fork(&mut self, id: u32, fork_type: u8, fork: &ForkData) -> Result<()> {
        if fork.total_blocks == 0 {
            return Ok(());
        }
        let runs = self.fork_runs(id, fork_type, fork)?;
        for r in &runs {
            self.mark_free(r.phys, r.count)?;
        }
        let in_record = record_runs(fork);
        let first: u64 = in_record.iter().map(|r| r.count).sum();
        // Read where the overflow records start before any of them goes.
        let total: u64 = runs.iter().map(|r| r.count).sum();
        let mut starts = Vec::new();
        self.overflow_chain(id, fork_type, first, total, |at| starts.push(at))?;
        for s in starts {
            let key = ExtKey {
                fork: fork_type,
                file: id,
                start: s as u32,
            };
            self.tree_delete(TreeKind::Extents, &key.bytes())?;
        }
        Ok(())
    }

    // ---- attributes ---------------------------------------------------------------

    /// The largest attribute value kept inline (xnu's rule).
    fn max_inline(&self) -> usize {
        let ns = self.attributes.as_ref().map_or(4096, |t| t.node_size());
        // nodes of 512 bytes leave no room for an inline value
        let max = (ns.saturating_sub(14 + 6) / 2).saturating_sub(268 + 16);
        max & !1
    }

    /// Removes attribute `name` of `id` (all its records, freeing its
    /// blocks). False when there was none.
    fn attr_remove(&mut self, id: u32, name: &[u16]) -> Result<bool> {
        let recs: Vec<(AttrKey, Vec<u8>)> = self
            .attribute_records(id)?
            .into_iter()
            .filter(|(k, _)| k.name == name)
            .collect();
        if recs.is_empty() {
            return Ok(false);
        }
        for (key, data) in &recs {
            self.free_attr_runs(data)?;
            self.tree_delete(TreeKind::Attributes, &key.bytes())?;
        }
        Ok(true)
    }

    /// Frees the blocks an attribute record points at.
    fn free_attr_runs(&mut self, data: &[u8]) -> Result<()> {
        if data.len() < 4 {
            return Ok(());
        }
        match be32(data, 0) {
            ATTR_FORK if data.len() >= 88 => {
                for r in record_runs(&ForkData::parse(&data[8..88])) {
                    self.mark_free(r.phys, r.count)?;
                }
            }
            ATTR_EXTENTS if data.len() >= 72 => {
                for e in parse_extents(&data[8..72]).into_iter().filter(|e| e.count != 0) {
                    self.mark_free(e.start as u64, e.count as u64)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Stores attribute `name` of `id` (replacing it).
    fn attr_store(&mut self, id: u32, name: &[u16], value: &[u8]) -> Result<()> {
        self.attr_remove(id, name)?;
        let key = AttrKey {
            file: id,
            start: 0,
            name: name.to_vec(),
        };
        if value.len() <= self.max_inline() {
            let mut r = key.bytes();
            let mut body = vec![0u8; 16 + value.len()];
            put32(&mut body, 0, ATTR_INLINE);
            put32(&mut body, 12, value.len() as u32);
            body[16..].copy_from_slice(value);
            if body.len() % 2 == 1 {
                body.push(0);
            }
            r.extend_from_slice(&body);
            return self.tree_insert(TreeKind::Attributes, &r);
        }
        let hint = self.vh.next_allocation as u64;
        let extents = self.write_content(value.len() as u64, &mut &value[..], hint)?;
        let merged = merge_adjacent(extents);
        for (i, (file_block, ext)) in extent_records(&merged).into_iter().enumerate() {
            let k = AttrKey {
                file: id,
                start: file_block,
                name: name.to_vec(),
            };
            let mut r = k.bytes();
            if i == 0 {
                let fork = ForkData {
                    logical_size: value.len() as u64,
                    clump_size: 0,
                    total_blocks: merged.iter().map(|e| e.count).sum(),
                    extents: ext,
                };
                let mut body = vec![0u8; 88];
                put32(&mut body, 0, ATTR_FORK);
                fork.store(&mut body[8..88]);
                r.extend_from_slice(&body);
            } else {
                let mut body = vec![0u8; 72];
                put32(&mut body, 0, ATTR_EXTENTS);
                put_extents(&mut body[8..72], &ext);
                r.extend_from_slice(&body);
            }
            self.tree_insert(TreeKind::Attributes, &r)?;
        }
        Ok(())
    }

    /// Keeps the has-attributes and has-security flags of `id` exact.
    fn attr_flags(&mut self, id: u32) -> Result<()> {
        let recs = self.attribute_records(id)?;
        let security: Vec<u16> = SECURITY.encode_utf16().collect();
        let any = !recs.is_empty();
        let sec = recs.iter().any(|(k, _)| k.name == security);
        let t = now();
        self.update(id, |r| {
            r.flags &= !(FL_HAS_ATTRIBUTES | FL_HAS_SECURITY);
            if any {
                r.flags |= FL_HAS_ATTRIBUTES;
            }
            if sec {
                r.flags |= FL_HAS_SECURITY;
            }
            r.attr_mod = t;
        })?;
        Ok(())
    }

    /// Drops every attribute of `id`.
    fn attr_clear(&mut self, id: u32) -> Result<()> {
        let mut names: Vec<Vec<u16>> = self
            .attribute_records(id)?
            .into_iter()
            .map(|(k, _)| k.name)
            .collect();
        names.dedup();
        for n in names {
            self.attr_remove(id, &n)?;
        }
        Ok(())
    }

    // ---- paths ------------------------------------------------------------------------

    /// The folder where `path` goes, the stored name, and what is there now.
    fn place(&self, path: &str) -> Result<(Item, Vec<u16>, Option<Item>)> {
        let (folder, name) = parent_of(path)?;
        let dir = self.item(&folder)?;
        if !dir.is_dir() {
            return Err(FsError::NotADirectory(folder));
        }
        if name.contains('\0') {
            return Err(refuse("invalid name"));
        }
        let units = uni::to_hfs(&name);
        if units.is_empty() || units.len() > 255 {
            return Err(refuse("the name is too long for HFS+ (255 UTF-16 units)"));
        }
        let key = CatKey {
            parent: dir.rec.id,
            name: units.clone(),
        };
        if self.hidden(&key) || self.hard_link_dir(dir.rec.id) {
            return Err(refuse("this name is reserved by HFS+"));
        }
        let existing = match self.find_record(dir.rec.id, &units)? {
            Some(own) => {
                // The stored name may differ (case, ignorables).
                let real = self.stored_key(&key)?.unwrap_or(key);
                Some(self.resolve(real, own)?)
            }
            None => None,
        };
        Ok((dir, units, existing))
    }

    /// Whether folder `id` is one of the two that keep the indirect nodes
    /// of hard links.
    fn hard_link_dir(&self, id: u32) -> bool {
        id != 0 && (id == self.file_links_dir || id == self.dir_links_dir)
    }

    /// The hard link folders and what they hold are not removed or moved by
    /// name: the links that point there would be left broken.
    fn check_not_link_store(&self, item: &Item) -> Result<()> {
        if self.hard_link_dir(item.own.id) || self.hard_link_dir(item.key.parent) {
            return Err(refuse("this name is reserved by HFS+"));
        }
        Ok(())
    }

    fn check_change(item: &Item) -> Result<()> {
        let f = item.rec.bsd.admin_flags | item.rec.bsd.owner_flags;
        if f & UF_IMMUTABLE != 0 {
            return Err(refuse("the item is immutable"));
        }
        Ok(())
    }

    fn check_remove(item: &Item) -> Result<()> {
        let f = item.rec.bsd.admin_flags | item.rec.bsd.owner_flags;
        if f & (UF_IMMUTABLE | UF_APPEND) != 0 {
            return Err(refuse("the item is immutable or append-only"));
        }
        Ok(())
    }

    fn check_dir_open(&self, dir: &Item) -> Result<()> {
        let f = dir.rec.bsd.admin_flags | dir.rec.bsd.owner_flags;
        if f & UF_IMMUTABLE != 0 {
            return Err(refuse(crate::refusal::FOLDER_IMMUTABLE));
        }
        Ok(())
    }

    fn new_owner(dir: &Item) -> (u32, u32) {
        (dir.rec.bsd.owner, dir.rec.bsd.group)
    }

    // ---- operations ------------------------------------------------------------------

    pub(super) fn w_write_from(&mut self, path: &str, len: u64, data: &mut dyn Read) -> Result<()> {
        self.txn(|fs| fs.write_in(path, len, data))
    }

    fn write_in(&mut self, path: &str, len: u64, data: &mut dyn Read) -> Result<()> {
        let (dir, name, existing) = self.place(path)?;
        let t = now();
        if let Some(item) = existing {
            if item.is_dir() {
                return Err(refuse("a directory already exists with this name"));
            }
            if item.is_symlink() {
                return Err(refuse(
                    "a symbolic link already exists with this name; delete it first",
                ));
            }
            Self::check_change(&item)?;
            let f = item.rec.bsd.admin_flags | item.rec.bsd.owner_flags;
            if f & UF_APPEND != 0 {
                return Err(refuse(crate::refusal::FILE_APPEND_ONLY));
            }
            let id = item.rec.id;
            let hint = item.rec.data.extents[0].start as u64;
            let extents = self.write_content(len, data, hint)?;
            let mut rec = item.rec.clone();
            self.free_fork(id, FORK_DATA, &rec.data)?;
            if item.compressed() {
                self.free_fork(id, FORK_RSRC, &rec.rsrc)?;
                rec.rsrc = ForkData::default();
                rec.bsd.owner_flags &= !UF_COMPRESSED;
                self.attr_remove(id, &DECMPFS.encode_utf16().collect::<Vec<_>>())?;
            }
            rec.data = self.make_fork(id, FORK_DATA, extents, len)?;
            rec.modify = t;
            rec.attr_mod = t;
            let (key, _) = self
                .record_by_id(id)?
                .ok_or_else(|| FsError::Corrupt("file without thread".into()))?;
            if item.compressed() {
                // Flags follow the attribute change.
                self.cat_put(&key, &rec, false)?;
                self.attr_flags(id)?;
            } else {
                self.cat_put(&key, &rec, false)?;
            }
            Ok(())
        } else {
            self.check_dir_open(&dir)?;
            let id = self.next_id()?;
            let extents = self.write_content(len, data, self.vh.next_allocation as u64)?;
            let mut rec = CatRecord::new_file(id, t);
            let (uid, gid) = Self::new_owner(&dir);
            rec.bsd.owner = uid;
            rec.bsd.group = gid;
            rec.bsd.mode = S_IFREG | 0o644;
            rec.data = self.make_fork(id, FORK_DATA, extents, len)?;
            self.create(dir.rec.id, &name, &rec)
        }
    }

    pub(super) fn w_make_dir(&mut self, path: &str) -> Result<()> {
        self.txn(|fs| {
            let (dir, name, existing) = fs.place(path)?;
            if existing.is_some() {
                return Err(refuse(format!("'{}' already exists", uni::from_hfs(&name))));
            }
            fs.check_dir_open(&dir)?;
            let id = fs.next_id()?;
            let mut rec = CatRecord::new_folder(id, now());
            let (uid, gid) = Self::new_owner(&dir);
            rec.bsd.owner = uid;
            rec.bsd.group = gid;
            rec.bsd.mode = S_IFDIR | 0o755;
            if fs.vh.is_hfsx() {
                rec.flags |= FL_HAS_FOLDER_COUNT;
            }
            fs.create(dir.rec.id, &name, &rec)
        })
    }

    pub(super) fn w_symlink(&mut self, path: &str, to: &str) -> Result<()> {
        self.txn(|fs| {
            let text = to.as_bytes();
            if text.is_empty() || text.len() > 1024 || text.contains(&0) {
                return Err(refuse("invalid link target"));
            }
            let (dir, name, existing) = fs.place(path)?;
            if existing.is_some() {
                return Err(refuse(format!("'{}' already exists", uni::from_hfs(&name))));
            }
            fs.check_dir_open(&dir)?;
            let id = fs.next_id()?;
            let extents = fs.write_content(
                text.len() as u64,
                &mut &text[..],
                fs.vh.next_allocation as u64,
            )?;
            let mut rec = CatRecord::new_file(id, now());
            let (uid, gid) = Self::new_owner(&dir);
            rec.bsd.owner = uid;
            rec.bsd.group = gid;
            rec.bsd.mode = S_IFLNK | 0o755;
            rec.file_type = TYPE_SYMLINK;
            rec.creator = CREATOR_SYMLINK;
            rec.data = fs.make_fork(id, FORK_DATA, extents, text.len() as u64)?;
            fs.create(dir.rec.id, &name, &rec)
        })
    }

    pub(super) fn w_delete(&mut self, path: &str, recursive: bool) -> Result<()> {
        let item = self.item(path)?;
        if item.key.parent == CNID_ROOT_PARENT {
            return Err(refuse("the root cannot be deleted"));
        }
        if !recursive || !Self::descends(&item) {
            return self.txn(|fs| {
                let item = fs.item(path)?;
                fs.delete_one(&item)
            });
        }
        // The whole tree in one transaction when the journal holds it.
        let whole = self.txn_fits(|fs| {
            let item = fs.item(path)?;
            fs.delete_tree(&item, 0, false)
        })?;
        if whole.is_some() {
            return Ok(());
        }
        // Otherwise one transaction per item, deepest first.
        let item = self.item(path)?;
        self.delete_tree(&item, 0, true)
    }

    /// Whether deleting `item` deletes what is inside it: a folder, or the
    /// last name of a linked folder. Other names of a linked folder only go
    /// away themselves.
    fn descends(item: &Item) -> bool {
        item.is_dir()
            && match item.link {
                Link::None => true,
                Link::Dir => item.rec.bsd.special <= 1,
                Link::File => false,
            }
    }

    /// A folder chain deeper than any real volume (or a catalog loop) would overflow the stack.
    fn deep_check(depth: u32) -> Result<()> {
        if depth > 1024 {
            return Err(FsError::Corrupt("the folders nest too deeply".into()));
        }
        Ok(())
    }

    /// Deletes `item` and what is in it, deepest first: each deletion a
    /// transaction of its own with `steps`, else inside the caller's. Items
    /// are followed by their records, never by name (a name may not be
    /// text).
    fn delete_tree(&mut self, item: &Item, depth: u32, steps: bool) -> Result<()> {
        // A folder being emptied, on the heap: the nesting may be deep.
        struct Level {
            folder: Item,
            last: Option<CatKey>,
            batch: std::vec::IntoIter<(CatKey, CatRecord)>,
        }
        let level = |folder: Item| Level { folder, last: None, batch: Vec::new().into_iter() };
        let mut stack: Vec<Level> = Vec::new();
        let mut next = Some(item.clone());
        loop {
            if let Some(item) = next.take() {
                if Self::descends(&item) {
                    Self::deep_check(depth + stack.len() as u32)?;
                    stack.push(level(item));
                } else {
                    self.delete_step(item.own.id, steps)?;
                }
            }
            let Some(top) = stack.last_mut() else {
                return Ok(());
            };
            if let Some((key, own)) = top.batch.next() {
                next = Some(self.resolve(key, own)?);
                continue;
            }
            let batch = self.children_after(top.folder.rec.id, top.last.as_ref(), DELETE_BATCH)?;
            if let Some((end, _)) = batch.last() {
                top.last = Some(end.clone());
                top.batch = batch.into_iter();
            } else {
                let id = top.folder.own.id;
                stack.pop();
                self.delete_step(id, steps)?;
            }
        }
    }

    /// Deletes the (now empty) item `id`, with `steps` in a transaction of
    /// its own.
    fn delete_step(&mut self, id: u32, steps: bool) -> Result<()> {
        let one = |fs: &mut Self| {
            let fresh = match fs.record_by_id(id)? {
                Some((key, own)) => fs.resolve(key, own)?,
                None => return Err(FsError::Corrupt("item vanished".into())),
            };
            fs.delete_one(&fresh)
        };
        if steps { self.txn(one) } else { one(self) }
    }

    /// Deletes a file, a link or an empty folder.
    fn delete_one(&mut self, item: &Item) -> Result<()> {
        Self::check_remove(item)?;
        self.check_not_link_store(item)?;
        if item.key.parent == CNID_ROOT_PARENT {
            return Err(refuse("the root cannot be deleted"));
        }
        let parent = item.key.parent;
        if item.is_dir() && item.link == Link::Dir {
            return self.unlink_dir(item);
        }
        if item.is_dir() {
            // the count on disk is only a cache of what the catalog holds
            if item.rec.valence != 0 || !self.children_after(item.rec.id, None, 1)?.is_empty() {
                return Err(refuse(crate::refusal::FOLDER_NOT_EMPTY));
            }
            self.attr_clear(item.rec.id)?;
            self.cat_remove(&item.key, item.rec.id)?;
            self.touch_dir(parent, -1, -1)?;
            self.vh.folder_count = self.vh.folder_count.saturating_sub(1);
            return Ok(());
        }
        match item.link {
            Link::File => {
                self.unlink_hard(item)?;
            }
            _ => {
                self.remove_file(&item.key, &item.rec)?;
            }
        }
        self.touch_dir(parent, -1, 0)
    }

    /// Removes a plain file record with its forks and attributes.
    fn remove_file(&mut self, key: &CatKey, rec: &CatRecord) -> Result<()> {
        self.free_fork(rec.id, FORK_DATA, &rec.data)?;
        self.free_fork(rec.id, FORK_RSRC, &rec.rsrc)?;
        self.attr_clear(rec.id)?;
        self.cat_remove(key, rec.id)?;
        self.vh.file_count = self.vh.file_count.saturating_sub(1);
        Ok(())
    }

    /// Removes one hard link; the indirect node goes with the last one.
    fn unlink_hard(&mut self, item: &Item) -> Result<()> {
        let link = &item.own;
        let inode = item.rec.clone();
        self.cat_remove(&item.key, link.id)?;
        self.attr_clear(link.id)?;
        self.vh.file_count = self.vh.file_count.saturating_sub(1);
        let chain = link.flags & FL_HAS_LINK_CHAIN != 0;
        let (prev, next) = if chain {
            (link.bsd.owner, link.bsd.group)
        } else {
            (0, 0)
        };
        // the neighbours of the chain must be links of this very file
        for id in [prev, next] {
            if id == 0 {
                continue;
            }
            let ok = self.record_by_id(id)?.is_some_and(|(_, r)| {
                r.file_type == TYPE_HARDLINK && r.bsd.special == item.own.bsd.special
            });
            if !ok {
                return Err(FsError::Corrupt("broken hard link chain".into()));
            }
        }
        if prev != 0 {
            self.update(prev, |r| r.bsd.group = next)?;
        }
        if next != 0 {
            self.update(next, |r| r.bsd.owner = prev)?;
        }
        let count = inode.bsd.special.saturating_sub(1);
        let t = now();
        if count == 0 {
            let (key, rec) = self
                .record_by_id(inode.id)?
                .ok_or_else(|| FsError::Corrupt("indirect node without thread".into()))?;
            self.remove_file(&key, &rec)?;
            self.touch_dir(key.parent, -1, 0)?;
        } else {
            self.update(inode.id, |r| {
                r.bsd.special = count;
                if chain && r.valence == link.id {
                    r.valence = next;
                }
                r.attr_mod = t;
            })?;
        }
        Ok(())
    }

    pub(super) fn w_rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.txn(|fs| fs.rename_in(from, to, false))
    }

    /// Like `w_rename`, but replaces a file or link (or an empty folder) at
    /// the destination, in the same journal transaction.
    pub(super) fn w_rename_over(&mut self, from: &str, to: &str) -> Result<()> {
        self.txn(|fs| fs.rename_in(from, to, true))
    }

    /// Whether `src` may take the place of `target`.
    fn check_replace(src: &Item, target: &Item) -> Result<()> {
        Self::check_remove(target)?;
        if src.is_dir() && target.is_dir() {
            if target.rec.valence != 0 {
                return Err(refuse(crate::refusal::FOLDER_OVER_FULL));
            }
        } else if let Some(why) = crate::refusal::kinds_clash(src.is_dir(), target.is_dir()) {
            return Err(refuse(why));
        }
        Ok(())
    }

    fn rename_in(&mut self, from: &str, to: &str, over: bool) -> Result<()> {
        let src = self.item(from)?;
        if src.key.parent == CNID_ROOT_PARENT {
            return Err(refuse("the root cannot be renamed"));
        }
        Self::check_remove(&src)?;
        self.check_not_link_store(&src)?;
        let (dir, name, existing) = self.place(to)?;
        self.check_dir_open(&dir)?;
        if src.is_dir() {
            // Not into itself.
            if self.on_path_to_root(dir.rec.id, &[src.own.id, src.rec.id])? {
                return Err(refuse("a folder cannot be moved into itself"));
            }
        }
        // The name found may be the source itself under another spelling (case, ignorables):
        // that is a plain rename of the same record.
        // Renamed to the very name it has: nothing to do.
        if existing.as_ref().is_some_and(|t| t.own.id == src.own.id && t.key.parent == src.key.parent && t.key.name == name) {
            return Ok(());
        }
        let existing = existing.filter(|t| !(t.own.id == src.own.id && t.key.parent == src.key.parent));
        if let Some(target) = existing {
            if !over {
                return Err(refuse(format!("'{}' already exists", uni::from_hfs(&name))));
            }
            let same_file = target.own.id == src.own.id
                || (matches!(src.link, Link::File)
                    && matches!(target.link, Link::File)
                    && src.rec.id == target.rec.id);
            if same_file {
                // The same file under two names: nothing to do.
                return Ok(());
            }
            Self::check_replace(&src, &target)?;
            self.delete_one(&target)?;
        }
        // The source may have moved in the B-tree; read it again.
        let (key, own) = self
            .record_by_id(src.own.id)?
            .ok_or_else(|| FsError::Corrupt("source vanished".into()))?;
        let is_dir = own.is_dir();
        let counts_as_folder = is_dir || src.link == Link::Dir;
        let child_links = src.link == Link::Dir || (is_dir && own.flags & FL_HAS_CHILD_LINK != 0);
        if !self.tree_delete(TreeKind::Catalog, &key.bytes())? {
            return Err(FsError::Corrupt("source record vanished".into()));
        }
        let mut own = own;
        own.attr_mod = now();
        let new_key = CatKey {
            parent: dir.rec.id,
            name: name.clone(),
        };
        self.cat_put(&new_key, &own, true)?;
        self.thread_put(own.id, is_dir, dir.rec.id, &name, false)?;
        if key.parent == dir.rec.id {
            self.touch_dir(dir.rec.id, 0, 0)?;
        } else {
            self.touch_dir(key.parent, -1, -(counts_as_folder as i32))?;
            self.touch_dir(dir.rec.id, 1, counts_as_folder as i32)?;
        }
        if child_links {
            self.mark_child_link(dir.rec.id)?;
        }
        Ok(())
    }

    /// Creates an invisible, immutable folder in the root: the private
    /// folder that holds the targets of hard links. `mode` is its BSD mode
    /// and `special` the link count field (1 marks the folder-link store).
    pub(super) fn make_hidden_folder(
        &mut self,
        name: &[u16],
        mode: u16,
        special: u32,
    ) -> Result<(u32, CatRecord)> {
        let id = self.next_id()?;
        let mut rec = CatRecord::new_folder(id, self.vh.create_date);
        rec.bsd.mode = mode;
        rec.bsd.owner_flags = UF_IMMUTABLE;
        rec.bsd.special = special;
        rec.flags |= FL_HAS_FOLDER_COUNT;
        // Location (v, h) then flags, as FndrDirInfo: rect(8) flags(2) point(4):
        // invisible and name locked, placed at (16384, 16384).
        let mut f = [0u8; 32];
        f[8..10].copy_from_slice(&0x5000u16.to_be_bytes());
        f[10..12].copy_from_slice(&16384u16.to_be_bytes());
        f[12..14].copy_from_slice(&16384u16.to_be_bytes());
        rec.set_finder_info(&f);
        self.create(CNID_ROOT, name, &rec)?;
        Ok((id, rec))
    }

    /// The hidden folder of file hard links, made when missing.
    fn links_dir(&mut self) -> Result<CatRecord> {
        if self.file_links_dir != 0
            && let Some((_, r)) = self.record_by_id(self.file_links_dir)?
        {
            return Ok(r);
        }
        let (id, rec) = self.make_hidden_folder(&private_dir_name(), S_IFDIR, 0)?;
        self.file_links_dir = id;
        Ok(rec)
    }

    pub(super) fn w_hard_link(&mut self, existing: &str, new: &str) -> Result<()> {
        self.txn(|fs| fs.link_in(existing, new))
    }

    fn link_in(&mut self, existing: &str, new: &str) -> Result<()> {
        let src = self.item(existing)?;
        if src.is_dir() {
            return Err(refuse("folders cannot be hard linked"));
        }
        if src.is_symlink() {
            return Err(refuse("symbolic links are not hard linked on HFS+"));
        }
        Self::check_change(&src)?;
        let (dir, name, there) = self.place(new)?;
        if there.is_some() {
            return Err(refuse(format!("'{}' already exists", uni::from_hfs(&name))));
        }
        self.check_dir_open(&dir)?;
        let privdir = self.links_dir()?;
        let t = now();
        let link_record = |id: u32, inode_num: u32, chain: bool, prev: u32, next: u32| {
            let mut r = CatRecord::new_file(id, privdir.create);
            r.modify = t;
            r.attr_mod = t;
            r.access = t;
            r.file_type = TYPE_HARDLINK;
            r.creator = CREATOR_HFSPLUS;
            r.bsd.special = inode_num;
            r.bsd.mode = S_IFREG | 0o444;
            if chain {
                r.flags |= FL_HAS_LINK_CHAIN;
                r.bsd.owner = prev;
                r.bsd.group = next;
            }
            r
        };
        if src.link == Link::File {
            let inode = src.rec.clone();
            let chain = inode.flags & FL_HAS_LINK_CHAIN != 0;
            let id = self.next_id()?;
            let first = inode.valence;
            let num = src.own.bsd.special;
            let rec = link_record(id, num, chain, 0, if chain { first } else { 0 });
            self.create(dir.rec.id, &name, &rec)?;
            if chain && first != 0 {
                self.update(first, |r| r.bsd.owner = id)?;
            }
            self.update(inode.id, |r| {
                r.bsd.special = r.bsd.special.saturating_add(1);
                if chain {
                    r.valence = id;
                }
                r.attr_mod = t;
            })?;
        } else {
            let mut inode = src.rec.clone();
            let num = inode.id;
            let inode_name: Vec<u16> = format!("iNode{num}").encode_utf16().collect();
            // The file becomes the indirect node in the hidden folder.
            self.tree_delete(TreeKind::Catalog, &src.key.bytes())?;
            let first = self.next_id()?;
            let second = self.next_id()?;
            inode.flags |= FL_HAS_LINK_CHAIN;
            inode.bsd.special = 2;
            inode.valence = second;
            inode.attr_mod = t;
            let ikey = CatKey {
                parent: privdir.id,
                name: inode_name.clone(),
            };
            self.cat_put(&ikey, &inode, true)?;
            self.thread_put(inode.id, false, privdir.id, &inode_name, false)?;
            self.touch_dir(privdir.id, 1, 0)?;
            // The old name becomes a link, and the new one.
            let a = link_record(first, num, true, second, 0);
            self.cat_put(&src.key, &a, true)?;
            self.thread_put(first, false, src.key.parent, &src.key.name, true)?;
            self.vh.file_count = self.vh.file_count.saturating_add(1);
            self.touch_dir(src.key.parent, 0, 0)?;
            let b = link_record(second, num, true, 0, first);
            self.create(dir.rec.id, &name, &b)?;
        }
        Ok(())
    }

    fn change(&mut self, path: &str, f: impl FnOnce(&mut CatRecord)) -> Result<()> {
        self.txn(|fs| {
            let item = fs.item(path)?;
            let id = item.rec.id;
            let t = now();
            fs.update(id, |r| {
                f(r);
                r.attr_mod = t;
            })?;
            Ok(())
        })
    }

    pub(super) fn w_set_permissions(&mut self, path: &str, mode: u16) -> Result<()> {
        let item = self.item(path)?;
        Self::check_change(&item)?;
        let full = super::mode_of(&item.rec) & S_IFMT;
        self.change(path, |r| r.bsd.mode = full | (mode & 0o7777))
    }

    pub(super) fn w_set_owner(&mut self, path: &str, uid: u32, gid: u32) -> Result<()> {
        let item = self.item(path)?;
        Self::check_change(&item)?;
        let full = super::mode_of(&item.rec);
        self.change(path, |r| {
            r.bsd.owner = uid;
            r.bsd.group = gid;
            if r.bsd.mode == 0 {
                r.bsd.mode = full;
            }
        })
    }

    pub(super) fn w_set_protection(
        &mut self,
        path: &str,
        immutable: bool,
        append: bool,
    ) -> Result<()> {
        self.change(path, |r| {
            r.bsd.admin_flags &= !(SF_IMMUTABLE | SF_APPEND);
            r.bsd.owner_flags &= !(UF_IMMUTABLE | UF_APPEND);
            if immutable {
                r.bsd.admin_flags |= SF_IMMUTABLE;
            }
            if append {
                r.bsd.admin_flags |= SF_APPEND;
            }
            if !r.is_dir() {
                if immutable {
                    r.flags |= FL_LOCKED;
                } else {
                    r.flags &= !FL_LOCKED;
                }
            }
        })
    }

    pub(super) fn w_set_attribute(
        &mut self,
        path: &str,
        name: &str,
        value: Option<&[u8]>,
    ) -> Result<()> {
        self.txn(|fs| fs.attribute_in(path, name, value))
    }

    fn attribute_in(&mut self, path: &str, name: &str, value: Option<&[u8]>) -> Result<()> {
        let item = self.item(path)?;
        Self::check_change(&item)?;
        match name {
            POSIX_ACL_ACCESS | POSIX_ACL_DEFAULT => self.set_acl(path, &item, name, value),
            FINDER_INFO => self.set_finder_info(&item, value),
            RESOURCE_FORK => self.set_resource_fork(&item, value),
            DECMPFS => Err(refuse("the compression attribute is managed by macOS")),
            dirlink::FIRST_LINK => Err(refuse(
                "the first-link attribute of a linked folder is managed by the volume",
            )),
            _ => self.set_plain_attribute(item.rec.id, name, value),
        }
    }

    /// Rewrites the entries of the macOS ACL that stand for a POSIX one.
    fn set_acl(&mut self, path: &str, item: &Item, name: &str, value: Option<&[u8]>) -> Result<()> {
        let id = item.rec.id;
        let default = name == POSIX_ACL_DEFAULT;
        if default && !item.is_dir() {
            return Err(refuse("only a folder has a default ACL"));
        }
        let sec: Vec<u16> = SECURITY.encode_utf16().collect();
        // only this attribute is decoded, not the others of the file
        let found: Vec<(AttrKey, Vec<u8>)> =
            self.attribute_records(id)?.into_iter().filter(|(k, _)| k.name == sec).collect();
        let mut acl = if found.is_empty() {
            crate::fs_kauth::Acl::default()
        } else {
            match self.raw_attributes(id, 1 << 20)?.into_iter().find(|(n, _)| *n == sec) {
                Some((_, v)) => crate::fs_kauth::decode(&v)?,
                None => crate::fs_kauth::Acl::default(),
            }
        };
        let new = match value {
            None => Vec::new(),
            Some(v) if default => crate::fs_kauth::default_to_aces(v)?,
            Some(v) => {
                let (mode, aces) = crate::fs_kauth::access_to_aces(v, item.is_dir())?;
                self.update(id, |r| {
                    r.bsd.mode = (super::mode_of(&item.rec) & !0o777) | mode as u16;
                })?;
                aces
            }
        };
        crate::fs_kauth::replace_class(&mut acl, default, new);
        if acl.aces.is_empty() {
            if self.attribute_records(id)?.iter().any(|(k, _)| k.name == sec) {
                return self.attribute_in(path, SECURITY, None);
            }
            return Ok(());
        }
        self.attribute_in(path, SECURITY, Some(&crate::fs_kauth::encode(&acl)))
    }

    fn set_finder_info(&mut self, item: &Item, value: Option<&[u8]>) -> Result<()> {
        let id = item.rec.id;
        let t = now();
        let mut fi = [0u8; 32];
        if let Some(v) = value {
            if v.len() != 32 {
                return Err(refuse("com.apple.FinderInfo holds exactly 32 bytes"));
            }
            fi.copy_from_slice(v);
        }
        let symlink = item.is_symlink();
        self.update(id, |r| {
            // The private fields are kept, as xnu does; so is a
            // symlink's type and creator.
            let old = r.finder_info();
            fi[16..24].copy_from_slice(&old[16..24]);
            fi[28..32].copy_from_slice(&old[28..32]);
            if symlink {
                fi[0..8].copy_from_slice(&old[0..8]);
            }
            r.set_finder_info(&fi);
            r.attr_mod = t;
        })?;
        Ok(())
    }

    fn set_resource_fork(&mut self, item: &Item, value: Option<&[u8]>) -> Result<()> {
        let id = item.rec.id;
        let t = now();
        if item.is_dir() {
            return Err(refuse("folders have no resource fork"));
        }
        if item.compressed() {
            return Err(refuse(
                "the resource fork of a compressed file holds its content",
            ));
        }
        let mut rec = item.rec.clone();
        self.free_fork(id, FORK_RSRC, &rec.rsrc)?;
        rec.rsrc = ForkData::default();
        if let Some(v) = value {
            let hint = self.vh.next_allocation as u64;
            let ext = self.write_content(v.len() as u64, &mut &v[..], hint)?;
            rec.rsrc = self.make_fork(id, FORK_RSRC, ext, v.len() as u64)?;
        }
        rec.attr_mod = t;
        let (key, _) = self
            .record_by_id(id)?
            .ok_or_else(|| FsError::Corrupt("no thread".into()))?;
        self.cat_put(&key, &rec, false)
    }

    fn set_plain_attribute(&mut self, id: u32, name: &str, value: Option<&[u8]>) -> Result<()> {
        let units: Vec<u16> = name.encode_utf16().collect();
        if units.is_empty() || units.len() > 127 || name.contains('\0') {
            return Err(refuse("invalid attribute name (1 to 127 UTF-16 units)"));
        }
        match value {
            Some(v) => {
                if v.len() as u64 > 64 << 20 {
                    return Err(refuse("attribute values are limited to 64 MiB here"));
                }
                self.attr_store(id, &units, v)?;
            }
            None => {
                if !self.attr_remove(id, &units)? {
                    return Err(FsError::NotFound(name.into()));
                }
            }
        }
        self.attr_flags(id)
    }
}

/// Grows a B-tree file by at least `bytes` (fresh, zeroed blocks).
fn grow_tree(
    src: &super::journal::Staged,
    vol: u64,
    bs: u64,
    alloc: &mut Alloc,
    tree: &mut Tree,
    bytes: u64,
) -> Result<()> {
    let ns = tree.node_size() as u64;
    let per = (ns / bs).max(1);
    let blocks = bytes.div_ceil(bs).div_ceil(per) * per;
    let hint = tree.runs.last().map(|r| r.phys + r.count).unwrap_or(0);
    let got = alloc.alloc_raw(src, vol, blocks, hint)?;
    let mut file = tree.fork.total_blocks as u64;
    for e in got {
        // Fresh nodes are zero, written directly: free space on disk.
        src.write_direct(
            vol + e.start as u64 * bs,
            &vec![0u8; (e.count as u64 * bs) as usize],
        )?;
        let slot = tree.fork.extents.iter().position(|x| x.count == 0);
        let last = tree.fork.extents.iter().rposition(|x| x.count != 0);
        match (last, slot) {
            (Some(l), _) if tree.fork.extents[l].start + tree.fork.extents[l].count == e.start => {
                tree.fork.extents[l].count += e.count;
            }
            (_, Some(s)) => tree.fork.extents[s] = e,
            _ => {
                return Err(refuse(
                    "a B-tree file would need more than eight extents; the free space is too fragmented",
                ));
            }
        }
        tree.runs.push(Run {
            file,
            phys: e.start as u64,
            count: e.count as u64,
        });
        file += e.count as u64;
    }
    tree.fork.total_blocks = u32::try_from(file).map_err(|_| refuse("a B-tree file would be larger than the volume format allows"))?;
    tree.fork.logical_size = file * bs / ns * ns;
    Ok(())
}

/// What a search of the allocation bitmap found, as (first block, blocks).
enum FreeRuns {
    One((u64, u64)),
    Several(Vec<(u64, u64)>),
}

/// The first `count` blocks of the runs found.
fn first_runs(found: Vec<(u64, u64)>, count: u64) -> Result<Vec<(u64, u64)>> {
    let mut left = count;
    let mut picks = Vec::new();
    for (s, c) in found {
        if left == 0 {
            break;
        }
        let n = c.min(left);
        picks.push((s, n));
        left -= n;
    }
    if left > 0 {
        return Err(refuse("the volume is full"));
    }
    Ok(picks)
}

/// The allocation bitmap and the counters that go with it.
#[derive(Debug, Clone, Default)]
pub struct Alloc {
    pub runs: Vec<Run>,
    pub bs: u64,
    pub total: u64,
    pub free: u64,
    pub next: u64,
    /// Freed by the operation in progress: used on disk until the commit.
    pub freed: std::collections::BTreeMap<u64, u64>,
}

impl Alloc {
    pub fn new(runs: Vec<Run>, vh: &VolumeHeader) -> Alloc {
        Alloc {
            runs,
            bs: vh.block_size as u64,
            total: vh.total_blocks as u64,
            free: vh.free_blocks as u64,
            next: vh.next_allocation as u64,
            freed: Default::default(),
        }
    }

    fn read(
        &self,
        src: &super::journal::Staged,
        vol: u64,
        first: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        super::btree::file_io(&self.runs, self.bs, first, buf.len(), |phys, at, n| {
            if src.read_at(vol + phys, &mut buf[at..at + n])? < n {
                return Err(FsError::Corrupt("allocation file".into()));
            }
            Ok(())
        })
    }

    fn write(&self, src: &super::journal::Staged, vol: u64, first: u64, buf: &[u8]) -> Result<()> {
        super::btree::file_io(&self.runs, self.bs, first, buf.len(), |phys, at, n| {
            crate::disk::write_all_at(src, vol + phys, &buf[at..at + n])?;
            Ok(())
        })
    }

    /// Marks `count` blocks from `start` used or free.
    pub fn mark_raw(
        &mut self,
        src: &super::journal::Staged,
        vol: u64,
        start: u64,
        count: u64,
        used: bool,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        if start + count > self.total {
            return Err(FsError::Corrupt("block range outside the volume".into()));
        }
        let first = start / 8;
        let last = (start + count - 1) / 8;
        let mut buf = vec![0u8; (last - first + 1) as usize];
        self.read(src, vol, first, &mut buf)?;
        for b in start..start + count {
            let at = (b - first * 8) as usize;
            if bit(&buf, at) == used {
                return Err(FsError::Corrupt(format!(
                    "block {b} is already {}",
                    if used { "used" } else { "free" }
                )));
            }
            set_bit(&mut buf, at, used);
        }
        self.write(src, vol, first, &buf)?;
        if used {
            self.free -= count;
        } else {
            self.free += count;
            self.freed.insert(start, count);
        }
        Ok(())
    }

    fn blocked(&self, b: u64) -> bool {
        self.freed.range(..=b).next_back().is_some_and(|(&s, &c)| b - s < c)
    }

    /// Whether any block of `[from, to)` is held back.
    fn blocked_in(&self, from: u64, to: u64) -> bool {
        self.freed.range(..to).next_back().is_some_and(|(&s, &c)| s + c > from)
    }

    /// Looks for free blocks from `hint` on, wrapping around: one run that
    /// holds `count` of them, else the first runs that do together.
    fn free_runs(
        &mut self,
        src: &super::journal::Staged,
        vol: u64,
        count: u64,
        hint: u64,
    ) -> Result<FreeRuns> {
        let total = self.total;
        let mut found: Vec<(u64, u64)> = Vec::new();
        let step = 512 * 1024u64;
        let mut buf = vec![0u8; (step / 8) as usize];
        // the first block of the part of the bitmap in `buf`
        let mut loaded: Option<u64> = None;
        // Free runs are used in the order found: past `count` blocks of them
        // only a single run that holds everything is still looked for.
        let mut gathered = 0u64;
        let mut keep = |found: &mut Vec<(u64, u64)>, s: u64, len: u64| {
            if gathered < count {
                found.push((s, len));
                gathered += len;
            }
        };
        for (lo, hi) in [(hint, total), (0, hint)] {
            let mut run: Option<u64> = None;
            let mut b = lo;
            while b < hi {
                let cs = b / step * step;
                if loaded != Some(cs) {
                    let ce = (cs + step).min(total);
                    let n = (ce - cs).div_ceil(8) as usize;
                    self.read(src, vol, cs / 8, &mut buf[..n])?;
                    loaded = Some(cs);
                }
                let i = ((b - cs) / 8) as usize;
                if b % 8 == 0 && buf[i] == 0xFF && b + 8 <= hi {
                    if let Some(s) = run.take() {
                        keep(&mut found, s, b - s);
                    }
                    b += 8;
                    continue;
                }
                // A wholly free byte with nothing held back is taken at once.
                if b % 8 == 0 && buf[i] == 0 && b + 8 <= hi && !self.blocked_in(b, b + 8) {
                    let s = *run.get_or_insert(b);
                    b += 8;
                    if b - s >= count {
                        return Ok(FreeRuns::One((s, count)));
                    }
                    continue;
                }
                let free = buf[i] & (0x80 >> (b % 8)) == 0 && !self.blocked(b);
                match (free, run) {
                    (true, None) => run = Some(b),
                    (false, Some(s)) => {
                        keep(&mut found, s, b - s);
                        run = None;
                    }
                    _ => {}
                }
                if let Some(s) = run
                    && b + 1 - s >= count
                {
                    return Ok(FreeRuns::One((s, count)));
                }
                b += 1;
            }
            if let Some(s) = run {
                keep(&mut found, s, hi - s);
            }
        }
        Ok(FreeRuns::Several(found))
    }

    /// Finds and marks `count` blocks: one run when there is one, else
    /// the first free runs from `hint` on.
    pub fn alloc_raw(
        &mut self,
        src: &super::journal::Staged,
        vol: u64,
        count: u64,
        hint: u64,
    ) -> Result<Vec<Extent>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let held: u64 = self.freed.values().sum();
        if count + held > self.free {
            return Err(refuse("the volume is full"));
        }
        let total = self.total;
        let hint = if hint >= total { 0 } else { hint };
        let picks = match self.free_runs(src, vol, count, hint)? {
            FreeRuns::One(run) => vec![run],
            FreeRuns::Several(found) => first_runs(found, count)?,
        };
        let mut out = Vec::new();
        for (s, c) in picks {
            self.mark_raw(src, vol, s, c, true)?;
            out.push(Extent {
                start: s as u32,
                count: c as u32,
            });
        }
        if let Some(l) = out.last() {
            self.next = (l.start as u64 + l.count as u64) % total;
        }
        Ok(out)
    }

    /// `alloc_raw`, then the header counters.
    pub fn alloc(
        &mut self,
        src: &super::journal::Staged,
        vol: u64,
        count: u64,
        hint: u64,
        vh: &mut VolumeHeader,
    ) -> Result<Vec<Extent>> {
        let r = self.alloc_raw(src, vol, count, hint)?;
        self.sync(vh);
        Ok(r)
    }

    pub fn mark(
        &mut self,
        src: &super::journal::Staged,
        vol: u64,
        start: u64,
        count: u64,
        used: bool,
        vh: &mut VolumeHeader,
    ) -> Result<()> {
        self.mark_raw(src, vol, start, count, used)?;
        self.sync(vh);
        Ok(())
    }

    pub fn sync(&self, vh: &mut VolumeHeader) {
        vh.free_blocks = self.free as u32;
        vh.next_allocation = self.next as u32;
    }
}

/// The extents cut into records of eight, each with the file block it
/// starts at (the first record sits in the fork or the attribute record,
/// the others in overflow records).
fn extent_records(extents: &[Extent]) -> Vec<(u32, [Extent; 8])> {
    let mut file_block = 0u32;
    extents
        .chunks(8)
        .map(|chunk| {
            let mut rec = [Extent::default(); 8];
            rec[..chunk.len()].copy_from_slice(chunk);
            let at = file_block;
            file_block += chunk.iter().map(|e| e.count).sum::<u32>();
            (at, rec)
        })
        .collect()
}

/// Adjacent extents become one.
fn merge_adjacent(extents: Vec<Extent>) -> Vec<Extent> {
    crate::ranges::coalesce(extents, |l, e| {
        let adjacent = l.start + l.count == e.start;
        if adjacent {
            l.count += e.count;
        }
        adjacent
    })
}
