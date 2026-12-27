//! EnCase / EWF images: `.E01 .E02 ...` (EWF-E01 and the SMART `.s01` family,
//! version 1) and `.Ex01 .Ex02 ...` (EWF2, version 2, in `container_e01_v2.rs`).
//! A set of segment files holds the chunks of the disk, each compressed with
//! zlib or stored with its own Adler-32, and tables that say where every
//! chunk is. The user opens the first segment; the others are found next to
//! it by the naming rules. Evidence images are read-only by design.

use super::Probe;
use super::forensic::{
    ChunkStore, Forensic, MAX_CHUNK, adler32, bad, trailing_adler, inflate_bzip2, inflate_zlib, le16, le32, le64, pread, read_vec,
};
use super::Container;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[path = "container_e01_v2.rs"]
mod v2;

const NAME: &str = "E01";
const SIG_V1: [u8; 8] = *b"EVF\x09\x0d\x0a\xff\x00";
const SIG_V2: [u8; 8] = *b"EVF2\x0d\x0a\x81\x00";
/// Segment files of one image at most (the naming rules end at `.ZZZ`).
const MAX_SEGMENTS: u32 = 15_000;
/// Bytes of a version 1 section descriptor.
const DESCRIPTOR: u64 = 76;

pub(super) const PROBE: Probe = Probe {
    name: "E01",
    extensions: &["e01", "ex01", "s01"],
    writable: false,
    open,
};

/// How a chunk is stored.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A zlib stream (its own Adler-32 inside).
    Zlib,
    /// A bzip2 stream (its own CRCs inside), Ex01 only.
    Bzip2,
    /// The data followed by its Adler-32.
    Checked,
    /// The data alone.
    Plain,
    /// EWF2 pattern fill: `off` is the 8 byte pattern itself.
    Pattern,
    /// EWF2 pattern fill with the 8 byte pattern stored in the segment at `off`.
    PatternAt,
}

#[derive(Clone, Copy)]
struct Chunk {
    /// Where the chunk is in its segment (the pattern for [`Kind::Pattern`]).
    off: u64,
    /// Stored bytes.
    len: u32,
    seg: u16,
    kind: Kind,
}

struct Segment {
    file: File,
    len: u64,
}

/// What a segment ends with.
enum End {
    /// The last one of the set.
    Done,
    /// Another segment follows.
    Next,
}

/// What is read from the segments before the image is known.
#[derive(Default)]
struct Builder {
    chunks: Vec<Chunk>,
    /// Bytes per sector, sectors per chunk and sectors of the media.
    media: Option<(u64, u64, u64)>,
    /// The tables used a base offset (EnCase 6 and later).
    based: bool,
    /// The chunks are in "sectors" sections (EnCase 2 and later).
    sectors: bool,
    smart: bool,
    /// The set identifier of version 2 (every segment must carry the same).
    set: Option<[u8; 16]>,
}

/// Most chunks a set may have: 16 TiB in 32 KiB chunks.
const MAX_CHUNKS: u64 = 1 << 29;
/// Most chunks taken before the media is described (512 GiB in 32 KiB chunks);
/// the volume section comes ahead of the tables in a real set.
const MAX_UNDESCRIBED: u64 = 1 << 24;

impl Builder {
    /// Refuses a table of `more` chunks that the media has no room for, before
    /// memory is spent on it.
    fn room_for(&self, more: usize) -> io::Result<()> {
        let need = self.media.and_then(|(bps, spc, sectors)| {
            let chunk = bps.checked_mul(spc).filter(|&c| c > 0)?;
            Some(sectors.checked_mul(bps)?.div_ceil(chunk))
        });
        // one table past the end is left to the checks of the whole set
        let most = need.map_or(MAX_UNDESCRIBED, |n| n.saturating_add(1 << 22).min(MAX_CHUNKS));
        if (self.chunks.len() as u64).saturating_add(more as u64) > most {
            return Err(bad(NAME, "more chunks than the media holds"));
        }
        Ok(())
    }
}

/// The disk of a set of EWF segment files.
/// A segment of an image already read: opened again when a chunk in it is
/// first needed, so a large set does not hold thousands of files open.
struct Stored {
    path: PathBuf,
    len: u64,
    file: OnceLock<File>,
}

impl Stored {
    fn file(&self) -> io::Result<&File> {
        if let Some(f) = self.file.get() {
            return Ok(f);
        }
        let file = File::open(&self.path)?;
        Ok(self.file.get_or_init(|| file))
    }
}

struct E01 {
    segments: Vec<Stored>,
    chunks: Vec<Chunk>,
    chunk_size: u64,
    size: u64,
    label: String,
}

impl ChunkStore for E01 {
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
        self.chunk_size
    }

    fn load(&self, index: u64) -> io::Result<std::sync::Arc<Vec<u8>>> {
        self.decode_chunk(index).map(std::sync::Arc::new)
    }
}

impl E01 {
    /// Chunk `index` read from its segment and decoded.
    fn decode_chunk(&self, index: u64) -> io::Result<Vec<u8>> {
        let c = usize::try_from(index)
            .ok()
            .and_then(|i| self.chunks.get(i))
            .ok_or_else(|| bad(NAME, "chunk is outside the chunk table"))?;
        let seg = self
            .segments
            .get(c.seg as usize)
            .ok_or_else(|| bad(NAME, "chunk is in a missing segment"))?;
        let limit = self.chunk_size * 2 + 1024;
        let file = seg.file()?;
        match c.kind {
            Kind::Pattern | Kind::PatternAt => {
                let mut pattern = c.off.to_le_bytes();
                if c.kind == Kind::PatternAt {
                    pread(NAME, file, c.off, &mut pattern)?;
                }
                Ok(pattern.iter().cycle().take(self.chunk_size as usize).copied().collect())
            }
            Kind::Zlib => {
                let raw = read_vec(NAME, file, seg.len, c.off, c.len as u64, limit)?;
                inflate_zlib(NAME, &raw, self.chunk_size as usize)
            }
            Kind::Bzip2 => {
                let raw = read_vec(NAME, file, seg.len, c.off, c.len as u64, limit)?;
                inflate_bzip2(NAME, &raw, self.chunk_size as usize)
            }
            Kind::Checked => {
                let mut raw = read_vec(NAME, file, seg.len, c.off, c.len as u64, limit)?;
                let n = raw.len().checked_sub(4).ok_or_else(|| bad(NAME, "chunk is too short"))?;
                if adler32(&raw[..n]) != le32(&raw, n) {
                    return Err(bad(NAME, format!("chunk {index} checksum mismatch")));
                }
                raw.truncate(n);
                Ok(raw)
            }
            Kind::Plain => read_vec(NAME, file, seg.len, c.off, c.len as u64, limit),
        }
    }
}

fn open(path: &Path, _write: bool) -> io::Result<Option<Box<dyn Container>>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut sig = [0u8; 8];
    if File::open(path)?.read_exact(&mut sig).is_err() {
        return Ok(None);
    }
    match sig {
        SIG_V1 => read_set(path, false).map(Some),
        SIG_V2 => read_set(path, true).map(Some),
        _ => Ok(None),
    }
}

/// The extension of segment `n` (counted from 1) of the set `ext` belongs to:
/// `E01`..`E99`, `EAA`..`EZZ`, `FAA`.. (the same for `s01`), and for version 2
/// `Ex01`..`Ex99`, `ExAA`..`ExZZ`, `EyAA`.. Letters follow the case of the first.
fn segment_ext(ext: &str, n: u32) -> Option<String> {
    let c: Vec<char> = ext.chars().collect();
    let family = matches!(c.first(), Some('e' | 'E' | 's' | 'S'));
    let v2 = c.len() == 4 && matches!(c[1], 'x' | 'X');
    if !family || !(c.len() == 3 || v2) || !c.iter().all(|x| x.is_ascii_alphanumeric()) || n == 0 {
        return None;
    }
    let keep = c.len() - 2;
    let mut head: Vec<char> = c[..keep].to_vec();
    let tail: String = if n < 100 {
        format!("{n:02}")
    } else {
        let i = n - 100;
        let last = head.last_mut()?;
        let grown = char::from_u32(*last as u32 + i / 676)?;
        if !grown.is_ascii_alphabetic() {
            return None;
        }
        *last = grown;
        let base = if c[0].is_ascii_uppercase() { b'A' } else { b'a' };
        [(i / 26) % 26, i % 26]
            .iter()
            .map(|&x| (base + x as u8) as char)
            .collect()
    };
    Some(head.into_iter().collect::<String>() + &tail)
}

/// The path of segment `n`: the opened file's name with another extension,
/// so it is always next to it. An extension of no known family has one
/// segment only.
fn segment_path(first: &Path, n: u32) -> Option<PathBuf> {
    match first.extension().and_then(|e| e.to_str()).and_then(|e| segment_ext(e, n)) {
        Some(ext) => Some(first.with_extension(ext)),
        None if n == 1 => Some(first.to_path_buf()),
        None => None,
    }
}

/// Reads every segment of the set the file belongs to and builds the image.
fn read_set(path: &Path, version2: bool) -> io::Result<Box<dyn Container>> {
    let mut b = Builder::default();
    let mut segments: Vec<Stored> = Vec::new();
    let mut method = 0u16;
    for n in 1..=MAX_SEGMENTS {
        let missing = || bad(NAME, format!("segment {n} of the set is missing"));
        let p = segment_path(path, n).ok_or_else(missing)?;
        let file = match File::open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(missing()),
            Err(_) => return Err(bad(NAME, format!("segment {n} cannot be opened"))),
        };
        let len = file.metadata()?.len();
        let seg = Segment { file, len };
        let end = if version2 {
            v2::read_segment(&mut b, &seg, n, &mut method, segments.len())?
        } else {
            read_segment(&mut b, &seg, n, segments.len())?
        };
        segments.push(Stored { path: p, len: seg.len, file: OnceLock::new() });
        if matches!(end, End::Done) {
            return finish(b, segments, version2, method);
        }
    }
    Err(bad(NAME, "the set has too many segments"))
}

/// Checks the media and chunks read and makes the image.
fn finish(mut b: Builder, segments: Vec<Stored>, version2: bool, method: u16) -> io::Result<Box<dyn Container>> {
    let (bps, spc, sectors) = b.media.ok_or_else(|| bad(NAME, "the media description is missing"))?;
    let chunk_size = bps.checked_mul(spc).filter(|&c| c > 0 && c <= MAX_CHUNK);
    let chunk_size = chunk_size.ok_or_else(|| bad(NAME, "the chunk geometry is invalid"))?;
    let size = sectors.checked_mul(bps).filter(|&s| s > 0);
    let size = size.ok_or_else(|| bad(NAME, "the media size is invalid"))?;
    let need = size.div_ceil(chunk_size);
    if (b.chunks.len() as u64) < need {
        return Err(bad(NAME, "the chunk table is shorter than the media"));
    }
    b.chunks.truncate(need as usize);
    let packing = if b.chunks.iter().any(|c| c.kind == Kind::Bzip2) {
        "bzip2"
    } else if b.chunks.iter().any(|c| c.kind == Kind::Zlib) {
        "zlib"
    } else {
        "uncompressed"
    };
    let label = if version2 {
        let m = if method == 0 { "uncompressed" } else { packing };
        format!("E01 (EnCase 7, version 2, {m})")
    } else if b.smart {
        format!("E01 (EWF SMART, {packing})")
    } else if b.based {
        format!("E01 (EnCase 6, {packing})")
    } else if b.sectors {
        format!("E01 (EnCase 2 to 5, {packing})")
    } else {
        format!("E01 (EnCase 1, {packing})")
    };
    Ok(Forensic::boxed(E01 {
        segments,
        chunks: b.chunks,
        chunk_size,
        size,
        label,
    }))
}

/// A section descriptor of version 1.
struct Section {
    kind: [u8; 16],
    next: u64,
    size: u64,
}

fn read_section(seg: &Segment, at: u64) -> io::Result<Section> {
    if at.checked_add(DESCRIPTOR).is_none_or(|e| e > seg.len) {
        return Err(bad(NAME, "a section lies outside its segment"));
    }
    let mut d = [0u8; DESCRIPTOR as usize];
    pread(NAME, &seg.file, at, &mut d)?;
    if adler32(&d[..72]) != le32(&d, 72) {
        return Err(bad(NAME, "section descriptor checksum mismatch"));
    }
    let mut kind = [0u8; 16];
    kind.copy_from_slice(&d[..16]);
    Ok(Section {
        kind,
        next: le64(&d, 16),
        size: le64(&d, 24),
    })
}

impl Section {
    fn is(&self, name: &str) -> bool {
        let end = self.kind.iter().position(|&b| b == 0).unwrap_or(16);
        &self.kind[..end] == name.as_bytes()
    }
}

/// Reads the sections of one version 1 segment into the builder.
fn read_segment(b: &mut Builder, seg: &Segment, number: u32, index: usize) -> io::Result<End> {
    let mut head = [0u8; 13];
    pread(NAME, &seg.file, 0, &mut head)?;
    if head[..8] != SIG_V1 || le16(&head, 9) as u32 != number || le16(&head, 11) != 0 {
        return Err(bad(NAME, format!("segment {number} has a damaged header or is out of order")));
    }
    let index = u16::try_from(index).map_err(|_| bad(NAME, "the set has too many segments"))?;
    let mut at = 13u64;
    let mut sectors_end: Option<u64> = None;
    loop {
        let s = read_section(seg, at)?;
        if s.is("done") {
            return Ok(End::Done);
        }
        if s.is("next") {
            return Ok(End::Next);
        }
        let end = at
            .checked_add(s.size)
            .filter(|&e| s.size >= DESCRIPTOR && e <= seg.len)
            .ok_or_else(|| bad(NAME, "a section lies outside its segment"))?;
        if s.is("volume") || s.is("disk") {
            read_volume(b, seg, at + DESCRIPTOR, s.size - DESCRIPTOR)?;
        } else if s.is("sectors") {
            sectors_end = Some(end);
            b.sectors = true;
        } else if s.is("table") {
            read_table(b, seg, index, at + DESCRIPTOR, s.size - DESCRIPTOR, sectors_end.unwrap_or(end))?;
        }
        if s.next < at + DESCRIPTOR || s.next > seg.len {
            return Err(bad(NAME, "the section chain is damaged"));
        }
        at = s.next;
    }
}

/// The volume section: the geometry of the media (the first one counts).
fn read_volume(b: &mut Builder, seg: &Segment, at: u64, len: u64) -> io::Result<()> {
    if b.media.is_some() {
        return Ok(());
    }
    // 94 bytes in the original EWF and SMART, 1052 in EnCase.
    if len != 94 && len != 1052 {
        return Err(bad(NAME, "the volume section has an unknown size"));
    }
    let v = read_vec(NAME, &seg.file, seg.len, at, len, 1052)?;
    if adler32(&v[..v.len() - 4]) != le32(&v, v.len() - 4) {
        return Err(bad(NAME, "volume section checksum mismatch"));
    }
    let sectors = if len == 94 { le32(&v, 16) as u64 } else { le64(&v, 16) };
    let (spc, bps) = (le32(&v, 8) as u64, le32(&v, 12) as u64);
    b.smart = len == 94;
    b.media = Some((bps, spc, sectors));
    Ok(())
}

/// The `n` entries of the table section at `at` as stored, their checksum
/// verified where the format has one.
fn read_entries(seg: &Segment, at: u64, len: u64, n: u64, base: u64, data_end: u64) -> io::Result<Vec<u8>> {
    let entries_end = n.checked_mul(4).and_then(|x| x.checked_add(24)).filter(|&x| x <= len);
    let entries_end = entries_end.ok_or_else(|| bad(NAME, "the table is longer than its section"))?;
    if n == 0 {
        return Ok(Vec::new());
    }
    let raw = read_vec(NAME, &seg.file, seg.len, at + 24, n * 4, u64::MAX)?;
    // The old formats keep the chunks after the entries (a footer only if the
    // first chunk starts after it); the new ones always end with the footer.
    let embedded = data_end == at + len;
    let first = base.wrapping_add((le32(&raw, 0) & 0x7fff_ffff) as u64);
    let footer = !embedded || first >= at + entries_end + 4;
    if footer {
        if entries_end + 4 > len {
            return Err(bad(NAME, "the table is longer than its section"));
        }
        trailing_adler(NAME, &seg.file, at + entries_end, &raw)?;
    }
    Ok(raw)
}

/// The start of every chunk of the table entries, and whether it is stored
/// compressed. EnCase 6.7 wrote 32 bit offsets (and stored uncompressed) once
/// the 31 bit ones overflowed: the offsets then stop growing.
fn chunk_starts(raw: &[u8], base: u64) -> Vec<(u64, bool)> {
    let (mut wrapped, mut prev) = (false, 0u32);
    let mut starts: Vec<(u64, bool)> = Vec::with_capacity(raw.len() / 4);
    for i in 0..raw.len() / 4 {
        let e = le32(raw, i * 4);
        let low = e & 0x7fff_ffff;
        wrapped |= low < prev;
        prev = low;
        starts.push(if wrapped {
            (base.wrapping_add(e as u64), false)
        } else {
            (base.wrapping_add(low as u64), e >> 31 != 0)
        });
    }
    starts
}

/// A table section: the offset of every chunk. `data_end` is where the data
/// of the last chunk ends (the end of the "sectors" section before the table,
/// or of the table itself in the old formats that keep the chunks in it).
fn read_table(b: &mut Builder, seg: &Segment, index: u16, at: u64, len: u64, data_end: u64) -> io::Result<()> {
    if len < 24 {
        return Err(bad(NAME, "the table section is too short"));
    }
    let mut h = [0u8; 24];
    pread(NAME, &seg.file, at, &mut h)?;
    if adler32(&h[..20]) != le32(&h, 20) {
        return Err(bad(NAME, "table header checksum mismatch"));
    }
    let n = le32(&h, 0) as u64;
    let base = le64(&h, 8);
    // EnCase puts some tens of thousands of chunks in a table
    if n > 1 << 22 {
        return Err(bad(NAME, "the table has an implausible number of entries"));
    }
    let raw = read_entries(seg, at, len, n, base, data_end)?;
    if raw.is_empty() {
        return Ok(());
    }
    b.based |= base != 0;
    let starts = chunk_starts(&raw, base);
    b.room_for(starts.len())?;
    b.chunks.try_reserve(starts.len()).map_err(|_| bad(NAME, "too many chunks for the memory there is"))?;
    for (i, &(off, zlib)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(data_end, |s| s.0);
        let len = end.checked_sub(off).filter(|&l| l > 0 && l <= u32::MAX as u64);
        let len = len.ok_or_else(|| bad(NAME, "chunk offsets are not ascending"))?;
        if end > seg.len || off < 13 || (!zlib && len < 4) {
            return Err(bad(NAME, "a chunk lies outside its segment"));
        }
        b.chunks.push(Chunk {
            off,
            len: len as u32,
            seg: index,
            kind: if zlib { Kind::Zlib } else { Kind::Checked },
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names_follow_the_ewf_rules() {
        let name = |e: &str, n| segment_ext(e, n).unwrap();
        assert_eq!(name("E01", 1), "E01");
        assert_eq!(name("E01", 2), "E02");
        assert_eq!(name("e05", 99), "e99");
        assert_eq!(name("E01", 100), "EAA");
        assert_eq!(name("E01", 101), "EAB");
        assert_eq!(name("E01", 125), "EAZ");
        assert_eq!(name("E01", 126), "EBA");
        assert_eq!(name("E01", 775), "EZZ");
        assert_eq!(name("E01", 776), "FAA");
        assert_eq!(name("s01", 100), "saa");
        assert_eq!(name("S01", 3), "S03");
        assert_eq!(name("Ex01", 2), "Ex02");
        assert_eq!(name("Ex01", 100), "ExAA");
        assert_eq!(name("Ex01", 776), "EyAA");
        assert_eq!(segment_ext("img", 1), None);
        assert_eq!(segment_ext("bin", 2), None);
        assert_eq!(segment_ext("E01", 0), None);
        assert_eq!(segment_ext("Ez01", 2), None);
        // Past `.ZZZ` there is no name.
        assert_eq!(segment_ext("Z01", 776), None);
    }

    #[test]
    fn segment_paths_stay_in_the_folder() {
        let p = Path::new("/evidence/case 7.E01");
        assert_eq!(segment_path(p, 3).unwrap(), Path::new("/evidence/case 7.E03"));
        // A file of another extension is a single segment.
        let q = Path::new("/evidence/a.dd");
        assert_eq!(segment_path(q, 1).unwrap(), q);
        assert!(segment_path(q, 2).is_none());
    }
}
