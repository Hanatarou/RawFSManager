//! The ZIP (and ZIP64) container of an AFF4 volume: the central directory,
//! members stored or deflated, and the CRC-32 every member carries.

use crate::container::imgio::percent_decode;
use super::NAME;
use crate::container::forensic::{bad, le16, le32, le64, pread, read_vec};
use std::collections::HashMap;
use std::fs::File;
use std::io;

const LOCAL_SIG: u32 = 0x0403_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const LOCATOR_SIG: u32 = 0x0706_4b50;
const EOCD64_SIG: u32 = 0x0606_4b50;
/// The central directory of a volume is at most this large.
const MAX_DIRECTORY: u64 = 256 << 20;
/// Bytes of the end-of-directory record, and the longest comment after it.
const EOCD: u64 = 22;
const MAX_COMMENT: u64 = 65535;

/// One file of the volume.
#[derive(Clone, Copy)]
pub(super) struct Member {
    local: u64,
    /// Stored (compressed) and original sizes.
    pub(super) packed: u64,
    pub(super) size: u64,
    method: u16,
    crc: u32,
}

pub(super) struct Zip {
    file: File,
    len: u64,
    /// By name, percent-decoded: `aff4%3A%2F%2Fx/00000000` is `aff4://x/00000000`.
    members: HashMap<String, Member>,
}

/// CRC-32 (IEEE), the checksum of ZIP members.
pub(super) fn crc32(crc: u32, data: &[u8]) -> u32 {
    !crate::crc32c::ieee_raw(!crc, data)
}

impl Zip {
    pub(super) fn open(file: File) -> io::Result<Zip> {
        let len = file.metadata()?.len();
        let (entries, cd_size, cd_off) = directory_at(&file, len)?;
        if cd_size > MAX_DIRECTORY || cd_off.checked_add(cd_size).is_none_or(|e| e > len) {
            return Err(bad(NAME, "the zip directory is damaged"));
        }
        let cd = read_vec(NAME, &file, len, cd_off, cd_size, MAX_DIRECTORY)?;
        let mut members = HashMap::new();
        let mut at = 0usize;
        for _ in 0..entries {
            let h = cd
                .get(at..at + 46)
                .filter(|h| le32(h, 0) == CENTRAL_SIG)
                .ok_or_else(|| bad(NAME, "the zip directory is damaged"))?;
            let (name_len, extra_len, comment_len) = (le16(h, 28) as usize, le16(h, 30) as usize, le16(h, 32) as usize);
            let end = at + 46 + name_len + extra_len + comment_len;
            if end > cd.len() {
                return Err(bad(NAME, "the zip directory is damaged"));
            }
            let name = &cd[at + 46..at + 46 + name_len];
            let extra = &cd[at + 46 + name_len..at + 46 + name_len + extra_len];
            let (mut packed, mut size, mut local) = (le32(h, 20) as u64, le32(h, 24) as u64, le32(h, 42) as u64);
            // ZIP64: the fields that did not fit hold 0xFFFFFFFF and follow in the extra data.
            let mut x = 0usize;
            while x + 4 <= extra.len() {
                let (id, n) = (le16(extra, x), le16(extra, x + 2) as usize);
                let body = extra.get(x + 4..x + 4 + n).ok_or_else(|| bad(NAME, "the zip directory is damaged"))?;
                if id == 1 {
                    let mut k = 0usize;
                    for field in [&mut size, &mut packed, &mut local] {
                        if *field == 0xFFFF_FFFF {
                            *field = body.get(k..k + 8).map(|_| le64(body, k)).ok_or_else(|| bad(NAME, "the zip directory is damaged"))?;
                            k += 8;
                        }
                    }
                }
                x += 4 + n;
            }
            let member = Member {
                local,
                packed,
                size,
                method: le16(h, 10),
                crc: le32(h, 16),
            };
            if local >= len || member.local.saturating_add(member.packed) > len {
                return Err(bad(NAME, "a zip member lies outside the file"));
            }
            members.insert(percent_decode(name), member);
            at = end;
        }
        Ok(Zip { file, len, members })
    }

    pub(super) fn get(&self, name: &str) -> Option<Member> {
        self.members.get(name).copied()
    }

    /// Where the data of a stored member starts (after its local header).
    fn data_start(&self, m: &Member) -> io::Result<u64> {
        let mut h = [0u8; 30];
        pread(NAME, &self.file, m.local, &mut h)?;
        if le32(&h, 0) != LOCAL_SIG {
            return Err(bad(NAME, "a zip member header is damaged"));
        }
        let start = m.local + 30 + le16(&h, 26) as u64 + le16(&h, 28) as u64;
        if start.saturating_add(m.packed) > self.len {
            return Err(bad(NAME, "a zip member lies outside the file"));
        }
        Ok(start)
    }

    /// The whole member, checked against its CRC-32.
    pub(super) fn read(&self, m: &Member, limit: u64) -> io::Result<Vec<u8>> {
        if m.size > limit {
            return Err(bad(NAME, "a zip member is too large"));
        }
        let start = self.data_start(m)?;
        // stored or deflated, the packed form may be a little longer than the content
        let room = limit.saturating_add(limit / 1000 + (64 << 10));
        let raw = read_vec(NAME, &self.file, self.len, start, m.packed, room)?;
        let data = match m.method {
            0 => raw,
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(&raw, limit as usize)
                .map_err(|_| bad(NAME, "a zip member is damaged"))?,
            _ => return Err(bad(NAME, "a zip member uses an unknown compression")),
        };
        if data.len() as u64 != m.size || crc32(0, &data) != m.crc {
            return Err(bad(NAME, "zip member checksum mismatch"));
        }
        Ok(data)
    }

    /// The member handed to `visit` in pieces of `record` bytes times a
    /// count, so that it is never whole in memory; checked against its size
    /// and CRC-32 at the end. A last part shorter than a record is an error.
    pub(super) fn read_records(
        &self,
        m: &Member,
        limit: u64,
        record: usize,
        visit: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        use miniz_oxide::inflate::stream::{InflateState, inflate};
        use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};
        if m.size > limit {
            return Err(bad(NAME, "a zip member is too large"));
        }
        if m.method != 0 && m.method != 8 {
            return Err(bad(NAME, "a zip member uses an unknown compression"));
        }
        let start = self.data_start(m)?;
        let damaged = || bad(NAME, "a zip member is damaged");
        let mut state = (m.method == 8).then(|| InflateState::new_boxed(DataFormat::Raw));
        let mut input = vec![0u8; 64 << 10];
        let mut out = vec![0u8; record * 4096];
        // rounds that moved nothing: a decoder that stays like that is stuck
        let mut stalled = 0u32;
        let (mut read, mut size, mut crc, mut held, mut ended) = (0u64, 0u64, 0u32, 0usize, false);
        let (mut at, mut have) = (0usize, 0usize);
        while !ended {
            if at == have && read < m.packed {
                have = (m.packed - read).min(input.len() as u64) as usize;
                pread(NAME, &self.file, start + read, &mut input[..have])?;
                read += have as u64;
                at = 0;
            }
            let made = match &mut state {
                None => {
                    let n = (have - at).min(out.len() - held);
                    out[held..held + n].copy_from_slice(&input[at..at + n]);
                    at += n;
                    ended = at == have && read == m.packed;
                    n
                }
                Some(state) => {
                    let r = inflate(state, &input[at..have], &mut out[held..], MZFlush::None);
                    at += r.bytes_consumed;
                    match r.status {
                        Ok(MZStatus::StreamEnd) => ended = true,
                        Ok(_) | Err(MZError::Buf) => {
                            stalled = if r.bytes_consumed == 0 && r.bytes_written == 0 { stalled + 1 } else { 0 };
                            if stalled > 64 {
                                return Err(damaged());
                            }
                            // no way on: the input is used up
                            if r.bytes_consumed == 0 && r.bytes_written == 0 && read == m.packed {
                                return Err(damaged());
                            }
                        }
                        Err(_) => return Err(damaged()),
                    }
                    r.bytes_written
                }
            };
            crc = crc32(crc, &out[held..held + made]);
            size += made as u64;
            if size > m.size {
                return Err(damaged());
            }
            held += made;
            let whole = held - held % record;
            if held == out.len() || ended {
                visit(&out[..whole])?;
                out.copy_within(whole..held, 0);
                held -= whole;
            }
        }
        if size != m.size || held != 0 {
            return Err(bad(NAME, "zip member size mismatch"));
        }
        if crc != m.crc {
            return Err(bad(NAME, "zip member checksum mismatch"));
        }
        Ok(())
    }

    /// Reads `buf.len()` bytes at `at` of a stored member's data.
    pub(super) fn read_stored(&self, m: &Member, at: u64, buf: &mut [u8]) -> io::Result<()> {
        if m.method != 0 {
            return Err(bad(NAME, "a zip member with data blocks is compressed, not stored"));
        }
        if at.checked_add(buf.len() as u64).is_none_or(|e| e > m.size) {
            return Err(bad(NAME, "a block lies outside its zip member"));
        }
        pread(NAME, &self.file, self.data_start(m)? + at, buf)
    }

    /// Checks the CRC-32 of a stored member by reading all of it.
    pub(super) fn verify_stored(&self, m: &Member) -> io::Result<()> {
        // Only a stored member is as long as it says: a compressed one is not
        // worth reading.
        if m.method != 0 || m.packed != m.size {
            return Err(bad(NAME, "a zip member with data blocks is compressed, not stored"));
        }
        let start = self.data_start(m)?;
        let mut buf = vec![0u8; 1 << 20];
        let (mut crc, mut done) = (0u32, 0u64);
        while done < m.size {
            let n = (m.size - done).min(buf.len() as u64) as usize;
            pread(NAME, &self.file, start + done, &mut buf[..n])?;
            crc = crc32(crc, &buf[..n]);
            done += n as u64;
        }
        if crc != m.crc {
            return Err(bad(NAME, "zip member checksum mismatch"));
        }
        Ok(())
    }

    /// The number of members.
    pub(super) fn count(&self) -> usize {
        self.members.len()
    }
}

/// The number of entries, size and offset of the central directory.
fn directory_at(file: &File, len: u64) -> io::Result<(u64, u64, u64)> {
    let tail_len = len.min(EOCD + MAX_COMMENT);
    let tail_at = len - tail_len;
    let tail = read_vec(NAME, file, len, tail_at, tail_len, EOCD + MAX_COMMENT)?;
    let at = (0..tail.len().saturating_sub(EOCD as usize - 1))
        .rev()
        .find(|&i| le32(&tail, i) == EOCD_SIG && i + EOCD as usize + le16(&tail, i + 20) as usize <= tail.len())
        .ok_or_else(|| bad(NAME, "the zip directory is missing"))?;
    let (entries, size, off) = (le16(&tail, at + 10) as u64, le32(&tail, at + 12) as u64, le32(&tail, at + 16) as u64);
    if entries != 0xFFFF && size != 0xFFFF_FFFF && off != 0xFFFF_FFFF {
        return Ok((entries, size, off));
    }
    // ZIP64: a locator right before the record points at the larger one.
    let here = tail_at + at as u64;
    let loc_at = here.checked_sub(20).ok_or_else(|| bad(NAME, "the zip64 directory is missing"))?;
    let mut loc = [0u8; 20];
    pread(NAME, file, loc_at, &mut loc)?;
    // Exactly 65535 entries is also a plain zip: no locator, no zip64.
    if le32(&loc, 0) != LOCATOR_SIG && size != 0xFFFF_FFFF && off != 0xFFFF_FFFF {
        return Ok((entries, size, off));
    }
    let rec_at = le64(&loc, 8);
    if le32(&loc, 0) != LOCATOR_SIG || rec_at.checked_add(56).is_none_or(|e| e > len) {
        return Err(bad(NAME, "the zip64 directory is missing"));
    }
    let mut rec = [0u8; 56];
    pread(NAME, file, rec_at, &mut rec)?;
    if le32(&rec, 0) != EOCD64_SIG {
        return Err(bad(NAME, "the zip64 directory is damaged"));
    }
    Ok((le64(&rec, 32), le64(&rec, 40), le64(&rec, 48)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_and_names() {
        // zlib.crc32(b"123456789")
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
        assert_eq!(percent_decode(b"aff4%3A%2F%2Fabc/00000000"), "aff4://abc/00000000");
        assert_eq!(percent_decode(b"100%"), "100%");
        assert_eq!(percent_decode(b"%zz%4"), "%zz%4");
    }
}
