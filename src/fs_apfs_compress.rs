//! Transparent compression of APFS files (decmpfs): the header kept in the
//! `com.apple.decmpfs` attribute, data inline in that attribute or in 64 KiB
//! chunks of the resource fork, and the zlib, LZVN, LZFSE and stored
//! variants. LZBITMAP lives in `fs_apfs_zbm.rs`. The LZVN and LZFSE decoders follow Apple's reference
//! implementation (BSD-3-Clause, github.com/lzfse/lzfse), rewritten in safe
//! Rust; every length is checked against the output size the file declares.

use crate::fs_core::{FsError, Result};
use crate::fs_hfsplus::decmpfs::lzfse::{lzfse, lzvn};

/// Size of a decompressed chunk of the resource fork variants.
pub(crate) const CHUNK: u64 = 0x10000;

/// decmpfs algorithm numbers.
pub(crate) const ZLIB_ATTR: u32 = 3;
pub(crate) const ZLIB_RSRC: u32 = 4;
pub(crate) const LZVN_ATTR: u32 = 7;
pub(crate) const LZVN_RSRC: u32 = 8;
pub(crate) const PLAIN_ATTR: u32 = 9;
pub(crate) const PLAIN_RSRC: u32 = 10;
pub(crate) const LZFSE_ATTR: u32 = 11;
pub(crate) const LZFSE_RSRC: u32 = 12;
pub(crate) const LZBITMAP_ATTR: u32 = 13;
pub(crate) const LZBITMAP_RSRC: u32 = 14;

fn bad(what: &str) -> FsError {
    FsError::Corrupt(format!("compressed file: {what}"))
}

/// The decmpfs header: (algorithm, uncompressed size).
pub(crate) fn header(attr: &[u8]) -> Result<(u32, u64)> {
    if attr.len() < 16 || &attr[0..4] != b"fpmc" {
        return Err(bad("bad decmpfs header"));
    }
    let algo = u32::from_le_bytes([attr[4], attr[5], attr[6], attr[7]]);
    let mut s = [0u8; 8];
    s.copy_from_slice(&attr[8..16]);
    Ok((algo, u64::from_le_bytes(s)))
}

/// Whether this build decodes the algorithm.
pub(crate) fn supported(algo: u32) -> Result<()> {
    match algo {
        ZLIB_ATTR | ZLIB_RSRC | LZVN_ATTR | LZVN_RSRC | PLAIN_ATTR | PLAIN_RSRC | LZFSE_ATTR
        | LZFSE_RSRC | LZBITMAP_ATTR | LZBITMAP_RSRC => Ok(()),
        n => Err(FsError::Unsupported(format!(
            "compressed file of unknown decmpfs type {n}"
        ))),
    }
}

/// Whether the data of the algorithm lives in the resource fork.
pub(crate) fn in_rsrc(algo: u32) -> bool {
    matches!(algo, ZLIB_RSRC | LZVN_RSRC | PLAIN_RSRC | LZFSE_RSRC | LZBITMAP_RSRC)
}

/// Reads `b` at byte `o` of a resource fork of `len` bytes: from the bytes of
/// an embedded one, or through `stream` for one kept in blocks.
pub(crate) fn fork_read(
    len: u64,
    embedded: Option<&[u8]>,
    o: u64,
    b: &mut [u8],
    stream: impl FnOnce(u64, &mut [u8]) -> Result<()>,
) -> Result<()> {
    if o.saturating_add(b.len() as u64) > len {
        return Err(FsError::Corrupt("resource fork read out of bounds".into()));
    }
    match embedded {
        Some(v) => {
            b.copy_from_slice(&v[o as usize..o as usize + b.len()]);
            Ok(())
        }
        None => stream(o, b),
    }
}

/// Decodes one chunk (`raw` is its stored form) into at most `want` bytes.
pub(crate) fn decode_chunk(algo: u32, raw: &[u8], want: usize) -> Result<Vec<u8>> {
    let first = *raw.first().ok_or_else(|| bad("empty chunk"))?;
    let out = match algo {
        ZLIB_ATTR | ZLIB_RSRC => {
            // any zlib stream has deflate (8) in the low half of its
            // first byte
            if first & 0x0f == 8 {
                miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(raw, want)
                    .map_err(|_| bad("zlib data does not decode"))?
            } else if first & 0x0f == 0x0f {
                raw[1..].to_vec()
            } else {
                return Err(bad("zlib chunk of unknown kind"));
            }
        }
        LZVN_ATTR | LZVN_RSRC => {
            if first == 0x06 {
                raw[1..].to_vec()
            } else {
                let mut out = Vec::with_capacity(want);
                lzvn(raw, &mut out, want)?;
                out
            }
        }
        LZFSE_ATTR | LZFSE_RSRC => {
            if first == 0x62 {
                let mut out = Vec::with_capacity(want.min(1 << 20));
                lzfse(raw, &mut out, want)?;
                out
            } else if first == 0xFF {
                raw[1..].to_vec()
            } else {
                return Err(bad("LZFSE chunk of unknown kind"));
            }
        }
        LZBITMAP_ATTR | LZBITMAP_RSRC => {
            if first == 0x5a {
                super::zbm::decode(raw, want)?
            } else if first & 0x0f == 0x0f {
                raw[1..].to_vec()
            } else {
                return Err(bad("LZBITMAP chunk of unknown kind"));
            }
        }
        PLAIN_ATTR | PLAIN_RSRC => {
            if first != 0xCC {
                return Err(bad("uncompressed chunk without its marker"));
            }
            raw[1..].to_vec()
        }
        _ => return Err(bad("unknown type")),
    };
    if out.len() > want {
        return Err(bad("chunk decodes to more than the file holds"));
    }
    Ok(out)
}

/// The data of a file compressed into its attribute (`size` bytes).
pub(crate) fn inline_data(algo: u32, attr: &[u8], size: u64) -> Result<Vec<u8>> {
    if size > CHUNK {
        return Err(bad("inline compressed data larger than a chunk"));
    }
    let mut data = decode_chunk(algo, &attr[16..], size as usize)?;
    if (data.len() as u64) < size {
        return Err(bad("compressed data shorter than the file"));
    }
    data.truncate(size as usize);
    Ok(data)
}

/// The data of chunk `index` of a resource-fork file of `size` bytes;
/// `index` must lie inside the file.
pub(crate) fn rsrc_data(
    algo: u32,
    index: u64,
    size: u64,
    rsrc_len: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> Result<()>,
) -> Result<Vec<u8>> {
    let left = index.checked_mul(CHUNK).and_then(|at| size.checked_sub(at)).ok_or_else(|| bad("chunk past the end of the file"))?;
    let len = left.min(CHUNK) as usize;
    let (off, packed) = rsrc_chunk(algo, index, rsrc_len, read)?;
    let mut raw = vec![0u8; packed as usize];
    read(off, &mut raw)?;
    let mut data = decode_chunk(algo, &raw, len)?;
    if data.len() < len {
        return Err(bad("compressed chunk shorter than expected"));
    }
    data.truncate(len);
    Ok(data)
}

/// The (offset, length) of chunk `index` inside the resource fork, which
/// `read` reads (offset, buffer) from.
fn rsrc_chunk(
    algo: u32,
    index: u64,
    rsrc_len: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> Result<()>,
) -> Result<(u64, u64)> {
    let (off, len) = match algo {
        LZVN_RSRC | LZFSE_RSRC | LZBITMAP_RSRC => {
            // A table of little-endian offsets: one per chunk plus the end.
            let mut b = [0u8; 8];
            read(index * 4, &mut b)?;
            let a = u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            let e = u64::from(u32::from_le_bytes([b[4], b[5], b[6], b[7]]));
            (
                a,
                e.checked_sub(a)
                    .ok_or_else(|| bad("chunk table out of order"))?,
            )
        }
        _ => {
            // Resource fork header (big endian), then at data_offs a 4 byte
            // length, a count and (offset, size) pairs relative to data_offs+4.
            let mut h = [0u8; 16];
            read(0, &mut h)?;
            let data_offs = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
            let mut e = [0u8; 8];
            read(data_offs + 4 + 4 + index * 8, &mut e)?;
            let a = u64::from(u32::from_le_bytes([e[0], e[1], e[2], e[3]]));
            let l = u64::from(u32::from_le_bytes([e[4], e[5], e[6], e[7]]));
            (data_offs + 4 + a, l)
        }
    };
    if len == 0 || len > 2 * CHUNK + 64 || off.checked_add(len).is_none_or(|end| end > rsrc_len) {
        return Err(bad("chunk outside the resource fork"));
    }
    Ok((off, len))
}
