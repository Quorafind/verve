//! Offscreen GPU render target and reusable CPU staging readback for `<canvas>` frames.
//!
//! Rendering writes into a `wgpu::Texture`; once per frame commit (and only when dirty), the
//! texture is copied into a reusable `MAP_READ` staging buffer, unpadded from the 256-byte row
//! alignment, and normalized to premultiplied RGBA8 for `verve-dom`'s `CanvasFrame`.

use std::sync::mpsc;

use half::f16;

use crate::GpuError;

/// Maximum texture dimension allowed for a canvas backing surface (matches Chrome and Canvas2D).
pub const MAX_SURFACE_SIDE: u32 = 16384;
/// Maximum total pixels allowed for a canvas backing surface.
pub const MAX_SURFACE_PIXELS: u64 = 268_435_456;

/// Compositing alpha mode of a GPU canvas surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceAlpha {
    Opaque,
    #[default]
    Premultiplied,
}

/// Offscreen color target paired with a reusable readback staging buffer.
pub struct OffscreenSurface {
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
    alpha: SurfaceAlpha,
    texture: Option<wgpu::Texture>,
    staging: Option<wgpu::Buffer>,
    staging_bytes: u64,
    dirty: bool,
    #[cfg(windows)]
    export: Option<Box<crate::dxgi::Pool>>,
}

impl OffscreenSurface {
    /// Creates an empty offscreen surface descriptor; the GPU texture is allocated on first resize
    /// or `ensure_texture`.
    pub fn new(
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        usage: wgpu::TextureUsages,
        alpha: SurfaceAlpha,
    ) -> Self {
        Self {
            width,
            height,
            format,
            usage: usage | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            alpha,
            texture: None,
            staging: None,
            staging_bytes: 0,
            dirty: false,
            #[cfg(windows)]
            export: None,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    pub fn alpha(&self) -> SurfaceAlpha {
        self.alpha
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// 只放弃合成缓存。元素重新接入 DOM 时仍须发布脚本最后绘制的内容。
    pub(crate) fn detach_presentation(&mut self) {
        #[cfg(windows)]
        {
            self.export = None;
        }
        self.release_staging();
        if self.texture.is_some() {
            self.mark_dirty();
        }
    }

    /// Reconfigures format, usage, or alpha mode, dropping the current texture so it reallocates.
    pub fn configure(
        &mut self,
        format: wgpu::TextureFormat,
        usage: wgpu::TextureUsages,
        alpha: SurfaceAlpha,
    ) {
        let full_usage =
            usage | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT;
        if self.format != format || self.usage != full_usage || self.alpha != alpha {
            self.format = format;
            self.usage = full_usage;
            self.alpha = alpha;
            self.unconfigure();
            self.dirty = true;
        }
    }

    /// Updates surface dimensions, releasing old textures if the size changed.
    pub fn resize(&mut self, width: u32, height: u32) {
        if self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.texture = None;
            #[cfg(windows)]
            {
                self.export = None;
            }
            self.dirty = true;
        }
    }

    /// Drops the GPU texture and staging buffer immediately.
    pub fn unconfigure(&mut self) {
        self.texture = None;
        #[cfg(windows)]
        {
            self.export = None;
        }
        self.release_staging();
        self.dirty = false;
    }

    pub(crate) fn release_staging(&mut self) -> bool {
        self.staging_bytes = 0;
        self.staging.take().is_some()
    }

    /// Whether the current dimensions are non-zero and within browser safety bounds.
    pub fn has_valid_size(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= MAX_SURFACE_SIDE
            && self.height <= MAX_SURFACE_SIDE
            && u64::from(self.width) * u64::from(self.height) <= MAX_SURFACE_PIXELS
    }

    /// Ensures the offscreen `wgpu::Texture` exists for the current size and format.
    pub fn ensure_texture(&mut self, device: &wgpu::Device) -> Option<&wgpu::Texture> {
        if !self.has_valid_size() {
            self.texture = None;
            return None;
        }
        if self.texture.is_none() {
            let max_dim = device.limits().max_texture_dimension_2d;
            if self.width > max_dim || self.height > max_dim {
                return None;
            }
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("verve-canvas-surface"),
                size: wgpu::Extent3d {
                    width: self.width,
                    height: self.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                // Windows 合成器按像素读取画布，JS 可见的使用标志仍取自原始配置。
                #[cfg(windows)]
                usage: self.usage | wgpu::TextureUsages::TEXTURE_BINDING,
                #[cfg(not(windows))]
                usage: self.usage,
                view_formats: &[],
            });
            self.texture = Some(texture);
        }
        self.texture.as_ref()
    }

    /// Borrows the backing texture if allocated.
    pub fn texture(&self) -> Option<&wgpu::Texture> {
        self.texture.as_ref()
    }

    #[cfg(windows)]
    pub(crate) fn export_dxgi(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<std::sync::Arc<crate::dxgi::CanvasTexture>> {
        if !self.dirty || u64::from(self.width) * u64::from(self.height) > 64 * 1024 * 1024 {
            return None;
        }
        let src = self.texture.as_ref()?;
        if self.export.is_none() {
            self.export = Some(Box::new(crate::dxgi::Pool::new(device, src, self.alpha)?));
        }
        // 失败时保留脏位，允许同一帧回到原有软件读回路径。
        let frame = self.export.as_mut()?.publish(device, queue)?;
        self.clear_dirty();
        Some(frame)
    }
}

/// Metadata returned by [`OffscreenSurface::encode_readback_copy`] to complete CPU mapping once
/// the command encoder has been submitted.
pub struct ReadbackTicket {
    pub width: u32,
    pub height: u32,
    pub padded_row: u32,
    pub total_bytes: u64,
}

impl OffscreenSurface {
    /// Records `copy_texture_to_buffer` into an existing `encoder` so callers can combine render
    /// passes and readback copies into a single `queue.submit`.
    pub fn encode_readback_copy(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<Option<ReadbackTicket>, GpuError> {
        let Some(bytes_per_pixel) = format_bytes_per_pixel(self.format) else {
            return Err(GpuError::validation(format!(
                "Unsupported canvas readback format: {:?}",
                self.format
            )));
        };
        if !self.has_valid_size() || self.texture.is_none() {
            return Ok(None);
        }
        let padded_row = align_row_bytes(self.width * bytes_per_pixel);
        let total_bytes = u64::from(padded_row) * u64::from(self.height);
        self.ensure_staging(device, total_bytes);
        let (Some(texture), Some(staging)) = (self.texture.as_ref(), self.staging.as_ref()) else {
            return Ok(None);
        };
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        Ok(Some(ReadbackTicket {
            width: self.width,
            height: self.height,
            padded_row,
            total_bytes,
        }))
    }

    /// Maps the staging buffer populated by [`Self::encode_readback_copy`] and returns packed
    /// premultiplied RGBA8 pixels.
    pub fn finish_readback(
        &self,
        device: &wgpu::Device,
        ticket: ReadbackTicket,
        flip_y: bool,
    ) -> Result<Vec<u8>, GpuError> {
        let staging = self
            .staging
            .as_ref()
            .ok_or_else(|| GpuError::internal("Missing staging buffer for readback"))?;
        let slice = staging.slice(0..ticket.total_bytes);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv()
            .map_err(|_| GpuError::internal("Readback channel closed unexpectedly"))?
            .map_err(|err| GpuError::internal(format!("Failed to map readback buffer: {err}")))?;

        let mapped = slice.get_mapped_range();
        let pixels = unpack_rgba8(
            &mapped,
            ticket.width,
            ticket.height,
            ticket.padded_row as usize,
            self.format,
            self.alpha,
            flip_y,
        );
        drop(mapped);
        staging.unmap();
        Ok(pixels)
    }

    /// Maps the staging buffer populated by [`Self::encode_readback_copy`] and writes straight-
    /// alpha BGRA8 pixels directly into `dst` (with row stride `dst_stride`, e.g. a locked macOS
    /// `IOSurface`) without allocating an intermediate `Vec<u8>`.
    pub fn finish_readback_into_bgra_strided(
        &self,
        device: &wgpu::Device,
        ticket: ReadbackTicket,
        flip_y: bool,
        dst: &mut [u8],
        dst_stride: usize,
    ) -> Result<(), GpuError> {
        let row_bytes = (ticket.width as usize)
            .checked_mul(4)
            .ok_or_else(|| GpuError::validation("Surface width overflow"))?;
        let required = dst_stride
            .checked_mul(ticket.height as usize)
            .ok_or_else(|| GpuError::validation("Surface stride overflow"))?;
        if dst_stride < row_bytes || dst.len() < required {
            return Err(GpuError::validation(
                "Destination shared surface slice too small for readback",
            ));
        }
        let staging = self
            .staging
            .as_ref()
            .ok_or_else(|| GpuError::internal("Missing staging buffer for readback"))?;
        let slice = staging.slice(0..ticket.total_bytes);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv()
            .map_err(|_| GpuError::internal("Readback channel closed unexpectedly"))?
            .map_err(|err| GpuError::internal(format!("Failed to map readback buffer: {err}")))?;

        let mapped = slice.get_mapped_range();
        unpack_straight_bgra8_strided(
            &mapped,
            ticket.width,
            ticket.height,
            ticket.padded_row as usize,
            self.format,
            self.alpha,
            flip_y,
            dst,
            dst_stride,
        );
        drop(mapped);
        staging.unmap();
        Ok(())
    }

    /// Reads the current offscreen texture back directly into a strided straight-alpha BGRA8
    /// destination slice (such as a locked cross-process shared surface).
    pub fn readback_bgra_strided(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        flip_y: bool,
        dst: &mut [u8],
        dst_stride: usize,
    ) -> Result<Option<(u32, u32)>, GpuError> {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("verve-surface-direct-readback"),
        });
        let Some(ticket) = self.encode_readback_copy(device, &mut encoder)? else {
            return Ok(None);
        };
        queue.submit(Some(encoder.finish()));
        let size = (ticket.width, ticket.height);
        self.finish_readback_into_bgra_strided(device, ticket, flip_y, dst, dst_stride)?;
        Ok(Some(size))
    }

    /// Reads the current offscreen texture back to CPU as premultiplied RGBA8 pixels.
    ///
    /// When `flip_y` is true, rows are reversed vertically (converting bottom-left OpenGL
    /// coordinates to top-left canvas coordinates).
    pub fn readback_premultiplied_rgba8(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        flip_y: bool,
    ) -> Result<Option<Vec<u8>>, GpuError> {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("verve-surface-readback"),
        });
        let Some(ticket) = self.encode_readback_copy(device, &mut encoder)? else {
            return Ok(None);
        };
        queue.submit(Some(encoder.finish()));
        self.finish_readback(device, ticket, flip_y).map(Some)
    }

    fn ensure_staging(&mut self, device: &wgpu::Device, required: u64) {
        if self.staging.is_some() && self.staging_bytes >= required {
            return;
        }
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("verve-canvas-readback"),
            size: required,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.staging = Some(buffer);
        self.staging_bytes = required;
    }
}

/// Aligns a row byte stride up to `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` (256 bytes).
pub fn align_row_bytes(unpadded: u32) -> u32 {
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    unpadded.div_ceil(align) * align
}

fn format_bytes_per_pixel(format: wgpu::TextureFormat) -> Option<u32> {
    match format {
        wgpu::TextureFormat::Rgba8Unorm
        | wgpu::TextureFormat::Rgba8UnormSrgb
        | wgpu::TextureFormat::Bgra8Unorm
        | wgpu::TextureFormat::Bgra8UnormSrgb => Some(4),
        wgpu::TextureFormat::Rgba16Float => Some(8),
        _ => None,
    }
}

fn unpack_rgba8(
    raw: &[u8],
    width: u32,
    height: u32,
    padded_row: usize,
    format: wgpu::TextureFormat,
    alpha: SurfaceAlpha,
    flip_y: bool,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let total = row_bytes * h;
    // Fast path: tightly packed premultiplied RGBA8 without vertical flip is a single memcpy.
    if matches!(
        format,
        wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb
    ) && !flip_y
        && alpha == SurfaceAlpha::Premultiplied
        && padded_row == row_bytes
    {
        return raw[..total].to_vec();
    }
    let mut out = Vec::with_capacity(total);
    for y in 0..h {
        let src_y = if flip_y { h - 1 - y } else { y };
        let src_off = src_y * padded_row;
        let start = out.len();
        match format {
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => {
                out.extend_from_slice(&raw[src_off..src_off + row_bytes]);
            }
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => {
                let src_row = &raw[src_off..src_off + row_bytes];
                for src in src_row.as_chunks::<4>().0 {
                    out.extend_from_slice(&[src[2], src[1], src[0], src[3]]);
                }
            }
            wgpu::TextureFormat::Rgba16Float => {
                let src_row = &raw[src_off..src_off + w * 8];
                for src in src_row.as_chunks::<8>().0 {
                    for ch in 0..4 {
                        let bits = u16::from_le_bytes([src[ch * 2], src[ch * 2 + 1]]);
                        let v = f16::from_bits(bits).to_f32().clamp(0.0, 1.0);
                        out.push((v * 255.0 + 0.5) as u8);
                    }
                }
            }
            _ => out.resize(start + row_bytes, 0),
        }
        if alpha == SurfaceAlpha::Opaque {
            for px in out[start..start + row_bytes].as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
    }
    out
}

#[inline]
fn unpremul_channel(c: u8, a: u8) -> u8 {
    if a == 0 {
        0
    } else if a == 255 {
        c
    } else {
        ((u16::from(c) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8
    }
}

fn unpack_straight_bgra8_row(
    src_row: &[u8],
    dst_row: &mut [u8],
    format: wgpu::TextureFormat,
    alpha: SurfaceAlpha,
) {
    match format {
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
            if alpha == SurfaceAlpha::Opaque =>
        {
            dst_row.copy_from_slice(src_row);
            for px in dst_row.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => {
            for (out_px, in_px) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src_row.as_chunks::<4>().0)
            {
                let a = in_px[3];
                *out_px = [
                    unpremul_channel(in_px[0], a),
                    unpremul_channel(in_px[1], a),
                    unpremul_channel(in_px[2], a),
                    a,
                ];
            }
        }
        wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => {
            for (out_px, in_px) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src_row.as_chunks::<4>().0)
            {
                let a = if alpha == SurfaceAlpha::Opaque {
                    255
                } else {
                    in_px[3]
                };
                *out_px = if alpha == SurfaceAlpha::Opaque {
                    [in_px[2], in_px[1], in_px[0], 255]
                } else {
                    [
                        unpremul_channel(in_px[2], a),
                        unpremul_channel(in_px[1], a),
                        unpremul_channel(in_px[0], a),
                        a,
                    ]
                };
            }
        }
        wgpu::TextureFormat::Rgba16Float => {
            for (out_px, in_px) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src_row.as_chunks::<8>().0)
            {
                let ch = |i: usize| -> u8 {
                    let bits = u16::from_le_bytes([in_px[i * 2], in_px[i * 2 + 1]]);
                    (f16::from_bits(bits).to_f32().clamp(0.0, 1.0) * 255.0 + 0.5) as u8
                };
                let (r, g, b) = (ch(0), ch(1), ch(2));
                let a = if alpha == SurfaceAlpha::Opaque {
                    255
                } else {
                    ch(3)
                };
                *out_px = if alpha == SurfaceAlpha::Opaque {
                    [b, g, r, 255]
                } else {
                    [
                        unpremul_channel(b, a),
                        unpremul_channel(g, a),
                        unpremul_channel(r, a),
                        a,
                    ]
                };
            }
        }
        _ => dst_row.fill(0),
    }
}

#[allow(clippy::too_many_arguments)]
fn unpack_straight_bgra8_strided(
    raw: &[u8],
    width: u32,
    height: u32,
    padded_row: usize,
    format: wgpu::TextureFormat,
    alpha: SurfaceAlpha,
    flip_y: bool,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let w = width as usize;
    let h = height as usize;
    let src_row_bytes = if format == wgpu::TextureFormat::Rgba16Float {
        w * 8
    } else {
        w * 4
    };
    let dst_row_bytes = w * 4;
    for y in 0..h {
        let src_y = if flip_y { h - 1 - y } else { y };
        let src_off = src_y * padded_row;
        let dst_row = &mut dst[y * dst_stride..y * dst_stride + dst_row_bytes];
        unpack_straight_bgra8_row(
            &raw[src_off..src_off + src_row_bytes],
            dst_row,
            format,
            alpha,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{request_adapter, request_device};

    fn clear_and_read(
        format: wgpu::TextureFormat,
        alpha: SurfaceAlpha,
        color: wgpu::Color,
    ) -> Vec<u8> {
        let adapter = request_adapter(wgpu::PowerPreference::None, false).expect("GPU adapter");
        let (device, queue, _errors) =
            request_device(&adapter, &wgpu::DeviceDescriptor::default()).expect("GPU device");
        let mut surface = OffscreenSurface::new(4, 3, format, wgpu::TextureUsages::empty(), alpha);
        let tex = surface.ensure_texture(&device).expect("offscreen texture");
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("clear-test"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        queue.submit(Some(encoder.finish()));
        surface
            .readback_premultiplied_rgba8(&device, &queue, false)
            .expect("readback")
            .expect("pixels")
    }

    #[test]
    fn offscreen_clear_and_readback_handles_rgba_bgra_and_opaque() {
        let rgba = clear_and_read(
            wgpu::TextureFormat::Rgba8Unorm,
            SurfaceAlpha::Premultiplied,
            wgpu::Color {
                r: 1.0,
                g: 0.5,
                b: 0.0,
                a: 0.5,
            },
        );
        assert_eq!(rgba.len(), 4 * 3 * 4);
        assert_eq!(rgba[0], 255);
        assert!((127..=128).contains(&rgba[1]), "g={}", rgba[1]);
        assert_eq!(rgba[2], 0);
        assert!((127..=128).contains(&rgba[3]), "a={}", rgba[3]);

        let bgra_opaque = clear_and_read(
            wgpu::TextureFormat::Bgra8Unorm,
            SurfaceAlpha::Opaque,
            wgpu::Color {
                r: 0.0,
                g: 0.25,
                b: 1.0,
                a: 0.2,
            },
        );
        assert_eq!(bgra_opaque[0], 0);
        assert!((63..=64).contains(&bgra_opaque[1]), "g={}", bgra_opaque[1]);
        assert_eq!(bgra_opaque[2], 255);
        assert_eq!(bgra_opaque[3], 255);
    }

    #[test]
    fn row_alignment_rounds_up_to_256() {
        assert_eq!(align_row_bytes(4), 256);
        assert_eq!(align_row_bytes(256), 256);
        assert_eq!(align_row_bytes(260), 512);
    }

    #[test]
    fn strided_bgra_unpack_unpremultiplies_and_respects_padding() {
        // 2x2 premultiplied RGBA8 input with 256-byte row stride:
        // pixel (0,0): premul (128, 64, 0, 128) -> straight BGRA (0, 128, 255, 128)
        // pixel (1,1): premul (10, 20, 30, 255) -> straight BGRA (30, 20, 10, 255)
        let mut raw = vec![0u8; 256 * 2];
        raw[0..4].copy_from_slice(&[128, 64, 0, 128]);
        raw[256 + 4..256 + 8].copy_from_slice(&[10, 20, 30, 255]);
        let stride = 32;
        let mut dst = vec![0xeeu8; stride * 2];
        unpack_straight_bgra8_strided(
            &raw,
            2,
            2,
            256,
            wgpu::TextureFormat::Rgba8Unorm,
            SurfaceAlpha::Premultiplied,
            false,
            &mut dst,
            stride,
        );
        assert_eq!(&dst[0..4], &[0, 128, 255, 128]);
        assert_eq!(&dst[stride + 4..stride + 8], &[30, 20, 10, 255]);
        // Padding bytes past row width remain untouched.
        assert_eq!(dst[8], 0xee);
    }
}
