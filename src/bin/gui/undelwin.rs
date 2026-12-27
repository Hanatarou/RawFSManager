//! Recover deleted files: starts the search (own thread, program progress
//! card), then shows what was found in a list window (filter, sort, multiple
//! selection) and copies the chosen entries into a host folder. The volume
//! is only read.
use crate::running::{self, Op};
use rawfscore::sync_util::unpoisoned;
use crate::theme::{Gfx, Pal};
use crate::util::{EN_SETFOCUS, EN_KILLFOCUS, EN_CHANGE, EM_SETCUEBANNER};
use crate::appwin;
use crate::draw::{self, Shape};
use crate::msgbox;
use crate::progress::{self, Kind};
use crate::shell;
use crate::theme;
use crate::util::{inside, w, xy};
use core::cell::RefCell;
use core::ptr::null_mut;
use rawfscore::app::{
    run_undelete_extract, run_undelete_scan, undel_time, UndelCandidate, UndelKind, UndelOrigin, UndelPhase,
    UndelScan, UndelState, UndelTexts,
};
use rawfscore::fs_core::human_bytes;
use rawfscore::undel_core::{NOTE_DATA_UNCHECKED, NOTE_LEAF_ONLY};
use rawfscore::fs_ext4::undel::{
    NOTE_CIPHERTEXT, NOTE_CONFLICT, NOTE_INCOMPLETE, NOTE_REMNANTS, NOTE_SIZE_ESTIMATED, NOTE_UNVERIFIED,
};
use rawfscore::undel_nat::{
    NOTE_AS_OF_COPY, NOTE_COMPRESSED, NOTE_FORK_MISSING, NOTE_FROM_JOURNAL, NOTE_NAME_SLACK, NOTE_REUSE_UNKNOWN,
    NOTE_RSRC_NOT_COPIED, NOTE_RSRC_ONLY, NOTE_SCATTERED, NOTE_SHARED_LIVE, NOTE_VERSIONS,
};
use rawfscore::undel_xf::{NOTE_KIND_GUESS, NOTE_NAME_GUESS, NOTE_OLD_COPY, NOTE_REALTIME, NOTE_SHARED};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_NEXT,
    VK_PRIOR, VK_RETURN, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "RawFSManagerUndelete";

/// The search or the copy of the recovery is over (`wparam` 0: the search,
/// 1: the copy). Handled by the main window, which ends the progress card.
pub const WM_UNDEL_READY: u32 = WM_APP + 72;

const ID_FILTER: i32 = 301;

/// What the recovery window and its threads pass to each other.
struct Shared {
    /// The search result waiting for the window thread.
    ready: Mutex<Option<(UndelScan, UndelTexts)>>,
    /// How the last copy went: the shape of the message and its text.
    summary: Mutex<Option<(Shape, String)>>,
    /// The list window (0 = none) and whether it is waiting for a copy.
    list: AtomicUsize,
    /// Numbers each sort, so that only the answer to the latest one is used.
    sort_generation: AtomicU64,
    /// The finished sort on its way to the window: its number and the rows.
    sorted: Mutex<Option<(u64, Vec<usize>)>>,
}

static SHARED: Shared = Shared {
    ready: Mutex::new(None),
    summary: Mutex::new(None),
    list: AtomicUsize::new(0),
    sort_generation: AtomicU64::new(0),
    sorted: Mutex::new(None),
};

/// The texts of the engine's phases and of the copy, from the language.
fn texts() -> UndelTexts {
    UndelTexts {
        unknown_folder: appwin::tr("recover.unknown_folder"),
        partial_suffix: appwin::tr("recover.partial_suffix"),
        phases: vec![
            (UndelPhase::Journal, appwin::tr("recover.phase_journal")),
            (UndelPhase::Tables, appwin::tr("recover.phase_tables")),
            (UndelPhase::Live, appwin::tr("recover.phase_live")),
            (UndelPhase::Names, appwin::tr("recover.phase_names")),
            (UndelPhase::Judging, appwin::tr("recover.phase_judging")),
            (UndelPhase::Snapshots, appwin::tr("und_apfs_hfs_ufs.phase_snapshots")),
            (UndelPhase::Older, appwin::tr("und_apfs_hfs_ufs.phase_older")),
            (UndelPhase::Slack, appwin::tr("und_apfs_hfs_ufs.phase_slack")),
        ],
    }
}

fn say(key: &str, args: &[&dyn std::fmt::Display]) -> String {
    appwin::with_app(|app| app.say(key, args))
}

/// The command: searches the open volume for deleted files.
pub fn start() {
    if appwin::busy() {
        appwin::explain_wait();
        return;
    }
    let Some(plan) = appwin::with_app(|app| app.undelete_plan()) else {
        msgbox::info(Shape::Info, &appwin::tr("recover.unsupported"));
        return;
    };
    let texts = texts();
    let shared = progress::begin(Kind::Recover);
    let job = move || (run_undelete_scan(&plan, &shared, &texts), texts);
    if !crate::util::spawn_job(job, move |ran| {
        if let Some((result, texts)) = ran {
            appwin::with_app(|app| app.finish_undelete_scan(&result));
            if let Ok(scan) = result {
                *unpoisoned(&SHARED.ready) = Some((scan, texts));
            }
        } else {
            let err = rawfscore::fs_core::FsError::Unsupported(appwin::tr("ui.err_internal"));
            appwin::with_app(|app| app.finish_undelete_scan(&Err(err)));
        }
        // SAFETY: posting to our own main window.
        unsafe {
            PostMessageW(appwin::main_hwnd(), WM_UNDEL_READY, 0, 0);
        }
    }) {
        progress::end();
        msgbox::info(Shape::Warn, &appwin::tr("ui.err_internal"));
    }
    appwin::refresh_views();
}

/// Called by the main window when `WM_UNDEL_READY` arrives (the progress card
/// is already closed).
pub fn on_done(kind: usize) {
    if kind == 0 {
        open_list();
    } else {
        finished();
    }
}

fn open_list() {
    let Some((scan, texts)) = unpoisoned(&SHARED.ready).take() else {
        return;
    };
    if scan.scan.cancelled {
        return;
    }
    if scan.scan.candidates.is_empty() {
        msgbox::info(Shape::Info, &appwin::tr("recover.none_found"));
        return;
    }
    show_list(scan, texts);
}

/// The copy is over: gives the list back and tells how it went.
fn finished() {
    running::set(Op::Recover, false);
    let list = SHARED.list.load(Relaxed) as HWND;
    // SAFETY: our own window, checked with IsWindow.
    unsafe {
        if !list.is_null() && IsWindow(list) != 0 {
            EnableWindow(list, 1);
            SetForegroundWindow(list);
        }
    }
    if let Some((shape, text)) = unpoisoned(&SHARED.summary).take() {
        msgbox::info(shape, &text);
    }
}

/// Words of the window, taken once from the language.
struct Tx {
    title: String,
    cols: [String; 6],
    state: [String; 3],
    filter: String,
    btn_recover: String,
    btn_all_ok: String,
    btn_clear: String,
    btn_close: String,
    count: String,
    selected: String,
    pick_folder: String,
    need_select: String,
    busy: String,
    origin: [String; 8],
    notes: Vec<(u32, String)>,
    conf: String,
    blocks: String,
    unknown_time: String,
    folder_word: String,
    tips: [String; 3],
}

/// `{0}`, `{1}` of a text replaced by `args`.
fn sub(t: &str, args: &[String]) -> String {
    let shown: Vec<&dyn std::fmt::Display> = args.iter().map(|a| a as &dyn std::fmt::Display).collect();
    rawfscore::lang::fill_text(t, &shown)
}

impl Tx {
    fn load() -> Tx {
        let t = |k: &str| appwin::tr(&format!("recover.{k}"));
        let n = |k: &str| appwin::tr(&format!("und_apfs_hfs_ufs.{k}"));
        let x = |k: &str| appwin::tr(&format!("und_xfs_f2fs.{k}"));
        Tx {
            title: t("title"),
            cols: [t("col_name"), t("col_folder"), t("col_size"), t("col_deleted"), t("col_owner"), t("col_state")],
            state: [t("state_ok"), t("state_partial"), t("state_meta")],
            filter: t("filter"),
            btn_recover: t("btn_recover"),
            btn_all_ok: t("btn_all_ok"),
            btn_clear: t("btn_clear"),
            btn_close: t("btn_close"),
            count: t("count"),
            selected: t("selected"),
            pick_folder: t("pick_folder"),
            need_select: t("need_select"),
            busy: t("busy"),
            origin: [
                t("origin_table"),
                t("origin_journal"),
                t("origin_fc"),
                t("origin_snapshot"),
                t("origin_oldtree"),
                t("origin_log"),
                t("origin_free"),
                t("origin_catalog"),
            ],
            notes: vec![
                (NOTE_SIZE_ESTIMATED, t("note_size")),
                (NOTE_REMNANTS, t("note_remnants")),
                (NOTE_UNVERIFIED, t("note_unverified")),
                (NOTE_INCOMPLETE, t("note_incomplete")),
                (NOTE_CIPHERTEXT, t("note_cipher")),
                (NOTE_CONFLICT, t("note_conflict")),
                (NOTE_SHARED_LIVE, n("note_shared_live")),
                (NOTE_AS_OF_COPY, n("note_as_of_copy")),
                (NOTE_SCATTERED, n("note_scattered")),
                (NOTE_FORK_MISSING, n("note_fork_missing")),
                (NOTE_COMPRESSED, n("note_compressed")),
                (NOTE_NAME_SLACK, n("note_name_slack")),
                (NOTE_FROM_JOURNAL, n("note_from_journal")),
                (NOTE_REUSE_UNKNOWN, n("note_reuse_unknown")),
                (NOTE_RSRC_ONLY, n("note_rsrc_only")),
                (NOTE_RSRC_NOT_COPIED, n("note_rsrc_not_copied")),
                (NOTE_VERSIONS, n("note_versions")),
                (NOTE_DATA_UNCHECKED, appwin::tr("und_btrfs_zfs.note_unchecked")),
                (NOTE_LEAF_ONLY, appwin::tr("und_btrfs_zfs.note_leaf")),
                (NOTE_SHARED, x("note_shared")),
                (NOTE_REALTIME, x("note_realtime")),
                (NOTE_OLD_COPY, x("note_old_copy")),
                (NOTE_NAME_GUESS, x("note_name_guess")),
                (NOTE_KIND_GUESS, x("note_kind_guess")),
            ],
            conf: t("conf"),
            blocks: t("blocks"),
            unknown_time: t("unknown_time"),
            folder_word: t("folder_word"),
            tips: [t("tip_ok"), t("tip_partial"), t("tip_meta")],
        }
    }
}

/// Column widths in percent of the list.
const COLS: [i32; 6] = [22, 22, 10, 14, 10, 22];

/// The timer that filters after the last keystroke.
const FILTER_TIMER: usize = 7;
/// A sort finished on its own thread.
const WM_SORTED: u32 = WM_APP + 73;
/// Rows from which filtering and sorting leave the window thread.
const SORT_APART: usize = 20_000;

/// What the list is filtered and ordered by.
struct Order {
    needle: String,
    col: usize,
    desc: bool,
}

/// The candidates that match, in the order asked for.
fn ordered(scan: &UndelScan, lname: &[String], ldir: &[String], by: &Order) -> Vec<usize> {
    let list = &scan.scan.candidates;
    let needle = by.needle.as_str();
    let mut rows: Vec<usize> = (0..list.len())
        .filter(|&i| needle.is_empty() || lname[i].contains(needle) || ldir[i].contains(needle))
        .collect();
    rows.sort_by(|&a, &b| {
        let (x, y) = (&list[a], &list[b]);
        let o = match by.col {
            0 => lname[a].cmp(&lname[b]),
            1 => ldir[a].cmp(&ldir[b]),
            2 => x.size.cmp(&y.size),
            3 => x.dtime.cmp(&y.dtime),
            4 => (x.uid, x.gid).cmp(&(y.uid, y.gid)),
            _ => x.state.cmp(&y.state).then(y.confidence.cmp(&x.confidence)),
        };
        let o = if by.desc { o.reverse() } else { o };
        o.then_with(|| lname[a].cmp(&lname[b])).then(a.cmp(&b))
    });
    rows
}

struct State {
    scan: Arc<UndelScan>,
    texts: UndelTexts,
    tx: Tx,
    /// The note under the title.
    note: String,
    /// Lowercase name and folder of every candidate (for the filter).
    lname: Arc<Vec<String>>,
    ldir: Arc<Vec<String>>,
    /// The window, once it exists.
    win: HWND,
    /// Candidate ids on screen, in order.
    rows: Vec<usize>,
    sel: BTreeSet<usize>,
    /// Positions in `rows`.
    cursor: usize,
    anchor: usize,
    top: usize,
    sort_col: usize,
    sort_desc: bool,
    filter: String,
    edit: HWND,
    status: String,
    // Geometry of the last paint.
    list: RECT,
    head: RECT,
    track: RECT,
    cols: [i32; 7],
    vis: usize,
    btns: Vec<RECT>,
    hot: Option<usize>,
    drag: bool,
    done: bool,
    /// The folder picker is open.
    picking: bool,
    /// What the wheel turned and no row has moved for yet.
    wheel: i32,
}

fn row_h() -> i32 {
    theme::s(28)
}

impl State {
    fn cands(&self) -> &[UndelCandidate] {
        &self.scan.scan.candidates
    }

    /// Filters and sorts again, keeping the selection. A long list is
    /// handled on a thread of its own; the rows shown stay until it answers
    /// with [`WM_SORTED`].
    fn rebuild(&mut self) {
        let by = Order { needle: self.filter.to_lowercase(), col: self.sort_col, desc: self.sort_desc };
        let seq = SHARED.sort_generation.fetch_add(1, Relaxed) + 1;
        if !self.win.is_null() && self.cands().len() >= SORT_APART {
            let (scan, lname, ldir) = (self.scan.clone(), self.lname.clone(), self.ldir.clone());
            let win = self.win as usize;
            let by = Order { needle: by.needle.clone(), ..by };
            if crate::util::spawn(move || {
                let rows = ordered(&scan, &lname, &ldir, &by);
                if SHARED.sort_generation.load(Relaxed) == seq {
                    *unpoisoned(&SHARED.sorted) = Some((seq, rows));
                    // SAFETY: posting to a window; one that has closed
                    // just never receives it.
                    unsafe { PostMessageW(win as HWND, WM_SORTED, 0, 0) };
                }
            }) {
                return;
            }
        }
        let rows = ordered(&self.scan, &self.lname, &self.ldir, &by);
        self.show_rows(rows);
    }

    /// The answer of a sort thread, unless a newer one was asked for.
    fn sorted(&mut self) {
        let Some((seq, rows)) = unpoisoned(&SHARED.sorted).take() else {
            return;
        };
        if seq == SHARED.sort_generation.load(Relaxed) {
            self.show_rows(rows);
        }
    }

    fn show_rows(&mut self, rows: Vec<usize>) {
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.anchor = self.anchor.min(self.rows.len().saturating_sub(1));
        self.top = self.top.min(self.rows.len().saturating_sub(self.vis.max(1)));
        self.refresh_status();
    }

    fn refresh_status(&mut self) {
        if self.sel.is_empty() {
            self.status.clear();
            return;
        }
        let list = self.cands();
        let bytes: u64 = self.sel.iter().filter_map(|&i| list.get(i)).map(|c| c.size).sum();
        self.status = sub(&self.tx.selected, &[self.sel.len().to_string(), human_bytes(bytes)]);
    }

    fn ensure_visible(&mut self) {
        let vis = self.vis.max(1);
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + vis {
            self.top = self.cursor + 1 - vis;
        }
    }

    /// Moves the cursor; with `extend` the selection spans from the anchor.
    fn move_to(&mut self, pos: usize, extend: bool, keep: bool) {
        if self.rows.is_empty() {
            return;
        }
        self.cursor = pos.min(self.rows.len() - 1);
        if extend {
            let (a, b) = (self.anchor.min(self.cursor), self.anchor.max(self.cursor));
            if !keep {
                self.sel.clear();
            }
            self.sel.extend(self.rows[a..=b].iter().copied());
        } else if !keep {
            self.sel.clear();
            self.sel.insert(self.rows[self.cursor]);
            self.anchor = self.cursor;
        }
        self.ensure_visible();
        self.refresh_status();
    }

    fn toggle(&mut self, pos: usize) {
        let Some(&id) = self.rows.get(pos) else {
            return;
        };
        if !self.sel.remove(&id) {
            self.sel.insert(id);
        }
        self.cursor = pos;
        self.anchor = pos;
        self.refresh_status();
    }

    fn select_all_ok(&mut self) {
        let ids: Vec<usize> = self
            .rows
            .iter()
            .copied()
            .filter(|&i| self.cands()[i].state == UndelState::Recoverable)
            .collect();
        self.sel = ids.into_iter().collect();
        self.refresh_status();
    }
}

fn state_index(s: UndelState) -> usize {
    match s {
        UndelState::Recoverable => 0,
        UndelState::Partial => 1,
        UndelState::MetadataOnly => 2,
    }
}

fn state_shape(s: UndelState) -> Shape {
    match s {
        UndelState::Recoverable => Shape::Ok,
        UndelState::Partial => Shape::Warn,
        UndelState::MetadataOnly => Shape::Err,
    }
}

/// The note under the title: what the window does, and what the search saw.
fn make_note(scan: &UndelScan) -> String {
    let mut s = format!("{} {}", appwin::tr("recover.readonly_note"), appwin::tr("recover.partial_note"));
    if let Some(j) = &scan.scan.journal {
        s.push(' ');
        s.push_str(&say("recover.journal_info", &[&j.transactions]));
        if j.fast_commit_records > 0 {
            s.push(' ');
            s.push_str(&say("recover.journal_fast", &[&j.fast_commit_records]));
        }
    }
    let scope = if scan.scope.starts_with("snapshots") {
        Some("scope_apfs")
    } else if scan.scope.starts_with("journal transactions") {
        Some("scope_hfsplus")
    } else if scan.scope.starts_with("freed inodes") {
        Some("scope_ufs")
    } else {
        None
    };
    if let Some(k) = scope {
        s.push(' ');
        s.push_str(&appwin::tr(&format!("und_apfs_hfs_ufs.{k}")));
    }
    if scan.scope.contains("WAPBL") {
        s.push(' ');
        s.push_str(&appwin::tr("und_ufs2.scope_ufs_log"));
    }
    if let Some(w) = scan.scan.warnings.first() {
        s.push(' ');
        s.push_str(w);
    }
    s
}

fn show_list(scan: UndelScan, texts: UndelTexts) {
    let scan = Arc::new(scan);
    let list = &scan.scan.candidates;
    let lname: Vec<String> = list.iter().map(|c| c.name.to_lowercase()).collect();
    let ldir: Vec<String> = list
        .iter()
        .map(|c| c.dir.as_deref().unwrap_or("?").to_lowercase())
        .collect();
    let note = make_note(&scan);
    theme::tips_hide();
    let state = Box::new(RefCell::new(State {
        scan,
        texts,
        tx: Tx::load(),
        note,
        lname: Arc::new(lname),
        ldir: Arc::new(ldir),
        win: null_mut(),
        rows: Vec::new(),
        sel: BTreeSet::new(),
        cursor: 0,
        anchor: 0,
        top: 0,
        sort_col: 5,
        sort_desc: false,
        filter: String::new(),
        edit: null_mut(),
        status: String::new(),
        list: RECT::default(),
        head: RECT::default(),
        track: RECT::default(),
        cols: [0; 7],
        vis: 10,
        btns: Vec::new(),
        hot: None,
        drag: false,
        done: false,
        wheel: 0,
        picking: false,
    }));
    // SAFETY: Win32 calls on the window made here; `shell::bind` ties the
    // pointer to `state` to the window's life.
    unsafe {
        let owner = appwin::main_hwnd();
        let title = state.borrow().tx.title.clone();
        let Some((hwnd, window)) = shell::open_popup((CLASS, Some(proc)), &title, WS_CLIPCHILDREN, (theme::s(980), theme::s(660)), owner, &state) else {
            return;
        };
        let edit = shell::create_edit(hwnd, ID_FILTER, "", 0);
        let cue = w(&state.borrow().tx.filter);
        SendMessageW(edit, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        state.borrow_mut().edit = edit;
        state.borrow_mut().win = hwnd;
        // with the window made, a long list is sorted apart from it
        state.borrow_mut().rebuild();
        shell::place_centered(hwnd, owner, theme::s(980), theme::s(660));
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let fb = filter_box(&rc);
        MoveWindow(
            edit,
            fb.left + theme::s(10),
            fb.top + theme::s(7),
            fb.right - fb.left - theme::s(20),
            theme::s(18),
            1,
        );
        SHARED.list.store(hwnd as usize, Relaxed);
        shell::run_modal(
            hwnd,
            owner,
            hwnd,
            || !state.borrow().done,
            |m| {
                // Keys of the filter box that belong to the list.
                if m.hwnd == edit && m.message == WM_KEYDOWN {
                    match m.wParam as u16 {
                        VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT => {
                            SetFocus(hwnd);
                            SendMessageW(hwnd, WM_KEYDOWN, m.wParam, m.lParam);
                            return true;
                        }
                        VK_RETURN | VK_ESCAPE => {
                            SendMessageW(hwnd, WM_KEYDOWN, m.wParam, m.lParam);
                            return true;
                        }
                        VK_TAB => {
                            SetFocus(hwnd);
                            return true;
                        }
                        _ => {}
                    }
                }
                false
            },
        );
        SHARED.list.store(0, Relaxed);
        drop(window);
    }
}

/// The box of the filter (client coordinates).
fn filter_box(rc: &RECT) -> RECT {
    let top = theme::s(98);
    RECT { left: theme::s(16), top, right: theme::s(16) + theme::s(300).min(rc.right / 2), bottom: top + theme::s(32) }
}

/// The rows of the list that are in view.
fn paint_rows(dc: HDC, g: &Gfx, pal: &Pal, f: &theme::Fonts, st: &State, list: &RECT, cols: &[i32; 7]) {
    let scroll_w = theme::s(10);
    for i in 0..st.vis {
        let Some(&id) = st.rows.get(st.top + i) else {
            break;
        };
        let c = &st.cands()[id];
        let r = RECT { left: list.left + 1, top: list.top + 1 + i as i32 * row_h(), right: list.right - 1, bottom: list.top + 1 + (i as i32 + 1) * row_h() };
        let picked = st.sel.contains(&id);
        if picked {
            g.round(&RECT { right: r.right - scroll_w, ..r }, theme::s(4), Some(pal.accent_tint), None);
        }
        if st.top + i == st.cursor {
            g.round(&RECT { right: r.right - scroll_w, ..r }, theme::s(4), None, Some(pal.accent));
        }
        let ink = if c.state == UndelState::MetadataOnly { pal.dim } else { pal.ink };
        let cell = |k: usize| RECT { left: cols[k] + theme::s(8), top: r.top, right: cols[k + 1] - theme::s(8), bottom: r.bottom };
        let name = if c.kind == UndelKind::Folder { format!("{}/", c.name) } else { c.name.clone() };
        theme::text_name(dc, &name, &cell(0), f.body, ink, 0);
        theme::text_path(dc, c.dir.as_deref().map_or("?", |d| if d.is_empty() { "/" } else { d }), &cell(1), f.body, pal.dim);
        if c.kind == UndelKind::File {
            theme::text(dc, &human_bytes(c.size), &cell(2), f.body, ink, 2);
        }
        let when = if c.dtime == 0 { st.tx.unknown_time.clone() } else { undel_time(c.dtime) };
        theme::text(dc, &when, &cell(3), f.body, ink, 0);
        theme::text(dc, &format!("{}:{}", c.uid, c.gid), &cell(4), f.body, pal.dim, 0);
        let sc = cell(5);
        let wd = draw::badge(dc, g, pal, state_shape(c.state), &st.tx.state[state_index(c.state)], sc.right, (r.top + r.bottom) / 2);
        if c.state != UndelState::MetadataOnly {
            theme::text(
                dc,
                &format!("{}%", c.confidence),
                &RECT { right: sc.right - wd - theme::s(8), ..sc },
                f.small,
                pal.dim,
                2,
            );
        }
    }
}

/// What is said of the row under the cursor, below the list.
fn paint_detail(dc: HDC, pal: &Pal, f: &theme::Fonts, st: &State, detail: &RECT) {
    if let Some(&id) = st.rows.get(st.cursor) {
        let c = &st.cands()[id];
        let kind = if c.kind == UndelKind::Folder { format!(" ({})", st.tx.folder_word) } else { String::new() };
        theme::text(
            dc,
            &format!("{}{} \u{2014} {}", c.full_path(), kind, st.tx.tips[state_index(c.state)]),
            &RECT { bottom: detail.top + theme::s(22), ..*detail },
            f.body,
            pal.ink,
            0,
        );
        let origin = match c.origin {
            UndelOrigin::InodeTable => &st.tx.origin[0],
            UndelOrigin::Journal => &st.tx.origin[1],
            UndelOrigin::FastCommit => &st.tx.origin[2],
            UndelOrigin::Snapshot => &st.tx.origin[3],
            UndelOrigin::OldTree => &st.tx.origin[4],
            UndelOrigin::Log => &st.tx.origin[5],
            UndelOrigin::FreeSpace => &st.tx.origin[6],
            UndelOrigin::Catalog => &st.tx.origin[7],
        };
        let mut line = format!("#{}  {}  {}", c.ino, origin, sub(&st.tx.conf, &[c.confidence.to_string()]));
        if c.blocks_lost > 0 {
            line.push_str("  ");
            line.push_str(&sub(&st.tx.blocks, &[c.blocks_lost.to_string(), c.blocks_total.to_string()]));
        }
        for (bit, text) in &st.tx.notes {
            if c.has_note(*bit) {
                line.push_str("  ");
                line.push_str(text);
            }
        }
        theme::paragraph(dc, &line, &RECT { top: detail.top + theme::s(24), ..*detail }, f.small, pal.dim);
    }
}

/// The header row, one title per column; gives the column edges.
fn paint_columns(dc: HDC, pal: &Pal, f: &theme::Fonts, st: &State, head: &RECT, scroll_w: i32) -> [i32; 7] {
    let body_w = head.right - head.left - scroll_w;
    let mut cols = [head.left; 7];
    let mut acc = 0;
    for (i, p) in COLS.iter().enumerate() {
        acc += p;
        cols[i + 1] = head.left + body_w * acc / 100;
    }
    cols[6] = head.left + body_w;
    theme::fill(dc, head, pal.head);
    for i in 0..6 {
        let mut label = st.tx.cols[i].clone();
        if st.sort_col == i {
            label.push_str(if st.sort_desc { " \u{25BC}" } else { " \u{25B2}" });
        }
        let r = RECT { left: cols[i] + theme::s(8), top: head.top, right: cols[i + 1] - theme::s(8), bottom: head.bottom };
        theme::text(dc, &label, &r, f.semi, pal.dim, if i == 2 { 2 } else { 0 });
    }
    cols
}

/// The four buttons along the bottom and the status beside them; gives their
/// places.
fn paint_buttons(dc: HDC, g: &Gfx, pal: &Pal, f: &theme::Fonts, st: &State, rc: &RECT) -> Vec<RECT> {
    let pad = theme::s(16);
    let (bh, gap) = (theme::s(34), theme::s(8));
    let labels = [
        (st.tx.btn_all_ok.clone(), theme::Kind::Secondary, true),
        (st.tx.btn_clear.clone(), theme::Kind::Secondary, !st.sel.is_empty()),
        (st.tx.btn_recover.clone(), theme::Kind::Primary, !st.sel.is_empty() && !running::on(Op::Recover)),
        (st.tx.btn_close.clone(), theme::Kind::Secondary, true),
    ];
    let mut right = rc.right - pad;
    let mut btns = vec![RECT::default(); 4];
    for i in (0..4).rev() {
        let wd = (theme::measure(dc, &labels[i].0, f.body, None).0 + theme::s(36)).max(theme::s(100));
        btns[i] = RECT { left: right - wd, top: rc.bottom - theme::s(14) - bh, right, bottom: rc.bottom - theme::s(14) };
        right -= wd + gap;
    }
    for i in 0..4 {
        theme::button(
            g,
            pal,
            f,
            &btns[i],
            &labels[i].0,
            labels[i].1,
            theme::BtnState { hot: st.hot == Some(i), focus: false, enabled: labels[i].2 },
        );
    }
    theme::text(
        dc,
        &st.status,
        &RECT { left: pad, top: btns[0].top, right: btns[0].left - gap, bottom: btns[0].bottom },
        f.body,
        pal.ink,
        0,
    );
    btns
}

/// The thumb of the list's scroll bar, when the rows do not all fit.
fn paint_scrollbar(g: &Gfx, pal: &Pal, st: &State, track: &RECT, vis: usize) {
    if st.rows.len() <= vis {
        return;
    }
    let th = track.bottom - track.top;
    let thumb_h = (th * vis as i32 / st.rows.len() as i32).max(theme::s(24));
    let span = (st.rows.len() - vis) as i32;
    // millions of rows: the product does not fit 32 bits
    let y = track.top + (i64::from(th - thumb_h) * st.top as i64 / i64::from(span.max(1))) as i32;
    g.round(&RECT { left: track.left + 2, top: y, right: track.right - 2, bottom: y + thumb_h }, theme::s(3), Some(pal.btn_line), None);
}

fn paint(hwnd: HWND, state: &RefCell<State>) {
    shell::paint_page(hwnd, |dc, g, pal, f, rc| {
        let mut st = state.borrow_mut();
        let pad = theme::s(16);
        theme::text(dc, &st.tx.title, &RECT { left: pad, top: theme::s(12), right: rc.right - pad, bottom: theme::s(42) }, f.name, pal.ink, 0);
        let nh = theme::s(46);
        theme::paragraph(dc, &st.note, &RECT { left: pad, top: theme::s(46), right: rc.right - pad, bottom: theme::s(46) + nh }, f.small, pal.dim);
        // Filter box and the count.
        let fb = filter_box(&rc);
        // SAFETY: asking the focus window.
        let focus = unsafe { GetFocus() } == st.edit;
        g.round(&fb, theme::s(6), Some(pal.card), Some(if focus { pal.accent } else { pal.line }));
        let shown = sub(&st.tx.count, &[st.rows.len().to_string(), st.cands().len().to_string()]);
        theme::text(dc, &shown, &RECT { left: fb.right + theme::s(12), top: fb.top, right: rc.right - pad, bottom: fb.bottom }, f.body, pal.dim, 2);
        // Header.
        let head = RECT { left: pad, top: theme::s(142), right: rc.right - pad, bottom: theme::s(142) + theme::s(26) };
        let scroll_w = theme::s(10);
        let cols = paint_columns(dc, &pal, &f, &st, &head, scroll_w);
        let btns = paint_buttons(dc, &g, &pal, &f, &st, &rc);
        // Detail of the row under the cursor.
        let detail = RECT { left: pad, top: btns[0].top - theme::s(10) - theme::s(76), right: rc.right - pad, bottom: btns[0].top - theme::s(10) };
        let list = RECT { left: pad, top: head.bottom, right: rc.right - pad, bottom: detail.top - theme::s(8) };
        g.round(&list, theme::s(4), Some(pal.card), Some(pal.line));
        let vis = ((list.bottom - list.top) / row_h()).max(1) as usize;
        st.vis = vis;
        st.top = st.top.min(st.rows.len().saturating_sub(vis));
        paint_rows(dc, &g, &pal, &f, &st, &list, &cols);
        let track = RECT { left: list.right - scroll_w - 1, top: list.top + 1, right: list.right - 1, bottom: list.bottom - 1 };
        paint_scrollbar(&g, &pal, &st, &track, vis);
        paint_detail(dc, &pal, &f, &st, &detail);
        st.list = list;
        st.head = head;
        st.track = track;
        st.cols = cols;
        st.btns = btns;
    });
}

/// What is said when a recovery into `dest` ends.
fn summarize(result: &rawfscore::fs_core::Result<rawfscore::app::UndelReport>, dest: &str) -> (Shape, String) {
    match result {
        Ok(r) if r.cancelled => (Shape::Info, say("recover.log_extract_cancel", &[&r.files])),
        Ok(r) => {
            let mut text = say("recover.done", &[&r.files, &dest]);
            if r.partial > 0 || r.skipped > 0 {
                text.push_str(&say("recover.done_more", &[&r.partial, &r.skipped]));
            }
            let mut shape = if r.partial > 0 { Shape::Warn } else { Shape::Ok };
            if r.failed > 0 {
                let why = r.first_error.clone().unwrap_or_default();
                text.push('\n');
                text.push_str(&say("recover.failed", &[&r.failed, &why]));
                shape = Shape::Err;
            }
            (shape, text)
        }
        Err(e) => (Shape::Err, say("recover.log_extract_err", &[e])),
    }
}

/// Starts the copy of the selected entries.
fn recover(hwnd: HWND, state: &RefCell<State>) {
    if running::on(Op::Recover) {
        return;
    }
    let (ids, scan, texts, pick, none, busy) = {
        let st = state.borrow();
        (
            st.sel.iter().copied().collect::<Vec<usize>>(),
            st.scan.clone(),
            st.texts.clone(),
            st.tx.pick_folder.clone(),
            st.tx.need_select.clone(),
            st.tx.busy.clone(),
        )
    };
    if ids.is_empty() {
        msgbox::info(Shape::Info, &none);
        return;
    }
    if appwin::busy() {
        msgbox::info(Shape::Info, &busy);
        return;
    }
    // the picker runs a message loop: a second click must not open another
    if std::mem::replace(&mut state.borrow_mut().picking, true) {
        return;
    }
    let chosen = shell::pick_folder(&pick);
    state.borrow_mut().picking = false;
    let Some(dest) = chosen else {
        return;
    };
    // The picker ran a message loop: another operation may have started.
    if appwin::busy() {
        msgbox::info(Shape::Info, &busy);
        return;
    }
    running::set(Op::Recover, true);
    let shared = progress::begin(Kind::Recover);
    // SAFETY: our own window; it is enabled again by `finished`.
    unsafe {
        EnableWindow(hwnd, 0);
    }
    let job = {
        let dest = dest.clone();
        move || run_undelete_extract(&scan, &ids, &dest, &shared, &texts)
    };
    if !crate::util::spawn_job(job, move |ran| {
        let result = ran.unwrap_or_else(|| {
            Err(rawfscore::fs_core::FsError::Unsupported(appwin::tr("ui.err_internal")))
        });
        appwin::with_app(|app| app.finish_undelete_extract(&dest, &result));
        let summary = summarize(&result, &dest);
        *unpoisoned(&SHARED.summary) = Some(summary);
        // SAFETY: posting to our own main window.
        unsafe {
            PostMessageW(appwin::main_hwnd(), WM_UNDEL_READY, 1, 0);
        }
    }) {
        progress::end();
        finished();
        msgbox::info(Shape::Warn, &appwin::tr("ui.err_internal"));
    }
}

/// The keys of the list.
fn on_key(hwnd: HWND, state: &RefCell<State>, vk: u16) {
    // SAFETY: asking the state of the modifier keys.
    let (shift, ctrl) = unsafe { (GetKeyState(0x10) < 0, GetKeyState(0x11) < 0) };
    let (cur, n, vis) = {
        let st = state.borrow();
        (st.cursor, st.rows.len(), st.vis.max(1))
    };
    // SAFETY: a repaint request of our own window.
    let redraw = || unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    let go = |pos: usize| {
        state.borrow_mut().move_to(pos, shift, ctrl && !shift);
        redraw();
    };
    match vk {
        VK_ESCAPE => state.borrow_mut().done = !running::on(Op::Recover),
        VK_RETURN => recover(hwnd, state),
        VK_UP => go(cur.saturating_sub(1)),
        VK_DOWN => go(cur + 1),
        VK_PRIOR => go(cur.saturating_sub(vis)),
        VK_NEXT => go(cur + vis),
        VK_HOME => go(0),
        VK_END => go(n.saturating_sub(1)),
        VK_SPACE => {
            state.borrow_mut().toggle(cur);
            redraw();
        }
        0x41 if ctrl => {
            let mut st = state.borrow_mut();
            let all: Vec<usize> = st.rows.clone();
            st.sel.extend(all);
            st.refresh_status();
            drop(st);
            redraw();
        }
        VK_TAB => {
            let edit = state.borrow().edit;
            // SAFETY: the filter box of this window.
            unsafe { SetFocus(edit) };
        }
        _ => {}
    }
}

/// What a click landed on.
enum Hit {
    /// An enabled button.
    Button(usize),
    Track,
    Head,
    List,
    Nothing,
}

fn hit_at(st: &State, x: i32, y: i32) -> Hit {
    if let Some(i) = st.btns.iter().position(|r| inside(r, x, y)) {
        let enabled = !matches!(i, 1 | 2) || !st.sel.is_empty();
        return if enabled { Hit::Button(i) } else { Hit::Nothing };
    }
    if inside(&st.track, x, y) && st.rows.len() > st.vis {
        Hit::Track
    } else if inside(&st.head, x, y) {
        Hit::Head
    } else if inside(&st.list, x, y) {
        Hit::List
    } else {
        Hit::Nothing
    }
}

impl State {
    /// A click on the header at `x` sorts by that column.
    fn sort_at(&mut self, x: i32) {
        if let Some(c) = (0..6).find(|&c| x >= self.cols[c] && x < self.cols[c + 1]) {
            if self.sort_col == c {
                self.sort_desc = !self.sort_desc;
            } else {
                self.sort_col = c;
                self.sort_desc = false;
            }
            self.rebuild();
        }
    }

    /// A click on the list at `y`: move there, mark with Ctrl, extend with Shift.
    fn click_row(&mut self, y: i32) {
        // SAFETY: asking the state of the modifier keys.
        let (ctrl, shift) = unsafe { (GetKeyState(0x11) < 0, GetKeyState(0x10) < 0) };
        let pos = self.top + ((y - self.list.top - 1).max(0) / row_h()) as usize;
        if pos < self.rows.len() && ((y - self.list.top - 1) / row_h()) < self.vis as i32 {
            if shift {
                self.move_to(pos, true, ctrl);
            } else if ctrl {
                self.toggle(pos);
            } else {
                self.move_to(pos, false, false);
            }
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(state) = shell::window_state::<State>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let redraw = || {
        InvalidateRect(hwnd, std::ptr::null(), 0);
    };
    let press = |i: usize| match i {
        0 => {
            state.borrow_mut().select_all_ok();
            redraw();
        }
        1 => {
            let mut st = state.borrow_mut();
            st.sel.clear();
            st.refresh_status();
            drop(st);
            redraw();
        }
        2 => recover(hwnd, state),
        _ => state.borrow_mut().done = true,
    };
    let set_top = |y: i32| {
        let mut st = state.borrow_mut();
        let th = (st.track.bottom - st.track.top).max(1);
        let span = st.rows.len().saturating_sub(st.vis);
        st.top = ((y - st.track.top).clamp(0, th) as usize * span / th as usize).min(span);
    };
    match msg {
        WM_TIMER if wp == FILTER_TIMER => {
            KillTimer(hwnd, FILTER_TIMER);
            let mut st = state.borrow_mut();
            st.top = 0;
            st.cursor = 0;
            st.anchor = 0;
            st.rebuild();
            drop(st);
            redraw();
            0
        }
        WM_SORTED => {
            state.borrow_mut().sorted();
            redraw();
            0
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => shell::plain_control_colors(wp),
        WM_COMMAND => {
            let code = (wp >> 16) & 0xffff;
            if code == EN_CHANGE {
                let edit = state.borrow().edit;
                let text = crate::util::window_text(edit);
                state.borrow_mut().filter = text;
                // Filtered when the typing pauses: a large scan has hundreds
                // of thousands of rows.
                SetTimer(hwnd, FILTER_TIMER, 300, None);
            } else if code == EN_SETFOCUS || code == EN_KILLFOCUS {
                redraw();
            }
            0
        }
        WM_KEYDOWN => {
            theme::note_input(msg, wp);
            on_key(hwnd, state, wp as u16);
            0
        }
        WM_MOUSEWHEEL => {
            // three rows a notch; a finer wheel moves by its share
            let mut st = state.borrow_mut();
            st.wheel += crate::util::wheel_pixels(wp, 120);
            let rows = st.wheel / 40;
            st.wheel -= rows * 40;
            let span = st.rows.len().saturating_sub(st.vis);
            st.top = (st.top as i32 - rows).clamp(0, span as i32) as usize;
            drop(st);
            redraw();
            0
        }
        WM_LBUTTONDOWN => {
            theme::note_input(msg, wp);
            SetFocus(hwnd);
            let (x, y) = xy(lp);
            match hit_at(&state.borrow(), x, y) {
                Hit::Button(i) => press(i),
                Hit::Track => {
                    state.borrow_mut().drag = true;
                    SetCapture(hwnd);
                    set_top(y);
                    redraw();
                }
                Hit::Head => {
                    state.borrow_mut().sort_at(x);
                    redraw();
                }
                Hit::List => {
                    state.borrow_mut().click_row(y);
                    redraw();
                }
                Hit::Nothing => {}
            }
            0
        }
        WM_LBUTTONUP => {
            if state.borrow().drag {
                state.borrow_mut().drag = false;
                ReleaseCapture();
            }
            0
        }
        _ => shell::page_proc(
            (hwnd, msg, wp, lp),
            || paint(hwnd, state),
            || {
                if !running::on(Op::Recover) {
                    state.borrow_mut().done = true;
                }
            },
            |x, y| {
                // While the scroll bar is held the pointer moves the list.
                if state.borrow().drag {
                    set_top(y);
                    return true;
                }
                let h = state.borrow().btns.iter().position(|r| inside(r, x, y));
                let changed = state.borrow().hot != h;
                state.borrow_mut().hot = h;
                changed
            },
        ),
    }
}
