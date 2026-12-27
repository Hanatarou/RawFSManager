//! Copying a recovered XFS file out: the blocks are read straight from the
//! volume, preallocated ranges and holes stay unwritten (the file is
//! sparse), and blocks something else took are left as zeros.

use super::XfsNative;
use crate::undel_nat::copy_piece;
use crate::fs_core::{FsError, Result};
use crate::fs_xfs::XfsFs;
use crate::undel_core::{Candidate, WriteReport};

/// Bytes read per request.
const CHUNK: u64 = 1 << 20;

pub(super) fn write(
    fs: &XfsFs,
    c: &Candidate,
    file: &mut std::fs::File,
    cancel: &dyn Fn() -> bool,
    done: &mut dyn FnMut(u64),
) -> Result<WriteReport> {
    let mut rep = WriteReport::default();
    let Some(nat) = c.content::<XfsNative>("xfs")? else {
        return Ok(rep);
    };
    let vol = &fs.vol;
    let bs = vol.sb.bs() as u64;
    let size = c.size;
    file.set_len(size).map_err(FsError::Io)?;
    let size_blocks = size.div_ceil(bs);
    let per_chunk = (CHUNK / bs).max(1);
    for e in &nat.exts {
        if e.len == 0 || e.off >= size_blocks {
            continue;
        }
        let len = e.len.min(size_blocks - e.off);
        if e.lost {
            rep.zero_blocks += len;
            continue;
        }
        if e.unwritten {
            continue;
        }
        if !vol.sb.fsb_valid(e.block) || !vol.sb.fsb_valid(e.block + len - 1) {
            return Err(FsError::Corrupt("xfs: recovered extent is outside the volume".into()));
        }
        let start = e.off * bs;
        let bytes = ((e.off + len) * bs).min(size) - start;
        let mut read = |rel: u64, take: usize| {
            // Whole blocks; an extent never crosses an allocation group.
            vol.read_vec(vol.sb.fsb_to_byte(e.block + rel / bs), take.next_multiple_of(bs as usize))
        };
        if !copy_piece(file, start, bytes, per_chunk * bs, &mut read, cancel, done, &mut rep)? {
            return Ok(rep);
        }
    }
    Ok(rep)
}
