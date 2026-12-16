//! Editable cubic. Geometry is transient until accepted; the document and its
//! undo/redo stacks are untouched while dragging the baseline or any handle.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grip {
    Baseline,
    Node { index: usize, offset: Point },
}

pub(super) struct Curve {
    points: [Point; 4],
    grip: Option<Grip>,
    size: u32,
    ink: Color,
}

fn center(p: Point, z: f64) -> (f64, f64) {
    ((f64::from(p.0) + 0.5) * z, (f64::from(p.1) + 0.5) * z)
}

impl Curve {
    fn new(a: Point, size: u32, ink: Color) -> Self {
        Self {
            points: [a; 4],
            grip: Some(Grip::Baseline),
            size,
            ink,
        }
    }

    fn grab(&mut self, x: f64, y: f64, z: f64, cursor: Point) -> bool {
        // Use screen-space hit targets, not a document-space radius that
        // becomes either huge or unclickably small as zoom changes.
        let distance = |i: usize| {
            let (px, py) = center(self.points[i], z);
            (px - x).hypot(py - y)
        };
        let Some(i) = [1, 2, 0, 3]
            .into_iter()
            .filter(|&i| distance(i) <= 8.)
            .min_by(|&a, &b| distance(a).total_cmp(&distance(b)))
        else {
            return false;
        };
        let p = self.points[i];
        self.grip = Some(Grip::Node {
            index: i,
            offset: (p.0 - cursor.0, p.1 - cursor.1),
        });
        true
    }

    fn update(&mut self, cursor: Point, shift: bool, doc: &Document) {
        let target = |a: Point, p: Point| {
            let p = clip_point(doc, p);
            if !shift {
                return p;
            }
            let q = clip_point(doc, constrain(a, p, true));
            if q.0 == a.0 || q.1 == a.1 {
                return q;
            }
            // Edge clipping must not turn a locked diagonal into an arbitrary angle.
            let (dx, dy) = (q.0 - a.0, q.1 - a.1);
            let len = dx.abs().min(dy.abs());
            (a.0 + len * dx.signum(), a.1 + len * dy.signum())
        };
        match self.grip {
            Some(Grip::Baseline) => {
                let a = self.points[0];
                let b = target(a, cursor);
                let third = |x: i32, y: i32| (2 * x + y + 1) / 3;
                self.points = [
                    a,
                    (third(a.0, b.0), third(a.1, b.1)),
                    (third(b.0, a.0), third(b.1, a.1)),
                    b,
                ];
            }
            Some(Grip::Node { index, offset }) => {
                let origin = self.points[[3, 0, 3, 0][index]];
                let p = target(origin, (cursor.0 + offset.0, cursor.1 + offset.1));
                self.points[index] = p;
            }
            None => (),
        }
    }

    // Work in bounded transparent tiles rather than clone a layered photo at
    // every pointer update. Committing uses precisely the same tile geometry.
    fn tiles(&self, width: u32, height: u32) -> impl Iterator<Item = Rect> + use<> {
        const SIDE: usize = 1024;
        let pad = self.size as i32 / 2 + 2;
        let bounds = |values: [i32; 4], max: u32| {
            let low = values.into_iter().min().unwrap();
            let high = values.into_iter().max().unwrap();
            ((low - pad).max(0), (high + pad + 1).min(max as i32))
        };
        let (left, right) = bounds(self.points.map(|p| p.0), width);
        let (top, bottom) = bounds(self.points.map(|p| p.1), height);
        (top..bottom).step_by(SIDE).flat_map(move |y| {
            (left..right).step_by(SIDE).map(move |x| Rect {
                x,
                y,
                w: (right - x).min(SIDE as i32) as u32,
                h: (bottom - y).min(SIDE as i32) as u32,
            })
        })
    }

    fn raster(&self, r: Rect) -> Vec<u8> {
        let [a, b, c, d] = self.points.map(|(x, y)| (x - r.x, y - r.y));
        let mut tile =
            Document::from_rgba(r.w, r.h, vec![0; r.w as usize * r.h as usize * 4]).unwrap();
        let mut ink = self.ink;
        ink[3] = 255;
        // Seed the tracked brush to suppress darker seams at segment joins.
        tile.stroke(Brush::Brush, a, a, self.size, ink);
        tile.curve(a, b, c, d, self.size, ink);
        let mut pixels = tile.layers.pop().unwrap().pixels;
        // Apply opacity once to the complete stroke, even when bent back on itself.
        if self.ink[3] != 255 {
            for a in pixels[3..].iter_mut().step_by(4) {
                *a = ((u16::from(*a) * u16::from(self.ink[3]) + 127) / 255) as u8;
            }
        }
        pixels
    }

    fn commit(self, doc: &mut Document) -> bool {
        self.ink[3] != 0
            && doc.edit_if_changed(|doc| {
                for r in self.tiles(doc.width, doc.height) {
                    doc.paste(r.x, r.y, r.w, r.h, &self.raster(r));
                }
            })
    }
}

impl Editor {
    pub(super) fn commit_curve(self: &Rc<Self>) -> bool {
        let mut s = self.state.borrow_mut();
        let Some(curve) = s.curve.take() else {
            return false;
        };
        let changed = curve.commit(&mut s.doc);
        if changed {
            s.changed();
        }
        drop(s);
        self.refresh();
        changed
    }

    pub(super) fn cancel_curve(self: &Rc<Self>) -> bool {
        if self.state.borrow_mut().curve.take().is_none() {
            return false;
        }
        self.refresh();
        true
    }

    pub(super) fn curve_press(
        self: &Rc<Self>,
        x: f64,
        y: f64,
        secondary: bool,
        _mods: gdk::ModifierType,
    ) -> bool {
        let mut s = self.state.borrow_mut();
        if s.tool != "curve" || s.drag.is_some() {
            return false;
        }
        let p = doc_point(&s, x, y);
        let z = s.zoom;
        if let Some(curve) = s.curve.as_mut() {
            if curve.grab(x - PAD, y - PAD, z, p) {
                drop(s);
                self.ui().canvas.queue_draw();
                return true;
            }
            // A click away accepts the current curve without leaving a stray dot.
            drop(s);
            self.commit_curve();
            return true;
        }
        if !inside(&s.doc, p) || (!secondary && resize_handle(&s, x, y).is_some()) {
            return false;
        }
        let (ink, _) = s.active_colors(secondary, self.ui().opacity.value() / 100.);
        s.curve = Some(Curve::new(p, self.ui().size.value() as u32, ink));
        drop(s);
        self.refresh();
        true
    }

    pub(super) fn curve_move(&self, x: f64, y: f64, mods: gdk::ModifierType) -> bool {
        let mut s = self.state.borrow_mut();
        if s.curve.is_none() {
            return false;
        }
        let p = doc_point(&s, x, y);
        let State { curve, doc, .. } = &mut *s;
        if let Some(curve) = curve {
            curve.update(p, mods.contains(gdk::ModifierType::SHIFT_MASK), doc);
        }
        drop(s);
        self.ui().canvas.queue_draw();
        true
    }

    pub(super) fn curve_release(self: &Rc<Self>, x: f64, y: f64, mods: gdk::ModifierType) -> bool {
        if !self.curve_move(x, y, mods) {
            return false;
        }
        if let Some(curve) = self.state.borrow_mut().curve.as_mut() {
            curve.grip = None;
        }
        self.refresh();
        true
    }
}

// Render a small replacement region if another visible layer covers the one
// being edited. Drawing ink on top of the flattened image would be incorrect.
fn composite(doc: &Document, r: Rect, ink: &[u8]) -> Vec<u8> {
    let mut out = Document::from_rgba(r.w, r.h, vec![0; ink.len()]).unwrap();
    for (i, layer) in doc.layers.iter().enumerate().filter(|(_, l)| l.visible) {
        if i == doc.active {
            let mut active = Document::from_rgba(r.w, r.h, doc.copy_rect(r)).unwrap();
            active.paste(0, 0, r.w, r.h, ink);
            out.paste(0, 0, r.w, r.h, &active.layers[0].pixels);
        } else {
            for j in 0..r.h {
                let start = ((r.y as u32 + j) * doc.width + r.x as u32) as usize * 4;
                out.paste(
                    0,
                    j as i32,
                    r.w,
                    1,
                    &layer.pixels[start..start + r.w as usize * 4],
                );
            }
        }
    }
    out.layers.pop().unwrap().pixels
}

pub(super) fn draw(c: &cairo::Context, s: &State, dark: bool) {
    let Some(curve) = &s.curve else {
        return;
    };
    let z = s.zoom;
    let doc = &s.doc;
    let _ = c.save();
    if doc.layers[doc.active].visible && curve.ink[3] != 0 {
        let covered = doc.layers[doc.active + 1..].iter().any(|l| l.visible);
        let clip = c.clip_extents().ok();
        for r in curve.tiles(doc.width, doc.height) {
            let x = f64::from(r.x) * z;
            let y = f64::from(r.y) * z;
            let w = f64::from(r.w) * z;
            let h = f64::from(r.h) * z;
            if clip.is_some_and(|(l, t, rr, b)| x + w <= l || y + h <= t || x >= rr || y >= b) {
                continue;
            }
            let mut pixels = curve.raster(r);
            if covered {
                pixels = composite(doc, r, &pixels);
            }
            if let Some(tile) = surface(r.w, r.h, &pixels) {
                let _ = c.save();
                c.set_antialias(cairo::Antialias::None);
                c.rectangle(x, y, w, h);
                c.clip();
                if covered {
                    checker(c, dark);
                }
                c.scale(z, z);
                let _ = c.set_source_surface(&tile, f64::from(r.x), f64::from(r.y));
                c.source().set_filter(cairo::Filter::Nearest);
                let _ = c.paint();
                let _ = c.restore();
            }
        }
    }
    if curve.grip != Some(Grip::Baseline) {
        let points = curve.points.map(|p| center(p, z));
        // Light/dark alternating tangents remain visible on busy images.
        for (phase, ink) in [(0., [255, 255, 255, 225]), (4., [0, 78, 158, 215])] {
            c.set_dash(&[4., 4.], phase);
            c.set_line_width(1.);
            color(c, ink);
            for (a, b) in [(0, 1), (3, 2)] {
                c.move_to(points[a].0, points[a].1);
                c.line_to(points[b].0, points[b].1);
            }
            let _ = c.stroke();
        }
        c.set_dash(&[], 0.);
        for (i, (x, y)) in points.into_iter().enumerate() {
            if i == 0 || i == 3 {
                c.rectangle(x - 3.5, y - 3.5, 7., 7.);
            } else {
                c.arc(x, y, 4., 0., std::f64::consts::TAU);
            }
            let active = matches!(curve.grip,Some(Grip::Node {index,..}) if index==i);
            let blue = [0, 96, 189, 255];
            color(c, if active { blue } else { WHITE });
            let _ = c.fill_preserve();
            color(c, if active { WHITE } else { blue });
            c.set_line_width(1.5);
            let _ = c.stroke();
        }
    }
    let _ = c.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(w: u32, h: u32) -> Document {
        Document::from_rgba(w, h, vec![0; w as usize * h as usize * 4]).unwrap()
    }

    #[test]
    fn shift_and_zoom_keep_handles_reachable() {
        let doc = blank(120, 100);
        let mut curve = Curve::new((10, 20), 3, BLACK);
        curve.update((100, 25), true, &doc);
        assert_eq!(curve.points, [(10, 20), (40, 20), (70, 20), (100, 20)]);
        curve.grip = None;
        for zoom in [0.125, 1., 16.] {
            let (x, y) = center((40, 20), zoom);
            assert!(curve.grab(x, y, zoom, (40, 20)));
            assert!(matches!(curve.grip, Some(Grip::Node { index: 1, .. })));
            curve.grip = None;
            assert!(!curve.grab(x, y + 9., zoom, (40, 20)));
        }
        let mut edge = Curve::new((80, 60), 1, BLACK);
        edge.update((119, 85), true, &doc);
        assert_eq!(edge.points[3], (119, 99));
    }

    #[test]
    fn two_bends_are_live_and_undo_as_one() {
        let mut doc = blank(121, 121);
        let mut curve = Curve::new((10, 60), 3, [31, 103, 251, 89]);
        curve.update((110, 60), false, &doc);
        for (i, p) in [(1, (20, 4)), (2, (100, 4))] {
            curve.grip = None;
            let (x, y) = center(curve.points[i], 1.);
            assert!(curve.grab(x, y, 1., curve.points[i]));
            curve.update(p, false, &doc);
        }
        let r = curve.tiles(doc.width, doc.height).next().unwrap();
        let pixels = curve.raster(r);
        assert!(!doc.can_undo() && doc.flatten().iter().all(|&x| x == 0));
        assert!(pixels[3..].iter().step_by(4).all(|&a| a <= 89));
        curve.commit(&mut doc);
        assert_eq!(pixels, doc.copy_rect(r));
        assert_eq!(doc.pixel(60, 18), [31, 103, 251, 89]);
        assert_eq!(doc.pixel(60, 60), [0; 4]);
        // Sampling should be continuous across every column of the bend.
        for x in 10..=110 {
            assert!((0..121).any(|y| doc.pixel(x, y)[3] > 0));
        }
        assert!(doc.undo());
        assert!(!doc.can_undo());
        assert!(doc.flatten().iter().all(|&x| x == 0));
        assert!(doc.redo());
        assert_eq!(pixels, doc.copy_rect(r));
    }

    #[test]
    fn no_op_preserves_redo() {
        let mut doc = Document::new(9, 9);
        assert!(Curve::new((1, 1), 2, BLACK).commit(&mut doc));
        assert!(doc.undo());
        assert!(!Curve::new((1, 1), 2, WHITE).commit(&mut doc));
        assert!(!Curve::new((1, 1), 2, [5, 6, 7, 0]).commit(&mut doc));
        assert!(doc.can_redo() && !doc.can_undo());
    }

    #[test]
    fn degenerate_curve_is_a_single_translucent_dot() {
        let mut doc = blank(5, 5);
        let ink = [36, 116, 209, 127];
        Curve::new((2, 2), 1, ink).commit(&mut doc);
        assert_eq!(doc.pixel(2, 2), ink);
        assert_eq!(doc.pixel(1, 2), [0; 4]);
        assert!(doc.undo());
    }

    #[test]
    fn preview_matches_under_translucent_layers_at_tile_boundary() {
        let mut doc = blank(1050, 32);
        doc.add_layer();
        doc.add_layer();
        doc.paste(1023, 15, 2, 1, &[255, 0, 0, 127, 255, 255, 255, 255]);
        doc.active = 1;
        let mut curve = Curve::new((0, 15), 3, [0, 0, 255, 192]);
        curve.update((1049, 15), false, &doc);
        let tiles: Vec<_> = curve
            .tiles(doc.width, doc.height)
            .map(|r| (r, composite(&doc, r, &curve.raster(r))))
            .collect();
        assert_eq!(tiles.len(), 2);
        curve.commit(&mut doc);
        assert_eq!(doc.pixel(1024, 15), WHITE);
        assert_eq!(doc.pixel(1025, 15), [0, 0, 255, 192]);
        let flat = Document::from_rgba(doc.width, doc.height, doc.flatten()).unwrap();
        for (r, preview) in tiles {
            assert_eq!(preview, flat.copy_rect(r));
        }
    }
}
