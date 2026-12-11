//! `gfx-2d` — display lists, damage tracking, path flattening and a small
//! software scanline rasterizer with 8× vertical coverage anti-aliasing.
//!
//! Design notes (see `docs/CONTRACTS.md`, `docs/ARCHITECTURE.md` §10):
//!
//! * [`Renderer2D`] owns every scratch buffer it needs (`coverage`, flattened
//!   points, edges, crossings, a reusable rounded-rect path) and reuses them
//!   across frames. Nothing is allocated once the buffers have reached their
//!   high-water mark.
//! * Paths are flattened to polylines, converted to edges, and rasterized with
//!   8 sub-scanlines per pixel row into a `u8` coverage buffer, then composited
//!   with one span blend per scanline.
//! * Rectangles use the `gfx-simd` fill / solid-blend kernels; everything else
//!   goes through the coverage buffer so alpha and gradients composite
//!   correctly.
//! * Text uses a built-in 5×7 bitmap font (ASCII 32..=126) scaled by `scale`
//!   and composited through the same coverage path.
//!
//! Documented choices where the contract leaves room:
//!
//! * [`DamageTracker`] merges when the number of rects exceeds `max_rects`, or
//!   when the *sum* of the tracked rect areas exceeds `merge_fraction` times the
//!   area of their bounding union. The union of the added rects is the
//!   reference area. A single rect is never merged (the test is only applied
//!   once at least two rects are tracked).
//! * Linear gradients run horizontally across `rect`; the first pixel column is
//!   exactly `c0` and the last exactly `c1`.
//! * Radial gradients fill the whole `rect`; samples farther than `radius` from
//!   `center` clamp to `c1`.
//! * [`Path::bounds`] is the tight integer box of the path geometry (control
//!   points included, expanded outwards to whole pixels). It does not include
//!   the 1 px anti-aliasing margin; the renderer adds that itself.
//! * [`flatten_path`] clears `out`, emits each subpath as a closed polyline
//!   whose last point equals its first, and concatenates subpaths.

#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::similar_names)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::suboptimal_flops)]
#![allow(clippy::manual_range_contains)]

use core::cmp::Ordering;

use gfx_core::{Handle, HandleArena, Rect, Rgba8, Vec2};
use gfx_tex::{Texture, Wrap};

/// Number of vertical sub-samples per pixel row used for path coverage.
const AA_SUBSAMPLES: u32 = 8;

/// Default flattening tolerance for path rendering, in pixels.
const DEFAULT_TOLERANCE: f32 = 0.25;

/// Maximum adaptive subdivision depth for quadratic/cubic segments.
const MAX_FLATTEN_DEPTH: u32 = 10;

// ---------------------------------------------------------------------------
// Damage tracking
// ---------------------------------------------------------------------------

/// Accumulates integer damage rectangles and collapses them when the list gets
/// too long or too dense.
///
/// The reference area for the density test is the bounding union of the tracked
/// rects: `sum(area) > merge_fraction * union(area)` means the rects cover a
/// large fraction of their own bounding box, so a single union blit is cheaper
/// than tracking them separately.
#[derive(Clone, Debug)]
pub struct DamageTracker {
    rects: Vec<Rect>,
    max_rects: usize,
    merge_fraction: f32,
    merged: bool,
}

impl DamageTracker {
    /// Default limits: merge above 8 rects or 40 % density.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(8, 0.4)
    }

    /// Create a tracker with explicit limits.
    ///
    /// `merge_fraction` is clamped to `0.0..=1.0`; `max_rects` is clamped to at
    /// least 1.
    #[must_use]
    pub fn with_limits(max_rects: usize, merge_fraction: f32) -> Self {
        Self {
            rects: Vec::new(),
            max_rects: max_rects.max(1),
            merge_fraction: if merge_fraction.is_nan() {
                0.4
            } else {
                merge_fraction.clamp(0.0, 1.0)
            },
            merged: false,
        }
    }

    /// Drop all tracked damage.
    pub fn clear(&mut self) {
        self.rects.clear();
        self.merged = false;
    }

    /// Add a damage rect. Empty rects are ignored.
    pub fn add(&mut self, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        if self.merged {
            if let Some(first) = self.rects.first_mut() {
                *first = first.union(rect);
            } else {
                self.rects.push(rect);
            }
            return;
        }
        self.rects.push(rect);
        let Some(union) = self.merged_rect() else {
            return;
        };
        let dense = self.rects.len() >= 2
            && union.area() > 0
            && (self.total_area() as f32) > self.merge_fraction * (union.area() as f32);
        if self.rects.len() > self.max_rects || dense {
            self.rects.clear();
            self.rects.push(union);
            self.merged = true;
        }
    }

    /// True when nothing has been added (or everything was taken/cleared).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    /// The tracked rects (a single union rect after a merge).
    #[must_use]
    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// The bounding union of the tracked rects, if any.
    #[must_use]
    pub fn merged(&self) -> Option<Rect> {
        self.merged_rect()
    }

    /// Sum of the tracked rect areas (overlaps counted more than once).
    #[must_use]
    pub fn total_area(&self) -> u64 {
        self.rects.iter().map(|r| r.area() as u64).sum()
    }

    /// Return the bounding union and reset the tracker.
    pub fn take_merged(&mut self) -> Option<Rect> {
        let out = self.merged_rect();
        self.clear();
        out
    }

    fn merged_rect(&self) -> Option<Rect> {
        let mut iter = self.rects.iter().copied();
        let first = iter.next()?;
        Some(iter.fold(first, Rect::union))
    }
}

impl Default for DamageTracker {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Display list
// ---------------------------------------------------------------------------

/// One recorded 2D draw operation.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawOp {
    Rect {
        rect: Rect,
        color: Rgba8,
    },
    RoundRect {
        rect: Rect,
        radius: f32,
        color: Rgba8,
    },
    /// `texture` is `Handle::<Texture>::to_raw()`.
    Image {
        rect: Rect,
        texture: u64,
        uv: Rect,
        alpha: u8,
    },
    LinearGradient {
        rect: Rect,
        c0: Rgba8,
        c1: Rgba8,
    },
    RadialGradient {
        rect: Rect,
        center: Vec2,
        radius: f32,
        c0: Rgba8,
        c1: Rgba8,
    },
    Path {
        path: Path,
        color: Rgba8,
    },
    Text {
        x: i32,
        y: i32,
        text: String,
        color: Rgba8,
        scale: u32,
    },
}

/// A growable list of [`DrawOp`]s. Reuse with [`DisplayList::clear`].
#[derive(Clone, Debug, Default)]
pub struct DisplayList {
    ops: Vec<DrawOp>,
}

impl DisplayList {
    #[must_use]
    pub fn new() -> Self {
        Self { ops: Vec::new() }
    }

    /// Remove every op but keep the allocation.
    pub fn clear(&mut self) {
        self.ops.clear();
    }

    pub fn push(&mut self, op: DrawOp) {
        self.ops.push(op);
    }

    #[must_use]
    pub fn ops(&self) -> &[DrawOp] {
        &self.ops
    }

    /// Mutable access for in-place animation.
    ///
    /// Demos update rect positions every frame through this accessor instead
    /// of rebuilding the list, which keeps the steady-state frame path free of
    /// allocation.
    pub fn ops_mut(&mut self) -> &mut [DrawOp] {
        &mut self.ops
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn rect(&mut self, rect: Rect, color: Rgba8) {
        self.ops.push(DrawOp::Rect { rect, color });
    }

    pub fn round_rect(&mut self, rect: Rect, radius: f32, color: Rgba8) {
        self.ops.push(DrawOp::RoundRect {
            rect,
            radius,
            color,
        });
    }

    pub fn image(&mut self, rect: Rect, texture: Handle<Texture>, uv: Rect, alpha: u8) {
        self.image_raw(rect, texture.to_raw(), uv, alpha);
    }

    /// Image op with a pre-packed `Handle::to_raw()` value.
    pub fn image_raw(&mut self, rect: Rect, texture: u64, uv: Rect, alpha: u8) {
        self.ops.push(DrawOp::Image {
            rect,
            texture,
            uv,
            alpha,
        });
    }

    pub fn linear_gradient(&mut self, rect: Rect, c0: Rgba8, c1: Rgba8) {
        self.ops.push(DrawOp::LinearGradient { rect, c0, c1 });
    }

    pub fn radial_gradient(&mut self, rect: Rect, center: Vec2, radius: f32, c0: Rgba8, c1: Rgba8) {
        self.ops.push(DrawOp::RadialGradient {
            rect,
            center,
            radius,
            c0,
            c1,
        });
    }

    pub fn path(&mut self, path: Path, color: Rgba8) {
        self.ops.push(DrawOp::Path { path, color });
    }

    pub fn text(&mut self, x: i32, y: i32, text: impl Into<String>, color: Rgba8, scale: u32) {
        self.ops.push(DrawOp::Text {
            x,
            y,
            text: text.into(),
            color,
            scale,
        });
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmd {
    MoveTo(Vec2),
    LineTo(Vec2),
    QuadTo(Vec2, Vec2),
    CubicTo(Vec2, Vec2, Vec2),
    Close,
}

/// A fill path made of straight and Bézier segments.
///
/// All subpaths are implicitly closed when filled. Coordinates are in target
/// pixels, `f32`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Path {
    cmds: Vec<Cmd>,
}

impl Path {
    #[must_use]
    pub fn new() -> Self {
        Self { cmds: Vec::new() }
    }

    /// Remove all commands but keep the allocation.
    pub fn clear(&mut self) {
        self.cmds.clear();
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    pub fn move_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.cmds.push(Cmd::MoveTo(Vec2::new(x, y)));
        self
    }

    pub fn line_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.cmds.push(Cmd::LineTo(Vec2::new(x, y)));
        self
    }

    pub fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) -> &mut Self {
        self.cmds
            .push(Cmd::QuadTo(Vec2::new(cx, cy), Vec2::new(x, y)));
        self
    }

    pub fn cubic_to(
        &mut self,
        c1x: f32,
        c1y: f32,
        c2x: f32,
        c2y: f32,
        x: f32,
        y: f32,
    ) -> &mut Self {
        self.cmds.push(Cmd::CubicTo(
            Vec2::new(c1x, c1y),
            Vec2::new(c2x, c2y),
            Vec2::new(x, y),
        ));
        self
    }

    pub fn close(&mut self) -> &mut Self {
        self.cmds.push(Cmd::Close);
        self
    }

    /// Append an axis-aligned rectangle subpath.
    pub fn rect(&mut self, rect: Rect) -> &mut Self {
        self.rect_f32(rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32)
    }

    /// Append an axis-aligned rectangle subpath from float coordinates.
    pub fn rect_f32(&mut self, x: f32, y: f32, w: f32, h: f32) -> &mut Self {
        if w <= 0.0 || h <= 0.0 {
            return self;
        }
        self.move_to(x, y)
            .line_to(x + w, y)
            .line_to(x + w, y + h)
            .line_to(x, y + h)
            .close();
        self
    }

    /// Append a circle subpath (four cubic Bézier arcs).
    pub fn circle(&mut self, center: Vec2, radius: f32) -> &mut Self {
        self.circle_xy(center.x, center.y, radius)
    }

    /// Append a circle subpath from scalar coordinates.
    pub fn circle_xy(&mut self, cx: f32, cy: f32, radius: f32) -> &mut Self {
        let r = radius.abs();
        if r <= 0.0 {
            return self;
        }
        // Circle-to-Bézier magic constant.
        let k = r * 0.552_284_8;
        self.move_to(cx + r, cy)
            .cubic_to(cx + r, cy + k, cx + k, cy + r, cx, cy + r)
            .cubic_to(cx - k, cy + r, cx - r, cy + k, cx - r, cy)
            .cubic_to(cx - r, cy - k, cx - k, cy - r, cx, cy - r)
            .cubic_to(cx + k, cy - r, cx + r, cy - k, cx + r, cy)
            .close();
        self
    }

    /// Append a rounded rectangle subpath. The radius is clamped to half the
    /// smaller side.
    pub fn round_rect(&mut self, rect: Rect, radius: f32) -> &mut Self {
        if rect.is_empty() {
            return self;
        }
        let x0 = rect.x as f32;
        let y0 = rect.y as f32;
        let x1 = rect.right() as f32;
        let y1 = rect.bottom() as f32;
        let r = radius.max(0.0).min((x1 - x0) * 0.5).min((y1 - y0) * 0.5);
        if r <= 0.0 {
            return self.rect(rect);
        }
        let k = r * 0.552_284_8;
        self.move_to(x0 + r, y0)
            .line_to(x1 - r, y0)
            .cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r)
            .line_to(x1, y1 - r)
            .cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1)
            .line_to(x0 + r, y1)
            .cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r)
            .line_to(x0, y0 + r)
            .cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0)
            .close();
        self
    }

    /// Tight integer bounds of the path geometry (control points included),
    /// rounded outwards. Returns [`Rect::EMPTY`] for an empty path.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut expand = |p: Vec2| {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        };
        for cmd in &self.cmds {
            match *cmd {
                Cmd::MoveTo(p) | Cmd::LineTo(p) => expand(p),
                Cmd::QuadTo(a, b) => {
                    expand(a);
                    expand(b);
                }
                Cmd::CubicTo(a, b, c) => {
                    expand(a);
                    expand(b);
                    expand(c);
                }
                Cmd::Close => {}
            }
        }
        if !min_x.is_finite() || !min_y.is_finite() {
            return Rect::EMPTY;
        }
        Rect::from_min_max(
            min_x.floor() as i32,
            min_y.floor() as i32,
            max_x.ceil() as i32,
            max_y.ceil() as i32,
        )
    }
}

/// Flatten `path` into a polyline, appending to `out` after clearing it.
///
/// Each subpath is emitted as a closed polyline whose final point equals its
/// first point; multiple subpaths are concatenated. `tolerance` is the maximum
/// chord deviation in pixels (clamped to at least 0.01).
pub fn flatten_path(path: &Path, tolerance: f32, out: &mut Vec<Vec2>) {
    let mut ranges = Vec::new();
    flatten_contours(path, tolerance, out, &mut ranges);
}

/// Flatten into a shared point buffer plus `(start, len)` contour ranges.
/// Used by the renderer so it can reuse both buffers across frames.
fn flatten_contours(
    path: &Path,
    tolerance: f32,
    pts: &mut Vec<Vec2>,
    ranges: &mut Vec<(usize, usize)>,
) {
    pts.clear();
    ranges.clear();
    let tol = if tolerance.is_finite() {
        tolerance.max(0.01)
    } else {
        DEFAULT_TOLERANCE
    };

    let mut start = 0usize;
    let mut open = false;

    for cmd in &path.cmds {
        match *cmd {
            Cmd::MoveTo(p) => {
                if open {
                    finish_contour(pts, ranges, start);
                }
                start = pts.len();
                pts.push(p);
                open = true;
            }
            Cmd::LineTo(p) => {
                if !open {
                    start = pts.len();
                    pts.push(p);
                    open = true;
                } else {
                    push_distinct(pts, p);
                }
            }
            Cmd::QuadTo(c, p) => {
                if !open {
                    start = pts.len();
                    pts.push(c);
                    open = true;
                }
                let p0 = pts.last().copied().unwrap_or(c);
                flatten_quad(p0, c, p, tol, 0, pts);
            }
            Cmd::CubicTo(c1, c2, p) => {
                if !open {
                    start = pts.len();
                    pts.push(c1);
                    open = true;
                }
                let p0 = pts.last().copied().unwrap_or(c1);
                flatten_cubic(p0, c1, c2, p, tol, 0, pts);
            }
            Cmd::Close => {
                if open {
                    finish_contour(pts, ranges, start);
                    open = false;
                }
            }
        }
    }
    if open {
        finish_contour(pts, ranges, start);
    }
}

fn push_distinct(pts: &mut Vec<Vec2>, p: Vec2) {
    if let Some(last) = pts.last() {
        if (last.x - p.x).abs() < 1e-5 && (last.y - p.y).abs() < 1e-5 {
            return;
        }
    }
    pts.push(p);
}

fn finish_contour(pts: &mut Vec<Vec2>, ranges: &mut Vec<(usize, usize)>, start: usize) {
    if pts.len() > start + 1 {
        let first = pts[start];
        if let Some(last) = pts.last() {
            if (last.x - first.x).abs() > 1e-5 || (last.y - first.y).abs() > 1e-5 {
                pts.push(first);
            }
        }
        ranges.push((start, pts.len() - start));
    } else {
        // Degenerate subpath: drop the single point so it cannot create edges.
        pts.truncate(start);
    }
}

fn distance_to_chord(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let d = b - a;
    let len = d.length();
    if len < 1e-6 {
        return (p - a).length();
    }
    ((p - a).x * d.y - (p - a).y * d.x).abs() / len
}

fn flatten_quad(p0: Vec2, c: Vec2, p1: Vec2, tol: f32, depth: u32, out: &mut Vec<Vec2>) {
    if depth >= MAX_FLATTEN_DEPTH || distance_to_chord(c, p0, p1) <= tol {
        push_distinct(out, p1);
        return;
    }
    let p01 = (p0 + c) * 0.5;
    let p12 = (c + p1) * 0.5;
    let mid = (p01 + p12) * 0.5;
    flatten_quad(p0, p01, mid, tol, depth + 1, out);
    flatten_quad(mid, p12, p1, tol, depth + 1, out);
}

fn flatten_cubic(
    p0: Vec2,
    c1: Vec2,
    c2: Vec2,
    p1: Vec2,
    tol: f32,
    depth: u32,
    out: &mut Vec<Vec2>,
) {
    let flat = distance_to_chord(c1, p0, p1).max(distance_to_chord(c2, p0, p1));
    if depth >= MAX_FLATTEN_DEPTH || flat <= tol {
        push_distinct(out, p1);
        return;
    }
    let p01 = (p0 + c1) * 0.5;
    let p12 = (c1 + c2) * 0.5;
    let p23 = (c2 + p1) * 0.5;
    let p012 = (p01 + p12) * 0.5;
    let p123 = (p12 + p23) * 0.5;
    let mid = (p012 + p123) * 0.5;
    flatten_cubic(p0, p01, p012, mid, tol, depth + 1, out);
    flatten_cubic(mid, p123, p23, p1, tol, depth + 1, out);
}

// ---------------------------------------------------------------------------
// Built-in 5x7 bitmap font, ASCII 32..=126
// ---------------------------------------------------------------------------

/// Column-major 5×7 glyphs. Each column is a bitmask with bit 0 at the top row
/// and bit 6 at the bottom row. Index 0 is `' '` (ASCII 32).
static FONT5X7: [[u8; 5]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00], // ' '
    [0x00, 0x00, 0x5F, 0x00, 0x00], // '!'
    [0x00, 0x07, 0x00, 0x07, 0x00], // '"'
    [0x14, 0x7F, 0x14, 0x7F, 0x14], // '#'
    [0x24, 0x2A, 0x7F, 0x2A, 0x12], // '$'
    [0x23, 0x13, 0x08, 0x64, 0x62], // '%'
    [0x36, 0x49, 0x55, 0x22, 0x50], // '&'
    [0x00, 0x05, 0x03, 0x00, 0x00], // '\''
    [0x00, 0x1C, 0x22, 0x41, 0x00], // '('
    [0x00, 0x41, 0x22, 0x1C, 0x00], // ')'
    [0x14, 0x08, 0x3E, 0x08, 0x14], // '*'
    [0x08, 0x08, 0x3E, 0x08, 0x08], // '+'
    [0x00, 0x50, 0x30, 0x00, 0x00], // ','
    [0x08, 0x08, 0x08, 0x08, 0x08], // '-'
    [0x00, 0x60, 0x60, 0x00, 0x00], // '.'
    [0x20, 0x10, 0x08, 0x04, 0x02], // '/'
    [0x3E, 0x51, 0x49, 0x45, 0x3E], // '0'
    [0x00, 0x42, 0x7F, 0x40, 0x00], // '1'
    [0x42, 0x61, 0x51, 0x49, 0x46], // '2'
    [0x21, 0x41, 0x45, 0x4B, 0x31], // '3'
    [0x18, 0x14, 0x12, 0x7F, 0x10], // '4'
    [0x27, 0x45, 0x45, 0x45, 0x39], // '5'
    [0x3C, 0x4A, 0x49, 0x49, 0x30], // '6'
    [0x01, 0x71, 0x09, 0x05, 0x03], // '7'
    [0x36, 0x49, 0x49, 0x49, 0x36], // '8'
    [0x06, 0x49, 0x49, 0x29, 0x1E], // '9'
    [0x00, 0x36, 0x36, 0x00, 0x00], // ':'
    [0x00, 0x56, 0x36, 0x00, 0x00], // ';'
    [0x00, 0x08, 0x14, 0x22, 0x41], // '<'
    [0x14, 0x14, 0x14, 0x14, 0x14], // '='
    [0x41, 0x22, 0x14, 0x08, 0x00], // '>'
    [0x02, 0x01, 0x51, 0x09, 0x06], // '?'
    [0x32, 0x49, 0x79, 0x41, 0x3E], // '@'
    [0x7E, 0x11, 0x11, 0x11, 0x7E], // 'A'
    [0x7F, 0x49, 0x49, 0x49, 0x36], // 'B'
    [0x3E, 0x41, 0x41, 0x41, 0x22], // 'C'
    [0x7F, 0x41, 0x41, 0x22, 0x1C], // 'D'
    [0x7F, 0x49, 0x49, 0x49, 0x41], // 'E'
    [0x7F, 0x09, 0x09, 0x01, 0x01], // 'F'
    [0x3E, 0x41, 0x41, 0x51, 0x32], // 'G'
    [0x7F, 0x08, 0x08, 0x08, 0x7F], // 'H'
    [0x00, 0x41, 0x7F, 0x41, 0x00], // 'I'
    [0x20, 0x40, 0x41, 0x3F, 0x01], // 'J'
    [0x7F, 0x08, 0x14, 0x22, 0x41], // 'K'
    [0x7F, 0x40, 0x40, 0x40, 0x40], // 'L'
    [0x7F, 0x02, 0x04, 0x02, 0x7F], // 'M'
    [0x7F, 0x04, 0x08, 0x10, 0x7F], // 'N'
    [0x3E, 0x41, 0x41, 0x41, 0x3E], // 'O'
    [0x7F, 0x09, 0x09, 0x09, 0x06], // 'P'
    [0x3E, 0x41, 0x51, 0x21, 0x5E], // 'Q'
    [0x7F, 0x09, 0x19, 0x29, 0x46], // 'R'
    [0x46, 0x49, 0x49, 0x49, 0x31], // 'S'
    [0x01, 0x01, 0x7F, 0x01, 0x01], // 'T'
    [0x3F, 0x40, 0x40, 0x40, 0x3F], // 'U'
    [0x1F, 0x20, 0x40, 0x20, 0x1F], // 'V'
    [0x7F, 0x20, 0x18, 0x20, 0x7F], // 'W'
    [0x63, 0x14, 0x08, 0x14, 0x63], // 'X'
    [0x03, 0x04, 0x78, 0x04, 0x03], // 'Y'
    [0x61, 0x51, 0x49, 0x45, 0x43], // 'Z'
    [0x00, 0x00, 0x7F, 0x41, 0x41], // '['
    [0x02, 0x04, 0x08, 0x10, 0x20], // '\\'
    [0x41, 0x41, 0x7F, 0x00, 0x00], // ']'
    [0x04, 0x02, 0x01, 0x02, 0x04], // '^'
    [0x40, 0x40, 0x40, 0x40, 0x40], // '_'
    [0x00, 0x01, 0x02, 0x04, 0x00], // '`'
    [0x20, 0x54, 0x54, 0x54, 0x78], // 'a'
    [0x7F, 0x48, 0x44, 0x44, 0x38], // 'b'
    [0x38, 0x44, 0x44, 0x44, 0x20], // 'c'
    [0x38, 0x44, 0x44, 0x48, 0x7F], // 'd'
    [0x38, 0x54, 0x54, 0x54, 0x18], // 'e'
    [0x08, 0x7E, 0x09, 0x01, 0x02], // 'f'
    [0x08, 0x14, 0x54, 0x54, 0x3C], // 'g'
    [0x7F, 0x08, 0x04, 0x04, 0x78], // 'h'
    [0x00, 0x44, 0x7D, 0x40, 0x00], // 'i'
    [0x20, 0x40, 0x44, 0x3D, 0x00], // 'j'
    [0x00, 0x7F, 0x10, 0x28, 0x44], // 'k'
    [0x00, 0x41, 0x7F, 0x40, 0x00], // 'l'
    [0x7C, 0x04, 0x18, 0x04, 0x78], // 'm'
    [0x7C, 0x08, 0x04, 0x04, 0x78], // 'n'
    [0x38, 0x44, 0x44, 0x44, 0x38], // 'o'
    [0x7C, 0x14, 0x14, 0x14, 0x08], // 'p'
    [0x08, 0x14, 0x14, 0x18, 0x7C], // 'q'
    [0x7C, 0x08, 0x04, 0x04, 0x08], // 'r'
    [0x48, 0x54, 0x54, 0x54, 0x20], // 's'
    [0x04, 0x3F, 0x44, 0x40, 0x20], // 't'
    [0x3C, 0x40, 0x40, 0x20, 0x7C], // 'u'
    [0x1C, 0x20, 0x40, 0x20, 0x1C], // 'v'
    [0x3C, 0x40, 0x30, 0x40, 0x3C], // 'w'
    [0x44, 0x28, 0x10, 0x28, 0x44], // 'x'
    [0x0C, 0x50, 0x50, 0x50, 0x3C], // 'y'
    [0x44, 0x64, 0x54, 0x4C, 0x44], // 'z'
    [0x00, 0x08, 0x36, 0x41, 0x00], // '{'
    [0x00, 0x00, 0x7F, 0x00, 0x00], // '|'
    [0x00, 0x41, 0x36, 0x08, 0x00], // '}'
    [0x08, 0x04, 0x08, 0x10, 0x08], // '~'
];

// ---------------------------------------------------------------------------
// Blending helpers
// ---------------------------------------------------------------------------

/// Composite `src` over `dst` with an extra 0..=255 coverage factor.
#[inline]
fn blend_pixel(dst: u32, src: Rgba8, coverage: u8) -> u32 {
    let a = (u32::from(src.a) * u32::from(coverage) + 127) / 255;
    if a == 0 {
        return dst;
    }
    if a == 255 {
        return Rgba8::new(src.r, src.g, src.b, 255).to_u32();
    }
    let d = Rgba8::from_u32(dst);
    let ia = 255 - a;
    let r = (u32::from(src.r) * a + u32::from(d.r) * ia + 127) / 255;
    let g = (u32::from(src.g) * a + u32::from(d.g) * ia + 127) / 255;
    let b = (u32::from(src.b) * a + u32::from(d.b) * ia + 127) / 255;
    let da = (a + (u32::from(d.a) * ia + 127) / 255).min(255);
    r | (g << 8) | (b << 16) | (da << 24)
}

/// Blend one scanline of coverage values (`0..=max_cov`) with `color`.
fn blend_span_cov(
    row: &mut [u32],
    start: usize,
    end: usize,
    cov: &[u8],
    color: Rgba8,
    max_cov: u8,
) {
    let scale = u32::from(max_cov);
    if scale == 0 {
        return;
    }
    for i in start..end.min(row.len()).min(cov.len()) {
        let c = u32::from(cov[i]);
        if c == 0 {
            continue;
        }
        let a = (c * 255 + scale / 2) / scale;
        if a == 0 {
            continue;
        }
        row[i] = blend_pixel(row[i], color, a.min(255) as u8);
    }
}

/// Build a 256-entry color ramp, as suggested by ARCHITECTURE §10.
fn build_lut(c0: Rgba8, c1: Rgba8) -> [Rgba8; 256] {
    let mut lut = [c0; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = c0.lerp(c1, i as f32 / 255.0);
        i += 1;
    }
    lut
}

#[inline]
fn lut_index(t: f32) -> usize {
    let v = (t * 255.0).round();
    if v <= 0.0 {
        0
    } else if v >= 255.0 {
        255
    } else {
        v as usize
    }
}

// ---------------------------------------------------------------------------
// Scanline edges
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Edge {
    /// Top y (smaller), bottom y (larger), half-open `[y0, y1)`.
    y0: f32,
    y1: f32,
    x0: f32,
    /// `dx / dy`.
    slope: f32,
    /// Winding direction: +1 downwards, -1 upwards.
    dir: i32,
}

fn push_edge(edges: &mut Vec<Edge>, a: Vec2, b: Vec2) {
    if (a.y - b.y).abs() < 1e-6 {
        return;
    }
    let (top, bot, dir) = if a.y < b.y { (a, b, 1) } else { (b, a, -1) };
    edges.push(Edge {
        y0: top.y,
        y1: bot.y,
        x0: top.x,
        slope: (bot.x - top.x) / (bot.y - top.y),
        dir,
    });
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

/// Software 2D renderer. Owns and reuses all scratch buffers.
#[derive(Debug, Default)]
pub struct Renderer2D {
    /// Per-op coverage buffer, `bw * bh` entries, high-water mark kept.
    cov: Vec<u8>,
    /// Flattened contour points and their `(start, len)` ranges.
    pts: Vec<Vec2>,
    ranges: Vec<(usize, usize)>,
    edges: Vec<Edge>,
    crossings: Vec<(f32, i32)>,
    /// Reused path for rounded-rectangle fills.
    path_scratch: Path,
}

impl Renderer2D {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Render every op in `list` into `pixels` (RGBA8 packed as
    /// `Rgba8::to_u32`) and return the union of the rects actually touched.
    ///
    /// `pixels` is treated as opaque straight-alpha RGBA; `stride` is in
    /// pixels. Drawing is clipped to `width × height` and to the buffer length,
    /// so an undersized buffer is safe (it simply clips).
    pub fn render(
        &mut self,
        list: &DisplayList,
        textures: &HandleArena<Texture>,
        pixels: &mut [u32],
        stride: usize,
        width: u32,
        height: u32,
    ) -> Rect {
        if stride == 0 || pixels.is_empty() {
            return Rect::EMPTY;
        }
        let w = (width as usize).min(stride);
        let h = (height as usize).min(pixels.len() / stride);
        if w == 0 || h == 0 {
            return Rect::EMPTY;
        }
        let w = w as i32;
        let h = h as i32;

        let mut damage = Rect::EMPTY;
        for op in list.ops() {
            let touched = match op {
                DrawOp::Rect { rect, color } => self.draw_rect(*rect, *color, pixels, stride, w, h),
                DrawOp::RoundRect {
                    rect,
                    radius,
                    color,
                } => self.draw_round_rect(*rect, *radius, *color, pixels, stride, w, h),
                DrawOp::Image {
                    rect,
                    texture,
                    uv,
                    alpha,
                } => self.draw_image(*rect, *texture, *uv, *alpha, textures, pixels, stride, w, h),
                DrawOp::LinearGradient { rect, c0, c1 } => {
                    self.draw_linear_gradient(*rect, *c0, *c1, pixels, stride, w, h)
                }
                DrawOp::RadialGradient {
                    rect,
                    center,
                    radius,
                    c0,
                    c1,
                } => self
                    .draw_radial_gradient(*rect, *center, *radius, *c0, *c1, pixels, stride, w, h),
                DrawOp::Path { path, color } => self.draw_path(path, *color, pixels, stride, w, h),
                DrawOp::Text {
                    x,
                    y,
                    text,
                    color,
                    scale,
                } => self.draw_text(*x, *y, text, *color, *scale, pixels, stride, w, h),
            };
            if let Some(r) = touched {
                damage = damage.union(r);
            }
        }
        damage
    }

    fn ensure_cov(&mut self, len: usize) {
        if self.cov.len() < len {
            self.cov.resize(len, 0);
        }
    }

    fn draw_rect(
        &mut self,
        rect: Rect,
        color: Rgba8,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        let r = rect.clamp_to(Rect::new(0, 0, w, h));
        if r.is_empty() || color.a == 0 {
            return None;
        }
        if color.a == 255 {
            gfx_simd::fill_rect_u32(pixels, stride, r, color.to_u32());
        } else {
            for y in r.y..r.bottom() {
                let start = y as usize * stride + r.x as usize;
                let end = start + r.w as usize;
                gfx_simd::blend_solid_u32(&mut pixels[start..end], color.to_u32(), r.w as usize);
            }
        }
        Some(r)
    }

    fn draw_round_rect(
        &mut self,
        rect: Rect,
        radius: f32,
        color: Rgba8,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        if rect.is_empty() || color.a == 0 {
            return None;
        }
        let mut path = std::mem::take(&mut self.path_scratch);
        path.clear();
        path.round_rect(rect, radius);
        let out = self.fill_path(&path, color, pixels, stride, w, h);
        self.path_scratch = path;
        out
    }

    fn draw_linear_gradient(
        &mut self,
        rect: Rect,
        c0: Rgba8,
        c1: Rgba8,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        let r = rect.clamp_to(Rect::new(0, 0, w, h));
        if r.is_empty() {
            return None;
        }
        let lut = build_lut(c0, c1);
        let denom = if rect.w > 1 { (rect.w - 1) as f32 } else { 1.0 };
        for y in r.y..r.bottom() {
            let row_start = y as usize * stride;
            for x in r.x..r.right() {
                let t = (x - rect.x) as f32 / denom;
                let color = lut[lut_index(t)];
                let idx = row_start + x as usize;
                pixels[idx] = blend_pixel(pixels[idx], color, 255);
            }
        }
        Some(r)
    }

    fn draw_radial_gradient(
        &mut self,
        rect: Rect,
        center: Vec2,
        radius: f32,
        c0: Rgba8,
        c1: Rgba8,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        let r = rect.clamp_to(Rect::new(0, 0, w, h));
        if r.is_empty() {
            return None;
        }
        let lut = build_lut(c0, c1);
        let inv = if radius.abs() > 1e-6 {
            1.0 / radius.abs()
        } else {
            0.0
        };
        for y in r.y..r.bottom() {
            let row_start = y as usize * stride;
            let dy = (y as f32 + 0.5) - center.y;
            for x in r.x..r.right() {
                let dx = (x as f32 + 0.5) - center.x;
                let t = (dx * dx + dy * dy).sqrt() * inv;
                let color = lut[lut_index(t)];
                let idx = row_start + x as usize;
                pixels[idx] = blend_pixel(pixels[idx], color, 255);
            }
        }
        Some(r)
    }

    fn draw_image(
        &mut self,
        rect: Rect,
        texture: u64,
        uv: Rect,
        alpha: u8,
        textures: &HandleArena<Texture>,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        if alpha == 0 {
            return None;
        }
        let r = rect.clamp_to(Rect::new(0, 0, w, h));
        if r.is_empty() || rect.w <= 0 || rect.h <= 0 {
            return None;
        }
        let handle = Handle::<Texture>::from_raw(texture);
        let tex = textures.get(handle)?;
        if tex.width == 0 || tex.height == 0 {
            return None;
        }
        let inv_w = 1.0 / rect.w as f32;
        let inv_h = 1.0 / rect.h as f32;
        let tex_w = tex.width as f32;
        let tex_h = tex.height as f32;
        for y in r.y..r.bottom() {
            let fy = (y - rect.y) as f32 + 0.5;
            let v = (uv.y as f32 + fy * inv_h * uv.h as f32) / tex_h;
            let row_start = y as usize * stride;
            for x in r.x..r.right() {
                let fx = (x - rect.x) as f32 + 0.5;
                let u = (uv.x as f32 + fx * inv_w * uv.w as f32) / tex_w;
                let color = tex.sample_bilinear(u, v, Wrap::Clamp).mul_alpha(alpha);
                let idx = row_start + x as usize;
                pixels[idx] = blend_pixel(pixels[idx], color, 255);
            }
        }
        Some(r)
    }

    fn draw_text(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        color: Rgba8,
        scale: u32,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        if text.is_empty() || color.a == 0 || x >= w || y >= h {
            return None;
        }
        let s = scale.clamp(1, 64) as i32;
        let line_h = 8 * s;
        let lines: Vec<&str> = text.split('\n').collect();
        let mut max_cols: i64 = 0;
        for line in &lines {
            let cols = line.chars().filter(|c| *c != '\r').count() as i64;
            max_cols = max_cols.max(cols);
        }
        let bw = max_cols.saturating_mul(6 * s as i64);
        let bh = (lines.len() as i64).saturating_mul(line_h as i64);
        if bw <= 0 || bh <= 0 {
            return None;
        }
        let bx0 = x.max(0);
        let by0 = y.max(0);
        let bx1 = (x as i64 + bw).min(w as i64).max(bx0 as i64) as i32;
        let by1 = (y as i64 + bh).min(h as i64).max(by0 as i64) as i32;
        if bx1 <= bx0 || by1 <= by0 {
            return None;
        }
        let cw = (bx1 - bx0) as usize;
        let ch = (by1 - by0) as usize;
        self.ensure_cov(cw * ch);
        self.cov[..cw * ch].fill(0);

        let mut pen_y = y;
        for line in &lines {
            let mut pen_x = x;
            for ch_ in line.chars() {
                if ch_ == '\r' {
                    continue;
                }
                let code = ch_ as u32;
                if (32..=126).contains(&code) {
                    let glyph = &FONT5X7[(code - 32) as usize];
                    for gy in 0..7 {
                        let py0 = pen_y + gy * s;
                        let py1 = py0 + s;
                        if py1 <= by0 || py0 >= by1 {
                            continue;
                        }
                        for gx in 0..5 {
                            if glyph[gx as usize] & (1u8 << gy) == 0 {
                                continue;
                            }
                            let px0 = pen_x + gx * s;
                            let px1 = px0 + s;
                            if px1 <= bx0 || px0 >= bx1 {
                                continue;
                            }
                            let cx0 = px0.max(bx0);
                            let cx1 = px1.min(bx1);
                            let cy0 = py0.max(by0);
                            let cy1 = py1.min(by1);
                            for yy in cy0..cy1 {
                                let row = (yy - by0) as usize * cw;
                                for xx in cx0..cx1 {
                                    self.cov[row + (xx - bx0) as usize] = 255;
                                }
                            }
                        }
                    }
                }
                pen_x = pen_x.saturating_add(6 * s);
            }
            pen_y = pen_y.saturating_add(line_h);
        }

        self.composite_cov(bx0, by0, cw, ch, 255, color, pixels, stride)
    }

    fn draw_path(
        &mut self,
        path: &Path,
        color: Rgba8,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        self.fill_path(path, color, pixels, stride, w, h)
    }

    fn fill_path(
        &mut self,
        path: &Path,
        color: Rgba8,
        pixels: &mut [u32],
        stride: usize,
        w: i32,
        h: i32,
    ) -> Option<Rect> {
        if color.a == 0 || path.is_empty() {
            return None;
        }
        flatten_contours(path, DEFAULT_TOLERANCE, &mut self.pts, &mut self.ranges);
        if self.pts.len() < 2 || self.ranges.is_empty() {
            return None;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in &self.pts {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        if !min_x.is_finite() || !min_y.is_finite() {
            return None;
        }
        // One extra pixel of margin for anti-aliased rows/columns.
        let bx0 = (min_x.floor() as i32 - 1).max(0);
        let by0 = (min_y.floor() as i32 - 1).max(0);
        let bx1 = (max_x.ceil() as i32 + 1).min(w);
        let by1 = (max_y.ceil() as i32 + 1).min(h);
        if bx1 <= bx0 || by1 <= by0 {
            return None;
        }
        let cw = (bx1 - bx0) as usize;
        let ch = (by1 - by0) as usize;
        self.ensure_cov(cw * ch);
        self.cov[..cw * ch].fill(0);

        self.edges.clear();
        for &(start, len) in &self.ranges {
            if len < 2 {
                continue;
            }
            for i in 0..len {
                let a = self.pts[start + i];
                let b = self.pts[start + (i + 1) % len];
                push_edge(&mut self.edges, a, b);
            }
        }
        if self.edges.is_empty() {
            return None;
        }

        self.rasterize_coverage(bx0, by0, cw, ch);
        self.composite_cov(bx0, by0, cw, ch, AA_SUBSAMPLES as u8, color, pixels, stride)
    }

    fn rasterize_coverage(&mut self, bx0: i32, by0: i32, cw: usize, ch: usize) {
        let x_limit = bx0 + cw as i32;
        for ly in 0..ch {
            let gy = by0 + ly as i32;
            for s in 0..AA_SUBSAMPLES {
                let sy = gy as f32 + (s as f32 + 0.5) / AA_SUBSAMPLES as f32;
                self.crossings.clear();
                for e in &self.edges {
                    if sy >= e.y0 && sy < e.y1 {
                        let x = e.x0 + (sy - e.y0) * e.slope;
                        self.crossings.push((x, e.dir));
                    }
                }
                if self.crossings.len() < 2 {
                    continue;
                }
                self.crossings
                    .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));
                let mut wind = 0i32;
                let n = self.crossings.len();
                for i in 0..n {
                    wind += self.crossings[i].1;
                    if wind == 0 || i + 1 >= n {
                        continue;
                    }
                    let xa = self.crossings[i].0;
                    let xb = self.crossings[i + 1].0;
                    if xb <= xa {
                        continue;
                    }
                    let start = ((xa - 0.5).ceil() as i32).max(bx0);
                    let end = ((xb - 0.5).ceil() as i32).min(x_limit);
                    for px in start..end {
                        let idx = ly * cw + (px - bx0) as usize;
                        self.cov[idx] = self.cov[idx].saturating_add(1);
                    }
                }
            }
        }
    }

    /// Blend a coverage buffer (scaled by `max_cov`) into the target and return
    /// the tight rect of pixels that actually had non-zero coverage.
    fn composite_cov(
        &self,
        bx0: i32,
        by0: i32,
        cw: usize,
        ch: usize,
        max_cov: u8,
        color: Rgba8,
        pixels: &mut [u32],
        stride: usize,
    ) -> Option<Rect> {
        if cw == 0 || ch == 0 || self.cov.len() < cw * ch {
            return None;
        }
        let mut min_x = cw;
        let mut max_x = 0usize;
        let mut min_y = ch;
        let mut max_y = 0usize;
        let mut any = false;
        for ly in 0..ch {
            let row = &self.cov[ly * cw..ly * cw + cw];
            for (lx, &c) in row.iter().enumerate() {
                if c != 0 {
                    any = true;
                    min_x = min_x.min(lx);
                    max_x = max_x.max(lx);
                    min_y = min_y.min(ly);
                    max_y = max_y.max(ly);
                }
            }
        }
        if !any {
            return None;
        }
        for ly in min_y..=max_y {
            let gy = by0 + ly as i32;
            let base = gy as usize * stride + bx0 as usize;
            let cov_row = &self.cov[ly * cw..ly * cw + cw];
            let px_row = &mut pixels[base..base + cw];
            blend_span_cov(px_row, 0, cw, cov_row, color, max_cov);
        }
        Some(Rect::new(
            bx0 + min_x as i32,
            by0 + min_y as i32,
            (max_x - min_x + 1) as i32,
            (max_y - min_y + 1) as i32,
        ))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(w: u32, h: u32) -> Vec<u32> {
        vec![Rgba8::BLACK.to_u32(); (w * h) as usize]
    }

    fn px(buf: &[u32], w: usize, x: usize, y: usize) -> Rgba8 {
        Rgba8::from_u32(buf[y * w + x])
    }

    fn changed(buf: &[u32], bg: u32) -> usize {
        buf.iter().filter(|&&p| p != bg).count()
    }

    // -- damage ------------------------------------------------------------

    #[test]
    fn damage_count_limit_merges() {
        let mut d = DamageTracker::with_limits(2, 1.0);
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(100, 0, 10, 10));
        assert_eq!(d.rects().len(), 2);
        d.add(Rect::new(200, 0, 10, 10));
        assert_eq!(d.rects().len(), 1);
        assert_eq!(d.merged(), Some(Rect::new(0, 0, 210, 10)));
        assert_eq!(d.total_area(), 2100);
    }

    #[test]
    fn damage_scattered_does_not_merge() {
        let mut d = DamageTracker::new();
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(100, 100, 10, 10));
        assert_eq!(d.rects().len(), 2);
        assert_eq!(d.total_area(), 200);
        assert_eq!(d.merged(), Some(Rect::new(0, 0, 110, 110)));
    }

    #[test]
    fn damage_dense_merges() {
        let mut d = DamageTracker::with_limits(8, 0.5);
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(0, 0, 10, 10));
        assert_eq!(d.rects().len(), 1);
        assert_eq!(d.merged(), Some(Rect::new(0, 0, 10, 10)));
        assert_eq!(d.total_area(), 100);
    }

    #[test]
    fn damage_take_and_clear() {
        let mut d = DamageTracker::new();
        assert!(d.is_empty());
        assert_eq!(d.take_merged(), None);
        d.add(Rect::EMPTY);
        assert!(d.is_empty());
        d.add(Rect::new(1, 2, 3, 4));
        assert_eq!(d.take_merged(), Some(Rect::new(1, 2, 3, 4)));
        assert!(d.is_empty());
        assert_eq!(d.merged(), None);
    }

    // -- path flattening ---------------------------------------------------

    #[test]
    fn flatten_rect_contour() {
        let mut p = Path::new();
        p.rect(Rect::new(0, 0, 10, 10));
        let mut out = vec![Vec2::new(-5.0, -5.0)];
        flatten_path(&p, 0.1, &mut out);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0], Vec2::new(0.0, 0.0));
        assert_eq!(out[4], out[0]);
        assert!(out.contains(&Vec2::new(10.0, 0.0)));
        assert!(out.contains(&Vec2::new(10.0, 10.0)));
        assert!(out.contains(&Vec2::new(0.0, 10.0)));
    }

    #[test]
    fn flatten_circle_contour() {
        let mut p = Path::new();
        p.circle_xy(50.0, 50.0, 10.0);
        let mut out = Vec::new();
        flatten_path(&p, 0.1, &mut out);
        assert!(out.len() > 16, "got {} points", out.len());
        assert_eq!(out.first(), out.last());
        for q in &out {
            assert!(q.x >= 39.9 && q.x <= 60.1, "x out of range: {q:?}");
            assert!(q.y >= 39.9 && q.y <= 60.1, "y out of range: {q:?}");
        }
        assert_eq!(p.bounds(), Rect::new(40, 40, 20, 20));
    }

    #[test]
    fn flatten_quad_endpoints() {
        let mut p = Path::new();
        p.move_to(0.0, 0.0).quad_to(5.0, 10.0, 10.0, 0.0);
        let mut out = Vec::new();
        flatten_path(&p, 0.01, &mut out);
        assert!(out.len() > 3);
        assert_eq!(out[0], Vec2::new(0.0, 0.0));
        assert_eq!(out[out.len() - 2], Vec2::new(10.0, 0.0));
        assert_eq!(out[out.len() - 1], out[0]);
    }

    #[test]
    fn empty_path_bounds() {
        let p = Path::new();
        assert!(p.is_empty());
        assert_eq!(p.bounds(), Rect::EMPTY);
    }

    // -- anti-aliasing -----------------------------------------------------

    #[test]
    fn aa_rect_center_edge_outside() {
        let w = 64u32;
        let h = 64u32;
        let mut buf = canvas(w, h);
        let mut path = Path::new();
        path.rect_f32(10.3, 10.3, 10.0, 10.0);
        let mut list = DisplayList::new();
        list.path(path, Rgba8::RED);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
        assert!(!dmg.is_empty());

        assert_eq!(px(&buf, w as usize, 12, 12), Rgba8::RED);
        let edge = px(&buf, w as usize, 10, 10);
        assert!(edge.r > 0 && edge.r < 255, "edge coverage {edge:?}");
        assert_eq!(px(&buf, w as usize, 9, 12), Rgba8::BLACK);
        assert_eq!(px(&buf, w as usize, 19, 12), Rgba8::RED);
        assert_eq!(px(&buf, w as usize, 20, 12), Rgba8::BLACK);
    }

    #[test]
    fn aa_circle_center_edge_outside() {
        let w = 64u32;
        let h = 64u32;
        let mut buf = canvas(w, h);
        let mut path = Path::new();
        path.circle_xy(32.3, 32.3, 10.0);
        let mut list = DisplayList::new();
        list.path(path, Rgba8::RED);
        let mut r = Renderer2D::new();
        r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);

        assert_eq!(px(&buf, w as usize, 32, 32), Rgba8::RED);
        let edge = px(&buf, w as usize, 32, 22);
        assert!(edge.r > 0 && edge.r < 255, "circle edge coverage {edge:?}");
        assert_eq!(px(&buf, w as usize, 32, 21), Rgba8::BLACK);
        assert_eq!(px(&buf, w as usize, 0, 0), Rgba8::BLACK);
    }

    #[test]
    fn path_rect_damage_is_tight() {
        let w = 64u32;
        let h = 64u32;
        let mut buf = canvas(w, h);
        let mut path = Path::new();
        path.rect(Rect::new(10, 10, 20, 20));
        let mut list = DisplayList::new();
        list.path(path, Rgba8::RED);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
        assert_eq!(dmg, Rect::new(10, 10, 20, 20));
        assert_eq!(px(&buf, w as usize, 15, 15), Rgba8::RED);
    }

    // -- solid / gradients -------------------------------------------------

    #[test]
    fn solid_rect_and_alpha() {
        let w = 32u32;
        let mut buf = canvas(w, w);
        let mut list = DisplayList::new();
        list.rect(Rect::new(0, 0, 16, 16), Rgba8::new(255, 255, 255, 128));
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, w);
        assert_eq!(dmg, Rect::new(0, 0, 16, 16));
        let c = px(&buf, w as usize, 8, 8);
        assert!(c.r >= 120 && c.r <= 136, "alpha blend {c:?}");
    }

    #[test]
    fn linear_gradient_endpoints() {
        let w = 100u32;
        let h = 10u32;
        let mut buf = canvas(w, h);
        let mut list = DisplayList::new();
        list.linear_gradient(Rect::new(0, 0, 100, 10), Rgba8::RED, Rgba8::BLUE);
        let mut r = Renderer2D::new();
        r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
        assert_eq!(px(&buf, w as usize, 0, 5), Rgba8::RED);
        assert_eq!(px(&buf, w as usize, 99, 5), Rgba8::BLUE);
        let mid = px(&buf, w as usize, 50, 5);
        assert!(mid.r > 0 && mid.b > 0, "mid gradient {mid:?}");
    }

    #[test]
    fn radial_gradient_endpoints() {
        let w = 100u32;
        let h = 100u32;
        let mut buf = canvas(w, h);
        let mut list = DisplayList::new();
        list.radial_gradient(
            Rect::new(0, 0, 100, 100),
            Vec2::new(50.5, 50.5),
            50.0,
            Rgba8::WHITE,
            Rgba8::BLUE,
        );
        let mut r = Renderer2D::new();
        r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
        assert_eq!(px(&buf, w as usize, 50, 50), Rgba8::WHITE);
        assert_eq!(px(&buf, w as usize, 0, 0), Rgba8::BLUE);
    }

    #[test]
    fn round_rect_corners_are_cut() {
        let w = 64u32;
        let mut buf = canvas(w, w);
        let mut list = DisplayList::new();
        list.round_rect(Rect::new(10, 10, 20, 20), 10.0, Rgba8::RED);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, w);
        assert!(!dmg.is_empty());
        assert_eq!(px(&buf, w as usize, 20, 20), Rgba8::RED);
        assert_eq!(px(&buf, w as usize, 11, 11), Rgba8::BLACK);
        assert!(dmg.x >= 10 && dmg.right() <= 30 && dmg.y >= 10 && dmg.bottom() <= 30);
    }

    // -- text --------------------------------------------------------------

    #[test]
    fn text_produces_coverage_and_newlines() {
        let w = 128u32;
        let h = 64u32;
        let mut buf = canvas(w, h);
        let mut list = DisplayList::new();
        list.text(5, 5, "Hi\nA", Rgba8::WHITE, 2);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
        assert!(!dmg.is_empty());
        assert!(changed(&buf, Rgba8::BLACK.to_u32()) > 0);
        // Second line starts at y = 5 + 8*2 = 21.
        let mut second_line = 0;
        for y in 21..35usize {
            for x in 5..17usize {
                if px(&buf, w as usize, x, y) != Rgba8::BLACK {
                    second_line += 1;
                }
            }
        }
        assert!(second_line > 0, "newline did not advance");
        assert!(dmg.y <= 5 && dmg.bottom() >= 35);
    }

    #[test]
    fn text_space_only_is_empty_damage() {
        let w = 64u32;
        let mut buf = canvas(w, w);
        let mut list = DisplayList::new();
        list.text(5, 5, "   ", Rgba8::WHITE, 1);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, w);
        assert_eq!(dmg, Rect::EMPTY);
        assert_eq!(changed(&buf, Rgba8::BLACK.to_u32()), 0);
    }

    // -- images ------------------------------------------------------------

    #[test]
    fn image_alpha_blend_and_damage() {
        let w = 16u32;
        let mut buf = canvas(w, w);
        let mut arena: HandleArena<Texture> = HandleArena::new();
        let handle = arena.insert(Texture::solid(4, 4, Rgba8::WHITE));
        let mut list = DisplayList::new();
        list.image(Rect::new(0, 0, 8, 8), handle, Rect::new(0, 0, 4, 4), 128);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &arena, &mut buf, w as usize, w, w);
        assert_eq!(dmg, Rect::new(0, 0, 8, 8));
        let c = px(&buf, w as usize, 4, 4);
        assert!(c.r >= 126 && c.r <= 130, "image alpha {c:?}");
        assert!(c.r == c.g && c.g == c.b);
    }

    #[test]
    fn missing_texture_draws_nothing() {
        let w = 16u32;
        let mut buf = canvas(w, w);
        let mut list = DisplayList::new();
        let bogus = Handle::<Texture>::from_raw(0xDEAD_BEEF_0000_0001);
        list.image(Rect::new(0, 0, 8, 8), bogus, Rect::new(0, 0, 4, 4), 255);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, w);
        assert_eq!(dmg, Rect::EMPTY);
    }

    // -- damage from render ------------------------------------------------

    #[test]
    fn render_damage_is_tight() {
        let w = 64u32;
        let mut buf = canvas(w, w);
        let mut list = DisplayList::new();
        list.rect(Rect::new(10, 10, 20, 20), Rgba8::RED);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, w);
        assert_eq!(dmg, Rect::new(10, 10, 20, 20));

        // Partially off-screen rect clips to the target.
        let mut buf2 = canvas(w, w);
        let mut list2 = DisplayList::new();
        list2.rect(Rect::new(-5, -5, 10, 10), Rgba8::GREEN);
        let dmg2 = r.render(&list2, &HandleArena::new(), &mut buf2, w as usize, w, w);
        assert_eq!(dmg2, Rect::new(0, 0, 5, 5));
    }

    #[test]
    fn render_unions_multiple_ops() {
        let w = 64u32;
        let mut buf = canvas(w, w);
        let mut list = DisplayList::new();
        list.rect(Rect::new(2, 3, 4, 5), Rgba8::RED);
        list.rect(Rect::new(20, 10, 6, 7), Rgba8::BLUE);
        let mut r = Renderer2D::new();
        let dmg = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, w);
        assert_eq!(dmg, Rect::new(2, 3, 24, 14));
    }

    // -- scratch reuse -----------------------------------------------------

    #[test]
    fn repeated_renders_reuse_scratch() {
        let w = 128u32;
        let h = 96u32;
        let mut buf = canvas(w, h);
        let mut list = DisplayList::new();
        list.rect(Rect::new(4, 4, 30, 20), Rgba8::new(10, 200, 40, 255));
        let mut p = Path::new();
        p.circle_xy(64.0, 48.0, 20.0);
        list.path(p, Rgba8::RED);
        list.text(8, 60, "reuse", Rgba8::WHITE, 1);
        list.linear_gradient(Rect::new(70, 10, 50, 30), Rgba8::BLUE, Rgba8::GREEN);

        let mut r = Renderer2D::new();
        let mut first = None;
        for _ in 0..5 {
            let d = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
            match first {
                None => first = Some(d),
                Some(f) => assert_eq!(d, f),
            }
        }
        let cap = r.cov.capacity();
        for _ in 0..50 {
            let _ = r.render(&list, &HandleArena::new(), &mut buf, w as usize, w, h);
        }
        assert_eq!(r.cov.capacity(), cap, "coverage scratch grew");
        assert!(!first.unwrap_or(Rect::EMPTY).is_empty());
    }
}
