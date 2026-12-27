//! The properties window of one entry, or of several (the header
//! lists up to five and what differs shows as a mixed box until it is
//! touched; only what was touched is applied): the nine read/write/execute
//! boxes and the three special bits, the octal number and the `ls -l` text
//! (the same mode, kept in step both ways), one list of shortcuts, the owner
//! (names read from the volume), the two Linux marks, the extended
//! attributes and the equivalent commands. One Apply sends everything.
//!
//! Everything is painted like the rest of the program: boxes and drop-down
//! fields are owner-drawn buttons (Tab and Space work as in any window); the
//! number, the owner and the attribute fields are EDITs inside a painted
//! box; the drop lists open the program's own menu. Cancel and Apply are
//! painted too: Tab reaches them after the last field, Enter or Space
//! presses the one in focus.
use crate::util::{EN_SETFOCUS, EN_KILLFOCUS, EN_CHANGE, EM_SETSEL, EM_SETREADONLY};
use crate::appwin;
use crate::menu;
use crate::shell;
use crate::theme::{self, Gfx, Pal};
use core::cell::{Cell, RefCell};
use core::ptr::null_mut;
use rawfscore::perm;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetDlgCtrlID, SW_HIDE, ShowWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_SHIFT, VK_TAB};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::DRAWITEMSTRUCT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, 
    EnableWindow, GetFocus, GetKeyState, SetFocus,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::util::w;

const CLASS: &str = "RawFSManagerProperties";
/// The twelve mode boxes are 400..=411 (the order of `perm::BITS`).
const ID_BIT0: i32 = 400;
const ID_IMMUTABLE: i32 = 420;
const ID_APPEND: i32 = 421;
const ID_MODE: i32 = 430;
const ID_USER: i32 = 431;
const ID_PRESET: i32 = 432;
const ID_USER_DD: i32 = 434;
const ID_GROUP_DD: i32 = 435;
const ID_GROUP: i32 = 438;
const ID_AX_NAME: i32 = 440;
const ID_AX_VALUE: i32 = 441;
const ID_AX_SET: i32 = 442;
const ID_AX_REMOVE: i32 = 443;

// Layout, in design pixels (scaled when used). The window is a grey page
// with white cards, as the rest of the program: the header, the permissions,
// the owner and marks, the extended attributes.
const W: i32 = 640;
const M: i32 = 16;
const CARD_X: i32 = 8;
const HEAD_Y: i32 = 8;
/// The header card of one entry (several entries grow it by `DY`).
const HEAD_H: i32 = 50;
const PERM_TOP: i32 = 66;
const Y_PERM_T: i32 = 74;
const Y_GRID_H: i32 = 96;
const Y_GRID: i32 = 116;
const GRID_X: i32 = 100;
const GRID_COL: i32 = 84;
const SPECIAL_X: i32 = 360;
const Y_SHORT: i32 = 206;
const Y_ERR: i32 = 242;
const PERM_B: i32 = 264;
const OWN_TOP: i32 = 272;
const Y_OWN_T: i32 = 280;
const Y_USER: i32 = 302;
const Y_GROUP: i32 = 338;
const Y_OWN_HINT: i32 = 374;
const MARKS_X: i32 = 330;
const Y_IMM: i32 = 302;
const Y_APP: i32 = 360;
const OWN_B: i32 = 418;
const AX_TOP: i32 = 426;
const Y_AX_T: i32 = 434;
const Y_AX_LIST: i32 = 454;
const AX_HEAD: i32 = 22;
const AX_ROW: i32 = 24;
const AX_ROWS: usize = 3;
const Y_AX_EDIT: i32 = 556;
const AX_B: i32 = 594;
/// With several entries the attributes card is only a note.
const AX_B_MANY: i32 = AX_TOP + 92;
/// The attribute fields with several entries (no list, so they sit higher).
const Y_AXM_EDIT: i32 = AX_TOP + 52;
const Y_FOOT: i32 = 602;
/// What the header shows of several entries, at most.
const NAMES_SHOWN: usize = 5;
/// The line of a name in the header of several entries.
const NAME_LINE: i32 = 18;
/// What a mixed box showed before: still taken as "not touched".
const DASH: &str = "\u{2014}";

/// A field with "?" in it (or empty) differs between the entries and has
/// not been touched.
fn is_blank(text: &str) -> bool {
    let t = text.trim();
    t.is_empty() || t == DASH || t.contains('?')
}

/// What this part of the window keeps, on its thread.
struct Local {
    /// What the format of the open volume keeps (the rest is dimmed).
    caps: Cell<Option<rawfscore::fs_engine::PropCaps>>,
    /// How far the body moves down for a taller header, and how far the
    /// footer moves up when the attributes card is only a note.
    shift: Cell<(i32, i32)>,
    state: RefCell<Option<State>>,
}

thread_local! {
    static LOCAL: Local = const {
        Local {
            caps: Cell::new(None),
            shift: Cell::new((0, 0)),
            state: RefCell::new(None),
        }
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

/// One extended attribute in the window.
struct Attr {
    name: String,
    value: Vec<u8>,
    /// The value it had when the window opened (`None`: a new attribute).
    orig: Option<Vec<u8>>,
    removed: bool,
}

/// The owner or the group.
struct Owner {
    id: u32,
    /// The entries differ and none was chosen yet.
    mixed: bool,
    /// One was chosen here.
    set: bool,
}

/// A mark of the entries: immutable or append-only.
struct Mark {
    on: bool,
    mixed: bool,
    touched: bool,
    /// As the first entry had it when the window opened.
    was: bool,
}

/// The attribute list as it is on screen.
#[derive(Default)]
struct AttrPane {
    sel: Option<usize>,
    scroll: usize,
    /// The selected attribute holds bytes that are not text.
    binary: bool,
    /// The rows on screen and the attribute each one shows.
    rows: Vec<(RECT, usize)>,
    list: RECT,
}

struct State {
    hwnd: isize,
    /// The entries: name, full path, folder or not.
    items: Vec<(String, String, bool)>,
    /// Shown for consultation only.
    view_only: bool,
    /// More than one entry: only what is touched is applied.
    many: bool,
    /// The dates of the only entry, as one line.
    dates: String,
    /// Files and folders together (no shortcut list then).
    mixed_kinds: bool,
    mode: u16,
    /// Mode bits on which the entries differ and that are not touched yet.
    mixed: u16,
    /// Mode bits the person set (all of them for one entry).
    touched: u16,
    uid: Owner,
    gid: Owner,
    /// Every entry is a folder.
    is_dir: bool,
    immutable: Mark,
    append: Mark,
    users: Vec<(u32, String)>,
    groups: Vec<(u32, String)>,
    attrs: Vec<Attr>,
    /// Several entries: the attributes to set (`Some`) or remove (`None`) on all.
    many_attrs: Vec<(String, Option<Vec<u8>>)>,
    pane: AttrPane,
    /// A field is being written by the program, not typed.
    updating: bool,
    /// Why the window cannot be applied (the key of the message).
    bad: Option<&'static str>,
    done: bool,
    accepted: bool,
    hot: u8, // a FOOT_ value
    /// The painted button that has the keyboard focus (1 = Apply, 2 =
    /// Cancel), 0 when a control has it.
    vfocus: u8,
    btn_ok: RECT,
    btn_cancel: RECT,
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    local(|u| &u.state, |s| s.borrow_mut().as_mut().map(f))
}

/// One entry the window shows.
pub struct Item {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub immutable: bool,
    pub append: bool,
    pub times: rawfscore::fs_core::Times,
}

/// What the window needs to know about the entries (the extended attributes
/// only of a single one).
pub struct Props {
    pub items: Vec<Item>,
    pub attributes: Vec<(String, Vec<u8>)>,
    pub users: Vec<(u32, String)>,
    pub groups: Vec<(u32, String)>,
    /// What the format of the volume has: what it lacks is switched off.
    pub caps: rawfscore::fs_engine::PropCaps,
    /// The volume is not open for writing: everything is shown, nothing can
    /// be changed and there is only Close.
    pub view_only: bool,
}

/// A rectangle in design pixels, as it is (the header).
fn sc0(x: i32, y: i32, wd: i32, h: i32) -> RECT {
    RECT {
        left: theme::s(x),
        top: theme::s(y),
        right: theme::s(x + wd),
        bottom: theme::s(y + h),
    }
}

/// A rectangle of the body: below the header, whatever its height.
fn sc(x: i32, y: i32, wd: i32, h: i32) -> RECT {
    sc0(x, y + local(|u| &u.shift, Cell::get).0, wd, h)
}

/// A rectangle of the footer: also moved by the attributes card.
fn scf(x: i32, y: i32, wd: i32, h: i32) -> RECT {
    let (dy, fy) = local(|u| &u.shift, Cell::get);
    sc0(x, y + dy + fy, wd, h)
}

/// The row of the attribute fields (higher with several entries).
fn ax_y() -> i32 {
    if local(|u| &u.shift, Cell::get).1 != 0 {
        Y_AXM_EDIT
    } else {
        Y_AX_EDIT
    }
}

fn text_of(id: i32) -> String {
    let hwnd = with(|s| s.hwnd).unwrap_or(0) as HWND;
    crate::util::item_text(hwnd, id)
}

/// Writes a field without the change being taken for typing.
fn set_text(hwnd: HWND, id: i32, text: &str) {
    // SAFETY: `hwnd` is the dialog of the caller; a control that is gone gives null, which is checked, and the
    // text is a NUL-terminated local that lives through the call.
    unsafe {
        let was = with(|s| core::mem::replace(&mut s.updating, true)).unwrap_or(false);
        let h = GetDlgItem(hwnd, id);
        if !h.is_null() {
            SetWindowTextW(h, w(text).as_ptr());
        }
        with(|s| s.updating = was);
    }
}

fn resolve(text: &str, table: &[(u32, String)]) -> Option<u32> {
    let t = text.trim();
    t.parse()
        .ok()
        .or_else(|| table.iter().find(|(_, n)| n == t).map(|(i, _)| *i))
}

/// What the text of the owner (`user`) or group field means: nothing
/// (still "differs"), an id, or neither (`None`).
fn owner_id(s: &State, user: bool, text: &str) -> Option<Option<u32>> {
    let (mixed, table) = if user {
        (s.uid.mixed, &s.users)
    } else {
        (s.gid.mixed, &s.groups)
    };
    if mixed && is_blank(text) {
        Some(None)
    } else {
        resolve(text, table).map(Some)
    }
}

/// The owner (`user`) or group the person chose.
fn set_owner_id(s: &mut State, user: bool, n: u32) {
    if user {
        (s.uid.id, s.uid.mixed, s.uid.set) = (n, false, true);
    } else {
        (s.gid.id, s.gid.mixed, s.gid.set) = (n, false, true);
    }
}

fn show_id(id: u32, table: &[(u32, String)]) -> String {
    table
        .iter()
        .find(|(i, _)| *i == id)
        .map_or_else(|| id.to_string(), |(_, n)| n.clone())
}

const LF_MARK: &str = "\u{23ce}";
const CR_MARK: &str = "\u{240d}";

/// The bytes of a value typed in the field. `old` is the value being
/// replaced: left untouched it comes back as it was, and one that holds the
/// marks themselves keeps them.
fn typed_value(text: &str, old: Option<&[u8]>) -> Vec<u8> {
    if let Some(old) = old {
        if value_text(old).0 == text {
            return old.to_vec();
        }
        if core::str::from_utf8(old).is_ok_and(|t| t.contains(LF_MARK) || t.contains(CR_MARK)) {
            return text.as_bytes().to_vec();
        }
    }
    text.replace(LF_MARK, "\n").replace(CR_MARK, "\r").into_bytes()
}

/// The text of an attribute value and whether it is not text.
fn value_text(v: &[u8]) -> (String, bool) {
    match core::str::from_utf8(v) {
        // one line in the field: the line ends are shown as marks
        Ok(t) => (t.replace('\n', LF_MARK).replace('\r', CR_MARK), false),
        Err(_) => (
            appwin::tr("dialog.xattr_binary").replace("{0}", &v.len().to_string()),
            true,
        ),
    }
}

/// The name of the macOS ACL attribute (APFS and HFS+).
const SECURITY: &str = "com.apple.system.Security";

/// What the list and the value field show for attribute `name`: the text of
/// the value, and whether it is not editable text. The macOS access control
/// list is shown as its entries (`group:staff deny read; user:501 audit
/// write,success`), all of them, allow and deny and audit, and only for
/// reading: the POSIX view above it is what edits it, and the entries the
/// POSIX view cannot say stay as they are.
fn attr_text(name: &str, v: &[u8], is_dir: bool, users: &[(u32, String)], groups: &[(u32, String)]) -> (String, bool) {
    if name == SECURITY
        && let Ok(acl) = rawfscore::fs_kauth::decode(v)
        && !acl.aces.is_empty()
    {
        use rawfscore::fs_kauth::Who;
        let name_of = |who: Who| match who {
            Who::User(n) => users.iter().find(|(i, _)| *i == n).map(|(_, t)| t.clone()),
            Who::Group(n) => groups.iter().find(|(i, _)| *i == n).map(|(_, t)| t.clone()),
        };
        return (rawfscore::fs_kauth::describe(&acl, is_dir, &name_of).join("; "), true);
    }
    value_text(v)
}

fn presets(is_dir: bool) -> &'static [perm::Preset] {
    if is_dir {
        &perm::DIR_PRESETS[..]
    } else {
        &perm::FILE_PRESETS[..]
    }
}

/// The label of the shortcut field: the shortcut the mode matches, or
/// "Custom".
fn preset_label() -> String {
    let (mode, is_dir, mixed, kinds) =
        with(|s| (s.mode, s.is_dir, s.mixed, s.mixed_kinds)).unwrap_or((0, false, 0, false));
    if kinds {
        return appwin::tr("dialog.perm_shortcut_off");
    }
    if mixed != 0 {
        return appwin::tr("dialog.perm_custom");
    }
    match perm::find_preset(presets(is_dir), mode) {
        Some(i) => {
            let p = &presets(is_dir)[i];
            format!("{} ({})", appwin::tr(p.key), perm::to_octal(p.mode))
        }
        None => appwin::tr("dialog.perm_custom"),
    }
}

/// Brings everything that shows the mode to the current one.
fn refresh(hwnd: HWND, from_number: bool) {
    // SAFETY: `hwnd` is the dialog of the caller; a control that is gone only makes the redraw a no-op, and the
    // null rectangle asks for the whole window.
    unsafe {
        let Some((mode, mixed)) = with(|s| (s.mode, s.mixed)) else {
            return;
        };
        if !from_number {
            let t = if mixed != 0 {
                perm::octal_mixed(mode, mixed)
            } else {
                perm::to_octal(mode)
            };
            set_text(hwnd, ID_MODE, &t);
        }
        for id in (ID_BIT0..ID_BIT0 + 12).chain([ID_IMMUTABLE, ID_APPEND, ID_PRESET]) {
            // a null window would repaint the whole screen
            let control = GetDlgItem(hwnd, id);
            if !control.is_null() {
                InvalidateRect(control, std::ptr::null(), 0);
            }
        }
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

fn make_edit(hwnd: HWND, id: i32, text: &str) {
    let b = box_of(id);
    // SAFETY: `hwnd` is the dialog of the caller and `h` is the edit just made by `create_edit`.
    unsafe {
        let h = shell::create_edit(hwnd, id, text, 0);
        shell::place_in_box(h, b, 5);
    }
}

fn make_button(hwnd: HWND, id: i32, r: RECT) {
    // SAFETY: `hwnd` is the dialog of the caller; the class and window names are NUL-terminated locals that
    // live through the call, and the new window is owned by the dialog.
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        // BS_OWNERDRAW: drawn by the window, Tab and Space as usual.
        CreateWindowExW(
            0,
            w("BUTTON").as_ptr(),
            w("").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | 0xB,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            hwnd,
            id as HMENU,
            hinst,
            null_mut(),
        );
    }
}

/// The height of the header card for `n` entries (design pixels).
fn head_height(n: usize) -> i32 {
    if n <= 1 {
        return HEAD_H + NAME_LINE; // the line of the dates
    }
    let lines = n.min(NAMES_SHOWN) + usize::from(n > NAMES_SHOWN);
    10 + lines as i32 * NAME_LINE + 4 + NAME_LINE + 6
}

/// "Modified: … · Created: … · Accessed: …", with the dates the volume keeps.
fn date_line(t: rawfscore::fs_core::Times) -> String {
    [("column.modified", t.modified), ("column.created", t.created), ("column.accessed", t.accessed)]
        .into_iter()
        .filter_map(|(key, stamp)| {
            let date = rawfscore::filetime::display(stamp?);
            (!date.is_empty()).then(|| format!("{}: {date}", appwin::tr(key)))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Opens the window for the entries and, when Apply is chosen, sends the
/// change.
/// What the entries have in common, and where they differ.
struct Shared {
    many: bool,
    mixed: u16,
    mode: u16,
    uid_mixed: bool,
    gid_mixed: bool,
    imm_mixed: bool,
    app_mixed: bool,
    any_dir: bool,
    all_dir: bool,
}

fn share(items: &[Item]) -> Shared {
    let first = &items[0];
    let many = items.len() > 1;
    // What the entries share, and the bits on which they differ.
    let mut mixed = 0u16;
    for it in items {
        mixed |= (it.mode ^ first.mode) & 0o7777;
    }
    let mode = first.mode & 0o7777 & !mixed;
    let differ = |f: &dyn Fn(&Item) -> bool| items.iter().any(|i| f(i) != f(first));
    let (uid_mixed, gid_mixed) = (
        differ(&|i| i.uid == first.uid),
        differ(&|i| i.gid == first.gid),
    );
    let (imm_mixed, app_mixed) = (differ(&|i| i.immutable), differ(&|i| i.append));
    let any_dir = items.iter().any(|i| i.is_dir);
    let all_dir = items.iter().all(|i| i.is_dir);
    Shared {
        many,
        mixed,
        mode,
        uid_mixed,
        gid_mixed,
        imm_mixed,
        app_mixed,
        any_dir,
        all_dir,
    }
}

/// The dialog's window, centred over `owner`.
fn create_window(owner: HWND, dy: i32, fy: i32) -> Option<HWND> {
    // SAFETY: `owner` is a window of the caller; the class is registered here and the window made by
    // `create_popup` is checked for null before it is used.
    unsafe {
        shell::ensure_class(CLASS, Some(proc));
        let (wd, ht) = (theme::s(W), theme::s(Y_FOOT + dy + fy + 34 + 16));
        let hwnd = shell::create_popup(CLASS, &appwin::tr("dialog.props_title"), WS_CLIPCHILDREN, wd, ht, owner);
        if hwnd.is_null() {
            return None;
        }
        shell::place_centered(hwnd, owner, wd, ht);
        Some(hwnd)
    }
}

/// The state of a fresh dialog.
fn initial_state(p: Props, hwnd: HWND, sh: &Shared) -> State {
    let first = &p.items[0];
    let Shared {
        many,
        mixed,
        mode,
        uid_mixed,
        gid_mixed,
        imm_mixed,
        app_mixed,
        any_dir,
        all_dir,
    } = *sh;
    State {
        view_only: p.view_only,
        hwnd: hwnd as isize,
        items: p
            .items
            .iter()
            .map(|i| (i.name.clone(), i.path.clone(), i.is_dir))
            .collect(),
        dates: if many { String::new() } else { date_line(first.times) },
        many,
        mixed_kinds: any_dir && !all_dir,
        mode,
        mixed,
        touched: if many { 0 } else { 0o7777 },
        uid: Owner { id: first.uid, mixed: uid_mixed, set: false },
        gid: Owner { id: first.gid, mixed: gid_mixed, set: false },
        is_dir: all_dir,
        immutable: Mark { on: first.immutable && !imm_mixed, mixed: imm_mixed, touched: false, was: first.immutable },
        append: Mark { on: first.append && !app_mixed, mixed: app_mixed, touched: false, was: first.append },
        users: p.users,
        groups: p.groups,
        many_attrs: Vec::new(),
        attrs: p
            .attributes
            .into_iter()
            .map(|(name, value)| Attr {
                name,
                orig: Some(value.clone()),
                value,
                removed: false,
            })
            .collect(),
        pane: AttrPane::default(),
        updating: true,
        bad: None,
        done: false,
        accepted: false,
        hot: 0,
        vfocus: 0,
        btn_ok: RECT::default(),
        btn_cancel: RECT::default(),
    }
}

/// The child controls, in tab order.
fn make_controls(hwnd: HWND, mode_text: &str, user_text: &str, group_text: &str) {
    // Tab order: the nine boxes, the special bits, the shortcut, the
    // number, the owner, the marks, the attributes.
    for row in 0..3 {
        for col in 0..3 {
            make_button(
                hwnd,
                ID_BIT0 + row * 3 + col,
                sc(GRID_X + col * GRID_COL, Y_GRID + row * 26, 28, 22),
            );
        }
    }
    for k in 0..3 {
        make_button(
            hwnd,
            ID_BIT0 + 9 + k,
            sc(SPECIAL_X, Y_GRID + k * 26, W - SPECIAL_X - M, 22),
        );
    }
    make_button(hwnd, ID_PRESET, sc(GRID_X, Y_SHORT, 250, 30));
    make_edit(hwnd, ID_MODE, mode_text);
    make_edit(hwnd, ID_USER, user_text);
    make_button(hwnd, ID_USER_DD, sc(254, Y_USER, 30, 30));
    make_edit(hwnd, ID_GROUP, group_text);
    make_button(hwnd, ID_GROUP_DD, sc(254, Y_GROUP, 30, 30));
    make_button(hwnd, ID_IMMUTABLE, sc(MARKS_X, Y_IMM, W - MARKS_X - M, 22));
    make_button(hwnd, ID_APPEND, sc(MARKS_X, Y_APP, W - MARKS_X - M, 22));
    make_edit(hwnd, ID_AX_NAME, "user.");
    make_edit(hwnd, ID_AX_VALUE, "");
    make_button(hwnd, ID_AX_SET, sc(442, ax_y(), 80, 30));
    make_button(hwnd, ID_AX_REMOVE, sc(530, ax_y(), W - 530 - M, 30));
}

/// A format that keeps no modes, owners or marks: those parts are greyed out
/// (classic HFS has only the locked mark).
fn apply_caps(hwnd: HWND, caps: rawfscore::fs_engine::PropCaps) {
    // SAFETY: `hwnd` is the dialog of the caller; a control that is gone gives null and the call then fails
    // harmlessly.
    unsafe {
        local(|u| &u.caps, |c| c.set(Some(caps)));
        if only_locked() {
            // The only attribute of this format.
            set_text(hwnd, ID_AX_NAME, FINDER_INFO);
        }
        let mut off: Vec<i32> = Vec::new();
        if !caps.modes {
            off.extend((ID_BIT0..ID_BIT0 + 12).chain([ID_PRESET, ID_MODE]));
        }
        if !caps.owner {
            off.extend([ID_USER, ID_USER_DD, ID_GROUP, ID_GROUP_DD]);
        }
        if !caps.immutable {
            off.push(ID_IMMUTABLE);
        }
        if !caps.append {
            off.push(ID_APPEND);
        }
        if !caps.xattrs {
            off.extend([ID_AX_NAME, ID_AX_VALUE, ID_AX_SET, ID_AX_REMOVE]);
        }
        if only_locked() {
            // The Finder info is binary: the window cannot type it, so only
            // Remove (which clears it) stays.
            off.extend([ID_AX_NAME, ID_AX_VALUE, ID_AX_SET]);
        }
        for id in off {
            EnableWindow(GetDlgItem(hwnd, id), 0);
        }
    }
}

/// Consultation: nothing can be changed. The fields stay readable (and can
/// be copied from), the boxes and lists do not answer, and what only serves
/// to change something is not shown.
fn apply_view_only(hwnd: HWND) {
    // SAFETY: `hwnd` is the dialog of the caller; a control that is gone gives null and the call then fails
    // harmlessly.
    unsafe {
        for id in (ID_BIT0..ID_BIT0 + 12).chain([ID_PRESET, ID_IMMUTABLE, ID_APPEND]) {
            EnableWindow(GetDlgItem(hwnd, id), 0);
        }
        for id in [ID_USER_DD, ID_GROUP_DD, ID_AX_SET, ID_AX_REMOVE] {
            ShowWindow(GetDlgItem(hwnd, id), SW_HIDE);
        }
        for id in [ID_MODE, ID_USER, ID_GROUP, ID_AX_NAME, ID_AX_VALUE] {
            SendMessageW(GetDlgItem(hwnd, id), EM_SETREADONLY, 1, 0);
        }
    }
    set_text(hwnd, ID_AX_NAME, "");
}

fn view_only() -> bool {
    with(|s| s.view_only).unwrap_or(false)
}

/// Whether the control shows something the format keeps: when it is off only
/// because nothing may change, it is drawn as usual.
fn shown_for_reading(id: i32) -> bool {
    let Some(caps) = local(|u| &u.caps, Cell::get) else { return false };
    view_only()
        && match id {
            ID_PRESET | ID_MODE => caps.modes,
            ID_USER | ID_GROUP => caps.owner,
            ID_IMMUTABLE => caps.immutable,
            ID_APPEND => caps.append,
            ID_AX_NAME | ID_AX_VALUE => caps.xattrs,
            _ => (ID_BIT0..ID_BIT0 + 12).contains(&id) && caps.modes,
        }
}

/// Sees a message of the dialog before the loop dispatches it: tracks the
/// input, the tooltips of cut text, the keys between the painted buttons;
/// the dialog manager does the rest. True when the message is dealt with.
fn dialog_message(hwnd: HWND, msg: &MSG) -> bool {
    // SAFETY: `hwnd` is the dialog of the caller and `msg` is the message the loop just took, which lives
    // through the call.
    unsafe {
        shell::follow_input(hwnd, msg);
        if msg.message == WM_MOUSEMOVE && msg.hwnd != hwnd && GetParent(msg.hwnd) == hwnd {
            // The pointer is over a control (the shortcut, say): its cut
            // text still gets the window's tooltip.
            let mut pt = POINT {
                x: (msg.lParam & 0xffff) as i16 as i32,
                y: ((msg.lParam >> 16) & 0xffff) as i16 as i32,
            };
            ClientToScreen(msg.hwnd, &mut pt);
            ScreenToClient(hwnd, &mut pt);
            theme::tips_hover(hwnd, pt.x, pt.y);
        }
        if msg.message == WM_KEYDOWN && key_nav(hwnd, msg.wParam as u16) {
            shell::redraw_all(hwnd);
            return true;
        }
        IsDialogMessageW(hwnd, msg) != 0
    }
}

pub fn ask(p: Props) {
    // SAFETY: every handle is the dialog's own or one just made here; the window is destroyed once, after the
    // modal loop ends, and the state is taken out of the thread-local before it.
    unsafe {
        if p.items.is_empty() {
            return;
        }
        let sh = share(&p.items);
        let first = &p.items[0];
        let dy = head_height(p.items.len()) - HEAD_H;
        let fy = if sh.many { AX_B_MANY - AX_B } else { 0 };
        local(|u| &u.shift, |c| c.set((dy, fy)));
        let owner = appwin::dialog_owner();
        let Some(hwnd) = create_window(owner, dy, fy) else {
            return;
        };
        let Shared { uid_mixed, gid_mixed, mixed, mode, .. } = sh;
        let user_text = if uid_mixed {
            "?".to_string()
        } else {
            show_id(first.uid, &p.users)
        };
        let group_text = if gid_mixed {
            "?".to_string()
        } else {
            show_id(first.gid, &p.groups)
        };
        let mode_text = if mixed != 0 {
            perm::octal_mixed(mode, mixed)
        } else {
            perm::to_octal(mode)
        };
        let caps = p.caps;
        let view_only = p.view_only;
        let keep_shortcut = !(sh.many && sh.any_dir && !sh.all_dir);
        let mixed = sh.mixed;
        let st = initial_state(p, hwnd, &sh);
        local(|u| &u.state, |s| *s.borrow_mut() = Some(st));
        make_controls(hwnd, &mode_text, &user_text, &group_text);
        if !keep_shortcut {
            // No shortcut list for files and folders together.
            EnableWindow(GetDlgItem(hwnd, ID_PRESET), 0);
        }
        apply_caps(hwnd, caps);
        if view_only {
            apply_view_only(hwnd);
        }
        with(|s| s.updating = false);
        refresh(hwnd, false);
        // The controls exist now: they get the theme (the window and its
        // caption icon got theirs when it was placed).
        theme::skin(hwnd);
        let mode_edit = GetDlgItem(hwnd, ID_MODE);
        if mixed != 0 {
            SendMessageW(mode_edit, EM_SETSEL, 0, -1);
        }
        shell::run_modal(
            hwnd,
            owner,
            mode_edit,
            || !with(|s| s.done).unwrap_or(true),
            |m| dialog_message(hwnd, m),
        );
        let answer = local(|u| &u.state, |s| s.borrow_mut().take());
        DestroyWindow(hwnd);
        local(|u| &u.shift, |c| c.set((0, 0)));
        if let Some(st) = answer.filter(|s| s.accepted) {
            send(st);
        }
    }
}

/// Sends what the window decided.
fn send(st: State) {
    use rawfscore::app::{TaskOp, Touched};
    if !st.many {
        let protect = ((st.immutable.on, st.append.on) != (st.immutable.was, st.append.was))
            .then_some((st.immutable.on, st.append.on));
        let attrs = st
            .attrs
            .iter()
            .filter_map(|a| {
                if a.removed {
                    a.orig.is_some().then(|| (a.name.clone(), None))
                } else if a.orig.as_ref() != Some(&a.value) {
                    Some((a.name.clone(), Some(a.value.clone())))
                } else {
                    None
                }
            })
            .collect();
        appwin::send_job(appwin::Job::Change(TaskOp::Permissions {
            mode: perm::to_octal(st.mode),
            owner: format!("{}:{}", st.uid.id, st.gid.id),
            protect,
            attrs,
        }));
        return;
    }
    let what = Touched {
        set: st.mode & st.touched,
        clear: !st.mode & st.touched & 0o7777,
        uid: st.uid.set.then_some(st.uid.id),
        gid: st.gid.set.then_some(st.gid.id),
        immutable: st.immutable.touched.then_some(st.immutable.on),
        append: st.append.touched.then_some(st.append.on),
        attrs: st.many_attrs.clone(),
    };
    if what == Touched::default() {
        return;
    }
    let names = st.items.into_iter().map(|(n, _, _)| n).collect();
    appwin::send_job(appwin::Job::Change(TaskOp::PermissionsMany { names, what }));
}

// The painted buttons at the foot.
const FOOT_NONE: u8 = 0;
const FOOT_OK: u8 = 1;
const FOOT_CANCEL: u8 = 2;

/// The painted button that has the keyboard focus (1 = Apply, 2 = Cancel):
/// only while the window itself holds the focus.
fn painted_focus(hwnd: HWND) -> u8 {
    // SAFETY: a plain query of the focus.
    if unsafe { GetFocus() } == hwnd {
        with(|s| s.vfocus).unwrap_or(0)
    } else {
        0
    }
}

/// Tab reaches Cancel and Apply after the last control (and Shift+Tab
/// leaves them backwards); Enter or Space presses the one in focus. True
/// when the key was used.
fn key_nav(hwnd: HWND, vk: u16) -> bool {
    let at = painted_focus(hwnd);
    // SAFETY: a plain query of a key state.
    let back = unsafe {
        GetKeyState(VK_SHIFT.into())
    } < 0;
    // A control the format does not keep is disabled and takes no focus: then the other button.
    let to_control = |id: i32| {
        // SAFETY: `hwnd` is the dialog of the caller; a control that is gone gives null, which is not enabled.
        let control = unsafe { GetDlgItem(hwnd, id) };
        // SAFETY: a plain query; null gives false.
        let usable = unsafe { IsWindowEnabled(control) } != 0;
        with(|s| s.vfocus = if usable { FOOT_NONE } else if back { FOOT_OK } else { FOOT_CANCEL });
        // SAFETY: the control, or the dialog of the caller.
        unsafe { SetFocus(if usable { control } else { hwnd }) };
    };
    // Consultation has no boxes to reach and only one button.
    let view = view_only();
    let (first, last) = if view { (ID_MODE, ID_AX_VALUE) } else { (ID_BIT0, ID_AX_REMOVE) };
    let to_button = |n: u8| {
        let n = if view { FOOT_CANCEL } else { n };
        with(|s| s.vfocus = n);
        // The window itself holds the focus, so the control lets go.
        // SAFETY: `hwnd` is the dialog of the caller.
        unsafe { SetFocus(hwnd) };
    };
    match vk {
        VK_TAB => match (at, back) {
            (FOOT_CANCEL, false) if view => to_control(first),
            (FOOT_CANCEL, false) => to_button(FOOT_OK),
            (FOOT_CANCEL, true) => to_control(last),
            (FOOT_OK, false) => to_control(first),
            (FOOT_OK, true) => to_button(FOOT_CANCEL),
            _ => {
                // SAFETY: a plain query of the focus.
                let focused = unsafe { GetFocus() };
                // SAFETY: `hwnd` is the dialog of the caller; the handle is only compared.
                let is = |id: i32| focused == unsafe { GetDlgItem(hwnd, id) };
                if !back && is(last) {
                    to_button(FOOT_CANCEL);
                } else if back && is(first) {
                    to_button(FOOT_OK);
                } else {
                    return false;
                }
            }
        },
        _ if shell::presses(vk) && at != FOOT_NONE => {
            if at == FOOT_OK {
                accept(hwnd);
            } else {
                finish(false);
            }
        }
        _ => return false,
    }
    true
}

fn finish(accepted: bool) {
    with(|s| {
        s.accepted = accepted;
        s.done = true;
    });
}

/// Apply: the number, the owner and the group must mean something (a field
/// that differs between the entries and was not touched may stay as it is).
fn accept(hwnd: HWND) {
    // Enter in a field: there is nothing to apply, the window closes.
    if view_only() {
        finish(false);
        return;
    }
    // The texts are read first: `text_of` borrows the state itself.
    let (mode_text, user_text, group_text) =
        (text_of(ID_MODE), text_of(ID_USER), text_of(ID_GROUP));
    let checked = with(|s| {
        let mode_ok =
            (s.mixed != 0 && is_blank(&mode_text)) || perm::parse_octal(&mode_text).is_some();
        let user = owner_id(s, true, &user_text);
        let group = owner_id(s, false, &group_text);
        (mode_ok, user, group)
    })
    .unwrap_or((false, None, None));
    match checked {
        (false, _, _) => {
            with(|s| s.bad = Some("ui.bad_mode"));
        }
        (true, Some(u), Some(g)) => {
            with(|s| {
                if let Some(u) = u {
                    set_owner_id(s, true, u);
                }
                if let Some(g) = g {
                    set_owner_id(s, false, g);
                }
            });
            finish(true);
            return;
        }
        _ => {
            with(|s| s.bad = Some("ui.bad_owner"));
        }
    }
    // SAFETY: `hwnd` is the dialog of the caller; the null rectangle asks for the whole window.
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// A box is turned on, off, or still shows that the entries differ.
const OFF: u8 = 0;
const ON: u8 = 1;
const MIXED: u8 = 2;

fn toggle(hwnd: HWND, id: i32) {
    with(|s| match id {
        ID_IMMUTABLE => {
            s.immutable.on = s.immutable.mixed || !s.immutable.on;
            s.immutable.mixed = false;
            s.immutable.touched = true;
        }
        ID_APPEND => {
            s.append.on = s.append.mixed || !s.append.on;
            s.append.mixed = false;
            s.append.touched = true;
        }
        _ => {
            let Some(bit) = bit_of(id) else { return };
            if s.mixed & bit != 0 {
                s.mode |= bit;
                s.mixed &= !bit;
            } else {
                s.mode ^= bit;
            }
            s.touched |= bit;
        }
    });
    refresh(hwnd, false);
}

/// The mode bit of the box `id`.
fn bit_of(id: i32) -> Option<u16> {
    let at = usize::try_from(id.checked_sub(ID_BIT0)?).ok()?;
    perm::BITS.get(at).copied()
}

fn state_of(id: i32) -> u8 {
    with(|s| match id {
        ID_IMMUTABLE if s.immutable.mixed => MIXED,
        ID_IMMUTABLE => u8::from(s.immutable.on),
        ID_APPEND if s.append.mixed => MIXED,
        ID_APPEND => u8::from(s.append.on),
        _ => {
            let Some(bit) = bit_of(id) else { return OFF };
            if s.mixed & bit != 0 {
                MIXED
            } else {
                u8::from(s.mode & bit != 0)
            }
        }
    })
    .unwrap_or(OFF)
}

/// Classic HFS keeps only the locked mark: no modes, owners or append-only.
fn only_locked() -> bool {
    local(|u| &u.caps, Cell::get).is_some_and(|c| !c.modes && !c.owner && !c.append && c.immutable)
}

/// The color of a part the format does not keep: well apart from the
/// normal ink and from the dim one.
fn faded(pal: &Pal) -> u32 {
    let mix = |a: u32, b: u32| {
        let ch = |s: u32| (((a >> s) & 0xFF) + ((b >> s) & 0xFF)) / 2;
        (ch(16) << 16) | (ch(8) << 8) | ch(0)
    };
    mix(pal.dim, pal.card)
}

/// What the owner-drawn box with `id` says next to itself.
fn box_label(id: i32) -> String {
    match id - ID_BIT0 {
        9 => appwin::tr("dialog.perm_setuid"),
        10 => appwin::tr("dialog.perm_setgid"),
        11 => appwin::tr("dialog.perm_sticky"),
        _ if id == ID_IMMUTABLE && only_locked() => appwin::tr("dialog.perm_locked"),
        _ if id == ID_IMMUTABLE => appwin::tr("dialog.perm_immutable"),
        _ if id == ID_APPEND => appwin::tr("dialog.perm_append"),
        _ => String::new(),
    }
}

/// A drop list opens the program's menu under its button.
fn open_drop(hwnd: HWND, id: i32) {
    // SAFETY: `hwnd` is the dialog of the caller and `r` is a local that lives through the call; the menu is
    // shown with the dialog as owner and the main window is set back as owner before every return.
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(GetDlgItem(hwnd, id), &mut r);
        let (mut labels, mut values) = (Vec::new(), Vec::new());
        let hot;
        if id == ID_PRESET {
            let (mode, is_dir, mixed) =
                with(|s| (s.mode, s.is_dir, s.mixed)).unwrap_or((0, false, 0));
            hot = if mixed == 0 {
                perm::find_preset(presets(is_dir), mode)
            } else {
                None
            };
            for p in presets(is_dir) {
                labels.push(format!(
                    "{} ({})",
                    appwin::tr(p.key),
                    perm::to_octal(p.mode)
                ));
                values.push((p.mode as u32, String::new()));
            }
        } else {
            let user = id == ID_USER_DD;
            let (table, current) = with(|s| {
                if user {
                    (s.users.clone(), s.uid.id)
                } else {
                    (s.groups.clone(), s.gid.id)
                }
            })
            .unwrap_or_default();
            let offered = perm::offered_ids(&table, current, 14);
            hot = offered.iter().position(|i| i.0 == current);
            for (n, name) in offered {
                labels.push(format!("{name} ({n})"));
                values.push((n, name));
            }
        }
        let (x, min_w) = if id == ID_PRESET {
            (theme::anchor_start(r.left, r.right), r.right - r.left)
        } else {
            (
                theme::anchor_end(r.left, r.right, theme::s(220)),
                theme::s(220),
            )
        };
        if labels.is_empty() {
            // No names on this volume: say so, instead of a list that does
            // nothing.
            let note = vec![menu::Item::new(&appwin::tr("dialog.owner_hint_none")).enabled(false)];
            menu::with_owner(hwnd, || menu::pick_hot(note, x, r.bottom, min_w, None));
            return;
        }
        let items = labels
            .iter()
            .enumerate()
            .map(|(i, l)| menu::Item::new(l).checked(hot == Some(i)))
            .collect();
        let picked = menu::with_owner(hwnd, || menu::pick_hot(items, x, r.bottom, min_w, hot));
        let Some((n, name)) = picked.and_then(|i| values.get(i).cloned()) else {
            return;
        };
        match id {
            ID_PRESET => with(|s| {
                s.mode = n as u16;
                s.mixed = 0;
                s.touched = 0o7777;
                s.bad = None;
            })
            .map_or((), |()| refresh(hwnd, false)),
            ID_USER_DD | ID_GROUP_DD => {
                let (edit, field) = if id == ID_USER_DD {
                    (ID_USER, true)
                } else {
                    (ID_GROUP, false)
                };
                set_text(hwnd, edit, &name);
                with(|s| {
                    set_owner_id(s, field, n);
                    s.bad = None;
                });
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            _ => {}
        }
    }
}

/// The attribute list shows the ones not removed.
fn visible(s: &State) -> Vec<usize> {
    (0..s.attrs.len())
        .filter(|&i| !s.attrs[i].removed)
        .collect()
}

fn attr_select(hwnd: HWND, idx: Option<usize>) {
    let Some((name, value, binary)) = with(|s| {
        s.pane.sel = idx;
        let a = idx.and_then(|i| s.attrs.get(i))?;
        let (text, binary) = attr_text(&a.name, &a.value, s.is_dir, &s.users, &s.groups);
        s.pane.binary = binary;
        Some((a.name.clone(), text, binary))
    })
    .flatten() else {
        with(|s| s.pane.binary = false);
        // SAFETY: `hwnd` is the dialog of the caller; the null rectangle asks for the whole window.
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
        return;
    };
    set_text(hwnd, ID_AX_NAME, &name);
    set_text(hwnd, ID_AX_VALUE, &value);
    // SAFETY: `hwnd` is the dialog of the caller; a control that is gone gives null and the call then fails
    // harmlessly.
    unsafe {
        // Bytes that are not text are not edited here.
        SendMessageW(GetDlgItem(hwnd, ID_AX_VALUE), EM_SETREADONLY, (binary || view_only()) as usize, 0);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

const FINDER_INFO: &str = "com.apple.FinderInfo";

fn attr_set(hwnd: HWND) {
    let name = text_of(ID_AX_NAME).trim().to_string();
    let typed = text_of(ID_AX_VALUE);
    if name.is_empty() {
        return;
    }
    // Classic HFS keeps no other attribute than the Finder's own.
    if only_locked() && name != FINDER_INFO {
        return;
    }
    if with(|s| s.many).unwrap_or(false) {
        let value = typed_value(&typed, None);
        with(|s| {
            s.many_attrs.retain(|(n, _)| *n != name);
            s.many_attrs.push((name, Some(value)));
        });
        // SAFETY: `hwnd` is the dialog of the caller; the null rectangle asks for the whole window.
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
        return;
    }
    if with(|s| s.pane.binary && s.pane.sel.is_some_and(|i| s.attrs[i].name == name)).unwrap_or(false) {
        return;
    }
    with(|s| {
        if let Some(i) = s.attrs.iter().position(|a| a.name == name) {
            let value = typed_value(&typed, Some(&s.attrs[i].value));
            s.attrs[i].value = value;
            s.attrs[i].removed = false;
            s.pane.sel = Some(i);
        } else {
            s.attrs.push(Attr {
                name,
                value: typed_value(&typed, None),
                orig: None,
                removed: false,
            });
            s.pane.sel = Some(s.attrs.len() - 1);
        }
        // Scroll so that the changed row shows.
        let vis = visible(s);
        if let Some(at) = vis.iter().position(|&i| Some(i) == s.pane.sel) {
            if at < s.pane.scroll {
                s.pane.scroll = at;
            } else if at >= s.pane.scroll + AX_ROWS {
                s.pane.scroll = at + 1 - AX_ROWS;
            }
        }
    });
    // SAFETY: `hwnd` is the dialog of the caller; the null rectangle asks for the whole window.
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

fn attr_remove(hwnd: HWND) {
    if with(|s| s.many).unwrap_or(false) {
        let name = text_of(ID_AX_NAME).trim().to_string();
        if !name.is_empty() {
            with(|s| {
                s.many_attrs.retain(|(n, _)| *n != name);
                s.many_attrs.push((name, None));
            });
            // SAFETY: `hwnd` is the dialog of the caller; the null rectangle asks for the whole window.
            unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
        }
        return;
    }
    with(|s| {
        if let Some(i) = s.pane.sel.filter(|&i| i < s.attrs.len()) {
            s.attrs[i].removed = true;
        }
        s.pane.sel = None;
        s.pane.binary = false;
        let n = visible(s).len();
        s.pane.scroll = s.pane.scroll.min(n.saturating_sub(AX_ROWS));
    });
    set_text(hwnd, ID_AX_NAME, "user.");
    set_text(hwnd, ID_AX_VALUE, "");
    // SAFETY: `hwnd` is the dialog of the caller; a control that is gone gives null and the call then fails
    // harmlessly.
    unsafe {
        SendMessageW(GetDlgItem(hwnd, ID_AX_VALUE), EM_SETREADONLY, 0, 0);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// The arrow of a drop-down field: a smooth line, not GDI's stair steps.
fn draw_item(di: &DRAWITEMSTRUCT) {
    let pal = Pal::get();
    let f = theme::shared();
    let dc = di.hDC;
    let g = Gfx::new(dc);
    let id = di.CtlID as i32;
    let focus = di.itemState & 0x10 != 0;
    let disabled = di.itemState & 0x4 != 0 && !shown_for_reading(id);
    let r = di.rcItem;
    theme::fill(dc, &r, pal.card);
    match id {
        ID_PRESET | ID_USER_DD | ID_GROUP_DD => {
            // A drop-down field: the shortcut, or just the arrow.
            let line = if focus { pal.accent } else { pal.btn_line };
            g.round(&r, theme::s(6), Some(pal.card), Some(line));
            if id == ID_PRESET {
                let t = RECT {
                    left: r.left + theme::s(10),
                    top: r.top,
                    right: r.right - theme::s(28),
                    bottom: r.bottom,
                };
                let ink = if disabled { faded(&pal) } else { pal.ink };
                theme::text(dc, &preset_label(), &t, f.lead, ink, 0);
                if !disabled && !view_only() {
                    g.chevron_line(r.right - theme::s(16), (r.top + r.bottom) / 2, pal.dim);
                }
            } else {
                // The arrow sits a little further right: no text beside it.
                g.chevron_line(r.right - theme::s(10), (r.top + r.bottom) / 2, pal.dim);
            }
        }
        ID_AX_SET | ID_AX_REMOVE => {
            let key = if id == ID_AX_SET {
                "dialog.xattr_set"
            } else {
                "dialog.xattr_remove"
            };
            theme::button(
                &g,
                &pal,
                &f,
                &r,
                &appwin::tr(key),
                theme::Kind::Secondary,
                theme::BtnState {
                    hot: false,
                    focus,
                    enabled: !disabled,
                },
            );
        }
        _ => {
            let size = theme::s(16);
            let top = r.top + (r.bottom - r.top - size) / 2;
            let b = RECT {
                left: r.left + theme::s(2),
                top,
                right: r.left + theme::s(2) + size,
                bottom: top + size,
            };
            let state = state_of(id);
            let filled = state != OFF;
            // A part the file system does not keep is drawn in the dim ink.
            let line = if disabled {
                faded(&pal)
            } else if focus || filled {
                pal.accent
            } else {
                pal.dim
            };
            let fill = if disabled {
                if filled { faded(&pal) } else { pal.card }
            } else if filled {
                pal.accent
            } else {
                pal.card
            };
            // A rounded box, smooth at its corners (GDI+).
            g.round(&b, theme::s(3), Some(fill), Some(line));
            let (x, y, sz) = (b.left as f32, b.top as f32, size as f32);
            let width = (theme::s(2) as f32).max(1.8);
            match state {
                ON => g.polyline(
                    &[
                        (x + 0.26 * sz, y + 0.54 * sz),
                        (x + 0.43 * sz, y + 0.70 * sz),
                        (x + 0.76 * sz, y + 0.30 * sz),
                    ],
                    pal.primary_fg,
                    width,
                ),
                // Mixed: a dash, the entries differ.
                MIXED => g.polyline(
                    &[(x + 0.28 * sz, y + 0.5 * sz), (x + 0.72 * sz, y + 0.5 * sz)],
                    pal.primary_fg,
                    width,
                ),
                _ => {}
            }
            let label = box_label(id);
            if !label.is_empty() {
                let t = RECT {
                    left: b.right + theme::s(8),
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                };
                theme::text(dc, &label, &t, f.lead, if disabled { faded(&pal) } else { pal.ink }, 0);
            }
        }
    }
}

/// The folder of the entries (the header of several shows it).
fn folder_of(path: &str) -> String {
    crate::util::parent_dir(path)
}

/// What `paint` reads from the dialog's state, once.
struct Snap {
    mode: u16,
    mixed: u16,
    many: bool,
    mixed_kinds: bool,
    is_dir: bool,
    bad: Option<&'static str>,
    hot: u8,
    items: Vec<(String, String, bool)>,
    dates: String,
    uid: u32,
    gid: u32,
    uid_set: bool,
    gid_set: bool,
    immutable: bool,
    append: bool,
    touched: u16,
    imm_touched: bool,
    app_touched: bool,
    no_names: bool,
}

/// What the capabilities of the volume do to the look of the cards.
struct Look {
    caps: Option<rawfscore::fs_engine::PropCaps>,
    no_owner: bool,
    fade: u32,
    ink_modes: u32,
    dim_modes: u32,
}

/// The surface and the helpers every card draws with.
struct Painter<'a> {
    hwnd: HWND,
    dc: HDC,
    g: &'a Gfx,
    pal: &'a Pal,
    f: &'a theme::Fonts,
}

impl Painter<'_> {
    fn label(&self, text: &str, x: i32, y: i32, wide: i32, font: HFONT, color: u32) {
        theme::text(self.dc, text, &sc(x, y, wide, 20), font, color, 0);
    }

    fn hlabel(&self, text: &str, y: i32, font: HFONT, color: u32) {
        theme::text(self.dc, text, &sc0(M, y, W - 2 * M, 20), font, color, 0);
    }

    fn card(&self, top: i32, bottom: i32) {
        self.g.round(
            &sc(CARD_X, top, W - 2 * CARD_X, bottom - top),
            theme::s(8),
            Some(self.pal.card),
            Some(self.pal.line),
        );
    }

    /// The painted box of a field, with the accent line while it has focus.
    fn boxed(&self, id: i32) {
        let b = box_of(id);
        // SAFETY: `self.hwnd` is the dialog this painter was made for; the handle is only read back.
        let edit = unsafe { GetDlgItem(self.hwnd, id) };
        // SAFETY: a plain query of the focus.
        let line = if unsafe { GetFocus() } == edit {
            self.pal.accent
        } else {
            self.pal.btn_line
        };
        self.g.round(&b, theme::s(6), Some(self.pal.card), Some(line));
    }
}

/// The header card: the entry, or the first of the entries.
fn paint_header(p: &Painter, snap: &Snap) {
    let Snap { items, dates, .. } = snap;
    let Painter { g, pal, f, .. } = *p;
    let (dy, _) = local(|u| &u.shift, Cell::get);
    g.round(
        &sc0(CARD_X, HEAD_Y, W - 2 * CARD_X, HEAD_H + dy),
        theme::s(8),
        Some(pal.card),
        Some(pal.line),
    );
    if let [(name, path, dir)] = items.as_slice() {
        p.hlabel(name, HEAD_Y + 4, f.name, pal.ink);
        let kind = appwin::tr(if *dir {
            "dialog.props_dir"
        } else {
            "dialog.props_file"
        });
        p.hlabel(&format!("{kind} · {path}"), HEAD_Y + 26, f.small, pal.dim);
        p.hlabel(dates, HEAD_Y + 26 + NAME_LINE, f.small, pal.dim);
    } else {
        for (k, (name, _, _)) in items.iter().take(NAMES_SHOWN).enumerate() {
            p.hlabel(name, HEAD_Y + 6 + k as i32 * NAME_LINE, f.lead, pal.ink);
        }
        let mut y = HEAD_Y + 6 + items.len().min(NAMES_SHOWN) as i32 * NAME_LINE;
        if items.len() > NAMES_SHOWN {
            let more = appwin::tr("dialog.props_more")
                .replace("{0}", &(items.len() - NAMES_SHOWN).to_string());
            p.hlabel(&more, y, f.lead, pal.dim);
            y += NAME_LINE;
        }
        let dirs = items.iter().filter(|i| i.2).count();
        let files = items.len() - dirs;
        let count = crate::dialogs::kind_count(appwin::tr, dirs, files);
        let folder = items.first().map(|i| folder_of(&i.1)).unwrap_or_default();
        p.hlabel(
            &format!(
                "{count} · {}",
                appwin::tr("dialog.props_in").replace("{0}", &folder)
            ),
            y + 4,
            f.small,
            pal.dim,
        );
    }
}

/// The permissions card: the grid, the shortcut, the octal box and the symbolic form.
fn paint_permissions(p: &Painter, snap: &Snap, look: &Look) {
    let &Snap { mode, mixed, many, mixed_kinds, is_dir, bad, .. } = snap;
    let &Look { ink_modes, dim_modes, .. } = look;
    let Painter { dc, pal, f, .. } = *p;
    p.card(PERM_TOP, PERM_B);
    p.label(
        &appwin::tr("dialog.perm_section"),
        M,
        Y_PERM_T,
        300,
        f.small,
        dim_modes,
    );
    for (col, key) in ["dialog.perm_r", "dialog.perm_w", "dialog.perm_x"]
        .into_iter()
        .enumerate()
    {
        p.label(
            &appwin::tr(key),
            GRID_X + 2 + col as i32 * GRID_COL,
            Y_GRID_H,
            GRID_COL - 4,
            f.small,
            dim_modes,
        );
    }
    for (row, key) in [
        "dialog.perm_user",
        "dialog.perm_group",
        "dialog.perm_others",
    ]
    .into_iter()
    .enumerate()
    {
        p.label(
            &appwin::tr(key),
            M,
            Y_GRID + row as i32 * 26 + 1,
            GRID_X - M - 6,
            f.lead,
            ink_modes,
        );
    }
    p.label(
        &appwin::tr("dialog.perm_special"),
        SPECIAL_X,
        Y_GRID_H,
        260,
        f.small,
        dim_modes,
    );
    p.label(
        &appwin::tr("dialog.perm_shortcut"),
        M,
        Y_SHORT + 5,
        GRID_X - M - 6,
        f.lead,
        ink_modes,
    );
    p.label(
        &appwin::tr("dialog.perm_octal"),
        366,
        Y_SHORT + 5,
        46,
        f.lead,
        ink_modes,
    );
    let sym = sc(498, Y_SHORT, W - 498 - M, 30);
    let text = if mixed != 0 || mixed_kinds {
        let kind = if mixed_kinds {
            '?'
        } else if is_dir {
            'd'
        } else {
            '-'
        };
        perm::symbolic_mixed(mode, mixed, kind)
    } else {
        perm::symbolic(mode, is_dir)
    };
    theme::text(dc, &text, &sym, f.mono, dim_modes, 0);
    p.boxed(ID_MODE);
    // The shortcut is drawn by its own button: its cut text goes to the tooltip.
    theme::tips_if_cut(
        dc,
        &preset_label(),
        &sc(GRID_X + 10, Y_SHORT, 250 - 38, 30),
        f.lead,
    );
    if let Some(key) = bad {
        theme::text(
            dc,
            &appwin::tr(key),
            &sc(M, Y_ERR, W - 2 * M, 18),
            f.small,
            pal.tone(crate::draw::Shape::Err).1,
            0,
        );
    } else if many && (mixed != 0 || mixed_kinds) {
        theme::text(
            dc,
            &appwin::tr("dialog.perm_mixed_note"),
            &sc(M, Y_ERR, W - 2 * M, 18),
            f.small,
            pal.dim,
            0,
        );
    }
}

/// The owner and marks card.
fn paint_owner(p: &Painter, snap: &Snap, look: &Look) {
    let &Snap { no_names, .. } = snap;
    let &Look { caps, no_owner, fade, .. } = look;
    let Painter { dc, pal, f, .. } = *p;
    p.card(OWN_TOP, OWN_B);
    p.label(
        &appwin::tr("dialog.owner_section"),
        M,
        Y_OWN_T,
        300,
        f.small,
        if no_owner { fade } else { pal.dim },
    );
    p.label(
        &appwin::tr("dialog.owner_user"),
        M,
        Y_USER + 5,
        62,
        f.lead,
        if no_owner { fade } else { pal.ink },
    );
    p.label(
        &appwin::tr("dialog.perm_group"),
        M,
        Y_GROUP + 5,
        62,
        f.lead,
        if no_owner { fade } else { pal.ink },
    );
    p.boxed(ID_USER);
    p.boxed(ID_GROUP);
    let hint = appwin::tr(if no_names {
        "dialog.owner_hint_none"
    } else {
        "dialog.owner_hint"
    });
    p.label(&hint, M, Y_OWN_HINT, MARKS_X - M - 12, f.small, if no_owner { fade } else { pal.dim });
    p.label(
        &appwin::tr("dialog.perm_linux"),
        MARKS_X,
        Y_OWN_T,
        290,
        f.small,
        pal.dim,
    );
    // The hints are two lines when they do not fit in one.
    let hint_w = W - MARKS_X - M - 25;
    let hint_box = |y: i32| sc(MARKS_X + 25, y, hint_w, 32);
    theme::paragraph_cut(
        dc,
        &appwin::tr(if only_locked() { "dialog.hint_locked" } else { "dialog.hint_immutable" }),
        &hint_box(Y_IMM + 22),
        f.small,
        if caps.is_some_and(|c| !c.immutable) { fade } else { pal.dim },
    );
    theme::paragraph_cut(
        dc,
        &appwin::tr("dialog.hint_append"),
        &hint_box(Y_APP + 22),
        f.small,
        if caps.is_some_and(|c| !c.append) { fade } else { pal.dim },
    );
}

/// The extended attributes card.
fn paint_xattrs(p: &Painter, snap: &Snap) {
    let &Snap { many, .. } = snap;
    let Painter { dc, g, pal, f, .. } = *p;
    if many {
        g.round(
            &sc(CARD_X, AX_TOP, W - 2 * CARD_X, AX_B_MANY - AX_TOP),
            theme::s(8),
            Some(pal.card),
            Some(pal.line),
        );
        p.label(
            &appwin::tr("dialog.xattr_title"),
            M,
            Y_AX_T,
            300,
            f.small,
            pal.dim,
        );
        p.boxed(ID_AX_NAME);
        p.boxed(ID_AX_VALUE);
        let queued = with(|s| s.many_attrs.clone()).unwrap_or_default();
        let line = if queued.is_empty() {
            appwin::tr("dialog.xattr_many")
        } else {
            let list: Vec<String> = queued
                .iter()
                .map(|(n, v)| format!("{}{}", if v.is_some() { "+" } else { "\u{2212}" }, n))
                .collect();
            format!(
                "{}: {}",
                appwin::tr("dialog.xattr_pending"),
                list.join("  ")
            )
        };
        theme::text(
            dc,
            &line,
            &sc(M, Y_AX_T + 22, W - 2 * M, 22),
            f.small,
            pal.dim,
            0,
        );
    } else {
        p.card(AX_TOP, AX_B);
        p.label(
            &appwin::tr("dialog.xattr_title"),
            M,
            Y_AX_T,
            300,
            f.small,
            pal.dim,
        );
        let list = sc(
            M,
            Y_AX_LIST,
            W - 2 * M,
            AX_HEAD + AX_ROW * AX_ROWS as i32 + 2,
        );
        g.round(&list, theme::s(6), Some(pal.card), Some(pal.btn_line));
        p.label(
            &appwin::tr("dialog.xattr_name"),
            M + 10,
            Y_AX_LIST + 3,
            170,
            f.small,
            pal.dim,
        );
        p.label(
            &appwin::tr("dialog.xattr_value"),
            206,
            Y_AX_LIST + 3,
            300,
            f.small,
            pal.dim,
        );
        with(|s| {
            let mut rows_out = Vec::new();
            let vis = visible(s);
            if vis.is_empty() {
                p.label(
                    &appwin::tr("dialog.xattr_none"),
                    M + 10,
                    Y_AX_LIST + AX_HEAD + 6,
                    400,
                    f.lead,
                    pal.dim,
                );
            }
            for (k, &i) in vis.iter().skip(s.pane.scroll).take(AX_ROWS).enumerate() {
                let y = Y_AX_LIST + AX_HEAD + k as i32 * AX_ROW;
                let row = sc(M + 2, y, W - 2 * M - 4, AX_ROW);
                if Some(i) == s.pane.sel {
                    theme::fill(dc, &row, pal.sel);
                }
                let a = &s.attrs[i];
                p.label(&a.name, M + 10, y + 3, 180, f.lead, pal.ink);
                let (text, binary) = attr_text(&a.name, &a.value, s.is_dir, &s.users, &s.groups);
                p.label(
                    &text,
                    206,
                    y + 3,
                    W - 206 - M - 10,
                    f.lead,
                    if binary { pal.dim } else { pal.ink },
                );
                rows_out.push((row, i));
            }
            s.pane.rows = rows_out;
            s.pane.list = list;
        });
        p.boxed(ID_AX_NAME);
        p.boxed(ID_AX_VALUE);
    }
}

/// The equivalent commands, then Apply and Cancel.
fn paint_footer(p: &Painter, snap: &Snap) {
    let &Snap { mode, mixed, many, hot, uid, gid, uid_set, gid_set, immutable, append, touched, imm_touched, app_touched, .. } = snap;
    let Painter { dc, g, pal, f, .. } = *p;
    let cmds = if many {
        let chmod = if touched == 0 {
            String::new()
        } else if touched == 0o7777 && mixed == 0 {
            perm::to_octal(mode)
        } else {
            perm::chmod_words(mode & touched, !mode & touched & 0o7777)
        };
        perm::commands_many(
            &chmod,
            uid_set.then_some(uid),
            gid_set.then_some(gid),
            imm_touched.then_some(immutable),
            app_touched.then_some(append),
        )
    } else {
        perm::commands(mode, uid, gid, immutable, append)
    };
    if only_locked() {
        theme::paragraph_cut(dc, &appwin::tr("dialog.only_locked_note"), &scf(M, Y_FOOT + 1, 330, 34), f.small, pal.dim);
    } else {
        theme::text(dc, &cmds, &scf(M, Y_FOOT + 7, 360, 20), f.mono, pal.dim, 0);
    }
    let (apply_label, cancel_label) = (appwin::tr("dialog.apply"), appwin::tr("label.cancel"));
    let foot = scf(0, Y_FOOT, 0, 34);
    if view_only() {
        let close_label = appwin::tr("info.close");
        let r = theme::button_row(
            &[(theme::Kind::Primary, &close_label)],
            theme::s(110),
            theme::s(W - M),
            theme::s(W - 2 * M),
            foot.top,
            foot.bottom,
        )[0];
        with(|s| {
            s.btn_ok = RECT::default();
            s.btn_cancel = r;
        });
        let state = theme::BtnState { hot: hot == FOOT_CANCEL, focus: painted_focus(p.hwnd) == FOOT_CANCEL, enabled: true };
        theme::button(g, pal, f, &r, &close_label, theme::Kind::Primary, state);
        return;
    }
    let row = theme::button_row(
        &[(theme::Kind::Secondary, &cancel_label), (theme::Kind::Primary, &apply_label)],
        theme::s(110),
        theme::s(W - M),
        theme::s(W - 2 * M),
        foot.top,
        foot.bottom,
    );
    let (cancel_r, ok_r) = (row[0], row[1]);
    with(|s| {
        s.btn_ok = ok_r;
        s.btn_cancel = cancel_r;
    });
    theme::button(
        g,
        pal,
        f,
        &ok_r,
        &apply_label,
        theme::Kind::Primary,
        theme::BtnState {
            hot: hot == FOOT_OK,
            focus: painted_focus(p.hwnd) == FOOT_OK,
            enabled: true,
        },
    );
    theme::button(
        g,
        pal,
        f,
        &cancel_r,
        &cancel_label,
        theme::Kind::Secondary,
        theme::BtnState {
            hot: hot == FOOT_CANCEL,
            focus: painted_focus(p.hwnd) == FOOT_CANCEL,
            enabled: true,
        },
    );
}

fn paint(hwnd: HWND) {
    shell::paint_buffered(hwnd, |dc, _rc| {
        let pal = Pal::get();
        let f = theme::shared();
        let g = Gfx::new(dc);
        let Some(snap) = with(|s| Snap {
            mode: s.mode,
            mixed: s.mixed,
            many: s.many,
            mixed_kinds: s.mixed_kinds,
            is_dir: s.is_dir,
            bad: s.bad,
            hot: s.hot,
            items: s.items.clone(),
            dates: s.dates.clone(),
            uid: s.uid.id,
            gid: s.gid.id,
            uid_set: s.uid.set,
            gid_set: s.gid.set,
            immutable: s.immutable.on,
            append: s.append.on,
            touched: s.touched,
            imm_touched: s.immutable.touched,
            app_touched: s.append.touched,
            no_names: s.users.is_empty() && s.groups.is_empty(),
        }) else {
            return;
        };
        let caps = local(|u| &u.caps, Cell::get);
        let (no_modes, no_owner) = caps.map_or((false, false), |c| (!c.modes, !c.owner));
        let fade = faded(&pal);
        let look = Look {
            caps,
            no_owner,
            fade,
            ink_modes: if no_modes { fade } else { pal.ink },
            dim_modes: if no_modes { fade } else { pal.dim },
        };
        let painter = Painter {
            hwnd,
            dc,
            g: &g,
            pal: &pal,
            f: &f,
        };
        paint_header(&painter, &snap);
        paint_permissions(&painter, &snap, &look);
        paint_owner(&painter, &snap, &look);
        paint_xattrs(&painter, &snap);
        paint_footer(&painter, &snap);
    });
}

/// The painted boxes of the fields, with the EDIT each one holds: the one
/// place that says where they are (creation, painting and clicks use it).
fn edit_boxes() -> [(i32, RECT); 5] {
    [
        (ID_MODE, sc(414, Y_SHORT, 70, 30)),
        (ID_USER, sc(80, Y_USER, 170, 30)),
        (ID_GROUP, sc(80, Y_GROUP, 170, 30)),
        (ID_AX_NAME, sc(M, ax_y(), 170, 30)),
        (ID_AX_VALUE, sc(194, ax_y(), 240, 30)),
    ]
}

/// The box of one field.
fn box_of(id: i32) -> RECT {
    edit_boxes()
        .into_iter()
        .find(|(i, _)| *i == id)
        .map(|(_, r)| r)
        .unwrap_or_default()
}

fn edit_at(hwnd: HWND, x: i32, y: i32) -> Option<i32> {
    edit_boxes()
        .into_iter()
        // SAFETY: `hwnd` is the dialog of the caller; the handle is only tested for null.
        .filter(|(id, _)| !unsafe { GetDlgItem(hwnd, *id) }.is_null())
        .find(|(_, r)| crate::util::inside(r, x, y))
        .map(|(id, _)| id)
}

/// What a control or an accelerator asks for.
fn on_command(hwnd: HWND, id: i32, code: usize) {
    match id {
        1 => accept(hwnd),
        2 => finish(false),
        ID_PRESET | ID_USER_DD | ID_GROUP_DD if code == 0 => open_drop(hwnd, id),
        ID_AX_SET if code == 0 => attr_set(hwnd),
        ID_AX_REMOVE if code == 0 => attr_remove(hwnd),
        _ if (ID_BIT0..ID_BIT0 + 12).contains(&id) || id == ID_IMMUTABLE || id == ID_APPEND => {
            if code == 0 {
                toggle(hwnd, id);
            }
        }
        ID_MODE | ID_USER | ID_GROUP | ID_AX_NAME | ID_AX_VALUE => {
            if matches!(code, EN_SETFOCUS | EN_KILLFOCUS) {
                // SAFETY: a repaint request of the open dialog.
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
            }
            if code == EN_CHANGE && !with(|s| s.updating).unwrap_or(true) {
                on_field_change(hwnd, id);
            }
        }
        _ => {}
    }
}

/// The text of the mode, owner or group field changed.
fn on_field_change(hwnd: HWND, id: i32) {
    // SAFETY: a repaint request of the open dialog.
    let repaint = || unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    match id {
        ID_MODE => {
            let text = text_of(ID_MODE);
            if is_blank(&text) && with(|s| s.mixed != 0).unwrap_or(false) {
                with(|s| s.bad = None);
                repaint();
            } else if let Some(m) = perm::parse_octal(&text) {
                with(|s| {
                    s.mode = m;
                    s.mixed = 0;
                    s.touched = 0o7777;
                    s.bad = None;
                });
                refresh(hwnd, true);
            } else {
                with(|s| s.bad = Some("ui.bad_mode"));
                repaint();
            }
        }
        ID_USER | ID_GROUP => {
            let text = text_of(id);
            with(|s| match owner_id(s, id == ID_USER, &text) {
                Some(n) => {
                    if let Some(n) = n {
                        set_owner_id(s, id == ID_USER, n);
                    }
                    s.bad = None;
                }
                None => s.bad = Some("ui.bad_owner"),
            });
            repaint();
        }
        _ => {}
    }
}

/// A click at (x, y): the buttons, the fields and the attribute list.
fn on_click(hwnd: HWND, x: i32, y: i32) {
    let (ok_r, cancel_r, list) = with(|s| (s.btn_ok, s.btn_cancel, s.pane.list)).unwrap_or_default();
    // SAFETY: items of the open dialog and messages to them, on its thread.
    unsafe {
        if crate::util::inside(&ok_r, x, y) {
            accept(hwnd);
        } else if crate::util::inside(&cancel_r, x, y) {
            finish(false);
        } else if let Some(id) = edit_at(hwnd, x, y) {
            // A click on the painted box (its margin too) goes to the field.
            let h = GetDlgItem(hwnd, id);
            SetFocus(h);
            let len = SendMessageW(h, WM_GETTEXTLENGTH, 0, 0);
            if matches!(id, ID_MODE | ID_USER | ID_GROUP)
                && is_blank(&text_of(id))
                && len > 0
            {
                // "Differs": typing replaces it.
                SendMessageW(h, EM_SETSEL, 0, -1);
            } else {
                SendMessageW(h, EM_SETSEL, len as usize, len);
            }
        } else if crate::util::inside(&list, x, y) {
            let hit = with(|s| {
                s.pane.rows
                    .iter()
                    .find(|(r, _)| crate::util::inside(r, x, y))
                    .map(|(_, i)| *i)
            })
            .flatten();
            attr_select(hwnd, hit);
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: `lp` is the `DRAWITEMSTRUCT` that Windows passes with WM_DRAWITEM, valid for the duration of that
    // message; `wp` is the device context passed with the color messages.
    unsafe {
        match msg {
            WM_DRAWITEM => {
                draw_item(&*(lp as *const DRAWITEMSTRUCT));
                1
            }
            // A disabled field arrives as "static": no grey band, the same
            // card as the others, with its text faded.
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let pal = Pal::get();
                // A read-only field arrives as "static" too.
                let off = msg == WM_CTLCOLORSTATIC && !shown_for_reading(GetDlgCtrlID(lp as HWND));
                let ink = if off { faded(&pal) } else { pal.ink };
                shell::control_colors(wp as HDC, &pal, ink) as LRESULT
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp >> 16) & 0xffff) as i16 as i32;
                let moved = with(|s| {
                    if s.many {
                        return false;
                    }
                    let n = visible(s).len().saturating_sub(AX_ROWS);
                    let at = if delta > 0 {
                        s.pane.scroll.saturating_sub(1)
                    } else {
                        (s.pane.scroll + 1).min(n)
                    };
                    core::mem::replace(&mut s.pane.scroll, at) != at
                })
                .unwrap_or(false);
                if moved {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_COMMAND => {
                on_command(hwnd, (wp & 0xffff) as i32, (wp >> 16) & 0xffff);
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = crate::util::xy(lp);
                on_click(hwnd, x, y);
                0
            }
            WM_ACTIVATE | WM_SIZE => 0,
            _ => shell::page_proc(
                (hwnd, msg, wp, lp),
                || paint(hwnd),
                || finish(false),
                |x, y| {
                    let h = with(|s| {
                        if crate::util::inside(&s.btn_ok, x, y) {
                            FOOT_OK
                        } else if crate::util::inside(&s.btn_cancel, x, y) {
                            FOOT_CANCEL
                        } else {
                            FOOT_NONE
                        }
                    })
                    .unwrap_or(0);
                    with(|s| std::mem::replace(&mut s.hot, h) != h).unwrap_or(false)
                },
            ),
        }
    }
}
