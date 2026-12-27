//! Background tasks: what the window asks the worker to do to the open
//! volume (import, delete, rename, move, links, properties, ...) and how each
//! one runs, with progress, cancellation and the rollback of what it started.

use std::collections::HashSet;
use super::conflict::Following;
use std::ops::ControlFlow;
use super::*;

/// What the properties window changes in several entries at once:
/// only what the person touched (everything else stays as each entry has it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Touched {
    /// Mode bits to turn on.
    pub set: u16,
    /// Mode bits to turn off.
    pub clear: u16,
    /// New owner, when it was chosen.
    pub uid: Option<u32>,
    /// New group, when it was chosen.
    pub gid: Option<u32>,
    /// New immutable mark, when it was touched.
    pub immutable: Option<bool>,
    /// New append-only mark, when it was touched.
    pub append: Option<bool>,
    /// Extended attributes to set (`Some`) or remove (`None`) on every entry,
    /// in order. An entry that lacks an attribute to remove is left alone.
    pub attrs: Vec<(String, Option<Vec<u8>>)>,
}

/// A long operation on the open volume.
pub enum TaskOp {
    /// A file saved by the editor goes back over the original, wherever the
    /// window is now.
    SaveEdit {
        /// Folder of the volume that holds the file.
        folder: String,
        /// Name in that folder.
        name: String,
        /// The working copy.
        local: String,
    },
    /// One host file under a new name.
    Import {
        /// Host path.
        local: String,
        /// Name in the folder on screen.
        name: String,
    },
    /// Host files and folders, with everything below them.
    ImportMany(Vec<String>),
    /// The same, into a folder of the volume (a folder row the files were
    /// dropped on) instead of the folder on screen.
    ImportManyTo {
        /// Host paths.
        paths: Vec<String>,
        /// The folder of the volume that receives them.
        dest: String,
    },
    /// "Virtual files" (entries with a name, a size and a stream to read them
    /// from, here the pipe of another instance), read one piece at a time.
    ImportVirtual(Box<VirtualImport>),
    /// A new folder.
    Mkdir(String),
    /// A new, empty subvolume (btrfs) with this name in the folder on screen.
    Subvolume(String),
    /// A new filesystem dataset (ZFS) below the dataset at `parent`;
    /// `props` is `name=value` pairs separated by commas.
    DatasetNew {
        /// Folder of the parent dataset.
        parent: String,
        /// Name of the new dataset.
        name: String,
        /// `name=value` properties.
        props: String,
        /// The passphrase or key of a new encryption root (empty: none).
        /// It lives here only until the task has run.
        secret: String,
    },
    /// A snapshot of the dataset at `path` (and of those below it).
    DatasetSnapshot {
        /// Folder of the dataset.
        path: String,
        /// Name of the snapshot.
        name: String,
        /// Also the datasets below it.
        recursive: bool,
    },
    /// A clone of the snapshot folder `snapshot`, below the dataset at `parent`.
    DatasetClone {
        /// Folder of the snapshot.
        snapshot: String,
        /// Folder of the parent dataset.
        parent: String,
        /// Name of the clone.
        name: String,
    },
    /// Destroys the dataset or snapshot at `path`.
    DatasetDestroy {
        /// Folder of the dataset or snapshot.
        path: String,
        /// Everything below it too.
        recursive: bool,
    },
    /// The selected entry.
    Delete,
    /// Several entries of the folder on screen, by name, one after another;
    /// one that fails is logged and the rest go on, unless the volume itself
    /// is failing.
    DeleteMany(Vec<String>),
    /// Reads the selected file to the end and gives its SHA-256.
    Verify,
    /// `Verify` for several files of the folder on screen, by name (folders
    /// and links among them are left out).
    VerifyMany(Vec<String>),
    /// Compares the selected file, byte by byte, with a host file.
    Compare(String),
    /// Renames or moves the selected entry.
    Rename(String),
    /// Moves several entries of the folder on screen, by name, into a folder
    /// of the volume; it stops at the first one that fails.
    MoveMany {
        /// Names in the folder on screen.
        names: Vec<String>,
        /// The folder that receives them (absolute or relative).
        folder: String,
    },
    /// A symbolic link in the folder on screen.
    Symlink {
        /// What it points to.
        target: String,
        /// Its name.
        name: String,
    },
    /// Another name for the selected file.
    HardLink(String),
    /// A copy of the selected file that shares its data blocks (same volume).
    Reflink(String),
    /// Permissions (octal) and owner (`uid:gid`) of the selected entry.
    Permissions {
        /// Octal mode.
        mode: String,
        /// `uid:gid`.
        owner: String,
        /// The immutable and append-only marks to set together, when the
        /// window changed them.
        protect: Option<(bool, bool)>,
        /// Extended attributes to set (`Some`) or remove (`None`), in order.
        attrs: Vec<(String, Option<Vec<u8>>)>,
    },
    /// Mode, owner and marks of several entries of the folder on screen (by
    /// name): each gets only what was touched.
    PermissionsMany {
        /// Names in the folder on screen.
        names: Vec<String>,
        /// What changes.
        what: Touched,
    },
    /// The immutable and append-only marks of the selected entry.
    Protect {
        /// Immutable.
        immutable: bool,
        /// Append-only.
        append: bool,
    },
}

impl TaskOp {
    /// What the operation is, for the log (never its names).
    fn name(&self) -> &'static str {
        match self {
            TaskOp::SaveEdit { .. } => "save edited file",
            TaskOp::Import { .. } => "import file",
            TaskOp::ImportMany(_) | TaskOp::ImportManyTo { .. } => "import files",
            TaskOp::ImportVirtual(_) => "import virtual files",
            TaskOp::Mkdir(_) => "new folder",
            TaskOp::Subvolume(_) => "new subvolume",
            TaskOp::DatasetNew { .. } => "new dataset",
            TaskOp::DatasetSnapshot { .. } => "snapshot",
            TaskOp::DatasetClone { .. } => "clone",
            TaskOp::DatasetDestroy { .. } => "destroy dataset",
            TaskOp::Delete => "delete",
            TaskOp::DeleteMany(_) => "delete several entries",
            TaskOp::Verify => "verify",
            TaskOp::VerifyMany(_) => "verify several files",
            TaskOp::Compare(_) => "compare",
            TaskOp::Rename(_) => "rename",
            TaskOp::MoveMany { .. } => "move several entries",
            TaskOp::Symlink { .. } => "symbolic link",
            TaskOp::HardLink(_) => "hard link",
            TaskOp::Reflink(_) => "reflink copy",
            TaskOp::Permissions { .. } => "permissions",
            TaskOp::PermissionsMany { .. } => "permissions of several entries",
            TaskOp::Protect { .. } => "protection marks",
        }
    }
}

/// Runs the same call on whichever engine is open.
macro_rules! with_engine {
    ($target:expr, $fs:ident => $call:expr) => {
        match $target {
            Target::Ext4($fs) => $call,
            Target::Btrfs($fs) => $call,
            Target::Other($fs) => $call,
            // A volume that is only read cannot take the change.
            Target::Away(_) => Err(FsError::WriteRefused(
                "this volume is opened for reading only".into(),
            )),
        }
    };
}

/// A `TaskOp` with the engine it runs on.
pub struct Task {
    pub(super) target: Target,
    /// Taken by `run`.
    pub(super) op: Option<TaskOp>,
    pub(super) lang: Lang,
    pub(super) cwd: String,
    pub(super) entry: Option<Entry>,
    /// The entries of a batch operation (`DeleteMany`, `MoveMany`,
    /// `VerifyMany`).
    pub(super) batch: Vec<Entry>,
    /// What to do when a rename or move finds the name taken.
    pub(super) policy: Policy,
    pub(super) log: Vec<(LogKind, String)>,
    pub(super) status: String,
    pub(super) reload: bool,
    /// The folder listed again after a change: read here, not while the
    /// window waits for the state.
    pub(super) listed: Option<FsResult<Vec<Entry>>>,
    /// The working copy of an edit whose save failed (it goes back to pending).
    pub(super) edit_failed: Option<std::path::PathBuf>,
    /// The working copy of an edit that got into the volume.
    pub(super) edit_saved: Option<std::path::PathBuf>,
}

#[path = "app_import_virtual.rs"]
mod import_virtual;
pub use import_virtual::*;

/// What an import has done so far.
#[derive(Default)]
struct ImportTally {
    files: u64,
    dirs: u64,
    skipped: u64,
    failed: Option<String>,
    cancelled_by_user: bool,
    /// Folders already made, so each is made once.
    made: HashSet<String>,
}

/// A host file and its length, to be imported a piece at a time.
pub(super) fn open_sized(path: &std::path::Path) -> std::io::Result<(std::fs::File, u64)> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

/// Whether the walk of a host tree takes this entry: links and junctions are
/// not followed, and the depth is limited. The count and the import use it.
fn walked(meta: &std::fs::Metadata, depth: u32) -> bool {
    !meta.file_type().is_symlink() && depth <= MAX_DEPTH
}

/// Files and bytes below the host paths (links are not followed).
pub(super) fn host_size(paths: &[String], p: &Progress) -> (u64, u64) {
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut stack: Vec<(std::path::PathBuf, u32)> = paths.iter().map(|s| (s.into(), 0)).collect();
    while let Some((path, depth)) = stack.pop() {
        if p.cancelled() {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !walked(&meta, depth) {
            continue;
        }
        if meta.is_dir() {
            if let Ok(children) = std::fs::read_dir(&path) {
                stack.extend(children.flatten().map(|c| (c.path(), depth + 1)));
            }
        } else {
            files += 1;
            bytes += meta.len();
        }
    }
    (files, bytes)
}

impl Task {
    /// Sets who answers when a rename or move finds the name taken: the
    /// window's dialog, or a headless resolver. Without one a taken name is
    /// a refusal.
    pub fn set_resolver(&mut self, resolver: Box<dyn conflict::ConflictResolver>) {
        self.policy = Policy::asking(resolver);
    }

    fn say(&self, key: &str, args: &[&dyn std::fmt::Display]) -> String {
        fill(&self.lang, key, args)
    }

    /// The log line for a file that landed at `path` once its name conflict
    /// was settled: replaced, or kept both (`from` is what was imported).
    fn note_landed(&mut self, replaced: bool, kept_both: bool, from: &dyn std::fmt::Display, path: &str) {
        if replaced {
            self.note(LogKind::Ok, "ui.log_replaced", &[&path]);
        } else if kept_both {
            self.note(LogKind::Ok, "ui.log_kept_both", &[from, &path]);
        }
    }

    /// One rename or move under the conflict rules.
    fn move_one(&mut self, from: &str, to: &str, more: Following) -> FsResult<Moved> {
        let policy = &mut self.policy;
        with_engine!(&mut self.target, fs => conflict::move_entry(fs.as_mut(), from, to, policy, more))
    }

    /// Where an imported file goes as `to`: the same rules and dialog as a
    /// move when the name is taken.
    fn place_import(
        &mut self,
        size: u64,
        to: &str,
        more: Following,
    ) -> FsResult<conflict::Landing> {
        let source = Entry {
            name: conflict::split(to).1,
            inode: 0,
            is_dir: false,
            is_symlink: false,
            size,
            mode: 0o644,
            marks: 0,
            times: Default::default(),
        };
        let policy = &mut self.policy;
        with_engine!(&mut self.target, fs => conflict::place_import(fs.as_mut(), source, to, policy, more))
    }

    /// The status bar after a failure: what failed, and why.
    fn fail_status(&mut self, key: &str, why: &dyn std::fmt::Display) {
        self.status = fail_line(&self.lang, key, why);
    }

    fn note(&mut self, kind: LogKind, key: &str, args: &[&dyn std::fmt::Display]) {
        let line = self.say(key, args);
        if matches!(kind, LogKind::Err) {
            // Which kind of failure; its details name files, so they stay
            // in the window only.
            crate::applog::error(&format!("operation message {key}"));
        }
        self.log.push((kind, line));
    }

    /// Notes an operation that failed with `e`: the line for the window names
    /// the files; the diagnostic log gets only the kind of failure.
    fn note_error(&mut self, key: &str, args: &[&dyn std::fmt::Display], e: &FsError) {
        crate::applog::fs_error(key, e);
        let line = self.say(key, args);
        self.log.push((LogKind::Err, line));
    }

    /// A path the user typed: absolute, or relative to the folder on screen.
    fn typed_path(&self, typed: &str) -> String {
        let typed = typed.trim().replace('\\', "/");
        if typed.starts_with('/') {
            typed
        } else {
            join_path(&self.cwd, &typed)
        }
    }

    fn put(&mut self, path: &str, len: u64, data: &mut dyn std::io::Read) -> FsResult<()> {
        with_engine!(&mut self.target, fs => fs.write_from(path, len, data))
    }

    fn remove(&mut self, path: &str, is_dir: bool) -> FsResult<()> {
        with_engine!(&mut self.target, fs => fs.delete(path, is_dir))
    }

    fn mkdir(&mut self, path: &str) -> FsResult<()> {
        with_engine!(&mut self.target, fs => fs.make_dir(path))
    }

    /// Runs the operation on the calling thread.
    pub fn run(&mut self, p: &Progress) {
        let Some(op) = self.op.take() else {
            return;
        };
        let (what, began) = (op.name(), std::time::Instant::now());
        let id = crate::applog::next_op();
        crate::applog::info(&format!("operation #{id} {what} starts"));
        self.run_op(op, p);
        if self.reload {
            self.listed = Some(self.target.as_fs().list(&self.cwd));
        }
        let errors = self
            .log
            .iter()
            .filter(|(k, _)| matches!(k, LogKind::Err))
            .count();
        let line = format!(
            "operation #{id} {what} ended: {} files, {} bytes, {errors} error(s), cancelled {}, {} ms",
            p.files_done.load(Ordering::Relaxed),
            p.done.load(Ordering::Relaxed),
            p.cancelled(),
            began.elapsed().as_millis()
        );
        if errors > 0 {
            crate::applog::warn(&line);
        } else {
            crate::applog::info(&line);
        }
    }

    fn run_op(&mut self, op: TaskOp, p: &Progress) {
        match op {
            TaskOp::SaveEdit { folder, name, local } => self.save_edit(&folder, &name, &local, p),
            TaskOp::Import { local, name } => self.import_one(local.trim(), name.trim(), p),
            TaskOp::ImportMany(paths) => self.import_many(&paths, p),
            TaskOp::ImportManyTo { paths, dest } => self.import_many_to(&paths, &dest, p),
            TaskOp::ImportVirtual(v) => self.import_virtual(*v, p),
            TaskOp::Mkdir(name) => self.new_folder(name.trim(), p),
            TaskOp::Delete => self.delete(p),
            TaskOp::DeleteMany(_) => self.delete_many(p),
            TaskOp::Verify => self.verify(p),
            TaskOp::VerifyMany(_) => self.verify_many(p),
            TaskOp::MoveMany { folder, .. } => self.move_many(&folder, p),
            TaskOp::Compare(local) => self.compare(local.trim(), p),
            TaskOp::PermissionsMany { names, what } => self.permissions_many(&names, &what, p),
            other => self.change(other, p),
        }
    }

    /// Opens the host file to be written into the volume and sets the
    /// progress totals. `None`: the log and the status say why.
    fn host_file(&mut self, local: &str, p: &Progress) -> Option<(std::fs::File, u64)> {
        match open_sized(std::path::Path::new(local)) {
            Ok((file, size)) => {
                p.files_total.store(1, Ordering::Relaxed);
                p.total.store(size, Ordering::Relaxed);
                Some((file, size))
            }
            Err(e) => {
                crate::applog::io_error("ui.log_read", &e);
                let line = self.say("ui.log_read", &[&local, &e]);
                self.log.push((LogKind::Err, line));
                self.fail_status("status.import_error", &e);
                None
            }
        }
    }

    /// A host file that could not be written to `dest`.
    fn import_failed(&mut self, dest: &str, e: &FsError) {
        self.note_error("ui.log_write", &[&dest, e], e);
        self.fail_status("status.import_error", &e);
    }

    /// Puts the working copy of an edited file over the original (replaced
    /// as one change: an error leaves the original as it was).
    fn save_edit(&mut self, folder: &str, name: &str, local: &str, p: &Progress) {
        let dest = join_path(folder, name);
        p.set_current(&dest);
        let Some((mut file, size)) = self.host_file(local, p) else {
            self.edit_failed = Some(std::path::PathBuf::from(local));
            return;
        };
        match self.write_file(&dest, size, &mut file, p) {
            Ok(()) => {
                let line = self.say("ui.log_edit_saved", &[&dest, &size]);
                self.log.push((LogKind::Ok, line));
                self.status = format!("{} {name} ({size} B)", self.lang.tr("ui.edit_saved"));
                // The size on screen changes only when this folder is shown.
                self.reload = self.cwd == folder;
                self.edit_saved = Some(std::path::PathBuf::from(local));
            }
            Err(e) => {
                self.import_failed(&dest, &e);
                // The change is still only in the working copy.
                self.edit_failed = Some(std::path::PathBuf::from(local));
            }
        }
    }

    /// Asks where an imported file goes and notes what became of the name.
    pub(super) fn land(
        &mut self,
        from: &str,
        size: u64,
        to: &str,
        following: Following,
    ) -> FsResult<Landed> {
        Ok(match self.place_import(size, to, following)? {
            conflict::Landing::Write {
                path,
                replaced,
                kept_both,
            } => {
                self.note_landed(replaced, kept_both, &from, &path);
                Landed::Write(path)
            }
            conflict::Landing::Skipped => {
                self.note(LogKind::Info, "ui.log_skipped", &[&from]);
                Landed::Skipped
            }
            conflict::Landing::Cancelled => Landed::Cancelled,
        })
    }

    /// One imported file: asks where it goes, tells the source what was
    /// decided, writes it and logs it. The one way of every import.
    pub(super) fn bring_in(
        &mut self,
        incoming: Incoming<'_>,
        p: &Progress,
        decided: &mut dyn FnMut(bool) -> Result<(), String>,
    ) -> Brought {
        let Incoming { from, size, to, following, data } = incoming;
        let path = match self.land(from, size, to, following) {
            Ok(Landed::Write(path)) => match decided(true) {
                Ok(()) => path,
                Err(e) => return Brought::SourceFailed(e),
            },
            Ok(Landed::Skipped) => return decided(false).map_or_else(Brought::SourceFailed, |()| Brought::Skipped),
            Ok(Landed::Cancelled) => return Brought::Cancelled,
            Err(e) => return Brought::NotPlaced(e),
        };
        match self.write_file(&path, size, data, p) {
            Ok(()) => {
                self.note(LogKind::Ok, self.wrote_key(), &[&path, &size]);
                Brought::Written
            }
            Err(e) => Brought::NotWritten(path, e),
        }
    }

    /// Writes one file, with its share of the progress bar.
    pub(super) fn write_file(
        &mut self,
        dest: &str,
        size: u64,
        data: &mut dyn std::io::Read,
        p: &Progress,
    ) -> FsResult<()> {
        p.begin_write(dest, size);
        let written = self.put(dest, size, data);
        match written {
            Ok(()) => p.end_write(),
            Err(_) => p.drop_write(),
        }
        written
    }

    /// Runs `one` for every item of a batch until it says to stop or the user
    /// cancels (noted in the status line).
    fn for_batch<T>(
        &mut self,
        batch: &[T],
        p: &Progress,
        mut one: impl FnMut(&mut Self, usize, &T) -> ControlFlow<()>,
    ) {
        for (k, item) in batch.iter().enumerate() {
            if p.cancelled() {
                self.status = self.lang.tr("ui.cancelled");
                break;
            }
            if one(self, k, item).is_break() {
                break;
            }
            p.files_done.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn import_one(&mut self, local: &str, name: &str, p: &Progress) {
        let dest = join_path(&self.cwd, name);
        p.set_current(&dest);
        let Some((mut file, size)) = self.host_file(local, p) else {
            return;
        };
        match self.bring_in(Incoming { from: local, size, to: &dest, following: Following::Last, data: &mut file }, p, &mut |_| Ok(())) {
            Brought::Written => {
                self.status = format!("{} {name} ({size} B)", self.lang.tr("status.imported"),);
                self.reload = true;
            }
            Brought::Skipped | Brought::SourceFailed(_) => {}
            Brought::Cancelled => self.status = self.lang.tr("ui.cancelled"),
            Brought::NotPlaced(e) => self.import_failed(&dest, &e),
            Brought::NotWritten(path, e) => self.import_failed(&path, &e),
        }
    }

    /// Stops at the first write error, so a volume that is failing is not
    /// written any further.
    fn import_many(&mut self, paths: &[String], p: &Progress) {
        let here = self.cwd.clone();
        self.import_many_to(paths, &here, p);
    }

    /// `import_many` into the folder `parent` of the volume.
    fn import_many_to(&mut self, paths: &[String], parent: &str, p: &Progress) {
        let (total_files, total_bytes) = host_size(paths, p);
        p.files_total.store(total_files, Ordering::Relaxed);
        p.total.store(total_bytes, Ordering::Relaxed);
        let mut tally = ImportTally::default();
        let mut stack: Vec<(std::path::PathBuf, String, u32)> = paths
            .iter()
            .rev()
            .map(|s| (std::path::PathBuf::from(s), parent.to_string(), 0))
            .collect();
        while let Some((local, parent, depth)) = stack.pop() {
            if p.cancelled() {
                break;
            }
            if !self.import_entry(&local, &parent, depth, p, &mut stack, &mut tally) {
                break;
            }
        }
        self.reload = true;
        self.status = self.import_summary(tally, p.cancelled());
    }

    /// The status line after an import (and the log line of a failure).
    fn import_summary(&mut self, tally: ImportTally, cancelled: bool) -> String {
        let ImportTally {
            files,
            dirs,
            skipped,
            failed,
            cancelled_by_user,
            ..
        } = tally;
        if let Some(e) = failed {
            self.note(LogKind::Err, "ui.log_write_fail", &[&e]);
            return format!("{}: {e}", self.lang.tr("status.import_error"));
        }
        let mut t = format!(
            "{} {files} {} · {dirs} {}",
            self.lang.tr("status.imported"),
            self.lang.tr("ui.files_word"),
            self.lang.tr("ui.folders_word"),
        );
        if skipped > 0 {
            t.push_str(&format!(" · {skipped} {}", self.lang.tr("ui.skipped_word")));
        }
        if cancelled || cancelled_by_user {
            t = format!("{}: {t}", self.lang.tr("ui.cancelled"));
        }
        t
    }

    /// One entry of an import: a folder is made (its children are put on
    /// `stack`), a file is written. `false` ends the import (a failure or the
    /// user's cancel, noted in `tally`).
    fn import_entry(
        &mut self,
        local: &std::path::Path,
        parent: &str,
        depth: u32,
        p: &Progress,
        stack: &mut Vec<(std::path::PathBuf, String, u32)>,
        tally: &mut ImportTally,
    ) -> bool {
        let name = local.file_name().and_then(|n| n.to_str());
        let meta = std::fs::symlink_metadata(local);
        let (Some(name), Ok(meta)) = (name, meta) else {
            tally.skipped += 1;
            self.note(LogKind::Err, "ui.log_skipped", &[&local.display()]);
            return true;
        };
        if !walked(&meta, depth) {
            tally.skipped += 1;
            return true;
        }
        let dest = join_path(parent, name);
        if meta.is_dir() {
            if !self.ensure_folder(&dest, p, tally) {
                return false;
            }
            match std::fs::read_dir(local) {
                Ok(children) => {
                    for child in children.flatten() {
                        stack.push((child.path(), dest.clone(), depth + 1));
                    }
                }
                Err(e) => {
                    tally.skipped += 1;
                    self.note(LogKind::Err, "ui.log_read", &[&local.display(), &e]);
                }
            }
            return true;
        }
        p.set_current(&dest);
        let (mut file, size) = match open_sized(local) {
            Ok(f) => f,
            Err(e) => {
                tally.skipped += 1;
                self.note(LogKind::Err, "ui.log_read", &[&local.display(), &e]);
                return true;
            }
        };
        let from = local.display().to_string();
        match self.bring_in(Incoming { from: &from, size, to: &dest, following: Following::when(!stack.is_empty()), data: &mut file }, p, &mut |_| Ok(())) {
            Brought::Written => tally.files += 1,
            Brought::Skipped => tally.skipped += 1,
            Brought::SourceFailed(_) => {}
            Brought::Cancelled => {
                tally.cancelled_by_user = true;
                return false;
            }
            Brought::NotPlaced(e) => {
                tally.failed = Some(format!("{dest}: {e}"));
                return false;
            }
            Brought::NotWritten(path, e) => {
                tally.failed = Some(format!("{path}: {e}"));
                return false;
            }
        }
        true
    }

    fn new_folder(&mut self, name: &str, p: &Progress) {
        let path = join_path(&self.cwd, name);
        p.set_current(&path);
        match self.mkdir(&path) {
            Ok(()) => {
                self.note(LogKind::Ok, "ui.log_mkdir_ok", &[&path]);
                self.status = format!("{} {name}", self.lang.tr("status.folder_created"));
                self.reload = true;
            }
            Err(e) => {
                self.note_error("ui.log_mkdir", &[&path, &e], &e);
                self.fail_status("status.mkdir_error", &e);
            }
        }
    }

    /// A rename or move for `change`: None when it was skipped or cancelled
    /// (the status says so), else how it went.
    fn rename_for_change(&mut self, path: &str, to: &str, here: &str) -> Option<FsResult<()>> {
        match self.move_one(path, to, Following::Last) {
            Ok(Moved::Skipped) => {
                self.note(LogKind::Info, "ui.log_skipped", &[&here]);
                self.status = self.lang.tr("ui.cancelled");
                None
            }
            Ok(Moved::Cancelled) => {
                self.status = self.lang.tr("ui.cancelled");
                None
            }
            Ok(Moved::Replaced) => {
                self.note(LogKind::Ok, "ui.log_replaced", &[&to]);
                Some(Ok(()))
            }
            Ok(Moved::KeptBoth(name)) => {
                self.note(LogKind::Ok, "ui.log_kept_both", &[&here, &name]);
                Some(Ok(()))
            }
            Ok(_) => Some(Ok(())),
            Err(e) => Some(Err(e)),
        }
    }

    /// Mode, owner, marks and attributes of one entry, all given: the same
    /// change as the properties window makes on several, with everything
    /// touched.
    fn apply_permissions(
        &mut self,
        path: &str,
        mode: u16,
        (uid, gid): (u32, u32),
        protect: Option<(bool, bool)>,
        attrs: &[(String, Option<Vec<u8>>)],
    ) -> FsResult<()> {
        let what = Touched {
            set: mode,
            clear: 0o7777 & !mode,
            uid: Some(uid),
            gid: Some(gid),
            immutable: protect.map(|m| m.0),
            append: protect.map(|m| m.1),
            attrs: attrs.to_vec(),
        };
        self.apply_touched(path, &what)
    }

    /// A change that worked is logged (`key` names `what`) and the folder
    /// is read again. Gives `made` back.
    fn changed_if_ok(&mut self, made: FsResult<()>, key: &str, what: &str) -> FsResult<()> {
        if made.is_ok() {
            self.note(LogKind::Ok, key, &[&what]);
            self.reload = true;
        }
        made
    }

    /// The operations on ZFS datasets.
    fn dataset_change(&mut self, op: TaskOp, p: &Progress) -> FsResult<()> {
        match op {
            TaskOp::DatasetNew {
                parent,
                name,
                props,
                secret,
            } => {
                let made = match parse_props(&props) {
                    Ok(list) if secret.is_empty() => {
                        dataset_op(&mut self.target, |fs| fs.create_dataset(&parent, name.trim(), &list))
                    }
                    Ok(list) => dataset_op(&mut self.target, |fs| {
                        fs.create_encrypted_dataset(&parent, name.trim(), &list, &secret)
                    }),
                    Err(e) => Err(e),
                };
                // The typed secret does not stay in memory longer than this.
                wipe_string(secret);
                self.changed_if_ok(made, "zfs_create.log_new", &name)
            }
            TaskOp::DatasetSnapshot {
                path,
                name,
                recursive,
            } => {
                p.set_current(&path);
                let made = dataset_op(&mut self.target, |fs| fs.snapshot_dataset(&path, name.trim(), recursive));
                self.changed_if_ok(made, "zfs_create.log_snapshot", &name)
            }
            TaskOp::DatasetClone {
                snapshot,
                parent,
                name,
            } => {
                p.set_current(&snapshot);
                let made = dataset_op(&mut self.target, |fs| fs.clone_snapshot(&snapshot, &parent, name.trim(), &[]));
                self.changed_if_ok(made, "zfs_create.log_clone", &name)
            }
            TaskOp::DatasetDestroy { path, recursive } => {
                p.set_current(&path);
                // A snapshot goes the deferred way (`zfs destroy -d`): one
                // with holds or clones is marked and goes with the last of
                // them; any other is destroyed at once.
                let mut gone = true;
                let done = dataset_op(&mut self.target, |fs| {
                    let snap = fs
                        .dataset_info(&path)
                        .is_some_and(|i| i.kind == crate::fs_engine::DatasetKind::Snapshot);
                    if snap && !recursive {
                        gone = fs.destroy_snapshot_deferred(&path)?;
                        Ok(())
                    } else {
                        fs.destroy_dataset(&path, recursive)
                    }
                });
                if done.is_ok() {
                    let key = if gone { "zfs_create.log_destroy" } else { "zfs_create.log_destroy_deferred" };
                    self.note(LogKind::Ok, key, &[&path]);
                    self.reload = true;
                }
                done
            }
            _ => Err(FsError::Unsupported("not a dataset operation".into())),
        }
    }

    /// The metadata operations: one engine call each.
    fn change(&mut self, op: TaskOp, p: &Progress) {
        let selected = self.entry.as_ref().map(|e| join_path(&self.cwd, &e.name));
        let here = selected.clone().unwrap_or_else(|| self.cwd.clone());
        p.set_current(&here);
        let path = selected.unwrap_or_default();
        // `None`: the operation reported itself (or asked nothing of this kind)
        let done = match op {
            op @ (TaskOp::Rename(_)
            | TaskOp::Symlink { .. }
            | TaskOp::HardLink(_)
            | TaskOp::Reflink(_)) => self.change_names(op, &path, &here),
            op @ (TaskOp::Permissions { .. } | TaskOp::Protect { .. }) => {
                self.change_metadata(op, &path)
            }
            TaskOp::Subvolume(name) => Some(self.make_subvolume(&name, p)),
            op @ (TaskOp::DatasetNew { .. }
            | TaskOp::DatasetSnapshot { .. }
            | TaskOp::DatasetClone { .. }
            | TaskOp::DatasetDestroy { .. }) => Some(self.dataset_change(op, p)),
            TaskOp::SaveEdit { .. }
            | TaskOp::Import { .. }
            | TaskOp::ImportMany(_)
            | TaskOp::ImportManyTo { .. }
            | TaskOp::ImportVirtual(_)
            | TaskOp::Mkdir(_)
            | TaskOp::Delete
            | TaskOp::DeleteMany(_)
            | TaskOp::Verify
            | TaskOp::VerifyMany(_)
            | TaskOp::Compare(_)
            | TaskOp::MoveMany { .. }
            | TaskOp::PermissionsMany { .. } => {
                crate::applog::error("a task that changes nothing of the open entry was sent as one that does");
                None
            }
        };
        let Some(done) = done else { return };
        match done {
            Ok(()) => {
                self.note(LogKind::Ok, "ui.log_changed", &[&here]);
                self.status = self.say("ui.log_changed", &[&here]);
                self.reload = true;
            }
            Err(e) => {
                self.note_error("ui.log_change", &[&here, &e], &e);
                self.status = self.say("ui.log_change", &[&here, &e]);
            }
        }
    }

    /// Renames and new names for an entry. `None`: already reported.
    fn change_names(&mut self, op: TaskOp, path: &str, here: &str) -> Option<FsResult<()>> {
        if let TaskOp::Rename(to) = &op {
            let to = self.typed_path(to);
            // an existing folder receives the entry
            let to = conflict::inside_if_folder(self.target.as_fs(), path, &to);
            return self.rename_for_change(path, &to, here);
        }
        Some(match op {
            TaskOp::Symlink { target, name } => {
                let link = self.typed_path(&name);
                with_engine!(&mut self.target, fs => fs.symlink(&link, &target))
            }
            TaskOp::HardLink(name) => {
                let link = self.typed_path(&name);
                with_engine!(&mut self.target, fs => fs.hard_link(path, &link))
            }
            TaskOp::Reflink(name) => {
                let copy = self.typed_path(&name);
                match &mut self.target {
                    Target::Other(fs) => fs.reflink(path, &copy),
                    _ => Err(FsError::WriteRefused(
                        "this volume cannot share blocks between files".into(),
                    )),
                }
            }
            _ => return None,
        })
    }

    /// Permissions, protection marks and attributes. `None`: already reported.
    fn change_metadata(&mut self, op: TaskOp, path: &str) -> Option<FsResult<()>> {
        Some(match op {
            TaskOp::Permissions {
                mode,
                owner,
                protect,
                attrs,
            } => {
                let mode = crate::perm::parse_octal(&mode);
                let ids = owner
                    .trim()
                    .split_once(':')
                    .and_then(|(u, g)| Some((u.trim().parse().ok()?, g.trim().parse().ok()?)));
                let (Some(mode), Some((uid, gid))) = (mode, ids) else {
                    self.status = self.lang.tr("ui.bad_mode");
                    return None;
                };
                self.apply_permissions(path, mode, (uid, gid), protect, &attrs)
            }
            TaskOp::Protect { immutable, append } => {
                with_engine!(&mut self.target, fs => fs.set_protection(path, immutable, append))
            }
            _ => return None,
        })
    }

    fn make_subvolume(&mut self, name: &str, p: &Progress) -> FsResult<()> {
        let at = self.typed_path(name);
        p.set_current(&at);
        let made = match &mut self.target {
            Target::Btrfs(fs) => fs.make_subvolume(&at),
            _ => Err(FsError::Unsupported("only btrfs volumes have subvolumes".into())),
        };
        self.changed_if_ok(made, "ui.log_subvolume_ok", &at)
    }

    /// What the properties dialog touched, applied to one entry. A marked
    /// entry is freed first and gets its final marks last (and its old ones
    /// back if something fails).
    fn apply_touched(&mut self, path: &str, what: &Touched) -> FsResult<()> {
        with_engine!(&mut self.target, fs => (|| -> FsResult<()> {
            let before = fs.protection(path)?;
            let want = (
                what.immutable.unwrap_or(before.0),
                what.append.unwrap_or(before.1),
            );
            let marks_change = want != before;
            let freeing = marks_change && (before.0 || before.1);
            if freeing {
                fs.set_protection(path, false, false)?;
            }
            let changed = (|| -> FsResult<()> {
                let (old_mode, old_uid, old_gid) = fs.ownership(path)?;
                let (uid, gid) = (what.uid.unwrap_or(old_uid), what.gid.unwrap_or(old_gid));
                let caps = fs.property_caps();
                if caps.owner && (old_uid, old_gid) != (uid, gid) {
                    fs.set_owner(path, uid, gid)?;
                }
                let old = old_mode & 0o7777;
                let mode = (old | what.set) & !what.clear & 0o7777;
                if caps.modes && mode != old {
                    fs.set_permissions(path, mode)?;
                }
                for (name, value) in &what.attrs {
                    match fs.set_attribute(path, name.trim(), value.as_deref()) {
                        // Removing what an entry does not have changes nothing.
                        Err(FsError::NotFound(_)) if value.is_none() => {}
                        other => other?,
                    }
                }
                // The final marks come last, inside the rollback below.
                if marks_change && (want.0 || want.1) {
                    fs.set_protection(path, want.0, want.1)?;
                }
                Ok(())
            })();
            match changed {
                Ok(()) => Ok(()),
                Err(e) => {
                    if freeing && let Err(back) = fs.set_protection(path, before.0, before.1) {
                        // A volume that fails twice is failing: the batch stops, and the person is told.
                        return Err(FsError::Io(std::io::Error::other(format!(
                            "{e}; the marks of the entry could not be put back: {back}"
                        ))));
                    }
                    Err(e)
                }
            }
        })())
    }

    /// Mode, owner and marks of several entries, each one changed by itself:
    /// a failure of one does not stop the others. A marked entry is freed
    /// first and marked again last, as in a single change.
    fn permissions_many(&mut self, names: &[String], what: &Touched, p: &Progress) {
        p.files_total.store(names.len() as u64, Ordering::Relaxed);
        let (mut done, mut failed) = (0usize, 0usize);
        self.for_batch(names, p, |task, _, name| {
            let path = join_path(&task.cwd, name);
            p.set_current(&path);
            let result = task.apply_touched(&path, what);
            match result {
                Ok(()) => done += 1,
                Err(e) => {
                    failed += 1;
                    task.note_error("ui.log_change", &[&path, &e], &e);
                    // A volume that is failing is not written any further.
                    if volume_failed(&e) {
                        task.status = task.say("ui.log_change", &[&path, &e]);
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        });
        if done > 0 {
            self.reload = true;
        }
        if self.status.is_empty() {
            let key = if failed == 0 {
                "ui.changed_many"
            } else {
                "ui.changed_some"
            };
            self.status = self.say(key, &[&done, &(done + failed)]);
            if failed == 0 {
                self.note(LogKind::Ok, key, &[&done, &(done + failed)]);
            }
        }
    }

    /// Byte by byte against a file of this computer.
    fn compare(&mut self, local: &str, p: &Progress) {
        let Some(e) = self.entry.clone() else { return };
        let path = join_path(&self.cwd, &e.name);
        p.set_current(&path);
        p.files_total.store(1, Ordering::Relaxed);
        p.total.store(e.size, Ordering::Relaxed);
        let (mut file, size) = match open_sized(std::path::Path::new(local)) {
            Ok(f) => f,
            Err(err) => {
                self.note(LogKind::Err, "ui.log_read", &[&local, &err]);
                self.status = self.say("ui.log_read", &[&local, &err]);
                return;
            }
        };
        let mut ours = vec![0u8; IO_BUF];
        let mut theirs = vec![0u8; IO_BUF];
        let mut at = 0u64;
        // None: equal; Some(offset): first difference
        let outcome: FsResult<Option<u64>> = loop {
            if p.cancelled() {
                self.status = self.lang.tr("ui.cancelled");
                return;
            }
            let n = match self.target.as_fs().read_file(&path, at, &mut ours) {
                Ok(0) => break Ok((size != at).then_some(at)),
                Ok(n) => n,
                Err(err) => break Err(err),
            };
            let got = match read_up_to(&mut file, &mut theirs[..n]) {
                Ok(got) => got,
                Err(err) => {
                    self.note(LogKind::Err, "ui.log_read", &[&local, &err]);
                    self.status = self.say("ui.log_read", &[&local, &err]);
                    return;
                }
            };
            if let Some(i) = (0..got).find(|&i| ours[i] != theirs[i]) {
                break Ok(Some(at + i as u64));
            }
            if got < n {
                break Ok(Some(at + got as u64));
            }
            at += n as u64;
            // A damaged volume may answer past the size of the entry.
            if at > e.size {
                break Ok(Some(e.size));
            }
            p.done.fetch_add(n as u64, Ordering::Relaxed);
        };
        match outcome {
            Ok(None) => {
                self.note(LogKind::Ok, "ui.log_same", &[&path, &local]);
                self.status = self.say("ui.log_same", &[&path, &local]);
            }
            Ok(Some(offset)) => {
                self.note(LogKind::Err, "ui.log_differ", &[&path, &local, &offset]);
                self.status = self.say("ui.log_differ", &[&path, &local, &offset]);
            }
            Err(err) => {
                self.note_error("ui.log_verify", &[&path, &err], &err);
                self.status = self.lang.tr("status.verify_fail");
            }
        }
    }

    /// One engine call (btrfs does it in a single transaction), so there is
    /// no partial progress and no cancelling.
    fn delete(&mut self, p: &Progress) {
        let Some(e) = self.entry.clone() else { return };
        let path = join_path(&self.cwd, &e.name);
        p.set_current(&path);
        let done = self.remove(&path, e.is_dir);
        match done {
            Ok(()) => {
                self.note(LogKind::Ok, "ui.log_deleted", &[&path]);
                self.status = format!("{} {}", self.lang.tr("status.deleted"), e.name);
                self.reload = true;
            }
            Err(err) => {
                self.note_error("ui.log_delete", &[&path, &err], &err);
                self.fail_status("status.delete_error", &err);
            }
        }
    }

    /// Deletes every entry of the batch, one after another, each in its own
    /// engine call. An error about one entry (not empty, refused, unsupported)
    /// is logged and the others go on; an error of the volume itself (I/O,
    /// corruption, dirty) stops the rest, so a volume that is failing is not
    /// written any further. What was deleted stays deleted.
    fn delete_many(&mut self, p: &Progress) {
        let batch = std::mem::take(&mut self.batch);
        let total = batch.len();
        p.files_total.store(total as u64, Ordering::Relaxed);
        let mut done = 0usize;
        let mut failed: Option<String> = None;
        self.for_batch(&batch, p, |task, _, e| {
            let path = join_path(&task.cwd, &e.name);
            p.set_current(&path);
            let result = task.remove(&path, e.is_dir);
            match result {
                Ok(()) => {
                    done += 1;
                    task.note(LogKind::Ok, "ui.log_deleted", &[&path]);
                }
                Err(err) => {
                    task.note_error("ui.log_delete", &[&path, &err], &err);
                    failed.get_or_insert_with(|| err.to_string());
                    if volume_failed(&err) {
                        task.fail_status("status.delete_error", &err);
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        });
        if let (Some(err), true) = (&failed, self.status.is_empty()) {
            self.status = format!(
                "{} {done}/{total}: {err}",
                self.lang.tr("status.delete_error")
            );
        }
        if done > 0 {
            self.reload = true;
            if self.status.is_empty() {
                self.status = if total == 1 {
                    format!("{} {}", self.lang.tr("status.deleted"), batch[0].name)
                } else {
                    format!("{} {done}/{total}", self.lang.tr("status.deleted"))
                };
            }
        } else if self.status.is_empty() {
            self.status = format!("{} 0/{total}", self.lang.tr("status.deleted"));
        }
    }

    /// Reads the file to the end and compares the length with its size.
    fn verify(&mut self, p: &Progress) {
        let Some(e) = self.entry.clone() else { return };
        p.files_total.store(1, Ordering::Relaxed);
        p.total.store(e.size, Ordering::Relaxed);
        match self.verify_entry(&e, p) {
            None => self.status = self.lang.tr("ui.cancelled"),
            Some(ok) => {
                p.files_done.fetch_add(1, Ordering::Relaxed);
                self.status = self.lang.tr(if ok {
                    "status.verify_ok"
                } else {
                    "status.verify_fail"
                });
            }
        }
    }

    /// `verify` for every file of the batch; a failure does not stop the
    /// others, each one has its line in the log.
    fn verify_many(&mut self, p: &Progress) {
        let batch = std::mem::take(&mut self.batch);
        p.files_total.store(batch.len() as u64, Ordering::Relaxed);
        p.total
            .store(batch.iter().fold(0, |a, e| a.saturating_add(e.size)), Ordering::Relaxed);
        let mut failed = 0usize;
        for e in &batch {
            match self.verify_entry(e, p) {
                None => {
                    self.status = self.lang.tr("ui.cancelled");
                    return;
                }
                Some(ok) => {
                    if !ok {
                        failed += 1;
                    }
                    p.files_done.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let total = batch.len();
        self.status = if failed == 0 {
            self.say("status.verify_many_ok", &[&total])
        } else {
            self.say("status.verify_many_fail", &[&failed, &total])
        };
    }

    /// Reads one file of the folder on screen to the end, logs its SHA-256
    /// or the failure; `None` when cancelled.
    fn verify_entry(&mut self, e: &Entry, p: &Progress) -> Option<bool> {
        let path = join_path(&self.cwd, &e.name);
        p.set_current(&path);
        use sha2::Digest;
        let mut hash = sha2::Sha256::new();
        let mut buf = vec![0u8; IO_BUF];
        let mut read = 0u64;
        let failed = loop {
            if p.cancelled() {
                return None;
            }
            match self.target.as_fs().read_file(&path, read, &mut buf) {
                Ok(0) => break None,
                Ok(n) => {
                    hash.update(&buf[..n]);
                    read += n as u64;
                    p.done.fetch_add(n as u64, Ordering::Relaxed);
                    // Longer than its size says: a damaged volume could keep
                    // answering for ever.
                    if read > e.size {
                        break None;
                    }
                }
                Err(err) => break Some(err),
            }
        };
        let ok = failed.is_none() && read == e.size;
        match failed {
            Some(err) => self.note_error("ui.log_verify", &[&path, &err], &err),
            None if ok => {
                self.note(LogKind::Ok, "ui.log_verify_ok", &[&path, &read]);
                let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
                self.log.push((LogKind::Ok, format!("SHA-256: {digest}")));
            }
            None => self.note(LogKind::Err, "ui.log_verify_size", &[&path, &read, &e.size]),
        }
        Some(ok)
    }

    /// Moves every entry of the batch into `folder`, one after another. An
    /// error about one entry is logged and the others go on; an error of the
    /// volume itself stops the rest. What moved stays moved.
    fn move_many(&mut self, folder: &str, p: &Progress) {
        let batch = std::mem::take(&mut self.batch);
        let folder = self.typed_path(folder);
        let folder = folder.trim_end_matches('/');
        let folder = if folder.is_empty() { "/" } else { folder };
        p.files_total.store(batch.len() as u64, Ordering::Relaxed);
        let (mut done, mut skipped) = (0usize, 0usize);
        let mut failed: Option<String> = None;
        self.for_batch(&batch, p, |task, k, e| {
            let from = join_path(&task.cwd, &e.name);
            let to = join_path(folder, &e.name);
            p.set_current(&from);
            let more = k + 1 < batch.len();
            match task.move_one(&from, &to, Following::when(more)) {
                Ok(Moved::Cancelled) => {
                    task.status = task.lang.tr("ui.cancelled");
                    return ControlFlow::Break(());
                }
                Ok(Moved::Skipped) => {
                    skipped += 1;
                    task.note(LogKind::Info, "ui.log_skipped", &[&from]);
                }
                Ok(Moved::Nothing) => {}
                Ok(moved) => {
                    done += 1;
                    match moved {
                        Moved::Replaced => {
                            task.note(LogKind::Ok, "ui.log_replaced", &[&to]);
                        }
                        Moved::KeptBoth(name) => task.note(
                            LogKind::Ok,
                            "ui.log_kept_both",
                            &[&from, &name],
                        ),
                        _ => task.note(LogKind::Ok, "ui.log_changed", &[&from]),
                    }
                }
                Err(err) => {
                    task.note_error("ui.log_change", &[&from, &err], &err);
                    let text = task.say("ui.log_change", &[&from, &err]);
                    failed.get_or_insert_with(|| text.clone());
                    if volume_failed(&err) {
                        task.status = text;
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        });
        let touched = done > 0 || skipped > 0;
        self.reload |= touched;
        if self.status.is_empty() {
            // with nothing to move, "moved 0 of n" still answers the request
            self.status = match failed.filter(|_| !touched) {
                Some(msg) => msg,
                None => self.say("status.moved_many", &[&done, &batch.len()]),
            };
        }
    }
}

/// What became of one imported file.
pub(super) enum Brought {
    Written,
    Skipped,
    Cancelled,
    /// The source could not be told what was decided.
    SourceFailed(String),
    /// No place could be decided for it.
    NotPlaced(FsError),
    /// Writing it under the name given failed.
    NotWritten(String, FsError),
}

/// Where an imported file went.
pub(super) enum Landed {
    /// To be written under this name.
    Write(String),
    Skipped,
    Cancelled,
}

/// Reads until `buf` is full or the file ends; how many bytes came.
fn read_up_to(file: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read(&mut buf[got..])? {
            0 => break,
            m => got += m,
        }
    }
    Ok(got)
}

/// Runs a dataset command on a volume that has datasets.
fn dataset_op(
    target: &mut Target,
    f: impl FnOnce(&mut dyn Engine) -> Result<(), FsError>,
) -> Result<(), FsError> {
    match target {
        Target::Other(fs) => f(fs.as_mut()),
        _ => Err(FsError::WriteRefused(
            "this volume has no datasets".into(),
        )),
    }
}

/// `name=value` pairs separated by commas (the properties of a new dataset).
pub fn parse_props(text: &str) -> Result<Vec<(String, String)>, FsError> {
    let mut out = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((n, v)) = part.split_once('=') else {
            return Err(FsError::WriteRefused(format!(
                "zfs: '{part}' is not a name=value property"
            )));
        };
        out.push((n.trim().to_string(), v.trim().to_string()));
    }
    Ok(out)
}

impl Task {
    /// A task over `target` with nothing selected, decided or said yet.
    pub(crate) fn new(target: Target, lang: Lang, cwd: String, op: Option<TaskOp>) -> Task {
        Task {
            target,
            op,
            lang,
            cwd,
            entry: None,
            batch: Vec::new(),
            policy: Policy::none(),
            log: Vec::new(),
            status: String::new(),
            reload: false,
            listed: None,
            edit_failed: None,
            edit_saved: None,
        }
    }

    /// The log message for one file written, which says what the engine did.
    fn wrote_key(&self) -> &'static str {
        match self.target {
            Target::Btrfs(_) => "ui.log_wrote_btrfs",
            Target::Ext4(_) => "ui.log_wrote_ext4",
            _ => "ui.log_wrote_other",
        }
    }
}

/// What the Explorer mount asks of the writer: one change each, logged for
/// the window like the ones the user makes there.
impl Task {
    /// Creates or replaces the file `path` with the bytes of the host file
    /// `local`.
    pub fn mount_put(&mut self, path: &str, local: &std::path::Path) -> FsResult<()> {
        let (mut file, size) = match open_sized(local) {
            Ok(f) => f,
            Err(e) => {
                self.note(LogKind::Err, "ui.log_write", &[&path, &e]);
                return Err(e.into());
            }
        };
        let done = self.put(path, size, &mut file);
        let wrote = self.wrote_key();
        self.mounted(done, (wrote, &[&path, &size]), ("ui.log_write", &path))
    }

    /// Creates the folder `path`.
    pub fn mount_mkdir(&mut self, path: &str) -> FsResult<()> {
        let done = self.mkdir(path);
        self.mounted(done, ("ui.log_mkdir_ok", &[&path]), ("ui.log_mkdir", &path))
    }

    /// Deletes the file or the empty folder `path`: a folder that still holds
    /// something (a link the mount does not show, say) is refused, never
    /// emptied behind the user's back.
    pub fn mount_delete(&mut self, path: &str) -> FsResult<()> {
        let done = self.remove(path, false);
        self.mounted(done, ("ui.log_deleted", &[&path]), ("ui.log_delete", &path))
    }

    /// Renames or moves `from` to `to`; the volume refuses when `to` exists.
    pub fn mount_rename(&mut self, from: &str, to: &str) -> FsResult<()> {
        let done = with_engine!(&mut self.target, fs => fs.rename(from, to));
        let moved = format!("{from} -> {to}");
        self.mounted(done, ("ui.log_changed", &[&moved]), ("ui.log_change", &from))
    }

    /// Logs how a change asked for by the mount ended.
    fn mounted(
        &mut self,
        done: FsResult<()>,
        ok: (&str, &[&dyn std::fmt::Display]),
        failed: (&str, &dyn std::fmt::Display),
    ) -> FsResult<()> {
        match &done {
            Ok(()) => {
                self.note(LogKind::Ok, ok.0, ok.1);
                self.reload = true;
            }
            Err(e) => self.note(LogKind::Err, failed.0, &[failed.1, e]),
        }
        done
    }
}
/// What is arriving in an import: where it is from, its size, where it should
/// land, whether more follows and its bytes.
pub(super) struct Incoming<'a> {
    pub from: &'a str,
    pub size: u64,
    pub to: &'a str,
    pub following: Following,
    pub data: &'a mut dyn std::io::Read,
}

