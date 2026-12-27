//! The pages that are not the Explorer: Help and About, as scrollable text
//! pages. One child window paints whichever page is current, with a vertical
//! scroll.
use crate::appwin;
use crate::draw;
use crate::shell;
use crate::theme::{self, Gfx, Pal};
use core::cell::{Cell, RefCell};
use core::ptr::null_mut;
use rawfscore::{APP_NAME, APP_VERSION};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::util::w;

pub const CLASS: &str = "RawFSManagerPages";

/// What this part of the window keeps, on its thread.
struct Local {
    /// How far the page is scrolled (page coordinates = client + scroll).
    scroll: Cell<i32>,
    tracking: Cell<bool>,
    /// The links of the About page, in page coordinates.
    links: RefCell<Vec<(RECT, String)>>,
}

thread_local! {
    static LOCAL: Local = const {
        Local {
            scroll: Cell::new(0),
            tracking: Cell::new(false),
            links: RefCell::new(Vec::new()),
        }
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Warn,
    Link,
}

/// The About text line by line: the risk warning stands alone (painted in
/// bold red) and every address on its own line (a link).
fn about_lines(lang: &rawfscore::lang::Lang) -> Vec<(String, Kind)> {
    // The language list is the menu's own: every language by its own name.
    let body = lang.tr("dialog.about_body").replace("{0}", &rawfscore::lang::DISPLAY_NAMES.join(", "));
    let warn = lang.tr("dialog.about_warn");
    let mut parts = body.splitn(3, "\n\n");
    let (p1, p2, rest) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    // The last paragraph says that the translations are machine-made.
    let text = format!(
        "{p1}\n\n{p2}\n{warn}\n\n{rest}\n{}\n\n{}",
        lang.tr("dialog.ai_notice"),
        lang.tr("about.translation_notice")
    );
    text.split('\n')
        .map(|l| {
            let kind = if l.starts_with("https://") {
                Kind::Link
            } else if l == warn {
                Kind::Warn
            } else {
                Kind::Plain
            };
            (l.to_string(), kind)
        })
        .collect()
}

fn about_font(f: &theme::Fonts, kind: Kind) -> HFONT {
    if kind == Kind::Warn { f.bold } else { f.lead }
}

/// Height of the About text at `width`.
fn about_height(hdc: HDC, f: &theme::Fonts, lang: &rawfscore::lang::Lang, width: i32) -> i32 {
    let blank = theme::measure(hdc, "A", f.lead, None).1;
    about_lines(lang)
        .iter()
        .map(|(t, k)| {
            if t.is_empty() {
                blank
            } else {
                theme::measure(hdc, t, about_font(f, *k), Some(width)).1
            }
        })
        .sum()
}

/// Paints the About text from `top`; the links are remembered (page
/// coordinates, `off` is the scroll).
fn draw_about(dc: HDC, f: &theme::Fonts, pal: &Pal, lang: &rawfscore::lang::Lang, area: &RECT, off: i32) {
    let (left, top, width) = (area.left, area.top, area.right - area.left);
    let blank = theme::measure(dc, "A", f.lead, None).1;
    let red = pal.tone(draw::Shape::Err).1;
    let mut links = Vec::new();
    let mut y = top;
    for (t, kind) in about_lines(lang) {
        if t.is_empty() {
            y += blank;
            continue;
        }
        let font = about_font(f, kind);
        let (tw, th) = theme::measure(dc, &t, font, Some(width));
        let r = RECT {
            left,
            top: y,
            right: left + width,
            bottom: y + th,
        };
        let color = match kind {
            Kind::Plain => pal.ink,
            Kind::Warn => red,
            Kind::Link => pal.accent,
        };
        theme::paragraph(dc, &t, &r, font, color);
        if kind == Kind::Link {
            let line = RECT {
                left,
                top: y + th - theme::s(3),
                right: left + tw,
                bottom: y + th - theme::s(3) + theme::s(1).max(1),
            };
            theme::fill(dc, &line, pal.accent);
            links.push((
                RECT {
                    left,
                    top: y + off,
                    right: left + tw,
                    bottom: y + th + off,
                },
                t.clone(),
            ));
        }
        y += th;
    }
    local(|u| &u.links, |l| *l.borrow_mut() = links);
}

/// The address under the point (page coordinates), if any.
fn link_at(x: i32, y_page: i32) -> Option<String> {
    local(|u| &u.links, |l| {
        l.borrow()
            .iter()
            .find(|(r, _)| crate::util::inside(r, x, y_page))
            .map(|(_, u)| u.clone())
    })
}

fn open_link(url: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let (verb, target) = (w("open"), w(url));
    // SAFETY: NUL-terminated strings that live through the call.
    unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
    }
}

pub fn register() {
    shell::register_class(CLASS, Some(proc));
}

pub fn create(parent: HWND, id: i32) -> HWND {
    shell::create_scroll_child(CLASS, parent, id)
}

/// The centered column every page is drawn in: (left, width).
fn column(w: i32) -> (i32, i32) {
    let cw = (w - theme::s(16)).min(theme::s(680)).max(theme::s(200));
    (((w - cw) / 2).max(0), cw)
}

/// Space above the text of the About page (icon, name and version).
const ABOUT_HEAD: i32 = 96;

/// The height of the current page's content for this width; the text
/// decides the scroll.
fn total_height(hdc: HDC, w: i32) -> i32 {
    let f = theme::shared();
    let page = appwin::cur_page();
    let width = column(w).1 - theme::s(40);
    let about = page == appwin::ABOUT_PAGE;
    let text_h = appwin::with_app(|app| {
        if about {
            about_height(hdc, &f, &app.ui.lang, width)
        } else {
            help_height(hdc, &f, &app.ui.lang, width)
        }
    });
    let head = if about { theme::s(ABOUT_HEAD) } else { 0 };
    theme::s(4) + theme::s(20) + head + text_h + theme::s(40)
}

/// The text of the Help page, without the risk warning.
fn page_text(lang: &rawfscore::lang::Lang) -> String {
    let (rw, ro) = rawfscore::container::format_names();
    let images = lang.tr("how.images").replace("{0}", &rw.join(", ")).replace("{1}", &ro.join(", "));
    format!("{}\n\n{images}", lang.tr("how.body"))
}

/// The risk warning that closes the Help page: bold and red, like the one of
/// the About page.
fn help_warn(lang: &rawfscore::lang::Lang) -> String {
    lang.tr("how.warn")
}

/// Height of the Help text at `width`: the text, a blank line, the warning.
fn help_height(hdc: HDC, f: &theme::Fonts, lang: &rawfscore::lang::Lang, width: i32) -> i32 {
    let blank = theme::measure(hdc, "A", f.lead, None).1;
    theme::measure(hdc, &page_text(lang), f.lead, Some(width)).1
        + blank
        + theme::measure(hdc, &help_warn(lang), f.bold, Some(width)).1
}

fn set_scroll(hwnd: HWND, total_h: i32) {
    let mut rc = RECT::default();
    // SAFETY: a window of this thread.
    unsafe { GetClientRect(hwnd, &mut rc) };
    let view = rc.bottom;
    let off = scroll().clamp(0, (total_h - view).max(0));
    local(|u| &u.scroll, |c| c.set(off));
    shell::set_vscroll(hwnd, total_h, view, off);
}

/// The 256 px image of the icon, reduced with a smooth filter to a 64 px
/// logo at (left, top) (the system would pick the 48 px one and stretch it).
fn draw_logo(dc: HDC, pal: &Pal, left: i32, top: i32) {
    // SAFETY: GDI objects made and freed here.
    unsafe {
        let icon = LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            1 as windows_sys::core::PCWSTR,
            IMAGE_ICON,
            256,
            256,
            0,
        );
        if icon.is_null() {
            return;
        }
        let big = CreateCompatibleDC(dc);
        let bmp = CreateCompatibleBitmap(dc, 256, 256);
        let old_bmp = SelectObject(big, bmp);
        theme::fill(big, &RECT { left: 0, top: 0, right: 256, bottom: 256 }, pal.card);
        DrawIconEx(big, 0, 0, icon as HICON, 256, 256, 0, null_mut(), DI_NORMAL);
        let mode = SetStretchBltMode(dc, 4 /* HALFTONE */);
        SetBrushOrgEx(dc, 0, 0, null_mut());
        // The logo keeps its orientation in a mirrored page.
        let saved = theme::keep_bitmaps(dc);
        StretchBlt(dc, left, top, theme::s(64), theme::s(64), big, 0, 0, 256, 256, SRCCOPY);
        theme::restore_layout(dc, saved);
        SetStretchBltMode(dc, mode);
        SelectObject(big, old_bmp);
        DeleteObject(bmp);
        DeleteDC(big);
        DestroyIcon(icon as HICON);
    }
}

fn paint(hwnd: HWND) {
    shell::paint_buffered(hwnd, |dc, rc| {
        let page = appwin::cur_page();
        if !matches!(page, appwin::HELP_PAGE | appwin::ABOUT_PAGE) {
            return;
        }
        let pal = Pal::get();
        let f = theme::shared();
        let g = Gfx::new(dc);
        let total_h = total_height(dc, rc.right);
        set_scroll(hwnd, total_h);
        let off = scroll();
        // SAFETY: the DC of this paint.
        let save_scroll = unsafe {
            let save = SaveDC(dc);
            IntersectClipRect(dc, 0, 0, rc.right, rc.bottom);
            save
        };
        appwin::with_app(|app| {
            // One card with the text, centered.
            let (x0, cw) = column(rc.right);
            let card = RECT {
                left: x0,
                top: theme::s(4) - off,
                right: x0 + cw,
                bottom: total_h - theme::s(8) - off,
            };
            g.round(&card, theme::s(10), Some(pal.card), Some(pal.line));
            let left = card.left + theme::s(20);
            let right = card.right - theme::s(20);
            let mut top = card.top + theme::s(20);
            if page == appwin::ABOUT_PAGE {
                draw_logo(dc, &pal, left, top);
                let name = RECT { left: left + theme::s(80), top: top + theme::s(2), right, bottom: top + theme::s(38) };
                theme::text(dc, APP_NAME, &name, f.title, pal.ink, 0);
                let version = RECT { left: name.left, top: name.bottom, right, bottom: name.bottom + theme::s(24) };
                theme::text(dc, &format!("v{APP_VERSION}"), &version, f.body, pal.dim, 0);
                top += theme::s(ABOUT_HEAD);
                draw_about(dc, &f, &pal, &app.ui.lang, &RECT { left, top, right, bottom: top }, off);
            } else {
                let text = page_text(&app.ui.lang);
                let width = right - left;
                let body_h = theme::measure(dc, &text, f.lead, Some(width)).1;
                let blank = theme::measure(dc, "A", f.lead, None).1;
                let pr = RECT { left, top, right, bottom: top + body_h };
                theme::paragraph(dc, &text, &pr, f.lead, pal.ink);
                let warn = help_warn(&app.ui.lang);
                let wh = theme::measure(dc, &warn, f.bold, Some(width)).1;
                let wr = RECT { left, top: top + body_h + blank, right, bottom: top + body_h + blank + wh };
                theme::paragraph(dc, &warn, &wr, f.bold, pal.tone(draw::Shape::Err).1);
            }
        });
        // SAFETY: the DC of this paint.
        unsafe { RestoreDC(dc, save_scroll) };
    });
}

/// The scroll offset (page coordinates = client + scroll).
fn scroll() -> i32 {
    local(|u| &u.scroll, Cell::get)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_SIZE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_VSCROLL | WM_MOUSEWHEEL => {
            let next = shell::card_scroll(hwnd, msg, wp, scroll(), theme::s(40), theme::s(300), theme::s(60));
            local(|u| &u.scroll, |c| c.set(next));
            0
        }
        WM_LBUTTONDOWN => {
            SetFocus(hwnd);
            let (x, y) = crate::util::xy(lp);
            let y_page = y + scroll();
            if let Some(url) = link_at(x, y_page) {
                open_link(&url);
            }
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = crate::util::xy(lp);
            theme::tips_hover(hwnd, x, y);
            local(|u| &u.tracking, |t| shell::track_leave(hwnd, t));
            0
        }
        WM_SETCURSOR => {
            let mut p = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
            GetCursorPos(&mut p);
            ScreenToClient(hwnd, &mut p);
            if (lp & 0xffff) as u32 == 1 /* HTCLIENT */ && link_at(p.x, p.y + scroll()).is_some() {
                SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                return 1;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_MOUSELEAVE => {
            local(|u| &u.tracking, |c| c.set(false));
            theme::tips_hide();
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
