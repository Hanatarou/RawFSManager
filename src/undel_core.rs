//! The deleted file search as every filesystem engine offers it: one scan
//! that lists candidates, each with an honest state (how much of the content
//! can be had), and one copy of a candidate into a host file. The runs
//! and the report of a copy are those of the ext4 search; every engine fills
//! `Candidate::native` with what its copy needs.

pub use crate::fs_ext4::undel::{Run, WriteReport};

/// Part of the content could not be recovered.
pub const NOTE_INCOMPLETE: u32 = 8;

/// The data lies in free space and no checksum confirms it is unchanged
/// (btrfs).
pub const NOTE_DATA_UNCHECKED: u32 = 1 << 17;
/// The records were pieced together from leftover metadata blocks (btrfs).
pub const NOTE_LEAF_ONLY: u32 = 1 << 18;
use crate::fs_core::{FsError, Result};

/// How much of a deleted file can be had.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum State {
    /// Every block is free and unreferenced: the content is as it was.
    Recoverable,
    /// Some blocks are taken by something else now; the rest is intact.
    Partial,
    /// Nothing of the content can be read: name, times and owner only.
    MetadataOnly,
}

impl State {
    /// Orders states for choosing between two candidates: higher is better.
    pub fn rank(self) -> u8 {
        match self {
            State::Recoverable => 2,
            State::Partial => 1,
            State::MetadataOnly => 0,
        }
    }
}

/// Where the inode that describes the file came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    /// The freed inode in the inode table.
    InodeTable,
    /// An older copy of its inode table block in the journal.
    Journal,
    /// An inode record of the fast commit area.
    FastCommit,
    /// A snapshot or an older copy of the tree (btrfs, APFS, ZFS).
    Snapshot,
    /// An older generation of the metadata tree still on disk.
    OldTree,
    /// A record of the log or journal of the filesystem.
    Log,
    /// A leftover found in space that is free now (a node, a record).
    FreeSpace,
    /// A catalog or directory record that was unlinked.
    Catalog,
}

/// File or folder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A regular file.
    File,
    /// A directory.
    Folder,
}

/// The size is a guess from the extents (the inode was emptied).
pub const NOTE_SIZE_ESTIMATED: u32 = 1;
/// The extents were read from the slots of an emptied header.
pub const NOTE_REMNANTS: u32 = 2;
/// The block count of the inode could not confirm that nothing is missing.
pub const NOTE_UNVERIFIED: u32 = 4;
/// The content is encrypted and is extracted as it is on disk (no key).
pub const NOTE_CIPHERTEXT: u32 = 16;
/// Some blocks were taken by another deleted file.
pub const NOTE_CONFLICT: u32 = 32;

/// One deleted file or folder found.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// Position in the list the scan returned.
    pub id: usize,
    /// Inode number.
    pub ino: u32,
    /// `i_generation`: tells apart two files that had this number.
    pub generation: u32,
    /// Where the inode came from.
    pub origin: Origin,
    /// File or folder.
    pub kind: Kind,
    /// The name (`#<inode>` when none was found).
    pub name: String,
    /// A name was found.
    pub name_known: bool,
    /// The inode of the folder it was in (0 = unknown).
    pub parent: u32,
    /// The folder it was in, rebuilt (`""` = the root); `None` when the
    /// chain of folders above it is broken.
    pub dir: Option<String>,
    /// Size in bytes.
    pub size: u64,
    /// `mode` of the inode (type and permissions).
    pub mode: u16,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Last access, modification and change (seconds since 1970).
    pub atime: u32,
    /// Modification time.
    pub mtime: u32,
    /// Change time.
    pub ctime: u32,
    /// Deletion time (0 = not known).
    pub dtime: u32,
    /// How much can be recovered.
    pub state: State,
    /// 0 to 100.
    pub confidence: u8,
    /// `NOTE_*` bits.
    pub notes: u32,
    /// Blocks of content (within the size).
    pub blocks_total: u64,
    /// Of those, blocks that are taken by something else now (or could not be
    /// found).
    pub blocks_lost: u64,
    /// The content is encrypted.
    pub encrypted: bool,
    /// The data runs, by logical block; `lost` runs are not read.
    pub runs: Vec<Run>,
    /// Content kept in the inode (inline data).
    pub inline: Option<Vec<u8>>,
    /// What the engine that found the entry needs to copy it again (opaque;
    /// ext2/3/4 keeps the inode as recovered).
    pub native: Native,
}

impl Candidate {
    /// A candidate with nothing filled in, for an engine to fill what it knows.
    pub(crate) fn blank() -> Candidate {
        Candidate {
            id: 0,
            ino: 0,
            generation: 0,
            origin: Origin::Catalog,
            kind: Kind::File,
            name: String::new(),
            name_known: false,
            parent: 0,
            dir: None,
            size: 0,
            mode: 0,
            uid: 0,
            gid: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            dtime: 0,
            state: State::MetadataOnly,
            confidence: 0,
            notes: 0,
            blocks_total: 0,
            blocks_lost: 0,
            encrypted: false,
            runs: Vec::new(),
            inline: None,
            native: Native::default(),
        }
    }
}

/// What a filesystem engine keeps with a candidate so that the copy does not
/// have to search again.
#[derive(Clone, Default)]
pub struct Native(pub Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>);

impl std::fmt::Debug for Native {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "Native(..)" } else { "Native(none)" })
    }
}

impl Candidate {
    /// What the search of `fs` kept to copy this entry: `None` for a folder
    /// (nothing to copy), an error for an entry another search made.
    pub fn content<T: std::any::Any>(&self, fs: &str) -> Result<Option<&T>> {
        if self.kind == Kind::Folder {
            return Ok(None);
        }
        self.native.get::<T>().map(Some).ok_or_else(|| {
            FsError::Unsupported(format!("{fs}: this entry was not found by a {fs} search"))
        })
    }
}

impl Native {
    /// Keeps `value`.
    pub fn new<T: std::any::Any + Send + Sync>(value: T) -> Native {
        Native(Some(std::sync::Arc::new(value)))
    }

    /// The value, when it is a `T`.
    pub fn get<T: std::any::Any>(&self) -> Option<&T> {
        self.0.as_ref().and_then(|a| a.downcast_ref::<T>())
    }
}

impl Candidate {
    /// The whole path, `/dir/name`; with an unknown folder, `?/name`.
    pub fn full_path(&self) -> String {
        match &self.dir {
            Some(d) => format!("{}/{}", d, self.name),
            None => format!("?/{}", self.name),
        }
    }

    /// Whether `note` is set.
    pub fn has_note(&self, note: u32) -> bool {
        self.notes & note != 0
    }
}

/// The step of the scan being run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Reading the journal.
    Journal,
    /// Reading the inode tables.
    Tables,
    /// Looking at the allocated inodes and folders.
    Live,
    /// Reading folder blocks for names.
    Names,
    /// Judging every candidate.
    Judging,
    /// Reading snapshots (APFS).
    Snapshots,
    /// Reading older copies of the metadata (checkpoints, journals).
    Older,
    /// Searching free space and unused record space.
    Slack,
}

/// What the scan reports while it runs.
#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// A new phase begins.
    Phase(Phase),
    /// Bytes of work to add to the total.
    Total(u64),
    /// Bytes of work done.
    Done(u64),
}

/// The scan calls this with each [`Step`]; answering `false` cancels it.
pub type Progress<'a> = &'a mut dyn FnMut(Step) -> bool;

/// Hands one step of a search to its observer. Once the observer has said
/// stop (`false`) it stays stopped: `cancelled` is set and later steps are
/// not reported. Returns whether the search goes on.
pub fn report(step: Progress<'_>, cancelled: &mut bool, s: Step) -> bool {
    if !*cancelled && !step(s) {
        *cancelled = true;
    }
    !*cancelled
}

/// Counts of what the journal still held.
#[derive(Clone, Copy, Debug, Default)]
pub struct JournalInfo {
    /// Transactions found whole in the log.
    pub transactions: u32,
    /// Inodes, names and ranges found in the fast commit area.
    pub fast_commit_records: usize,
}

/// The result of a scan.
#[derive(Debug, Default)]
pub struct Scan {
    /// Everything found, in inode order.
    pub candidates: Vec<Candidate>,
    /// Things worth telling (in English): a journal that could not be read,
    /// groups skipped.
    pub warnings: Vec<String>,
    /// The journal, if it was read.
    pub journal: Option<JournalInfo>,
    /// The scan was stopped before it ended.
    pub cancelled: bool,
}

/// Best name chosen by the scan for the file or folder of this inode, or
/// the placeholder.
pub fn placeholder_name(ino: u32) -> String {
    format!("#{ino}")
}

// The weights every engine's verdict shares, so that the percentages of
// different filesystems can be compared.

/// Nothing can check the content.
pub(crate) const PENALTY_UNVERIFIED: i32 = 15;
/// Found in free space only.
pub(crate) const PENALTY_FREE_SPACE: i32 = 10;

/// The state of a file from what is left of it: `total` units of content, of
/// which `all_gone` says nothing is left and `damaged` that not all is sure.
/// `empty_is_whole` decides for a file with no content to copy.
pub(crate) fn state_of(total: u64, empty_is_whole: bool, all_gone: bool, damaged: bool) -> State {
    match total {
        0 if empty_is_whole => State::Recoverable,
        0 => State::MetadataOnly,
        _ if all_gone => State::MetadataOnly,
        _ if damaged => State::Partial,
        _ => State::Recoverable,
    }
}

/// What the notes of a candidate take from the confidence of a whole file.
pub(crate) fn note_penalties(notes: u32) -> i32 {
    let cost = |note: u32, points: i32| if notes & note != 0 { points } else { 0 };
    cost(NOTE_UNVERIFIED, PENALTY_UNVERIFIED) + cost(NOTE_SIZE_ESTIMATED, 10) + cost(NOTE_REMNANTS, 5)
}

/// The confidence of a file that comes back whole, from 100 minus penalties.
pub(crate) fn whole_confidence(score: i32) -> u8 {
    score.clamp(40, 100) as u8
}

/// The confidence of a partial file with `good` of `total` units intact.
pub(crate) fn partial_confidence(good: u64, total: u64) -> u8 {
    (good.saturating_mul(60) / total.max(1)).clamp(1, 59) as u8
}

/// A volume that can be searched for deleted files. Read only.
pub trait Undelete {
    /// Looks for deleted files and folders. `progress` is told what is being
    /// done; answering `false` cancels the scan (the result says so).
    fn undelete_scan(&self, progress: Progress<'_>) -> Result<Scan>;

    /// Writes the content of `c` into `file` (new and empty). `cancel` is
    /// asked between chunks, `done` gets the bytes written after each.
    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport>;

    /// One line (English) on how the function applies to this filesystem:
    /// what is searched and how sure a result can be.
    fn undelete_scope(&self) -> &'static str;
}

impl Undelete for crate::fs_ext4::Ext4Fs {
    fn undelete_scan(&self, progress: Progress<'_>) -> Result<Scan> {
        crate::fs_ext4::Ext4Fs::undelete_scan(self, progress)
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        crate::fs_ext4::Ext4Fs::undelete_write(self, c, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "inode table, journal, fast commit area and folder blocks"
    }
}
