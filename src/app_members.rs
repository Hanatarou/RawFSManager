//! Finding the other devices of a volume that spans several (btrfs, ZFS,
//! APFS, XFS with a real-time device, F2FS, an ext4 external journal) and
//! opening the right engine over them.

use super::*;
use crate::sync_util::unpoisoned;
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most files of a folder looked at when searching for the other parts of
/// a volume.
const MAX_FOLDER_CANDIDATES: usize = 512;

/// Where a companion of a volume (external journal, log, container of the
/// same passphrase) may be: like `member_candidates`, but the files of the
/// folder count whatever their extension (a journal is often named
/// differently from the volume it serves).
pub(super) fn companion_candidates(path: &str, extra: &[String]) -> Vec<String> {
    candidates(path, extra, false)
}

/// Whether a device opens without asking. The answer is kept for a few
/// seconds: one open asks for the same disks several times.
fn opens_quietly(path: &str) -> bool {
    static SEEN: Mutex<BTreeMap<String, (Instant, bool)>> = Mutex::new(BTreeMap::new());
    let seen = unpoisoned(&SEEN).get(path).copied();
    if let Some((at, ok)) = seen
        && at.elapsed() < Duration::from_secs(3)
    {
        return ok;
    }
    let ok = FileSource::open_quiet(path).is_ok();
    let mut seen = unpoisoned(&SEEN);
    // Old answers go, so the list holds only what was asked about lately.
    seen.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(3));
    seen.insert(path.to_string(), (Instant::now(), ok));
    ok
}

/// The source itself, the disks of the machine and the files of its folder
/// (images only): all of them, or only those with its extension. `extra` are
/// the files the user named by hand as parts of the volume.
fn candidates(path: &str, extra: &[String], same_ext: bool) -> Vec<String> {
    let mut candidates = vec![path.to_string()];
    candidates.extend_from_slice(extra);
    candidates.extend(crate::diskenum::list_disks().into_iter().map(|d| d.path));
    if !crate::disk::is_device_path(path) {
        let file = std::path::Path::new(path);
        let folder = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        if let Ok(list) = std::fs::read_dir(folder) {
            candidates.extend(
                list.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && (!same_ext || p.extension() == file.extension()))
                    .take(MAX_FOLDER_CANDIDATES)
                    .filter_map(|p| p.to_str().map(str::to_string)),
            );
        }
    }
    // Looking around never asks for Administrator rights: a device nobody
    // named is only tried when it opens without asking.
    candidates.retain(|c| {
        c == path || extra.contains(c) || !crate::disk::is_device_path(c) || opens_quietly(c)
    });
    candidates
}

/// Where the other devices of a multi-device volume may be: the source
/// itself, the disks of the machine and the files of the same kind in the
/// same folder (for images).
pub(super) fn member_candidates(path: &str, extra: &[String]) -> Vec<String> {
    candidates(path, extra, true)
}

/// Where the members of a volume inside LUKS containers may be: the
/// containers that opened with the same passphrase. Without LUKS, the usual
/// candidates.
pub(super) fn volume_candidates(path: &str, luks: &Option<LuksKey>, extra: &[String]) -> Vec<String> {
    match luks {
        Some(k) => {
            let mut v = vec![path.to_string()];
            v.extend(k.siblings.iter().map(|s| s.path.clone()));
            v
        }
        None => member_candidates(path, extra),
    }
}

/// Where a volume can start on a device: the device itself and each of its
/// partitions.
fn scan_offsets(src: &dyn DiskSource) -> Vec<u64> {
    std::iter::once(0)
        .chain(
            crate::disk::gpt::scan_partitions(src)
                .into_iter()
                .map(|p| p.start_offset),
        )
        .collect()
}

/// Walks the candidates of `path` (see `volume_candidates`). `visit` is
/// called with `Some(offset)` for every place a volume can start on a
/// candidate, and once with `None` after the last of a candidate; the
/// answer to that call tells whether the search is complete.
fn scan_members(
    path: &str,
    luks: &Option<LuksKey>,
    extra: &[String],
    mut visit: impl FnMut(&str, &dyn DiskSource, Option<u64>) -> bool,
) {
    for candidate in volume_candidates(path, luks, extra) {
        let Ok(src) = open_volume_source(&candidate, Access::Read, luks) else {
            continue;
        };
        for offset in scan_offsets(&*src) {
            visit(&candidate, &*src, Some(offset));
        }
        if visit(&candidate, &*src, None) {
            break;
        }
    }
}

/// What has been found of a volume that spans several devices, told apart
/// from other volumes by what each device says of itself.
trait DeviceSet {
    type Device;
    /// Takes the device in if it belongs here and is not one already taken.
    fn take(&mut self, device: Self::Device) -> bool;
    fn complete(&self) -> bool;
}

/// The devices of the volume at `base` of `path`: itself and the ones found
/// on the disks, partitions and image files around. `identify` reads what a
/// device says of itself; `start` gives the set the first one opens, none
/// when the volume needs no other.
fn gather<S: DeviceSet>(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    missing: &mut bool,
    identify: impl Fn(&dyn DiskSource, u64) -> Option<S::Device>,
    start: impl FnOnce(S::Device) -> Option<S>,
) -> Vec<(String, u64)> {
    let mut members = vec![(path.to_string(), base)];
    let first = open_volume_source(path, Access::Read, luks).ok().and_then(|s| identify(&*s, base));
    let Some(mut set) = first.and_then(start) else {
        return members;
    };
    scan_members(path, luks, extra, |candidate, src, offset| {
        let Some(offset) = offset else {
            return set.complete();
        };
        if identify(src, offset).is_some_and(|d| set.take(d)) {
            members.push((candidate.to_string(), offset));
        }
        false
    });
    *missing = !set.complete();
    members
}

struct ZfsDevices {
    pool: u64,
    /// Top-level groups the pool has.
    top_count: u64,
    found: Vec<u64>,
    needed: HashSet<u64>,
    groups: Vec<Vec<u64>>,
}

impl DeviceSet for ZfsDevices {
    type Device = crate::fs_zfs::ZfsMember;

    fn take(&mut self, m: Self::Device) -> bool {
        if m.pool_guid != self.pool || self.found.contains(&m.guid) {
            return false;
        }
        self.found.push(m.guid);
        self.needed.extend(m.siblings.iter().copied());
        if !self.groups.contains(&m.siblings) {
            self.groups.push(m.siblings);
        }
        true
    }

    fn complete(&self) -> bool {
        self.needed.iter().all(|g| self.found.contains(g)) && self.groups.len() as u64 >= self.top_count
    }
}

/// The devices of the ZFS pool found at `base` of `path` (mirrors, stripes,
/// raidz).
pub(super) fn zfs_members(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    missing: &mut bool,
) -> Vec<(String, u64)> {
    gather(path, base, luks, extra, missing, crate::fs_zfs::identify, |first: crate::fs_zfs::ZfsMember| {
        (first.siblings.len() > 1 || first.top_count > 1).then(|| ZfsDevices {
            pool: first.pool_guid,
            top_count: first.top_count,
            found: vec![first.guid],
            needed: first.siblings.iter().copied().collect(),
            groups: vec![first.siblings],
        })
    })
}

/// The other devices of a volume, among `path` and its candidates: the
/// (path, offset) of every one for which `is_member` holds (offsets: the
/// whole device and each partition).
pub(super) fn find_companions(
    path: &str,
    luks: &Option<LuksKey>,
    extra: &[String],
    mut is_member: impl FnMut(&dyn DiskSource, u64) -> bool,
) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let candidates = match luks {
        Some(_) => volume_candidates(path, luks, extra),
        None => companion_candidates(path, extra),
    };
    for cand in candidates {
        if cand == path {
            continue;
        }
        let Ok(src) = open_volume_source(&cand, Access::Read, luks) else { continue };
        for off in scan_offsets(&*src) {
            if is_member(&*src, off) {
                out.push((cand.clone(), off));
                return out;
            }
        }
    }
    out
}

/// The device holding the external journal of the ext2/3/4 volume at `base`
/// of `path`, if the volume has one.
pub(super) fn ext4_journal_device(path: &str, base: u64, luks: &Option<LuksKey>, extra: &[String]) -> Option<(String, u64)> {
    let src = open_volume_source(path, Access::Read, luks).ok()?;
    let uuid = crate::fs_ext4::external_journal_uuid(&*src, base)?;
    find_companions(path, luks, extra, |s, off| crate::fs_ext4::is_journal_device(s, off, &uuid))
        .into_iter()
        .next()
}

/// The volume at `base` of `path` and the companions that `detect` says it
/// needs: `is_companion` recognizes them on the disks and files.
fn with_companions<T>(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    detect: impl Fn(&dyn DiskSource, u64) -> Option<T>,
    is_companion: impl Fn(&dyn DiskSource, u64, &T) -> bool,
) -> Vec<(String, u64)> {
    let mut members = vec![(path.to_string(), base)];
    let Some(src) = open_volume_source(path, Access::Read, luks).ok() else { return members };
    if let Some(want) = detect(&*src, base) {
        members.extend(find_companions(path, luks, extra, |s, off| is_companion(s, off, &want)));
    }
    members
}

/// The HFS+ volume at `base` of `path` and, when its journal is external, the
/// device that holds the journal (found by the header at the place the
/// journal info block names).
pub(super) fn hfsplus_members(path: &str, base: u64, luks: &Option<LuksKey>, extra: &[String]) -> Vec<(String, u64)> {
    with_companions(path, base, luks, extra, crate::fs_hfsplus::external_journal, crate::fs_hfsplus::is_journal_device)
}

/// The main device of an APFS container and, for a Fusion container, its
/// tier 2 device (found by the Fusion UUID on the disks and the files of the
/// same folder).
pub(super) fn apfs_members(path: &str, base: u64, luks: &Option<LuksKey>, extra: &[String]) -> Vec<(String, u64)> {
    with_companions(path, base, luks, extra, crate::fs_apfs::fusion_main_uuid, crate::fs_apfs::is_fusion_tier2)
}

/// The data device of an XFS volume and, when its log is external, the
/// device with the log.
pub(super) fn xfs_members(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    rt: Option<&str>,
) -> Vec<(String, u64)> {
    let mut members = vec![(path.to_string(), base)];
    let Some(src) = open_volume_source(path, Access::Read, luks).ok() else { return members };
    let mut log_found = true;
    if let Some(uuid) = crate::fs_xfs::external_log_uuid(&*src, base) {
        let found = find_companions(path, luks, extra, |s, off| crate::fs_xfs::is_log_of(s, off, &uuid));
        log_found = !found.is_empty();
        members.extend(found);
    }
    // The realtime device is the one the user chose. Without its log the
    // volume cannot be opened in full, so it is not added.
    if let (Some(rt), true) = (rt, log_found) {
        members.push((rt.to_string(), 0));
    }
    members
}

/// Whether a device the user named can be the next device of an F2FS volume
/// that wants `want` bytes of it: a file or disk of about that size (a
/// device much larger or smaller is some other disk).
pub(super) fn f2fs_extra_fits(path: &str, want: Option<u64>) -> bool {
    let Some(want) = want else { return true };
    let Ok(src) = open_volume_source(path, Access::Read, &None) else { return false };
    src.size().is_ok_and(|n| n >= want && n - want <= (1 << 20))
}

/// The devices of an F2FS volume that spans several: the first holds the
/// superblock, which names the others (looked for beside it).
pub(super) fn f2fs_members(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    missing: &mut bool,
) -> Vec<(String, u64)> {
    let mut members = vec![(path.to_string(), base)];
    let Some(src) = open_volume_source(path, Access::Read, luks).ok() else { return members };
    let names = crate::fs_f2fs::device_list(&*src, base);
    if names.len() < 2 {
        return members;
    }
    if luks.is_some() {
        return f2fs_members_in_luks(path, base, luks, extra, missing, &names, &*src);
    }
    let folder = std::path::Path::new(path).parent().map(|p| p.to_path_buf()).unwrap_or_default();
    // Devices the user named by hand stand in for those not beside the first.
    let mut named = extra.to_vec();
    let sizes = crate::fs_f2fs::device_sizes(&*src, base);
    for (i, name) in names.iter().enumerate().skip(1) {
        let wanted = leaf(name);
        let cand = folder.join(wanted);
        if cand.exists() {
            members.push((cand.to_string_lossy().into_owned(), 0));
        } else if let Some(at) = named
            .iter()
            .position(|e| leaf(e) == wanted)
            .or_else(|| (!named.is_empty()).then_some(0))
            .filter(|&at| f2fs_extra_fits(&named[at], sizes.get(i).copied()))
        {
            members.push((named.remove(at), 0));
        } else {
            // A device that cannot be found: the volume opens as it is, the
            // engine says it spans several and the app asks for the device.
            *missing = true;
            return vec![(path.to_string(), base)];
        }
    }
    members
}

/// The devices of an F2FS volume whose devices are LUKS containers: the
/// container's file name says nothing, so each device after the first is the
/// container (of the same passphrase) whose file has the name the superblock
/// gives or, failing that, whose decrypted size is the device's (the
/// superblock's length, plus up to the alignment mkfs leaves).
pub(super) fn f2fs_members_in_luks(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    missing: &mut bool,
    names: &[String],
    first: &dyn DiskSource,
) -> Vec<(String, u64)> {
    let alone = vec![(path.to_string(), base)];
    let sizes = crate::fs_f2fs::device_sizes(first, base);
    let mut pool: Vec<String> = volume_candidates(path, luks, extra).into_iter().filter(|c| c != path).collect();
    pool.sort();
    for e in extra {
        if e != path && !pool.contains(e) {
            pool.push(e.clone());
        }
    }
    let mut members = alone.clone();
    for (i, name) in names.iter().enumerate().skip(1) {
        let want = sizes.get(i).copied().unwrap_or(0);
        let by_name = pool.iter().position(|c| leaf(c) == leaf(name));
        // By size only when one container fits: two of the same size cannot
        // be told apart (the devices after the first carry no header).
        let by_size = || {
            let fits: Vec<usize> = (0..pool.len())
                .filter(|&k| {
                    open_volume_source(&pool[k], Access::Read, luks)
                        .ok()
                        .and_then(|s| s.size().ok())
                        .is_some_and(|n| n >= want && n - want <= (4 << 20))
                })
                .collect();
            (fits.len() == 1).then(|| fits[0])
        };
        if let Some(at) = by_name.or_else(by_size) { members.push((pool.remove(at), 0)) } else {
            *missing = true;
            return alone;
        }
    }
    members
}

/// Before a member device is opened for writing: the Windows volumes on its
/// partition are locked (those of the main device already were). Inside a LUKS
/// container the offsets are not the device's, and the container was locked.
fn lock_member(path: &str, base: u64, writable: bool, luks: &Option<LuksKey>) -> FsResult<()> {
    if writable && luks.is_none() {
        crate::volume_lock::acquire_member(path, base).map_err(|e| FsError::Io(e.into_io()))?;
    }
    Ok(())
}

/// Opens every device of a volume, locking first those that will be written.
fn open_member_sources(
    members: &[(String, u64)],
    writable: bool,
    luks: &Option<LuksKey>,
) -> FsResult<Vec<(Box<dyn DiskSource>, u64)>> {
    members
        .iter()
        .map(|(path, base)| {
            lock_member(path, *base, writable, luks)?;
            let src = open_volume_source(path, Access::when(writable), luks).map_err(FsError::Io)?;
            Ok((src, *base))
        })
        .collect()
}

/// Opens an F2FS volume over several devices, or an XFS volume with its
/// log on another.
pub(super) fn open_members_engine(
    kind: &str,
    members: &[(String, u64)],
    writable: bool,
    luks: &Option<LuksKey>,
) -> FsResult<Box<dyn Engine>> {
    let sources = open_member_sources(members, writable, luks)?;
    if kind == "f2fs" {
        return crate::fs_f2fs::open_devices(sources, writable);
    }
    let mut it = sources.into_iter();
    match (kind, it.next(), it.next(), it.next()) {
        ("hfsplus", Some((main, base)), Some(journal), None) => {
            crate::fs_hfsplus::open_with_journal(main, base, Some(journal), writable)
        }
        ("apfs", Some((main, base)), Some((t2, t2base)), None) => {
            crate::fs_apfs::open_fusion(main, base, t2, t2base, writable)
        }
        // The members after the data device: the log when the volume's log
        // is external, then the realtime device.
        ("xfs", Some((data, base)), Some(second), third) => {
            let external = crate::fs_xfs::external_log_uuid(&*data, base).is_some();
            let (log, rt) = if external { (Some(second), third) } else { (None, Some(second)) };
            crate::fs_xfs::open_with_devices_dev(data, base, log, rt, writable)
        }
        _ => Err(FsError::BadImage(kind.to_string())),
    }
}

/// Opens a ZFS pool from all its devices.
pub(super) fn open_zfs_devices(
    members: &[(String, u64)],
    writable: bool,
    luks: &Option<LuksKey>,
) -> FsResult<Box<dyn Engine>> {
    let sources = open_member_sources(members, writable, luks)?;
    crate::fs_zfs::open_members(sources, writable)
}

struct BtrfsDevices {
    fsid: [u8; 16],
    count: u64,
    found: Vec<u64>,
}

impl DeviceSet for BtrfsDevices {
    type Device = crate::fs_btrfs::Member;

    fn take(&mut self, m: Self::Device) -> bool {
        let new = m.fsid == self.fsid && !self.found.contains(&m.device);
        if new {
            self.found.push(m.device);
        }
        new
    }

    fn complete(&self) -> bool {
        self.found.len() as u64 >= self.count
    }
}

/// The devices of the btrfs volume found at `base` of `path`: itself and,
/// when the volume spans several, those found on the disks, partitions and
/// image files around.
pub(super) fn btrfs_members(
    path: &str,
    base: u64,
    luks: &Option<LuksKey>,
    extra: &[String],
    missing: &mut bool,
) -> Vec<(String, u64)> {
    gather(path, base, luks, extra, missing, crate::fs_btrfs::identify, |first: crate::fs_btrfs::Member| {
        (first.devices > 1).then(|| BtrfsDevices { fsid: first.fsid, count: first.devices, found: vec![first.device] })
    })
}

pub(super) fn open_btrfs_devices(
    members: &[(String, u64)],
    writable: bool,
    luks: &Option<LuksKey>,
) -> FsResult<BtrfsFs> {
    let sources = open_member_sources(members, writable, luks)?;
    BtrfsFs::open_devices(sources, &crate::fs_btrfs::OpenOptions { writable })
}

/// A second, read-only handle on the open volume, for work that must not hold
/// the application state.
pub(super) fn open_reader(vol: &OpenedVolume, allow_dirty: bool) -> FsResult<Target> {
    let several = vol.members.len() > 1;
    let mut target = match (Opener::of(Some(&vol.kind)), VolumeKind::of(Some(&vol.kind))) {
        (Opener::Btrfs, _) => Target::Btrfs(Box::new(open_btrfs_devices(&vol.members, false, &vol.luks)?)),
        (_, VolumeKind::Zfs) if several => Target::Other(open_zfs_devices(&vol.members, false, &vol.luks)?),
        (_, VolumeKind::F2fs | VolumeKind::Xfs | VolumeKind::Hfsplus | VolumeKind::Apfs) if several => {
            Target::Other(open_members_engine(&vol.kind, &vol.members, false, &vol.luks)?)
        }
        (Opener::Named(kind), _) => {
            let src = open_volume_source(&vol.path, Access::Read, &vol.luks).map_err(FsError::Io)?;
            match crate::fs_engine::open(kind, src, vol.base, false) {
                Some(fs) => Target::Other(fs?),
                None => return Err(FsError::BadImage(vol.kind.clone())),
            }
        }
        (Opener::Lvm, _) => return Err(FsError::BadImage(vol.kind.clone())),
        (Opener::Ext4, _) => {
            let src = open_volume_source(&vol.path, Access::Read, &vol.luks).map_err(FsError::Io)?;
            let opts = Ext4OpenOptions {
                allow_dirty,
                writable: false,
            };
            let journal = match vol.journal() {
                Some((jp, jbase)) => Some((open_volume_source(jp, Access::Read, &vol.luks).map_err(FsError::Io)?, *jbase)),
                None => None,
            };
            Target::Ext4(Box::new(Ext4Fs::open_with_journal(src, vol.base, journal, &opts)?))
        }
    };
    for (part, secret) in vol.keys.iter() {
        // A part that no longer unlocks stays locked.
        let _ = target.unlock(part, secret);
    }
    Ok(target)
}
