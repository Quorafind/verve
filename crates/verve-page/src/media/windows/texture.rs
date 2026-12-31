//! Media Foundation 的目标纹理同时是窗口采样源。每个槽各有一条写入和一条读取时间线。
//! 生产者不等窗口线程，只有全部租约归还且 GPU 读取结束后才会复用同一块显存。

use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Foundation::{E_FAIL, GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, ID3D11Device5,
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIDevice, IDXGIResource1,
};
use windows::Win32::Media::MediaFoundation::IMFMediaEngine;
use windows::core::{Interface, Result};

use super::{frame, shared_gpu::SharedD3d11Media};
use crate::media::VideoFrame;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoOutput {
    Bgra,
    Nv12,
}

impl VideoOutput {
    pub(super) fn format(self) -> DXGI_FORMAT {
        match self {
            Self::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            Self::Nv12 => DXGI_FORMAT_NV12,
        }
    }
}

pub(super) fn trace() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("VERVE_VIDEO_TRACE").is_some())
}

struct Fence {
    gpu: ID3D11Fence,
    handle: OwnedHandle,
}

impl Fence {
    fn new(device: &ID3D11Device5) -> Result<Self> {
        let mut fence = None;
        // SAFETY: 接口由设备查询得到，输出参数只在成功时读取。
        unsafe { device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)? };
        let gpu: ID3D11Fence = fence.ok_or(E_FAIL)?;
        // SAFETY: 不具名 NT 句柄只创建一次，所有权移交给 OwnedHandle。
        let handle = unsafe {
            let handle = gpu.CreateSharedHandle(None, GENERIC_ALL.0, None)?;
            OwnedHandle::from_raw_handle(handle.0)
        };
        Ok(Self { gpu, handle })
    }
}

struct Slot {
    texture: ID3D11Texture2D,
    handle: OwnedHandle,
    ready: Fence,
    release: Fence,
    write: u64,
    reads: Reads,
}

/// GPUI 每次重画都发信号。Rune 可能在 UI 换帧后重放上一帧的平面。
#[derive(Default)]
struct Reads {
    value: AtomicU64,
    planes: Mutex<Vec<Weak<dyn Send + Sync>>>,
}

impl Reads {
    fn required(&self) -> u64 {
        if self
            .planes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|p| p.strong_count() > 0)
        {
            // 最后一次跨进程回执之后无法再查询弱引用，该槽只能退役。
            return u64::MAX;
        }
        self.value.load(Ordering::Acquire)
    }
}

impl Slot {
    fn new(gpu: &SharedD3d11Media, size: (u32, u32), format: VideoOutput) -> Result<Self> {
        let device = gpu.device.cast::<ID3D11Device5>()?;
        let mut desc = frame::description(size, format.format());
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32;
        desc.MiscFlags =
            (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32;
        let mut texture = None;
        // SAFETY: 描述符无初始数据，后续由 TransferVideoFrame 完整覆盖。
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        let texture = texture.ok_or(E_FAIL)?;
        let resource = texture.cast::<IDXGIResource1>()?;
        // SAFETY: 每个共享资源只导出一次，句柄不命名、不继承。
        let handle = unsafe {
            let handle = resource.CreateSharedHandle(None, GENERIC_ALL.0, None)?;
            OwnedHandle::from_raw_handle(handle.0)
        };
        Ok(Self {
            texture,
            handle,
            ready: Fence::new(&device)?,
            release: Fence::new(&device)?,
            write: 0,
            reads: Reads::default(),
        })
    }

    fn reusable(&self) -> bool {
        // SAFETY: 只查询进度，不在媒体线程等待。MAX 是设备丢失。
        let finished = unsafe { self.release.gpu.GetCompletedValue() };
        finished != u64::MAX && finished >= self.reads.required()
    }
}

enum Backing {
    Local {
        gpu: Arc<SharedD3d11Media>,
        slot: Arc<Slot>,
        disabled: Arc<AtomicBool>,
    },
    Imported {
        texture: OwnedHandle,
        ready: OwnedHandle,
        release: OwnedHandle,
        ready_value: u64,
        reads: Reads,
        on_disable: Option<Arc<dyn Fn() + Send + Sync>>,
        on_drop: Option<Box<dyn FnOnce(u64) + Send + Sync>>,
    },
}

/// 强引用固定同一帧的内容。软件读取和窗口导入都借用该租约，不接管原始句柄。
pub struct SharedVideoFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bt601: bool,
    format: VideoOutput,
    backing: Backing,
    snapshot: OnceLock<Option<Arc<VideoFrame>>>,
}

impl Drop for SharedVideoFrame {
    fn drop(&mut self) {
        if let Backing::Imported { reads, on_drop, .. } = &mut self.backing
            && let Some(cb) = on_drop.take()
        {
            cb(reads.required());
        }
    }
}

impl std::fmt::Debug for SharedVideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedVideoFrame")
            .field("seq", &self.seq)
            .field("size", &(self.width, self.height))
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

impl SharedVideoFrame {
    /// Wraps cross-process DXGI NT shared handles duplicated into the host process so Rune D3D12
    /// and GPUI D3D11 present them identically to in-process frames with zero CPU copies.
    #[allow(clippy::too_many_arguments)]
    pub fn from_imported_handles(
        seq: u64,
        width: u32,
        height: u32,
        bt601: bool,
        format: VideoOutput,
        texture: OwnedHandle,
        ready: OwnedHandle,
        release: OwnedHandle,
        ready_value: u64,
        release_value: u64,
        on_disable: Option<Arc<dyn Fn() + Send + Sync>>,
        on_drop: Option<Box<dyn FnOnce(u64) + Send + Sync>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            seq,
            width,
            height,
            bt601,
            format,
            backing: Backing::Imported {
                texture,
                ready,
                release,
                ready_value,
                reads: Reads {
                    value: AtomicU64::new(release_value),
                    ..Default::default()
                },
                on_disable,
                on_drop,
            },
            snapshot: OnceLock::new(),
        })
    }

    pub fn texture_handle(&self) -> BorrowedHandle<'_> {
        match &self.backing {
            Backing::Local { slot, .. } => slot.handle.as_handle(),
            Backing::Imported { texture, .. } => texture.as_handle(),
        }
    }
    pub fn ready_handle(&self) -> BorrowedHandle<'_> {
        match &self.backing {
            Backing::Local { slot, .. } => slot.ready.handle.as_handle(),
            Backing::Imported { ready, .. } => ready.as_handle(),
        }
    }
    pub fn release_handle(&self) -> BorrowedHandle<'_> {
        match &self.backing {
            Backing::Local { slot, .. } => slot.release.handle.as_handle(),
            Backing::Imported { release, .. } => release.as_handle(),
        }
    }
    pub fn ready_value(&self) -> u64 {
        match &self.backing {
            Backing::Local { slot, .. } => slot.write,
            Backing::Imported { ready_value, .. } => *ready_value,
        }
    }
    pub fn is_nv12(&self) -> bool {
        self.format == VideoOutput::Nv12
    }
    pub fn was_read_back(&self) -> bool {
        self.snapshot.get().is_some()
    }

    fn reads(&self) -> &Reads {
        match &self.backing {
            Backing::Local { slot, .. } => &slot.reads,
            Backing::Imported { reads, .. } => reads,
        }
    }

    /// 复用同一槽时，宿主须从上次读取的完成值继续递增。
    pub fn release_value(&self) -> u64 {
        self.reads().value.load(Ordering::Acquire)
    }

    /// 在生产者丢弃最后一份租约之前同步宿主的最终读取值。
    pub fn record_release(&self, value: u64) {
        self.reads().value.fetch_max(value, Ordering::AcqRel);
    }

    /// D3D11 窗口对同一帧可以绘制多次，每一次都必须排入新的完成信号。
    pub fn reserve_release(&self) -> u64 {
        self.reads().value.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Rune 的解码平面接口在本次绘制完成后以写入值通知释放。
    pub fn track_decoded<T: Send + Sync + 'static>(&self, planes: Weak<T>) {
        // 标签恢复或设备切换可能重开同一帧，不能丢掉先前仍在绘制的平面。
        let mut readers = self
            .reads()
            .planes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        readers.retain(|p| p.strong_count() > 0);
        readers.push(planes);
        self.record_release(self.ready_value());
    }

    pub fn disable(&self) {
        match &self.backing {
            Backing::Local { disabled, .. } => disabled.store(true, Ordering::Release),
            Backing::Imported { on_disable, .. } => {
                if let Some(cb) = on_disable {
                    cb();
                }
            }
        }
    }

    /// 宿主截图按需打开共享资源。只有已完成的 ready 才能排入拷贝，防止失联的
    /// 子进程让截图设备一直等待。同步映射结束前本帧的强引用会固定生产者的槽。
    fn read_imported(&self) -> Option<Arc<VideoFrame>> {
        let (device, ctx) = super::loader::MfLibrary::load()?
            .create_d3d11_device()
            .ok()?;
        let device = device.cast::<ID3D11Device5>().ok()?;
        let mut ready: Option<ID3D11Fence> = None;
        let texture: ID3D11Texture2D;
        let mut desc = Default::default();
        // SAFETY: 借用的句柄在本方法内始终有效，D3D11 另持有已打开的资源引用。
        unsafe {
            device
                .OpenSharedFence(HANDLE(self.ready_handle().as_raw_handle()), &mut ready)
                .ok()?;
            texture = device
                .OpenSharedResource1(HANDLE(self.texture_handle().as_raw_handle()))
                .ok()?;
            texture.GetDesc(&mut desc);
        }
        if (desc.Width, desc.Height) != (self.width, self.height)
            || desc.Format != self.format.format()
            || desc.ArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
        {
            return None;
        }
        let ready = ready?;
        let start = std::time::Instant::now();
        loop {
            // SAFETY: 仅查询已打开的栅栏。
            let done = unsafe { ready.GetCompletedValue() };
            if done == u64::MAX {
                return None;
            }
            if done >= self.ready_value() {
                break;
            }
            if start.elapsed() >= std::time::Duration::from_millis(32) {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        frame::readback_imported(&device, &ctx, &texture, self, self.format)
    }

    /// 只在截图、软件合成或设备降级时回读。不得持有视频通道的写锁。
    pub fn cpu(&self) -> Option<&Arc<VideoFrame>> {
        self.snapshot
            .get_or_init(|| {
                if trace() {
                    eprintln!("[video-texture] readback seq={}", self.seq);
                }
                let Backing::Local { gpu, slot, .. } = &self.backing else {
                    return self.read_imported();
                };
                frame::readback(
                    gpu,
                    &slot.texture,
                    (self.width, self.height),
                    self.format,
                    self.bt601,
                    self.seq,
                )
            })
            .as_ref()
    }
}

#[derive(Default)]
pub(super) struct Pool {
    pub(super) bt601: bool,
    slots: Vec<Arc<Slot>>,
    key: Option<(u32, u32, VideoOutput)>,
    disabled: Arc<AtomicBool>,
}

impl Pool {
    pub(super) fn enabled(&self) -> bool {
        !self.disabled.load(Ordering::Acquire)
    }

    pub(super) fn disable(&mut self) {
        self.disabled.store(true, Ordering::Release);
    }

    pub(super) fn release_targets(&mut self) {
        self.slots.clear();
        self.key = None;
    }

    pub(super) fn transfer(
        &mut self,
        gpu: &Arc<SharedD3d11Media>,
        engine: &IMFMediaEngine,
        (width, height): (u32, u32),
        format: VideoOutput,
        seq: u64,
    ) -> Result<Option<Arc<SharedVideoFrame>>> {
        if self.key != Some((width, height, format)) {
            let dxgi = gpu.device.cast::<IDXGIDevice>()?;
            // SAFETY: 只查询当前媒体设备对应的适配器描述符。
            let desc = unsafe { dxgi.GetAdapter()?.cast::<IDXGIAdapter1>()?.GetDesc1()? };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                return Err(E_FAIL.into());
            }
            if trace() {
                eprintln!(
                    "[video-texture] adapter={:x}:{:x} {width}x{height} {format:?}",
                    desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart
                );
            }
            self.slots.clear();
            self.key = Some((width, height, format));
        }
        let Some(slot) = self.acquire(gpu, (width, height), format)? else {
            return Ok(None);
        };
        let target = Arc::get_mut(slot).ok_or(E_FAIL)?;
        let ctx = gpu.ctx.cast::<ID3D11DeviceContext4>()?;
        frame::transfer(engine, &target.texture, (width, height))?;
        target.write += 1;
        {
            let _guard = gpu.ctx_lock.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: 与 MF 使用同一受保护的 immediate context，提交覆盖本次写入的信号。
            unsafe {
                ctx.Signal(&target.ready.gpu, target.write)?;
                ctx.Flush();
            }
        }
        if trace() {
            eprintln!(
                "[video-texture] transfer seq={seq} format={format:?} value={}",
                target.write
            );
        }
        let slot = slot.clone();
        Ok(Some(Arc::new(SharedVideoFrame {
            seq,
            width,
            height,
            format,
            bt601: self.bt601,
            backing: Backing::Local {
                gpu: gpu.clone(),
                slot,
                disabled: self.disabled.clone(),
            },
            snapshot: OnceLock::new(),
        })))
    }

    fn acquire(
        &mut self,
        gpu: &SharedD3d11Media,
        size: (u32, u32),
        format: VideoOutput,
    ) -> Result<Option<&mut Arc<Slot>>> {
        const LIMIT: usize = 4;
        if let Some(i) = self
            .slots
            .iter()
            .position(|s| Arc::strong_count(s) == 1 && s.reusable())
        {
            return Ok(self.slots.get_mut(i));
        }
        if self.slots.len() == LIMIT {
            // 从未送入队列的已丢弃帧不会有完成信号，不能覆写。放弃旧资源后重建空槽。
            let Some(i) = self.slots.iter().position(|s| Arc::strong_count(s) == 1) else {
                return Ok(None);
            };
            self.slots.swap_remove(i);
        }
        self.slots.push(Arc::new(Slot::new(gpu, size, format)?));
        Ok(self.slots.last_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imported(read: u64, report: Arc<AtomicU64>) -> Arc<SharedVideoFrame> {
        // 测试租约本身，不向 GPU 提交这些占位句柄。
        let handle = || std::fs::File::open("NUL").unwrap().into();
        SharedVideoFrame::from_imported_handles(
            3,
            64,
            64,
            false,
            VideoOutput::Nv12,
            handle(),
            handle(),
            handle(),
            9,
            read,
            None,
            Some(Box::new(move |value| {
                report.store(value, Ordering::Release)
            })),
        )
    }

    #[test]
    fn imported_lease_reports_last_replay_only_after_final_reference() {
        let result = Arc::new(AtomicU64::new(0));
        let frame = imported(14, result.clone());
        assert_eq!(frame.reserve_release(), 15);
        let replay = frame.clone();
        drop(frame);
        assert_eq!(result.load(Ordering::Acquire), 0);
        assert_eq!(replay.reserve_release(), 16);
        replay.record_release(10);
        drop(replay);
        assert_eq!(result.load(Ordering::Acquire), 16);
    }

    #[test]
    fn imported_decoded_planes_require_the_ready_value_or_retire_the_slot() {
        let result = Arc::new(AtomicU64::new(0));
        let frame = imported(3, result.clone());
        let planes = Arc::new(());
        frame.track_decoded(Arc::downgrade(&planes));
        drop(planes);
        drop(frame);
        assert_eq!(result.load(Ordering::Acquire), 9);
        let frame = imported(3, result.clone());
        let retained = Arc::new(());
        frame.track_decoded(Arc::downgrade(&retained));
        let reopened = Arc::new(());
        frame.track_decoded(Arc::downgrade(&reopened));
        drop(reopened);
        drop(frame);
        assert_eq!(result.load(Ordering::Acquire), u64::MAX);
    }
}
