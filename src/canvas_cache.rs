//! A bounded cache of composited document tiles. The cache deliberately has
//! no zoom or screen-space coordinates: every magnification samples the same
//! premultiplied pixels. Cairo retains any surface used by a pending paint.
use super::{Document, Point, Rect, cairo, surface};
use std::cell::RefCell;
use std::collections::VecDeque;

pub(super) const SIDE: i32 = 256;
const CAPACITY: usize = 96; // 96 × 256 × 256 × 4 bytes = 24 MiB at most

#[derive(Default)]
pub(super) struct TileCache(RefCell<Inner>);

#[derive(Default)]
struct Inner {
    // Least recently used at the front. During a paint, the last `touched`
    // entries are protected: if a small zoom shows more than CAPACITY tiles,
    // a scan must not repeatedly evict the entire preceding frame.
    images: VecDeque<(Rect, cairo::ImageSurface)>,
    touched: usize,
}

impl TileCache {
    pub(super) fn begin_frame(&self) {
        self.0.borrow_mut().touched = 0;
    }

    pub(super) fn clear(&mut self) {
        let inner = self.0.get_mut();
        inner.images.clear();
        inner.touched = 0;
    }

    pub(super) fn invalidate_stroke(&mut self, from: Point, to: Point, size: u32) {
        // The swept nib always stays inside radius + 1, plus the half-pixel
        // centre shift of even diameters. Use i64 for arbitrary off-canvas
        // pointer coordinates. Non-stroke edits invalidate the whole cache.
        let pad = i64::from(size) / 2 + 2;
        let x0 = i64::from(from.0.min(to.0)) - pad;
        let y0 = i64::from(from.1.min(to.1)) - pad;
        let x1 = i64::from(from.0.max(to.0)) + pad;
        let y1 = i64::from(from.1.max(to.1)) + pad;
        let inner = self.0.get_mut();
        inner.touched = 0;
        inner.images.retain(|(r, _)| {
            i64::from(r.x) + i64::from(r.w) <= x0
                || i64::from(r.x) > x1
                || i64::from(r.y) + i64::from(r.h) <= y0
                || i64::from(r.y) > y1
        });
    }

    pub(super) fn tile(&self, doc: &Document, r: Rect) -> Option<cairo::ImageSurface> {
        if r.w == 0
            || r.h == 0
            || r.w > SIDE as u32
            || r.h > SIDE as u32
            || r.x < 0
            || r.y < 0
            || r.x as u32 + r.w > doc.width
            || r.y as u32 + r.h > doc.height
        {
            return None;
        }
        let mut inner = self.0.borrow_mut();
        if let Some(i) = inner.images.iter().position(|(key, _)| *key == r) {
            if i < inner.images.len() - inner.touched {
                inner.touched += 1;
            }
            let (_, image) = inner.images.remove(i)?;
            inner.images.push_back((r, image.clone()));
            return Some(image);
        }
        let rgba = doc.composite_preview(r, doc.copy_rect(r));
        let image = surface(r.w, r.h, &rgba)?;
        if inner.touched < CAPACITY {
            if inner.images.len() == CAPACITY {
                inner.images.pop_front();
            }
            inner.images.push_back((r, image.clone()));
            inner.touched += 1;
        }
        Some(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{State, engine::Brush};

    fn regions(doc: &Document) -> impl Iterator<Item = Rect> + use<> {
        let (w, h) = (doc.width as i32, doc.height as i32);
        (0..h).step_by(SIDE as usize).flat_map(move |y| {
            (0..w).step_by(SIDE as usize).map(move |x| Rect {
                x,
                y,
                w: (w - x).min(SIDE) as u32,
                h: (h - y).min(SIDE) as u32,
            })
        })
    }

    fn verify(s: &State) {
        let expected = surface(s.doc.width, s.doc.height, &s.doc.flatten()).unwrap();
        s.cache.begin_frame();
        expected
            .with_data(|bytes| {
                for r in regions(&s.doc) {
                    let tile = s.cache.tile(&s.doc, r).unwrap();
                    tile.with_data(|actual| {
                        let width = r.w as usize * 4;
                        for (j, row) in actual.chunks_exact(width).enumerate() {
                            let at = ((r.y as usize + j) * s.doc.width as usize + r.x as usize) * 4;
                            assert!(row == &bytes[at..at + width], "stale tile {r:?}, row {j}");
                        }
                    })
                    .unwrap();
                }
            })
            .unwrap();
    }

    #[test]
    fn all_brush_tips_match_full_composite_across_tile_and_canvas_edges() {
        let mut doc = Document::new(521, 267);
        doc.add_layer();
        doc.add_layer();
        doc.active = 1;
        for (i, p) in doc.layers[2]
            .pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            *p = [160, 30, 27, i as u8];
        }
        let mut s = State {
            doc,
            ..State::default()
        };
        verify(&s);
        for (i, brush) in [
            Brush::Pencil,
            Brush::Marker,
            Brush::Calligraphy,
            Brush::Airbrush,
            Brush::Crayon,
            Brush::Oil,
            Brush::Watercolor,
            Brush::Brush,
            Brush::Eraser,
        ]
        .into_iter()
        .enumerate()
        {
            let from = (250, 251);
            let to = (549, 273);
            let size = if i == 0 { 1 } else { (i + 8) as u32 };
            s.doc.stroke(brush, from, to, size, [21, 63, 170, 137]);
            s.stroke_changed(from, to, size);
            verify(&s);
        }
        s.doc.toggle_layer(0);
        s.changed();
        verify(&s);
        s.loaded(Document::new(521, 267), None);
        verify(&s);
    }

    #[test]
    fn local_stroke_evicts_only_nearby_tiles_and_pan_stays_bounded() {
        let mut cache = TileCache::default();
        let doc = Document::new(32768, 1);
        let first = regions(&doc).next().unwrap();
        cache.begin_frame();
        for r in regions(&doc) {
            cache.tile(&doc, r).unwrap();
        }
        assert_eq!(cache.0.borrow().images.len(), CAPACITY);
        for _ in 0..3 {
            cache.begin_frame();
            for r in regions(&doc) {
                cache.tile(&doc, r).unwrap();
            }
            assert_eq!(cache.0.borrow().images.front().unwrap().0, first);
            assert_eq!(cache.0.borrow().images.len(), CAPACITY);
        }
        cache.invalidate_stroke((3, 0), (7, 0), 6);
        assert_eq!(cache.0.borrow().images.len(), CAPACITY - 1);
        cache.invalidate_stroke((i32::MIN, 0), (i32::MAX, 0), 1);
        assert!(cache.0.borrow().images.is_empty());
        assert!(
            cache
                .tile(
                    &doc,
                    Rect {
                        x: i32::MAX,
                        ..first
                    }
                )
                .is_none()
        );
        assert!(
            cache
                .tile(
                    &doc,
                    Rect {
                        w: u32::MAX,
                        ..first
                    }
                )
                .is_none()
        );
    }
}

#[cfg(test)]
#[path = "../tests/bench/large_canvas.rs"]
mod benchmark;
