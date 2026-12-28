//! 对只支持原语圆角的后端，判断子图形能否直接继承容器裁剪。
use super::gpu::is_simple_opacity_shape;
use super::{Command, Paint, Shape, flatten_gpu_group};
use verve_dom::Rect;

fn rect_matches(a: Rect, b: Rect) -> bool {
    const EPS: f32 = 0.75;
    (a.x - b.x).abs() <= EPS
        && (a.y - b.y).abs() <= EPS
        && (a.width - b.width).abs() <= EPS
        && (a.height - b.height).abs() <= EPS
}

fn point_in_rounded_rect(px: f32, py: f32, r: Rect, radii: [f32; 4]) -> bool {
    let (x0, y0, x1, y1) = (r.x, r.y, r.x + r.width, r.y + r.height);
    if px < x0 - 0.5 || px > x1 + 0.5 || py < y0 - 0.5 || py > y1 + 0.5 {
        return false;
    }
    let checks = [
        (
            radii[0],
            x0 + radii[0],
            y0 + radii[0],
            px < x0 + radii[0] && py < y0 + radii[0],
        ),
        (
            radii[1],
            x1 - radii[1],
            y0 + radii[1],
            px > x1 - radii[1] && py < y0 + radii[1],
        ),
        (
            radii[2],
            x1 - radii[2],
            y1 - radii[2],
            px > x1 - radii[2] && py > y1 - radii[2],
        ),
        (
            radii[3],
            x0 + radii[3],
            y1 - radii[3],
            px < x0 + radii[3] && py > y1 - radii[3],
        ),
    ];
    for (rad, cx, cy, in_corner) in checks {
        if rad > 0. && in_corner {
            let dx = px - cx;
            let dy = py - cy;
            if dx * dx + dy * dy > (rad + 0.5) * (rad + 0.5) {
                return false;
            }
        }
    }
    true
}

fn rect_inside_rounded_rect(inner: Rect, outer: Rect, radii: [f32; 4]) -> bool {
    let (x0, y0, x1, y1) = (
        inner.x,
        inner.y,
        inner.x + inner.width,
        inner.y + inner.height,
    );
    point_in_rounded_rect(x0, y0, outer, radii)
        && point_in_rounded_rect(x1, y0, outer, radii)
        && point_in_rounded_rect(x1, y1, outer, radii)
        && point_in_rounded_rect(x0, y1, outer, radii)
}

/// When `inner` sits flush against one full edge (e.g. a bottom gradient caption bar) or a single
/// corner of `outer` (e.g. an offset overlay clipped to the bottom-right corner) and is wide/tall
/// enough to contain the touched corner(s) without intersecting any other corner arc, returns the
/// corner radii it must inherit on the GPU.
pub(crate) fn edge_strip_radii(inner: Rect, outer: Rect, radii: [f32; 4]) -> Option<[f32; 4]> {
    const EPS: f32 = 0.75;
    let (ix0, iy0, ix1, iy1) = (
        inner.x,
        inner.y,
        inner.x + inner.width,
        inner.y + inner.height,
    );
    let (ox0, oy0, ox1, oy1) = (
        outer.x,
        outer.y,
        outer.x + outer.width,
        outer.y + outer.height,
    );
    if ix0 < ox0 - EPS || iy0 < oy0 - EPS || ix1 > ox1 + EPS || iy1 > oy1 + EPS {
        return None;
    }
    let flush_l = (ix0 - ox0).abs() <= EPS;
    let flush_r = (ix1 - ox1).abs() <= EPS;
    let flush_t = (iy0 - oy0).abs() <= EPS;
    let flush_b = (iy1 - oy1).abs() <= EPS;
    let top_r = radii[0].max(radii[1]);
    let bot_r = radii[2].max(radii[3]);
    let left_r = radii[0].max(radii[3]);
    let right_r = radii[1].max(radii[2]);
    if flush_l && flush_r && flush_b && iy0 >= oy0 + top_r - 0.5 && inner.height >= bot_r - 0.5 {
        return Some([0., 0., radii[2], radii[3]]);
    }
    if flush_l && flush_r && flush_t && iy1 <= oy1 - bot_r + 0.5 && inner.height >= top_r - 0.5 {
        return Some([radii[0], radii[1], 0., 0.]);
    }
    if flush_t && flush_b && flush_l && ix1 <= ox1 - right_r + 0.5 && inner.width >= left_r - 0.5 {
        return Some([radii[0], 0., 0., radii[3]]);
    }
    if flush_t && flush_b && flush_r && ix0 >= ox0 + left_r - 0.5 && inner.width >= right_r - 0.5 {
        return Some([0., radii[1], radii[2], 0.]);
    }
    // Single-corner flush rectangles: touch exactly one corner arc and stay clear of the other three.
    if flush_l
        && flush_t
        && ix1 <= ox1 - right_r + 0.5
        && iy1 <= oy1 - bot_r + 0.5
        && inner.width >= radii[0] - 0.5
        && inner.height >= radii[0] - 0.5
    {
        return Some([radii[0], 0., 0., 0.]);
    }
    if flush_r
        && flush_t
        && ix0 >= ox0 + left_r - 0.5
        && iy1 <= oy1 - bot_r + 0.5
        && inner.width >= radii[1] - 0.5
        && inner.height >= radii[1] - 0.5
    {
        return Some([0., radii[1], 0., 0.]);
    }
    if flush_r
        && flush_b
        && ix0 >= ox0 + left_r - 0.5
        && iy0 >= oy0 + top_r - 0.5
        && inner.width >= radii[2] - 0.5
        && inner.height >= radii[2] - 0.5
    {
        return Some([0., 0., radii[2], 0.]);
    }
    if flush_l
        && flush_b
        && ix1 <= ox1 - right_r + 0.5
        && iy0 >= oy0 + top_r - 0.5
        && inner.width >= radii[3] - 0.5
        && inner.height >= radii[3] - 0.5
    {
        return Some([0., 0., 0., radii[3]]);
    }
    None
}

fn rect_fits_rounded_gpu(rect: Rect, outer: Rect, radii: [f32; 4]) -> bool {
    rect_matches(rect, outer)
        || rect_inside_rounded_rect(rect, outer, radii)
        || edge_strip_radii(rect, outer, radii).is_some()
}

fn non_empty_intersection(a: Rect, b: Rect) -> Option<Rect> {
    a.intersection(&b).filter(|r| r.width > 0. && r.height > 0.)
}

pub(crate) fn command_fits_rounded_gpu(shape: &Shape, outer: Rect, radii: [f32; 4]) -> bool {
    match shape {
        Shape::Fill {
            bounds,
            radii: r,
            paint,
        } => {
            if matches!(paint, Paint::Solid(_)) && *r == [0.; 4] {
                non_empty_intersection(*bounds, outer)
                    .is_none_or(|clipped| rect_fits_rounded_gpu(clipped, outer, radii))
            } else {
                rect_fits_rounded_gpu(*bounds, outer, radii)
            }
        }
        Shape::Picture { visible, .. } | Shape::Video { visible, .. } => {
            non_empty_intersection(*visible, outer)
                .is_none_or(|clipped| rect_fits_rounded_gpu(clipped, outer, radii))
        }
        Shape::Border { bounds, .. } => {
            rect_matches(*bounds, outer) || rect_inside_rounded_rect(*bounds, outer, radii)
        }
        other => other.effect_bounds().is_some_and(|b| {
            non_empty_intersection(b, outer)
                .is_none_or(|clipped| rect_inside_rounded_rect(clipped, outer, radii))
        }),
    }
}

pub(crate) fn apply_rounded_clip_shape(
    shape: &Shape,
    outer: Rect,
    radii: [f32; 4],
) -> Option<Shape> {
    let inherited = |rect: Rect| -> Option<[f32; 4]> {
        if rect_matches(rect, outer) {
            Some(radii)
        } else {
            edge_strip_radii(rect, outer, radii)
        }
    };
    let merge = |r: [f32; 4], extra: [f32; 4]| [0, 1, 2, 3].map(|i| r[i].max(extra[i]));
    match shape {
        Shape::Fill {
            bounds,
            radii: r,
            paint,
        } => {
            let can_clip = matches!(paint, Paint::Solid(_)) && *r == [0.; 4];
            let target = if can_clip {
                non_empty_intersection(*bounds, outer)?
            } else {
                *bounds
            };
            let next_radii = inherited(target).map_or(*r, |extra| merge(*r, extra));
            Some(Shape::Fill {
                bounds: target,
                radii: next_radii,
                paint: paint.clone(),
            })
        }
        Shape::Picture {
            bounds,
            visible,
            radii: r,
            image,
            frame,
            alpha,
        } => {
            let clipped_visible = non_empty_intersection(*visible, outer)?;
            let next_radii = inherited(clipped_visible).map_or(*r, |extra| merge(*r, extra));
            Some(Shape::Picture {
                bounds: *bounds,
                visible: clipped_visible,
                radii: next_radii,
                image: *image,
                frame: *frame,
                alpha: *alpha,
            })
        }
        Shape::Video {
            bounds,
            visible,
            radii: r,
            node,
            alpha,
        } => {
            let clipped_visible = non_empty_intersection(*visible, outer)?;
            let next_radii = inherited(clipped_visible).map_or(*r, |extra| merge(*r, extra));
            Some(Shape::Video {
                bounds: *bounds,
                visible: clipped_visible,
                radii: next_radii,
                node: *node,
                alpha: *alpha,
            })
        }
        Shape::Border {
            bounds,
            radii: r,
            widths,
            color,
            dashed,
        } if rect_matches(*bounds, outer) => Some(Shape::Border {
            bounds: *bounds,
            radii: merge(*r, radii),
            widths: *widths,
            color: *color,
            dashed: *dashed,
        }),
        other => Some(other.clone()),
    }
}

/// Concise reason why a `RoundedClipBegin` group fell back from the GPU fast path to CPU baking.
pub(crate) fn describe_rounded_clip_fallback(
    outer: Rect,
    radii: [f32; 4],
    group: &[Command],
) -> String {
    let Some(flat) = flatten_gpu_group(group) else {
        let first_bad = group
            .iter()
            .find(|c| !is_simple_opacity_shape(&c.shape))
            .map(|c| match &c.shape {
                Shape::OpacityBegin(a) => format!("OpacityBegin({a:.2})"),
                Shape::RoundedClipBegin { .. } => "NestedRoundedClip".to_owned(),
                Shape::TransformBegin(_) => "Transform".to_owned(),
                Shape::FilterBegin { .. } => "Filter".to_owned(),
                Shape::MaskBegin(_) => "Mask".to_owned(),
                Shape::BlendBegin(_) => "Blend".to_owned(),
                Shape::BackdropFilter { .. } => "BackdropFilter".to_owned(),
                Shape::Shadow { .. } => "Shadow".to_owned(),
                Shape::StyledBorder { .. } => "StyledBorder".to_owned(),
                Shape::EllipticalFill { .. } => "EllipticalFill".to_owned(),
                other => format!("{other:?}").chars().take(24).collect(),
            })
            .unwrap_or_else(|| "flatten".to_owned());
        return format!(
            "unflat({first_bad},len={},box={}x{})",
            group.len(),
            outer.width as i32,
            outer.height as i32
        );
    };
    if let Some(bad) = flat
        .iter()
        .find(|c| !command_fits_rounded_gpu(&c.shape, outer, radii))
    {
        let b = bad.shape.effect_bounds().unwrap_or(outer);
        return format!(
            "unfit(box={}x{},child={}x{}@{:.0},{:.0},r={:.0})",
            outer.width as i32,
            outer.height as i32,
            b.width as i32,
            b.height as i32,
            b.x - outer.x,
            b.y - outer.y,
            radii[0].max(radii[1]).max(radii[2]).max(radii[3]),
        );
    }
    format!("other(len={})", group.len())
}
