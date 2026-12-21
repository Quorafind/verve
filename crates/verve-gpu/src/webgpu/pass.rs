//! Command encoder, render pass, and compute pass recording for [`WebGpuEngine`].

use crate::GpuError;

use super::descriptors::*;
use super::engine::opt_label;
use super::*;

impl WebGpuEngine {
    /// Creates a `GPUCommandEncoder` on `device_id`.
    pub fn create_command_encoder(
        &mut self,
        device_id: DeviceId,
        label: String,
    ) -> Result<CommandEncoderId, GpuError> {
        let device = &self.device_rec(device_id)?.device;
        let encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: opt_label(&label),
        });
        let id = self.alloc_id();
        self.command_encoders.insert(
            id,
            CommandEncoderRecord {
                device: device_id,
                encoder: Some(encoder),
                label,
                touched_canvases: Vec::new(),
            },
        );
        Ok(id)
    }

    /// Begins a `GPURenderPassEncoder` on `encoder_id`.
    pub fn begin_render_pass(
        &mut self,
        encoder_id: CommandEncoderId,
        desc: &RenderPassDesc,
    ) -> Result<RenderPassId, GpuError> {
        let mut touched = Vec::new();
        for att in desc.color_attachments.iter().flatten() {
            if let Some(ctx) = self.texture_view_rec(att.view)?.canvas {
                touched.push(ctx);
            }
            if let Some(res) = att.resolve_target
                && let Some(ctx) = self.texture_view_rec(res)?.canvas
            {
                touched.push(ctx);
            }
        }
        let color_attachments: Vec<Option<wgpu::RenderPassColorAttachment<'_>>> = desc
            .color_attachments
            .iter()
            .map(|slot| {
                slot.as_ref().map(|att| {
                    let view = &self.texture_views[&att.view].view;
                    let resolve_target = att
                        .resolve_target
                        .and_then(|id| self.texture_views.get(&id))
                        .map(|r| &r.view);
                    wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: att.depth_slice,
                        resolve_target,
                        ops: wgpu::Operations {
                            load: att.load_op,
                            store: att.store_op,
                        },
                    }
                })
            })
            .collect();
        let depth_stencil = match &desc.depth_stencil_attachment {
            Some(ds) => {
                let view = &self
                    .texture_views
                    .get(&ds.view)
                    .ok_or_else(|| GpuError::validation("Invalid depth-stencil GPUTextureView"))?
                    .view;
                Some(wgpu::RenderPassDepthStencilAttachment {
                    view,
                    depth_ops: ds.depth_ops,
                    stencil_ops: ds.stencil_ops,
                })
            }
            None => None,
        };
        let enc_rec = self
            .command_encoders
            .get_mut(&encoder_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCommandEncoder"))?;
        let device = enc_rec.device;
        enc_rec.touched_canvases.extend(touched);
        let encoder = enc_rec
            .encoder
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPUCommandEncoder already finished"))?;
        let pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: opt_label(&desc.label),
                color_attachments: &color_attachments,
                depth_stencil_attachment: depth_stencil,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
            .forget_lifetime();
        let id = self.alloc_id();
        self.render_passes.insert(
            id,
            RenderPassRecord {
                device,
                encoder: encoder_id,
                pass: Some(pass),
                label: desc.label.clone(),
            },
        );
        Ok(id)
    }

    /// Begins a `GPUComputePassEncoder` on `encoder_id`.
    pub fn begin_compute_pass(
        &mut self,
        encoder_id: CommandEncoderId,
        label: String,
    ) -> Result<ComputePassId, GpuError> {
        let enc_rec = self
            .command_encoders
            .get_mut(&encoder_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCommandEncoder"))?;
        let device = enc_rec.device;
        let encoder = enc_rec
            .encoder
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPUCommandEncoder already finished"))?;
        let pass = encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: opt_label(&label),
                timestamp_writes: None,
            })
            .forget_lifetime();
        let id = self.alloc_id();
        self.compute_passes.insert(
            id,
            ComputePassRecord {
                device,
                encoder: encoder_id,
                pass: Some(pass),
                label,
            },
        );
        Ok(id)
    }

    /// Copies bytes between two `GPUBuffer`s.
    pub fn encoder_copy_buffer_to_buffer(
        &mut self,
        encoder_id: CommandEncoderId,
        src: BufferId,
        src_offset: u64,
        dst: BufferId,
        dst_offset: u64,
        size: u64,
    ) -> Result<(), GpuError> {
        let src_buf = self.buffer_rec(src)?.buffer.clone();
        let dst_buf = self.buffer_rec(dst)?.buffer.clone();
        let enc = self.active_encoder_mut(encoder_id)?;
        enc.copy_buffer_to_buffer(&src_buf, src_offset, &dst_buf, dst_offset, size);
        Ok(())
    }

    /// Copies bytes from a `GPUBuffer` to a `GPUTexture`.
    pub fn encoder_copy_buffer_to_texture(
        &mut self,
        encoder_id: CommandEncoderId,
        src: &TexelCopyBufferDesc,
        dst: &TexelCopyTextureDesc,
        copy_size: wgpu::Extent3d,
    ) -> Result<(), GpuError> {
        let src_buf = self.buffer_rec(src.buffer)?.buffer.clone();
        let dst_rec = self.texture_rec(dst.texture)?;
        let dst_tex = dst_rec.texture.clone();
        let canvas = dst_rec.canvas;
        let enc_rec = self
            .command_encoders
            .get_mut(&encoder_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCommandEncoder"))?;
        if let Some(ctx) = canvas {
            enc_rec.touched_canvases.push(ctx);
        }
        let enc = enc_rec
            .encoder
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPUCommandEncoder already finished"))?;
        enc.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &src_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: src.offset,
                    bytes_per_row: src.bytes_per_row,
                    rows_per_image: src.rows_per_image,
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture: &dst_tex,
                mip_level: dst.mip_level,
                origin: dst.origin,
                aspect: dst.aspect,
            },
            copy_size,
        );
        Ok(())
    }

    /// Copies pixels from a `GPUTexture` to a `GPUBuffer`.
    pub fn encoder_copy_texture_to_buffer(
        &mut self,
        encoder_id: CommandEncoderId,
        src: &TexelCopyTextureDesc,
        dst: &TexelCopyBufferDesc,
        copy_size: wgpu::Extent3d,
    ) -> Result<(), GpuError> {
        let src_tex = self.texture_rec(src.texture)?.texture.clone();
        let dst_buf = self.buffer_rec(dst.buffer)?.buffer.clone();
        let enc = self.active_encoder_mut(encoder_id)?;
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &src_tex,
                mip_level: src.mip_level,
                origin: src.origin,
                aspect: src.aspect,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &dst_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: dst.offset,
                    bytes_per_row: dst.bytes_per_row,
                    rows_per_image: dst.rows_per_image,
                },
            },
            copy_size,
        );
        Ok(())
    }

    /// Copies pixels between two `GPUTexture`s.
    pub fn encoder_copy_texture_to_texture(
        &mut self,
        encoder_id: CommandEncoderId,
        src: &TexelCopyTextureDesc,
        dst: &TexelCopyTextureDesc,
        copy_size: wgpu::Extent3d,
    ) -> Result<(), GpuError> {
        let src_tex = self.texture_rec(src.texture)?.texture.clone();
        let dst_rec = self.texture_rec(dst.texture)?;
        let dst_tex = dst_rec.texture.clone();
        let canvas = dst_rec.canvas;
        let enc_rec = self
            .command_encoders
            .get_mut(&encoder_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCommandEncoder"))?;
        if let Some(ctx) = canvas {
            enc_rec.touched_canvases.push(ctx);
        }
        let enc = enc_rec
            .encoder
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPUCommandEncoder already finished"))?;
        enc.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &src_tex,
                mip_level: src.mip_level,
                origin: src.origin,
                aspect: src.aspect,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &dst_tex,
                mip_level: dst.mip_level,
                origin: dst.origin,
                aspect: dst.aspect,
            },
            copy_size,
        );
        Ok(())
    }

    /// Zero-fills a range of `buffer_id`.
    pub fn encoder_clear_buffer(
        &mut self,
        encoder_id: CommandEncoderId,
        buffer_id: BufferId,
        offset: u64,
        size: Option<u64>,
    ) -> Result<(), GpuError> {
        let buf = self.buffer_rec(buffer_id)?.buffer.clone();
        let enc = self.active_encoder_mut(encoder_id)?;
        enc.clear_buffer(&buf, offset, size);
        Ok(())
    }

    /// Finishes `encoder_id` and returns a `GPUCommandBuffer`.
    pub fn finish_command_encoder(
        &mut self,
        encoder_id: CommandEncoderId,
        label: String,
    ) -> Result<CommandBufferId, GpuError> {
        let enc_rec = self
            .command_encoders
            .get_mut(&encoder_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCommandEncoder"))?;
        let device = enc_rec.device;
        let touched = std::mem::take(&mut enc_rec.touched_canvases);
        let encoder = enc_rec
            .encoder
            .take()
            .ok_or_else(|| GpuError::validation("GPUCommandEncoder already finished"))?;
        let buffer = encoder.finish();
        let id = self.alloc_id();
        self.command_buffers.insert(
            id,
            CommandBufferRecord {
                device,
                buffer: Some(buffer),
                label,
                touched_canvases: touched,
            },
        );
        Ok(id)
    }

    // ─── RenderPass methods ─────────────────────────────────────────────────────────────────

    pub fn rpass_set_pipeline(
        &mut self,
        pass_id: RenderPassId,
        pipeline_id: RenderPipelineId,
    ) -> Result<(), GpuError> {
        let pipeline = self
            .render_pipelines
            .get(&pipeline_id)
            .ok_or_else(|| GpuError::validation("Invalid GPURenderPipeline"))?
            .pipeline
            .clone();
        self.active_rpass_mut(pass_id)?.set_pipeline(&pipeline);
        Ok(())
    }

    pub fn rpass_set_bind_group(
        &mut self,
        pass_id: RenderPassId,
        index: u32,
        group_id: Option<BindGroupId>,
        offsets: &[u32],
    ) -> Result<(), GpuError> {
        let group = match group_id {
            Some(id) => Some(
                self.bind_groups
                    .get(&id)
                    .ok_or_else(|| GpuError::validation("Invalid GPUBindGroup"))?
                    .group
                    .clone(),
            ),
            None => None,
        };
        self.active_rpass_mut(pass_id)?
            .set_bind_group(index, group.as_ref(), offsets);
        Ok(())
    }

    pub fn rpass_set_vertex_buffer(
        &mut self,
        pass_id: RenderPassId,
        slot: u32,
        buffer_id: BufferId,
        offset: u64,
        size: Option<u64>,
    ) -> Result<(), GpuError> {
        let rec = self.buffer_rec(buffer_id)?;
        let buf = rec.buffer.clone();
        let end = size.map_or(rec.size, |s| (offset + s).min(rec.size));
        self.active_rpass_mut(pass_id)?
            .set_vertex_buffer(slot, buf.slice(offset.min(end)..end));
        Ok(())
    }

    pub fn rpass_set_index_buffer(
        &mut self,
        pass_id: RenderPassId,
        buffer_id: BufferId,
        format: wgpu::IndexFormat,
        offset: u64,
        size: Option<u64>,
    ) -> Result<(), GpuError> {
        let rec = self.buffer_rec(buffer_id)?;
        let buf = rec.buffer.clone();
        let end = size.map_or(rec.size, |s| (offset + s).min(rec.size));
        self.active_rpass_mut(pass_id)?
            .set_index_buffer(buf.slice(offset.min(end)..end), format);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rpass_set_viewport(
        &mut self,
        pass_id: RenderPassId,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        min_depth: f32,
        max_depth: f32,
    ) -> Result<(), GpuError> {
        self.active_rpass_mut(pass_id)?
            .set_viewport(x, y, w, h, min_depth, max_depth);
        Ok(())
    }

    pub fn rpass_set_scissor_rect(
        &mut self,
        pass_id: RenderPassId,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), GpuError> {
        self.active_rpass_mut(pass_id)?.set_scissor_rect(x, y, w, h);
        Ok(())
    }

    pub fn rpass_set_blend_constant(
        &mut self,
        pass_id: RenderPassId,
        color: wgpu::Color,
    ) -> Result<(), GpuError> {
        self.active_rpass_mut(pass_id)?.set_blend_constant(color);
        Ok(())
    }

    pub fn rpass_set_stencil_reference(
        &mut self,
        pass_id: RenderPassId,
        reference: u32,
    ) -> Result<(), GpuError> {
        self.active_rpass_mut(pass_id)?
            .set_stencil_reference(reference);
        Ok(())
    }

    pub fn rpass_draw(
        &mut self,
        pass_id: RenderPassId,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    ) -> Result<(), GpuError> {
        self.active_rpass_mut(pass_id)?.draw(
            first_vertex..first_vertex + vertex_count,
            first_instance..first_instance + instance_count,
        );
        Ok(())
    }

    pub fn rpass_draw_indexed(
        &mut self,
        pass_id: RenderPassId,
        index_count: u32,
        instance_count: u32,
        first_index: u32,
        base_vertex: i32,
        first_instance: u32,
    ) -> Result<(), GpuError> {
        self.active_rpass_mut(pass_id)?.draw_indexed(
            first_index..first_index + index_count,
            base_vertex,
            first_instance..first_instance + instance_count,
        );
        Ok(())
    }

    pub fn rpass_draw_indirect(
        &mut self,
        pass_id: RenderPassId,
        buffer_id: BufferId,
        offset: u64,
    ) -> Result<(), GpuError> {
        let buf = self.buffer_rec(buffer_id)?.buffer.clone();
        self.active_rpass_mut(pass_id)?.draw_indirect(&buf, offset);
        Ok(())
    }

    pub fn rpass_draw_indexed_indirect(
        &mut self,
        pass_id: RenderPassId,
        buffer_id: BufferId,
        offset: u64,
    ) -> Result<(), GpuError> {
        let buf = self.buffer_rec(buffer_id)?.buffer.clone();
        self.active_rpass_mut(pass_id)?
            .draw_indexed_indirect(&buf, offset);
        Ok(())
    }

    pub fn rpass_end(&mut self, pass_id: RenderPassId) -> Result<(), GpuError> {
        let rec = self
            .render_passes
            .get_mut(&pass_id)
            .ok_or_else(|| GpuError::validation("Invalid GPURenderPassEncoder"))?;
        rec.pass.take();
        Ok(())
    }

    // ─── ComputePass methods ────────────────────────────────────────────────────────────────

    pub fn cpass_set_pipeline(
        &mut self,
        pass_id: ComputePassId,
        pipeline_id: ComputePipelineId,
    ) -> Result<(), GpuError> {
        let pipeline = self
            .compute_pipelines
            .get(&pipeline_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUComputePipeline"))?
            .pipeline
            .clone();
        self.active_cpass_mut(pass_id)?.set_pipeline(&pipeline);
        Ok(())
    }

    pub fn cpass_set_bind_group(
        &mut self,
        pass_id: ComputePassId,
        index: u32,
        group_id: Option<BindGroupId>,
        offsets: &[u32],
    ) -> Result<(), GpuError> {
        let group = match group_id {
            Some(id) => Some(
                self.bind_groups
                    .get(&id)
                    .ok_or_else(|| GpuError::validation("Invalid GPUBindGroup"))?
                    .group
                    .clone(),
            ),
            None => None,
        };
        self.active_cpass_mut(pass_id)?
            .set_bind_group(index, group.as_ref(), offsets);
        Ok(())
    }

    pub fn cpass_dispatch_workgroups(
        &mut self,
        pass_id: ComputePassId,
        x: u32,
        y: u32,
        z: u32,
    ) -> Result<(), GpuError> {
        self.active_cpass_mut(pass_id)?.dispatch_workgroups(x, y, z);
        Ok(())
    }

    pub fn cpass_dispatch_workgroups_indirect(
        &mut self,
        pass_id: ComputePassId,
        buffer_id: BufferId,
        offset: u64,
    ) -> Result<(), GpuError> {
        let buf = self.buffer_rec(buffer_id)?.buffer.clone();
        self.active_cpass_mut(pass_id)?
            .dispatch_workgroups_indirect(&buf, offset);
        Ok(())
    }

    pub fn cpass_end(&mut self, pass_id: ComputePassId) -> Result<(), GpuError> {
        let rec = self
            .compute_passes
            .get_mut(&pass_id)
            .ok_or_else(|| GpuError::validation("Invalid GPUComputePassEncoder"))?;
        rec.pass.take();
        Ok(())
    }

    fn active_encoder_mut(
        &mut self,
        id: CommandEncoderId,
    ) -> Result<&mut wgpu::CommandEncoder, GpuError> {
        self.command_encoders
            .get_mut(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPUCommandEncoder"))?
            .encoder
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPUCommandEncoder already finished"))
    }

    fn active_rpass_mut(
        &mut self,
        id: RenderPassId,
    ) -> Result<&mut wgpu::RenderPass<'static>, GpuError> {
        self.render_passes
            .get_mut(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPURenderPassEncoder"))?
            .pass
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPURenderPassEncoder already ended"))
    }

    fn active_cpass_mut(
        &mut self,
        id: ComputePassId,
    ) -> Result<&mut wgpu::ComputePass<'static>, GpuError> {
        self.compute_passes
            .get_mut(&id)
            .ok_or_else(|| GpuError::validation("Invalid GPUComputePassEncoder"))?
            .pass
            .as_mut()
            .ok_or_else(|| GpuError::validation("GPUComputePassEncoder already ended"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::SurfaceAlpha;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn compute_shader_doubles_storage_buffer_and_reads_back() {
        let mut engine = WebGpuEngine::new();
        let adapter = engine
            .request_adapter(wgpu::PowerPreference::None, false)
            .expect("adapter");
        let device = engine
            .request_device(
                adapter,
                &DeviceRequestDesc {
                    label: "test-dev".into(),
                    required_features: wgpu::Features::empty(),
                    required_limits: None,
                },
            )
            .expect("device");

        let wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> data: array<u32>;
            @compute @workgroup_size(4)
            fn main(@builtin(global_invocation_id) id: vec3<u32>) {
                data[id.x] = data[id.x] * 2u + 1u;
            }
        "#;
        let module = engine
            .create_shader_module(device, "double".into(), wgsl)
            .expect("shader");
        let pipeline = engine
            .create_compute_pipeline(
                device,
                &ComputePipelineDesc {
                    label: "double-pipe".into(),
                    layout: None,
                    module,
                    entry_point: Some("main".into()),
                    constants: Vec::new(),
                },
            )
            .expect("compute pipeline");
        let bgl = engine
            .compute_pipeline_bind_group_layout(pipeline, 0)
            .expect("bgl");

        let storage = engine
            .create_buffer(
                device,
                &BufferDesc {
                    label: "storage".into(),
                    size: 16,
                    usage: wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::COPY_DST
                        | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                },
            )
            .expect("storage");
        let input: [u32; 4] = [1, 5, 10, 42];
        engine
            .queue_write_buffer(device, storage, 0, bytemuck::cast_slice(&input))
            .expect("write");

        let staging = engine
            .create_buffer(
                device,
                &BufferDesc {
                    label: "staging".into(),
                    size: 16,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
            )
            .expect("staging");
        let bg = engine
            .create_bind_group(
                device,
                &BindGroupDesc {
                    label: "bg".into(),
                    layout: bgl,
                    entries: vec![BindGroupEntryDesc {
                        binding: 0,
                        resource: BindGroupResourceDesc::Buffer {
                            buffer: storage,
                            offset: 0,
                            size: None,
                        },
                    }],
                },
            )
            .expect("bg");

        let enc = engine
            .create_command_encoder(device, "enc".into())
            .expect("enc");
        let pass = engine
            .begin_compute_pass(enc, "cpass".into())
            .expect("cpass");
        engine.cpass_set_pipeline(pass, pipeline).expect("set pipe");
        engine
            .cpass_set_bind_group(pass, 0, Some(bg), &[])
            .expect("set bg");
        engine
            .cpass_dispatch_workgroups(pass, 1, 1, 1)
            .expect("dispatch");
        engine.cpass_end(pass).expect("end");
        engine
            .encoder_copy_buffer_to_buffer(enc, storage, 0, staging, 0, 16)
            .expect("copy");
        let cb = engine
            .finish_command_encoder(enc, "cb".into())
            .expect("finish");
        engine.queue_submit(device, &[cb]).expect("submit");

        engine
            .map_buffer(staging, BufferMapAccess::Read, 0, None)
            .expect("map");
        let (_, bytes) = engine.read_mapped_range(staging, 0, None).expect("read");
        engine.unmap_buffer(staging, &[]).expect("unmap");
        let out: &[u32] = bytemuck::cast_slice(&bytes);
        assert_eq!(out, &[3, 11, 21, 85]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn render_pipeline_draws_fullscreen_triangle_to_canvas_context() {
        let mut engine = WebGpuEngine::new();
        let adapter = engine
            .request_adapter(wgpu::PowerPreference::None, false)
            .expect("adapter");
        let device = engine
            .request_device(
                adapter,
                &DeviceRequestDesc {
                    label: String::new(),
                    required_features: wgpu::Features::empty(),
                    required_limits: None,
                },
            )
            .expect("device");

        let ctx = 1;
        engine.register_canvas(ctx, 8, 8);
        engine
            .configure_canvas(
                ctx,
                device,
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
                SurfaceAlpha::Opaque,
            )
            .expect("configure");

        let wgsl = r#"
            @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                var pos = array<vec2<f32>, 3>(
                    vec2<f32>(-1.0, -1.0),
                    vec2<f32>( 3.0, -1.0),
                    vec2<f32>(-1.0,  3.0)
                );
                return vec4<f32>(pos[i], 0.0, 1.0);
            }
            @fragment fn fs() -> @location(0) vec4<f32> {
                return vec4<f32>(0.0, 1.0, 0.5, 1.0);
            }
        "#;
        let module = engine
            .create_shader_module(device, "tri".into(), wgsl)
            .expect("shader");
        let pipeline = engine
            .create_render_pipeline(
                device,
                &RenderPipelineDesc {
                    label: "tri".into(),
                    layout: None,
                    vertex_module: module,
                    vertex_entry_point: Some("vs".into()),
                    vertex_constants: Vec::new(),
                    vertex_buffers: Vec::new(),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(FragmentStateDesc {
                        module,
                        entry_point: Some("fs".into()),
                        constants: Vec::new(),
                        targets: vec![Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                },
            )
            .expect("pipeline");

        let tex = engine.get_current_texture(ctx).expect("current texture");
        let view = engine
            .create_texture_view(tex, &TextureViewDesc::default())
            .expect("view");
        let enc = engine
            .create_command_encoder(device, String::new())
            .expect("enc");
        let pass = engine
            .begin_render_pass(
                enc,
                &RenderPassDesc {
                    label: String::new(),
                    color_attachments: vec![Some(ColorAttachmentDesc {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        load_op: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store_op: wgpu::StoreOp::Store,
                    })],
                    depth_stencil_attachment: None,
                },
            )
            .expect("rpass");
        engine.rpass_set_pipeline(pass, pipeline).expect("pipe");
        engine.rpass_draw(pass, 3, 1, 0, 0).expect("draw");
        engine.rpass_end(pass).expect("end");
        let cb = engine
            .finish_command_encoder(enc, String::new())
            .expect("finish");
        engine.queue_submit(device, &[cb]).expect("submit");

        let committed = engine.commit_dirty_canvases();
        assert_eq!(committed.len(), 1);
        let (id, w, h, pixels) = &committed[0];
        assert_eq!((*id, *w, *h), (ctx, 8, 8));
        // Center pixel (4, 4) must be green-cyan (0, 255, 128, 255).
        let at = (4 * 8 + 4) * 4;
        assert_eq!(pixels[at], 0);
        assert_eq!(pixels[at + 1], 255);
        assert!((127..=128).contains(&pixels[at + 2]));
        assert_eq!(pixels[at + 3], 255);
        // Second commit with no new draws is a no-op (zero readback).
        assert!(engine.commit_dirty_canvases().is_empty());
    }
}
