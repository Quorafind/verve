//! Core WebGPU resource creation, buffer mapping, queue submission, and canvas surface management.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::mpsc;

use crate::surface::{OffscreenSurface, SurfaceAlpha};
use crate::{GpuError, GpuErrorEvent, drain_uncaptured, request_adapter, request_device};

use super::descriptors::*;
use super::*;

impl WebGpuEngine {
    /// Requests a physical adapter and registers it under a new [`AdapterId`].
    pub fn request_adapter(
        &mut self,
        power_preference: wgpu::PowerPreference,
        force_fallback: bool,
    ) -> Option<AdapterId> {
        let adapter = request_adapter(power_preference, force_fallback)?;
        let info = adapter.get_info();
        let is_fallback = info.device_type == wgpu::DeviceType::Cpu;
        let features = adapter.features();
        let limits = adapter.limits();
        let id = self.alloc_id();
        self.adapters.insert(
            id,
            AdapterRecord {
                adapter,
                info,
                features,
                limits,
                is_fallback,
            },
        );
        Some(id)
    }

    /// Requests a logical device + queue from `adapter_id`.
    pub fn request_device(
        &mut self,
        adapter_id: AdapterId,
        desc: &DeviceRequestDesc,
    ) -> Result<DeviceId, GpuError> {
        let adapter = self
            .adapters
            .get(&adapter_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUAdapter"))?;
        let wgpu_desc = wgpu::DeviceDescriptor {
            label: opt_label(&desc.label),
            required_features: desc.required_features,
            required_limits: desc.required_limits.clone().unwrap_or_default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        };
        let (device, queue, uncaptured) = request_device(&adapter.adapter, &wgpu_desc)?;
        let features = device.features();
        let limits = device.limits();
        let adapter_info = adapter.info.clone();
        let id = self.alloc_id();
        self.devices.insert(
            id,
            DeviceRecord {
                device,
                queue,
                features,
                limits,
                adapter_info,
                uncaptured,
                error_scopes: Vec::new(),
                label: desc.label.clone(),
                destroyed: false,
            },
        );
        Ok(id)
    }

    /// Destroys a device and marks it lost.
    pub fn destroy_device(&mut self, device_id: DeviceId) {
        if let Some(rec) = self.devices.get_mut(&device_id) {
            rec.destroyed = true;
            rec.error_scopes.clear();
            rec.device.destroy();
        }
    }

    /// Pushes a WebGPU error scope onto `device_id`.
    pub fn push_error_scope(&mut self, device_id: DeviceId, filter: wgpu::ErrorFilter) {
        if let Some(rec) = self.devices.get_mut(&device_id) {
            let guard = rec.device.push_error_scope(filter);
            rec.error_scopes.push(guard);
        }
    }

    /// Pops the most recent error scope on `device_id` and returns any captured error.
    pub fn pop_error_scope(&mut self, device_id: DeviceId) -> Result<CapturedError, GpuError> {
        let rec = self
            .devices
            .get_mut(&device_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUDevice"))?;
        let guard = rec
            .error_scopes
            .pop()
            .ok_or_else(|| GpuError::validation("No error scope on stack"))?;
        Ok(pollster::block_on(guard.pop()).map(GpuErrorEvent::from_wgpu))
    }

    /// Drains uncaptured errors on `device_id`.
    pub fn drain_device_errors(&self, device_id: DeviceId) -> Vec<GpuErrorEvent> {
        self.devices
            .get(&device_id)
            .map(|rec| drain_uncaptured(&rec.uncaptured))
            .unwrap_or_default()
    }

    /// Creates a `GPUBuffer`.
    pub fn create_buffer(
        &mut self,
        device_id: DeviceId,
        desc: &BufferDesc,
    ) -> Result<BufferId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: opt_label(&desc.label),
            size: desc.size,
            usage: desc.usage,
            mapped_at_creation: desc.mapped_at_creation,
        });
        let map_state = if desc.mapped_at_creation {
            BufferMapState::Mapped {
                access: BufferMapAccess::Write,
                offset: 0,
                size: desc.size,
            }
        } else {
            BufferMapState::Unmapped
        };
        let id = self.alloc_id();
        self.buffers.insert(
            id,
            BufferRecord {
                device: device_id,
                buffer,
                size: desc.size,
                usage: desc.usage,
                label: desc.label.clone(),
                map_state,
            },
        );
        Ok(id)
    }

    /// Maps `buffer_id` synchronously (waits on `device.poll`), updating its [`BufferMapState`].
    pub fn map_buffer(
        &mut self,
        buffer_id: BufferId,
        access: BufferMapAccess,
        offset: u64,
        size: Option<u64>,
    ) -> Result<(), GpuError> {
        let (device_id, buf_size) = {
            let rec = self.buffer_rec(buffer_id)?;
            if rec.map_state != BufferMapState::Unmapped {
                return Err(GpuError::validation("GPUBuffer is already mapped"));
            }
            (rec.device, rec.size)
        };
        let map_size = size.unwrap_or_else(|| buf_size.saturating_sub(offset));
        if offset + map_size > buf_size {
            return Err(GpuError::validation("mapAsync range exceeds buffer size"));
        }
        let mode = match access {
            BufferMapAccess::Read => wgpu::MapMode::Read,
            BufferMapAccess::Write => wgpu::MapMode::Write,
        };
        let (tx, rx) = mpsc::channel();
        {
            let rec = self.buffer_rec(buffer_id)?;
            rec.buffer
                .slice(offset..offset + map_size)
                .map_async(mode, move |res| {
                    let _ = tx.send(res);
                });
        }
        let device = &self.device_rec(device_id)?.device;
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv()
            .map_err(|_| GpuError::internal("mapAsync callback dropped"))?
            .map_err(|err| GpuError::validation(format!("mapAsync failed: {err}")))?;
        if let Some(rec) = self.buffers.get_mut(&buffer_id) {
            rec.map_state = BufferMapState::Mapped {
                access,
                offset,
                size: map_size,
            };
        }
        Ok(())
    }

    /// Reads bytes from a currently mapped `GPUBuffer` range.
    pub fn read_mapped_range(
        &self,
        buffer_id: BufferId,
        offset: u64,
        size: Option<u64>,
    ) -> Result<(u64, Vec<u8>), GpuError> {
        let rec = self.buffer_rec(buffer_id)?;
        let BufferMapState::Mapped {
            access,
            offset: map_off,
            size: map_size,
        } = rec.map_state
        else {
            return Err(GpuError::validation("GPUBuffer is not mapped"));
        };
        let range_size = size.unwrap_or_else(|| (map_off + map_size).saturating_sub(offset));
        if offset < map_off || offset + range_size > map_off + map_size {
            return Err(GpuError::validation(
                "getMappedRange exceeds mapped buffer range",
            ));
        }
        let bytes = match access {
            BufferMapAccess::Read => rec
                .buffer
                .slice(offset..offset + range_size)
                .get_mapped_range()
                .to_vec(),
            BufferMapAccess::Write => vec![0u8; range_size as usize],
        };
        Ok((range_size, bytes))
    }

    /// Commits any JS-side writes to a mapped buffer and unmaps it.
    pub fn unmap_buffer(
        &mut self,
        buffer_id: BufferId,
        writes: &[(u64, &[u8])],
    ) -> Result<(), GpuError> {
        let rec = self
            .buffers
            .get_mut(&buffer_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUBuffer"))?;
        if let BufferMapState::Mapped {
            access: BufferMapAccess::Write,
            offset: map_off,
            size: map_size,
        } = rec.map_state
        {
            for &(off, data) in writes {
                if !data.is_empty()
                    && off >= map_off
                    && off + data.len() as u64 <= map_off + map_size
                {
                    let mut view = rec
                        .buffer
                        .slice(off..off + data.len() as u64)
                        .get_mapped_range_mut();
                    view.copy_from_slice(data);
                }
            }
        }
        if rec.map_state != BufferMapState::Unmapped {
            rec.buffer.unmap();
            rec.map_state = BufferMapState::Unmapped;
        }
        Ok(())
    }

    /// Destroys `buffer_id`.
    pub fn destroy_buffer(&mut self, buffer_id: BufferId) {
        if let Some(rec) = self.buffers.get_mut(&buffer_id) {
            rec.map_state = BufferMapState::Unmapped;
            rec.buffer.destroy();
        }
    }

    /// Creates a `GPUTexture`.
    pub fn create_texture(
        &mut self,
        device_id: DeviceId,
        desc: &TextureDesc,
    ) -> Result<TextureId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: opt_label(&desc.label),
            size: desc.size,
            mip_level_count: desc.mip_level_count,
            sample_count: desc.sample_count,
            dimension: desc.dimension,
            format: desc.format,
            usage: desc.usage,
            view_formats: &desc.view_formats,
        });
        let id = self.alloc_id();
        self.textures.insert(
            id,
            TextureRecord {
                device: device_id,
                texture,
                size: desc.size,
                mip_level_count: desc.mip_level_count,
                sample_count: desc.sample_count,
                dimension: desc.dimension,
                format: desc.format,
                usage: desc.usage,
                label: desc.label.clone(),
                canvas: None,
            },
        );
        Ok(id)
    }

    /// Destroys `texture_id`.
    pub fn destroy_texture(&mut self, texture_id: TextureId) {
        if let Some(rec) = self.textures.get(&texture_id) {
            rec.texture.destroy();
        }
    }

    /// Creates a `GPUTextureView` on `texture_id`.
    pub fn create_texture_view(
        &mut self,
        texture_id: TextureId,
        desc: &TextureViewDesc,
    ) -> Result<TextureViewId, GpuError> {
        let rec = self.texture_rec(texture_id)?;
        let device = rec.device;
        let canvas = rec.canvas;
        let view = rec.texture.create_view(&wgpu::TextureViewDescriptor {
            label: opt_label(&desc.label),
            format: desc.format,
            dimension: desc.dimension,
            usage: None,
            aspect: desc.aspect,
            base_mip_level: desc.base_mip_level,
            mip_level_count: desc.mip_level_count,
            base_array_layer: desc.base_array_layer,
            array_layer_count: desc.array_layer_count,
        });
        let id = self.alloc_id();
        self.texture_views.insert(
            id,
            TextureViewRecord {
                device,
                view,
                label: desc.label.clone(),
                canvas,
            },
        );
        Ok(id)
    }

    /// Creates a `GPUSampler`.
    pub fn create_sampler(
        &mut self,
        device_id: DeviceId,
        desc: &SamplerDesc,
    ) -> Result<SamplerId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: opt_label(&desc.label),
            address_mode_u: desc.address_mode_u,
            address_mode_v: desc.address_mode_v,
            address_mode_w: desc.address_mode_w,
            mag_filter: desc.mag_filter,
            min_filter: desc.min_filter,
            mipmap_filter: desc.mipmap_filter,
            lod_min_clamp: desc.lod_min_clamp,
            lod_max_clamp: desc.lod_max_clamp,
            compare: desc.compare,
            anisotropy_clamp: desc.max_anisotropy.max(1),
            border_color: None,
        });
        let id = self.alloc_id();
        self.samplers.insert(
            id,
            SamplerRecord {
                device: device_id,
                sampler,
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Creates a `GPUBindGroupLayout`.
    pub fn create_bind_group_layout(
        &mut self,
        device_id: DeviceId,
        desc: &BindGroupLayoutDesc,
    ) -> Result<BindGroupLayoutId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: opt_label(&desc.label),
            entries: &desc.entries,
        });
        let id = self.alloc_id();
        self.bind_group_layouts.insert(
            id,
            BindGroupLayoutRecord {
                device: device_id,
                layout,
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Creates a `GPUBindGroup`.
    pub fn create_bind_group(
        &mut self,
        device_id: DeviceId,
        desc: &BindGroupDesc,
    ) -> Result<BindGroupId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let layout = &self
            .bind_group_layouts
            .get(&desc.layout)
            .ok_or_else(|| GpuError::validation("Invalid GPUBindGroupLayout"))?
            .layout;
        let mut entries = Vec::with_capacity(desc.entries.len());
        for entry in &desc.entries {
            let resource = match &entry.resource {
                BindGroupResourceDesc::Buffer {
                    buffer,
                    offset,
                    size,
                } => {
                    let buf = &self.buffer_rec(*buffer)?.buffer;
                    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf,
                        offset: *offset,
                        size: size.and_then(NonZeroU64::new),
                    })
                }
                BindGroupResourceDesc::Sampler(id) => {
                    let sampler = &self
                        .samplers
                        .get(id)
                        .ok_or_else(|| GpuError::validation("Invalid GPUSampler"))?
                        .sampler;
                    wgpu::BindingResource::Sampler(sampler)
                }
                BindGroupResourceDesc::TextureView(id) => {
                    let view = &self.texture_view_rec(*id)?.view;
                    wgpu::BindingResource::TextureView(view)
                }
            };
            entries.push(wgpu::BindGroupEntry {
                binding: entry.binding,
                resource,
            });
        }
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: opt_label(&desc.label),
            layout,
            entries: &entries,
        });
        let id = self.alloc_id();
        self.bind_groups.insert(
            id,
            BindGroupRecord {
                device: device_id,
                group,
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Creates a `GPUPipelineLayout`.
    pub fn create_pipeline_layout(
        &mut self,
        device_id: DeviceId,
        desc: &PipelineLayoutDesc,
    ) -> Result<PipelineLayoutId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let mut layouts = Vec::with_capacity(desc.bind_group_layouts.len());
        for &layout_id in &desc.bind_group_layouts {
            let rec = self
                .bind_group_layouts
                .get(&layout_id)
                .ok_or_else(|| GpuError::validation("Invalid GPUBindGroupLayout"))?;
            layouts.push(Some(&rec.layout));
        }
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: opt_label(&desc.label),
            bind_group_layouts: &layouts,
            immediate_size: 0,
        });
        let id = self.alloc_id();
        self.pipeline_layouts.insert(
            id,
            PipelineLayoutRecord {
                device: device_id,
                layout,
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Creates a WGSL `GPUShaderModule`.
    pub fn create_shader_module(
        &mut self,
        device_id: DeviceId,
        label: String,
        code: &str,
    ) -> Result<ShaderModuleId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: opt_label(&label),
            source: wgpu::ShaderSource::Wgsl(code.into()),
        });
        let id = self.alloc_id();
        self.shader_modules.insert(
            id,
            ShaderModuleRecord {
                device: device_id,
                module,
                label,
            },
        );
        Ok(id)
    }

    /// Returns compilation diagnostics for `module_id`.
    pub fn shader_compilation_info(
        &self,
        module_id: ShaderModuleId,
    ) -> Result<Vec<ShaderMessage>, GpuError> {
        let rec = self
            .shader_modules
            .get(&module_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUShaderModule"))?;
        let info = pollster::block_on(rec.module.get_compilation_info());
        Ok(info
            .messages
            .into_iter()
            .map(|msg| {
                let kind = match msg.message_type {
                    wgpu::CompilationMessageType::Error => "error",
                    wgpu::CompilationMessageType::Warning => "warning",
                    wgpu::CompilationMessageType::Info => "info",
                };
                let loc = msg.location;
                ShaderMessage {
                    message: msg.message,
                    kind,
                    line_num: loc.map_or(0, |l| l.line_number),
                    line_pos: loc.map_or(0, |l| l.line_position),
                    offset: loc.map_or(0, |l| l.offset),
                    length: loc.map_or(0, |l| l.length),
                }
            })
            .collect())
    }

    /// Creates a `GPURenderPipeline`.
    #[allow(clippy::too_many_lines)]
    pub fn create_render_pipeline(
        &mut self,
        device_id: DeviceId,
        desc: &RenderPipelineDesc,
    ) -> Result<RenderPipelineId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let layout = match desc.layout {
            Some(id) => Some(
                &self
                    .pipeline_layouts
                    .get(&id)
                    .ok_or_else(|| GpuError::validation("Invalid GPUPipelineLayout"))?
                    .layout,
            ),
            None => None,
        };
        let vmod = &self
            .shader_modules
            .get(&desc.vertex_module)
            .ok_or_else(|| GpuError::validation("Invalid vertex GPUShaderModule"))?
            .module;
        let vertex_buffers: Vec<wgpu::VertexBufferLayout<'_>> = desc
            .vertex_buffers
            .iter()
            .map(|b| wgpu::VertexBufferLayout {
                array_stride: b.array_stride,
                step_mode: b.step_mode,
                attributes: &b.attributes,
            })
            .collect();
        let v_consts: Vec<(&str, f64)> = desc
            .vertex_constants
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        let f_consts: Vec<(&str, f64)> = desc
            .fragment
            .as_ref()
            .map(|f| f.constants.iter().map(|(k, v)| (k.as_str(), *v)).collect())
            .unwrap_or_default();
        let fragment = match &desc.fragment {
            Some(frag) => {
                let fmod = &self
                    .shader_modules
                    .get(&frag.module)
                    .ok_or_else(|| GpuError::validation("Invalid fragment GPUShaderModule"))?
                    .module;
                Some(wgpu::FragmentState {
                    module: fmod,
                    entry_point: frag.entry_point.as_deref(),
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &f_consts,
                        ..Default::default()
                    },
                    targets: &frag.targets,
                })
            }
            None => None,
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: opt_label(&desc.label),
            layout,
            vertex: wgpu::VertexState {
                module: vmod,
                entry_point: desc.vertex_entry_point.as_deref(),
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &v_consts,
                    ..Default::default()
                },
                buffers: &vertex_buffers,
            },
            primitive: desc.primitive,
            depth_stencil: desc.depth_stencil.clone(),
            multisample: desc.multisample,
            fragment,
            multiview_mask: None,
            cache: None,
        });
        let id = self.alloc_id();
        self.render_pipelines.insert(
            id,
            RenderPipelineRecord {
                device: device_id,
                pipeline,
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Creates a `GPUComputePipeline`.
    pub fn create_compute_pipeline(
        &mut self,
        device_id: DeviceId,
        desc: &ComputePipelineDesc,
    ) -> Result<ComputePipelineId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let layout = match desc.layout {
            Some(id) => Some(
                &self
                    .pipeline_layouts
                    .get(&id)
                    .ok_or_else(|| GpuError::validation("Invalid GPUPipelineLayout"))?
                    .layout,
            ),
            None => None,
        };
        let module = &self
            .shader_modules
            .get(&desc.module)
            .ok_or_else(|| GpuError::validation("Invalid compute GPUShaderModule"))?
            .module;
        let consts: Vec<(&str, f64)> = desc
            .constants
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: opt_label(&desc.label),
            layout,
            module,
            entry_point: desc.entry_point.as_deref(),
            compilation_options: wgpu::PipelineCompilationOptions {
                constants: &consts,
                ..Default::default()
            },
            cache: None,
        });
        let id = self.alloc_id();
        self.compute_pipelines.insert(
            id,
            ComputePipelineRecord {
                device: device_id,
                pipeline,
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Returns the bind group layout at `index` of a render pipeline.
    pub fn render_pipeline_bind_group_layout(
        &mut self,
        pipeline_id: RenderPipelineId,
        index: u32,
    ) -> Result<BindGroupLayoutId, GpuError> {
        let rec = self
            .render_pipelines
            .get(&pipeline_id)
            .ok_or_else(|| GpuError::validation("Invalid GPURenderPipeline"))?;
        let device = rec.device;
        let layout = rec.pipeline.get_bind_group_layout(index);
        let id = self.alloc_id();
        self.bind_group_layouts.insert(
            id,
            BindGroupLayoutRecord {
                device,
                layout,
                label: String::new(),
            },
        );
        Ok(id)
    }

    /// Returns the bind group layout at `index` of a compute pipeline.
    pub fn compute_pipeline_bind_group_layout(
        &mut self,
        pipeline_id: ComputePipelineId,
        index: u32,
    ) -> Result<BindGroupLayoutId, GpuError> {
        let rec = self
            .compute_pipelines
            .get(&pipeline_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUComputePipeline"))?;
        let device = rec.device;
        let layout = rec.pipeline.get_bind_group_layout(index);
        let id = self.alloc_id();
        self.bind_group_layouts.insert(
            id,
            BindGroupLayoutRecord {
                device,
                layout,
                label: String::new(),
            },
        );
        Ok(id)
    }

    /// Creates a `GPUQuerySet`.
    pub fn create_query_set(
        &mut self,
        device_id: DeviceId,
        label: String,
        query_type: wgpu::QueryType,
        count: u32,
    ) -> Result<QuerySetId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let query_set = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: opt_label(&label),
            ty: query_type,
            count,
        });
        let id = self.alloc_id();
        self.query_sets.insert(
            id,
            QuerySetRecord {
                device: device_id,
                query_set,
                query_type,
                count,
                label,
            },
        );
        Ok(id)
    }

    /// Destroys a `GPUQuerySet`.
    pub fn destroy_query_set(&mut self, id: QuerySetId) {
        self.query_sets.remove(&id);
    }

    /// Registers a `GPUCanvasContext` under `ctx_id` (aligned with DOM's `CanvasId`).
    pub fn register_canvas(&mut self, ctx_id: CanvasContextId, width: u32, height: u32) {
        self.canvases
            .entry(ctx_id)
            .or_insert_with(|| CanvasContextRecord {
                surface: OffscreenSurface::new(
                    width,
                    height,
                    crate::preferred_canvas_format(),
                    wgpu::TextureUsages::RENDER_ATTACHMENT,
                    SurfaceAlpha::Opaque,
                ),
                config: None,
                current_texture: None,
            });
    }

    /// Configures a `GPUCanvasContext` with a device, format, usage, and alpha mode.
    pub fn configure_canvas(
        &mut self,
        ctx_id: CanvasContextId,
        device_id: DeviceId,
        format: wgpu::TextureFormat,
        usage: wgpu::TextureUsages,
        alpha_mode: SurfaceAlpha,
    ) -> Result<(), GpuError> {
        let _ = self.device_rec(device_id)?;
        let canvas = self
            .canvases
            .get_mut(&ctx_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCanvasContext"))?;
        // 同格式切换设备也要释放旧设备的纹理与导出管线。
        if canvas
            .config
            .as_ref()
            .is_some_and(|c| c.device != device_id)
        {
            canvas.surface.unconfigure();
        }
        canvas.surface.configure(format, usage, alpha_mode);
        canvas.config = Some(CanvasConfig {
            device: device_id,
            format,
            usage,
            alpha_mode,
        });
        if let Some(old_tex) = canvas.current_texture.take() {
            self.textures.remove(&old_tex);
        }
        Ok(())
    }

    /// Unconfigures a `GPUCanvasContext`, releasing its GPU backing surface.
    pub fn unconfigure_canvas(&mut self, ctx_id: CanvasContextId) {
        if let Some(canvas) = self.canvases.get_mut(&ctx_id) {
            canvas.config = None;
            canvas.surface.unconfigure();
            if let Some(old_tex) = canvas.current_texture.take() {
                self.textures.remove(&old_tex);
            }
        }
    }

    /// Resizes a `GPUCanvasContext` surface.
    pub fn resize_canvas(&mut self, ctx_id: CanvasContextId, width: u32, height: u32) {
        if let Some(canvas) = self.canvases.get_mut(&ctx_id) {
            canvas.surface.resize(width, height);
            if let Some(old_tex) = canvas.current_texture.take() {
                self.textures.remove(&old_tex);
            }
        }
    }

    /// Returns a `TextureId` wrapping the offscreen surface's backing texture for the current frame.
    pub fn get_current_texture(&mut self, ctx_id: CanvasContextId) -> Result<TextureId, GpuError> {
        let config = self
            .canvases
            .get(&ctx_id)
            .and_then(|c| c.config.clone())
            .ok_or_else(|| GpuError::validation("GPUCanvasContext is not configured"))?;
        if let Some(existing) = self
            .canvases
            .get(&ctx_id)
            .and_then(|c| c.current_texture)
            .filter(|id| self.textures.contains_key(id))
        {
            return Ok(existing);
        }
        let device = self.device_rec(config.device)?.device.clone();
        let canvas = self
            .canvases
            .get_mut(&ctx_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCanvasContext"))?;
        let texture = canvas
            .surface
            .ensure_texture(&device)
            .ok_or_else(|| GpuError::validation("Canvas has invalid dimensions"))?
            .clone();
        let width = canvas.surface.width();
        let height = canvas.surface.height();
        let id = self.alloc_id();
        self.textures.insert(
            id,
            TextureRecord {
                device: config.device,
                texture,
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: config.format,
                usage: config.usage
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                label: "canvas-current-texture".to_owned(),
                canvas: Some(ctx_id),
            },
        );
        if let Some(canvas) = self.canvases.get_mut(&ctx_id) {
            canvas.current_texture = Some(id);
        }
        Ok(id)
    }

    /// Reads back a `GPUCanvasContext` into premultiplied RGBA8 pixels if dirty (or `force` is true).
    pub fn readback_canvas(
        &mut self,
        ctx_id: CanvasContextId,
        force: bool,
    ) -> Result<Option<(u32, u32, Vec<u8>)>, GpuError> {
        let config = match self.canvases.get(&ctx_id).and_then(|c| c.config.clone()) {
            Some(cfg) => cfg,
            None => return Ok(None),
        };
        let dirty = self
            .canvases
            .get(&ctx_id)
            .is_some_and(|c| c.surface.is_dirty());
        if !force && !dirty {
            return Ok(None);
        }
        let (device, queue) = {
            let rec = self.device_rec(config.device)?;
            (rec.device.clone(), rec.queue.clone())
        };
        let canvas = self
            .canvases
            .get_mut(&ctx_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCanvasContext"))?;
        let pixels = canvas
            .surface
            .readback_premultiplied_rgba8(&device, &queue, false)?;
        canvas.surface.clear_dirty();
        let size = (canvas.surface.width(), canvas.surface.height());
        Ok(pixels.map(|p| (size.0, size.1, p)))
    }

    /// 撤销共享表面，不影响页面持有的画布纹理。
    pub fn detach_presentation(&mut self, id: CanvasContextId) {
        if let Some(canvas) = self.canvases.get_mut(&id) {
            canvas.surface.detach_presentation();
        }
    }

    /// Lists every configured dirty `GPUCanvasContext` with valid non-zero `(width, height)`.
    pub fn dirty_canvas_sizes(&self) -> Vec<(CanvasContextId, u32, u32)> {
        self.canvases
            .iter()
            .filter(|(_, c)| {
                c.config.is_some() && c.surface.is_dirty() && c.surface.has_valid_size()
            })
            .map(|(&id, c)| (id, c.surface.width(), c.surface.height()))
            .collect()
    }

    /// 导出已经提交的画布内容，无法共享时保留脏位供软件读回。
    #[cfg(windows)]
    pub fn export_canvas_dxgi(
        &mut self,
        id: CanvasContextId,
    ) -> Option<std::sync::Arc<crate::dxgi::CanvasTexture>> {
        let canvas = self.canvases.get_mut(&id)?;
        let device = self.devices.get(&canvas.config.as_ref()?.device)?;
        if device.destroyed {
            return None;
        }
        canvas.surface.export_dxgi(&device.device, &device.queue)
    }

    /// Reads a dirty `GPUCanvasContext` directly into a strided straight-alpha BGRA8 destination
    /// slice (such as a locked cross-process shared surface) without allocating a `Vec<u8>`.
    pub fn readback_canvas_into_bgra_strided(
        &mut self,
        ctx_id: CanvasContextId,
        dst: &mut [u8],
        dst_stride: usize,
    ) -> Result<Option<(u32, u32)>, GpuError> {
        let Some(config) = self.canvases.get(&ctx_id).and_then(|c| c.config.clone()) else {
            return Ok(None);
        };
        let (device, queue) = {
            let rec = self.device_rec(config.device)?;
            (rec.device.clone(), rec.queue.clone())
        };
        let canvas = self
            .canvases
            .get_mut(&ctx_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCanvasContext"))?;
        let size = canvas
            .surface
            .readback_bgra_strided(&device, &queue, false, dst, dst_stride)?;
        canvas.surface.clear_dirty();
        Ok(size)
    }

    /// Commits every dirty `GPUCanvasContext`, returning `(ctx_id, width, height, premul_rgba8)`.
    pub fn commit_dirty_canvases(&mut self) -> Vec<(CanvasContextId, u32, u32, Vec<u8>)> {
        let dirty_ids: Vec<CanvasContextId> = self
            .canvases
            .iter()
            .filter(|(_, c)| c.config.is_some() && c.surface.is_dirty())
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::with_capacity(dirty_ids.len());
        for id in dirty_ids {
            if let Ok(Some((w, h, pixels))) = self.readback_canvas(id, false) {
                out.push((id, w, h, pixels));
            }
        }
        out
    }

    /// Drops a `GPUCanvasContext` and its current texture wrapper.
    pub fn forget_canvas(&mut self, ctx_id: CanvasContextId) {
        if let Some(canvas) = self.canvases.remove(&ctx_id)
            && let Some(tex) = canvas.current_texture
        {
            self.textures.remove(&tex);
        }
    }

    /// Submits command buffers on `device_id`'s queue and marks any touched canvases dirty.
    pub fn queue_submit(
        &mut self,
        device_id: DeviceId,
        command_buffers: &[CommandBufferId],
    ) -> Result<(), GpuError> {
        let mut raw_buffers = Vec::with_capacity(command_buffers.len());
        let mut touched = Vec::new();
        for &cb_id in command_buffers {
            let rec = self
                .command_buffers
                .get_mut(&cb_id)
                .ok_or_else(|| GpuError::validation("Invalid GPUCommandBuffer"))?;
            if let Some(buf) = rec.buffer.take() {
                raw_buffers.push(buf);
                touched.extend_from_slice(&rec.touched_canvases);
            }
        }
        let queue = &self.device_rec(device_id)?.queue;
        queue.submit(raw_buffers);
        for ctx_id in touched {
            if let Some(canvas) = self.canvases.get_mut(&ctx_id) {
                canvas.surface.mark_dirty();
            }
        }
        Ok(())
    }

    /// Writes `data` into `buffer_id` at `offset` via `device_id`'s queue.
    pub fn queue_write_buffer(
        &self,
        device_id: DeviceId,
        buffer_id: BufferId,
        offset: u64,
        data: &[u8],
    ) -> Result<(), GpuError> {
        let queue = &self.device_rec(device_id)?.queue;
        let buffer = &self.buffer_rec(buffer_id)?.buffer;
        queue.write_buffer(buffer, offset, data);
        Ok(())
    }

    /// Writes `data` into `dest.texture` via `device_id`'s queue.
    pub fn queue_write_texture(
        &mut self,
        device_id: DeviceId,
        dest: &TexelCopyTextureDesc,
        data: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    ) -> Result<(), GpuError> {
        let canvas = self.texture_rec(dest.texture)?.canvas;
        let queue = &self.device_rec(device_id)?.queue;
        let texture = &self.texture_rec(dest.texture)?.texture;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: dest.mip_level,
                origin: dest.origin,
                aspect: dest.aspect,
            },
            data,
            layout,
            size,
        );
        if let Some(ctx_id) = canvas
            && let Some(c) = self.canvases.get_mut(&ctx_id)
        {
            c.surface.mark_dirty();
        }
        Ok(())
    }

    /// Waits for all work currently submitted on `device_id`'s queue to complete.
    pub fn queue_on_submitted_work_done(&self, device_id: DeviceId) -> Result<(), GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        Ok(())
    }

    pub(crate) fn device_rec(&self, id: DeviceId) -> Result<&DeviceRecord, GpuError> {
        self.devices
            .get(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPUDevice"))
    }

    pub(crate) fn buffer_rec(&self, id: BufferId) -> Result<&BufferRecord, GpuError> {
        self.buffers
            .get(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPUBuffer"))
    }

    pub(crate) fn texture_rec(&self, id: TextureId) -> Result<&TextureRecord, GpuError> {
        self.textures
            .get(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPUTexture"))
    }

    pub(crate) fn texture_view_rec(
        &self,
        id: TextureViewId,
    ) -> Result<&TextureViewRecord, GpuError> {
        self.texture_views
            .get(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPUTextureView"))
    }

    /// Exposes a map of device limits as `(camelCaseName, value)` pairs for `GPUSupportedLimits`.
    #[allow(clippy::too_many_lines)]
    pub fn limits_entries(limits: &wgpu::Limits) -> HashMap<&'static str, u64> {
        HashMap::from([
            (
                "maxTextureDimension1D",
                u64::from(limits.max_texture_dimension_1d),
            ),
            (
                "maxTextureDimension2D",
                u64::from(limits.max_texture_dimension_2d),
            ),
            (
                "maxTextureDimension3D",
                u64::from(limits.max_texture_dimension_3d),
            ),
            (
                "maxTextureArrayLayers",
                u64::from(limits.max_texture_array_layers),
            ),
            ("maxBindGroups", u64::from(limits.max_bind_groups)),
            (
                "maxBindGroupsPlusVertexBuffers",
                u64::from(limits.max_bind_groups + limits.max_vertex_buffers),
            ),
            (
                "maxBindingsPerBindGroup",
                u64::from(limits.max_bindings_per_bind_group),
            ),
            (
                "maxDynamicUniformBuffersPerPipelineLayout",
                u64::from(limits.max_dynamic_uniform_buffers_per_pipeline_layout),
            ),
            (
                "maxDynamicStorageBuffersPerPipelineLayout",
                u64::from(limits.max_dynamic_storage_buffers_per_pipeline_layout),
            ),
            (
                "maxSampledTexturesPerShaderStage",
                u64::from(limits.max_sampled_textures_per_shader_stage),
            ),
            (
                "maxSamplersPerShaderStage",
                u64::from(limits.max_samplers_per_shader_stage),
            ),
            (
                "maxStorageBuffersPerShaderStage",
                u64::from(limits.max_storage_buffers_per_shader_stage),
            ),
            (
                "maxStorageTexturesPerShaderStage",
                u64::from(limits.max_storage_textures_per_shader_stage),
            ),
            (
                "maxUniformBuffersPerShaderStage",
                u64::from(limits.max_uniform_buffers_per_shader_stage),
            ),
            (
                "maxUniformBufferBindingSize",
                limits.max_uniform_buffer_binding_size,
            ),
            (
                "maxStorageBufferBindingSize",
                limits.max_storage_buffer_binding_size,
            ),
            (
                "minUniformBufferOffsetAlignment",
                u64::from(limits.min_uniform_buffer_offset_alignment),
            ),
            (
                "minStorageBufferOffsetAlignment",
                u64::from(limits.min_storage_buffer_offset_alignment),
            ),
            ("maxVertexBuffers", u64::from(limits.max_vertex_buffers)),
            ("maxBufferSize", limits.max_buffer_size),
            (
                "maxVertexAttributes",
                u64::from(limits.max_vertex_attributes),
            ),
            (
                "maxVertexBufferArrayStride",
                u64::from(limits.max_vertex_buffer_array_stride),
            ),
            (
                "maxInterStageShaderVariables",
                u64::from(limits.max_inter_stage_shader_variables),
            ),
            (
                "maxColorAttachments",
                u64::from(limits.max_color_attachments),
            ),
            (
                "maxColorAttachmentBytesPerSample",
                u64::from(limits.max_color_attachment_bytes_per_sample),
            ),
            (
                "maxComputeWorkgroupStorageSize",
                u64::from(limits.max_compute_workgroup_storage_size),
            ),
            (
                "maxComputeInvocationsPerWorkgroup",
                u64::from(limits.max_compute_invocations_per_workgroup),
            ),
            (
                "maxComputeWorkgroupSizeX",
                u64::from(limits.max_compute_workgroup_size_x),
            ),
            (
                "maxComputeWorkgroupSizeY",
                u64::from(limits.max_compute_workgroup_size_y),
            ),
            (
                "maxComputeWorkgroupSizeZ",
                u64::from(limits.max_compute_workgroup_size_z),
            ),
            (
                "maxComputeWorkgroupsPerDimension",
                u64::from(limits.max_compute_workgroups_per_dimension),
            ),
        ])
    }
}

pub(crate) fn opt_label(label: &str) -> Option<&str> {
    (!label.is_empty()).then_some(label)
}
