//! WebGL draw, clear, clearBuffer, and `readPixels` bindings.

use boa_engine::object::builtins::JsArrayBuffer;
use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::native::arg;
use verve_gpu::webgl::constants as gl;

use crate::bind::Method;
use crate::state::shared;

use super::gl_id;
use super::shaders::extract_f32_slice;

pub const DRAW_METHODS: &[Method] = &[
    ("clear", 1, clear),
    ("clearBufferfv", 3, clear_buffer_fv),
    ("clearBufferiv", 3, |_, _, _| Ok(JsValue::undefined())),
    ("clearBufferuiv", 3, |_, _, _| Ok(JsValue::undefined())),
    ("clearBufferfi", 4, clear_buffer_fi),
    ("drawArrays", 3, draw_arrays),
    ("drawArraysInstanced", 4, draw_arrays_instanced),
    ("drawElements", 4, draw_elements),
    ("drawElementsInstanced", 5, draw_elements_instanced),
    ("drawRangeElements", 6, draw_range_elements),
    ("readPixels", 7, read_pixels),
    ("blitFramebuffer", 10, |_, _, _| Ok(JsValue::undefined())),
];

fn clear(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mask = arg(args, 0).to_u32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        g.clear(mask);
    }
    Ok(JsValue::undefined())
}

fn clear_buffer_fv(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let buffer = arg(args, 0).to_u32(context)?;
    let vals = extract_f32_slice(&arg(args, 2), &arg(args, 3), &JsValue::undefined(), context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        if buffer == 0x1800 && vals.len() >= 4 {
            let prev = g.state.clear_color;
            g.state.clear_color = [vals[0], vals[1], vals[2], vals[3]];
            g.clear(gl::COLOR_BUFFER_BIT);
            g.state.clear_color = prev;
        } else if buffer == 0x1801 && !vals.is_empty() {
            let prev = g.state.clear_depth;
            g.state.clear_depth = vals[0];
            g.clear(gl::DEPTH_BUFFER_BIT);
            g.state.clear_depth = prev;
        }
    }
    Ok(JsValue::undefined())
}

fn clear_buffer_fi(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let depth = arg(args, 2).to_number(context)? as f32;
    let stencil = arg(args, 3).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let pd = g.state.clear_depth;
        let ps = g.state.clear_stencil;
        g.state.clear_depth = depth;
        g.state.clear_stencil = stencil;
        g.clear(gl::DEPTH_BUFFER_BIT | gl::STENCIL_BUFFER_BIT);
        g.state.clear_depth = pd;
        g.state.clear_stencil = ps;
    }
    Ok(JsValue::undefined())
}

fn draw_arrays(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    let first = arg(args, 1).to_i32(context)?;
    let count = arg(args, 2).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let t = super::trace::start();
        g.draw_arrays_instanced(mode, first, count, 1);
        if let Some(t) = t {
            super::trace::record(t, id, "arrays", "draw", 0);
        }
    }
    Ok(JsValue::undefined())
}

fn draw_arrays_instanced(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    let first = arg(args, 1).to_i32(context)?;
    let count = arg(args, 2).to_i32(context)?;
    let instances = arg(args, 3).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let t = super::trace::start();
        g.draw_arrays_instanced(mode, first, count, instances);
        if let Some(t) = t {
            super::trace::record(t, id, "arrays_instanced", "draw", 0);
        }
    }
    Ok(JsValue::undefined())
}

fn draw_elements(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    let count = arg(args, 1).to_i32(context)?;
    let index_type = arg(args, 2).to_u32(context)?;
    let offset = arg(args, 3).to_number(context)? as i64;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let t = super::trace::start();
        g.draw_elements_instanced(mode, count, index_type, offset, 1);
        if let Some(t) = t {
            super::trace::record(t, id, "elements", "draw", 0);
        }
    }
    Ok(JsValue::undefined())
}

fn draw_elements_instanced(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    let count = arg(args, 1).to_i32(context)?;
    let index_type = arg(args, 2).to_u32(context)?;
    let offset = arg(args, 3).to_number(context)? as i64;
    let instances = arg(args, 4).to_i32(context)?;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let t = super::trace::start();
        g.draw_elements_instanced(mode, count, index_type, offset, instances);
        if let Some(t) = t {
            super::trace::record(t, id, "elements_instanced", "draw", 0);
        }
    }
    Ok(JsValue::undefined())
}

fn draw_range_elements(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let mode = arg(args, 0).to_u32(context)?;
    let count = arg(args, 3).to_i32(context)?;
    let index_type = arg(args, 4).to_u32(context)?;
    let offset = arg(args, 5).to_number(context)? as i64;
    if let Some(g) = shared(context).borrow_mut().canvas.gpu.webgl.get_mut(&id) {
        let t = super::trace::start();
        g.draw_elements_instanced(mode, count, index_type, offset, 1);
        if let Some(t) = t {
            super::trace::record(t, id, "elements", "draw", 0);
        }
    }
    Ok(JsValue::undefined())
}

fn read_pixels(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = gl_id(this)?;
    let x = arg(args, 0).to_i32(context)?;
    let y = arg(args, 1).to_i32(context)?;
    let w = arg(args, 2).to_i32(context)?;
    let h = arg(args, 3).to_i32(context)?;
    let dst_val = arg(args, 6);
    let pixels = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgl
        .get_mut(&id)
        .map(|g| g.read_pixels(x, y, w, h))
        .unwrap_or_default();
    if let Some(obj) = dst_val.as_object() {
        let buf_val = obj.get(js_string!("buffer"), context)?;
        if let Some(buf_obj) = buf_val.as_object()
            && let Ok(ab) = JsArrayBuffer::from_object(buf_obj)
        {
            let byte_offset = obj
                .get(js_string!("byteOffset"), context)?
                .to_number(context)?
                .max(0.0) as usize;
            let byte_length = obj
                .get(js_string!("byteLength"), context)?
                .to_number(context)?
                .max(0.0) as usize;
            if let Some(mut dst) = ab.data_mut() {
                let avail = byte_length.min(dst.len().saturating_sub(byte_offset));
                let copy = pixels.len().min(avail);
                dst[byte_offset..byte_offset + copy].copy_from_slice(&pixels[..copy]);
            }
        }
    }
    Ok(JsValue::undefined())
}
