//! D3D11 视频帧回读器：复用渲染目标纹理与 Staging 纹理，将 `IMFMediaEngine::TransferVideoFrame`
//! 产出的 BGRA 表面拷出为 straight-alpha BGRA [`VideoFrame`]（强制不透明 alpha = 255）。

use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{IMFMediaEngine, MFARGB, MFVideoNormalizedRect};
use windows::core::Result as WinResult;

use crate::media::VideoFrame;

/// 单视频播放器复用的 D3D11 纹理对（尺寸不变时零重复分配）。
#[derive(Default)]
pub(crate) struct FrameGrabber {
    width: u32,
    height: u32,
    render_tex: Option<ID3D11Texture2D>,
    staging_tex: Option<ID3D11Texture2D>,
}

impl FrameGrabber {
    /// 将 `engine` 当前最新视频帧转出为 `width × height` 的 straight-alpha BGRA [`VideoFrame`]。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn grab(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        ctx_lock: &Mutex<()>,
        engine: &IMFMediaEngine,
        width: u32,
        height: u32,
        seq: u64,
    ) -> Option<Arc<VideoFrame>> {
        if width == 0 || height == 0 {
            return None;
        }
        self.ensure_textures(device, width, height).ok()?;
        let render = self.render_tex.as_ref()?;
        let staging = self.staging_tex.as_ref()?;
        let src = MFVideoNormalizedRect {
            left: 0.,
            top: 0.,
            right: 1.,
            bottom: 1.,
        };
        let dst = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let border = MFARGB {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbAlpha: 255,
        };
        // SAFETY: `render` 为本设备有效的 `B8G8R8A8_UNORM` 2D 纹理，`dst` 与其尺寸完全匹配。
        unsafe {
            engine
                .TransferVideoFrame(render, Some(&src), &dst, Some(&border))
                .ok()?;
        }
        let pixels = {
            let _guard = ctx_lock.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: 同一进程共享的 immediate `ID3D11DeviceContext` 由 `ctx_lock` 串行保护。
            unsafe {
                ctx.CopyResource(staging, render);
            }
            map_bgra_opaque(ctx, staging, width, height)?
        };
        Some(Arc::new(VideoFrame {
            seq,
            width,
            height,
            pixels: Arc::new(pixels),
        }))
    }

    fn ensure_textures(&mut self, device: &ID3D11Device, width: u32, height: u32) -> WinResult<()> {
        if self.width == width
            && self.height == height
            && self.render_tex.is_some()
            && self.staging_tex.is_some()
        {
            return Ok(());
        }
        self.render_tex = None;
        self.staging_tex = None;
        let render_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..render_desc
        };
        let mut render = None;
        let mut staging = None;
        // SAFETY: `render_desc` 与 `staging_desc` 均为合法的 D3D11 2D 纹理描述。
        unsafe {
            device.CreateTexture2D(&render_desc, None, Some(&mut render))?;
            device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        }
        self.width = width;
        self.height = height;
        self.render_tex = render;
        self.staging_tex = staging;
        Ok(())
    }
}

fn map_bgra_opaque(
    ctx: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `staging` 具有 `D3D11_USAGE_STAGING` 与 `D3D11_CPU_ACCESS_READ`，可读映射安全。
    unsafe {
        ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
    }
    let row_bytes = width as usize * 4;
    let pitch = mapped.RowPitch as usize;
    let mut out = if pitch >= row_bytes && !mapped.pData.is_null() {
        let total = row_bytes * height as usize;
        let mut buf = crate::media::take_video_pixel_buf(total);
        if pitch == row_bytes {
            // SAFETY: D3D11 保证 `pData` 指向至少 `height * RowPitch` 字节可读内存。
            let src = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total) };
            buf.extend_from_slice(src);
        } else {
            for y in 0..height as usize {
                // SAFETY: D3D11 保证 `pData` 指向至少 `height * RowPitch` 字节可读内存。
                let src = unsafe {
                    std::slice::from_raw_parts(
                        (mapped.pData as *const u8).add(y * pitch),
                        row_bytes,
                    )
                };
                buf.extend_from_slice(src);
            }
        }
        // Media Foundation 视频处理器经常将 BGRA alpha 通道置 0；按 32-bit 字向量化强制置 255。
        for chunk in buf.chunks_exact_mut(4) {
            let px = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) | 0xFF00_0000;
            chunk.copy_from_slice(&px.to_le_bytes());
        }
        Some(buf)
    } else {
        None
    };
    // SAFETY: 与上面的 `Map` 成对调用，立即解除映射。
    unsafe {
        ctx.Unmap(staging, 0);
    }
    out.take()
}
