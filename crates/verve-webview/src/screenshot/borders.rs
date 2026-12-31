//! The borders a plain fill does not draw: styled ones (mitered colours, `double`, `groove`,
//! `ridge`, `inset`, `outset`, `dotted`, `dashed`) and the nine slices of a `border-image`.

use std::sync::Arc;

use tiny_skia::{
    FillRule, FilterQuality, LineCap, Mask, Paint, PathBuilder, Pattern, Pixmap, PixmapPaint,
    SpreadMode, Stroke, StrokeDash, Transform,
};
use verve_dom::Rect;
use verve_layout::{BorderImageRepeat, BorderLine, Rgba};

use super::Painter;
use super::skia::{ring, rounded, solid};
use crate::masked;
use crate::plan::Paint as Fill;

fn tile_extent(mode: BorderImageRepeat, available: f32, natural: f32) -> f32 {
    match mode {
        BorderImageRepeat::Stretch => available,
        BorderImageRepeat::Round if natural > 0. => {
            available / (available / natural).round().max(1.)
        }
        _ => natural,
    }
}

fn tile_spacing(mode: BorderImageRepeat, available: f32, tile: f32) -> (usize, f32) {
    let count = if mode == BorderImageRepeat::Space && tile > 0. {
        (available / tile).floor().max(1.) as usize
    } else {
        (available / tile.max(1.)).ceil().max(1.) as usize
    };
    let gap = if count > 1 && mode == BorderImageRepeat::Space {
        (available - tile * count as f32).max(0.) / (count as f32 - 1.)
    } else {
        0.
    };
    (count, gap)
}

impl<'a> Painter<'a> {
    /// Renders a complex CSS border: mitered multi-color / CSS triangles, rounded multi-color,
    /// true double-ring 3D (`groove`/`ridge`), `inset`/`outset`, and `dotted`/`dashed` strokes.
    pub(super) fn draw_styled_border(
        &mut self,
        bounds: Rect,
        radii: [f32; 4],
        widths: [f32; 4],
        colors: [Rgba; 4],
        styles: [BorderLine; 4],
        mask: Option<&Mask>,
    ) {
        let all_dashed_or_dotted = (0..4).all(|s| {
            widths[s] <= 0.
                || colors[s][3] <= 0.
                || matches!(styles[s], BorderLine::Dashed | BorderLine::Dotted)
        });
        if all_dashed_or_dotted {
            self.stroke_patterned_border(bounds, radii, widths, colors, styles, mask);
            return;
        }
        let has_groove_or_ridge = (0..4).any(|s| {
            widths[s] >= 2.
                && colors[s][3] > 0.
                && matches!(styles[s], BorderLine::Groove | BorderLine::Ridge)
        });
        if has_groove_or_ridge {
            let outer_w = widths.map(|w| {
                if w > 0. {
                    (w * 0.5).floor().max(1.)
                } else {
                    0.
                }
            });
            let inner_w = [0, 1, 2, 3].map(|s| (widths[s] - outer_w[s]).max(0.));
            let outer_colors = [0, 1, 2, 3].map(|s| bevel_color(colors[s], styles[s], s, true));
            let inner_colors = [0, 1, 2, 3].map(|s| bevel_color(colors[s], styles[s], s, false));
            self.fill_mitered_ring(bounds, radii, outer_w, outer_colors, mask);
            let inner_bounds = Rect::new(
                bounds.x + outer_w[3],
                bounds.y + outer_w[0],
                (bounds.width - outer_w[3] - outer_w[1]).max(0.),
                (bounds.height - outer_w[0] - outer_w[2]).max(0.),
            );
            let inner_radii = inset_radii(radii, outer_w);
            self.fill_mitered_ring(inner_bounds, inner_radii, inner_w, inner_colors, mask);
            return;
        }
        let shaded = [0, 1, 2, 3].map(|s| bevel_color(colors[s], styles[s], s, true));
        self.fill_mitered_ring(bounds, radii, widths, shaded, mask);
    }

    fn fill_mitered_ring(
        &mut self,
        bounds: Rect,
        radii: [f32; 4],
        widths: [f32; 4],
        colors: [Rgba; 4],
        mask: Option<&Mask>,
    ) {
        let Some((left, top, width, height)) = masked::device_rect(bounds, 1.) else {
            return;
        };
        let local = Rect::new(
            bounds.x - left as f32,
            bounds.y - top as f32,
            bounds.width,
            bounds.height,
        );
        let Some(mut layer) = Pixmap::new(width, height) else {
            return;
        };
        let [wt, wr, wb, wl] = widths;
        let (x0, y0, x1, y1) = (
            local.x,
            local.y,
            local.x + local.width,
            local.y + local.height,
        );
        let (ix0, iy0) = ((x0 + wl).min(x1), (y0 + wt).min(y1));
        let (ix1, iy1) = ((x1 - wr).max(ix0), (y1 - wb).max(iy0));
        let quads = [
            [(x0, y0), (x1, y0), (ix1, iy0), (ix0, iy0)],
            [(x1, y0), (x1, y1), (ix1, iy1), (ix1, iy0)],
            [(x1, y1), (x0, y1), (ix0, iy1), (ix1, iy1)],
            [(x0, y1), (x0, y0), (ix0, iy0), (ix0, iy1)],
        ];
        for (side, pts) in quads.iter().enumerate() {
            if widths[side] <= 0. || colors[side][3] <= 0. {
                continue;
            }
            let mut pb = PathBuilder::new();
            pb.move_to(pts[0].0, pts[0].1);
            for &(px, py) in &pts[1..] {
                pb.line_to(px, py);
            }
            pb.close();
            if let Some(path) = pb.finish() {
                layer.fill_path(
                    &path,
                    &solid(colors[side]),
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
        }
        // Clip mitered trapezoids to the rounded ring (or rounded outer box when inner is empty,
        // e.g. CSS triangles).
        let clip_path = if ix1 > ix0 && iy1 > iy0 {
            ring(local, radii, widths)
        } else {
            rounded(local, radii)
        };
        if let Some(clip_path) = clip_path
            && let Some(mut ring_mask) = Mask::new(width, height)
        {
            ring_mask.fill_path(&clip_path, FillRule::EvenOdd, true, Transform::identity());
            let (pixels, _) = layer.data_mut().as_chunks_mut::<4>();
            for (dst, &cov) in pixels.iter_mut().zip(ring_mask.data()) {
                let c = u16::from(cov);
                for byte in dst {
                    *byte = ((u16::from(*byte) * c + 127) / 255) as u8;
                }
            }
        }
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            layer.as_ref(),
            &paint,
            self.current_transform(),
            mask,
        );
    }

    fn stroke_patterned_border(
        &mut self,
        bounds: Rect,
        radii: [f32; 4],
        widths: [f32; 4],
        colors: [Rgba; 4],
        styles: [BorderLine; 4],
        mask: Option<&Mask>,
    ) {
        let xf = self.current_transform();
        let blend = self.current_blend();
        let uniform = widths[0] > 0.
            && widths.iter().all(|&w| (w - widths[0]).abs() < 0.01)
            && colors.iter().all(|&c| c == colors[0])
            && styles.iter().all(|&s| s == styles[0]);
        if uniform {
            let w = widths[0];
            let mid = Rect::new(
                bounds.x + w * 0.5,
                bounds.y + w * 0.5,
                (bounds.width - w).max(0.),
                (bounds.height - w).max(0.),
            );
            let mid_r = radii.map(|r| (r - w * 0.5).max(0.));
            if let Some(path) = rounded(mid, mid_r) {
                let stroke = border_stroke(w, styles[0] == BorderLine::Dotted);
                let mut paint = solid(colors[0]);
                paint.blend_mode = blend;
                self.picture.stroke_path(&path, &paint, &stroke, xf, mask);
            }
            return;
        }
        let [wt, wr, wb, wl] = widths;
        let segs = [
            (
                bounds.x,
                bounds.y + wt * 0.5,
                bounds.x + bounds.width,
                bounds.y + wt * 0.5,
            ),
            (
                bounds.x + bounds.width - wr * 0.5,
                bounds.y,
                bounds.x + bounds.width - wr * 0.5,
                bounds.y + bounds.height,
            ),
            (
                bounds.x + bounds.width,
                bounds.y + bounds.height - wb * 0.5,
                bounds.x,
                bounds.y + bounds.height - wb * 0.5,
            ),
            (
                bounds.x + wl * 0.5,
                bounds.y + bounds.height,
                bounds.x + wl * 0.5,
                bounds.y,
            ),
        ];
        for (side, (x0, y0, x1, y1)) in segs.into_iter().enumerate() {
            if widths[side] <= 0. || colors[side][3] <= 0. {
                continue;
            }
            let mut pb = PathBuilder::new();
            pb.move_to(x0, y0);
            pb.line_to(x1, y1);
            if let Some(path) = pb.finish() {
                let stroke = border_stroke(widths[side], styles[side] == BorderLine::Dotted);
                let mut paint = solid(colors[side]);
                paint.blend_mode = blend;
                self.picture.stroke_path(&path, &paint, &stroke, xf, mask);
            }
        }
    }

    /// Renders a CSS `border-image` using true 9-slice decomposition (`slice` -> 4 corners + 4 edges
    /// + optional center when `fill_center` is set, honoring `border-image-repeat`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_border_image(
        &mut self,
        bounds: Rect,
        widths: [f32; 4],
        paint: &Fill,
        slice: [f32; 4],
        fill_center: bool,
        repeat: [verve_layout::BorderImageRepeat; 2],
        mask: Option<&Mask>,
    ) {
        let Some(src) = self.border_image_source(bounds, paint) else {
            return;
        };
        let (sw, sh) = (src.width() as f32, src.height() as f32);
        let [st, sr, sb, sl] = [
            slice[0].clamp(0., 1.) * sh,
            slice[1].clamp(0., 1.) * sw,
            slice[2].clamp(0., 1.) * sh,
            slice[3].clamp(0., 1.) * sw,
        ];
        let [wt, wr, wb, wl] = widths;
        let sx = [0., sl, (sw - sr).max(sl), sw];
        let sy = [0., st, (sh - sb).max(st), sh];
        let dx = [
            bounds.x,
            bounds.x + wl,
            (bounds.x + bounds.width - wr).max(bounds.x + wl),
            bounds.x + bounds.width,
        ];
        let dy = [
            bounds.y,
            bounds.y + wt,
            (bounds.y + bounds.height - wb).max(bounds.y + wt),
            bounds.y + bounds.height,
        ];
        let center_scale = if wt > 0. && st > 0. { wt / st } else { 1. };
        for row in 0..3 {
            for col in 0..3 {
                if row == 1 && col == 1 && !fill_center {
                    continue;
                }
                let srect = Rect::new(
                    sx[col],
                    sy[row],
                    sx[col + 1] - sx[col],
                    sy[row + 1] - sy[row],
                );
                let drect = Rect::new(
                    dx[col],
                    dy[row],
                    dx[col + 1] - dx[col],
                    dy[row + 1] - dy[row],
                );
                if srect.width <= 0.
                    || srect.height <= 0.
                    || drect.width <= 0.
                    || drect.height <= 0.
                {
                    continue;
                }
                let Some(sub_pix) = crop_pixmap(&src, srect) else {
                    continue;
                };

                self.draw_border_slice(
                    &sub_pix,
                    drect,
                    [col == 1, row == 1],
                    repeat,
                    center_scale,
                    mask,
                );
            }
        }
    }

    fn draw_border_slice(
        &mut self,
        sub_pix: &Pixmap,
        drect: Rect,
        [middle_col, middle_row]: [bool; 2],
        repeat: [BorderImageRepeat; 2],
        center_scale: f32,
        mask: Option<&Mask>,
    ) {
        let xf = self.current_transform();
        let blend = self.current_blend();
        let (pw, ph) = (sub_pix.width() as f32, sub_pix.height() as f32);
        let mode_x = if middle_col {
            repeat[0]
        } else {
            BorderImageRepeat::Stretch
        };
        let mode_y = if middle_row {
            repeat[1]
        } else {
            BorderImageRepeat::Stretch
        };
        let (natural_w, natural_h) = match (middle_col, middle_row) {
            (true, false) => (pw * (drect.height / ph), drect.height),
            (false, true) => (drect.width, ph * (drect.width / pw)),

            (true, true) => (pw * center_scale, ph * center_scale),
            (false, false) => (drect.width, drect.height),
        };
        let tile_w = tile_extent(mode_x, drect.width, natural_w);
        let tile_h = tile_extent(mode_y, drect.height, natural_h);
        let mut paint_tile = |rect: Rect, spread| {
            let Some(path) = rounded(rect, [0.; 4]) else {
                return;
            };
            let scale_x = tile_w / pw;
            let scale_y = tile_h / ph;
            let shader = Pattern::new(
                sub_pix.as_ref(),
                spread,
                FilterQuality::Bilinear,
                1.,
                Transform::from_row(scale_x, 0., 0., scale_y, rect.x, rect.y),
            );
            let fill_paint = Paint {
                shader,
                blend_mode: blend,
                anti_alias: true,
                ..Paint::default()
            };
            self.picture
                .fill_path(&path, &fill_paint, FillRule::Winding, xf, mask);
        };
        if mode_x == BorderImageRepeat::Space || mode_y == BorderImageRepeat::Space {
            let (nx, gap_x) = tile_spacing(mode_x, drect.width, tile_w);
            let (ny, gap_y) = tile_spacing(mode_y, drect.height, tile_h);
            for iy in 0..ny {
                for ix in 0..nx {
                    let tx = drect.x + ix as f32 * (tile_w + gap_x);
                    let ty = drect.y + iy as f32 * (tile_h + gap_y);
                    let cell = Rect::new(tx, ty, tile_w, tile_h);

                    paint_tile(cell, SpreadMode::Pad);
                }
            }
        } else {
            let spread =
                if mode_x == BorderImageRepeat::Stretch && mode_y == BorderImageRepeat::Stretch {
                    SpreadMode::Pad
                } else {
                    SpreadMode::Repeat
                };

            paint_tile(drect, spread);
        }
    }

    fn border_image_source(&mut self, bounds: Rect, paint: &Fill) -> Option<Arc<Pixmap>> {
        if let Fill::Raster { key, alpha } = paint
            && let Some(mut picture) = self.page_pixmap(*key, 0).or_else(|| self.raster(*key))
        {
            if *alpha < 0.999 {
                super::scale_opacity(Arc::make_mut(&mut picture).data_mut(), *alpha);
            }
            return Some(picture);
        }
        let w = bounds.width.ceil().clamp(1., 2048.) as u32;
        let h = bounds.height.ceil().clamp(1., 2048.) as u32;
        let mut sub = Painter::over(Pixmap::new(w, h)?, self.list, self.images, self.videos);
        let rect = Rect::new(0., 0., w as f32, h as f32);
        if let Some(path) = rounded(rect, [0.; 4]) {
            sub.fill(&path, rect, paint, None);
        }
        Some(Arc::new(sub.picture))
    }
}

fn crop_pixmap(src: &Pixmap, rect: Rect) -> Option<Pixmap> {
    let x0 = (rect.x.floor().max(0.) as u32).min(src.width().saturating_sub(1));
    let y0 = (rect.y.floor().max(0.) as u32).min(src.height().saturating_sub(1));
    let x1 = ((rect.x + rect.width).round().max((x0 + 1) as f32) as u32).min(src.width());
    let y1 = ((rect.y + rect.height).round().max((y0 + 1) as f32) as u32).min(src.height());
    let (w, h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    let mut out = Pixmap::new(w, h)?;
    let src_stride = src.width() as usize * 4;
    let dst_stride = w as usize * 4;
    let sdata = src.data();
    let ddata = out.data_mut();
    for row in 0..h as usize {
        let s_off = (y0 as usize + row) * src_stride + x0 as usize * 4;
        let d_off = row * dst_stride;
        ddata[d_off..d_off + dst_stride].copy_from_slice(&sdata[s_off..s_off + dst_stride]);
    }
    Some(out)
}

fn border_stroke(width: f32, dotted: bool) -> Stroke {
    let intervals = if dotted {
        vec![0.01, (width * 2.).max(2.)]
    } else {
        vec![(width * 3.).max(3.), (width * 2.).max(2.)]
    };
    Stroke {
        width,
        line_cap: if dotted {
            LineCap::Round
        } else {
            LineCap::Butt
        },
        dash: StrokeDash::new(intervals, 0.),
        ..Stroke::default()
    }
}

fn bevel_color(color: Rgba, style: BorderLine, side: usize, outer_ring: bool) -> Rgba {
    let top_or_left = side == 0 || side == 3;
    let light = match style {
        BorderLine::Inset => !top_or_left,
        BorderLine::Outset => top_or_left,
        BorderLine::Groove => {
            if outer_ring {
                !top_or_left
            } else {
                top_or_left
            }
        }
        BorderLine::Ridge => {
            if outer_ring {
                top_or_left
            } else {
                !top_or_left
            }
        }
        _ => return color,
    };
    if light {
        [
            color[0] + (1. - color[0]) * 0.45,
            color[1] + (1. - color[1]) * 0.45,
            color[2] + (1. - color[2]) * 0.45,
            color[3],
        ]
    } else {
        [color[0] * 0.55, color[1] * 0.55, color[2] * 0.55, color[3]]
    }
}

fn inset_radii(radii: [f32; 4], [top, right, bottom, left]: [f32; 4]) -> [f32; 4] {
    [
        (radii[0] - left.max(top)).max(0.),
        (radii[1] - right.max(top)).max(0.),
        (radii[2] - right.max(bottom)).max(0.),
        (radii[3] - left.max(bottom)).max(0.),
    ]
}

#[cfg(test)]
mod tests {
    use super::{BorderImageRepeat, tile_extent, tile_spacing};

    #[test]
    fn round_resizes_tiles_to_fill_the_edge() {
        assert_eq!(tile_extent(BorderImageRepeat::Round, 30., 11.), 10.);
        assert_eq!(tile_extent(BorderImageRepeat::Round, 4., 11.), 4.);
    }

    #[test]
    fn space_preserves_tile_size_and_distributes_the_remainder() {
        let tile = tile_extent(BorderImageRepeat::Space, 34., 10.);
        assert_eq!(tile, 10.);
        assert_eq!(tile_spacing(BorderImageRepeat::Space, 34., tile), (3, 2.));
        assert_eq!(tile_spacing(BorderImageRepeat::Space, 12., tile), (1, 0.));
    }
}
