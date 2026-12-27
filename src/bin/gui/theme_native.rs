//! The controls and frames the system draws, given the look of the theme.
use super::*;

// ---------------------------------------------------------------------------------------------------------------
// Native controls (the theme of the scroll bars and the EDIT boxes)
// ---------------------------------------------------------------------------------------------------------------

/// Gives one native control the matching system theme (dark scroll bars,
/// edit and button frames).
pub(super) fn skin_control(h: HWND, class: &str) {
    let hc = Pal::get().hc;
    let d = dark() && !hc;
    // SAFETY: `h` is a window of the caller; the name is a NUL-terminated local that lives through the call.
    let theme = |name: &str| unsafe {
        let nn = w(name);
        SetWindowTheme(h, nn.as_ptr(), std::ptr::null());
    };
    match class.to_ascii_lowercase().as_str() {
        "edit" | "combobox" => {
            if d {
                theme("DarkMode_CFD");
            } else {
                // SAFETY: `h` is a window of the caller; null names are what the call takes to remove the
                // theme.
                unsafe { SetWindowTheme(h, std::ptr::null(), std::ptr::null()) };
            }
        }
        // The pages drawn by the program itself keep the native scroll bar:
        // it follows the theme like the list's.
        "rawfsmanagerpages" | "rawfsmanagerfiles" | "rawfsmanagerlog" | "rawfsmanagerpreview" => {
            // A scroll bar only turns dark in a window that opted in.
            allow_dark_window(h, d);
            theme(if d { "DarkMode_Explorer" } else { "Explorer" });
            // SAFETY: `h` is a window of the caller; the flags only ask for a new frame.
            unsafe {
                SetWindowPos(h, null_mut(), 0, 0, 0, 0, NEW_FRAME);
            }
        }
        _ => {}
    }
}

/// An entry point of a system DLL, found by name (a NUL-ended byte string)
/// or by number (`ordinal as *const u8`): the exe has no import for it, and
/// `None` when the DLL or the entry is not there.
pub(super) fn system_proc(dll: &str, entry: *const u8) -> Option<unsafe extern "system" fn() -> isize> {
    let name = w(dll);
    // SAFETY: loading a system DLL; `entry` is a NUL-ended name or an ordinal.
    unsafe {
        let lib = LoadLibraryW(name.as_ptr());
        if lib.is_null() {
            return None;
        }
        GetProcAddress(lib, entry)
    }
}

/// AllowDarkModeForWindow: uxtheme.dll exports it only by number (133).
/// When it is missing the scroll bars stay light.
pub(super) fn allow_dark_window(h: HWND, on: bool) {
    if let Some(f) = system_proc("uxtheme.dll", 133usize as *const u8) {
        type Allow = unsafe extern "system" fn(HWND, i32) -> i32;
        // SAFETY: the signature of that entry point.
        unsafe { core::mem::transmute::<unsafe extern "system" fn() -> isize, Allow>(f)(h, on as i32) };
    }
}

pub(super) unsafe extern "system" fn skin_child(h: HWND, _: isize) -> i32 {
    let mut buf = [0u16; 40];
    let n = GetClassNameW(h, buf.as_mut_ptr(), 40) as usize;
    skin_control(h, &String::from_utf16_lossy(&buf[..n]));
    1
}

/// The dark title bar (documented DWM attribute 20, found by name so the exe
/// has no import for dwmapi) plus the program's own caption colors on
/// Windows 11.
pub(super) fn title_bar(hwnd: HWND, on: bool) {
    type F = unsafe extern "system" fn(HWND, u32, *const c_void, u32) -> i32;
    let Some(f) = system_proc("dwmapi.dll", c"DwmSetWindowAttribute".as_ptr().cast()) else {
        return;
    };
    // SAFETY: `f` is the export `DwmSetWindowAttribute` found by name and cast to the signature Microsoft
    // documents for it; every value passed is a local that lives through its call, with its size.
    unsafe {
        let set: F = core::mem::transmute(f);
        let v = on as u32;
        set(hwnd, 20, &v as *const u32 as *const c_void, 4);
        let pal = Pal::get();
        if pal.hc {
            let default = 0xFFFF_FFFFu32;
            for attr in [34u32, 35, 36] {
                set(hwnd, attr, &default as *const u32 as *const c_void, 4);
            }
        } else {
            let (cap, txt) = (rgb(pal.card), rgb(pal.ink));
            set(hwnd, 35, &cap as *const u32 as *const c_void, 4);
            set(hwnd, 34, &rgb(pal.div) as *const u32 as *const c_void, 4);
            set(hwnd, 36, &txt as *const u32 as *const c_void, 4);
        }
    }
}

/// The icon of the program in the caption of `hwnd` (the small size).
pub fn caption_icon(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, LoadImageW, SM_CXSMICON, SM_CYSMICON, SendMessageW,
    };
    // SAFETY: the icon is a shared resource of this module (it is not freed), and `hwnd` is a window of the
    // caller.
    unsafe {
        let icon = LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            1 as windows_sys::core::PCWSTR,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        );
        if !icon.is_null() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                0,    /* ICON_SMALL */
                icon as isize,
            );
        }
    }
}

pub(super) unsafe extern "system" fn native_dialog_hook(code: i32, wp: usize, lp: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::CallNextHookEx;
    if code == 5
    /* HCBT_ACTIVATE */
    {
        let h = wp as HWND;
        let mut buf = [0u16; 16];
        // SAFETY: `buf` is a local of the size passed.
        let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), 16) } as usize;
        if String::from_utf16_lossy(&buf[..n]) == "#32770" {
            // Light theme only: the body of a native dialog stays light.
            if !dark() {
                title_bar(h, false);
            }
            caption_icon(h);
        }
    }
    // SAFETY: `code`, `wp` and `lp` are the ones the hook procedure was called with.
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

/// Runs a native dialog (open file, choose folder) with the caption of the
/// program: its icon and, in the light theme, its caption colors, instead of
/// the accent color of Windows.
pub fn with_native_caption<R>(show: impl FnOnce() -> R) -> R {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, UnhookWindowsHookEx};
    // SAFETY: a thread hook that lives only while `show` runs, removed after.
    let hook = unsafe {
        SetWindowsHookExW(
            WH_CBT,
            Some(native_dialog_hook),
            null_mut(),
            GetCurrentThreadId(),
        )
    };
    let out = show();
    if !hook.is_null() {
        // SAFETY: `hook` was set by this function and is removed once, here.
        unsafe { UnhookWindowsHookEx(hook) };
    }
    out
}

/// A window and everything in it: dark or light title bar, and a theme for
/// every native control.
pub fn skin(hwnd: HWND) {
    title_bar(hwnd, dark() && !Pal::get().hc);
    // SAFETY: `skin_child` is an `extern "system"` function of this module that takes no context.
    unsafe { EnumChildWindows(hwnd, Some(skin_child), 0) };
}

/// Dark pop-up menus (two entry points of uxtheme.dll that exist only by
/// number). Optional: when they are missing the menus stay light.
pub fn dark_menus() {
    let at = |n: usize| system_proc("uxtheme.dll", n as *const u8);
    // SAFETY: the functions are exports of uxtheme.dll looked up by ordinal (undocumented) and cast to the
    // signatures they are known to have in the Windows versions this runs on; a missing one gives None and
    // nothing is called.
    unsafe {
        if let Some(f) = at(135) {
            type Mode = unsafe extern "system" fn(i32) -> i32;
            let mode: Mode = core::mem::transmute(f);
            // 2 = force dark, 3 = force light
            mode(if dark() { 2 } else { 3 });
        }
        // RefreshImmersiveColorPolicyState (104), then FlushMenuThemes (136).
        for n in [104, 136] {
            if let Some(f) = at(n) {
                type Call = unsafe extern "system" fn();
                let call: Call = core::mem::transmute(f);
                call();
            }
        }
    }
}

/// The system message font (Segoe UI at the current DPI), for native EDIT
/// controls.
///
/// One font per DPI is made and kept for the life of the process: the
/// dialogs never delete what they set, so a new font per call leaked GDI
/// objects with every dialog opened.
pub fn system_message_font() -> HFONT {
    static CACHE: std::sync::Mutex<Vec<(u32, isize)>> = std::sync::Mutex::new(Vec::new());
    let d = dpi() as u32;
    let mut c = unpoisoned(&CACHE);
    if let Some(&(_, f)) = c.iter().find(|e| e.0 == d) {
        return f as HFONT;
    }
    let f = make_system_message_font();
    c.push((d, f as isize));
    f
}

pub(super) fn make_system_message_font() -> HFONT {
    // SAFETY: `ncm` is plain data for which all zeros is valid and its size is set before it is passed; the
    // function pointer is the export `SystemParametersInfoForDpi` found by name, cast to its documented
    // signature.
    unsafe {
        let mut ncm: NONCLIENTMETRICSW = core::mem::zeroed();
        // SystemParametersInfoForDpi when it is there; the plain call
        // otherwise (the process DPI awareness covers the difference).
        let nc_size = size_of::<NONCLIENTMETRICSW>() as u32;
        let mut done = false;
        if let Some(f) = system_proc("user32.dll", c"SystemParametersInfoForDpi".as_ptr().cast()) {
            type SpiDpi = unsafe extern "system" fn(u32, u32, *mut c_void, u32, u32) -> i32;
            let spi: SpiDpi = core::mem::transmute(f);
            done = spi(
                0x002A, /* SPI_GETNONCLIENTMETRICS */
                nc_size,
                (&mut ncm as *mut NONCLIENTMETRICSW).cast::<c_void>(),
                0,
                dpi() as u32,
            ) != 0;
        }
        if !done {
            SystemParametersInfoW(
                0x002A,
                nc_size,
                (&mut ncm as *mut NONCLIENTMETRICSW).cast::<c_void>(),
                0,
            );
        }
        CreateFontIndirectW(&ncm.lfMessageFont)
    }
}
