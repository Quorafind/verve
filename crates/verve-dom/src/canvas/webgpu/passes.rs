//! `GPUCommandEncoder`, `GPURenderPassEncoder`, and `GPUComputePassEncoder` bindings.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{arg, arg_text, list_of};
use verve_gpu::webgpu::parse;

use crate::bind::{Kind, Method, dom_error, native_instance};
use crate::canvas::store::this_handle;
use crate::state::shared;

use super::extract::{
    bad_enum, extract_color, extract_extent3d, extract_render_pass_desc, extract_texel_copy_buffer,
    extract_texel_copy_texture, label_of,
};

// ─── GPUCommandEncoder ──────────────────────────────────────────────────────────────────────

pub const COMMAND_ENCODER_METHODS: &[Method] = &[
    ("beginRenderPass", 1, enc_begin_render_pass),
    ("beginComputePass", 0, enc_begin_compute_pass),
    ("copyBufferToBuffer", 5, enc_copy_buffer_to_buffer),
    ("copyBufferToTexture", 3, enc_copy_buffer_to_texture),
    ("copyTextureToBuffer", 3, enc_copy_texture_to_buffer),
    ("copyTextureToTexture", 3, enc_copy_texture_to_texture),
    ("clearBuffer", 1, enc_clear_buffer),
    ("finish", 0, enc_finish),
    ("pushDebugGroup", 1, |_, _, _| Ok(JsValue::undefined())),
    ("popDebugGroup", 0, |_, _, _| Ok(JsValue::undefined())),
    ("insertDebugMarker", 1, |_, _, _| Ok(JsValue::undefined())),
];

fn enc_begin_render_pass(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let desc = extract_render_pass_desc(&arg(args, 0), context)?;
    let pass_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .begin_render_pass(enc_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(
        context,
        "GPURenderPassEncoder",
        Kind::GpuRenderPassEncoder,
        pass_id,
    )
    .into())
}

fn enc_begin_compute_pass(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let label = label_of(&arg(args, 0), context)?;
    let pass_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .begin_compute_pass(enc_id, label)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(
        context,
        "GPUComputePassEncoder",
        Kind::GpuComputePassEncoder,
        pass_id,
    )
    .into())
}

fn enc_copy_buffer_to_buffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let src = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let src_off = arg(args, 1).to_number(context)?.max(0.0) as u64;
    let dst = this_handle(&arg(args, 2), Kind::GpuBuffer, "GPUBuffer")?;
    let dst_off = arg(args, 3).to_number(context)?.max(0.0) as u64;
    let size = arg(args, 4).to_number(context)?.max(0.0) as u64;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .encoder_copy_buffer_to_buffer(enc_id, src, src_off, dst, dst_off, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn enc_copy_buffer_to_texture(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let src = extract_texel_copy_buffer(&arg(args, 0), context)?;
    let dst = extract_texel_copy_texture(&arg(args, 1), context)?;
    let size = extract_extent3d(&arg(args, 2), context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .encoder_copy_buffer_to_texture(enc_id, &src, &dst, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn enc_copy_texture_to_buffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let src = extract_texel_copy_texture(&arg(args, 0), context)?;
    let dst = extract_texel_copy_buffer(&arg(args, 1), context)?;
    let size = extract_extent3d(&arg(args, 2), context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .encoder_copy_texture_to_buffer(enc_id, &src, &dst, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn enc_copy_texture_to_texture(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let src = extract_texel_copy_texture(&arg(args, 0), context)?;
    let dst = extract_texel_copy_texture(&arg(args, 1), context)?;
    let size = extract_extent3d(&arg(args, 2), context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .encoder_copy_texture_to_texture(enc_id, &src, &dst, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn enc_clear_buffer(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let buf = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let off = opt_arg_u64(args, 1, context)?.unwrap_or(0);
    let size = opt_arg_u64(args, 2, context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .encoder_clear_buffer(enc_id, buf, off, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn enc_finish(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let enc_id = this_handle(this, Kind::GpuCommandEncoder, "GPUCommandEncoder")?;
    let label = label_of(&arg(args, 0), context)?;
    let cb_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .finish_command_encoder(enc_id, label)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUCommandBuffer", Kind::GpuCommandBuffer, cb_id).into())
}

// ─── GPURenderPassEncoder ───────────────────────────────────────────────────────────────────

pub const RENDER_PASS_METHODS: &[Method] = &[
    ("setPipeline", 1, rpass_set_pipeline),
    ("setBindGroup", 2, rpass_set_bind_group),
    ("setVertexBuffer", 2, rpass_set_vertex_buffer),
    ("setIndexBuffer", 2, rpass_set_index_buffer),
    ("setViewport", 6, rpass_set_viewport),
    ("setScissorRect", 4, rpass_set_scissor_rect),
    ("setBlendConstant", 1, rpass_set_blend_constant),
    ("setStencilReference", 1, rpass_set_stencil_reference),
    ("draw", 1, rpass_draw),
    ("drawIndexed", 1, rpass_draw_indexed),
    ("drawIndirect", 2, rpass_draw_indirect),
    ("drawIndexedIndirect", 2, rpass_draw_indexed_indirect),
    ("end", 0, rpass_end),
    ("pushDebugGroup", 1, |_, _, _| Ok(JsValue::undefined())),
    ("popDebugGroup", 0, |_, _, _| Ok(JsValue::undefined())),
    ("insertDebugMarker", 1, |_, _, _| Ok(JsValue::undefined())),
];

fn rpass_set_pipeline(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let pipe = this_handle(&arg(args, 0), Kind::GpuRenderPipeline, "GPURenderPipeline")?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_pipeline(pass_id, pipe)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_bind_group(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let index = arg(args, 0).to_u32(context)?;
    let bg_val = arg(args, 1);
    let bg = if bg_val.is_null_or_undefined() {
        None
    } else {
        Some(this_handle(&bg_val, Kind::GpuBindGroup, "GPUBindGroup")?)
    };
    let offsets = extract_dynamic_offsets(args, context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_bind_group(pass_id, index, bg, &offsets)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_vertex_buffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let slot = arg(args, 0).to_u32(context)?;
    let buf = this_handle(&arg(args, 1), Kind::GpuBuffer, "GPUBuffer")?;
    let offset = opt_arg_u64(args, 2, context)?.unwrap_or(0);
    let size = opt_arg_u64(args, 3, context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_vertex_buffer(pass_id, slot, buf, offset, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_index_buffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let buf = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let fmt_s = arg_text(args, 1, context)?;
    let format =
        parse::parse_index_format(&fmt_s).ok_or_else(|| bad_enum("indexFormat", &fmt_s))?;
    let offset = opt_arg_u64(args, 2, context)?.unwrap_or(0);
    let size = opt_arg_u64(args, 3, context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_index_buffer(pass_id, buf, format, offset, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_viewport(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let x = arg(args, 0).to_number(context)? as f32;
    let y = arg(args, 1).to_number(context)? as f32;
    let w = arg(args, 2).to_number(context)? as f32;
    let h = arg(args, 3).to_number(context)? as f32;
    let min_d = arg(args, 4).to_number(context)? as f32;
    let max_d = arg(args, 5).to_number(context)? as f32;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_viewport(pass_id, x, y, w, h, min_d, max_d)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_scissor_rect(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let x = arg(args, 0).to_u32(context)?;
    let y = arg(args, 1).to_u32(context)?;
    let w = arg(args, 2).to_u32(context)?;
    let h = arg(args, 3).to_u32(context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_scissor_rect(pass_id, x, y, w, h)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_blend_constant(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let color = extract_color(&arg(args, 0), context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_blend_constant(pass_id, color)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_set_stencil_reference(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let reference = arg(args, 0).to_u32(context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_set_stencil_reference(pass_id, reference)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_draw(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let vertex_count = arg(args, 0).to_u32(context)?;
    let instance_count = opt_arg_u32(args, 1, context)?.unwrap_or(1);
    let first_vertex = opt_arg_u32(args, 2, context)?.unwrap_or(0);
    let first_instance = opt_arg_u32(args, 3, context)?.unwrap_or(0);
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_draw(
            pass_id,
            vertex_count,
            instance_count,
            first_vertex,
            first_instance,
        )
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_draw_indexed(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let index_count = arg(args, 0).to_u32(context)?;
    let instance_count = opt_arg_u32(args, 1, context)?.unwrap_or(1);
    let first_index = opt_arg_u32(args, 2, context)?.unwrap_or(0);
    let base_vertex = arg(args, 3);
    let base_vertex = if base_vertex.is_undefined() {
        0
    } else {
        base_vertex.to_i32(context)?
    };
    let first_instance = opt_arg_u32(args, 4, context)?.unwrap_or(0);
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_draw_indexed(
            pass_id,
            index_count,
            instance_count,
            first_index,
            base_vertex,
            first_instance,
        )
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_draw_indirect(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let buf = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let offset = arg(args, 1).to_number(context)?.max(0.0) as u64;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_draw_indirect(pass_id, buf, offset)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_draw_indexed_indirect(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    let buf = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let offset = arg(args, 1).to_number(context)?.max(0.0) as u64;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_draw_indexed_indirect(pass_id, buf, offset)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn rpass_end(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuRenderPassEncoder, "GPURenderPassEncoder")?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .rpass_end(pass_id)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

// ─── GPUComputePassEncoder ──────────────────────────────────────────────────────────────────

pub const COMPUTE_PASS_METHODS: &[Method] = &[
    ("setPipeline", 1, cpass_set_pipeline),
    ("setBindGroup", 2, cpass_set_bind_group),
    ("dispatchWorkgroups", 1, cpass_dispatch),
    ("dispatchWorkgroupsIndirect", 2, cpass_dispatch_indirect),
    ("end", 0, cpass_end),
    ("pushDebugGroup", 1, |_, _, _| Ok(JsValue::undefined())),
    ("popDebugGroup", 0, |_, _, _| Ok(JsValue::undefined())),
    ("insertDebugMarker", 1, |_, _, _| Ok(JsValue::undefined())),
];

fn cpass_set_pipeline(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuComputePassEncoder, "GPUComputePassEncoder")?;
    let pipe = this_handle(
        &arg(args, 0),
        Kind::GpuComputePipeline,
        "GPUComputePipeline",
    )?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .cpass_set_pipeline(pass_id, pipe)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn cpass_set_bind_group(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuComputePassEncoder, "GPUComputePassEncoder")?;
    let index = arg(args, 0).to_u32(context)?;
    let bg_val = arg(args, 1);
    let bg = if bg_val.is_null_or_undefined() {
        None
    } else {
        Some(this_handle(&bg_val, Kind::GpuBindGroup, "GPUBindGroup")?)
    };
    let offsets = extract_dynamic_offsets(args, context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .cpass_set_bind_group(pass_id, index, bg, &offsets)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn cpass_dispatch(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuComputePassEncoder, "GPUComputePassEncoder")?;
    let x = arg(args, 0).to_u32(context)?;
    let y = opt_arg_u32(args, 1, context)?.unwrap_or(1);
    let z = opt_arg_u32(args, 2, context)?.unwrap_or(1);
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .cpass_dispatch_workgroups(pass_id, x, y, z)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn cpass_dispatch_indirect(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuComputePassEncoder, "GPUComputePassEncoder")?;
    let buf = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let offset = arg(args, 1).to_number(context)?.max(0.0) as u64;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .cpass_dispatch_workgroups_indirect(pass_id, buf, offset)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn cpass_end(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pass_id = this_handle(this, Kind::GpuComputePassEncoder, "GPUComputePassEncoder")?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .cpass_end(pass_id)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

// ─── Helpers ────────────────────────────────────────────────────────────────────────────────

fn opt_arg_u32(args: &[JsValue], at: usize, context: &mut Context) -> JsResult<Option<u32>> {
    let val = arg(args, at);
    if val.is_undefined() {
        return Ok(None);
    }
    Ok(Some(val.to_u32(context)?))
}

fn opt_arg_u64(args: &[JsValue], at: usize, context: &mut Context) -> JsResult<Option<u64>> {
    let val = arg(args, at);
    if val.is_undefined() {
        return Ok(None);
    }
    Ok(Some(val.to_number(context)?.max(0.0) as u64))
}

fn extract_dynamic_offsets(args: &[JsValue], context: &mut Context) -> JsResult<Vec<u32>> {
    let val = arg(args, 2);
    if val.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let start = opt_arg_u32(args, 3, context)?.map(|v| v as usize);
    let len = opt_arg_u32(args, 4, context)?.map(|v| v as usize);
    let items = list_of(&val, context)?;
    let from = start.unwrap_or(0).min(items.len());
    let to = len
        .map_or(items.len(), |n| from.saturating_add(n))
        .min(items.len());
    let mut offsets = Vec::with_capacity(to - from);
    for item in &items[from..to] {
        offsets.push(item.to_u32(context)?);
    }
    Ok(offsets)
}
