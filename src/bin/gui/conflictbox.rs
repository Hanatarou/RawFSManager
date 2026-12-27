//! The name-conflict dialog: what to do when a moved entry meets an entry with
//! the same name. Same form as `msgbox` (own window class, modal loop, painted
//! controls); three stacked option buttons (Replace, Keep both, Skip), an
//! optional "do the same for the next conflicts" box and Cancel, which is the
//! initial focus so Enter never replaces anything.
use crate::appwin;
use crate::draw::{self, Shape};
use crate::shell;
use crate::theme::{self, Fonts, Gfx, Pal};
use core::cell::RefCell;
use rawfscore::app::conflict::{Conflict, ConflictAnswer, Reply};
use rawfscore::fs_core::{Entry, human_bytes};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "RawFSManagerConflict";

/// The focusable items, in Tab order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Item {
    Replace,
    KeepBoth,
    Skip,
    Same,
    Cancel,
}

struct State {
    /// "'x' already exists in /folder".
    text: String,
    /// The table: the header of the size column, then the two rows (label,
    /// size). `Entry` carries no time, so there is no modified column.
    head: String,
    rows: [[String; 2]; 2],
    /// Option titles and hints (Replace, Keep both, Skip).
    titles: [String; 3],
    hints: [String; 3],
    same_label: String,
    cancel_label: String,
    /// Height of the wrapped text, measured once.
    text_h: i32,
    /// The items that exist (the box only when more conflicts follow).
    items: Vec<Item>,
    picks: shell::Picks,
    same: bool,
    reply: Option<Reply>,
}

/// The size shown for an entry: nothing for a folder.
fn size_cell(e: &Entry) -> String {
    if e.is_dir {
        String::new()
    } else {
        human_bytes(e.size)
    }
}

fn fill(s: &str, a: &str, b: &str) -> String {
    rawfscore::lang::fill_text(s, &[&a, &b])
}

/// Asks the user what to do about `conflict`. `keep_name` is the free name
/// "Keep both" would give the new entry. Blocks (modal, own message loop) and
/// must be called on the window thread.
pub fn ask(conflict: &Conflict, keep_name: &str) -> Reply {
    theme::tips_hide();
    let tr = appwin::tr;
    let mut items = vec![Item::Replace, Item::KeepBoth, Item::Skip];
    if conflict.more {
        items.push(Item::Same);
    }
    items.push(Item::Cancel);
    let focus = items.len() - 1;
    let state = Box::new(RefCell::new(State {
        text: fill(&tr("conflict.exists"), &conflict.name, &conflict.folder),
        head: tr("conflict.size"),
        rows: [
            [tr("conflict.existing"), size_cell(&conflict.existing)],
            [
                fill(&tr("conflict.incoming"), &conflict.source.name, ""),
                size_cell(&conflict.source),
            ],
        ],
        titles: [
            tr("conflict.replace"),
            tr("conflict.keep_both"),
            tr("conflict.skip"),
        ],
        hints: [
            fill(&tr("conflict.replace_hint"), &conflict.name, ""),
            fill(&tr("conflict.keep_both_hint"), keep_name, ""),
            tr("conflict.skip_hint"),
        ],
        same_label: tr("conflict.same_for_next"),
        cancel_label: tr("conflict.cancel"),
        text_h: 0,
        items,
        picks: shell::Picks { focus, ..Default::default() },
        same: false,
        reply: None,
    }));
    let cancel = Reply::once(ConflictAnswer::Cancel);
    // SAFETY: Win32 calls on the window made here; `shell::bind` ties the
    // pointer to `state` to the window's life.
    unsafe {
        let owner = appwin::main_hwnd();
        // WS_POPUP | WS_CAPTION | WS_SYSMENU; the height follows the wrapped
        // text and the items.
        let wd = theme::s(WIDTH);
        let Some((hwnd, window)) = shell::open_card((CLASS, Some(proc)), &tr("conflict.title"), 0, wd, owner, &state, |hwnd| {
            let th = theme::with_dc(hwnd, |dc| {
                theme::measure(dc, &state.borrow().text, theme::shared().lead, Some(wd - theme::s(82))).1
            });
            state.borrow_mut().text_h = th;
            layout(&state.borrow(), wd).1
        }) else {
            return cancel;
        };
        shell::run_modal(hwnd, owner, hwnd, || state.borrow().reply.is_none(), |_| false);
        drop(window);
    }
    let reply = state.borrow().reply;
    reply.unwrap_or(cancel)
}

/// Client width in design pixels.
const WIDTH: i32 = 540;

/// Where everything goes for a client of width `wd` (scaled pixels): the
/// rectangles of the items, in the order of `State::items`, and the height
/// of the client. The table rows are returned apart.
fn layout(st: &State, wd: i32) -> (Vec<RECT>, i32, [i32; 3]) {
    let s = theme::s;
    let mut y = s(22) + st.text_h.max(s(28)) + s(14);
    let table = [y, y + s(22), y + s(22) + s(26)];
    y += s(22) + s(26) * 2 + s(16);
    let mut rects = Vec::new();
    for i in 0..3 {
        rects.push(RECT {
            left: s(20),
            top: y,
            right: wd - s(20),
            bottom: y + s(54),
        });
        y += s(54) + if i < 2 { s(8) } else { 0 };
    }
    y += s(16);
    if st.items.contains(&Item::Same) {
        rects.push(RECT {
            left: s(20),
            top: y,
            right: wd - s(20),
            bottom: y + s(26),
        });
        y += s(26) + s(16);
    }
    let cancel_w = theme::button_fit(&st.cancel_label, theme::Kind::Primary, s(110));
    rects.push(RECT {
        left: wd - s(20) - cancel_w,
        top: y,
        right: wd - s(20),
        bottom: y + s(34),
    });
    y += s(34) + s(16);
    (rects, y, table)
}

fn paint(hwnd: HWND, state: &RefCell<State>) {
    shell::paint_page(hwnd, |dc, g, pal, f, rc| {
        let mut st = state.borrow_mut();
        draw_all(dc, &g, &pal, &f, &rc, &mut st);
    });
}

fn draw_all(dc: HDC, g: &Gfx, pal: &Pal, f: &Fonts, rc: &RECT, st: &mut State) {
    let s = theme::s;
    let (rects, _, table) = layout(st, rc.right);
    draw::shape(dc, Shape::Warn, s(20), s(20), s(28));
    let tr = RECT {
        left: s(62),
        top: s(22),
        right: rc.right - s(20),
        bottom: s(22) + st.text_h.max(s(28)),
    };
    theme::paragraph(dc, &st.text, &tr, f.lead, pal.ink);

    // The table: columns label, size.
    let x0 = s(62);
    let right = rc.right - s(20);
    let c1 = x0 + s(180);
    let cell = |x: i32, x2: i32, y: i32, h: i32, t: &str, font, color| {
        let r = RECT {
            left: x,
            top: y,
            right: x2 - s(8),
            bottom: y + h,
        };
        theme::text(dc, t, &r, font, color, 0);
    };
    cell(c1, right, table[0], s(22), &st.head, f.small, pal.dim);
    theme::fill(
        dc,
        &RECT {
            left: x0,
            top: table[1] - 1,
            right,
            bottom: table[1],
        },
        pal.div,
    );
    for (i, row) in st.rows.iter().enumerate() {
        let y = table[1 + i];
        cell(x0, c1, y, s(26), &row[0], f.body, pal.ink);
        cell(c1, right, y, s(26), &row[1], f.body, pal.ink);
    }

    // The items.
    let mut out = Vec::new();
    for (i, item) in st.items.iter().copied().enumerate() {
        let r = rects[i];
        let hot = st.picks.hot == Some(i);
        let focus = st.picks.focus == i && theme::keyboard_used();
        match item {
            Item::Replace | Item::KeepBoth | Item::Skip => {
                let k = i.min(2);
                let fill = if hot { pal.btn_hot } else { pal.card };
                g.round(&r, s(6), Some(fill), Some(pal.btn_line));
                if focus {
                    theme::focus_ring(g, pal, &r, s(6));
                }
                let t = RECT {
                    left: r.left + s(16),
                    top: r.top + s(7),
                    right: r.right - s(16),
                    bottom: r.top + s(29),
                };
                theme::text(dc, &st.titles[k], &t, f.bold, pal.ink, 0);
                let h = RECT {
                    top: r.top + s(29),
                    bottom: r.top + s(48),
                    ..t
                };
                theme::text(dc, &st.hints[k], &h, f.small, pal.dim, 0);
            }
            Item::Same => {
                let bx = RECT {
                    left: r.left + s(2),
                    top: r.top + (r.bottom - r.top - s(18)) / 2,
                    right: r.left + s(2) + s(18),
                    bottom: r.top + (r.bottom - r.top - s(18)) / 2 + s(18),
                };
                if st.same {
                    let fill = if pal.hc { pal.primary_bg } else { pal.accent };
                    g.round(&bx, s(4), Some(fill), None);
                    g.tick(bx.left, bx.top, s(18), pal.primary_fg);
                } else {
                    let fill = if hot { pal.btn_hot } else { pal.card };
                    g.round(&bx, s(4), Some(fill), Some(pal.btn_line));
                }
                if focus {
                    theme::focus_ring(g, pal, &bx, s(4));
                }
                let t = RECT {
                    left: bx.right + s(10),
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                };
                theme::text(dc, &st.same_label, &t, f.lead, pal.ink, 0);
            }
            Item::Cancel => {
                theme::button(
g,
                    pal,
                    f,
                    &r,
                    &st.cancel_label,
                    theme::Kind::Primary,
                    theme::BtnState {
                        hot,
                        focus: st.picks.focus == i,
                        enabled: true,
                    },
                );
            }
        }
        out.push(r);
    }
    st.picks.rects = out;
}

/// Activates the focused (or clicked) item: an option answers, the box
/// toggles, Cancel cancels.
fn activate(st: &mut State, i: usize) {
    let once = |a| Reply {
        answer: a,
        remember: false,
    };
    let Some(item) = st.items.get(i).copied() else {
        return;
    };
    let remember = st.same;
    st.reply = Some(match item {
        Item::Replace => Reply {
            answer: ConflictAnswer::Replace,
            remember,
        },
        Item::KeepBoth => Reply {
            answer: ConflictAnswer::KeepBoth,
            remember,
        },
        Item::Skip => Reply {
            answer: ConflictAnswer::Skip,
            remember,
        },
        Item::Same => {
            st.same = !st.same;
            return;
        }
        Item::Cancel => once(ConflictAnswer::Cancel),
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(state) = shell::window_state::<State>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    shell::choice_proc(
        (hwnd, msg, wp, lp),
        state,
        |st| &mut st.picks,
        || paint(hwnd, state),
        || state.borrow_mut().reply = Some(Reply::once(ConflictAnswer::Cancel)),
        |i| activate(&mut state.borrow_mut(), i),
    )
}
