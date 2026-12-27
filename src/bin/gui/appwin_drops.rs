//! What comes in: files dropped on the window and hand-overs from another
//! instance.
use super::*;

/// The names a question about an import shows: the first ones, and a mark
/// that there are more.
pub(super) fn names_preview(mut names: Vec<String>) -> Vec<String> {
    const SHOWN: usize = 8;
    if names.len() > SHOWN {
        names.truncate(SHOWN);
        names.push("…".into());
    }
    names
}

pub(super) fn is_image(path: &str) -> bool {
    rawfscore::container::is_image_name(path)
}

/// Asks whether to import the files named in `names` into the folder `dest`.
pub(super) fn confirm_import(names: &[String], dest: &str) -> bool {
    let (head, to) = with_app(|app| (app.ui.lang.tr("ui.confirm_import"), app.ui.lang.tr("ui.import_to")));
    crate::msgbox::confirm(&format!("{head}\n\n{}\n\n{to} {dest}", names.join("\n")))
}

/// Says why nothing can be taken now, if so.
pub(super) fn refuse_drop_now() -> bool {
    // Our own entries dragged and let go over the window are not an import.
    if crate::dragout::copying() {
        crate::dragout::explain_busy();
        return true;
    }
    refuse_busy()
}

/// Asks before an import. The question pumps messages, so what may have
/// started meanwhile is looked at again.
fn agreed_import(names: &[String], dest: &str) -> bool {
    confirm_import(names, dest) && !refuse_drop_now()
}

/// With a writable volume the files are imported (after a confirmation);
/// otherwise a dropped image is opened.
pub(super) fn handle_drop(files: Vec<String>, folder: Option<String>) {
    if refuse_drop_now() {
        return;
    }
    let Some(first) = files.first().cloned() else {
        return;
    };
    match drop_mode(Some(&files)) {
        DropMode::Import => {
            let cwd = with_app(|app| app.current_path());
            let names = names_preview(
                files
                    .iter()
                    .map(|p| {
                        Path::new(p)
                            .file_name()
                            .map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned())
                    })
                    .collect(),
            );
            // Only a folder row of the list is a destination; anywhere else
            // the folder on screen receives the files.
            let dest = folder.map(|name| rawfscore::app::join_path(&cwd, &name));
            let shown = dest.clone().unwrap_or(cwd);
            if agreed_import(&names, &shown) {
                match dest {
                    Some(dest) => send_job(Job::ImportTo(files, dest)),
                    None => send_job(Job::ImportMany(files)),
                }
            }
        }
        DropMode::OpenImage => select_volume(first, 0),
        DropMode::Refused => {
            with_app(|app| app.status = app.ui.lang.tr("ui.drop_need_write"));
            status_refresh();
        }
    }
}

/// (volume open, write on, home page shown): what decides a drop, for the log.
pub fn drop_state() -> (bool, bool, bool) {
    let (open, writing) = with_app(|app| (app.session.target.is_some(), app.can_write()));
    (open, writing, cur_page() == HOME_PAGE)
}

/// What a drop does now.
pub enum DropMode {
    /// The files go into the open volume.
    Import,
    /// The (first) file is a disk image and is opened.
    OpenImage,
    /// Nothing: no volume in write mode.
    Refused,
}

/// What a drop of host files (`Some`, their paths) or of virtual files
/// (`None`) does with the program in its present state.
pub fn drop_mode(files: Option<&[String]>) -> DropMode {
    let (open, writing, home) = drop_state();
    if open && writing && home {
        return DropMode::Import;
    }
    match files {
        Some(f) if !open || f.first().is_some_and(|p| is_image(p)) => DropMode::OpenImage,
        _ => DropMode::Refused,
    }
}

/// Virtual files dropped on the window: the same question as for host files,
/// then the import reads them from the stream of their source.
pub(super) fn handle_virtual_drop(import: rawfscore::app::VirtualImport) {
    if refuse_drop_now() {
        return;
    }
    if !matches!(drop_mode(None), DropMode::Import) {
        with_app(|app| app.status = app.ui.lang.tr("ui.drop_need_write"));
        status_refresh();
        return;
    }
    let names = names_preview(crate::dropin::top_names(&import.entries));
    if agreed_import(&names, &import.dest) {
        send_job(Job::ImportVirtual(Box::new(import)));
    }
}

/// Entries another instance of the program hands over through its pipe: the
/// same questions as for files dropped by Explorer, then the import reads
/// them from the pipe. The folder row under the point where the drag ended is
/// the destination, or the folder on screen.
pub(super) fn handle_handoff() {
    use rawfscore::handoff;
    let Some(mut arrived) = crate::peer::take() else {
        return;
    };
    crate::peer::bring_forward();
    let refuse = |stream: &mut std::fs::File| {
        let _ = handoff::answer(stream, false);
    };
    if crate::dragout::copying() {
        crate::dragout::explain_busy();
        return refuse(&mut arrived.stream);
    }
    if refuse_busy() {
        return refuse(&mut arrived.stream);
    }
    if !matches!(drop_mode(None), DropMode::Import) {
        with_app(|app| app.status = app.ui.lang.tr("ui.drop_need_write"));
        status_refresh();
        return refuse(&mut arrived.stream);
    }
    let header = arrived.header;
    let cwd = with_app(|app| app.current_path());
    let dest = match crate::filelist::folder_at_screen(header.x, header.y) {
        Some(name) => rawfscore::app::join_path(&cwd, &name),
        None => cwd,
    };
    let top = header.items.iter().filter(|i| !i.path.contains(['\\', '/']));
    let names = names_preview(top.map(|i| i.path.to_string()).collect());
    let mut stream = arrived.stream;
    // the question takes its time: something may have started meanwhile
    if !agreed_import(&names, &dest) || refuse_busy() {
        return refuse(&mut stream);
    }
    match handoff::StreamSource::accept(crate::dropin::Watched(crate::peer::Incoming::new(stream)), &header) {
        Ok(source) => send_job(Job::ImportVirtual(Box::new(rawfscore::app::VirtualImport {
            entries: handoff::virtual_entries(&header),
            dest,
            source: Box::new(source),
        }))),
        Err(e) => crate::dragout::dlog(&format!("hand-over: the answer could not be sent: {e}")),
    }
}

/// Says why the Write switch went back to off: silence looks like a defect.
pub(super) fn explain_refused_write() {
    let text = with_app(|app| {
        let reasons = std::mem::take(&mut app.write_reasons);
        if reasons.is_empty() {
            return None;
        }
        let lines: Vec<String> = reasons
            .iter()
            .map(|r| app.ui.lang.shown(r))
            .collect();
        // A list is marked as one only when there is more than one item.
        let lines: Vec<String> = if lines.len() > 1 {
            lines.iter().map(|l| format!("\u{2022} {l}")).collect()
        } else {
            lines
        };
        Some(format!("{}\n\n{}", app.ui.lang.tr("ui.refused"), lines.join("\n")))
    });
    if let Some(text) = text {
        crate::msgbox::info(crate::draw::Shape::Warn, &text);
    }
}
