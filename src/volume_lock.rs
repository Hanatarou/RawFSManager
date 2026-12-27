//! volume_lock — keeps Windows away from a disk while it is open for writing,
//! and says who else is using a disk or an image.
//!
//! Writing to a partition or a disk while Windows has volumes mounted on it
//! is refused by the system (or, worse, races with the file system driver
//! that still caches the old blocks). Before write mode is enabled on a
//! physical disk or partition, every Windows volume whose disk extents
//! overlap the target range is locked (`FSCTL_LOCK_VOLUME`) and dismounted
//! (`FSCTL_DISMOUNT_VOLUME`), and the handles are held until write mode is
//! switched off or the volume is closed ([`release_all`]). A volume that is
//! itself the target (`\\.\D:`) is locked on the very handle that writes
//! ([`prepare_write_handle`]), because Windows refuses new opens of a locked
//! volume. The write handles also ask for `FSCTL_ALLOW_EXTENDED_DASD_IO`, so
//! the last sectors of the volume can be reached.
//!
//! [`in_use`] reports, for the write-mode confirmation and the volume
//! information window, what else holds the disk or image: volumes mounted by
//! Windows, another process, a hypervisor (a virtual machine disk file
//! locked by it, or a physical disk attached to a virtual machine).
//!
//! User mode only. The Windows calls are in the scoped-unsafe module `win`;
//! on other platforms every function is a no-op, so the crate still builds.

use crate::sync_util::unpoisoned;
use std::fs::File;
use std::io;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A piece of a physical disk that a volume occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// Number of the physical disk (`\\.\PHYSICALDRIVE<n>`).
    pub disk: u32,
    /// First byte on the disk.
    pub start: u64,
    /// Length in bytes.
    pub len: u64,
}

impl Extent {
    /// Whether this extent shares a byte with `[start, start + len)` of `disk`.
    pub fn overlaps(&self, disk: u32, start: u64, len: u64) -> bool {
        self.disk == disk
            && self.start < start.saturating_add(len)
            && start < self.start.saturating_add(self.len)
    }
}

/// Why a volume could not be locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockFail {
    /// The volume could not be opened for locking: access denied (the
    /// program is not running as Administrator).
    Access(String),
    /// Windows refused the lock: files of the volume are open (a program
    /// uses it, or it holds the page file).
    Busy(String),
    /// Opening or dismounting failed for another reason: (volume, system text).
    Other(String, String),
}

impl LockFail {
    /// The failure as an I/O error (English text), for code that has no
    /// translated channel.
    pub fn into_io(self) -> io::Error {
        let kind = match self {
            LockFail::Access(_) => io::ErrorKind::PermissionDenied,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, self.to_string())
    }
}

impl std::fmt::Display for LockFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockFail::Access(v) => write!(f, "access denied locking volume {v}"),
            LockFail::Busy(v) => write!(f, "volume {v} is in use and cannot be locked"),
            LockFail::Other(v, e) => write!(f, "volume {v} cannot be locked and dismounted: {e}"),
        }
    }
}

/// What else uses a disk, a volume or an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseKind {
    /// Windows has volumes of it mounted, under these names (`D:`, `E:\mnt\`).
    Mounted(Vec<String>),
    /// Another process has it open (its name, when known).
    Process(Vec<String>),
    /// A virtual machine disk file locked by the hypervisor (process names).
    VmFile(Vec<String>),
    /// A physical disk or volume attached to a virtual machine: the
    /// hypervisor processes that run.
    VmDisk(Vec<String>),
}

/// "To the end of the disk", as a length: far past any disk, and still safe to
/// add a start to.
const REST_OF_DISK: u64 = u64::MAX / 2;

/// The number of `\\.\PHYSICALDRIVE<n>` (or `\\?\PHYSICALDRIVE<n>`).
pub fn physical_drive_number(path: &str) -> Option<u32> {
    let p = path.trim().replace('/', "\\").to_ascii_lowercase();
    let rest = p
        .strip_prefix("\\\\.\\physicaldrive")
        .or_else(|| p.strip_prefix("\\\\?\\physicaldrive"))?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// True for a Windows volume device: `\\.\D:` or `\\?\Volume{...}`.
pub fn is_volume_path(path: &str) -> bool {
    let p = path.trim().replace('/', "\\").to_ascii_lowercase();
    let Some(rest) = p.strip_prefix("\\\\.\\").or_else(|| p.strip_prefix("\\\\?\\")) else {
        return false;
    };
    let rest = rest.trim_end_matches('\\');
    let b = rest.as_bytes();
    (b.len() == 2 && b[0].is_ascii_lowercase() && b[1] == b':')
        || (rest.starts_with("volume{") && rest.ends_with('}'))
}

/// Most extents of one volume that are looked at.
pub const MAX_EXTENTS: usize = 1024;

/// Reads the extents out of a `VOLUME_DISK_EXTENTS` answer of `returned`
/// bytes: a count, 4 bytes of padding, then 24-byte extents (disk number,
/// padding, starting offset, length).
pub fn parse_extents(buf: &[u8], returned: usize) -> Vec<Extent> {
    let end = returned.min(buf.len());
    if end < 8 {
        return Vec::new();
    }
    let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let mut out = Vec::new();
    for k in 0..count.min(MAX_EXTENTS) {
        let at = 8 + k * 24;
        if at + 24 > end {
            break;
        }
        let u64_at = |o: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&buf[o..o + 8]);
            u64::from_le_bytes(b)
        };
        out.push(Extent {
            disk: u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]),
            start: u64_at(at + 8),
            len: u64_at(at + 16),
        });
    }
    out
}

/// Whether a process is a hypervisor (it can hold a virtual disk).
pub fn is_hypervisor(process: &str) -> bool {
    let p = process.trim().to_ascii_lowercase();
    const KNOWN: [&str; 14] = [
        "vmware-vmx.exe",
        "vmware-vmx-debug.exe",
        "vmware-vmx-stats.exe",
        "vmplayer.exe",
        "vmware.exe",
        "virtualboxvm.exe",
        "vboxheadless.exe",
        "vboxsvc.exe",
        "vmwp.exe",
        "vmms.exe",
        "vmcompute.exe",
        "prl_vm_app.exe",
        "bhyve.exe",
        "vmmem.exe",
    ];
    KNOWN.contains(&p.as_str()) || p.starts_with("qemu-system")
}

/// Sorts the names of the processes that hold a file or device into the
/// hypervisors and the others.
pub fn classify_holders(names: &[String], file: bool) -> Vec<UseKind> {
    let mut vm: Vec<String> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for n in names {
        let list = if is_hypervisor(n) { &mut vm } else { &mut other };
        if !list.contains(n) {
            list.push(n.clone());
        }
    }
    let mut out = Vec::new();
    if !vm.is_empty() {
        out.push(if file { UseKind::VmFile(vm) } else { UseKind::VmDisk(vm) });
    }
    if !other.is_empty() || out.is_empty() {
        out.push(UseKind::Process(other));
    }
    out
}

/// What was locked for the open volume: (raw handle, name on screen).
static HELD: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
/// The (path, base) pairs `acquire` already took care of, and whether the
/// helper holds the locks (they are gone if it dies).
static COVERED: Mutex<Vec<(String, u64, bool)>> = Mutex::new(Vec::new());

fn held() -> std::sync::MutexGuard<'static, Vec<(usize, String)>> {
    unpoisoned(&HELD)
}

fn covered() -> std::sync::MutexGuard<'static, Vec<(String, u64, bool)>> {
    unpoisoned(&COVERED)
}

fn helper_runs() -> bool {
    crate::broker::get().is_some_and(|b| b.connected())
}

/// Whether volumes the helper locked for writing are no longer held, because
/// the helper is gone: nothing may be written until they are acquired again.
pub fn lock_lost() -> bool {
    covered().iter().any(|c| c.2) && !helper_runs()
}

/// Whether the pair was acquired and the locks are still held; a pair whose
/// helper is gone is forgotten.
fn is_covered(path: &str, base: u64) -> bool {
    let mut all = covered();
    if !helper_runs() {
        all.retain(|c| !c.2);
    }
    all.iter().any(|c| c.0 == path && c.1 == base)
}

/// Names (drive letters or volume names) of the volumes held locked.
pub fn held_names() -> Vec<String> {
    // the guard goes before the helper is asked
    let mut names: Vec<String> = held().iter().map(|h| h.1.clone()).collect();
    if let Some(b) = crate::broker::get() {
        names.extend(b.held_names());
    }
    names
}

/// FNV-1a: a short plain name for a claim.
#[cfg(windows)]
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// Gives back claims, has the helper let go, and unlocks volumes.
fn let_go(claimed: Vec<(String, u64, usize)>, helper: impl FnOnce(), locked: Vec<(usize, String)>) {
    for (_, _, raw) in claimed {
        win::unclaim(raw);
    }
    helper();
    for (raw, _) in locked {
        win::release(raw);
    }
}

/// Unlocks and lets go of every volume locked by [`acquire`]. Call when
/// write mode is switched off and when the volume is closed.
pub fn release_all() {
    covered().clear();
    {
        let _released = ranges::take_all();
    }
    // Taken out first: the lock is not held over the system calls.
    let claimed = std::mem::take(&mut *claims());
    let locked = std::mem::take(&mut *held());
    let helper = || {
        if let Some(b) = crate::broker::get() {
            b.release_all();
        }
    };
    let_go(claimed, helper, locked);
}

/// What was taken out of the window's write state to stay with an Explorer
/// view that writes: its claims, its locked volumes and, in the helper,
/// whatever the helper holds.
#[derive(Default)]
struct Detached {
    claims: Vec<(String, u64, usize)>,
    ranges: ranges::Held,
    held: Vec<(usize, String)>,
    /// The helper's part (its own `detach` number), when there is one.
    helper: Option<u64>,
    /// Some of the volumes were locked by the helper.
    by_helper: bool,
    /// The helper was seen gone: those locks are not coming back.
    lost: bool,
}

/// What is kept apart, by number.
static DETACHED: Mutex<Vec<(u64, Detached)>> = Mutex::new(Vec::new());
static NEXT_DETACHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn detached() -> std::sync::MutexGuard<'static, Vec<(u64, Detached)>> {
    unpoisoned(&DETACHED)
}

/// Takes what the window holds for writing (the claim and the locks) and
/// keeps it apart under a number, so that [`release_all`], which the window
/// calls when it closes or opens a volume, no longer lets it go. Whoever got
/// the number gives it back with [`release_detached`].
pub fn detach() -> u64 {
    let by_helper = covered().iter().any(|c| c.2);
    covered().clear();
    // one statement each: no list stays locked while the helper is asked
    let claims = std::mem::take(&mut *claims());
    let held = std::mem::take(&mut *held());
    let helper = crate::broker::get().and_then(|b| b.detach());
    let part = Detached { claims, ranges: ranges::take_all(), held, helper, by_helper, lost: false };
    let id = NEXT_DETACHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    detached().push((id, part));
    id
}

/// [`lock_lost`] for what [`detach`] kept under `id`.
pub fn lock_lost_detached(id: u64) -> bool {
    let running = helper_runs();
    detached().iter_mut().find(|d| d.0 == id).is_some_and(|(_, d)| {
        d.lost |= d.by_helper && !running;
        d.lost
    })
}

/// Lets go of what [`detach`] kept under `id`.
pub fn release_detached(id: u64) {
    let part = {
        let mut all = detached();
        let Some(at) = all.iter().position(|(n, _)| *n == id) else { return };
        all.remove(at).1
    };
    {
        let _released = part.ranges;
    }
    let held_by_helper = part.helper;
    let helper = || {
        if let (Some(h), Some(b)) = (held_by_helper, crate::broker::get()) {
            b.release_detached(h);
        }
    };
    let_go(part.claims, helper, part.held);
}

/// What this instance claimed for writing: (path, base, raw handle).
static CLAIMS: Mutex<Vec<(String, u64, usize)>> = Mutex::new(Vec::new());

fn claims() -> std::sync::MutexGuard<'static, Vec<(String, u64, usize)>> {
    unpoisoned(&CLAIMS)
}

/// What this instance claimed for showing in Explorer, kept until the view
/// stops ([`unclaim_mount`]); [`release_all`] leaves it alone.
static MOUNT_CLAIMS: Mutex<Vec<(String, u64, usize)>> = Mutex::new(Vec::new());

/// The folder names of the Explorer views this instance holds.
static VIEW_CLAIMS: Mutex<Vec<(String, u64, usize)>> = Mutex::new(Vec::new());

/// Claims the folder `name` of an Explorer view (names are compared ignoring
/// case, as Windows does). `false` when this or another instance holds it.
pub fn claim_view(name: &str) -> bool {
    let key = name.to_lowercase();
    let object = format!("view:{key}");
    hold(&VIEW_CLAIMS, key, 0, &object) == Hold::New
}

/// Gives the claim of [`claim_view`] back.
pub fn unclaim_view(name: &str) {
    release(&VIEW_CLAIMS, &name.to_lowercase(), 0);
}

/// The key of a claim: the path as one spelling (an image file by its full
/// name), and where in it the volume starts.
fn claim_key(path: &str, base: u64) -> (String, u64) {
    let mut name = path.trim().replace('/', "\\");
    if !crate::disk::is_device_path(&name)
        && let Ok(full) = std::fs::canonicalize(&name)
    {
        name = full.to_string_lossy().into_owned();
        // One Parallels disk is opened by its folder or by a file in it.
        if let Some(dir) = crate::container::parallels_folder(&full) {
            name = dir.to_string_lossy().into_owned();
        }
    }
    (name.to_ascii_lowercase(), base)
}

/// Claims the volume at `base` of `path` for writing, among the instances of
/// the program: only one window at a time can have write mode on it, since
/// two of them would each cache and write their own idea of the structures
/// and corrupt it (Windows locks only the volumes it mounts itself, and a
/// Linux partition is none). The claim is a named object of the session that
/// goes away with [`release_all`] or with the process. `false` means another
/// instance has it. Two claims by one instance are one.
///
/// Overlapping ranges under different names (a whole disk and one partition
/// of it, a drive letter and its disk) are refused too.
pub fn claim(path: &str, base: u64) -> bool {
    if !take(&CLAIMS, "write", path, base) {
        return false;
    }
    if !ranges::take(path, base, &claim_key(path, base)) {
        give(&CLAIMS, path, base);
        return false;
    }
    true
}

/// Gives the claim of `claim` back (write mode could not be enabled).
pub fn unclaim(path: &str, base: u64) {
    give(&CLAIMS, path, base);
    ranges::give(&claim_key(path, base));
}

/// Claims the volume at `base` of `path` for the Explorer view, among the
/// instances of the program: two windows would show the same volume twice.
/// `false` means another instance (or this one) shows it already. Same
/// recognition limits as [`claim`].
pub fn claim_mount(path: &str, base: u64) -> bool {
    take(&MOUNT_CLAIMS, "mount", path, base)
}

/// Whether this instance shows the volume at `base` of `path` in Explorer.
pub fn mounted_here(path: &str, base: u64) -> bool {
    let (name, base) = claim_key(path, base);
    unpoisoned(&MOUNT_CLAIMS)
        .iter()
        .any(|(n, b, _)| *n == name && *b == base)
}

/// Gives the claim of [`claim_mount`] back.
pub fn unclaim_mount(path: &str, base: u64) {
    give(&MOUNT_CLAIMS, path, base);
}

fn take(list: &Mutex<Vec<(String, u64, usize)>>, tag: &str, path: &str, base: u64) -> bool {
    let (name, base) = claim_key(path, base);
    let object = format!("{tag}:{name}@{base}");
    hold(list, name, base, &object) != Hold::Other
}

fn give(list: &Mutex<Vec<(String, u64, usize)>>, path: &str, base: u64) {
    let (name, base) = claim_key(path, base);
    release(list, &name, base);
}

/// What came of asking for a named object.
#[derive(PartialEq, Eq)]
enum Hold {
    /// Ours from now on (or the system would not say: it is not refused).
    New,
    /// This instance already had it.
    Mine,
    /// Another instance has it.
    Other,
}

fn hold(list: &Mutex<Vec<(String, u64, usize)>>, name: String, base: u64, object: &str) -> Hold {
    // The list stays locked over the system call: two threads asking for the
    // same thing would else both create the mutex, and the second would be
    // told that another window has it. The call does not wait.
    let mut mine = unpoisoned(list);
    if mine.iter().any(|(n, b, _)| *n == name && *b == base) {
        return Hold::Mine;
    }
    match win::claim(object) {
        Ok(Some(raw)) => mine.push((name, base, raw)),
        Ok(None) => {}
        Err(()) => return Hold::Other,
    }
    Hold::New
}

fn release(list: &Mutex<Vec<(String, u64, usize)>>, name: &str, base: u64) {
    let mut mine = unpoisoned(list);
    if let Some(at) = mine.iter().position(|(n, b, _)| n == name && *b == base) {
        let (_, _, raw) = mine.remove(at);
        win::unclaim(raw);
    }
}

/// Makes ready the writing of the range `[base, base + len)` of `path`: the
/// Windows volumes on that range of a physical disk are locked and dismounted
/// and held until [`release_all`]. A path that is not a physical disk (an
/// image file, a volume device) needs nothing here. Returns how many
/// volumes were taken. `len == 0` means everything after `base`.
///
/// For a volume device (`\\.\D:`) the lock is only tried and given back: the
/// handle that writes takes the lock itself ([`prepare_write_handle`]), so
/// that a refusal is known before the volume is opened.
pub fn acquire(path: &str, base: u64, len: u64) -> Result<usize, LockFail> {
    if !crate::disk::is_device_path(path) {
        return Ok(0);
    }
    let key = path.trim().to_ascii_lowercase();
    if is_covered(&key, base) {
        return Ok(0);
    }
    // Another thread may be locking this very range: trying at the same time
    // would only find it taken and wait out the retries.
    let _intent = Intent::announce(&key, base);
    if is_covered(&key, base) {
        return Ok(0);
    }
    let len = if len == 0 { REST_OF_DISK } else { len };
    // The helper locks the volumes when this program cannot (it has no
    // Administrator rights); it holds them until `release_all`.
    let mut by_helper = false;
    let asked = match win::acquire(path, base, len) {
        Err(LockFail::Access(_)) if crate::broker::get().is_some() => {
            by_helper = true;
            crate::broker::get().map_or(Ok(0), |b| b.acquire(path, base, len))
        }
        other => other,
    };
    let taken = match asked {
        Ok(taken) => taken,
        // Another thread of the program took the range meanwhile, which is
        // why this one could not. (No mutex is held over the request: the
        // helper may need the window thread.)
        Err(_) if is_covered(&key, base) => return Ok(0),
        Err(e) => return Err(e),
    };
    covered().push((key, base, by_helper));
    Ok(taken)
}

/// The ranges some thread is locking right now.
static PENDING: (Mutex<Vec<(String, u64)>>, std::sync::Condvar) = (Mutex::new(Vec::new()), std::sync::Condvar::new());

/// A range announced as being locked, until this is dropped.
struct Intent(Option<(String, u64)>);

impl Intent {
    /// Waits (not for ever: the other thread may need this one for the
    /// helper) while somebody else is at this range, then announces it.
    fn announce(key: &str, base: u64) -> Intent {
        let mine = (key.to_string(), base);
        let (list, done) = &PENDING;
        let waited = done.wait_timeout_while(unpoisoned(list), Duration::from_secs(3), |p| p.contains(&mine));
        let (mut pending, _) = waited.unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.contains(&mine) {
            return Intent(None);
        }
        pending.push(mine.clone());
        Intent(Some(mine))
    }
}

impl Drop for Intent {
    fn drop(&mut self) {
        if let Some(mine) = &self.0 {
            unpoisoned(&PENDING.0).retain(|p| p != mine);
            PENDING.1.notify_all();
        }
    }
}

/// `acquire` for a device of a volume that spans several, whose partition
/// starts at `base`: the length is the partition's when a partition table
/// says so, else the rest of the disk.
pub fn acquire_member(path: &str, base: u64) -> Result<usize, LockFail> {
    if !crate::disk::is_device_path(path) || physical_drive_number(path).is_none() {
        return acquire(path, base, 0);
    }
    if is_covered(&path.trim().to_ascii_lowercase(), base) {
        return Ok(0);
    }
    acquire(path, base, partition_len(path, base))
}

/// Length of the partition of `path` that starts at `base`, from the
/// partition table of the disk; 0 (the rest of the disk) when there is none.
pub fn partition_len(path: &str, base: u64) -> u64 {
    // A claim and the lock that follows ask for the same one: reading every
    // partition table twice is slow (more so through the helper).
    static LAST: Mutex<Option<(String, u64, u64, Instant)>> = Mutex::new(None);
    let recent = unpoisoned(&LAST)
        .as_ref()
        .filter(|l| l.0 == path && l.1 == base && l.3.elapsed() < Duration::from_secs(5))
        .map(|l| l.2);
    if let Some(len) = recent {
        return len;
    }
    let len = match crate::disk::FileSource::open_quiet(path) {
        Ok(src) => crate::disk::gpt::scan_partitions(&src)
            .iter()
            .find(|p| p.start_offset == base)
            .map_or(0, |p| p.size_bytes),
        Err(_) => return 0,
    };
    *unpoisoned(&LAST) = Some((path.to_string(), base, len, Instant::now()));
    len
}

/// Called by `FileSource::open_rw` on a raw device just opened for writing:
/// asks Windows to let the handle reach the whole device
/// (`FSCTL_ALLOW_EXTENDED_DASD_IO`) and, for a volume device, locks and
/// dismounts the volume on this very handle (it stays locked as long as the
/// handle lives).
pub fn prepare_write_handle(file: &File, path: &str) -> io::Result<()> {
    win::prepare_write_handle(file, path)
}

/// What else uses `path` (range `[base, base + len)` of it): volumes mounted
/// by Windows, another process, a virtual machine. Empty when nothing is
/// known to. Never opens anything for reading or writing data.
pub fn in_use(path: &str, base: u64, len: u64) -> Vec<UseKind> {
    win::in_use(path, base, if len == 0 { REST_OF_DISK } else { len })
}

/// The disk extents that hold `path` (a file or folder of the host): `None`
/// when the file system does not live on a local disk the program can name
/// (network shares, other platforms).
pub fn host_extents(path: &str) -> Option<Vec<Extent>> {
    win::host_extents(path)
}

/// The extents of the range `[base, base + len)` of the source `path`:
/// the disk itself for a physical disk, the volume's extents (moved by
/// `base`) for a volume device; `None` when unknown.
pub fn source_extents(path: &str, base: u64, len: u64) -> Option<Vec<Extent>> {
    if let Some(n) = physical_drive_number(path) {
        return Some(vec![Extent { disk: n, start: base, len: if len == 0 { REST_OF_DISK } else { len } }]);
    }
    if is_volume_path(path) {
        let own = win::volume_extents(path)?;
        return Some(
            own.into_iter()
                .map(|e| Extent {
                    disk: e.disk,
                    start: e.start.saturating_add(base),
                    len: if len == 0 { e.len.saturating_sub(base) } else { len.min(e.len.saturating_sub(base)) },
                })
                .collect(),
        );
    }
    None
}

/// The write claims as ranges of disks, seen by every instance: one file per
/// range, its name saying what it covers, held open so that no one else can
/// delete it and gone when the process goes.
#[cfg(windows)]
mod ranges {
    use super::{is_volume_path, partition_len, physical_drive_number, source_extents};
    use crate::sync_util::unpoisoned;
    use std::fs::{self, File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use std::sync::Mutex;

    const FILE_SHARE_READ: u32 = 1;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

    /// The files of this instance, by the key of the claim.
    pub(super) type Held = Vec<((String, u64), Vec<File>)>;
    static MINE: Mutex<Held> = Mutex::new(Vec::new());

    /// What a claim covers: (disk or image, first byte, one past the last).
    fn covered(path: &str, base: u64, name: &str) -> Vec<(String, u64, u64)> {
        let device = physical_drive_number(path).is_some() || is_volume_path(path);
        // A volume device is the whole of itself.
        let len = if is_volume_path(path) { 0 } else { partition_len(path, base) };
        if device {
            return source_extents(path, base, len)
                .unwrap_or_default()
                .into_iter()
                .map(|e| (format!("d{}", e.disk), e.start, e.start.saturating_add(e.len)))
                .collect();
        }
        // An image file: by a hash of its full name.
        let hash = super::fnv(name);
        vec![(format!("f{hash:016x}"), base, if len == 0 { u64::MAX } else { base.saturating_add(len) })]
    }

    /// Whether another process holds a file in `dir` that overlaps `want`.
    fn taken(dir: &Path, want: &(String, u64, u64)) -> bool {
        let Ok(entries) = fs::read_dir(dir) else { return false };
        let me = std::process::id().to_string();
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let mut part = name.split('_');
            let (Some(disk), Some(start), Some(end), Some(pid)) = (part.next(), part.next(), part.next(), part.next()) else {
                return false;
            };
            let (Ok(start), Ok(end)) = (start.parse::<u64>(), end.parse::<u64>()) else { return false };
            // A file left behind by a crash of the system can be deleted.
            pid != me && disk == want.0 && start < want.2 && want.1 < end && fs::remove_file(e.path()).is_err()
        })
    }

    /// Registers the ranges of the claim `key`; `false` when one of them is
    /// held by another instance.
    pub(super) fn take(path: &str, base: u64, key: &(String, u64)) -> bool {
        if unpoisoned(&MINE).iter().any(|(k, _)| k == key) {
            return true;
        }
        let want = covered(path, base, &key.0);
        let dir = std::env::temp_dir().join("RawFSManager-claims");
        // A system that will not let the list be kept does not refuse.
        let _ = fs::create_dir_all(&dir);
        let mut files = Vec::new();
        for w in &want {
            // Written first and looked for after: of two instances asking at
            // once, at least one sees the other.
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(dir.join(format!("{}_{}_{}_{}", w.0, w.1, w.2, std::process::id())));
            files.extend(file.ok());
            if taken(&dir, w) {
                return false;
            }
        }
        unpoisoned(&MINE).push((key.clone(), files));
        true
    }

    pub(super) fn give(key: &(String, u64)) {
        unpoisoned(&MINE).retain(|(k, _)| k != key);
    }

    pub(super) fn take_all() -> Held {
        std::mem::take(&mut *unpoisoned(&MINE))
    }
}

/// Without Windows there is nothing to claim.
#[cfg(not(windows))]
mod ranges {
    #[derive(Default)]
    pub(super) struct Held;

    pub(super) fn take(_path: &str, _base: u64, _key: &(String, u64)) -> bool {
        true
    }

    pub(super) fn give(_key: &(String, u64)) {}

    pub(super) fn take_all() -> Held {
        Held
    }
}

#[cfg(windows)]
pub(crate) use win::handle_extents;

#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
mod win {
    use std::time::{Duration, Instant};
    use super::MAX_EXTENTS;
    use crate::winvfs_core::wide;
    use super::{
        Extent, LockFail, UseKind, classify_holders, held, is_volume_path,
        parse_extents, physical_drive_number,
    };
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumePathNameW,
        GetVolumePathNamesForVolumeNameW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    /// The most the program waits for Windows to let go of a volume:
    /// attempts, and the pause between them.
    const LOCK_TRIES: u32 = 12;
    const LOCK_PAUSE_MS: u64 = 250;
    /// Errors of a lock request that waiting does not change: invalid function,
    /// invalid handle, not ready, not supported, device gone or not connected.
    const NEVER_LOCKS: [u32; 7] = [1, 6, 21, 50, 55, 433, 1167];
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const SHARE_ALL: u32 = 0x7; // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    const SHARE_RW: u32 = 0x3;
    const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
    const FSCTL_UNLOCK_VOLUME: u32 = 0x0009_001C;
    const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
    const FSCTL_ALLOW_EXTENDED_DASD_IO: u32 = 0x0009_0083;
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_MORE_DATA: u32 = 234;

    fn text(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// Creates the named mutex of `key` in the session of the user: the raw
    /// handle that keeps it, `None` when the system would not say, `Err` when
    /// another process has it. The object exists while some process holds a
    /// handle to it. An instance run as
    /// Administrator by hand makes it with a security that keeps ours out:
    /// "access denied" on the name is the other instance, too.
    pub fn claim(key: &str) -> Result<Option<usize>, ()> {
        const ERROR_ALREADY_EXISTS: u32 = 183;
        let name = wide(&format!("Local\\RawFSManager-claim-{:016x}", super::fnv(key)));
        // SAFETY: `name` is NUL-terminated and outlives the calls; the
        // handle is kept (or closed) here.
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            let err = GetLastError();
            if h.is_null() {
                return if err == ERROR_ACCESS_DENIED as u32 { Err(()) } else { Ok(None) };
            }
            if err == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return Err(());
            }
            Ok(Some(h as usize))
        }
    }

    /// Lets go of a claim.
    pub fn unclaim(raw: usize) {
        // SAFETY: the handle came from `claim` and is closed once.
        unsafe { CloseHandle(raw as HANDLE) };
    }

    /// A handle that closes itself.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateFileW and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn open(path: &str, access: u32, share: u32) -> io::Result<Owned> {
        let w = wide(path);
        // SAFETY: `w` is a NUL-terminated UTF-16 buffer that outlives the call.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                access,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Owned(h))
        }
    }

    /// One control request without input; `out` receives the answer.
    fn control(h: HANDLE, code: u32, out: &mut [u8]) -> io::Result<u32> {
        let mut returned = 0u32;
        let (ptr, size) = if out.is_empty() {
            (std::ptr::null_mut(), 0)
        } else {
            (out.as_mut_ptr().cast::<core::ffi::c_void>(), out.len() as u32)
        };
        // SAFETY: `out` outlives the call and its exact size is passed (or
        // NULL and 0); `returned` receives the byte count.
        let ok = unsafe {
            DeviceIoControl(h, code, std::ptr::null(), 0, ptr, size, &mut returned, std::ptr::null_mut())
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(returned) }
    }

    /// The extents of a volume device, through a zero-access handle.
    pub fn volume_extents(path: &str) -> Option<Vec<Extent>> {
        let h = open(path.trim_end_matches('\\'), 0, SHARE_RW).ok()?;
        handle_extents(h.0, path)
    }

    /// The extents of the volume open at `h` (`show` names it in the log).
    pub fn handle_extents(h: HANDLE, show: &str) -> Option<Vec<Extent>> {
        let mut buf = vec![0u8; 8 + 24 * 32];
        loop {
            let got = match control(h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &mut buf) {
                Ok(n) => n as usize,
                // More extents than the buffer holds: a larger one.
                Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA as i32) => {
                    let room = (buf.len() - 8) / 24;
                    if room < MAX_EXTENTS {
                        buf.resize(8 + 24 * (room * 2).min(MAX_EXTENTS), 0);
                        continue;
                    }
                    crate::applog::warn(&format!("{show}: more than {MAX_EXTENTS} extents"));
                    buf.len()
                }
                Err(_) => return None,
            };
            return Some(parse_extents(&buf, got));
        }
    }

    /// `\\?\Volume{GUID}` of every volume of the system (no trailing slash).
    fn volumes() -> Vec<String> {
        let mut out = Vec::new();
        let mut buf = [0u16; 64];
        // SAFETY: `buf` outlives the call and its length is passed.
        let h = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return out;
        }
        loop {
            out.push(text(&buf).trim_end_matches('\\').to_string());
            // SAFETY: `h` is the live search handle; `buf` as above.
            if unsafe { FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
                break;
            }
        }
        // SAFETY: `h` came from FindFirstVolumeW and is closed once.
        unsafe { FindVolumeClose(h) };
        out
    }

    /// The places Windows shows a volume at (`D:\`, `E:\mnt\`).
    fn mount_names(volume: &str) -> Vec<String> {
        let name = wide(&format!("{}\\", volume.trim_end_matches('\\')));
        let mut buf = vec![0u16; 2048];
        let mut needed = 0u32;
        // SAFETY: both buffers outlive the call and their sizes are passed.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut needed)
        };
        if ok == 0 {
            return Vec::new();
        }
        buf.split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf16_lossy(s).trim_end_matches('\\').to_string())
            .collect()
    }

    /// What to call a volume on screen: its mount names, else its own name.
    fn display(volume: &str) -> String {
        let names = mount_names(volume);
        if names.is_empty() { volume.to_string() } else { names.join(", ") }
    }

    /// Whether the volume shares bytes with the range.
    fn overlaps(volume: &str, disk: u32, base: u64, len: u64) -> bool {
        volume_extents(volume).is_some_and(|ex| ex.iter().any(|e| e.overlaps(disk, base, len)))
    }

    /// The latest a request for locks keeps asking.
    fn lock_deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    /// `until` bounds the waiting over all the volumes of one request; each is
    /// tried at least once.
    fn lock_handle(h: HANDLE, show: &str, until: Instant) -> Result<(), LockFail> {
        let mut last = None;
        for i in 0..LOCK_TRIES {
            match control(h, FSCTL_LOCK_VOLUME, &mut []) {
                Ok(_) => {
                    last = None;
                    break;
                }
                Err(e) => {
                    // A volume in use refuses with "access denied" and is
                    // asked again; a device that is gone or cannot be locked
                    // at all is not.
                    let hopeless = e.raw_os_error().is_some_and(|c| NEVER_LOCKS.contains(&(c as u32)));
                    last = Some(e);
                    if hopeless {
                        break;
                    }
                }
            }
            if Instant::now() >= until {
                break;
            }
            if i + 1 < LOCK_TRIES {
                std::thread::sleep(Duration::from_millis(LOCK_PAUSE_MS));
            }
        }
        if let Some(e) = last {
            return Err(if e.raw_os_error().is_some_and(|c| NEVER_LOCKS.contains(&(c as u32))) {
                LockFail::Other(show.to_string(), e.to_string())
            } else {
                LockFail::Busy(show.to_string())
            });
        }
        control(h, FSCTL_DISMOUNT_VOLUME, &mut [])
            .map(|_| ())
            .map_err(|e| LockFail::Other(show.to_string(), e.to_string()))
    }

    /// A locked volume not yet in the held list: unlocked and closed when
    /// dropped.
    struct HeldHandle(usize);

    impl HeldHandle {
        /// The handle, which the caller now owns.
        fn into_raw(self) -> usize {
            let raw = self.0;
            std::mem::forget(self);
            raw
        }
    }

    impl Drop for HeldHandle {
        fn drop(&mut self) {
            release(self.0);
        }
    }

    pub fn acquire(path: &str, base: u64, len: u64) -> Result<usize, LockFail> {
        let Some(disk) = physical_drive_number(path) else {
            if is_volume_path(path) {
                // Tried and given back: the writing handle takes the lock.
                let show = display_of_path(path);
                let h = open(path.trim_end_matches('\\'), GENERIC_READ | GENERIC_WRITE, SHARE_RW)
                    .map_err(|e| open_fail(&show, &e))?;
                lock_handle(h.0, &show, lock_deadline())?;
                let _ = control(h.0, FSCTL_UNLOCK_VOLUME, &mut []);
            }
            return Ok(0);
        };
        let until = lock_deadline();
        // Given back by their drop unless all of them are locked.
        let mut taken: Vec<(HeldHandle, String)> = Vec::new();
        {
            for volume in volumes() {
                if !overlaps(&volume, disk, base, len) {
                    continue;
                }
                let show = display(&volume);
                let h = open(&volume, GENERIC_READ | GENERIC_WRITE, SHARE_RW).map_err(|e| open_fail(&show, &e))?;
                lock_handle(h.0, &show, until)?;
                let raw = h.0 as usize;
                std::mem::forget(h);
                taken.push((HeldHandle(raw), show));
            }
        }
        let n = taken.len();
        held().extend(taken.into_iter().map(|(h, show)| (h.into_raw(), show)));
        Ok(n)
    }

    fn open_fail(show: &str, e: &io::Error) -> LockFail {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
            LockFail::Access(show.to_string())
        } else {
            LockFail::Other(show.to_string(), e.to_string())
        }
    }

    /// The name on screen of a volume device path.
    fn display_of_path(path: &str) -> String {
        let p = path.trim().replace('/', "\\");
        let rest = p.trim_start_matches('\\').trim_start_matches(['.', '?']).trim_start_matches('\\');
        if rest.len() == 2 && rest.ends_with(':') { rest.to_ascii_uppercase() } else { display(&p) }
    }

    /// Unlocks and closes a held volume handle.
    pub fn release(raw: usize) {
        let h = raw as HANDLE;
        let _ = control(h, FSCTL_UNLOCK_VOLUME, &mut []);
        drop(Owned(h));
    }

    pub fn prepare_write_handle(file: &File, path: &str) -> io::Result<()> {
        let h = file.as_raw_handle();
        // Reaching the last sectors of a volume or disk; a device that does
        // not know the request still works for the rest.
        let _ = control(h, FSCTL_ALLOW_EXTENDED_DASD_IO, &mut []);
        if is_volume_path(path) {
            let show = display_of_path(path);
            lock_handle(h, &show, lock_deadline()).map_err(LockFail::into_io)?;
        }
        Ok(())
    }

    /// Name and number of every running process.
    fn processes() -> Vec<(u32, String)> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
        };
        let mut out = Vec::new();
        // SAFETY: a snapshot request without arguments.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return out;
        }
        // SAFETY: an all-zero PROCESSENTRY32W is valid; dwSize is set below.
        let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        // SAFETY: `snap` is live and `e` has its size set.
        let mut more = unsafe { Process32FirstW(snap, &mut e) } != 0;
        while more {
            out.push((e.th32ProcessID, text(&e.szExeFile)));
            // SAFETY: as above.
            more = unsafe { Process32NextW(snap, &mut e) } != 0;
        }
        // SAFETY: `snap` came from CreateToolhelp32Snapshot and is closed once.
        unsafe { CloseHandle(snap) };
        out
    }

    /// The processes that use `path` (a file), through the Restart Manager.
    fn file_holders(path: &str) -> Vec<String> {
        use windows_sys::Win32::System::RestartManager::{
            RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources, RmStartSession,
        };
        let mut session = 0u32;
        let mut key = [0u16; 33];
        // SAFETY: `session` and `key` outlive the call; the key holds 32 characters and a NUL.
        if unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) } != 0 {
            return Vec::new();
        }
        let name = wide(path);
        let files = [name.as_ptr()];
        // SAFETY: `files` holds one NUL-terminated name that outlives the call.
        let reg = unsafe { RmRegisterResources(session, 1, files.as_ptr(), 0, std::ptr::null(), 0, std::ptr::null()) };
        let mut pids: Vec<u32> = Vec::new();
        if reg == 0 {
            let (mut needed, mut have, mut reasons) = (0u32, 0u32, 0u32);
            // SAFETY: the first call asks only for the count (no buffer).
            let first = unsafe { RmGetList(session, &mut needed, &mut have, std::ptr::null_mut(), &mut reasons) };
            // The list can grow between the calls: a few tries, each as long
            // as the last count said.
            let mut more = first;
            for _ in 0..4 {
                if more != ERROR_MORE_DATA || needed == 0 {
                    break;
                }
                let count = needed.min(4096);
                // SAFETY: an all-zero RM_PROCESS_INFO is valid (plain integers and arrays).
                let mut list: Vec<RM_PROCESS_INFO> = vec![unsafe { std::mem::zeroed() }; count as usize];
                have = count;
                // SAFETY: `list` holds `have` entries and outlives the call.
                more = unsafe { RmGetList(session, &mut needed, &mut have, list.as_mut_ptr(), &mut reasons) };
                if more == 0 {
                    pids = list.iter().take(have.min(count) as usize).map(|p| p.Process.dwProcessId).collect();
                }
            }
        }
        // SAFETY: the session was started above.
        unsafe { RmEndSession(session) };
        let me = std::process::id();
        let all = processes();
        let mut names: Vec<String> = Vec::new();
        for pid in pids.into_iter().filter(|p| *p != me) {
            let n = all.iter().find(|(p, _)| *p == pid).map_or_else(|| format!("pid {pid}"), |(_, n)| n.clone());
            if !names.contains(&n) {
                names.push(n);
            }
        }
        names
    }

    pub fn in_use(path: &str, base: u64, len: u64) -> Vec<UseKind> {
        let mut out = Vec::new();
        let device = crate::disk::is_device_path(path);
        if device {
            let mounted = if let Some(disk) = physical_drive_number(path) {
                let mut names: Vec<String> = Vec::new();
                for volume in volumes() {
                    if overlaps(&volume, disk, base, len) {
                        names.extend(mount_names(&volume).into_iter().filter(|n| !n.is_empty()));
                    }
                }
                names
            } else if is_volume_path(path) {
                let s = display_of_path(path);
                if s.starts_with('\\') { Vec::new() } else { vec![s] }
            } else {
                Vec::new()
            };
            if !mounted.is_empty() {
                out.push(UseKind::Mounted(mounted));
            }
        }
        // The probe is the open the write will make: a refusal for sharing
        // means another process holds the file or device without sharing it
        // for writing.
        let probe = open(path, GENERIC_READ | GENERIC_WRITE, SHARE_ALL);
        if let Err(e) = probe
            && e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
                let names = if device {
                    let me = std::process::id();
                    processes().into_iter().filter(|(p, _)| *p != me).map(|(_, n)| n).filter(|n| super::is_hypervisor(n)).collect()
                } else {
                    file_holders(path)
                };
                out.extend(classify_holders(&names, !device));
            }
        out
    }

    pub fn host_extents(path: &str) -> Option<Vec<Extent>> {
        // The first folder that exists: the file is not made yet.
        let mut at = std::path::PathBuf::from(path);
        while !at.exists() {
            if !at.pop() || at.as_os_str().is_empty() {
                at = std::env::current_dir().ok()?;
                break;
            }
        }
        let full = std::fs::canonicalize(&at).ok()?;
        let w = wide(&full.to_string_lossy());
        let mut root = [0u16; 261];
        // SAFETY: both buffers outlive the call and the size is passed.
        if unsafe { GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return None;
        }
        let root = text(&root);
        // `\\?\C:\` or `C:\`; shares (`\\server\share\`) have no local extents.
        let plain = root.strip_prefix("\\\\?\\").unwrap_or(&root);
        if plain.starts_with("UNC\\") || plain.starts_with("\\\\") {
            return None;
        }
        let volume = format!("\\\\.\\{}", plain.trim_end_matches('\\'));
        volume_extents(&volume)
    }
}

#[cfg(not(windows))]
mod win {
    use super::{Extent, LockFail, UseKind};
    use std::fs::File;
    use std::io;

    pub fn volume_extents(_path: &str) -> Option<Vec<Extent>> {
        None
    }

    pub fn acquire(_path: &str, _base: u64, _len: u64) -> Result<usize, LockFail> {
        Ok(0)
    }

    pub fn release(_raw: usize) {}

    /// No claims outside Windows: instances of the program do not see each
    /// other, so two of them can write the same volume.
    pub fn claim(_key: &str) -> Result<Option<usize>, ()> {
        Ok(None)
    }

    pub fn unclaim(_raw: usize) {}

    pub fn prepare_write_handle(_file: &File, _path: &str) -> io::Result<()> {
        Ok(())
    }

    pub fn in_use(_path: &str, _base: u64, _len: u64) -> Vec<UseKind> {
        Vec::new()
    }

    pub fn host_extents(_path: &str) -> Option<Vec<Extent>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_taken_twice_by_one_instance_is_one() {
        let path = "claim-test-image-that-does-not-exist.img";
        assert!(claim(path, 0));
        assert!(claim(path, 0));
        assert!(claim(path, 4096));
        unclaim(path, 0);
        assert!(claim(path, 0));
        unclaim(path, 0);
        unclaim(path, 4096);
    }

    #[test]
    fn drive_numbers() {
        assert_eq!(physical_drive_number("\\\\.\\PHYSICALDRIVE3"), Some(3));
        assert_eq!(physical_drive_number("//./physicaldrive12"), Some(12));
        assert_eq!(physical_drive_number("\\\\.\\PHYSICALDRIVE"), None);
        assert_eq!(physical_drive_number("\\\\.\\D:"), None);
        assert_eq!(physical_drive_number("\\\\.\\PHYSICALDRIVE1x"), None);
    }

    #[test]
    fn volume_paths() {
        assert!(is_volume_path("\\\\.\\D:"));
        assert!(is_volume_path("\\\\?\\Volume{01234567-89ab-cdef-0123-456789abcdef}\\"));
        assert!(!is_volume_path("\\\\.\\PHYSICALDRIVE0"));
        assert!(!is_volume_path("D:\\disk.img"));
    }

    #[test]
    fn extents_parse_and_overlap() {
        let mut buf = vec![0u8; 8 + 48];
        buf[0] = 2;
        // extent 0: disk 1, start 1 MiB, length 4 MiB
        buf[8..12].copy_from_slice(&1u32.to_le_bytes());
        buf[16..24].copy_from_slice(&(1u64 << 20).to_le_bytes());
        buf[24..32].copy_from_slice(&(4u64 << 20).to_le_bytes());
        // extent 1: disk 2, start 0, length 1 GiB
        buf[32..36].copy_from_slice(&2u32.to_le_bytes());
        buf[48..56].copy_from_slice(&(1u64 << 30).to_le_bytes());
        let ex = parse_extents(&buf, buf.len());
        assert_eq!(ex.len(), 2);
        assert_eq!(ex[0], Extent { disk: 1, start: 1 << 20, len: 4 << 20 });
        assert!(ex[0].overlaps(1, 0, (1 << 20) + 1));
        assert!(!ex[0].overlaps(1, 0, 1 << 20));
        assert!(!ex[0].overlaps(1, 5 << 20, 10));
        assert!(!ex[0].overlaps(2, 0, 1 << 30));
        assert!(ex[1].overlaps(2, 1 << 29, 10));
        // A short answer gives only the extents that are whole.
        assert_eq!(parse_extents(&buf, 8 + 24).len(), 1);
        assert!(parse_extents(&buf, 4).is_empty());
    }

    #[test]
    fn hypervisors_are_told_from_other_programs() {
        assert!(is_hypervisor("VMware-VMX.EXE"));
        assert!(is_hypervisor("qemu-system-x86_64.exe"));
        assert!(!is_hypervisor("explorer.exe"));
        let names = vec!["vmware-vmx.exe".to_string(), "backup.exe".to_string()];
        assert_eq!(
            classify_holders(&names, true),
            vec![UseKind::VmFile(vec!["vmware-vmx.exe".into()]), UseKind::Process(vec!["backup.exe".into()])]
        );
        assert_eq!(
            classify_holders(&names[..1], false),
            vec![UseKind::VmDisk(vec!["vmware-vmx.exe".into()])]
        );
        assert_eq!(classify_holders(&[], true), vec![UseKind::Process(Vec::new())]);
    }

    #[test]
    fn images_need_no_lock() {
        assert_eq!(acquire("disk.img", 0, 0).ok(), Some(0));
        release_all();
        assert!(held_names().is_empty());
    }
}
