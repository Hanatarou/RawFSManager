//! The results card of the search: the hits, one per row (a folder or file
//! icon, its name, where it is), under the file list. A click shows the
//! entry in the file list; the card stays, so the next hit is one click
//! away. The head has the count, the time and, while the search runs, its
//! progress and a Cancel button.
use crate::appwin;
use crate::searchbar;
use crate::shell;
use crate::theme::{self, Pal};
use crate::util::{inside, xy};
use core::cell::RefCell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: &str = "RawFSManagerResults";

#[derive(Default)]
struct St {
    off: i32,
    /// The Cancel button, while there is one.
    cancel: Option<RECT>,
    /// Where the rows start (below the head).
    top: i32,
    row_h: i32,
}

thread_local! {
    static ST: RefCell<St> = RefCell::new(St::default());
}

pub fn register() {
    shell::register_class(CLASS, Some(proc));
}

pub fn create(parent: HWND, id: i32) -> HWND {
    shell::create_scroll_child(CLASS, parent, id)
}

/// "12.3 s", or "2 min 05 s" from a minute on.
fn seconds(d: std::time::Duration) -> String {
    let s = d.as_secs_f64();
    if s < 60.0 {
        format!("{s:.1} s")
    } else {
        format!("{} min {:02} s", d.as_secs() / 60, d.as_secs() % 60)
    }
}

/// The head text: how many were found and how long it took (so far).
fn head_text(count: usize, took: Option<std::time::Duration>) -> String {
    let elapsed = took.map(seconds).unwrap_or_default();
    appwin::with_app(|app| app.say("ui.search_results", &[&count, &elapsed]))
}

fn paint(hwnd: HWND) {
    shell::paint_buffered(hwnd, |dc, rc| {
        let pal = Pal::get();
        let (card, head_b) = theme::card_with_head(dc, &pal, &rc);
        let f = theme::shared();
        let (rh, pad) = (theme::s(26), theme::s(12));
        let snap = searchbar::with(|s| {
            let took = s.took.or_else(|| s.started.map(|t| t.elapsed()));
            (s.hits.clone(), s.running, s.done, s.total, s.error.clone(), s.end, s.chosen, took, s.active)
        });
        let (hits, running, done, total, error, end, chosen, took, searched) = snap;
        let head = head_text(hits.len(), took);
        // Head: the count and time, then the progress and Cancel at the end.
        let mut right = card.right - pad;
        ST.with(|st| st.borrow_mut().cancel = None);
        if running {
            let label = appwin::tr("ui.search_cancel");
            let bw = theme::measure(dc, &label, f.body, None).0 + theme::s(24);
            let b = RECT { left: right - bw, top: card.top + theme::s(4), right, bottom: head_b - theme::s(4) };
            theme::Gfx::new(dc).round(&b, theme::s(6), Some(pal.card), Some(pal.btn_line));
            theme::text(dc, &label, &b, f.body, pal.ink, 1);
            ST.with(|st| st.borrow_mut().cancel = Some(b));
            right = b.left - theme::s(10);
            let bar = RECT { left: right - theme::s(140), top: head_b / 2 - theme::s(3), right, bottom: head_b / 2 + theme::s(3) };
            theme::Gfx::new(dc).round(&bar, theme::s(3), Some(pal.line), None);
            let frac = if total == 0 { 0.0 } else { (done as f64 / total as f64).min(1.0) };
            let filled = RECT { right: bar.left + ((bar.right - bar.left) as f64 * frac) as i32, ..bar };
            if filled.right > filled.left {
                theme::Gfx::new(dc).round(&filled, theme::s(3), Some(pal.accent), None);
            }
            right = bar.left - theme::s(10);
        }
        let tabs_end = searchbar::draw_tabs(dc, &pal, &card, head_b, [&appwin::tr("label.log"), &appwin::tr("ui.search_tab")]);
        let title = RECT { left: tabs_end + pad, top: card.top, right, bottom: head_b };
        if searched {
            theme::text(dc, &head, &title, f.body, pal.dim, 0);
        }
        // Rows.
        let view_h = card.bottom - head_b - theme::s(6);
        let notes = i32::from(error.is_some()) + i32::from(end.truncated) + i32::from(end.unreadable > 0);
        let idle_line = !searched || (hits.is_empty() && !running && error.is_none());
        let total_h = (hits.len() as i32 + notes + i32::from(idle_line)) * rh;
        let off = ST.with(|st| {
            let mut st = st.borrow_mut();
            st.row_h = rh;
            st.top = head_b + theme::s(2);
            st.off = st.off.clamp(0, (total_h - view_h).max(0));
            st.off
        });
        unsafe {
            shell::set_vscroll(hwnd, total_h, view_h.max(1), off);
            let clip = RECT { left: card.left + 1, top: head_b + 1, right: card.right - 1, bottom: card.bottom - 1 };
            shell::clipped(dc, &clip, || {
                let line = |i: i32, text: &str, ink: u32| {
                    let y = head_b + theme::s(2) + i * rh - off;
                    if y + rh >= head_b && y <= card.bottom {
                        let r = RECT { left: card.left + pad, top: y, right: card.right - pad, bottom: y + rh };
                        theme::text(dc, text, &r, f.body, ink, 0);
                    }
                };
                let mut n = 0;
                if let Some(e) = &error {
                    line(n, &appwin::with_app(|app| app.say("ui.search_error", &[e])), pal.tone(crate::draw::Shape::Err).1);
                    n += 1;
                }
                if idle_line {
                    line(n, &appwin::tr(if searched { "ui.search_none" } else { "ui.search_hint" }), pal.dim);
                    n += 1;
                }
                for (k, h) in hits.iter().enumerate() {
                    let y = head_b + theme::s(2) + (n + k as i32) * rh - off;
                    if y + rh < head_b || y > card.bottom {
                        continue;
                    }
                    let row = RECT { left: card.left + theme::s(4), top: y, right: card.right - theme::s(4), bottom: y + rh };
                    if chosen == Some(k) {
                        theme::Gfx::new(dc).round(&row, theme::s(5), Some(pal.btn_hot), None);
                    }
                    let ir = RECT { left: row.left + theme::s(8), right: row.left + theme::s(30), ..row };
                    let glyph = String::from_utf16_lossy(&[if h.is_dir { 0xE8B7 } else { 0xE8A5 }]);
                    theme::text(dc, &glyph, &ir, f.icon_s, pal.ink, 0);
                    let (parent, name) = h.path.rsplit_once('/').map_or(("", h.path.as_str()), |(p, n)| (p, n));
                    let half = (row.right - ir.right) * 2 / 5;
                    let nr = RECT { left: ir.right + theme::s(4), right: ir.right + theme::s(4) + half, ..row };
                    theme::text_name(dc, name, &nr, f.body, pal.ink, 0);
                    let pr = RECT { left: nr.right + theme::s(8), right: row.right - theme::s(6), ..row };
                    theme::text_path(dc, if parent.is_empty() { "/" } else { parent }, &pr, f.body, pal.dim);
                }
                n += hits.len() as i32;
                if end.truncated {
                    let t = appwin::with_app(|app| app.say("ui.search_limit", &[&rawfscore::app::HIT_LIMIT]));
                    line(n, &t, pal.dim);
                    n += 1;
                }
                if end.unreadable > 0 {
                    let t = appwin::with_app(|app| app.say("ui.search_unreadable", &[&end.unreadable]));
                    line(n, &t, pal.dim);
                }
            });
        }
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_LBUTTONDOWN => {
            let (x, y) = xy(lp);
            if let Some(t) = searchbar::tab_at(x, y) {
                searchbar::set_tab(t);
                return 0;
            }
            if ST.with(|st| st.borrow().cancel).is_some_and(|b| inside(&b, x, y)) {
                searchbar::cancel();
                return 0;
            }
            let (off, top, rh) = ST.with(|st| {
                let st = st.borrow();
                (st.off, st.top, st.row_h)
            });
            if rh == 0 || y < top {
                return 0;
            }
            let notes = searchbar::with(|s| i32::from(s.error.is_some()));
            let row = (y - top + off) / rh - notes;
            let path = searchbar::with(|s| {
                let k = usize::try_from(row).ok().filter(|k| *k < s.hits.len())?;
                s.chosen = Some(k);
                Some(s.hits[k].path.clone())
            });
            if let Some(path) = path {
                appwin::reveal(&path);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_VSCROLL | WM_MOUSEWHEEL => {
            let cur = ST.with(|st| st.borrow().off);
            let next = shell::card_scroll(hwnd, msg, wp, cur, theme::s(26), theme::s(200), theme::s(52));
            ST.with(|st| st.borrow_mut().off = next);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
