//! The search of the open volume: what the search box, the results card and
//! the thread that walks the volume share. A search runs on its own
//! read-only handle (like the folder sizes), hands its hits over as it finds
//! them and stops when told to; its number says whether a thread is still
//! the current one.
use rawfscore::sync_util::unpoisoned;
use crate::appwin;
use rawfscore::app::{Hit, SearchEnd, search_volume};
use rawfscore::search::{Matcher, Query};
use crate::theme::{self, Pal};
use core::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::HDC;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

/// The tabs of the bottom panel.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Log,
    Search,
}

#[derive(Default)]
pub struct State {
    /// The tab that is shown.
    pub tab: Tab,
    /// The search is on the regular-expression setting.
    pub regex: bool,
    /// The search is on the contents setting.
    pub content: bool,
    /// The results card is shown (until the box is cleared).
    pub active: bool,
    pub running: bool,
    /// Shared with the card that paints them: no copy per repaint.
    pub hits: std::sync::Arc<Vec<Hit>>,
    pub done: u64,
    pub total: u64,
    pub started: Option<Instant>,
    /// How long the last search took, once it is over.
    pub took: Option<Duration>,
    pub end: SearchEnd,
    /// Why the term could not be used (a bad regular expression).
    pub error: Option<String>,
    /// The hit last clicked.
    pub chosen: Option<usize>,
    /// The search these results are of.
    number: u64,
}

/// What this part of the program shares between its threads.
struct Global {
    state: LazyLock<Mutex<State>>,
    /// A thread works only while its number is the current one.
    current: AtomicU64,
}

static GLOBAL: Global = Global {
    state: LazyLock::new(|| Mutex::new(State::default())),
    current: AtomicU64::new(0),
};
/// Runs `f` on the state.
pub fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut unpoisoned(&GLOBAL.state))
}

/// True while the results card is shown.
pub fn active() -> bool {
    with(|s| s.active)
}

/// Starts a search for `term` over the whole open volume; the results card
/// opens at once. Call on the window thread, without the application lock.
pub fn start(term: &str) {
    let term = term.trim();
    if term.is_empty() {
        clear();
        return;
    }
    let (regex, content) = with(|s| (s.regex, s.content));
    // The panel opens on the results, even when the log was hidden.
    appwin::with_app(|app| app.ui.show_log = true);
    let query = Query { term: term.to_string(), regex, content };
    let number = GLOBAL.current.fetch_add(1, Relaxed) + 1;
    with(|s| {
        *s = State { regex, content, tab: Tab::Search, active: true, number, ..State::default() };
    });
    let matcher = match Matcher::new(&query) {
        Ok(m) => m,
        Err(e) => {
            with(|s| s.error = Some(e));
            appwin::refresh_views();
            return;
        }
    };
    let Some((vol, allow_dirty)) = appwin::with_app(|app| app.session.opened.clone().map(|v| (v, app.allow_dirty))) else {
        with(|s| s.active = false);
        return;
    };
    with(|s| {
        s.running = true;
        s.started = Some(Instant::now());
    });
    appwin::refresh_views();
    let main = appwin::main_hwnd() as usize;
    let stop = move || GLOBAL.current.load(Relaxed) != number;
    let job = move || {
        let notify = || unsafe { PostMessageW(main as _, appwin::WM_SEARCH, 0, 0) };
        let last = std::cell::Cell::new(Instant::now());
        // The hits are handed over in batches: the card shares the list while
        // it paints, and each push under it would copy the whole list.
        let found = RefCell::new(Vec::new());
        let flush = || {
            last.set(Instant::now());
            // Looked at under the lock: a new search may replace the state. A
            // cancelled one keeps everything it found.
            with(|s| {
                if s.number == number && !found.borrow().is_empty() {
                    std::sync::Arc::make_mut(&mut s.hits).append(&mut found.borrow_mut());
                }
            });
        };
        let due = || last.get().elapsed() >= Duration::from_millis(120);
        let mut hit = |h: Hit| {
            found.borrow_mut().push(h);
            if due() {
                flush();
                notify();
            }
        };
        let mut progress = |done: u64, total: u64| {
            if stop() {
                return;
            }
            with(|s| {
                if !stop() {
                    s.done = done;
                    s.total = total;
                }
            });
            // The window is told a few times a second, not at every folder.
            if due() {
                flush();
                notify();
            }
        };
        let end = search_volume(&vol, allow_dirty, "/", &matcher, &stop, &mut hit, &mut progress)
            .map_err(|e| e.to_string());
        flush();
        notify();
        end
    };
    // A panic in the walk must not leave the card "running" for ever.
    if !crate::util::spawn_job(job, move |result| {
        let result = result.unwrap_or_else(|| {
            rawfscore::applog::error("search: the walk of the volume panicked");
            Err("internal error".to_string())
        });
        with(|s| {
            if stop() {
                return;
            }
            s.running = false;
            s.took = s.started.map(|t| t.elapsed());
            match result {
                Ok(end) => s.end = end,
                Err(e) => s.error = Some(e),
            }
        });
        // SAFETY: a message to our own main window.
        unsafe { PostMessageW(main as _, appwin::WM_SEARCH, 0, 0) };
    }) {
        with(|s| {
            s.running = false;
            s.took = s.started.map(|t| t.elapsed());
            s.error = Some("the search thread could not be started".into());
        });
        appwin::refresh_views();
    }
}

/// Stops the thread and keeps what was found.
pub fn cancel() {
    GLOBAL.current.fetch_add(1, Relaxed);
    with(|s| {
        if s.running {
            s.running = false;
            s.took = s.started.map(|t| t.elapsed());
        }
    });
    appwin::refresh_views();
}

/// Stops the thread and drops the results: the card closes.
pub fn clear() {
    GLOBAL.current.fetch_add(1, Relaxed);
    let was = with(|s| {
        let (regex, content, tab, was) = (s.regex, s.content, s.tab, s.active);
        *s = State { regex, content, tab, ..State::default() };
        was
    });
    if was {
        // Asked, not done here: this can be called with the application
        // locked, and the layout needs it.
        // SAFETY: posting a message to the main window.
        unsafe { PostMessageW(appwin::main_hwnd(), appwin::WM_SEARCH_LAYOUT, 0, 0) };
    }
}

/// The tab shown in the bottom panel.
pub fn tab() -> Tab {
    with(|s| s.tab)
}

/// Shows `tab` in the bottom panel.
pub fn set_tab(tab: Tab) {
    if with(|s| std::mem::replace(&mut s.tab, tab)) != tab {
        appwin::refresh_views();
    }
}

thread_local! {
    /// Where the tabs were drawn last (the two cards draw the same ones).
    static TABS: RefCell<Vec<(RECT, Tab)>> = const { RefCell::new(Vec::new()) };
}

/// Draws the tabs at the left of the head of a card and records where they
/// are; returns the right edge of the last one.
/// `labels` are the names of the Log and Search tabs: the caller gets them
/// (this must not ask the application for them, which may be locked).
pub fn draw_tabs(dc: HDC, pal: &Pal, card: &RECT, head_b: i32, labels: [&str; 2]) -> i32 {
    let f = theme::shared();
    let current = tab();
    let mut x = card.left + theme::s(8);
    let mut rects = Vec::new();
    for (t, label) in [(Tab::Log, labels[0]), (Tab::Search, labels[1])] {
        let wd = theme::measure(dc, label, f.semi, None).0 + theme::s(24);
        let r = RECT { left: x, top: card.top, right: x + wd, bottom: head_b };
        let on = t == current;
        theme::text(dc, label, &r, f.semi, if on { pal.ink } else { pal.dim }, 1);
        if on {
            let line = RECT { left: r.left + theme::s(6), top: head_b - theme::s(3), right: r.right - theme::s(6), bottom: head_b - theme::s(1) };
            theme::Gfx::new(dc).round(&line, theme::s(1), Some(pal.accent), None);
        }
        rects.push((r, t));
        x = r.right + theme::s(2);
    }
    TABS.with(|t| *t.borrow_mut() = rects);
    x
}

/// The tab drawn at (x, y) of a card, if any.
pub fn tab_at(x: i32, y: i32) -> Option<Tab> {
    TABS.with(|t| t.borrow().iter().find(|(r, _)| crate::util::inside(r, x, y)).map(|(_, tab)| *tab))
}
