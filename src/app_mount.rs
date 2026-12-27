//! What the Explorer mount (the experimental "open in Explorer") takes from
//! the open volume: listings with names that are safe and stable on Windows,
//! and reads, on handles of its own so that the window is never held.

use super::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// One entry of a folder as the mount shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// The name on Windows (safe, and different from its siblings' ignoring case).
    pub name: String,
    /// Path in the volume: what the placeholder remembers about the entry.
    pub src: String,
    /// Whether the entry is a folder.
    pub is_dir: bool,
    /// Bytes of a file (0 for a folder).
    pub size: u64,
    /// The dates the volume keeps for it.
    pub times: crate::fs_core::Times,
}

/// Readers kept for the next request. More run at once when the platform asks
/// for several files together; the extra ones are closed afterwards.
const KEEP_READERS: usize = 4;

/// One change of the volume, run by the writer of the Explorer view.
pub type WriteJob = Box<dyn FnOnce(&mut Task) -> FsResult<()> + Send>;

/// One turn of the writer: the change, who waits for the answer, and the
/// state the two sides settle who was first with.
struct Turn {
    job: WriteJob,
    done: std::sync::mpsc::Sender<FsResult<()>>,
    /// `QUEUED`, then `STARTED` by the writer or `GIVEN_UP` by the caller,
    /// whichever comes first.
    state: Arc<AtomicU8>,
}

/// What the writer tells about a change that made lines for the log.
pub type LogSink = Box<dyn Fn(Vec<(LogKind, String)>) + Send>;

/// The writer of an Explorer view: the engine of the volume, handed over by
/// the window, and a thread of its own that makes the changes one after the
/// other. The window never writes to the volume while the view is shown, so
/// there is one writer. Dropping it ends the thread, closes the engine and
/// only then lets go of the locks that came with it.
pub struct MountWriter {
    tx: Mutex<Option<std::sync::mpsc::Sender<Turn>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// What `volume_lock::detach` kept for this volume (0: nothing yet).
    locks: u64,
}

impl MountWriter {
    /// Starts the writer on `target` (writable). The locks of the volume come
    /// with [`MountSource::keep_locks`]. When no thread can be started the
    /// target comes back.
    pub fn new(target: Target, lang: Lang, sink: LogSink) -> Result<Self, Box<Target>> {
        // no lock has this number, until `keep_locks` takes them
        let locks = 0;
        let (tx, rx) = std::sync::mpsc::channel::<Turn>();
        // the target goes to the thread only once there is one
        let (give, take) = std::sync::mpsc::channel::<Target>();
        let thread = std::thread::Builder::new().name("rawfs-mount-writer".into()).spawn(move || {
            let mut target = take.recv().ok();
            while let Ok(turn) = rx.recv() {
                let Turn { job, done, state } = turn;
                let out = if state.compare_exchange(QUEUED, STARTED, Ordering::Relaxed, Ordering::Relaxed).is_err() {
                    Err(FsError::WriteRefused("the request was given up before its turn".into()))
                } else if let Some(t) = target.take() {
                    let mut task = Task::new(t, lang.clone(), String::new(), None);
                    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut task)));
                    let lines = std::mem::take(&mut task.log);
                    // What the change said is told even when it stopped half way.
                    if !lines.is_empty() {
                        sink(lines);
                    }
                    match ran {
                        Ok(r) => {
                            target = Some(task.target);
                            r
                        }
                        // An engine that stopped half way is not used again.
                        Err(_) => Err(FsError::WriteRefused("an internal error stopped the change".into())),
                    }
                } else {
                    Err(FsError::WriteRefused("the volume is no longer usable for writing".into()))
                };
                // Nobody listens when the caller stopped waiting; it was told
                // that the change may still be made.
                let _ = done.send(out);
            }
        });
        let Ok(thread) = thread else {
            return Err(Box::new(target));
        };
        if let Err(unsent) = give.send(target) {
            return Err(Box::new(unsent.0));
        }
        Ok(MountWriter { tx: Mutex::new(Some(tx)), thread: Mutex::new(Some(thread)), locks })
    }

    /// Runs `job` on the engine and answers what it answered; gives up after
    /// `wait`, and then a job that has not started never runs.
    fn run(&self, job: WriteJob, wait: std::time::Duration) -> FsResult<()> {
        let refuse = |why: &str| Err(FsError::WriteRefused(why.into()));
        let (done, answer) = std::sync::mpsc::channel();
        let state = Arc::new(AtomicU8::new(QUEUED));
        let sent = unpoisoned(&self.tx).as_ref().map(|tx| tx.send(Turn { job, done, state: Arc::clone(&state) }));
        if !matches!(sent, Some(Ok(()))) {
            return refuse("the writer of the view is gone");
        }
        let got = answer.recv_timeout(wait).map_err(|e| {
            if matches!(e, std::sync::mpsc::RecvTimeoutError::Timeout) {
                if state.compare_exchange(QUEUED, GIVEN_UP, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                    "the volume did not answer in time"
                } else {
                    "the volume is slow to answer: the change may still be made"
                }
            } else {
                "the writer of the view is gone"
            }
        });
        match got {
            Ok(r) => r,
            Err(why) => refuse(why),
        }
    }
}

const QUEUED: u8 = 0;
const STARTED: u8 = 1;
const GIVEN_UP: u8 = 2;

/// The longest wait for one file, however large (seconds).
const PUT_WAIT_MAX: u64 = 12 * 3600;

/// How long creating a folder may take before the volume counts as not answering.
const MKDIR_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

impl Drop for MountWriter {
    fn drop(&mut self) {
        // The thread ends when its channel closes; it takes the engine (and
        // the handles on the device) with it.
        unpoisoned(&self.tx).take();
        let locks = self.locks;
        let thread = unpoisoned(&self.thread).take();
        let Some(thread) = thread else {
            crate::volume_lock::release_detached(locks);
            return;
        };
        // The locks go only after the engine stopped writing. A write that
        // hangs on a dead device is waited for apart, not by the caller.
        let began = std::time::Instant::now();
        while !thread.is_finished() && began.elapsed() < WRITER_END_WAIT {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let end = move || {
            let _ = thread.join();
            crate::volume_lock::release_detached(locks);
        };
        if began.elapsed() < WRITER_END_WAIT {
            end();
        } else {
            // without a thread to wait in, the locks stay until the program ends
            if let Err(e) = std::thread::Builder::new().name("rawfs-writer-end".into()).spawn(end) {
                crate::applog::warn(&format!("the volume of the view stays locked: {e}"));
            }
        }
    }
}

/// Longest wait for the writer to end before it is left to finish apart.
const WRITER_END_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// A second way into the open volume, usable from any thread: reads on
/// readers of its own, changes (when the view writes) through the writer
/// the window handed over.
pub struct MountSource {
    vol: OpenedVolume,
    allow_dirty: bool,
    idle: Mutex<Vec<Target>>,
    /// Counts the changes made: a reader opened before the last one is not kept.
    changes: AtomicU64,
    writer: Option<MountWriter>,
}

impl MountSource {
    /// Wraps the volume the window had open; `writer` is given when the
    /// view writes.
    pub fn new(vol: OpenedVolume, allow_dirty: bool, writer: Option<MountWriter>) -> Self {
        MountSource { vol, allow_dirty, idle: Mutex::new(Vec::new()), changes: Default::default(), writer }
    }

    /// Takes the locks the window holds for the volume, to let them go only
    /// after the writer ends. The elevated helper may be asked, so the window
    /// calls this without holding its state.
    pub fn keep_locks(&mut self) {
        if let Some(writer) = &mut self.writer {
            writer.locks = crate::volume_lock::detach();
        }
    }

    /// Whether changes made in the mount reach the volume.
    pub fn writable(&self) -> bool {
        self.writer.is_some()
    }

    /// What names the volume among the instances of the program.
    pub fn key(&self) -> VolumeKey {
        (self.vol.path.clone(), self.vol.base)
    }

    fn change(&self, wait: std::time::Duration, job: WriteJob) -> FsResult<()> {
        let Some(writer) = &self.writer else {
            return Err(FsError::WriteRefused("the volume is shown read-only".into()));
        };
        if crate::volume_lock::lock_lost() || crate::volume_lock::lock_lost_detached(writer.locks) {
            return Err(FsError::WriteRefused("the lock on the volume was lost; open it again".into()));
        }
        let done = writer.run(job, wait);
        // What the readers kept may predate the change; one in use now is
        // dropped when it comes back.
        {
            let mut v = unpoisoned(&self.idle);
            self.changes.fetch_add(1, Ordering::Relaxed);
            v.clear();
        }
        done
    }

    /// Creates or replaces the file `path` with the host file `local`.
    pub fn put(&self, path: &str, local: std::path::PathBuf) -> FsResult<()> {
        let path = path.to_string();
        // A ceiling for a volume that stopped answering, far past what writing
        // the file takes (ten minutes, and a second per MiB).
        let size = std::fs::metadata(&local).map_or(0, |m| m.len());
        let wait = std::time::Duration::from_secs((600 + (size >> 20)).min(PUT_WAIT_MAX));
        self.change(wait, Box::new(move |t| t.mount_put(&path, &local)))
    }

    /// Creates the folder `path`.
    pub fn make_dir(&self, path: &str) -> FsResult<()> {
        let path = path.to_string();
        self.change(MKDIR_WAIT, Box::new(move |t| t.mount_mkdir(&path)))
    }

    /// Deletes the file or empty folder `path`; gives up after `wait`.
    pub fn delete(&self, path: &str, wait: std::time::Duration) -> FsResult<()> {
        let path = path.to_string();
        self.change(wait, Box::new(move |t| t.mount_delete(&path)))
    }

    /// Renames or moves `from` to `to`; gives up after `wait`.
    pub fn rename(&self, from: &str, to: &str, wait: std::time::Duration) -> FsResult<()> {
        let (from, to) = (from.to_string(), to.to_string());
        self.change(wait, Box::new(move |t| t.mount_rename(&from, &to)))
    }

    /// Checks that the volume can be opened for reading again and keeps that
    /// reader for the first request.
    pub fn check(&self) -> FsResult<()> {
        self.with(|_| Ok(()))
    }

    fn with<T>(&self, f: impl FnOnce(&dyn FileSystem) -> FsResult<T>) -> FsResult<T> {
        let seen = self.changes.load(Ordering::Relaxed);
        let kept = unpoisoned(&self.idle).pop();
        let target = match kept {
            Some(t) => t,
            None => open_reader(&self.vol, self.allow_dirty)?,
        };
        let out = f(target.as_fs());
        // A reader whose device failed is opened anew next time.
        if !matches!(out, Err(FsError::Io(_))) {
            let mut v = unpoisoned(&self.idle);
            if self.changes.load(Ordering::Relaxed) == seen && v.len() < KEEP_READERS {
                v.push(target);
            }
        }
        out
    }

    /// The file system of the volume (`ext4`, `ntfs`...), empty if unknown.
    pub fn kind(&self) -> String {
        self.with(|fs| Ok(fs.info().kind)).unwrap_or_default()
    }

    /// The label of the volume, for the folder name.
    pub fn label(&self) -> String {
        self.with(|fs| Ok(fs.info().label)).unwrap_or_default()
    }

    /// The content of the folder `path`: symbolic links are left out (the
    /// mount shows what can be read), names are made safe for Windows and
    /// unique, and the order does not depend on the volume's, so listing the
    /// folder twice gives the same names.
    pub fn list(&self, path: &str) -> FsResult<Vec<MountEntry>> {
        self.with(|fs| {
            let mut entries: Vec<Entry> = fs
                .list(path)?
                .into_iter()
                .filter(|e| e.name != "." && e.name != ".." && !e.is_symlink)
                .collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            let mut taken = HashSet::new();
            Ok(entries
                .into_iter()
                .filter_map(|e| {
                    unique_name(&mut taken, "", &e.name).map(|name| MountEntry {
                        name,
                        src: join_path(path, &e.name),
                        is_dir: e.is_dir,
                        size: if e.is_dir { 0 } else { e.size },
                        times: e.times,
                    })
                })
                .collect())
        })
    }

    /// Reads from the file `path` at `offset` until `buf` is full or the file
    /// ends; returns the bytes read.
    pub fn read(&self, path: &str, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
        self.with(|fs| {
            let mut done = 0;
            while done < buf.len() {
                let n = fs.read_file(path, offset + done as u64, &mut buf[done..])?;
                if n == 0 {
                    break;
                }
                done += n;
            }
            Ok(done)
        })
    }
}

/// What names a volume among the instances of the program: its path and the
/// offset of the volume in it.
pub type VolumeKey = (String, u64);

impl App {
    /// Hands the open volume over to an Explorer view: what the view needs,
    /// detached from the application state. A writing view (`write`) needs the
    /// window in write mode (nothing is handed over otherwise); it takes the
    /// engine itself ([`MountSource::keep_locks`] takes the locks), and the window never
    /// writes to that volume again until the view stops. Without `write` the
    /// view only reads, whatever the mode of the window. `sink` receives the
    /// log lines of the changes. The window is left without a volume; call
    /// this only when no operation is running.
    pub fn hand_over(&mut self, access: Access, sink: LogSink) -> Option<MountSource> {
        let write = access == Access::Write;
        if self.is_away() || (write && !self.can_write()) {
            return None;
        }
        let vol = self.session.opened.clone()?;
        let allow_dirty = self.allow_dirty;
        let writer = if write {
            let target = self.session.target.take()?;
            let lang = self.ui.lang.clone();
            match MountWriter::new(target, lang, sink) {
                Ok(writer) => Some(writer),
                Err(target) => {
                    // the window keeps its volume
                    self.session.target = Some(*target);
                    return None;
                }
            }
        } else {
            None
        };
        Some(MountSource::new(vol, allow_dirty, writer))
    }

    /// A reader of the open volume that only reads (the label for the name of
    /// the folder).
    pub fn reader_source(&self) -> Option<MountSource> {
        Some(MountSource::new(self.session.opened.clone()?, self.allow_dirty, None))
    }

    /// What names the open volume among the instances of the program: its
    /// path and the offset of the volume in it.
    pub fn mount_key(&self) -> Option<VolumeKey> {
        let o = self.session.opened.as_ref()?;
        Some((o.path.clone(), o.base))
    }
}
