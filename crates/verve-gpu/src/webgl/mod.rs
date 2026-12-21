//! WebGL 1 and WebGL 2 engine built over `wgpu 29.0.4` and the built-in GLSL ES → WGSL translator.

mod batch;
pub mod constants;
mod draw;
mod resources;
pub mod state;
pub mod texture;

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::glsl::{self, GlType, ProgramReflection, SamplerKind, ShaderStage, UniformInfo};
use crate::surface::{OffscreenSurface, SurfaceAlpha};
use crate::{GpuError, UncapturedErrors, request_adapter, request_device};

use batch::{Bg0Key, Bg1Key, PendingPass, UniformRingPool};
use constants as gl;
use state::*;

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
const WEBGL_VIEW_DESCRIPTORS: u32 = 131_072;

static SHARED_WEBGL_DEVICE: OnceLock<Result<Arc<SharedWebGlDevice>, String>> = OnceLock::new();
static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn gpu_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("VERVE_GPU_TRACE").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

#[allow(clippy::too_many_lines)]
fn shared_webgl_device() -> Result<Arc<SharedWebGlDevice>, GpuError> {
    let res = SHARED_WEBGL_DEVICE.get_or_init(|| {
        let t0 = std::time::Instant::now();
        let _ = crate::shared_instance();
        let inst_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = std::time::Instant::now();
        // Prefer low-power integrated adapters on hybrid laptops to save ~50 MB of driver private
        // memory and shorten device creation; discrete-only machines still return their hardware GPU.
        let adapter = request_adapter(wgpu::PowerPreference::LowPower, false)
            .ok_or_else(|| "No GPU adapter available for WebGL".to_owned())?;
        let adapter_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let info = adapter.get_info();
        let views = WEBGL_VIEW_DESCRIPTORS.min(adapter.limits().max_non_sampler_bindings);
        let t2 = std::time::Instant::now();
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
                "[gpu] shared_webgl_device: inst={inst_ms:.1}ms adapter={adapter_ms:.1}ms device={dev_ms:.1}ms fallback={fallback_ms:.1}ms total={:.1}ms name={:?} type={:?} backend={:?}",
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

/// Lazily initialized per-context `wgpu` handles for a [`WebGlContext`].
///
/// Kept `None` until the context actually uploads GPU textures, clears, draws, or reads back
/// pixels, so fingerprint/capability-only `getContext('webgl')` calls incur zero graphics driver
/// initialization or VRAM overhead, and resource setup / `compileShader` / `linkProgram` can
/// overlap with background adapter enumeration.
pub(crate) struct WebGlBackend {
    pub(crate) gpu: Arc<SharedWebGlDevice>,
    pub(crate) uniform_pool: UniformRingPool,
    pub(crate) generic_attrib_buf: wgpu::Buffer,
}

impl WebGlBackend {
    fn create(generic_attribs: &[[f32; 4]; MAX_VERTEX_ATTRIBS]) -> Result<Self, GpuError> {
        let gpu = shared_webgl_device()?;
        let uniform_pool = UniformRingPool::new(&gpu.device);
        let generic_attrib_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("webgl-generic-attribs"),
            size: (MAX_VERTEX_ATTRIBS * 16) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(
            &generic_attrib_buf,
            0,
            bytemuck::cast_slice(generic_attribs),
        );
        Ok(Self {
            gpu,
            uniform_pool,
            generic_attrib_buf,
        })
    }
}

/// Complete WebGL 1 / WebGL 2 rendering context backed lazily by `wgpu`.
pub struct WebGlContext {
    pub is_webgl2: bool,
    pub attrs: WebGlAttributes,
    pub(crate) backend: Option<WebGlBackend>,
    pub surface: OffscreenSurface,
    pub(crate) default_depth: Option<wgpu::Texture>,
    pub(crate) default_depth_size: (u32, u32),
    pub state: GlState,
    pub error: u32,
    pub context_lost: bool,
    next_id: u32,
    pub buffers: HashMap<u32, GlBuffer>,
    pub textures: HashMap<u32, GlTexture>,
    pub samplers: HashMap<u32, GlSampler>,
    pub shaders: HashMap<u32, GlShader>,
    pub programs: HashMap<u32, GlProgram>,
    pub vaos: HashMap<u32, GlVao>,
    pub fbos: HashMap<u32, GlFramebuffer>,
    pub rbos: HashMap<u32, GlRenderbuffer>,
    pub(crate) pipelines: HashMap<PipelineKey, Arc<wgpu::RenderPipeline>>,
    pub(crate) bg0_cache: HashMap<Bg0Key, Arc<wgpu::BindGroup>>,
    pub(crate) bg1_cache: HashMap<Bg1Key, Arc<wgpu::BindGroup>>,
    pub(crate) generic_attribs_dirty: bool,
    pub(crate) pending: Option<PendingPass>,
}

impl WebGlContext {
    /// Creates a new WebGL 1 or WebGL 2 context of `(width, height)` without touching `wgpu` yet.
    pub fn new(
        is_webgl2: bool,
        width: u32,
        height: u32,
        attrs: WebGlAttributes,
    ) -> Result<Self, GpuError> {
        let alpha = if attrs.alpha {
            SurfaceAlpha::Premultiplied
        } else {
            SurfaceAlpha::Opaque
        };
        let surface = OffscreenSurface::new(
            width,
            height,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::TEXTURE_BINDING,
            alpha,
        );
        let state = GlState::new(width, height);
        let mut vaos = HashMap::new();
        vaos.insert(0, GlVao::default());

        Ok(Self {
            is_webgl2,
            attrs,
            backend: None,
            surface,
            default_depth: None,
            default_depth_size: (0, 0),
            state,
            error: gl::NO_ERROR,
            context_lost: false,
            next_id: 0,
            buffers: HashMap::new(),
            textures: HashMap::new(),
            samplers: HashMap::new(),
            shaders: HashMap::new(),
            programs: HashMap::new(),
            vaos,
            fbos: HashMap::new(),
            rbos: HashMap::new(),
            pipelines: HashMap::new(),
            bg0_cache: HashMap::new(),
            bg1_cache: HashMap::new(),
            generic_attribs_dirty: false,
            pending: None,
        })
    }

    /// Returns whether this context has already initialized its underlying `wgpu` backend.
    pub fn is_gpu_initialized(&self) -> bool {
        self.backend.is_some()
    }

    /// Ensures the underlying `wgpu` backend is initialized, returning `false` if GPU creation fails.
    pub(crate) fn ensure_backend(&mut self) -> bool {
        if self.backend.is_some() {
            return true;
        }
        match WebGlBackend::create(&self.state.generic_attribs) {
            Ok(backend) => {
                self.generic_attribs_dirty = false;
                self.backend = Some(backend);
                true
            }
            Err(_) => {
                self.context_lost = true;
                false
            }
        }
    }

    /// Returns a cloned handle to the shared GPU device, initializing the backend on first use.
    pub(crate) fn ensure_gpu(&mut self) -> Option<Arc<SharedWebGlDevice>> {
        self.ensure_backend()
            .then(|| Arc::clone(&self.backend.as_ref().expect("backend initialized").gpu))
    }

    pub fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    pub fn set_error(&mut self, err: u32) {
        if self.error == gl::NO_ERROR {
            self.error = err;
        }
    }

    pub fn get_error(&mut self) -> u32 {
        std::mem::replace(&mut self.error, gl::NO_ERROR)
    }

    pub fn renderer_name(&self) -> &str {
        if let Some(backend) = &self.backend {
            return &backend.gpu.adapter_name;
        }
        if let Some(Ok(gpu)) = SHARED_WEBGL_DEVICE.get() {
            return &gpu.adapter_name;
        }
        if cfg!(target_os = "windows") {
            "Direct3D12 (Verve)"
        } else if cfg!(target_os = "macos") {
            "Metal (Verve)"
        } else {
            "WebGL (Verve)"
        }
    }

    pub fn vendor_name(&self) -> &str {
        if let Some(backend) = &self.backend {
            return backend.gpu.adapter_vendor.as_str();
        }
        if let Some(Ok(gpu)) = SHARED_WEBGL_DEVICE.get() {
            return gpu.adapter_vendor.as_str();
        }
        "Verve"
    }

    pub fn drawing_buffer_size(&self) -> (u32, u32) {
        (self.surface.width(), self.surface.height())
    }

    /// Resizes the default drawing buffer.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.flush_pending();
        self.surface.resize(width, height);
        self.default_depth = None;
        self.default_depth_size = (0, 0);
    }

    /// Updates a constant vertex attribute value and marks the shared GPU buffer dirty.
    pub fn set_generic_attrib(&mut self, index: usize, value: [f32; 4]) {
        if index < self.state.generic_attribs.len() && self.state.generic_attribs[index] != value {
            self.flush_pending_if_draws();
            self.state.generic_attribs[index] = value;
            self.generic_attribs_dirty = true;
        }
    }

    /// Reads back the default canvas surface if dirty (or `force` is true), coalescing any
    /// pending render pass and the readback copy into a single `queue.submit`.
    pub fn readback(&mut self, force: bool) -> Result<Option<(u32, u32, Vec<u8>)>, GpuError> {
        let pending_default = self
            .pending
            .as_ref()
            .is_some_and(|p| !p.is_fbo && !p.is_empty());
        if !force && !self.surface.is_dirty() && !pending_default {
            return Ok(None);
        }
        self.flush_pending_with_readback()
    }

    // ─── Buffers ────────────────────────────────────────────────────────────────────────────

    pub fn create_buffer(&mut self) -> u32 {
        prewarm_shared_webgl_device();
        let id = self.alloc_id();
        self.buffers.insert(id, GlBuffer::new());
        id
    }

    pub fn delete_buffer(&mut self, id: u32) {
        self.flush_pending_if_draws();
        self.buffers.remove(&id);
        self.bg1_cache.clear();
        if self.state.array_buffer == id {
            self.state.array_buffer = 0;
        }
        if self.state.uniform_buffer == id {
            self.state.uniform_buffer = 0;
        }
        for vao in self.vaos.values_mut() {
            if vao.element_buffer == id {
                vao.element_buffer = 0;
            }
        }
    }

    pub fn bind_buffer(&mut self, target: u32, id: u32) {
        match target {
            gl::ARRAY_BUFFER => self.state.array_buffer = id,
            gl::ELEMENT_ARRAY_BUFFER => {
                if let Some(vao) = self.vaos.get_mut(&self.state.current_vao) {
                    vao.element_buffer = id;
                }
            }
            gl::UNIFORM_BUFFER => self.state.uniform_buffer = id,
            gl::COPY_READ_BUFFER => self.state.copy_read_buffer = id,
            gl::COPY_WRITE_BUFFER => self.state.copy_write_buffer = id,
            gl::PIXEL_PACK_BUFFER => self.state.pixel_pack_buffer = id,
            gl::PIXEL_UNPACK_BUFFER => self.state.pixel_unpack_buffer = id,
            _ => self.set_error(gl::INVALID_ENUM),
        }
    }

    pub fn bind_buffer_base(&mut self, target: u32, index: u32, id: u32) {
        if target == gl::UNIFORM_BUFFER && (index as usize) < MAX_UBO_BINDINGS {
            self.state.uniform_buffer = id;
            self.state.ubo_bindings[index as usize] = UboBinding {
                buffer: id,
                offset: 0,
                size: 0,
            };
        }
    }

    pub fn bind_buffer_range(&mut self, target: u32, index: u32, id: u32, offset: u64, size: u64) {
        if target == gl::UNIFORM_BUFFER && (index as usize) < MAX_UBO_BINDINGS {
            self.state.uniform_buffer = id;
            self.state.ubo_bindings[index as usize] = UboBinding {
                buffer: id,
                offset,
                size,
            };
        }
    }

    pub fn bound_buffer_for(&self, target: u32) -> u32 {
        match target {
            gl::ARRAY_BUFFER => self.state.array_buffer,
            gl::ELEMENT_ARRAY_BUFFER => self
                .vaos
                .get(&self.state.current_vao)
                .map_or(0, |v| v.element_buffer),
            gl::UNIFORM_BUFFER => self.state.uniform_buffer,
            gl::COPY_READ_BUFFER => self.state.copy_read_buffer,
            gl::COPY_WRITE_BUFFER => self.state.copy_write_buffer,
            gl::PIXEL_PACK_BUFFER => self.state.pixel_pack_buffer,
            gl::PIXEL_UNPACK_BUFFER => self.state.pixel_unpack_buffer,
            _ => 0,
        }
    }

    pub fn buffer_data(&mut self, target: u32, data: &[u8], usage: u32) {
        let id = self.bound_buffer_for(target);
        if id == 0 {
            self.set_error(gl::INVALID_OPERATION);
            return;
        }
        self.flush_pending_if_draws();
        if let Some(buf) = self.buffers.get_mut(&id) {
            buf.usage = usage;
            buf.cpu_data.clear();
            buf.cpu_data.extend_from_slice(data);
            buf.gpu_dirty = true;
        }
    }

    pub fn buffer_data_empty(&mut self, target: u32, byte_len: usize, usage: u32) {
        let id = self.bound_buffer_for(target);
        if id == 0 {
            self.set_error(gl::INVALID_OPERATION);
            return;
        }
        self.flush_pending_if_draws();
        if let Some(buf) = self.buffers.get_mut(&id) {
            buf.usage = usage;
            buf.cpu_data.clear();
            buf.cpu_data.resize(byte_len, 0);
            buf.gpu_dirty = true;
        }
    }

    pub fn buffer_sub_data(&mut self, target: u32, offset: usize, data: &[u8]) {
        let id = self.bound_buffer_for(target);
        if id == 0 {
            self.set_error(gl::INVALID_OPERATION);
            return;
        }
        self.flush_pending_if_draws();
        if let Some(buf) = self.buffers.get_mut(&id) {
            let end = offset.saturating_add(data.len());
            if end > buf.cpu_data.len() {
                self.set_error(gl::INVALID_VALUE);
                return;
            }
            buf.cpu_data[offset..end].copy_from_slice(data);
            if let Some(backend) = &self.backend {
                buf.sync_sub_range(&backend.gpu.device, &backend.gpu.queue, offset, data.len());
            } else {
                buf.gpu_dirty = true;
            }
        }
    }

    // ─── VAO & Vertex Attribs ───────────────────────────────────────────────────────────────

    pub fn create_vao(&mut self) -> u32 {
        let id = self.alloc_id();
        self.vaos.insert(id, GlVao::default());
        id
    }

    pub fn delete_vao(&mut self, id: u32) {
        if id != 0 {
            self.vaos.remove(&id);
            if self.state.current_vao == id {
                self.state.current_vao = 0;
            }
        }
    }

    pub fn bind_vao(&mut self, id: u32) {
        if id == 0 || self.vaos.contains_key(&id) {
            self.state.current_vao = id;
        }
    }

    pub fn enable_vertex_attrib_array(&mut self, index: u32, enabled: bool) {
        if (index as usize) >= MAX_VERTEX_ATTRIBS {
            self.set_error(gl::INVALID_VALUE);
            return;
        }
        if let Some(vao) = self.vaos.get_mut(&self.state.current_vao) {
            vao.attribs[index as usize].enabled = enabled;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vertex_attrib_pointer(
        &mut self,
        index: u32,
        size: u32,
        gl_type: u32,
        normalized: bool,
        stride: u32,
        offset: u64,
        integer: bool,
    ) {
        if (index as usize) >= MAX_VERTEX_ATTRIBS {
            self.set_error(gl::INVALID_VALUE);
            return;
        }
        let buffer = self.state.array_buffer;
        if let Some(vao) = self.vaos.get_mut(&self.state.current_vao) {
            let a = &mut vao.attribs[index as usize];
            a.buffer = buffer;
            a.size = size;
            a.gl_type = gl_type;
            a.normalized = normalized;
            a.integer = integer;
            a.stride = stride;
            a.offset = offset;
        }
    }

    pub fn vertex_attrib_divisor(&mut self, index: u32, divisor: u32) {
        if (index as usize) < MAX_VERTEX_ATTRIBS
            && let Some(vao) = self.vaos.get_mut(&self.state.current_vao)
        {
            vao.attribs[index as usize].divisor = divisor;
        }
    }

    // ─── Shaders & Programs ─────────────────────────────────────────────────────────────────

    pub fn create_shader(&mut self, gl_type: u32) -> u32 {
        let stage = match gl_type {
            gl::VERTEX_SHADER => ShaderStage::Vertex,
            gl::FRAGMENT_SHADER => ShaderStage::Fragment,
            _ => {
                self.set_error(gl::INVALID_ENUM);
                return 0;
            }
        };
        let id = self.alloc_id();
        self.shaders.insert(
            id,
            GlShader {
                stage,
                gl_type,
                source: String::new(),
                ast: None,
                compiled: false,
                log: String::new(),
                deleted: false,
            },
        );
        prewarm_shared_webgl_device();
        id
    }

    pub fn shader_source(&mut self, id: u32, source: String) {
        if let Some(s) = self.shaders.get_mut(&id) {
            s.source = source;
        }
    }

    pub fn compile_shader(&mut self, id: u32) {
        let mut compiled = false;
        if let Some(s) = self.shaders.get_mut(&id) {
            match glsl::compile_shader(&s.source) {
                Ok(ast) => {
                    s.ast = Some(ast);
                    s.compiled = true;
                    s.log.clear();
                    compiled = true;
                }
                Err(err) => {
                    s.ast = None;
                    s.compiled = false;
                    s.log = err;
                }
            }
        }
        if compiled {
            prewarm_shared_webgl_device();
        }
    }

    pub fn delete_shader(&mut self, id: u32) {
        if let Some(s) = self.shaders.get_mut(&id) {
            s.deleted = true;
        }
    }

    pub fn create_program(&mut self) -> u32 {
        prewarm_shared_webgl_device();
        let id = self.alloc_id();
        self.programs.insert(id, GlProgram::new());
        id
    }

    pub fn attach_shader(&mut self, prog_id: u32, shader_id: u32) {
        let Some(stage) = self.shaders.get(&shader_id).map(|s| s.stage) else {
            self.set_error(gl::INVALID_VALUE);
            return;
        };
        if let Some(p) = self.programs.get_mut(&prog_id) {
            match stage {
                ShaderStage::Vertex => p.vs_id = Some(shader_id),
                ShaderStage::Fragment => p.fs_id = Some(shader_id),
            }
        }
    }

    pub fn detach_shader(&mut self, prog_id: u32, shader_id: u32) {
        if let Some(p) = self.programs.get_mut(&prog_id) {
            if p.vs_id == Some(shader_id) {
                p.vs_id = None;
            }
            if p.fs_id == Some(shader_id) {
                p.fs_id = None;
            }
        }
    }

    pub fn bind_attrib_location(&mut self, prog_id: u32, index: u32, name: String) {
        if let Some(p) = self.programs.get_mut(&prog_id) {
            p.bound_attribs.insert(name, index);
        }
    }

    pub fn link_program(&mut self, prog_id: u32) {
        let Some((vs_id, fs_id, bound)) = self
            .programs
            .get(&prog_id)
            .map(|p| (p.vs_id, p.fs_id, p.bound_attribs.clone()))
        else {
            return;
        };
        let (Some(vs_ast), Some(fs_ast)) = (
            vs_id
                .and_then(|id| self.shaders.get(&id))
                .and_then(|s| s.ast.as_ref()),
            fs_id
                .and_then(|id| self.shaders.get(&id))
                .and_then(|s| s.ast.as_ref()),
        ) else {
            if let Some(p) = self.programs.get_mut(&prog_id) {
                p.linked = false;
                p.log = "Missing compiled vertex or fragment shader".into();
            }
            return;
        };
        let translated = match glsl::link_program(vs_ast, fs_ast, &bound) {
            Ok(t) => t,
            Err(err) => {
                if let Some(p) = self.programs.get_mut(&prog_id) {
                    p.linked = false;
                    p.log = err;
                }
                return;
            }
        };
        let binding_size = u64::from(translated.reflection.default_uniform_size)
            .max(16)
            .div_ceil(16)
            * 16;
        if let Some(p) = self.programs.get_mut(&prog_id) {
            p.generation += 1;
            p.linked = true;
            p.log.clear();
            p.default_uniform_binding_size = binding_size;
            p.uniform_bytes = vec![0u8; binding_size as usize];
            p.sampler_units = vec![0u32; translated.reflection.samplers.len()];
            p.ubo_bindings = (0..translated.reflection.uniform_blocks.len() as u32).collect();
            p.reflection = Some(Arc::new(translated.reflection));
            p.vertex_wgsl = Some(translated.vertex_wgsl);
            p.fragment_wgsl = Some(translated.fragment_wgsl);
            // Defer wgpu shader-module and layout creation until first draw so linkProgram does
            // not synchronously block the page thread on GPU adapter enumeration.
            p.vs_module = None;
            p.fs_module = None;
            p.bgl0 = None;
            p.bgl1 = None;
            p.pipeline_layout = None;
        }
        prewarm_shared_webgl_device();
    }

    /// Lazily compiles a linked program's translated WGSL into `wgpu` shader modules and layouts.
    pub(crate) fn ensure_program_gpu(&mut self, prog_id: u32) -> bool {
        let Some(p) = self.programs.get(&prog_id) else {
            return false;
        };
        if !p.linked {
            return false;
        }
        if p.vs_module.is_some()
            && p.fs_module.is_some()
            && p.bgl0.is_some()
            && p.pipeline_layout.is_some()
        {
            return true;
        }
        let (Some(vs_wgsl), Some(fs_wgsl), Some(refl)) = (
            p.vertex_wgsl.clone(),
            p.fragment_wgsl.clone(),
            p.reflection.as_ref().map(Arc::clone),
        ) else {
            return false;
        };
        let binding_size = p.default_uniform_binding_size;
        let Some(gpu) = self.ensure_gpu() else {
            return false;
        };
        let vs_module = Arc::new(
            gpu.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("webgl-vs"),
                    source: wgpu::ShaderSource::Wgsl(vs_wgsl.into()),
                }),
        );
        let fs_module = Arc::new(
            gpu.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("webgl-fs"),
                    source: wgpu::ShaderSource::Wgsl(fs_wgsl.into()),
                }),
        );
        let (bgl0, bgl1, pipeline_layout) = build_program_layouts(&gpu.device, &refl, binding_size);
        if let Some(p) = self.programs.get_mut(&prog_id) {
            p.vs_module = Some(vs_module);
            p.fs_module = Some(fs_module);
            p.bgl0 = Some(bgl0);
            p.bgl1 = bgl1;
            p.pipeline_layout = Some(pipeline_layout);
            p.vertex_wgsl = None;
            p.fragment_wgsl = None;
            true
        } else {
            false
        }
    }

    pub fn use_program(&mut self, prog_id: u32) {
        self.state.current_program = prog_id;
    }

    pub fn delete_program(&mut self, prog_id: u32) {
        if let Some(p) = self.programs.get_mut(&prog_id) {
            p.deleted = true;
        }
        if self.state.current_program != prog_id {
            self.programs.remove(&prog_id);
        }
    }

    pub fn get_attrib_location(&self, prog_id: u32, name: &str) -> i32 {
        self.programs
            .get(&prog_id)
            .and_then(|p| p.reflection.as_ref())
            .and_then(|r| r.attribs.iter().find(|a| a.name == name))
            .map_or(-1, |a| a.location as i32)
    }

    /// Looks up a uniform by name (handling both `arr` and `arr[0]` queries).
    pub fn get_uniform_index(&self, prog_id: u32, name: &str) -> Option<usize> {
        let refl = self.programs.get(&prog_id)?.reflection.as_ref()?;
        let clean = name.strip_suffix("[0]").unwrap_or(name);
        refl.uniforms
            .iter()
            .position(|u| u.name == name || u.name == clean)
    }

    /// Writes float uniform values into the active program's default uniform buffer.
    pub fn set_uniform_floats(&mut self, prog_id: u32, loc_idx: usize, comps: usize, data: &[f32]) {
        let Some(prog) = self.programs.get_mut(&prog_id) else {
            return;
        };
        let Some(info) = prog
            .reflection
            .as_ref()
            .and_then(|r| r.uniforms.get(loc_idx))
            .cloned()
        else {
            return;
        };
        if info.sampler_index.is_some() {
            return;
        }
        let count = (data.len() / comps).min(info.array_len.max(1) as usize);
        let stride = if info.elem_stride > 0 {
            info.elem_stride as usize
        } else {
            comps * 4
        };
        for i in 0..count {
            let off = info.byte_offset as usize + i * stride;
            let src = &data[i * comps..(i + 1) * comps];
            let bytes = bytemuck::cast_slice(src);
            if off + bytes.len() <= prog.uniform_bytes.len() {
                prog.uniform_bytes[off..off + bytes.len()].copy_from_slice(bytes);
            }
        }
    }

    /// Writes integer/bool/sampler uniform values into the active program.
    pub fn set_uniform_ints(&mut self, prog_id: u32, loc_idx: usize, comps: usize, data: &[i32]) {
        let Some(prog) = self.programs.get_mut(&prog_id) else {
            return;
        };
        let Some(info) = prog
            .reflection
            .as_ref()
            .and_then(|r| r.uniforms.get(loc_idx))
            .cloned()
        else {
            return;
        };
        if let Some(base_smp) = info.sampler_index {
            for (i, &unit) in data.iter().take(info.array_len.max(1) as usize).enumerate() {
                let slot = base_smp as usize + i;
                if slot < prog.sampler_units.len() {
                    prog.sampler_units[slot] = unit.max(0) as u32;
                }
            }
            return;
        }
        let is_bool = matches!(
            info.ty,
            GlType::Scalar(glsl::Scalar::Bool) | GlType::Vec(glsl::Scalar::Bool, _)
        );
        let count = (data.len() / comps).min(info.array_len.max(1) as usize);
        let stride = if info.elem_stride > 0 {
            info.elem_stride as usize
        } else {
            comps * 4
        };
        for i in 0..count {
            let off = info.byte_offset as usize + i * stride;
            for c in 0..comps {
                let v = data[i * comps + c];
                let bytes = if is_bool {
                    u32::from(v != 0).to_le_bytes()
                } else {
                    v.to_le_bytes()
                };
                if off + c * 4 + 4 <= prog.uniform_bytes.len() {
                    prog.uniform_bytes[off + c * 4..off + c * 4 + 4].copy_from_slice(&bytes);
                }
            }
        }
    }

    /// Writes `mat2`/`mat3`/`mat4` uniform matrices (respecting WGSL column alignment).
    pub fn set_uniform_matrix(
        &mut self,
        prog_id: u32,
        loc_idx: usize,
        cols: usize,
        rows: usize,
        transpose: bool,
        data: &[f32],
    ) {
        let Some(prog) = self.programs.get_mut(&prog_id) else {
            return;
        };
        let Some(info) = prog
            .reflection
            .as_ref()
            .and_then(|r| r.uniforms.get(loc_idx))
            .cloned()
        else {
            return;
        };
        let elems_per_mat = cols * rows;
        let col_stride_bytes = if rows >= 3 { 16 } else { 8 };
        let mat_stride_bytes = if info.elem_stride > 0 {
            info.elem_stride as usize
        } else {
            cols * col_stride_bytes
        };
        let count = (data.len() / elems_per_mat).min(info.array_len.max(1) as usize);
        for m in 0..count {
            let mat = &data[m * elems_per_mat..(m + 1) * elems_per_mat];
            let base = info.byte_offset as usize + m * mat_stride_bytes;
            for c in 0..cols {
                for r in 0..rows {
                    let val = if transpose {
                        mat[r * cols + c]
                    } else {
                        mat[c * rows + r]
                    };
                    let off = base + c * col_stride_bytes + r * 4;
                    if off + 4 <= prog.uniform_bytes.len() {
                        prog.uniform_bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
                    }
                }
            }
        }
    }

    pub fn get_uniform_block_index(&self, prog_id: u32, name: &str) -> u32 {
        self.programs
            .get(&prog_id)
            .and_then(|p| p.reflection.as_ref())
            .and_then(|r| r.uniform_blocks.iter().position(|b| b.block_name == name))
            .map_or(gl::INVALID_INDEX, |i| i as u32)
    }

    pub fn uniform_block_binding(&mut self, prog_id: u32, block_index: u32, binding_point: u32) {
        if let Some(p) = self.programs.get_mut(&prog_id)
            && (block_index as usize) < p.ubo_bindings.len()
        {
            p.ubo_bindings[block_index as usize] = binding_point;
        }
    }
}

fn build_program_layouts(
    device: &wgpu::Device,
    refl: &ProgramReflection,
    uniform_binding_size: u64,
) -> (
    wgpu::BindGroupLayout,
    Option<wgpu::BindGroupLayout>,
    wgpu::PipelineLayout,
) {
    let mut entries0 = vec![wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: true,
            min_binding_size: NonZeroU64::new(uniform_binding_size),
        },
        count: None,
    }];
    for s in &refl.samplers {
        let (view_dim, sample_type) = sampler_bgl_info(s.kind);
        entries0.push(wgpu::BindGroupLayoutEntry {
            binding: s.tex_binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type,
                view_dimension: view_dim,
                multisampled: false,
            },
            count: None,
        });
        entries0.push(wgpu::BindGroupLayoutEntry {
            binding: s.smp_binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Sampler(if s.kind.is_shadow() {
                wgpu::SamplerBindingType::Comparison
            } else {
                wgpu::SamplerBindingType::Filtering
            }),
            count: None,
        });
    }
    let bgl0 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("webgl-bgl0"),
        entries: &entries0,
    });
    let bgl1 = (!refl.uniform_blocks.is_empty()).then(|| {
        let entries1: Vec<wgpu::BindGroupLayoutEntry> = refl
            .uniform_blocks
            .iter()
            .map(|b| wgpu::BindGroupLayoutEntry {
                binding: b.binding,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            })
            .collect();
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("webgl-bgl1"),
            entries: &entries1,
        })
    });
    let mut bgls = vec![Some(&bgl0)];
    if let Some(ref b1) = bgl1 {
        bgls.push(Some(b1));
    }
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("webgl-pipeline-layout"),
        bind_group_layouts: &bgls,
        immediate_size: 0,
    });
    (bgl0, bgl1, pipeline_layout)
}

fn sampler_bgl_info(kind: SamplerKind) -> (wgpu::TextureViewDimension, wgpu::TextureSampleType) {
    let dim = match kind {
        SamplerKind::Cube | SamplerKind::CubeShadow | SamplerKind::ICube | SamplerKind::UCube => {
            wgpu::TextureViewDimension::Cube
        }
        SamplerKind::D3 | SamplerKind::I3D | SamplerKind::U3D => wgpu::TextureViewDimension::D3,
        SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray => {
            wgpu::TextureViewDimension::D2Array
        }
        _ => wgpu::TextureViewDimension::D2,
    };
    let sample_type = match kind {
        SamplerKind::D2Shadow | SamplerKind::CubeShadow => wgpu::TextureSampleType::Depth,
        SamplerKind::I2D | SamplerKind::I3D | SamplerKind::I2DArray | SamplerKind::ICube => {
            wgpu::TextureSampleType::Sint
        }
        SamplerKind::U2D | SamplerKind::U3D | SamplerKind::U2DArray | SamplerKind::UCube => {
            wgpu::TextureSampleType::Uint
        }
        _ => wgpu::TextureSampleType::Float { filterable: true },
    };
    (dim, sample_type)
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

/// Helper to query active uniform info by index.
pub fn active_uniform(ctx: &WebGlContext, prog_id: u32, index: usize) -> Option<&UniformInfo> {
    ctx.programs
        .get(&prog_id)?
        .reflection
        .as_ref()?
        .uniforms
        .get(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link_test_program(ctx: &mut WebGlContext, vs_src: &str, fs_src: &str) -> u32 {
        let vs = ctx.create_shader(gl::VERTEX_SHADER);
        ctx.shader_source(vs, vs_src.into());
        ctx.compile_shader(vs);
        assert!(
            ctx.shaders[&vs].compiled,
            "VS log: {}",
            ctx.shaders[&vs].log
        );
        let fs = ctx.create_shader(gl::FRAGMENT_SHADER);
        ctx.shader_source(fs, fs_src.into());
        ctx.compile_shader(fs);
        assert!(
            ctx.shaders[&fs].compiled,
            "FS log: {}",
            ctx.shaders[&fs].log
        );
        let prog = ctx.create_program();
        ctx.attach_shader(prog, vs);
        ctx.attach_shader(prog, fs);
        ctx.link_program(prog);
        assert!(
            ctx.programs[&prog].linked,
            "link log: {}",
            ctx.programs[&prog].log
        );
        prog
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn webgl2_draws_indexed_textured_quad_and_fbo_pingpong() {
        let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("ctx");
        let prog = link_test_program(
            &mut ctx,
            r#"#version 300 es
            in vec2 aPos;
            in vec2 aUv;
            out vec2 vUv;
            void main() {
                vUv = aUv;
                gl_Position = vec4(aPos, 0.0, 1.0);
            }"#,
            r#"#version 300 es
            precision highp float;
            uniform sampler2D uTex;
            uniform vec4 uTint;
            in vec2 vUv;
            out vec4 outColor;
            void main() {
                outColor = texture(uTex, vUv) * uTint;
            }"#,
        );

        // Create FBO + color texture, clear it to solid red, then sample it into the main canvas.
        let fbo_tex = ctx.create_texture();
        ctx.bind_texture(gl::TEXTURE_2D, fbo_tex);
        ctx.tex_image_2d(
            gl::TEXTURE_2D,
            0,
            gl::RGBA8,
            16,
            16,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            None,
        );
        ctx.tex_parameter(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as f32);
        ctx.tex_parameter(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as f32);

        let fbo = ctx.create_framebuffer();
        ctx.bind_framebuffer(gl::FRAMEBUFFER, fbo);
        ctx.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            fbo_tex,
            0,
        );
        assert_eq!(
            ctx.check_framebuffer_status(gl::FRAMEBUFFER),
            gl::FRAMEBUFFER_COMPLETE
        );
        ctx.state.clear_color = [1.0, 0.5, 0.0, 1.0];
        ctx.clear(gl::COLOR_BUFFER_BIT);

        // Bind back to default canvas and draw a fullscreen quad sampling the FBO with tint (1, 1, 1, 1).
        ctx.bind_framebuffer(gl::FRAMEBUFFER, 0);
        ctx.state.clear_color = [0.0, 0.0, 0.0, 1.0];
        ctx.clear(gl::COLOR_BUFFER_BIT);
        ctx.use_program(prog);

        let verts: [f32; 16] = [
            -1.0, -1.0, 0.0, 0.0, 1.0, -1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, -1.0, 1.0, 0.0, 1.0,
        ];
        let indices: [u16; 6] = [0, 1, 2, 0, 2, 3];
        let vbo = ctx.create_buffer();
        ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
        ctx.buffer_data(
            gl::ARRAY_BUFFER,
            bytemuck::cast_slice(&verts),
            gl::STATIC_DRAW,
        );
        let ebo = ctx.create_buffer();
        ctx.bind_buffer(gl::ELEMENT_ARRAY_BUFFER, ebo);
        ctx.buffer_data(
            gl::ELEMENT_ARRAY_BUFFER,
            bytemuck::cast_slice(&indices),
            gl::STATIC_DRAW,
        );

        let pos_loc = ctx.get_attrib_location(prog, "aPos") as u32;
        let uv_loc = ctx.get_attrib_location(prog, "aUv") as u32;
        ctx.enable_vertex_attrib_array(pos_loc, true);
        ctx.vertex_attrib_pointer(pos_loc, 2, gl::FLOAT, false, 16, 0, false);
        ctx.enable_vertex_attrib_array(uv_loc, true);
        ctx.vertex_attrib_pointer(uv_loc, 2, gl::FLOAT, false, 16, 8, false);

        let u_tex = ctx.get_uniform_index(prog, "uTex").expect("uTex");
        let u_tint = ctx.get_uniform_index(prog, "uTint").expect("uTint");
        ctx.set_uniform_ints(prog, u_tex, 1, &[0]);
        ctx.set_uniform_floats(prog, u_tint, 4, &[1.0, 0.5, 0.0, 1.0]);

        ctx.draw_elements_instanced(gl::TRIANGLES, 6, gl::UNSIGNED_SHORT, 0, 1);

        let px = ctx.read_pixels(8, 8, 1, 1);
        assert_eq!(px[0], 255);
        assert!((63..=64).contains(&px[1]), "px={px:?}");
        assert_eq!(px[2], 0);
        assert_eq!(px[3], 255);
    }

    #[test]
    fn batches_clear_and_draws_with_dynamic_uniforms_and_cached_bind_group() {
        let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("gl2");
        let prog = link_test_program(
            &mut ctx,
            r#"#version 300 es
            layout(location = 0) in vec2 aPos;
            uniform vec2 uOffset;
            void main() { gl_Position = vec4(aPos + uOffset, 0.0, 1.0); }"#,
            r#"#version 300 es
            precision highp float;
            uniform vec4 uCol;
            out vec4 outColor;
            void main() { outColor = uCol; }"#,
        );
        ctx.use_program(prog);
        let verts: [f32; 12] = [
            -0.5, -1.0, 0.5, -1.0, 0.5, 1.0, -0.5, -1.0, 0.5, 1.0, -0.5, 1.0,
        ];
        let vbo = ctx.create_buffer();
        ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
        ctx.buffer_data(
            gl::ARRAY_BUFFER,
            bytemuck::cast_slice(&verts),
            gl::STATIC_DRAW,
        );
        ctx.enable_vertex_attrib_array(0, true);
        ctx.vertex_attrib_pointer(0, 2, gl::FLOAT, false, 0, 0, false);

        let u_off = ctx.get_uniform_index(prog, "uOffset").expect("uOffset");
        let u_col = ctx.get_uniform_index(prog, "uCol").expect("uCol");

        ctx.state.clear_color = [0.0, 0.0, 0.0, 1.0];
        ctx.clear(gl::COLOR_BUFFER_BIT);

        // Draw left half red and right half green into the same batched render pass.
        ctx.set_uniform_floats(prog, u_off, 2, &[-0.5, 0.0]);
        ctx.set_uniform_floats(prog, u_col, 4, &[1.0, 0.0, 0.0, 1.0]);
        ctx.draw_arrays_instanced(gl::TRIANGLES, 0, 6, 1);

        ctx.set_uniform_floats(prog, u_off, 2, &[0.5, 0.0]);
        ctx.set_uniform_floats(prog, u_col, 4, &[0.0, 1.0, 0.0, 1.0]);
        ctx.draw_arrays_instanced(gl::TRIANGLES, 0, 6, 1);

        // Verify clear + both draws remain coalesced in one pending pass with one cached BG0.
        let pending = ctx.pending.as_ref().expect("batched pending pass");
        assert!(pending.clear_color.is_some());
        assert_eq!(pending.draws.len(), 2);
        assert_eq!(ctx.bg0_cache.len(), 1);
        assert!(!ctx.buffers[&vbo].gpu_dirty);

        // Coalesced single-submit readback must produce red on the left and green on the right.
        let (w, h, pixels) = ctx.readback(false).expect("readback").expect("dirty frame");
        assert_eq!((w, h), (16, 16));
        assert!(ctx.pending.is_none());
        let left = (8 * 16 + 4) * 4;
        let right = (8 * 16 + 12) * 4;
        assert_eq!(&pixels[left..left + 4], &[255, 0, 0, 255]);
        assert_eq!(&pixels[right..right + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn lazy_webgl_queries_do_not_initialize_gpu_until_rendering() {
        let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("gl2");
        assert!(!ctx.is_gpu_initialized());
        assert!(!ctx.renderer_name().is_empty());
        assert!(!ctx.vendor_name().is_empty());
        assert!(!ctx.supported_extensions().is_empty());
        assert_eq!(ctx.drawing_buffer_size(), (16, 16));
        assert!(ctx.readback(false).expect("readback").is_none());
        let vbo = ctx.create_buffer();
        ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
        ctx.buffer_data(gl::ARRAY_BUFFER, &[1, 2, 3, 4], gl::STATIC_DRAW);
        ctx.buffer_sub_data(gl::ARRAY_BUFFER, 0, &[9, 8]);
        ctx.flush_pending();
        assert!(
            !ctx.is_gpu_initialized(),
            "fingerprint queries and CPU-only buffer staging must not wake wgpu"
        );
        // Triggering an actual clear lazily activates the backend and renders cleanly.
        ctx.state.clear_color = [0.0, 1.0, 0.0, 1.0];
        ctx.clear(gl::COLOR_BUFFER_BIT);
        assert!(ctx.is_gpu_initialized());
        let (_, _, pixels) = ctx.readback(false).expect("readback").expect("dirty");
        assert_eq!(&pixels[0..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn the_shared_device_reserves_a_bounded_view_heap() {
        let gpu = shared_webgl_device().expect("device");
        let views = gpu.device.limits().max_non_sampler_bindings;
        assert!(
            views <= WEBGL_VIEW_DESCRIPTORS,
            "{views} view descriptors reserved up front"
        );
    }

    #[test]
    fn compile_and_link_program_defer_gpu_until_draw() {
        let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("gl2");
        let vs_src = r#"#version 300 es
            layout(location = 0) in vec2 aPos;
            void main() { gl_Position = vec4(aPos, 0.0, 1.0); }"#;
        let fs_src = r#"#version 300 es
            precision highp float;
            uniform vec4 uColor;
            out vec4 outColor;
            void main() { outColor = uColor; }"#;

        let vs = ctx.create_shader(gl::VERTEX_SHADER);
        ctx.shader_source(vs, vs_src.into());
        ctx.compile_shader(vs);
        assert!(ctx.shaders[&vs].compiled);

        let fs = ctx.create_shader(gl::FRAGMENT_SHADER);
        ctx.shader_source(fs, fs_src.into());
        ctx.compile_shader(fs);
        assert!(ctx.shaders[&fs].compiled);

        let prog = ctx.create_program();
        ctx.attach_shader(prog, vs);
        ctx.attach_shader(prog, fs);
        ctx.link_program(prog);
        assert!(ctx.programs[&prog].linked);
        assert!(
            !ctx.is_gpu_initialized(),
            "link_program must stay CPU-only so driver init overlaps in the background"
        );
        assert!(ctx.programs[&prog].vs_module.is_none());
        assert!(ctx.programs[&prog].vertex_wgsl.is_some());

        // Reflection queries, uniform writes, and VBO staging all stay CPU-only.
        assert_eq!(ctx.get_attrib_location(prog, "aPos"), 0);
        let u_color = ctx.get_uniform_index(prog, "uColor").expect("uColor");
        ctx.use_program(prog);
        ctx.set_uniform_floats(prog, u_color, 4, &[0.0, 0.0, 1.0, 1.0]);

        let verts: [f32; 12] = [
            -1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 1.0, 1.0, -1.0, 1.0,
        ];
        let vbo = ctx.create_buffer();
        ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
        ctx.buffer_data(
            gl::ARRAY_BUFFER,
            bytemuck::cast_slice(&verts),
            gl::STATIC_DRAW,
        );
        ctx.enable_vertex_attrib_array(0, true);
        ctx.vertex_attrib_pointer(0, 2, gl::FLOAT, false, 0, 0, false);
        assert!(!ctx.is_gpu_initialized());

        // First draw lazily materializes the shader modules and renders blue.
        ctx.draw_arrays_instanced(gl::TRIANGLES, 0, 6, 1);
        assert!(ctx.is_gpu_initialized());
        assert!(ctx.programs[&prog].vs_module.is_some());
        assert!(ctx.programs[&prog].vertex_wgsl.is_none());
        let (_, _, px) = ctx.readback(false).expect("readback").expect("dirty");
        assert_eq!(&px[0..4], &[0, 0, 255, 255]);

        // Relinking the program invalidates cached modules and re-materializes on next draw.
        ctx.shader_source(
            fs,
            r#"#version 300 es
            precision highp float;
            out vec4 outColor;
            void main() { outColor = vec4(1.0, 0.0, 0.0, 1.0); }"#
                .into(),
        );
        ctx.compile_shader(fs);
        ctx.link_program(prog);
        assert!(ctx.programs[&prog].linked);
        assert!(ctx.programs[&prog].vs_module.is_none());
        ctx.draw_arrays_instanced(gl::TRIANGLES, 0, 6, 1);
        assert!(ctx.programs[&prog].vs_module.is_some());
        let (_, _, px2) = ctx.readback(false).expect("readback").expect("dirty");
        assert_eq!(&px2[0..4], &[255, 0, 0, 255]);
    }
}
