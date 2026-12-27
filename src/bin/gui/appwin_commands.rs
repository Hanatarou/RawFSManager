//! What the commands of the menus, the keys and the buttons do.
use super::*;

/// Whether a command opens, closes or changes a volume.
fn changes_volume(cmd: u16) -> bool {
    matches!(
        cmd,
        CMD_OPEN_IMAGE
            | CMD_OPEN_PATH
            | CMD_REOPEN
            | CMD_IMPORT
            | CMD_NEWFOLDER
            | CMD_DELETE
            | CMD_RENAME
            | CMD_PROPERTIES
            | CMD_EDIT
            | CMD_CLOSE_VOLUME
            | CMD_ELEVATE
            | CMD_TOGGLE_WRITE
            | CMD_TOGGLE_DIRTY
            | CMD_EXTRACT
            | CMD_VERIFY
            | CMD_CREATE_IMAGE
    )
}

/// Runs one command of the program (button, menu pick, accelerator).
pub fn do_command(cmd: u16) {
    // While an operation uses the volume, nothing may change it.
    if is_working() && changes_volume(cmd) {
        if crate::dragout::copying() {
            crate::dragout::explain_busy();
        } else {
            explain_wait();
        }
        return;
    }
    match cmd {
        CMD_OPEN_IMAGE => {
            if let Some(path) = dialogs::open_image_dialog() {
                select_volume(path, 0);
            }
        }
        CMD_OPEN_PATH => dialogs::ask_path(),
        CMD_CREATE_IMAGE => {
            if let Some(req) = crate::imgdlg::ask() {
                start_image(req);
            }
        }
        CMD_REFRESH_DISKS => send_job(Job::EnumDisks),
        CMD_REOPEN => reopen_or_refresh(),
        CMD_VERIFY => verify_selection(),
        CMD_EXTRACT => start_extract(),
        CMD_IMPORT => {
            if with_app(|app| app.can_write()) {
                dialogs::ask_import();
            }
        }
        CMD_NEWFOLDER => {
            if with_app(|app| app.can_write()) {
                dialogs::ask_new_folder();
            }
        }
        // One name for one entry: not with several rows marked.
        CMD_RENAME if several_marked() => {}
        CMD_RENAME => {
            let name = with_app(|app| app.can_write().then(|| app.selected_name()).flatten());
            if let Some(name) = name {
                dialogs::ask_rename(&name);
            }
        }
        CMD_DELETE => {
            if with_app(|app| app.can_write() && app.view.selected.is_some()) {
                let entries = acted_entries();
                if !entries.is_empty() {
                    dialogs::confirm_delete(entries);
                }
            }
        }
        CMD_EXIT => unsafe {
            PostMessageW(main_hwnd(), WM_CLOSE, 0, 0);
        },
        CMD_OPEN_LOGS => open_log_folder(),
        CMD_PROPERTIES => show_properties(),
        CMD_EDIT => start_edit(),
        CMD_HELP => select_page(HELP_PAGE),
        CMD_BACK => select_page(HOME_PAGE),
        CMD_CLOSE_VOLUME => close_volume(),
        CMD_ELEVATE => elevate(),
        CMD_VOLUME_INFO => crate::volinfo::show(),
        CMD_RECOVER => crate::undelwin::start(),
        CMD_MOUNT => crate::mountwin::start(),
        CMD_MOUNT_WINDOW => crate::mountwin_list::show(),
        CMD_TOGGLE_LOG => {
            // The panel opens on the log.
            if !with_app(|app| app.ui.show_log) {
                crate::searchbar::set_tab(crate::searchbar::Tab::Log);
            }
            with_app(|app| {
                app.ui.show_log = !app.ui.show_log;
                app.ui.settings.show_log = app.ui.show_log;
                save_settings(&app.ui.settings);
            });
            refresh_views();
        }
        CMD_TOGGLE_PREVIEW => {
            with_app(|app| {
                app.ui.show_preview = !app.ui.show_preview;
                app.ui.settings.show_preview = app.ui.show_preview;
                save_settings(&app.ui.settings);
            });
            refresh_views();
        }
        CMD_TOGGLE_WRITE => toggle_write(),
        CMD_TOGGLE_DIRTY => toggle_dirty(),
        CMD_THEME_SYSTEM => set_theme_mode(0),
        CMD_THEME_LIGHT => set_theme_mode(1),
        CMD_THEME_DARK => set_theme_mode(2),
        _ => {}
    }
    status_refresh();
}

/// With a volume open it reloads; on the start page it reads the disks again.
pub(super) fn reopen_or_refresh() {
    // With a volume open it reloads; on the start page it reads the disks again.
    if with_app(|app| app.session.target.is_some() && !app.source_path.is_empty()) {
        send_job(Job::Open);
    } else {
        send_job(Job::EnumDisks);
    }
}

/// Verifies every marked file, or the open one.
pub(super) fn verify_selection() {
    // Several marked rows: every file among them.
    if several_marked() {
        let names = acted_entries().into_iter().map(|(n, _)| n).collect();
        send_job(Job::Change(TaskOp::VerifyMany(names)));
    } else {
        send_job(Job::Verify);
    }
}

/// Lets go of the open source: the search, the volume, its write switch and
/// its locks. `then` prepares what comes next, before the locks are released.
pub fn leave_volume(then: impl FnOnce(&mut App)) {
    crate::searchbar::clear();
    with_app(|app| {
        app.close_keeping_locks();
        app.session.parts.clear();
        app.write_mode = false;
        then(app);
    });
    release_locks();
}

/// Closes the volume and goes back to the start page.
pub fn close_volume() {
    leave_volume(|_| {});
    refresh_views();
    // Back on the start page: the disks may have changed.
    send_job(Job::EnumDisks);
}

/// Starts the elevated helper (after asking, unless it runs) so the disks
/// can be read, and lists them.
pub(super) fn elevate() {
    // The worker connects: it may wait long for the helper, the window does not.
    send_job(Job::Elevate);
}

/// Asks whether the open volume may be written (with the notes of what else
/// uses the disk or the image).
pub fn confirm_write() -> bool {
    let question = with_app(|app| {
        let disk = app
            .session.opened
            .as_ref()
            .is_some_and(|o| rawfscore::disk::is_device_path(&o.path));
        if disk { app.disk_write_question() } else { app.write_question("ui.confirm_write") }
    });
    crate::msgbox::confirm(&question)
}

/// Turns the write mode on or off, asking before it goes on.
pub(super) fn toggle_write() {
    let (writing, open) = with_app(|app| (app.can_write(), app.session.target.is_some()));
    // Shown in Explorer: that view writes, so it has to stop first.
    if open
        && !writing
        && !is_busy()
        && let Some(key) = with_app(|app| app.mount_key()).filter(crate::mountwin::holds)
    {
        if crate::msgbox::confirm(&tr("ui.mount_write_stop_ask")) && confirm_write() {
            crate::mountwin::stop_then_write(&key);
        }
        return;
    }
    if open && !is_busy() && (writing || confirm_write()) {
        set_write_mode(!writing);
    }
}

/// Puts the write mode of the window on or off and reopens the volume.
pub fn set_write_mode(on: bool) {
    with_app(|app| {
        app.write_mode = on;
        let key = if on { "log.write_mode_on" } else { "log.write_mode_off" };
        let line = app.ui.lang.tr(key);
        let kind = if on { LogKind::Warn } else { LogKind::Info };
        app.push_log(kind, line);
        save_settings(&app.ui.settings);
    });
    send_job(Job::Open);
}

/// Turns the opening of an unclean volume on or off.
pub(super) fn toggle_dirty() {
    let reopen = with_app(|app| {
        app.allow_dirty = !app.allow_dirty;
        if app.allow_dirty {
            app.push_log(LogKind::Info, app.ui.lang.tr("log.allow_dirty_on"));
        }
        save_settings(&app.ui.settings);
        !app.source_path.is_empty()
    });
    if reopen {
        send_job(Job::Open);
    }
    refresh_views();
}

/// Changes to the language at `index` of the supported list.
pub(super) fn set_language(index: usize) {
    if let Some(tag) = rawfscore::lang::SUPPORTED.get(index) {
        with_app(|app| {
            let old = app.ui.lang.clone();
            app.set_language(tag);
            crate::mountwin::relocalize(&old, &app.ui.lang);
        });
        remember_dialog_texts();
        // The direction and the fonts of the new language, on the windows
        // that exist (the mirrored layout is switched on each of them).
        theme::set_language(tag);
        theme::reset_fonts();
        theme::apply_layout(main_hwnd());
        apply_theme();
        refresh_views();
    }
}

pub(super) fn set_theme_mode(m: u8) {
    with_app(|app| {
        let choice = match m {
            1 => rawfscore::theme::ThemeChoice::Light,
            2 => rawfscore::theme::ThemeChoice::Dark,
            _ => rawfscore::theme::ThemeChoice::System,
        };
        app.set_theme(choice);
        app.ui.settings.theme = choice.as_str().to_string();
        save_settings(&app.ui.settings);
    });
    theme::set_mode(m);
    apply_theme();
    refresh_views();
}

/// Re-skins everything after a theme change.
pub fn apply_theme() {
    theme::dark_menus();
    let main = main_hwnd();
    if !main.is_null() {
        theme::skin(main);
        unsafe {
            InvalidateRect(main, std::ptr::null(), 1);
        }
    }
}

/// For a link: the selected entry (full path, empty when none) and the full
/// path where the link is suggested to be created (in the folder on screen).
pub(super) fn link_paths(suffix: &str) -> (String, String) {
    with_app(|app| {
        let dir = app.current_path();
        match (app.selected_full_path(), app.selected_name()) {
            (Some(full), Some(name)) => (
                full,
                rawfscore::app::join_path(&dir, &format!("{name}-{suffix}")),
            ),
            _ => (String::new(), rawfscore::app::join_path(&dir, suffix)),
        }
    })
}

/// Whether more than one row of the list is marked.
pub fn several_marked() -> bool {
    crate::filelist::marked_names().len() > 1
}

/// The entries a command acts on, as (name, is a folder): every marked row
/// when several are marked, in the order of the list on screen, otherwise
/// the selected one.
pub fn acted_entries() -> Vec<(String, bool)> {
    let marked = crate::filelist::marked_names();
    with_app(|app| {
        if marked.len() > 1 {
            app.view.entries
                .iter()
                .filter(|e| marked.contains(&e.name))
                .map(|e| (e.name.clone(), e.is_dir))
                .collect()
        } else {
            app.view.selected
                .and_then(|i| app.view.entries.get(i))
                .map(|e| vec![(e.name.clone(), e.is_dir)])
                .unwrap_or_default()
        }
    })
}

/// The properties window of the selected entry (write mode only: the
/// window changes the entry).
pub(super) fn show_properties() {
    // Several marked rows: all of them; otherwise the selected entry.
    let marked = crate::filelist::marked_names();
    let Some((folder, names)) = with_app(|app| {
        let names: Vec<String> = if marked.len() > 1 {
            // In the order of the list on screen.
            app.view.entries
                .iter()
                .filter(|e| marked.contains(&e.name))
                .map(|e| e.name.clone())
                .collect()
        } else {
            vec![app.selected_name()?]
        };
        Some((app.current_path(), names))
    }) else {
        return;
    };
    let asked: Vec<String> = names.iter().map(|n| rawfscore::app::join_path(&folder, n)).collect();
    let Some(read) = read_apart(move |volume| {
        let found: Option<Vec<_>> = asked.iter().map(|path| volume.metadata_at(path)).collect();
        found.map(|found| (found, volume.id_names()))
    }) else {
        return;
    };
    let Some((found, (users, groups))) = read else {
        crate::msgbox::info(crate::draw::Shape::Warn, &tr("ui.props_unreadable"));
        return;
    };
    let props = with_app(|app| {
        let mut items = Vec::new();
        let mut attributes = Vec::new();
        let mut caps = rawfscore::fs_engine::PropCaps::ALL;
        for (name, m) in names.iter().zip(found) {
            caps = m.caps;
            if names.len() == 1 {
                attributes = m.attributes;
            }
            items.push(permdialog::Item {
                name: name.clone(),
                path: rawfscore::app::join_path(&folder, name),
                is_dir: app.is_dir_named(name)?,
                mode: m.mode,
                uid: m.uid,
                gid: m.gid,
                immutable: m.immutable,
                append: m.append,
                times: app.view.entries.iter().find(|e| &e.name == name)?.times,
            });
        }
        Some(permdialog::Props {
            items,
            attributes,
            users,
            groups,
            caps,
            view_only: !app.can_write(),
        })
    });
    if let Some(p) = props {
        permdialog::ask(p);
    }
}

/// Opens the folder of the logs in Explorer (made when it does not exist).
pub(super) fn open_log_folder() {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let dir = rawfscore::applog::log_dir();
    if rawfscore::applog::is_link(&dir) {
        return;
    }
    let _ = std::fs::create_dir_all(&dir);
    let (verb, path) = (w("open"), w(&dir.to_string_lossy()));
    // SAFETY: NUL-terminated strings that live through the call.
    unsafe {
        ShellExecuteW(
            main_hwnd(),
            verb.as_ptr(),
            path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}
