//! Application state and actions.
//!
//! `App` owns the settings, localization, the open volume (`Target`) and all
//! state. Actions (open/refresh/extract/import/delete/...) are plain methods
//! so any front end drives exactly the same code; the Windows GUI (bin crate)
//! calls them from its window process and polls for results.

use crate::sync_util::unpoisoned;
use crate::disk::DEVICE_WRITTEN;
use crate::disk::{DiskSource, FileSource, gpt::Partition, probe};
use crate::fs_btrfs::BtrfsFs;
use crate::fs_core::{Entry, FileSystem, FsError, FsInfo, Result as FsResult, human_bytes};
use crate::fs_engine::WriteBlock;
use crate::fs_engine::Engine;
use crate::fs_ext4::mmp::Heartbeat;
use crate::fs_ext4::{Ext4Fs, OpenOptions as Ext4OpenOptions};
use crate::lang::Lang;
use crate::settings::Settings;
use crate::theme::ThemeChoice;
use std::sync::Mutex;

/// What a rename or move does when the name is taken (the window plugs a
/// dialog into `conflict::ConflictResolver`).
#[path = "app_conflict.rs"]
pub mod conflict;
use conflict::{Moved, Policy};
use host::{create_unique, host_name, leaf, first_free, open_folder, set_dates, source_kind, split_name, split_to_number};
#[path = "app_imaging.rs"]
mod imaging_glue;
pub use imaging_glue::ImageChoice;
#[path = "app_members.rs"]
mod members;
use members::*;
#[path = "app_lvm.rs"]
mod lvm;
#[path = "app_host.rs"]
mod host;
#[path = "app_md.rs"]
mod md;

/// How much of a file's start decides whether it is text.
const PREVIEW_TEXT_SCAN: usize = 4096;
/// Bytes of a binary file shown as hexadecimal in the preview.
const PREVIEW_HEX_BYTES: usize = 256;
/// Characters of text the preview keeps.
const PREVIEW_TEXT_CHARS: usize = 8000;
/// The kind of a volume, by what the program decides with it (the name the
/// probe gave is the rest).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VolumeKind {
    Luks,
    Btrfs,
    Zfs,
    Xfs,
    F2fs,
    Hfsplus,
    Apfs,
    Lvm,
    Other,
}

impl VolumeKind {
    fn of(kind: Option<&str>) -> VolumeKind {
        match kind {
            Some(LUKS_PART) => VolumeKind::Luks,
            Some(BTRFS) => VolumeKind::Btrfs,
            Some(ZFS) => VolumeKind::Zfs,
            Some(LVM2) => VolumeKind::Lvm,
            Some("xfs") => VolumeKind::Xfs,
            Some("f2fs") => VolumeKind::F2fs,
            Some("hfsplus") => VolumeKind::Hfsplus,
            Some("apfs") => VolumeKind::Apfs,
            _ => VolumeKind::Other,
        }
    }

    /// A kind whose companion devices are searched for (pools and logs).
    fn spans(self) -> bool {
        matches!(self, VolumeKind::Zfs | VolumeKind::Xfs | VolumeKind::F2fs | VolumeKind::Hfsplus | VolumeKind::Apfs)
    }
}

/// Which volume is open: the source, where it starts, the part of it, its
/// kind. The same volume gives the same text.
struct VolumeId<'a> {
    path: &'a str,
    base: u64,
    partition: usize,
    kind: &'a str,
}

impl std::fmt::Display for VolumeId<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}|{}|{}|{}",
            self.path, self.base, self.partition, self.kind
        )
    }
}

/// The kind of a btrfs volume (ext2/3/4 has the empty one).
const BTRFS: &str = "btrfs";

/// What opens a volume of a kind: the one choice, for the window's volume and
/// for the second handles of searches and copies.
pub(crate) enum Opener<'a> {
    Btrfs,
    /// An LVM physical volume: its logical volumes are listed, not opened.
    Lvm,
    /// One of the engines of `fs_engine`.
    Named(&'a str),
    /// The ext family, also when the kind is unknown.
    Ext4,
}

impl<'a> Opener<'a> {
    pub(crate) fn of(kind: Option<&'a str>) -> Opener<'a> {
        match (VolumeKind::of(kind), kind) {
            (VolumeKind::Btrfs, _) => Opener::Btrfs,
            (VolumeKind::Lvm, _) => Opener::Lvm,
            (_, Some(k)) if crate::fs_engine::handles(k) => Opener::Named(k),
            _ => Opener::Ext4,
        }
    }
}
/// The kinds of the volumes made of several devices.
const ZFS: &str = "zfs";
const LVM2: &str = "lvm2";
const MDRAID: &str = "mdraid";
/// The kind of a LUKS container, which is also the id of its locked part.
const LUKS_PART: &str = "luks";
/// Entries the operation log keeps.
const LOG_CAP: usize = 500;
/// Largest key file for a LUKS container.
const KEY_FILE_CAP: usize = 8 << 20;
/// Buffer of the copies, comparisons and checksums that stream a file.
const IO_BUF: usize = 1 << 20;
#[path = "app_extract.rs"]
mod extract;
pub use extract::*;
#[path = "app_mount.rs"]
mod mount;
pub use mount::*;
#[path = "app_search.rs"]
mod search_walk;
pub use search_walk::*;
#[path = "app_task.rs"]
mod task;
pub use task::*;
#[path = "app_undel.rs"]
mod undel;
pub use undel::*;
#[path = "app_target.rs"]
mod target_engine;
pub use target_engine::*;
#[path = "app_preview.rs"]
mod previews;
pub use previews::*;
#[path = "app_open.rs"]
mod open_ops;
#[path = "app_write.rs"]
mod write_ops;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A list of (id, name) pairs.
type IdList = Vec<(u32, String)>;

/// One entry of the volume selector: a Linux partition found on a disk, or
/// the disk itself when nothing could be read from it.
#[derive(Debug, Clone)]
pub struct Volume {
    /// Path handed to `FileSource::open`.
    pub path: String,
    /// 1-based partition index (0 = automatic / whole disk).
    pub partition: usize,
    /// Short disk name.
    pub disk: String,
    /// Partition name from the GPT, or empty.
    pub name: String,
    /// Filesystem detected by signature (needs read access to the disk).
    pub fs: Option<String>,
    /// Size in bytes, when known.
    pub size: Option<u64>,
    /// Removable medium.
    pub removable: bool,
    /// The disk could be read (false usually means: not Administrator).
    pub readable: bool,
    /// Make and model of the disk, or empty.
    pub model: String,
    /// A volume Windows has a drive letter for (not openable here): `name`
    /// holds the letter and label, `win_fs` the filesystem Windows reports.
    pub windows: bool,
    /// Filesystem name Windows reports for a Windows volume (`NTFS`), or empty.
    pub win_fs: String,
}

/// The master key of an unlocked LUKS container and where the container is.
#[derive(Clone)]
pub struct LuksKey {
    /// Source path of the container.
    pub path: String,
    /// Offset of the container inside the source.
    pub base: u64,
    mk: crate::crypto::Secret,
    /// The passphrase that unlocked it, to unlock the other members of a
    /// multi-device volume whose devices are each a LUKS container.
    pass: crate::crypto::Secret,
    /// The other containers that open with the same passphrase (found when a
    /// btrfs volume or ZFS pool of several devices is opened).
    siblings: Vec<LuksKey>,
    /// Whether the siblings were looked for.
    scanned: bool,
}

impl LuksKey {
    /// The key of the container at `path` (this one or a sibling).
    fn for_path(&self, path: &str) -> Option<&LuksKey> {
        if self.path == path {
            return Some(self);
        }
        self.siblings.iter().find(|k| k.path == path)
    }

    /// Looks, once, for the other containers (files and disks beside this
    /// one) that open with the same passphrase.
    fn find_siblings(&mut self, extra: &[String]) {
        if self.scanned {
            return;
        }
        self.scanned = true;
        for cand in companion_candidates(&self.path, extra) {
            if cand == self.path || self.siblings.iter().any(|k| k.path == cand) {
                continue;
            }
            let Ok(src) = FileSource::open(&cand) else { continue };
            let Ok(h) = crate::fs_luks::Header::read(&src, 0) else { continue };
            if let Ok(Some(mk)) = h.master_key(&src, 0, self.pass.as_bytes()) {
                self.siblings.push(LuksKey {
                    path: cand,
                    base: 0,
                    mk,
                    pass: self.pass.clone(),
                    siblings: Vec::new(),
                    scanned: true,
                });
            }
        }
    }
}

impl std::fmt::Debug for LuksKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LuksKey({}@{})", self.path, self.base)
    }
}

/// How a volume's device is opened, or what a writer of a view may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Reading only.
    Read,
    /// Reading and writing.
    Write,
}

impl Access {
    /// `Write` when `write` holds.
    pub fn when(write: bool) -> Access {
        if write { Access::Write } else { Access::Read }
    }
}

/// Opens `path` (read-write when `rw`), through the LUKS container when the
/// volume is inside one.
fn open_volume_source(
    path: &str,
    access: Access,
    luks: &Option<LuksKey>,
) -> std::io::Result<Box<dyn DiskSource>> {
    let rw = access == Access::Write;
    let src: Box<dyn DiskSource> = match lvm::open_source(path, rw, luks) {
        Some(r) => r?,
        None => md::open_raw(path, rw)?,
    };
    let fail = |e: FsError| std::io::Error::other(e.to_string());
    match luks.as_ref().and_then(|k| k.for_path(path)) {
        None => Ok(src),
        Some(k) => {
            let h = crate::fs_luks::Header::read(&*src, k.base).map_err(fail)?;
            Ok(Box::new(h.open(src, k.base, k.mk.as_bytes()).map_err(fail)?))
        }
    }
}

/// What the volume information window shows: label/value rows, the feature
/// names and the mode with the reason it is read-only.
#[derive(Debug, Clone, Default)]
pub struct VolumeInfoView {
    /// (label, value) rows, in display order.
    pub rows: Vec<(String, String)>,
    /// Features the volume declares and this version knows.
    pub features: Vec<String>,
    /// Feature bits declared but unknown to this version.
    pub unknown_features: Vec<String>,
    /// Whether writes are allowed right now.
    pub writable: bool,
    /// Why the volume is read-only now, apart from what blocks it (the Write
    /// switch is off).
    pub reason: Option<String>,
    /// The rows (by index) that prevent writing: drawn in red.
    pub red_rows: Vec<usize>,
    /// The features (of `features` or `unknown_features`) that prevent writing:
    /// drawn in red.
    pub blocking_features: Vec<String>,
}

impl VolumeInfoView {
    /// Whether anything is drawn in red (something prevents writing).
    pub fn has_red(&self) -> bool {
        !self.red_rows.is_empty() || !self.blocking_features.is_empty()
    }

    /// The plain text copied to the clipboard.
    pub fn to_text(&self, mode: &str, features: &str) -> String {
        let mut out = String::new();
        for (k, v) in &self.rows {
            out.push_str(&format!("{k}: {v}\n"));
        }
        out.push_str(&format!("{mode}\n"));
        if let Some(r) = &self.reason {
            out.push_str(&format!("{r}\n"));
        }
        if !self.features.is_empty() || !self.unknown_features.is_empty() {
            let all: Vec<&str> = self.features.iter().chain(&self.unknown_features).map(String::as_str).collect();
            out.push_str(&format!("{features}: {}\n", all.join(", ")));
        }

        out
    }
}

/// What the log says about a volume: its kind, label and UUID.
fn shown_of(info: FsInfo) -> (String, String, String) {
    (info.kind, info.label, info.uuid)
}

/// What `put_back` needs to record an opened volume.
struct Opening<'a> {
    target: Target,
    /// Kind, label and UUID as the log shows them.
    shown: (String, String, String),
    writable: bool,
    /// Devices of a multi-device volume (btrfs, ZFS pool).
    devices: Option<usize>,
    path: &'a str,
    base: u64,
    kind: String,
    members: Vec<(String, u64)>,
}

impl<'a> Opening<'a> {
    /// A volume of one device and no kind of its own; the callers say what
    /// differs.
    fn new(target: Target, shown: (String, String, String), writable: bool, path: &'a str, base: u64) -> Opening<'a> {
        Opening { target, shown, writable, devices: None, path, base, kind: String::new(), members: Vec::new() }
    }
}

/// Where the open volume came from (enough to open it a second time).
#[derive(Debug, Clone)]
pub struct OpenedVolume {
    /// Set when the volume is inside an unlocked LUKS container (`base` is
    /// then the offset inside the decrypted payload, 0).
    pub luks: Option<LuksKey>,
    /// Source path.
    pub path: String,
    /// Offset of the volume inside the source.
    pub base: u64,
    /// Selected partition (0 = automatic).
    pub partition: usize,
    /// "btrfs", the kind name of an engine of `fs_engine`, or empty for
    /// ext2/3/4.
    pub kind: String,
    /// Every device of a btrfs volume or of a ZFS pool that spans several:
    /// (path, offset). For an ext2/3/4 volume with an external journal
    /// (`kind` empty) it holds that journal alone.
    pub members: Vec<(String, u64)>,
    /// The secrets typed for the locked parts of this volume, so that a second
    /// handle (preview, extraction) can unlock them too.
    pub keys: KeyRing,
}

impl OpenedVolume {
    /// The external journal of an ext2/3/4 volume: its only member (the
    /// other kinds keep their devices in `members` for what they span).
    pub fn journal(&self) -> Option<&(String, u64)> {
        if !self.kind.is_empty() {
            return None;
        }
        self.members.first()
    }
}

/// Secrets typed for the locked parts of a volume: (part id, secret). They
/// live only in memory, are never printed (`Debug` hides them) and are
/// overwritten when dropped.
#[derive(Default, Clone)]
pub struct KeyRing(Vec<(String, String)>);

impl KeyRing {
    /// Remembers the secret that unlocked `part`.
    pub fn add(&mut self, part: &str, secret: &str) {
        // An entry that is replaced is wiped, not just dropped.
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i].0 == part {
                let (_, old) = self.0.remove(i);
                wipe_string(old);
            } else {
                i += 1;
            }
        }
        self.0.push((part.to_string(), secret.to_string()));
    }

    /// Every (part id, secret) kept.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(p, s)| (p.as_str(), s.as_str()))
    }

    /// Whether nothing is kept.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeyRing({} hidden)", self.0.len())
    }
}

impl Drop for KeyRing {
    fn drop(&mut self) {
        for (_, secret) in self.0.drain(..) {
            wipe_string(secret);
        }
    }
}

/// Overwrites the bytes of `s` (all of its capacity in use) with zeros, in a
/// way the optimizer may not drop, then frees it.
pub fn wipe_string(s: String) {
    let mut b = s.into_bytes();
    let cap = b.capacity();
    b.resize(cap, 1);
    crate::crypto::wipe(&mut b);
}

/// Everything an extraction needs, detached from the application state.
pub struct ExtractPlan {
    vol: OpenedVolume,
    allow_dirty: bool,
    src: String,
    entry: Entry,
    /// Host path of the extracted file or folder.
    pub dest: String,
}

/// Shared progress of a running operation.
#[derive(Default)]
pub struct Progress {
    /// Bytes of the finished work.
    pub done: AtomicU64,
    /// Bytes of the whole work (0 while unknown).
    pub total: AtomicU64,
    /// Files finished.
    pub files_done: AtomicU64,
    /// Files to handle (0 while unknown).
    pub files_total: AtomicU64,
    /// Set by the GUI to stop between two steps.
    pub cancel: AtomicBool,
    current: Mutex<String>,
    /// Sectors a disk image could not read.
    pub bad_sectors: AtomicU64,
    /// A disk image is being read back to check it.
    pub reading_back: AtomicBool,
    /// Size of the file being written, and the device counter at its start.
    in_flight: AtomicU64,
    mark: AtomicU64,
}

impl Progress {
    /// The item being worked on.
    pub fn current(&self) -> String {
        unpoisoned(&self.current)
            .clone()
    }

    /// Names the item being worked on.
    pub fn set_current(&self, name: &str) {
        *unpoisoned(&self.current) = name.to_string();
    }

    fn begin_write(&self, name: &str, size: u64) {
        self.set_current(name);
        self.mark
            .store(DEVICE_WRITTEN.load(Ordering::Relaxed), Ordering::Relaxed);
        self.in_flight.store(size, Ordering::Relaxed);
    }

    /// The file that was being written failed: its bytes are not counted.
    fn drop_write(&self) {
        self.in_flight.store(0, Ordering::Relaxed);
    }

    fn end_write(&self) {
        let size = self.in_flight.swap(0, Ordering::Relaxed);
        self.done.fetch_add(size, Ordering::Relaxed);
        self.files_done.fetch_add(1, Ordering::Relaxed);
    }

    /// Bytes done, counting the part of the current file already on the
    /// device (an estimate: metadata is written too).
    pub fn bytes_done(&self) -> u64 {
        let written = DEVICE_WRITTEN
            .load(Ordering::Relaxed)
            .saturating_sub(self.mark.load(Ordering::Relaxed));
        self.done.load(Ordering::Relaxed) + written.min(self.in_flight.load(Ordering::Relaxed))
    }

    /// True once the user asked to stop.
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Result of an extraction.
#[derive(Debug, Default)]
pub struct ExtractReport {
    /// Files written.
    pub files: usize,
    /// Symlinks (and too deep folders) skipped.
    pub skipped: usize,
    /// Stopped by the user.
    pub cancelled: bool,
}

/// Severity of a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    /// Success.
    Ok,
    /// Error.
    Err,
    /// Information.
    Info,
    /// A risk warning (bold red in the log).
    Warn,
}

/// The state of opening (and holding) one volume.
#[derive(Default)]
struct OpenState {
    /// When the open being done began (for the time in the log).
    open_began: Option<std::time::Instant>,
    /// The hold on a volume with mmp was lost (said once).
    mmp_lost: bool,
    /// The master key of the LUKS container being opened or open.
    luks_key: Option<LuksKey>,
    /// The key the user unlocked a container with (kept for a second open).
    luks_unlocked: Option<LuksKey>,
    /// (source path, realtime device) chosen by the user for an XFS volume.
    xfs_rt: Option<(String, String)>,
    /// The open XFS volume has a realtime section and none was given.
    xfs_rt_missing: bool,
    /// Devices of the volume that spans several were not found: the user can
    /// name them (`add_device`).
    members_missing: bool,
    /// A write open was held back by space waiting to be recovered.
    lost_space: bool,
    /// The user let the next open recover lost space.
    pub(super) recover_space: bool,
    /// Files the user named as further devices of the open volume.
    extra_devices: Vec<String>,
}

/// What the screen showed when an open began, to tell what was asked for
/// meanwhile.
struct Asked {
    source: String,
    partition: usize,
    write_mode: bool,
    settings: Settings,
}

/// The columns that can order the list of the folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortKey {
    /// The name, ignoring case (the order of a folder just listed).
    #[default]
    Name,
    /// The size of the files.
    Size,
    /// The last change of the contents.
    Modified,
    /// The creation.
    Created,
    /// The last read.
    Accessed,
}

/// Folders stay ahead of files in either direction; equal keys (and the
/// sizes of folders, which the list does not hold) go by name, in the same
/// direction. An entry without the date counts as the oldest.
fn sort_entries(list: &mut [Entry], (key, reversed): (SortKey, bool)) {
    use std::cmp::Ordering::Equal;
    list.sort_by_cached_key(|e| e.name.to_lowercase());
    if reversed {
        list.reverse();
    }
    // Stable: the names keep their order among equal keys.
    list.sort_by(|a, b| {
        let by_key = match key {
            SortKey::Name => Equal,
            SortKey::Size if a.is_dir => Equal,
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Modified => a.times.modified.cmp(&b.times.modified),
            SortKey::Created => a.times.created.cmp(&b.times.created),
            SortKey::Accessed => a.times.accessed.cmp(&b.times.accessed),
        };
        b.is_dir.cmp(&a.is_dir).then(if reversed { by_key.reverse() } else { by_key })
    });
}

/// How the program shows itself: language, preferences and panels.
#[derive(Clone)]
pub struct UiState {
    /// Loaded interface strings.
    pub lang: Lang,
    /// Active locale tag.
    pub locale: String,
    /// Persisted preferences.
    pub settings: Settings,
    /// Current theme choice.
    pub theme: ThemeChoice,
    /// Log panel visible.
    pub show_log: bool,
    /// Preview panel visible.
    pub show_preview: bool,
}

/// The volume that is open and what its source offers.
pub struct OpenSession {
    /// Open volume.
    pub target: Option<Target>,
    /// Partitions of the current source.
    pub parts: Vec<Partition>,
    /// Entries of the volume selector.
    pub volumes: Vec<Volume>,
    /// Origin of the open volume.
    pub opened: Option<OpenedVolume>,
}

/// The folder on screen and the preview of what is selected in it.
#[derive(Clone)]
pub struct FolderView {
    /// Current directory components.
    pub cwd: Vec<String>,
    /// The column that orders `entries` and whether it is reversed.
    pub sort: (SortKey, bool),
    /// Directory listing of the current folder.
    pub entries: Vec<Entry>,
    /// Selected entry index.
    pub selected: Option<usize>,
    /// Preview text (plain or hex).
    pub preview: String,
    /// Preview content is plain text.
    pub preview_is_text: bool,
    /// The preview is a message about the entry, not its content.
    pub preview_note: bool,
}

/// Complete application state.
pub struct App {
    /// What opening the volume found out and was told: of this window's
    /// attempt, not of what the screen shows.
    open_state: OpenState,

    /// Language, preferences and panels.
    pub ui: UiState,
    /// The open volume.
    pub session: OpenSession,
    /// The folder on screen.
    pub view: FolderView,

    /// Source path text field (advanced; the drop list is the normal way).
    pub source_path: String,
    /// Write mode opt-in.
    pub write_mode: bool,
    /// Every reason the last write open was refused (the engine's English
    /// messages; `Lang::shown` puts them in the language), until the window
    /// has told them.
    pub write_reasons: Vec<String>,
    /// Allow reading dirty filesystems.
    pub allow_dirty: bool,
    /// Selected partition (0 = automatic).
    pub partition: usize,
    /// Disks offered in the drop list, enumerated without special rights.
    pub disk_choices: Vec<crate::diskenum::DiskChoice>,
    /// The last open failed with "Access denied" (os error 5): the UI offers
    /// the one-click restart as administrator while this is set.
    pub needs_admin: bool,
    /// Files being edited in place (see `editing`).
    pub edits: crate::editing::Edits,

    /// Operation log.
    pub log: Vec<(LogKind, String)>,
    /// Status bar text.
    pub status: String,
    /// Set in the stand-in of `take_for_open`: what the source, the partition,
    /// the write mode and the settings were when the open began.
    asked: Option<Asked>,
    /// Lines added to the log, ever (the log itself is capped).
    log_pushed: usize,
    /// The volume was closed (in the stand-in: while another was opening).
    closed: bool,
}

impl Default for App {
    fn default() -> Self {
        let settings = Settings::load();
        // Nothing chosen yet: English, never the language of the system.
        let locale = if settings.language.is_empty() {
            "en-US".to_string()
        } else {
            settings.language.clone()
        };
        let theme = ThemeChoice::parse(&settings.theme);
        App {
            open_state: OpenState::default(),
            ui: UiState {
                lang: Lang::load(&locale),
                locale: locale.clone(),
                theme,
                // The panels are as the last run left them (closed at first).
                show_log: settings.show_log,
                show_preview: settings.show_preview,
                settings,
            },
            session: OpenSession { target: None, parts: Vec::new(), volumes: Vec::new(), opened: None },
            view: FolderView {
                cwd: Vec::new(),
                sort: Default::default(),
                entries: Vec::new(),
                selected: None,
                preview: String::new(),
                preview_is_text: true,
                preview_note: false,
            },
            source_path: String::new(),
            write_mode: false,
            write_reasons: Vec::new(),
            allow_dirty: false,
            partition: 0,
            disk_choices: crate::diskenum::list_disks(),
            needs_admin: false,
            edits: crate::editing::Edits::default(),
            log: Vec::new(),
            status: String::new(),
            asked: None,
            log_pushed: 0,
            closed: false,
        }
    }
}

/// True when an open failure is Windows' `ERROR_ACCESS_DENIED` (os error 5)
/// or the host's permission error — the case where reading a whole physical
/// disk requires Administrator and the UI should explain that instead of
/// showing a raw error.
fn is_access_denied(e: &std::io::Error) -> bool {
    (cfg!(windows) && e.raw_os_error() == Some(5)) || e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Same check for a filesystem error wrapping an I/O failure.
fn fs_is_access_denied(e: &FsError) -> bool {
    matches!(e, FsError::Io(io) if is_access_denied(io))
}

/// How an edit begins.
pub enum EditStart {
    /// Nothing to do (the status line says why, when it matters).
    No,
    /// The file is already being edited: open its working copy again.
    Reopen(std::path::PathBuf),
    /// Extract it, then open it.
    Extract {
        /// Extraction into the private folder.
        plan: Box<ExtractPlan>,
        /// Volume the file belongs to.
        volume: String,
        /// Folder of the volume that holds it.
        folder: String,
        /// Its name there.
        name: String,
        /// The private folder of the working copy.
        dir: std::path::PathBuf,
        /// Size of the file, in bytes.
        size: u64,
    },
}

/// Properties of Ext4 and btrfs: everything (their engines are not behind the
/// `Engine` trait).
pub(crate) trait ClassicCaps {
    fn property_caps(&self) -> crate::fs_engine::PropCaps {
        crate::fs_engine::PropCaps::ALL
    }
}
impl ClassicCaps for Ext4Fs {}
impl ClassicCaps for BtrfsFs {}

/// The features named by what blocks writing, each once.
fn blocking_features(found: &[WriteBlock]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in found {
        if let crate::fs_engine::BlockItem::Feature(names) = &b.item {
            for n in names {
                if !out.contains(n) {
                    out.push(n.clone());
                }
            }
        }
    }
    out
}

impl App {
    // ---- localization / preferences -------------------------------------

    /// Switches the interface language and persists it.
    pub fn set_language(&mut self, tag: &str) {
        self.ui.locale = tag.to_string();
        let old = std::mem::replace(&mut self.ui.lang, Lang::load(tag));
        // What is already on screen follows: the log, the status and the
        // preview.
        self.relocalize_all(&old);
        if let Some(i) = self.view.selected {
            self.select_preview(i);
        }
        self.ui.settings.language = tag.to_string();
        if let Err(e) = self.ui.settings.save() {
            self.push_log(LogKind::Err, e);
        }
    }

    /// The log and the status line, written in the language `old`, follow the
    /// language in use.
    fn relocalize_all(&mut self, old: &Lang) {
        for (_, line) in &mut self.log {
            *line = self.ui.lang.relocalize(old, line);
        }
        self.status = self.ui.lang.relocalize(old, &self.status);
    }

    /// Switches the theme and persists it.
    pub fn set_theme(&mut self, theme: ThemeChoice) {
        self.ui.theme = theme;
        self.ui.settings.theme = theme.as_str().to_string();
        if let Err(e) = self.ui.settings.save() {
            self.push_log(LogKind::Err, e);
        }
    }

    // ---- log ------------------------------------------------------------

    /// Appends a line to the operation log (capped at `LOG_CAP` entries).
    pub fn push_log(&mut self, kind: LogKind, msg: String) {
        self.log.push((kind, msg));
        self.log_pushed += 1;
        // the oldest lines go a batch at a time, not one for every new line
        if self.log.len() > LOG_CAP + LOG_CAP / 4 {
            self.log.drain(..self.log.len() - LOG_CAP);
        }
    }

    // ---- navigation ---------------------------------------------------------

    /// Whether the open XFS volume has a realtime section on a device the
    /// user has to name (`set_xfs_rt`): without it the volume is read-only.
    pub fn needs_xfs_rt(&self) -> bool {
        self.session.target.is_some() && self.open_state.xfs_rt_missing
    }

    /// The text key of what the user has to name for the volume to open in
    /// full: the realtime device of an XFS volume or a missing device of a
    /// volume that spans several.
    pub fn needs_device(&self) -> Option<&'static str> {
        if self.needs_xfs_rt() {
            Some("status.pick_rt")
        } else if self.open_state.members_missing {
            Some("status.pick_member")
        } else {
            None
        }
    }

    /// Gives the device asked for by `needs_device` and opens the volume
    /// again.
    pub fn add_device(&mut self, path: &str) {
        if self.needs_xfs_rt() {
            return self.set_xfs_rt(path);
        }
        if !self.open_state.extra_devices.iter().any(|p| p == path) {
            self.open_state.extra_devices.push(path.to_string());
        }
        // The containers beside a LUKS one are looked for again.
        for k in [&mut self.open_state.luks_key, &mut self.open_state.luks_unlocked].into_iter().flatten() {
            k.scanned = false;
        }
        self.retry_write_open();
        // A device that was not taken as part of the volume (not one of its
        // devices, or of another size) is forgotten, with the reason said.
        let used = self.session.opened.as_ref().is_some_and(|o| o.members.iter().any(|(p, _)| p == path));
        if !used && self.open_state.members_missing {
            self.open_state.extra_devices.retain(|p| p != path);
            self.status = self.ui.lang.tr("status.device_rejected");
            self.push_log(LogKind::Err, self.ui.lang.tr("status.device_rejected"));
        }
    }

    /// Opens the source again, asking once more for a write open that was
    /// refused only because a device was missing.
    fn retry_write_open(&mut self) {
        if !self.write_reasons.is_empty() {
            self.write_mode = true;
        }
        self.open_source();
    }

    /// Names the realtime device of the open XFS volume and opens it again
    /// with it.
    pub fn set_xfs_rt(&mut self, rt_path: &str) {
        self.open_state.xfs_rt = Some((self.source_path.clone(), rt_path.to_string()));
        self.retry_write_open();
    }

    /// The encrypted parts of the open volume that are still locked.
    pub fn locked_parts(&self) -> Vec<crate::fs_core::LockedPart> {
        self.session.target.as_ref().map(|t| t.locked()).unwrap_or_default()
    }

    /// Unlocks one part with the secret the user typed. A wrong secret
    /// changes nothing. On success the secret is kept in memory for the
    /// other handles of this volume and the folder is listed again.
    pub fn unlock_part(&mut self, part: &str, secret: &str) -> FsResult<()> {
        if part == LUKS_PART {
            let o = self
                .session.opened
                .clone()
                .filter(|o| VolumeKind::of(Some(&o.kind)) == VolumeKind::Luks)
                .ok_or_else(|| FsError::NotFound(part.to_string()))?;
            let src = open_volume_source(&o.path, Access::Read, &None).map_err(FsError::Io)?;
            let h = crate::fs_luks::Header::read(&*src, o.base)?;
            // `keyfile:PATH` takes the bytes of a key file (cryptsetup
            // `--key-file`: the whole file, no newline stripped).
            let pass = crate::crypto::Secret::new(match secret.strip_prefix("keyfile:") {
                Some(path) => {
                    // Read up to one byte past the cap, so that a huge file is not read whole.
                    let mut b = Vec::new();
                    std::io::Read::read_to_end(
                        &mut std::io::Read::take(std::fs::File::open(path.trim()).map_err(FsError::Io)?, KEY_FILE_CAP as u64 + 1),
                        &mut b,
                    )
                    .map_err(FsError::Io)?;
                    if b.len() > KEY_FILE_CAP {
                        return Err(FsError::WriteRefused(format!("luks: key file over {} MiB", KEY_FILE_CAP >> 20)));
                    }
                    b
                }
                None => secret.as_bytes().to_vec(),
            });
            let Some(mk) = h.master_key(&*src, o.base, pass.as_bytes())? else {
                return Err(FsError::WriteRefused("luks: wrong passphrase".into()));
            };
            drop(src);
            self.open_state.luks_unlocked = Some(LuksKey {
                path: o.path,
                base: o.base,
                mk,
                pass,
                siblings: Vec::new(),
                scanned: false,
            });
            self.open_source();
            return Ok(());
        }
        let target = self
            .session.target
            .as_mut()
            .ok_or_else(|| FsError::NotFound(part.to_string()))?;
        target.unlock(part, secret)?;
        if let Some(opened) = &mut self.session.opened {
            opened.keys.add(part, secret);
        }
        self.refresh();
        Ok(())
    }

    fn enter_root(&mut self) {
        self.view.cwd.clear();
        self.refresh();
    }

    /// Current path as "/a/b".
    pub fn current_path(&self) -> String {
        if self.view.cwd.is_empty() {
            "/".into()
        } else {
            format!("/{}", self.view.cwd.join("/"))
        }
    }

    /// The disks and their Linux volumes. Reads the disks: the window calls it
    /// without holding the state.
    pub fn scan_disks() -> (Vec<crate::diskenum::DiskChoice>, Vec<Volume>) {
        let disks = crate::diskenum::list_disks();
        let volumes = scan_volumes(&disks);
        (disks, volumes)
    }

    /// Takes what `scan_disks` found.
    pub fn apply_disks(&mut self, (disks, volumes): (Vec<crate::diskenum::DiskChoice>, Vec<Volume>)) {
        self.disk_choices = disks;
        self.session.volumes = volumes;
        let n = self.disk_choices.len();
        self.push_log(LogKind::Info, self.say("ui.log_disks", &[&n]));
    }

    /// Reloads the directory listing.
    pub fn refresh(&mut self) {
        if self.is_away() {
            return;
        }
        self.view.selected = None;
        self.view.preview.clear();
        let Some(fs) = &self.session.target else { return };
        let listed = fs.list(&self.current_path());
        self.show_listing(listed);
    }

    /// The folder a step leads to, with its path: `None` when there is no
    /// such step (a file, the root's parent, no volume to read).
    pub fn folder_after(&self, step: Step) -> Option<(Vec<String>, String)> {
        if self.is_away() || self.session.target.is_none() {
            return None;
        }
        let mut cwd = self.view.cwd.clone();
        match step {
            Step::Open(idx) => cwd.push(self.view.entries.get(idx).filter(|e| e.is_dir)?.name.clone()),
            Step::Up => {
                cwd.pop()?;
            }
            Step::Depth(depth) => cwd.truncate(depth),
        }
        let path = cwd.iter().fold("/".to_string(), |path, name| join_path(&path, name));
        Some((cwd, path))
    }

    /// Shows a folder that was listed apart from the state.
    pub fn arrive(&mut self, cwd: Vec<String>, listed: FsResult<Vec<Entry>>) {
        if self.is_away() || self.session.target.is_none() {
            return;
        }
        self.view.cwd = cwd;
        self.view.selected = None;
        self.view.preview.clear();
        self.show_listing(listed);
    }

    fn show_listing(&mut self, listed: FsResult<Vec<Entry>>) {
        match listed {
            Ok(mut e) => {
                sort_entries(&mut e, self.view.sort);
                let n = e.len();
                self.view.entries = e;
                self.status = format!(
                    "{} {} — {}",
                    n,
                    self.ui.lang.tr("status.items"),
                    self.current_path()
                );
            }
            Err(FsError::NotFound(_)) if !self.view.cwd.is_empty() => {
                // The folder is gone (a destroyed dataset): back up.
                self.view.cwd.pop();
                self.refresh();
            }
            Err(err) => {
                crate::applog::fs_error("list a folder", &err);
                self.push_log(LogKind::Err, self.say("ui.log_list", &[&err]));
                self.fail_status("status.list_error", &err);
            }
        }
    }

    // ---- Linux metadata ----------------------------------------------------

    /// Owner, permissions, marks and attributes of the selected entry. For
    /// the test suite: the program itself does not call it.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn selected_metadata(&self) -> Option<Metadata> {
        let name = self.view.entries.get(self.view.selected?)?.name.clone();
        self.metadata_of(&name)
    }

    /// Owner, permissions, marks and attributes of a named entry of the
    /// folder on screen.
    pub fn metadata_of(&self, name: &str) -> Option<Metadata> {
        self.session.target.as_ref()?.metadata_at(&join_path(&self.current_path(), name))
    }

    // ---- extraction (read) --------------------------------------------------

    /// What dragging the named entries of the folder on screen out of the
    /// window needs, detached from the application state.
    pub fn drag_source(&self, names: &[String]) -> Option<DragSource> {
        let vol = self.session.opened.clone()?;
        let cur = self.current_path();
        let roots: Vec<(String, Entry)> = self
            .view.entries
            .iter()
            .filter(|e| names.contains(&e.name))
            .map(|e| (join_path(&cur, &e.name), e.clone()))
            .collect();
        (!roots.is_empty()).then(|| DragSource {
            vol,
            allow_dirty: self.allow_dirty,
            roots,
            reader: None,
        })
    }

    /// Reports the end of an extraction.
    pub fn finish_extract(&mut self, plan: &ExtractPlan, result: FsResult<ExtractReport>) {
        match result {
            Ok(r) if r.cancelled => {
                self.push_log(
                    LogKind::Info,
                    self.say("ui.log_extract_cancel", &[&plan.src]),
                );
                self.status = self.ui.lang.tr("ui.cancelled");
            }
            Ok(r) => {
                crate::applog::info(&format!(
                    "extract finished: {} files, {} skipped",
                    r.files, r.skipped
                ));
                self.push_log(
                    LogKind::Ok,
                    self.say(
                        "ui.log_extract_ok",
                        &[&plan.src, &plan.dest, &r.files, &r.skipped],
                    ),
                );
                self.status = format!(
                    "{} {} ({} {})",
                    self.ui.lang.tr("status.extracted"),
                    plan.dest,
                    r.files,
                    self.ui.lang.tr("ui.files_word")
                );
            }
            Err(err) => {
                crate::applog::fs_error("extract", &err);
                self.push_log(LogKind::Err, self.say("ui.log_extract", &[&err]));
                self.fail_status("status.extract_error", &err);
            }
        }
    }

}

impl Drop for App {
    fn drop(&mut self) {
        // The volume closes with the state; the source file handle drops too.
        // A state that was writing also lets go of what it had locked, in
        // case it goes without `close_target`.
        let wrote = self.session.target.as_ref().is_some_and(|t| t.writable());
        self.session.target = None;
        if wrote {
            crate::volume_lock::release_all();
        }
    }
}

/// "what failed: why", in the chosen language.
fn fail_line(lang: &Lang, key: &str, why: &dyn std::fmt::Display) -> String {
    format!("{}: {why}", lang.tr(key))
}

/// `App::say` for any dictionary.
fn fill(lang: &Lang, key: &str, args: &[&dyn std::fmt::Display]) -> String {
    crate::lang::fill_text(&lang.tr(key), args)
}

/// Joins a directory path and a name.
pub use conflict::join as join_path;

/// The filesystems this program opens.
pub fn is_linux_fs(kind: &str) -> bool {
    kind.starts_with("ext")
        || matches!(VolumeKind::of(Some(kind)), VolumeKind::Btrfs | VolumeKind::Luks | VolumeKind::Lvm)
        || crate::fs_engine::handles(kind)
        || kind == MDRAID
}

/// Every volume found on the given disks (partitions, LUKS containers and
/// whole-disk filesystems), in disk order.
fn scan_volumes(disks: &[crate::diskenum::DiskChoice]) -> Vec<Volume> {
    let mut out = Vec::new();
    for d in disks {
        let removable = d.media == crate::diskenum::MediaKind::Removable;
        let make = |partition: usize, fs: Option<String>, size: Option<u64>| Volume {
            path: d.path.clone(),
            partition,
            disk: d.name.clone(),
            name: String::new(),
            fs,
            size,
            removable,
            readable: true,
            model: d.model.clone(),
            windows: false,
            win_fs: String::new(),
        };
        let start = out.len();
        // One open answers both: the partitions and whether the disk reads.
        let probe = FileSource::open_quiet(&d.path);
        let mut sector = [0u8; 512];
        let readable = probe
            .as_ref()
            .map_err(|_| ())
            .and_then(|s| DiskSource::read_at(s, 0, &mut sector).map_err(|_| ()))
            .is_ok_and(|n| n == sector.len());
        if let Ok(src) = &probe {
            for p in crate::disk::gpt::scan_partitions(src) {
                if p.fs_guess.as_deref().is_some_and(is_linux_fs) {
                    out.push(Volume {
                        name: p.name.clone(),
                        ..make(p.index, p.fs_guess.clone(), Some(p.size_bytes))
                    });
                }
            }
            if out.len() == start
                && let Some(k) = probe::probe_fs_at(src, 0).filter(|k| is_linux_fs(k)) {
                    out.push(make(0, Some(k), d.size));
                }
        }
        let linux = out.len() > start;
        // What Windows keeps on the disk, as rows of the same shape.
        for w in &d.windows {
            out.push(Volume {
                name: if w.label.is_empty() {
                    format!("{}:", w.letter)
                } else {
                    format!("{}: {}", w.letter, w.label)
                },
                windows: true,
                win_fs: w.fs.clone(),
                readable,
                ..make(w.partition as usize, None, (w.size > 0).then_some(w.size))
            });
        }
        // A disk that shows nothing yet is still listed (no Linux volume, or
        // not readable without Administrator).
        if out.len() == start || (!linux && !readable && d.windows.is_empty()) {
            out.push(Volume {
                readable,
                ..make(0, None, d.size)
            });
        }
        // The order of the disk: by partition number (stable).
        out[start..].sort_by_key(|v| v.partition);
    }
    lvm::expand(&mut out);
    md::decorate_volumes(&mut out);
    out
}

const MAX_DEPTH: u32 = 128;

/// An error that says the volume itself is failing (not just one entry that
/// cannot be changed): a batch stops on it instead of writing any further.
fn volume_failed(e: &FsError) -> bool {
    matches!(
        e,
        FsError::Io(_) | FsError::BadImage(_) | FsError::Corrupt(_) | FsError::Dirty(_)
    )
}

impl App {
    /// A click on a column caption: that column orders the list, and a
    /// second click reverses it. The selection stays on its entry.
    pub fn sort_by(&mut self, key: SortKey) {
        let (old, reversed) = self.view.sort;
        self.view.sort = (key, old == key && !reversed);
        let name = self.selected_name();
        sort_entries(&mut self.view.entries, self.view.sort);
        self.view.selected = name.and_then(|n| self.view.entries.iter().position(|e| e.name == n));
    }

    /// Selects the entry at `idx` (no preview load): the GUI highlights the
    /// row at once and asks the worker for the preview.
    pub fn select(&mut self, idx: usize) {
        if idx < self.view.entries.len() {
            self.view.selected = Some(idx);
        }
    }
}

#[cfg(test)]
mod sort_tests {
    use super::{Entry, SortKey, sort_entries};

    #[test]
    fn folders_first_then_the_column_then_the_name() {
        let entry = |name: &str, dir: bool, modified: i64| {
            let mut e = Entry::unreadable(name.into(), 0, dir);
            e.times.modified = Some((modified, 0));
            e
        };
        let mut list = vec![entry("b", false, 1), entry("A", false, 2), entry("z", true, 3), entry("c", false, 1)];
        let names = |l: &[Entry]| l.iter().map(|e| e.name.clone()).collect::<String>();
        sort_entries(&mut list, (SortKey::Name, false));
        assert_eq!(names(&list), "zAbc");
        sort_entries(&mut list, (SortKey::Modified, false));
        assert_eq!(names(&list), "zbcA");
        sort_entries(&mut list, (SortKey::Modified, true));
        assert_eq!(names(&list), "zAcb");
    }
}
