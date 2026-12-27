//! What the two name normalisations (APFS and ext4) share: the combining
//! class lookup, the canonical ordering and the decomposition of Hangul
//! syllables. Each keeps its own tables, of its own Unicode version.

use std::cmp::Ordering;

/// The combining class of `c` in `table`: sorted ranges (first, last, class).
pub(crate) fn ccc(table: &[(u32, u32, u8)], c: u32) -> u8 {
    if c < 0x300 {
        return 0;
    }
    table
        .binary_search_by(|&(a, b, _)| {
            if b < c {
                Ordering::Less
            } else if a > c {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .map_or(0, |i| table[i].2)
}

/// Appends the jamo of the Hangul syllable `c`; `false` when it is none.
pub(crate) fn push_hangul<T: From<u16>>(c: u32, out: &mut Vec<T>) -> bool {
    let s = c.wrapping_sub(0xAC00);
    if s >= 19 * 21 * 28 {
        return false;
    }
    // every jamo is below 0x1200
    let mut push = |j: u32| out.push(T::from(j as u16));
    push(0x1100 + s / (21 * 28));
    push(0x1161 + (s % (21 * 28)) / 28);
    if !s.is_multiple_of(28) {
        push(0x11A7 + s % 28);
    }
    true
}

/// Canonical ordering: a stable sort by class of every run of combining marks.
pub(crate) fn order_marks(out: &mut [u32], class: impl Fn(u32) -> u8) {
    for run in out.split_mut(|&c| class(c) == 0) {
        run.sort_by_key(|&c| class(c));
    }
}
