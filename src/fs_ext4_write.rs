//! ext2/3/4 write path (extents or the legacy block map).
//!
//! Architecture: *plan in memory, then commit*.
//! - `plan_alloc`/`plan_inode_alloc` are pure (they read bitmaps, never write);
//! - if the plan is viable, the commits write bitmaps/descriptors/inodes;
//! - the superblock is updated exactly once at the end (`finish_op`);
//! - metadata checksums (superblock, descriptors, bitmaps, inodes, tails
//!   of directory blocks and extent nodes) are recomputed on every write,
//!   using the e2fsprogs (csum.c) formulas validated empirically.
//!
//! Each operation is one journal transaction (see `fs_ext4_journal`): an
//! interruption leaves the volume as before or as after it. On a volume
//! without a journal the changes are held back until the operation worked,
//! but a power cut while they are written needs e2fsck.
//!
//! - writing requires an unmounted volume; a pending journal is replayed.
//! - groups left uninitialized by mkfs (BLOCK_UNINIT/INODE_UNINIT) get
//!   their bitmaps built when first used.

#[path = "fs_ext4_ea.rs"]
mod ea;
#[path = "fs_ext4_alloc.rs"]
mod alloc;
#[path = "fs_ext4_dirw.rs"]
mod dirw;
use crate::fs_ext4::super_::has_super_copy;
use crate::fs_ext4::dir::{rec_len_from_disk, rec_len_to_disk, records};
use crate::sync_util::unpoisoned;
use std::collections::{BTreeMap, HashSet};
use std::io::Read;

use crate::disk::DiskSource;
use crate::fs_core::{FsError, Result};

use crate::fs_ext4::Ext4Fs;
use crate::fs_ext4::blockmap;
use crate::fs_ext4::extents::{self, ExtentRun};
use crate::fs_ext4::group;
use crate::fs_ext4::inode::{
    FLAG_APPEND, FLAG_CASEFOLD, FLAG_EA_INODE, FLAG_EXTENTS, FLAG_IMMUTABLE, FLAG_INDEX,
    FLAG_INLINE, FLAG_VERITY, Inode,
};
use crate::fs_ext4::super_::INCOMPAT_META_BG;
use crate::fs_ext4::super_::{
    BG_BLOCK_UNINIT, BG_INODE_UNINIT, INCOMPAT_FILETYPE, RO_DIR_NLINK, RO_HUGE_FILE, RO_LARGE_FILE, RO_METADATA_CSUM,
};
use crate::fs_ext4::util;

/// Where the content of a write comes from.
enum Source<'a> {
    /// The whole content, read in order.
    Stream(&'a mut dyn Read),
    /// The file as it is, with `data` laid over it from byte `offset`.
    #[cfg(any(test, feature = "testing"))]
    Patch { offset: u64, data: &'a [u8] },
}

#[cfg(any(test, feature = "testing"))]
/// Reads the old file with a patch over it (zeros where the file was short).
struct Patched<'a> {
    fs: &'a Ext4Fs,
    old: &'a Inode,
    offset: u64,
    patch: &'a [u8],
    pos: u64,
}

/// What a written file's inode must point at.
#[derive(Clone, Copy)]
struct StoredFile<'a> {
    new_ino: u32,
    new_ctx: Option<&'a crate::fs_crypt::Context>,
    len: u64,
    used: u64,
    ib: &'a [u8; 60],
    map_flag: u32,
}

/// Most links a folder counts (`EXT4_LINK_MAX`).
const DIR_LINK_MAX: u16 = 65000;

/// The largest file of a volume without the large_file feature (2 GiB - 1).
const LARGEST_SMALL_FILE: u64 = 0x7FFF_FFFF;

/// One of the two bitmaps of a block group.
#[derive(Clone, Copy)]
pub(crate) enum Bitmap {
    Block,
    Inode,
}

#[cfg(any(test, feature = "testing"))]
impl Read for Patched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let end = self.pos + buf.len() as u64;
        buf.fill(0);
        if self.pos < self.old.size {
            let n = (buf.len() as u64).min(self.old.size - self.pos) as usize;
            self.fs
                .read_inode_range(self.old, self.pos, &mut buf[..n])
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
        let from = self.offset.max(self.pos);
        let to = (self.offset + self.patch.len() as u64).min(end);
        if from < to {
            buf[(from - self.pos) as usize..(to - self.pos) as usize]
                .copy_from_slice(&self.patch[(from - self.offset) as usize..(to - self.offset) as usize]);
        }
        self.pos = end;
        Ok(buf.len())
    }
}

pub(crate) struct BlockAlloc {
    pub(crate) runs: Vec<ExtentRun>,
    bits: BTreeMap<u32, Vec<u64>>,
    /// Blocks charged to the owner: whole clusters on a `bigalloc` volume.
    pub(crate) total: u64,
}

/// Takes the first `count` blocks of the allocation for the tree; the rest
/// stays with the file, renumbered from logical block 0.
fn take_nodes(runs: &[ExtentRun], count: usize) -> (Vec<u64>, Vec<ExtentRun>) {
    let mut data = runs.to_vec();
    let mut nodes = Vec::with_capacity(count);
    while nodes.len() < count && !data.is_empty() {
        nodes.push(data[0].phys);
        data[0].phys += 1;
        data[0].len -= 1;
        if data[0].len == 0 {
            data.remove(0);
        }
    }
    let mut eb = 0u64;
    for r in &mut data {
        r.eb = eb;
        eb += u64::from(r.len);
    }
    (nodes, data)
}

pub(crate) fn single_blocks(blocks: &[u64]) -> Vec<ExtentRun> {
    blocks
        .iter()
        .map(|&phys| ExtentRun {
            eb: 0,
            phys,
            len: 1,
            uninit: false,
        })
        .collect()
}

pub(crate) fn now_secs() -> u32 {
    now_secs64() as u32
}

/// Seconds since 1970, for the fields that keep all 64 bits.
pub(crate) fn now_secs64() -> u64 {
    crate::fs_core::now().0 as u64
}

impl Ext4Fs {
    // ================= infrastructure =================

    pub(crate) fn checksum_seed(&self) -> u32 {
        crate::fs_ext4::super_::checksum_seed(&self.sb)
    }

    pub(crate) fn meta_csum(&self) -> bool {
        self.sb.features.ro_compat & RO_METADATA_CSUM != 0
    }

    fn assert_writable(&self) -> Result<()> {
        if !self.writable {
            return Err(FsError::WriteRefused(
                "opened read-only; use --write (CLI) or enable write mode (GUI)".into(),
            ));
        }
        Ok(())
    }

    fn begin_op(&mut self) {
        self.d_free_blocks = 0;
        self.d_alloc_blocks = 0;
        self.d_free_inodes = 0;
        self.d_alloc_inodes = 0;
    }

    /// Puts what one transaction took and gave back into the superblock. Only
    /// `atomic` calls it, when the whole operation is done.
    fn finish_op(&mut self) -> Result<()> {
        if self.d_alloc_blocks == 0
            && self.d_free_blocks == 0
            && self.d_alloc_inodes == 0
            && self.d_free_inodes == 0
        {
            return self.src.flush().map_err(FsError::Io);
        }
        let nb = self.sb.free_blocks.saturating_add_signed(self.d_free_blocks - self.d_alloc_blocks);
        let ni = (self.sb.free_inodes as i64 + self.d_free_inodes - self.d_alloc_inodes).max(0);
        self.sb.patch_free_blocks(nb);
        self.sb.patch_free_inodes(ni as u64);
        self.write_super()?;
        self.src.flush().map_err(FsError::Io)
    }

    pub(crate) fn write_super(&mut self) -> Result<()> {
        if self.meta_csum() {
            let c = util::crc32c_raw(0xFFFF_FFFF, &self.sb.raw[..0x3FC]);
            util::put32(&mut self.sb.raw, 0x3FC, c);
        }
        // Only the primary superblock is written, as the kernel does while
        // mounted: the backup copies are refreshed by e2fsck.
        crate::disk::write_all_at(&self.src, self.base + 1024, &self.sb.raw).map_err(FsError::Io)?;
        Ok(())
    }

    pub(crate) fn write_gd(&mut self, g: u32) -> Result<()> {
        group::apply_gd_checksum(&self.sb, g, &mut self.groups[g as usize]);
        // s_desc_size is only meaningful with 64bit (otherwise often zero).
        let ds = self.groups[g as usize].raw.len();
        let per_block = self.block_size / ds as u64;
        let index = u64::from(g) / per_block;
        let block = crate::fs_ext4::super_::gdt_block(&self.sb, index, per_block)
            .ok_or_else(|| FsError::Corrupt("a group descriptor block lies outside the volume".into()))?;
        let off = self.base + block * self.block_size + u64::from(g) % per_block * ds as u64;
        crate::disk::write_all_at(&self.src, off, &self.groups[g as usize].raw).map_err(FsError::Io)?;
        Ok(())
    }

    /// Recomputes the inode checksum (e2fsprogs: seed + inum + generation +
    /// whole inode with the checksums zeroed) and writes it to the table.
    pub(crate) fn write_inode_full(&self, ino: &mut Inode) -> Result<()> {
        if self.meta_csum() {
            let has_hi = self.sb.inode_size > 128 && util::le16(&ino.raw, 0x80) >= 4; // EXT4_INODE_CSUM_HI_EXTRA_END
            ino.raw[0x7C..0x7E].fill(0);
            if has_hi {
                ino.raw[0x82..0x84].fill(0);
            }
            let gen_n = util::le32(&ino.raw, 0x64);
            let c = util::crc32c_raw(util::inode_seed(self.checksum_seed(), ino.number, gen_n), &ino.raw);
            util::put16(&mut ino.raw, 0x7C, (c & 0xFFFF) as u16);
            if has_hi {
                util::put16(&mut ino.raw, 0x82, ((c >> 16) & 0xFFFF) as u16);
            }
        }
        if self.has_quota() {
            let mut usage = unpoisoned(&self.usage);
            self.account(ino, &mut usage)?;
        }
        let (off, len) = self.inode_abs_offset(ino.number)?;
        crate::disk::write_all_at(&self.src, off, &ino.raw[..len as usize]).map_err(FsError::Io)?;
        Ok(())
    }

    /// Runs one operation as a transaction: all of it reaches the volume, or
    /// nothing does.
    pub(crate) fn atomic(&mut self, work: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        self.assert_writable()?;
        self.mmp_tick()?;
        let before = (self.sb.clone(), self.groups.clone());
        self.begin_op();
        self.src.begin();
        unpoisoned(&self.usage).clear();
        let done = work(self).and_then(|()| {
            let usage = std::mem::take(&mut *unpoisoned(&self.usage));
            self.apply_usage(&usage)?;
            // a quota file may have taken a block
            self.finish_op()
        });
        let blocks = self.src.take().unwrap_or_default();
        if let Err(e) = done {
            (self.sb, self.groups) = before;
            // a feature turned on by the operation went with it
            self.has_extents = self.sb.features.incompat & crate::fs_ext4::super_::INCOMPAT_EXTENTS != 0;
            return Err(e);
        }
        let result = self.commit_blocks(&blocks);
        if result.is_err() {
            // What is on the volume is no longer what is in memory; the next
            // open replays the journal.
            self.writable = false;
        }
        result
    }

    fn commit_blocks(&mut self, blocks: &BTreeMap<u64, Vec<u8>>) -> Result<()> {
        // The content written for this operation is on the medium first.
        self.src.flush()?;
        if blocks.is_empty() {
            return Ok(());
        }
        // A journal whose log cannot hold anything is damaged: writing around
        // it would leave the volume without the protection it claims.
        if self.journal.as_ref().is_some_and(|j| !j.usable()) {
            return Err(FsError::Corrupt("journal: the log has no room (damaged superblock)".into()));
        }
        let journal = self.journal.take_if(|j| {
            j.fits(blocks.len()) && blocks.keys().next_back().is_none_or(|&n| j.reaches(n))
        });
        let Some(mut journal) = journal else {
            // Around a journal there is nothing to replay: the volume says
            // "not clean" while it is written, so a cut gets it checked.
            let around = self.journal.is_some();
            let (sb_block, sb_at) = (1024 / self.block_size, (1024 % self.block_size) as usize);
            if around {
                self.mark_clean_on_disk(false)?;
            }
            let metadata = self.meta_csum();
            for (n, data) in blocks {
                if around && *n == sb_block {
                    let mut data = data.clone();
                    crate::fs_ext4::journal::mark_clean(&mut data[sb_at..sb_at + 1024], false, metadata);
                    self.write_phys(*n, &data)?;
                } else {
                    self.write_phys(*n, data)?;
                }
            }
            self.src.flush()?;
            if around {
                self.mark_clean_on_disk(true)?;
            }
            return Ok(());
        };
        // The superblock copy in the log says "recovering", like the volume.
        let mut blocks = blocks.clone();
        let metadata = self.meta_csum();
        let (sb_block, sb_at) = (1024 / self.block_size, (1024 % self.block_size) as usize);
        if let Some(data) = blocks.get_mut(&sb_block) {
            crate::fs_ext4::journal::mark_recovery(
                &mut data[sb_at..sb_at + 1024],
                crate::fs_ext4::journal::Recovery::Needed,
                metadata,
            );
        }
        let sequence = journal.next_sequence();
        let result = (|| -> Result<()> {
            let (js, jb) = self.jio();
            journal.write_transaction(js, jb, &blocks)?;
            self.mark_recovery_on_disk(crate::fs_ext4::journal::Recovery::Needed)?;
            journal.set_log(js, jb, crate::fs_ext4::journal::LogState::Pending, sequence)?;
            for (n, data) in &blocks {
                self.write_phys(*n, data)?;
            }
            self.src.flush()?;
            journal.set_log(js, jb, crate::fs_ext4::journal::LogState::Empty, sequence.wrapping_add(1))?;
            self.mark_recovery_on_disk(crate::fs_ext4::journal::Recovery::Clean)
        })();
        self.journal = Some(journal);
        result
    }

    /// A blank inode; large ones say how much of the extra area is in use.
    pub(crate) fn new_inode(&self, number: u32) -> Inode {
        let mut inode = Inode::parse(vec![0u8; self.sb.inode_size as usize], number);
        if inode.raw.len() > 128 {
            util::put16(&mut inode.raw, 0x80, 32);
            // the creation time, inside the 32 extra bytes
            util::put32(&mut inode.raw, 0x90, now_secs());
        }
        inode
    }

    // ================= directory block tails =================

    /// Offset of the directory block checksum tail (Some = fs with csum).
    pub(crate) fn dir_tail_start(&self) -> Option<usize> {
        if self.meta_csum() {
            Some(self.block_size as usize - 12)
        } else {
            None
        }
    }

    /// Bytes of a directory block that records may fill.
    pub(crate) fn dir_block_limit(&self) -> usize {
        self.dir_tail_start().unwrap_or(self.block_size as usize)
    }

    fn block_has_tail(data: &[u8], tail: usize) -> bool {
        // struct ext2_dir_entry_tail: zero1 u32, rec_len 0x0C @+4,
        // reserved_zero2 @+6, det_reserved_name_len = 0xDE @+7, checksum @+8
        util::le32(data, tail) == 0
            && util::le16(data, tail + 4) == 12
            && data[tail + 6] == 0
            && data[tail + 7] == 0xDE
    }

    /// Writes the first block of the folder `ino`, holding only "." and "..".
    pub(crate) fn init_dir_block(&mut self, phys: u64, ino: u32, parent: u32, generation: u32) -> Result<()> {
        let bs = self.block_size as usize;
        let limit = self.dir_tail_start().unwrap_or(bs);
        let mut blk = vec![0u8; bs];
        let dot = self.entry_bytes(".", ino, 2, 12);
        blk[..12].copy_from_slice(&dot);
        let dotdot = self.entry_bytes("..", parent, 2, limit - 12);
        blk[12..12 + dotdot.len()].copy_from_slice(&dotdot);
        self.update_dir_tail(&mut blk, ino, generation);
        self.write_phys(phys, &blk)
    }

    /// Writes/updates the checksum tail of the directory block `data`.
    pub(crate) fn update_dir_tail(&self, data: &mut [u8], dir_ino: u32, gen_n: u32) {
        let Some(t) = self.dir_tail_start() else {
            return;
        };
        if !Self::block_has_tail(data, t) {
            data[t..t + 4].fill(0);
            util::put16(data, t + 4, 12);
            data[t + 6] = 0;
            data[t + 7] = 0xDE;
        }
        let c = util::crc32c_raw(util::inode_seed(self.checksum_seed(), dir_ino, gen_n), &data[..t]);
        data[t + 8..t + 12].copy_from_slice(&c.to_le_bytes());
    }

    /// Everything that must return to the free bitmaps when the contents of
    /// `ino` go away: data and extent tree blocks. Fails, before anything is
    /// written, for layouts this writer cannot walk.
    pub(crate) fn blocks_to_free(&self, ino: &Inode) -> Result<Vec<ExtentRun>> {
        // a short link target or inline data lives in the inode itself
        if self.is_fast_symlink(ino) || ino.flags & FLAG_INLINE != 0 {
            return Ok(Vec::new());
        }
        if ino.flags & FLAG_EXTENTS == 0 {
            let special = !(ino.is_reg() || ino.is_dir() || ino.is_symlink());
            if special || ino.blocks_512 == 0 {
                return Ok(Vec::new());
            }
            let map = self.block_map_of(ino)?;
            let mut all = map.data;
            all.extend(map.pointers);
            return Ok(single_blocks(&all));
        }
        let mut runs = extents::collect(&ino.iblock, self.block_size, &mut |p, b| {
            self.read_phys_block(p, b)
        })?;
        let nodes = extents::index_blocks(&ino.iblock, self.block_size, &mut |p, b| {
            self.read_phys_block(p, b)
        })?;
        runs.extend(single_blocks(&nodes));
        Ok(runs)
    }

    // ================= guards (pure) =================

    /// Names may not be added to an immutable folder. Whether a name is
    /// already taken (case-folding folders included) is `check_name_free`.
    pub(crate) fn check_can_add(dir: &Inode) -> Result<()> {
        if dir.flags & FLAG_IMMUTABLE != 0 {
            return Err(FsError::WriteRefused(
                crate::refusal::FOLDER_IMMUTABLE.into(),
            ));
        }
        Ok(())
    }

    /// In a folder that ignores case, a name that folds to an existing one
    /// (Unicode 12.1 rules, as the kernel) is a collision.
    pub(crate) fn check_name_free(&self, dir: &Inode, name: &str, except: u32) -> Result<()> {
        if dir.flags & FLAG_CASEFOLD == 0 {
            return Ok(());
        }
        for (ino, other) in self.list_dir_ino(dir)? {
            if (except == 0 || ino != except) && super::casefold::same(&other, name) {
                return Err(FsError::WriteRefused(format!("'{}' already exists", other)));
            }
        }
        Ok(())
    }

    pub(crate) fn check_can_remove(dir: &Inode, target: &Inode) -> Result<()> {
        Self::check_can_add(dir)?;
        if dir.flags & FLAG_APPEND != 0 {
            return Err(FsError::WriteRefused(
                crate::refusal::FOLDER_APPEND_ONLY.into(),
            ));
        }
        Self::check_can_change(target)
    }

    pub(crate) fn check_can_change(target: &Inode) -> Result<()> {
        if target.flags & FLAG_IMMUTABLE != 0 {
            return Err(FsError::WriteRefused(crate::refusal::FILE_IMMUTABLE.into()));
        }
        if target.flags & FLAG_APPEND != 0 {
            return Err(FsError::WriteRefused(
                crate::refusal::FILE_APPEND_ONLY.into(),
            ));
        }
        Ok(())
    }

    /// Walks a whole tree before a recursive delete, so that a refusal comes
    /// before the first file is gone.
    fn check_tree_removable(&self, dir: &Inode, depth: u32, seen: &mut HashSet<u32>) -> Result<()> {
        if depth > 256 {
            return Err(FsError::Corrupt("directory tree too deep".into()));
        }
        for (cino, cname) in self.list_dir_ino(dir)? {
            if cname == "." || cname == ".." {
                continue;
            }
            let child = self.read_inode(cino)?;
            Self::check_can_remove(dir, &child)?;
            self.blocks_to_free(&child)?;
            if child.is_dir() {
                if !seen.insert(cino) {
                    return Err(FsError::Corrupt("a folder is in the tree twice".into()));
                }
                self.check_tree_removable(&child, depth + 1, seen)?;
            }
        }
        Ok(())
    }

    // ================= public operations =================

    /// Creates or replaces `path` with the contents `data`.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        self.write_from(path, data.len() as u64, &mut &*data)
    }

    forward! { atomic;
        /// Creates or replaces `path` with `len` bytes read from `data`, a piece
        /// at a time.
        pub fn write_from(path: &str, len: u64, data: &mut dyn Read) = write_from_in;
        /// Writes `data` at byte `offset` of the existing file `path`, growing it
        /// (zeros in between) when the range ends past its size. Blocks of an
        /// encrypted file are enciphered with the tweak of their own number, so
        /// the range may start and end anywhere. Like every write of this
        /// engine the new content goes to free blocks and is switched in as one
        /// transaction: a cut leaves the old file or the new one.
        /// Used by the tests only.
        #[cfg(any(test, feature = "testing"))]
        #[doc(hidden)]
        pub fn write_range(path: &str, offset: u64, data: &[u8]) = write_range_in;
    }

    #[cfg(any(test, feature = "testing"))]
    fn write_range_in(&mut self, path: &str, offset: u64, data: &[u8]) -> Result<()> {
        let (dir_ino, name) = self.lookup_parent(path)?;
        let dir = self.read_inode(dir_ino)?;
        let ino = self
            .find_in_dir(&dir, &name)?
            .ok_or_else(|| FsError::NotFound(name.clone()))?;
        let old = self.read_inode(ino)?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| FsError::WriteRefused("the range is past the largest file".into()))?;
        self.write_content_in(path, old.size.max(end), Source::Patch { offset, data })
    }

    fn write_from_in(&mut self, path: &str, len: u64, data: &mut dyn Read) -> Result<()> {
        self.write_content_in(path, len, Source::Stream(data))
    }

    fn write_content_in(&mut self, path: &str, len: u64, mut source: Source<'_>) -> Result<()> {
        self.want_extents()?;
        let (dir_ino, name) = self.lookup_parent(path)?;
        let mut dir = self.read_inode(dir_ino)?;
        if !dir.is_dir() {
            return Err(FsError::NotADirectory(format!("inode {}", dir_ino)));
        }
        let existing = self.find_in_dir(&dir, &name)?;
        let mut target = self.write_target(&dir, &name, existing)?;
        let runs_old = match &target {
            Some(t) => self.blocks_to_free(t)?,
            None => Vec::new(),
        };
        let need_data = len.div_ceil(self.block_size);
        let prefer = self.group_of_ino(dir.number)?;
        let inode_plan = if existing.is_none() {
            Some(self.plan_inode_alloc()?)
        } else {
            None
        };
        // The content and, when it is fragmented, the extent tree blocks (or
        // the pointer blocks of the old map).
        let csum = self.meta_csum();
        let mapped = !self.has_extents;
        let tree = if mapped {
            blockmap::pointer_blocks(need_data, self.block_size)? as usize
        } else {
            0
        };
        if mapped && (need_data + tree as u64) * (self.block_size / 512) > u64::from(u32::MAX) {
            return Err(FsError::WriteRefused(
                "the file is too large for the old block map".into(),
            ));
        }
        let (plan, nodes, data_runs) = self.plan_with_tree(need_data, tree, prefer)?;
        if inode_plan.is_some() {
            // Room for the folder to grow, checked before anything changes.
            self.plan_alloc(plan.total / self.ratio + 4, prefer)?;
        }
        let number = inode_plan.map_or(0, |p| p.2);
        let (new_ctx, file_cipher) = self.content_cipher(&dir, target.as_ref(), number)?;
        // The content goes into blocks that are still free: a failure while
        // reading it leaves the volume as it was.
        match &mut source {
            Source::Stream(data) => {
                self.write_data(&data_runs, len, &mut **data, file_cipher.as_ref())?;
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Patch { offset, data } => {
                let old = target.as_ref().ok_or_else(|| FsError::NotFound(name.clone()))?;
                let mut patched = Patched {
                    fs: self,
                    old,
                    offset: *offset,
                    patch: data,
                    pos: 0,
                };
                self.write_data(&data_runs, len, &mut patched, file_cipher.as_ref())?;
            }
        }
        // commits: allocate, point the inode at the content, and only then
        // free the old blocks
        self.commit_alloc(&plan)?;
        let new_ino = match inode_plan {
            Some((g, bit, ino)) => {
                self.commit_inode_alloc(g, bit)?;
                ino
            }
            None => target.as_ref().ok_or_else(|| FsError::broken("an existing file has no inode plan"))?.number,
        };
        let csum_ctx = csum.then(|| {
            let generation = target.as_ref().map_or(0, |t| util::le32(&t.raw, 0x64));
            (self.checksum_seed(), new_ino, generation)
        });
        let (ib, blocks) = self.write_file_map(&data_runs, &nodes, mapped, csum_ctx)?;
        let spare = &nodes[blocks.len()..];
        let map_flag = if mapped { 0 } else { FLAG_EXTENTS };
        self.return_unused(spare)?;
        if len > LARGEST_SMALL_FILE {
            self.require_ro_compat(RO_LARGE_FILE);
        }
        self.src.flush().map_err(FsError::Io)?;
        let used = plan.total - spare.len() as u64 * self.ratio;
        // a count of 512-byte units past 32 bits needs the feature too
        if used.saturating_mul(self.block_size / 512) > u64::from(u32::MAX) {
            self.require_ro_compat(RO_HUGE_FILE);
        }
        let stored = StoredFile { new_ino, new_ctx: new_ctx.as_ref(), len, used, ib: &ib, map_flag };
        self.store_file_inode(&mut dir, &name, &mut target, &stored)?;
        if !runs_old.is_empty() {
            self.src.flush().map_err(FsError::Io)?;
            self.commit_free(&runs_old)?;
        }
        Ok(())
    }

    /// The file a write to `name` of `dir` replaces; `None` for a new one,
    /// which the folder must be able to take.
    fn write_target(&mut self, dir: &Inode, name: &str, existing: Option<u32>) -> Result<Option<Inode>> {
        match existing {
            Some(ino) => Ok(Some(self.replaceable_file(ino)?)),
            None => {
                Self::check_can_add(dir)?;
                self.check_name_free(dir, name, 0)?;
                Ok(None)
            }
        }
    }

    /// How the content is encrypted: in an encrypted folder the file is, with
    /// the context it has, or (returned too) a new one of the folder's policy
    /// for inode `number`.
    fn content_cipher(
        &mut self,
        dir: &Inode,
        target: Option<&Inode>,
        number: u32,
    ) -> Result<(Option<crate::fs_crypt::Context>, Option<crate::fs_crypt::FileCipher>)> {
        let kind = crate::fs_crypt::Kind::Contents;
        Ok(match target {
            Some(t) if self.is_encrypted(t) => (None, Some(self.fscrypt_writer(t, kind)?.1)),
            Some(_) => (None, None),
            None => match self.child_context(dir, 0o100644)? {
                Some(c) => {
                    let fc = self.new_inode_cipher(&c, number, kind)?;
                    (Some(c), Some(fc))
                }
                None => (None, None),
            },
        })
    }

    /// Writes the tree (or the pointer blocks) that maps `runs` into `nodes`;
    /// returns the inode's part of the map and the blocks used.
    #[allow(clippy::type_complexity)] // the pair `build` returns
    fn write_file_map(
        &mut self,
        runs: &[ExtentRun],
        nodes: &[u64],
        mapped: bool,
        csum_ctx: Option<(u32, u32, u32)>,
    ) -> Result<([u8; 60], Vec<(u64, Vec<u8>)>)> {
        let (ib, blocks) = if mapped {
            blockmap::build(&blockmap::blocks_of(runs), nodes, self.block_size)?
        } else {
            extents::build(runs, nodes, self.block_size, csum_ctx)?
        };
        for (at, content) in &blocks {
            self.write_phys(*at, content)?;
        }
        Ok((ib, blocks))
    }

    /// Turns on a read-only-compatible feature the volume now needs.
    fn require_ro_compat(&mut self, bit: u32) {
        if self.sb.features.ro_compat & bit == 0 {
            self.sb.features.ro_compat |= bit;
            util::put32(&mut self.sb.raw, 0x64, self.sb.features.ro_compat);
        }
    }

    /// The file a write replaces, refused when it is a folder, a link, or
    /// sealed; an inline file is moved out to blocks first.
    fn replaceable_file(&mut self, ino: u32) -> Result<Inode> {
        let t = self.read_inode(ino)?;
        if t.is_dir() {
            return Err(FsError::WriteRefused(
                "a directory already exists with this name".into(),
            ));
        }
        if t.is_symlink() {
            return Err(FsError::WriteRefused(
                "a symbolic link already exists with this name; delete it first".into(),
            ));
        }
        Self::check_can_change(&t)?;
        let mut t = t;
        self.uninline(&mut t)?;
        if t.flags & FLAG_VERITY != 0 {
            return Err(FsError::WriteRefused(
                "the file is sealed by fs-verity".into(),
            ));
        }
        Ok(t)
    }

    /// Points the inode at the written content: a new inode and its entry,
    /// or the replaced file's own inode.
    fn store_file_inode(
        &mut self,
        dir: &mut Inode,
        name: &str,
        target: &mut Option<Inode>,
        st: &StoredFile,
    ) -> Result<()> {
        let StoredFile { new_ino, new_ctx, len, used, ib, map_flag } = *st;
        if target.is_none() {
            let mut ni = self.new_inode(new_ino);
            ni.patch_mode(0o100644);
            ni.patch_links(1);
            ni.patch_flags(
                map_flag
                    | if new_ctx.is_some() {
                        super::inode::FLAG_ENCRYPT
                    } else {
                        0
                    },
            );
            ni.patch_dtime(0);
            ni.patch_size(len);
            ni.patch_blocks_512(used * self.block_size / 512);
            ni.patch_iblock(ib);
            let now = now_secs();
            ni.patch_times(now, now, now);
            self.write_inode_full(&mut ni)?;
            if let Some(c) = new_ctx {
                self.put_context(&mut ni, c)?;
            }
            self.insert_entry(dir, name, new_ino, 1)?;
        } else {
            let t = target.as_mut().ok_or_else(|| FsError::broken("an existing file is rewritten in place"))?;
            // The attribute block stays with the file and counts as its own.
            let blocks = used + u64::from(t.file_acl != 0) * self.ratio;
            let values = self.value_inode_sectors(t)?;
            t.patch_size(len);
            t.patch_blocks_512(blocks * self.block_size / 512 + values);
            t.patch_iblock(ib);
            t.patch_flags((t.flags & !FLAG_EXTENTS) | map_flag);
            t.patch_dtime(0);
            let now = now_secs();
            t.patch_times(t.atime, now, now);
            self.write_inode_full(t)?;
        }
        Ok(())
    }

    fn write_data(
        &self,
        runs: &[ExtentRun],
        len: u64,
        data: &mut dyn Read,
        enc: Option<&crate::fs_crypt::FileCipher>,
    ) -> Result<()> {
        let bs = self.block_size;
        let mut left = len;
        let mut chunk = vec![0u8; 1 << 20];
        for r in runs {
            let mut at = self.base + r.phys * bs;
            let mut room = u64::from(r.len) * bs;
            let mut logical = r.eb;
            while room > 0 && left > 0 {
                let take = (chunk.len() as u64).min(room).min(left) as usize;
                // A long copy keeps the volume marked as in use.
                self.mmp_tick()?;
                data.read_exact(&mut chunk[..take]).map_err(FsError::Io)?;
                // The rest of the last block is zeroed, not left with old data.
                let whole = take.next_multiple_of(bs as usize);
                // every block size divides the buffer
                debug_assert!(chunk.len().is_multiple_of(bs as usize));
                chunk[take..whole].fill(0);
                if let Some(fc) = enc {
                    for blk in chunk[..whole].chunks_mut(bs as usize) {
                        fc.encrypt_block(logical, blk)
                            .map_err(|e| FsError::Corrupt(format!("encryption failed: {e}")))?;
                        logical += 1;
                    }
                }
                let n = self
                    .src
                    .write_direct(at, &chunk[..whole])
                    .map_err(FsError::Io)?;
                if n < whole {
                    return Err(FsError::Corrupt("short write of data".into()));
                }
                at += whole as u64;
                room -= whole as u64;
                left -= take as u64;
            }
        }
        Ok(())
    }

    forward! { atomic;
        /// Creates a new directory.
        pub fn make_dir(path: &str) = make_dir_in;
    }

    fn make_dir_in(&mut self, path: &str) -> Result<()> {
        self.want_extents()?;
        let (dir_ino, name) = self.lookup_parent(path)?;
        let mut dir = self.read_inode(dir_ino)?;
        if !dir.is_dir() {
            return Err(FsError::NotADirectory(format!("inode {}", dir_ino)));
        }
        if self.find_in_dir(&dir, &name)?.is_some() {
            return Err(FsError::WriteRefused(format!("'{}' already exists", name)));
        }
        Self::check_can_add(&dir)?;
        self.check_name_free(&dir, &name, 0)?;
        let ctx = self.child_context(&dir, 0o040755)?;
        let ip = self.plan_inode_alloc()?;
        // Its own block plus room for the parent to grow.
        self.plan_alloc(3, self.group_of_ino(dir.number)?)?;
        let bp = self.plan_alloc(1, self.group_of_ino(dir.number)?)?;
        self.commit_inode_alloc(ip.0, ip.1)?;
        self.commit_alloc(&bp)?;
        let data_phys = bp.runs[0].phys;
        // block with ".", ".." and the csum tail (when applicable)
        self.init_dir_block(data_phys, ip.2, dir.number, 0)?;
        // inode of the new directory
        let mut ni = self.new_inode(ip.2);
        ni.patch_mode(0o040755);
        ni.patch_links(2);
        // A folder inside one that ignores case ignores it too.
        let inherited = dir.flags & FLAG_CASEFOLD;
        let encrypted = if ctx.is_some() {
            super::inode::FLAG_ENCRYPT
        } else {
            0
        };
        ni.patch_flags(inherited | encrypted | if self.has_extents { FLAG_EXTENTS } else { 0 });
        ni.patch_dtime(0);
        ni.patch_size(self.block_size);
        ni.patch_blocks_512(self.unit_sectors());
        let runs = vec![ExtentRun {
            eb: 0,
            phys: data_phys,
            len: 1,
            uninit: false,
        }];
        let ib = if self.has_extents {
            extents::build(&runs, &[], self.block_size, None)?.0
        } else {
            blockmap::build(&[data_phys], &[], self.block_size)?.0
        };
        ni.patch_iblock(&ib);
        let now = now_secs();
        ni.patch_times(now, now, now);
        self.write_inode_full(&mut ni)?;
        if let Some(c) = &ctx {
            self.put_context(&mut ni, c)?;
        }
        // parent: links_count += 1 (a u16 on disk)
        // a count of 1 says the sub-folders are no longer counted
        if dir.links != 1 {
            let mut links = dir.links.saturating_add(1);
            if links >= DIR_LINK_MAX {
                if self.sb.features.ro_compat & RO_DIR_NLINK == 0 {
                    return Err(FsError::WriteRefused("the folder has too many sub-folders".into()));
                }
                links = 1;
            }
            dir.patch_links(links);
        }
        self.write_inode_full(&mut dir)?;
        // used_dirs of the group of the new directory
        let g = self.group_of_ino(ip.2)?;
        let ud = self.groups[g as usize].used_dirs;
        self.groups[g as usize].set_used_dirs(ud.saturating_add(1));
        self.write_gd(g)?;
        // entry in the parent
        self.insert_entry(&mut dir, &name, ip.2, 2)?;
        Ok(())
    }

    /// Deletes a file (recursive=false) or a directory recursively.
    /// A folder is emptied one entry at a time, each its own transaction.
    pub fn delete(&mut self, path: &str, recursive: bool) -> Result<()> {
        self.delete_at(path, recursive, 0)
    }

    /// `depth`: the folders above `path` that the recursion went through.
    fn delete_at(&mut self, path: &str, recursive: bool, depth: u32) -> Result<()> {
        self.assert_writable()?;
        if depth > 256 {
            return Err(FsError::Corrupt("folders nested too deep".into()));
        }
        if recursive {
            let (dir_ino, name) = self.lookup_parent(path)?;
            let dir = self.read_inode(dir_ino)?;
            if let Some(ino) = self.find_in_dir(&dir, &name)? {
                let target = self.read_inode(ino)?;
                if target.is_dir() {
                    Self::check_can_remove(&dir, &target)?;
                    self.check_tree_removable(&target, 0, &mut HashSet::from([dir_ino, ino]))?;
                    let base = path.trim_end_matches('/').to_string();
                    for (_, child) in self.list_dir_ino(&target)? {
                        if child != "." && child != ".." {
                            self.delete_at(&format!("{base}/{child}"), true, depth + 1)?;
                        }
                    }
                }
            }
        }
        self.atomic(|fs| fs.delete_in(path))
    }

    fn delete_in(&mut self, path: &str) -> Result<()> {
        let (dir_ino, name) = self.lookup_parent(path)?;
        let mut dir = self.read_inode(dir_ino)?;
        if !dir.is_dir() {
            return Err(FsError::NotADirectory(format!("inode {}", dir_ino)));
        }
        let ino = self
            .find_in_dir(&dir, &name)?
            .ok_or_else(|| FsError::NotFound(name.clone()))?;
        let mut target = self.read_inode(ino)?;
        Self::check_can_remove(&dir, &target)?;
        if target.is_dir() {
            let kids = self.list_dir_ino(&target)?;
            if kids.iter().any(|(_, n)| n != "." && n != "..") {
                return Err(FsError::WriteRefused(
                    crate::refusal::NEEDS_RECURSION.into(),
                ));
            }
            self.rmdir_entry(&mut dir, &name, ino, &mut target)?;
        } else {
            self.unlink_entry(&mut dir, &name, &mut target)?;
        }
        Ok(())
    }

    pub(crate) fn unlink_entry(
        &mut self,
        parent: &mut Inode,
        name: &str,
        target: &mut Inode,
    ) -> Result<()> {
        // What to free is read first: a layout this writer cannot walk must
        // refuse before the name is gone.
        let runs = if target.links > 1 {
            Vec::new()
        } else {
            self.blocks_to_free(target)?
        };
        // 1) directory entry first: if it fails, nothing was written
        self.delete_entry(parent, name)?;
        if target.links > 1 {
            // hard link: just decrement
            let now = now_secs();
            target.patch_links(target.links - 1);
            target.patch_times(target.atime, now, now);
            self.write_inode_full(target)?;
            return Ok(());
        }
        // 2) free blocks; 3) free inode
        if !runs.is_empty() {
            self.commit_free(&runs)?;
        }
        self.release_inode_contents(target)?;
        self.commit_inode_free(target.number)
    }

    /// Gives back what a deleted inode holds beside its blocks (the quota of
    /// its attribute values, the value inodes, the attribute block) and blanks
    /// it.
    pub(crate) fn release_inode_contents(&mut self, target: &mut Inode) -> Result<()> {
        self.uncharge_value_refs(target)?;
        self.release_body_refs(target)?;
        self.release_attr_block(target)?;
        self.blank_inode(target)
    }

    /// Frees an inode's contents on disk: no mode, links or size, an empty
    /// block map, then written back.
    pub(crate) fn blank_inode(&self, target: &mut Inode) -> Result<()> {
        target.patch_mode(0);
        target.patch_links(0);
        target.patch_size(0);
        self.clear_deleted(target)?;
        self.write_inode_full(target)
    }

    /// Empties the block map of a deleted inode. An inode with the extents
    /// flag keeps a valid, empty extent header: all zeros reads as garbage
    /// to the checker.
    pub(crate) fn clear_deleted(&self, target: &mut Inode) -> Result<()> {
        target.patch_blocks_512(0);
        target.patch_file_acl(0);
        let iblock = if target.flags & FLAG_EXTENTS != 0 {
            extents::build(&[], &[], self.block_size, None)?.0
        } else {
            [0u8; 60]
        };
        target.patch_iblock(&iblock);
        target.patch_dtime(now_secs());
        Ok(())
    }

    pub(crate) fn rmdir_entry(
        &mut self,
        parent: &mut Inode,
        name: &str,
        ino: u32,
        target: &mut Inode,
    ) -> Result<()> {
        if !target.is_dir() {
            return Err(FsError::NotADirectory(format!("inode {}", ino)));
        }
        let kids = self.list_dir_ino(target)?;
        if kids.iter().any(|(_, n)| n != "." && n != "..") {
            return Err(FsError::WriteRefused("directory is not empty".into()));
        }
        let runs = self.blocks_to_free(target)?;
        // 1) entry in the parent first
        self.delete_entry(parent, name)?;
        // 2) free blocks; 3) free inode
        if !runs.is_empty() {
            self.commit_free(&runs)?;
        }
        self.release_inode_contents(target)?;
        self.commit_inode_free(ino)?;
        // used_dirs-- in the group of the deleted directory
        let g = self.group_of_ino(ino)?;
        let ud = self.groups[g as usize].used_dirs;
        self.groups[g as usize].set_used_dirs(ud.saturating_sub(1));
        self.write_gd(g)?;
        // parent: links--
        if parent.links != 1 {
            parent.patch_links(parent.links.checked_sub(1).ok_or_else(|| FsError::Corrupt("a folder with no links".into()))?);
        }
        self.write_inode_full(parent)
    }
}
