//! The GPU fast paths of effect groups: a group whose shapes the GPU can paint one by one (plain
//! pictures under a scale, an opacity group of disjoint shapes, a rounded clip its shapes fit or
//! take the corners of) is painted so, instead of being baked into a picture.

use gpui::{ContentMask, Pixels, Window};
use verve_dom::Rect;
use verve_layout::DisplayList;

use super::{DomElement, corners, in_window};
use crate::plan::gpu::{commands_pairwise_disjoint, is_simple_opacity_shape, scale_shape_alpha};
use crate::plan::rounded::command_fits_rounded_gpu;
pub(super) use crate::plan::rounded::{apply_rounded_clip_shape, describe_rounded_clip_fallback};
use crate::plan::{Command, Shape, flatten_gpu_group, paint_steps};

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
        let Some(flat) = flatten_gpu_group(group) else {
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
            for step in paint_steps(&adjusted) {
                self.paint_plain_step(step.commands, list, origin, window);
            }
        });
        true
    }
}
