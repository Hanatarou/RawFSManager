//! The messages the threads of the program send its main window.
use crate::running::{self, Op};
use super::*;

/// The messages the program's own threads and helpers send the window: drops,
/// hand-overs, questions and the end of jobs. `None`: not one of them.
pub(super) unsafe fn on_program_message(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    unsafe {
        Some(match msg {
            WM_DROP_IN => {
                match crate::dropin::take(lp) {
                    Some(crate::dropin::Dropped::Files(files, folder)) => {
                        handle_drop(files, folder);
                    }
                    Some(crate::dropin::Dropped::Virtual(import)) => handle_virtual_drop(import),
                    None => {}
                }
                0
            }
            WM_HANDOFF => {
                handle_handoff();
                0
            }
            WM_HELPER_START => crate::helper::start_on_window() as isize,
            WM_HANDOFF_SENDING => {
                if let Some(shared) = crate::peer::take_shared() {
                    progress::begin_shared(progress::Kind::Extract, shared);
                }
                0
            }
            WM_EDIT_OPEN => {
                let paths: Vec<String> = std::mem::take(&mut *unpoisoned(&GLOBAL.edit_open));
                for path in paths {
                    open_for_edit(&path);
                }
                0
            }
            WM_TASK_DONE => {
                progress::end_id(wp);
                0
            }
            WM_ASK_CONFLICT => {
                on_ask_conflict(lp);
                0
            }
            WM_ASK_PARENT => {
                // SAFETY: `ask_parent` sends a pointer to the pair it keeps
                // alive until this returns.
                let (child, parent) = *(lp as *const (&Path, &Path));
                let text = tr("ui.ask_parent")
                    .replace("{0}", &parent.display().to_string())
                    .replace("{1}", &child.display().to_string());
                let mut yes = false;
                progress::while_asking(|| yes = crate::msgbox::confirm(&text));
                yes as isize
            }
            WM_ASK_KEYS => {
                progress::while_asking(ask_keys);
                0
            }
            WM_ASK_RECOVER => {
                on_ask_recover();
                0
            }
            WM_ASK_RT => {
                on_ask_rt();
                0
            }
            crate::undelwin::WM_UNDEL_READY => {
                progress::end_if(progress::Kind::Recover);
                crate::undelwin::on_done(wp);
                refresh_views();
                0
            }
            WM_EXTRACT_DONE => {
                progress::end_id(wp);
                refresh_views();
                0
            }
            WM_IMAGE_DONE => {
                progress::end_if(progress::Kind::Image);
                refresh_views();
                let result = unpoisoned(&GLOBAL.image_result).take();
                if let Some((shape, text)) = result {
                    crate::msgbox::info(shape, &text);
                }
                0
            }
            WM_DRAG_STATE => {
                crate::dragout::sync_progress();
                refresh_views();
                0
            }
            WM_SEARCH_LAYOUT => {
                refresh_views();
                0
            }
            WM_SEARCH => {
                // The count, the bar and the time of the card and the box.
                InvalidateRect(hwnd_of(&PANELS.results), std::ptr::null(), 0);
                InvalidateRect(hwnd_of(&PANELS.top), std::ptr::null(), 0);
                0
            }
            WM_DIRSTAT => {
                InvalidateRect(hwnd_of(&PANELS.files), std::ptr::null(), 0);
                status_refresh();
                0
            }
            WM_MOUNT_DONE => {
                refresh_views();
                // A view that waited for leftovers to be removed goes on.
                crate::mountwin::resume();
                crate::mountwin::write_when_free();
                0
            }
            WM_JOB_DONE => {
                // Never below zero, whatever arrives.
                running::end(Op::Job);
                progress::end_if(progress::Kind::Open);
                // a preview changes only its pane, the log, the status and the header
                if wp == 1 {
                    refresh_preview();
                } else {
                    refresh_views();
                }
                explain_refused_write();
                // A view that waited for the write mode of the window goes on.
                crate::mountwin::resume();
                crate::mountwin::write_when_free();
                0
            }
            _ => return None,
        })
    }
}

/// Asks about a conflict that `GuiResolver` posted.
/// Takes back the conflict questions still in the queue of the dying window:
/// freeing them drops their senders, so whoever waits reads "cancel".
pub(super) fn drop_pending_conflicts(hwnd: HWND) {
    // SAFETY: plain-data structure; zeroed is valid.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: `msg` is a variable of ours.
    while unsafe { PeekMessageW(&mut msg, hwnd, WM_ASK_CONFLICT, WM_ASK_CONFLICT, PM_REMOVE) } != 0 {
        // SAFETY: only `GuiResolver` posts this message, with such a box, and
        // removing it from the queue makes the box ours.
        drop(unsafe { Box::from_raw(msg.lParam as *mut ConflictRequest) });
    }
}

/// What `GuiResolver` posts to the window.
pub(super) type ConflictRequest =
    (rawfscore::app::conflict::Conflict, std::sync::mpsc::Sender<rawfscore::app::conflict::Reply>);

pub(super) fn on_ask_conflict(lp: LPARAM) {
    unsafe {
        // `GuiResolver` posted a leaked box with this type.
        let request = Box::from_raw(lp as *mut ConflictRequest);
        let (conflict, reply) = *request;
        let answer = progress::while_asking(|| crate::conflictbox::ask(&conflict, &conflict.keep_name));
        let _ = reply.send(answer);
    }
}

/// Asks for the next device of an XFS realtime volume.
pub(super) fn on_ask_rt() {
    if let Some(key) = with_app(|app| app.needs_device())
        && let Some(path) = progress::while_asking(|| dialogs::any_file(&tr(key)))
    {
        send_job(Job::AddDevice(path));
    }
}

/// The volume opened read-only because of lost space: recovering it writes,
/// so it is asked. "No" leaves the volume read-only.
pub(super) fn on_ask_recover() {
    if with_app(|app| app.has_lost_space())
        && progress::while_asking(|| crate::msgbox::confirm(&tr("ui.hfs_recover_ask")))
    {
        with_app(App::allow_space_recovery);
        set_write_mode(true);
    }
}
