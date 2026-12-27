//! Drops on the windows of the program. Every window takes its drops through
//! OLE (`IDropTarget`), so a drag from any program is accepted: real files
//! (`CF_HDROP`, Explorer) and virtual files (`FileGroupDescriptorW` with
//! `FileContents` streams, what this program and many others offer). The
//! cursor shows a copy where the files can go, the folder row under the
//! cursor is highlighted and receives them, and nothing is read in the drop
//! itself: it only takes the list (and, for virtual files, a marshaled
//! reference to the data object). The bytes are read later by the import job
//! on its own thread, one stream at a time and a piece at a time, so the
//! program that offers them extracts only what is read.
use crate::appwin;
use crate::com::{com_query, com_refs};
use crate::com::{Point, E_FAIL, E_POINTER, Hresult, IID_IDATAOBJECT, S_OK, method, query_interface, release};
use crate::dragout::dlog;
use crate::vfiles::{FormatEtc, IID_ASYNC, Medium, StatStg, TYMED_HGLOBAL, TYMED_ISTREAM, register as clipboard_format};
use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::null_mut;
use rawfscore::app::{VirtualEntry, VirtualImport, VirtualSource, VirtualStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use rawfscore::sync_util::unpoisoned;
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::Foundation::{HANDLE, HWND};
use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, PostMessageW, WM_PAINT};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Globalization::MultiByteToWideChar;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, CoWaitForMultipleHandles};
use windows_sys::Win32::System::Com::Marshal::{CoMarshalInterThreadInterfaceInStream, CoReleaseMarshalData};
use windows_sys::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;

const DROPEFFECT_NONE: u32 = 0;
const DROPEFFECT_COPY: u32 = 1;

const CF_HDROP: u16 = 15;
/// FILEDESCRIPTOR flags.
const FD_ATTRIBUTES: u32 = 0x4;
const FD_FILESIZE: u32 = 0x40;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
/// The most entries one drop is taken for, the same as between instances.
pub use rawfscore::handoff::MAX_ENTRIES;

const IID_IDROPTARGET: GUID = GUID::from_u128(0x00000122_0000_0000_C000_000000000046);

#[link(name = "ole32")]
unsafe extern "system" {
    fn RegisterDragDrop(hwnd: HWND, target: *mut c_void) -> Hresult;
    fn RevokeDragDrop(hwnd: HWND) -> Hresult;
    fn ReleaseStgMedium(medium: *mut Medium);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalLock(mem: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(mem: *mut c_void) -> i32;
    fn GlobalSize(mem: *mut c_void) -> usize;
}

// ---- COM helpers ----------------------------------------------------------

fn format(cf: u16, tymed: u32, index: i32) -> FormatEtc {
    FormatEtc {
        format: cf,
        device: null_mut(),
        aspect: 1, // DVASPECT_CONTENT
        index,
        tymed,
    }
}

/// IDataObject::QueryGetData.
unsafe fn offers(data: *mut c_void, cf: u16, tymed: u32) -> bool {
    let f = format(cf, tymed, -1);
    method::<unsafe extern "system" fn(*mut c_void, *const FormatEtc) -> Hresult>(data, 5)(data, &f)
        == S_OK
}

/// IDataObject::GetData; the caller releases the medium.
unsafe fn get(data: *mut c_void, f: &FormatEtc) -> Option<Medium> {
    let mut medium = Medium {
        tymed: 0,
        handle: null_mut(),
        release: null_mut(),
    };
    let hr = method::<unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut Medium) -> Hresult>(
        data, 3,
    )(data, f, &mut medium);
    (hr >= 0 && !medium.handle.is_null()).then_some(medium)
}

// ---- what a drag carries ----------------------------------------------------

/// What the data object of a drag holds that the program can import.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Offer {
    Nothing,
    /// Real files (`CF_HDROP`).
    Files,
    /// Virtual files (a descriptor list and streams).
    Virtual,
}

unsafe fn offer(data: *mut c_void) -> Offer {
    if offers(data, CF_HDROP, TYMED_HGLOBAL) {
        Offer::Files
    } else if offers(data, clipboard_format("FileGroupDescriptorW"), TYMED_HGLOBAL)
        || offers(data, clipboard_format("FileGroupDescriptor"), TYMED_HGLOBAL)
    {
        Offer::Virtual
    } else {
        Offer::Nothing
    }
}

/// The host paths of a `CF_HDROP` drag.
unsafe fn host_paths(data: *mut c_void) -> Option<Vec<String>> {
    let mut medium = get(data, &format(CF_HDROP, TYMED_HGLOBAL, -1))?;
    let out = crate::shell::hdrop_paths(medium.handle);
    ReleaseStgMedium(&mut medium);
    Some(out)
}

// ---- asking the source, with a time limit -------------------------------------

/// Longest the window waits for a source to say what it drags.
const ENTER_WAIT_MS: u32 = 3_000;
/// Longest it waits at the drop: a source may only then produce the data.
const DROP_WAIT_MS: u32 = 30_000;

/// What the source of a drag says it carries.
struct Seen {
    offer: Offer,
    /// The host paths, when it offers files.
    paths: Option<Vec<String>>,
}

unsafe fn look(data: *mut c_void) -> Seen {
    let offer = offer(data);
    let paths = if offer == Offer::Files { host_paths(data) } else { None };
    Seen { offer, paths }
}

/// Waits for `handle` at most `limit` milliseconds, serving the COM calls that
/// come back to this thread. The window goes on painting, so that a slow source
/// does not make it look hung; it takes no input.
unsafe fn wait_painting(handle: HANDLE, limit: u32, which: &mut u32) -> bool {
    const SLICE_MS: u64 = 100;
    let began = GetTickCount64();
    loop {
        let left = u64::from(limit).saturating_sub(GetTickCount64() - began);
        if CoWaitForMultipleHandles(0, left.min(SLICE_MS) as u32, 1, &handle, which) == S_OK {
            return true;
        }
        if left <= SLICE_MS {
            return false;
        }
        let mut msg: MSG = core::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), WM_PAINT, WM_PAINT, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
    }
}

/// Runs `ask` on the source's data from a thread of its own and waits at most
/// `limit` milliseconds: a source that stopped answering does not hold the
/// window. While one such question has no answer no other is asked, so the
/// threads do not pile up.
unsafe fn in_time<R: Send + 'static>(
    data: *mut c_void,
    limit: u32,
    ask: unsafe fn(*mut c_void) -> R,
) -> Option<R> {
    use std::os::windows::io::AsRawHandle;
    static UNANSWERED: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
    if unpoisoned(&UNANSWERED).as_ref().is_some_and(|t| !t.is_finished()) {
        return None;
    }
    let mut carrier: *mut c_void = null_mut();
    if CoMarshalInterThreadInterfaceInStream(&IID_IDATAOBJECT, data, &mut carrier as *mut _ as _) < 0 {
        return None;
    }
    let carried = carrier as usize;
    let (give, take) = std::sync::mpsc::channel::<R>();
    let asking = std::thread::Builder::new().name("rawfs-drop-source".into()).spawn(move || {
        let _apartment = crate::shell::Apartment::enter();
        let mut proxy: *mut c_void = null_mut();
        // SAFETY: the stream made above, consumed once; the proxy is released.
        unsafe {
            if CoGetInterfaceAndReleaseStream(carried as _, &IID_IDATAOBJECT, &mut proxy) >= 0
                && !proxy.is_null()
            {
                let _ = give.send(ask(proxy));
                release(proxy);
            }
        }
    });
    let Ok(asking) = asking else {
        // nobody will unmarshal the stream
        CoReleaseMarshalData(carrier as _);
        release(carrier);
        return None;
    };
    let handle = asking.as_raw_handle() as HANDLE;
    let mut which = 0u32;
    // COM calls that come back to this thread are served while it waits.
    if !wait_painting(handle, limit, &mut which) {
        dlog("  the source of the drag did not answer in time");
        *unpoisoned(&UNANSWERED) = Some(asking);
        return None;
    }
    let _ = asking.join();
    take.try_recv().ok()
}

/// A name in the system's ANSI code page.
fn ansi(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    // SAFETY: both buffers have the lengths passed with them.
    unsafe {
        let n = MultiByteToWideChar(0, 0, bytes.as_ptr(), bytes.len() as i32, null_mut(), 0);
        let mut wide = vec![0u16; n.max(0) as usize];
        MultiByteToWideChar(
            0,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            wide.as_mut_ptr(),
            n,
        );
        String::from_utf16_lossy(&wide)
    }
}

/// The entries of a FILEGROUPDESCRIPTORW (`wide`) or FILEGROUPDESCRIPTORA
/// block: the count, then one fixed-size descriptor each. The count is
/// clamped to what the block holds.
fn parse_group(bytes: &[u8], wide: bool) -> Vec<VirtualEntry> {
    // flags 0, attributes 36, size 64 (high) and 68 (low), name 72.
    let (stride, name_len) = if wide { (592, 520) } else { (332, 260) };
    let Some(count) = bytes.get(..4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) else {
        return Vec::new();
    };
    let room = (bytes.len() - 4) / stride;
    let count = (count as usize).min(room).min(MAX_ENTRIES);
    let u32_at = |d: &[u8], at: usize| u32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]);
    let mut out = Vec::with_capacity(count.min(4096));
    for index in 0..count {
        let d = &bytes[4 + index * stride..4 + (index + 1) * stride];
        let (flags, attributes) = (u32_at(d, 0), u32_at(d, 36));
        let raw = &d[72..72 + name_len];
        let path = if wide {
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            ansi(raw.split(|&c| c == 0).next().unwrap_or(&[]))
        };
        let is_dir = flags & FD_ATTRIBUTES != 0 && attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let size = (flags & FD_FILESIZE != 0)
            .then(|| (u64::from(u32_at(d, 64)) << 32) | u64::from(u32_at(d, 68)));
        out.push(VirtualEntry {
            index,
            path,
            is_dir,
            size,
        });
    }
    out
}

/// The list of virtual files of a drag.
unsafe fn virtual_entries(data: *mut c_void) -> Vec<VirtualEntry> {
    for (name, wide) in [("FileGroupDescriptorW", true), ("FileGroupDescriptor", false)] {
        let Some(mut medium) = get(data, &format(clipboard_format(name), TYMED_HGLOBAL, -1)) else {
            continue;
        };
        let mut found = Vec::new();
        if medium.tymed == TYMED_HGLOBAL {
            let size = GlobalSize(medium.handle);
            let at = GlobalLock(medium.handle).cast::<u8>();
            if !at.is_null() {
                found = parse_group(core::slice::from_raw_parts(at, size), wide);
                GlobalUnlock(medium.handle);
            }
        }
        ReleaseStgMedium(&mut medium);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// The first part of every path of the list, once each: what is dropped.
pub fn top_names(entries: &[VirtualEntry]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for e in entries {
        let first = e.path.split(['\\', '/']).find(|s| !s.is_empty());
        if let Some(first) = first
            && !names.iter().any(|n| n == first) {
                names.push(first.to_string());
            }
    }
    names
}

// ---- what the drop leaves for the window ------------------------------------

/// What a drop left for the main window to handle once the drop has returned.
pub enum Dropped {
    /// Host files, and the folder of the volume they were dropped on.
    Files(Vec<String>, Option<String>),
    /// Virtual files.
    Virtual(VirtualImport),
}

/// Takes what `WM_DROP_IN` carries (`lparam`).
pub fn take(lparam: isize) -> Option<Dropped> {
    if lparam == 0 {
        return None;
    }
    // SAFETY: made by `drop` with Box::into_raw and posted once.
    Some(*unsafe { Box::from_raw(lparam as *mut Dropped) })
}

fn post(what: Dropped) -> bool {
    let raw = Box::into_raw(Box::new(what));
    // SAFETY: on failure nobody else has the pointer, it is freed here.
    unsafe {
        if PostMessageW(appwin::main_hwnd(), appwin::WM_DROP_IN, 0, raw as isize) == 0 {
            drop(Box::from_raw(raw));
            return false;
        }
    }
    true
}

// ---- the stream of a virtual file --------------------------------------------

/// When the read of a source's stream that is under way began (0: none). Only
/// readers write it; the window reads it when it is asked to close. No lock.
static IO_SINCE: AtomicU64 = AtomicU64::new(0);

/// Whether the program that gave the files has not answered a read for so long
/// that it must be taken for hung: the call cannot be given a time limit.
pub fn source_stalled() -> bool {
    let since = IO_SINCE.load(Relaxed);
    // SAFETY: no preconditions.
    since != 0 && unsafe { GetTickCount64() }.saturating_sub(since) > 10_000
}

/// Notes a read that began at `now`, unless an older one is still under way:
/// that one is what can be stalled.
fn note_read_start(now: u64) -> bool {
    IO_SINCE.compare_exchange(0, now, Relaxed, Relaxed).is_ok()
}

fn note_read_end(mine: bool) {
    if mine {
        IO_SINCE.store(0, Relaxed);
    }
}

/// The pipe of a hand-over, with its reads and writes marked so that an other
/// side that stopped answering counts as stalled like a stream of a drag.
pub struct Watched<S>(pub S);

/// Runs one call on the pipe with its start noted.
fn watched<T>(call: impl FnOnce() -> T) -> T {
    // SAFETY: no preconditions.
    let mine = note_read_start(unsafe { GetTickCount64() }.max(1));
    let got = call();
    note_read_end(mine);
    got
}

impl<S: std::io::Read> std::io::Read for Watched<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        watched(|| self.0.read(buf))
    }
}

impl<S: std::io::Write> std::io::Write for Watched<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        watched(|| self.0.write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        watched(|| self.0.flush())
    }
}

/// Reads an `IStream` (or the memory of an `HGLOBAL` a source gave instead).
enum Bytes {
    Stream(Medium),
    Memory(std::io::Cursor<Vec<u8>>),
}

struct StreamReader(Bytes);

impl std::io::Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Bytes::Memory(m) => m.read(buf),
            Bytes::Stream(medium) => {
                let stream = medium.handle;
                let want = buf.len().min(1 << 20) as u32;
                let mut got = 0u32;
                // SAFETY: a live IStream; Read is the fourth entry.
                // SAFETY: no preconditions.
                let mine = note_read_start(unsafe { GetTickCount64() }.max(1));
                // SAFETY: as above.
                let hr = unsafe {
                    method::<unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32) -> Hresult>(
                        stream, 3,
                    )(stream, buf.as_mut_ptr().cast(), want, &mut got)
                };
                note_read_end(mine);
                if hr < 0 {
                    return Err(std::io::Error::other(format!(
                        "IStream::Read 0x{:08X}",
                        hr as u32
                    )));
                }
                Ok((got as usize).min(buf.len()))
            }
        }
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        if let Bytes::Stream(medium) = &mut self.0 {
            // SAFETY: the medium GetData filled, released once.
            unsafe { ReleaseStgMedium(medium) };
        }
    }
}

/// The virtual files of a data object of another program, read on the
/// import's thread.
struct Source {
    /// The marshaled data object (a stream), until `begin` unmarshals it.
    carrier: usize,
    /// The data object as seen from the import's thread.
    data: usize,
    /// Its IDataObjectAsyncCapability, when it has one.
    asynch: usize,
    /// COM was started by `begin` on this thread.
    inited: bool,
}

impl Source {
    fn new(data: *mut c_void) -> Option<Source> {
        let mut carrier: *mut c_void = null_mut();
        // SAFETY: a live data object of this thread's apartment.
        let hr = unsafe {
            CoMarshalInterThreadInterfaceInStream(&IID_IDATAOBJECT, data, &mut carrier)
        };
        if hr < 0 || carrier.is_null() {
            dlog(&format!("drop: marshaling failed 0x{:08X}", hr as u32));
            return None;
        }
        Some(Source {
            carrier: carrier as usize,
            data: 0,
            asynch: 0,
            inited: false,
        })
    }

    /// Tells the source whether the copy went (the shell's convention).
    unsafe fn report(&self, effect: u32) {
        for name in ["Performed DropEffect", "Paste Succeeded"] {
            let mem = GlobalAlloc(0x2 /* GMEM_MOVEABLE */, 4);
            if mem.is_null() {
                return;
            }
            let at = GlobalLock(mem).cast::<u32>();
            if at.is_null() {
                GlobalFree(mem);
                continue;
            }
            at.write_unaligned(effect);
            GlobalUnlock(mem);
            let f = format(clipboard_format(name), TYMED_HGLOBAL, -1);
            let mut medium = Medium {
                tymed: TYMED_HGLOBAL,
                handle: mem,
                release: null_mut(),
            };
            let data = self.data as *mut c_void;
            // IDataObject::SetData is the eighth entry; the object owns the
            // medium when it takes it.
            let hr = method::<
                unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut Medium, i32) -> Hresult,
            >(data, 7)(data, &f, &mut medium, 1);
            if hr < 0 {
                ReleaseStgMedium(&mut medium);
            }
        }
    }
}

impl VirtualSource for Source {
    fn begin(&mut self) -> Result<(), String> {
        // SAFETY: COM on the import's own thread, undone in `end`.
        unsafe {
            // COINIT_MULTITHREADED; a thread already set up is used as it is.
            self.inited = CoInitializeEx(null_mut(), 0) >= 0;
            let mut data = null_mut();
            let hr = CoGetInterfaceAndReleaseStream(
                self.carrier as *mut c_void,
                &IID_IDATAOBJECT,
                &mut data,
            );
            self.carrier = 0;
            if hr < 0 || data.is_null() {
                return Err(format!("0x{:08X}", hr as u32));
            }
            self.data = data as usize;
            if let Some(a) = query_interface(data, &IID_ASYNC) {
                self.asynch = a as usize;
                // IDataObjectAsyncCapability::StartOperation.
                method::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> Hresult>(a, 5)(
                    a,
                    null_mut(),
                );
            }
        }
        Ok(())
    }

    fn open(&mut self, index: usize) -> Result<VirtualStream, String> {
        let contents = clipboard_format("FileContents");
        let f = format(
            contents,
            TYMED_ISTREAM | TYMED_HGLOBAL,
            i32::try_from(index).map_err(|_| "index".to_string())?,
        );
        // SAFETY: the data object `begin` unmarshaled; the medium is owned by
        // the reader from here on.
        unsafe {
            let Some(mut medium) = get(self.data as *mut c_void, &f) else {
                return Err("no contents".into());
            };
            match medium.tymed {
                TYMED_ISTREAM => {
                    let stream = medium.handle;
                    let mut st: StatStg = core::mem::zeroed();
                    // IStream::Stat is the thirteenth entry; STATFLAG_NONAME.
                    let hr = method::<unsafe extern "system" fn(*mut c_void, *mut StatStg, u32) -> Hresult>(
                        stream, 12,
                    )(stream, &mut st, 1);
                    let size = (hr >= 0).then_some(st.size);
                    Ok(VirtualStream {
                        reader: Box::new(StreamReader(Bytes::Stream(medium))),
                        size,
                    })
                }
                TYMED_HGLOBAL => {
                    let size = GlobalSize(medium.handle);
                    let at = GlobalLock(medium.handle).cast::<u8>();
                    let bytes = if at.is_null() {
                        Vec::new()
                    } else {
                        let v = core::slice::from_raw_parts(at, size).to_vec();
                        GlobalUnlock(medium.handle);
                        v
                    };
                    ReleaseStgMedium(&mut medium);
                    let size = Some(bytes.len() as u64);
                    Ok(VirtualStream {
                        reader: Box::new(StreamReader(Bytes::Memory(std::io::Cursor::new(bytes)))),
                        size,
                    })
                }
                _ => {
                    ReleaseStgMedium(&mut medium);
                    Err("unsupported medium".into())
                }
            }
        }
    }

    fn end(&mut self, ok: bool) {
        // SAFETY: the objects `begin` made, on the same thread.
        unsafe {
            if self.data != 0 {
                if ok {
                    self.report(DROPEFFECT_COPY);
                }
                if self.asynch != 0 {
                    let a = self.asynch as *mut c_void;
                    // IDataObjectAsyncCapability::EndOperation.
                    method::<unsafe extern "system" fn(*mut c_void, Hresult, *mut c_void, u32) -> Hresult>(
                        a, 7,
                    )(
                        a,
                        if ok { S_OK } else { E_FAIL },
                        null_mut(),
                        if ok { DROPEFFECT_COPY } else { DROPEFFECT_NONE },
                    );
                    release(a);
                    self.asynch = 0;
                }
                release(self.data as *mut c_void);
                self.data = 0;
            }
            if self.inited {
                CoUninitialize();
                self.inited = false;
            }
        }
    }
}

impl Drop for Source {
    /// A drop that was never imported (declined, refused): the marshaled
    /// reference is given back, so the other program can free its object.
    fn drop(&mut self) {
        // SAFETY: the stream made by `Source::new`, still unconsumed.
        unsafe {
            if self.carrier != 0 {
                let stream = self.carrier as *mut c_void;
                CoReleaseMarshalData(stream);
                release(stream);
                self.carrier = 0;
            }
            if self.asynch != 0 {
                release(self.asynch as *mut c_void);
            }
            if self.data != 0 {
                release(self.data as *mut c_void);
            }
        }
    }
}

/// A panic inside a drop target call: the log says it (it would otherwise
/// show only as the "no" cursor) and the drag is refused.
fn failed() -> Hresult {
    dlog("internal error in the drop target (a panic): the drag is refused");
    E_FAIL
}

// ---- the drop target ----------------------------------------------------------

#[repr(C)]
struct TargetVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    enter: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, Point, *mut u32) -> Hresult,
    over: unsafe extern "system" fn(*mut c_void, u32, Point, *mut u32) -> Hresult,
    leave: unsafe extern "system" fn(*mut c_void) -> Hresult,
    drop: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, Point, *mut u32) -> Hresult,
}

static TARGET_VTBL: TargetVtbl = TargetVtbl {
    query: t_query,
    add_ref: t_add_ref,
    release: t_release,
    enter: t_enter,
    over: t_over,
    leave: t_leave,
    drop: t_drop,
};

/// What a drag over a window may do now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// The cursor says no.
    Refuse,
    /// The files go into the open volume.
    Import,
    /// A disk image is opened.
    Open,
}

#[repr(C)]
struct Target {
    vtbl: &'static TargetVtbl,
    refs: Cell<u32>,
    plan: Cell<Plan>,
}

/// Makes `hwnd` take drops (the program's windows call this once each).
pub fn register(hwnd: HWND) -> bool {
    let target = Box::into_raw(Box::new(Target {
        vtbl: &TARGET_VTBL,
        refs: Cell::new(1),
        plan: Cell::new(Plan::Refuse),
    }))
    .cast::<c_void>();
    // SAFETY: OLE is started on this thread; it keeps its own reference.
    unsafe {
        let hr = RegisterDragDrop(hwnd, target);
        if hr < 0 {
            dlog(&format!("drop target not registered: 0x{:08X}", hr as u32));
        }
        t_release(target);
        hr >= 0
    }
}

/// The window no longer takes drops.
pub fn revoke(hwnd: HWND) {
    // SAFETY: a window of this thread.
    unsafe { RevokeDragDrop(hwnd) };
}

unsafe fn target<'a>(this: *mut c_void) -> &'a Target {
    &*this.cast::<Target>()
}

com_query!(t_query, t_add_ref, IID_IDROPTARGET);
com_refs!(Target, t_add_ref, t_release);

/// Whether the program can take this drag in its present state, and the
/// reason in a few words (for the log: never a name or a path). The status
/// line also says why not. `seen` is what the source answered, if it did.
fn plan_for(seen: Option<&Seen>) -> (Plan, &'static str) {
    let Some(seen) = seen else {
        return (Plan::Refuse, "the source did not answer");
    };
    let kind = seen.offer;
    if kind == Offer::Nothing {
        return (Plan::Refuse, "the source offers neither files nor virtual files");
    }
    if appwin::busy() {
        appwin::explain_wait();
        return (Plan::Refuse, "a job is running");
    }
    let mode = match kind {
        Offer::Files => match &seen.paths {
            Some(paths) if !paths.is_empty() => appwin::drop_mode(Some(paths)),
            Some(_) => return (Plan::Refuse, "the list of files is empty"),
            None => return (Plan::Refuse, "the list of files cannot be read"),
        },
        _ => appwin::drop_mode(None),
    };
    match mode {
        appwin::DropMode::Import => (Plan::Import, "files go into the volume"),
        appwin::DropMode::OpenImage => (Plan::Open, "a disk image is opened"),
        appwin::DropMode::Refused => {
            appwin::with_app(|app| app.status = app.ui.lang.tr("ui.drop_need_write"));
            appwin::status_refresh();
            (Plan::Refuse, "no volume open in write mode on the home page")
        }
    }
}

fn offer_name(o: Offer) -> &'static str {
    match o {
        Offer::Nothing => "nothing",
        Offer::Files => "files",
        Offer::Virtual => "virtual files",
    }
}

/// The effect for the cursor at `pt`; highlights the folder row under it.
unsafe fn feel(t: &Target, pt: Point, effect: *mut u32) -> Hresult {
    if effect.is_null() {
        return E_POINTER;
    }
    let plan = t.plan.get();
    // A copy is all the program does: a source that allows no copy gets the
    // "no" cursor.
    let ok = plan != Plan::Refuse && *effect & DROPEFFECT_COPY != 0;
    crate::filelist::drop_hover(pt.x, pt.y, ok && plan == Plan::Import);
    *effect = if ok { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
    S_OK
}

unsafe extern "system" fn t_enter(
    this: *mut c_void,
    data: *mut c_void,
    _keys: u32,
    pt: Point,
    effect: *mut u32,
) -> Hresult {
    catch_unwind(AssertUnwindSafe(|| {
        // First thing, before the source is asked anything: if the line after
        // this one never shows, reading the source's data is what hangs.
        dlog("enter: a drag arrived, reading what it offers");
        let t = target(this);
        // Entries dragged out of this very window and let go over it: nothing.
        let own = crate::dragout::dragging();
        let seen =
            if data.is_null() || own { None } else { in_time(data, ENTER_WAIT_MS, look) };
        let (plan, why) = if data.is_null() {
            (Plan::Refuse, "no data object")
        } else if own {
            (Plan::Refuse, "the drag comes from this program")
        } else {
            plan_for(seen.as_ref())
        };
        t.plan.set(plan);
        // One line per drag: what it offers, what the source allows, and the
        // decision with its reason.
        let (open, writing, home) = appwin::drop_state();
        dlog(&format!(
            "enter: offers {}, source allows 0x{:X}, volume open {open}, write on {writing}, home page {home}: {} ({why})",
            offer_name(seen.as_ref().map_or(Offer::Nothing, |s| s.offer)),
            if effect.is_null() { 0 } else { *effect },
            match plan {
                Plan::Refuse => "refused",
                Plan::Import => "import",
                Plan::Open => "open image",
            },
        ));
        feel(t, pt, effect)
    }))
    .unwrap_or_else(|_| failed())
}

unsafe extern "system" fn t_over(
    this: *mut c_void,
    _keys: u32,
    pt: Point,
    effect: *mut u32,
) -> Hresult {
    catch_unwind(AssertUnwindSafe(|| feel(target(this), pt, effect))).unwrap_or_else(|_| failed())
}

unsafe extern "system" fn t_leave(this: *mut c_void) -> Hresult {
    target(this).plan.set(Plan::Refuse);
    dlog("left without a drop");
    crate::filelist::drop_end();
    S_OK
}

unsafe extern "system" fn t_drop(
    this: *mut c_void,
    data: *mut c_void,
    _keys: u32,
    pt: Point,
    effect: *mut u32,
) -> Hresult {
    if effect.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let t = target(this);
        let folder = crate::filelist::drop_hover(pt.x, pt.y, false);
        crate::filelist::drop_end();
        t.plan.set(Plan::Refuse);
        let allowed = *effect & DROPEFFECT_COPY != 0;
        *effect = DROPEFFECT_NONE;
        if data.is_null() || !allowed {
            dlog(&format!("drop ignored: data {}, copy allowed {allowed}", !data.is_null()));
            return S_OK;
        }
        if crate::dragout::dragging() {
            dlog("drop refused: the drag comes from this program");
            return S_OK;
        }
        // asked again: a source may give the real files only now
        let seen = in_time(data, DROP_WAIT_MS, look);
        let (plan, why) = plan_for(seen.as_ref());
        if plan == Plan::Refuse {
            dlog(&format!("drop refused: {why}"));
        }
        let cwd = appwin::with_app(|app| app.current_path());
        // Only a folder row of the list is a destination; anywhere else the
        // folder on screen receives the files.
        let dest = folder
            .filter(|_| plan == Plan::Import)
            .map(|name| rawfscore::app::join_path(&cwd, &name));
        let (offered, paths) = seen.map_or((Offer::Nothing, None), |s| (s.offer, s.paths));
        let taken = match (plan, offered) {
            (Plan::Refuse, _) => false,
            (_, Offer::Files) => paths.is_some_and(|paths| post(Dropped::Files(paths, dest))),
            (Plan::Import, Offer::Virtual) => {
                let entries = in_time(data, DROP_WAIT_MS, virtual_entries).unwrap_or_default();
                match Source::new(data).filter(|_| !entries.is_empty()) {
                    Some(source) => post(Dropped::Virtual(VirtualImport {
                        entries,
                        dest: dest.unwrap_or(cwd),
                        source: Box::new(source),
                    })),
                    None => false,
                }
            }
            // a plan to open is only ever made for files, handled above
            (Plan::Open, Offer::Virtual | Offer::Nothing) | (Plan::Import, Offer::Nothing) => false,
        };
        dlog(&format!("drop taken: {taken}"));
        if taken {
            *effect = DROPEFFECT_COPY;
        }
        S_OK
    }))
    .unwrap_or_else(|_| failed())
}

#[cfg(test)]
mod test {
    use super::*;

    /// One FILEDESCRIPTORW with the given flags, attributes, size and name.
    fn descriptor(flags: u32, attributes: u32, size: u64, name: &str) -> Vec<u8> {
        let mut d = vec![0u8; 592];
        d[0..4].copy_from_slice(&flags.to_le_bytes());
        d[36..40].copy_from_slice(&attributes.to_le_bytes());
        d[64..68].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
        d[68..72].copy_from_slice(&(size as u32).to_le_bytes());
        for (i, c) in name.encode_utf16().enumerate() {
            d[72 + i * 2..74 + i * 2].copy_from_slice(&c.to_le_bytes());
        }
        d
    }

    #[test]
    fn the_group_lists_folders_files_and_sizes() {
        let mut block = 3u32.to_le_bytes().to_vec();
        block.extend(descriptor(FD_ATTRIBUTES, FILE_ATTRIBUTE_DIRECTORY, 0, "dir"));
        block.extend(descriptor(
            FD_ATTRIBUTES | FD_FILESIZE,
            0x80,
            (5 << 32) | 7,
            "dir\\a.txt",
        ));
        block.extend(descriptor(0, 0, 9, "b.bin"));
        let list = parse_group(&block, true);
        assert_eq!(list.len(), 3);
        assert!(list[0].is_dir && list[0].path == "dir" && list[0].size.is_none());
        assert!(!list[1].is_dir && list[1].index == 1);
        assert_eq!(list[1].size, Some((5 << 32) | 7));
        // No FD_FILESIZE: the size is unknown, not what the field holds.
        assert!(list[2].size.is_none() && !list[2].is_dir && list[2].path == "b.bin");
        assert_eq!(top_names(&list), vec!["dir".to_string(), "b.bin".to_string()]);
    }

    #[test]
    fn a_count_larger_than_the_block_is_clamped() {
        let mut block = u32::MAX.to_le_bytes().to_vec();
        block.extend(descriptor(0, 0, 1, "x"));
        assert_eq!(parse_group(&block, true).len(), 1);
        assert!(parse_group(&[1, 0], true).is_empty());
        assert!(parse_group(&[], true).is_empty());
    }
}
