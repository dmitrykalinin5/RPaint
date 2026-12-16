//! A polygon has two non-destructive phases: collect its corners, then
//! reposition them. Only confirmed points are rendered as ink: a dashed
//! rubber band must never become an extra corner on Save, Enter or Close.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grip {
    Vertex { index: usize, offset: Point },
    Body { start: Point, moved: Point },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Collect { guide: Option<Point> },
    Edit(Option<Grip>),
}

pub(super) struct PolygonDraft {
    points: Vec<Point>,
    // Shift can snap the corner far away from the actual double-click.
    last_click: Point,
    phase: Phase,
}

fn center(p: Point, z: f64) -> (f64, f64) {
    ((f64::from(p.0) + 0.5) * z, (f64::from(p.1) + 0.5) * z)
}

fn colors(s: &State, opacity: f64) -> (Option<Color>, Option<Color>) {
    let (a, b) = s.active_colors(false, opacity);
    (
        (s.outline && a[3] != 0).then_some(a),
        (s.shape_fill && b[3] != 0).then_some(b),
    )
}

// Clip the displacement, not the individual vertices. Returning the actual
// displacement lets a drag reverse direction at an edge without losing its pivot.
fn translate(points: &mut [Point], doc: &Document, (mut dx, mut dy): Point) -> Point {
    for &(x, y) in points.iter() {
        dx = dx.clamp(-x, doc.width as i32 - 1 - x);
        dy = dy.clamp(-y, doc.height as i32 - 1 - y);
    }
    for p in points {
        p.0 += dx;
        p.1 += dy;
    }
    (dx, dy)
}

impl PolygonDraft {
    fn new(p: Point) -> Self {
        Self {
            points: vec![p],
            last_click: p,
            phase: Phase::Collect { guide: None },
        }
    }

    pub(super) fn editing(&self) -> bool {
        matches!(self.phase, Phase::Edit(_))
    }

    fn last(&self) -> Point {
        *self.points.last().expect("a draft starts with one corner")
    }

    // Repeating the final corner (double-click), or touching the first
    // handle, closes the shape without duplicating either endpoint.
    fn closes(&self, p: Point, z: f64) -> bool {
        let near =
            |q: Point, radius: f64| f64::from(p.0 - q.0).hypot(f64::from(p.1 - q.1)) * z <= radius;
        self.points.len() >= 2
            && (near(self.last_click, 2.5)
                || p == self.last()
                || p == self.points[0]
                || self.points.len() >= 3 && near(self.points[0], 6.))
    }

    fn collect(&mut self, doc: &Document, p: Point, secondary: bool, shift: bool, z: f64) {
        if secondary || self.closes(p, z) {
            self.phase = Phase::Edit(None);
            return;
        }
        // The start handle can protrude past an edge. Test it before
        // rejecting clicks on the padding, but never add a corner there.
        if !inside(doc, p) {
            return;
        }
        let q = shape_tool::target(doc, self.last(), p, shift, true);
        if q != self.last() {
            if q == self.points[0] || self.points.len() >= 16_384 {
                self.phase = Phase::Edit(None);
            } else {
                self.points.push(q);
                self.last_click = p;
                self.phase = Phase::Collect { guide: None };
            }
        }
    }

    fn hit(&self, p: Point, (x, y): (f64, f64), z: f64, width: u32) -> Option<Grip> {
        let radius = (f64::from(width) * z / 2.).max(5.);
        let mut vertex = None;
        let mut best = 7.;
        let mut edge = false;
        let mut a = center(self.last(), z);
        for (index, &q) in self.points.iter().enumerate() {
            let b = center(q, z);
            let d = (x - b.0).hypot(y - b.1);
            if d <= best {
                best = d;
                vertex = Some(Grip::Vertex {
                    index,
                    offset: (q.0 - p.0, q.1 - p.1),
                });
            }
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = dx * dx + dy * dy;
            if len > 0. {
                let t = (((x - a.0) * dx + (y - a.1) * dy) / len).clamp(0., 1.);
                edge |= (x - a.0 - t * dx).hypot(y - a.1 - t * dy) <= radius;
            }
            a = b;
        }
        vertex.or_else(|| {
            (edge || edit::polygon_contains(&self.points, p)).then_some(Grip::Body {
                start: p,
                moved: (0, 0),
            })
        })
    }

    fn update(&mut self, doc: &Document, p: Point, shift: bool, z: f64) -> bool {
        match self.phase {
            Phase::Collect { guide } => {
                let next = if !inside(doc, p) || self.closes(p, z) {
                    None
                } else {
                    let q = shape_tool::target(doc, self.last(), p, shift, true);
                    (q != self.last()).then_some(q)
                };
                self.phase = Phase::Collect { guide: next };
                next != guide
            }
            Phase::Edit(Some(Grip::Vertex { index, offset })) => {
                let anchor = if index == 0 {
                    self.last()
                } else {
                    self.points[index - 1]
                };
                let q =
                    shape_tool::target(doc, anchor, (p.0 + offset.0, p.1 + offset.1), shift, true);
                let changed = self.points[index] != q;
                self.points[index] = q;
                changed
            }
            Phase::Edit(Some(Grip::Body { start, moved })) => {
                let (mut dx, mut dy) = (p.0 - start.0, p.1 - start.1);
                if shift {
                    if dx.abs() >= dy.abs() {
                        dy = 0;
                    } else {
                        dx = 0;
                    }
                }
                let delta = translate(&mut self.points, doc, (dx - moved.0, dy - moved.1));
                self.phase = Phase::Edit(Some(Grip::Body {
                    start,
                    moved: (moved.0 + delta.0, moved.1 + delta.1),
                }));
                delta != (0, 0)
            }
            Phase::Edit(None) => false,
        }
    }

    fn commit(
        &self,
        doc: &mut Document,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
    ) -> bool {
        self.points.len() >= 2
            && (outline.is_some() || fill.is_some())
            && doc.edit_if_changed(|doc| doc.polygon(&self.points, size, outline, fill))
    }
}

fn hit(s: &State, draft: &PolygonDraft, x: f64, y: f64, size: u32) -> Option<Grip> {
    let width = if s.outline || draft.points.len() == 2 {
        size
    } else {
        0
    };
    draft.hit(doc_point(s, x, y), (x - PAD, y - PAD), s.zoom, width)
}

pub(super) fn cursor(s: &State, x: f64, y: f64, size: u32) -> Option<&'static str> {
    let draft = s.polygon_draft.as_ref()?;
    Some(match draft.phase {
        Phase::Collect { .. } if draft.closes(doc_point(s, x, y), s.zoom) => "pointer",
        Phase::Collect { .. } => "crosshair",
        Phase::Edit(grip) => match grip.or_else(|| hit(s, draft, x, y, size)) {
            Some(Grip::Vertex { .. }) if grip.is_some() => "grabbing",
            Some(Grip::Vertex { .. }) => "grab",
            Some(Grip::Body { .. }) => "move",
            None => "crosshair",
        },
    })
}

impl Editor {
    pub(super) fn polygon_press(
        self: &Rc<Self>,
        x: f64,
        y: f64,
        secondary: bool,
        mods: gdk::ModifierType,
    ) -> bool {
        let mut s = self.state.borrow_mut();
        if s.tool != "polygon" || s.drag.is_some() {
            return false;
        }
        let p = doc_point(&s, x, y);
        if let Some(mut draft) = s.polygon_draft.take() {
            if draft.editing() {
                let grip = hit(&s, &draft, x, y, self.ui().size.value() as u32);
                if secondary || grip.is_none() {
                    s.polygon_draft = Some(draft);
                    drop(s);
                    return self.commit_polygon();
                }
                draft.phase = Phase::Edit(grip);
            } else if secondary && draft.points.len() == 1 {
                drop(s);
                self.refresh();
                return true;
            } else {
                draft.collect(
                    &s.doc,
                    p,
                    secondary,
                    mods.contains(gdk::ModifierType::SHIFT_MASK),
                    s.zoom,
                );
            }
            s.polygon_draft = Some(draft);
        } else {
            if secondary || !inside(&s.doc, p) || resize_handle(&s, x, y).is_some() {
                return false;
            }
            s.selection = None;
            s.polygon_draft = Some(PolygonDraft::new(p));
        }
        drop(s);
        self.refresh();
        true
    }

    pub(super) fn polygon_move(&self, x: f64, y: f64, mods: gdk::ModifierType) -> bool {
        let mut s = self.state.borrow_mut();
        let p = doc_point(&s, x, y);
        let State {
            polygon_draft,
            doc,
            zoom,
            ..
        } = &mut *s;
        let Some(draft) = polygon_draft else {
            return false;
        };
        let changed = draft.update(doc, p, mods.contains(gdk::ModifierType::SHIFT_MASK), *zoom);
        drop(s);
        if changed {
            self.ui().canvas.queue_draw();
        }
        true
    }

    pub(super) fn polygon_release(
        self: &Rc<Self>,
        x: f64,
        y: f64,
        mods: gdk::ModifierType,
    ) -> bool {
        if !self.polygon_move(x, y, mods) {
            return false;
        }
        let mut s = self.state.borrow_mut();
        if let Some(draft) = s.polygon_draft.as_mut().filter(|d| d.editing()) {
            draft.phase = Phase::Edit(None);
        }
        let pointer = cursor(&s, x, y, self.ui().size.value() as u32);
        drop(s);
        self.ui().canvas.set_cursor_from_name(pointer);
        self.ui().canvas.queue_draw();
        true
    }

    pub(super) fn nudge_polygon(self: &Rc<Self>, dx: i32, dy: i32) -> bool {
        let mut s = self.state.borrow_mut();
        let State {
            polygon_draft, doc, ..
        } = &mut *s;
        let Some(draft) = polygon_draft
            .as_mut()
            .filter(|d| d.phase == Phase::Edit(None))
        else {
            return false;
        };
        translate(&mut draft.points, doc, (dx, dy));
        drop(s);
        self.ui().canvas.queue_draw();
        true
    }

    pub(super) fn commit_polygon(self: &Rc<Self>) -> bool {
        let mut s = self.state.borrow_mut();
        let Some(draft) = s.polygon_draft.take() else {
            return false;
        };
        let (outline, fill) = colors(&s, self.ui().opacity.value() / 100.);
        if draft.commit(&mut s.doc, self.ui().size.value() as u32, outline, fill) {
            s.changed();
        }
        drop(s);
        self.ui().canvas.set_cursor_from_name(Some("crosshair"));
        self.refresh();
        true
    }

    pub(super) fn cancel_polygon(self: &Rc<Self>) -> bool {
        if self.state.borrow_mut().polygon_draft.take().is_none() {
            return false;
        }
        self.ui().canvas.set_cursor_from_name(Some("crosshair"));
        self.refresh();
        true
    }
}

pub(super) fn draw(c: &cairo::Context, s: &State, dark: bool, size: u32, opacity: f64) {
    let Some(draft) = s.polygon_draft.as_ref() else {
        return;
    };
    let (outline, fill) = colors(s, opacity);
    let z = s.zoom;
    let _ = c.save();
    if draft.points.len() >= 2 {
        if s.doc.layers[s.doc.active].visible && (outline.is_some() || fill.is_some()) {
            for clip in shape_tool::tiles(c, &s.doc, z) {
                let Some((r, pixels)) =
                    s.doc
                        .polygon_preview(&draft.points, size, outline, fill, clip)
                else {
                    continue;
                };
                if let Some(tile) = surface(r.w, r.h, &pixels) {
                    shape_tool::paint_tile(c, &tile, r, z, dark);
                }
            }
        } else {
            dash_path(c, &draft.points, z, 0, 0, true);
        }
    }
    if let Phase::Collect { guide: Some(q) } = draft.phase
        && s.cursor.is_some()
    {
        let (x, y) = center(draft.last(), z);
        c.move_to(x, y);
        let (x, y) = center(q, z);
        c.line_to(x, y);
        dashed(c);
    }
    let _ = c.restore();
}

// Draw grips after restoring the viewport clip so edge vertices remain usable.
pub(super) fn draw_handles(c: &cairo::Context, s: &State) {
    let Some(draft) = s.polygon_draft.as_ref() else {
        return;
    };
    let z = s.zoom;
    let _ = c.save();
    c.set_line_width(1.5);
    for (i, &p) in draft.points.iter().enumerate() {
        let (x, y) = center(p, z);
        let accent = [35, 88, 157, 255];
        let first = i == 0 && !draft.editing();
        c.rectangle(x - 3.5, y - 3.5, 7., 7.);
        color(c, if first { accent } else { WHITE });
        let _ = c.fill_preserve();
        color(c, if first { WHITE } else { accent });
        let _ = c.stroke();
    }
    let _ = c.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle(doc: &Document) -> PolygonDraft {
        let mut d = PolygonDraft::new((10, 10));
        d.collect(doc, (90, 10), false, false, 1.);
        d.collect(doc, (50, 90), false, false, 1.);
        d
    }

    #[test]
    fn closing_a_polygon_never_adds_a_corner_or_writes_pixels() {
        let doc = Document::new(120, 110);
        for (p, right) in [((10, 10), false), ((51, 90), false), ((20, 70), true)] {
            let mut d = triangle(&doc);
            assert!(!d.editing());
            d.collect(&doc, p, right, false, 1.);
            assert!(d.editing());
            assert_eq!(d.points, [(10, 10), (90, 10), (50, 90)]);
            assert!(!d.update(&doc, (30, 30), false, 1.));
            // Dropping either phase (Esc/Undo) must have nothing to revert.
            drop(d);
            assert_eq!(doc.pixel(50, 10), WHITE);
            assert!(!doc.can_undo());
        }
    }

    #[test]
    fn padding_cannot_add_a_corner_but_the_outer_half_of_the_first_handle_closes() {
        let doc = Document::new(120, 110);
        let mut d = PolygonDraft::new((0, 0));
        d.collect(&doc, (90, 10), false, false, 1.);
        d.collect(&doc, (45, 80), false, false, 1.);
        d.collect(&doc, (-12, 35), false, false, 1.);
        assert!(!d.editing());
        d.collect(&doc, (-2, -2), false, false, 1.);
        assert!(d.editing());
        assert_eq!(d.points, [(0, 0), (90, 10), (45, 80)]);
    }

    #[test]
    fn enter_during_collection_ignores_hover_and_preserves_noop_redo() {
        let mut doc = Document::new(120, 110);
        let mut d = PolygonDraft::new((10, 10));
        assert!(!d.commit(&mut doc, 3, Some(BLACK), Some(BLACK)));
        d.collect(&doc, (80, 14), false, true, 1.);
        assert_eq!(d.last(), (80, 10));
        assert!(d.closes((80, 14), 1.));
        assert!(d.update(&doc, (45, 80), false, 1.));
        assert!(!d.update(&doc, (45, 80), false, 1.));
        assert!(d.commit(&mut doc, 3, Some(BLACK), Some([255, 0, 0, 255])));
        assert_eq!(doc.pixel(45, 10), BLACK);
        assert_eq!(doc.pixel(45, 30), WHITE);
        assert_eq!(doc.pixel(45, 80), WHITE);
        assert!(doc.undo());
        assert!(!doc.can_undo());
        assert!(!d.commit(&mut doc, 3, None, None));
        assert!(!d.commit(&mut doc, 3, Some(WHITE), None));
        assert!(doc.redo());
        assert_eq!(doc.pixel(45, 10), BLACK);
    }

    #[test]
    fn moving_and_restoring_the_pivot_is_idempotent_even_after_edge_clamping() {
        let doc = Document::new(120, 110);
        let mut d = triangle(&doc);
        d.phase = Phase::Edit(d.hit((50, 35), (50., 35.), 1., 1));
        assert!(d.update(&doc, (600, -300), false, 1.));
        assert_eq!(d.points, [(39, 0), (119, 0), (79, 80)]);
        assert!(!d.update(&doc, (600, -300), false, 1.));
        assert!(d.update(&doc, (40, 50), true, 1.));
        assert_eq!(d.points, [(10, 25), (90, 25), (50, 105)]);
        assert!(d.update(&doc, (50, 35), false, 1.));
        assert_eq!(d.points, triangle(&doc).points);
        assert_eq!(translate(&mut d.points, &doc, (-10, 1)), (-10, 1));
        assert_eq!(translate(&mut d.points, &doc, (-1, 0)), (0, 0));
    }

    #[test]
    fn vertex_drag_uses_the_click_offset_and_current_ribbon_style_once() {
        let mut s = State {
            doc: Document::new(120, 110),
            ..State::default()
        };
        let mut d = triangle(&s.doc);
        d.phase = Phase::Edit(d.hit((52, 89), (52., 89.), 1., 3));
        assert!(!d.update(&s.doc, (52, 89), false, 1.));
        assert!(d.update(&s.doc, (82, 59), false, 1.));
        assert_eq!(d.points, [(10, 10), (90, 10), (80, 60)]);
        s.shape_fill = true;
        s.primary = [0, 0, 175, 254];
        s.secondary = [183, 15, 42, 255];
        assert_eq!(colors(&s, 0.), (None, None));
        let (outline, fill) = colors(&s, 0.5);
        assert_eq!(outline, Some([0, 0, 175, 127]));
        assert_eq!(fill, Some([183, 15, 42, 128]));
        assert!(!s.doc.can_undo());
        assert!(d.commit(&mut s.doc, 5, outline, fill));
        assert_ne!(s.doc.pixel(50, 8), WHITE);
        assert_ne!(s.doc.pixel(65, 30), WHITE);
        assert_eq!(s.doc.pixel(50, 90), WHITE);
        assert!(s.doc.undo());
        assert!(!s.doc.can_undo());
        assert!(s.doc.flatten().iter().all(|&b| b == 255));
    }

    #[test]
    fn concave_hit_and_handle_radius_follow_screen_zoom_not_the_bounding_box() {
        let d = PolygonDraft {
            points: vec![
                (10, 10),
                (310, 10),
                (310, 100),
                (100, 100),
                (100, 310),
                (10, 310),
            ],
            last_click: (10, 310),
            phase: Phase::Edit(None),
        };
        for z in [0.125, 1., 4., 16.] {
            assert!(d.hit((220, 220), center((220, 220), z), z, 1).is_none());
            assert!(matches!(
                d.hit((55, 200), center((55, 200), z), z, 1),
                Some(Grip::Body { .. })
            ));
            let (x, y) = center((100, 100), z);
            assert!(matches!(
                d.hit((100, 100), (x + 3., y + 3.), z, 1),
                Some(Grip::Vertex { index: 3, .. })
            ));
        }
    }

    fn canvas(s: &State, scale: f64) -> Vec<u8> {
        let mut image = cairo::ImageSurface::create(
            cairo::Format::ARgb32,
            (f64::from(s.doc.width) * s.zoom * scale) as i32,
            (f64::from(s.doc.height) * s.zoom * scale) as i32,
        )
        .unwrap();
        image.set_device_scale(scale, scale);
        {
            let c = cairo::Context::new(&image).unwrap();
            checker(&c, true);
            let base = surface(s.doc.width, s.doc.height, &s.doc.flatten()).unwrap();
            shape_tool::paint_base(&c, &base, s.zoom);
            draw(&c, s, true, 5, 0.6);
        }
        image.data().unwrap().to_vec()
    }

    #[test]
    fn tile_preview_equals_committed_pixels_below_a_translucent_layer() {
        let mut doc = Document::from_rgba(1088, 64, [6, 70, 185, 143].repeat(1088 * 64)).unwrap();
        doc.add_layer();
        doc.add_layer();
        doc.paste(1010, 0, 35, 64, &[28, 194, 51, 185].repeat(35 * 64));
        doc.active = 1;
        let mut s = State {
            doc,
            shape_fill: true,
            primary: [210, 89, 15, 225],
            ..State::default()
        };
        let (outline, fill) = colors(&s, 0.6);
        for (z, scale) in [(0.75, 1.5), (1., 1.), (1.25, 2.)] {
            s.zoom = z;
            let mut d = PolygonDraft::new((10, 10));
            d.collect(&s.doc, (1070, 45), false, false, z);
            d.collect(&s.doc, (1030, 58), false, false, z);
            d.collect(&s.doc, (10, 10), false, false, z);
            s.polygon_draft = Some(d);
            let preview = canvas(&s, scale);
            assert!(!s.doc.can_undo());
            let d = s.polygon_draft.take().unwrap();
            assert!(d.commit(&mut s.doc, 5, outline, fill));
            let committed = canvas(&s, scale);
            let mismatch = preview.iter().zip(&committed).position(|(a, b)| a != b);
            assert_eq!(mismatch, None, "zoom {z} × {scale}");
            assert!(s.doc.undo());
        }
    }
}
