//! What the image containers share: positional file access, a small LRU
//! cache, the opening of backing files with a bounded chain depth, and the
//! decompressors of the compressed clusters and grains.

use super::Container;
use crate::disk::{read_once, write_once};
use std::cell::Cell;
use std::fs::File;
use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use crate::sync_util::unpoisoned;

/// `v` rounded up to a multiple of `to`.
pub(crate) fn round_up(v: u64, to: u64) -> u64 {
    v.div_ceil(to) * to
}

/// Entries written into the tables of an image at a time.
pub(crate) const BATCH: usize = 64;

/// Writes `len` bytes at `offset` cluster by cluster: `one` writes a piece and
/// leaves in the list the table entry to publish, `commit` publishes them, at
/// most [`BATCH`] at a time and always after their data.
pub(crate) fn write_batched<W, U>(
    w: &mut W,
    offset: u64,
    len: usize,
    cluster: u64,
    mut one: impl FnMut(&mut W, Piece, &mut Vec<U>) -> io::Result<()>,
    mut commit: impl FnMut(&mut W, &[U]) -> io::Result<()>,
) -> io::Result<()> {
    let mut pend = Vec::new();
    for piece in pieces(offset, len, cluster) {
        one(w, piece, &mut pend)?;
        if pend.len() >= BATCH {
            commit(w, &pend)?;
            pend.clear();
        }
    }
    commit(w, &pend)
}

/// A sector bitmap (or a sector of one) in memory.
pub(crate) struct Slot<D> {
    /// Which one: a block or a file offset.
    pub key: u64,
    pub data: D,
    /// It has bits that are not in the file.
    pub dirty: bool,
}

/// The sector bitmaps of VHD and VHDX kept in memory, the oldest first. The
/// owner saves the unsaved bits before one makes room.
pub(crate) struct Bitmaps<D> {
    pub slots: Vec<Slot<D>>,
    cap: usize,
}

impl<D> Bitmaps<D> {
    pub(crate) fn new(cap: usize) -> Bitmaps<D> {
        Bitmaps { slots: Vec::new(), cap }
    }

    pub(crate) fn find(&self, key: u64) -> Option<usize> {
        self.slots.iter().position(|s| s.key == key)
    }

    pub(crate) fn is_full(&self) -> bool {
        self.slots.len() >= self.cap
    }

    /// Adds one, the oldest making room, and says where it is.
    pub(crate) fn push(&mut self, key: u64, data: D) -> usize {
        if self.is_full() {
            self.slots.remove(0);
        }
        self.slots.push(Slot { key, data, dirty: false });
        self.slots.len() - 1
    }

    /// Whether half of the room is taken by unsaved ones: time to save.
    pub(crate) fn crowded(&self) -> bool {
        self.slots.iter().filter(|s| s.dirty).count() >= self.cap / 2
    }
}

/// The error of an image that cannot be used: the format and the reason (never
/// a path or a name).
pub fn bad(format: &str, why: impl Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{format}: {why}"))
}

/// An image file read and written at byte offsets.
pub struct ImgFile {
    file: File,
}

impl ImgFile {
    pub fn open(path: &Path, write: bool) -> io::Result<ImgFile> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)?;
        Ok(ImgFile { file })
    }

    pub fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// Reads at `offset` until the buffer is full or the file ends.
    pub fn read_upto(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        read_partial(&self.file, offset, buf)
    }

    /// Reads the whole buffer; a file that ends first is an error.
    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_exact_at(&self.file, offset, buf)
    }

    /// Reads at `offset`; what lies past the end of the file reads as zeros
    /// (a cluster that was allocated but never written).
    pub fn read_zero_padded(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_padded(&self.file, offset, buf)
    }

    pub fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        write_all_at(&self.file, offset, buf)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }
}

#[cfg(test)]
thread_local! {
    /// Writes left before the simulated power cut (unit tests only).
    pub(super) static CUT: Cell<Option<usize>> = const { Cell::new(None) };
}

/// A step that changes a file. Unit tests make the Nth one fail, like a power
/// cut; everywhere else it does nothing.
pub(super) fn cut_point() -> io::Result<()> {
    #[cfg(test)]
    match CUT.get() {
        Some(0) => return Err(io::Error::other("power cut")),
        Some(n) => CUT.set(Some(n - 1)),
        None => {}
    }
    Ok(())
}

/// Reads exactly `buf.len()` bytes at `off`.
pub(super) fn read_exact_at(file: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    if read_partial(file, off, buf)? != buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the file ends inside the image"));
    }
    Ok(())
}

/// Reads at `off`; what is past the end of the file reads as zeros.
pub(super) fn read_padded(file: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    let have = read_partial(file, off, buf)?;
    buf[have..].fill(0);
    Ok(())
}

/// Writes all of `buf` at `off`.
pub(super) fn write_all_at(file: &File, off: u64, buf: &[u8]) -> io::Result<()> {
    cut_point()?;
    let mut total = 0usize;
    while total < buf.len() {
        let n = write_once(file, at(off, total)?, &buf[total..])?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        total += n;
    }
    Ok(())
}

/// Changes the length of the file (a write for the power-cut tests).
pub(super) fn set_len(file: &File, len: u64) -> io::Result<()> {
    cut_point()?;
    file.set_len(len)
}

/// A fresh random 16-byte identifier (the hasher keys come from the OS).
pub(super) fn new_id() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 16];
    for half in out.chunks_mut(8) {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        h.write_u128(t);
        half.copy_from_slice(&h.finish().to_le_bytes());
    }
    out
}

/// A number that is not meant to be secret, only to differ.
pub(super) fn random_u32() -> u32 {
    let id = new_id();
    u32::from_le_bytes([id[0], id[1], id[2], id[3]])
}

/// Reads up to `buf.len()` bytes at `off`, stopping at the end of the file.
pub(super) fn read_partial(file: &File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        let n = read_once(file, at(off, total)?, &mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// `offset + done`, an error when it is past any file.
fn at(offset: u64, done: usize) -> io::Result<u64> {
    offset
        .checked_add(done as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file offset overflow"))
}

/// Whether a file begins with `magic`, `read` filling from its first byte:
/// how a format says a file is one of its images.
pub(super) fn has_signature(magic: &[u8], read: impl FnOnce(&mut [u8]) -> io::Result<usize>) -> io::Result<bool> {
    let mut head = vec![0u8; magic.len()];
    Ok(read(&mut head)? == magic.len() && head == magic)
}

/// A whole cluster (or grain) of `size` bytes with `data` at `inoff`: what
/// `old` gives fills the rest, and is not asked for when `data` covers it all.
pub(super) fn patched(
    size: usize,
    inoff: usize,
    data: &[u8],
    old: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Vec<u8>> {
    if data.len() == size {
        return Ok(data.to_vec());
    }
    let mut whole = old()?;
    whole[inoff..inoff + data.len()].copy_from_slice(data);
    Ok(whole)
}

/// The whole units of `unit` bytes that a write of `chunk` at `boff` touches,
/// the edges completed with what `read` gives there, and where they start.
pub(super) fn edge_span(
    boff: u64,
    chunk: &[u8],
    unit: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<(u64, Vec<u8>)> {
    let first = boff / unit * unit;
    let end = at(boff, chunk.len())?;
    let last = end
        .checked_next_multiple_of(unit)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file offset overflow"))?;
    let mut span = vec![0u8; (last - first) as usize];
    let u = unit as usize;
    if boff != first {
        read(first, &mut span[..u])?;
    }
    if end != last {
        let n = span.len() - u;
        read(last - unit, &mut span[n..])?;
    }
    let at = (boff - first) as usize;
    span[at..at + chunk.len()].copy_from_slice(chunk);
    Ok((first, span))
}

/// `%3A` becomes `:`; what is not a valid escape stays as it is.
pub(super) fn percent_decode(name: &[u8]) -> String {
    let mut out = Vec::with_capacity(name.len());
    let mut i = 0;
    while i < name.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (name[i], name.get(i + 1).and_then(|&b| hex(b)), name.get(i + 2).and_then(|&b| hex(b))) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// UTF-16 text, big or little endian, up to the first NUL.
pub(super) fn utf16_text(data: &[u8], big: bool) -> String {
    let units = data.chunks_exact(2).map(|c| {
        let pair = [c[0], c[1]];
        if big { u16::from_be_bytes(pair) } else { u16::from_le_bytes(pair) }
    });
    char::decode_utf16(units.take_while(|&u| u != 0))
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Why deflate data did not expand into the limit given.
type InflateError = miniz_oxide::inflate::DecompressError;

fn decompress(data: &[u8], max: usize, zlib: bool) -> Result<Vec<u8>, InflateError> {
    use miniz_oxide::inflate::{decompress_to_vec_with_limit, decompress_to_vec_zlib_with_limit};
    if zlib {
        decompress_to_vec_zlib_with_limit(data, max)
    } else {
        decompress_to_vec_with_limit(data, max)
    }
}

/// Deflate data, raw or zlib, that must end within `max` bytes; `None` when it
/// is damaged or holds more.
pub(super) fn inflate_strict(data: &[u8], max: usize, zlib: bool) -> Option<Vec<u8>> {
    decompress(data, max, zlib).ok()
}

/// The part of a span that lies inside one chunk.
pub struct Piece {
    /// Where it starts on the disk.
    pub pos: u64,
    /// The number of the chunk.
    pub index: u64,
    /// Where it starts inside the chunk.
    pub within: u64,
    /// Where it lies in the caller's buffer.
    pub range: std::ops::Range<usize>,
}

/// The `len` bytes at `offset` cut at the borders of chunks of `chunk` bytes.
/// `chunk` is not zero (the formats check it when they open).
pub fn pieces(offset: u64, len: usize, chunk: u64) -> impl Iterator<Item = Piece> {
    debug_assert!(chunk > 0);
    let mut done = 0usize;
    std::iter::from_fn(move || {
        if done >= len {
            return None;
        }
        let pos = offset.saturating_add(done as u64);
        let within = pos % chunk;
        let n = (len - done).min(usize::try_from(chunk - within).unwrap_or(usize::MAX));
        let range = done..done + n;
        done += n;
        Some(Piece { pos, index: pos / chunk, within, range })
    })
}

/// The runs of equal presence among the sectors of `sector` bytes under
/// `boff..boff + len` of a block: (where in those `len` bytes, whether
/// `present` says the sectors are there).
pub fn sector_runs(
    boff: u64,
    len: usize,
    sector: u64,
    present: impl Fn(u64) -> bool,
) -> impl Iterator<Item = (std::ops::Range<usize>, bool)> {
    debug_assert!(sector > 0);
    let mut i = 0usize;
    std::iter::from_fn(move || {
        if i >= len {
            return None;
        }
        let sector_of = |at: usize| boff.saturating_add(at as u64) / sector;
        let here = present(sector_of(i));
        let mut j = i;
        while j < len && present(sector_of(j)) == here {
            // where the next sector starts, past the end if it cannot be said
            let next = sector_of(j).saturating_add(1).saturating_mul(sector).saturating_sub(boff);
            j = usize::try_from(next).ok().filter(|&n| n > j).unwrap_or(len);
        }
        let run = i..j.min(len);
        i = run.end;
        Some((run, here))
    })
}

/// Lengthens a read of `n` bytes at `pos` by the following chunks (of at most
/// `avail` bytes in all) while `follows` (chunk number, bytes so far) says
/// they are stored right after it.
pub fn coalesce<E>(
    pos: u64,
    mut n: usize,
    avail: usize,
    chunk: u64,
    mut follows: impl FnMut(u64, usize) -> Result<bool, E>,
) -> Result<usize, E> {
    while n < avail && follows(pos.saturating_add(n as u64) / chunk, n)? {
        n += (avail - n).min(chunk as usize);
    }
    Ok(n)
}

/// A small cache that drops the entry used longest ago. The capacities are a
/// few dozen, so the entries are searched one by one.
pub struct Lru<V> {
    cap: usize,
    items: Vec<(u64, V)>,
}

impl<V> Lru<V> {
    pub fn new(cap: usize) -> Lru<V> {
        Lru {
            cap: cap.max(1),
            items: Vec::new(),
        }
    }

    /// The entry for `key`, now the most recently used.
    pub fn get(&mut self, key: u64) -> Option<&mut V> {
        let at = self.items.iter().position(|(k, _)| *k == key)?;
        let last = self.items.len() - 1;
        self.items[at..].rotate_left(1);
        self.items.get_mut(last).map(|(_, v)| v)
    }

    /// The entry for `key`, read by `load` when it is not cached.
    pub fn get_or_load<E>(&mut self, key: u64, load: impl FnOnce() -> Result<V, E>) -> Result<&mut V, E> {
        if self.get(key).is_none() {
            let value = load()?;
            self.put(key, value);
        }
        // Found or just put: it is the newest, the last one.
        let last = self.items.len() - 1;
        Ok(&mut self.items[last].1)
    }

    pub fn put(&mut self, key: u64, value: V) {
        if let Some(at) = self.items.iter().position(|(k, _)| *k == key) {
            self.items.remove(at);
        } else if self.items.len() >= self.cap {
            self.items.remove(0);
        }
        self.items.push((key, value));
    }

    /// Drops the oldest entries, keeping one, while `over` says there is too
    /// much.
    pub fn trim(&mut self, over: impl Fn(&mut dyn Iterator<Item = &V>) -> bool) {
        while self.items.len() > 1 && over(&mut self.items.iter().map(|i| &i.1)) {
            self.items.remove(0);
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// The most backing files or parents one image may stack (also stops a
/// chain that leads back to itself).
pub(super) const MAX_DEPTH: u32 = 16;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// One level of backing file or parent being opened on this thread; every
/// format counts on it, so a chain that mixes them has one limit.
pub(super) struct DepthGuard;

impl DepthGuard {
    pub(super) fn enter() -> Option<DepthGuard> {
        let d = DEPTH.get();
        if d >= MAX_DEPTH {
            return None;
        }
        DEPTH.set(d + 1);
        Some(DepthGuard)
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        DEPTH.set(DEPTH.get().saturating_sub(1));
    }
}

/// A plain file used as the backing disk or the parent of an image.
struct RawImage {
    file: ImgFile,
    len: u64,
}

impl Container for RawImage {
    fn format(&self) -> String {
        "raw".into()
    }
    fn size(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.len - offset) as usize;
        self.file.read_upto(offset, &mut buf[..want])
    }
}

/// A UNC path (`\\server\share`, or `//server/share`): looking at it makes Windows contact the
/// server, which an image must not be able to cause.
pub(super) fn is_network_path(name: &str) -> bool {
    name.starts_with("\\\\") || name.starts_with("//")
}

/// Whether `name` is a plain file name or path, not a protocol (`nbd:`,
/// `json:`, `http://`) that would reach something other than a file.
fn is_file_name(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') || is_network_path(name) {
        return false;
    }
    match name.find(':') {
        None => true,
        // `C:\dir\file` on Windows
        Some(1) => name.as_bytes()[0].is_ascii_alphabetic(),
        Some(_) => false,
    }
}

/// Reads a table of `count` entries of `width` bytes a piece at a time,
/// each entry checked as it comes: a table that cannot be right is refused
/// before memory is spent on all of it, and one too large for the memory
/// there is fails instead of stopping the program.
pub(super) fn read_table<T>(
    format: &str,
    count: u64,
    width: usize,
    mut read: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
    mut entry: impl FnMut(&[u8]) -> io::Result<T>,
) -> io::Result<Vec<T>> {
    let too_big = || bad(format, "the block table is too large for the memory there is");
    let n = usize::try_from(count).map_err(|_| too_big())?;
    let mut table = Vec::new();
    table.try_reserve_exact(n).map_err(|_| too_big())?;
    let per_piece = (1usize << 20) / width;
    let mut raw = vec![0u8; per_piece.min(n) * width];
    while table.len() < n {
        let k = per_piece.min(n - table.len());
        read((table.len() * width) as u64, &mut raw[..k * width])?;
        for bytes in raw[..k * width].chunks_exact(width) {
            table.push(entry(bytes)?);
        }
    }
    Ok(table)
}

/// Whether `parent` is neither in the folder of `child` nor below it (links
/// followed).
fn outside_folder(child: &Path, parent: &Path) -> bool {
    let dir = child.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    match (std::fs::canonicalize(dir), std::fs::canonicalize(parent)) {
        (Ok(dir), Ok(parent)) => !parent.starts_with(dir),
        _ => true,
    }
}

/// An image says by itself where its parent is, so a parent outside the
/// image's folder is opened only when the user agrees. A yes holds while the
/// program runs: the same pair is opened again by searches and copies.
pub(super) fn allow_parent(format: &str, child: &Path, parent: &Path) -> io::Result<()> {
    static ALLOWED: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());
    if !outside_folder(child, parent) {
        return Ok(());
    }
    let pair = (child.to_path_buf(), parent.to_path_buf());
    if unpoisoned(&ALLOWED).contains(&pair) {
        return Ok(());
    }
    // Not under the lock: the question waits for the user.
    if super::ASK_PARENT.get().is_some_and(|ask| ask(child, parent)) {
        unpoisoned(&ALLOWED).push(pair);
        return Ok(());
    }
    Err(bad(
        format,
        "the parent image is outside the folder of the image and was not opened".to_string(),
    ))
}

/// Opens the backing disk or parent `name` (`what` says which, for the
/// messages) of an image of `format` at `child`. `raw` forces a
/// plain file; otherwise the signature decides (another container, or a plain
/// file). A name that is missing, is not a file name or leads too deep gives
/// an error naming the format.
pub fn open_backing(
    format: &str,
    what: &str,
    child: &Path,
    name: &str,
    raw: bool,
) -> io::Result<Box<dyn Container>> {
    if !is_file_name(name) {
        return Err(bad(format, format!("the {what} is not a plain file name")));
    }
    let Some(_guard) = DepthGuard::enter() else {
        return Err(bad(format, format!("the {what} chain is too long")));
    };
    let full = child.parent().unwrap_or_else(|| Path::new(".")).join(name);
    let missing = || bad(format, format!("the {what} is missing or cannot be opened"));
    if !full.is_file() {
        return Err(missing());
    }
    allow_parent(format, child, &full)?;
    if !raw && let Some(c) = super::open(&full.to_string_lossy(), false)? {
        return Ok(c);
    }
    let file = ImgFile::open(&full, false).map_err(|_| missing())?;
    let len = file.len()?;
    Ok(Box::new(RawImage { file, len }))
}

/// Reads from a container until the buffer is full or the disk ends.
pub fn read_full(c: &dyn Container, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        let n = c.read_at(offset + total as u64, &mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Deflate data expanded to at most `max` bytes: raw (QCOW2) or in a zlib
/// wrapper (VMDK). The result is what the stream holds, or its first `max`
/// bytes when it holds more; `None` when the stream is damaged.
pub fn inflate(data: &[u8], max: usize, zlib: bool) -> Option<Vec<u8>> {
    use miniz_oxide::inflate::TINFLStatus;
    match decompress(data, max, zlib) {
        Ok(v) => Some(v),
        Err(e) if e.status == TINFLStatus::HasMoreOutput => Some(e.output),
        // QCOW2 stops once the cluster is complete, with the end of the
        // stream not reached
        Err(e) if e.output.len() == max => Some(e.output),
        Err(_) => None,
    }
}

/// One zstd frame, expanded to exactly `len` bytes (data after the frame is
/// ignored).
pub fn unzstd(data: &[u8], len: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut input = data;
    let mut dec = ruzstd::decoding::StreamingDecoder::new(&mut input).ok()?;
    let mut out = vec![0u8; len];
    let mut got = 0usize;
    while got < len {
        let n = dec.read(&mut out[got..]).ok()?;
        if n == 0 {
            break;
        }
        got += n;
    }
    (got == len).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_reach_the_network_or_a_protocol_are_refused() {
        assert!(is_file_name("base.qcow2") && is_file_name("../base.qcow2") && is_file_name("C:\\img\\base.vhd"));
        assert!(!is_file_name("\\\\server\\share\\base.img") && !is_file_name("//server/share/base.img"));
        assert!(!is_file_name("nbd:host:10809") && !is_file_name("json:{}") && !is_file_name(""));
    }

    #[test]
    fn a_parent_below_the_image_folder_is_not_outside_it() {
        let dir = std::env::temp_dir().join(format!("rfm-parent-{}", std::process::id()));
        let images = dir.join("images");
        std::fs::create_dir_all(images.join("base")).unwrap();
        for f in ["images/child.qcow2", "images/base/p.qcow2", "other.qcow2"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let child = images.join("child.qcow2");
        assert!(!outside_folder(&child, &images.join("base").join("p.qcow2")));
        assert!(outside_folder(&child, &images.join("..").join("other.qcow2")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lru_drops_the_oldest() {
        let mut c: Lru<u8> = Lru::new(2);
        c.put(1, 10);
        c.put(2, 20);
        assert_eq!(c.get(1).copied(), Some(10));
        c.put(3, 30);
        assert!(c.get(2).is_none());
        assert_eq!(c.get(1).copied(), Some(10));
        assert_eq!(c.get(3).copied(), Some(30));
    }

    #[test]
    fn names_that_are_not_files() {
        assert!(is_file_name("base.qcow2"));
        assert!(is_file_name("../base.qcow2"));
        assert!(is_file_name("C:\\disks\\base.qcow2"));
        assert!(!is_file_name("nbd://host/export"));
        assert!(!is_file_name("json:{\"driver\":\"file\"}"));
        assert!(!is_file_name(""));
    }

    #[test]
    fn inflate_stops_at_the_limit() {
        let raw = miniz_oxide::deflate::compress_to_vec(&[b'a'; 4], 6);
        assert_eq!(inflate(&raw, 4, false).as_deref(), Some(&[b'a'; 4][..]));
        assert_eq!(inflate(&raw, 9, false).as_deref(), Some(&[b'a'; 4][..]));
        assert_eq!(inflate(&raw, 2, false).as_deref(), Some(&[b'a'; 2][..]));
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&[b'b'; 9], 6);
        assert_eq!(inflate(&z, 20, true).as_deref(), Some(&[b'b'; 9][..]));
        assert!(inflate(&z[..z.len() / 2], 20, true).is_none());
        assert!(inflate(&[0xff; 8], 20, false).is_none());
    }
}
