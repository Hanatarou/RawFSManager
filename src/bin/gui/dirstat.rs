//! Sizes and counts of the folders on screen. They are worked out on a thread
//! with its own read-only handle, only for the folder being shown, cancelled
//! when it changes and kept until the volume is written or reopened.
use rawfscore::sync_util::unpoisoned;
use crate::appwin;
use rawfscore::app::{DirStat, OpenedVolume, join_path};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, MutexGuard};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

#[derive(Default)]
struct Cache {
    volume: String,
    /// The folders the running (or last) thread was asked for.
    asked: std::collections::HashSet<String>,
    done: HashMap<String, DirStat>,
    /// Walks that failed, per folder.
    failures: HashMap<String, u32>,
}

/// A folder whose walk failed this often is shown as partly counted and not
/// asked for again.
const MAX_WALKS: u32 = 3;

/// What this part of the program shares between its threads.
struct Global {
    cache: LazyLock<Mutex<Cache>>,
    /// A thread works only while its number is the current one.
    current: AtomicU64,
}

static GLOBAL: Global = Global {
    cache: LazyLock::new(|| Mutex::new(Cache::default())),
    current: AtomicU64::new(0),
};
fn cache() -> MutexGuard<'static, Cache> {
    unpoisoned(&GLOBAL.cache)
}

/// The result for a folder, when it is ready.
pub fn get(path: &str) -> Option<DirStat> {
    cache().done.get(path).copied()
}

/// (folders counted, folders asked) while a count is running.
pub fn progress() -> Option<(usize, usize)> {
    let c = cache();
    let done = c.asked.iter().filter(|d| c.done.contains_key(*d)).count();
    (done < c.asked.len()).then_some((done, c.asked.len()))
}

/// Changes every time the volume is about to change or be opened again.
pub fn generation() -> u64 {
    GLOBAL.current.load(Relaxed)
}

/// Stops the count and forgets every result.
pub fn invalidate() {
    GLOBAL.current.fetch_add(1, Relaxed);
    *cache() = Cache::default();
}

/// Starts counting what the shown folder still misses. Call without the
/// application state lock.
pub fn sync() {
    if appwin::is_busy() {
        return;
    }
    let shown: Option<(OpenedVolume, bool, Vec<String>)> = appwin::with_app(|app| {
        app.session.target.as_ref()?;
        let vol = app.session.opened.clone()?;
        let cwd = app.current_path();
        let dirs = app
            .view.entries
            .iter()
            .filter(|e| e.is_dir && !e.is_symlink)
            .map(|e| join_path(&cwd, &e.name))
            .collect();
        Some((vol, app.allow_dirty, dirs))
    });
    let Some((vol, allow_dirty, dirs)) = shown else {
        invalidate();
        return;
    };
    let key = format!("{}|{}", vol.path, vol.base);
    let (todo, number) = {
        let mut c = cache();
        if c.volume != key {
            *c = Cache {
                volume: key,
                ..Cache::default()
            };
        }
        let todo: Vec<String> = dirs
            .into_iter()
            .filter(|d| !c.done.contains_key(d))
            .collect();
        if todo.iter().all(|d| c.asked.contains(d)) {
            return;
        }
        c.asked = todo.iter().cloned().collect();
        (todo, GLOBAL.current.fetch_add(1, Relaxed) + 1)
    };
    appwin::status_refresh();
    let main = appwin::main_hwnd() as usize;
    let stop = move || GLOBAL.current.load(Relaxed) != number;
    let todo = std::sync::Arc::new(todo);
    let walked = todo.clone();
    let job = move || {
        let mut report = |path: &str, st: DirStat| {
            let mut c = cache();
            if GLOBAL.current.load(Relaxed) != number {
                return;
            }
            c.done.insert(path.to_string(), st);
            drop(c);
            unsafe { PostMessageW(main as _, appwin::WM_DIRSTAT, 0, 0) };
        };
        rawfscore::app::dir_stats(&vol, allow_dirty, &walked, &stop, &mut report).is_err()
    };
    // A volume that cannot be opened again just shows no counts
    // (or whose walk panics: the folders are then asked for again).
    if !crate::util::spawn_job(job, move |failed| {
        if failed.unwrap_or(true) && !stop() {
            let mut c = cache();
            if GLOBAL.current.load(Relaxed) != number {
                return;
            }
            c.asked.clear();
            // The first folder left without a count is the one it failed in.
            if let Some(path) = todo.iter().find(|d| !c.done.contains_key(*d)) {
                let n = c.failures.entry(path.clone()).or_insert(0);
                *n += 1;
                if *n >= MAX_WALKS {
                    c.done.insert(path.clone(), DirStat { partial: true, ..DirStat::default() });
                }
            }
            drop(c);
            unsafe { PostMessageW(main as _, appwin::WM_DIRSTAT, 0, 0) };
        }
    }) {
        cache().asked.clear();
    }
}
