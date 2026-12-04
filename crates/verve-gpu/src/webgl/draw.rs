//! WebGL 1/2 deferred render pass batching, pipeline & bind-group caching, dynamic uniform
//! pooling, and `readPixels`.

use std::num::NonZeroU64;
use std::sync::{Arc, mpsc};

use crate::GpuError;
use crate::glsl::{GlType, ProgramReflection, SamplerKind};
use crate::surface::align_row_bytes;

use super::WebGlContext;
use super::batch::{
    Bg0Key, Bg1Key, MAX_BATCHED_DRAWS, PendingPass, RecordedDraw, RecordedDrawCmd,
    replay_recorded_draws,
};
use super::constants as gl;
use super::state::*;

struct TargetMeta {
    color_formats: Vec<Option<wgpu::TextureFormat>>,
    depth_format: Option<wgpu::TextureFormat>,
    width: u32,
    height: u32,
    is_fbo: bool,
}

struct ResolvedTargets {
    color_views: Vec<Option<wgpu::TextureView>>,
    depth_view: Option<wgpu::TextureView>,
    depth_format: Option<wgpu::TextureFormat>,
}

impl WebGlContext {
    /// Returns whether any unsubmitted draws are queued in the current deferred pass.
    pub fn has_pending_draws(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| !p.draws.is_empty())
    }

    /// Flushes queued work only if draws have been recorded (clears without draws stay batched).
    pub fn flush_pending_if_draws(&mut self) {
        if self.has_pending_draws() {
            self.flush_pending();
        }
    }

    /// Encodes and submits the currently buffered clear/draw batch in one `queue.submit`.
    pub fn flush_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        self.uniform_pool.upload_and_reset(&self.gpu.queue);
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("webgl-batch"),
            });
        self.encode_pending_pass(&mut encoder, &pending);
        self.gpu.queue.submit(Some(encoder.finish()));
    }

    /// Coalesces any pending render pass and the default surface readback copy into a single
    /// `CommandEncoder` and a single `queue.submit`.
    pub(crate) fn flush_pending_with_readback(
        &mut self,
    ) -> Result<Option<(u32, u32, Vec<u8>)>, GpuError> {
        let pending = self.pending.take().filter(|p| !p.is_empty());
        if pending.is_some() {
            self.uniform_pool.upload_and_reset(&self.gpu.queue);
        }
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("webgl-frame-readback"),
            });
        if let Some(p) = &pending {
            self.encode_pending_pass(&mut encoder, p);
        }
        let ticket = self
            .surface
            .encode_readback_copy(&self.gpu.device, &mut encoder)?;
        if pending.is_none() && ticket.is_none() {
            return Ok(None);
        }
        self.gpu.queue.submit(Some(encoder.finish()));
        let Some(ticket) = ticket else {
            return Ok(None);
        };
        let (w, h) = (ticket.width, ticket.height);
        let pixels = self
            .surface
            .finish_readback(&self.gpu.device, ticket, false)?;
        self.surface.clear_dirty();
        Ok(Some((w, h, pixels)))
    }

    fn encode_pending_pass(&mut self, encoder: &mut wgpu::CommandEncoder, pending: &PendingPass) {
        let Some(targets) = self.resolve_draw_targets_for(pending.target_fbo) else {
            return;
        };
        let color_atts: Vec<Option<wgpu::RenderPassColorAttachment<'_>>> = targets
            .color_views
            .iter()
            .map(|v| {
                v.as_ref().map(|view| wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: match pending.clear_color {
                            Some(c) => wgpu::LoadOp::Clear(c),
                            None => wgpu::LoadOp::Load,
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })
            })
            .collect();
        let depth_att = targets.depth_view.as_ref().map(|view| {
            let has_stencil = matches!(
                targets.depth_format,
                Some(
                    wgpu::TextureFormat::Depth24PlusStencil8
                        | wgpu::TextureFormat::Depth32FloatStencil8
                        | wgpu::TextureFormat::Stencil8
                )
            );
            wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(wgpu::Operations {
                    load: match pending.clear_depth {
                        Some(d) => wgpu::LoadOp::Clear(d),
                        None => wgpu::LoadOp::Load,
                    },
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: has_stencil.then_some(wgpu::Operations {
                    load: match pending.clear_stencil {
                        Some(s) => wgpu::LoadOp::Clear(s),
                        None => wgpu::LoadOp::Load,
                    },
                    store: wgpu::StoreOp::Store,
                }),
            }
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("webgl-batched-pass"),
            color_attachments: &color_atts,
            depth_stencil_attachment: depth_att,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        replay_recorded_draws(&mut pass, &pending.draws);
    }

    /// Clears the bound framebuffer's color, depth, and/or stencil attachments (batched into the
    /// upcoming render pass's `LoadOp::Clear` whenever possible).
    pub fn clear(&mut self, mask: u32) {
        let clear_color = (mask & gl::COLOR_BUFFER_BIT) != 0;
        let clear_depth = (mask & gl::DEPTH_BUFFER_BIT) != 0;
        let clear_stencil = (mask & gl::STENCIL_BUFFER_BIT) != 0;
        if !clear_color && !clear_depth && !clear_stencil {
            return;
        }
        let target_fbo = self.state.draw_fbo;
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.target_fbo != target_fbo || !p.draws.is_empty())
        {
            self.flush_pending();
        }
        let Some(meta) = self.resolve_target_meta(target_fbo) else {
            return;
        };
        let pending = self
            .pending
            .get_or_insert_with(|| PendingPass::new(target_fbo, meta.is_fbo));
        if clear_color {
            pending.clear_color = Some(wgpu::Color {
                r: f64::from(self.state.clear_color[0]),
                g: f64::from(self.state.clear_color[1]),
                b: f64::from(self.state.clear_color[2]),
                a: f64::from(self.state.clear_color[3]),
            });
        }
        if clear_depth {
            pending.clear_depth = Some(self.state.clear_depth.clamp(0.0, 1.0));
        }
        if clear_stencil {
            pending.clear_stencil = Some(self.state.clear_stencil as u32);
        }
        if !meta.is_fbo {
            self.surface.mark_dirty();
        }
    }

    /// Executes `gl.drawArrays` / `gl.drawArraysInstanced`.
    pub fn draw_arrays_instanced(
        &mut self,
        mode: u32,
        first: i32,
        count: i32,
        instance_count: i32,
    ) {
        if count <= 0 || instance_count <= 0 || first < 0 {
            return;
        }
        // Emulate TRIANGLE_FAN and LINE_LOOP via synthesized index buffers.
        if mode == gl::TRIANGLE_FAN || mode == gl::LINE_LOOP {
            let indices = synthesize_array_indices(mode, first as u32, count as u32);
            if indices.is_empty() {
                return;
            }
            let emulated_mode = if mode == gl::TRIANGLE_FAN {
                gl::TRIANGLES
            } else {
                gl::LINE_STRIP
            };
            self.draw_with_temp_indices(emulated_mode, &indices, instance_count as u32);
            return;
        }
        self.execute_draw(
            mode,
            DrawKind::Arrays {
                first: first as u32,
                count: count as u32,
            },
            instance_count as u32,
        );
    }

    /// Executes `gl.drawElements` / `gl.drawElementsInstanced`.
    pub fn draw_elements_instanced(
        &mut self,
        mode: u32,
        count: i32,
        index_type: u32,
        offset: i64,
        instance_count: i32,
    ) {
        if count <= 0 || instance_count <= 0 || offset < 0 {
            return;
        }
        let ebo_id = self
            .vaos
            .get(&self.state.current_vao)
            .map_or(0, |v| v.element_buffer);
        if ebo_id == 0 {
            self.set_error(gl::INVALID_OPERATION);
            return;
        }
        let needs_synth =
            mode == gl::TRIANGLE_FAN || mode == gl::LINE_LOOP || index_type == gl::UNSIGNED_BYTE;
        if needs_synth {
            let Some(cpu) = self.buffers.get(&ebo_id).map(|b| b.cpu_data.as_slice()) else {
                return;
            };
            let raw_u32 = decode_indices_u32(cpu, index_type, offset as usize, count as usize);
            let final_indices = if mode == gl::TRIANGLE_FAN {
                expand_fan_indices(&raw_u32)
            } else if mode == gl::LINE_LOOP {
                expand_loop_indices(&raw_u32)
            } else {
                raw_u32
            };
            if final_indices.is_empty() {
                return;
            }
            let emu_mode = match mode {
                gl::TRIANGLE_FAN => gl::TRIANGLES,
                gl::LINE_LOOP => gl::LINE_STRIP,
                other => other,
            };
            self.draw_with_temp_indices(emu_mode, &final_indices, instance_count as u32);
            return;
        }
        let wgpu_fmt = match index_type {
            gl::UNSIGNED_SHORT => wgpu::IndexFormat::Uint16,
            gl::UNSIGNED_INT => wgpu::IndexFormat::Uint32,
            _ => {
                self.set_error(gl::INVALID_ENUM);
                return;
            }
        };
        self.execute_draw(
            mode,
            DrawKind::Indexed {
                ebo_id,
                format: wgpu_fmt,
                byte_offset: offset as u64,
                count: count as u32,
            },
            instance_count as u32,
        );
    }

    fn draw_with_temp_indices(&mut self, mode: u32, indices: &[u32], instance_count: u32) {
        let bytes: &[u8] = bytemuck::cast_slice(indices);
        let buf = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("webgl-temp-index"),
            size: (bytes.len() as u64).max(16),
            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.gpu.queue.write_buffer(&buf, 0, bytes);
        self.execute_draw(
            mode,
            DrawKind::TempIndexed {
                buffer: buf,
                count: indices.len() as u32,
            },
            instance_count,
        );
    }

    fn execute_draw(&mut self, mode: u32, kind: DrawKind, instance_count: u32) {
        let prog_id = self.state.current_program;
        if prog_id == 0 {
            return;
        }
        let Some(topology) = gl_topology(mode) else {
            self.set_error(gl::INVALID_ENUM);
            return;
        };
        let target_fbo = self.state.draw_fbo;
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.target_fbo != target_fbo || p.draws.len() >= MAX_BATCHED_DRAWS)
        {
            self.flush_pending();
        }
        let Some(meta) = self.resolve_target_meta(target_fbo) else {
            return;
        };
        let Some((prog_gen, binding_size, refl)) = self
            .programs
            .get(&prog_id)
            .filter(|p| p.linked)
            .and_then(|p| {
                p.reflection
                    .as_ref()
                    .map(|r| (p.generation, p.default_uniform_binding_size, Arc::clone(r)))
            })
        else {
            return;
        };

        // Stage this draw's uniform snapshot into the persistent dynamic uniform ring buffer.
        let uniform_offset = self.stage_draw_uniform(prog_id, binding_size, &meta);

        // Resolve vertex buffer bindings & pipeline vertex layout (O(1) for clean buffers).
        let (slot_keys, vbufs) = self.prepare_vertex_buffers(&refl);
        let strip_index_format = match (&kind, topology) {
            (
                DrawKind::Indexed { format, .. },
                wgpu::PrimitiveTopology::LineStrip | wgpu::PrimitiveTopology::TriangleStrip,
            ) => Some(*format),
            (
                DrawKind::TempIndexed { .. },
                wgpu::PrimitiveTopology::LineStrip | wgpu::PrimitiveTopology::TriangleStrip,
            ) => Some(wgpu::IndexFormat::Uint32),
            _ => None,
        };
        let key = self.build_pipeline_key(
            prog_id,
            prog_gen,
            topology,
            strip_index_format,
            slot_keys,
            &meta,
        );
        let Some(pipeline) = self.get_or_create_pipeline(&key, &refl) else {
            return;
        };

        let Some(bg0) = self.get_or_create_bg0(prog_id, prog_gen, binding_size, &refl) else {
            return;
        };
        let bg1 = self.get_or_create_bg1(prog_id, prog_gen, &refl);

        let cmd = match kind {
            DrawKind::Arrays { first, count } => RecordedDrawCmd::Arrays { first, count },
            DrawKind::Indexed {
                ebo_id,
                format,
                byte_offset,
                count,
            } => {
                let Some(rec) = self.buffers.get_mut(&ebo_id) else {
                    return;
                };
                rec.sync_gpu(&self.gpu.device, &self.gpu.queue);
                let Some(buffer) = rec.gpu_buffer.clone() else {
                    return;
                };
                RecordedDrawCmd::Indexed {
                    buffer,
                    format,
                    byte_offset,
                    count,
                }
            }
            DrawKind::TempIndexed { buffer, count } => RecordedDrawCmd::Indexed {
                buffer,
                format: wgpu::IndexFormat::Uint32,
                byte_offset: 0,
                count,
            },
        };

        let (viewport, scissor) = self.snapshot_viewport_scissor(&meta);
        let draw = RecordedDraw {
            pipeline,
            bg0,
            uniform_offset,
            bg1,
            vbufs,
            cmd,
            instance_count,
            viewport,
            scissor,
            blend_color: self.state.blend_color,
            stencil_ref: self.state.stencil_func_front.1 as u32,
        };
        let pending = self
            .pending
            .get_or_insert_with(|| PendingPass::new(target_fbo, meta.is_fbo));
        pending.draws.push(draw);
        if !meta.is_fbo {
            self.surface.mark_dirty();
        }
    }

    fn stage_draw_uniform(&mut self, prog_id: u32, binding_size: u64, meta: &TargetMeta) -> u32 {
        let flip_y: f32 = if meta.is_fbo { -1.0 } else { 1.0 };
        let sys_hdr_f32: [f32; 4] = [
            flip_y,
            meta.height as f32,
            self.state.depth_range[0],
            self.state.depth_range[1],
        ];
        let mut sys_hdr = [0u8; 16];
        sys_hdr.copy_from_slice(bytemuck::cast_slice(&sys_hdr_f32));

        let fits = self.programs.get(&prog_id).and_then(|p| {
            self.uniform_pool
                .try_alloc(&sys_hdr, &p.uniform_bytes, binding_size)
        });
        if let Some(offset) = fits {
            return offset;
        }
        // Pool filled up for this batch: flush pending draws, grow if needed, and retry.
        self.flush_pending();
        if self
            .uniform_pool
            .ensure_capacity(&self.gpu.device, binding_size)
        {
            self.bg0_cache.clear();
        }
        self.programs
            .get(&prog_id)
            .and_then(|p| {
                self.uniform_pool
                    .try_alloc(&sys_hdr, &p.uniform_bytes, binding_size)
            })
            .unwrap_or(0)
    }

    fn snapshot_viewport_scissor(&self, meta: &TargetMeta) -> (Option<[f32; 6]>, [u32; 4]) {
        let [vx, vy, vw, vh] = self.state.viewport;
        let tw = meta.width as f32;
        let th = meta.height as f32;
        let viewport = if tw > 0.0 && th > 0.0 && vw > 0 && vh > 0 {
            let x = (vx as f32).clamp(0.0, tw - 1.0);
            let raw_y = if meta.is_fbo {
                vy as f32
            } else {
                th - (vy + vh) as f32
            };
            let y = raw_y.clamp(0.0, th - 1.0);
            let w = (vw as f32).min(tw - x).max(1.0);
            let h = (vh as f32).min(th - y).max(1.0);
            Some([
                x,
                y,
                w,
                h,
                self.state.depth_range[0].clamp(0.0, 1.0),
                self.state.depth_range[1].clamp(0.0, 1.0),
            ])
        } else {
            None
        };
        let scissor = if self.state.scissor_test {
            let [sx, sy, sw, sh] = self.state.scissor;
            let raw_y = if meta.is_fbo {
                sy
            } else {
                meta.height as i32 - (sy + sh)
            };
            let x = sx.clamp(0, meta.width as i32) as u32;
            let y = raw_y.clamp(0, meta.height as i32) as u32;
            let w = sw.max(0).min(meta.width as i32 - x as i32) as u32;
            let h = sh.max(0).min(meta.height as i32 - y as i32) as u32;
            [x, y, w, h]
        } else {
            [0, 0, meta.width, meta.height]
        };
        (viewport, scissor)
    }

    fn prepare_vertex_buffers(
        &mut self,
        refl: &ProgramReflection,
    ) -> (Vec<AttribSlotKey>, Vec<(wgpu::Buffer, u64)>) {
        let vao_attribs = self
            .vaos
            .get(&self.state.current_vao)
            .map(|v| v.attribs)
            .unwrap_or([VertexAttribState::default(); MAX_VERTEX_ATTRIBS]);
        let mut keys = Vec::with_capacity(refl.attribs.len());
        let mut bindings = Vec::with_capacity(refl.attribs.len());
        for attrib in &refl.attribs {
            let slots = attrib.ty.location_slots();
            for sub in 0..slots {
                let loc = attrib.location + sub;
                if (loc as usize) >= MAX_VERTEX_ATTRIBS {
                    continue;
                }
                let st = vao_attribs[loc as usize];
                let step_mode = if st.divisor > 0 {
                    wgpu::VertexStepMode::Instance
                } else {
                    wgpu::VertexStepMode::Vertex
                };
                if st.enabled
                    && st.buffer != 0
                    && let Some((fmt, elem_bytes)) =
                        gl_vertex_format(st.size, st.gl_type, st.normalized, st.integer)
                    && let Some(buf_rec) = self.buffers.get_mut(&st.buffer)
                {
                    buf_rec.sync_gpu(&self.gpu.device, &self.gpu.queue);
                    if let Some(gpu_buf) = buf_rec.gpu_buffer.clone() {
                        let stride = if st.stride == 0 {
                            u64::from(elem_bytes)
                        } else {
                            u64::from(st.stride)
                        };
                        keys.push(AttribSlotKey {
                            location: loc,
                            format: fmt,
                            stride,
                            step_mode,
                        });
                        bindings.push((gpu_buf, st.offset));
                        continue;
                    }
                }
                // Reuse the persistent generic attribute buffer for disabled/unbacked attributes.
                if self.generic_attribs_dirty {
                    self.gpu.queue.write_buffer(
                        &self.generic_attrib_buf,
                        0,
                        bytemuck::cast_slice(&self.state.generic_attribs),
                    );
                    self.generic_attribs_dirty = false;
                }
                let fmt = match &attrib.ty {
                    GlType::Scalar(_) => wgpu::VertexFormat::Float32,
                    GlType::Vec(_, 2) => wgpu::VertexFormat::Float32x2,
                    GlType::Vec(_, 3) => wgpu::VertexFormat::Float32x3,
                    _ => wgpu::VertexFormat::Float32x4,
                };
                keys.push(AttribSlotKey {
                    location: loc,
                    format: fmt,
                    stride: 0,
                    step_mode: wgpu::VertexStepMode::Instance,
                });
                bindings.push((self.generic_attrib_buf.clone(), u64::from(loc) * 16));
            }
        }
        (keys, bindings)
    }

    fn build_pipeline_key(
        &self,
        program_id: u32,
        program_gen: u64,
        topology: wgpu::PrimitiveTopology,
        strip_index_format: Option<wgpu::IndexFormat>,
        attribs: Vec<AttribSlotKey>,
        meta: &TargetMeta,
    ) -> PipelineKey {
        let blend = self.state.blend.then_some((
            self.state.blend_eq_rgb,
            self.state.blend_src_rgb,
            self.state.blend_dst_rgb,
            self.state.blend_eq_alpha,
            self.state.blend_src_alpha,
            self.state.blend_dst_alpha,
        ));
        let cm = &self.state.color_mask;
        let color_mask = (u8::from(cm[0]))
            | (u8::from(cm[1]) << 1)
            | (u8::from(cm[2]) << 2)
            | (u8::from(cm[3]) << 3);
        let cull_mode = if self.state.cull_face {
            match self.state.cull_face_mode {
                gl::FRONT => Some(wgpu::Face::Front),
                gl::BACK => Some(wgpu::Face::Back),
                _ => Some(wgpu::Face::Back),
            }
        } else {
            None
        };
        let front_face = if self.state.front_face == gl::CW {
            wgpu::FrontFace::Cw
        } else {
            wgpu::FrontFace::Ccw
        };
        PipelineKey {
            program_id,
            program_gen,
            topology,
            strip_index_format,
            attribs,
            color_formats: meta.color_formats.clone(),
            depth_format: meta.depth_format,
            blend,
            color_mask,
            depth_test: self.state.depth_test,
            depth_mask: self.state.depth_mask,
            depth_func: self.state.depth_func,
            stencil_test: self.state.stencil_test,
            cull_mode,
            front_face,
            flip_winding: meta.is_fbo,
        }
    }

    fn get_or_create_pipeline(
        &mut self,
        key: &PipelineKey,
        refl: &ProgramReflection,
    ) -> Option<Arc<wgpu::RenderPipeline>> {
        if let Some(cached) = self.pipelines.get(key) {
            return Some(Arc::clone(cached));
        }
        let prog = self.programs.get(&key.program_id)?;
        let vs_mod = prog.vs_module.as_ref()?;
        let fs_mod = prog.fs_module.as_ref()?;
        let layout = prog.pipeline_layout.as_ref()?;

        let single_attrs: Vec<[wgpu::VertexAttribute; 1]> = key
            .attribs
            .iter()
            .map(|a| {
                [wgpu::VertexAttribute {
                    format: a.format,
                    offset: 0,
                    shader_location: a.location,
                }]
            })
            .collect();
        let vbufs: Vec<wgpu::VertexBufferLayout<'_>> = key
            .attribs
            .iter()
            .zip(&single_attrs)
            .map(|(a, attr)| wgpu::VertexBufferLayout {
                array_stride: a.stride,
                step_mode: a.step_mode,
                attributes: attr,
            })
            .collect();

        let blend_state =
            key.blend.map(
                |(eq_c, src_c, dst_c, eq_a, src_a, dst_a)| wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: gl_blend_factor(src_c),
                        dst_factor: gl_blend_factor(dst_c),
                        operation: gl_blend_op(eq_c),
                    },
                    alpha: wgpu::BlendComponent {
                        src_factor: gl_blend_factor(src_a),
                        dst_factor: gl_blend_factor(dst_a),
                        operation: gl_blend_op(eq_a),
                    },
                },
            );
        let write_mask = wgpu::ColorWrites::from_bits_truncate(u32::from(key.color_mask));
        let num_outputs = refl.frag_outputs.len().max(1);
        let mut color_targets = Vec::with_capacity(num_outputs);
        for i in 0..num_outputs {
            let target =
                key.color_formats
                    .get(i)
                    .and_then(|f| *f)
                    .map(|format| wgpu::ColorTargetState {
                        format,
                        blend: blend_state,
                        write_mask,
                    });
            color_targets.push(target);
        }

        let depth_stencil = key.depth_format.map(|format| {
            let stencil_face = |func: u32, ops: (u32, u32, u32)| wgpu::StencilFaceState {
                compare: if key.stencil_test {
                    gl_compare(func)
                } else {
                    wgpu::CompareFunction::Always
                },
                fail_op: gl_stencil_op(ops.0),
                depth_fail_op: gl_stencil_op(ops.1),
                pass_op: gl_stencil_op(ops.2),
            };
            wgpu::DepthStencilState {
                format,
                depth_write_enabled: Some(key.depth_test && key.depth_mask),
                depth_compare: Some(if key.depth_test {
                    gl_compare(key.depth_func)
                } else {
                    wgpu::CompareFunction::Always
                }),
                stencil: wgpu::StencilState {
                    front: stencil_face(
                        self.state.stencil_func_front.0,
                        self.state.stencil_op_front,
                    ),
                    back: stencil_face(self.state.stencil_func_back.0, self.state.stencil_op_back),
                    read_mask: self.state.stencil_func_front.2,
                    write_mask: self.state.stencil_write_mask_front,
                },
                bias: if self.state.polygon_offset_fill {
                    wgpu::DepthBiasState {
                        constant: self.state.polygon_offset_units as i32,
                        slope_scale: self.state.polygon_offset_factor,
                        clamp: 0.0,
                    }
                } else {
                    wgpu::DepthBiasState::default()
                },
            }
        });

        let front_face = if key.flip_winding {
            match key.front_face {
                wgpu::FrontFace::Ccw => wgpu::FrontFace::Cw,
                wgpu::FrontFace::Cw => wgpu::FrontFace::Ccw,
            }
        } else {
            key.front_face
        };
        let pipeline = self
            .gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("webgl-pipeline"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: vs_mod,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &vbufs,
                },
                primitive: wgpu::PrimitiveState {
                    topology: key.topology,
                    strip_index_format: key.strip_index_format,
                    front_face,
                    cull_mode: key.cull_mode,
                    unclipped_depth: false,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    conservative: false,
                },
                depth_stencil,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: fs_mod,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &color_targets,
                }),
                multiview_mask: None,
                cache: None,
            });
        let arc = Arc::new(pipeline);
        if self.pipelines.len() > 256 {
            self.pipelines.clear();
        }
        self.pipelines.insert(key.clone(), Arc::clone(&arc));
        Some(arc)
    }

    fn get_or_create_bg0(
        &mut self,
        prog_id: u32,
        prog_gen: u64,
        binding_size: u64,
        refl: &ProgramReflection,
    ) -> Option<Arc<wgpu::BindGroup>> {
        let pool_gen = self.uniform_pool.generation;
        let sampler_units = self.programs.get(&prog_id)?.sampler_units.clone();
        let mut sampler_keys = Vec::with_capacity(refl.samplers.len());
        for (idx, sinfo) in refl.samplers.iter().enumerate() {
            let unit = sampler_units.get(idx).copied().unwrap_or(0) as usize;
            sampler_keys.push(self.sampler_unit_key(unit, sinfo.kind));
        }
        let key = Bg0Key {
            program_id: prog_id,
            program_gen: prog_gen,
            pool_gen,
            samplers: sampler_keys,
        };
        if let Some(cached) = self.bg0_cache.get(&key) {
            return Some(Arc::clone(cached));
        }

        let mut resolved_tex: Vec<(wgpu::TextureView, wgpu::Sampler)> =
            Vec::with_capacity(refl.samplers.len());
        for (idx, sinfo) in refl.samplers.iter().enumerate() {
            let unit = sampler_units.get(idx).copied().unwrap_or(0) as usize;
            resolved_tex.push(self.resolve_sampler_unit(unit, sinfo.kind));
        }
        let bgl0 = self.programs.get(&prog_id)?.bgl0.as_ref()?;
        let mut entries = Vec::with_capacity(1 + refl.samplers.len() * 2);
        entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &self.uniform_pool.gpu_buffer,
                offset: 0,
                size: NonZeroU64::new(binding_size),
            }),
        });
        for (sinfo, (view, sampler)) in refl.samplers.iter().zip(&resolved_tex) {
            entries.push(wgpu::BindGroupEntry {
                binding: sinfo.tex_binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: sinfo.smp_binding,
                resource: wgpu::BindingResource::Sampler(sampler),
            });
        }
        let bg = Arc::new(
            self.gpu
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("webgl-bg0"),
                    layout: bgl0,
                    entries: &entries,
                }),
        );
        if self.bg0_cache.len() > 256 {
            self.bg0_cache.clear();
        }
        self.bg0_cache.insert(key, Arc::clone(&bg));
        Some(bg)
    }

    fn sampler_unit_key(&self, unit: usize, kind: SamplerKind) -> (u32, u64, u32, u64) {
        let tex_id = if unit < MAX_TEXTURE_UNITS {
            match kind {
                SamplerKind::Cube
                | SamplerKind::CubeShadow
                | SamplerKind::ICube
                | SamplerKind::UCube => self.state.tex_cube[unit],
                SamplerKind::D3 | SamplerKind::I3D | SamplerKind::U3D => self.state.tex_3d[unit],
                SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray => {
                    self.state.tex_2d_array[unit]
                }
                _ => self.state.tex_2d[unit],
            }
        } else {
            0
        };
        let (eff_tex, tex_gen) = if tex_id != 0
            && let Some(t) = self.textures.get(&tex_id)
            && t.view.is_some()
        {
            (tex_id, t.generation)
        } else {
            (0, 0)
        };
        let smp_id = if unit < MAX_TEXTURE_UNITS {
            self.state.sampler_units[unit]
        } else {
            0
        };
        let (eff_smp, smp_gen) = if smp_id != 0
            && let Some(s) = self.samplers.get(&smp_id)
        {
            (smp_id, s.generation)
        } else {
            (0, 0)
        };
        (eff_tex, tex_gen, eff_smp, smp_gen)
    }

    fn get_or_create_bg1(
        &mut self,
        prog_id: u32,
        prog_gen: u64,
        refl: &ProgramReflection,
    ) -> Option<Arc<wgpu::BindGroup>> {
        if refl.uniform_blocks.is_empty() {
            return None;
        }
        let ubo_bindings = self.programs.get(&prog_id)?.ubo_bindings.clone();
        let mut ubo_keys = Vec::with_capacity(refl.uniform_blocks.len());
        let mut resolved_bufs: Vec<(wgpu::Buffer, u64, Option<NonZeroU64>)> =
            Vec::with_capacity(refl.uniform_blocks.len());
        for (idx, blk) in refl.uniform_blocks.iter().enumerate() {
            let slot = ubo_bindings.get(idx).copied().unwrap_or(0) as usize;
            let binding = self
                .state
                .ubo_bindings
                .get(slot)
                .copied()
                .unwrap_or_default();
            if binding.buffer != 0
                && let Some(rec) = self.buffers.get_mut(&binding.buffer)
            {
                rec.sync_gpu(&self.gpu.device, &self.gpu.queue);
                if let Some(buf) = rec.gpu_buffer.clone() {
                    let sz = (binding.size > 0)
                        .then(|| NonZeroU64::new(binding.size))
                        .flatten();
                    ubo_keys.push((binding.buffer, rec.generation, binding.offset, sz));
                    resolved_bufs.push((buf, binding.offset, sz));
                    continue;
                }
            }
            ubo_keys.push((0, u64::from(blk.byte_size), 0, None));
            let dummy = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("webgl-dummy-ubo"),
                size: u64::from(blk.byte_size).max(16),
                usage: wgpu::BufferUsages::UNIFORM,
                mapped_at_creation: false,
            });
            resolved_bufs.push((dummy, 0, None));
        }
        let key = Bg1Key {
            program_id: prog_id,
            program_gen: prog_gen,
            ubos: ubo_keys,
        };
        if let Some(cached) = self.bg1_cache.get(&key) {
            return Some(Arc::clone(cached));
        }
        let bgl1 = self.programs.get(&prog_id)?.bgl1.as_ref()?;
        let entries: Vec<wgpu::BindGroupEntry<'_>> = refl
            .uniform_blocks
            .iter()
            .zip(&resolved_bufs)
            .map(|(blk, (buf, off, sz))| wgpu::BindGroupEntry {
                binding: blk.binding,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: buf,
                    offset: *off,
                    size: *sz,
                }),
            })
            .collect();
        let bg = Arc::new(
            self.gpu
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("webgl-bg1"),
                    layout: bgl1,
                    entries: &entries,
                }),
        );
        if self.bg1_cache.len() > 256 {
            self.bg1_cache.clear();
        }
        self.bg1_cache.insert(key, Arc::clone(&bg));
        Some(bg)
    }

    fn resolve_sampler_unit(
        &mut self,
        unit: usize,
        kind: SamplerKind,
    ) -> (wgpu::TextureView, wgpu::Sampler) {
        let tex_id = if unit < MAX_TEXTURE_UNITS {
            match kind {
                SamplerKind::Cube
                | SamplerKind::CubeShadow
                | SamplerKind::ICube
                | SamplerKind::UCube => self.state.tex_cube[unit],
                SamplerKind::D3 | SamplerKind::I3D | SamplerKind::U3D => self.state.tex_3d[unit],
                SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray => {
                    self.state.tex_2d_array[unit]
                }
                _ => self.state.tex_2d[unit],
            }
        } else {
            0
        };
        let sampler_obj = if unit < MAX_TEXTURE_UNITS {
            self.state.sampler_units[unit]
        } else {
            0
        };
        let device = self.gpu.device.clone();
        let override_sampler = if sampler_obj != 0 {
            self.samplers.get_mut(&sampler_obj).map(|s| {
                if s.sampler.is_none() {
                    s.sampler = Some(s.params.build_wgpu(&device, true));
                }
                s.sampler.as_ref().expect("sampler built").clone()
            })
        } else {
            None
        };
        if tex_id != 0
            && let Some(tex) = self.textures.get_mut(&tex_id)
            && let Some(view) = tex.view.clone()
        {
            let smp = override_sampler.unwrap_or_else(|| tex.ensure_sampler(&device).clone());
            return (view, smp);
        }
        // Return fallback 1×1 black texture matching the expected sampler view dimension.
        let view = match kind {
            SamplerKind::Cube | SamplerKind::ICube | SamplerKind::UCube => {
                self.fallback_cube_view.clone()
            }
            SamplerKind::D3 | SamplerKind::I3D | SamplerKind::U3D => self.fallback_3d_view.clone(),
            SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray => {
                self.fallback_2d_array_view.clone()
            }
            SamplerKind::D2Shadow => self.fallback_depth_view.clone(),
            _ => self.fallback_2d_view.clone(),
        };
        let smp = if kind.is_shadow() {
            self.fallback_cmp_sampler.clone()
        } else {
            override_sampler.unwrap_or_else(|| self.fallback_sampler.clone())
        };
        (view, smp)
    }

    fn resolve_target_meta(&mut self, fbo_id: u32) -> Option<TargetMeta> {
        if fbo_id == 0 {
            let device = self.gpu.device.clone();
            let _ = self.surface.ensure_texture(&device)?;
            let width = self.surface.width();
            let height = self.surface.height();
            let depth_format = if self.attrs.depth || self.attrs.stencil {
                self.ensure_default_depth(width, height);
                Some(wgpu::TextureFormat::Depth24PlusStencil8)
            } else {
                None
            };
            return Some(TargetMeta {
                color_formats: vec![Some(self.surface.format())],
                depth_format,
                width,
                height,
                is_fbo: false,
            });
        }
        let fbo = self.fbos.get(&fbo_id)?;
        let mut color_formats = Vec::with_capacity(fbo.draw_buffers.len());
        let mut dims: Option<(u32, u32)> = None;
        for &buf_enum in &fbo.draw_buffers {
            if buf_enum == gl::NONE {
                color_formats.push(None);
                continue;
            }
            let idx = buf_enum.saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
            if let Some(att) = fbo.color.get(idx).and_then(|a| *a)
                && let Some((fmt, w, h)) = self.attachment_meta(att)
            {
                dims.get_or_insert((w, h));
                color_formats.push(Some(fmt));
            } else {
                color_formats.push(None);
            }
        }
        let ds_att = fbo.depth_stencil.or(fbo.depth).or(fbo.stencil);
        let depth_format = ds_att.and_then(|a| {
            let (fmt, w, h) = self.attachment_meta(a)?;
            dims.get_or_insert((w, h));
            Some(fmt)
        });
        let (width, height) = dims?;
        Some(TargetMeta {
            color_formats,
            depth_format,
            width,
            height,
            is_fbo: true,
        })
    }

    fn attachment_meta(&self, att: FboAttachment) -> Option<(wgpu::TextureFormat, u32, u32)> {
        match att {
            FboAttachment::Texture { tex_id, level, .. } => {
                let rec = self.textures.get(&tex_id)?;
                rec.texture.as_ref()?;
                Some((
                    rec.format,
                    (rec.width >> level).max(1),
                    (rec.height >> level).max(1),
                ))
            }
            FboAttachment::Renderbuffer(rbo_id) => {
                let rec = self.rbos.get(&rbo_id)?;
                rec.view.as_ref()?;
                Some((rec.format, rec.width, rec.height))
            }
        }
    }

    fn resolve_draw_targets_for(&mut self, fbo_id: u32) -> Option<ResolvedTargets> {
        if fbo_id == 0 {
            let device = self.gpu.device.clone();
            let color_tex = self.surface.ensure_texture(&device)?.clone();
            let width = self.surface.width();
            let height = self.surface.height();
            let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());
            let (depth_view, depth_format) = if self.attrs.depth || self.attrs.stencil {
                self.ensure_default_depth(width, height);
                (
                    self.default_depth
                        .as_ref()
                        .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default())),
                    Some(wgpu::TextureFormat::Depth24PlusStencil8),
                )
            } else {
                (None, None)
            };
            return Some(ResolvedTargets {
                color_views: vec![Some(color_view)],
                depth_view,
                depth_format,
            });
        }
        let fbo = self.fbos.get(&fbo_id)?;
        let draw_buffers = fbo.draw_buffers.clone();
        let color_slots = fbo.color;
        let ds_att = fbo.depth_stencil.or(fbo.depth).or(fbo.stencil);
        let mut color_views = Vec::with_capacity(draw_buffers.len());
        let mut any = false;

        for buf_enum in draw_buffers {
            if buf_enum == gl::NONE {
                color_views.push(None);
                continue;
            }
            let idx = buf_enum.saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
            if let Some(att) = color_slots.get(idx).and_then(|a| *a)
                && let Some((view, _, _, _)) = self.attachment_view(att)
            {
                any = true;
                color_views.push(Some(view));
            } else {
                color_views.push(None);
            }
        }
        let (depth_view, depth_format) = match ds_att.and_then(|a| self.attachment_view(a)) {
            Some((view, fmt, _, _)) => {
                any = true;
                (Some(view), Some(fmt))
            }
            None => (None, None),
        };
        any.then_some(ResolvedTargets {
            color_views,
            depth_view,
            depth_format,
        })
    }

    fn attachment_view(
        &self,
        att: FboAttachment,
    ) -> Option<(wgpu::TextureView, wgpu::TextureFormat, u32, u32)> {
        match att {
            FboAttachment::Texture {
                tex_id,
                level,
                layer,
            } => {
                let rec = self.textures.get(&tex_id)?;
                let tex = rec.texture.as_ref()?;
                let view = tex.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("webgl-fbo-tex-view"),
                    format: None,
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    usage: None,
                    aspect: wgpu::TextureAspect::All,
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    base_array_layer: layer,
                    array_layer_count: Some(1),
                });
                let w = (rec.width >> level).max(1);
                let h = (rec.height >> level).max(1);
                Some((view, rec.format, w, h))
            }
            FboAttachment::Renderbuffer(rbo_id) => {
                let rec = self.rbos.get(&rbo_id)?;
                Some((rec.view.clone()?, rec.format, rec.width, rec.height))
            }
        }
    }

    fn ensure_default_depth(&mut self, width: u32, height: u32) {
        if self.default_depth.is_some() && self.default_depth_size == (width, height) {
            return;
        }
        let tex = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("webgl-default-depth"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth24PlusStencil8,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        self.default_depth = Some(tex);
        self.default_depth_size = (width, height);
    }

    /// Reads RGBA8 pixels from the currently bound read framebuffer (OpenGL bottom-left origin).
    pub fn read_pixels(&mut self, x: i32, y: i32, width: i32, height: i32) -> Vec<u8> {
        self.flush_pending();
        if width <= 0 || height <= 0 {
            return Vec::new();
        }
        let (w, h) = (width as u32, height as u32);
        let mut out = vec![0u8; (w * h * 4) as usize];
        let (tex, tw, th, is_fbo) = if self.state.read_fbo == 0 {
            let device = self.gpu.device.clone();
            let Some(tex) = self.surface.ensure_texture(&device).cloned() else {
                return out;
            };
            (tex, self.surface.width(), self.surface.height(), false)
        } else {
            let Some(att) = self.fbos.get(&self.state.read_fbo).and_then(|f| f.color[0]) else {
                return out;
            };
            match att {
                FboAttachment::Texture { tex_id, .. } => {
                    let Some(rec) = self.textures.get(&tex_id) else {
                        return out;
                    };
                    let Some(tex) = rec.texture.clone() else {
                        return out;
                    };
                    (tex, rec.width, rec.height, true)
                }
                FboAttachment::Renderbuffer(rbo_id) => {
                    let Some(rec) = self.rbos.get(&rbo_id) else {
                        return out;
                    };
                    let Some(tex) = rec.texture.clone() else {
                        return out;
                    };
                    (tex, rec.width, rec.height, true)
                }
            }
        };
        if tw == 0 || th == 0 {
            return out;
        }
        let padded_row = align_row_bytes(tw * 4);
        let total = u64::from(padded_row) * u64::from(th);
        let staging = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("webgl-readpixels"),
            size: total,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("webgl-readpixels-enc"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(th),
                },
            },
            wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
        );
        self.gpu.queue.submit(Some(encoder.finish()));
        let slice = staging.slice(0..total);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.gpu.device.poll(wgpu::PollType::wait_indefinitely());
        if rx.recv().ok().and_then(Result::ok).is_none() {
            return out;
        }
        let mapped = slice.get_mapped_range();
        for row in 0..height {
            let gl_y = y + row;
            if gl_y < 0 || gl_y >= th as i32 {
                continue;
            }
            // Default canvas stores top row at y=0; FBO stores bottom row at y=0.
            let tex_y = if is_fbo {
                gl_y as usize
            } else {
                (th as i32 - 1 - gl_y) as usize
            };
            for col in 0..width {
                let gl_x = x + col;
                if gl_x < 0 || gl_x >= tw as i32 {
                    continue;
                }
                let src_off = tex_y * padded_row as usize + (gl_x as usize) * 4;
                let dst_off = ((row * width + col) * 4) as usize;
                out[dst_off..dst_off + 4].copy_from_slice(&mapped[src_off..src_off + 4]);
            }
        }
        drop(mapped);
        staging.unmap();
        out
    }
}

enum DrawKind {
    Arrays {
        first: u32,
        count: u32,
    },
    Indexed {
        ebo_id: u32,
        format: wgpu::IndexFormat,
        byte_offset: u64,
        count: u32,
    },
    TempIndexed {
        buffer: wgpu::Buffer,
        count: u32,
    },
}

fn gl_topology(mode: u32) -> Option<wgpu::PrimitiveTopology> {
    Some(match mode {
        gl::POINTS => wgpu::PrimitiveTopology::PointList,
        gl::LINES => wgpu::PrimitiveTopology::LineList,
        gl::LINE_STRIP => wgpu::PrimitiveTopology::LineStrip,
        gl::TRIANGLES => wgpu::PrimitiveTopology::TriangleList,
        gl::TRIANGLE_STRIP => wgpu::PrimitiveTopology::TriangleStrip,
        _ => return None,
    })
}

fn synthesize_array_indices(mode: u32, first: u32, count: u32) -> Vec<u32> {
    if mode == gl::TRIANGLE_FAN {
        if count < 3 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(((count - 2) * 3) as usize);
        for i in 1..count - 1 {
            out.push(first);
            out.push(first + i);
            out.push(first + i + 1);
        }
        out
    } else {
        if count < 2 {
            return Vec::new();
        }
        let mut out: Vec<u32> = (first..first + count).collect();
        out.push(first);
        out
    }
}

fn decode_indices_u32(cpu: &[u8], gl_type: u32, offset: usize, count: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(count);
    match gl_type {
        gl::UNSIGNED_BYTE => {
            for i in 0..count {
                if let Some(&b) = cpu.get(offset + i) {
                    out.push(u32::from(b));
                }
            }
        }
        gl::UNSIGNED_SHORT => {
            for i in 0..count {
                let at = offset + i * 2;
                if at + 2 <= cpu.len() {
                    out.push(u32::from(u16::from_le_bytes([cpu[at], cpu[at + 1]])));
                }
            }
        }
        gl::UNSIGNED_INT => {
            for i in 0..count {
                let at = offset + i * 4;
                if at + 4 <= cpu.len() {
                    out.push(u32::from_le_bytes([
                        cpu[at],
                        cpu[at + 1],
                        cpu[at + 2],
                        cpu[at + 3],
                    ]));
                }
            }
        }
        _ => {}
    }
    out
}

fn expand_fan_indices(src: &[u32]) -> Vec<u32> {
    if src.len() < 3 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((src.len() - 2) * 3);
    for i in 1..src.len() - 1 {
        out.push(src[0]);
        out.push(src[i]);
        out.push(src[i + 1]);
    }
    out
}

fn expand_loop_indices(src: &[u32]) -> Vec<u32> {
    if src.len() < 2 {
        return Vec::new();
    }
    let mut out = src.to_vec();
    out.push(src[0]);
    out
}
