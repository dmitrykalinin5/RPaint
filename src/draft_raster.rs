//! Exact draft rasterization in document coordinates. A preview is the same
//! edit on just the active layer's clipped tile, then flattened in layer order.
//! Translating control points before rounding creates seams (for example
//! halves of a triangle rounded on opposite sides of a tile's origin).
use super::{
    Brush, Color, Document, MAX_BRUSH, Point, Rect, Shape, blend_slice, clip, over, paint_coverage,
    sample_curve, shape_path, sweep,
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
        if !self.layers[self.active].visible || !outline.into_iter().chain(fill).any(|c| c[3] != 0)
        {
            return None;
        }
        let (x, y, _, _, w, h) = clip(tile.x, tile.y, tile.w, tile.h, self.width, self.height)?;
        let r = Rect {
            x: x as i32,
            y: y as i32,
            w: w as u32,
            h: h as u32,
        }
        .around(from, to, size)?;
        let mut pixels = self.copy_rect(r);
        Raster {
            bounds: r,
            pixels: pixels.as_chunks_mut::<4>().0,
        }
        .shape(kind, from, to, size, outline, fill);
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

    fn path(
        &mut self,
        pts: &[Point],
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
        closed: bool,
    ) {
        if pts.is_empty() {
            return;
        }
        if pts.len() < 3 {
            if let Some(ink) = outline.or(fill) {
                self.line(pts[0], pts[pts.len() - 1], size, ink);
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
        let Some(area) = r.around(min, max, size) else {
            return;
        };
        if let Some(color) = fill {
            let mut xs = Vec::with_capacity(pts.len().min(4096));
            let ymin = min.1.max(r.y);
            let ymax = max.1.min(r.y + r.h as i32 - 1);
            for y in ymin..=ymax {
                xs.clear();
                let scan = f64::from(y) - if y == max.1 { 1e-6 } else { 0.0 };
                for ((x0, y0), (x1, y1)) in edges() {
                    let (ya, yb) = (f64::from(y0), f64::from(y1));
                    if (ya > scan) != (yb > scan) {
                        let t = (scan - ya) / (yb - ya);
                        xs.push(f64::from(x0) + (f64::from(x1) - f64::from(x0)) * t);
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
                    sweep(band, Brush::Brush, p, q, size, color, |x, y, ink| {
                        let alpha = &mut mask[band.offset(x, y)];
                        *alpha = (*alpha).max(ink[3]);
                    });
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
                let distance = if kind == Shape::Ellipse {
                    // Distance approximation normalized by the local
                    // gradient, keeping outline width near-constant.
                    let (a, b) = (u / rx, v / ry);
                    let r = (a * a + b * b).sqrt();
                    let (gx, gy) = (a / rx, b / ry);
                    if r < 1e-10 {
                        -rx.min(ry)
                    } else {
                        r * (r - 1.0) / (gx * gx + gy * gy).sqrt()
                    }
                } else {
                    let (a, b) = (u - rx + corner, v - ry + corner);
                    let (dx, dy) = (a.max(0.), b.max(0.));
                    (dx * dx + dy * dy).sqrt() + a.max(b).min(0.) - corner
                };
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
                let pixels = (0..w * h)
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
                    pixels,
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
}
