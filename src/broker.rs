//! broker — how a disk is opened by a program that has no Administrator
//! rights of its own.
//!
//! The graphical program starts without elevation (so that Windows lets
//! Explorer, browsers and mail clients drop things on it) and starts an
//! elevated copy of itself, the helper, when a disk has to be opened. The
//! program installs a [`Broker`] that talks to that helper; this module is
//! where `disk` and `volume_lock` find it. Without a broker (the helper
//! itself, the tests, other platforms, a program started elevated) nothing
//! changes: devices are opened directly.

use crate::volume_lock::LockFail;
use std::fs::File;
use std::io;
use std::sync::OnceLock;

/// Opens and locks devices on behalf of the program.
pub trait Broker: Send + Sync {
    /// Opens a device for reading, or for reading and writing with the write
    /// preparation (extended I/O, lock of a volume) already done.
    fn open(&self, path: &str, write: bool) -> io::Result<File>;
    /// Locks and dismounts the volumes on `[base, base + len)` of a disk.
    fn acquire(&self, path: &str, base: u64, len: u64) -> Result<usize, LockFail>;
    /// Unlocks what `acquire` locked.
    fn release_all(&self);
    /// Keeps what is held apart from `release_all`, under the number
    /// returned (`None`: nothing is held or the helper could not say).
    fn detach(&self) -> Option<u64>;
    /// Lets go of what `detach` kept under `id`.
    fn release_detached(&self, id: u64);
    /// Names of the volumes held locked.
    fn held_names(&self) -> Vec<String>;
    /// Whether the helper is already running (no question is asked).
    fn connected(&self) -> bool;
    /// Starts the helper if it is not running (asks the user first);
    /// whether it runs afterwards.
    fn connect(&self) -> bool;
}

static BROKER: OnceLock<Box<dyn Broker>> = OnceLock::new();

/// Installs the broker (once; later calls do nothing).
pub fn install(b: Box<dyn Broker>) {
    if BROKER.set(b).is_err() {
        crate::applog::warn("a second broker was not installed: the first one stays");
    }
}

/// The installed broker, if any.
pub fn get() -> Option<&'static dyn Broker> {
    BROKER.get().map(|b| &**b)
}

/// Opens the device `path` after a direct open failed with `first`: through
/// the broker when the failure was a refusal of access and there is one,
/// else that same failure.
pub fn open_device(path: &str, write: bool, first: io::Error) -> io::Result<File> {
    if first.kind() != io::ErrorKind::PermissionDenied || !crate::disk::is_device_path(path) {
        return Err(first);
    }
    match get() {
        Some(b) => b.open(path, write),
        None => Err(first),
    }
}

/// Like [`open_device`], but never asks the user: the broker is used only if
/// its helper already runs (the scan of the disks).
pub fn open_device_quiet(path: &str, first: io::Error) -> io::Result<File> {
    match get() {
        Some(b) if b.connected() => open_device(path, false, first),
        _ => Err(first),
    }
}
