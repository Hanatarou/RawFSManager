//! winvfs_write — the half of the Explorer view that writes back into the
//! volume (only when the window handed the volume over in write mode).
//!
//! Deleting and renaming placeholders are announced by Windows before they
//! happen, so they are done in the volume first and refused when the volume
//! refuses. Creating a file or folder and saving a file are not announced:
//! a thread watches the folder, and once a folder has been quiet for a while
//! the layer compares it with the volume (`winvfs_sync::plan`) and makes the
//! volume match. A new file is then turned into a placeholder, so from then
//! on it is handled like the others.
//!
//! Nothing here runs on the thread of the window. Every change of the
//! volume goes through [`MountSource`], which hands it to the view's own
//! writer (the engine the window handed over, on a thread of its own).

use crate::sync_util::unpoisoned;
use super::{
    ATTR_DIRECTORY, Api, Ctx, MountEntry, MountSource, SHARE_ALL, STATUS_ACCESS_DENIED, STATUS_UNSUCCESSFUL, wide_path,
};
use crate::winvfs_sync::{self as sync, Action, Dirty, Kind, Local, Node, PathMap, Quiet};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::CloudFilters::*;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ACTION_MODIFIED,
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FindClose, FindFirstFileW, FindNextFileW, OPEN_EXISTING, ReadDirectoryChangesW,
    WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::CancelIoEx;

/// How long Windows' own request (delete, rename) waits for the window.
const ASK_WAIT: Duration = Duration::from_secs(45);
/// The same for a deletion found by looking at the folder.
const FOUND_WAIT: Duration = Duration::from_secs(120);
/// How long stopping the view waits for what is still to be written.
const FLUSH_MAX: Duration = Duration::from_secs(120);
/// How long it then waits for the writing thread to end.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// The longest a view takes to stop: what is pending, then the waits for the
/// watching, writing and cache threads.
pub const STOP_LIMIT: Duration = Duration::from_secs(FLUSH_MAX.as_secs() + 4 * STOP_WAIT.as_secs());
/// Times a file that an application holds is tried again (one per quiet period).
const MAX_TRIES: u32 = 200;
const ATTR_REPARSE: u32 = 0x400;
const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_TEMPORARY: u32 = 0x100;
const ATTR_NORMAL: u32 = 0x80;
const WRITE_DAC: u32 = 0x0004_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_LIST_DIRECTORY: u32 = 0x1;
/// A cloud placeholder's reparse tag, whatever its state bits.
const CLOUD_TAG: u32 = 0x9000_001A;
const CLOUD_TAG_MASK: u32 = 0xFFFF_0FFF;
const SHARING_VIOLATION: i32 = 32;
const LOCK_VIOLATION: i32 = 33;

/// What the write-back keeps (present only for a view that can write).
pub(super) struct Writer {
    root: PathBuf,
    /// The view's folder as the components of its path without the drive,
    /// lower case: what Windows' volume-relative paths start with.
    root_parts: Vec<String>,
    pub(super) map: Mutex<PathMap>,
    dirty: Mutex<Dirty>,
    wake: Condvar,
    /// The view is going away: nothing more is done.
    stopping: AtomicBool,
    /// Everything pending is looked at now, quiet or not.
    flushing: AtomicBool,
    /// The sync thread has taken folders and has not finished them.
    working: AtomicBool,
    /// Those folders; one leaves the list when it has been looked at.
    batch: Mutex<Vec<String>>,
    /// Files and folders that could not be written to the volume.
    failed: Mutex<HashSet<String>>,
    tries: Mutex<HashMap<String, u32>>,
    started: Instant,
}

impl Writer {
    pub(super) fn new(root: &Path) -> Writer {
        Writer {
            root: root.to_path_buf(),
            root_parts: super::path_parts(root),
            map: Mutex::new(PathMap::default()),
            dirty: Mutex::new(Dirty::default()),
            wake: Condvar::new(),
            stopping: AtomicBool::new(false),
            flushing: AtomicBool::new(false),
            working: AtomicBool::new(false),
            batch: Mutex::new(Vec::new()),
            failed: Mutex::new(HashSet::new()),
            tries: Mutex::new(HashMap::new()),
            started: Instant::now(),
        }
    }

    /// Lets go of what is big (the map of the view's paths); the view is over.
    pub(super) fn release(&self) {
        *unpoisoned(&self.map) = PathMap::default();
        *unpoisoned(&self.dirty) = Dirty::default();
        unpoisoned(&self.failed).clear();
        unpoisoned(&self.tries).clear();
    }

    /// How many folders wait to be looked at (the one being written counts).
    pub(super) fn pending(&self) -> usize {
        unpoisoned(&self.dirty).len() + usize::from(self.working.load(Ordering::SeqCst))
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// The path of `rel` on disk.
    fn local(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in rel.split(['/', '\\']).filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p
    }

    /// A path Windows reports (relative to the volume, with its drive left
    /// out) as a path relative to the view; `None` when it is not inside.
    pub(super) fn rel_of(&self, volume_path: &str) -> Option<String> {
        let parts: Vec<&str> = crate::winvfs_core::components(volume_path).collect();
        if parts.len() < self.root_parts.len() {
            return None;
        }
        let inside = self.root_parts.iter().zip(&parts).all(|(a, b)| *a == b.to_lowercase());
        inside.then(|| parts[self.root_parts.len()..].join("/"))
    }

    fn mark_event(&self, rel: &str) {
        unpoisoned(&self.dirty).event(rel, self.now_ms());
        self.wake.notify_one();
    }

    fn mark_dir_now(&self, rel: &str) {
        unpoisoned(&self.dirty).mark(rel, 0);
        self.wake.notify_one();
    }

    fn note_failed(&self, rel: &str) {
        unpoisoned(&self.failed).insert(rel.to_string());
    }

    fn note_done(&self, rel: &str) {
        unpoisoned(&self.failed).remove(rel);
        unpoisoned(&self.tries).remove(rel);
    }

    /// Whether the file is worth another try; counts it.
    fn try_again(&self, rel: &str) -> bool {
        let mut t = unpoisoned(&self.tries);
        let n = t.entry(rel.to_string()).or_insert(0);
        *n += 1;
        *n <= MAX_TRIES
    }
}

// ---- what the platform tells about files ------------------------------------

/// Whether the entry found is a placeholder, and in sync.
fn kind_of(api: &Api, attrs: u32, tag: u32) -> Kind {
    if attrs & ATTR_REPARSE != 0 && tag & CLOUD_TAG_MASK == CLOUD_TAG {
        // SAFETY: a plain function of two integers.
        let state = unsafe { (api.state)(attrs, tag) };
        Kind::Placeholder { in_sync: state & CF_PLACEHOLDER_STATE_IN_SYNC != 0 }
    } else {
        Kind::Plain
    }
}

fn name_of(d: &WIN32_FIND_DATAW) -> String {
    let n = d.cFileName.iter().position(|&c| c == 0).unwrap_or(d.cFileName.len());
    String::from_utf16_lossy(&d.cFileName[..n])
}

/// What is in a folder of the view, `None` when the folder cannot be read
/// (it is gone). Links of any other kind, system files and the temporary
/// files of applications are left out: they are not the volume's.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn list_local(api: &Api, dir: &Path) -> Option<Vec<Local>> {
    let w = wide_path(&dir.join("*"));
    // SAFETY: plain-data struct; zeroed is a valid state.
    let mut d: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `w` is a NUL-terminated wide path and `d` outlives the call.
    let h = unsafe { FindFirstFileW(w.as_ptr(), &mut d) };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut out = Vec::new();
    loop {
        let name = name_of(&d);
        let attrs = d.dwFileAttributes;
        let tag = d.dwReserved0;
        let foreign_link = attrs & ATTR_REPARSE != 0 && tag & CLOUD_TAG_MASK != CLOUD_TAG;
        let hidden_system = attrs & ATTR_HIDDEN != 0 && attrs & ATTR_SYSTEM != 0;
        if name != "." && name != ".." && !foreign_link && !hidden_system && attrs & ATTR_TEMPORARY == 0 {
            out.push(Local { name, is_dir: attrs & ATTR_DIRECTORY != 0, kind: kind_of(api, attrs, tag) });
        }
        // SAFETY: `h` is a live search handle and `d` outlives the call.
        if unsafe { FindNextFileW(h, &mut d) } == 0 {
            break;
        }
    }
    // SAFETY: `h` is closed exactly once.
    unsafe { FindClose(h) };
    Some(out)
}

/// What the file at `path` is, `None` when it is not there.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn state_of(api: &Api, path: &Path) -> Option<(bool, Kind)> {
    let w = wide_path(path);
    // SAFETY: plain-data struct; zeroed is a valid state.
    let mut d: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let h = unsafe { FindFirstFileW(w.as_ptr(), &mut d) };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `h` is closed exactly once.
    unsafe { FindClose(h) };
    Some((d.dwFileAttributes & ATTR_DIRECTORY != 0, kind_of(api, d.dwFileAttributes, d.dwReserved0)))
}

/// Opens `path` for the platform calls that change what it is: `WRITE_DAC`
/// is enough for them and does not clash with what an application holds.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn open_for_state(path: &Path, access: u32) -> Option<HANDLE> {
    let w = wide_path(path);
    // SAFETY: `w` is a NUL-terminated wide path; the handle is closed by the caller.
    let h = unsafe {
        CreateFileW(w.as_ptr(), access, SHARE_ALL, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, std::ptr::null_mut())
    };
    (h != INVALID_HANDLE_VALUE).then_some(h)
}

/// Turns an ordinary file or folder of the view into a placeholder of the
/// volume path `src`, in sync. True when it worked; when not, the file simply
/// stays an ordinary one that the folder watching keeps looking after.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn convert(api: &Api, path: &Path, src: &str) -> bool {
    let Some(h) = open_for_state(path, WRITE_DAC | FILE_READ_ATTRIBUTES) else { return false };
    // SAFETY: `h` is a valid handle; the identity lives through the call.
    let hr = unsafe {
        (api.convert)(h, src.as_ptr().cast(), src.len() as u32, CF_CONVERT_FLAG_MARK_IN_SYNC, std::ptr::null_mut(), std::ptr::null_mut())
    };
    // SAFETY: `h` is closed exactly once.
    unsafe { CloseHandle(h) };
    hr >= 0
}

/// Turns the folder of a view into a placeholder of the root of the volume,
/// which Windows fills (asks `FETCH_PLACEHOLDERS`) when it is opened. The
/// answer is an HRESULT.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn make_view_root(api: &Api, path: &Path) -> i32 {
    let Some(h) = open_for_state(path, WRITE_DAC | FILE_READ_ATTRIBUTES) else {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(5) as u32;
        return (0x8007_0000 | (code & 0xFFFF)) as i32;
    };
    // SAFETY: `h` is a valid handle; the identity lives through the call.
    let hr = unsafe {
        (api.convert)(
            h,
            b"/".as_ptr().cast(),
            1,
            CF_CONVERT_FLAG_MARK_IN_SYNC | CF_CONVERT_FLAG_ENABLE_ON_DEMAND_POPULATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // SAFETY: `h` is closed exactly once.
    unsafe { CloseHandle(h) };
    hr
}

/// Marks a placeholder as in sync with the volume.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn set_in_sync(api: &Api, path: &Path) -> bool {
    let Some(h) = open_for_state(path, WRITE_DAC | FILE_READ_ATTRIBUTES) else { return false };
    // SAFETY: `h` is a valid handle.
    let hr = unsafe { (api.set_in_sync)(h, CF_IN_SYNC_STATE_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, std::ptr::null_mut()) };
    // SAFETY: `h` is closed exactly once.
    unsafe { CloseHandle(h) };
    hr >= 0
}

/// Brings every byte of a placeholder to the disk, so that reading it
/// afterwards never asks the volume (which is about to change).
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn hydrate(api: &Api, path: &Path) {
    let Some(h) = open_for_state(path, GENERIC_READ) else { return };
    // SAFETY: `h` is a valid handle.
    unsafe { (api.hydrate)(h, 0, -1, CF_HYDRATE_FLAG_NONE, std::ptr::null_mut()) };
    // SAFETY: `h` is closed exactly once.
    unsafe { CloseHandle(h) };
}

// ---- Windows asks before it deletes or renames ------------------------------

/// The path in the volume of what a callback is about: from the map when the
/// view can write (a rename changes it), else what the placeholder carries.
pub(super) fn item_src(ctx: &Ctx, normalized: &str, identity: String) -> String {
    let Some(w) = &ctx.w else { return identity };
    let Some(rel) = w.rel_of(normalized) else { return identity };
    unpoisoned(&w.map).get(&rel).map_or(identity, |n| n.src.clone())
}

/// Makes the volume delete what Windows is about to delete. The answer is
/// the status for the platform: 0 lets the deletion go on.
pub(super) fn delete_item(ctx: &Ctx, normalized: &str) -> i32 {
    let Some(w) = &ctx.w else { return STATUS_ACCESS_DENIED };
    let (Some(source), Some(rel)) = (ctx.source(), w.rel_of(normalized)) else { return STATUS_ACCESS_DENIED };
    let Some(node) = unpoisoned(&w.map).get(&rel).cloned() else { return STATUS_ACCESS_DENIED };
    match source.delete(&node.src, ASK_WAIT) {
        Ok(()) => {
            unpoisoned(&w.map).remove(&rel);
            w.note_done(&rel);
            0
        }
        Err(_) => STATUS_UNSUCCESSFUL,
    }
}

/// Makes the volume rename or move what Windows is about to rename. Moving
/// out of the view is refused: what would be left there is an empty shell.
pub(super) fn rename_item(ctx: &Ctx, normalized: &str, target: &str, flags: i32) -> i32 {
    let Some(w) = &ctx.w else { return STATUS_ACCESS_DENIED };
    if flags & CF_CALLBACK_RENAME_FLAG_TARGET_IN_SCOPE == 0 {
        return STATUS_ACCESS_DENIED;
    }
    let (Some(source), Some(from), Some(to)) = (ctx.source(), w.rel_of(normalized), w.rel_of(target)) else {
        return STATUS_ACCESS_DENIED;
    };
    let planned = {
        let map = unpoisoned(&w.map);
        map.get(&from).cloned().zip(map.src_for_new(&to))
    };
    let Some((node, to_src)) = planned else { return STATUS_ACCESS_DENIED };
    match source.rename(&node.src, &to_src, ASK_WAIT) {
        Ok(()) => {
            unpoisoned(&w.map).rename(&from, &to, &to_src);
            // Content still to be sent goes with the file to its new name,
            // with its tries counted again.
            let unsent = unpoisoned(&w.failed).contains(&from);
            w.note_done(&from);
            w.note_done(&to);
            if unsent {
                w.note_failed(&to);
                w.mark_event(&to);
            }
            0
        }
        Err(_) => STATUS_UNSUCCESSFUL,
    }
}

/// Tells the platform what became of a delete or rename it asked about.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn answer_delete(api: &Api, info: &CF_CALLBACK_INFO, status: i32) {
    answer(api, info, CF_OPERATION_TYPE_ACK_DELETE, |p| {
        p.ParamSize = param_size!(AckDelete, CF_OPERATION_PARAMETERS_0_7);
        p.Anonymous.AckDelete.CompletionStatus = status;
    });
}

/// See [`answer_delete`].
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn answer_rename(api: &Api, info: &CF_CALLBACK_INFO, status: i32) {
    answer(api, info, CF_OPERATION_TYPE_ACK_RENAME, |p| {
        p.ParamSize = param_size!(AckRename, CF_OPERATION_PARAMETERS_0_6);
        p.Anonymous.AckRename.CompletionStatus = status;
    });
}

/// One answer to a request, its parameters written by `fill`.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn answer(
    api: &Api,
    info: &CF_CALLBACK_INFO,
    kind: CF_OPERATION_TYPE,
    fill: impl FnOnce(&mut CF_OPERATION_PARAMETERS),
) {
    // SAFETY: plain-data union; zeroed is a valid state.
    let mut p: CF_OPERATION_PARAMETERS = unsafe { std::mem::zeroed() };
    fill(&mut p);
    // SAFETY: `info` is the callback's own; `p` is initialized.
    unsafe { super::op(api, info, kind, &mut p) };
}

/// A folder's entries were handed to Windows: from now on the view knows
/// where they come from.
pub(super) fn listed(ctx: &Ctx, normalized: &str, entries: &[&MountEntry]) {
    let Some(w) = &ctx.w else { return };
    let Some(dir) = w.rel_of(normalized) else { return };
    let nodes = entries.iter().map(|e| Node { name: e.name.clone(), src: e.src.clone(), is_dir: e.is_dir });
    unpoisoned(&w.map).extend(&dir, nodes);
}

// ---- looking at the folder --------------------------------------------------

/// The change events of the view's folder, until the handle is cancelled.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn watch(ctx: &'static Ctx, dir: usize) {
    let Some(w) = &ctx.w else { return };
    let dir = dir as HANDLE;
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_CREATION;
    // u64 units keep the records aligned.
    let mut buf = vec![0u64; 16 * 1024];
    // Looked at before every wait: a stop that came while the last events
    // were worked on must not start another.
    while !w.stopped() {
        let mut got = 0u32;
        // SAFETY: `dir` is a directory handle opened for listing; `buf` is
        // writable for the length given.
        let ok = unsafe {
            ReadDirectoryChangesW(dir, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, 1, filter, &mut got, std::ptr::null_mut(), None)
        };
        if ok == 0 || w.stopped() {
            return;
        }
        if got == 0 {
            // The buffer overflowed: events were lost, so everything is looked at.
            let keys = unpoisoned(&w.map).dir_keys();
            unpoisoned(&w.dirty).everything(keys, w.now_ms());
            w.wake.notify_one();
            continue;
        }
        let bytes: &[u8] = {
            // SAFETY: the kernel wrote `got` bytes into the start of `buf`.
            unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), got as usize) }
        };
        // Data arriving makes many events for one file: each is looked at once
        // per batch.
        let mut looked: HashMap<String, bool> = HashMap::new();
        let mut at = 0usize;
        while at + 12 <= bytes.len() {
            let next = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
            let action = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]);
            let len = u32::from_le_bytes([bytes[at + 8], bytes[at + 9], bytes[at + 10], bytes[at + 11]]) as usize;
            if at + 12 + len <= bytes.len() {
                let units: Vec<u16> =
                    bytes[at + 12..at + 12 + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let rel = String::from_utf16_lossy(&units).replace('\\', "/");
                let matters = !rel.is_empty()
                    && (action != FILE_ACTION_MODIFIED || *looked.entry(rel.clone()).or_insert_with(|| changed(ctx, w, &rel)));
                if matters {
                    w.mark_event(&rel);
                }
            }
            if next == 0 {
                break;
            }
            at += next;
        }
    }
}


/// Whether a write can mean a change the volume has to know. A write to a
/// placeholder that is in sync is the platform's own (data arriving), and a
/// change of a folder is told by what changed in it.
fn changed(ctx: &Ctx, w: &Writer, rel: &str) -> bool {
    !matches!(
        state_of(ctx.api, &w.local(rel)),
        Some((true, _) | (false, Kind::Placeholder { in_sync: true }))
    )
}

/// Looks at the folders that have been quiet, one after another, until the
/// view stops.
fn sync_loop(ctx: &'static Ctx) {
    let Some(w) = &ctx.w else { return };
    loop {
        let batch = {
            let mut d = unpoisoned(&w.dirty);
            loop {
                if w.stopped() {
                    return;
                }
                let quiet = if w.flushing.load(Ordering::SeqCst) { d.take_all() } else { d.take_quiet(w.now_ms()) };
                if !quiet.is_empty() {
                    w.working.store(true, Ordering::SeqCst);
                    break quiet;
                }
                let wait = d.wait(w.now_ms()).map_or(Duration::from_secs(3600), Duration::from_millis);
                d = w.wake.wait_timeout(d, wait).unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        };
        unpoisoned(&w.batch).extend(batch.iter().map(|q| q.rel.clone()));
        for q in batch {
            if w.stopped() {
                break;
            }
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reconcile(ctx, w, &q)));
            if !w.stopped() {
                unpoisoned(&w.batch).retain(|rel| *rel != q.rel);
            }
        }
        w.working.store(false, Ordering::SeqCst);
    }
}

/// Makes the volume match one folder.
fn reconcile(ctx: &Ctx, w: &Writer, q: &Quiet) {
    let Some(source) = ctx.source() else { return };
    let Some(local) = list_local(ctx.api, &w.local(&q.rel)) else {
        // Still there but not readable now: looked at again later, so that
        // what it holds is not left out of the volume.
        if w.local(&q.rel).exists() && w.try_again(&q.rel) {
            unpoisoned(&w.dirty).mark(&q.rel, w.now_ms());
        } else if w.local(&q.rel).exists() {
            w.note_failed(&q.rel);
        }
        return;
    };
    // The view may have been taken down while the folder was read: what is
    // missing from it then is not the user's doing.
    if w.stopped() {
        return;
    }
    let actions = plan_for(w, q, &local);
    for a in actions {
        if w.stopped() {
            return;
        }
        run(ctx, w, &source, a);
    }
}

fn plan_for(w: &Writer, q: &Quiet, local: &[Local]) -> Vec<Action> {
    sync::plan(&q.rel, &unpoisoned(&w.map), local, &q.written(local))
}

/// Whether the failure is only an application still holding the file.
fn held(e: &crate::fs_core::FsError) -> bool {
    matches!(e, crate::fs_core::FsError::Io(io) if matches!(io.raw_os_error(), Some(SHARING_VIOLATION | LOCK_VIOLATION)))
}

fn run(ctx: &Ctx, w: &Writer, source: &MountSource, action: Action) {
    match action {
        Action::Mkdir { rel, src } => match source.make_dir(&src) {
            Ok(()) => {
                let (dir, name) = sync::split(&rel);
                unpoisoned(&w.map).add(&dir, Node { name, src: src.clone(), is_dir: true });
                convert(ctx.api, &w.local(&rel), &src);
                w.note_done(&rel);
                // What is in it was made with it.
                w.mark_dir_now(&rel);
            }
            Err(_) => w.note_failed(&rel),
        },
        Action::Upload { rel, src } => upload(ctx, w, source, &rel, &src),
        Action::Delete { rel, src, is_dir } => remove(w, source, &rel, &src, is_dir),
    }
}

fn upload(ctx: &Ctx, w: &Writer, source: &MountSource, rel: &str, src: &str) {
    let path = w.local(rel);
    if matches!(state_of(ctx.api, &path), Some((false, Kind::Placeholder { .. }))) {
        hydrate(ctx.api, &path);
    }
    match source.put(src, path.clone()) {
        Ok(()) => {
            let (dir, name) = sync::split(rel);
            unpoisoned(&w.map).add(&dir, Node { name, src: src.to_string(), is_dir: false });
            w.note_done(rel);
            match state_of(ctx.api, &path) {
                Some((false, Kind::Placeholder { .. })) => {
                    set_in_sync(ctx.api, &path);
                }
                Some((false, Kind::Plain)) => {
                    convert(ctx.api, &path, src);
                }
                _ => {}
            }
        }
        Err(e) if held(&e) && w.try_again(rel) => w.mark_event(rel),
        Err(e) => {
            crate::applog::warn(&format!("mount: '{rel}' was not written to the volume: {e}"));
            w.note_failed(rel);
        }
    }
}

fn remove(w: &Writer, source: &MountSource, rel: &str, src: &str, is_dir: bool) {
    // It came back (an application saves by deleting and creating), or the
    // whole view is gone: nothing was deleted by the user.
    if std::fs::symlink_metadata(w.local(rel)).is_ok() || !w.root.exists() {
        return;
    }
    if is_dir {
        let below = unpoisoned(&w.map).below(rel);
        for (r, n) in below {
            if w.stopped() || source.delete(&n.src, FOUND_WAIT).is_err() {
                return delete_later(w, rel);
            }
            unpoisoned(&w.map).remove(&r);
        }
    }
    if !w.stopped() && source.delete(src, FOUND_WAIT).is_ok() {
        unpoisoned(&w.map).remove(rel);
        w.note_done(rel);
    } else {
        delete_later(w, rel);
    }
}

/// The volume still holds what was deleted in the view: tried again a few
/// times, and reported when the view stops.
fn delete_later(w: &Writer, rel: &str) {
    w.note_failed(rel);
    if !w.stopped() && w.try_again(rel) {
        w.mark_event(rel);
    }
}

// ---- starting and stopping --------------------------------------------------

/// What runs while the view can write.
pub(super) struct Running {
    dir: usize,
    watcher: Option<std::thread::JoinHandle<()>>,
    syncer: std::thread::JoinHandle<()>,
}

/// Starts the folder watching and the thread that writes back.
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn start(ctx: &'static Ctx, root: &Path) -> Option<Running> {
    ctx.w.as_ref()?;
    let w = wide_path(root);
    // SAFETY: `w` is a NUL-terminated wide path; the handle is closed in `finish`.
    let dir = unsafe {
        CreateFileW(w.as_ptr(), FILE_LIST_DIRECTORY, SHARE_ALL, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, std::ptr::null_mut())
    };
    if dir == INVALID_HANDLE_VALUE {
        return None;
    }
    let dir = dir as usize;
    let watcher = std::thread::Builder::new().name("rawfs-mount-watch".into()).spawn(move || watch(ctx, dir));
    let syncer = std::thread::Builder::new().name("rawfs-mount-sync".into()).spawn(move || sync_loop(ctx));
    match (watcher, syncer) {
        (Ok(watcher), Ok(syncer)) => Some(Running { dir, watcher: Some(watcher), syncer }),
        (watcher, _) => {
            // A view that cannot write back must not look as if it did: what
            // started is ended, and the caller refuses the view.
            if let Some(w) = &ctx.w {
                w.stopping.store(true, Ordering::SeqCst);
                w.wake.notify_all();
            }
            // SAFETY: cancels the pending listing, then closes the handle once.
            unsafe { CancelIoEx(dir as HANDLE, std::ptr::null()) };
            if let Ok(h) = watcher {
                let _ = h.join();
            }
            // SAFETY: the watcher is gone; the handle is closed exactly once.
            unsafe { CloseHandle(dir as HANDLE) };
            None
        }
    }
}

/// What was left of the view's changes when it stopped.
#[derive(Debug, Default)]
pub struct Unsaved {
    /// Not written to the volume, with a copy kept at the given place.
    pub kept: Vec<(String, PathBuf)>,
    /// Not written to the volume, and no copy could be made.
    pub lost: Vec<String>,
    /// A write was still going when the view stopped waiting for it.
    pub unfinished: bool,
}

/// Joins a thread that ends by itself, waiting no longer than [`STOP_WAIT`].
/// False: it is still running and was left behind.
pub(super) fn join_within(thread: std::thread::JoinHandle<()>) -> bool {
    join_nudging(thread, || {})
}

/// [`join_within`], calling `nudge` at every turn of the wait.
fn join_nudging(thread: std::thread::JoinHandle<()>, nudge: impl Fn()) -> bool {
    let began = Instant::now();
    while !thread.is_finished() && began.elapsed() < STOP_WAIT {
        std::thread::sleep(Duration::from_millis(20));
        nudge();
    }
    let done = thread.is_finished();
    if done {
        let _ = thread.join();
    }
    done
}

/// Writes what is still pending, stops the watching, and keeps a copy of
/// whatever could not reach the volume (the folder is removed afterwards).
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(super) fn finish(ctx: &Ctx, running: Running, name: &str) -> Unsaved {
    let Some(w) = &ctx.w else { return Unsaved::default() };
    // Everything pending is looked at now, and given time to be written.
    w.flushing.store(true, Ordering::SeqCst);
    w.wake.notify_one();
    let began = Instant::now();
    loop {
        let idle = {
            let d = unpoisoned(&w.dirty);
            d.is_empty() && !w.working.load(Ordering::SeqCst)
        };
        if idle || began.elapsed() > FLUSH_MAX {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    w.stopping.store(true, Ordering::SeqCst);
    w.wake.notify_all();
    let dir = running.dir as HANDLE;
    // SAFETY: cancels the pending listing of this handle from another thread.
    unsafe { CancelIoEx(dir, std::ptr::null()) };
    // Cancelled again at every turn: the watcher may not have been waiting yet.
    let watching = running.watcher.is_some_and(|h| {
        // SAFETY: as above.
        !join_nudging(h, || unsafe {
            CancelIoEx(dir, std::ptr::null());
        })
    });
    // A watcher that did not come back keeps its handle: closing it under a
    // pending call would let the number be reused.
    if !watching {
        // SAFETY: the watcher is gone; the handle is closed exactly once.
        unsafe { CloseHandle(dir) };
    }
    // A write that takes too long is not waited for: it is reported.
    let began = Instant::now();
    while !running.syncer.is_finished() && began.elapsed() < STOP_WAIT {
        std::thread::sleep(Duration::from_millis(100));
    }
    let unfinished = !running.syncer.is_finished();
    if !unfinished {
        let _ = running.syncer.join();
    }
    // What failed, and what was still waiting when the time was up, is
    // copied out before the folder goes.
    let mut left: Vec<String> = unpoisoned(&w.failed).iter().cloned().collect();
    let pending = unpoisoned(&w.dirty).take_all();
    for q in pending {
        collect_unsaved(ctx.api, &|rel: &str| w.local(rel), &q.rel, false, &mut left);
    }
    for rel in unpoisoned(&w.batch).drain(..) {
        collect_unsaved(ctx.api, &|rel: &str| w.local(rel), &rel, false, &mut left);
    }
    Unsaved { unfinished, ..keep_copies(left, name, |rel| w.local(rel)) }
}

/// Copies what did not reach the volume to `%USERPROFILE%\RawFSManager-unsaved\<name>`;
/// `local` says where each path of the view is now.
fn keep_copies(mut left: Vec<String>, name: &str, local: impl Fn(&str) -> PathBuf) -> Unsaved {
    let mut out = Unsaved::default();
    left.sort();
    left.dedup();
    let keep = std::env::var_os("USERPROFILE")
        .map(|h| PathBuf::from(h).join("RawFSManager-unsaved").join(name));
    for rel in left {
        let from = local(&rel);
        let kept = keep.as_ref().map(|k| k.join(rel.replace('/', "\\"))).filter(|to| copy_out(&from, to));
        match kept {
            Some(to) => out.kept.push((rel, to)),
            None => out.lost.push(rel),
        }
    }
    out
}

/// What a crashed run left in the folder `root` of a view that never got to
/// write it: files that are not on the volume (new, or changed) are copied
/// out before the folder is removed.
pub(super) fn rescue(api: &Api, root: &Path, name: &str) -> Unsaved {
    let mut left = Vec::new();
    let local = |rel: &str| if rel.is_empty() { root.to_path_buf() } else { root.join(rel.replace('/', "\\")) };
    collect_unsaved(api, &local, "", true, &mut left);
    keep_copies(left, name, |rel| root.join(rel.replace('/', "\\")))
}

/// The files of a folder that the volume has not got (new, or changed), and
/// its new folders, as paths relative to the view. With `deep`, also those of
/// the folders that the volume has.
fn collect_unsaved(api: &Api, local: &dyn Fn(&str) -> PathBuf, rel: &str, deep: bool, out: &mut Vec<String>) {
    for l in list_local(api, &local(rel)).unwrap_or_default() {
        let r = if rel.is_empty() { l.name.clone() } else { format!("{rel}/{}", l.name) };
        match (l.is_dir, l.kind) {
            (false, Kind::Plain | Kind::Placeholder { in_sync: false }) | (true, Kind::Plain) => out.push(r),
            (true, Kind::Placeholder { .. }) if deep => collect_unsaved(api, local, &r, deep, out),
            _ => {}
        }
    }
}

/// Copies a file, or a folder with what is in it, out of the view.
fn copy_out(from: &Path, to: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(from) else { return false };
    if let Some(parent) = to.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    if meta.is_dir() {
        if std::fs::create_dir_all(to).is_err() {
            return false;
        }
        let Ok(rd) = std::fs::read_dir(from) else { return false };
        // Every entry is tried, so one that fails does not keep the others.
        let results: Vec<bool> = rd.flatten().map(|e| copy_out(&e.path(), &to.join(e.file_name()))).collect();
        results.into_iter().all(|ok| ok)
    } else {
        std::fs::copy(from, to).is_ok()
    }
}

/// Used by the start of the view: whether the attributes of a placeholder to
/// create are the writable kind.
pub(super) fn file_attributes(writable: bool, is_dir: bool) -> u32 {
    match (is_dir, writable) {
        (true, _) => ATTR_DIRECTORY,
        (false, true) => ATTR_NORMAL,
        (false, false) => super::ATTR_READONLY,
    }
}

/// Whether a placeholder may be given back (dehydrated): never one the user
/// has changed and that is not in the volume yet.
pub(super) fn may_dehydrate(api: &Api, path: &str) -> bool {
    !matches!(state_of(api, Path::new(path)), Some((false, Kind::Placeholder { in_sync: false })))
}
