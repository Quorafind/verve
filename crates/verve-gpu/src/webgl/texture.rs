//! WebGL texture format translation, pixel unpacking (`UNPACK_FLIP_Y`, RGB→RGBA expansion,
//! premultiplied alpha), and mipmap generation.

use super::constants as gl;

/// Resolved `wgpu::TextureFormat` and byte stride per texel for a WebGL texture.
#[derive(Clone, Copy, Debug)]
pub struct TexFormatInfo {
    pub wgpu_format: wgpu::TextureFormat,
    pub dst_bpp: u32,
    pub is_depth: bool,
}

/// Maps WebGL `(internalformat, format, type)` to a `wgpu::TextureFormat`.
///
/// Formats unsupported natively by `wgpu` (such as 3-channel `RGB8` / `RGB16F` / `RGB32F`,
/// `LUMINANCE`, `LUMINANCE_ALPHA`, `ALPHA`) are transparently promoted to 4-channel RGBA formats.
#[allow(clippy::too_many_lines)]
pub fn resolve_texture_format(internal_format: u32, format: u32, pixel_type: u32) -> TexFormatInfo {
    use wgpu::TextureFormat as Tf;
    match internal_format {
        gl::R8 => TexFormatInfo {
            wgpu_format: Tf::R8Unorm,
            dst_bpp: 1,
            is_depth: false,
        },
        gl::R8_SNORM => TexFormatInfo {
            wgpu_format: Tf::R8Snorm,
            dst_bpp: 1,
            is_depth: false,
        },
        gl::R16F => TexFormatInfo {
            wgpu_format: Tf::R16Float,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::R32F => TexFormatInfo {
            wgpu_format: Tf::R32Float,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::R8UI => TexFormatInfo {
            wgpu_format: Tf::R8Uint,
            dst_bpp: 1,
            is_depth: false,
        },
        gl::R8I => TexFormatInfo {
            wgpu_format: Tf::R8Sint,
            dst_bpp: 1,
            is_depth: false,
        },
        gl::R16UI => TexFormatInfo {
            wgpu_format: Tf::R16Uint,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::R16I => TexFormatInfo {
            wgpu_format: Tf::R16Sint,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::R32UI => TexFormatInfo {
            wgpu_format: Tf::R32Uint,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::R32I => TexFormatInfo {
            wgpu_format: Tf::R32Sint,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RG8 => TexFormatInfo {
            wgpu_format: Tf::Rg8Unorm,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::RG8_SNORM => TexFormatInfo {
            wgpu_format: Tf::Rg8Snorm,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::RG16F => TexFormatInfo {
            wgpu_format: Tf::Rg16Float,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RG32F => TexFormatInfo {
            wgpu_format: Tf::Rg32Float,
            dst_bpp: 8,
            is_depth: false,
        },
        gl::RG8UI => TexFormatInfo {
            wgpu_format: Tf::Rg8Uint,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::RG8I => TexFormatInfo {
            wgpu_format: Tf::Rg8Sint,
            dst_bpp: 2,
            is_depth: false,
        },
        gl::RG16UI => TexFormatInfo {
            wgpu_format: Tf::Rg16Uint,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RG16I => TexFormatInfo {
            wgpu_format: Tf::Rg16Sint,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RG32UI => TexFormatInfo {
            wgpu_format: Tf::Rg32Uint,
            dst_bpp: 8,
            is_depth: false,
        },
        gl::RG32I => TexFormatInfo {
            wgpu_format: Tf::Rg32Sint,
            dst_bpp: 8,
            is_depth: false,
        },
        gl::SRGB | gl::SRGB8 | gl::SRGB8_ALPHA8 => TexFormatInfo {
            wgpu_format: Tf::Rgba8UnormSrgb,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGBA8_SNORM => TexFormatInfo {
            wgpu_format: Tf::Rgba8Snorm,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGB16F | gl::RGBA16F => TexFormatInfo {
            wgpu_format: Tf::Rgba16Float,
            dst_bpp: 8,
            is_depth: false,
        },
        gl::RGB32F | gl::RGBA32F => TexFormatInfo {
            wgpu_format: Tf::Rgba32Float,
            dst_bpp: 16,
            is_depth: false,
        },
        gl::R11F_G11F_B10F => TexFormatInfo {
            wgpu_format: Tf::Rg11b10Ufloat,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGB9_E5 => TexFormatInfo {
            wgpu_format: Tf::Rgb9e5Ufloat,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGB10_A2 => TexFormatInfo {
            wgpu_format: Tf::Rgb10a2Unorm,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGBA8UI => TexFormatInfo {
            wgpu_format: Tf::Rgba8Uint,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGBA8I => TexFormatInfo {
            wgpu_format: Tf::Rgba8Sint,
            dst_bpp: 4,
            is_depth: false,
        },
        gl::RGBA16UI => TexFormatInfo {
            wgpu_format: Tf::Rgba16Uint,
            dst_bpp: 8,
            is_depth: false,
        },
        gl::RGBA16I => TexFormatInfo {
            wgpu_format: Tf::Rgba16Sint,
            dst_bpp: 8,
            is_depth: false,
        },
        gl::RGBA32UI => TexFormatInfo {
            wgpu_format: Tf::Rgba32Uint,
            dst_bpp: 16,
            is_depth: false,
        },
        gl::RGBA32I => TexFormatInfo {
            wgpu_format: Tf::Rgba32Sint,
            dst_bpp: 16,
            is_depth: false,
        },
        gl::DEPTH_COMPONENT16 => TexFormatInfo {
            wgpu_format: Tf::Depth16Unorm,
            dst_bpp: 2,
            is_depth: true,
        },
        gl::DEPTH_COMPONENT | gl::DEPTH_COMPONENT24 => TexFormatInfo {
            wgpu_format: Tf::Depth24Plus,
            dst_bpp: 4,
            is_depth: true,
        },
        gl::DEPTH_COMPONENT32F => TexFormatInfo {
            wgpu_format: Tf::Depth32Float,
            dst_bpp: 4,
            is_depth: true,
        },
        gl::DEPTH_STENCIL | gl::DEPTH24_STENCIL8 | gl::DEPTH32F_STENCIL8 => TexFormatInfo {
            wgpu_format: Tf::Depth24PlusStencil8,
            dst_bpp: 4,
            is_depth: true,
        },
        gl::STENCIL_INDEX8 => TexFormatInfo {
            wgpu_format: Tf::Stencil8,
            dst_bpp: 1,
            is_depth: true,
        },
        gl::RED => match pixel_type {
            gl::FLOAT => TexFormatInfo {
                wgpu_format: Tf::R32Float,
                dst_bpp: 4,
                is_depth: false,
            },
            gl::HALF_FLOAT | gl::HALF_FLOAT_OES => TexFormatInfo {
                wgpu_format: Tf::R16Float,
                dst_bpp: 2,
                is_depth: false,
            },
            _ => TexFormatInfo {
                wgpu_format: Tf::R8Unorm,
                dst_bpp: 1,
                is_depth: false,
            },
        },
        gl::RG => match pixel_type {
            gl::FLOAT => TexFormatInfo {
                wgpu_format: Tf::Rg32Float,
                dst_bpp: 8,
                is_depth: false,
            },
            gl::HALF_FLOAT | gl::HALF_FLOAT_OES => TexFormatInfo {
                wgpu_format: Tf::Rg16Float,
                dst_bpp: 4,
                is_depth: false,
            },
            _ => TexFormatInfo {
                wgpu_format: Tf::Rg8Unorm,
                dst_bpp: 2,
                is_depth: false,
            },
        },
        gl::RGB
        | gl::RGBA
        | gl::RGB8
        | gl::RGBA8
        | gl::LUMINANCE
        | gl::LUMINANCE_ALPHA
        | gl::ALPHA => match pixel_type {
            gl::FLOAT => TexFormatInfo {
                wgpu_format: Tf::Rgba32Float,
                dst_bpp: 16,
                is_depth: false,
            },
            gl::HALF_FLOAT | gl::HALF_FLOAT_OES => TexFormatInfo {
                wgpu_format: Tf::Rgba16Float,
                dst_bpp: 8,
                is_depth: false,
            },
            _ => TexFormatInfo {
                wgpu_format: Tf::Rgba8Unorm,
                dst_bpp: 4,
                is_depth: false,
            },
        },
        _ => match format {
            gl::DEPTH_COMPONENT => TexFormatInfo {
                wgpu_format: Tf::Depth24Plus,
                dst_bpp: 4,
                is_depth: true,
            },
            gl::DEPTH_STENCIL => TexFormatInfo {
                wgpu_format: Tf::Depth24PlusStencil8,
                dst_bpp: 4,
                is_depth: true,
            },
            _ => TexFormatInfo {
                wgpu_format: Tf::Rgba8Unorm,
                dst_bpp: 4,
                is_depth: false,
            },
        },
    }
}

/// Converts source WebGL pixel bytes into tightly packed bytes matching `dst.wgpu_format`,
/// applying `UNPACK_FLIP_Y_WEBGL`, `UNPACK_PREMULTIPLY_ALPHA_WEBGL`, `UNPACK_ALIGNMENT`, and
/// channel expansion (`RGB`→`RGBA`, `LUMINANCE`→`RGBA`, `ALPHA`→`RGBA`, float/half conversions).
#[allow(clippy::too_many_arguments)]
pub fn unpack_pixels(
    src: &[u8],
    width: u32,
    height: u32,
    src_format: u32,
    src_type: u32,
    dst: TexFormatInfo,
    flip_y: bool,
    premul: bool,
    unpack_align: u32,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let dst_bpp = dst.dst_bpp as usize;
    let mut out = vec![0u8; w * h * dst_bpp];
    if w == 0 || h == 0 || src.is_empty() {
        return out;
    }
    let src_channels = format_channels(src_format);
    let src_comp_bytes = type_component_bytes(src_type);
    let src_bpp = src_channels * src_comp_bytes;
    let align = (unpack_align as usize).clamp(1, 8);
    let src_row_stride = (w * src_bpp).div_ceil(align) * align;

    for y in 0..h {
        let src_y = if flip_y { h - 1 - y } else { y };
        let row_start = src_y * src_row_stride;
        if row_start >= src.len() {
            continue;
        }
        let dst_row = &mut out[y * w * dst_bpp..(y + 1) * w * dst_bpp];
        if src_bpp == dst_bpp
            && matches!(
                src_format,
                gl::RGBA | gl::RGBA_INTEGER | gl::RED | gl::RED_INTEGER | gl::RG | gl::RG_INTEGER
            )
        {
            let avail = (src.len() - row_start).min(w * dst_bpp);
            dst_row[..avail].copy_from_slice(&src[row_start..row_start + avail]);
            if premul && dst.wgpu_format == wgpu::TextureFormat::Rgba8Unorm {
                premultiply_rgba8(dst_row);
            }
            continue;
        }
        convert_row(
            &src[row_start..],
            dst_row,
            w,
            src_format,
            src_type,
            dst,
            premul,
        );
    }
    out
}

#[allow(clippy::too_many_lines)]
fn convert_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    src_format: u32,
    src_type: u32,
    info: TexFormatInfo,
    premul: bool,
) {
    match (src_format, src_type, info.wgpu_format) {
        (
            gl::RGB,
            gl::UNSIGNED_BYTE,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb,
        ) => {
            for x in 0..width {
                let s = x * 3;
                let d = x * 4;
                if s + 3 <= src.len() {
                    dst[d] = src[s];
                    dst[d + 1] = src[s + 1];
                    dst[d + 2] = src[s + 2];
                    dst[d + 3] = 255;
                }
            }
        }
        (
            gl::LUMINANCE,
            gl::UNSIGNED_BYTE,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb,
        ) => {
            for x in 0..width {
                if x < src.len() {
                    let l = src[x];
                    let d = x * 4;
                    dst[d] = l;
                    dst[d + 1] = l;
                    dst[d + 2] = l;
                    dst[d + 3] = 255;
                }
            }
        }
        (
            gl::LUMINANCE_ALPHA,
            gl::UNSIGNED_BYTE,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb,
        ) => {
            for x in 0..width {
                let s = x * 2;
                let d = x * 4;
                if s + 2 <= src.len() {
                    let l = src[s];
                    let a = src[s + 1];
                    dst[d] = l;
                    dst[d + 1] = l;
                    dst[d + 2] = l;
                    dst[d + 3] = a;
                }
            }
            if premul {
                premultiply_rgba8(dst);
            }
        }
        (
            gl::ALPHA,
            gl::UNSIGNED_BYTE,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb,
        ) => {
            for x in 0..width {
                if x < src.len() {
                    dst[x * 4 + 3] = src[x];
                }
            }
        }
        (gl::RGB, gl::FLOAT, wgpu::TextureFormat::Rgba32Float) => {
            let one = 1.0f32.to_le_bytes();
            for x in 0..width {
                let s = x * 12;
                let d = x * 16;
                if s + 12 <= src.len() {
                    dst[d..d + 12].copy_from_slice(&src[s..s + 12]);
                    dst[d + 12..d + 16].copy_from_slice(&one);
                }
            }
        }
        (gl::RGB, gl::HALF_FLOAT | gl::HALF_FLOAT_OES, wgpu::TextureFormat::Rgba16Float) => {
            let one = half::f16::from_f32(1.0).to_le_bytes();
            for x in 0..width {
                let s = x * 6;
                let d = x * 8;
                if s + 6 <= src.len() {
                    dst[d..d + 6].copy_from_slice(&src[s..s + 6]);
                    dst[d + 6..d + 8].copy_from_slice(&one);
                }
            }
        }
        (gl::RGBA, gl::FLOAT, wgpu::TextureFormat::Rgba16Float) => {
            for x in 0..width {
                let s = x * 16;
                let d = x * 8;
                if s + 16 <= src.len() {
                    for c in 0..4 {
                        let f = f32::from_le_bytes([
                            src[s + c * 4],
                            src[s + c * 4 + 1],
                            src[s + c * 4 + 2],
                            src[s + c * 4 + 3],
                        ]);
                        let h = half::f16::from_f32(f).to_le_bytes();
                        dst[d + c * 2] = h[0];
                        dst[d + c * 2 + 1] = h[1];
                    }
                }
            }
        }
        (gl::RGB, gl::FLOAT, wgpu::TextureFormat::Rgba16Float) => {
            let one = half::f16::from_f32(1.0).to_le_bytes();
            for x in 0..width {
                let s = x * 12;
                let d = x * 8;
                if s + 12 <= src.len() {
                    for c in 0..3 {
                        let f = f32::from_le_bytes([
                            src[s + c * 4],
                            src[s + c * 4 + 1],
                            src[s + c * 4 + 2],
                            src[s + c * 4 + 3],
                        ]);
                        let h = half::f16::from_f32(f).to_le_bytes();
                        dst[d + c * 2] = h[0];
                        dst[d + c * 2 + 1] = h[1];
                    }
                    dst[d + 6..d + 8].copy_from_slice(&one);
                }
            }
        }
        _ => {
            let avail = src.len().min(dst.len());
            dst[..avail].copy_from_slice(&src[..avail]);
        }
    }
}

fn premultiply_rgba8(pixels: &mut [u8]) {
    for px in pixels.chunks_exact_mut(4) {
        let a = u32::from(px[3]);
        for ch in &mut px[..3] {
            *ch = ((u32::from(*ch) * a + 127) / 255) as u8;
        }
    }
}

fn format_channels(format: u32) -> usize {
    match format {
        gl::ALPHA | gl::LUMINANCE | gl::RED | gl::RED_INTEGER | gl::DEPTH_COMPONENT => 1,
        gl::LUMINANCE_ALPHA | gl::RG | gl::RG_INTEGER => 2,
        gl::RGB | gl::RGB_INTEGER => 3,
        _ => 4,
    }
}

fn type_component_bytes(ty: u32) -> usize {
    match ty {
        gl::UNSIGNED_BYTE | gl::BYTE => 1,
        gl::UNSIGNED_SHORT | gl::SHORT | gl::HALF_FLOAT | gl::HALF_FLOAT_OES => 2,
        gl::FLOAT | gl::INT | gl::UNSIGNED_INT | gl::UNSIGNED_INT_24_8 => 4,
        _ => 1,
    }
}

/// Box-downsamples an RGBA8 image by 2× for CPU mipmap generation.
pub fn downsample_rgba8(src: &[u8], width: u32, height: u32) -> (u32, u32, Vec<u8>) {
    let nw = (width / 2).max(1);
    let nh = (height / 2).max(1);
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        for x in 0..nw {
            let sx = (x * 2).min(width - 1);
            let sy = (y * 2).min(height - 1);
            let sx1 = (sx + 1).min(width - 1);
            let sy1 = (sy + 1).min(height - 1);
            let coords = [(sx, sy), (sx1, sy), (sx, sy1), (sx1, sy1)];
            let mut sum = [0u32; 4];
            for (cx, cy) in coords {
                let idx = ((cy * width + cx) * 4) as usize;
                for c in 0..4 {
                    sum[c] += u32::from(src[idx + c]);
                }
            }
            let dst = ((y * nw + x) * 4) as usize;
            for c in 0..4 {
                out[dst + c] = ((sum[c] + 2) / 4) as u8;
            }
        }
    }
    (nw, nh, out)
}

/// Computes full mipmap level count for a `(width, height)` texture.
pub fn mip_count(width: u32, height: u32) -> u32 {
    let max_dim = width.max(height).max(1);
    32 - max_dim.leading_zeros()
}
