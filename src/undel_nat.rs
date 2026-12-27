//! What the deleted file searches of APFS, HFS+ and UFS share: building a
//! candidate, rebuilding the folders above it, resolving blocks claimed by
//! two deleted files, judging, and copying a plan of pieces into a host file.
//! The state rules are those of ext4 (`fs_ext4::undel`): "recoverable" only
//! when every byte is verified intact, blocks taken by something else are
//! never read (they stay zeros), and nothing left is "metadata only".

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};

use crate::fs_core::{FsError, Result};
use crate::undel_core::{Candidate, Kind, Origin, State, WriteReport};

/// Bytes copied per request.
pub const CHUNK: u64 = 1 << 20;
/// Most folder levels followed when a path is rebuilt.
pub const MAX_DEPTH: usize = 64;

/// The path of `id` from the root ("/a/b"; empty for the root itself). `up`
/// gives the folder that holds an id and the name it has there, `Some(None)`
/// for the root, and `None` when the chain is broken. No more than `depth`
/// levels are followed.
pub fn path_to_root<I: Copy>(mut id: I, depth: usize, mut up: impl FnMut(I) -> Option<Option<(I, String)>>) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    for _ in 0..depth {
        match up(id)? {
            None => return Some(names.iter().rev().fold(String::new(), |p, n| format!("{p}/{n}"))),
            Some((parent, name)) => {
                names.push(name);
                id = parent;
            }
        }
    }
    None
}
/// The content of the file is shared with a file that exists now.
pub const NOTE_SHARED_LIVE: u32 = 64;
/// The content is the state of a snapshot or an older copy of the metadata,
/// not necessarily the last state before the deletion.
pub const NOTE_AS_OF_COPY: u32 = 128;
/// The data of the file is only known from scattered copies of metadata
/// (no consistent tree), so nothing proves they belong together.
pub const NOTE_SCATTERED: u32 = 256;
/// Part of the content (resource fork, attribute, overflow extents) could
/// not be found.
pub const NOTE_FORK_MISSING: u32 = 512;
/// The content is held by a compressed form that was inflated.
pub const NOTE_COMPRESSED: u32 = 1024;
/// The name was read from slack of a folder, not from the record itself.
pub const NOTE_NAME_SLACK: u32 = 2048;
/// Size taken from the journal of the filesystem.
pub const NOTE_FROM_JOURNAL: u32 = 4096;
/// Blocks are verified free in the bitmap, but the file system cannot show
/// that they were not written and freed again after the deletion.
pub const NOTE_REUSE_UNKNOWN: u32 = 8192;
/// The data fork is empty: the content is the resource fork.
pub const NOTE_RSRC_ONLY: u32 = 1 << 14;
/// The file also had a resource fork, which a host file cannot hold.
pub const NOTE_RSRC_NOT_COPIED: u32 = 1 << 15;
/// Several different copies of the record were found: the newest was taken.
pub const NOTE_VERSIONS: u32 = 1 << 16;

/// Where the bytes of a piece of the file are.
#[derive(Clone, Debug)]
pub enum Src {
    /// At this byte offset of the volume source.
    Disk(u64),
    /// Taken by something else (or unknown): left as zeros.
    Lost,
}

/// A range of the file.
#[derive(Clone, Debug)]
pub struct Piece {
    /// Offset in the file.
    pub at: u64,
    /// Length in bytes.
    pub len: u64,
    pub src: Src,
}

/// How to write a file again: its size and where each piece is. Holes are
/// the gaps between pieces.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub size: u64,
    pub pieces: Vec<Piece>,
    /// Block size, for the count of blocks left as zeros.
    pub unit: u64,
}

/// A new candidate with every field at its neutral value; `ino` is the
/// scan-unique number.
pub fn blank(ino: u32, kind: Kind, name: &str, origin: Origin) -> Candidate {
    Candidate { ino, kind, origin, name: name.to_string(), name_known: true, ..Candidate::blank() }
}

/// The name of a candidate that has none: `#<number>`.
pub fn unnamed(n: u64) -> String {
    format!("#{n}")
}

/// Sorts the list, numbers it and rebuilds the `dir` of every entry whose
/// folder is another entry (`parent` = its `ino`). Entries with `parent` 0
/// keep the `dir` the engine gave them (`None` = unknown).
pub fn finish(mut list: Vec<Candidate>) -> Vec<Candidate> {
    list.sort_by_key(|c| c.ino);
    let by_ino: HashMap<u32, usize> = list
        .iter()
        .enumerate()
        .filter(|(_, c)| c.kind == Kind::Folder)
        .map(|(i, c)| (c.ino, i))
        .collect();
    let dirs: Vec<Option<String>> = (0..list.len())
        .map(|i| {
            if list[i].parent == 0 {
                return list[i].dir.clone();
            }
            let mut names: Vec<&str> = Vec::new();
            let mut up = list[i].parent;
            for _ in 0..MAX_DEPTH {
                let &j = by_ino.get(&up)?;
                let f = &list[j];
                names.push(&f.name);
                if f.parent == 0 {
                    let mut path = f.dir.clone()?;
                    for n in names.iter().rev() {
                        path.push('/');
                        path.push_str(n);
                    }
                    return Some(path);
                }
                up = f.parent;
            }
            None
        })
        .collect();
    for (i, (c, d)) in list.iter_mut().zip(dirs).enumerate() {
        c.id = i;
        c.dir = d;
    }
    list
}

/// A claim on a range of units (blocks, fragments) by a candidate.
#[derive(Clone, Copy, Debug)]
pub struct Claim {
    pub owner: usize,
    pub start: u64,
    pub len: u64,
    /// When the owner wrote it (0 = not known).
    pub time: u64,
}

/// Pairs of overlapping claims compared one by one.
const MAX_CONFLICT_PAIRS: u64 = 1 << 26;

/// Said by a search whose claims overlapped too much to be compared.
pub const TOO_MUCH_OVERLAP: &str = "the deleted files overlap too much to be told apart";

/// Where two claims overlap, the owner that wrote later keeps it; with equal
/// or unknown times neither does. Returns, per claim, the ranges lost
/// (start, len) in the claim's own units, and false when the claims overlapped
/// too much to be compared one by one: whatever of the rest overlaps anything
/// was then taken as lost.
pub fn conflicts(claims: &[Claim]) -> (Vec<Vec<(u64, u64)>>, bool) {
    let mut lost: Vec<Vec<(u64, u64)>> = vec![Vec::new(); claims.len()];
    let mut order: Vec<usize> = (0..claims.len()).collect();
    order.sort_by_key(|&i| claims[i].start);
    let mut active: Vec<usize> = Vec::new();
    let (mut pairs, mut reach) = (0u64, 0u64);
    for &i in &order {
        let a = claims[i];
        let end = a.start.saturating_add(a.len);
        let reached = reach;
        reach = reach.max(end);
        if pairs > MAX_CONFLICT_PAIRS {
            // Damaged tables give every file the same blocks.
            if a.start < reached {
                lost[i].push((a.start, end.min(reached) - a.start));
            }
            continue;
        }
        active.retain(|&j| claims[j].start.saturating_add(claims[j].len) > a.start);
        pairs += active.len() as u64 + 1;
        for &j in &active {
            let b = claims[j];
            if a.owner == b.owner {
                continue;
            }
            let s = a.start.max(b.start);
            let e = end.min(b.start.saturating_add(b.len));
            if s >= e {
                continue;
            }
            let (la, lb) = match (a.time, b.time) {
                (x, y) if x != 0 && y != 0 && x > y => (false, true),
                (x, y) if x != 0 && y != 0 && x < y => (true, false),
                _ => (true, true),
            };
            if la {
                lost[i].push((s, e - s));
            }
            if lb {
                lost[j].push((s, e - s));
            }
        }
        active.push(i);
    }
    (lost, pairs <= MAX_CONFLICT_PAIRS)
}

/// Whether the half open range `start..start+len` meets one of `lost`.
pub fn meets(lost: &[(u64, u64)], start: u64, len: u64) -> bool {
    lost.iter()
        .any(|&(s, l)| s < start.saturating_add(len) && start < s.saturating_add(l))
}

/// The state and confidence of a file from what could be verified. `total`
/// and `lost` count blocks (data that is not a hole); `verified` says every
/// block that is not lost was proved intact; `size` is the size of the file.
pub fn verdict(size: u64, total: u64, lost: u64, verified: bool, cap: u8) -> (State, u8) {
    if size == 0 {
        // Nothing to copy; an empty file is only known to be empty when the
        // record that says so is known to be the last one.
        return if verified { (State::Recoverable, cap.min(90)) } else { (State::MetadataOnly, 10.min(cap)) };
    }
    if total == 0 || lost >= total {
        return (State::MetadataOnly, 10.min(cap));
    }
    if lost == 0 && verified {
        return (State::Recoverable, cap);
    }
    let kept = total.saturating_sub(lost).saturating_mul(100) / total.max(1);
    (State::Partial, (kept as u8).min(cap).min(85))
}

/// Copies `len` bytes of one piece of a recovered file to offset `at` of
/// `file`, `chunk` bytes at a time. `read` gets the offset inside the piece
/// and how many bytes are wanted, and returns at least that many. Returns
/// `false` when cancelled (`rep` says so).
#[allow(clippy::too_many_arguments)] // the parts of one copy loop
pub(crate) fn copy_piece(
    file: &mut std::fs::File,
    at: u64,
    len: u64,
    chunk: u64,
    read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
    cancel: &dyn Fn() -> bool,
    done: &mut dyn FnMut(u64),
    rep: &mut WriteReport,
) -> Result<bool> {
    let mut rel = 0u64;
    while rel < len {
        if cancel() {
            rep.cancelled = true;
            return Ok(false);
        }
        let take = chunk.max(1).min(len - rel) as usize;
        let buf = read(rel, take)?;
        let bytes = buf.get(..take).ok_or_else(|| FsError::Corrupt("short read — truncated image/device".into()))?;
        file.seek(SeekFrom::Start(at + rel)).map_err(FsError::Io)?;
        file.write_all(bytes).map_err(FsError::Io)?;
        rep.written += take as u64;
        done(take as u64);
        rel += take as u64;
    }
    Ok(true)
}

/// Writes `plan` into `file`: the file is made of the plan's size, holes and
/// lost ranges stay zeros, pieces are copied in chunks. `read` fills a buffer
/// from the volume at a byte offset.
pub fn write_plan(
    plan: &Plan,
    read: &dyn Fn(u64, &mut [u8]) -> Result<()>,
    file: &mut std::fs::File,
    cancel: &dyn Fn() -> bool,
    done: &mut dyn FnMut(u64),
) -> Result<WriteReport> {
    let mut rep = WriteReport::default();
    file.set_len(plan.size).map_err(FsError::Io)?;
    for p in &plan.pieces {
        if p.at >= plan.size {
            continue;
        }
        let len = p.len.min(plan.size - p.at);
        match &p.src {
            Src::Lost => rep.zero_blocks += len.div_ceil(plan.unit.max(1)),
            Src::Disk(off) => {
                let mut read_piece = |rel: u64, take: usize| {
                    let mut buf = vec![0u8; take];
                    read(off.saturating_add(rel), &mut buf)?;
                    Ok(buf)
                };
                if !copy_piece(file, p.at, len, CHUNK, &mut read_piece, cancel, done, &mut rep)? {
                    return Ok(rep);
                }
            }
        }
    }
    Ok(rep)
}

/// The runs `(start, count)` of the units in `0..n` for which `pick` is true.
/// `pick` is asked once per unit, in order.
pub fn runs_where(n: u64, mut pick: impl FnMut(u64) -> bool) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut open = None;
    for k in 0..=n {
        match (k < n && pick(k), open) {
            (true, None) => open = Some(k),
            (false, Some(s)) => {
                out.push((s, k - s));
                open = None;
            }
            _ => {}
        }
    }
    out
}

/// Pieces of the file from runs of `(file offset, volume byte offset, len)`,
/// the lost ranges `(offset in the file, len)` carved out as `Lost` pieces.
pub fn carve(runs: &[(u64, u64, u64)], lost: &[(u64, u64)]) -> Vec<Piece> {
    let mut out = Vec::new();
    for &(at, disk, len) in runs {
        let mut cuts: Vec<(u64, u64)> = lost
            .iter()
            .filter(|&&(s, l)| s < at.saturating_add(len) && at < s.saturating_add(l))
            .map(|&(s, l)| (s.max(at), s.saturating_add(l).min(at.saturating_add(len))))
            .collect();
        cuts.sort_unstable();
        let mut pos = at;
        for (s, e) in cuts {
            if s > pos {
                out.push(Piece { at: pos, len: s - pos, src: Src::Disk(disk.saturating_add(pos - at)) });
            }
            let s = s.max(pos);
            if e > s {
                out.push(Piece { at: s, len: e - s, src: Src::Lost });
            }
            pos = pos.max(e);
        }
        let end = at.saturating_add(len);
        if pos < end {
            out.push(Piece { at: pos, len: end - pos, src: Src::Disk(disk.saturating_add(pos - at)) });
        }
    }
    out
}

/// Sorts and joins half-open ranges `(from, to)`.
pub fn merged(v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut set = crate::ranges::Ranges::default();
    for (s, e) in v {
        set.add(s, e);
    }
    set.0.into_iter().collect()
}

/// Whether `b` is inside one of the sorted, joined ranges `r`.
pub fn in_ranges(r: &[(u64, u64)], b: u64) -> bool {
    let i = r.partition_point(|x| x.1 <= b);
    r.get(i).is_some_and(|x| x.0 <= b)
}

/// Whether `[s, e)` touches one of the sorted, joined ranges `r`.
pub fn touches(r: &[(u64, u64)], s: u64, e: u64) -> bool {
    let i = r.partition_point(|x| x.1 <= s);
    r.get(i).is_some_and(|x| x.0 < e)
}

/// Ranges of units that something live uses; answers "is any unit of this
/// range used".
#[derive(Default, Debug)]
pub struct Ranges {
    set: crate::ranges::Ranges,
}

impl Ranges {
    /// Adds `start..start+len`.
    pub fn add(&mut self, start: u64, len: u64) {
        self.set.add(start, start.saturating_add(len));
    }

    /// Whether some unit of `start..start+len` is in the set.
    pub fn meets(&self, start: u64, len: u64) -> bool {
        !self.set.clip(start, start.saturating_add(len)).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_and_carving() {
        let claims = [
            Claim { owner: 0, start: 10, len: 10, time: 5 },
            Claim { owner: 1, start: 15, len: 10, time: 9 },
        ];
        let (lost, complete) = conflicts(&claims);
        assert!(complete);
        assert_eq!(lost[0], vec![(15, 5)]);
        assert!(lost[1].is_empty());
        let p = carve(&[(0, 1000, 100)], &[(10, 20)]);
        assert_eq!(p.len(), 3);
        assert!(matches!(p[1].src, Src::Lost));
        assert!(matches!(p[2].src, Src::Disk(1030)));
        let mut r = Ranges::default();
        r.add(10, 5);
        r.add(15, 5);
        assert!(r.meets(19, 1) && !r.meets(20, 5) && !r.meets(0, 10));
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict(10, 4, 0, true, 90).0, State::Recoverable);
        assert_eq!(verdict(10, 4, 0, false, 90).0, State::Partial);
        assert_eq!(verdict(10, 4, 1, true, 90).0, State::Partial);
        assert_eq!(verdict(10, 4, 4, true, 90).0, State::MetadataOnly);
        assert_eq!(verdict(10, 0, 0, true, 90).0, State::MetadataOnly);
    }

    #[test]
    fn folders_are_rebuilt() {
        let mut a = blank(1, Kind::Folder, "a", Origin::Catalog);
        a.dir = Some(String::new());
        let mut b = blank(2, Kind::Folder, "b", Origin::Catalog);
        b.parent = 1;
        let mut f = blank(3, Kind::File, "f", Origin::Catalog);
        f.parent = 2;
        let mut g = blank(4, Kind::File, "g", Origin::Catalog);
        g.parent = 99;
        let l = finish(vec![f, g, b, a]);
        assert_eq!(l[2].dir.as_deref(), Some("/a/b"));
        assert_eq!(l[1].dir.as_deref(), Some("/a"));
        assert_eq!(l[3].dir, None);
    }
}
