//! WebGL shader, program, active reflection, uniform setter, and uniform block bindings.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, arg, arg_text, js_text, list_of};
use verve_gpu::webgl::constants as gl;

use crate::bind::{Kind, Method, handle_of, native_instance, set};
use crate::state::shared;

use super::gl_id;

pub const SHADER_METHODS: &[Method] = &[
    ("createShader", 1, create_shader),
    ("deleteShader", 1, delete_shader),
    ("isShader", 1, is_shader),
    ("shaderSource", 2, shader_source),
    ("getShaderSource", 1, get_shader_source),
    ("compileShader", 1, compile_shader),
    ("getShaderParameter", 2, get_shader_parameter),
    ("getShaderInfoLog", 1, get_shader_info_log),
    ("createProgram", 0, create_program),
    ("deleteProgram", 1, delete_program),
    ("isProgram", 1, is_program),
    ("attachShader", 2, attach_shader),
    ("detachShader", 2, detach_shader),
    ("bindAttribLocation", 3, bind_attrib_location),
    ("linkProgram", 1, link_program),
    ("validateProgram", 1, |_, _, _| Ok(JsValue::undefined())),
    ("useProgram", 1, use_program),
    ("getProgramParameter", 2, get_program_parameter),
    ("getProgramInfoLog", 1, get_program_info_log),
    ("getAttachedShaders", 1, get_attached_shaders),
    ("getActiveAttrib", 2, get_active_attrib),
    ("getAttribLocation", 2, get_attrib_location),
    ("getActiveUniform", 2, get_active_uniform),
    ("getUniformLocation", 2, get_uniform_location),
    ("getUniform", 2, |_, _, _| Ok(JsValue::null())),
    ("getUniformBlockIndex", 2, get_uniform_block_index),
    ("uniformBlockBinding", 3, uniform_block_binding),
    ("getActiveUniformBlockParameter", 3, get_active_ubo_param),
    ("getActiveUniformBlockName", 2, get_active_ubo_name),
    ("uniform1f", 2, |t, a, cx| uniform_f(t, a, cx, 1)),
    ("uniform2f", 3, |t, a, cx| uniform_f(t, a, cx, 2)),
    ("uniform3f", 4, |t, a, cx| uniform_f(t, a, cx, 3)),
    ("uniform4f", 5, |t, a, cx| uniform_f(t, a, cx, 4)),
    ("uniform1fv", 2, |t, a, cx| uniform_fv(t, a, cx, 1)),
    ("uniform2fv", 2, |t, a, cx| uniform_fv(t, a, cx, 2)),
    ("uniform3fv", 2, |t, a, cx| uniform_fv(t, a, cx, 3)),
    ("uniform4fv", 2, |t, a, cx| uniform_fv(t, a, cx, 4)),
    ("uniform1i", 2, |t, a, cx| uniform_i(t, a, cx, 1)),
    ("uniform2i", 3, |t, a, cx| uniform_i(t, a, cx, 2)),
    ("uniform3i", 4, |t, a, cx| uniform_i(t, a, cx, 3)),
    ("uniform4i", 5, |t, a, cx| uniform_i(t, a, cx, 4)),
    ("uniform1iv", 2, |t, a, cx| uniform_iv(t, a, cx, 1)),
    ("uniform2iv", 2, |t, a, cx| uniform_iv(t, a, cx, 2)),
    ("uniform3iv", 2, |t, a, cx| uniform_iv(t, a, cx, 3)),
    ("uniform4iv", 2, |t, a, cx| uniform_iv(t, a, cx, 4)),
    ("uniform1ui", 2, |t, a, cx| uniform_i(t, a, cx, 1)),
    ("uniform2ui", 3, |t, a, cx| uniform_i(t, a, cx, 2)),
    ("uniform3ui", 4, |t, a, cx| uniform_i(t, a, cx, 3)),
    ("uniform4ui", 5, |t, a, cx| uniform_i(t, a, cx, 4)),
    ("uniform1uiv", 2, |t, a, cx| uniform_iv(t, a, cx, 1)),
    ("uniform2uiv", 2, |t, a, cx| uniform_iv(t, a, cx, 2)),
    ("uniform3uiv", 2, |t, a, cx| uniform_iv(t, a, cx, 3)),
    ("uniform4uiv", 2, |t, a, cx| uniform_iv(t, a, cx, 4)),
    ("uniformMatrix2fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 2, 2)
    }),
    ("uniformMatrix3fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 3, 3)
    }),
    ("uniformMatrix4fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 4, 4)
    }),
    ("uniformMatrix2x3fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 2, 3)
    }),
    ("uniformMatrix3x2fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 3, 2)
    }),
    ("uniformMatrix2x4fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 2, 4)
    }),
    ("uniformMatrix4x2fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 4, 2)
    }),
    ("uniformMatrix3x4fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 3, 4)
    }),
    ("uniformMatrix4x3fv", 3, |t, a, cx| {
        uniform_mat(t, a, cx, 4, 3)
    }),
];

fn create_shader(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ty = arg(args, 0).to_u32(context)?;
    let sid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_shader(ty));
    if sid == 0 {
        return Ok(JsValue::null());
    }
    Ok(native_instance(context, "WebGLShader", Kind::WebGlShader, sid).into())
}

fn delete_shader(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(sid) = handle_of(&arg(args, 0), Kind::WebGlShader)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_shader(sid);
    }
    Ok(JsValue::undefined())
}

fn is_shader(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlShader).is_some_and(|sid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.shaders.contains_key(&sid))
    });
    Ok(ok.into())
}

fn shader_source(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let src = arg_text(args, 1, context)?;
    if let Some(sid) = handle_of(&arg(args, 0), Kind::WebGlShader)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.shader_source(sid, src);
    }
    Ok(JsValue::undefined())
}

fn get_shader_source(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let src = handle_of(&arg(args, 0), Kind::WebGlShader).and_then(|sid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .and_then(|g| g.shaders.get(&sid))
            .map(|s| s.source.clone())
    });
    Ok(src.map_or(JsValue::null(), |s| js_text(&s)))
}

fn compile_shader(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(sid) = handle_of(&arg(args, 0), Kind::WebGlShader)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.compile_shader(sid);
    }
    Ok(JsValue::undefined())
}

fn get_shader_parameter(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(sid) = handle_of(&arg(args, 0), Kind::WebGlShader) else {
        return Ok(JsValue::null());
    };
    let pname = arg(args, 1).to_u32(context)?;
    let state = shared(context);
    let state = state.borrow();
    let Some(s) = state
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.shaders.get(&sid))
    else {
        return Ok(JsValue::null());
    };
    Ok(match pname {
        gl::COMPILE_STATUS => s.compiled.into(),
        gl::DELETE_STATUS => s.deleted.into(),
        gl::SHADER_TYPE => s.gl_type.into(),
        _ => JsValue::null(),
    })
}

fn get_shader_info_log(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let log = handle_of(&arg(args, 0), Kind::WebGlShader)
        .and_then(|sid| {
            shared(context)
                .borrow()
                .canvas
                .gpu
                .webgl
                .get(&id)
                .and_then(|g| g.shaders.get(&sid))
                .map(|s| s.log.clone())
        })
        .unwrap_or_default();
    Ok(js_text(&log))
}

fn create_program(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let pid = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map_or(0, |g| g.create_program());
    Ok(native_instance(context, "WebGLProgram", Kind::WebGlProgram, pid).into())
}

fn delete_program(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.delete_program(pid);
    }
    Ok(JsValue::undefined())
}

fn is_program(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let ok = handle_of(&arg(args, 0), Kind::WebGlProgram).is_some_and(|pid| {
        shared(context)
            .borrow()
            .canvas
            .gpu
            .webgl
            .get(&id)
            .is_some_and(|g| g.programs.contains_key(&pid))
    });
    Ok(ok.into())
}

fn attach_shader(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let (Some(pid), Some(sid)) = (
        handle_of(&arg(args, 0), Kind::WebGlProgram),
        handle_of(&arg(args, 1), Kind::WebGlShader),
    ) && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.attach_shader(pid, sid);
    }
    Ok(JsValue::undefined())
}

fn detach_shader(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let (Some(pid), Some(sid)) = (
        handle_of(&arg(args, 0), Kind::WebGlProgram),
        handle_of(&arg(args, 1), Kind::WebGlShader),
    ) && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.detach_shader(pid, sid);
    }
    Ok(JsValue::undefined())
}

fn bind_attrib_location(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let index = arg(args, 1).to_u32(context)?;
    let name = arg_text(args, 2, context)?;
    if let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.bind_attrib_location(pid, index, name);
    }
    Ok(JsValue::undefined())
}

fn link_program(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    if let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram)
        && let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id)
    {
        g.link_program(pid);
    }
    Ok(JsValue::undefined())
}

fn use_program(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let pid = handle_of(&arg(args, 0), Kind::WebGlProgram).unwrap_or(0);
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.use_program(pid);
    }
    Ok(JsValue::undefined())
}

fn get_program_parameter(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let pname = arg(args, 1).to_u32(context)?;
    let state = shared(context);
    let state = state.borrow();
    let Some(p) = state
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.programs.get(&pid))
    else {
        return Ok(JsValue::null());
    };
    Ok(match pname {
        gl::LINK_STATUS | gl::VALIDATE_STATUS => p.linked.into(),
        gl::DELETE_STATUS => p.deleted.into(),
        gl::ATTACHED_SHADERS => {
            (u32::from(p.vs_id.is_some()) + u32::from(p.fs_id.is_some())).into()
        }
        gl::ACTIVE_ATTRIBUTES => p
            .reflection
            .as_ref()
            .map_or(0, |r| r.attribs.len() as u32)
            .into(),
        gl::ACTIVE_UNIFORMS => p
            .reflection
            .as_ref()
            .map_or(0, |r| r.uniforms.len() as u32)
            .into(),
        gl::ACTIVE_UNIFORM_BLOCKS => p
            .reflection
            .as_ref()
            .map_or(0, |r| r.uniform_blocks.len() as u32)
            .into(),
        _ => JsValue::null(),
    })
}

fn get_program_info_log(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let log = handle_of(&arg(args, 0), Kind::WebGlProgram)
        .and_then(|pid| {
            shared(context)
                .borrow()
                .canvas
                .gpu
                .webgl
                .get(&id)
                .and_then(|g| g.programs.get(&pid))
                .map(|p| p.log.clone())
        })
        .unwrap_or_default();
    Ok(js_text(&log))
}

fn get_attached_shaders(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let ids: Vec<u32> = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.programs.get(&pid))
        .map(|p| p.vs_id.into_iter().chain(p.fs_id).collect())
        .unwrap_or_default();
    let list: Vec<JsValue> = ids
        .into_iter()
        .map(|sid| native_instance(context, "WebGLShader", Kind::WebGlShader, sid).into())
        .collect();
    Ok(native::array(context, list))
}

fn get_active_attrib(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let idx = arg(args, 1).to_u32(context)? as usize;
    let info = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.programs.get(&pid))
        .and_then(|p| p.reflection.as_ref())
        .and_then(|r| r.attribs.get(idx))
        .map(|a| (a.name.clone(), a.size, a.gl_type));
    let Some((name, size, gl_type)) = info else {
        return Ok(JsValue::null());
    };
    let obj = native_instance(context, "WebGLActiveInfo", Kind::Plain, 0);
    set(&obj, "name", js_text(&name), context)?;
    set(&obj, "size", size, context)?;
    set(&obj, "type", gl_type, context)?;
    Ok(obj.into())
}

fn get_attrib_location(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok((-1).into());
    };
    let name = arg_text(args, 1, context)?;
    let loc = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .map_or(-1, |g| g.get_attrib_location(pid, &name));
    Ok(loc.into())
}

fn get_active_uniform(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let idx = arg(args, 1).to_u32(context)? as usize;
    let info = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.programs.get(&pid))
        .and_then(|p| p.reflection.as_ref())
        .and_then(|r| r.uniforms.get(idx))
        .map(|u| (u.name.clone(), u.array_len as i32, u.gl_type));
    let Some((name, size, gl_type)) = info else {
        return Ok(JsValue::null());
    };
    let obj = native_instance(context, "WebGLActiveInfo", Kind::Plain, 0);
    set(&obj, "name", js_text(&name), context)?;
    set(&obj, "size", size, context)?;
    set(&obj, "type", gl_type, context)?;
    Ok(obj.into())
}

fn get_uniform_location(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let name = arg_text(args, 1, context)?;
    let loc_id = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let idx = state
            .canvas
            .gpu
            .webgl
            .get(&id)
            .and_then(|g| g.get_uniform_index(pid, &name));
        idx.map(|i| state.canvas.gpu.add_uniform_loc(id, pid, i))
    };
    Ok(match loc_id {
        Some(lid) => native_instance(
            context,
            "WebGLUniformLocation",
            Kind::WebGlUniformLocation,
            lid,
        )
        .into(),
        None => JsValue::null(),
    })
}

fn get_uniform_block_index(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(gl::INVALID_INDEX.into());
    };
    let name = arg_text(args, 1, context)?;
    let idx = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .map_or(gl::INVALID_INDEX, |g| g.get_uniform_block_index(pid, &name));
    Ok(idx.into())
}

fn uniform_block_binding(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::undefined());
    };
    let block_idx = arg(args, 1).to_u32(context)?;
    let binding = arg(args, 2).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.uniform_block_binding(pid, block_idx, binding);
    }
    Ok(JsValue::undefined())
}

fn get_active_ubo_param(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let idx = arg(args, 1).to_u32(context)? as usize;
    let pname = arg(args, 2).to_u32(context)?;
    let state = shared(context);
    let state = state.borrow();
    let Some(blk) = state
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.programs.get(&pid))
        .and_then(|p| p.reflection.as_ref())
        .and_then(|r| r.uniform_blocks.get(idx))
    else {
        return Ok(JsValue::null());
    };
    Ok(match pname {
        gl::UNIFORM_BLOCK_DATA_SIZE => blk.byte_size.into(),
        gl::UNIFORM_BLOCK_ACTIVE_UNIFORMS => (blk.fields.len() as u32).into(),
        _ => JsValue::null(),
    })
}

fn get_active_ubo_name(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some(pid) = handle_of(&arg(args, 0), Kind::WebGlProgram) else {
        return Ok(JsValue::null());
    };
    let idx = arg(args, 1).to_u32(context)? as usize;
    let name = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgl
        .get(&id)
        .and_then(|g| g.programs.get(&pid))
        .and_then(|p| p.reflection.as_ref())
        .and_then(|r| r.uniform_blocks.get(idx))
        .map(|b| b.block_name.clone());
    Ok(name.map_or(JsValue::null(), |n| js_text(&n)))
}

// ─── Uniform setters ────────────────────────────────────────────────────────────────────────

fn resolve_loc(canvas_id: u32, val: &JsValue, context: &Context) -> Option<(u32, usize)> {
    let lid = handle_of(val, Kind::WebGlUniformLocation)?;
    let rec = shared(context)
        .borrow()
        .canvas
        .gpu
        .uniform_locs
        .get(&lid)
        .copied()?;
    (rec.canvas_id == canvas_id).then_some((rec.program_id, rec.index))
}

fn uniform_f(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    comps: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some((pid, idx)) = resolve_loc(id, &arg(args, 0), context) else {
        return Ok(JsValue::undefined());
    };
    let mut vals = [0.0f32; 4];
    for (i, slot) in vals.iter_mut().take(comps).enumerate() {
        *slot = arg(args, i + 1).to_number(context)? as f32;
    }
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_uniform_floats(pid, idx, comps, &vals[..comps]);
    }
    Ok(JsValue::undefined())
}

fn uniform_fv(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    comps: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some((pid, idx)) = resolve_loc(id, &arg(args, 0), context) else {
        return Ok(JsValue::undefined());
    };
    let data = extract_f32_slice(&arg(args, 1), &arg(args, 2), &arg(args, 3), context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_uniform_floats(pid, idx, comps, &data);
    }
    Ok(JsValue::undefined())
}

fn uniform_i(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    comps: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some((pid, idx)) = resolve_loc(id, &arg(args, 0), context) else {
        return Ok(JsValue::undefined());
    };
    let mut vals = [0i32; 4];
    for (i, slot) in vals.iter_mut().take(comps).enumerate() {
        let v = arg(args, i + 1);
        *slot = if v.is_boolean() {
            i32::from(v.to_boolean())
        } else {
            v.to_i32(context)?
        };
    }
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_uniform_ints(pid, idx, comps, &vals[..comps]);
    }
    Ok(JsValue::undefined())
}

fn uniform_iv(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    comps: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some((pid, idx)) = resolve_loc(id, &arg(args, 0), context) else {
        return Ok(JsValue::undefined());
    };
    let data = extract_i32_slice(&arg(args, 1), &arg(args, 2), &arg(args, 3), context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_uniform_ints(pid, idx, comps, &data);
    }
    Ok(JsValue::undefined())
}

fn uniform_mat(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    cols: usize,
    rows: usize,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let Some((pid, idx)) = resolve_loc(id, &arg(args, 0), context) else {
        return Ok(JsValue::undefined());
    };
    let transpose = arg(args, 1).to_boolean();
    let data = extract_f32_slice(&arg(args, 2), &arg(args, 3), &arg(args, 4), context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.set_uniform_matrix(pid, idx, cols, rows, transpose, &data);
    }
    Ok(JsValue::undefined())
}

pub fn extract_f32_slice(
    val: &JsValue,
    off_arg: &JsValue,
    len_arg: &JsValue,
    context: &mut Context,
) -> JsResult<Vec<f32>> {
    let src_off = if off_arg.is_undefined() {
        0usize
    } else {
        off_arg.to_u32(context)? as usize
    };
    let src_len = if len_arg.is_undefined() {
        None
    } else {
        Some(len_arg.to_u32(context)? as usize)
    };
    if let Some(bytes) = verve::encoding::bytes_of(val, context)?
        && bytes.len() % 4 == 0
    {
        let total = bytes.len() / 4;
        let start = src_off.min(total);
        let end = src_len
            .filter(|&n| n > 0)
            .map_or(total, |n| start.saturating_add(n).min(total));
        let mut out = Vec::with_capacity(end - start);
        for chunk in bytes[start * 4..end * 4].chunks_exact(4) {
            out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        return Ok(out);
    }
    let items = list_of(val, context)?;
    let start = src_off.min(items.len());
    let end = src_len
        .filter(|&n| n > 0)
        .map_or(items.len(), |n| start.saturating_add(n).min(items.len()));
    let mut out = Vec::with_capacity(end - start);
    for item in &items[start..end] {
        out.push(item.to_number(context)? as f32);
    }
    Ok(out)
}

fn extract_i32_slice(
    val: &JsValue,
    off_arg: &JsValue,
    len_arg: &JsValue,
    context: &mut Context,
) -> JsResult<Vec<i32>> {
    let src_off = if off_arg.is_undefined() {
        0usize
    } else {
        off_arg.to_u32(context)? as usize
    };
    let src_len = if len_arg.is_undefined() {
        None
    } else {
        Some(len_arg.to_u32(context)? as usize)
    };
    if let Some(bytes) = verve::encoding::bytes_of(val, context)?
        && bytes.len() % 4 == 0
    {
        let total = bytes.len() / 4;
        let start = src_off.min(total);
        let end = src_len
            .filter(|&n| n > 0)
            .map_or(total, |n| start.saturating_add(n).min(total));
        let mut out = Vec::with_capacity(end - start);
        for chunk in bytes[start * 4..end * 4].chunks_exact(4) {
            out.push(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        return Ok(out);
    }
    let items = list_of(val, context)?;
    let start = src_off.min(items.len());
    let end = src_len
        .filter(|&n| n > 0)
        .map_or(items.len(), |n| start.saturating_add(n).min(items.len()));
    let mut out = Vec::with_capacity(end - start);
    for item in &items[start..end] {
        out.push(if item.is_boolean() {
            i32::from(item.to_boolean())
        } else {
            item.to_i32(context)?
        });
    }
    Ok(out)
}
