//! elevate — starts this program again with Administrator rights (Windows):
//! the helper of a window (`--helper`) is launched through `ShellExecuteExW`
//! with the `runas` verb, which triggers the UAC prompt.

/// The path of the running executable, NUL-terminated UTF-16.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn own_exe() -> Result<Vec<u16>, String> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
    let mut buf = [0u16; 1024];
    // SAFETY: `buf` is a valid UTF-16 buffer with its size passed in; a NULL
    // module handle asks for the path of the running executable itself.
    let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) }
        as usize;
    if n == 0 || n == buf.len() {
        return Err("could not locate the running executable".to_string());
    }
    Ok(String::from_utf16_lossy(&buf[..n])
        .encode_utf16()
        .chain([0])
        .collect())
}

/// The text of the SID of the user of the process.
#[cfg(windows)]
#[allow(unsafe_code)] // raw FFI by design; each call is SAFETY-commented.
pub fn user_sid() -> Option<String> {
    use core::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the token is closed below; the buffers outlive the calls.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut need = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
        let mut buf = vec![0u8; need as usize];
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), need, &mut need) != 0;
        CloseHandle(token);
        if !ok {
            return None;
        }
        // The buffer starts with TOKEN_USER, whose first field is the SID pointer.
        let sid = (buf.as_ptr() as *const *mut c_void).read_unaligned();
        let mut text: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return None;
        }
        // SAFETY: the call above returned a NUL-terminated string.
        let mut n = 0;
        while *text.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        Some(s)
    }
}

/// Starts this program again with Administrator rights and `args` (the UAC
/// prompt appears), without waiting for it. Returns the process handle and
/// id of the new process; `Err` is the Windows error code (1223 when the
/// user declined the prompt).
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub fn start_elevated(args: &str) -> Result<(usize, u32), u32> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::GetProcessId;
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = own_exe().map_err(|_| 2u32)?;
    let verb: Vec<u16> = "runas".encode_utf16().chain([0]).collect();
    let params: Vec<u16> = args.encode_utf16().chain([0]).collect();
    // SAFETY: every pointer is a NUL-terminated UTF-16 buffer that outlives
    // the call; the structure is zeroed and `cbSize` is set.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = exe.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
            return Err(GetLastError());
        }
        Ok((info.hProcess as usize, GetProcessId(info.hProcess)))
    }
}
