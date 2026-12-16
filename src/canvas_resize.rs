use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handle {
    Right,
    Bottom,
    Corner,
}

impl Handle {
    pub(super) fn cursor(self) -> &'static str {
        match self {
            Self::Right => "ew-resize",
            Self::Bottom => "ns-resize",
            Self::Corner => "nwse-resize",
        }
    }

    pub(super) fn target(
        self,
        original: (u32, u32),
        start: (f64, f64),
        pointer: (f64, f64),
    ) -> (u32, u32) {
        let extent = |initial, delta: f64| {
            (f64::from(initial) + delta)
                .round()
                .clamp(1., f64::from(engine::MAX_SIDE)) as u32
        };
        let (w, h) = original;
        (
            if self == Self::Bottom {
                w
            } else {
                extent(w, pointer.0 - start.0)
            },
            if self == Self::Right {
                h
            } else {
                extent(h, pointer.1 - start.1)
            },
        )
    }
}

pub(super) fn handles(w: f64, h: f64) -> [(Handle, f64, f64); 3] {
    [
        (Handle::Corner, w, h),
        (Handle::Right, w, h * 0.5),
        (Handle::Bottom, w * 0.5, h),
    ]
}

pub(super) fn hit(w: f64, h: f64, x: f64, y: f64) -> Option<Handle> {
    if let Some((handle, _)) = handles(w, h)
        .into_iter()
        .filter_map(|(handle, a, b)| {
            let (dx, dy) = ((x - a).abs(), (y - b).abs());
            (dx <= 4.5 && dy <= 4.5).then_some((handle, dx * dx + dy * dy))
        })
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
    {
        return Some(handle);
    }

    // The full outside edge is usable, but inside the page only the marker
    // may start a resize. The nearest marker wins even on a tiny zoomed page.
    let right = (w..=w + 5.).contains(&x);
    let bottom = (h..=h + 5.).contains(&y);
    if right && bottom {
        Some(Handle::Corner)
    } else if right && (0. ..=h).contains(&y) {
        Some(Handle::Right)
    } else if bottom && (0. ..=w).contains(&x) {
        Some(Handle::Bottom)
    } else {
        None
    }
}

impl Editor {
    pub(super) fn draw_canvas_resize_preview(&self, c: &cairo::Context) {
        let s = self.state.borrow();
        let Some(Drag::Canvas { end, matte, .. }) = &s.drag else {
            return;
        };
        let end = if s.doc.can_resize(end.0, end.1) {
            *end
        } else {
            (s.doc.width, s.doc.height)
        };

        let u = self.ui();
        let preview = &u.canvas_resize_preview;
        let Some(origin) = u
            .canvas
            .compute_point(preview, &gtk::graphene::Point::new(PAD as f32, PAD as f32))
        else {
            return;
        };
        // Do not cover the scrollbar on configurations where it is reserved
        // space rather than part of the viewport.
        if let Some(viewport) = u.scroller.child()
            && let Some(view) = viewport.compute_bounds(preview)
        {
            c.rectangle(
                view.x().into(),
                view.y().into(),
                view.width().into(),
                view.height().into(),
            );
            c.clip();
        }
        c.translate(origin.x().into(), origin.y().into());

        let z = s.zoom;
        let (old_w, old_h) = (f64::from(s.doc.width) * z, f64::from(s.doc.height) * z);
        let (w, h) = (f64::from(end.0) * z, f64::from(end.1) * z);
        if w > old_w || h > old_h {
            let _ = c.save();
            c.set_antialias(cairo::Antialias::None);
            if w > old_w {
                c.rectangle(old_w, 0., w - old_w, h);
            }
            if h > old_h {
                c.rectangle(0., old_h, old_w.min(w), h - old_h);
            }
            c.clip();
            if !matte.visible || matte.color[3] != 255 {
                checker(c, u.window.has_css_class("rpaint-dark"));
            }
            if matte.visible && matte.color[3] != 0 {
                color(c, matte.color);
                let _ = c.paint();
            }
            let _ = c.restore();
        }
        dash_rect(
            c,
            Rect {
                x: 0,
                y: 0,
                w: end.0,
                h: end.1,
            },
            z,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_outside_edge_and_visible_markers_activate_canvas_resize() {
        let (w, h) = (100., 80.);
        for (x, y, handle) in [
            (100., 40., Handle::Right),
            (104., 15., Handle::Right),
            (50., 80., Handle::Bottom),
            (20., 85., Handle::Bottom),
            (98., 78., Handle::Corner),
            (104.9, 84.9, Handle::Corner),
        ] {
            assert_eq!(hit(w, h, x, y), Some(handle), "{x}, {y}");
        }
        for (x, y) in [(99., 15.), (20., 79.), (106., 15.), (15., 86.)] {
            assert_eq!(hit(w, h, x, y), None, "{x}, {y}");
        }
        assert_eq!(hit(1., 1., 1., 0.5), Some(Handle::Right));
        assert_eq!(hit(1., 1., 1., 1.), Some(Handle::Corner));
    }

    #[test]
    fn resize_preserves_click_offset_and_untouched_axis_and_limits() {
        let initial = (100, 50);
        let start = (98.4, 25.0);
        assert_eq!(Handle::Right.target(initial, start, start), initial);
        assert_eq!(
            Handle::Right.target(initial, start, (103.7, 64.)),
            (105, 50)
        );
        assert_eq!(
            Handle::Bottom.target(initial, start, (78., 32.6)),
            (100, 58)
        );
        assert_eq!(
            Handle::Corner.target(initial, start, (79.9, 100000.)),
            (82, engine::MAX_SIDE)
        );
        assert_eq!(
            Handle::Corner.target(initial, start, (-200., -180.)),
            (1, 1)
        );
    }
}
