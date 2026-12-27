//! Extracting to the host: sizing a tree, copying it out with progress and
//! cancellation, what a drag out of the window offers, and folder statistics.

use super::*;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// The folders a walk went through to reach the one it lists, each known by
/// what it holds: inode numbers repeat between subvolumes and datasets, a
/// whole listing does not. In a damaged volume a folder can hold one of those
/// above it, and a walk that did not see it would go round until the depth
/// limit, the number of paths doubling on the way.
#[derive(Default, Clone)]
pub(super) struct Above(Option<Rc<(u64, Above)>>);

impl Above {
    /// The folders above the content of `list`, or `None` when the folder
    /// that holds it is one of those already there.
    pub(super) fn enter(&self, list: &[Entry]) -> Option<Above> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for e in list.iter().filter(|e| e.name != "." && e.name != "..") {
            (&e.name, e.inode, e.size, e.is_dir).hash(&mut h);
        }
        let print = h.finish();
        let mut at = self;
        while let Some(link) = &at.0 {
            // an empty folder holds nothing above it
            if link.0 == print {
                return None;
            }
            at = &link.1;
        }
        Some(Above(Some(Rc::new((print, self.clone())))))
    }
}

pub(super) fn tree_size(
    fs: &dyn FileSystem,
    src: &str,
    e: &Entry,
    depth: u32,
    p: &Progress,
    files: &mut u64,
    above: &Above,
) -> u64 {
    if p.cancel.load(Ordering::Relaxed) || e.is_symlink || depth > MAX_DEPTH {
        return 0;
    }
    if !e.is_dir {
        *files += 1;
        return e.size;
    }
    let Ok(list) = fs.list(src) else { return 0 };
    let Some(above) = above.enter(&list) else { return 0 };
    list.iter()
        .filter(|c| c.name != "." && c.name != "..")
        .map(|c| tree_size(fs, &join_path(src, &c.name), c, depth + 1, p, files, &above))
        .fold(0, u64::saturating_add)
}

/// Bytes copied from the volume in one call.
pub(super) const COPY_BUF: usize = 256 * 1024;

/// One extraction of a tree from the volume to the host.
pub(super) struct Extraction<'a> {
    pub(super) fs: &'a dyn FileSystem,
    pub(super) p: &'a Progress,
    pub(super) r: &'a mut ExtractReport,
    /// The copy buffer, one for the whole tree (`COPY_BUF` bytes).
    pub(super) buf: Vec<u8>,
    /// A refused date was already logged (once per extraction).
    pub(super) date_warned: bool,
    /// The folders above the one being copied.
    pub(super) above: Above,
}

impl Extraction<'_> {
    /// Recursive extraction of `src` (symlinks are skipped).
    pub(super) fn walk(&mut self, src: &str, entry: &Entry, dest: &str, depth: u32) -> FsResult<()> {
        if self.p.cancel.load(Ordering::Relaxed) {
            self.r.cancelled = true;
            return Ok(());
        }
        if entry.is_symlink || depth > MAX_DEPTH {
            self.r.skipped += 1;
            return Ok(());
        }
        if entry.is_dir {
            // A folder that was already there keeps its own dates.
            let existed = std::path::Path::new(dest).is_dir();
            std::fs::create_dir_all(dest).map_err(FsError::Io)?;
            let list = self.fs.list(src)?;
            let Some(below) = self.above.enter(&list) else {
                // the folder holds itself: its content is already being copied
                self.r.skipped += 1;
                return Ok(());
            };
            let above = std::mem::replace(&mut self.above, below);
            let mut done = Ok(());
            for e in list {
                if e.name == "." || e.name == ".." {
                    continue;
                }
                let child = join_path(src, &e.name);
                let to = std::path::Path::new(dest).join(host_name(&e.name));
                done = self.walk(&child, &e, &to.to_string_lossy(), depth + 1);
                if done.is_err() || self.r.cancelled {
                    break;
                }
            }
            self.above = above;
            done?;
            // After the content, which would move the dates.
            if !existed {
                let dated = open_folder(dest).and_then(|f| set_dates(&f, entry.times));
                self.note_dates(dated);
            }
            return Ok(());
        }
        use std::io::Write;
        self.p.set_current(src);
        let (mut out, path) = create_unique(dest).map_err(FsError::Io)?;
        let mut off = 0u64;
        let copied = loop {
            if self.p.cancel.load(Ordering::Relaxed) {
                self.r.cancelled = true;
                break Ok(());
            }
            match self.fs.read_file(src, off, &mut self.buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if let Err(e) = out.write_all(&self.buf[..n]) {
                        break Err(FsError::Io(e));
                    }
                    off += n as u64;
                    self.p.done.fetch_add(n as u64, Ordering::Relaxed);
                    // a damaged volume must not fill the host disk
                    if off > entry.size {
                        break Err(FsError::Corrupt("the file reads past its size".into()));
                    }
                }
                Err(e) => break Err(e),
            }
        };
        if !self.r.cancelled && copied.is_ok() {
            let dated = set_dates(&out, entry.times);
            self.note_dates(dated);
        }
        drop(out);
        if self.r.cancelled || copied.is_err() {
            // A partial file must not pass for a good one.
            let _ = std::fs::remove_file(path);
        } else {
            self.r.files += 1;
            self.p.files_done.fetch_add(1, Ordering::Relaxed);
        }
        copied
    }

    /// The content is what matters: a host that refuses a date does not fail
    /// the extraction.
    fn note_dates(&mut self, dated: std::io::Result<()>) {
        if let Err(e) = dated
            && !std::mem::replace(&mut self.date_warned, true)
        {
            crate::applog::warn(&format!("extract: the dates could not be set: {e}"));
        }
    }
}

/// One file or folder offered to the host by a drag.
#[derive(Debug, Clone)]
pub struct DragItem {
    /// Path below the drop target, with `\\` between the parts.
    pub name: String,
    /// Path in the volume.
    pub src: String,
    /// A folder (it has no content).
    pub is_dir: bool,
    /// Bytes of a file.
    pub size: u64,
    /// The dates the volume keeps for it.
    pub times: crate::fs_core::Times,
}

/// The longest relative name the shell accepts, in UTF-16 units.
const DRAG_NAME_MAX: usize = 259;

/// The entries being dragged. Nothing is read from the volume until the drop
/// target asks, and nothing is copied to a temporary place.
pub struct DragSource {
    pub(super) vol: OpenedVolume,
    pub(super) allow_dirty: bool,
    pub(super) roots: Vec<(String, Entry)>,
    pub(super) reader: Option<Target>,
}

impl DragSource {
    fn reader(&mut self) -> FsResult<&dyn FileSystem> {
        if self.reader.is_none() {
            self.reader = Some(open_reader(&self.vol, self.allow_dirty)?);
        }
        match &self.reader {
            Some(t) => Ok(t.as_fs()),
            None => Err(FsError::NotFound(self.vol.path.clone())),
        }
    }

    /// Everything below the dragged entries, folders before their content,
    /// and the number of entries left out (symbolic links, folders too deep,
    /// names too long for the host).
    pub fn list(&mut self) -> FsResult<(Vec<DragItem>, usize)> {
        let mut stack: Vec<(String, Entry, String, u32, Above)> = Vec::new();
        let mut taken = HashSet::new();
        let mut skipped = 0;
        for (src, entry) in self.roots.iter().rev() {
            match unique_name(&mut taken, "", &entry.name) {
                Some(name) => stack.push((src.clone(), entry.clone(), name, 0, Above::default())),
                None => skipped += 1,
            }
        }
        let fs = self.reader()?;
        let mut out = Vec::new();
        let mut path_bytes = 0u64;
        while let Some((src, entry, name, depth, above)) = stack.pop() {
            // Refused while listing: nobody takes a longer list.
            if out.len() + stack.len() >= crate::handoff::MAX_ENTRIES {
                let max = crate::handoff::MAX_ENTRIES;
                return Err(FsError::Unsupported(format!("too many entries to drag at once (over {max})")));
            }
            // The whole relative path too: the other window of the program
            // refuses a list with a longer one.
            if entry.is_symlink
                || depth > MAX_DEPTH
                || name.encode_utf16().count() > DRAG_NAME_MAX
                || name.len() > crate::handoff::MAX_PATH as usize
            {
                skipped += 1;
                continue;
            }
            path_bytes += name.len() as u64;
            if path_bytes > crate::handoff::MAX_PATH_BYTES {
                return Err(FsError::Unsupported("the names to drag are too long to list at once".into()));
            }
            if entry.is_dir {
                let mut taken = HashSet::new();
                let list = fs.list(&src)?;
                let Some(below) = above.enter(&list) else {
                    skipped += 1;
                    continue;
                };
                let children: Vec<_> = list
                    .into_iter()
                    .filter(|c| c.name != "." && c.name != "..")
                    .filter_map(|c| match unique_name(&mut taken, &name, &c.name) {
                        Some(to) => Some((join_path(&src, &c.name), c, to, depth + 1, below.clone())),
                        None => {
                            skipped += 1;
                            None
                        }
                    })
                    .collect();
                stack.extend(children.into_iter().rev());
            }
            out.push(DragItem {
                size: if entry.is_dir { 0 } else { entry.size },
                is_dir: entry.is_dir,
                times: entry.times,
                name,
                src,
            });
        }
        Ok((out, skipped))
    }

    /// Reads part of a file of the list (0 = end of the file).
    pub fn read(&mut self, src: &str, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
        self.reader()?.read_file(src, offset, buf)
    }
}

/// `name` made safe for the host and different, ignoring case, from the names
/// already taken in the same folder; none when no number is left for it.
pub(super) fn unique_name(taken: &mut HashSet<String>, folder: &str, name: &str) -> Option<String> {
    let safe = host_name(name);
    let (stem, ext) = split_to_number(&safe);
    let candidate = if taken.insert(safe.to_lowercase()) {
        safe.clone()
    } else {
        first_free(stem, ext, |c| Ok::<_, std::convert::Infallible>(!taken.insert(c.to_lowercase()))).ok().flatten()?
    };
    Some(if folder.is_empty() {
        candidate
    } else {
        format!("{folder}\\{candidate}")
    })
}

/// What a folder holds, all levels below it.
#[derive(Debug, Default, Clone, Copy)]
pub struct DirStat {
    /// Files (symbolic links included).
    pub files: u64,
    /// Folders.
    pub dirs: u64,
    /// Sum of the file sizes.
    pub bytes: u64,
    /// The count stopped early: the numbers are minimums.
    pub partial: bool,
}

/// Entries counted per folder before giving up, to bound the cost.
const STAT_LIMIT: u64 = 200_000;

/// Counts each folder of `paths` on its own handle, handing the results to
/// `report` one by one. Stops as soon as `stop` returns true.
pub fn dir_stats(
    vol: &OpenedVolume,
    allow_dirty: bool,
    paths: &[String],
    stop: &dyn Fn() -> bool,
    report: &mut dyn FnMut(&str, DirStat),
) -> FsResult<()> {
    let target = open_reader(vol, allow_dirty)?;
    let fs = target.as_fs();
    for root in paths {
        let mut st = DirStat::default();
        let mut stack = vec![(root.clone(), 0u32, Above::default())];
        while let Some((dir, depth, above)) = stack.pop() {
            if stop() {
                return Ok(());
            }
            if st.files + st.dirs >= STAT_LIMIT || depth > MAX_DEPTH {
                st.partial = true;
                break;
            }
            let Ok(list) = fs.list(&dir) else {
                st.partial = true;
                continue;
            };
            let Some(below) = above.enter(&list) else {
                st.partial = true;
                continue;
            };
            for e in list {
                if e.name == "." || e.name == ".." {
                    continue;
                }
                if e.is_dir && !e.is_symlink {
                    st.dirs += 1;
                    stack.push((join_path(&dir, &e.name), depth + 1, below.clone()));
                } else {
                    st.files += 1;
                    if !e.is_symlink {
                        st.bytes = st.bytes.saturating_add(e.size);
                    }
                }
            }
        }
        report(root, st);
    }
    Ok(())
}

/// Runs a planned extraction on its own read-only handle, so the application
/// state stays free while it runs.
pub fn run_extract(plan: &ExtractPlan, p: &Progress) -> FsResult<ExtractReport> {
    let target = open_reader(&plan.vol, plan.allow_dirty)?;
    let fs = target.as_fs();
    // Added to what the progress already holds.
    let mut files = 0;
    let bytes = tree_size(fs, &plan.src, &plan.entry, 0, p, &mut files, &Above::default());
    p.total.fetch_add(bytes, Ordering::Relaxed);
    p.files_total.fetch_add(files, Ordering::Relaxed);
    let mut r = ExtractReport::default();
    Extraction { fs, p, r: &mut r, buf: vec![0u8; COPY_BUF], date_warned: false, above: Above::default() }.walk(&plan.src, &plan.entry, &plan.dest, 0)?;
    Ok(r)
}

/// Runs the plans one after the other on their own read-only handles,
/// stopping at the first cancellation or error. One result per plan run.
pub fn run_extracts(plans: &[ExtractPlan], p: &Progress) -> Vec<FsResult<ExtractReport>> {
    let mut out = Vec::new();
    for plan in plans {
        let r = run_extract(plan, p);
        let go_on = matches!(&r, Ok(x) if !x.cancelled);
        out.push(r);
        if !go_on {
            break;
        }
    }
    out
}

// ---- the plans the window asks for before reading ----------------------------

impl App {
    /// What loading the preview of `idx` needs, so that the reading happens
    /// without holding the application state.
    pub fn preview_plan(&mut self, idx: usize) -> Option<PreviewPlan> {
        if self.is_away() || self.view.selected != Some(idx) {
            return None;
        }
        let entry = self.view.entries.get(idx)?.clone();
        Some(PreviewPlan {
            vol: self.session.opened.clone()?,
            allow_dirty: self.allow_dirty,
            idx,
            path: join_path(&self.current_path(), &entry.name),
            entry,
            lang: self.ui.lang.clone(),
        })
    }

    /// Shows a loaded preview, unless the selection moved on meanwhile.
    pub fn apply_preview(&mut self, plan: &PreviewPlan, shown: PreviewContent) {
        let current = self
            .view.entries
            .get(plan.idx)
            .map(|e| join_path(&self.current_path(), &e.name));
        if !self.is_away()
            && self.view.selected == Some(plan.idx)
            && current.as_deref() == Some(&plan.path)
        {
            self.show_preview_content(shown);
        }
    }

    /// Plans the extraction of the selected entry into a host folder.
    pub fn extract_plan(&mut self, folder: &str) -> Option<ExtractPlan> {
        let vol = self.session.opened.clone()?;
        let Some(entry) = self.view.selected.and_then(|i| self.view.entries.get(i)).cloned() else {
            self.status = self.ui.lang.tr("status.need_select");
            return None;
        };
        let src = join_path(&self.current_path(), &entry.name);
        let dest = std::path::Path::new(folder)
            .join(host_name(&entry.name))
            .to_string_lossy()
            .into_owned();
        Some(ExtractPlan {
            vol,
            allow_dirty: self.allow_dirty,
            src,
            entry,
            dest,
        })
    }

    /// Plans extracting each of the named entries of the folder on screen
    /// into the host folder `folder` (a drag let go over a folder).
    pub fn drag_plans(&self, names: &[String], folder: &str) -> Vec<ExtractPlan> {
        let Some(vol) = self.session.opened.clone() else {
            return Vec::new();
        };
        let cur = self.current_path();
        self.view.entries
            .iter()
            .filter(|e| names.contains(&e.name))
            .map(|e| ExtractPlan {
                vol: vol.clone(),
                allow_dirty: self.allow_dirty,
                src: join_path(&cur, &e.name),
                entry: e.clone(),
                dest: std::path::Path::new(folder)
                    .join(host_name(&e.name))
                    .to_string_lossy()
                    .into_owned(),
            })
            .collect()
    }
}
