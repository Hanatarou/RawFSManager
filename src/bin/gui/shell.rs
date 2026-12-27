//! Shell pieces: the folder picker, files dropped from Explorer
//! and the off-screen paint used by the header and start page.
use crate::util::rect_at;
use crate::appwin;
use crate::com::method;
use crate::dropin::MAX_ENTRIES;
use crate::theme::{self, Gfx, Pal};
use crate::util::{w, POPUP_CAPTION};
use core::ffi::c_void;
use core::ptr::null_mut;
use std::cell::Cell;
use windows_sys::Win32::Graphics::Gdi::RedrawWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, MoveWindow};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::SetScrollInfo;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, SetFocus, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT};

const CLSID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xDC1C5A9C_E88A_4DDE_A5A1_60F82A20AEF7);
const IID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xD57C7288_D4AD_4768_BE02_9D969532D960);

/// Asks for `WM_MOUSELEAVE` once per stay of the pointer over `hwnd`;
/// `tracking` is cleared by the window when that message arrives.
pub fn track_leave(hwnd: HWND, tracking: &Cell<bool>) {
    if !tracking.get() {
        let mut t = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: 2, // TME_LEAVE
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        // SAFETY: `t` is a complete structure of the size it says.
        unsafe { TrackMouseEvent(&mut t) };
        tracking.set(true);
    }
}

/// `WM_ERASEBKGND` and `WM_PAINT` of a window that paints all of itself.
pub fn painted(msg: u32, paint: impl FnOnce()) -> LRESULT {
    if msg == WM_PAINT {
        paint();
        return 0;
    }
    1
}

/// The state a window keeps behind its user data, once it has been put there.
///
/// # Safety
/// The user data of `hwnd` is null or points to a `RefCell<T>` that outlives
/// the use of the result.
pub unsafe fn window_state<'a, T>(hwnd: HWND) -> Option<&'a std::cell::RefCell<T>> {
    // SAFETY: what the caller guarantees.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const std::cell::RefCell<T>).as_ref() }
}

/// What every dialog painted by hand does with the messages it does not treat
/// itself: paints without erasing, asks to close and follows the pointer
/// (`hover` says whether what is under it changed, so that a repaint is due).
///
/// # Safety
/// Called from the window procedure of `hwnd` with its arguments.
pub unsafe fn page_proc(
    (hwnd, msg, wp, lp): (HWND, u32, WPARAM, LPARAM),
    paint: impl FnOnce(),
    close: impl FnOnce(),
    hover: impl FnOnce(i32, i32) -> bool,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint();
            0
        }
        WM_CLOSE => {
            close();
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = crate::util::xy(lp);
            if hover(x, y) {
                InvalidateRect(hwnd, null_mut(), 0);
            }
            // The whole of a text that was drawn cut.
            theme::tips_hover(hwnd, x, y);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// The window procedure of a modal card: what `page_proc` does, plus the keys
/// (`key` gets the virtual key) and a click on a button (`item_at` says which
/// one is under the point, `press` answers with it).
///
/// # Safety
/// Called from the window procedure of `hwnd` with its arguments.
pub unsafe fn modal_proc(
    (hwnd, msg, wp, lp): (HWND, u32, WPARAM, LPARAM),
    paint: impl FnOnce(),
    close: impl FnOnce(),
    item_at: impl Fn(LPARAM) -> Option<usize>,
    hot: impl FnOnce(Option<usize>) -> bool,
    press: impl FnOnce(usize),
    key: impl FnOnce(u16),
) -> LRESULT {
    match msg {
        WM_KEYDOWN => {
            theme::note_input(msg, wp);
            key(wp as u16);
            InvalidateRect(hwnd, null_mut(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            theme::note_input(msg, wp);
            if let Some(i) = item_at(lp) {
                press(i);
                InvalidateRect(hwnd, null_mut(), 0);
            }
            0
        }
        _ => page_proc((hwnd, msg, wp, lp), paint, close, |_, _| hot(item_at(lp))),
    }
}

/// The new offset of a scrolled card after `WM_VSCROLL` or `WM_MOUSEWHEEL`
/// (`cur` is the old one; `line`, `page` and `notch` are pixels), with the
/// repaint asked for. The paint clamps it to the content.
pub fn card_scroll(hwnd: HWND, msg: u32, wp: WPARAM, cur: i32, line: i32, page: i32, notch: i32) -> i32 {
    let next = if msg == WM_VSCROLL {
        vscroll_target(hwnd, wp, Some(cur), line, Some(page))
    } else {
        (cur - crate::util::wheel_pixels(wp, notch)).max(0)
    };
    // SAFETY: repaint request for the caller's own window.
    unsafe { InvalidateRect(hwnd, null_mut(), 0) };
    next
}

/// Runs `draw` with everything outside `clip` cut off.
///
/// # Safety
/// `dc` is a device context that can be drawn on.
pub unsafe fn clipped(dc: HDC, clip: &RECT, draw: impl FnOnce()) {
    let save = SaveDC(dc);
    IntersectClipRect(dc, clip.left, clip.top, clip.right, clip.bottom);
    draw();
    RestoreDC(dc, save);
}

/// The COM apartment of this thread for as long as the value lives.
pub struct Apartment(bool);

impl Apartment {
    pub fn enter() -> Apartment {
        // SAFETY: no reserved value; 2 = COINIT_APARTMENTTHREADED.
        Apartment(unsafe { CoInitializeEx(core::ptr::null(), 2) } >= 0)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: pairs the successful call on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

type Release = unsafe extern "system" fn(*mut c_void) -> u32;
type Show = unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT;
type SetOptions = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
type GetOptions = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
type SetTitle = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
type GetResult = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type GetDisplayName = unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> HRESULT;

/// The Explorer-style dialog in folder mode (address bar, quick access,
/// pasting a path); `None` when cancelled or not a folder of the file system.
pub fn pick_folder(title: &str) -> Option<String> {
    unsafe {
        // COINIT_APARTMENTTHREADED, required by the dialog.
        let _apartment = Apartment::enter();
        let mut dialog: *mut c_void = null_mut();
        let created = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_FILE_OPEN_DIALOG,
            &mut dialog,
        );
        if created < 0 || dialog.is_null() {
            return None;
        }
        let path = show_folder_dialog(dialog, title);
        method::<Release>(dialog, 2)(dialog);
        path
    }
}

/// # Safety
/// `dialog` is a live IFileOpenDialog.
unsafe fn show_folder_dialog(dialog: *mut c_void, title: &str) -> Option<String> {
    // The slots below follow IFileDialog: Show 3, SetOptions 9,
    // GetOptions 10, SetTitle 17, GetResult 20.
    let mut options = 0u32;
    method::<GetOptions>(dialog, 10)(dialog, &mut options);
    // FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR
    method::<SetOptions>(dialog, 9)(dialog, options | 0x20 | 0x40 | 0x8);
    let t = w(title);
    method::<SetTitle>(dialog, 17)(dialog, t.as_ptr());
    if theme::with_native_caption(|| method::<Show>(dialog, 3)(dialog, appwin::main_hwnd())) < 0 {
        return None;
    }
    let mut item: *mut c_void = null_mut();
    if method::<GetResult>(dialog, 20)(dialog, &mut item) < 0 || item.is_null() {
        return None;
    }
    // IShellItem::GetDisplayName (slot 5) with SIGDN_FILESYSPATH.
    let mut text: *mut u16 = null_mut();
    let ok = method::<GetDisplayName>(item, 5)(item, 0x8005_8000_u32 as i32, &mut text) >= 0;
    method::<Release>(item, 2)(item);
    if !ok || text.is_null() {
        return None;
    }
    let mut len = 0;
    // The longest path Windows has; the scan never runs on past it.
    while len < 32_768 && *text.add(len) != 0 {
        len += 1;
    }
    let path = String::from_utf16_lossy(core::slice::from_raw_parts(text, len));
    CoTaskMemFree(text.cast_const().cast());
    (!path.is_empty()).then_some(path)
}

/// The window takes `WM_DROPFILES`, the shell's own way of dropping files.
pub fn accept_files(hwnd: HWND) {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragAcceptFiles(hwnd: HWND, accept: i32);
    }
    // SAFETY: a window of this thread.
    unsafe { DragAcceptFiles(hwnd, 1) };
}

/// Where on the screen the drop of a WM_DROPFILES message to `window` was
/// let go (the shell gives the point relative to that window). Call before
/// `dropped_files`.
pub fn drop_point(wparam: usize, window: HWND) -> (i32, i32) {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragQueryPoint(drop: HDROP, point: *mut windows_sys::Win32::Foundation::POINT) -> i32;
    }
    let mut at = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    // SAFETY: the drop of a WM_DROPFILES not yet finished and a window of
    // this thread.
    unsafe {
        DragQueryPoint(wparam as HDROP, &mut at);
        ClientToScreen(window, &mut at);
    }
    (at.x, at.y)
}

/// The paths a file drop holds, up to `MAX_ENTRIES`.
pub fn hdrop_paths(drop: HDROP) -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: a live drop handle of the caller; the buffers hold the lengths asked for.
    unsafe {
        let n = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
        for i in 0..n.min(MAX_ENTRIES as u32) {
            let len = DragQueryFileW(drop, i, null_mut(), 0) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32);
            out.push(String::from_utf16_lossy(&buf[..len]));
        }
    }
    out
}

/// The paths of a WM_DROPFILES message.
pub fn dropped_files(wparam: usize) -> Vec<String> {
    let drop = wparam as HDROP;
    let out = hdrop_paths(drop);
    // SAFETY: the drop of the message, finished once.
    unsafe { DragFinish(drop) };
    out
}

/// Draws the dialog and its controls again, now.
pub fn redraw_all(hwnd: HWND) {
    // RDW_INVALIDATE | RDW_ALLCHILDREN.
    // SAFETY: a window of the caller; no region and no rectangle.
    unsafe { RedrawWindow(hwnd, std::ptr::null(), null_mut(), 0x81) };
}

/// What every dialog loop does first with a message: the ring of a focused
/// button follows the last input.
pub fn follow_input(hwnd: HWND, msg: &MSG) {
    if theme::note_input(msg.message, msg.wParam) {
        redraw_all(hwnd);
    }
}

/// Places `edit` inside the painted box `b`, `top` pixels (unscaled) below its
/// upper edge.
pub fn place_in_box(edit: HWND, b: RECT, top: i32) {
    // SAFETY: an edit control of the caller's dialog.
    unsafe {
        MoveWindow(
            edit,
            b.left + theme::s(10),
            b.top + theme::s(top),
            b.right - b.left - theme::s(20),
            theme::s(20),
            1,
        );
    }
}

/// Registers a window class (arrow cursor) with the class `style`.
fn register(name: &str, proc: WNDPROC, style: u32) {
    unsafe {
        let cls = w(name);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style,
            lpfnWndProc: proc,
            hInstance: GetModuleHandleW(std::ptr::null()),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: cls.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

/// Registers the class of a popup window (the second call finds it there).
pub fn ensure_class(name: &str, proc: WNDPROC) {
    register(name, proc, 0);
}

/// Registers one of the hand-painted child classes.
pub fn register_class(name: &str, proc: WNDPROC) {
    register(name, proc, CS_HREDRAW | CS_VREDRAW);
}

/// A visible, clipped child of `parent` of a registered class, with the
/// extended style `ex` and the window styles `style` besides.
pub fn create_child_with(class: &str, parent: HWND, id: i32, ex: u32, style: u32) -> HWND {
    unsafe {
        let cls = w(class);
        CreateWindowExW(
            ex,
            cls.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | style,
            0,
            0,
            10,
            10,
            parent,
            id as HMENU,
            GetModuleHandleW(std::ptr::null()),
            null_mut(),
        )
    }
}

/// Gives the vertical bar of `hwnd` the size of the content (`total`), of
/// the view (`view`) and the position (`pos`), all in pixels; the bar is
/// hidden when the content fits.
pub fn set_vscroll(hwnd: HWND, total: i32, view: i32, pos: i32) {
    // SIF_RANGE | SIF_PAGE | SIF_POS | SIF_DISABLENOSCROLL
    set_bar(hwnd, SB_VERT, 0x17, total.max(1), view, pos);
}

/// The sideways bar: not shown while the content fits.
pub fn set_hscroll(hwnd: HWND, total: i32, view: i32, pos: i32) {
    // SIF_RANGE | SIF_PAGE | SIF_POS; an empty range hides the bar.
    set_bar(hwnd, SB_HORZ, 0x7, if total > view { total } else { 0 }, view, pos);
}

fn set_bar(hwnd: HWND, bar: i32, mask: u32, max: i32, view: i32, pos: i32) {
    // SAFETY: a SCROLLINFO of the right size, for a window of this thread.
    unsafe {
        let mut si: SCROLLINFO = core::mem::zeroed();
        si.cbSize = size_of::<SCROLLINFO>() as u32;
        si.fMask = mask;
        si.nMin = 0;
        si.nMax = max;
        si.nPage = view.max(0) as u32;
        si.nPos = pos;
        SetScrollInfo(hwnd, bar, &si, 1);
    }
}

/// Where the focus goes among `n` painted buttons from `from` on the key
/// `vk` (Tab, or an arrow): Shift+Tab, Left and Up go back.
pub fn step_focus(vk: u16, from: usize, n: usize) -> usize {
    step_focus_skipping(vk, from, n, |_| true)
}

/// A `WM_COMMAND` of a painted form that says a field took or lost the focus
/// repaints it (the outline of the box follows); true when it took it.
pub fn field_focus_moved(hwnd: HWND, wp: WPARAM) -> bool {
    let code = (wp >> 16) & 0xffff;
    if matches!(code, crate::util::EN_SETFOCUS | crate::util::EN_KILLFOCUS) {
        // SAFETY: the null rectangle asks for the whole window.
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    }
    code == crate::util::EN_SETFOCUS
}

/// [`step_focus`] passing over the stops that cannot take the focus.
pub fn step_focus_skipping(vk: u16, from: usize, n: usize, takes: impl Fn(usize) -> bool) -> usize {
    let back = if vk == 0x09 {
        // SAFETY: reads the state of Shift.
        unsafe { GetKeyState(i32::from(windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT)) < 0 }
    } else {
        matches!(vk, 0x25 | 0x26)
    };
    // nothing is laid out before the first paint
    if n == 0 {
        return from;
    }
    let step = if back { n - 1 } else { 1 };
    let mut next = from;
    for _ in 0..n {
        next = (next + step) % n;
        if takes(next) {
            break;
        }
    }
    next
}

// ---- the keyboard in the painted dialogs ------------------------------------
//
// Every dialog lists its stops in Tab order and keeps one of them in focus;
// these two say where Tab goes and which keys press the painted stop.

/// The stop that Tab (Shift+Tab: the one before) reaches from `now`, passing
/// over those that cannot take the focus.
pub fn next_stop<T: Copy + PartialEq>(vk: u16, stops: &[T], now: T, takes: impl Fn(T) -> bool) -> T {
    let at = stops.iter().position(|s| *s == now).unwrap_or(0);
    stops[step_focus_skipping(vk, at, stops.len(), |i| takes(stops[i]))]
}

/// Enter and Space press the painted control that has the focus.
pub fn presses(vk: u16) -> bool {
    matches!(vk, windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN | windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SPACE)
}

/// The scroll offset that a `WM_VSCROLL` message (`wp`) asks for, kept inside
/// the range of the bar of `hwnd`: a line is `line` pixels, a page is `page`
/// (the visible height when `None`), and the offset it starts from is `cur`
/// (the position of the bar when `None`).
pub fn vscroll_target(hwnd: HWND, wp: usize, cur: Option<i32>, line: i32, page: Option<i32>) -> i32 {
    let mut si: SCROLLINFO = unsafe { core::mem::zeroed() };
    si.cbSize = size_of::<SCROLLINFO>() as u32;
    si.fMask = 0x1F;
    // SAFETY: `si` is a SCROLLINFO of the right size, for the vertical bar of `hwnd`.
    unsafe { GetScrollInfo(hwnd, 1, &mut si) };
    let cur = cur.unwrap_or(si.nPos);
    let page = page.unwrap_or(si.nPage as i32);
    let next = match (wp & 0xffff) as i32 {
        SB_LINEUP => cur - line,
        SB_LINEDOWN => cur + line,
        SB_PAGEUP => cur - page,
        SB_PAGEDOWN => cur + page,
        4 | 5 => si.nTrackPos, // the thumb
        SB_TOP => 0,
        SB_BOTTOM => si.nMax,
        _ => cur,
    };
    next.clamp(0, (si.nMax - si.nPage as i32).max(0))
}

/// A hidden popup with a caption (icon, title, close button) of a registered
/// class, `width` by `height` pixels, owned by `owner`; `style` adds window
/// styles (`WS_CLIPCHILDREN` when the paint must not cover child controls).
pub fn create_popup(class: &str, title: &str, style: u32, width: i32, height: i32, owner: HWND) -> HWND {
    unsafe {
        CreateWindowExW(
            0,
            w(class).as_ptr(),
            w(title).as_ptr(),
            POPUP_CAPTION | style,
            0,
            0,
            width,
            height,
            owner,
            null_mut(),
            GetModuleHandleW(std::ptr::null()),
            null_mut(),
        )
    }
}

/// Creates a child window of a registered class (mirrored with the layout).
pub fn create_child(class: &str, parent: HWND, id: i32) -> HWND {
    create_child_with(class, parent, id, theme::ex_style(0), 0)
}

/// Sizes a skinned popup to the client `wd` x `ht` (scaled pixels) and puts
/// it in the middle of its owner (or of the screen), inside the work area.
pub unsafe fn place_centered(hwnd: HWND, owner: HWND, wd: i32, ht: i32) {
    unsafe {
        let mut outer = RECT::default();
        let mut inner = RECT::default();
        GetWindowRect(hwnd, &mut outer);
        GetClientRect(hwnd, &mut inner);
        let (fw, fh) = (
            outer.right - outer.left - inner.right,
            outer.bottom - outer.top - inner.bottom,
        );
        let mut mi: MONITORINFO = core::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let base = if owner.is_null() { hwnd } else { owner };
        GetMonitorInfoW(MonitorFromWindow(base, 2 /* NEAREST */), &mut mi);
        let a = mi.rcWork;
        let mut or = a;
        if !owner.is_null() && IsIconic(owner) == 0 {
            GetWindowRect(owner, &mut or);
        }
        let (tw, tht) = (wd + fw, (ht + fh).min(a.bottom - a.top));
        let x = (or.left + (or.right - or.left - tw) / 2).min(a.right - tw).max(a.left);
        let y = (or.top + (or.bottom - or.top - tht) / 2).min(a.bottom - tht).max(a.top);
        SetWindowPos(hwnd, null_mut(), x, y, tw, tht, SWP_NOZORDER);
        theme::skin(hwnd);
        theme::caption_icon(hwnd);
    }
}

/// A window that reads its state through `GWLP_USERDATA`. Dropping this
/// clears the pointer and destroys the window, and it cannot outlive the
/// state it borrows.
pub struct Bound<'a> {
    hwnd: HWND,
    state: std::marker::PhantomData<&'a ()>,
}

/// Hands `state` to the window procedure of `hwnd`.
pub fn bind<T>(hwnd: HWND, state: &std::cell::RefCell<T>) -> Bound<'_> {
    // SAFETY: the pointer stays valid as long as the guard, which borrows
    // the state and clears the pointer before it lets go.
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::from_ref(state) as isize) };
    Bound { hwnd, state: std::marker::PhantomData }
}

impl Drop for Bound<'_> {
    fn drop(&mut self) {
        // SAFETY: both calls only take the handle; a window already gone
        // makes them fail without effect.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DestroyWindow(self.hwnd);
        }
    }
}

/// The start of a modal dialog that reads its state through the window: a
/// popup of `class` (registered on first use) owned by `owner`, bound to
/// `state`. The guard destroys the window when it is dropped. `None` when no
/// window could be made.
pub fn open_popup<'a, T>(
    (class, proc): (&str, WNDPROC),
    title: &str,
    style: u32,
    (width, height): (i32, i32),
    owner: HWND,
    state: &'a std::cell::RefCell<T>,
) -> Option<(HWND, Bound<'a>)> {
    ensure_class(class, proc);
    let hwnd = create_popup(class, title, style, width, height, owner);
    (!hwnd.is_null()).then(|| (hwnd, bind(hwnd, state)))
}

/// A modal card sized to what it shows: [`open_popup`], then the client
/// height that `height` works out (it may measure text on the window), in the
/// middle of the owner. `width` is in scaled pixels.
pub fn open_card<'a, T>(
    class: (&str, WNDPROC),
    title: &str,
    style: u32,
    width: i32,
    owner: HWND,
    state: &'a std::cell::RefCell<T>,
    height: impl FnOnce(HWND) -> i32,
) -> Option<(HWND, Bound<'a>)> {
    let (hwnd, window) = open_popup(class, title, style, (width, theme::s(300)), owner, state)?;
    let height = height(hwnd);
    // SAFETY: the window just made and its owner.
    unsafe { place_centered(hwnd, owner, width, height) };
    Some((hwnd, window))
}

/// What a card of choices keeps of its painted items.
#[derive(Default)]
pub struct Picks {
    pub rects: Vec<RECT>,
    pub focus: usize,
    pub hot: Option<usize>,
}

/// The window procedure of a card whose items are chosen with the mouse or
/// the keyboard: `press` activates one, `cancel` closes the card (Esc, the
/// close button).
///
/// # Safety
/// Called from the window procedure of `hwnd` with its arguments.
pub unsafe fn choice_proc<T>(
    args: (HWND, u32, WPARAM, LPARAM),
    state: &std::cell::RefCell<T>,
    picks: impl Fn(&mut T) -> &mut Picks,
    paint: impl FnOnce(),
    cancel: impl Fn(),
    press: impl Fn(usize),
) -> LRESULT {
    let item_at = |lp: LPARAM| rect_at(&picks(&mut state.borrow_mut()).rects, lp);
    let press = |i: usize| {
        picks(&mut state.borrow_mut()).focus = i;
        press(i);
    };
    // SAFETY: the arguments of the caller's window procedure.
    unsafe {
        modal_proc(
            args,
            paint,
            &cancel,
            item_at,
            |h| {
                let mut st = state.borrow_mut();
                let p = picks(&mut st);
                std::mem::replace(&mut p.hot, h) != h
            },
            press,
            |vk| match vk {
                windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE => cancel(),
                // Enter or Space
                _ if presses(vk) => {
                    let f = picks(&mut state.borrow_mut()).focus;
                    press(f);
                }
                // Tab and the arrows; Shift+Tab, Left and Up go back.
                0x09 | 0x25..=0x28 => {
                    let mut st = state.borrow_mut();
                    let p = picks(&mut st);
                    p.focus = step_focus(vk, p.focus, p.rects.len());
                }
                _ => {}
            },
        )
    }
}

/// Shows `hwnd` as a modal popup of `owner` and pumps messages while `running`
/// says so (and the window is there). `handled` sees each message first and
/// answers true for one it consumed. The owner is enabled again at the end.
pub unsafe fn run_modal(
    hwnd: HWND,
    owner: HWND,
    focus: HWND,
    running: impl Fn() -> bool,
    mut handled: impl FnMut(&MSG) -> bool,
) {
    unsafe {
        let was_disabled = !owner.is_null() && EnableWindow(owner, 0) != 0;
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(focus);
        let mut msg: MSG = core::mem::zeroed();
        while running() && IsWindow(hwnd) != 0 {
            let got = GetMessageW(&mut msg, null_mut(), 0, 0);
            if got <= 0 {
                if got == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            if handled(&msg) {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !owner.is_null() && !was_disabled {
            EnableWindow(owner, 1);
            SetForegroundWindow(owner);
        }
    }
}

/// A borderless EDIT child (the box around it is painted by the parent),
/// in the message font; the caller places it. `extra` adds styles
/// (ES_PASSWORD, say).
pub unsafe fn create_edit(parent: HWND, id: i32, text: &str, extra: u32) -> HWND {
    unsafe {
        // The layout of the language (mirrored in a right-to-left one); the
        // text keeps its own reading order, as it holds paths and names.
        let h = CreateWindowExW(
            theme::ex_style(0),
            w("EDIT").as_ptr(),
            w(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32 | extra,
            0,
            0,
            10,
            10,
            parent,
            id as HMENU,
            GetModuleHandleW(std::ptr::null()),
            null_mut(),
        );
        SendMessageW(h, WM_SETFONT, theme::system_message_font() as usize, 1);
        h
    }
}

/// Gives the keyboard to the field `edit` of a painted dialog, its text
/// selected, so that typing replaces it.
pub fn focus_field(edit: HWND) {
    // SAFETY: focus and selection of a control; a null handle does nothing.
    unsafe {
        SetFocus(edit);
        SendMessageW(edit, crate::util::EM_SETSEL, 0, -1);
    }
}

/// The answer to WM_CTLCOLOREDIT / WM_CTLCOLORSTATIC of a painted dialog:
/// `ink` text on the card color.
pub unsafe fn control_colors(dc: HDC, pal: &Pal, ink: u32) -> isize {
    unsafe {
        SetTextColor(dc, theme::rgb(ink));
        SetBkColor(dc, theme::rgb(pal.card));
        theme::brush(pal.card) as isize
    }
}

/// The colors of the plain fields and labels of a painted window.
pub unsafe fn plain_control_colors(wp: WPARAM) -> LRESULT {
    let pal = Pal::get();
    unsafe { control_colors(wp as HDC, &pal, pal.ink) as LRESULT }
}

/// WM_PAINT of a page-colored window: the page, the painter and the fonts
/// of the theme are handed to `draw`.
pub fn paint_page(hwnd: HWND, draw: impl FnOnce(HDC, Gfx, Pal, std::rc::Rc<theme::Fonts>, RECT)) {
    paint_buffered(hwnd, |dc, rc| {
        let pal = Pal::get();
        let f = theme::shared();
        let g = Gfx::new(dc);
        theme::page(dc, &g, &rc, &pal);
        draw(dc, g, pal, f, rc);
    });
}

/// WM_PAINT through a bitmap (no flicker), cleared with the page color.
pub fn paint_buffered(hwnd: HWND, draw: impl FnOnce(HDC, RECT)) {
    unsafe {
        let mut ps: PAINTSTRUCT = core::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, rc.right.max(1), rc.bottom.max(1));
        let old = SelectObject(dc, bmp);
        // The same layout as the window: a mirrored window is painted
        // mirrored and copied back without a flip.
        theme::match_layout(dc, hdc);
        theme::fill(dc, &rc, Pal::get().bg);
        SetBkMode(dc, 1);
        theme::tips_begin();
        draw(dc, rc);
        theme::tips_end(hwnd);
        BitBlt(hdc, 0, 0, rc.right, rc.bottom, dc, 0, 0, SRCCOPY);
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        EndPaint(hwnd, &ps);
    }
}

/// A child of `parent` with the registered class `class`, visible, clipped
/// and with a vertical scroll bar: what a page, the log and the preview are.
pub fn create_scroll_child(class: &str, parent: HWND, id: i32) -> HWND {
    create_child_with(class, parent, id, 0, WS_VSCROLL)
}
