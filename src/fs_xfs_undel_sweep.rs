//! A look through the free space for what the trees no longer point to:
//! inodes of chunks that were freed whole (the kernel does not write them
//! again), and directory blocks. A V5 inode
//! or directory block proves itself (its number is in its header, under a
//! checksum); a V4 one is accepted on the shape of its fields.

use crate::disk::lax::{be16, be32, be64};
use super::dir::{self, Entry};
use crate::fs_core::Result;
use crate::fs_xfs::Vol;
use crate::fs_xfs::inode::{DI_CRC, DI_INO, DINODE_MAGIC};
use crate::fs_xfs::util::*;
use crate::undel_core::Step;

/// Most free space looked through (bytes).
pub(super) const MAX_SWEEP: u64 = 16 << 30;
/// Most inodes kept.
const MAX_INODES: usize = 1 << 20;
/// Blocks read at a time.
const CHUNK_BLOCKS: u64 = 256;

/// What the free space held.
#[derive(Default)]
pub(super) struct Swept {
    /// Inodes found: number and raw bytes.
    pub inodes: Vec<(u64, Vec<u8>)>,
    pub names: Vec<Entry>,
    /// Directories that own blocks seen (V5).
    pub owners: Vec<u64>,
    /// Part of the free space was left out: it is bigger than the limit.
    pub limited: bool,
}

/// Looks through `free` (sorted block ranges). `None` when cancelled.
pub(super) fn sweep(vol: &Vol, free: &[(u64, u64)], step: &mut dyn FnMut(Step) -> bool) -> Result<Option<Swept>> {
    let sb = &vol.sb;
    let bs = sb.bs();
    let isz = usize::from(sb.inodesize);
    let per_block = usize::from(sb.inopblock);
    let dirblk = sb.dirblksize();
    let mut out = Swept::default();
    let mut left = MAX_SWEEP;
    for &(s, e) in free {
        let mut at = s;
        while at < e {
            if left == 0 {
                out.limited = true;
                return Ok(Some(out));
            }
            let n = CHUNK_BLOCKS.min(e - at).min(left / bs as u64).max(1);
            let base = sb.fsb_to_byte(at);
            let buf = vol.read_vec(base, n as usize * bs)?;
            for j in 0..n as usize {
                let blk = &buf[j * bs..(j + 1) * bs];
                let fsb = at + j as u64;
                let daddr = sb.fsb_to_byte(fsb);
                if dir::is_dir_block(sb, blk) {
                    let whole = if dirblk > bs { vol.read_vec(daddr, dirblk).ok() } else { None };
                    let b = whole.as_deref().unwrap_or(blk);
                    if !sb.crc() || (crc_ok(b, 4) && be64(b, 8) == daddr >> 9) {
                        dir::scan_block(sb, b, 0, false, &mut out.names);
                        let owner = dir::block_owner(sb, b);
                        if owner != 0 {
                            out.owners.push(owner);
                        }
                    }
                    continue;
                }
                let agno = sb.fsb_agno(fsb);
                let agbno = sb.fsb_agbno(fsb);
                for k in 0..per_block {
                    let raw = &blk[k * isz..(k + 1) * isz];
                    if be16(raw, 0) != DINODE_MAGIC || out.inodes.len() >= MAX_INODES {
                        continue;
                    }
                    let ino = sb.agino_to_ino(agno, (agbno << sb.inopblog) | k as u32);
                    let ok = if sb.crc() {
                        raw[4] == 3 && crc_ok(raw, DI_CRC) && be64(raw, DI_INO) == ino
                    } else {
                        (1..=2).contains(&raw[4]) && raw[5] <= 3 && be32(raw, 96) == 0xFFFF_FFFF
                    };
                    // Freed ones have no mode; the inodes of a chunk freed whole are
                    // the live inodes they were, never written again.
                    let mode = be16(raw, 2) & 0xF000;
                    if ok && (mode == 0 || mode == 0x8000 || mode == 0x4000) {
                        out.inodes.push((ino, raw.to_vec()));
                    }
                }
            }
            left = left.saturating_sub(n * bs as u64);
            at += n;
            if !step(Step::Done(n * bs as u64)) {
                return Ok(None);
            }
        }
    }
    Ok(Some(out))
}
