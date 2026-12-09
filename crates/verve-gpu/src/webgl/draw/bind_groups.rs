//! Bind groups for a draw: group 0 (the dynamic uniform slice and the sampled textures) and
//! group 1 (uniform blocks), cached by what they bind, and the texture and sampler each sampler
//! unit resolves to.

use std::num::NonZeroU64;
use std::sync::Arc;

use crate::glsl::{ProgramReflection, SamplerKind};
use crate::webgl::WebGlContext;
use crate::webgl::batch::{Bg0Key, Bg1Key};
use crate::webgl::state::*;

impl WebGlContext {
    pub(super) fn get_or_create_bg0(
        &mut self,
        prog_id: u32,
        prog_gen: u64,
        binding_size: u64,
        refl: &ProgramReflection,
    ) -> Option<Arc<wgpu::BindGroup>> {
        let pool_gen = self.backend.as_ref()?.uniform_pool.generation;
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
        if !self.ensure_program_gpu(prog_id) {
            return None;
        }
        let bgl0 = self.programs.get(&prog_id)?.bgl0.as_ref()?;
        let backend = self.backend.as_ref()?;
        let mut entries = Vec::with_capacity(1 + refl.samplers.len() * 2);
        entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &backend.uniform_pool.gpu_buffer,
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
            backend
                .gpu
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

    pub(super) fn get_or_create_bg1(
        &mut self,
        prog_id: u32,
        prog_gen: u64,
        refl: &ProgramReflection,
    ) -> Option<Arc<wgpu::BindGroup>> {
        if refl.uniform_blocks.is_empty() {
            return None;
        }
        let gpu = self.ensure_gpu()?;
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
                rec.sync_gpu(&gpu.device, &gpu.queue);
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
            let dummy = gpu.device.create_buffer(&wgpu::BufferDescriptor {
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
        if !self.ensure_program_gpu(prog_id) {
            return None;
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
        let bg = Arc::new(gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("webgl-bg1"),
            layout: bgl1,
            entries: &entries,
        }));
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
        let device = self
            .backend
            .as_ref()
            .expect("backend initialized")
            .gpu
            .device
            .clone();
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
        let gpu = &self.backend.as_ref().expect("backend initialized").gpu;
        let view = match kind {
            SamplerKind::Cube | SamplerKind::ICube | SamplerKind::UCube => {
                gpu.fallback_cube_view.clone()
            }
            SamplerKind::D3 | SamplerKind::I3D | SamplerKind::U3D => gpu.fallback_3d_view.clone(),
            SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray => {
                gpu.fallback_2d_array_view.clone()
            }
            SamplerKind::D2Shadow => gpu.fallback_depth_view.clone(),
            _ => gpu.fallback_2d_view.clone(),
        };
        let smp = if kind.is_shadow() {
            gpu.fallback_cmp_sampler.clone()
        } else {
            override_sampler.unwrap_or_else(|| gpu.fallback_sampler.clone())
        };
        (view, smp)
    }
}
