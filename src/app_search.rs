//! Searching the open volume: a breadth-first walk on its own read-only
//! handle that hands over each hit as it is found, with progress, and that
//! stops as soon as it is told to.

use super::extract::Above;
use super::*;
use crate::search::{BLOCK, Matcher, OVERLAP};
use std::collections::VecDeque;

/// Hits kept before the search gives up, to bound the list.
pub const HIT_LIMIT: usize = 20_000;

/// A file or folder that fits the query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Absolute path in the volume.
    pub path: String,
    /// It is a folder.
    pub is_dir: bool,
    /// Size of a file (0 for a folder).
    pub size: u64,
}

/// How a search ended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SearchEnd {
    /// It stopped at [`HIT_LIMIT`] hits.
    pub truncated: bool,
    /// Folders or files that could not be read (encrypted, damaged).
    pub unreadable: u64,
}

/// Whether the contents of `path` hold the term. `done` is told the bytes
/// read, block by block.
fn file_has(
    fs: &dyn FileSystem,
    // The path and the size.
    (path, size): (&str, u64),
    // Block plus overlap, one for the whole walk.
    buf: &mut [u8],
    m: &Matcher,
    stop: &dyn Fn() -> bool,
    done: &mut dyn FnMut(u64),
    unreadable: &mut u64,
) -> bool {
    let (mut keep, mut off) = (0usize, 0u64);
    // A file is read up to its size, so a volume that keeps answering past
    // the end cannot make the search go on for ever.
    loop {
        if stop() || off >= size {
            return false;
        }
        let n = match fs.read_file(path, off, &mut buf[keep..keep + BLOCK]) {
            Ok(0) => return false,
            Ok(n) => n,
            Err(_) => {
                *unreadable += 1;
                return false;
            }
        };
        let end = keep + n;
        if m.bytes_fit(&buf[..end]) {
            return true;
        }
        off += n as u64;
        done(n as u64);
        // The tail stays in front of the next block.
        keep = end.min(OVERLAP);
        buf.copy_within(end - keep..end, 0);
    }
}

/// Walks `fs` from `start`. `progress(done, total)` counts folders listed
/// against folders found so far (names), or bytes read against bytes of the
/// files found so far (contents): an estimate that firms up as it goes.
pub fn walk(
    fs: &dyn FileSystem,
    start: &str,
    m: &Matcher,
    stop: &dyn Fn() -> bool,
    hit: &mut dyn FnMut(Hit),
    progress: &mut dyn FnMut(u64, u64),
) -> SearchEnd {
    let mut end = SearchEnd::default();
    let mut queue = VecDeque::from([(start.to_string(), 0u32, Above::default())]);
    let (mut listed, mut found) = (0u64, 1u64);
    let (mut read, mut bytes) = (0u64, 0u64);
    let mut hits = 0usize;
    let content = m.is_content();
    let mut buf = vec![0u8; if content { BLOCK + OVERLAP } else { 0 }];
    while let Some((dir, depth, above)) = queue.pop_front() {
        if stop() {
            return end;
        }
        let Ok(list) = fs.list(&dir) else {
            end.unreadable += 1;
            listed += 1;
            continue;
        };
        listed += 1;
        let Some(below) = above.enter(&list) else {
            end.unreadable += 1;
            continue;
        };
        for e in list {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let path = join_path(&dir, &e.name);
            let is_folder = e.is_dir && !e.is_symlink;
            let fits = if content {
                if e.is_dir || e.is_symlink || e.size == 0 {
                    false
                } else {
                    bytes = bytes.saturating_add(e.size);
                    progress(read, bytes);
                    let mut add = |n: u64| {
                        read += n;
                        progress(read, bytes);
                    };
                    file_has(fs, (&path, e.size), &mut buf, m, stop, &mut add, &mut end.unreadable)
                }
            } else {
                m.name_fits(&e.name, &path)
            };
            if stop() {
                return end;
            }
            if fits {
                hit(Hit { path: path.clone(), is_dir: e.is_dir, size: if e.is_dir { 0 } else { e.size } });
                hits += 1;
                if hits >= HIT_LIMIT {
                    end.truncated = true;
                    return end;
                }
            }
            if is_folder && depth < MAX_DEPTH {
                found += 1;
                queue.push_back((path, depth + 1, below.clone()));
            }
        }
        if !content {
            progress(listed, found);
        }
    }
    if content {
        progress(bytes, bytes);
    } else {
        progress(found, found);
    }
    end
}

/// Opens the volume on its own read-only handle and searches it.
pub fn search_volume(
    vol: &OpenedVolume,
    allow_dirty: bool,
    start: &str,
    m: &Matcher,
    stop: &dyn Fn() -> bool,
    hit: &mut dyn FnMut(Hit),
    progress: &mut dyn FnMut(u64, u64),
) -> FsResult<SearchEnd> {
    let target = open_reader(vol, allow_dirty)?;
    Ok(walk(target.as_fs(), start, m, stop, hit, progress))
}

impl App {
    /// Shows the folder `cwd`, as `listed`, and selects the entry `name` (the
    /// row is returned).
    pub fn show_found(&mut self, cwd: Vec<String>, listed: FsResult<Vec<Entry>>, name: &str) -> Option<usize> {
        self.arrive(cwd, listed);
        self.select_named(name)
    }

    /// Shows the folder that holds `path` and selects the entry (the row is
    /// returned). `None` when the volume is busy or the entry is gone. The
    /// window lists the folder apart; the tests (`tests/all`) use this.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn reveal(&mut self, path: &str) -> Option<usize> {
        if self.is_away() {
            return None;
        }
        let (cwd, folder, name) = Self::holder_of(path)?;
        let listed = self.session.target.as_ref()?.as_fs().list(&folder);
        self.show_found(cwd, listed, &name)
    }

    /// The folder that holds `path` (parts and path) and the entry's name.
    pub fn holder_of(path: &str) -> Option<(Vec<String>, String, String)> {
        let mut parts: Vec<String> =
            path.split('/').filter(|p| !p.is_empty()).map(str::to_string).collect();
        let name = parts.pop()?;
        let folder = format!("/{}", parts.join("/"));
        Some((parts, folder, name))
    }

    /// Selects the entry called `name` in the folder on screen (the row is
    /// returned).
    pub fn select_named(&mut self, name: &str) -> Option<usize> {
        let row = self.view.entries.iter().position(|e| e.name == name)?;
        self.select(row);
        Some(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::Query;
    use std::collections::BTreeMap;

    /// A tree in memory: path -> None for a folder, Some(bytes) for a file.
    struct Mem(BTreeMap<String, Option<Vec<u8>>>);

    impl FileSystem for Mem {
        fn info(&self) -> FsInfo {
            FsInfo {
                kind: String::new(),
                label: String::new(),
                uuid: String::new(),
                block_size: 0,
                block_count: 0,
                free_blocks: 0,
                free_inodes: 0,
                features: Vec::new(),
                unknown_features: Vec::new(),
                needs_journal_recovery: false,
                warnings: Vec::new(),
            }
        }
        fn lookup(&self, _: &str) -> FsResult<Entry> {
            Err(FsError::Unsupported("test".into()))
        }
        fn list(&self, path: &str) -> FsResult<Vec<Entry>> {
            let prefix = if path == "/" { "/".to_string() } else { format!("{path}/") };
            Ok(self
                .0
                .iter()
                .filter_map(|(p, v)| {
                    let rest = p.strip_prefix(&prefix)?;
                    (!rest.contains('/') && !rest.is_empty()).then(|| Entry {
                        name: rest.to_string(),
                        inode: 0,
                        is_dir: v.is_none(),
                        is_symlink: false,
                        size: v.as_ref().map_or(0, |b| b.len() as u64),
                        mode: 0,
                        marks: 0,
                        times: Default::default(),
                    })
                })
                .collect())
        }
        fn read_file(&self, path: &str, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
            let Some(Some(data)) = self.0.get(path) else { return Err(FsError::Unsupported("x".into())) };
            let from = (offset as usize).min(data.len());
            let n = buf.len().min(data.len() - from);
            buf[..n].copy_from_slice(&data[from..from + n]);
            Ok(n)
        }
        fn read_file_all(&self, _: &str, _: u64) -> FsResult<Vec<u8>> {
            Err(FsError::Unsupported("test".into()))
        }
    }

    fn tree() -> Mem {
        let mut t = BTreeMap::new();
        t.insert("/fotos".to_string(), None);
        t.insert("/fotos/2023".to_string(), None);
        t.insert("/fotos/2023/a.jpg".to_string(), Some(b"jpegdata".to_vec()));
        t.insert("/fotos/2022.jpg".to_string(), Some(b"x".to_vec()));
        t.insert("/notes.txt".to_string(), Some(b"the secret is here".to_vec()));
        // A match that spans two blocks.
        let mut big = vec![b'.'; BLOCK - 3];
        big.extend_from_slice(b"NEEDLE");
        big.extend(vec![b'.'; 100]);
        t.insert("/big.bin".to_string(), Some(big));
        Mem(t)
    }

    fn run(q: &Query) -> (Vec<String>, SearchEnd, Vec<(u64, u64)>) {
        let m = Matcher::new(q).unwrap();
        let (mut paths, mut steps) = (Vec::new(), Vec::new());
        let end = walk(&tree(), "/", &m, &|| false, &mut |h| paths.push(h.path), &mut |d, t| steps.push((d, t)));
        paths.sort();
        (paths, end, steps)
    }

    fn q(term: &str, regex: bool, content: bool) -> Query {
        Query { term: term.into(), regex, content }
    }

    #[test]
    fn names_of_files_and_folders_are_found() {
        let (p, end, steps) = run(&q("*.jpg", false, false));
        assert_eq!(p, ["/fotos/2022.jpg", "/fotos/2023/a.jpg"]);
        assert_eq!(end, SearchEnd::default());
        assert_eq!(*steps.last().unwrap(), (3, 3));
        let (p, ..) = run(&q("2023", false, false));
        assert_eq!(p, ["/fotos/2023"]);
    }

    #[test]
    fn a_path_term_looks_inside_folders() {
        let (p, ..) = run(&q("fotos/2023/*", false, false));
        assert_eq!(p, ["/fotos/2023/a.jpg"]);
        let (p, ..) = run(&q(r"^/fotos/\d+$", true, false));
        assert_eq!(p, ["/fotos/2023"]);
    }

    #[test]
    fn contents_are_found_across_block_edges() {
        let (p, _, steps) = run(&q("secret*here", false, true));
        assert_eq!(p, ["/notes.txt"]);
        assert_eq!(steps.last().unwrap().0, steps.last().unwrap().1);
        let (p, ..) = run(&q("needle", false, true));
        assert_eq!(p, ["/big.bin"]);
        let (p, ..) = run(&q("absent", false, true));
        assert!(p.is_empty());
    }

    #[test]
    fn stopping_ends_the_walk_at_once() {
        let m = Matcher::new(&q("*", false, false)).unwrap();
        let mut n = 0;
        let end = walk(&tree(), "/", &m, &|| true, &mut |_| n += 1, &mut |_, _| {});
        assert_eq!((n, end), (0, SearchEnd::default()));
    }
}
