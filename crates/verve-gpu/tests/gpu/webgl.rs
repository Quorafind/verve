use verve_gpu::webgl::WebGlContext;
use verve_gpu::webgl::constants as gl;
use verve_gpu::webgl::state::{MAX_TEXTURE_UNITS, MAX_VERTEX_ATTRIBS, WebGlAttributes};
use verve_gpu::webgl::texture::{
    downsample_rgba8, mip_count, resolve_texture_format, unpack_pixels,
};
use verve_gpu::wgpu;

#[test]
fn webgl_error_queue_is_sticky_until_read_and_invalid_targets_record_errors() {
    let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("gl2");
    assert_eq!(ctx.get_error(), gl::NO_ERROR);

    // First error wins until drained by get_error.
    ctx.bind_buffer(0xDEAD, 1);
    ctx.bind_texture(0xBEEF, 1);
    assert_eq!(ctx.get_error(), gl::INVALID_ENUM);
    assert_eq!(ctx.get_error(), gl::NO_ERROR);

    // Out-of-range active texture unit records INVALID_ENUM.
    ctx.active_texture(gl::TEXTURE0 + MAX_TEXTURE_UNITS as u32);
    assert_eq!(ctx.get_error(), gl::INVALID_ENUM);

    // Invalid framebuffer target records INVALID_ENUM.
    ctx.bind_framebuffer(0x9999, 1);
    assert_eq!(ctx.get_error(), gl::INVALID_ENUM);

    // Invalid shader type records INVALID_ENUM and returns 0.
    assert_eq!(ctx.create_shader(0x1234), 0);
    assert_eq!(ctx.get_error(), gl::INVALID_ENUM);

    // Out-of-range vertex attrib index records INVALID_VALUE.
    ctx.enable_vertex_attrib_array(MAX_VERTEX_ATTRIBS as u32, true);
    assert_eq!(ctx.get_error(), gl::INVALID_VALUE);

    // Uploading buffer or texture with nothing bound records INVALID_OPERATION.
    ctx.buffer_data(gl::ARRAY_BUFFER, &[1, 2, 3, 4], gl::STATIC_DRAW);
    assert_eq!(ctx.get_error(), gl::INVALID_OPERATION);
    ctx.tex_image_2d(
        gl::TEXTURE_2D,
        0,
        gl::RGBA,
        2,
        2,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        None,
    );
    assert_eq!(ctx.get_error(), gl::INVALID_OPERATION);
    assert!(
        !ctx.is_gpu_initialized(),
        "pure validation errors must not wake wgpu"
    );
}

#[test]
fn webgl_buffer_sub_data_bounds_and_resource_deletion_unbind_slots() {
    let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("gl2");
    let vbo = ctx.create_buffer();
    let ebo = ctx.create_buffer();
    let vao = ctx.create_vao();
    ctx.bind_vao(vao);
    ctx.bind_buffer(gl::ARRAY_BUFFER, vbo);
    ctx.bind_buffer(gl::ELEMENT_ARRAY_BUFFER, ebo);
    ctx.buffer_data_empty(gl::ARRAY_BUFFER, 8, gl::DYNAMIC_DRAW);
    assert_eq!(ctx.buffers[&vbo].cpu_data, vec![0u8; 8]);

    // In-bounds sub-update succeeds; out-of-bounds update records INVALID_VALUE without mutating.
    ctx.buffer_sub_data(gl::ARRAY_BUFFER, 2, &[10, 20, 30]);
    assert_eq!(ctx.get_error(), gl::NO_ERROR);
    assert_eq!(ctx.buffers[&vbo].cpu_data, vec![0, 0, 10, 20, 30, 0, 0, 0]);

    ctx.buffer_sub_data(gl::ARRAY_BUFFER, 6, &[1, 2, 3]);
    assert_eq!(ctx.get_error(), gl::INVALID_VALUE);
    assert_eq!(ctx.buffers[&vbo].cpu_data, vec![0, 0, 10, 20, 30, 0, 0, 0]);

    // Deleting bound buffers clears global and VAO bindings cleanly.
    ctx.delete_buffer(vbo);
    ctx.delete_buffer(ebo);
    assert_eq!(ctx.bound_buffer_for(gl::ARRAY_BUFFER), 0);
    assert_eq!(ctx.bound_buffer_for(gl::ELEMENT_ARRAY_BUFFER), 0);
    ctx.delete_vao(vao);
    assert_eq!(ctx.state.current_vao, 0);
}

#[test]
fn webgl_framebuffer_texture_sampler_and_shader_link_error_state_machines() {
    let mut ctx = WebGlContext::new(true, 16, 16, WebGlAttributes::default()).expect("gl2");

    // Default framebuffer is always complete; empty custom FBO is incomplete until attached.
    assert_eq!(
        ctx.check_framebuffer_status(gl::FRAMEBUFFER),
        gl::FRAMEBUFFER_COMPLETE
    );
    let fbo = ctx.create_framebuffer();
    ctx.bind_framebuffer(gl::FRAMEBUFFER, fbo);
    assert_eq!(
        ctx.check_framebuffer_status(gl::FRAMEBUFFER),
        gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT
    );

    let tex = ctx.create_texture();
    ctx.bind_texture(gl::TEXTURE_2D, tex);
    let gen0 = ctx.textures[&tex].generation;
    ctx.tex_parameter(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as f32);
    assert!(ctx.textures[&tex].generation > gen0);

    ctx.framebuffer_texture_2d(
        gl::FRAMEBUFFER,
        gl::COLOR_ATTACHMENT0,
        gl::TEXTURE_2D,
        tex,
        0,
    );
    assert_eq!(
        ctx.check_framebuffer_status(gl::FRAMEBUFFER),
        gl::FRAMEBUFFER_COMPLETE
    );

    let sampler = ctx.create_sampler();
    ctx.bind_sampler(0, sampler);
    let sgen0 = ctx.samplers[&sampler].generation;
    ctx.sampler_parameter(sampler, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as f32);
    assert!(ctx.samplers[&sampler].generation > sgen0);
    ctx.delete_sampler(sampler);
    assert_eq!(ctx.state.sampler_units[0], 0);

    ctx.delete_texture(tex);
    assert_eq!(ctx.bound_texture_for(gl::TEXTURE_2D), 0);
    ctx.delete_framebuffer(fbo);
    assert_eq!(ctx.state.draw_fbo, 0);
    assert_eq!(ctx.state.read_fbo, 0);

    // Invalid GLSL produces a compile error log and blocks program linking.
    let vs = ctx.create_shader(gl::VERTEX_SHADER);
    ctx.shader_source(vs, "this is not valid glsl !!!".into());
    ctx.compile_shader(vs);
    assert!(!ctx.shaders[&vs].compiled);
    assert!(!ctx.shaders[&vs].log.is_empty());

    let prog = ctx.create_program();
    ctx.attach_shader(prog, vs);
    ctx.link_program(prog);
    assert!(!ctx.programs[&prog].linked);
    assert!(!ctx.programs[&prog].log.is_empty());
    ctx.attach_shader(prog, 99999);
    assert_eq!(ctx.get_error(), gl::INVALID_VALUE);

    // Resizing updates drawing buffer dimensions cleanly without forcing GPU init.
    ctx.resize(32, 24);
    assert_eq!(ctx.drawing_buffer_size(), (32, 24));
    assert!(!ctx.is_gpu_initialized());
}

#[test]
fn webgl_texture_format_resolution_pixel_unpack_and_mipmaps() {
    let rgba = resolve_texture_format(gl::RGBA8, gl::RGBA, gl::UNSIGNED_BYTE);
    assert_eq!(rgba.wgpu_format, wgpu::TextureFormat::Rgba8Unorm);
    assert_eq!(rgba.dst_bpp, 4);
    assert!(!rgba.is_depth);

    let rgb16f = resolve_texture_format(gl::RGB16F, gl::RGB, gl::HALF_FLOAT);
    assert_eq!(rgb16f.wgpu_format, wgpu::TextureFormat::Rgba16Float);
    assert_eq!(rgb16f.dst_bpp, 8);

    let depth = resolve_texture_format(
        gl::DEPTH24_STENCIL8,
        gl::DEPTH_STENCIL,
        gl::UNSIGNED_INT_24_8,
    );
    assert_eq!(depth.wgpu_format, wgpu::TextureFormat::Depth24PlusStencil8);
    assert!(depth.is_depth);

    // RGB -> RGBA expansion with UNPACK_FLIP_Y and UNPACK_ALIGNMENT = 4 (2px wide => 6B padded to 8B/row).
    let rgb_src = [
        // Row 0: red, green + 2 pad bytes
        255, 0, 0, 0, 255, 0, 0, 0, // Row 1: blue, white + 2 pad bytes
        0, 0, 255, 255, 255, 255, 0, 0,
    ];
    let flipped = unpack_pixels(
        &rgb_src,
        2,
        2,
        gl::RGB,
        gl::UNSIGNED_BYTE,
        rgba,
        true,
        false,
        4,
    );
    assert_eq!(
        flipped,
        vec![
            0, 0, 255, 255, 255, 255, 255, 255, // old row 1 becomes row 0
            255, 0, 0, 255, 0, 255, 0, 255, // old row 0 becomes row 1
        ]
    );

    // Premultiply alpha on RGBA8.
    let straight = [200u8, 100, 50, 128];
    let premul = unpack_pixels(
        &straight,
        1,
        1,
        gl::RGBA,
        gl::UNSIGNED_BYTE,
        rgba,
        false,
        true,
        1,
    );
    assert_eq!(premul, vec![100, 50, 25, 128]);

    // Mipmap count and 2x2 box downsampling.
    assert_eq!(mip_count(1, 1), 1);
    assert_eq!(mip_count(8, 4), 4);
    let src_2x2 = [
        255u8, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 255, 255,
    ];
    let (nw, nh, down) = downsample_rgba8(&src_2x2, 2, 2);
    assert_eq!((nw, nh), (1, 1));
    assert_eq!(down, vec![128, 128, 128, 255]);
}
