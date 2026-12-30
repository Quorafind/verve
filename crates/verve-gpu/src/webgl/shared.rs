//! Shared logical WebGL GPU adapter/device lifecycle, background prewarming, idle reclamation,
//! and fallback placeholder textures reused across [`super::WebGlContext`] instances.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::state::SamplerParams;
use crate::{GpuError, UncapturedErrors, request_adapter, request_device};

/// Shared logical GPU device/queue and immutable fallback resources reused across WebGL contexts
/// to conserve memory and avoid recreating 1×1 placeholder textures/samplers per context.
pub struct SharedWebGlDevice {
    pub adapter_name: String,
    pub adapter_vendor: String,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub _errors: UncapturedErrors,
    pub(super) mip_pipeline: OnceLock<wgpu::RenderPipeline>,
    pub(crate) fallback_2d_view: wgpu::TextureView,
    pub(crate) fallback_cube_view: wgpu::TextureView,
    pub(crate) fallback_3d_view: wgpu::TextureView,
    pub(crate) fallback_2d_array_view: wgpu::TextureView,
    pub(crate) fallback_depth_view: wgpu::TextureView,
    pub(crate) fallback_sampler: wgpu::Sampler,
    pub(crate) fallback_cmp_sampler: wgpu::Sampler,
}

/// The shader-visible view descriptors the shared device reserves (`max_non_sampler_bindings`,
/// which only D3D12 reads). wgpu's default of 1,000,000 is allocated up front: 31 MB of private
/// memory on an NVIDIA card and 92 MB on an AMD iGPU, for contexts that use a few dozen. One
/// context's bind-group caches peak near 8.5k views; reserving 16k covers active WebGL pages
/// while keeping D3D12 descriptor heap memory around 0.5 MB.
pub(super) const WEBGL_VIEW_DESCRIPTORS: u32 = 16_384;

#[derive(Default)]
struct SharedDeviceSlot {
    weak: Weak<SharedWebGlDevice>,
    /// Short-lived strong ref created by [`prewarm_shared_webgl_device`] until the first active
    /// context claims it or [`reclaim_idle_shared_webgl_device`] drops it.
    prewarm_hold: Option<(Arc<SharedWebGlDevice>, Instant)>,
    /// Adapter and last-use timestamp. Speculative enumeration does not open a logical device.
    adapter: Option<(wgpu::Adapter, Instant)>,
    /// True while a thread is enumerating [`shared_webgl_adapter`], preventing concurrent
    /// main-thread + prewarm-thread calls from paying two 400+ ms DX12 adapter scans at once.
    adapter_building: bool,
    adapter_failed_at: Option<Instant>,
    /// True while a thread is running [`build_shared_webgl_device`], preventing concurrent
    /// main-thread + prewarm-thread calls from constructing two DX12 logical devices at once.
    building: bool,
}

static SHARED_WEBGL_ADAPTER_NAMES: OnceLock<(String, String)> = OnceLock::new();
static SHARED_WEBGL_DEVICE: OnceLock<(Mutex<SharedDeviceSlot>, Condvar)> = OnceLock::new();
static PREWARM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn device_slot() -> &'static (Mutex<SharedDeviceSlot>, Condvar) {
    SHARED_WEBGL_DEVICE.get_or_init(|| (Mutex::new(SharedDeviceSlot::default()), Condvar::new()))
}

struct BuildGuard;

impl Drop for BuildGuard {
    fn drop(&mut self) {
        let (lock, cv) = device_slot();
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.building = false;
        cv.notify_all();
    }
}

pub(crate) fn gpu_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("VERVE_GPU_TRACE").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

/// Returns cached `(adapter_name, adapter_vendor)` once WebGL has requested a logical device,
/// without holding a strong reference to `wgpu::Device`.
pub(super) fn cached_webgl_adapter_names() -> Option<(&'static str, &'static str)> {
    SHARED_WEBGL_ADAPTER_NAMES
        .get()
        .map(|(name, vendor)| (name.as_str(), vendor.as_str()))
}

/// Returns whether a shared logical `wgpu::Device` is currently live in this process.
pub fn has_live_shared_webgl_device() -> bool {
    let Some((lock, _)) = SHARED_WEBGL_DEVICE.get() else {
        return false;
    };
    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    guard.prewarm_hold.is_some() || guard.weak.strong_count() > 0
}

/// Drops any unclaimed prewarmed strong handle older than `max_idle` and releases the cached
/// `wgpu::Adapter` once no logical WebGL device remains live, returning driver heaps to the OS.
pub fn reclaim_idle_shared_webgl_device(max_idle: Duration) -> bool {
    let Some((lock, _)) = SHARED_WEBGL_DEVICE.get() else {
        return false;
    };
    let (dropped_dev, dropped_adapter) = {
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = guard
            .prewarm_hold
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() >= max_idle);
        let dropped_dev = if expired {
            guard.prewarm_hold.take()
        } else {
            None
        };
        let idle_no_device = guard.prewarm_hold.is_none()
            && guard.weak.strong_count() == 0
            && !guard.building
            && !guard.adapter_building;
        let adapter_expired = guard
            .adapter
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() >= max_idle.max(Duration::from_secs(30)));
        let dropped_adapter = if idle_no_device && adapter_expired {
            guard.adapter.take()
        } else {
            None
        };
        (dropped_dev, dropped_adapter)
    };
    // Drop outside the lock so graphics driver teardown never blocks concurrent lookups.
    let reclaimed = dropped_dev.is_some() || dropped_adapter.is_some();
    drop(dropped_dev);
    drop(dropped_adapter);
    reclaimed
}

/// Selects the WebGL power preference.
///
/// On Windows hybrid-GPU laptops, GPUI and Media Foundation both pick the default DXGI adapter
/// (`D3D11CreateDevice(NULL, ...)`). Requesting `PowerPreference::LowPower` on DX12 forces a
/// second vendor's graphics driver (e.g. AMD iGPU alongside NVIDIA dGPU) into the same process,
/// adding ~70–100 MB of duplicate driver private heaps. Using `PowerPreference::None` aligns
/// WebGL with the system's default GPU adapter unless `VERVE_WEBGL_LOW_POWER=1` opts in.
fn webgl_power_preference() -> wgpu::PowerPreference {
    if cfg!(target_os = "windows")
        && !std::env::var_os("VERVE_WEBGL_LOW_POWER").is_some_and(|v| !v.is_empty() && v != "0")
    {
        wgpu::PowerPreference::None
    } else {
        wgpu::PowerPreference::LowPower
    }
}

struct AdapterBuildGuard<'a>(&'a (Mutex<SharedDeviceSlot>, Condvar));

const ADAPTER_PREWARM_COOLDOWN: Duration = Duration::from_secs(2);

impl Drop for AdapterBuildGuard<'_> {
    fn drop(&mut self) {
        let (lock, cv) = self.0;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.adapter_building = false;
        // 启动线程失败时闭包也会被释放。只限制投机重试，正式请求仍可立即接手。
        guard.adapter_failed_at = guard.adapter.is_none().then(Instant::now);
        cv.notify_all();
    }
}

fn shared_webgl_adapter() -> Result<wgpu::Adapter, GpuError> {
    let (lock, cv) = device_slot();
    {
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some((adapter, touched)) = guard.adapter.as_mut() {
                *touched = Instant::now();
                return Ok(adapter.clone());
            }
            if !guard.adapter_building {
                guard.adapter_building = true;
                break;
            }
            guard = cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
    }
    enumerate_webgl_adapter(AdapterBuildGuard(device_slot()))
}

fn enumerate_webgl_adapter(build: AdapterBuildGuard<'_>) -> Result<wgpu::Adapter, GpuError> {
    let t0 = Instant::now();
    let _ = crate::shared_instance();
    let inst_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    let adapter = request_adapter(webgl_power_preference(), false)
        .ok_or_else(|| GpuError::internal("No GPU adapter available for WebGL"))?;
    let adapter_ms = t1.elapsed().as_secs_f64() * 1000.0;
    if gpu_trace_enabled() {
        let info = adapter.get_info();
        eprintln!(
            "[gpu] shared_webgl_adapter: inst={inst_ms:.1}ms adapter={adapter_ms:.1}ms name={:?} type={:?} backend={:?}",
            info.name, info.device_type, info.backend
        );
    }
    let (lock, _) = build.0;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    guard.adapter = Some((adapter.clone(), Instant::now()));
    Ok(adapter)
}

fn reserve_adapter_prewarm(
    slot: &(Mutex<SharedDeviceSlot>, Condvar),
) -> Option<AdapterBuildGuard<'_>> {
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.adapter.is_some() || guard.adapter_building || guard.building {
        return None;
    }
    if guard
        .adapter_failed_at
        .is_some_and(|failed| failed.elapsed() < ADAPTER_PREWARM_COOLDOWN)
    {
        return None;
    }
    guard.adapter_building = true;
    Some(AdapterBuildGuard(slot))
}

/// Overlap cold adapter enumeration with page work without opening a logical device.
pub fn prewarm_shared_webgl_adapter() {
    if std::env::var_os("VERVE_GPU_PREWARM").is_some_and(|v| v == "0") {
        return;
    }
    // 与同步路径共用枚举标记。启动失败、枚举失败或线程异常都会释放标记并唤醒等待者。
    let Some(build) = reserve_adapter_prewarm(device_slot()) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("webgl-adapter-prewarm".into())
        .spawn(move || {
            let _ = enumerate_webgl_adapter(build);
        });
}

#[allow(clippy::too_many_lines)]
fn build_shared_webgl_device() -> Result<Arc<SharedWebGlDevice>, GpuError> {
    let t0 = Instant::now();
    let adapter = shared_webgl_adapter()?;
    let adapter_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let info = adapter.get_info();
    // 仅在原有的设备初始化路径公开名称，预热不改变纯探测页的 renderer/vendor。
    let _ = SHARED_WEBGL_ADAPTER_NAMES.set((info.name.clone(), format!("0x{:x}", info.vendor)));
    let views = WEBGL_VIEW_DESCRIPTORS.min(adapter.limits().max_non_sampler_bindings);
    let t2 = Instant::now();
    let (device, queue, errors) = request_device(
        &adapter,
        &wgpu::DeviceDescriptor {
            label: Some("verve-webgl-shared"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits {
                max_non_sampler_bindings: views,
                ..wgpu::Limits::default()
            },
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        },
    )?;
    let dev_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let t3 = Instant::now();
    let fallback_2d_view = make_fallback_tex(
        &device,
        &queue,
        wgpu::TextureDimension::D2,
        1,
        wgpu::TextureViewDimension::D2,
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let fallback_cube_view = make_fallback_tex(
        &device,
        &queue,
        wgpu::TextureDimension::D2,
        6,
        wgpu::TextureViewDimension::Cube,
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let fallback_3d_view = make_fallback_tex(
        &device,
        &queue,
        wgpu::TextureDimension::D3,
        1,
        wgpu::TextureViewDimension::D3,
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let fallback_2d_array_view = make_fallback_tex(
        &device,
        &queue,
        wgpu::TextureDimension::D2,
        1,
        wgpu::TextureViewDimension::D2Array,
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let fallback_depth_view = make_fallback_tex(
        &device,
        &queue,
        wgpu::TextureDimension::D2,
        1,
        wgpu::TextureViewDimension::D2,
        wgpu::TextureFormat::Depth32Float,
    );
    let fallback_sampler = SamplerParams::default().build_wgpu(&device, false);
    let fallback_cmp_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("webgl-fallback-cmp"),
        compare: Some(wgpu::CompareFunction::LessEqual),
        ..Default::default()
    });
    let fallback_ms = t3.elapsed().as_secs_f64() * 1000.0;
    if gpu_trace_enabled() {
        eprintln!(
            "[gpu] shared_webgl_device: adapter_wait={adapter_ms:.1}ms device={dev_ms:.1}ms fallback={fallback_ms:.1}ms total={:.1}ms name={:?} type={:?} backend={:?}",
            t0.elapsed().as_secs_f64() * 1000.0,
            info.name,
            info.device_type,
            info.backend
        );
    }
    Ok(Arc::new(SharedWebGlDevice {
        adapter_name: info.name,
        adapter_vendor: format!("0x{:x}", info.vendor),
        device,
        queue,
        _errors: errors,
        mip_pipeline: OnceLock::new(),
        fallback_2d_view,
        fallback_cube_view,
        fallback_3d_view,
        fallback_2d_array_view,
        fallback_depth_view,
        fallback_sampler,
        fallback_cmp_sampler,
    }))
}

/// Returns the process-shared logical WebGL device, reusing an already-live instance or waiting
/// for an in-flight prewarm build so two logical GPU devices are never created concurrently.
pub(super) fn shared_webgl_device() -> Result<Arc<SharedWebGlDevice>, GpuError> {
    let (lock, cv) = device_slot();
    {
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some((gpu, _)) = guard.prewarm_hold.take() {
                return Ok(gpu);
            }
            if let Some(gpu) = guard.weak.upgrade() {
                return Ok(gpu);
            }
            if !guard.building {
                guard.building = true;
                break;
            }
            guard = cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
    }
    let _build_guard = BuildGuard;
    let created = build_shared_webgl_device()?;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    guard.weak = Arc::downgrade(&created);
    Ok(created)
}

/// Starts initializing the shared WebGL logical device on a short-lived background thread so
/// resource setup, shader compilation, program linking, and page JS overlap with graphics driver
/// initialization.
///
/// The prewarmed device is held only briefly until the first context claims it (or until
/// [`reclaim_idle_shared_webgl_device`] expires it), so idle/fingerprint-only pages never pin a
/// permanent ~30–95 MB graphics device for the lifetime of the process.
pub fn prewarm_shared_webgl_device() {
    if has_live_shared_webgl_device() {
        return;
    }
    if std::env::var_os("VERVE_GPU_PREWARM").is_some_and(|v| v == "0") {
        return;
    }
    if PREWARM_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("webgl-gpu-init".into())
        .spawn(|| {
            let (lock, _) = device_slot();
            let should_build = {
                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.prewarm_hold.is_some() || guard.weak.strong_count() > 0 || guard.building {
                    false
                } else {
                    guard.building = true;
                    true
                }
            };
            if should_build {
                let _build_guard = BuildGuard;
                if let Ok(gpu) = build_shared_webgl_device() {
                    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.weak.upgrade().is_none() && guard.prewarm_hold.is_none() {
                        guard.weak = Arc::downgrade(&gpu);
                        guard.prewarm_hold = Some((gpu, Instant::now()));
                    }
                }
            }
            PREWARM_IN_FLIGHT.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        PREWARM_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn make_fallback_tex(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    dimension: wgpu::TextureDimension,
    layers: u32,
    view_dim: wgpu::TextureViewDimension,
    format: wgpu::TextureFormat,
) -> wgpu::TextureView {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("webgl-fallback-tex"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: layers,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if format == wgpu::TextureFormat::Rgba8Unorm {
        let black = [0u8, 0, 0, 255].repeat(layers as usize);
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &black,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: layers,
            },
        );
    }
    tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(view_dim),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_prewarm_releases_reservation_on_cancel_and_never_reserves_device() {
        let slot = (Mutex::new(SharedDeviceSlot::default()), Condvar::new());
        let reservation = reserve_adapter_prewarm(&slot).unwrap();
        assert!(reserve_adapter_prewarm(&slot).is_none());
        {
            let guard = slot.0.lock().unwrap();
            assert!(guard.adapter_building);
            assert!(!guard.building);
            assert!(guard.prewarm_hold.is_none());
            assert_eq!(guard.weak.strong_count(), 0);
        }
        drop(reservation);
        assert!(!slot.0.lock().unwrap().adapter_building);
        assert!(reserve_adapter_prewarm(&slot).is_none());
        slot.0.lock().unwrap().adapter_failed_at = Some(Instant::now() - ADAPTER_PREWARM_COOLDOWN);
        slot.0.lock().unwrap().building = true;
        assert!(reserve_adapter_prewarm(&slot).is_none());
        slot.0.lock().unwrap().building = false;
        assert!(reserve_adapter_prewarm(&slot).is_some());
    }
}
