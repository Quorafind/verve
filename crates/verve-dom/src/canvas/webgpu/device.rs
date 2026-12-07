//! `GPU`, `GPUAdapter`, `GPUDevice`, and `GPUQueue` WebIDL bindings.

use boa_engine::object::builtins::JsSet;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{self, arg, arg_text, get, js_text, list_of, text_of, type_error};
use verve_gpu::webgpu::descriptors::DeviceRequestDesc;
use verve_gpu::webgpu::{WebGpuEngine, parse};
use verve_gpu::{GpuErrorEvent, GpuErrorKind, wgpu};

use crate::bind::{Accessor, Kind, Method, dom_error, native_instance, set};
use crate::canvas::image::{premultiply, unpremultiply};
use crate::canvas::pixels::image_data_pixels;
use crate::canvas::source::source_pixmap;
use crate::canvas::store::this_handle;
use crate::state::shared;

use super::extract::{
    bad_enum, buffer_source_bytes, extract_bind_group_desc, extract_bind_group_layout_desc,
    extract_buffer_desc, extract_compute_pipeline_desc, extract_extent3d,
    extract_pipeline_layout_desc, extract_render_pipeline_desc, extract_sampler_desc,
    extract_texel_buffer_layout, extract_texel_copy_texture, extract_texture_desc, label_of,
    opt_bool, opt_str, opt_u32,
};

// ─── GPU (navigator.gpu) ────────────────────────────────────────────────────────────────────

pub const GPU_ACCESSORS: &[Accessor] = &[(
    "wgslLanguageFeatures",
    Some(|_, _, cx| Ok(JsSet::new(cx).into())),
    None,
)];

pub const GPU_METHODS: &[Method] = &[
    ("requestAdapter", 0, gpu_request_adapter),
    ("getPreferredCanvasFormat", 0, gpu_preferred_format),
];

fn gpu_request_adapter(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let opts = arg(args, 0);
    let pref_s = opt_str(&opts, "powerPreference", context)?;
    let pref = parse::parse_power_preference(pref_s.as_deref());
    let force_fallback = opt_bool(&opts, "forceFallbackAdapter", false, context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .request_adapter(pref, force_fallback);
    let value = match id {
        Some(id) => native_instance(context, "GPUAdapter", Kind::GpuAdapter, id).into(),
        None => JsValue::null(),
    };
    native::settled(Ok(value), context)
}

fn gpu_preferred_format(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(js_text(parse::format_name(
        verve_gpu::preferred_canvas_format(),
    )))
}

// ─── GPUAdapter ─────────────────────────────────────────────────────────────────────────────

pub const ADAPTER_ACCESSORS: &[Accessor] = &[
    ("features", Some(adapter_features), None),
    ("limits", Some(adapter_limits), None),
    ("info", Some(adapter_info), None),
    ("isFallbackAdapter", Some(adapter_is_fallback), None),
];

pub const ADAPTER_METHODS: &[Method] = &[
    ("requestDevice", 0, adapter_request_device),
    ("requestAdapterInfo", 0, |this, _, cx| {
        let info = adapter_info(this, &[], cx)?;
        native::settled(Ok(info), cx)
    }),
];

fn make_feature_set(features: wgpu::Features, context: &mut Context) -> JsResult<JsValue> {
    let set_obj = JsSet::new(context);
    for name in parse::feature_names(features) {
        set_obj.add(js_text(name), context)?;
    }
    Ok(set_obj.into())
}

fn make_limits_object(limits: &wgpu::Limits, context: &mut Context) -> JsResult<JsValue> {
    let obj = native_instance(context, "GPUSupportedLimits", Kind::Plain, 0);
    for (name, val) in WebGpuEngine::limits_entries(limits) {
        set(&obj, name, val as f64, context)?;
    }
    Ok(obj.into())
}

fn make_adapter_info(
    info: &wgpu::AdapterInfo,
    is_fallback: bool,
    context: &mut Context,
) -> JsResult<JsValue> {
    let obj = native_instance(context, "GPUAdapterInfo", Kind::Plain, 0);
    set(
        &obj,
        "vendor",
        js_text(&format!("0x{:x}", info.vendor)),
        context,
    )?;
    set(&obj, "architecture", js_text(""), context)?;
    set(&obj, "device", js_text(&info.name), context)?;
    set(&obj, "description", js_text(&info.driver_info), context)?;
    set(&obj, "isFallbackAdapter", is_fallback, context)?;
    Ok(obj.into())
}

fn adapter_features(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuAdapter, "GPUAdapter")?;
    let features = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .adapters
        .get(&id)
        .map_or(wgpu::Features::empty(), |a| a.features);
    make_feature_set(features, context)
}

fn adapter_limits(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuAdapter, "GPUAdapter")?;
    let limits = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .adapters
        .get(&id)
        .map(|a| a.limits.clone())
        .unwrap_or_default();
    make_limits_object(&limits, context)
}

fn adapter_info(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuAdapter, "GPUAdapter")?;
    let pair = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .adapters
        .get(&id)
        .map(|a| (a.info.clone(), a.is_fallback));
    match pair {
        Some((info, fallback)) => make_adapter_info(&info, fallback, context),
        None => Ok(native_instance(context, "GPUAdapterInfo", Kind::Plain, 0).into()),
    }
}

fn adapter_is_fallback(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuAdapter, "GPUAdapter")?;
    let fallback = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .adapters
        .get(&id)
        .is_some_and(|a| a.is_fallback);
    Ok(fallback.into())
}

fn adapter_request_device(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let adapter_id = this_handle(this, Kind::GpuAdapter, "GPUAdapter")?;
    let opts = arg(args, 0);
    let label = label_of(&opts, context)?;
    let mut required_features = wgpu::Features::empty();
    if opts.is_object() {
        let req_val = get(&opts, "requiredFeatures", context)?;
        if !req_val.is_null_or_undefined() {
            for item in list_of(&req_val, context)? {
                let name = text_of(&item, context)?;
                let Some(flag) = parse::parse_feature(&name) else {
                    return native::settled(
                        Err(type_error(format!("Unsupported WebGPU feature '{name}'"))),
                        context,
                    );
                };
                required_features |= flag;
            }
        }
    }
    let desc = DeviceRequestDesc {
        label,
        required_features,
        required_limits: None,
    };
    let result = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .request_device(adapter_id, &desc);
    match result {
        Ok(device_id) => {
            let dev = native_instance(context, "GPUDevice", Kind::GpuDevice, device_id);
            native::settled(Ok(dev.into()), context)
        }
        Err(err) => native::settled(
            Err(dom_error(context, &err.message, "OperationError")),
            context,
        ),
    }
}

// ─── GPUDevice ──────────────────────────────────────────────────────────────────────────────

pub const DEVICE_ACCESSORS: &[Accessor] = &[
    ("features", Some(device_features), None),
    ("limits", Some(device_limits), None),
    ("adapterInfo", Some(device_adapter_info), None),
    ("queue", Some(device_queue), None),
    ("label", Some(device_label), Some(set_device_label)),
    ("lost", Some(device_lost), None),
];

pub const DEVICE_METHODS: &[Method] = &[
    ("destroy", 0, device_destroy),
    ("createBuffer", 1, device_create_buffer),
    ("createTexture", 1, device_create_texture),
    ("createSampler", 0, device_create_sampler),
    ("createBindGroupLayout", 1, device_create_bind_group_layout),
    ("createBindGroup", 1, device_create_bind_group),
    ("createPipelineLayout", 1, device_create_pipeline_layout),
    ("createShaderModule", 1, device_create_shader_module),
    ("createRenderPipeline", 1, device_create_render_pipeline),
    ("createRenderPipelineAsync", 1, |this, args, cx| {
        let pipe = device_create_render_pipeline(this, args, cx);
        native::settled(pipe, cx)
    }),
    ("createComputePipeline", 1, device_create_compute_pipeline),
    ("createComputePipelineAsync", 1, |this, args, cx| {
        let pipe = device_create_compute_pipeline(this, args, cx);
        native::settled(pipe, cx)
    }),
    ("createCommandEncoder", 0, device_create_command_encoder),
    ("createQuerySet", 1, device_create_query_set),
    ("pushErrorScope", 1, device_push_error_scope),
    ("popErrorScope", 0, device_pop_error_scope),
];

fn device_features(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let features = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .devices
        .get(&id)
        .map_or(wgpu::Features::empty(), |d| d.features);
    make_feature_set(features, context)
}

fn device_limits(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let limits = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .devices
        .get(&id)
        .map(|d| d.limits.clone())
        .unwrap_or_default();
    make_limits_object(&limits, context)
}

fn device_adapter_info(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let info = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .devices
        .get(&id)
        .map(|d| d.adapter_info.clone());
    match info {
        Some(info) => {
            let fallback = info.device_type == wgpu::DeviceType::Cpu;
            make_adapter_info(&info, fallback, context)
        }
        None => Ok(native_instance(context, "GPUAdapterInfo", Kind::Plain, 0).into()),
    }
}

fn device_queue(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    Ok(native_instance(context, "GPUQueue", Kind::GpuQueue, id).into())
}

fn device_label(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let label = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .devices
        .get(&id)
        .map(|d| d.label.clone())
        .unwrap_or_default();
    Ok(js_text(&label))
}

fn set_device_label(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let label = arg_text(args, 0, context)?;
    if let Some(d) = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .devices
        .get_mut(&id)
    {
        d.label = label;
    }
    Ok(JsValue::undefined())
}

fn device_lost(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let destroyed = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .devices
        .get(&id)
        .is_some_and(|d| d.destroyed);
    if destroyed {
        let info = native_instance(context, "GPUDeviceLostInfo", Kind::Plain, 0);
        set(&info, "reason", js_text("destroyed"), context)?;
        set(&info, "message", js_text("Device was destroyed"), context)?;
        return native::settled(Ok(info.into()), context);
    }
    let (promise, _res) = boa_engine::object::builtins::JsPromise::new_pending(context);
    Ok(promise.into())
}

fn device_destroy(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .destroy_device(id);
    Ok(JsValue::undefined())
}

fn device_create_buffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_buffer_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_buffer(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUBuffer", Kind::GpuBuffer, id).into())
}

fn device_create_texture(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_texture_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_texture(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUTexture", Kind::GpuTexture, id).into())
}

fn device_create_sampler(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_sampler_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_sampler(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUSampler", Kind::GpuSampler, id).into())
}

fn device_create_bind_group_layout(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_bind_group_layout_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_bind_group_layout(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUBindGroupLayout", Kind::GpuBindGroupLayout, id).into())
}

fn device_create_bind_group(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_bind_group_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_bind_group(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUBindGroup", Kind::GpuBindGroup, id).into())
}

fn device_create_pipeline_layout(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_pipeline_layout_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_pipeline_layout(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUPipelineLayout", Kind::GpuPipelineLayout, id).into())
}

fn device_create_shader_module(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = arg(args, 0);
    let label = label_of(&desc, context)?;
    let code = opt_str(&desc, "code", context)?.unwrap_or_default();
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_shader_module(device_id, label, &code)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUShaderModule", Kind::GpuShaderModule, id).into())
}

fn device_create_render_pipeline(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_render_pipeline_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_render_pipeline(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPURenderPipeline", Kind::GpuRenderPipeline, id).into())
}

fn device_create_compute_pipeline(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = extract_compute_pipeline_desc(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_compute_pipeline(device_id, &desc)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUComputePipeline", Kind::GpuComputePipeline, id).into())
}

fn device_create_command_encoder(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let label = label_of(&arg(args, 0), context)?;
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_command_encoder(device_id, label)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUCommandEncoder", Kind::GpuCommandEncoder, id).into())
}

fn device_create_query_set(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let desc = arg(args, 0);
    let label = label_of(&desc, context)?;
    let ty_s = opt_str(&desc, "type", context)?.unwrap_or_else(|| "occlusion".into());
    let query_type = match ty_s.as_str() {
        "occlusion" => wgpu::QueryType::Occlusion,
        "timestamp" => wgpu::QueryType::Timestamp,
        _ => return Err(bad_enum("querySet.type", &ty_s)),
    };
    let count = opt_u32(&desc, "count", context)?.unwrap_or(0);
    let id = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .create_query_set(device_id, label, query_type, count)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(native_instance(context, "GPUQuerySet", Kind::GpuQuerySet, id).into())
}

fn device_push_error_scope(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let filter_s = arg_text(args, 0, context)?;
    let filter =
        parse::parse_error_filter(&filter_s).ok_or_else(|| bad_enum("errorFilter", &filter_s))?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .push_error_scope(device_id, filter);
    Ok(JsValue::undefined())
}

fn device_pop_error_scope(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuDevice, "GPUDevice")?;
    let popped = shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .pop_error_scope(device_id);
    match popped {
        Ok(Some(err)) => {
            let obj = make_gpu_error(&err, context)?;
            native::settled(Ok(obj.into()), context)
        }
        Ok(None) => native::settled(Ok(JsValue::null()), context),
        Err(err) => native::settled(
            Err(dom_error(context, &err.message, "OperationError")),
            context,
        ),
    }
}

fn make_gpu_error(event: &GpuErrorEvent, context: &mut Context) -> JsResult<JsObject> {
    let class = match event.kind {
        GpuErrorKind::Validation => "GPUValidationError",
        GpuErrorKind::OutOfMemory => "GPUOutOfMemoryError",
        GpuErrorKind::Internal => "GPUInternalError",
    };
    let obj = native_instance(context, class, Kind::Plain, 0);
    set(&obj, "message", js_text(&event.message), context)?;
    Ok(obj)
}

// ─── GPUQueue ───────────────────────────────────────────────────────────────────────────────

pub const QUEUE_METHODS: &[Method] = &[
    ("submit", 1, queue_submit),
    ("writeBuffer", 3, queue_write_buffer),
    ("writeTexture", 4, queue_write_texture),
    ("copyExternalImageToTexture", 3, queue_copy_external_image),
    ("onSubmittedWorkDone", 0, queue_on_submitted_work_done),
];

fn queue_submit(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuQueue, "GPUQueue")?;
    let mut ids = Vec::new();
    for item in list_of(&arg(args, 0), context)? {
        ids.push(this_handle(
            &item,
            Kind::GpuCommandBuffer,
            "GPUCommandBuffer",
        )?);
    }
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .queue_submit(device_id, &ids)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn queue_write_buffer(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuQueue, "GPUQueue")?;
    let buffer_id = this_handle(&arg(args, 0), Kind::GpuBuffer, "GPUBuffer")?;
    let buffer_offset = arg(args, 1).to_number(context)?.max(0.0) as u64;
    let (bytes, elem_size) = buffer_source_bytes(&arg(args, 2), context)?;
    let data_off = arg(args, 3);
    let byte_start = if data_off.is_undefined() {
        0
    } else {
        (data_off.to_number(context)?.max(0.0) as usize).saturating_mul(elem_size)
    };
    let size_arg = arg(args, 4);
    let byte_len = if size_arg.is_undefined() {
        bytes.len().saturating_sub(byte_start)
    } else {
        (size_arg.to_number(context)?.max(0.0) as usize).saturating_mul(elem_size)
    };
    let end = byte_start.saturating_add(byte_len).min(bytes.len());
    let slice = &bytes[byte_start.min(end)..end];
    shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .queue_write_buffer(device_id, buffer_id, buffer_offset, slice)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn queue_write_texture(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuQueue, "GPUQueue")?;
    let dest = extract_texel_copy_texture(&arg(args, 0), context)?;
    let (bytes, _) = buffer_source_bytes(&arg(args, 1), context)?;
    let layout = extract_texel_buffer_layout(&arg(args, 2), context)?;
    let size = extract_extent3d(&arg(args, 3), context)?;
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .queue_write_texture(device_id, &dest, &bytes, layout, size)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn queue_copy_external_image(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuQueue, "GPUQueue")?;
    let src_info = arg(args, 0);
    let dst_info = arg(args, 1);
    let copy_size = extract_extent3d(&arg(args, 2), context)?;
    let source_val = get(&src_info, "source", context)?;
    let flip_y = opt_bool(&src_info, "flipY", false, context)?;
    let premul_dst = opt_bool(&dst_info, "premultipliedAlpha", false, context)?;
    let dest = extract_texel_copy_texture(&dst_info, context)?;

    let (src_w, src_h, mut pixels, was_premul) =
        if let Some(src) = source_pixmap(&source_val, context)? {
            (
                src.pixmap.width(),
                src.pixmap.height(),
                src.pixmap.data().to_vec(),
                true,
            )
        } else if let Some((w, h, data)) = image_data_pixels(&source_val, context)? {
            (w, h, data, false)
        } else {
            return Err(dom_error(
                context,
                "Unsupported source for copyExternalImageToTexture",
                "InvalidStateError",
            ));
        };

    match (was_premul, premul_dst) {
        (true, false) => unpremultiply(&mut pixels),
        (false, true) => premultiply(&mut pixels),
        _ => {}
    }
    let w = copy_size.width.min(src_w) as usize;
    let h = copy_size.height.min(src_h) as usize;
    let mut packed = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = if flip_y { src_h as usize - 1 - y } else { y };
        let src_off = sy * src_w as usize * 4;
        let dst_off = y * w * 4;
        packed[dst_off..dst_off + w * 4].copy_from_slice(&pixels[src_off..src_off + w * 4]);
    }
    let layout = wgpu::TexelCopyBufferLayout {
        offset: 0,
        bytes_per_row: Some((w * 4) as u32),
        rows_per_image: Some(h as u32),
    };
    let extent = wgpu::Extent3d {
        width: w as u32,
        height: h as u32,
        depth_or_array_layers: 1,
    };
    shared(context)
        .borrow_mut()
        .canvas
        .gpu
        .webgpu
        .queue_write_texture(device_id, &dest, &packed, layout, extent)
        .map_err(|err| dom_error(context, &err.message, "OperationError"))?;
    Ok(JsValue::undefined())
}

fn queue_on_submitted_work_done(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let device_id = this_handle(this, Kind::GpuQueue, "GPUQueue")?;
    let res = shared(context)
        .borrow()
        .canvas
        .gpu
        .webgpu
        .queue_on_submitted_work_done(device_id);
    match res {
        Ok(()) => native::settled(Ok(JsValue::undefined()), context),
        Err(err) => native::settled(
            Err(dom_error(context, &err.message, "OperationError")),
            context,
        ),
    }
}
