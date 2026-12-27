//! Where a drag out of the window is let go. The drop source asks, when the
//! button is released, what is under the cursor: an Explorer folder window or
//! the desktop, on empty space, is a place the program can copy to itself,
//! with its own progress window. Anything else keeps the virtual files, which
//! the target copies.
//!
//! Every step is written to the diagnostic log and any doubt means "not
//! sure": the drag then goes on as before.
use rawfscore::sync_util::unpoisoned;
use crate::com::{com_query, com_refs};
use crate::com::{Point, Hresult, Owned as Com, S_OK, method};
use crate::dragout::dlog;
use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::null_mut;
use windows_sys::core::GUID;
use windows_sys::Win32::System::Com::{CoCreateInstance, CoTaskMemFree};
use windows_sys::Win32::UI::Shell::{SHGetFolderPathW, SHGetPathFromIDListW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetCursorPos, GetWindowRect, IsChild, IsWindowVisible,
    WindowFromPoint,
};

type Hwnd = *mut c_void;
/// The drag is over and the data is not taken.
pub const DRAGDROP_S_CANCEL: Hresult = 0x0004_0101;
/// The drag is over and the data is dropped.
const DRAGDROP_S_DROP: Hresult = 0x0004_0100;
const DRAGDROP_S_USEDEFAULTCURSORS: Hresult = 0x0004_0102;

const IID_IDROPSOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_C000_000000000046);
const CLSID_SHELLWINDOWS: GUID = GUID::from_u128(0x9BA05972_F6A8_11CF_A442_00A0C90A8F39);
const IID_ISHELLWINDOWS: GUID = GUID::from_u128(0x85CB6900_4D95_11CF_960C_0080C7F4EE85);
const IID_ISERVICEPROVIDER: GUID = GUID::from_u128(0x6D5140C1_7436_11CE_8034_00AA006009FA);
const SID_STOPLEVELBROWSER: GUID = GUID::from_u128(0x4C96BE40_915C_11CF_99D3_00AA004AE837);
const IID_ISHELLBROWSER: GUID = GUID::from_u128(0x000214E2_0000_0000_C000_000000000046);
const IID_IFOLDERVIEW: GUID = GUID::from_u128(0xCDE725B0_CCC9_4519_917E_325D72FAB4CE);
const IID_IPERSISTFOLDER2: GUID = GUID::from_u128(0x1AC3D9F0_175C_11D1_95BE_00609797EA4F);

/// A VARIANT (24 bytes on x64) holding a 32-bit integer.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Variant {
    vt: u16,
    reserved: [u16; 3],
    value: i64,
    extra: i64,
}

impl Variant {
    fn int(v: i32) -> Variant {
        Variant {
            vt: 3, // VT_I4
            value: i64::from(v),
            ..Variant::default()
        }
    }

    fn long(&self) -> i32 {
        self.value as i32
    }
}

#[link(name = "oleacc")]
unsafe extern "system" {
    fn AccessibleObjectFromPoint(
        point: Point,
        object: *mut *mut c_void,
        child: *mut Variant,
    ) -> Hresult;
}

// ---- COM helpers ----------------------------------------------------------

fn class_of(hwnd: Hwnd) -> String {
    let mut text = [0u16; 128];
    // SAFETY: the buffer length is passed.
    let n = unsafe { GetClassNameW(hwnd, text.as_mut_ptr(), 128) };
    String::from_utf16_lossy(&text[..n.max(0) as usize])
}


// ---- what is under the cursor ---------------------------------------------

/// The folder of the active tab of the Explorer window `root` that holds
/// `child` (the window under the cursor), through the shell's own list of
/// open windows.
unsafe fn explorer_folder(root: Hwnd, child: Hwnd) -> Option<String> {
    let mut raw = null_mut();
    let hr = CoCreateInstance(
        &CLSID_SHELLWINDOWS,
        null_mut(),
        4,
        &IID_ISHELLWINDOWS,
        &mut raw,
    );
    if hr < 0 {
        dlog(&format!("  ShellWindows: 0x{:08X}", hr as u32));
        return None;
    }
    let windows = Com::new(raw)?;
    let count: unsafe extern "system" fn(*mut c_void, *mut i32) -> Hresult =
        method(windows.0, 7);
    let item: unsafe extern "system" fn(*mut c_void, Variant, *mut *mut c_void) -> Hresult =
        method(windows.0, 8);
    let mut n = 0;
    if count(windows.0, &mut n) < 0 {
        return None;
    }
    let mut found: Option<String> = None;
    for i in 0..n {
        let mut dispatch = null_mut();
        if item(windows.0, Variant::int(i), &mut dispatch) < 0 {
            continue;
        }
        let Some(dispatch) = Com::new(dispatch) else {
            continue;
        };
        let Some(provider) = dispatch.query(&IID_ISERVICEPROVIDER) else {
            continue;
        };
        let service: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            *const GUID,
            *mut *mut c_void,
        ) -> Hresult = method(provider.0, 3);
        let mut browser = null_mut();
        if service(
            provider.0,
            &SID_STOPLEVELBROWSER,
            &IID_ISHELLBROWSER,
            &mut browser,
        ) < 0
        {
            continue;
        }
        let Some(browser) = Com::new(browser) else {
            continue;
        };
        let window: unsafe extern "system" fn(*mut c_void, *mut Hwnd) -> Hresult =
            method(browser.0, 3);
        let mut tab = null_mut();
        if window(browser.0, &mut tab) < 0 || tab.is_null() {
            continue;
        }
        // The window must be the one under the cursor, and the tab the one
        // that shows what is under it.
        if GetAncestor(tab, 2) != root || (tab != child && IsChild(tab, child) == 0) {
            continue;
        }
        let active_view: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult =
            method(browser.0, 15);
        let mut view = null_mut();
        if active_view(browser.0, &mut view) < 0 {
            continue;
        }
        let Some(view) = Com::new(view) else {
            continue;
        };
        let Some(folder_view) = view.query(&IID_IFOLDERVIEW) else {
            continue;
        };
        let get_folder: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> Hresult = method(folder_view.0, 5);
        let mut persist = null_mut();
        if get_folder(folder_view.0, &IID_IPERSISTFOLDER2, &mut persist) < 0 {
            continue;
        }
        let Some(persist) = Com::new(persist) else {
            continue;
        };
        let current: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult =
            method(persist.0, 5);
        let mut list = null_mut();
        if current(persist.0, &mut list) < 0 || list.is_null() {
            continue;
        }
        let mut path = [0u16; 260];
        let ok = SHGetPathFromIDListW(list.cast(), path.as_mut_ptr());
        CoTaskMemFree(list);
        if ok == 0 {
            dlog("  the folder has no path on disk");
            return None;
        }
        let here = crate::util::from_wide(&path);
        match &found {
            Some(other) if *other != here => {
                dlog("  two tabs match: not sure");
                return None;
            }
            _ => found = Some(here),
        }
    }
    found
}

/// The signed-in user's Desktop folder.
unsafe fn desktop_folder() -> Option<String> {
    let mut path = [0u16; 260];
    // CSIDL_DESKTOPDIRECTORY
    let hr = SHGetFolderPathW(null_mut(), 0x10, null_mut(), 0, path.as_mut_ptr());
    (hr >= 0).then(|| crate::util::from_wide(&path))
}

/// Whether the cursor is over an item (a file or folder icon) and not over
/// empty space of the view. When in doubt, it is over an item.
unsafe fn over_item(at: Point) -> bool {
    let mut object = null_mut();
    let mut child = Variant::default();
    let hr = AccessibleObjectFromPoint(at, &mut object, &mut child);
    let Some(object) = Com::new(object).filter(|_| hr >= 0) else {
        dlog(&format!("  accessibility: 0x{:08X}", hr as u32));
        return true;
    };
    // IAccessible::get_accRole is the 14th entry.
    let role: unsafe extern "system" fn(*mut c_void, Variant, *mut Variant) -> Hresult =
        method(object.0, 13);
    let mut found = Variant::default();
    let hr = role(object.0, child, &mut found);
    if hr < 0 {
        dlog(&format!("  accessibility role: 0x{:08X}", hr as u32));
        return true;
    }
    let (id, kind) = (child.long(), found.long());
    dlog(&format!("  under the cursor: role {kind}, child {id}"));
    // window, client, pane and list, as the object itself.
    !(id == 0 && matches!(kind, 9 | 10 | 16 | 33))
}

/// Where a drag let go right now is taken by the program itself.
enum Choice {
    /// Copied into this folder of the host (Explorer or the desktop).
    Folder(String),
    /// Handed to another instance of the program: its process and the
    /// screen point.
    Peer(u32, i32, i32),
}

/// The window that is really under `at`: during the drag the drag image
/// window (`SysDragImage`) may be what `WindowFromPoint` finds, so the
/// top-level windows are looked through, top to bottom, without it.
unsafe fn window_at(at: Point) -> Hwnd {
    let under = WindowFromPoint(at);
    if !under.is_null() && !class_of(GetAncestor(under, 2)).starts_with("SysDragImage") {
        return under;
    }
    struct Search {
        at: Point,
        found: Hwnd,
    }
    unsafe extern "system" fn visit(hwnd: Hwnd, lparam: isize) -> i32 {
        let search = &mut *(lparam as *mut Search);
        if IsWindowVisible(hwnd) == 0 || class_of(hwnd).starts_with("SysDragImage") {
            return 1;
        }
        let mut r = [0i32; 4];
        GetWindowRect(hwnd, r.as_mut_ptr().cast());
        let inside = search.at.x >= r[0]
            && search.at.x < r[2]
            && search.at.y >= r[1]
            && search.at.y < r[3];
        if inside {
            search.found = hwnd;
            return 0;
        }
        1
    }
    let mut search = Search {
        at,
        found: null_mut(),
    };
    EnumWindows(Some(visit), (&mut search as *mut Search) as isize);
    search.found
}

/// The window of another instance of the program that is at `at`.
unsafe fn peer_at(at: Point) -> Option<u32> {
    let under = window_at(at);
    if under.is_null() {
        return None;
    }
    let root = GetAncestor(under, windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT);
    if class_of(root) != "RawFSManagerMain" {
        return None;
    }
    let pid = crate::peer::pid_of(root);
    (!crate::peer::is_me(pid)).then_some(pid)
}

/// The host folder a drag let go right now would be copied into by the
/// program, or the instance it would be handed to, if the place is certain.
fn direct_target() -> Option<Choice> {
    // SAFETY: plain Win32 and COM calls on a thread that entered COM.
    unsafe {
        let mut at = Point::default();
        if GetCursorPos(&mut at) == 0 {
            return None;
        }
        let under = WindowFromPoint(at);
        if under.is_null() {
            return None;
        }
        let root = GetAncestor(under, windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT);
        let (root_class, under_class) = (class_of(root), class_of(under));
        dlog(&format!("released: window {root_class} / {under_class}"));
        if root_class == "RawFSManagerMain" {
            // Another instance takes it through its pipe; this one, nothing.
            let pid = peer_at(at)?;
            dlog("  window of another instance: handed over through its pipe");
            return Some(Choice::Peer(pid, at.x, at.y));
        }
        let view = matches!(
            under_class.as_str(),
            "DirectUIHWND" | "SysListView32" | "SHELLDLL_DefView"
        );
        if !view {
            return None;
        }
        let folder = match root_class.as_str() {
            "CabinetWClass" => explorer_folder(root, under),
            "Progman" | "WorkerW" => desktop_folder(),
            _ => None,
        }?;
        if over_item(at) {
            dlog("  over an item: Explorer decides");
            return None;
        }
        if !std::path::Path::new(&folder).is_dir() {
            dlog("  not a folder on disk");
            return None;
        }
        dlog("  copy by the program into the folder");
        Some(Choice::Folder(folder))
    }
}

/// Longest wait for Explorer to say what is under the cursor.
const TARGET_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// `direct_target` on a thread of its own: it calls into Explorer, and a call
/// into a process that hangs never returns. Without an answer in time the
/// drop is left to whoever is under the cursor.
fn direct_target_in_time() -> Option<Choice> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MSG, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, QS_SENDMESSAGE,
    };
    // A question that was never answered still holds its thread: no other is
    // asked while it does, so threads do not pile up.
    static UNANSWERED: std::sync::Mutex<Option<std::thread::JoinHandle<Option<Choice>>>> = std::sync::Mutex::new(None);
    if unpoisoned(&UNANSWERED).as_ref().is_some_and(|t| !t.is_finished()) {
        return None;
    }
    let asking = std::thread::Builder::new()
        .name("rawfs-drop-target".into())
        .spawn(|| {
            let _apartment = crate::shell::Apartment::enter();
            direct_target()
        })
        .ok()?;
    let handle = asking.as_raw_handle() as HANDLE;
    let began = std::time::Instant::now();
    loop {
        let left = TARGET_WAIT.saturating_sub(began.elapsed()).as_millis() as u32;
        // The questions reach this thread's own windows too: messages sent
        // to them are answered while waiting.
        // SAFETY: one handle that lives in `asking`; an empty message to fill.
        let woke = unsafe { MsgWaitForMultipleObjects(1, &handle, 0, left, QS_SENDMESSAGE) };
        if woke == WAIT_OBJECT_0 {
            return asking.join().ok().flatten();
        }
        if woke != WAIT_OBJECT_0 + 1 || left == 0 {
            dlog("  no answer in time about the place under the cursor");
            *unpoisoned(&UNANSWERED) = Some(asking);
            return None;
        }
        // SAFETY: looking at the queue runs the pending sent messages.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
        }
    }
}

// ---- the drop source --------------------------------------------------------

#[repr(C)]
struct SourceVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    query_continue: unsafe extern "system" fn(*mut c_void, i32, u32) -> Hresult,
    feedback: unsafe extern "system" fn(*mut c_void, u32) -> Hresult,
}

#[repr(C)]
struct Source {
    vtbl: *const SourceVtbl,
    refs: Cell<u32>,
}

static SOURCE_VTBL: SourceVtbl = SourceVtbl {
    query,
    add_ref,
    release,
    query_continue,
    feedback,
};

/// What this part of the program shares between its threads.
struct Global {
    /// What `query_continue` decided: the folder to copy into.
    chosen: std::sync::Mutex<Option<String>>,
    /// Or the instance to hand the drag to: its process and the screen point.
    peer: std::sync::Mutex<Option<(u32, i32, i32)>>,
    /// Whether the program copies by itself (off only for the nested drag).
    enabled: std::sync::atomic::AtomicBool,
    /// The class of the window the feedback last saw under the cursor (a line in
    /// the log when it changes, to see what the drag passes over).
    seen: std::sync::Mutex<String>,
}

static GLOBAL: Global = Global {
    chosen: std::sync::Mutex::new(None),
    peer: std::sync::Mutex::new(None),
    enabled: std::sync::atomic::AtomicBool::new(true),
    seen: std::sync::Mutex::new(String::new()),
};
/// A new drop source (one reference, the caller's). With `direct` the
/// program copies to Explorer folders and the desktop by itself.
pub fn new_source(direct: bool) -> *mut c_void {
    GLOBAL.enabled.store(direct, std::sync::atomic::Ordering::Relaxed);
    *unpoisoned(&GLOBAL.chosen) = None;
    *unpoisoned(&GLOBAL.peer) = None;
    Box::into_raw(Box::new(Source {
        vtbl: &SOURCE_VTBL,
        refs: Cell::new(1),
    }))
    .cast()
}

/// The folder chosen when the button was released, once.
pub fn take_chosen() -> Option<String> {
    unpoisoned(&GLOBAL.chosen).take()
}

/// The instance chosen when the button was released, once: its process and
/// the screen point.
pub fn take_peer() -> Option<(u32, i32, i32)> {
    unpoisoned(&GLOBAL.peer).take()
}

/// Releases a source made by `new_source`.
///
/// # Safety
/// `source` came from `new_source` and is not used afterwards.
pub unsafe fn release_source(source: *mut c_void) {
    release(source);
}

com_query!(query, add_ref, IID_IDROPSOURCE);
com_refs!(Source, add_ref, release);

unsafe extern "system" fn query_continue(_: *mut c_void, escape: i32, keys: u32) -> Hresult {
    std::panic::catch_unwind(|| {
        if escape != 0 {
            dlog("Esc pressed: drag cancelled");
            return DRAGDROP_S_CANCEL;
        }
        // MK_LBUTTON: still held.
        if keys & 1 != 0 {
            return S_OK;
        }
        if !GLOBAL.enabled.load(std::sync::atomic::Ordering::Relaxed) {
            dlog("released; copying by the program is off");
            return DRAGDROP_S_DROP;
        }
        match direct_target_in_time() {
            Some(Choice::Folder(folder)) => {
                *unpoisoned(&GLOBAL.chosen) = Some(folder);
                DRAGDROP_S_CANCEL
            }
            Some(Choice::Peer(pid, x, y)) => {
                *unpoisoned(&GLOBAL.peer) = Some((pid, x, y));
                DRAGDROP_S_CANCEL
            }
            None => DRAGDROP_S_DROP,
        }
    })
    .unwrap_or(DRAGDROP_S_DROP)
}

unsafe extern "system" fn feedback(_: *mut c_void, _: u32) -> Hresult {
    // The cursor is the one of the drag and drop: over a window of another
    // instance too, since that window is a drop target itself and answers
    // "copy" (the cursor with the plus); this only logs what the drag passes.
    if GLOBAL.enabled.load(std::sync::atomic::Ordering::Relaxed) {
        let mut at = Point::default();
        if GetCursorPos(&mut at) != 0 {
            let under = window_at(at);
            let class = if under.is_null() {
                String::new()
            } else {
                class_of(GetAncestor(under, 2))
            };
            let mut seen = unpoisoned(&GLOBAL.seen);
            if *seen != class {
                dlog(&format!("over: {class}"));
                *seen = class;
            }
        }
    }
    DRAGDROP_S_USEDEFAULTCURSORS
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::com::E_NOINTERFACE;

    #[test]
    fn the_source_answers_the_keys() {
        // SAFETY: calls through the vtable of an object made here.
        unsafe {
            let source = new_source(false);
            let table = &*(*source.cast::<Source>()).vtbl;
            // Escape cancels, a held button goes on, a released one drops
            // (the program's own copy is off here).
            assert_eq!((table.query_continue)(source, 1, 1), DRAGDROP_S_CANCEL);
            assert_eq!((table.query_continue)(source, 0, 1), S_OK);
            assert_eq!((table.query_continue)(source, 0, 0), DRAGDROP_S_DROP);
            assert_eq!(take_chosen(), None);
            assert_eq!((table.feedback)(source, 1), DRAGDROP_S_USEDEFAULTCURSORS);
            // It answers for IDropSource and for nothing it does not know.
            let mut out = null_mut();
            assert_eq!((table.query)(source, &IID_IDROPSOURCE, &mut out), S_OK);
            assert_eq!(out, source);
            (table.release)(out);
            assert_eq!(
                (table.query)(source, &IID_ISHELLBROWSER, &mut out),
                E_NOINTERFACE
            );
            release_source(source);
        }
    }
}
