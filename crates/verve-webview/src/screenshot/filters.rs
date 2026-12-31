//! CSS filters on a picture: where a filter group ends, how far its blur and shadows reach,
//! and each filter function applied to a pixmap.

#[cfg(feature = "svg-filters")]
use image::{
    ExtendedColorType, ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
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
            #[cfg(feature = "svg-filters")]
            FilterOp::SvgFilter { margin, .. } => m += margin.max(0.),
            _ => {}
        }
    }
    m.min(128.)
}

/// Applies CSS `filter` / `backdrop-filter` operations to a premultiplied RGBA pixmap in place.
pub(crate) fn apply_filters(pixmap: &mut Pixmap, filters: &[FilterOp]) {
    for op in filters {
        match op {
            FilterOp::Blur(radius) if *radius > 0. => blur_pixels(pixmap, *radius),
            FilterOp::DropShadow {
                offset,
                blur,
                color,
            } => {
                apply_drop_shadow(pixmap, *offset, *blur, *color);
            }
            #[cfg(feature = "svg-filters")]
            FilterOp::SvgFilter {
                id, defs, scale, ..
            } => {
                apply_svg_filter(pixmap, id, defs, *scale);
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

#[cfg(feature = "svg-filters")]
fn apply_svg_filter(pixmap: &mut Pixmap, id: &str, defs: &str, scale: f32) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let mut straight = pixmap.data().to_vec();
    unpremultiply(&mut straight);
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter);
    if encoder
        .write_image(&straight, w, h, ExtendedColorType::Rgba8)
        .is_err()
    {
        return;
    }
    if let Some(filtered) = verve_layout::apply_svg_filter_png(png, w, h, id, defs, scale)
        && filtered.len() == pixmap.data().len()
    {
        pixmap.data_mut().copy_from_slice(&filtered);
    }
}

/// The most pixels a backdrop is carried on for beyond each of its edges.
const MOST_MIRRORED: f32 = 512.;

/// `backdrop` as `backdrop-filter` shows it. What is past its edges is the backdrop mirrored, so
/// that nothing of what is around the element, or of what is not there at all, is blurred into
/// it (Filter Effects 2 §2, `edgeMode="mirror"`).
pub(crate) fn filter_backdrop(backdrop: &Pixmap, filters: &[FilterOp]) -> Option<Pixmap> {
    let blurs: f32 = filters
        .iter()
        .map(|op| match op {
            FilterOp::Blur(radius) => (radius * 3.).ceil().max(0.),
            #[cfg(feature = "svg-filters")]
            FilterOp::SvgFilter { margin, .. } => margin.max(0.),
            _ => 0.,
        })
        .sum();
    let margin = blurs.min(MOST_MIRRORED) as usize;
    if margin == 0 {
        let mut out = backdrop.clone();
        apply_filters(&mut out, filters);
        return Some(out);
    }
    let (width, height) = (backdrop.width() as usize, backdrop.height() as usize);
    let (wide, high) = (width + 2 * margin, height + 2 * margin);
    // Where pixel `at` of the wider picture comes from, on an axis `len` pixels long.
    let mirrored = |at: usize, len: usize| {
        let period = 2 * len;
        let turn = (at + period - margin % period) % period;
        if turn < len { turn } else { period - 1 - turn }
    };
    let mut around = Pixmap::new(wide as u32, high as u32)?;
    for (y, row) in around.data_mut().chunks_exact_mut(wide * 4).enumerate() {
        let from = mirrored(y, height) * width * 4;
        let source = &backdrop.data()[from..from + width * 4];
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let from = mirrored(x, width) * 4;
            pixel.copy_from_slice(&source[from..from + 4]);
        }
    }
    apply_filters(&mut around, filters);
    let mut out = Pixmap::new(width as u32, height as u32)?;
    for (y, row) in out.data_mut().chunks_exact_mut(width * 4).enumerate() {
        let from = ((y + margin) * wide + margin) * 4;
        row.copy_from_slice(&around.data()[from..from + width * 4]);
    }
    Some(out)
}

fn apply_drop_shadow(pixmap: &mut Pixmap, offset: [f32; 2], blur: f32, color: [f32; 4]) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let Some(mut shadow) = Pixmap::new(w, h) else {
        return;
    };
    let [sr, sg, sb, sa] = color;
    for (dst, src) in shadow
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pixmap.data().as_chunks::<4>().0)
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
    for px in data.as_chunks_mut::<4>().0 {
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
