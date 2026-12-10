//! The effect groups of a plan (masks, filters, transforms, blends, backdrop filters, text clips,
//! rounded clips and opacity groups): each drawn by the software painter into a picture the
//! window keeps, unless one of the [GPU fast paths](super::fast_path) can paint its shapes one
//! by one.

use std::sync::Arc;

use gpui::{App, ContentMask, Pixels, Window, point, px};
use verve_dom::Rect;
use verve_layout::{BlendMode, DisplayList, FilterOp, Rgba};

use super::{DomElement, in_window, paint_baked, paint_glyphs};
use crate::effects_bake;
use crate::masked;
use crate::plan::{Command, MaskPlan, Paint, Shape, TextClipPlan};
use crate::screenshot;

impl DomElement {
    /// A mask group: the picture the software painter made of it, and unmasked text fallback when
    /// software glyph rasterization is unavailable.
    pub(super) fn paint_masked(
        &self,
        mask: &MaskPlan,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &App,
    ) {
        let scale = window.scale_factor();
        let seen = masked::device_rect(mask.bounds, scale)
            .map(|(x, y, w, h)| Rect::new(x as f32, y as f32, w as f32, h as f32))
            .map(|r| Rect::new(r.x / scale, r.y / scale, r.width / scale, r.height / scale));
        let baked_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        if seen.is_some_and(|seen| self.shows(seen, None, origin, window)) {
            let baked = self.state.borrow_mut().pictures.masked(
                list,
                (mask, group),
                scale,
                Some(cx.text_system()),
            );
            if let Some(baked) = baked {
                paint_baked(baked, scale, origin, window);
            }
        }
        if !baked_glyphs {
            for command in group {
                if matches!(command.shape, Shape::Glyphs { .. }) {
                    self.paint_command(command, list, origin, window);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_filtered(
        &self,
        bounds: Rect,
        filters: &[FilterOp],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        let margin = screenshot::filter_margin(filters);
        let seen = Rect::new(
            bounds.x - margin,
            bounds.y - margin,
            bounds.width + 2. * margin,
            bounds.height + 2. * margin,
        );
        if !self.shows(seen, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.filtered(
            list,
            (bounds, filters, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_transformed(
        &self,
        matrix: [f32; 6],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if let Some([tx, ty]) = effects_bake::pure_translation(matrix)
            && !group.iter().any(|cmd| {
                matches!(
                    cmd.shape,
                    Shape::BackdropFilter { .. } | Shape::BlendBegin(_) | Shape::TransformBegin(_)
                )
            })
        {
            let shifted_origin = point(origin.x + px(tx), origin.y + px(ty));
            let shifted_view = Rect::new(
                viewport.x - tx,
                viewport.y - ty,
                viewport.width,
                viewport.height,
            );
            if group.iter().all(|cmd| cmd.clip.is_none()) {
                self.paint_commands(group, list, shifted_origin, shifted_view, window, cx);
            } else {
                // `Command.clip` is in untransformed window coordinates; offset it by `(-tx, -ty)`
                // so `in_window(shifted_origin, clip)` restores the exact window clip rectangle.
                let shifted_group: Vec<Command> = group
                    .iter()
                    .map(|cmd| Command {
                        clip: cmd
                            .clip
                            .map(|c| Rect::new(c.x - tx, c.y - ty, c.width, c.height)),
                        shape: cmd.shape.clone(),
                    })
                    .collect();
                self.paint_commands(
                    &shifted_group,
                    list,
                    shifted_origin,
                    shifted_view,
                    window,
                    cx,
                );
            }
            return;
        }
        if self.try_paint_scaled_pictures(matrix, group, list, origin, window) {
            return;
        }
        let Some(raw) = effects_bake::commands_bounds(group) else {
            return;
        };
        let transformed = effects_bake::transform_rect(raw, matrix);
        if !self.shows(transformed, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.transformed(
            list,
            (matrix, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_blended(
        &self,
        prior: &[Command],
        mode: BlendMode,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        let Some(bounds) = effects_bake::commands_bounds(group) else {
            return;
        };
        if !self.shows(bounds, None, origin, window) {
            return;
        }
        let under = effects_bake::backdrop_slice(prior, bounds);
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.blended(
            list,
            (&under, mode, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_backdrop_filter(
        &self,
        prior: &[Command],
        (bounds, radii, filters, clip): (Rect, [f32; 4], &[FilterOp], Option<Rect>),
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if !self.shows(bounds, clip, origin, window) {
            return;
        }
        let margin = screenshot::filter_margin(filters);
        let sample = Rect::new(
            bounds.x - margin,
            bounds.y - margin,
            bounds.width + 2. * margin,
            bounds.height + 2. * margin,
        );
        let under = effects_bake::backdrop_slice(prior, sample);
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.backdrop_filtered(
            list,
            (&under, bounds, radii, filters),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            let mask = clip.map(|c| ContentMask {
                bounds: in_window(origin, c),
            });
            window.with_content_mask(mask, |window| {
                paint_baked(baked, scale, origin, window);
            });
        }
    }

    pub(super) fn paint_text_clip(
        &self,
        plan: &Arc<TextClipPlan>,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &App,
    ) {
        if !self.shows(plan.bounds, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let has_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        if has_glyphs {
            let baked = self.state.borrow_mut().pictures.text_clipped(
                list,
                (plan, group),
                scale,
                Some(cx.text_system()),
            );
            if let Some(baked) = baked {
                paint_baked(baked, scale, origin, window);
                return;
            }
        }
        // Fallback when software glyph rasterization is unavailable: draw glyphs using the
        // primary fill color so transparent text remains visible.
        let fallback_color = primary_fill_color(&plan.fills);
        for cmd in group {
            if let Shape::Glyphs {
                origin: at,
                size,
                color,
                glyphs,
                ..
            } = &cmd.shape
            {
                let effective = if color[3] > 0.004 {
                    *color
                } else {
                    fallback_color.unwrap_or(*color)
                };
                let mask = cmd.clip.map(|clip| ContentMask {
                    bounds: in_window(origin, clip),
                });
                window.with_content_mask(mask, |window| {
                    paint_glyphs(*at, *size, effective, glyphs, origin, window);
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_rounded_clip(
        &self,
        bounds: Rect,
        radii: [f32; 4],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if !self.shows(bounds, None, origin, window) {
            return;
        }
        if self.try_paint_rounded_clip_gpu(bounds, radii, group, list, origin, window) {
            crate::img_diag::with_mut(|d| d.rc_gpu_n += 1);
            return;
        }
        // Live `<video>` containers with complex overlay controls (transforms/sub-clips) must
        // stay on the GPU video texture path instead of baking every 30-60fps video frame in CPU
        // software rasterization.
        if group.iter().any(|c| matches!(c.shape, Shape::Video { .. })) {
            let mut transform_depth = 0usize;
            let adjusted: Vec<Command> = group
                .iter()
                .filter_map(|cmd| {
                    match cmd.shape {
                        Shape::TransformBegin(_) => transform_depth += 1,
                        Shape::TransformEnd => transform_depth = transform_depth.saturating_sub(1),
                        _ => {}
                    }
                    if transform_depth == 0
                        && matches!(
                            cmd.shape,
                            Shape::Video { .. } | Shape::Picture { .. } | Shape::Fill { .. }
                        )
                    {
                        super::fast_path::apply_rounded_clip_shape(&cmd.shape, bounds, radii).map(
                            |shape| Command {
                                clip: cmd.clip,
                                shape,
                            },
                        )
                    } else {
                        Some(cmd.clone())
                    }
                })
                .collect();
            let outer = Some(ContentMask {
                bounds: in_window(origin, bounds),
            });
            window.with_content_mask(outer, |window| {
                self.paint_commands(&adjusted, list, origin, viewport, window, cx);
            });
            crate::img_diag::with_mut(|d| d.rc_gpu_n += 1);
            return;
        }
        let t_rc = crate::img_diag::enabled().then(std::time::Instant::now);
        let scale = window.scale_factor();
        let has_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        let baked = self.state.borrow_mut().pictures.rounded_clipped(
            list,
            (bounds, radii, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
        if let Some(t) = t_rc {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            crate::img_diag::with_mut(|d| {
                d.rc_cpu_n += 1;
                d.rc_cpu_ms += ms;
                if d.rc_sample.is_none() {
                    d.rc_sample = Some(super::fast_path::describe_rounded_clip_fallback(
                        bounds, radii, group,
                    ));
                }
            });
        }
        if !has_glyphs {
            let mask = Some(ContentMask {
                bounds: in_window(origin, bounds),
            });
            window.with_content_mask(mask, |window| {
                for command in group {
                    if matches!(command.shape, Shape::Glyphs { .. }) {
                        self.paint_command(command, list, origin, window);
                    }
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_opacity_group(
        &self,
        alpha: f32,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if alpha <= 0.001 {
            return;
        }
        if alpha >= 0.999 {
            self.paint_commands(group, list, origin, viewport, window, cx);
            return;
        }
        let Some(bounds) = effects_bake::commands_bounds(group) else {
            return;
        };
        if !self.shows(bounds, None, origin, window) {
            return;
        }
        if self.try_paint_opacity_gpu(alpha, group, list, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let has_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        let baked = self.state.borrow_mut().pictures.opacity_group(
            list,
            (alpha, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
        if !has_glyphs {
            for command in group {
                if let Shape::Glyphs {
                    origin: at,
                    size,
                    color,
                    glyphs,
                    ..
                } = &command.shape
                {
                    let faded = [color[0], color[1], color[2], color[3] * alpha];
                    let mask = command.clip.map(|clip| ContentMask {
                        bounds: in_window(origin, clip),
                    });
                    window.with_content_mask(mask, |window| {
                        paint_glyphs(*at, *size, faded, glyphs, origin, window);
                    });
                }
            }
        }
    }
}

fn primary_fill_color(fills: &[Command]) -> Option<Rgba> {
    fills.iter().find_map(|cmd| match &cmd.shape {
        Shape::Fill { paint, .. } | Shape::EllipticalFill { paint, .. } => match paint {
            Paint::Solid(c) => Some(*c),
            Paint::Linear { from, .. } => Some(from.0),
            Paint::Raster { .. } => None,
        },
        _ => None,
    })
}
