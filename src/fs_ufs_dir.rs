//! UFS directories: 512-byte chunks (DIRBLKSIZ) of `struct direct`
//! records that never cross a chunk.

use super::sb::Endian;
use crate::fs_core::{FsError, Result};

pub const DIRBLKSIZ: usize = 512;
pub const MAXNAMLEN: usize = 255;

/// One live entry: where it sits and what it says.
#[derive(Clone, Debug)]
pub struct Dirent {
    /// Byte offset of the record inside the directory.
    pub off: u64,
    pub ino: u32,
    pub reclen: u16,
    pub name: Vec<u8>,
}

/// Record length needed for a name of `n` bytes.
pub fn dirsiz(n: usize) -> usize {
    (8 + n + 1).next_multiple_of(4)
}

/// The fields of a `struct direct`, unchecked.
pub(super) struct Raw {
    pub ino: u32,
    pub reclen: usize,
    pub namlen: usize,
    pub dtype: u8,
}

/// The record at `p` of `chunk`; `old` is the 4.2BSD format (16-bit name
/// length, no type byte). `None` if its header does not fit.
pub(super) fn record(chunk: &[u8], p: usize, e: Endian, old: bool) -> Option<Raw> {
    let head = chunk.get(p..p + 8)?;
    let (namlen, dtype) = if old { (usize::from(e.g16(head, 6)), 0) } else { (usize::from(head[7]), head[6]) };
    Some(Raw { ino: e.g32(head, 0), reclen: usize::from(e.g16(head, 4)), namlen, dtype })
}

/// Whether a record length at `p` of a chunk of `len` bytes can be followed.
pub(super) fn reclen_ok(p: usize, reclen: usize, len: usize) -> bool {
    reclen >= 8 && reclen.is_multiple_of(4) && p + reclen <= len
}

/// Reads the records of one chunk. `old` is the 4.2BSD format (16-bit name
/// length, no type byte). Entries with inode 0 are returned too (as free
/// space holders) so the writer sees every record.
pub fn parse_chunk(chunk: &[u8], base: u64, e: Endian, old: bool) -> Result<Vec<Dirent>> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < chunk.len() {
        let Some(Raw { ino, reclen, namlen, .. }) = record(chunk, p, e, old) else {
            return Err(FsError::Corrupt("directory record past its chunk".into()));
        };
        if !reclen_ok(p, reclen, chunk.len()) {
            return Err(FsError::Corrupt(format!(
                "bad directory record length {reclen} at {}",
                base + p as u64
            )));
        }
        if ino != 0 && (namlen == 0 || namlen > MAXNAMLEN || dirsiz(namlen) > reclen) {
            return Err(FsError::Corrupt(format!(
                "bad directory name length at {}",
                base + p as u64
            )));
        }
        let name = if ino != 0 {
            chunk[p + 8..p + 8 + namlen].to_vec()
        } else {
            Vec::new()
        };
        out.push(Dirent {
            off: base + p as u64,
            ino,
            reclen: reclen as u16,
            name,
        });
        p += reclen;
    }
    Ok(out)
}

/// Writes a record header and name at `p` of `chunk`; the format is the byte order and whether it is the 4.2BSD record
/// (16-bit name length, no type byte).
pub fn put_entry_fmt(
    chunk: &mut [u8],
    p: usize,
    (e, old): (Endian, bool),
    ino: u32,
    reclen: u16,
    dtype: u8,
    name: &[u8],
) {
    e.p32(chunk, p, ino);
    e.p16(chunk, p + 4, reclen);
    if old {
        e.p16(chunk, p + 6, name.len() as u16);
    } else {
        chunk[p + 6] = dtype;
        chunk[p + 7] = name.len() as u8;
    }
    chunk[p + 8..p + 8 + name.len()].copy_from_slice(name);
    // The name is NUL terminated and padded with zeros.
    let end = p + dirsiz(name.len());
    chunk[p + 8 + name.len()..end].fill(0);
}

/// Checks a new entry name.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsError::WriteRefused(format!("invalid name '{name}'")));
    }
    if name.len() > MAXNAMLEN {
        return Err(FsError::WriteRefused(format!(
            "the name is longer than {MAXNAMLEN} bytes"
        )));
    }
    if name.bytes().any(|b| b == 0 || b == b'/') {
        return Err(FsError::WriteRefused("the name contains '/' or NUL".into()));
    }
    Ok(())
}
