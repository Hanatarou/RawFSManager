//! If the program stops on a fault, the log of the run says what and where.
use std::fmt::Write as _;
use std::os::windows::io::IntoRawHandle;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::WriteFile;
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW,
};

/// The log of the run, opened ahead for the fault filter (0 = none). Set once
/// by `install`, read by the filter; no lock.
static FAULT_FILE: AtomicUsize = AtomicUsize::new(0);

/// A line built on the stack: the fault may be a damaged heap, so the filter
/// allocates nothing and takes no lock of the program.
struct Line {
    buf: [u8; 512],
    len: usize,
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Puts the module that holds `address` (its file name only) and the offset
/// inside it into `line`.
///
/// # Safety
/// `address` is only looked up, never read.
unsafe fn place(line: &mut Line, address: usize) {
    let mut module = std::ptr::null_mut();
    // FROM_ADDRESS | UNCHANGED_REFCOUNT
    if GetModuleHandleExW(0x4 | 0x2, address as *const u16, &mut module) == 0 {
        let base = GetModuleHandleW(std::ptr::null()) as usize;
        let _ = write!(line, "0x{address:X} (program at 0x{base:X})");
        return;
    }
    let mut name = [0u16; 260];
    let n = GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) as usize;
    let name = &name[..n.min(name.len())];
    let from = name.iter().rposition(|&c| c == u16::from(b'\\')).map_or(0, |i| i + 1);
    for &c in &name[from..] {
        let _ = line.write_char(if (0x20..0x7F).contains(&c) { c as u8 as char } else { '?' });
    }
    let _ = write!(line, "+0x{:X}", address - module as usize);
}

// The handle is the one the log itself writes to, used here without its lock:
// taking a lock (or allocating) inside a fault could hang the dying program.
unsafe extern "system" fn fault(info: *const EXCEPTION_POINTERS) -> i32 {
    let file = FAULT_FILE.load(Relaxed) as HANDLE;
    if !file.is_null()
        && let Some(found) = info.as_ref().and_then(|i| i.ExceptionRecord.as_ref())
    {
        let mut line = Line { buf: [0; 512], len: 0 };
        let _ = write!(line, "[ERROR] fault: exception 0x{:08X} at ", found.ExceptionCode as u32);
        place(&mut line, found.ExceptionAddress as usize);
        let _ = line.write_str("\r\n");
        let mut written = 0u32;
        // Nothing can be done about a failure here.
        WriteFile(file, line.buf.as_ptr(), line.len as u32, &mut written, std::ptr::null_mut());
    }
    0 // EXCEPTION_CONTINUE_SEARCH: Windows ends the program as usual
}

pub fn install() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Module and offset or the panic text only: no names of files.
        rawfscore::applog::error(&format!("fault: {info}"));
        default(info);
    }));
    let opened = rawfscore::applog::current_file()
        .and_then(|p| std::fs::OpenOptions::new().append(true).create(true).open(p).ok());
    if let Some(file) = opened {
        // Kept open for as long as the program runs.
        FAULT_FILE.store(file.into_raw_handle() as usize, Relaxed);
    }
    // SAFETY: the filter has the signature the system calls.
    unsafe { SetUnhandledExceptionFilter(Some(fault)) };
}
