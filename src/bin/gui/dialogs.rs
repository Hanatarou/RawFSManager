//! Modal dialogs in the program's own form: a small card window over the
//! main window with the title, the fields (painted boxes around native
//! EDITs), and OK (primary) + Cancel (secondary). There are four: Extract
//! (destination folder), Import (local file + name), New folder (name) and
//! the delete confirmation (a red danger button, Cancel as the default; it
//! lists what will be deleted). Tab goes through the fields and the painted
//! buttons (Browse, Cancel, OK); Enter or Space presses the one in focus.
//! The host file dialog (a disk image to open, the file to import) uses the
//! common dialog, filtered to disk images.
use crate::theme::Gfx;
use crate::util::{w, EM_SETREADONLY};
use crate::appwin;
use crate::shell;
use crate::theme::{self, Pal};
use core::cell::RefCell;
use core::ptr::null_mut;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_SPACE, VK_TAB};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::Dialogs::{CommDlgExtendedError, GetOpenFileNameW, OPENFILENAMEW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, SetFocus,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "RawFSManagerDialog";
const ID_EDIT1: i32 = 300;
const ID_EDIT2: i32 = 301;
const ID_BROWSE: i32 = 302;

/// Which form a dialog is.
#[derive(Clone, Copy, Default, PartialEq)]
enum FormKind {
    #[default]
    OpenPath,
    NewFolder,
    NewSubvolume,
    Mount,
    Delete,
    DatasetNew,
    DatasetKey,
    DatasetSnapshot,
    DatasetClone,
    DatasetDestroy,
    Rename,
    Move,
    HardLink,
    Reflink,
    Symlink,
    Import,
}

impl FormKind {
    fn title_key(self) -> &'static str {
        match self {
            FormKind::OpenPath => "ui.open_path",
            FormKind::NewFolder => "dialog.new_folder_title",
            FormKind::NewSubvolume => "dialog.new_subvolume_title",
            FormKind::Mount => "ui.mount_name_title",
            FormKind::Delete => "dialog.delete_title",
            FormKind::DatasetNew => "zfs_create.new_title",
            FormKind::DatasetKey => "zfs_create.key_title",
            FormKind::DatasetSnapshot => "zfs_create.snapshot_title",
            FormKind::DatasetClone => "zfs_create.clone_title",
            FormKind::DatasetDestroy => "zfs_create.destroy_title",
            FormKind::Rename => "dialog.rename_title",
            FormKind::Move => "dialog.move_title",
            FormKind::HardLink => "dialog.hardlink_title",
            FormKind::Reflink => "xfsw.reflink_title",
            FormKind::Symlink => "dialog.symlink_title",
            FormKind::Import => "dialog.import_title",
        }
    }

    /// (first field, second field, OK button).
    fn labels(self) -> (&'static str, &'static str, &'static str) {
        match self {
            FormKind::OpenPath => ("label.source", "", "ui.open"),
            FormKind::NewFolder | FormKind::NewSubvolume => ("label.volume_name", "", "label.create"),
            FormKind::Mount => ("label.volume_name", "", "ui.mount_name_ok"),
            FormKind::Delete => ("", "", "label.delete_now"),
            FormKind::DatasetNew => ("zfs_create.name", "zfs_create.props", "label.create"),
            FormKind::DatasetKey => ("zfs_create.key", "", "label.create"),
            FormKind::DatasetSnapshot => ("zfs_create.snap_name", "", "label.create"),
            FormKind::DatasetClone => ("zfs_create.clone_parent", "zfs_create.name", "label.create"),
            FormKind::DatasetDestroy => ("", "", "zfs_create.destroy_now"),
            FormKind::Rename => ("dialog.rename_label", "", "dialog.apply"),
            FormKind::Move => ("dialog.move_label", "", "dialog.move_ok"),
            FormKind::HardLink | FormKind::Reflink => ("dialog.link_source", "dialog.link_at", "label.create"),
            FormKind::Symlink => ("dialog.link_target", "dialog.link_at", "label.create"),
            FormKind::Import => ("label.local_file", "label.volume_name", "label.import_now"),
        }
    }

    /// The field that has a Browse button beside it, and what it chooses.
    fn browse(self) -> Option<(usize, Browse)> {
        match self {
            FormKind::Import => Some((0, Browse::AnyFile)),
            FormKind::OpenPath => Some((0, Browse::Image)),
            FormKind::Move => Some((0, Browse::Folder)),
            FormKind::Symlink | FormKind::HardLink | FormKind::Reflink => Some((1, Browse::Folder)),
            _ => None,
        }
    }

    /// The fields the form cannot do without: (field index, label key).
    fn required(self) -> &'static [(usize, &'static str)] {
        match self {
            FormKind::NewFolder | FormKind::NewSubvolume => &[(0, "label.volume_name")],
            FormKind::Rename => &[(0, "dialog.rename_label")],
            FormKind::Move => &[(0, "dialog.move_label")],
            FormKind::DatasetNew => &[(0, "zfs_create.name")],
            FormKind::DatasetSnapshot => &[(0, "zfs_create.snap_name")],
            FormKind::DatasetClone => &[(1, "zfs_create.name")],
            FormKind::HardLink | FormKind::Reflink => &[(1, "dialog.link_at")],
            FormKind::Symlink => &[(0, "dialog.link_target"), (1, "dialog.link_at")],
            FormKind::Import => &[(0, "label.local_file"), (1, "label.volume_name")],
            FormKind::DatasetKey => &[(0, "zfs_create.key")],
            FormKind::OpenPath => &[(0, "label.source")],
            FormKind::Mount | FormKind::Delete | FormKind::DatasetDestroy => &[],
        }
    }

    /// The forms whose first field is the selected entry (shown, not edited).
    fn has_source(self) -> bool {
        matches!(self, FormKind::HardLink | FormKind::Reflink)
    }
}

struct Form {
    kind: FormKind,
    /// Two fields instead of one.
    two_fields: bool,
    /// A hint paragraph instead of fields (the delete confirmation).
    text_only: bool,
    /// The OK button in the danger color ("Delete now").
    danger: bool,
    /// What the delete confirmation lists: name and whether it is a folder.
    names: Vec<(String, bool)>,
}

impl Form {
    /// A form with one field and OK / Cancel.
    fn new(kind: FormKind) -> Form {
        Form { kind, two_fields: false, text_only: false, danger: false, names: Vec::new() }
    }
}

enum Answer {
    Cancelled,
    One(String),
    Two(String, String),
    /// The Explorer view: the folder name and whether it writes.
    Mount(String, bool),
    Confirmed,
}

/// What this part of the window keeps, on its thread.
struct Local {
    state: RefCell<DialogState>,
    /// The path the open dataset dialog acts on.
    pending: RefCell<String>,
    /// What the open confirmation destroys, and whether it is a snapshot.
    pending_destroy: RefCell<(String, bool)>,
    /// (parent, name, properties) of the dataset whose key is being asked.
    pending_new: RefCell<(String, String, String)>,
    /// The mode the Explorer view dialog starts on.
    mount_write: std::cell::Cell<bool>,
}

thread_local! {
    static LOCAL: Local = Local {
        state: RefCell::new(DialogState::default()),
        pending: RefCell::new(String::new()),
        pending_destroy: RefCell::new((String::new(), false)),
        pending_new: RefCell::new((String::new(), String::new(), String::new())),
        mount_write: std::cell::Cell::new(false),
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

#[derive(Default)]
struct DialogState {
    result: Option<Answer>,
    done: bool,
    hwnd: isize,
    btn_ok: RECT,
    btn_cancel: RECT,
    btn_browse: RECT,
    hot: Btn,
    /// The painted button that has the keyboard focus (same numbers as
    /// `hot`), or none when a field has it.
    vfocus: Btn,
    /// The entries the delete confirmation lists.
    names: Vec<(String, bool)>,
    danger: bool,
    /// Tells the dialogs apart when painting.
    kind: FormKind,
    /// The Explorer view dialog: 0 = read-only, 1 = read and write.
    mode: u8,
    /// Its two mode rows (read-only, read and write).
    radios: [RECT; 2],
}

/// A painted control the pointer or the keyboard focus can be on.
#[derive(Clone, Copy, Default, PartialEq)]
enum Btn {
    #[default]
    None,
    Ok,
    Cancel,
    Browse,
    /// The mode rows of the Explorer view dialog.
    Mode,
}

/// What a Browse button chooses.
#[derive(Clone, Copy, PartialEq)]
enum Browse {
    /// Any file of this computer.
    AnyFile,
    /// A disk image of this computer.
    Image,
    /// A folder of the volume.
    Folder,
}

/// The image dialog of "Open image": the common dialog with the disk image
/// filters. Returns the chosen path.
pub fn open_image_dialog() -> Option<String> {
    // The same list as the drag: the raw extensions and every container's.
    // A sparse bundle and a Parallels disk are folders: their Info.plist and
    // DiskDescriptor.xml stand for them in the dialog.
    let mut exts: Vec<String> = rawfscore::container::image_extensions()
        .iter()
        .map(|e| (*e).to_string())
        .collect();
    exts.push("plist".to_string());
    exts.push("xml".to_string());
    file_dialog(&appwin::tr("disk.open_image"), &exts)
}

const OFN_FILEMUSTEXIST: u32 = 0x1000;
pub(crate) const OFN_EXPLORER: u32 = 0x80000;
/// The folder the process works in stays as it was (the dialog would move it to the chosen one).
pub(crate) const OFN_NOCHANGEDIR: u32 = 0x8;

/// Says in the log why a common dialog did not open (0 is a plain cancel).
pub(crate) fn note_dialog_failure() {
    // SAFETY: no preconditions.
    let code = unsafe { CommDlgExtendedError() };
    if code != 0 {
        rawfscore::applog::warn(&format!("the file dialog failed: 0x{code:04X}"));
    }
}

/// The common "open" dialog of this computer: the files with the extensions
/// `exts` (all of them when empty) first, then "all files".
fn file_dialog(title: &str, exts: &[String]) -> Option<String> {
    unsafe {
        // Room for the longest path Windows takes.
        let mut buf = vec![0u16; 32768];
        // The filter pairs, wide, NUL-terminated: "Disk images\0*.img;...\0All files\0*.*\0\0".
        let mut filter: Vec<u16> = Vec::new();
        if !exts.is_empty() {
            filter.extend(appwin::tr("filter.images").encode_utf16());
            filter.push(0);
            let pats: Vec<String> = exts.iter().map(|ext| format!("*.{ext}")).collect();
            filter.extend(pats.join(";").encode_utf16());
            filter.push(0);
        }
        filter.extend(appwin::tr("filter.all").encode_utf16());
        filter.push(0);
        filter.extend("*.*".encode_utf16());
        filter.push(0);
        filter.push(0);
        let mut ofn: OPENFILENAMEW = core::mem::zeroed();
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = appwin::main_hwnd();
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        let t = w(title);
        ofn.lpstrTitle = t.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;
        if theme::with_native_caption(|| GetOpenFileNameW(&mut ofn)) != 0 {
            let s = crate::util::from_wide(&buf);
            (!s.is_empty()).then_some(s)
        } else {
            note_dialog_failure();
            None
        }
    }
}

/// Any file of this computer.
pub fn any_file(title: &str) -> Option<String> {
    file_dialog(title, &[])
}

fn ask(kind: FormKind, seed: &Answer) {
    let two_fields = matches!(seed, Answer::Two(..));
    show(&Form { two_fields, ..Form::new(kind) }, seed);
}

pub fn ask_rename(name: &str) {
    ask(FormKind::Rename, &Answer::One(name.to_string()));
}

/// Hard link: the selected entry (the source, not editable) and where the
/// new name goes (its full path).
pub fn ask_hard_link(source: &str, at: &str) {
    ask(
        FormKind::HardLink,
        &Answer::Two(source.to_string(), at.to_string()),
    );
}

/// Reflink copy: the selected file (the source, not editable) and the full
/// path of the copy.
pub fn ask_reflink(source: &str, at: &str) {
    ask(
        FormKind::Reflink,
        &Answer::Two(source.to_string(), at.to_string()),
    );
}

/// Symbolic link: what it points to (the selected entry, when there is one)
/// and where it is created (its full path).
pub fn ask_symlink(target: &str, at: &str) {
    ask(
        FormKind::Symlink,
        &Answer::Two(target.to_string(), at.to_string()),
    );
}

/// Move: the folder of the volume that receives the selected entry.
pub fn ask_move(folder: &str) {
    ask(FormKind::Move, &Answer::One(folder.to_string()));
}

/// A path typed by hand (image or device).
pub fn ask_path() {
    ask(FormKind::OpenPath, &Answer::One(String::new()));
}

/// Import: the local file (with Browse) and the name inside the volume.
pub fn ask_import() {
    ask(FormKind::Import, &Answer::Two(String::new(), String::new()));
}

/// New subvolume (btrfs): the name.
pub fn ask_new_subvolume() {
    ask(FormKind::NewSubvolume, &Answer::One(String::new()));
}

/// New dataset (ZFS): the name and the properties (`name=value,...`); the
/// parent is the dataset at `parent`, remembered for the answer.
pub fn ask_new_dataset(parent: &str) {
    local(|u| &u.pending, |p| *p.borrow_mut() = parent.to_string());
    ask(FormKind::DatasetNew, &Answer::Two(String::new(), String::new()));
}

/// The key of a new encryption root: asked after the new dataset dialog
/// when its properties turn encryption on.
fn ask_new_key(parent: &str, name: &str, props: &str) {
    local(|u| &u.pending_new, |p| *p.borrow_mut() = (parent.to_string(), name.to_string(), props.to_string()));
    ask(FormKind::DatasetKey, &Answer::One(String::new()));
}

/// Whether the properties of a new dataset ask for encryption.
fn wants_key(props: &str) -> bool {
    props
        .split(',')
        .filter_map(|p| p.split_once('='))
        .any(|(n, v)| n.trim() == "encryption" && v.trim() != "off")
}

/// Snapshot (ZFS): the name; the dataset is at `path`.
pub fn ask_snapshot(path: &str) {
    local(|u| &u.pending, |p| *p.borrow_mut() = path.to_string());
    ask(FormKind::DatasetSnapshot, &Answer::One(String::new()));
}

/// Clone (ZFS): the folder of the parent dataset and the name; the snapshot
/// folder is `snapshot`.
pub fn ask_clone(snapshot: &str) {
    local(|u| &u.pending, |p| *p.borrow_mut() = snapshot.to_string());
    ask(FormKind::DatasetClone, &Answer::Two("/".to_string(), String::new()));
}

/// The confirmation of destroying the dataset or snapshot at `path`.
pub fn confirm_destroy(path: &str, name: &str, snapshot: bool) {
    local(|u| &u.pending_destroy, |p| *p.borrow_mut() = (path.to_string(), snapshot));
    confirm_delete_titled(FormKind::DatasetDestroy, vec![(name.to_string(), false)]);
}

/// The Explorer view dialog: the folder name, offered as `name`, and the mode
/// (it starts on read and write when `write`).
pub fn ask_mount_name(name: &str, write: bool) {
    local(|u| &u.mount_write, |m| m.set(write));
    ask(FormKind::Mount, &Answer::One(name.to_string()));
}

/// What the Explorer view dialog warns of: the risk paragraph of each mode
/// (read-only, read and write) and the paragraph about the volume leaving
/// the window, which is the same for both.
fn mount_warnings(tr: &dyn Fn(&str) -> String) -> ([String; 2], String) {
    ([tr("ui.mount_warn"), tr("ui.mount_warn_write")], tr("ui.mount_leaves"))
}

/// The height the warnings of the Explorer view dialog need at `width`: the
/// taller of the two, so the window does not change with the mode.
fn mount_warn_height(width: i32) -> i32 {
    theme::with_dc(null_mut(), |dc| {
        let f = theme::shared();
        let blank = theme::measure(dc, "A", f.lead, None).1;
        let (risks, leaves) = mount_warnings(&appwin::tr);
        let leaves_h = theme::measure(dc, &leaves, f.lead, Some(width)).1;
        risks
            .iter()
            .map(|risk| theme::measure(dc, risk, f.bold, Some(width)).1 + blank + leaves_h)
            .max()
            .unwrap_or(0)
    })
}

/// Where the mode label and its two rows of the Explorer view dialog are, in
/// a client area `right` wide: (label, read-only row, read and write row,
/// top of the warning).
fn mount_rows(right: i32) -> (RECT, [RECT; 2], i32) {
    let row = |top: i32| RECT { left: theme::s(16), top: theme::s(top), right: right - theme::s(16), bottom: theme::s(top + 26) };
    let label = RECT { left: theme::s(16), top: theme::s(78), right: right - theme::s(16), bottom: theme::s(96) };
    (label, [row(100), row(128)], theme::s(166))
}

/// New folder: the name.
pub fn ask_new_folder() {
    ask(FormKind::NewFolder, &Answer::One(String::new()));
}

/// How many names the delete confirmation lists before "and N more".
const DELETE_NAMES: usize = 6;

/// The delete confirmation of these entries (name, is a folder): no fields,
/// a red button, Cancel as default, and what will be deleted listed.
pub fn confirm_delete(names: Vec<(String, bool)>) {
    confirm_delete_titled(FormKind::Delete, names);
}

/// A confirmation with the red button.
fn confirm_delete_titled(kind: FormKind, names: Vec<(String, bool)>) {
    show(
        &Form { text_only: true, danger: true, names, ..Form::new(kind) },
        &Answer::Cancelled,
    );
}

/// The height of the delete confirmation for `n` entries (design pixels).
fn delete_height(n: usize) -> i32 {
    let lines = n.min(DELETE_NAMES) + usize::from(n > DELETE_NAMES);
    let count = if n > 1 { 26 } else { 0 };
    (60 + lines as i32 * 20 + count + 56).max(148)
}

/// A window title from the text of a menu command: without the "..." that
/// only announces a dialog.
pub fn plain_title(t: &str) -> String {
    t.trim_end_matches(['.', '\u{2026}', ' ']).to_string()
}

/// The dialog's window, centred over `owner`, its client area sized for `form`.
fn create_window(form: &Form, owner: HWND) -> Option<HWND> {
    unsafe {
        shell::ensure_class(CLASS, Some(proc));
        let title = plain_title(&appwin::tr(form.kind.title_key()));
        // The client size follows the content: fields or hint, then buttons.
        let wd = theme::s(460);
        let ht = if form.kind == FormKind::Mount {
            theme::s(166 + 70) + mount_warn_height(wd - theme::s(32))
        } else if form.text_only {
            theme::s(delete_height(form.names.len()))
        } else if form.two_fields {
            theme::s(192)
        } else {
            theme::s(130)
        };
        let hwnd = shell::create_popup(CLASS, &title, WS_CLIPCHILDREN, wd, ht, owner);
        if hwnd.is_null() {
            return None;
        }
        // The client area is wd x ht, in the middle of the owner and on screen.
        shell::place_centered(hwnd, owner, wd, ht);
        Some(hwnd)
    }
}

/// Sees a message of the dialog before the loop dispatches it: tracks the
/// input, moves between the painted buttons, and lets the dialog manager do
/// the rest. True when the message is dealt with.
fn dialog_message(hwnd: HWND, msg: &MSG) -> bool {
    unsafe {
        shell::follow_input(hwnd, msg);
        if msg.message == WM_KEYDOWN && key_nav(hwnd, msg.wParam as u16) {
            shell::redraw_all(hwnd);
            return true;
        }
        IsDialogMessageW(hwnd, msg) != 0
    }
}

/// Hands what the dialog decided to the job that does it.
fn dispatch(form: &Form, answer: Answer) {
    use rawfscore::app::TaskOp;
    let change = |op| appwin::send_job(appwin::Job::Change(op));
    match answer {
        Answer::Cancelled => {
            if form.kind == FormKind::Mount {
                crate::mountwin::cancel();
            }
        }
        Answer::Mount(t, write) => crate::mountwin::begin(&t, write),
        Answer::One(t) => match form.kind {
            FormKind::OpenPath if !t.trim().is_empty() => {
                appwin::select_volume(t.trim().to_string(), 0);
            }
            FormKind::NewFolder => appwin::send_job(appwin::Job::Mkdir(t)),
            FormKind::NewSubvolume if !t.trim().is_empty() => {
                change(TaskOp::Subvolume(t));
            }
            FormKind::Rename if !t.trim().is_empty() => change(TaskOp::Rename(t)),
            FormKind::DatasetKey if !t.is_empty() => {
                let (parent, name, props) = local(|u| &u.pending_new, |p| std::mem::take(&mut *p.borrow_mut()));
                change(TaskOp::DatasetNew {
                    parent,
                    name,
                    props,
                    secret: t,
                });
            }
            FormKind::DatasetSnapshot if !t.trim().is_empty() => {
                let path = local(|u| &u.pending, |p| p.borrow().clone());
                change(TaskOp::DatasetSnapshot {
                    path,
                    name: t,
                    recursive: false,
                });
            }
            FormKind::Move if !t.trim().is_empty() => {
                let folder = t.trim().replace('\\', "/");
                let asked = folder.clone();
                let there = appwin::read_apart(move |volume| volume.as_fs().list(&asked).is_ok());
                if there != Some(true) {
                    crate::msgbox::info(
                        crate::draw::Shape::Warn,
                        &appwin::tr("status.no_folder"),
                    );
                } else if appwin::several_marked() {
                    // every marked row goes
                    let names = appwin::acted_entries()
                        .into_iter()
                        .map(|(n, _)| n)
                        .collect();
                    change(TaskOp::MoveMany { names, folder });
                } else {
                    change(TaskOp::Rename(folder));
                }
            }
            _ => {}
        },
        Answer::Two(first, second) => match form.kind {
            FormKind::DatasetNew if !first.trim().is_empty() => {
                let parent = local(|u| &u.pending, |p| p.borrow().clone());
                if wants_key(&second) {
                    ask_new_key(&parent, &first, &second);
                } else {
                    change(TaskOp::DatasetNew {
                        parent,
                        name: first,
                        props: second,
                        secret: String::new(),
                    });
                }
            }
            FormKind::DatasetClone if !second.trim().is_empty() => {
                let snapshot = local(|u| &u.pending, |p| p.borrow().clone());
                change(TaskOp::DatasetClone {
                    snapshot,
                    parent: first,
                    name: second,
                });
            }
            FormKind::HardLink => {
                if !second.trim().is_empty() {
                    change(TaskOp::HardLink(second));
                }
            }
            FormKind::Reflink => {
                if !second.trim().is_empty() {
                    change(TaskOp::Reflink(second));
                }
            }
            FormKind::Symlink => {
                if !first.is_empty() && !second.trim().is_empty() {
                    change(TaskOp::Symlink {
                        target: first,
                        name: second,
                    });
                }
            }
            // Import: local may come from the Browse dialog of this
            // session; both fields go to the job.
            FormKind::Import => appwin::send_job(appwin::Job::Import(first, second)),
            _ => {}
        },
        Answer::Confirmed if form.kind == FormKind::DatasetDestroy => {
            let (path, snapshot) = local(|u| &u.pending_destroy, |p| p.borrow().clone());
            change(TaskOp::DatasetDestroy { path, recursive: !snapshot });
        }
        Answer::Confirmed => {
            let names = form.names.iter().map(|n| n.0.clone()).collect();
            appwin::send_job(appwin::Job::DeleteMany(names));
        }
    }
}

fn show(form: &Form, seed: &Answer) {
    unsafe {
        let owner = appwin::dialog_owner();
        let Some(hwnd) = create_window(form, owner) else {
            // No window, no answer: what waits for one is let go.
            dispatch(form, Answer::Cancelled);
            return;
        };
        // The EDITs (borderless; the box around them is painted).
        // The key of a new encryption root is typed hidden.
        let style = if form.kind == FormKind::DatasetKey { ES_PASSWORD as u32 } else { 0 };
        let make_edit = |id: i32, text: &str| shell::create_edit(hwnd, id, text, style);
        let seed_text1 = match seed {
            Answer::One(t) => t.clone(),
            Answer::Two(t, _) => t.clone(),
            _ => String::new(),
        };
        let seed_text2 = match seed {
            Answer::Two(_, n) => n.clone(),
            _ => String::new(),
        };
        if !form.text_only {
            make_edit(ID_EDIT1, &seed_text1);
            if form.two_fields {
                make_edit(ID_EDIT2, &seed_text2);
            }
        }
        local(|u| &u.state, |s| {
            *s.borrow_mut() = DialogState {
                result: None,
                done: false,
                hwnd: hwnd as isize,
                btn_ok: RECT::default(),
                btn_cancel: RECT::default(),
                btn_browse: RECT::default(),
                hot: Btn::None,
                // The delete confirmation starts on Cancel, its default.
                vfocus: if form.text_only { Btn::Cancel } else { Btn::None },
                names: form.names.clone(),
                danger: form.danger,
                kind: form.kind,
                mode: u8::from(local(|u| &u.mount_write, std::cell::Cell::get) && form.kind == FormKind::Mount),
                radios: [RECT::default(); 2],
            };
        });
        place_edits(hwnd, form.kind.browse().map(|b| b.0));
        // The controls exist now: they get the theme (the window and its
        // caption icon got theirs when it was placed).
        theme::skin(hwnd);
        let first = GetDlgItem(hwnd, ID_EDIT1);
        if form.kind.has_source() && !first.is_null() {
            // The source is the selected entry: shown, not edited.
            SendMessageW(first, EM_SETREADONLY, 1, 0);
        }
        let focus = if form.kind.has_source() {
            GetDlgItem(hwnd, ID_EDIT2)
        } else {
            first
        };
        shell::run_modal(
            hwnd,
            owner,
            if focus.is_null() { hwnd } else { focus },
            || !local(|u| &u.state, |s| s.borrow().done),
            |m| dialog_message(hwnd, m),
        );
        let answer = local(|u| &u.state, |s| s.borrow_mut().result.take())
            .unwrap_or(Answer::Cancelled);
        DestroyWindow(hwnd);
        dispatch(form, answer);
    }
}

/// Where the keyboard focus can be: a field, or one of the painted buttons.
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Edit(i32),
    Button(Btn),
}

/// The focus order: the fields (Browse after the one it belongs to), then
/// Cancel and OK.
fn slots(hwnd: HWND) -> Vec<Slot> {
    let browsing = local(|u| &u.state, |s| s.borrow().kind).browse().map(|b| b.0);
    let mut out = Vec::new();
    for (index, id) in [ID_EDIT1, ID_EDIT2].into_iter().enumerate() {
        if unsafe { GetDlgItem(hwnd, id) }.is_null() {
            continue;
        }
        out.push(Slot::Edit(id));
        if browsing == Some(index) {
            out.push(Slot::Button(Btn::Browse));
        }
    }
    if local(|u| &u.state, |s| s.borrow().kind) == FormKind::Mount {
        out.push(Slot::Button(Btn::Mode));
    }
    out.push(Slot::Button(Btn::Cancel));
    out.push(Slot::Button(Btn::Ok));
    out
}

/// Tab and Shift+Tab move through `slots`; Enter or Space presses the
/// painted button that has the focus. True when the key was used.
fn key_nav(hwnd: HWND, vk: u16) -> bool {
    let at = local(|u| &u.state, |s| s.borrow().vfocus);
    match vk {
        VK_TAB => {
            let order = slots(hwnd);
            let now = match at {
                Btn::None => {
                    let f = unsafe { GetFocus() };
                    order
                        .iter()
                        .copied()
                        .find(|sl| matches!(sl, Slot::Edit(id) if unsafe { GetDlgItem(hwnd, *id) } == f))
                        .unwrap_or(order[0])
                }
                button => Slot::Button(button),
            };
            match shell::next_stop(vk, &order, now, |_| true) {
                Slot::Edit(id) => {
                    local(|u| &u.state, |s| s.borrow_mut().vfocus = Btn::None);
                    unsafe {
                        let edit = GetDlgItem(hwnd, id);
                        shell::focus_field(edit);
                    }
                }
                Slot::Button(button) => {
                    local(|u| &u.state, |s| s.borrow_mut().vfocus = button);
                    // The window itself holds the focus, so the field lets go.
                    unsafe { SetFocus(hwnd) };
                }
            }
            true
        }
        // The mode rows: Space and the arrows pick the other one.
        VK_SPACE | VK_LEFT..=VK_DOWN if at == Btn::Mode => {
            local(|u| &u.state, |s| {
                let mut s = s.borrow_mut();
                s.mode = 1 - s.mode;
            });
            unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
            true
        }
        _ if shell::presses(vk) && at != Btn::None => {
            match at {
                Btn::Ok | Btn::Mode => submit(hwnd, accept(hwnd)),
                Btn::Cancel => finish(Answer::Cancelled),
                _ => unsafe {
                    SendMessageW(hwnd, WM_COMMAND, ID_BROWSE as usize, 0);
                },
            }
            true
        }
        _ => false,
    }
}

/// The box of the first or second field, in a client area `right` wide.
fn field_box(index: i32, browsing: Option<usize>, right: i32) -> RECT {
    let top = theme::s(32) + index * theme::s(62);
    // The first of two fields leaves room for the Browse button.
    let browse = if browsing == Some(index as usize) {
        theme::s(96)
    } else {
        0
    };
    RECT {
        left: theme::s(16),
        top,
        right: right - theme::s(16) - browse,
        bottom: top + theme::s(32),
    }
}

fn place_edits(hwnd: HWND, browsing: Option<usize>) {
    unsafe {
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        for (index, id) in [ID_EDIT1, ID_EDIT2].into_iter().enumerate() {
            let edit = GetDlgItem(hwnd, id);
            if edit.is_null() {
                continue;
            }
            let b = field_box(index as i32, browsing, rc.right);
            shell::place_in_box(edit, b, 7);
        }
    }
}

fn edit_text(id: i32) -> String {
    crate::util::item_text(local(|u| &u.state, |s| s.borrow().hwnd) as HWND, id)
}

/// The Browse button: the file dialog, or the folder chooser of the volume.
fn browse(hwnd: HWND) {
    let Some((at, kind)) = local(|u| &u.state, |s| s.borrow().kind).browse() else {
        return;
    };
    let id = if at == 0 { ID_EDIT1 } else { ID_EDIT2 };
    let field = unsafe { GetDlgItem(hwnd, id) };
    if field.is_null() {
        return;
    }
    let chosen = match kind {
        Browse::AnyFile => any_file(&appwin::tr("dialog.import_title")),
        Browse::Image => open_image_dialog(),
        Browse::Folder => {
            // The menu opens under the Browse button.
            let b = local(|u| &u.state, |s| s.borrow().btn_browse);
            let mut pt = windows_sys::Win32::Foundation::POINT {
                x: b.left,
                y: b.bottom,
            };
            unsafe { ClientToScreen(hwnd, &mut pt) };
            let typed = edit_text(id).trim().replace('\\', "/");
            // A link is made in the folder of the typed path; a move goes to it.
            let (start, name) = if at == 1 {
                match typed.rsplit_once('/') {
                    Some(("", n)) => ("/".to_string(), n.to_string()),
                    Some((d, n)) => (d.to_string(), n.to_string()),
                    None => ("/".to_string(), typed.clone()),
                }
            } else {
                (typed, String::new())
            };
            let folder = crate::menu::with_owner(hwnd, || crate::folderpick::pick(&start, pt.x, pt.y, theme::s(280)));
            folder.map(|f| {
                if at == 1 {
                    if f == "/" {
                        format!("/{name}")
                    } else {
                        format!("{f}/{name}")
                    }
                } else {
                    f
                }
            })
        }
    };
    if let Some(p) = chosen {
        // The name inside the volume starts as the name of the chosen file
        // (and follows a second choice while the user has not edited it).
        if kind == Browse::AnyFile && at == 0 {
            let base = |s: &str| s.rsplit(['\\', '/']).next().unwrap_or("").to_string();
            let name = unsafe { GetDlgItem(hwnd, ID_EDIT2) };
            let old = base(&edit_text(ID_EDIT1));
            let now = edit_text(ID_EDIT2);
            if !name.is_null() && (now.trim().is_empty() || now == old) {
                unsafe { SetWindowTextW(name, w(&base(&p)).as_ptr()) };
            }
        }
        unsafe { SetWindowTextW(field, w(&p).as_ptr()) };
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    }
}

/// The answer of the OK button: delete confirmation, one field or two.
fn accept(hwnd: HWND) -> Answer {
    unsafe {
        if GetDlgItem(hwnd, ID_EDIT1).is_null() {
            Answer::Confirmed
        } else if local(|u| &u.state, |s| s.borrow().kind) == FormKind::Mount {
            Answer::Mount(edit_text(ID_EDIT1), local(|u| &u.state, |s| s.borrow().mode) == 1)
        } else if GetDlgItem(hwnd, ID_EDIT2).is_null() {
            Answer::One(edit_text(ID_EDIT1))
        } else {
            Answer::Two(edit_text(ID_EDIT1), edit_text(ID_EDIT2))
        }
    }
}

/// Enter: in the delete confirmation the default is Cancel.
fn keyboard_accept(hwnd: HWND) -> Answer {
    match accept(hwnd) {
        Answer::Confirmed => Answer::Cancelled,
        other => other,
    }
}

/// The answer of OK or Enter: an empty field the dialog needs gets a message
/// and the dialog stays open, never silence.
fn submit(hwnd: HWND, a: Answer) {
    let dataset_key = local(|u| &u.state, |s| s.borrow().kind) == FormKind::DatasetKey;
    if !matches!(a, Answer::One(_) | Answer::Two(..) | Answer::Mount(..)) {
        return finish(a);
    }
    for &(index, label) in local(|u| &u.state, |s| s.borrow().kind).required() {
        let id = if index == 0 { ID_EDIT1 } else { ID_EDIT2 };
        if unsafe { GetDlgItem(hwnd, id) }.is_null() || !edit_text(id).trim().is_empty() {
            continue;
        }
        // once per dialog: Enter held on an empty field must not fill the log
        static TOLD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if TOLD.swap(hwnd as usize, std::sync::atomic::Ordering::Relaxed) != hwnd as usize {
            rawfscore::applog::info("form not sent: a required field is empty");
        }
        let text = appwin::tr("dialog.field_required").replace("{0}", &appwin::tr(label));
        crate::menu::with_owner(hwnd, || crate::msgbox::info(crate::draw::Shape::Warn, &text));
        unsafe { SetFocus(GetDlgItem(hwnd, id)) };
        return;
    }
    if dataset_key {
        // The typed key leaves the field once the form is accepted.
        // SAFETY: a live control of this dialog and a NUL-terminated string.
        unsafe { SetWindowTextW(GetDlgItem(hwnd, ID_EDIT1), w("").as_ptr()) };
    }
    finish(a);
}

fn finish(a: Answer) {
    local(|u| &u.state, |s| {
        let mut s = s.borrow_mut();
        if s.done {
            return;
        }
        s.result = Some(a);
        s.done = true;
    });
}

/// "3 files", "2 folders" or "5 items (2 folders, 3 files)", worded by `tr`.
pub fn kind_count(tr: impl Fn(&str) -> String, dirs: usize, files: usize) -> String {
    if dirs == 0 {
        tr("dialog.props_n_files").replace("{0}", &files.to_string())
    } else if files == 0 {
        tr("dialog.props_n_dirs").replace("{0}", &dirs.to_string())
    } else {
        rawfscore::lang::fill_text(&tr("dialog.props_n_mixed"), &[&(dirs + files), &dirs, &files])
    }
}

/// The mode rows of the Explorer view dialog and the warning of the mode
/// chosen: the risk paragraph in bold red, then the one about the volume
/// leaving the window.
fn draw_mount_mode(dc: HDC, g: &Gfx, pal: &Pal, f: &theme::Fonts, rc: &RECT, tr: &dyn Fn(&str) -> String) {
    let (mode, focused) = local(|u| &u.state, |s| {
        let s = s.borrow();
        (s.mode, s.vfocus == Btn::Mode)
    });
    let (label, rows, warn_top) = mount_rows(rc.right);
    theme::text(dc, &tr("ui.mount_mode"), &label, f.small, pal.dim, 0);
    for (i, key) in ["ui.mount_mode_ro", "ui.mount_mode_rw"].into_iter().enumerate() {
        let row = rows[i];
        let on = usize::from(mode) == i;
        if on && focused {
            g.round(&row, theme::s(6), None, Some(pal.accent));
        }
        let size = theme::s(16);
        let top = row.top + (row.bottom - row.top - size) / 2;
        let ring = RECT { left: row.left + theme::s(8), top, right: row.left + theme::s(8) + size, bottom: top + size };
        g.round(&ring, size / 2, Some(pal.card), Some(if on { pal.accent } else { pal.btn_line }));
        if on {
            let d = theme::s(8);
            let dot = RECT { left: ring.left + d / 2, top: ring.top + d / 2, right: ring.left + d / 2 + d, bottom: ring.top + d / 2 + d };
            g.round(&dot, d / 2, Some(pal.accent), None);
        }
        let text = RECT { left: ring.right + theme::s(10), top: row.top, right: row.right, bottom: row.bottom };
        theme::text(dc, &tr(key), &text, f.lead, pal.ink, 0);
    }
    local(|u| &u.state, |s| s.borrow_mut().radios = rows);
    let (risks, leaves) = mount_warnings(tr);
    let (risk, leaves) = (&risks[usize::from(mode)], &leaves);
    let width = rc.right - theme::s(32);
    let red = pal.tone(crate::draw::Shape::Err).1;
    let blank = theme::measure(dc, "A", f.lead, None).1;
    let h = theme::measure(dc, risk, f.bold, Some(width)).1;
    let r1 = RECT { left: theme::s(16), top: warn_top, right: rc.right - theme::s(16), bottom: warn_top + h };
    theme::paragraph(dc, risk, &r1, f.bold, red);
    let r2 = RECT { top: r1.bottom + blank, bottom: r1.bottom + blank + theme::measure(dc, leaves, f.lead, Some(width)).1, ..r1 };
    theme::paragraph(dc, leaves, &r2, f.lead, pal.ink);
}

/// The labelled boxes of a form, with Browse and the mount choices where the
/// form has them.
fn paint_fields(hwnd: HWND, dc: HDC, g: &Gfx, pal: &Pal, f: &theme::Fonts, rc: &RECT, tr: &dyn Fn(&str) -> String) {
    let (st_hot, vfocus, kind) = local(|u| &u.state, |s| {
        let s = s.borrow();
        (s.hot, s.vfocus, s.kind)
    });
    let browse = kind.browse();
    let (label1_key, label2_key, _) = kind.labels();
    let fields = [(ID_EDIT1, label1_key), (ID_EDIT2, label2_key)];
    for (index, (id, key)) in fields.into_iter().enumerate() {
        // SAFETY: a dialog item of `hwnd` (NULL when there is none).
        let edit = unsafe { GetDlgItem(hwnd, id) };
        if edit.is_null() {
            continue;
        }
        let b = field_box(index as i32, browse.map(|b| b.0), rc.right);
        let label = RECT { left: b.left, top: b.top - theme::s(20), right: b.right, bottom: b.top };
        theme::text(dc, &tr(key), &label, f.small, pal.dim, 0);
        // SAFETY: asking the focus window.
        let line = if unsafe { GetFocus() } == edit { pal.accent } else { pal.btn_line };
        g.round(&b, theme::s(6), Some(pal.card), Some(line));
    }
    // The Browse button (Import only).
    if let Some((at, _)) = browse {
        let first = field_box(at as i32, Some(at), rc.right);
        let bb = RECT {
            left: first.right + theme::s(8),
            top: first.top,
            right: rc.right - theme::s(16),
            bottom: first.bottom,
        };
        local(|u| &u.state, |s| s.borrow_mut().btn_browse = bb);
        theme::button(
            g,
            pal,
            f,
            &bb,
            "…",
            theme::Kind::Secondary,
            theme::BtnState { hot: st_hot == Btn::Browse, focus: vfocus == Btn::Browse, enabled: true },
        );
    }
    if kind == FormKind::Mount {
        draw_mount_mode(dc, g, pal, f, rc, tr);
    }
}

/// The question, then what is about to be deleted: every entry up to a few,
/// "and N more", and the count when several.
fn paint_delete_list(dc: HDC, pal: &Pal, f: &theme::Fonts, rc: &RECT, tr: &dyn Fn(&str) -> String) {
    let names = local(|u| &u.state, |s| s.borrow().names.clone());
    let hr = RECT {
        left: theme::s(16),
        top: theme::s(16),
        right: rc.right - theme::s(16),
        bottom: theme::s(56),
    };
    let hint = if local(|u| &u.state, |s| s.borrow().kind) == FormKind::DatasetDestroy {
        "zfs_create.destroy_hint"
    } else {
        "dialog.delete_hint"
    };
    theme::paragraph_cut(dc, &tr(hint), &hr, f.lead, pal.ink);
    let mut y = theme::s(60);
    let line = |y: i32| RECT {
        left: theme::s(16),
        top: y,
        right: rc.right - theme::s(16),
        bottom: y + theme::s(20),
    };
    for (name, dir) in names.iter().take(DELETE_NAMES) {
        let shown = if *dir { format!("{name}/") } else { name.clone() };
        theme::text(dc, &shown, &line(y), f.lead, pal.ink, 0);
        theme::tips_if_cut(dc, &shown, &line(y), f.lead);
        y += theme::s(20);
    }
    if names.len() > DELETE_NAMES {
        let more =
            tr("dialog.props_more").replace("{0}", &(names.len() - DELETE_NAMES).to_string());
        theme::text(dc, &more, &line(y), f.lead, pal.dim, 0);
        y += theme::s(20);
    }
    if names.len() > 1 {
        let dirs = names.iter().filter(|n| n.1).count();
        let files = names.len() - dirs;
        let count = kind_count(tr, dirs, files);
        theme::text(dc, &count, &line(y + theme::s(6)), f.small, pal.dim, 0);
    }
}

/// OK and Cancel, right-aligned along the bottom.
fn paint_dialog_buttons(g: &Gfx, pal: &Pal, f: &theme::Fonts, rc: &RECT, tr: &dyn Fn(&str) -> String, ok_key: &str) {
    let (st_hot, vfocus, danger) = local(|u| &u.state, |s| {
        let s = s.borrow();
        (s.hot, s.vfocus, s.danger)
    });
    // The buttons, right-aligned.
    let by = rc.bottom - theme::s(48);
    let ok_label = tr(ok_key);
    let cancel_label = tr("label.cancel");
    let kind = if danger { theme::Kind::Danger } else { theme::Kind::Primary };
    // As wide as the labels need (the cancel button first).
    let row = theme::button_row(
        &[(theme::Kind::Secondary, &cancel_label), (kind, &ok_label)],
        theme::s(110),
        rc.right - theme::s(16),
        rc.right - theme::s(32),
        by,
        by + theme::s(34),
    );
    let (cancel_r, ok_r) = (row[0], row[1]);
    local(|u| &u.state, |s| s.borrow_mut().btn_ok = ok_r);
    theme::button(
        g,
        pal,
        f,
        &ok_r,
        &ok_label,
        kind,
        theme::BtnState { hot: st_hot == Btn::Ok, focus: vfocus == Btn::Ok, enabled: true },
    );
    local(|u| &u.state, |s| s.borrow_mut().btn_cancel = cancel_r);
    theme::button(
        g,
        pal,
        f,
        &cancel_r,
        &cancel_label,
        theme::Kind::Secondary,
        theme::BtnState { hot: st_hot == Btn::Cancel, focus: vfocus == Btn::Cancel, enabled: true },
    );
}

fn paint(hwnd: HWND) {
    unsafe {
        shell::paint_page(hwnd, |dc, g, pal, f, rc| {
            appwin::with_app(|app| {
                let danger = local(|u| &u.state, |s| s.borrow().danger);
                let kind = local(|u| &u.state, |s| s.borrow().kind);
                let (_, _, ok_key) = kind.labels();
                let text_only = GetDlgItem(hwnd, ID_EDIT1).is_null();
                let tr = |k: &str| app.ui.lang.tr(k);
                if !text_only {
                    paint_fields(hwnd, dc, &g, &pal, &f, &rc, &tr);
                } else if danger {
                    paint_delete_list(dc, &pal, &f, &rc, &tr);
                }
                paint_dialog_buttons(&g, &pal, &f, &rc, &tr, ok_key);
            });
        });
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SIZE => {
                InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => shell::plain_control_colors(wp),
            WM_COMMAND => {
                // EN_SETFOCUS / EN_KILLFOCUS: the box outline follows.
                if shell::field_focus_moved(hwnd, wp) {
                    // A field took the focus (a click): no painted button has it.
                    local(|u| &u.state, |s| s.borrow_mut().vfocus = Btn::None);
                }
                match wp & 0xffff {
                    x if x == ID_BROWSE as usize => browse(hwnd),
                    1 => submit(hwnd, keyboard_accept(hwnd)),
                    2 => finish(Answer::Cancelled),
                    _ => {}
                }
                0
            }
            WM_KEYDOWN => {
                match wp as u16 {
                    VK_ESCAPE => finish(Answer::Cancelled),
                    VK_RETURN => submit(hwnd, keyboard_accept(hwnd)),
                    _ => {}
                }
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = crate::util::xy(lp);
                let in_r = |r: &RECT| crate::util::inside(r, x, y);
                let (ok_r, cancel_r, browse_r) = local(|u| &u.state, |s| {
                    let s = s.borrow();
                    (s.btn_ok, s.btn_cancel, s.btn_browse)
                });
                let radios = local(|u| &u.state, |s| s.borrow().radios);
                let picked = radios.iter().position(|r| r.right > r.left && in_r(r));
                if let Some(i) = picked {
                    local(|u| &u.state, |s| {
                        let mut s = s.borrow_mut();
                        s.mode = i as u8;
                        s.vfocus = Btn::Mode;
                    });
                    // The window itself holds the focus, so the field lets go.
                    SetFocus(hwnd);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                } else if in_r(&ok_r) {
                    submit(hwnd, accept(hwnd));
                } else if in_r(&cancel_r) {
                    finish(Answer::Cancelled);
                } else if browse_r.right > browse_r.left && in_r(&browse_r) {
                    SendMessageW(hwnd, WM_COMMAND, ID_BROWSE as usize, 0);
                }
                0
            }
            WM_ACTIVATE => 0,
            _ => shell::page_proc(
                (hwnd, msg, wp, lp),
                || paint(hwnd),
                || finish(Answer::Cancelled),
                |x, y| {
                    let in_r = |r: &RECT| crate::util::inside(r, x, y);
                    let h = local(|u| &u.state, |s| {
                        let s = s.borrow();
                        if in_r(&s.btn_ok) {
                            Btn::Ok
                        } else if in_r(&s.btn_cancel) {
                            Btn::Cancel
                        } else if s.btn_browse.right > s.btn_browse.left && in_r(&s.btn_browse) {
                            Btn::Browse
                        } else {
                            Btn::None
                        }
                    });
                    local(|u| &u.state, |s| std::mem::replace(&mut s.borrow_mut().hot, h) != h)
                },
            ),
        }
    }
}
