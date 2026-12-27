//! Folders that ignore letter case (ext4 `casefold`): two names are the same
//! when their canonical decomposition with full case folding (Unicode 12.1,
//! default-ignorable code points dropped) is the same, which is what the
//! kernel compares and what the folder's hash is made of. A name that is not
//! valid UTF-8 or holds a code point Unicode 12.1 does not assign is
//! compared and hashed as plain bytes (a volume without the strict flag).

use super::casefold_data::{ASSIGNED, CCC, DATA, MAP};
use crate::unicode_common::{ccc, order_marks, push_hangul};

fn assigned(c: u32) -> bool {
    ASSIGNED
        .binary_search_by(|&(a, b)| {
            if b < c {
                std::cmp::Ordering::Less
            } else if a > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn push(c: u32, out: &mut Vec<u32>) {
    if push_hangul(c, out) {
        return;
    }
    if c >= 0x80
        && let Ok(i) = MAP.binary_search_by(|e| e.0.cmp(&c))
    {
        let (_, start, len) = MAP[i];
        out.extend_from_slice(&DATA[usize::from(start)..usize::from(start) + usize::from(len)]);
        return;
    }
    out.push(if (0x41..=0x5A).contains(&c) { c + 0x20 } else { c });
}

/// The folded form of `name` as code points, or `None` when the name is not
/// something Unicode 12.1 can fold.
fn fold_points(name: &[u8]) -> Option<Vec<u32>> {
    let s = std::str::from_utf8(name).ok()?;
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let c = ch as u32;
        if c >= 0x80 && !assigned(c) {
            return None;
        }
        push(c, &mut out);
    }
    order_marks(&mut out, |c| ccc(CCC, c));
    Some(out)
}

/// The UTF-8 bytes the kernel hashes for `name` in a casefolded folder:
/// `None` (hash the name as it is) when it cannot be folded or the folded
/// form does not fit a name.
pub fn folded(name: &[u8]) -> Option<Vec<u8>> {
    let pts = fold_points(name)?;
    let mut out = Vec::with_capacity(pts.len());
    for c in pts {
        let ch = char::from_u32(c)?;
        let mut b = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
    }
    (out.len() <= 255).then_some(out)
}

/// Whether two names are the same name in a casefolded folder.
pub fn same(a: &str, b: &str) -> bool {
    match (fold_points(a.as_bytes()), fold_points(b.as_bytes())) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_and_accents_fold() {
        assert!(same("README", "readme"));
        assert!(same("Ünï", "ünï"));
        assert!(same("é", "e\u{301}"), "composed and decomposed are one name");
        assert!(same("Straße", "STRASSE"), "full folding: ß is ss");
        assert!(same("İ", "i\u{307}"));
        assert!(!same("a", "b"));
        assert!(same("a\u{AD}b", "ab"), "soft hyphen is ignorable");
        assert!(same("한글", "\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}"));
    }

    #[test]
    fn marks_are_put_in_order() {
        assert!(same("a\u{323}\u{301}", "a\u{301}\u{323}"));
    }

    #[test]
    fn unfoldable_names_compare_as_bytes() {
        assert!(!same("\u{378}a", "\u{378}A"), "unassigned code point: bytes");
        assert!(same("\u{378}a", "\u{378}a"));
        assert_eq!(folded(b"\xff"), None);
        assert_eq!(folded("Ab".as_bytes()).unwrap(), b"ab");
    }
}
