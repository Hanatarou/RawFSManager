//! Small helpers shared by every window of the program: UTF-16 strings,
//! message boxes, packed point parameters and the elevation check.

use rawfscore::APP_NAME;

/// Edit control messages and notifications (`WM_COMMAND` codes).
pub const EN_SETFOCUS: usize = 0x100;
pub const EN_KILLFOCUS: usize = 0x200;
pub const EN_CHANGE: usize = 0x300;
pub const EM_SETSEL: u32 = 0xB1;
pub const EM_LIMITTEXT: u32 = 0xC5;
pub const EM_SETREADONLY: u32 = 0xCF;
pub const EM_SETPASSWORDCHAR: u32 = 0xCC;
pub const EM_SETCUEBANNER: u32 = 0x1501;

/// A NUL-terminated UTF-16 copy of `s`, ready for a PCWSTR call.
pub fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Runs `f` on a new thread. False when the system cannot make one (said in
/// the program's log; `std::thread::spawn` would panic, which inside a window
/// procedure ends the program): the caller undoes what it had announced.
pub fn spawn(f: impl FnOnce() + Send + 'static) -> bool {
    match std::thread::Builder::new().spawn(f) {
        Ok(_) => true,
        Err(e) => {
            rawfscore::applog::error(&format!("a thread could not be started: {e}"));
            false
        }
    }
}

/// [`spawn`] for a job that may panic: `done` runs on the same thread with
/// what `job` returned, or with nothing when it panicked, so that whatever was
/// announced is always closed.
pub fn spawn_job<R: 'static>(
    job: impl FnOnce() -> R + Send + 'static,
    done: impl FnOnce(Option<R>) + Send + 'static,
) -> bool {
    spawn(move || done(std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).ok()))
}

/// The text of a UTF-16 buffer up to its first NUL (all of it without one).
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// The text of item `id` of the dialog `hwnd`; empty when there is none.
pub fn item_text(hwnd: windows_sys::Win32::Foundation::HWND, id: i32) -> String {
    // SAFETY: a dialog item of `hwnd` (NULL when there is none).
    window_text(unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, id) })
}

/// The text of a control, as the window holds it (empty for no window).
pub fn window_text(h: windows_sys::Win32::Foundation::HWND) -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_GETTEXT, WM_GETTEXTLENGTH};
    if h.is_null() {
        return String::new();
    }
    // SAFETY: standard text messages to a window, with a buffer of the
    // length the control reported.
    unsafe {
        let len = SendMessageW(h, WM_GETTEXTLENGTH, 0, 0).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        SendMessageW(h, WM_GETTEXT, len + 1, buf.as_mut_ptr() as isize);
        from_wide(&buf)
    }
}

/// The low word of a WPARAM (a control id).
pub fn lo(wp: usize) -> u16 {
    (wp & 0xffff) as u16
}

/// A plain message box (only used when the program cannot paint: before the
/// window exists, or when a hard failure happens without a window).
pub fn msgbox(text: &str, flags: u32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_SETFOREGROUND, MessageBoxW};
    unsafe {
        let t = w(text);
        let c = w(APP_NAME);
        MessageBoxW(
            std::ptr::null_mut(),
            t.as_ptr(),
            c.as_ptr(),
            rawfscore::i18n_layout::message_box_flags(flags | MB_SETFOREGROUND, crate::theme::rtl()),
        );
    }
}

/// True when the process runs with an elevated token (Administrator).
/// Listing disks needs no rights; opening a physical disk does, and the
/// status bar says which one of the two is the case.
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut ret = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        );
        windows_sys::Win32::Foundation::CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

/// Makes the signed-in user, and not the Administrators group, the owner of
/// the files and folders this process creates. The program runs elevated, and
/// an elevated token names the group as the default owner, so what it copies
/// out would belong to Administrators. Returns the Windows error on failure.
pub fn own_new_files_as_user() -> Result<(), u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::Security::{
        GetTokenInformation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_OWNER, TOKEN_QUERY,
        TOKEN_USER, TokenOwner, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: plain token calls; the buffers outlive each call and the handle
    // is closed on every path.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
            &mut token,
        ) == 0
        {
            return Err(GetLastError());
        }
        let mut need = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
        // Aligned for the TOKEN_USER the call writes at the start.
        let mut buffer = vec![0u64; (need as usize).div_ceil(8).max(1)];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            need,
            &mut need,
        );
        let result = if ok == 0 {
            Err(GetLastError())
        } else {
            let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());
            let owner = TOKEN_OWNER {
                Owner: user.User.Sid,
            };
            if SetTokenInformation(
                token,
                TokenOwner,
                (&owner as *const TOKEN_OWNER).cast(),
                size_of::<TOKEN_OWNER>() as u32,
            ) == 0
            {
                Err(GetLastError())
            } else {
                Ok(())
            }
        };
        CloseHandle(token);
        result
    }
}

/// Client coordinates packed in the LPARAM of a mouse message.
pub fn xy(lp: isize) -> (i32, i32) {
    (
        (lp & 0xffff) as i16 as i32,
        ((lp >> 16) & 0xffff) as i16 as i32,
    )
}

/// The client area of a window as a rectangle of the screen. A mirrored
/// window counts client x from its right edge, so the two corners of the
/// client area are converted and put in order.
pub fn client_screen_rect(hwnd: windows_sys::Win32::Foundation::HWND) -> windows_sys::Win32::Foundation::RECT {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
    let mut rc = RECT::default();
    let mut a = POINT { x: 0, y: 0 };
    // SAFETY: a window of this thread and plain out parameters.
    unsafe {
        GetClientRect(hwnd, &mut rc);
        let mut b = POINT {
            x: rc.right,
            y: rc.bottom,
        };
        ClientToScreen(hwnd, &mut a);
        ClientToScreen(hwnd, &mut b);
        RECT {
            left: a.x.min(b.x),
            top: a.y.min(b.y),
            right: a.x.max(b.x),
            bottom: a.y.max(b.y),
        }
    }
}

/// The wheel movement of a `WM_MOUSEWHEEL` (`wp`) in pixels, `per_notch`
/// pixels for each notch (positive: the wheel turned up, the content goes
/// down).
pub fn wheel_pixels(wp: usize, per_notch: i32) -> i32 {
    ((wp >> 16) as i16 as i32) * per_notch / 120
}

/// True when the point is inside the rectangle.
pub fn inside(r: &windows_sys::Win32::Foundation::RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// The index of the first of `rects` that holds the point of a mouse
/// message's `lp`.
pub fn rect_at(rects: &[windows_sys::Win32::Foundation::RECT], lp: isize) -> Option<usize> {
    let (x, y) = xy(lp);
    rects.iter().position(|r| inside(r, x, y))
}

/// Window style of a skinned popup: a caption with the close button.
pub const POPUP_CAPTION: u32 =
    windows_sys::Win32::UI::WindowsAndMessaging::WS_POPUP
        | windows_sys::Win32::UI::WindowsAndMessaging::WS_CAPTION
        | windows_sys::Win32::UI::WindowsAndMessaging::WS_SYSMENU;

/// The folder that holds `path` (a `/` path); the root holds itself.
pub fn parent_dir(path: &str) -> String {
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
    }
}
