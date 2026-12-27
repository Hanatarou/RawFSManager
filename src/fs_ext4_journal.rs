//! JBD2: replaying a journal left by an interrupted session, and writing each
//! operation of this program as one transaction.
//!
//! [`Staged`] sits between the engine and the volume. While an operation is
//! open, metadata writes stay in memory (reads see them); file content goes
//! straight to blocks that are still free. At the end the metadata is written
//! to the journal, committed, and only then copied to its place.

use crate::sync_util::unpoisoned;
use crate::disk::be32;
use std::collections::{BTreeMap, HashMap, HashSet, btree_map};
use std::io;
use std::sync::Mutex;

use crate::disk::DiskSource;
use crate::fs_core::{FsError, Result};
use crate::fs_ext4::util::{crc32c_raw, le32, put32};

pub(super) const MAGIC: u32 = 0xC03B_3998;
pub(super) const DESCRIPTOR: u32 = 1;
pub(super) const COMMIT: u32 = 2;
pub(super) const SUPER_V1: u32 = 3;
pub(super) const SUPER_V2: u32 = 4;
pub(super) const REVOKE: u32 = 5;

const COMPAT_CHECKSUM: u32 = 1;
const INCOMPAT_REVOKE: u32 = 1;
pub(super) const INCOMPAT_64BIT: u32 = 2;
const INCOMPAT_ASYNC_COMMIT: u32 = 4;
pub(super) const INCOMPAT_CSUM_V2: u32 = 8;
pub(super) const INCOMPAT_CSUM_V3: u32 = 0x10;
pub(super) const INCOMPAT_FAST_COMMIT: u32 = 0x20;

pub(super) const TAG_ESCAPE: u32 = 1;
const TAG_SAME_UUID: u32 = 2;
pub(super) const TAG_DELETED: u32 = 4;
const TAG_LAST: u32 = 8;

// The on-disk format shared by the replay here and the undelete scan.

/// Bytes of one tag of a descriptor block.
fn tag_size(incompat: u32) -> usize {
    if incompat & INCOMPAT_CSUM_V3 != 0 {
        return 16;
    }
    let mut size = 12;
    if incompat & INCOMPAT_CSUM_V2 != 0 {
        size += 2;
    }
    if incompat & INCOMPAT_64BIT == 0 {
        size -= 4;
    }
    size
}

/// (volume block, flags, checksum) of every tag of a descriptor block.
pub(super) fn descriptor_tags(data: &[u8], incompat: u32) -> Vec<(u64, u32, u32)> {
    let csum = incompat & (INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3) != 0;
    let end = data.len() - if csum { 4 } else { 0 };
    let size = tag_size(incompat);
    let v3 = incompat & INCOMPAT_CSUM_V3 != 0;
    let wide = incompat & INCOMPAT_64BIT != 0;
    let mut at = 12;
    let mut out = Vec::new();
    while at + size <= end {
        let (flags, sum) = if v3 {
            (be32(data, at + 4), be32(data, at + 12))
        } else {
            (
                u32::from(u16::from_be_bytes([data[at + 6], data[at + 7]])),
                u32::from(u16::from_be_bytes([data[at + 4], data[at + 5]])),
            )
        };
        let mut block = u64::from(be32(data, at));
        if wide {
            block |= u64::from(be32(data, at + 8)) << 32;
        }
        out.push((block, flags, sum));
        at += size;
        if flags & TAG_SAME_UUID == 0 {
            at += 16;
        }
        if flags & TAG_LAST != 0 {
            break;
        }
    }
    out
}

/// Whether the checksum at `at` covers the block.
pub(super) fn block_csum_ok(seed: u32, data: &[u8], at: usize) -> bool {
    // as if the four bytes of the checksum were zero
    let crc = crc32c_raw(crc32c_raw(seed, &data[..at]), &[0; 4]);
    crc32c_raw(crc, &data[at + 4..]) == be32(data, at)
}

/// One block of a transaction, as both the replay and the reader of old
/// copies walk the log.
pub(super) enum LogBlock {
    /// The tags of the data blocks that follow: target, flags, checksum.
    Descriptor(Vec<(u64, u32, u32)>),
    /// `whole`: the checksum of the block holds (or there is none).
    Commit { whole: bool },
    Revoke { whole: bool },
}

/// What the block `data` of transaction `sequence` is; `seed` is that of
/// the checksums, if the log has them. None where the transaction cannot go
/// on: another block, or a descriptor whose checksum does not hold.
pub(super) fn log_block(data: &[u8], sequence: u32, seed: Option<u32>, incompat: u32) -> Option<LogBlock> {
    if be32(data, 0) != MAGIC || be32(data, 8) != sequence {
        return None;
    }
    let holds = |at| seed.is_none_or(|seed| block_csum_ok(seed, data, at));
    match be32(data, 4) {
        DESCRIPTOR => holds(data.len() - 4).then(|| LogBlock::Descriptor(descriptor_tags(data, incompat))),
        COMMIT => Some(LogBlock::Commit { whole: holds(0x10) }),
        REVOKE => Some(LogBlock::Revoke { whole: holds(data.len() - 4) }),
        _ => None,
    }
}

// The tags of the fast commit records.
pub(super) const ADD_RANGE: u16 = 1;
pub(super) const DEL_RANGE: u16 = 2;
pub(super) const CREAT: u16 = 3;
pub(super) const LINK: u16 = 4;
pub(super) const UNLINK: u16 = 5;
pub(super) const INODE: u16 = 6;
const PAD: u16 = 7;
const TAIL: u16 = 8;
const HEAD: u16 = 9;

/// Whether a fast commit record of `tag` may have `len` value bytes
/// (CREAT, LINK and UNLINK carry parent, inode and a name of 1..=255 bytes).
pub(super) fn fc_len_ok(tag: u16, len: usize) -> bool {
    match tag {
        ADD_RANGE => len == 16,
        DEL_RANGE => len == 12,
        CREAT..=UNLINK => (9..=8 + 255).contains(&len),
        INODE => len >= 4 + 128,
        PAD => true,
        TAIL | HEAD => len >= 8,
        _ => false,
    }
}

/// The fast commit records of one journal block: (tag, offset of the record,
/// value). `Err` is a record that does not fit or has a wrong length; nothing
/// after it can be read.
pub(super) fn fc_records(data: &[u8]) -> impl Iterator<Item = std::result::Result<(u16, usize, &[u8]), ()>> {
    let mut cur = 0usize;
    std::iter::from_fn(move || {
        if cur + 4 > data.len() {
            return None;
        }
        let at = cur;
        let tag = u16::from_le_bytes([data[at], data[at + 1]]);
        let len = usize::from(u16::from_le_bytes([data[at + 2], data[at + 3]]));
        match data.get(at + 4..at + 4 + len) {
            Some(val) if fc_len_ok(tag, len) => {
                cur = at + 4 + len;
                Some(Ok((tag, at, val)))
            }
            _ => {
                cur = data.len();
                Some(Err(()))
            }
        }
    })
}

/// End of the circular part of a log of `maxlen` blocks: the fast commit
/// area, if the journal superblock `sb` has one, follows it.
pub(super) fn log_end(sb: &[u8], incompat: u32, maxlen: u32) -> u32 {
    if incompat & INCOMPAT_FAST_COMMIT == 0 {
        return maxlen;
    }
    let fc = be32(sb, 0x54);
    maxlen.saturating_sub(if fc == 0 { 256 } else { fc })
}

/// The log block after `at` in the circular part `first..end`.
pub(super) fn log_next(at: u32, first: u32, end: u32) -> u32 {
    if at + 1 >= end { first } else { at + 1 }
}

/// Where the copy of each tag of the descriptor at `at` is: the blocks that
/// follow it. Returns them with the block of the last one.
pub(super) fn tag_places(
    tags: Vec<(u64, u32, u32)>,
    mut at: u32,
    next: impl Fn(u32) -> u32,
) -> (Vec<(u64, u32, u32, u32)>, u32) {
    let places = tags
        .into_iter()
        .map(|(to, flags, csum)| {
            at = next(at);
            (to, at, flags, csum)
        })
        .collect();
    (places, at)
}

/// Gives a logged block back the magic number that was blanked in the log so
/// that it would not be taken for a journal record.
pub(super) fn unescape(data: &mut [u8], escaped: bool) {
    if escaped {
        set_be32(data, 0, MAGIC);
    }
}

/// The checksum seed of a journal: of its UUID.
pub(super) fn sb_seed(sb: &[u8]) -> u32 {
    crc32c_raw(0xFFFF_FFFF, &sb[0x30..0x40])
}

fn set_be32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Whole filesystem blocks held in memory, by block number.
type Blocks = BTreeMap<u64, Vec<u8>>;

/// A block of the log, by its byte position in the device that holds the log.
#[derive(Clone, Copy)]
pub struct Logged {
    at: u64,
    /// Its first word was taken out in the log (it looked like a log header).
    escaped: bool,
}

impl Logged {
    /// The contents the block has in the filesystem.
    pub fn read(self, log: &dyn DiskSource, block: u64) -> io::Result<Vec<u8>> {
        let mut data = vec![0u8; block as usize];
        if log.read_at(self.at, &mut data)? < data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "journal: short read"));
        }
        unescape(&mut data, self.escaped);
        Ok(data)
    }
}

/// A block recovered for a volume opened read-only: left in the log until it
/// is read (a large log would not fit in memory), or worked out in memory.
#[derive(Clone)]
pub enum Held {
    Logged(Logged),
    Data(Vec<u8>),
}

/// A data source with an overlay of filesystem blocks.
pub struct Staged {
    inner: Box<dyn DiskSource>,
    base: u64,
    block: u64,
    /// The blocks of the operation in progress (`None`: writes go through).
    open: Mutex<Option<Blocks>>,
    /// Blocks recovered from the journal of a volume opened read-only.
    recovered: Mutex<Recovered>,
}

#[derive(Default)]
struct Recovered {
    blocks: BTreeMap<u64, Held>,
    /// The journal device, when the log is not on the volume itself.
    log: Option<Box<dyn DiskSource>>,
}

/// What the journal superblock says of the log.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogState {
    Empty,
    /// Holds transactions to replay.
    Pending,
}

/// What the volume superblock says of its journal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    Clean,
    Needed,
}

impl Staged {
    pub fn new(inner: Box<dyn DiskSource>, base: u64, block: u64) -> Staged {
        Staged {
            inner,
            base,
            block,
            open: Mutex::new(None),
            recovered: Mutex::new(Recovered::default()),
        }
    }

    pub fn begin(&self) {
        *unpoisoned(&self.open) = Some(Blocks::new());
    }

    /// Ends the operation and hands back what it changed (`None` when no
    /// operation was open).
    pub fn take(&self) -> Option<Blocks> {
        unpoisoned(&self.open).take()
    }

    /// Shows `blocks` to every later read without writing them.
    pub fn show(&self, blocks: BTreeMap<u64, Held>, log: Option<Box<dyn DiskSource>>) {
        *unpoisoned(&self.recovered) = Recovered { blocks, log };
    }

    /// Writes to the volume at once, whatever is open: for file content. A
    /// block freed by this very operation may be written this way, so what is
    /// staged for it is dropped (the HFS+ writer instead never hands such a
    /// block out before its commit, and passes straight through).
    pub fn write_direct(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        // Before the volume there is something else's data.
        if offset < self.base {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a write before the start of the volume"));
        }
        if let Some(open) = unpoisoned(&self.open).as_mut() {
            let first = (offset - self.base) / self.block;
            let end = (offset - self.base + buf.len() as u64).div_ceil(self.block);
            let gone: Vec<u64> = open.range(first..end).map(|(k, _)| *k).collect();
            for key in gone {
                open.remove(&key);
            }
        }
        self.inner.write_at(offset, buf)
    }

    fn patch(&self, blocks: &Blocks, offset: u64, buf: &mut [u8]) {
        if blocks.is_empty() || offset < self.base {
            return;
        }
        let from = offset - self.base;
        let to = from + buf.len() as u64;
        for (&n, data) in blocks.range(from / self.block..to.div_ceil(self.block)) {
            crate::disk::lay_block(self.block, n, data, from, buf);
        }
    }

    /// The same with what was recovered from the journal.
    fn patch_recovered(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let rec = unpoisoned(&self.recovered);
        if rec.blocks.is_empty() || offset < self.base {
            return Ok(());
        }
        let from = offset - self.base;
        let to = from + buf.len() as u64;
        for (&n, held) in rec.blocks.range(from / self.block..to.div_ceil(self.block)) {
            match held {
                Held::Data(data) => crate::disk::lay_block(self.block, n, data, from, buf),
                Held::Logged(l) => {
                    let log = rec.log.as_deref().unwrap_or(&*self.inner);
                    crate::disk::lay_block(self.block, n, &l.read(log, self.block)?, from, buf);
                }
            }
        }
        Ok(())
    }
}

impl DiskSource for Staged {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        // Lock order, here and in `write_at`: `open`, then `recovered`.
        let open = unpoisoned(&self.open);
        self.patch_recovered(offset, &mut buf[..n])?;
        if let Some(open) = open.as_ref() {
            self.patch(open, offset, &mut buf[..n]);
        }
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut guard = unpoisoned(&self.open);
        let Some(open) = guard.as_mut() else {
            return self.inner.write_at(offset, buf);
        };
        if buf.is_empty() {
            return Ok(0);
        }
        let from = offset
            .checked_sub(self.base)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write before volume"))?;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = from + done as u64;
            let n = pos / self.block;
            let inside = (pos % self.block) as usize;
            let take = (buf.len() - done).min(self.block as usize - inside);
            if let btree_map::Entry::Vacant(slot) = open.entry(n) {
                let mut data = vec![0u8; self.block as usize];
                if take < data.len() {
                    let got = self.inner.read_at(self.base + n * self.block, &mut data)?;
                    if got < data.len() {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
                    }
                    // what the log recovered is what the volume holds
                    self.patch_recovered(self.base + n * self.block, &mut data)?;
                }
                slot.insert(data);
            }
            if let Some(data) = open.get_mut(&n) {
                data[inside..inside + take].copy_from_slice(&buf[done..done + take]);
            }
            done += take;
        }
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        // The metadata of an open operation is still in memory, and nothing
        // relies on a flush before it is committed (content written directly
        // is flushed by the commit).
        if unpoisoned(&self.open)
            .is_some()
        {
            return Ok(());
        }
        self.inner.flush()
    }

    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
}

/// The journal of a volume: its superblock and where its blocks are.
pub struct Journal {
    /// First 1024 bytes (the journal superblock).
    sb: Vec<u8>,
    /// Volume block of every journal block.
    map: Vec<u64>,
    block: u64,
    /// Journal block holding the superblock (0, or 1 on a journal device).
    sb_at: u32,
}

impl Journal {
    /// `map` holds the volume block of each journal block, `first` the
    /// content of journal block 0.
    pub fn parse(first: Vec<u8>, map: Vec<u64>, block: u64) -> Result<Journal> {
        let bad = |why: &str| FsError::Corrupt(format!("journal: {why}"));
        if first.len() < 1024 || be32(&first, 0) != MAGIC {
            return Err(bad("bad superblock"));
        }
        let kind = be32(&first, 4);
        if kind != SUPER_V1 && kind != SUPER_V2 {
            return Err(bad("bad superblock"));
        }
        let journal = Journal {
            sb: first,
            map,
            block,
            sb_at: 0,
        };
        let maxlen = journal.maxlen();
        if u64::from(be32(&journal.sb, 0x0C)) != block
            || journal.first() == 0
            || journal.first() >= maxlen
            || maxlen as usize > journal.map.len()
        {
            return Err(bad("inconsistent size"));
        }
        // Each journal block is a block of its own: what is replayed is then
        // no larger than the journal that is really there.
        let mut seen = HashSet::new();
        if !journal.map[..maxlen as usize].iter().all(|&b| seen.insert(b)) {
            return Err(bad("two journal blocks are the same block"));
        }
        let known = INCOMPAT_REVOKE
            | INCOMPAT_64BIT
            | INCOMPAT_ASYNC_COMMIT
            | INCOMPAT_CSUM_V2
            | INCOMPAT_CSUM_V3
            | INCOMPAT_FAST_COMMIT;
        if journal.incompat() & !known != 0 {
            return Err(FsError::Unsupported(
                "the journal uses features this version does not know".into(),
            ));
        }
        Ok(journal)
    }

    /// The superblock sits at journal block `n` (journal devices).
    /// It must lie inside the journal and before the log, which would
    /// otherwise be written over it.
    pub fn with_sb_at(mut self, n: u32) -> Result<Journal> {
        if n >= self.first() {
            return Err(FsError::Corrupt("journal: superblock inside the log".into()));
        }
        self.sb_at = n;
        Ok(self)
    }

    /// The volume block behind journal block `at`.
    fn phys(&self, at: u32) -> Result<u64> {
        self.map
            .get(at as usize)
            .copied()
            .ok_or_else(|| FsError::Corrupt("journal: block outside the journal".into()))
    }

    fn v2(&self) -> bool {
        be32(&self.sb, 4) == SUPER_V2
    }
    fn compat(&self) -> u32 {
        if self.v2() { be32(&self.sb, 0x24) } else { 0 }
    }
    fn incompat(&self) -> u32 {
        if self.v2() { be32(&self.sb, 0x28) } else { 0 }
    }
    fn maxlen(&self) -> u32 {
        be32(&self.sb, 0x10)
    }
    fn first(&self) -> u32 {
        be32(&self.sb, 0x14)
    }
    fn sequence(&self) -> u32 {
        be32(&self.sb, 0x18)
    }
    fn start(&self) -> u32 {
        be32(&self.sb, 0x1C)
    }
    /// Transactions are waiting to be applied.
    pub fn pending(&self) -> bool {
        self.start() != 0
    }
    fn csum(&self) -> bool {
        self.incompat() & (INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3) != 0
    }
    fn seed(&self) -> u32 {
        sb_seed(&self.sb)
    }
    /// End of the circular part (the fast commit area, if any, follows it).
    fn last(&self) -> u32 {
        log_end(&self.sb, self.incompat(), self.maxlen())
    }

    fn next(&self, at: u32) -> u32 {
        log_next(at, self.first(), self.last())
    }

    fn read(&self, src: &dyn DiskSource, base: u64, at: u32) -> Result<Vec<u8>> {
        let mut data = vec![0u8; self.block as usize];
        let phys = self.phys(at)?;
        if src.read_at(base + phys * self.block, &mut data)? < data.len() {
            return Err(FsError::Corrupt("journal: short read".into()));
        }
        Ok(data)
    }

    /// Reads the log and returns where the newest committed content of every
    /// block it carries is, and the sequence number for the next transaction.
    pub fn replay(&self, src: &dyn DiskSource, base: u64, limit: u64) -> Result<(BTreeMap<u64, Logged>, u32)> {
        struct Update {
            sequence: u32,
            to: u64,
            at: u32,
            flags: u32,
        }
        let mut updates: Vec<Update> = Vec::new();
        let mut revoked: HashMap<u64, u32> = HashMap::new();
        let mut at = self.start();
        let mut sequence = self.sequence();
        if at == 0 {
            return Ok((BTreeMap::new(), sequence));
        }
        if at < self.first() || at >= self.last() {
            return Err(FsError::Corrupt("journal: start outside the log".into()));
        }
        let mut now: Vec<Update> = Vec::new();
        let mut now_revoked: HashSet<u64> = HashSet::new();
        // every block a committed transaction has a copy of; revoking any
        // other block says nothing
        let mut logged: HashSet<u64> = HashSet::new();
        // The plain CRC32 of the old "checksum" feature is not verified.
        let mut steps = 0u32;
        while steps <= self.last() {
            let data = self.read(src, base, at)?;
            let seed = self.csum().then(|| self.seed());
            match log_block(&data, sequence, seed, self.incompat()) {
                Some(LogBlock::Descriptor(tags)) => {
                    let (places, last) = tag_places(tags, at, |b| self.next(b));
                    at = last;
                    for (to, place, flags, _) in places {
                        steps += 1;
                        now.push(Update {
                            sequence,
                            to,
                            at: place,
                            flags,
                        });
                    }
                }
                Some(LogBlock::Commit { whole: true }) => {
                    logged.extend(now.iter().map(|u| u.to));
                    updates.append(&mut now);
                    for block in now_revoked.drain() {
                        if logged.contains(&block) {
                            revoked.insert(block, sequence);
                        }
                    }
                    sequence = sequence.wrapping_add(1);
                }
                Some(LogBlock::Revoke { whole: true }) => self.read_revokes(&data, &mut now_revoked)?,
                _ => break,
            }
            at = self.next(at);
            steps += 1;
        }
        let mut blocks = BTreeMap::new();
        for u in updates {
            if u.flags & TAG_DELETED != 0 || revoked.get(&u.to).is_some_and(|&r| u.sequence <= r) {
                continue;
            }
            if u.to >= limit {
                return Err(FsError::Corrupt(
                    "journal: block outside the filesystem".into(),
                ));
            }
            let at = base + self.phys(u.at)? * self.block;
            blocks.insert(u.to, Logged { at, escaped: u.flags & TAG_ESCAPE != 0 });
        }
        Ok((blocks, sequence))
    }

    fn put(&self, src: &dyn DiskSource, base: u64, at: u32, data: &[u8]) -> Result<()> {
        let phys = self.phys(at)?;
        if src.write_at(base + phys * self.block, data)? < data.len() {
            return Err(FsError::Corrupt("journal: short write".into()));
        }
        Ok(())
    }

    fn header(&self, kind: u32, sequence: u32) -> Vec<u8> {
        let mut b = vec![0u8; self.block as usize];
        set_be32(&mut b, 0, MAGIC);
        set_be32(&mut b, 4, kind);
        set_be32(&mut b, 8, sequence);
        b
    }

    fn tags_per_block(&self) -> usize {
        let tail = if self.csum() { 4 } else { 0 };
        // The first tag of each block carries the journal's uuid.
        (self.block as usize - 12 - tail - 16) / tag_size(self.incompat())
    }

    /// Whether the log has any room at all (not so when its bounds are
    /// damaged).
    pub fn usable(&self) -> bool {
        self.last() > self.first()
    }

    /// Whether a transaction of `n` blocks fits.
    pub fn fits(&self, n: usize) -> bool {
        let descriptors = n.div_ceil(self.tags_per_block());
        // A damaged fast-commit size can put `last` before `first`.
        n + descriptors + 1 < self.last().saturating_sub(self.first()) as usize
    }

    /// Writes one committed transaction at the start of the (empty) log.
    /// The caller then marks it pending with [`Journal::set_log`].
    pub fn write_transaction(
        &self,
        src: &dyn DiskSource,
        base: u64,
        blocks: &Blocks,
    ) -> Result<()> {
        let sequence = self.sequence().max(1);
        let list: Vec<(&u64, &Vec<u8>)> = blocks.iter().collect();
        let v3 = self.incompat() & INCOMPAT_CSUM_V3 != 0;
        let wide = self.incompat() & INCOMPAT_64BIT != 0;
        let size = tag_size(self.incompat());
        let mut at = self.first();
        let mut old_style = !0u32; // the compat "checksum" feature
        for group in list.chunks(self.tags_per_block()) {
            let mut head = self.header(DESCRIPTOR, sequence);
            let mut copies = Vec::with_capacity(group.len());
            let mut p = 12;
            for (i, (to, data)) in group.iter().enumerate() {
                let mut copy = (*data).clone();
                let mut flags = if i > 0 { TAG_SAME_UUID } else { 0 };
                if be32(&copy, 0) == MAGIC {
                    copy[..4].fill(0);
                    flags |= TAG_ESCAPE;
                }
                if i + 1 == group.len() {
                    flags |= TAG_LAST;
                }
                let csum = crc32c_raw(crc32c_raw(self.seed(), &sequence.to_be_bytes()), &copy);
                set_be32(&mut head, p, **to as u32);
                if v3 {
                    set_be32(&mut head, p + 4, flags);
                    set_be32(&mut head, p + 8, (**to >> 32) as u32);
                    set_be32(&mut head, p + 12, csum);
                } else {
                    if self.csum() {
                        head[p + 4..p + 6].copy_from_slice(&(csum as u16).to_be_bytes());
                    }
                    head[p + 6..p + 8].copy_from_slice(&(flags as u16).to_be_bytes());
                    if wide {
                        set_be32(&mut head, p + 8, (**to >> 32) as u32);
                    }
                }
                p += size;
                if i == 0 {
                    head[p..p + 16].copy_from_slice(&self.sb[0x30..0x40]);
                    p += 16;
                }
                copies.push(copy);
            }
            if self.csum() {
                let end = head.len() - 4;
                let c = crc32c_raw(self.seed(), &head);
                set_be32(&mut head, end, c);
            }
            old_style = crc32_be(old_style, &head);
            self.put(src, base, at, &head)?;
            at = self.next(at);
            for copy in copies {
                old_style = crc32_be(old_style, &copy);
                self.put(src, base, at, &copy)?;
                at = self.next(at);
            }
        }
        src.flush()?;
        let mut commit = self.header(COMMIT, sequence);
        commit[48..56].copy_from_slice(&crate::fs_ext4::write::now_secs64().to_be_bytes());
        if self.csum() {
            let c = crc32c_raw(self.seed(), &commit);
            set_be32(&mut commit, 0x10, c);
        } else if self.compat() & COMPAT_CHECKSUM != 0 {
            commit[12] = 1; // CRC32
            commit[13] = 4;
            set_be32(&mut commit, 0x10, old_style);
        }
        self.put(src, base, at, &commit)?;
        src.flush()?;
        Ok(())
    }

    /// Updates the journal superblock: `pending` transaction at the start of
    /// the log, or an empty log expecting `sequence`.
    pub fn set_log(
        &mut self,
        src: &dyn DiskSource,
        base: u64,
        log: LogState,
        sequence: u32,
    ) -> Result<()> {
        let start = match log {
            LogState::Pending => self.first(),
            LogState::Empty => 0,
        };
        set_be32(&mut self.sb, 0x18, sequence.max(1));
        set_be32(&mut self.sb, 0x1C, start);
        if self.csum() {
            self.sb[0xFC..0x100].fill(0);
            let c = crc32c_raw(0xFFFF_FFFF, &self.sb[..1024]);
            set_be32(&mut self.sb, 0xFC, c);
        }
        let block0 = self.sb.clone();
        self.put(src, base, self.sb_at, &block0)?;
        src.flush()?;
        Ok(())
    }

    /// The fast commits that follow the log: records (tag, value) of every
    /// complete commit whose head names transaction `tid` and whose
    /// checksum holds, in order. The area starts after the circular part;
    /// each commit is HEAD ... TAIL, and anything after the last good TAIL
    /// is ignored (as the kernel's replay scan does).
    pub fn fast_commits(&self, src: &dyn DiskSource, base: u64, tid: u32) -> Vec<(u16, Vec<u8>)> {
        let mut out: Vec<(u16, Vec<u8>)> = Vec::new();
        if !self.has_fast_commit() || !self.pending() {
            return out;
        }
        let first = self.last() + 1;
        let end = self.maxlen().min(self.map.len() as u32);
        let mut pending: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut crc = 0u32;
        let mut at = first;
        'blocks: while at < end {
            let Ok(data) = self.read(src, base, at) else {
                break;
            };
            if at == first && u16::from_le_bytes([data[0], data[1]]) != HEAD {
                break;
            }
            for record in fc_records(&data) {
                let Ok((tag, cur, val)) = record else {
                    break 'blocks;
                };
                let (len, vat) = (val.len(), cur + 4);
                match tag {
                    TAIL => {
                        crc = crc32c_raw(crc, &data[cur..cur + 8]);
                        let t = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                        let c = u32::from_le_bytes([val[4], val[5], val[6], val[7]]);
                        if t != tid || c != crc {
                            break 'blocks;
                        }
                        out.append(&mut pending);
                        crc = 0;
                    }
                    HEAD => {
                        let features = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                        let t = u32::from_le_bytes([val[4], val[5], val[6], val[7]]);
                        if features != 0 || t != tid {
                            break 'blocks;
                        }
                        crc = crc32c_raw(crc, &data[cur..vat + len]);
                    }
                    PAD => crc = crc32c_raw(crc, &data[cur..vat + len]),
                    _ => {
                        // far more than any fast commit area holds
                        if pending.len() + out.len() >= MAX_FC_RECORDS {
                            break 'blocks;
                        }
                        crc = crc32c_raw(crc, &data[cur..vat + len]);
                        pending.push((tag, val.to_vec()));
                    }
                }
            }
            at += 1;
        }
        out
    }

    /// Adds the blocks a revoke block names to `set`.
    fn read_revokes(&self, data: &[u8], set: &mut HashSet<u64>) -> Result<()> {
        let used = (be32(data, 12) as usize).min(data.len());
        let wide = self.incompat() & INCOMPAT_64BIT != 0;
        let size = if wide { 8 } else { 4 };
        let mut p = 16;
        while p + size <= used {
            let mut block = u64::from(be32(data, p));
            if wide {
                block = block << 32 | u64::from(be32(data, p + 4));
            }
            // far past what one transaction can hold
            if set.len() >= 1 << 22 {
                return Err(FsError::Corrupt("journal: too many revoked blocks".into()));
            }
            set.insert(block);
            p += size;
        }
        Ok(())
    }

    pub fn has_fast_commit(&self) -> bool {
        self.incompat() & INCOMPAT_FAST_COMMIT != 0
    }

    /// Whether the journal can name volume block `n`.
    pub fn reaches(&self, n: u64) -> bool {
        n <= u64::from(u32::MAX) || self.incompat() & INCOMPAT_64BIT != 0
    }

    pub fn next_sequence(&self) -> u32 {
        self.sequence().max(1)
    }
}

/// Most fast commit records kept.
const MAX_FC_RECORDS: usize = 1 << 20;

/// CRC-32 (polynomial 0x04C11DB7, most significant bit first), as the
/// kernel's `crc32_be`.
fn crc32_be(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Sets or clears `EXT2_VALID_FS` in a superblock image and fixes its
/// checksum.
pub fn mark_clean(sb: &mut [u8], clean: bool, metadata_csum: bool) {
    if clean {
        sb[0x3A] |= 1;
    } else {
        sb[0x3A] &= !1;
    }
    if metadata_csum {
        let c = crc32c_raw(0xFFFF_FFFF, &sb[..0x3FC]);
        put32(sb, 0x3FC, c);
    }
}

/// Sets or clears "needs recovery" in a superblock image and fixes its
/// checksum.
pub fn mark_recovery(sb: &mut [u8], state: Recovery, metadata_csum: bool) {
    let mut incompat = le32(sb, 0x60);
    if state == Recovery::Needed {
        incompat |= crate::fs_ext4::super_::INCOMPAT_RECOVER;
    } else {
        incompat &= !crate::fs_ext4::super_::INCOMPAT_RECOVER;
    }
    put32(sb, 0x60, incompat);
    if metadata_csum {
        let c = crc32c_raw(0xFFFF_FFFF, &sb[..0x3FC]);
        put32(sb, 0x3FC, c);
    }
}
