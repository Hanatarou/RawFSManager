//! Copying a recovered file out: its blocks are read straight from the
//! volume (nothing goes through the live directory tree), holes and
//! preallocated ranges are left unwritten (the file is sparse), and blocks
//! that something else took are left as zeros, never filled with whatever
//! is there now. Encrypted content is decrypted when its key is loaded and
//! copied as ciphertext otherwise.

use crate::fs_ext4::inode::Inode;
use std::io::Write;
use crate::undel_nat::copy_piece;

use crate::disk::DiskSource;
use crate::fs_core::{FsError, Result};
use crate::fs_crypt::Kind as CryptKind;
use crate::fs_ext4::Ext4Fs;

use super::{Candidate, Kind};

/// Bytes read per request.
const CHUNK: u64 = 1 << 20;

/// What writing one file did.
#[derive(Clone, Copy, Debug, Default)]
pub struct WriteReport {
    /// Bytes written (not counting holes).
    pub written: u64,
    /// Blocks left as zeros because they were taken by something else.
    pub zero_blocks: u64,
    /// The content was copied as ciphertext: the key is not loaded.
    pub ciphertext: bool,
    /// Stopped by the caller; the file is incomplete.
    pub cancelled: bool,
}

impl Ext4Fs {
    /// Writes the content of `c` into `file` (a new, empty file). `cancel` is
    /// asked between chunks, `done` gets the bytes written after each.
    pub fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        let mut rep = WriteReport::default();
        if c.kind == Kind::Folder {
            return Ok(rep);
        }
        let bs = self.block_size;
        let size = c.size;
        if let Some(data) = &c.inline {
            let n = (size as usize).min(data.len());
            file.write_all(&data[..n]).map_err(FsError::Io)?;
            rep.written = n as u64;
            done(n as u64);
            return Ok(rep);
        }
        file.set_len(size).map_err(FsError::Io)?;
        let cipher = if c.encrypted {
            let found = c.native.get::<Inode>().and_then(|i| self.fscrypt_cipher(i, CryptKind::Contents).ok());
            rep.ciphertext = found.is_none();
            found.map(|(_, fc)| fc)
        } else {
            None
        };
        let size_blocks = size.div_ceil(bs);
        let per_chunk = (CHUNK / bs).max(1);
        for run in &c.runs {
            if run.lost {
                rep.zero_blocks += run.len;
                continue;
            }
            if run.uninit {
                continue;
            }
            if run.lblk >= size_blocks {
                continue;
            }
            let start = run.lblk * bs;
            let bytes = ((run.lblk + run.len.min(size_blocks - run.lblk)) * bs).min(size) - start;
            let mut read = |rel: u64, take: usize| {
                let (at, n) = (rel / bs, (take as u64).div_ceil(bs));
                let phys = run.phys + at;
                if phys.checked_add(n).is_none_or(|e| e > self.sb.blocks_count) {
                    return Err(FsError::Corrupt("recovered run is outside the filesystem".into()));
                }
                let mut buf = vec![0u8; (n * bs) as usize];
                let got = self.src.read_at(self.base + phys * bs, &mut buf).map_err(FsError::Io)?;
                if got < buf.len() {
                    return Err(FsError::Corrupt("short read — truncated image/device".into()));
                }
                if let Some(fc) = &cipher {
                    for (i, blk) in buf.chunks_mut(bs as usize).enumerate() {
                        fc.decrypt_block(run.lblk + at + i as u64, blk)
                            .map_err(|e| FsError::Corrupt(format!("decryption failed: {e}")))?;
                    }
                }
                Ok(buf)
            };
            if !copy_piece(file, start, bytes, per_chunk * bs, &mut read, cancel, done, &mut rep)? {
                return Ok(rep);
            }
        }
        Ok(rep)
    }
}
