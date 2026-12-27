//! The assembled array: the members put together by the rules of
//! `md.c` (which members count, which are stale, which role they have) and
//! then read and written as one device.

use crate::sync_util::unpoisoned;
use crate::vdev_intent::{Intent, Record, Stamp};
use std::io;
use std::sync::Mutex;

use super::geom::{self, R10Geo, Zone};
use super::{BitmapState, Level, MdSuper, Role, SbFormat};
use crate::disk::DiskSource;
use crate::fs_core::{FsError, Result};

/// Most devices an array may have (a v1 superblock holds 1920 roles).
const MAX_DISKS: u32 = 1920;
/// Largest chunk accepted (a corrupted superblock must not ask for more).
const MAX_CHUNK: u64 = 1 << 30;

/// One member offered to the assembly.
pub struct MemberInput {
    /// The source that holds the member.
    pub src: Box<dyn DiskSource>,
    /// Where the member starts in the source.
    pub offset: u64,
    /// The size of the member in bytes.
    pub size: u64,
    /// Its superblock.
    pub sb: MdSuper,
    /// How the member is called (its path).
    pub label: String,
}

/// What became of a member in the assembly.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemberState {
    /// In the array and in sync.
    Active,
    /// Too far behind the others (or a role out of range): left out.
    Stale,
    /// Being rebuilt: not trusted yet, left out.
    Rebuilding,
    /// A spare.
    Spare,
    /// Marked failed.
    Faulty,
}

/// One member as the volume information shows it.
#[derive(Clone, Debug)]
pub struct MemberInfo {
    /// The path of the member.
    pub label: String,
    /// Its place in the array.
    pub slot: Option<usize>,
    /// What became of it.
    pub state: MemberState,
}

/// What the volume information and the volume list show of the array.
#[derive(Clone, Debug)]
pub struct ArrayInfo {
    /// The array's UUID (raw bytes).
    pub uuid: [u8; 16],
    /// The array's UUID the way mdadm prints it.
    pub uuid_text: String,
    /// The array's name (`host:name` of a 1.x superblock, else empty).
    pub name: String,
    /// The superblock format.
    pub format: SbFormat,
    /// The level.
    pub level: Level,
    /// The layout in words (empty for the levels without one).
    pub layout: String,
    /// The chunk size in KiB (0 when the level has none).
    pub chunk_kib: u64,
    /// The devices of a complete array.
    pub raid_disks: usize,
    /// The devices found and in use.
    pub present: usize,
    /// Every member offered, with what became of it.
    pub members: Vec<MemberInfo>,
    /// The size of the array in bytes.
    pub size: u64,
    /// The update counter of the freshest member.
    pub events: u64,
    /// Why the array is not written (`None`: it can be).
    pub write_block: Option<String>,
}

/// The member of a linear array that holds byte `off`.
fn linear_member(starts: &[u64], off: u64) -> usize {
    starts.partition_point(|&s| s <= off).saturating_sub(1)
}

impl ArrayInfo {
    /// The short name of the array for lists: the part of the name after the
    /// host (`md0` of `host:md0`).
    pub fn short_name(&self) -> String {
        match self.name.rsplit_once(':') {
            Some((_, n)) if !n.is_empty() => n.to_string(),
            _ => self.name.clone(),
        }
    }
}

struct Dev {
    src: Box<dyn DiskSource>,
    /// Where the data starts in the source.
    base: u64,
    /// Bytes of data.
    len: u64,
    /// Sector ranges in bytes (start, length) that are bad blocks.
    bad: Vec<(u64, u64)>,
}

impl Dev {
    fn check(&self, off: u64, n: usize) -> io::Result<()> {
        let end = off.checked_add(n as u64).filter(|&e| e <= self.len);
        if end.is_none() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "past the end of the member"));
        }
        Ok(())
    }

    fn read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(off, buf.len())?;
        let end = off + buf.len() as u64;
        if self.bad.iter().any(|&(s, l)| s < end && off < s.saturating_add(l)) {
            return Err(io::Error::other("bad block of the member"));
        }
        crate::disk::read_exact_at(&*self.src, self.base + off, buf)
    }

    fn write(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.check(off, buf.len())?;
        crate::disk::write_all_at(&*self.src, self.base + off, buf)
    }
}

enum Geometry {
    Linear { starts: Vec<u64> },
    Raid0 { zones: Vec<Zone>, orig: bool },
    Raid1,
    Parity { level: Level, layout: u32 },
    Raid10(R10Geo),
}

/// An assembled md array.
pub struct MdArray {
    devs: Vec<Option<Dev>>,
    geo: Geometry,
    chunk: u64,
    size: u64,
    writable: bool,
    info: ArrayInfo,
    lock: Mutex<()>,
    /// The spares of a writable array: their superblocks are stamped too.
    spares: Vec<Box<dyn DiskSource>>,
    /// What is recorded while the array is written (devices by role, then
    /// the spares); `None` when there is no redundancy.
    intent: Option<Intent>,
}

fn unsupported(m: impl Into<String>) -> FsError {
    FsError::Unsupported(m.into())
}

fn bad(m: impl Into<String>) -> FsError {
    FsError::BadImage(m.into())
}

fn uuid_text(sb: &MdSuper) -> String {
    let b = &sb.uuid;
    let word = |i: usize| {
        let a = [b[i], b[i + 1], b[i + 2], b[i + 3]];
        // A 0.90 superblock keeps host-order words; a 1.x one is a byte string.
        if sb.format == SbFormat::V090 {
            if sb.big_endian { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
        } else {
            u32::from_be_bytes(a)
        }
    };
    format!("{:08x}:{:08x}:{:08x}:{:08x}", word(0), word(4), word(8), word(12))
}

fn same_array(a: &MdSuper, b: &MdSuper) -> bool {
    a.uuid == b.uuid
        && a.level_number == b.level_number
        && a.layout == b.layout
        && a.chunk_sectors == b.chunk_sectors
        && a.raid_disks == b.raid_disks
}

/// The update the array is at, and what each member is: its state and, when
/// it holds data, its place.
fn member_states(inputs: &[MemberInput], n: usize) -> Result<(u64, MemberStates)> {
    // The freshest member and, with it, the role table the others are
    // judged by.
    let active = |s: &MdSuper| matches!(s.role, Role::Active(_) | Role::Rebuilding(_));
    let fresh = inputs
        .iter()
        .filter(|m| active(&m.sb))
        .max_by_key(|m| m.sb.events)
        .ok_or_else(|| bad("no member of the array holds data"))?;
    let events = fresh.sb.events;
    let fresh_table = fresh.sb.table.clone();

    // What each member is.
    let mut states: Vec<(MemberState, Option<usize>)> = Vec::new();
    let mut owner: Vec<Option<usize>> = vec![None; n];
    for (i, m) in inputs.iter().enumerate() {
        let own_active = active(&m.sb);
        let mut role = m.sb.role;
        if own_active && m.sb.events < events {
            // Behind: its own table is not to be trusted (md.c).
            if m.sb.events + 1 < events {
                states.push((MemberState::Stale, None));
                continue;
            }
            role = fresh_table.get(m.sb.dev_number as usize).copied().unwrap_or(Role::Spare);
        }
        let (st, slot) = match role {
            Role::Spare | Role::Journal => (MemberState::Spare, None),
            Role::Faulty => (MemberState::Faulty, None),
            Role::Rebuilding(_) => (MemberState::Rebuilding, None),
            Role::Active(r) if (r as usize) < n => {
                let replaced = match owner[r as usize] {
                    None => true,
                    Some(j) => {
                        let o = &inputs[j].sb;
                        // A real member wins over a replacement; the
                        // fresher one over the other.
                        (o.replacement && !m.sb.replacement) || (o.replacement == m.sb.replacement && m.sb.events > o.events)
                    }
                };
                if replaced {
                    if let Some(j) = owner[r as usize] {
                        states[j] = (MemberState::Stale, None);
                    }
                    owner[r as usize] = Some(i);
                    (MemberState::Active, Some(r as usize))
                } else {
                    (MemberState::Stale, None)
                }
            }
            Role::Active(_) => (MemberState::Stale, None),
        };
        states.push((st, slot));
    }
    Ok((events, states))
}

type MemberStates = Vec<(MemberState, Option<usize>)>;

/// What the members give, one by one: the devices by role, what keeps the
/// array from being written and what writing it must record.
struct Collected {
    devs: Vec<Option<Dev>>,
    write_block: Vec<String>,
    all_clean: bool,
    infos: Vec<MemberInfo>,
    records: Vec<Option<Record>>,
    spares: Vec<Box<dyn DiskSource>>,
    spare_records: Vec<Record>,
}

fn collect_members(
    inputs: Vec<MemberInput>,
    states: &MemberStates,
    events: u64,
    level: Level,
    writable: bool,
) -> Result<Collected> {
    let n = inputs.first().map_or(0, |m| m.sb.raid_disks as usize);
    // The devices by role.
    let mut devs: Vec<Option<Dev>> = (0..n).map(|_| None).collect();
    let mut write_block: Vec<String> = Vec::new();
    let mut all_clean = true;
    let mut infos: Vec<MemberInfo> = Vec::new();
    let mut inputs = inputs;
    let redundant = writable && !matches!(level, Level::Linear | Level::Raid0);
    let mut records: Vec<Option<Record>> = (0..n).map(|_| None).collect();
    let mut spares: Vec<Box<dyn DiskSource>> = Vec::new();
    let mut spare_records: Vec<Record> = Vec::new();
    for (i, m) in inputs.drain(..).enumerate() {
        let (st, slot) = states[i];
        infos.push(MemberInfo { label: m.label.clone(), slot, state: st });
        if st == MemberState::Rebuilding {
            write_block.push("a device of the array is being rebuilt".into());
        }
        if st == MemberState::Spare && redundant {
            spare_records.push(record(&*m.src, m.offset, &m.sb, false).map_err(FsError::Io)?);
            spares.push(m.src);
            continue;
        }
        if st != MemberState::Active {
            continue;
        }
        let Some(slot) = slot else { continue };
        let sb = &m.sb;
        if sb.events != events {
            write_block.push("the superblocks of the members are not all at the same update".into());
        }
        if sb.replacement {
            write_block.push("a device replacement is in progress".into());
        }
        if sb.errors {
            write_block.push("the array records errors".into());
        }
        let counts = !matches!(level, Level::Linear | Level::Raid0);
        if counts && !sb.clean {
            all_clean = false;
            write_block.push("the array was not shut down cleanly (a resync is pending)".into());
        }
        match super::read_bitmap(&*m.src, m.offset, m.size, sb) {
            BitmapState::Clean => {}
            BitmapState::Dirty(w) | BitmapState::Unusable(w) => write_block.push(w),
        }
        let bad_list = super::read_bad_blocks(&*m.src, m.offset, m.size, sb)?;
        if !bad_list.is_empty() {
            write_block.push("a member lists bad blocks".into());
        }
        let data_off = sb
            .data_offset
            .checked_mul(512)
            .ok_or_else(|| bad("the data offset of a member is out of range"))?;
        let len = sb
            .data_size
            .checked_mul(512)
            .ok_or_else(|| bad("the data size of a member is out of range"))?;
        if data_off.checked_add(len).is_none_or(|e| e > m.size) {
            // The formats with the superblock at the end keep the data at
            // the start: an array cut short is read as far as it goes.
            if !matches!(sb.format, SbFormat::V090 | SbFormat::V10) || data_off >= m.size {
                return Err(bad("the data of a member lies outside the device"));
            }
            write_block.push("the data of a member reaches past the end of the device".into());
        }
        if redundant {
            records[slot] = Some(record(&*m.src, m.offset, sb, true).map_err(FsError::Io)?);
        }
        devs[slot] = Some(Dev {
            src: m.src,
            base: m.offset + data_off,
            len,
            bad: bad_list.into_iter().map(|(s, l)| (s.saturating_mul(512), l.saturating_mul(512))).collect(),
        });
    }
    Ok(Collected { devs, write_block, all_clean, infos, records, spares, spare_records })
}

/// Level by level: what is needed to run, and how big the array is.
fn geometry(head: &MdSuper, level: Level, devs: &[Option<Dev>], chunk: u64, all_clean: bool) -> Result<(Geometry, u64)> {
    let n = head.raid_disks as usize;
    let present = devs.iter().flatten().count();
    let missing = n - present;
    let dev_bytes = |d: &Option<Dev>| d.as_ref().map(|d| d.len);
    let dev_sectors = head.dev_sectors;
    // It comes from one superblock and every level but linear and RAID0
    // computes with it: no present member may be smaller.
    if !matches!(level, Level::Linear | Level::Raid0) {
        let used = dev_sectors.checked_mul(512).ok_or_else(|| bad("the array is too large"))?;
        if devs.iter().flatten().any(|d| d.len < used) {
            return Err(bad("a member is smaller than the size the array uses of each device"));
        }
    }
    let (geo, size) = match level {
        Level::Linear => {
            if missing > 0 {
                return Err(bad("a device of a linear array is missing"));
            }
            let mut starts = Vec::with_capacity(n + 1);
            let mut acc = 0u64;
            for d in devs {
                starts.push(acc);
                let mut l = dev_bytes(d).unwrap_or(0);
                l -= l.checked_rem(chunk).unwrap_or(0);
                acc = acc.checked_add(l).ok_or_else(|| bad("the array is too large"))?;
            }
            starts.push(acc);
            (Geometry::Linear { starts }, acc)
        }
        Level::Raid0 => {
            if missing > 0 {
                return Err(bad("a device of a RAID0 array is missing"));
            }
            if chunk == 0 {
                return Err(bad("the RAID0 array has no chunk size"));
            }
            let sizes: Vec<u64> = devs.iter().map(|d| dev_bytes(d).unwrap_or(0)).collect();
            let zones = geom::raid0_zones(&sizes, chunk).map_err(bad)?;
            let orig = if zones.len() == 1 || zones[1].devs.len() == 1 {
                true
            } else if head.raid0_layout && (head.layout == 1 || head.layout == 2) {
                head.layout == 1
            } else {
                return Err(unsupported("a RAID0 array of devices of different sizes has no layout recorded"));
            };
            let size = zones.last().map(|z| z.end).unwrap_or(0);
            (Geometry::Raid0 { zones, orig }, size)
        }
        Level::Raid1 => {
            if present == 0 {
                return Err(bad("no device of the mirror is present"));
            }
            let size = dev_sectors.checked_mul(512).ok_or_else(|| bad("the array is too large"))?;
            (Geometry::Raid1, size)
        }
        Level::Raid4 | Level::Raid5 | Level::Raid6 => {
            if !chunk.is_power_of_two() || chunk < 4096 {
                return Err(bad("the chunk size of the array is not valid"));
            }
            if !geom::parity_layout_valid(level, head.layout) {
                return Err(unsupported(format!("unknown RAID layout {}", head.layout)));
            }
            if n <= level.parity() || (level == Level::Raid6 && n < 4) {
                return Err(bad("too few devices for the level"));
            }
            if level == Level::Raid6 && n > 255 {
                return Err(bad("too many devices for RAID6"));
            }
            if missing > level.parity() {
                return Err(bad("too many devices of the array are missing"));
            }
            if missing > 0 && !all_clean {
                return Err(bad("the array is degraded and was not shut down cleanly: it cannot be started safely"));
            }
            let size = geom::raid5_size(level, dev_sectors, head.chunk_sectors, n as u64);
            (Geometry::Parity { level, layout: head.layout }, size)
        }
        Level::Raid10 => {
            let g = R10Geo::new(head.layout, n as u64, head.chunk_sectors, dev_sectors)
                .ok_or_else(|| unsupported(format!("unknown RAID layout {}", head.layout)))?;
            // Every chunk needs a copy.
            let mut v = Vec::new();
            for c in 0..(n as u64 * 2) {
                g.locate(c * g.chunk, &mut v);
                if !v.iter().any(|&(d, _)| devs[d].is_some()) {
                    return Err(bad("too many devices of the array are missing"));
                }
            }
            let size = g.size();
            (Geometry::Raid10(g), size)
        }
    };
    // Each member must hold what the array puts on it.
    let need = match &geo {
        Geometry::Raid1 | Geometry::Parity { .. } => dev_sectors.saturating_mul(512),
        Geometry::Raid10(g) => g.dev_bytes,
        _ => 0,
    };
    if devs.iter().flatten().any(|d| d.len < need) {
        return Err(bad("a member is smaller than the size the array uses of each device"));
    }
    Ok((geo, size))
}

impl MdArray {
    /// Puts the members together. With `writable` the array is only returned
    /// when it can be written (`FsError::WriteRefused` says why not).
    pub fn assemble(inputs: Vec<MemberInput>, writable: bool) -> Result<MdArray> {
        let first = inputs.first().ok_or_else(|| bad("no member of the array was found"))?;
        let head = first.sb.clone();
        for m in &inputs {
            if !same_array(&head, &m.sb) {
                return Err(bad("a member has another superblock than the rest of the array"));
            }
        }
        // What this version cannot handle, from any member.
        let mut why: Vec<String> = Vec::new();
        for m in &inputs {
            for u in &m.sb.unsupported {
                if !why.contains(u) {
                    why.push(u.clone());
                }
            }
        }
        if let Some(first) = why.first() {
            return Err(unsupported(first.clone()));
        }
        let level = head.level.ok_or_else(|| unsupported(format!("unknown RAID level {}", head.level_number)))?;
        let n = head.raid_disks as usize;
        if head.raid_disks == 0 || head.raid_disks > MAX_DISKS {
            return Err(bad("the number of devices of the array is out of range"));
        }
        let chunk = head.chunk_sectors * crate::disk::SECTOR;
        if chunk > MAX_CHUNK {
            return Err(bad("the chunk size of the array is out of range"));
        }

        let (events, states) = member_states(&inputs, n)?;

        let Collected { devs, mut write_block, all_clean, infos, records, spares, spare_records } =
            collect_members(inputs, &states, events, level, writable)?;
        let redundant = writable && !matches!(level, Level::Linear | Level::Raid0);
        let present = devs.iter().flatten().count();
        let missing = n - present;
        if missing > 0 {
            write_block.push("a device of the array is missing".into());
        }
        let (geo, size) = geometry(&head, level, &devs, chunk, all_clean)?;
        write_block.sort();
        write_block.dedup();
        let info = ArrayInfo {
            uuid: head.uuid,
            uuid_text: uuid_text(&head),
            name: head.name.clone(),
            format: head.format,
            level,
            layout: super::layout_name(level, head.layout),
            chunk_kib: chunk / 1024,
            raid_disks: n,
            present,
            members: infos,
            size,
            events,
            write_block: write_block.first().cloned(),
        };
        if writable
            && let Some(w) = &info.write_block {
                return Err(FsError::WriteRefused(w.clone()));
            }
        // A writable array has every device.
        let intent = redundant.then(|| Intent::new(records.into_iter().flatten().chain(spare_records).collect()));
        Ok(MdArray {
            spares,
            intent,
            devs,
            geo,
            chunk,
            size,
            writable,
            info,
            lock: Mutex::new(()),
        })
    }

    /// What the volume information shows.
    pub fn info(&self) -> &ArrayInfo {
        &self.info
    }

    fn dev(&self, i: usize) -> Option<&Dev> {
        self.devs.get(i).and_then(|d| d.as_ref())
    }

    /// The sources in the order of the records of `intent`.
    fn record_sources(&self) -> Vec<&dyn DiskSource> {
        self.devs.iter().flatten().map(|d| &*d.src).chain(self.spares.iter().map(|s| &**s)).collect()
    }

    /// The bytes the bitmap counts for a write of `len` bytes at `off`: of
    /// the array for RAID10, else of each device.
    fn bitmap_range(&self, off: u64, len: u64) -> (u64, u64) {
        match &self.geo {
            Geometry::Parity { level, .. } => {
                let stripe = self.chunk * (self.devs.len() - level.parity()) as u64;
                (off / stripe * self.chunk, (off + len).div_ceil(stripe) * self.chunk)
            }
            _ => (off, off + len),
        }
    }

    fn write_pieces(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if let Geometry::Parity { level, layout } = &self.geo {
            return geom::write_parity(self, *level, *layout, self.chunk, offset, buf);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let off = offset + done as u64;
            let take = self.piece(off, (buf.len() - done) as u64) as usize;
            self.write_piece(off, &buf[done..done + take])?;
            done += take;
        }
        Ok(())
    }

    fn lost(what: &str) -> io::Error {
        io::Error::other(format!("{what}: not enough devices to read it"))
    }

    /// The bytes that can be handled in one piece from `off`, at most `rem`.
    fn piece(&self, off: u64, rem: u64) -> u64 {
        match &self.geo {
            Geometry::Linear { starts } => {
                let i = linear_member(starts, off);
                let end = starts.get(i + 1).copied().unwrap_or(self.size);
                rem.min(end.saturating_sub(off))
            }
            Geometry::Raid1 => rem,
            _ => rem.min(self.chunk - off % self.chunk),
        }
    }

    fn read_piece(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match &self.geo {
            Geometry::Linear { starts } => {
                let i = linear_member(starts, off);
                let d = self.dev(i).ok_or_else(|| Self::lost("a linear member"))?;
                d.read(off - starts[i], buf)
            }
            Geometry::Raid0 { zones, orig } => {
                let (i, at) = geom::raid0_locate(zones, self.chunk, *orig, off)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "past the end of the array"))?;
                let d = self.dev(i).ok_or_else(|| Self::lost("a RAID0 member"))?;
                d.read(at, buf)
            }
            Geometry::Raid1 => {
                geom::first_copy(self.devs.iter().flatten(), Self::lost("the mirror"), |d| Some(d.read(off, buf)))
            }
            Geometry::Raid10(g) => {
                let mut copies = Vec::new();
                g.locate(off, &mut copies);
                geom::first_copy(copies, Self::lost("a RAID10 chunk"), |(di, at)| self.dev(di).map(|d| d.read(at, buf)))
            }
            Geometry::Parity { level, layout } => {
                geom::read_parity(self, *level, *layout, self.chunk, off, buf, |i, at, buf| {
                    self.dev(i).is_some_and(|d| d.read(at, buf).is_ok())
                })
            }
        }
    }

    fn write_piece(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        match &self.geo {
            Geometry::Linear { starts } => {
                let i = linear_member(starts, off);
                let d = self.dev(i).ok_or_else(|| Self::lost("a linear member"))?;
                d.write(off - starts[i], buf)
            }
            Geometry::Raid0 { zones, orig } => {
                let (i, at) = geom::raid0_locate(zones, self.chunk, *orig, off)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "past the end of the array"))?;
                let d = self.dev(i).ok_or_else(|| Self::lost("a RAID0 member"))?;
                d.write(at, buf)
            }
            Geometry::Raid1 => {
                for d in &self.devs {
                    let d = d.as_ref().ok_or_else(|| Self::lost("the mirror"))?;
                    d.write(off, buf)?;
                }
                Ok(())
            }
            Geometry::Raid10(g) => {
                let mut copies = Vec::new();
                g.locate(off, &mut copies);
                for (di, at) in copies {
                    let d = self.dev(di).ok_or_else(|| Self::lost("a RAID10 chunk"))?;
                    d.write(at, buf)?;
                }
                Ok(())
            }
            Geometry::Parity { .. } => unreachable_parity(),
        }
    }
}

impl geom::Members for MdArray {
    fn width(&self) -> usize {
        self.devs.len()
    }

    fn read_member(&self, i: usize, at: u64, buf: &mut [u8]) -> io::Result<()> {
        self.dev(i).ok_or_else(|| Self::lost("a stripe"))?.read(at, buf)
    }

    fn write_member(&self, i: usize, at: u64, data: &[u8]) -> io::Result<()> {
        self.dev(i).ok_or_else(|| Self::lost("a stripe"))?.write(at, data)
    }

    fn lost(&self) -> io::Error {
        Self::lost("a stripe")
    }
}

impl Drop for MdArray {
    fn drop(&mut self) {
        // A failure leaves the array marked, which is what it must be then.
        let _ = self.flush();
    }
}

/// What is recorded on the member at byte `offset` of `src`.
fn record(src: &dyn DiskSource, offset: u64, sb: &MdSuper, with_bitmap: bool) -> io::Result<Record> {
    let at = offset + sb.sb_pos;
    let stamp = match sb.format {
        SbFormat::V090 => Stamp::Md090 { at, big_endian: sb.big_endian },
        _ => Stamp::Md1 { at },
    };
    Record::new(src, stamp, sb.bitmap_pos.filter(|_| with_bitmap).map(|p| offset + p))
}

#[cold]
fn unreachable_parity() -> io::Result<()> {
    Err(io::Error::other("parity arrays are written by stripe"))
}

impl DiskSource for MdArray {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let total = (buf.len() as u64).min(self.size - offset) as usize;
        // a stripe being written is half old: a rebuild from it would be wrong
        let _g = unpoisoned(&self.lock);
        let mut done = 0usize;
        while done < total {
            let off = offset + done as u64;
            let take = self.piece(off, (total - done) as u64) as usize;
            self.read_piece(off, &mut buf[done..done + take])?;
            done += take;
        }
        Ok(total)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "source opened read-only"));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if offset.checked_add(buf.len() as u64).is_none_or(|e| e > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "write past the end of the device"));
        }
        let _g = unpoisoned(&self.lock);
        if let Some(intent) = &self.intent {
            let (from, to) = self.bitmap_range(offset, buf.len() as u64);
            intent.begin(&self.record_sources(), from, to)?;
        }
        self.write_pieces(offset, buf).inspect_err(|_| {
            if let Some(intent) = &self.intent {
                intent.fail();
            }
        })?;
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        let _g = unpoisoned(&self.lock);
        for d in self.devs.iter().flatten() {
            d.src.flush()?;
        }
        match &self.intent {
            Some(intent) => intent.end(&self.record_sources()),
            None => Ok(()),
        }
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}
