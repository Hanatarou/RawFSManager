//! QCOW2 writes, in the order QEMU keeps so that a power cut leaves an
//! image `qemu-img check` accepts: the refcount of a new cluster first, then
//! its data, then (after a flush) the L2 entry or L1 entry that points to it,
//! and only after that the refcount of what the new cluster replaces. A cut
//! can leave a cluster counted but not used (a leak, which `qemu-img check`
//! reports and repairs), never one used but not counted. Refcounts are kept
//! eagerly (no lazy refcounts, so the dirty bit is never needed).

use super::{
    AUTOCLEAR_RAW_DATA, COPIED, FMT, MAX_REFTABLE, Map, OFFSET_MASK, Q,
};
use super::{ImgFile, Lru, bad, be32, be64};
use super::super::imgio::patched;
use std::io;

/// Clusters whose data is written before one flush and one round of L2
/// entry updates.
use crate::container::imgio::write_batched;

/// The refcounts of an image opened for writing.
pub(super) struct Rc {
    bits: u32,
    /// Refcounts in one refcount block.
    per_block: u64,
    table_off: u64,
    table_clusters: u64,
    table: Vec<u64>,
    blocks: Lru<Vec<u8>>,
    /// No cluster below this has a refcount of 0.
    hint: u64,
}

/// What an L2 entry replaced, to be released once the new entry is stored.
enum Old {
    Nothing,
    Cluster(u64),
    Compressed(u64),
}

/// An L2 entry to store.
struct Upd {
    l2_off: u64,
    idx: u64,
    e0: u64,
    e1: u64,
    old: Old,
}

/// The clusters `t` of a new refcount table (at least `least`) and the `b`
/// refcount blocks for the area they and itself make at cluster `start`: each
/// depends on the other. `None` when they do not settle.
fn settle_table(start: u64, least: u64, per_block: u64, per_cluster: u64) -> Option<(u64, u64)> {
    let first = start / per_block;
    let (mut t, mut b) = (least, 0u64);
    for _ in 0..64 {
        let last = (start + t + b - 1) / per_block;
        if last >= t * per_cluster {
            t = (last + 1).div_ceil(per_cluster);
        } else if last - first + 1 > b {
            b = last - first + 1;
        } else {
            return Some((t, b));
        }
    }
    None
}

impl Rc {
    pub(super) fn load(
        f: &ImgFile,
        hdr: &[u8],
        order: u32,
        cs: u64,
        file_len: u64,
    ) -> io::Result<Rc> {
        let off = be64(hdr, 48);
        let clusters = u64::from(be32(hdr, 56));
        let bytes = clusters * cs;
        if clusters == 0
            || bytes > MAX_REFTABLE
            || off == 0
            || !off.is_multiple_of(cs)
            || off.saturating_add(bytes) > file_len
        {
            return Err(bad(FMT, "the refcount table is outside the file"));
        }
        let mut raw = vec![0u8; bytes as usize];
        f.read_exact_at(off, &mut raw)?;
        let bits = 1u32 << order;
        Ok(Rc {
            bits,
            per_block: cs * 8 / u64::from(bits),
            table_off: off,
            table_clusters: clusters,
            table: (0..raw.len() / 8).map(|i| be64(&raw, i * 8)).collect(),
            blocks: Lru::new(((2 << 20) / cs).clamp(4, 64) as usize),
            hint: 0,
        })
    }
}

/// The refcount `i` of a refcount block.
fn entry_of(block: &[u8], bits: u32, i: u64) -> u64 {
    let at = (i * u64::from(bits) / 8) as usize;
    match bits {
        1 | 2 | 4 => {
            let shift = (i * u64::from(bits)) % 8;
            u64::from(block[at] >> shift) & ((1 << bits) - 1)
        }
        8 => u64::from(block[at]),
        16 => u64::from(u16::from_be_bytes([block[at], block[at + 1]])),
        32 => u64::from(be32(block, at)),
        _ => be64(block, at),
    }
}

/// Stores refcount `i` in a refcount block; gives the bytes it changed.
fn store_entry(block: &mut [u8], bits: u32, i: u64, v: u64) -> (usize, usize) {
    let at = (i * u64::from(bits) / 8) as usize;
    match bits {
        1 | 2 | 4 => {
            let shift = (i * u64::from(bits)) % 8;
            let mask = (((1u16 << bits) - 1) as u8) << shift;
            block[at] = (block[at] & !mask) | ((v as u8) << shift & mask);
            (at, 1)
        }
        8 => {
            block[at] = v as u8;
            (at, 1)
        }
        16 => {
            block[at..at + 2].copy_from_slice(&(v as u16).to_be_bytes());
            (at, 2)
        }
        32 => {
            block[at..at + 4].copy_from_slice(&(v as u32).to_be_bytes());
            (at, 4)
        }
        _ => {
            block[at..at + 8].copy_from_slice(&v.to_be_bytes());
            (at, 8)
        }
    }
}

fn no_rc() -> io::Error {
    bad(FMT, "the image was opened read-only")
}

impl Q {
    // `rc` is there whenever the image was opened for writing, and only the
    // write paths ask: the error of the two below guards that invariant.
    fn rc_ref(&mut self) -> io::Result<&mut Rc> {
        self.rc
            .as_mut()
            .ok_or_else(no_rc)
    }

    /// The offset and cache slot of refcount block `blk`, `None` when the
    /// image has no such block.
    fn rc_block(&mut self, blk: u64) -> io::Result<Option<u64>> {
        let cs = self.cs;
        let Q { f, rc, .. } = self;
        let rc = rc
            .as_mut()
            .ok_or_else(no_rc)?;
        let Some(&entry) = rc.table.get(blk as usize) else {
            return Ok(None);
        };
        let off = entry & !0x1ff;
        if off == 0 {
            return Ok(None);
        }
        if !off.is_multiple_of(cs) {
            return Err(bad(FMT, "a refcount block is not aligned"));
        }
        if rc.blocks.get(off).is_none() {
            let mut b = vec![0u8; cs as usize];
            f.read_exact_at(off, &mut b)
                .map_err(|_| bad(FMT, "a refcount block is outside the file"))?;
            rc.blocks.put(off, b);
        }
        Ok(Some(off))
    }

    fn rc_get(&mut self, idx: u64) -> io::Result<u64> {
        let (bits, per_block) = {
            let rc = self.rc_ref()?;
            (rc.bits, rc.per_block)
        };
        let Some(off) = self.rc_block(idx / per_block)? else {
            return Ok(0);
        };
        let block = self.rc_ref()?.blocks.get(off);
        block
            .map(|b| entry_of(b, bits, idx % per_block))
            .ok_or_else(|| bad(FMT, "a refcount block cannot be cached"))
    }

    /// Sets the refcount of cluster `idx` (its block must exist) and
    /// writes the changed bytes.
    fn rc_set(&mut self, idx: u64, v: u64) -> io::Result<()> {
        let (bits, per_block) = {
            let rc = self.rc_ref()?;
            (rc.bits, rc.per_block)
        };
        if bits < 64 && v >> bits != 0 {
            return Err(bad(FMT, "a reference count would overflow"));
        }
        let off = self
            .rc_block(idx / per_block)?
            .ok_or_else(|| bad(FMT, "the refcount block of a cluster is missing"))?;
        let Q { f, rc, .. } = self;
        let block = rc
            .as_mut()
            .and_then(|rc| rc.blocks.get(off))
            .ok_or_else(|| bad(FMT, "a refcount block cannot be cached"))?;
        let (at, len) = store_entry(block, bits, idx % per_block, v);
        f.write_all_at(off + at as u64, &block[at..at + len])?;
        self.unsynced = true;
        Ok(())
    }

    /// Flushes what was written, when something was.
    pub(super) fn sync(&mut self) -> io::Result<()> {
        if self.unsynced {
            self.f.sync()?;
            if let Some(d) = &self.data {
                d.sync()?;
            }
            self.unsynced = false;
        }
        Ok(())
    }

    /// Lowers the refcount of the cluster at `host`.
    fn free_cluster(&mut self, host: u64) -> io::Result<()> {
        let idx = host >> self.bits;
        let r = self.rc_get(idx)?;
        if r == 0 {
            return Err(bad(FMT, "a cluster is freed that has no reference"));
        }
        self.rc_set(idx, r - 1)?;
        let rc = self.rc_ref()?;
        rc.hint = rc.hint.min(idx);
        Ok(())
    }

    /// Takes a free cluster: its refcount becomes 1 before anything is
    /// written to it. Gives its offset.
    fn alloc_cluster(&mut self) -> io::Result<u64> {
        // Each pass makes progress: the hint moves up, or a block or a table
        // is added. A free cluster is found by the end of the file at the
        // latest; refcounts that are all taken far past it are damage.
        let per_block = self.rc_ref()?.per_block;
        let budget = self.f.len()?.div_ceil(self.cs).saturating_add(per_block.saturating_mul(4)).saturating_add(1 << 16);
        for _ in 0..budget {
            let (hint, per_block, blocks) = {
                let rc = self.rc_ref()?;
                (rc.hint, rc.per_block, rc.table.len() as u64)
            };
            if hint >= 1 << (55 - self.bits) {
                return Err(bad(FMT, "the image has no room for more clusters"));
            }
            let blk = hint / per_block;
            if blk >= blocks {
                self.grow_table(blk)?;
                continue;
            }
            self.rc_ref()?.hint = hint + 1;
            if self.rc_block(blk)?.is_none() {
                // The block of this range does not exist yet: it is placed
                // in the first cluster of the range that is asked for.
                self.new_block(blk, hint)?;
                continue;
            }
            if self.rc_get(hint)? == 0 {
                self.rc_set(hint, 1)?;
                return Ok(hint << self.bits);
            }
        }
        Err(bad(FMT, "no free cluster was found"))
    }

    /// Makes refcount block `blk` in cluster `at` (inside its own range).
    fn new_block(&mut self, blk: u64, at: u64) -> io::Result<()> {
        let (bits, per_block) = {
            let rc = self.rc_ref()?;
            (rc.bits, rc.per_block)
        };
        let mut block = vec![0u8; self.cs as usize];
        store_entry(&mut block, bits, at % per_block, 1);
        let off = at << self.bits;
        self.f.write_all_at(off, &block)?;
        self.unsynced = true;
        self.sync()?;
        let table_at = self.rc_ref()?.table_off + blk * 8;
        self.f.write_all_at(table_at, &off.to_be_bytes())?;
        self.unsynced = true;
        let rc = self.rc_ref()?;
        rc.table[blk as usize] = off;
        rc.blocks.put(off, block);
        Ok(())
    }

    /// Makes the refcount table big enough for block `need`. The new table,
    /// and the refcount blocks that cover it, go behind everything the image
    /// uses; the header points to them once they are complete.
    fn grow_table(&mut self, need: u64) -> io::Result<()> {
        let cs = self.cs;
        let per_cluster = cs / 8;
        let (old_n, per_block, old_off, old_clusters, bits) = {
            let rc = self.rc_ref()?;
            (
                rc.table.len() as u64,
                rc.per_block,
                rc.table_off,
                rc.table_clusters,
                rc.bits,
            )
        };
        let start = (old_n * per_block).max(self.f.len()?.div_ceil(cs));
        let least = (need + 1).max(old_n * 2).div_ceil(per_cluster);
        let (t, b) = settle_table(start, least, per_block, per_cluster)
            .filter(|&(t, _)| t * cs <= MAX_REFTABLE)
            .ok_or_else(|| bad(FMT, "the refcount table cannot grow"))?;
        let first = start / per_block;
        // The blocks, with a count of 1 for every cluster of the new area.
        let mut blocks: Vec<Vec<u8>> = (0..b).map(|_| vec![0u8; cs as usize]).collect();
        for c in start..start + t + b {
            if let Some(block) = blocks.get_mut((c / per_block - first) as usize) {
                store_entry(block, bits, c % per_block, 1);
            }
        }
        let mut table = vec![0u8; (t * cs) as usize];
        // `settle_table` covers `start`, which is past the old table's blocks
        if self.rc_ref()?.table.len() as u64 > t * cs / 8 {
            return Err(bad(FMT, "the new refcount table is smaller than the old one"));
        }
        for (i, e) in self.rc_ref()?.table.iter().enumerate() {
            table[i * 8..i * 8 + 8].copy_from_slice(&e.to_be_bytes());
        }
        for (j, block) in blocks.iter().enumerate() {
            let off = (start + t + j as u64) << self.bits;
            self.f.write_all_at(off, block)?;
            let at = ((first + j as u64) * 8) as usize;
            table[at..at + 8].copy_from_slice(&off.to_be_bytes());
        }
        self.f.write_all_at(start << self.bits, &table)?;
        self.unsynced = true;
        self.sync()?;
        let mut hdr = [0u8; 12];
        hdr[..8].copy_from_slice(&(start << self.bits).to_be_bytes());
        hdr[8..].copy_from_slice(&(t as u32).to_be_bytes());
        self.f.write_all_at(48, &hdr)?;
        self.unsynced = true;
        self.sync()?;
        let new_off = start << self.bits;
        let rc = self.rc_ref()?;
        rc.table = (0..table.len() / 8).map(|i| be64(&table, i * 8)).collect();
        rc.table_off = new_off;
        rc.table_clusters = t;
        rc.blocks.clear();
        for c in 0..old_clusters {
            self.free_cluster(old_off + c * cs)?;
        }
        Ok(())
    }

    /// Before the first write: clears the auto-clear bits this program does
    /// not keep up to date (bitmaps), as the format asks.
    fn prepare_write(&mut self) -> io::Result<()> {
        if self.prepared {
            return Ok(());
        }
        let keep = if self.data.is_some() { AUTOCLEAR_RAW_DATA } else { 0 };
        let new = self.autoclear & keep;
        if self.version >= 3 && new != self.autoclear {
            self.f.write_all_at(88, &new.to_be_bytes())?;
            self.unsynced = true;
            self.sync()?;
            self.autoclear = new;
        }
        self.prepared = true;
        Ok(())
    }

    /// The L2 table that holds guest cluster `ci`, ready to be changed: it
    /// is made (or copied, when snapshots share it) first if need be.
    fn l2_for_write(&mut self, ci: u64) -> io::Result<u64> {
        let slot = (ci / self.l2n) as usize;
        let l1e = *self
            .l1
            .get(slot)
            .ok_or_else(|| bad(FMT, "a cluster is outside the L1 table"))?;
        let old = l1e & OFFSET_MASK;
        if old != 0 && l1e & COPIED != 0 {
            return Ok(old);
        }
        let table = if old == 0 {
            vec![0u8; self.cs as usize]
        } else {
            self.l2_table(old)?.clone()
        };
        let new = self.alloc_cluster()?;
        self.f.write_all_at(new, &table)?;
        self.unsynced = true;
        self.sync()?;
        self.f
            .write_all_at(self.l1_off + slot as u64 * 8, &(new | COPIED).to_be_bytes())?;
        self.unsynced = true;
        self.l1[slot] = new | COPIED;
        self.l2c.put(new, table);
        if old != 0 {
            self.sync()?;
            self.free_cluster(old)?;
        }
        Ok(new)
    }

    /// Writes bytes of the data file (or of this file) and notes it.
    fn write_data(&mut self, host: u64, bytes: &[u8]) -> io::Result<()> {
        self.data.as_ref().unwrap_or(&self.f).write_all_at(host, bytes)?;
        self.unsynced = true;
        Ok(())
    }

    /// Writes one piece of a cluster. A cluster that is stored here alone
    /// is written in place; anything else (unallocated, zero, compressed,
    /// shared with a snapshot, partly allocated) goes to a new cluster that
    /// holds the old content with the new bytes in it, and its L2 entry is
    /// left in `pend` for [`Q::commit`].
    fn write_piece(
        &mut self,
        ci: u64,
        inoff: usize,
        data: &[u8],
        pend: &mut Vec<Upd>,
    ) -> io::Result<()> {
        let e = self.entry(ci)?;
        let map = self.classify(&e)?;
        if let Map::Data { host, copied, sub } = map {
            let whole = sub.is_none_or(|(a, z)| a == u32::MAX && z == 0);
            if whole && (copied || self.data.is_some()) {
                return self.write_data(host + inoff as u64, data);
            }
        }
        let l2_off = self.l2_for_write(ci)?;
        let cs = self.cs as usize;
        let content = patched(cs, inoff, data, || self.read_cluster(ci))?;
        let host = if self.data.is_some() {
            ci << self.bits
        } else {
            self.alloc_cluster()?
        };
        self.write_data(host, &content)?;
        let old = match map {
            Map::Data { host: h, .. } | Map::Zero(h) if h != 0 && self.data.is_none() => {
                Old::Cluster(h)
            }
            Map::Compressed(e0) => Old::Compressed(e0),
            _ => Old::Nothing,
        };
        pend.push(Upd {
            l2_off,
            idx: e.idx,
            e0: host | COPIED,
            e1: if self.ext { 0xffff_ffff } else { 0 },
            old,
        });
        Ok(())
    }

    /// Stores the L2 entries of the clusters just written: after a flush
    /// (data and refcounts first), and frees what they replaced after a
    /// second one.
    fn commit(&mut self, pend: &[Upd]) -> io::Result<()> {
        if pend.is_empty() {
            return Ok(());
        }
        self.sync()?;
        let ent = self.ent;
        for run in pend.chunk_by(|a, b| a.l2_off == b.l2_off && b.idx == a.idx + 1) {
            let mut bytes = Vec::with_capacity(run.len() * ent as usize);
            for u in run {
                bytes.extend_from_slice(&u.e0.to_be_bytes());
                if self.ext {
                    bytes.extend_from_slice(&u.e1.to_be_bytes());
                }
            }
            let at = (run[0].idx * ent) as usize;
            self.f.write_all_at(run[0].l2_off + at as u64, &bytes)?;
            if let Some(t) = self.l2c.get(run[0].l2_off) {
                t[at..at + bytes.len()].copy_from_slice(&bytes);
            }
        }
        self.unsynced = true;
        if pend.iter().any(|u| !matches!(u.old, Old::Nothing)) {
            self.sync()?;
            for u in pend {
                match u.old {
                    Old::Nothing => {}
                    Old::Cluster(h) => self.free_cluster(h)?,
                    Old::Compressed(e0) => self.free_compressed(e0)?,
                }
            }
        }
        Ok(())
    }

    /// Lowers the refcount of every host cluster a compressed cluster uses.
    fn free_compressed(&mut self, e0: u64) -> io::Result<()> {
        let (off, len) = self.compressed_range(e0);
        // The first cluster is the header: a descriptor that names it is wrong,
        // and freeing it would hand it out again.
        if off < self.cs {
            return Err(bad(FMT, "a compressed cluster is damaged"));
        }
        for c in (off >> self.bits)..=((off + len as u64 - 1) >> self.bits) {
            self.free_cluster(c << self.bits)?;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        super::super::check_span("QCOW2", self.size, offset, buf.len())?;
        self.prepare_write()?;
        self.comp.clear();
        write_batched(
            self,
            offset,
            buf.len(),
            self.cs,
            |q, p, pend| q.write_piece(p.index, p.within as usize, &buf[p.range], pend),
            Self::commit,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refcount_widths() {
        for bits in [1u32, 2, 4, 8, 16, 32, 64] {
            let mut block = vec![0u8; 64];
            let max = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let n = 64 * 8 / u64::from(bits);
            for i in 0..n {
                store_entry(&mut block, bits, i, if i % 3 == 0 { max } else { 1 });
            }
            for i in 0..n {
                let want = if i % 3 == 0 { max } else { 1 };
                assert_eq!(entry_of(&block, bits, i), want, "bits {bits} entry {i}");
            }
            store_entry(&mut block, bits, 1, 0);
            assert_eq!(entry_of(&block, bits, 1), 0);
            assert_eq!(entry_of(&block, bits, 0), max);
        }
    }

    #[test]
    fn sub_byte_entries_are_least_significant_first() {
        let mut block = vec![0u8; 8];
        store_entry(&mut block, 1, 0, 1);
        store_entry(&mut block, 1, 3, 1);
        assert_eq!(block[0], 0b0000_1001);
        store_entry(&mut block, 4, 3, 0xa);
        assert_eq!(block[1], 0xa0);
    }
}
