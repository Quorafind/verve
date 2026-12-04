//! Extraction of WebGPU JavaScript dictionaries into typed `verve_gpu` descriptors.

use std::num::NonZeroU64;

use boa_engine::object::builtins::JsArray;
use boa_engine::{Context, JsError, JsResult, JsValue, js_string};
use verve::native::{get, list_of, text_of, type_error};
use verve_gpu::webgpu::descriptors::*;
use verve_gpu::webgpu::parse;
use verve_gpu::wgpu;

use crate::bind::{Kind, handle_of};
use crate::canvas::store::this_handle;

pub fn opt_str(obj: &JsValue, key: &str, context: &mut Context) -> JsResult<Option<String>> {
    if !obj.is_object() {
        return Ok(None);
    }
    let val = get(obj, key, context)?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    Ok(Some(text_of(&val, context)?))
}

pub fn label_of(obj: &JsValue, context: &mut Context) -> JsResult<String> {
    Ok(opt_str(obj, "label", context)?.unwrap_or_default())
}

pub fn opt_u32(obj: &JsValue, key: &str, context: &mut Context) -> JsResult<Option<u32>> {
    if !obj.is_object() {
        return Ok(None);
    }
    let val = get(obj, key, context)?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    Ok(Some(val.to_u32(context)?))
}

pub fn opt_u64(obj: &JsValue, key: &str, context: &mut Context) -> JsResult<Option<u64>> {
    if !obj.is_object() {
        return Ok(None);
    }
    let val = get(obj, key, context)?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let n = val.to_number(context)?;
    Ok(Some(n.max(0.0) as u64))
}

pub fn opt_f32(obj: &JsValue, key: &str, context: &mut Context) -> JsResult<Option<f32>> {
    if !obj.is_object() {
        return Ok(None);
    }
    let val = get(obj, key, context)?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    Ok(Some(val.to_number(context)? as f32))
}

pub fn opt_bool(obj: &JsValue, key: &str, default: bool, context: &mut Context) -> JsResult<bool> {
    if !obj.is_object() {
        return Ok(default);
    }
    let val = get(obj, key, context)?;
    if val.is_undefined() {
        return Ok(default);
    }
    Ok(val.to_boolean())
}

pub fn bad_enum(field: &str, val: &str) -> JsError {
    type_error(format!("Invalid WebGPU enum value '{val}' for '{field}'"))
}

pub fn extract_extent3d(value: &JsValue, context: &mut Context) -> JsResult<wgpu::Extent3d> {
    if let Some(obj) = value.as_object()
        && JsArray::from_object(obj.clone()).is_ok()
    {
        let items = list_of(value, context)?;
        let width = items.first().map_or(Ok(1), |v| v.to_u32(context))?;
        let height = items.get(1).map_or(Ok(1), |v| v.to_u32(context))?;
        let depth = items.get(2).map_or(Ok(1), |v| v.to_u32(context))?;
        return Ok(wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: depth,
        });
    }
    let width = opt_u32(value, "width", context)?.unwrap_or(1);
    let height = opt_u32(value, "height", context)?.unwrap_or(1);
    let depth = opt_u32(value, "depthOrArrayLayers", context)?.unwrap_or(1);
    Ok(wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: depth,
    })
}

pub fn extract_origin3d(value: &JsValue, context: &mut Context) -> JsResult<wgpu::Origin3d> {
    if value.is_null_or_undefined() {
        return Ok(wgpu::Origin3d::ZERO);
    }
    if let Some(obj) = value.as_object()
        && JsArray::from_object(obj.clone()).is_ok()
    {
        let items = list_of(value, context)?;
        return Ok(wgpu::Origin3d {
            x: items.first().map_or(Ok(0), |v| v.to_u32(context))?,
            y: items.get(1).map_or(Ok(0), |v| v.to_u32(context))?,
            z: items.get(2).map_or(Ok(0), |v| v.to_u32(context))?,
        });
    }
    Ok(wgpu::Origin3d {
        x: opt_u32(value, "x", context)?.unwrap_or(0),
        y: opt_u32(value, "y", context)?.unwrap_or(0),
        z: opt_u32(value, "z", context)?.unwrap_or(0),
    })
}

pub fn extract_color(value: &JsValue, context: &mut Context) -> JsResult<wgpu::Color> {
    if value.is_null_or_undefined() {
        return Ok(wgpu::Color::TRANSPARENT);
    }
    if let Some(obj) = value.as_object()
        && JsArray::from_object(obj.clone()).is_ok()
    {
        let items = list_of(value, context)?;
        return Ok(wgpu::Color {
            r: items.first().map_or(Ok(0.0), |v| v.to_number(context))?,
            g: items.get(1).map_or(Ok(0.0), |v| v.to_number(context))?,
            b: items.get(2).map_or(Ok(0.0), |v| v.to_number(context))?,
            a: items.get(3).map_or(Ok(1.0), |v| v.to_number(context))?,
        });
    }
    Ok(wgpu::Color {
        r: get(value, "r", context)?.to_number(context)?,
        g: get(value, "g", context)?.to_number(context)?,
        b: get(value, "b", context)?.to_number(context)?,
        a: get(value, "a", context)?.to_number(context)?,
    })
}

pub fn extract_buffer_desc(desc: &JsValue, context: &mut Context) -> JsResult<BufferDesc> {
    let size = opt_u64(desc, "size", context)?.unwrap_or(0);
    let usage_bits = opt_u32(desc, "usage", context)?.unwrap_or(0);
    Ok(BufferDesc {
        label: label_of(desc, context)?,
        size,
        usage: wgpu::BufferUsages::from_bits_truncate(usage_bits),
        mapped_at_creation: opt_bool(desc, "mappedAtCreation", false, context)?,
    })
}

pub fn extract_texture_desc(desc: &JsValue, context: &mut Context) -> JsResult<TextureDesc> {
    let size_val = get(desc, "size", context)?;
    let size = extract_extent3d(&size_val, context)?;
    let fmt_str = opt_str(desc, "format", context)?.unwrap_or_else(|| "rgba8unorm".into());
    let format =
        parse::parse_texture_format(&fmt_str).ok_or_else(|| bad_enum("format", &fmt_str))?;
    let dim_str = opt_str(desc, "dimension", context)?;
    let dimension = parse::parse_texture_dimension(dim_str.as_deref())
        .ok_or_else(|| bad_enum("dimension", dim_str.as_deref().unwrap_or("")))?;
    let usage_bits = opt_u32(desc, "usage", context)?.unwrap_or(0);
    let mut view_formats = Vec::new();
    let vf_val = get(desc, "viewFormats", context)?;
    if !vf_val.is_null_or_undefined() {
        for item in list_of(&vf_val, context)? {
            let name = text_of(&item, context)?;
            if let Some(f) = parse::parse_texture_format(&name) {
                view_formats.push(f);
            }
        }
    }
    Ok(TextureDesc {
        label: label_of(desc, context)?,
        size,
        mip_level_count: opt_u32(desc, "mipLevelCount", context)?.unwrap_or(1),
        sample_count: opt_u32(desc, "sampleCount", context)?.unwrap_or(1),
        dimension,
        format,
        usage: wgpu::TextureUsages::from_bits_truncate(usage_bits),
        view_formats,
    })
}

pub fn extract_texture_view_desc(
    desc: &JsValue,
    context: &mut Context,
) -> JsResult<TextureViewDesc> {
    if !desc.is_object() {
        return Ok(TextureViewDesc::default());
    }
    let format = match opt_str(desc, "format", context)? {
        Some(name) => {
            Some(parse::parse_texture_format(&name).ok_or_else(|| bad_enum("format", &name))?)
        }
        None => None,
    };
    let dimension = match opt_str(desc, "dimension", context)? {
        Some(name) => Some(
            parse::parse_texture_view_dimension(&name)
                .ok_or_else(|| bad_enum("dimension", &name))?,
        ),
        None => None,
    };
    let aspect_str = opt_str(desc, "aspect", context)?;
    let aspect = parse::parse_texture_aspect(aspect_str.as_deref())
        .ok_or_else(|| bad_enum("aspect", aspect_str.as_deref().unwrap_or("")))?;
    Ok(TextureViewDesc {
        label: label_of(desc, context)?,
        format,
        dimension,
        aspect,
        base_mip_level: opt_u32(desc, "baseMipLevel", context)?.unwrap_or(0),
        mip_level_count: opt_u32(desc, "mipLevelCount", context)?,
        base_array_layer: opt_u32(desc, "baseArrayLayer", context)?.unwrap_or(0),
        array_layer_count: opt_u32(desc, "arrayLayerCount", context)?,
    })
}

pub fn extract_sampler_desc(desc: &JsValue, context: &mut Context) -> JsResult<SamplerDesc> {
    let addr = |k: &str, cx: &mut Context| -> JsResult<wgpu::AddressMode> {
        let s = opt_str(desc, k, cx)?;
        parse::parse_address_mode(s.as_deref())
            .ok_or_else(|| bad_enum(k, s.as_deref().unwrap_or("")))
    };
    let filt = |k: &str, cx: &mut Context| -> JsResult<wgpu::FilterMode> {
        let s = opt_str(desc, k, cx)?;
        parse::parse_filter_mode(s.as_deref())
            .ok_or_else(|| bad_enum(k, s.as_deref().unwrap_or("")))
    };
    let mip_s = opt_str(desc, "mipmapFilter", context)?;
    let mipmap_filter = parse::parse_mipmap_filter_mode(mip_s.as_deref())
        .ok_or_else(|| bad_enum("mipmapFilter", mip_s.as_deref().unwrap_or("")))?;
    let compare = match opt_str(desc, "compare", context)? {
        Some(s) => Some(parse::parse_compare_function(&s).ok_or_else(|| bad_enum("compare", &s))?),
        None => None,
    };
    Ok(SamplerDesc {
        label: label_of(desc, context)?,
        address_mode_u: addr("addressModeU", context)?,
        address_mode_v: addr("addressModeV", context)?,
        address_mode_w: addr("addressModeW", context)?,
        mag_filter: filt("magFilter", context)?,
        min_filter: filt("minFilter", context)?,
        mipmap_filter,
        lod_min_clamp: opt_f32(desc, "lodMinClamp", context)?.unwrap_or(0.0),
        lod_max_clamp: opt_f32(desc, "lodMaxClamp", context)?.unwrap_or(32.0),
        compare,
        max_anisotropy: opt_u32(desc, "maxAnisotropy", context)?
            .unwrap_or(1)
            .min(16) as u16,
    })
}

pub fn extract_bind_group_layout_desc(
    desc: &JsValue,
    context: &mut Context,
) -> JsResult<BindGroupLayoutDesc> {
    let entries_val = get(desc, "entries", context)?;
    let mut entries = Vec::new();
    for item in list_of(&entries_val, context)? {
        entries.push(extract_bgl_entry(&item, context)?);
    }
    Ok(BindGroupLayoutDesc {
        label: label_of(desc, context)?,
        entries,
    })
}

fn extract_bgl_entry(
    item: &JsValue,
    context: &mut Context,
) -> JsResult<wgpu::BindGroupLayoutEntry> {
    let binding = opt_u32(item, "binding", context)?.unwrap_or(0);
    let vis_bits = opt_u32(item, "visibility", context)?.unwrap_or(0);
    let visibility = wgpu::ShaderStages::from_bits_truncate(vis_bits);
    let ty = if let val = get(item, "buffer", context)?
        && val.is_object()
    {
        let ty_s = opt_str(&val, "type", context)?;
        let bty = parse::parse_buffer_binding_type(ty_s.as_deref())
            .ok_or_else(|| bad_enum("buffer.type", ty_s.as_deref().unwrap_or("")))?;
        wgpu::BindingType::Buffer {
            ty: bty,
            has_dynamic_offset: opt_bool(&val, "hasDynamicOffset", false, context)?,
            min_binding_size: opt_u64(&val, "minBindingSize", context)?.and_then(NonZeroU64::new),
        }
    } else if let val = get(item, "sampler", context)?
        && val.is_object()
    {
        let ty_s = opt_str(&val, "type", context)?;
        let sty = parse::parse_sampler_binding_type(ty_s.as_deref())
            .ok_or_else(|| bad_enum("sampler.type", ty_s.as_deref().unwrap_or("")))?;
        wgpu::BindingType::Sampler(sty)
    } else if let val = get(item, "texture", context)?
        && val.is_object()
    {
        let st_s = opt_str(&val, "sampleType", context)?;
        let sample_type = parse::parse_texture_sample_type(st_s.as_deref())
            .ok_or_else(|| bad_enum("texture.sampleType", st_s.as_deref().unwrap_or("")))?;
        let vd_s = opt_str(&val, "viewDimension", context)?.unwrap_or_else(|| "2d".into());
        let view_dimension = parse::parse_texture_view_dimension(&vd_s)
            .ok_or_else(|| bad_enum("texture.viewDimension", &vd_s))?;
        wgpu::BindingType::Texture {
            sample_type,
            view_dimension,
            multisampled: opt_bool(&val, "multisampled", false, context)?,
        }
    } else if let val = get(item, "storageTexture", context)?
        && val.is_object()
    {
        let ac_s = opt_str(&val, "access", context)?;
        let access = parse::parse_storage_texture_access(ac_s.as_deref())
            .ok_or_else(|| bad_enum("storageTexture.access", ac_s.as_deref().unwrap_or("")))?;
        let fmt_s = opt_str(&val, "format", context)?.unwrap_or_else(|| "rgba8unorm".into());
        let format = parse::parse_texture_format(&fmt_s)
            .ok_or_else(|| bad_enum("storageTexture.format", &fmt_s))?;
        let vd_s = opt_str(&val, "viewDimension", context)?.unwrap_or_else(|| "2d".into());
        let view_dimension = parse::parse_texture_view_dimension(&vd_s)
            .ok_or_else(|| bad_enum("storageTexture.viewDimension", &vd_s))?;
        wgpu::BindingType::StorageTexture {
            access,
            format,
            view_dimension,
        }
    } else {
        return Err(type_error(
            "GPUBindGroupLayoutEntry must specify buffer, sampler, texture, or storageTexture",
        ));
    };
    Ok(wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    })
}

pub fn extract_bind_group_desc(desc: &JsValue, context: &mut Context) -> JsResult<BindGroupDesc> {
    let layout_val = get(desc, "layout", context)?;
    let layout = this_handle(&layout_val, Kind::GpuBindGroupLayout, "GPUBindGroupLayout")?;
    let entries_val = get(desc, "entries", context)?;
    let mut entries = Vec::new();
    for item in list_of(&entries_val, context)? {
        let binding = opt_u32(&item, "binding", context)?.unwrap_or(0);
        let res_val = get(&item, "resource", context)?;
        let resource = if let Some(id) = handle_of(&res_val, Kind::GpuSampler) {
            BindGroupResourceDesc::Sampler(id)
        } else if let Some(id) = handle_of(&res_val, Kind::GpuTextureView) {
            BindGroupResourceDesc::TextureView(id)
        } else {
            let buf_val = get(&res_val, "buffer", context)?;
            let buffer = this_handle(&buf_val, Kind::GpuBuffer, "GPUBuffer")?;
            let offset = opt_u64(&res_val, "offset", context)?.unwrap_or(0);
            let size = opt_u64(&res_val, "size", context)?;
            BindGroupResourceDesc::Buffer {
                buffer,
                offset,
                size,
            }
        };
        entries.push(BindGroupEntryDesc { binding, resource });
    }
    Ok(BindGroupDesc {
        label: label_of(desc, context)?,
        layout,
        entries,
    })
}

pub fn extract_pipeline_layout_desc(
    desc: &JsValue,
    context: &mut Context,
) -> JsResult<PipelineLayoutDesc> {
    let list_val = get(desc, "bindGroupLayouts", context)?;
    let mut bind_group_layouts = Vec::new();
    for item in list_of(&list_val, context)? {
        if item.is_null_or_undefined() {
            continue;
        }
        bind_group_layouts.push(this_handle(
            &item,
            Kind::GpuBindGroupLayout,
            "GPUBindGroupLayout",
        )?);
    }
    Ok(PipelineLayoutDesc {
        label: label_of(desc, context)?,
        bind_group_layouts,
    })
}

pub fn extract_constants(obj: &JsValue, context: &mut Context) -> JsResult<Vec<(String, f64)>> {
    let val = get(obj, "constants", context)?;
    let Some(map) = val.as_object() else {
        return Ok(Vec::new());
    };
    let keys = map.own_property_keys(context)?;
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let v = map.get(key.clone(), context)?.to_number(context)?;
        out.push((key.to_string(), v));
    }
    Ok(out)
}

pub fn extract_pipeline_layout_opt(desc: &JsValue, context: &mut Context) -> JsResult<Option<u32>> {
    let val = get(desc, "layout", context)?;
    if val.is_null_or_undefined() || val.is_string() {
        return Ok(None);
    }
    Ok(Some(this_handle(
        &val,
        Kind::GpuPipelineLayout,
        "GPUPipelineLayout",
    )?))
}

pub fn extract_compute_pipeline_desc(
    desc: &JsValue,
    context: &mut Context,
) -> JsResult<ComputePipelineDesc> {
    let compute = get(desc, "compute", context)?;
    let mod_val = get(&compute, "module", context)?;
    let module = this_handle(&mod_val, Kind::GpuShaderModule, "GPUShaderModule")?;
    Ok(ComputePipelineDesc {
        label: label_of(desc, context)?,
        layout: extract_pipeline_layout_opt(desc, context)?,
        module,
        entry_point: opt_str(&compute, "entryPoint", context)?,
        constants: extract_constants(&compute, context)?,
    })
}

pub fn extract_render_pipeline_desc(
    desc: &JsValue,
    context: &mut Context,
) -> JsResult<RenderPipelineDesc> {
    let vertex = get(desc, "vertex", context)?;
    let vmod_val = get(&vertex, "module", context)?;
    let vertex_module = this_handle(&vmod_val, Kind::GpuShaderModule, "GPUShaderModule")?;
    let vertex_buffers = extract_vertex_buffers(&vertex, context)?;
    let primitive = extract_primitive_state(&get(desc, "primitive", context)?, context)?;
    let depth_stencil = extract_depth_stencil(&get(desc, "depthStencil", context)?, context)?;
    let multisample = extract_multisample(&get(desc, "multisample", context)?, context)?;
    let fragment = extract_fragment_state(&get(desc, "fragment", context)?, context)?;
    Ok(RenderPipelineDesc {
        label: label_of(desc, context)?,
        layout: extract_pipeline_layout_opt(desc, context)?,
        vertex_module,
        vertex_entry_point: opt_str(&vertex, "entryPoint", context)?,
        vertex_constants: extract_constants(&vertex, context)?,
        vertex_buffers,
        primitive,
        depth_stencil,
        multisample,
        fragment,
    })
}

fn extract_vertex_buffers(
    vertex: &JsValue,
    context: &mut Context,
) -> JsResult<Vec<VertexBufferLayoutDesc>> {
    let val = get(vertex, "buffers", context)?;
    if val.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in list_of(&val, context)? {
        if item.is_null_or_undefined() {
            out.push(VertexBufferLayoutDesc {
                array_stride: 0,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: Vec::new(),
            });
            continue;
        }
        let stride = opt_u64(&item, "arrayStride", context)?.unwrap_or(0);
        let step_s = opt_str(&item, "stepMode", context)?;
        let step_mode = parse::parse_vertex_step_mode(step_s.as_deref())
            .ok_or_else(|| bad_enum("stepMode", step_s.as_deref().unwrap_or("")))?;
        let attrs_val = get(&item, "attributes", context)?;
        let mut attributes = Vec::new();
        for a in list_of(&attrs_val, context)? {
            let fmt_s = opt_str(&a, "format", context)?.unwrap_or_default();
            let format = parse::parse_vertex_format(&fmt_s)
                .ok_or_else(|| bad_enum("vertex.format", &fmt_s))?;
            attributes.push(wgpu::VertexAttribute {
                format,
                offset: opt_u64(&a, "offset", context)?.unwrap_or(0),
                shader_location: opt_u32(&a, "shaderLocation", context)?.unwrap_or(0),
            });
        }
        out.push(VertexBufferLayoutDesc {
            array_stride: stride,
            step_mode,
            attributes,
        });
    }
    Ok(out)
}

fn extract_primitive_state(
    prim: &JsValue,
    context: &mut Context,
) -> JsResult<wgpu::PrimitiveState> {
    if !prim.is_object() {
        return Ok(wgpu::PrimitiveState::default());
    }
    let topo_s = opt_str(prim, "topology", context)?;
    let topology = parse::parse_primitive_topology(topo_s.as_deref())
        .ok_or_else(|| bad_enum("topology", topo_s.as_deref().unwrap_or("")))?;
    let strip_index_format = match opt_str(prim, "stripIndexFormat", context)? {
        Some(s) => {
            Some(parse::parse_index_format(&s).ok_or_else(|| bad_enum("stripIndexFormat", &s))?)
        }
        None => None,
    };
    let ff_s = opt_str(prim, "frontFace", context)?;
    let front_face = parse::parse_front_face(ff_s.as_deref())
        .ok_or_else(|| bad_enum("frontFace", ff_s.as_deref().unwrap_or("")))?;
    let cull_s = opt_str(prim, "cullMode", context)?;
    let cull_mode = parse::parse_cull_mode(cull_s.as_deref())
        .ok_or_else(|| bad_enum("cullMode", cull_s.as_deref().unwrap_or("")))?;
    Ok(wgpu::PrimitiveState {
        topology,
        strip_index_format,
        front_face,
        cull_mode,
        unclipped_depth: opt_bool(prim, "unclippedDepth", false, context)?,
        polygon_mode: wgpu::PolygonMode::Fill,
        conservative: false,
    })
}

fn extract_stencil_face(face: &JsValue, context: &mut Context) -> JsResult<wgpu::StencilFaceState> {
    if !face.is_object() {
        return Ok(wgpu::StencilFaceState::IGNORE);
    }
    let cmp_s = opt_str(face, "compare", context)?.unwrap_or_else(|| "always".into());
    let compare =
        parse::parse_compare_function(&cmp_s).ok_or_else(|| bad_enum("compare", &cmp_s))?;
    let op = |k: &str, cx: &mut Context| -> JsResult<wgpu::StencilOperation> {
        let s = opt_str(face, k, cx)?;
        parse::parse_stencil_operation(s.as_deref())
            .ok_or_else(|| bad_enum(k, s.as_deref().unwrap_or("")))
    };
    Ok(wgpu::StencilFaceState {
        compare,
        fail_op: op("failOp", context)?,
        depth_fail_op: op("depthFailOp", context)?,
        pass_op: op("passOp", context)?,
    })
}

fn extract_depth_stencil(
    ds: &JsValue,
    context: &mut Context,
) -> JsResult<Option<wgpu::DepthStencilState>> {
    if !ds.is_object() {
        return Ok(None);
    }
    let fmt_s = opt_str(ds, "format", context)?.unwrap_or_default();
    let format = parse::parse_texture_format(&fmt_s)
        .ok_or_else(|| bad_enum("depthStencil.format", &fmt_s))?;
    let depth_write_enabled = {
        let v = get(ds, "depthWriteEnabled", context)?;
        if v.is_undefined() {
            None
        } else {
            Some(v.to_boolean())
        }
    };
    let depth_compare = match opt_str(ds, "depthCompare", context)? {
        Some(cmp_s) => Some(
            parse::parse_compare_function(&cmp_s)
                .ok_or_else(|| bad_enum("depthCompare", &cmp_s))?,
        ),
        None => None,
    };
    Ok(Some(wgpu::DepthStencilState {
        format,
        depth_write_enabled,
        depth_compare,
        stencil: wgpu::StencilState {
            front: extract_stencil_face(&get(ds, "stencilFront", context)?, context)?,
            back: extract_stencil_face(&get(ds, "stencilBack", context)?, context)?,
            read_mask: opt_u32(ds, "stencilReadMask", context)?.unwrap_or(0xFFFF_FFFF),
            write_mask: opt_u32(ds, "stencilWriteMask", context)?.unwrap_or(0xFFFF_FFFF),
        },
        bias: wgpu::DepthBiasState {
            constant: opt_f32(ds, "depthBias", context)?.unwrap_or(0.0) as i32,
            slope_scale: opt_f32(ds, "depthBiasSlopeScale", context)?.unwrap_or(0.0),
            clamp: opt_f32(ds, "depthBiasClamp", context)?.unwrap_or(0.0),
        },
    }))
}

fn extract_multisample(ms: &JsValue, context: &mut Context) -> JsResult<wgpu::MultisampleState> {
    if !ms.is_object() {
        return Ok(wgpu::MultisampleState::default());
    }
    Ok(wgpu::MultisampleState {
        count: opt_u32(ms, "count", context)?.unwrap_or(1),
        mask: opt_u64(ms, "mask", context)?.unwrap_or(0xFFFF_FFFF),
        alpha_to_coverage_enabled: opt_bool(ms, "alphaToCoverageEnabled", false, context)?,
    })
}

fn extract_blend_component(
    comp: &JsValue,
    context: &mut Context,
) -> JsResult<wgpu::BlendComponent> {
    if !comp.is_object() {
        return Ok(wgpu::BlendComponent::REPLACE);
    }
    let src_s = opt_str(comp, "srcFactor", context)?;
    let dst_s = opt_str(comp, "dstFactor", context)?;
    let op_s = opt_str(comp, "operation", context)?;
    Ok(wgpu::BlendComponent {
        src_factor: parse::parse_blend_factor(src_s.as_deref(), wgpu::BlendFactor::One)
            .ok_or_else(|| bad_enum("srcFactor", src_s.as_deref().unwrap_or("")))?,
        dst_factor: parse::parse_blend_factor(dst_s.as_deref(), wgpu::BlendFactor::Zero)
            .ok_or_else(|| bad_enum("dstFactor", dst_s.as_deref().unwrap_or("")))?,
        operation: parse::parse_blend_operation(op_s.as_deref())
            .ok_or_else(|| bad_enum("operation", op_s.as_deref().unwrap_or("")))?,
    })
}

fn extract_fragment_state(
    frag: &JsValue,
    context: &mut Context,
) -> JsResult<Option<FragmentStateDesc>> {
    if !frag.is_object() {
        return Ok(None);
    }
    let mod_val = get(frag, "module", context)?;
    let module = this_handle(&mod_val, Kind::GpuShaderModule, "GPUShaderModule")?;
    let targets_val = get(frag, "targets", context)?;
    let mut targets = Vec::new();
    for item in list_of(&targets_val, context)? {
        if item.is_null_or_undefined() {
            targets.push(None);
            continue;
        }
        let fmt_s = opt_str(&item, "format", context)?.unwrap_or_default();
        let format =
            parse::parse_texture_format(&fmt_s).ok_or_else(|| bad_enum("target.format", &fmt_s))?;
        let blend_val = get(&item, "blend", context)?;
        let blend = if blend_val.is_object() {
            Some(wgpu::BlendState {
                color: extract_blend_component(&get(&blend_val, "color", context)?, context)?,
                alpha: extract_blend_component(&get(&blend_val, "alpha", context)?, context)?,
            })
        } else {
            None
        };
        let write_bits = opt_u32(&item, "writeMask", context)?.unwrap_or(0xF);
        targets.push(Some(wgpu::ColorTargetState {
            format,
            blend,
            write_mask: wgpu::ColorWrites::from_bits_truncate(write_bits),
        }));
    }
    Ok(Some(FragmentStateDesc {
        module,
        entry_point: opt_str(frag, "entryPoint", context)?,
        constants: extract_constants(frag, context)?,
        targets,
    }))
}

pub fn extract_render_pass_desc(desc: &JsValue, context: &mut Context) -> JsResult<RenderPassDesc> {
    let atts_val = get(desc, "colorAttachments", context)?;
    let mut color_attachments = Vec::new();
    for item in list_of(&atts_val, context)? {
        if item.is_null_or_undefined() {
            color_attachments.push(None);
            continue;
        }
        let view_val = get(&item, "view", context)?;
        let view = this_handle(&view_val, Kind::GpuTextureView, "GPUTextureView")?;
        let resolve_val = get(&item, "resolveTarget", context)?;
        let resolve_target = if resolve_val.is_null_or_undefined() {
            None
        } else {
            Some(this_handle(
                &resolve_val,
                Kind::GpuTextureView,
                "GPUTextureView",
            )?)
        };
        let load_s = opt_str(&item, "loadOp", context)?.unwrap_or_else(|| "load".into());
        let load_op = match load_s.as_str() {
            "clear" => {
                wgpu::LoadOp::Clear(extract_color(&get(&item, "clearValue", context)?, context)?)
            }
            "load" => wgpu::LoadOp::Load,
            _ => return Err(bad_enum("loadOp", &load_s)),
        };
        let store_s = opt_str(&item, "storeOp", context)?.unwrap_or_else(|| "store".into());
        let store_op =
            parse::parse_store_op(&store_s).ok_or_else(|| bad_enum("storeOp", &store_s))?;
        color_attachments.push(Some(ColorAttachmentDesc {
            view,
            depth_slice: opt_u32(&item, "depthSlice", context)?,
            resolve_target,
            load_op,
            store_op,
        }));
    }
    let ds_val = get(desc, "depthStencilAttachment", context)?;
    let depth_stencil_attachment = if ds_val.is_object() {
        Some(extract_depth_stencil_att(&ds_val, context)?)
    } else {
        None
    };
    Ok(RenderPassDesc {
        label: label_of(desc, context)?,
        color_attachments,
        depth_stencil_attachment,
    })
}

fn extract_depth_stencil_att(
    ds: &JsValue,
    context: &mut Context,
) -> JsResult<DepthStencilAttachmentDesc> {
    let view_val = get(ds, "view", context)?;
    let view = this_handle(&view_val, Kind::GpuTextureView, "GPUTextureView")?;
    let depth_ops = match opt_str(ds, "depthLoadOp", context)? {
        Some(load_s) => {
            let load = match load_s.as_str() {
                "clear" => {
                    wgpu::LoadOp::Clear(opt_f32(ds, "depthClearValue", context)?.unwrap_or(1.0))
                }
                "load" => wgpu::LoadOp::Load,
                _ => return Err(bad_enum("depthLoadOp", &load_s)),
            };
            let store_s = opt_str(ds, "depthStoreOp", context)?.unwrap_or_else(|| "store".into());
            let store = parse::parse_store_op(&store_s)
                .ok_or_else(|| bad_enum("depthStoreOp", &store_s))?;
            Some(wgpu::Operations { load, store })
        }
        None => None,
    };
    let stencil_ops = match opt_str(ds, "stencilLoadOp", context)? {
        Some(load_s) => {
            let load = match load_s.as_str() {
                "clear" => {
                    wgpu::LoadOp::Clear(opt_u32(ds, "stencilClearValue", context)?.unwrap_or(0))
                }
                "load" => wgpu::LoadOp::Load,
                _ => return Err(bad_enum("stencilLoadOp", &load_s)),
            };
            let store_s = opt_str(ds, "stencilStoreOp", context)?.unwrap_or_else(|| "store".into());
            let store = parse::parse_store_op(&store_s)
                .ok_or_else(|| bad_enum("stencilStoreOp", &store_s))?;
            Some(wgpu::Operations { load, store })
        }
        None => None,
    };
    Ok(DepthStencilAttachmentDesc {
        view,
        depth_ops,
        stencil_ops,
    })
}

pub fn extract_texel_copy_buffer(
    info: &JsValue,
    context: &mut Context,
) -> JsResult<TexelCopyBufferDesc> {
    let buf_val = get(info, "buffer", context)?;
    let buffer = this_handle(&buf_val, Kind::GpuBuffer, "GPUBuffer")?;
    Ok(TexelCopyBufferDesc {
        buffer,
        offset: opt_u64(info, "offset", context)?.unwrap_or(0),
        bytes_per_row: opt_u32(info, "bytesPerRow", context)?,
        rows_per_image: opt_u32(info, "rowsPerImage", context)?,
    })
}

pub fn extract_texel_copy_texture(
    info: &JsValue,
    context: &mut Context,
) -> JsResult<TexelCopyTextureDesc> {
    let tex_val = get(info, "texture", context)?;
    let texture = this_handle(&tex_val, Kind::GpuTexture, "GPUTexture")?;
    let aspect_s = opt_str(info, "aspect", context)?;
    let aspect = parse::parse_texture_aspect(aspect_s.as_deref())
        .ok_or_else(|| bad_enum("aspect", aspect_s.as_deref().unwrap_or("")))?;
    Ok(TexelCopyTextureDesc {
        texture,
        mip_level: opt_u32(info, "mipLevel", context)?.unwrap_or(0),
        origin: extract_origin3d(&get(info, "origin", context)?, context)?,
        aspect,
    })
}

pub fn extract_texel_buffer_layout(
    layout: &JsValue,
    context: &mut Context,
) -> JsResult<wgpu::TexelCopyBufferLayout> {
    Ok(wgpu::TexelCopyBufferLayout {
        offset: opt_u64(layout, "offset", context)?.unwrap_or(0),
        bytes_per_row: opt_u32(layout, "bytesPerRow", context)?,
        rows_per_image: opt_u32(layout, "rowsPerImage", context)?,
    })
}

/// Extracts raw bytes from an `ArrayBuffer`, `TypedArray`, or `DataView`, returning the byte
/// slice and the element stride (1 for `ArrayBuffer`/`DataView`, `BYTES_PER_ELEMENT` for TypedArrays).
pub fn buffer_source_bytes(value: &JsValue, context: &mut Context) -> JsResult<(Vec<u8>, usize)> {
    let bytes = verve::encoding::bytes_of(value, context)?
        .ok_or_else(|| type_error("Expected an ArrayBuffer or ArrayBufferView"))?;
    let elem_size = value
        .as_object()
        .and_then(|o| o.get(js_string!("BYTES_PER_ELEMENT"), context).ok())
        .and_then(|v| v.as_number())
        .map_or(1, |n| (n as usize).max(1));
    Ok((bytes, elem_size))
}
