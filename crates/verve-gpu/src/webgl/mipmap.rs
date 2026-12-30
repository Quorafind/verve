//! RGBA8 mip levels are derived directly from the live GPU texture.

use super::SharedWebGlDevice;

const SHADER: &str = r"
@group(0) @binding(0) var src: texture_2d<f32>;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let pos = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
    return vec4f(pos[i], 0, 1);
}

fn pixel(p: vec2u) -> vec4u {
    let edge = textureDimensions(src, 0) - vec2u(1);
    return vec4u(round(textureLoad(src, min(p, edge), 0) * 255.0));
}

@fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let p = vec2u(pos.xy) * 2u;
    let sum = pixel(p) + pixel(p + vec2u(1, 0)) + pixel(p + vec2u(0, 1)) + pixel(p + vec2u(1));
    return vec4f((sum + vec4u(2)) / 4u) / 255.0;
}
";

fn create_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let label = Some("webgl-rgba8-mips");
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label,
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label,
        layout: None,
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            compilation_options: Default::default(),
        }),
        primitive: Default::default(),
        multisample: Default::default(),
        depth_stencil: None,
        multiview_mask: None,
        cache: None,
    })
}

pub(super) fn generate(
    gpu: &SharedWebGlDevice,
    texture: &wgpu::Texture,
    encoder: &mut wgpu::CommandEncoder,
) {
    // 每个逻辑设备只编译一次，既不保留各纹理的 CPU 镜像，也不在重显时回读。
    let pipeline = gpu
        .mip_pipeline
        .get_or_init(|| create_pipeline(&gpu.device));
    let layout = pipeline.get_bind_group_layout(0);
    let view = |level| {
        texture.create_view(&wgpu::TextureViewDescriptor {
            base_mip_level: level,
            mip_level_count: Some(1),
            ..Default::default()
        })
    };
    let mut source = view(0);
    for level in 1..texture.mip_level_count() {
        let dest = view(level);
        let group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("webgl-mip-source"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&source),
            }],
        });
        // 每个 pass 只采样上一层、写下一层，避免同一子资源的读写冲突。
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("webgl-mip-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &dest,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        source = dest;
    }
}

#[cfg(test)]
mod tests {
    use crate::webgl::{WebGlContext, constants as gl, state::WebGlAttributes, texture};
    use std::time::Duration;

    #[test]
    fn webgl_rgba8_mips_keep_immutable_storage_levels() {
        let mut ctx = WebGlContext::new(true, 8, 8, WebGlAttributes::default()).expect("context");
        let id = ctx.create_texture();
        ctx.bind_texture(gl::TEXTURE_2D, id);
        ctx.tex_storage_2d(gl::TEXTURE_2D, 2, gl::RGBA8, 8, 8);
        ctx.tex_sub_image_2d(
            gl::TEXTURE_2D,
            0,
            0,
            0,
            8,
            8,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            &[137; 256],
        );
        let generation = ctx.textures[&id].generation;
        ctx.generate_mipmap(gl::TEXTURE_2D);
        assert_eq!(ctx.textures[&id].generation, generation);
        assert_eq!(ctx.textures[&id].mip_levels, 2);
        let fbo = ctx.create_framebuffer();
        ctx.bind_framebuffer(gl::FRAMEBUFFER, fbo);
        ctx.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            id,
            1,
        );
        assert_eq!(ctx.read_pixels(1, 2, 1, 1), [137; 4]);
    }

    #[test]
    fn webgl_rgba8_mips_match_cpu_after_subimage_idle_and_fbo_writes() {
        let mut ctx = WebGlContext::new(true, 8, 8, WebGlAttributes::default()).expect("context");
        let id = ctx.create_texture();
        ctx.bind_texture(gl::TEXTURE_2D, id);
        let fbo = ctx.create_framebuffer();
        ctx.bind_framebuffer(gl::FRAMEBUFFER, fbo);
        let attach = |ctx: &mut WebGlContext, level| {
            ctx.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                id,
                level,
            );
        };
        for (width, height) in [(7, 5), (1, 8), (8, 1), (8, 8)] {
            let mut data: Vec<u8> = (0..width * height * 4).map(|i| (i * 53) as u8).collect();
            ctx.tex_image_2d(
                gl::TEXTURE_2D,
                0,
                gl::RGBA8,
                width,
                height,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                Some(&data),
            );
            data[..4].copy_from_slice(&[255, 0, 14, 254]);
            ctx.tex_sub_image_2d(
                gl::TEXTURE_2D,
                0,
                0,
                0,
                1,
                1,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                &data[..4],
            );
            ctx.trim_gpu_if_idle(Duration::ZERO);
            ctx.generate_mipmap(gl::TEXTURE_2D);
            let (mut w, mut h) = (width, height);
            let count = texture::mip_count(w, h);
            assert_eq!(ctx.textures[&id].mip_levels, count);
            for level in 0..count {
                attach(&mut ctx, level);
                assert_eq!(
                    ctx.read_pixels(0, 0, w as i32, h as i32),
                    data,
                    "level {level}"
                );
                let mut clipped = [0; 16];
                clipped[12..].copy_from_slice(&data[..4]);
                assert_eq!(ctx.read_pixels(-1, -1, 2, 2), clipped);
                assert_eq!(
                    ctx.read_pixels(w as i32 - 1, h as i32 - 1, 1, 1),
                    data[data.len() - 4..]
                );
                (w, h, data) = texture::downsample_rgba8(&data, w, h);
            }
            let generation = ctx.textures[&id].generation;
            attach(&mut ctx, 0);
            ctx.state.clear_color = [0., 1., 0., 1.];
            ctx.clear(gl::COLOR_BUFFER_BIT);
            ctx.generate_mipmap(gl::TEXTURE_2D);
            assert_eq!(ctx.textures[&id].generation, generation);
            attach(&mut ctx, count - 1);
            assert_eq!(ctx.read_pixels(0, 0, 1, 1), [0, 255, 0, 255]);
        }
    }
}
