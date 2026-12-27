//! Pieces shared by the deleted file search of the XFS and F2FS engines:
//! the notes they add to a candidate, block range arithmetic, the rule that
//! settles two deleted files claiming the same block, and the rebuilding of
//! the folders above a candidate.

use crate::undel_nat::{Claim, conflicts};
use crate::undel_core::{Candidate, Kind};
use std::collections::HashMap;

/// The data is shared with a live file (reflink): still intact.
pub const NOTE_SHARED: u32 = 1 << 24;
/// The data is on the realtime device, which is not searched.
pub const NOTE_REALTIME: u32 = 1 << 25;
/// Taken from an older copy of the metadata: the file may have changed after.
pub const NOTE_OLD_COPY: u32 = 1 << 26;
pub use crate::undel_nat::NOTE_COMPRESSED;
/// The name or the folder comes from a leftover entry and may be wrong.
pub const NOTE_NAME_GUESS: u32 = 1 << 28;
/// The kind (file or folder) was guessed.
pub const NOTE_KIND_GUESS: u32 = 1 << 29;

pub use crate::undel_nat::{in_ranges, merged, touches};

/// The parts of `[s, e)` that lie inside the sorted, joined ranges `r`.
pub fn clip(r: &[(u64, u64)], s: u64, e: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut i = r.partition_point(|x| x.1 <= s);
    while let Some(x) = r.get(i) {
        if x.0 >= e {
            break;
        }
        out.push((x.0.max(s), x.1.min(e)));
        i += 1;
    }
    out
}

/// When deleted files claim the same blocks, the one deleted later may have
/// written them after the other was gone: the older loses the blocks (both
/// when the order is not known). `spans` are `(from, to, file)`, `t_end[file]`
/// the time of the deletion (0 = not known). Returns the lost ranges of each
/// file, and false when there was too much overlap to compare all of them.
pub fn settle_conflicts(spans: &[(u64, u64, usize)], t_end: &[u32]) -> (Vec<Vec<(u64, u64)>>, bool) {
    let claims: Vec<Claim> = spans
        .iter()
        .map(|&(s, e, i)| Claim { owner: i, start: s, len: e.saturating_sub(s), time: u64::from(t_end.get(i).copied().unwrap_or(0)) })
        .collect();
    let mut lost: Vec<Vec<(u64, u64)>> = vec![Vec::new(); t_end.len()];
    let (taken, complete) = conflicts(&claims);
    for (claim, ranges) in claims.iter().zip(taken) {
        if let Some(l) = lost.get_mut(claim.owner) {
            l.extend(ranges.iter().map(|&(s, len)| (s, s.saturating_add(len))));
        }
    }
    (lost.into_iter().map(merged).collect(), complete)
}

/// One candidate per file: when two descriptions of it were found (`key`
/// tells files apart), the one that gives more is kept.
pub fn merge_by_key<W, K: std::hash::Hash + Eq>(
    works: Vec<W>,
    key: impl Fn(&W) -> K,
    cand: impl Fn(&mut W) -> &mut Candidate,
) -> Vec<W> {
    let mut best: HashMap<K, W> = HashMap::new();
    for mut w in works {
        let k = key(&w);
        let keep = match best.remove(&k) {
            None => w,
            Some(mut old) => {
                let (new_c, old_c) = (cand(&mut w), cand(&mut old));
                let better = (new_c.state.rank(), new_c.confidence) > (old_c.state.rank(), old_c.confidence);
                let (mut win, mut lose) = if better { (w, old) } else { (old, w) };
                if cand(&mut win).dtime == 0 {
                    cand(&mut win).dtime = cand(&mut lose).dtime;
                }
                win
            }
        };
        best.insert(k, keep);
    }
    best.into_values().collect()
}

/// Sets `dir` of every candidate: through the deleted folders above it (a
/// candidate's `parent` is the `ino` of the folder candidate holding it) and,
/// when the folder is a live one, the path in `live[i]`.
pub fn link_dirs(list: &mut [Candidate], live: &[Option<String>]) {
    let by_ino: HashMap<u32, usize> = list.iter().enumerate().map(|(i, c)| (c.ino, i)).collect();
    let mut memo: HashMap<usize, Option<String>> = HashMap::new();
    for i in 0..list.len() {
        let d = dir_of(list, &by_ino, live, &mut memo, i, 0);
        list[i].dir = d;
    }
}

fn dir_of(
    list: &[Candidate],
    by_ino: &HashMap<u32, usize>,
    live: &[Option<String>],
    memo: &mut HashMap<usize, Option<String>>,
    i: usize,
    depth: u32,
) -> Option<String> {
    if let Some(m) = memo.get(&i) {
        return m.clone();
    }
    let c = &list[i];
    let res = if c.parent == 0 {
        live.get(i).cloned().flatten()
    } else if depth > 64 {
        None
    } else {
        match by_ino.get(&c.parent) {
            Some(&p) if p != i && list[p].kind == Kind::Folder => {
                dir_of(list, by_ino, live, memo, p, depth + 1).map(|d| format!("{d}/{}", list[p].name))
            }
            _ => None,
        }
    };
    memo.insert(i, res.clone());
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let r = merged(vec![(10, 20), (15, 30), (40, 50), (5, 5)]);
        assert_eq!(r, vec![(10, 30), (40, 50)]);
        assert!(in_ranges(&r, 10) && in_ranges(&r, 29) && !in_ranges(&r, 30) && !in_ranges(&r, 9));
        assert!(touches(&r, 29, 41) && !touches(&r, 30, 40));
        assert_eq!(clip(&r, 0, 45), vec![(10, 30), (40, 45)]);
    }

    #[test]
    fn conflicts_by_time() {
        let lost = settle_conflicts(&[(0, 10, 0), (5, 15, 1)], &[100, 200]).0;
        assert_eq!(lost[0], vec![(5, 10)]);
        assert!(lost[1].is_empty());
        let both = settle_conflicts(&[(0, 10, 0), (5, 15, 1)], &[0, 200]).0;
        assert_eq!(both[0], vec![(5, 10)]);
        assert_eq!(both[1], vec![(5, 10)]);
    }
}

/// The parts of the sorted, joined ranges `a` that `b` (sorted, joined) does
/// not cover.
pub fn subtract(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(s, e) in a {
        let mut at = s;
        for (bs, be) in clip(b, s, e) {
            if bs > at {
                out.push((at, bs));
            }
            at = at.max(be);
        }
        if at < e {
            out.push((at, e));
        }
    }
    out
}

#[cfg(test)]
mod subtract_tests {
    use super::*;

    #[test]
    fn subtract_ranges() {
        let a = [(0, 10), (20, 30)];
        let b = [(2, 4), (8, 25)];
        assert_eq!(subtract(&a, &b), vec![(0, 2), (4, 8), (25, 30)]);
        assert_eq!(subtract(&a, &[]), a.to_vec());
    }
}
