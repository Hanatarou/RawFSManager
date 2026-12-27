//! ranges: a set of disjoint ranges of bytes or blocks, shared by the engines.

use std::collections::BTreeMap;

/// Folds each item into the one before it where `join` takes it (and says so);
/// the items come in the order in which neighbours follow each other.
pub(crate) fn coalesce<T>(items: impl IntoIterator<Item = T>, mut join: impl FnMut(&mut T, &T) -> bool) -> Vec<T> {
    let mut joined: Vec<T> = Vec::new();
    for item in items {
        if !joined.last_mut().is_some_and(|last| join(last, &item)) {
            joined.push(item);
        }
    }
    joined
}

/// A set of disjoint ranges [start, end), joined when they touch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ranges(pub BTreeMap<u64, u64>);

impl Ranges {
    pub fn add(&mut self, mut s: u64, mut e: u64) {
        if s >= e {
            return;
        }
        // Merge with every range touching [s, e).
        let touching: Vec<(u64, u64)> = self
            .0
            .range(..=e)
            .rev()
            .take_while(|(_, end)| **end >= s)
            .map(|(&a, &b)| (a, b))
            .collect();
        for (a, b) in touching {
            self.0.remove(&a);
            s = s.min(a);
            e = e.max(b);
        }
        self.0.insert(s, e);
    }

    pub fn remove(&mut self, s: u64, e: u64) {
        if s >= e {
            return;
        }
        let over: Vec<(u64, u64)> = self
            .0
            .range(..e)
            .rev()
            .take_while(|(_, end)| **end > s)
            .map(|(&a, &b)| (a, b))
            .collect();
        for (a, b) in over {
            self.0.remove(&a);
            if a < s {
                self.0.insert(a, s);
            }
            if b > e {
                self.0.insert(e, b);
            }
        }
    }

    /// The part of the set inside [s, e).
    pub fn clip(&self, s: u64, e: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let first = self.0.range(..=s).next_back().map(|(&a, _)| a).unwrap_or(s);
        for (&a, &b) in self.0.range(first..e) {
            let (a, b) = (a.max(s), b.min(e));
            if a < b {
                out.push((a, b));
            }
        }
        out
    }

    /// The parts of [s, e) not yet in the set; afterwards all of it is.
    pub fn take_new(&mut self, s: u64, e: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut at = s;
        for (a, b) in self.clip(s, e) {
            if a > at {
                out.push((at, a));
            }
            at = at.max(b);
        }
        if at < e {
            out.push((at, e));
        }
        self.add(s, e);
        out
    }
}
