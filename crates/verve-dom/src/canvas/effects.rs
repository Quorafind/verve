//! Shadows and `filter: blur()`: a shape painted into a layer, blurred, and laid under or over
//! the canvas.
//!
//! tiny-skia has no blur, so three box passes stand in for a Gaussian.

use tiny_skia::{FillRule, Paint, Path, Pixmap, PixmapPaint, Shader, Transform};

use crate::canvas::context2d::DrawState;

/// How far past a shape its shadow's blur reaches, in blur radii, and a margin for antialiasing.
const SHADOW_REACH: f32 = 2.;
const BLUR_REACH: f32 = 3.;
const MARGIN: f32 = 2.;

/// A shadow: the shape painted in the shadow's color, blurred, and laid under the paint.
pub fn draw_shadow(pixmap: &mut Pixmap, geometry: &Path, rule: FillRule, draw: &DrawState) {
    let shadow = &draw.shadow;
    let reach = shadow.blur * SHADOW_REACH + MARGIN;
    let Some(area) = Area::around(geometry, (shadow.x, shadow.y), reach, pixmap) else {
        return;
    };
    let Some(mut layer) = area.layer() else {
        return;
    };
    let paint = Paint {
        shader: Shader::SolidColor(shadow.color),
        anti_alias: true,
        ..Paint::default()
    };
    let shifted =
        Transform::from_translate(shadow.x - area.left as f32, shadow.y - area.top as f32);
    layer.fill_path(geometry, &paint, rule, shifted, None);
    blur_pixels(&mut layer, shadow.blur / 2.);
    let pixel = PixmapPaint {
        opacity: draw.alpha,
        blend_mode: draw.composite,
        ..PixmapPaint::default()
    };
    area.lay(pixmap, &layer, &pixel, draw.clip.as_deref());
}

/// `filter: blur(px)`: the paint drawn into a layer and blurred before it lands.
pub fn draw_blurred(
    pixmap: &mut Pixmap,
    geometry: &Path,
    paint: &Paint<'_>,
    rule: FillRule,
    sigma: f32,
    draw: &DrawState,
) {
    let Some(area) = Area::around(geometry, (0., 0.), sigma * BLUR_REACH + MARGIN, pixmap) else {
        return;
    };
    let Some(mut layer) = area.layer() else {
        return;
    };
    let shifted = Transform::from_translate(-(area.left as f32), -(area.top as f32));
    layer.fill_path(geometry, paint, rule, shifted, None);
    blur_pixels(&mut layer, sigma);
    let pixel = PixmapPaint {
        blend_mode: paint.blend_mode,
        ..PixmapPaint::default()
    };
    area.lay(pixmap, &layer, &pixel, draw.clip.as_deref());
}

/// The blur radius of the `filter` property, when it is one the canvas supports.
pub fn blur_of(filter: &str) -> Option<f32> {
    let rest = filter.trim().strip_prefix("blur(")?.strip_suffix(')')?;
    let length = crate::css::length(rest, crate::css::ROOT_FONT_SIZE)?;
    (length > 0.).then_some(length)
}

/// The part of the canvas a blurred layer covers, in whole pixels.
struct Area {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Area {
    /// The geometry's box moved by `offset` and grown by `reach`, cut to the canvas.
    fn around(geometry: &Path, offset: (f32, f32), reach: f32, pixmap: &Pixmap) -> Option<Area> {
        let bounds = geometry.bounds();
        let area = Area {
            left: (bounds.left() + offset.0 - reach).floor().max(0.) as i32,
            top: (bounds.top() + offset.1 - reach).floor().max(0.) as i32,
            right: (bounds.right() + offset.0 + reach)
                .ceil()
                .min(pixmap.width() as f32) as i32,
            bottom: (bounds.bottom() + offset.1 + reach)
                .ceil()
                .min(pixmap.height() as f32) as i32,
        };
        (area.right > area.left && area.bottom > area.top).then_some(area)
    }

    fn layer(&self) -> Option<Pixmap> {
        Pixmap::new(
            (self.right - self.left) as u32,
            (self.bottom - self.top) as u32,
        )
    }

    fn lay(
        &self,
        pixmap: &mut Pixmap,
        layer: &Pixmap,
        paint: &PixmapPaint,
        clip: Option<&tiny_skia::Mask>,
    ) {
        pixmap.draw_pixmap(
            self.left,
            self.top,
            layer.as_ref(),
            paint,
            Transform::identity(),
            clip,
        );
    }
}

/// Three box blurs standing in for a Gaussian of `sigma`, on premultiplied pixels.
///
/// For large blur radii on sizable surfaces, downsamples into a smaller buffer before blurring
/// and bilinearly upsamples back: a wide Gaussian is strictly low-pass, so downsampling keeps
/// visual fidelity while cutting large-glow blur cost by 4x–16x.
pub fn blur_pixels(pixmap: &mut Pixmap, sigma: f32) {
    if sigma <= 0. {
        return;
    }
    let (width, height) = (pixmap.width() as usize, pixmap.height() as usize);
    if width == 0 || height == 0 {
        return;
    }
    let factor = if sigma >= 24. && width >= 64 && height >= 64 {
        4
    } else if sigma >= 8. && width >= 32 && height >= 32 {
        2
    } else {
        1
    };
    if factor > 1 {
        let dw = width.div_ceil(factor);
        let dh = height.div_ceil(factor);
        let mut small = downsample_box(pixmap.data(), width, height, dw, dh, factor);
        blur_buffer(&mut small, dw, dh, sigma / factor as f32);
        upsample_bilinear(&small, dw, dh, pixmap.data_mut(), width, height, factor);
        return;
    }
    blur_buffer(pixmap.data_mut(), width, height, sigma);
}

fn blur_buffer(data: &mut [u8], width: usize, height: usize, sigma: f32) {
    // Three box passes of width `w` have the variance of a Gaussian with `w² = 4σ² + 1`.
    let radius = ((((4. * sigma * sigma + 1.).sqrt() - 1.) / 2.).round() as usize).max(1);
    let mut scratch = vec![0u8; data.len()];
    let mut col_sums = vec![[0u32; 4]; width];
    for _ in 0..3 {
        box_pass_horizontal(data, &mut scratch, width, height, radius);
        box_pass_vertical(&scratch, data, width, height, radius, &mut col_sums);
    }
}

/// Horizontal box blur pass: single cache-friendly sweep per row across all 4 channels together.
fn box_pass_horizontal(source: &[u8], out: &mut [u8], width: usize, height: usize, radius: usize) {
    let r = radius.min(width.saturating_sub(1)).max(1);
    let window = (2 * r + 1) as u32;
    let row_bytes = width * 4;
    for y in 0..height {
        let row_src = &source[y * row_bytes..(y + 1) * row_bytes];
        let row_out = &mut out[y * row_bytes..(y + 1) * row_bytes];
        let mut sum = [0u32; 4];
        let init_end = (r + 1).min(width);
        for x in 0..init_end {
            let p = x * 4;
            sum[0] += u32::from(row_src[p]);
            sum[1] += u32::from(row_src[p + 1]);
            sum[2] += u32::from(row_src[p + 2]);
            sum[3] += u32::from(row_src[p + 3]);
        }
        for x in 0..width {
            let dst = x * 4;
            row_out[dst] = (sum[0] / window) as u8;
            row_out[dst + 1] = (sum[1] / window) as u8;
            row_out[dst + 2] = (sum[2] / window) as u8;
            row_out[dst + 3] = (sum[3] / window) as u8;
            if x >= r {
                let sub = (x - r) * 4;
                sum[0] -= u32::from(row_src[sub]);
                sum[1] -= u32::from(row_src[sub + 1]);
                sum[2] -= u32::from(row_src[sub + 2]);
                sum[3] -= u32::from(row_src[sub + 3]);
            }
            let add_x = x + r + 1;
            if add_x < width {
                let add = add_x * 4;
                sum[0] += u32::from(row_src[add]);
                sum[1] += u32::from(row_src[add + 1]);
                sum[2] += u32::from(row_src[add + 2]);
                sum[3] += u32::from(row_src[add + 3]);
            }
        }
    }
}

/// Row-major vertical box blur pass: keeps one `[u32; 4]` accumulator per column so memory reads
/// and writes stay strictly sequential along rows instead of striding vertically by `width`.
fn box_pass_vertical(
    source: &[u8],
    out: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    sums: &mut [[u32; 4]],
) {
    let r = radius.min(height.saturating_sub(1)).max(1);
    let window = (2 * r + 1) as u32;
    let row_bytes = width * 4;
    sums.fill([0u32; 4]);
    let init_end = (r + 1).min(height);
    for y in 0..init_end {
        let row = &source[y * row_bytes..(y + 1) * row_bytes];
        for (sum, px) in sums.iter_mut().zip(row.as_chunks::<4>().0) {
            sum[0] += u32::from(px[0]);
            sum[1] += u32::from(px[1]);
            sum[2] += u32::from(px[2]);
            sum[3] += u32::from(px[3]);
        }
    }
    for y in 0..height {
        let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
        for (sum, dst) in sums.iter().zip(dst_row.as_chunks_mut::<4>().0) {
            dst[0] = (sum[0] / window) as u8;
            dst[1] = (sum[1] / window) as u8;
            dst[2] = (sum[2] / window) as u8;
            dst[3] = (sum[3] / window) as u8;
        }
        if y >= r {
            let sub_row = &source[(y - r) * row_bytes..(y - r + 1) * row_bytes];
            for (sum, px) in sums.iter_mut().zip(sub_row.as_chunks::<4>().0) {
                sum[0] -= u32::from(px[0]);
                sum[1] -= u32::from(px[1]);
                sum[2] -= u32::from(px[2]);
                sum[3] -= u32::from(px[3]);
            }
        }
        let add_y = y + r + 1;
        if add_y < height {
            let add_row = &source[add_y * row_bytes..(add_y + 1) * row_bytes];
            for (sum, px) in sums.iter_mut().zip(add_row.as_chunks::<4>().0) {
                sum[0] += u32::from(px[0]);
                sum[1] += u32::from(px[1]);
                sum[2] += u32::from(px[2]);
                sum[3] += u32::from(px[3]);
            }
        }
    }
}

fn downsample_box(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    factor: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let y0 = dy * factor;
        let y1 = (y0 + factor).min(sh);
        for dx in 0..dw {
            let x0 = dx * factor;
            let x1 = (x0 + factor).min(sw);
            let mut acc = [0u32; 4];
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            for y in y0..y1 {
                let row = y * sw;
                for x in x0..x1 {
                    let p = (row + x) * 4;
                    acc[0] += u32::from(src[p]);
                    acc[1] += u32::from(src[p + 1]);
                    acc[2] += u32::from(src[p + 2]);
                    acc[3] += u32::from(src[p + 3]);
                }
            }
            let out = (dy * dw + dx) * 4;
            dst[out] = ((acc[0] + count / 2) / count) as u8;
            dst[out + 1] = ((acc[1] + count / 2) / count) as u8;
            dst[out + 2] = ((acc[2] + count / 2) / count) as u8;
            dst[out + 3] = ((acc[3] + count / 2) / count) as u8;
        }
    }
    dst
}

fn upsample_bilinear(
    src: &[u8],
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
    factor: usize,
) {
    let inv = 1.0 / factor as f32;
    let max_x = (sw - 1) as f32;
    let max_y = (sh - 1) as f32;
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * inv - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        let row0 = &src[y0 * sw * 4..(y0 + 1) * sw * 4];
        let row1 = &src[y1 * sw * 4..(y1 + 1) * sw * 4];
        let out_row = &mut dst[y * dw * 4..(y + 1) * dw * 4];
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * inv - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;
            let (p0, p1, o) = (x0 * 4, x1 * 4, x * 4);
            for c in 0..4 {
                let v = f32::from(row0[p0 + c]) * w00
                    + f32::from(row0[p1 + c]) * w10
                    + f32::from(row1[p0 + c]) * w01
                    + f32::from(row1[p1 + c]) * w11;
                out_row[o + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}
