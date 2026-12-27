//! The window of the volumes shown in Explorer: one card per view with its
//! image, file system, mode, what waits to be written (writing views only),
//! its last log lines and the commands to open its folder or stop it. The
//! window is as tall as its cards. It refreshes itself every second;
//! stopping writes the pending changes on a thread of its own, so the window
//! never freezes.
use crate::appwin;
use crate::draw::Shape;
use crate::mountwin::{self, Row};
use crate::shell;
use crate::theme;
use crate::util::rect_at;
use core::cell::RefCell;
use rawfscore::LogKind;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_RETURN, VK_SPACE, VK_TAB, VK_UP};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "RawFSManagerMounts";
const TIMER: usize = 1;
/// Cards visible at once (96 dpi pixels below); more scroll.
const VISIBLE: usize = 3;
/// Log lines on a card (the newest ones).
const CARD_LOG: usize = 3;
const LINE_H: i32 = 17;
const BTN_H: i32 = 26;
const CARD_PAD: i32 = 8;
const CARD_GAP: i32 = 8;
const PAGE_PAD: i32 = 16;
/// The strip of the Close button, and the room of the "no volume" text.
const CLOSE_H: i32 = 56;
const EMPTY_H: i32 = 40;
/// The buttons: open the folder and stop the view (on each card), close the
/// window. `State::focus` is one of them.
const OPEN: usize = 0;
const STOP: usize = 1;
const CLOSE: usize = 2;

/// What the mouse and the keys press: a button of the card of row `.0`, or
/// Close.
#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Open(usize),
    Stop(usize),
    Close,
}

struct State {
    rows: Vec<Row>,
    /// The newest log lines of each row (same order as `rows`).
    logs: Vec<Vec<(LogKind, String)>>,
    /// The view chosen, by name (the list changes under it).
    sel: Option<String>,
    /// The first card shown.
    first: usize,
    words: Words,
    labels: Vec<String>,
    /// The buttons drawn, with what each one does; the cards drawn.
    btns: Vec<(RECT, Hit)>,
    cards: Vec<RECT>,
    focus: usize,
    hot: Option<Hit>,
    done: bool,
}

/// The texts of the window.
struct Words {
    title: String,
    empty: String,
    pending: String,
    idle: String,
    stopping: String,
    read_only: String,
    read_write: String,
}

/// The height of a card (96 dpi pixels): its lines, the log, the buttons.
fn card_h(row: &Row, log: usize) -> i32 {
    let third = row.write || row.stopping;
    CARD_PAD
        + 2 * LINE_H
        + if third { LINE_H } else { 0 }
        + if log > 0 { 6 + LINE_H * log as i32 } else { 0 }
        + 6
        + BTN_H
        + CARD_PAD
}

/// Shows the window (nothing when no volume is shown in Explorer).
pub fn show() {
    if !mountwin::running() {
        return;
    }
    let (words, labels) = appwin::with_app(|app| {
        let t = |k: &str| app.ui.lang.tr(k);
        (
            Words {
                title: t("ui.mount_list_menu"),
                empty: t("ui.mount_win_empty"),
                pending: t("ui.mount_win_pending"),
                idle: t("ui.mount_win_idle"),
                stopping: t("ui.mount_win_stopping"),
                read_only: t("ui.mount_mode_ro"),
                read_write: t("ui.mount_mode_rw"),
            },
            vec![t("ui.mount_open_folder"), t("ui.mount_stop_one"), t("info.close")],
        )
    });
    theme::tips_hide();
    let mut st = State {
        rows: Vec::new(),
        logs: Vec::new(),
        sel: None,
        first: 0,
        words,
        labels,
        btns: Vec::new(),
        cards: Vec::new(),
        focus: CLOSE,
        hot: None,
        done: false,
    };
    st.refresh();
    let ht = st.client_h();
    let state = Box::new(RefCell::new(st));
    // SAFETY: Win32 calls on the window made here; `shell::bind` ties the
    // pointer to `state` to the window's life.
    unsafe {
        let owner = appwin::main_hwnd();
        let wd = theme::s(640);
        let Some((hwnd, window)) = shell::open_card((CLASS, Some(proc)), &state.borrow().words.title, 0, wd, owner, &state, |_| ht) else {
            return;
        };
        SetTimer(hwnd, TIMER, 1000, None);
        shell::run_modal(hwnd, owner, hwnd, || !state.borrow().done, |_| false);
        KillTimer(hwnd, TIMER);
        drop(window);
    }
}

impl State {
    /// The index of the chosen row, if it still exists.
    fn chosen(&self) -> Option<usize> {
        let name = self.sel.as_ref()?;
        self.rows.iter().position(|r| r.name == *name)
    }

    /// The chosen view when it runs (the keys apply to it only).
    fn live(&self) -> Option<&Row> {
        self.chosen().map(|i| &self.rows[i]).filter(|r| !r.stopping)
    }

    /// The rows shown now.
    fn shown(&self) -> std::ops::Range<usize> {
        self.first..(self.first + VISIBLE).min(self.rows.len())
    }

    /// The height of the client area (pixels): as tall as the cards shown.
    fn client_h(&self) -> i32 {
        let cards: i32 = self.shown().map(|i| theme::s(card_h(&self.rows[i], self.logs[i].len()) + CARD_GAP)).sum();
        let body = if self.rows.is_empty() { theme::s(EMPTY_H) } else { cards };
        theme::s(PAGE_PAD) + body + theme::s(CLOSE_H)
    }

    /// Reads the views and their logs again; the choice stays on its view,
    /// or goes to the first one when that is gone.
    fn refresh(&mut self) {
        self.rows = mountwin::rows();
        self.logs = self
            .rows
            .iter()
            .map(|r| {
                let all = mountwin::lines(&r.name);
                let skip = all.len().saturating_sub(CARD_LOG);
                all.into_iter().skip(skip).collect()
            })
            .collect();
        if self.chosen().is_none() {
            self.sel = self.rows.first().map(|r| r.name.clone());
        }
        self.keep_visible();
    }

    fn keep_visible(&mut self) {
        let at = self.chosen().unwrap_or(0);
        if at < self.first {
            self.first = at;
        } else if at >= self.first + VISIBLE {
            self.first = at + 1 - VISIBLE;
        }
        self.first = self.first.min(self.rows.len().saturating_sub(VISIBLE));
    }

    /// Whether a button can be pressed.
    fn on(&self, hit: Hit) -> bool {
        match hit {
            Hit::Close => true,
            Hit::Open(i) | Hit::Stop(i) => self.rows.get(i).is_some_and(|r| !r.stopping),
        }
    }

    /// Whether the key focus can rest on `button`.
    fn focusable(&self, button: usize) -> bool {
        button == CLOSE || self.live().is_some()
    }

    /// The button the keys press: the focused one of the chosen card.
    fn focused(&self) -> Option<Hit> {
        match self.focus {
            OPEN => self.chosen().map(Hit::Open),
            STOP => self.chosen().map(Hit::Stop),
            _ => Some(Hit::Close),
        }
    }

    /// Moves the choice by `d` rows.
    fn step(&mut self, d: isize) {
        if self.rows.is_empty() {
            return;
        }
        let at = self.chosen().unwrap_or(0) as isize;
        let to = (at + d).clamp(0, self.rows.len() as isize - 1) as usize;
        self.sel = Some(self.rows[to].name.clone());
        self.keep_visible();
    }
}

/// Makes the window as tall as its cards now need (its place and width stay).
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn fit(hwnd: HWND, state: &RefCell<State>) {
    let ht = state.borrow().client_h();
    // SAFETY: plain window calls on `hwnd`, which is alive in its own proc.
    unsafe {
        let mut client = RECT::default();
        let mut outer = RECT::default();
        GetClientRect(hwnd, &mut client);
        GetWindowRect(hwnd, &mut outer);
        if client.bottom != ht {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                outer.right - outer.left,
                outer.bottom - outer.top + ht - client.bottom,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

fn press(hwnd: HWND, state: &RefCell<State>, hit: Hit) {
    let name = {
        let mut st = state.borrow_mut();
        if !st.on(hit) {
            return;
        }
        let row = match hit {
            Hit::Open(i) | Hit::Stop(i) => st.rows.get(i).map(|r| r.name.clone()),
            Hit::Close => None,
        };
        if row.is_some() {
            st.sel.clone_from(&row);
        }
        row
    };
    match (hit, name) {
        (Hit::Open(_), Some(n)) => mountwin::open_named(&n),
        (Hit::Stop(_), Some(n)) => {
            mountwin::stop_named(&n);
            state.borrow_mut().refresh();
            fit(hwnd, state);
        }
        (Hit::Close, _) => state.borrow_mut().done = true,
        _ => {}
    }
    // SAFETY: repaints this window.
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

fn paint(hwnd: HWND, state: &RefCell<State>) {
    shell::paint_page(hwnd, |dc, g, pal, f, rc| {
        let mut st = state.borrow_mut();
        let pad = theme::s(PAGE_PAD);
        let warn = pal.tone(Shape::Warn).1;
        let red = pal.tone(Shape::Err).1;
        let mut y = pad;
        let mut btns = Vec::new();
        let mut cards = Vec::new();
        if st.rows.is_empty() {
            let r = RECT { left: pad, top: y, right: rc.right - pad, bottom: y + theme::s(EMPTY_H) };
            theme::paragraph(dc, &st.words.empty, &r, f.body, pal.dim);
        }
        let chosen = st.chosen();
        for i in st.shown() {
            let (row, log) = (&st.rows[i], &st.logs[i]);
            let r = RECT { left: pad, top: y, right: rc.right - pad, bottom: y + theme::s(card_h(row, log.len())) };
            g.round(&r, theme::s(8), Some(if Some(i) == chosen { pal.sel } else { pal.card }), Some(pal.line));
            let x = r.left + theme::s(12);
            let line = |n: i32| RECT {
                left: x,
                top: r.top + theme::s(CARD_PAD + LINE_H * n),
                right: r.right - theme::s(12),
                bottom: r.top + theme::s(CARD_PAD + LINE_H * (n + 1)),
            };
            theme::text(dc, &row.name, &line(0), f.semi, pal.ink, 0);
            let kind = if row.kind.is_empty() { String::new() } else { format!(" · {}", row.kind) };
            let mode = if row.write { &st.words.read_write } else { &st.words.read_only };
            let second = if row.stopping { String::new() } else { format!("{}{kind} · {mode}", row.image) };
            theme::text(dc, &second, &line(1), f.small, pal.dim, 0);
            // Only a writing view has something that waits.
            let third = if row.stopping {
                Some((st.words.stopping.clone(), warn))
            } else if row.write && row.pending > 0 {
                Some((st.words.pending.replace("{0}", &row.pending.to_string()), warn))
            } else if row.write {
                Some((st.words.idle.clone(), pal.dim))
            } else {
                None
            };
            let mut used = 2;
            if let Some((text, color)) = third {
                theme::text(dc, &text, &line(2), f.small, color, 0);
                used = 3;
            }
            if !log.is_empty() {
                let top = r.top + theme::s(CARD_PAD + LINE_H * used + 2);
                let rule = RECT { left: x, top, right: r.right - theme::s(12), bottom: top + 1 };
                g.round(&rule, 0, Some(pal.div), None);
                for (n, (kind, text)) in log.iter().enumerate() {
                    let color = match kind {
                        LogKind::Err => red,
                        LogKind::Warn => warn,
                        _ => pal.ink,
                    };
                    let t = top + theme::s(4 + LINE_H * n as i32);
                    theme::text(dc, text, &RECT { left: x, top: t, right: r.right - theme::s(12), bottom: t + theme::s(LINE_H) }, f.small, color, 0);
                }
            }
            // The commands of this card, right-aligned.
            let spec: Vec<(theme::Kind, &str)> =
                st.labels[..CLOSE].iter().map(|l| (theme::Kind::Secondary, l.as_str())).collect();
            let rects = theme::button_row(
                &spec,
                theme::s(90),
                r.right - theme::s(10),
                r.right - r.left - theme::s(20),
                r.bottom - theme::s(CARD_PAD + BTN_H),
                r.bottom - theme::s(CARD_PAD),
            );
            for (b, (label, br)) in st.labels[..CLOSE].iter().zip(&rects).enumerate() {
                let hit = if b == OPEN { Hit::Open(i) } else { Hit::Stop(i) };
                theme::button(
                    &g,
                    &pal,
                    &f,
                    br,
                    label,
                    theme::Kind::Secondary,
                    theme::BtnState { hot: st.hot == Some(hit), focus: st.focus == b && Some(i) == chosen, enabled: st.on(hit) },
                );
                btns.push((*br, hit));
            }
            cards.push(r);
            y += theme::s(card_h(row, log.len()) + CARD_GAP);
        }
        // Close, right-aligned and the primary one.
        let spec = [(theme::Kind::Primary, st.labels[CLOSE].as_str())];
        let close = theme::button_row(&spec, theme::s(110), rc.right - pad, rc.right - theme::s(32), rc.bottom - theme::s(48), rc.bottom - theme::s(14));
        theme::button(
            &g,
            &pal,
            &f,
            &close[0],
            &st.labels[CLOSE],
            theme::Kind::Primary,
            theme::BtnState { hot: st.hot == Some(Hit::Close), focus: st.focus == CLOSE, enabled: true },
        );
        btns.push((close[0], Hit::Close));
        st.btns = btns;
        st.cards = cards;
    });
}

/// The button under a mouse message's `lp`.
fn button_at(st: &State, lp: isize) -> Option<Hit> {
    let rects: Vec<RECT> = st.btns.iter().map(|b| b.0).collect();
    rect_at(&rects, lp).map(|i| st.btns[i].1)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(state) = shell::window_state::<State>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let redraw = || InvalidateRect(hwnd, std::ptr::null(), 0);
    match msg {
        WM_TIMER if wp == TIMER => {
            state.borrow_mut().refresh();
            fit(hwnd, state);
            redraw();
            0
        }
        WM_KEYDOWN => {
            theme::note_input(msg, wp);
            match wp as u16 {
                VK_ESCAPE => state.borrow_mut().done = true,
                VK_RETURN | VK_SPACE => {
                    let hit = state.borrow().focused();
                    if let Some(h) = hit {
                        press(hwnd, state, h);
                    }
                }
                VK_UP | VK_DOWN => {
                    state.borrow_mut().step(if wp as u16 == VK_UP { -1 } else { 1 });
                    fit(hwnd, state);
                    redraw();
                }
                VK_TAB => {
                    let mut st = state.borrow_mut();
                    // The buttons that cannot be pressed are skipped.
                    st.focus = shell::step_focus_skipping(VK_TAB, st.focus, CLOSE + 1, |i| st.focusable(i));
                    drop(st);
                    redraw();
                }
                _ => {}
            }
            0
        }
        WM_MOUSEWHEEL => {
            let up = ((wp >> 16) as i16) > 0;
            state.borrow_mut().step(if up { -1 } else { 1 });
            fit(hwnd, state);
            redraw();
            0
        }
        WM_LBUTTONDOWN => {
            theme::note_input(msg, wp);
            let (button, card) = {
                let st = state.borrow();
                (button_at(&st, lp), rect_at(&st.cards, lp).map(|i| st.first + i))
            };
            if let Some(b) = button {
                press(hwnd, state, b);
            } else if let Some(i) = card {
                let mut st = state.borrow_mut();
                if let Some(r) = st.rows.get(i) {
                    st.sel = Some(r.name.clone());
                }
                drop(st);
                redraw();
            }
            0
        }
        _ => shell::page_proc(
            (hwnd, msg, wp, lp),
            || paint(hwnd, state),
            || state.borrow_mut().done = true,
            |_, _| {
                let mut st = state.borrow_mut();
                let h = button_at(&st, lp);
                let changed = st.hot != h;
                st.hot = h;
                changed
            },
        ),
    }
}
