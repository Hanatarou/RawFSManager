//! decmpfs: files compressed by macOS (`UF_COMPRESSED`). The data fork is
//! empty; the attribute `com.apple.decmpfs` holds a header and either the
//! whole compressed content or nothing, the content then being in the
//! resource fork in 64 KiB chunks.
//!
//! Kinds read: 1 and 9 (uncompressed, attribute), 3 (zlib, attribute),
//! 4 (zlib, resource fork), 7 (LZVN, attribute), 8 (LZVN, resource fork),
//! 10 (uncompressed, resource fork), 11 (LZFSE, attribute) and 12 (LZFSE,
//! resource fork). Others (LZBITMAP, dataless files) are reported as
//! unsupported.

#[path = "fs_hfsplus_lzfse.rs"]
pub(crate) mod lzfse;

use crate::sync_util::unpoisoned;
use super::HfsPlus;
use super::format::{CatRecord, FORK_RSRC};
use crate::fs_core::{FsError, Result};
use std::sync::Arc;

const MAGIC: u32 = 0x636D_7066; // "fpmc" read little-endian
pub(crate) const CHUNK: u64 = 65536;
/// Largest content kept whole in memory (attribute kinds).
pub(super) const MAX_INLINE: u64 = 64 << 20;

/// What the volume remembers of the compressed file read last.
pub(crate) struct Cached {
    id: u32,
    header: Arc<Header>,
    inflated: Option<Arc<Vec<u8>>>,
    /// The chunk table of a resource-fork kind, read once.
    table: Option<Arc<Vec<(u64, u64)>>>,
}

pub struct Header {
    pub kind: u32,
    pub size: u64,
    pub data: Vec<u8>,
}

fn bad(what: &str) -> FsError {
    FsError::Corrupt(format!("decmpfs: {what}"))
}

fn le32(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).ok_or_else(|| bad("truncated"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn be32(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).ok_or_else(|| bad("truncated"))?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Decompresses one chunk (or the whole attribute content) of `kind` into
/// exactly `want` bytes.
pub(crate) fn inflate(kind: u32, data: &[u8], want: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(want);
    match kind {
        3 | 4 => {
            if data.first().is_some_and(|b| b & 0x0F == 0x0F) {
                out.extend_from_slice(&data[1..]);
            } else {
                out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, want)
                    .map_err(|_| bad("zlib data"))?;
            }
        }
        7 | 8 => {
            if data.first() == Some(&0x06) {
                out.extend_from_slice(&data[1..]);
            } else {
                lzfse::lzvn(data, &mut out, want)?;
            }
        }
        11 | 12 => {
            if data.first() == Some(&0xFF) {
                out.extend_from_slice(&data[1..]);
            } else {
                lzfse::lzfse(data, &mut out, want)?;
            }
        }
        9 | 10 => {
            if data.first() != Some(&0xCC) {
                return Err(bad("uncompressed chunk without its marker"));
            }
            out.extend_from_slice(&data[1..]);
        }
        _ => {
            return Err(FsError::Unsupported(format!(
                "decmpfs compression type {kind}"
            )));
        }
    }
    if out.len() < want {
        return Err(bad("content shorter than its size"));
    }
    out.truncate(want);
    Ok(out)
}

/// The bytes of the resource fork up to the end of the chunk table.
/// `data_off` is where the resource data starts (type 4 only).
pub(crate) fn table_len(kind: u32, chunks: u64, data_off: u64) -> u64 {
    if kind == 4 { data_off + 8 + chunks * 8 } else { (chunks + 1) * 4 }
}

impl HfsPlus {
    /// The decmpfs header of file `id`, if it has one.
    pub(crate) fn decmpfs_header(&self, id: u32) -> Result<Option<Arc<Header>>> {
        let cached = unpoisoned(&self.decmpfs_cache);
        if let Some(c) = cached.as_ref().filter(|c| c.id == id) {
            return Ok(Some(c.header.clone()));
        }
        drop(cached);
        let Some(h) = self.read_decmpfs_header(id)? else {
            return Ok(None);
        };
        let h = Arc::new(h);
        *unpoisoned(&self.decmpfs_cache) = Some(Cached {
            id,
            header: h.clone(),
            inflated: None,
            table: None,
        });
        Ok(Some(h))
    }

    /// The content of an inline-compressed file, inflated once.
    fn inflated(&self, id: u32, h: &Header) -> Result<Arc<Vec<u8>>> {
        {
            let cache = unpoisoned(&self.decmpfs_cache);
            if let Some(all) = cache
                .as_ref()
                .filter(|c| c.id == id)
                .and_then(|c| c.inflated.clone())
            {
                return Ok(all);
            }
        }
        // Inflated outside the lock: it can take a while.
        let all = Arc::new(inflate(h.kind, &h.data, h.size as usize)?);
        let mut cache = unpoisoned(&self.decmpfs_cache);
        if let Some(c) = cache.as_mut().filter(|c| c.id == id) {
            c.inflated = Some(all.clone());
        }
        Ok(all)
    }

    fn read_decmpfs_header(&self, id: u32) -> Result<Option<Header>> {
        let Some(v) = self.raw_attribute(id, "com.apple.decmpfs", MAX_INLINE)? else {
            return Ok(None);
        };
        if v.len() < 16 || le32(&v, 0)? != MAGIC {
            return Err(bad("bad header"));
        }
        let size = u64::from_le_bytes(v[8..16].try_into().expect("8 bytes"));
        Ok(Some(Header {
            kind: le32(&v, 4)?,
            size,
            data: v[16..].to_vec(),
        }))
    }

    /// Reads compressed file content.
    pub(crate) fn read_compressed(
        &self,
        r: &CatRecord,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        let h = self
            .decmpfs_header(r.id)?
            .ok_or_else(|| bad("compressed file without com.apple.decmpfs"))?;
        if offset >= h.size {
            return Ok(0);
        }
        let n = ((h.size - offset) as usize).min(buf.len());
        match h.kind {
            1 => {
                let src = h
                    .data
                    .get(..h.size as usize)
                    .ok_or_else(|| bad("short content"))?;
                buf[..n].copy_from_slice(&src[offset as usize..offset as usize + n]);
                Ok(n)
            }
            3 | 7 | 9 | 11 => {
                if h.size > MAX_INLINE {
                    return Err(bad("attribute content too large"));
                }
                let all = self.inflated(r.id, &h)?;
                buf[..n].copy_from_slice(&all[offset as usize..offset as usize + n]);
                Ok(n)
            }
            4 | 8 | 10 | 12 => self.read_chunks(r, &h, offset, &mut buf[..n]),
            k => Err(FsError::Unsupported(format!(
                "decmpfs compression type {k}"
            ))),
        }
    }

    /// Chunk table of a resource-fork kind: (offset, length) of each chunk
    /// in the resource fork.
    pub(crate) fn chunk_table(
        &self,
        kind: u32,
        rsrc: &[u8],
        chunks: u64,
        fork_size: u64,
    ) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        // The count comes from the file's header: a refusal, not an abort.
        // Every chunk has at least 4 bytes of table in the fork.
        if chunks > rsrc.len() as u64 / 4 {
            return Err(bad("chunk count"));
        }
        out.try_reserve_exact(chunks as usize)
            .map_err(|_| bad("chunk table too large"))?;
        if kind == 4 {
            let data_off = be32(rsrc, 0)? as u64;
            let base = data_off + 4;
            let count = le32(rsrc, base as usize)? as u64;
            if count != chunks {
                return Err(bad("chunk count"));
            }
            for i in 0..count {
                let at = (base + 4 + i * 8) as usize;
                let o = le32(rsrc, at)? as u64;
                let l = le32(rsrc, at + 4)? as u64;
                out.push((base + o, l));
            }
        } else {
            for i in 0..chunks {
                let a = le32(rsrc, (i * 4) as usize)? as u64;
                let b = le32(rsrc, (i * 4 + 4) as usize)? as u64;
                if b < a {
                    return Err(bad("chunk offsets"));
                }
                out.push((a, b - a));
            }
        }
        for &(o, l) in &out {
            if o + l > fork_size || l > 2 * CHUNK + 64 {
                return Err(bad("chunk outside the resource fork"));
            }
        }
        Ok(out)
    }

    fn read_chunks(&self, r: &CatRecord, h: &Header, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let chunks = h.size.div_ceil(CHUNK);
        if chunks > (1 << 26) {
            return Err(bad("too many chunks"));
        }
        let runs = self.fork_runs(r.id, FORK_RSRC, &r.rsrc)?;
        let size = r.rsrc.logical_size;
        let read = |off: u64, len: usize| -> Result<Vec<u8>> {
            let mut v = Vec::new();
            v.try_reserve_exact(len)
                .map_err(|_| bad("resource fork too large"))?;
            v.resize(len, 0);
            let got = self.read_fork(&runs, size, off, &mut v)?;
            if got < len {
                return Err(bad("resource fork too short"));
            }
            Ok(v)
        };
        let kept = unpoisoned(&self.decmpfs_cache).as_ref().filter(|c| c.id == r.id).and_then(|c| c.table.clone());
        let table = match kept {
            Some(t) => t,
            None => {
                // The table only: its size is known from the chunk count.
                let data_off = if h.kind == 4 { u64::from(be32(&read(0, 4)?, 0)?) } else { 0 };
                let table_len = table_len(h.kind, chunks, data_off);
                if table_len > size {
                    return Err(bad("chunk table larger than the resource fork"));
                }
                let table_bytes = read(0, table_len as usize)?;
                let table = Arc::new(self.chunk_table(h.kind, &table_bytes, chunks, size)?);
                if let Some(c) = unpoisoned(&self.decmpfs_cache).as_mut().filter(|c| c.id == r.id) {
                    c.table = Some(table.clone());
                }
                table
            }
        };
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let c = pos / CHUNK;
            let (o, l) = table[c as usize];
            let want = (h.size - c * CHUNK).min(CHUNK) as usize;
            let raw = read(o, l as usize)?;
            let plain = inflate(h.kind, &raw, want)?;
            let from = (pos - c * CHUNK) as usize;
            let n = (plain.len() - from).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&plain[from..from + n]);
            done += n;
        }
        Ok(done)
    }
}
