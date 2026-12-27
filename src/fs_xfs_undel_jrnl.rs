//! The log as a source of older copies: every record of the ring that still
//! verifies (checksum on V5, cycle numbers on V4) is read, whatever its age,
//! and the committed transactions in it give older copies of inodes (core,
//! extent list or block map root) and names that were in directory blocks.
//! Nothing is replayed.

use crate::disk::lax::{be16, be32, le16, le32, le64};
use std::collections::{HashMap, HashSet};

use super::dir::{self, Entry};
use crate::fs_core::Result;
use crate::fs_xfs::Vol;
use crate::fs_xfs::inode::{DINODE_MAGIC, FMT_LOCAL, Inode};
use crate::fs_xfs::log::{BB, HEADER_MAGIC, LI_BUF, LogGeo, TrAsm, next_cycle, parse_rec_hdr};
use crate::fs_xfs::recover::{LI_INODE, Tr, apply_logged_inode, logged_ranges, split_items};
use crate::undel_core::Step;

const ILOG_DFORK: u32 = 0x002 | 0x004 | 0x008;
/// Most bytes of logged buffer pieces looked through for names.
const MAX_BUF_BYTES: u64 = 1 << 30;
/// Most bytes of logged block map tree blocks kept.
const MAX_BMBT_BYTES: u64 = 256 << 20;
/// Basic blocks read at a time.
const WINDOW: u64 = 256;

/// A logged inode, as a disk inode.
pub(super) struct LogInode {
    pub lsn: u64,
    pub inode: Inode,
}

/// What the log said about one inode: the newest copy that held content, the
/// newest that carried the data fork with extents, the newest at all.
#[derive(Default)]
pub(super) struct Copies {
    pub core: Option<LogInode>,
    pub fork: Option<LogInode>,
    pub last: Option<LogInode>,
}

/// What the log held.
#[derive(Default)]
pub(super) struct Found {
    /// Transactions that were whole.
    pub transactions: u32,
    pub inodes: HashMap<u64, Copies>,
    /// Names seen in logged directory blocks and short-form directories.
    pub names: Vec<Entry>,
    /// Block map tree blocks as the log last had them, by byte offset.
    pub bmbt: HashMap<u64, Vec<u8>>,
    bmbt_bytes: u64,
}

fn newer(old: &Option<LogInode>, lsn: u64) -> bool {
    old.as_ref().is_none_or(|o| o.lsn <= lsn)
}

/// Whether every data block of the record at `blk` carries the cycle number
/// the record says (the cycle after it for the blocks past the end of the
/// ring): the only check a log without checksums allows.
fn cycles_ok(vol: &Vol, geo: &LogGeo, blk: u64, hblks: u64, len: usize, cycle: u32) -> Result<bool> {
    let n = (len as u64).div_ceil(BB);
    let data = vol.log_read(geo, blk + hblks, n)?;
    for i in 0..n {
        let want = if (blk + hblks + i) % geo.bbs < (blk + hblks) % geo.bbs { next_cycle(cycle) } else { cycle };
        if be32(&data, (i * BB) as usize) != want {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reads every record of the ring that verifies and extracts what is
/// useful. `None` when the caller cancelled.
pub(super) fn collect(vol: &Vol, geo: &LogGeo, step: &mut dyn FnMut(Step) -> bool) -> Result<Option<Found>> {
    let mut recs: Vec<(u64, u64)> = Vec::new();
    let mut b = 0u64;
    // Records read while checking are kept for the assembly, up to a budget
    // (a log may be 2 GiB); the others are read again.
    let mut kept = HashMap::new();
    let mut room = 256usize << 20;
    while b < geo.bbs {
        let n = WINDOW.min(geo.bbs - b);
        let win = vol.log_read(geo, b, n)?;
        let mut i = 0u64;
        while i < n {
            let at = (i * BB) as usize;
            let blk = b + i;
            i += 1;
            if be32(&win, at) != HEADER_MAGIC || win.len() < at + 512 {
                continue;
            }
            let Some(h) = parse_rec_hdr(&win[at..at + 512]) else { continue };
            if h.lsn & 0xFFFF_FFFF != blk {
                continue;
            }
            let Ok(record) = vol.read_record(geo, blk) else { continue };
            if vol.sb.crc() || cycles_ok(vol, geo, blk, h.hblks, h.len, h.cycle)? {
                recs.push((h.lsn, blk));
                if let Some(left) = room.checked_sub(record.1.len()) {
                    room = left;
                    kept.insert(blk, record);
                }
            }
        }
        b += n;
        if !step(Step::Done(n * BB)) {
            return Ok(None);
        }
    }
    recs.sort_unstable();
    let mut asm = TrAsm::default();
    for &(_, blk) in &recs {
        // Records were read whole a moment ago.
        if let Some(record) = kept.remove(&blk).map(Ok).or_else(|| Some(vol.read_record(geo, blk)))
            && let Ok((h, d)) = record
        {
            asm.feed(&h, &d)?;
        }
    }
    let mut found = Found {
        transactions: asm.done.len() as u32,
        ..Found::default()
    };
    let mut budget = MAX_BUF_BYTES;
    let mut seen: HashSet<(u64, u64, Vec<u8>)> = HashSet::new();
    for t in &asm.done {
        if let Ok(items) = split_items(t) {
            for it in &items {
                match it.typ {
                    LI_INODE => note_inode(vol, t, it, &mut found, &mut seen),
                    LI_BUF => note_buf(vol, it, &mut found, &mut budget),
                    _ => {}
                }
            }
        }
    }
    Ok(Some(found))
}

fn note_inode(
    vol: &Vol,
    t: &Tr,
    it: &crate::fs_xfs::recover::Item,
    found: &mut Found,
    seen: &mut HashSet<(u64, u64, Vec<u8>)>,
) {
    let sb = &vol.sb;
    if it.f.len() != 56 || it.regions.is_empty() {
        return;
    }
    let ino = le64(&it.f, 16);
    if !sb.ino_valid(ino) {
        return;
    }
    let mut raw = vec![0u8; usize::from(sb.inodesize)];
    if apply_logged_inode(sb, it, &mut raw, t.lsn).ok() != Some(true) || be16(&raw, 0) != DINODE_MAGIC {
        return;
    }
    let Ok(inode) = Inode::parse(sb, ino, raw) else { return };
    let mode = inode.mode();
    if mode == 0 || !(inode.is_reg() || inode.is_dir()) {
        return;
    }
    let fields = le32(&it.f, 4);
    if inode.is_dir() && inode.format() == FMT_LOCAL && fields & 0x002 != 0 {
        // A short-form folder as it was: every name in it was live then.
        for e in dir::shortform_names(sb, &inode, dir::W_LOGGED) {
            if seen.insert((ino, e.ino, e.name.clone())) {
                found.names.push(e);
            }
        }
    }
    let content = inode.size() > 0 || inode.nextents() > 0;
    let slot = found.inodes.entry(ino).or_default();
    let mk = |inode: &Inode| LogInode {
        lsn: t.lsn,
        inode: inode.clone(),
    };
    if newer(&slot.last, t.lsn) {
        slot.last = Some(mk(&inode));
    }
    if content && newer(&slot.core, t.lsn) {
        slot.core = Some(mk(&inode));
    }
    if fields & ILOG_DFORK != 0 && inode.nextents() > 0 && newer(&slot.fork, t.lsn) {
        slot.fork = Some(mk(&inode));
    }
}

fn note_buf(vol: &Vol, it: &crate::fs_xfs::recover::Item, found: &mut Found, budget: &mut u64) {
    let f = &it.f;
    if f.len() < 20 || *budget == 0 {
        return;
    }
    let flags = le16(f, 4);
    // Cancelled buffers and inode buffers hold no names.
    if flags & (crate::fs_xfs::log::BLF_CANCEL | 1) != 0 {
        return;
    }
    let blkno = le64(f, 8);
    let len = usize::from(le16(f, 6)) * 512;
    let sb = &vol.sb;
    if len == 0 || len > sb.dirblksize() || blkno.checked_mul(512).and_then(|o| o.checked_add(len as u64)).is_none_or(|end| end > sb.fs_bytes()) {
        return;
    }
    let Ok(ranges) = logged_ranges(it, len) else { return };
    note_bmbt(vol, blkno * 512, len, &ranges, found);
    // The directory: the logged header, or the block as it is now.
    let mut parent = ranges
        .iter()
        .find(|(s, d)| *s == 0 && d.len() >= 48)
        .map_or(0, |(_, d)| dir::block_owner(sb, d));
    if parent == 0
        && sb.crc()
        && let Ok(cur) = vol.read_vec(blkno * 512, 64)
    {
        parent = dir::block_owner(sb, &cur);
    }
    for (start, data) in ranges {
        *budget = budget.saturating_sub(data.len() as u64);
        dir::scan_buf(sb, data, start, parent, dir::W_LOGGED, &mut found.names);
    }
}

/// Keeps the image of a block map tree block as far as the log has it (the
/// logged ranges: the header and the used records): the first item that
/// holds the header starts a copy, later ones patch it. What the log did not
/// carry reads as zeros, which the block count of the inode then exposes.
fn note_bmbt(vol: &Vol, byte: u64, len: usize, ranges: &[(usize, &[u8])], found: &mut Found) {
    let sb = &vol.sb;
    if len != sb.bs() || found.bmbt_bytes > MAX_BMBT_BYTES {
        return;
    }
    let magic = if sb.crc() { 0x424D_4133 } else { 0x424D_4150 };
    let first = ranges.iter().find(|(s, d)| *s == 0 && d.len() >= 4);
    if let Some(img) = found.bmbt.get_mut(&byte) {
        for (s, d) in ranges {
            img[*s..*s + d.len()].copy_from_slice(d);
        }
        return;
    }
    if first.is_some_and(|(_, d)| be32(d, 0) == magic) {
        let mut img = vec![0u8; len];
        for (s, d) in ranges {
            img[*s..*s + d.len()].copy_from_slice(d);
        }
        found.bmbt_bytes += len as u64;
        found.bmbt.insert(byte, img);
    }
}
