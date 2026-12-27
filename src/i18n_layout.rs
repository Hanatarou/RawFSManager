//! Right-to-left layout and the width of text, without Windows: the GUI asks
//! these pure functions, so the rules are tested here.
//!
//! # How the interface is mirrored
//!
//! The GUI is painted by hand with GDI and lays every window out in its own
//! client coordinates. A right-to-left language does not change that layout
//! code: Windows mirrors the coordinate system instead.
//!
//! * Every window gets `WS_EX_LAYOUTRTL` (the process default layout is set
//!   with `SetProcessDefaultLayout`, so popups, tips, message boxes and the
//!   common dialogs follow; children inherit from their parent; the windows
//!   that exist when the language changes are switched by hand). Client x
//!   then grows from the right edge: what the code calls "left" is drawn at
//!   the right, mouse messages arrive in the same mirrored coordinates, and
//!   `ScreenToClient` / `ClientToScreen` convert between the two. Drawing
//!   and hit-testing therefore stay consistent by construction: they use the
//!   same rectangles in the same coordinate system.
//! * Every drawing surface made by the program (the back buffer of a paint,
//!   the scratch bitmaps of a status shape) gets the same layout as the
//!   window DC it will be copied to (`SetLayout`), so a copy does not flip
//!   the picture. GDI+ is not told to mirror: it draws into a scratch bitmap
//!   with a plain layout and the result is copied through the mirrored DC.
//! * Text is drawn with `DT_RTLREADING` (base direction right to left, so
//!   Arabic with Latin words in it reads right) except identifiers (paths,
//!   program names), which keep their own direction. `DT_LEFT` in a mirrored
//!   DC means "at the start of the reading direction", which is the right
//!   edge, so alignments follow with no change to the callers.
//! * Where the program works in screen coordinates (where a menu or a tip
//!   opens, which side a list opens to) the functions below mirror them.
//!
//! # Width of text
//!
//! Translations are longer than English (German, Indic scripts, Thai,
//! Vietnamese stack marks and make lines taller). A control sized for the
//! English word measures its text instead: `button_width` and `shrink_row`
//! decide the widths from measured pixels, and what still does not fit is
//! cut with an ellipsis (on a cluster boundary, see `i18n_text`) and shown
//! whole in a tooltip.

/// `SetLayout`: right to left.
pub const LAYOUT_RTL: u32 = 1;
/// `SetLayout`: keep bitmaps unflipped when copying (images, icons).
pub const LAYOUT_BITMAPORIENTATIONPRESERVED: u32 = 8;
/// Extended window style: mirrored layout.
pub const WS_EX_LAYOUTRTL: u32 = 0x0040_0000;
/// `DrawText`: right-to-left base direction.
pub const DT_RTLREADING: u32 = 0x0002_0000;
/// `MessageBox`: right-to-left reading order.
pub const MB_RTLREADING: u32 = 0x0010_0000;
/// `MessageBox`: text right aligned.
pub const MB_RIGHT: u32 = 0x0008_0000;
/// Virtual key codes of the arrows.
pub const VK_LEFT: u16 = 0x25;
/// See `VK_LEFT`.
pub const VK_RIGHT: u16 = 0x27;

/// A rectangle in pixels, `right` and `bottom` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left edge.
    pub left: i32,
    /// Top edge.
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl Rect {
    /// A rectangle from its four edges.
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Whether the point is inside (right and bottom edges excluded).
    #[cfg(test)]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// Width.
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    /// Whether the two rectangles share a pixel.
    #[cfg(test)]
    pub fn overlaps(&self, o: &Rect) -> bool {
        self.left < o.right && o.left < self.right && self.top < o.bottom && o.top < self.bottom
    }
}

/// The pixel column `x` of an area `width` pixels wide, seen in the mirror
/// (the pixel `x` covers `[x, x + 1)`, so it lands on `width - 1 - x`).
#[cfg(test)]
fn mirror_x(x: i32, width: i32) -> i32 {
    width - 1 - x
}

/// The span `[left, right)` of an area `width` pixels wide, seen in the
/// mirror: `[width - right, width - left)`.
#[cfg(test)]
fn mirror_span(left: i32, right: i32, width: i32) -> (i32, i32) {
    (width - right, width - left)
}

/// A rectangle of an area `width` pixels wide, seen in the mirror.
#[cfg(test)]
fn mirror_rect(r: Rect, width: i32) -> Rect {
    let (left, right) = mirror_span(r.left, r.right, width);
    Rect { left, right, ..r }
}

/// The extended style of a window with the mirrored layout on or off.
pub fn ex_style(ex: u32, rtl: bool) -> u32 {
    if rtl {
        ex | WS_EX_LAYOUTRTL
    } else {
        ex & !WS_EX_LAYOUTRTL
    }
}

/// The `DrawText` flags of a text: right-to-left reading when the language
/// is and the text is not an identifier.
pub fn draw_flags(flags: u32, rtl: bool, identifier: bool) -> u32 {
    if rtl && !identifier {
        flags | DT_RTLREADING
    } else {
        flags
    }
}

/// The `MessageBox` flags for the language.
pub fn message_box_flags(flags: u32, rtl: bool) -> u32 {
    if rtl {
        flags | MB_RTLREADING | MB_RIGHT
    } else {
        flags
    }
}

/// `x` moved so that `width` stays inside the work area (its left edge wins).
fn clamp_left(x: i32, width: i32, wa_left: i32, wa_right: i32) -> i32 {
    x.min(wa_right - width).max(wa_left)
}

/// Where a popup menu of `width` starts (screen x) when it is opened at the
/// anchor `x`: to the right of the anchor, or to the left of it when the
/// layout is mirrored (the anchor is the start edge of the control in the
/// reading direction). Kept inside the work area `[wa_left, wa_right)`; a
/// work area narrower than the menu keeps its left edge.
pub fn popup_left(x: i32, width: i32, wa_left: i32, wa_right: i32, rtl: bool) -> i32 {
    let left = if rtl { x - width } else { x };
    clamp_left(left, width, wa_left, wa_right)
}

/// Where a list that opens beside a menu starts (screen x). It goes to the
/// side the layout reads towards (right, or left when mirrored) and to the
/// other side when there is no room. `overlap` is how far it covers the
/// menu.
pub fn sublist_left(
    menu_left: i32,
    menu_right: i32,
    width: i32,
    overlap: i32,
    wa_left: i32,
    wa_right: i32,
    rtl: bool,
) -> i32 {
    let right_side = menu_right - overlap;
    let left_side = menu_left + overlap - width;
    let (first, second) = if rtl {
        (left_side, right_side)
    } else {
        (right_side, left_side)
    };
    let fits = |x: i32| x >= wa_left && x + width <= wa_right;
    let x = if fits(first) { first } else { second };
    clamp_left(x, width, wa_left, wa_right)
}

/// Where a tooltip of `width` starts (screen x) for a pointer at `x`: after
/// the pointer in the reading direction, so it does not cover what the
/// reader just read.
pub fn tip_left(x: i32, width: i32, gap: i32, wa_left: i32, wa_right: i32, rtl: bool) -> i32 {
    let left = if rtl { x - gap - width } else { x + gap };
    clamp_left(left, width, wa_left, wa_right)
}

/// A screen x as the client x of a window of the screen span
/// `[win_left, win_right)`, as a window whose layout is mirrored counts it
/// (from the right edge).
pub fn client_x(screen_x: i32, win_left: i32, win_right: i32, rtl: bool) -> i32 {
    if rtl {
        win_right - 1 - screen_x
    } else {
        screen_x - win_left
    }
}

/// The key that opens a list of a menu, and the one that closes it.
pub fn list_keys(rtl: bool) -> (u16, u16) {
    if rtl {
        (VK_LEFT, VK_RIGHT)
    } else {
        (VK_RIGHT, VK_LEFT)
    }
}

/// The mark of an item that opens a list.
pub fn list_mark(rtl: bool) -> &'static str {
    if rtl { "<" } else { ">" }
}

/// Width of a button: the measured label plus the padding, at least `min`
/// and at most `max` (`max` wins when the two disagree; a label that still
/// does not fit is cut with an ellipsis and shown whole in a tooltip).
pub fn button_width(label_w: i32, pad: i32, min: i32, max: i32) -> i32 {
    (label_w + 2 * pad).max(min).min(max.max(0))
}

/// The widths of a row of items that sit side by side, `gap` apart, in
/// `avail` pixels: each gets the width it wants (`natural`) when they all
/// fit; otherwise the surplus of each over its minimum (`min`) shrinks in
/// proportion until the row fits, never below the minimum. When even the
/// minimums do not fit they are returned as they are (the caller cuts).
pub fn shrink_row(natural: &[i32], min: &[i32], avail: i32, gap: i32) -> Vec<i32> {
    let n = natural.len().min(min.len());
    let wants: Vec<i32> = (0..n).map(|i| natural[i].max(min[i])).collect();
    let gaps = gap * (n as i32 - 1).max(0);
    let total: i32 = wants.iter().sum::<i32>() + gaps;
    if total <= avail {
        return wants;
    }
    let floor: i32 = min[..n].iter().sum::<i32>() + gaps;
    if floor >= avail {
        return min[..n].to_vec();
    }
    let surplus: i32 = (0..n).map(|i| wants[i] - min[i]).sum();
    // The room that is left over the minimums, shared by the surplus.
    let room = avail - floor;
    let mut out: Vec<i32> = min[..n].to_vec();
    let mut given = 0;
    for i in 0..n {
        let share = if surplus == 0 {
            0
        } else {
            ((wants[i] - min[i]) as i64 * room as i64 / surplus as i64) as i32
        };
        out[i] += share;
        given += share;
    }
    // The pixels lost to the division go to the first items that can take them.
    let mut left = room - given;
    for i in 0..n {
        if left == 0 {
            break;
        }
        if out[i] < wants[i] {
            out[i] += 1;
            left -= 1;
        }
    }
    out
}

/// The widths of the columns of a table `total` pixels wide: shared by
/// `weights` (the design of the table), except that a column is never
/// narrower than its minimum (the width of its header, say); the room that
/// takes comes from the columns that have more than their minimum, in
/// proportion to it. The widths add up to `total`, or are the minimums when
/// those alone are wider (the table then scrolls or cuts).
pub fn column_widths(total: i32, weights: &[i32], mins: &[i32]) -> Vec<i32> {
    let n = weights.len().min(mins.len());
    if n == 0 {
        return Vec::new();
    }
    let total = total.max(0);
    let sum: i64 = weights[..n].iter().map(|&w| i64::from(w.max(1))).sum();
    let mut out: Vec<i32> = weights[..n]
        .iter()
        .map(|&w| (i64::from(total) * i64::from(w.max(1)) / sum) as i32)
        .collect();
    // The pixels lost to the division go to the last column.
    let given: i32 = out.iter().sum();
    out[n - 1] += total - given;
    let floor: i32 = mins[..n].iter().sum();
    if floor >= total {
        return mins[..n].to_vec();
    }
    let missing: i32 = (0..n).map(|i| (mins[i] - out[i]).max(0)).sum();
    if missing == 0 {
        return out;
    }
    let spare: i64 = (0..n).map(|i| i64::from((out[i] - mins[i]).max(0))).sum();
    let mut taken = 0;
    for i in 0..n {
        if out[i] > mins[i] {
            let give = (i64::from(missing) * i64::from(out[i] - mins[i]) / spare) as i32;
            out[i] -= give;
            taken += give;
        }
    }
    // What the division left over comes from the first column that has it.
    let mut rest = missing - taken;
    for i in 0..n {
        if rest == 0 {
            break;
        }
        let can = (out[i] - mins[i]).max(0).min(rest);
        out[i] -= can;
        rest -= can;
    }
    for i in 0..n {
        out[i] = out[i].max(mins[i]);
    }
    out
}

/// Where the items of a list go when the list may need several columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stacked {
    /// How many columns the list takes (at least one).
    pub columns: i32,
    /// The height of the tallest column, padding included.
    pub height: i32,
    /// For each item: its column and the top of it in that column.
    pub cells: Vec<(i32, i32)>,
}

/// Stacks items of the given heights one under the other, `pad` from the
/// top; a new column starts when the next item would take the column past
/// `max_h` (the first item of a column always stays in it). A list that fits
/// is one column.
pub fn stack_columns(heights: &[i32], max_h: i32, pad: i32) -> Stacked {
    let limit = (max_h - 2 * pad).max(1);
    let (mut col, mut top, mut tallest) = (0, pad, pad);
    let mut cells = Vec::with_capacity(heights.len());
    for &h in heights {
        if top > pad && top + h > limit + pad {
            col += 1;
            top = pad;
        }
        cells.push((col, top));
        top += h;
        tallest = tallest.max(top);
    }
    Stacked {
        columns: col + 1,
        height: tallest + pad,
        cells,
    }
}

/// The panes of the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panes {
    /// The header.
    pub top: Rect,
    /// The status bar.
    pub status: Rect,
    /// The start page (no volume open).
    pub start: Option<Rect>,
    /// A page of the settings or the help.
    pub pages: Option<Rect>,
    /// The file list.
    pub files: Option<Rect>,
    /// The preview next to the file list.
    pub preview: Option<Rect>,
    /// The log under them.
    pub log: Option<Rect>,
}

/// What the layout of the main window depends on.
#[derive(Debug, Clone, Copy)]
pub struct PaneInput {
    /// Client width.
    pub width: i32,
    /// Client height.
    pub height: i32,
    /// Height of the header.
    pub top_h: i32,
    /// Height of the status bar.
    pub status_h: i32,
    /// Gap between panes (and the margin around them).
    pub gap: i32,
    /// Smallest log height.
    pub min_log_h: i32,
    /// Smallest preview width.
    pub min_prev_w: i32,
    /// The Explorer page is the current one.
    pub explorer: bool,
    /// A volume is open.
    pub opened: bool,
    /// The log is on.
    pub show_log: bool,
    /// The preview is on.
    pub show_preview: bool,
}

/// Lays the panes of the main window out (client coordinates, in the
/// reading direction: the file list comes first and the preview after it,
/// which a mirrored window shows right to left).
pub fn panes(i: &PaneInput) -> Panes {
    let body_h = (i.height - i.top_h - i.status_h - i.gap).max(0);
    let body_w = (i.width - 2 * i.gap).max(0);
    let files = i.explorer && i.opened;
    let log = files && i.show_log;
    let preview = files && i.show_preview;
    let log_h = if log {
        // never more than the body: the panel would cover the header
        (body_h * 24 / 100).max(i.min_log_h).min(body_h)
    } else {
        0
    };
    let upper_h = (body_h - log_h - if log { i.gap } else { 0 }).max(0);
    let prev_w = if preview {
        (body_w * 36 / 100).max(i.min_prev_w).min(body_w.max(0))
    } else {
        0
    };
    let files_w = body_w - prev_w - if preview { i.gap } else { 0 };
    let at = |x: i32, y: i32, w: i32, h: i32| Rect::new(x, y, x + w.max(0), y + h.max(0));
    Panes {
        top: at(0, 0, i.width, i.top_h),
        status: at(0, (i.height - i.status_h).max(0), i.width, i.status_h),
        start: (i.explorer && !i.opened).then(|| at(i.gap, i.top_h, body_w, body_h)),
        pages: (!i.explorer).then(|| at(i.gap, i.top_h, body_w, body_h)),
        files: files.then(|| at(i.gap, i.top_h, files_w, upper_h)),
        preview: preview.then(|| at(i.gap + files_w + i.gap, i.top_h, prev_w, upper_h)),
        log: log.then(|| at(i.gap, i.top_h + body_h - log_h, body_w, log_h)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirroring_is_an_involution_and_keeps_widths() {
        for width in [1, 2, 7, 640, 1001] {
            for x in 0..width.min(50) {
                assert_eq!(mirror_x(mirror_x(x, width), width), x);
                assert!((0..width).contains(&mirror_x(x, width)));
            }
            for (l, r) in [(0, width), (0, 1), (width / 3, width / 2 + 1)] {
                let (ml, mr) = mirror_span(l, r, width);
                assert_eq!(mr - ml, r - l);
                assert_eq!(mirror_span(ml, mr, width), (l, r));
            }
        }
        let r = Rect::new(10, 3, 30, 9);
        let m = mirror_rect(r, 100);
        assert_eq!(m, Rect::new(70, 3, 90, 9));
        assert_eq!(mirror_rect(m, 100), r);
    }

    /// What is drawn at a pixel is what a click there hits: a pixel of a
    /// rectangle drawn mirrored is inside the mirrored rectangle, and only
    /// then.
    #[test]
    fn hit_testing_follows_the_drawing() {
        let width = 200;
        let rects = [
            Rect::new(0, 0, 50, 10),
            Rect::new(60, 0, 140, 10),
            Rect::new(150, 0, 200, 10),
        ];
        for r in rects {
            let drawn = mirror_rect(r, width);
            for x in 0..width {
                // The click arrives mirrored back into the logical x the
                // layout code works in.
                let logical = mirror_x(x, width);
                assert_eq!(r.contains(logical, 5), drawn.contains(x, 5), "x={x}");
            }
        }
    }

    #[test]
    fn style_and_text_flags() {
        assert_eq!(ex_style(0, true), WS_EX_LAYOUTRTL);
        assert_eq!(ex_style(0x88 | WS_EX_LAYOUTRTL, false), 0x88);
        assert_eq!(ex_style(0x88, false), 0x88);
        assert_eq!(draw_flags(1, true, false), 1 | DT_RTLREADING);
        assert_eq!(draw_flags(1, true, true), 1);
        assert_eq!(draw_flags(1, false, false), 1);
        assert_eq!(message_box_flags(0x10, false), 0x10);
        assert_eq!(message_box_flags(0x10, true), 0x10 | MB_RTLREADING | MB_RIGHT);
        assert_eq!(list_keys(false), (VK_RIGHT, VK_LEFT));
        assert_eq!(list_keys(true), (VK_LEFT, VK_RIGHT));
        assert_eq!(list_mark(false), ">");
        assert_eq!(list_mark(true), "<");
    }

    #[test]
    fn popups_open_towards_the_reading_direction_and_stay_on_screen() {
        // Work area 0..1000.
        assert_eq!(popup_left(100, 200, 0, 1000, false), 100);
        assert_eq!(popup_left(100, 200, 0, 1000, true), 0);
        assert_eq!(popup_left(500, 200, 0, 1000, true), 300);
        assert_eq!(popup_left(950, 200, 0, 1000, false), 800);
        assert_eq!(popup_left(50, 200, 0, 1000, true), 0);
        // Narrower than the menu: the left edge of the work area.
        assert_eq!(popup_left(10, 300, 0, 200, false), 0);
        // The sub list: right side first, left when there is no room; the
        // other way round when mirrored.
        assert_eq!(sublist_left(100, 300, 150, 4, 0, 1000, false), 296);
        // Mirrored, the left side has no room here: the right one.
        assert_eq!(sublist_left(100, 300, 150, 4, 0, 1000, true), 296);
        assert_eq!(sublist_left(400, 600, 150, 4, 0, 1000, true), 254);
        assert_eq!(sublist_left(800, 950, 150, 4, 0, 1000, false), 800 + 4 - 150);
        assert_eq!(sublist_left(20, 170, 150, 4, 0, 1000, true), 166);
        for rtl in [false, true] {
            for menu_l in [0, 10, 400, 760, 850] {
                let x = sublist_left(menu_l, menu_l + 150, 150, 4, 0, 1000, rtl);
                assert!(x >= 0 && x + 150 <= 1000, "{rtl} {menu_l} -> {x}");
            }
        }
        assert_eq!(tip_left(100, 80, 12, 0, 1000, false), 112);
        assert_eq!(tip_left(100, 80, 12, 0, 1000, true), 8);
        assert_eq!(tip_left(10, 80, 12, 0, 1000, true), 0);
        assert_eq!(tip_left(990, 80, 12, 0, 1000, false), 920);
    }

    #[test]
    fn screen_to_client_follows_the_layout() {
        // A window at screen 100..300.
        assert_eq!(client_x(100, 100, 300, false), 0);
        assert_eq!(client_x(150, 100, 300, false), 50);
        // Mirrored: client x grows from the right edge.
        assert_eq!(client_x(299, 100, 300, true), 0);
        assert_eq!(client_x(250, 100, 300, true), 49);
        // Round trip through the mirror of the window.
        for sx in 100..300 {
            let c = client_x(sx, 100, 300, true);
            assert_eq!(mirror_x(c, 200), sx - 100);
        }
    }

    #[test]
    fn button_width_measures_the_label() {
        assert_eq!(button_width(40, 16, 100, 400), 100);
        assert_eq!(button_width(120, 16, 100, 400), 152);
        assert_eq!(button_width(500, 16, 100, 400), 400);
        // Indic text is wider than the English word the minimum was made for.
        assert!(button_width(180, 16, 110, 400) > 110);
        assert_eq!(button_width(10, 5, 0, -3), 0);
    }

    #[test]
    fn rows_shrink_in_proportion_and_never_below_the_minimum() {
        // Everything fits: natural widths.
        assert_eq!(shrink_row(&[100, 80], &[40, 40], 400, 10), [100, 80]);
        // A minimum above the natural width wins.
        assert_eq!(shrink_row(&[20, 80], &[40, 40], 400, 10), [40, 80]);
        // Too wide: the surplus shrinks, the row fills the room exactly.
        let out = shrink_row(&[200, 100, 100], &[50, 50, 50], 300, 10);
        assert_eq!(out.iter().sum::<i32>() + 20, 300);
        assert!(out.iter().zip([50, 50, 50]).all(|(o, m)| *o >= m));
        assert!(out[0] > out[1]);
        // Not even the minimums fit: they are kept.
        assert_eq!(shrink_row(&[200, 100], &[80, 80], 100, 10), [80, 80]);
        assert!(shrink_row(&[], &[], 100, 10).is_empty());
        // Whatever the input, the row never grows past the room when the
        // minimums fit.
        for avail in 0..400 {
            let natural = [137, 59, 220, 31];
            let min = [30, 20, 40, 31];
            let out = shrink_row(&natural, &min, avail, 6);
            let floor: i32 = min.iter().sum::<i32>() + 18;
            let total: i32 = out.iter().sum::<i32>() + 18;
            let want: i32 = natural.iter().sum::<i32>() + 18;
            if avail >= want {
                assert_eq!(out, natural, "{avail}");
            } else if avail >= floor {
                assert_eq!(total, avail, "{avail}");
            } else {
                assert_eq!(out, min);
            }
            assert!(out.iter().zip(min).all(|(o, m)| *o >= m));
        }
    }

    #[test]
    fn columns_keep_their_minimum_and_fill_the_table() {
        let weights = [420, 130, 240, 180];
        // Plenty of room: the design.
        let wide = column_widths(970, &weights, &[100, 60, 60, 60]);
        assert_eq!(wide.iter().sum::<i32>(), 970);
        assert_eq!(wide, [420, 130, 240, 180]);
        // A long header in the second column: it grows, the others give.
        let out = column_widths(970, &weights, &[100, 200, 60, 60]);
        assert_eq!(out.iter().sum::<i32>(), 970);
        assert!(out[1] >= 200);
        assert!(out[0] < 420 && out[2] < 240);
        // Whatever the width, the minimums hold and the sum is exact when
        // the minimums fit.
        let mins = [150, 110, 90, 120];
        for total in 0..1500 {
            let out = column_widths(total, &weights, &mins);
            assert!(out.iter().zip(mins).all(|(o, m)| *o >= m), "{total}: {out:?}");
            if total >= mins.iter().sum::<i32>() {
                assert_eq!(out.iter().sum::<i32>(), total, "{total}");
            } else {
                assert_eq!(out, mins);
            }
        }
        assert!(column_widths(100, &[], &[]).is_empty());
    }

    #[test]
    fn a_long_list_goes_in_columns_that_fit_the_screen() {
        // 26 items of 32 px on a 600 px screen.
        let heights = vec![32; 26];
        let one = stack_columns(&heights, 2000, 6);
        assert_eq!(one.columns, 1);
        assert_eq!(one.height, 6 + 26 * 32 + 6);
        let many = stack_columns(&heights, 600, 6);
        assert!(many.columns >= 2, "{many:?}");
        assert!(many.height <= 600, "{many:?}");
        // Items keep their order: the column never goes back, the top grows
        // inside a column, and nothing overlaps.
        for w in many.cells.windows(2) {
            assert!(w[1].0 == w[0].0 && w[1].1 > w[0].1 || w[1].0 == w[0].0 + 1 && w[1].1 == 6);
        }
        // Whatever the screen, every item has a place and the first item of
        // a column is always kept in it.
        for max_h in [0, 10, 40, 100, 333, 5000] {
            let st = stack_columns(&heights, max_h, 6);
            assert_eq!(st.cells.len(), heights.len());
            assert!(st.columns >= 1 && st.columns as usize <= heights.len());
        }
        // Separators of a different height fit in too.
        let mixed = [32, 9, 32, 32, 9, 32];
        let st = stack_columns(&mixed, 90, 6);
        assert!(st.columns >= 2);
        assert!(stack_columns(&[], 90, 6).cells.is_empty());
    }

    fn input() -> PaneInput {
        PaneInput {
            width: 1000,
            height: 700,
            top_h: 110,
            status_h: 28,
            gap: 8,
            min_log_h: 110,
            min_prev_w: 220,
            explorer: true,
            opened: true,
            show_log: true,
            show_preview: true,
        }
    }

    #[test]
    fn the_panes_do_not_overlap_and_stay_inside() {
        for (explorer, opened, log, preview) in [
            (true, true, true, true),
            (true, true, false, true),
            (true, true, true, false),
            (true, false, true, true),
            (false, true, true, true),
        ] {
            let i = PaneInput {
                explorer,
                opened,
                show_log: log,
                show_preview: preview,
                ..input()
            };
            let p = panes(&i);
            let all: Vec<Rect> = [p.start, p.pages, p.files, p.preview, p.log]
                .into_iter()
                .flatten()
                .collect();
            assert!(!all.is_empty());
            for (n, a) in all.iter().enumerate() {
                assert!(a.left >= 0 && a.right <= i.width, "{a:?}");
                assert!(a.top >= p.top.bottom && a.bottom <= p.status.top, "{a:?}");
                for b in &all[n + 1..] {
                    assert!(!a.overlaps(b), "{a:?} {b:?}");
                }
            }
            assert!(!p.top.overlaps(&p.status));
            assert_eq!(p.files.is_some(), explorer && opened);
            assert_eq!(p.preview.is_some(), explorer && opened && preview);
        }
    }

    /// The same layout, mirrored, is the layout of a mirrored window: the
    /// preview is at the left, the file list at the right, and a click on
    /// either lands in the pane that was drawn there.
    #[test]
    fn a_mirrored_window_shows_the_preview_at_the_left() {
        let i = input();
        let p = panes(&i);
        let (files, preview) = (p.files.unwrap(), p.preview.unwrap());
        let (mf, mp) = (mirror_rect(files, i.width), mirror_rect(preview, i.width));
        assert!(mp.right <= mf.left);
        assert_eq!(mf.width(), files.width());
        for x in 0..i.width {
            let logical = mirror_x(x, i.width);
            assert_eq!(mf.contains(x, 200), files.contains(logical, 200));
            assert_eq!(mp.contains(x, 200), preview.contains(logical, 200));
        }
    }

    #[test]
    fn small_windows_do_not_make_negative_panes() {
        let i = PaneInput {
            width: 300,
            height: 100,
            ..input()
        };
        let p = panes(&i);
        for r in [p.top, p.status].into_iter().chain([p.files, p.preview, p.log].into_iter().flatten()) {
            assert!(r.right >= r.left && r.bottom >= r.top, "{r:?}");
        }
    }
}
