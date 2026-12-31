//! 共享纹理与软件帧共用同一次 Media Foundation 转出。仅像素消费者需要 staging 纹理。

use std::sync::Arc;
use windows::Win32::Foundation::{E_FAIL, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaEngine, IMFMediaEngineEx, MF_MT_YUV_MATRIX, MFARGB, MFVideoNormalizedRect,
    MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
};
use windows::core::Result;

use super::shared_gpu::SharedD3d11Media;
use super::texture::{Pool, VideoOutput, trace};
use crate::media::{VideoFrame, VideoSample};

#[derive(Default)]
pub(crate) struct FrameGrabber {
    pool: Pool,
    software: Option<Software>,
    bgra_only: bool,
}

struct Software {
    size: (u32, u32),
    render: ID3D11Texture2D,
    staging: ID3D11Texture2D,
}

impl FrameGrabber {
    /// 隐藏标签只回收显存。再次显示时 MF 不一定重发流元数据。
    pub(crate) fn release_targets(&mut self) {
        self.software = None;
        self.pool.release_targets();
    }

    /// 只在元数据变化时查询。没有矩阵标记时按原片高度区分标清和高清，
    /// 避免网页缩小视频后，截图和窗口采样错误地切换矩阵。
    pub(crate) fn set_matrix(&mut self, engine: &IMFMediaEngineEx, height: u32) {
        // SAFETY: 仅在播放器所属的 MTA 线程读取已选择的流，PROPVARIANT 自动释放。
        let matrix = unsafe {
            (0..engine.GetNumberOfStreams().unwrap_or(0)).find_map(|index| {
                if !engine.GetStreamSelection(index).ok()?.as_bool() {
                    return None;
                }
                let value = engine.GetStreamAttribute(index, &MF_MT_YUV_MATRIX).ok()?;
                let tag = u32::try_from(&value).ok()? as i32;
                if tag == MFVideoTransferMatrix_BT601.0 {
                    Some(true)
                } else if tag == MFVideoTransferMatrix_BT709.0 {
                    Some(false)
                } else {
                    None
                }
            })
        };
        self.pool.bt601 = matrix.unwrap_or(height <= 576);
    }

    pub(crate) fn grab(
        &mut self,
        gpu: &Arc<SharedD3d11Media>,
        engine: &IMFMediaEngine,
        size: (u32, u32),
        seq: u64,
        output: Option<VideoOutput>,
    ) -> Option<VideoSample> {
        if size.0 == 0 || size.1 == 0 || size.0 > 16384 || size.1 > 16384 {
            return None;
        }
        if let Some(preferred) = output
            && self.pool.enabled()
        {
            let mut format = if self.bgra_only || (size.0 | size.1) & 1 != 0 {
                VideoOutput::Bgra
            } else {
                preferred
            };
            loop {
                match self.pool.transfer(gpu, engine, size, format, seq) {
                    Ok(Some(frame)) => return Some(VideoSample::Texture(frame)),
                    // 窗口仍持有全部槽时丢弃新帧，保持上一帧，不能阻塞音频或偷偷回读。
                    Ok(None) => return None,
                    Err(err) => {
                        if trace() {
                            eprintln!(
                                "[video-texture] {format:?} unavailable seq={seq} error={err}"
                            );
                        }
                        if format == VideoOutput::Bgra {
                            self.pool.disable();
                            break;
                        }
                        self.bgra_only = true;
                        format = VideoOutput::Bgra;
                    }
                }
            }
        }
        // 窗口拒绝导入后不再需要池中的空闲显存，已发布的租约仍独立有效。
        self.pool.release_targets();
        if self.software.as_ref().is_none_or(|s| s.size != size) {
            let desc = description(size, VideoOutput::Bgra.format());
            self.software = Some(Software {
                size,
                render: create(&gpu.device, &desc).ok()?,
                staging: staging(&gpu.device, desc).ok()?,
            });
        }
        let sw = self.software.as_ref()?;
        transfer(engine, &sw.render, size).ok()?;
        if trace() {
            eprintln!("[video-texture] software seq={seq}");
        }
        let _guard = gpu.ctx_lock.lock().unwrap_or_else(|e| e.into_inner());
        copy_pixels(
            &gpu.ctx,
            &sw.render,
            &sw.staging,
            size,
            VideoOutput::Bgra,
            false,
            seq,
            true,
        )
        .map(VideoSample::Bgra)
    }
}

pub(super) fn description(
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

fn create(device: &ID3D11Device, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    // SAFETY: 描述符及输出指针在调用期间有效。
    unsafe { device.CreateTexture2D(desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| E_FAIL.into())
}

fn staging(device: &ID3D11Device, desc: D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    create(
        device,
        &D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        },
    )
}

pub(super) fn transfer(
    engine: &IMFMediaEngine,
    render: &ID3D11Texture2D,
    (width, height): (u32, u32),
) -> Result<()> {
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
    // SAFETY: 目标属于传给 MF 的 DXGI 设备，dst 为纹理的完整可见区域。
    unsafe { engine.TransferVideoFrame(render, Some(&src), &dst, Some(&border)) }
}

pub(super) fn readback(
    gpu: &SharedD3d11Media,
    texture: &ID3D11Texture2D,
    size: (u32, u32),
    format: VideoOutput,
    bt601: bool,
    seq: u64,
) -> Option<Arc<VideoFrame>> {
    let staging = staging(&gpu.device, description(size, format.format())).ok()?;
    let _guard = gpu.ctx_lock.lock().unwrap_or_else(|e| e.into_inner());
    copy_pixels(&gpu.ctx, texture, &staging, size, format, bt601, seq, true)
}

pub(super) fn readback_imported(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    frame: &super::SharedVideoFrame,
    format: VideoOutput,
) -> Option<Arc<VideoFrame>> {
    let size = (frame.width, frame.height);
    let staging = staging(device, description(size, format.format())).ok()?;
    // 画布 BGRA 的透明度属于网页内容，不能像 MF 输出一样强制写为 255。
    copy_pixels(
        ctx,
        texture,
        &staging,
        size,
        format,
        frame.bt601,
        frame.seq,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn copy_pixels(
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    (width, height): (u32, u32),
    format: VideoOutput,
    bt601: bool,
    seq: u64,
    opaque: bool,
) -> Option<Arc<VideoFrame>> {
    let (w, h) = (width as usize, height as usize);
    let mut out = crate::media::take_video_pixel_buf(w.checked_mul(h)?.checked_mul(4)?);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: 同一设备上的等尺寸同格式纹理；上下文受锁保护，staging 允许 CPU 读。
    unsafe {
        ctx.CopyResource(staging, src);
        ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
    }
    let pitch = mapped.RowPitch as usize;
    let valid = !mapped.pData.is_null()
        && match format {
            VideoOutput::Bgra => pitch >= w * 4,
            VideoOutput::Nv12 => pitch >= w && (w | h) & 1 == 0,
        };
    if valid {
        // SAFETY: 已检查行距。仅借用各行有效像素，不读取最后一行之后的填充。
        let row = |y: usize, bytes: usize| unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(y * pitch), bytes)
        };
        for y in 0..h {
            match format {
                VideoOutput::Bgra => out.extend_from_slice(row(y, w * 4)),
                VideoOutput::Nv12 => nv12_row(&mut out, row(y, w), row(h + y / 2, w), bt601),
            }
        }
    }
    // SAFETY: 与上面成功的 Map 配对，之后不再使用任何映射地址。
    unsafe { ctx.Unmap(staging, 0) };
    if !valid {
        return None;
    }
    if opaque && format == VideoOutput::Bgra {
        for pixel in out.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    Some(Arc::new(VideoFrame {
        seq,
        width,
        height,
        pixels: Arc::new(out),
    }))
}

// 与 NativeSurface 的 Nv12Video 一致，使用有限范围的 BT.601 或 BT.709。
fn nv12_row(out: &mut Vec<u8>, luma: &[u8], uv: &[u8], bt601: bool) {
    let (bu, gu, gv, rv) = if bt601 {
        (516, 100, 208, 409)
    } else {
        (541, 55, 136, 459)
    };
    for (&y, pair) in luma
        .iter()
        .zip(uv.as_chunks::<2>().0.iter().flat_map(|p| [p, p]))
    {
        let y = 298 * (i32::from(y) - 16);
        let u = i32::from(pair[0]) - 128;
        let v = i32::from(pair[1]) - 128;
        let byte = |c: i32| ((c + 128) >> 8).clamp(0, 255) as u8;
        out.extend_from_slice(&[
            byte(y + bu * u),
            byte(y - gu * u - gv * v),
            byte(y + rv * v),
            255,
        ]);
    }
}

#[cfg(test)]
#[test]
fn hiding_preserves_the_source_matrix() {
    let mut grabber = FrameGrabber::default();
    grabber.pool.bt601 = true;
    grabber.release_targets();
    assert!(grabber.pool.bt601);
}

#[cfg(test)]
#[test]
fn nv12_limited_black_and_white_are_opaque() {
    let mut rgba = Vec::new();
    nv12_row(&mut rgba, &[16, 235], &[128, 128], false);
    assert_eq!(rgba, [0, 0, 0, 255, 255, 255, 255, 255]);
    for (bt601, y, u) in [(true, 81, 90), (false, 63, 102)] {
        let mut bgra = Vec::new();
        nv12_row(&mut bgra, &[y, y], &[u, 240], bt601);
        assert!(
            bgra.as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] <= 1 && p[1] <= 1 && p[2] >= 254 && p[3] == 255)
        );
    }
}
