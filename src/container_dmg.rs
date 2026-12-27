//! DMG (UDIF) disk images: a data fork of raw and compressed chunks, a table
//! of blocks (`mish`, one per partition) in an XML property list (or, in old
//! images, in the resource fork), and a 512 byte `koly` trailer. The disk is
//! the partitions laid out at their sector numbers; what no chunk covers
//! reads as zeros.
//!
//! Reading: zlib (UDZO), bzip2 (UDBZ), LZFSE (ULFO) and ADC chunks, raw and
//! zero-filled ones. Writing: only images whose chunks are all raw or zero
//! (UDRW), in place; every compressed chunk is one unit, so those images are
//! read-only by design.

pub(super) use crate::disk::lax::{be32, be64, be16};
use super::imgio::{read_exact_at, write_all_at};
use super::imgio::Lru;
use crate::sync_util::unpoisoned;
use super::imgio::bad;
use super::{Container, Probe};
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[path = "container_dmg_codec.rs"]
mod codec;
#[path = "container_plist.rs"]
pub(super) mod plist;

pub(super) const PROBE: Probe = Probe {
    name: "DMG",
    extensions: &["dmg"],
    writable: true,
    open,
};

const SECTOR: u64 = 512;
const KOLY_SIZE: usize = 512;
/// The largest compressed chunk (in decompressed bytes).
const MAX_CHUNK: u64 = 1 << 20;
/// The largest XML table read.
const MAX_XML: u64 = 128 << 20;
/// Decompressed chunks kept for the next read.
const CACHE_SLOTS: usize = 8;
/// A disk of more sectors than this is not a disk image.
const MAX_SECTORS: u64 = 1 << 44;
const TAIL_SCAN: u64 = 4096;
/// Where a `mish` keeps its checksum, and how long that is.
const MISH_CHECKSUM: usize = 64;
const CHECKSUM_LEN: usize = 136;
const MISH_HEADER: usize = 204;
/// Block tables of one image and chunks in all of them: far past what
/// `hdiutil` writes (a table per partition).
const MAX_TABLES: usize = 4096;
/// The resource fork: where the map keeps the offset of its type list, and
/// the size of an entry of that list and of a reference list.
const RSRC_TYPE_LIST: usize = 24;
const RSRC_TYPE: usize = 8;
const RSRC_REF: usize = 12;
const MAX_CHUNKS: usize = 1 << 22;
const ENTRY: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Zero,
    Raw,
    Adc,
    Zlib,
    Bzip2,
    Lzfse,
}

impl Kind {
    /// The name of the kind of image that has these chunks; none for the
    /// chunks that are not compressed.
    fn variant(self) -> Option<&'static str> {
        match self {
            Kind::Zero | Kind::Raw => None,
            Kind::Adc => Some("UDCO, ADC"),
            Kind::Zlib => Some("UDZO, zlib"),
            Kind::Bzip2 => Some("UDBZ, bzip2"),
            Kind::Lzfse => Some("ULFO, LZFSE"),
        }
    }
}

/// A run of sectors of the disk and where its bytes are in the file.
struct Chunk {
    first: u64,
    count: u64,
    kind: Kind,
    off: u64,
    len: u64,
}

impl Chunk {
    fn end(&self) -> u64 {
        self.first + self.count
    }
}

/// What the trailer says.
struct Koly {
    data_off: u64,
    data_len: u64,
    rsrc_off: u64,
    rsrc_len: u64,
    xml_off: u64,
    xml_len: u64,
    sectors: u64,
    data_checksum: u32,
    master_checksum: u32,
}

impl Koly {
    /// The trailer in `b` (512 bytes); `None` unless it is a version 4
    /// trailer of the right size.
    fn parse(b: &[u8]) -> Option<Koly> {
        if b.len() < KOLY_SIZE
            || &b[..4] != b"koly"
            || be32(b, 4) != 4
            || be32(b, 8) != KOLY_SIZE as u32
        {
            return None;
        }
        Some(Koly {
            data_off: be64(b, 24),
            data_len: be64(b, 32),
            rsrc_off: be64(b, 40),
            rsrc_len: be64(b, 48),
            xml_off: be64(b, 216),
            xml_len: be64(b, 224),
            sectors: be64(b, 492),
            data_checksum: be32(b, 80),
            master_checksum: be32(b, 352),
        })
    }

    /// Whether every range the trailer names is inside a file of `len`.
    fn inside(&self, len: u64) -> bool {
        let ok = |off: u64, n: u64| off.checked_add(n).is_some_and(|e| e <= len);
        ok(self.data_off, self.data_len)
            && ok(self.rsrc_off, self.rsrc_len)
            && ok(self.xml_off, self.xml_len)
    }
}

/// Finds the trailer: 512 bytes before the end, a version 4 one among the
/// last bytes (an image with something appended), or at the start of the
/// file (the old position). Returns it and its position.
fn find_koly(file: &File, len: u64) -> io::Result<Option<(Koly, u64)>> {
    if len < KOLY_SIZE as u64 {
        return Ok(None);
    }
    let tail_len = len.min(TAIL_SCAN + KOLY_SIZE as u64);
    let base = len - tail_len;
    let mut tail = vec![0u8; tail_len as usize];
    read_exact_at(file, base, &mut tail)?;
    let at = tail.len() - KOLY_SIZE;
    if &tail[at..at + 4] == b"koly" {
        let k = Koly::parse(&tail[at..]).ok_or_else(|| bad("DMG", "unsupported trailer version"))?;
        return Ok(Some((k, base + at as u64)));
    }
    for pos in (0..at).rev() {
        if let Some(k) = Koly::parse(&tail[pos..]) {
            return Ok(Some((k, base + pos as u64)));
        }
    }
    let mut head = [0u8; KOLY_SIZE];
    read_exact_at(file, 0, &mut head)?;
    Ok(Koly::parse(&head).map(|k| (k, 0)))
}

/// Where a block table is in the file, for the checksum to be cleared.
enum Loc {
    /// The base64 text of an XML `data` element.
    Text(Range<u64>),
    /// The bytes of a resource.
    Binary(u64),
}

/// The checksums that stop being true with the first write.
struct Stale {
    koly_at: u64,
    data_checksum: bool,
    master_checksum: bool,
    mishes: Vec<Loc>,
}

impl Stale {
    fn any(&self) -> bool {
        self.data_checksum || self.master_checksum || !self.mishes.is_empty()
    }

    /// Marks every checksum as "none": the trailer first, then the block
    /// tables, so a cut leaves checksums that are all true or some "none".
    fn clear(&self, file: &File) -> io::Result<()> {
        let zeros = [0u8; CHECKSUM_LEN];
        if self.data_checksum {
            write_all_at(file, self.koly_at + 80, &zeros)?;
        }
        if self.master_checksum {
            write_all_at(file, self.koly_at + 352, &zeros)?;
        }
        for m in &self.mishes {
            match m {
                Loc::Binary(off) => write_all_at(file, off + MISH_CHECKSUM as u64, &zeros)?,
                Loc::Text(r) => {
                    let mut text = vec![0u8; (r.end - r.start) as usize];
                    read_exact_at(file, r.start, &mut text)?;
                    let mut blob = plist::base64(&text).map_err(|e| bad("DMG", e))?;
                    let end = MISH_CHECKSUM + CHECKSUM_LEN;
                    blob.get_mut(MISH_CHECKSUM..end)
                        .ok_or_else(|| bad("DMG", "block table too short"))?
                        .fill(0);
                    write_all_at(file, r.start, &plist::reencode(&text, &blob).map_err(|e| bad("DMG", e))?)?;
                }
            }
        }
        file.sync_all()
    }
}

/// An open DMG.
struct Dmg {
    file: File,
    chunks: Vec<Chunk>,
    sectors: u64,
    format: String,
    writable: bool,
    cache: Mutex<Lru<Arc<Vec<u8>>>>,
    /// Checksums to clear before the first write; `None` once done.
    stale: Mutex<Option<Stale>>,
}

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let len = meta.len();
    let mut head = [0u8; 8];
    if len >= 8 {
        read_exact_at(&file, 0, &mut head)?;
        if &head == b"encrcdsa" || &head == b"cdsaencr" {
            return Err(bad("DMG", 
                "encrypted image: DMG encryption is not supported, decrypt it first",
            ));
        }
    }
    let Some((koly, koly_at)) = find_koly(&file, len)? else {
        return Ok(None);
    };
    if !koly.inside(len) {
        return Err(bad("DMG", "the trailer points outside the file"));
    }
    let mut b = Builder {
        file: &file,
        len,
        data_off: koly.data_off,
        chunks: Vec::new(),
        mishes: Vec::new(),
        tables: 0,
    };
    if koly.xml_len > 0 {
        b.read_xml_table(&koly)?;
    } else if koly.rsrc_len > 0 {
        b.read_resource_table(&koly)?;
    } else {
        return Err(bad("DMG", "the image has no block table"));
    }
    let mut chunks = b.chunks;
    let stale = Stale {
        koly_at,
        data_checksum: koly.data_checksum != 0,
        master_checksum: koly.master_checksum != 0,
        mishes: b.mishes,
    };
    chunks.sort_by_key(|c| c.first);
    if chunks.windows(2).any(|w| w[0].end() > w[1].first) {
        return Err(bad("DMG", "chunks overlap"));
    }
    let covered = chunks.last().map_or(0, Chunk::end);
    let sectors = covered.max(koly.sectors);
    if sectors > MAX_SECTORS {
        return Err(bad("DMG", "the disk is too large"));
    }
    let raw_only = chunks.iter().all(|c| matches!(c.kind, Kind::Raw | Kind::Zero));
    let mut kinds: Vec<Kind> = Vec::new();
    for c in &chunks {
        if !matches!(c.kind, Kind::Raw | Kind::Zero) && !kinds.contains(&c.kind) {
            kinds.push(c.kind);
        }
    }
    let names: Vec<&str> = kinds.iter().filter_map(|k| k.variant()).collect();
    let format = match names.as_slice() {
        [] => "DMG (UDRW)".to_string(),
        [name] => format!("DMG ({name})"),
        many => format!("DMG (mixed: {})", many.join("; ")),
    };
    let writable = write && raw_only;
    let file = if writable {
        OpenOptions::new().read(true).write(true).open(path)?
    } else {
        file
    };
    Ok(Some(Box::new(Dmg {
        file,
        chunks,
        sectors,
        format,
        writable,
        cache: Mutex::new(Lru::new(CACHE_SLOTS)),
        stale: Mutex::new(stale.any().then_some(stale)),
    })))
}

/// Collects the chunks of every block table of an image.
struct Builder<'a> {
    file: &'a File,
    len: u64,
    data_off: u64,
    chunks: Vec<Chunk>,
    mishes: Vec<Loc>,
    /// Block tables read so far.
    tables: usize,
}

impl Builder<'_> {
    fn read_xml_table(&mut self, koly: &Koly) -> io::Result<()> {
        if koly.xml_len > MAX_XML {
            return Err(bad("DMG", "the block table is too large"));
        }
        let mut xml = vec![0u8; koly.xml_len as usize];
        read_exact_at(self.file, koly.xml_off, &mut xml)?;
        let root = plist::parse(&xml).map_err(|e| bad("DMG", format!("property list: {e}")))?;
        let blkx = root
            .get("resource-fork")
            .and_then(|r| r.get("blkx"))
            .and_then(plist::Value::as_array)
            .ok_or_else(|| bad("DMG", "the property list has no block tables"))?;
        for entry in blkx {
            let (blob, span) = entry
                .get("Data")
                .and_then(plist::Value::as_data)
                .ok_or_else(|| bad("DMG", "a block table has no data"))?;
            let loc = Loc::Text(
                koly.xml_off + span.start as u64..koly.xml_off + span.end as u64,
            );
            self.add_mish(blob, loc)?;
        }
        Ok(())
    }

    /// The old layout: the tables are `blkx` resources of the resource fork.
    fn read_resource_table(&mut self, koly: &Koly) -> io::Result<()> {
        if koly.rsrc_len > MAX_XML {
            return Err(bad("DMG", "the resource fork is too large"));
        }
        let mut rf = vec![0u8; koly.rsrc_len as usize];
        read_exact_at(self.file, koly.rsrc_off, &mut rf)?;
        let bad = || bad("DMG", "damaged resource fork");
        let (data, map) = (be32(&rf, 0) as usize, be32(&rf, 4) as usize);
        let types = map + usize::from(be16(&rf, map + RSRC_TYPE_LIST));
        let n_types = usize::from(be16(&rf, types)).wrapping_add(1) & 0xFFFF;
        for t in 0..n_types {
            let e = types + 2 + t * RSRC_TYPE;
            if rf.get(e..e + RSRC_TYPE).ok_or_else(bad)?[..4] != *b"blkx" {
                continue;
            }
            let n_refs = usize::from(be16(&rf, e + 4)) + 1;
            let refs = types + usize::from(be16(&rf, e + 6));
            for r in 0..n_refs {
                let at = refs + r * RSRC_REF;
                let res = data + (be32(&rf, at + 4) & 0x00FF_FFFF) as usize;
                let n = be32(&rf, res) as usize;
                let blob = rf.get(res + 4..res + 4 + n).ok_or_else(bad)?;
                let off = koly.rsrc_off + (res + 4) as u64;
                self.add_mish(blob, Loc::Binary(off))?;
            }
        }
        Ok(())
    }

    fn add_mish(&mut self, blob: &[u8], loc: Loc) -> io::Result<()> {
        if blob.len() < MISH_HEADER || &blob[..4] != b"mish" {
            return Err(bad("DMG", "damaged block table"));
        }
        self.tables += 1;
        if self.tables > MAX_TABLES {
            return Err(bad("DMG", "too many block tables"));
        }
        if be32(blob, MISH_CHECKSUM) != 0 {
            self.mishes.push(loc);
        }
        let first = be64(blob, 8);
        let total = be64(blob, 16);
        let data_start = be64(blob, 24);
        let count = be32(blob, 200) as usize;
        if count > (blob.len() - MISH_HEADER) / ENTRY {
            return Err(bad("DMG", "a block table is shorter than it says"));
        }
        if first > MAX_SECTORS || total > MAX_SECTORS {
            return Err(bad("DMG", "a partition is out of range"));
        }
        for i in 0..count {
            let e = &blob[MISH_HEADER + i * ENTRY..MISH_HEADER + (i + 1) * ENTRY];
            let kind = match be32(e, 0) {
                0x0000_0000 | 0x0000_0002 => Kind::Zero,
                0x0000_0001 => Kind::Raw,
                0x8000_0004 => Kind::Adc,
                0x8000_0005 => Kind::Zlib,
                0x8000_0006 => Kind::Bzip2,
                0x8000_0007 => Kind::Lzfse,
                0x7FFF_FFFE => continue,
                0xFFFF_FFFF => break,
                0x8000_0008 => return Err(bad("DMG", "LZMA chunks (ULMO) are not supported")),
                _ => return Err(bad("DMG", "unknown chunk type")),
            };
            let (sector, count) = (be64(e, 8), be64(e, 16));
            if sector.checked_add(count).is_none_or(|end| end > total) {
                return Err(bad("DMG", "a chunk lies outside its partition"));
            }
            if count == 0 {
                continue;
            }
            let (off, clen) = (be64(e, 24), be64(e, 32));
            let mut chunk = Chunk {
                first: first + sector,
                count,
                kind,
                off: 0,
                len: clen,
            };
            if kind != Kind::Zero {
                chunk.off = self
                    .data_off
                    .checked_add(data_start)
                    .and_then(|o| o.checked_add(off))
                    .ok_or_else(|| bad("DMG", "a chunk lies outside the file"))?;
                if chunk.off.checked_add(clen).is_none_or(|end| end > self.len) {
                    return Err(bad("DMG", "a chunk lies outside the file"));
                }
                let bytes = count * SECTOR;
                match kind {
                    Kind::Raw if clen < bytes => return Err(bad("DMG", "a raw chunk is too short")),
                    Kind::Raw => {}
                    _ if bytes > MAX_CHUNK || clen > 2 * MAX_CHUNK => {
                        return Err(bad("DMG", "a compressed chunk is too large"));
                    }
                    _ => {}
                }
            }
            if self.chunks.len() >= MAX_CHUNKS {
                return Err(bad("DMG", "too many chunks"));
            }
            self.chunks.push(chunk);
        }
        Ok(())
    }
}

impl Dmg {
    /// How much of a transfer of `left` bytes at `pos` lands in one place:
    /// a chunk (its index and the offset inside it), or the gap before the
    /// next one.
    fn piece_at(&self, pos: u64, left: usize) -> (usize, Option<(usize, u64)>) {
        let (i, inside) = self.find(pos / SECTOR);
        if let Some(c) = self.chunks.get(i).filter(|_| inside) {
            let within = pos - c.first * SECTOR;
            let n = left.min((c.count * SECTOR - within).min(usize::MAX as u64) as usize);
            (n, Some((i, within)))
        } else {
            let gap = self.chunks.get(i).map_or(u64::MAX, |c| c.first * SECTOR - pos);
            (left.min(gap.min(usize::MAX as u64) as usize), None)
        }
    }

    /// As [`Dmg::piece_at`], with where in the file the piece is when it is
    /// stored plain.
    fn place(&self, pos: u64, left: usize) -> (usize, Option<u64>) {
        let (n, chunk) = self.piece_at(pos, left);
        let at = chunk.and_then(|(i, within)| {
            let c = &self.chunks[i];
            (c.kind == Kind::Raw).then_some(c.off + within)
        });
        (n, at)
    }

    /// The index of the chunk that has `sector`, and whether it does (when
    /// not, the index is that of the next chunk).
    fn find(&self, sector: u64) -> (usize, bool) {
        let i = self.chunks.partition_point(|c| c.end() <= sector);
        (i, self.chunks.get(i).is_some_and(|c| c.first <= sector))
    }

    /// The decompressed bytes of chunk `i`.
    fn unpack(&self, i: usize) -> io::Result<Arc<Vec<u8>>> {
        if let Some(data) = unpoisoned(&self.cache).get(i as u64) {
            return Ok(data.clone());
        }
        let c = &self.chunks[i];
        let mut packed = vec![0u8; c.len as usize];
        read_exact_at(&self.file, c.off, &mut packed)?;
        let data = codec::decode(c.kind, &packed, (c.count * SECTOR) as usize)
            .map(Arc::new)
            .map_err(|e| bad("DMG", &e))?;
        unpoisoned(&self.cache).put(i as u64, data.clone());
        Ok(data)
    }
}

impl Container for Dmg {
    fn format(&self) -> String {
        self.format.clone()
    }

    fn size(&self) -> u64 {
        self.sectors * SECTOR
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.size();
        if offset >= size {
            return Ok(0);
        }
        let want = buf.len().min((size - offset) as usize);
        let mut done = 0usize;
        while done < want {
            let (n, chunk) = self.piece_at(offset + done as u64, want - done);
            let Some((i, within)) = chunk else {
                // A gap reads as zeros up to the next chunk.
                buf[done..done + n].fill(0);
                done += n;
                continue;
            };
            let c = &self.chunks[i];
            let out = &mut buf[done..done + n];
            match c.kind {
                Kind::Zero => out.fill(0),
                Kind::Raw => read_exact_at(&self.file, c.off + within, out)?,
                _ => {
                    let data = self.unpack(i)?;
                    out.copy_from_slice(&data[within as usize..within as usize + n]);
                }
            }
            done += n;
        }
        Ok(done)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "DMG: compressed images (UDZO/UDBZ/ULFO) are read-only; convert to UDRW first",
            ));
        }
        let size = self.size();
        super::check_span("DMG", size, offset, buf.len())?;
        // The whole span is checked first: a write that is refused changes
        // nothing.
        let mut done = 0usize;
        while done < buf.len() {
            let (n, raw_at) = self.place(offset + done as u64, buf.len() - done);
            if raw_at.is_none() && buf[done..done + n].iter().any(|&b| b != 0) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "DMG: the image stores no data for unallocated or zero-filled areas, so they \
                     cannot be written in place; convert it to a fully allocated UDRW image first",
                ));
            }
            done += n;
        }
        // Writing makes every checksum of the image untrue: they say "none"
        // before the first byte changes.
        {
            let mut stale = unpoisoned(&self.stale);
            if let Some(s) = stale.as_ref() {
                s.clear(&self.file)?;
                *stale = None;
            }
        }
        let mut done = 0usize;
        while done < buf.len() {
            let (n, raw_at) = self.place(offset + done as u64, buf.len() - done);
            // What has no place was checked to be zeros, which it reads as.
            if let Some(at) = raw_at
                && let Err(e) = write_all_at(&self.file, at, &buf[done..done + n])
            {
                // Nothing is undone: the data there may be partly new, and
                // the image no longer carries checksums that would tell.
                crate::applog::warn(&format!(
                    "DMG: a write failed {done} bytes into {} at {offset}; that area may hold partly new data \
                     and the image's checksums are already \"none\": {e}",
                    buf.len()
                ));
                return Err(e);
            }
            done += n;
        }
        Ok(done)
    }

    fn flush(&self) -> io::Result<()> {
        if self.writable {
            self.file.sync_data()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed) ^ (i >> 8) as u8).collect()
    }

    /// One entry of a block table: type, first sector, sectors, payload.
    type Entry = (u32, u64, u64, Vec<u8>);

    fn mish(first: u64, total: u64, ck: u32, entries: &[Entry], offs: &[u64]) -> Vec<u8> {
        let mut m = vec![0u8; MISH_HEADER];
        m[..4].copy_from_slice(b"mish");
        m[4..8].copy_from_slice(&1u32.to_be_bytes());
        m[8..16].copy_from_slice(&first.to_be_bytes());
        m[16..24].copy_from_slice(&total.to_be_bytes());
        m[MISH_CHECKSUM..MISH_CHECKSUM + 4].copy_from_slice(&ck.to_be_bytes());
        m[200..204].copy_from_slice(&(entries.len() as u32).to_be_bytes());
        for ((ty, sector, count, payload), off) in entries.iter().zip(offs) {
            m.extend_from_slice(&ty.to_be_bytes());
            m.extend_from_slice(&0u32.to_be_bytes());
            m.extend_from_slice(&sector.to_be_bytes());
            m.extend_from_slice(&count.to_be_bytes());
            m.extend_from_slice(&off.to_be_bytes());
            m.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        m
    }

    /// An image of partitions `(first sector, sectors, entries)`; the data
    /// fork holds the payloads in order. `ck` is the checksum type to write.
    fn build(parts: &[(u64, u64, Vec<Entry>)], ck: u32, total: u64) -> Vec<u8> {
        let mut img = Vec::new();
        let mut tables = Vec::new();
        for (first, count, entries) in parts {
            let mut offs = Vec::new();
            for e in entries {
                offs.push(img.len() as u64);
                img.extend_from_slice(&e.3);
            }
            tables.push(mish(*first, *count, ck, entries, &offs));
        }
        let mut xml = String::from("<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n<key>resource-fork</key>\n<dict>\n<key>blkx</key>\n<array>\n");
        for t in &tables {
            let b64 = String::from_utf8(plist::base64_encode(t)).unwrap();
            let wrapped: Vec<&str> = b64.as_bytes().chunks(60).map(|c| std::str::from_utf8(c).unwrap()).collect();
            xml.push_str(&format!("<dict><key>Data</key>\n<data>\n{}\n</data>\n<key>ID</key><string>0</string></dict>\n", wrapped.join("\n")));
        }
        xml.push_str("</array>\n</dict>\n</dict>\n</plist>\n");
        let xml_off = img.len() as u64;
        img.extend_from_slice(xml.as_bytes());
        let mut k = vec![0u8; KOLY_SIZE];
        k[..4].copy_from_slice(b"koly");
        k[4..8].copy_from_slice(&4u32.to_be_bytes());
        k[8..12].copy_from_slice(&512u32.to_be_bytes());
        k[32..40].copy_from_slice(&xml_off.to_be_bytes());
        k[80..84].copy_from_slice(&ck.to_be_bytes());
        k[216..224].copy_from_slice(&xml_off.to_be_bytes());
        k[224..232].copy_from_slice(&(xml.len() as u64).to_be_bytes());
        k[352..356].copy_from_slice(&ck.to_be_bytes());
        k[492..500].copy_from_slice(&total.to_be_bytes());
        img.extend_from_slice(&k);
        img
    }

    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new(name: &str, data: &[u8]) -> Tmp {
            let p = std::env::temp_dir().join(format!("rawfs-dmg-{name}-{}", std::process::id()));
            std::fs::write(&p, data).unwrap();
            Tmp(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn zlib(d: &[u8]) -> Vec<u8> {
        miniz_oxide::deflate::compress_to_vec_zlib(d, 6)
    }

    fn read_all(c: &dyn Container) -> Vec<u8> {
        let mut v = vec![0u8; c.size() as usize];
        let mut at = 0;
        while at < v.len() {
            let n = c.read_at(at as u64, &mut v[at..]).unwrap();
            assert!(n > 0);
            at += n;
        }
        v
    }

    #[test]
    fn reads_every_chunk_kind_and_gaps() {
        let a = pattern(4096, 1);
        let b = pattern(2048, 2);
        let c = pattern(1024, 3);
        // sectors: 0..8 zlib, 8..12 raw, 12..16 zero, 16..20 gap, 20..22 ADC
        // (a literal run), 22..24 ignore.
        let adc: Vec<u8> = c.chunks(128).flat_map(|p| [0x80 | (p.len() as u8 - 1)].into_iter().chain(p.iter().copied())).collect();
        let entries = vec![
            (0x8000_0005, 0, 8, zlib(&a)),
            (1, 8, 4, b.clone()),
            (0, 12, 4, vec![]),
            (0x8000_0004, 20, 2, adc),
            (2, 22, 2, vec![]),
            (0x7FFF_FFFE, 24, 0, vec![]),
            (0xFFFF_FFFF, 24, 0, vec![]),
        ];
        let img = build(&[(0, 24, entries)], 0, 24);
        let t = Tmp::new("kinds", &img);
        let d = open(&t.0, false).unwrap().unwrap();
        assert_eq!(d.format(), "DMG (mixed: UDZO, zlib; UDCO, ADC)");
        let mut want = a.clone();
        want.extend_from_slice(&b);
        want.extend_from_slice(&[0; 2048]);
        want.extend_from_slice(&[0; 2048]);
        want.extend_from_slice(&c);
        want.extend_from_slice(&[0; 1024]);
        assert_eq!(d.size(), 24 * 512);
        assert_eq!(read_all(d.as_ref()), want);
        // Unaligned reads across chunk edges.
        for (off, n) in [(1u64, 5000usize), (4090, 20), (8190, 9000), (10_000, 1)] {
            let mut buf = vec![0xAA; n];
            let got = d.read_at(off, &mut buf).unwrap();
            assert_eq!(&buf[..got], &want[off as usize..off as usize + got]);
        }
        assert_eq!(d.read_at(24 * 512, &mut [0u8; 4]).unwrap(), 0);
    }

    #[test]
    fn several_partitions_and_the_size_of_the_trailer() {
        let p0 = pattern(1024, 4);
        let p1 = pattern(512, 5);
        let img = build(
            &[(0, 2, vec![(1, 0, 2, p0.clone())]), (10, 1, vec![(1, 0, 1, p1.clone())])],
            0,
            20,
        );
        let t = Tmp::new("parts", &img);
        let d = open(&t.0, false).unwrap().unwrap();
        assert_eq!(d.size(), 20 * 512);
        let all = read_all(d.as_ref());
        assert_eq!(&all[..1024], &p0[..]);
        assert!(all[1024..5120].iter().all(|&x| x == 0));
        assert_eq!(&all[5120..5632], &p1[..]);
    }

    #[test]
    fn raw_images_are_written_in_place_and_checksums_cleared() {
        let a = pattern(8192, 9);
        let img = build(&[(0, 16, vec![(1, 0, 16, a.clone())])], 2, 16);
        let t = Tmp::new("rw", &img);
        assert!(open(&t.0, false).unwrap().unwrap().write_at(0, b"x").is_err());
        let d = open(&t.0, true).unwrap().unwrap();
        assert_eq!(d.format(), "DMG (UDRW)");
        assert_eq!(d.write_at(1000, &[0xEE; 3000]).unwrap(), 3000);
        assert!(d.write_at(8190, &[1; 4]).is_err());
        d.flush().unwrap();
        let mut want = a;
        want[1000..4000].fill(0xEE);
        drop(d);
        let after = std::fs::read(&t.0).unwrap();
        assert_eq!(&after[..8192], &want[..]);
        // The checksums say "none" now, and the table still parses.
        assert_eq!(be32(&after, after.len() - 512 + 80), 0);
        assert_eq!(be32(&after, after.len() - 512 + 352), 0);
        let d = open(&t.0, false).unwrap().unwrap();
        assert_eq!(read_all(d.as_ref()), want);
        let xml = &after[8192..after.len() - 512];
        let root = plist::parse(xml).unwrap();
        let blob = root.get("resource-fork").unwrap().get("blkx").unwrap().as_array().unwrap()[0]
            .get("Data")
            .unwrap()
            .as_data()
            .unwrap()
            .0
            .to_vec();
        assert_eq!(be32(&blob, MISH_CHECKSUM), 0);
    }

    #[test]
    fn writes_into_unallocated_areas_are_refused_unless_zero() {
        let img = build(&[(0, 8, vec![(1, 0, 4, pattern(2048, 1)), (0, 4, 4, vec![])])], 0, 8);
        let t = Tmp::new("hole", &img);
        let d = open(&t.0, true).unwrap().unwrap();
        d.write_at(2048, &[0; 100]).unwrap();
        let e = d.write_at(2048, &[1; 100]).unwrap_err();
        assert!(e.to_string().contains("unallocated"), "{e}");
    }

    #[test]
    fn compressed_images_are_read_only_by_design() {
        let img = build(&[(0, 8, vec![(0x8000_0005, 0, 8, zlib(&[3u8; 4096]))])], 0, 8);
        let t = Tmp::new("ro", &img);
        let d = open(&t.0, true).unwrap().unwrap();
        assert_eq!(d.format(), "DMG (UDZO, zlib)");
        let e = d.write_at(0, b"x").unwrap_err();
        assert_eq!(
            e.to_string(),
            "DMG: compressed images (UDZO/UDBZ/ULFO) are read-only; convert to UDRW first"
        );
    }

    #[test]
    fn encrypted_images_are_refused() {
        let mut img = b"encrcdsa".to_vec();
        img.resize(4096, 0);
        let t = Tmp::new("enc", &img);
        let e = open(&t.0, false).err().unwrap();
        assert!(e.to_string().contains("DMG encryption"), "{e}");
    }

    #[test]
    fn the_trailer_can_be_at_the_start_or_before_junk() {
        let body = build(&[(0, 2, vec![(1, 0, 2, pattern(1024, 8))])], 0, 2);
        // Appended junk after the trailer.
        let mut junk = body.clone();
        junk.extend_from_slice(&[0x55; 700]);
        let t = Tmp::new("junk", &junk);
        let d = open(&t.0, false).unwrap().unwrap();
        assert_eq!(read_all(d.as_ref()), pattern(1024, 8));
        // The trailer in front of the data (offsets stay file offsets).
        let koly = body[body.len() - 512..].to_vec();
        let mut front = koly;
        front.extend_from_slice(&body[..body.len() - 512]);
        for f in [24usize, 40, 216] {
            let v = be64(&front, f) + 512;
            front[f..f + 8].copy_from_slice(&v.to_be_bytes());
        }
        // Chunk offsets are relative to the data fork, which now starts at 512.
        front[24..32].copy_from_slice(&512u64.to_be_bytes());
        let t = Tmp::new("front", &front);
        let d = open(&t.0, false).unwrap().unwrap();
        assert_eq!(read_all(d.as_ref()), pattern(1024, 8));
    }

    #[test]
    fn other_files_are_not_dmg() {
        let t = Tmp::new("plain", &vec![0x11u8; 100_000]);
        assert!(open(&t.0, false).unwrap().is_none());
        let t = Tmp::new("tiny", b"abc");
        assert!(open(&t.0, false).unwrap().is_none());
    }

    #[test]
    fn damaged_tables_are_errors_never_panics() {
        let a = pattern(4096, 1);
        let entries = vec![(0x8000_0005, 0, 8, zlib(&a)), (1, 8, 4, pattern(2048, 2))];
        let img = build(&[(0, 12, entries)], 2, 12);
        let t = Tmp::new("fuzz", &img);
        let mut x = 12345u32;
        for round in 0..600 {
            let mut bad = img.clone();
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            // The trailer, or any other byte.
            let at = if round % 2 == 0 {
                bad.len() - 512 + (x as usize % 512)
            } else {
                x as usize % bad.len()
            };
            bad[at] = bad[at].wrapping_add(1 + (x >> 24) as u8 % 200);
            std::fs::write(&t.0, &bad).unwrap();
            if let Ok(Some(d)) = open(&t.0, false) {
                let mut buf = vec![0u8; 4096];
                let end = d.size().min(1 << 22);
                let mut off = 0;
                while off < end {
                    if d.read_at(off, &mut buf).unwrap_or(0) == 0 {
                        break;
                    }
                    off += 4096;
                }
            }
        }
    }
}
