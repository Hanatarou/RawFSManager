//! Little-endian decoding/encoding utilities and checksums.

pub(crate) use crate::disk::{le16, le32, le64};





pub(crate) use crate::disk::{put_le16 as put16, put_le32 as put32};

pub(crate) fn align4(n: usize) -> usize {
    (n + 3) & !3
}


/// CRC-16 with polynomial 0xA001 (the variant used by ext4 for the GDT csum).
pub(crate) fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// Raw CRC-32C, chainable without a final inversion: what e2fsprogs and the
/// kernel use for the metadata checksums (`crc32c_le(state, data)`). The
/// usual initial state is 0xFFFF_FFFF (or the filesystem seed).
pub use crate::crc32c::raw as crc32c_raw;

/// The checksum state of the metadata that belongs to one inode: the volume's
/// seed, then the inode number and its generation.
pub fn inode_seed(seed: u32, inode: u32, generation: u32) -> u32 {
    crc32c_raw(crc32c_raw(seed, &inode.to_le_bytes()), &generation.to_le_bytes())
}

