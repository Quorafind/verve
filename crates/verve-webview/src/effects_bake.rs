//! Offscreen software baking helpers for CSS visual effects in the GPUI window painter:
//! `filter`, 2D `transform`, `backdrop-filter`, `mix-blend-mode`, `background-clip: text`,
//! and elliptical `border-radius`.

use std::sync::Arc;

use tiny_skia::{
    Color, FillRule, FilterQuality, Paint as SkiaPaint, Pattern, Pixmap, SpreadMode, Transform,
};
use verve_dom::Rect;
use verve_layout::{BlendMode, BorderLine, FilterOp, Rgba};

use crate::masked::{
    BakeSurface, Baked, blend_group_len, device_rect, group_len, moved_all, opacity_group_len,
    rounded_clip_group_len, scale_filters, text_clip_group_len, transform_group_len,
};
use crate::plan::{Command, Paint, Shape, TextClipPlan};
use crate::screenshot::{self, GlyphCtx, Painter, apply_filters, filter_group_len, filter_margin};

/// Geometry and per-side styling for a software-baked complex CSS border.
#[derive(Clone, Copy)]
pub(crate) struct StyledBorderSpec {
    pub bounds: Rect,
    pub radii: [f32; 4],
    pub widths: [f32; 4],
    pub colors: [Rgba; 4],
    pub styles: [BorderLine; 4],
}

/// Geometry and 9-slice parameters for a CSS `border-image`.
#[derive(Clone, Copy)]
pub(crate) struct BorderImageSpec<'a> {
    pub bounds: Rect,
    pub widths: [f32; 4],
    pub paint: &'a Paint,
    pub slice: [f32; 4],
    pub fill_center: bool,
    pub repeat: [verve_layout::BorderImageRepeat; 2],
}

/// Geometry and style of a drop shadow.
#[derive(Clone, Copy)]
pub(crate) struct ShadowSpec {
    pub bounds: Rect,
    pub radii: [f32; 4],
    pub offset: [f32; 2],
    pub blur: f32,
    pub spread: f32,
    pub color: Rgba,
}

/// Maximum device-pixel single side and area for baking a self-contained offscreen effect intact
/// (without intersecting the window viewport) so scrolling across a viewport edge hits cache every
/// frame while GPU window clipping trims offscreen pixels.
const UNCLIPPED_BAKE_MAX_SIDE: f32 = 2048.;
const UNCLIPPED_BAKE_MAX_PIXELS: f64 = 2_000_000.;

/// Returns `None` when `full` fits inside the unclipped bake budget (cache stays viewport-agnostic
/// across scroll), or `Some(viewport)` when the box is oversized and must stay viewport-clipped.
pub(crate) fn bake_clip_box(full: Rect, viewport: Rect, scale: f32) -> Option<Rect> {
    let w = full.width.max(0.) * scale;
    let h = full.height.max(0.) * scale;
    if w <= UNCLIPPED_BAKE_MAX_SIDE
        && h <= UNCLIPPED_BAKE_MAX_SIDE
        && f64::from(w) * f64::from(h) <= UNCLIPPED_BAKE_MAX_PIXELS
    {
        None
    } else {
        Some(viewport)
    }
}

/// Returns `Some([tx, ty])` when `m` is a pure 2D translation (identity linear part).
pub(crate) fn pure_translation([a, b, c, d, e, f]: [f32; 6]) -> Option<[f32; 2]> {
    const EPS: f32 = 1e-4;
    ((a - 1.).abs() < EPS && b.abs() < EPS && c.abs() < EPS && (d - 1.).abs() < EPS)
        .then_some([e, f])
}

/// Union of two optional bounding rectangles.
pub(crate) fn union_rect(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let x0 = a.x.min(b.x);
            let y0 = a.y.min(b.y);
            let x1 = (a.x + a.width).max(b.x + b.width);
            let y1 = (a.y + a.height).max(b.y + b.height);
            Some(Rect::new(x0, y0, (x1 - x0).max(0.), (y1 - y0).max(0.)))
        }
        (a, b) => a.or(b),
    }
}

/// Axis-aligned bounding box of `rect` transformed by 2D affine matrix `[a, b, c, d, e, f]`.
pub(crate) fn transform_rect(rect: Rect, [a, b, c, d, e, f]: [f32; 6]) -> Rect {
    let corners = [
        (rect.x, rect.y),
        (rect.x + rect.width, rect.y),
        (rect.x, rect.y + rect.height),
        (rect.x + rect.width, rect.y + rect.height),
    ];
    let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
    let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (px, py) in corners {
        let tx = a * px + c * py + e;
        let ty = b * px + d * py + f;
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    Rect::new(
        min_x - 1.,
        min_y - 1.,
        (max_x - min_x + 2.).max(0.),
        (max_y - min_y + 2.).max(0.),
    )
}

/// Computes the combined window-space bounding box of `commands`.
pub(crate) fn commands_bounds(commands: &[Command]) -> Option<Rect> {
    let mut bounds: Option<Rect> = None;
    let mut at = 0;
    while at < commands.len() {
        let (step, unit_bounds) = top_unit_bounds(&commands[at..]);
        bounds = union_rect(bounds, unit_bounds);
        at += step.max(1);
    }
    bounds
}

/// Returns `(command_count, bounds)` for the single top-level command or effect group at `slice[0]`.
fn top_unit_bounds(slice: &[Command]) -> (usize, Option<Rect>) {
    match &slice[0].shape {
        Shape::MaskBegin(mask) => {
            let len = group_len(slice);
            (len + 1, Some(mask.bounds))
        }
        Shape::FilterBegin { bounds, filters } => {
            let len = filter_group_len(slice);
            let m = filter_margin(filters);
            let expanded = Rect::new(
                bounds.x - m,
                bounds.y - m,
                bounds.width + 2. * m,
                bounds.height + 2. * m,
            );
            (len + 1, Some(expanded))
        }
        Shape::TransformBegin(matrix) => {
            let len = transform_group_len(slice);
            let inner = commands_bounds(&slice[1..len.min(slice.len())]);
            (len + 1, inner.map(|b| transform_rect(b, *matrix)))
        }
        Shape::BlendBegin(_) => {
            let len = blend_group_len(slice);
            let inner = commands_bounds(&slice[1..len.min(slice.len())]);
            (len + 1, inner)
        }
        Shape::TextClipBegin(plan) => {
            let len = text_clip_group_len(slice);
            (len + 1, Some(plan.bounds))
        }
        Shape::RoundedClipBegin { bounds, .. } => {
            let len = rounded_clip_group_len(slice);
            (len + 1, Some(*bounds))
        }
        Shape::OpacityBegin(_) => {
            let len = opacity_group_len(slice);
            let inner = commands_bounds(&slice[1..len.min(slice.len())]);
            (len + 1, inner)
        }
        other => {
            let mut b = other.effect_bounds();
            if let (Some(r), Some(clip)) = (b, slice[0].clip) {
                b = r.intersection(&clip);
            }
            (1, b)
        }
    }
}

/// Extracts prior top-level commands/groups whose bounds intersect `target`, preserving all
/// paired effect scopes intact for local backdrop replay.
pub(crate) fn backdrop_slice(prior: &[Command], target: Rect) -> Vec<Command> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < prior.len() {
        let (step, unit_bounds) = top_unit_bounds(&prior[at..]);
        let end = (at + step.max(1)).min(prior.len());
        if unit_bounds.is_some_and(|b| b.intersection(&target).is_some()) {
            out.extend_from_slice(&prior[at..end]);
        }
        at = end;
    }
    out
}

/// Bakes a CSS `filter` group into a device-pixel pixmap.
pub(crate) fn bake_filter(
    surface: BakeSurface<'_>,
    bounds: Rect,
    filters: &[FilterOp],
    group: &[Command],
    viewport: Rect,
    glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let margin = filter_margin(filters);
    let expanded = Rect::new(
        bounds.x - margin,
        bounds.y - margin,
        bounds.width + 2. * margin,
        bounds.height + 2. * margin,
    );
    let view_pad = Rect::new(
        viewport.x - margin,
        viewport.y - margin,
        viewport.width + 2. * margin,
        viewport.height + 2. * margin,
    );
    let clipped = match bake_clip_box(expanded, view_pad, scale) {
        Some(vp) => expanded.intersection(&vp)?,
        None => expanded,
    };
    let (x, y, width, height) = device_rect(clipped, scale)?;
    let mut painter =
        Painter::over_with_glyphs(Pixmap::new(width, height)?, list, images, videos, glyph_ctx);
    painter.run(&moved_all(group, (x, y), scale));
    let mut scaled_filters = filters.to_vec();
    scale_filters(&mut scaled_filters, scale);
    apply_filters(&mut painter.picture, &scaled_filters);
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// Bakes a non-translation 2D `transform` group into a device-pixel pixmap.
pub(crate) fn bake_transform(
    surface: BakeSurface<'_>,
    matrix: [f32; 6],
    group: &[Command],
    viewport: Rect,
    glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let raw = commands_bounds(group)?;
    let transformed = transform_rect(raw, matrix);
    let clipped = match bake_clip_box(transformed, viewport, scale) {
        Some(vp) => transformed.intersection(&vp)?,
        None => transformed,
    };
    let (x, y, width, height) = device_rect(clipped, scale)?;
    let mut wrapped = Vec::with_capacity(group.len() + 2);
    wrapped.push(Command {
        clip: None,
        shape: Shape::TransformBegin(matrix),
    });
    wrapped.extend_from_slice(group);
    wrapped.push(Command {
        clip: None,
        shape: Shape::TransformEnd,
    });
    let mut painter =
        Painter::over_with_glyphs(Pixmap::new(width, height)?, list, images, videos, glyph_ctx);
    painter.run(&moved_all(&wrapped, (x, y), scale));
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// What is behind an element: what was painted before it, over the window's own color.
#[derive(Clone, Copy)]
pub(crate) struct Backdrop<'a> {
    pub under: &'a [Command],
    /// The color under the page, transparent where the window is.
    pub backing: [f32; 4],
}

impl Backdrop<'_> {
    /// A picture of the window's own color, for `under` to be painted on.
    fn canvas(&self, width: u32, height: u32) -> Option<Pixmap> {
        let mut canvas = Pixmap::new(width, height)?;
        let [r, g, b, a] = self.backing;
        if let Some(color) = Color::from_rgba(r, g, b, a) {
            canvas.fill(color);
        }
        Some(canvas)
    }
}

/// Bakes a CSS `backdrop-filter` region by replaying the prior commands that intersect it,
/// applying `filters`, and masking to the rounded `bounds`.
pub(crate) fn bake_backdrop_filter(
    surface: BakeSurface<'_>,
    behind: Backdrop<'_>,
    bounds: Rect,
    radii: [f32; 4],
    filters: &[FilterOp],
    viewport: Rect,
    glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let clipped = bounds.intersection(&viewport)?;
    let (ox, oy, ow, oh) = device_rect(clipped, scale)?;
    let canvas = behind.canvas(ow, oh)?;
    let mut painter = Painter::over_with_glyphs(canvas, list, images, videos, glyph_ctx);
    painter.run(&moved_all(behind.under, (ox, oy), scale));
    let mut scaled_filters = filters.to_vec();
    scale_filters(&mut scaled_filters, scale);
    let filtered = screenshot::filter_backdrop(&painter.picture, &scaled_filters)?;

    let local_bounds = Rect::new(
        bounds.x * scale - ox as f32,
        bounds.y * scale - oy as f32,
        bounds.width * scale,
        bounds.height * scale,
    );
    let scaled_radii = radii.map(|r| r * scale);
    let path = screenshot::rounded(local_bounds, scaled_radii)?;
    let mut out = Pixmap::new(ow, oh)?;
    let paint = SkiaPaint {
        shader: Pattern::new(
            filtered.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Nearest,
            1.,
            Transform::identity(),
        ),
        anti_alias: true,
        ..SkiaPaint::default()
    };
    out.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    Some(Baked {
        pixmap: out,
        x: ox,
        y: oy,
    })
}

/// Bakes a `mix-blend-mode` group against the intersecting prior backdrop commands, keeping only
/// pixels covered by `group` so unaffected native window pixels remain untouched.
pub(crate) fn bake_blend(
    surface: BakeSurface<'_>,
    behind: Backdrop<'_>,
    mode: BlendMode,
    group: &[Command],
    viewport: Rect,
    mut glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let raw = commands_bounds(group)?;
    let clipped = raw.intersection(&viewport)?;
    let (x, y, width, height) = device_rect(clipped, scale)?;
    let mut blended_pix = {
        let mut blended = Painter::over_with_glyphs(
            behind.canvas(width, height)?,
            list,
            images,
            videos,
            glyph_ctx.as_mut().map(GlyphCtx::reborrow),
        );
        blended.run(&moved_all(behind.under, (x, y), scale));
        let mut wrapped = Vec::with_capacity(group.len() + 2);
        wrapped.push(Command {
            clip: None,
            shape: Shape::BlendBegin(mode),
        });
        wrapped.extend_from_slice(group);
        wrapped.push(Command {
            clip: None,
            shape: Shape::BlendEnd,
        });
        blended.run(&moved_all(&wrapped, (x, y), scale));
        blended.picture
    };

    let mut coverage =
        Painter::over_with_glyphs(Pixmap::new(width, height)?, list, images, videos, glyph_ctx);
    coverage.run(&moved_all(group, (x, y), scale));
    for (dst, cov) in blended_pix
        .data_mut()
        .chunks_exact_mut(4)
        .zip(coverage.picture.data().chunks_exact(4))
    {
        if cov[3] == 0 {
            dst.fill(0);
        }
    }
    Some(Baked {
        pixmap: blended_pix,
        x,
        y,
    })
}

/// Bakes a `background-clip: text` group into a device-pixel pixmap.
pub(crate) fn bake_text_clip(
    surface: BakeSurface<'_>,
    plan: &Arc<TextClipPlan>,
    group: &[Command],
    glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let (x, y, width, height) = device_rect(plan.bounds, scale)?;
    let mut wrapped = Vec::with_capacity(group.len() + 2);
    wrapped.push(Command {
        clip: None,
        shape: Shape::TextClipBegin(Arc::clone(plan)),
    });
    wrapped.extend_from_slice(group);
    wrapped.push(Command {
        clip: None,
        shape: Shape::TextClipEnd,
    });
    let mut painter =
        Painter::over_with_glyphs(Pixmap::new(width, height)?, list, images, videos, glyph_ctx);
    painter.run(&moved_all(&wrapped, (x, y), scale));
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// Bakes a single `border-radius: rx / ry` elliptical fill into a device-pixel pixmap.
pub(crate) fn bake_elliptical_fill(
    surface: BakeSurface<'_>,
    bounds: Rect,
    radii_x: [f32; 4],
    radii_y: [f32; 4],
    paint: &Paint,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let (x, y, width, height) = device_rect(bounds, scale)?;
    let cmd = [Command {
        clip: None,
        shape: Shape::EllipticalFill {
            bounds,
            radii_x,
            radii_y,
            paint: paint.clone(),
        },
    }];
    let mut painter = Painter::over(Pixmap::new(width, height)?, list, images, videos);
    painter.run(&moved_all(&cmd, (x, y), scale));
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// Bakes a rounded clip group (`overflow: hidden` with `border-radius` or `clip-path: inset(... round ...)`).
pub(crate) fn bake_rounded_clip(
    surface: BakeSurface<'_>,
    bounds: Rect,
    radii: [f32; 4],
    group: &[Command],
    viewport: Rect,
    glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let clipped = match bake_clip_box(bounds, viewport, scale) {
        Some(vp) => bounds.intersection(&vp)?,
        None => bounds,
    };
    let (ox, oy, ow, oh) = device_rect(clipped, scale)?;
    let mut painter =
        Painter::over_with_glyphs(Pixmap::new(ow, oh)?, list, images, videos, glyph_ctx);
    painter.run(&moved_all(group, (ox, oy), scale));
    let local = Rect::new(
        bounds.x * scale - ox as f32,
        bounds.y * scale - oy as f32,
        bounds.width * scale,
        bounds.height * scale,
    );
    let path = screenshot::rounded(local, radii.map(|r| r * scale))?;
    let mut out = Pixmap::new(ow, oh)?;
    let paint = SkiaPaint {
        shader: Pattern::new(
            painter.picture.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Nearest,
            1.,
            Transform::identity(),
        ),
        anti_alias: true,
        ..SkiaPaint::default()
    };
    out.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    Some(Baked {
        pixmap: out,
        x: ox,
        y: oy,
    })
}

/// Bakes an isolated group-opacity compositing scope into a device-pixel pixmap.
pub(crate) fn bake_opacity_group(
    surface: BakeSurface<'_>,
    alpha: f32,
    group: &[Command],
    viewport: Rect,
    glyph_ctx: Option<GlyphCtx<'_>>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let raw = commands_bounds(group)?;
    let clipped = match bake_clip_box(raw, viewport, scale) {
        Some(vp) => raw.intersection(&vp)?,
        None => raw,
    };
    let (x, y, width, height) = device_rect(clipped, scale)?;
    let mut painter =
        Painter::over_with_glyphs(Pixmap::new(width, height)?, list, images, videos, glyph_ctx);
    painter.run(&moved_all(group, (x, y), scale));
    let factor = alpha.clamp(0., 1.);
    if factor < 0.999 {
        for byte in painter.picture.data_mut() {
            *byte = (f32::from(*byte) * factor).round() as u8;
        }
    }
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// Bakes a complex styled border (dotted, multi-color, rounded multi-color, mitered CSS
/// triangles, or 3D `groove`/`ridge`/`inset`/`outset`) into a device-pixel pixmap.
pub(crate) fn bake_styled_border(
    surface: BakeSurface<'_>,
    border: StyledBorderSpec,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let StyledBorderSpec {
        bounds,
        radii,
        widths,
        colors,
        styles,
    } = border;
    let (x, y, width, height) = device_rect(bounds, scale)?;
    let cmd = [Command {
        clip: None,
        shape: Shape::StyledBorder {
            bounds,
            radii,
            widths,
            colors,
            styles,
        },
    }];
    let mut painter = Painter::over(Pixmap::new(width, height)?, list, images, videos);
    painter.run(&moved_all(&cmd, (x, y), scale));
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// Bakes a true 9-slice CSS `border-image` into a device-pixel pixmap.
pub(crate) fn bake_border_image(
    surface: BakeSurface<'_>,
    spec: BorderImageSpec<'_>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let BorderImageSpec {
        bounds,
        widths,
        paint,
        slice,
        fill_center,
        repeat,
    } = spec;
    let (x, y, width, height) = device_rect(bounds, scale)?;
    let cmd = [Command {
        clip: None,
        shape: Shape::BorderImage {
            bounds,
            widths,
            paint: paint.clone(),
            slice,
            fill_center,
            repeat,
        },
    }];
    let mut painter = Painter::over(Pixmap::new(width, height)?, list, images, videos);
    painter.run(&moved_all(&cmd, (x, y), scale));
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

/// Bakes an outer drop shadow with the box's interior punched out (`cutout: true`), so
/// translucent/transparent boxes do not reveal the shadow behind their fill.
pub(crate) fn bake_shadow_cutout(
    surface: BakeSurface<'_>,
    shadow: ShadowSpec,
    viewport: Rect,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let ShadowSpec {
        bounds,
        radii,
        offset,
        blur,
        spread,
        color,
    } = shadow;
    let reach = (blur.max(0.) * 1.5).ceil() + 2.;
    let shape = Rect::new(
        bounds.x + offset[0] - spread - reach,
        bounds.y + offset[1] - spread - reach,
        bounds.width + 2. * (spread + reach),
        bounds.height + 2. * (spread + reach),
    );
    let clipped = match bake_clip_box(shape, viewport, scale) {
        Some(vp) => shape.intersection(&vp)?,
        None => shape,
    };
    let (x, y, width, height) = device_rect(clipped, scale)?;
    let cmd = [Command {
        clip: None,
        shape: Shape::Shadow {
            bounds,
            radii,
            offset,
            blur,
            spread,
            color,
            inset: false,
            cutout: true,
        },
    }];
    let mut painter = Painter::over(Pixmap::new(width, height)?, list, images, videos);
    painter.run(&moved_all(&cmd, (x, y), scale));
    Some(Baked {
        pixmap: painter.picture,
        x,
        y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::glyph_raster::GlyphRasterizer;
    use verve_layout::{DisplayList, ImageTable};
    #[cfg(windows)]
    use verve_layout::{FontKey, Glyphs, PlacedGlyph};
    use verve_page::VideoFrameTable;

    fn test_surface<'a>(
        list: &'a DisplayList,
        images: &'a ImageTable,
        videos: &'a VideoFrameTable,
    ) -> BakeSurface<'a> {
        BakeSurface {
            list,
            images,
            videos,
            scale: 1.,
        }
    }

    fn solid_fill(bounds: Rect, color: [f32; 4]) -> Command {
        Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [0.; 4],
                paint: Paint::Solid(color),
            },
        }
    }

    #[test]
    fn bake_filter_grayscale_turns_red_box_neutral() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let bounds = Rect::new(10., 10., 20., 20.);
        let group = [solid_fill(bounds, [1., 0., 0., 1.])];
        let baked = bake_filter(
            test_surface(&list, &images, &videos),
            bounds,
            &[FilterOp::Grayscale(1.)],
            &group,
            Rect::new(0., 0., 100., 100.),
            None,
        )
        .expect("filtered bake");
        let p = baked.pixmap.pixel(10, 10).expect("center pixel");
        assert!(p.alpha() > 240);
        assert!(
            (i32::from(p.red()) - i32::from(p.green())).abs() <= 2
                && (i32::from(p.green()) - i32::from(p.blue())).abs() <= 2,
            "grayscale red should have equal RGB channels, got ({},{},{})",
            p.red(),
            p.green(),
            p.blue()
        );
    }

    #[test]
    fn bake_transform_rotates_box_into_transformed_bounds() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        // Horizontal 40x10 bar at (0, 0), rotated 90deg clockwise around (50, 50) -> vertical 10x40 bar.
        let group = [solid_fill(Rect::new(30., 45., 40., 10.), [0., 0., 1., 1.])];
        // 90 deg rotation around (50, 50): x' = -(y - 50) + 50, y' = (x - 50) + 50
        let matrix = [0., 1., -1., 0., 100., 0.];
        let baked = bake_transform(
            test_surface(&list, &images, &videos),
            matrix,
            &group,
            Rect::new(0., 0., 100., 100.),
            None,
        )
        .expect("rotated bake");
        // After 90deg rotation the 40x10 horizontal bar becomes taller than it is wide.
        assert!(
            baked.pixmap.height() > baked.pixmap.width() + 15,
            "expected vertical rotated bake, got {}x{}",
            baked.pixmap.width(),
            baked.pixmap.height()
        );
        let center = baked
            .pixmap
            .pixel(baked.pixmap.width() / 2, baked.pixmap.height() / 2)
            .expect("center");
        assert!(center.blue() > 240 && center.alpha() > 240);
    }

    #[test]
    fn bake_backdrop_filter_blurs_underneath_and_clips_corners() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let prior = [
            solid_fill(Rect::new(0., 0., 20., 40.), [1., 0., 0., 1.]),
            solid_fill(Rect::new(20., 0., 20., 40.), [0., 0., 1., 1.]),
        ];
        let bounds = Rect::new(10., 10., 20., 20.);
        let under = backdrop_slice(&prior, Rect::new(0., 0., 40., 40.));
        let baked = bake_backdrop_filter(
            test_surface(&list, &images, &videos),
            Backdrop {
                under: &under,
                backing: [0.; 4],
            },
            bounds,
            [10.; 4],
            &[FilterOp::Blur(4.)],
            Rect::new(0., 0., 40., 40.),
            None,
        )
        .expect("backdrop bake");
        // Corner outside the r=10 circle must stay transparent.
        assert_eq!(baked.pixmap.pixel(0, 0).expect("corner").alpha(), 0);
        // Center on the red/blue seam must contain blurred red + blue mixture.
        let seam = baked.pixmap.pixel(10, 10).expect("seam");
        assert!(
            seam.red() > 40 && seam.blue() > 40,
            "expected blurred purple seam, got ({},{},{},{})",
            seam.red(),
            seam.green(),
            seam.blue(),
            seam.alpha()
        );
    }

    #[test]
    fn a_dark_backdrop_is_blurred_without_any_white_at_its_edges() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let dark = [0.1, 0.1, 0.1, 1.];
        // The page is 40 pixels wide and the element goes to its corner; what is around the
        // element is white, and is no part of its backdrop.
        let around = [
            solid_fill(Rect::new(0., 0., 40., 40.), [1.; 4]),
            solid_fill(Rect::new(20., 20., 20., 20.), dark),
        ];
        for (under, backing) in [(&around[..], [1.; 4]), (&[][..], dark)] {
            let baked = bake_backdrop_filter(
                test_surface(&list, &images, &videos),
                Backdrop { under, backing },
                Rect::new(20., 20., 20., 20.),
                [0.; 4],
                &[FilterOp::Blur(6.)],
                Rect::new(0., 0., 40., 40.),
                None,
            )
            .expect("backdrop bake");
            for at in [[0, 0], [19, 0], [10, 10], [0, 19], [19, 19]] {
                let pixel = baked.pixmap.pixel(at[0], at[1]).expect("a pixel");
                assert!(
                    pixel.red().abs_diff(26) <= 4 && pixel.alpha() >= 250,
                    "at {at:?}: {pixel:?}"
                );
            }
        }
    }

    #[test]
    fn bake_blend_multiplies_against_backdrop_and_clears_uncovered() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let prior = [solid_fill(Rect::new(0., 0., 40., 40.), [1., 0., 0., 1.])];
        let group = [solid_fill(Rect::new(10., 10., 20., 20.), [0., 1., 0., 1.])];
        let under = backdrop_slice(&prior, Rect::new(10., 10., 20., 20.));
        let baked = bake_blend(
            test_surface(&list, &images, &videos),
            Backdrop {
                under: &under,
                backing: [1.; 4],
            },
            BlendMode::Multiply,
            &group,
            Rect::new(0., 0., 40., 40.),
            None,
        )
        .expect("blend bake");
        // Red (1,0,0) * Green (0,1,0) = Black (0,0,0,255).
        let mid = baked.pixmap.pixel(10, 10).expect("mid");
        assert_eq!(
            (mid.red(), mid.green(), mid.blue(), mid.alpha()),
            (0, 0, 0, 255)
        );
    }

    #[test]
    fn bake_elliptical_fill_respects_distinct_xy_radii() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let baked = bake_elliptical_fill(
            test_surface(&list, &images, &videos),
            Rect::new(0., 0., 100., 40.),
            [40., 0., 0., 0.],
            [10., 0., 0., 0.],
            &Paint::Solid([1., 0., 0., 1.]),
        )
        .expect("elliptical bake");
        // At (2, 15): below ry=10 so inside the elliptical corner (unlike a r=25 circle!).
        assert!(baked.pixmap.pixel(2, 15).expect("below ry").alpha() > 200);
        // At (2, 2): outside the elliptical top-left arc.
        assert_eq!(baked.pixmap.pixel(2, 2).expect("corner").alpha(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn bake_text_clip_rasterizes_gradient_masked_glyph_on_windows() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let mut rasterizer = GlyphRasterizer::default();
        assert!(rasterizer.is_available());
        let plan = Arc::new(TextClipPlan {
            bounds: Rect::new(0., 0., 80., 60.),
            fills: vec![Command {
                clip: None,
                shape: Shape::Fill {
                    bounds: Rect::new(0., 0., 80., 60.),
                    radii: [0.; 4],
                    paint: Paint::Linear {
                        angle: 90.,
                        from: ([1., 0., 0., 1.], 0.),
                        to: ([0., 0., 1., 1.], 1.),
                    },
                },
            }],
        });
        // Glyph index 36 in Segoe UI / Arial is typically 'A' (non-empty outline).
        let glyphs = Glyphs::from(vec![PlacedGlyph {
            font: FontKey(0),
            id: 36,
            x: 10.,
            byte: 0,
            is_emoji: false,
        }]);
        let group = [Command {
            clip: None,
            shape: Shape::Glyphs {
                origin: [0., 48.],
                size: 48.,
                color: [0., 0., 0., 0.],
                glyphs,
                bounds: Rect::new(0., 0., 80., 60.),
                orientation: verve_layout::GlyphOrientation::Horizontal,
            },
        }];
        let baked = bake_text_clip(
            test_surface(&list, &images, &videos),
            &plan,
            &group,
            Some(GlyphCtx {
                rasterizer: &mut rasterizer,
                text_system: None,
                scale: 1.,
            }),
        )
        .expect("text clip bake");
        let opaque_pixels = baked
            .pixmap
            .data()
            .chunks_exact(4)
            .filter(|px| px[3] > 64 && (px[0] > 30 || px[2] > 30))
            .count();
        assert!(
            opaque_pixels > 40,
            "expected gradient-filled glyph pixels, got only {opaque_pixels}"
        );
        // Far corner outside glyph must remain transparent.
        assert_eq!(baked.pixmap.pixel(0, 0).expect("empty corner").alpha(), 0);
    }

    #[test]
    fn bake_rounded_clip_opacity_group_and_shadow_cutout_pixels() {
        let list = DisplayList::default();
        let images = ImageTable::default();
        let videos = VideoFrameTable::default();
        let surface = test_surface(&list, &images, &videos);
        let vp = Rect::new(0., 0., 60., 60.);

        // 1. Rounded clip baking cuts corners while keeping interior opaque.
        let group = [solid_fill(Rect::new(0., 0., 40., 40.), [1., 0., 0., 1.])];
        let rc = bake_rounded_clip(
            surface,
            Rect::new(0., 0., 40., 40.),
            [16.; 4],
            &group,
            vp,
            None,
        )
        .expect("rounded clip bake");
        assert_eq!(rc.pixmap.pixel(1, 1).expect("corner").alpha(), 0);
        assert_eq!(rc.pixmap.pixel(20, 20).expect("center").alpha(), 255);

        // 2. Opacity group baking composites overlapping children then applies alpha once.
        let overlap = [
            solid_fill(Rect::new(0., 0., 20., 20.), [1., 0., 0., 1.]),
            solid_fill(Rect::new(5., 5., 20., 20.), [0., 0., 1., 1.]),
        ];
        let op = bake_opacity_group(surface, 0.5, &overlap, vp, None).expect("opacity bake");
        let mid = op.pixmap.pixel(12, 12).expect("overlap mid");
        assert_eq!(mid.red(), 0);
        assert!((mid.alpha() as i32 - 128).abs() <= 2);

        // 3. Shadow cutout baking leaves the interior of the box transparent.
        let sh = bake_shadow_cutout(
            surface,
            ShadowSpec {
                bounds: Rect::new(15., 15., 20., 20.),
                radii: [0.; 4],
                offset: [0., 0.],
                blur: 0.,
                spread: 5.,
                color: [0., 0., 0., 1.],
            },
            vp,
        )
        .expect("shadow cutout bake");
        let cx = (25 - sh.x) as u32;
        let cy = (25 - sh.y) as u32;
        let ox = (12 - sh.x) as u32;
        assert_eq!(sh.pixmap.pixel(cx, cy).expect("interior").alpha(), 0);
        assert_eq!(sh.pixmap.pixel(ox, cy).expect("spread ring").alpha(), 255);
    }
}
