//! The volume selector: how each volume is named, and picking one.
use super::*;

/// Short text of one selector entry.
pub fn volume_label(app: &App, v: &rawfscore::app::Volume) -> String {
    let mut t = match v.disk.strip_prefix("PhysicalDrive") {
        Some(n) => format!("{} {n}", app.ui.lang.tr("ui.disk_n")),
        None => v.disk.clone(),
    };
    if !v.model.is_empty() {
        t.push_str(&format!(" · {}", v.model));
    } else if v.removable {
        t.push_str(&format!(" · {}", app.ui.lang.tr("ui.removable_disk")));
    }
    if v.partition > 0 {
        t.push_str(&format!(" · #{}", v.partition));
    }
    if !v.name.is_empty() {
        t.push_str(&format!(" · {}", v.name));
    }
    if let Some(fs) =
        v.fs.as_ref()
            .or((v.windows && !v.win_fs.is_empty()).then_some(&v.win_fs))
    {
        t.push_str(&format!(" · {fs}"));
    }
    if let Some(n) = v.size {
        t.push_str(&format!(" · {}", rawfscore::fs_core::human_bytes(n)));
    }
    t
}

/// The text key of why an entry without a Linux filesystem cannot be opened.
pub fn volume_note_key(v: &rawfscore::app::Volume) -> &'static str {
    if v.windows {
        "ui.windows_volume"
    } else if v.readable {
        "ui.no_volume"
    } else if !crate::util::is_elevated() && !crate::helper::active() {
        "ui.needs_admin_short"
    } else {
        "ui.unreadable"
    }
}

/// Why an entry without a Linux filesystem cannot be opened.
pub fn volume_note(app: &App, v: &rawfscore::app::Volume) -> String {
    app.ui.lang.tr(volume_note_key(v))
}

/// What the selector shows: the open volume, or the invitation.
pub fn volume_title(app: &App) -> String {
    let (Some(o), Some(t)) = (app.session.opened.as_ref(), app.session.target.as_ref()) else {
        return app.ui.lang.tr("ui.pick");
    };
    let known = app
        .session.volumes
        .iter()
        .find(|v| v.path == o.path && v.partition == o.partition);
    if let Some(v) = known { volume_label(app, v) } else {
        let name = o.path.rsplit(['\\', '/']).next().unwrap_or(&o.path);
        if o.partition > 0 {
            format!("{name} · #{} · {}", o.partition, t.kind())
        } else {
            format!("{name} · {}", t.kind())
        }
    }
}

/// Opens another volume. It always starts read-only.
pub fn select_volume(path: String, partition: usize) {
    if crate::dragout::copying() {
        crate::dragout::explain_busy();
        return;
    }
    if is_working() {
        explain_wait();
        return;
    }
    leave_volume(|app| {
        app.source_path = path;
        app.partition = partition;
    });
    GLOBAL.cur_page.store(HOME_PAGE, Relaxed);
    send_job(Job::Open);
    refresh_views();
}

/// The drop list of the selector, at a screen point.
pub fn pick_volume(x: i32, y: i32, min_w: i32) {
    let (items, choices) = with_app(|app| {
        let mut items = Vec::new();
        let mut choices = Vec::new();
        for v in &app.session.volumes {
            let current = app
                .session.opened
                .as_ref()
                .is_some_and(|o| o.path == v.path && o.partition == v.partition);
            let mut label = volume_label(app, v);
            if v.fs.is_none() {
                label = format!("{label} · {}", volume_note(app, v));
            }
            items.push(
                Item::new(&label)
                    .checked(current)
                    .enabled(v.fs.is_some())
                    .tip(&v.path),
            );
            choices.push((v.path.clone(), v.partition));
        }
        // The partitions of an image with several of them.
        if !app.session.volumes.iter().any(|v| v.path == app.source_path) {
            let linux: Vec<_> = app
                .session.parts
                .iter()
                .filter(|p| {
                    p.fs_guess
                        .as_deref()
                        .is_some_and(rawfscore::app::is_linux_fs)
                })
                .collect();
            if linux.len() > 1 {
                for p in linux {
                    let label = format!(
                        "#{} · {} · {}",
                        p.index,
                        p.fs_guess.as_deref().unwrap_or_default(),
                        rawfscore::fs_core::human_bytes(p.size_bytes)
                    );
                    let current = app.session.opened.as_ref().is_some_and(|o| o.partition == p.index);
                    items.push(Item::new(&label).checked(current));
                    choices.push((app.source_path.clone(), p.index));
                }
            }
        }
        if items.is_empty() {
            items.push(Item::new(&app.ui.lang.tr("ui.no_disks")).enabled(false));
        }
        items.push(Item::sep());
        items.push(Item::new(&app.ui.lang.tr("ui.refresh_disks")).cmd(CMD_REFRESH_DISKS));
        (items, choices)
    });
    // The items that are commands carry them; the others are `choices`.
    let cmds: Vec<u16> = items.iter().map(|i| i.cmd).collect();
    match menu::pick(items, x, y, min_w) {
        Some(i) if cmds.get(i).is_some_and(|&c| c != 0) => do_command(cmds[i]),
        Some(i) => {
            if let Some((path, part)) = choices.get(i).cloned() {
                select_volume(path, part);
            }
        }
        None => {}
    }
}
