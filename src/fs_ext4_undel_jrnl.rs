//! The journal as a source of older copies. A JBD2 log keeps, for a while,
//! every metadata block the last transactions wrote: inode table blocks (the
//! inode as it was before it was deleted and its extents zeroed), directory
//! blocks (the names that were there), bitmaps, indirect and extent blocks.
//! This reads the whole log area, also when the journal is clean (the blocks
//! of old transactions stay where they were until a newer one overwrites
//! them), and the fast commit area after it. Nothing is written.

use crate::disk::DiskSource;
use crate::fs_ext4::extents::decode_extent;
use crate::disk::lax::be32;
use std::collections::HashMap;

use crate::fs_core::Result;
use crate::fs_ext4::{Ext4Fs, journal_device_sb};
use crate::fs_ext4::journal::{
    DESCRIPTOR, INCOMPAT_CSUM_V2, INCOMPAT_CSUM_V3, INCOMPAT_FAST_COMMIT, MAGIC,
    LogBlock, SUPER_V1, SUPER_V2, TAG_DELETED, TAG_ESCAPE, fc_records, log_block, log_end, log_next, sb_seed, tag_places, unescape,
};
use crate::disk::lax::le32;
use crate::fs_ext4::util::crc32c_raw;

/// Journal blocks the scan looks at (the log of a volume is far smaller).
const MAX_LOG_BLOCKS: u64 = 1 << 22;
/// Tagged blocks kept in the index.
const MAX_SNAPS: u64 = 1 << 22;
/// Fast commit records kept.
const MAX_FC: usize = 1 << 20;

/// One copy of a block inside the log.
#[derive(Clone, Copy, Debug)]
pub(super) struct Snap {
    /// Transaction number that wrote it (later = newer, modulo 2^32).
    pub seq: u32,
    /// Journal block that holds the copy.
    at: u32,
    escaped: bool,
    /// The checksum kept in the tag (verified when the journal has them).
    csum: u32,
}

/// Orders sequence numbers the way the log does (wrapping).
pub(super) fn seq_cmp(a: u32, b: u32) -> std::cmp::Ordering {
    (a.wrapping_sub(b) as i32).cmp(&0)
}

/// What a fast commit record says about a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FcKind {
    Create,
    Link,
    Unlink,
}

#[derive(Clone, Debug)]
pub(super) struct FcName {
    pub parent: u32,
    pub ino: u32,
    pub name: Vec<u8>,
    pub kind: FcKind,
}

/// A range of a file's blocks from a fast commit (logical, physical, length,
/// uninitialized).
pub(super) type FcRange = (u64, u64, u64, bool);

/// What the fast commit area still says.
#[derive(Default)]
pub(super) struct Fc {
    /// The inodes it holds, in the order they were written.
    pub inodes: Vec<(u32, Vec<u8>)>,
    pub names: Vec<FcName>,
    pub ranges: HashMap<u32, Vec<FcRange>>,
}

pub(super) struct JIndex {
    /// Block of the journal device of every journal block.
    map: Vec<u64>,
    bs: u64,
    first: u32,
    /// End of the circular part (the fast commit area follows it).
    last: u32,
    maxlen: u32,
    incompat: u32,
    seed: u32,
    copies: HashMap<u64, Vec<Snap>>,
    /// Transactions found whole.
    pub transactions: u32,
    pub fc: Fc,
    /// Fast commit records read, of every kind.
    fc_records: usize,
    /// The caller asked to stop.
    pub cancelled: bool,
    /// The log lives in the volume (its blocks are volume blocks).
    internal: bool,
}

impl JIndex {
    fn csum(&self) -> bool {
        self.incompat & (INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3) != 0
    }

    fn next(&self, at: u32) -> u32 {
        log_next(at, self.first, self.last)
    }

    /// One journal block, as stored.
    fn block(&self, fs: &Ext4Fs, at: u32) -> Option<Vec<u8>> {
        let phys = *self.map.get(at as usize)?;
        let (src, base) = fs.jio();
        let mut data = vec![0u8; self.bs as usize];
        let n = src.read_at(base + phys.checked_mul(self.bs)?, &mut data).ok()?;
        (n == data.len()).then_some(data)
    }

    /// Reads the log of the volume. `None` when it has no journal or the
    /// journal cannot be read (the scan then goes on without it).
    /// `step` gets the bytes read since the last call and says whether to go on.
    pub(super) fn open(fs: &Ext4Fs, step: &mut dyn FnMut(u64) -> bool) -> Result<Option<JIndex>> {
        if !fs.sb.has_journal {
            return Ok(None);
        }
        let bs = fs.block_size;
        let mut map: Vec<u64> = Vec::new();
        let head_at: u64;
        if let Some((dev, jbase)) = &fs.jdev {
            // A journal device: ext superblock, then the journal's own.
            if !journal_device_sb(dev, *jbase).is_ok_and(|(_, size)| size == bs) {
                return Ok(None);
            }
            let start = if bs == 1024 { 2 } else { 1 };
            let mut head = vec![0u8; bs as usize];
            if !matches!(dev.read_at(jbase + start * bs, &mut head), Ok(n) if n == head.len()) {
                return Ok(None);
            }
            let maxlen = u64::from(be32(&head, 0x10));
            if maxlen == 0 || maxlen > MAX_LOG_BLOCKS {
                return Ok(None);
            }
            map.extend(0..maxlen);
            head_at = start;
        } else {
            if fs.sb.journal_inum == 0 {
                return Ok(None);
            }
            let Ok(inode) = fs.read_inode(fs.sb.journal_inum) else {
                return Ok(None);
            };
            let Ok(found) = fs.journal_map(&inode, MAX_LOG_BLOCKS) else {
                return Ok(None);
            };
            map = found;
            head_at = 0;
        }
        let mut idx = JIndex {
            map,
            bs,
            first: 0,
            last: 0,
            maxlen: 0,
            incompat: 0,
            seed: 0,
            copies: HashMap::new(),
            transactions: 0,
            fc: Fc::default(),
            fc_records: 0,
            cancelled: false,
            internal: fs.jdev.is_none(),
        };
        let Some(sb) = idx.block(fs, head_at as u32) else {
            return Ok(None);
        };
        let kind = be32(&sb, 4);
        if be32(&sb, 0) != MAGIC || (kind != SUPER_V1 && kind != SUPER_V2) || u64::from(be32(&sb, 0x0C)) != bs {
            return Ok(None);
        }
        idx.maxlen = be32(&sb, 0x10).min(idx.map.len() as u32);
        idx.first = be32(&sb, 0x14);
        if kind == SUPER_V2 {
            idx.incompat = be32(&sb, 0x28);
        }
        idx.seed = sb_seed(&sb);
        idx.last = log_end(&sb, idx.incompat, idx.maxlen);
        if idx.first == 0 || idx.first >= idx.last {
            return Ok(None);
        }
        idx.sweep(fs, step);
        if !idx.cancelled {
            idx.scan_fast_commits(fs);
        }
        Ok(Some(idx))
    }

    /// Looks at every block of the circular part for transactions.
    fn sweep(&mut self, fs: &Ext4Fs, step: &mut dyn FnMut(u64) -> bool) {
        let mut seen = vec![false; self.last as usize];
        let mut tags_kept = 0u64;
        let mut pos = self.first;
        let mut since = 0u64;
        while pos < self.last {
            since += 1;
            if since >= 256 {
                if !step(since * self.bs) {
                    self.cancelled = true;
                    return;
                }
                since = 0;
            }
            if seen[pos as usize] {
                pos += 1;
                continue;
            }
            if let Some(b) = self.block(fs, pos)
                && be32(&b, 0) == MAGIC && be32(&b, 4) == DESCRIPTOR && tags_kept < MAX_SNAPS {
                    tags_kept += self.transaction(fs, pos, &b, &mut seen);
                }
            pos += 1;
        }
        if since > 0 {
            step(since * self.bs);
        }
        let by_seq = |a: &Snap, b: &Snap| seq_cmp(a.seq, b.seq);
        for list in self.copies.values_mut() {
            list.sort_by(by_seq);
        }
    }

    /// Follows the transaction that starts at the descriptor at `start`; its
    /// blocks are indexed when it ends with a valid commit block. Returns the
    /// copies indexed.
    fn transaction(&mut self, fs: &Ext4Fs, start: u32, first: &[u8], seen: &mut [bool]) -> u64 {
        let seq = be32(first, 8);
        let mut cur = start;
        let mut descs: Vec<u32> = Vec::new();
        let mut tags: Vec<(u64, u32, u32, u32)> = Vec::new();
        let mut committed = false;
        let mut guard = 0u32;
        while guard <= self.last {
            guard += 1;
            let Some(d) = self.block(fs, cur) else { break };
            let seed = self.csum().then_some(self.seed);
            match log_block(&d, seq, seed, self.incompat) {
                Some(LogBlock::Descriptor(found)) => {
                    descs.push(cur);
                    // descriptors with no commit must not pile up without end
                    if tags.len() as u64 >= MAX_SNAPS {
                        break;
                    }
                    let (places, last) = tag_places(found, cur, |b| self.next(b));
                    tags.extend(places);
                    cur = self.next(last);
                }
                // revokes are ignored on purpose: an old copy is what is sought
                Some(LogBlock::Revoke { .. }) => cur = self.next(cur),
                Some(LogBlock::Commit { whole }) => {
                    committed = whole;
                    break;
                }
                None => break,
            }
        }
        if !committed {
            return 0;
        }
        for d in descs {
            if let Some(s) = seen.get_mut(d as usize) {
                *s = true;
            }
        }
        self.transactions += 1;
        let mut kept = 0;
        for (to, at, flags, csum) in tags {
            if flags & TAG_DELETED != 0 || to >= fs.sb.blocks_count {
                continue;
            }
            self.copies.entry(to).or_default().push(Snap {
                seq,
                at,
                escaped: flags & TAG_ESCAPE != 0,
                csum,
            });
            kept += 1;
        }
        kept
    }

    /// Whether the log is inside the volume.
    pub(super) fn internal(&self) -> bool {
        self.internal
    }

    /// The volume blocks of the log (for an internal journal).
    pub(super) fn log_blocks(&self) -> &[u64] {
        &self.map
    }

    /// The copies of a block, oldest first.
    pub(super) fn snaps(&self, target: u64) -> &[Snap] {
        self.copies.get(&target).map_or(&[], Vec::as_slice)
    }

    /// Every block that has copies, with them.
    pub(super) fn all(&self) -> impl Iterator<Item = (u64, &[Snap])> {
        self.copies.iter().map(|(k, v)| (*k, v.as_slice()))
    }

    /// The content of a copy; `None` when it cannot be read or its checksum
    /// says a newer transaction overwrote it.
    pub(super) fn read(&self, fs: &Ext4Fs, s: &Snap) -> Option<Vec<u8>> {
        let mut data = self.block(fs, s.at)?;
        if self.csum() {
            let c = crc32c_raw(crc32c_raw(self.seed, &s.seq.to_be_bytes()), &data);
            let ok = if self.incompat & INCOMPAT_CSUM_V3 != 0 {
                c == s.csum
            } else {
                (c & 0xFFFF) == s.csum
            };
            if !ok {
                return None;
            }
        }
        unescape(&mut data, s.escaped);
        Some(data)
    }

    /// Reads the fast commit area, leniently: every record that is well
    /// formed counts as evidence, whether or not its commit completed.
    fn scan_fast_commits(&mut self, fs: &Ext4Fs) {
        if self.incompat & INCOMPAT_FAST_COMMIT == 0 {
            return;
        }
        let mut at = self.last + 1;
        while at < self.maxlen {
            if let Some(data) = self.block(fs, at) {
                self.fc_block(&data);
            }
            at += 1;
            if self.fc_records > MAX_FC {
                break;
            }
        }
    }

    fn fc_block(&mut self, data: &[u8]) {
        for (tag, _, val) in fc_records(data).map_while(std::result::Result::ok) {
            self.fc_records += 1;
            match tag {
                1 => {
                    let ino = le32(val, 0);
                    let (eb, start, n, uninit) = decode_extent(val, 4);
                    if n > 0 {
                        self.fc.ranges.entry(ino).or_default().push((eb, start, n, uninit));
                    }
                }
                3..=5 => {
                    let kind = match tag {
                        3 => FcKind::Create,
                        4 => FcKind::Link,
                        _ => FcKind::Unlink,
                    };
                    self.fc.names.push(FcName {
                        parent: le32(val, 0),
                        ino: le32(val, 4),
                        name: val[8..].to_vec(),
                        kind,
                    });
                }
                6 => self.fc.inodes.push((le32(val, 0), val[4..].to_vec())),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_order_wraps() {
        assert_eq!(seq_cmp(5, 3), std::cmp::Ordering::Greater);
        assert_eq!(seq_cmp(1, u32::MAX), std::cmp::Ordering::Greater);
        assert_eq!(seq_cmp(7, 7), std::cmp::Ordering::Equal);
    }

    #[test]
    fn fast_commit_records_are_read_leniently() {
        let mut idx = JIndex {
            map: Vec::new(),
            bs: 1024,
            first: 1,
            last: 10,
            maxlen: 10,
            incompat: INCOMPAT_FAST_COMMIT,
            seed: 0,
            copies: HashMap::new(),
            transactions: 0,
            fc: Fc::default(),
            fc_records: 0,
            cancelled: false,
            internal: true,
        };
        let mut b = vec![0u8; 1024];
        // UNLINK: parent 2, inode 12, name "gone"
        b[0..2].copy_from_slice(&5u16.to_le_bytes());
        b[2..4].copy_from_slice(&12u16.to_le_bytes());
        b[4..8].copy_from_slice(&2u32.to_le_bytes());
        b[8..12].copy_from_slice(&12u32.to_le_bytes());
        b[12..16].copy_from_slice(b"gone");
        idx.fc_block(&b);
        assert_eq!(idx.fc.names.len(), 1);
        assert_eq!(idx.fc.names[0].ino, 12);
        assert_eq!(idx.fc.names[0].parent, 2);
        assert_eq!(idx.fc.names[0].name, b"gone");
        assert_eq!(idx.fc.names[0].kind, FcKind::Unlink);
    }
}
