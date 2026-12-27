//! What the dm-integrity superblock and journal formats fix, shared by the
//! LUKS2 reader (`fs_luks_integrity`) and the LVM2 one (`vdev_lvm_integ`).

use crate::disk::{le32, le64};
use std::collections::BTreeMap;
use std::io;

pub(crate) const SB_SECTORS: u64 = 8;
pub(crate) const SB_MAGIC: &[u8; 8] = b"integrt\0";
pub(crate) const FLAG_HAVE_JOURNAL_MAC: u32 = 1;
pub(crate) const FLAG_RECALCULATING: u32 = 2;
pub(crate) const FLAG_DIRTY_BITMAP: u32 = 4;
pub(crate) const FLAG_FIXED_PADDING: u32 = 8;
pub(crate) const FLAG_INLINE: u32 = 0x20;
/// Journal sectors hold 504 bytes of data and a commit id.
pub(crate) const JOURNAL_BLOCK_SECTORS: u64 = 8;
pub(crate) const N_COMMIT_IDS: usize = 4;
pub(crate) const COMMIT_BASE: [u64; N_COMMIT_IDS] =
    [0x1111_1111_1111_1111, 0x2222_2222_2222_2222, 0x3333_3333_3333_3333, 0x4444_4444_4444_4444];
/// The journal is held in memory in pieces; a larger one is refused.
pub(crate) const MAX_JOURNAL_BYTES: u64 = 256 << 20;
/// Journal sections one transaction uses at most.
pub(crate) const MAX_TX_SECTIONS: u64 = 64;
pub(crate) const UNUSED: u32 = 0xffff_ffff;

/// The id that labels sector `sector` of journal section `section` in the
/// commit sequence `seq`.
pub(crate) fn commit_id(seq: usize, section: u64, sector: u64) -> u64 {
    COMMIT_BASE[seq] ^ ((section << 32) ^ sector)
}

pub(crate) fn prev_seq(s: usize) -> usize {
    (s + N_COMMIT_IDS - 1) % N_COMMIT_IDS
}

pub(crate) fn next_seq(s: usize) -> usize {
    (s + 1) % N_COMMIT_IDS
}

// ------------------------------------------------------------- geometry

/// The layout of a dm-integrity device (sizes in 512-byte sectors unless
/// said otherwise).
///
/// `geometry` in `fs_luks_integrity`, which checks every field against the
/// superblock and the device, is the only maker: the sizes and shifts below
/// rely on that.
#[derive(Debug, Clone)]
pub(crate) struct Geo {
    /// The metadata is on its own volume.
    pub meta_dev: bool,
    /// Byte offset of the device (its superblock) in the source it is read
    /// from; 0 when the caller reads through a slice that applies it.
    pub start: u64,
    pub l2spb: u32,
    pub l2i: u32,
    pub tag_size: usize,
    pub journal_sections: u64,
    pub entry_size: usize,
    pub section_entries: u64,
    pub section_sectors: u64,
    pub initial_sectors: u64,
    pub run: u64,
    pub provided: u64,
}

/// What the journal of a volume is made of.
pub(crate) struct JournalLayout {
    pub entry_size: usize,
    pub section_entries: u64,
    pub section_sectors: u64,
    /// Sectors of all the sections.
    pub journal_sectors: u64,
}

impl JournalLayout {
    /// The layout for tags of `tag_size` bytes and blocks of `1 << l2spb`
    /// sectors, with `space` bytes for entries in a sector. `None` when an
    /// entry does not fit or the journal is too large to count.
    pub fn of(tag_size: usize, l2spb: u8, space: usize, sections: u32) -> Option<JournalLayout> {
        let entry_size = (8 + 8 * (1usize << l2spb) + tag_size).div_ceil(8) * 8;
        let per_sector = space / entry_size;
        if per_sector == 0 {
            return None;
        }
        let section_entries = per_sector as u64 * JOURNAL_BLOCK_SECTORS;
        let section_sectors = (section_entries << l2spb) + JOURNAL_BLOCK_SECTORS;
        let journal_sectors = section_sectors.checked_mul(u64::from(sections))?;
        Some(JournalLayout { entry_size, section_entries, section_sectors, journal_sectors })
    }
}

impl Geo {
    pub fn spb(&self) -> u64 {
        1 << self.l2spb
    }

    pub fn block_bytes(&self) -> usize {
        usize::try_from(512u64 << self.l2spb).unwrap_or(usize::MAX)
    }

    pub fn section_bytes(&self) -> usize {
        usize::try_from(self.section_sectors.saturating_mul(crate::disk::SECTOR)).unwrap_or(usize::MAX)
    }

    pub fn journal_bytes(&self) -> u64 {
        self.section_sectors * self.journal_sections * crate::disk::SECTOR
    }

    /// (area, offset in the area) of a data sector.
    pub fn area_offset(&self, sector: u64) -> (u64, u64) {
        if self.meta_dev {
            (0, sector)
        } else {
            (sector >> self.l2i, sector & ((1u64 << self.l2i) - 1))
        }
    }

    /// Sector (from the device start) of data sector `offset` of `area`.
    pub fn data_sector(&self, area: u64, offset: u64) -> Option<u64> {
        let a = area.checked_shl(self.l2i)?;
        let r = area.checked_add(1)?.checked_mul(self.run)?;
        a.checked_add(r)?.checked_add(self.initial_sectors)?.checked_add(offset)
    }

    /// Byte offset of the journal (from the device start).
    pub fn journal_pos(&self) -> u64 {
        SB_SECTORS * crate::disk::SECTOR
    }

    /// Byte position on the data volume of data sector `offset` of `area`.
    pub fn data_pos(&self, area: u64, offset: u64) -> Option<u64> {
        if self.meta_dev {
            return offset.checked_mul(crate::disk::SECTOR);
        }
        self.data_sector(area, offset)?.checked_mul(crate::disk::SECTOR)
    }

    /// Byte position on the metadata volume of the tag of a block.
    pub fn tag_pos(&self, area: u64, offset: u64) -> Option<u64> {
        let s = if self.meta_dev {
            self.initial_sectors
        } else {
            self.initial_sectors
                .checked_add(area.checked_shl(self.l2i)?)?
                .checked_add(area.checked_mul(self.run)?)?
        };
        s.checked_mul(crate::disk::SECTOR)?.checked_add((offset >> self.l2spb).checked_mul(self.tag_size as u64)?)
    }

    /// Byte offset of journal entry `n` inside its section.
    pub fn entry_off(&self, n: u64) -> usize {
        ((n % JOURNAL_BLOCK_SECTORS) * crate::disk::SECTOR) as usize + (n / JOURNAL_BLOCK_SECTORS) as usize * self.entry_size
    }
}

// --------------------------------------------------------------- journal

/// What a journal a crash left holds: blocks (data and tag) by sector.
pub(crate) struct Scan {
    pub overlay: BTreeMap<u64, (Vec<u8>, Vec<u8>)>,
    /// Every sector carries the first commit id and no entry is in use: the
    /// state of a freshly formatted journal.
    pub pristine: bool,
}

impl Geo {
    pub fn entry_unused(&self, sec: &[u8], n: u64) -> bool {
        le32(sec, self.entry_off(n) + 4) == UNUSED
    }

    pub fn set_entry_unused(&self, sec: &mut [u8], n: u64) {
        let o = self.entry_off(n) + 4;
        sec[o..o + 4].copy_from_slice(&UNUSED.to_le_bytes());
    }

    /// The blocks the entries of one section describe, applied on `out` in
    /// entry order (`do_journal_write` with `from_replay`).
    pub fn collect(&self, sec: &[u8], out: &mut BTreeMap<u64, (Vec<u8>, Vec<u8>)>) {
        let spb = self.spb();
        for n in 0..self.section_entries {
            let o = self.entry_off(n);
            let hi = le32(sec, o + 4);
            if hi == UNUSED || hi == UNUSED - 1 {
                continue;
            }
            let mut s = le64(sec, o);
            if s >= self.provided {
                continue;
            }
            s &= !(spb - 1);
            let mut data = Vec::with_capacity(self.block_bytes());
            for k in 0..spb {
                let at = ((JOURNAL_BLOCK_SECTORS + (n << self.l2spb) + k) * crate::disk::SECTOR) as usize;
                data.extend_from_slice(&sec[at..at + 504]);
                let lb = o + 8 + 8 * k as usize;
                data.extend_from_slice(&sec[lb..lb + 8]);
            }
            let tag_at = o + 8 + 8 * spb as usize;
            out.insert(s, (data, sec[tag_at..tag_at + self.tag_size].to_vec()));
        }
    }
}

impl Geo {
    /// One journal section for `blocks` (up to `section_entries`), with the
    /// labels of commit sequence `seq`.
    pub fn build_section(&self, blocks: &[(u64, Vec<u8>, Vec<u8>)], section: u64, seq: usize, out: &mut [u8]) {
        let g = self;
        out.fill(0);
        for n in 0..g.section_entries {
            g.set_entry_unused(out, n);
        }
        for (n, (sec, d, t)) in blocks.iter().enumerate() {
            let n = n as u64;
            let o = g.entry_off(n);
            out[o..o + 8].copy_from_slice(&sec.to_le_bytes());
            for k in 0..g.spb() as usize {
                let src = &d[k * crate::disk::SECTOR_LEN..(k + 1) * crate::disk::SECTOR_LEN];
                let at = ((JOURNAL_BLOCK_SECTORS + (n << g.l2spb)) as usize + k) * crate::disk::SECTOR_LEN;
                out[at..at + 504].copy_from_slice(&src[..504]);
                // the last 8 bytes of the sector go into the entry; the
                // sector itself carries the commit id there
                out[o + 8 + 8 * k..o + 16 + 8 * k].copy_from_slice(&src[504..]);
            }
            let tag_at = o + 8 + 8 * g.spb() as usize;
            out[tag_at..tag_at + g.tag_size].copy_from_slice(t);
        }
        for j in 0..g.section_sectors {
            let at = (j * crate::disk::SECTOR + 504) as usize;
            out[at..at + 8].copy_from_slice(&commit_id(seq, section, j).to_le_bytes());
        }
    }
}

/// Port of the reading half of `replay_journal`.
pub(crate) fn scan_journal(g: &Geo, read: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<()>) -> io::Result<Scan> {
    let n = g.journal_sections;
    let mut sec = vec![0u8; g.section_bytes()];
    let mut used = [false; N_COMMIT_IDS];
    let mut max_section = [0u64; N_COMMIT_IDS];
    let mut all_unused = true;
    let mut only_first = true;
    for i in 0..n {
        read(i, &mut sec)?;
        for j in 0..g.section_sectors {
            let id = le64(&sec, (j * crate::disk::SECTOR + 504) as usize);
            match (0..N_COMMIT_IDS).find(|&k| commit_id(k, i, j) == id) {
                Some(k) => {
                    used[k] = true;
                    max_section[k] = i;
                    if k != 0 {
                        only_first = false;
                    }
                }
                // an unknown commit id: the kernel clears the journal
                None => return Ok(Scan { overlay: BTreeMap::new(), pristine: false }),
            }
        }
        if all_unused {
            all_unused = (0..g.section_entries).all(|e| g.entry_unused(&sec, e));
        }
    }
    if all_unused {
        return Ok(Scan { overlay: BTreeMap::new(), pristine: only_first });
    }
    let unused = if used[N_COMMIT_IDS - 1] {
        match used.iter().position(|x| !x) {
            Some(u) => u,
            None => return Ok(Scan { overlay: BTreeMap::new(), pristine: false }),
        }
    } else {
        let mut u = N_COMMIT_IDS - 1;
        while u != 0 && !used[u - 1] {
            u -= 1;
        }
        u
    };
    let last_used = prev_seq(unused);
    let mut want = prev_seq(last_used);
    let mut journal_empty = false;
    if !used[want] && used[prev_seq(want)] {
        journal_empty = true;
    }
    let mut i = max_section[last_used] + 1;
    if i >= n {
        want = next_seq(want);
        i = 0;
    }
    let mut overlay = BTreeMap::new();
    'sections: for _ in 0..n {
        read(i, &mut sec)?;
        for j in 0..g.section_sectors {
            if le64(&sec, (j * crate::disk::SECTOR + 504) as usize) != commit_id(want, i, j) {
                break 'sections;
            }
        }
        if !journal_empty {
            g.collect(&sec, &mut overlay);
        }
        i += 1;
        if i >= n {
            want = next_seq(want);
            i = 0;
        }
    }
    Ok(Scan { overlay, pristine: false })
}

// ----------------------------------------------------------- writing

/// Sectors waiting to be applied: (data, tag) by sector.
pub(crate) type Overlay = BTreeMap<u64, (Vec<u8>, Vec<u8>)>;

/// Where a journaled device keeps its data and its metadata (the journal and
/// the tags; they may be one device). Positions are bytes from the start of
/// each.
pub(crate) trait JournalStore {
    fn geo(&self) -> &Geo;
    fn write_data(&self, at: u64, bytes: &[u8]) -> io::Result<()>;
    fn write_meta(&self, at: u64, bytes: &[u8]) -> io::Result<()>;
    fn flush_all(&self) -> io::Result<()>;
}

/// Applies what a crash left in the journal (`left`) and resets it.
pub(crate) fn normalize(store: &dyn JournalStore, left: &mut Overlay, pending: &mut bool) -> io::Result<()> {
    settle(store, left)?;
    left.clear();
    *pending = false;
    Ok(())
}

/// [`commit`], after what a crash left is applied.
pub(crate) fn commit_after(
    store: &dyn JournalStore,
    left: &mut Overlay,
    pending: &mut bool,
    blocks: &[(u64, Vec<u8>, Vec<u8>)],
) -> io::Result<()> {
    if *pending {
        normalize(store, left, pending)?;
    }
    commit(store, blocks)
}

/// Writes blocks (sector, data, tag) to their places, neighbours joined.
fn apply(store: &dyn JournalStore, blocks: &[(u64, &[u8], &[u8])]) -> io::Result<()> {
    let g = store.geo();
    let mut data: Option<(u64, Vec<u8>)> = None;
    let mut tags: Option<(u64, Vec<u8>)> = None;
    for (sec, d, t) in blocks {
        let (area, off) = g.area_offset(*sec);
        let oor = || io::Error::other("integrity: sector out of range");
        let da = g.data_pos(area, off).ok_or_else(oor)?;
        let ta = g.tag_pos(area, off).ok_or_else(oor)?;
        match &mut data {
            Some((at, v)) if *at + v.len() as u64 == da => v.extend_from_slice(d),
            _ => {
                if let Some((at, v)) = data.replace((da, d.to_vec())) {
                    store.write_data(at, &v)?;
                }
            }
        }
        match &mut tags {
            Some((at, v)) if *at + v.len() as u64 == ta => v.extend_from_slice(t),
            _ => {
                if let Some((at, v)) = tags.replace((ta, t.to_vec())) {
                    store.write_meta(at, &v)?;
                }
            }
        }
    }
    if let Some((at, v)) = data {
        store.write_data(at, &v)?;
    }
    if let Some((at, v)) = tags {
        store.write_meta(at, &v)?;
    }
    Ok(())
}

/// Writes journal sections `0..count` in the state of a fresh journal.
pub(crate) fn reset_journal(store: &dyn JournalStore, count: u64) -> io::Result<()> {
    let g = store.geo();
    let per = ((16 << 20) / g.section_bytes().max(1)).max(1) as u64;
    let mut buf = vec![0u8; g.section_bytes()];
    let mut i = 0;
    while i < count {
        let take = per.min(count - i);
        let mut big = Vec::with_capacity(take as usize * buf.len());
        for s in i..i + take {
            g.build_section(&[], s, 0, &mut buf);
            big.extend_from_slice(&buf);
        }
        store.write_meta(g.journal_pos() + i * buf.len() as u64, &big)?;
        i += take;
    }
    Ok(())
}

/// Applies what a crash left in the journal and resets it.
pub(crate) fn settle(store: &dyn JournalStore, left: &Overlay) -> io::Result<()> {
    let refs: Vec<(u64, &[u8], &[u8])> = left.iter().map(|(s, (d, t))| (*s, &d[..], &t[..])).collect();
    apply(store, &refs)?;
    store.flush_all()?;
    reset_journal(store, store.geo().journal_sections)?;
    store.flush_all()
}

/// Journal commit, then data and tags, then the journal is cleared. The
/// journal must be a fresh one (see `settle`).
pub(crate) fn commit(store: &dyn JournalStore, blocks: &[(u64, Vec<u8>, Vec<u8>)]) -> io::Result<()> {
    let g = store.geo();
    let per_tx = (g.section_entries * g.journal_sections.min(MAX_TX_SECTIONS)) as usize;
    for batch in blocks.chunks(per_tx) {
        let t = (batch.len() as u64).div_ceil(g.section_entries);
        let sb = g.section_bytes();
        let mut j = vec![0u8; t as usize * sb];
        for (s, part) in batch.chunks(g.section_entries as usize).enumerate() {
            g.build_section(part, s as u64, 1, &mut j[s * sb..(s + 1) * sb]);
        }
        // 1. the journal, complete before anything else moves
        store.write_meta(g.journal_pos(), &j)?;
        store.flush_all()?;
        // 2. the blocks and their tags
        let refs: Vec<(u64, &[u8], &[u8])> = batch.iter().map(|(s, d, t)| (*s, &d[..], &t[..])).collect();
        apply(store, &refs)?;
        store.flush_all()?;
        // 3. nothing left to replay
        reset_journal(store, t)?;
        store.flush_all()?;
    }
    Ok(())
}
