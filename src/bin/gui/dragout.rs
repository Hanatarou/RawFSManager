//! Dragging entries out of the window. Nothing is copied beforehand: the
//! shell receives "virtual files" (see `vfiles`) and reads them from the
//! volume only after the drop, showing its own progress.
//!
//! Let go over an Explorer folder or the desktop, the drag is cancelled and
//! the program copies by itself (`dragtarget`), with its own progress window;
//! over a window of another instance of the program the entries go through
//! its pipe (`peer`);
//! over anything else the target copies the virtual files, and the progress
//! window follows what it reads. Both steps go to the program log (the
//! `log` folder beside the program), on lines that start with `drag:`.
//!
//! The data object lives on a thread of its own (a single-threaded
//! apartment), so listing and reading the volume never run on the window's
//! thread; the drag loop works with a proxy of it.
use crate::running::{self, Op};
use rawfscore::sync_util::unpoisoned;
use crate::appwin;
use crate::com::{IID_IDATAOBJECT, release};
use crate::dragtarget;
use crate::progress;
use crate::vfiles;
use core::ffi::c_void;
use core::ptr::null_mut;
use rawfscore::LogKind;
use rawfscore::app::{DragItem, DragSource, Progress};
use rawfscore::fs_core::human_bytes;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Com::Marshal::{CoMarshalInterThreadInterfaceInStream, CoReleaseMarshalData};
use windows_sys::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    PostQuitMessage, TranslateMessage,
};

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHDoDragDrop(
        hwnd: HWND,
        data: *mut c_void,
        source: *mut c_void,
        effects: u32,
        effect: *mut u32,
    ) -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn OleInitialize(reserved: *mut c_void) -> i32;
    fn OleUninitialize();
}

/// Starts OLE on the interface thread (drags out and drops in). The program
/// runs at the user's normal level, like Explorer, so COM's default security
/// lets Explorer call into the data object.
pub fn allow_explorer() {
    // SAFETY: once, on the thread of the windows.
    let ole = unsafe { OleInitialize(null_mut()) };
    dlog(&format!("OLE started: 0x{:08X}", ole as u32));
}

/// What this part of the program shares between its threads.
struct Global {
    /// Progress of the drag in course, shown in the progress window while the
    /// target copies.
    mirror: Mutex<Option<Arc<Progress>>>,
    /// The listing started when the dragged entries were clicked.
    ahead: Mutex<Option<Ahead>>,
}

static GLOBAL: Global = Global {
    mirror: Mutex::new(None),
    ahead: Mutex::new(None),
};

/// True while this program itself is dragging entries out of its window.
pub fn dragging() -> bool {
    running::on(Op::Drag)
}

/// True while the volume is being read for a drag: it must not change.
pub fn copying() -> bool {
    running::on(Op::Drag) || running::on(Op::Copy)
}

/// Says in the status bar why a command did nothing.
pub fn explain_busy() {
    appwin::with_app(|app| app.status = app.ui.lang.tr("ui.drag_busy"));
    appwin::status_refresh();
}

/// Has the window redraw what depends on the log or on `copying`.
fn changed() {
    // SAFETY: a message to our own main window.
    unsafe { PostMessageW(appwin::main_hwnd(), appwin::WM_DRAG_STATE, 0, 0) };
}

// ---- diagnostic log ---------------------------------------------------------

/// One line of the program's log about the drag. It never carries a name or
/// a path: only steps, counts, sizes and codes.
pub fn dlog(text: &str) {
    rawfscore::applog::info(&format!("drag: {}", text.trim_start()));
}

// ---- the progress window of a drag ------------------------------------------

/// Called by the window on `WM_DRAG_STATE`: the progress window opens when
/// the target starts copying and closes when it is done.
pub fn sync_progress() {
    let copying = running::on(Op::Copy);
    if copying && !progress::active() {
        let shared = unpoisoned(&GLOBAL.mirror).clone();
        if let Some(p) = shared {
            dlog("progress window armed");
            progress::begin_shared(progress::Kind::DragOut, p);
        }
    } else if !copying && progress::active_is(progress::Kind::DragOut) {
        let shared = unpoisoned(&GLOBAL.mirror).take();
        progress::end();
        if let Some(p) = shared {
            let (files, bytes) = (p.files_done.load(Relaxed), p.done.load(Relaxed));
            let cancelled = p.cancelled();
            dlog(&format!(
                "copy by the target over: {files} files, {bytes} bytes, cancelled={cancelled}"
            ));
            appwin::with_app(|app| {
                if cancelled {
                    let line = app.ui.lang.tr("ui.log_drag_cancel");
                    app.push_log(LogKind::Info, line);
                } else {
                    let size = human_bytes(bytes);
                    let line = app.say("ui.log_drag_ok", &[&files, &size]);
                    app.push_log(LogKind::Ok, line);
                }
            });
        }
    }
}

/// The listing of the dragged entries, made on a thread of its own from the
/// start of the drag.
type Listing = std::sync::mpsc::Receiver<Result<(Vec<DragItem>, usize), String>>;

struct Volume {
    source: DragSource,
    /// Taken by the first `list`.
    pre: Option<Listing>,
    /// One line in the log per drag is enough for read failures.
    reported: bool,
    progress: Arc<Progress>,
    /// Files whose last byte was read.
    finished: HashSet<String>,
    announced: bool,
    started: bool,
}

impl Drop for Volume {
    /// The last reference is gone: the thread that serves it may end.
    fn drop(&mut self) {
        // SAFETY: ends the message loop of the current (serving) thread.
        unsafe { PostQuitMessage(0) };
    }
}

impl Volume {
    fn failed(&mut self, what: &str, why: &str) {
        if !std::mem::replace(&mut self.reported, true) {
            dlog("a read for the target failed");
            appwin::with_app(|app| {
                let why = app.ui.lang.shown(why);
                app.status = app.say("ui.drag_read", &[&what, &why]);
                let line = app.status.clone();
                app.push_log(LogKind::Err, line);
            });
            changed();
        }
    }
}

impl vfiles::Host for Volume {
    fn list(&mut self) -> Option<Vec<DragItem>> {
        dlog("the target asks for the list");
        let found = match self.pre.take() {
            Some(rx) => rx
                .recv()
                .unwrap_or_else(|_| Err("the listing was interrupted".into())),
            None => self.source.list().map_err(|e| e.to_string()),
        };
        match found {
            Ok((items, skipped)) => {
                let files = items.iter().filter(|i| !i.is_dir).count() as u64;
                let bytes: u64 = items.iter().fold(0, |a, i| a.saturating_add(i.size));
                self.progress.files_total.store(files, Relaxed);
                self.progress.total.store(bytes, Relaxed);
                dlog(&format!(
                    "listed {} entries ({files} files, {bytes} bytes), {skipped} skipped",
                    items.len()
                ));
                if skipped > 0 {
                    appwin::with_app(|app| {
                        let line = app.say("ui.drag_skipped", &[&skipped]);
                        app.push_log(LogKind::Info, line);
                    });
                    changed();
                }
                Some(items)
            }
            Err(e) => {
                self.failed("/", &e);
                None
            }
        }
    }

    fn read(&mut self, item: &DragItem, offset: u64, buf: &mut [u8]) -> Option<usize> {
        if self.progress.cancelled() {
            if !std::mem::replace(&mut self.announced, true) {
                dlog("read refused: cancelled in the progress window");
            }
            return None;
        }
        if !std::mem::replace(&mut self.started, true) {
            dlog("first read");
        }
        self.progress.set_current(&item.src);
        match self.source.read(&item.src, offset, buf) {
            Ok(n) => {
                self.progress.done.fetch_add(n as u64, Relaxed);
                if offset.saturating_add(n as u64) >= item.size && self.finished.insert(item.src.clone()) {
                    self.progress.files_done.fetch_add(1, Relaxed);
                }
                Some(n)
            }
            Err(e) => {
                self.failed(&item.src, &e.to_string());
                None
            }
        }
    }

    fn copying(&mut self, on: bool) {
        if on {
            running::begin(Op::Copy);
        } else {
            // A second "off" must not wrap the counter to the top.
            running::end(Op::Copy);
        }
        dlog(&format!("the target copies: {on}"));
        changed();
    }

    fn note(&mut self, text: &str) {
        dlog(text);
    }

    fn cancelled(&self) -> bool {
        self.progress.cancelled()
    }
}

/// Starts the thread that owns the data object; returns its proxy for the
/// calling thread.
fn serve(source: DragSource, pre: Listing, progress: Arc<Progress>) -> Option<*mut c_void> {
    let (send, receive) = std::sync::mpsc::channel::<usize>();
    std::thread::Builder::new()
        .name("drag".into())
        .spawn(move || {
            // SAFETY: COM used as documented; the loop ends when the object
            // is gone (`Volume::drop`).
            unsafe {
                OleInitialize(null_mut());
                let data = vfiles::data_object(Box::new(Volume {
                    source,
                    pre: Some(pre),
                    reported: false,
                    progress,
                    finished: HashSet::new(),
                    announced: false,
                    started: false,
                }));
                let mut carrier: *mut c_void = null_mut();
                let marshaled = CoMarshalInterThreadInterfaceInStream(
                    &IID_IDATAOBJECT,
                    data,
                    &mut carrier as *mut _ as _,
                );
                // On success the marshaled form holds the object alive.
                release(data);
                if marshaled >= 0 {
                    if send.send(carrier as usize).is_ok() {
                        let mut msg: MSG = core::mem::zeroed();
                        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    } else {
                        // nobody will unmarshal it: what it holds is let go
                        CoReleaseMarshalData(carrier);
                        release(carrier);
                    }
                }
                OleUninitialize();
            }
        })
        .ok()?;
    let carrier = receive.recv().ok()?;
    let mut proxy: *mut c_void = null_mut();
    // SAFETY: the stream made by the serving thread, consumed once.
    let found =
        unsafe { CoGetInterfaceAndReleaseStream(carrier as _, &IID_IDATAOBJECT, &mut proxy) };
    (found >= 0 && !proxy.is_null()).then_some(proxy)
}

/// What a listing made ahead of time is for: the folder shown, the names and
/// the state of the volume.
type ListKey = (String, Vec<String>, u64);

struct Ahead {
    key: ListKey,
    rx: Listing,
}

fn list_key(app: &rawfscore::App, names: &[String]) -> ListKey {
    let mut sorted = names.to_vec();
    sorted.sort();
    (app.current_path(), sorted, crate::dirstat::generation())
}

/// Lists what a drag of `source` would offer on a thread of its own.
fn list_in_background(source: DragSource, lazy_flag: bool) -> Listing {
    /// Puts `LISTING` down when the listing ends, also if it panics.
    struct Running(bool);
    impl Drop for Running {
        fn drop(&mut self) {
            if self.0 {
                running::set(Op::List, false);
            }
        }
    }
    let (done, rx) = std::sync::mpsc::channel();
    if lazy_flag {
        running::set(Op::List, true);
    }
    if !crate::util::spawn(move || {
        let _running = Running(lazy_flag);
        let mut source = source;
        let began = Instant::now();
        let found = source.list().map_err(|e| e.to_string());
        dlog(&format!(
            "listing ready after {} ms",
            began.elapsed().as_millis()
        ));
        let _ = done.send(found);
    })
        && lazy_flag {
            running::set(Op::List, false);
        }
    rx
}

/// Called when entries of the list are clicked: if any of them is a folder,
/// its listing starts now, so a drag that follows finds it ready.
pub fn prelist(names: &[String]) {
    if names.is_empty() || running::on(Op::List) || copying() || appwin::is_working() {
        return;
    }
    let Some((source, key)) = appwin::with_app(|app| {
        if !app
            .view.entries
            .iter()
            .any(|e| e.is_dir && names.contains(&e.name))
        {
            return None;
        }
        Some((app.drag_source(names)?, list_key(app, names)))
    }) else {
        return;
    };
    dlog("listing ahead of the drag");
    let rx = list_in_background(source, true);
    *unpoisoned(&GLOBAL.ahead) = Some(Ahead { key, rx });
}

/// A window of no size, never shown: the owner of the drag for the shell, so
/// that what it shows later does not belong to the main window.
fn owner_window(fallback: HWND) -> HWND {
    static OWNER: AtomicUsize = AtomicUsize::new(0);
    let known = OWNER.load(Relaxed);
    if known != 0 {
        return known as HWND;
    }
    let class = crate::util::w("RawFSManagerDragOwner");
    // SAFETY: a class of our own and a window that is never shown.
    let made = unsafe {
        crate::shell::ensure_class("RawFSManagerDragOwner", Some(DefWindowProcW));
        CreateWindowExW(
            windows_sys::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            windows_sys::Win32::UI::WindowsAndMessaging::WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    if made.is_null() {
        dlog("owner window not created: using the main window");
        return fallback;
    }
    OWNER.store(made as usize, Relaxed);
    made
}

/// Drags the named entries of the folder on screen. Call without the
/// application state lock, with the left button down.
pub fn start(hwnd: HWND, names: &[String]) {
    if names.is_empty() || appwin::is_busy() {
        return;
    }
    if copying() {
        explain_busy();
        return;
    }
    if appwin::refuse_busy() {
        return;
    }
    let Some((source, lister, key)) = appwin::with_app(|app| {
        // Two sources of the same entries: one to carry, one for the lister
        // thread (a handle is used by one of them at a time).
        let (source, lister) = (app.drag_source(names)?, app.drag_source(names)?);
        Some((source, lister, list_key(app, names)))
    }) else {
        return;
    };
    // Listing a big folder takes seconds. The one started by the click is
    // used when it is for the same entries and the volume did not change;
    // otherwise a new one starts now, on its own handle.
    let ahead = unpoisoned(&GLOBAL.ahead).take();
    let pre = match ahead {
        Some(a) if a.key == key => {
            dlog("using the listing made when the entries were clicked");
            a.rx
        }
        _ => list_in_background(lister, false),
    };
    dlog(&format!("drag of {} entries starts", names.len()));
    let shared = Arc::new(Progress::default());
    *unpoisoned(&GLOBAL.mirror) = Some(shared.clone());
    // Paired with the end of the drag, on every way out.
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: the same thread initialized it.
                unsafe { OleUninitialize() };
            }
        }
    }
    // SAFETY: this thread's apartment, also set up by `allow_explorer`.
    let _apartment = Apartment(unsafe { OleInitialize(null_mut()) } >= 0);
    let Some(data) = serve(source, pre, shared) else {
        *unpoisoned(&GLOBAL.mirror) = None;
        dlog("the data object could not be made");
        return;
    };
    let source = dragtarget::new_source(true);
    // SAFETY: the proxy holds one reference of ours, released after the
    // drag; the target keeps its own while it copies.
    let result = unsafe {
        ReleaseCapture();
        running::set(Op::Drag, true);
        let mut effect = 0u32;
        // DROPEFFECT_COPY.
        let result = SHDoDragDrop(owner_window(hwnd), data, source, 1, &mut effect);
        running::set(Op::Drag, false);
        dlog("releasing the data object");
        release(data);
        dlog("data object released");
        dragtarget::release_source(source);
        dlog(&format!(
            "SHDoDragDrop returned 0x{:08X}, effect {effect}",
            result as u32
        ));
        result
    };
    changed();
    // Let go over a window of another instance: its pipe takes the entries.
    if let Some((pid, x, y)) = dragtarget::take_peer() {
        *unpoisoned(&GLOBAL.mirror) = None;
        if result == dragtarget::DRAGDROP_S_CANCEL {
            crate::peer::hand_over(names, pid, x, y);
        }
        return;
    }
    // Let go over a folder of Explorer or the desktop: nothing was handed to
    // the shell, the program copies.
    if let Some(folder) = dragtarget::take_chosen() {
        *unpoisoned(&GLOBAL.mirror) = None;
        if result == dragtarget::DRAGDROP_S_CANCEL {
            dlog("copying by the program into the folder chosen");
            appwin::copy_into(names, &folder);
        }
        return;
    }
    // Cancelled: no target will read, so nothing is left to show.
    if result == dragtarget::DRAGDROP_S_CANCEL && !running::on(Op::Copy) {
        *unpoisoned(&GLOBAL.mirror) = None;
    }
}
