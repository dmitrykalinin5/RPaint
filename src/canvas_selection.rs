use super::*;
use selection_geometry as geom;

impl Editor {
    pub(super) fn resizing_region(&self, s: &State, x: f64, y: f64, p: Point) -> Option<Drag> {
        let selection = s.selection.as_ref()?;
        let handle = geom::hit(selection.area, s.zoom, x - PAD, y - PAD)?;
        let floating = s.floating.is_some();
        let preview = if let Some(f) = &s.floating {
            f.preview.clone()
        } else {
            surface(
                selection.area.w,
                selection.area.h,
                &selection_pixels(s, selection, false),
            )
        };
        Some(Drag::ResizeRegion {
            source: selection.clone(),
            start: p,
            handle,
            target: selection.area,
            floating,
            preview,
        })
    }

    pub(super) fn install_scaled_region(
        &self,
        s: &mut State,
        source: Selection,
        target: Rect,
        floating: bool,
    ) {
        if target == source.area || !Document::valid_size(target.w, target.h) {
            return;
        }
        if floating {
            let Some(f) = s.floating.as_mut() else { return };
            let Some(pixels) =
                edit::scale_pixels(f.area.w, f.area.h, &f.pixels, target.w, target.h)
            else {
                return;
            };
            f.preview = surface(target.w, target.h, &pixels);
            f.pixels = pixels;
            f.area = target;
            s.selection = Some(Selection {
                area: target,
                path: None,
            });
            return;
        }
        let key = s.transparent_selection.then_some(s.secondary);
        if edit::scale_selection(
            &mut s.doc,
            source.area,
            target,
            source.path.as_deref(),
            false,
            key,
        ) {
            let path = source.path.map(|p| geom::map_path(&p, source.area, target));
            s.selection = Some(Selection { area: target, path });
            s.changed();
        }
    }

    pub(super) fn rotate_or_reflect(self: &Rc<Self>, action: &str) {
        let mut s = self.state.borrow_mut();
        if s.selection.is_none() {
            drop(s);
            self.change_doc(|d| match action {
                "rotate-right" => d.rotate(1),
                "rotate-left" => d.rotate(-1),
                "flip-horizontal" => d.flip(true),
                _ => d.flip(false),
            });
            return;
        }
        let sel = s.selection.clone().expect("checked above");
        let (rotation, mirror) = match action {
            "rotate-right" => (1, false),
            "rotate-left" => (-1, false),
            "flip-horizontal" => (0, true),
            _ => (0, false),
        };
        let old = sel.area;
        let pixels = if let Some(f) = &s.floating {
            f.pixels.clone()
        } else {
            selection_pixels(&s, &sel, false)
        };
        let out = if rotation != 0 {
            edit::quarter_turn_selection(old.w, old.h, &pixels, rotation)
        } else {
            edit::mirror_selection(old.w, old.h, &pixels, mirror).map(|p| (old.w, old.h, p))
        };
        let Some((w, h, bytes)) = out else {
            return;
        };
        let dest = Rect {
            x: old.x + (old.w as i32 - w as i32) / 2,
            y: old.y + (old.h as i32 - h as i32) / 2,
            w,
            h,
        };
        let next = Selection {
            area: dest,
            path: sel.path.as_ref().map(|points| {
                points
                    .iter()
                    .map(|&(x, y)| {
                        let (x, y) = (x - old.x, y - old.y);
                        let p = match rotation {
                            1 => (old.h as i32 - 1 - y, x),
                            -1 => (y, old.w as i32 - 1 - x),
                            _ if mirror => (old.w as i32 - 1 - x, y),
                            _ => (x, old.h as i32 - 1 - y),
                        };
                        (dest.x + p.0, dest.y + p.1)
                    })
                    .collect()
            }),
        };
        if let Some(f) = s.floating.as_mut() {
            f.preview = surface(w, h, &bytes);
            f.pixels = bytes;
            f.area = dest;
            s.selection = Some(next);
        } else {
            let key = s.transparent_selection.then_some(s.secondary);
            if !edit::commit_selection(
                &mut s.doc,
                old,
                dest,
                sel.path.as_deref(),
                false,
                key,
                &bytes,
            ) {
                return;
            }
            s.selection = Some(next);
            s.changed();
        }
    }
}

pub(super) fn paint_scaled_region(
    c: &cairo::Context,
    source: &Selection,
    target: Rect,
    floating: bool,
    preview: Option<&cairo::ImageSurface>,
    z: f64,
    dark: bool,
) {
    if !floating && target != source.area {
        let _ = c.save();
        if let Some(path) = &source.path {
            trace(c, path, z, 0, 0, true);
        } else {
            let a = source.area;
            c.rectangle(
                f64::from(a.x) * z,
                f64::from(a.y) * z,
                f64::from(a.w) * z,
                f64::from(a.h) * z,
            );
        }
        c.clip();
        checker(c, dark);
        let _ = c.restore();
    }
    if let Some(p) = preview
        && (target != source.area || floating)
    {
        let _ = c.save();
        c.translate(f64::from(target.x) * z, f64::from(target.y) * z);
        c.scale(
            z * f64::from(target.w) / f64::from(source.area.w),
            z * f64::from(target.h) / f64::from(source.area.h),
        );
        let _ = c.set_source_surface(p, 0., 0.);
        c.source().set_filter(cairo::Filter::Nearest);
        let _ = c.paint();
        let _ = c.restore();
    }
    dash_rect(c, target, z);
    geom::handles(c, target, z);
}
