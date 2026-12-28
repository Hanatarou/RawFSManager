//! VHD images (Microsoft Virtual PC / Hyper-V, "Virtual Hard Disk Image
//! Format Specification 1.0"): fixed, dynamic (block table and sector
//! bitmaps) and differencing disks, read and written.
//!
//! The helpers at the top (positional file I/O, the parent search, the error
//! text) are shared with the VHDX and VDI readers.
//!
//! Layout of a dynamic disk: footer copy (512), dynamic header (1024), block
//! table, blocks (sector bitmap + data), footer (512). New blocks are put
//! where the footer is, the table entry is written after the block is on the
//! disk, and the footer is rewritten last. When the footer at the end is
//! damaged (a cut in between) the copy at the start tells where the data
//! ends, so the next open can rewrite it.

pub(super) use crate::disk::lax::{be16, be32, be64};
use super::imgio::{DepthGuard, edge_span, percent_decode, utf16_text};
pub(super) use super::imgio::{read_exact_at, set_len, write_all_at};
use super::imgio::{pieces, sector_runs};
use crate::sync_util::unpoisoned;
use super::imgio::{Bitmaps, allow_parent, read_table, round_up};
use super::{Container, Probe, any_overlap};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) const PROBE: Probe = Probe {
    name: "VHD",
    extensions: &["vhd"],
    writable: true,
    open,
};

const NAME: &str = "VHD";
const SECTOR: u64 = 512;
const FOOTER_LEN: usize = 512;
const HEADER_LEN: usize = 1024;
const COOKIE: &[u8; 8] = b"conectix";
const SPARSE_COOKIE: &[u8; 8] = b"cxsparse";
const FIXED: u32 = 2;
const DYNAMIC: u32 = 3;
const DIFFERENCING: u32 = 4;
const FREE: u32 = 0xFFFF_FFFF;
const MIN_BLOCK: u64 = 512;
const MAX_BLOCK: u64 = 256 << 20;
/// Sector bitmaps kept in memory (the ones with unsaved bits stay).
const CACHE_SLOTS: usize = 32;

// ---- helpers shared with the other image formats ---------------------------

/// An `InvalidData` error whose text names the format and the reason.
pub(super) use super::imgio::bad;

/// Puts the name of the format in front of an I/O error (the kind stays).
pub(super) fn ctx(format: &'static str) -> impl Fn(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("{format}: {e}"))
}

/// Opens the image file, for writing when asked.
pub(super) fn open_file(path: &Path, write: bool) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(write)
        .open(path)
}

/// The parent image named by `hints` (Windows or Unix paths, absolute or
/// relative to the child): the path as written, or its file name next to the
/// child. `None` when no candidate is a file.
pub(super) fn locate_parent(child: &Path, hints: &[String]) -> Option<PathBuf> {
    let dir = child.parent().unwrap_or_else(|| Path::new(""));
    for hint in hints {
        let text = hint.trim_matches(|c: char| c == '\0' || c.is_whitespace());
        let text = text.replace('\\', "/");
        if text.is_empty() {
            continue;
        }
        let p = Path::new(&text);
        let direct = if p.is_absolute() {
            p.to_path_buf()
        } else {
            dir.join(p)
        };
        if !super::imgio::is_network_path(&text) && direct.is_file() {
            return Some(direct);
        }
        let name = text.rsplit('/').next().unwrap_or("");
        let beside = dir.join(name);
        if !name.is_empty() && beside.is_file() {
            return Some(beside);
        }
    }
    None
}

/// The error of a differencing image whose parent cannot be found.
pub(super) fn parent_missing(format: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{format}: the parent image of this differencing image is missing"),
    )
}

/// Reads the parent's data into `buf`; what the parent does not have (its
/// end, or no parent at all) is zeros.
pub(super) fn read_parent_or_zero(
    parent: Option<&dyn Container>,
    offset: u64,
    buf: &mut [u8],
) -> io::Result<()> {
    let n = match parent {
        Some(p) => p.read_at(offset, buf)?,
        None => 0,
    };
    buf[n..].fill(0);
    Ok(())
}

// ---- the VHD format ---------------------------------------------------------

/// The ones' complement checksum of the footer or the header (the checksum
/// field counts as zero).
fn checksum(b: &[u8], at: usize) -> u32 {
    let mut sum = 0u32;
    for (i, &x) in b.iter().enumerate() {
        if !(at..at + 4).contains(&i) {
            sum = sum.wrapping_add(u32::from(x));
        }
    }
    !sum
}

struct Footer {
    raw: [u8; FOOTER_LEN],
    kind: u32,
    size: u64,
    data_offset: u64,
    timestamp: u32,
    id: [u8; 16],
}

/// The footer in `raw` when its cookie and checksum are right.
fn parse_footer(raw: &[u8; FOOTER_LEN]) -> Option<Footer> {
    if &raw[..8] != COOKIE || be32(raw, 64) != checksum(raw, 64) {
        return None;
    }
    let mut size = be64(raw, 48) & !(SECTOR - 1);
    if size == 0 {
        // Tolerant like qemu: the geometry gives the size when the size
        // field is empty.
        let chs = u64::from(be16(raw, 56)) * u64::from(raw[58]) * u64::from(raw[59]);
        size = chs.saturating_mul(SECTOR);
    }
    let mut id = [0u8; 16];
    id.copy_from_slice(&raw[68..84]);
    Some(Footer {
        raw: *raw,
        kind: be32(raw, 60),
        size,
        data_offset: be64(raw, 16),
        timestamp: be32(raw, 24),
        id,
    })
}

/// What a dynamic or differencing disk adds to a fixed one.
struct Layout {
    table_offset: u64,
    block_size: u64,
    /// Bytes of the sector bitmap in front of a block (a whole number of
    /// sectors).
    bitmap_bytes: u64,
}

/// The dynamic header, checked.
struct DynHeader {
    raw: [u8; HEADER_LEN],
    block_size: u64,
    table_offset: u64,
    /// Entries of the block table the disk needs.
    needed: u64,
    /// Where the header and the table end.
    data_start: u64,
    table_end: u64,
}

impl DynHeader {
    fn read(file: &File, f: &Footer, len: u64) -> io::Result<DynHeader> {
        let hoff = f.data_offset;
        if !hoff.is_multiple_of(SECTOR) || hoff.saturating_add(HEADER_LEN as u64) > len {
            return Err(bad(NAME, "the dynamic header is outside the file"));
        }
        let mut h = [0u8; HEADER_LEN];
        read_exact_at(file, hoff, &mut h).map_err(ctx(NAME))?;
        if &h[..8] != SPARSE_COOKIE || be32(&h, 36) != checksum(&h, 36) {
            return Err(bad(NAME, "the dynamic header is damaged (checksum or cookie)"));
        }
        if be32(&h, 24) >> 16 != 1 {
            return Err(bad(NAME, "unsupported dynamic header version"));
        }
        let block_size = u64::from(be32(&h, 32));
        if !block_size.is_power_of_two() || !(MIN_BLOCK..=MAX_BLOCK).contains(&block_size) {
            return Err(bad(NAME, "invalid block size"));
        }
        let table_offset = be64(&h, 16);
        let max_entries = u64::from(be32(&h, 28));
        let needed = f.size.div_ceil(block_size);
        if needed > max_entries {
            return Err(bad(NAME, "the block table is smaller than the disk"));
        }
        let table_end = round_up(max_entries * 4, SECTOR).saturating_add(table_offset);
        if !table_offset.is_multiple_of(SECTOR) || table_offset < hoff + HEADER_LEN as u64 || table_end > len {
            return Err(bad(NAME, "the block table is outside the file"));
        }
        let data_start = round_up(table_end.max(hoff + HEADER_LEN as u64), SECTOR);
        Ok(DynHeader { raw: h, block_size, table_offset, needed, data_start, table_end })
    }
}

/// The block table, its blocks checked to lie in the file and apart, and
/// where the data ends: the footer at the end, or (after a cut) the end of the
/// last block.
fn read_bat(file: &File, h: &DynHeader, len: u64, recovered: bool, bitmap_bytes: u64) -> io::Result<(Vec<u32>, u64)> {
    let limit = if recovered { len } else { len - FOOTER_LEN as u64 };
    let block = bitmap_bytes + h.block_size;
    // more blocks in use than the file has room for must overlap
    let room = limit / block;
    let mut spans: Vec<u64> = Vec::new();
    let mut end = h.data_start;
    let bat = read_table(
        NAME,
        h.needed,
        4,
        |at, buf| read_exact_at(file, h.table_offset + at, buf).map_err(ctx(NAME)),
        |c| {
            let e = be32(c, 0);
            if e != FREE {
                let off = u64::from(e) * SECTOR;
                let stop = off + block;
                if off < h.table_end || stop > limit {
                    return Err(bad(NAME, "a block lies outside the file or over the tables"));
                }
                if spans.len() as u64 >= room {
                    return Err(bad(NAME, "two blocks overlap"));
                }
                spans.try_reserve(1).map_err(|_| bad(NAME, "the block table is too large for the memory there is"))?;
                spans.push(off);
                end = end.max(stop);
            }
            Ok(e)
        },
    )?;
    if any_overlap(&mut spans, |at| (at, block)) {
        return Err(bad(NAME, "two blocks overlap"));
    }
    Ok((bat, end))
}

struct State {
    /// Sector offsets of the blocks (`FREE` when not allocated).
    bat: Vec<u32>,
    /// Where the footer at the end of the file is (or goes).
    end: u64,
    bitmaps: Bitmaps<Vec<u8>>,
}

struct Vhd {
    file: File,
    writable: bool,
    kind: u32,
    size: u64,
    footer: [u8; FOOTER_LEN],
    id: [u8; 16],
    timestamp: u32,
    layout: Option<Layout>,
    parent: Option<Box<Vhd>>,
    state: Mutex<State>,
}

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    Ok(Vhd::open_path(path, write)?.map(|v| Box::new(v) as Box<dyn Container>))
}

/// Bytes of the sector bitmap of a block (one bit per sector).
fn bits_len(block_size: u64) -> usize {
    (block_size / SECTOR).div_ceil(8) as usize
}

impl Vhd {
    /// Opens `path` when it is a VHD; `Ok(None)` when it is not.
    fn open_path(path: &Path, write: bool) -> io::Result<Option<Vhd>> {
        let file = open_file(path, false)?;
        let len = file.metadata()?.len();
        if len < FOOTER_LEN as u64 {
            return Ok(None);
        }
        let mut head = [0u8; FOOTER_LEN];
        let mut tail = [0u8; FOOTER_LEN];
        read_exact_at(&file, 0, &mut head)?;
        read_exact_at(&file, len - FOOTER_LEN as u64, &mut tail)?;
        if &head[..8] != COOKIE && &tail[..8] != COOKIE {
            return Ok(None);
        }
        let (footer, recovered) = match (parse_footer(&tail), parse_footer(&head)) {
            (Some(f), _) => (f, false),
            (None, Some(f)) if f.kind != FIXED => (f, true),
            _ => return Err(bad(NAME, "the footer is damaged (checksum or cookie)")),
        };
        if be32(&footer.raw, 12) >> 16 != 1 {
            return Err(bad(NAME, "unsupported format version"));
        }
        if footer.size == 0 {
            return Err(bad(NAME, "the disk size is zero"));
        }
        let file = if write { open_file(path, true)? } else { file };
        let vhd = match footer.kind {
            FIXED => Self::fixed(file, &footer, len, write)?,
            DYNAMIC | DIFFERENCING => {
                Self::sparse(file, &footer, len, recovered, write, path)?
            }
            _ => return Err(bad(NAME, "unsupported disk type")),
        };
        Ok(Some(vhd))
    }

    fn fixed(file: File, f: &Footer, len: u64, write: bool) -> io::Result<Vhd> {
        if len < f.size.saturating_add(FOOTER_LEN as u64) {
            return Err(bad(NAME, "the file is shorter than the disk"));
        }
        Ok(Vhd {
            file,
            writable: write,
            kind: FIXED,
            size: f.size,
            footer: f.raw,
            id: f.id,
            timestamp: f.timestamp,
            layout: None,
            parent: None,
            state: Mutex::new(State {
                bat: Vec::new(),
                end: len - FOOTER_LEN as u64,
                bitmaps: Bitmaps::new(CACHE_SLOTS),
            }),
        })
    }

    fn sparse(
        file: File,
        f: &Footer,
        len: u64,
        recovered: bool,
        write: bool,
        path: &Path,
    ) -> io::Result<Vhd> {
        let h = DynHeader::read(&file, f, len)?;
        let block_size = h.block_size;
        let bitmap_bytes = round_up(bits_len(block_size) as u64, SECTOR);
        let table_offset = h.table_offset;
        let (bat, mut end) = read_bat(&file, &h, len, recovered, bitmap_bytes)?;
        if !recovered {
            end = len - FOOTER_LEN as u64;
        }
        let h = h.raw;
        let parent = if f.kind == DIFFERENCING {
            Some(Box::new(Self::open_parent(&file, &h, len, path)?))
        } else {
            None
        };
        let me = Vhd {
            file,
            writable: write,
            kind: f.kind,
            size: f.size,
            footer: f.raw,
            id: f.id,
            timestamp: f.timestamp,
            layout: Some(Layout {
                table_offset,
                block_size,
                bitmap_bytes,
            }),
            parent,
            state: Mutex::new(State {
                bat,
                end,
                bitmaps: Bitmaps::new(CACHE_SLOTS),
            }),
        };
        if write {
            if !end.is_multiple_of(SECTOR) {
                return Err(bad(NAME, "the end of the file is not sector aligned"));
            }
            if recovered {
                // A cut left no footer at the end: put it back.
                let mut st = unpoisoned(&me.state);
                me.write_footer(&mut st, end)?;
            }
        }
        Ok(me)
    }

    /// The parent named by the locators of the header, checked against the
    /// identifier and the time stamp the header remembers.
    fn open_parent(
        file: &File,
        h: &[u8; HEADER_LEN],
        len: u64,
        path: &Path,
    ) -> io::Result<Vhd> {
        let Some(_level) = DepthGuard::enter() else {
            return Err(bad(NAME, "the chain of parent images is too long"));
        };
        let mut hints = Vec::new();
        for i in 0..8 {
            let at = 576 + i * 24;
            let code = &h[at..at + 4];
            let dlen = u64::from(be32(h, at + 8));
            let doff = be64(h, at + 16);
            if dlen == 0 || dlen > 8192 || doff.saturating_add(dlen) > len {
                continue;
            }
            let mut data = vec![0u8; dlen as usize];
            read_exact_at(file, doff, &mut data).map_err(ctx(NAME))?;
            match code {
                b"W2ru" | b"W2ku" | b"Wi2r" | b"Wi2k" => hints.push(utf16_text(&data, false)),
                b"MacX" => hints.push(file_url(&data)),
                _ => {}
            }
        }
        // The name in the header is the last resort (next to the child).
        hints.push(utf16_text(&h[64..576], true));
        let Some(p) = locate_parent(path, &hints) else {
            return Err(parent_missing(NAME));
        };
        allow_parent(NAME, path, &p)?;
        let parent = Self::open_path(&p, false)?
            .ok_or_else(|| bad(NAME, "the parent image is not a VHD"))?;
        if parent.id[..] != h[40..56] || parent.timestamp != be32(h, 56) {
            return Err(bad(
                NAME,
                "the parent image is not the one this differencing image was made from",
            ));
        }
        Ok(parent)
    }

    /// Writes the footer at `end` and makes the file end with it.
    fn write_footer(&self, st: &mut State, end: u64) -> io::Result<()> {
        set_len(&self.file, end + FOOTER_LEN as u64).map_err(ctx(NAME))?;
        write_all_at(&self.file, end, &self.footer).map_err(ctx(NAME))?;
        st.end = end;
        Ok(())
    }

    fn layout(&self) -> io::Result<&Layout> {
        self.layout
            .as_ref()
            .ok_or_else(|| bad(NAME, "internal: the disk has no block table"))
    }

    /// Adds a block's bitmap to the cache, the oldest one making room.
    fn cache_bitmap(&self, st: &mut State, block: usize, bits: Vec<u8>) -> io::Result<usize> {
        if st.bitmaps.is_full() {
            self.save_bitmaps(st)?;
        }
        Ok(st.bitmaps.push(block as u64, bits))
    }

    /// The index in the bitmap cache of `block`'s sector bitmap.
    fn bitmap_slot(&self, st: &mut State, block: usize) -> io::Result<usize> {
        if let Some(i) = st.bitmaps.find(block as u64) {
            return Ok(i);
        }
        let l = self.layout()?;
        let mut bits = vec![0u8; bits_len(l.block_size)];
        read_exact_at(&self.file, u64::from(st.bat[block]) * SECTOR, &mut bits)
            .map_err(ctx(NAME))?;
        self.cache_bitmap(st, block, bits)
    }

    /// Reads `buf` at `offset` (inside the disk) from the blocks, the parent
    /// or zeros.
    fn read_locked(&self, st: &mut State, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let Some(l) = &self.layout else {
            return read_exact_at(&self.file, offset, buf).map_err(ctx(NAME));
        };
        let parent = self.parent.as_deref().map(|p| p as &dyn Container);
        for p in pieces(offset, buf.len(), l.block_size) {
            let (pos, boff, block) = (p.pos, p.within, p.index as usize);
            let chunk = &mut buf[p.range];
            let e = st.bat[block];
            let base = u64::from(e) * SECTOR + l.bitmap_bytes;
            if e == FREE {
                read_parent_or_zero(parent, pos, chunk)?;
            } else if self.kind == DYNAMIC {
                read_exact_at(&self.file, base + boff, chunk).map_err(ctx(NAME))?;
            } else {
                let slot = self.bitmap_slot(st, block)?;
                let bits = &st.bitmaps.slots[slot].data;
                for (run, present) in sector_runs(boff, chunk.len(), SECTOR, |s| sector_bit(bits, s)) {
                    let at = run.start as u64;
                    let part = &mut chunk[run];
                    if present {
                        read_exact_at(&self.file, base + boff + at, part).map_err(ctx(NAME))?;
                    } else {
                        read_parent_or_zero(parent, pos + at, part)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Writes the sector bitmaps that have unsaved bits (after the data they
    /// describe is on the disk).
    fn save_bitmaps(&self, st: &mut State) -> io::Result<()> {
        if !st.bitmaps.slots.iter().any(|b| b.dirty) {
            return Ok(());
        }
        self.file.sync_data().map_err(ctx(NAME))?;
        for b in st.bitmaps.slots.iter_mut().filter(|b| b.dirty) {
            let at = u64::from(st.bat[b.key as usize]) * SECTOR;
            write_all_at(&self.file, at, &b.data).map_err(ctx(NAME))?;
            b.dirty = false;
        }
        Ok(())
    }

    /// Writes `chunk` (inside one block, at `boff`) to the block `block`.
    fn write_block(
        &self,
        st: &mut State,
        block: usize,
        boff: u64,
        chunk: &[u8],
    ) -> io::Result<()> {
        let l = self.layout()?;
        let block_pos = block as u64 * l.block_size;
        // A differencing disk keeps what each sector holds in a bitmap: the
        // write covers whole sectors (the edges are completed from what the
        // sector reads now).
        let (start, span) = if self.kind == DIFFERENCING {
            edge_span(boff, chunk, SECTOR, |off, b| self.read_locked(st, block_pos + off, b))?
        } else {
            (boff, chunk.to_vec())
        };
        if st.bat[block] == FREE {
            return self.allocate(st, block, start, &span);
        }
        let base = u64::from(st.bat[block]) * SECTOR + l.bitmap_bytes;
        write_all_at(&self.file, base + start, &span).map_err(ctx(NAME))?;
        if self.kind == DIFFERENCING {
            let slot = self.bitmap_slot(st, block)?;
            let b = &mut st.bitmaps.slots[slot];
            if mark_sectors(&mut b.data, start / SECTOR..(start + span.len() as u64) / SECTOR) {
                b.dirty = true;
            }
            if st.bitmaps.crowded() {
                self.save_bitmaps(st)?;
            }
        }
        Ok(())
    }

    /// Puts a new block at the end of the file: block first, then the table
    /// entry, then the footer.
    fn allocate(&self, st: &mut State, block: usize, start: u64, span: &[u8]) -> io::Result<()> {
        let l = self.layout()?;
        let at = st.end;
        let sector = at / SECTOR;
        if sector >= u64::from(FREE) {
            return Err(bad(NAME, "the file is too large for the 32-bit block table"));
        }
        let new_end = at + l.bitmap_bytes + l.block_size;
        set_len(&self.file, new_end + FOOTER_LEN as u64).map_err(ctx(NAME))?;
        let mut bits = vec![0u8; l.bitmap_bytes as usize];
        let sectors = l.block_size / SECTOR;
        // The bitmap of a dynamic disk says "everything here".
        let here = if self.kind == DYNAMIC {
            0..sectors
        } else {
            start / SECTOR..(start + span.len() as u64) / SECTOR
        };
        mark_sectors(&mut bits, here);
        write_all_at(&self.file, at, &bits).map_err(ctx(NAME))?;
        write_all_at(&self.file, at + l.bitmap_bytes + start, span).map_err(ctx(NAME))?;
        self.file.sync_data().map_err(ctx(NAME))?;
        // The space is taken from here on: should a later write fail, the next
        // block must not be put in the same place.
        st.end = new_end;
        let entry = (sector as u32).to_be_bytes();
        write_all_at(&self.file, l.table_offset + block as u64 * 4, &entry).map_err(ctx(NAME))?;
        st.bat[block] = sector as u32;
        if self.kind == DIFFERENCING {
            bits.truncate(bits_len(l.block_size));
            st.bitmaps.slots.retain(|b| b.key != block as u64);
            self.cache_bitmap(st, block, bits)?;
        }
        self.write_footer(st, new_end)
    }

    fn save(&self, st: &mut State) -> io::Result<()> {
        self.save_bitmaps(st)?;
        self.file.sync_data().map_err(ctx(NAME))
    }
}

/// Bit `sector` of a sector bitmap (the first sector is the top bit).
fn sector_bit(bits: &[u8], sector: u64) -> bool {
    bits.get((sector / 8) as usize)
        .is_some_and(|b| b & (0x80 >> (sector % 8)) != 0)
}

/// Marks `sector` in a sector bitmap.
fn set_sector_bit(bits: &mut [u8], sector: u64) {
    bits[(sector / 8) as usize] |= 0x80 >> (sector % 8);
}

/// Marks a run of sectors; true when one of them was not marked before.
fn mark_sectors(bits: &mut [u8], sectors: std::ops::Range<u64>) -> bool {
    let mut changed = false;
    for s in sectors {
        if !sector_bit(bits, s) {
            set_sector_bit(bits, s);
            changed = true;
        }
    }
    changed
}

/// The path of a `file://` URL (UTF-8, percent-encoded).
fn file_url(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let text = text.trim_end_matches('\0');
    let path = text.strip_prefix("file://").unwrap_or(text);
    percent_decode(path.as_bytes())
}

impl Container for Vhd {
    fn format(&self) -> String {
        let kind = match self.kind {
            FIXED => "fixed",
            DYNAMIC => "dynamic",
            _ => "differencing",
        };
        format!("{NAME} ({kind})")
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = crate::container::read_len(self.size, offset, buf.len());
        if n == 0 {
            return Ok(0);
        }
        let mut st = unpoisoned(&self.state);
        self.read_locked(&mut st, offset, &mut buf[..n])?;
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let n = super::write_span(NAME, self.writable, self.size, offset, buf.len())?;
        if n == 0 {
            return Ok(0);
        }
        let Some(l) = &self.layout else {
            write_all_at(&self.file, offset, &buf[..n]).map_err(ctx(NAME))?;
            return Ok(n);
        };
        let mut st = unpoisoned(&self.state);
        for p in pieces(offset, n, l.block_size) {
            self.write_block(&mut st, p.index as usize, p.within, &buf[p.range])?;
        }
        Ok(n)
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        let mut st = unpoisoned(&self.state);
        self.save(&mut st)
    }
}

impl Drop for Vhd {
    fn drop(&mut self) {
        if self.writable {
            let mut st = unpoisoned(&self.state);
            let _ = self.save(&mut st);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_of_a_zero_footer_is_all_ones() {
        assert_eq!(checksum(&[0u8; 512], 64), u32::MAX);
        let mut b = [0u8; 512];
        b[0] = 1;
        b[100] = 2;
        assert_eq!(checksum(&b, 64), !3u32);
        // The field itself does not count.
        b[64] = 0xFF;
        assert_eq!(checksum(&b, 64), !3u32);
    }

    #[test]
    fn sector_bitmap_bits_run_from_the_top() {
        let bits = [0b1000_0001u8, 0b0100_0000];
        assert!(sector_bit(&bits, 0));
        assert!(!sector_bit(&bits, 1));
        assert!(sector_bit(&bits, 7));
        assert!(sector_bit(&bits, 9));
        assert!(!sector_bit(&bits, 16));
    }

    #[test]
    fn locator_texts() {
        let u: Vec<u8> = "C:\\a\\p.vhd\0x"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(utf16_text(&u, false), "C:\\a\\p.vhd");
        assert_eq!(file_url(b"file:///tmp/a%20b.vhd\0"), "/tmp/a b.vhd");
    }

    /// The footer with a size of zero is read through its geometry.
    #[test]
    fn an_empty_size_field_falls_back_to_the_geometry() {
        let mut foot = [0u8; 512];
        foot[..8].copy_from_slice(COOKIE);
        foot[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        foot[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        foot[56..58].copy_from_slice(&3u16.to_be_bytes());
        foot[58] = 2;
        foot[59] = 2;
        foot[60..64].copy_from_slice(&FIXED.to_be_bytes());
        let sum = checksum(&foot, 64);
        foot[64..68].copy_from_slice(&sum.to_be_bytes());
        // 3 cylinders * 2 heads * 2 sectors = 12 sectors of data in front of the footer.
        let mut whole = vec![7u8; 12 * 512];
        whole.extend_from_slice(&foot);
        let p = std::env::temp_dir().join(format!("rawfs-vhd-unit-{}-chs.vhd", std::process::id()));
        std::fs::write(&p, &whole).unwrap();
        let c = open(&p, false).unwrap().unwrap();
        assert_eq!((c.format().as_str(), c.size()), ("VHD (fixed)", 12 * 512));
        let mut b = [0u8; 4];
        assert_eq!(c.read_at(12 * 512 - 2, &mut b).unwrap(), 2);
        assert_eq!(&b[..2], &[7, 7]);
        // Damage: a bad checksum is refused naming the format.
        let mut bad_sum = whole.clone();
        let n = bad_sum.len();
        bad_sum[n - 100] ^= 1;
        std::fs::write(&p, &bad_sum).unwrap();
        let e = open(&p, false).err().unwrap();
        assert!(e.to_string().starts_with("VHD: "), "{e}");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn parent_search_uses_the_file_name_next_to_the_child() {
        let dir = std::env::temp_dir().join(format!("rawfs-vhd-loc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("p.vhd"), b"x").unwrap();
        let child = dir.join("c.vhd");
        let hints = vec![
            "C:\\Missing\\Dir\\p.vhd".to_string(),
            "never.vhd".to_string(),
        ];
        assert_eq!(locate_parent(&child, &hints), Some(dir.join("p.vhd")));
        assert_eq!(locate_parent(&child, &["zzz.vhd".to_string()]), None);
        // next to the image: no question; elsewhere: refused with nobody to ask
        assert!(allow_parent("VHD", &child, &dir.join("p.vhd")).is_ok());
        assert!(allow_parent("VHD", &child, Path::new("/")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Tests of the three image formats against qemu-img (the judge), with a
/// power cut after every write to the file.
#[cfg(test)]
mod interop {
    use super::*;
    use crate::container::imgio::CUT;
    use std::process::Command;

    fn tool(name: &str) -> bool {
        let ok = Command::new(name).arg("--version").output().is_ok();
        if !ok {
            assert!(
                std::env::var_os("RAWFS_REQUIRE_TOOLS").is_none_or(|v| v == "0"),
                "{name} missing (RAWFS_REQUIRE_TOOLS)"
            );
        }
        ok
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let p = std::env::temp_dir().join(format!("rawfs-cvhd-unit-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }

        fn path(&self, n: &str) -> PathBuf {
            self.0.join(n)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| (self.next() >> 24) as u8).collect()
        }
    }

    fn open_image(p: &Path, write: bool) -> io::Result<Box<dyn Container>> {
        crate::container::open(p.to_str().unwrap(), write)?
            .ok_or_else(|| io::Error::other("not an image"))
    }

    fn read_whole(c: &dyn Container) -> Vec<u8> {
        let mut out = vec![0u8; c.size() as usize];
        let mut at = 0usize;
        while at < out.len() {
            let end = (at + (1 << 20)).min(out.len());
            let n = c.read_at(at as u64, &mut out[at..end]).unwrap();
            assert!(n > 0);
            at += n;
        }
        out
    }

    fn qemu_raw(p: &Path, d: &Dir, len: usize) -> Vec<u8> {
        let out = d.path("q.raw");
        let o = Command::new("qemu-img")
            .args(["convert", "-O", "raw"])
            .arg(p)
            .arg(&out)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let mut v = std::fs::read(&out).unwrap();
        let _ = std::fs::remove_file(&out);
        // qemu counts the footer of a fixed VHD as disk.
        v.truncate(len);
        v
    }

    fn qemu_check(p: &Path, repair: bool, when: &str) {
        let mut c = Command::new("qemu-img");
        c.arg("check");
        if repair {
            c.args(["-r", "all"]);
        }
        let o = c.arg(p).output().unwrap();
        let code = o.status.code().unwrap_or(-1);
        assert!(
            code == 0 || code == 63,
            "{when}: qemu-img check {code}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// (name, qemu format, create options)
    const KINDS: &[(&str, &str, &str)] = &[
        ("dyn.vhd", "vpc", "subformat=dynamic"),
        ("fix.vhd", "vpc", "subformat=fixed"),
        ("dyn.vhdx", "vhdx", "subformat=dynamic,block_size=1048576"),
        ("fix.vhdx", "vhdx", "subformat=fixed,block_size=1048576"),
        ("dyn.vdi", "vdi", "static=off"),
        ("fix.vdi", "vdi", "static=on"),
    ];

    fn create(d: &Dir, name: &str, fmt: &str, opts: &str, size: u64) -> PathBuf {
        let p = d.path(name);
        let o = Command::new("qemu-img")
            .args(["create", "-f", fmt, "-o", opts])
            .arg(&p)
            .arg(size.to_string())
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        p
    }

    /// Writes of qemu-img (`qemu-io`) are read by us; our writes are read by
    /// qemu-img; the checker accepts the file.
    #[test]
    fn qemu_and_we_agree_on_reads_and_writes() {
        if !tool("qemu-img") || !tool("qemu-io") {
            return;
        }
        let d = Dir::new("rw");
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        for &(name, fmt, opts) in KINDS {
            let p = create(&d, name, fmt, opts, 12 << 20);
            for (at, len, byte) in [(0u64, 4096u64, 0x11u8), ((1 << 20) - 100, 5000, 0x22), (5 << 20, 1 << 20, 0x33)] {
                let o = Command::new("qemu-io")
                    .args(["-f", fmt, "-c", &format!("write -P {byte} {at} {len}")])
                    .arg(&p)
                    .output()
                    .unwrap();
                assert!(o.status.success(), "qemu-io: {}", String::from_utf8_lossy(&o.stdout));
            }
            let c = open_image(&p, false).unwrap();
            let size = c.size() as usize;
            let mut model = qemu_raw(&p, &d, size);
            assert_eq!(read_whole(&*c), model, "{name}: read");
            drop(c);
            // Our writes: odd sizes and offsets across block edges.
            let c = open_image(&p, true).unwrap();
            for _ in 0..40 {
                let len = 1 + (rng.next() % 1_500_000) as usize;
                let at = (rng.next() % (size as u64 - len as u64)) as usize;
                let data = rng.bytes(len);
                assert_eq!(c.write_at(at as u64, &data).unwrap(), len);
                model[at..at + len].copy_from_slice(&data);
                if rng.next().is_multiple_of(5) {
                    c.flush().unwrap();
                }
            }
            assert_eq!(read_whole(&*c), model, "{name}: read back before the close");
            drop(c);
            assert_eq!(read_whole(&*open_image(&p, false).unwrap()), model, "{name}: reopened");
            assert_eq!(qemu_raw(&p, &d, size), model, "{name}: qemu-img");
            qemu_check(&p, false, name);
            // A write past the end is refused, also one that only crosses it.
            let c = open_image(&p, true).unwrap();
            assert!(c.write_at(size as u64, b"x").is_err());
            assert!(c.write_at(size as u64 - 3, b"abcdef").is_err());
            assert_eq!(c.write_at(size as u64 - 3, b"abc").unwrap(), 3);
            drop(c);
            let c = open_image(&p, false).unwrap();
            assert!(c.write_at(0, b"x").is_err(), "{name}: read-only");
            let mut tail = [0u8; 8];
            assert_eq!(c.read_at(size as u64 - 3, &mut tail).unwrap(), 3);
            assert_eq!(&tail[..3], b"abc");
            assert_eq!(c.read_at(size as u64, &mut tail).unwrap(), 0);
        }
    }

    /// The extracted images of `fixtures/container-vhd` (made by tools/base/container_vhd_gen.sh).
    fn fixture(name: &str) -> Option<PathBuf> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let p = dir.join("container-vhd").join(name);
        // The tests run side by side: only one of them unpacks, and the others
        // wait for it instead of reading an image that is half written.
        static UNPACK: Mutex<()> = Mutex::new(());
        let lock = UNPACK.lock().unwrap_or_else(|e| e.into_inner());
        if !p.exists() {
            let tar = dir.join("container-vhd").join("container-vhd.tar.xz");
            let _ = Command::new("tar").arg("-xJf").arg(tar).arg("-C").arg(&dir).status();
        }
        drop(lock);
        p.exists().then_some(p)
    }

    /// Runs `writes` on a copy of `name` with the power cut after each possible
    /// number of writes to the file (the open and the recovery on the next
    /// open count too); after every cut every sector of the area written is
    /// the old or the new one, the file is accepted by qemu-img (for VHDX
    /// after the log is replayed, by qemu and by us), and opening it for
    /// writing leaves the same disk.
    fn cut_everywhere(name: &str, parents: &[&str], span: (u64, u64), qemu: bool, judge_reads: bool) {
        if qemu && !tool("qemu-img") {
            return;
        }
        let Some(original) = fixture(name) else { return };
        let d = Dir::new(&format!("cut-{name}"));
        for p in parents {
            let Some(src) = fixture(p) else { return };
            std::fs::copy(src, d.path(p)).unwrap();
        }
        let image = d.path(name);
        let pristine = d.path("pristine");
        std::fs::copy(original, &pristine).unwrap();
        std::fs::copy(&pristine, &image).unwrap();
        let old = read_whole(&*open_image(&image, false).unwrap());
        let mut rng = Rng(42 + name.len() as u64);
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        for i in 0..9u64 {
            let at = span.0 + i * ((span.1 - span.0) / 10) + rng.next() % 5000;
            let len = if i % 3 == 0 { 700 } else { 100_000 + (rng.next() % 190_000) as usize };
            writes.push((at, rng.bytes(len)));
        }
        // One write that crosses block edges and one over a block that has data.
        writes.push((span.0 - (1 << 20) + 1, rng.bytes((1 << 20) - 8)));
        let mut new = old.clone();
        for (at, data) in &writes {
            new[*at as usize..*at as usize + data.len()].copy_from_slice(data);
        }
        let lo = writes.iter().map(|w| w.0).min().unwrap() as usize;
        let hi = writes.iter().map(|w| w.0 + w.1.len() as u64).max().unwrap() as usize;
        let mut cut = 0usize;
        loop {
            std::fs::copy(&pristine, &image).unwrap();
            CUT.with(|c| c.set(Some(cut)));
            let mut done = true;
            match open_image(&image, true) {
                Ok(c) => {
                    for (at, data) in &writes {
                        if c.write_at(*at, data).is_err() {
                            done = false;
                            break;
                        }
                    }
                    if done && c.flush().is_err() {
                        done = false;
                    }
                    // The process dies here: what the Drop would write is lost.
                    CUT.with(|c| c.set(Some(0)));
                    drop(c);
                }
                Err(_) => done = false,
            }
            CUT.with(|c| c.set(None));
            let when = format!("{name}: cut after {cut} writes");
            let after = read_whole(&*open_image(&image, false).unwrap_or_else(|e| panic!("{when}: {e}")));
            for s in (lo / 512)..(hi / 512) {
                let r = s * 512..s * 512 + 512;
                assert!(
                    after[r.clone()] == old[r.clone()] || after[r.clone()] == new[r.clone()],
                    "{when}: sector {s} is neither old nor new"
                );
            }
            assert!(after[..lo] == old[..lo] && after[hi..] == old[hi..], "{when}: changed outside the writes");
            if judge_reads {
                // qemu replays the log of its copy: the same disk as the log applied by us.
                let judge = d.path(&format!("judge.{}", name.rsplit('.').next().unwrap_or("img")));
                std::fs::copy(&image, &judge).unwrap();
                qemu_check(&judge, true, &when);
                assert!(qemu_raw(&judge, &d, after.len()) == after, "{when}: qemu reads another disk");
            }
            let c = open_image(&image, true).unwrap_or_else(|e| panic!("{when}: reopen for writing: {e}"));
            assert!(read_whole(&*c) == after, "{when}: the recovery changed the disk");
            drop(c);
            if qemu {
                qemu_check(&image, false, &when);
            }
            if done {
                let first = after.iter().zip(&new).position(|(a, b)| a != b);
                assert!(first.is_none(), "{when}: finished work is not the new disk (first difference at {first:?})");
                eprintln!("{name}: the work takes {cut} writes to the file; the cut was tried at each");
                break;
            }
            cut += 1;
            assert!(cut < 400, "{name}: never finished");
        }
    }

    const TAIL: (u64, u64) = (14 << 20, 18 << 20);

    #[test]
    fn power_cut_dynamic_vhd() {
        cut_everywhere("a-vhd-dynamic.vhd", &[], TAIL, true, false);
    }

    #[test]
    fn power_cut_dynamic_vhdx() {
        cut_everywhere("a-vhdx-dynamic.vhdx", &[], TAIL, true, true);
    }

    #[test]
    fn power_cut_dynamic_vdi() {
        cut_everywhere("a-vdi-dynamic.vdi", &[], TAIL, true, false);
    }

    #[test]
    fn power_cut_differencing_vhd() {
        cut_everywhere("b-vhd-diff.vhd", &["a-vhd-dynamic.vhd"], TAIL, false, false);
    }

    #[test]
    fn power_cut_differencing_vhdx() {
        cut_everywhere("b-vhdx-diff.vhdx", &["a-vhdx-dynamic.vhdx"], TAIL, false, false);
    }

    #[test]
    fn power_cut_differencing_vdi() {
        cut_everywhere("b-vdi-diff.vdi", &["a-vdi-dynamic.vdi"], TAIL, false, false);
    }

    #[test]
    fn power_cut_fixed_images() {
        cut_everywhere("a-vhd-fixed.vhd", &[], TAIL, true, false);
        cut_everywhere("a-vhdx-fixed.vhdx", &[], TAIL, true, true);
        cut_everywhere("a-vdi-fixed.vdi", &[], TAIL, true, false);
    }
}
