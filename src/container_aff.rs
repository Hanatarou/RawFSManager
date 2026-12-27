//! AFF images (AFFLIB, `AFF10\r\n\0`): a file of named segments, each
//! `AFF\0 name-length data-length arg name data ATT\0 segment-length` (all
//! numbers big-endian). The disk is cut into pages stored as segments
//! `page0`, `page1`, ... compressed with zlib or LZMA (or all zeros, or not at
//! all), described by `pagesize` and `imagesize`. An AFM file is the same
//! metadata with the disk in a raw companion file next to it. Encrypted
//! images (AES-256 segments) are refused. Evidence images are read-only by
//! design.

use super::imgio::pieces;
use super::Container;
use super::Probe;
use super::forensic::{
    ChunkStore, Forensic, MAX_CHUNK, be32, bad, inflate_zlib, pread, read_vec,
};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

#[path = "container_forensic_lzma.rs"]
mod lzma;

const NAME: &str = "AFF";
const SIG: [u8; 8] = *b"AFF10\r\n\0";
const HEAD_MAGIC: &[u8; 4] = b"AFF\0";
const TAIL_MAGIC: &[u8; 4] = b"ATT\0";
/// Bytes of a segment header and of its tail.
const HEAD: u64 = 16;
const TAIL: u64 = 8;
/// Longest segment name read.
const MAX_NAME: u64 = 256;

const PAGE_COMPRESSED: u32 = 0x0001;
const PAGE_ALG_MASK: u32 = 0x00f0;
const PAGE_ALG_ZLIB: u32 = 0x0000;
const PAGE_ALG_BZIP: u32 = 0x0010;
const PAGE_ALG_LZMA: u32 = 0x0020;
const PAGE_ALG_ZERO: u32 = 0x0030;

/// The raw companion of an AFM is read in pieces of this size.
const RAW_CHUNK: u64 = 64 * 1024;
/// Raw companion files of a split AFM at most.
const MAX_PARTS: u64 = 10_000;

pub(super) const PROBE: Probe = Probe {
    name: "AFF",
    extensions: &["aff", "afm"],
    writable: false,
    open,
};

#[derive(Clone, Copy)]
struct Page {
    /// Where the data of the segment is, and how long.
    off: u64,
    len: u32,
    arg: u32,
}

/// What the segments say about the image.
#[derive(Default)]
struct Meta {
    pages: Vec<Option<Page>>,
    page_size: u32,
    image_size: Option<u64>,
    /// `aff_file_type`: AFF, AFM or AFD.
    kind: Vec<u8>,
    raw_ext: Vec<u8>,
    pages_per_raw_file: u64,
    encrypted: bool,
}

/// An AFF image: the pages in the file.
struct Aff {
    file: File,
    len: u64,
    pages: Vec<Option<Page>>,
    page_size: u64,
    size: u64,
    label: String,
}

impl ChunkStore for Aff {
    fn name(&self) -> &'static str {
        NAME
    }

    fn variant(&self) -> String {
        self.label.clone()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn chunk_size(&self) -> u64 {
        self.page_size
    }

    fn load(&self, index: u64) -> io::Result<std::sync::Arc<Vec<u8>>> {
        let page = usize::try_from(index)
            .ok()
            .and_then(|i| self.pages.get(i))
            .and_then(|p| p.as_ref())
            .ok_or_else(|| bad(NAME, format!("page {index} is missing")))?;
        decode_page(&self.file, self.len, page, self.page_size as usize).map(std::sync::Arc::new)
    }
}

fn decode_page(file: &File, file_len: u64, page: &Page, page_size: usize) -> io::Result<Vec<u8>> {
    let data = read_vec(NAME, file, file_len, page.off, page.len as u64, MAX_CHUNK)?;
    if page.arg & PAGE_COMPRESSED == 0 {
        return Ok(data);
    }
    match page.arg & PAGE_ALG_MASK {
        PAGE_ALG_ZLIB => inflate_zlib(NAME, &data, page_size),
        PAGE_ALG_LZMA => lzma::decode(&data, page_size).map_err(|e| bad(NAME, e)),
        PAGE_ALG_ZERO if data.len() == 4 && be32(&data, 0) as usize <= page_size => {
            Ok(vec![0u8; be32(&data, 0) as usize])
        }
        PAGE_ALG_ZERO => Err(bad(NAME, "a zero page is damaged")),
        PAGE_ALG_BZIP => Err(bad(NAME, "bzip2 pages are not supported")),
        _ => Err(bad(NAME, "a page uses an unknown compression")),
    }
}

fn open(path: &Path, _write: bool) -> io::Result<Option<Box<dyn Container>>> {
    if !path.is_file() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let mut sig = [0u8; 8];
    if (&file).read_exact(&mut sig).is_err() || sig != SIG {
        return Ok(None);
    }
    let len = file.metadata()?.len();
    let meta = scan(&file, len)?;
    if meta.encrypted {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "AFF encryption is not supported",
        ));
    }
    match meta.kind.as_slice() {
        b"AFM" => open_afm(path, &meta).map(Some),
        b"AFD" => Err(bad(NAME, "AFD sets of segment files are not supported")),
        _ => open_aff(file, len, meta).map(Some),
    }
}

/// Walks the segments and collects the pages and the image description.
fn scan(file: &File, len: u64) -> io::Result<Meta> {
    let mut m = Meta::default();
    let mut at = SIG.len() as u64;
    while at < len {
        let mut h = [0u8; HEAD as usize];
        if at + HEAD > len {
            return Err(bad(NAME, "the file ends inside a segment"));
        }
        pread(NAME, file, at, &mut h)?;
        let (name_len, data_len, arg) = (be32(&h, 4) as u64, be32(&h, 8) as u64, be32(&h, 12));
        let total = HEAD + name_len + data_len + TAIL;
        if &h[..4] != HEAD_MAGIC || name_len > MAX_NAME || total > len - at {
            return Err(bad(NAME, "a segment header is damaged"));
        }
        let name = read_vec(NAME, file, len, at + HEAD, name_len, MAX_NAME)?;
        let data_at = at + HEAD + name_len;
        let mut t = [0u8; TAIL as usize];
        pread(NAME, file, data_at + data_len, &mut t)?;
        if &t[..4] != TAIL_MAGIC || be32(&t, 4) as u64 != total {
            return Err(bad(NAME, "a segment tail is damaged"));
        }
        segment(&mut m, file, len, &name, data_at, data_len, arg)?;
        at += total;
    }
    Ok(m)
}

/// A page number from `page12` or the old `seg12`.
/// Highest page number taken: 128 TiB in the usual pages of 16 MiB.
const MAX_PAGES: u64 = 1 << 23;

fn page_number(name: &[u8]) -> Option<u64> {
    let digits = name.strip_prefix(b"page").or_else(|| name.strip_prefix(b"seg"))?;
    if digits.is_empty() || digits.len() > 12 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(digits.iter().fold(0u64, |v, &d| v * 10 + (d - b'0') as u64))
}

/// A 64 bit value: two big-endian words, the low one first.
fn quad(file: &File, len: u64, at: u64, data_len: u64) -> io::Result<u64> {
    if data_len != 8 {
        return Err(bad(NAME, "a size segment is damaged"));
    }
    let d = read_vec(NAME, file, len, at, 8, 8)?;
    Ok(be32(&d, 0) as u64 | (be32(&d, 4) as u64) << 32)
}

fn segment(m: &mut Meta, file: &File, len: u64, name: &[u8], at: u64, data_len: u64, arg: u32) -> io::Result<()> {
    if let Some(n) = page_number(name) {
        // one entry per page number is kept in memory
        if n > (len / (HEAD + TAIL)).min(MAX_PAGES) {
            return Err(bad(NAME, "a page number is out of range"));
        }
        let n = n as usize;
        if m.pages.len() <= n {
            m.pages.resize(n + 1, None);
        }
        let stored = u32::try_from(data_len).map_err(|_| bad(NAME, "a page is too large"))?;
        m.pages[n] = Some(Page { off: at, len: stored, arg });
        return Ok(());
    }
    if name.ends_with(b"/aes256") || name.starts_with(b"affkey") {
        m.encrypted = true;
        return Ok(());
    }
    match name {
        b"pagesize" => m.page_size = arg,
        b"imagesize" => m.image_size = Some(quad(file, len, at, data_len)?),
        b"pages_per_raw_image_file" => m.pages_per_raw_file = quad(file, len, at, data_len)?,
        b"aff_file_type" => m.kind = read_vec(NAME, file, len, at, data_len, 16)?,
        b"raw_image_file_extension" => m.raw_ext = read_vec(NAME, file, len, at, data_len, 16)?,
        _ => {}
    }
    Ok(())
}

fn open_aff(file: File, len: u64, m: Meta) -> io::Result<Box<dyn Container>> {
    let page_size = m.page_size as u64;
    if page_size == 0 || page_size > MAX_CHUNK {
        return Err(bad(NAME, "the page size is invalid"));
    }
    let (last, last_page) = m
        .pages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, p)| p.as_ref().map(|p| (i as u64, p)))
        .ok_or_else(|| bad(NAME, "the image has no pages"))?;
    let size = match m.image_size {
        Some(s) => s,
        // Interrupted acquisitions have no `imagesize`: AFFLIB takes the end
        // of the last page.
        None => last * page_size + decode_page(&file, len, last_page, page_size as usize)?.len() as u64,
    };
    // 1 PiB, as for the other formats
    if size == 0 || size > 1 << 50 {
        return Err(bad(NAME, "the image size is invalid"));
    }
    let mut algs: Vec<&str> = Vec::new();
    for p in m.pages.iter().flatten() {
        let alg = match (p.arg & PAGE_COMPRESSED != 0).then_some(p.arg & PAGE_ALG_MASK) {
            None => "uncompressed",
            Some(PAGE_ALG_ZLIB) => "zlib",
            Some(PAGE_ALG_LZMA) => "LZMA",
            Some(_) => continue,
        };
        if !algs.contains(&alg) {
            algs.push(alg);
        }
    }
    let label = format!("AFF ({})", if algs.is_empty() { "empty pages".into() } else { algs.join(", ") });
    Ok(Forensic::boxed(Aff {
        file,
        len,
        pages: m.pages,
        page_size,
        size,
        label,
    }))
}

/// The disk of an AFM: raw files next to the metadata file.
struct Afm {
    parts: Vec<(File, u64)>,
    part_size: u64,
    size: u64,
}

impl ChunkStore for Afm {
    fn name(&self) -> &'static str {
        NAME
    }

    fn variant(&self) -> String {
        "AFF (AFM metadata with a raw companion file)".to_string()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn chunk_size(&self) -> u64 {
        RAW_CHUNK
    }

    fn load(&self, index: u64) -> io::Result<std::sync::Arc<Vec<u8>>> {
        let start = index * RAW_CHUNK;
        let want = RAW_CHUNK.min(self.size.saturating_sub(start)) as usize;
        let mut out = vec![0u8; want];
        for p in pieces(start, want, self.part_size) {
            let (file, len) = self
                .parts
                .get(p.index as usize)
                .ok_or_else(|| bad(NAME, "the raw companion file is too short"))?;
            if p.within + p.range.len() as u64 > *len {
                return Err(bad(NAME, "the raw companion file is too short"));
            }
            pread(NAME, file, p.within, &mut out[p.range])?;
        }
        Ok(std::sync::Arc::new(out))
    }
}

/// The extension of raw companion part `k`: the metadata's one, counted up
/// when it is a number (`000`, `001`, ...).
fn part_ext(ext: &str, k: u64) -> Option<String> {
    if k == 0 {
        return Some(ext.to_string());
    }
    let n: u64 = ext.parse().ok()?;
    Some(format!("{:0w$}", n.checked_add(k)?, w = ext.len()))
}

fn open_afm(path: &Path, m: &Meta) -> io::Result<Box<dyn Container>> {
    let ext = std::str::from_utf8(&m.raw_ext)
        .ok()
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| bad(NAME, "the raw companion extension is invalid"))?;
    let page_size = m.page_size as u64;
    if page_size == 0 || page_size > MAX_CHUNK {
        return Err(bad(NAME, "the page size is invalid"));
    }
    let part_size = match m.pages_per_raw_file {
        0 => u64::MAX,
        p => p.saturating_mul(page_size),
    };
    let mut parts: Vec<(File, u64)> = Vec::new();
    for k in 0..MAX_PARTS {
        let Some(e) = part_ext(ext, k) else { break };
        let Ok(file) = File::open(path.with_extension(e)) else { break };
        let len = file.metadata()?.len();
        parts.push((file, len));
        if part_size == u64::MAX {
            break;
        }
    }
    if parts.is_empty() {
        return Err(bad(NAME, "the raw companion file is missing"));
    }
    let have = parts
        .iter()
        .try_fold(0u64, |a, p| a.checked_add(p.1))
        .ok_or_else(|| bad(NAME, "the raw companion files are too large"))?;
    let size = m.image_size.unwrap_or(have);
    if size == 0 || size > have {
        return Err(bad(NAME, "the raw companion file is shorter than the image"));
    }
    Ok(Forensic::boxed(Afm {
        parts,
        part_size,
        size,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_names() {
        assert_eq!(page_number(b"page0"), Some(0));
        assert_eq!(page_number(b"page123"), Some(123));
        assert_eq!(page_number(b"seg7"), Some(7));
        assert_eq!(page_number(b"page"), None);
        assert_eq!(page_number(b"page1_md5"), None);
        assert_eq!(page_number(b"pagesize"), None);
        assert_eq!(page_number(b"page1234567890123"), None);
    }

    #[test]
    fn split_raw_extensions_count_up() {
        assert_eq!(part_ext("000", 0).unwrap(), "000");
        assert_eq!(part_ext("000", 1).unwrap(), "001");
        assert_eq!(part_ext("009", 1).unwrap(), "010");
        assert_eq!(part_ext("raw", 1), None);
    }
}
