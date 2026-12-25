//! CSS Shapes Level 1 (`shape-outside` + `shape-margin`) horizontal band slicing for floats.
//!
//! Converts basic geometric float shapes (`circle()`, `ellipse()`, `inset()`, `polygon()`) plus
//! `shape-margin` into compact non-overlapping [`taffy::FloatBand`] intervals consumed directly by
//! the per-line float wrapping engine in [`crate::inline`].

use taffy::{BlockContext, FloatBand, PlacedFloatedBox};
use verve_dom::Rect;
use verve_dom::fxhash::FxHashMap;

use crate::effects::{ClipPathShape, ClipShapeSpec};
use crate::paint_style::ClipInset;
use crate::value::{Units, pixels};

/// Vertical sampling step in CSS pixels for curved/polygonal `shape-outside` edges.
const SLICE_STEP: f32 = 2.0;

/// Parsed `shape-outside` geometry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ShapeGeometry {
    Inset(ClipInset),
    Shape(ClipShapeSpec),
}

/// Parsed CSS `shape-outside` and `shape-margin` specification on a floated element.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShapeOutside {
    pub geometry: ShapeGeometry,
    pub margin: f32,
}

impl ShapeOutside {
    /// Parses `shape-outside` and `shape-margin` from computed style text.
    pub(crate) fn parse(
        raw: Option<&str>,
        margin_raw: Option<&str>,
        units: &Units,
    ) -> Option<Self> {
        let text = raw?.trim();
        if text.is_empty() || text.eq_ignore_ascii_case("none") {
            return None;
        }
        let geometry = if let Some(inset) = ClipInset::parse(text, units) {
            ShapeGeometry::Inset(inset)
        } else {
            ShapeGeometry::Shape(ClipShapeSpec::parse(text, units)?)
        };
        let margin = margin_raw
            .and_then(|m| pixels(m.trim(), units))
            .filter(|m| m.is_finite() && *m > 0.)
            .unwrap_or(0.);
        Some(Self { geometry, margin })
    }

    /// Horizontal extent `(min_x, max_x)` of the shape (expanded by `shape-margin` and clamped
    /// to `[0, width]`) across vertical strip `[y0, y1]` in float-local coordinates.
    fn horizontal_span(&self, width: f32, height: f32, y0: f32, y1: f32) -> Option<(f32, f32)> {
        if width <= 0. || height <= 0. {
            return None;
        }
        let m = self.margin;
        let bounds = Rect::new(0., 0., width, height);
        match &self.geometry {
            ShapeGeometry::Inset(inset) => {
                let (rect, radii) = inset.clip_rect(bounds);
                let top = rect.y - m;
                let bot = rect.y + rect.height + m;
                if y1 <= top || y0 >= bot {
                    return None;
                }
                let base_l = (rect.x - m).max(0.);
                let base_r = (rect.x + rect.width + m).min(width);
                let mut min_x = width;
                let mut max_x = 0.0_f32;
                let samples = [y0, (y0 + y1) * 0.5, y1];
                for y in samples {
                    if y < top || y > bot {
                        continue;
                    }
                    let mut xl = base_l;
                    let mut xr = base_r;
                    let tl = radii[0] + m;
                    let tr = radii[1] + m;
                    let br = radii[2] + m;
                    let bl = radii[3] + m;
                    if tl > 0. && y < rect.y + radii[0] {
                        let dy = (rect.y + radii[0]) - y;
                        if dy < tl {
                            let dx = (tl * tl - dy * dy).max(0.).sqrt();
                            xl = xl.max((rect.x + radii[0] - dx).max(0.));
                        }
                    }
                    if tr > 0. && y < rect.y + radii[1] {
                        let dy = (rect.y + radii[1]) - y;
                        if dy < tr {
                            let dx = (tr * tr - dy * dy).max(0.).sqrt();
                            xr = xr.min((rect.x + rect.width - radii[1] + dx).min(width));
                        }
                    }
                    if bl > 0. && y > rect.y + rect.height - radii[3] {
                        let dy = y - (rect.y + rect.height - radii[3]);
                        if dy < bl {
                            let dx = (bl * bl - dy * dy).max(0.).sqrt();
                            xl = xl.max((rect.x + radii[3] - dx).max(0.));
                        }
                    }
                    if br > 0. && y > rect.y + rect.height - radii[2] {
                        let dy = y - (rect.y + rect.height - radii[2]);
                        if dy < br {
                            let dx = (br * br - dy * dy).max(0.).sqrt();
                            xr = xr.min((rect.x + rect.width - radii[2] + dx).min(width));
                        }
                    }
                    if xr > xl {
                        min_x = min_x.min(xl);
                        max_x = max_x.max(xr);
                    }
                }
                (max_x > min_x).then_some((min_x, max_x))
            }
            ShapeGeometry::Shape(spec) => match spec.resolve(bounds) {
                ClipPathShape::Circle { cx, cy, r } => {
                    let rad = r + m;
                    let dy = closest_distance_to_interval(cy, y0, y1);
                    if dy >= rad {
                        return None;
                    }
                    let dx = (rad * rad - dy * dy).max(0.).sqrt();
                    let min_x = (cx - dx).clamp(0., width);
                    let max_x = (cx + dx).clamp(0., width);
                    (max_x > min_x).then_some((min_x, max_x))
                }
                ClipPathShape::Ellipse { cx, cy, rx, ry } => {
                    let ex = rx + m;
                    let ey = ry + m;
                    if ex <= 0. || ey <= 0. {
                        return None;
                    }
                    let dy = closest_distance_to_interval(cy, y0, y1);
                    if dy >= ey {
                        return None;
                    }
                    let ratio = dy / ey;
                    let dx = ex * (1. - ratio * ratio).max(0.).sqrt();
                    let min_x = (cx - dx).clamp(0., width);
                    let max_x = (cx + dx).clamp(0., width);
                    (max_x > min_x).then_some((min_x, max_x))
                }
                ClipPathShape::Polygon { points, .. } => polygon_span(&points, m, width, y0, y1),
                ClipPathShape::Path { .. } | ClipPathShape::SvgClip { .. } => Some((0., width)),
            },
        }
    }
}

#[inline]
fn closest_distance_to_interval(c: f32, a: f32, b: f32) -> f32 {
    if c < a {
        a - c
    } else if c > b {
        c - b
    } else {
        0.
    }
}

fn polygon_span(
    points: &[[f32; 2]],
    margin: f32,
    width: f32,
    y0: f32,
    y1: f32,
) -> Option<(f32, f32)> {
    let n = points.len();
    if n < 3 {
        return None;
    }
    let mut min_x = width;
    let mut max_x = 0.0_f32;
    let mut found = false;
    let samples = [y0, (y0 + y1) * 0.5, y1];
    for y in samples {
        for i in 0..n {
            let [x1, py1] = points[i];
            let [x2, py2] = points[(i + 1) % n];
            let lo = py1.min(py2) - margin;
            let hi = py1.max(py2) + margin;
            if y < lo || y > hi {
                continue;
            }
            let x = if (py2 - py1).abs() < 1e-4 {
                min_x = min_x.min((x1.min(x2) - margin).max(0.));
                max_x = max_x.max((x1.max(x2) + margin).min(width));
                found = true;
                continue;
            } else {
                let t = ((y - py1) / (py2 - py1)).clamp(0., 1.);
                x1 + t * (x2 - x1)
            };
            min_x = min_x.min((x - margin).max(0.));
            max_x = max_x.max((x + margin).min(width));
            found = true;
        }
    }
    (found && max_x > min_x).then_some((min_x, max_x))
}

/// Computes active [`FloatBand`]s for a leaf content box when at least one float in the document
/// uses `shape-outside`, combining rectangular floats and sliced geometric shapes cleanly.
pub(crate) fn collect_shaped_float_bands(
    ctx: &BlockContext<'_>,
    shapes: &FxHashMap<u32, ShapeOutside>,
    padding_border_top: f32,
    padding_border_left: f32,
    content_width: f32,
    out: &mut Vec<FloatBand>,
) {
    out.clear();
    let (bfc_width, y_offset, insets) = ctx.bfc_geometry();
    let content_top = y_offset + padding_border_top;
    let cb_left = insets[0] + padding_border_left;
    let cb_right = (bfc_width - (cb_left + content_width)).max(0.);
    let (left_floats, right_floats) = ctx.placed_floats();

    let mut max_end = content_top;
    let mut any_shaped = false;
    for pf in left_floats.iter().chain(right_floats.iter()) {
        if pf.y + pf.height <= content_top {
            continue;
        }
        max_end = max_end.max(pf.y + pf.height);
        if pf
            .node_id
            .is_some_and(|id| shapes.contains_key(&(usize::from(id) as u32)))
        {
            any_shaped = true;
        }
    }
    if !any_shaped {
        ctx.collect_float_bands(padding_border_top, padding_border_left, content_width, out);
        return;
    }

    // Collect vertical event boundaries: float top/bottom plus `SLICE_STEP` ticks across shaped
    // floats so curved edges track accurately without over-slicing empty spans.
    let mut ys = Vec::new();
    ys.push(content_top);
    let push_float_ys = |pf: &PlacedFloatedBox, ys: &mut Vec<f32>| {
        if pf.y + pf.height <= content_top {
            return;
        }
        let s = pf.y.max(content_top);
        let e = pf.y + pf.height;
        ys.push(s);
        ys.push(e);
        if pf
            .node_id
            .is_some_and(|id| shapes.contains_key(&(usize::from(id) as u32)))
        {
            let mut y = s + SLICE_STEP;
            while y < e - 0.1 {
                ys.push(y);
                y += SLICE_STEP;
            }
        }
    };
    for pf in left_floats {
        push_float_ys(pf, &mut ys);
    }
    for pf in right_floats {
        push_float_ys(pf, &mut ys);
    }
    ys.sort_by(|a, b| a.total_cmp(b));
    ys.dedup_by(|a, b| (*a - *b).abs() <= 0.05);

    for pair in ys.windows(2) {
        let (y0, y1) = (pair[0], pair[1]);
        if y1 <= y0 + 0.01 {
            continue;
        }
        let mut left_bfc = 0.0_f32;
        for pf in left_floats {
            if pf.y + pf.height <= y0 + 0.001 || pf.y >= y1 - 0.001 {
                continue;
            }
            let edge = match pf
                .node_id
                .and_then(|id| shapes.get(&(usize::from(id) as u32)))
            {
                Some(shape) => {
                    match shape.horizontal_span(pf.width, pf.height, y0 - pf.y, y1 - pf.y) {
                        Some((_, max_x)) => pf.x_inset + max_x,
                        None => 0.,
                    }
                }
                None => pf.x_inset + pf.width,
            };
            left_bfc = left_bfc.max(edge);
        }
        let mut right_bfc = 0.0_f32;
        for pf in right_floats {
            if pf.y + pf.height <= y0 + 0.001 || pf.y >= y1 - 0.001 {
                continue;
            }
            let edge = match pf
                .node_id
                .and_then(|id| shapes.get(&(usize::from(id) as u32)))
            {
                Some(shape) => {
                    match shape.horizontal_span(pf.width, pf.height, y0 - pf.y, y1 - pf.y) {
                        Some((min_x, _)) => pf.x_inset + (pf.width - min_x),
                        None => 0.,
                    }
                }
                None => pf.x_inset + pf.width,
            };
            right_bfc = right_bfc.max(edge);
        }
        let left_inset = (left_bfc - cb_left).max(0.);
        let right_inset = (right_bfc - cb_right).max(0.);
        if left_inset <= 0. && right_inset <= 0. {
            continue;
        }
        let band_start = (y0 - content_top).max(0.);
        let band_end = y1 - content_top;
        if let Some(prev) = out.last_mut()
            && (prev.y_end - band_start).abs() <= 0.05
            && (prev.left_inset - left_inset).abs() <= 0.25
            && (prev.right_inset - right_inset).abs() <= 0.25
        {
            prev.y_end = band_end;
            continue;
        }
        out.push(FloatBand {
            y_start: band_start,
            y_end: band_end,
            left_inset,
            right_inset,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circle_and_polygon_shapes_narrow_progressively() {
        let units = Units::new(16., 16., (800., 600.));
        let circle = ShapeOutside::parse(Some("circle(50%)"), Some("0px"), &units).expect("circle");
        // At center y=50 of 100x100 circle, full diameter 0..100.
        let mid = circle.horizontal_span(100., 100., 49., 51.).expect("mid");
        assert!(mid.0 < 1. && mid.1 > 99., "mid span: {mid:?}");
        // Near top y=10..12, narrower chord than center.
        let top = circle.horizontal_span(100., 100., 10., 12.).expect("top");
        assert!(top.1 < mid.1 - 10., "top chord narrower: {top:?}");

        // Right-angled triangle widening from 0 at y=0 to 100 at y=100.
        let tri = ShapeOutside::parse(Some("polygon(0 0, 0 100%, 100% 100%)"), None, &units)
            .expect("tri");
        let hi = tri.horizontal_span(100., 100., 10., 12.).expect("hi");
        let lo = tri.horizontal_span(100., 100., 80., 82.).expect("lo");
        assert!(
            lo.1 > hi.1 + 50.,
            "triangle widens downwards: {hi:?} vs {lo:?}"
        );
    }
}
