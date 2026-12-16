//! Destructive bitmap edits. Each public operation is scoped to the current
//! layer unless it changes canvas geometry. The caller owns undo checkpoints.
use crate::engine::{Color, Document, Rect};
type Point = (i32, i32);

fn clipped(doc: &Document, r: Rect) -> Option<Rect> {
    let (x, y) = (r.x.max(0), r.y.max(0));
    let right = (i64::from(r.x) + i64::from(r.w)).min(doc.width.into());
    let bottom = (i64::from(r.y) + i64::from(r.h)).min(doc.height.into());
    (right > i64::from(x) && bottom > i64::from(y)).then(|| Rect {
        x,
        y,
        w: (right - i64::from(x)) as u32,
        h: (bottom - i64::from(y)) as u32,
    })
}

/// Even-odd fill. Pixel centres on a segment, including horizontal segments,
/// are part of the selection. Widen *before* subtraction for off-canvas points.
pub fn polygon_contains(path: &[Point], (x, y): Point) -> bool {
    if path.len() < 3 {
        return false;
    }
    let mut a = path[path.len() - 1];
    let mut inside = false;
    for &b in path {
        let ((x0, y0), (x1, y1)) = if a.1 <= b.1 { (a, b) } else { (b, a) };
        a = b;
        if y < y0 || y > y1 {
            continue;
        }
        let cross = (i128::from(x1) - i128::from(x0)) * (i128::from(y) - i128::from(y0))
            - (i128::from(y1) - i128::from(y0)) * (i128::from(x) - i128::from(x0));
        if cross == 0 && (x0.min(x1)..=x0.max(x1)).contains(&x) {
            return true;
        }
        if y < y1 && cross > 0 {
            inside = !inside;
        }
    }
    inside
}

/// Emit ordered, disjoint [left,right) spans in document coordinates.
/// The active-edge list avoids a point-in-polygon pass for every pixel.
/// Endpoints and horizontal edges are merged into the spans so that even a
/// self-crossing path changes each pixel at most once (important for invert).
fn spans(rect: Rect, polygon: Option<&[Point]>, mut emit: impl FnMut(i64, i64, i64)) {
    let x0 = i64::from(rect.x);
    let y0 = i64::from(rect.y);
    let x1 = x0 + i64::from(rect.w);
    let y1 = y0 + i64::from(rect.h);
    let Some(path) = polygon else {
        for y in y0..y1 {
            emit(y, x0, x1);
        }
        return;
    };
    if path.len() < 3 || x1 == x0 || y1 == y0 {
        return;
    }
    let mut edges = Vec::with_capacity(path.len());
    let mut a = path[path.len() - 1];
    for &b in path {
        let (p, q) = if a.1 <= b.1 { (a, b) } else { (b, a) };
        if i64::from(p.1) < y1 && i64::from(q.1) >= y0 {
            edges.push((p, q));
        }
        a = b;
    }
    edges.sort_unstable_by_key(|&(p, _)| p.1);
    let mut pending = edges.into_iter().peekable();
    let mut active = Vec::new();
    let mut crossings = Vec::<(i128, i128)>::new();
    let mut ranges = Vec::new();
    for y in y0..y1 {
        while pending.peek().is_some_and(|&(p, _)| i64::from(p.1) <= y) {
            active.push(pending.next().unwrap());
        }
        active.retain(|&(_, q)| i64::from(q.1) >= y);
        crossings.clear();
        ranges.clear();
        for &((ax, ay), (bx, by)) in &active {
            if ay == by {
                ranges.push((i64::from(ax.min(bx)), i64::from(ax.max(bx)) + 1));
            } else if y == i64::from(by) {
                ranges.push((i64::from(bx), i64::from(bx) + 1));
            } else {
                // Exact fractional X intersections avoid one-pixel cracks on
                // almost-vertical edges and extreme signed canvas coordinates.
                let d = i128::from(by) - i128::from(ay);
                let n = i128::from(ax) * d
                    + (i128::from(y) - i128::from(ay)) * (i128::from(bx) - i128::from(ax));
                crossings.push((n, d));
            }
        }
        crossings.sort_unstable_by(|&(a, b), &(c, d)| (a * d).cmp(&(b * c)));
        for &[(a, b), (c, d)] in crossings.as_chunks::<2>().0 {
            ranges.push(((-(-a).div_euclid(b)) as i64, c.div_euclid(d) as i64 + 1));
        }
        ranges.sort_unstable();
        let mut next = x0;
        for &(l, r) in &ranges {
            let (l, r) = (l.max(next), r.min(x1));
            if l < r {
                emit(y, l, r);
                next = r;
            }
        }
    }
}

/// A lifted selection has a local RGBA buffer, but the path is always in
/// document coordinates. An invalid buffer is left alone.
pub fn mask_pixels(rect: Rect, pixels: &mut [u8], path: &[Point]) {
    if !Document::valid_size(rect.w, rect.h)
        || pixels.len() != rect.w as usize * rect.h as usize * 4
    {
        return;
    }
    let mut at = 0;
    spans(rect, Some(path), |y, l, r| {
        let row = (y - i64::from(rect.y)) * i64::from(rect.w) - i64::from(rect.x);
        pixels[at..(row + l) as usize * 4].fill(0);
        at = (row + r) as usize * 4;
    });
    pixels[at..].fill(0);
}

fn edit_selection(
    doc: &mut Document,
    rect: Rect,
    polygon: Option<&[Point]>,
    mut edit: impl FnMut(&mut [Color]),
) {
    let Some(clip) = clipped(doc, rect) else {
        return;
    };
    let stride = i64::from(doc.width);
    let pixels = doc.layers[doc.active].pixels.as_chunks_mut::<4>().0;
    spans(clip, polygon, |y, l, r| {
        edit(&mut pixels[(y * stride + l) as usize..(y * stride + r) as usize]);
    });
}

pub fn clear_selection(doc: &mut Document, rect: Rect, polygon: Option<&[Point]>) {
    if polygon.is_none() {
        doc.clear_rect(rect);
    } else {
        edit_selection(doc, rect, polygon, |line| line.fill([0; 4]));
    }
}

pub fn invert_selection(doc: &mut Document, rect: Rect, polygon: Option<&[Point]>) {
    edit_selection(doc, rect, polygon, |line| {
        for pixel in line {
            for c in &mut pixel[..3] {
                *c = 255 - *c;
            }
        }
    });
}

pub fn invert(doc: &mut Document, area: Option<Rect>) {
    if let Some(rect) = area {
        invert_selection(doc, rect, None);
    } else {
        doc.invert_colors();
    }
}

/// Capture before clearing so moving an overlapping selection never smears.
/// dest is the new upper-left corner, not a displacement. Chroma-keyed pixels
/// are neither removed from the source nor painted over the destination.
pub fn transfer_selection(
    doc: &mut Document,
    source: Rect,
    dest: Point,
    polygon: Option<&[Point]>,
    copy: bool,
    transparent_key: Option<Color>,
) {
    if !Document::valid_size(source.w, source.h)
        || dest == (source.x, source.y)
        || clipped(doc, source).is_none()
        || polygon.is_some_and(|p| p.len() < 3)
    {
        return;
    }
    let mut rgba = doc.copy_rect(source);
    if let Some(path) = polygon {
        mask_pixels(source, &mut rgba, path);
    }
    if let Some(key) = transparent_key {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if pixel[..3] == key[..3] {
                *pixel = [0; 4];
            }
        }
        if !copy {
            edit_selection(doc, source, polygon, |line| {
                for pixel in line {
                    if pixel[..3] != key[..3] {
                        *pixel = [0; 4];
                    }
                }
            });
        }
    } else if !copy {
        clear_selection(doc, source, polygon);
    }
    doc.paste(dest.0, dest.1, source.w, source.h, &rgba);
}

/// Local colour-key background removal, not a remote segmentation service.
/// Use a corner consensus, break ties by border coverage, and only remove the
/// connected outside. A foreground object touching a single corner is safe.
pub fn remove_background(doc: &mut Document, tolerance: u8) {
    let (w, h) = (doc.width as usize, doc.height as usize);
    let pixels = doc.layers[doc.active].pixels.as_chunks_mut::<4>().0;
    let corners = [
        pixels[0],
        pixels[w - 1],
        pixels[(h - 1) * w],
        pixels[w * h - 1],
    ];
    let rim = || {
        (0..w)
            .chain((h - 1) * w..h * w)
            .chain((1..h - 1).flat_map(|y| [y * w, y * w + w - 1]))
    };
    let matches =
        |p: Color, key: Color| p[3] != 0 && (0..3).all(|c| p[c].abs_diff(key[c]) <= tolerance);
    let Some((votes, support, key)) = corners
        .iter()
        .copied()
        .filter(|c| c[3] != 0)
        .map(|key| {
            let votes = corners.iter().filter(|&&c| matches(c, key)).count();
            let support = rim().filter(|&i| matches(pixels[i], key)).count();
            (votes, support, key)
        })
        .max_by_key(|&(votes, support, _)| (votes, support))
    else {
        return;
    };
    if votes < 2 && support * 2 < rim().count() {
        return;
    }
    let mut pending: Vec<u32> = rim()
        .filter(|&i| matches(pixels[i], key))
        .map(|i| i as u32)
        .collect();
    while let Some(seed) = pending.pop() {
        let i = seed as usize;
        if !matches(pixels[i], key) {
            continue;
        }
        let row = i / w * w;
        let (mut l, mut r) = (i, i + 1);
        while l > row && matches(pixels[l - 1], key) {
            l -= 1;
        }
        while r < row + w && matches(pixels[r], key) {
            r += 1;
        }
        pixels[l..r].fill([0; 4]);
        for next in [l.checked_sub(w), (r + w <= pixels.len()).then_some(l + w)]
            .into_iter()
            .flatten()
        {
            let mut in_run = false;
            for (at, &pixel) in pixels[next..next + r - l].iter().enumerate() {
                let found = matches(pixel, key);
                if found && !in_run {
                    pending.push((next + at) as u32);
                }
                in_run = found;
            }
        }
    }
}

// Stage every remapped layer before committing the new geometry: oversize
// requests, failed allocations and invalid angles leave the document intact.
fn remap_layers(
    doc: &mut Document,
    width: u32,
    height: u32,
    map: impl Fn(&[Color], &mut [Color]),
) -> bool {
    if !doc.can_resize(width, height) {
        return false;
    }
    let mut output = Vec::with_capacity(doc.layers.len());
    let size = width as usize * height as usize * 4;
    for layer in &doc.layers {
        let mut rgba = Vec::new();
        if rgba.try_reserve_exact(size).is_err() {
            return false;
        }
        rgba.resize(size, 0);
        map(layer.pixels.as_chunks::<4>().0, rgba.as_chunks_mut::<4>().0);
        output.push(rgba);
    }
    for (layer, rgba) in doc.layers.iter_mut().zip(output) {
        layer.pixels = rgba;
    }
    doc.width = width;
    doc.height = height;
    true
}

/// Paint-style shear in degrees. Two consecutive integer shears are bijective
/// on the sampled pixels, even when both angles are 45 degrees. A single
/// simultaneous xy shear would collapse that case onto a line.
pub fn skew(doc: &mut Document, horizontal: f64, vertical: f64) -> bool {
    if !(-89.0..=89.0).contains(&horizontal) || !(-89.0..=89.0).contains(&vertical) {
        return false;
    }
    let (w, h) = (doc.width, doc.height);
    let (tx, ty) = (horizontal.to_radians().tan(), vertical.to_radians().tan());
    let width = w + (f64::from(h - 1) * tx.abs()).round() as u32;
    if width > crate::engine::MAX_SIDE {
        return false;
    }
    let height = h + (f64::from(width - 1) * ty.abs()).round() as u32;
    if !doc.can_resize(width, height) {
        return false;
    }
    if (w, h) == (width, height) {
        return true;
    }
    let steps = |n: u32, slope: f64| {
        (0..n)
            .map(|p| {
                let pos = if slope < 0.0 { n - 1 - p } else { p };
                (f64::from(pos) * slope.abs()).round() as usize
            })
            .collect::<Vec<_>>()
    };
    let dx = steps(h, tx);
    let dy = steps(width, ty);
    remap_layers(doc, width, height, |input, output| {
        for (y, line) in input.chunks_exact(w as usize).enumerate() {
            for (x, &pixel) in line.iter().enumerate() {
                let col = x + dx[y];
                output[(y + dy[col]) * width as usize + col] = pixel;
            }
        }
    })
}

struct Rotation {
    w: u32,
    h: u32,
    width: u32,
    height: u32,
    cos: f64,
    sin: f64,
}

impl Rotation {
    fn new(w: u32, h: u32, degrees: f64) -> Option<Self> {
        if !degrees.is_finite() || !Document::valid_size(w, h) {
            return None;
        }
        let (sin, cos) = match degrees.rem_euclid(360.0) {
            0.0 => (0.0, 1.0),
            90.0 => (1.0, 0.0),
            180.0 => (0.0, -1.0),
            270.0 => (-1.0, 0.0),
            a => a.to_radians().sin_cos(),
        };
        let width = (f64::from(w) * cos.abs() + f64::from(h) * sin.abs()).ceil() as u32;
        let height = (f64::from(h) * cos.abs() + f64::from(w) * sin.abs()).ceil() as u32;
        if !Document::valid_size(width, height) {
            return None;
        }
        Some(Self {
            w,
            h,
            width,
            height,
            cos,
            sin,
        })
    }

    fn apply(&self, input: &[Color], output: &mut [Color]) {
        // Independent scanlines have exactly the same sampling coordinates
        // in every band. Small selections stay on the calling thread. There
        // are no background threads or extra bitmap copies while idle.
        if output.len() >= 1_048_576 {
            let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            if lanes > 1 {
                let rows = (self.height as usize).div_ceil(lanes);
                let complete = std::thread::scope(|scope| {
                    let mut bands = output.chunks_mut(rows * self.width as usize);
                    let first = bands.next().unwrap();
                    for (n, band) in bands.enumerate() {
                        let job = move || self.apply_rows(input, band, (n + 1) * rows);
                        if std::thread::Builder::new()
                            .spawn_scoped(scope, job)
                            .is_err()
                        {
                            return false;
                        }
                    }
                    self.apply_rows(input, first, 0);
                    true
                });
                if complete {
                    return;
                }
                // A sandbox or low process limit may disallow new threads.
                // All spawned workers have already joined; redo serially.
            }
        }
        self.apply_rows(input, output, 0);
    }

    fn apply_rows(&self, input: &[Color], output: &mut [Color], first_y: usize) {
        let (w, h) = (self.w as i32, self.h as i32);
        let (mid_x, mid_y) = (f64::from(self.w - 1) * 0.5, f64::from(self.h - 1) * 0.5);
        let (cx, cy) = (
            f64::from(self.width - 1) * 0.5,
            f64::from(self.height - 1) * 0.5,
        );
        for (y, row) in output.chunks_exact_mut(self.width as usize).enumerate() {
            let dy = (y + first_y) as f64 - cy;
            for (x, dest) in row.iter_mut().enumerate() {
                let dx = x as f64 - cx;
                let u = dx * self.cos + dy * self.sin + mid_x;
                let v = -dx * self.sin + dy * self.cos + mid_y;
                if u <= -1.0 || v <= -1.0 || u >= w as f64 || v >= h as f64 {
                    continue;
                }
                let (l, t) = (u.floor() as i32, v.floor() as i32);
                let (fx, fy) = (u - l as f64, v - t as f64);
                if fx == 0.0 && fy == 0.0 {
                    *dest = input[(t * w + l) as usize];
                    continue;
                }
                // Premultiply only for resampling: hidden RGB from a transparent
                // neighbour must not tint anti-aliased edges.
                let mut sums = [0.0; 4];
                for (j, weight_y) in [(t, 1.0 - fy), (t + 1, fy)] {
                    for (i, weight_x) in [(l, 1.0 - fx), (l + 1, fx)] {
                        if !(0..w).contains(&i) || !(0..h).contains(&j) {
                            continue;
                        }
                        let pixel = input[(j * w + i) as usize];
                        let a = pixel[3] as f64 * weight_x * weight_y;
                        sums[3] += a;
                        for c in 0..3 {
                            sums[c] += pixel[c] as f64 * a;
                        }
                    }
                }
                dest[3] = sums[3].round() as u8;
                if dest[3] != 0 {
                    for c in 0..3 {
                        dest[c] = (sums[c] / sums[3]).round() as u8;
                    }
                }
            }
        }
    }
}

/// Positive angles turn clockwise, matching image coordinates.
pub fn rotate_arbitrary(doc: &mut Document, degrees: f64) -> bool {
    let Some(r) = Rotation::new(doc.width, doc.height, degrees) else {
        return false;
    };
    if r.cos == 1.0 && r.sin == 0.0 {
        return true;
    }
    remap_layers(doc, r.width, r.height, |input, output| {
        r.apply(input, output)
    })
}

/// Rotate a lifted selection without touching the original layer.
pub fn rotate_pixels(w: u32, h: u32, rgba: &[u8], degrees: f64) -> Option<(u32, u32, Vec<u8>)> {
    let r = Rotation::new(w, h, degrees)?;
    if rgba.len() != w as usize * h as usize * 4 {
        return None;
    }
    let n = r.width as usize * r.height as usize * 4;
    let mut out = Vec::new();
    out.try_reserve_exact(n).ok()?;
    out.resize(n, 0);
    r.apply(rgba.as_chunks::<4>().0, out.as_chunks_mut::<4>().0);
    Some((r.width, r.height, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    const WHITE: Color = [255; 4];
    const BLACK: Color = [0, 0, 0, 255];
    const RED: Color = [255, 0, 0, 255];
    const CLEAR: Color = [0; 4];

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }
    fn put(doc: &mut Document, x: usize, y: usize, color: Color) {
        doc.layers[doc.active].pixels.as_chunks_mut::<4>().0[y * doc.width as usize + x] = color;
    }
    fn numbered(w: u32, h: u32) -> Document {
        let pixels: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i + 1) as u8, 0, 0, 255])
            .collect();
        Document::from_rgba(w, h, pixels).unwrap()
    }
    fn ids(doc: &Document) -> Vec<u8> {
        doc.layers[doc.active]
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .collect()
    }

    #[test]
    fn hit_test_includes_edges_handles_extremes_and_concave_notches() {
        let poly = [(-3, -3), (3, -3), (3, 3), (0, 0), (-3, 3)];
        for p in [(0, 0), (1, 1), (2, -2), (-3, 3), (0, -3), (-3, 1)] {
            assert!(polygon_contains(&poly, p), "{p:?}");
        }
        for p in [(0, 1), (2, 3), (-1, 2), (4, -2)] {
            assert!(!polygon_contains(&poly, p), "{p:?}");
        }
        assert!(!polygon_contains(&poly[..2], (0, 0)));
        let lo = i32::MIN;
        let hi = i32::MAX;
        let outer = [(lo, lo), (hi, lo), (hi, hi), (lo, hi)];
        assert!(polygon_contains(&outer, (0, 0)));
        let mut pixels = vec![255; 8 * 8 * 4];
        mask_pixels(rect(-4, -4, 8, 8), &mut pixels, &outer);
        assert!(pixels.iter().all(|&x| x == 255));
    }

    #[test]
    fn raster_mask_matches_independent_hit_test_including_self_crossings() {
        // A deterministic corpus of off-canvas paths with coincident vertices,
        // slanted, horizontal and crossing edges. No random external dependency.
        let mut state = 0xC0FFEE_u32;
        let mut coord = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 16) % 31) as i32 - 15
        };
        let bounds = rect(-9, -7, 17, 13);
        for n in 3..25 {
            for _ in 0..16 {
                let poly: Vec<_> = (0..n).map(|_| (coord(), coord())).collect();
                let mut pixels = vec![255; 17 * 13 * 4];
                mask_pixels(bounds, &mut pixels, &poly);
                for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
                    let pos = ((i % 17) as i32 - 9, (i / 17) as i32 - 7);
                    let expected = if polygon_contains(&poly, pos) {
                        WHITE
                    } else {
                        CLEAR
                    };
                    assert_eq!(*p, expected, "{pos:?} {poly:?}");
                }
            }
        }
        let mut invalid = [99; 3];
        mask_pixels(bounds, &mut invalid, &[]);
        assert_eq!(invalid, [99; 3]);
    }

    #[test]
    fn masked_delete_and_invert_are_clipped_and_scoped_to_active_layer() {
        let mut doc = Document::new(4, 4);
        doc.add_layer();
        doc.layers[1].pixels.fill(195);
        let poly = [(0, 0), (3, 0), (0, 3)];
        invert_selection(&mut doc, rect(-2, -2, 7, 7), Some(&poly));
        assert_eq!(doc.copy_rect(rect(1, 1, 1, 1)), [60, 60, 60, 195]);
        assert_eq!(doc.copy_rect(rect(3, 3, 1, 1)), [195; 4]);
        clear_selection(&mut doc, rect(1, 0, 3, 4), Some(&poly));
        assert_eq!(doc.copy_rect(rect(1, 1, 1, 1)), CLEAR);
        assert_eq!(doc.copy_rect(rect(0, 3, 1, 1)), [60, 60, 60, 195]);
        assert_eq!(doc.copy_rect(rect(3, 3, 1, 1)), [195; 4]);
        assert_eq!(doc.layers[0].pixels, vec![255; 4 * 4 * 4]);
        invert(&mut doc, Some(rect(i32::MAX, i32::MAX, u32::MAX, u32::MAX)));
        invert(&mut doc, None);
        assert_eq!(doc.copy_rect(rect(3, 3, 1, 1)), [60, 60, 60, 195]);
    }

    #[test]
    fn moving_overlap_clipping_and_transparency_never_smear() {
        let mut doc = numbered(5, 1);
        doc.checkpoint();
        transfer_selection(&mut doc, rect(0, 0, 4, 1), (1, 0), None, false, None);
        assert_eq!(ids(&doc), [0, 1, 2, 3, 4]);
        assert!(doc.undo());
        assert_eq!(ids(&doc), [1, 2, 3, 4, 5]);
        transfer_selection(&mut doc, rect(1, 0, 3, 1), (-1, 0), None, true, None);
        assert_eq!(ids(&doc), [3, 4, 3, 4, 5]);
        let mut doc = numbered(6, 1);
        transfer_selection(
            &mut doc,
            rect(0, 0, 3, 1),
            (3, 0),
            None,
            false,
            Some([2, 0, 0, 255]),
        );
        assert_eq!(ids(&doc), [0, 2, 0, 1, 5, 3]);
        transfer_selection(&mut doc, rect(-1, 0, 3, 1), (1, 0), None, true, None);
        assert_eq!(ids(&doc), [0, 2, 0, 2, 5, 3]);
    }

    #[test]
    fn transfer_uses_global_freeform_coordinates_and_preserves_surroundings() {
        let mut doc = numbered(7, 3);
        let path = [(1, 0), (3, 0), (1, 2)];
        transfer_selection(&mut doc, rect(1, 0, 3, 3), (4, 0), Some(&path), false, None);
        assert_eq!(
            ids(&doc),
            [
                1, 0, 0, 0, 2, 3, 4, 8, 0, 0, 11, 9, 10, 14, 15, 0, 17, 18, 16, 20, 21
            ]
        );
    }

    #[test]
    fn background_protects_corner_object_island_and_other_layer() {
        let mut doc = Document::new(7, 7);
        doc.duplicate_layer();
        put(&mut doc, 0, 0, RED);
        for k in 2..=4 {
            put(&mut doc, k, 2, BLACK);
            put(&mut doc, k, 4, BLACK);
            put(&mut doc, 2, k, BLACK);
            put(&mut doc, 4, k, BLACK);
        }
        put(&mut doc, 1, 1, [250, 250, 255, 255]);
        remove_background(&mut doc, 5);
        assert_eq!(doc.copy_rect(rect(0, 0, 1, 1)), RED);
        assert_eq!(doc.copy_rect(rect(1, 1, 1, 1)), CLEAR);
        assert_eq!(doc.copy_rect(rect(2, 2, 1, 1)), BLACK);
        assert_eq!(doc.copy_rect(rect(3, 3, 1, 1)), WHITE);
        assert_eq!(doc.copy_rect(rect(6, 6, 1, 1)), CLEAR);
        assert!(doc.layers[0].pixels.iter().all(|&v| v == 255));
        let snapshot = doc.layers.clone();
        remove_background(&mut doc, 5);
        assert_eq!(snapshot, doc.layers);
    }

    #[test]
    fn background_tiny_and_transparent_edges() {
        for (w, h) in [(1, 1), (15, 1), (1, 15)] {
            let mut doc = Document::new(w, h);
            remove_background(&mut doc, 0);
            assert!(doc.flatten().iter().all(|&b| b == 0));
            remove_background(&mut doc, 255);
        }
        let mut doc = Document::new(4, 4);
        doc.clear_rect(rect(0, 0, 4, 4));
        put(&mut doc, 1, 1, RED);
        remove_background(&mut doc, 255);
        assert_eq!(doc.pixel(1, 1), RED);
    }

    #[test]
    fn skew_preserves_all_pixels_layers_and_undo_across_extreme_signs() {
        for x in [-45.0, 45.0] {
            for y in [-45.0, 45.0] {
                let mut doc = numbered(3, 2);
                doc.duplicate_layer();
                doc.layers[0].visible = false;
                doc.checkpoint();
                assert!(skew(&mut doc, x, y));
                assert_eq!((doc.width, doc.height, doc.active), (4, 5, 1));
                assert!(!doc.layers[0].visible);
                assert_eq!(doc.layers[0].pixels, doc.layers[1].pixels);
                let mut found: Vec<_> = ids(&doc).into_iter().filter(|&n| n > 0).collect();
                found.sort();
                assert_eq!(found, [1, 2, 3, 4, 5, 6]);
                assert!(doc.undo());
                assert_eq!(ids(&doc), [1, 2, 3, 4, 5, 6]);
                assert!(doc.redo());
                assert_eq!((doc.width, doc.height), (4, 5));
            }
        }
        let mut doc = numbered(2, 2);
        assert!(skew(&mut doc, -45.0, 0.0));
        assert_eq!(ids(&doc), [0, 1, 2, 3, 4, 0]);
    }

    #[test]
    fn invalid_geometry_is_rejected_without_touching_pixels_or_metadata() {
        let mut doc = Document::new(3, 1000);
        let snapshot = doc.layers.clone();
        assert!(!skew(&mut doc, 89.0, 0.0));
        assert!(!skew(&mut doc, 0.0, 90.0));
        assert!(!skew(&mut doc, f64::NAN, 0.0));
        assert!(!rotate_arbitrary(&mut doc, f64::INFINITY));
        assert!(rotate_pixels(2, 2, &[0; 4], 30.0).is_none());
        assert!(rotate_pixels(u32::MAX, 0, &[], 30.0).is_none());
        assert_eq!((doc.width, doc.height), (3, 1000));
        assert_eq!(doc.layers, snapshot);
    }

    #[test]
    fn separate_rotation_bands_are_identical_to_full_frame() {
        let source = numbered(11, 17);
        let raw = source.layers[0].pixels.as_chunks::<4>().0;
        let r = Rotation::new(11, 17, -32.25).unwrap();
        let size = r.width as usize * r.height as usize;
        let mut frame = vec![CLEAR; size];
        let mut parts = vec![CLEAR; size];
        r.apply_rows(raw, &mut frame, 0);
        for (i, rows) in parts.chunks_mut(r.width as usize * 3).enumerate() {
            r.apply_rows(raw, rows, i * 3);
        }
        assert_eq!(frame, parts);
    }

    #[test]
    fn arbitrary_rotation_exact_at_quarter_turns_and_correct_at_alpha_edges() {
        let mut doc = numbered(3, 2);
        doc.duplicate_layer();
        doc.layers[0].visible = false;
        put(&mut doc, 2, 1, [6, 55, 33, 0]);
        let snapshot = doc.layers.clone();
        assert!(rotate_arbitrary(&mut doc, 450.0));
        assert_eq!((doc.width, doc.height), (2, 3));
        assert_eq!(ids(&doc), [4, 1, 5, 2, 6, 3]);
        assert!(rotate_arbitrary(&mut doc, -90.0));
        assert_eq!(doc.layers, snapshot);
        let data = [RED, [0, 255, 0, 0], [0, 255, 0, 0], RED].concat();
        let (w, h, rotated) = rotate_pixels(2, 2, &data, 45.0).unwrap();
        assert_eq!((w, h), (3, 3));
        assert!(
            rotated
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| (1..255).contains(&p[3]))
        );
        for p in rotated.as_chunks::<4>().0.iter().filter(|p| p[3] != 0) {
            assert_eq!(p[..3], [255, 0, 0]);
        }
    }
}
