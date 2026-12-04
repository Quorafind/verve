//! WebGPU resource bindings: `GPUBuffer`, `GPUTexture`, `GPUShaderModule`, pipelines, and
//! `GPUCanvasContext`.

use boa_engine::object::builtins::JsArrayBuffer;
use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, arg, js_text, type_error};
use verve_gpu::surface::SurfaceAlpha;
use verve_gpu::webgpu::{BufferMapAccess, BufferMapState, parse};
use verve_gpu::wgpu;

use crate::bind::{Accessor, Kind, Method, dom_error, native_instance, set};
use crate::canvas::store::{owner_value_of, this_handle};
use crate::state::shared;

use super::extract::{bad_enum, extract_texture_view_desc, opt_str, opt_u32};

// ─── GPUBuffer ──────────────────────────────────────────────────────────────────────────────

pub const BUFFER_ACCESSORS: &[Accessor] = &[
    ("size", Some(buffer_size), None),
    ("usage", Some(buffer_usage), None),
    ("mapState", Some(buffer_map_state), None),
    ("label", Some(buffer_label), Some(set_buffer_label)),
];

pub const BUFFER_METHODS: &[Method] = &[
    ("mapAsync", 1, buffer_map_async),
    ("getMappedRange", 0, buffer_get_mapped_range),
    ("unmap", 0, buffer_unmap),
    ("destroy", 0, buffer_destroy),
];

fn buffer_size(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let size = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .buffers
        .get(&id)
        .map_or(0, |b| b.size);
    Ok((size as f64).into())
}

fn buffer_usage(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let usage = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .buffers
        .get(&id)
        .map_or(0, |b| b.usage.bits());
    Ok(usage.into())
}

fn buffer_map_state(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let label = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .buffers
        .get(&id)
        .map_or("unmapped", |b| match b.map_state {
            BufferMapState::Unmapped => "unmapped",
            BufferMapState::Mapped { .. } => "mapped",
        });
    Ok(js_text(label))
}

fn buffer_label(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let label = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .buffers
        .get(&id)
        .map(|b| b.label.clone())
        .unwrap_or_default();
    Ok(js_text(&label))
}

fn set_buffer_label(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let label = verve::native::arg_text(args, 0, context)?;
    if let Some(buf) = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .buffers
        .get_mut(&id)
    {
        buf.label = label;
    }
    Ok(JsValue::undefined())
}

fn buffer_map_async(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let mode_bits = arg(args, 0).to_u32(context)?;
    let access = match mode_bits {
        1 => BufferMapAccess::Read,
        2 => BufferMapAccess::Write,
        _ => {
            return native::settled(
                Err(dom_error(context, "Invalid GPUMapMode", "OperationError")),
                context,
            );
        }
    };
    let offset = arg(args, 1);
    let offset = if offset.is_undefined() {
        0
    } else {
        offset.to_number(context)?.max(0.0) as u64
    };
    let size = arg(args, 2);
    let size = if size.is_undefined() {
        None
    } else {
        Some(size.to_number(context)?.max(0.0) as u64)
    };
    let result = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .map_buffer(id, access, offset, size);
    match result {
        Ok(()) => native::settled(Ok(JsValue::undefined()), context),
        Err(err) => native::settled(
            Err(dom_error(context, &err.message, "OperationError")),
            context,
        ),
    }
}

fn buffer_get_mapped_range(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let offset = arg(args, 0);
    let offset = if offset.is_undefined() {
        0
    } else {
        offset.to_number(context)?.max(0.0) as u64
    };
    let size = arg(args, 1);
    let size = if size.is_undefined() {
        None
    } else {
        Some(size.to_number(context)?.max(0.0) as u64)
    };
    let (_, bytes) = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .read_mapped_range(id, offset, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    let ab = JsArrayBuffer::new(bytes.len(), context)?;
    if let Some(mut dst) = ab.data_mut() {
        dst.copy_from_slice(&bytes);
    }
    let obj = boa_engine::JsObject::from(ab);
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .mapped_ranges
        .entry(id)
        .or_default()
        .push((offset, obj.clone()));
    Ok(obj.into())
}

fn buffer_unmap(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let ranges = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .mapped_ranges
        .remove(&id)
        .unwrap_or_default();
    let mut owned: Vec<(u64, Vec<u8>)> = Vec::with_capacity(ranges.len());
    for (offset, obj) in ranges {
        if let Ok(ab) = JsArrayBuffer::from_object(obj) {
            if let Some(data) = ab.to_vec() {
                owned.push((offset, data));
            }
            let _ = ab.detach(&JsValue::undefined());
        }
    }
    let slices: Vec<(u64, &[u8])> = owned.iter().map(|(o, v)| (*o, v.as_slice())).collect();
    let _ = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .unmap_buffer(id, &slices);
    Ok(JsValue::undefined())
}

fn buffer_destroy(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuBuffer, "GPUBuffer")?;
    let ranges = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .mapped_ranges
        .remove(&id)
        .unwrap_or_default();
    for (_, obj) in ranges {
        if let Ok(ab) = JsArrayBuffer::from_object(obj) {
            let _ = ab.detach(&JsValue::undefined());
        }
    }
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .destroy_buffer(id);
    Ok(JsValue::undefined())
}

// ─── GPUTexture ─────────────────────────────────────────────────────────────────────────────

pub const TEXTURE_ACCESSORS: &[Accessor] = &[
    (
        "width",
        Some(|t, _, cx| tex_prop(t, cx, |r| r.size.width.into())),
        None,
    ),
    (
        "height",
        Some(|t, _, cx| tex_prop(t, cx, |r| r.size.height.into())),
        None,
    ),
    (
        "depthOrArrayLayers",
        Some(|t, _, cx| tex_prop(t, cx, |r| r.size.depth_or_array_layers.into())),
        None,
    ),
    (
        "mipLevelCount",
        Some(|t, _, cx| tex_prop(t, cx, |r| r.mip_level_count.into())),
        None,
    ),
    (
        "sampleCount",
        Some(|t, _, cx| tex_prop(t, cx, |r| r.sample_count.into())),
        None,
    ),
    (
        "dimension",
        Some(|t, _, cx| {
            tex_prop(t, cx, |r| {
                js_text(match r.dimension {
                    wgpu::TextureDimension::D1 => "1d",
                    wgpu::TextureDimension::D2 => "2d",
                    wgpu::TextureDimension::D3 => "3d",
                })
            })
        }),
        None,
    ),
    (
        "format",
        Some(|t, _, cx| tex_prop(t, cx, |r| js_text(parse::format_name(r.format)))),
        None,
    ),
    (
        "usage",
        Some(|t, _, cx| tex_prop(t, cx, |r| r.usage.bits().into())),
        None,
    ),
];

pub const TEXTURE_METHODS: &[Method] = &[
    ("createView", 0, texture_create_view),
    ("destroy", 0, texture_destroy),
];

fn tex_prop(
    this: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&verve_gpu::webgpu::TextureRecord) -> JsValue,
) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuTexture, "GPUTexture")?;
    let state = shared(context);
    let state = state.borrow();
    Ok(state
        .canvas
        .gpu
        .webgpu
        .textures
        .get(&id)
        .map_or(JsValue::undefined(), f))
}

fn texture_create_view(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuTexture, "GPUTexture")?;
    let desc = extract_texture_view_desc(&arg(args, 0), context)?;
    let view_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_texture_view(id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUTextureView", Kind::GpuTextureView, view_id).into())
}

fn texture_destroy(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuTexture, "GPUTexture")?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .destroy_texture(id);
    Ok(JsValue::undefined())
}

// ─── GPUShaderModule & Pipelines ────────────────────────────────────────────────────────────

pub const SHADER_MODULE_METHODS: &[Method] =
    &[("getCompilationInfo", 0, shader_get_compilation_info)];

fn shader_get_compilation_info(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuShaderModule, "GPUShaderModule")?;
    let msgs = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .shader_compilation_info(id)
        .unwrap_or_default();
    let mut js_msgs = Vec::with_capacity(msgs.len());
    for m in msgs {
        let obj = native_instance(context, "GPUCompilationMessage", Kind::Plain, 0);
        set(&obj, "message", js_text(&m.message), context)?;
        set(&obj, "type", js_text(m.kind), context)?;
        set(&obj, "lineNum", m.line_num, context)?;
        set(&obj, "linePos", m.line_pos, context)?;
        set(&obj, "offset", m.offset, context)?;
        set(&obj, "length", m.length, context)?;
        js_msgs.push(obj.into());
    }
    let info = native_instance(context, "GPUCompilationInfo", Kind::Plain, 0);
    set(&info, "messages", native::array(context, js_msgs), context)?;
    native::settled(Ok(info.into()), context)
}

pub const RENDER_PIPELINE_METHODS: &[Method] =
    &[("getBindGroupLayout", 1, render_pipeline_get_bgl)];

fn render_pipeline_get_bgl(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuRenderPipeline, "GPURenderPipeline")?;
    let index = arg(args, 0).to_u32(context)?;
    let bgl_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .render_pipeline_bind_group_layout(id, index)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(
        context,
        "GPUBindGroupLayout",
        Kind::GpuBindGroupLayout,
        bgl_id,
    )
    .into())
}

pub const COMPUTE_PIPELINE_METHODS: &[Method] =
    &[("getBindGroupLayout", 1, compute_pipeline_get_bgl)];

fn compute_pipeline_get_bgl(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuComputePipeline, "GPUComputePipeline")?;
    let index = arg(args, 0).to_u32(context)?;
    let bgl_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .compute_pipeline_bind_group_layout(id, index)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(
        context,
        "GPUBindGroupLayout",
        Kind::GpuBindGroupLayout,
        bgl_id,
    )
    .into())
}

// ─── GPUQuerySet ────────────────────────────────────────────────────────────────────────────

pub const QUERY_SET_ACCESSORS: &[Accessor] = &[(
    "count",
    Some(|this, _, cx| {
        let id = this_handle(this, Kind::GpuQuerySet, "GPUQuerySet")?;
        let count = shared(cx)
            .borrow()
            .canvas
            .gpu
            .webgpu
            .query_sets
            .get(&id)
            .map_or(0, |q| q.count);
        Ok(count.into())
    }),
    None,
)];

pub const QUERY_SET_METHODS: &[Method] = &[("destroy", 0, |this, _, cx| {
    let id = this_handle(this, Kind::GpuQuerySet, "GPUQuerySet")?;
    shared(cx)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .destroy_query_set(id);
    Ok(JsValue::undefined())
})];

// ─── GPUCanvasContext ───────────────────────────────────────────────────────────────────────

pub const CANVAS_CONTEXT_ACCESSORS: &[Accessor] = &[(
    "canvas",
    Some(|this, _, cx| {
        let id = this_handle(this, Kind::GpuCanvasContext, "GPUCanvasContext")?;
        owner_value_of(id, cx)
    }),
    None,
)];

pub const CANVAS_CONTEXT_METHODS: &[Method] = &[
    ("configure", 1, canvas_configure),
    ("unconfigure", 0, canvas_unconfigure),
    ("getCurrentTexture", 0, canvas_get_current_texture),
    ("getConfiguration", 0, canvas_get_configuration),
];

fn canvas_configure(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ctx_id = this_handle(this, Kind::GpuCanvasContext, "GPUCanvasContext")?;
    let cfg = arg(args, 0);
    if !cfg.is_object() {
        return Err(type_error(
            "GPUCanvasContext.configure requires a configuration object",
        ));
    }
    let dev_val = native::get(&cfg, "device", context)?;
    let device_id = this_handle(&dev_val, Kind::GpuDevice, "GPUDevice")?;
    let fmt_s = opt_str(&cfg, "format", context)?.unwrap_or_else(|| "bgra8unorm".into());
    let format = parse::parse_texture_format(&fmt_s).ok_or_else(|| bad_enum("format", &fmt_s))?;
    let usage_bits = opt_u32(&cfg, "usage", context)?
        .unwrap_or_else(|| wgpu::TextureUsages::RENDER_ATTACHMENT.bits());
    let alpha_s = opt_str(&cfg, "alphaMode", context)?;
    let alpha_mode = parse::parse_alpha_mode(alpha_s.as_deref())
        .ok_or_else(|| bad_enum("alphaMode", alpha_s.as_deref().unwrap_or("")))?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .configure_canvas(
            ctx_id,
            device_id,
            format,
            wgpu::TextureUsages::from_bits_truncate(usage_bits),
            alpha_mode,
        )
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn canvas_unconfigure(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ctx_id = this_handle(this, Kind::GpuCanvasContext, "GPUCanvasContext")?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .unconfigure_canvas(ctx_id);
    Ok(JsValue::undefined())
}

fn canvas_get_current_texture(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx_id = this_handle(this, Kind::GpuCanvasContext, "GPUCanvasContext")?;
    let tex_id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .get_current_texture(ctx_id)
        .map_err(|err| dom_error(context, &err.message, "InvalidStateError"))?;
    Ok(native_instance(context, "GPUTexture", Kind::GpuTexture, tex_id).into())
}

fn canvas_get_configuration(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx_id = this_handle(this, Kind::GpuCanvasContext, "GPUCanvasContext")?;
    let cfg = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .canvases
        .get(&ctx_id)
        .and_then(|c| c.config.clone());
    let Some(cfg) = cfg else {
        return Ok(JsValue::null());
    };
    let obj = native::object(context);
    let device = native_instance(context, "GPUDevice", Kind::GpuDevice, cfg.device);
    set(&obj, "device", device, context)?;
    set(
        &obj,
        "format",
        js_text(parse::format_name(cfg.format)),
        context,
    )?;
    set(&obj, "usage", cfg.usage.bits(), context)?;
    let alpha = match cfg.alpha_mode {
        SurfaceAlpha::Opaque => "opaque",
        SurfaceAlpha::Premultiplied => "premultiplied",
    };
    set(&obj, "alphaMode", js_text(alpha), context)?;
    Ok(obj.into())
}
