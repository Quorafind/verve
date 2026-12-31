//! Cross-platform GPU engine for Verve, unifying WebGPU and WebGL 1/2 over a single `wgpu` stack.
//!
//! All rendering happens into offscreen textures so each tab isolate can render without owning a
//! native OS window handle, reading back premultiplied RGBA8 frames once per committed paint.

#[cfg(windows)]
pub mod dxgi;
pub mod glsl;
pub mod surface;
pub mod webgl;
pub mod webgpu;

use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

pub use wgpu;

/// Category of an asynchronous or validation GPU error surfaced to scripts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuErrorKind {
    Validation,
    OutOfMemory,
    Internal,
}

/// One captured or uncaptured GPU error recorded by a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuErrorEvent {
    pub kind: GpuErrorKind,
    pub message: String,
}

impl GpuErrorEvent {
    pub fn from_wgpu(error: wgpu::Error) -> Self {
        match error {
            wgpu::Error::OutOfMemory { .. } => Self {
                kind: GpuErrorKind::OutOfMemory,
                message: "Out of GPU memory".to_owned(),
            },
            wgpu::Error::Validation { description, .. } => Self {
                kind: GpuErrorKind::Validation,
                message: description,
            },
            wgpu::Error::Internal { description, .. } => Self {
                kind: GpuErrorKind::Internal,
                message: description,
            },
        }
    }
}

/// Synchronous error returned by `verve-gpu` engine operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuError {
    pub kind: GpuErrorKind,
    pub message: String,
}

impl GpuError {
    pub fn validation(message: impl Into<String>) -> Self {
        Self {
            kind: GpuErrorKind::Validation,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            kind: GpuErrorKind::Internal,
            message: message.into(),
        }
    }

    pub fn oom(message: impl Into<String>) -> Self {
        Self {
            kind: GpuErrorKind::OutOfMemory,
            message: message.into(),
        }
    }
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GpuError {}

/// Shared uncaptured error queue attached to a logical `wgpu::Device`.
pub type UncapturedErrors = Arc<Mutex<Vec<GpuErrorEvent>>>;

/// Selects the single native GPU backend for the current platform so initializing `wgpu` does not
/// eagerly load unrelated graphics drivers (e.g. Vulkan ICDs and WGL/OpenGL alongside DX12 on Windows).
fn preferred_backends() -> wgpu::Backends {
    if cfg!(target_os = "windows") {
        wgpu::Backends::DX12
    } else if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::PRIMARY
    }
}

/// Process-wide `wgpu::Instance` shared across isolates to avoid redundant backend initialization.
pub fn shared_instance() -> &'static wgpu::Instance {
    static INSTANCE: OnceLock<wgpu::Instance> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        let mut desc = wgpu::InstanceDescriptor {
            backends: preferred_backends(),
            flags: wgpu::InstanceFlags::empty().with_env(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        };
        if cfg!(target_os = "windows") {
            // Use the inbox FXC compiler (`d3dcompiler_47.dll`) rather than probing/loading
            // `dxcompiler.dll` (`Dx12Compiler::Auto`), avoiding ~200 ms of cold DX12 startup.
            desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        }
        wgpu::Instance::new(desc)
    })
}

/// Preferred 8-bit canvas color format for the current target platform, matching WebGPU conventions.
pub fn preferred_canvas_format() -> wgpu::TextureFormat {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        wgpu::TextureFormat::Bgra8Unorm
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    }
}

/// Requests a `wgpu::Adapter`, automatically falling back to a software adapter if hardware fails.
pub fn request_adapter(
    power_preference: wgpu::PowerPreference,
    force_fallback: bool,
) -> Option<wgpu::Adapter> {
    let instance = shared_instance();
    let primary = wgpu::RequestAdapterOptions {
        power_preference,
        force_fallback_adapter: force_fallback,
        compatible_surface: None,
    };
    if let Ok(adapter) = pollster::block_on(instance.request_adapter(&primary)) {
        return Some(adapter);
    }
    if force_fallback {
        return None;
    }
    let fallback = wgpu::RequestAdapterOptions {
        power_preference,
        force_fallback_adapter: true,
        compatible_surface: None,
    };
    pollster::block_on(instance.request_adapter(&fallback)).ok()
}

/// Opens a `wgpu::Device` and `wgpu::Queue` with a non-panicking uncaptured error handler installed.
pub fn request_device(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue, UncapturedErrors), GpuError> {
    let (device, queue) = pollster::block_on(adapter.request_device(desc))
        .map_err(|err| GpuError::internal(format!("Failed to create GPU device: {err}")))?;
    let errors: UncapturedErrors = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&errors);
    device.on_uncaptured_error(Arc::new(move |err| {
        if let Ok(mut guard) = sink.lock() {
            // Bound retained uncaptured errors so a misbehaving page cannot grow memory unbounded.
            if guard.len() < 128 {
                guard.push(GpuErrorEvent::from_wgpu(err));
            }
        }
    }));
    Ok((device, queue, errors))
}

/// Drains all uncaptured errors recorded since the previous call.
pub fn drain_uncaptured(errors: &UncapturedErrors) -> Vec<GpuErrorEvent> {
    match errors.lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => Vec::new(),
    }
}
