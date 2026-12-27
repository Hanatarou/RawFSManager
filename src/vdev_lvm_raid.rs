//! LVM2 `raid0`, `raid4`, `raid5`, `raid6` and `raid10` logical volumes
//! (the dm-raid target): the segment types, the dm-raid superblock of the
//! `_rmeta_` volumes and the logical volume as one block device.
//!
//! The placement of the data is the one of the kernel's `raid0.c`,
//! `raid5.c` and `raid10.c`, shared with the md engine
//! ([`crate::vdev_md::geom`]); what dm-raid adds is where the facts live:
//!
//! - the segment type names the layout (`raid5_ls`, `raid6_nr`,
//!   `raid10_offset`...), the `stripe_size` the chunk, `data_copies` the
//!   copies of raid10, `data_offset` the reshape space of the images;
//! - the dm-raid superblock (`DmRd`) at the start of each `_rmeta_` volume
//!   is what the kernel trusts for the level, the layout and the chunk (a
//!   `raid4` is level 4 with the parity last on kernels 4.8 to 4.x and level
//!   5 `PARITY_0` on the others; only the superblock says which), for the
//!   devices that failed, are out of date or are being rebuilt, and for the
//!   synchronisation state; the write-intent bitmap is at byte 4096.
//!
//! Reads work with devices missing or failed as far as the redundancy goes
//! (one device for raid4/5, two for raid6, a copy for raid10) and rebuild
//! the data from the other devices and P or Q. Writes are accepted only by
//! a volume that is whole, in sync and clean, and never touch any LVM
//! metadata. While a volume with redundancy is written, its superblocks and
//! write-intent bitmap say so ([`crate::vdev_intent`]).
//!
//! - raid0 and raid10: the data goes to the chunk (every copy of it);
//! - raid4/5/6: for each stripe the columns the write touches are read, the
//!   new data laid over them, P (and Q) computed again over the same
//!   columns, then the data chunks and after them the parity written.

use crate::disk::chunk_pieces;
use crate::sync_util::unpoisoned;
use crate::vdev_intent::{Intent, Record, Stamp};
use super::map::Area;
use super::text::{Section, bad};
use super::{LvSource, Vg, dev_flush, share};
use crate::disk::{DiskSource, le32, le64};
use crate::fs_core::{FsError, Result};
use crate::vdev_md::{BITMAP_HEADER, BitmapCheck, BitmapState, Level, intent_bitmap};
use crate::vdev_md::geom::{self, R10Geo, Zone, alg};
use std::io;
use std::sync::Mutex;

/// dm-raid superblock magic ("DmRd").
const RAID_MAGIC: u32 = 0x6452_6D44;
/// `FEATURE_FLAG_SUPPORTS_V190`: the extended superblock.
const FEATURE_V190: u32 = 1;
/// `SB_FLAG_RESHAPE_ACTIVE`.
const SB_RESHAPE_ACTIVE: u32 = 1;
/// How much of the superblock is read (it ends at byte 148).
const SB_READ: usize = 160;
/// Where the write-intent bitmap starts inside an `_rmeta_` volume.
const BITMAP_AT: u64 = 4096;
/// Largest chunk accepted, in sectors (1 GiB).
const MAX_CHUNK_SECTORS: u64 = 1 << 21;
/// `RAID10_OFFSET` and `RAID10_USE_FAR_SETS` of dm-raid.c.
const R10_OFFSET: u32 = 1 << 16;
const R10_FAR_SETS: u32 = 1 << 18;
/// Devices of a dm-raid set (`MAX_RAID_DEVICES`).
pub(crate) const MAX_DEVICES: usize = 253;

/// The copies of a raid10 volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `raid10`, `raid10_near`.
    Near,
    /// `raid10_far`.
    Far,
    /// `raid10_offset`.
    Offset,
}

/// What a raid segment type means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    /// `raid0`, `raid0_meta`.
    Raid0,
    /// `raid4`: one dedicated parity device.
    Raid4,
    /// `raid5*`: the `ALGORITHM_*` of raid5.h.
    Raid5(u32),
    /// `raid6*`: the `ALGORITHM_*` of raid5.h.
    Raid6(u32),
    /// `raid10*`.
    Raid10(Format),
}

/// The flavor of the segment type `ty`; `None` for any other type.
pub fn classify(ty: &str) -> Option<Flavor> {
    Some(match ty {
        "raid0" | "raid0_meta" => Flavor::Raid0,
        "raid4" => Flavor::Raid4,
        "raid5" | "raid5_ls" => Flavor::Raid5(alg::LEFT_SYMMETRIC),
        "raid5_la" => Flavor::Raid5(alg::LEFT_ASYMMETRIC),
        "raid5_rs" => Flavor::Raid5(alg::RIGHT_SYMMETRIC),
        "raid5_ra" => Flavor::Raid5(alg::RIGHT_ASYMMETRIC),
        "raid5_n" => Flavor::Raid5(alg::PARITY_N),
        "raid5_0" => Flavor::Raid5(alg::PARITY_0),
        "raid6" | "raid6_zr" => Flavor::Raid6(alg::ROTATING_ZERO_RESTART),
        "raid6_nr" => Flavor::Raid6(alg::ROTATING_N_RESTART),
        "raid6_nc" => Flavor::Raid6(alg::ROTATING_N_CONTINUE),
        "raid6_ls_6" => Flavor::Raid6(alg::LEFT_SYMMETRIC_6),
        "raid6_rs_6" => Flavor::Raid6(alg::RIGHT_SYMMETRIC_6),
        "raid6_la_6" => Flavor::Raid6(alg::LEFT_ASYMMETRIC_6),
        "raid6_ra_6" => Flavor::Raid6(alg::RIGHT_ASYMMETRIC_6),
        "raid6_n_6" => Flavor::Raid6(alg::PARITY_N),
        "raid6_0_6" => Flavor::Raid6(alg::PARITY_0_6),
        "raid10" | "raid10_near" => Flavor::Raid10(Format::Near),
        "raid10_far" => Flavor::Raid10(Format::Far),
        "raid10_offset" => Flavor::Raid10(Format::Offset),
        _ => return None,
    })
}

/// A raid segment as the metadata text lists it.
#[derive(Debug, Clone)]
pub struct RaidSeg {
    /// The segment type as written (`raid5_ls`).
    pub ty: String,
    /// What it means.
    pub flavor: Flavor,
    /// `stripe_size`: the chunk, in sectors.
    pub chunk_sectors: u64,
    /// Copies of each chunk (raid10).
    pub copies: u64,
    /// `data_offset` when the text has it (0 is "the kernel is told 0"):
    /// sectors before the data in each image.
    pub data_offset: Option<u64>,
    /// The `_rimage_` volumes, by device.
    pub images: Vec<String>,
    /// The `_rmeta_` volumes, by device (none for plain raid0).
    pub metas: Vec<String>,
}

impl RaidSeg {
    /// Fewest devices dm-raid accepts for the flavor.
    fn min_devices(flavor: Flavor) -> usize {
        match flavor {
            Flavor::Raid6(_) => 4,
            _ => 2,
        }
    }

    /// Reads the segment `s` of type `ty`.
    pub(crate) fn parse(s: &Section, ty: &str, flavor: Flavor) -> Result<RaidSeg> {
        let mut images = Vec::new();
        let mut metas = Vec::new();
        // A plain raid0 lists its images as `raid0_lvs`, the others `raids`.
        let mut names = s.strs("raids");
        if names.is_empty() {
            names = s.strs("raid0_lvs");
        }
        for n in names {
            if n.contains("_rmeta_") {
                metas.push(n);
            } else {
                images.push(n);
            }
        }
        if images.len() < Self::min_devices(flavor) || images.len() > MAX_DEVICES {
            return Err(bad(format!("{ty} segment with {} images", images.len())));
        }
        if ["device_count", "stripe_count"].iter().any(|k| s.int(k).is_some_and(|c| c != images.len() as u64)) {
            return Err(bad("device_count does not match the images"));
        }
        if !metas.is_empty() && metas.len() != images.len() {
            return Err(bad("the metadata volumes do not match the images"));
        }
        let chunk_sectors = s.int("stripe_size").unwrap_or(0);
        if chunk_sectors == 0 || chunk_sectors > MAX_CHUNK_SECTORS {
            return Err(bad(format!("{ty} segment without a usable stripe_size")));
        }
        let copies = match flavor {
            Flavor::Raid10(_) => {
                let c = s.int("data_copies").unwrap_or(2);
                if c < 2 || c > images.len() as u64 {
                    return Err(bad("raid10 data_copies out of range"));
                }
                c
            }
            _ => 1,
        };
        let data_offset = s.int("data_offset");
        if data_offset.is_some_and(|d| d > 1 << 40) {
            return Err(bad("data_offset out of range"));
        }
        Ok(RaidSeg { ty: ty.to_string(), flavor, chunk_sectors, copies, data_offset, images, metas })
    }
}

/// What the dm-raid superblock of a device says.
pub(super) struct Sb {
    v190: bool,
    num_devices: u32,
    pub(super) position: u32,
    pub(super) events: u64,
    pub(super) failed: [u64; 4],
    /// `disk_recovery_offset`: `u64::MAX` when the device is in sync.
    pub(super) recovery: u64,
    /// `array_resync_offset`: `u64::MAX` when the array is in sync.
    resync: u64,
    level: u32,
    layout: u32,
    chunk_sectors: u32,
    reshaping: bool,
    data_offset: u64,
}

impl Sb {
    /// The record at the start of an `_rmeta_` volume, when there is one.
    pub(super) fn load(src: &dyn DiskSource) -> Option<Sb> {
        let mut b = [0u8; SB_READ];
        crate::disk::read_exact_at(src, 0, &mut b).ok()?;
        Sb::parse(&b)
    }

    pub(super) fn parse(b: &[u8]) -> Option<Sb> {
        if b.len() < SB_READ || le32(b, 0) != RAID_MAGIC {
            return None;
        }
        let compat = le32(b, 4);
        let v190 = compat & FEATURE_V190 != 0;
        let mut failed = [le64(b, 24), 0, 0, 0];
        if v190 {
            for (k, f) in failed.iter_mut().enumerate().skip(1) {
                *f = le64(b, 120 + (k - 1) * 8);
            }
        }
        Some(Sb {
            v190,
            num_devices: le32(b, 8),
            position: le32(b, 12),
            events: le64(b, 16),
            failed,
            recovery: le64(b, 32),
            resync: le64(b, 40),
            level: le32(b, 48),
            layout: le32(b, 52),
            chunk_sectors: le32(b, 56),
            reshaping: v190 && (le32(b, 60) & SB_RESHAPE_ACTIVE != 0 || le64(b, 64) != u64::MAX),
            data_offset: if v190 { le64(b, 96) } else { 0 },
        })
    }

    /// Whether `set` (one bit per position) holds the device at index `i`.
    pub(super) fn listed_in(&self, i: usize, set: &[u64; 4]) -> bool {
        let p = if (self.position as usize) < 256 { self.position as usize } else { i };
        set.get(p / 64).is_some_and(|w| (w >> (p % 64)) & 1 == 1)
    }

    fn marks_failed(&self, i: usize) -> bool {
        self.listed_in(i, &self.failed)
    }
}

/// Which devices of a set can be trusted, from their superblocks: up to date,
/// not listed as failed and not being rebuilt. A device without a superblock
/// is trusted only when none of them has one (a set never written).
pub(super) fn trusted(sbs: &[Option<Sb>]) -> Vec<bool> {
    let newest = sbs.iter().flatten().map(|s| s.events).max();
    let mut mask = [0u64; 4];
    for s in sbs.iter().flatten().filter(|s| Some(s.events) == newest) {
        for (m, f) in mask.iter_mut().zip(&s.failed) {
            *m |= *f;
        }
    }
    sbs.iter()
        .enumerate()
        .map(|(i, sb)| match sb {
            Some(s) => Some(s.events) == newest && !s.listed_in(i, &mask) && !s.marks_failed(i) && s.recovery == u64::MAX,
            // Beside devices that have one, it is new and waits to be rebuilt.
            None => newest.is_none(),
        })
        .collect()
}

/// Why the records of a set say that its copies may differ, if they do.
pub(super) fn out_of_sync(sbs: &[Option<Sb>], metas: &[Option<LvSource>]) -> Option<&'static str> {
    let newest = sbs.iter().flatten().map(|s| s.events).max()?;
    if sbs.iter().flatten().any(|s| s.events == newest && s.resync != u64::MAX) {
        return Some("an unfinished synchronisation");
    }
    if metas.iter().flatten().any(|m| bitmap_unsafe(m, newest)) {
        return Some("dirty regions in its write-intent bitmap (unclean stop)");
    }
    None
}

/// The placement of the data.
enum Geo {
    Raid0(Vec<Zone>),
    Parity { level: Level, layout: u32 },
    Raid10(R10Geo),
}

/// A raid volume as one device (one segment of a logical volume).
pub(super) struct RaidMap {
    /// Why a `_rmeta_` volume could not be built, when one could not.
    meta_err: Option<String>,
    name: String,
    geo: Geo,
    imgs: Vec<Area>,
    /// Devices not to be read: failed, out of date or being rebuilt.
    failed: Vec<bool>,
    /// Bytes of a chunk.
    chunk: u64,
    /// Why the volume is not written (the whole error text), if it is not.
    write_block: Option<String>,
    lock: Mutex<()>,
    /// What is recorded while a writable volume with redundancy is written.
    marks: Option<Marks>,
}

/// The records of a dm-raid volume, in its `_rmeta_` volumes.
pub(super) struct Marks {
    metas: Vec<LvSource>,
    intent: Intent,
}

impl Marks {
    pub(super) fn new(metas: Vec<LvSource>) -> Result<Marks> {
        let records = metas
            .iter()
            .map(|m| {
                let bitmap = m.size().is_ok_and(|s| s >= BITMAP_AT + BITMAP_HEADER).then_some(BITMAP_AT);
                Record::new(m, Stamp::Dm, bitmap)
            })
            .collect::<io::Result<Vec<_>>>()
            .map_err(FsError::Io)?;
        Ok(Marks { metas, intent: Intent::new(records) })
    }

    fn sources(&self) -> Vec<&dyn DiskSource> {
        self.metas.iter().map(|m| m as &dyn DiskSource).collect()
    }

    /// Before the bytes `from..to` of each image (of the volume for raid10)
    /// are written.
    pub(super) fn begin(&self, from: u64, to: u64) -> io::Result<()> {
        self.intent.begin(&self.sources(), from, to)
    }

    pub(super) fn fail(&self) {
        self.intent.fail();
    }

    /// Takes the records back once the data is on the medium.
    pub(super) fn end(&self) -> io::Result<()> {
        self.intent.end(&self.sources())
    }
}

fn refusal(e: String) -> FsError {
    FsError::WriteRefused(e)
}

fn corrupt(e: String) -> FsError {
    FsError::Corrupt(e)
}

fn pending(name: &str) -> FsError {
    FsError::Unsupported(format!(
        "LVM2: raid volume '{name}' has a conversion or reshape in progress (its raid superblock records it), which is not supported"
    ))
}

fn invalid(name: &str) -> FsError {
    corrupt(format!("LVM2: raid volume '{name}' has a stripe size or layout that is not valid"))
}

/// The layout word of the kernel for a raid10 volume.
fn raid10_layout(format: Format, copies: u64) -> u32 {
    let c = copies as u32;
    match format {
        Format::Near => (1 << 8) | c,
        Format::Offset => (c << 8) | 1 | R10_OFFSET | R10_FAR_SETS,
        Format::Far => (c << 8) | 1 | R10_FAR_SETS,
    }
}

/// The md level of a superblock's level number.
fn md_level(n: u32) -> Option<Level> {
    match n {
        0 => Some(Level::Raid0),
        4 => Some(Level::Raid4),
        5 => Some(Level::Raid5),
        6 => Some(Level::Raid6),
        10 => Some(Level::Raid10),
        _ => None,
    }
}

/// Whether the write-intent bitmap of an `_rmeta_` volume says that
/// something is out of sync (dirty bits, an out of date bitmap) or cannot be
/// read. A volume without a bitmap is clean.
fn bitmap_unsafe(meta: &LvSource, events: u64) -> bool {
    let size = meta.size().unwrap_or(0);
    if size < BITMAP_AT + BITMAP_HEADER {
        return false;
    }
    let check = BitmapCheck { min_events: events, uuid: None, state_mask: 7 };
    // A bitmap that is not understood or cannot be read is not written over.
    intent_bitmap(meta, BITMAP_AT, size - BITMAP_AT, &check).is_some_and(|s| s != BitmapState::Clean)
}

impl Vg {
    /// The `_rmeta_` volumes and their records, and why the first one that
    /// could not be built failed (its device then counts as being rebuilt, and
    /// the errors say the cause).
    #[allow(clippy::type_complexity)]
    fn raid_records(&self, r: &RaidSeg, writable: bool, depth: usize) -> (Vec<Option<LvSource>>, Vec<Option<Sb>>, Option<String>) {
        let n = r.images.len();
        let mut metas: Vec<Option<LvSource>> = Vec::new();
        let mut sbs: Vec<Option<Sb>> = Vec::new();
        let mut meta_err: Option<String> = None;
        for i in 0..n {
            let src = r.metas.get(i).and_then(|m| {
                self.build(m, writable, depth + 1).map_err(|e| meta_err.get_or_insert_with(|| e.to_string())).ok()
            });
            let sb = src.as_ref().and_then(|s| Sb::load(s));
            metas.push(src);
            sbs.push(sb);
        }
        (metas, sbs, meta_err)
    }

    /// The raid segment `r` of the logical volume `name` (`len` bytes at
    /// extent `start`) as one device. With `writable` the volume must be
    /// whole, in sync and clean, or `FsError::WriteRefused` says why.
    pub(super) fn build_raid(&self, name: &str, start: u64, len: u64, r: &RaidSeg, writable: bool, depth: usize) -> Result<RaidMap> {
        if start != 0 {
            return Err(corrupt(format!("LVM2: the raid segment of '{name}' does not start at the first extent")));
        }
        let n = r.images.len();
        let (metas, sbs, meta_err) = self.raid_records(r, writable, depth);
        let newest = sbs.iter().flatten().map(|s| s.events).max();
        let reference = sbs.iter().flatten().find(|s| Some(s.events) == newest);
        if let Some(sb) = reference
            && (sb.reshaping || sb.num_devices as usize != n)
        {
            return Err(pending(name));
        }
        let Negotiated { level, layout, chunk_sectors, data_offset, mismatch } = negotiate(name, r, reference)?;
        let chunk = chunk_sectors * 512;
        // Which devices are trustworthy.
        let failed: Vec<bool> = trusted(&sbs).iter().map(|t| !t).collect();
        // The images.
        let data_off_bytes = data_offset * 512;
        let mut imgs = Vec::with_capacity(n);
        let mut sizes = Vec::with_capacity(n);
        for img in &r.images {
            let sub = self.build(img, writable, depth + 1)?;
            sizes.push(sub.size().map_err(FsError::Io)?);
            imgs.push(Area::of(share(Box::new(sub)), data_off_bytes));
        }
        // The geometry and the space it needs on each image.
        let (geo, need) = raid_geometry(name, r.copies, (level, layout, chunk_sectors), n, len)?;
        for (i, a) in imgs.iter().enumerate() {
            // A device that cannot be seen at all is not checked.
            if a.dev.is_some() && sizes[i].checked_sub(data_off_bytes).is_none_or(|s| s < need) {
                return Err(corrupt(format!("LVM2: the image volumes of raid volume '{name}' are too small for its size")));
            }
        }
        let why = write_block(name, r.flavor, &failed, reference, (&sbs, &metas), mismatch);
        if writable && let Some(m) = &why {
            return Err(refusal(m.clone()));
        }
        let marks = match (writable && !matches!(geo, Geo::Raid0(_)), metas.into_iter().flatten().collect::<Vec<_>>()) {
            (true, m) => Some(Marks::new(m)?),
            _ => None,
        };
        Ok(RaidMap { meta_err, name: name.to_string(), geo, imgs, failed, chunk, write_block: why, lock: Mutex::new(()), marks })
    }
}

/// The level, layout, chunk and data start a raid segment is mapped with.
struct Negotiated {
    level: Level,
    layout: u32,
    chunk_sectors: u64,
    data_offset: u64,
    /// The text of the metadata and the raid record do not agree.
    mismatch: bool,
}

/// The superblock's level, layout and chunk when there is one, else what the
/// metadata says.
fn negotiate(name: &str, r: &RaidSeg, reference: Option<&Sb>) -> Result<Negotiated> {
    let mut mismatch = false;
    let (level, layout) = match r.flavor {
        Flavor::Raid0 => (Level::Raid0, 0),
        Flavor::Raid4 => (Level::Raid5, alg::PARITY_0),
        Flavor::Raid5(a) => (Level::Raid5, a),
        Flavor::Raid6(a) => (Level::Raid6, a),
        Flavor::Raid10(f) => (Level::Raid10, raid10_layout(f, r.copies)),
    };
    let (mut level, mut layout, mut chunk_sectors) = (level, layout, r.chunk_sectors);
    // Where the data starts on each image: dm-raid keeps what its
    // superblock says unless the table tells it 0 (`data_offset = 0`
    // in the text, after the reshape space was removed); without a
    // superblock the device is new and the data starts at 0.
    let mut data_offset = 0;
    if let Some(sb) = reference {
        let family_ok = matches!(
            (r.flavor, md_level(sb.level)),
            (Flavor::Raid0, Some(Level::Raid0))
                | (Flavor::Raid4 | Flavor::Raid5(_), Some(Level::Raid4 | Level::Raid5))
                | (Flavor::Raid6(_), Some(Level::Raid6))
                | (Flavor::Raid10(_), Some(Level::Raid10))
        );
        let Some(sl) = md_level(sb.level).filter(|_| family_ok) else {
            return Err(pending(name));
        };
        let same = match (sl, level) {
            (Level::Raid4, Level::Raid5) => r.flavor == Flavor::Raid4,
            (Level::Raid10, Level::Raid10) => (sb.layout ^ layout) & 0x1_FFFF == 0,
            (Level::Raid0, Level::Raid0) => true,
            (a, b) => a == b && sb.layout == layout,
        };
        mismatch |= !same;
        level = sl;
        layout = if sl == Level::Raid4 { alg::PARITY_N } else { sb.layout };
        if sb.chunk_sectors != 0 {
            mismatch |= u64::from(sb.chunk_sectors) != chunk_sectors;
            chunk_sectors = u64::from(sb.chunk_sectors);
        }
        if sb.v190 && r.data_offset != Some(0) {
            data_offset = sb.data_offset;
        }
    }
    if chunk_sectors == 0 || chunk_sectors > MAX_CHUNK_SECTORS || data_offset > 1 << 40 {
        return Err(invalid(name));
    }
    Ok(Negotiated { level, layout, chunk_sectors, data_offset, mismatch })
}

/// The mapping of the level and the space it needs on each of the `n` images.
fn raid_geometry(
    name: &str,
    copies: u64,
    (level, layout, chunk_sectors): (Level, u32, u64),
    n: usize,
    len: u64,
) -> Result<(Geo, u64)> {
    let chunk = chunk_sectors * 512;
    let parity = level.parity();
    Ok(match level {
        Level::Raid0 => {
            let dev = len / n as u64;
            if !len.is_multiple_of(n as u64) {
                return Err(corrupt(format!("LVM2: the size of raid volume '{name}' is not divisible by its data devices")));
            }
            let zones = geom::raid0_zones(&vec![dev; n], chunk).map_err(|_| invalid(name))?;
            if zones.last().is_none_or(|z| z.end < len) {
                return Err(corrupt(format!("LVM2: the image volumes of raid volume '{name}' are too small for its size")));
            }
            (Geo::Raid0(zones), dev)
        }
        Level::Raid4 | Level::Raid5 | Level::Raid6 => {
            if !chunk_sectors.is_power_of_two() || chunk_sectors < 8 || !geom::parity_layout_valid(level, layout) || n <= parity {
                return Err(invalid(name));
            }
            let ndata = (n - parity) as u64;
            if !len.is_multiple_of(ndata) {
                return Err(corrupt(format!("LVM2: the size of raid volume '{name}' is not divisible by its data devices")));
            }
            let dev = len / ndata;
            if geom::raid5_size(level, dev / 512, chunk_sectors, n as u64) < len {
                return Err(corrupt(format!("LVM2: the image volumes of raid volume '{name}' are too small for its size")));
            }
            (Geo::Parity { level, layout }, dev)
        }
        Level::Raid10 => {
            let total = u128::from(len) * u128::from(copies);
            if total % n as u128 != 0 {
                return Err(corrupt(format!("LVM2: the size of raid volume '{name}' is not divisible by its data devices")));
            }
            let dev_sectors = u64::try_from(total / n as u128 / 512).map_err(|_| invalid(name))?;
            let g = R10Geo::new(layout, n as u64, chunk_sectors, dev_sectors).ok_or_else(|| invalid(name))?;
            if g.size() < len {
                return Err(corrupt(format!("LVM2: the image volumes of raid volume '{name}' are too small for its size")));
            }
            let need = g.dev_bytes;
            (Geo::Raid10(g), need)
        }
        Level::Linear | Level::Raid1 => return Err(invalid(name)),
    })
}

/// Why the raid volume would not be written, if anything keeps it from it.
fn write_block(
    name: &str,
    flavor: Flavor,
    failed: &[bool],
    reference: Option<&Sb>,
    (sbs, metas): (&[Option<Sb>], &[Option<LvSource>]),
    mismatch: bool,
) -> Option<String> {
    let mut why: Option<String> = None;
    let mut block = |m: String| {
        why.get_or_insert(m);
    };
    if !matches!(flavor, Flavor::Raid0) {
        if failed.iter().any(|&f| f) {
            block(format!("LVM2: raid volume '{name}' has a device that failed, is out of date or is being rebuilt, so it is not written"));
        }
        match reference {
            None => block(format!("LVM2: raid volume '{name}' has no raid superblock, so its parity is not known to be in sync and it is not written")),
            Some(_) => {
                if let Some(what) = out_of_sync(sbs, metas) {
                    block(format!("LVM2: raid volume '{name}' has {what}, so it is not written"));
                }
            }
        }
        if mismatch {
            block(format!("LVM2: raid volume '{name}' differs from its raid superblock (a conversion is pending), so it is not written"));
        }
    }
    why
}

impl RaidMap {
    fn lost(&self) -> io::Error {
        let why = self.meta_err.as_ref().map(|e| format!(" (a _rmeta_ volume could not be read: {e})")).unwrap_or_default();
        io::Error::other(format!("LVM2: not enough devices to read this part of raid volume '{}'{why}", self.name))
    }

    /// Reads `buf.len()` bytes at `rel` of the volume.
    pub(super) fn read(&self, rel: u64, buf: &mut [u8]) -> io::Result<()> {
        // as for writes: a rebuild from parity must not see half a stripe
        let _g = unpoisoned(&self.lock);
        for (off, part) in chunk_pieces(rel, buf.len(), self.chunk) {
            self.read_piece(off, &mut buf[part])?;
        }
        Ok(())
    }

    fn read_piece(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match &self.geo {
            Geo::Raid0(zones) => {
                let (i, at) = geom::raid0_locate(zones, self.chunk, true, off)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "LVM2: past the end of the raid volume"))?;
                self.imgs.get(i).ok_or_else(|| self.lost())?.read(at, buf)
            }
            Geo::Raid10(g) => {
                let mut copies = Vec::new();
                g.locate(off, &mut copies);
                geom::first_copy(copies, self.lost(), |(d, at)| {
                    self.imgs.get(d).filter(|_| !self.failed[d]).map(|img| img.read(at, buf))
                })
            }
            Geo::Parity { level, layout } => {
                geom::read_parity(self, *level, *layout, self.chunk, off, buf, |i, at, buf| {
                    !self.failed[i] && self.imgs[i].read(at, buf).is_ok()
                })
            }
        }
    }

    /// Checks that a write could be accepted.
    pub(super) fn check_write(&self) -> Result<()> {
        if let Some(m) = &self.write_block {
            return Err(refusal(m.clone()));
        }
        for (i, a) in self.imgs.iter().enumerate() {
            if a.dev.is_none() || self.failed[i] {
                return Err(refusal(format!("LVM2: raid volume '{}' lacks a device, so it is not written", self.name)));
            }
        }
        Ok(())
    }

    /// Writes `buf` at `rel` of the volume.
    pub(super) fn write(&self, rel: u64, buf: &[u8]) -> Result<()> {
        self.check_write()?;
        let _g = unpoisoned(&self.lock);
        if let Some(m) = &self.marks {
            let (mut from, mut to) = (rel, rel + buf.len() as u64);
            if let Geo::Parity { level, .. } = &self.geo {
                let stripe = self.chunk * (self.imgs.len() - level.parity()) as u64;
                (from, to) = (from / stripe * self.chunk, to.div_ceil(stripe) * self.chunk);
            }
            m.begin(from, to).map_err(FsError::Io)?;
        }
        self.write_data(rel, buf).inspect_err(|_| {
            if let Some(m) = &self.marks {
                m.fail();
            }
        })
    }

    /// Flushes the images, then takes the records back.
    pub(super) fn settle(&self) -> io::Result<()> {
        let _g = unpoisoned(&self.lock);
        for a in &self.imgs {
            if let Some(d) = &a.dev {
                dev_flush(d)?;
            }
        }
        match &self.marks {
            Some(m) => m.end(),
            None => Ok(()),
        }
    }

    fn write_data(&self, rel: u64, buf: &[u8]) -> Result<()> {
        if let Geo::Parity { level, layout } = &self.geo {
            return geom::write_parity(self, *level, *layout, self.chunk, rel, buf).map_err(FsError::Io);
        }
        for (off, piece) in chunk_pieces(rel, buf.len(), self.chunk) {
            let part = &buf[piece];
            match &self.geo {
                Geo::Raid0(zones) => {
                    let (i, at) = geom::raid0_locate(zones, self.chunk, true, off)
                        .ok_or_else(|| FsError::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "LVM2: past the end of the raid volume")))?;
                    self.imgs.get(i).ok_or_else(|| FsError::Io(self.lost()))?.write(at, part).map_err(FsError::Io)?;
                }
                Geo::Raid10(g) => {
                    let mut copies = Vec::new();
                    g.locate(off, &mut copies);
                    for (d, at) in copies {
                        let img = self.imgs.get(d).ok_or_else(|| FsError::Io(self.lost()))?;
                        img.write(at, part).map_err(FsError::Io)?;
                    }
                }
                Geo::Parity { .. } => {}
            }
        }
        Ok(())
    }
}

impl Drop for RaidMap {
    fn drop(&mut self) {
        // A failure leaves the volume marked, which is what it must be then.
        if self.marks.is_some() {
            let _ = self.settle();
        }
    }
}

impl geom::Members for RaidMap {
    fn width(&self) -> usize {
        self.imgs.len()
    }

    fn read_member(&self, i: usize, at: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.failed[i] {
            return Err(self.lost());
        }
        self.imgs[i].read(at, buf)
    }

    fn write_member(&self, i: usize, at: u64, data: &[u8]) -> io::Result<()> {
        self.imgs[i].write(at, data)
    }

    fn lost(&self) -> io::Error {
        RaidMap::lost(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_type_names_follow_lvm_and_dm_raid() {
        assert_eq!(classify("raid5"), classify("raid5_ls"));
        assert_eq!(classify("raid6"), classify("raid6_zr"));
        assert_eq!(classify("raid10"), classify("raid10_near"));
        assert_eq!(classify("raid5_la"), Some(Flavor::Raid5(0)));
        assert_eq!(classify("raid5_ra"), Some(Flavor::Raid5(1)));
        assert_eq!(classify("raid5_ls"), Some(Flavor::Raid5(2)));
        assert_eq!(classify("raid5_rs"), Some(Flavor::Raid5(3)));
        assert_eq!(classify("raid5_n"), Some(Flavor::Raid5(5)));
        assert_eq!(classify("raid6_zr"), Some(Flavor::Raid6(8)));
        assert_eq!(classify("raid6_nr"), Some(Flavor::Raid6(9)));
        assert_eq!(classify("raid6_nc"), Some(Flavor::Raid6(10)));
        assert_eq!(classify("raid6_la_6"), Some(Flavor::Raid6(16)));
        assert_eq!(classify("raid6_ra_6"), Some(Flavor::Raid6(17)));
        assert_eq!(classify("raid6_ls_6"), Some(Flavor::Raid6(18)));
        assert_eq!(classify("raid6_rs_6"), Some(Flavor::Raid6(19)));
        assert_eq!(classify("raid6_n_6"), Some(Flavor::Raid6(5)));
        assert_eq!(classify("raid1"), None);
        assert_eq!(classify("thin"), None);
    }

    #[test]
    fn raid10_layout_words_follow_dm_raid() {
        // near, 2 copies: n = 2, f = 1.
        assert_eq!(raid10_layout(Format::Near, 2), 0x102);
        // far and offset: f = copies, n = 1, with the far sets of the kernel.
        assert_eq!(raid10_layout(Format::Far, 2), 0x4_0201);
        assert_eq!(raid10_layout(Format::Offset, 2), 0x5_0201);
        for f in [Format::Near, Format::Far, Format::Offset] {
            assert!(R10Geo::new(raid10_layout(f, 2), 4, 1024, 8192).is_some());
        }
    }

    #[test]
    fn a_dm_raid_superblock_is_read() {
        let mut b = vec![0u8; 4096];
        b[0..4].copy_from_slice(&RAID_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        b[8..12].copy_from_slice(&4u32.to_le_bytes());
        b[12..16].copy_from_slice(&2u32.to_le_bytes());
        b[16..24].copy_from_slice(&77u64.to_le_bytes());
        b[24..32].copy_from_slice(&4u64.to_le_bytes());
        b[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        b[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
        b[48..52].copy_from_slice(&5u32.to_le_bytes());
        b[52..56].copy_from_slice(&2u32.to_le_bytes());
        b[56..60].copy_from_slice(&128u32.to_le_bytes());
        b[64..72].copy_from_slice(&u64::MAX.to_le_bytes());
        b[120..128].copy_from_slice(&1u64.to_le_bytes());
        let s = Sb::parse(&b).unwrap();
        assert!(s.v190 && !s.reshaping);
        assert_eq!((s.num_devices, s.position, s.events), (4, 2, 77));
        assert_eq!((s.level, s.layout, s.chunk_sectors), (5, 2, 128));
        assert!(s.marks_failed(2));
        // The extended bit field counts devices 64 and up.
        assert_eq!(s.failed[1], 1);
        b[0] ^= 1;
        assert!(Sb::parse(&b).is_none());
        assert!(Sb::parse(&b[..100]).is_none());
    }
}
