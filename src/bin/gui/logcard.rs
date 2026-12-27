//! The log card: the operation log of the program, one line per entry with
//! the status shape (ok / error / info) before it. Newest at the bottom,
//! scrolled there by default.
use crate::appwin;
use crate::shell;
use crate::theme::{self, Pal};
use core::cell::RefCell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::*;


pub const CLASS: &str = "RawFSManagerLog";

#[derive(Default)]
struct St {
    off: i32,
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

fn shape_of(k: rawfscore::app::LogKind) -> crate::draw::Shape {
    match k {
        rawfscore::app::LogKind::Ok => crate::draw::Shape::Ok,
        rawfscore::app::LogKind::Err => crate::draw::Shape::Err,
        rawfscore::app::LogKind::Info => crate::draw::Shape::Info,
        rawfscore::app::LogKind::Warn => crate::draw::Shape::Warn,
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        shell::paint_buffered(hwnd, |dc, rc| {
        let pal = Pal::get();
        let (card, head_b) = theme::card_with_head(dc, &pal, &rc);
        theme::cached(|f| {
            appwin::with_app(|app| {
                crate::searchbar::draw_tabs(dc, &pal, &card, head_b, [&app.ui.lang.tr("label.log"), &app.ui.lang.tr("ui.search_tab")]);
                let line_h = theme::s(24);
                let n = app.log.len();
                let view_h = card.bottom - head_b - theme::s(6);
                let total = n as i32 * line_h;
                let max_off = (total - view_h).max(0);
                ST.with(|st| {
                    let mut st = st.borrow_mut();
                    // Follow the tail while the user is at (or near) it.
                    if st.off >= max_off - line_h * 2 {
                        st.off = max_off;
                    }
                    st.off = st.off.clamp(0, max_off);
                });
                let off = ST.with(|st| st.borrow().off);
                shell::set_vscroll(hwnd, total, view_h, off);
                let icon = line_h * 14 / 24;
                let clip = RECT { left: card.left + 1, top: head_b + 1, right: card.right - 1, bottom: card.bottom - 1 };
                shell::clipped(dc, &clip, || {
                    for (i, (kind, msg)) in app.log.iter().enumerate() {
                        let y = head_b + theme::s(2) + i as i32 * line_h - off;
                        if y + line_h < head_b || y > card.bottom {
                            continue;
                        }
                        let sh = shape_of(*kind);
                        crate::draw::shape(
                            dc,
                            sh,
                            card.left + theme::s(12),
                            y + (line_h - icon) / 2,
                            icon,
                        );
                        let ink = match kind {
                            rawfscore::app::LogKind::Ok => pal.tone(crate::draw::Shape::Ok).1,
                            rawfscore::app::LogKind::Err => pal.tone(crate::draw::Shape::Err).1,
                            rawfscore::app::LogKind::Info => pal.dim,
                            rawfscore::app::LogKind::Warn => pal.tone(crate::draw::Shape::Err).1,
                        };
                        let font = if *kind == rawfscore::app::LogKind::Warn { f.bold } else { f.body };
                        theme::text_path(
                            dc,
                            &app.ui.lang.shown(msg),
                            &RECT {
                                left: card.left + theme::s(12) + icon + theme::s(8),
                                top: y,
                                right: card.right - theme::s(12),
                                bottom: y + line_h,
                            },
                            font,
                            ink,
                        );
                    }
                });
            });
        });
                });
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_LBUTTONDOWN => {
            let (x, y) = crate::util::xy(lp);
            if let Some(t) = crate::searchbar::tab_at(x, y) {
                crate::searchbar::set_tab(t);
            }
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = crate::util::xy(lp);
            theme::tips_hover(hwnd, x, y);
            0
        }
        WM_VSCROLL | WM_MOUSEWHEEL => {
            let cur = ST.with(|st| st.borrow().off);
            let next = shell::card_scroll(hwnd, msg, wp, cur, theme::s(24), theme::s(200), theme::s(48));
            ST.with(|st| st.borrow_mut().off = next);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
