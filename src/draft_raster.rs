//! Exact draft rasterization in document coordinates. A preview is the same
//! edit on just the active layer's clipped tile, then flattened in layer order.
//! Translating control points before rounding creates seams (for example
//! halves of a triangle rounded on opposite sides of a tile's origin).
use super::{
    Brush, Color, Document, MAX_BRUSH, MAX_SIDE, Point, Rect, Shape, blend_slice, clip, over,
    paint_coverage, sample_curve, shape_path, sweep, sweep_at,
};

impl Rect {
    // Receiver must be a non-empty region inside the document. Input points
    // are not trusted, including during drags outside the application.
    fn around(self, a: Point, b: Point, size: u32) -> Option<Rect> {
        let pad = (size.clamp(1, MAX_BRUSH) / 2) as i32 + 2;
        let x = self.x.max(a.0.min(b.0).saturating_sub(pad));
        let y = self.y.max(a.1.min(b.1).saturating_sub(pad));
        let right = (self.x + self.w as i32).min(a.0.max(b.0).saturating_add(pad + 1));
        let bottom = (self.y + self.h as i32).min(a.1.max(b.1).saturating_add(pad + 1));
        (x < right && y < bottom).then(|| Rect {
            x,
            y,
            w: (right - x) as u32,
            h: (bottom - y) as u32,
        })
    }

    fn offset(self, x: i32, y: i32) -> usize {
        (y - self.y) as usize * self.w as usize + (x - self.x) as usize
    }
}

impl Document {
    /// Fully composited replacement pixels, not a second translucent overlay.
    /// The caller supplies one visible tile at a time; no canvas-sized clone,
    /// undo checkpoint or brush state is created when a handle moves.
    #[allow(clippy::too_many_arguments)]
    pub fn shape_preview(
        &self,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        tile: Rect,
    ) -> Option<(Rect, Vec<u8>)> {
        let r = self
            .preview_bounds(outline, fill, tile)?
            .around(from, to, size)?;
        self.render_preview(r, |raster| {
            raster.shape(kind, from, to, size, outline, fill)
        })
    }

    /// Clockwise rotation in radians around the midpoint of the two pixel
    /// centres. Invalid angles and full turns keep the original raster.
    #[allow(clippy::too_many_arguments)]
    pub fn shape_rotated(
        &mut self,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        angle: f64,
    ) {
        let Some(rotation) = Rotation::new(from, to, angle) else {
            return self.shape(kind, from, to, size, outline, fill);
        };
        let draw = RotatedShape {
            kind,
            from,
            to,
            size: size.clamp(1, MAX_BRUSH),
            outline,
            fill,
            rotation,
        };
        draw.render(&mut self.raster());
    }

    /// Preview counterpart of shape_rotated; returns a composited tile.
    #[allow(clippy::too_many_arguments)]
    pub fn shape_preview_rotated(
        &self,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        angle: f64,
        tile: Rect,
    ) -> Option<(Rect, Vec<u8>)> {
        let Some(rotation) = Rotation::new(from, to, angle) else {
            return self.shape_preview(kind, from, to, size, outline, fill, tile);
        };
        let draw = RotatedShape {
            kind,
            from,
            to,
            size: size.clamp(1, MAX_BRUSH),
            outline,
            fill,
            rotation,
        };
        let r = draw.bounds(self.preview_bounds(outline, fill, tile)?)?;
        self.render_preview(r, |raster| draw.render(raster))
    }

    /// A closed polygon with exactly the same geometry/fill as polygon().
    pub fn polygon_preview(
        &self,
        pts: &[Point],
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        tile: Rect,
    ) -> Option<(Rect, Vec<u8>)> {
        let &(x, y) = pts.first()?;
        let (mut lo, mut hi) = ((x, y), (x, y));
        for &(x, y) in &pts[1..] {
            lo = (lo.0.min(x), lo.1.min(y));
            hi = (hi.0.max(x), hi.1.max(y));
        }
        let r = self
            .preview_bounds(outline, fill, tile)?
            .around(lo, hi, size)?;
        self.render_preview(r, |raster| {
            raster.path(pts, size.clamp(1, MAX_BRUSH), outline, fill, true)
        })
    }

    fn preview_bounds(
        &self,
        outline: Option<Color>,
        fill: Option<Color>,
        tile: Rect,
    ) -> Option<Rect> {
        if !self.layers[self.active].visible || !outline.into_iter().chain(fill).any(|c| c[3] != 0)
        {
            return None;
        }
        let (x, y, _, _, w, h) = clip(tile.x, tile.y, tile.w, tile.h, self.width, self.height)?;
        Some(Rect {
            x: x as i32,
            y: y as i32,
            w: w as u32,
            h: h as u32,
        })
    }

    fn render_preview(
        &self,
        r: Rect,
        render: impl FnOnce(&mut Raster<'_>),
    ) -> Option<(Rect, Vec<u8>)> {
        let mut pixels = self.copy_rect(r);
        render(&mut Raster {
            bounds: r,
            pixels: pixels.as_chunks_mut::<4>().0,
        });
        Some((r, self.composite_preview(r, pixels)))
    }

    /// Flatten a modified active-layer tile without re-associating alpha
    /// blends: each source-over rounds independently. As in flatten(), copy
    /// the first visible layer verbatim (even RGB underneath alpha zero).
    pub(crate) fn composite_preview(&self, r: Rect, mut active: Vec<u8>) -> Vec<u8> {
        if !Self::valid_size(r.w, r.h)
            || r.x < 0
            || r.y < 0
            || r.x as u32 + r.w > self.width
            || r.y as u32 + r.h > self.height
            || active.len() != r.w as usize * r.h as usize * 4
        {
            return Vec::new();
        }
        let stride = r.w as usize * 4;
        let mut visible = self.layers.iter().enumerate().filter(|(_, l)| l.visible);
        let Some((bottom, layer)) = visible.next() else {
            active.fill(0);
            return active;
        };
        // One scratch row suffices even for a deeply nested stack.
        let mut scratch = vec![0; if bottom == self.active { 0 } else { stride }];
        for (j, row) in active.chunks_exact_mut(stride).enumerate() {
            let start = ((r.y as usize + j) * self.width as usize + r.x as usize) * 4;
            if bottom != self.active {
                scratch.copy_from_slice(row);
                row.copy_from_slice(&layer.pixels[start..start + stride]);
            }
            for (i, l) in visible.clone() {
                let src = if i == self.active {
                    &scratch
                } else {
                    &l.pixels[start..start + stride]
                };
                blend_slice(row, src);
            }
        }
        active
    }

    fn raster(&mut self) -> Raster<'_> {
        self.tip = None;
        Raster {
            bounds: Rect {
                x: 0,
                y: 0,
                w: self.width,
                h: self.height,
            },
            pixels: self.layers[self.active].pixels.as_chunks_mut::<4>().0,
        }
    }

    pub fn shape(
        &mut self,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
    ) {
        self.raster().shape(kind, from, to, size, outline, fill);
    }

    /// Closed polygon, even-odd winding (including self-intersections).
    pub fn polygon(
        &mut self,
        pts: &[Point],
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
    ) {
        self.raster()
            .path(pts, size.clamp(1, MAX_BRUSH), outline, fill, true);
    }
}

struct Raster<'a> {
    bounds: Rect,
    pixels: &'a mut [Color],
}

fn fill_span(pixels: &mut [Color], color: Color) {
    if color[3] == 255 {
        pixels.fill(color);
    } else {
        for p in pixels {
            over(p, color);
        }
    }
}

impl Raster<'_> {
    fn line(&mut self, a: Point, b: Point, size: u32, ink: Color) {
        let r = self.bounds;
        sweep(r, Brush::Brush, a, b, size, ink, |x, y, c| {
            over(&mut self.pixels[r.offset(x, y)], c)
        });
    }

    fn line_at(&mut self, a: FPoint, b: FPoint, size: u32, ink: Color, shift: FPoint) {
        let r = self.bounds;
        let add = |p: FPoint| (p.0 + shift.0, p.1 + shift.1);
        sweep_at(r, Brush::Brush, add(a), add(b), size, ink, |x, y, c| {
            over(&mut self.pixels[r.offset(x, y)], c)
        });
    }

    fn path(
        &mut self,
        pts: &[Point],
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        closed: bool,
    ) {
        let pts: Vec<_> = pts.iter().copied().map(float_pt).collect();
        let delta = if size.is_multiple_of(2) { 0.5 } else { 0. };
        self.path_at(&pts, size, outline, fill, closed, (delta, delta));
    }

    fn path_at(
        &mut self,
        pts: &[FPoint],
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        closed: bool,
        shift: FPoint,
    ) {
        if pts.is_empty() {
            return;
        }
        if pts.len() < 3 {
            if let Some(ink) = outline.or(fill) {
                self.line_at(pts[0], pts[pts.len() - 1], size, ink, shift);
            }
            return;
        }
        let edges = || {
            pts.iter()
                .copied()
                .zip(pts.iter().copied().cycle().skip(1))
                .take(if closed { pts.len() } else { pts.len() - 1 })
        };
        let r = self.bounds;
        let mut min = pts[0];
        let mut max = pts[0];
        for &(x, y) in &pts[1..] {
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }
        let bound = |p: FPoint, upper| {
            if upper {
                (p.0.ceil() as i32, p.1.ceil() as i32)
            } else {
                (p.0.floor() as i32, p.1.floor() as i32)
            }
        };
        let Some(area) = r.around(bound(min, false), bound(max, true), size) else {
            return;
        };
        if let Some(color) = fill {
            let mut xs = Vec::with_capacity(pts.len().min(4096));
            let ymin = (min.1.ceil() as i32).max(r.y);
            let ymax = (max.1.floor() as i32).min(r.y + r.h as i32 - 1);
            for y in ymin..=ymax {
                xs.clear();
                let scan = f64::from(y) - if f64::from(y) == max.1 { 1e-6 } else { 0.0 };
                for ((x0, y0), (x1, y1)) in edges() {
                    if (y0 > scan) != (y1 > scan) {
                        let t = (scan - y0) / (y1 - y0);
                        xs.push(x0 + (x1 - x0) * t);
                    }
                }
                xs.sort_unstable_by(f64::total_cmp);
                // Adjacent spans can share a rounded vertex. Paint it once.
                let mut next = r.x;
                for span in xs.as_chunks::<2>().0 {
                    let a = ((span[0] - 1e-6).ceil() as i32).max(next);
                    let b = ((span[1] + 1e-6).floor() as i32).min(r.x + r.w as i32 - 1);
                    if b >= a {
                        fill_span(&mut self.pixels[r.offset(a, y)..=r.offset(b, y)], color);
                        next = b + 1;
                    }
                }
            }
        }
        let Some(color) = outline.filter(|c| c[3] > 0) else {
            return;
        };
        // A path is one stroke, not a stack of translucent segments. Combine
        // coverage before blending at joins and self-intersections. Even a
        // full-canvas commit needs at most one MiB for the coverage stencil.
        const MAX_STENCIL: usize = 1024 * 1024;
        let width = area.w as usize;
        let rows = (MAX_STENCIL / width).min(area.h as usize);
        let mut mask = vec![0u8; width * rows];
        let bottom = area.y + area.h as i32;
        for y in (area.y..bottom).step_by(rows) {
            let band = Rect {
                y,
                h: (bottom - y).min(rows as i32) as u32,
                ..area
            };
            let mask = &mut mask[..width * band.h as usize];
            mask.fill(0);
            for (p, q) in edges() {
                if p != q {
                    let add = |p: FPoint| (p.0 + shift.0, p.1 + shift.1);
                    sweep_at(
                        band,
                        Brush::Brush,
                        add(p),
                        add(q),
                        size,
                        color,
                        |x, y, ink| {
                            let alpha = &mut mask[band.offset(x, y)];
                            *alpha = (*alpha).max(ink[3]);
                        },
                    );
                }
            }
            for (j, row) in mask.chunks_exact(width).enumerate() {
                let start = r.offset(area.x, y + j as i32);
                for (p, &alpha) in self.pixels[start..start + width].iter_mut().zip(row) {
                    if alpha > 0 {
                        let mut ink = color;
                        ink[3] = alpha;
                        over(p, ink);
                    }
                }
            }
        }
    }

    fn shape(
        &mut self,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
    ) {
        let Some(ink) = outline.or(fill) else { return };
        let size = size.clamp(1, MAX_BRUSH);
        let x0 = f64::from(from.0.min(to.0));
        let y0 = f64::from(from.1.min(to.1));
        let x1 = f64::from(from.0.max(to.0));
        let y1 = f64::from(from.1.max(to.1));
        let (w, h) = (x1 - x0, y1 - y0);
        if kind == Shape::Line || w == 0.0 || h == 0.0 {
            self.line(from, to, size, ink);
            return;
        }
        if kind == Shape::Curve {
            let mut path = vec![from];
            sample_curve(from, (from.0, to.1), (to.0, from.1), to, |_, p| {
                path.push(p)
            });
            self.path(&path, size, Some(ink), None, false);
            return;
        }
        if !matches!(
            kind,
            Shape::Rectangle | Shape::RoundedRectangle | Shape::Ellipse
        ) {
            self.path(&shape_path(kind, from, to), size, outline, fill, true);
            return;
        }
        let bounds = self.bounds;
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let (rx, ry) = (w / 2.0, h / 2.0);
        let corner = if kind == Shape::RoundedRectangle {
            (rx.min(ry) * 0.35).min(36.0)
        } else {
            0.0
        };
        let half = if outline.is_some() {
            f64::from(size) / 2.0
        } else {
            0.0
        };
        let top = ((y0 - half - 1.0).floor() as i32).max(bounds.y);
        let bottom = ((y1 + half + 1.0).ceil() as i32).min(bounds.y + bounds.h as i32 - 1);
        let left = ((x0 - half - 1.0).floor() as i32).max(bounds.x);
        let right = ((x1 + half + 1.0).ceil() as i32).min(bounds.x + bounds.w as i32 - 1);

        if left > right {
            return;
        }
        // Evaluate distance only across a narrow contour. The interior
        // of a full-HD oval can be copied as spans instead of computing
        // two square roots for each of its two million pixels. Bounds
        // follow from |grad r| <= 1 / min(rx,ry) for a normalized ellipse.
        let band = half + 1.0;
        let threshold = band / rx.min(ry);
        let clipped = |x: f64| (x as i32).clamp(left, right + 1);
        for y in top..=bottom {
            let v = (f64::from(y) - cy).abs();
            let (outer, inner) = if kind == Shape::Ellipse {
                let scaled = v / ry;
                let hi = 1.0 + threshold;
                let lo = 1.0 - threshold;
                if scaled > hi {
                    continue;
                }
                let span = |r: f64| rx * (r * r - scaled * scaled).max(0.0).sqrt();
                (span(hi), if scaled < lo { span(lo) } else { -1.0 })
            } else {
                let inner = if v > ry - band {
                    -1.0
                } else if v > ry - corner {
                    rx - corner - band
                } else {
                    rx - band
                };
                (rx + band, inner)
            };
            let begin = clipped((cx - outer).floor());
            let end = clipped((cx + outer).ceil() + 1.0);
            if begin >= end {
                continue;
            }
            let (mid0, mid1) = if inner >= 0.0 {
                (
                    clipped((cx - inner).ceil()),
                    clipped((cx + inner).floor() + 1.0),
                )
            } else {
                (begin, begin)
            };
            if let (Some(c), true) = (fill, mid0 < mid1) {
                fill_span(
                    &mut self.pixels[bounds.offset(mid0, y)..bounds.offset(mid1, y)],
                    c,
                );
            }
            for x in (begin..mid0).chain(mid1..end) {
                let u = (f64::from(x) - cx).abs();
                let distance = conic_distance(kind == Shape::Ellipse, rx, ry, corner, u, v);
                let dst = &mut self.pixels[bounds.offset(x, y)];
                if let Some(c) = fill {
                    paint_coverage(dst, c, 1.0 - distance);
                }
                if let Some(c) = outline {
                    paint_coverage(dst, c, half + 0.5 - distance.abs());
                }
            }
        }
    }
}

type FPoint = (f64, f64);

fn float_pt(p: Point) -> FPoint {
    (f64::from(p.0), f64::from(p.1))
}

#[derive(Clone, Copy)]
struct Rotation {
    center: FPoint,
    sin: f64,
    cos: f64,
    align_grid: bool,
}

impl Rotation {
    fn new(from: Point, to: Point, angle: f64) -> Option<Self> {
        use std::f64::consts::{FRAC_PI_2, TAU};
        if !angle.is_finite() {
            return None;
        }
        let angle = angle % TAU;
        let quarter = (angle / FRAC_PI_2).round();
        let exact = (angle - quarter * FRAC_PI_2).abs() <= 1e-12;
        let k = (quarter as i32).rem_euclid(4);
        if exact && k == 0 {
            return None;
        }
        let (a, b) = (float_pt(from), float_pt(to));
        let center = ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5);
        let (sin, cos) = if exact {
            match k {
                1 => (1., 0.),
                2 => (0., -1.),
                3 => (-1., 0.),
                _ => unreachable!(),
            }
        } else {
            angle.sin_cos()
        };
        // At a quarter turn, mixed integer/half-integer centre coordinates
        // change the pixel lattice. In that case rasterize on the new grid.
        let origin = (
            center.0 - cos * center.0 - sin * center.1,
            center.1 - cos * center.1 + sin * center.0,
        );
        // Pick the exact grid once for the shape, never per preview tile.
        // Leave room for all legal destination samples and the exclusive edge.
        let safe = f64::from(i32::MIN + MAX_SIDE as i32)..=f64::from(i32::MAX - MAX_SIDE as i32);
        let align_grid = exact
            && (k == 2 || (center.0 - center.1).fract() == 0.)
            && safe.contains(&origin.0)
            && safe.contains(&origin.1);
        Some(Self {
            center,
            sin,
            cos,
            align_grid,
        })
    }

    fn forward(self, p: FPoint) -> FPoint {
        let (x, y) = (p.0 - self.center.0, p.1 - self.center.1);
        (
            self.center.0 + self.cos * x - self.sin * y,
            self.center.1 + self.sin * x + self.cos * y,
        )
    }

    // Brush(t) uses a half-pixel translation for even sizes; rotate that
    // translation too so the outline and inside do not separate when turned.
    fn nib_shift(self, size: u32) -> FPoint {
        if size.is_multiple_of(2) {
            ((self.cos - self.sin) * 0.5, (self.sin + self.cos) * 0.5)
        } else {
            (0., 0.)
        }
    }

    fn inverse_local(self, x: f64, y: f64) -> FPoint {
        let (x, y) = (x - self.center.0, y - self.center.1);
        (self.cos * x + self.sin * y, self.cos * y - self.sin * x)
    }

    fn grid_map(self, tile: Rect) -> Option<GridMap> {
        if !self.align_grid {
            return None;
        }
        let (x, y) = self.inverse_local(f64::from(tile.x), f64::from(tile.y));
        let (x, y) = ((x + self.center.0) as i64, (y + self.center.1) as i64);
        let (dx, dy) = (self.cos as i64, -(self.sin as i64));
        let (ex, ey) = (self.sin as i64, self.cos as i64);
        let (w, h) = (i64::from(tile.w) - 1, i64::from(tile.h) - 1);
        let left = x + dx.min(0) * w + ex.min(0) * h;
        let top = y + dy.min(0) * w + ey.min(0) * h;
        let width = dx.abs() * w + ex.abs() * h + 1;
        let height = dy.abs() * w + ey.abs() * h + 1;
        if left < i64::from(i32::MIN)
            || top < i64::from(i32::MIN)
            || left + width > i64::from(i32::MAX)
            || top + height > i64::from(i32::MAX)
        {
            return None;
        }
        let sample = Rect {
            x: left as i32,
            y: top as i32,
            w: width as u32,
            h: height as u32,
        };
        Some(GridMap {
            sample,
            first: (x - left + (y - top) * width) as isize,
            across: (dx + dy * width) as isize,
            down: (ex + ey * width) as isize,
        })
    }
}

// Read the rotated layer's original samples into the source grid, apply the
// existing renderer once, then return them. Blending a prerendered paint-only
// mask would round twice and can change translucent colour bytes.
struct GridMap {
    sample: Rect,
    first: isize,
    across: isize,
    down: isize,
}

impl GridMap {
    fn rows(
        &self,
        parent: Rect,
        tile: Rect,
    ) -> impl Iterator<Item = (std::ops::Range<usize>, usize)> {
        let w = tile.w as usize;
        (0..tile.h as i32).map(move |j| {
            let at = parent.offset(tile.x, tile.y + j);
            let first = self.first + j as isize * self.down;
            (at..at + w, first as usize)
        })
    }
}

struct RotatedShape {
    kind: Shape,
    from: Point,
    to: Point,
    size: u32,
    outline: Option<Color>,
    fill: Option<Color>,
    rotation: Rotation,
}

impl RotatedShape {
    fn half_extents(&self) -> FPoint {
        (
            (f64::from(self.to.0) - f64::from(self.from.0)).abs() * 0.5,
            (f64::from(self.to.1) - f64::from(self.from.1)).abs() * 0.5,
        )
    }

    fn bounds(&self, clip: Rect) -> Option<Rect> {
        let (rx, ry) = self.half_extents();
        let pad = f64::from(self.size) * 0.5 + 2.;
        let (c, s) = (self.rotation.cos.abs(), self.rotation.sin.abs());
        let (w, h) = (
            c * (rx + pad) + s * (ry + pad),
            s * (rx + pad) + c * (ry + pad),
        );
        let (cx, cy) = self.rotation.center;
        let x = clip.x.max((cx - w).floor() as i32);
        let y = clip.y.max((cy - h).floor() as i32);
        let right = (clip.x + clip.w as i32).min(((cx + w).ceil() as i32).saturating_add(1));
        let bottom = (clip.y + clip.h as i32).min(((cy + h).ceil() as i32).saturating_add(1));
        (x < right && y < bottom).then(|| Rect {
            x,
            y,
            w: (right - x) as u32,
            h: (bottom - y) as u32,
        })
    }

    fn render(&self, target: &mut Raster<'_>) {
        let Some(ink) = self.outline.or(self.fill) else {
            return;
        };
        let Some(region) = self.bounds(target.bounds) else {
            return;
        };
        let (rx, ry) = self.half_extents();
        if self.kind == Shape::Ellipse && rx == ry && rx > 0. {
            // A circle rotating about its centre never changes its pixels.
            target.shape(
                self.kind,
                self.from,
                self.to,
                self.size,
                self.outline,
                self.fill,
            );
            return;
        }
        if self.rotation.grid_map(region).is_some() {
            return self.grid_exact(target, region);
        }
        let rotate = |p| self.rotation.forward(float_pt(p));
        let shift = self.rotation.nib_shift(self.size);
        if self.kind == Shape::Line || rx == 0. || ry == 0. {
            return target.line_at(rotate(self.from), rotate(self.to), self.size, ink, shift);
        }
        if matches!(
            self.kind,
            Shape::Rectangle | Shape::RoundedRectangle | Shape::Ellipse
        ) {
            return self.conic(target, region, rx, ry);
        }
        if self.kind == Shape::Curve {
            let (a, b) = (self.from, self.to);
            let mut pts = vec![rotate(a)];
            sample_curve(a, (a.0, b.1), (b.0, a.1), b, |_, p| pts.push(rotate(p)));
            return target.path_at(&pts, self.size, Some(ink), None, false, shift);
        }
        let pts: Vec<_> = shape_path(self.kind, self.from, self.to)
            .into_iter()
            .map(rotate)
            .collect();
        target.path_at(&pts, self.size, self.outline, self.fill, true, shift);
    }

    fn grid_exact(&self, target: &mut Raster<'_>, region: Rect) {
        const TILE: i32 = 512;
        let right = region.x + region.w as i32;
        let bottom = region.y + region.h as i32;
        let max_pixels = region.w.min(TILE as u32) as usize * region.h.min(TILE as u32) as usize;
        let mut pixels = vec![[0; 4]; max_pixels];
        for y in (region.y..bottom).step_by(TILE as usize) {
            for x in (region.x..right).step_by(TILE as usize) {
                let t = Rect {
                    x,
                    y,
                    w: (right - x).min(TILE) as u32,
                    h: (bottom - y).min(TILE) as u32,
                };
                let map = self
                    .rotation
                    .grid_map(t)
                    .expect("subtile must fit a validated grid");
                let px = &mut pixels[..t.w as usize * t.h as usize];
                for (indices, start) in map.rows(target.bounds, t) {
                    for (i, &sample) in target.pixels[indices].iter().enumerate() {
                        px[(start as isize + i as isize * map.across) as usize] = sample;
                    }
                }
                Raster {
                    bounds: map.sample,
                    pixels: px,
                }
                .shape(
                    self.kind,
                    self.from,
                    self.to,
                    self.size,
                    self.outline,
                    self.fill,
                );
                for (indices, start) in map.rows(target.bounds, t) {
                    for (i, out) in target.pixels[indices].iter_mut().enumerate() {
                        *out = px[(start as isize + i as isize * map.across) as usize];
                    }
                }
            }
        }
    }

    fn conic(&self, target: &mut Raster<'_>, region: Rect, rx: f64, ry: f64) {
        let rot = self.rotation;
        let ellipse = self.kind == Shape::Ellipse;
        let corner = if self.kind == Shape::RoundedRectangle {
            (rx.min(ry) * 0.35).min(36.)
        } else {
            0.
        };
        let half = if self.outline.is_some() {
            f64::from(self.size) * 0.5
        } else {
            0.
        };
        let band = half + 1.;
        let erosion = band / rx.min(ry);
        let clip = target.bounds;
        let x0 = region.x;
        let x1 = region.x + region.w as i32 - 1;
        for y in region.y..region.y + region.h as i32 {
            let dy = f64::from(y) - rot.center.1;
            // Span of the inverse-mapped local box for this destination row.
            let box_span = |a: f64, b: f64| -> Option<Span> {
                if a < 0. || b < 0. {
                    return None;
                }
                let u = Span::linear(rot.cos, rot.sin * dy, a)?;
                let v = Span::linear(-rot.sin, rot.cos * dy, b)?;
                u.intersect(v)
            };
            let norm_ellipse = |level: f64| -> Option<Span> {
                if level <= 0. {
                    return None;
                }
                let u = rot.cos / rx;
                let v = -rot.sin / ry;
                let a = u * u + v * v;
                let center = -(u * rot.sin * dy / rx + v * rot.cos * dy / ry) / a;
                let q = (dy / (rx * ry)).powi(2) / a;
                let radius = ((level * level - q) / a).sqrt();
                radius
                    .is_finite()
                    .then_some(Span(center - radius, center + radius))
            };
            let Some(mut region_span) = box_span(rx + band, ry + band) else {
                continue;
            };
            let inner = if ellipse {
                let Some(span) = norm_ellipse(1. + erosion).and_then(|s| s.intersect(region_span))
                else {
                    continue;
                };
                region_span = span;
                norm_ellipse(1. - erosion)
            } else {
                box_span(rx - band - corner, ry - band)
            };
            let left = x0.max((region_span.0 + rot.center.0).floor() as i32);
            let right = x1.min((region_span.1 + rot.center.0).ceil() as i32);
            if left > right {
                continue;
            }
            let flat = inner
                .map(|Span(l, r)| {
                    (
                        left.max((l + rot.center.0 + 1e-7).ceil() as i32),
                        right.min((r + rot.center.0 - 1e-7).floor() as i32),
                    )
                })
                .filter(|(l, r)| l <= r);
            if let (Some((l, r)), Some(c)) = (flat, self.fill) {
                fill_span(&mut target.pixels[clip.offset(l, y)..=clip.offset(r, y)], c);
            }
            let (l, r) = flat.unwrap_or((left, left - 1));
            for x in (left..l).chain((r + 1)..=right) {
                let (u, v) = rot.inverse_local(f64::from(x), f64::from(y));
                let (u, v) = (u.abs(), v.abs());
                // Preserve original local clipping, even if an ellipse's
                // distance approximation overshoots near steep ends.
                if u > rx + band || v > ry + band {
                    continue;
                }
                let d = conic_distance(ellipse, rx, ry, corner, u, v);
                let dst = &mut target.pixels[clip.offset(x, y)];
                if let Some(c) = self.fill {
                    paint_coverage(dst, c, 1. - d);
                }
                if let Some(c) = self.outline {
                    paint_coverage(dst, c, half + 0.5 - d.abs());
                }
            }
        }
    }
}

struct Span(f64, f64);
impl Span {
    fn linear(slope: f64, offset: f64, limit: f64) -> Option<Self> {
        if slope.abs() < 1e-14 {
            (offset.abs() <= limit).then_some(Self(f64::NEG_INFINITY, f64::INFINITY))
        } else {
            let a = (-limit - offset) / slope;
            let b = (limit - offset) / slope;
            Some(Self(a.min(b), a.max(b)))
        }
    }
    fn intersect(self, other: Self) -> Option<Self> {
        let a = self.0.max(other.0);
        let b = self.1.min(other.1);
        (a <= b).then_some(Self(a, b))
    }
}

fn conic_distance(ellipse: bool, rx: f64, ry: f64, corner: f64, u: f64, v: f64) -> f64 {
    if ellipse {
        // Distance approximation normalized by the local gradient, keeping
        // outline width near-constant across non-circular ellipses.
        let (a, b) = (u / rx, v / ry);
        let r = (a * a + b * b).sqrt();
        let (gx, gy) = (a / rx, b / ry);
        if r < 1e-10 {
            -rx.min(ry)
        } else {
            r * (r - 1.) / (gx * gx + gy * gy).sqrt()
        }
    } else {
        let (a, b) = (u - rx + corner, v - ry + corner);
        let (dx, dy) = (a.max(0.), b.max(0.));
        (dx * dx + dy * dy).sqrt() + a.max(b).min(0.) - corner
    }
}
#[cfg(test)]
mod tests {
    use super::super::Layer;
    use super::*;

    const OUTLINE: Color = [198, 29, 151, 117];
    const FILL: Color = [43, 211, 97, 88];
    const SHAPES: [Shape; 18] = [
        Shape::Line,
        Shape::Rectangle,
        Shape::RoundedRectangle,
        Shape::Ellipse,
        Shape::Triangle,
        Shape::RightTriangle,
        Shape::Diamond,
        Shape::Pentagon,
        Shape::Hexagon,
        Shape::ArrowLeft,
        Shape::ArrowRight,
        Shape::ArrowUp,
        Shape::ArrowDown,
        Shape::Star,
        Shape::Heart,
        Shape::Lightning,
        Shape::SpeechBubble,
        Shape::Curve,
    ];

    fn stack(w: u32, h: u32) -> Document {
        let layers = (0..4)
            .map(|k| {
                let pixels: Vec<u8> = (0..w * h)
                    .flat_map(|i| {
                        [
                            (i * 37 + k * 41) as u8,
                            (i * 79 + k * 3) as u8,
                            (i * 121 + k * 31) as u8,
                            if i % 7 == 0 {
                                0
                            } else {
                                (i * 11 + k * 83) as u8
                            },
                        ]
                    })
                    .collect();
                Layer {
                    name: k.to_string(),
                    visible: k != 2,
                    pixels: pixels.into(),
                }
            })
            .collect();
        Document::from_layers(w, h, layers, 1).unwrap()
    }

    fn assert_tiled(
        doc: &Document,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        colors: (Option<Color>, Option<Color>),
        side: usize,
    ) {
        let (outline, fill) = colors;
        let mut preview = doc.flatten();
        for y in (0..doc.height as i32).step_by(side) {
            for x in (0..doc.width as i32).step_by(side) {
                let clip = Rect {
                    x,
                    y,
                    w: side as u32,
                    h: side as u32,
                };
                let Some((r, tile)) = doc.shape_preview(kind, from, to, size, outline, fill, clip)
                else {
                    continue;
                };
                assert!(r.x >= x && r.y >= y && r.w <= clip.w && r.h <= clip.h);
                let len = r.w as usize * 4;
                assert_eq!(tile.len(), len * r.h as usize);
                for (j, row) in tile.chunks_exact(len).enumerate() {
                    let i = ((r.y as usize + j) * doc.width as usize + r.x as usize) * 4;
                    preview[i..i + len].copy_from_slice(row);
                }
            }
        }
        let mut next = doc.preview_clone();
        next.shape(kind, from, to, size, outline, fill);
        let committed = next.flatten();
        if let Some((i, (a, b))) = preview
            .as_chunks::<4>()
            .0
            .iter()
            .zip(committed.as_chunks::<4>().0)
            .enumerate()
            .find(|(_, (a, b))| a != b)
        {
            panic!(
                "{kind:?} {from:?}..{to:?} size {size} at ({},{}): preview {a:?}, committed {b:?}",
                i % doc.width as usize,
                i / doc.width as usize
            );
        }
    }

    #[test]
    fn all_shape_tiles_match_commit_including_fractional_vertices_and_alpha() {
        let doc = stack(67, 51);
        let before = doc.layers.clone();
        for kind in SHAPES {
            // Half-integral centers round differently after a negative shift.
            assert_tiled(
                &doc,
                kind,
                (61, 45),
                (4, 2),
                4,
                (Some(OUTLINE), Some(FILL)),
                13,
            );
            assert_tiled(&doc, kind, (-12, 39), (72, -7), 1, (None, Some(FILL)), 17);
            assert_tiled(&doc, kind, (49, 7), (49, 49), 3, (Some(OUTLINE), None), 11);
        }
        assert_eq!(doc.layers, before);
        assert!(!doc.can_undo() && !doc.can_redo());
    }

    #[test]
    fn contour_opacity_does_not_accumulate_at_joins_or_crossings() {
        for kind in SHAPES {
            let mut d = Document::from_rgba(80, 60, vec![0; 80 * 60 * 4]).unwrap();
            d.shape(kind, (3, 6), (72, 54), 7, Some(OUTLINE), None);
            assert_eq!(
                d.layers[0].pixels[3..].iter().step_by(4).copied().max(),
                Some(OUTLINE[3]),
                "{kind:?}"
            );
        }
        let mut d = Document::from_rgba(41, 41, vec![0; 41 * 41 * 4]).unwrap();
        let bow = [(2, 2), (38, 38), (2, 38), (38, 2)];
        d.polygon(&bow, 3, Some(OUTLINE), None);
        assert_eq!(d.pixel(20, 20), OUTLINE);
        assert_eq!(d.pixel(38, 38), OUTLINE);
        d.polygon(&bow, 3, None, Some(FILL));
        let mut expected = OUTLINE;
        over(&mut expected, FILL);
        assert_eq!(d.pixel(20, 20), expected);
    }

    #[test]
    fn layer_order_hidden_rgb_and_redo_survive_preview() {
        let mut d = stack(59, 42);
        d.checkpoint();
        d.invert_colors();
        assert!(d.undo());
        for active in [0, 1, 2, 3] {
            d.active = active;
            assert_tiled(
                &d,
                Shape::Star,
                (2, 4),
                (55, 37),
                2,
                (Some(OUTLINE), Some(FILL)),
                19,
            );
        }
        let all = Rect {
            x: 0,
            y: 0,
            w: d.width,
            h: d.height,
        };
        d.active = 2;
        assert!(
            d.shape_preview(
                Shape::Ellipse,
                (3, 1),
                (32, 34),
                4,
                Some(OUTLINE),
                None,
                all
            )
            .is_none()
        );
        d.active = 1;
        d.layers[0].visible = false;
        assert_tiled(
            &d,
            Shape::Ellipse,
            (3, 1),
            (32, 34),
            4,
            (Some(OUTLINE), None),
            11,
        );
        assert!(d.can_redo() && !d.can_undo());
    }

    #[test]
    fn clipping_is_bounded_even_for_extreme_inputs() {
        let d = stack(29, 23);
        let clip = Rect {
            x: -3,
            y: -5,
            w: 12,
            h: 13,
        };
        let a = (i32::MIN, i32::MIN);
        let b = (i32::MAX, i32::MAX);
        let (r, buf) = d
            .shape_preview(Shape::Line, a, b, u32::MAX, Some(OUTLINE), None, clip)
            .unwrap();
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 0,
                w: 9,
                h: 8
            }
        );
        assert_eq!(buf.len(), 9 * 8 * 4);
        for kind in SHAPES {
            assert_tiled(&d, kind, a, b, 5, (Some(OUTLINE), Some(FILL)), 11);
        }
        assert!(
            d.shape_preview(
                Shape::Triangle,
                (15, 15),
                (22, 18),
                3,
                Some(OUTLINE),
                None,
                clip
            )
            .is_none()
        );
        assert!(
            d.shape_preview(Shape::Rectangle, a, b, 5, Some([16, 32, 48, 0]), None, clip)
                .is_none()
        );
    }

    #[test]
    fn contour_remains_exact_across_1024px_tiles_and_stencil_bands() {
        let d = Document::new(1067, 1037);
        assert_tiled(
            &d,
            Shape::Heart,
            (1, 1),
            (1065, 1035),
            9,
            (Some(OUTLINE), Some(FILL)),
            1024,
        );
    }

    #[test]
    fn exact_quarter_and_half_turns_preserve_both_raster_and_opacity() {
        use std::f64::consts::FRAC_PI_2;
        let (w, h) = (149, 147);
        let blank = || Document::from_rgba(w, h, vec![0; w as usize * h as usize * 4]).unwrap();
        for kind in SHAPES {
            for (a, b) in [((54, 25), (110, 95)), ((52, 42), (109, 119))] {
                let (mx, my) = (a.0 + b.0, a.1 + b.1);
                for size in [3, 6] {
                    let mut upright = blank();
                    upright.shape(kind, a, b, size, Some(OUTLINE), Some(FILL));
                    for turn in [-1, 1, 2] {
                        let mut rotated = blank();
                        rotated.shape_rotated(
                            kind,
                            a,
                            b,
                            size,
                            Some(OUTLINE),
                            Some(FILL),
                            f64::from(turn) * FRAC_PI_2,
                        );
                        for y in 0..h as i32 {
                            for x in 0..w as i32 {
                                let (i, j) = match turn {
                                    -1 => ((mx + my) / 2 - y, (my - mx) / 2 + x),
                                    1 => ((mx - my) / 2 + y, (mx + my) / 2 - x),
                                    2 => (mx - x, my - y),
                                    _ => unreachable!(),
                                };
                                assert_eq!(
                                    rotated.pixel(x, y),
                                    upright.pixel(i, j),
                                    "{kind:?} {a:?} {b:?} size={size} turn={turn} at ({x},{y})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn assert_rotated_tiled(
        doc: &Document,
        kind: Shape,
        a: Point,
        b: Point,
        angle: f64,
        style: (u32, Option<Color>, Option<Color>),
    ) {
        let (size, outline, fill) = style;
        let mut composed = doc.flatten();
        for y in (-7..doc.height as i32).step_by(19) {
            for x in (-5..doc.width as i32).step_by(23) {
                let c = Rect { x, y, w: 23, h: 19 };
                if let Some((r, tile)) =
                    doc.shape_preview_rotated(kind, a, b, size, outline, fill, angle, c)
                {
                    let bytes = r.w as usize * 4;
                    assert!(r.x >= x && r.y >= y && r.w <= 23 && r.h <= 19);
                    for (i, p) in tile.chunks_exact(bytes).enumerate() {
                        let j = ((r.y as usize + i) * doc.width as usize + r.x as usize) * 4;
                        composed[j..j + bytes].copy_from_slice(p);
                    }
                }
            }
        }
        let mut d = doc.preview_clone();
        d.shape_rotated(kind, a, b, size, outline, fill, angle);
        let flat = d.flatten();
        assert_eq!(composed, flat, "{kind:?}, {a:?}..{b:?}, angle={angle}");
    }

    #[test]
    fn rotated_preview_matches_commit_including_mixed_parity_and_outside_canvas() {
        use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, TAU};
        let doc = stack(93, 71);
        let layers = doc.layers.clone();
        for kind in SHAPES {
            for (a, b, angle) in [
                ((1, 4), (89, 68), -FRAC_PI_2),
                ((89, 69), (1, 4), FRAC_PI_2),
                ((7, 26), (88, 39), FRAC_PI_4),
                ((-37, 2), (110, 85), -0.372),
                ((-3, 0), (41, 47), 0.002),
                ((49, 31), (49, 31), 2.6),
                ((30, 5), (30, 63), 2.0),
                ((i32::MAX, 59), (14, 52), 2. * FRAC_PI_2),
                ((2, 9), (84, 64), TAU),
                ((2, 9), (84, 64), f64::NAN),
                ((i32::MIN, i32::MIN), (i32::MAX, i32::MAX), FRAC_PI_2),
            ] {
                assert_rotated_tiled(&doc, kind, a, b, angle, (6, Some(OUTLINE), Some(FILL)));
            }
        }
        assert_eq!(doc.layers, layers);
        assert!(!doc.can_redo() && !doc.can_undo());
    }

    #[test]
    fn non_axis_rotation_moves_ink_without_opacity_buildup_or_history_in_preview() {
        use std::f64::consts::FRAC_PI_4;
        let (w, h) = (64, 64);
        let mut d = Document::from_rgba(w, h, vec![0; w as usize * h as usize * 4]).unwrap();
        let a = (14, 32);
        let b = (50, 32);
        let clip = Rect { x: 0, y: 0, w, h };
        let (r, tile) = d
            .shape_preview_rotated(Shape::Line, a, b, 3, Some(OUTLINE), None, FRAC_PI_4, clip)
            .unwrap();
        let piece = Document::from_rgba(r.w, r.h, tile).unwrap();
        assert_eq!(piece.pixel(40 - r.x, 40 - r.y), OUTLINE);
        assert_eq!(piece.pixel(46 - r.x, 32 - r.y), [0; 4]);
        assert!(!d.can_undo() && d.layers[0].pixels.iter().all(|&x| x == 0));
        assert!(d.edit_if_changed(|doc| doc.shape_rotated(
            Shape::Line,
            a,
            b,
            3,
            Some(OUTLINE),
            None,
            FRAC_PI_4
        )));
        assert_eq!(d.pixel(40, 40), OUTLINE);
        assert_eq!(d.pixel(46, 32), [0; 4]);
        assert!(d.undo() && !d.can_undo() && d.can_redo());
        d.shape_rotated(
            Shape::Heart,
            (8, 8),
            (50, 56),
            8,
            Some(OUTLINE),
            None,
            -1.333,
        );
        assert_eq!(
            d.layers[0].pixels[3..].iter().step_by(4).copied().max(),
            Some(OUTLINE[3])
        );
    }

    #[test]
    fn polygon_preview_matches_even_odd_commit_across_edges() {
        let mut d = stack(60, 40);
        let path = [
            (-12, 5),
            (58, 38),
            (11, -8),
            (23, 29),
            (11, 30),
            (38, 1),
            (39, 45),
        ];
        let r = Rect {
            x: 0,
            y: 0,
            w: d.width,
            h: d.height,
        };
        let (p, b) = d
            .polygon_preview(&path, 5, Some(OUTLINE), Some(FILL), r)
            .unwrap();
        d.polygon(&path, 5, Some(OUTLINE), Some(FILL));
        let flat = Document::from_rgba(d.width, d.height, d.flatten()).unwrap();
        assert_eq!(b, flat.copy_rect(p));
        assert!(
            d.polygon_preview(&[], 5, Some(OUTLINE), Some(FILL), r)
                .is_none()
        );
    }
}
