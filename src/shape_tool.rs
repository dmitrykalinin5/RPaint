//! A shape is geometry until accepted. Its style is read from the ribbon
//! each time we paint or apply it, never baked into the document while editing.
use super::*;
use selection_geometry::Handle;

use std::f64::consts::{PI, TAU};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Vec2(f64, f64);

impl Vec2 {
    fn pixel(p: Point) -> Self {
        Self(f64::from(p.0) + 0.5, f64::from(p.1) + 0.5)
    }
    fn add(self, b: Self) -> Self {
        Self(self.0 + b.0, self.1 + b.1)
    }
    fn sub(self, b: Self) -> Self {
        Self(self.0 - b.0, self.1 - b.1)
    }
    fn scale(self, factor: f64) -> Self {
        Self(self.0 * factor, self.1 * factor)
    }
    fn rotate(self, theta: f64) -> Self {
        let (sin, cos) = theta.sin_cos();
        Self(self.0 * cos - self.1 * sin, self.0 * sin + self.1 * cos)
    }
    fn len(self) -> f64 {
        self.0.hypot(self.1)
    }
    fn phase(self) -> f64 {
        self.1.atan2(self.0)
    }
    fn nearest_pixel(self) -> Point {
        ((self.0 - 0.5).round() as i32, (self.1 - 0.5).round() as i32)
    }
}

fn wrap(angle: f64) -> f64 {
    let a = (angle + PI).rem_euclid(TAU) - PI;
    if a.abs() < 1e-10 { 0. } else { a }
}
fn snap(angle: f64, step: f64) -> f64 {
    (angle / step).round() * step
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Grip {
    Create,
    Move {
        start: Point,
        from: Point,
        to: Point,
    },
    Resize {
        start: Point,
        pointer: Vec2,
        source: Rect,
        handle: Handle,
    },
    Endpoint {
        first: bool,
        start: Point,
        offset: Point,
        original: (Point, Point, f64),
        endpoints: [Point; 2],
    },
    Rotate {
        pivot: Vec2,
        angle: f64,
        phase: f64,
        side: usize,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ShapeDraft {
    kind: Shape,
    from: Point,
    to: Point,
    secondary: bool,
    grip: Option<Grip>,
    angle: f64,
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

// Keep the angle/square intact even if just one edge hits the canvas.
pub(super) fn target(doc: &Document, a: Point, p: Point, shift: bool, line: bool) -> Point {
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
            angle: 0.,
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

    fn pivot(self) -> Vec2 {
        Vec2::pixel(self.from).add(Vec2::pixel(self.to)).scale(0.5)
    }

    fn line_phase(self) -> f64 {
        if self.kind == Shape::Line {
            Vec2::pixel(self.to).sub(Vec2::pixel(self.from)).phase()
        } else {
            0.
        }
    }

    pub(super) fn angle_degrees(&self) -> f64 {
        wrap(self.line_phase() + self.angle).to_degrees()
    }

    fn screen_point(self, p: Point, z: f64) -> Vec2 {
        let pivot = self.pivot();
        pivot
            .add(Vec2::pixel(p).sub(pivot).rotate(self.angle))
            .scale(z)
    }

    fn rotation_control(
        self,
        doc: &Document,
        z: f64,
        fixed_side: Option<usize>,
    ) -> (usize, Vec2, Vec2) {
        const STEM: f64 = 23.;
        const RADIUS: f64 = 9.;
        let c = self.pivot().scale(z);
        let source = rect(self.from, self.to);
        let half = Vec2(f64::from(source.w), f64::from(source.h)).scale(z * 0.5);
        let margin = PAD - RADIUS;
        let clamp = |p: Vec2| {
            Vec2(
                p.0.clamp(-margin, f64::from(doc.width) * z + margin),
                p.1.clamp(-margin, f64::from(doc.height) * z + margin),
            )
        };
        let gizmo = |i: usize| {
            let (edge, outer) = if self.kind == Shape::Line {
                // Pick the upwards-facing normal for the initial line whether
                // the user drew it from the left or the right.
                let a = self.line_phase();
                let a = if a.cos() < 0. { a + PI } else { a };
                (Vec2::default(), Vec2(0., -STEM).rotate(a + i as f64 * PI))
            } else {
                let edge = [
                    Vec2(0., -half.1),
                    Vec2(0., half.1),
                    Vec2(-half.0, 0.),
                    Vec2(half.0, 0.),
                ][i];
                (edge, edge.add(edge.scale(STEM / edge.len())))
            };
            let a = c.add(edge.rotate(self.angle));
            let b = c.add(outer.rotate(self.angle));
            (i, a, clamp(b), b)
        };
        // At an image boundary, place the handle at another side rather than
        // hide it. Once grabbed, keep that side until button release.
        let (i, a, b, _) = if let Some(i) = fixed_side {
            gizmo(i)
        } else {
            let count = if self.kind == Shape::Line { 2 } else { 4 };
            (0..count)
                .map(gizmo)
                .min_by(|a, b| a.2.sub(a.3).len().total_cmp(&b.2.sub(b.3).len()))
                .unwrap()
        };
        (i, a, b)
    }

    fn fits(doc: &Document, r: Rect) -> bool {
        r.x >= 0
            && r.y >= 0
            && r.x + r.w as i32 <= doc.width as i32
            && r.y + r.h as i32 <= doc.height as i32
    }

    fn resize_rotated(
        &mut self,
        doc: &Document,
        source: Rect,
        handle: Handle,
        drag: Vec2,
        shift: bool,
    ) {
        let local = drag.rotate(-self.angle);
        let delta = (local.0.round() as i32, local.1.round() as i32);
        if delta == (0, 0) {
            self.from = (source.x, source.y);
            self.to = (
                source.x + source.w as i32 - 1,
                source.y + source.h as i32 - 1,
            );
            return;
        }
        let r = selection_geometry::drag_extent(source, handle, (0, 0), delta, shift);
        let mid = |r: Rect| {
            Vec2(
                f64::from(r.x) + f64::from(r.w) / 2.,
                f64::from(r.y) + f64::from(r.h) / 2.,
            )
        };
        let before = mid(source);
        let after = mid(r);
        // Resize in shape axes, then map its centre back to world coordinates.
        // This leaves the opposite edge fixed even after a diagonal resize.
        let world = before.add(after.sub(before).rotate(self.angle));
        let world = Vec2(
            world.0.clamp(0.5, f64::from(doc.width) - 0.5),
            world.1.clamp(0.5, f64::from(doc.height) - 0.5),
        );
        let corner = world.sub(Vec2(f64::from(r.w), f64::from(r.h)).scale(0.5));
        self.from = (corner.0.round() as i32, corner.1.round() as i32);
        self.to = (self.from.0 + r.w as i32 - 1, self.from.1 + r.h as i32 - 1);
    }

    fn hit(&self, doc: &Document, p: Point, screen: Vec2, z: f64, size: u32) -> Option<Grip> {
        let moving = Grip::Move {
            start: p,
            from: self.from,
            to: self.to,
        };
        let (side, _, knob) = self.rotation_control(doc, z, None);
        let pivot = self.pivot();
        if screen.sub(knob).len() <= 9. {
            return Some(Grip::Rotate {
                pivot,
                angle: self.angle,
                phase: screen.sub(pivot.scale(z)).phase(),
                side,
            });
        }
        let stroke = f64::from(size) * z / 2.;
        if self.kind == Shape::Line {
            let from = self.screen_point(self.from, z);
            let to = self.screen_point(self.to, z);
            let axes = to.sub(from);
            let len = axes.0 * axes.0 + axes.1 * axes.1;
            let at = screen.sub(from);
            let t = if len == 0. {
                1.
            } else {
                ((at.0 * axes.0 + at.1 * axes.1) / len).clamp(0., 1.)
            };
            let distance = at.sub(axes.scale(t)).len();
            let a = at.len();
            let b = screen.sub(to).len();
            // Leave a move target between the nodes even on a short line.
            if a.min(b) <= 7. && !((0.3..=0.7).contains(&t) && distance <= 3.) {
                let first = a < b;
                let as_pixel = |v: Vec2| v.scale(1. / z).nearest_pixel();
                let endpoints = [as_pixel(from), as_pixel(to)];
                let node = endpoints[usize::from(!first)];
                return Some(Grip::Endpoint {
                    first,
                    start: p,
                    offset: (node.0 - p.0, node.1 - p.1),
                    original: (self.from, self.to, self.angle),
                    endpoints,
                });
            }
            return (distance <= stroke.max(5.)).then_some(moving);
        }
        let source = rect(self.from, self.to);
        let centre = pivot.scale(z);
        let delta = screen.sub(centre).rotate(-self.angle);
        let w = f64::from(source.w) * z;
        let h = f64::from(source.h) * z;
        let dx = delta.0.abs();
        let dy = delta.1.abs();
        if dx <= (w / 4.).min(3.) && dy <= (h / 4.).min(3.) {
            return Some(moving);
        }
        let local = centre.add(delta);
        if let Some(handle) = selection_geometry::hit(source, z, local.0, local.1) {
            return Some(Grip::Resize {
                start: p,
                pointer: screen.scale(1. / z),
                source,
                handle,
            });
        }
        (dx <= w / 2. + stroke && dy <= h / 2. + stroke).then_some(moving)
    }

    fn translate(&mut self, doc: &Document, from: Point, to: Point, dx: i32, dy: i32) {
        let extent = rect(from, to);
        let mut drag = (dx, dy);
        if self.angle == 0. && Self::fits(doc, extent) {
            drag.0 = drag
                .0
                .clamp(-extent.x, doc.width as i32 - extent.x - extent.w as i32);
            drag.1 = drag
                .1
                .clamp(-extent.y, doc.height as i32 - extent.y - extent.h as i32);
        } else {
            // Cropping a large rotated shape is allowed. Keep its centre
            // reachable, including after rotating back to an even angle.
            let (x, y) = ((from.0 + to.0).div_euclid(2), (from.1 + to.1).div_euclid(2));
            drag.0 = drag.0.clamp(-x, doc.width as i32 - 1 - x);
            drag.1 = drag.1.clamp(-y, doc.height as i32 - 1 - y);
        }
        self.from = (from.0 + drag.0, from.1 + drag.1);
        self.to = (to.0 + drag.0, to.1 + drag.1);
    }

    fn update_at(&mut self, doc: &Document, p: Point, cursor: Vec2, deadzone: f64, shift: bool) {
        match self.grip {
            Some(Grip::Create) => {
                self.to = target(doc, self.from, p, shift, self.kind == Shape::Line)
            }
            Some(Grip::Endpoint {
                first,
                start,
                offset,
                original,
                endpoints,
            }) => {
                if p == start {
                    (self.from, self.to, self.angle) = original;
                } else {
                    [self.from, self.to] = endpoints;
                    self.angle = 0.;
                    let position = (p.0 + offset.0, p.1 + offset.1);
                    let (node, anchor) = if first {
                        (&mut self.from, self.to)
                    } else {
                        (&mut self.to, self.from)
                    };
                    *node = if inside(doc, anchor) {
                        target(doc, anchor, position, shift, true)
                    } else {
                        let position = clip_point(doc, position);
                        if shift {
                            constrain(anchor, position, true)
                        } else {
                            position
                        }
                    };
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
                pointer,
                source,
                handle,
            }) => {
                if self.angle == 0. && Self::fits(doc, source) {
                    let r = bounded_resize(doc, source, handle, start, p, shift);
                    self.from = (r.x, r.y);
                    self.to = (r.x + r.w as i32 - 1, r.y + r.h as i32 - 1);
                } else {
                    self.resize_rotated(doc, source, handle, cursor.sub(pointer), shift);
                }
            }
            Some(Grip::Rotate {
                pivot,
                angle,
                phase,
                ..
            }) => {
                let radius = cursor.sub(pivot);
                if radius.len() >= deadzone {
                    let a = angle + radius.phase() - phase;
                    let bearing = self.line_phase();
                    self.angle = wrap(if shift {
                        snap(a + bearing, PI / 12.) - bearing
                    } else {
                        a
                    });
                }
            }
            None => (),
        }
    }

    #[cfg(test)]
    fn update(&mut self, doc: &Document, p: Point, shift: bool) {
        self.update_at(doc, p, Vec2::pixel(p), 4., shift);
    }

    fn commit(self, doc: &mut Document, style: Style) -> bool {
        style.has_ink()
            && doc.edit_if_changed(|doc| {
                doc.shape_rotated(
                    self.kind,
                    self.from,
                    self.to,
                    style.size,
                    style.outline,
                    style.fill,
                    self.angle,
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
    draft.hit(
        &s.doc,
        doc_point(s, x, y),
        Vec2(x - PAD, y - PAD),
        s.zoom,
        width,
    )
}

pub(super) fn cursor(s: &State, x: f64, y: f64, size: u32) -> Option<&'static str> {
    let draft = s.shape_draft.as_ref()?;
    Some(match draft.grip.or_else(|| hit(s, draft, x, y, size)) {
        Some(Grip::Move { .. }) => "move",
        Some(Grip::Endpoint { .. } | Grip::Rotate { .. }) if draft.grip.is_some() => "grabbing",
        Some(Grip::Endpoint { .. } | Grip::Rotate { .. }) => "grab",
        Some(Grip::Resize {
            handle: Handle(a, b),
            ..
        }) => {
            let direction = Vec2(f64::from(a), f64::from(b)).rotate(draft.angle).phase();
            match ((direction / (PI / 4.)).round() as i32).rem_euclid(4) {
                0 => "ew-resize",
                1 => "nwse-resize",
                2 => "ns-resize",
                _ => "nesw-resize",
            }
        }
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

    pub(super) fn set_shape_angle(self: &Rc<Self>, degrees: f64) -> bool {
        self.change_shape_angle(degrees, true)
    }

    pub(super) fn rotate_shape(self: &Rc<Self>, degrees: f64) -> bool {
        self.change_shape_angle(degrees, false)
    }

    fn change_shape_angle(self: &Rc<Self>, degrees: f64, absolute: bool) -> bool {
        let mut s = self.state.borrow_mut();
        let Some(d) = s.shape_draft.as_mut() else {
            return false;
        };
        if d.grip.is_none() && degrees.is_finite() {
            let angle = degrees.rem_euclid(360.).to_radians();
            d.angle = wrap(if absolute {
                angle - d.line_phase()
            } else {
                angle + d.angle
            });
        }
        drop(s);
        self.refresh();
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
        let z = s.zoom;
        let State {
            shape_draft, doc, ..
        } = &mut *s;
        let Some(draft) = shape_draft else {
            return false;
        };
        let rotating = matches!(draft.grip, Some(Grip::Rotate { .. }));
        draft.update_at(
            doc,
            p,
            Vec2(x - PAD, y - PAD).scale(1. / z),
            4. / z,
            mods.contains(gdk::ModifierType::SHIFT_MASK),
        );
        drop(s);
        self.ui().canvas.queue_draw();
        if rotating {
            self.status();
        }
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
pub(super) fn tiles(
    c: &cairo::Context,
    doc: &Document,
    z: f64,
) -> impl Iterator<Item = Rect> + use<> {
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
            let Some((r, pixels)) = doc.shape_preview_rotated(
                draft.kind,
                draft.from,
                draft.to,
                style.size,
                style.outline,
                style.fill,
                draft.angle,
                clip,
            ) else {
                continue;
            };
            if let Some(tile) = surface(r.w, r.h, &pixels) {
                paint_tile(c, &tile, r, z, dark);
            }
        }
    }
    let _ = c.restore();
}

pub(super) fn draw_handles(c: &cairo::Context, s: &State) {
    let Some(draft) = s
        .shape_draft
        .as_ref()
        .filter(|d| d.grip != Some(Grip::Create))
    else {
        return;
    };
    let z = s.zoom;
    let _ = c.save();
    let blue = [35, 88, 157, 255];
    if draft.kind == Shape::Line {
        let (from, to) = (
            draft.screen_point(draft.from, z),
            draft.screen_point(draft.to, z),
        );
        for Vec2(x, y) in [from, to] {
            c.rectangle(x - 3.5, y - 3.5, 7., 7.);
            color(c, WHITE);
            let _ = c.fill_preserve();
            color(c, blue);
            c.set_line_width(1.5);
            let _ = c.stroke();
        }
    } else {
        let centre = draft.pivot().scale(z);
        let _ = c.save();
        c.translate(centre.0, centre.1);
        c.rotate(draft.angle);
        c.translate(-centre.0, -centre.1);
        let r = rect(draft.from, draft.to);
        dash_rect(c, r, z);
        selection_geometry::handles(c, r, z);
        let _ = c.restore();
    }

    let drag_side = match draft.grip {
        Some(Grip::Rotate { side, .. }) => Some(side),
        _ => None,
    };
    let active = drag_side.is_some();
    let (_, Vec2(bx, by), Vec2(x, y)) = draft.rotation_control(&s.doc, z, drag_side);
    c.move_to(bx, by);
    c.line_to(x, y);
    dashed(c);
    // A circular arrow distinguishes rotation from the square resize grips.
    c.arc(x, y, 7.5, 0., TAU);
    color(c, if active { blue } else { WHITE });
    let _ = c.fill_preserve();
    color(c, if active { WHITE } else { blue });
    c.set_line_width(1.5);
    let _ = c.stroke();
    c.set_line_width(1.2);
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_join(cairo::LineJoin::Round);
    c.arc(x, y, 3.8, 0.2, 5.6);
    let _ = c.stroke();
    let arrow = Vec2(3.8, 0.).rotate(5.6).add(Vec2(x, y));
    c.move_to(arrow.0 - 2.5, arrow.1 - 0.7);
    c.line_to(arrow.0, arrow.1);
    c.line_to(arrow.0 - 0.2, arrow.1 - 2.4);
    let _ = c.stroke();

    if active || draft.angle != 0. {
        let a = draft.angle_degrees();
        let label = format!("{a:.1}°");
        c.set_font_size(11.);
        if let Ok(t) = c.text_extents(&label) {
            let width = t.x_advance() + 10.;
            let right = f64::from(s.doc.width) * z + PAD - 2.;
            let left = if x + 12. + width < right {
                x + 12.
            } else {
                (x - 12. - width).max(2. - PAD)
            };
            c.rectangle(left, y - 9., width, 18.);
            color(c, WHITE);
            let _ = c.fill_preserve();
            color(c, blue);
            c.set_line_width(1.);
            let _ = c.stroke();
            c.move_to(left + 5., y + 4.);
            let _ = c.show_text(&label);
        }
    }
    let _ = c.restore();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::FRAC_PI_2;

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
        d.grip = d.hit(&s.doc, (40, 30), Vec2(40., 30.), 1., 1);
        d.update(&s.doc, (70, 40), false);
        assert_eq!((d.from, d.to), ((89, 49), (50, 30)));
        d.grip = d.hit(&s.doc, (90, 40), Vec2(90., 40.), 1., 1);
        d.update(&s.doc, (300, 200), true);
        assert_eq!((d.from, d.to), ((50, 22), (119, 56)));
        assert!(d.hit(&s.doc, (18, 30), Vec2(18., 30.), 1., 1).is_none());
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
        d.grip = d.hit(&doc, (87, 17), Vec2(87., 17.), 1., 5);
        assert!(matches!(d.grip, Some(Grip::Endpoint { first: true, .. })));
        d.update(&doc, (87, 17), false);
        assert_eq!(d.from, (85, 15));
        d.update(&doc, (125, 94), true);
        assert_eq!((d.from, d.to), ((123, 85), (15, 85)));
        assert!(d.hit(&doc, (69, 97), Vec2(69., 97.), 1., 5).is_none());
        d.grip = d.hit(&doc, (69, 97), Vec2(69., 97.), 1., 32);
        d.update(&doc, (72, 0), true);
        assert_eq!((d.from, d.to), ((123, 0), (15, 0)));
        d.update(&doc, (200, 110), false);
        assert_eq!((d.from, d.to), ((129, 98), (21, 98)));
        d.translate(&doc, d.from, d.to, -10, -1);
        assert_eq!((d.from, d.to), ((119, 97), (11, 97)));
        assert!(d.hit(&doc, (12, 90), Vec2(12., 90.), 1., 1).is_none());
    }

    #[test]
    fn clockwise_mouse_rotation_snaps_and_keeps_centre() {
        let doc = Document::new(220, 180);
        let before = ((20, 40), (120, 80));
        let mut d = ShapeDraft::new(Shape::ArrowUp, before.0, false);
        d.update(&doc, before.1, false);
        d.grip = None;
        let pivot = d.pivot();
        for zoom in [0.125, 1., 1.25, 16.] {
            d.angle = 0.;
            let (_, _, knob) = d.rotation_control(&doc, zoom, None);
            let start = knob.scale(1. / zoom);
            d.grip = d.hit(&doc, start.nearest_pixel(), knob, zoom, 5);
            assert!(matches!(d.grip, Some(Grip::Rotate { .. })));
            d.update_at(&doc, start.nearest_pixel(), start, 4. / zoom, false);
            assert_eq!(d.angle, 0.);
            let rotated = pivot.add(start.sub(pivot).rotate(41_f64.to_radians()));
            d.update_at(&doc, rotated.nearest_pixel(), rotated, 4. / zoom, true);
            assert!((d.angle_degrees() - 45.).abs() < 1e-8);
            d.update_at(&doc, rotated.nearest_pixel(), rotated, 4. / zoom, false);
            assert!((d.angle_degrees() - 41.).abs() < 1e-8);
            d.update_at(&doc, pivot.nearest_pixel(), pivot, 4. / zoom, false);
            assert!((d.angle_degrees() - 41.).abs() < 1e-8);
            assert_eq!(d.pivot(), pivot);
            assert_eq!((d.from, d.to), before);
            assert!(!doc.can_undo());
            d.grip = None;
        }
    }

    #[test]
    fn rotated_resize_keeps_opposite_edge_and_screen_cursor_matches() {
        let mut s = state(Document::new(220, 180));
        let mut d = ShapeDraft::new(Shape::Rectangle, (20, 40), false);
        d.update(&s.doc, (120, 80), false);
        d.angle = FRAC_PI_2;
        d.grip = None;
        let r = rect(d.from, d.to);
        let pivot = d.pivot();
        let pos = pivot.add(Vec2(f64::from(r.w) / 2., 0.).rotate(d.angle));
        s.shape_draft = Some(d);
        assert_eq!(cursor(&s, pos.0 + PAD, pos.1 + PAD, 1), Some("ns-resize"));
        d.grip = d.hit(&s.doc, pos.nearest_pixel(), pos, 1., 1);
        assert!(matches!(
            d.grip,
            Some(Grip::Resize {
                handle: Handle(1, 0),
                ..
            })
        ));
        let dest = pos.add(Vec2(0., 20.));
        d.update_at(&s.doc, dest.nearest_pixel(), dest, 4., false);
        assert_eq!((d.from, d.to), ((10, 50), (130, 90)));
        let old_edge = pivot.add(Vec2(-f64::from(r.w) / 2., 0.).rotate(d.angle));
        let new_edge = d
            .pivot()
            .add(Vec2(-f64::from(r.w + 20) / 2., 0.).rotate(d.angle));
        assert!(new_edge.sub(old_edge).len() < 1e-8);
        d.update_at(&s.doc, dest.nearest_pixel(), dest, 4., true);
        let changed = rect(d.from, d.to);
        assert!(changed.w > r.w && changed.h > r.h);
        assert!((changed.w * r.h).abs_diff(changed.h * r.w) <= r.w.max(r.h));
        let from = d.from;
        let to = d.to;
        d.translate(&s.doc, from, to, 3, 7);
        assert_eq!(d.from, (from.0 + 3, from.1 + 7));
        assert_eq!(d.to, (to.0 + 3, to.1 + 7));
        assert_eq!(d.angle, FRAC_PI_2);
    }

    #[test]
    fn rotated_line_endpoints_remain_editable_without_click_jump() {
        let doc = Document::new(180, 160);
        let mut d = ShapeDraft::new(Shape::Line, (40, 80), false);
        d.update(&doc, (120, 80), false);
        d.angle = FRAC_PI_2;
        d.grip = None;
        let world_end = d.screen_point(d.to, 1.);
        assert!((world_end.sub(Vec2::pixel((80, 120)))).len() < 1e-8);
        d.grip = d.hit(&doc, world_end.nearest_pixel(), world_end, 1., 5);
        assert!(matches!(d.grip, Some(Grip::Endpoint { first: false, .. })));
        d.update_at(&doc, (80, 120), world_end, 4., false);
        assert_eq!(d.angle, FRAC_PI_2);
        let end = world_end.add(Vec2(10., 10.));
        d.update_at(&doc, end.nearest_pixel(), end, 4., false);
        assert_eq!((d.from, d.to, d.angle), ((80, 40), (90, 130), 0.));
        d.update_at(&doc, (80, 120), world_end, 4., false);
        assert_eq!((d.from, d.to, d.angle), ((40, 80), (120, 80), FRAC_PI_2));
    }

    #[test]
    fn rotated_shape_has_live_style_and_one_commit_or_cancellation() {
        let mut s = state(Document::new(130, 100));
        let mut d = ShapeDraft::new(Shape::RightTriangle, (20, 25), false);
        d.update(&s.doc, (110, 65), false);
        d.angle = FRAC_PI_2;
        d.grip = None;
        s.primary = [0, 5, 255, 255];
        s.secondary = [255, 50, 5, 255];
        s.shape_fill = true;
        let style = d.style(&s, 5, 0.65);
        let direct = d.style(&s, 10, 1.);
        assert_eq!(style.outline, [0, 5, 255, 166].into());
        assert_eq!(direct.size, 10);
        let base = s.doc.flatten();
        s.shape_draft = Some(d);
        s.shape_draft = None;
        assert_eq!(s.doc.flatten(), base);
        assert!(!s.doc.can_undo());
        assert!(d.commit(&mut s.doc, style));
        let rotated = s.doc.flatten();
        assert_ne!(rotated, base);
        assert!(s.doc.undo());
        assert_eq!(s.doc.flatten(), base);
        assert!(!s.doc.can_undo());
        assert!(s.doc.redo());
        assert_eq!(s.doc.flatten(), rotated);
    }

    // Exercise the actual Cairo tile path, not just the engine's RGBA helper.
    fn canvas(s: &State, scale: f64, offset: (f64, f64)) -> Vec<u8> {
        let z = s.zoom;
        let (w, h) = (f64::from(s.doc.width) * z, f64::from(s.doc.height) * z);
        let (width, height) = if offset == (0., 0.) {
            ((w * scale) as i32, (h * scale) as i32)
        } else {
            (
                ((w * scale) as i32 + 80).min(1400),
                ((h * scale) as i32 + 80).min(240),
            )
        };
        let mut image = cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).unwrap();
        image.set_device_scale(scale, scale);
        {
            let c = cairo::Context::new(&image).unwrap();
            c.translate(offset.0, offset.1);
            clip_canvas(&c, w, h);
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
        let normal = [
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
        ];
        let shifted = [
            (0.33, 2., (20., 20.)),
            (1.25, 1.5, (-46., -7.)),
            (1.5, 1.25, (-910., -13.)),
            (16., 1.25, (20.375, 20.125)),
        ];
        for (z, scale, offset) in normal
            .into_iter()
            .map(|(z, s)| (z, s, (0., 0.)))
            .chain(shifted)
        {
            s.zoom = z;
            d.angle = if matches!(z, 1.25 | 1.5) { -0.31 } else { 0. };
            s.shape_draft = Some(d);
            let preview = canvas(&s, scale, offset);
            s.shape_draft = None;
            assert!(d.commit(&mut s.doc, style));
            let committed = canvas(&s, scale, offset);
            let different = preview.iter().zip(&committed).position(|(a, b)| a != b);
            assert_eq!(
                different, None,
                "zoom {z} × {scale}, offset {offset:?}: first differing byte"
            );
            assert!(s.doc.undo());
        }
    }
}
