//! CSS filters on a picture: where a filter group ends, how far its blur and shadows reach,
//! and each filter function applied to a pixmap.

use tiny_skia::{Pixmap, PixmapPaint, Transform};
use verve_dom::canvas::{blur_pixels, premultiply, unpremultiply};
use verve_layout::FilterOp;

use crate::plan::{Command, Shape};

pub(crate) fn filter_group_len(commands: &[Command]) -> usize {
    let mut depth = 0_usize;
    for (at, command) in commands.iter().enumerate() {
        match command.shape {
            Shape::FilterBegin { .. } => depth += 1,
            Shape::FilterEnd => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    commands.len()
}

pub(crate) fn filter_margin(filters: &[FilterOp]) -> f32 {
    let mut m = 0.0_f32;
    for op in filters {
        match op {
            FilterOp::Blur(r) => m += (r * 3.).ceil(),
            FilterOp::DropShadow { offset, blur, .. } => {
                m += (blur * 3.).ceil() + offset[0].abs().max(offset[1].abs());
            }
            _ => {}
        }
    }
    m.min(128.)
}

/// Applies CSS `filter` / `backdrop-filter` operations to a premultiplied RGBA pixmap in place.
pub(crate) fn apply_filters(pixmap: &mut Pixmap, filters: &[FilterOp]) {
    for op in filters {
        match *op {
            FilterOp::Blur(radius) if radius > 0. => blur_pixels(pixmap, radius),
            FilterOp::DropShadow {
                offset,
                blur,
                color,
            } => {
                apply_drop_shadow(pixmap, offset, blur, color);
            }
            FilterOp::Brightness(_)
            | FilterOp::Contrast(_)
            | FilterOp::Grayscale(_)
            | FilterOp::Saturate(_)
            | FilterOp::Sepia(_)
            | FilterOp::Invert(_)
            | FilterOp::HueRotate(_)
            | FilterOp::Opacity(_) => apply_color_filter(pixmap, op),
            _ => {}
        }
    }
}

fn apply_drop_shadow(pixmap: &mut Pixmap, offset: [f32; 2], blur: f32, color: [f32; 4]) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let Some(mut shadow) = Pixmap::new(w, h) else {
        return;
    };
    let [sr, sg, sb, sa] = color;
    for (dst, src) in shadow
        .data_mut()
        .chunks_exact_mut(4)
        .zip(pixmap.data().chunks_exact(4))
    {
        let a = (f32::from(src[3]) / 255.) * sa;
        dst[0] = (sr * a * 255.).round().clamp(0., 255.) as u8;
        dst[1] = (sg * a * 255.).round().clamp(0., 255.) as u8;
        dst[2] = (sb * a * 255.).round().clamp(0., 255.) as u8;
        dst[3] = (a * 255.).round().clamp(0., 255.) as u8;
    }
    if blur > 0. {
        blur_pixels(&mut shadow, blur);
    }
    let Some(mut out) = Pixmap::new(w, h) else {
        return;
    };
    out.draw_pixmap(
        offset[0].round() as i32,
        offset[1].round() as i32,
        shadow.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    out.draw_pixmap(
        0,
        0,
        pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    *pixmap = out;
}

fn apply_color_filter(pixmap: &mut Pixmap, op: &FilterOp) {
    let data = pixmap.data_mut();
    unpremultiply(data);
    for px in data.chunks_exact_mut(4) {
        let mut r = f32::from(px[0]) / 255.;
        let mut g = f32::from(px[1]) / 255.;
        let mut b = f32::from(px[2]) / 255.;
        let mut a = f32::from(px[3]) / 255.;
        match *op {
            FilterOp::Brightness(v) => (r, g, b) = (r * v, g * v, b * v),
            FilterOp::Contrast(v) => {
                (r, g, b) = (
                    (r - 0.5) * v + 0.5,
                    (g - 0.5) * v + 0.5,
                    (b - 0.5) * v + 0.5,
                );
            }
            FilterOp::Grayscale(v) => {
                let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (r, g, b) = (
                    r * (1. - v) + lum * v,
                    g * (1. - v) + lum * v,
                    b * (1. - v) + lum * v,
                );
            }
            FilterOp::Saturate(v) => {
                let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (r, g, b) = (
                    lum + (r - lum) * v,
                    lum + (g - lum) * v,
                    lum + (b - lum) * v,
                );
            }
            FilterOp::Sepia(v) => {
                let nr = (0.393 * r + 0.769 * g + 0.189 * b).min(1.);
                let ng = (0.349 * r + 0.686 * g + 0.168 * b).min(1.);
                let nb = (0.272 * r + 0.534 * g + 0.131 * b).min(1.);
                (r, g, b) = (
                    r * (1. - v) + nr * v,
                    g * (1. - v) + ng * v,
                    b * (1. - v) + nb * v,
                );
            }
            FilterOp::Invert(v) => {
                (r, g, b) = (
                    r * (1. - v) + (1. - r) * v,
                    g * (1. - v) + (1. - g) * v,
                    b * (1. - v) + (1. - b) * v,
                );
            }
            FilterOp::HueRotate(rad) => {
                let (c, s) = (rad.cos(), rad.sin());
                let nr = r * (0.213 + c * 0.787 - s * 0.213)
                    + g * (0.715 - c * 0.715 - s * 0.715)
                    + b * (0.072 - c * 0.072 + s * 0.928);
                let ng = r * (0.213 - c * 0.213 + s * 0.143)
                    + g * (0.715 + c * 0.285 + s * 0.140)
                    + b * (0.072 - c * 0.072 - s * 0.283);
                let nb = r * (0.213 - c * 0.213 - s * 0.787)
                    + g * (0.715 - c * 0.715 + s * 0.715)
                    + b * (0.072 + c * 0.928 + s * 0.072);
                (r, g, b) = (nr, ng, nb);
            }
            FilterOp::Opacity(v) => a *= v,
            _ => {}
        }
        px[0] = (r.clamp(0., 1.) * 255.).round() as u8;
        px[1] = (g.clamp(0., 1.) * 255.).round() as u8;
        px[2] = (b.clamp(0., 1.) * 255.).round() as u8;
        px[3] = (a.clamp(0., 1.) * 255.).round() as u8;
    }
    premultiply(data);
}
