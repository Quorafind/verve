//! Rune 窗口与跨进程共享表面（Windows D3D12 / macOS IOSurface）的 `unsafe` 互操作边界，
//! 使 `verve-browser-rune` 二进制保持 `#![forbid(unsafe_code)]`。
#![allow(unsafe_code)]

#[cfg(target_os = "macos")]
use std::sync::Arc;

#[cfg(all(windows, feature = "media"))]
mod windows_impl {
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use std::sync::Arc;

    use rune::gpu::win_com::{
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, DXGI_FORMAT_NV12, DxWrapper, ID3D12Device, ID3D12Fence,
        ID3D12Resource,
    };
    use rune::native_surface::windows::{DecodedPlanes, VideoFences, presenting_device};
    use verve_page::media::SharedVideoFrame;

    fn open<T: DxWrapper>(device: &ID3D12Device, handle: BorrowedHandle<'_>) -> Result<T, String> {
        let mut opened = None;
        // SAFETY: 借用期覆盖调用，OpenSharedHandle 按 T 的 IID 查询接口，成功后独立持有 COM 引用。
        unsafe { device.OpenSharedHandle(handle.as_raw_handle(), &mut opened) }
            .map_err(|err| format!("OpenSharedHandle: {err}"))?;
        opened.ok_or_else(|| "OpenSharedHandle returned no object".into())
    }

    /// 在当前 Rune 呈现设备上打开视频纹理及同一时间线上的读写栅栏。
    pub fn open_nv12(frame: &SharedVideoFrame) -> Result<Arc<DecodedPlanes>, String> {
        let device = presenting_device().ok_or("no D3D12 presenting device")?;
        let resource: ID3D12Resource = open(&device, frame.texture_handle())?;
        // SAFETY: 打开的 COM 引用覆盖整个查询。不能用渲染进程报告的尺寸直接构造平面。
        let desc = unsafe { resource.GetDesc() };
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.Format != DXGI_FORMAT_NV12
            || desc.Width != u64::from(frame.width)
            || desc.Height != frame.height
            || desc.MipLevels != 1
            || desc.DepthOrArraySize != 1
            || desc.SampleDesc.Count != 1
        {
            return Err("invalid shared NV12 texture".into());
        }
        let planes = Arc::new(DecodedPlanes {
            resource,
            size: [frame.width, frame.height],
            fences: Arc::new(VideoFences {
                ready: open(&device, frame.ready_handle())?,
                release: open(&device, frame.release_handle())?,
            }),
            device: device.as_raw() as usize,
        });
        // 只有 Rune 放弃引用且 GPU 已发出 release 后，生产者才能复写此槽。
        frame.track_decoded(Arc::downgrade(&planes));
        Ok(planes)
    }

    /// 仅读取进度，设备移除时返回 None。
    pub fn completed_value(fence: &ID3D12Fence) -> Option<u64> {
        // SAFETY: 借用保证 fence 在本次同步查询期间有效。
        let completed = unsafe { fence.GetCompletedValue() };
        (completed != u64::MAX).then_some(completed)
    }
}

#[cfg(all(windows, feature = "media"))]
pub use windows_impl::{completed_value, open_nv12};

/// 在 macOS 上将经宿主校验的跨进程 `IOSurface` 零拷贝包装为 Rune `PixelBuffer`，并绑定租约释放回调。
#[cfg(target_os = "macos")]
pub fn open_iosurface(
    frame: &Arc<verve_page::media::SharedIoSurfaceFrame>,
    color: rune::native_surface::ColorInfo,
    on_release: impl FnOnce() + Send + 'static,
) -> Result<rune::native_surface::macos::PixelBuffer, String> {
    let lease = Arc::clone(frame);
    // SAFETY: `frame` 持有经 `IOSurfaceLookup` 校验的 `+1` 有效 `IOSurfaceRef`，
    // 且 `lease` 绑定至 `on_release`，在 Metal/CoreVideo 完成全部 GPU 读取前不会被释放或覆写。
    let pb = unsafe {
        rune::native_surface::macos::PixelBuffer::from_iosurface(frame.raw_ptr(), color)?
    };
    Ok(pb.on_release(move || {
        drop(lease);
        on_release();
    }))
}
