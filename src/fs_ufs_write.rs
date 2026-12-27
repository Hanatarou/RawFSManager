//! Writing UFS with soft-updates style ordered writes.
//!
//! UFS has no journal (SU+J volumes are refused), so each operation is a
//! sequence of writes ordered the way FreeBSD's soft updates order them:
//!
//! 1. allocate: the cylinder groups record the new inode and blocks
//!    (and UFS2 inode blocks are initialised before a group counts them);
//! 2. initialise: the new data, pointer blocks, directory blocks and the
//!    new inode are written while nothing points at them;
//! 3. point: one write that cannot be torn (a 512-byte directory chunk or
//!    a single inode) makes the change visible;
//! 4. unlink and free: the old inode is cleared and only then do the
//!    groups get the old space back.
//!
//! A flush separates the steps. Link counts are raised before a new name
//! appears and lowered after an old one is gone, so a cut leaves counts
//! that are too high, never too low. The worst a cut leaves is leaked
//! blocks or inodes, an unreferenced inode or a count one too high: what
//! `fsck_ffs -p` repairs without asking. The volume is marked unclean
//! (`fs_clean = 0`) before the first metadata write and clean again, with
//! the summary area and totals rewritten, after the last one.

pub use crate::fs_core::now;
use std::io::Read;

use crate::fs_ufs::indirect_place;
use crate::fs_ufs::sb::Endian;

use super::alloc::Run;
use super::dir::{self, DIRBLKSIZ, Dirent, dirsiz};
use super::inode::{
    self, Dinode, IFDIR, IFLNK, IFREG, NDADDR, NIADDR, NXADDR, SF_APPEND, SF_IMMUTABLE, UF_APPEND,
    UF_IMMUTABLE,
};
use super::{Refusal, UfsFs, sb};
use crate::fs_core::{FsError, Result, split_path};

/// Highest link count FreeBSD accepts (UFS_LINK_MAX).
const LINK_MAX: u16 = 65500;
/// Longest symlink target (MAXPATHLEN - 1).
const MAX_LINK: usize = 1023;
/// Deepest folder tree a recursive delete follows.
const MAX_DIR_DEPTH: u32 = 4096;
/// Parents followed when a move looks for a cycle.
const MAX_ANCESTORS: usize = 65536;


/// Where the directory chunk holding the byte at `off` starts.
fn chunk_start(off: u64) -> u64 {
    off - off % DIRBLKSIZ as u64
}

/// The place of `r` among the records of its chunk.
fn record_index(recs: &[Dirent], r: &Dirent) -> Result<usize> {
    recs.iter()
        .position(|x| x.off == r.off && x.ino == r.ino)
        .ok_or_else(|| FsError::Corrupt("directory changed under the writer".into()))
}

fn refuse(m: &str) -> FsError {
    FsError::WriteRefused(m.to_string())
}

fn protected(d: &Dinode) -> bool {
    d.flags() & (UF_IMMUTABLE | SF_IMMUTABLE | UF_APPEND | SF_APPEND) != 0
}

fn immutable(d: &Dinode) -> bool {
    d.flags() & (UF_IMMUTABLE | SF_IMMUTABLE) != 0
}

/// Splits "/a/b/c" into ("/a/b", "c").
fn parent_of(path: &str) -> Result<(String, String)> {
    let mut parts = split_path(path)?;
    let name = parts
        .pop()
        .ok_or_else(|| refuse("the root folder cannot be changed this way"))?;
    Ok((format!("/{}", parts.join("/")), name))
}

/// The block addresses of whole-block runs.
fn block_list(runs: &[Run], frag: u64) -> Vec<u64> {
    runs.iter()
        .flat_map(|r| (0..r.frags / frag).map(move |k| r.addr + k * frag))
        .collect()
}

/// Per-block layout of a file being written.
struct Layout {
    /// Data blocks in logical order: whole blocks, then a fragment tail.
    runs: Vec<Run>,
    /// Data blocks (logical blocks of the file).
    nblocks: u64,
}

/// One rename: the two parents, the moved inode, both names and the stamp.
#[derive(Clone, Copy)]
struct Move<'a> {
    sp: &'a Dinode,
    dp: &'a Dinode,
    s: &'a Dinode,
    sname: &'a str,
    dname: &'a str,
    dtype: u8,
    t: (i64, u32),
}

/// Gives the space of a removed record (`len` bytes) to the record at `at`,
/// the one before it in the chunk.
fn merge_into_previous(e: Endian, chunk: &mut [u8], at: usize, len: u16) {
    // as the chunk is now: an earlier change of this record must be kept
    let had = e.g16(chunk, at + 4);
    e.p16(chunk, at + 4, had.saturating_add(len));
}

impl Layout {
    /// Fragment address of logical block `lbn`.
    fn addr(&self, lbn: u64, frag: u64) -> u64 {
        let mut skip = lbn * frag;
        for r in &self.runs {
            if skip < r.frags {
                return r.addr + skip;
            }
            skip -= r.frags;
        }
        0
    }
}

impl UfsFs {
    // ---- low level ----------------------------------------------------

    /// The write itself: the source gets the bytes, nothing else happens.
    pub(super) fn put_direct(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.ind_cache.borrow_mut().clear();
        let n = self.src.write_at(self.base + off, buf)?;
        if n < buf.len() {
            return Err(FsError::Io(std::io::Error::other("short write")));
        }
        Ok(())
    }

    /// A write that goes straight to the volume (file data, blocks nothing
    /// points at yet): the snapshots get the old contents first, and a
    /// sector of the journal's transaction that it touches stays current.
    fn write_raw(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.cow_range(off, buf.len())?;
        self.patch_stage(off, buf);
        self.put_direct(off, buf)
    }

    /// Before the first change of an operation: the volume is marked in
    /// use (`fs_clean = 0`), or, with a NetBSD journal, the log is
    /// switched on.
    fn begin_meta(&mut self) -> Result<()> {
        if self.marked {
            return Ok(());
        }
        if self.jw.on {
            return self.journal_begin();
        }
        self.sb.raw[sb::CLEAN] = 0;
        self.sb.raw[sb::FMOD] = 0;
        if self.sb.new_fields() {
            self.sb.p64(sb::MTIME, now().0 as u64);
        }
        let raw = self.sb.serialize();
        let loc = self.sb.loc;
        self.write_raw(loc, &raw)?;
        self.flush()?;
        self.marked = true;
        Ok(())
    }

    /// Puts metadata where it goes: into the transaction when there is a
    /// journal, else onto the volume.
    fn meta_put(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        if self.jw.on {
            self.stage_write(off, buf)
        } else {
            self.put_direct(off, buf)
        }
    }

    /// A metadata write: the volume is marked in use before the first one,
    /// and the snapshots keep what the bytes replace.
    pub(super) fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.begin_meta()?;
        self.cow_range(off, buf.len())?;
        self.meta_put(off, buf)
    }

    /// A metadata write of the snapshot code itself: the snapshots'
    /// own blocks need no copy.
    pub(super) fn write_meta_nocow(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.begin_meta()?;
        self.meta_put(off, buf)
    }

    /// Writes the superblock as it is in memory (after the volume was
    /// marked).
    pub(super) fn put_super_now(&mut self) -> Result<()> {
        self.begin_meta()?;
        let raw = self.sb.serialize();
        let loc = self.sb.loc;
        self.cow_range(loc, raw.len())?;
        self.meta_put(loc, &raw)?;
        self.flush()
    }

    pub(super) fn flush(&self) -> Result<()> {
        self.src.flush()?;
        Ok(())
    }

    /// Runs one operation: refused up front when the volume is read-only;
    /// on success the summaries are written and the volume marked clean.
    pub(super) fn op<T>(
        &mut self,
        path: &str,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        match &self.refusal {
            None => {}
            Some(Refusal::ReadOnly) => {
                return Err(crate::fs_engine::refused(
                    crate::fs_engine::Engine::kind_name(self),
                    path,
                ));
            }
            Some(Refusal::Dirty(m)) => return Err(FsError::Dirty(m.clone())),
            Some(Refusal::Refused(m)) => return Err(FsError::WriteRefused(m.clone())),
        }
        let r = f(self);
        match r {
            Ok(v) => {
                if let Err(e) = self.finish() {
                    self.after_error();
                    return Err(e);
                }
                Ok(v)
            }
            Err(e) => {
                self.after_error();
                Err(e)
            }
        }
    }

    /// The cylinder-group summary area as it goes to disk, and its totals.
    fn summary_image(&self) -> (Vec<u8>, [i64; 4]) {
        let ncg = self.sb.ncg as usize;
        let mut buf = vec![0u8; ncg * 16];
        let mut tot = [0i64; 4];
        for (c, v) in self.cs.iter().enumerate() {
            for (i, x) in v.iter().enumerate() {
                self.sb.e.p32(&mut buf, c * 16 + i * 4, *x as u32);
                tot[i] += i64::from(*x);
            }
        }
        (buf, tot)
    }

    /// Puts the summary area and then the superblock (`clean`: marked so).
    fn put_summary_and_sb(
        &mut self,
        clean: bool,
        mut put: impl FnMut(&mut Self, u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let (buf, tot) = self.summary_image();
        let at = self.sb.csaddr * self.sb.fsize;
        put(self, at, &buf)?;
        self.sb.set_cstotal(tot);
        self.sb.set_time(now().0 as u64);
        if clean {
            self.sb.raw[sb::CLEAN] = 1;
            self.sb.raw[sb::FMOD] = 0;
        }
        let raw = self.sb.serialize();
        let loc = self.sb.loc;
        put(self, loc, &raw)
    }

    /// Writes the summary area and the superblock marked clean.
    fn finish(&mut self) -> Result<()> {
        if self.jw.on {
            return self.finish_journal();
        }
        if !self.dirty_cgs.is_empty() || !self.pending_inits.is_empty() {
            self.commit_cgs()?;
        }
        if !self.marked {
            return Ok(());
        }
        self.put_summary_and_sb(true, |fs, at, data| {
            fs.write_raw(at, data)?;
            fs.flush()
        })?;
        self.marked = false;
        Ok(())
    }

    /// The end of an operation on a volume with a NetBSD journal: the space
    /// that was freed is released, the groups, the summary area and the
    /// superblock join the last transaction, which is committed.
    fn finish_journal(&mut self) -> Result<()> {
        self.apply_deferred_frees()?;
        if !self.dirty_cgs.is_empty() || !self.pending_inits.is_empty() {
            self.commit_cgs()?;
        }
        if !self.marked {
            return Ok(());
        }
        self.put_summary_and_sb(false, |fs, at, data| {
            fs.cow_range(at, data.len())?;
            fs.stage_write(at, data)
        })?;
        self.commit_txn()?;
        self.journal_end()
    }

    /// After a failure: forget what is only in memory. If metadata was
    /// already written, the volume stays marked unclean for fsck_ffs.
    fn after_error(&mut self) {
        self.cgs.clear();
        self.dirty_cgs.clear();
        self.pending_inits.clear();
        self.ind_cache.borrow_mut().clear();
        if self.jw.on {
            self.jw.stage.clear();
            self.jw.freed.clear();
            let torn = self.jw.torn;
            let unfinished = self.journal_end().is_err();
            if torn || unfinished {
                self.refusal = Some(Refusal::Dirty(
                    "a transaction of the NetBSD journal was cut half-way; reopen the volume to replay it".into(),
                ));
            } else if let Ok(cs) = self.read_summary() {
                self.cs = cs;
            }
            return;
        }
        if self.marked {
            self.refusal = Some(Refusal::Dirty(
                "a write failed half-way; the volume is marked for fsck_ffs".into(),
            ));
        } else if let Ok(cs) = self.read_summary() {
            self.cs = cs;
        }
    }

    pub(super) fn write_inode(&mut self, d: &mut Dinode) -> Result<()> {
        d.seal(self.sb.metackhash());
        let at = self.sb.inode_offset(d.ino);
        let raw = d.raw.clone();
        self.write_at(at, &raw)
    }

    /// Reads an inode, changes it and writes it back.
    fn update_inode(&mut self, ino: u64, f: impl FnOnce(&mut Dinode)) -> Result<Dinode> {
        let mut d = self.read_inode(ino)?;
        f(&mut d);
        self.write_inode(&mut d)?;
        Ok(d)
    }

    /// A fresh inode image for slot `ino` (keeping the slot's generation
    /// number, plus one, as FreeBSD does).
    fn fresh_inode(&mut self, ino: u64, mode: u16, parent: &Dinode) -> Result<Dinode> {
        let old = self.read_inode_unchecked(ino)?;
        let mut d = Dinode::new(&self.sb, ino, vec![0u8; self.sb.isize as usize]);
        let mut generation = old.generation().wrapping_add(1);
        if old.generation() == 0 || generation == 0 {
            generation = self.random_gen();
        }
        d.set_gen(generation);
        d.set_mode(mode);
        d.set_owner(0, parent.gid());
        let t = now();
        d.set_times(t, t, t);
        d.set_birthtime(t);
        Ok(d)
    }

    // ---- block maps ---------------------------------------------------

    /// Number of pointer blocks a file of `n` data blocks needs.
    fn pointer_blocks(&self, n: u64) -> Result<u64> {
        let p = self.sb.nindir;
        if n <= NDADDR as u64 {
            return Ok(0);
        }
        let mut rest = n - NDADDR as u64;
        let mut total = 1;
        let first = rest.min(p);
        rest -= first;
        if rest == 0 {
            return Ok(total);
        }
        let second = rest.min(p * p);
        total += 1 + second.div_ceil(p);
        rest -= second;
        if rest == 0 {
            return Ok(total);
        }
        if rest > p * p * p {
            return Err(refuse("the file is too large for this volume"));
        }
        total += 1 + rest.div_ceil(p * p) + rest.div_ceil(p);
        Ok(total)
    }

    /// Every run of space the inode's block map holds (data and pointer
    /// blocks, not the extattr area).
    fn blocks_of(&self, d: &Dinode) -> Result<Vec<Run>> {
        let mut out = Vec::new();
        if d.is_symlink() && self.is_short_link(d) {
            return Ok(out);
        }
        let size = d.size();
        for i in 0..NDADDR {
            let a = d.db(i);
            if a != 0 {
                let n = self.sb.blksize(size, i as u64) / self.sb.fsize;
                out.push(Run {
                    addr: self.check_addr(a)?,
                    frags: n.max(1),
                });
            }
        }
        for level in 0..NIADDR {
            let a = d.ib(level);
            if a != 0 {
                self.walk_ind(a, level, &mut out, 0)?;
            }
        }
        Ok(out)
    }

    fn walk_ind(&self, addr: u64, level: usize, out: &mut Vec<Run>, depth: u32) -> Result<()> {
        if depth > 3 || out.len() > 1 << 28 {
            return Err(FsError::Corrupt("pointer tree too deep".into()));
        }
        self.check_addr(addr)?;
        out.push(Run {
            addr,
            frags: self.sb.frag,
        });
        let blk = self.indirect(addr)?;
        for i in 0..self.sb.nindir {
            let p = self.ptr_at(&blk, i);
            if p == 0 {
                continue;
            }
            if level == 0 {
                out.push(Run {
                    addr: self.check_addr(p)?,
                    frags: self.sb.frag,
                });
            } else {
                self.walk_ind(p, level - 1, out, depth + 1)?;
            }
        }
        Ok(())
    }

    fn ext_runs(&self, d: &Dinode) -> Result<Vec<Run>> {
        let size = d.extsize();
        let mut out = Vec::new();
        let bs = self.sb.bsize;
        for i in 0..NXADDR {
            let off = i as u64 * bs;
            if off >= size {
                break;
            }
            let a = d.extb(i);
            if a != 0 {
                // freed or counted only if it is inside the volume
                if a >= self.sb.size {
                    return Err(FsError::Corrupt(format!("block address {a} past the volume end")));
                }
                out.push(Run {
                    addr: a,
                    frags: self.sb.numfrags(bs.min(size - off)),
                });
            }
        }
        Ok(out)
    }

    fn free_runs(&mut self, runs: &[Run]) -> Result<()> {
        for r in runs {
            self.free_run(r.addr, r.frags)?;
        }
        Ok(())
    }

    fn put_ptr(&self, block: &mut [u8], i: u64, v: u64) {
        if self.sb.ufs2 {
            self.sb.e.p64(block, (i * 8) as usize, v);
        } else {
            self.sb.e.p32(block, (i * 4) as usize, v as u32);
        }
    }

    /// Writes the pointer blocks of a new file, taking their addresses
    /// from `ind`, and returns the inode's indirect pointers.
    fn write_tree(&mut self, lay: &Layout, ind: &mut std::vec::IntoIter<u64>) -> Result<[u64; 3]> {
        let mut ib = [0u64; 3];
        let p = self.sb.nindir;
        let mut first = NDADDR as u64;
        let mut span = p;
        for (level, slot) in ib.iter_mut().enumerate() {
            if first >= lay.nblocks {
                break;
            }
            *slot = self.write_ind(lay, ind, level, first, span)?;
            first += span;
            span = span.saturating_mul(p);
        }
        Ok(ib)
    }

    fn write_ind(
        &mut self,
        lay: &Layout,
        ind: &mut std::vec::IntoIter<u64>,
        level: usize,
        first: u64,
        span: u64,
    ) -> Result<u64> {
        let addr = ind
            .next()
            .ok_or_else(|| FsError::Corrupt("pointer block plan too short".into()))?;
        let p = self.sb.nindir;
        let frag = self.sb.frag;
        let unit = span / p;
        let mut block = vec![0u8; self.sb.bsize as usize];
        for i in 0..p {
            let lbn = first + i * unit;
            if lbn >= lay.nblocks {
                break;
            }
            let v = if level == 0 {
                lay.addr(lbn, frag)
            } else {
                self.write_ind(lay, ind, level - 1, lbn, unit)?
            };
            self.put_ptr(&mut block, i, v);
        }
        // Not yet referenced by anything on disk: no need to mark the volume.
        self.write_raw(addr * self.sb.fsize, &block)?;
        Ok(addr)
    }

    // ---- directories --------------------------------------------------

    /// Byte address of directory offset `off` (a mapped block).
    fn dir_phys(&self, d: &Dinode, off: u64) -> Result<u64> {
        let bs = self.sb.bsize;
        let a = self.bmap(d, off / bs)?;
        if a == 0 {
            return Err(FsError::Corrupt("hole in a directory".into()));
        }
        Ok(a * self.sb.fsize + off % bs)
    }

    fn read_chunk(&self, d: &Dinode, at: u64) -> Result<Vec<u8>> {
        let mut c = vec![0u8; DIRBLKSIZ];
        self.read_range(d, at, &mut c)?;
        Ok(c)
    }

    fn write_chunk(&mut self, d: &Dinode, at: u64, chunk: &[u8]) -> Result<()> {
        let phys = self.dir_phys(d, at)?;
        self.write_at(phys, chunk)
    }

    /// Adds `name` -> `ino` to directory `dino`, growing it when no chunk
    /// has room. The single chunk write (or the inode write that extends
    /// the directory) is what makes the name appear.
    fn add_entry(&mut self, dino: u64, name: &str, ino: u64, dtype: u8) -> Result<()> {
        let d = self.read_inode(dino)?;
        // A directory grows by whole chunks from a size of whole chunks.
        if d.size() % DIRBLKSIZ as u64 != 0 {
            return Err(FsError::Corrupt("a directory size is not a whole number of blocks".into()));
        }
        let need = dirsiz(name.len());
        let recs = self.dir_records(&d)?;
        let e = self.sb.e;
        for r in &recs {
            let used = if r.ino == 0 { 0 } else { dirsiz(r.name.len()) };
            if r.reclen as usize >= used + need {
                let chunk_at = chunk_start(r.off);
                let mut chunk = self.read_chunk(&d, chunk_at)?;
                let p = (r.off - chunk_at) as usize;
                if r.ino == 0 {
                    dir::put_entry_fmt(
                        &mut chunk,
                        p,
                        (e, self.old_dirs()),
                        ino as u32,
                        r.reclen,
                        dtype,
                        name.as_bytes(),
                    );
                } else {
                    e.p16(&mut chunk, p + 4, used as u16);
                    let rest = r.reclen - used as u16;
                    dir::put_entry_fmt(
                        &mut chunk,
                        p + used,
                        (e, self.old_dirs()),
                        ino as u32,
                        rest,
                        dtype,
                        name.as_bytes(),
                    );
                }
                self.write_chunk(&d, chunk_at, &chunk)?;
                self.flush()?;
                return self.touch_dir(dino);
            }
        }
        self.grow_dir(d, name, ino, dtype)
    }

    /// Applies `change` to an inode and stamps its change time `t`.
    fn stamp_inode(
        &mut self,
        ino: u64,
        t: (i64, u32),
        change: impl FnOnce(&mut Dinode),
    ) -> Result<()> {
        self.update_inode(ino, |d| {
            change(d);
            d.set_ctime(t);
        })?;
        Ok(())
    }

    fn touch_dir(&mut self, dino: u64) -> Result<()> {
        let t = now();
        self.update_inode(dino, |d| {
            d.touch(t);
        })?;
        Ok(())
    }

    /// Appends one chunk holding the new entry.
    fn grow_dir(&mut self, mut d: Dinode, name: &str, ino: u64, dtype: u8) -> Result<()> {
        let e = self.sb.e;
        let mut chunk = vec![0u8; DIRBLKSIZ];
        dir::put_entry_fmt(
            &mut chunk,
            0,
            (e, self.old_dirs()),
            ino as u32,
            DIRBLKSIZ as u16,
            dtype,
            name.as_bytes(),
        );
        let size = d.size();
        let bs = self.sb.bsize;
        let fsz = self.sb.fsize;
        let lbn = size / bs;
        let boff = size % bs;
        let t = now();
        let pref = d.ino / self.sb.ipg;
        if boff != 0 {
            let addr = self.bmap(&d, lbn)?;
            if addr == 0 {
                return Err(FsError::Corrupt("hole in a directory".into()));
            }
            let have = self.sb.blksize(size, lbn);
            self.check_addr(addr)?;
            self.check_addr(addr.saturating_add((have / fsz).saturating_sub(1)))?;
            if boff + DIRBLKSIZ as u64 <= have {
                // Room in the space already allocated.
                self.write_at(addr * fsz + boff, &chunk)?;
                self.flush()?;
            } else {
                let old_n = have / fsz;
                let new_n = self.sb.numfrags(boff + DIRBLKSIZ as u64);
                if self.extend_frags(addr, old_n, new_n)? {
                    self.commit_cgs()?;
                    // The size is whole chunks and the tail whole fragments,
                    // so the new chunk starts the new fragments.
                    let mut fill = vec![0u8; ((new_n - old_n) * fsz) as usize];
                    fill[..DIRBLKSIZ].copy_from_slice(&chunk);
                    self.write_raw((addr + old_n) * fsz, &fill)?;
                    self.flush()?;
                    d.set_blocks(d.blocks().saturating_add((new_n - old_n) * fsz / crate::disk::SECTOR));
                } else {
                    // Move the tail to a larger run, then free the old one.
                    self.check_space(new_n)?;
                    let new_addr = self.alloc_frags(pref, new_n)?;
                    self.commit_cgs()?;
                    let mut buf = vec![0u8; (new_n * fsz) as usize];
                    self.read_at(addr * fsz, &mut buf[..boff as usize])?;
                    buf[boff as usize..boff as usize + DIRBLKSIZ].copy_from_slice(&chunk);
                    self.write_raw(new_addr * fsz, &buf)?;
                    self.flush()?;
                    d.set_db(lbn as usize, new_addr);
                    d.set_blocks(d.blocks().saturating_add((new_n - old_n) * fsz / crate::disk::SECTOR));
                    d.set_size(size + DIRBLKSIZ as u64);
                    d.touch(t);
                    self.write_inode(&mut d)?;
                    self.flush()?;
                    self.free_run(addr, old_n)?;
                    return self.commit_cgs();
                }
            }
            d.set_size(size + DIRBLKSIZ as u64);
            d.touch(t);
            self.write_inode(&mut d)?;
            return self.flush();
        }
        // A new block at lbn.
        if lbn < NDADDR as u64 {
            let n = self.sb.numfrags(DIRBLKSIZ as u64);
            self.check_space(n)?;
            let addr = self.alloc_frags(pref, n)?;
            self.commit_cgs()?;
            let mut buf = vec![0u8; (n * fsz) as usize];
            buf[..DIRBLKSIZ].copy_from_slice(&chunk);
            self.write_raw(addr * fsz, &buf)?;
            self.flush()?;
            d.set_db(lbn as usize, addr);
            d.set_blocks(d.blocks().saturating_add(n * fsz / crate::disk::SECTOR));
            d.set_size(size + DIRBLKSIZ as u64);
            d.touch(t);
            self.write_inode(&mut d)?;
            return self.flush();
        }
        self.grow_dir_indirect(d, lbn, &chunk)
    }

    /// Adds logical block `lbn` (past the direct blocks) to a directory:
    /// missing pointer blocks are allocated and written first, the inode
    /// (size, count, a new top pointer) next, and a pointer added to a
    /// pointer block already on disk last. A cut before that last write
    /// leaves a size past the allocated end in the indirect range, which
    /// fsck_ffs -p shortens without asking.
    fn grow_dir_indirect(&mut self, mut d: Dinode, lbn: u64, chunk: &[u8]) -> Result<()> {
        let p = self.sb.nindir;
        let fsz = self.sb.fsize;
        let bs = self.sb.bsize;
        let Some((level, mut rest, mut unit)) = indirect_place(lbn - NDADDR as u64, p) else {
            return Err(refuse("the folder is too large"));
        };
        // indices from the top pointer block down to the leaf
        let mut idx = Vec::new();
        for _ in 0..=level {
            idx.push(rest / unit);
            rest %= unit;
            unit = (unit / p).max(1);
        }
        // Existing chain: path[k] = address of the pointer block at depth k.
        let mut path: Vec<u64> = Vec::new();
        let mut cur = d.ib(level);
        for (k, &i) in idx.iter().enumerate() {
            if cur == 0 {
                break;
            }
            path.push(cur);
            if k < idx.len() - 1 {
                let blk = self.indirect(cur)?;
                cur = self.ptr_at(&blk, i);
            }
        }
        let missing = idx.len() - path.len();
        let pref = d.ino / self.sb.ipg;
        self.check_space((missing as u64 + 1) * self.sb.frag)?;
        let runs = self.alloc_blocks(pref, missing as u64 + 1)?;
        let new_blocks = block_list(&runs, self.sb.frag);
        self.commit_cgs()?;
        let data = new_blocks[missing];
        let mut blk = vec![0u8; bs as usize];
        blk[..DIRBLKSIZ].copy_from_slice(chunk);
        self.write_raw(data * fsz, &blk)?;
        // New pointer blocks, bottom up: each holds one pointer.
        let mut child = data;
        for k in (path.len()..idx.len()).rev() {
            let addr = new_blocks[k - path.len()];
            let mut b = vec![0u8; bs as usize];
            self.put_ptr(&mut b, idx[k], child);
            self.write_raw(addr * fsz, &b)?;
            child = addr;
        }
        self.flush()?;
        if path.is_empty() {
            d.set_ib(level, child);
        }
        d.set_size(d.size() + DIRBLKSIZ as u64);
        d.set_blocks(d.blocks().saturating_add((missing as u64 + 1) * bs / 512));
        let t = now();
        d.touch(t);
        self.write_inode(&mut d)?;
        self.flush()?;
        if let Some(&last) = path.last() {
            let k = path.len() - 1;
            let mut b = (*self.indirect(last)?).clone();
            self.put_ptr(&mut b, idx[k], child);
            self.write_at(last * fsz, &b)?;
            self.flush()?;
        }
        Ok(())
    }

    /// Removes the entry at `r` from directory `dino`: merged into the
    /// record before it in the chunk, or emptied when first.
    fn remove_entry(&mut self, dino: u64, r: &Dirent) -> Result<()> {
        let d = self.read_inode(dino)?;
        let e = self.sb.e;
        let chunk_at = chunk_start(r.off);
        let mut chunk = self.read_chunk(&d, chunk_at)?;
        let recs = dir::parse_chunk(&chunk, chunk_at, e, self.old_dirs())?;
        let pos = record_index(&recs, r)?;
        let p = (r.off - chunk_at) as usize;
        if pos == 0 {
            e.p32(&mut chunk, p, 0);
        } else {
            merge_into_previous(e, &mut chunk, (recs[pos - 1].off - chunk_at) as usize, r.reclen);
        }
        self.write_chunk(&d, chunk_at, &chunk)?;
        self.flush()?;
        self.touch_dir(dino)
    }

    /// Points an existing entry at another inode (rename over a file).
    fn retarget_entry(&mut self, dino: u64, r: &Dirent, ino: u64, dtype: u8) -> Result<()> {
        let d = self.read_inode(dino)?;
        let e = self.sb.e;
        let chunk_at = chunk_start(r.off);
        let mut chunk = self.read_chunk(&d, chunk_at)?;
        let p = (r.off - chunk_at) as usize;
        e.p32(&mut chunk, p, ino as u32);
        if !self.old_dirs() {
            chunk[p + 6] = dtype;
        }
        self.write_chunk(&d, chunk_at, &chunk)?;
        self.flush()?;
        self.touch_dir(dino)
    }

    /// Rename over an existing name when both names sit in one 512-byte
    /// chunk of one directory: the destination record is retargeted and the
    /// source record removed in ONE chunk write, so a cut leaves the old
    /// state or the new one. Returns false (nothing written) when the two
    /// records are in different chunks.
    fn replace_same_chunk(
        &mut self,
        dino: u64,
        dest: &Dirent,
        src: &Dirent,
        dtype: u8,
    ) -> Result<bool> {
        let chunk_at = chunk_start(src.off);
        if chunk_start(dest.off) != chunk_at {
            return Ok(false);
        }
        let d = self.read_inode(dino)?;
        let e = self.sb.e;
        let mut chunk = self.read_chunk(&d, chunk_at)?;
        let recs = dir::parse_chunk(&chunk, chunk_at, e, self.old_dirs())?;
        let pos = record_index(&recs, src)?;
        let dp = (dest.off - chunk_at) as usize;
        let sp = (src.off - chunk_at) as usize;
        e.p32(&mut chunk, dp, src.ino);
        if !self.old_dirs() {
            chunk[dp + 6] = dtype;
        }
        if pos == 0 {
            e.p32(&mut chunk, sp, 0);
        } else {
            merge_into_previous(e, &mut chunk, (recs[pos - 1].off - chunk_at) as usize, src.reclen);
        }
        self.write_chunk(&d, chunk_at, &chunk)?;
        self.flush()?;
        self.touch_dir(dino)?;
        Ok(true)
    }

    // ---- lookups for writers -------------------------------------------

    fn dir_at(&self, path: &str) -> Result<Dinode> {
        let d = self.resolve(path)?;
        if !d.is_dir() {
            return Err(FsError::NotADirectory(path.into()));
        }
        Ok(d)
    }

    fn check_can_add(d: &Dinode) -> Result<()> {
        if immutable(d) {
            return Err(refuse(crate::refusal::FOLDER_IMMUTABLE));
        }
        Ok(())
    }

    fn check_can_remove(d: &Dinode) -> Result<()> {
        Self::check_can_add(d)?;
        if d.flags() & (UF_APPEND | SF_APPEND) != 0 {
            return Err(refuse(crate::refusal::FOLDER_APPEND_ONLY));
        }
        Ok(())
    }

    /// A snapshot's contents are the kernel's: nothing here rewrites or
    /// links them.
    fn check_not_snapshot(d: &Dinode) -> Result<()> {
        if d.flags() & inode::SF_SNAPSHOT != 0 {
            return Err(refuse("the file is a UFS snapshot"));
        }
        Ok(())
    }

    fn check_can_change(d: &Dinode) -> Result<()> {
        if immutable(d) {
            return Err(refuse(crate::refusal::FILE_IMMUTABLE));
        }
        if d.flags() & (UF_APPEND | SF_APPEND) != 0 {
            return Err(refuse(crate::refusal::FILE_APPEND_ONLY));
        }
        Ok(())
    }

    /// The raw NFSv4 ACL (`system:nfs4.acl`) of an inode, when it has one.
    fn nfs4_acl_of(&self, d: &Dinode) -> Result<Option<Vec<u8>>> {
        if !self.sb.nfs4acls() {
            return Ok(None);
        }
        Ok(self
            .attrs_of(d)?
            .into_iter()
            .find(|(n, _)| n == "system.nfs4.acl")
            .map(|(_, v)| v))
    }

    /// A new file, folder or link takes the inheritable entries of its
    /// parent's NFSv4 ACL (acl_nfs4_compute_inherited_acl); the writer does
    /// not compute them, so it creates nothing below a folder that has any.
    /// A parent whose ACL has no inheritable entry gives nothing, and one
    /// without an ACL (the common case: the mode says it all) neither.
    fn check_inherit(&self, parent: &Dinode) -> Result<()> {
        if let Some(acl) = self.nfs4_acl_of(parent)? {
            let n = u32::from_le_bytes(
                acl.get(4..8)
                    .and_then(|b| b.try_into().ok())
                    .unwrap_or([0; 4]),
            ) as usize;
            let inheritable = (0..n).any(|i| {
                acl.get(24 + i * 16 + 14..24 + i * 16 + 16)
                    .is_none_or(|f| u16::from_le_bytes([f[0], f[1]]) & 0x3 != 0)
            });
            if inheritable {
                return Err(refuse(
                    "the folder has an NFSv4 ACL with entries that new files inherit; the writer does not compute that",
                ));
            }
        }
        Ok(())
    }

    /// The folder where `path` will be created; the name must be free.
    fn new_place(&self, path: &str) -> Result<(Dinode, String)> {
        let (parent, name) = parent_of(path)?;
        dir::check_name(&name)?;
        let d = self.dir_at(&parent)?;
        if self.find_in_dir(&d, &name)?.is_some() {
            return Err(refuse(&format!("'{name}' already exists")));
        }
        Self::check_can_add(&d)?;
        Ok((d, name))
    }

    /// Space a new entry may need if its folder has to grow.
    fn dir_growth(&self) -> u64 {
        self.sb.frag * 4
    }

    // ---- operations ---------------------------------------------------

    /// The file a write at this name would replace, if one is there and may
    /// be; else checks that the folder takes a new one.
    fn replaceable(&mut self, parent: &Dinode, existing: Option<&Dirent>) -> Result<Option<Dinode>> {
        let Some(r) = existing else {
            Self::check_can_add(parent)?;
            self.check_inherit(parent)?;
            return Ok(None);
        };
        let t = self.read_inode(u64::from(r.ino))?;
        if t.is_dir() {
            return Err(refuse("a directory already exists with this name"));
        }
        if !t.is_reg() {
            return Err(refuse("a link or special file already exists with this name; delete it first"));
        }
        Self::check_can_change(&t)?;
        Self::check_not_snapshot(&t)?;
        Ok(Some(t))
    }

    /// Points the inode `d` at the new content of `len` bytes, held in
    /// `frags` fragments besides the extattr area.
    fn point_at(&mut self, d: &mut Dinode, lay: &Layout, ib: &[u64; 3], (frags, len): (u64, u64)) -> Result<()> {
        for i in 0..NDADDR {
            d.set_db(i, if (i as u64) < lay.nblocks { lay.addr(i as u64, self.sb.frag) } else { 0 });
        }
        for (i, v) in ib.iter().enumerate() {
            d.set_ib(i, *v);
        }
        let ext: u64 = self.ext_runs(d)?.iter().map(|r| r.frags).sum();
        d.set_size(len);
        d.set_blocks((frags + ext) * self.sb.fsize / 512);
        Ok(())
    }

    pub(super) fn write_file_in(
        &mut self,
        path: &str,
        len: u64,
        data: &mut dyn Read,
    ) -> Result<()> {
        let (parent_path, name) = parent_of(path)?;
        dir::check_name(&name)?;
        let parent = self.dir_at(&parent_path)?;
        let existing = self.find_in_dir(&parent, &name)?;
        let target = self.replaceable(&parent, existing.as_ref())?;
        // Old superblocks keep other tables where the newer field is.
        let maxfile = if self.sb.new_fields() { self.sb.g64(sb::MAXFILESIZE) } else { 0 };
        if maxfile != 0 && len > maxfile {
            return Err(refuse("the file is larger than this volume allows"));
        }
        // UFS1 counts a file's 512-byte units in 32 bits; 1 GiB is left for
        // its pointer blocks
        if !self.sb.ufs2 && len > u64::from(u32::MAX) * 512 - (1 << 30) {
            return Err(refuse("the file is larger than this volume allows"));
        }
        let frag = self.sb.frag;
        let (nblocks, full, tail, nind) = self.file_shape(len)?;
        let need = (full + nind) * frag + tail;
        let extra = if target.is_none() {
            self.dir_growth()
        } else {
            0
        };
        self.check_space(need + extra)?;
        // In memory: the inode, the pointer blocks, the data.
        let ino = match &target {
            Some(t) => t.ino,
            None => self.alloc_inode(parent.ino / self.sb.ipg, false)?,
        };
        let pref = ino / self.sb.ipg;
        let ind_runs = self.alloc_blocks(pref, nind)?;
        let ind = block_list(&ind_runs, frag);
        let mut runs = self.alloc_blocks(pref, full)?;
        if tail > 0 {
            runs.push(Run {
                addr: self.alloc_frags(pref, tail)?,
                frags: tail,
            });
        }
        let lay = Layout { runs, nblocks };
        // The content goes into space nothing points at yet.
        self.write_content(&lay, len, data)?;
        let ib = self.write_tree(&lay, &mut ind.into_iter())?;
        self.flush()?;
        // 1. allocate
        self.commit_cgs()?;
        // 2./3. the inode
        let t = now();
        let old_runs = match &target {
            Some(t) => self.blocks_of(t)?,
            None => Vec::new(),
        };
        let mut d = match target {
            Some(t) => t,
            None => self.fresh_inode(ino, IFREG | 0o644, &parent)?,
        };
        if existing.is_none() {
            d.set_nlink(1);
        }
        self.point_at(&mut d, &lay, &ib, (need, len))?;
        let [a, _, _] = d.times();
        d.set_times(if existing.is_none() { t } else { a }, t, t);
        self.write_inode(&mut d)?;
        self.flush()?;
        if existing.is_none() { self.add_entry(parent.ino, &name, ino, inode::dtype(IFREG))? } else {
            // 4. the old space goes back
            self.free_runs(&old_runs)?;
            self.commit_cgs()?;
        }
        Ok(())
    }

    /// How a file of `len` bytes lies out: (blocks, whole blocks, fragments
    /// of the tail, pointer blocks).
    fn file_shape(&self, len: u64) -> Result<(u64, u64, u64, u64)> {
        let bs = self.sb.bsize;
        let frag = self.sb.frag;
        let nblocks = len.div_ceil(bs);
        let (full, tail) = if nblocks == 0 {
            (0, 0)
        } else if nblocks <= NDADDR as u64 {
            let last = len - (nblocks - 1) * bs;
            let tf = self.sb.numfrags(last);
            if tf == frag {
                (nblocks, 0)
            } else {
                (nblocks - 1, tf)
            }
        } else {
            (nblocks, 0)
        };
        let nind = self.pointer_blocks(nblocks)?;
        Ok((nblocks, full, tail, nind))
    }

    fn write_content(&mut self, lay: &Layout, len: u64, data: &mut dyn Read) -> Result<()> {
        let fsz = self.sb.fsize;
        let mut left = len;
        let mut chunk = vec![0u8; 1 << 20];
        for r in &lay.runs {
            let mut at = r.addr * fsz;
            let mut room = r.frags * fsz;
            while room > 0 && left > 0 {
                let take = (chunk.len() as u64).min(room).min(left) as usize;
                data.read_exact(&mut chunk[..take]).map_err(FsError::Io)?;
                let whole = (take as u64).div_ceil(fsz) * fsz;
                chunk[take..whole as usize].fill(0);
                self.write_raw(at, &chunk[..whole as usize])?;
                at += whole;
                room -= whole.min(room);
                left -= take as u64;
            }
        }
        Ok(())
    }

    pub(super) fn make_dir_in(&mut self, path: &str) -> Result<()> {
        let (parent, name) = self.new_place(path)?;
        self.check_inherit(&parent)?;
        if parent.nlink() >= LINK_MAX {
            return Err(refuse("too many folders in the parent folder"));
        }
        let n = self.sb.numfrags(DIRBLKSIZ as u64);
        self.check_space(n + self.dir_growth())?;
        let cg = self.dirpref(&parent);
        let ino = self.alloc_inode(cg, true)?;
        let addr = self.alloc_frags(ino / self.sb.ipg, n)?;
        self.commit_cgs()?;
        // The parent counts the new ".." first: a count that is too high is
        // lowered silently by fsck_ffs -p, one that is too low is not.
        self.update_inode(parent.ino, |p| p.set_nlink(p.nlink() + 1))?;
        self.flush()?;
        let e = self.sb.e;
        let mut buf = vec![0u8; (n * self.sb.fsize) as usize];
        dir::put_entry_fmt(&mut buf, 0, (e, self.old_dirs()), ino as u32, 12, 4, b".");
        dir::put_entry_fmt(
            &mut buf,
            12,
            (e, self.old_dirs()),
            parent.ino as u32,
            DIRBLKSIZ as u16 - 12,
            4,
            b"..",
        );
        self.write_raw(addr * self.sb.fsize, &buf)?;
        let mut d = self.fresh_inode(ino, IFDIR | 0o755, &parent)?;
        d.set_nlink(2);
        d.set_size(DIRBLKSIZ as u64);
        d.set_db(0, addr);
        d.set_blocks(n * self.sb.fsize / 512);
        d.set_dirdepth(parent.dirdepth().saturating_add(1).min(63));
        self.flush()?;
        self.write_inode(&mut d)?;
        self.flush()?;
        self.add_entry(parent.ino, &name, ino, inode::dtype(IFDIR))
    }

    pub(super) fn symlink_in(&mut self, path: &str, to: &str) -> Result<()> {
        let (parent, name) = self.new_place(path)?;
        self.check_inherit(&parent)?;
        let text = to.as_bytes();
        if text.is_empty() || text.len() > MAX_LINK || text.contains(&0) {
            return Err(refuse("invalid link target"));
        }
        let short = (text.len() as u64) < self.sb.maxsymlinklen;
        let n = if short {
            0
        } else {
            self.sb.numfrags(text.len() as u64)
        };
        self.check_space(n + self.dir_growth())?;
        let ino = self.alloc_inode(parent.ino / self.sb.ipg, false)?;
        let addr = if short {
            0
        } else {
            self.alloc_frags(ino / self.sb.ipg, n)?
        };
        self.commit_cgs()?;
        let mut d = self.fresh_inode(ino, IFLNK | 0o755, &parent)?;
        d.set_nlink(1);
        d.set_size(text.len() as u64);
        if short {
            d.shortlink_mut()[..text.len()].copy_from_slice(text);
        } else {
            let mut buf = vec![0u8; (n * self.sb.fsize) as usize];
            buf[..text.len()].copy_from_slice(text);
            self.write_raw(addr * self.sb.fsize, &buf)?;
            self.flush()?;
            d.set_db(0, addr);
            d.set_blocks(n * self.sb.fsize / 512);
        }
        self.write_inode(&mut d)?;
        self.flush()?;
        self.add_entry(parent.ino, &name, ino, inode::dtype(IFLNK))
    }

    pub(super) fn hard_link_in(&mut self, existing: &str, new: &str) -> Result<()> {
        let t = self.resolve(existing)?;
        if t.is_dir() {
            return Err(refuse("folders cannot be hard linked"));
        }
        Self::check_can_change(&t)?;
        Self::check_not_snapshot(&t)?;
        if t.nlink() >= LINK_MAX {
            return Err(refuse("too many links to the file"));
        }
        let (parent, name) = self.new_place(new)?;
        self.check_space(self.dir_growth())?;
        self.stamp_inode(t.ino, now(), |d| d.set_nlink(d.nlink() + 1))?;
        self.flush()?;
        self.add_entry(parent.ino, &name, t.ino, inode::dtype(t.mode()))
    }

    pub(super) fn change_inode(
        &mut self,
        path: &str,
        check: bool,
        f: impl FnOnce(&mut Dinode) -> Result<()>,
    ) -> Result<()> {
        let mut d = self.resolve(path)?;
        if check {
            Self::check_can_change(&d)?;
        }
        f(&mut d)?;
        d.set_ctime(now());
        self.write_inode(&mut d)?;
        self.flush()
    }

    pub(super) fn set_attribute_in(
        &mut self,
        path: &str,
        name: &str,
        value: Option<&[u8]>,
    ) -> Result<()> {
        if !self.sb.ufs2 {
            return Err(refuse("UFS1 has no extended attribute area"));
        }
        let (ns, short) = inode::split_attr_name(name)
            .ok_or_else(|| refuse("only user.* and system.* attributes exist on UFS"))?;
        if self.sb.nfs4acls() && ns == inode::NS_SYSTEM && short == "nfs4.acl" {
            return Err(refuse("NFSv4 ACLs are not edited by this program"));
        }
        if short.is_empty() || short.len() > 255 || short.contains('\0') {
            return Err(refuse("invalid attribute name"));
        }
        let mut d = self.resolve(path)?;
        Self::check_can_change(&d)?;
        let mut list: Vec<(u8, Vec<u8>, Vec<u8>)> = Vec::new();
        for (full, v) in self.attrs_of(&d)? {
            let Some((n2, s2)) = inode::split_attr_name(&full) else {
                return Err(refuse("the file has attributes in an unknown namespace"));
            };
            list.push((n2, s2.as_bytes().to_vec(), v));
        }
        let pos = list
            .iter()
            .position(|(n2, s2, _)| *n2 == ns && s2 == short.as_bytes());
        match (value, pos) {
            (Some(v), Some(i)) => list[i].2 = v.to_vec(),
            (Some(v), None) => list.push((ns, short.as_bytes().to_vec(), v.to_vec())),
            (None, Some(i)) => {
                list.remove(i);
            }
            (None, None) => return Err(FsError::NotFound(name.into())),
        }
        let area = inode::build_ext(&list, self.sb.e);
        let bs = self.sb.bsize;
        if area.len() as u64 > NXADDR as u64 * bs {
            return Err(refuse(
                "the attributes do not fit in the inode's attribute area",
            ));
        }
        let old = self.ext_runs(&d)?;
        let size = area.len() as u64;
        let mut pieces = Vec::new();
        let mut off = 0u64;
        while off < size {
            let n = self.sb.numfrags(bs.min(size - off));
            pieces.push((off, n));
            off += bs;
        }
        self.check_space(pieces.iter().map(|p| p.1).sum())?;
        let pref = d.ino / self.sb.ipg;
        let mut addrs = Vec::new();
        for &(_, n) in &pieces {
            addrs.push(self.alloc_frags(pref, n)?);
        }
        self.commit_cgs()?;
        for (k, &(off, n)) in pieces.iter().enumerate() {
            let mut buf = vec![0u8; (n * self.sb.fsize) as usize];
            let end = (off + bs).min(size);
            buf[..(end - off) as usize].copy_from_slice(&area[off as usize..end as usize]);
            self.write_raw(addrs[k] * self.sb.fsize, &buf)?;
        }
        self.flush()?;
        let old_frags: u64 = old.iter().map(|r| r.frags).sum();
        let new_frags: u64 = pieces.iter().map(|p| p.1).sum();
        for i in 0..NXADDR {
            d.set_extb(i, addrs.get(i).copied().unwrap_or(0));
        }
        d.set_extsize(size as u32);
        let blocks = d.blocks().saturating_add(new_frags * self.sb.fsize / 512)
            .checked_sub(old_frags * self.sb.fsize / 512)
            .ok_or_else(|| {
                FsError::Corrupt("the inode counts fewer blocks than its attribute area".into())
            })?;
        d.set_blocks(blocks);
        d.set_ctime(now());
        self.write_inode(&mut d)?;
        self.flush()?;
        self.free_runs(&old)?;
        self.commit_cgs()
    }

    // ---- removal ------------------------------------------------------

    /// Drops one link of inode `ino` (its name is already gone): the count
    /// goes down, or the inode is cleared and its space released.
    pub(super) fn drop_link(&mut self, ino: u64) -> Result<()> {
        let mut d = self.read_inode(ino)?;
        // cleared already: a damaged volume had a second name for it
        if d.mode() == 0 {
            return Ok(());
        }
        if d.nlink() > 1 && !d.is_dir() {
            let t = now();
            self.stamp_inode(ino, t, |x| x.set_nlink(x.nlink() - 1))?;
            return self.flush();
        }
        if d.flags() & inode::SF_SNAPSHOT != 0 {
            // the last name of a snapshot: it leaves the list first
            self.snap_unhook(&mut d)?;
            d = self.read_inode(ino)?;
        }
        let mut runs = self.blocks_of(&d)?;
        runs.extend(self.ext_runs(&d)?);
        let was_dir = d.is_dir();
        // FreeBSD keeps the generation number of a freed inode.
        let mut z = Dinode::new(&self.sb, ino, vec![0u8; self.sb.isize as usize]);
        z.set_gen(d.generation());
        self.write_inode(&mut z)?;
        self.flush()?;
        self.free_runs(&runs)?;
        self.free_inode(ino, was_dir)?;
        self.commit_cgs()
    }

    /// Removes the name `r` (in `parent`) of a file, link or empty folder.
    fn remove_one(&mut self, parent: u64, r: &Dirent) -> Result<()> {
        let ino = u64::from(r.ino);
        let d = self.read_inode(ino)?;
        self.remove_entry(parent, r)?;
        if d.is_dir() {
            self.drop_link(ino)?;
            // ".." no longer counts toward the parent.
            self.update_inode(parent, |p| p.set_nlink(p.nlink().saturating_sub(1)))?;
            self.flush()
        } else {
            self.drop_link(ino)
        }
    }

    /// Checks a whole tree before a recursive delete, so a refusal comes
    /// before the first entry is gone. The folders still to look at are on
    /// the heap: a deep tree does not run out of call stack.
    fn check_tree(&self, top: &Dinode) -> Result<()> {
        let mut below = Vec::new();
        let mut open = vec![(top.clone(), 0u32)];
        while let Some((d, depth)) = open.pop() {
            if depth > MAX_DIR_DEPTH {
                return Err(FsError::Corrupt("directory tree too deep".into()));
            }
            for r in self.dir_entries(&d)? {
                if r.name == b"." || r.name == b".." {
                    continue;
                }
                let c = self.read_inode(u64::from(r.ino))?;
                if protected(&c) {
                    return Err(refuse(&format!(
                        "'{}' is marked immutable or append-only",
                        String::from_utf8_lossy(&r.name)
                    )));
                }
                if c.is_dir() {
                    Self::check_can_remove(&c)?;
                    below.push((c, depth + 1));
                }
            }
            open.extend(below.drain(..).rev());
        }
        Ok(())
    }

    /// Empties the folder `top`, the deepest folders first.
    fn delete_tree(&mut self, top: u64) -> Result<()> {
        // (folder, its name in the folder before it in the list)
        let mut open: Vec<(u64, Option<Dirent>)> = vec![(top, None)];
        while let Some(&(dir, _)) = open.last() {
            let d = self.read_inode(dir)?;
            let next = self
                .dir_entries(&d)?
                .into_iter()
                .find(|r| r.name != b"." && r.name != b"..");
            if let Some(r) = next {
                let c = self.read_inode(u64::from(r.ino))?;
                if !c.is_dir() {
                    self.remove_one(dir, &r)?;
                } else if open.len() > MAX_DIR_DEPTH as usize || open.iter().any(|o| o.0 == c.ino) {
                    return Err(FsError::Corrupt("directory tree too deep".into()));
                } else {
                    open.push((c.ino, Some(r)));
                }
            } else if let Some((_, Some(r))) = open.pop()
                && let Some(&(parent, _)) = open.last()
            {
                self.remove_one(parent, &r)?;
            }
        }
        Ok(())
    }

    pub(super) fn delete_path(&mut self, path: &str, recursive: bool) -> Result<()> {
        self.op(path, |fs| {
            let (parent_path, name) = parent_of(path)?;
            let parent = fs.dir_at(&parent_path)?;
            let r = fs
                .find_in_dir(&parent, &name)?
                .ok_or_else(|| FsError::NotFound(path.into()))?;
            if r.name == b"." || r.name == b".." {
                return Err(refuse("invalid name"));
            }
            Self::check_can_remove(&parent)?;
            let t = fs.read_inode(u64::from(r.ino))?;
            if protected(&t) {
                return Err(refuse("the entry is marked immutable or append-only"));
            }
            if t.is_dir() {
                let empty = fs
                    .dir_entries(&t)?
                    .iter()
                    .all(|c| c.name == b"." || c.name == b"..");
                if !empty {
                    if !recursive {
                        return Err(refuse(crate::refusal::FOLDER_NOT_EMPTY));
                    }
                    Self::check_can_remove(&t)?;
                    fs.check_tree(&t)?;
                    fs.delete_tree(t.ino)?;
                }
            }
            fs.remove_one(parent.ino, &r)
        })
    }

    // ---- rename -------------------------------------------------------

    /// The entry of the old name, looked up again in the (re-read) source
    /// folder, since earlier steps of a rename move entries around.
    fn find_src_entry(&self, sp_ino: u64, sname: &str) -> Result<Dirent> {
        self.find_in_dir(&self.read_inode(sp_ino)?, sname)?
            .ok_or_else(|| FsError::Corrupt("the old name vanished".into()))
    }

    /// Renames or moves. With `over`, a file or link at the destination is
    /// replaced (its name is retargeted in one write, so a cut leaves the
    /// old file or the new one; the old file's space is released after, and
    /// a cut may only leak it). Without `over` an existing destination is
    /// refused.
    pub(super) fn rename_in(&mut self, from: &str, to: &str, over: bool) -> Result<()> {
        let (sp_path, sname) = parent_of(from)?;
        let (dp_path, dname) = parent_of(to)?;
        dir::check_name(&dname)?;
        let sp = self.dir_at(&sp_path)?;
        let sr = self
            .find_in_dir(&sp, &sname)?
            .ok_or_else(|| FsError::NotFound(from.into()))?;
        if sr.name == b"." || sr.name == b".." {
            return Err(refuse("invalid name"));
        }
        let s = self.read_inode(u64::from(sr.ino))?;
        let dp = self.dir_at(&dp_path)?;
        Self::check_can_remove(&sp)?;
        Self::check_can_add(&dp)?;
        if protected(&s) {
            return Err(refuse("the entry is marked immutable or append-only"));
        }
        let existing = self.find_in_dir(&dp, &dname)?;
        if existing.is_some() && !over {
            return Err(refuse(&format!("'{dname}' already exists")));
        }
        if s.is_dir() {
            // The destination must not be inside what moves.
            let mut at = dp.ino;
            let mut reached_root = false;
            let mut seen = std::collections::HashSet::new();
            for _ in 0..MAX_ANCESTORS {
                // a loop of ".." entries ends at its first repetition
                if !seen.insert(at) {
                    break;
                }
                if at == s.ino {
                    return Err(refuse("a folder cannot be moved into itself"));
                }
                if at == super::ROOT_INO {
                    reached_root = true;
                    break;
                }
                let here = self.read_inode(at)?;
                at = self
                    .find_in_dir(&here, "..")?
                    .map(|r| u64::from(r.ino))
                    .ok_or_else(|| FsError::Corrupt("folder without a parent".into()))?;
            }
            if !reached_root {
                return Err(FsError::Corrupt("the folder tree has a loop".into()));
            }
        }
        if let Some(x) = &existing {
            if u64::from(x.ino) == s.ino {
                // Two names of one file: POSIX leaves both alone.
                return Ok(());
            }
            let t = self.read_inode(u64::from(x.ino))?;
            if protected(&t) {
                return Err(refuse("the target is marked immutable or append-only"));
            }
            if t.is_dir() || s.is_dir() {
                return Err(refuse(match (s.is_dir(), t.is_dir()) {
                    (true, false) => crate::refusal::FOLDER_OVER_FILE,
                    (false, true) => crate::refusal::FILE_OVER_FOLDER,
                    _ if !self
                        .dir_entries(&t)?
                        .iter()
                        .all(|c| c.name == b"." || c.name == b"..") =>
                    {
                        crate::refusal::FOLDER_OVER_FULL
                    }
                    _ => "a folder cannot replace another folder on UFS (not supported)",
                }));
            }
            Self::check_can_remove(&dp)?;
        }
        if s.is_dir() {
            if dp.ino != sp.ino && dp.nlink() >= LINK_MAX {
                return Err(refuse("too many folders in the target folder"));
            }
        } else if s.nlink() >= LINK_MAX {
            return Err(refuse("too many links to the file"));
        }
        if existing.is_none() {
            self.check_space(self.dir_growth())?;
        }
        let dtype = inode::dtype(s.mode());
        let mv = Move { sp: &sp, dp: &dp, s: &s, sname: &sname, dname: &dname, dtype, t: now() };
        if !s.is_dir() {
            return self.rename_file_in(&mv, existing);
        }
        self.rename_dir_in(&mv)
    }

    /// Renames a file: it counts its new name before it appears, then the old
    /// name goes.
    fn rename_file_in(&mut self, mv: &Move, existing: Option<Dirent>) -> Result<()> {
        let Move { sp, dp, s, sname, dname, dtype, t } = *mv;
        if let Some(x) = &existing {
            let sr = self.find_src_entry(sp.ino, sname)?;
            if sp.ino == dp.ino && self.replace_same_chunk(dp.ino, x, &sr, dtype)? {
                // One write did it all; the link count of the moved
                // file is unchanged (one name replaced another).
                self.stamp_inode(s.ino, t, |_| {})?;
                self.flush()?;
                self.drop_link(u64::from(x.ino))?;
                return Ok(());
            }
        }
        // The file counts its new name before it appears.
        self.update_inode(s.ino, |x| x.set_nlink(x.nlink() + 1))?;
        self.flush()?;
        match &existing {
            Some(x) => self.retarget_entry(dp.ino, x, s.ino, dtype)?,
            None => self.add_entry(dp.ino, dname, s.ino, dtype)?,
        }
        let sr = self.find_src_entry(sp.ino, sname)?;
        self.remove_entry(sp.ino, &sr)?;
        self.stamp_inode(s.ino, t, |x| x.set_nlink(x.nlink() - 1))?;
        self.flush()?;
        if let Some(x) = existing {
            self.drop_link(u64::from(x.ino))?;
        }
        Ok(())
    }

    /// Renames a folder: within one parent a new name and the loss of the
    /// old; across parents the new parent counts it first, then the name
    /// appears, ".." follows, the old name goes, and only then does the old
    /// parent lose the count.
    fn rename_dir_in(&mut self, mv: &Move) -> Result<()> {
        let Move { sp, dp, s, sname, dname, dtype, t } = *mv;
        if sp.ino == dp.ino {
            self.add_entry(dp.ino, dname, s.ino, dtype)?;
            let sr = self.find_src_entry(sp.ino, sname)?;
            return self.remove_entry(sp.ino, &sr);
        }
        // A folder changing parent: the new parent counts it first, then
        // the name appears, ".." follows, the old name goes, and only then
        // does the old parent lose the count.
        self.update_inode(dp.ino, |x| x.set_nlink(x.nlink() + 1))?;
        self.flush()?;
        self.add_entry(dp.ino, dname, s.ino, dtype)?;
        let sd = self.read_inode(s.ino)?;
        let dotdot = self
            .dir_entries(&sd)?
            .into_iter()
            .find(|r| r.name == b"..")
            .ok_or_else(|| FsError::Corrupt("folder without '..'".into()))?;
        self.retarget_entry(s.ino, &dotdot, dp.ino, inode::dtype(IFDIR))?;
        let depth = self.read_inode(dp.ino)?.dirdepth().saturating_add(1).min(63);
        self.stamp_inode(s.ino, t, |x| x.set_dirdepth(depth))?;
        self.flush()?;
        let sr = self.find_src_entry(sp.ino, sname)?;
        self.remove_entry(sp.ino, &sr)?;
        self.update_inode(sp.ino, |x| x.set_nlink(x.nlink().saturating_sub(1)))?;
        self.flush()
    }
}
