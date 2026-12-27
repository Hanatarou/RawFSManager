//! Apple partition map (APM): the table of old Macs and of disk images made
//! with the `SPUD` layout. Entries are big endian, one per block from block 1.

use crate::disk::nul_text;
use crate::disk::be32;
use super::{probe_fs_in, DiskSource, Partition};

/// Most entries read: the map says how many, a damaged one must not loop on.
const MAX_ENTRIES: u32 = 128;
/// Entries are blocks of this size (the driver descriptor says, 512 is what
/// disk images use).
const BLOCK: u64 = 512;

/// The partitions of an Apple partition map at the start of `src`, or None
/// when there is none.
pub(super) fn scan_apm(src: &dyn DiskSource) -> Option<Vec<Partition>> {
    let mut first = [0u8; BLOCK as usize];
    src.read_at(BLOCK, &mut first).ok()?;
    if &first[..2] != b"PM" {
        return None;
    }
    let count = be32(&first, 4).min(MAX_ENTRIES);
    let mut out = Vec::new();
    for i in 0..u64::from(count) {
        let mut e = [0u8; BLOCK as usize];
        if src.read_at(BLOCK * (1 + i), &mut e).ok()? < e.len() || &e[..2] != b"PM" {
            break;
        }
        let kind = nul_text(&e[48..80]);
        let (start, blocks) = (u64::from(be32(&e, 8)), u64::from(be32(&e, 12)));
        // The map itself and free space are not volumes.
        if blocks == 0 || kind == "Apple_partition_map" || kind == "Apple_Free" {
            continue;
        }
        let (start_offset, size_bytes) = (start * BLOCK, blocks * BLOCK);
        out.push(Partition {
            index: out.len() + 1,
            kind: "APM",
            start_offset,
            size_bytes,
            type_name: kind,
            name: nul_text(&e[16..48]),
            fs_guess: probe_fs_in(src, start_offset, Some(size_bytes)),
        });
    }
    Some(out)
}
