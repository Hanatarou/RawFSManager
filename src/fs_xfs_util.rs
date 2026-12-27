//! Byte helpers and CRC-32C for the XFS engine.
//!
//! XFS metadata is big-endian. The log item format structures are in the
//! byte order of the machine that wrote the log (little-endian here, as the
//! record header's `h_fmt` says), so both orders are needed.

use crate::disk::le32;

pub use crate::fs_core::{now, uuid_text};

pub use crate::disk::{put_be16 as put16, put_be32 as put32, put_be64 as put64};

/// Bounds-checked big-endian reads for parsing untrusted structures.
pub fn get16(d: &[u8], at: usize) -> Option<u16> {
    d.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]))
}

pub fn get32(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4)
        .map(|b| u32::from_be_bytes(b.try_into().expect("4 bytes")))
}

pub fn get64(d: &[u8], at: usize) -> Option<u64> {
    d.get(at..at + 8)
        .map(|b| u64::from_be_bytes(b.try_into().expect("8 bytes")))
}

/// Raw CRC-32C state update (no inversion at either end).
pub use crate::crc32c::raw as crc32c_update;

/// The XFS metadata checksum of `d` with the 4-byte field at `crc_at`
/// counted as zero: CRC-32C seeded with all ones, inverted at the end.
pub fn xfs_crc(d: &[u8], crc_at: usize) -> u32 {
    let mut crc = crc32c_update(0xFFFF_FFFF, &d[..crc_at]);
    crc = crc32c_update(crc, &[0u8; 4]);
    crc = crc32c_update(crc, &d[crc_at + 4..]);
    !crc
}

/// Whether the little-endian CRC stored at `crc_at` matches the content.
pub fn crc_ok(d: &[u8], crc_at: usize) -> bool {
    d.len() >= crc_at + 4 && le32(d, crc_at) == xfs_crc(d, crc_at)
}

/// Stores the checksum of `d` (stored little-endian, as XFS does).
pub fn set_crc(d: &mut [u8], crc_at: usize) {
    let c = xfs_crc(d, crc_at);
    d[crc_at..crc_at + 4].copy_from_slice(&c.to_le_bytes());
}

/// The directory and attribute name hash (`xfs_da_hashname`).
pub fn da_hash(name: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    let mut n = name;
    while n.len() >= 4 {
        hash = (u32::from(n[0]) << 21)
            ^ (u32::from(n[1]) << 14)
            ^ (u32::from(n[2]) << 7)
            ^ u32::from(n[3])
            ^ hash.rotate_left(28);
        n = &n[4..];
    }
    match n.len() {
        3 => {
            (u32::from(n[0]) << 14)
                ^ (u32::from(n[1]) << 7)
                ^ u32::from(n[2])
                ^ hash.rotate_left(21)
        }
        2 => (u32::from(n[0]) << 7) ^ u32::from(n[1]) ^ hash.rotate_left(14),
        1 => u32::from(n[0]) ^ hash.rotate_left(7),
        _ => hash,
    }
}

/// Whether two directory names are the same name (ASCII-CI volumes ignore
/// the case of ASCII letters, as `xfs_ascii_ci_compname` does).
pub fn names_eq(ci: bool, a: &[u8], b: &[u8]) -> bool {
    if ci {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The case-folded variant used by ASCII-CI volumes.
pub fn da_hash_ci(name: &[u8]) -> u32 {
    let low: Vec<u8> = name.iter().map(|c| c.to_ascii_lowercase()).collect();
    da_hash(&low)
}



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_known_value() {
        assert_eq!(!crc32c_update(!0, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn hash_matches_reference_values() {
        // Computed by hand from the reference definition.
        assert_eq!(da_hash(b""), 0);
        assert_eq!(da_hash(b"a"), 0x61);
        assert_eq!(da_hash(b"ab"), (0x61 << 7) ^ 0x62);
    }
}
