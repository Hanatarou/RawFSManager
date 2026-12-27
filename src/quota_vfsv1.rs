//! The `vfsv1` quota file: a radix tree of 1 KiB blocks, shared by the ext4
//! and F2FS writers. Only the usage of a record is changed, not its limits.

use crate::disk::lax::{le16, le32, le64};
use crate::fs_core::{FsError, Result};

pub(crate) const QBLK: usize = 1024;
const ENTRY: usize = 72;
const PER_BLOCK: usize = (QBLK - 16) / ENTRY;
/// Fields of the file header: blocks in use, free blocks, blocks with room.
const QI_BLOCKS: usize = 20;
const QI_FREE_BLOCK: usize = 24;
const QI_FREE_ENTRY: usize = 28;

/// The blocks of one quota file, however its file system keeps them. A block
/// here is always 1024 bytes (`QBLK`), whatever the block size of the volume.
pub(crate) trait Blocks {
    fn get(&mut self, n: u64) -> Result<Vec<u8>>;
    fn put(&mut self, n: u64, block: &[u8]) -> Result<()>;
    /// Makes room for block `total`, the one after the last.
    fn append(&mut self, total: u64) -> Result<()>;
}

fn bad() -> FsError {
    FsError::Corrupt("bad quota file".into())
}

use crate::disk::{put_le32 as put32, put_le64 as put64};

fn change(f: &mut dyn Blocks, n: u64, edit: impl FnOnce(&mut [u8])) -> Result<()> {
    let mut block = f.get(n)?;
    edit(&mut block);
    f.put(n, &block)
}

/// Takes an empty block: one from the free list, or one more at the end.
fn new_block(f: &mut dyn Blocks) -> Result<u64> {
    let header = f.get(0)?;
    let total = u64::from(le32(&header, QI_BLOCKS));
    let free = u64::from(le32(&header, QI_FREE_BLOCK));
    let n = if free != 0 {
        let next = le32(&f.get(free)?, 0);
        // Checked before the head moves: the header and the root (blocks 0
        // and 1) are never free, and nothing past the end is.
        if free < 2 || free >= total || u64::from(next) >= total {
            return Err(bad());
        }
        change(f, 0, |h| put32(h, QI_FREE_BLOCK, next))?;
        free
    } else {
        f.append(total)?;
        let count = u32::try_from(total + 1).map_err(|_| bad())?;
        change(f, 0, |h| put32(h, QI_BLOCKS, count))?;
        total
    };
    change(f, n, |b| b.fill(0))?;
    Ok(n)
}

/// The block holding the record of `id`, making an empty record when the
/// owner has none yet.
fn leaf(f: &mut dyn Blocks, id: u32) -> Result<u64> {
    let mut n = 1u64; // root of the tree
    for shift in [24, 16, 8, 0] {
        let slot = ((id >> shift) & 0xFF) as usize * 4;
        let mut next = u64::from(le32(&f.get(n)?, slot));
        if next == 0 {
            next = if shift == 0 { new_record(f, id)? } else { new_block(f)? };
            let at = next as u32;
            change(f, n, |b| put32(b, slot, at))?;
        }
        n = next;
    }
    Ok(n)
}

/// Reserves a record for `id` in a block with room.
fn new_record(f: &mut dyn Blocks, id: u32) -> Result<u64> {
    let mut n = u64::from(le32(&f.get(0)?, QI_FREE_ENTRY));
    if n == 0 {
        n = new_block(f)?;
        let at = n as u32;
        change(f, 0, |h| put32(h, QI_FREE_ENTRY, at))?;
    }
    let mut block = f.get(n)?;
    let slot = (0..PER_BLOCK)
        .map(|i| 16 + i * ENTRY)
        .find(|&p| block[p..p + ENTRY].iter().all(|&b| b == 0))
        .ok_or_else(bad)?;
    put32(&mut block, slot, id);
    put32(&mut block, slot + 64, 1); // itime: the record is in use
    let used = le16(&block, 8).checked_add(1).ok_or_else(bad)?;
    block[8..10].copy_from_slice(&used.to_le_bytes());
    let mut leaves_list = None;
    if usize::from(used) >= PER_BLOCK {
        leaves_list = Some(le32(&block, 0));
        block[..8].fill(0);
    }
    f.put(n, &block)?;
    if let Some(next) = leaves_list {
        change(f, 0, |h| put32(h, QI_FREE_ENTRY, next))?;
        if next != 0 {
            change(f, u64::from(next), |b| put32(b, 4, 0))?;
        }
    }
    Ok(n)
}

/// Adds `bytes` and `inodes` to what `id` uses. The grace timers follow the
/// usage as the kernel does: crossing a soft limit starts the timer (`now` +
/// the grace time of the file), being back at or under it clears it. Hard
/// limits are not enforced: the writer is the volume's owner (the kernel lets
/// that user through).
pub(crate) fn update(f: &mut dyn Blocks, id: u32, bytes: i64, inodes: i64, now: u64) -> Result<()> {
    let n = leaf(f, id)?;
    let header = f.get(0)?;
    let (bgrace, igrace) = (le32(&header, 8), le32(&header, 12));
    let mut block = f.get(n)?;
    let found = (0..PER_BLOCK)
        .map(|i| 16 + i * ENTRY)
        .find(|&p| le32(&block, p) == id && block[p..p + ENTRY].iter().any(|&b| b != 0))
        .ok_or_else(bad)?;
    // curinodes at 24, curspace at 48
    for (field, by) in [(found + 24, inodes), (found + 48, bytes)] {
        let updated = le64(&block, field).saturating_add_signed(by);
        put64(&mut block, field, updated);
    }
    // (soft limit in bytes, usage, timer at, grace)
    for (soft, used, timer, grace) in [
        (le64(&block, found + 40).saturating_mul(QBLK as u64), le64(&block, found + 48), found + 56, bgrace),
        (le64(&block, found + 16), le64(&block, found + 24), found + 64, igrace),
    ] {
        let held = le64(&block, timer);
        // 1 is the mark of a record in use, not a time
        let want = if soft != 0 && used > soft {
            if held > 1 { held } else { now + u64::from(grace) }
        } else {
            0
        };
        if want != held && !(want == 0 && held <= 1) {
            put64(&mut block, timer, want);
        }
    }
    // An all-zero record would read as free.
    if block[found..found + ENTRY].iter().all(|&b| b == 0) {
        put32(&mut block, found + 64, 1); // itime
    }
    f.put(n, &block)
}
