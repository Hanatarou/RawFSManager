//! VMDK writes. A FLAT extent is written in place. In a hosted sparse extent
//! a grain that is not there yet is written whole (with the parent's data
//! around the new bytes) at the end of the file, and only after a flush does
//! the grain table entry point to it, then the redundant grain table; a
//! grain table that is not there yet is zero-filled, flushed, and then put in
//! the grain directory (and the redundant one). A power cut leaves the old
//! state, or grains nothing points to. The `CID` changes on the first write
//! (so differencing disks made from this one are known to be stale).

use super::capacity;
use super::sparse::{Flavor, Sparse};
use super::super::imgio::patched;
use super::{Access, Disk, Extent, FMT, Kind, NO_PARENT, SECTOR, extent_index};
use crate::container::imgio::{bad, random_u32, read_full};
use crate::container::{Container, read_only};
use crate::disk::le32;
use std::io;

/// Grains written before one flush and one round of table updates.
use crate::container::imgio::write_batched;

/// A grain table entry to store.
struct Upd {
    l1: u64,
    l2: u64,
    gt: u64,
    value: u32,
}

impl Sparse {
    /// Why this extent cannot be written, if it cannot.
    pub(super) fn why_read_only(&self) -> Option<io::Error> {
        if self.compressed {
            return Some(read_only("VMDK (streamOptimized)"));
        }
        match (self.flavor, self.version) {
            (Flavor::Hosted, 1 | 2) => None,
            (Flavor::Hosted, _) => Some(bad(
                FMT,
                "version 3 sparse extents (they belong to change tracking) are read-only here",
            )),
            _ => Some(bad(FMT, "vmfsSparse and seSparse extents are read-only here")),
        }
    }

    pub(super) fn sync(&mut self) -> io::Result<()> {
        if self.unsynced {
            self.file.sync()?;
            self.unsynced = false;
        }
        Ok(())
    }

    /// Takes `n` sectors at the end of the file; the next grain stays aligned.
    fn alloc_sectors(&mut self, n: u64) -> io::Result<u64> {
        let s = self.next_free;
        if s.checked_add(n).is_none_or(|e| e > u64::from(u32::MAX)) {
            return Err(bad(FMT, "the sparse extent is full (its offsets are 32 bits)"));
        }
        self.next_free = (s + n).div_ceil(self.grain) * self.grain;
        Ok(s)
    }

    /// Refuses to write `n` sectors at `at`, an offset read from the file,
    /// unless they are a part of the extent: sector 0 and 1 hold its header,
    /// and nothing lies past the last allocated sector.
    fn check_allocated(&self, at: u64, n: u64) -> io::Result<()> {
        if at <= 1 || at.checked_add(n).is_none_or(|end| end > self.next_free) {
            return Err(bad(FMT, "a grain or table offset lies outside the extent"));
        }
        Ok(())
    }

    /// A zero-filled grain table; its sector.
    fn new_table(&mut self) -> io::Result<u64> {
        let sectors = (self.gtes * 4).div_ceil(SECTOR);
        let at = self.alloc_sectors(sectors)?;
        self.file.write_all_at(at * SECTOR, &vec![0u8; (sectors * SECTOR) as usize])?;
        self.unsynced = true;
        Ok(at)
    }

    /// The grain table of directory slot `l1`, made when it is not there.
    fn ensure_table(&mut self, l1: u64) -> io::Result<u64> {
        let cur = self.table_sector(l1)?;
        if cur != 0 {
            return Ok(cur);
        }
        let new = self.new_table()?;
        let redundant = if self.rgd_off != 0 { self.new_table()? } else { 0 };
        // tables first, then the directories that lead to them
        self.sync()?;
        self.file
            .write_all_at(self.gd_off * SECTOR + l1 * 4, &(new as u32).to_le_bytes())?;
        self.gd[l1 as usize] = new;
        if self.rgd_off != 0 {
            self.file
                .write_all_at(self.rgd_off * SECTOR + l1 * 4, &(redundant as u32).to_le_bytes())?;
            self.rgd[l1 as usize] = redundant;
        }
        self.unsynced = true;
        Ok(new)
    }

    /// Writes bytes of this extent (`rel` bytes from its start). Grains that
    /// are not allocated are filled from `parent` (at `base + position`).
    pub(super) fn write(
        &mut self,
        rel: u64,
        data: &[u8],
        parent: Option<&dyn Container>,
        base: u64,
    ) -> io::Result<()> {
        let gb = self.grain_bytes();
        write_batched(
            self,
            rel,
            data.len(),
            gb,
            |w, p, pend| w.write_piece(p.index, p.within, &data[p.range], parent, base, pend),
            Self::commit,
        )
    }

    fn write_piece(
        &mut self,
        g: u64,
        inoff: u64,
        data: &[u8],
        parent: Option<&dyn Container>,
        base: u64,
        pend: &mut Vec<Upd>,
    ) -> io::Result<()> {
        let (l1, l2) = (g / self.gtes, g % self.gtes);
        let sector = self.table_sector(l1)?;
        let cur = if sector == 0 {
            0
        } else {
            le32(self.table(sector)?, (l2 * 4) as usize)
        };
        // 1 marks a zeroed grain where the extent has that feature
        if cur != 0 && !(cur == 1 && self.zero_grain) {
            // already allocated: in place
            self.check_allocated(u64::from(cur), self.grain)?;
            self.file.write_all_at(u64::from(cur) * SECTOR + inoff, data)?;
            self.unsynced = true;
            return Ok(());
        }
        let gt = self.ensure_table(l1)?;
        let gb = self.grain_bytes();
        let capacity = self.capacity;
        let content = patched(gb as usize, inoff as usize, data, || {
            let mut c = vec![0u8; gb as usize];
            if let (0, Some(p)) = (cur, parent) {
                // the part of the grain that lies inside this extent
                let inside = (capacity * SECTOR).saturating_sub(g * gb).min(gb) as usize;
                let got = read_full(p, base + g * gb, &mut c[..inside])?;
                c[got..inside].fill(0);
            }
            Ok(c)
        })?;
        let at = self.alloc_sectors(self.grain)?;
        self.file.write_all_at(at * SECTOR, &content)?;
        self.unsynced = true;
        pend.push(Upd {
            l1,
            l2,
            gt,
            value: at as u32,
        });
        Ok(())
    }

    /// Stores the grain table entries of the grains just written: after a
    /// flush (the grains first), in the grain tables, then in the redundant
    /// ones.
    fn commit(&mut self, pend: &[Upd]) -> io::Result<()> {
        if pend.is_empty() {
            return Ok(());
        }
        self.sync()?;
        let redundant = self.rgd_off != 0;
        for second in [false, true] {
            if second && !redundant {
                break;
            }
            for run in pend.chunk_by(|a, b| a.l1 == b.l1 && b.l2 == a.l2 + 1) {
                let table = if second {
                    self.rgd.get(run[0].l1 as usize).copied().unwrap_or(0)
                } else {
                    run[0].gt
                };
                if table != 0 {
                    self.check_allocated(table, (self.gtes * 4).div_ceil(SECTOR))?;
                    let bytes: Vec<u8> = run
                        .iter()
                        .flat_map(|u| u.value.to_le_bytes())
                        .collect();
                    let at = (run[0].l2 * 4) as usize;
                    self.file.write_all_at(table * SECTOR + at as u64, &bytes)?;
                    if !second {
                        self.table(table)?[at..at + bytes.len()].copy_from_slice(&bytes);
                    }
                }
            }
        }
        self.unsynced = true;
        self.sync()?;
        Ok(())
    }
}

impl Extent {
    fn why_read_only(&self) -> Option<io::Error> {
        if self.access != Access::Rw {
            return Some(bad(FMT, "an extent is marked read-only or not accessible"));
        }
        match &self.kind {
            Kind::Zero => Some(bad(FMT, "a ZERO extent cannot hold data")),
            Kind::NoAccess => Some(bad(FMT, "an extent is not accessible (NOACCESS)")),
            Kind::Flat { .. } => None,
            Kind::Sparse(sp) => sp.why_read_only(),
        }
    }
}

impl Disk {
    /// Gives the disk a new `CID` before its first write, as VMware does, so
    /// that a differencing disk made from the old state no longer matches.
    fn change_cid(&mut self) -> io::Result<()> {
        if self.cid_changed {
            return Ok(());
        }
        if let Some(slot) = &mut self.cid {
            let mask = u32::MAX >> (32 - 4 * slot.digits.min(8));
            let mut new = random_u32() & mask;
            for _ in 0..8 {
                if new != slot.cid && new != NO_PARENT && new != 0 {
                    break;
                }
                new = random_u32() & mask;
            }
            if new == slot.cid || new == NO_PARENT || new == 0 {
                new = (slot.cid ^ 1) & mask;
            }
            let digits = slot.digits as usize;
            slot.file.write_all_at(slot.at, format!("{new:0digits$x}").as_bytes())?;
            slot.file.sync()?;
            slot.cid = new;
        }
        self.cid_changed = true;
        Ok(())
    }

    pub(super) fn write(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        crate::container::check_span("VMDK", capacity(&self.exts), offset, buf.len())?;
        let end = offset + buf.len() as u64;
        if buf.is_empty() {
            return Ok(());
        }
        // all or nothing: every extent the write touches must take it
        let mut pos = offset;
        while pos < end {
            let e = &self.exts[extent_index(&self.exts, pos)];
            if let Some(err) = e.why_read_only() {
                return Err(err);
            }
            pos = (e.start + e.sectors) * SECTOR;
        }
        self.change_cid()?;
        let Disk { exts, parent, .. } = self;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let i = extent_index(exts, pos);
            let e = &mut exts[i];
            let base = e.start * SECTOR;
            let rel = pos - base;
            let n = (buf.len() - done).min((e.sectors * SECTOR - rel) as usize);
            let chunk = &buf[done..done + n];
            match &mut e.kind {
                Kind::Flat { file, offset } => file.write_all_at(*offset * SECTOR + rel, chunk)?,
                Kind::Sparse(sp) => sp.write(rel, chunk, parent.as_deref(), base)?,
                // refused above, before anything was written
                Kind::Zero | Kind::NoAccess => return Err(bad(FMT, "an extent cannot be written")),
            }
            done += n;
        }
        Ok(())
    }

    pub(super) fn sync(&mut self) -> io::Result<()> {
        for e in &mut self.exts {
            match &mut e.kind {
                Kind::Flat { file, .. } => file.sync()?,
                Kind::Sparse(sp) => sp.sync()?,
                Kind::Zero | Kind::NoAccess => {}
            }
        }
        if let Some(c) = &self.cid {
            c.file.sync()?;
        }
        Ok(())
    }
}
