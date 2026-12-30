//! WebGL texture, sampler, framebuffer, renderbuffer, and state-toggle operations.

use super::constants as gl;
use super::state::*;
use super::texture;
use super::{WebGlContext, prewarm_shared_webgl_device};

impl WebGlContext {
    // ─── Textures & Samplers ────────────────────────────────────────────────────────────────

    pub fn create_texture(&mut self) -> u32 {
        prewarm_shared_webgl_device();
        let id = self.alloc_id();
        self.textures.insert(id, GlTexture::new());
        id
    }

    pub fn delete_texture(&mut self, id: u32) {
        self.flush_pending_if_draws();
        self.textures.remove(&id);
        self.bg0_cache.clear();
        for arr in [
            &mut self.state.tex_2d,
            &mut self.state.tex_cube,
            &mut self.state.tex_3d,
            &mut self.state.tex_2d_array,
        ] {
            for slot in arr.iter_mut() {
                if *slot == id {
                    *slot = 0;
                }
            }
        }
    }

    pub fn active_texture(&mut self, unit_enum: u32) {
        let idx = unit_enum.saturating_sub(gl::TEXTURE0) as usize;
        if idx < MAX_TEXTURE_UNITS {
            self.state.active_texture = idx;
        } else {
            self.set_error(gl::INVALID_ENUM);
        }
    }

    pub fn bind_texture(&mut self, target: u32, id: u32) {
        let u = self.state.active_texture;
        match target {
            gl::TEXTURE_2D => self.state.tex_2d[u] = id,
            gl::TEXTURE_CUBE_MAP => self.state.tex_cube[u] = id,
            gl::TEXTURE_3D => self.state.tex_3d[u] = id,
            gl::TEXTURE_2D_ARRAY => self.state.tex_2d_array[u] = id,
            _ => {
                self.set_error(gl::INVALID_ENUM);
                return;
            }
        }
        if id != 0
            && let Some(t) = self.textures.get_mut(&id)
            && t.target == 0
        {
            t.target = target;
        }
    }

    pub fn bound_texture_for(&self, target: u32) -> u32 {
        let u = self.state.active_texture;
        match target {
            gl::TEXTURE_2D => self.state.tex_2d[u],
            gl::TEXTURE_CUBE_MAP
            | gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z => {
                self.state.tex_cube[u]
            }
            gl::TEXTURE_3D => self.state.tex_3d[u],
            gl::TEXTURE_2D_ARRAY => self.state.tex_2d_array[u],
            _ => 0,
        }
    }

    pub fn tex_parameter(&mut self, target: u32, pname: u32, param: f32) {
        let id = self.bound_texture_for(target);
        let Some(tex) = self.textures.get_mut(&id) else {
            return;
        };
        let prev = tex.params;
        apply_sampler_param(&mut tex.params, pname, param);
        if tex.params != prev {
            tex.sampler = None;
            tex.bump_generation();
        }
    }

    fn flush_before_texture_upload(&mut self, id: u32) {
        // 队列写入会先于下一次提交生效。采样过目标纹理的绘制必须先提交，
        // FBO 还可能直接写入该纹理，即使通道中只有 clear 也要遵守先后顺序。
        if self
            .pending
            .as_ref()
            .is_some_and(|pass| pass.is_fbo || pass.may_sample_texture(id))
        {
            self.flush_pending();
        }
    }

    /// Uploads a 2D texture or cubemap face (`gl.texImage2D`).
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn tex_image_2d(
        &mut self,
        target: u32,
        level: u32,
        internal_format: u32,
        width: u32,
        height: u32,
        format: u32,
        pixel_type: u32,
        pixels: Option<&[u8]>,
    ) {
        let id = self.bound_texture_for(target);
        if id == 0 {
            self.set_error(gl::INVALID_OPERATION);
            return;
        }
        self.flush_before_texture_upload(id);
        let is_cube =
            (gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&target);
        let layer = if is_cube {
            target - gl::TEXTURE_CUBE_MAP_POSITIVE_X
        } else {
            0
        };
        let depth_layers = if is_cube { 6 } else { 1 };
        let info = texture::resolve_texture_format(internal_format, format, pixel_type);
        let flip_y = self.state.unpack_flip_y;
        let premul = self.state.unpack_premultiply_alpha;
        let align = self.state.unpack_alignment;

        let Some(gpu) = self.ensure_gpu() else {
            return;
        };
        let Some(rec) = self.textures.get_mut(&id) else {
            return;
        };
        if level == 0 {
            let needs_realloc = rec.texture.is_none()
                || rec.width != width
                || rec.height != height
                || rec.depth != depth_layers
                || rec.format != info.wgpu_format;
            if needs_realloc && width > 0 && height > 0 {
                let usage = if info.is_depth {
                    wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::COPY_DST
                } else {
                    wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC
                };
                let wtex = gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("webgl-tex2d"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: depth_layers,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: info.wgpu_format,
                    usage,
                    view_formats: &[],
                });
                let view_dim = if is_cube {
                    wgpu::TextureViewDimension::Cube
                } else {
                    wgpu::TextureViewDimension::D2
                };
                let view = wtex.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(view_dim),
                    ..Default::default()
                });
                rec.width = width;
                rec.height = height;
                rec.depth = depth_layers;
                rec.mip_levels = 1;
                rec.immutable = false;
                rec.format = info.wgpu_format;
                self.bg0_cache.retain(|key, _| !key.uses_texture(id));
                rec.texture = Some(wtex);
                rec.view = Some(view);
                rec.sampler = None;
                rec.bump_generation();
            }
        }
        if let Some(raw) = pixels
            && let Some(wtex) = &rec.texture
            && width > 0
            && height > 0
            && level < rec.mip_levels
        {
            let unpacked = texture::upload_pixels(
                raw, width, height, format, pixel_type, info, flip_y, premul, align,
            );
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: wtex,
                    mip_level: level,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: layer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &unpacked.bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(unpacked.bytes_per_row),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    /// Updates a sub-rectangle of a 2D texture (`gl.texSubImage2D`).
    #[allow(clippy::too_many_arguments)]
    pub fn tex_sub_image_2d(
        &mut self,
        target: u32,
        level: u32,
        xoff: u32,
        yoff: u32,
        width: u32,
        height: u32,
        format: u32,
        pixel_type: u32,
        pixels: &[u8],
    ) {
        let id = self.bound_texture_for(target);
        self.flush_before_texture_upload(id);
        let flip_y = self.state.unpack_flip_y;
        let premul = self.state.unpack_premultiply_alpha;
        let align = self.state.unpack_alignment;
        let is_cube =
            (gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&target);
        let layer = if is_cube {
            target - gl::TEXTURE_CUBE_MAP_POSITIVE_X
        } else {
            0
        };
        let Some(gpu) = self.ensure_gpu() else {
            return;
        };
        let Some(rec) = self.textures.get(&id) else {
            return;
        };
        let Some(wtex) = &rec.texture else {
            return;
        };
        if width == 0 || height == 0 || level >= rec.mip_levels {
            return;
        }
        let info = texture::TexFormatInfo {
            wgpu_format: rec.format,
            dst_bpp: wgpu_format_bpp(rec.format),
            is_depth: false,
        };
        let unpacked = texture::upload_pixels(
            pixels, width, height, format, pixel_type, info, flip_y, premul, align,
        );
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: wtex,
                mip_level: level,
                origin: wgpu::Origin3d {
                    x: xoff,
                    y: yoff,
                    z: layer,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &unpacked.bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(unpacked.bytes_per_row),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Allocates immutable 2D/Cube texture storage (`gl.texStorage2D`).
    pub fn tex_storage_2d(
        &mut self,
        target: u32,
        levels: u32,
        internal_format: u32,
        width: u32,
        height: u32,
    ) {
        let id = self.bound_texture_for(target);
        self.flush_pending_if_draws();
        let Some(gpu) = self.ensure_gpu() else {
            return;
        };
        let Some(rec) = self.textures.get_mut(&id) else {
            return;
        };
        if width == 0 || height == 0 {
            return;
        }
        let is_cube = target == gl::TEXTURE_CUBE_MAP;
        let depth_layers = if is_cube { 6 } else { 1 };
        let info = texture::resolve_texture_format(internal_format, gl::RGBA, gl::UNSIGNED_BYTE);
        let mips = levels.clamp(1, texture::mip_count(width, height));
        let usage = if info.is_depth {
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
        } else {
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
        };
        let wtex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("webgl-texstorage2d"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: depth_layers,
            },
            mip_level_count: mips,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: info.wgpu_format,
            usage,
            view_formats: &[],
        });
        let view_dim = if is_cube {
            wgpu::TextureViewDimension::Cube
        } else {
            wgpu::TextureViewDimension::D2
        };
        let view = wtex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(view_dim),
            ..Default::default()
        });
        rec.width = width;
        rec.height = height;
        rec.depth = depth_layers;
        self.bg0_cache.retain(|key, _| !key.uses_texture(id));
        rec.mip_levels = mips;
        rec.immutable = true;
        rec.format = info.wgpu_format;
        rec.texture = Some(wtex);
        rec.view = Some(view);
        rec.sampler = None;
        rec.bump_generation();
    }

    /// Generates a full mipmap chain for a 2D RGBA8 texture (`gl.generateMipmap`).
    pub fn generate_mipmap(&mut self, target: u32) {
        let id = self.bound_texture_for(target);
        // 待提交的清屏也可能写入该纹理，必须先于生成缩小层执行。
        self.flush_pending();
        let Some(gpu) = self.ensure_gpu() else {
            return;
        };
        let Some(rec) = self.textures.get_mut(&id) else {
            return;
        };
        let Some(base) = rec.texture.as_ref() else {
            return;
        };
        let usage = wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC;
        if target != gl::TEXTURE_2D
            || rec.format != wgpu::TextureFormat::Rgba8Unorm
            || rec.depth != 1
            || !base.usage().contains(usage)
        {
            return;
        }
        // texStorage2D 既有层数不可扩展。只有可变纹理首次生成时才换底层存储。
        let mips = if rec.immutable {
            rec.mip_levels
        } else {
            texture::mip_count(rec.width, rec.height)
        };
        if mips <= 1 {
            return;
        }
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("webgl-mips"),
            });
        if rec.mip_levels == mips {
            super::mipmap::generate(&gpu, base, &mut encoder);
        } else {
            let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("webgl-tex2d-mips"),
                size: base.size(),
                mip_level_count: mips,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: rec.format,
                usage,
                view_formats: &[],
            });
            encoder.copy_texture_to_texture(
                base.as_image_copy(),
                texture.as_image_copy(),
                base.size(),
            );
            super::mipmap::generate(&gpu, &texture, &mut encoder);
            self.bg0_cache.retain(|key, _| !key.uses_texture(id));
            rec.mip_levels = mips;
            rec.view = Some(texture.create_view(&wgpu::TextureViewDescriptor::default()));
            rec.texture = Some(texture);
            rec.sampler = None;
            rec.bump_generation();
        }
        gpu.queue.submit(Some(encoder.finish()));
    }

    pub fn create_sampler(&mut self) -> u32 {
        let id = self.alloc_id();
        self.samplers.insert(id, GlSampler::new());
        id
    }

    pub fn delete_sampler(&mut self, id: u32) {
        self.flush_pending_if_draws();
        self.samplers.remove(&id);
        self.bg0_cache.clear();
        for s in &mut self.state.sampler_units {
            if *s == id {
                *s = 0;
            }
        }
    }

    pub fn bind_sampler(&mut self, unit: u32, id: u32) {
        if (unit as usize) < MAX_TEXTURE_UNITS {
            self.state.sampler_units[unit as usize] = id;
        }
    }

    pub fn sampler_parameter(&mut self, id: u32, pname: u32, param: f32) {
        if let Some(s) = self.samplers.get_mut(&id) {
            let prev = s.params;
            apply_sampler_param(&mut s.params, pname, param);
            if s.params != prev {
                s.sampler = None;
                s.bump_generation();
            }
        }
    }

    // ─── Framebuffers & Renderbuffers ───────────────────────────────────────────────────────

    pub fn create_framebuffer(&mut self) -> u32 {
        let id = self.alloc_id();
        self.fbos.insert(id, GlFramebuffer::default());
        id
    }

    pub fn delete_framebuffer(&mut self, id: u32) {
        self.flush_pending();
        self.fbos.remove(&id);
        if self.state.draw_fbo == id {
            self.state.draw_fbo = 0;
        }
        if self.state.read_fbo == id {
            self.state.read_fbo = 0;
        }
    }

    pub fn bind_framebuffer(&mut self, target: u32, id: u32) {
        let changing_draw = matches!(target, gl::FRAMEBUFFER | gl::DRAW_FRAMEBUFFER)
            && self.pending.as_ref().is_some_and(|p| p.target_fbo != id);
        if changing_draw {
            self.flush_pending();
        }
        match target {
            gl::FRAMEBUFFER => {
                self.state.draw_fbo = id;
                self.state.read_fbo = id;
            }
            gl::DRAW_FRAMEBUFFER => self.state.draw_fbo = id,
            gl::READ_FRAMEBUFFER => self.state.read_fbo = id,
            _ => self.set_error(gl::INVALID_ENUM),
        }
    }

    pub fn framebuffer_texture_2d(
        &mut self,
        target: u32,
        attachment: u32,
        _textarget: u32,
        tex_id: u32,
        level: u32,
    ) {
        let fbo_id = if target == gl::READ_FRAMEBUFFER {
            self.state.read_fbo
        } else {
            self.state.draw_fbo
        };
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.target_fbo == fbo_id)
        {
            self.flush_pending();
        }
        let Some(fbo) = self.fbos.get_mut(&fbo_id) else {
            return;
        };
        let att = (tex_id != 0).then_some(FboAttachment::Texture {
            tex_id,
            level,
            layer: 0,
        });
        assign_fbo_attachment(fbo, attachment, att);
    }

    pub fn framebuffer_renderbuffer(&mut self, target: u32, attachment: u32, rbo_id: u32) {
        let fbo_id = if target == gl::READ_FRAMEBUFFER {
            self.state.read_fbo
        } else {
            self.state.draw_fbo
        };
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.target_fbo == fbo_id)
        {
            self.flush_pending();
        }
        let Some(fbo) = self.fbos.get_mut(&fbo_id) else {
            return;
        };
        let att = (rbo_id != 0).then_some(FboAttachment::Renderbuffer(rbo_id));
        assign_fbo_attachment(fbo, attachment, att);
    }

    pub fn draw_buffers(&mut self, buffers: &[u32]) {
        if self.state.draw_fbo != 0 {
            if self
                .pending
                .as_ref()
                .is_some_and(|p| p.target_fbo == self.state.draw_fbo)
            {
                self.flush_pending();
            }
            if let Some(fbo) = self.fbos.get_mut(&self.state.draw_fbo) {
                fbo.draw_buffers = buffers.to_vec();
            }
        }
    }

    pub fn check_framebuffer_status(&self, target: u32) -> u32 {
        let fbo_id = if target == gl::READ_FRAMEBUFFER {
            self.state.read_fbo
        } else {
            self.state.draw_fbo
        };
        if fbo_id == 0 {
            return gl::FRAMEBUFFER_COMPLETE;
        }
        let Some(fbo) = self.fbos.get(&fbo_id) else {
            return gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT;
        };
        let has_any = fbo.color.iter().any(Option::is_some)
            || fbo.depth.is_some()
            || fbo.stencil.is_some()
            || fbo.depth_stencil.is_some();
        if has_any {
            gl::FRAMEBUFFER_COMPLETE
        } else {
            gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT
        }
    }

    pub fn create_renderbuffer(&mut self) -> u32 {
        let id = self.alloc_id();
        self.rbos.insert(id, GlRenderbuffer::new());
        id
    }

    pub fn delete_renderbuffer(&mut self, id: u32) {
        self.flush_pending();
        self.rbos.remove(&id);
        if self.state.bound_rbo == id {
            self.state.bound_rbo = 0;
        }
    }

    pub fn bind_renderbuffer(&mut self, id: u32) {
        self.state.bound_rbo = id;
    }

    pub fn renderbuffer_storage(&mut self, internal_format: u32, width: u32, height: u32) {
        self.flush_pending();
        let Some(gpu) = self.ensure_gpu() else {
            return;
        };
        let id = self.state.bound_rbo;
        let Some(rbo) = self.rbos.get_mut(&id) else {
            return;
        };
        let info = texture::resolve_texture_format(internal_format, gl::RGBA, gl::UNSIGNED_BYTE);
        rbo.internal_format = internal_format;
        rbo.format = info.wgpu_format;
        rbo.width = width;
        rbo.height = height;
        if width > 0 && height > 0 {
            let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("webgl-rbo"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: info.wgpu_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            rbo.texture = Some(tex);
            rbo.view = Some(view);
        }
    }

    // ─── State toggles ──────────────────────────────────────────────────────────────────────

    pub fn set_capability(&mut self, cap: u32, enabled: bool) {
        match cap {
            gl::BLEND => self.state.blend = enabled,
            gl::CULL_FACE => self.state.cull_face = enabled,
            gl::DEPTH_TEST => self.state.depth_test = enabled,
            gl::SCISSOR_TEST => self.state.scissor_test = enabled,
            gl::STENCIL_TEST => self.state.stencil_test = enabled,
            gl::POLYGON_OFFSET_FILL => self.state.polygon_offset_fill = enabled,
            gl::DITHER
            | gl::SAMPLE_ALPHA_TO_COVERAGE
            | gl::SAMPLE_COVERAGE
            | gl::RASTERIZER_DISCARD => {}
            _ => self.set_error(gl::INVALID_ENUM),
        }
    }

    pub fn is_enabled(&self, cap: u32) -> bool {
        match cap {
            gl::BLEND => self.state.blend,
            gl::CULL_FACE => self.state.cull_face,
            gl::DEPTH_TEST => self.state.depth_test,
            gl::SCISSOR_TEST => self.state.scissor_test,
            gl::STENCIL_TEST => self.state.stencil_test,
            gl::POLYGON_OFFSET_FILL => self.state.polygon_offset_fill,
            _ => false,
        }
    }

    pub fn pixel_storei(&mut self, pname: u32, param: i32) {
        match pname {
            gl::UNPACK_FLIP_Y_WEBGL => self.state.unpack_flip_y = param != 0,
            gl::UNPACK_PREMULTIPLY_ALPHA_WEBGL => self.state.unpack_premultiply_alpha = param != 0,
            gl::UNPACK_ALIGNMENT => self.state.unpack_alignment = param.clamp(1, 8) as u32,
            gl::PACK_ALIGNMENT => self.state.pack_alignment = param.clamp(1, 8) as u32,
            _ => {}
        }
    }

    /// Supported extension names reported by `gl.getSupportedExtensions()`.
    pub fn supported_extensions(&self) -> &'static [&'static str] {
        if self.is_webgl2 {
            &[
                "EXT_color_buffer_float",
                "EXT_color_buffer_half_float",
                "EXT_texture_filter_anisotropic",
                "OES_texture_float_linear",
                "WEBGL_debug_renderer_info",
                "WEBGL_lose_context",
            ]
        } else {
            &[
                "ANGLE_instanced_arrays",
                "EXT_blend_minmax",
                "EXT_color_buffer_half_float",
                "EXT_frag_depth",
                "EXT_shader_texture_lod",
                "EXT_sRGB",
                "EXT_texture_filter_anisotropic",
                "OES_element_index_uint",
                "OES_standard_derivatives",
                "OES_texture_float",
                "OES_texture_float_linear",
                "OES_texture_half_float",
                "OES_texture_half_float_linear",
                "OES_vertex_array_object",
                "WEBGL_color_buffer_float",
                "WEBGL_debug_renderer_info",
                "WEBGL_depth_texture",
                "WEBGL_draw_buffers",
                "WEBGL_lose_context",
            ]
        }
    }
}

fn assign_fbo_attachment(fbo: &mut GlFramebuffer, attachment: u32, att: Option<FboAttachment>) {
    match attachment {
        gl::DEPTH_ATTACHMENT => fbo.depth = att,
        gl::STENCIL_ATTACHMENT => fbo.stencil = att,
        gl::DEPTH_STENCIL_ATTACHMENT => fbo.depth_stencil = att,
        other if other >= gl::COLOR_ATTACHMENT0 => {
            let idx = (other - gl::COLOR_ATTACHMENT0) as usize;
            if idx < MAX_COLOR_ATTACHMENTS {
                fbo.color[idx] = att;
            }
        }
        _ => {}
    }
}

fn apply_sampler_param(params: &mut SamplerParams, pname: u32, param: f32) {
    match pname {
        gl::TEXTURE_MIN_FILTER => params.min_filter = param as u32,
        gl::TEXTURE_MAG_FILTER => params.mag_filter = param as u32,
        gl::TEXTURE_WRAP_S => params.wrap_s = param as u32,
        gl::TEXTURE_WRAP_T => params.wrap_t = param as u32,
        gl::TEXTURE_WRAP_R => params.wrap_r = param as u32,
        gl::TEXTURE_COMPARE_MODE => params.compare_mode = param as u32,
        gl::TEXTURE_COMPARE_FUNC => params.compare_func = param as u32,
        gl::TEXTURE_MAX_ANISOTROPY_EXT => params.max_anisotropy = (param as u16).clamp(1, 16),
        _ => {}
    }
}

fn wgpu_format_bpp(fmt: wgpu::TextureFormat) -> u32 {
    match fmt {
        wgpu::TextureFormat::R8Unorm
        | wgpu::TextureFormat::R8Snorm
        | wgpu::TextureFormat::R8Uint
        | wgpu::TextureFormat::R8Sint => 1,
        wgpu::TextureFormat::Rg8Unorm
        | wgpu::TextureFormat::Rg8Snorm
        | wgpu::TextureFormat::R16Float
        | wgpu::TextureFormat::R16Uint
        | wgpu::TextureFormat::R16Sint => 2,
        wgpu::TextureFormat::Rgba16Float
        | wgpu::TextureFormat::Rgba16Uint
        | wgpu::TextureFormat::Rgba16Sint
        | wgpu::TextureFormat::Rg32Float => 8,
        wgpu::TextureFormat::Rgba32Float
        | wgpu::TextureFormat::Rgba32Uint
        | wgpu::TextureFormat::Rgba32Sint => 16,
        _ => 4,
    }
}
