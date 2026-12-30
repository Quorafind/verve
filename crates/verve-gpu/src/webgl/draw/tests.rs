use super::{WebGlAttributes, WebGlContext, gl};
use crate::webgl::batch::{PendingPass, SampledTextures};

#[test]
fn pass_keeps_texture_dependencies_across_draws_and_hash_collisions() {
    let mut pending = PendingPass::new(0, false);
    assert!(!pending.may_sample_texture(1));
    let mut first = SampledTextures::default();
    first.insert(0);
    first.insert(1);
    first.insert(u32::MAX);
    pending.include_samples(first);
    assert!(!pending.may_sample_texture(64));
    assert!(pending.may_sample_texture(1));
    assert!(pending.may_sample_texture(65));
    assert!(pending.may_sample_texture(u32::MAX));
    let mut second = SampledTextures::default();
    second.insert(64);
    pending.include_samples(second);
    assert!(pending.may_sample_texture(64));
    assert!(pending.may_sample_texture(1));
    assert!(!pending.may_sample_texture(2));
    assert!(!PendingPass::new(0, false).may_sample_texture(1));
}

#[test]
fn uniform_snapshots_reuse_only_identical_staged_bytes_before_submission() {
    let mut ctx = WebGlContext::new(true, 8, 8, WebGlAttributes::default()).expect("ctx");
    assert!(ctx.ensure_backend());
    let backend = ctx.backend.as_mut().expect("backend");
    let pool = &mut backend.uniform_pool;
    let mut header = [0; 16];
    let mut body = [0; 32];
    assert_eq!(pool.try_alloc(&header, &body, 32), Some(0));
    body[0] = 1; // 前 16 字节由上下文头覆盖，实际上传内容相同。
    assert_eq!(pool.try_alloc(&header, &body, 32), Some(0));
    assert_eq!(pool.cpu_bytes.len(), 32);
    body[31] = 1;
    let second = pool.try_alloc(&header, &body, 32).expect("new body");
    assert!(second > 0);
    assert_eq!(pool.try_alloc(&header, &body, 32), Some(second));
    header[15] = 1;
    let third = pool.try_alloc(&header, &body, 32).expect("new viewport");
    assert!(third > second);
    let short = pool.try_alloc(&header, &body[..16], 16).expect("new size");
    assert!(short > third);
    assert_eq!(pool.try_alloc(&header, &body[..16], 16), Some(short));
    pool.upload_and_reset(&backend.gpu.queue);
    assert_eq!(pool.try_alloc(&header, &body[..16], 16), Some(0));
    assert_eq!(&pool.cpu_bytes[..], &header);
}

fn link_program(ctx: &mut WebGlContext, fragment: &str) -> u32 {
    let prog = ctx.create_program();
    for (kind, source) in [
        (
            gl::VERTEX_SHADER,
            "#version 300 es\nlayout(location=0) in vec2 aPos; void main(){gl_Position=vec4(aPos,0.0,1.0);}",
        ),
        (gl::FRAGMENT_SHADER, fragment),
    ] {
        let shader = ctx.create_shader(kind);
        ctx.shader_source(shader, source.into());
        ctx.compile_shader(shader);
        assert!(
            ctx.shaders[&shader].compiled,
            "{}",
            ctx.shaders[&shader].log
        );
        ctx.attach_shader(prog, shader);
    }
    ctx.link_program(prog);
    assert!(ctx.programs[&prog].linked, "{}", ctx.programs[&prog].log);
    prog
}

#[test]
fn uniform_block_cache_syncs_dirty_bytes_and_tracks_reallocation_and_unbind() {
    use std::sync::Arc;
    let mut ctx = WebGlContext::new(true, 8, 8, WebGlAttributes::default()).expect("ctx");
    let prog = link_program(
        &mut ctx,
        "#version 300 es\nprecision highp float; layout(std140) uniform Tint { vec4 color; } uTint; out vec4 outColor; void main(){outColor=uTint.color;}",
    );
    assert!(ctx.ensure_program_gpu(prog));
    let generation = ctx.programs[&prog].generation;
    let reflection = ctx.programs[&prog].reflection.clone().expect("reflection");
    let group = |ctx: &mut WebGlContext| {
        ctx.get_or_create_bg1(prog, generation, &reflection)
            .expect("block")
    };
    let fallback = group(&mut ctx);
    assert!(Arc::ptr_eq(&fallback, &group(&mut ctx)));
    let ubo = ctx.create_buffer();
    ctx.bind_buffer_base(gl::UNIFORM_BUFFER, 0, ubo);
    ctx.buffer_data(gl::UNIFORM_BUFFER, &[0; 16], gl::STATIC_DRAW);
    let real = group(&mut ctx);
    assert!(!Arc::ptr_eq(&fallback, &real));
    ctx.buffer_data(gl::UNIFORM_BUFFER, &[1; 16], gl::STATIC_DRAW);
    assert!(ctx.buffers[&ubo].gpu_dirty);
    assert!(Arc::ptr_eq(&real, &group(&mut ctx)));
    assert!(!ctx.buffers[&ubo].gpu_dirty);
    ctx.buffer_data(gl::UNIFORM_BUFFER, &[2; 256], gl::STATIC_DRAW);
    assert!(!Arc::ptr_eq(&real, &group(&mut ctx)));
    ctx.bind_buffer_base(gl::UNIFORM_BUFFER, 0, 0);
    assert!(Arc::ptr_eq(&fallback, &group(&mut ctx)));
}

#[test]
fn indexed_batch_keeps_uniforms_and_rebinds_changed_offsets_and_buffers() {
    let mut ctx = WebGlContext::new(true, 16, 8, WebGlAttributes::default()).expect("ctx");
    let prog = link_program(
        &mut ctx,
        "#version 300 es\nprecision highp float; uniform vec4 uCol; out vec4 outColor; void main(){outColor=uCol;}",
    );
    ctx.use_program(prog);
    let color = ctx.get_uniform_index(prog, "uCol").expect("uCol");
    let mut vertices = Vec::<f32>::new();
    for left in [-1.0_f32, -0.5, 0.0, 0.5] {
        vertices.extend([left, -1.0, left + 0.5, -1.0, left + 0.5, 1.0, left, 1.0]);
    }
    let vbo = ctx.create_buffer();
    ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
    ctx.buffer_data(
        gl::ARRAY_BUFFER,
        bytemuck::cast_slice(&vertices),
        gl::STATIC_DRAW,
    );
    ctx.enable_vertex_attrib_array(0, true);
    let make_indices = |ctx: &mut WebGlContext, base: u16| {
        let id = ctx.create_buffer();
        ctx.bind_buffer(gl::ELEMENT_ARRAY_BUFFER, id);
        let indices = [
            0,
            1,
            2,
            0,
            2,
            3,
            base,
            base + 1,
            base + 2,
            base,
            base + 2,
            base + 3,
        ];
        ctx.buffer_data(
            gl::ELEMENT_ARRAY_BUFFER,
            bytemuck::cast_slice(&indices),
            gl::STATIC_DRAW,
        );
        id
    };
    let first = make_indices(&mut ctx, 4);
    let second = make_indices(&mut ctx, 8);
    ctx.clear(gl::COLOR_BUFFER_BIT);
    // 相邻命令依次只改变颜色、索引偏移、顶点偏移和索引缓冲对象。
    for (ebo, index_offset, vertex_offset, rgb) in [
        (first, 0, 0, [1., 1., 1.]),
        (first, 0, 0, [1., 0., 0.]),
        (first, 12, 0, [0., 1., 0.]),
        (first, 12, 32, [0., 0., 1.]),
        (second, 12, 32, [1., 0., 1.]),
    ] {
        ctx.vertex_attrib_pointer(0, 2, gl::FLOAT, false, 0, vertex_offset, false);
        ctx.bind_buffer(gl::ELEMENT_ARRAY_BUFFER, ebo);
        ctx.set_uniform_floats(prog, color, 4, &[rgb[0], rgb[1], rgb[2], 1.0]);
        ctx.draw_elements_instanced(gl::TRIANGLES, 6, gl::UNSIGNED_SHORT, index_offset, 1);
    }
    assert_eq!(ctx.pending.as_ref().expect("batch").draws.len(), 5);
    let (_, _, pixels) = ctx.readback(false).expect("readback").expect("frame");
    for (x, rgba) in [
        (2, [255, 0, 0, 255]),
        (6, [0, 255, 0, 255]),
        (10, [0, 0, 255, 255]),
        (14, [255, 0, 255, 255]),
    ] {
        let pos = (4 * 16 + x) * 4;
        assert_eq!(&pixels[pos..pos + 4], &rgba);
    }
    assert_eq!(ctx.get_error(), gl::NO_ERROR);
}
