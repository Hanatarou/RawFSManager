//! What a redundant array records before it is written, so that a write cut
//! short is found again: the bits of the write-intent bitmap over the region
//! being written and, in every superblock, "not in sync". Linux then
//! compares the copies (or the parity) of those regions when it next starts
//! the array, the whole array when it keeps no bitmap. Both records are
//! taken back once the data is on the medium.

use crate::disk::{DiskSource, le32, le64, read_exact_at, write_all_at};
use crate::sync_util::unpoisoned;
use crate::vdev_md::{BITMAP_HEADER, BITMAP_MAGIC, SB_BYTES, v090_csum, v1_csum};
use crate::ranges::Ranges;
use std::io;
use std::sync::Mutex;

/// The kind and place of a superblock in its source.
pub(crate) enum Stamp {
    /// An md 1.x superblock at byte `at`.
    Md1 { at: u64 },
    /// An md 0.90 superblock at byte `at`.
    Md090 { at: u64, big_endian: bool },
    /// The dm-raid superblock at the start of an `_rmeta_` volume.
    Dm,
}

/// The bits of one write-intent bitmap.
struct Bits {
    /// Where the bits start in the source.
    at: u64,
    /// Bytes each bit covers.
    chunk: u64,
    count: u64,
}

/// The records of one device of the array.
pub(crate) struct Record {
    stamp: Stamp,
    bits: Option<Bits>,
}

impl Record {
    /// The records of a device whose bitmap (if it keeps one) has its header
    /// at byte `bitmap` of the source.
    pub(crate) fn new(src: &dyn DiskSource, stamp: Stamp, bitmap: Option<u64>) -> io::Result<Record> {
        let mut bits = None;
        if let Some(at) = bitmap {
            let mut head = [0u8; BITMAP_HEADER as usize];
            read_exact_at(src, at, &mut head)?;
            let chunk = u64::from(le32(&head, 52));
            if le32(&head, 0) == BITMAP_MAGIC && chunk >= 512 {
                let count = le64(&head, 40).div_ceil(chunk / 512);
                bits = Some(Bits { at: at + BITMAP_HEADER, chunk, count });
            }
        }
        Ok(Record { stamp, bits })
    }

    /// Writes "in sync" or "not in sync" in the superblock.
    fn stamp(&self, src: &dyn DiskSource, clean: bool) -> io::Result<()> {
        // The place in the array up to which it is in sync.
        let synced = if clean { u64::MAX } else { 0 };
        match self.stamp {
            Stamp::Dm => write_all_at(src, 40, &synced.to_le_bytes()),
            Stamp::Md1 { at } => {
                let mut sb = vec![0u8; SB_BYTES];
                read_exact_at(src, at, &mut sb[..512])?;
                let max_dev = le32(&sb, 220) as usize;
                let len = (256 + max_dev * 2).next_multiple_of(512);
                if len > sb.len() {
                    return Err(io::Error::other("the superblock of the array is damaged"));
                }
                if len > 512 {
                    read_exact_at(src, at + 512, &mut sb[512..len])?;
                }
                sb[208..216].copy_from_slice(&synced.to_le_bytes());
                let csum = v1_csum(&sb, max_dev);
                sb[216..220].copy_from_slice(&csum.to_le_bytes());
                write_all_at(src, at, &sb[..len])
            }
            Stamp::Md090 { at, big_endian } => {
                let mut sb = vec![0u8; SB_BYTES];
                read_exact_at(src, at, &mut sb)?;
                let word = |v: u32| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
                let raw = [sb[132], sb[133], sb[134], sb[135]];
                let state = if big_endian { u32::from_be_bytes(raw) } else { u32::from_le_bytes(raw) };
                let state = if clean { state | 1 } else { state & !1 };
                sb[132..136].copy_from_slice(&word(state));
                // recovery_cp
                sb[172..176].copy_from_slice(&word(if clean { u32::MAX } else { 0 }));
                let csum = v090_csum(&sb, big_endian);
                sb[152..156].copy_from_slice(&word(csum));
                write_all_at(src, at, &sb)
            }
        }
    }

    /// Sets or clears the bits of the regions `regions`, numbered in pieces of
    /// this bitmap. The bytes of the bitmap are read and written in pieces, not
    /// one per bit.
    fn mark(&self, src: &dyn DiskSource, regions: &[(u64, u64)], set: bool) -> io::Result<()> {
        const PIECE: u64 = 4096;
        let Some(b) = &self.bits else { return Ok(()) };
        for &(from, to) in regions {
            let to = to.min(b.count);
            let mut n = from;
            while n < to {
                let first = n / 8;
                let upto = to.min((first + PIECE) * 8);
                let mut bytes = vec![0u8; (upto.div_ceil(8) - first) as usize];
                read_exact_at(src, b.at + first, &mut bytes)?;
                while n < upto {
                    let byte = &mut bytes[(n / 8 - first) as usize];
                    if set {
                        *byte |= 1 << (n % 8);
                    } else {
                        *byte &= !(1 << (n % 8));
                    }
                    n += 1;
                }
                write_all_at(src, b.at + first, &bytes)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    /// The superblocks say "not in sync".
    stamped: bool,
    /// The bitmap regions marked.
    marked: Ranges,
    /// A write failed: the records stay until Linux has compared the copies.
    failed: bool,
}

/// The records of an array, one per device, in the order of the sources
/// given to each call.
pub(crate) struct Intent {
    records: Vec<Record>,
    state: Mutex<State>,
}

impl Intent {
    pub(crate) fn new(records: Vec<Record>) -> Intent {
        Intent { records, state: Mutex::new(State::default()) }
    }

    /// Records, and puts on the medium, that the bytes `from..to` (as the
    /// bitmap counts them) are about to be written.
    pub(crate) fn begin(&self, srcs: &[&dyn DiskSource], from: u64, to: u64) -> io::Result<()> {
        let mut st = unpoisoned(&self.state);
        // All devices keep the same bitmap chunk: a region marked by another
        // device's size would not be the one being written.
        let mut chunks = self.records.iter().filter_map(|r| r.bits.as_ref()).map(|b| b.chunk);
        let chunk = chunks.next();
        if chunks.any(|c| Some(c) != chunk) {
            return Err(io::Error::other("the devices of this array disagree on their bitmap; it is not written"));
        }
        let (first_region, end_region) = match chunk {
            Some(c) if from < to => (from / c, (to - 1) / c + 1),
            _ => (0, 0),
        };
        let mut marked = st.marked.clone();
        let new = marked.take_new(first_region, end_region);
        if st.stamped && new.is_empty() {
            return Ok(());
        }
        let first = !st.stamped;
        for (r, s) in self.records.iter().zip(srcs) {
            // Nothing is noted as recorded until every device has it: the next
            // write does it again after a failure (a mark left set does no harm).
            r.mark(*s, &new, true)?;
            if first {
                r.stamp(*s, false)?;
            }
            s.flush()?;
        }
        st.stamped = true;
        st.marked = marked;
        Ok(())
    }

    /// A write failed part way.
    pub(crate) fn fail(&self) {
        unpoisoned(&self.state).failed = true;
    }

    /// Takes the records back. The data must already be on the medium.
    pub(crate) fn end(&self, srcs: &[&dyn DiskSource]) -> io::Result<()> {
        let mut st = unpoisoned(&self.state);
        if !st.stamped || st.failed {
            return Ok(());
        }
        for (r, s) in self.records.iter().zip(srcs) {
            r.stamp(*s, true)?;
            s.flush()?;
        }
        // Only now: a bit left set does no harm, one lost too soon would.
        let marked: Vec<(u64, u64)> = st.marked.0.iter().map(|(&a, &b)| (a, b)).collect();
        for (r, s) in self.records.iter().zip(srcs) {
            r.mark(*s, &marked, false)?;
            s.flush()?;
        }
        st.stamped = false;
        st.marked = Ranges::default();
        Ok(())
    }
}
