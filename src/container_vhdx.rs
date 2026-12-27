//! VHDX images (Hyper-V, MS-VHDX): fixed, dynamic and differencing disks,
//! read and written.
//!
//! Opened for writing, a log that was left behind is replayed; opened
//! read-only, it is applied to an in-memory view so the disk reads as it
//! will after the replay. Writes keep the rules of the format: a payload
//! block goes to the end of the file (1 MiB aligned) and is flushed before
//! the BAT entry that points to it; the BAT entries and the sector bitmaps
//! change through a log entry (log first, flush, then the real place,
//! flush); the headers are updated by writing the one that is not current
//! with the next sequence number.

pub(super) use crate::disk::lax::{le16, le32, le64};
use crate::crc32c::standard as crc32c;
use super::imgio::{DepthGuard, edge_span, has_signature, new_id, pieces, read_partial, sector_runs, utf16_text};
use crate::sync_util::unpoisoned;
use super::imgio::{allow_parent, read_table};
use super::vhd::{
    bad, ctx, locate_parent, open_file, parent_missing, read_exact_at, read_parent_or_zero,
    set_len, write_all_at,
};
use super::imgio::{Bitmaps, round_up};
use super::{Container, Probe, any_overlap};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Mutex;

pub(super) const PROBE: Probe = Probe {
    name: "VHDX",
    extensions: &["vhdx", "avhdx"],
    writable: true,
    open,
};

const NAME: &str = "VHDX";
const MIB: u64 = 1 << 20;
const SECT: u64 = 4096;
const HEADER_AT: [u64; 2] = [64 << 10, 128 << 10];
const REGION_TABLE_AT: [u64; 2] = [192 << 10, 256 << 10];
const REGION_TABLE_LEN: usize = 64 << 10;
const REGION_BAT: &str = "2dc27766-f623-4200-9d64-115e9bfd4a08";
const REGION_METADATA: &str = "8b7ca206-4790-4b9a-b8fe-575f050f886e";
const ITEM_FILE_PARAMETERS: &str = "caa16737-fa36-4d43-b3b6-33f0aa44e76b";
const ITEM_DISK_SIZE: &str = "2fa54224-cd1b-4876-b211-5dbed83bf4b8";
const ITEM_DISK_ID: &str = "beca12ab-b2e6-4523-93ef-c309e000c746";
const ITEM_LOGICAL_SECTOR: &str = "8141bf1d-a96f-4709-ba47-f233a8faab5f";
const ITEM_PHYSICAL_SECTOR: &str = "cda348c7-445d-4471-9cc9-e9885251c556";
const ITEM_PARENT_LOCATOR: &str = "a8d35f2d-b30b-454d-abf7-d3d84834ab0c";
const PARENT_LOCATOR_TYPE: &str = "b04aefb7-d19e-4a81-b789-25b8e9445913";
const MAX_DISK: u64 = 64 << 40;
const MAX_BLOCK: u64 = 256 * MIB;
/// Longest log entry accepted (the log of Hyper-V is 1 MiB).
const MAX_ENTRY: u64 = 64 * MIB;
/// Replayed sectors an in-memory view keeps (64 MiB).
const MAX_OVERLAY: usize = 16384;
/// Descriptors in one log entry that is one sector of descriptors.
const MAX_DESCRIPTORS: usize = 126;
/// How far the log says the file ends beyond what it has.
const MAX_EXTENSION: u64 = MAX_BLOCK;
const CACHE_SLOTS: usize = 64;

// BAT entry states.
const NOT_PRESENT: u64 = 0;
const PRESENT: u64 = 6;
const PARTIALLY_PRESENT: u64 = 7;

use crate::disk::{put_le32 as put32, put_le64 as put64};

/// A GUID from its text: the first three groups are stored little endian.
fn guid_bytes(text: &str) -> [u8; 16] {
    let hex: Vec<u8> = text
        .bytes()
        .filter(u8::is_ascii_hexdigit)
        .map(|c| (c as char).to_digit(16).unwrap_or(0) as u8)
        .collect();
    let mut raw = [0u8; 16];
    for (i, pair) in hex.chunks_exact(2).take(16).enumerate() {
        raw[i] = pair[0] * 16 + pair[1];
    }
    raw[0..4].reverse();
    raw[4..6].reverse();
    raw[6..8].reverse();
    raw
}

fn guid_text(b: &[u8]) -> String {
    let mut g = [0u8; 16];
    g.copy_from_slice(b.get(..16).unwrap_or(&[0; 16]));
    g[0..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    let h: Vec<String> = g.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        h[0..4].concat(),
        h[4..6].concat(),
        h[6..8].concat(),
        h[8..10].concat(),
        h[10..16].concat()
    )
}

/// The file with the replayed sectors of a log that was not written back.
struct Img {
    file: File,
    overlay: BTreeMap<u64, Box<[u8; 4096]>>,
}

impl Img {
    fn pread(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.overlay.is_empty() {
            return read_exact_at(&self.file, off, buf).map_err(ctx(NAME));
        }
        let got = read_partial(&self.file, off, buf).map_err(ctx(NAME))?;
        buf[got..].fill(0);
        let end = off + buf.len() as u64;
        let mut s = off / SECT * SECT;
        while s < end {
            if let Some(sec) = self.overlay.get(&s) {
                let from = off.max(s);
                let to = end.min(s + SECT);
                buf[(from - off) as usize..(to - off) as usize]
                    .copy_from_slice(&sec[(from - s) as usize..(to - s) as usize]);
            }
            s += SECT;
        }
        Ok(())
    }
}

// ---- headers, regions, metadata ---------------------------------------------

#[derive(Clone)]
struct Header {
    raw: [u8; 4096],
    seq: u64,
    slot: usize,
}

impl Header {
    fn log_guid(&self) -> [u8; 16] {
        let mut g = [0u8; 16];
        g.copy_from_slice(&self.raw[48..64]);
        g
    }

    fn data_guid(&self) -> &[u8] {
        &self.raw[32..48]
    }

    fn log_len(&self) -> u64 {
        u64::from(le32(&self.raw, 68))
    }

    fn log_off(&self) -> u64 {
        le64(&self.raw, 72)
    }
}

/// The header in `raw` when its signature, checksum and version are right.
fn parse_header(raw: &[u8; 4096], slot: usize) -> Option<Header> {
    let mut z = *raw;
    z[4..8].fill(0);
    (&raw[..4] == b"head" && le32(raw, 4) == crc32c(&z) && le16(raw, HDR_VERSION) == 1).then(|| Header {
        raw: *raw,
        seq: le64(raw, 8),
        slot,
    })
}

/// Offsets in the header of the version of the log format (0) and of the
/// version of the file format (1).
const HDR_LOG_VERSION: usize = 64;
const HDR_VERSION: usize = 66;

/// Writes the header that is not current, one sequence number up, and
/// makes it the current one (after the flush).
fn write_header(file: &File, h: &mut Header, change: impl FnOnce(&mut [u8; 4096])) -> io::Result<()> {
    let mut raw = h.raw;
    change(&mut raw);
    let seq = h.seq.checked_add(1).ok_or_else(|| bad(NAME, "the header sequence number cannot grow"))?;
    put64(&mut raw, 8, seq);
    raw[4..8].fill(0);
    let crc = crc32c(&raw);
    put32(&mut raw, 4, crc);
    let slot = 1 - h.slot;
    write_all_at(file, HEADER_AT[slot], &raw).map_err(ctx(NAME))?;
    file.sync_data().map_err(ctx(NAME))?;
    *h = Header { raw, seq, slot };
    Ok(())
}

struct Region {
    guid: [u8; 16],
    off: u64,
    len: u64,
}

/// The regions of the first valid region table.
fn read_regions(img: &Img, file_len: u64) -> io::Result<Vec<Region>> {
    let mut t = vec![0u8; REGION_TABLE_LEN];
    for at in REGION_TABLE_AT {
        img.pread(at, &mut t)?;
        let mut z = t.clone();
        z[4..8].fill(0);
        if &t[..4] != b"regi" || le32(&t, 4) != crc32c(&z) {
            continue;
        }
        let count = le32(&t, 8) as usize;
        if count > 2047 || 16 + count * 32 > t.len() {
            return Err(bad(NAME, "the region table is damaged"));
        }
        let mut out = Vec::new();
        for i in 0..count {
            let e = &t[16 + i * 32..48 + i * 32];
            let r = Region {
                guid: e[..16].try_into().map_err(|_| bad(NAME, "region entry"))?,
                off: le64(e, 16),
                len: u64::from(le32(e, 24)),
            };
            let required = le32(e, 28) & 1 != 0;
            let known = r.guid == guid_bytes(REGION_BAT) || r.guid == guid_bytes(REGION_METADATA);
            if required && !known {
                return Err(bad(NAME, "the image uses a region that is not supported"));
            }
            if !r.off.is_multiple_of(MIB) || r.off < MIB || !r.len.is_multiple_of(MIB) || r.off.saturating_add(r.len) > file_len {
                return Err(bad(NAME, "a region lies outside the file"));
            }
            out.push(r);
        }
        return Ok(out);
    }
    Err(bad(NAME, "both region tables are damaged"))
}

struct Meta {
    block_size: u64,
    has_parent: bool,
    leave_allocated: bool,
    size: u64,
    logical: u64,
    parent: Option<Vec<u8>>,
}

fn read_meta(img: &Img, region: &Region) -> io::Result<Meta> {
    let mut t = vec![0u8; 64 << 10];
    if region.len < t.len() as u64 {
        return Err(bad(NAME, "the metadata region is too small"));
    }
    img.pread(region.off, &mut t)?;
    if &t[..8] != b"metadata" {
        return Err(bad(NAME, "the metadata table is damaged"));
    }
    let count = usize::from(le16(&t, 10));
    if count > 2047 {
        return Err(bad(NAME, "the metadata table is damaged"));
    }
    let (mut params, mut size, mut logical, mut physical, mut id) = (None, None, None, None, false);
    let mut parent = None;
    for i in 0..count {
        let e = &t[32 + i * 32..64 + i * 32];
        let (off, len) = (u64::from(le32(e, 16)), u64::from(le32(e, 20)));
        let required = le32(e, 24) & 4 != 0;
        let item = |img: &Img| -> io::Result<Vec<u8>> {
            if off < 64 << 10 || len > MIB || off + len > region.len {
                return Err(bad(NAME, "a metadata item lies outside its region"));
            }
            let mut v = vec![0u8; len as usize];
            img.pread(region.off + off, &mut v)?;
            Ok(v)
        };
        let g = &e[..16];
        if g == guid_bytes(ITEM_FILE_PARAMETERS) {
            params = Some(item(img)?);
        } else if g == guid_bytes(ITEM_DISK_SIZE) {
            size = Some(item(img)?);
        } else if g == guid_bytes(ITEM_LOGICAL_SECTOR) {
            logical = Some(item(img)?);
        } else if g == guid_bytes(ITEM_PHYSICAL_SECTOR) {
            physical = Some(item(img)?);
        } else if g == guid_bytes(ITEM_DISK_ID) {
            id = true;
        } else if g == guid_bytes(ITEM_PARENT_LOCATOR) {
            parent = Some(item(img)?);
        } else if required {
            return Err(bad(NAME, "the image needs a metadata item that is not supported"));
        }
    }
    let (Some(params), Some(size), Some(logical), Some(physical), true) =
        (params, size, logical, physical, id)
    else {
        return Err(bad(NAME, "a required metadata item is missing"));
    };
    if params.len() < 8 || size.len() < 8 || logical.len() < 4 || physical.len() < 4 {
        return Err(bad(NAME, "a metadata item is too short"));
    }
    let m = Meta {
        block_size: u64::from(le32(&params, 0)),
        has_parent: le32(&params, 4) & 2 != 0,
        leave_allocated: le32(&params, 4) & 1 != 0,
        size: le64(&size, 0),
        logical: u64::from(le32(&logical, 0)),
        parent,
    };
    if !m.block_size.is_power_of_two() || !(MIB..=MAX_BLOCK).contains(&m.block_size) {
        return Err(bad(NAME, "invalid block size"));
    }
    if m.logical != 512 && m.logical != 4096 {
        return Err(bad(NAME, "invalid logical sector size"));
    }
    if !matches!(le32(&physical, 0), 512 | 4096) {
        return Err(bad(NAME, "invalid physical sector size"));
    }
    if m.size == 0 || m.size > MAX_DISK || !m.size.is_multiple_of(m.logical) {
        return Err(bad(NAME, "invalid disk size"));
    }
    if m.has_parent && m.parent.is_none() {
        return Err(bad(NAME, "the parent locator is missing"));
    }
    Ok(m)
}

// ---- the log ------------------------------------------------------------------

/// The log region, read as a circle.
struct Log<'a> {
    img: &'a Img,
    off: u64,
    len: u64,
    guid: [u8; 16],
    /// Bytes of entries read so far: a crafted log can claim a long entry at every sector, and
    /// each claim costs a read and a checksum before it fails.
    spent: std::cell::Cell<u64>,
}

enum Change {
    Data { at: u64, sector: Box<[u8; 4096]> },
    Zero { at: u64, len: u64 },
}

struct Entry {
    pos: u64,
    len: u64,
    seq: u64,
    tail: u64,
    flushed: u64,
    last: u64,
    changes: Vec<Change>,
}

/// What a run of the log keeps of each entry.
#[derive(Clone)]
struct Held {
    pos: u64,
    len: u64,
    seq: u64,
    tail: u64,
}

impl Log<'_> {
    fn read(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        let first = ((self.len - pos) as usize).min(buf.len());
        self.img.pread(self.off + pos, &mut buf[..first])?;
        if first < buf.len() {
            self.img.pread(self.off, &mut buf[first..])?;
        }
        Ok(())
    }

    /// The valid log entry at `pos` (signature, checksum, GUID, every
    /// descriptor and data sector with the entry's sequence number).
    fn entry(&self, pos: u64) -> Option<Entry> {
        let mut first = [0u8; 64];
        self.read(pos, &mut first).ok()?;
        let len = u64::from(le32(&first, 8));
        if &first[..4] != b"loge"
            || len < SECT
            || len % SECT != 0
            || len > self.len.min(MAX_ENTRY)
            || first[32..48] != self.guid
        {
            return None;
        }
        // A log is read about three times over (two turns of the circle and the final pass).
        let spent = self.spent.get().saturating_add(len);
        if spent > 4 * self.len + MAX_ENTRY {
            return None;
        }
        self.spent.set(spent);
        let mut e = vec![0u8; len as usize];
        self.read(pos, &mut e).ok()?;
        let crc = le32(&e, 4);
        e[4..8].fill(0);
        if crc != crc32c(&e) {
            return None;
        }
        let (seq, tail) = (le64(&e, 16), u64::from(le32(&e, 12)));
        let count = le32(&e, 24) as usize;
        if tail % SECT != 0 || tail >= self.len || count > (e.len() - 64) / 32 {
            return None;
        }
        let area = (64 + 32 * count).div_ceil(SECT as usize);
        let (flushed, last) = (le64(&e, 48), le64(&e, 56));
        let mut changes = Vec::new();
        let mut data = 0usize;
        for i in 0..count {
            let d = &e[64 + i * 32..96 + i * 32];
            let at = le64(d, 16);
            if le64(d, 24) != seq || !at.is_multiple_of(SECT) || at >= last {
                return None;
            }
            match &d[..4] {
                b"desc" => {
                    let s = (area + data) * 4096;
                    let sec = e.get(s..s + 4096)?;
                    if &sec[..4] != b"data"
                        || u64::from(le32(sec, 4)) != seq >> 32
                        || u64::from(le32(sec, 4092)) != seq & 0xFFFF_FFFF
                    {
                        return None;
                    }
                    let mut full = Box::new([0u8; 4096]);
                    full[..8].copy_from_slice(&d[8..16]);
                    full[8..4092].copy_from_slice(&sec[8..4092]);
                    full[4092..].copy_from_slice(&d[4..8]);
                    changes.push(Change::Data { at, sector: full });
                    data += 1;
                }
                b"zero" => {
                    let zl = le64(d, 8);
                    if !zl.is_multiple_of(SECT) || zl > last - at {
                        return None;
                    }
                    changes.push(Change::Zero { at, len: zl });
                }
                _ => return None,
            }
        }
        Some(Entry {
            pos,
            len,
            seq,
            tail,
            flushed,
            last,
            changes,
        })
    }

    /// The entries of the active sequence, oldest first: the run of
    /// consecutive entries with the highest sequence number, from the entry
    /// its last entry names as the tail.
    fn active(&self) -> Result<Vec<Entry>, &'static str> {
        let mut best: Vec<Held> = Vec::new();
        let mut run: Vec<Held> = Vec::new();
        let close = |run: &mut Vec<Held>, best: &mut Vec<Held>| {
            let key = |r: &Vec<Held>| r.last().map_or((0, 0), |l| (l.seq, r.len()));
            if key(run) > key(best) {
                *best = run.clone();
            }
            run.clear();
        };
        let (mut pos, mut advanced) = (0u64, 0u64);
        while advanced < 2 * self.len {
            let step = if let Some(e) = self.entry(pos) {
                let continues = run
                    .last()
                    .is_some_and(|l| l.seq.checked_add(1) == Some(e.seq) && (l.pos + l.len) % self.len == pos);
                if !continues {
                    close(&mut run, &mut best);
                }
                run.push(Held { pos: e.pos, len: e.len, seq: e.seq, tail: e.tail });
                e.len
            } else {
                close(&mut run, &mut best);
                SECT
            };
            pos = (pos + step) % self.len;
            advanced += step;
        }
        close(&mut run, &mut best);
        // The first entry at each position, looked up once per candidate tail.
        let mut first_at = std::collections::HashMap::with_capacity(best.len());
        for (j, l) in best.iter().enumerate() {
            first_at.entry(l.pos).or_insert(j);
        }
        for k in (0..best.len()).rev() {
            if let Some(&j) = first_at.get(&best[k].tail)
                && j <= k
            {
                // These entries were read before; a budget for crafted logs
                // must not drop one of them now.
                self.spent.set(0);
                return best[j..=k]
                    .iter()
                    .map(|l| self.entry(l.pos))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("an entry of the log cannot be read again");
            }
        }
        Ok(Vec::new())
    }
}

// ---- the image ----------------------------------------------------------------


struct State {
    bat: Vec<u64>,
    file_len: u64,
    header: Header,
    /// Whether this open already changed the headers (new GUIDs, new log).
    session: bool,
    log_seq: u64,
    log_head: u64,
    /// Sectors of sector bitmaps (the ones with unsaved bits stay).
    bitmaps: Bitmaps<Box<[u8; 4096]>>,
}

struct Vhdx {
    img: Img,
    writable: bool,
    differencing: bool,
    fixed: bool,
    size: u64,
    block_size: u64,
    logical: u64,
    chunk_ratio: u64,
    bat_at: u64,
    parent: Option<Box<Vhdx>>,
    state: Mutex<State>,
}

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    Ok(Vhdx::open_path(path, write)?.map(|v| Box::new(v) as Box<dyn Container>))
}

impl Vhdx {
    fn open_path(path: &Path, write: bool) -> io::Result<Option<Vhdx>> {
        let ro = open_file(path, false)?;
        if !has_signature(b"vhdxfile", |b| read_partial(&ro, 0, b))? {
            return Ok(None);
        }
        let mut len = ro.metadata()?.len();
        let mut img = Img {
            file: if write { open_file(path, true)? } else { ro },
            overlay: BTreeMap::new(),
        };
        if len < REGION_TABLE_AT[1] + REGION_TABLE_LEN as u64 {
            return Err(bad(NAME, "the file is too short"));
        }
        let mut cur: Option<Header> = None;
        for (slot, at) in HEADER_AT.iter().enumerate() {
            let mut raw = [0u8; 4096];
            img.pread(*at, &mut raw)?;
            if let Some(h) = parse_header(&raw, slot)
                && cur.as_ref().is_none_or(|c| h.seq > c.seq)
            {
                cur = Some(h);
            }
        }
        let Some(mut header) = cur else {
            return Err(bad(NAME, "both headers are damaged"));
        };
        if le16(&header.raw, HDR_LOG_VERSION) != 0 {
            return Err(bad(NAME, "unsupported log version"));
        }
        let regions = read_regions(&img, len)?;
        let region = |g: &str| regions.iter().find(|r| r.guid == guid_bytes(g));
        let (Some(bat_region), Some(meta_region)) = (region(REGION_BAT), region(REGION_METADATA))
        else {
            return Err(bad(NAME, "a required region is missing"));
        };
        // A log that was left behind.
        let (log_off, log_len) = (header.log_off(), header.log_len());
        if header.log_guid() != [0u8; 16] && log_len > 0 {
            if log_off % MIB != 0 || log_len % SECT != 0 || log_off.saturating_add(log_len) > len {
                return Err(bad(NAME, "the log lies outside the file"));
            }
            let log = Log {
                img: &img,
                off: log_off,
                len: log_len,
                guid: header.log_guid(),
                spent: std::cell::Cell::new(0),
            };
            let entries = log.active().map_err(|why| bad(NAME, why))?;
            if !entries.is_empty() {
                let top = entries.iter().map(|e| e.last).max().unwrap_or(0);
                if entries.iter().any(|e| e.flushed > len) || top > len + MAX_EXTENSION {
                    return Err(bad(NAME, "the log says the file is longer than it is"));
                }
                if write {
                    Self::replay(&img.file, &entries, len)?;
                } else {
                    img.overlay = overlay_of(&entries)?;
                }
                len = len.max(entries.iter().map(|e| e.last).max().unwrap_or(0));
            }
        }
        if write && header.log_guid() != [0u8; 16] {
            write_header(&img.file, &mut header, |raw| raw[48..64].fill(0))?;
        }
        let meta = read_meta(&img, meta_region)?;
        let (chunk_ratio, payload) = (
            (1u64 << 23) * meta.logical / meta.block_size,
            meta.size.div_ceil(meta.block_size),
        );
        let entries = if meta.has_parent {
            payload.div_ceil(chunk_ratio) * (chunk_ratio + 1)
        } else {
            payload + (payload - 1) / chunk_ratio
        };
        if entries * 8 > bat_region.len {
            return Err(bad(NAME, "the BAT is smaller than the disk needs"));
        }
        // more blocks in use than the file has room for must overlap
        // a block is at least 1 MiB; `check_bat` then looks at each one
        let room = len / MIB + 1;
        let mut used = 0u64;
        let bat = read_table(
            NAME,
            entries,
            8,
            |at, buf| img.pread(bat_region.off + at, buf),
            |c| {
                let e = le64(c, 0);
                if matches!(e & 7, PRESENT | PARTIALLY_PRESENT) {
                    used += 1;
                    if used > room {
                        return Err(bad(NAME, "two blocks or regions overlap"));
                    }
                }
                Ok(e)
            },
        )?;
        check_bat(&bat, meta.has_parent, chunk_ratio, meta.block_size, len, &regions, &header)?;
        let parent = if meta.has_parent {
            let loc = meta.parent.as_deref().unwrap_or(&[]);
            Some(Box::new(Self::open_parent(path, loc)?))
        } else {
            None
        };
        Ok(Some(Vhdx {
            img,
            writable: write,
            differencing: meta.has_parent,
            fixed: meta.leave_allocated && !meta.has_parent,
            size: meta.size,
            block_size: meta.block_size,
            logical: meta.logical,
            chunk_ratio,
            bat_at: bat_region.off,
            parent,
            state: Mutex::new(State {
                bat,
                file_len: len,
                header,
                session: false,
                log_seq: 0,
                log_head: 0,
                bitmaps: Bitmaps::new(CACHE_SLOTS),
            }),
        }))
    }

    /// Writes what the active sequence of the log holds to its places.
    fn replay(file: &File, entries: &[Entry], len: u64) -> io::Result<()> {
        let top = entries.iter().map(|e| e.last).max().unwrap_or(0);
        if top > len {
            set_len(file, top).map_err(ctx(NAME))?;
        }
        let zeros = vec![0u8; MIB as usize];
        for e in entries {
            for c in &e.changes {
                match c {
                    Change::Data { at, sector } => {
                        write_all_at(file, *at, &sector[..]).map_err(ctx(NAME))?;
                    }
                    Change::Zero { at, len } => {
                        let mut done = 0u64;
                        while done < *len {
                            let n = (*len - done).min(MIB);
                            write_all_at(file, at + done, &zeros[..n as usize])
                                .map_err(ctx(NAME))?;
                            done += n;
                        }
                    }
                }
            }
        }
        file.sync_data().map_err(ctx(NAME))
    }

    /// The parent named by the locator, checked against its data GUID.
    fn open_parent(path: &Path, loc: &[u8]) -> io::Result<Vhdx> {
        let Some(_level) = DepthGuard::enter() else {
            return Err(bad(NAME, "the chain of parent images is too long"));
        };
        if loc.len() < 20 || loc[..16] != guid_bytes(PARENT_LOCATOR_TYPE) {
            return Err(bad(NAME, "unsupported parent locator"));
        }
        let count = usize::from(le16(loc, 18));
        let text = |off: u32, len: u16| -> Option<String> {
            let (o, l) = (off as usize, usize::from(len));
            let raw = loc.get(o..o.checked_add(l)?)?;
            Some(utf16_text(raw, false))
        };
        let mut pairs: Vec<(String, String)> = Vec::new();
        for i in 0..count.min(128) {
            let e = loc.get(20 + i * 12..32 + i * 12).ok_or_else(|| bad(NAME, "the parent locator is damaged"))?;
            if let (Some(k), Some(v)) = (
                text(le32(e, 0), le16(e, 8)),
                text(le32(e, 4), le16(e, 10)),
            ) {
                pairs.push((k, v));
            }
        }
        let get = |k: &str| pairs.iter().find(|p| p.0 == k).map(|p| p.1.clone());
        let hints: Vec<String> = ["relative_path", "absolute_win32_path", "volume_path"]
            .iter()
            .filter_map(|k| get(k))
            .collect();
        let Some(p) = locate_parent(path, &hints) else {
            return Err(parent_missing(NAME));
        };
        allow_parent(NAME, path, &p)?;
        let parent = Self::open_path(&p, false)?
            .ok_or_else(|| bad(NAME, "the parent image is not a VHDX"))?;
        let norm = |s: String| s.trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase();
        let have = guid_text(unpoisoned(&parent.state).header.data_guid());
        let ok = ["parent_linkage", "parent_linkage2"]
            .iter()
            .filter_map(|k| get(k))
            .any(|g| norm(g) == have);
        if !ok {
            return Err(bad(
                NAME,
                "the parent image is not the one this differencing image was made from",
            ));
        }
        Ok(parent)
    }

    /// The index in the BAT of payload block `p`.
    fn payload_index(&self, p: u64) -> usize {
        (p / self.chunk_ratio * (self.chunk_ratio + 1) + p % self.chunk_ratio) as usize
    }

    fn bitmap_index(&self, p: u64) -> usize {
        ((p / self.chunk_ratio + 1) * (self.chunk_ratio + 1) - 1) as usize
    }

    /// The sector (4 KiB) of a sector bitmap at file offset `at`, from the
    /// cache or the file.
    fn bitmap_slot(&self, st: &mut State, at: u64) -> io::Result<usize> {
        if let Some(i) = st.bitmaps.find(at) {
            return Ok(i);
        }
        let mut data = Box::new([0u8; 4096]);
        self.img.pread(at, &mut data[..])?;
        if st.bitmaps.is_full() {
            self.save_bitmaps(st)?;
        }
        Ok(st.bitmaps.push(at, data))
    }

    /// For the `n` logical sectors from sector `first` of payload block `p`:
    /// whether this file (not the parent) holds each of them.
    fn present_bits(&self, st: &mut State, p: u64, first: u64, n: u64) -> io::Result<Vec<bool>> {
        let e = st.bat.get(self.bitmap_index(p)).copied().unwrap_or(0);
        let mut out = Vec::with_capacity(n as usize);
        if e & 7 != PRESENT {
            out.resize(n as usize, false);
            return Ok(out);
        }
        let base = (e >> 20) << 20;
        let per_block = self.block_size / self.logical;
        let mut slot: Option<(u64, usize)> = None;
        for s in (p % self.chunk_ratio) * per_block + first..(p % self.chunk_ratio) * per_block + first + n {
            let byte = s / 8;
            let at = base + byte / SECT * SECT;
            let idx = match slot {
                Some((a, i)) if a == at => i,
                _ => {
                    let i = self.bitmap_slot(st, at)?;
                    slot = Some((at, i));
                    i
                }
            };
            out.push(st.bitmaps.slots[idx].data[(byte % SECT) as usize] & (1 << (s % 8)) != 0);
        }
        Ok(out)
    }

    fn read_locked(&self, st: &mut State, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let parent = self.parent.as_deref().map(|p| p as &dyn Container);
        for piece in pieces(offset, buf.len(), self.block_size) {
            let (pos, boff, p) = (piece.pos, piece.within, piece.index);
            let chunk = &mut buf[piece.range];
            let take = chunk.len();
            let e = st.bat[self.payload_index(p)];
            let base = (e >> 20) << 20;
            match e & 7 {
                PRESENT => self.img.pread(base + boff, chunk)?,
                PARTIALLY_PRESENT => {
                    let first = boff / self.logical;
                    let n = (boff + take as u64).div_ceil(self.logical) - first;
                    let bits = self.present_bits(st, p, first, n)?;
                    for (run, present) in sector_runs(boff, take, self.logical, |s| bits[(s - first) as usize]) {
                        let at = run.start as u64;
                        if present {
                            self.img.pread(base + boff + at, &mut chunk[run])?;
                        } else {
                            read_parent_or_zero(parent, pos + at, &mut chunk[run])?;
                        }
                    }
                }
                NOT_PRESENT if self.differencing => read_parent_or_zero(parent, pos, chunk)?,
                // Zero, undefined, unmapped (and not present of a disk
                // without parent): zeros.
                _ => chunk.fill(0),
            }
        }
        Ok(())
    }

    // ---- writing -----------------------------------------------------------------

    /// The first change of this open: new file and data write GUIDs and a new
    /// log GUID in the header, so what follows can use the log.
    fn begin_session(&self, st: &mut State) -> io::Result<()> {
        if st.session {
            return Ok(());
        }
        let (off, len) = (st.header.log_off(), st.header.log_len());
        if len < 2 * SECT || len % SECT != 0 || off % MIB != 0 || off.saturating_add(len) > st.file_len {
            return Err(bad(NAME, "the image has no usable log; it is not written"));
        }
        let (file_guid, data_guid, log_guid) = (new_id(), new_id(), new_id());
        write_header(&self.img.file, &mut st.header, |raw| {
            raw[16..32].copy_from_slice(&file_guid);
            raw[32..48].copy_from_slice(&data_guid);
            raw[48..64].copy_from_slice(&log_guid);
        })?;
        st.session = true;
        st.log_seq = 0;
        st.log_head = 0;
        Ok(())
    }

    /// Changes whole sectors of metadata through the log: the entry first,
    /// then the places, each followed by a flush.
    fn commit(&self, st: &mut State, mut sectors: Vec<(u64, Box<[u8; 4096]>)>) -> io::Result<()> {
        let log_len = st.header.log_len();
        let log_off = st.header.log_off();
        let guid = st.header.log_guid();
        // (a session needs two log sectors at least; never zero here)
        let per_entry = MAX_DESCRIPTORS.min((log_len / SECT) as usize - 1).max(1);
        while !sectors.is_empty() {
            let rest = sectors.split_off(per_entry.min(sectors.len()));
            let n = sectors.len();
            let len = SECT * (1 + n as u64);
            if st.log_head + len > log_len {
                st.log_head = 0;
            }
            let pos = st.log_head;
            st.log_seq += 1;
            let seq = st.log_seq;
            let mut e = vec![0u8; len as usize];
            e[..4].copy_from_slice(b"loge");
            put32(&mut e, 8, len as u32);
            put32(&mut e, 12, pos as u32);
            put64(&mut e, 16, seq);
            put32(&mut e, 24, n as u32);
            e[32..48].copy_from_slice(&guid);
            put64(&mut e, 48, st.file_len / MIB * MIB);
            put64(&mut e, 56, round_up(st.file_len, MIB));
            for (i, (at, sec)) in sectors.iter().enumerate() {
                let d = 64 + i * 32;
                e[d..d + 4].copy_from_slice(b"desc");
                e[d + 4..d + 8].copy_from_slice(&sec[4092..]);
                e[d + 8..d + 16].copy_from_slice(&sec[..8]);
                put64(&mut e, d + 16, *at);
                put64(&mut e, d + 24, seq);
                let s = (1 + i) * 4096;
                e[s..s + 4].copy_from_slice(b"data");
                put32(&mut e, s + 4, (seq >> 32) as u32);
                e[s + 8..s + 4092].copy_from_slice(&sec[8..4092]);
                put32(&mut e, s + 4092, seq as u32);
            }
            let crc = crc32c(&e);
            put32(&mut e, 4, crc);
            write_all_at(&self.img.file, log_off + pos, &e).map_err(ctx(NAME))?;
            self.img.file.sync_data().map_err(ctx(NAME))?;
            st.log_head = (pos + len) % log_len;
            for (at, sec) in &sectors {
                write_all_at(&self.img.file, *at, &sec[..]).map_err(ctx(NAME))?;
            }
            self.img.file.sync_data().map_err(ctx(NAME))?;
            sectors = rest;
        }
        Ok(())
    }

    /// Writes the sectors of sector bitmaps with unsaved bits (after the
    /// data they describe).
    fn save_bitmaps(&self, st: &mut State) -> io::Result<()> {
        let dirty: Vec<(u64, Box<[u8; 4096]>)> = st
            .bitmaps
            .slots
            .iter()
            .filter(|b| b.dirty)
            .map(|b| (b.key, b.data.clone()))
            .collect();
        if dirty.is_empty() {
            return Ok(());
        }
        self.img.file.sync_data().map_err(ctx(NAME))?;
        self.commit(st, dirty)?;
        st.bitmaps.slots.iter_mut().for_each(|b| b.dirty = false);
        Ok(())
    }

    /// Puts a new BAT entry into its sector (read from the file when `into`
    /// does not have it yet).
    fn bat_sector(
        &self,
        index: usize,
        value: u64,
        into: &mut BTreeMap<u64, Box<[u8; 4096]>>,
    ) -> io::Result<()> {
        let at = (self.bat_at + index as u64 * 8) / SECT * SECT;
        let sec = if let Some(s) = into.get_mut(&at) { s } else {
            let mut s = Box::new([0u8; 4096]);
            self.img.pread(at, &mut s[..])?;
            into.entry(at).or_insert(s)
        };
        let o = (self.bat_at + index as u64 * 8 - at) as usize;
        sec[o..o + 8].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    /// Writes `chunk` at `boff` of payload block `p`.
    fn write_block(&self, st: &mut State, p: u64, boff: u64, chunk: &[u8]) -> io::Result<()> {
        let e = st.bat[self.payload_index(p)];
        let state = e & 7;
        if state == PRESENT {
            return write_all_at(&self.img.file, ((e >> 20) << 20) + boff, chunk).map_err(ctx(NAME));
        }
        let sparse = self.differencing && matches!(state, NOT_PRESENT | PARTIALLY_PRESENT);
        // The bitmap of a differencing disk works in whole sectors: the
        // edges are completed with what the sectors read now.
        let (start, data) = if sparse {
            let at = p * self.block_size;
            edge_span(boff, chunk, self.logical, |off, b| self.read_locked(st, at + off, b))?
        } else {
            (boff, chunk.to_vec())
        };
        if state == PARTIALLY_PRESENT {
            let base = (e >> 20) << 20;
            let bm = st.bat.get(self.bitmap_index(p)).copied().unwrap_or(0);
            if bm & 7 != PRESENT {
                return Err(bad(NAME, "a partially present block has no sector bitmap"));
            }
            write_all_at(&self.img.file, base + start, &data).map_err(ctx(NAME))?;
            let bm_base = (bm >> 20) << 20;
            for (at, bit) in self.bit_places(p, bm_base, start, data.len()) {
                let slot = self.bitmap_slot(st, at)?;
                let b = &mut st.bitmaps.slots[slot];
                if set_bitmap_bit(&mut b.data[..], bit) {
                    b.dirty = true;
                }
            }
            if st.bitmaps.crowded() {
                self.save_bitmaps(st)?;
            }
            return Ok(());
        }
        self.allocate(st, p, state, start, &data)
    }

    /// Where the bits of `len` bytes written at `start` of block `p` are, in
    /// the bitmap at `base`: the place of each sector of bits and the bit in it.
    fn bit_places(&self, p: u64, base: u64, start: u64, len: usize) -> impl Iterator<Item = (u64, u64)> + use<> {
        let per_block = self.block_size / self.logical;
        let first = (p % self.chunk_ratio) * per_block;
        (start / self.logical..(start + len as u64) / self.logical).map(move |s| {
            let bit = first + s;
            (base + bit / 8 / SECT * SECT, bit % (SECT * 8))
        })
    }

    /// Gives block `p` a place at the end of the file: data first, then
    /// the BAT entry (and the bits) through the log.
    fn allocate(&self, st: &mut State, p: u64, state: u64, start: u64, data: &[u8]) -> io::Result<()> {
        let at = round_up(st.file_len, MIB);
        let mut end = at + self.block_size;
        let covers = start == 0 && data.len() as u64 == self.block_size;
        let partial = self.differencing && state == NOT_PRESENT && !covers;
        let bm_index = self.bitmap_index(p);
        let bm_old = st.bat.get(bm_index).copied().unwrap_or(0);
        let need_bitmap = partial && bm_old & 7 != PRESENT;
        let bm_at = if need_bitmap { end } else { (bm_old >> 20) << 20 };
        if need_bitmap {
            end += MIB;
        }
        set_len(&self.img.file, end).map_err(ctx(NAME))?;
        st.file_len = end;
        write_all_at(&self.img.file, at + start, data).map_err(ctx(NAME))?;
        self.img.file.sync_data().map_err(ctx(NAME))?;
        let new_state = if partial { PARTIALLY_PRESENT } else { PRESENT };
        let mut sectors: BTreeMap<u64, Box<[u8; 4096]>> = BTreeMap::new();
        let index = self.payload_index(p);
        self.bat_sector(index, at | new_state, &mut sectors)?;
        if need_bitmap {
            self.bat_sector(bm_index, bm_at | PRESENT, &mut sectors)?;
        }
        let mut touched: Vec<u64> = Vec::new();
        if partial {
            for (sec_at, bit) in self.bit_places(p, bm_at, start, data.len()) {
                let slot = self.bitmap_slot_new(st, sec_at, need_bitmap)?;
                set_bitmap_bit(&mut st.bitmaps.slots[slot].data[..], bit);
                if touched.last() != Some(&sec_at) {
                    touched.push(sec_at);
                }
            }
        }
        // The sectors of bits as they are now (their unsaved bits go with them).
        let mut bitmaps: Vec<(u64, Box<[u8; 4096]>)> = Vec::new();
        for at in &touched {
            if let Some(b) = st.bitmaps.find(*at).map(|i| &st.bitmaps.slots[i]) {
                bitmaps.push((*at, b.data.clone()));
            }
        }
        let mut all: Vec<(u64, Box<[u8; 4096]>)> = sectors.into_iter().collect();
        all.extend(bitmaps);
        self.commit(st, all)?;
        st.bitmaps
            .slots
            .iter_mut()
            .filter(|b| touched.contains(&b.key))
            .for_each(|b| b.dirty = false);
        st.bat[index] = at | new_state;
        if need_bitmap {
            st.bat[bm_index] = bm_at | PRESENT;
        }
        Ok(())
    }

    /// Like `bitmap_slot`, but a sector of a bitmap block that was just
    /// made is zero without reading.
    fn bitmap_slot_new(&self, st: &mut State, at: u64, fresh: bool) -> io::Result<usize> {
        if fresh && st.bitmaps.find(at).is_none() {
            if st.bitmaps.is_full() {
                self.save_bitmaps(st)?;
            }
            return Ok(st.bitmaps.push(at, Box::new([0u8; 4096])));
        }
        self.bitmap_slot(st, at)
    }
}

/// The view of the replayed sectors for a read-only open.
fn overlay_of(entries: &[Entry]) -> io::Result<BTreeMap<u64, Box<[u8; 4096]>>> {
    let mut map: BTreeMap<u64, Box<[u8; 4096]>> = BTreeMap::new();
    let too_big = || bad(NAME, "the log holds too much to apply in memory; open the image for writing");
    for e in entries {
        for c in &e.changes {
            match c {
                Change::Data { at, sector } => {
                    map.insert(*at, sector.clone());
                }
                Change::Zero { at, len } => {
                    if map.len() as u64 + len / SECT > MAX_OVERLAY as u64 {
                        return Err(too_big());
                    }
                    for s in (*at..at + len).step_by(SECT as usize) {
                        map.insert(s, Box::new([0u8; 4096]));
                    }
                }
            }
        }
        if map.len() > MAX_OVERLAY {
            return Err(too_big());
        }
    }
    Ok(map)
}

/// Checks the BAT entries against the file: states, places inside the file,
/// no two blocks (or a block and a region) over each other.
fn check_bat(
    bat: &[u64],
    differencing: bool,
    ratio: u64,
    block_size: u64,
    len: u64,
    regions: &[Region],
    header: &Header,
) -> io::Result<()> {
    let mut spans: Vec<(u64, u64)> = regions.iter().map(|r| (r.off, r.len)).collect();
    let present = bat.iter().filter(|&&e| matches!(e & 7, PRESENT | PARTIALLY_PRESENT)).count();
    spans
        .try_reserve(present + 1)
        .map_err(|_| bad(NAME, "the BAT is too large for the memory there is"))?;
    spans.push((header.log_off(), header.log_len()));
    spans.retain(|s| s.1 > 0);
    for (i, &e) in bat.iter().enumerate() {
        let (state, at) = (e & 7, (e >> 20) << 20);
        let bitmap = i as u64 % (ratio + 1) == ratio;
        let size = if bitmap { MIB } else { block_size };
        match (bitmap, state) {
            (true, NOT_PRESENT) | (false, 0..=3) => {}
            (true, PRESENT) | (false, PRESENT | PARTIALLY_PRESENT) => {
                if state == PARTIALLY_PRESENT && !differencing {
                    return Err(bad(NAME, "a partially present block in a disk without a parent"));
                }
                if at < MIB || at.saturating_add(size) > len {
                    return Err(bad(NAME, "a block lies outside the file"));
                }
                spans.push((at, size));
            }
            _ => return Err(bad(NAME, "a BAT entry has an unknown state")),
        }
    }
    if any_overlap(&mut spans, |s| s) {
        return Err(bad(NAME, "two blocks or regions overlap"));
    }
    Ok(())
}

impl Container for Vhdx {
    fn format(&self) -> String {
        let kind = if self.differencing {
            "differencing"
        } else if self.fixed {
            "fixed"
        } else {
            "dynamic"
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
        let mut st = unpoisoned(&self.state);
        self.begin_session(&mut st)?;
        for p in pieces(offset, n, self.block_size) {
            self.write_block(&mut st, p.index, p.within, &buf[p.range])?;
        }
        Ok(n)
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        let mut st = unpoisoned(&self.state);
        self.save_bitmaps(&mut st)?;
        self.img.file.sync_data().map_err(ctx(NAME))
    }
}

impl Drop for Vhdx {
    fn drop(&mut self) {
        if !self.writable {
            return;
        }
        let mut st = unpoisoned(&self.state);
        if st.session && self.save_bitmaps(&mut st).is_ok() {
            // Everything is in its place: the log is empty again.
            let _ = write_header(&self.img.file, &mut st.header, |raw| raw[48..64].fill(0));
        }
    }
}

/// Sets bit `bit` of a sector bitmap block (the first sector is the low bit);
/// true when it was not set before.
fn set_bitmap_bit(bits: &mut [u8], bit: u64) -> bool {
    let (byte, mask) = ((bit / 8) as usize, 1u8 << (bit % 8));
    let new = bits[byte] & mask == 0;
    bits[byte] |= mask;
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_text_roundtrip() {
        let g = guid_bytes(REGION_BAT);
        assert_eq!(g[..4], [0x66, 0x77, 0xC2, 0x2D]);
        assert_eq!(guid_text(&g), REGION_BAT);
    }
}
