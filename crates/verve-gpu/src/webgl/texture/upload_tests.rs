use super::{gl, resolve_texture_format, unpack_pixels, upload_pixels};
use crate::webgl::{WebGlContext, state::WebGlAttributes};
use std::borrow::Cow;

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

#[test]
fn padded_upload_borrows_through_the_final_texel_but_unpack_stays_tight() {
    let pixels = [3, 4, 5, 255, 91, 92, 93, 94, 6, 7, 8, 255, 99, 100];
    let dst = resolve_texture_format(gl::RGBA8, gl::RGBA, gl::UNSIGNED_BYTE);
    let upload = upload_pixels(
        &pixels,
        1,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        dst,
        false,
        false,
        8,
    );
    assert!(matches!(upload.bytes, Cow::Borrowed(_)));
    assert_eq!(upload.bytes_per_row, 8);
    assert_eq!(upload.bytes.as_ref(), &pixels[..12]);
    let packed = unpack_pixels(
        &pixels,
        1,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        dst,
        false,
        false,
        8,
    );
    assert_eq!(packed, [3, 4, 5, 255, 6, 7, 8, 255]);
    let short = upload_pixels(
        &pixels[..11],
        1,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        dst,
        false,
        false,
        8,
    );
    assert!(matches!(short.bytes, Cow::Owned(_)));
    assert_eq!(short.bytes_per_row, 4);
    assert_eq!(short.bytes.as_ref(), &[3, 4, 5, 255, 6, 7, 8, 0]);
}

#[test]
fn direct_upload_keeps_flip_and_premultiply_exact() {
    let dst = resolve_texture_format(gl::RGBA8, gl::RGBA, gl::UNSIGNED_BYTE);
    let identity = upload_pixels(&RED, 1, 1, gl::RGBA, gl::UNSIGNED_BYTE, dst, true, true, 8);
    assert!(matches!(identity.bytes, Cow::Borrowed(_)));
    assert_eq!(identity.bytes.as_ref(), &RED);
    let pixels = [1, 2, 3, 0, 90, 91, 92, 93, 255, 128, 64, 128];
    let transformed = upload_pixels(
        &pixels,
        1,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        dst,
        true,
        true,
        8,
    );
    assert_eq!(transformed.bytes_per_row, 4);
    assert_eq!(transformed.bytes.as_ref(), &[128, 64, 32, 128, 0, 0, 0, 0]);
}

fn textured_triangle(ctx: &mut WebGlContext) {
    let prog = ctx.create_program();
    for (kind, source) in [
        (
            gl::VERTEX_SHADER,
            "#version 300 es\nin vec2 aPos; void main() { gl_Position = vec4(aPos, 0.0, 1.0); }",
        ),
        (
            gl::FRAGMENT_SHADER,
            "#version 300 es\nprecision highp float; uniform sampler2D uTex; out vec4 outColor; void main() { outColor = texture(uTex, vec2(0.5, 0.5)); }",
        ),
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
    ctx.use_program(prog);
    let vbo = ctx.create_buffer();
    ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
    let verts = [-1.0_f32, -1.0, 3.0, -1.0, -1.0, 3.0];
    ctx.buffer_data(
        gl::ARRAY_BUFFER,
        bytemuck::cast_slice(&verts),
        gl::STATIC_DRAW,
    );
    let pos = ctx.get_attrib_location(prog, "aPos") as u32;
    ctx.enable_vertex_attrib_array(pos, true);
    ctx.vertex_attrib_pointer(pos, 2, gl::FLOAT, false, 8, 0, false);
    let sampler = ctx.get_uniform_index(prog, "uTex").expect("sampler");
    ctx.set_uniform_ints(prog, sampler, 1, &[0]);
}

fn upload(ctx: &mut WebGlContext, id: u32, color: &[u8; 4], sub: bool) {
    ctx.bind_texture(gl::TEXTURE_2D, id);
    if sub {
        ctx.tex_sub_image_2d(
            gl::TEXTURE_2D,
            0,
            0,
            0,
            1,
            1,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            color,
        );
    } else {
        ctx.tex_image_2d(
            gl::TEXTURE_2D,
            0,
            gl::RGBA8,
            1,
            1,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            Some(color),
        );
    }
}

#[test]
fn independent_uploads_keep_draws_batched_and_sampled_uploads_observe_draw_order() {
    let mut ctx = WebGlContext::new(true, 8, 8, WebGlAttributes::default()).expect("context");
    textured_triangle(&mut ctx);
    let source = ctx.create_texture();
    let other = ctx.create_texture();
    upload(&mut ctx, source, &RED, false);
    ctx.tex_parameter(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as f32);
    for (sub, initial, next) in [(false, RED, BLUE), (true, BLUE, RED)] {
        ctx.draw_arrays_instanced(gl::TRIANGLES, 0, 3, 1);
        assert!(ctx.has_pending_draws());
        upload(&mut ctx, other, &initial, sub);
        assert!(ctx.has_pending_draws());
        // 清除绑定缓存不能抹掉待提交绘制对旧像素的依赖。
        ctx.bg0_cache.clear();
        upload(&mut ctx, source, &next, sub);
        assert!(!ctx.has_pending_draws());
        assert_eq!(ctx.read_pixels(4, 4, 1, 1), initial);
    }
    assert_eq!(ctx.get_error(), gl::NO_ERROR);
}

#[test]
fn fbo_clear_is_submitted_before_padded_attachment_upload() {
    let mut ctx = WebGlContext::new(true, 8, 8, WebGlAttributes::default()).expect("context");
    let id = ctx.create_texture();
    ctx.bind_texture(gl::TEXTURE_2D, id);
    ctx.tex_image_2d(
        gl::TEXTURE_2D,
        0,
        gl::RGBA8,
        2,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        None,
    );
    let fbo = ctx.create_framebuffer();
    ctx.bind_framebuffer(gl::FRAMEBUFFER, fbo);
    ctx.framebuffer_texture_2d(
        gl::FRAMEBUFFER,
        gl::COLOR_ATTACHMENT0,
        gl::TEXTURE_2D,
        id,
        0,
    );
    ctx.state.clear_color = [1.0, 0.0, 0.0, 1.0];
    ctx.clear(gl::COLOR_BUFFER_BIT);
    ctx.state.unpack_alignment = 8;
    let pixels = [0, 0, 255, 255, 99, 100, 101, 102, 0, 255, 0, 255];
    ctx.tex_sub_image_2d(
        gl::TEXTURE_2D,
        0,
        0,
        0,
        1,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        &pixels,
    );
    assert_eq!(ctx.read_pixels(0, 0, 1, 1), BLUE);
    assert_eq!(ctx.read_pixels(0, 1, 1, 1), [0, 255, 0, 255]);
    assert_eq!(ctx.read_pixels(1, 1, 1, 1), RED);
}
