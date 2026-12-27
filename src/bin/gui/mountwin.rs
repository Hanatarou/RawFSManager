//! "Open in Explorer" (experimental): shows the open volume as a folder
//! through the Cloud Files platform and opens it in Explorer. The volume
//! leaves the window when the view starts (a volume is either in the window or
//! in Explorer); with the window in write mode the view takes its writer and
//! what is saved in the folder is written to the volume. Several views can
//! run at once, one per volume. A view lives until it is stopped or the
//! program ends; its folder is deleted when it stops.
use rawfscore::sync_util::unpoisoned;
use crate::appwin::{self, with_app};
use crate::util::w;
use rawfscore::app::{MountSource, VolumeKey};
use rawfscore::volume_lock;
use rawfscore::winvfs::{self, Mount, MountError, StopReport};
use rawfscore::LogKind;
use crate::draw::{self, Shape};
use crate::shell;
use crate::theme;
use core::ptr::null_mut;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::UpdateWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_SHOW, ShowWindow,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;

/// Most views at once.
pub const MAX_VIEWS: usize = 16;

/// One view that runs.
struct View {
    /// The folder name: it tells the views apart.
    name: String,
    key: VolumeKey,
    root: String,
    /// The image or disk, the file system and whether it writes.
    image: String,
    kind: String,
    write: bool,
    mount: Mount,
}

/// What the window of the views shows of one view.
pub struct Row {
    pub name: String,
    pub image: String,
    pub kind: String,
    pub write: bool,
    /// Folders with changes that did not reach the volume yet.
    pub pending: usize,
    /// The view is being stopped (its changes are being written).
    pub stopping: bool,
}

/// Most lines kept of what the views say.
const LOG_MAX: usize = 300;

/// What the window knows about its views, under one lock. The guard is never
/// held over a call into the window (`with_app`, `appwin`).
struct MountState {
    /// The lines of the views, `(name, kind, text)`, newest last; the main
    /// log has them too, with the name in front.
    logs: Vec<(String, LogKind, String)>,
    views: Vec<View>,
    /// The views that are being stopped on their own threads.
    going: Vec<String>,
    /// The volume waiting for its folder name: a reader of it (for the label)
    /// and what names it.
    pending: Option<(MountSource, VolumeKey)>,
    /// A writing view waits for the window to reopen its volume for writing:
    /// the folder name and what names the volume.
    waiting: Option<(String, VolumeKey)>,
    /// A start is running on its own thread.
    starting: bool,
    /// The name was taken: folders left by a program that is gone are being
    /// removed off the window thread. `(name, write, finished)`.
    retry: Option<(String, bool, bool)>,
    /// A refused name to ask for again, once the dialog that gave it is gone.
    ask_again: Option<(String, bool)>,
    /// The volume the window reopens for writing once its view ended.
    write_after: Option<VolumeKey>,
}

static STATE: Mutex<MountState> = Mutex::new(MountState {
    logs: Vec::new(),
    views: Vec::new(),
    going: Vec::new(),
    pending: None,
    waiting: None,
    starting: false,
    retry: None,
    ask_again: None,
    write_after: None,
});

fn state() -> std::sync::MutexGuard<'static, MountState> {
    unpoisoned(&STATE)
}

/// Says `text` about the view `name`: in the log of the window and in its own
/// list.
fn say(app: &mut rawfscore::app::App, name: &str, kind: LogKind, text: &str) {
    {
        let logs = &mut state().logs;
        if logs.len() >= LOG_MAX {
            logs.remove(0);
        }
        logs.push((name.to_string(), kind, text.to_string()));
    }
    app.push_log(kind, format!("[{name}] {text}"));
}

/// Says, in the status line and the view's log, why a view did not open.
fn say_failed(app: &mut rawfscore::app::App, name: &str, why: &dyn std::fmt::Display) {
    let text = app.say("ui.mount_fail", &[why]);
    app.status = text.clone();
    say(app, name, LogKind::Err, &text);
}

/// The lines of the views, written while `old` was the language, put in
/// `new`.
pub fn relocalize(old: &rawfscore::lang::Lang, new: &rawfscore::lang::Lang) {
    for line in &mut state().logs {
        line.2 = new.relocalize(old, &line.2);
    }
}

/// The lines of the view `name`.
pub fn lines(name: &str) -> Vec<(LogKind, String)> {
    state().logs.iter().filter(|l| l.0 == name).map(|l| (l.1, l.2.clone())).collect()
}

/// The views that run and the ones being stopped, as the window shows them.
pub fn rows() -> Vec<Row> {
    let state = state();
    let mut out: Vec<Row> = state
        .views
        .iter()
        .map(|v| Row {
            name: v.name.clone(),
            image: v.image.clone(),
            kind: v.kind.clone(),
            write: v.write,
            pending: v.mount.pending(),
            stopping: false,
        })
        .collect();
    out.extend(state.going.iter().map(|n| Row {
        name: n.clone(),
        image: String::new(),
        kind: String::new(),
        write: false,
        pending: 0,
        stopping: true,
    }));
    out
}

/// True while at least one volume is shown in Explorer.
pub fn running() -> bool {
    !state().views.is_empty()
}

/// Whether a view is being started (its folder is not there yet).
pub fn starting() -> bool {
    state().starting
}

/// How many volumes are shown in Explorer.
pub fn count() -> usize {
    state().views.len()
}

/// Whether the volume is shown in Explorer by this window of the program.
pub fn holds(key: &VolumeKey) -> bool {
    state().views.iter().any(|v| v.key == *key)
}

/// The menu command: asks for the folder name and the mode and starts the
/// view of the open volume. The dialog is also the warning (the risk of the
/// mode chosen).
pub fn start() {
    let asked = {
        let state = state();
        state.starting || state.pending.is_some() || state.waiting.is_some()
    };
    if asked {
        return;
    }
    if appwin::busy() {
        crate::msgbox::info(Shape::Warn, &appwin::tr("ui.mount_busy"));
        return;
    }
    if count() >= MAX_VIEWS {
        let text = appwin::tr("ui.mount_limit").replace("{0}", &MAX_VIEWS.to_string());
        crate::msgbox::info(Shape::Warn, &text);
        return;
    }
    let Some((source, key, writing)) = with_app(|app| {
        let key = app.mount_key()?;
        Some((app.reader_source()?, key, app.can_write()))
    }) else {
        return;
    };
    if !volume_lock::claim_mount(&key.0, key.1) {
        crate::msgbox::info(Shape::Warn, &appwin::tr("ui.mount_already"));
        return;
    }
    let name = winvfs::suggest_name(&source);
    state().pending = Some((source, key));
    crate::dialogs::ask_mount_name(&name, writing);
}

/// The name dialog was cancelled: nothing is mounted.
pub fn cancel() {
    let pending = state().pending.take();
    if let Some((_, key)) = pending {
        volume_lock::unclaim_mount(&key.0, key.1);
    }
}

/// The dialog was answered: checks the name (an empty one is the default),
/// and starts the view, or says what is wrong and asks again. A writing view
/// of a volume the window has open read-only first puts the window in write
/// mode (the volume is reopened); the view goes on in [`resume`].
pub fn begin(typed: &str, write: bool) {
    begin_named(typed, write, true);
}

fn begin_named(typed: &str, write: bool, may_clean: bool) {
    let Some((reader, key)) = state().pending.take() else { return };
    let typed = typed.trim();
    let name = if typed.is_empty() { winvfs::suggest_name(&reader) } else { typed.to_string() };
    let checked = winvfs::check_name(&name);
    if may_clean && matches!(checked, Err(MountError::NameTaken)) {
        // A folder left by a program that is gone does not take the name;
        // removing a large one takes a while, so off the window thread.
        {
            let mut s = state();
            s.pending = Some((reader, key));
            s.retry = Some((name, write, false));
        }
        let done = || {
            if let Some(r) = state().retry.as_mut() {
                r.2 = true;
            }
            appwin::mount_changed();
        };
        if !crate::util::spawn(move || {
            let _ = winvfs::clean_leftovers();
            done();
        }) {
            done();
        }
        return;
    }
    if let Err(e) = checked {
        let k = match e {
            MountError::NameBad => "ui.mount_name_bad",
            MountError::NameTaken => "ui.mount_name_taken",
            _ => "",
        };
        let text = if k.is_empty() { with_app(|app| app.say("ui.mount_fail", &[&e])) } else { appwin::tr(k) };
        crate::msgbox::info(Shape::Warn, &text);
        if k.is_empty() {
            volume_lock::unclaim_mount(&key.0, key.1);
        } else {
            // Asked again by a message, so the new dialog does not open from
            // inside the one that is still handing over its answer.
            {
                let mut s = state();
                s.pending = Some((reader, key));
                s.ask_again = Some((name, write));
            }
            appwin::mount_changed();
        }
        return;
    }
    drop(reader);
    if appwin::busy() {
        volume_lock::unclaim_mount(&key.0, key.1);
        crate::msgbox::info(Shape::Warn, &appwin::tr("ui.mount_busy"));
        return;
    }
    if write && !with_app(|app| app.can_write()) {
        // The window has to write first: asked as for the Write switch, unless
        // the switch is on already and the volume refuses it.
        if with_app(|app| app.write_mode) || !appwin::confirm_write() {
            volume_lock::unclaim_mount(&key.0, key.1);
            if with_app(|app| app.write_mode) {
                refused_write();
            }
            return;
        }
        // Reopening for writing refuses a volume that is claimed for a view
        // (it is the view that writes); the claim is taken again in `resume`.
        volume_lock::unclaim_mount(&key.0, key.1);
        state().waiting = Some((name, key));
        appwin::set_write_mode(true);
        return;
    }
    go(&name, &key, write);
}

/// The window reopened the volume for writing (or failed to): a view that
/// waited for it goes on, or says why it does not.
pub fn resume() {
    let again = state().ask_again.take();
    if let Some((name, write)) = again {
        crate::dialogs::ask_mount_name(&name, write);
        return;
    }
    let cleaned = {
        let mut s = state();
        s.retry.take_if(|r| r.2)
    };
    if let Some((name, write, _)) = cleaned {
        begin_named(&name, write, false);
        return;
    }
    if appwin::is_busy() {
        return;
    }
    let Some((name, key)) = state().waiting.take() else { return };
    if with_app(|app| app.can_write() && app.mount_key().as_ref() == Some(&key)) {
        if volume_lock::claim_mount(&key.0, key.1) {
            go(&name, &key, true);
        } else {
            // Another window took the volume while this one reopened it.
            crate::msgbox::info(Shape::Warn, &appwin::tr("ui.mount_already"));
        }
    } else {
        volume_lock::unclaim_mount(&key.0, key.1);
        refused_write();
    }
}

/// Says that a writing view was not started because the volume cannot be
/// written from the window.
fn refused_write() {
    with_app(|app| {
        let text = app.ui.lang.tr("ui.mount_need_write");
        app.status = text.clone();
        app.push_log(LogKind::Err, text);
    });
    appwin::refresh_views();
}

/// Hands the volume over to a view named `name` and starts it.
fn go(name: &str, key: &VolumeKey, write: bool) {
    // The thread is made first: if it cannot be, the volume stays in the
    // window. It waits for the volume to be handed to it.
    let (give, take) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("rawfs-mount-start".into()).spawn({
        let (key, name) = (key.clone(), name.to_string());
        move || {
            if let Ok(source) = take.recv() {
                start_view(source, &name, &key);
            }
        }
    });
    if let Err(e) = spawned {
        volume_lock::unclaim_mount(&key.0, key.1);
        with_app(|app| say_failed(app, name, &e));
        appwin::mount_changed();
        return;
    }
    // The volume leaves the window here: from now on the view owns it.
    let sink_name = name.to_string();
    let source = with_app(|app| {
        if app.mount_key().as_ref() != Some(key) {
            return None;
        }
        app.hand_over(
            rawfscore::app::Access::when(write),
            Box::new(move |lines| {
                with_app(|app| {
                    for (kind, line) in lines {
                        say(app, &sink_name, kind, &line);
                    }
                });
                appwin::mount_changed();
            }),
        )
    });
    let Some(source) = source else {
        volume_lock::unclaim_mount(&key.0, key.1);
        return;
    };
    // before the window closes its volume, which would let go of the locks
    let Some(source) = appwin::keep_locks(source) else {
        appwin::close_volume();
        volume_lock::unclaim_mount(&key.0, key.1);
        return;
    };
    appwin::close_volume();
    state().starting = true;
    if give.send(source).is_err() {
        // Only when the thread died before waiting for it.
        state().starting = false;
        volume_lock::unclaim_mount(&key.0, key.1);
    }
}

/// Starts the view of the volume handed over, on its own thread.
fn start_view(source: MountSource, name: &str, key: &VolumeKey) {
    let (image, kind, write) = (source.key().0, source.kind(), source.writable());
    let started_key = if source.writable() { "ui.mount_started_write" } else { "ui.mount_started" };
    // The flag goes down when the start ends, also by a panic.
    let result = {
        let _end = StartEnd(key.clone());
        Mount::start(source, name)
    };
    match result {
        Ok(m) => {
            let root = m.root().to_string_lossy().into_owned();
            {
                state().views.push(View { name: name.to_string(), key: key.clone(), root: root.clone(), image, kind, write, mount: m });
            }
            with_app(|app| {
                let text = app.say(started_key, &[&root]);
                app.status = text.clone();
                say(app, name, LogKind::Ok, &text);
            });
            open_folder(&root);
        }
        Err(e) => {
            volume_lock::unclaim_mount(&key.0, key.1);
            with_app(|app| {
                say_failed(app, name, &e);
                let more = app.ui.lang.tr("ui.mount_closed_after");
                say(app, name, LogKind::Warn, &more);
            });
        }
    }
    // The window redraws itself: this thread must not touch it (it may be
    // waiting for this very thread while the program ends).
    appwin::mount_changed();
}

/// Stops one view, without a word to the window. Waits for what is pending
/// (up to two minutes), so the caller decides on which thread this runs.
fn stop_view(view: View) -> (String, StopReport) {
    let View { key, mount, name, .. } = view;
    let report = mount.stop();
    // Only now may the window write to the volume again.
    volume_lock::unclaim_mount(&key.0, key.1);
    (name, report)
}

/// Stops one view and says how it went. Waits for what is pending (up to two
/// minutes), so the caller decides on which thread this runs.
fn finish(view: View) {
    let (name, report) = stop_view(view);
    with_app(|app| {
        // What did not reach the volume is said even when the folder went well.
        for (rel, copy) in &report.unsaved.kept {
            let text = app.say("ui.mount_kept", &[rel, &copy.display()]);
            say(app, &name, LogKind::Warn, &text);
        }
        if report.unsaved.unfinished {
            let text = app.ui.lang.tr("ui.mount_unfinished");
            say(app, &name, LogKind::Warn, &text);
        }
        for rel in &report.unsaved.lost {
            let text = app.say("ui.mount_lost", &[rel]);
            say(app, &name, LogKind::Err, &text);
        }
        match &report.error {
            None => {
                let text = app.ui.lang.tr("ui.mount_stopped");
                app.status = format!("[{name}] {text}");
                say(app, &name, LogKind::Info, &text);
            }
            Some(e) => {
                let text = app.say("ui.mount_stop_fail", &[e]);
                app.status = format!("[{name}] {text}");
                say(app, &name, LogKind::Err, &text);
            }
        }
    });
    appwin::mount_changed();
}

fn take_view(pick: impl Fn(&View) -> bool) -> Option<View> {
    let views = &mut state().views;
    let at = views.iter().position(pick)?;
    Some(views.remove(at))
}

/// Stops the view `name` without holding the window (the pending changes are
/// written on a thread of its own).
pub fn stop_named(name: &str) {
    // In one step, so the window never sees the view in neither list.
    let view = {
        let mut state = state();
        let Some(at) = state.views.iter().position(|v| v.name == name) else { return };
        let view = state.views.remove(at);
        state.going.push(view.name.clone());
        view
    };
    let gone = view.name.clone();
    if let Err((view, e)) = stop_apart("rawfs-mount-stop", view, move |view| {
        // Whatever happens in the stop, the row and the count go.
        let _end = StopEnd(gone);
        finish(view);
    }) {
        // Stopping it here would hold the window for minutes: it stays.
        with_app(|app| {
            let text = app.say("ui.mount_stop_fail", &[&e]);
            app.status = format!("[{name}] {text}");
            say(app, name, LogKind::Err, &text);
        });
        let mut state = state();
        state.going.retain(|n| n != name);
        // only the wait for this view is over, not one for another
        if state.write_after.as_ref() == Some(&view.key) {
            state.write_after = None;
        }
        state.views.push(*view);
        drop(state);
        appwin::mount_changed();
    }
}

/// Runs `stop` with `view` on a thread of its own. When the thread cannot
/// start, the view comes back untouched.
fn stop_apart(
    thread: &str,
    view: View,
    stop: impl FnOnce(View) + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, (Box<View>, std::io::Error)> {
    let held = std::sync::Arc::new(Mutex::new(Some(view)));
    let theirs = held.clone();
    std::thread::Builder::new()
        .name(thread.into())
        .spawn(move || {
            if let Some(view) = unpoisoned(&theirs).take() {
                stop(view);
            }
        })
        .map_err(|e| {
            let view = unpoisoned(&held).take().expect("the thread never ran");
            (Box::new(view), e)
        })
}

/// Puts `starting` down when the start of a view ends, and gives the claim
/// on the volume back when it ends by a panic.
struct StartEnd(VolumeKey);

impl Drop for StartEnd {
    fn drop(&mut self) {
        state().starting = false;
        if std::thread::panicking() {
            volume_lock::unclaim_mount(&self.0.0, self.0.1);
        }
    }
}

/// Takes a view off the list of the ones being stopped when its thread ends,
/// even by a panic.
struct StopEnd(String);

impl Drop for StopEnd {
    fn drop(&mut self) {
        state().going.retain(|n| *n != self.0);
        appwin::mount_changed();
    }
}

/// Stops the view of `key` (on its own thread); once the volume is free again
/// the window goes to write mode, in [`write_when_free`].
pub fn stop_then_write(key: &VolumeKey) {
    let name = state().views.iter().find(|v| v.key == *key).map(|v| v.name.clone());
    let Some(name) = name else { return };
    state().write_after = Some(key.clone());
    stop_named(&name);
}

/// A view ended: if the window waited for it to write, and still shows that
/// volume, it reopens for writing.
pub fn write_when_free() {
    if !state().going.is_empty() || appwin::busy() {
        return;
    }
    let Some(key) = state().write_after.take() else { return };
    if with_app(|app| !app.can_write() && app.mount_key().as_ref() == Some(&key)) {
        appwin::set_write_mode(true);
    }
}

/// The same for every view, without touching the window (the program is
/// ending); waits for the stops that already run.
pub fn stop_all_silently() {
    // Side by side: each may wait for what it still has to write.
    let mut ending = Vec::new();
    let mut here = Vec::new();
    while let Some(view) = take_view(|_| true) {
        match stop_apart("rawfs-mount-exit", view, |view| {
            stop_view(view);
        }) {
            Ok(t) => ending.push(t),
            Err((view, e)) => {
                rawfscore::applog::error(&format!("a view is stopped without a thread: {e}"));
                here.push(view);
            }
        }
    }
    // Without a thread the program stops them itself: what is pending must
    // not be lost, and the notice says why it takes.
    if !here.is_empty() {
        let notice = closing_notice();
        pump(notice);
        for view in here {
            stop_view(*view);
        }
        // SAFETY: the window just made on this thread.
        unsafe { DestroyWindow(notice) };
    }
    // One that a dead device or shell holds longer than any stop takes is not
    // waited for.
    let began = std::time::Instant::now();
    let limit = winvfs::STOP_LIMIT + std::time::Duration::from_secs(10);
    let mut notice = None;
    while (ending.iter().any(|t| !t.is_finished()) || !state().going.is_empty()) && began.elapsed() < limit {
        // The main window is already hidden: a long wait is said.
        if notice.is_none() && began.elapsed() >= NOTICE_AFTER {
            notice = Some(closing_notice());
        }
        if let Some(hwnd) = notice {
            pump(hwnd);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if let Some(hwnd) = notice {
        // SAFETY: the window `closing_notice` made on this thread.
        unsafe { DestroyWindow(hwnd) };
    }
}

/// How long the program ends in silence before it says it is still at work.
const NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

const NOTICE_CLASS: &str = "RawFSManagerClosing";

/// The window that says the program is still ending.
fn closing_notice() -> HWND {
    let (wd, ht) = (theme::s(480), theme::s(110));
    shell::ensure_class(NOTICE_CLASS, Some(notice_proc));
    let hwnd = shell::create_popup(NOTICE_CLASS, rawfscore::APP_NAME, 0, wd, ht, null_mut());
    if !hwnd.is_null() {
        // SAFETY: plain calls on the window just made on this thread.
        unsafe {
            shell::place_centered(hwnd, null_mut(), wd, ht);
            theme::skin(hwnd);
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
        }
    }
    hwnd
}

/// Serves the messages of the notice only (and what other threads send).
fn pump(hwnd: HWND) {
    // SAFETY: `msg` is filled by the call before it is read.
    unsafe {
        let mut msg: MSG = core::mem::zeroed();
        while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn notice_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let paint = || {
        shell::paint_page(hwnd, |dc, _, pal, f, rc| {
            draw::shape(dc, Shape::Info, theme::s(20), theme::s(20), theme::s(28));
            let area = RECT { left: theme::s(62), top: theme::s(22), right: rc.right - theme::s(20), bottom: rc.bottom };
            theme::paragraph(dc, &appwin::tr("ui.mount_closing"), &area, f.lead, pal.ink);
        });
    };
    // SAFETY: called with the arguments of this window procedure. It cannot
    // be closed: the program ends by itself.
    unsafe { shell::page_proc((hwnd, msg, wp, lp), paint, || {}, |_, _| false) }
}

/// Opens the folder of the view `name`.
pub fn open_named(name: &str) {
    let root = state().views.iter().find(|v| v.name == name).map(|v| v.root.clone());
    if let Some(root) = root {
        open_folder(&root);
    }
}

fn open_folder(path: &str) {
    // Opening through the shell wants COM, and the thread may be the one that starts a view.
    let _apartment = shell::Apartment::enter();
    let verb = w("open");
    let file = w(path);
    // SAFETY: NUL-terminated strings that live through the call.
    unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}
