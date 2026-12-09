//! WebGL 1/2 state machine structures, object records, and pipeline cache keys.

use std::collections::HashMap;
use std::sync::Arc;

use crate::glsl::{ProgramReflection, ShaderStage, TranslationUnit};

use super::constants as gl;

pub const MAX_VERTEX_ATTRIBS: usize = 16;
pub const MAX_TEXTURE_UNITS: usize = 32;
pub const MAX_UBO_BINDINGS: usize = 16;
pub const MAX_COLOR_ATTACHMENTS: usize = 8;

/// Context creation options (`canvas.getContext('webgl2', attrs)`).
#[derive(Clone, Copy, Debug)]
pub struct WebGlAttributes {
    pub alpha: bool,
    pub depth: bool,
    pub stencil: bool,
    pub antialias: bool,
    pub premultiplied_alpha: bool,
    pub preserve_drawing_buffer: bool,
}

impl Default for WebGlAttributes {
    fn default() -> Self {
        Self {
            alpha: true,
            depth: true,
            stencil: false,
            antialias: true,
            premultiplied_alpha: true,
            preserve_drawing_buffer: false,
        }
    }
}

/// One WebGL buffer object backed by a `wgpu::Buffer` and CPU mirror for unaligned/index ops.
pub struct GlBuffer {
    pub usage: u32,
    pub cpu_data: Vec<u8>,
    pub gpu_buffer: Option<wgpu::Buffer>,
    pub gpu_capacity: u64,
    pub gpu_dirty: bool,
    /// Bumped whenever `gpu_buffer` is reallocated so cached bind groups invalidate cleanly.
    pub generation: u64,
}

impl Default for GlBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl GlBuffer {
    pub fn new() -> Self {
        Self {
            usage: gl::STATIC_DRAW,
            cpu_data: Vec::new(),
            gpu_buffer: None,
            gpu_capacity: 0,
            gpu_dirty: false,
            generation: 1,
        }
    }

    /// Ensures `gpu_buffer` exists and reflects the latest `cpu_data`; O(1) no-op when clean.
    pub fn sync_gpu(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        if !self.gpu_dirty && self.gpu_buffer.is_some() {
            return;
        }
        let needed = (self.cpu_data.len() as u64).max(16);
        let aligned = needed.div_ceil(16) * 16;
        if self.gpu_buffer.is_none() || self.gpu_capacity < aligned {
            let buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("webgl-buffer"),
                size: aligned,
                usage: wgpu::BufferUsages::VERTEX
                    | wgpu::BufferUsages::INDEX
                    | wgpu::BufferUsages::UNIFORM
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            self.gpu_buffer = Some(buf);
            self.gpu_capacity = aligned;
            self.generation = self.generation.wrapping_add(1).max(1);
        }
        if let Some(buf) = &self.gpu_buffer
            && !self.cpu_data.is_empty()
        {
            let padded_len = self.cpu_data.len().div_ceil(4) * 4;
            if padded_len == self.cpu_data.len() {
                queue.write_buffer(buf, 0, &self.cpu_data);
            } else {
                let mut tmp = vec![0u8; padded_len];
                tmp[..self.cpu_data.len()].copy_from_slice(&self.cpu_data);
                queue.write_buffer(buf, 0, &tmp);
            }
        }
        self.gpu_dirty = false;
    }

    /// Uploads only the modified sub-range `[offset..offset + len]` when a GPU buffer is already
    /// clean and sized; falls back to full sync otherwise.
    pub fn sync_sub_range(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        offset: usize,
        len: usize,
    ) {
        if len == 0 {
            return;
        }
        if self.gpu_dirty || self.gpu_buffer.is_none() {
            self.gpu_dirty = true;
            self.sync_gpu(device, queue);
            return;
        }
        if let Some(buf) = &self.gpu_buffer {
            let start = offset & !3;
            let end_raw = (offset + len).min(self.cpu_data.len());
            let end_aligned = end_raw.div_ceil(4) * 4;
            if end_aligned <= self.cpu_data.len() {
                queue.write_buffer(buf, start as u64, &self.cpu_data[start..end_aligned]);
            } else {
                let mut tmp = vec![0u8; end_aligned - start];
                tmp[..end_raw - start].copy_from_slice(&self.cpu_data[start..end_raw]);
                queue.write_buffer(buf, start as u64, &tmp);
            }
        }
    }
}

/// Sampler parameters stored on a `GlTexture` or WebGL2 `GlSampler`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SamplerParams {
    pub min_filter: u32,
    pub mag_filter: u32,
    pub wrap_s: u32,
    pub wrap_t: u32,
    pub wrap_r: u32,
    pub compare_mode: u32,
    pub compare_func: u32,
    pub max_anisotropy: u16,
}

impl Default for SamplerParams {
    fn default() -> Self {
        Self {
            min_filter: gl::NEAREST_MIPMAP_LINEAR,
            mag_filter: gl::LINEAR,
            wrap_s: gl::REPEAT,
            wrap_t: gl::REPEAT,
            wrap_r: gl::REPEAT,
            compare_mode: gl::NONE,
            compare_func: gl::LEQUAL,
            max_anisotropy: 1,
        }
    }
}

impl SamplerParams {
    pub fn build_wgpu(&self, device: &wgpu::Device, has_mips: bool) -> wgpu::Sampler {
        let min_filter = match self.min_filter {
            gl::LINEAR | gl::LINEAR_MIPMAP_NEAREST | gl::LINEAR_MIPMAP_LINEAR => {
                wgpu::FilterMode::Linear
            }
            _ => wgpu::FilterMode::Nearest,
        };
        let mag_filter = match self.mag_filter {
            gl::LINEAR => wgpu::FilterMode::Linear,
            _ => wgpu::FilterMode::Nearest,
        };
        let mipmap_filter = match self.min_filter {
            gl::NEAREST_MIPMAP_LINEAR | gl::LINEAR_MIPMAP_LINEAR if has_mips => {
                wgpu::MipmapFilterMode::Linear
            }
            _ => wgpu::MipmapFilterMode::Nearest,
        };
        let compare = if self.compare_mode == gl::COMPARE_REF_TO_TEXTURE {
            Some(gl_compare(self.compare_func))
        } else {
            None
        };
        device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("webgl-sampler"),
            address_mode_u: gl_address_mode(self.wrap_s),
            address_mode_v: gl_address_mode(self.wrap_t),
            address_mode_w: gl_address_mode(self.wrap_r),
            mag_filter,
            min_filter,
            mipmap_filter,
            lod_min_clamp: 0.0,
            lod_max_clamp: if has_mips { 32.0 } else { 0.0 },
            compare,
            anisotropy_clamp: self.max_anisotropy.max(1),
            border_color: None,
        })
    }
}

/// One WebGL texture object.
pub struct GlTexture {
    pub target: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mip_levels: u32,
    pub format: wgpu::TextureFormat,
    pub texture: Option<wgpu::Texture>,
    pub view: Option<wgpu::TextureView>,
    pub params: SamplerParams,
    pub sampler: Option<wgpu::Sampler>,
    /// Bumped when texture view or sampler parameters change to invalidate cached bind groups.
    pub generation: u64,
    /// CPU copy of level-0 RGBA8 pixels when mipmaps may be generated on CPU.
    pub level0_rgba8: Option<Vec<u8>>,
}

impl Default for GlTexture {
    fn default() -> Self {
        Self::new()
    }
}

impl GlTexture {
    pub fn new() -> Self {
        Self {
            target: 0,
            width: 0,
            height: 0,
            depth: 1,
            mip_levels: 1,
            format: wgpu::TextureFormat::Rgba8Unorm,
            texture: None,
            view: None,
            params: SamplerParams::default(),
            sampler: None,
            generation: 1,
            level0_rgba8: None,
        }
    }

    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    pub fn ensure_sampler(&mut self, device: &wgpu::Device) -> &wgpu::Sampler {
        if self.sampler.is_none() {
            let has_mips = self.mip_levels > 1;
            self.sampler = Some(self.params.build_wgpu(device, has_mips));
        }
        self.sampler.as_ref().expect("sampler created")
    }
}

/// WebGL2 Sampler object.
pub struct GlSampler {
    pub params: SamplerParams,
    pub sampler: Option<wgpu::Sampler>,
    pub generation: u64,
}

impl Default for GlSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl GlSampler {
    pub fn new() -> Self {
        Self {
            params: SamplerParams::default(),
            sampler: None,
            generation: 1,
        }
    }

    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
    }
}

/// Compiled WebGL shader object.
pub struct GlShader {
    pub stage: ShaderStage,
    pub gl_type: u32,
    pub source: String,
    pub ast: Option<TranslationUnit>,
    pub compiled: bool,
    pub log: String,
    pub deleted: bool,
}

/// Linked WebGL shader program backed by translated WGSL modules and reflection metadata.
pub struct GlProgram {
    pub vs_id: Option<u32>,
    pub fs_id: Option<u32>,
    pub bound_attribs: HashMap<String, u32>,
    pub linked: bool,
    pub log: String,
    pub generation: u64,
    pub reflection: Option<Arc<ProgramReflection>>,
    pub default_uniform_binding_size: u64,
    pub vertex_wgsl: Option<String>,
    pub fragment_wgsl: Option<String>,
    pub vs_module: Option<Arc<wgpu::ShaderModule>>,
    pub fs_module: Option<Arc<wgpu::ShaderModule>>,
    pub bgl0: Option<wgpu::BindGroupLayout>,
    pub bgl1: Option<wgpu::BindGroupLayout>,
    pub pipeline_layout: Option<wgpu::PipelineLayout>,
    pub uniform_bytes: Vec<u8>,
    pub sampler_units: Vec<u32>,
    pub ubo_bindings: Vec<u32>,
    pub deleted: bool,
}

impl Default for GlProgram {
    fn default() -> Self {
        Self::new()
    }
}

impl GlProgram {
    pub fn new() -> Self {
        Self {
            vs_id: None,
            fs_id: None,
            bound_attribs: HashMap::new(),
            linked: false,
            log: String::new(),
            generation: 0,
            reflection: None,
            default_uniform_binding_size: 16,
            vertex_wgsl: None,
            fragment_wgsl: None,
            vs_module: None,
            fs_module: None,
            bgl0: None,
            bgl1: None,
            pipeline_layout: None,
            uniform_bytes: Vec::new(),
            sampler_units: Vec::new(),
            ubo_bindings: Vec::new(),
            deleted: false,
        }
    }
}

/// Per-attribute pointer configuration inside a VAO.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexAttribState {
    pub enabled: bool,
    pub buffer: u32,
    pub size: u32,
    pub gl_type: u32,
    pub normalized: bool,
    pub integer: bool,
    pub stride: u32,
    pub offset: u64,
    pub divisor: u32,
}

impl Default for VertexAttribState {
    fn default() -> Self {
        Self {
            enabled: false,
            buffer: 0,
            size: 4,
            gl_type: gl::FLOAT,
            normalized: false,
            integer: false,
            stride: 0,
            offset: 0,
            divisor: 0,
        }
    }
}

/// Vertex Array Object (default VAO 0 or user-created VAO).
#[derive(Clone, Debug)]
pub struct GlVao {
    pub element_buffer: u32,
    pub attribs: [VertexAttribState; MAX_VERTEX_ATTRIBS],
}

impl Default for GlVao {
    fn default() -> Self {
        Self {
            element_buffer: 0,
            attribs: [VertexAttribState::default(); MAX_VERTEX_ATTRIBS],
        }
    }
}

/// Renderbuffer object backed by an offscreen `wgpu::Texture`.
pub struct GlRenderbuffer {
    pub format: wgpu::TextureFormat,
    pub internal_format: u32,
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    pub texture: Option<wgpu::Texture>,
    pub view: Option<wgpu::TextureView>,
}

impl Default for GlRenderbuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl GlRenderbuffer {
    pub fn new() -> Self {
        Self {
            format: wgpu::TextureFormat::Rgba8Unorm,
            internal_format: gl::RGBA4,
            width: 0,
            height: 0,
            samples: 1,
            texture: None,
            view: None,
        }
    }
}

/// Attachment target inside a WebGL framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FboAttachment {
    Texture { tex_id: u32, level: u32, layer: u32 },
    Renderbuffer(u32),
}

/// User-created WebGL framebuffer object.
pub struct GlFramebuffer {
    pub color: [Option<FboAttachment>; MAX_COLOR_ATTACHMENTS],
    pub depth: Option<FboAttachment>,
    pub stencil: Option<FboAttachment>,
    pub depth_stencil: Option<FboAttachment>,
    pub draw_buffers: Vec<u32>,
}

impl Default for GlFramebuffer {
    fn default() -> Self {
        Self {
            color: [None; MAX_COLOR_ATTACHMENTS],
            depth: None,
            stencil: None,
            depth_stencil: None,
            draw_buffers: vec![gl::COLOR_ATTACHMENT0],
        }
    }
}

/// Indexed uniform buffer binding (`bindBufferBase` / `bindBufferRange`).
#[derive(Clone, Copy, Debug, Default)]
pub struct UboBinding {
    pub buffer: u32,
    pub offset: u64,
    pub size: u64,
}

/// Full WebGL rendering state machine.
pub struct GlState {
    pub viewport: [i32; 4],
    pub scissor: [i32; 4],
    pub scissor_test: bool,
    pub clear_color: [f32; 4],
    pub clear_depth: f32,
    pub clear_stencil: i32,
    pub color_mask: [bool; 4],
    pub depth_mask: bool,
    pub depth_test: bool,
    pub depth_func: u32,
    pub depth_range: [f32; 2],
    pub stencil_test: bool,
    pub stencil_func_front: (u32, i32, u32),
    pub stencil_func_back: (u32, i32, u32),
    pub stencil_op_front: (u32, u32, u32),
    pub stencil_op_back: (u32, u32, u32),
    pub stencil_write_mask_front: u32,
    pub stencil_write_mask_back: u32,
    pub blend: bool,
    pub blend_color: [f32; 4],
    pub blend_eq_rgb: u32,
    pub blend_eq_alpha: u32,
    pub blend_src_rgb: u32,
    pub blend_dst_rgb: u32,
    pub blend_src_alpha: u32,
    pub blend_dst_alpha: u32,
    pub cull_face: bool,
    pub cull_face_mode: u32,
    pub front_face: u32,
    pub polygon_offset_fill: bool,
    pub polygon_offset_factor: f32,
    pub polygon_offset_units: f32,
    pub active_texture: usize,
    pub tex_2d: [u32; MAX_TEXTURE_UNITS],
    pub tex_cube: [u32; MAX_TEXTURE_UNITS],
    pub tex_3d: [u32; MAX_TEXTURE_UNITS],
    pub tex_2d_array: [u32; MAX_TEXTURE_UNITS],
    pub sampler_units: [u32; MAX_TEXTURE_UNITS],
    pub array_buffer: u32,
    pub uniform_buffer: u32,
    pub copy_read_buffer: u32,
    pub copy_write_buffer: u32,
    pub pixel_pack_buffer: u32,
    pub pixel_unpack_buffer: u32,
    pub ubo_bindings: [UboBinding; MAX_UBO_BINDINGS],
    pub current_program: u32,
    pub current_vao: u32,
    pub draw_fbo: u32,
    pub read_fbo: u32,
    pub bound_rbo: u32,
    pub unpack_flip_y: bool,
    pub unpack_premultiply_alpha: bool,
    pub unpack_alignment: u32,
    pub pack_alignment: u32,
    pub generic_attribs: [[f32; 4]; MAX_VERTEX_ATTRIBS],
}

impl GlState {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            viewport: [0, 0, width as i32, height as i32],
            scissor: [0, 0, width as i32, height as i32],
            scissor_test: false,
            clear_color: [0.0, 0.0, 0.0, 0.0],
            clear_depth: 1.0,
            clear_stencil: 0,
            color_mask: [true; 4],
            depth_mask: true,
            depth_test: false,
            depth_func: gl::LESS,
            depth_range: [0.0, 1.0],
            stencil_test: false,
            stencil_func_front: (gl::ALWAYS, 0, 0xFF),
            stencil_func_back: (gl::ALWAYS, 0, 0xFF),
            stencil_op_front: (gl::KEEP, gl::KEEP, gl::KEEP),
            stencil_op_back: (gl::KEEP, gl::KEEP, gl::KEEP),
            stencil_write_mask_front: 0xFF,
            stencil_write_mask_back: 0xFF,
            blend: false,
            blend_color: [0.0, 0.0, 0.0, 0.0],
            blend_eq_rgb: gl::FUNC_ADD,
            blend_eq_alpha: gl::FUNC_ADD,
            blend_src_rgb: gl::ONE,
            blend_dst_rgb: gl::ZERO,
            blend_src_alpha: gl::ONE,
            blend_dst_alpha: gl::ZERO,
            cull_face: false,
            cull_face_mode: gl::BACK,
            front_face: gl::CCW,
            polygon_offset_fill: false,
            polygon_offset_factor: 0.0,
            polygon_offset_units: 0.0,
            active_texture: 0,
            tex_2d: [0; MAX_TEXTURE_UNITS],
            tex_cube: [0; MAX_TEXTURE_UNITS],
            tex_3d: [0; MAX_TEXTURE_UNITS],
            tex_2d_array: [0; MAX_TEXTURE_UNITS],
            sampler_units: [0; MAX_TEXTURE_UNITS],
            array_buffer: 0,
            uniform_buffer: 0,
            copy_read_buffer: 0,
            copy_write_buffer: 0,
            pixel_pack_buffer: 0,
            pixel_unpack_buffer: 0,
            ubo_bindings: [UboBinding::default(); MAX_UBO_BINDINGS],
            current_program: 0,
            current_vao: 0,
            draw_fbo: 0,
            read_fbo: 0,
            bound_rbo: 0,
            unpack_flip_y: false,
            unpack_premultiply_alpha: false,
            unpack_alignment: 4,
            pack_alignment: 4,
            generic_attribs: [[0.0, 0.0, 0.0, 1.0]; MAX_VERTEX_ATTRIBS],
        }
    }
}

/// Compact vertex attribute signature for [`PipelineKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AttribSlotKey {
    pub location: u32,
    pub format: wgpu::VertexFormat,
    pub stride: u64,
    pub step_mode: wgpu::VertexStepMode,
}

/// Cache key uniquely identifying a compiled `wgpu::RenderPipeline`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PipelineKey {
    pub program_id: u32,
    pub program_gen: u64,
    pub topology: wgpu::PrimitiveTopology,
    pub strip_index_format: Option<wgpu::IndexFormat>,
    pub attribs: Vec<AttribSlotKey>,
    pub color_formats: Vec<Option<wgpu::TextureFormat>>,
    pub depth_format: Option<wgpu::TextureFormat>,
    pub blend: Option<(u32, u32, u32, u32, u32, u32)>,
    pub color_mask: u8,
    pub depth_test: bool,
    pub depth_mask: bool,
    pub depth_func: u32,
    pub stencil_test: bool,
    pub cull_mode: Option<wgpu::Face>,
    pub front_face: wgpu::FrontFace,
    pub flip_winding: bool,
}

pub fn gl_compare(func: u32) -> wgpu::CompareFunction {
    match func {
        gl::NEVER => wgpu::CompareFunction::Never,
        gl::LESS => wgpu::CompareFunction::Less,
        gl::EQUAL => wgpu::CompareFunction::Equal,
        gl::LEQUAL => wgpu::CompareFunction::LessEqual,
        gl::GREATER => wgpu::CompareFunction::Greater,
        gl::NOTEQUAL => wgpu::CompareFunction::NotEqual,
        gl::GEQUAL => wgpu::CompareFunction::GreaterEqual,
        _ => wgpu::CompareFunction::Always,
    }
}

pub fn gl_stencil_op(op: u32) -> wgpu::StencilOperation {
    match op {
        gl::ZERO => wgpu::StencilOperation::Zero,
        gl::REPLACE => wgpu::StencilOperation::Replace,
        gl::INCR => wgpu::StencilOperation::IncrementClamp,
        gl::DECR => wgpu::StencilOperation::DecrementClamp,
        gl::INVERT => wgpu::StencilOperation::Invert,
        gl::INCR_WRAP => wgpu::StencilOperation::IncrementWrap,
        gl::DECR_WRAP => wgpu::StencilOperation::DecrementWrap,
        _ => wgpu::StencilOperation::Keep,
    }
}

pub fn gl_blend_factor(factor: u32) -> wgpu::BlendFactor {
    match factor {
        gl::ZERO => wgpu::BlendFactor::Zero,
        gl::ONE => wgpu::BlendFactor::One,
        gl::SRC_COLOR => wgpu::BlendFactor::Src,
        gl::ONE_MINUS_SRC_COLOR => wgpu::BlendFactor::OneMinusSrc,
        gl::DST_COLOR => wgpu::BlendFactor::Dst,
        gl::ONE_MINUS_DST_COLOR => wgpu::BlendFactor::OneMinusDst,
        gl::SRC_ALPHA => wgpu::BlendFactor::SrcAlpha,
        gl::ONE_MINUS_SRC_ALPHA => wgpu::BlendFactor::OneMinusSrcAlpha,
        gl::DST_ALPHA => wgpu::BlendFactor::DstAlpha,
        gl::ONE_MINUS_DST_ALPHA => wgpu::BlendFactor::OneMinusDstAlpha,
        gl::CONSTANT_COLOR => wgpu::BlendFactor::Constant,
        gl::ONE_MINUS_CONSTANT_COLOR => wgpu::BlendFactor::OneMinusConstant,
        gl::CONSTANT_ALPHA => wgpu::BlendFactor::Constant,
        gl::ONE_MINUS_CONSTANT_ALPHA => wgpu::BlendFactor::OneMinusConstant,
        gl::SRC_ALPHA_SATURATE => wgpu::BlendFactor::SrcAlphaSaturated,
        _ => wgpu::BlendFactor::One,
    }
}

pub fn gl_blend_op(eq: u32) -> wgpu::BlendOperation {
    match eq {
        gl::FUNC_SUBTRACT => wgpu::BlendOperation::Subtract,
        gl::FUNC_REVERSE_SUBTRACT => wgpu::BlendOperation::ReverseSubtract,
        gl::MIN => wgpu::BlendOperation::Min,
        gl::MAX => wgpu::BlendOperation::Max,
        _ => wgpu::BlendOperation::Add,
    }
}

pub fn gl_address_mode(wrap: u32) -> wgpu::AddressMode {
    match wrap {
        gl::CLAMP_TO_EDGE => wgpu::AddressMode::ClampToEdge,
        gl::MIRRORED_REPEAT => wgpu::AddressMode::MirrorRepeat,
        _ => wgpu::AddressMode::Repeat,
    }
}

/// Converts a WebGL vertex attribute `(size, type, normalized, integer)` to a `wgpu::VertexFormat`.
pub fn gl_vertex_format(
    size: u32,
    gl_type: u32,
    normalized: bool,
    integer: bool,
) -> Option<(wgpu::VertexFormat, u32)> {
    use wgpu::VertexFormat as Vf;
    Some(match (gl_type, size, normalized, integer) {
        (gl::FLOAT, 1, _, _) => (Vf::Float32, 4),
        (gl::FLOAT, 2, _, _) => (Vf::Float32x2, 8),
        (gl::FLOAT, 3, _, _) => (Vf::Float32x3, 12),
        (gl::FLOAT, 4, _, _) => (Vf::Float32x4, 16),
        (gl::HALF_FLOAT | gl::HALF_FLOAT_OES, 2, _, _) => (Vf::Float16x2, 4),
        (gl::HALF_FLOAT | gl::HALF_FLOAT_OES, 4, _, _) => (Vf::Float16x4, 8),
        (gl::UNSIGNED_BYTE, 2, true, false) => (Vf::Unorm8x2, 2),
        (gl::UNSIGNED_BYTE, 4, true, false) => (Vf::Unorm8x4, 4),
        (gl::UNSIGNED_BYTE, 2, false, _) => (Vf::Uint8x2, 2),
        (gl::UNSIGNED_BYTE, 4, false, _) => (Vf::Uint8x4, 4),
        (gl::BYTE, 2, true, false) => (Vf::Snorm8x2, 2),
        (gl::BYTE, 4, true, false) => (Vf::Snorm8x4, 4),
        (gl::BYTE, 2, false, _) => (Vf::Sint8x2, 2),
        (gl::BYTE, 4, false, _) => (Vf::Sint8x4, 4),
        (gl::UNSIGNED_SHORT, 2, true, false) => (Vf::Unorm16x2, 4),
        (gl::UNSIGNED_SHORT, 4, true, false) => (Vf::Unorm16x4, 8),
        (gl::UNSIGNED_SHORT, 2, false, _) => (Vf::Uint16x2, 4),
        (gl::UNSIGNED_SHORT, 4, false, _) => (Vf::Uint16x4, 8),
        (gl::SHORT, 2, true, false) => (Vf::Snorm16x2, 4),
        (gl::SHORT, 4, true, false) => (Vf::Snorm16x4, 8),
        (gl::SHORT, 2, false, _) => (Vf::Sint16x2, 4),
        (gl::SHORT, 4, false, _) => (Vf::Sint16x4, 8),
        (gl::INT, 1, _, _) => (Vf::Sint32, 4),
        (gl::INT, 2, _, _) => (Vf::Sint32x2, 8),
        (gl::INT, 3, _, _) => (Vf::Sint32x3, 12),
        (gl::INT, 4, _, _) => (Vf::Sint32x4, 16),
        (gl::UNSIGNED_INT, 1, _, _) => (Vf::Uint32, 4),
        (gl::UNSIGNED_INT, 2, _, _) => (Vf::Uint32x2, 8),
        (gl::UNSIGNED_INT, 3, _, _) => (Vf::Uint32x3, 12),
        (gl::UNSIGNED_INT, 4, _, _) => (Vf::Uint32x4, 16),
        _ => return None,
    })
}
