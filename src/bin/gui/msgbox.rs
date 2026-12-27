//! Message boxes in the program's own form (the system MessageBox ignores the
//! theme): the status shape, the text, and OK or Yes/No.
use crate::appwin;
use crate::draw::{self, Shape};
use crate::shell;
use crate::theme;
use core::cell::RefCell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "RawFSManagerMessage";

struct State {
    shape: Shape,
    text: String,
    /// Caption of every button: OK, or Yes and No.
    labels: Vec<String>,
    picks: shell::Picks,
    answer: Option<bool>,
}

/// A message with a single OK button.
pub fn info(shape: Shape, text: &str) {
    if show(shape, text, vec![appwin::tr("ui.ok")]).is_none() {
        crate::util::msgbox(text, MB_ICONWARNING);
    }
}

/// A warning with Yes and No; No is the default.
pub fn confirm(text: &str) -> bool {
    let labels = vec![appwin::tr("ui.yes"), appwin::tr("ui.no")];
    show(Shape::Warn, text, labels).unwrap_or(false)
}

/// Runs the box until it is answered; `None` when it could not be created.
fn show(shape: Shape, text: &str, labels: Vec<String>) -> Option<bool> {
    theme::tips_hide();
    let state = Box::new(RefCell::new(State {
        shape,
        text: text.to_string(),
        picks: shell::Picks { focus: labels.len().saturating_sub(1), ..Default::default() },
        labels,
        answer: None,
    }));
    // SAFETY: Win32 calls on the window made here; `shell::bind` ties the
    // pointer to `state` to the window's life.
    unsafe {
        let owner = appwin::main_hwnd();
        // WS_POPUP | WS_CAPTION | WS_SYSMENU; the height follows the wrapped text.
        let wd = theme::s(480);
        let (hwnd, window) = shell::open_card((CLASS, Some(proc)), rawfscore::APP_NAME, 0, wd, owner, &state, |hwnd| {
            let th = theme::with_dc(hwnd, |dc| text_height(dc, text, wd - theme::s(82)));
            theme::s(20) + th.max(theme::s(28)) + theme::s(20) + theme::s(48)
        })?;
        shell::run_modal(hwnd, owner, hwnd, || state.borrow().answer.is_none(), |_| false);
        drop(window);
    }
    let answer = state.borrow().answer;
    Some(answer.unwrap_or(false))
}

fn text_height(dc: HDC, text: &str, width: i32) -> i32 {
    let f = theme::shared();
    let blank = theme::measure(dc, "A", f.lead, None).1;
    let parts: Vec<i32> = text
        .split("\n\n")
        .map(|b| {
            let (b, warning) = block(b);
            theme::measure(dc, b, if warning { f.bold } else { f.lead }, Some(width)).1
        })
        .collect();
    parts.iter().sum::<i32>() + blank * (parts.len() as i32 - 1)
}

/// A paragraph that starts with U+0001 is a warning: the mark is taken off
/// and the paragraph stands out.
fn block(b: &str) -> (&str, bool) {
    match b.strip_prefix('\u{1}') {
        Some(rest) => (rest, true),
        None => (b, false),
    }
}

/// The paragraphs of `text` (blank line apart), one under the other.
fn draw_text(dc: HDC, text: &str, area: &RECT, pal: &theme::Pal) {
    let f = theme::shared();
    let blank = theme::measure(dc, "A", f.lead, None).1;
    let mut y = area.top;
    for b in text.split("\n\n") {
        let (b, warning) = block(b);
        let (font, color) = if warning { (f.bold, pal.tone(Shape::Err).1) } else { (f.lead, pal.ink) };
        let h = theme::measure(dc, b, font, Some(area.right - area.left)).1;
        let r = RECT { left: area.left, top: y, right: area.right, bottom: y + h };
        theme::paragraph(dc, b, &r, font, color);
        y += h + blank;
    }
}

fn paint(hwnd: HWND, state: &RefCell<State>) {
    shell::paint_page(hwnd, |dc, g, pal, f, rc| {
        let mut st = state.borrow_mut();
        draw::shape(dc, st.shape, theme::s(20), theme::s(20), theme::s(28));
        let tr = RECT {
            left: theme::s(62),
            top: theme::s(22),
            right: rc.right - theme::s(20),
            bottom: rc.bottom - theme::s(56),
        };
        draw_text(dc, &st.text, &tr, &pal);
        // The buttons, right-aligned, the first one leftmost, as wide as
        // their labels need.
        let spec: Vec<(theme::Kind, &str)> = st
            .labels
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let kind = if i == 0 {
                    theme::Kind::Primary
                } else {
                    theme::Kind::Secondary
                };
                (kind, l.as_str())
            })
            .collect();
        let rects = theme::button_row(
            &spec,
            theme::s(110),
            rc.right - theme::s(16),
            rc.right - theme::s(32),
            rc.bottom - theme::s(48),
            rc.bottom - theme::s(14),
        );
        for (i, (label, r)) in st.labels.iter().zip(&rects).enumerate() {
            let kind = spec[i].0;
            theme::button(
                &g,
                &pal,
                &f,
                r,
                label,
                kind,
                theme::BtnState {
                    hot: st.picks.hot == Some(i),
                    focus: st.picks.focus == i,
                    enabled: true,
                },
            );
        }
        st.picks.rects = rects;
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(state) = shell::window_state::<State>(hwnd) else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    // The button that answers `true` is the first one (OK or Yes).
    shell::choice_proc(
        (hwnd, msg, wp, lp),
        state,
        |st| &mut st.picks,
        || paint(hwnd, state),
        || state.borrow_mut().answer = Some(false),
        |i| state.borrow_mut().answer = Some(i == 0),
    )
}
