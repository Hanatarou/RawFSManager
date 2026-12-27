//! A logical volume as a [`DiskSource`]: segments of linear and striped
//! areas, mirrors (legacy and raid1), thin volumes and the layered types
//! (snapshots, cache, writecache, integrity) of the sibling modules.
//!
//! Reads go through whatever the metadata says; writes pass data through to
//! the same places and never change any LVM or dm-thin metadata:
//!
//! - linear and striped: data goes to the physical extents;
//! - raid0, raid4, raid5, raid6 and raid10: see `raid`;
//! - mirror and raid1: data goes to every leg (a leg that is missing, failed
//!   or not in sync makes the volume read-only); a raid1 write is marked in
//!   its bitmap and superblocks (`raid::Marks`), the log of a legacy mirror
//!   is not modified;
//! - thin: data goes only into blocks that already have a data block and
//!   belong to this device alone. A write that needs a new mapping (an
//!   unmapped block) or that touches a block shared with a snapshot is
//!   refused with `FsError::WriteRefused` before anything is written,
//!   because the dm-thin metadata is a transactional btree that can only be
//!   changed together with its space maps and commit, and no `thin_check`
//!   exists here to judge the result.

use crate::vdev_lvm::snap::shared_value;
use crate::disk::chunk_pieces;
use crate::sync_util::unpoisoned;
use super::snap::to_io;
use super::text::{LvDef, Seg, SegKind};
use super::raid::RaidMap;
use super::raid::Marks;
use super::thin::{ThinDev, ThinPool};
use super::{Dev, Vg, dev_flush, dev_read, dev_write, share};
use crate::disk::DiskSource;
use crate::fs_core::{FsError, Result};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Deepest chain of logical volumes built on logical volumes.
pub(crate) const MAX_NEST: usize = 8;
/// Logical volumes one open may build, nested ones included.
use super::raid::{Sb, out_of_sync, trusted};
const MAX_BUILDS: u32 = 4096;

fn corrupt(detail: impl std::fmt::Display) -> FsError {
    FsError::Corrupt(format!("LVM2: {detail}"))
}

/// "linear", "striped", "mirror", "raid1", "thin", the type of a raid
/// volume (`raid5_ls`...) or "other".
pub fn kind_name(lv: &LvDef) -> String {
    match lv.segments.first().map(|s| &s.kind) {
        Some(SegKind::Striped { areas, .. }) if areas.len() == 1 => "linear",
        Some(SegKind::Striped { .. }) => "striped",
        Some(SegKind::Mirror { .. }) => "mirror",
        Some(SegKind::Raid1 { .. }) => "raid1",
        Some(SegKind::Thin { .. }) => "thin",
        Some(SegKind::RaidN(r)) => r.ty.as_str(),
        Some(SegKind::Snapshot { .. }) => "snapshot",
        Some(SegKind::Ext { ty, .. }) => ty.as_str(),
        Some(SegKind::Vdo { .. }) => "vdo",
        _ => "other",
    }
    .to_string()
}


/// A run of bytes of a device (a physical volume or a lower logical volume).
#[derive(Clone)]
pub(super) struct Area {
    pub(super) dev: Option<Dev>,
    off: u64,
}

impl Area {
    /// The bytes of `dev` from `off` on.
    pub(super) fn of(dev: Dev, off: u64) -> Area {
        Area { dev: Some(dev), off }
    }

    fn at(&self, rel: u64) -> io::Result<(&Dev, u64)> {
        match &self.dev {
            Some(d) => Ok((d, self.off.checked_add(rel).ok_or_else(|| io::Error::other("LVM2: offset overflow"))?)),
            None => Err(io::Error::other(
                "LVM2: this part of the logical volume is on a physical volume that is missing",
            )),
        }
    }

    pub(super) fn read(&self, rel: u64, buf: &mut [u8]) -> io::Result<()> {
        let (d, at) = self.at(rel)?;
        dev_read(d, at, buf)
    }

    pub(super) fn write(&self, rel: u64, buf: &[u8]) -> io::Result<()> {
        let (d, at) = self.at(rel)?;
        dev_write(d, at, buf)
    }
}

/// A thin volume: virtual blocks of the pool's data block size.
struct ThinMap {
    pool: Arc<ThinPool>,
    dev: ThinDev,
    name: String,
    /// Start of the segment inside the volume (the virtual address of its
    /// first byte).
    seg_start: u64,
    /// Read-only LV that supplies the blocks never written, and its size.
    origin: Option<(Dev, u64)>,
}

impl ThinMap {
    fn read(&self, rel: u64, buf: &mut [u8]) -> io::Result<()> {
        let bb = self.pool.block_bytes();
        let mut va = self.seg_start + rel;
        let mut done = 0;
        while done < buf.len() {
            let (blk, within) = (va / bb, va % bb);
            let take = ((bb - within) as usize).min(buf.len() - done);
            let out = &mut buf[done..done + take];
            match self.pool.map(&self.dev, blk).map_err(to_io)? {
                Some(m) => self.pool.read_data(m.data_block, within, out)?,
                None => match &self.origin {
                    // Blocks never written read from the external origin
                    // (zeros past its end).
                    Some((o, size)) if va < *size => {
                        let n = ((*size - va) as usize).min(take);
                        dev_read(o, va, &mut out[..n])?;
                        out[n..].fill(0);
                    }
                    _ => out.fill(0),
                },
            }
            done += take;
            va += take as u64;
        }
        Ok(())
    }

    /// Whether `len` bytes at `rel` may be written: every block they touch
    /// must have a data block of its own.
    fn check_write(&self, rel: u64, len: usize) -> Result<()> {
        let bb = self.pool.block_bytes();
        let first = (self.seg_start + rel) / bb;
        let last = (self.seg_start + rel + len as u64 - 1) / bb;
        for blk in first..=last {
            match self.pool.map(&self.dev, blk)? {
                None => {
                    return Err(FsError::WriteRefused(format!(
                        "LVM2: thin volume '{}' block {blk} has no data block yet; writing it would change pool metadata, so it is not written",
                        self.name
                    )));
                }
                Some(m) => {
                    if let Some(why) = self.pool.exclusive(&self.dev, &m)? {
                        return Err(FsError::WriteRefused(format!(
                            "LVM2: thin volume '{}' block {blk} is shared with a snapshot ({why}); copying it would change pool metadata, so it is not written",
                            self.name
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn write(&self, rel: u64, buf: &[u8]) -> Result<()> {
        let bb = self.pool.block_bytes();
        let mut va = self.seg_start + rel;
        let mut done = 0;
        while done < buf.len() {
            let (blk, within) = (va / bb, va % bb);
            let take = ((bb - within) as usize).min(buf.len() - done);
            // Looked up again, and checked again, right before the write.
            let m = self
                .pool
                .map(&self.dev, blk)?
                .ok_or_else(|| FsError::WriteRefused("LVM2: thin block lost its mapping".into()))?;
            self.pool.write_data(m.data_block, within, &buf[done..done + take])?;
            done += take;
            va += take as u64;
        }
        Ok(())
    }
}

enum Kind {
    Linear(Area),
    Striped { areas: Vec<Area>, chunk: u64 },
    /// Legs in the order they are read; all of them are written.
    /// The copies, and what a raid1 records while it is written.
    Mirror(Vec<Area>, Option<Box<Marks>>),
    Thin(ThinMap),
    /// raid0, raid4, raid5, raid6 and raid10 (see `raid`).
    Raid(Box<RaidMap>),
    /// Snapshots, cache, writecache and integrity (`vdev_lvm_snap.rs` and
    /// its siblings).
    Ext(Box<dyn super::snap::Layer>),
    Zero,
    Error,
}

/// Walks `len` bytes at `rel` of `n` striped areas: the area, the place in it
/// and the part of the buffer of every piece.
fn striped_pieces(
    n: usize,
    chunk: u64,
    rel: u64,
    len: usize,
    mut f: impl FnMut(usize, u64, std::ops::Range<usize>) -> io::Result<()>,
) -> io::Result<()> {
    let n = n as u64;
    for (rel, part) in chunk_pieces(rel, len, chunk) {
        let (c, within) = (rel / chunk, rel % chunk);
        f((c % n) as usize, (c / n) * chunk + within, part)?;
    }
    Ok(())
}

struct MapSeg {
    start: u64,
    len: u64,
    kind: Kind,
}

impl Drop for MapSeg {
    fn drop(&mut self) {
        // A failure leaves a mirror marked, which is what it must be then.
        if matches!(self.kind, Kind::Mirror(_, Some(_))) {
            let _ = self.settle();
        }
    }
}

impl MapSeg {
    /// Flushes the copies of a mirror, then takes its records back.
    fn settle(&self) -> io::Result<()> {
        let Kind::Mirror(legs, marks) = &self.kind else { return Ok(()) };
        for a in legs {
            flush_area(a)?;
        }
        match marks {
            Some(m) => m.end(),
            None => Ok(()),
        }
    }

    fn read(&self, rel: u64, buf: &mut [u8]) -> io::Result<()> {
        match &self.kind {
            Kind::Linear(a) => a.read(rel, buf),
            Kind::Striped { areas, chunk } => {
                striped_pieces(areas.len(), *chunk, rel, buf.len(), |k, at, piece| areas[k].read(at, &mut buf[piece]))
            }
            Kind::Mirror(legs, _) => {
                let mut last = io::Error::other("LVM2: mirror without legs");
                for l in legs {
                    match l.read(rel, buf) {
                        Ok(()) => return Ok(()),
                        Err(e) => last = e,
                    }
                }
                Err(last)
            }
            Kind::Thin(t) => t.read(rel, buf),
            Kind::Raid(r) => r.read(rel, buf),
            Kind::Ext(l) => l.read(rel, buf),
            Kind::Zero => {
                buf.fill(0);
                Ok(())
            }
            Kind::Error => Err(io::Error::other("LVM2: this part of the logical volume is an error segment")),
        }
    }

    /// Checks that a write of `len` bytes at `rel` would be accepted.
    fn check_write(&self, rel: u64, len: usize) -> Result<()> {
        match &self.kind {
            Kind::Linear(a) => a.at(rel).map(|_| ()).map_err(FsError::Io),
            Kind::Striped { areas, chunk } => striped_pieces(areas.len(), *chunk, rel, len, |k, at, _| {
                areas[k].at(at).map(|_| ())
            })
            .map_err(FsError::Io),
            Kind::Mirror(legs, _) => {
                for l in legs {
                    l.at(rel).map_err(FsError::Io)?;
                }
                Ok(())
            }
            Kind::Thin(t) => t.check_write(rel, len),
            Kind::Raid(r) => r.check_write(),
            Kind::Ext(l) => l.check_write(rel, len),
            Kind::Zero | Kind::Error => Err(FsError::WriteRefused(
                "LVM2: this part of the logical volume cannot be written (zero or error segment)".into(),
            )),
        }
    }

    fn write(&self, rel: u64, buf: &[u8]) -> Result<()> {
        match &self.kind {
            Kind::Linear(a) => a.write(rel, buf).map_err(FsError::Io),
            Kind::Striped { areas, chunk } => {
                striped_pieces(areas.len(), *chunk, rel, buf.len(), |k, at, piece| areas[k].write(at, &buf[piece]))
                    .map_err(FsError::Io)
            }
            Kind::Mirror(legs, marks) => {
                if let Some(m) = marks {
                    m.begin(rel, rel + buf.len() as u64).map_err(FsError::Io)?;
                }
                for l in legs {
                    l.write(rel, buf).map_err(|e| {
                        if let Some(m) = marks {
                            m.fail();
                        }
                        FsError::Io(e)
                    })?;
                }
                Ok(())
            }
            Kind::Thin(t) => t.write(rel, buf),
            Kind::Raid(r) => r.write(rel, buf),
            Kind::Ext(l) => l.write(rel, buf),
            Kind::Zero | Kind::Error => Err(FsError::WriteRefused("LVM2: this part of the logical volume cannot be written (zero or error segment)".into())),
        }
    }
}

/// What the `_rmeta_` volumes say of the legs of a raid1.
struct Legs {
    ranks: Vec<(bool, u64)>,
    differ: Option<&'static str>,
    metas: Vec<LvSource>,
}

/// A logical volume.
pub struct LvSource {
    name: String,
    size: u64,
    segs: Vec<MapSeg>,
    writable: bool,
}

impl LvSource {
    /// A volume that is one layered segment of `size` bytes.
    pub(crate) fn from_layer(name: String, size: u64, writable: bool, l: Box<dyn super::snap::Layer>) -> LvSource {
        LvSource { name, size, segs: vec![MapSeg { start: 0, len: size, kind: Kind::Ext(l) }], writable }
    }

    /// The pieces (segment index, offset inside the segment, from, to) that
    /// `len` bytes at `offset` fall in.
    fn pieces(&self, offset: u64, len: usize) -> Vec<(usize, u64, usize, usize)> {
        let mut out = Vec::new();
        let (mut pos, mut done) = (offset, 0usize);
        let mut i = self.segs.partition_point(|s| s.start + s.len <= offset);
        while done < len && i < self.segs.len() {
            let s = &self.segs[i];
            let take = ((s.start + s.len - pos) as usize).min(len - done);
            out.push((i, pos - s.start, done, done + take));
            done += take;
            pos += take as u64;
            i += 1;
        }
        out
    }

    /// Writes `data` at `offset`, or refuses with `FsError::WriteRefused`
    /// before writing anything when any part of it would need a change of
    /// the metadata (see the module documentation).
    pub fn try_write(&self, offset: u64, data: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(FsError::WriteRefused(format!("LVM2: logical volume '{}' is open read-only", self.name)));
        }
        if data.is_empty() {
            return Ok(());
        }
        if offset.checked_add(data.len() as u64).is_none_or(|e| e > self.size) {
            return Err(FsError::Io(io::Error::new(io::ErrorKind::WriteZero, "write past the end of the logical volume")));
        }
        let pieces = self.pieces(offset, data.len());
        for &(i, rel, a, b) in &pieces {
            self.segs[i].check_write(rel, b - a)?;
        }
        for &(i, rel, a, b) in &pieces {
            self.segs[i].write(rel, &data[a..b])?;
        }
        Ok(())
    }
}

impl DiskSource for LvSource {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = crate::container::read_len(self.size, offset, buf.len());
        if n == 0 {
            return Ok(0);
        }
        for (i, rel, a, b) in self.pieces(offset, n) {
            self.segs[i].read(rel, &mut buf[a..b])?;
        }
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "source opened read-only"));
        }
        self.try_write(offset, buf).map_err(to_io)?;
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        for s in &self.segs {
            match &s.kind {
                Kind::Linear(a) => flush_area(a)?,
                Kind::Striped { areas, .. } => {
                    for a in areas {
                        flush_area(a)?;
                    }
                }
                Kind::Mirror(..) => s.settle()?,
                Kind::Thin(t) => t.pool.flush()?,
                Kind::Raid(r) => r.settle()?,
                Kind::Ext(l) => l.flush()?,
                Kind::Zero | Kind::Error => {}
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

fn flush_area(a: &Area) -> io::Result<()> {
    match &a.dev {
        Some(d) => dev_flush(d),
        None => Ok(()),
    }
}

impl Vg {
    /// The logical volume `name` as a block device. With `writable` the
    /// volume group must be whole (no physical volume missing or stale) and
    /// the volume must be one whose data can be written without touching
    /// metadata; otherwise `FsError::WriteRefused` says why.
    pub fn open_lv(&self, name: &str, writable: bool) -> Result<LvSource> {
        if writable
            && let Some(e) = self.write_blocker()
        {
            return Err(e);
        }
        self.budget.store(MAX_BUILDS, Ordering::Relaxed);
        self.build(name, writable, 0)
    }

    pub(super) fn build(&self, name: &str, writable: bool, depth: usize) -> Result<LvSource> {
        let left = self.budget.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        if depth > MAX_NEST || left.is_err() {
            return Err(corrupt("logical volumes are nested too deep"));
        }
        let lv = self
            .meta
            .lv(name)
            .ok_or_else(|| FsError::NotFound(format!("LVM2: the logical volume '{name}' does not exist")))?;
        let ext = self.meta.extent_size * 512;
        let over = || corrupt("logical volume too large");
        let mut segs = Vec::new();
        for s in &lv.segments {
            let start = s.start.checked_mul(ext).ok_or_else(over)?;
            let len = s.count.checked_mul(ext).ok_or_else(over)?;
            let kind = self.segment_kind(name, s, (start, len), writable, depth)?;
            segs.push(MapSeg { start, len, kind });
        }
        let size = lv.extents().checked_mul(ext).ok_or_else(over)?;
        let plain = LvSource { name: name.to_string(), size, segs, writable };
        super::snap::wrap_origin(self, name, plain, writable, depth)
    }

    /// The mapping of one segment of `name`, at `start` of the volume.
    fn segment_kind(&self, name: &str, s: &Seg, (start, len): (u64, u64), writable: bool, depth: usize) -> Result<Kind> {
        Ok(match &s.kind {
            SegKind::Striped { stripe_size, areas } => self.striped_kind(name, s.count, (*stripe_size, areas), writable, depth)?,
            SegKind::Mirror { legs, .. } => {
                let mut v = Vec::new();
                for (n, first) in legs {
                    v.push(self.area(n, *first, s.count, writable, depth)?);
                }
                Kind::Mirror(v, None)
            }
            SegKind::Raid1 { images, metas } => self.raid1_kind(name, s.count, (images, metas), writable, depth)?,
            SegKind::Thin { pool, device_id, external_origin, .. } => self.thin_kind(name, start, (pool, *device_id, external_origin.as_deref()), writable, depth)?,
            SegKind::RaidN(r) => Kind::Raid(Box::new(self.build_raid(name, s.start, len, r, writable, depth)?)),
            SegKind::Vdo { pool, offset } => {
                let data = self.vdo_data(pool)?;
                let src = self.build(&data, writable, depth + 1)?;
                let (d, off) = self.vdo_open(pool, *offset, share(Box::new(src)), writable)?;
                Kind::Linear(Area { dev: Some(d), off })
            }
            SegKind::VdoPool { .. } => return Err(FsError::Unsupported("LVM2: a VDO pool holds no filesystem".into())),
            SegKind::Zero => Kind::Zero,
            SegKind::Error => Kind::Error,
            SegKind::ThinPool { .. } => return Err(FsError::Unsupported("LVM2: a thin pool holds no filesystem".into())),
            SegKind::Snapshot { origin, cow, chunk_size, merging } => Kind::Ext(super::snap::build_snapshot(
                self,
                name,
                super::snap::SnapSeg { origin, cow, chunk_sectors: *chunk_size, merging: *merging },
                start,
                writable,
                depth,
            )?),
            SegKind::Ext { ty, sec } => Kind::Ext(self.build_ext(name, ty, sec, len, writable, depth)?),
            SegKind::Other(t) => {
                return Err(FsError::Unsupported(format!("LVM2: logical volume '{name}' is of type {t}, which is not supported")));
            }
        })
    }

    fn striped_kind(
        &self,
        name: &str,
        count: u64,
        (stripe_size, areas): (u64, &[(String, u64)]),
        writable: bool,
        depth: usize,
    ) -> Result<Kind> {
        let over = || corrupt("logical volume too large");
        let n = areas.len() as u64;
        if !count.is_multiple_of(n) {
            return Err(corrupt(format!("a segment of '{name}' is not a multiple of its stripes")));
        }
        let mut v = Vec::new();
        for (pv, first) in areas {
            v.push(self.area(pv, *first, count / n, writable, depth)?);
        }
        Ok(if n == 1 {
            Kind::Linear(v.remove(0))
        } else {
            let chunk = stripe_size.checked_mul(512).filter(|c| *c > 0).ok_or_else(over)?;
            Kind::Striped { areas: v, chunk }
        })
    }

    /// An old raid1 volume: its legs, the ones in sync and newest first.
    fn raid1_kind(&self, name: &str, count: u64, (images, metas): (&[String], &[String]), writable: bool, depth: usize) -> Result<Kind> {
        let mut v = Vec::new();
        for n in images {
            v.push(self.area(n, 0, count, writable, depth)?);
        }
        let Legs { ranks, differ, metas } = self.raid_ranks(metas, images.len(), writable, depth);
        if writable && ranks.iter().any(|r| !r.0) {
            return Err(FsError::WriteRefused(format!(
                "LVM2: raid1 volume '{name}' has a leg that failed or is not in sync, so it is not written"
            )));
        }
        if writable && let Some(what) = differ {
            return Err(FsError::WriteRefused(format!("LVM2: raid1 volume '{name}' has {what}, so it is not written")));
        }
        // The legs that are in sync and have the newest events first.
        let mut order: Vec<usize> = (0..v.len()).collect();
        order.sort_by_key(|&i| (!ranks[i].0, std::cmp::Reverse(ranks[i].1), i));
        let marks = if writable { Some(Box::new(Marks::new(metas)?)) } else { None };
        Ok(Kind::Mirror(order.into_iter().map(|i| v[i].clone()).collect(), marks))
    }

    /// A volume of a thin pool, over its external origin when it has one.
    fn thin_kind(
        &self,
        name: &str,
        start: u64,
        (pool, device_id, external_origin): (&str, u64, Option<&str>),
        writable: bool,
        depth: usize,
    ) -> Result<Kind> {
        let (tp, wanted) = self.thin_pool(pool, writable, depth)?;
        if writable {
            if let Some(why) = &tp.unfit_for_writing {
                return Err(FsError::WriteRefused(why.clone()));
            }
            if tp.trans_id != wanted {
                return Err(FsError::WriteRefused(format!(
                    "LVM2: thin pool '{pool}' is at transaction {} but the LVM metadata says {wanted}, so it is not written",
                    tp.trans_id
                )));
            }
        }
        let dev = tp.device(device_id)?;
        let origin = match external_origin {
            Some(o) => {
                let src = self.build(o, false, depth + 1)?;
                let size = src.size;
                Some((share(Box::new(src)), size))
            }
            None => None,
        };
        Ok(Kind::Thin(ThinMap { pool: tp, dev, name: name.to_string(), seg_start: start, origin }))
    }

    /// `count` extents from extent `first` of the physical volume (or, while
    /// a `pvmove` runs, the logical volume) `name`.
    fn area(&self, name: &str, first: u64, count: u64, writable: bool, depth: usize) -> Result<Area> {
        let ext = self.meta.extent_size;
        let end = first.checked_add(count).ok_or_else(|| corrupt("extent range is out of bounds"))?;
        if let Some(i) = self.meta.pv(name) {
            let d = &self.meta.pvs[i];
            if end > d.pe_count {
                return Err(corrupt(format!(
                    "physical volume {name} has {} extents but a logical volume uses up to extent {end}",
                    d.pe_count
                )));
            }
            let Some(p) = &self.pvs[i] else { return Ok(Area { dev: None, off: 0 }) };
            let sectors = first
                .checked_mul(ext)
                .and_then(|x| x.checked_add(d.pe_start))
                .ok_or_else(|| corrupt("extent range is out of bounds"))?;
            let off = sectors
                .checked_mul(512)
                .and_then(|x| x.checked_add(p.base))
                .ok_or_else(|| corrupt("extent range is out of bounds"))?;
            return Ok(Area { dev: Some(p.dev.clone()), off });
        }
        let sub = self.build(name, writable, depth + 1)?;
        let need = end.checked_mul(ext * 512).ok_or_else(|| corrupt("extent range is out of bounds"))?;
        if sub.size < need {
            return Err(corrupt(format!("logical volume {name} is smaller than the volume built on it")));
        }
        Ok(Area { dev: Some(share(Box::new(sub))), off: first * ext * 512 })
    }

    /// The legs of a raid1: for each (in order) whether it can be trusted
    /// and its event count, from the dm-raid superblocks of the `_rmeta_`
    /// volumes; and why the legs may differ, if the records say so.
    fn raid_ranks(&self, metas: &[String], legs: usize, writable: bool, depth: usize) -> Legs {
        let mut built: Vec<Option<LvSource>> = Vec::new();
        let mut sbs: Vec<Option<Sb>> = Vec::new();
        for i in 0..legs {
            let src = metas.get(i).filter(|_| metas.len() == legs).and_then(|n| self.build(n, writable, depth + 1).ok());
            let sb = src.as_ref().and_then(|src| Sb::load(src));
            built.push(src);
            sbs.push(sb);
        }
        // With no superblock at all nothing says the legs agree.
        let known = sbs.iter().any(Option::is_some);
        let ranks = trusted(&sbs).into_iter().zip(&sbs).map(|(t, s)| (t && known, s.as_ref().map_or(0, |s| s.events))).collect();
        Legs { ranks, differ: out_of_sync(&sbs, &built), metas: built.into_iter().flatten().collect() }
    }

    /// The thin pool LV `name` and the `transaction_id` LVM expects of it.
    fn thin_pool(&self, name: &str, writable: bool, depth: usize) -> Result<(Arc<ThinPool>, u64)> {
        let lv = self
            .meta
            .lv(name)
            .ok_or_else(|| FsError::NotFound(format!("LVM2: the logical volume '{name}' does not exist")))?;
        let Some((metadata, data, wanted)) = lv.segments.iter().find_map(|s| match &s.kind {
            SegKind::ThinPool { metadata, data, transaction_id } => Some((metadata, data, *transaction_id)),
            _ => None,
        }) else {
            return Err(corrupt(format!("'{name}' is not a thin pool")));
        };
        {
            let g = unpoisoned(&self.pools);
            if let Some((_, _, p)) = g.iter().find(|(n, w, _)| n == name && *w == writable) {
                return Ok((p.clone(), wanted));
            }
        }
        // Handles that arrive together wait for one opening of the pool.
        let key = format!("thin:{}:{writable}:{name}", self.uid);
        let pool = shared_value(&key, || {
            // The metadata is only ever read.
            let meta = self.build(metadata, false, depth + 1)?;
            let dat = self.build(data, writable, depth + 1)?;
            ThinPool::open(share(Box::new(meta)), share(Box::new(dat)))
        })?;
        let mut pools = unpoisoned(&self.pools);
        if !pools.iter().any(|(n, w, _)| n == name && *w == writable) {
            pools.push((name.to_string(), writable, pool.clone()));
        }
        Ok((pool, wanted))
    }
}
