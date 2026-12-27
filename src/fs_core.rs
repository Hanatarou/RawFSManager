//! fs_core — shared types for the filesystem access layers (errors, metadata, entries, the `FileSystem` trait).
//!
//! Implemented by the read/write layers (fs_ext4, fs_btrfs).

use crate::sync_util::unpoisoned;
use std::fmt;

/// The longest symbolic link the engines that read one whole accept.
pub const MAX_LINK_BYTES: u64 = 64 * 1024;

/// The whole of a file of `size` bytes, refused past `limit`, as `read` fills
/// it (which tells how much it did).
pub(crate) fn read_whole(size: u64, limit: u64, read: impl FnOnce(&mut [u8]) -> Result<usize>) -> Result<Vec<u8>> {
    if size > limit {
        return Err(FsError::Unsupported(format!("file is larger than the {limit} byte limit")));
    }
    let len = usize::try_from(size).map_err(|_| FsError::Unsupported("file is too large for memory".into()))?;
    let mut v = vec![0u8; len];
    let n = read(&mut v)?;
    v.truncate(n);
    Ok(v)
}

/// Errors produced by the filesystem access layers.
#[derive(Debug)]
pub enum FsError {
    /// I/O error on the data source (image or raw device).
    Io(std::io::Error),
    /// The data does not look like a valid filesystem.
    BadImage(String),
    /// Valid filesystem, but with a feature unsupported in this version.
    Unsupported(String),
    /// "Dirty" filesystem: needs journal replay before normal use.
    Dirty(String),
    /// Inconsistent on-disk structure (detected corruption).
    Corrupt(String),
    /// Nonexistent path.
    NotFound(String),
    /// Directory operation applied to a non-directory.
    NotADirectory(String),
    /// File operation applied to a non-file.
    NotAFile(String),
    /// Write refused for safety (precondition not met).
    WriteRefused(String),
}

impl FsError {
    /// An internal rule that did not hold. The guards around it should make
    /// this impossible; if they ever fail, the operation ends with an error
    /// instead of taking the program down.
    pub(crate) fn broken(what: &str) -> FsError {
        debug_assert!(false, "broken invariant: {what}");
        FsError::Corrupt(format!("internal check failed: {what}"))
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsError::Io(e) => write!(f, "I/O error: {}", e),
            FsError::BadImage(m) => write!(f, "invalid image/device: {}", m),
            FsError::Unsupported(m) => write!(f, "unsupported feature: {}", m),
            FsError::Dirty(m) => write!(f, "filesystem needs recovery (journal replay): {}", m),
            FsError::Corrupt(m) => write!(f, "corrupted structure: {}", m),
            FsError::NotFound(p) => write!(f, "not found: {}", p),
            FsError::NotADirectory(p) => write!(f, "not a directory: {}", p),
            FsError::NotAFile(p) => write!(f, "not a regular file: {}", p),
            FsError::WriteRefused(m) => write!(f, "write refused for safety: {}", m),
        }
    }
}

impl std::error::Error for FsError {}

impl From<std::io::Error> for FsError {
    fn from(e: std::io::Error) -> Self {
        FsError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, FsError>;

/// General filesystem metadata.
#[derive(Debug, Clone, Default)]
pub struct FsInfo {
    pub kind: String,
    pub label: String,
    pub uuid: String,
    pub block_size: u64,
    pub block_count: u64,
    pub free_blocks: u64,
    pub free_inodes: u64,
    /// Names of the features declared on-disk (extents, 64bit, metadata_csum...).
    pub features: Vec<String>,
    /// Bits declared but unknown to this version.
    pub unknown_features: Vec<String>,
    /// true if the journal contains pending transactions (filesystem not unmounted cleanly).
    pub needs_journal_recovery: bool,
    pub warnings: Vec<String>,
}

/// A time kept by a volume: seconds since 1970-01-01 UTC and nanoseconds.
pub type Stamp = (i64, u32);

/// A `Stamp` from what a volume keeps; all zero means none was kept, and a
/// nanosecond count that is not one is dropped.
pub fn stamp(secs: i64, nanos: u32) -> Option<Stamp> {
    let nanos = if nanos < 1_000_000_000 { nanos } else { 0 };
    (secs != 0 || nanos != 0).then_some((secs, nanos))
}

/// A `Stamp` from nanoseconds since 1970.
pub fn stamp_of_nanos(nanos: u64) -> Option<Stamp> {
    stamp((nanos / 1_000_000_000) as i64, (nanos % 1_000_000_000) as u32)
}

/// A `Stamp` from the HFS clock: seconds since 1904, zero for none.
pub fn mac_stamp(secs: u32) -> Option<Stamp> {
    (secs != 0).then(|| (i64::from(secs) - 2_082_844_800, 0))
}

/// The times of an entry; `None` where the format keeps none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Times {
    pub modified: Option<Stamp>,
    pub created: Option<Stamp>,
    pub accessed: Option<Stamp>,
}

/// Directory entry (or lookup result).
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub inode: u64,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mode: u32,
    /// Linux marks: 1 = immutable, 2 = append-only.
    pub marks: u8,
    pub times: Times,
}

impl Entry {
    /// A folder record whose inode cannot be read: listed by its name alone,
    /// so that it does not vanish; opening it reports the damage.
    pub fn unreadable(name: String, inode: u64, is_dir: bool) -> Entry {
        Entry { name, inode, is_dir, is_symlink: false, size: 0, mode: 0, marks: 0, times: Times::default() }
    }

    pub fn type_char(&self) -> char {
        if self.is_symlink {
            'l'
        } else if self.is_dir {
            'd'
        } else {
            '-'
        }
    }

    /// Unix-style permission string (rwxrwxrwx; `s` and `t` show the special
    /// bits as `ls -l` does).
    pub fn mode_str(&self) -> String {
        crate::perm::symbolic((self.mode & 0o7777) as u16, self.is_dir)
            .chars()
            .skip(1)
            .collect()
    }

    /// The letters of the Linux marks (`i`, `a`), empty when there are none.
    pub fn marks_str(&self) -> String {
        let mut s = String::new();
        if self.marks & 1 != 0 {
            s.push('i');
        }
        if self.marks & 2 != 0 {
            s.push('a');
        }
        s
    }
}

/// Read interface to a filesystem (no writing).
pub trait FileSystem {
    fn info(&self) -> FsInfo;
    /// Resolves an absolute path ("/a/b/c") and returns the final entry.
    fn lookup(&self, path: &str) -> Result<Entry>;
    /// Lists the children of the directory at the given path.
    fn list(&self, path: &str) -> Result<Vec<Entry>>;
    /// Reads up to `buf.len()` bytes from the file starting at `offset`.
    /// Returns the amount actually read (0 = end of file). `buf` may be longer
    /// than what is left of the file: only the returned count is filled, and
    /// the rest of `buf` must not be taken as file content.
    fn read_file(&self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize>;
    /// Reads the whole file, with a safety cap of `limit` bytes.
    fn read_file_all(&self, path: &str, limit: u64) -> Result<Vec<u8>>;

    /// The encrypted parts of the volume that are still locked (an encrypted
    /// dataset, volume or folder policy). Empty when nothing is locked or the
    /// format has no encryption. Locked parts read as `Unsupported`.
    fn locked(&self) -> Vec<LockedPart> {
        Vec::new()
    }

    /// Unlocks one part returned by `locked` with the secret the user typed
    /// (a passphrase or a raw key; `LockedPart::accepts` says which). A wrong
    /// secret returns `FsError::WriteRefused` and changes nothing. The secret
    /// is never logged.
    fn unlock(&mut self, part: &str, _secret: &str) -> Result<()> {
        Err(FsError::Unsupported(format!(
            "this volume has no encryption support ({part})"
        )))
    }
}

/// What kind of secret a locked part accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// A passphrase.
    Passphrase,
    /// A raw key written in hexadecimal.
    RawKey,
    /// Either of the two.
    Either,
}

/// An encrypted part of a volume that is locked.
#[derive(Debug, Clone)]
pub struct LockedPart {
    /// Identifier passed back to `unlock`.
    pub id: String,
    /// What the user sees in the key window: the volume, dataset or folder.
    pub label: String,
    /// The secret it accepts.
    pub accepts: SecretKind,
}

/// Splits an absolute path into components; rejects `..` (unsupported).
pub fn split_path(path: &str) -> Result<Vec<String>> {
    if path.split('/').any(|c| c == "..") {
        return Err(FsError::Unsupported(
            "paths with '..' are not supported in this version".into(),
        ));
    }
    let out: Vec<String> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .map(|c| c.to_string())
        .collect();
    Ok(out)
}

/// Splits "/a/b/c" into ("/a/b", "c"); None for the root.
pub fn split_parent(path: &str) -> Result<Option<(String, String)>> {
    let mut parts = split_path(path)?;
    Ok(parts.pop().map(|name| (format!("/{}", parts.join("/")), name)))
}

/// Formats bytes into human-readable units (KiB up to PiB).
pub fn human_bytes(n: u64) -> String {
    const K: f64 = 1024.0;
    let v = n as f64;
    if v >= K * K * K * K * K {
        format!("{:.1} PiB", v / (K * K * K * K * K))
    } else if v >= K * K * K * K {
        format!("{:.1} TiB", v / (K * K * K * K))
    } else if v >= K * K * K {
        format!("{:.1} GiB", v / (K * K * K))
    } else if v >= K * K {
        format!("{:.1} MiB", v / (K * K))
    } else if v >= K {
        format!("{:.1} KiB", v / K)
    } else {
        format!("{} B", n)
    }
}

/// Lower-case hexadecimal text of some bytes.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(any(test, feature = "testing"))]
/// The bytes of hexadecimal text (blanks are skipped). Meant for literals
/// and manifests that are known to be well formed: anything else panics.
pub fn unhex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// An error of an exact read: the end of the source becomes `short()`, any
/// other error stays what it is.
pub(crate) fn eof_or(e: std::io::Error, short: impl FnOnce() -> FsError) -> FsError {
    match e.kind() {
        std::io::ErrorKind::UnexpectedEof => short(),
        _ => e.into(),
    }
}

/// Fills `buf` from `off`; a source that ends first is a bad image, said
/// with `short`.
pub(crate) fn read_or_short(
    src: &dyn crate::disk::DiskSource,
    off: u64,
    buf: &mut [u8],
    short: &str,
) -> std::result::Result<(), FsError> {
    crate::disk::read_exact_at(src, off, buf).map_err(|e| eof_or(e, || FsError::BadImage(short.into())))
}

/// The current time as (seconds, nanoseconds) since the Unix epoch.
pub fn now() -> (i64, u32) {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

/// The first 16 bytes of `b` as a UUID in the usual text form.
pub fn uuid_text(b: &[u8]) -> String {
    // Missing bytes of a short slice show as zero.
    let mut id = [0u8; 16];
    let n = b.len().min(16);
    id[..n].copy_from_slice(&b[..n]);
    let h: Vec<String> = id.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", h[0..4].concat(), h[4..6].concat(), h[6..8].concat(), h[8..10].concat(), h[10..16].concat())
}

/// The directory-entry file type (1 file, 2 directory, 3 char, 4 block,
/// 5 fifo, 6 socket, 7 symlink; 0 unknown) of a POSIX mode.
pub fn dirent_type(mode: u16) -> u8 {
    match mode & 0xF000 {
        0x8000 => 1,
        0x4000 => 2,
        0x2000 => 3,
        0x6000 => 4,
        0x1000 => 5,
        0xC000 => 6,
        0xA000 => 7,
        _ => 0,
    }
}

/// Block access of the Reiser engines: the volume, the journal overlay over
/// it and a cache of formatted blocks.
pub(crate) struct OverlayIo {
    /// The engine, for the error messages.
    pub name: &'static str,
    pub src: Box<dyn crate::disk::DiskSource>,
    pub base: u64,
    pub bs: u64,
    pub nblocks: u64,
    /// Block → where the journal holds its newer content.
    pub overlay: std::collections::HashMap<u64, u64>,
    pub cache: BlockCache,
}

impl OverlayIo {
    /// Bytes of block `block` where it is on the volume (no overlay).
    pub fn raw_at(&self, block: u64, skip: usize, out: &mut [u8]) -> Result<()> {
        let name = self.name;
        let at = block
            .checked_mul(self.bs)
            .and_then(|b| b.checked_add(skip as u64))
            .and_then(|b| b.checked_add(self.base))
            .ok_or_else(|| FsError::Corrupt(format!("{name}: block number overflow")))?;
        crate::disk::read_exact_at(&*self.src, at, out)
            .map_err(|e| eof_or(e, || FsError::BadImage(format!("{name}: the volume ends early"))))
    }

    /// Block `n` as the journal leaves it (the overlay first).
    pub fn read(&self, n: u64, skip: usize, out: &mut [u8]) -> Result<()> {
        if n >= self.nblocks {
            return Err(FsError::Corrupt(format!("{}: block {n} is past the end of the volume", self.name)));
        }
        if skip >= self.bs as usize {
            return Err(FsError::Corrupt(format!("{}: an offset past the end of block {n}", self.name)));
        }
        self.raw_at(self.overlay.get(&n).copied().unwrap_or(n), skip, out)
    }

    /// A formatted block, cached.
    pub fn block(&self, n: u64) -> Result<std::sync::Arc<Vec<u8>>> {
        self.cache.get_or_load(n, || {
            let mut b = vec![0u8; self.bs as usize];
            self.read(n, 0, &mut b)?;
            Ok(b)
        })
    }

    /// `out.len()` bytes from `skip` bytes into block `first`, over as many
    /// blocks as that takes.
    pub fn read_run(&self, first: u64, skip: usize, out: &mut [u8]) -> Result<()> {
        if self.overlay.is_empty() {
            let last = first.saturating_add(((skip + out.len()) as u64).div_ceil(self.bs));
            if last > self.nblocks {
                return Err(FsError::Corrupt(format!("{}: file data is past the end of the volume", self.name)));
            }
            return self.raw_at(first, skip, out);
        }
        let bs = self.bs as usize;
        let (mut done, mut blk, mut skip) = (0usize, first.saturating_add((skip / bs) as u64), skip % bs);
        while done < out.len() {
            let take = (self.bs as usize - skip).min(out.len() - done);
            self.read(blk, skip, &mut out[done..done + take])?;
            done += take;
            blk += 1;
            skip = 0;
        }
        Ok(())
    }
}

/// A volume UUID in its usual text form, empty when it is all zeros.
pub(crate) fn uuid_text_or_empty(u: &[u8; 16]) -> String {
    if u.iter().all(|&b| b == 0) {
        return String::new();
    }
    uuid_text(u)
}

/// What a rename does when something already has the new name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnTarget {
    Refuse,
    Replace,
}

/// Blocks read from a volume, kept up to a fixed count: when it is full the
/// oldest quarter makes room.
pub struct BlockCache {
    cap: usize,
    blocks: std::sync::Mutex<Cached>,
}

#[derive(Default)]
struct Cached {
    map: std::collections::HashMap<u64, std::sync::Arc<Vec<u8>>>,
    /// The numbers in `map`, the one cached longest ago first.
    order: std::collections::VecDeque<u64>,
}

impl BlockCache {
    pub fn new(cap: usize) -> BlockCache {
        BlockCache { cap, blocks: std::sync::Mutex::default() }
    }

    /// Block `n`, from the cache or read by `load`.
    pub fn get_or_load(&self, n: u64, load: impl FnOnce() -> Result<Vec<u8>>) -> Result<std::sync::Arc<Vec<u8>>> {
        if let Some(b) = unpoisoned(&self.blocks).map.get(&n) {
            return Ok(b.clone());
        }
        let b = std::sync::Arc::new(load()?);
        // no capacity: no cache
        if self.cap == 0 {
            return Ok(b);
        }
        let mut c = unpoisoned(&self.blocks);
        if c.map.len() >= self.cap {
            for _ in 0..(self.cap / 4).max(1) {
                let Some(old) = c.order.pop_front() else { break };
                c.map.remove(&old);
            }
        }
        // another thread may have loaded it meanwhile
        if c.map.insert(n, b.clone()).is_none() {
            c.order.push_back(n);
        }
        drop(c);
        Ok(b)
    }
}
