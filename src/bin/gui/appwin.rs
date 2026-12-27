//! The main window: header, one body (start page, file list with optional
//! preview and log, or a settings/help page) and the status bar. It runs the
//! background worker and the extraction thread and answers the commands.
use crate::running::{self, Op};
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use rawfscore::sync_util::unpoisoned;
use crate::dialogs;
use crate::logcard;
use crate::menu::{self, Item};
use crate::pagescard;
use crate::permdialog;
use crate::previewcard;
use crate::progress;
use crate::shell;
use crate::start;
use crate::theme::{self, Pal};
use crate::topbar;
use crate::util::{lo, w};
use core::ptr::null_mut;
use rawfscore::app::{Step, Target, TaskOp};
use rawfscore::fs_engine::DatasetKind;
use rawfscore::fs_ext4::mmp::Heartbeat;
use rawfscore::{APP_NAME, APP_VERSION, App, LogKind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetActiveWindow, GetFocus, IsWindowEnabled, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[path = "appwin_jobs.rs"]
mod jobs;
#[path = "appwin_reads.rs"]
mod reads;
#[path = "appwin_volumes.rs"]
mod volumes;
#[path = "appwin_extract.rs"]
mod extract;
#[path = "appwin_drops.rs"]
mod drops;
#[path = "appwin_commands.rs"]
mod commands;
#[path = "appwin_menus.rs"]
mod menus;
#[path = "appwin_messages.rs"]
mod messages;
pub use jobs::*;
pub use reads::*;
pub use volumes::*;
pub use extract::*;
pub use drops::*;
pub use commands::*;
pub use menus::*;
use messages::*;

/// Timer that keeps the hold on a volume with mmp while the program is idle.
const KEEP_TIMER: usize = 0x4D4D;
/// Timer that looks for saved files of the editing sessions.
const EDIT_TIMER: usize = 0x4D4E;
/// A working copy is extracted and can be opened.
const WM_EDIT_OPEN: u32 = WM_APP + 60;
/// What this part of the program shares between its threads.
struct Global {
    /// Working copies waiting to be opened by the window thread.
    edit_open: Mutex<Vec<String>>,
    /// How the last disk image ended: (shape, text) for the message box.
    image_result: Mutex<Option<(crate::draw::Shape, String)>>,
    // The application state, shared with the worker thread.
    app: OnceLock<Mutex<App>>,
    /// Why the last typed key was not taken, for the next question.
    key_error: Mutex<Option<String>>,
    /// The main window handle.
    main: AtomicUsize,
    dialog_cache: Mutex<Vec<(&'static str, String)>>,
    /// The current page index into PAGES.
    cur_page: AtomicUsize,
}

static GLOBAL: Global = Global {
    edit_open: Mutex::new(Vec::new()),
    image_result: Mutex::new(None),
    app: OnceLock::new(),
    key_error: Mutex::new(None),
    main: AtomicUsize::new(0),
    dialog_cache: Mutex::new(Vec::new()),
    cur_page: AtomicUsize::new(HOME_PAGE),
};

pub const WM_JOB_DONE: u32 = WM_APP + 1;
pub const WM_EXTRACT_DONE: u32 = WM_APP + 2;
/// A disk image copy is over (its summary waits in `GLOBAL.image_result`).
const WM_IMAGE_DONE: u32 = WM_APP + 62;
/// A folder count is ready.
pub const WM_DIRSTAT: u32 = WM_APP + 3;
/// A `Task` of the worker is over.
const WM_TASK_DONE: u32 = WM_APP + 4;
/// The worker needs the user's answer to a name conflict (`lparam` is a
/// `Box<(Conflict, Sender<Reply>)>`).
const WM_ASK_CONFLICT: u32 = WM_APP + 6;
/// The volume that was just opened has locked parts: ask for their keys.
const WM_ASK_KEYS: u32 = WM_APP + 7;
/// An XFS volume with a realtime section: asks for the device.
const WM_ASK_RT: u32 = WM_APP + 31;
/// Writing waits for lost space to be recovered: ask.
const WM_ASK_RECOVER: u32 = WM_APP + 32;
/// An image's parent disk is outside its folder; `lp` points to both paths.
const WM_ASK_PARENT: u32 = WM_APP + 33;
/// A drag started or finished copying, or logged something.
pub const WM_DRAG_STATE: u32 = WM_APP + 5;
/// Another instance of the program is handing a drag over (`peer`): what it
/// carries waits in the pipe, the window decides here.
pub const WM_HANDOFF: u32 = WM_APP + 80;
/// The other instance accepted what this one hands over: the progress window
/// of the transfer opens.
pub const WM_HANDOFF_SENDING: u32 = WM_APP + 81;
/// A worker needs the elevated helper: the window explains why and asks
/// Windows for Administrator rights (answer 1 when the helper was started).
pub const WM_HELPER_START: u32 = WM_APP + 82;
/// Something was dropped on a window of the program (`dropin`): the drop
/// itself has returned, what it carried is handled here.
pub const WM_DROP_IN: u32 = WM_APP + 83;
/// The search made progress or ended (`searchbar`).
pub const WM_SEARCH: u32 = WM_APP + 84;
/// The search was cleared: the views are laid out again.
pub const WM_SEARCH_LAYOUT: u32 = WM_APP + 85;
/// A change made in the Explorer view reached the volume: the views are
/// refreshed.
pub const WM_MOUNT_DONE: u32 = WM_APP + 86;

/// Child window ids.
const ID_TOP: i32 = 100;
const ID_START: i32 = 101;
const ID_FILES: i32 = 103;
const ID_PREVIEW: i32 = 104;
const ID_LOG: i32 = 105;
const ID_STATUS: i32 = 106;
const ID_PAGES: i32 = 107;
const ID_RESULTS: i32 = 108;

/// Commands (menu picks, accelerators, painted buttons).
pub const CMD_OPEN_IMAGE: u16 = 1001;
pub const CMD_REFRESH_DISKS: u16 = 1002;
pub const CMD_REOPEN: u16 = 1003;
pub const CMD_VERIFY: u16 = 1004;
pub const CMD_EXTRACT: u16 = 1010;
pub const CMD_IMPORT: u16 = 1011;
pub const CMD_NEWFOLDER: u16 = 1012;
pub const CMD_DELETE: u16 = 1013;
pub const CMD_EXIT: u16 = 1014;
pub const CMD_CLOSE_VOLUME: u16 = 1022;
pub const CMD_ELEVATE: u16 = 1023;
pub const CMD_TOGGLE_LOG: u16 = 1025;
pub const CMD_TOGGLE_PREVIEW: u16 = 1026;
pub const CMD_TOGGLE_WRITE: u16 = 1027;
pub const CMD_TOGGLE_DIRTY: u16 = 1028;
pub const CMD_THEME_SYSTEM: u16 = 1030;
pub const CMD_THEME_LIGHT: u16 = 1031;
pub const CMD_THEME_DARK: u16 = 1032;
pub const CMD_BACK: u16 = 1033;
pub const CMD_OPEN_PATH: u16 = 1034;
pub const CMD_RENAME: u16 = 1035;
pub const CMD_OPEN_LOGS: u16 = 1036;
pub const CMD_PROPERTIES: u16 = 1037;
pub const CMD_EDIT: u16 = 1090;
pub const CMD_HELP: u16 = 1038;
pub const CMD_VOLUME_INFO: u16 = 1039;
/// Create a disk image of a volume, a disk or a file.
pub const CMD_CREATE_IMAGE: u16 = 1040;
pub const CMD_RECOVER: u16 = 1120;
pub const CMD_MOUNT: u16 = 1121;
/// The window of the volumes shown in Explorer.
pub const CMD_MOUNT_WINDOW: u16 = 1130;

/// Title keys of the pages; pagescard draws every index but the first.
pub const PAGES: [&str; 3] = ["page.explorer", "page.help", "page.about"];

/// The Help page and the About page.
pub const HELP_PAGE: usize = 1;
pub const ABOUT_PAGE: usize = 2;

/// The page that opens with the program.
pub const HOME_PAGE: usize = 0;

pub fn main_hwnd() -> HWND {
    GLOBAL.main.load(Relaxed) as HWND
}

/// The window a dialog belongs to: the one in front when it is one of this
/// program's, else the main window.
pub fn dialog_owner() -> HWND {
    // SAFETY: no arguments.
    let front = unsafe { GetForegroundWindow() };
    if !front.is_null() && crate::peer::is_me(crate::peer::pid_of(front)) { front } else { main_hwnd() }
}

/// Writes the settings; a failure is told in the log (the next change tries
/// again), not to the user: nothing they asked for depends on it.
fn save_settings(settings: &rawfscore::settings::Settings) {
    if let Err(e) = settings.save() {
        rawfscore::applog::warn(&format!("settings not saved: {e}"));
    }
}

/// Whether no thread holds the app.
pub fn app_free() -> bool {
    GLOBAL.app.get().is_none_or(|m| !matches!(m.try_lock(), Err(std::sync::TryLockError::WouldBlock)))
}

/// Runs `f` with the application state locked. The worker holds it only for
/// short steps: what takes long (opening, reading the disks, the operations)
/// runs with the state taken out, so the window never waits for it.
pub fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    let m = GLOBAL.app.get().expect("app not started");
    let mut g = unpoisoned(m);
    f(&mut g)
}

/// The texts of the dialogs that may be shown while another thread holds the app (the question about
/// the elevated helper, asked in the middle of an operation): a lookup that waited for the app would
/// wait for that thread, which waits for the dialog.
const DIALOG_TEXTS: [&str; 6] =
    ["ui.helper_ask", "ui.helper_denied", "ui.helper_failed", "ui.ok", "ui.yes", "ui.no"];
/// One localized string from outside a window procedure.
pub fn tr(key: &str) -> String {
    let m = GLOBAL.app.get().expect("app not started");
    let text = match m.try_lock() {
        Ok(g) => g.ui.lang.tr(key),
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().ui.lang.tr(key),
        Err(std::sync::TryLockError::WouldBlock) => {
            let cached = unpoisoned(&GLOBAL.dialog_cache).iter().find(|(k, _)| *k == key).map(|(_, t)| t.clone());
            if let Some(t) = cached {
                return t;
            }
            unpoisoned(m).ui.lang.tr(key)
        }
    };
    if let Some(k) = DIALOG_TEXTS.iter().find(|k| **k == key) {
        let mut cache = unpoisoned(&GLOBAL.dialog_cache);
        cache.retain(|(c, _)| c != k);
        cache.push((k, text.clone()));
    }
    text
}

/// Looks the dialog texts up once the app is free (at the start and after a change of language).
fn remember_dialog_texts() {
    for k in DIALOG_TEXTS {
        tr(k);
    }
}

/// True while a job runs on the worker.
pub fn is_busy() -> bool {
    running::on(Op::Job)
}

/// Tells the window that the Explorer views have something new to show (log
/// lines); safe from any thread.
pub fn mount_changed() {
    // SAFETY: plain message to the main window.
    unsafe { PostMessageW(main_hwnd(), WM_MOUNT_DONE, 0, 0) };
}

/// Refreshes the status bar (text and the right-side shapes).
pub fn status_refresh() {
    let hwnd = status_hwnd();
    if hwnd.is_null() {
        return;
    }
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

// Child handles, set at creation.
/// The panels of the main window, as their handles.
struct Panels {
    top: AtomicUsize,
    start: AtomicUsize,
    files: AtomicUsize,
    preview: AtomicUsize,
    log: AtomicUsize,
    results: AtomicUsize,
    status: AtomicUsize,
    pages: AtomicUsize,
}

static PANELS: Panels = Panels {
    top: AtomicUsize::new(0),
    start: AtomicUsize::new(0),
    files: AtomicUsize::new(0),
    preview: AtomicUsize::new(0),
    log: AtomicUsize::new(0),
    results: AtomicUsize::new(0),
    status: AtomicUsize::new(0),
    pages: AtomicUsize::new(0),
};

pub fn status_hwnd() -> HWND {
    PANELS.status.load(Relaxed) as HWND
}

fn store(cell: &AtomicUsize, h: HWND) {
    cell.store(h as usize, Relaxed);
}

fn hwnd_of(cell: &AtomicUsize) -> HWND {
    cell.load(Relaxed) as HWND
}

/// Shows the entry at `path` in the file list (its folder opens, the row is
/// selected and scrolled to) and loads its preview.
pub fn reveal(path: &str) {
    let Some((cwd, folder, name)) = App::holder_of(path) else { return };
    let Some(listed) = read_apart(move |volume| volume.as_fs().list(&folder)) else { return };
    let Some(row) = with_app(|app| app.show_found(cwd, listed, &name)) else {
        refresh_views();
        return;
    };
    crate::filelist::reveal(row);
    send_job(Job::Preview(row));
    refresh_views();
}

/// The window of the file list.
pub fn files_hwnd() -> HWND {
    hwnd_of(&PANELS.files)
}

/// Every window of the program that takes a drop: the main window and its
/// panes.
fn drop_windows() -> Vec<HWND> {
    let cells = [
        &PANELS.top, &PANELS.start, &PANELS.files, &PANELS.preview, &PANELS.log, &PANELS.results, &PANELS.status, &PANELS.pages,
    ];
    let mut all = vec![main_hwnd()];
    all.extend(cells.iter().map(|c| hwnd_of(c)));
    all.retain(|h| !h.is_null());
    all
}

pub fn cur_page() -> usize {
    GLOBAL.cur_page.load(Relaxed)
}

/// Selects a page and lays the window out again.
pub fn select_page(pi: usize) {
    GLOBAL.cur_page.store(pi.min(PAGES.len() - 1), Relaxed);
    refresh_views();
}

/// Lays out and repaints everything (call without the state lock).
pub fn refresh_views() {
    layout();
    // The gaps between the panes belong to the main window: erase them too,
    // or they keep the colors of an earlier theme.
    unsafe { InvalidateRect(main_hwnd(), std::ptr::null(), 1) };
    for cell in [
        &PANELS.top, &PANELS.start, &PANELS.files, &PANELS.preview, &PANELS.log, &PANELS.results, &PANELS.status, &PANELS.pages,
    ] {
        unsafe { InvalidateRect(hwnd_of(cell), std::ptr::null(), 0) };
    }
    crate::dirstat::sync();
}

/// Repaints what reading a preview changes. The header is part of it: it is
/// greyed while the preview job runs and has to come back when the job ends.
pub fn refresh_preview() {
    for cell in [&PANELS.top, &PANELS.preview, &PANELS.log, &PANELS.status] {
        unsafe { InvalidateRect(hwnd_of(cell), std::ptr::null(), 0) };
    }
}

/// Says in the status bar that something is still running.
pub fn explain_wait() {
    with_app(|app| app.status = app.ui.lang.tr("ui.busy_wait"));
    status_refresh();
}

/// The one rule for "something is running": nothing else may start on the
/// volume. See [`refuse_busy`] to say so in the status bar.
pub fn busy() -> bool {
    is_busy() || is_working()
}

/// True while a long operation uses the volume.
pub fn is_working() -> bool {
    progress::active()
        || running::on(Op::Read)
        || crate::dragout::copying()
        || crate::peer::sending()
}

/// Whether another operation runs, said to the user when it does.
pub fn refuse_busy() -> bool {
    let busy = busy();
    if busy {
        explain_wait();
    }
    busy
}

/// The whole layout: header, body, status bar.
fn layout() {
    let main = main_hwnd();
    if main.is_null() {
        return;
    }
    let mut rc = RECT::default();
    unsafe { GetClientRect(main, &mut rc) };
    let (cw, ch) = (rc.right, rc.bottom);
    // Read the state before any MoveWindow: it sends WM_SIZE synchronously
    // and the child handlers lock the state again.
    let (opened, show_log, show_preview) =
        with_app(|app| (app.session.target.is_some(), app.ui.show_log, app.ui.show_preview));
    let page = cur_page();
    let panes = rawfscore::i18n_layout::panes(&rawfscore::i18n_layout::PaneInput {
        width: cw,
        height: ch,
        top_h: topbar::height(),
        status_h: theme::s(28),
        gap: theme::s(8),
        min_log_h: theme::s(110),
        min_prev_w: theme::s(220),
        explorer: page == HOME_PAGE,
        opened,
        show_log,
        show_preview,
    });
    let on = |cell: &AtomicUsize, pane: Option<rawfscore::i18n_layout::Rect>| unsafe {
        let h = hwnd_of(cell);
        if let Some(r) = pane {
            MoveWindow(h, r.left, r.top, r.width(), r.bottom - r.top, 1);
        }
        ShowWindow(
            h,
            if pane.is_some() {
                SW_SHOWNA
            } else {
                0
            },
        );
    };
    on(&PANELS.top, Some(panes.top));
    on(&PANELS.status, Some(panes.status));
    on(&PANELS.start, panes.start);
    on(&PANELS.pages, panes.pages);
    on(&PANELS.files, panes.files);
    on(&PANELS.preview, panes.preview);
    // The two cards share the bottom pane, one tab each.
    let searching = crate::searchbar::tab() == crate::searchbar::Tab::Search;
    on(&PANELS.log, panes.log.filter(|_| !searching));
    on(&PANELS.results, panes.log.filter(|_| searching));
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                on_create(hwnd);
                0
            }
            WM_SIZE => {
                layout();
                0
            }
            WM_DPICHANGED => {
                on_dpi_changed(hwnd, lp);
                0
            }
            WM_ERASEBKGND => theme::erase(hwnd, wp),
            WM_COMMAND => {
                if lp == 0 {
                    do_command(lo(wp));
                }
                0
            }
            WM_DROPFILES => {
                // The point first: reading the files ends the drop.
                let (sx, sy) = shell::drop_point(wp, hwnd);
                let files = shell::dropped_files(wp);
                let folder = crate::filelist::folder_at_screen(sx, sy);
                crate::dragout::dlog(&format!(
                    "WM_DROPFILES: {} item(s), folder row under the cursor: {}",
                    files.len(),
                    folder.is_some()
                ));
                handle_drop(files, folder);
                0
            }
            WM_TIMER if wp == progress::TIMER => {
                progress::tick();
                0
            }
            WM_TIMER if wp == EDIT_TIMER => {
                // A saved file goes back when no other operation runs.
                if !is_busy() && !is_working()
                    && let Some(op) = with_app(App::edit_poll) {
                        send_job(Job::Change(op));
                    }
                0
            }
            WM_TIMER if wp == KEEP_TIMER => {
                keep_alive_apart();
                0
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE => {
                let contrast = theme::refresh_contrast();
                let dark_changed = theme::refresh_dark();
                if contrast || dark_changed {
                    apply_theme();
                }
                0
            }
            WM_GETMINMAXINFO => {
                let mm = &mut *(lp as *mut MINMAXINFO);
                mm.ptMinTrackSize.x = theme::s(640);
                mm.ptMinTrackSize.y = theme::s(460);
                0
            }
            WM_EXITSIZEMOVE => {
                // Saved as soon as it is moved or resized, not only on close.
                if !is_busy() {
                    save_window(hwnd);
                    with_app(|app| {
                        save_settings(&app.ui.settings);
                    });
                }
                0
            }
            WM_CLOSE => {
                on_close(hwnd);
                0
            }
            WM_ENDSESSION => {
                if wp != 0 && !is_busy() {
                    save_window(hwnd);
                    with_app(|app| {
                        save_settings(&app.ui.settings);
                    });
                }
                0
            }
            WM_DESTROY => {
                // gone from the screen while the views end
                ShowWindow(hwnd, SW_HIDE);
                drop_pending_conflicts(hwnd);
                crate::mountwin::stop_all_silently();
                for h in drop_windows() {
                    crate::dropin::revoke(h);
                }
                PostQuitMessage(0);
                0
            }
            _ => match on_program_message(msg, wp, lp) {
                Some(done) => done,
                None => DefWindowProcW(hwnd, msg, wp, lp),
            },
        }
    }
}

/// Builds the child views and starts the first jobs.
fn on_create(hwnd: HWND) {
    unsafe {
        GLOBAL.main.store(hwnd as usize, Relaxed);
        theme::set_main(hwnd);
        store(&PANELS.top, shell::create_child_with(topbar::CLASS, hwnd, ID_TOP, theme::ex_style(0), WS_CLIPCHILDREN));
        store(&PANELS.start, shell::create_child(start::CLASS, hwnd, ID_START));
        store(&PANELS.files, crate::filelist::create(hwnd, ID_FILES));
        store(&PANELS.preview, previewcard::create(hwnd, ID_PREVIEW));
        store(&PANELS.log, logcard::create(hwnd, ID_LOG));
        store(&PANELS.results, crate::resultscard::create(hwnd, ID_RESULTS));
        store(&PANELS.pages, pagescard::create(hwnd, ID_PAGES));
        store(&PANELS.status, create_status(hwnd, ID_STATUS));
        // The window runs at the user's normal level, like Explorer, so OLE
        // drags reach it: every window is a drop target (the folder row under
        // the cursor is highlighted). Without an OLE target the main window
        // falls back to the shell's WM_DROPFILES.
        let targets = drop_windows();
        let registered: Vec<bool> = targets.iter().map(|&h| crate::dropin::register(h)).collect();
        crate::dragout::dlog(&format!(
            "drop targets registered: {} of {}",
            registered.iter().filter(|&&ok| ok).count(),
            targets.len()
        ));
        if registered.first() == Some(&false) {
            shell::accept_files(hwnd);
            crate::dragout::dlog("main window takes WM_DROPFILES instead");
        }
        crate::peer::listen();
        SetTimer(hwnd, KEEP_TIMER, 5000, None);
        SetTimer(hwnd, EDIT_TIMER, 1000, None);
        rawfscore::editing::clean_old();
        let _ = rawfscore::editing::FREE_SPACE.set(disk_free);
        let _ = rawfscore::container::ASK_PARENT.set(ask_parent);
        theme::skin(hwnd);
        layout();
        // First view: the disks and their volumes. The scan never asks for
        // Administrator rights; the start page offers to.
        send_job(Job::EnumDisks);
    }
}

/// Follows the rectangle Windows suggests for the new DPI.
fn on_dpi_changed(hwnd: HWND, lp: LPARAM) {
    unsafe {
        let r = &*(lp as *const RECT);
        theme::reset_fonts();
        SetWindowPos(
            hwnd,
            hwnd,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOZORDER,
        );
        refresh_views();
    }
}

/// Writes the MMP heartbeat away from the window thread (the device may be
/// slow or failing), one at a time.
fn keep_alive_apart() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    // the beat being written and since when
    static TICKING: Mutex<Option<(std::time::Instant, Arc<Heartbeat>)>> = Mutex::new(None);
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, Relaxed);
        }
    }
    if RUNNING.swap(true, Relaxed) {
        // a write that hangs: after a minute the hold counts as lost
        let stuck = unpoisoned(&TICKING).as_ref().filter(|t| t.0.elapsed().as_secs() >= 60).map(|t| t.1.clone());
        if let Some(beat) = stuck {
            let e = rawfscore::fs_core::FsError::WriteRefused("the volume did not take the heartbeat".into());
            with_app(|app| app.heartbeat_lost(&beat, &e));
        }
        return;
    }
    let spawned = std::thread::Builder::new().name("rawfs-mmp".into()).spawn(|| {
        let _done = Done;
        if let Some(beat) = with_app(|app| app.heartbeat()) {
            let beat = Arc::new(beat);
            *unpoisoned(&TICKING) = Some((std::time::Instant::now(), beat.clone()));
            let ticked = beat.tick();
            *unpoisoned(&TICKING) = None;
            if let Err(e) = ticked {
                with_app(|app| app.heartbeat_lost(&beat, &e));
            }
        }
    });
    if spawned.is_err() {
        RUNNING.store(false, Relaxed);
    }
}

/// Closes the window unless something still running says otherwise.
fn on_close(hwnd: HWND) {
    unsafe {
        // A running operation is cancelled first; close again after. One that
        // waits for a hung program to give a file never ends: asked again,
        // the window closes over it.
        let stuck = progress::cancel_asked() && crate::dropin::source_stalled();
        if progress::active() && !stuck {
            progress::cancel();
            return;
        }
        // Closing now would break the copy the shell is making.
        if crate::dragout::copying() && !crate::msgbox::confirm(&tr("ui.drag_close")) {
            return;
        }
        // A view that is starting would be left behind.
        if (!stuck && running::on(Op::Change)) || crate::mountwin::starting() {
            explain_wait();
            return;
        }
        // The views in Explorer end with the program.
        let shown = crate::mountwin::count();
        if shown > 0 && !crate::msgbox::confirm(&with_app(|app| app.say("ui.mount_close_ask", &[&shown]))) {
            return;
        }
        // Saved files that did not go back yet would be left behind.
        if with_app(|app| app.edits_waiting()) > 0
            && !crate::msgbox::confirm(&tr("ui.edit_close"))
        {
            return;
        }
        save_window(hwnd);
        with_app(|app| {
            app.edits_end();
            save_settings(&app.ui.settings);
        });
        DestroyWindow(hwnd);
    }
}

/// Remembers the window rectangle (96-dpi points) in the settings.
fn save_window(hwnd: HWND) {
    unsafe {
        let maxed = IsZoomed(hwnd) != 0;
        let mut r = RECT::default();
        if maxed || IsIconic(hwnd) != 0 {
            // The rectangle it returns to when restored.
            let mut place: WINDOWPLACEMENT = core::mem::zeroed();
            place.length = size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut place) == 0 {
                return;
            }
            r = place.rcNormalPosition;
        } else if GetWindowRect(hwnd, &mut r) == 0 {
            return;
        }
        // The same scale [`start_rect`] reads them back with (there is no window
        // then: the system's), also on a monitor with another one.
        let dpi = (GetDpiForSystem() as i32).max(96);
        let to_points = |v: i32| (v * 96 / dpi).clamp(-32000, 32000);
        with_app(|app| {
            app.ui.settings.window = Some(rawfscore::settings::WindowState {
                left: to_points(r.left),
                top: to_points(r.top),
                width: to_points(r.right - r.left).max(400),
                height: to_points(r.bottom - r.top).max(300),
                maximized: maxed,
            });
        });
    }
}

/// Where the main window opens: the saved rectangle, moved back inside the
/// work area of the nearest monitor when needed; on the first run, centered.
fn start_rect() -> (i32, i32, i32, i32, bool) {
    let saved = with_app(|app| app.ui.settings.window);
    let dpi = theme::dpi();
    let px = |v: i32| v * dpi / 96;
    let rect = saved.map(|w| (px(w.left), px(w.top), px(w.width), px(w.height)));
    let pt = rect.map_or(POINT { x: 0, y: 0 }, |(x, y, wd, ht)| POINT {
        x: x + wd / 2,
        y: y + ht / 2,
    });
    unsafe {
        let mut mi: MONITORINFO = core::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let mon = MonitorFromPoint(pt, 1 /* MONITOR_DEFAULTTONEAREST */);
        GetMonitorInfoW(mon, &mut mi);
        let work = (
            mi.rcWork.left,
            mi.rcWork.top,
            mi.rcWork.right,
            mi.rcWork.bottom,
        );
        let (x, y, wd, ht) = rawfscore::settings::fit_window(rect, work, (px(640), px(460)), 16);
        (x, y, wd, ht, saved.is_some_and(|w| w.maximized))
    }
}

/// The status bar: one plain child window painted by the main window proc.
fn create_status(parent: HWND, id: i32) -> HWND {
    shell::register_class("RawFSManagerStatus", Some(status_proc));
    shell::create_child_with("RawFSManagerStatus", parent, id, 0, 0)
}

fn paint_status(hwnd: HWND) {
    shell::paint_buffered(hwnd, |dc, rc| {
        let pal = Pal::get();
        let f = theme::shared();
        theme::fill(dc, &rc, pal.card);
        theme::fill(dc, &RECT { left: 0, top: 0, right: rc.right, bottom: 1 }, pal.rail_line);
        let (pad, gap) = (theme::s(14), theme::s(10));
        let g = theme::Gfx::new(dc);
        let row = |x0: i32, x1: i32| RECT { left: x0, top: 1, right: x1, bottom: rc.bottom };
        let cy = (rc.bottom + 1) / 2;
        with_app(|app| {
            use crate::draw::{Shape, badge_fit};
            // The pills take what they need from the right, but the status text
            // keeps at least this much: a long word in a pill is cut instead.
            let keep = theme::s(120);
            // From the right: who runs the program, the mode of the volume,
            // the busy clock; the status text gets the rest.
            let mut right = rc.right - pad;
            let (shape, t) = if crate::util::is_elevated() || crate::helper::active() {
                (Shape::Ok, app.ui.lang.tr("status.admin"))
            } else {
                (Shape::Info, app.ui.lang.tr("status.user"))
            };
            right -= badge_fit(dc, &g, &pal, shape, &t, (right, cy, right - pad - keep)) + gap;
            if let Some(tgt) = app.session.target.as_ref() {
                let rw = app.write_mode && tgt.writable();
                let (shape, key) =
                    if rw { (Shape::Warn, "badge.read_write") } else { (Shape::Locked, "badge.read_only") };
                let t = format!("{} · {}", tgt.kind(), app.ui.lang.tr(key));
                right -= badge_fit(dc, &g, &pal, shape, &t, (right, cy, right - pad - keep)) + gap;
            }
            if is_busy() {
                let t = app.ui.lang.tr("status.busy");
                right -= badge_fit(dc, &g, &pal, Shape::Busy, &t, (right, cy, right - pad - keep)) + gap;
            }
            if let Some((done, total)) = crate::dirstat::progress() {
                let t = app.say("ui.dir_counting", &[&done, &total]);
                let bw = theme::s(70);
                let tw = theme::measure(dc, &t, f.small, None).0;
                let bar = RECT { left: right - bw, top: cy - theme::s(2), right, bottom: cy + theme::s(2) };
                theme::fill(dc, &bar, pal.line);
                let mut part = bar;
                part.right = bar.left + (bw as usize * done / total.max(1)) as i32;
                theme::fill(dc, &part, pal.accent);
                right -= bw + theme::s(6);
                theme::text(dc, &t, &row(right - tw, right), f.small, pal.dim, 2);
                right -= tw + gap;
            }
            let hint = app.ui.lang.tr("ui.hints");
            let (hw, _) = theme::measure(dc, &hint, f.small, None);
            if app.session.target.is_some() && right - hw - gap > theme::s(200) {
                theme::text(dc, &hint, &row(right - hw, right), f.small, pal.dim, 2);
                right -= hw + gap;
            }
            theme::text(dc, &app.ui.lang.shown(&app.status), &row(pad, right.max(pad)), f.small, pal.dim, 0);
        });
    });
}

unsafe extern "system" fn status_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint_status(hwnd)),
            WM_MOUSEMOVE => {
                let (x, y) = crate::util::xy(lp);
                theme::tips_hover(hwnd, x, y);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------------------------------------------

/// The application state, with what is useful to diagnose in the log.
fn new_app() -> App {
    let mut app = App::default();
    // What is useful to diagnose; never the source path or window place.
    rawfscore::applog::info(&format!(
        "administrator: {}; language {}; theme {}",
        crate::util::is_elevated(),
        app.ui.locale,
        app.ui.settings.theme,
    ));
    // What the program copies out belongs to the user, not to the group.
    match crate::util::own_new_files_as_user() {
        Ok(()) => rawfscore::applog::info("new files are owned by the signed-in user"),
        Err(code) => rawfscore::applog::warn(&format!(
            "could not make the signed-in user the owner of new files (Windows error {code})"
        )),
    }
    if rawfscore::applog::is_broken() {
        let line = app.ui.lang.tr("ui.log_unusable");
        app.push_log(LogKind::Err, line);
    }
    app
}

/// Registers the window classes of the main window and its views, and
/// returns the instance and the main class name.
fn register_classes() -> (windows_sys::Win32::Foundation::HINSTANCE, Vec<u16>) {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = w("RawFSManagerMain");
        let icon = LoadImageW(
            hinst,
            1 as windows_sys::core::PCWSTR,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        );
        let icon = if icon.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            icon as HICON
        };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(), // WM_ERASEBKGND paints the page color
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc);
        topbar::register();
        start::register();
        crate::filelist::register();
        previewcard::register();
        logcard::register();
        crate::resultscard::register();
        pagescard::register();
        theme::dark_menus();
        (hinst, cls)
    }
}

/// The keyboard shortcuts of the main window.
fn accelerators() -> HACCEL {
    unsafe {
        let keys = [
            // FVIRTKEY = 1, FCONTROL = 8.
            ACCEL {
                fVirt: 0x8 | 0x1,
                key: b'O' as u16,
                cmd: CMD_OPEN_IMAGE,
            },
            ACCEL {
                fVirt: 0x8 | 0x1,
                key: b'E' as u16,
                cmd: CMD_EXTRACT,
            },
            ACCEL {
                fVirt: 0x8 | 0x1,
                key: b'D' as u16,
                cmd: CMD_DELETE,
            },
            ACCEL {
                fVirt: 0x1,
                key: 0x72,
                cmd: CMD_TOGGLE_PREVIEW,
            },
            ACCEL {
                fVirt: 0x1,
                key: 0x73,
                cmd: CMD_TOGGLE_LOG,
            },
            ACCEL {
                fVirt: 0x1,
                key: 0x74,
                cmd: CMD_REOPEN,
            },
            ACCEL {
                fVirt: 0x1,
                key: VK_ESCAPE,
                cmd: CMD_BACK,
            },
            // Alt+Enter (FALT = 0x10): the properties of the entry.
            ACCEL {
                fVirt: 0x10 | 0x1,
                key: VK_RETURN,
                cmd: CMD_PROPERTIES,
            },
            ACCEL {
                fVirt: 0x8 | 0x1,
                key: b'L' as u16,
                cmd: CMD_OPEN_PATH,
            },
            ACCEL {
                fVirt: 0x8 | 0x1,
                key: b'W' as u16,
                cmd: CMD_CLOSE_VOLUME,
            },
            ACCEL {
                fVirt: 0x1,
                key: 0x70,
                cmd: CMD_HELP,
            },
            ACCEL {
                fVirt: 0x8 | 0x1,
                key: b'I' as u16,
                cmd: CMD_VOLUME_INFO,
            },
        ];

        CreateAcceleratorTableW(keys.as_ptr(), keys.len() as i32)
    }
}

pub fn run() {
    unsafe {
        let app = new_app();
        let _ = GLOBAL.app.set(Mutex::new(app));
        remember_dialog_texts();
        // Before any window or dialog uses COM.
        crate::dragout::allow_explorer();
        spawn_worker();
        // The theme before the window exists (fonts measure with it).
        let mode = with_app(|app| match app.ui.theme {
            rawfscore::theme::ThemeChoice::Light => 1u8,
            rawfscore::theme::ThemeChoice::Dark => 2,
            rawfscore::theme::ThemeChoice::System => 0,
        });
        theme::set_mode(mode);
        // The direction and the fonts of the language, before the windows.
        let locale = with_app(|app| app.ui.locale.clone());
        theme::set_language(&locale);
        menu::set_owner(null_mut());
        let (hinst, cls) = register_classes();
        let title = format!("{APP_NAME} {APP_VERSION}");
        let (x, y, wd, ht, maxed) = start_rect();
        let hwnd = CreateWindowExW(
            theme::ex_style(0),
            cls.as_ptr(),
            w(&title).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            wd,
            ht,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            crate::msgbox::info(crate::draw::Shape::Err, &tr("ui.err_window"));
            return;
        }
        menu::set_owner(hwnd);
        with_app(|app| {
            app.status = app.ui.lang.tr("status.ready");
        });
        ShowWindow(
            hwnd,
            if maxed {
                SW_SHOWMAXIMIZED
            } else {
                SW_SHOW
            },
        );
        UpdateWindow(hwnd);
        // What a program that was killed left of its Explorer views, off the
        // window thread (a large tree takes a while to remove).
        crate::util::spawn(|| {
            let report = rawfscore::winvfs::clean_leftovers();
            with_app(|app| {
                for item in &report.failed {
                    let text = app.say("ui.mount_clean_fail", &[item]);
                    app.push_log(LogKind::Warn, text);
                }
                for (name, saved) in &report.rescued {
                    for (rel, copy) in &saved.kept {
                        let text = app.say("ui.mount_kept", &[rel, &copy.display()]);
                        app.push_log(LogKind::Warn, format!("[{name}] {text}"));
                    }
                    for rel in &saved.lost {
                        let text = app.say("ui.mount_lost", &[rel]);
                        app.push_log(LogKind::Err, format!("[{name}] {text}"));
                    }
                }
            });
            PostMessageW(main_hwnd(), WM_SEARCH_LAYOUT, 0, 0);
        });
        let haccel = accelerators();
        let mut m: MSG = core::mem::zeroed();
        loop {
            let got = GetMessageW(&mut m, null_mut(), 0, 0);
            // 0 is the quit message, -1 an error that would only repeat
            if got <= 0 {
                break;
            }
            if !topbar::is_search_message(&m) {
                if TranslateAcceleratorW(hwnd, haccel, &m) != 0 {
                    continue;
                }
                if IsDialogMessageW(hwnd, &m) != 0 {
                    continue;
                }
            }
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        // (the accelerator table lives until the process ends; Windows frees it)
        // The window is gone and the settings are saved: end the process
        // without waiting for thread-local destructors or GDI+ shutdown.
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), 0);
    }
}
