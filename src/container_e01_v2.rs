//! EWF2 (`.Ex01`): every section ends with its 64 byte descriptor, which
//! points back to the one before, so the sections are read from the end of
//! the segment. The media geometry is in the device information and case data
//! (UTF-16 text, zlib compressed like the chunks), the chunks in "sector
//! data" sections and their places in "sector table" sections.

use crate::container::forensic::{adler32, bad, trailing_adler, inflate_bzip2, inflate_zlib, le16, le32, le64, pread, read_vec};
use super::{Builder, Chunk, End, Kind, NAME, SIG_V2, Segment};
use crate::container::imgio::utf16_text;
use std::io;

const DESCRIPTOR: u64 = 64;
const HEADER: u64 = 32;

const DEVICE_INFORMATION: u32 = 0x01;
const CASE_DATA: u32 = 0x02;
const SECTOR_TABLE: u32 = 0x04;
const ENCRYPTION_KEYS: u32 = 0x0b;
const NEXT: u32 = 0x0d;
const DONE: u32 = 0x0f;

const ENCRYPTED: u32 = 0x02;
const COMPRESSED: u32 = 0x01;
const CHECKSUMMED: u32 = 0x02;
const PATTERN_FILL: u32 = 0x04;

/// Text sections are small; a larger one is damaged.
const MAX_TEXT: u64 = 1 << 20;

struct Section {
    kind: u32,
    flags: u32,
    /// The start and size of the data (padding included).
    start: u64,
    size: u64,
}

/// The encryption refusal (the sections of an encrypted image are sealed).
fn encrypted() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "E01 encryption is not supported")
}

/// Reads one EWF2 segment into the builder. `method` is the compression of
/// the first segment; the others must match it.
pub(super) fn read_segment(b: &mut Builder, seg: &Segment, number: u32, method: &mut u16, index: usize) -> io::Result<End> {
    let mut head = [0u8; HEADER as usize];
    pread(NAME, &seg.file, 0, &mut head)?;
    if head[..8] != SIG_V2 || head[8] != 2 || le32(&head, 12) != number {
        return Err(bad(NAME, format!("segment {number} has a damaged header or is out of order")));
    }
    let mut set = [0u8; 16];
    set.copy_from_slice(&head[16..32]);
    if *b.set.get_or_insert(set) != set {
        return Err(bad(NAME, format!("segment {number} belongs to another set")));
    }
    let this = le16(&head, 10);
    if number == 1 {
        *method = this;
    }
    match this {
        _ if this != *method => return Err(bad(NAME, "the segments use different compression")),
        0..=2 => {}
        _ => return Err(bad(NAME, "unknown compression method")),
    }
    let index = u16::try_from(index).map_err(|_| bad(NAME, "the set has too many segments"))?;

    let sections = read_sections(seg)?;
    if sections.iter().any(|s| s.flags & ENCRYPTED != 0 || s.kind == ENCRYPTION_KEYS) {
        return Err(encrypted());
    }
    let mut end = None;
    for s in &sections {
        match s.kind {
            DEVICE_INFORMATION | CASE_DATA => read_text(b, seg, s, this)?,
            SECTOR_TABLE => read_table(b, seg, index, s, this)?,
            NEXT => end = Some(End::Next),
            DONE => end = Some(End::Done),
            _ => {}
        }
    }
    end.ok_or_else(|| bad(NAME, "the segment has no end section"))
}

/// Most sections of one segment: a set has two per table of some tens of
/// thousands of chunks.
const MAX_SECTIONS: usize = 1 << 18;

/// The sections of a segment in file order, found by walking back from the
/// descriptor at the end.
fn read_sections(seg: &Segment) -> io::Result<Vec<Section>> {
    let mut sections = Vec::new();
    let mut at = seg
        .len
        .checked_sub(DESCRIPTOR)
        .filter(|&a| a >= HEADER)
        .ok_or_else(|| bad(NAME, "the segment is too short"))?;
    loop {
        let mut d = [0u8; DESCRIPTOR as usize];
        pread(NAME, &seg.file, at, &mut d)?;
        if adler32(&d[..60]) != le32(&d, 60) {
            return Err(bad(NAME, "section descriptor checksum mismatch"));
        }
        let (previous, size) = (le64(&d, 8), le64(&d, 16));
        let start = at
            .checked_sub(size)
            .filter(|&s| s >= HEADER && le32(&d, 24) as u64 == DESCRIPTOR)
            .ok_or_else(|| bad(NAME, "a section lies outside its segment"))?;
        if sections.len() >= MAX_SECTIONS {
            return Err(bad(NAME, "the segment has too many sections"));
        }
        sections.push(Section {
            kind: le32(&d, 0),
            flags: le32(&d, 4),
            start,
            size,
        });
        if previous == 0 {
            break;
        }
        if previous >= at || previous < HEADER {
            return Err(bad(NAME, "the section chain is damaged"));
        }
        at = previous;
    }
    sections.reverse();
    Ok(sections)
}

/// The UTF-16 text of a device information or case data section as lines.
fn section_text(seg: &Segment, s: &Section, method: u16) -> io::Result<String> {
    if s.size > MAX_TEXT {
        return Err(bad(NAME, "a text section is too large"));
    }
    let raw = read_vec(NAME, &seg.file, seg.len, s.start, s.size, MAX_TEXT)?;
    let plain = if raw.first() == Some(&0xff) || method == 0 {
        raw
    } else if method == 2 {
        inflate_bzip2(NAME, &raw, MAX_TEXT as usize)?
    } else {
        inflate_zlib(NAME, &raw, MAX_TEXT as usize)?
    };
    Ok(utf16_text(&plain, false).replace('\u{feff}', ""))
}

/// The value of attribute `key` of a serialized object: line 3 holds the
/// tab separated names, line 4 their values.
fn attribute(text: &str, key: &str) -> Option<u64> {
    let mut lines = text.lines();
    let names = lines.nth(2)?;
    let values = lines.next()?;
    let i = names.split('\t').position(|n| n == key)?;
    values.split('\t').nth(i)?.trim().parse().ok()
}

/// Device information (bytes per sector, sectors) or case data (sectors per
/// chunk): collects the media description.
fn read_text(b: &mut Builder, seg: &Segment, s: &Section, method: u16) -> io::Result<()> {
    let text = section_text(seg, s, method)?;
    let (mut bps, mut spc, mut sectors) = b.media.unwrap_or((0, 0, 0));
    if s.kind == DEVICE_INFORMATION {
        bps = attribute(&text, "bp").unwrap_or(bps);
        sectors = attribute(&text, "ts").unwrap_or(sectors);
    } else {
        spc = attribute(&text, "sb").unwrap_or(spc);
    }
    b.media = Some((bps, spc, sectors));
    Ok(())
}

/// A sector table: header, 16 byte entries, footer.
fn read_table(b: &mut Builder, seg: &Segment, index: u16, s: &Section, method: u16) -> io::Result<()> {
    if s.size < HEADER {
        return Err(bad(NAME, "the table section is too short"));
    }
    let mut h = [0u8; 20];
    pread(NAME, &seg.file, s.start, &mut h)?;
    if adler32(&h[..16]) != le32(&h, 16) {
        return Err(bad(NAME, "table header checksum mismatch"));
    }
    let (first, n) = (le64(&h, 0), le32(&h, 8) as u64);
    let entries_len = n
        .checked_mul(16)
        .filter(|&l| HEADER + l + 4 <= s.size)
        .ok_or_else(|| bad(NAME, "the table is longer than its section"))?;
    if first != b.chunks.len() as u64 {
        return Err(bad(NAME, "the chunk tables are not contiguous"));
    }
    b.room_for(n as usize)?;
    let raw = read_vec(NAME, &seg.file, seg.len, s.start + HEADER, entries_len, u64::MAX)?;
    trailing_adler(NAME, &seg.file, s.start + HEADER + entries_len, &raw)?;
    b.chunks.try_reserve(n as usize).map_err(|_| bad(NAME, "too many chunks for the memory there is"))?;
    for e in raw.chunks_exact(16) {
        let (off, size, flags) = (le64(e, 0), le32(e, 8), le32(e, 12));
        let (kind, stored) = if flags & COMPRESSED != 0 && flags & PATTERN_FILL != 0 {
            // The pattern is the offset field itself, or 8 bytes stored there.
            if size == 0 { (Kind::Pattern, 0) } else { (Kind::PatternAt, 8) }
        } else if flags & COMPRESSED != 0 {
            if method == 0 {
                return Err(bad(NAME, "a compressed chunk in an uncompressed set"));
            }
            (if method == 2 { Kind::Bzip2 } else { Kind::Zlib }, size)
        } else if flags & CHECKSUMMED != 0 {
            (Kind::Checked, size)
        } else {
            (Kind::Plain, size)
        };
        let least = match kind {
            Kind::Pattern => 0,
            Kind::Checked => 4,
            _ => 1,
        };
        let inside = off >= HEADER && off.checked_add(stored as u64).is_some_and(|end| end <= seg.len);
        if stored < least || (kind != Kind::Pattern && !inside) {
            return Err(bad(NAME, "a chunk lies outside its segment"));
        }
        b.chunks.push(Chunk {
            off,
            len: stored,
            seg: index,
            kind,
        });
    }
    Ok(())
}
