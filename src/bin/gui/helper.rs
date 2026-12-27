//! The elevated helper and the program's link to it (Windows).
//!
//! The window runs without Administrator rights, so that Windows lets
//! Explorer, browsers and mail clients drop things on it. When a physical
//! disk has to be opened, this module starts a second copy of the program
//! with Administrator rights (`--helper`). The helper opens the disk, locks
//! and dismounts its volumes, and duplicates the open handle into the
//! program, which then reads and writes through it directly. Nothing but
//! requests travels through the pipe.
//!
//! Safety of the pipe: its name is random and known only to the two
//! processes; its security descriptor lets in the program's user alone; the
//! helper takes the first connection only if it comes from the process that
//! started it, the program checks that the other end is the process it
//! started, and the helper ends when the program ends.

use rawfscore::sync_util::unpoisoned;
use crate::appwin;
use crate::dragout::dlog;
use core::ptr::{null, null_mut};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MSG, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, QS_SENDMESSAGE,
};
use rawfscore::broker::Broker;
use rawfscore::helper_proto::{self as proto, Failure, Handler, Reply, Request};
use rawfscore::volume_lock::{self, LockFail};
use std::fs::File;
use std::io::{Read, Write};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_CANCELLED, ERROR_PIPE_CONNECTED,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    ExitProcess, GetCurrentProcess, GetCurrentProcessId, INFINITE, OpenProcess,
    PROCESS_DUP_HANDLE, TerminateProcess, WaitForSingleObject,
};

/// The word on the command line that makes the program the helper.
pub const FLAG: &str = "--helper";

const SYNCHRONIZE: u32 = 0x0010_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PIPE_BUSY: u32 = 231;

/// A random 128-bit number as hex; `None` when the system generator fails (a guessable pipe name
/// must not be used).
fn random_hex() -> Option<String> {
    let mut b = [0u8; 16];
    // SAFETY: a buffer with its length; the system generator.
    let status = unsafe { BCryptGenRandom(null_mut(), b.as_mut_ptr(), 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    (status == 0).then(|| b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Devices the helper opens: a physical disk, a drive letter or a volume.
fn allowed_device(path: &str) -> bool {
    let p = path.trim().replace('/', "\\").to_ascii_lowercase();
    let Some(rest) = p.strip_prefix("\\\\.\\").or_else(|| p.strip_prefix("\\\\?\\")) else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if let Some(n) = rest.strip_prefix("physicaldrive") {
        return digits(n);
    }
    let r = rest.trim_end_matches('\\');
    (r.len() == 2 && r.as_bytes()[0].is_ascii_alphabetic() && r.ends_with(':'))
        || r
            .strip_prefix("volume{")
            .and_then(|g| g.strip_suffix('}'))
            .is_some_and(|g| !g.is_empty() && g.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'))
}

// ---------------------------------------------------------------- helper side

struct Serving {
    /// The program that started the helper, opened for duplicating handles.
    parent: HANDLE,
}

fn failure(e: &io::Error) -> Failure {
    Failure::Io(e.raw_os_error().unwrap_or(0), e.to_string())
}

impl Handler for Serving {
    fn open(&mut self, path: &str, write: bool) -> Result<u64, Failure> {
        if !allowed_device(path) {
            return Err(Failure::Io(5, "not a disk or volume".into()));
        }
        let file = rawfscore::disk::open_device_direct(path, write).map_err(|e| failure(&e))?;
        let mut out: HANDLE = null_mut();
        // SAFETY: both process handles are valid; the copy goes to the program.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                file.as_raw_handle() as HANDLE,
                self.parent,
                &mut out,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            // SAFETY: plain call.
            return Err(Failure::Io(unsafe { GetLastError() } as i32, "handle not passed".into()));
        }
        // Our copy closes here; the lock of a volume stays with the file
        // object, which the program's copy keeps open.
        drop(file);
        Ok(out as u64)
    }

    fn acquire(&mut self, path: &str, base: u64, len: u64) -> Result<u64, Failure> {
        if !allowed_device(path) {
            return Err(Failure::Lock(LockFail::Access(path.to_string())));
        }
        volume_lock::acquire(path, base, len)
            .map(|n| n as u64)
            .map_err(Failure::Lock)
    }

    fn release_all(&mut self) {
        volume_lock::release_all();
    }

    fn held_names(&mut self) -> Vec<String> {
        volume_lock::held_names()
    }

    fn detach(&mut self) -> u64 {
        volume_lock::detach()
    }

    fn release_detached(&mut self, id: u64) {
        volume_lock::release_detached(id);
    }
}

/// The helper: serves the program that started it until that one ends.
/// Returns the exit code.
pub fn run(args: &[String]) -> i32 {
    // `--helper <pipe> <parent process> <user SID> <secret>`
    let (Some(pipe), Some(parent), Some(sid), Some(secret)) = (
        args.first(),
        args.get(1).and_then(|p| p.parse::<u32>().ok()),
        args.get(2),
        args.get(3),
    ) else {
        return 2;
    };
    // SAFETY: plain Win32 calls; every handle is closed or kept for the life
    // of the process.
    unsafe {
        let process = OpenProcess(PROCESS_DUP_HANDLE | SYNCHRONIZE, 0, parent);
        if process.is_null() {
            return 3;
        }
        // The helper goes when the program that started it goes, and with it
        // the volumes it holds locked.
        let watched = process as usize;
        let watchdog = std::thread::Builder::new().name("parent".into()).spawn(move || {
            WaitForSingleObject(watched as HANDLE, INFINITE);
            ExitProcess(0);
        });
        // Without it the helper could outlive the program, volumes locked.
        if watchdog.is_err() {
            return 7;
        }
        let sddl = crate::util::w(&format!(
            "D:(A;;GRGW;;;{sid})(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;ME)"
        ));
        let mut descriptor: *mut core::ffi::c_void = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return 4;
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let name = crate::util::w(pipe);
        let handle = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64 * 1024,
            64 * 1024,
            0,
            &attributes,
        );
        LocalFree(descriptor);
        if handle == INVALID_HANDLE_VALUE {
            return 5;
        }
        let connected = ConnectNamedPipe(handle, null_mut()) != 0
            || GetLastError() == ERROR_PIPE_CONNECTED;
        let mut client = 0u32;
        if !connected
            || GetNamedPipeClientProcessId(handle, &mut client) == 0
            || client != parent
        {
            CloseHandle(handle);
            return 6;
        }
        let mut stream = File::from_raw_handle(handle);
        // The program says the secret it gave on the command line first.
        let mut said = vec![0u8; secret.len()];
        if stream.read_exact(&mut said).is_err() || said != secret.as_bytes() {
            return 6;
        }
        let _ = proto::serve(&mut stream, &mut Serving { parent: process });
    }
    0
}

// ---------------------------------------------------------------- program side

/// The pipe of a helper and the secret that opens the talk with it.
struct Pipe {
    name: String,
    secret: String,
}

/// What this part of the program shares between its threads.
struct Global {
    /// The pipe and process of the helper being started (for the program's
    /// worker threads, which wait while the window asks the user and starts it).
    started: Mutex<Option<(Pipe, usize, u32)>>,
    process: AtomicUsize,
    /// Whether the helper is connected right now.
    active: AtomicBool,
}

static GLOBAL: Global = Global {
    started: Mutex::new(None),
    process: AtomicUsize::new(0),
    active: AtomicBool::new(false),
};
/// True while the elevated helper serves this program (kept in step with
/// the pipe, so that it can be asked from any thread without waiting).
pub fn active() -> bool {
    GLOBAL.active.load(Relaxed)
}

/// Runs on the window's thread: explains why Administrator rights are
/// needed, starts the helper (the UAC prompt) and says so when the user
/// declines. Returns whether the helper was started.
pub fn start_on_window() -> bool {
    if !crate::msgbox::confirm(&appwin::tr("ui.helper_ask")) {
        crate::msgbox::info(crate::draw::Shape::Warn, &appwin::tr("ui.helper_denied"));
        return false;
    }
    // SAFETY: plain calls.
    let Some(sid) = rawfscore::elevate::user_sid() else {
        let why = "the user of this process is unknown";
        crate::msgbox::info(
            crate::draw::Shape::Warn,
            &appwin::tr("ui.helper_failed").replace("{0}", why),
        );
        return false;
    };
    let Some(random) = random_hex() else {
        crate::msgbox::info(
            crate::draw::Shape::Warn,
            &appwin::tr("ui.helper_failed").replace("{0}", "no random number"),
        );
        return false;
    };
    let Some(secret) = random_hex() else {
        crate::msgbox::info(
            crate::draw::Shape::Warn,
            &appwin::tr("ui.helper_failed").replace("{0}", "no random number"),
        );
        return false;
    };
    let pipe = format!("\\\\.\\pipe\\RawFSManager-helper-{random}");
    // SAFETY: plain call.
    let me = unsafe { GetCurrentProcessId() };
    let args = format!("{FLAG} {pipe} {me} {sid} {secret}");
    match rawfscore::elevate::start_elevated(&args) {
        Ok((process, pid)) => {
            dlog(&format!("helper: started (process {pid})"));
            if let Some((_, old, _)) = unpoisoned(&GLOBAL.started).replace((Pipe { name: pipe, secret }, process, pid)) {
                // A helper that was never connected to: no one else will.
                end_process(old as HANDLE);
            }
            true
        }
        Err(code) if code == ERROR_CANCELLED => {
            dlog("helper: the user declined the elevation");
            crate::msgbox::info(crate::draw::Shape::Warn, &appwin::tr("ui.helper_denied"));
            false
        }
        Err(code) => {
            dlog(&format!("helper: could not start, error {code}"));
            crate::msgbox::info(
                crate::draw::Shape::Warn,
                &appwin::tr("ui.helper_failed").replace("{0}", &format!("error {code}")),
            );
            false
        }
    }
}

/// Connects to the helper that `start_on_window` started. A helper that
/// cannot be connected to is ended: it would wait for ever.
fn connect() -> io::Result<File> {
    open_pipe().inspect_err(|_| end_helper())
}

fn open_pipe() -> io::Result<File> {
    let started = unpoisoned(&GLOBAL.started).take();
    let Some((pipe, process, pid)) = started else {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    };
    let old = GLOBAL.process.swap(process, Relaxed) as HANDLE;
    if !old.is_null() {
        // SAFETY: the handle of an earlier helper that is gone; closed once.
        unsafe { CloseHandle(old) };
    }
    let name = crate::util::w(&pipe.name);
    // 30 seconds; the window thread, which cannot paint meanwhile, gives up
    // sooner
    let tries = if on_window_thread() { WINDOW_WAIT.as_millis() / 100 } else { 300 };
    for _ in 0..tries {
        // SAFETY: plain calls; a connected handle goes to one `File`.
        unsafe {
            let h = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null_mut(),
                OPEN_EXISTING,
                0,
                null_mut(),
            );
            if h != INVALID_HANDLE_VALUE {
                let mut server = 0u32;
                if GetNamedPipeServerProcessId(h, &mut server) == 0 || server != pid {
                    CloseHandle(h);
                    return Err(io::Error::other("the pipe is not the helper's"));
                }
                let mut file = File::from_raw_handle(h);
                file.write_all(pipe.secret.as_bytes())?;
                return Ok(file);
            }
            let e = GetLastError();
            if e != ERROR_FILE_NOT_FOUND && e != ERROR_PIPE_BUSY {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            if WaitForSingleObject(process as HANDLE, 0) == 0 {
                return Err(io::Error::other("the helper ended before it connected"));
            }
        }
        pause(std::time::Duration::from_millis(100));
    }
    Err(io::Error::other("the helper did not answer"))
}

/// The start of the helper under way; its end wakes whoever waits for it.
struct Starting<'a>(&'a Link);

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.0.starting.store(false, Relaxed);
        self.0.started.notify_all();
    }
}

/// The program's link to its helper.
pub struct Link {
    conn: Mutex<Option<File>>,
    /// A thread is having the window start the helper (read and written with
    /// `conn` locked), so that there is never a second prompt at once.
    starting: AtomicBool,
    /// Signalled when that start ends, however it ends.
    started: Condvar,
    /// Starts that failed: whoever waited for one of them fails too.
    failed: AtomicUsize,
}

impl Link {
    pub fn new() -> Link {
        Link {
            conn: Mutex::new(None),
            starting: AtomicBool::new(false),
            started: Condvar::new(),
            failed: AtomicUsize::new(0),
        }
    }

    /// Makes sure the helper runs and the pipe is connected. The lock is not
    /// held while the window starts the helper.
    fn ensure<'a>(&'a self, mut conn: MutexGuard<'a, Option<File>>) -> io::Result<MutexGuard<'a, Option<File>>> {
        let failed_before = self.failed.load(Relaxed);
        while conn.is_none() && self.starting.load(Relaxed) {
            // the window must not wait for a start that waits for the window
            if on_window_thread() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            conn = self.started.wait(conn).unwrap_or_else(PoisonError::into_inner);
        }
        if conn.is_some() {
            return Ok(conn);
        }
        // the start this one waited for failed: no second prompt for the same
        if self.failed.load(Relaxed) != failed_before {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.starting.store(true, Relaxed);
        drop(conn);
        // Cleared however this ends, so that nobody waits for ever.
        let starting = Starting(self);
        // The window asks the user and starts the helper; this thread waits
        // for it (it may be the window's own thread).
        // SAFETY: a message to our own main window.
        let asked = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                appwin::main_hwnd(),
                appwin::WM_HELPER_START,
                0,
                0,
            )
        };
        let pipe = if asked == 0 { Err(io::Error::from(io::ErrorKind::PermissionDenied)) } else { connect() };
        let mut conn = unpoisoned(&self.conn);
        if pipe.is_err() {
            self.failed.fetch_add(1, Relaxed);
        }
        drop(starting);
        *conn = Some(pipe?);
        GLOBAL.active.store(true, Relaxed);
        Ok(conn)
    }

    /// The connection, for the window thread: it does not wait long for
    /// another thread's request.
    fn soon(&self) -> io::Result<MutexGuard<'_, Option<File>>> {
        let began = std::time::Instant::now();
        loop {
            match self.conn.try_lock() {
                Ok(c) => return Ok(c),
                Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) if began.elapsed() < WINDOW_WAIT => {
                    pause(std::time::Duration::from_millis(20));
                }
                Err(std::sync::TryLockError::WouldBlock) => return Err(io::ErrorKind::WouldBlock.into()),
            }
        }
    }

    fn call(&self, q: &Request) -> io::Result<Reply> {
        let conn = match self.conn.try_lock() {
            Ok(c) => c,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if on_window_thread() => self.soon()?,
            Err(std::sync::TryLockError::WouldBlock) => unpoisoned(&self.conn),
        };
        let mut conn = self.ensure(conn)?;
        let Some(stream) = conn.take() else {
            return Err(io::Error::from(io::ErrorKind::NotConnected));
        };
        match exchange(stream, q) {
            Ok((stream, r)) => {
                *conn = Some(stream);
                Ok(r)
            }
            Err(e) => {
                // The helper is gone: the next request starts another.
                GLOBAL.active.store(false, Relaxed);
                Err(e)
            }
        }
    }
}

/// Longest the window thread waits for the connection.
const WINDOW_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Longest wait for the helper's answer: locking the volumes of a disk takes
/// seconds at most.
const ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// One request and its answer. A helper that does not answer (a disk that
/// hangs) is given up on, with its connection, so that no caller waits for
/// ever.
fn exchange(mut stream: File, q: &Request) -> io::Result<(File, Reply)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let q = q.clone();
    std::thread::Builder::new().name("helper-call".into()).spawn(move || {
        let answer = proto::call(&mut stream, &q);
        let _ = tx.send(answer.map(|r| (stream, r)));
    })?;
    rx.recv_timeout(ANSWER_WAIT).unwrap_or_else(|e| {
        // A helper that stayed would keep its locks, and the next one could
        // not take them.
        end_helper();
        Err(match e {
            std::sync::mpsc::RecvTimeoutError::Timeout => {
                io::Error::new(io::ErrorKind::TimedOut, "the helper did not answer")
            }
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                io::Error::other("the request to the helper stopped before an answer")
            }
        })
    })
}

/// Ends the helper that stopped answering.
fn end_helper() {
    let process = GLOBAL.process.swap(0, Relaxed) as HANDLE;
    if !process.is_null() {
        end_process(process);
    }
}

/// Ends a helper and closes its handle.
fn end_process(process: HANDLE) {
    // SAFETY: the handle of a helper this program started, taken out of where
    // it was kept so that it is closed once.
    unsafe {
        if TerminateProcess(process, 1) == 0 {
            dlog(&format!("helper: could not be ended, error {}", GetLastError()));
        }
        CloseHandle(process);
    }
}

fn on_window_thread() -> bool {
    // SAFETY: plain queries; a window handle that is gone gives thread 0.
    unsafe {
        windows_sys::Win32::System::Threading::GetCurrentThreadId()
            == windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(appwin::main_hwnd(), null_mut())
    }
}

/// Waits `time`. The window thread, while no thread holds the app, goes on
/// answering the messages other threads send it (the question about the
/// helper, a parent disk to confirm), which would otherwise wait with it.
fn pause(time: std::time::Duration) {
    if !(on_window_thread() && appwin::app_free()) {
        std::thread::sleep(time);
        return;
    }
    let began = std::time::Instant::now();
    while let Some(left) = time.checked_sub(began.elapsed()).filter(|l| !l.is_zero()) {
        // SAFETY: no handles are waited for; `msg` outlives the call, which
        // delivers the sent messages and takes nothing from the queue.
        unsafe {
            MsgWaitForMultipleObjectsEx(0, null(), left.as_millis() as u32, QS_SENDMESSAGE, 0);
            let mut msg: MSG = std::mem::zeroed();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
        }
    }
}

fn unexpected() -> io::Error {
    io::Error::other("unexpected answer from the helper")
}

impl Broker for Link {
    fn connected(&self) -> bool {
        // Not the lock of the pipe: the window must not wait for a request
        // another thread has in flight.
        active()
    }

    fn connect(&self) -> bool {
        // A pipe another thread is using is not waited for. A start another
        // thread asked for is refused to the window thread by `ensure`.
        let conn = match self.conn.try_lock() {
            Ok(c) => c,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return active(),
        };
        self.ensure(conn).is_ok()
    }

    fn open(&self, path: &str, write: bool) -> io::Result<File> {
        match self.call(&Request::Open { path: path.to_string(), write })? {
            // SAFETY: the helper duplicated a handle into this process for us.
            Reply::Handle(h) => Ok(unsafe { File::from_raw_handle(h as usize as HANDLE) }),
            Reply::Fail(f) => Err(proto::io_error(f)),
            _ => Err(unexpected()),
        }
    }

    fn acquire(&self, path: &str, base: u64, len: u64) -> Result<usize, LockFail> {
        let q = Request::Acquire { path: path.to_string(), base, len };
        match self.call(&q) {
            Ok(Reply::Count(n)) => Ok(n as usize),
            Ok(Reply::Fail(Failure::Lock(l))) => Err(l),
            Ok(Reply::Fail(f)) => Err(LockFail::Other(path.to_string(), proto::io_error(f).to_string())),
            Ok(_) => Err(LockFail::Other(path.to_string(), unexpected().to_string())),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                Err(LockFail::Access(path.to_string()))
            }
            Err(e) => Err(LockFail::Other(path.to_string(), e.to_string())),
        }
    }

    fn release_all(&self) {
        // Nothing is held (and nobody to ask) while there is no helper.
        if active() {
            let _ = self.call(&Request::ReleaseAll);
        }
    }

    fn detach(&self) -> Option<u64> {
        if !active() {
            return None;
        }
        match self.call(&Request::Detach) {
            Ok(Reply::Count(n)) => Some(n),
            _ => None,
        }
    }

    fn release_detached(&self, id: u64) {
        if active() {
            let _ = self.call(&Request::ReleaseDetached(id));
        }
    }

    fn held_names(&self) -> Vec<String> {
        if !active() {
            return Vec::new();
        }
        match self.call(&Request::HeldNames) {
            Ok(Reply::Names(v)) => v,
            _ => Vec::new(),
        }
    }
}

/// Installs the link at program start.
pub fn install() {
    rawfscore::broker::install(Box::new(Link::new()));
}
