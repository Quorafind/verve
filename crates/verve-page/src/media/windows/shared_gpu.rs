//! 进程级共享 D3D11 硬件视频设备与 `IMFDXGIDeviceManager`。
//!
//! 避免多视频标签页各建独立 DX11 驱动上下文（每个 ~40–60 MB `wc`），并配合短时空闲复用窗口
//! 避免频繁开关视频页反复调用 `D3D11CreateDevice` 触发驱动原生堆累积；全部视频页空闲超时后自动释放归零。

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Multithread};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::core::{Interface, Result as WinResult};

use super::loader::MfLibrary;

pub(super) struct SharedD3d11Media {
    pub(super) device: ID3D11Device,
    pub(super) ctx: ID3D11DeviceContext,
    pub(super) dxgi_manager: IMFDXGIDeviceManager,
    pub(super) ctx_lock: Mutex<()>,
}

// SAFETY: `device` 在创建时即启用了 `ID3D11Multithread::SetMultithreadProtected(true)`，
// `dxgi_manager` 为自由线程 MTA COM 对象，`ctx` 访问全部由 `ctx_lock` 串行保护。
unsafe impl Send for SharedD3d11Media {}
// SAFETY: 同上。
unsafe impl Sync for SharedD3d11Media {}

const SHARED_D3D11_IDLE_HOLD: Duration = Duration::from_secs(12);

#[derive(Default)]
struct SharedD3d11Slot {
    weak: Weak<SharedD3d11Media>,
    idle_hold: Option<(Arc<SharedD3d11Media>, Instant)>,
}

fn shared_d3d11_slot() -> &'static Mutex<SharedD3d11Slot> {
    static SLOT: OnceLock<Mutex<SharedD3d11Slot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(SharedD3d11Slot::default()))
}

pub(super) fn acquire_shared_d3d11(mf: &MfLibrary) -> WinResult<Arc<SharedD3d11Media>> {
    let mut slot = shared_d3d11_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((held, _)) = slot.idle_hold.take() {
        return Ok(held);
    }
    if let Some(existing) = slot.weak.upgrade() {
        return Ok(existing);
    }
    drop(slot);

    let (device, ctx) = mf.create_d3d11_device()?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        // SAFETY: 开启 D3D11 多线程保护，供多标签 MF 硬件解码线程与抓帧并发安全共享设备。
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    let (reset_token, dxgi_manager) = mf.create_dxgi_device_manager()?;
    // SAFETY: 将进程共享 D3D11 设备绑定到 `IMFDXGIDeviceManager`。
    unsafe {
        dxgi_manager.ResetDevice(&device, reset_token)?;
    }
    let created = Arc::new(SharedD3d11Media {
        device,
        ctx,
        dxgi_manager,
        ctx_lock: Mutex::new(()),
    });

    let mut slot = shared_d3d11_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = slot.weak.upgrade() {
        return Ok(existing);
    }
    slot.weak = Arc::downgrade(&created);
    Ok(created)
}

pub(super) fn release_shared_d3d11(shared: Arc<SharedD3d11Media>) {
    let should_spawn_reaper = {
        let mut slot = shared_d3d11_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 仅当本 worker 是最后一个强引用持有者时，短暂缓存供高频重开视频页复用，并在超时后自动销毁归零。
        if Arc::strong_count(&shared) == 1 {
            slot.idle_hold = Some((shared, Instant::now()));
            true
        } else {
            drop(shared);
            false
        }
    };
    if should_spawn_reaper {
        let _ = std::thread::Builder::new()
            .name("verve-d3d11-reap".into())
            .spawn(|| {
                std::thread::sleep(SHARED_D3D11_IDLE_HOLD + Duration::from_millis(100));
                let dropped = {
                    let mut slot = shared_d3d11_slot()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let expired = slot
                        .idle_hold
                        .as_ref()
                        .is_some_and(|(_, since)| since.elapsed() >= SHARED_D3D11_IDLE_HOLD);
                    if expired {
                        slot.idle_hold.take().map(|(dev, _)| dev)
                    } else {
                        None
                    }
                };
                if dropped.is_some() {
                    drop(dropped);
                    crate::media::clear_video_pixel_buf_pool();
                    crate::allocator::purge();
                }
            });
    }
}
