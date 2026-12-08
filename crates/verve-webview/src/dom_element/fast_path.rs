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
        if group.is_empty() || !group.iter().all(|c| is_simple_opacity_shape(&c.shape)) {
            return false;
        }
        let has_video = group.iter().any(|c| matches!(c.shape, Shape::Video { .. }));
        if !has_video
            && !group
                .iter()
                .all(|c| command_fits_rounded_gpu(&c.shape, bounds, radii))
        {
            return false;
        }
        let outer = Some(ContentMask {
            bounds: in_window(origin, bounds),
        });
        window.with_content_mask(outer, |window| {
            let adjusted: Vec<Command> = group
                .iter()
                .map(|cmd| Command {
                    clip: cmd.clip,
                    shape: apply_rounded_clip_shape(&cmd.shape, bounds, radii),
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

/// When `inner` sits flush against one full edge of `outer` (e.g. a bottom gradient caption bar
/// inside a rounded video card) and is tall/wide enough to contain those two corners without
/// touching the opposite corners, returns the corner radii it must inherit on the GPU.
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
    None
}

pub(super) fn command_fits_rounded_gpu(shape: &Shape, outer: Rect, radii: [f32; 4]) -> bool {
    match shape {
        Shape::Fill { bounds, .. } => {
            rect_matches(*bounds, outer)
                || rect_inside_rounded_rect(*bounds, outer, radii)
                || edge_strip_radii(*bounds, outer, radii).is_some()
        }
        Shape::Picture { visible, .. } | Shape::Video { visible, .. } => {
            rect_matches(*visible, outer)
                || rect_inside_rounded_rect(*visible, outer, radii)
                || edge_strip_radii(*visible, outer, radii).is_some()
        }
        Shape::Border { bounds, .. } => {
            rect_matches(*bounds, outer) || rect_inside_rounded_rect(*bounds, outer, radii)
        }
        other => other
            .effect_bounds()
            .is_some_and(|b| rect_inside_rounded_rect(b, outer, radii)),
    }
}

fn apply_rounded_clip_shape(shape: &Shape, outer: Rect, radii: [f32; 4]) -> Shape {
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
        } if inherited(*bounds).is_some() => Shape::Fill {
            bounds: *bounds,
            radii: merge(*r, inherited(*bounds).unwrap_or([0.; 4])),
            paint: paint.clone(),
        },
        Shape::Picture {
            bounds,
            visible,
            radii: r,
            image,
            frame,
            alpha,
        } if inherited(*visible).is_some() => Shape::Picture {
            bounds: *bounds,
            visible: *visible,
            radii: merge(*r, inherited(*visible).unwrap_or([0.; 4])),
            image: *image,
            frame: *frame,
            alpha: *alpha,
        },
        Shape::Video {
            bounds,
            visible,
            radii: r,
            node,
            alpha,
        } if inherited(*visible).is_some() => Shape::Video {
            bounds: *bounds,
            visible: *visible,
            radii: merge(*r, inherited(*visible).unwrap_or([0.; 4])),
            node: *node,
            alpha: *alpha,
        },
        Shape::Border {
            bounds,
            radii: r,
            widths,
            color,
            dashed,
        } if rect_matches(*bounds, outer) => Shape::Border {
            bounds: *bounds,
            radii: merge(*r, radii),
            widths: *widths,
            color: *color,
            dashed: *dashed,
        },
        other => other.clone(),
    }
}
