//! disk — user-mode access to disks, partitions and image files (no driver).
//!
//! Everything here uses only `std`. On Windows, `FileSource` opens paths like
//! `\\.\PHYSICALDRIVE<n>` (whole disk, requires Administrator) and `\\.\D:`
//! (raw volume); on Linux, `/dev/sdX`, `/dev/nvme*` or any image file. Reads
//! and writes are positional (`pread`/`pwrite`) and stateless.
//!
//! Windows only transfers whole, sector aligned blocks to and from raw
//! devices, so on them reads go through an aligned bounce buffer and writes
//! are read-modify-write of the surrounding blocks.

#[path = "disk_gpt.rs"]
pub mod gpt;
#[path = "disk_probe.rs"]
pub mod probe;

use crate::sync_util::unpoisoned;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};

/// Alignment of device transfers: a multiple of 512 and of 4096 byte sectors.
const ALIGN: usize = 4096;
/// Largest single device transfer.
const MAX_CHUNK: usize = 1 << 20;
/// Size of the blocks the read cache keeps. Small reads of a device (the
/// metadata of a folder: inodes, directory blocks) land close to each other,
/// and a disk takes about as long to give 64 KiB as 4 KiB.
const CACHE_CHUNK: usize = 64 * 1024;
/// Blocks kept at most: 64 MiB.
const CACHE_SLOTS: usize = 1024;

struct Slot {
    key: u64,
    chunk: u64,
    data: std::sync::Arc<Vec<u8>>,
}

/// Blocks read from read-only devices, shared by every handle of the program
/// (a listing on its own handle finds what another one already read). The
/// key is path and position only: what another program writes to a device
/// being read here is not seen until the cache is cleared.
static READ_CACHE: std::sync::Mutex<Vec<Option<Slot>>> = std::sync::Mutex::new(Vec::new());

fn cache_lock() -> std::sync::MutexGuard<'static, Vec<Option<Slot>>> {
    let mut g = unpoisoned(&READ_CACHE);
    if g.is_empty() {
        g.resize_with(CACHE_SLOTS, || None);
    }
    g
}

/// Forgets every block read so far. Called when a volume is opened again and
/// by every write, so a read never returns what was already replaced.
pub fn clear_read_cache() {
    let mut g = unpoisoned(&READ_CACHE);
    // A block that another thread is reading right now was asked for before this clearing.
    CACHE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    g.clear();
}

/// Counts the clearings of the cache: a block read before one of them is not kept.
static CACHE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Clears the cache again when a write is over, whatever way it ends: a read that started
/// while the write ran may have seen the old bytes.
struct ClearAfterWrite;

impl Drop for ClearAfterWrite {
    fn drop(&mut self) {
        clear_read_cache();
    }
}

fn path_key(path: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    // two names that differ in case are two files where the system says so
    if cfg!(windows) {
        path.trim().to_ascii_lowercase().hash(&mut h);
    } else {
        path.trim().hash(&mut h);
    }
    h.finish()
}

fn slot_of(key: u64, chunk: u64) -> usize {
    ((key ^ chunk.wrapping_mul(0x9E37_79B9_7F4A_7C15)) % CACHE_SLOTS as u64) as usize
}

/// True for paths that name a disk or volume instead of a file.
pub fn is_device_path(path: &str) -> bool {
    let p = path.trim().replace('/', "\\");
    // `\\?\D:\` and `\\?\D:` name the same volume
    let p = p.trim_end_matches('\\');
    if let Some(rest) = p.strip_prefix("\\\\.\\") {
        return !rest.is_empty();
    }
    if let Some(rest) = p.strip_prefix("\\\\?\\") {
        let r = rest.to_ascii_lowercase();
        return r.starts_with("physicaldrive")
            || r.starts_with("globalroot")
            || (r.starts_with("volume{") && r.trim_end_matches('\\').ends_with('}'))
            || (r.len() == 2 && r.ends_with(':'));
    }
    cfg!(unix) && path.starts_with("/dev/")
}

/// Opens a file or a device for writing (`write`) or only reading, in this
/// very process. A device is also made ready for writing: Windows must not
/// stand in the way (extended I/O, and the lock of a volume on this very
/// handle). This is what the elevated helper does for the program.
pub fn open_device_direct(path: &str, write: bool) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(write)
        .open(path)?;
    if write && is_device_path(path) {
        crate::volume_lock::prepare_write_handle(&file, path)?;
    }
    Ok(file)
}

/// The text of a NUL-padded field.
pub(crate) fn nul_text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Cuts `len` bytes starting at `start` at every multiple of `chunk` (which
/// is not 0): where each piece begins and which part of the buffer it is. The
/// striped, raid and snapshot mappings all step through a request this way.
pub(crate) fn chunk_pieces(start: u64, len: usize, chunk: u64) -> impl Iterator<Item = (u64, std::ops::Range<usize>)> {
    let mut done = 0usize;
    core::iter::from_fn(move || {
        if done >= len {
            return None;
        }
        let at = start + done as u64;
        let take = usize::try_from(chunk - at % chunk).unwrap_or(usize::MAX).min(len - done);
        let piece = (at, done..done + take);
        done += take;
        Some(piece)
    })
}

/// Reads exactly `buf.len()` bytes at `offset`; a source that ends first is
/// an `UnexpectedEof` error.
pub fn read_exact_at(src: &dyn DiskSource, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = src.read_at(offset.saturating_add(done as u64), &mut buf[done..])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

/// Writes all of `buf` at `offset`; a source that takes nothing is a
/// "short write" error.
pub fn write_all_at(src: &dyn DiskSource, offset: u64, buf: &[u8]) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = src.write_at(offset.saturating_add(done as u64), &buf[done..])?;
        if n == 0 {
            return Err(io::Error::other("short write"));
        }
        done += n;
    }
    Ok(())
}

/// Data source addressable by absolute offset.
pub trait DiskSource: Send {
    /// Reads up to `buf.len()` bytes at `offset`; returns the total read (0 = EOF).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Writes `buf` at `offset`; returns the total written.
    /// Read-only sources return a permission error.
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "source opened read-only",
        ))
    }

    /// Pushes what was written down to the medium.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    /// Total source size in bytes.
    fn size(&self) -> io::Result<u64>;
}

/// Bytes written to any source since the program started (for progress).
pub static DEVICE_WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Regular file, disk image or raw device.
pub struct FileSource {
    file: File,
    len: u64,
    writable: bool,
    device: bool,
    /// Held while the blocks around a device write are read, patched and
    /// written back: two writers of one block must not undo each other. It
    /// is the only lock taken there.
    rmw: std::sync::Mutex<()>,
    /// Identifies the path in the read cache.
    key: u64,
    /// Small reads go through the read cache (read-only devices).
    cached: bool,
    /// The parts of a split image (`x.img.001`, `x.img.002`, ...) read as
    /// one source; empty for everything else.
    parts: Vec<crate::imaging::SplitPart>,
    /// The disk inside an image container (VHD, QCOW2, ...), when the file is
    /// one; every read and write goes to it.
    container: Option<Box<dyn crate::container::Container>>,
}

/// Whether opening a device may stop to ask for Administrator rights.
#[derive(Clone, Copy, PartialEq)]
enum Blocking {
    Ask,
    Skip,
}

impl FileSource {
    /// Opens in read-only mode.
    pub fn open(path: &str) -> io::Result<FileSource> {
        Self::open_as(path, Blocking::Ask)
    }

    /// Opens in read-only mode without ever asking for Administrator rights:
    /// a device is read through the helper only if it already runs (the scan
    /// of the disks).
    pub fn open_quiet(path: &str) -> io::Result<FileSource> {
        Self::open_as(path, Blocking::Skip)
    }

    fn open_as(path: &str, blocking: Blocking) -> io::Result<FileSource> {
        let ask = blocking == Blocking::Ask;
        if let Some(parts) = crate::imaging::open_split(path)? {
            return Ok(FileSource {
                rmw: Default::default(),
                file: crate::imaging::split_first(&parts)?,
                len: crate::imaging::split_len(&parts),
                writable: false,
                device: false,
                key: path_key(path),
                cached: false,
                parts,
                container: None,
            });
        }
        if let Some(c) = crate::container::open(path, false)? {
            return Self::from_container(path, c, false);
        }
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if ask => crate::broker::open_device(path, false, e)?,
            Err(e) => crate::broker::open_device_quiet(path, e)?,
        };
        finish(file, false, is_device_path(path), path_key(path))
    }

    /// A source over the disk inside an image container.
    fn from_container(
        path: &str,
        c: Box<dyn crate::container::Container>,
        writable: bool,
    ) -> io::Result<FileSource> {
        // A folder (a sparse bundle) cannot be opened as a file everywhere;
        // the handle is never used for a container, so a file of the folder stands in.
        let file = File::open(path)
            .or_else(|_| File::open(std::path::Path::new(path).join("Info.plist")))
            .or_else(|_| File::open(std::path::Path::new(path).join(crate::container::PARALLELS_DESCRIPTOR)))?;
        Ok(FileSource {
            rmw: Default::default(),
            file,
            len: c.size(),
            writable,
            device: false,
            key: path_key(path),
            cached: false,
            parts: Vec::new(),
            container: Some(c),
        })
    }

    /// The format of the image container this source reads, `None` for a raw
    /// image, a split image or a device.
    pub fn container_format(&self) -> Option<String> {
        self.container.as_ref().map(|c| c.format())
    }

    /// Opens in read + write mode (required to write to the filesystem).
    /// On Windows this requires Administrator privileges for raw disks.
    pub fn open_rw(path: &str) -> io::Result<FileSource> {
        if crate::imaging::split_set(path).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a split image is read-only",
            ));
        }
        if let Some(c) = crate::container::open(path, true)? {
            return Self::from_container(path, c, true);
        }
        let file = open_device_direct(path, true).or_else(|e| {
            // Through the helper, which also prepares the handle for writing.
            crate::broker::open_device(path, true, e)
        })?;
        finish(file, true, is_device_path(path), path_key(path))
    }

    /// Turns the read cache on or off for this handle (on by default for
    /// read-only devices). Only reads of up to 64 KiB use it.
    #[must_use]
    #[cfg(any(test, feature = "testing"))]
    pub fn cached(mut self, on: bool) -> FileSource {
        self.cached = on && !self.writable;
        self
    }

    /// One 64 KiB block of the source, from the cache or read now.
    fn chunk(&self, chunk: u64) -> io::Result<std::sync::Arc<Vec<u8>>> {
        let slot = slot_of(self.key, chunk);
        if let Some(s) = cache_lock()[slot].as_ref()
            && s.key == self.key && s.chunk == chunk {
                return Ok(s.data.clone());
            }
        let start = chunk * CACHE_CHUNK as u64;
        let n = (CACHE_CHUNK as u64).min(self.len.saturating_sub(start)) as usize;
        let mut data = vec![0u8; n];
        let generation = CACHE_GENERATION.load(std::sync::atomic::Ordering::SeqCst);
        let got = self.read_plain(start, &mut data)?;
        data.truncate(got);
        let data = std::sync::Arc::new(data);
        if got == n && n > 0 {
            let mut cache = cache_lock();
            // Kept only when no write cleared the cache while this block was being read.
            if CACHE_GENERATION.load(std::sync::atomic::Ordering::SeqCst) == generation {
                cache[slot] = Some(Slot {
                    key: self.key,
                    chunk,
                    data: data.clone(),
                });
            }
        }
        Ok(data)
    }

    /// A small read served from 64 KiB blocks.
    fn read_cached(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = (buf.len() as u64).min(self.len.saturating_sub(offset)) as usize;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let within = (pos % CACHE_CHUNK as u64) as usize;
            let data = self.chunk(pos / CACHE_CHUNK as u64)?;
            if within >= data.len() {
                break;
            }
            let take = (want - done).min(data.len() - within);
            buf[done..done + take].copy_from_slice(&data[within..within + take]);
            done += take;
            if data.len() < CACHE_CHUNK {
                break;
            }
        }
        Ok(done)
    }

    /// Returns whether the source accepts writes.
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// The aligned transfer that covers the start of `remaining` bytes at
    /// `pos`: (where it starts, bytes to skip in it, bytes of the caller it
    /// holds, its length). The device size is a whole number of sectors, so
    /// clamping to it keeps the length valid at the very end of the disk.
    fn aligned_span(&self, pos: u64, remaining: usize) -> (u64, usize, usize, usize) {
        let skip = (pos % ALIGN as u64) as usize;
        let start = pos - skip as u64;
        let take = remaining.min(MAX_CHUNK - skip);
        let end = (start + (skip + take).next_multiple_of(ALIGN) as u64).min(self.len);
        (start, skip, take, (end - start) as usize)
    }

    /// Reads from a disk or volume: the transfer starts, ends and lands on
    /// aligned boundaries, whatever range the caller asked for.
    fn read_device(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = (buf.len() as u64).min(self.len.saturating_sub(offset)) as usize;
        let mut done = 0usize;
        while done < want {
            let (start, skip, take, n) = self.aligned_span(offset + done as u64, want - done);
            let (mut raw, lead) = aligned_buffer(n);
            let block = &mut raw[lead..lead + n];
            let got = read_once(&self.file, start, block)?;
            if got <= skip {
                break;
            }
            let copy = take.min(got - skip);
            buf[done..done + copy].copy_from_slice(&block[skip..skip + copy]);
            done += copy;
            if got < n {
                break;
            }
        }
        Ok(done)
    }

    /// Writes to a disk or volume: the blocks around the range are read,
    /// patched and written back whole. The caller (`write_at`) has checked
    /// that the range is inside the device.
    fn write_device(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let short = || io::Error::new(io::ErrorKind::UnexpectedEof, "short device transfer");
        let mut done = 0usize;
        while done < buf.len() {
            // one piece at a time: a device that hangs holds only its own
            let _one_writer = unpoisoned(&self.rmw);
            let (start, skip, take, n) = self.aligned_span(offset + done as u64, buf.len() - done);
            let (mut raw, lead) = aligned_buffer(n);
            let block = &mut raw[lead..lead + n];
            if (skip != 0 || take != n) && read_once(&self.file, start, block)? != n {
                return Err(short());
            }
            block[skip..skip + take].copy_from_slice(&buf[done..done + take]);
            if write_once(&self.file, start, block)? != n {
                return Err(short());
            }
            done += take;
        }
        Ok(done)
    }
}

/// A zeroed buffer of `n` bytes and the offset in it where an aligned
/// stretch of that length begins.
fn aligned_buffer(n: usize) -> (Vec<u8>, usize) {
    let raw = vec![0u8; n + ALIGN - 1];
    let lead = (ALIGN - raw.as_ptr() as usize % ALIGN) % ALIGN;
    (raw, lead)
}

fn finish(file: File, writable: bool, device_path: bool, key: u64) -> io::Result<FileSource> {
    // `File::metadata` (GetFileInformationByHandle) is rejected by raw disk
    // device objects on Windows: device objects do not answer
    // IRP_MJ_QUERY_INFORMATION and the query fails with
    // ERROR_INVALID_FUNCTION ("Incorrect function", os error 1) — the same
    // wall Python hit (CPython bpo-25639). So the metadata size is only the
    // first attempt; device handles report their size through
    // IOCTL_DISK_GET_LENGTH_INFO instead, and seeking is the last resort.
    let mut len = file.metadata().map(|m| m.len()).unwrap_or(0);
    // Only devices answer the length IOCTL: it also catches a device reached
    // through a name `is_device_path` does not know.
    let ioctl_len = device_length(&file);
    let device = device_path || ioctl_len.is_some();
    if len == 0 {
        len = ioctl_len.unwrap_or(0);
    }
    if len == 0 {
        len = (&file).seek(SeekFrom::End(0))?;
        (&file).seek(SeekFrom::Start(0))?;
    }
    Ok(FileSource {
        rmw: Default::default(),
        file,
        len,
        writable,
        device,
        key,
        cached: device && !writable,
        parts: Vec::new(),
        container: None,
    })
}

/// Size of a whole disk or volume through `IOCTL_DISK_GET_LENGTH_INFO`,
/// which disk and volume handles always support even where metadata
/// queries fail. `None` when the handle is not a device (regular files)
/// or the request fails.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn device_length(file: &File) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    // CTL_CODE(IOCTL_DISK_BASE = 0x00000007, 0x0000, METHOD_BUFFERED,
    // FILE_ANY_ACCESS) — stable Win32 value, defined here so the call does
    // not depend on the generated crate exporting that exact name.
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    #[repr(C)]
    struct LengthInformation {
        /// LARGE_INTEGER: size of the disk or volume, in bytes.
        length: i64,
    }

    let mut out = LengthInformation { length: 0 };
    let mut returned: u32 = 0;
    // SAFETY: `out` outlives the call and its exact size is passed;
    // `returned` receives the byte count. The handle is the open File's
    // own handle; the request only reports the length, no data moves.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle().cast::<core::ffi::c_void>(),
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null(),
            0,
            (&mut out as *mut LengthInformation).cast::<core::ffi::c_void>(),
            size_of_val(&out) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || out.length <= 0 {
        None
    } else {
        Some(out.length as u64)
    }
}

#[cfg(not(windows))]
fn device_length(_file: &File) -> Option<u64> {
    None
}

/// Make, model and bus type of the disk behind `handle`
/// (`IOCTL_STORAGE_QUERY_PROPERTY`); the serial number is never read. `None`
/// when the system does not say.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(crate) fn storage_descriptor(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<(String, usize)> {
    use windows_sys::Win32::System::IO::DeviceIoControl;

    // CTL_CODE(IOCTL_STORAGE_BASE = 0x2D, 0x500, METHOD_BUFFERED, FILE_ANY_ACCESS).
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    // StorageDeviceProperty, PropertyStandardQuery, one spare byte.
    let query = [0u8; 12];
    let mut out = [0u8; 1024];
    let mut returned: u32 = 0;
    // SAFETY: both buffers outlive the call and their exact sizes are passed;
    // the handle is the caller's and the request moves no data.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr().cast(),
            query.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    let returned = (returned as usize).min(out.len());
    if ok == 0 || returned < 32 {
        return None;
    }
    let word = |at: usize| u32::from_le_bytes([out[at], out[at + 1], out[at + 2], out[at + 3]]) as usize;
    // STORAGE_DEVICE_DESCRIPTOR: vendor at 12, product at 16 (offsets of
    // NUL-terminated strings in the buffer), bus type at 28.
    let text = |offset: usize| -> String {
        if offset == 0 || offset >= returned {
            return String::new();
        }
        let end = out[offset..returned].iter().position(|&b| b == 0).map_or(returned, |n| offset + n);
        String::from_utf8_lossy(&out[offset..end]).trim().to_string()
    };
    let name = format!("{} {}", text(word(12)), text(word(16)));
    Some((name.split_whitespace().collect::<Vec<_>>().join(" "), word(28)))
}

/// What kind of disk it is, for the log.
#[cfg(windows)]
fn device_model(file: &File) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    let (name, bus) = storage_descriptor(file.as_raw_handle().cast::<core::ffi::c_void>())?;
    let bus = match bus {
        1 => "SCSI",
        3 => "ATA",
        7 => "USB",
        8 => "RAID",
        0xA => "SAS",
        0xB => "SATA",
        0xC => "SD",
        0xD => "MMC",
        0x11 => "NVMe",
        _ => "other bus",
    };
    Some(if name.is_empty() { bus.to_string() } else { format!("{name} ({bus})") })
}

#[cfg(not(windows))]
fn device_model(_file: &File) -> Option<String> {
    None
}

impl FileSource {
    /// What kind of disk this is (vendor, product, bus), for the log; `None`
    /// for an image file or when the system does not say.
    pub fn describe_device(&self) -> Option<String> {
        self.device.then(|| device_model(&self.file)).flatten()
    }

    /// A read straight from the file or device.
    fn read_plain(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(c) = &self.container {
            return c.read_at(offset, buf);
        }
        if !self.parts.is_empty() {
            return crate::imaging::read_split(&self.parts, offset, buf);
        }
        if self.device {
            return self.read_device(offset, buf);
        }
        let mut total = 0usize;
        loop {
            let n = read_once(&self.file, offset.saturating_add(total as u64), &mut buf[total..])?;
            total += n;
            if n == 0 || total == buf.len() {
                break;
            }
        }
        Ok(total)
    }
}

impl DiskSource for FileSource {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.cached && !buf.is_empty() && buf.len() <= CACHE_CHUNK {
            return self.read_cached(offset, buf);
        }
        self.read_plain(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        // Whatever other handles read before is about to be out of date.
        clear_read_cache();
        let _clear_again = ClearAfterWrite;
        if let Some(c) = &self.container {
            if !self.writable {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "source opened read-only",
                ));
            }
            let n = c.write_at(offset, buf)?;
            DEVICE_WRITTEN.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            return Ok(n);
        }
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "source opened read-only",
            ));
        }
        if self.device && (offset > self.len || buf.len() as u64 > self.len - offset) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write past the end of the device",
            ));
        }
        // In slices, so the progress moves inside a large transfer.
        let mut total = 0usize;
        for part in buf.chunks(MAX_CHUNK) {
            let at = offset.saturating_add(total as u64);
            let n = if self.device {
                self.write_device(at, part)?
            } else {
                let mut n = 0usize;
                while n < part.len() {
                    let k = write_once(&self.file, at + n as u64, &part[n..])?;
                    if k == 0 {
                        break;
                    }
                    n += k;
                }
                n
            };
            total += n;
            DEVICE_WRITTEN.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            if n < part.len() {
                break;
            }
        }
        Ok(total)
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        if let Some(c) = &self.container {
            return c.flush();
        }
        let result = self.file.sync_data();
        // Some device stacks reject the flush request; the transfers to a raw
        // device do not go through the file cache anyway.
        if self.device { Ok(()) } else { result }
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.len)
    }
}

#[cfg(unix)]
pub(crate) fn read_once(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
pub(crate) fn read_once(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(unix)]
pub(crate) fn write_once(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

#[cfg(windows)]
pub(crate) fn write_once(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(buf, offset)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn read_once(_file: &File, _offset: u64, _buf: &mut [u8]) -> io::Result<usize> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "platform without positional read support",
    ))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn write_once(_file: &File, _offset: u64, _buf: &[u8]) -> io::Result<usize> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "platform without positional write support",
    ))
}

/// `N` bytes at `o`; panics when they are not there (callers check lengths).
fn take<const N: usize>(b: &[u8], o: usize) -> [u8; N] {
    let mut a = [0u8; N];
    a.copy_from_slice(&b[o..o + N]);
    a
}

/// The first `N` of `b`, which the caller knows to be there.
pub(crate) fn first<T: Copy + Default, const N: usize>(b: &[T]) -> [T; N] {
    let mut out = [T::default(); N];
    out.copy_from_slice(&b[..N]);
    out
}

/// Lays the part of block `n` (`unit` bytes, holding `data`) that `buf`, read
/// at `from`, covers into it: how a journal shows what is not written yet.
pub(crate) fn lay_block(unit: u64, n: u64, data: &[u8], from: u64, buf: &mut [u8]) {
    let start = n * unit;
    let lo = start.max(from);
    let hi = (start + unit).min(from + buf.len() as u64);
    if lo < hi {
        buf[(lo - from) as usize..(hi - from) as usize]
            .copy_from_slice(&data[(lo - start) as usize..(hi - start) as usize]);
    }
}

/// The sector every format here counts in, and the same as a length.
pub const SECTOR: u64 = 512;
pub const SECTOR_LEN: usize = SECTOR as usize;

/// Writes `v` at `at` (the caller has checked the room).
pub fn put_le16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

/// Writes `v` at `at` (the caller has checked the room).
pub fn put_le32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Writes `v` at `at` (the caller has checked the room).
pub fn put_le64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Writes `v` at `at` (the caller has checked the room).
pub fn put_be16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_be_bytes());
}

/// Writes `v` at `at` (the caller has checked the room).
pub fn put_be32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Writes `v` at `at` (the caller has checked the room).
pub fn put_be64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_be_bytes());
}

/// Little-endian reads at an offset (the partition tables and probes).
pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(take(b, o))
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(take(b, o))
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(take(b, o))
}

/// Big-endian reads at an offset.
pub(crate) fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes(take(b, o))
}

pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(take(b, o))
}

pub(crate) fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(take(b, o))
}

/// Lenient reads for untrusted headers: out of range yields 0 instead of a panic.
pub(crate) mod lax {
    /// `N` bytes at `o`, or zeros when they are not there.
    fn peek<const N: usize>(b: &[u8], o: usize) -> [u8; N] {
        o.checked_add(N)
            .and_then(|end| b.get(o..end))
            .and_then(|s| s.try_into().ok())
            .unwrap_or([0; N])
    }

    pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
        u16::from_le_bytes(peek(b, o))
    }

    pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(peek(b, o))
    }

    pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(peek(b, o))
    }

    pub(crate) fn be16(b: &[u8], o: usize) -> u16 {
        u16::from_be_bytes(peek(b, o))
    }

    pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes(peek(b, o))
    }

    pub(crate) fn be64(b: &[u8], o: usize) -> u64 {
        u64::from_be_bytes(peek(b, o))
    }
}
