//! The scan: gathers the inode copies, reads their trees, judges the blocks,
//! and turns what is left into candidates with names and folders.

use crate::disk::lax::{le32, le64};
use std::collections::{BTreeMap, HashMap};

use super::scan::{Ev, InodeCopy, Scanner, Ssa, inode_ok, MAX_FILE};
use super::tree::{self, Ctx, Source, Tree};
use super::*;
use crate::fs_core::Result;
use crate::fs_ext4::undel::placeholder_name;
use crate::undel_core::{Kind, Origin, Phase, State, Step};
use crate::undel_xf::*;
use crate::fs_ext4::undel::{NOTE_CIPHERTEXT, NOTE_CONFLICT, NOTE_INCOMPLETE, NOTE_UNVERIFIED};

/// Most candidates a scan returns.
const MAX_CANDS: usize = 1 << 19;
/// Offset of the generation in an inode.
const I_GENERATION: usize = 68;
/// Offset of the block count (all blocks, nodes included) in an inode.
const I_BLOCKS: usize = 24;
const I_PINO: usize = 84;

/// One deleted inode, before it is judged.
struct Raw {
    inode: Inode,
    origin: Origin,
    /// The inode is still in the NAT (an orphan): its nodes are live.
    owned: bool,
    /// An older copy, taken because the newest one was emptied.
    old_copy: bool,
    /// Two copies were equally new and different.
    ambiguous: bool,
}

pub(super) fn run(fs: &F2fsFs, progress: Progress<'_>) -> Result<Scan> {
    let mut sc = Scanner::new(fs, progress)?;
    let g = &fs.vol.g;
    let total = sc.sweep_bytes() + u64::from(g.nat_segs) * u64::from(g.bps) * g.bs as u64 + u64::from(g.main_segs.min(1 << 20)) * g.bs as u64;
    sc.say(Step::Total(total));
    sc.say(Step::Phase(Phase::Journal));
    sc.older_checkpoint();
    sc.say(Step::Phase(Phase::Tables));
    sc.sweep();
    if sc.found.limited {
        sc.warnings.push("the free space is larger than what is searched: only the first part was read".into());
    }
    sc.say(Step::Phase(Phase::Live));
    sc.orphans();
    sc.live_walk();
    let ssa = Ssa::new(&fs.vol);
    sc.say(Step::Phase(Phase::Names));
    sc.name_owners(&ssa);
    sc.say(Step::Phase(Phase::Judging));
    if sc.cancelled {
        return Ok(Scan { candidates: Vec::new(), warnings: sc.warnings, journal: None, cancelled: true });
    }
    let list = judge_all(&mut sc, &ssa);
    Ok(Scan { candidates: list, warnings: std::mem::take(&mut sc.warnings), journal: None, cancelled: sc.cancelled })
}

/// The inode copies that are deleted files, newest of each file.
fn gather(sc: &Scanner) -> Vec<Raw> {
    let vol = &sc.fs.vol;
    let g = &vol.g;
    let mut out = Vec::new();
    let mut inos: Vec<u32> = sc.found.inodes.keys().copied().collect();
    inos.sort_unstable();
    for ino in inos {
        let live = vol.nat_committed(ino).is_ok_and(|e| e.blk != NULL_ADDR && e.blk != NEW_ADDR);
        let live_gen = if live {
            match vol.read_inode(ino) {
                Ok(i) => Some(le32(&i.raw, I_GENERATION)),
                Err(_) => continue,
            }
        } else {
            None
        };
        // Copies by generation: each is a different file that had the number.
        let mut by_gen: BTreeMap<u32, Vec<(InodeCopy, Inode)>> = BTreeMap::new();
        for c in &sc.found.inodes[&ino] {
            if let Ok(b) = vol.read_block(c.blk)
                && let Some(i) = inode_ok(g, ino, &b)
            {
                by_gen.entry(le32(&i.raw, I_GENERATION)).or_default().push((*c, i));
            }
        }
        for (life, mut copies) in by_gen {
            if Some(life) == live_gen {
                continue;
            }
            copies.sort_by_key(|(c, _)| (c.ver, c.blk));
            let Some((best, inode)) = copies.pop() else { continue };
            let ambiguous = copies.iter().any(|(c, i)| c.ver == best.ver && i.raw != inode.raw);
            let origin = if best.old_nat { Origin::OldTree } else { Origin::FreeSpace };
            let emptied = inode.size == 0 && inode.inline & INLINE_DATA == 0;
            let older = if emptied { copies.iter().rev().find(|(_, i)| i.size > 0).cloned() } else { None };
            out.push(Raw { inode, origin, owned: false, old_copy: false, ambiguous });
            if let Some((c, i)) = older {
                let origin = if c.old_nat { Origin::OldTree } else { Origin::FreeSpace };
                out.push(Raw { inode: i, origin, owned: false, old_copy: true, ambiguous: false });
            }
        }
    }
    for &ino in &sc.found.orphans {
        if let Ok(i) = vol.read_inode(ino)
            && i.size <= MAX_FILE
        {
            out.push(Raw { inode: i, origin: Origin::InodeTable, owned: true, old_copy: false, ambiguous: false });
        }
    }
    out.retain(|r| r.inode.is_reg() || r.inode.is_dir() || r.inode.is_symlink());
    out.truncate(MAX_CANDS);
    out
}

fn secs(raw: &[u8], at: usize) -> u32 {
    le64(raw, at).min(u64::from(u32::MAX)) as u32
}

fn judge_all(sc: &mut Scanner, ssa: &Ssa) -> Vec<Candidate> {
    let fs = sc.fs;
    let vol = &fs.vol;
    let g = &vol.g;
    let raws = gather(sc);
    let ctx = Ctx { g, sit: &sc.sit, ssa, found: &sc.found, vol };
    let mut trees: Vec<Tree> = Vec::with_capacity(raws.len());
    for r in &raws {
        let src = Source { ctx: &ctx, owned: r.owned };
        trees.push(tree::resolve(&src, &r.inode));
    }
    // Two deleted files that claim one block: the one deleted earlier lost it.
    let mut spans = Vec::new();
    for (i, t) in trees.iter().enumerate() {
        tree::claims(t, i, &mut spans);
    }
    let t_end: Vec<u32> = raws.iter().map(|r| secs(&r.inode.raw, 40)).collect();
    let (lost, complete) = settle_conflicts(&spans, &t_end);
    if !complete {
        sc.warnings.push(crate::undel_nat::TOO_MUCH_OVERLAP.into());
    }
    let mut conflict = vec![false; raws.len()];
    for (i, l) in lost.iter().enumerate() {
        conflict[i] = !l.is_empty();
        tree::apply_lost(&mut trees[i], l);
    }
    let mut list: Vec<Candidate> = Vec::new();
    let mut pino: Vec<u32> = Vec::new();
    let mut real: Vec<u32> = Vec::new();
    for (i, r) in raws.iter().enumerate() {
        if !sc.say(Step::Done(g.bs as u64)) {
            break;
        }
        let (c, p) = candidate(r, &trees[i], conflict[i]);
        real.push(r.inode.ino);
        pino.push(p);
        list.push(c);
    }
    add_catalog(sc, &raws, &mut list, &mut pino, &mut real);
    name_all(sc, &mut list, &mut pino, &real);
    let mut order: Vec<usize> = (0..list.len()).collect();
    order.sort_by_key(|&i| (real[i], list[i].generation, list[i].ctime));
    let mut sorted: Vec<Candidate> = Vec::with_capacity(list.len());
    let mut pin: Vec<u32> = Vec::with_capacity(list.len());
    let mut rl: Vec<u32> = Vec::with_capacity(list.len());
    for &i in &order {
        sorted.push(list[i].clone());
        pin.push(pino[i]);
        rl.push(real[i]);
    }
    link(sc, &mut sorted, &pin, &rl);
    for (i, c) in sorted.iter_mut().enumerate() {
        c.id = i;
        c.ino = i as u32 + 1;
    }
    let live: Vec<Option<String>> = sorted.iter().map(|c| if c.parent == 0 { c.dir.clone() } else { None }).collect();
    link_dirs(&mut sorted, &live);
    sorted
}

/// Builds the candidate of one inode: (candidate, folder it was in).
fn candidate(r: &Raw, t: &Tree, conflict: bool) -> (Candidate, u32) {
    let i = &r.inode;
    let kind = if i.is_dir() { Kind::Folder } else { Kind::File };
    let (total, lost) = t.tally();
    let comp = i.cluster_log.map(|l| {
        let (alg, _, flag) = i.compression();
        (alg, l, flag & 1 != 0)
    });
    let blocks = le64(&i.raw, I_BLOCKS);
    // The block count of the inode names the nodes and data blocks it had.
    let verified = !t.incomplete
        && !t.ambiguous
        && !r.ambiguous
        && !t.unknown
        && (comp.is_some() || t.inline.is_some() || blocks == 1 + t.nodes + t.addrs);
    let mut notes = 0;
    if kind == Kind::File && !verified {
        notes |= NOTE_UNVERIFIED;
    }
    if t.incomplete {
        notes |= NOTE_INCOMPLETE;
    }
    if conflict {
        notes |= NOTE_CONFLICT;
    }
    if r.old_copy {
        notes |= NOTE_OLD_COPY;
    }
    if comp.is_some() {
        notes |= NOTE_COMPRESSED;
    }
    if i.encrypted() && kind == Kind::File {
        notes |= NOTE_CIPHERTEXT;
    }
    let state = if kind == Kind::Folder {
        State::Recoverable
    } else if total == 0 {
        if verified && !t.incomplete { State::Recoverable } else { State::MetadataOnly }
    } else if lost >= total {
        State::MetadataOnly
    } else if lost > 0 || t.incomplete {
        State::Partial
    } else {
        State::Recoverable
    };
    let confidence = match state {
        State::Recoverable => {
            let mut v = 100i32;
            if notes & NOTE_UNVERIFIED != 0 {
                v -= crate::undel_core::PENALTY_UNVERIFIED;
            }
            v -= match r.origin {
                Origin::FreeSpace => crate::undel_core::PENALTY_FREE_SPACE,
                Origin::OldTree => 5,
                _ => 0,
            };
            if r.old_copy {
                v -= 10;
            }
            crate::undel_core::whole_confidence(v)
        }
        State::Partial => crate::undel_core::partial_confidence(total - lost, total),
        State::MetadataOnly => 0,
    };
    let name_len = (le32(&i.raw, I_NAME_LEN) as usize).min(dir::NAME_LEN);
    let own = &i.raw[I_NAME..I_NAME + name_len];
    let (name, known) = if name_len > 0 && !i.encrypted() && !own.contains(&b'/') && !own.contains(&0) {
        (String::from_utf8_lossy(own).into_owned(), true)
    } else {
        (placeholder_name(i.ino), false)
    };
    let native_data = FNative {
        runs: if state == State::MetadataOnly { Vec::new() } else { t.runs.clone() },
        clusters: if state == State::MetadataOnly { Vec::new() } else { t.clusters.clone() },
        comp,
    };
    let c = Candidate {
        generation: le32(&i.raw, I_GENERATION),
        origin: r.origin,
        kind,
        name,
        name_known: known,
        size: if kind == Kind::File { i.size } else { 0 },
        mode: i.mode,
        uid: i.uid,
        gid: i.gid,
        atime: secs(&i.raw, 32),
        mtime: secs(&i.raw, 48),
        ctime: secs(&i.raw, 40),
        state,
        confidence,
        notes,
        blocks_total: total,
        blocks_lost: lost,
        encrypted: i.encrypted(),
        inline: t.inline.clone(),
        native: native(native_data),
        ..Candidate::blank()
    };
    (c, le32(&i.raw, I_PINO))
}

/// The best name evidence of each inode: the entry seen most often, one
/// with a known folder first.
fn best_evidence(list: &[Ev]) -> HashMap<u32, Ev> {
    let mut count: HashMap<(u32, u32, &[u8]), u32> = HashMap::new();
    for e in list {
        *count.entry((e.ino, e.dir, &e.name)).or_default() += 1;
    }
    let mut best: HashMap<u32, (u32, &Ev)> = HashMap::new();
    for e in list {
        let n = 2 * count[&(e.ino, e.dir, e.name.as_slice())] + u32::from(e.dir != 0);
        let better = best.get(&e.ino).is_none_or(|(bn, b)| n > *bn || (n == *bn && e.name < b.name));
        if better {
            best.insert(e.ino, (n, e));
        }
    }
    best.into_iter().map(|(k, (_, e))| (k, e.clone())).collect()
}

/// Names whose inode copy is gone: metadata only candidates from entries.
fn add_catalog(sc: &Scanner, raws: &[Raw], list: &mut Vec<Candidate>, pino: &mut Vec<u32>, real: &mut Vec<u32>) {
    let vol = &sc.fs.vol;
    let have: std::collections::HashSet<u32> = raws.iter().map(|r| r.inode.ino).collect();
    let mut best: Vec<(u32, Ev)> = best_evidence(&sc.found.evidence).into_iter().collect();
    best.sort_by_key(|(k, _)| *k);
    for (ino, e) in best {
        if list.len() >= MAX_CANDS || have.contains(&ino) || sc.found.inodes.contains_key(&ino) {
            continue;
        }
        if vol.nat_committed(ino).is_ok_and(|n| n.blk != NULL_ADDR) {
            continue;
        }
        let kind = match e.ftype {
            dir::FT_DIR => Kind::Folder,
            dir::FT_REG | dir::FT_SYMLINK => Kind::File,
            _ => continue,
        };
        let c = Candidate {
            origin: Origin::Catalog,
            kind,
            name: String::from_utf8_lossy(&e.name).into_owned(),
            name_known: true,
            mode: if kind == Kind::Folder { 0o040_755 } else { 0o100_644 },
            native: native(FNative::default()),
            ..Candidate::blank()
        };
        list.push(c);
        pino.push(e.dir);
        real.push(ino);
    }
}

/// Names for candidates whose inode keeps none, and the folder of those
/// that have none.
fn name_all(sc: &Scanner, list: &mut [Candidate], pino: &mut [u32], real: &[u32]) {
    let best = best_evidence(&sc.found.evidence);
    for (i, c) in list.iter_mut().enumerate() {
        let Some(e) = best.get(&real[i]) else { continue };
        if !c.name_known && c.origin != Origin::Catalog && !c.encrypted {
            c.name = String::from_utf8_lossy(&e.name).into_owned();
            c.name_known = true;
            c.notes |= NOTE_NAME_GUESS;
        }
        if pino[i] == 0 {
            pino[i] = e.dir;
        }
    }
}

/// Sets `parent` (the number of the folder candidate, which is its index
/// plus one) and, for folders that are not deleted, `dir`.
fn link(sc: &Scanner, list: &mut [Candidate], pino: &[u32], real: &[u32]) {
    let mut folder: HashMap<u32, usize> = HashMap::new();
    for (i, c) in list.iter().enumerate() {
        if c.kind == Kind::Folder {
            let keep = folder.get(&real[i]).is_none_or(|&j| list[j].ctime <= c.ctime);
            if keep {
                folder.insert(real[i], i);
            }
        }
    }
    for (i, c) in list.iter_mut().enumerate() {
        let p = pino[i];
        if p == 0 || p == real[i] {
            continue;
        }
        let deleted_here = folder.get(&p).filter(|_| !sc.found.up.contains_key(&p));
        if let Some(&j) = deleted_here {
            c.parent = j as u32 + 1;
            c.dir = None;
        } else {
            c.dir = live_path(sc, p);
            c.parent = 0;
        }
    }
}

/// The path of a live folder.
fn live_path(sc: &Scanner, ino: u32) -> Option<String> {
    crate::undel_nat::path_to_root(ino, 64, |ino| {
        let (parent, name) = sc.found.up.get(&ino)?;
        Some((*parent != 0).then(|| (*parent, name.clone())))
    })
}
