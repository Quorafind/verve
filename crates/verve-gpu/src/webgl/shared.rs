//! Shared logical WebGL GPU adapter/device lifecycle, background prewarming, and fallback
//! placeholder textures reused across [`super::WebGlContext`] instances.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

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
/// context's bind-group caches hold at most 257 groups each, of up to 32 textures, so it peaks
/// near 8.5k views; this leaves room for fifteen such contexts across every tab, for 4 MB.
pub(super) const WEBGL_VIEW_DESCRIPTORS: u32 = 131_072;

static SHARED_WEBGL_ADAPTER: OnceLock<Result<wgpu::Adapter, String>> = OnceLock::new();
static ADAPTER_PREWARM_STARTED: AtomicBool = AtomicBool::new(false);
static SHARED_WEBGL_DEVICE: OnceLock<Result<Arc<SharedWebGlDevice>, String>> = OnceLock::new();
static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn gpu_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("VERVE_GPU_TRACE").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

pub(super) fn cached_shared_webgl_device() -> Option<&'static Arc<SharedWebGlDevice>> {
    SHARED_WEBGL_DEVICE.get().and_then(|res| res.as_ref().ok())
}

fn shared_webgl_adapter() -> Result<&'static wgpu::Adapter, GpuError> {
    let res = SHARED_WEBGL_ADAPTER.get_or_init(|| {
        let t0 = std::time::Instant::now();
        let _ = crate::shared_instance();
        let inst_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = std::time::Instant::now();
        // Prefer low-power integrated adapters on hybrid laptops to save ~50 MB of driver private
        // memory and shorten device creation; discrete-only machines still return their hardware GPU.
        let adapter = request_adapter(wgpu::PowerPreference::LowPower, false)
            .ok_or_else(|| "No GPU adapter available for WebGL".to_owned())?;
        let adapter_ms = t1.elapsed().as_secs_f64() * 1000.0;
        if gpu_trace_enabled() {
            let info = adapter.get_info();
            eprintln!(
                "[gpu] shared_webgl_adapter: inst={inst_ms:.1}ms adapter={adapter_ms:.1}ms name={:?} type={:?} backend={:?}",
                info.name, info.device_type, info.backend
            );
        }
        Ok(adapter)
    });
    res.as_ref().map_err(|e| GpuError::internal(e.clone()))
}

/// Enumerates the shared WebGL `wgpu::Adapter` on a background thread without creating a logical
/// `wgpu::Device` or allocating driver view/texture memory.
///
/// Cold DX12/DXGI adapter enumeration takes ~350–500 ms on first process launch; running it off
/// the main thread during browser startup / network fetches overlaps driver enumeration with page
/// loading so first-draw fingerprint or canvas calls no longer stall the JS thread.
pub fn prewarm_shared_webgl_adapter() {
    if SHARED_WEBGL_ADAPTER.get().is_some() {
        return;
    }
    if std::env::var_os("VERVE_GPU_PREWARM").is_some_and(|v| v == "0") {
        return;
    }
    if ADAPTER_PREWARM_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("webgl-adapter-prewarm".into())
        .spawn(|| {
            let _ = shared_webgl_adapter();
        });
    if spawned.is_err() {
        ADAPTER_PREWARM_STARTED.store(false, Ordering::Release);
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn shared_webgl_device() -> Result<Arc<SharedWebGlDevice>, GpuError> {
    let res = SHARED_WEBGL_DEVICE.get_or_init(|| {
        let t0 = std::time::Instant::now();
        let adapter = shared_webgl_adapter().map_err(|e| e.message)?;
        let adapter_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let info = adapter.get_info();
        let views = WEBGL_VIEW_DESCRIPTORS.min(adapter.limits().max_non_sampler_bindings);
        let t2 = std::time::Instant::now();
        let (device, queue, errors) = request_device(
            adapter,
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
        )
        .map_err(|e| e.message)?;
        let dev_ms = t2.elapsed().as_secs_f64() * 1000.0;
        let t3 = std::time::Instant::now();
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
            fallback_2d_view,
            fallback_cube_view,
            fallback_3d_view,
            fallback_2d_array_view,
            fallback_depth_view,
            fallback_sampler,
            fallback_cmp_sampler,
        }))
    });
    res.clone().map_err(GpuError::internal)
}

/// Starts enumerating the shared WebGL adapter/device on a short-lived background thread so
/// resource setup, shader compilation, program linking, and page JS overlap with graphics driver
/// initialization.
///
/// Only triggered once a page actually creates WebGL buffers/textures/shaders/programs (not on
/// pure `getContext('webgl')` + `getParameter` capability probes), so non-WebGL pages pay zero
/// GPU driver memory overhead. Set `VERVE_GPU_PREWARM=0` to disable background prewarm.
pub fn prewarm_shared_webgl_device() {
    if SHARED_WEBGL_DEVICE.get().is_some() {
        return;
    }
    if std::env::var_os("VERVE_GPU_PREWARM").is_some_and(|v| v == "0") {
        return;
    }
    if PREWARM_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("webgl-gpu-init".into())
        .spawn(|| {
            let _ = shared_webgl_device();
        });
    if spawned.is_err() {
        PREWARM_STARTED.store(false, Ordering::Release);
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
