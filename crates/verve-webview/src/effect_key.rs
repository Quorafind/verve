//! The key a baked effect is kept under: a hash of the commands it draws and of the pictures
//! and video frames they name, in device pixels at the window's scale and with the
//! translation of a scroll taken out, so the same effect scrolled is found again.

use std::sync::Arc;

use verve_dom::Rect;
use verve_layout::{ClipPathShape, DisplayList, FilterOp, ImageKey, ImageTable};
use verve_page::VideoFrameTable;

use crate::plan::{Command, MaskPlan, Paint, Shape};

pub(super) fn quantize_px(value: f32, scale: f32) -> i64 {
    (f64::from(value) * f64::from(scale) * 64.0).round() as i64
}

pub(super) fn hash_rect_shifted(
    hasher: &mut impl std::hash::Hasher,
    rect: Rect,
    shift: [f32; 2],
    scale: f32,
) {
    use std::hash::Hash;
    (
        quantize_px(rect.x - shift[0], scale),
        quantize_px(rect.y - shift[1], scale),
        quantize_px(rect.width, scale),
        quantize_px(rect.height, scale),
    )
        .hash(hasher);
}

#[cfg(feature = "gpui")]
pub(super) fn hash_viewport_if_clipped(
    hasher: &mut impl std::hash::Hasher,
    clip_box: Rect,
    full_box: Rect,
    shift: [f32; 2],
    scale: f32,
) {
    use std::hash::Hash;
    if full_box.x >= clip_box.x
        && full_box.y >= clip_box.y
        && full_box.x + full_box.width <= clip_box.x + clip_box.width
        && full_box.y + full_box.height <= clip_box.y + clip_box.height
    {
        false.hash(hasher);
    } else {
        true.hash(hasher);
        hash_rect_shifted(hasher, clip_box, shift, scale);
    }
}

fn hash_image_ref(
    hasher: &mut impl std::hash::Hasher,
    list: &DisplayList,
    table: &ImageTable,
    key: ImageKey,
) {
    use std::hash::Hash;
    let table_ptr = table.get(key).map_or(0usize, |f| Arc::as_ptr(f) as usize);
    let vector_ref = list
        .vectors
        .iter()
        .find(|v| v.key == key)
        .map_or((0usize, 0usize), |v| {
            (v.source.as_ptr() as usize, v.source.len())
        });
    (key, table_ptr, vector_ref, table.vector_revision(key)).hash(hasher);
}

pub(super) fn hash_mask_plan(
    hasher: &mut impl std::hash::Hasher,
    list: &DisplayList,
    table: &ImageTable,
    videos: &VideoFrameTable,
    mask: &MaskPlan,
    shift: [f32; 2],
    scale: f32,
) {
    use std::hash::Hash;
    hash_rect_shifted(hasher, mask.bounds, shift, scale);
    hash_clip_shape(hasher, mask.clip_shape.as_ref());
    mask.layers.len().hash(hasher);
    for layer in &mask.layers {
        (layer.composite as u8, layer.luminance).hash(hasher);
        hash_commands(hasher, list, table, videos, &layer.commands, shift, scale);
    }
}

fn hash_clip_shape(hasher: &mut impl std::hash::Hasher, shape: Option<&ClipPathShape>) {
    use std::hash::Hash;
    match shape {
        None => 0u8.hash(hasher),
        Some(ClipPathShape::Polygon { even_odd, points }) => {
            (1u8, *even_odd, points.len()).hash(hasher);
            for p in points {
                p.map(f32::to_bits).hash(hasher);
            }
        }
        Some(ClipPathShape::Circle { cx, cy, r }) => {
            (2u8, cx.to_bits(), cy.to_bits(), r.to_bits()).hash(hasher);
        }
        Some(ClipPathShape::Ellipse { cx, cy, rx, ry }) => {
            (3u8, cx.to_bits(), cy.to_bits(), rx.to_bits(), ry.to_bits()).hash(hasher);
        }
        Some(ClipPathShape::Path { even_odd, d }) => {
            (4u8, *even_odd, d).hash(hasher);
        }
        Some(ClipPathShape::SvgClip { svg }) => {
            (5u8, svg.as_ref()).hash(hasher);
        }
    }
}

#[derive(Clone, Copy)]
struct HashCtx<'a> {
    list: &'a DisplayList,
    table: &'a ImageTable,
    videos: &'a VideoFrameTable,
    shift: [f32; 2],
    scale: f32,
}

pub(super) fn hash_commands(
    hasher: &mut impl std::hash::Hasher,
    list: &DisplayList,
    table: &ImageTable,
    videos: &VideoFrameTable,
    commands: &[Command],
    shift: [f32; 2],
    scale: f32,
) {
    use std::hash::Hash;
    let ctx = HashCtx {
        list,
        table,
        videos,
        shift,
        scale,
    };
    commands.len().hash(hasher);
    for command in commands {
        match command.clip {
            Some(clip) => {
                true.hash(hasher);
                hash_rect_shifted(hasher, clip, shift, scale);
            }
            None => false.hash(hasher),
        }
        hash_shape(hasher, ctx, &command.shape);
    }
}

fn hash_shape(hasher: &mut impl std::hash::Hasher, ctx: HashCtx<'_>, shape: &Shape) {
    use std::hash::Hash;
    let (s, sc) = (ctx.shift, ctx.scale);
    match shape {
        Shape::Shadow {
            bounds,
            radii,
            offset,
            blur,
            spread,
            color,
            inset,
            cutout,
        } => {
            1u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            (
                radii.map(f32::to_bits),
                offset.map(f32::to_bits),
                blur.to_bits(),
                spread.to_bits(),
                *inset,
                *cutout,
                color.map(f32::to_bits),
            )
                .hash(hasher);
        }
        Shape::Fill {
            bounds,
            radii,
            paint,
        } => {
            2u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            radii.map(f32::to_bits).hash(hasher);
            hash_paint(hasher, ctx.list, ctx.table, paint);
        }
        Shape::Glyphs {
            origin,
            size,
            color,
            glyphs,
            bounds,
            orientation,
        } => {
            3u8.hash(hasher);
            (
                quantize_px(origin[0] - s[0], sc),
                quantize_px(origin[1] - s[1], sc),
                size.to_bits(),
                color.map(f32::to_bits),
                glyphs.len(),
                *orientation as u8,
            )
                .hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            for i in 0..glyphs.len() {
                if let Some(g) = glyphs.get(i) {
                    (g.font, g.id, g.x.to_bits(), g.is_emoji).hash(hasher);
                }
            }
        }
        Shape::Decoration {
            bounds,
            color,
            style,
            through,
        } => {
            4u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            (color.map(f32::to_bits), *style as u8, *through).hash(hasher);
        }
        other => hash_shape_media_and_border(hasher, ctx, other),
    }
}

fn hash_shape_media_and_border(
    hasher: &mut impl std::hash::Hasher,
    ctx: HashCtx<'_>,
    shape: &Shape,
) {
    use std::hash::Hash;
    let (s, sc) = (ctx.shift, ctx.scale);
    match shape {
        Shape::Picture {
            bounds,
            visible,
            radii,
            image,
            frame,
            alpha,
        } => {
            5u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            hash_rect_shifted(hasher, *visible, s, sc);
            (radii.map(f32::to_bits), *frame, alpha.to_bits()).hash(hasher);
            hash_image_ref(hasher, ctx.list, ctx.table, *image);
        }
        Shape::Video {
            bounds,
            visible,
            radii,
            node,
            alpha,
        } => {
            6u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            hash_rect_shifted(hasher, *visible, s, sc);
            let seq = ctx.videos.sample(*node).map(|f| f.seq());
            (radii.map(f32::to_bits), *node, seq, alpha.to_bits()).hash(hasher);
        }
        Shape::Caret { bounds, color } => {
            7u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            color.map(f32::to_bits).hash(hasher);
        }
        other => hash_shape_borders(hasher, ctx, other),
    }
}

fn hash_shape_borders(hasher: &mut impl std::hash::Hasher, ctx: HashCtx<'_>, shape: &Shape) {
    use std::hash::Hash;
    let (s, sc) = (ctx.shift, ctx.scale);
    match shape {
        Shape::Border {
            bounds,
            radii,
            widths,
            color,
            dashed,
        } => {
            10u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            (
                radii.map(f32::to_bits),
                widths.map(f32::to_bits),
                color.map(f32::to_bits),
                *dashed,
            )
                .hash(hasher);
        }
        Shape::StyledBorder {
            bounds,
            radii,
            widths,
            colors,
            styles,
        } => {
            11u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            (
                radii.map(f32::to_bits),
                widths.map(f32::to_bits),
                colors.map(|c| c.map(f32::to_bits)),
                styles.map(|st| st as u8),
            )
                .hash(hasher);
        }
        Shape::EllipticalFill {
            bounds,
            radii_x,
            radii_y,
            paint,
        } => {
            12u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            (radii_x.map(f32::to_bits), radii_y.map(f32::to_bits)).hash(hasher);
            hash_paint(hasher, ctx.list, ctx.table, paint);
        }
        Shape::BorderImage {
            bounds,
            widths,
            paint,
            slice,
            fill_center,
            repeat,
        } => {
            20u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            (
                widths.map(f32::to_bits),
                slice.map(f32::to_bits),
                *fill_center,
                repeat.map(|r| r as u8),
            )
                .hash(hasher);
            hash_paint(hasher, ctx.list, ctx.table, paint);
        }
        other => hash_shape_scopes(hasher, ctx, other),
    }
}

fn hash_shape_scopes(hasher: &mut impl std::hash::Hasher, ctx: HashCtx<'_>, shape: &Shape) {
    use std::hash::Hash;
    let (s, sc) = (ctx.shift, ctx.scale);
    match shape {
        Shape::MaskBegin(mask) => {
            8u8.hash(hasher);
            hash_mask_plan(hasher, ctx.list, ctx.table, ctx.videos, mask, s, sc);
        }
        Shape::MaskEnd => 9u8.hash(hasher),
        Shape::TransformBegin(m) => {
            let [a, b, c, d, e, f] = *m;
            let [dx, dy] = s;
            let le = e + a * dx + c * dy - dx;
            let lf = f + b * dx + d * dy - dy;
            (
                13u8,
                [a, b, c, d].map(f32::to_bits),
                quantize_px(le, sc),
                quantize_px(lf, sc),
            )
                .hash(hasher);
        }
        Shape::TransformEnd => 14u8.hash(hasher),
        Shape::BlendBegin(mode) => (15u8, *mode as u8).hash(hasher),
        Shape::BlendEnd => 16u8.hash(hasher),
        Shape::FilterBegin { bounds, filters } => {
            17u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            hash_filters(hasher, filters);
        }
        Shape::FilterEnd => 18u8.hash(hasher),
        Shape::BackdropFilter {
            bounds,
            radii,
            filters,
        } => {
            19u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            radii.map(f32::to_bits).hash(hasher);
            hash_filters(hasher, filters);
        }
        Shape::TextClipBegin(plan) => {
            21u8.hash(hasher);
            hash_rect_shifted(hasher, plan.bounds, s, sc);
            hash_commands(hasher, ctx.list, ctx.table, ctx.videos, &plan.fills, s, sc);
        }
        Shape::TextClipEnd => 22u8.hash(hasher),
        Shape::RoundedClipBegin { bounds, radii } => {
            23u8.hash(hasher);
            hash_rect_shifted(hasher, *bounds, s, sc);
            radii.map(f32::to_bits).hash(hasher);
        }
        Shape::RoundedClipEnd => 24u8.hash(hasher),
        Shape::OpacityBegin(alpha) => (25u8, alpha.to_bits()).hash(hasher),
        Shape::OpacityEnd => 26u8.hash(hasher),
        _ => {}
    }
}

pub(super) fn hash_filters(hasher: &mut impl std::hash::Hasher, filters: &[FilterOp]) {
    use std::hash::Hash;
    filters.len().hash(hasher);
    for op in filters {
        match op {
            FilterOp::Blur(v) => (0u8, v.to_bits()).hash(hasher),
            FilterOp::Brightness(v) => (1u8, v.to_bits()).hash(hasher),
            FilterOp::Contrast(v) => (2u8, v.to_bits()).hash(hasher),
            FilterOp::Grayscale(v) => (3u8, v.to_bits()).hash(hasher),
            FilterOp::Saturate(v) => (4u8, v.to_bits()).hash(hasher),
            FilterOp::Sepia(v) => (5u8, v.to_bits()).hash(hasher),
            FilterOp::Invert(v) => (6u8, v.to_bits()).hash(hasher),
            FilterOp::HueRotate(v) => (7u8, v.to_bits()).hash(hasher),
            FilterOp::Opacity(v) => (8u8, v.to_bits()).hash(hasher),
            FilterOp::DropShadow {
                offset,
                blur,
                color,
            } => (
                9u8,
                offset.map(f32::to_bits),
                blur.to_bits(),
                color.map(f32::to_bits),
            )
                .hash(hasher),
            FilterOp::SvgFilter {
                id,
                defs,
                margin,
                scale,
            } => (
                10u8,
                id.as_ref(),
                defs.as_ref(),
                margin.to_bits(),
                scale.to_bits(),
            )
                .hash(hasher),
        }
    }
}

pub(super) fn hash_paint(
    hasher: &mut impl std::hash::Hasher,
    list: &DisplayList,
    table: &ImageTable,
    paint: &Paint,
) {
    use std::hash::Hash;
    match paint {
        Paint::Solid(c) => (0u8, c.map(f32::to_bits)).hash(hasher),
        Paint::Linear { angle, from, to } => (
            1u8,
            angle.to_bits(),
            from.0.map(f32::to_bits),
            from.1.to_bits(),
            to.0.map(f32::to_bits),
            to.1.to_bits(),
        )
            .hash(hasher),
        Paint::Raster { key, alpha } => {
            (2u8, alpha.to_bits()).hash(hasher);
            hash_image_ref(hasher, list, table, *key);
        }
    }
}
