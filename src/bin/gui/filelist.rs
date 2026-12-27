//! The file table of the volume: the design's clean table (a header row with
//! the column captions, then one row per entry, drawn by hand — a cell never
//! wraps at a space). Columns: Name, Size, Contents, Permissions, Modified,
//! Created, Accessed; a narrow window scrolls them sideways.
//! Selection, keyboard (arrows, Enter opens a folder, Del deletes),
//! column-click sorting, hover and the empty state live here.
use crate::appwin;
use crate::shell;
use crate::theme::{self, Gfx, Pal};
use core::cell::{Cell, RefCell};
use core::ptr::null_mut;
use rawfscore::app::SortKey;
use rawfscore::fs_core::human_bytes;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_F2, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT, VK_UP};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{SetScrollInfo, WM_MOUSELEAVE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetDoubleClickTime, GetFocus};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::util::w;
use std::collections::BTreeSet;

/// What this part of the window keeps, on its thread.
struct Local {
    /// Rows selected together (Ctrl/Shift+click), by name, in one folder.
    marks: RefCell<(String, BTreeSet<String>)>,
    /// Where the left button went down on a row (a drag may start there) and
    /// whether releasing it without dragging must drop the other rows.
    press: Cell<Option<(i32, i32, bool)>>,
    /// The name of the only selected row that was clicked again (a slow
    /// double click starts the rename when the double-click time passes).
    slow: RefCell<Option<String>>,
    /// Where the button went up on that row, while the timer runs.
    slow_at: Cell<Option<(i32, i32)>>,
    st: RefCell<St>,
    tracking: Cell<bool>,
    /// What the columns and the scroll bar were last measured for.
    layout: RefCell<Option<LayoutKey>>,
}

thread_local! {
    static LOCAL: Local = Local {
        marks: RefCell::new(Default::default()),
        press: Cell::new(None),
        slow: RefCell::new(None),
        slow_at: Cell::new(None),
        st: RefCell::new(St::default()),
        tracking: Cell::new(false),
        layout: RefCell::new(None),
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

/// Client width and height, scale, rows and the language of the headers.
type LayoutKey = (i32, i32, i32, usize, String);

/// Timer of the slow double click.
const SLOW_TIMER: usize = 0x5C1;

/// True when no row is marked, or only the row `name`.
fn marks_are_only(set: &BTreeSet<String>, name: Option<&str>) -> bool {
    set.is_empty() || (set.len() == 1 && name.is_some_and(|n| set.contains(n)))
}

/// Forgets a click that could still become a rename.
fn slow_cancel(hwnd: HWND) {
    local(|u| &u.slow, |s| *s.borrow_mut() = None);
    if local(|u| &u.slow_at, Cell::take).is_some() {
        unsafe { KillTimer(hwnd, SLOW_TIMER) };
    }
}

/// The names marked in the folder on screen (empty: only the focused row).
fn marks() -> BTreeSet<String> {
    let cur = appwin::with_app(|app| app.current_path());
    local(|u| &u.marks, |m| {
        let mut m = m.borrow_mut();
        if m.0 != cur {
            m.1.clear(); // marks do not survive leaving the folder
            m.0 = cur;
        }
        m.1.clone()
    })
}

/// The names marked in the folder on screen (empty: only the focused row).
pub fn marked_names() -> Vec<String> {
    marks().into_iter().collect()
}

fn set_marks(names: BTreeSet<String>) {
    let cur = appwin::with_app(|app| app.current_path());
    local(|u| &u.marks, |m| *m.borrow_mut() = (cur, names));
}

/// A left click on row `idx`, with the keyboard modifiers of `wp`.
fn click(idx: usize, x: i32, y: i32, wp: WPARAM) {
    let (shift, ctrl) = (wp & 0x4 != 0, wp & 0x8 != 0); // MK_SHIFT, MK_CONTROL
    let mut set = marks();
    // The worker may have replaced the list since the row was hit: a row that is gone is no click.
    // Only the names the click needs are copied: the row's, and those of
    // the range (Shift) or of the anchor (Ctrl).
    let Some((name, range, anchor)) = appwin::with_app(|app| {
        let name = app.view.entries.get(idx)?.name.clone();
        let anchor = app.view.selected.filter(|&a| a < app.view.entries.len());
        let range = anchor.filter(|_| shift).map(|a| {
            app.view.entries[a.min(idx)..=a.max(idx)].iter().map(|e| e.name.clone()).collect::<BTreeSet<_>>()
        });
        let anchor = anchor.filter(|_| ctrl).map(|a| app.view.entries[a].name.clone());
        Some((name, range, anchor))
    }) else {
        return;
    };
    let mut collapse = false;
    if let Some(range) = range {
        set = range;
    } else if ctrl {
        if set.is_empty() {
            set.extend(anchor);
        }
        if !set.remove(&name) {
            set.insert(name);
        }
    } else if set.contains(&name) {
        collapse = true; // may be the start of a drag of all of them
    } else {
        set.clear();
    }
    set_marks(set);
    local(|u| &u.press, |p| p.set(Some((x, y, collapse))));
}

/// What a drag from the pressed row carries.
fn dragged() -> Vec<String> {
    let set = marks();
    appwin::with_app(|app| {
        let focus = app.view.selected.and_then(|i| app.view.entries.get(i));
        match focus {
            Some(e) if set.is_empty() || !set.contains(&e.name) => vec![e.name.clone()],
            _ => set.into_iter().collect(),
        }
    })
}

pub const CLASS: &str = "RawFSManagerFiles";

const COLS: [&str; 7] = [
    "column.name",
    "column.size",
    "column.contents",
    "column.permissions",
    "column.modified",
    "column.created",
    "column.accessed",
];
/// What a click on each caption orders by.
const SORTS: [Option<SortKey>; 7] = [
    Some(SortKey::Name),
    Some(SortKey::Size),
    None,
    None,
    Some(SortKey::Modified),
    Some(SortKey::Created),
    Some(SortKey::Accessed),
];
/// Widths (96-dpi points) the columns have at least; a wider window shares
/// the room left over in the same proportion.
const COL_W: [i32; 7] = [320, 110, 220, 170, 150, 150, 150];
/// Height of the column titles (and of other one-line strips of the list).
const HEADER_H: i32 = 30;
/// Scroll bars of the window (SB_HORZ, SB_VERT).
const HORZ: i32 = 0;
const VERT: i32 = 1;

#[derive(Default)]
struct St {
    /// Scroll offset in pixels, down and sideways.
    off: i32,
    xoff: i32,
    row: i32,
    cols: Vec<RECT>,
    total_w: i32,
    header: RECT,
    hot_row: Option<usize>,
}

pub fn register() {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = w(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: hinst,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: cls.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

pub fn create(parent: HWND, id: i32) -> HWND {
    shell::create_child_with(CLASS, parent, id, 0, WS_TABSTOP | WS_VSCROLL | WS_HSCROLL)
}

fn redraw(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// Row height in pixels: roomy like the design (32 px).
fn row_height() -> i32 {
    theme::s(32)
}

/// Measures the columns for a client width and stores them.
fn measure_cols(hwnd: HWND) {
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    // The client area already excludes a visible scroll bar.
    let w = rc.right.max(theme::s(100));
    // A column is at least as wide as its design width, its header (in this
    // language) and, for the dates, the longest one in the regional format.
    // The columns are never squeezed: what does not fit scrolls sideways.
    let f = theme::shared();
    let width = |label: &str, font| theme::with_dc(null_mut(), |dc| theme::measure(dc, label, font, None).0) + theme::s(20);
    // 2028-12-28 22:58 UTC: two digits everywhere.
    let date = width(&rawfscore::filetime::display((1_861_916_280, 0)), f.body);
    let mins: Vec<i32> = COLS
        .iter()
        .enumerate()
        .map(|(i, key)| {
            // The room of the sort arrow goes with the header.
            let header = width(&format!("{} \u{25B2}", appwin::tr(key)), f.small);
            let cells = if i >= 4 { date } else { 0 };
            theme::s(COL_W[i]).max(header).max(cells)
        })
        .collect();
    let total = w.max(mins.iter().sum());
    let mut x = 0;
    let mut cols = Vec::with_capacity(COL_W.len());
    for wd in rawfscore::i18n_layout::column_widths(total, &COL_W, &mins) {
        cols.push(RECT {
            left: x,
            top: 0,
            right: x + wd,
            bottom: theme::s(HEADER_H),
        });
        x += wd;
    }
    local(|u| &u.st, |st| {
        let mut st = st.borrow_mut();
        st.cols = cols;
        st.total_w = total;
        st.header = RECT {
            left: 0,
            top: 0,
            right: total,
            bottom: theme::s(HEADER_H),
        };
        st.row = row_height();
    });
}

/// Measures the columns and the scroll bar again only when something they
/// depend on changed since the last time: the client area, the scale, the
/// language or the number of rows.
fn layout_if_changed(hwnd: HWND, rc: &RECT) {
    let (rows, label) = appwin::with_app(|app| (app.view.entries.len(), app.ui.lang.tr(COLS[0])));
    let key = (rc.right, rc.bottom, theme::s(100), rows, label.to_string());
    if local(|u| &u.layout, |l| l.borrow().as_ref() != Some(&key)) {
        measure_cols(hwnd);
        set_scroll(hwnd);
        local(|u| &u.layout, |l| *l.borrow_mut() = Some(key));
    }
}

fn set_scroll(hwnd: HWND) {
    let rows = appwin::with_app(|app| app.view.entries.len());
    let mut rc = RECT::default();
    // SAFETY: the client rectangle of the list window into a local.
    unsafe { GetClientRect(hwnd, &mut rc) };
    let view_h = rc.bottom - local(|u| &u.st, |st| st.borrow().header.bottom);
    let total_h = rows as i32 * row_height();
    let (off, xoff, total_w) = local(|u| &u.st, |st| {
        let mut st = st.borrow_mut();
        st.off = st.off.clamp(0, (total_h - view_h).max(0));
        st.xoff = st.xoff.clamp(0, (st.total_w - rc.right).max(0));
        (st.off, st.xoff, st.total_w)
    });
    shell::set_vscroll(hwnd, total_h, view_h, off);
    // No ST borrow here: showing or hiding the bar sends WM_SIZE at once.
    shell::set_hscroll(hwnd, total_w, rc.right, xoff);
}

/// Scrolls by `delta` pixels along the bar `bar` (`HORZ` or `VERT`).
fn scroll_to(hwnd: HWND, bar: i32, delta: i32) {
    unsafe {
        let mut si: SCROLLINFO = core::mem::zeroed();
        si.cbSize = size_of::<SCROLLINFO>() as u32;
        si.fMask = 0x1F;
        GetScrollInfo(hwnd, bar, &mut si);
        let max_off = (si.nMax - (si.nPage.max(1) as i32)).max(0);
        let off = si.nPos.saturating_add(delta).clamp(0, max_off);
        local(|u| &u.st, |st| {
            let mut st = st.borrow_mut();
            if bar == HORZ { st.xoff = off } else { st.off = off }
        });
        si.fMask = 0x4; // SIF_POS
        si.nPos = off;
        SetScrollInfo(hwnd, bar, &si, 1);
        redraw(hwnd);
    }
}

/// WM_VSCROLL and WM_HSCROLL: the same codes for both bars.
fn on_scroll_bar(hwnd: HWND, bar: i32, code: usize) {
    let mut si = SCROLLINFO { cbSize: size_of::<SCROLLINFO>() as u32, fMask: 0x1F, ..Default::default() };
    // SAFETY: a SCROLLINFO of the right size, for a window of this thread.
    unsafe { GetScrollInfo(hwnd, bar, &mut si) };
    let line = row_height();
    let delta = match code as i32 {
        SB_LINEUP => -line,
        SB_LINEDOWN => line,
        SB_PAGEUP => -(si.nPage as i32),
        SB_PAGEDOWN => si.nPage as i32,
        4 | 5 => si.nTrackPos - si.nPos, // thumb
        SB_TOP => -si.nPos,
        SB_BOTTOM => si.nMax,
        _ => return,
    };
    scroll_to(hwnd, bar, delta);
}

/// Scrolls the list to `row`, which a search found (the marks are dropped).
pub fn reveal(row: usize) {
    set_marks(BTreeSet::new());
    // A couple of rows above it stay in view.
    local(|u| &u.st, |st| st.borrow_mut().off = (row as i32 - 2).max(0) * row_height());
    ensure_visible(appwin::files_hwnd(), row);
}

fn ensure_visible(hwnd: HWND, row: usize) {
    let rh = row_height();
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    let view = rc.bottom - theme::s(HEADER_H);
    local(|u| &u.st, |st| {
        let mut st = st.borrow_mut();
        let top = row as i32 * rh;
        if top < st.off {
            st.off = top;
        } else if top + rh > st.off + view {
            st.off = top + rh - view;
        }
    });
    set_scroll(hwnd);
    redraw(hwnd);
}

/// What the rows are drawn against: the surface, the look and the geometry.
struct Surface<'a> {
    dc: HDC,
    g: &'a Gfx,
    pal: &'a Pal,
    f: &'a theme::Fonts,
    /// The columns where they are on screen (scrolled sideways).
    cols: &'a [RECT],
    header: RECT,
    rh: i32,
}

/// How a row of the list stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowState {
    Plain,
    Hot,
    Selected { focus: bool },
}

impl Surface<'_> {
    /// The band a row's highlight covers.
    fn band(&self, top: i32, bottom: i32, inset: i32) -> RECT {
        let (left, right) = self.span();
        RECT {
            left: left + theme::s(inset),
            top,
            right: right - theme::s(inset),
            bottom,
        }
    }

    /// Where the table starts and ends on screen.
    fn span(&self) -> (i32, i32) {
        (self.cols[0].left, self.cols[self.cols.len() - 1].right)
    }

    /// The selection or hover background of a row.
    fn row_background(&self, row_r: &RECT, state: RowState) {
        let (g, pal) = (self.g, self.pal);
        if let RowState::Selected { focus } = state {
            let band = self.band(row_r.top, row_r.bottom, 2);
            g.round(
                &band,
                theme::s(6),
                Some(if pal.hc { pal.sel } else { pal.accent_tint }),
                None,
            );
            theme::edge_bar(self.dc, pal, &band, theme::s(6));
            if focus {
                let ring = self.band(row_r.top + 1, row_r.bottom - 1, 3);
                g.round(&ring, theme::s(5), None, Some(pal.accent));
            }
        } else if state == RowState::Hot {
            g.round(
                &self.band(row_r.top, row_r.bottom, 2),
                theme::s(6),
                Some(pal.card),
                None,
            );
        }
    }

    /// The type glyph and the name.
    fn row_name(&self, e: &rawfscore::fs_core::Entry, row_r: &RECT, is_sel: bool) {
        let (g, pal) = (self.g, self.pal);
        let glyph_c = if is_sel { pal.accent } else { pal.dim };
        let folder_c = if pal.hc {
            glyph_c
        } else if theme::dark() {
            0xF2C14E
        } else {
            0xD99A1E
        };
        let (gx, gy, gs) = (
            self.cols[0].left + theme::s(10),
            row_r.top + (self.rh - theme::s(16)) / 2,
            theme::s(16),
        );
        if e.is_dir {
            g.folder(gx, gy, gs, folder_c);
        } else if e.is_symlink {
            g.symlink(gx, gy, gs, glyph_c);
        } else {
            g.file(gx, gy, gs, glyph_c);
        }
        theme::text_name(
            self.dc,
            &e.name,
            &RECT {
                left: self.cols[0].left + theme::s(34),
                top: row_r.top,
                right: self.cols[0].right - theme::s(10),
                bottom: row_r.bottom,
            },
            self.f.lead,
            if is_sel { pal.accent } else { pal.ink },
            0,
        );
    }

    /// The size, contents, mode and date cells of a row. A date the volume
    /// does not keep leaves its cell empty.
    fn row_cells(&self, app: &rawfscore::app::App, e: &rawfscore::fs_core::Entry, row_r: &RECT) {
        // A folder shows what it holds once it is counted.
        let (size, contents) = if e.is_dir {
            let path = rawfscore::app::join_path(&app.current_path(), &e.name);
            match crate::dirstat::get(&path) {
                Some(st) => {
                    let min = if st.partial { "≥ " } else { "" };
                    (
                        format!("{min}{}", human_bytes(st.bytes)),
                        format!(
                            "{min}{} {} · {} {}",
                            st.files,
                            app.ui.lang.tr("ui.files_word"),
                            st.dirs,
                            app.ui.lang.tr("ui.folders_word")
                        ),
                    )
                }
                None => ("…".to_string(), String::new()),
            }
        } else {
            (human_bytes(e.size), String::new())
        };
        let marks = e.marks_str();
        let modes = if marks.is_empty() {
            e.mode_str()
        } else {
            format!("{}  {marks}", e.mode_str())
        };
        let date = |t: Option<rawfscore::fs_core::Stamp>| t.map(rawfscore::filetime::display).unwrap_or_default();
        let t = e.times;
        for (i, c) in [size, contents, modes, date(t.modified), date(t.created), date(t.accessed)].iter().enumerate() {
            if c.is_empty() {
                continue;
            }
            theme::text(
                self.dc,
                c,
                &RECT {
                    left: self.cols[i + 1].left + theme::s(10),
                    top: row_r.top,
                    right: self.cols[i + 1].right - theme::s(10),
                    bottom: row_r.bottom,
                },
                self.f.body,
                self.pal.dim,
                2, // DT_RIGHT
            );
        }
    }

    /// The header row, painted after the rows and over a solid strip:
    /// scrolled rows pass under it.
    fn header_row(&self, app: &rawfscore::app::App, rc: &RECT) {
        let (dc, g, pal, header) = (self.dc, self.g, self.pal, &self.header);
        let (left, right) = self.span();
        theme::tips_drop_above(header.bottom);
        theme::fill(dc, &RECT { left: 0, right: rc.right, ..*header }, pal.bg);
        g.round(
            &RECT {
                left,
                top: header.top,
                right,
                bottom: header.bottom - theme::s(2),
            },
            theme::s(6),
            Some(pal.bg),
            None,
        );
        let (by, reversed) = app.view.sort;
        for (i, key) in COLS.iter().enumerate() {
            let mut label = app.ui.lang.tr(key).to_string();
            if SORTS[i] == Some(by) {
                label.push_str(if reversed { " \u{25BC}" } else { " \u{25B2}" });
            }
            let align = if i == 0 { 0 } else { 2 }; // name left, the rest right
            theme::text(
                dc,
                &label,
                &RECT {
                    left: self.cols[i].left + theme::s(10),
                    top: header.top,
                    right: self.cols[i].right - theme::s(10),
                    bottom: header.bottom,
                },
                self.f.small,
                pal.dim,
                align,
            );
        }
        theme::fill(
            dc,
            &RECT {
                left: 0,
                top: header.bottom - 1,
                right: rc.right,
                bottom: header.bottom,
            },
            pal.line,
        );
    }

    /// The empty state.
    fn empty_state(&self, app: &rawfscore::app::App, rc: &RECT) {
        let msg = if app.session.target.is_none() {
            app.ui.lang.tr("parts.fs_closed")
        } else {
            app.ui.lang.tr("label.folder_empty")
        };
        let top = self.header.bottom + (rc.bottom - self.header.bottom - theme::s(HEADER_H)) / 2;
        let er = RECT {
            left: 0,
            top,
            right: rc.right,
            bottom: top + theme::s(HEADER_H),
        };
        theme::text(self.dc, &msg, &er, self.f.lead, self.pal.dim, 0x1);
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        shell::paint_buffered(hwnd, |dc, rc| {
            let pal = Pal::get();
            let f = theme::shared();
            let g = Gfx::new(dc);

            layout_if_changed(hwnd, &rc);
            let (mut cols, header, total_w, off, xoff, hot_row) = local(|u| &u.st, |st| {
                let st = st.borrow();
                (st.cols.clone(), st.header, st.total_w, st.off, st.xoff, st.hot_row)
            });
            for c in &mut cols {
                c.left -= xoff;
                c.right -= xoff;
            }
            let rh = row_height();
            let focus = GetFocus() == hwnd;
            let marked = marks();
            let surf = Surface {
                dc,
                g: &g,
                pal: &pal,
                f: &f,
                cols: &cols,
                header,
                rh,
            };
            appwin::with_app(|app| {
                let from = (off.max(0) / rh) as usize;
                let visible = ((rc.bottom - header.bottom).max(0) / rh) as usize + 1;
                let n = app.view.entries.len();
                for idx in from..(from + visible + 1).min(n) {
                    let e = &app.view.entries[idx];
                    let y = header.bottom + (idx as i32 * rh) - off;
                    if y > rc.bottom || y + rh < header.bottom {
                        continue;
                    }
                    let row_r = RECT {
                        left: -xoff,
                        top: y,
                        right: total_w - xoff,
                        bottom: y + rh,
                    };
                    let is_sel = if marked.is_empty() {
                        app.view.selected == Some(idx)
                    } else {
                        marked.contains(&e.name)
                    };
                    let state = match (is_sel, hot_row == Some(idx)) {
                        (true, _) => RowState::Selected { focus },
                        (false, true) => RowState::Hot,
                        (false, false) => RowState::Plain,
                    };
                    surf.row_background(&row_r, state);
                    surf.row_name(e, &row_r, is_sel);
                    surf.row_cells(app, e, &row_r);
                }
                surf.header_row(app, &rc);
                if n == 0 {
                    surf.empty_state(app, &rc);
                }
            });
        });
    }
}

fn row_at(x: i32, y: i32) -> Option<usize> {
    let (off, header, total_w) = local(|u| &u.st, |st| {
        let st = st.borrow();
        (st.off, st.header.bottom, st.total_w - st.xoff)
    });
    if y < header {
        return None; // the column titles, not a row hidden under them
    }
    let rel = y - header + off;
    if rel < 0 || x < 0 || x > total_w {
        return None;
    }
    Some((rel / row_height()) as usize)
}

/// The key of the column caption under the point, when it orders the list.
fn caption_at(x: i32, y: i32) -> Option<SortKey> {
    local(|u| &u.st, |st| {
        let st = st.borrow();
        if y < 0 || y >= st.header.bottom {
            return None;
        }
        let x = x + st.xoff;
        let i = st.cols.iter().position(|c| x >= c.left && x < c.right)?;
        SORTS[i]
    })
}

/// Orders the list by `key`; the preview follows the selected entry to its
/// new row. A running task holds row numbers, so the list waits for it.
fn sort_by(hwnd: HWND, key: SortKey) {
    if appwin::is_busy() {
        appwin::explain_wait();
        return;
    }
    let selected = appwin::with_app(|app| {
        app.sort_by(key);
        app.view.selected
    });
    match selected {
        Some(row) => {
            appwin::send_job(appwin::Job::Preview(row));
            ensure_visible(hwnd, row);
        }
        None => redraw(hwnd),
    }
}

/// The screen point `(sx, sy)` in the client coordinates of the list window,
/// with its client rectangle (empty while the window is not shown, so no
/// point is inside); `None` when the window does not exist.
fn client_point(hwnd: HWND, sx: i32, sy: i32) -> Option<(POINT, RECT)> {
    if hwnd.is_null() {
        return None;
    }
    let mut pt = POINT { x: sx, y: sy };
    let mut rc = RECT::default();
    // SAFETY: plain calls on the window of the list.
    let shown = unsafe {
        ScreenToClient(hwnd, &mut pt);
        GetClientRect(hwnd, &mut rc);
        IsWindowVisible(hwnd) != 0
    };
    Some((pt, if shown { rc } else { RECT::default() }))
}

fn point_in(pt: &POINT, rc: &RECT) -> bool {
    pt.x >= 0 && pt.y >= 0 && pt.x < rc.right && pt.y < rc.bottom
}

/// The folder row of the list under the screen point `(sx, sy)`, if the
/// point is over one (a symbolic link is not a destination).
pub fn folder_at_screen(sx: i32, sy: i32) -> Option<String> {
    let hwnd = appwin::files_hwnd();
    let (pt, rc) = client_point(hwnd, sx, sy)?;
    if !point_in(&pt, &rc) {
        return None;
    }
    let row = row_at(pt.x, pt.y)?;
    appwin::with_app(|app| {
        let e = app.view.entries.get(row)?;
        (e.is_dir && !e.is_symlink).then(|| e.name.clone())
    })
}

/// A drag from another program is over the window at the screen point: the
/// folder row under it (highlighted when `accept`; the drop goes into it) and
/// the list scrolls when the point is near its top or bottom edge.
pub fn drop_hover(sx: i32, sy: i32, accept: bool) -> Option<String> {
    let hwnd = appwin::files_hwnd();
    let (pt, rc) = client_point(hwnd, sx, sy)?;
    let inside = point_in(&pt, &rc);
    if inside && accept {
        let header = local(|u| &u.st, |st| st.borrow().header.bottom);
        let edge = theme::s(14);
        if pt.y >= header && pt.y < header + edge {
            scroll_to(hwnd, VERT, -theme::s(10));
        } else if pt.y > rc.bottom - edge {
            scroll_to(hwnd, VERT, theme::s(10));
        }
    }
    let hit = if inside {
        row_at(pt.x, pt.y).and_then(|i| {
            appwin::with_app(|app| {
                let e = app.view.entries.get(i)?;
                (e.is_dir && !e.is_symlink).then(|| (i, e.name.clone()))
            })
        })
    } else {
        None
    };
    let row = hit.as_ref().filter(|_| accept).map(|h| h.0);
    if local(|u| &u.st, |st| st.borrow().hot_row) != row {
        local(|u| &u.st, |st| st.borrow_mut().hot_row = row);
        redraw(hwnd);
    }
    hit.map(|h| h.1)
}

/// The drag left the window or ended: no row stays highlighted.
pub fn drop_end() {
    let hwnd = appwin::files_hwnd();
    if !hwnd.is_null() && local(|u| &u.st, |st| st.borrow_mut().hot_row.take()).is_some() {
        redraw(hwnd);
    }
}

/// A folder opens; a file is edited in place (in write mode).
fn open_or_edit(hwnd: HWND, idx: usize) {
    if appwin::with_app(|app| app.view.entries.get(idx).is_some_and(|e| e.is_dir)) {
        appwin::navigate(rawfscore::app::Step::Open(idx));
    } else {
        appwin::do_command(appwin::CMD_EDIT);
    }
    after_nav(hwnd);
}

/// What follows a change of folder: the scroll bar, the list, the status
/// line and the other views.
fn after_nav(hwnd: HWND) {
    set_scroll(hwnd);
    redraw(hwnd);
    appwin::status_refresh();
    appwin::refresh_views();
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_SIZE => {
            set_scroll(hwnd);
            redraw(hwnd);
            0
        }
        WM_SETFOCUS | WM_KILLFOCUS => {
            slow_cancel(hwnd);
            redraw(hwnd);
            0
        }
        WM_GETDLGCODE => 2 | 1, // DLGC_WANTTAB | DLGC_WANTARROWS
        WM_VSCROLL => {
            on_scroll_bar(hwnd, VERT, wp & 0xffff);
            0
        }
        WM_HSCROLL => {
            on_scroll_bar(hwnd, HORZ, wp & 0xffff);
            0
        }
        // The wheel scrolls down; tilted, or with Shift, sideways.
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            slow_cancel(hwnd);
            let delta = crate::util::wheel_pixels(wp, row_height() * 3);
            if msg == WM_MOUSEHWHEEL {
                scroll_to(hwnd, HORZ, delta);
            } else {
                scroll_to(hwnd, if wp & 0x4 != 0 { HORZ } else { VERT }, -delta);
            }
            0
        }
        WM_LBUTTONDOWN => {
            on_left_down(hwnd, wp, lp);
            0
        },
        WM_LBUTTONUP => {
            on_left_up(hwnd, lp);
            0
        },
        WM_TIMER if wp == SLOW_TIMER => {
            on_slow_click(hwnd);
            0
        },
        WM_RBUTTONDOWN => on_right_down(hwnd, wp, lp),
        WM_LBUTTONDBLCLK => {
            on_double_click(hwnd, lp);
            0
        },
        WM_KEYDOWN => {
            on_key(hwnd, wp as u16);
            0
        },
        WM_CHAR if wp == 13 => 0, // Enter is handled in WM_KEYDOWN
        WM_CONTEXTMENU => {
            on_context_menu(lp);
            0
        },
        WM_MOUSEMOVE => {
            on_mouse_move(hwnd, wp, lp);
            0
        },
        WM_MOUSELEAVE => {
            local(|u| &u.tracking, |c| c.set(false));
            local(|u| &u.st, |st| st.borrow_mut().hot_row = None);
            theme::tips_hide();
            redraw(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// A press: a caption sorts, a row is selected.
unsafe fn on_left_down(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    let had_focus = GetFocus() == hwnd;
    SetFocus(hwnd);
    let (x, y) = crate::util::xy(lp);
    local(|u| &u.press, |p| p.set(None));
    slow_cancel(hwnd);
    if let Some(key) = caption_at(x, y) {
        sort_by(hwnd, key);
        return;
    }
    if let Some(idx) = row_at(x, y) {
        let n = appwin::with_app(|app| app.view.entries.len());
        if idx < n {
            // A plain click on the only selected row of a list that
            // had the focus may become a rename.
            if had_focus && wp & 0xC == 0 {
                let set = marks();
                let alone = appwin::with_app(|app| {
                    app.view.entries.get(idx).filter(|_| app.view.selected == Some(idx)).map(|e| e.name.clone())
                });
                if let Some(name) = alone.filter(|n| marks_are_only(&set, Some(n))) {
                    local(|u| &u.slow, |s| *s.borrow_mut() = Some(name));
                }
            }
            click(idx, x, y, wp);
            appwin::with_app(|app| app.select(idx));
            appwin::send_job(appwin::Job::Preview(idx));
            ensure_visible(hwnd, idx);
            redraw(hwnd);
            appwin::status_refresh();
            crate::dragout::prelist(&dragged());
        }
    }
}

/// A release: what the press left to decide.
unsafe fn on_left_up(hwnd: HWND, lp: LPARAM) {
    let pressed = local(|u| &u.press, Cell::take);
    if let Some((_, _, true)) = pressed {
        set_marks(BTreeSet::new());
        redraw(hwnd);
    }
    // Released on the row without a drag: wait for the double-click
    // time; a second click, a move or a key cancels the rename.
    if pressed.is_some() && local(|u| &u.slow, |s| s.borrow().is_some()) {
        let at = crate::util::xy(lp);
        local(|u| &u.slow_at, |c| c.set(Some(at)));
        SetTimer(hwnd, SLOW_TIMER, GetDoubleClickTime(), None);
    } else {
        slow_cancel(hwnd);
    }
}

/// The double-click time passed after a click that may rename.
unsafe fn on_slow_click(hwnd: HWND) {
    let name = local(|u| &u.slow, |s| s.borrow_mut().take());
    slow_cancel(hwnd);
    // `marks` takes the app lock itself: read it before `with_app`.
    let set = marks();
    let still = appwin::with_app(|app| {
        app.selected_name() == name && marks_are_only(&set, name.as_deref())
    });
    if still && name.is_some() && !appwin::is_busy() && GetFocus() == hwnd {
        appwin::do_command(appwin::CMD_RENAME);
    }
}

/// A right press selects what was clicked.
unsafe fn on_right_down(hwnd: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    slow_cancel(hwnd);
    // The menu acts on the selection: select what was clicked.
    SetFocus(hwnd);
    let (x, y) = crate::util::xy(lp);
    let hit = row_at(x, y).filter(|&i| i < appwin::with_app(|app| app.view.entries.len()));
    let named = hit.and_then(|idx| appwin::with_app(|app| app.view.entries.get(idx).map(|e| (idx, e.name.clone()))));
    if let Some((idx, name)) = named {
        if !marks().contains(&name) {
            set_marks(BTreeSet::new());
        }
        appwin::with_app(|app| app.select(idx));
        appwin::send_job(appwin::Job::Preview(idx));
        redraw(hwnd);
        appwin::status_refresh();
    }
    // Lets Windows go on to send WM_CONTEXTMENU.
    DefWindowProcW(hwnd, WM_RBUTTONDOWN, wp, lp)
}

/// A double click opens a row (or sorts again).
unsafe fn on_double_click(hwnd: HWND, lp: LPARAM) {
    slow_cancel(hwnd);
    let (x, y) = crate::util::xy(lp);
    // The second of two quick clicks on a caption reverses again.
    if let Some(key) = caption_at(x, y) {
        sort_by(hwnd, key);
    }
    // Below the last row there is nothing to open.
    let rows = appwin::with_app(|app| app.view.entries.len());
    if let Some(idx) = row_at(x, y).filter(|&i| i < rows) {
        open_or_edit(hwnd, idx);
    }
}

/// The keys of the list.
unsafe fn on_key(hwnd: HWND, vk: u16) {
    slow_cancel(hwnd);
    match vk {
        VK_UP => move_sel(hwnd, -1),
        VK_DOWN => move_sel(hwnd, 1),
        VK_HOME => move_sel(hwnd, i32::MIN),
        VK_END => move_sel(hwnd, i32::MAX),
        VK_LEFT => scroll_to(hwnd, HORZ, -row_height()),
        VK_RIGHT => scroll_to(hwnd, HORZ, row_height()),
        VK_RETURN => {
            if let Some(idx) = appwin::with_app(|app| app.view.selected) {
                open_or_edit(hwnd, idx);
            }
        }
        VK_BACK /* one folder up */ => {
            appwin::navigate(rawfscore::app::Step::Up);
            after_nav(hwnd);
        }
        VK_DELETE => appwin::do_command(appwin::CMD_DELETE),
        VK_F2 => appwin::do_command(appwin::CMD_RENAME),
        _ => {}
    }
}

/// The context menu, asked with the mouse or the keyboard.
unsafe fn on_context_menu(lp: LPARAM) {
    let (x, y) = crate::util::xy(lp);
    // The point comes in screen coordinates already. Keyboard-invoked
    // (both -1): use the pointer position.
    let (sx, sy) = if x == -1 && y == -1 {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        (pt.x, pt.y)
    } else {
        (x, y)
    };
    appwin::show_file_context_menu(sx, sy);
}

/// The pointer moved: drag, hover and tips.
unsafe fn on_mouse_move(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    let (x, y) = crate::util::xy(lp);
    if let Some((sx, sy)) = local(|u| &u.slow_at, Cell::get)
        && ((x - sx).abs() > theme::s(4) || (y - sy).abs() > theme::s(4)) {
            slow_cancel(hwnd);
        }
    if let Some((px, py, _)) = local(|u| &u.press, Cell::get) {
        if wp & 0x1 == 0 {
            local(|u| &u.press, |p| p.set(None)); // released outside the list
        } else if !appwin::is_busy()
            && ((x - px).abs() > theme::s(5) || (y - py).abs() > theme::s(5))
        {
            local(|u| &u.press, |p| p.set(None));
            slow_cancel(hwnd);
            crate::dragout::start(hwnd, &dragged());
            redraw(hwnd);
            return;
        }
    }
    let h = row_at(x, y).filter(|&i| appwin::with_app(|app| i < app.view.entries.len()));
    if local(|u| &u.st, |st| st.borrow().hot_row) != h {
        local(|u| &u.st, |st| st.borrow_mut().hot_row = h);
        redraw(hwnd);
    }
    theme::tips_hover(hwnd, x, y);
    local(|u| &u.tracking, |t| shell::track_leave(hwnd, t));
}

/// Moves the selection by `delta` rows, stopping at the ends: `i32::MIN` and
/// `i32::MAX` give the first and the last.
fn move_sel(hwnd: HWND, delta: i32) {
    set_marks(BTreeSet::new());
    let n = appwin::with_app(|app| app.view.entries.len());
    if n == 0 {
        return;
    }
    let cur = appwin::with_app(|app| app.view.selected.unwrap_or(usize::MAX));
    let next = if cur == usize::MAX {
        0
    } else {
        (cur as i64 + i64::from(delta)).clamp(0, n as i64 - 1) as usize
    };
    appwin::with_app(|app| app.select(next));
    appwin::send_job(appwin::Job::Preview(next));
    ensure_visible(hwnd, next);
    redraw(hwnd);
    appwin::status_refresh();
}
