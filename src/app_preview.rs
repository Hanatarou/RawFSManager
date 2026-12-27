//! The preview of the selected file.

use super::*;

/// A preview to be read away from the application state.
pub struct PreviewPlan {
    pub(super) vol: OpenedVolume,
    pub(super) allow_dirty: bool,
    pub(super) idx: usize,
    pub(super) path: String,
    pub(super) entry: Entry,
    pub(super) lang: Lang,
}

/// What the preview panel shows.
pub struct PreviewContent {
    text: String,
    is_text: bool,
    /// A message about the entry rather than its content.
    note: bool,
}

/// Linux metadata of one entry.
#[derive(Debug, Clone)]
pub struct Metadata {
    /// Permission bits.
    pub mode: u16,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Marked immutable.
    pub immutable: bool,
    /// Marked append-only.
    pub append: bool,
    /// Extended attributes.
    pub attributes: Vec<(String, Vec<u8>)>,
    /// What the format has of all that.
    pub caps: crate::fs_engine::PropCaps,
}

/// Reads a planned preview on its own handle.
pub fn load_preview(plan: &PreviewPlan) -> PreviewContent {
    match open_reader(&plan.vol, plan.allow_dirty) {
        Ok(t) => render_preview(t.as_fs(), &plan.lang, &plan.path, &plan.entry),
        Err(e) => preview_error(&plan.lang, &e),
    }
}

pub(super) fn preview_error(lang: &Lang, err: &FsError) -> PreviewContent {
    let why = lang.shown(&err.to_string());
    PreviewContent {
        text: format!("{}: {why}", lang.tr("preview.read_error")),
        is_text: true,
        note: true,
    }
}

pub(super) fn render_preview(fs: &dyn FileSystem, lang: &Lang, path: &str, e: &Entry) -> PreviewContent {
    if e.is_dir || e.is_symlink {
        return PreviewContent {
            text: lang.tr(if e.is_dir {
                "preview.directory"
            } else {
                "preview.symlink"
            }),
            is_text: true,
            note: true,
        };
    }
    // Only the beginning is read, whatever the size of the file.
    const CAP: u64 = 64 * 1024;
    let mut data = vec![0u8; e.size.min(CAP) as usize];
    let mut got = 0;
    while got < data.len() {
        match fs.read_file(path, got as u64, &mut data[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(err) => return preview_error(lang, &err),
        }
    }
    data.truncate(got);
    let is_text = data
        .iter()
        .take(PREVIEW_TEXT_SCAN)
        .all(|&b| b == 9 || b == 10 || b == 13 || (32..=126).contains(&b) || b >= 128);
    let mut text = if is_text {
        String::from_utf8_lossy(&data).into_owned()
    } else {
        let mut s = format!("{}\n", lang.tr("ui.pv_binary"));
        for (i, b) in data.iter().take(PREVIEW_HEX_BYTES).enumerate() {
            if i % 16 == 0 {
                s.push_str(&format!("\n{i:06x}  "));
            }
            s.push_str(&format!("{b:02x} "));
        }
        s
    };
    if text.chars().count() > PREVIEW_TEXT_CHARS {
        text = text.chars().take(PREVIEW_TEXT_CHARS).collect();
        text.push_str(&format!("\n\n{}", lang.tr("ui.pv_truncated")));
    }
    if e.size > CAP {
        text.push_str(&format!(
            "\n{}",
            fill(lang, "ui.pv_showing", &[&CAP, &e.size])
        ));
    }
    PreviewContent {
        text,
        is_text,
        note: false,
    }
}

impl App {
    // ---- preview ---------------------------------------------------------

    /// True while a `Task` has the engine.
    pub(super) fn is_away(&self) -> bool {
        matches!(self.session.target, Some(Target::Away(_)))
    }

    /// Loads a preview of the entry at `idx` (text or hex dump).
    pub fn select_preview(&mut self, idx: usize) {
        if self.is_away() {
            return;
        }
        self.view.selected = Some(idx);
        self.view.preview.clear();
        self.view.preview_is_text = true;
        self.view.preview_note = false;
        let (Some(fs), Some(e)) = (&self.session.target, self.view.entries.get(idx)) else {
            return;
        };
        let path = join_path(&self.current_path(), &e.name);
        let shown = render_preview(fs.as_fs(), &self.ui.lang, &path, e);
        self.show_preview_content(shown);
    }

    pub(super) fn show_preview_content(&mut self, shown: PreviewContent) {
        self.view.preview = shown.text;
        self.view.preview_is_text = shown.is_text;
        self.view.preview_note = shown.note;
    }
}
