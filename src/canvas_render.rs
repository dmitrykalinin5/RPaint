//! Screen rasterization. GTK may record Cairo commands at a scale of one and
//! replay them later at a fractional monitor scale. Two separately clipped
//! draws of the same pixels can then sample different neighbours. Assemble
//! the visible document *before* replay and give GTK one image: the compositor
//! must never interpolate the edges of two cells against the checkerboard.
use super::*;
use canvas_cache::SIDE;

// Pixman samples nearest-neighbour images in 16.16 fixed point. If Cairo
// rounds the inverse transform separately for each clipped draw, a tie may
// select different adjacent pixels on the base and the draft. Quantize once
// about the viewport centre and subtract the tile's integer origin afterwards.
#[derive(Clone, Copy)]
struct Axis {
    origin: f64,
    scale: f64,
    step: f64,
    bias: f64,
}

impl Axis {
    fn new(origin: f64, scale: f64, mid: f64, zoom: f64) -> Self {
        // Keep sampled pixel centres at 2 mod 4 in Pixman's fixed-point
        // units: even a one-unit matrix rounding can never cross an exact tie.
        let step = (16384. / (scale * zoom)).round() / 16384.;
        let ideal = mid / zoom - (mid * scale + origin) * step;
        let half = step * 0.5;
        let bias = ((ideal + half) * 16384.).round() / 16384. - half - 2. / 65536.;
        Self {
            origin,
            scale,
            step,
            bias,
        }
    }

    fn source(self, user: f64) -> f64 {
        (user * self.scale + self.origin) * self.step + self.bias
    }

    // At an exact half-pixel boundary Nearest chooses the preceding sample.
    // Use the very same shared boundary for the right and left of two tiles.
    fn boundary(self, pixel: i32) -> f64 {
        let device = (f64::from(pixel) - self.bias) / self.step;
        ((device + 0.5).floor() - self.origin) / self.scale
    }
}

struct Sampling {
    x: Axis,
    y: Axis,
}

impl Sampling {
    fn new(c: &cairo::Context, zoom: f64) -> Self {
        let (left, top, right, bottom) = c.clip_extents().unwrap_or_default();
        Self::at(c, zoom, (left + right) / 2., (top + bottom) / 2.)
    }
    fn at(c: &cairo::Context, zoom: f64, mx: f64, my: f64) -> Self {
        let target = c.target();
        let (sx, sy) = target.device_scale();
        let (dx, dy) = target.device_offset();
        let (x, y) = c.user_to_device(0., 0.);
        let (w, h) = c.user_to_device_distance(1., 1.).unwrap_or((1., 1.));
        Self {
            x: Axis::new(x * sx + dx, w * sx, mx, zoom),
            y: Axis::new(y * sy + dy, h * sy, my, zoom),
        }
    }

    fn configure(&self, pattern: &cairo::SurfacePattern, x: i32, y: i32) {
        pattern.set_filter(cairo::Filter::Nearest);
        pattern.set_matrix(cairo::Matrix::new(
            self.x.scale * self.x.step,
            0.,
            0.,
            self.y.scale * self.y.step,
            self.x.source(0.) - f64::from(x),
            self.y.source(0.) - f64::from(y),
        ));
    }

    fn paint(&self, c: &cairo::Context, image: &cairo::ImageSurface, x: i32, y: i32) {
        let pattern = cairo::SurfacePattern::create(image);
        self.configure(&pattern, x, y);
        // A later compositor transform may move a boundary by a subpixel.
        // Nearest should never expose a transparent hairline between tiles.
        pattern.set_extend(cairo::Extend::Pad);
        let _ = c.set_source(&pattern);
        let _ = c.paint();
    }
}

pub(super) fn set_checker_pattern(c: &cairo::Context, pattern: &cairo::SurfacePattern) {
    // Anchor the repeated screen pattern once, independently of tile clips.
    Sampling::at(c, 1., 0., 0.).configure(pattern, 0, 0);
}

// A nearest-neighbour bitmap occupies whole device pixels. An antialiased
// canvas clip would blend the draft and its checker twice on the outer row.
pub(super) fn clip_canvas(c: &cairo::Context, width: f64, height: f64) {
    let aa = c.antialias();
    c.set_antialias(cairo::Antialias::None);
    c.rectangle(0., 0., width, height);
    c.clip();
    c.set_antialias(aa);
}

// Viewport changes can move the drawing area without changing its size.
// Invalidate its recording on both scrolling and viewport reallocation.
pub(super) fn wire_viewport(u: &ui::Ui) {
    for adjustment in [u.scroller.hadjustment(), u.scroller.vadjustment()] {
        let canvas = u.canvas.downgrade();
        let other = canvas.clone();
        adjustment.connect_value_changed(move |_| {
            if let Some(canvas) = canvas.upgrade() {
                canvas.queue_draw();
            }
        });
        adjustment.connect_changed(move |_| {
            if let Some(canvas) = other.upgrade() {
                canvas.queue_draw();
            }
        });
    }
}

// GTK's recording clip may be the size of the *whole* zoomed canvas. Limit
// the image pass to what the scroller can actually show, including a small
// allowance for fractional edges. Keep editing and pointer geometry untouched.
pub(super) fn clip_viewport(c: &cairo::Context, u: &ui::Ui) {
    let (w, h) = (u.scroller.width(), u.scroller.height());
    if w <= 0 || h <= 0 {
        return;
    }
    if let Some(p) = u
        .scroller
        .compute_point(&u.canvas, &gtk::graphene::Point::new(0., 0.))
    {
        const MARGIN: f64 = 3.;
        c.rectangle(
            f64::from(p.x()) - PAD - MARGIN,
            f64::from(p.y()) - PAD - MARGIN,
            f64::from(w) + 2. * MARGIN,
            f64::from(h) + 2. * MARGIN,
        );
        c.clip();
    }
}

pub(super) fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.w as i32).min(b.x + b.w as i32);
    let bottom = (a.y + a.h as i32).min(b.y + b.h as i32);
    (x < right && y < bottom).then(|| Rect {
        x,
        y,
        w: (right - x) as u32,
        h: (bottom - y) as u32,
    })
}

fn visible(c: &cairo::Context, doc: &Document, z: f64) -> Option<Rect> {
    let (l, t, r, b) = c.clip_extents().ok()?;
    let x = ((l / z).floor() as i32).max(0);
    let y = ((t / z).floor() as i32).max(0);
    let right = ((r / z).ceil() as i32).min(doc.width as i32);
    let bottom = ((b / z).ceil() as i32).min(doc.height as i32);
    (x < right && y < bottom).then(|| Rect {
        x,
        y,
        w: (right - x) as u32,
        h: (bottom - y) as u32,
    })
}

// Cell boundaries are independent of scroll position and of the shape's ink
// box. Only cells on the last row/column of the document can be smaller.
fn cells(doc: &Document, area: Rect) -> impl Iterator<Item = Rect> + use<> {
    let width = doc.width as i32;
    let height = doc.height as i32;
    let left = area.x / SIDE * SIDE;
    let top = area.y / SIDE * SIDE;
    let right = area.x + area.w as i32;
    let bottom = area.y + area.h as i32;
    (top..bottom).step_by(SIDE as usize).flat_map(move |y| {
        (left..right).step_by(SIDE as usize).map(move |x| Rect {
            x,
            y,
            w: (width - x).min(SIDE) as u32,
            h: (height - y).min(SIDE) as u32,
        })
    })
}

fn paint_cell(c: &cairo::Context, sampling: &Sampling, r: Rect, image: &cairo::ImageSurface) {
    let left = sampling.x.boundary(r.x);
    let top = sampling.y.boundary(r.y);
    let right = sampling.x.boundary(r.x + r.w as i32);
    let bottom = sampling.y.boundary(r.y + r.h as i32);
    if right <= left || bottom <= top {
        return;
    }
    let _ = c.save();
    c.set_antialias(cairo::Antialias::None);
    c.rectangle(left, top, right - left, bottom - top);
    c.clip();
    sampling.paint(c, image, r.x, r.y);
    let _ = c.restore();
}

// Scale is a floating-point property on newer GDK backends. Query it
// dynamically so older GTK runtimes can use their integer scale as before.
pub(super) fn monitor_scale(u: &ui::Ui) -> f64 {
    u.window
        .surface()
        .and_then(|surface| {
            surface
                .find_property("scale")
                .filter(|p| p.value_type() == glib::Type::F64)
                .map(|_| surface.property::<f64>("scale"))
        })
        .unwrap_or_else(|| f64::from(u.canvas.scale_factor()))
}

#[cfg(test)]
pub(super) fn draw(c: &cairo::Context, s: &State, size: u32, opacity: f64) {
    draw_on_monitor(c, s, size, opacity, c.target().device_scale().0);
}

pub(super) fn draw_on_monitor(c: &cairo::Context, s: &State, size: u32, opacity: f64, scale: f64) {
    let Some(view) = visible(c, &s.doc, s.zoom) else {
        return;
    };
    s.cache.begin_frame();
    // Never upscale the document for staging. When zoomed out we only need
    // one sample per physical destination pixel, not the entire source photo.
    // The global origin stays anchored to the document, independent of pan.
    let ratio = (s.zoom * scale)
        .min(1.)
        .min(32765. / f64::from(view.w.max(view.h)));
    let left = (f64::from(view.x) * ratio).floor();
    let top = (f64::from(view.y) * ratio).floor();
    let width = ((f64::from(view.x + view.w as i32) * ratio).ceil() - left) as i32;
    let height = ((f64::from(view.y + view.h as i32) * ratio).ceil() - top) as i32;
    let Ok(frame) = cairo::ImageSurface::create(cairo::Format::ARgb32, width, height) else {
        return;
    };
    let Ok(stage) = cairo::Context::new(&frame) else {
        return;
    };
    stage.set_operator(cairo::Operator::Source);
    stage.translate(-left, -top);
    stage.scale(ratio, ratio);
    let sample = Sampling::new(&stage, 1.);
    let place = |r: Rect, image: &cairo::ImageSurface| {
        if ratio == 1. {
            // Integer, unscaled replacement: this includes transparent holes.
            let (x, y) = (f64::from(r.x), f64::from(r.y));
            stage.rectangle(x, y, f64::from(r.w), f64::from(r.h));
            let _ = stage.set_source_surface(image, x, y);
            let _ = stage.fill();
        } else {
            paint_cell(&stage, &sample, r, image);
        }
    };
    for cell in cells(&s.doc, view) {
        let patch = shape_tool::preview(s, cell, size, opacity)
            .or_else(|| polygon_tool::preview(s, cell, size, opacity));
        if patch.as_ref().is_none_or(|(r, _)| *r != cell)
            && let Some(base) = s.cache.tile(&s.doc, cell)
        {
            place(cell, &base);
        }
        if let Some((r, rgba)) = patch
            && let Some(image) = surface(r.w, r.h, &rgba)
        {
            place(r, &image);
        }
    }
    curve_tool::preview(s, view, |r, rgba| {
        if let Some(image) = surface(r.w, r.h, &rgba) {
            place(r, &image);
        }
    });
    drop(stage);
    let _ = c.save();
    Sampling::new(c, s.zoom / ratio).paint(c, &frame, left as i32, top as i32);
    let _ = c.restore();
}

#[cfg(test)]
pub(super) fn recorded(
    s: &State,
    scale: f64,
    offset: (f64, f64),
    width: i32,
    height: i32,
) -> Vec<u8> {
    let (w, h) = (
        f64::from(s.doc.width) * s.zoom,
        f64::from(s.doc.height) * s.zoom,
    );
    let list = cairo::RecordingSurface::create(
        cairo::Content::ColorAlpha,
        Some(cairo::Rectangle::new(0., 0., w, h)),
    )
    .unwrap();
    {
        let c = cairo::Context::new(&list).unwrap();
        clip_canvas(&c, w, h);
        c.rectangle(
            -offset.0 / scale - 3.,
            -offset.1 / scale - 3.,
            f64::from(width) / scale + 6.,
            f64::from(height) / scale + 6.,
        );
        c.clip();
        draw_on_monitor(&c, s, 5, 0.68, scale);
        c.status().unwrap();
    }
    let mut image = cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).unwrap();
    {
        let c = cairo::Context::new(&image).unwrap();
        c.translate(offset.0, offset.1);
        c.scale(scale, scale);
        c.set_source_surface(&list, 0., 0.).unwrap();
        c.paint().unwrap();
        c.status().unwrap();
    }
    image.data().unwrap().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_has_no_translucent_gaps_or_double_blends_at_cell_edges() {
        for alpha in [255, 137] {
            let s = State {
                doc: Document::from_rgba(544, 544, [41, 113, 219, alpha].repeat(544 * 544))
                    .unwrap(),
                zoom: 1.25,
                ..State::default()
            };
            for scale in [1., 1.25, 1.5, 2.] {
                let frame = recorded(&s, scale, (0.5, 0.5), 660, 660);
                let reference = &frame[4 * (10 * 660 + 10)..][..4];
                assert_eq!(
                    (u32::from_ne_bytes(reference.try_into().unwrap()) >> 24) as u8,
                    alpha
                );
                for (y, row) in frame
                    .as_chunks::<{ 660 * 4 }>()
                    .0
                    .iter()
                    .enumerate()
                    .take(658)
                    .skip(2)
                {
                    let bad = row.as_chunks::<4>().0[2..658]
                        .iter()
                        .position(|p| p != reference);
                    assert_eq!(bad, None, "scale={scale}, alpha={alpha}, y={y}");
                }
            }
        }
    }

    #[test]
    fn pan_in_a_maximum_width_document_only_needs_visible_cells() {
        let doc = Document::new(engine::MAX_SIDE, 16);
        let image = cairo::ImageSurface::create(cairo::Format::ARgb32, 1024, 64).unwrap();
        let c = cairo::Context::new(&image).unwrap();
        c.translate(-(f64::from(doc.width) * 16. - 1024.), 0.);
        let view = visible(&c, &doc, 16.).unwrap();
        assert_eq!(view.w, 64);
        let mut needed = cells(&doc, view);
        let last = needed.next().unwrap();
        assert_eq!(
            (last.x, last.y, last.w, last.h),
            (doc.width as i32 - SIDE, 0, SIDE as u32, 16)
        );
        assert!(needed.next().is_none());
    }
}
