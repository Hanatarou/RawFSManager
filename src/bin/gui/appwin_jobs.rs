//! The worker thread: the jobs it takes and the questions it puts to the window.
use crate::running::{self, Op};
use super::*;

/// One blocking job of the worker.
pub enum Job {
    /// Opens (or re-opens) the current source path.
    Open,
    EnumDisks,
    /// Starts the elevated helper (after asking, unless it runs) and lists
    /// the disks.
    Elevate,
    Preview(usize),
    Import(String, String),
    /// Files and folders dropped on the window.
    ImportMany(Vec<String>),
    /// The same into a folder of the volume (a folder row).
    ImportTo(Vec<String>, String),
    /// Entries another instance of the program hands over through its pipe.
    ImportVirtual(Box<rawfscore::app::VirtualImport>),
    Mkdir(String),
    /// Delete these entries of the folder on screen (by name).
    DeleteMany(Vec<String>),
    Verify,
    /// Rename, links, permissions, marks, attributes, comparison.
    Change(TaskOp),
    /// Unlocks an encrypted part with the typed secret.
    Unlock { part: String, secret: String },
    /// Gives the further device the open volume asked for.
    AddDevice(String),
}

pub(super) type Queued = (Job, Option<Arc<rawfscore::app::Progress>>);
pub(super) static JOBS_TX: OnceLock<std::sync::mpsc::Sender<Queued>> = OnceLock::new();

pub fn send_job(job: Job) {
    // The progress the job shows, and whether the volume is about to be
    // written or reopened.
    let (kind, touches) = match &job {
        Job::Import(..) => (Some(progress::Kind::ImportOne), true),
        Job::ImportMany(_) | Job::ImportTo(..) | Job::ImportVirtual(_) => (Some(progress::Kind::Import), true),
        Job::Mkdir(_) => (Some(progress::Kind::Mkdir), true),
        Job::DeleteMany(_) => (Some(progress::Kind::Delete), true),
        Job::Verify => (Some(progress::Kind::Verify), false),
        Job::Change(TaskOp::Compare(_) | TaskOp::VerifyMany(_)) => (Some(progress::Kind::Verify), true),
        Job::Change(_) => (Some(progress::Kind::Change), true),
        Job::Open | Job::Unlock { .. } | Job::AddDevice(_) => (Some(progress::Kind::Open), true),
        Job::EnumDisks | Job::Elevate | Job::Preview(_) => (None, false),
    };
    // One long operation at a time.
    if kind.is_some() && (progress::active() || running::on(Op::Read)) {
        explain_wait();
        return;
    }
    // The counts are stale and no second reader should walk the volume
    // meanwhile.
    if touches {
        crate::dirstat::invalidate();
        crate::searchbar::clear();
    }
    if let Some(tx) = JOBS_TX.get() {
        if kind.is_some() {
            running::begin(Op::Change);
        }
        // It fails only when the worker could not be started.
        let shown = kind.map(progress::begin);
        let id = shown.as_ref().map(progress::id_of);
        if tx.send((job, shown)).is_ok() {
            running::begin(Op::Job);
        } else {
            if kind.is_some() {
                running::end(Op::Change);
            }
            // only the progress this call opened
            if let Some(id) = id {
                progress::end_id(id);
            }
        }
        status_refresh();
    }
}

/// Runs `f`, an open or what leads to one, with the state unlocked (see
/// `App::take_for_open`): it may take long and may send the window a message
/// that it waits for.
pub(super) fn away_from_lock<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    struct PutBack(Option<App>);
    impl Drop for PutBack {
        fn drop(&mut self) {
            if let Some(opened) = self.0.take() {
                with_app(|app| app.put_back(opened));
            }
        }
    }
    let mut away = PutBack(Some(with_app(App::take_for_open)));
    away.0.as_mut().map(f)
}

/// Asks the user, from whatever thread opens the image, whether its parent
/// disk may be opened.
pub(super) fn ask_parent(child: &Path, parent: &Path) -> bool {
    let pair = (child, parent);
    // SAFETY: a message to our own main window, answered before this returns,
    // while `pair` is alive.
    unsafe { SendMessageW(main_hwnd(), WM_ASK_PARENT, 0, &pair as *const (&Path, &Path) as LPARAM) != 0 }
}

/// Asks the window for what the volume just opened still needs.
pub(super) fn ask_for_more() {
    if !with_app(|app| app.locked_parts()).is_empty() {
        // SAFETY: plain message to the main window.
        unsafe { PostMessageW(main_hwnd(), WM_ASK_KEYS, 0, 0) };
    } else if with_app(|app| app.needs_device()).is_some() {
        // SAFETY: plain message to the main window.
        unsafe { PostMessageW(main_hwnd(), WM_ASK_RT, 0, 0) };
    } else if with_app(|app| app.has_lost_space()) {
        // SAFETY: plain message to the main window.
        unsafe { PostMessageW(main_hwnd(), WM_ASK_RECOVER, 0, 0) };
    }
}

pub(super) fn spawn_worker() {
    let (tx, rx) = std::sync::mpsc::channel::<Queued>();
    let _ = JOBS_TX.set(tx);
    crate::util::spawn(move || {
        while let Ok((job, shared)) = rx.recv() {
            let preview = matches!(job, Job::Preview(_));
            // A panic inside a job must not end the worker: nothing would
            // ever clear BUSY again and the window would wait for ever. (The
            // smallest build stops on any panic instead: see Cargo.toml.)
            let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match job {
                Job::Open => {
                    away_from_lock(App::open_source);
                    ask_for_more();
                    None
                }
                Job::Unlock { part, secret } => {
                    let done = away_from_lock(|app| app.unlock_part(&part, &secret));
                    // The typed secret does not stay in memory longer than this.
                    rawfscore::app::wipe_string(secret);
                    *unpoisoned(&GLOBAL.key_error) = match done {
                        Some(Err(rawfscore::fs_core::FsError::WriteRefused(_))) => Some(tr("key.wrong")),
                        Some(Err(e)) => Some(e.to_string()),
                        _ => None,
                    };
                    ask_for_more();
                    None
                }
                Job::AddDevice(path) => {
                    away_from_lock(|app| app.add_device(&path));
                    ask_for_more();
                    None
                }
                job @ (Job::EnumDisks | Job::Elevate) => {
                    if matches!(job, Job::Elevate)
                        && !crate::util::is_elevated()
                        && let Some(b) = rawfscore::broker::get()
                    {
                        b.connect();
                    }
                    let found = App::scan_disks();
                    with_app(|app| app.apply_disks(found));
                    None
                }
                Job::Preview(i) => {
                    // A later click or another folder makes this one stale.
                    // The file is read without holding the state, so the
                    // window keeps answering.
                    if let Some(plan) = with_app(|app| app.preview_plan(i)) {
                        let shown = rawfscore::app::load_preview(&plan);
                        with_app(|app| app.apply_preview(&plan, shown));
                    }
                    None
                }
                Job::Import(local, name) => Some(TaskOp::Import { local, name }),
                Job::ImportMany(paths) => Some(TaskOp::ImportMany(paths)),
                Job::ImportTo(paths, dest) => Some(TaskOp::ImportManyTo { paths, dest }),
                Job::ImportVirtual(v) => Some(TaskOp::ImportVirtual(v)),
                Job::Mkdir(name) => Some(TaskOp::Mkdir(name)),
                Job::DeleteMany(names) => Some(TaskOp::DeleteMany(names)),
                Job::Verify => Some(TaskOp::Verify),
                Job::Change(op) => Some(op),
            }));
            let op = prepared.unwrap_or_else(|_| {
                rawfscore::applog::error("a background job stopped on an internal error (panic)");
                None
            });
            let changes = shared.is_some();
            if let (Some(op), Some(shared)) = (op, shared) {
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_task(op, &shared)));
                if ran.is_err() {
                    rawfscore::applog::error("a background task stopped on an internal error (panic)");
                }
                // SAFETY: plain message to the main window.
                unsafe {
                    PostMessageW(main_hwnd(), WM_TASK_DONE, progress::id_of(&shared), 0);
                }
            }
            if changes {
                running::end(Op::Change);
            }
            unsafe {
                PostMessageW(main_hwnd(), WM_JOB_DONE, usize::from(preview), 0);
            }
        }
    });
}

/// Puts a name conflict to the user: the worker waits while the window
/// thread shows the dialog.
pub(super) struct GuiResolver;

impl rawfscore::app::conflict::ConflictResolver for GuiResolver {
    fn resolve(
        &mut self,
        conflict: &rawfscore::app::conflict::Conflict,
    ) -> rawfscore::app::conflict::Reply {
        use rawfscore::app::conflict::{ConflictAnswer, Reply};
        // the other instance, if this is its drag, must not take the wait
        // for a hang
        let _beat = crate::peer::beating();
        let (tx, rx) = std::sync::mpsc::channel::<Reply>();
        let request = Box::into_raw(Box::new((conflict.clone(), tx)));
        // SAFETY: on success the window procedure takes the box back; on
        // failure nobody else has it, so it is freed here.
        let posted = unsafe { PostMessageW(main_hwnd(), WM_ASK_CONFLICT, 0, request as LPARAM) };
        if posted == 0 {
            // SAFETY: the message was not posted, the pointer is still ours.
            drop(unsafe { Box::from_raw(request) });
            return Reply::once(ConflictAnswer::Cancel);
        }
        // No time limit: the user may take as long as they like. A request
        // that is never read is only possible while the program is closing,
        // and the process ends right after (see the window teardown).
        rx.recv().unwrap_or(Reply::once(ConflictAnswer::Cancel))
    }
}

/// Asks for the key of a locked part of the open volume; the unlock runs in
/// the worker, which asks again while parts stay locked. "Open as it is" ends
/// the asking. Runs on the window thread.
pub(super) fn ask_keys() {
    let parts = with_app(|app| app.locked_parts());
    let error = unpoisoned(&GLOBAL.key_error).take();
    if !parts.is_empty()
        && let crate::keybox::KeyReply::Unlock { part, secret } = crate::keybox::ask(&parts, error.as_deref())
    {
        send_job(Job::Unlock { part, secret });
    }
    refresh_views();
}

/// The engine runs outside the state lock, so the window stays alive.
pub(super) fn run_task(op: TaskOp, shared: &rawfscore::app::Progress) {
    let Some(mut task) = with_app(|app| app.begin_task(op)) else {
        return;
    };
    task.set_resolver(Box::new(GuiResolver));
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.run(shared)));
    with_app(|app| app.end_task(task, ran.is_err()));
}
