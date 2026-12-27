//! Judging and copying the data of a deleted file, one file extent item at a
//! time, always the same way (the search and the copy call the same code):
//!
//! - an extent that is still allocated now as the very extent the item
//!   names (same address, same size, an allocation no newer than the item)
//!   is referenced by a live file or snapshot and, being copy-on-write,
//!   unchanged: *good*;
//! - an extent whose range another allocation took is *lost* (only the
//!   sectors the other allocation covers; the rest is judged on);
//! - an extent whose range is free now can only be believed through its
//!   checksums (the checksum tree as it is, the checksum trees of the backup
//!   roots, checksum leaves found in free metadata): a sector whose bytes
//!   match is *good*, one that does not is *lost*, one without a checksum is
//!   *unchecked* (readable, nothing proves it is unchanged).

use crate::disk::lax::le64;
use super::tree::{Body, Ext, Root, KEY_EXTENT_ITEM, KEY_METADATA_ITEM};
use super::*;
use crate::undel_core::WriteReport;
use std::sync::Arc;

/// How much of a stretch of a file can be believed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Piece {
    /// A hole, or space promised and never written: reads as zeros.
    Hole,
    /// Proven: still allocated as it was, or every checksum matches.
    Good,
    /// Readable, but nothing proves it is unchanged.
    Unchecked,
    /// Taken by something else, or damaged, or not readable.
    Lost,
}

/// Bytes read at a time.
const CHUNK: u64 = 1 << 20;
/// Largest compressed extent (and its plain size) read.
const MAX_PACKED: u64 = data::MAX_EXPANDED as u64;
/// Largest file written back.
pub(super) const MAX_FILE: u64 = 1 << 44;

/// Checksums found in leaves of free metadata space: (first byte covered,
/// generation of the leaf, the checksums).
#[derive(Default)]
pub(super) struct SumIndex {
    pub items: Vec<(u64, u64, Vec<u8>)>,
    pub max_len: u64,
}

impl SumIndex {
    pub fn push(&mut self, start: u64, gn: u64, sums: &[u8], sector: u64, size: usize) {
        let len = (sums.len() / size.max(1)) as u64 * sector;
        self.max_len = self.max_len.max(len);
        self.items.push((start, gn, sums.to_vec()));
    }

    pub fn sort(&mut self) {
        self.items.sort_by_key(|(s, g, _)| (*s, *g));
    }

    fn sums(&self, a: u64, n: usize, sector: u64, size: usize) -> Vec<Option<[u8; 32]>> {
        let mut out = vec![None; n];
        let mut best = vec![0u64; n];
        let end = a.saturating_add(n as u64 * sector);
        let from = self.items.partition_point(|(s, _, _)| *s < a.saturating_sub(self.max_len));
        for (start, gn, d) in &self.items[from..] {
            if *start >= end {
                break;
            }
            for (i, one) in d.chunks_exact(size).enumerate() {
                let at = start.saturating_add(i as u64 * sector);
                if at < a || at >= end || !(at - a).is_multiple_of(sector) {
                    continue;
                }
                let k = ((at - a) / sector) as usize;
                if out[k].is_none() || *gn > best[k] {
                    let mut s = [0u8; 32];
                    s[..size].copy_from_slice(one);
                    out[k] = Some(s);
                    best[k] = *gn;
                }
            }
        }
        out
    }
}

/// Where the proof for the data of a candidate comes from.
#[derive(Default)]
pub(super) struct Judge {
    /// The extent tree as it is now (None: allocation cannot be judged).
    pub extent: Option<Root>,
    /// The checksum tree as it is now.
    pub csum: Option<Root>,
    /// The checksum trees of earlier commits, newest first.
    pub old_csums: Vec<Root>,
    /// Checksums found in free metadata.
    pub index: Option<Arc<SumIndex>>,
    /// The file is read where it is live (a snapshot): in place writes are
    /// what the snapshot holds now.
    pub live: bool,
}

/// What a deleted file needs to be copied again.
pub(super) struct Payload {
    pub size: u64,
    pub exts: Vec<Ext>,
    pub judge: Arc<Judge>,
    pub nodatacow: bool,
}

/// What the extent tree says of a range.
struct Alloc {
    /// The extent of the item is allocated, as it was.
    alive: bool,
    /// Ranges of other allocations inside the used range.
    taken: Vec<(u64, u64)>,
}

/// What judging one extent item works with.
#[derive(Clone, Copy)]
struct Cx<'a> {
    j: &'a Judge,
    p: &'a Payload,
    e: &'a Ext,
    alloc: &'a Alloc,
    alive: AliveData,
}

/// What is done with the data of extents that are still allocated.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum AliveData {
    Read,
    Skip,
}

/// The sink of [`BtrfsFs::extent_pieces`]: file offset, the bytes (empty
/// when none were read), how many bytes the stretch covers, and what it is.
/// Answering `false` stops.
pub(super) type Sink<'a> = &'a mut dyn FnMut(u64, &[u8], u64, Piece) -> bool;

impl BtrfsFs {
    fn sector(&self) -> u64 {
        u64::from(self.sector_size.max(512))
    }

    /// The extent items that touch `[start, end)`: (first byte, length,
    /// generation, flags, key type).
    fn extent_items_in(&self, root: Root, start: u64, end: u64) -> Vec<(u64, u64, u64, u64, u8)> {
        let node = u64::from(self.node_size);
        let len_of = |k: &DiskKey| if k.typ == KEY_EXTENT_ITEM { k.offset } else { node };
        let mut out = Vec::new();
        let is_extent = |k: &DiskKey| k.typ == KEY_EXTENT_ITEM || k.typ == KEY_METADATA_ITEM;
        let mut key = (start, KEY_METADATA_ITEM, u64::MAX);
        for _ in 0..4 {
            match self.seek_le(root, key) {
                Some((k, d)) if is_extent(&k) => {
                    if k.objectid < start && k.objectid.saturating_add(len_of(&k)) > start && d.len() >= 24 {
                        out.push((k.objectid, len_of(&k), le64(&d, 8), le64(&d, 16), k.typ));
                    }
                    break;
                }
                Some((k, _)) if k.typ > KEY_METADATA_ITEM => key = (k.objectid, KEY_METADATA_ITEM, u64::MAX),
                Some((k, _)) if k.typ > 0 => key = (k.objectid, k.typ - 1, u64::MAX),
                Some((k, _)) if k.objectid > 0 => key = (k.objectid - 1, u8::MAX, u64::MAX),
                _ => break,
            }
        }
        let (items, _) = self.items_in(root, (start, 0, 0), (end, 0, 0));
        for (k, d) in items {
            if is_extent(&k) && d.len() >= 24 {
                out.push((k.objectid, len_of(&k), le64(&d, 8), le64(&d, 16), k.typ));
            }
        }
        out
    }

    fn alloc_state(&self, j: &Judge, e: &Ext, used: (u64, u64)) -> Alloc {
        let mut a = Alloc { alive: false, taken: Vec::new() };
        let (Some(root), Body::Data { bytenr, disk_len, .. }) = (j.extent, &e.body) else {
            return a;
        };
        for (start, len, gn, flags, typ) in self.extent_items_in(root, *bytenr, bytenr.saturating_add(*disk_len)) {
            if start == *bytenr && len == *disk_len && typ == KEY_EXTENT_ITEM && flags & 1 != 0 && gn <= e.gn {
                a.alive = true;
            } else if start < used.1 && start.saturating_add(len) > used.0 {
                a.taken.push((start, start.saturating_add(len)));
            }
        }
        if a.alive {
            a.taken.clear();
        }
        a
    }

    /// The checksums of `n` sectors from `a` in one checksum tree.
    fn sums_in(&self, root: Root, a: u64, n: usize) -> Vec<Option<[u8; 32]>> {
        let mut out = vec![None; n];
        let Some(csum) = self.csum else {
            return out;
        };
        let (sector, size) = (self.sector(), csum.size());
        let cover = u64::from(self.node_size) / size as u64 * sector;
        let end = a.saturating_add(n as u64 * sector);
        let (items, _) = self.items_in(
            root,
            (EXTENT_CSUM_OBJECTID, KEY_EXTENT_CSUM, a.saturating_sub(cover)),
            (EXTENT_CSUM_OBJECTID, KEY_EXTENT_CSUM, end),
        );
        for (key, d) in items {
            for (i, one) in d.chunks_exact(size).enumerate() {
                let at = key.offset.saturating_add(i as u64 * sector);
                if at < a || at >= end || !(at - a).is_multiple_of(sector) {
                    continue;
                }
                let mut s = [0u8; 32];
                s[..size].copy_from_slice(one);
                out[((at - a) / sector) as usize] = Some(s);
            }
        }
        out
    }

    /// Checks the sectors of `buf` (starting at `a`) that `todo` marks, and
    /// settles `pieces`. `alive`: only the checksum tree as it is is asked,
    /// and a sector without a checksum stays good. A sector whose bytes
    /// do not match is read again from the other copies of the chunk.
    fn classify(&self, j: &Judge, a: u64, buf: &mut [u8], pieces: &mut [Piece], todo: &[bool], alive: bool) {
        let Some(csum) = self.csum else {
            for (p, t) in pieces.iter_mut().zip(todo) {
                if *t {
                    *p = if alive { Piece::Good } else { Piece::Unchecked };
                }
            }
            return;
        };
        let (sector, size) = (self.sector(), csum.size());
        let n = pieces.len();
        let mut found: Vec<Option<[u8; 32]>> = vec![None; n];
        let mut take = |sums: Vec<Option<[u8; 32]>>| {
            for (f, s) in found.iter_mut().zip(sums) {
                if f.is_none() {
                    *f = s;
                }
            }
        };
        if let Some(root) = j.csum {
            take(self.sums_in(root, a, n));
        }
        if !alive {
            for &root in &j.old_csums {
                take(self.sums_in(root, a, n));
            }
            if let Some(idx) = &j.index {
                take(idx.sums(a, n, sector, size));
            }
        }
        for i in (0..n).filter(|&i| todo[i]) {
            let at = a + i as u64 * sector;
            let piece = &mut buf[i * sector as usize..(i + 1) * sector as usize];
            pieces[i] = match &found[i] {
                None if alive => Piece::Good,
                None => Piece::Unchecked,
                Some(s) if csum.matches(s, piece) => Piece::Good,
                Some(s) => {
                    if self.good_copy(at, piece, |p| csum.matches(s, p)).unwrap_or(false) { Piece::Good } else { Piece::Lost }
                }
            };
        }
    }

    /// Goes through the content of one file extent item in chunks and tells
    /// `sink` what each stretch is. `AliveData::Read`: read (and, where a
    /// checksum exists, check) the data of extents that are still
    /// allocated; the search leaves them unread. Returns `false` when the
    /// sink stopped it.
    pub(super) fn extent_pieces(&self, j: &Judge, p: &Payload, e: &Ext, alive: AliveData, sink: Sink<'_>) -> bool {
        let left = p.size.saturating_sub(e.off);
        if left == 0 {
            return true;
        }
        let sector = self.sector();
        match &e.body {
            Body::Inline(raw) => {
                let plain;
                let content = if e.comp == 0 {
                    Some(&raw[..])
                } else {
                    plain = data::decompress(e.comp, raw, e.ram.min(MAX_PACKED) as usize, sector as usize).ok();
                    plain.as_deref()
                };
                let n = left.min(e.ram);
                match content {
                    Some(c) if c.len() as u64 >= n => sink(e.off, &c[..n as usize], n, Piece::Good),
                    _ => sink(e.off, &[], n, Piece::Lost),
                }
            }
            Body::Unreadable => sink(e.off, &[], left.min(e.ram.max(sector)), Piece::Lost),
            Body::Data { prealloc, bytenr, disk_len, skip, num } => {
                let num = (*num).min(left);
                if *prealloc || *bytenr == 0 {
                    return sink(e.off, &[], num, Piece::Hole);
                }
                if e.comp == 0 {
                    let used = (bytenr.saturating_add(*skip), bytenr.saturating_add(*skip).saturating_add(num));
                    // Whole sectors only; the file size cuts the last one. An
                    // item cannot use more than its extent holds, and no
                    // extent is near 1 GiB.
                    if used.0 % sector != 0 || *skip % sector != 0 || num > disk_len.saturating_sub(*skip) || *disk_len > 1 << 30 {
                        return sink(e.off, &[], num, Piece::Lost);
                    }
                    let alloc = self.alloc_state(j, e, used);
                    self.plain_pieces(&Cx { j, p, e, alloc: &alloc, alive }, used.0, num, sink)
                } else {
                    let alloc = self.alloc_state(j, e, (*bytenr, bytenr.saturating_add(*disk_len)));
                    self.packed_pieces(&Cx { j, p, e, alloc: &alloc, alive }, sink)
                }
            }
        }
    }

    fn plain_pieces(&self, cx: &Cx<'_>, disk: u64, num: u64, sink: Sink<'_>) -> bool {
        let (sector, alloc) = (self.sector(), cx.alloc);
        let trusted = alloc.alive && (cx.j.live || !cx.p.nodatacow);
        let mut at = 0u64;
        while at < num {
            let len = (num - at).min(CHUNK);
            let n = len.div_ceil(sector) as usize;
            let a = disk.saturating_add(at);
            let mut pieces = vec![Piece::Lost; n];
            let mut todo = vec![false; n];
            for i in 0..n {
                let (s, t) = (a.saturating_add(i as u64 * sector), a.saturating_add((i as u64 + 1) * sector));
                if alloc.taken.iter().any(|&(x, y)| x < t && y > s) {
                    continue;
                }
                if alloc.alive && !trusted {
                    pieces[i] = Piece::Unchecked;
                } else if alloc.alive && cx.alive == AliveData::Skip {
                    pieces[i] = Piece::Good;
                } else {
                    todo[i] = true;
                }
            }
            let mut buf = Vec::new();
            let any_todo = todo.iter().any(|t| *t);
            if any_todo || (cx.alive == AliveData::Read && pieces.iter().any(|p| *p != Piece::Lost)) {
                buf = vec![0u8; n * sector as usize];
                if self.read_logical(a, &mut buf).is_err() {
                    pieces.iter_mut().for_each(|p| *p = Piece::Lost);
                    todo.iter_mut().for_each(|t| *t = false);
                    buf.clear();
                }
            }
            if todo.iter().any(|t| *t) {
                self.classify(cx.j, a, &mut buf, &mut pieces, &todo, alloc.alive);
            }
            // The sectors are reported in runs of the same kind.
            let mut i = 0;
            while i < n {
                let mut k = i + 1;
                while k < n && pieces[k] == pieces[i] {
                    k += 1;
                }
                let from = i as u64 * sector;
                let upto = (k as u64 * sector).min(len);
                let data: &[u8] = if buf.is_empty() || pieces[i] == Piece::Lost {
                    &[]
                } else {
                    &buf[from as usize..upto as usize]
                };
                if !sink(cx.e.off + at + from, data, upto - from, pieces[i]) {
                    return false;
                }
                i = k;
            }
            at += len;
        }
        true
    }

    fn packed_pieces(&self, cx: &Cx<'_>, sink: Sink<'_>) -> bool {
        let Cx { j, p, e, alloc, alive } = *cx;
        let Body::Data { bytenr, disk_len, skip, num, .. } = &e.body else {
            return true;
        };
        let sector = self.sector();
        let num = (*num).min(p.size.saturating_sub(e.off));
        let trusted = alloc.alive && (j.live || !p.nodatacow);
        let lost = !alloc.taken.is_empty() || *disk_len == 0 || *disk_len > MAX_PACKED || disk_len % sector != 0 || e.ram > MAX_PACKED;
        if lost {
            return sink(e.off, &[], num, Piece::Lost);
        }
        if alloc.alive && alive == AliveData::Skip {
            let piece = if trusted { Piece::Good } else { Piece::Unchecked };
            return sink(e.off, &[], num, piece);
        }
        let n = (*disk_len / sector) as usize;
        let mut buf = vec![0u8; *disk_len as usize];
        if self.read_logical(*bytenr, &mut buf).is_err() {
            return sink(e.off, &[], num, Piece::Lost);
        }
        let mut pieces = vec![Piece::Lost; n];
        self.classify(j, *bytenr, &mut buf, &mut pieces, &vec![true; n], alloc.alive);
        let mut piece = if pieces.contains(&Piece::Lost) {
            Piece::Lost
        } else if pieces.contains(&Piece::Unchecked) {
            Piece::Unchecked
        } else {
            Piece::Good
        };
        if alloc.alive && !trusted && piece == Piece::Good {
            piece = Piece::Unchecked;
        }
        if piece == Piece::Lost {
            return sink(e.off, &[], num, Piece::Lost);
        }
        let plain = data::decompress(e.comp, &buf, e.ram as usize, sector as usize).ok();
        let part = plain.as_deref().and_then(|d| d.get(*skip as usize..(*skip).checked_add(num)? as usize));
        match part {
            Some(d) => sink(e.off, d, num, piece),
            None => sink(e.off, &[], num, Piece::Lost),
        }
    }

    /// Writes the content of a deleted file; stretches that are lost are
    /// left as zeros and counted (in sectors).
    pub(super) fn write_payload(
        &self,
        p: &Payload,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        use std::io::{Seek, SeekFrom, Write};
        let mut rep = WriteReport::default();
        // a candidate read from stale metadata can claim any size
        if p.size > MAX_FILE {
            return Err(FsError::Corrupt(format!("implausible file size ({} bytes)", p.size)));
        }
        file.set_len(p.size).map_err(FsError::Io)?;
        let sector = self.sector();
        let mut failure: Option<std::io::Error> = None;
        for e in &p.exts {
            let go = self.extent_pieces(&p.judge, p, e, AliveData::Read, &mut |off, data, len, piece| {
                if cancel() {
                    rep.cancelled = true;
                    return false;
                }
                match piece {
                    Piece::Hole => {}
                    Piece::Lost => rep.zero_blocks += len.div_ceil(sector),
                    Piece::Good | Piece::Unchecked => {
                        if let Err(err) = file.seek(SeekFrom::Start(off)).and_then(|_| file.write_all(data)) {
                            failure = Some(err);
                            return false;
                        }
                        rep.written += data.len() as u64;
                        done(data.len() as u64);
                    }
                }
                true
            });
            if let Some(err) = failure {
                return Err(FsError::Io(err));
            }
            if !go {
                break;
            }
        }
        Ok(rep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_checksum_wins() {
        let mut idx = SumIndex::default();
        idx.push(8192, 5, &[1, 1, 1, 1, 2, 2, 2, 2], 4096, 4);
        idx.push(12288, 9, &[3, 3, 3, 3], 4096, 4);
        idx.sort();
        let s = idx.sums(4096, 4, 4096, 4);
        assert!(s[0].is_none());
        assert_eq!(&s[1].expect("sector 1")[..4], &[1, 1, 1, 1]);
        assert_eq!(&s[2].expect("sector 2")[..4], &[3, 3, 3, 3]);
        assert!(s[3].is_none());
    }
}
