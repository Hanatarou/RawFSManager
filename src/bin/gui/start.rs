//! The start page (no volume open): the volumes that can be opened, the drop
//! area for images and the administrator notice.
use crate::appwin;
use crate::shell;
use crate::theme::{self, Gfx, Pal};
use crate::util::{inside, xy};
use core::cell::{Cell, RefCell};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{HDC, InvalidateRect};
use windows_sys::Win32::UI::Controls::{SetScrollInfo, ShowScrollBar};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: &str = "RawFSManagerStart";

#[derive(Clone)]
enum Hit {
    Open(String, usize),
    Choose,
    Elevate,
}

/// What this part of the window keeps, on its thread.
struct Local {
    hits: RefCell<Vec<(RECT, Hit)>>,
    scroll: Cell<i32>,
    content: Cell<i32>,
    /// What the scroll bar was last given (height of the content, of the view, position).
    bar: Cell<(i32, i32, i32)>,
}

thread_local! {
    static LOCAL: Local = const {
        Local {
            hits: RefCell::new(Vec::new()),
            scroll: Cell::new(0),
            content: Cell::new(0),
            bar: Cell::new((-1, -1, -1)),
        }
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

pub fn register() {
    shell::register_class(CLASS, Some(proc));
}

struct Row {
    label: String,
    /// Set when the row cannot be opened: why, and how serious it is.
    note: Option<(crate::draw::Shape, String)>,
    path: String,
    partition: usize,
    removable: bool,
}

/// The rows: the partitions of a source with several of them, or the volumes
/// of the disks.
fn rows() -> (Option<String>, Vec<Row>, bool) {
    appwin::with_app(|app| {
        let with_fs: Vec<_> = app
            .session.parts
            .iter()
            .filter(|p| {
                p.fs_guess
                    .as_deref()
                    .is_some_and(rawfscore::app::is_linux_fs)
            })
            .collect();
        if with_fs.len() > 1 {
            let head = format!("{} {}", app.ui.lang.tr("ui.partitions_of"), app.source_path);
            let rows = with_fs
                .iter()
                .map(|p| Row {
                    label: format!(
                        "#{} · {} · {} {}",
                        p.index,
                        p.fs_guess.clone().unwrap_or_default(),
                        rawfscore::fs_core::human_bytes(p.size_bytes),
                        p.name
                    ),
                    note: None,
                    path: app.source_path.clone(),
                    partition: p.index,
                    removable: false,
                })
                .collect();
            return (Some(head), rows, app.needs_admin || locked_disks(app));
        }
        let rows = app
            .session.volumes
            .iter()
            .map(|v| Row {
                label: appwin::volume_label(app, v),
                note: v.fs.is_none().then(|| {
                    // A disk that could be read with more rights, or not at all, is
                    // a warning; a Windows volume is only information.
                    let key = appwin::volume_note_key(v);
                    let shape = if matches!(key, "ui.unreadable" | "ui.needs_admin_short") {
                        crate::draw::Shape::Warn
                    } else {
                        crate::draw::Shape::Info
                    };
                    (shape, app.ui.lang.tr(key))
                }),
                path: v.path.clone(),
                partition: v.partition,
                removable: v.removable,
            })
            .collect();
        (None, rows, app.needs_admin || locked_disks(app))
    })
}

/// True when a disk cannot be read for lack of Administrator rights and
/// nothing has been granted (the note offers to ask again).
fn locked_disks(app: &rawfscore::app::App) -> bool {
    !crate::util::is_elevated()
        && !crate::helper::active()
        && app.session.volumes.iter().any(|v| !v.readable)
}

/// A dashed outline.
fn dashed(dc: HDC, r: &RECT, color: u32) {
    let (dash, step, t) = (theme::s(6), theme::s(10).max(2), theme::s(1).max(1));
    let mut x = r.left;
    while x < r.right {
        let right = (x + dash).min(r.right);
        for top in [r.top, r.bottom - t] {
            let seg = RECT {
                left: x,
                top,
                right,
                bottom: top + t,
            };
            theme::fill(dc, &seg, color);
        }
        x += step;
    }
    let mut y = r.top;
    while y < r.bottom {
        let bottom = (y + dash).min(r.bottom);
        for left in [r.left, r.right - t] {
            let seg = RECT {
                left,
                top: y,
                right: left + t,
                bottom,
            };
            theme::fill(dc, &seg, color);
        }
        y += step;
    }
}

/// The scroll bar of the window: shown when the volumes do not fit, with
/// the position of the content.
fn sync_scroll(hwnd: HWND) {
    unsafe {
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let now = (local(|u| &u.content, Cell::get), rc.bottom, local(|u| &u.scroll, Cell::get));
        if local(|u| &u.bar, |b| b.replace(now)) == now {
            return;
        }
        let mut si: SCROLLINFO = core::mem::zeroed();
        si.cbSize = size_of::<SCROLLINFO>() as u32;
        si.fMask = 0x7; // SIF_RANGE | SIF_PAGE | SIF_POS
        si.nMin = 0;
        si.nMax = now.0.max(1);
        si.nPage = now.1.max(1) as u32;
        si.nPos = now.2;
        SetScrollInfo(hwnd, SB_VERT, &si, 1);
        ShowScrollBar(hwnd, 1, (now.0 > now.1) as i32);
    }
}

fn paint(hwnd: HWND) {
    let (head, rows, admin_note) = rows();
    shell::paint_buffered(hwnd, |dc, rc| {
        local(|u| &u.hits, |h| h.borrow_mut().clear());
        let pal = Pal::get();
        let f = theme::shared();
        let g = Gfx::new(dc);
        let x0 = theme::s(8);
        let x1 = rc.right - theme::s(8);
        let r = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let scroll = local(|u| &u.scroll, Cell::get);
        let mut y = theme::s(8) - scroll;
        if let Some(h) = &head {
            let hr = r(x0, y, x1, y + theme::s(28));
            theme::text_path(dc, h, &hr, f.semi, pal.ink);
            y += theme::s(32);
        }
        // One card, one line per volume.
        let row_h = theme::s(40);
        let lines = rows.len().max(1) as i32;
        let card = r(x0, y, x1, y + lines * row_h);
        g.round(&card, theme::s(8), Some(pal.card), Some(pal.line));
        if rows.is_empty() {
            theme::text(dc, &appwin::tr("ui.no_disks"), &card, f.lead, pal.dim, 1);
        }
        let open = appwin::tr("ui.open");
        for (i, row) in rows.iter().enumerate() {
            let top = y + i as i32 * row_h;
            let rr = r(x0, top, x1, top + row_h);
            if i > 0 {
                let line = r(x0 + theme::s(12), top, x1 - theme::s(12), top + 1);
                theme::fill(dc, &line, pal.line);
            }
            let ink = if row.note.is_some() { pal.dim } else { pal.ink };
            let icon = if row.removable { 0xE88Eu16 } else { 0xEDA2 };
            let ir = r(x0 + theme::s(12), top, x0 + theme::s(36), rr.bottom);
            theme::text(
                dc,
                &String::from_utf16_lossy(&[icon]),
                &ir,
                f.icon_s,
                pal.dim,
                0,
            );
            // The right side takes what its word needs (the "Open" link or the
            // pill of the note), at most a third of the row: the name on the
            // left gets the rest.
            let room = x1 - x0;
            let want = match &row.note {
                Some((_, note)) => crate::draw::badge_width(dc, note) + theme::s(30),
                None => theme::measure(dc, &open, f.semi, None).0 + theme::s(40),
            };
            let side_w = want.max(theme::s(80)).min(room / 3).max(theme::s(60));
            let side = x1 - side_w;
            let lr = r(ir.right + theme::s(6), top, side, rr.bottom);
            theme::text(dc, &row.label, &lr, f.lead, ink, 0);
            let or = r(side, top, x1 - theme::s(14), rr.bottom);
            if let Some((shape, note)) = &row.note {
                let cy = (top + rr.bottom) / 2;
                crate::draw::badge_fit(dc, &g, &pal, *shape, note, (or.right, cy, or.right - or.left));
            } else {
                theme::text(dc, &open, &or, f.semi, pal.accent, 2);
                local(|u| &u.hits, |h| {
                    h.borrow_mut()
                        .push((rr, Hit::Open(row.path.clone(), row.partition)));
                });
            }
        }
        y += lines * row_h + theme::s(8);
        // The drop area takes what is left of the window.
        let note_h = if admin_note { theme::s(68) } else { 0 };
        let drop_h = (rc.bottom - theme::s(8) - note_h - y).max(theme::s(80));
        let drop = r(x0, y, x1, y + drop_h);
        dashed(dc, &drop, pal.btn_line);
        let mid = y + drop_h / 2;
        let a = r(x0, mid - theme::s(26), x1, mid);
        theme::text(dc, &appwin::tr("ui.drop"), &a, f.lead, pal.dim, 1);
        let b = r(x0, mid, x1, mid + theme::s(26));
        theme::text(dc, &appwin::tr("ui.choose"), &b, f.semi, pal.accent, 1);
        let (rw, ro) = rawfscore::container::format_names();
        let all = [rw, ro].concat().join(", ");
        let c = r(x0 + theme::s(12), mid + theme::s(30), x1 - theme::s(12), mid + theme::s(56));
        theme::text(dc, &appwin::tr("ui.formats").replace("{0}", &all), &c, f.body, pal.dim, 1);
        local(|u| &u.hits, |h| h.borrow_mut().push((drop, Hit::Choose)));
        y += drop_h + theme::s(8);
        if admin_note {
            let tone = pal.tone(crate::draw::Shape::Warn);
            let note = r(x0, y, x1, y + theme::s(60));
            g.round(&note, theme::s(6), Some(tone.0), None);
            let t = r(
                x0 + theme::s(12),
                y + theme::s(6),
                x1 - theme::s(12),
                y + theme::s(30),
            );
            theme::text(dc, &appwin::tr("ui.need_admin"), &t, f.body, tone.1, 0);
            let l = r(
                x0 + theme::s(12),
                y + theme::s(30),
                x1 - theme::s(12),
                y + theme::s(54),
            );
            theme::text(dc, &appwin::tr("ui.restart_admin"), &l, f.semi, tone.1, 0);
            local(|u| &u.hits, |h| h.borrow_mut().push((note, Hit::Elevate)));
            y += theme::s(68);
        }
        local(|u| &u.content, |c| c.set(y + scroll));
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint(hwnd);
            sync_scroll(hwnd);
            0
        }
        WM_VSCROLL => {
            local(|u| &u.scroll, |c| c.set(shell::vscroll_target(hwnd, wp, None, theme::s(40), None)));
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            theme::tips_hover(hwnd, x, y);
            0
        }
        WM_MOUSEWHEEL => {
            let d = crate::util::wheel_pixels(wp, theme::s(60));
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);
            let max = (local(|u| &u.content, Cell::get) - rc.bottom).max(0);
            local(|u| &u.scroll, |s| s.set((s.get() - d).clamp(0, max)));
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_SIZE => {
            local(|u| &u.scroll, |s| s.set(0));
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            SetFocus(hwnd);
            let (x, y) = xy(lp);
            let hit = local(|u| &u.hits, |h| {
                h.borrow()
                    .iter()
                    .find(|(r, _)| inside(r, x, y))
                    .map(|(_, hit)| hit.clone())
            });
            match hit {
                Some(Hit::Open(path, partition)) => appwin::select_volume(path, partition),
                Some(Hit::Choose) => appwin::do_command(appwin::CMD_OPEN_IMAGE),
                Some(Hit::Elevate) => appwin::do_command(appwin::CMD_ELEVATE),
                None => {}
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
