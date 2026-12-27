//! Where the fields of an on-disk inode item are.

/// Length of an inode item.
pub(super) const LEN: usize = 160;

/// Byte offsets of the fields (little endian).
pub(super) const GENERATION: usize = 0;
pub(super) const TRANSID: usize = 8;
pub(super) const SIZE: usize = 16;
pub(super) const NBYTES: usize = 24;
pub(super) const NLINK: usize = 40;
pub(super) const UID: usize = 44;
pub(super) const GID: usize = 48;
pub(super) const MODE: usize = 52;
pub(super) const FLAGS: usize = 64;
pub(super) const CTIME: usize = 124;

/// Writes a 32-bit field.
pub(super) fn set32(d: &mut [u8], at: usize, v: u32) {
    d[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Writes a 64-bit field.
pub(super) fn set64(d: &mut [u8], at: usize, v: u64) {
    d[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
