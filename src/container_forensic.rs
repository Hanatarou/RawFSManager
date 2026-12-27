//! What the forensic image readers (E01, AFF, AFF4) share. Evidence images
//! are sealed with hashes and compressed in chunks, so they are read-only by
//! design: a write would break the seal. The readers only say how one chunk
//! of the disk is found and decoded ([`ChunkStore`]); [`Forensic`] turns that
//! into a [`Container`] with a small bounded cache, and the checksum and
//! decoder helpers every format needs are here too.

pub(super) use crate::disk::lax::{le16, le32, le64, be32};
use super::imgio::{Lru, inflate_strict, pieces};
use crate::sync_util::unpoisoned;
use super::Container;
use crate::disk::read_once;
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};

/// Largest decoded chunk (or AFF page) any reader accepts: AFFLIB itself
/// refuses pages above 16 MiB, EWF chunks are 32 KiB to 16 MiB.
pub(super) const MAX_CHUNK: u64 = 64 << 20;
/// Decoded chunks the cache keeps at most.
const CACHE_CHUNKS: usize = 32;
/// Bytes of decoded chunks the cache keeps at most.
const CACHE_BYTES: usize = 64 << 20;

/// An error that names the format and the reason (never a path).
pub(super) use super::imgio::bad;

/// The error of a write to a forensic image.
fn sealed(format: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{format}: forensic images are read-only"),
    )
}

/// Reads exactly `buf.len()` bytes at `offset`.
pub(super) fn pread(format: &str, file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let at = offset
            .checked_add(done as u64)
            .ok_or_else(|| bad(format, "offset out of range"))?;
        match read_once(file, at, &mut buf[done..]) {
            Ok(0) => return Err(bad(format, "the image file is truncated")),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io::Error::new(e.kind(), format!("{format}: read error"))),
        }
    }
    Ok(())
}

/// Reads `len` bytes at `offset` of a file `file_len` bytes long. `len` is
/// checked against the file and against `limit` before anything is allocated.
pub(super) fn read_vec(
    format: &str,
    file: &File,
    file_len: u64,
    offset: u64,
    len: u64,
    limit: u64,
) -> io::Result<Vec<u8>> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| bad(format, "offset out of range"))?;
    if len > limit || end > file_len {
        return Err(bad(format, "a block lies outside the image file"));
    }
    let mut v = vec![0u8; len as usize];
    pread(format, file, offset, &mut v)?;
    Ok(v)
}

/// Adler-32 (RFC 1950), the checksum of EWF.
pub(super) fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for part in data.chunks(5552) {
        for &x in part {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// Inflates a zlib stream (its own Adler-32 is verified) of at most `limit`
/// bytes.
pub(super) fn inflate_zlib(format: &str, data: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    inflate_strict(data, limit, true)
        .ok_or_else(|| bad(format, "compressed chunk is damaged (zlib data or checksum error)"))
}

/// Decodes a bzip2 stream (its block and stream CRCs are verified) of at most
/// `limit` bytes. The decoder is the one of the DMG reader.
pub(super) fn inflate_bzip2(format: &str, data: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    crate::container::bzip2::decode(data, limit).map_err(|why| bad(format, format!("compressed chunk is damaged (bzip2: {why})")))
}

/// Fills `out` from `chunk` at `within`; a chunk that ends first is damage.
pub(super) fn copy_piece(format: &str, chunk: &[u8], within: u64, out: &mut [u8]) -> io::Result<()> {
    let part = usize::try_from(within)
        .ok()
        .and_then(|at| chunk.get(at..at.checked_add(out.len())?))
        .ok_or_else(|| bad(format, "a chunk is shorter than the image says"))?;
    out.copy_from_slice(part);
    Ok(())
}

/// Fills `buf` from `offset` out of chunks of `size` bytes that `chunk` gives.
pub(super) fn copy_chunks(
    format: &str,
    offset: u64,
    buf: &mut [u8],
    size: u64,
    mut chunk: impl FnMut(u64) -> io::Result<Arc<Vec<u8>>>,
) -> io::Result<()> {
    for p in pieces(offset, buf.len(), size) {
        copy_piece(format, &chunk(p.index)?, p.within, &mut buf[p.range])?;
    }
    Ok(())
}

/// Inflates a zlib stream, or a raw deflate stream when there is no zlib
/// header (the AFF4 deflate method is written both ways).
pub(super) fn inflate_any(format: &str, data: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    let zlib = data.len() >= 2
        && data[0] & 0x0f == 8
        && ((data[0] as u32) << 8 | data[1] as u32).is_multiple_of(31);
    if zlib {
        // raw deflate can start with the same two bytes
        inflate_zlib(format, data, limit).or_else(|e| inflate_strict(data, limit, false).ok_or(e))
    } else {
        inflate_strict(data, limit, false)
            .ok_or_else(|| bad(format, "compressed chunk is damaged (deflate data error)"))
    }
}

/// Decodes a raw Snappy block (no framing) of exactly the length it declares,
/// which must not exceed `limit`.
pub(super) fn snappy_decode(src: &[u8], limit: usize) -> Result<Vec<u8>, &'static str> {
    // The declared length, a little-endian base-128 number.
    let (mut total, mut shift, mut pos) = (0usize, 0u32, 0usize);
    loop {
        let b = *src.get(pos).ok_or("snappy block is truncated")?;
        pos += 1;
        if shift > 28 {
            return Err("snappy length is too long");
        }
        total |= ((b & 0x7f) as usize) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            break;
        }
    }
    if total > limit {
        return Err("snappy block is larger than a chunk");
    }
    let mut out = Vec::with_capacity(total);
    while pos < src.len() {
        let tag = src[pos];
        pos += 1;
        let (len, offset) = match tag & 3 {
            0 => {
                let mut len = (tag >> 2) as usize;
                if len >= 60 {
                    let extra = len - 59;
                    let bytes = src.get(pos..pos + extra).ok_or("snappy block is truncated")?;
                    len = bytes.iter().rev().fold(0usize, |v, &x| (v << 8) | x as usize);
                    pos += extra;
                }
                let len = len.checked_add(1).ok_or("snappy literal is too long")?;
                let lit = src
                    .get(pos..pos.saturating_add(len))
                    .ok_or("snappy literal is truncated")?;
                if out.len() + len > total {
                    return Err("snappy block is longer than it declares");
                }
                out.extend_from_slice(lit);
                pos += len;
                continue;
            }
            1 => {
                let b = *src.get(pos).ok_or("snappy block is truncated")?;
                pos += 1;
                (4 + ((tag >> 2) & 7) as usize, (((tag >> 5) as usize) << 8) | b as usize)
            }
            2 => {
                let b = src.get(pos..pos + 2).ok_or("snappy block is truncated")?;
                pos += 2;
                (1 + (tag >> 2) as usize, le16(b, 0) as usize)
            }
            _ => {
                let b = src.get(pos..pos + 4).ok_or("snappy block is truncated")?;
                pos += 4;
                (1 + (tag >> 2) as usize, le32(b, 0) as usize)
            }
        };
        copy_back(&mut out, offset, len, total)?;
    }
    if out.len() != total {
        return Err("snappy block is shorter than it declares");
    }
    Ok(out)
}

/// Decodes one LZ4 block (no frame) of at most `limit` bytes.
pub(super) fn lz4_decode(src: &[u8], limit: usize) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < src.len() {
        let token = src[pos];
        pos += 1;
        let lit = lz4_length(src, &mut pos, (token >> 4) as usize)?;
        let end = pos.checked_add(lit).ok_or("lz4 literal is too long")?;
        let bytes = src.get(pos..end).ok_or("lz4 literal is truncated")?;
        if out.len() + lit > limit {
            return Err("lz4 block is larger than a chunk");
        }
        out.extend_from_slice(bytes);
        pos = end;
        if pos == src.len() {
            // The last sequence holds literals only.
            break;
        }
        let b = src.get(pos..pos + 2).ok_or("lz4 block is truncated")?;
        pos += 2;
        let offset = le16(b, 0) as usize;
        let len = 4 + lz4_length(src, &mut pos, (token & 15) as usize)?;
        copy_back(&mut out, offset, len, limit)?;
    }
    Ok(out)
}

/// A length of LZ4: the nibble, extended by 255-valued bytes while it is 15.
fn lz4_length(src: &[u8], pos: &mut usize, nibble: usize) -> Result<usize, &'static str> {
    let mut len = nibble;
    if nibble == 15 {
        loop {
            let b = *src.get(*pos).ok_or("lz4 block is truncated")?;
            *pos += 1;
            len = len.checked_add(b as usize).ok_or("lz4 length is too long")?;
            if b != 255 {
                break;
            }
        }
    }
    Ok(len)
}

/// Appends `len` bytes copied from `offset` bytes back (the copy may overlap
/// itself), never growing `out` past `limit`.
fn copy_back(out: &mut Vec<u8>, offset: usize, len: usize, limit: usize) -> Result<(), &'static str> {
    if offset == 0 || offset > out.len() {
        return Err("a match points before the start of the block");
    }
    if out.len() + len > limit {
        return Err("block is longer than it declares");
    }
    let start = out.len() - offset;
    for i in 0..len {
        let b = out[start + i];
        out.push(b);
    }
    Ok(())
}

/// Decoded chunks kept for the next read, the least recently used out first.
pub(super) struct ChunkCache {
    slots: Mutex<Lru<Arc<Vec<u8>>>>,
}

impl ChunkCache {
    pub(super) fn new() -> ChunkCache {
        ChunkCache {
            slots: Mutex::new(Lru::new(CACHE_CHUNKS)),
        }
    }

    /// The chunk `key` from the cache, or the one `load` makes.
    pub(super) fn get(
        &self,
        key: u64,
        load: impl FnOnce() -> io::Result<Arc<Vec<u8>>>,
    ) -> io::Result<Arc<Vec<u8>>> {
        if let Some(data) = unpoisoned(&self.slots).get(key) {
            return Ok(data.clone());
        }
        let data = load()?;
        let mut slots = unpoisoned(&self.slots);
        slots.put(key, data.clone());
        slots.trim(|all| all.map(|d| d.len()).sum::<usize>() > CACHE_BYTES);
        Ok(data)
    }
}

/// A disk stored as equal chunks (the last one may be shorter).
pub(super) trait ChunkStore: Send + Sync {
    /// The format, as the messages name it (`"E01"`).
    fn name(&self) -> &'static str;
    /// The format and variant, for the log (`"E01 (EnCase 6, zlib)"`).
    fn variant(&self) -> String;
    /// The size of the disk in bytes.
    fn size(&self) -> u64;
    /// The size of every chunk but the last, in bytes (never 0).
    fn chunk_size(&self) -> u64;
    /// Chunk `index`, decoded and checked; it holds at least as many bytes
    /// as the disk has there (the caller checks).
    fn load(&self, index: u64) -> io::Result<Arc<Vec<u8>>>;
}

/// The [`Container`] of a [`ChunkStore`].
pub(super) struct Forensic<S> {
    store: S,
    cache: ChunkCache,
}

impl<S: ChunkStore + 'static> Forensic<S> {
    pub(super) fn boxed(store: S) -> Box<dyn Container> {
        Box::new(Forensic {
            store,
            cache: ChunkCache::new(),
        })
    }

    fn chunk(&self, index: u64) -> io::Result<Arc<Vec<u8>>> {
        let (size, cs) = (self.store.size(), self.store.chunk_size());
        let want = cs.min(size.saturating_sub(index.saturating_mul(cs))) as usize;
        let data = self.cache.get(index, || self.store.load(index))?;
        if data.len() < want {
            return Err(bad(self.store.name(), "a chunk is shorter than the image says"));
        }
        Ok(data)
    }
}

impl<S: ChunkStore + 'static> Container for Forensic<S> {
    fn format(&self) -> String {
        self.store.variant()
    }

    fn size(&self) -> u64 {
        self.store.size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.store.size();
        if offset >= size {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - offset) as usize;
        let cs = self.store.chunk_size();
        // `chunk` checked that it holds what the disk has there
        copy_chunks(self.store.name(), offset, &mut buf[..want], cs, |i| self.chunk(i))?;
        Ok(want)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<usize> {
        Err(sealed(self.store.name()))
    }
}

/// Checks the Adler-32 of a table stored right after it, at `at`.
pub(super) fn trailing_adler(name: &str, file: &File, at: u64, table: &[u8]) -> io::Result<()> {
    let mut f = [0u8; 4];
    pread(name, file, at, &mut f)?;
    if adler32(table) != u32::from_le_bytes(f) {
        return Err(bad(name, "table checksum mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0..=255 three times, then 70 times `x`: the data of the long vectors.
    fn ramp_data() -> Vec<u8> {
        let mut v: Vec<u8> = (0..=255u8).collect::<Vec<_>>().repeat(3);
        v.extend([b'x'; 70]);
        v
    }

    #[test]
    fn adler32_known_values() {
        // zlib.adler32 of the same bytes.
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(adler32(&[0u8; 100_000]), 0x86AF_0001);
    }

    #[test]
    fn snappy_real_vectors() {
        // python-snappy: snappy.compress(b"hello hello hello hello hello hello")
        let v = [35, 20, 104, 101, 108, 108, 111, 32, 114, 6, 0];
        assert_eq!(snappy_decode(&v, 100).unwrap(), b"hello hello hello hello hello hello");
        // snappy.compress(ramp_data()): a 262-byte literal, copies of 64 and
        // 58 bytes at distance 256, a one-byte literal and overlapping copies.
        let ramp: Vec<u8> = (0..=255u8).collect();
        let mut long = vec![0xc6, 0x06, 0xf4, 0x05, 0x01];
        long.extend(&ramp);
        long.extend([0, 1, 2, 3, 4, 5]);
        long.extend([0xfe, 0x00, 0x01].repeat(7));
        long.extend([0xe6, 0x00, 0x01, 0x00, b'x', 0xfe, 0x01, 0x00, 0x05, 0x01]);
        assert_eq!(snappy_decode(&long, 1000).unwrap(), ramp_data());
        // Declared length above the limit, truncated, and a copy before the start.
        assert!(snappy_decode(&v, 10).is_err());
        assert!(snappy_decode(&v[..8], 100).is_err());
        assert!(snappy_decode(&long[..long.len() - 3], 1000).is_err());
        assert!(snappy_decode(&[0x04, 0x01, 0x02, 0x05], 100).is_err());
    }

    #[test]
    fn lz4_real_vectors() {
        // lz4.block.compress(b"hello hello hello hello hello hello", store_size=False)
        let v = [111, 104, 101, 108, 108, 111, 32, 6, 0, 5, 80, 104, 101, 108, 108, 111];
        assert_eq!(lz4_decode(&v, 100).unwrap(), b"hello hello hello hello hello hello");
        // lz4.block.compress(ramp_data(), store_size=False): an extended
        // literal length, an extended match length and overlapping copies.
        let ramp: Vec<u8> = (0..=255u8).collect();
        let mut long = vec![0xff, 0xf1];
        long.extend(&ramp);
        long.extend([0x00, 0x01, 0xff, 0xee, 0x1f, 0x78, 0x01, 0x00, 0x2d, 0x50]);
        long.extend([b'x'; 5]);
        assert_eq!(lz4_decode(&long, 1000).unwrap(), ramp_data());
        assert!(lz4_decode(&v, 10).is_err());
        assert!(lz4_decode(&v[..9], 100).is_err());
        // An offset of 0 is never valid.
        assert!(lz4_decode(&[0x14, b'a', 0x00, 0x00], 100).is_err());
    }
}
