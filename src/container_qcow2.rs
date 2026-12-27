//! QCOW2 images (QEMU copy-on-write disks, versions 2 and 3), read and
//! written: L1/L2 mapping, backing files, compressed clusters (deflate and
//! zstd), zero clusters, extended L2 entries (subclusters), external data
//! files, and the safe writes of `container_qcow2_write.rs`.
//!
//! Not handled, and refused with a message that names QCOW2: encrypted
//! images (AES, LUKS), version 1 (the old QCOW), images marked corrupt, and
//! writes to an image that was not closed cleanly. Internal snapshots are
//! left alone: the active image is what is read and written.

use crate::sync_util::unpoisoned;
use crate::disk::lax::{be32, be64};
use super::imgio::{
    has_signature,
    ImgFile, Lru, bad, coalesce, inflate, open_backing, read_full, unzstd,
};
use super::{Container, Probe};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

#[path = "container_qcow2_write.rs"]
mod write;

pub(super) const PROBE: Probe = Probe {
    name: "QCOW2",
    extensions: &["qcow2", "qcow"],
    writable: true,
    open,
};

const FMT: &str = "QCOW2";
const MAGIC: &[u8; 4] = b"QFI\xfb";
/// L1/L2 entry: the table or cluster is used by this image alone.
const COPIED: u64 = 1 << 63;
/// L2 entry: the cluster is compressed.
const COMPRESSED: u64 = 1 << 62;
/// L1/L2 entry: bits 9 to 55 hold the host offset.
const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
/// The largest L1 table QEMU opens (32 MiB of entries).
const MAX_L1: u64 = (32 << 20) / 8;
/// The largest refcount table QEMU opens.
const MAX_REFTABLE: u64 = 8 << 20;
const INCOMPAT_DIRTY: u64 = 1;
const INCOMPAT_CORRUPT: u64 = 2;
const INCOMPAT_DATA_FILE: u64 = 4;
const INCOMPAT_COMPRESSION: u64 = 8;
const INCOMPAT_EXT_L2: u64 = 16;
const INCOMPAT_KNOWN: u64 = 0x1f;
const AUTOCLEAR_RAW_DATA: u64 = 2;
const EXT_BACKING_FORMAT: u32 = 0xe279_2aca;
const EXT_DATA_FILE: u32 = 0x4441_5441;

/// What an L2 entry says about a cluster of the disk.
#[derive(Clone, Copy)]
enum Map {
    /// Not allocated: reads come from the backing disk, or are zeros.
    Unalloc,
    /// Reads as zeros; the host offset is the preallocation, if any.
    Zero(u64),
    /// Stored as it is at `host`. With extended L2 entries `sub` is the
    /// (allocated, zero) subcluster bitmaps.
    Data {
        host: u64,
        copied: bool,
        sub: Option<(u32, u32)>,
    },
    /// Compressed; the entry says where.
    Compressed(u64),
}

/// An L2 entry and where it lives.
struct Ent {
    idx: u64,
    e0: u64,
    e1: u64,
}

struct Q {
    f: ImgFile,
    /// The external data file, when the image has one.
    data: Option<ImgFile>,
    backing: Option<Box<dyn Container>>,
    bits: u32,
    cs: u64,
    size: u64,
    version: u32,
    ext: bool,
    /// Bytes of an L2 entry (8, or 16 with extended entries).
    ent: u64,
    /// Entries of an L2 table.
    l2n: u64,
    zstd: bool,
    l1_off: u64,
    l1: Vec<u64>,
    l2c: Lru<Vec<u8>>,
    comp: Lru<Vec<u8>>,
    /// The refcounts, loaded for images opened for writing.
    rc: Option<write::Rc>,
    /// The header's auto-clear bits.
    autoclear: u64,
    /// Whether the header is ready for the first write.
    prepared: bool,
    /// Whether data or metadata was written since the last sync.
    unsynced: bool,
}

struct Qcow2 {
    q: Mutex<Q>,
    size: u64,
    text: String,
    writable: bool,
}

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    if !path.is_file() {
        return Ok(None);
    }
    // A read that fails is an error of the disk, not an unknown format.
    let probe = ImgFile::open(path, false)?;
    if !has_signature(MAGIC, |b| probe.read_upto(0, b))? {
        return Ok(None);
    }
    drop(probe);
    let q = Q::open(path, write)?;
    let mut parts: Vec<&str> = Vec::new();
    if q.backing.is_some() {
        parts.push("backing file");
    }
    if q.data.is_some() {
        parts.push("external data file");
    }
    if q.ext {
        parts.push("extended L2");
    }
    if q.zstd {
        parts.push("zstd");
    }
    let mut text = format!("QCOW2 v{}", q.version);
    if !parts.is_empty() {
        text = format!("{text} ({})", parts.join(", "));
    }
    let size = q.size;
    Ok(Some(Box::new(Qcow2 {
        q: Mutex::new(q),
        size,
        text,
        writable: write,
    })))
}

impl Qcow2 {
    fn lock(&self) -> MutexGuard<'_, Q> {
        unpoisoned(&self.q)
    }
}

impl Container for Qcow2 {
    fn format(&self) -> String {
        self.text.clone()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.lock().read(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if super::write_span("QCOW2", self.writable, self.size, offset, buf.len())? == 0 {
            return Ok(0);
        }
        self.lock().write(offset, buf)?;
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        self.lock().sync()
    }
}

/// The fixed fields of the header, checked.
struct Header {
    version: u32,
    size: u64,
    incompat: u64,
    autoclear: u64,
    order: u32,
    header_len: usize,
}

fn parse_header(hdr: &[u8], file_len: u64, write: bool) -> io::Result<Header> {
    let version = be32(hdr, 4);
    match version {
        2 | 3 => {}
        1 => return Err(bad(FMT, "version 1 (the old QCOW format) is not supported")),
        _ => return Err(bad(FMT, "unknown version")),
    }
    let bits = be32(hdr, 20);
    if !(9..=21).contains(&bits) {
        return Err(bad(FMT, "unsupported cluster size"));
    }
    if be32(hdr, 32) != 0 {
        return Err(bad(FMT, "encryption (AES or LUKS) is not supported"));
    }
    let (incompat, autoclear, order, header_len) = if version == 3 {
        if hdr.len() < 104 {
            return Err(bad(FMT, "the header is cut short"));
        }
        let hl = be32(hdr, 100) as usize;
        if hl < 104 || !hl.is_multiple_of(8) || hl > hdr.len() {
            return Err(bad(FMT, "the header length is wrong"));
        }
        let order = be32(hdr, 96);
        if order > 6 {
            return Err(bad(FMT, "the refcount width is wrong"));
        }
        (be64(hdr, 72), be64(hdr, 88), order, hl)
    } else {
        (0, 0, 4, 72)
    };
    if incompat & !INCOMPAT_KNOWN != 0 {
        return Err(bad(
            FMT,
            format!(
                "uses a feature this program does not know (incompatible bits {:#x})",
                incompat & !INCOMPAT_KNOWN
            ),
        ));
    }
    if incompat & INCOMPAT_CORRUPT != 0 {
        return Err(bad(
            FMT,
            "the image is marked corrupt; repair it with qemu-img check -r all",
        ));
    }
    if write && incompat & INCOMPAT_DIRTY != 0 {
        return Err(bad(
            FMT,
            "the image was not closed cleanly (dirty bit); run qemu-img check -r all before writing",
        ));
    }
    let size = be64(hdr, 24);
    if size > 1 << 62 || file_len < 72 {
        return Err(bad(FMT, "the virtual size is wrong"));
    }
    Ok(Header {
        version,
        size,
        incompat,
        autoclear,
        order,
        header_len,
    })
}

/// The header extensions that matter: the backing format and the data file.
fn parse_extensions(hdr: &[u8], mut at: usize) -> io::Result<(Option<String>, Option<String>)> {
    let (mut backing_fmt, mut data_file) = (None, None);
    while at + 8 <= hdr.len() {
        let kind = be32(hdr, at);
        let len = be32(hdr, at + 4) as usize;
        if kind == 0 {
            break;
        }
        let body = at + 8;
        let end = body
            .checked_add(len)
            .filter(|e| *e <= hdr.len())
            .ok_or_else(|| bad(FMT, "a header extension is truncated"))?;
        let text = || {
            String::from_utf8(hdr[body..end].to_vec())
                .map_err(|_| bad(FMT, "a header extension is not text"))
        };
        match kind {
            EXT_BACKING_FORMAT => backing_fmt = Some(text()?),
            EXT_DATA_FILE => data_file = Some(text()?),
            _ => {}
        }
        at = end.next_multiple_of(8);
    }
    Ok((backing_fmt, data_file))
}

impl Q {
    fn open(path: &Path, write: bool) -> io::Result<Q> {
        let f = ImgFile::open(path, write)?;
        let file_len = f.len()?;
        let mut first = [0u8; 32];
        if f.read_upto(0, &mut first)? < first.len() {
            return Err(bad(FMT, "the header is truncated"));
        }
        let bits = be32(&first, 20);
        if !(9..=21).contains(&bits) {
            return Err(bad(FMT, "unsupported cluster size"));
        }
        let cs = 1u64 << bits;
        let mut hdr = vec![0u8; cs.min(file_len) as usize];
        f.read_exact_at(0, &mut hdr)?;
        if hdr.len() < 72 {
            return Err(bad(FMT, "the header is truncated"));
        }
        let h = parse_header(&hdr, file_len, write)?;
        let ext = h.incompat & INCOMPAT_EXT_L2 != 0;
        if ext && bits < 14 {
            return Err(bad(FMT, "extended L2 entries need clusters of 16 KiB or more"));
        }
        let zstd = if h.incompat & INCOMPAT_COMPRESSION != 0 {
            match hdr.get(104) {
                Some(1) if h.header_len > 104 => true,
                _ => return Err(bad(FMT, "unknown compression type")),
            }
        } else {
            false
        };
        let ent = if ext { 16 } else { 8 };
        let l2n = cs / ent;
        let span = u128::from(cs) * u128::from(l2n);
        let need = u128::from(h.size).div_ceil(span) as u64;
        let l1_size = u64::from(be32(&hdr, 36));
        if l1_size < need || l1_size > MAX_L1 {
            return Err(bad(FMT, "the L1 table has a wrong size"));
        }
        let l1_off = be64(&hdr, 40);
        let mut l1 = Vec::new();
        if l1_size > 0 {
            if l1_off == 0 || !l1_off.is_multiple_of(cs) || l1_off.saturating_add(l1_size * 8) > file_len {
                return Err(bad(FMT, "the L1 table is outside the file"));
            }
            let mut raw = vec![0u8; (l1_size * 8) as usize];
            f.read_exact_at(l1_off, &mut raw)?;
            l1 = (0..l1_size as usize).map(|i| be64(&raw, i * 8)).collect();
        }
        let (backing_fmt, data_name) = parse_extensions(&hdr, h.header_len)?;
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let data = if h.incompat & INCOMPAT_DATA_FILE != 0 {
            let name = data_name.ok_or_else(|| bad(FMT, "the external data file is not named"))?;
            Some(open_data_file(dir, &name, write)?)
        } else {
            None
        };
        let backing = open_backing_file(&hdr, path, backing_fmt.as_deref())?;
        let slots = ((4 << 20) / cs).clamp(4, 64) as usize;
        let mut q = Q {
            f,
            data,
            backing,
            bits,
            cs,
            size: h.size,
            version: h.version,
            ext,
            ent,
            l2n,
            zstd,
            l1_off,
            l1,
            l2c: Lru::new(slots),
            comp: Lru::new(slots.min(16)),
            rc: None,
            autoclear: h.autoclear,
            prepared: false,
            unsynced: false,
        };
        if write {
            q.rc = Some(write::Rc::load(&q.f, &hdr, h.order, cs, file_len)?);
        }
        Ok(q)
    }

    /// The L2 table at `off` (from the cache or read now).
    fn l2_table(&mut self, off: u64) -> io::Result<&mut Vec<u8>> {
        let (f, cs) = (&self.f, self.cs);
        self.l2c
            .get_or_load(off, || {
                if !off.is_multiple_of(cs) || off == 0 || off.saturating_add(cs) > f.len()? {
                    return Err(bad(FMT, "an L2 table is outside the file"));
                }
                let mut t = vec![0u8; cs as usize];
                f.read_exact_at(off, &mut t)?;
                Ok(t)
            })
    }

    /// The L2 entry of guest cluster `ci`.
    fn entry(&mut self, ci: u64) -> io::Result<Ent> {
        let idx = ci % self.l2n;
        let l1e = *self
            .l1
            .get((ci / self.l2n) as usize)
            .ok_or_else(|| bad(FMT, "a cluster is outside the L1 table"))?;
        let l2_off = l1e & OFFSET_MASK;
        if l2_off == 0 {
            return Ok(Ent {
                idx,
                e0: 0,
                e1: 0,
            });
        }
        let at = (idx * self.ent) as usize;
        let ext = self.ext;
        let t = self.l2_table(l2_off)?;
        Ok(Ent {
            idx,
            e0: be64(t, at),
            e1: if ext { be64(t, at + 8) } else { 0 },
        })
    }

    fn classify(&self, e: &Ent) -> io::Result<Map> {
        if e.e0 & COMPRESSED != 0 {
            if self.data.is_some() {
                return Err(bad(FMT, "a compressed cluster in an image with a data file"));
            }
            return Ok(Map::Compressed(e.e0));
        }
        let host = e.e0 & OFFSET_MASK;
        if !host.is_multiple_of(self.cs) {
            return Err(bad(FMT, "a cluster offset is not aligned"));
        }
        let copied = e.e0 & COPIED != 0;
        if self.ext {
            let (a, z) = (e.e1 as u32, (e.e1 >> 32) as u32);
            if a != 0 && host == 0 && self.data.is_none() {
                return Err(bad(FMT, "an allocated subcluster has no cluster"));
            }
            return Ok(Map::Data {
                host,
                copied,
                sub: Some((a, z)),
            });
        }
        if self.version >= 3 && e.e0 & 1 != 0 {
            return Ok(Map::Zero(host));
        }
        if host == 0 && !(copied && self.data.is_some()) {
            return Ok(Map::Unalloc);
        }
        Ok(Map::Data {
            host,
            copied,
            sub: None,
        })
    }

    fn map(&mut self, ci: u64) -> io::Result<Map> {
        let e = self.entry(ci)?;
        self.classify(&e)
    }

    /// Reads stored bytes of the data file (or of this file).
    fn read_data(&self, host: u64, out: &mut [u8]) -> io::Result<()> {
        self.data.as_ref().unwrap_or(&self.f).read_zero_padded(host, out)
    }

    fn read_backing(&self, off: u64, out: &mut [u8]) -> io::Result<()> {
        match &self.backing {
            Some(b) => {
                let n = read_full(b.as_ref(), off, out)?;
                out[n..].fill(0);
            }
            None => out.fill(0),
        }
        Ok(())
    }

    /// Where the compressed data of entry `e0` is, and how long.
    fn compressed_range(&self, e0: u64) -> (u64, usize) {
        let shift = 62 - (self.bits - 8);
        let off = e0 & ((1u64 << shift) - 1);
        let sectors = ((e0 >> shift) & ((1u64 << (self.bits - 8)) - 1)) + 1;
        (off, (sectors * 512 - (off & 511)) as usize)
    }

    /// The expanded cluster of the compressed entry `e0`.
    fn decompress(&mut self, e0: u64) -> io::Result<&Vec<u8>> {
        let (off, len) = self.compressed_range(e0);
        let (cs, zstd, f) = (self.cs as usize, self.zstd, &mut self.f);
        self.comp
            .get_or_load(off, || -> io::Result<Vec<u8>> {
                let mut raw = vec![0u8; len];
                f.read_zero_padded(off, &mut raw)?;
                let out = if zstd { unzstd(&raw, cs) } else { inflate(&raw, cs, false) };
                out.filter(|o| o.len() == cs)
                    .ok_or_else(|| bad(FMT, "a compressed cluster is damaged"))
            })
            .map(|v| &*v)
    }

    /// Reads inside one cluster: `out` starts `off` bytes into cluster `ci`.
    fn read_piece(&mut self, ci: u64, off: usize, out: &mut [u8]) -> io::Result<()> {
        let at = (ci << self.bits) + off as u64;
        match self.map(ci)? {
            Map::Unalloc => self.read_backing(at, out),
            Map::Zero(_) => {
                out.fill(0);
                Ok(())
            }
            Map::Data {
                host, sub: None, ..
            } => self.read_data(host + off as u64, out),
            Map::Data {
                host,
                sub: Some((alloc, zero)),
                ..
            } => {
                let scs = self.cs / 32;
                let mut done = 0usize;
                while done < out.len() {
                    let pos = off as u64 + done as u64;
                    let s = (pos / scs) as u32;
                    let n = (out.len() - done).min((scs - pos % scs) as usize);
                    let dst = &mut out[done..done + n];
                    if alloc >> s & 1 != 0 {
                        self.read_data(host + pos, dst)?;
                    } else if zero >> s & 1 != 0 {
                        dst.fill(0);
                    } else {
                        self.read_backing((ci << self.bits) + pos, dst)?;
                    }
                    done += n;
                }
                Ok(())
            }
            Map::Compressed(e0) => {
                let data = self.decompress(e0)?;
                out.copy_from_slice(&data[off..off + out.len()]);
                Ok(())
            }
        }
    }

    /// The whole guest cluster `ci`, as the guest sees it (zeros past the
    /// end of the disk).
    fn read_cluster(&mut self, ci: u64) -> io::Result<Vec<u8>> {
        let mut out = vec![0u8; self.cs as usize];
        let start = ci << self.bits;
        let n = (self.size.saturating_sub(start)).min(self.cs) as usize;
        self.read_piece(ci, 0, &mut out[..n])?;
        Ok(out)
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        let want = super::read_len(self.size, offset, buf.len());
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let (ci, inoff) = (pos >> self.bits, (pos & (self.cs - 1)) as usize);
            let mut n = (want - done).min(self.cs as usize - inoff);
            // Clusters stored one after the other are read with one request.
            if let Map::Data {
                host, sub: None, ..
            } = self.map(ci)?
            {
                n = coalesce::<io::Error>(pos, n, want - done, self.cs, |next, n| {
                    Ok(matches!(self.map(next)?, Map::Data { host: h, sub: None, .. } if h == host + inoff as u64 + n as u64))
                })?;
                self.read_data(host + inoff as u64, &mut buf[done..done + n])?;
            } else {
                self.read_piece(ci, inoff, &mut buf[done..done + n])?;
            }
            done += n;
        }
        Ok(want)
    }
}

fn open_data_file(dir: &Path, name: &str, write: bool) -> io::Result<ImgFile> {
    let missing = || bad(FMT, "the external data file is missing or cannot be opened");
    let path = data_file_path(dir, name).ok_or_else(missing)?;
    ImgFile::open(&path, write).map_err(|_| missing())
}

/// Where the external data file is. It may be opened for writing and its name
/// comes from the image, so it must be in the image's folder or below it: no
/// absolute path, drive, stream or `..`, and no link that leads out.
fn data_file_path(dir: &Path, name: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = name.split(['/', '\\']).collect();
    if parts.iter().any(|p| p.is_empty() || *p == ".." || p.contains(['\0', ':'])) {
        return None;
    }
    let path = parts.iter().fold(dir.to_path_buf(), |at, part| at.join(part));
    if parts.len() > 1 {
        // a subfolder may be a link to anywhere
        let base = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        if !path.canonicalize().ok()?.starts_with(base.canonicalize().ok()?) {
            return None;
        }
    }
    Some(path)
}

fn open_backing_file(
    hdr: &[u8],
    child: &Path,
    format: Option<&str>,
) -> io::Result<Option<Box<dyn Container>>> {
    let off = be64(hdr, 8);
    if off == 0 {
        return Ok(None);
    }
    let len = u64::from(be32(hdr, 16));
    if len == 0 || len > 1023 || off.saturating_add(len) > hdr.len() as u64 {
        return Err(bad(FMT, "the backing file name is wrong"));
    }
    let name = std::str::from_utf8(&hdr[off as usize..(off + len) as usize])
        .map_err(|_| bad(FMT, "the backing file name is not text"))?;
    let raw = format == Some("raw");
    open_backing(FMT, "backing file", child, name, raw).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(version: u32, bits: u32, size: u64) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..4].copy_from_slice(MAGIC);
        h[4..8].copy_from_slice(&version.to_be_bytes());
        h[20..24].copy_from_slice(&bits.to_be_bytes());
        h[24..32].copy_from_slice(&size.to_be_bytes());
        h[100..104].copy_from_slice(&104u32.to_be_bytes());
        h[96..100].copy_from_slice(&4u32.to_be_bytes());
        h
    }

    #[test]
    fn compressed_descriptor_of_64k_clusters() {
        // x = 62 - (16 - 8) = 54: bits 0-53 offset, 54-61 extra sectors
        let q = tiny(16);
        let e0 = COMPRESSED | (3 << 54) | 0x12345;
        assert_eq!(q.compressed_range(e0), (0x12345, 4 * 512 - 0x145));
        // 512-byte clusters: one bit of sector count (bits - 8 = 1)
        let q = tiny(9);
        assert_eq!(q.compressed_range(COMPRESSED | (1 << 61) | 0x400), (0x400, 1024));
    }

    fn tiny(bits: u32) -> Q {
        let dir = std::env::temp_dir().join(format!("qcow2-unit-{}-{bits}", std::process::id()));
        std::fs::write(&dir, b"x").unwrap_or_default();
        let f = ImgFile::open(&dir, false).unwrap();
        let _ = std::fs::remove_file(&dir);
        Q {
            f,
            data: None,
            backing: None,
            bits,
            cs: 1 << bits,
            size: 0,
            version: 3,
            ext: false,
            ent: 8,
            l2n: 1 << (bits - 3),
            zstd: false,
            l1_off: 0,
            l1: Vec::new(),
            l2c: Lru::new(1),
            comp: Lru::new(1),
            rc: None,
            autoclear: 0,
            prepared: false,
            unsynced: false,
        }
    }

    #[test]
    fn header_checks() {
        let ok = header(3, 16, 1 << 20);
        let h = parse_header(&ok, 1 << 20, false).unwrap();
        assert_eq!((h.version, h.size, h.order), (3, 1 << 20, 4));
        let msg = |h: &[u8], w| parse_header(h, 1 << 20, w).err().map(|e| e.to_string());
        assert!(msg(&ok[..80], false).unwrap().contains("cut short"));
        let mut v1 = ok.clone();
        v1[7] = 1;
        assert!(msg(&v1, false).unwrap().contains("QCOW2"));
        let mut small = ok.clone();
        small[23] = 8;
        assert!(msg(&small, false).unwrap().contains("cluster size"));
        let mut crypt = ok.clone();
        crypt[35] = 2;
        assert!(msg(&crypt, false).unwrap().contains("encryption"));
        let mut corrupt = ok.clone();
        corrupt[79] = 2;
        assert!(msg(&corrupt, false).unwrap().contains("corrupt"));
        let mut dirty = ok.clone();
        dirty[79] = 1;
        assert!(msg(&dirty, false).is_none());
        assert!(msg(&dirty, true).unwrap().contains("dirty"));
        let mut unknown = ok.clone();
        unknown[79] = 0x80;
        assert!(msg(&unknown, false).unwrap().contains("feature"));
        let mut order = ok;
        order[99] = 7;
        assert!(msg(&order, false).is_some());
    }

    #[test]
    fn extensions_are_bounded() {
        let mut h = vec![0u8; 128];
        h[72..76].copy_from_slice(&EXT_BACKING_FORMAT.to_be_bytes());
        h[76..80].copy_from_slice(&3u32.to_be_bytes());
        h[80..83].copy_from_slice(b"raw");
        let (fmt, data) = parse_extensions(&h, 72).unwrap();
        assert_eq!((fmt.as_deref(), data), (Some("raw"), None));
        h[76..80].copy_from_slice(&0xffff_fff0u32.to_be_bytes());
        assert!(parse_extensions(&h, 72).is_err());
    }
}
