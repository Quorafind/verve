//! WebGL state setters, capability queries (`getParameter`, `getShaderPrecisionFormat`),
//! and extension objects (`getExtension`, `getSupportedExtensions`).

use boa_engine::object::builtins::{JsFloat32Array, JsInt32Array};
use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, arg, arg_text, function, js_text};
use verve_gpu::webgl::constants as gl;

use crate::bind::{Kind, Method, native_instance, set};
use crate::state::shared;

use super::gl_id;

pub const STATE_METHODS: &[Method] = &[
    ("getContextAttributes", 0, get_context_attributes),
    ("isContextLost", 0, is_context_lost),
    ("getError", 0, get_error),
    ("finish", 0, flush_gl),
    ("flush", 0, flush_gl),
    ("hint", 2, |_, _, _| Ok(JsValue::undefined())),
    ("lineWidth", 1, |_, _, _| Ok(JsValue::undefined())),
    ("sampleCoverage", 2, |_, _, _| Ok(JsValue::undefined())),
    ("getSupportedExtensions", 0, get_supported_extensions),
    ("getExtension", 1, get_extension),
    ("getParameter", 1, get_parameter),
    ("getShaderPrecisionFormat", 2, get_shader_precision_format),
    ("viewport", 4, viewport),
    ("scissor", 4, scissor),
    ("clearColor", 4, clear_color),
    ("clearDepth", 1, clear_depth),
    ("clearStencil", 1, clear_stencil),
    ("colorMask", 4, color_mask),
    ("depthMask", 1, depth_mask),
    ("depthFunc", 1, depth_func),
    ("depthRange", 2, depth_range),
    ("stencilFunc", 3, stencil_func),
    ("stencilFuncSeparate", 4, stencil_func_separate),
    ("stencilOp", 3, stencil_op),
    ("stencilOpSeparate", 4, stencil_op_separate),
    ("stencilMask", 1, stencil_mask),
    ("stencilMaskSeparate", 2, stencil_mask_separate),
    ("enable", 1, enable),
    ("disable", 1, disable),
    ("isEnabled", 1, is_enabled),
    ("blendColor", 4, blend_color),
    ("blendEquation", 1, blend_equation),
    ("blendEquationSeparate", 2, blend_equation_separate),
    ("blendFunc", 2, blend_func),
    ("blendFuncSeparate", 4, blend_func_separate),
    ("cullFace", 1, cull_face),
    ("frontFace", 1, front_face),
    ("polygonOffset", 2, polygon_offset),
    ("pixelStorei", 2, pixel_storei),
];

fn get_context_attributes(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let attrs = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .map(|g| g.attrs);
    let Some(a) = attrs else {
        return Ok(JsValue::null());
    };
    let obj = native::object(context);
    set(&obj, "alpha", a.alpha, context)?;
    set(&obj, "depth", a.depth, context)?;
    set(&obj, "stencil", a.stencil, context)?;
    set(&obj, "antialias", a.antialias, context)?;
    set(&obj, "premultipliedAlpha", a.premultiplied_alpha, context)?;
    set(
        &obj,
        "preserveDrawingBuffer",
        a.preserve_drawing_buffer,
        context,
    )?;
    set(&obj, "powerPreference", js_text("default"), context)?;
    set(&obj, "failIfMajorPerformanceCaveat", false, context)?;
    set(&obj, "desynchronized", false, context)?;
    Ok(obj.into())
}

fn is_context_lost(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let lost = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .is_none_or(|g| g.context_lost);
    Ok(lost.into())
}

fn get_error(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let err = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(gl::CONTEXT_LOST_WEBGL, |g| g.get_error());
    Ok(err.into())
}

fn flush_gl(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.flush_pending();
    }
    Ok(JsValue::undefined())
}

fn get_supported_extensions(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let list: Vec<JsValue> = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .map(|g| {
            g.supported_extensions()
                .iter()
                .map(|s| js_text(s))
                .collect()
        })
        .unwrap_or_default();
    Ok(native::array(context, list))
}

#[allow(clippy::too_many_lines)]
fn get_extension(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let name = arg_text(args, 0, context)?;
    let supported = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .is_some_and(|g| {
            g.supported_extensions()
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&name))
        });
    if !supported {
        return Ok(JsValue::null());
    }
    let ext = native::object(context);
    match name.to_ascii_lowercase().as_str() {
        "webgl_debug_renderer_info" => {
            set(
                &ext,
                "UNMASKED_VENDOR_WEBGL",
                gl::UNMASKED_VENDOR_WEBGL,
                context,
            )?;
            set(
                &ext,
                "UNMASKED_RENDERER_WEBGL",
                gl::UNMASKED_RENDERER_WEBGL,
                context,
            )?;
        }
        "ext_texture_filter_anisotropic" => {
            set(
                &ext,
                "TEXTURE_MAX_ANISOTROPY_EXT",
                gl::TEXTURE_MAX_ANISOTROPY_EXT,
                context,
            )?;
            set(
                &ext,
                "MAX_TEXTURE_MAX_ANISOTROPY_EXT",
                gl::MAX_TEXTURE_MAX_ANISOTROPY_EXT,
                context,
            )?;
        }
        "oes_texture_half_float" => {
            set(&ext, "HALF_FLOAT_OES", gl::HALF_FLOAT_OES, context)?;
        }
        "oes_vertex_array_object" => {
            set(
                &ext,
                "VERTEX_ARRAY_BINDING_OES",
                gl::VERTEX_ARRAY_BINDING,
                context,
            )?;
            let gl_obj = this.clone();
            for (ext_name, method) in [
                ("createVertexArrayOES", "createVertexArray"),
                ("deleteVertexArrayOES", "deleteVertexArray"),
                ("isVertexArrayOES", "isVertexArray"),
                ("bindVertexArrayOES", "bindVertexArray"),
            ] {
                let f = forward_method(context, ext_name, gl_obj.clone(), method);
                set(&ext, ext_name, f, context)?;
            }
        }
        "angle_instanced_arrays" => {
            set(
                &ext,
                "VERTEX_ATTRIB_ARRAY_DIVISOR_ANGLE",
                0x88FEu32,
                context,
            )?;
            let gl_obj = this.clone();
            for (ext_name, method) in [
                ("drawArraysInstancedANGLE", "drawArraysInstanced"),
                ("drawElementsInstancedANGLE", "drawElementsInstanced"),
                ("vertexAttribDivisorANGLE", "vertexAttribDivisor"),
            ] {
                let f = forward_method(context, ext_name, gl_obj.clone(), method);
                set(&ext, ext_name, f, context)?;
            }
        }
        "webgl_draw_buffers" => {
            for i in 0..8u32 {
                set(
                    &ext,
                    &format!("COLOR_ATTACHMENT{i}_WEBGL"),
                    gl::COLOR_ATTACHMENT0 + i,
                    context,
                )?;
            }
            set(
                &ext,
                "MAX_COLOR_ATTACHMENTS_WEBGL",
                gl::MAX_COLOR_ATTACHMENTS,
                context,
            )?;
            set(
                &ext,
                "MAX_DRAW_BUFFERS_WEBGL",
                gl::MAX_DRAW_BUFFERS,
                context,
            )?;
            let f = forward_method(context, "drawBuffersWEBGL", this.clone(), "drawBuffers");
            set(&ext, "drawBuffersWEBGL", f, context)?;
        }
        "webgl_lose_context" => {
            let lose = function(
                context,
                "loseContext",
                0,
                |_, _, _| Ok(JsValue::undefined()),
            );
            let restore = function(context, "restoreContext", 0, |_, _, _| {
                Ok(JsValue::undefined())
            });
            set(&ext, "loseContext", lose, context)?;
            set(&ext, "restoreContext", restore, context)?;
        }
        "ext_blend_minmax" => {
            set(&ext, "MIN_EXT", gl::MIN, context)?;
            set(&ext, "MAX_EXT", gl::MAX, context)?;
        }
        _ => {}
    }
    Ok(ext.into())
}

fn forward_method(
    context: &mut Context,
    name: &'static str,
    target: JsValue,
    method: &'static str,
) -> boa_engine::JsObject {
    native::closure(
        context,
        name,
        0,
        |_, args, (target, method): &(boa_engine::heap::HeapVal, &'static str), cx| {
            crate::bind::call_method(&target.to_js_value(), method, args, cx)
        },
        (boa_engine::heap::HeapVal::from_js_value(target), method),
    )
}

fn get_shader_precision_format(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let _ = gl_id(this)?;
    let precision_type = arg(args, 1).to_u32(context)?;
    let (range_min, range_max, precision) = match precision_type {
        gl::LOW_INT | gl::MEDIUM_INT | gl::HIGH_INT => (31, 30, 0),
        gl::LOW_FLOAT => (127, 127, 23),
        gl::MEDIUM_FLOAT => (127, 127, 23),
        _ => (127, 127, 23),
    };
    let obj = native_instance(context, "WebGLShaderPrecisionFormat", Kind::Plain, 0);
    set(&obj, "rangeMin", range_min, context)?;
    set(&obj, "rangeMax", range_max, context)?;
    set(&obj, "precision", precision, context)?;
    Ok(obj.into())
}

#[allow(clippy::too_many_lines)]
fn get_parameter(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let pname = arg(args, 0).to_u32(context)?;
    let snapshot = {
        let state = shared(context);
        let state = state.borrow();
        let Some(g) = state.canvas.gpu.webgl.get(&id) else {
            return Ok(JsValue::null());
        };
        ParamSnapshot {
            is_webgl2: g.is_webgl2,
            renderer: g.renderer_name().to_owned(),
            vendor: g.vendor_name().to_owned(),
            viewport: g.state.viewport,
            scissor: g.state.scissor,
            clear_color: g.state.clear_color,
            clear_depth: g.state.clear_depth,
            clear_stencil: g.state.clear_stencil,
            color_mask: g.state.color_mask,
            depth_mask: g.state.depth_mask,
            active_texture: g.state.active_texture as u32,
            blend: g.state.blend,
            depth_test: g.state.depth_test,
            cull_face: g.state.cull_face,
            scissor_test: g.state.scissor_test,
            stencil_test: g.state.stencil_test,
            alpha: g.attrs.alpha,
            depth: g.attrs.depth,
            stencil: g.attrs.stencil,
            current_program: g.state.current_program,
            draw_fbo: g.state.draw_fbo,
            bound_rbo: g.state.bound_rbo,
            array_buffer: g.state.array_buffer,
            current_vao: g.state.current_vao,
            unpack_alignment: g.state.unpack_alignment,
            pack_alignment: g.state.pack_alignment,
        }
    };
    Ok(match pname {
        gl::VERSION => js_text(if snapshot.is_webgl2 {
            "WebGL 2.0 (Verve wgpu)"
        } else {
            "WebGL 1.0 (Verve wgpu)"
        }),
        gl::SHADING_LANGUAGE_VERSION => js_text(if snapshot.is_webgl2 {
            "WebGL GLSL ES 3.00 (Verve)"
        } else {
            "WebGL GLSL ES 1.00 (Verve)"
        }),
        gl::VENDOR => js_text("Verve"),
        gl::RENDERER => js_text(&format!("Verve WebGL ({})", snapshot.renderer)),
        gl::UNMASKED_VENDOR_WEBGL => js_text(&snapshot.vendor),
        gl::UNMASKED_RENDERER_WEBGL => js_text(&snapshot.renderer),
        gl::MAX_TEXTURE_SIZE | gl::MAX_CUBE_MAP_TEXTURE_SIZE | gl::MAX_RENDERBUFFER_SIZE => {
            8192u32.into()
        }
        gl::MAX_3D_TEXTURE_SIZE | gl::MAX_ARRAY_TEXTURE_LAYERS => 2048u32.into(),
        gl::MAX_VERTEX_ATTRIBS => 16u32.into(),
        gl::MAX_VERTEX_UNIFORM_VECTORS | gl::MAX_FRAGMENT_UNIFORM_VECTORS => 1024u32.into(),
        gl::MAX_VARYING_VECTORS => 15u32.into(),
        gl::MAX_VERTEX_TEXTURE_IMAGE_UNITS | gl::MAX_TEXTURE_IMAGE_UNITS => 16u32.into(),
        gl::MAX_COMBINED_TEXTURE_IMAGE_UNITS => 32u32.into(),
        gl::MAX_COLOR_ATTACHMENTS | gl::MAX_DRAW_BUFFERS => 8u32.into(),
        gl::MAX_SAMPLES => 4u32.into(),
        gl::MAX_UNIFORM_BUFFER_BINDINGS => 16u32.into(),
        gl::MAX_UNIFORM_BLOCK_SIZE => 65536u32.into(),
        gl::UNIFORM_BUFFER_OFFSET_ALIGNMENT => 256u32.into(),
        gl::MAX_TEXTURE_MAX_ANISOTROPY_EXT => 16.0f64.into(),
        gl::MAX_VIEWPORT_DIMS => JsInt32Array::from_iter([8192, 8192], context)?.into(),
        gl::VIEWPORT => JsInt32Array::from_iter(snapshot.viewport, context)?.into(),
        gl::SCISSOR_BOX => JsInt32Array::from_iter(snapshot.scissor, context)?.into(),
        gl::COLOR_CLEAR_VALUE => JsFloat32Array::from_iter(snapshot.clear_color, context)?.into(),
        gl::ALIASED_LINE_WIDTH_RANGE => JsFloat32Array::from_iter([1.0, 1.0], context)?.into(),
        gl::ALIASED_POINT_SIZE_RANGE => JsFloat32Array::from_iter([1.0, 64.0], context)?.into(),
        gl::DEPTH_CLEAR_VALUE => f64::from(snapshot.clear_depth).into(),
        gl::STENCIL_CLEAR_VALUE => snapshot.clear_stencil.into(),
        gl::COLOR_WRITEMASK => native::array(
            context,
            snapshot.color_mask.iter().map(|b| (*b).into()).collect(),
        ),
        gl::DEPTH_WRITEMASK => snapshot.depth_mask.into(),
        gl::ACTIVE_TEXTURE => (gl::TEXTURE0 + snapshot.active_texture).into(),
        gl::BLEND => snapshot.blend.into(),
        gl::DEPTH_TEST => snapshot.depth_test.into(),
        gl::CULL_FACE => snapshot.cull_face.into(),
        gl::SCISSOR_TEST => snapshot.scissor_test.into(),
        gl::STENCIL_TEST => snapshot.stencil_test.into(),
        gl::RED_BITS | gl::GREEN_BITS | gl::BLUE_BITS | gl::SUBPIXEL_BITS => 8u32.into(),
        gl::ALPHA_BITS => if snapshot.alpha { 8u32 } else { 0u32 }.into(),
        gl::DEPTH_BITS => if snapshot.depth { 24u32 } else { 0u32 }.into(),
        gl::STENCIL_BITS => if snapshot.stencil { 8u32 } else { 0u32 }.into(),
        gl::SAMPLES | gl::SAMPLE_BUFFERS => 0u32.into(),
        gl::UNPACK_ALIGNMENT => snapshot.unpack_alignment.into(),
        gl::PACK_ALIGNMENT => snapshot.pack_alignment.into(),
        gl::CURRENT_PROGRAM => wrap_opt_obj(
            context,
            snapshot.current_program,
            "WebGLProgram",
            Kind::WebGlProgram,
        ),
        gl::FRAMEBUFFER_BINDING => wrap_opt_obj(
            context,
            snapshot.draw_fbo,
            "WebGLFramebuffer",
            Kind::WebGlFramebuffer,
        ),
        gl::RENDERBUFFER_BINDING => wrap_opt_obj(
            context,
            snapshot.bound_rbo,
            "WebGLRenderbuffer",
            Kind::WebGlRenderbuffer,
        ),
        gl::ARRAY_BUFFER_BINDING => wrap_opt_obj(
            context,
            snapshot.array_buffer,
            "WebGLBuffer",
            Kind::WebGlBuffer,
        ),
        gl::VERTEX_ARRAY_BINDING => wrap_opt_obj(
            context,
            snapshot.current_vao,
            "WebGLVertexArrayObject",
            Kind::WebGlVertexArrayObject,
        ),
        _ => 0u32.into(),
    })
}

fn wrap_opt_obj(context: &mut Context, id: u32, class: &str, kind: Kind) -> JsValue {
    if id == 0 {
        JsValue::null()
    } else {
        native_instance(context, class, kind, id).into()
    }
}

struct ParamSnapshot {
    is_webgl2: bool,
    renderer: String,
    vendor: String,
    viewport: [i32; 4],
    scissor: [i32; 4],
    clear_color: [f32; 4],
    clear_depth: f32,
    clear_stencil: i32,
    color_mask: [bool; 4],
    depth_mask: bool,
    active_texture: u32,
    blend: bool,
    depth_test: bool,
    cull_face: bool,
    scissor_test: bool,
    stencil_test: bool,
    alpha: bool,
    depth: bool,
    stencil: bool,
    current_program: u32,
    draw_fbo: u32,
    bound_rbo: u32,
    array_buffer: u32,
    current_vao: u32,
    unpack_alignment: u32,
    pack_alignment: u32,
}

fn viewport(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let x = arg(args, 0).to_i32(context)?;
    let y = arg(args, 1).to_i32(context)?;
    let w = arg(args, 2).to_i32(context)?;
    let h = arg(args, 3).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.viewport = [x, y, w, h];
    }
    Ok(JsValue::undefined())
}

fn scissor(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let x = arg(args, 0).to_i32(context)?;
    let y = arg(args, 1).to_i32(context)?;
    let w = arg(args, 2).to_i32(context)?;
    let h = arg(args, 3).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.scissor = [x, y, w, h];
    }
    Ok(JsValue::undefined())
}

fn clear_color(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let r = arg(args, 0).to_number(context)? as f32;
    let g_c = arg(args, 1).to_number(context)? as f32;
    let b = arg(args, 2).to_number(context)? as f32;
    let a = arg(args, 3).to_number(context)? as f32;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.clear_color = [r, g_c, b, a];
    }
    Ok(JsValue::undefined())
}

fn clear_depth(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let d = arg(args, 0).to_number(context)? as f32;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.clear_depth = d;
    }
    Ok(JsValue::undefined())
}

fn clear_stencil(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let s = arg(args, 0).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.clear_stencil = s;
    }
    Ok(JsValue::undefined())
}

fn color_mask(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let m = [
        arg(args, 0).to_boolean(),
        arg(args, 1).to_boolean(),
        arg(args, 2).to_boolean(),
        arg(args, 3).to_boolean(),
    ];
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.color_mask = m;
    }
    Ok(JsValue::undefined())
}

fn depth_mask(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let flag = arg(args, 0).to_boolean();
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.depth_mask = flag;
    }
    Ok(JsValue::undefined())
}

fn depth_func(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let func = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.depth_func = func;
    }
    Ok(JsValue::undefined())
}

fn depth_range(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let near = arg(args, 0).to_number(context)? as f32;
    let far = arg(args, 1).to_number(context)? as f32;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.depth_range = [near, far];
    }
    Ok(JsValue::undefined())
}

fn stencil_func(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let v = (
        arg(args, 0).to_u32(context)?,
        arg(args, 1).to_i32(context)?,
        arg(args, 2).to_u32(context)?,
    );
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.stencil_func_front = v;
        g.state.stencil_func_back = v;
    }
    Ok(JsValue::undefined())
}

fn stencil_func_separate(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let face = arg(args, 0).to_u32(context)?;
    let v = (
        arg(args, 1).to_u32(context)?,
        arg(args, 2).to_i32(context)?,
        arg(args, 3).to_u32(context)?,
    );
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        if face == gl::FRONT || face == gl::FRONT_AND_BACK {
            g.state.stencil_func_front = v;
        }
        if face == gl::BACK || face == gl::FRONT_AND_BACK {
            g.state.stencil_func_back = v;
        }
    }
    Ok(JsValue::undefined())
}

fn stencil_op(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let v = (
        arg(args, 0).to_u32(context)?,
        arg(args, 1).to_u32(context)?,
        arg(args, 2).to_u32(context)?,
    );
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.stencil_op_front = v;
        g.state.stencil_op_back = v;
    }
    Ok(JsValue::undefined())
}

fn stencil_op_separate(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let face = arg(args, 0).to_u32(context)?;
    let v = (
        arg(args, 1).to_u32(context)?,
        arg(args, 2).to_u32(context)?,
        arg(args, 3).to_u32(context)?,
    );
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        if face == gl::FRONT || face == gl::FRONT_AND_BACK {
            g.state.stencil_op_front = v;
        }
        if face == gl::BACK || face == gl::FRONT_AND_BACK {
            g.state.stencil_op_back = v;
        }
    }
    Ok(JsValue::undefined())
}

fn stencil_mask(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let m = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.stencil_write_mask_front = m;
        g.state.stencil_write_mask_back = m;
    }
    Ok(JsValue::undefined())
}

fn stencil_mask_separate(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let face = arg(args, 0).to_u32(context)?;
    let m = arg(args, 1).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        if face == gl::FRONT || face == gl::FRONT_AND_BACK {
            g.state.stencil_write_mask_front = m;
        }
        if face == gl::BACK || face == gl::FRONT_AND_BACK {
            g.state.stencil_write_mask_back = m;
        }
    }
    Ok(JsValue::undefined())
}

fn enable(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let cap = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_capability(cap, true);
    }
    Ok(JsValue::undefined())
}

fn disable(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let cap = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_capability(cap, false);
    }
    Ok(JsValue::undefined())
}

fn is_enabled(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let cap = arg(args, 0).to_u32(context)?;
    let on = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .is_some_and(|g| g.is_enabled(cap));
    Ok(on.into())
}

fn blend_color(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let c = [
        arg(args, 0).to_number(context)? as f32,
        arg(args, 1).to_number(context)? as f32,
        arg(args, 2).to_number(context)? as f32,
        arg(args, 3).to_number(context)? as f32,
    ];
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.blend_color = c;
    }
    Ok(JsValue::undefined())
}

fn blend_equation(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.blend_eq_rgb = mode;
        g.state.blend_eq_alpha = mode;
    }
    Ok(JsValue::undefined())
}

fn blend_equation_separate(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let rgb = arg(args, 0).to_u32(context)?;
    let alpha = arg(args, 1).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.blend_eq_rgb = rgb;
        g.state.blend_eq_alpha = alpha;
    }
    Ok(JsValue::undefined())
}

fn blend_func(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let s = arg(args, 0).to_u32(context)?;
    let d = arg(args, 1).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.blend_src_rgb = s;
        g.state.blend_dst_rgb = d;
        g.state.blend_src_alpha = s;
        g.state.blend_dst_alpha = d;
    }
    Ok(JsValue::undefined())
}

fn blend_func_separate(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let sr = arg(args, 0).to_u32(context)?;
    let dr = arg(args, 1).to_u32(context)?;
    let sa = arg(args, 2).to_u32(context)?;
    let da = arg(args, 3).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.blend_src_rgb = sr;
        g.state.blend_dst_rgb = dr;
        g.state.blend_src_alpha = sa;
        g.state.blend_dst_alpha = da;
    }
    Ok(JsValue::undefined())
}

fn cull_face(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.cull_face_mode = mode;
    }
    Ok(JsValue::undefined())
}

fn front_face(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.front_face = mode;
    }
    Ok(JsValue::undefined())
}

fn polygon_offset(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let factor = arg(args, 0).to_number(context)? as f32;
    let units = arg(args, 1).to_number(context)? as f32;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.state.polygon_offset_factor = factor;
        g.state.polygon_offset_units = units;
    }
    Ok(JsValue::undefined())
}

fn pixel_storei(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let pname = arg(args, 0).to_u32(context)?;
    let param = if arg(args, 1).is_boolean() {
        i32::from(arg(args, 1).to_boolean())
    } else {
        arg(args, 1).to_i32(context)?
    };
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.pixel_storei(pname, param);
    }
    Ok(JsValue::undefined())
}
