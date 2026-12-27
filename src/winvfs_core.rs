//! winvfs_core — the arithmetic of the Explorer mount (the experimental "open
//! in Explorer" feature), with nothing from Windows in it so that it is
//! tested on every platform: which byte ranges are handed over for a request,
//! how they are cut, and which cached files are given back when the cache is
//! over its budget.

use std::collections::{BTreeMap, HashMap};

/// `s` as the NUL-terminated UTF-16 text the Windows calls take.
#[cfg(windows)]
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The text of a NUL-terminated UTF-16 string; empty for a null pointer.
///
/// # Safety
/// `p` is null or points to a NUL-terminated UTF-16 string.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
pub(crate) unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    // SAFETY: the caller guarantees the string ends with a NUL.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` units were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

/// A path of the view in its one spelling: with `/`, none at the ends.
pub fn slashed(rel: &str) -> String {
    rel.replace('\\', "/").trim_matches('/').to_string()
}

/// The components of a path written with either separator.
pub fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split(['\\', '/']).filter(|s| !s.is_empty())
}

/// The Cloud Files platform takes data in multiples of this many bytes
/// (except for the last piece of a file).
pub const ALIGN: u64 = 4096;

/// Bytes handed to the platform per transfer. A multiple of `ALIGN`; every
/// transfer also tells the platform the request is alive.
pub const CHUNK: u64 = 4 << 20;

/// Extra bytes delivered beyond what was required when the platform says it
/// would take them (read-ahead).
pub const READ_AHEAD: u64 = 8 << 20;

/// Bytes of the volume kept in the cache folder before the oldest files are
/// given back.
pub const CACHE_BUDGET: u64 = 2 << 30;

/// A request for data: the range the platform needs now and the one it would
/// like to have (length 0 when it has none). Offsets and lengths are as the
/// platform reports them (signed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub offset: i64,
    pub length: i64,
    pub optional_offset: i64,
    pub optional_length: i64,
}

fn round_down(v: u64) -> u64 {
    v & !(ALIGN - 1)
}

fn round_up(v: u64) -> u64 {
    v.div_ceil(ALIGN) * ALIGN
}

/// The range `[start, end)` to deliver for a request on a file of `size`
/// bytes: the required range widened to the alignment and cut at the end of
/// the file, plus the read-ahead the platform asked for. `None` when nothing
/// can be delivered (negative or empty request, or past the end).
pub fn plan(req: Request, size: u64) -> Option<(u64, u64)> {
    let off = u64::try_from(req.offset).ok()?;
    let len = u64::try_from(req.length).ok()?;
    if len == 0 || off >= size {
        return None;
    }
    let start = round_down(off);
    let required_end = off.saturating_add(len).min(size);
    let mut end = required_end;
    if let (Ok(oo), Ok(ol)) = (u64::try_from(req.optional_offset), u64::try_from(req.optional_length)) {
        // Only a wish that continues the required range is taken.
        if ol > 0 && oo <= required_end {
            end = end.max(oo.saturating_add(ol).min(required_end.saturating_add(READ_AHEAD)));
        }
    }
    let end = end.min(size);
    // Only the last piece of the file may end off the alignment.
    let end = if end == size { end } else { round_up(end).min(size) };
    Some((start, end))
}

/// The transfers that cover `[start, end)`, in order: `(offset, length)`, each
/// at most `CHUNK` bytes.
pub fn chunks(start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> {
    let mut at = start;
    std::iter::from_fn(move || {
        if at >= end {
            return None;
        }
        let len = (end - at).min(CHUNK);
        let item = (at, len);
        at += len;
        Some(item)
    })
}

/// Which hydrated files to hand back when the total goes over the budget.
#[derive(Debug)]
pub struct Cache {
    budget: u64,
    used: u64,
    clock: u64,
    /// Key -> (bytes, time of the last use).
    files: HashMap<String, (u64, u64)>,
    /// Time of the last use -> key: the oldest first, with no sorting on each
    /// request.
    order: BTreeMap<u64, String>,
}

impl Cache {
    pub fn new(budget: u64) -> Self {
        Cache { budget, used: 0, clock: 0, files: HashMap::new(), order: BTreeMap::new() }
    }

    /// Bytes counted so far.
    #[cfg(test)]
    pub fn used(&self) -> u64 {
        self.used
    }

    /// `key` (a path in the cache folder) holds data of `size` bytes and was
    /// just used.
    pub fn touch(&mut self, key: &str, size: u64) {
        self.clock += 1;
        let entry = self.files.entry(key.to_string()).or_insert((0, 0));
        self.used = self.used - entry.0 + size;
        self.order.remove(&entry.1);
        self.order.insert(self.clock, key.to_string());
        *entry = (size, self.clock);
    }

    /// `key` no longer holds data (given back, or deleted).
    pub fn forget(&mut self, key: &str) {
        if let Some((size, at)) = self.files.remove(key) {
            self.used -= size;
            self.order.remove(&at);
        }
    }

    /// The least recently used files whose removal brings the total back under
    /// the budget, never `keep` (the file in use), each with its size. They are
    /// forgotten here: a file that could not be given back is `touch`ed again
    /// by the caller.
    pub fn victims(&mut self, keep: &str) -> Vec<(String, u64)> {
        let mut over = self.used.saturating_sub(self.budget);
        let mut out = Vec::new();
        for key in self.order.values().filter(|k| k.as_str() != keep) {
            if over == 0 {
                break;
            }
            let size = self.files.get(key).map_or(0, |f| f.0);
            over = over.saturating_sub(size);
            out.push((key.clone(), size));
        }
        for (key, _) in &out {
            self.forget(key);
        }
        out
    }
}

/// Longest folder name of a mounted volume.
pub const NAME_MAX: usize = 40;

/// A character a Windows name cannot have.
/// A control character or one Windows keeps out of names.
pub(crate) fn bad_char(c: char) -> bool {
    c.is_control() || "<>:\"/\\|?*".contains(c)
}

/// Whether `name` is a folder name Windows takes as it is: not empty, up to
/// [`NAME_MAX`] characters, none of `<>:"/\|?*` or a control character, no dot
/// or space at the end, and not a device name (`CON`, `NUL`, `COM1`...).
pub fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= NAME_MAX
        && !name.chars().any(bad_char)
        && !name.ends_with(['.', ' '])
        && !name.starts_with(' ')
        && !is_device_name(name)
}

/// Whether Windows takes `name` for a device (`CON`, `NUL`, `COM1`...,
/// whatever follows the first dot).
pub(crate) fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    // Windows counts the superscript digits one to three too
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|port| matches!(port, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
}

/// The name offered for a volume with this label: the label made safe, or
/// `volume` when nothing is left of it.
pub fn default_name(label: &str) -> String {
    let safe: String = label
        .chars()
        .map(|c| if bad_char(c) { '_' } else { c })
        .collect();
    let cut: String = safe.trim_matches(['.', ' ']).chars().take(NAME_MAX).collect();
    let cut = cut.trim_end_matches(['.', ' ']).to_string();
    if name_ok(&cut) { cut } else { "volume".into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(o: i64, l: i64) -> Request {
        Request { offset: o, length: l, optional_offset: 0, optional_length: 0 }
    }

    #[test]
    fn the_required_range_is_widened_to_the_alignment() {
        assert_eq!(plan(req(5000, 100), 1 << 20), Some((4096, 8192)));
        assert_eq!(plan(req(0, 4096), 1 << 20), Some((0, 4096)));
        assert_eq!(plan(req(4096, 4097), 1 << 20), Some((4096, 12288)));
    }

    #[test]
    fn the_end_of_the_file_may_stay_unaligned() {
        assert_eq!(plan(req(0, 10_000), 10_000), Some((0, 10_000)));
        assert_eq!(plan(req(8192, 100_000), 10_000), Some((8192, 10_000)));
        assert_eq!(plan(req(0, 1), 1), Some((0, 1)));
    }

    #[test]
    fn nothing_is_planned_for_an_empty_or_impossible_request() {
        assert_eq!(plan(req(0, 0), 100), None);
        assert_eq!(plan(req(-1, 10), 100), None);
        assert_eq!(plan(req(0, -5), 100), None);
        assert_eq!(plan(req(100, 10), 100), None);
        assert_eq!(plan(req(0, 10), 0), None);
    }

    #[test]
    fn read_ahead_is_taken_only_when_it_continues_the_request() {
        let size = 100 << 20;
        let r = Request { offset: 0, length: 4096, optional_offset: 4096, optional_length: 64 << 20 };
        assert_eq!(plan(r, size), Some((0, 4096 + READ_AHEAD)));
        let far = Request { offset: 0, length: 4096, optional_offset: 50 << 20, optional_length: 4096 };
        assert_eq!(plan(far, size), Some((0, 4096)));
        let none = Request { offset: 0, length: 4096, optional_offset: -1, optional_length: -1 };
        assert_eq!(plan(none, size), Some((0, 4096)));
    }

    #[test]
    fn every_planned_range_is_cut_into_aligned_pieces() {
        for (o, l, size) in [(0, 1, 9u64), (1, 4_000_000, 20_000_000), (4096, 30_000_000, 31_234_567)] {
            let (s, e) = plan(req(o, l), size).unwrap();
            let pieces: Vec<_> = chunks(s, e).collect();
            let mut at = s;
            for (i, (off, len)) in pieces.iter().enumerate() {
                assert_eq!(*off, at);
                assert!(*len > 0 && *len <= CHUNK);
                assert_eq!(off % ALIGN, 0);
                if i + 1 < pieces.len() {
                    assert_eq!(len % ALIGN, 0);
                }
                at += len;
            }
            assert_eq!(at, e);
        }
    }

    #[test]
    fn an_empty_range_has_no_pieces() {
        assert_eq!(chunks(4096, 4096).count(), 0);
        assert_eq!(chunks(8192, 4096).count(), 0);
    }

    #[test]
    fn the_cache_gives_back_the_oldest_files_first() {
        let mut c = Cache::new(100);
        c.touch("a", 40);
        c.touch("b", 40);
        c.touch("c", 40);
        assert_eq!(c.used(), 120);
        assert_eq!(c.victims("c"), vec![("a".to_string(), 40)]);
        assert_eq!(c.used(), 80);
        assert!(c.victims("c").is_empty());
    }

    #[test]
    fn the_file_in_use_is_never_given_back() {
        let mut c = Cache::new(10);
        c.touch("big", 1000);
        assert!(c.victims("big").is_empty());
        c.touch("other", 5);
        assert_eq!(c.victims("big"), vec![("other".to_string(), 5)]);
    }

    #[test]
    fn using_a_file_again_makes_it_the_youngest() {
        let mut c = Cache::new(50);
        c.touch("a", 30);
        c.touch("b", 30);
        c.touch("a", 30);
        assert_eq!(c.victims("none"), vec![("b".to_string(), 30)]);
        assert_eq!(c.used(), 30);
    }

    #[test]
    fn forgetting_and_resizing_keep_the_total_right() {
        let mut c = Cache::new(1000);
        c.touch("a", 10);
        c.touch("a", 25);
        assert_eq!(c.used(), 25);
        c.forget("a");
        c.forget("a");
        assert_eq!(c.used(), 0);
    }

    #[test]
    fn names_windows_takes() {
        assert!(name_ok("disk1"));
        assert!(name_ok("My Disk (2)"));
        assert!(!name_ok(""));
        assert!(!name_ok("a/b"));
        assert!(!name_ok("a:b"));
        assert!(!name_ok("end."));
        assert!(!name_ok(" lead"));
        assert!(!name_ok("nul"));
        assert!(!name_ok("COM1.txt"));
        for name in ["COM¹", "com².log", "LPT³"] {
            assert!(!name_ok(name), "{name}");
        }
        assert!(name_ok("COM0"));
        assert!(!name_ok(&"x".repeat(NAME_MAX + 1)));
        assert!(name_ok(&"x".repeat(NAME_MAX)));
    }

    #[test]
    fn the_default_name_is_always_a_good_one() {
        assert_eq!(default_name("Data"), "Data");
        assert_eq!(default_name("a/b:c"), "a_b_c");
        assert_eq!(default_name(""), "volume");
        assert_eq!(default_name("..."), "volume");
        assert_eq!(default_name("CON"), "volume");
        assert!(name_ok(&default_name(&"é".repeat(100))));
    }
}
