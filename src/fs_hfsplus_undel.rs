//! Deleted file recovery for HFS+ and HFSX (journaled or not). Read only.
//!
//! When a file is deleted the catalog drops its file record (and its thread
//! record), the extents overflow file drops its extra extents and the
//! allocation bitmap frees its blocks. What stays, and how sure it is:
//! - the **journal** (`.journal`): retired transactions are not erased, so
//!   older images of catalog, extents overflow and attribute nodes are still
//!   in the circular buffer. The record is whole (key, forks, dates).
//! - **free catalog nodes** (nodes that left the tree after a merge): their
//!   bytes are untouched, so the records in them are whole too.
//! - the **unused area of live nodes**: a deleted record leaves bytes after
//!   the last record; it survives only when it was the last one or sat in
//!   front of records that were shorter.
//!
//! A file is "recoverable" only when the record is whole and every block of
//! its forks is free in the allocation bitmap and used by no live fork;
//! blocks taken now are left out (zeros); blocks of two deleted files that
//! overlap go to the one written later. Hard links are followed to the
//! `iNode` record, compressed files are inflated (decmpfs).

use super::btree::{self, KIND_LEAF, Node, Run, Tree, key_len};
use super::decmpfs::{self, CHUNK};
use super::format::*;
use super::unicode as uni;
use super::{HfsPlus, mode_of, record_runs};
use crate::fs_core::{FsError, Result};
use crate::undel_core::{Candidate, Kind, Native, Origin, Phase, Progress, Scan, State, Step, Undelete, WriteReport};
use crate::undel_nat::{
    Claim, NOTE_AS_OF_COPY, NOTE_COMPRESSED, NOTE_FORK_MISSING, NOTE_REUSE_UNKNOWN, NOTE_RSRC_NOT_COPIED, NOTE_RSRC_ONLY, NOTE_VERSIONS, Plan, Ranges, Src, blank, carve,
    conflicts, finish, meets, unnamed, verdict, write_plan,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Seek, SeekFrom, Write};

/// Bytes of the attributes the search keeps (decmpfs headers are small).
const MAX_ATTR: usize = 1 << 16;
/// Most records of one kind kept.
const MAX_RECS: usize = 1 << 21;
/// Largest bitmap page kept (bytes).
const PAGE: u64 = 1 << 16;

/// A catalog record found, and where.
#[derive(Clone)]
struct Rec {
    key: CatKey,
    rec: CatRecord,
    origin: Origin,
    /// Another copy of the record, with other forks, was found too.
    versions: bool,
}

/// Everything remnants gave.
#[derive(Default)]
struct Found {
    recs: HashMap<u32, Rec>,
    exts: HashMap<(u8, u32), BTreeMap<u32, ExtentRec>>,
    attrs: HashMap<u32, Vec<u8>>,
}

impl Found {
    fn add_rec(&mut self, key: CatKey, rec: CatRecord, origin: Origin) {
        if self.recs.len() >= MAX_RECS {
            return;
        }
        let rank = |r: &CatRecord| (r.attr_mod, r.modify, r.data.total_blocks, r.data.logical_size);
        let old = self.recs.get(&rec.id);
        let differs = old.is_some_and(|o| o.versions || o.rec.data != rec.data || o.rec.rsrc != rec.rsrc);
        if old.is_none_or(|o| rank(&rec) > rank(&o.rec)) {
            self.recs.insert(rec.id, Rec { key, rec, origin, versions: differs });
        } else if differs && let Some(o) = self.recs.get_mut(&rec.id) {
            o.versions = true;
        }
    }

    fn add_scanned(&mut self, s: Vec<Scanned>, origin: Origin) {
        for x in s {
            match x {
                Scanned::Rec(k, r) => self.add_rec(k, *r, origin),
                Scanned::Ext(fork, file, start, e) => {
                    self.exts.entry((fork, file)).or_default().entry(start).or_insert(e);
                }
                Scanned::Attr(file, data) => {
                    self.attrs.entry(file).or_insert(data);
                }
            }
        }
    }
}

enum Scanned {
    Rec(CatKey, Box<CatRecord>),
    Ext(u8, u32, u32, ExtentRec),
    Attr(u32, Vec<u8>),
}

/// What `held` found of one file.
struct Held {
    content: Content,
    size: u64,
    total: u64,
    lost: u64,
    notes: u32,
}

/// A deleted file as the first pass of the judgement holds it.
struct Entry<'a> {
    r: &'a Rec,
    /// The record that holds the forks (the iNode of a hard link).
    src: &'a CatRecord,
    inode: Option<u32>,
    fork: ForkData,
    hdr: Option<(u32, u64, Vec<u8>)>,
    runs: Vec<Run>,
    whole: bool,
    notes: u32,
    compressed: bool,
}

/// What a copy needs of a candidate.
enum Content {
    /// The fork, as pieces of the volume.
    Plain(Plan),
    /// Compressed, data in the attribute.
    Inline { kind: u32, size: u64, data: Vec<u8> },
    /// Compressed, data in the resource fork (pieces of it).
    Chunks { kind: u32, size: u64, rsrc: Plan },
}

/// Whether the extents of a fork are possible in `total` blocks.
fn fork_ok(f: &ForkData, total: u64, bs: u64) -> bool {
    let mut sum = 0u64;
    let mut ended = false;
    for e in &f.extents {
        if e.count == 0 {
            ended = true;
            continue;
        }
        if ended || u64::from(e.start) + u64::from(e.count) > total {
            return false;
        }
        sum += u64::from(e.count);
    }
    sum <= u64::from(f.total_blocks)
        && u64::from(f.total_blocks) <= total
        && f.logical_size <= u64::from(f.total_blocks).saturating_mul(bs)
}

/// Whether a catalog record could be a real, whole one.
fn plausible(vh: &VolumeHeader, r: &CatRecord, k: &CatKey) -> bool {
    let bs = u64::from(vh.block_size);
    let total = u64::from(vh.total_blocks);
    // seconds since 1904: only the last values (2040) are taken for garbage
    let ok_time = |t: u32| t < 0xFFFF_0000;
    r.id >= 16
        && r.id < vh.next_cnid.saturating_add(1 << 12)
        && k.parent >= 1
        && !k.name.is_empty()
        && !k.name.iter().any(|&c| c == 0 || c == u16::from(b'/'))
        && [r.create, r.modify, r.attr_mod, r.access].iter().all(|&t| ok_time(t))
        && (r.create != 0 || r.modify != 0)
        && if r.kind == REC_FILE {
            fork_ok(&r.data, total, bs) && fork_ok(&r.rsrc, total, bs)
        } else {
            r.valence < (1 << 24)
        }
}

/// Catalog records (and threads) that sit at even offsets of `b[from..to]`.
fn scan_catalog(b: &[u8], from: usize, to: usize, vh: &VolumeHeader, out: &mut Vec<Scanned>) {
    let mut o = from & !1;
    while o + 10 <= to {
        let klen = usize::from(be16(b, o));
        let n = usize::from(be16(b, o + 6));
        let at = o + 2 + klen;
        if !(6..=516).contains(&klen) || klen != 6 + 2 * n || at + 2 > to {
            o += 2;
            continue;
        }
        let parent = be32(b, o + 2);
        let key = CatKey { parent, name: (0..n).map(|i| be16(b, o + 8 + 2 * i)).collect() };
        match be16(b, at) {
            REC_FILE | REC_FOLDER => {
                let need = if be16(b, at) == REC_FILE { FILE_REC_LEN } else { FOLDER_REC_LEN };
                if at + need <= to
                    && let Ok(r) = CatRecord::parse(&b[at..at + need])
                    && plausible(vh, &r, &key)
                {
                    out.push(Scanned::Rec(key, Box::new(r)));
                    o = at + need;
                    continue;
                }
            }
            REC_FILE_THREAD | REC_FOLDER_THREAD if n == 0 && parent >= 16 => {
                // a thread is no record of a file: it is stepped over
                if let Ok((p, name)) = parse_thread(&b[at..to])
                    && p >= 1
                    && !name.is_empty()
                {
                    o = at + 10 + 2 * usize::from(be16(b, at + 8));
                    continue;
                }
            }
            _ => {}
        }
        o += 2;
    }
}

/// Extents overflow records at even offsets of `b[from..to]`.
fn scan_extents(b: &[u8], from: usize, to: usize, vh: &VolumeHeader, out: &mut Vec<Scanned>) {
    let total = u64::from(vh.total_blocks);
    let mut o = from & !1;
    while o + 12 + 64 <= to {
        let fork = b[o + 2];
        let file = be32(b, o + 4);
        if be16(b, o) != 10 || !matches!(fork, FORK_DATA | FORK_RSRC) || b[o + 3] != 0 || file < 16 {
            o += 2;
            continue;
        }
        let e = parse_extents(&b[o + 12..o + 76]);
        let mut sum = 0u64;
        let mut ended = false;
        let mut good = e[0].count != 0;
        for x in &e {
            if x.count == 0 {
                ended = true;
            } else if ended || u64::from(x.start) + u64::from(x.count) > total {
                good = false;
            }
            sum += u64::from(x.count);
        }
        if good && sum <= total {
            out.push(Scanned::Ext(fork, file, be32(b, o + 8), e));
            o += 76;
        } else {
            o += 2;
        }
    }
}

/// Inline `com.apple.decmpfs` attribute records at even offsets of `b[from..to]`.
fn scan_attrs(b: &[u8], from: usize, to: usize, out: &mut Vec<Scanned>) {
    let want: Vec<u16> = "com.apple.decmpfs".encode_utf16().collect();
    let mut o = from & !1;
    while o + 16 + 2 * want.len() <= to {
        if be16(b, o) as usize != 12 + 2 * want.len() || be16(b, o + 12) as usize != want.len() {
            o += 2;
            continue;
        }
        let Ok((k, len)) = AttrKey::parse(&b[o..to]) else {
            o += 2;
            continue;
        };
        let at = o + len;
        if k.name == want && k.file >= 16 && at + 16 <= to && be32(b, at) == ATTR_INLINE {
            let size = be32(b, at + 12) as usize;
            if (16..=MAX_ATTR).contains(&size) && at + 16 + size <= to {
                out.push(Scanned::Attr(k.file, b[at + 16..at + 16 + size].to_vec()));
                o = at + 16 + size;
                continue;
            }
        }
        o += 2;
    }
}

/// The three kinds of B-tree of a volume.
#[derive(Clone, Copy, PartialEq)]
enum Which {
    Catalog,
    Extents,
    Attributes,
}

/// Scans the regions of a node image that no record of a valid leaf uses
/// (or the whole node when it is not a valid leaf).
fn scan_node(b: &[u8], which: Which, vh: &VolumeHeader, out: &mut Vec<Scanned>) {
    let size = b.len();
    let n = Node::parse(b, 0).ok().filter(|n| n.kind == KIND_LEAF);
    let regions: Vec<(usize, usize)> = match &n {
        Some(n) => {
            let end = 14 + n.records.iter().map(Vec::len).sum::<usize>();
            let table = size - 2 * (n.records.len() + 1);
            let mut r = vec![(end, table)];
            // Records of the leaf itself are whole ones too.
            r.push((14, end));
            r
        }
        None => vec![(14, size.saturating_sub(2))],
    };
    for (from, to) in regions {
        match which {
            Which::Catalog => scan_catalog(b, from, to, vh, out),
            Which::Extents => scan_extents(b, from, to, vh, out),
            Which::Attributes => scan_attrs(b, from, to, out),
        }
    }
}

/// The allocation bitmap of the volume, read by pages.
struct Bitmap<'a> {
    fs: &'a HfsPlus,
    pages: HashMap<u64, Vec<u8>>,
}

impl Bitmap<'_> {
    fn used(&mut self, b: u64) -> bool {
        if b >= u64::from(self.fs.vh.total_blocks) {
            return true;
        }
        let page = (b / 8) / PAGE;
        if !self.pages.contains_key(&page) {
            let len = PAGE.min(self.fs.vh.allocation.logical_size.saturating_sub(page * PAGE)) as usize;
            let mut buf = vec![0u8; len];
            let ok = btree::file_io(&self.fs.alloc.runs, self.fs.bs, page * PAGE, len, |phys, at, n| {
                super::read_exact(&self.fs.src, self.fs.vol() + phys, &mut buf[at..at + n])
            })
            .is_ok();
            self.pages.insert(page, if ok { buf } else { Vec::new() });
        }
        self.pages
            .get(&page)
            .and_then(|p| p.get(((b / 8) % PAGE) as usize))
            .is_none_or(|byte| bit(std::slice::from_ref(byte), (b % 8) as usize))
    }
}

impl HfsPlus {
    /// A node image of a tree, through the volume as it is shown.
    fn node_image(&self, t: &Tree, n: u32) -> Option<Vec<u8>> {
        let mut b = vec![0u8; t.node_size()];
        self.read_fork(&t.runs, t.fork.logical_size, n as u64 * t.node_size() as u64, &mut b)
            .ok()
            .filter(|&got| got == b.len())
            .map(|_| b)
    }

    /// The nodes that the tree reaches from its root.
    fn reachable(&self, t: &Tree) -> HashSet<u32> {
        let io = self.io();
        let mut seen = HashSet::new();
        let mut stack = vec![t.header.root];
        while let Some(n) = stack.pop() {
            if n == 0 || !seen.insert(n) || seen.len() > t.header.total_nodes as usize {
                continue;
            }
            let Ok(node) = t.read_node(&io, n) else { continue };
            if node.kind != KIND_LEAF {
                for r in &node.records {
                    if let Ok(k) = key_len(r)
                        && r.len() >= k + 4
                    {
                        stack.push(be32(r, k));
                    }
                }
            }
        }
        seen
    }

    /// Reads every node of `t`: nodes of the live tree contribute what their
    /// unused area holds, the others (`Origin::FreeSpace`) everything.
    fn scan_tree(
        &self,
        t: &Tree,
        which: Which,
        found: &mut Found,
        progress: Progress<'_>,
    ) -> bool {
        let live = self.reachable(t);
        let ns = t.node_size() as u64;
        for n in 0..t.header.total_nodes {
            let Some(b) = self.node_image(t, n) else { continue };
            let mut out = Vec::new();
            let origin = if live.contains(&n) { Origin::Catalog } else { Origin::FreeSpace };
            // A live leaf: only what lies outside its records is of interest
            // (its records are the live ones), so scan the unused area only.
            if live.contains(&n) {
                let Some(node) = Node::parse(&b, n).ok().filter(|x| x.kind == KIND_LEAF) else { continue };
                let end = 14 + node.records.iter().map(Vec::len).sum::<usize>();
                let table = b.len() - 2 * (node.records.len() + 1);
                match which {
                    Which::Catalog => scan_catalog(&b, end, table, &self.vh, &mut out),
                    Which::Extents => scan_extents(&b, end, table, &self.vh, &mut out),
                    Which::Attributes => scan_attrs(&b, end, table, &mut out),
                }
            } else {
                scan_node(&b, which, &self.vh, &mut out);
            }
            found.add_scanned(out, origin);
            if !progress(Step::Done(ns)) {
                return false;
            }
        }
        true
    }

    /// Node images in the old transactions of the journal.
    fn scan_journal(&self, found: &mut Found, progress: Progress<'_>) -> (u32, bool) {
        let Some(j) = &self.journal else { return (0, true) };
        let lists = j.old_lists(self.src.journal_src());
        let unit = u64::from(j.header.jhdr_size);
        let mut count = 0u32;
        let trees: [(Which, Option<&Tree>); 3] =
            [(Which::Catalog, Some(&self.catalog)), (Which::Extents, Some(&self.extents)), (Which::Attributes, self.attributes.as_ref())];
        for (_, blocks) in lists {
            count += 1;
            for (bnum, data) in blocks {
                let at = bnum.saturating_mul(unit);
                let mut out = Vec::new();
                let mut done = false;
                for (which, tree) in trees {
                    let Some(t) = tree else { continue };
                    let ns = t.node_size();
                    let Some(file_off) = self.file_offset(&t.runs, at) else { continue };
                    if file_off % ns as u64 != 0 {
                        continue;
                    }
                    for chunk in data.chunks_exact(ns) {
                        scan_node(chunk, which, &self.vh, &mut out);
                    }
                    done = true;
                    break;
                }
                if !done {
                    // Not where a tree is now: judge the content (a tree that
                    // moved or grew since).
                    for chunk in data.chunks_exact(self.catalog.node_size().max(512)) {
                        for which in [Which::Catalog, Which::Extents, Which::Attributes] {
                            scan_node(chunk, which, &self.vh, &mut out);
                        }
                    }
                }
                found.add_scanned(out, Origin::Log);
            }
            if !progress(Step::Done(1 << 16)) {
                return (count, false);
            }
        }
        (count, true)
    }

    /// The offset in a file of the volume byte `at` (a journal block number times its unit counts from the start of the volume), when it lies in a run.
    fn file_offset(&self, runs: &[Run], at: u64) -> Option<u64> {
        let rel = at.checked_sub(self.embed)?;
        let blk = rel / self.bs;
        runs.iter()
            .find(|r| blk >= r.phys && blk < r.phys + r.count)
            .map(|r| (r.file + blk - r.phys) * self.bs + rel % self.bs)
    }

    /// The path of a folder that exists now (`""` for the root).
    fn live_path(&self, id: u32) -> Option<String> {
        crate::undel_nat::path_to_root(id, crate::undel_nat::MAX_DEPTH, |id| {
            if id == CNID_ROOT {
                return Some(None);
            }
            let (parent, name) = self.thread(id).ok()??;
            Some(Some((parent, uni::from_hfs(&name))))
        })
    }

    /// The blocks that live forks use.
    fn live_blocks(&self, live_ids: &mut HashSet<u32>, links: &mut HashSet<u32>, warnings: &mut Vec<String>) -> Ranges {
        let mut used = Ranges::default();
        let mut add = |runs: &[Run]| runs.iter().for_each(|r| used.add(r.phys, r.count));
        add(&self.catalog.runs);
        add(&self.extents.runs);
        add(&self.alloc.runs);
        if let Some(a) = &self.attributes {
            add(&a.runs);
        }
        add(&record_runs(&self.vh.startup));
        let start = CatKey { parent: 0, name: Vec::new() };
        let links_dir = self.file_links_dir;
        let walked = self.catalog.scan(&self.io(), &start.bytes(), &mut |rec, k| {
            let Ok((key, _)) = CatKey::parse(rec) else { return Ok(true) };
            if rec.len() < k + 2 {
                return Ok(true);
            }
            if matches!(be16(rec, k), REC_FILE | REC_FOLDER)
                && let Ok(r) = CatRecord::parse(&rec[k..])
            {
                live_ids.insert(r.id);
                if links_dir != 0 && key.parent == links_dir {
                    let n = uni::from_hfs(&key.name);
                    if let Some(num) = n.strip_prefix("iNode").and_then(|x| x.parse::<u32>().ok()) {
                        links.insert(num);
                    }
                }
                if r.kind == REC_FILE {
                    for (fork, ty) in [(&r.data, FORK_DATA), (&r.rsrc, FORK_RSRC)] {
                        let mut runs = record_runs(fork);
                        let have: u64 = runs.iter().map(|x| x.count).sum();
                        if have < u64::from(fork.total_blocks)
                            && let Ok(all) = self.fork_runs(r.id, ty, fork)
                        {
                            runs = all;
                        }
                        runs.iter().for_each(|x| used.add(x.phys, x.count));
                    }
                }
            }
            Ok(true)
        });
        if let Err(e) = walked {
            warnings.push(format!("the live files cannot all be read ({e}): a deleted file may be shown as whole when it is not"));
        }
        used
    }

    /// The runs of a fork of a found file: its record plus the overflow
    /// records found.
    fn found_runs(&self, found: &Found, id: u32, ty: u8, fork: &ForkData) -> (Vec<Run>, bool) {
        let mut runs = record_runs(fork);
        let mut have: u64 = runs.iter().map(|r| r.count).sum();
        if let Some(m) = found.exts.get(&(ty, id)) {
            for (&start, rec) in m {
                if have >= u64::from(fork.total_blocks) {
                    break;
                }
                if u64::from(start) != have {
                    continue;
                }
                for e in rec.iter().take_while(|e| e.count != 0) {
                    runs.push(Run { file: have, phys: u64::from(e.start), count: u64::from(e.count) });
                    have += u64::from(e.count);
                }
            }
        }
        (runs, have >= u64::from(fork.total_blocks))
    }

    fn scan_hfs(&self, progress: Progress<'_>) -> Result<Scan> {
        let mut scan = Scan::default();
        let mut found = Found::default();
        let mut live_ids = HashSet::new();
        let mut links = HashSet::new();
        if !progress(Step::Phase(Phase::Live)) {
            scan.cancelled = true;
            return Ok(scan);
        }
        let live = self.live_blocks(&mut live_ids, &mut links, &mut scan.warnings);
        let nodes: u64 = [Some(&self.catalog), Some(&self.extents), self.attributes.as_ref()]
            .iter()
            .flatten()
            .map(|t| u64::from(t.header.total_nodes) * t.node_size() as u64)
            .sum();
        progress(Step::Total(nodes));
        let mut stop = !progress(Step::Phase(Phase::Older));
        if !stop {
            let (n, ok) = self.scan_journal(&mut found, progress);
            stop = !ok;
            scan.journal = Some(crate::undel_core::JournalInfo { transactions: n, fast_commit_records: 0 });
        }
        if !stop && !progress(Step::Phase(Phase::Slack)) {
            stop = true;
        }
        for (t, which) in [(Some(&self.catalog), Which::Catalog), (Some(&self.extents), Which::Extents), (self.attributes.as_ref(), Which::Attributes)] {
            if let Some(t) = t.filter(|_| !stop) {
                stop = !self.scan_tree(t, which, &mut found, progress);
            }
        }
        scan.cancelled = stop;
        if !progress(Step::Phase(Phase::Judging)) {
            scan.cancelled = true;
        }
        scan.candidates = self.judge(&found, &live_ids, &links, &live);
        Ok(scan)
    }

    /// The content left of a deleted file, and how much of it is lost.
    fn held(
        &self,
        e: &Entry<'_>,
        bitmap: &mut Bitmap<'_>,
        live: &Ranges,
        taken: &[(u64, u64)],
        budget: &mut u64,
    ) -> Held {
        let bs = self.bs;
        let mut notes = e.notes;
        let (mut size, mut total, mut lost_blocks) = (e.fork.logical_size, 0u64, 0u64);
        let mut content = Content::Plain(Plan { size, pieces: Vec::new(), unit: bs });
        if let Some((k, sz, data)) = &e.hdr {
            notes |= NOTE_COMPRESSED;
            size = *sz;
            if k % 2 == 1 {
                content = Content::Inline { kind: *k, size: *sz, data: data.clone() };
                total = 1;
            }
        } else if e.compressed {
            notes |= NOTE_FORK_MISSING;
        }
        if !matches!(content, Content::Inline { .. }) && (!e.compressed || e.hdr.is_some()) {
            total = u64::from(e.fork.total_blocks);
            if !e.whole {
                notes |= NOTE_FORK_MISSING | crate::undel_core::NOTE_INCOMPLETE;
            }
            let mut lost: Vec<(u64, u64)> = Vec::new();
            let mut file_runs: Vec<(u64, u64, u64)> = Vec::new();
            let mut known = 0u64;
            for run in &e.runs {
                let off = run.file * bs;
                known += run.count;
                // damaged records may claim the whole volume over and over
                let bad = if run.count > *budget {
                    notes |= crate::undel_core::NOTE_INCOMPLETE;
                    vec![(0, run.count)]
                } else {
                    *budget -= run.count;
                    crate::undel_nat::runs_where(run.count, |k| {
                        bitmap.used(run.phys + k)
                            || live.meets(run.phys + k, 1)
                            || meets(taken, run.phys + k, 1)
                    })
                };
                for (s, count) in bad {
                    lost.push((off + s * bs, count * bs));
                    lost_blocks += count;
                }
                let len = (run.count * bs).min(e.fork.logical_size.saturating_sub(off));
                if len > 0 {
                    file_runs.push((off, self.vol() + run.phys * bs, len));
                }
            }
            if lost_blocks > 0 && !taken.is_empty() {
                notes |= crate::undel_core::NOTE_CONFLICT;
            }
            lost_blocks += total.saturating_sub(known);
            let plan = Plan { size: e.fork.logical_size, pieces: carve(&file_runs, &lost), unit: bs };
            content = if e.compressed {
                // Chunks are not told apart: one lost block loses the fork.
                if lost_blocks > 0 {
                    lost_blocks = total;
                }
                Content::Chunks { kind: e.hdr.as_ref().map_or(0, |h| h.0), size, rsrc: plan }
            } else {
                Content::Plain(plan)
            };
        }
        Held { content, size, total, lost: lost_blocks, notes }
    }

    /// Turns what was found into candidates, judged.
    fn judge(&self, found: &Found, live_ids: &HashSet<u32>, links: &HashSet<u32>, live: &Ranges) -> Vec<Candidate> {
        let links_dir = self.file_links_dir;
        let inode_no = |r: &Rec| -> Option<u32> {
            (links_dir != 0 && r.key.parent == links_dir)
                .then(|| uni::from_hfs(&r.key.name).strip_prefix("iNode").and_then(|x| x.parse().ok()))
                .flatten()
        };
        // iNode records of deleted hard-linked files, by number; and the
        // numbers that some deleted link record names.
        let inodes: HashMap<u32, &Rec> = found.recs.values().filter_map(|r| inode_no(r).map(|n| (n, r))).collect();
        let named: HashSet<u32> = found
            .recs
            .values()
            .filter(|l| l.rec.file_type == TYPE_HARDLINK && l.rec.creator == CREATOR_HFSPLUS)
            .map(|l| l.rec.bsd.special)
            .collect();
        let mut order: Vec<&Rec> = found.recs.values().filter(|r| !live_ids.contains(&r.rec.id)).collect();
        order.sort_by_key(|r| r.rec.id);
        // First pass: what each deleted file holds.
        let mut entries: Vec<Entry<'_>> = Vec::new();
        let mut claims: Vec<Claim> = Vec::new();
        for r in order {
            let rec = &r.rec;
            let is_link = rec.kind == REC_FILE && rec.file_type == TYPE_HARDLINK && rec.creator == CREATOR_HFSPLUS;
            let inode = inode_no(r);
            if rec.kind == REC_FILE && rec.bsd.mode & S_IFMT != S_IFREG && !is_link && rec.bsd.mode != 0 {
                continue;
            }
            // A link to an iNode that lives: the file still exists. An iNode
            // that a deleted link names is shown through that link.
            if (is_link && links.contains(&rec.bsd.special)) || inode.is_some_and(|n| named.contains(&n)) {
                continue;
            }
            let src = if is_link { inodes.get(&rec.bsd.special).map_or(rec, |i| &i.rec) } else { rec };
            let compressed = src.kind == REC_FILE && src.bsd.owner_flags & UF_COMPRESSED != 0;
            let hdr = found.attrs.get(&src.id).filter(|_| compressed).and_then(|a| {
                (a.len() >= 16 && &a[0..4] == b"fpmc").then(|| {
                    (u32::from_le_bytes([a[4], a[5], a[6], a[7]]), u64::from_le_bytes(a[8..16].try_into().unwrap_or([0; 8])), a[16..].to_vec())
                })
            });
            let mut notes = 0u32;
            let rsrc_only = src.data.logical_size == 0 && src.rsrc.logical_size > 0 && !compressed;
            let (fork, ty) = if hdr.as_ref().is_some_and(|h| h.0 % 2 == 0) || rsrc_only {
                (src.rsrc, FORK_RSRC)
            } else {
                (src.data, FORK_DATA)
            };
            if rsrc_only {
                notes |= NOTE_RSRC_ONLY;
            } else if src.kind == REC_FILE && src.rsrc.logical_size > 0 && !compressed {
                notes |= NOTE_RSRC_NOT_COPIED;
            }
            let inline = hdr.as_ref().is_some_and(|h| h.0 % 2 == 1);
            let (runs, whole) = if src.kind == REC_FILE && !inline && (!compressed || hdr.is_some()) {
                self.found_runs(found, src.id, ty, &fork)
            } else {
                (Vec::new(), true)
            };
            for run in &runs {
                claims.push(Claim { owner: entries.len(), start: run.phys, len: run.count, time: u64::from(rec.modify) });
            }
            entries.push(Entry { r, src, inode, fork, hdr, runs, whole, notes, compressed });
        }
        let (taken, _) = conflicts(&claims);
        let mut taken_by: Vec<Vec<(u64, u64)>> = vec![Vec::new(); entries.len()];
        for (cl, t) in claims.iter().zip(taken) {
            taken_by[cl.owner].extend(t);
        }
        // Second pass: judge and build.
        let mut bitmap = Bitmap { fs: self, pages: HashMap::new() };
        // blocks looked at for all the files together
        let mut budget = (u64::from(self.vh.total_blocks) * 16).max(1 << 28);
        let mut list: Vec<Candidate> = Vec::new();
        let mut cnid_of: HashMap<u32, u32> = HashMap::new();
        for (ei, e) in entries.iter().enumerate() {
            let (rec, src) = (&e.r.rec, e.src);
            let ino = list.len() as u32 + 1;
            let kind = if rec.kind == REC_FOLDER { Kind::Folder } else { Kind::File };
            let name = if e.inode.is_some() { unnamed(u64::from(src.id)) } else { uni::from_hfs(&e.r.key.name) };
            let mut c = blank(ino, kind, &name, e.r.origin);
            c.name_known = e.inode.is_none();
            c.mode = mode_of(src);
            c.uid = src.bsd.owner;
            c.gid = src.bsd.group;
            let unix = |t: u32| u32::try_from(u64::from(t).saturating_sub(MAC_EPOCH_DELTA)).unwrap_or(0);
            c.mtime = unix(src.modify);
            c.ctime = unix(src.attr_mod);
            c.atime = unix(src.access);
            c.parent = if e.inode.is_some() { 0 } else { e.r.key.parent };
            cnid_of.insert(rec.id, ino);
            let cap = match e.r.origin {
                Origin::Log => 85,
                Origin::FreeSpace => 80,
                _ => 70,
            };
            if kind == Kind::Folder {
                c.state = State::Recoverable;
                c.confidence = cap;
                list.push(c);
                continue;
            }
            let Held { content, size, total, lost: lost_blocks, mut notes } =
                self.held(e, &mut bitmap, live, &taken_by[ei], &mut budget);
            if e.r.origin != Origin::Catalog {
                notes |= NOTE_AS_OF_COPY;
            }
            // A record left in a free node or in unused space has no age: it
            // may be an earlier state of the file, so it never proves the size.
            let aged = e.r.origin == Origin::Log;
            let (state, conf) = verdict(size, total, lost_blocks, e.whole && !e.r.versions && aged, cap);
            if e.r.versions {
                notes |= NOTE_VERSIONS;
            }
            if state == State::Recoverable && e.r.origin != Origin::Catalog {
                notes |= NOTE_REUSE_UNKNOWN;
            }
            c.size = size;
            c.blocks_total = total;
            c.blocks_lost = lost_blocks;
            c.notes = notes;
            c.state = state;
            c.confidence = conf;
            c.native = Native::new(content);
            list.push(c);
        }
        // Folders above: one that was deleted too, or one that lives.
        for c in &mut list {
            let cnid = c.parent;
            match cnid_of.get(&cnid) {
                Some(&pn) if pn != c.ino => c.parent = pn,
                _ => {
                    c.parent = 0;
                    c.dir = if cnid == 0 { None } else { self.live_path(cnid) };
                }
            }
        }
        finish(list)
    }

    fn write_hfs(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        let Some(content) = c.content::<Content>("hfs+")? else {
            return Ok(WriteReport::default());
        };
        let read = |off: u64, buf: &mut [u8]| -> Result<()> { super::read_exact(&self.src, off, buf) };
        match content {
            Content::Plain(plan) => {
                write_plan(plan, &read, file, cancel, done)
            }
            Content::Inline { kind, size, data } => {
                // The size comes from a remnant of free space and may be garbage.
                if *size > decmpfs::MAX_INLINE {
                    return Err(FsError::Corrupt("decmpfs: the size is too large".into()));
                }
                let all = decmpfs::inflate(*kind, data, *size as usize)?;
                file.write_all(&all).map_err(FsError::Io)?;
                done(all.len() as u64);
                Ok(WriteReport { written: all.len() as u64, ..WriteReport::default() })
            }
            Content::Chunks { kind, size, rsrc } => {
                let mut rep = WriteReport::default();
                if rsrc.pieces.iter().any(|p| matches!(p.src, Src::Lost)) || rsrc.pieces.is_empty() {
                    rep.zero_blocks = size.div_ceil(self.bs);
                    return Ok(rep);
                }
                if size.div_ceil(CHUNK) > (1 << 26) {
                    return Err(FsError::Corrupt("decmpfs: too many chunks".into()));
                }
                let fetch = |off: u64, len: usize| -> Result<Vec<u8>> {
                    let mut v = vec![0u8; len];
                    for p in &rsrc.pieces {
                        let (s, e) = (p.at.max(off), (p.at + p.len).min(off + len as u64));
                        if let (true, Src::Disk(d)) = (s < e, &p.src) {
                            read(d + (s - p.at), &mut v[(s - off) as usize..(e - off) as usize])?;
                        }
                    }
                    Ok(v)
                };
                let rlen: u64 = rsrc.pieces.iter().map(|p| p.at + p.len).max().unwrap_or(0);
                let chunks = size.div_ceil(CHUNK);
                let data_at = if *kind == 4 { u64::from(be32(&fetch(0, 4)?, 0)) } else { 0 };
                // the resource header is 256 bytes on every writer
                if data_at > 1 << 16 {
                    return Err(FsError::Corrupt("decmpfs: chunk table out of range".into()));
                }
                let table_len = decmpfs::table_len(*kind, chunks, data_at);
                if table_len > rlen.min(1 << 27) {
                    return Err(FsError::Corrupt("decmpfs: chunk table larger than the resource fork".into()));
                }
                let table = self.chunk_table(*kind, &fetch(0, table_len as usize)?, chunks, rlen)?;
                // chunks do not share bytes: together they are no longer than the fork
                if table.iter().map(|c| c.1).sum::<u64>() > rlen {
                    return Err(FsError::Corrupt("decmpfs: chunks larger than the resource fork".into()));
                }
                // Only a size the fork's table and its first chunk bear out is taken on the
                // host: what is left of a header may claim anything.
                for (i, &(o, l)) in table.iter().enumerate() {
                    if cancel() {
                        rep.cancelled = true;
                        return Ok(rep);
                    }
                    let want = (size - i as u64 * CHUNK).min(CHUNK) as usize;
                    let plain = decmpfs::inflate(*kind, &fetch(o, l as usize)?, want)?;
                    if i == 0 {
                        file.set_len(*size).map_err(FsError::Io)?;
                    }
                    file.seek(SeekFrom::Start(i as u64 * CHUNK)).map_err(FsError::Io)?;
                    file.write_all(&plain).map_err(FsError::Io)?;
                    rep.written += want as u64;
                    done(want as u64);
                }
                Ok(rep)
            }
        }
    }
}

impl Undelete for HfsPlus {
    fn undelete_scan(&self, progress: Progress<'_>) -> Result<Scan> {
        self.scan_hfs(progress)
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> Result<WriteReport> {
        self.write_hfs(c, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "journal transactions, free catalog nodes and the unused area of catalog nodes"
    }
}
