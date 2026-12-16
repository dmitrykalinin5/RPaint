//! A shape is geometry until accepted. Its style is read from the ribbon
//! each time we paint or apply it, never baked into the document while editing.
use super::*;
use selection_geometry::Handle;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Grip {
    Create,
    Move {
        start: Point,
        from: Point,
        to: Point,
    },
    Resize {
        start: Point,
        source: Rect,
        handle: Handle,
    },
    Endpoint {
        first: bool,
        offset: Point,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ShapeDraft {
    kind: Shape,
    from: Point,
    to: Point,
    secondary: bool,
    grip: Option<Grip>,
}

#[derive(Clone, Copy)]
struct Style {
    size: u32,
    outline: Option<Color>,
    fill: Option<Color>,
}

impl Style {
    fn has_ink(self) -> bool {
        self.outline.is_some() || self.fill.is_some()
    }
}

fn center(p: Point, z: f64) -> (f64, f64) {
    ((f64::from(p.0) + 0.5) * z, (f64::from(p.1) + 0.5) * z)
}

// Keep the angle/square intact even if just one edge hits the canvas.
fn target(doc: &Document, a: Point, p: Point, shift: bool, line: bool) -> Point {
    let p = clip_point(doc, p);
    if !shift || p == a {
        return p;
    }
    let mut q = constrain(a, p, line);
    if line && (q.0 == a.0 || q.1 == a.1) {
        return q;
    }
    // A perfectly vertical/horizontal drag on the last row/column must
    // expand towards the inside of the canvas, not collapse into a dot.
    if p.0 == a.0 && q.0 >= doc.width as i32 {
        q.0 = 2 * a.0 - q.0;
    }
    if p.1 == a.1 && q.1 >= doc.height as i32 {
        q.1 = 2 * a.1 - q.1;
    }
    let q = clip_point(doc, q);
    let (dx, dy) = (q.0 - a.0, q.1 - a.1);
    let length = dx.abs().min(dy.abs());
    (a.0 + length * dx.signum(), a.1 + length * dy.signum())
}

// Restrict scaling to the available space about the fixed edge or centre.
// Clipping the resulting rectangle instead would break Shift proportions.
fn bounded_resize(
    doc: &Document,
    source: Rect,
    handle: Handle,
    start: Point,
    end: Point,
    shift: bool,
) -> Rect {
    let r = selection_geometry::drag_extent(source, handle, start, end, shift);
    if r.x >= 0
        && r.y >= 0
        && r.x + r.w as i32 <= doc.width as i32
        && r.y + r.h as i32 <= doc.height as i32
    {
        return r;
    }
    let room = |start: i32, len: u32, limit: u32, axis: i32| {
        let start = start as u32;
        match axis {
            -1 => start + len,
            1 => limit - start,
            _ => (2 * start + len).min(2 * (limit - start) - len + 1),
        }
    };
    let mw = room(source.x, source.w, doc.width, handle.0);
    let mh = room(source.y, source.h, doc.height, handle.1);
    let (w, h) = if shift {
        let k = (f64::from(mw) / f64::from(source.w)).min(f64::from(mh) / f64::from(source.h));
        let scaled = |v: u32| (f64::from(v) * k).round() as u32;
        (scaled(source.w), scaled(source.h))
    } else {
        (r.w.min(mw), r.h.min(mh))
    };
    let anchor = |start: i32, old: u32, new: u32, axis: i32| {
        let delta = old as i32 - new as i32;
        start
            + match axis {
                -1 => delta,
                1 => 0,
                _ => delta.div_euclid(2),
            }
    };
    Rect {
        x: anchor(source.x, source.w, w, handle.0),
        y: anchor(source.y, source.h, h, handle.1),
        w,
        h,
    }
}

impl ShapeDraft {
    fn new(kind: Shape, from: Point, secondary: bool) -> Self {
        Self {
            kind,
            from,
            to: from,
            secondary,
            grip: Some(Grip::Create),
        }
    }

    fn style(&self, s: &State, size: u32, opacity: f64) -> Style {
        let (front, back) = s.active_colors(self.secondary, opacity);
        let line = self.kind == Shape::Line;
        Style {
            size,
            outline: ((line || s.outline) && front[3] != 0).then_some(front),
            fill: (!line && s.shape_fill && back[3] != 0).then_some(back),
        }
    }

    fn hit(&self, p: Point, (x, y): (f64, f64), z: f64, size: u32) -> Option<Grip> {
        let moving = Grip::Move {
            start: p,
            from: self.from,
            to: self.to,
        };
        let stroke = f64::from(size) * z / 2.;
        if self.kind == Shape::Line {
            let (ax, ay) = center(self.from, z);
            let (bx, by) = center(self.to, z);
            let (dx, dy) = (bx - ax, by - ay);
            let length_sq = dx * dx + dy * dy;
            let t = if length_sq == 0. {
                1.
            } else {
                (((x - ax) * dx + (y - ay) * dy) / length_sq).clamp(0., 1.)
            };
            let distance = (x - ax - t * dx).hypot(y - ay - t * dy);
            let a = (x - ax).hypot(y - ay);
            let b = (x - bx).hypot(y - by);
            // Leave a move target between the nodes even on a short line.
            if a.min(b) <= 7. && !((0.3..=0.7).contains(&t) && distance <= 3.) {
                let first = a < b;
                let node = if first { self.from } else { self.to };
                return Some(Grip::Endpoint {
                    first,
                    offset: (node.0 - p.0, node.1 - p.1),
                });
            }
            return (distance <= stroke.max(5.)).then_some(moving);
        }
        let source = rect(self.from, self.to);
        let (left, top) = (f64::from(source.x) * z, f64::from(source.y) * z);
        let (w, h) = (f64::from(source.w) * z, f64::from(source.h) * z);
        let dx = (x - left - w / 2.).abs();
        let dy = (y - top - h / 2.).abs();
        if dx <= (w / 4.).min(3.) && dy <= (h / 4.).min(3.) {
            return Some(moving);
        }
        if let Some(handle) = selection_geometry::hit(source, z, x, y) {
            return Some(Grip::Resize {
                start: p,
                source,
                handle,
            });
        }
        (dx <= w / 2. + stroke && dy <= h / 2. + stroke).then_some(moving)
    }

    fn translate(&mut self, doc: &Document, from: Point, to: Point, dx: i32, dy: i32) {
        let dx = dx.clamp(-from.0.min(to.0), doc.width as i32 - 1 - from.0.max(to.0));
        let dy = dy.clamp(-from.1.min(to.1), doc.height as i32 - 1 - from.1.max(to.1));
        self.from = (from.0 + dx, from.1 + dy);
        self.to = (to.0 + dx, to.1 + dy);
    }

    fn update(&mut self, doc: &Document, p: Point, shift: bool) {
        match self.grip {
            Some(Grip::Create) => {
                self.to = target(doc, self.from, p, shift, self.kind == Shape::Line)
            }
            Some(Grip::Endpoint { first, offset }) => {
                let p = (p.0 + offset.0, p.1 + offset.1);
                if first {
                    self.from = target(doc, self.to, p, shift, true);
                } else {
                    self.to = target(doc, self.from, p, shift, true);
                }
            }
            Some(Grip::Move { start, from, to }) => {
                let (mut dx, mut dy) = (p.0 - start.0, p.1 - start.1);
                if shift {
                    if dx.abs() >= dy.abs() {
                        dy = 0;
                    } else {
                        dx = 0;
                    }
                }
                self.translate(doc, from, to, dx, dy);
            }
            Some(Grip::Resize {
                start,
                source,
                handle,
            }) => {
                let r = bounded_resize(doc, source, handle, start, p, shift);
                self.from = (r.x, r.y);
                self.to = (r.x + r.w as i32 - 1, r.y + r.h as i32 - 1);
            }
            None => (),
        }
    }

    fn commit(self, doc: &mut Document, style: Style) -> bool {
        style.has_ink()
            && doc.edit_if_changed(|doc| {
                doc.shape(
                    self.kind,
                    self.from,
                    self.to,
                    style.size,
                    style.outline,
                    style.fill,
                )
            })
    }
}

fn hit(s: &State, draft: &ShapeDraft, x: f64, y: f64, size: u32) -> Option<Grip> {
    let width = if s.outline || draft.kind == Shape::Line {
        size
    } else {
        0
    };
    draft.hit(doc_point(s, x, y), (x - PAD, y - PAD), s.zoom, width)
}

pub(super) fn cursor(s: &State, x: f64, y: f64, size: u32) -> Option<&'static str> {
    let draft = s.shape_draft.as_ref()?;
    Some(match draft.grip.or_else(|| hit(s, draft, x, y, size)) {
        Some(Grip::Move { .. }) => "move",
        Some(Grip::Endpoint { .. }) if draft.grip.is_some() => "grabbing",
        Some(Grip::Endpoint { .. }) => "grab",
        Some(Grip::Resize {
            handle: Handle(a, b),
            ..
        }) => match (a, b) {
            (0, _) => "ns-resize",
            (_, 0) => "ew-resize",
            _ if a == b => "nwse-resize",
            _ => "nesw-resize",
        },
        _ => "crosshair",
    })
}

impl Editor {
    pub(super) fn commit_shape(self: &Rc<Self>) -> bool {
        let mut s = self.state.borrow_mut();
        let Some(draft) = s.shape_draft.take() else {
            return false;
        };
        let style = draft.style(
            &s,
            self.ui().size.value() as u32,
            self.ui().opacity.value() / 100.,
        );
        if draft.commit(&mut s.doc, style) {
            s.changed();
        }
        drop(s);
        self.ui().canvas.set_cursor_from_name(Some("crosshair"));
        self.refresh();
        true
    }

    pub(super) fn cancel_shape(self: &Rc<Self>) -> bool {
        if self.state.borrow_mut().shape_draft.take().is_none() {
            return false;
        }
        self.ui().canvas.set_cursor_from_name(Some("crosshair"));
        self.refresh();
        true
    }

    pub(super) fn nudge_shape(self: &Rc<Self>, dx: i32, dy: i32) -> bool {
        let mut s = self.state.borrow_mut();
        let State {
            shape_draft, doc, ..
        } = &mut *s;
        let Some(draft) = shape_draft.as_mut().filter(|d| d.grip.is_none()) else {
            return false;
        };
        draft.translate(doc, draft.from, draft.to, dx, dy);
        drop(s);
        self.ui().canvas.queue_draw();
        true
    }

    pub(super) fn shape_press(
        self: &Rc<Self>,
        x: f64,
        y: f64,
        secondary: bool,
        _mods: gdk::ModifierType,
    ) -> bool {
        let mut s = self.state.borrow_mut();
        let Some(kind) = shape(&s.tool).filter(|k| *k != Shape::Curve) else {
            return false;
        };
        if s.drag.is_some() {
            return false;
        }
        if let Some(mut draft) = s.shape_draft {
            draft.grip = hit(&s, &draft, x, y, self.ui().size.value() as u32);
            if draft.grip.is_none() {
                // Commit the current shape without starting a second one-dot shape.
                drop(s);
                self.commit_shape();
                return true;
            }
            s.shape_draft = Some(draft);
            drop(s);
            self.ui().canvas.queue_draw();
            return true;
        }
        let p = doc_point(&s, x, y);
        if !inside(&s.doc, p) || (!secondary && resize_handle(&s, x, y).is_some()) {
            return false;
        }
        s.selection = None;
        s.shape_draft = Some(ShapeDraft::new(kind, p, secondary));
        drop(s);
        self.refresh();
        true
    }

    pub(super) fn shape_move(&self, x: f64, y: f64, mods: gdk::ModifierType) -> bool {
        let mut s = self.state.borrow_mut();
        let p = doc_point(&s, x, y);
        let State {
            shape_draft, doc, ..
        } = &mut *s;
        let Some(draft) = shape_draft else {
            return false;
        };
        draft.update(doc, p, mods.contains(gdk::ModifierType::SHIFT_MASK));
        drop(s);
        self.ui().canvas.queue_draw();
        true
    }

    pub(super) fn shape_release(self: &Rc<Self>, x: f64, y: f64, mods: gdk::ModifierType) -> bool {
        if !self.shape_move(x, y, mods) {
            return false;
        }
        if let Some(draft) = self.state.borrow_mut().shape_draft.as_mut() {
            draft.grip = None;
        }
        self.refresh();
        true
    }
}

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
        let fixed = |v: f64| (v * 65536.).round() / 65536.;
        let step = fixed(1. / (scale * zoom));
        let bias = fixed(mid / zoom - (mid * scale + origin) * step);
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
        let target = c.target();
        let (sx, sy) = target.device_scale();
        let (dx, dy) = target.device_offset();
        let (x, y) = c.user_to_device(0., 0.);
        let (w, h) = c.user_to_device_distance(1., 1.).unwrap_or((1., 1.));
        Self {
            x: Axis::new(x * sx + dx, w * sx, (left + right) / 2., zoom),
            y: Axis::new(y * sy + dy, h * sy, (top + bottom) / 2., zoom),
        }
    }

    fn paint(&self, c: &cairo::Context, image: &cairo::ImageSurface, x: i32, y: i32) {
        let pattern = cairo::SurfacePattern::create(image);
        pattern.set_filter(cairo::Filter::Nearest);
        pattern.set_matrix(cairo::Matrix::new(
            self.x.scale * self.x.step,
            0.,
            0.,
            self.y.scale * self.y.step,
            self.x.source(0.) - f64::from(x),
            self.y.source(0.) - f64::from(y),
        ));
        let _ = c.set_source(&pattern);
        let _ = c.paint();
    }
}

pub(super) fn paint_base(c: &cairo::Context, image: &cairo::ImageSurface, z: f64) {
    let _ = c.save();
    Sampling::new(c, z).paint(c, image, 0, 0);
    let _ = c.restore();
}

pub(super) fn paint_tile(
    c: &cairo::Context,
    image: &cairo::ImageSurface,
    r: Rect,
    z: f64,
    dark: bool,
) {
    let sampling = Sampling::new(c, z);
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
    // This tile already includes every layer, so clear the old composite.
    checker(c, dark);
    sampling.paint(c, image, r.x, r.y);
    let _ = c.restore();
}

// Limit scratch space by rendering only the requested viewport in small tiles.
// The engine intersects each tile with the shape's ink bounds before allocation.
fn tiles(c: &cairo::Context, doc: &Document, z: f64) -> impl Iterator<Item = Rect> + use<> {
    const SIDE: usize = 1024;
    let (left, top, right, bottom) =
        c.clip_extents()
            .unwrap_or((0., 0., f64::from(doc.width) * z, f64::from(doc.height) * z));
    let left = ((left / z).floor() as i32).max(0);
    let top = ((top / z).floor() as i32).max(0);
    let right = ((right / z).ceil() as i32).min(doc.width as i32);
    let bottom = ((bottom / z).ceil() as i32).min(doc.height as i32);
    (top..bottom).step_by(SIDE).flat_map(move |y| {
        (left..right).step_by(SIDE).map(move |x| Rect {
            x,
            y,
            w: (right - x).min(SIDE as i32) as u32,
            h: (bottom - y).min(SIDE as i32) as u32,
        })
    })
}

pub(super) fn draw(c: &cairo::Context, s: &State, dark: bool, size: u32, opacity: f64) {
    let Some(draft) = s.shape_draft.as_ref() else {
        return;
    };
    let style = draft.style(s, size, opacity);
    let z = s.zoom;
    let doc = &s.doc;
    let _ = c.save();
    if style.has_ink() && doc.layers[doc.active].visible {
        for clip in tiles(c, doc, z) {
            let Some((r, pixels)) = doc.shape_preview(
                draft.kind,
                draft.from,
                draft.to,
                style.size,
                style.outline,
                style.fill,
                clip,
            ) else {
                continue;
            };
            if let Some(tile) = surface(r.w, r.h, &pixels) {
                paint_tile(c, &tile, r, z, dark);
            }
        }
    }
    if draft.grip != Some(Grip::Create) {
        if draft.kind == Shape::Line {
            for p in [draft.from, draft.to] {
                let (x, y) = center(p, z);
                c.rectangle(x - 3.5, y - 3.5, 7., 7.);
                color(c, WHITE);
                let _ = c.fill_preserve();
                color(c, [35, 88, 157, 255]);
                c.set_line_width(1.5);
                let _ = c.stroke();
            }
        } else {
            let r = rect(draft.from, draft.to);
            dash_rect(c, r, z);
            selection_geometry::handles(c, r, z);
        }
    }
    let _ = c.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(doc: Document) -> State {
        State {
            doc,
            ..State::default()
        }
    }

    #[test]
    fn move_resize_restyle_then_commit_is_one_undo() {
        let mut s = state(Document::new(120, 100));
        let mut d = ShapeDraft::new(Shape::Rectangle, (59, 39), true);
        d.update(&s.doc, (20, 20), false);
        d.grip = d.hit((40, 30), (40., 30.), 1., 1);
        d.update(&s.doc, (70, 40), false);
        assert_eq!((d.from, d.to), ((89, 49), (50, 30)));
        d.grip = d.hit((90, 40), (90., 40.), 1., 1);
        d.update(&s.doc, (300, 200), true);
        assert_eq!((d.from, d.to), ((50, 22), (119, 56)));
        assert!(d.hit((18, 30), (18., 30.), 1., 1).is_none());
        assert_eq!(d.style(&s, 1, 1.).outline, Some(WHITE));
        s.secondary = [234, 84, 23, 254];
        s.primary = [0, 0, 255, 255];
        s.shape_fill = true;
        let style = d.style(&s, 5, 0.5);
        assert_eq!(style.outline, Some([234, 84, 23, 127]));
        assert_eq!(style.fill, Some([0, 0, 255, 128]));
        assert!(!s.doc.can_undo());
        assert_eq!(s.doc.pixel(60, 30), WHITE);
        assert!(d.commit(&mut s.doc, style));
        let result = s.doc.flatten();
        assert_ne!(s.doc.pixel(60, 30), WHITE);
        assert_eq!(s.doc.pixel(20, 20), WHITE);
        assert!(s.doc.undo());
        assert!(!s.doc.can_undo() && s.doc.can_redo());
        assert!(s.doc.flatten().iter().all(|&b| b == 255));
        // Transparent, disabled and identical edits must not clear redo.
        let transparent = d.style(&s, 5, 0.);
        assert!(!d.commit(&mut s.doc, transparent));
        s.shape_fill = false;
        s.outline = false;
        let disabled = d.style(&s, 5, 1.);
        assert!(!d.commit(&mut s.doc, disabled));
        s.outline = true;
        s.secondary = WHITE;
        let identical = d.style(&s, 5, 1.);
        assert!(!d.commit(&mut s.doc, identical));
        assert!(s.doc.redo());
        assert_eq!(s.doc.flatten(), result);
    }

    #[test]
    fn all_eight_handles_and_center_match_cursor_at_each_zoom() {
        let mut s = state(Document::new(100, 100));
        assert_eq!(cursor(&s, PAD, PAD, 1), None);
        let mut d = ShapeDraft::new(Shape::Ellipse, (10, 20), false);
        d.update(&s.doc, (89, 59), false);
        d.grip = None;
        s.shape_draft = Some(d);
        for z in [0.125, 1., 3., 16.] {
            s.zoom = z;
            for (x, y, expected) in [
                (10., 20., "nwse-resize"),
                (90., 20., "nesw-resize"),
                (10., 60., "nesw-resize"),
                (90., 60., "nwse-resize"),
                (50., 20., "ns-resize"),
                (50., 60., "ns-resize"),
                (10., 40., "ew-resize"),
                (90., 40., "ew-resize"),
                (50., 40., "move"),
            ] {
                assert_eq!(cursor(&s, PAD + x * z, PAD + y * z, 1), Some(expected));
            }
            assert_eq!(cursor(&s, 0., 0., 1), Some("crosshair"));
        }
    }

    #[test]
    fn shift_and_resize_preserve_opposite_anchor_even_at_canvas_edges() {
        let doc = Document::new(113, 90);
        assert_eq!(target(&doc, (105, 10), (112, 52), true, false), (112, 17));
        assert_eq!(target(&doc, (112, 89), (12, 89), true, false), (23, 0));
        for source in [full(&doc), rect((35, 29), (45, 50)), rect((4, 9), (4, 9))] {
            for a in -1..=1 {
                for b in -1..=1 {
                    if a == 0 && b == 0 {
                        continue;
                    }
                    for end in [(-32768, -32768), (32768, 32768), (-200, 300), (20, 3)] {
                        for keep in [false, true] {
                            let r = bounded_resize(&doc, source, Handle(a, b), (0, 0), end, keep);
                            let fixed =
                                |axis, start: i32, len: u32| 2 * start + (1 - axis) * len as i32;
                            assert!(r.w > 0 && r.h > 0 && r.x >= 0 && r.y >= 0);
                            assert!(r.x + r.w as i32 <= 113 && r.y + r.h as i32 <= 90);
                            assert!(
                                fixed(a, r.x, r.w).abs_diff(fixed(a, source.x, source.w))
                                    <= u32::from(a == 0)
                            );
                            assert!(
                                fixed(b, r.y, r.h).abs_diff(fixed(b, source.y, source.h))
                                    <= u32::from(b == 0)
                            );
                            if keep {
                                assert!(
                                    (r.w * source.h).abs_diff(r.h * source.w)
                                        <= source.w.max(source.h)
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn line_endpoint_has_no_jump_and_body_hit_uses_distance_not_bounds() {
        let doc = Document::new(130, 120);
        let mut d = ShapeDraft::new(Shape::Line, (85, 15), false);
        d.update(&doc, (15, 85), false);
        d.grip = d.hit((87, 17), (87., 17.), 1., 5);
        assert!(matches!(d.grip, Some(Grip::Endpoint { first: true, .. })));
        d.update(&doc, (87, 17), false);
        assert_eq!(d.from, (85, 15));
        d.update(&doc, (125, 94), true);
        assert_eq!((d.from, d.to), ((123, 85), (15, 85)));
        assert!(d.hit((69, 97), (69., 97.), 1., 5).is_none());
        d.grip = d.hit((69, 97), (69., 97.), 1., 32);
        d.update(&doc, (72, 0), true);
        assert_eq!((d.from, d.to), ((123, 0), (15, 0)));
        d.update(&doc, (200, 110), false);
        assert_eq!((d.from, d.to), ((129, 98), (21, 98)));
        d.translate(&doc, d.from, d.to, -10, -1);
        assert_eq!((d.from, d.to), ((119, 97), (11, 97)));
        assert!(d.hit((12, 90), (12., 90.), 1., 1).is_none());
    }

    // Exercise the actual Cairo tile path, not just the engine's RGBA helper.
    fn canvas(s: &State, scale: f64) -> Vec<u8> {
        let z = s.zoom;
        let (w, h) = (f64::from(s.doc.width) * z, f64::from(s.doc.height) * z);
        let mut image = cairo::ImageSurface::create(
            cairo::Format::ARgb32,
            (w * scale) as i32,
            (h * scale) as i32,
        )
        .unwrap();
        image.set_device_scale(scale, scale);
        {
            let c = cairo::Context::new(&image).unwrap();
            checker(&c, true);
            let base = surface(s.doc.width, s.doc.height, &s.doc.flatten()).unwrap();
            paint_base(&c, &base, z);
            draw(&c, s, true, 5, 0.68);
        }
        image.data().unwrap().to_vec()
    }

    #[test]
    fn cairo_preview_matches_commit_with_covering_layers_and_tiles() {
        let mut doc = Document::from_rgba(
            1056,
            56,
            (0usize..1056 * 56)
                .flat_map(|i| {
                    [
                        (i % 251) as u8,
                        (i % 239) as u8,
                        (i % 233) as u8,
                        (i % 127 + 125) as u8,
                    ]
                })
                .collect(),
        )
        .unwrap();
        doc.add_layer();
        doc.paste(1023, 0, 2, 56, &[255, 247, 221, 175].repeat(2 * 56));
        doc.add_layer();
        doc.paste(1020, 5, 25, 30, &[28, 194, 51, 185].repeat(25 * 30));
        doc.active = 1;
        let mut s = state(doc);
        s.primary = [205, 87, 184, 231];
        s.shape_fill = true;
        let mut d = ShapeDraft::new(Shape::RoundedRectangle, (13, 9), false);
        d.update(&s.doc, (1031, 45), false);
        let style = d.style(&s, 5, 0.68);
        for (z, scale) in [
            (0.125, 1.),
            (0.33, 1.),
            (0.5, 1.),
            (0.67, 1.),
            (0.75, 1.),
            (1., 1.),
            (1.25, 1.),
            (1.5, 1.),
            (2., 1.),
            (0.67, 2.),
            (1.25, 2.),
            (1.5, 1.25),
        ] {
            s.zoom = z;
            s.shape_draft = Some(d);
            let preview = canvas(&s, scale);
            s.shape_draft = None;
            assert!(d.commit(&mut s.doc, style));
            let committed = canvas(&s, scale);
            let different = preview.iter().zip(&committed).position(|(a, b)| a != b);
            assert_eq!(different, None, "zoom {z} × {scale}: first differing byte");
            assert!(s.doc.undo());
        }
    }
}
