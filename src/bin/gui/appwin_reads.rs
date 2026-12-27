//! What the window thread waits for without freezing: reads of the volume and
//! the letting go of its locks.
use crate::running::{self, Op};
use std::sync::atomic::{AtomicBool, Ordering};
use super::*;


/// How long such a wait may take before the window starts to answer meanwhile.
pub(super) const READ_GRACE_MS: u32 = 120;

/// Runs `job` on a thread of its own, on what `input` gives once the thread
/// exists, and waits for it. A slow disk or helper does not freeze the
/// program: past a moment the window paints and takes its messages again, with
/// no input, until the job ends. `None` when there was no input or the job did
/// not end. Window thread only, with the state unlocked.
pub(super) fn wait_apart<T: Send + 'static, R: Send + 'static>(
    input: impl FnOnce() -> Option<T>,
    job: impl FnOnce(T) -> R + Send + 'static,
) -> Option<R> {
    wait_for(input, job, None)
}

/// [`wait_apart`]; with `give_up`, the user is asked about a wait that lasts
/// too long, and may leave the job behind: `give_up` is then set.
fn wait_for<T: Send + 'static, R: Send + 'static>(
    input: impl FnOnce() -> Option<T>,
    job: impl FnOnce(T) -> R + Send + 'static,
    give_up: Option<&AtomicBool>,
) -> Option<R> {
    use std::os::windows::io::AsRawHandle;
    let (give, take) = std::sync::mpsc::channel::<T>();
    let worker = std::thread::Builder::new()
        .spawn(move || take.recv().ok().map(job))
        .map_err(|e| rawfscore::applog::error(&format!("a thread could not be started: {e}")))
        .ok()?;
    let input = input()?;
    running::begin(Op::Read);
    let sent = give.send(input);
    let done = worker.as_raw_handle() as HANDLE;
    // SAFETY: the handle lives until `join`.
    let mut left = false;
    if sent.is_ok() && unsafe { WaitForSingleObject(done, READ_GRACE_MS) } != WAIT_OBJECT_0 {
        left = !answer_while(done, give_up.is_some());
    }
    let out = if left {
        if let Some(flag) = give_up {
            flag.store(true, Ordering::SeqCst);
        }
        // the thread stays with the device until that answers
        drop(worker);
        None
    } else {
        worker.join().ok().flatten()
    };
    running::end(Op::Read);
    out
}

/// Reads the volume apart from the window thread (see [`wait_apart`]) and
/// returns what it found. `None` when there is no volume to read, or it is in
/// use.
pub fn read_apart<R: Send + 'static>(read: impl FnOnce(&Target) -> R + Send + 'static) -> Option<R> {
    let mut lent = false;
    let gone = Arc::new(AtomicBool::new(false));
    let seen = gone.clone();
    let done = wait_for(
        || {
            let target = with_app(App::lend_for_read);
            lent = target.is_some();
            target
        },
        move |target| {
            let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&target)));
            // an engine that stopped half way is not used again
            let out = found.ok().map(|found| (target, found));
            if seen.load(Ordering::SeqCst) {
                // nobody waits any more: the engine is not touched again
                std::mem::forget(out);
                return None;
            }
            out
        },
        Some(&gone),
    );
    let (target, found) = done.flatten().unzip();
    if lent {
        if gone.load(Ordering::SeqCst) {
            with_app(|app| app.abandon_read());
            release_locks();
        } else {
            with_app(|app| app.end_read(target));
        }
    }
    found
}

/// Lets go of the locks of the volume just closed (the elevated helper is
/// asked, and may be busy).
pub(super) fn release_locks() {
    if wait_apart(|| Some(()), |()| rawfscore::volume_lock::release_all()).is_none() {
        rawfscore::volume_lock::release_all();
    }
}

/// Takes the locks of the volume with the view that writes it, so that the
/// window closing its volume does not let go of them.
pub fn keep_locks(source: rawfscore::app::MountSource) -> Option<rawfscore::app::MountSource> {
    wait_apart(
        || Some(source),
        |mut source| {
            source.keep_locks();
            source
        },
    )
}

/// How long a read may go unanswered before the user is asked about it.
const STUCK_MS: u32 = 30_000;

/// Keeps the windows painting until `done` is signalled. They take no input:
/// nothing may be started on a volume that is being read. False: with
/// `may_give_up`, the user chose to stop waiting. Without it the wait has no
/// end: only for jobs that never touch a device.
fn answer_while(done: HANDLE, may_give_up: bool) -> bool {
    let before = with_app(|app| app.status.clone());
    explain_wait();
    // SAFETY: windows and messages of this thread; `done` outlives the call.
    unsafe {
        let focus = GetFocus();
        let mut off = Vec::new();
        for window in [main_hwnd(), GetActiveWindow()] {
            if !window.is_null() && IsWindowEnabled(window) != 0 {
                EnableWindow(window, 0);
                off.push(window);
            }
        }
        let mut quit = None;
        let mut answered = true;
        let mut since = std::time::Instant::now();
        loop {
            let limit = if may_give_up {
                STUCK_MS.saturating_sub(since.elapsed().as_millis().min(u128::from(STUCK_MS)) as u32)
            } else {
                INFINITE
            };
            let woke = MsgWaitForMultipleObjectsEx(1, &done, limit, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            if may_give_up && since.elapsed().as_millis() >= u128::from(STUCK_MS) && woke != WAIT_OBJECT_0 {
                let stop = crate::msgbox::confirm(&tr("ui.read_stuck"));
                if WaitForSingleObject(done, 0) == WAIT_OBJECT_0 {
                    break;
                }
                if stop {
                    answered = false;
                    break;
                }
                // the box gave the window its input back
                for &window in &off {
                    EnableWindow(window, 0);
                }
                since = std::time::Instant::now();
                continue;
            }
            if woke == windows_sys::Win32::Foundation::WAIT_TIMEOUT {
                continue;
            }
            if woke != WAIT_OBJECT_0 + 1 {
                break;
            }
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    quit = Some(msg.wParam);
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        for window in off {
            EnableWindow(window, 1);
        }
        if !focus.is_null() {
            SetFocus(focus);
        }
        if let Some(code) = quit {
            PostQuitMessage(code as i32);
        }
        with_app(|app| app.status = before);
        status_refresh();
        answered
    }
}

/// Changes folder.
pub fn navigate(step: Step) {
    if let Some((cwd, path)) = with_app(|app| app.folder_after(step))
        && let Some(listed) = read_apart(move |volume| volume.as_fs().list(&path))
    {
        with_app(|app| app.arrive(cwd, listed));
    }
    refresh_views();
}
