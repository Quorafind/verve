//! WebGL buffer, VAO, vertex attribute, texture, sampler, framebuffer, renderbuffer, and
//! WebGL2 sync/query bindings.

use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::native::{arg, list_of};
use verve_gpu::webgl::constants as gl;

use crate::bind::{Kind, Method, handle_of, native_instance};
use crate::canvas::image::unpremultiply;
use crate::canvas::pixels::image_data_pixels;
use crate::canvas::source::source_pixmap;
use crate::state::shared;

use super::gl_id;
use super::shaders::extract_f32_slice;

pub const RESOURCE_METHODS: &[Method] = &[
    // Buffers
    ("createBuffer", 0, create_buffer),
    ("deleteBuffer", 1, delete_buffer),
    ("isBuffer", 1, is_buffer),
    ("bindBuffer", 2, bind_buffer),
    ("bindBufferBase", 3, bind_buffer_base),
    ("bindBufferRange", 5, bind_buffer_range),
    ("bufferData", 3, buffer_data),
    ("bufferSubData", 3, buffer_sub_data),
    ("copyBufferSubData", 5, copy_buffer_sub_data),
    ("getBufferParameter", 2, get_buffer_parameter),
    // VAO & Vertex Attributes
    ("createVertexArray", 0, create_vao),
    ("deleteVertexArray", 1, delete_vao),
    ("isVertexArray", 1, is_vao),
    ("bindVertexArray", 1, bind_vao),
    ("enableVertexAttribArray", 1, |t, a, cx| {
        set_attrib_enabled(t, a, cx, true)
    }),
    ("disableVertexAttribArray", 1, |t, a, cx| {
        set_attrib_enabled(t, a, cx, false)
    }),
    ("vertexAttribPointer", 6, |t, a, cx| {
        vertex_attrib_ptr(t, a, cx, false)
    }),
    ("vertexAttribIPointer", 5, |t, a, cx| {
        vertex_attrib_ptr(t, a, cx, true)
    }),
    ("vertexAttribDivisor", 2, vertex_attrib_divisor),
    ("vertexAttrib1f", 2, |t, a, cx| vertex_attrib_f(t, a, cx, 1)),
    ("vertexAttrib2f", 3, |t, a, cx| vertex_attrib_f(t, a, cx, 2)),
    ("vertexAttrib3f", 4, |t, a, cx| vertex_attrib_f(t, a, cx, 3)),
    ("vertexAttrib4f", 5, |t, a, cx| vertex_attrib_f(t, a, cx, 4)),
    ("vertexAttrib1fv", 2, |t, a, cx| {
        vertex_attrib_fv(t, a, cx, 1)
    }),
    ("vertexAttrib2fv", 2, |t, a, cx| {
        vertex_attrib_fv(t, a, cx, 2)
    }),
    ("vertexAttrib3fv", 2, |t, a, cx| {
        vertex_attrib_fv(t, a, cx, 3)
    }),
    ("vertexAttrib4fv", 2, |t, a, cx| {
        vertex_attrib_fv(t, a, cx, 4)
    }),
    ("getVertexAttrib", 2, |_, _, _| Ok(JsValue::null())),
    ("getVertexAttribOffset", 2, |_, _, _| Ok(0.into())),
    // Textures & Samplers
    ("createTexture", 0, create_texture),
    ("deleteTexture", 1, delete_texture),
    ("isTexture", 1, is_texture),
    ("activeTexture", 1, active_texture),
    ("bindTexture", 2, bind_texture),
    ("texParameteri", 3, tex_parameter),
    ("texParameterf", 3, tex_parameter),
    ("getTexParameter", 2, |_, _, _| Ok(0.into())),
    ("texImage2D", 6, tex_image_2d),
    ("texSubImage2D", 7, tex_sub_image_2d),
    ("texStorage2D", 5, tex_storage_2d),
    ("texImage3D", 10, |_, _, _| Ok(JsValue::undefined())),
    ("texSubImage3D", 11, |_, _, _| Ok(JsValue::undefined())),
    ("texStorage3D", 6, |_, _, _| Ok(JsValue::undefined())),
    (
        "compressedTexImage2D",
        7,
        |_, _, _| Ok(JsValue::undefined()),
    ),
    ("compressedTexSubImage2D", 8, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("copyTexImage2D", 8, |_, _, _| Ok(JsValue::undefined())),
    ("copyTexSubImage2D", 8, |_, _, _| Ok(JsValue::undefined())),
    ("generateMipmap", 1, generate_mipmap),
    ("createSampler", 0, create_sampler),
    ("deleteSampler", 1, delete_sampler),
    ("isSampler", 1, is_sampler),
    ("bindSampler", 2, bind_sampler),
    ("samplerParameteri", 3, sampler_parameter),
    ("samplerParameterf", 3, sampler_parameter),
    // Framebuffers & Renderbuffers
    ("createFramebuffer", 0, create_framebuffer),
    ("deleteFramebuffer", 1, delete_framebuffer),
    ("isFramebuffer", 1, is_framebuffer),
    ("bindFramebuffer", 2, bind_framebuffer),
    ("framebufferTexture2D", 5, framebuffer_texture_2d),
    ("framebufferRenderbuffer", 4, framebuffer_renderbuffer),
    ("framebufferTextureLayer", 5, framebuffer_texture_layer),
    ("checkFramebufferStatus", 1, check_framebuffer_status),
    ("drawBuffers", 1, draw_buffers),
    ("readBuffer", 1, |_, _, _| Ok(JsValue::undefined())),
    ("invalidateFramebuffer", 2, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("invalidateSubFramebuffer", 6, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("createRenderbuffer", 0, create_renderbuffer),
    ("deleteRenderbuffer", 1, delete_renderbuffer),
    ("isRenderbuffer", 1, is_renderbuffer),
    ("bindRenderbuffer", 2, bind_renderbuffer),
    ("renderbufferStorage", 4, renderbuffer_storage),
    ("renderbufferStorageMultisample", 5, renderbuffer_storage_ms),
    ("getRenderbufferParameter", 2, |_, _, _| Ok(0.into())),
    // Sync, Query, TransformFeedback stubs (WebGL2 feature checks)
    ("fenceSync", 2, |_, _, cx| {
        Ok(native_instance(cx, "WebGLSync", Kind::WebGlSync, 1).into())
    }),
    ("isSync", 1, |_, args, _| {
        Ok(handle_of(&arg(args, 0), Kind::WebGlSync).is_some().into())
    }),
    ("deleteSync", 1, |_, _, _| Ok(JsValue::undefined())),
    ("clientWaitSync", 3, |_, _, _| Ok(0x911Au32.into())),
    ("waitSync", 3, |_, _, _| Ok(JsValue::undefined())),
    ("getSyncParameter", 2, |_, _, _| Ok(0x9119u32.into())),
    ("createQuery", 0, |_, _, cx| {
        Ok(native_instance(cx, "WebGLQuery", Kind::WebGlQuery, 1).into())
    }),
    ("deleteQuery", 1, |_, _, _| Ok(JsValue::undefined())),
    ("isQuery", 1, |_, args, _| {
        Ok(handle_of(&arg(args, 0), Kind::WebGlQuery).is_some().into())
    }),
    ("beginQuery", 2, |_, _, _| Ok(JsValue::undefined())),
    ("endQuery", 1, |_, _, _| Ok(JsValue::undefined())),
    ("getQueryParameter", 2, |_, _, _| Ok(true.into())),
    ("createTransformFeedback", 0, |_, _, cx| {
        Ok(native_instance(
            cx,
            "WebGLTransformFeedback",
            Kind::WebGlTransformFeedback,
            1,
        )
        .into())
    }),
    ("deleteTransformFeedback", 1, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("bindTransformFeedback", 2, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("beginTransformFeedback", 1, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    (
        "endTransformFeedback",
        0,
        |_, _, _| Ok(JsValue::undefined()),
    ),
    ("transformFeedbackVaryings", 3, |_, _, _| {
        Ok(JsValue::undefined())
    }),
];

// ─── Buffers ────────────────────────────────────────────────────────────────────────────────

fn create_buffer(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let bid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_buffer());
    Ok(native_instance(context, "WebGLBuffer", Kind::WebGlBuffer, bid).into())
}

fn delete_buffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(bid) = handle_of(&arg(args, 0), Kind::WebGlBuffer)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_buffer(bid);
    }
    Ok(JsValue::undefined())
}

fn is_buffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlBuffer).is_some_and(|bid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.buffers.contains_key(&bid))
    });
    Ok(ok.into())
}

fn bind_buffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let bid = handle_of(&arg(args, 1), Kind::WebGlBuffer).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_buffer(target, bid);
    }
    Ok(JsValue::undefined())
}

fn bind_buffer_base(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let index = arg(args, 1).to_u32(context)?;
    let bid = handle_of(&arg(args, 2), Kind::WebGlBuffer).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_buffer_base(target, index, bid);
    }
    Ok(JsValue::undefined())
}

fn bind_buffer_range(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let index = arg(args, 1).to_u32(context)?;
    let bid = handle_of(&arg(args, 2), Kind::WebGlBuffer).unwrap_or(0);
    let offset = arg(args, 3).to_number(context)?.max(0.0) as u64;
    let size = arg(args, 4).to_number(context)?.max(0.0) as u64;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_buffer_range(target, index, bid, offset, size);
    }
    Ok(JsValue::undefined())
}

fn buffer_data(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let src = arg(args, 1);
    let usage = arg(args, 2).to_u32(context)?;
    if src.is_number() {
        let len = src.to_number(context)?.max(0.0) as usize;
        if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
            g.buffer_data_empty(target, len, usage);
        }
        return Ok(JsValue::undefined());
    }
    let state = shared(context);
    with_buffer_bytes(&src, &arg(args, 3), &arg(args, 4), context, |slice| {
        if let Some(g) = state.borrow_mut().canvas.gpu.webgl.get_mut(&id) {
            g.buffer_data(target, slice, usage);
        }
    })?;
    Ok(JsValue::undefined())
}

fn buffer_sub_data(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let dst_off = arg(args, 1).to_number(context)?.max(0.0) as usize;
    let state = shared(context);
    with_buffer_bytes(
        &arg(args, 2),
        &arg(args, 3),
        &arg(args, 4),
        context,
        |slice| {
            if let Some(g) = state.borrow_mut().canvas.gpu.webgl.get_mut(&id) {
                g.buffer_sub_data(target, dst_off, slice);
            }
        },
    )?;
    Ok(JsValue::undefined())
}

fn copy_buffer_sub_data(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let read_target = arg(args, 0).to_u32(context)?;
    let write_target = arg(args, 1).to_u32(context)?;
    let read_off = arg(args, 2).to_number(context)?.max(0.0) as usize;
    let write_off = arg(args, 3).to_number(context)?.max(0.0) as usize;
    let size = arg(args, 4).to_number(context)?.max(0.0) as usize;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let src_id = g.bound_buffer_for(read_target);
        if let Some(bytes) = g
            .buffers
            .get(&src_id)
            .and_then(|b| b.cpu_data.get(read_off..read_off + size))
            .map(|s| s.to_vec())
        {
            g.buffer_sub_data(write_target, write_off, &bytes);
        }
    }
    Ok(JsValue::undefined())
}

fn get_buffer_parameter(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let pname = arg(args, 1).to_u32(context)?;
    let state = shared(context);
    let state = state.borrow();
    let Some(g) = state.canvas.gpu.webgl.get(&id) else {
        return Ok(JsValue::null());
    };
    let bid = g.bound_buffer_for(target);
    let Some(buf) = g.buffers.get(&bid) else {
        return Ok(JsValue::null());
    };
    Ok(match pname {
        gl::BUFFER_SIZE => (buf.cpu_data.len() as u32).into(),
        gl::BUFFER_USAGE => buf.usage.into(),
        _ => JsValue::null(),
    })
}

// 借用期间仅调用同步 GPU 上传，不能执行 JS 或保留底层视图。带偏移的重载
// 仍在转换参数前取得快照，避免 valueOf 在同一缓冲区上重入。
fn with_buffer_bytes(
    src: &JsValue,
    off_arg: &JsValue,
    len_arg: &JsValue,
    context: &mut Context,
    mut upload: impl FnMut(&[u8]),
) -> JsResult<()> {
    if off_arg.is_undefined()
        && len_arg.is_undefined()
        && let Some(view) = src.as_object()
        && boa_engine::object::cell::cell_view_byte_slice_with(view.cell_ptr(), &mut upload)
            .is_some()
    {
        return Ok(());
    }
    let Some(bytes) = verve::encoding::bytes_of(src, context)? else {
        upload(&[]);
        return Ok(());
    };
    let elem_size = src
        .as_object()
        .and_then(|o| o.get(js_string!("BYTES_PER_ELEMENT"), context).ok())
        .and_then(|v| v.as_number())
        .map_or(1, |n| (n as usize).max(1));
    let start = if off_arg.is_undefined() {
        0
    } else {
        (off_arg.to_number(context)?.max(0.0) as usize).saturating_mul(elem_size)
    };
    let len = if len_arg.is_undefined() {
        bytes.len().saturating_sub(start)
    } else {
        let n = len_arg.to_number(context)?.max(0.0) as usize;
        if n == 0 {
            bytes.len().saturating_sub(start)
        } else {
            n.saturating_mul(elem_size)
        }
    };
    let end = start.saturating_add(len).min(bytes.len());
    upload(&bytes[start.min(end)..end]);
    Ok(())
}

// ─── VAO & Vertex Attributes ────────────────────────────────────────────────────────────────

fn create_vao(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let vid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_vao());
    Ok(native_instance(
        context,
        "WebGLVertexArrayObject",
        Kind::WebGlVertexArrayObject,
        vid,
    )
    .into())
}

fn delete_vao(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(vid) = handle_of(&arg(args, 0), Kind::WebGlVertexArrayObject)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_vao(vid);
    }
    Ok(JsValue::undefined())
}

fn is_vao(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlVertexArrayObject).is_some_and(|vid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.vaos.contains_key(&vid))
    });
    Ok(ok.into())
}

fn bind_vao(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let vid = handle_of(&arg(args, 0), Kind::WebGlVertexArrayObject).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_vao(vid);
    }
    Ok(JsValue::undefined())
}

fn set_attrib_enabled(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    enabled: bool,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let idx = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.enable_vertex_attrib_array(idx, enabled);
    }
    Ok(JsValue::undefined())
}

fn vertex_attrib_ptr(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    integer: bool,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let index = arg(args, 0).to_u32(context)?;
    let size = arg(args, 1).to_u32(context)?;
    let gl_type = arg(args, 2).to_u32(context)?;
    let (normalized, stride, offset) = if integer {
        (
            false,
            arg(args, 3).to_u32(context)?,
            arg(args, 4).to_number(context)?.max(0.0) as u64,
        )
    } else {
        (
            arg(args, 3).to_boolean(),
            arg(args, 4).to_u32(context)?,
            arg(args, 5).to_number(context)?.max(0.0) as u64,
        )
    };
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.vertex_attrib_pointer(index, size, gl_type, normalized, stride, offset, integer);
    }
    Ok(JsValue::undefined())
}

fn vertex_attrib_divisor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let index = arg(args, 0).to_u32(context)?;
    let divisor = arg(args, 1).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.vertex_attrib_divisor(index, divisor);
    }
    Ok(JsValue::undefined())
}

fn vertex_attrib_f(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    comps: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let idx = arg(args, 0).to_u32(context)? as usize;
    let mut val = [0.0, 0.0, 0.0, 1.0];
    for (i, slot) in val.iter_mut().take(comps).enumerate() {
        *slot = arg(args, i + 1).to_number(context)? as f32;
    }
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_generic_attrib(idx, val);
    }
    Ok(JsValue::undefined())
}

fn vertex_attrib_fv(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    comps: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let idx = arg(args, 0).to_u32(context)? as usize;
    let data = extract_f32_slice(
        &arg(args, 1),
        &JsValue::undefined(),
        &JsValue::undefined(),
        context,
    )?;
    let mut val = [0.0, 0.0, 0.0, 1.0];
    for (i, slot) in val.iter_mut().take(comps.min(data.len())).enumerate() {
        *slot = data[i];
    }
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_generic_attrib(idx, val);
    }
    Ok(JsValue::undefined())
}

// ─── Textures & Samplers ────────────────────────────────────────────────────────────────────

fn create_texture(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let tid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_texture());
    Ok(native_instance(context, "WebGLTexture", Kind::WebGlTexture, tid).into())
}

fn delete_texture(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(tid) = handle_of(&arg(args, 0), Kind::WebGlTexture)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_texture(tid);
    }
    Ok(JsValue::undefined())
}

fn is_texture(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlTexture).is_some_and(|tid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.textures.contains_key(&tid))
    });
    Ok(ok.into())
}

fn active_texture(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let unit = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.active_texture(unit);
    }
    Ok(JsValue::undefined())
}

fn bind_texture(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let tid = handle_of(&arg(args, 1), Kind::WebGlTexture).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_texture(target, tid);
    }
    Ok(JsValue::undefined())
}

fn tex_parameter(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let pname = arg(args, 1).to_u32(context)?;
    let param = arg(args, 2).to_number(context)? as f32;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.tex_parameter(target, pname, param);
    }
    Ok(JsValue::undefined())
}

fn tex_image_2d(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let level = arg(args, 1).to_u32(context)?;
    let internal_format = arg(args, 2).to_u32(context)?;
    let size = if args.len() == 6 {
        None
    } else {
        Some((arg(args, 3).to_u32(context)?, arg(args, 4).to_u32(context)?))
    };
    let pos = if size.is_some() { 6 } else { 3 };
    let format = arg(args, pos).to_u32(context)?;
    let pixel_type = arg(args, pos + 1).to_u32(context)?;
    let src = arg(args, pos + 2);
    let state = shared(context);
    let start = super::trace::start();
    let upload = |w, h, pixels: Option<&[u8]>, kind| {
        if let Some(g) = state.borrow_mut().canvas.gpu.webgl.get_mut(&id) {
            g.tex_image_2d(
                target,
                level,
                internal_format,
                w,
                h,
                format,
                pixel_type,
                pixels,
            );
            if let Some(t) = start {
                super::trace::record(t, id, "image", kind, pixels.map_or(0, <[u8]>::len));
            }
        }
    };
    if let Some((w, h)) = size
        && src.is_null_or_undefined()
    {
        upload(w, h, None, "empty");
    } else {
        with_texture_pixels(&src, size, &arg(args, 9), context, |w, h, px, kind| {
            upload(w, h, Some(px), kind)
        })?;
    }
    Ok(JsValue::undefined())
}

fn tex_sub_image_2d(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let level = arg(args, 1).to_u32(context)?;
    let xoff = arg(args, 2).to_u32(context)?;
    let yoff = arg(args, 3).to_u32(context)?;
    let size = if args.len() == 7 {
        None
    } else {
        Some((arg(args, 4).to_u32(context)?, arg(args, 5).to_u32(context)?))
    };
    let pos = if size.is_some() { 6 } else { 4 };
    let format = arg(args, pos).to_u32(context)?;
    let pixel_type = arg(args, pos + 1).to_u32(context)?;
    let state = shared(context);
    let start = super::trace::start();
    with_texture_pixels(
        &arg(args, pos + 2),
        size,
        &arg(args, 9),
        context,
        |w, h, px, kind| {
            if let Some(g) = state.borrow_mut().canvas.gpu.webgl.get_mut(&id) {
                g.tex_sub_image_2d(target, level, xoff, yoff, w, h, format, pixel_type, px);
                if let Some(t) = start {
                    super::trace::record(t, id, "subimage", kind, px.len());
                }
            }
        },
    )?;
    Ok(JsValue::undefined())
}

// Canvas 导出的副本可原地去预乘。共享的位图只有在确实需要改动时才复制。
fn straight_pixels(pixmap: &mut std::sync::Arc<tiny_skia::Pixmap>) -> &[u8] {
    use std::sync::Arc;
    if Arc::get_mut(pixmap).is_none()
        && pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| matches!(px[3], 0 | 255))
    {
        return pixmap.data();
    }
    let bytes = Arc::make_mut(pixmap).data_mut();
    unpremultiply(bytes);
    bytes
}

fn with_texture_pixels(
    source: &JsValue,
    size: Option<(u32, u32)>,
    offset: &JsValue,
    context: &mut Context,
    mut upload: impl FnMut(u32, u32, &[u8], &'static str),
) -> JsResult<()> {
    if let Some(mut src) = source_pixmap(source, context)? {
        let (w, h) = size.unwrap_or_else(|| (src.pixmap.width(), src.pixmap.height()));
        upload(w, h, straight_pixels(&mut src.pixmap), "pixmap");
    } else if let Some((w, h, bytes)) = image_data_pixels(source, context)? {
        let (w, h) = size.unwrap_or((w, h));
        upload(w, h, &bytes, "data");
    } else if let Some((w, h)) = size {
        with_buffer_bytes(source, offset, &JsValue::undefined(), context, |px| {
            upload(w, h, px, "buffer")
        })?;
    }
    Ok(())
}

fn tex_storage_2d(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let levels = arg(args, 1).to_u32(context)?;
    let internal_format = arg(args, 2).to_u32(context)?;
    let width = arg(args, 3).to_u32(context)?;
    let height = arg(args, 4).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.tex_storage_2d(target, levels, internal_format, width, height);
    }
    Ok(JsValue::undefined())
}

fn generate_mipmap(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.generate_mipmap(target);
    }
    Ok(JsValue::undefined())
}

fn create_sampler(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let sid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_sampler());
    Ok(native_instance(context, "WebGLSampler", Kind::WebGlSampler, sid).into())
}

fn delete_sampler(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(sid) = handle_of(&arg(args, 0), Kind::WebGlSampler)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_sampler(sid);
    }
    Ok(JsValue::undefined())
}

fn is_sampler(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlSampler).is_some_and(|sid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.samplers.contains_key(&sid))
    });
    Ok(ok.into())
}

fn bind_sampler(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let unit = arg(args, 0).to_u32(context)?;
    let sid = handle_of(&arg(args, 1), Kind::WebGlSampler).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_sampler(unit, sid);
    }
    Ok(JsValue::undefined())
}

fn sampler_parameter(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(sid) = handle_of(&arg(args, 0), Kind::WebGlSampler) else {
        return Ok(JsValue::undefined());
    };
    let pname = arg(args, 1).to_u32(context)?;
    let param = arg(args, 2).to_number(context)? as f32;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.sampler_parameter(sid, pname, param);
    }
    Ok(JsValue::undefined())
}

// ─── Framebuffers & Renderbuffers ───────────────────────────────────────────────────────────

fn create_framebuffer(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let fid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_framebuffer());
    Ok(native_instance(context, "WebGLFramebuffer", Kind::WebGlFramebuffer, fid).into())
}

fn delete_framebuffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(fid) = handle_of(&arg(args, 0), Kind::WebGlFramebuffer)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_framebuffer(fid);
    }
    Ok(JsValue::undefined())
}

fn is_framebuffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlFramebuffer).is_some_and(|fid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.fbos.contains_key(&fid))
    });
    Ok(ok.into())
}

fn bind_framebuffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let fid = handle_of(&arg(args, 1), Kind::WebGlFramebuffer).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_framebuffer(target, fid);
    }
    Ok(JsValue::undefined())
}

fn framebuffer_texture_2d(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let attachment = arg(args, 1).to_u32(context)?;
    let textarget = arg(args, 2).to_u32(context)?;
    let tid = handle_of(&arg(args, 3), Kind::WebGlTexture).unwrap_or(0);
    let level = arg(args, 4).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.framebuffer_texture_2d(target, attachment, textarget, tid, level);
    }
    Ok(JsValue::undefined())
}

fn framebuffer_texture_layer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let attachment = arg(args, 1).to_u32(context)?;
    let tid = handle_of(&arg(args, 2), Kind::WebGlTexture).unwrap_or(0);
    let level = arg(args, 3).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.framebuffer_texture_2d(target, attachment, gl::TEXTURE_2D, tid, level);
    }
    Ok(JsValue::undefined())
}

fn framebuffer_renderbuffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let attachment = arg(args, 1).to_u32(context)?;
    let rid = handle_of(&arg(args, 3), Kind::WebGlRenderbuffer).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.framebuffer_renderbuffer(target, attachment, rid);
    }
    Ok(JsValue::undefined())
}

fn check_framebuffer_status(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let target = arg(args, 0).to_u32(context)?;
    let status = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .map_or(0, |g| g.check_framebuffer_status(target));
    Ok(status.into())
}

fn draw_buffers(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mut bufs = Vec::new();
    for item in list_of(&arg(args, 0), context)? {
        bufs.push(item.to_u32(context)?);
    }
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.draw_buffers(&bufs);
    }
    Ok(JsValue::undefined())
}

fn create_renderbuffer(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let rid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_renderbuffer());
    Ok(native_instance(context, "WebGLRenderbuffer", Kind::WebGlRenderbuffer, rid).into())
}

fn delete_renderbuffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(rid) = handle_of(&arg(args, 0), Kind::WebGlRenderbuffer)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_renderbuffer(rid);
    }
    Ok(JsValue::undefined())
}

fn is_renderbuffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlRenderbuffer).is_some_and(|rid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.rbos.contains_key(&rid))
    });
    Ok(ok.into())
}

fn bind_renderbuffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let rid = handle_of(&arg(args, 1), Kind::WebGlRenderbuffer).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.bind_renderbuffer(rid);
    }
    Ok(JsValue::undefined())
}

fn renderbuffer_storage(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let internal_format = arg(args, 1).to_u32(context)?;
    let width = arg(args, 2).to_u32(context)?;
    let height = arg(args, 3).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.renderbuffer_storage(internal_format, width, height);
    }
    Ok(JsValue::undefined())
}

fn renderbuffer_storage_ms(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let internal_format = arg(args, 2).to_u32(context)?;
    let width = arg(args, 3).to_u32(context)?;
    let height = arg(args, 4).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.renderbuffer_storage(internal_format, width, height);
    }
    Ok(JsValue::undefined())
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    use std::sync::Arc;
    use tiny_skia::Pixmap;

    #[test]
    fn view_stays_within_its_byte_range_and_offsets_are_in_elements() {
        let mut runtime = verve::Runtime::new();
        let view = runtime
            .eval("new Uint16Array([9, 3, 5, 7, 11]).subarray(1, 4)")
            .unwrap();
        let undef = JsValue::undefined();
        let mut calls = 0;
        let mut check = |off: JsValue, len: JsValue, words: &[u16]| {
            with_buffer_bytes(&view, &off, &len, runtime.context(), |bytes| {
                calls += 1;
                assert_eq!(
                    bytes,
                    words
                        .iter()
                        .flat_map(|v| v.to_ne_bytes())
                        .collect::<Vec<_>>()
                );
            })
            .unwrap();
        };
        check(undef.clone(), undef.clone(), &[3, 5, 7]);
        check(1.into(), 1.into(), &[5]);
        check(1.into(), 0.into(), &[5, 7]);
        check(99.into(), undef, &[]);
        assert_eq!(calls, 4);
    }

    #[test]
    fn pixmap_upload_only_writes_to_the_private_copy() {
        let mut canvas = Pixmap::new(2, 1).unwrap();
        canvas
            .data_mut()
            .copy_from_slice(&[0, 0, 0, 0, 7, 8, 9, 255]);
        let mut image = Arc::new(canvas);
        let ptr = image.data().as_ptr();
        let sibling = image.clone();
        assert_eq!(straight_pixels(&mut image).as_ptr(), ptr);
        drop(sibling);
        Arc::get_mut(&mut image).unwrap().data_mut()[..4].copy_from_slice(&[32, 16, 64, 128]);
        let mut private = image.clone();
        assert_eq!(&straight_pixels(&mut private)[..4], &[64, 32, 128, 128]);
        assert_eq!(&image.data()[..4], &[32, 16, 64, 128]);
        let ptr = image.data().as_ptr();
        assert_eq!(straight_pixels(&mut image).as_ptr(), ptr);
        assert_eq!(image.data(), private.data());
    }
}
