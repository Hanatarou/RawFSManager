//! What goes out of the volume: copies to the computer, editing a file and
//! disk images.
use std::path::PathBuf;
use super::*;

/// Free bytes of the disk that holds `path`.
pub(super) fn disk_free(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    // SAFETY: NUL-terminated path; the out pointer is valid, the others are null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, null_mut(), null_mut())
    };
    (ok != 0).then_some(free)
}

/// Edit the selected file: extract it to a private temp folder, open it with
/// the program the user has for it, and put every save back into the volume.
pub(super) fn start_edit() {
    if refuse_busy() {
        return;
    }
    match with_app(App::edit_start) {
        rawfscore::app::EditStart::No => {}
        rawfscore::app::EditStart::Reopen(local) => open_for_edit(&local.to_string_lossy()),
        rawfscore::app::EditStart::Extract {
            plan,
            volume,
            folder,
            name,
            dir,
            size,
        } => {
            if size >= rawfscore::editing::BIG_EDIT_SIZE {
                let text = with_app(|app| app.say("ui.edit_confirm_big", &[&size.div_ceil(1 << 20)]));
                // The question runs a message loop: a change may have started.
                if !crate::msgbox::confirm(&text) || refuse_busy() {
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
            }
            spawn_extracts_for_edit(*plan, volume, folder, name, dir);
        }
    }
}

/// Opens a working copy with the editor of its type (the "edit" verb, else
/// "open").
pub(super) fn open_for_edit(path: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let file = w(path);
    let mut shown = false;
    for verb in ["edit", "open"] {
        let v = w(verb);
        // SAFETY: NUL-terminated strings that live through the call.
        let r = unsafe {
            ShellExecuteW(
                main_hwnd(),
                v.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if r as usize > 32 {
            shown = true;
            break;
        }
    }
    with_app(|app| {
        app.status = if shown {
            app.ui.lang.tr("ui.edit_started")
        } else {
            app.ui.lang.tr("ui.edit_open_fail")
        };
    });
    status_refresh();
}

/// Extracts the file for editing on its own thread (with the extraction
/// window) and, when it is there, registers the session and asks the window
/// to open it.
pub(super) fn spawn_extracts_for_edit(
    plan: rawfscore::app::ExtractPlan,
    volume: String,
    folder: String,
    name: String,
    dir: PathBuf,
) {
    let dest = plan.dest.clone();
    spawn_extracts_then(vec![plan], move |good| {
        if !good {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let local = PathBuf::from(&dest);
        let added = with_app(|app| app.edit_register(&volume, &folder, &name, &dir, &local));
        if added {
            unpoisoned(&GLOBAL.edit_open).push(dest);
            unsafe {
                PostMessageW(main_hwnd(), WM_EDIT_OPEN, 0, 0);
            }
        }
    });
}

/// Tells the main window that a worker is over when it is dropped, so that a panic after the
/// work does not leave the progress window and the "working" state for the rest of the session.
pub(super) struct PostOnDrop(u32, usize);

impl Drop for PostOnDrop {
    fn drop(&mut self) {
        // SAFETY: plain message to the main window; a window that is gone makes the call fail, which is harmless.
        unsafe {
            PostMessageW(main_hwnd(), self.0, self.1, 0);
        }
    }
}

/// Makes a disk image on its own thread, with the progress window (bytes,
/// speed, time left, unreadable sectors, Cancel). The summary is logged, shown
/// in the status bar and in a message box when the copy is over.
pub(super) fn start_image(req: crate::imgdlg::Request) {
    use crate::draw::Shape;
    if refuse_busy() {
        return;
    }
    // The folder of the image must have room for it (a sparse image can need
    // less: the person decides).
    let need = if req.len > 0 {
        req.len
    } else {
        rawfscore::imaging::range_len(&req.path, req.base).unwrap_or(0)
    };
    let folder = Path::new(&req.dest)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    if let Some(free) = disk_free(&folder)
        && need > free
        && !crate::msgbox::confirm(&with_app(|app| {
            app.say(
                "img_lock.confirm_space",
                &[&rawfscore::fs_core::human_bytes(need), &rawfscore::fs_core::human_bytes(free)],
            )
        }))
    {
        return;
    }
    // The question above runs a message loop: another operation may have
    // started meanwhile.
    if refuse_busy() {
        return;
    }
    with_app(|app| {
        let line = app.ui.lang.tr("img_lock.log_start");
        app.push_log(LogKind::Info, line);
    });
    let shared = progress::begin(progress::Kind::Image);
    let (path, base, len, dest, opts) =
        (req.path.clone(), req.base, req.len, req.dest.clone(), req.opts);
    let job = move || rawfscore::imaging::create_image(&path, base, len, &dest, &opts, &shared);
    if !crate::util::spawn_job(job, move |ran| {
        // Dropped last: after the summary below is stored, or when a panic ends the thread.
        let _done = PostOnDrop(WM_IMAGE_DONE, 0);
        let result = ran.unwrap_or_else(|| {
            Err(rawfscore::imaging::ImageError::Dest(
                "internal".into(),
                std::io::Error::other(tr("ui.err_internal")),
            ))
        });
        let summary = with_app(|app| {
            let (cancelled, bad, verified) = match &result {
                Ok(r) => (r.cancelled, r.bad_sectors, r.verified),
                Err(_) => (false, 0, None),
            };
            let made = app.finish_image(&req.dest, result);
            let shape = match (made, cancelled, bad) {
                (true, _, 0) => Shape::Ok,
                (true, _, _) => Shape::Warn,
                (false, true, _) => Shape::Info,
                (false, false, _) => Shape::Err,
            };
            let mut text = app.status.clone();
            if verified == Some(true) {
                text.push('\n');
                text.push_str(&app.ui.lang.tr("img_lock.log_verified"));
            }
            (shape, text)
        });
        *unpoisoned(&GLOBAL.image_result) = Some(summary);
    }) {
        // SAFETY: plain message to the main window, which closes the progress.
        unsafe { PostMessageW(main_hwnd(), WM_IMAGE_DONE, 0, 0) };
    }
    refresh_views();
}

pub(super) fn start_extract() {
    if with_app(|app| app.view.selected.is_none()) || refuse_busy() {
        return;
    }
    let title = tr("ui.pick_folder");
    let Some(folder) = shell::pick_folder(&title) else {
        return;
    };
    // The picker ran a message loop: another operation may have started.
    if refuse_busy() {
        return;
    }
    // Several marked rows: all of them, as a drag of them would.
    if several_marked() {
        let names: Vec<String> = acted_entries().into_iter().map(|(n, _)| n).collect();
        copy_into(&names, &folder);
        return;
    }
    let Some(plan) = with_app(|app| app.extract_plan(&folder)) else {
        return;
    };
    spawn_extracts(vec![plan]);
}

/// Copies the named entries of the folder on screen into a host folder, on
/// the program's own progress window: a drag let go over Explorer.
pub fn copy_into(names: &[String], folder: &str) {
    if refuse_busy() {
        return;
    }
    let plans = with_app(|app| app.drag_plans(names, folder));
    if plans.is_empty() {
        return;
    }
    spawn_extracts(plans);
}

/// Runs the plans on their own thread with the extraction window.
pub(super) fn spawn_extracts(plans: Vec<rawfscore::app::ExtractPlan>) {
    spawn_extracts_then(plans, |_| {});
}

/// The same, and `then(true)` runs on that thread once every plan went
/// through (`false`: one failed, was cancelled or the extraction panicked).
pub(super) fn spawn_extracts_then(
    plans: Vec<rawfscore::app::ExtractPlan>,
    then: impl FnOnce(bool) + Send + 'static,
) {
    let shared = progress::begin(progress::Kind::Extract);
    let id = progress::id_of(&shared);
    let plans = Arc::new(plans);
    let job = {
        let plans = plans.clone();
        move || rawfscore::app::run_extracts(&plans, &shared)
    };
    if !crate::util::spawn_job(job, move |ran| {
        let _done = PostOnDrop(WM_EXTRACT_DONE, id);
        let good = if let Some(results) = ran {
            let mut good = results.len() == plans.len();
            for (plan, result) in plans.iter().zip(results) {
                good &= matches!(&result, Ok(r) if !r.cancelled);
                with_app(|app| app.finish_extract(plan, result));
            }
            good
        } else {
            if let Some(plan) = plans.first() {
                let err = rawfscore::fs_core::FsError::Unsupported(tr("ui.err_internal"));
                with_app(|app| app.finish_extract(plan, Err(err)));
            }
            false
        };
        // The window is told even when what follows stops on a panic.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| then(good)));
    }) {
        // SAFETY: plain message to the main window, which closes the progress.
        unsafe { PostMessageW(main_hwnd(), WM_EXTRACT_DONE, id, 0) };
    }
    refresh_views();
}
