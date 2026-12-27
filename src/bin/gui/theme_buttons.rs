//! The painted buttons and switches.
use super::*;

/// How a button looks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The main action of the page: a solid accent fill.
    Primary,
    /// A normal action: card fill, 1 px outline.
    Secondary,
    /// A destructive action: the red of the error tone, also when hot.
    Danger,
}

thread_local! {
    static KEYBOARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the last input was the keyboard (Tab, arrows): only then is the
/// focus ring drawn.
pub fn keyboard_used() -> bool {
    KEYBOARD.with(std::cell::Cell::get)
}

/// Notes the input of a message: Tab or an arrow turns the focus ring on, a
/// mouse click turns it off. Returns true when the state changed.
pub fn note_input(msg: u32, wparam: usize) -> bool {
    let now = match msg {
        WM_KEYDOWN if matches!(wparam as u16, 0x09 | 0x25..=0x28) => true,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => false,
        _ => return false,
    };
    KEYBOARD.with(|k| k.replace(now)) != now
}

/// The state of a button: the pointer over it, the keyboard focus, and
/// whether it can be pressed.
#[derive(Clone, Copy)]
pub struct BtnState {
    pub hot: bool,
    pub focus: bool,
    pub enabled: bool,
}

/// The label font of a button kind (the same for measuring and drawing).
pub fn button_font(f: &Fonts, kind: Kind) -> HFONT {
    match kind {
        Kind::Primary | Kind::Danger => f.name,
        Kind::Secondary => f.lead,
    }
}

/// A color (0xRRGGBB) with each channel scaled to `pct` percent.
pub(super) fn shade(c: u32, pct: u32) -> u32 {
    let ch = |shift: u32| (((c >> shift) & 0xFF) * pct / 100).min(0xFF) << shift;
    ch(16) | ch(8) | ch(0)
}

/// The 2 px keyboard ring around `r`.
pub fn focus_ring(g: &Gfx, pal: &Pal, r: &RECT, rad: i32) {
    for d in [s(2), s(3)] {
        g.round(&grown(r, d), rad + d, None, Some(pal.ink));
    }
}

/// A button: 6 px corners, an accent fill for the main action, a 1 px
/// outline for the others; the keyboard focus is a second outline inside.
pub fn button(g: &Gfx, pal: &Pal, f: &Fonts, r: &RECT, label: &str, kind: Kind, st: BtnState) {
    let dc = g.dc();
    let rad = s(6);
    let red = pal.tone(Shape::Err).1;
    let fg = match kind {
        Kind::Primary | Kind::Danger => pal.primary_fg,
        Kind::Secondary => pal.ink,
    };
    let fg = if st.enabled { fg } else { pal.dim };
    if pal.hc {
        let (fill, line) = match kind {
            Kind::Primary | Kind::Danger => (pal.primary_bg, None),
            Kind::Secondary => (pal.card, Some(pal.btn_line)),
        };
        g.round(r, rad, Some(fill), line);
    } else if !st.enabled && matches!(kind, Kind::Primary | Kind::Danger) {
        g.round(r, rad, Some(pal.btn_off), Some(pal.btn_off_line));
    } else {
        match kind {
            Kind::Primary => {
                let fill = if st.hot && st.enabled {
                    pal.primary_hot
                } else {
                    pal.primary_bg
                };
                g.round(r, rad, Some(fill), None);
            }
            Kind::Danger => {
                // Hovered, the red goes darker (as the blue of the main
                // button does), so it shows that it answers the pointer.
                let fill = if st.hot && st.enabled {
                    shade(red, 80)
                } else {
                    red
                };
                g.round(r, rad, Some(fill), None);
            }
            Kind::Secondary => {
                let fill = if !st.enabled {
                    pal.btn_off
                } else if st.hot {
                    pal.btn_hot
                } else {
                    pal.card
                };
                g.round(
                    r,
                    rad,
                    Some(fill),
                    Some(if st.enabled {
                        pal.btn_line
                    } else {
                        pal.btn_off_line
                    }),
                );
            }
        }
    }
    // The keyboard focus: a 2 px ring outside the button, only after the
    // person has used the keyboard (not on opening, hovering or clicking).
    if st.focus && st.enabled && keyboard_used() {
        focus_ring(g, pal, r, rad);
    }
    let font = button_font(f, kind);
    text(dc, label, r, font, fg, DT_CENTER);
}

/// Runs `f` with a device context of `hwnd` (null: the screen), taken and
/// given back around it; for measuring text outside a paint.
pub fn with_dc<T>(hwnd: HWND, f: impl FnOnce(HDC) -> T) -> T {
    // SAFETY: the device context is taken and given back inside this block.
    unsafe {
        let dc = GetDC(hwnd);
        let out = f(dc);
        ReleaseDC(hwnd, dc);
        out
    }
}

/// The width a button of `kind` needs for `label`, measured in its font:
/// the text plus the padding, at least `min` (scaled pixels) and at most a
/// few hundred (a label wider than that is cut and shown whole in a tip).
pub fn button_fit(label: &str, kind: Kind, min: i32) -> i32 {
    let f = shared();
    let tw = with_dc(null_mut(), |dc| measure(dc, label, button_font(&f, kind), None).0);
    rawfscore::i18n_layout::button_width(tw, s(18), min, s(360))
}

/// The rectangles of a row of buttons that ends at `right` (in the order
/// given, the first one leftmost), `top` to `bottom`: each as wide as its
/// label needs (`min` at least), `s(8)` apart, and the row never wider than
/// `avail`: when it would be, the buttons shrink and cut their label.
pub fn button_row(
    buttons: &[(Kind, &str)],
    min: i32,
    right: i32,
    avail: i32,
    top: i32,
    bottom: i32,
) -> Vec<RECT> {
    let gap = s(8);
    let natural: Vec<i32> = buttons
        .iter()
        .map(|(kind, label)| button_fit(label, *kind, min))
        .collect();
    let floors = vec![s(56); buttons.len()];
    let widths = rawfscore::i18n_layout::shrink_row(&natural, &floors, avail, gap);
    let mut rects = vec![
        RECT {
            left: 0,
            top,
            right: 0,
            bottom
        };
        widths.len()
    ];
    let mut edge = right;
    for (i, wd) in widths.iter().enumerate().rev() {
        rects[i].right = edge;
        rects[i].left = edge - wd;
        edge -= wd + gap;
    }
    rects
}

/// A toggle switch (the settings cards): a rounded track with a knob, the
/// accent color when on. Returns its full width (track + label is the
/// caller's).
pub fn switch(g: &Gfx, pal: &Pal, x: i32, cy: i32, on: bool, enabled: bool) -> i32 {
    let h = s(20);
    let wd = s(40);
    let y = cy - h / 2;
    let r = RECT {
        left: x,
        top: y,
        right: x + wd,
        bottom: y + h,
    };
    if pal.hc {
        g.round(
            &r,
            h / 2,
            Some(if on { pal.primary_bg } else { pal.card }),
            Some(pal.btn_line),
        );
    } else if !enabled {
        g.round(&r, h / 2, Some(pal.btn_off), Some(pal.btn_off_line));
    } else if on {
        g.round(&r, h / 2, Some(pal.accent), None);
    } else {
        g.round(&r, h / 2, Some(pal.card), Some(pal.btn_line));
    }
    let d = h - s(6);
    let kx = if on { x + wd - s(3) - d } else { x + s(3) };
    g.circle(
        &RECT {
            left: kx,
            top: y + s(3),
            right: kx + d,
            bottom: y + s(3) + d,
        },
        if pal.hc || (enabled && on) {
            pal.primary_fg
        } else {
            pal.dim
        },
    );
    wd
}
