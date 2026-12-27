//! Disk image containers: a file that holds a disk inside another format
//! (VHD, VHDX, VMDK, QCOW2, VDI, Parallels, DMG, E01, AFF, AFF4, sparse bundles). Each
//! format lives in its own file and hands the rest of the program a flat
//! disk: [`Container`] reads and (where the format is meant to be changed)
//! writes bytes of the disk as the guest sees them. A plain raw image is not
//! a container: when no format claims the file, it is read as it is.
//!
//! Adding a format: fill in the `PROBE` of its file; the list below is the
//! only place that names them.

use std::io;
use std::path::Path;

// How VHD, VDI and VHDX place a new block, so that a stop at any point leaves a
// disk that opens: (1) the file grows; (2) the block (and its bits) is written
// and flushed; (3) only then the table entry that points at it. The space counts
// as taken from step 1 on, so a later failure never hands it out twice.

/// Sorts the places in use and says whether two of them share room; `at` gives
/// where each one starts and how long it is.
pub(crate) fn any_overlap<T: Copy + Ord>(places: &mut [T], at: impl Fn(T) -> (u64, u64)) -> bool {
    places.sort_unstable();
    places.windows(2).any(|w| {
        let (start, len) = at(w[0]);
        start.saturating_add(len) > at(w[1]).0
    })
}

#[path = "container_aff.rs"]
mod aff;
#[path = "container_aff4.rs"]
mod aff4;
#[path = "container_bzip2.rs"]
pub(crate) mod bzip2;
#[path = "container_dmg.rs"]
mod dmg;
#[path = "container_forensic.rs"]
mod forensic;
#[path = "container_e01.rs"]
mod e01;
#[path = "container_io.rs"]
mod imgio;
#[path = "container_parallels.rs"]
mod parallels;
#[path = "container_qcow2.rs"]
mod qcow2;
#[path = "container_sparse.rs"]
mod sparse;
#[path = "container_vdi.rs"]
mod vdi;
#[path = "container_vhd.rs"]
mod vhd;
#[path = "container_vhdx.rs"]
mod vhdx;
#[path = "container_vmdk.rs"]
mod vmdk;

/// Asks whether the parent disk `.1`, which lives outside the folder of the
/// image `.0`, may be opened. The window sets it; without one the answer is no.
pub static ASK_PARENT: std::sync::OnceLock<fn(&Path, &Path) -> bool> = std::sync::OnceLock::new();

/// A disk inside an image file, seen as a flat range of bytes.
pub trait Container: Send + Sync {
    /// The format and variant, for the log and the messages
    /// (`"VHD (dynamic)"`, `"QCOW2 (with a backing file)"`).
    fn format(&self) -> String;
    /// The size of the disk in bytes.
    fn size(&self) -> u64;
    /// Reads up to `buf.len()` bytes at `offset`; 0 at the end of the disk.
    /// Unallocated areas read as zeros.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    /// Writes all of `buf` at `offset`, allocating what the format needs; a
    /// write that does not end inside the disk is refused whole. Formats that
    /// are read-only by design keep this default.
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<usize> {
        Err(read_only(&self.format()))
    }
    /// Pushes what was written down to the file.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

/// The error of a write to something that was opened without write access.
pub fn opened_read_only(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("{what}: opened read-only"))
}

/// The error of a write to a format that is read-only by design.
pub fn read_only(format: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{format} images are read-only by design"),
    )
}

/// What a write of `len` bytes at `offset` may do on a disk `size` bytes long
/// that was opened writable or not: `len` (0 for an empty write), or the error
/// of a read-only open or of a write that does not end inside the disk.
pub fn write_span(name: &str, writable: bool, size: u64, offset: u64, len: usize) -> io::Result<usize> {
    if !writable {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{name}: the image was opened read-only"),
        ));
    }
    if len == 0 {
        return Ok(0);
    }
    check_span(name, size, offset, len)?;
    Ok(len)
}

/// Checks that `len` bytes at `offset` end inside a disk of `size` bytes.
pub fn check_span(name: &str, size: u64, offset: u64, len: usize) -> io::Result<()> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(past_end(name)),
    }
}

/// How many bytes a read at `offset` can return from a disk of `size`
/// (0 at or past the end).
pub(crate) fn read_len(size: u64, offset: u64, want: usize) -> usize {
    if offset >= size { 0 } else { want.min(usize::try_from(size - offset).unwrap_or(usize::MAX)) }
}

fn past_end(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{name}: write past the end of the disk"))
}

/// A format the program reads.
pub struct Probe {
    /// Name, for the help text and the log.
    pub name: &'static str,
    /// Extensions of the files (lowercase, no dot) the file dialog offers.
    pub extensions: &'static [&'static str],
    /// Whether the format can be written (some variants may still be
    /// read-only; `Container::write_at` says).
    pub writable: bool,
    /// Opens `path` when it is this format: `Ok(None)` when it is not (the
    /// file's own signature decides, not the extension), `Err` when it is
    /// but cannot be read (a missing backing file, a damaged header, a
    /// variant that is not supported: the message names the format).
    pub open: OpenFn,
}

/// What a format's `open` is.
pub type OpenFn = fn(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>>;

/// Every format, in the order they are tried.
pub const FORMATS: &[&Probe] = &[
    &vhdx::PROBE,
    &vhd::PROBE,
    &vmdk::PROBE,
    &qcow2::PROBE,
    &vdi::PROBE,
    &parallels::PROBE,
    &dmg::PROBE,
    &e01::PROBE,
    &aff::PROBE,
    &aff4::PROBE,
    &sparse::PROBE,
];

/// The file that stands for a Parallels disk folder in a file dialog.
pub const PARALLELS_DESCRIPTOR: &str = parallels::DESCRIPTOR;

/// The folder of the Parallels disk `path` belongs to: the folder itself, its
/// descriptor and its images are all one disk.
pub fn parallels_folder(path: &Path) -> Option<std::path::PathBuf> {
    let dir = if path.is_dir() {
        path
    } else {
        let member = path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(PARALLELS_DESCRIPTOR))
            || path.extension().is_some_and(|x| x.eq_ignore_ascii_case("hds"));
        path.parent().filter(|_| member)?
    };
    dir.join(PARALLELS_DESCRIPTOR).is_file().then(|| dir.to_path_buf())
}

/// Extensions of plain (raw) images, which need no container.
pub const RAW_EXTENSIONS: &[&str] = &["img", "dd", "raw", "bin", "iso", "cdr", "001"];

/// Opens `path` as a container, or `None` when it is a raw image.
pub fn open(path: &str, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    // A device is never a container. A folder can be one (a sparse bundle),
    // and so can a file inside one (the bundle's Info.plist): the probes
    // decide by what they find.
    if crate::disk::is_device_path(path) || !Path::new(path).exists() {
        return Ok(None);
    }
    let path = Path::new(path);
    // A folder is a Parallels disk or a sparse bundle: the file formats never
    // see one (they would fail reading it before its turn).
    if path.is_dir() {
        if let Some(c) = (parallels::PROBE.open)(path, write)? {
            return Ok(Some(c));
        }
        return (sparse::PROBE.open)(path, write);
    }
    for probe in FORMATS {
        if let Some(c) = (probe.open)(path, write)? {
            return Ok(Some(c));
        }
    }
    Ok(None)
}

/// Every extension the program opens as a disk image (raw and containers),
/// lowercase, no dot, without repeats. The dialog and the drag use this list.
pub fn image_extensions() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = RAW_EXTENSIONS.to_vec();
    for p in FORMATS {
        for e in p.extensions {
            if !out.contains(e) {
                out.push(e);
            }
        }
    }
    out
}

/// Whether `path` has the extension of a disk image.
pub fn is_image_name(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    // asked for every file under a drag
    static KNOWN: std::sync::OnceLock<Vec<&str>> = std::sync::OnceLock::new();
    KNOWN.get_or_init(image_extensions).contains(&ext.as_str())
}

/// The names of the formats the program reads and writes (raw first) and of
/// those it only reads, for the help text and the start page.
pub fn format_names() -> (Vec<&'static str>, Vec<&'static str>) {
    let (rw, ro): (Vec<&Probe>, Vec<&Probe>) = FORMATS.iter().partition(|p| p.writable);
    let mut writable = vec!["Raw"];
    writable.extend(rw.iter().map(|p| p.name));
    (writable, ro.iter().map(|p| p.name).collect())
}
