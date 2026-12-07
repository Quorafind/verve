//! Typed, JS-independent WebGPU descriptor types consumed by [`super::WebGpuEngine`].

use super::{
    BindGroupLayoutId, BufferId, PipelineLayoutId, SamplerId, ShaderModuleId, TextureId,
    TextureViewId,
};

#[derive(Clone, Debug)]
pub struct DeviceRequestDesc {
    pub label: String,
    pub required_features: wgpu::Features,
    pub required_limits: Option<wgpu::Limits>,
}

#[derive(Clone, Debug)]
pub struct BufferDesc {
    pub label: String,
    pub size: u64,
    pub usage: wgpu::BufferUsages,
    pub mapped_at_creation: bool,
}

#[derive(Clone, Debug)]
pub struct TextureDesc {
    pub label: String,
    pub size: wgpu::Extent3d,
    pub mip_level_count: u32,
    pub sample_count: u32,
    pub dimension: wgpu::TextureDimension,
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
    pub view_formats: Vec<wgpu::TextureFormat>,
}

#[derive(Clone, Debug, Default)]
pub struct TextureViewDesc {
    pub label: String,
    pub format: Option<wgpu::TextureFormat>,
    pub dimension: Option<wgpu::TextureViewDimension>,
    pub aspect: wgpu::TextureAspect,
    pub base_mip_level: u32,
    pub mip_level_count: Option<u32>,
    pub base_array_layer: u32,
    pub array_layer_count: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct SamplerDesc {
    pub label: String,
    pub address_mode_u: wgpu::AddressMode,
    pub address_mode_v: wgpu::AddressMode,
    pub address_mode_w: wgpu::AddressMode,
    pub mag_filter: wgpu::FilterMode,
    pub min_filter: wgpu::FilterMode,
    pub mipmap_filter: wgpu::MipmapFilterMode,
    pub lod_min_clamp: f32,
    pub lod_max_clamp: f32,
    pub compare: Option<wgpu::CompareFunction>,
    pub max_anisotropy: u16,
}

#[derive(Clone, Debug)]
pub struct BindGroupLayoutDesc {
    pub label: String,
    pub entries: Vec<wgpu::BindGroupLayoutEntry>,
}

#[derive(Clone, Debug)]
pub enum BindGroupResourceDesc {
    Buffer {
        buffer: BufferId,
        offset: u64,
        size: Option<u64>,
    },
    Sampler(SamplerId),
    TextureView(TextureViewId),
}

#[derive(Clone, Debug)]
pub struct BindGroupEntryDesc {
    pub binding: u32,
    pub resource: BindGroupResourceDesc,
}

#[derive(Clone, Debug)]
pub struct BindGroupDesc {
    pub label: String,
    pub layout: BindGroupLayoutId,
    pub entries: Vec<BindGroupEntryDesc>,
}

#[derive(Clone, Debug)]
pub struct PipelineLayoutDesc {
    pub label: String,
    pub bind_group_layouts: Vec<BindGroupLayoutId>,
}

#[derive(Clone, Debug)]
pub struct VertexBufferLayoutDesc {
    pub array_stride: u64,
    pub step_mode: wgpu::VertexStepMode,
    pub attributes: Vec<wgpu::VertexAttribute>,
}

#[derive(Clone, Debug)]
pub struct FragmentStateDesc {
    pub module: ShaderModuleId,
    pub entry_point: Option<String>,
    pub constants: Vec<(String, f64)>,
    pub targets: Vec<Option<wgpu::ColorTargetState>>,
}

#[derive(Clone, Debug)]
pub struct RenderPipelineDesc {
    pub label: String,
    pub layout: Option<PipelineLayoutId>,
    pub vertex_module: ShaderModuleId,
    pub vertex_entry_point: Option<String>,
    pub vertex_constants: Vec<(String, f64)>,
    pub vertex_buffers: Vec<VertexBufferLayoutDesc>,
    pub primitive: wgpu::PrimitiveState,
    pub depth_stencil: Option<wgpu::DepthStencilState>,
    pub multisample: wgpu::MultisampleState,
    pub fragment: Option<FragmentStateDesc>,
}

#[derive(Clone, Debug)]
pub struct ComputePipelineDesc {
    pub label: String,
    pub layout: Option<PipelineLayoutId>,
    pub module: ShaderModuleId,
    pub entry_point: Option<String>,
    pub constants: Vec<(String, f64)>,
}

#[derive(Clone, Debug)]
pub struct ColorAttachmentDesc {
    pub view: TextureViewId,
    pub depth_slice: Option<u32>,
    pub resolve_target: Option<TextureViewId>,
    pub load_op: wgpu::LoadOp<wgpu::Color>,
    pub store_op: wgpu::StoreOp,
}

#[derive(Clone, Debug)]
pub struct DepthStencilAttachmentDesc {
    pub view: TextureViewId,
    pub depth_ops: Option<wgpu::Operations<f32>>,
    pub stencil_ops: Option<wgpu::Operations<u32>>,
}

#[derive(Clone, Debug)]
pub struct RenderPassDesc {
    pub label: String,
    pub color_attachments: Vec<Option<ColorAttachmentDesc>>,
    pub depth_stencil_attachment: Option<DepthStencilAttachmentDesc>,
}

#[derive(Clone, Debug)]
pub struct TexelCopyBufferDesc {
    pub buffer: BufferId,
    pub offset: u64,
    pub bytes_per_row: Option<u32>,
    pub rows_per_image: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct TexelCopyTextureDesc {
    pub texture: TextureId,
    pub mip_level: u32,
    pub origin: wgpu::Origin3d,
    pub aspect: wgpu::TextureAspect,
}
