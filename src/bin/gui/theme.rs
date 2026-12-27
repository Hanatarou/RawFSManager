//! The look of the program in one place: the colors, the fonts and a few
//! anti-aliased shapes (rounded cards, pills, buttons). The numbers come
//! from the approved design (Segoe UI, 10 px cards, 6 px buttons, pills
//! with a tinted background). Shapes go through gdiplus.dll (found by name
//! at run time: no import, no DLL beside the exe) and text through plain
//! GDI so ClearType keeps working.
//!
//! In Windows high contrast mode every color comes from the system palette,
//! and a status stays readable because it is also a shape and a word, never
//! only a tint.
use rawfscore::sync_util::unpoisoned;
use crate::draw::{self, Shape};
use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicI8, AtomicU8, AtomicUsize, Ordering::Relaxed};
use windows_sys::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::Controls::SetWindowTheme;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::util::w;

#[path = "theme_tips.rs"]
mod tips;
#[path = "theme_gfx.rs"]
mod gfx;
#[path = "theme_buttons.rs"]
mod buttons;
#[path = "theme_native.rs"]
mod native;
pub use tips::*;
pub use gfx::*;
pub use buttons::*;
pub use native::*;

// ---------------------------------------------------------------------------------------------------------------
// The palette of one paint, as 0xRRGGBB
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Pal {
    pub hc: bool,
    pub bg: u32,
    pub card: u32,
    pub head: u32,
    pub head_line: u32,
    pub line: u32,
    pub div: u32,
    pub ink: u32,
    pub dim: u32,
    pub accent: u32,
    pub accent_tint: u32,
    pub sel: u32,
    pub btn_line: u32,
    pub rail_line: u32,
    pub primary_bg: u32,
    pub primary_fg: u32,
    pub primary_hot: u32,
    pub btn_hot: u32,
    pub btn_off: u32,
    pub btn_off_line: u32,
}

fn sys(i: i32) -> u32 {
    // SAFETY: a plain query of a system color; no pointer is passed.
    let c = unsafe { GetSysColor(i) };
    ((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff)
}

/// HIGHCONTRASTW by hand (it lives in a feature of its own that nothing else
/// here needs).
#[repr(C)]
struct HighContrast {
    size: u32,
    flags: u32,
    scheme: *mut u16,
}

/// SPI_GETHIGHCONTRAST (0x0042) and HCF_HIGHCONTRASTON (1).
fn read_high_contrast() -> bool {
    let mut hc = HighContrast {
        size: size_of::<HighContrast>() as u32,
        flags: 0,
        scheme: null_mut(),
    };
    // SAFETY: `hc` is a local that lives through the call; its size is passed as the call asks.
    unsafe {
        SystemParametersInfoW(0x0042, hc.size, &mut hc as *mut _ as *mut c_void, 0) != 0
            && hc.flags & 1 != 0
    }
}

/// How the windows look at present.
struct Look {
    /// High contrast as last read: -1 not read yet, 0 off, 1 on. `Pal::get` runs
    /// for every control and every paint, so the system call is made once and
    /// again only when Windows reports a settings change (`refresh_contrast`).
    high_contrast: AtomicI8,
    /// 0 follows the Windows app mode, 1 light, 2 dark.
    mode: AtomicU8,
    /// What the choice resolves to now; read at every paint, so it is one
    /// atomic load.
    dark: AtomicBool,
    /// The interface reads right to left.
    right_to_left: AtomicBool,
}

static LOOK: Look = Look {
    high_contrast: AtomicI8::new(-1),
    mode: AtomicU8::new(0),
    dark: AtomicBool::new(false),
    right_to_left: AtomicBool::new(false),
};

fn high_contrast() -> bool {
    match LOOK.high_contrast.load(Relaxed) {
        -1 => {
            let now = read_high_contrast();
            LOOK.high_contrast.store(now as i8, Relaxed);
            now
        }
        v => v == 1,
    }
}

/// Reads the high-contrast setting again. True when it changed.
pub fn refresh_contrast() -> bool {
    let now = read_high_contrast() as i8;
    LOOK.high_contrast.swap(now, Relaxed) != now
}

impl Pal {
    pub fn get() -> Pal {
        if high_contrast() {
            let (win, txt) = (sys(1 /* COLOR_WINDOW */), sys(COLOR_WINDOWTEXT));
            return Pal {
                hc: true,
                bg: win,
                card: win,
                head: win,
                head_line: txt,
                line: txt,
                div: txt,
                ink: txt,
                dim: txt,
                accent: sys(COLOR_HOTLIGHT),
                accent_tint: win,
                sel: sys(COLOR_HIGHLIGHT),
                btn_line: txt,
                rail_line: txt,
                primary_bg: sys(13),
                primary_fg: sys(COLOR_HIGHLIGHTTEXT),
                primary_hot: sys(13),
                btn_hot: win,
                btn_off: win,
                btn_off_line: txt,
            };
        }
        if dark() { Pal::night() } else { Pal::design() }
    }

    /// The colors of the approved design (Windows 11 light surfaces).
    pub fn design() -> Pal {
        Pal {
            hc: false,
            bg: 0xF3F3F3,
            card: 0xFFFFFF,
            head: 0xFAFAFA,
            head_line: 0xE6E6E6,
            line: 0xE0E0E0,
            div: 0xEFEFEF,
            ink: 0x1B1B1B,
            dim: 0x505050,
            accent: 0x005FB8,
            accent_tint: 0xE5F0FB,
            sel: 0xEAF3FC,
            btn_line: 0x8A8A8A,
            rail_line: 0xDADADA,
            primary_bg: 0x005FB8,
            primary_fg: 0xFFFFFF,
            primary_hot: 0x004E98,
            btn_hot: 0xF1F1F1,
            btn_off: 0xF3F3F3,
            btn_off_line: 0xD6D6D6,
        }
    }

    /// The same design in the dark variant (Windows 11 dark surfaces; the
    /// accent is the lighter blue of dark mode).
    pub fn night() -> Pal {
        Pal {
            hc: false,
            bg: 0x202020,
            card: 0x2B2B2B,
            head: 0x353535,
            head_line: 0x404040,
            line: 0x3A3A3A,
            div: 0x353535,
            ink: 0xF3F3F3,
            dim: 0xBDBDBD,
            accent: 0x60CDFF,
            accent_tint: 0x1D3347,
            sel: 0x383838,
            btn_line: 0x777777,
            rail_line: 0x333333,
            primary_bg: 0x60CDFF,
            primary_fg: 0x0A0A0A,
            primary_hot: 0x4DB5E8,
            btn_hot: 0x383838,
            btn_off: 0x262626,
            btn_off_line: 0x4A4A4A,
        }
    }

    /// Background and text color of a status pill.
    pub fn tone(&self, sh: Shape) -> (u32, u32) {
        if self.hc {
            return (self.card, self.ink);
        }
        if dark() {
            return match sh {
                Shape::Ok => (0x17382A, 0x7EE0A3),
                Shape::Warn => (0x40331A, 0xF5C26B),
                Shape::Err => (0x4A2326, 0xFF9DA2),
                Shape::Locked => (0x1D3347, 0x60CDFF),
                Shape::Busy | Shape::Info => (0x3A3A3A, 0xE2E2E2),
            };
        }
        match sh {
            Shape::Ok => (0xE3F4EA, draw::GREEN),
            Shape::Warn => (0xFFF1D6, draw::AMBER),
            Shape::Err => (0xFDE7E9, draw::RED),
            Shape::Locked => (0xE5F0FB, draw::BLUE),
            Shape::Busy | Shape::Info => (0xE8E8E8, 0x2B2B2B),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Light, dark, or follow Windows
// ---------------------------------------------------------------------------------------------------------------


pub fn mode() -> u8 {
    LOOK.mode.load(Relaxed)
}

/// Sets the choice and resolves it. True when the colors changed.
pub fn set_mode(m: u8) -> bool {
    LOOK.mode.store(m.min(2), Relaxed);
    refresh_dark()
}

/// Resolves the choice again (Windows may have changed its own mode). True
/// when the result changed.
pub fn refresh_dark() -> bool {
    let now = match mode() {
        1 => false,
        2 => true,
        _ => system_dark(),
    };
    LOOK.dark.swap(now, Relaxed) != now
}

pub fn dark() -> bool {
    LOOK.dark.load(Relaxed)
}

/// HKCU\...\Themes\Personalize\AppsUseLightTheme = 0 means apps are dark.
/// Missing = light.
fn system_dark() -> bool {
    let mut v = 1u32;
    let mut n = 4u32;
    let key = w("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let val = w("AppsUseLightTheme");
    // SAFETY: `v` and `n` are locals that live through the call, and the key and value names are
    // NUL-terminated.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut v as *mut u32).cast(),
            &mut n,
        )
    };
    r == 0 && v == 0
}

// ---------------------------------------------------------------------------------------------------------------
// DPI scale: every size below is in 96-dpi design pixels
// ---------------------------------------------------------------------------------------------------------------

/// The main window handle (set at creation): the DPI it lives on decides the
/// scale of every design pixel.
static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);

pub fn set_main(hwnd: HWND) {
    MAIN_HWND.store(hwnd as usize, Relaxed);
}

/// The DPI of the monitor the main window is on (96 when unknown).
pub fn dpi() -> i32 {
    let h = MAIN_HWND.load(Relaxed);
    if h != 0 {
        // SAFETY: a plain query; a handle that is gone returns 0, which is handled below.
        let dpi = unsafe { GetDpiForWindow(h as HWND) };
        return if dpi == 0 { 96 } else { dpi as i32 };
    }
    // No window yet: the system DPI.
    // SAFETY: the device context of the screen is taken, used and given back inside this block.
    unsafe {
        let dc = GetDC(null_mut());
        let dpi = GetDeviceCaps(dc, 88 /* LOGPIXELSY */);
        ReleaseDC(null_mut(), dc);
        if dpi == 0 { 96 } else { dpi }
    }
}

/// Scales one 96-dpi design pixel to the window's DPI.
pub fn s(v: i32) -> i32 {
    v * dpi() / 96
}

// ---------------------------------------------------------------------------------------------------------------
// Brushes, backgrounds, control colors
// ---------------------------------------------------------------------------------------------------------------

/// What this part of the window keeps, on its thread.
struct Local {
    brushes: core::cell::RefCell<Vec<(u32, isize)>>,
    /// The font plan of the language in use (faces to try, charset).
    plan: core::cell::Cell<rawfscore::i18n_text::FontPlan>,
    /// The face the plan resolved to on this machine (empty: not yet).
    face: core::cell::RefCell<String>,
    cache: core::cell::RefCell<Option<std::rc::Rc<Fonts>>>,
    /// The cut texts of the paint in progress: (where it was drawn, the whole
    /// text).
    tips_now: core::cell::RefCell<Option<Vec<(RECT, String)>>>,
    /// The cut texts of the last paint of each window.
    tips_map: core::cell::RefCell<std::collections::HashMap<isize, Vec<(RECT, String)>>>,
    tip_win: core::cell::Cell<isize>,
    tip_shown: core::cell::RefCell<String>,
    /// The window whose cut text is shown (0: a text asked for by name).
    tip_origin: core::cell::Cell<isize>,
    /// Where the tip window is now (x, y, width, height); all zero while hidden.
    tip_at: core::cell::Cell<(i32, i32, i32, i32)>,
}

thread_local! {
    static LOCAL: Local = Local {
        brushes: core::cell::RefCell::new(Vec::new()),
        plan: core::cell::Cell::new(rawfscore::i18n_text::FontPlan { faces: &["Segoe UI"], charset: 1 }),
        face: core::cell::RefCell::new(String::new()),
        cache: core::cell::RefCell::new(None),
        tips_now: core::cell::RefCell::new(None),
        tips_map: core::cell::RefCell::new(std::collections::HashMap::new()),
        tip_win: core::cell::Cell::new(0),
        tip_shown: core::cell::RefCell::new(String::new()),
        tip_origin: core::cell::Cell::new(0),
        tip_at: core::cell::Cell::new((0, 0, 0, 0)),
    };
}

/// Runs `f` on one of the values of `LOCAL`.
fn local<T, R>(pick: fn(&Local) -> &T, f: impl FnOnce(&T) -> R) -> R {
    LOCAL.with(|all| f(pick(all)))
}

/// A solid brush that lives as long as the program (a handful of colors at
/// most: two modes, a few surfaces).
pub fn brush(c: u32) -> HBRUSH {
    local(|u| &u.brushes, |b| {
        let mut b = b.borrow_mut();
        if let Some(&(_, h)) = b.iter().find(|(k, _)| *k == c) {
            return h as HBRUSH;
        }
        // SAFETY: a plain creation call; the brush is kept in the cache of this module.
        let h = unsafe { CreateSolidBrush(rgb(c)) };
        b.push((c, h as isize));
        h
    })
}

/// WM_ERASEBKGND of a window of this program: the page color.
pub fn erase(hwnd: HWND, wp: usize) -> isize {
    let mut rc = RECT::default();
    // SAFETY: `rc` is a local that lives through the call.
    unsafe { GetClientRect(hwnd, &mut rc) };
    fill(wp as HDC, &rc, Pal::get().bg);
    1
}

/// The page of a small window: the grey page with one white rounded card
/// over it, as the main window and the properties window are painted.
pub fn page(dc: HDC, g: &Gfx, rc: &RECT, pal: &Pal) {
    fill(dc, rc, pal.bg);
    let card = RECT {
        left: rc.left + s(8),
        top: rc.top + s(8),
        right: rc.right - s(8),
        bottom: rc.bottom - s(8),
    };
    g.round(&card, s(8), Some(pal.card), Some(pal.line));
}

/// Fills `r` with `c`.
pub fn fill(dc: HDC, r: &RECT, c: u32) {
    // SAFETY: `dc` is the caller's device context; a brush made here is freed here and a cached one stays in
    // the cache.
    unsafe {
        // The cached brush while the cache is small (the surfaces of the two
        // modes); a one-off color is made and freed.
        let cached = local(|u| &u.brushes, |b| b.borrow().len() < 48);
        if cached {
            FillRect(dc, r, brush(c));
        } else {
            let b = CreateSolidBrush(rgb(c));
            FillRect(dc, r, b);
            DeleteObject(b);
        }
    }
}

pub fn rgb(c: u32) -> COLORREF {
    ((c & 0xff) << 16) | (c & 0xff00) | (c >> 16)
}

// ---------------------------------------------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------------------------------------------

/// Puts the face name in `lf` (at most 31 characters and the end mark).
fn set_face(lf: &mut LOGFONTW, face: &str) {
    for (i, c) in face.encode_utf16().take(31).enumerate() {
        lf.lfFaceName[i] = c;
    }
}

pub fn make_font(px: i32, weight: i32, face: &str) -> HFONT {
    make_font_set(px, weight, face, DEFAULT_CHARSET)
}

fn make_font_set(px: i32, weight: i32, face: &str, charset: u8) -> HFONT {
    // SAFETY: `LOGFONTW` is plain data for which all zeros is a valid value.
    let mut lf: LOGFONTW = unsafe { core::mem::zeroed() };
    lf.lfHeight = -px;
    lf.lfWeight = weight;
    lf.lfCharSet = charset;
    lf.lfQuality = 5; // CLEARTYPE_QUALITY
    set_face(&mut lf, face);
    // SAFETY: `lf` is a local that lives through the call.
    unsafe { CreateFontIndirectW(&lf) }
}

// ---------------------------------------------------------------------------------------------------------------
// The language of the interface: direction and fonts (see rawfscore::i18n_layout for the mechanism)
// ---------------------------------------------------------------------------------------------------------------


/// Whether the interface is mirrored (a right-to-left language).
pub fn rtl() -> bool {
    LOOK.right_to_left.load(Relaxed)
}

/// Sets the language of the interface: the direction of every window made
/// from now on, and the fonts (call `reset_fonts` and lay the windows out
/// again when the language changes while they exist). Returns true when the
/// direction changed.
pub fn set_language(tag: &str) -> bool {
    let now = rawfscore::lang::is_rtl_tag(tag);
    let changed = LOOK.right_to_left.swap(now, Relaxed) != now;
    local(|u| &u.plan, |p| p.set(rawfscore::i18n_text::font_plan(tag)));
    local(|u| &u.face, |f| f.borrow_mut().clear());
    // The layout of the windows created from here on (top-level ones; the
    // children take their parent's): popups, tips, the common dialogs.
    // SAFETY: a plain call with a flag.
    unsafe {
        SetProcessDefaultLayout(if now {
            rawfscore::i18n_layout::LAYOUT_RTL
        } else {
            0
        });
    }
    changed
}

/// The extended style for a window of this program: `ex` with the layout of
/// the language.
pub fn ex_style(ex: u32) -> u32 {
    rawfscore::i18n_layout::ex_style(ex, rtl())
}

unsafe extern "system" fn set_child_layout(h: HWND, _: isize) -> i32 {
    set_window_layout(h);
    1
}

/// `SetWindowPos` flags that change nothing but make the window draw its
/// frame anew.
const NEW_FRAME: u32 =
    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;

fn set_window_layout(h: HWND) {
    // SAFETY: `h` is a window of the caller; a handle that is gone only makes the calls fail.
    unsafe {
        let cur = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let want = ex_style(cur);
        if want != cur {
            SetWindowLongW(h, GWL_EXSTYLE, want as i32);
            SetWindowPos(h, null_mut(), 0, 0, 0, 0, NEW_FRAME);
            InvalidateRect(h, std::ptr::null(), 1);
        }
    }
}

/// Gives a window that already exists, and every window inside it, the
/// layout of the language (for a language switched while the program runs).
pub fn apply_layout(top: HWND) {
    if top.is_null() {
        return;
    }
    set_window_layout(top);
    // SAFETY: `set_child_layout` is an `extern "system"` function of this module that takes no context.
    unsafe { EnumChildWindows(top, Some(set_child_layout), 0) };
}

/// The "next" angle mark (`›`), turned the other way in a mirrored
/// interface (breadcrumbs, folders that open).
pub fn next_mark() -> &'static str {
    if rtl() { "\u{2039}" } else { "\u{203A}" }
}

/// The icon of "back": the arrow that points against the reading direction.
pub fn back_icon() -> u16 {
    if rtl() { 0xE72A } else { 0xE72B }
}

/// The screen x a popup menu is anchored at for a control at `[left, right)`
/// of the screen: its start edge in the reading direction (a menu opens
/// from there, towards the reading direction).
pub fn anchor_start(left: i32, right: i32) -> i32 {
    if rtl() { right } else { left }
}

/// The screen x a popup menu `width` wide is anchored at to line its far
/// edge up with the far edge of a control at `[left, right)`.
pub fn anchor_end(left: i32, right: i32, width: i32) -> i32 {
    if rtl() { left + width } else { right - width }
}

/// A memory DC made for painting in `like` (a window DC): the same layout,
/// so what is drawn in it and copied back is not flipped. Call after the
/// bitmap is selected: the mirror is taken against the size of the bitmap.
pub fn match_layout(mem: HDC, like: HDC) {
    // SAFETY: `mem` and `like` are device contexts of the caller; the layout is read and set with checked
    // values.
    unsafe {
        let layout = GetLayout(like);
        if layout != GDI_ERROR as u32 && layout & rawfscore::i18n_layout::LAYOUT_RTL != 0 {
            SetLayout(mem, layout);
        }
    }
}

/// Stops the copies to and from `dc` from flipping the bitmap (a glyph or a
/// logo copied through a scratch DC keeps its orientation; where it lands
/// is still mirrored). Returns what to give back to `restore_layout`.
pub fn keep_bitmaps(dc: HDC) -> Option<u32> {
    // SAFETY: `dc` is a device context of the caller; GDI_ERROR is checked before the value is used.
    unsafe {
        let layout = GetLayout(dc);
        if layout == GDI_ERROR as u32 || layout & rawfscore::i18n_layout::LAYOUT_RTL == 0 {
            return None;
        }
        SetLayout(
            dc,
            layout | rawfscore::i18n_layout::LAYOUT_BITMAPORIENTATIONPRESERVED,
        );
        Some(layout)
    }
}

/// Puts back the layout `keep_bitmaps` found.
pub fn restore_layout(dc: HDC, saved: Option<u32>) {
    if let Some(layout) = saved {
        // SAFETY: `dc` is a device context of the caller and `layout` was read from it.
        unsafe { SetLayout(dc, layout) };
    }
}

/// Whether a face is installed (asked once per face).
fn face_installed(face: &str) -> bool {
    unsafe extern "system" fn found(_: *const LOGFONTW, _: *const TEXTMETRICW, _: u32, l: isize) -> i32 {
        *(l as *mut bool) = true;
        0 // one hit is enough
    }
    // SAFETY: `LOGFONTW` is plain data for which all zeros is a valid value.
    let mut lf: LOGFONTW = unsafe { core::mem::zeroed() };
    lf.lfCharSet = 1; // DEFAULT_CHARSET: every charset
    set_face(&mut lf, face);
    let mut hit = false;
    // SAFETY: `lf` and `hit` are locals that live through the call; the callback writes only through the
    // pointer to `hit`.
    unsafe {
        let dc = GetDC(null_mut());
        EnumFontFamiliesExW(dc, &lf, Some(found), (&mut hit as *mut bool) as isize, 0);
        ReleaseDC(null_mut(), dc);
    }
    hit
}

/// The face of the text of the interface: the first of the language's plan
/// that this machine has (Segoe UI when none is).
fn ui_face() -> String {
    local(|u| &u.face, |f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            let plan = local(|u| &u.plan, core::cell::Cell::get);
            *f = plan
                .faces
                .iter()
                .find(|face| face_installed(face))
                .copied()
                .unwrap_or("Segoe UI")
                .to_string();
        }
        f.clone()
    })
}

/// A font of the interface text in the face and charset of the language.
fn ui_font(px: i32, weight: i32) -> HFONT {
    let plan = local(|u| &u.plan, core::cell::Cell::get);
    let face = ui_face();
    // The charset is only asked for when the face is one the plan names: a
    // face that was not found would be swapped for a font of that charset.
    let charset = if plan.faces.contains(&face.as_str()) {
        plan.charset
    } else {
        1
    };
    make_font_set(px, weight, &face, charset)
}

/// The fonts of one paint (sizes in design pixels, scaled to the DPI).
/// Dropped with the value.
pub struct Fonts {
    pub title: HFONT,
    pub h2: HFONT,
    pub name: HFONT,
    pub lead: HFONT,
    pub body: HFONT,
    pub small: HFONT,
    pub mono: HFONT,
    pub semi: HFONT,
    pub bold: HFONT,
    pub icon: HFONT,
    /// The small icon font of the source row (15 px).
    pub icon_s: HFONT,
    /// The icon font of the grid view (32 px).
    pub icon_l: HFONT,
}

impl Fonts {
    pub fn new() -> Fonts {
        let f = |px: i32, wt: i32| ui_font(s(px), wt);
        Fonts {
            title: f(26, 600),
            h2: f(16, 600),
            name: f(14, 600),
            lead: f(14, 400),
            body: f(13, 400),
            small: f(12, 400),
            mono: make_font(s(12), 400, "Consolas"),
            semi: f(13, 600),
            bold: f(14, 700),
            icon: make_font(s(22), 400, "Segoe MDL2 Assets"),
            icon_s: make_font(s(15), 400, "Segoe MDL2 Assets"),
            icon_l: make_font(s(30), 400, "Segoe MDL2 Assets"),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [
            self.title,
            self.h2,
            self.name,
            self.lead,
            self.body,
            self.small,
            self.mono,
            self.semi,
            self.bold,
            self.icon,
            self.icon_s,
            self.icon_l,
        ] {
            // SAFETY: the fonts were made by this set and are freed once, here.
            unsafe { DeleteObject(f) };
        }
    }
}

/// The fonts kept between calls, shared.
pub fn shared() -> std::rc::Rc<Fonts> {
    local(|u| &u.cache, |c| {
        c.borrow_mut()
            .get_or_insert_with(|| std::rc::Rc::new(Fonts::new()))
            .clone()
    })
}

/// Runs `f` with fonts kept between calls (the cells of a list are drawn by
/// the hundreds).
pub fn cached<R>(f: impl FnOnce(&Fonts) -> R) -> R {
    let fonts = shared();
    f(&fonts)
}

/// Drops the cached fonts (the DPI changed).
pub fn reset_fonts() {
    local(|u| &u.cache, |c| *c.borrow_mut() = None);
}

/// A 3 px accent bar down the left edge that follows the rounded corners of
/// `r`: the same rounded rectangle in the accent color, clipped to its left
/// edge. Draw the selection's fill first.
pub fn edge_bar(dc: HDC, pal: &Pal, r: &RECT, radius: i32) {
    // SAFETY: `dc` is a device context of the caller; the clip saved here is restored in the same block.
    unsafe {
        let save = SaveDC(dc);
        IntersectClipRect(dc, r.left, r.top, r.left + s(3), r.bottom);
        Gfx::new(dc).round(r, radius, Some(pal.accent), None);
        RestoreDC(dc, save);
    }
}

/// The title strip of a card: its top `bottom - r.top` pixels in the strip
/// tint, with the card's outline and a line below. Draw the card first.
pub fn head_strip(dc: HDC, pal: &Pal, r: &RECT, radius: i32, bottom: i32) {
    // SAFETY: `dc` is a device context of the caller; the clip saved here is restored in the same block.
    unsafe {
        let save = SaveDC(dc);
        IntersectClipRect(dc, r.left, r.top, r.right, bottom);
        Gfx::new(dc).round(r, radius, Some(pal.head), Some(pal.line));
        RestoreDC(dc, save);
    }
    fill(
        dc,
        &RECT {
            left: r.left + 1,
            top: bottom,
            right: r.right - 1,
            bottom: bottom + 1,
        },
        pal.head_line,
    );
}

/// A page card that fills the client area `rc` but for a 4 px margin right
/// and below, with its title strip: returns the card and the bottom of the
/// strip.
pub fn card_with_head(dc: HDC, pal: &Pal, rc: &RECT) -> (RECT, i32) {
    let card = RECT {
        left: 0,
        top: 0,
        right: rc.right - s(4),
        bottom: rc.bottom - s(4),
    };
    Gfx::new(dc).round(&card, s(10), Some(pal.card), Some(pal.line));
    let head_b = card.top + s(34);
    head_strip(dc, pal, &card, s(10), head_b);
    (card, head_b)
}

/// Draws one line of text (ellipsis when it does not fit) in `font` and
/// `color`. `flags` carries the horizontal anchor (DT_LEFT/DT_CENTER/
/// DT_RIGHT).
pub fn text(dc: HDC, t: &str, r: &RECT, font: HFONT, color: u32, flags: u32) {
    text_cut(
        dc,
        t,
        r,
        font,
        color,
        flags | DT_END_ELLIPSIS,
    );
}

/// Marks a text as a name or a path: it is not reordered by a right-to-left
/// language. Never reaches `DrawText`.
const IDENTIFIER: u32 = 0x8000_0000;

/// [`text`] for the name of a file or folder.
pub fn text_name(dc: HDC, t: &str, r: &RECT, font: HFONT, color: u32, flags: u32) {
    text(dc, t, r, font, color, flags | IDENTIFIER);
}

/// One line of an identifier (a path, a program name): when it does not fit,
/// the "..." goes in the middle and the end, the file name, stays visible.
pub fn text_path(dc: HDC, t: &str, r: &RECT, font: HFONT, color: u32) {
    text_cut(dc, t, r, font, color, DT_PATH_ELLIPSIS);
}

/// Text in a box too short for it: wrapped, with "..." at the end of the
/// last line that fits. The whole text goes to the tooltip.
pub fn paragraph_cut(dc: HDC, t: &str, r: &RECT, font: HFONT, color: u32) {
    if t.is_empty() {
        return;
    }
    let (width, height) = (r.right - r.left, r.bottom - r.top);
    let line_h = measure(dc, "A", font, None).1.max(1);
    let rows = (height / line_h).max(1) as usize;
    let all = wrap_lines(dc, font, t, width);
    let lines: Vec<&str> = all.split('\n').collect();
    if lines.len() <= rows {
        paragraph(dc, t, r, font, color);
        return;
    }
    // The last row that fits holds the rest of the text: cut, with the
    // ellipsis on a cluster boundary. The whole text goes to the tooltip.
    let kept = lines[..rows - 1].join("\n");
    let tail = lines[rows - 1..].join(" ");
    let last = rawfscore::i18n_text::truncate_fit(&tail, width, "\u{2026}", |p| text_width(dc, p));
    let shown = if kept.is_empty() {
        last
    } else {
        format!("{kept}\n{last}")
    };
    let mut clip = *r;
    clip.bottom = clip.top + line_h * rows as i32;
    paragraph(dc, &shown, &clip, font, color);
    tips_note(r, t);
}

/// A text that a child control draws by itself: when it does not fit in `r`
/// at `font`, the window that is painting learns its whole text for the
/// tooltip (the cut itself is drawn by the control).
pub fn tips_if_cut(dc: HDC, t: &str, r: &RECT, font: HFONT) {
    if t.is_empty() {
        return;
    }
    // SAFETY: `dc` and `font` are valid handles of the caller.
    unsafe { SelectObject(dc, font) };
    if text_width(dc, t) > r.right - r.left {
        tips_note(r, t);
    }
}

/// Writes down that `t` is drawn cut at `r` (the paint in progress, see
/// `tips_begin`).
pub fn tips_note(r: &RECT, t: &str) {
    local(|u| &u.tips_now, |c| {
        if let Some(list) = c.borrow_mut().as_mut() {
            list.push((*r, t.to_string()));
        }
    });
}

/// The width of `t` in the font selected into `dc`, measured the way it is
/// drawn: `DrawText` shapes the text (Arabic joining, Indic and Thai
/// clusters, bidirectional runs) and measures that same layout, where
/// `GetTextExtentPoint32` would measure the characters one by one.
pub fn text_width(dc: HDC, t: &str) -> i32 {
    if t.is_empty() {
        return 0;
    }
    let v: Vec<u16> = t.encode_utf16().collect();
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: the text and the rectangle are locals that live through the call, and the length passed is that
    // of the text.
    unsafe {
        // DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX | DT_NOCLIP
        DrawTextW(
            dc,
            v.as_ptr(),
            v.len() as i32,
            &mut r,
            0x400 | 0x20 | 0x800 | 0x100,
        );
    }
    r.right - r.left
}

fn text_cut(dc: HDC, t: &str, r: &RECT, font: HFONT, color: u32, flags: u32) {
    if t.is_empty() {
        return; // nothing to draw
    }
    let avail = r.right - r.left;
    // SAFETY: `dc` is a device context of the caller and `font` is one of the fonts of this module.
    unsafe {
        SelectObject(dc, font);
        SetTextColor(dc, rgb(color));
        SetBkMode(dc, 1 /* TRANSPARENT */);
    }
    // The width is only needed for a text that may be cut, or for the tips.
    let collecting = local(|u| &u.tips_now, |c| c.borrow().is_some()) && avail >= s(10);
    let may_cut = flags & 0x8000 != 0; // DT_END_ELLIPSIS
    let wide = (may_cut || collecting) && text_width(dc, t) > avail;
    // A window that collects the cut texts (tips_begin) learns here which
    // ones did not fit.
    if collecting && wide {
        tips_note(r, t);
    }
    // The ellipsis is put by the program, not by DrawText: it cuts on a
    // cluster boundary (a Thai tone mark, an Indic vowel sign, a surrogate
    // pair or an emoji sequence is never left half).
    let cut;
    let (shown, flags) = if may_cut && wide {
        cut = rawfscore::i18n_text::truncate_fit(t, avail, "\u{2026}", |p| text_width(dc, p));
        (cut.as_str(), flags & !0x8000)
    } else {
        (t, flags)
    };
    let v: Vec<u16> = shown.encode_utf16().collect();
    let mut rr = *r;
    let identifier = flags & (DT_PATH_ELLIPSIS | IDENTIFIER) != 0;
    let flags = flags & !IDENTIFIER;
    let flags = rawfscore::i18n_layout::draw_flags(flags | 0x20 | 0x4 | 0x800, rtl(), identifier);
    // SAFETY: the text and the rectangle are locals that live through the call, and the length passed is that
    // of the text.
    unsafe {
        DrawTextW(dc, v.as_ptr(), v.len() as i32, &mut rr, flags);
        // DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Tooltips for the texts that were cut ("...") in the windows this program
// paints itself
// ---------------------------------------------------------------------------------------------------------------

/// Draws wrapped text from the top of `r`.
pub fn paragraph(dc: HDC, t: &str, r: &RECT, font: HFONT, color: u32) {
    if t.is_empty() {
        return;
    }
    let t = &hard_wrap(dc, font, t, r.right - r.left);
    let v: Vec<u16> = t.encode_utf16().collect();
    let mut rr = *r;
    // SAFETY: `dc` is a device context of the caller; the text and the rectangle are locals that live through
    // the call, and the length passed is that of the text.
    unsafe {
        SelectObject(dc, font);
        SetTextColor(dc, rgb(color));
        SetBkMode(dc, 1);
        // DT_WORDBREAK | DT_NOPREFIX
        let flags = rawfscore::i18n_layout::draw_flags(0x10 | 0x800, rtl(), false);
        DrawTextW(dc, v.as_ptr(), v.len() as i32, &mut rr, flags);
    }
}

/// The text of `t` up to the 2000th character: the part of a very long line
/// that one wrapped row is measured on.
fn row_head(t: &str) -> &str {
    match t.char_indices().nth(2000) {
        Some((i, _)) => &t[..i],
        None => t,
    }
}

/// Breaks every line of `t` at `width`, at a space when there is one: for a
/// view that draws line by line. A row is never cut inside a character that
/// is more than one code unit or one code point (a surrogate pair, a Thai
/// tone mark, an Indic conjunct, an emoji sequence).
pub fn wrap_lines(dc: HDC, font: HFONT, t: &str, width: i32) -> String {
    let width = width.max(s(20));
    // SAFETY: `dc` and `font` are valid handles of the caller.
    unsafe { SelectObject(dc, font) };
    let mut out: Vec<String> = Vec::new();
    for line in t.lines() {
        let line = line.replace('\t', "    ");
        let mut rest = line.as_str();
        loop {
            let head = row_head(rest);
            let mut n = if text_width(dc, head) <= width {
                head.len()
            } else {
                rawfscore::i18n_text::longest_fit(head, width, |p| text_width(dc, p))
            };
            if n < rest.len()
                && let Some(i) = rest[..n].rfind(' ').filter(|&i| i > 0)
            {
                n = i + 1;
            }
            out.push(rest[..n].to_string());
            rest = &rest[n..];
            if rest.is_empty() {
                break;
            }
        }
    }
    out.join("\n")
}

/// DrawText wraps between words only: a word wider than the box (a long
/// path) is broken here, by clusters, at the width of the box.
fn hard_wrap<'a>(dc: HDC, font: HFONT, t: &'a str, width: i32) -> std::borrow::Cow<'a, str> {
    let width = width.max(s(20));
    let longest = t
        .split(char::is_whitespace)
        .map(|wd| wd.chars().count())
        .max()
        .unwrap_or(0) as i32;
    if longest * s(14) <= width {
        return std::borrow::Cow::Borrowed(t);
    }
    // SAFETY: `dc` and `font` are valid handles of the caller.
    unsafe { SelectObject(dc, font) };
    let mut out = String::with_capacity(t.len() + 8);
    let mut first = true;
    for line in t.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        for word in line.split_inclusive(char::is_whitespace) {
            let bare = word.trim_end_matches(char::is_whitespace);
            if text_width(dc, bare) <= width {
                out.push_str(word);
                continue;
            }
            let mut rest = bare;
            while !rest.is_empty() {
                let n = rawfscore::i18n_text::longest_fit(rest, width, |p| text_width(dc, p));
                out.push_str(&rest[..n]);
                rest = &rest[n..];
                if !rest.is_empty() {
                    out.push('\n');
                }
            }
            out.push_str(&word[bare.len()..]);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Size of the text in `font`; wrapped at `wrap` pixels when given.
pub fn measure(dc: HDC, t: &str, font: HFONT, wrap: Option<i32>) -> (i32, i32) {
    if t.is_empty() {
        return (0, 0);
    }
    let t = &match wrap {
        Some(wd) => hard_wrap(dc, font, t, wd),
        None => std::borrow::Cow::Borrowed(t),
    };
    let v: Vec<u16> = t.encode_utf16().collect();
    let mut r = RECT {
        left: 0,
        top: 0,
        right: wrap.unwrap_or(0).max(1),
        bottom: 0,
    };
    let flags = if wrap.is_some() {
        0x400 | 0x10 | 0x800 // DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX
    } else {
        0x400 | 0x20 | 0x800 // DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX
    };
    // SAFETY: `dc` and `font` are valid handles of the caller; the text and the rectangle are locals that live
    // through the call, and the length passed is that of the text.
    unsafe {
        SelectObject(dc, font);
        DrawTextW(
            dc,
            v.as_ptr(),
            v.len() as i32,
            &mut r,
            rawfscore::i18n_layout::draw_flags(flags, rtl(), false),
        );
    }
    (r.right - r.left, r.bottom - r.top)
}
