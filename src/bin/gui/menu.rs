//! A pop-up menu drawn like the rest of the program (card, 6 px corners,
//! accent tint under the item the pointer or the arrow keys are on), instead
//! of the system menu. Modal: `pick` returns the index of the item chosen, or
//! None when the menu is dismissed (Esc, a click outside, another window
//! taking the focus).
use crate::appwin;
use crate::shell;
use crate::theme::{self, Gfx, Pal};
use crate::util::w;
use core::cell::RefCell;
use core::ptr::null_mut;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LBUTTON,
    VK_RBUTTON, VK_RETURN, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone)]
pub struct Item {
    /// Text; a tab splits it into the label and a hint on the right (a
    /// shortcut).
    pub label: String,
    pub checked: bool,
    pub sep: bool,
    pub enabled: bool,
    /// A risky action: red and bold, like the red buttons.
    pub danger: bool,
    /// Shown as a tooltip while the item is under the pointer or the arrow
    /// keys ("" = none).
    pub tip: String,
    /// A list that opens beside the item (marked with ">"); empty = none.
    pub sub: Vec<Item>,
    /// What the item does (the caller's command number; 0 = none), so the
    /// answer does not depend on where the item sits.
    pub cmd: u16,
}

impl Item {
    /// A label shown as it is (a name from the system can hold an
    /// ampersand).
    pub fn new(label: &str) -> Item {
        Item {
            label: label.to_string(),
            checked: false,
            sep: false,
            enabled: true,
            danger: false,
            tip: String::new(),
            sub: Vec::new(),
            cmd: 0,
        }
    }
    pub fn sep() -> Item {
        Item { sep: true, enabled: false, ..Item::new("") }
    }
    pub fn checked(mut self, on: bool) -> Item {
        self.checked = on;
        self
    }
    pub fn enabled(mut self, on: bool) -> Item {
        self.enabled = on;
        self
    }
    pub fn danger(mut self, on: bool) -> Item {
        self.danger = on;
        self
    }
    pub fn cmd(mut self, cmd: u16) -> Item {
        self.cmd = cmd;
        self
    }
    pub fn sub(mut self, items: Vec<Item>) -> Item {
        self.sub = items;
        self
    }
    pub fn tip(mut self, t: &str) -> Item {
        self.tip = t.to_string();
        self
    }
}

#[derive(Default)]
struct St {
    items: Vec<Item>,
    rects: Vec<RECT>,
    hot: Option<usize>,
    tip_on: Option<usize>,
    /// The item chosen and, when it has a list, the one chosen in it.
    result: Option<(usize, Option<usize>)>,
    /// The list open beside the menu.
    child: Option<Child>,
    done: bool,
    hwnd: isize,
    /// The menu opened while a mouse button was down: the release of that
    /// same press is not a choice.
    held: bool,
}

struct Child {
    hwnd: isize,
    /// The item it belongs to.
    parent: usize,
    items: Vec<Item>,
    rects: Vec<RECT>,
    hot: Option<usize>,
}

/// What this part of the window keeps, on its thread.
struct Local {
    st: RefCell<St>,
    in_window: core::cell::Cell<bool>,
    /// The main window: the owner when nothing else is active.
    owner: core::cell::Cell<isize>,
}

thread_local! {
    static LOCAL: Local = Local {
        st: RefCell::new(St::default()),
        in_window: core::cell::Cell::new(false),
        owner: core::cell::Cell::new(0),
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

pub fn set_owner(hwnd: HWND) {
    local(|u| &u.owner, |o| o.set(hwnd as isize));
}

/// Runs `f` with the menus owned by `hwnd` (a dialog), and gives them back
/// to the main window however `f` ends.
pub fn with_owner<R>(hwnd: HWND, f: impl FnOnce() -> R) -> R {
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            set_owner(appwin::main_hwnd());
        }
    }
    set_owner(hwnd);
    let _back = Back;
    f()
}

fn main_hwnd() -> HWND {
    local(|u| &u.owner, std::cell::Cell::get) as HWND
}

fn finish(result: Option<(usize, Option<usize>)>) {
    let h = local(|u| &u.st, |st| st.borrow().hwnd);
    unsafe { KillTimer(h as HWND, OPEN_TIMER) };
    local(|u| &u.st, |st| {
        let mut st = st.borrow_mut();
        // The first answer stands: destroying the window deactivates it,
        // which would otherwise answer "nothing" again.
        if st.done {
            return;
        }
        st.result = result;
        st.done = true;
    });
    theme::tips_hide();
}

fn step(from: Option<usize>, dir: i32) -> Option<usize> {
    local(|u| &u.st, |st| step_items(&st.borrow().items, from, dir))
}

/// The next item from `from` in the direction `dir` that can be chosen
/// (separators and disabled ones are passed over).
fn step_items(items: &[Item], from: Option<usize>, dir: i32) -> Option<usize> {
    let n = items.len() as i32;
    if n == 0 {
        return None;
    }
    let mut i = match from {
        Some(i) => i as i32,
        None if dir > 0 => -1,
        None => n,
    };
    for _ in 0..n {
        i = (i + dir).rem_euclid(n);
        if !items[i as usize].sep && items[i as usize].enabled {
            return Some(i as usize);
        }
    }
    None
}

fn hit(lp: LPARAM) -> Option<usize> {
    under(lp).filter(|&i| local(|u| &u.st, |st| st.borrow().items[i].enabled))
}

/// The item under the pointer, greyed ones included (they carry the reason
/// they are off in their tip).
fn under(lp: LPARAM) -> Option<usize> {
    let (x, y) = crate::util::xy(lp);
    local(|u| &u.st, |st| {
        let st = st.borrow();
        item_at(&st.items, &st.rects, x, y)
    })
}

/// The tooltip of the item the pointer or the keys are on (hidden when it
/// has none).
fn show_tip(h: Option<usize>) {
    let tip = local(|u| &u.st, |st| h.and_then(|i| st.borrow().items.get(i).map(|it| it.tip.clone())))
        .unwrap_or_default();
    if tip.is_empty() {
        theme::tips_hide();
    } else {
        theme::tip_text(&tip);
    }
}

fn client(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    rc
}

const OPEN_TIMER: usize = 77;

fn paint(hwnd: HWND) {
    shell::paint_buffered(hwnd, |dc, _rc| {
        let rc = client(hwnd);
        let pal = Pal::get();
        theme::fill(dc, &rc, pal.bg);
        let g = Gfx::new(dc);
        g.round(&rc, theme::s(8), Some(pal.card), Some(pal.btn_line));
        theme::cached(|f| {
            local(|u| &u.st, |st| {
                let st = st.borrow();
                let (items, rects, marked) = match &st.child {
                    Some(c) if c.hwnd == hwnd as isize => (&c.items, &c.rects, c.hot),
                    // The item whose list is open stays marked.
                    child => (
                        &st.items,
                        &st.rects,
                        st.hot.or(child.as_ref().map(|c| c.parent)),
                    ),
                };
                for (i, it) in items.iter().enumerate() {
                    let r = rects[i];
                    if it.sep {
                        let mid = r.top + (r.bottom - r.top) / 2;
                        theme::fill(
                            dc,
                            &RECT {
                                left: r.left + theme::s(10),
                                top: mid,
                                right: r.right - theme::s(10),
                                bottom: mid + 1,
                            },
                            pal.div,
                        );
                        continue;
                    }
                    let hot = marked == Some(i) && it.enabled;
                    if hot {
                        g.round(
                            &RECT {
                                left: r.left + theme::s(4),
                                top: r.top,
                                right: r.right - theme::s(4),
                                bottom: r.bottom,
                            },
                            theme::s(5),
                            Some(pal.accent_tint),
                            None,
                        );
                    }
                    let ink = if !it.enabled {
                        pal.dim
                    } else if it.danger {
                        pal.tone(crate::draw::Shape::Err).1
                    } else {
                        pal.ink
                    };
                    if it.checked {
                        g.tick(
                            r.left + theme::s(9),
                            r.top + (r.bottom - r.top - theme::s(18)) / 2,
                            theme::s(18),
                            pal.accent,
                        );
                    }
                    let (label, hint) = it.label.split_once('\t').unwrap_or((&it.label, ""));
                    let arrow = if it.sub.is_empty() {
                        0
                    } else {
                        let ar = RECT {
                            left: r.right - theme::s(30),
                            top: r.top,
                            right: r.right - theme::s(12),
                            bottom: r.bottom,
                        };
                        theme::text(
                            dc,
                            rawfscore::i18n_layout::list_mark(theme::rtl()),
                            &ar,
                            f.body,
                            pal.dim,
                            DT_RIGHT,
                        );
                        theme::s(20)
                    };
                    let tr = RECT {
                        left: r.left + theme::s(34),
                        top: r.top,
                        right: r.right - theme::s(14) - arrow,
                        bottom: r.bottom,
                    };
                    let font = if it.danger && it.enabled {
                        f.semi
                    } else {
                        f.body
                    };
                    theme::text(dc, label, &tr, font, ink, DT_LEFT);
                    if !hint.is_empty() {
                        theme::text(dc, hint, &tr, f.small, pal.dim, DT_RIGHT);
                    }
                }
            });
        });
    });
}

/// The item of a window under a point of it.
fn item_at(items: &[Item], rects: &[RECT], x: i32, y: i32) -> Option<usize> {
    rects
        .iter()
        .position(|r| crate::util::inside(r, x, y))
        .filter(|&i| !items[i].sep)
}

/// A mouse position of the menu (which holds the capture) as a position in
/// the open list, when it is over it.
unsafe fn in_child(hwnd: HWND, lp: LPARAM) -> Option<(i32, i32)> {
    let child = local(|u| &u.st, |st| st.borrow().child.as_ref().map(|c| c.hwnd))? as HWND;
    let (x, y) = crate::util::xy(lp);
    let mut p = POINT { x, y };
    ClientToScreen(hwnd, &mut p);
    let mut r = RECT::default();
    GetWindowRect(child, &mut r);
    // The point is on the screen; the list counts x from its own left edge,
    // or from its right edge when the layout is mirrored.
    crate::util::inside(&r, p.x, p.y).then_some((
        rawfscore::i18n_layout::client_x(p.x, r.left, r.right, theme::rtl()),
        p.y - r.top,
    ))
}

fn repaint(hwnd: HWND) {
    // SAFETY: our own windows.
    unsafe {
        InvalidateRect(hwnd, std::ptr::null(), 0);
        if let Some(c) = local(|u| &u.st, |st| st.borrow().child.as_ref().map(|c| c.hwnd)) {
            InvalidateRect(c as HWND, std::ptr::null(), 0);
        }
    }
}

fn close_child() {
    let gone = local(|u| &u.st, |st| st.borrow_mut().child.take());
    if let Some(c) = gone {
        // SAFETY: our own window.
        unsafe { DestroyWindow(c.hwnd as HWND) };
    }
}

/// Opens the list of item `i`, beside the menu, closing any other one.
unsafe fn open_child(hwnd: HWND, i: usize) {
    if local(|u| &u.st, |st| st.borrow().child.as_ref().map(|c| c.parent)) == Some(i) {
        return;
    }
    close_child();
    let (items, row) = local(|u| &u.st, |st| {
        let st = st.borrow();
        (st.items[i].sub.clone(), st.rects[i])
    });
    if items.is_empty() {
        return;
    }
    let mut menu = RECT::default();
    GetWindowRect(hwnd, &mut menu);
    let mut mi: MONITORINFO = core::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromWindow(hwnd, 2 /* NEAREST */), &mut mi);
    let wa = mi.rcWork;
    let (width, height, rects) = measure_items(&items, theme::s(180), wa.bottom - wa.top);
    // Towards the reading direction (right, or left when mirrored); to the
    // other side when there is no room.
    let overlap = theme::s(4);
    let x = rawfscore::i18n_layout::sublist_left(
        menu.left,
        menu.right,
        width,
        overlap,
        wa.left,
        wa.right,
        theme::rtl(),
    );
    let y = (menu.top + row.top - theme::s(6))
        .min(wa.bottom - height)
        .max(wa.top);
    // WS_EX_NOACTIVATE: the menu keeps the focus.
    let win = create_popup(0x0800_0088, hwnd, x, y, width, height);
    if win.is_null() {
        return;
    }
    local(|u| &u.st, |st| {
        st.borrow_mut().child = Some(Child {
            hwnd: win as isize,
            parent: i,
            items,
            rects,
            hot: None,
        });
    });
    ShowWindow(win, SW_SHOWNOACTIVATE);
    repaint(hwnd);
}

/// Enter or a click on an item: opens its list or answers with it.
unsafe fn choose(hwnd: HWND, i: usize) {
    if local(|u| &u.st, |st| st.borrow().items[i].sub.is_empty()) {
        finish(Some((i, None)));
    } else {
        KillTimer(hwnd, OPEN_TIMER);
        open_child(hwnd, i);
    }
}

/// The choice under the pointer in the open list.
fn choose_in_child(x: i32, y: i32) {
    let chosen = local(|u| &u.st, |st| {
        let st = st.borrow();
        let c = st.child.as_ref()?;
        item_at(&c.items, &c.rects, x, y)
            .filter(|&j| c.items[j].enabled)
            .map(|j| (c.parent, Some(j)))
    });
    if chosen.is_some() {
        finish(chosen);
    }
}

/// Arrow keys, Enter and Esc while a list is open; true when handled.
unsafe fn child_key(hwnd: HWND, vk: u16) -> bool {
    let Some((hot, parent)) = local(|u| &u.st, |st| {
        st.borrow()
            .child
            .as_ref()
            .map(|c| (c.hot, c.parent))
    }) else {
        return false;
    };
    if vk == VK_ESCAPE || vk == rawfscore::i18n_layout::list_keys(theme::rtl()).1 {
        close_child();
        local(|u| &u.st, |st| st.borrow_mut().hot = Some(parent));
    } else if vk == VK_DOWN || vk == VK_UP {
        local(|u| &u.st, |st| {
            if let Some(c) = st.borrow_mut().child.as_mut() {
                c.hot = step_items(&c.items, hot, if vk == VK_DOWN { 1 } else { -1 });
            }
        });
    } else if vk == VK_RETURN
        && let Some(h) = hot
        && local(|u| &u.st, |st| st.borrow().child.as_ref().is_some_and(|c| c.items.get(h).is_some_and(|i| i.enabled && !i.sep))) {
            finish(Some((parent, Some(h))));
        }
    repaint(hwnd);
    true
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // The open list only paints itself; the menu handles its input.
    let is_menu = local(|u| &u.st, |st| st.borrow().hwnd) == hwnd as isize;
    if !is_menu && !matches!(msg, WM_PAINT | WM_ERASEBKGND | WM_MOUSEACTIVATE) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    match msg {
        WM_NCDESTROY => {
            finish(None);
            0
        }
        WM_ERASEBKGND | WM_PAINT => shell::painted(msg, || paint(hwnd)),
        WM_MOUSEMOVE => {
            if let Some((x, y)) = in_child(hwnd, lp) {
                KillTimer(hwnd, OPEN_TIMER);
                theme::tips_hide();
                local(|u| &u.st, |st| {
                    let mut st = st.borrow_mut();
                    st.hot = None;
                    if let Some(c) = st.child.as_mut() {
                        c.hot = item_at(&c.items, &c.rects, x, y);
                    }
                });
                repaint(hwnd);
                return 0;
            }
            let h = hit(lp);
            if local(|u| &u.st, |st| st.borrow().hot) != h {
                local(|u| &u.st, |st| {
                    let mut st = st.borrow_mut();
                    st.hot = h;
                    if let Some(c) = st.child.as_mut() {
                        c.hot = None;
                    }
                });
                // A short wait, so crossing another item on the way to an
                // open list does not close it.
                if h.is_some() {
                    SetTimer(hwnd, OPEN_TIMER, 250, None);
                }
                repaint(hwnd);
            }
            // The tip of the item under the pointer, enabled or not; else the
            // whole text of a label that was cut.
            let u = under(lp);
            let changed = local(|u| &u.st, |st| core::mem::replace(&mut st.borrow_mut().tip_on, u)) != u;
            let has_tip = local(|u| &u.st, |st| u.and_then(|i| st.borrow().items.get(i).map(|it| !it.tip.is_empty())))
                == Some(true);
            if has_tip {
                show_tip(u); // follows the pointer
            } else {
                if changed {
                    theme::tips_hide();
                }
                let (x, y) = crate::util::xy(lp);
                theme::tips_hover(hwnd, x, y);
            }
            0
        }
        WM_TIMER if wp == OPEN_TIMER => {
            KillTimer(hwnd, OPEN_TIMER);
            if let Some(i) = local(|u| &u.st, |st| st.borrow().hot) {
                if local(|u| &u.st, |st| st.borrow().items[i].sub.is_empty()) {
                    close_child();
                    repaint(hwnd);
                } else {
                    open_child(hwnd, i);
                }
            }
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            local(|u| &u.st, |st| st.borrow_mut().held = false);
            let (x, y) = crate::util::xy(lp);
            let rc = client(hwnd);
            if in_child(hwnd, lp).is_none() && (x < 0 || y < 0 || x >= rc.right || y >= rc.bottom) {
                finish(None);
            }
            0
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            // The release of the press that opened the menu: the menu stays
            // open for the click that chooses.
            if local(|u| &u.st, |st| core::mem::take(&mut st.borrow_mut().held)) {
                return 0;
            }
            if let Some((x, y)) = in_child(hwnd, lp) {
                choose_in_child(x, y);
            } else if let Some(i) = hit(lp) {
                choose(hwnd, i);
            }
            0
        }
        WM_KEYDOWN => {
            let vk = wp as u16;
            if child_key(hwnd, vk) {
                return 0;
            }
            let hot = local(|u| &u.st, |st| st.borrow().hot);
            let next = if vk == VK_DOWN {
                Some(step(hot, 1))
            } else if vk == VK_UP {
                Some(step(hot, -1))
            } else if vk == VK_HOME {
                Some(step(None, 1))
            } else if vk == VK_END {
                Some(step(None, -1))
            } else {
                None
            };
            if let Some(n) = next {
                local(|u| &u.st, |st| st.borrow_mut().hot = n);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                show_tip(n);
            } else if vk == VK_RETURN || vk == rawfscore::i18n_layout::list_keys(theme::rtl()).0 {
                if let Some(i) = hot {
                    let has_list = local(|u| &u.st, |st| !st.borrow().items[i].sub.is_empty());
                    if vk == VK_RETURN || has_list {
                        choose(hwnd, i);
                        // From the keyboard the list starts on its first item.
                        local(|u| &u.st, |st| {
                            if let Some(c) = st.borrow_mut().child.as_mut() {
                                c.hot = Some(0);
                            }
                        });
                        repaint(hwnd);
                    }
                }
            } else if vk == VK_ESCAPE {
                finish(None);
            }
            0
        }
        WM_SYSCHAR => 0, // Alt stays out of the menu
        WM_ACTIVATE if wp & 0xffff == 0 => {
            finish(None);
            0
        }
        // MA_ACTIVATE for the menu, MA_NOACTIVATE for its list.
        WM_MOUSEACTIVATE => {
            if is_menu {
                2
            } else {
                3
            }
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Width, height and item rectangles of a list. A list taller than `max_h`
/// (the language list has 26 entries, a small screen or a large scale does
/// not hold them) goes in columns side by side, filled one after the other.
unsafe fn measure_items(items: &[Item], min_w: i32, max_h: i32) -> (i32, i32, Vec<RECT>) {
    let mut widest = 0;
    theme::with_dc(null_mut(), |sdc| {
        theme::cached(|f| {
            for it in items {
                let (label, hint) = it.label.split_once('\t').unwrap_or((&it.label, ""));
                let mut tw = theme::measure(sdc, label, f.body, None).0;
                if !hint.is_empty() {
                    tw += theme::measure(sdc, hint, f.small, None).0 + theme::s(28);
                }
                if !it.sub.is_empty() {
                    tw += theme::s(20);
                }
                widest = widest.max(tw);
            }
        });
    });
    let width = (widest + theme::s(34) + theme::s(14)).max(min_w);
    let heights: Vec<i32> = items
        .iter()
        .map(|it| if it.sep { theme::s(9) } else { theme::s(32) })
        .collect();
    let stacked = rawfscore::i18n_layout::stack_columns(&heights, max_h.max(theme::s(76)), theme::s(6));
    let rects = heights
        .iter()
        .zip(&stacked.cells)
        .map(|(h, (col, top))| RECT {
            left: col * width,
            top: *top,
            right: (col + 1) * width,
            bottom: top + h,
        })
        .collect();
    (stacked.columns * width, stacked.height, rects)
}

/// A hidden rounded popup of the menu class.
unsafe fn create_popup(ex: u32, owner: HWND, x: i32, y: i32, width: i32, height: i32) -> HWND {
    let win = CreateWindowExW(
        theme::ex_style(ex),
        w("RawFSManagerMenu").as_ptr(),
        std::ptr::null(),
        WS_POPUP,
        x,
        y,
        width,
        height,
        owner,
        null_mut(),
        GetModuleHandleW(std::ptr::null()),
        null_mut(),
    );
    if !win.is_null() {
        let rgn = CreateRoundRectRgn(0, 0, width + 1, height + 1, theme::s(16), theme::s(16));
        SetWindowRgn(win, rgn, 1);
    }
    win
}

/// Shows the menu with its top left corner at the screen point (x, y), at
/// least `min_w` pixels wide. The menu is kept inside the work area of the
/// monitor it opens on.
pub fn pick(items: Vec<Item>, x: i32, y: i32, min_w: i32) -> Option<usize> {
    pick_hot(items, x, y, min_w, None)
}

/// A menu opened by a click inside the main window, whose items may open
/// lists: it stays inside the window, as long as it fits there.
pub fn pick_context_nested(
    items: Vec<Item>,
    x: i32,
    y: i32,
    min_w: i32,
) -> Option<(usize, Option<usize>)> {
    local(|u| &u.in_window, |v| v.set(true));
    let result = pick_nested(items, x, y, min_w);
    local(|u| &u.in_window, |v| v.set(false));
    result
}

/// `pick` with an item already marked (the one to come back to).
pub fn pick_hot(items: Vec<Item>, x: i32, y: i32, min_w: i32, hot: Option<usize>) -> Option<usize> {
    show(items, x, y, min_w, hot).map(|(i, _)| i)
}

/// `pick` for a menu whose items may open lists: the item and, when it has a
/// list, the one chosen in it.
pub fn pick_nested(items: Vec<Item>, x: i32, y: i32, min_w: i32) -> Option<(usize, Option<usize>)> {
    show(items, x, y, min_w, None)
}

fn show(
    items: Vec<Item>,
    x: i32,
    y: i32,
    min_w: i32,
    hot: Option<usize>,
) -> Option<(usize, Option<usize>)> {
    if items.is_empty() {
        return None;
    }
    unsafe {
        shell::ensure_class("RawFSManagerMenu", Some(proc));
        let mut mi: MONITORINFO = core::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let mon = MonitorFromPoint(POINT { x, y }, 1 /* MONITOR_DEFAULTTONEAREST */);
        GetMonitorInfoW(mon, &mut mi);
        let mut wa = mi.rcWork;
        let (width, height, rects) = measure_items(&items, min_w, wa.bottom - wa.top);
        if local(|u| &u.in_window, |v| v.get()) {
            let area = crate::util::client_screen_rect(main_hwnd());
            // The part of the window that is on screen, on each axis where
            // the menu fits in it.
            let left = area.left.max(wa.left);
            let right = area.right.min(wa.right);
            let top = area.top.max(wa.top);
            let bottom = area.bottom.min(wa.bottom);
            if right - left >= width {
                (wa.left, wa.right) = (left, right);
            }
            if bottom - top >= height {
                (wa.top, wa.bottom) = (top, bottom);
            }
        }
        let px = rawfscore::i18n_layout::popup_left(x, width, wa.left, wa.right, theme::rtl());
        // Opens upward when it does not fit below the pointer.
        let py = if y + height <= wa.bottom {
            y
        } else {
            y - height
        };
        let py = py.min(wa.bottom - height).max(wa.top);
        let owner = appwin::dialog_owner();
        // WS_EX_TOOLWINDOW | WS_EX_TOPMOST
        let win = create_popup(0x88, owner, px, py, width, height);
        if win.is_null() {
            return None;
        }
        let held = GetKeyState(VK_LBUTTON as i32) < 0 || GetKeyState(VK_RBUTTON as i32) < 0;
        local(|u| &u.st, |st| {
            *st.borrow_mut() = St {
                items,
                rects,
                hot,
                tip_on: None,
                result: None,
                child: None,
                done: false,
                hwnd: win as isize,
                held,
            }
        });
        ShowWindow(win, SW_SHOWNA);
        run(win)
    }
}

/// Captures the mouse for the menu `win` (whose state is in ST) and runs it
/// until it answers.
fn run(win: HWND) -> Option<(usize, Option<usize>)> {
    unsafe {
        SetCapture(win);
        let mut msg: MSG = core::mem::zeroed();
        while !local(|u| &u.st, |st| st.borrow().done) && IsWindow(win) != 0 {
            let got = GetMessageW(&mut msg, null_mut(), 0, 0);
            if got <= 0 {
                if got == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        ReleaseCapture();
        close_child();
        let result = local(|u| &u.st, |st| st.borrow().result);
        DestroyWindow(win);
        result
    }
}
