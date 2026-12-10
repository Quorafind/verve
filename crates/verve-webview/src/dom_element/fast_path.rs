//! The GPU fast paths of effect groups: a group whose shapes the GPU can paint one by one (plain
//! pictures under a scale, an opacity group of disjoint shapes, a rounded clip its shapes fit or
//! take the corners of) is painted so, instead of being baked into a picture.

use gpui::{ContentMask, Pixels, Window};
use verve_dom::Rect;
use verve_layout::{DisplayList, Rgba};

use super::{DomElement, corners, in_window};
use crate::plan::{Command, Paint, Shape};

impl DomElement {
    /// Fast GPU path for axis-aligned positive scale + translate over plain pictures (e.g.
    /// zoomed SVG maps and images): avoids CPU offscreen software baking on every zoom frame
    /// while keeping the underlying vector rasterization size stable.
    pub(super) fn try_paint_scaled_pictures(
        &self,
        matrix: [f32; 6],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> bool {
        if matrix[1].abs() >= 1e-4
            || matrix[2].abs() >= 1e-4
            || matrix[0] <= 0.
            || matrix[3] <= 0.
            || group.is_empty()
            || !group
                .iter()
                .all(|cmd| matches!(cmd.shape, Shape::Picture { .. }))
        {
            return false;
        }
        let [sx, _, _, sy, tx, ty] = matrix;
        let map = |r: Rect| Rect::new(r.x * sx + tx, r.y * sy + ty, r.width * sx, r.height * sy);
        let scale = window.scale_factor();
        for cmd in group {
            if let Shape::Picture {
                bounds,
                visible,
                radii,
                image,
                frame,
                alpha,
            } = &cmd.shape
            {
                let (dst_bounds, dst_visible) = (map(*bounds), map(*visible));
                if !self.shows(dst_visible, cmd.clip, origin, window) {
                    continue;
                }
                let raster_pixels = [bounds.width * scale, bounds.height * scale];
                let Some(picture) = self.state.borrow_mut().pictures.page(
                    *image,
                    *frame as usize,
                    *alpha,
                    &list.vectors,
                    raster_pixels,
                ) else {
                    continue;
                };
                let scaled_radii = radii.map(|r| r * sx.min(sy));
                let mask = cmd.clip.map(|clip| ContentMask {
                    bounds: in_window(origin, clip),
                });
                window.with_content_mask(mask, |window| {
                    let _ = window.paint_image(
                        in_window(origin, dst_visible),
                        in_window(origin, dst_bounds),
                        corners(scaled_radii),
                        picture,
                        0,
                        false,
                    );
                });
            }
        }
        true
    }

    /// Hardware fast path for `OpacityBegin(alpha)` when commands are atomic and either single or
    /// pairwise disjoint (so per-primitive alpha modulation is pixel-identical to isolated group
    /// compositing without CPU software rasterization or atlas uploads).
    pub(super) fn try_paint_opacity_gpu(
        &self,
        alpha: f32,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> bool {
        if group.is_empty() || group.len() > 32 {
            return false;
        }
        if !group.iter().all(|c| is_simple_opacity_shape(&c.shape)) {
            return false;
        }
        if group.len() > 1 && !commands_pairwise_disjoint(group) {
            return false;
        }
        for cmd in group {
            let scaled = Command {
                clip: cmd.clip,
                shape: scale_shape_alpha(&cmd.shape, alpha),
            };
            self.paint_command(&scaled, list, origin, window);
        }
        true
    }

    /// Hardware fast path for `RoundedClipBegin` when every child primitive either matches the
    /// container's rounded box (inheriting its `corner_radii` natively on the GPU) or lies inside
    /// the rounded interior, plus live `<video>` containers so dynamic video frames never drop to
    /// per-frame CPU `tiny-skia` software rasterization.
    pub(super) fn try_paint_rounded_clip_gpu(
        &self,
        bounds: Rect,
        radii: [f32; 4],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> bool {
        if group.is_empty() {
            return false;
        }
        let Some(flat) = flatten_rounded_clip_group(group) else {
            return false;
        };
        if flat.is_empty() {
            return true;
        }
        let has_video = flat.iter().any(|c| matches!(c.shape, Shape::Video { .. }));
        if !has_video
            && !flat
                .iter()
                .all(|c| command_fits_rounded_gpu(&c.shape, bounds, radii))
        {
            return false;
        }
        let outer = Some(ContentMask {
            bounds: in_window(origin, bounds),
        });
        window.with_content_mask(outer, |window| {
            let adjusted: Vec<Command> = flat
                .iter()
                .filter_map(|cmd| {
                    apply_rounded_clip_shape(&cmd.shape, bounds, radii).map(|shape| Command {
                        clip: cmd.clip,
                        shape,
                    })
                })
                .collect();
            let mut at = 0;
            while at < adjusted.len() {
                at += self.paint_plain_step(&adjusted, at, list, origin, window);
            }
        });
        true
    }
}

/// Flattens a `RoundedClipBegin` body into simple GPU-paintable primitives by discarding
/// invisible `OpacityBegin(<= 0.001)` hover/overlay layers, unwrapping `OpacityBegin(>= 0.999)`
/// shells, folding GPU-safe single or pairwise-disjoint opacity groups, and applying pure 2D
/// translations or axis-aligned positive scales on simple shapes.
pub(super) fn flatten_rounded_clip_group(group: &[Command]) -> Option<Vec<Command>> {
    let mut out = Vec::with_capacity(group.len());
    let mut at = 0;
    while at < group.len() {
        match &group[at].shape {
            Shape::OpacityBegin(alpha) => {
                let len = crate::masked::opacity_group_len(&group[at..]);
                let inner = &group[at + 1..at + len];
                at += len + 1;
                if *alpha <= 0.001 {
                    continue;
                }
                if *alpha >= 0.999 {
                    let sub = flatten_rounded_clip_group(inner)?;
                    out.extend(sub);
                    continue;
                }
                let sub = flatten_rounded_clip_group(inner)?;
                if sub.is_empty() {
                    continue;
                }
                if sub.len() > 32 || (sub.len() > 1 && !commands_pairwise_disjoint(&sub)) {
                    return None;
                }
                for cmd in sub {
                    out.push(Command {
                        clip: cmd.clip,
                        shape: scale_shape_alpha(&cmd.shape, *alpha),
                    });
                }
            }
            Shape::TransformBegin(matrix) => {
                let len = crate::masked::transform_group_len(&group[at..]);
                let inner = &group[at + 1..at + len];
                at += len + 1;
                let sub = flatten_rounded_clip_group(inner)?;
                if sub.is_empty() {
                    continue;
                }
                if let Some([tx, ty]) = crate::effects_bake::pure_translation(*matrix) {
                    for cmd in sub {
                        out.push(Command {
                            clip: cmd.clip,
                            shape: translate_shape(&cmd.shape, tx, ty)?,
                        });
                    }
                    continue;
                }
                let [sx, b, c, sy, tx, ty] = *matrix;
                if b.abs() >= 1e-4 || c.abs() >= 1e-4 || sx < 0. || sy < 0. {
                    return None;
                }
                if sx <= 1e-4 || sy <= 1e-4 {
                    continue;
                }
                for cmd in sub {
                    out.push(Command {
                        clip: cmd.clip,
                        shape: scale_translate_shape(&cmd.shape, (sx, sy), (tx, ty))?,
                    });
                }
            }
            shape if is_simple_opacity_shape(shape) => {
                out.push(group[at].clone());
                at += 1;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn translate_rect(r: Rect, tx: f32, ty: f32) -> Rect {
    Rect::new(r.x + tx, r.y + ty, r.width, r.height)
}

fn translate_shape(shape: &Shape, tx: f32, ty: f32) -> Option<Shape> {
    let mut out = shape.clone();
    match &mut out {
        Shape::Fill { bounds, .. }
        | Shape::Border { bounds, .. }
        | Shape::Decoration { bounds, .. }
        | Shape::Caret { bounds, .. } => *bounds = translate_rect(*bounds, tx, ty),
        Shape::Picture {
            bounds, visible, ..
        }
        | Shape::Video {
            bounds, visible, ..
        } => {
            *bounds = translate_rect(*bounds, tx, ty);
            *visible = translate_rect(*visible, tx, ty);
        }
        Shape::Glyphs { origin, bounds, .. } => {
            origin[0] += tx;
            origin[1] += ty;
            *bounds = translate_rect(*bounds, tx, ty);
        }
        _ => return None,
    }
    Some(out)
}

fn scale_translate_rect(r: Rect, (sx, sy): (f32, f32), (tx, ty): (f32, f32)) -> Rect {
    Rect::new(r.x * sx + tx, r.y * sy + ty, r.width * sx, r.height * sy)
}

fn scale_translate_shape(
    shape: &Shape,
    (sx, sy): (f32, f32),
    (tx, ty): (f32, f32),
) -> Option<Shape> {
    let uniform = (sx - sy).abs() <= 1e-3;
    let map_radii = |radii: [f32; 4]| -> Option<[f32; 4]> {
        if radii == [0.; 4] {
            Some([0.; 4])
        } else if uniform {
            Some(radii.map(|r| r * sx))
        } else {
            None
        }
    };
    match shape {
        Shape::Fill {
            bounds,
            radii,
            paint: Paint::Solid(color),
        } => Some(Shape::Fill {
            bounds: scale_translate_rect(*bounds, (sx, sy), (tx, ty)),
            radii: map_radii(*radii)?,
            paint: Paint::Solid(*color),
        }),
        Shape::Picture {
            bounds,
            visible,
            radii,
            image,
            frame,
            alpha,
        } => Some(Shape::Picture {
            bounds: scale_translate_rect(*bounds, (sx, sy), (tx, ty)),
            visible: scale_translate_rect(*visible, (sx, sy), (tx, ty)),
            radii: map_radii(*radii)?,
            image: *image,
            frame: *frame,
            alpha: *alpha,
        }),
        Shape::Video {
            bounds,
            visible,
            radii,
            node,
            alpha,
        } => Some(Shape::Video {
            bounds: scale_translate_rect(*bounds, (sx, sy), (tx, ty)),
            visible: scale_translate_rect(*visible, (sx, sy), (tx, ty)),
            radii: map_radii(*radii)?,
            node: *node,
            alpha: *alpha,
        }),
        _ => None,
    }
}

fn is_simple_opacity_shape(shape: &Shape) -> bool {
    matches!(
        shape,
        Shape::Fill { .. }
            | Shape::Border { .. }
            | Shape::Glyphs { .. }
            | Shape::Decoration { .. }
            | Shape::Picture { .. }
            | Shape::Video { .. }
            | Shape::Caret { .. }
    )
}

pub(super) fn commands_pairwise_disjoint(group: &[Command]) -> bool {
    let mut boxes: Vec<Rect> = Vec::with_capacity(group.len());
    for cmd in group {
        let Some(mut rect) = cmd.shape.effect_bounds() else {
            return false;
        };
        if let Some(clip) = cmd.clip {
            let Some(inter) = rect.intersection(&clip) else {
                continue;
            };
            rect = inter;
        }
        if boxes.iter().any(|prev| prev.intersection(&rect).is_some()) {
            return false;
        }
        boxes.push(rect);
    }
    true
}

fn scale_rgba(c: Rgba, alpha: f32) -> Rgba {
    [c[0], c[1], c[2], (c[3] * alpha).clamp(0., 1.)]
}

fn scale_shape_alpha(shape: &Shape, alpha: f32) -> Shape {
    let mut out = shape.clone();
    match &mut out {
        Shape::Fill { paint, .. } => match paint {
            Paint::Solid(c) => *c = scale_rgba(*c, alpha),
            Paint::Linear { from, to, .. } => {
                from.0 = scale_rgba(from.0, alpha);
                to.0 = scale_rgba(to.0, alpha);
            }
            Paint::Raster { alpha: a, .. } => *a = (*a * alpha).clamp(0., 1.),
        },
        Shape::Border { color, .. }
        | Shape::Glyphs { color, .. }
        | Shape::Decoration { color, .. }
        | Shape::Caret { color, .. } => *color = scale_rgba(*color, alpha),
        Shape::Picture { alpha: a, .. } | Shape::Video { alpha: a, .. } => {
            *a = (*a * alpha).clamp(0., 1.);
        }
        _ => {}
    }
    out
}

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
pub(super) fn edge_strip_radii(inner: Rect, outer: Rect, radii: [f32; 4]) -> Option<[f32; 4]> {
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

pub(super) fn command_fits_rounded_gpu(shape: &Shape, outer: Rect, radii: [f32; 4]) -> bool {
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

pub(super) fn apply_rounded_clip_shape(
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
pub(super) fn describe_rounded_clip_fallback(
    outer: Rect,
    radii: [f32; 4],
    group: &[Command],
) -> String {
    let Some(flat) = flatten_rounded_clip_group(group) else {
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
