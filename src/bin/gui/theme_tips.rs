//! The tooltips of the painted controls.
use super::*;

/// Start of a paint: from here the texts that do not fit are written down.
pub fn tips_begin() {
    local(|u| &u.tips_now, |c| *c.borrow_mut() = Some(Vec::new()));
}

/// End of the paint of `hwnd`: its cut texts are kept for the mouse.
pub fn tips_end(hwnd: HWND) {
    let list = local(|u| &u.tips_now, |c| c.borrow_mut().take()).unwrap_or_default();
    local(|u| &u.tips_map, |m| {
        let mut m = m.borrow_mut();
        // The windows that are gone leave nothing behind.
        if m.len() > 8 {
            // SAFETY: a plain query; a handle that is gone returns false.
            m.retain(|h, _| unsafe { IsWindow(*h as HWND) != 0 });
        }
        m.insert(hwnd as isize, list);
    });
    // The content may have scrolled under a resting pointer.
    if local(|u| &u.tip_origin, core::cell::Cell::get) == hwnd as isize
        && !local(|u| &u.tip_shown, |c| c.borrow().is_empty())
    {
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: `p` is a local that lives through both calls.
        unsafe {
            GetCursorPos(&mut p);
            ScreenToClient(hwnd, &mut p);
        }
        tips_hover(hwnd, p.x, p.y);
    }
}

/// Rows scrolled under a fixed header (above `y`) are not there for the mouse.
pub fn tips_drop_above(y: i32) {
    local(|u| &u.tips_now, |c| {
        if let Some(list) = c.borrow_mut().as_mut() {
            list.retain(|(r, _)| r.top >= y);
        }
    });
}

/// The mouse is at (x, y) of the painted area of `hwnd`: shows the whole
/// text if it is over a cut one, else hides.
pub fn tips_hover(hwnd: HWND, x: i32, y: i32) {
    let text = local(|u| &u.tips_map, |m| {
        m.borrow().get(&(hwnd as isize)).and_then(|l| {
            l.iter()
                .rev()
                .find(|(r, _)| crate::util::inside(r, x, y))
                .map(|(_, t)| t.clone())
        })
    });
    match text {
        Some(t) => tip_show(&t, hwnd),
        None => tips_hide(),
    }
}

pub(super) const TIP_CLASS: &str = "RawFSManagerTip";

/// The floating tip: a small window of our own, in the colors of the theme,
/// that never takes the focus or the mouse.
pub(super) fn tip_window() -> HWND {
    let cur = local(|u| &u.tip_win, core::cell::Cell::get);
    if cur != 0 {
        return cur as HWND;
    }
    // SAFETY: the class record, the class name and the window name are locals that live through the calls, and
    // the window procedure is `tip_proc` of this module.
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = w(TIP_CLASS);
        crate::shell::ensure_class(TIP_CLASS, Some(tip_proc));
        // NOACTIVATE | TOOLWINDOW | TOPMOST | TRANSPARENT; WS_POPUP.
        let tip = CreateWindowExW(
            0x0800_0000 | 0x80 | 0x8 | 0x20,
            cls.as_ptr(),
            std::ptr::null(),
            0x8000_0000,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        local(|u| &u.tip_win, |c| c.set(tip as isize));
        tip
    }
}

pub(super) unsafe extern "system" fn tip_proc(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    match msg {
        WM_ERASEBKGND => 1,
        WM_NCHITTEST => -1, // HTTRANSPARENT
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = core::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);
            let pal = Pal::get();
            fill(dc, &rc, pal.btn_line);
            let inner = RECT {
                left: 1,
                top: 1,
                right: rc.right - 1,
                bottom: rc.bottom - 1,
            };
            fill(dc, &inner, pal.card);
            let text = local(|u| &u.tip_shown, |c| c.borrow().clone());
            let tr = RECT {
                left: s(9),
                top: s(6),
                right: rc.right - s(9),
                bottom: rc.bottom - s(6),
            };
            paragraph(dc, &text, &tr, shared().body, pal.ink);
            EndPaint(hwnd, &ps);
            0
        }
        WM_TIMER => {
            // Gone once the pointer leaves the window it belongs to, or a
            // button goes down.
            let down = (GetAsyncKeyState(0x01) | GetAsyncKeyState(0x02)) < 0;
            let origin = local(|u| &u.tip_origin, core::cell::Cell::get);
            let mut p = POINT { x: 0, y: 0 };
            GetCursorPos(&mut p);
            // A control of that window (the shortcut button, say) counts as
            // the window: the tip must not go away and come back under it.
            let under = WindowFromPoint(p);
            let outside =
                origin != 0 && under as isize != origin && IsChild(origin as HWND, under) == 0;
            if down || outside {
                tips_hide();
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Shows `text` at the pointer, moved only as far as needed to stay whole
/// inside the work area of that screen. Called again, it follows the pointer.
pub(super) fn tip_show(text: &str, origin: HWND) {
    local(|u| &u.tip_origin, |c| c.set(origin as isize));
    let changed = local(|u| &u.tip_shown, |c| *c.borrow() != text);
    if changed {
        local(|u| &u.tip_shown, |c| *c.borrow_mut() = text.to_string());
    }
    let tip = tip_window();
    // SAFETY: `p` and `mi` are locals that live through the calls and `mi.cbSize` is set; the device context
    // taken from `tip` is released in this block.
    unsafe {
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p);
        let mut mi: MONITORINFO = core::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let mon = MonitorFromPoint(p, 1 /* MONITOR_DEFAULTTONEAREST */);
        if GetMonitorInfoW(mon, &mut mi) == 0 {
            // an old tip must not stay over something else
            ShowWindow(tip, SW_HIDE);
            return;
        }
        let a = mi.rcWork;
        let max_w = s(520).min((a.right - a.left - s(16)).max(s(120)));
        let dc = GetDC(tip);
        let (tw, th) = measure(dc, text, shared().body, Some(max_w - s(18)));
        ReleaseDC(tip, dc);
        let (wd, ht) = (tw + s(20), (th + s(12)).min(a.bottom - a.top));
        let x = rawfscore::i18n_layout::tip_left(p.x, wd, s(12), a.left, a.right, rtl());
        // No room below: above the pointer, so the tip never covers it.
        let mut y = p.y + s(20);
        if y + ht > a.bottom {
            y = p.y - ht - s(8);
        }
        let y = y.min(a.bottom - ht).max(a.top);
        // Moving the window under a resting pointer makes Windows send a new
        // mouse move, which would move it again: it flickers. So it is only
        // touched when its place or its text really changed.
        if !changed && local(|u| &u.tip_at, core::cell::Cell::get) == (x, y, wd, ht) {
            return;
        }
        local(|u| &u.tip_at, |c| c.set((x, y, wd, ht)));
        // HWND_TOPMOST; SWP_NOACTIVATE | SWP_SHOWWINDOW.
        SetWindowPos(tip, (-1isize) as HWND, x, y, wd, ht, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        if changed {
            InvalidateRect(tip, std::ptr::null(), 0);
        }
        SetTimer(tip, 1, 120, None);
    }
}

/// A tooltip with this text at the pointer (for a control the program does
/// not paint).
pub fn tip_text(t: &str) {
    tip_show(t, null_mut());
}

pub fn tips_hide() {
    if local(|u| &u.tip_shown, |c| c.borrow().is_empty()) {
        return;
    }
    local(|u| &u.tip_shown, |c| c.borrow_mut().clear());
    local(|u| &u.tip_at, |c| c.set((0, 0, 0, 0)));
    let cur = local(|u| &u.tip_win, core::cell::Cell::get);
    if cur != 0 {
        // SAFETY: `cur` is the tip window of this module; a handle that is gone only makes the calls fail.
        unsafe {
            KillTimer(cur as HWND, 1);
            ShowWindow(cur as HWND, SW_HIDE);
        }
    }
}
