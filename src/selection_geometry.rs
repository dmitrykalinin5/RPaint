use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Handle(pub(super) i32, pub(super) i32);
const HANDLES: [Handle; 8] = [
    Handle(-1, -1),
    Handle(1, -1),
    Handle(-1, 1),
    Handle(1, 1),
    Handle(0, -1),
    Handle(-1, 0),
    Handle(1, 0),
    Handle(0, 1),
];

fn handle_pixels(r: Rect, z: f64, Handle(a, b): Handle) -> (f64, f64) {
    let fraction = |axis: i32| f64::from(axis + 1) * 0.5;
    (
        (f64::from(r.x) + fraction(a) * f64::from(r.w)) * z,
        (f64::from(r.y) + fraction(b) * f64::from(r.h)) * z,
    )
}

pub(super) fn hit(r: Rect, z: f64, x: f64, y: f64) -> Option<Handle> {
    HANDLES
        .into_iter()
        .filter_map(|h| {
            let (a, b) = handle_pixels(r, z, h);
            let dist = (a - x).powi(2) + (b - y).powi(2);
            (dist <= 36.).then_some((h, dist))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|pair| pair.0)
}

pub(super) fn handles(ctx: &cairo::Context, r: Rect, z: f64) {
    let _ = ctx.save();
    ctx.set_line_width(1.);
    for handle in HANDLES {
        let (x, y) = handle_pixels(r, z, handle);
        ctx.rectangle(x - 2.5, y - 2.5, 5., 5.);
        color(ctx, WHITE);
        let _ = ctx.fill_preserve();
        color(ctx, [35, 88, 157, 255]);
        let _ = ctx.stroke();
    }
    let _ = ctx.restore();
}

pub(super) fn drag_extent(
    r: Rect,
    handle: Handle,
    start: Point,
    end: Point,
    keep_ratio: bool,
) -> Rect {
    let (x, y) = handle_pixels(r, 1., handle);
    let at = (x as i32 + (end.0 - start.0), y as i32 + (end.1 - start.1));
    if start == end {
        return r;
    }
    resize(r, handle, at, keep_ratio)
}

pub(super) fn resize(r: Rect, Handle(a, b): Handle, p: Point, keep_ratio: bool) -> Rect {
    let (left, top) = (i64::from(r.x), i64::from(r.y));
    let (right, bottom) = (left + i64::from(r.w), top + i64::from(r.h));
    let (x, y) = (i64::from(p.0), i64::from(p.1));
    let old = (i64::from(r.w), i64::from(r.h));
    let limit = i64::from(engine::MAX_SIDE);
    let mut w = match a {
        -1 => right - x,
        1 => x - left,
        _ => old.0,
    }
    .clamp(1, limit);
    let mut h = match b {
        -1 => bottom - y,
        1 => y - top,
        _ => old.1,
    }
    .clamp(1, limit);
    if keep_ratio && old.0 > 0 && old.1 > 0 {
        let (sx, sy) = (w as f64 / old.0 as f64, h as f64 / old.1 as f64);
        let zoom = if a == 0 || b != 0 && (sy - 1.).abs() > (sx - 1.).abs() {
            sy
        } else {
            sx
        };
        let zoom = zoom.min(limit as f64 / old.0.max(old.1) as f64);
        w = (old.0 as f64 * zoom).round().max(1.) as i64;
        h = (old.1 as f64 * zoom).round().max(1.) as i64;
    }
    let x = match a {
        -1 => right - w,
        1 => left,
        _ => (left + right - w).div_euclid(2),
    };
    let y = match b {
        -1 => bottom - h,
        1 => top,
        _ => (top + bottom - h).div_euclid(2),
    };
    Rect {
        x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        w: w as u32,
        h: h as u32,
    }
}

pub(super) fn map_path(path: &[Point], source: Rect, target: Rect) -> Vec<Point> {
    fn coordinate(p: i32, old: i32, before: u32, new: i32, after: u32) -> i32 {
        if before <= 1 || after <= 1 {
            return new;
        }
        let position = (i64::from(p) - i64::from(old)).clamp(0, i64::from(before) - 1);
        let numerator = position * i64::from(after - 1) + i64::from(before - 1) / 2;
        (i64::from(new) + numerator / i64::from(before - 1))
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
    path.iter()
        .map(|p| {
            (
                coordinate(p.0, source.x, source.w, target.x, target.w),
                coordinate(p.1, source.y, source.h, target.y, target.h),
            )
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizing_keeps_opposite_edges() {
        let r = Rect {
            x: 20,
            y: 10,
            w: 10,
            h: 8,
        };
        assert_eq!(
            resize(r, Handle(-1, -1), (15, 5), false),
            Rect {
                x: 15,
                y: 5,
                w: 15,
                h: 13
            }
        );
        assert_eq!(
            resize(r, Handle(1, 0), (40, 30), true),
            Rect {
                x: 20,
                y: 6,
                w: 20,
                h: 16
            }
        );
        assert_eq!(
            resize(r, Handle(-1, 0), (40, 30), false),
            Rect {
                x: 29,
                y: 10,
                w: 1,
                h: 8
            }
        );
        assert_eq!(hit(r, 2., 40., 20.), Some(Handle(-1, -1)));
        assert_eq!(hit(r, 2., 50., 20.), Some(Handle(0, -1)));
    }
    #[test]
    fn scaled_polygon_keeps_points_inside_its_new_extent() {
        let r = Rect {
            x: 10,
            y: 15,
            w: 8,
            h: 6,
        };
        let dest = Rect {
            x: -4,
            y: 3,
            w: 15,
            h: 11,
        };
        assert_eq!(
            map_path(&[(10, 15), (17, 20), (11, 19)], r, dest),
            [(-4, 3), (10, 13), (-2, 11)]
        );
    }
}
