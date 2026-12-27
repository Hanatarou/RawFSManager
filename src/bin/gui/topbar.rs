//! The header of the window. With a volume open: the volume selector, the
//! path and the mode, the actions, then the write-mode banner. Without one:
//! just the selector. On the settings and help pages: "Back" and the title.
use std::cell::Cell;
use crate::util::{EN_SETFOCUS, EN_KILLFOCUS, EN_CHANGE, EM_LIMITTEXT};
use crate::appwin;
use crate::shell;
use crate::theme::{self, Gfx, Pal};
use crate::util::{inside, xy};
use core::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: &str = "RawFSManagerTop";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Selector,
    OpenImage,
    Menu,
    Up,
    Crumb(usize),
    Mode,
    Dirty,
    Command(u16),
    /// The search box (a click puts the cursor in it).
    SearchBox,
    /// Regular expression instead of wildcards.
    Regex,
    /// Look inside the files.
    Content,
    /// Clear the search.
    ClearSearch,
}

/// The search EDIT (a child of the header) and its id.
static EDIT: AtomicIsize = AtomicIsize::new(0);
const ID_SEARCH: i32 = 200;

fn edit() -> HWND {
    EDIT.load(Relaxed) as HWND
}

/// True for a message of the search box: it handles its own keys (Enter
/// searches, Esc clears), so neither the accelerators nor the dialog
/// navigation of the window (which would take Enter and Esc first) see it.
pub fn is_search_message(m: &MSG) -> bool {
    !edit().is_null() && m.hwnd == edit()
}

/// What was typed in the search box.
fn typed() -> String {
    crate::util::window_text(edit())
}

fn set_typed(text: &str) {
    let h = edit();
    if !h.is_null() {
        // SAFETY: NUL-terminated text that lives through the call.
        unsafe { SetWindowTextW(h, crate::util::w(text).as_ptr()) };
    }
}

/// Runs the search for what is typed.
fn run_search() {
    if appwin::is_busy() {
        return;
    }
    crate::searchbar::start(&typed());
}

/// The X: empties the box and closes the results.
fn clear_search() {
    set_typed("");
    crate::searchbar::clear();
    // The box gives the focus back (to the file list), so that its hint
    // shows again instead of waiting for a click outside.
    // SAFETY: the file list is a window of this program.
    unsafe { SetFocus(appwin::files_hwnd()) };
}

/// The EDIT of the search box: Enter searches, Esc clears.
unsafe extern "system" fn edit_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    match msg {
        WM_KEYDOWN if wp == 0x0D => {
            run_search();
            0
        }
        WM_KEYDOWN if wp == 0x1B => {
            clear_search();
            0
        }
        // The Enter and Esc characters would beep.
        WM_CHAR if wp == 0x0D || wp == 0x1B => 0,
        _ => unsafe { DefSubclassProc(h, msg, wp, lp) },
    }
}

/// What this part of the window keeps, on its thread.
struct Local {
    hits: RefCell<Vec<(RECT, Hit, bool)>>,
    hot: RefCell<Option<Hit>>,
    tracking: Cell<bool>,
}

thread_local! {
    static LOCAL: Local = const {
        Local {
            hits: RefCell::new(Vec::new()),
            hot: RefCell::new(None),
            tracking: Cell::new(false),
        }
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

/// What the header shows, copied out of the state before drawing.
struct View {
    page: Option<String>,
    open: bool,
    volume: String,
    cwd: Vec<String>,
    writing: bool,
    allow_dirty: bool,
    has_selection: bool,
    /// (regular expression, contents, running, done, total) of the search.
    search: (bool, bool, bool, u64, u64),
}

fn view() -> View {
    let page = appwin::cur_page();
    appwin::with_app(|app| View {
        page: (page != appwin::HOME_PAGE).then(|| app.ui.lang.tr(appwin::PAGES[page])),
        open: app.session.target.is_some(),
        volume: appwin::volume_title(app),
        cwd: app.view.cwd.clone(),
        writing: app.can_write(),
        allow_dirty: app.allow_dirty,
        has_selection: app.view.selected.is_some(),
        search: crate::searchbar::with(|s| (s.regex, s.content, s.running, s.done, s.total)),
    })
}

/// Height for the current state.
pub fn height() -> i32 {
    let v = view();
    let mut h = theme::s(44);
    if v.page.is_none() {
        h += theme::s(34); // the switches
    }
    if v.page.is_none() && v.open {
        h += theme::s(38) + theme::s(40);
        if v.writing {
            h += theme::s(36);
        }
    }
    h
}

pub fn register() {
    shell::register_class(CLASS, Some(proc));
}

fn tr(key: &str) -> String {
    appwin::tr(key)
}

fn glyph(code: u16) -> String {
    String::from_utf16_lossy(&[code])
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

/// How a control looks: whether it can be pressed, and whether it has an outline.
#[derive(Clone, Copy)]
struct Look {
    enabled: bool,
    outlined: bool,
}

/// An outlined control with an optional icon; returns nothing, records the hit.
fn control(g: &Gfx, pal: &Pal, r: RECT, icon: u16, label: &str, hit: Hit, look: Look) {
    let Look { enabled, outlined } = look;
    let dc = g.dc();
    let f = theme::shared();
    let hot = enabled && local(|u| &u.hot, |h| *h.borrow()) == Some(hit);
    if outlined || hot {
        g.round(
            &r,
            theme::s(6),
            Some(if hot { pal.btn_hot } else { pal.card }),
            Some(if outlined { pal.btn_line } else { pal.line }),
        );
    }
    let ink = if enabled { pal.ink } else { pal.btn_line };
    if label.is_empty() {
        theme::text(dc, &glyph(icon), &r, f.icon_s, ink, 1);
    } else {
        let ir = rect(r.left + theme::s(8), r.top, r.left + theme::s(28), r.bottom);
        theme::text(dc, &glyph(icon), &ir, f.icon_s, ink, 0);
        let tr = rect(ir.right, r.top, r.right - theme::s(4), r.bottom);
        theme::text(dc, label, &tr, f.body, ink, 0);
    }
    local(|u| &u.hits, |h| h.borrow_mut().push((r, hit, enabled)));
}

/// The Back button and the title of a page that is not the volume.
fn back_row(g: &Gfx, pal: &Pal, f: &theme::Fonts, title: &str, (x0, x1, y): (i32, i32, i32)) {
    let dc = g.dc();
    let ch = theme::s(32);
    let label = tr("ui.back");
    // As wide as the word needs (the icon, the label and the padding).
    let back_w = (theme::measure(dc, &label, f.body, None).0 + theme::s(44))
        .max(theme::s(100))
        .min((x1 - x0) / 2);
    let back = rect(x0, y, x0 + back_w, y + ch);
    control(g, pal, back, theme::back_icon(), &label, Hit::Command(appwin::CMD_BACK), Look { enabled: true, outlined: true });
    let tr_r = rect(back.right + theme::s(14), y, x1, y + ch);
    theme::text(dc, title, &tr_r, f.h2, pal.ink, 0);
}

/// The volume selector with the open-image and menu buttons.
fn selector_row(g: &Gfx, pal: &Pal, f: &theme::Fonts, v: &View, (x0, x1, y): (i32, i32, i32)) {
    let dc = g.dc();
    let ch = theme::s(32);
    let menu_r = rect(x1 - theme::s(36), y, x1, y + ch);
    let img_r = rect(
        menu_r.left - theme::s(42),
        y,
        menu_r.left - theme::s(6),
        y + ch,
    );
    let sel = rect(x0, y, img_r.left - theme::s(6), y + ch);
    let free = !appwin::is_working();
    control(g, pal, sel, 0xEDA2, "", Hit::Selector, Look { enabled: free, outlined: true });
    // The selector: disk icon at the left, name, chevron at the right.
    g.round(&sel, theme::s(6), Some(pal.card), Some(pal.btn_line));
    let ir = rect(sel.left + theme::s(10), y, sel.left + theme::s(30), y + ch);
    theme::text(dc, &glyph(0xEDA2), &ir, f.icon_s, pal.ink, 0);
    let name = rect(ir.right + theme::s(4), y, sel.right - theme::s(30), y + ch);
    theme::text_path(dc, &v.volume, &name, f.lead, pal.ink);
    g.chevron(sel.right - theme::s(16), y + ch / 2, pal.dim);
    control(g, pal, img_r, 0xE838, "", Hit::OpenImage, Look { enabled: free, outlined: true });
    control(g, pal, menu_r, 0xE712, "", Hit::Menu, Look { enabled: true, outlined: true });
}

/// The switches: writing (needs a volume) and dirty file systems.
fn switch_row(g: &Gfx, pal: &Pal, f: &theme::Fonts, v: &View, (x0, y): (i32, i32)) {
    let dc = g.dc();
    let idle = !appwin::is_busy() && !appwin::is_working();
    let free = !appwin::is_working();
    let switches = [
        ("ui.sw_write", Hit::Mode, v.writing, v.open && idle),
        ("ui.sw_dirty", Hit::Dirty, v.allow_dirty, free),
    ];
    let mut x = x0 + theme::s(4);
    for (key, hit, on, enabled) in switches {
        let cy = y + theme::s(14);
        let wd = theme::switch(g, pal, x, cy, on, enabled);
        let label = tr(key);
        let tw = theme::measure(dc, &label, f.body, None).0;
        let left = x + wd + theme::s(8);
        let lr = rect(left, y, left + tw + theme::s(4), y + theme::s(28));
        let ink = if enabled { pal.ink } else { pal.btn_line };
        theme::text(dc, &label, &lr, f.body, ink, 0);
        let hit_r = rect(x, y, lr.right, lr.bottom);
        local(|u| &u.hits, |h| h.borrow_mut().push((hit_r, hit, enabled)));
        x = lr.right + theme::s(24);
    }
}

/// Up and the breadcrumb of the folder shown.
fn path_row(g: &Gfx, pal: &Pal, v: &View, (x0, x1, y): (i32, i32, i32)) {
    let dc = g.dc();
    let ch = theme::s(32);
    // Path row: up and breadcrumb.
    let up = rect(x0, y, x0 + theme::s(32), y + ch);
    control(g, pal, up, 0xE74A, "", Hit::Up, Look { enabled: !v.cwd.is_empty(), outlined: false });
    let bar = rect(up.right + theme::s(4), y, x1, y + ch);
    g.round(&bar, theme::s(6), Some(pal.card), Some(pal.line));
    crumbs(dc, pal, &bar, &v.cwd);
}

/// The buttons that act on the folder, and the search box.
fn action_row(g: &Gfx, pal: &Pal, f: &theme::Fonts, v: &View, (x0, x1, y): (i32, i32, i32)) {
    let dc = g.dc();
    let ch = theme::s(32);
    let idle = !appwin::is_busy() && !appwin::is_working();
    // Actions.
    let write = v.writing && idle;
    let actions = [
        (
            appwin::CMD_EXTRACT,
            0xE896,
            "ui.extract",
            v.has_selection && idle,
        ),
        (appwin::CMD_IMPORT, 0xE898, "ui.import", write),
        (appwin::CMD_NEWFOLDER, 0xE8F4, "ui.folder", write),
        (
            appwin::CMD_DELETE,
            0xE74D,
            "ui.delete",
            write && v.has_selection,
        ),
    ];
    // The search box takes the end of the row; the buttons share the rest.
    // On a narrow header the box gives way to the buttons at their smallest.
    let room = x1 - x0 - 4 * theme::s(64) - 3 * theme::s(4) - theme::s(8);
    let sw = ((x1 - x0) / 3).clamp(theme::s(240), theme::s(420)).min(room).max(theme::s(64));
    let sbox = rect(x1 - sw, y + theme::s(2), x1, y + theme::s(2) + ch);
    // The search runs on its own handle: it needs only a volume that is open
    // and not in the middle of a change.
    search_box(g, pal, &sbox, v, v.open && !appwin::is_busy());
    let actions_w = x1 - x0 - sw - theme::s(8);
    let labels: Vec<String> = actions.iter().map(|a| tr(a.2)).collect();
    // Each button is as wide as its label; when they do not all
    // fit the row, they shrink (down to the icon and a little
    // text) and cut their label, which shows whole in a tip.
    let natural: Vec<i32> = labels
        .iter()
        .map(|l| theme::measure(dc, l, f.body, None).0 + theme::s(40))
        .collect();
    let floors = vec![theme::s(64); natural.len()];
    let widths = rawfscore::i18n_layout::shrink_row(&natural, &floors, actions_w, theme::s(4));
    let mut x = x0;
    for (((cmd, icon, _, enabled), label), wd) in actions.into_iter().zip(&labels).zip(widths) {
        let r = rect(x, y + theme::s(2), x + wd, y + theme::s(2) + ch);
        control(g, pal, r, icon, label, Hit::Command(cmd), Look { enabled, outlined: false });
        x = r.right + theme::s(4);
    }
}

/// The warning strip shown while the volume is open for writing.
fn write_banner(g: &Gfx, pal: &Pal, f: &theme::Fonts, v: &View, (x0, x1, y): (i32, i32, i32)) {
    let dc = g.dc();
    let tone = pal.tone(crate::draw::Shape::Err);
    let r = rect(x0, y, x1, y + theme::s(30));
    g.round(&r, theme::s(6), Some(tone.0), Some(tone.1));
    let back = tr("ui.back_read");
    let bw = theme::measure(dc, &back, f.semi, None).0 + theme::s(20);
    let br = rect(r.right - bw, r.top, r.right - theme::s(8), r.bottom);
    let msg = format!("{} {}", tr("ui.write_banner"), v.volume);
    let mr = rect(
        r.left + theme::s(10),
        r.top,
        br.left - theme::s(8),
        r.bottom,
    );
    theme::text(dc, &msg, &mr, f.bold, tone.1, 0);
    theme::text(dc, &back, &br, f.semi, tone.1, 2);
    local(|u| &u.hits, |h| h.borrow_mut().push((br, Hit::Mode, !appwin::is_working())));
}

fn paint(hwnd: HWND) {
    let v = view();
    // Without a volume on the home page there is no search box: it is
    // hidden and empty for the next volume.
    if (v.page.is_some() || !v.open) && !edit().is_null() {
        // SAFETY: `edit()` is the EDIT child of this window.
        unsafe { ShowWindow(edit(), 0) };
        if !typed().is_empty() {
            set_typed("");
        }
    }
    shell::paint_buffered(hwnd, |dc, rc| {
        local(|u| &u.hits, |h| h.borrow_mut().clear());
        let pal = Pal::get();
        let f = theme::shared();
        let g = Gfx::new(dc);
        let (x0, x1) = (theme::s(8), rc.right - theme::s(8));
        let mut y = theme::s(6);
        if let Some(title) = &v.page {
            back_row(&g, &pal, &f, title, (x0, x1, y));
        } else {
            selector_row(&g, &pal, &f, &v, (x0, x1, y));
            y += theme::s(38);
            switch_row(&g, &pal, &f, &v, (x0, y));
            y += theme::s(34);
            if v.open {
                path_row(&g, &pal, &v, (x0, x1, y));
                y += theme::s(38);
                action_row(&g, &pal, &f, &v, (x0, x1, y));
                y += theme::s(40);
                if v.writing {
                    write_banner(&g, &pal, &f, &v, (x0, x1, y));
                }
            }
        }
    });
}

/// The search box: the magnifier, what is typed (a hint while it is empty
/// and not being typed in), the regular-expression and contents switches,
/// the X (only with something typed) and, while it runs, a thin progress
/// line along the bottom.
fn search_box(g: &Gfx, pal: &Pal, r: &RECT, v: &View, enabled: bool) {
    let dc = g.dc();
    let f = theme::shared();
    let (regex, content, running, done, total) = v.search;
    let text = typed();
    let focused = !edit().is_null() && unsafe { GetFocus() } == edit();
    g.round(r, theme::s(6), Some(pal.card), Some(if focused { pal.accent } else { pal.btn_line }));
    let lens = rect(r.left + theme::s(4), r.top, r.left + theme::s(28), r.bottom);
    theme::text(dc, &glyph(0xE721), &lens, f.icon_s, if enabled { pal.dim } else { pal.btn_line }, 1);
    // From the right: the X, then the two switches.
    let mut right = r.right - theme::s(4);
    if !text.is_empty() {
        let x = rect(right - theme::s(24), r.top + theme::s(4), right, r.bottom - theme::s(4));
        control(g, pal, x, 0xE711, "", Hit::ClearSearch, Look { enabled, outlined: false });
        theme::tips_note(&x, &tr("ui.search_clear_tip"));
        right = x.left - theme::s(2);
    }
    for (hit, label, on, tip) in [
        (Hit::Content, "\u{E8A5}", content, "ui.search_content_tip"),
        (Hit::Regex, ".*", regex, "ui.search_regex_tip"),
    ] {
        let b = rect(right - theme::s(28), r.top + theme::s(4), right, r.bottom - theme::s(4));
        let hot = enabled && local(|u| &u.hot, |h| *h.borrow()) == Some(hit);
        if on || hot {
            g.round(&b, theme::s(5), Some(if on { pal.accent_tint } else { pal.btn_hot }), if on { Some(pal.accent) } else { None });
        }
        let ink = if !enabled { pal.btn_line } else if on { pal.accent } else { pal.ink };
        if label == ".*" {
            theme::text(dc, label, &b, f.bold, ink, 1);
        } else {
            theme::text(dc, label, &b, f.icon_s, ink, 1);
        }
        theme::tips_note(&b, &tr(tip));
        local(|u| &u.hits, |h| h.borrow_mut().push((b, hit, enabled)));
        right = b.left - theme::s(2);
    }
    // The field: the EDIT, or the hint where the EDIT is hidden.
    let field = rect(lens.right, r.top + theme::s(3), right - theme::s(2), r.bottom - theme::s(3));
    let show_edit = enabled && (focused || !text.is_empty());
    let h = edit();
    if !h.is_null() {
        // SAFETY: `h` is the EDIT child of this window.
        unsafe {
            if show_edit {
                MoveWindow(h, field.left, field.top + theme::s(3), field.right - field.left, field.bottom - field.top - theme::s(6), 1);
                ShowWindow(h, 8);
            } else {
                ShowWindow(h, 0);
            }
        }
    }
    if !show_edit {
        theme::text(dc, &tr("ui.search_hint"), &field, f.body, pal.dim, 0);
        theme::tips_if_cut(dc, &tr("ui.search_hint"), &field, f.body);
    }
    local(|u| &u.hits, |h| h.borrow_mut().push((field, Hit::SearchBox, enabled)));
    if running {
        let frac = if total == 0 { 0.0 } else { (done as f64 / total as f64).min(1.0) };
        let line = rect(r.left + theme::s(6), r.bottom - theme::s(4), r.left + theme::s(6) + ((r.right - r.left - theme::s(12)) as f64 * frac) as i32, r.bottom - theme::s(2));
        if line.right > line.left {
            g.round(&line, theme::s(1), Some(pal.accent), None);
        }
    }
}

/// "/ › home › docs" (turned around when mirrored), each part clickable; the first parts fold into "…"
/// when the path does not fit.
fn crumbs(dc: HDC, pal: &Pal, bar: &RECT, cwd: &[String]) {
    let f = theme::shared();
    let sep = theme::s(18);
    let mut parts: Vec<(usize, String)> = vec![(0, "/".to_string())];
    parts.extend(cwd.iter().enumerate().map(|(i, n)| (i + 1, n.clone())));
    let widths: Vec<i32> = parts
        .iter()
        .map(|(_, n)| theme::measure(dc, n, f.body, None).0 + theme::s(8))
        .collect();
    let room = bar.right - bar.left - theme::s(16);
    let mut first = 0;
    while first + 1 < parts.len()
        && widths[first..].iter().sum::<i32>() + sep * (parts.len() - first) as i32 > room
    {
        first += 1;
    }
    let mut x = bar.left + theme::s(8);
    if first > 0 {
        let r = rect(x, bar.top, x + sep, bar.bottom);
        theme::text(dc, "…", &r, f.body, pal.dim, 1);
        x += sep;
    }
    for (k, (depth, name)) in parts.iter().enumerate().skip(first) {
        if k > first || first > 0 {
            let r = rect(x, bar.top, x + sep, bar.bottom);
            theme::text(dc, theme::next_mark(), &r, f.body, pal.dim, 1);
            x += sep;
        }
        let right = (x + widths[k]).min(bar.right - theme::s(4));
        if right <= x {
            break;
        }
        let r = rect(x, bar.top, right, bar.bottom);
        let last = k + 1 == parts.len();
        theme::text(
            dc,
            name,
            &r,
            f.body,
            if last { pal.ink } else { pal.accent },
            1,
        );
        local(|u| &u.hits, |h| h.borrow_mut().push((r, Hit::Crumb(*depth), true)));
        x = right;
    }
}

fn hit_at(x: i32, y: i32) -> Option<(RECT, Hit)> {
    local(|u| &u.hits, |h| {
        h.borrow()
            .iter()
            .rev()
            .find(|(r, _, en)| *en && inside(r, x, y))
            .map(|(r, hit, _)| (*r, *hit))
    })
}

/// Screen point under a control, where its menu opens.
fn below(hwnd: HWND, r: &RECT) -> POINT {
    let mut p = POINT {
        x: r.left,
        y: r.bottom,
    };
    unsafe { ClientToScreen(hwnd, &mut p) };
    p
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            // SAFETY: a child EDIT of this window, subclassed once.
            unsafe {
                let h = shell::create_edit(hwnd, ID_SEARCH, "", 0);
                ShowWindow(h, 0);
                SendMessageW(h, EM_LIMITTEXT, 500, 0);
                SetWindowSubclass(h, Some(edit_proc), 1, 0);
                EDIT.store(h as isize, Relaxed);
            }
            0
        }
        WM_COMMAND => {
            // The text changed (the X comes and goes) or the focus moved (the
            // outline and the hint follow).
            if matches!((wp >> 16) & 0xffff, EN_SETFOCUS | EN_KILLFOCUS | EN_CHANGE) {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => shell::plain_control_colors(wp),
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_LBUTTONDOWN => {
            let (x, y) = xy(lp);
            if let Some((r, hit)) = hit_at(x, y) {
                match hit {
                    Hit::Selector => {
                        let p = below(hwnd, &r);
                        appwin::pick_volume(p.x, p.y, r.right - r.left);
                    }
                    Hit::OpenImage => appwin::do_command(appwin::CMD_OPEN_IMAGE),
                    Hit::Menu => {
                        let p = below(hwnd, &r);
                        appwin::show_app_menu(p.x, p.y);
                    }
                    Hit::Up => appwin::navigate(rawfscore::app::Step::Up),
                    Hit::Crumb(d) => appwin::navigate(rawfscore::app::Step::Depth(d)),
                    Hit::Mode => appwin::do_command(appwin::CMD_TOGGLE_WRITE),
                    Hit::Dirty => appwin::do_command(appwin::CMD_TOGGLE_DIRTY),
                    Hit::Command(c) => appwin::do_command(c),
                    Hit::SearchBox => {
                        let h = edit();
                        if !h.is_null() {
                            ShowWindow(h, 8);
                            SetFocus(h);
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                    }
                    Hit::Regex | Hit::Content => {
                        crate::searchbar::with(|s| {
                            if hit == Hit::Regex {
                                s.regex = !s.regex;
                            } else {
                                s.content = !s.content;
                            }
                        });
                        // The results on screen are of the old setting.
                        if crate::searchbar::active() {
                            run_search();
                        }
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    Hit::ClearSearch => {
                        clear_search();
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            theme::tips_hover(hwnd, x, y);
            let h = hit_at(x, y).map(|(_, h)| h);
            if local(|u| &u.hot, |c| *c.borrow() != h) {
                local(|u| &u.hot, |c| *c.borrow_mut() = h);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            local(|u| &u.tracking, |t| shell::track_leave(hwnd, t));
            0
        }
        WM_MOUSELEAVE => {
            local(|u| &u.tracking, |c| c.set(false));
            local(|u| &u.hot, |c| *c.borrow_mut() = None);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
