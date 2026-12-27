//! winvfs — the experimental "open in Explorer": the open volume shown as a
//! normal folder, through the Windows Cloud Files API (the one
//! OneDrive uses). Nothing is installed and no driver is involved: the folder
//! holds placeholders, and the bytes of a file are read from the volume when
//! an application first opens it, then given back when the cache is over its
//! budget. Windows only; the arithmetic is in [`crate::winvfs_core`]. When
//! the window handed the volume over in write mode, what is done in the
//! folder is written back to the volume (see `winvfs_write`); otherwise the
//! folder is read-only.
//!
//! `cldapi.dll` is loaded by hand when a mount starts, so the program still
//! runs on a Windows that does not have it (it only loses this feature).
//! Callbacks run on threads of the operating system and must never unwind, so
//! each one is wrapped; whatever happens, a request is always answered,
//! because an unanswered one hangs the application that opened the file.

use crate::app::{MountEntry, MountSource};
use crate::sync_util::unpoisoned;
use crate::volume_lock;
use crate::winvfs_core::{self as core_, Cache, Request, from_wide, wide};
use std::ffi::c_void;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::CloudFilters::*;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileAttributesW, OPEN_EXISTING, SetFileAttributesW,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001_u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
const ATTR_READONLY: u32 = 0x1;
const ATTR_DIRECTORY: u32 = 0x10;
const GENERIC_WRITE: u32 = 0x4000_0000;
const SHARE_ALL: u32 = 7;
const INVALID_ATTRS: u32 = u32::MAX;
/// Placeholders handed over per call; a folder with more is sent in batches.
const BATCH: usize = 2000;
/// Longest file identity the platform accepts is 4096 bytes.
const MAX_IDENTITY: usize = 4000;
/// How long giving files back rests after repeated failures.
const EVICT_PAUSE: std::time::Duration = std::time::Duration::from_secs(300);
/// After this many failed dehydrations in a row the cache stops trying for a
/// while (see `EVICT_PAUSE`).
const MAX_EVICT_FAILURES: u32 = 3;
/// Why a mount could not start.
#[derive(Debug)]
pub enum MountError {
    /// `cldapi.dll` (Windows 10 1709 or later) is not available.
    Unsupported,
    /// The cache folder could not be prepared; carries the reason.
    Folder(String),
    /// The volume cannot be read for the mount; carries the reason.
    Source(String),
    /// A call of the platform failed; carries the call and its HRESULT.
    Platform(&'static str, i32),
    /// The folder name is not one Windows takes (see [`core_::name_ok`]).
    NameBad,
    /// Another view, or a folder that is not ours, already has the name.
    NameTaken,
    /// Another instance of the program holds the folder of the views.
    Busy,
    /// The views just stopped are still closing.
    Closing,
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MountError::Unsupported => f.write_str("the Cloud Files API is not available"),
            MountError::Folder(e) => write!(f, "cache folder: {e}"),
            MountError::Source(e) => write!(f, "volume: {e}"),
            MountError::Platform(call, hr) => write!(f, "{call} failed (0x{:08X})", *hr as u32),
            MountError::NameBad => f.write_str("the folder name is not valid"),
            MountError::NameTaken => f.write_str("the folder name is already in use"),
            MountError::Closing => f.write_str("the views being closed have not finished; try again in a moment"),
            MountError::Busy => f.write_str("another instance of the program already shows views in Explorer; the folder RawFSManager serves one instance at a time"),
        }
    }
}

type Hr = windows_sys::core::HRESULT;
type UnregisterFn = unsafe extern "system" fn(*const u16) -> Hr;
type ConnectFn =
    unsafe extern "system" fn(*const u16, *const CF_CALLBACK_REGISTRATION, *const c_void, CF_CONNECT_FLAGS, *mut i64) -> Hr;
type DisconnectFn = unsafe extern "system" fn(i64) -> Hr;
type ExecuteFn = unsafe extern "system" fn(*const CF_OPERATION_INFO, *mut CF_OPERATION_PARAMETERS) -> Hr;
type DehydrateFn = unsafe extern "system" fn(HANDLE, i64, i64, CF_DEHYDRATE_FLAGS, *mut c_void) -> Hr;
type ProgressFn = unsafe extern "system" fn(i64, i64, i64, i64) -> Hr;
type ConvertFn = unsafe extern "system" fn(
    HANDLE,
    *const c_void,
    u32,
    CF_CONVERT_FLAGS,
    *mut i64,
    *mut windows_sys::Win32::System::IO::OVERLAPPED,
) -> Hr;
type SetInSyncFn = unsafe extern "system" fn(HANDLE, CF_IN_SYNC_STATE, CF_SET_IN_SYNC_FLAGS, *mut i64) -> Hr;
type HydrateFn =
    unsafe extern "system" fn(HANDLE, i64, i64, CF_HYDRATE_FLAGS, *mut windows_sys::Win32::System::IO::OVERLAPPED) -> Hr;
type StateFn = unsafe extern "system" fn(u32, u32) -> CF_PLACEHOLDER_STATE;

/// The entry points of `cldapi.dll`.
struct Api {
    unregister: UnregisterFn,
    connect: ConnectFn,
    disconnect: DisconnectFn,
    execute: ExecuteFn,
    dehydrate: DehydrateFn,
    progress: ProgressFn,
    convert: ConvertFn,
    set_in_sync: SetInSyncFn,
    hydrate: HydrateFn,
    state: StateFn,
}

fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn load_api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let name = wide("cldapi.dll");
        // SAFETY: `name` is a NUL-terminated wide string.
        let lib = unsafe { LoadLibraryW(name.as_ptr()) };
        if lib.is_null() {
            return None;
        }
        macro_rules! sym {
            ($n:literal) => {{
                // SAFETY: `lib` is a loaded module and the name is NUL-terminated.
                let p = unsafe { GetProcAddress(lib, concat!($n, "\0").as_ptr()) }?;
                // SAFETY: the signature is the documented one of this export.
                unsafe { std::mem::transmute_copy(&p) }
            }};
        }
        Some(Api {
            unregister: sym!("CfUnregisterSyncRoot"),
            connect: sym!("CfConnectSyncRoot"),
            disconnect: sym!("CfDisconnectSyncRoot"),
            execute: sym!("CfExecute"),
            dehydrate: sym!("CfDehydratePlaceholder"),
            progress: sym!("CfReportProviderProgress"),
            convert: sym!("CfConvertToPlaceholder"),
            set_in_sync: sym!("CfSetInSyncState"),
            hydrate: sym!("CfHydratePlaceholder"),
            state: sym!("CfGetPlaceholderStateFromAttributeTag"),
        })
    })
    .as_ref()
}

/// What the callbacks share. It is leaked when the mount stops (a few
/// hundred bytes) because a late callback may still hold its address; the
/// volume itself is released through `source`.
struct Ctx {
    api: &'static Api,
    source: RwLock<Option<Arc<MountSource>>>,
    /// The fetches being served.
    transfers: Mutex<Vec<Transfer>>,
    cache: Mutex<Cache>,
    evict_tx: Mutex<Sender<Vec<(String, u64)>>>,
    /// When giving files back stopped after repeated failures.
    evict_off: Mutex<Option<std::time::Instant>>,
    evict_failures: AtomicU32,
    /// FILETIME stamped on every placeholder (the volume's entries carry no
    /// time here).
    stamp: i64,
    /// What writes back to the volume; present only when the view can write.
    w: Option<write::Writer>,
    /// The view's folder as the components of its path without the drive,
    /// lower case: what the volume-relative paths of its requests start with.
    prefix: Vec<String>,
}

/// Seconds between 1601 (where Windows file times start) and 1970.
const UNIX_FROM_1601: u64 = 11_644_473_600;

/// A fetch being served: the file (`key`), the bytes asked for, and whether
/// Windows gave up on them.
struct Transfer {
    id: u64,
    key: i64,
    start: u64,
    end: u64,
    /// Shared with the fetch, which asks for it at every piece.
    cancelled: Arc<AtomicBool>,
}

/// Keeps a fetch in [`Ctx::transfers`] while it is served.
struct Serving<'a> {
    ctx: &'a Ctx,
    id: u64,
    cancelled: Arc<AtomicBool>,
}

impl<'a> Serving<'a> {
    fn new(ctx: &'a Ctx, key: i64, start: u64, end: u64) -> Serving<'a> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        unpoisoned(&ctx.transfers).push(Transfer { id, key, start, end, cancelled: cancelled.clone() });
        Serving { ctx, id, cancelled }
    }

    /// Whether to stop: Windows cancelled, or the view is ending.
    fn given_up(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.ctx.source().is_none()
    }
}

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        unpoisoned(&self.ctx.transfers).retain(|t| t.id != self.id);
    }
}

impl Ctx {
    fn source(&self) -> Option<Arc<MountSource>> {
        self.source.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

/// What the one connection to the folder of the views shares: the folder
/// `%USERPROFILE%\RawFSManager` is the sync root (so the shell shows one entry
/// in the navigation pane) and every view is a folder inside it, served by its
/// own [`Ctx`]; a request is matched to its view by the path.
struct Hub {
    /// Views that hold the connection; it ends with the last.
    users: usize,
    key: i64,
    /// The components of the folder of the views, as in [`Ctx::prefix`].
    base: Vec<String>,
    views: Vec<&'static Ctx>,
}

/// Locks: [`GATE`] first, then [`HUB`]. `HUB` is held only to look something
/// up or to change a field, never across a call out (a callback takes it, and
/// `CfDisconnectSyncRoot` waits for the callbacks).
static HUB: Mutex<Hub> = Mutex::new(Hub { users: 0, key: 0, base: Vec::new(), views: Vec::new() });
/// Only one start or end of the connection runs at a time.
static GATE: Mutex<()> = Mutex::new(());
/// Claimed (as a view name no folder can have) by the instance that holds the
/// connection: Windows allows one connection to a sync root.
const HUB_CLAIM: &str = "<hub>";

/// Lower-case components of a path, without the drive, as Windows spells it
/// in the requests (short names and links resolved when the path exists).
fn path_parts(p: &Path) -> Vec<String> {
    let real = std::fs::canonicalize(p);
    real.as_deref().unwrap_or(p)
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect()
}

/// What a request is about.
enum Target {
    /// A view; `true` when it is the view's own folder.
    View(&'static Ctx, bool),
    /// The folder of the views.
    Base,
    /// Anything else (a view that is over, a stray folder).
    Other,
}

/// Matches the request to its view by the path Windows reports.
///
/// # Safety
/// `info` is the pointer a callback received.
#[allow(unsafe_code)] // reads the path of the callback; SAFETY below.
unsafe fn target(info: &CF_CALLBACK_INFO) -> Target {
    // Callbacks call this before their own guard, so it has one: a panic
    // counts as the program's own folder, where nothing may be changed.
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller guarantees.
        let path = unsafe { normalized(info) };
        let parts: Vec<String> = core_::components(&path).map(str::to_lowercase).collect();
        let hub = unpoisoned(&HUB);
        if parts == hub.base {
            return Target::Base;
        }
        for ctx in &hub.views {
            if parts.starts_with(&ctx.prefix) {
                return Target::View(ctx, parts.len() == ctx.prefix.len());
            }
        }
        Target::Other
    }))
    .unwrap_or(Target::Base)
}

/// Gives the registrations of the folder of the views back: to the shell (it
/// takes the entry out of the navigation pane) and to the Cloud Files API.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn forget_base(api: &Api, visible: &Path) {
    crate::winvfs_root::unregister();
    let w = wide_path(visible);
    // SAFETY: `w` is a NUL-terminated wide path.
    unsafe { (api.unregister)(w.as_ptr()) };
}

/// The lock that orders starting and stopping the folder of the views.
/// Another start or stop may be held by a shell that does not answer: this
/// one then gets `None` instead of waiting for ever.
fn gate() -> Option<std::sync::MutexGuard<'static, ()>> {
    let began = std::time::Instant::now();
    loop {
        match GATE.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if began.elapsed() < std::time::Duration::from_secs(60) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(std::sync::TryLockError::WouldBlock) => return None,
        }
    }
}

/// A view starts: the first one registers and connects the folder of the
/// views.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn hub_enter(api: &'static Api, visible: &Path) -> Result<(), MountError> {
    let Some(_gate) = gate() else {
        return Err(MountError::Closing);
    };
    {
        let mut hub = unpoisoned(&HUB);
        if hub.users > 0 {
            hub.users += 1;
            return Ok(());
        }
    }
    if !volume_lock::claim_view(HUB_CLAIM) {
        return Err(MountError::Busy);
    }
    let fail = |e: MountError| {
        volume_lock::unclaim_view(HUB_CLAIM);
        e
    };
    // Nobody else holds it, so what is registered is what a run that is gone left.
    forget_base(api, visible);
    if let Err(e) = std::fs::create_dir_all(visible) {
        return Err(fail(MountError::Folder(e.to_string())));
    }
    if let Err(hr) = crate::winvfs_root::register(visible) {
        return Err(fail(MountError::Platform("StorageProviderSyncRootManager.Register", hr)));
    }
    let table = [
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS, Callback: Some(on_fetch_placeholders) },
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_FETCH_DATA, Callback: Some(on_fetch_data) },
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, Callback: Some(on_cancel) },
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_NOTIFY_DELETE, Callback: Some(on_delete) },
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_NOTIFY_RENAME, Callback: Some(on_rename) },
        CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_NONE, Callback: None },
    ];
    let root_w = wide_path(visible);
    // The requests start when the connection is made: the folder is known
    // before.
    unpoisoned(&HUB).base = path_parts(visible);
    let mut key: i64 = 0;
    // SAFETY: the table ends with the NONE entry; the callbacks find their
    // view by path, so no context is passed.
    let hr = unsafe { (api.connect)(root_w.as_ptr(), table.as_ptr(), std::ptr::null(), CF_CONNECT_FLAG_NONE, &mut key) };
    if hr < 0 {
        unpoisoned(&HUB).base.clear();
        forget_base(api, visible);
        return Err(fail(MountError::Platform("CfConnectSyncRoot", hr)));
    }
    let mut hub = unpoisoned(&HUB);
    hub.users = 1;
    hub.key = key;
    Ok(())
}

/// A view ends: the last one disconnects and unregisters the folder of the
/// views, and the folder goes when it is empty.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn hub_leave(api: &Api, visible: &Path) {
    let Some(_gate) = gate() else {
        // The last view stays counted: the connection is then used again by
        // the next one, or left to the clean-up of a later run.
        let mut hub = unpoisoned(&HUB);
        if hub.users > 1 {
            hub.users -= 1;
        }
        return;
    };
    let key = {
        let mut hub = unpoisoned(&HUB);
        hub.users = hub.users.saturating_sub(1);
        if hub.users > 0 {
            return;
        }
        hub.base.clear();
        std::mem::take(&mut hub.key)
    };
    // Not under the lock: the call waits for the requests in flight, which
    // look the view up under it.
    // SAFETY: `key` came from CfConnectSyncRoot and is disconnected once.
    unsafe { (api.disconnect)(key) };
    forget_base(api, visible);
    volume_lock::unclaim_view(HUB_CLAIM);
    remove_base(visible);
}

/// A running mount. Dropping it stops it.
pub struct Mount {
    root: PathBuf,
    ctx: *const Ctx,
    evictor: Option<JoinHandle<()>>,
    /// The folder name claimed for this view.
    name: String,
    stopped: bool,
    /// The folder watching and the writing back, when the view can write.
    running: Option<write::Running>,
}

/// How a view ended.
#[derive(Debug, Default)]
pub struct StopReport {
    /// What could not be removed, if anything.
    pub error: Option<String>,
    /// What was done in the folder and did not reach the volume.
    pub unsaved: Unsaved,
}

// SAFETY: `ctx` points to a leaked, never freed `Ctx` whose parts are all
// synchronized; the rest is plain data.
#[allow(unsafe_code)]
unsafe impl Send for Mount {}

/// Where the views are seen: `%USERPROFILE%\RawFSManager`, one folder per
/// mounted volume.
fn visible_base() -> Result<PathBuf, MountError> {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .ok_or_else(|| MountError::Folder("USERPROFILE is not set".into()))?;
    Ok(home.join("RawFSManager"))
}

/// Numbered names tried before giving up on suggesting a free one.
const SUGGESTIONS: u32 = 99;

/// The name offered for the volume `source`: its label, or that with `-2`,
/// `-3`... when the label is taken.
pub fn suggest_name(source: &MountSource) -> String {
    let name = core_::default_name(&source.label());
    for n in 1..=SUGGESTIONS {
        let shown = if n == 1 { name.clone() } else { format!("{name}-{n}") };
        if check_name(&shown).is_ok() {
            return shown;
        }
    }
    // Every one is taken: the dialog says so when this one is accepted.
    crate::applog::warn("no free folder name to suggest");
    name
}

/// Whether `name` can be the folder of a new view: valid, and neither held by
/// a running instance nor already a folder of the visible base.
pub fn check_name(name: &str) -> Result<(), MountError> {
    if !core_::name_ok(name) {
        return Err(MountError::NameBad);
    }
    let visible = visible_base()?;
    if !volume_lock::claim_view(name) {
        return Err(MountError::NameTaken);
    }
    let taken = visible.join(name).exists();
    volume_lock::unclaim_view(name);
    if taken { Err(MountError::NameTaken) } else { Ok(()) }
}

/// Cleans what views of programs that are gone left behind (see
/// `clean_stale`); the program does it when it starts. Each item of the
/// answer is a folder that could not be removed, with the reason.
pub fn clean_leftovers() -> CleanReport {
    match (load_api(), visible_base()) {
        (Some(api), Ok(visible)) => clean_stale(api, &visible),
        _ => CleanReport::default(),
    }
}

/// What the cleaning of a crashed run's folders found.
#[derive(Debug, Default)]
pub struct CleanReport {
    /// Folders that could not be removed, with the reason.
    pub failed: Vec<String>,
    /// Per view folder: what was never written to its volume and was copied
    /// out before the folder went.
    pub rescued: Vec<(String, Unsaved)>,
}

/// Gives back the registrations and folders of views whose program is gone:
/// `RawFSManager` in the user profile is the program's own, so every folder
/// in it that no running instance holds is what a crash left behind. The
/// folders that could not be removed are told, with the reason.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn clean_stale(api: &Api, visible: &Path) -> CleanReport {
    let mut report = CleanReport::default();
    crate::winvfs_root::remove_old_entry();
    {
        // No instance holds the folder of the views, so what is registered
        // for it is what a run that is gone left.
        if let Some(_gate) = gate()
            && unpoisoned(&HUB).users == 0 && volume_lock::claim_view(HUB_CLAIM) {
            forget_base(api, visible);
            volume_lock::unclaim_view(HUB_CLAIM);
        }
    }
    let Ok(rd) = std::fs::read_dir(visible) else {
        return report;
    };
    for e in rd.flatten() {
        let dir = e.path();
        let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
        if !dir.is_dir() || !volume_lock::claim_view(&name) {
            continue; // not a folder, or in use by an instance
        }
        // Nothing the user saved there is thrown away: it goes to the rescue
        // folder first.
        let saved = write::rescue(api, &dir, &name);
        if !saved.kept.is_empty() || !saved.lost.is_empty() {
            report.rescued.push((name.clone(), saved));
        }
        if let Err(err) = std::fs::remove_dir_all(&dir) {
            report.failed.push(format!("{} ({err})", dir.display()));
        }
        volume_lock::unclaim_view(&name);
    }
    // Only when no view is left in it, and no instance is putting one there.
    if let Some(_gate) = gate()
        && unpoisoned(&HUB).users == 0
        && volume_lock::claim_view(HUB_CLAIM)
    {
        remove_base(visible);
        volume_lock::unclaim_view(HUB_CLAIM);
    }
    report
}

/// Takes the folder of the views away when no view is left in it.
fn remove_base(base: &Path) {
    if std::fs::read_dir(base).is_ok_and(|mut d| d.next().is_none()) {
        // Not removed (opened in Explorer, say): the next start finds it empty.
        let _ = std::fs::remove_dir(base);
    }
}

fn filetime_now() -> i64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ((unix + UNIX_FROM_1601) * 10_000_000) as i64
}

impl Mount {
    /// Registers the folder, connects the callbacks and starts the cache
    /// thread. The folder is `%USERPROFILE%\RawFSManager\<name>`; `name` was
    /// accepted by [`check_name`] (it is checked again here).
    #[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
    pub fn start(source: MountSource, name: &str) -> Result<Mount, MountError> {
        let api = load_api().ok_or(MountError::Unsupported)?;
        source.check().map_err(|e| MountError::Source(e.to_string()))?;
        if !core_::name_ok(name) {
            return Err(MountError::NameBad);
        }
        let visible = visible_base()?;
        clean_stale(api, &visible);
        if !volume_lock::claim_view(name) {
            return Err(MountError::NameTaken);
        }
        let root = visible.join(name);
        // What is there now is not ours (a stale view was cleaned above).
        if root.exists() {
            volume_lock::unclaim_view(name);
            return Err(MountError::NameTaken);
        }
        if let Err(e) = hub_enter(api, &visible) {
            volume_lock::unclaim_view(name);
            return Err(e);
        }
        let undo = |why: MountError| {
            let _ = std::fs::remove_dir_all(&root);
            hub_leave(api, &visible);
            volume_lock::unclaim_view(name);
            why
        };
        if let Err(e) = std::fs::create_dir_all(&root) {
            return Err(undo(MountError::Folder(e.to_string())));
        }
        let hr = write::make_view_root(api, &root);
        if hr < 0 {
            return Err(undo(MountError::Platform("CfConvertToPlaceholder", hr)));
        }

        let (tx, rx) = channel::<Vec<(String, u64)>>();
        let writer = source.writable().then(|| write::Writer::new(&root));
        let ctx: &'static Ctx = Box::leak(Box::new(Ctx {
            api,
            source: RwLock::new(Some(Arc::new(source))),
            transfers: Mutex::new(Vec::new()),
            cache: Mutex::new(Cache::new(core_::CACHE_BUDGET)),
            evict_tx: Mutex::new(tx),
            evict_off: Mutex::new(None),
            evict_failures: AtomicU32::new(0),
            stamp: filetime_now(),
            w: writer,
            prefix: path_parts(&root),
        }));
        unpoisoned(&HUB).views.push(ctx);

        let evictor = std::thread::Builder::new()
            .name("rawfs-mount-evict".into())
            .spawn(move || {
                // Files that once held this thread (a dead device behind them).
                // They are tried again once the pause is over.
                let mut slow: std::collections::HashMap<String, std::time::Instant> = Default::default();
                while let Ok(paths) = rx.recv() {
                    for (p, size) in paths {
                        // What the user changed and the volume has not got yet stays.
                        let pending = ctx.w.is_some() && !write::may_dehydrate(ctx.api, &p);
                        let began = std::time::Instant::now();
                        slow.retain(|_, since| since.elapsed() < EVICT_PAUSE);
                        let tried = !pending && !slow.contains_key(&p);
                        let given_back = tried && dehydrate(ctx.api, &p);
                        if tried && began.elapsed() > SLOW_DEHYDRATE {
                            slow.insert(p.clone(), std::time::Instant::now());
                        }
                        if given_back {
                            ctx.evict_failures.store(0, Ordering::Relaxed);
                        } else if Path::new(&p).symlink_metadata().is_ok() {
                            // Still on disk, so still counted. A file that is
                            // gone is not a failure to give it back.
                            unpoisoned(&ctx.cache).touch(&p, size);
                            if tried && ctx.evict_failures.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_EVICT_FAILURES {
                                *unpoisoned(&ctx.evict_off) = Some(std::time::Instant::now());
                            }
                        }
                    }
                }
            });
        let evictor = match evictor {
            Ok(thread) => Some(thread),
            Err(e) => {
                // Without it the cache would grow without bound.
                let _ = Mount { root, ctx, evictor: None, name: name.to_string(), stopped: false, running: None }.stop();
                return Err(MountError::Folder(format!("the cache thread did not start: {e}")));
            }
        };
        let running = write::start(ctx, &root);
        let writes = ctx.w.is_some();
        let mount = Mount { root, ctx, evictor, name: name.to_string(), stopped: false, running };
        // A writing view that cannot watch its folder would look as if it
        // saved and never do: it is not shown.
        if writes && mount.running.is_none() {
            let _ = mount.stop();
            return Err(MountError::Folder("the folder cannot be watched for changes".into()));
        }
        Ok(mount)
    }

    /// The folder that shows the volume.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// How many folders hold changes that did not reach the volume yet (0
    /// for a view that only reads).
    #[allow(unsafe_code)] // reads the leaked context; SAFETY below.
    pub fn pending(&self) -> usize {
        // SAFETY: `ctx` is leaked and valid for the life of the process.
        let ctx = unsafe { &*self.ctx };
        ctx.w.as_ref().map_or(0, write::Writer::pending)
    }

    /// Writes what is still pending, disconnects, unregisters and deletes the
    /// cache folder; says what could not be removed and what did not reach
    /// the volume.
    pub fn stop(mut self) -> StopReport {
        self.shutdown()
    }

    #[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
    fn shutdown(&mut self) -> StopReport {
        let mut report = StopReport::default();
        if self.stopped {
            return report;
        }
        self.stopped = true;
        // SAFETY: `ctx` is leaked and valid for the life of the process.
        let ctx = unsafe { &*self.ctx };
        // While the volume and the callbacks are still there.
        if let Some(r) = self.running.take() {
            report.unsaved = write::finish(ctx, r, &self.name);
        }
        // New requests find no volume and fail; the ones in flight finish.
        *ctx.source.write().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // Its requests are answered as those of a view that is over from now
        // on, which is what lets its folder be deleted.
        unpoisoned(&HUB).views.retain(|v| !std::ptr::eq(*v, ctx));
        // Closing the channel ends the cache thread.
        *unpoisoned(&ctx.evict_tx) = channel().0;
        // A thread held by a device that does not answer is left behind.
        if let Some(h) = self.evictor.take() {
            write::join_within(h);
        }
        // The context stays (a late callback may hold its address), what is
        // big in it does not.
        *unpoisoned(&ctx.cache) = Cache::new(0);
        // A writer still at work reads the folder and the map: both stay, and
        // the next start rescues what is left there.
        if report.unsaved.unfinished {
            report.error = Some("a write is still running; the folder of the view was left in place".into());
        } else {
            if let Some(w) = &ctx.w {
                w.release();
            }
            report.error = std::fs::remove_dir_all(&self.root).err().map(|e| e.to_string());
        }
        if let Some(parent) = self.root.parent() {
            // The last view gives the folder of the views back.
            hub_leave(ctx.api, parent);
        }
        volume_lock::unclaim_view(&self.name);
        report
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// A file that takes this long to be given back is not tried again.
const SLOW_DEHYDRATE: std::time::Duration = std::time::Duration::from_secs(10);

/// Gives the data of a hydrated placeholder back (it stays in the folder as a
/// placeholder). True when it worked.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn dehydrate(api: &Api, path: &str) -> bool {
    let w = wide(path);
    // SAFETY: `w` is a NUL-terminated wide path.
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    if attrs == INVALID_ATTRS {
        return false;
    }
    // The placeholders are read-only, and a handle that may be written
    // cannot be opened on a read-only file: lift the mark for the call.
    if attrs & ATTR_READONLY != 0 {
        // SAFETY: as above.
        if unsafe { SetFileAttributesW(w.as_ptr(), attrs & !ATTR_READONLY) } == 0 {
            crate::applog::warn(&format!("could not lift the read-only mark of {path}: {}", std::io::Error::last_os_error()));
        }
    }
    // SAFETY: as above; the handle is closed below.
    let h = unsafe {
        CreateFileW(w.as_ptr(), GENERIC_WRITE, SHARE_ALL, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    let ok = if h == INVALID_HANDLE_VALUE {
        false
    } else {
        // SAFETY: `h` is a valid handle to a placeholder of this provider.
        let hr = unsafe { (api.dehydrate)(h, 0, -1, CF_DEHYDRATE_FLAG_NONE, std::ptr::null_mut()) };
        // SAFETY: `h` is closed exactly once.
        unsafe { CloseHandle(h) };
        hr >= 0
    };
    if attrs & ATTR_READONLY != 0 {
        // Only the mark goes back: the call above may have changed others.
        // SAFETY: as above.
        let now = unsafe { GetFileAttributesW(w.as_ptr()) };
        // SAFETY: as above.
        if now == INVALID_ATTRS || unsafe { SetFileAttributesW(w.as_ptr(), now | ATTR_READONLY) } == 0 {
            crate::applog::warn(&format!("could not set the read-only mark of {path} again: {}", std::io::Error::last_os_error()));
        }
    }
    ok
}

/// `size_of` of the part of the parameters block a member uses, as the
/// platform wants it in `ParamSize`.
macro_rules! param_size {
    ($member:ident, $ty:ty) => {
        (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of::<$ty>()) as u32
    };
}

#[path = "winvfs_write.rs"]
mod write;
pub use write::{STOP_LIMIT, Unsaved};

/// # Safety
/// `info` is the pointer a callback received.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe fn op(api: &Api, info: &CF_CALLBACK_INFO, ty: CF_OPERATION_TYPE, params: &mut CF_OPERATION_PARAMETERS) -> Hr {
    let oi = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: ty,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        CorrelationVector: info.CorrelationVector.cast_const(),
        SyncStatus: std::ptr::null(),
        RequestKey: info.RequestKey,
    };
    // SAFETY: both blocks are fully initialized and outlive the call.
    unsafe { (api.execute)(&oi, params) }
}

/// The path Windows reports for what a callback is about, relative to the
/// volume (without the drive).
///
/// # Safety
/// `info` is the pointer a callback received.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe fn normalized(info: &CF_CALLBACK_INFO) -> String {
    // SAFETY: the platform passes a NUL-terminated string or null.
    unsafe { from_wide(info.NormalizedPath) }
}

/// The identity the placeholder carries: the path in the volume.
///
/// # Safety
/// `info` is the pointer a callback received.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe fn identity_path(info: &CF_CALLBACK_INFO) -> String {
    let (p, n) = if info.FileIdentity.is_null() || info.FileIdentityLength == 0 {
        (info.SyncRootIdentity, info.SyncRootIdentityLength)
    } else {
        (info.FileIdentity, info.FileIdentityLength)
    };
    if p.is_null() || n == 0 {
        return "/".into();
    }
    // SAFETY: the platform passes `n` readable bytes at `p`.
    let bytes = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), n as usize) };
    String::from_utf8_lossy(bytes).into_owned()
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe extern "system" fn on_fetch_placeholders(info: *const CF_CALLBACK_INFO, _p: *const CF_CALLBACK_PARAMETERS) {
    // SAFETY: the platform passes valid pointers for the callback's duration.
    let info = unsafe { &*info };
    let Some(api) = load_api() else { return };
    // SAFETY: as above.
    let ctx = match unsafe { target(info) } {
        Target::View(ctx, _) => ctx,
        // The folder of the views (the views are in it already) or a view that
        // is over (its folder is being deleted): nothing to add, and the
        // listing does not fail.
        Target::Base | Target::Other => return send_placeholders(api, info, None, &[]),
    };
    let done = catch_unwind(AssertUnwindSafe(|| {
        let path = write::item_src(ctx, &unsafe { normalized(info) }, unsafe { identity_path(info) });
        let listing = ctx.source().ok_or(()).and_then(|s| s.list(&path).map_err(|_| ()));
        match listing {
            Ok(entries) => send_placeholders(api, info, Some(ctx), &entries),
            Err(()) => send_placeholders_failed(api, info),
        }
    }));
    // A request is always answered, or the application that opened the folder hangs.
    if done.is_err() {
        send_placeholders_failed(api, info);
    }
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn send_placeholders_failed(api: &Api, info: &CF_CALLBACK_INFO) {
    write::answer(api, info, CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS, |p| {
        p.ParamSize = param_size!(TransferPlaceholders, CF_OPERATION_PARAMETERS_0_4);
        p.Anonymous.TransferPlaceholders.CompletionStatus = STATUS_UNSUCCESSFUL;
    });
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn send_placeholders(api: &Api, info: &CF_CALLBACK_INFO, ctx: Option<&Ctx>, entries: &[MountEntry]) {
    let usable: Vec<&MountEntry> = entries.iter().filter(|e| e.src.len() <= MAX_IDENTITY).collect();
    if usable.len() < entries.len() {
        crate::applog::warn(&format!(
            "Explorer view: {} item(s) not listed: their path in the volume is too long",
            entries.len() - usable.len()
        ));
    }
    let total = usable.len() as i64;
    let mut batches: Vec<&[&MountEntry]> = usable.chunks(BATCH).collect();
    if batches.is_empty() {
        batches.push(&[]);
    }
    let last = batches.len() - 1;
    for (i, batch) in batches.into_iter().enumerate() {
        let names: Vec<Vec<u16>> = batch.iter().map(|e| wide(&e.name)).collect();
        let mut items: Vec<CF_PLACEHOLDER_CREATE_INFO> = Vec::with_capacity(batch.len());
        for (e, n) in batch.iter().zip(&names) {
            // SAFETY: plain-data struct; zeroed is a valid state.
            let mut c: CF_PLACEHOLDER_CREATE_INFO = unsafe { std::mem::zeroed() };
            c.RelativeFileName = n.as_ptr();
            // A date the volume does not keep is its modification date; with
            // none at all, the time of the mount.
            let kept = |t: Option<crate::fs_core::Stamp>| t.and_then(crate::filetime::filetime);
            let modified = kept(e.times.modified).unwrap_or_else(|| ctx.map_or(0, |c| c.stamp));
            c.FsMetadata.BasicInfo.CreationTime = kept(e.times.created).unwrap_or(modified);
            c.FsMetadata.BasicInfo.LastAccessTime = kept(e.times.accessed).unwrap_or(modified);
            c.FsMetadata.BasicInfo.LastWriteTime = modified;
            c.FsMetadata.BasicInfo.ChangeTime = modified;
            c.FsMetadata.BasicInfo.FileAttributes = write::file_attributes(ctx.is_some_and(|c| c.w.is_some()), e.is_dir);
            // The size comes from the volume: kept positive whatever it says.
            c.FsMetadata.FileSize = if e.is_dir { 0 } else { e.size.min(i64::MAX as u64) as i64 };
            c.FileIdentity = e.src.as_ptr().cast();
            c.FileIdentityLength = e.src.len() as u32;
            c.Flags = CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC;
            items.push(c);
        }
        // SAFETY: plain-data union; zeroed is a valid state.
        let mut p: CF_OPERATION_PARAMETERS = unsafe { std::mem::zeroed() };
        p.ParamSize = param_size!(TransferPlaceholders, CF_OPERATION_PARAMETERS_0_4);
        // Only a live view is complete: a folder asked about while its view is
        // still being set up is asked about again.
        p.Anonymous.TransferPlaceholders.Flags = if i == last && ctx.is_some() {
            CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION
        } else {
            0
        };
        p.Anonymous.TransferPlaceholders.CompletionStatus = 0;
        p.Anonymous.TransferPlaceholders.PlaceholderTotalCount = total;
        p.Anonymous.TransferPlaceholders.PlaceholderArray =
            if items.is_empty() { std::ptr::null_mut() } else { items.as_mut_ptr() };
        p.Anonymous.TransferPlaceholders.PlaceholderCount = items.len() as u32;
        // SAFETY: `items`, `names` and the identities outlive the call.
        let hr = unsafe { op(api, info, CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS, &mut p) };
        if hr < 0 {
            send_placeholders_failed(api, info);
            return;
        }
        // What Windows now has in the folder is known to the view.
        // SAFETY: `info` is the callback's own.
        if let Some(ctx) = ctx {
            write::listed(ctx, &unsafe { normalized(info) }, batch);
        }
    }
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn transfer(api: &Api, info: &CF_CALLBACK_INFO, offset: u64, data: Option<&[u8]>, len: u64, status: i32) -> bool {
    // SAFETY: plain-data union; zeroed is a valid state.
    let mut p: CF_OPERATION_PARAMETERS = unsafe { std::mem::zeroed() };
    p.ParamSize = param_size!(TransferData, CF_OPERATION_PARAMETERS_0_0);
    p.Anonymous.TransferData.CompletionStatus = status;
    p.Anonymous.TransferData.Buffer = data.map_or(std::ptr::null(), |d| d.as_ptr().cast());
    p.Anonymous.TransferData.Offset = offset as i64;
    p.Anonymous.TransferData.Length = len as i64;
    // SAFETY: `data` (when given) holds `len` bytes and outlives the call.
    unsafe { op(api, info, CF_OPERATION_TYPE_TRANSFER_DATA, &mut p) >= 0 }
}

/// Serves `[start, end)` of the file in blocks; every block handed over also
/// tells the platform the request is alive. `sent` advances as bytes are
/// accepted, so a failure can be reported for exactly what is missing.
fn serve(
    ctx: &Ctx,
    info: &CF_CALLBACK_INFO,
    path: &str,
    start: u64,
    end: u64,
    sent: &std::cell::Cell<u64>,
) -> Result<(), ()> {
    let source = ctx.source().ok_or(())?;
    let serving = Serving::new(ctx, info.TransferKey, start, end);
    let mut buf = vec![0u8; core_::CHUNK.min(end - start) as usize];
    for (off, len) in core_::chunks(start, end) {
        if serving.given_up() {
            return Err(());
        }
        let block = &mut buf[..len as usize];
        let got = source.read(path, off, block).map_err(|_| ())?;
        if got < block.len() {
            return Err(()); // the volume has fewer bytes than the file claims
        }
        if !transfer(ctx.api, info, off, Some(block), len, 0) {
            return Err(());
        }
        sent.set(off + len);
        // SAFETY: the connection and transfer keys are the callback's own.
        unsafe { (ctx.api.progress)(info.ConnectionKey, info.TransferKey, info.FileSize, (off + len) as i64) };
    }
    Ok(())
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe extern "system" fn on_fetch_data(info: *const CF_CALLBACK_INFO, params: *const CF_CALLBACK_PARAMETERS) {
    // SAFETY: the platform passes valid pointers for the callback's duration.
    let (info, fd) = unsafe { (&*info, (*params).Anonymous.FetchData) };
    let Some(api) = load_api() else { return };
    let size = info.FileSize.max(0) as u64;
    let req = Request {
        offset: fd.RequiredFileOffset,
        length: fd.RequiredLength,
        optional_offset: fd.OptionalFileOffset,
        optional_length: fd.OptionalLength,
    };
    let Some((start, end)) = core_::plan(req, size) else {
        // Nothing sensible was asked for: still answer, or the opener hangs.
        let off = fd.RequiredFileOffset.max(0) as u64;
        transfer(api, info, off, None, fd.RequiredLength.max(0) as u64, STATUS_UNSUCCESSFUL);
        return;
    };
    // SAFETY: as above.
    let Target::View(ctx, _) = (unsafe { target(info) }) else {
        // A request for what is not a view's: answered, or the opener hangs.
        transfer(api, info, start, None, end - start, STATUS_UNSUCCESSFUL);
        return;
    };
    let sent = std::cell::Cell::new(start);
    let done = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as above.
        let path = write::item_src(ctx, &unsafe { normalized(info) }, unsafe { identity_path(info) });
        serve(ctx, info, &path, start, end, &sent)
    }));
    if !matches!(done, Ok(Ok(()))) {
        let at = sent.get();
        transfer(api, info, at, None, end - at, STATUS_UNSUCCESSFUL);
    }
    // A file of which nothing arrived takes no room in the cache.
    if sent.get() == start && end > start {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as above.
        let local = unsafe { format!("{}{}", from_wide(info.VolumeDosName), from_wide(info.NormalizedPath)) };
        note_use(ctx, &local, size);
    }));
}

/// Counts a file as held in the cache and hands the oldest ones back when the
/// total is over the budget.
fn note_use(ctx: &Ctx, local: &str, size: u64) {
    // While handing back is paused the files are still counted.
    let paused = {
        let mut off = unpoisoned(&ctx.evict_off);
        if off.is_some_and(|since| since.elapsed() >= EVICT_PAUSE) {
            *off = None;
            ctx.evict_failures.store(0, Ordering::Relaxed);
        }
        off.is_some()
    };
    let victims = {
        let mut c = unpoisoned(&ctx.cache);
        c.touch(local, size);
        if paused { Vec::new() } else { c.victims(local) }
    };
    if !victims.is_empty() {
        // Refused only while the view ends.
        let _ = unpoisoned(&ctx.evict_tx).send(victims);
    }
}

#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe extern "system" fn on_cancel(info: *const CF_CALLBACK_INFO, params: *const CF_CALLBACK_PARAMETERS) {
    let _ = catch_unwind(|| {
        // SAFETY: the platform passes valid pointers for the callback's
        // duration; this callback's parameters are those of a cancelled fetch.
        let (info, range) = unsafe { (&*info, (*params).Anonymous.Cancel.Anonymous.FetchData) };
        // SAFETY: as above.
        if let Target::View(ctx, _) = unsafe { target(info) } {
            let start = range.FileOffset.max(0) as u64;
            let end = start.saturating_add(range.Length.max(0) as u64);
            // a cancel that comes after the answer finds nothing to stop
            for t in unpoisoned(&ctx.transfers).iter_mut() {
                if t.key == info.TransferKey && t.start < end && start < t.end {
                    t.cancelled.store(true, Ordering::Relaxed);
                }
            }
        }
    });
}

/// Windows asks before a placeholder is deleted. A view that can write has
/// the volume delete it first (and the deletion is refused if the volume
/// refuses); a read-only view refuses, so it never looks like a way to change
/// the volume.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe extern "system" fn on_delete(info: *const CF_CALLBACK_INFO, _p: *const CF_CALLBACK_PARAMETERS) {
    // SAFETY: the platform passes valid pointers for the callback's duration.
    let info = unsafe { &*info };
    let Some(api) = load_api() else { return };
    // Whatever happens the platform is answered: a refusal if the work failed.
    // SAFETY: as above.
    let status = match unsafe { target(info) } {
        Target::View(_, true) | Target::Base => STATUS_ACCESS_DENIED, // the folders of the program itself
        Target::View(ctx, false) => {
            catch_unwind(AssertUnwindSafe(|| write::delete_item(ctx, &unsafe { normalized(info) })))
                .unwrap_or(STATUS_UNSUCCESSFUL)
        }
        // A view that is over: what is left of it may go.
        Target::Other => 0,
    };
    let _ = catch_unwind(AssertUnwindSafe(|| write::answer_delete(api, info, status)));
}

/// The same for renaming and moving.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
unsafe extern "system" fn on_rename(info: *const CF_CALLBACK_INFO, params: *const CF_CALLBACK_PARAMETERS) {
    // SAFETY: the platform passes valid pointers for the callback's duration.
    let (info, rename) = unsafe { (&*info, (*params).Anonymous.Rename) };
    let Some(api) = load_api() else { return };
    // Whatever happens the platform is answered: a refusal if the work failed.
    // SAFETY: as above.
    let status = match unsafe { target(info) } {
        Target::View(_, true) | Target::Base => STATUS_ACCESS_DENIED,
        Target::View(ctx, false) => catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: the platform passes NUL-terminated paths.
            let (from, to) = unsafe { (normalized(info), from_wide(rename.TargetPath)) };
            write::rename_item(ctx, &from, &to, rename.Flags)
        }))
        .unwrap_or(STATUS_UNSUCCESSFUL),
        Target::Other => 0,
    };
    let _ = catch_unwind(AssertUnwindSafe(|| write::answer_rename(api, info, status)));
}
