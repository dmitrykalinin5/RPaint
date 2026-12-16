//! Destructive bitmap edits. Each public operation is scoped to the current
//! layer unless it changes canvas geometry. Selection transfer, scaling and
//! commit own their undo step; other operations leave history to the caller.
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
    if x1 == x0 || y1 == y0 || !valid_lasso(rect, path) {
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

/// A colour-keyed lift leaves the keyed background at its original position.
/// The key is RGB only, independent of the current brush opacity.
fn clear_selection_keyed(
    doc: &mut Document,
    rect: Rect,
    polygon: Option<&[Point]>,
    key: Option<Color>,
) {
    if let Some(key) = key {
        edit_selection(doc, rect, polygon, |line| {
            for pixel in line {
                if pixel[..3] != key[..3] {
                    *pixel = [0; 4];
                }
            }
        });
    } else {
        clear_selection(doc, rect, polygon);
    }
}

/// Capture before clearing so moving an overlapping selection never smears.
/// dest is the new upper-left corner, not a displacement.
pub fn transfer_selection(
    doc: &mut Document,
    source: Rect,
    dest: Point,
    polygon: Option<&[Point]>,
    copy: bool,
    transparent_key: Option<Color>,
) -> bool {
    let target = Rect {
        x: dest.0,
        y: dest.1,
        ..source
    };
    scale_selection(doc, source, target, polygon, copy, transparent_key)
}

fn valid_lasso(rect: Rect, path: &[Point]) -> bool {
    // Limit both vertex count and active-edge work. A path zigzagging between
    // extreme Y coordinates must not force hundreds of millions of crossings.
    if !(3..=16_384).contains(&path.len()) {
        return false;
    }
    let top = i64::from(rect.y);
    let bottom = top + i64::from(rect.h);
    let mut previous = path[path.len() - 1].1;
    let mut cost = 0;
    for &(_, y) in path {
        let start = i64::from(y.min(previous)).max(top);
        let end = (i64::from(y.max(previous)) + 1).min(bottom);
        cost += (end - start).max(0);
        if cost > 8_388_608 {
            return false;
        }
        previous = y;
    }
    true
}

fn blank_pixels(w: u32, h: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let len = w as usize * h as usize * 4;
    out.try_reserve_exact(len).ok()?;
    out.resize(len, 0);
    Some(out)
}

/// Sample pixel centres, as in Document::resize_image_nearest. Use the full
/// source and destination for the transform, but store only their intersections
/// with the canvas. Clipping must not stretch or shift the remaining pixels.
fn nearest_region(
    source: Rect,
    capture: Rect,
    rgba: &[u8],
    dest: Rect,
    visible: Rect,
) -> Option<Vec<u8>> {
    let mut out = blank_pixels(visible.w, visible.h)?;
    let input = rgba.as_chunks::<4>().0;
    let nearest = |p: i64, old: u32, new: u32| (2 * p + 1) * i64::from(old) / (2 * i64::from(new));
    let dx = i64::from(visible.x) - i64::from(dest.x);
    let dy = i64::from(visible.y) - i64::from(dest.y);
    let left = i64::from(source.x) - i64::from(capture.x);
    let top = i64::from(source.y) - i64::from(capture.y);
    let xs: Vec<_> = (0..visible.w)
        .map(|x| (left + nearest(dx + i64::from(x), source.w, dest.w)) as usize)
        .collect();
    let stride = capture.w as usize;
    for (y, row) in out
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(visible.w as usize)
        .enumerate()
    {
        let sy = (top + nearest(dy + y as i64, source.h, dest.h)) as usize;
        if sy >= capture.h as usize {
            continue;
        }
        let line = &input[sy * stride..(sy + 1) * stride];
        for (pixel, &sx) in row.iter_mut().zip(&xs) {
            if let Some(&color) = line.get(sx) {
                *pixel = color;
            }
        }
    }
    Some(out)
}

/// Resize straight RGBA without interpolating across transparent/keyed edges.
/// Keep the original buffer during drag so repeated previews never lose detail.
pub fn scale_pixels(w: u32, h: u32, rgba: &[u8], new_w: u32, new_h: u32) -> Option<Vec<u8>> {
    if !Document::valid_size(w, h)
        || !Document::valid_size(new_w, new_h)
        || rgba.len() != w as usize * h as usize * 4
    {
        return None;
    }
    let source = Rect {
        w,
        h,
        ..Rect::default()
    };
    let dest = Rect {
        w: new_w,
        h: new_h,
        ..Rect::default()
    };
    nearest_region(source, source, rgba, dest, dest)
}

/// Resize or move the active-layer selection, staging all pixels before any
/// destructive edit. A rejected/fully invisible drop leaves the source intact.
/// The commit owns exactly one undo step; previews and rejected drops own none.
pub fn scale_selection(
    doc: &mut Document,
    source: Rect,
    dest: Rect,
    polygon: Option<&[Point]>,
    copy: bool,
    transparent_key: Option<Color>,
) -> bool {
    if source == dest
        || !Document::valid_size(source.w, source.h)
        || !Document::valid_size(dest.w, dest.h)
    {
        return false;
    }
    let (Some(capture), Some(visible)) = (clipped(doc, source), clipped(doc, dest)) else {
        return false;
    };
    if polygon.is_some_and(|path| !valid_lasso(capture, path)) {
        return false;
    }
    let mut rgba = doc.copy_rect(capture);
    if let Some(path) = polygon {
        mask_pixels(capture, &mut rgba, path);
    }
    if let Some(key) = transparent_key {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if pixel[..3] == key[..3] {
                *pixel = [0; 4];
            }
        }
    }
    // Avoid allocating a large resize buffer for an empty or fully keyed lift.
    if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        return false;
    }
    if source != capture || dest != visible {
        let Some(out) = nearest_region(source, capture, &rgba, dest, visible) else {
            return false;
        };
        rgba = out;
    } else if (source.w, source.h) != (dest.w, dest.h) {
        let Some(out) = scale_pixels(source.w, source.h, &rgba, dest.w, dest.h) else {
            return false;
        };
        rgba = out;
    }
    commit_selection(doc, capture, visible, polygon, copy, transparent_key, &rgba)
}

/// Commit an already transformed selection. The supplied pixels are local to
/// dest and already masked/keyed. Inspect only the visible destination: if its
/// sole opaque samples would land outside the canvas, never erase the source.
/// A clear and overlapping paste are one edit even when they cancel each other.
pub fn commit_selection(
    doc: &mut Document,
    source: Rect,
    dest: Rect,
    polygon: Option<&[Point]>,
    copy: bool,
    key: Option<Color>,
    rgba: &[u8],
) -> bool {
    if !Document::valid_size(source.w, source.h)
        || !Document::valid_size(dest.w, dest.h)
        || rgba.len() != dest.w as usize * dest.h as usize * 4
    {
        return false;
    }
    let (Some(capture), Some(visible)) = (clipped(doc, source), clipped(doc, dest)) else {
        return false;
    };
    if polygon.is_some_and(|path| !valid_lasso(capture, path)) {
        return false;
    }
    let left = (i64::from(visible.x) - i64::from(dest.x)) as usize;
    let top = (i64::from(visible.y) - i64::from(dest.y)) as usize;
    let rows = rgba.as_chunks::<4>().0.chunks_exact(dest.w as usize);
    let drawable = rows.skip(top).take(visible.h as usize).any(|row| {
        row[left..left + visible.w as usize]
            .iter()
            .any(|pixel| pixel[3] != 0)
    });
    if !drawable {
        return false;
    }
    doc.edit_if_changed(|doc| {
        if !copy {
            clear_selection_keyed(doc, capture, polygon, key);
        }
        doc.paste(dest.x, dest.y, dest.w, dest.h, rgba);
    })
}

/// Mirror a lifted selection. Horizontal means left ↔ right, as in Paint.
pub fn mirror_selection(w: u32, h: u32, rgba: &[u8], horizontal: bool) -> Option<Vec<u8>> {
    if !Document::valid_size(w, h) || rgba.len() != w as usize * h as usize * 4 {
        return None;
    }
    let mut out = blank_pixels(w, h)?;
    let src = rgba.as_chunks::<4>().0.chunks_exact(w as usize);
    let dst = out.as_chunks_mut::<4>().0.chunks_exact_mut(w as usize);
    if horizontal {
        for (row, input) in dst.zip(src) {
            for (p, color) in row.iter_mut().zip(input.iter().rev()) {
                *p = *color;
            }
        }
    } else {
        for (row, input) in dst.zip(src.rev()) {
            row.copy_from_slice(input);
        }
    }
    Some(out)
}

/// Quarter turns are exact, including the hidden RGB of transparent pixels.
/// Positive steps turn clockwise. Rotation::new uses exact cardinal values.
pub fn quarter_turn_selection(
    w: u32,
    h: u32,
    rgba: &[u8],
    turns: i32,
) -> Option<(u32, u32, Vec<u8>)> {
    rotate_pixels(w, h, rgba, f64::from(turns.rem_euclid(4)) * 90.0)
}

/// Local colour-key background removal, not a remote segmentation service.
/// Use a corner consensus, break ties by border coverage, and only remove the
/// connected outside. A foreground object touching a single corner is safe.
pub fn remove_background(doc: &mut Document, tolerance: u8) {
    let (w, h) = (doc.width as usize, doc.height as usize);
    let layer = &mut doc.layers[doc.active].pixels;
    let pixels = layer.as_chunks::<4>().0;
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
    if pending.is_empty() {
        return;
    }
    let pixels = layer.as_chunks_mut::<4>().0;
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
        layer.pixels = rgba.into();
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
    let mut out = blank_pixels(r.width, r.height)?;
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
        assert_eq!(doc.layers[0].pixels.as_slice(), [255; 4 * 4 * 4]);
        invert(&mut doc, Some(rect(i32::MAX, i32::MAX, u32::MAX, u32::MAX)));
        invert(&mut doc, None);
        assert_eq!(doc.copy_rect(rect(3, 3, 1, 1)), [60, 60, 60, 195]);
    }

    #[test]
    fn moving_overlap_clipping_and_transparency_never_smear() {
        let mut doc = numbered(5, 1);
        transfer_selection(&mut doc, rect(0, 0, 4, 1), (1, 0), None, false, None);
        assert_eq!(ids(&doc), [0, 1, 2, 3, 4]);
        assert!(doc.undo());
        assert_eq!(ids(&doc), [1, 2, 3, 4, 5]);
        assert!(!doc.can_undo());
        assert!(doc.can_redo());
        transfer_selection(&mut doc, rect(1, 0, 3, 1), (-1, 0), None, true, None);
        assert_eq!(ids(&doc), [3, 4, 3, 4, 5]);
        assert!(!doc.can_redo());
        assert!(doc.undo());
        assert!(!doc.can_undo());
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
    fn scale_overlap_is_one_undo_action_and_keeps_other_layers_intact() {
        let mut doc = numbered(7, 1);
        doc.duplicate_layer();
        doc.layers[0].visible = false;
        let before = doc.layers.clone();
        assert!(scale_selection(
            &mut doc,
            rect(0, 0, 3, 1),
            rect(1, 0, 6, 1),
            None,
            false,
            None
        ));
        assert_eq!(ids(&doc), [0, 1, 1, 2, 2, 3, 3]);
        assert_eq!(doc.layers[0], before[0]);
        let after = doc.layers.clone();
        assert!(doc.undo());
        assert_eq!(doc.layers, before);
        assert!(!doc.can_undo());
        assert!(doc.redo());
        assert_eq!(doc.layers, after);
    }

    #[test]
    fn scale_mask_holes_and_rgb_key_preserve_every_unselected_pixel() {
        let mut doc = numbered(11, 8);
        let source = rect(1, 0, 3, 3);
        let dest = rect(4, 1, 6, 6);
        let path = [(1, 0), (3, 0), (1, 2)];
        let key = [3, 0, 0, 77]; // alpha differs from the original
        let mut expected = doc.clone();
        for y in 0..3 {
            for x in 1..4 {
                if !polygon_contains(&path, (x, y)) {
                    continue;
                }
                let c = doc.pixel(x, y);
                if c[..3] == key[..3] {
                    continue;
                }
                put(&mut expected, x as usize, y as usize, CLEAR);
                for i in 0..2 {
                    for j in 0..2 {
                        put(
                            &mut expected,
                            (4 + (x - 1) * 2 + i) as usize,
                            (1 + y * 2 + j) as usize,
                            c,
                        );
                    }
                }
            }
        }
        assert!(scale_selection(
            &mut doc,
            source,
            dest,
            Some(&path),
            false,
            Some(key)
        ));
        assert_eq!(doc.layers, expected.layers);
    }

    #[test]
    fn scale_partial_drop_uses_full_extent_and_transparent_source_padding() {
        let mut doc = numbered(6, 1);
        assert!(scale_selection(
            &mut doc,
            rect(1, 0, 3, 1),
            rect(-2, 0, 6, 1),
            None,
            true,
            None
        ));
        assert_eq!(ids(&doc), [3, 3, 4, 4, 5, 6]);
        let mut doc = numbered(8, 1);
        assert!(scale_selection(
            &mut doc,
            rect(-1, 0, 3, 1),
            rect(2, 0, 6, 1),
            None,
            true,
            None
        ));
        assert_eq!(ids(&doc), [1, 2, 3, 4, 1, 1, 2, 2]);
        // Both axes clipped. Compare against staging a padded, uncropped
        // image first, then pasting it at its original (possibly negative) origin.
        for source in [rect(-2, -1, 5, 4), rect(0, 0, 4, 3), rect(2, 1, 4, 4)] {
            for dest in [
                rect(-1, -1, 7, 5),
                rect(1, 1, 4, 5),
                rect(-2, 0, 5, 3),
                rect(2, -1, 2, 4),
            ] {
                let mut doc = numbered(4, 3);
                let mut expected = doc.clone();
                let mut crop =
                    Document::from_rgba(source.w, source.h, doc.copy_rect(source)).unwrap();
                crop.resize_image_nearest(dest.w, dest.h);
                expected.paste(dest.x, dest.y, dest.w, dest.h, &crop.layers[0].pixels);
                scale_selection(&mut doc, source, dest, None, true, None);
                assert_eq!(doc.layers, expected.layers, "{source:?} -> {dest:?}");
            }
        }
    }

    #[test]
    fn scale_copy_blends_alpha_and_does_not_bleed_hidden_colours() {
        let mut doc = Document::new(6, 1);
        put(&mut doc, 0, 0, [255, 0, 0, 128]);
        put(&mut doc, 1, 0, [0, 255, 0, 0]);
        let source = rect(0, 0, 2, 1);
        let before = doc.copy_rect(source);
        assert!(scale_selection(
            &mut doc,
            source,
            rect(2, 0, 4, 1),
            None,
            true,
            None
        ));
        assert_eq!(doc.copy_rect(source), before);
        for x in 2..4 {
            assert_eq!(doc.pixel(x, 0), [255, 127, 127, 255]);
            assert_eq!(doc.pixel(x + 2, 0), WHITE);
        }
    }

    #[test]
    fn rejected_scale_does_not_erase_anything() {
        let mut doc = numbered(3, 2);
        let before = doc.layers.clone();
        doc.checkpoint();
        doc.invert_colors();
        let future = doc.layers.clone();
        assert!(doc.undo());
        let source = rect(0, 0, 2, 1);
        let dest = rect(0, 1, 3, 1);
        for invalid in [
            source,
            rect(0, 0, 0, 1),
            rect(0, 0, u32::MAX, 1),
            rect(0, 0, 32768, 32768),
            rect(i32::MIN, 0, 3, 1),
            rect(0, i32::MAX, 3, 1),
        ] {
            assert!(!scale_selection(
                &mut doc, source, invalid, None, false, None
            ));
        }
        for path in [
            vec![(0, 0); 2],
            vec![(0, 0); 16_385],
            vec![(7, 8), (9, 8), (9, 10)],
        ] {
            assert!(!scale_selection(
                &mut doc,
                source,
                dest,
                Some(&path),
                false,
                None
            ));
        }
        let zigzag = [(0, i32::MIN), (1, i32::MAX)].repeat(8192);
        assert!(!valid_lasso(rect(0, 0, 1, 32768), &zigzag));
        let mut pixels = vec![255; 32768 * 4];
        mask_pixels(rect(0, 0, 1, 32768), &mut pixels, &zigzag);
        assert!(pixels.iter().all(|&b| b == 0));
        assert!(!transfer_selection(
            &mut doc,
            source,
            (9, 0),
            None,
            false,
            None
        ));
        // The only visible output sample matches the transparent key.
        assert!(!scale_selection(
            &mut doc,
            source,
            rect(-3, 1, 4, 1),
            None,
            false,
            Some([2, 0, 0, 255])
        ));
        assert_eq!(doc.layers, before);
        assert!(!doc.can_undo());
        assert!(doc.redo());
        assert_eq!(doc.layers, future);
        assert!(scale_pixels(2, 1, &[0; 7], 2, 2).is_none());
        assert!(mirror_selection(1, 1, &[0; 5], true).is_none());
        assert!(quarter_turn_selection(u32::MAX, 2, &[], 1).is_none());
    }

    #[test]
    fn transparent_clipped_and_identical_transforms_preserve_redo() {
        let mut doc = Document::new(8, 2);
        let opaque = rect(0, 0, 2, 2);
        let empty = rect(2, 0, 2, 2);
        doc.clear_rect(empty);
        put(&mut doc, 2, 0, [120, 0, 23, 0]); // hidden RGB must survive
        let before = doc.layers.clone();
        doc.checkpoint();
        doc.invert_colors();
        let future = doc.layers.clone();
        assert!(doc.undo());
        for selection in [empty, opaque] {
            let key = (selection == opaque).then_some(WHITE);
            assert!(!transfer_selection(
                &mut doc,
                selection,
                (5, 0),
                None,
                false,
                key
            ));
            assert!(!scale_selection(
                &mut doc,
                selection,
                rect(4, 0, 4, 2),
                None,
                false,
                key
            ));
        }
        // Copying the same white and resizing white over itself do not make a branch.
        assert!(!transfer_selection(
            &mut doc,
            opaque,
            (6, 0),
            None,
            true,
            None
        ));
        assert!(!scale_selection(
            &mut doc,
            rect(4, 0, 2, 1),
            rect(4, 0, 4, 2),
            None,
            false,
            None
        ));
        let (_, _, bytes) = quarter_turn_selection(2, 2, &doc.copy_rect(opaque), 1).unwrap();
        assert!(!commit_selection(
            &mut doc, opaque, opaque, None, false, None, &bytes
        ));
        // Only the bottom right pixel is visible on the canvas, and it's transparent.
        let cut = rect(-1, -1, 2, 2);
        let mut pixels = bytes.clone();
        pixels[15] = 0;
        assert!(!commit_selection(
            &mut doc, opaque, cut, None, false, None, &pixels
        ));
        assert!(!commit_selection(
            &mut doc,
            opaque,
            opaque,
            None,
            false,
            None,
            &bytes[..15]
        ));
        assert_eq!(doc.layers, before);
        assert!(!doc.can_undo());
        assert!(doc.redo());
        assert_eq!(doc.layers, future);
    }

    #[test]
    fn rotated_and_mirrored_selections_are_atomic_even_with_layer_alpha() {
        let mut doc = numbered(4, 3);
        doc.duplicate_layer();
        put(&mut doc, 1, 1, [9, 60, 70, 32]);
        let before = doc.layers.clone();
        let source = rect(1, 0, 2, 3);
        let input = doc.copy_rect(source);
        for (w, h, pixels) in [
            quarter_turn_selection(2, 3, &input, 1).unwrap(),
            rotate_pixels(2, 3, &input, 29.).unwrap(),
            (2, 3, mirror_selection(2, 3, &input, true).unwrap()),
        ] {
            let target = rect(1, 0, w, h);
            assert!(commit_selection(
                &mut doc, source, target, None, false, None, &pixels
            ));
            assert!(!doc.can_redo());
            assert_eq!(doc.layers[0], before[0]);
            let after = doc.layers.clone();
            assert!(doc.undo());
            assert!(!doc.can_undo());
            assert_eq!(doc.layers, before);
            assert!(doc.redo());
            assert_eq!(doc.layers, after);
            assert!(doc.undo());
        }
    }

    #[test]
    fn floating_transforms_match_image_commands_without_touching_original_rgba() {
        for (w, h) in [(1, 1), (1, 7), (8, 1), (2, 3), (7, 6)] {
            let mut doc = numbered(w, h);
            put(&mut doc, 0, 0, [23, 47, 19, 0]);
            let input = doc.layers[0].pixels.clone();
            for horizontal in [false, true] {
                let mut expected = doc.clone();
                expected.flip(horizontal);
                assert_eq!(
                    mirror_selection(w, h, &input, horizontal).unwrap(),
                    expected.layers[0].pixels.as_slice()
                );
            }
            for turns in [-1, 0, 1, 2, 3, i32::MIN, i32::MAX] {
                let mut expected = doc.clone();
                expected.rotate(turns);
                let (nw, nh, out) = quarter_turn_selection(w, h, &input, turns).unwrap();
                assert_eq!((nw, nh), (expected.width, expected.height));
                assert_eq!(out, expected.layers[0].pixels.as_slice());
            }
            for (nw, nh) in [(1, 1), (3, 7), (15, 2), (4, 9)] {
                let mut expected = doc.clone();
                expected.resize_image_nearest(nw, nh);
                assert_eq!(
                    scale_pixels(w, h, &input, nw, nh).unwrap(),
                    expected.layers[0].pixels.as_slice()
                );
            }
            assert_eq!(input, doc.layers[0].pixels);
        }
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
