//! Old records of the journals of UFS: NetBSD's WAPBL log and FreeBSD's
//! gjournal. Read only.
//!
//! Both journals are written round and round over the same area, and a
//! record that has been applied (WAPBL: retired by a commit that moved the
//! tail; gjournal: copied to the data provider) stays where it was until a
//! later record overwrites it. Reading every record that is still intact,
//! not only those a replay would apply, gives older copies of blocks of the
//! volume: the inode blocks from before a delete (block lists, sizes), the
//! directory blocks (names and folders) and the pointer blocks. gjournal also
//! journals file data, so its records hold the content as well.
//!
//! - **WAPBL** (`vfs_wapbl.c`): records of whole sectors, found by their
//!   header (type, length, entries that add up to the length). A record whose
//!   header lies inside another record's span was overwritten from there by a
//!   newer one: the entries in the overwritten sectors are dropped, the rest
//!   still hold. The kernel does not number the records, so their order is the
//!   position counted from the head of the log (the oldest data lies just after
//!   it); a log that was emptied at a clean unmount restarts at its beginning.
//! - **gjournal** (`g_journal.c`): the journal area between `md_jstart` and
//!   `md_jend` holds journals; each starts with a `GJHDR` sector (its id and
//!   the id of the next one) followed by records, a `GJRHDR` sector with up to
//!   20 entries (journal offset, data offset, length) and their data. The order
//!   is the chain of the journal ids, then the position from the journal's own
//!   header.

use super::dir::DIRBLKSIZ;
use super::inode::Dinode;
use super::sb::Super;
use super::wapbl::{self, WC_BLOCKS, WC_INODES, WC_REVOCATIONS};
use super::UfsFs;
use std::collections::{HashMap, HashSet};

/// Records and copies kept, bytes read in one go, copy size accepted.
const MAX_COPIES: usize = 1 << 21;
const CHUNK: u64 = 1 << 20;
const MAX_COPY_LEN: u64 = 1 << 20;
/// Steps allowed when looking for overwritten records.
const MAX_STEPS: u64 = 1 << 24;
/// Sectors of a WAPBL log (and of the gjournal area) that are read.
const MAX_SECTORS: u64 = 1 << 24;
const GJ_SECTOR: u64 = 512;
/// A gjournal record: (position, journal id, entries (joffset, offset, length)).
type GjRec = (u64, u32, Vec<(u64, u64, u64)>);
const GJ_ENTRIES: usize = 20;
/// Directory entries kept from older copies.
const MAX_ENTRIES: usize = 1 << 22;

/// An older copy of a part of the volume held by a journal record.
#[derive(Clone, Copy, Debug)]
pub(super) struct Copy {
    /// Byte offset in the volume this is a copy of.
    pub vol: u64,
    pub len: u64,
    /// Where the bytes are (offset from the start of the volume's source).
    pub src: u64,
    /// Age: greater is newer.
    pub order: u64,
}

/// What the journal records say.
#[derive(Default)]
pub(super) struct OldLog {
    /// Sorted by `vol`.
    copies: Vec<Copy>,
    max_len: u64,
    /// Inode -> mode of the unlinked but open inodes the WAPBL INODES records list.
    pub unlinked: HashMap<u32, u32>,
    /// Records read (for the count shown).
    pub records: u32,
    /// The journal holds file data too (gjournal): a copy of a data block is the file's.
    pub data_in_log: bool,
}

impl OldLog {
    fn finish(mut self) -> OldLog {
        self.copies.sort_by_key(|c| (c.vol, c.order));
        self.max_len = self.copies.iter().map(|c| c.len).max().unwrap_or(0);
        self
    }

    /// Copies that overlap the byte range `[a, b)` of the volume.
    pub fn overlapping(&self, a: u64, b: u64) -> impl Iterator<Item = &Copy> {
        let from = self.copies.partition_point(|c| c.vol + self.max_len <= a);
        self.copies[from..].iter().take_while(move |c| c.vol < b).filter(move |c| c.vol + c.len > a)
    }

    /// The newest copy of `[a, b)` that holds the whole range and is older than `before`.
    pub fn copy_of(&self, a: u64, b: u64, before: u64) -> Option<&Copy> {
        self.overlapping(a, b).filter(|c| c.vol <= a && c.vol + c.len >= b && c.order < before).max_by_key(|c| c.order)
    }
}

/// An older copy of an inode.
#[derive(Clone)]
pub(super) struct OldIno {
    pub d: Dinode,
    pub order: u64,
    /// Order of the first later copy of the inode that was cleared.
    pub killed: Option<u64>,
}

/// A directory entry of an older copy of a directory block.
#[derive(Clone)]
pub(super) struct OldEntry {
    pub dir: u32,
    /// Generation of the folder.
    pub dgen: u32,
    pub off: u64,
    pub ino: u32,
    pub name: Vec<u8>,
    pub dtype: u8,
    pub order: u64,
}

fn ranges_meet(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// Sectors of the span of `r` that a newer record (its header lies inside the
/// span) overwrote, counted from the record.
fn overwritten_spans(recs: &[Rec], first: usize, r: &Rec, n: u64, steps: &mut u64) -> Vec<(u64, u64)> {
    let span = r.sectors.min(n);
    let mut over = Vec::new();
    for k in 0..recs.len().saturating_sub(1) {
        *steps += 1;
        let o = &recs[(first + k) % recs.len()];
        let d = (o.at + n - r.at) % n;
        if d == 0 || d >= span || *steps > MAX_STEPS {
            break;
        }
        over.push((d, d + o.sectors.min(n)));
    }
    over
}

/// The block copies of a record that are still whole.
fn block_copies(copies: &mut Vec<Copy>, r: &Rec, list: &[(u64, u64)], over: &[(u64, u64)], age: u64, g: &wapbl::Geometry) {
    let bs = g.blksz;
    let n = g.circ_size() / bs;
        let mut s0 = 1u64;
        for (k, &(home, len)) in list.iter().enumerate() {
            let sec = len / bs;
            let hit = over.iter().any(|&o| ranges_meet(o, (s0, s0 + sec)));
            if !hit && copies.len() < MAX_COPIES && sec > 0 {
                // the data may wrap around the end of the buffer
                let mut done = 0u64;
                while done < sec {
                    let pos = (r.at + s0 + done) % n;
                    let run = (sec - done).min(n - pos).min(MAX_COPY_LEN / bs);
                    copies.push(Copy {
                        vol: home + done * bs,
                        len: run * bs,
                        src: g.start + g.circ_off() + pos * bs,
                        order: (age << 16) | (k as u64).min(0xffff),
                    });
                    done += run;
                }
            }
            s0 += sec;
        }
}

impl UfsFs {
    /// Reads `buf.len()` bytes of the volume's source at `off`, the way they are on disk.
    pub(super) fn read_raw(&self, off: u64, buf: &mut [u8]) -> crate::fs_core::Result<()> {
        super::read_exact(self.src.as_ref(), self.base + off, buf)
    }

    /// Every older copy the journal of the volume still holds (`None`: no journal, or unreadable).
    pub(super) fn old_log(&self) -> Option<OldLog> {
        if self.sb.wapbl {
            self.wapbl_log()
        } else if self.sb.flags & super::sb::FS_GJOURNAL != 0 {
            self.gjournal_log()
        } else {
            None
        }
    }

    fn chunks(&self, from: u64, len: u64, mut f: impl FnMut(u64, &[u8])) {
        let mut at = 0u64;
        let mut buf = vec![0u8; CHUNK as usize];
        while at < len {
            let n = CHUNK.min(len - at) as usize;
            if self.read_raw(from + at, &mut buf[..n]).is_err() {
                return;
            }
            f(at, &buf[..n]);
            at += n as u64;
        }
    }

    fn wapbl_log(&self) -> Option<OldLog> {
        let sb = &self.sb;
        let fs_bytes = sb.size * sb.fsize;
        let vol = self.src.size().ok().map(|n| n.saturating_sub(self.base));
        let g = wapbl::geometry(sb, fs_bytes, vol).ok()?;
        let e = sb.e;
        let bs = g.blksz;
        let mut slots = vec![0u8; 2 * bs as usize];
        self.read_raw(g.start, &mut slots).ok()?;
        let (a, b) = slots.split_at(bs as usize);
        let h = wapbl::best_header([a, b], e, &g).ok()?;
        let n = g.circ_size() / bs;
        if n == 0 || n > MAX_SECTORS {
            return None;
        }
        // Pass 1: every valid record header.
        let mut recs: Vec<Rec> = Vec::new();
        self.chunks(g.start + g.circ_off(), n * bs, |at, buf| {
            for (i, s) in buf.chunks_exact(bs as usize).enumerate() {
                if recs.len() < MAX_COPIES
                    && let Some(r) = parse_record(s, sb, &g, n, at / bs + i as u64)
                {
                    recs.push(r);
                }
            }
        });
        let reference = if h.head == 0 { 0 } else { (h.head - g.circ_off()) / bs };
        let mut log = OldLog::default();
        let starts: Vec<u64> = recs.iter().map(|r| r.at).collect();
        let mut steps = 0u64;
        for r in &recs {
            log.records += 1;
            let age = (r.at + n - reference) % n;
            match &r.kind {
                RecKind::Inodes(list) if log.unlinked.len() < MAX_COPIES => {
                    log.unlinked.extend(list.iter().copied());
                }
                RecKind::Inodes(_) => {}
                RecKind::Revocations => {}
                RecKind::Blocks(list) => {
                    let first = starts.partition_point(|&s| s <= r.at);
                    let over = overwritten_spans(&recs, first, r, n, &mut steps);
                    block_copies(&mut log.copies, r, list, &over, age, &g);
                }
            }
        }
        Some(log.finish())
    }

    /// Where the journal area of the gjournal provider is: the metadata sector at the end.
    pub(super) fn gjournal_meta(&self) -> Result<(u64, u64, u64), String> {
        const GJ_MAGIC: &[u8] = b"GEOM::JOURNAL";
        let no = |m: &str| Err(format!("the volume is journaled by gjournal ({m})"));
        let Ok(size) = self.src.size() else {
            return no("the provider size is unknown");
        };
        if size < self.base + 1024 {
            return no("the provider is too small");
        }
        let mut b = [0u8; 512];
        if self.src.read_at(size - 512, &mut b).ok() != Some(512) {
            return no("its metadata sector cannot be read");
        }
        if &b[..GJ_MAGIC.len()] != GJ_MAGIC || b[13] != 0 {
            return no("no gjournal metadata at the end of the provider");
        }
        let le32 = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let le64 = |o: usize| {
            let mut x = [0u8; 8];
            x.copy_from_slice(&b[o..o + 8]);
            u64::from_le_bytes(x)
        };
        if le32(16) != 0 {
            return no("an unknown metadata version");
        }
        if b[24] != 3 {
            return no("the provider does not hold both data and journal");
        }
        let (jstart, jend, flags, provsize) = (le64(25), le64(33), le64(53), le64(77));
        if provsize != size - self.base || jstart >= jend || jend > provsize {
            return no("the metadata does not describe this provider");
        }
        // The file system must end before the journal.
        if self.sb.size.saturating_mul(self.sb.fsize) > jstart {
            return no("the file system reaches into the journal space");
        }
        Ok((jstart, jend, flags))
    }

    fn gjournal_log(&self) -> Option<OldLog> {
        let (jstart, jend, _) = self.gjournal_meta().ok()?;
        let sectors = (jend - jstart) / GJ_SECTOR;
        if sectors == 0 || sectors > MAX_SECTORS {
            return None;
        }
        let area = sectors * GJ_SECTOR;
        let le32 = |s: &[u8], o: usize| u32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]]);
        let le64 = |s: &[u8], o: usize| {
            let mut x = [0u8; 8];
            x.copy_from_slice(&s[o..o + 8]);
            u64::from_le_bytes(x)
        };
        // Pass 1: the sectors that are journal or record headers.
        let mut headers: Vec<(u64, u32, u32)> = Vec::new();
        let mut recs: Vec<GjRec> = Vec::new();
        let mut skip_to = 0u64;
        self.chunks(jstart, area, |at, buf| {
            for (i, s) in buf.chunks_exact(GJ_SECTOR as usize).enumerate() {
                let pos = at + i as u64 * GJ_SECTOR;
                if pos < skip_to || recs.len() >= MAX_COPIES {
                    continue;
                }
                if s.starts_with(b"GJHDR\0") {
                    headers.push((pos, le32(s, 6), le32(s, 10)));
                } else if s.starts_with(b"GJRHDR\0") {
                    let cnt = usize::from(u16::from_le_bytes([s[15], s[16]]));
                    if cnt == 0 || cnt > GJ_ENTRIES {
                        continue;
                    }
                    let mut next = jstart + pos + GJ_SECTOR;
                    let mut ents = Vec::new();
                    for k in 0..cnt {
                        let o = 25 + k * 24;
                        let (jo, off, len) = (le64(s, o), le64(s, o + 8), le64(s, o + 16));
                        let ok = jo == next
                            && len > 0
                            && len % GJ_SECTOR == 0
                            && len <= MAX_COPY_LEN
                            && jo + len <= jend
                            && off % GJ_SECTOR == 0
                            && off.checked_add(len).is_some_and(|x| x <= jstart);
                        if !ok {
                            ents.clear();
                            break;
                        }
                        ents.push((jo, off, len));
                        next += len;
                    }
                    if !ents.is_empty() {
                        skip_to = next - jstart;
                        recs.push((pos, le32(s, 7), ents));
                    }
                }
            }
        });
        // Order of the journals: the chain of ids, from the one nobody names as next.
        let nexts: HashSet<u32> = headers.iter().map(|h| h.2).collect();
        let by_id: HashMap<u32, (u64, u32)> = headers.iter().map(|h| (h.1, (h.0, h.2))).collect();
        let mut rank: HashMap<u32, u64> = HashMap::new();
        let mut r = 0u64;
        for h in headers.iter().filter(|h| !nexts.contains(&h.1) || h.1 == h.2) {
            let mut id = h.1;
            while let Some(&(_, nx)) = by_id.get(&id) {
                if rank.contains_key(&id) {
                    break;
                }
                r += 1;
                rank.insert(id, r.min(0xffff));
                id = nx;
            }
        }
        for h in &headers {
            if let std::collections::hash_map::Entry::Vacant(e) = rank.entry(h.1) {
                r += 1;
                e.insert(r.min(0xffff));
            }
        }
        let mut log = OldLog { data_in_log: true, ..OldLog::default() };
        for (pos, id, ents) in &recs {
            log.records += 1;
            let hp = by_id.get(id).map_or(0, |x| x.0);
            let age = (pos + area - hp) % area / GJ_SECTOR;
            let base = (rank.get(id).copied().unwrap_or(0) << 48) | (age << 16);
            for (k, &(jo, off, len)) in ents.iter().enumerate() {
                if log.copies.len() < MAX_COPIES {
                    log.copies.push(Copy { vol: off, len, src: jo, order: base | (k as u64).min(0xffff) });
                }
            }
        }
        Some(log.finish())
    }

    /// The newest older copy of every inode (by generation) the log holds
    /// that still had a block list or a size. Where the order of the records
    /// is known (gjournal) also the order of the first copy that cleared it
    /// afterwards. A WAPBL log restarts at its beginning each time it has
    /// drained, so there the position says nothing about age: the copy with
    /// the newest times is taken.
    pub(super) fn old_inodes(&self, log: &OldLog) -> HashMap<(u32, u32), OldIno> {
        let sb: &Super = &self.sb;
        let table = |c: u64| {
            let at = sb.cgimin(c).saturating_mul(sb.fsize);
            (at, at.saturating_add(sb.ipg * sb.isize))
        };
        let mut hits: Vec<(&Copy, u64)> = Vec::new();
        for c in 0..u64::from(sb.ncg) {
            let (a, b) = table(c);
            hits.extend(log.overlapping(a, b).map(|cp| (cp, c)));
        }
        hits.sort_by_key(|h| h.0.order);
        let mut best: HashMap<(u32, u32), OldIno> = HashMap::new();
        let mut buf = Vec::new();
        for (cp, c) in hits {
            let (ta, tb) = table(c);
            let (a, b) = (cp.vol.max(ta), (cp.vol + cp.len).min(tb));
            // whole inodes of the table inside the copy
            let first = (a - ta).div_ceil(sb.isize);
            let last = (b - ta) / sb.isize;
            if first >= last {
                continue;
            }
            let (from, to) = (ta + first * sb.isize, ta + last * sb.isize);
            buf.resize((to - from) as usize, 0);
            if self.read_raw(cp.src + (from - cp.vol), &mut buf).is_err() {
                continue;
            }
            for (k, raw) in buf.chunks_exact(sb.isize as usize).enumerate() {
                let ino = c * sb.ipg + first + k as u64;
                if ino < 2 {
                    continue;
                }
                let d = Dinode::new(sb, ino, raw.to_vec());
                let ino = ino as u32;
                let alive = d.mode() != 0
                    && (d.size() > 0
                        || d.is_dir()
                        || (0..super::inode::NDADDR).any(|i| d.db(i) != 0)
                        || (0..3).any(|i| d.ib(i) != 0));
                let key = (ino, d.generation());
                if alive {
                    let stamp = |x: &Dinode| {
                        let t = x.times();
                        (t[1], t[2])
                    };
                    let newer = best.get(&key).is_none_or(|o| (stamp(&d), cp.order) >= (stamp(&o.d), o.order));
                    if newer {
                        best.insert(key, OldIno { d, order: cp.order, killed: None });
                    }
                } else if let Some(o) = best.get_mut(&key)
                    && log.data_in_log
                    && cp.order > o.order
                    && o.killed.is_none()
                {
                    o.killed = Some(cp.order);
                }
            }
        }
        best
    }
}

impl UfsFs {
    /// The entries of the older copies of the directory blocks `blocks`
    /// ((fragment, fragments, folder, logical block, folder generation) of each).
    pub(super) fn old_entries(&self, log: &OldLog, blocks: &[(u64, u64, u32, u64, u32)]) -> Vec<OldEntry> {
        let sb = &self.sb;
        let mut out: Vec<OldEntry> = Vec::new();
        let mut seen = HashSet::new();
        let mut buf = Vec::new();
        for &(addr, n, dir, lbn, dgen) in blocks {
            if !seen.insert((addr, dir, lbn, dgen)) {
                continue;
            }
            let (a, z) = (addr * sb.fsize, (addr + n) * sb.fsize);
            for c in log.overlapping(a, z) {
                let dsz = DIRBLKSIZ as u64;
                let from = a + (c.vol.max(a) - a).div_ceil(dsz) * dsz;
                let len = (c.vol + c.len).min(z).saturating_sub(from) / dsz * dsz;
                if len == 0 || out.len() >= MAX_ENTRIES {
                    continue;
                }
                buf.resize(len as usize, 0);
                if self.read_raw(c.src + (from - c.vol), &mut buf).is_err() {
                    continue;
                }
                let (mut live, mut gone) = (Vec::new(), Vec::new());
                self.dir_scan(&buf, dir, &mut live, &mut gone);
                let base = lbn * sb.bsize + (from - a);
                let keep = |name: &[u8]| name != b"." && name != b"..";
                out.extend(live.into_iter().filter(|e| keep(&e.1)).map(|(ino, name, dtype, off)| OldEntry {
                    dir,
                    dgen,
                    off: base + off,
                    ino,
                    name,
                    dtype,
                    order: c.order,
                }));
                out.extend(gone.into_iter().filter(|r| r.ino != 0 && keep(&r.name)).map(|r| OldEntry {
                    dir,
                    dgen,
                    off: base + r.off,
                    ino: r.ino,
                    name: r.name,
                    dtype: r.dtype,
                    order: c.order,
                }));
            }
        }
        out
    }
}

/// A record found in a WAPBL log.
struct Rec {
    /// Sector index in the circular buffer.
    at: u64,
    /// Sectors of the record, header included.
    sectors: u64,
    kind: RecKind,
}

enum RecKind {
    /// (offset in the volume, bytes) of each entry.
    Blocks(Vec<(u64, u64)>),
    /// Blocks freed: nothing to read in it, but it takes its place in the log.
    Revocations,
    Inodes(Vec<(u32, u32)>),
}

/// The record whose header is sector `s` (at index `at`), when it is a whole, plausible one.
fn parse_record(s: &[u8], sb: &Super, g: &wapbl::Geometry, n: u64, at: u64) -> Option<Rec> {
    let e = sb.e;
    let bs = g.blksz;
    let ty = e.g32(s, 0);
    if !matches!(ty, WC_BLOCKS | WC_REVOCATIONS | WC_INODES) {
        return None;
    }
    let len = u64::from(e.g32(s, 4));
    let cnt = u64::from(e.g32(s, 8));
    if len < bs || len % bs != 0 || len / bs > n {
        return None;
    }
    let sectors = len / bs;
    if ty == WC_INODES {
        if sectors != 1 || cnt > (bs - 16) / 8 {
            return None;
        }
        let list: Vec<(u32, u32)> = (0..cnt as usize).map(|i| (e.g32(s, 16 + i * 8), e.g32(s, 20 + i * 8))).collect();
        if list.iter().any(|&(i, _)| u64::from(i) >= sb.max_inode()) {
            return None;
        }
        return Some(Rec { at, sectors, kind: RecKind::Inodes(list) });
    }
    if cnt == 0 || cnt > g.per_record() || (ty == WC_REVOCATIONS && sectors != 1) {
        return None;
    }
    let mut list = Vec::new();
    let mut total = 0u64;
    for i in 0..cnt as usize {
        let o = 16 + i * 16;
        let dlen = u64::from(e.g32(s, o + 12));
        let home = e.g64(s, o).checked_mul(512)?;
        if dlen == 0 || dlen % bs != 0 || dlen > u64::from(i32::MAX as u32) || home.checked_add(dlen)? > sb.size * sb.fsize {
            return None;
        }
        total += dlen;
        list.push((home, dlen));
    }
    if ty == WC_BLOCKS {
        (total == len - bs).then_some(Rec { at, sectors, kind: RecKind::Blocks(list) })
    } else {
        Some(Rec { at, sectors, kind: RecKind::Revocations })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(copies: &[(u64, u64, u64)]) -> OldLog {
        OldLog {
            copies: copies.iter().map(|&(vol, len, order)| Copy { vol, len, src: vol + 1000, order }).collect(),
            ..OldLog::default()
        }
        .finish()
    }

    #[test]
    fn copies_are_found_by_the_range_they_cover() {
        let l = log(&[(4096, 8192, 1), (0, 1024, 2), (20480, 512, 3), (8192, 512, 4)]);
        let at = |a, b| l.overlapping(a, b).map(|c| c.order).collect::<Vec<_>>();
        assert_eq!(at(0, 512), vec![2]);
        assert_eq!(at(8200, 8201), vec![1, 4]);
        assert_eq!(at(12288, 20480), Vec::<u64>::new());
        assert_eq!(at(20000, 30000), vec![3]);
    }

    #[test]
    fn the_newest_whole_copy_older_than_the_bound_is_taken() {
        let l = log(&[(4096, 4096, 5), (4096, 1024, 9), (0, 8192, 7), (4096, 4096, 12)]);
        // whole copies of [4096, 8192): orders 5, 7, 12; order 9 covers only a part
        assert_eq!(l.copy_of(4096, 8192, u64::MAX).map(|c| c.order), Some(12));
        assert_eq!(l.copy_of(4096, 8192, 12).map(|c| c.order), Some(7));
        assert_eq!(l.copy_of(4096, 8192, 5).map(|c| c.order), None);
        assert_eq!(l.copy_of(4096, 8192, 8).map(|c| c.src), Some(1000));
    }
}
