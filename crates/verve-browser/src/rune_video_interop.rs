//! Rune 窗口与媒体线程之间的 D3D12 句柄边界。
#![allow(unsafe_code)]

use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::sync::Arc;

use rune::gpu::win_com::{DxWrapper, ID3D12Device, ID3D12Fence};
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
    let planes = Arc::new(DecodedPlanes {
        resource: open(&device, frame.texture_handle())?,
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
