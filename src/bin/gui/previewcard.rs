//! The preview card: the content of the selected file (text, or the first
//! hex bytes of a binary), monospace, with a vertical scroll.
use crate::appwin;
use crate::shell;
use crate::theme::{self, Pal};
use core::cell::Cell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;


pub const CLASS: &str = "RawFSManagerPreview";

/// What this part of the window keeps, on its thread.
struct Local {
    off: Cell<i32>,
    /// The entry last painted: another one starts at the top.
    shown: Cell<Option<usize>>,
}

thread_local! {
    static LOCAL: Local = const {
        Local {
            off: Cell::new(0),
            shown: Cell::new(None),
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

pub fn create(parent: HWND, id: i32) -> HWND {
    shell::create_scroll_child(CLASS, parent, id)
}

/// (line height, line count, wrapped text) of the preview body.
fn body_metrics(hdc: HDC, w: i32) -> (i32, usize, String) {
    appwin::with_app(|app| {
        let font = theme::shared().mono;
        let (lh, _) = theme::measure(hdc, "Ag", font, None);
        // A message is drawn apart, as one paragraph.
        let wrapped = if app.view.preview_note {
            String::new()
        } else {
            theme::wrap_lines(hdc, font, &app.view.preview, w)
        };
        let n = wrapped.lines().count() + 1;
        (lh.max(theme::s(16)), n, wrapped)
    })
}

fn set_scroll(hwnd: HWND, total_h: i32, view_h: i32) {
    let max_off = (total_h - view_h).max(0);
    let off = local(|u| &u.off, Cell::get).clamp(0, max_off);
    local(|u| &u.off, |c| c.set(off));
    shell::set_vscroll(hwnd, total_h, view_h, off);
}

fn paint(hwnd: HWND) {
    unsafe {
        shell::paint_buffered(hwnd, |dc, rc| {
        let pal = Pal::get();
        let f = theme::shared();
        let (card, head_b) = theme::card_with_head(dc, &pal, &rc);
        let (lh, n, text) = body_metrics(dc, card.right - card.left - theme::s(28));
        let selected = appwin::with_app(|app| app.view.selected);
        if local(|u| &u.shown, |c| c.replace(selected)) != selected {
            local(|u| &u.off, |c| c.set(0));
        }
        let view_h = card.bottom - head_b - theme::s(8);
        // Outside the state lock: showing or hiding the bar sends messages.
        set_scroll(hwnd, n as i32 * lh, view_h);
        appwin::with_app(|app| {
            theme::text(
                dc,
                &app.ui.lang.tr("label.preview"),
                &RECT {
                    left: card.left + theme::s(14),
                    top: card.top,
                    right: card.right - theme::s(14),
                    bottom: head_b,
                },
                f.semi,
                pal.ink,
                0,
            );
            let off = local(|u| &u.off, Cell::get);
            // Clip to the body area and draw the visible lines.
            let clip = RECT { left: card.left + theme::s(4), top: head_b + 1, right: card.right - theme::s(4), bottom: card.bottom - theme::s(2) };
            shell::clipped(dc, &clip, || {
                let mut v: Vec<u16> = Vec::new();
                let mut y = head_b + theme::s(4) - off;
                for line in text.lines() {
                    // A blank line is never handed to GDI: the buffer of an
                    // empty Vec is not a readable address.
                    if !line.is_empty() && y >= head_b - lh && y <= card.bottom {
                        v.clear();
                        v.extend(line.encode_utf16());
                        SelectObject(dc, f.mono);
                        SetTextColor(dc, theme::rgb(pal.ink));
                        let mut r = RECT {
                            left: card.left + theme::s(10),
                            top: y,
                            right: card.right - theme::s(10),
                            bottom: y + lh + theme::s(4),
                        };
                        DrawTextW(dc, v.as_ptr(), v.len() as i32, &mut r, 0x20 | 0x800); // SINGLELINE|NOPREFIX
                    }
                    y += lh;
                }
            });
            if app.view.preview_note {
                theme::paragraph(
                    dc,
                    &app.view.preview,
                    &RECT {
                        left: card.left + theme::s(14),
                        top: head_b + theme::s(8),
                        right: card.right - theme::s(14),
                        bottom: card.bottom - theme::s(8),
                    },
                    f.body,
                    pal.dim,
                );
            }
            if app.view.preview.is_empty() && app.session.target.is_some() && app.view.selected.is_none() {
                theme::text(
                    dc,
                    &app.ui.lang.tr("label.preview_hint"),
                    &RECT {
                        left: card.left + theme::s(14),
                        top: head_b + theme::s(8),
                        right: card.right - theme::s(14),
                        bottom: head_b + theme::s(28),
                    },
                    f.body,
                    pal.dim,
                    0,
                );
            }
        });
                });
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_SIZE => {
            local(|u| &u.off, |c| c.set(0));
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = crate::util::xy(lp);
            theme::tips_hover(hwnd, x, y);
            0
        }
        WM_VSCROLL | WM_MOUSEWHEEL => {
            let next = shell::card_scroll(hwnd, msg, wp, local(|u| &u.off, Cell::get), theme::s(16), theme::s(200), theme::s(36));
            local(|u| &u.off, |c| c.set(next));
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
