//! Drags between two instances of the program (the part with the window
//! system; the protocol is `rawfscore::handoff`).
//!
//! Every instance listens on a pipe named after its process. The one that
//! drags asks `dragtarget` what is under the cursor when the button is
//! released; a window of another instance gets the entries through that pipe.
//! The receiving instance asks the user, then imports straight from the pipe.
use crate::running::{self, Op};
use rawfscore::sync_util::unpoisoned;
use crate::appwin;
use crate::dragout::dlog;
use core::ffi::c_void;
use core::ptr::null_mut;
use rawfscore::LogKind;
use rawfscore::app::DragSource;
use rawfscore::fs_core::human_bytes;
use rawfscore::handoff::Told;
use rawfscore::handoff::{self, Header, Item, Outcome};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use rawfscore::app::Progress;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::cell::Cell;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, GetWindowThreadProcessId, IsIconic, PostMessageW, SW_RESTORE,
    SetForegroundWindow, ShowWindow,
};

/// A hand-over that arrived and waits for the window to decide.
pub struct Arrived {
    pub header: Header,
    pub stream: File,
}

/// What this part of the program shares between its threads.
struct Global {
    /// One at a time: a second one that arrives meanwhile is refused.
    waiting: Mutex<Option<Arrived>>,
    /// What the progress window of the hand-over going out follows, from the
    /// moment the other instance said yes until the window picks it up.
    shared: Mutex<Option<Arc<Progress>>>,
    /// A second handle of the pipe of the hand-over being taken in.
    taking: Mutex<Option<File>>,
}

static GLOBAL: Global = Global {
    waiting: Mutex::new(None),
    shared: Mutex::new(None),
    taking: Mutex::new(None),
};

/// True while a hand-over goes out.
pub fn sending() -> bool {
    running::on(Op::Send)
}

/// The progress of the hand-over that was accepted (the window thread opens
/// the progress window with it).
pub fn take_shared() -> Option<Arc<Progress>> {
    unpoisoned(&GLOBAL.shared).take()
}

/// The hand-over the window was told about.
pub fn take() -> Option<Arrived> {
    unpoisoned(&GLOBAL.waiting).take()
}

/// The process of the window `hwnd`.
pub fn pid_of(hwnd: *mut c_void) -> u32 {
    let mut pid = 0u32;
    // SAFETY: a window handle and a variable of ours.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid
}

/// Whether `pid` is this process.
pub fn is_me(pid: u32) -> bool {
    // SAFETY: no arguments.
    pid == unsafe { GetCurrentProcessId() }
}

// ---- the pipe of this instance ----------------------------------------------

/// Starts listening on the pipe of this instance, on a thread of its own.
pub fn listen() {
    let spawned = std::thread::Builder::new()
        .name("pipe".into())
        .spawn(serve);
    if spawned.is_err() {
        dlog("hand-over: the pipe thread could not start");
    }
}

fn serve() {
    // SAFETY: plain pipe calls; each connected handle goes to one `File`.
    unsafe {
        let name = crate::util::w(&handoff::pipe_name(GetCurrentProcessId()));
        let mut first = true;
        loop {
            // The first instance must be the first: no other process owns
            // the name. The default security keeps out what runs at a lower
            // level, and no remote client is let in.
            let flags = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
            let pipe = CreateNamedPipeW(
                name.as_ptr(),
                flags,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                256 * 1024,
                256 * 1024,
                0,
                null_mut(),
            );
            if pipe == INVALID_HANDLE_VALUE {
                dlog(&format!("hand-over: no pipe, error {}", GetLastError()));
                return;
            }
            if first {
                dlog("hand-over: listening for drags from another instance");
            }
            first = false;
            let connected = ConnectNamedPipe(pipe, null_mut()) != 0
                || GetLastError() == ERROR_PIPE_CONNECTED;
            if !connected {
                CloseHandle(pipe);
                continue;
            }
            let file = File::from_raw_handle(pipe);
            // The header is read on a thread per connection: one that says
            // nothing does not stop the next from being served.
            let _ = std::thread::Builder::new()
                .name("hand-over".into())
                .spawn(move || arrived(file));
        }
    }
}

/// The longest another instance takes to say what it drags.
const HEADER_WAIT: Duration = Duration::from_secs(10);

/// A pipe read that gives up at `deadline`: it only asks for what has arrived.
struct Timed<'a> {
    file: &'a File,
    deadline: Instant,
}

impl std::io::Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let mut there = 0u32;
            // SAFETY: a live pipe handle; only the count is asked for.
            let ok = unsafe {
                PeekNamedPipe(self.file.as_raw_handle(), null_mut(), 0, null_mut(), &mut there, null_mut())
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if there > 0 {
                let n = buf.len().min(there as usize);
                return self.file.read(&mut buf[..n]);
            }
            if Instant::now() >= self.deadline {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn arrived(mut file: File) {
    let timed = &mut Timed { file: &file, deadline: Instant::now() + HEADER_WAIT };
    let header = match handoff::read_header(timed) {
        Ok(h) => h,
        Err(e) => {
            dlog(&format!("hand-over: a connection that is not a drag: {e}"));
            return;
        }
    };
    {
        let mut slot = unpoisoned(&GLOBAL.waiting);
        if slot.is_some() {
            dlog("hand-over: refused, another one is waiting");
            let _ = handoff::answer(&mut file, false);
            return;
        }
        dlog(&format!(
            "hand-over: arrived with {} entries",
            header.items.len()
        ));
        *slot = Some(Arrived { header, stream: file });
    }
    // SAFETY: a message to our own main window.
    if unsafe { PostMessageW(appwin::main_hwnd(), appwin::WM_HANDOFF, 0, 0) } == 0 {
        // Nobody will take it: the slot must not stay taken.
        if let Some(mut lost) = unpoisoned(&GLOBAL.waiting).take() {
            let _ = handoff::answer(&mut lost.stream, false);
        }
    }
}

// ---- "still here" while the user here is asked ------------------------------

/// How often the source is told that this side still waits for its user.
const BEAT_EVERY: Duration = Duration::from_secs(5);

/// The pipe of the hand-over being taken in, as the import reads it.
pub struct Incoming(File);

impl Incoming {
    pub fn new(file: File) -> Incoming {
        *unpoisoned(&GLOBAL.taking) = file.try_clone().ok();
        Incoming(file)
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // the source sees the pipe close only when every handle is closed
        unpoisoned(&GLOBAL.taking).take();
    }
}

impl std::io::Read for Incoming {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl std::io::Write for Incoming {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// While the value lives, the source of the hand-over being taken in (if any)
/// hears from this side. For the thread that waits for the user: it must not
/// use the pipe meanwhile.
pub struct Beating(Option<(Sender<()>, JoinHandle<()>)>);

pub fn beating() -> Beating {
    let Some(mut pipe) = unpoisoned(&GLOBAL.taking).as_ref().and_then(|f| f.try_clone().ok()) else {
        return Beating(None);
    };
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::Builder::new().name("hand-over-beat".into()).spawn(move || {
        while stopped.recv_timeout(BEAT_EVERY) == Err(RecvTimeoutError::Timeout) {
            if pipe.write_all(&[handoff::STILL_HERE]).is_err() {
                break;
            }
        }
    });
    Beating(thread.ok().map(|t| (stop, t)))
}

impl Drop for Beating {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.0.take() {
            drop(stop);
            let _ = thread.join();
        }
    }
}

// ---- dragging to another instance ---------------------------------------------

/// Opens the pipe of the instance running as process `pid`.
fn connect(pid: u32) -> std::io::Result<File> {
    let name = handoff::pipe_name(pid);
    let mut tries = 0;
    loop {
        match OpenOptions::new().read(true).write(true).open(&name) {
            Ok(f) => {
                let mut server = 0u32;
                // SAFETY: the handle of the open pipe and a variable of ours.
                if unsafe { GetNamedPipeServerProcessId(f.as_raw_handle(), &mut server) } == 0 || server != pid {
                    return Err(std::io::Error::other("the pipe is not of that instance"));
                }
                return Ok(f);
            }
            // All instances are connected for a moment.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Brings the main window to the front (restoring it if minimized), so the
/// question about what arrived is seen. The sending instance allowed it.
pub fn bring_forward() {
    let hwnd = appwin::main_hwnd();
    // SAFETY: calls on our own main window.
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
}

/// The entries named, dragged out of the folder on screen and let go over a
/// window of the instance `pid` at the screen point `(x, y)`.
pub fn hand_over(names: &[String], pid: u32, x: i32, y: i32) {
    if appwin::refuse_busy() {
        return;
    }
    let Some(source) = appwin::with_app(|app| app.drag_source(names)) else {
        return;
    };
    dlog(&format!("handing {} entries over to another instance", names.len()));
    // The other instance may take the front for its question.
    // SAFETY: a plain call; this process owns the foreground right now.
    unsafe { AllowSetForegroundWindow(pid) };
    running::set(Op::Send, true);
    let shared = Arc::new(Progress::default());
    let what = names.first().cloned().unwrap_or_default();
    let job = {
        let shared = shared.clone();
        move || run(source, pid, x, y, &shared)
    };
    if !crate::util::spawn_job(job, move |result| {
        let outcome = result.unwrap_or_else(|| Outcome::Failed("internal error".into()));
        let (files, bytes) = (shared.files_done.load(Relaxed), shared.done.load(Relaxed));
        dlog(&format!("hand-over ended: {outcome:?}, {files} files, {bytes} bytes"));
        // Down first: a panic in what follows must not leave the program busy.
        running::set(Op::Send, false);
        appwin::with_app(|app| match outcome {
            Outcome::Done => {
                let size = human_bytes(bytes);
                let line = app.say("ui.log_drag_ok", &[&files, &size]);
                app.push_log(LogKind::Ok, line);
            }
            Outcome::Cancelled | Outcome::Refused => {
                let line = app.ui.lang.tr("ui.log_drag_cancel");
                app.push_log(LogKind::Info, line);
            }
            Outcome::Ended => {
                let line = app.ui.lang.tr("ui.log_drag_ended");
                app.push_log(LogKind::Info, line);
            }
            Outcome::Failed(why) => {
                let why = app.ui.lang.shown(&why);
                app.status = app.say("ui.drag_read", &[&what, &why]);
                let line = app.status.clone();
                app.push_log(LogKind::Err, line);
            }
        });
        // SAFETY: a message to our own main window; it closes the window of
        // the progress, if one was opened.
        unsafe { PostMessageW(appwin::main_hwnd(), appwin::WM_EXTRACT_DONE, crate::progress::id_of(&shared), 0) };
    }) {
        running::set(Op::Send, false);
    }
}

fn run(
    mut source: DragSource,
    pid: u32,
    x: i32,
    y: i32,
    shared: &Arc<Progress>,
) -> Outcome {
    let (items, skipped) = match source.list() {
        Ok(found) => found,
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    if skipped > 0 {
        appwin::with_app(|app| {
            let line = app.say("ui.drag_skipped", &[&skipped]);
            app.push_log(LogKind::Info, line);
        });
    }
    shared
        .files_total
        .store(items.iter().filter(|i| !i.is_dir).count() as u64, Relaxed);
    shared.total.store(items.iter().fold(0, |a, i| a.saturating_add(i.size)), Relaxed);
    let header = Header {
        x,
        y,
        items: items
            .iter()
            .map(|i| Item {
                path: i.name.as_str().into(),
                is_dir: i.is_dir,
                size: i.size,
            })
            .collect(),
    };
    let mut pipe = match connect(pid) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    // Until the other side accepts there is no window here to cancel with,
    // so that wait has an end.
    let accepted = Cell::new(false);
    let asked = Instant::now();
    let unanswered = || !accepted.get() && asked.elapsed() > ACCEPT_WAIT;
    let silent = Cell::new(false);
    let outcome = handoff::send(
        &mut pipe,
        &header,
        |index, offset, buf| {
            let item = items.get(index).ok_or("the hand-over asked for a file it does not have")?;
            shared.set_current(&item.src);
            source.read(&item.src, offset, buf).map_err(|e| e.to_string())
        },
        || shared.cancelled(),
        |told| match told {
            Told::Bytes(n) => {
                shared.done.fetch_add(n, Relaxed);
            }
            Told::Accepted => {
                accepted.set(true);
                // The user over there said yes and decided about the first
                // file (a name already taken is asked there): now the
                // progress window opens.
                *unpoisoned(&GLOBAL.shared) = Some(shared.clone());
                // SAFETY: a message to our own main window.
                unsafe { PostMessageW(appwin::main_hwnd(), appwin::WM_HANDOFF_SENDING, 0, 0) };
            }
            Told::File(_, true) => {
                shared.files_done.fetch_add(1, Relaxed);
            }
            // Left out over there: it is no longer part of the work.
            Told::File(index, false) => {
                // never below zero, whatever the other side reports
                let size = items.get(index).map_or(0, |i| i.size);
                let _ = shared.files_total.try_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)));
                let _ = shared.total.try_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(size)));
            }
        },
        |pipe| {
            let began = Instant::now();
            wait_readable(pipe, || {
                // after the yes, the other side says it is there while it
                // asks its user: a long silence means it is stuck
                if accepted.get() && began.elapsed() > SILENCE_WAIT {
                    silent.set(true);
                }
                shared.cancelled() || unanswered() || silent.get()
            })
        },
    );
    if matches!(outcome, Outcome::Cancelled) && !shared.cancelled() && (unanswered() || silent.get()) {
        return Outcome::Failed("the other window did not answer".into());
    }
    outcome
}

/// How long the other instance's user has to answer about a drop.
const ACCEPT_WAIT: Duration = Duration::from_secs(10 * 60);

/// How long the other instance may say nothing once it said yes (it may be
/// writing a large file out to a slow disk).
const SILENCE_WAIT: Duration = Duration::from_secs(10 * 60);

/// Waits until the pipe has something to read (or broke, which the read then
/// reports); false when `stop` says so first. The other side may be asking its
/// user, for as long as that takes.
fn wait_readable(pipe: &File, stop: impl Fn() -> bool) -> bool {
    loop {
        if stop() {
            return false;
        }
        let mut available = 0u32;
        // SAFETY: the handle of the open pipe; only the count is written.
        let ok = unsafe {
            PeekNamedPipe(pipe.as_raw_handle(), null_mut(), 0, null_mut(), &mut available, null_mut())
        };
        if ok == 0 || available > 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
