//! Antialiased drawing through GDI+.
use super::*;

// ---------------------------------------------------------------------------------------------------------------
// Shapes (GDI+ found by name: the exe has no import for it)
// ---------------------------------------------------------------------------------------------------------------

/// The GDI+ entry points this file uses, found by name when the first shape
/// is drawn. When the DLL cannot be loaded the shapes fall back to plain GDI
/// instead of failing.
pub(super) struct Api {
    from_hdc: unsafe extern "system" fn(HDC, *mut *mut c_void) -> i32,
    delete_graphics: unsafe extern "system" fn(*mut c_void) -> i32,
    smoothing: unsafe extern "system" fn(*mut c_void, i32) -> i32,
    pixel_offset: unsafe extern "system" fn(*mut c_void, i32) -> i32,
    solid_fill: unsafe extern "system" fn(u32, *mut *mut c_void) -> i32,
    delete_brush: unsafe extern "system" fn(*mut c_void) -> i32,
    fill_path: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32,
    fill_ellipse: unsafe extern "system" fn(*mut c_void, *mut c_void, f32, f32, f32, f32) -> i32,
    pen: unsafe extern "system" fn(u32, f32, i32, *mut *mut c_void) -> i32,
    pen_join: unsafe extern "system" fn(*mut c_void, i32) -> i32,
    draw_path: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32,
    delete_pen: unsafe extern "system" fn(*mut c_void) -> i32,
    path: unsafe extern "system" fn(i32, *mut *mut c_void) -> i32,
    delete_path: unsafe extern "system" fn(*mut c_void) -> i32,
    arc: unsafe extern "system" fn(*mut c_void, f32, f32, f32, f32, f32, f32) -> i32,
    line: unsafe extern "system" fn(*mut c_void, f32, f32, f32, f32) -> i32,
    close: unsafe extern "system" fn(*mut c_void) -> i32,
    flush: unsafe extern "system" fn(*mut c_void, i32) -> i32,
}

/// What this part of the program shares between its threads.
pub(super) struct Global {
    /// The loaded entry points (leaked box), or null before the first use.
    pub(super) api: AtomicUsize,
    /// gdiplus.dll could not be loaded: drawing falls back to plain GDI and it
    /// is not tried again.
    pub(super) api_failed: AtomicBool,
}

pub(super) static GLOBAL: Global = Global {
    api: AtomicUsize::new(0),
    api_failed: AtomicBool::new(false),
};
/// A symbol of the DLL as the function type the field that takes it has.
///
/// # Safety
/// `F` is the `extern "system"` function type of the symbol.
pub(super) unsafe fn entry<F: Copy>(proc_: unsafe extern "system" fn() -> isize) -> F {
    const { assert!(size_of::<F>() == size_of::<unsafe extern "system" fn() -> isize>()) };
    // SAFETY: both are one function pointer wide (checked above).
    unsafe { core::mem::transmute_copy(&proc_) }
}

pub(super) fn load_api() -> Option<Api> {
    // SAFETY: the symbols are looked up by name in gdiplus.dll and cast to the signatures that GDI+ documents
    // for them; a missing one gives None.
    unsafe {
        let name = w("gdiplus.dll");
        let lib = LoadLibraryW(name.as_ptr());
        if lib.is_null() {
            return None;
        }
        let sym = |name: &str| -> Option<unsafe extern "system" fn() -> isize> {
            let mut n = name.as_bytes().to_vec();
            n.push(0);
            GetProcAddress(lib, n.as_ptr())
        };
        type Startup = unsafe extern "system" fn(*mut usize, *const c_void, *mut c_void) -> i32;
        let start: Startup = core::mem::transmute(sym("GdiplusStartup")?);
        let shutdown: unsafe extern "system" fn(usize) =
            core::mem::transmute(sym("GdiplusShutdown")?);
        // GdiplusStartupInput { version 1, the rest null }.
        let input: [usize; 4] = [1, 0, 0, 0];
        let mut token = 0usize;
        if start(&mut token, input.as_ptr().cast(), null_mut()) != 0 {
            // The DLL stays loaded for the life of the process (the reference keeps it too).
            return None;
        }
        macro_rules! f {
            ($n:literal) => {
                entry(sym($n)?)
            };
        }
        // A symbol that is missing after the start must not leave GDI+
        // started: undo the start and the load.
        let api = (|| {
            Some(Api {
                from_hdc: f!("GdipCreateFromHDC"),
                delete_graphics: f!("GdipDeleteGraphics"),
                smoothing: f!("GdipSetSmoothingMode"),
                pixel_offset: f!("GdipSetPixelOffsetMode"),
                solid_fill: f!("GdipCreateSolidFill"),
                delete_brush: f!("GdipDeleteBrush"),
                fill_path: f!("GdipFillPath"),
                fill_ellipse: f!("GdipFillEllipse"),
                pen: f!("GdipCreatePen1"),
                pen_join: f!("GdipSetPenLineJoin"),
                draw_path: f!("GdipDrawPath"),
                delete_pen: f!("GdipDeletePen"),
                path: f!("GdipCreatePath"),
                delete_path: f!("GdipDeletePath"),
                arc: f!("GdipAddPathArc"),
                line: f!("GdipAddPathLine"),
                close: f!("GdipClosePathFigure"),
                flush: f!("GdipFlush"),
            })
        })();
        if api.is_none() {
            shutdown(token);
            // The DLL stays loaded for the life of the process (the reference keeps it too).
        }
        api
    }
}
pub(super) fn api() -> Option<&'static Api> {
    let p = GLOBAL.api.load(Relaxed);
    if p != 0 {
        // SAFETY: `p` was stored by `api()` below from a Box that is never freed (the Api lives for the
        // process).
        return Some(unsafe { &*(p as *const Api) });
    }
    if GLOBAL.api_failed.load(Relaxed) {
        return None;
    }
    if let Some(a) = load_api() {
        let p = Box::into_raw(Box::new(a));
        match GLOBAL.api.compare_exchange(0, p as usize, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire) {
            // SAFETY: `p` comes from `Box::into_raw` just above and is stored, so it is never freed.
            Ok(_) => Some(unsafe { &*p }),
            Err(first) => {
                // The duplicate is left as it is: GdiplusShutdown acts on the whole process, and the
                // winner may be drawing already.
                // SAFETY: `first` is the stored pointer of a Box that is never freed.
                Some(unsafe { &*(first as *const Api) })
            }
        }
    } else {
        GLOBAL.api_failed.store(true, Relaxed);
        None
    }
}

/// `r` grown by `by` pixels on every side (room for the soft edge of a shape).
pub(super) fn grown(r: &RECT, by: i32) -> RECT {
    RECT { left: r.left - by, top: r.top - by, right: r.right + by, bottom: r.bottom + by }
}

pub(super) fn argb(c: u32) -> u32 {
    0xFF00_0000 | c
}

/// A drawing surface on a device context. Every shape is flushed at once, so
/// the GDI text drawn between two shapes lands in the right order.
///
/// On a mirrored DC (a right-to-left window) GDI+ is not pointed at the DC:
/// GDI+ does not follow the layout of a DC reliably. Each shape is drawn by
/// GDI+ into a small scratch bitmap with a plain layout, and the scratch
/// bitmap is copied back through the mirrored DC, which puts it where GDI
/// would have drawn it.
pub struct Gfx {
    dc: HDC,
    g: *mut c_void,
    /// The DC is mirrored: shapes go through a scratch bitmap.
    mirrored: bool,
}

impl Gfx {
    /// The device context the shapes are drawn on.
    pub fn dc(&self) -> HDC {
        self.dc
    }
}

/// A GDI+ graphics on a DC, with the quality settings of the program.
pub(super) fn graphics_on(a: &Api, dc: HDC) -> *mut c_void {
    let mut g: *mut c_void = null_mut();
    // SAFETY: `dc` is a device context of the caller; `g` is checked for null before it is used.
    unsafe {
        (a.from_hdc)(dc, &mut g);
        if !g.is_null() {
            (a.smoothing)(g, 2 /* SmoothingModeAntiAlias */);
            (a.pixel_offset)(g, 2 /* PixelOffsetModeHalf */);
        }
    }
    g
}

impl Gfx {
    pub fn new(dc: HDC) -> Gfx {
        // SAFETY: `dc` is a device context of the caller.
        let layout = unsafe { GetLayout(dc) };
        let mirrored =
            layout != GDI_ERROR as u32 && layout & rawfscore::i18n_layout::LAYOUT_RTL != 0;
        let mut g: *mut c_void = null_mut();
        if !mirrored
            && let Some(a) = api() {
                g = graphics_on(a, dc);
            }
        Gfx { dc, g, mirrored }
    }

    fn gp(&self) -> Option<&'static Api> {
        if self.g.is_null() && !self.mirrored {
            None
        } else {
            api()
        }
    }

    /// Runs `draw` with a GDI+ graphics and the offset to subtract from
    /// every coordinate (zero on a plain DC). On a mirrored DC the graphics
    /// belongs to a scratch bitmap that holds the part of the DC in `bbox`
    /// (a copy between DCs of different layouts is flipped, so the bitmap
    /// holds the picture the way the code sees it, unmirrored); it is
    /// copied back flipped again. A shape that fails to get a graphics is
    /// skipped.
    fn surface(&self, a: &Api, bbox: &RECT, draw: impl FnOnce(*mut c_void, f32, f32)) {
        if !self.mirrored {
            draw(self.g, 0.0, 0.0);
            self.flush(a);
            return;
        }
        // Only what can be seen needs the scratch bitmap: a shape longer than
        // the window (a band over a long list) is cut to the clip box.
        let mut clip = RECT::default();
        // SAFETY: the caller's DC and a variable of ours.
        let clipped = unsafe { GetClipBox(self.dc, &mut clip) } > 0;
        let mut bbox = *bbox;
        if clipped {
            bbox.left = bbox.left.max(clip.left);
            bbox.top = bbox.top.max(clip.top);
            bbox.right = bbox.right.min(clip.right);
            bbox.bottom = bbox.bottom.min(clip.bottom);
        }
        let (wd, ht) = (bbox.right - bbox.left, bbox.bottom - bbox.top);
        if wd <= 0 || ht <= 0 || wd > 8192 || ht > 8192 {
            return;
        }
        // SAFETY: `self.dc` is the caller's; the device context, the bitmap and the graphics made here are
        // freed in this block, and the old bitmap is selected back first.
        unsafe {
            let mem = CreateCompatibleDC(self.dc);
            if mem.is_null() {
                return;
            }
            let bmp = CreateCompatibleBitmap(self.dc, wd, ht);
            if !bmp.is_null() {
                let old = SelectObject(mem, bmp);
                BitBlt(mem, 0, 0, wd, ht, self.dc, bbox.left, bbox.top, SRCCOPY);
                let g = graphics_on(a, mem);
                if !g.is_null() {
                    draw(g, -bbox.left as f32, -bbox.top as f32);
                    (a.flush)(g, 1 /* FlushIntentionSync */);
                    (a.delete_graphics)(g);
                    BitBlt(self.dc, bbox.left, bbox.top, wd, ht, mem, 0, 0, SRCCOPY);
                }
                SelectObject(mem, old);
                DeleteObject(bmp);
            }
            DeleteDC(mem);
        }
    }

    fn fill_path(a: &Api, g: *mut c_void, p: *mut c_void, color: u32) {
        // SAFETY: `g` and `p` are a GDI+ graphics and a path made by the caller; the brush made here is freed
        // here.
        unsafe {
            let mut b: *mut c_void = null_mut();
            (a.solid_fill)(argb(color), &mut b);
            (a.fill_path)(g, b, p);
            (a.delete_brush)(b);
        }
    }

    fn stroke_path(a: &Api, g: *mut c_void, p: *mut c_void, c: u32, width: f32) {
        // SAFETY: `g` and `p` are a GDI+ graphics and a path made by the caller; the pen made here is freed
        // here.
        unsafe {
            let mut pen: *mut c_void = null_mut();
            (a.pen)(argb(c), width, 3 /* UnitPixel */, &mut pen);
            (a.pen_join)(pen, 2 /* LineJoinRound */);
            (a.draw_path)(g, pen, p);
            (a.delete_pen)(pen);
        }
    }

    fn flush(&self, a: &Api) {
        // SAFETY: `self.g` is the GDI+ graphics of this object, which is freed only when it is dropped.
        unsafe {
            (a.flush)(self.g, 0 /* FlushIntentionFlush */)
        };
    }

    /// A path of a rounded rectangle (radius in pixels, clamped to half the
    /// short side).
    fn rr_path(a: &Api, x: f32, y: f32, w: f32, h: f32, r: f32) -> *mut c_void {
        let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
        let d = r * 2.0;
        let mut p: *mut c_void = null_mut();
        // SAFETY: `p` is a path made here and handed to the caller, which frees it.
        unsafe {
            (a.path)(0 /* FillModeAlternate */, &mut p);
            if d < 0.5 {
                (a.line)(p, x, y, x + w, y);
                (a.line)(p, x + w, y, x + w, y + h);
                (a.line)(p, x + w, y + h, x, y + h);
            } else {
                (a.arc)(p, x, y, d, d, 180.0, 90.0);
                (a.arc)(p, x + w - d, y, d, d, 270.0, 90.0);
                (a.arc)(p, x + w - d, y + h - d, d, d, 0.0, 90.0);
                (a.arc)(p, x, y + h - d, d, d, 90.0, 90.0);
            }
            (a.close)(p);
        }
        p
    }

    /// A rounded rectangle: filled, outlined with 1 px (inside the
    /// rectangle) or both.
    pub fn round(&self, r: &RECT, radius: i32, fill: Option<u32>, line: Option<u32>) {
        let Some(a) = self.gp() else {
            // No GDI+: the same shape with GDI.
            // SAFETY: the pen and the brush are made here, selected after the old objects are kept, and freed
            // after those are selected back.
            unsafe {
                let pen = CreatePen(
                    if line.is_some() {
                        PS_SOLID
                    } else {
                        PS_NULL
                    },
                    1,
                    rgb(line.unwrap_or(0)),
                );
                let brush = fill.map(|c| CreateSolidBrush(rgb(c)));
                let (op, ob) = (
                    SelectObject(self.dc, pen),
                    SelectObject(
                        self.dc,
                        brush.unwrap_or_else(|| GetStockObject(NULL_BRUSH)),
                    ),
                );
                RoundRect(
                    self.dc,
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    radius * 2,
                    radius * 2,
                );
                SelectObject(self.dc, op);
                SelectObject(self.dc, ob);
                DeleteObject(pen);
                if let Some(b) = brush {
                    DeleteObject(b);
                }
            }
            return;
        };
        let pad = grown(r, 2);
        self.surface(a, &pad, |g, ox, oy| {
            let (x, y, wd, ht) = (
                r.left as f32 + ox,
                r.top as f32 + oy,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            );
            // SAFETY: `p` is a path made in each branch and freed right after it is used; `g` is the graphics
            // of the surface.
            unsafe {
                if let Some(c) = fill {
                    let p = Self::rr_path(a, x, y, wd, ht, radius as f32);
                    Self::fill_path(a, g, p, c);
                    (a.delete_path)(p);
                }
                if let Some(c) = line {
                    let p = Self::rr_path(a, x + 0.5, y + 0.5, wd - 1.0, ht - 1.0, radius as f32 - 0.5);
                    Self::stroke_path(a, g, p, c, 1.0);
                    (a.delete_path)(p);
                }
            }
        });
    }

    pub fn circle(&self, r: &RECT, fill: u32) {
        let Some(a) = self.gp() else {
            // SAFETY: the brush made here is freed here, after the old objects are selected back.
            unsafe {
                let brush = CreateSolidBrush(rgb(fill));
                let (op, ob) = (
                    SelectObject(self.dc, GetStockObject(NULL_PEN)),
                    SelectObject(self.dc, brush),
                );
                Ellipse(self.dc, r.left, r.top, r.right, r.bottom);
                SelectObject(self.dc, op);
                SelectObject(self.dc, ob);
                DeleteObject(brush);
            }
            return;
        };
        let pad = grown(r, 2);
        // SAFETY: `b` is a brush made and freed inside the closure; `g` is the graphics of the surface.
        self.surface(a, &pad, |g, ox, oy| unsafe {
            let mut b: *mut c_void = null_mut();
            (a.solid_fill)(argb(fill), &mut b);
            (a.fill_ellipse)(
                g,
                b,
                r.left as f32 + ox,
                r.top as f32 + oy,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            );
            (a.delete_brush)(b);
        });
    }

    /// One glyph of the system icon font in a square of `sz` at (x, y).
    fn icon(&self, code: u16, x: i32, y: i32, sz: i32, color: u32) {
        let r = RECT {
            left: x - s(3),
            top: y - s(3),
            right: x + sz + s(3),
            bottom: y + sz + s(3),
        };
        let t = String::from_utf16_lossy(&[code]);
        text(
            self.dc,
            &t,
            &r,
            if sz > s(24) {
                shared().icon_l
            } else {
                shared().icon_s
            },
            color,
            DT_CENTER,
        );
    }

    /// A smooth (anti-aliased) line through the points, with round ends and
    /// joins: check marks, dashes and arrows drawn by the program itself.
    pub fn polyline(&self, pts: &[(f32, f32)], color: u32, width: f32) {
        let Some(a) = self.gp() else {
            // No GDI+: the same line with GDI.
            // SAFETY: the pen made here is selected, used and freed in this block, with the old pen selected
            // back first.
            unsafe {
                let pen = CreatePen(
                    PS_SOLID,
                    (width.round() as i32).max(1),
                    rgb(color),
                );
                let old = SelectObject(self.dc, pen);
                for (i, p) in pts.iter().enumerate() {
                    if i == 0 {
                        MoveToEx(self.dc, p.0.round() as i32, p.1.round() as i32, null_mut());
                    } else {
                        LineTo(self.dc, p.0.round() as i32, p.1.round() as i32);
                    }
                }
                SelectObject(self.dc, old);
                DeleteObject(pen);
            }
            return;
        };
        // Drawn as filled shapes (a quad per segment, a disc at every point,
        // so the ends and joins are round): the same GDI+ calls that draw
        // the rounded boxes, which are known to show.
        let half = width / 2.0;
        let (mut lo_x, mut lo_y, mut hi_x, mut hi_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in pts {
            lo_x = lo_x.min(x);
            lo_y = lo_y.min(y);
            hi_x = hi_x.max(x);
            hi_y = hi_y.max(y);
        }
        let m = half + 2.0;
        let bbox = RECT {
            left: (lo_x - m).floor() as i32,
            top: (lo_y - m).floor() as i32,
            right: (hi_x + m).ceil() as i32,
            bottom: (hi_y + m).ceil() as i32,
        };
        // SAFETY: the brush and the paths made in this closure are freed in it; `g` is the graphics of the
        // surface.
        self.surface(a, &bbox, |g, ox, oy| unsafe {
            let mut brush: *mut c_void = null_mut();
            (a.solid_fill)(argb(color), &mut brush);
            for pair in pts.windows(2) {
                let (x0, y0, x1, y1) = (pair[0].0 + ox, pair[0].1 + oy, pair[1].0 + ox, pair[1].1 + oy);
                let (dx, dy) = (x1 - x0, y1 - y0);
                let len = (dx * dx + dy * dy).sqrt();
                if len < 0.01 {
                    continue;
                }
                let (nx, ny) = (-dy / len * half, dx / len * half);
                let mut p: *mut c_void = null_mut();
                (a.path)(0 /* FillModeAlternate */, &mut p);
                (a.line)(p, x0 + nx, y0 + ny, x1 + nx, y1 + ny);
                (a.line)(p, x1 + nx, y1 + ny, x1 - nx, y1 - ny);
                (a.line)(p, x1 - nx, y1 - ny, x0 - nx, y0 - ny);
                (a.close)(p);
                (a.fill_path)(g, brush, p);
                (a.delete_path)(p);
            }
            for &(x, y) in pts {
                (a.fill_ellipse)(g, brush, x + ox - half, y + oy - half, width, width);
            }
            (a.delete_brush)(brush);
        });
    }

    /// A check mark in a square of `size` pixels at (x, y).
    pub fn tick(&self, x: i32, y: i32, size: i32, color: u32) {
        self.icon(0xE73E, x, y, size, color);
    }

    /// A small chevron pointing down (the arrow of a selector), centered at
    /// (cx, cy).
    pub fn chevron(&self, cx: i32, cy: i32, color: u32) {
        self.icon(0xE70D, cx - s(8), cy - s(8), s(16), color);
    }

    /// The same chevron drawn as a smooth line (no icon font needed): the
    /// arrow of a drop-down field, centered at (cx, cy).
    pub fn chevron_line(&self, cx: i32, cy: i32, color: u32) {
        let (cx, cy, d) = (cx as f32, cy as f32, s(4) as f32);
        self.polyline(
            &[(cx - d, cy - d / 2.0), (cx, cy + d / 2.0), (cx + d, cy - d / 2.0)],
            color,
            (s(2) as f32).max(1.6),
        );
    }

    /// A folder.
    pub fn folder(&self, x: i32, y: i32, sz: i32, color: u32) {
        self.icon(0xE8D5, x, y, sz, color);
    }

    /// A file.
    pub fn file(&self, x: i32, y: i32, sz: i32, color: u32) {
        self.icon(0xE7C3, x, y, sz, color);
    }

    /// A symbolic link.
    pub fn symlink(&self, x: i32, y: i32, sz: i32, color: u32) {
        self.icon(0xE71B, x, y, sz, color);
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        if !self.g.is_null()
            && let Some(a) = api() {
                // SAFETY: `self.g` was made by this object and is freed once, here.
                unsafe { (a.delete_graphics)(self.g) };
            }
    }
}
