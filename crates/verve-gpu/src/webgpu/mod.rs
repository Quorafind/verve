//! WebGPU backend engine over `wgpu 29.0.4`.
//!
//! All state lives in handle-indexed tables inside [`WebGpuEngine`], keeping the graphics engine
//! completely decoupled from JavaScript bindings so it can be unit-tested directly in Rust.

pub mod descriptors;
mod engine;
pub mod parse;
mod pass;

use std::collections::HashMap;

use crate::surface::{OffscreenSurface, SurfaceAlpha};
use crate::{GpuErrorEvent, UncapturedErrors};

pub type AdapterId = u32;
pub type DeviceId = u32;
pub type BufferId = u32;
pub type TextureId = u32;
pub type TextureViewId = u32;
pub type SamplerId = u32;
pub type BindGroupLayoutId = u32;
pub type BindGroupId = u32;
pub type PipelineLayoutId = u32;
pub type ShaderModuleId = u32;
pub type RenderPipelineId = u32;
pub type ComputePipelineId = u32;
pub type CommandEncoderId = u32;
pub type RenderPassId = u32;
pub type ComputePassId = u32;
pub type CommandBufferId = u32;
pub type QuerySetId = u32;
pub type CanvasContextId = u32;

/// Access mode of an actively mapped `GPUBuffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferMapAccess {
    Read,
    Write,
}

/// Active mapping state of a `GPUBuffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferMapState {
    Unmapped,
    Mapped {
        access: BufferMapAccess,
        offset: u64,
        size: u64,
    },
}

/// Stored `GPUAdapter` record.
pub struct AdapterRecord {
    pub adapter: wgpu::Adapter,
    pub info: wgpu::AdapterInfo,
    pub features: wgpu::Features,
    pub limits: wgpu::Limits,
    pub is_fallback: bool,
}

/// Stored `GPUDevice` + `GPUQueue` record.
pub struct DeviceRecord {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub features: wgpu::Features,
    pub limits: wgpu::Limits,
    pub adapter_info: wgpu::AdapterInfo,
    pub uncaptured: UncapturedErrors,
    pub error_scopes: Vec<wgpu::ErrorScopeGuard>,
    pub label: String,
    pub destroyed: bool,
}

/// Stored `GPUBuffer` record.
pub struct BufferRecord {
    pub device: DeviceId,
    pub buffer: wgpu::Buffer,
    pub size: u64,
    pub usage: wgpu::BufferUsages,
    pub label: String,
    pub map_state: BufferMapState,
}

/// Stored `GPUTexture` record.
pub struct TextureRecord {
    pub device: DeviceId,
    pub texture: wgpu::Texture,
    pub size: wgpu::Extent3d,
    pub mip_level_count: u32,
    pub sample_count: u32,
    pub dimension: wgpu::TextureDimension,
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
    pub label: String,
    /// When this texture was handed out by `GPUCanvasContext::getCurrentTexture()`, names its owner.
    pub canvas: Option<CanvasContextId>,
}

/// Stored `GPUTextureView` record.
pub struct TextureViewRecord {
    pub device: DeviceId,
    pub view: wgpu::TextureView,
    pub label: String,
    pub canvas: Option<CanvasContextId>,
}

/// Stored `GPUSampler` record.
pub struct SamplerRecord {
    pub device: DeviceId,
    pub sampler: wgpu::Sampler,
    pub label: String,
}

/// Stored `GPUBindGroupLayout` record.
pub struct BindGroupLayoutRecord {
    pub device: DeviceId,
    pub layout: wgpu::BindGroupLayout,
    pub label: String,
}

/// Stored `GPUBindGroup` record.
pub struct BindGroupRecord {
    pub device: DeviceId,
    pub group: wgpu::BindGroup,
    pub label: String,
}

/// Stored `GPUPipelineLayout` record.
pub struct PipelineLayoutRecord {
    pub device: DeviceId,
    pub layout: wgpu::PipelineLayout,
    pub label: String,
}

/// Stored `GPUShaderModule` record.
pub struct ShaderModuleRecord {
    pub device: DeviceId,
    pub module: wgpu::ShaderModule,
    pub label: String,
}

/// Stored `GPURenderPipeline` record.
pub struct RenderPipelineRecord {
    pub device: DeviceId,
    pub pipeline: wgpu::RenderPipeline,
    pub label: String,
}

/// Stored `GPUComputePipeline` record.
pub struct ComputePipelineRecord {
    pub device: DeviceId,
    pub pipeline: wgpu::ComputePipeline,
    pub label: String,
}

/// Stored `GPUCommandEncoder` record.
pub struct CommandEncoderRecord {
    pub device: DeviceId,
    pub encoder: Option<wgpu::CommandEncoder>,
    pub label: String,
    /// Canvases touched by passes or copy commands recorded into this encoder.
    pub touched_canvases: Vec<CanvasContextId>,
}

/// Stored `GPURenderPassEncoder` record.
pub struct RenderPassRecord {
    pub device: DeviceId,
    pub encoder: CommandEncoderId,
    pub pass: Option<wgpu::RenderPass<'static>>,
    pub label: String,
}

/// Stored `GPUComputePassEncoder` record.
pub struct ComputePassRecord {
    pub device: DeviceId,
    pub encoder: CommandEncoderId,
    pub pass: Option<wgpu::ComputePass<'static>>,
    pub label: String,
}

/// Stored `GPUCommandBuffer` record.
pub struct CommandBufferRecord {
    pub device: DeviceId,
    pub buffer: Option<wgpu::CommandBuffer>,
    pub label: String,
    pub touched_canvases: Vec<CanvasContextId>,
}

/// Stored `GPUQuerySet` record.
pub struct QuerySetRecord {
    pub device: DeviceId,
    pub query_set: wgpu::QuerySet,
    pub query_type: wgpu::QueryType,
    pub count: u32,
    pub label: String,
}

/// Configuration snapshot returned by `GPUCanvasContext::getConfiguration()`.
#[derive(Clone, Debug)]
pub struct CanvasConfig {
    pub device: DeviceId,
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
    pub alpha_mode: SurfaceAlpha,
}

/// Stored `GPUCanvasContext` record backed by an [`OffscreenSurface`].
pub struct CanvasContextRecord {
    pub surface: OffscreenSurface,
    pub config: Option<CanvasConfig>,
    pub current_texture: Option<TextureId>,
}

/// Diagnostic message from `GPUShaderModule::getCompilationInfo()`.
#[derive(Clone, Debug)]
pub struct ShaderMessage {
    pub message: String,
    pub kind: &'static str,
    pub line_num: u32,
    pub line_pos: u32,
    pub offset: u32,
    pub length: u32,
}

/// Result of popping an error scope or draining uncaptured errors.
pub type CapturedError = Option<GpuErrorEvent>;

/// Per-document WebGPU object registry and execution engine.
#[derive(Default)]
pub struct WebGpuEngine {
    next_id: u32,
    pub adapters: HashMap<AdapterId, AdapterRecord>,
    pub devices: HashMap<DeviceId, DeviceRecord>,
    pub buffers: HashMap<BufferId, BufferRecord>,
    pub textures: HashMap<TextureId, TextureRecord>,
    pub texture_views: HashMap<TextureViewId, TextureViewRecord>,
    pub samplers: HashMap<SamplerId, SamplerRecord>,
    pub bind_group_layouts: HashMap<BindGroupLayoutId, BindGroupLayoutRecord>,
    pub bind_groups: HashMap<BindGroupId, BindGroupRecord>,
    pub pipeline_layouts: HashMap<PipelineLayoutId, PipelineLayoutRecord>,
    pub shader_modules: HashMap<ShaderModuleId, ShaderModuleRecord>,
    pub render_pipelines: HashMap<RenderPipelineId, RenderPipelineRecord>,
    pub compute_pipelines: HashMap<ComputePipelineId, ComputePipelineRecord>,
    pub command_encoders: HashMap<CommandEncoderId, CommandEncoderRecord>,
    pub render_passes: HashMap<RenderPassId, RenderPassRecord>,
    pub compute_passes: HashMap<ComputePassId, ComputePassRecord>,
    pub command_buffers: HashMap<CommandBufferId, CommandBufferRecord>,
    pub query_sets: HashMap<QuerySetId, QuerySetRecord>,
    pub canvases: HashMap<CanvasContextId, CanvasContextRecord>,
}

impl WebGpuEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }
}
