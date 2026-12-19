use verve_gpu::surface::SurfaceAlpha;
use verve_gpu::webgpu::parse;
use verve_gpu::wgpu;

#[test]
fn texture_formats_roundtrip_and_reject_unknown_names() {
    let valid_names = [
        "r8unorm",
        "r8snorm",
        "r8uint",
        "r8sint",
        "r16uint",
        "r16sint",
        "r16float",
        "rg8unorm",
        "rg8snorm",
        "rg8uint",
        "rg8sint",
        "r32uint",
        "r32sint",
        "r32float",
        "rg16uint",
        "rg16sint",
        "rg16float",
        "rgba8unorm",
        "rgba8unorm-srgb",
        "rgba8snorm",
        "rgba8uint",
        "rgba8sint",
        "bgra8unorm",
        "bgra8unorm-srgb",
        "rgb9e5ufloat",
        "rgb10a2uint",
        "rgb10a2unorm",
        "rg11b10ufloat",
        "rg32uint",
        "rg32sint",
        "rg32float",
        "rgba16uint",
        "rgba16sint",
        "rgba16float",
        "rgba32uint",
        "rgba32sint",
        "rgba32float",
        "stencil8",
        "depth16unorm",
        "depth24plus",
        "depth24plus-stencil8",
        "depth32float",
        "depth32float-stencil8",
    ];
    for name in valid_names {
        let fmt = parse::parse_texture_format(name).unwrap_or_else(|| panic!("parse {name}"));
        assert_eq!(parse::format_name(fmt), name, "roundtrip {name}");
    }
    for bad in ["", "RGBA8UNORM", "rgb8unorm", "bc99-invalid", "yuv420"] {
        assert_eq!(parse::parse_texture_format(bad), None, "must reject {bad}");
    }
}

#[test]
fn vertex_formats_and_pipeline_enums_validate_inputs() {
    assert_eq!(
        parse::parse_vertex_format("float32x4"),
        Some(wgpu::VertexFormat::Float32x4)
    );
    assert_eq!(
        parse::parse_vertex_format("unorm10-10-10-2"),
        Some(wgpu::VertexFormat::Unorm10_10_10_2)
    );
    assert_eq!(
        parse::parse_vertex_format("unorm8x4-bgra"),
        Some(wgpu::VertexFormat::Unorm8x4Bgra)
    );
    assert_eq!(parse::parse_vertex_format("float64"), None);

    assert_eq!(
        parse::parse_vertex_step_mode(None),
        Some(wgpu::VertexStepMode::Vertex)
    );
    assert_eq!(
        parse::parse_vertex_step_mode(Some("instance")),
        Some(wgpu::VertexStepMode::Instance)
    );
    assert_eq!(parse::parse_vertex_step_mode(Some("per-draw")), None);

    assert_eq!(
        parse::parse_primitive_topology(None),
        Some(wgpu::PrimitiveTopology::TriangleList)
    );
    assert_eq!(
        parse::parse_primitive_topology(Some("line-strip")),
        Some(wgpu::PrimitiveTopology::LineStrip)
    );
    assert_eq!(parse::parse_primitive_topology(Some("triangle-fan")), None);

    assert_eq!(
        parse::parse_index_format("uint16"),
        Some(wgpu::IndexFormat::Uint16)
    );
    assert_eq!(
        parse::parse_index_format("uint32"),
        Some(wgpu::IndexFormat::Uint32)
    );
    assert_eq!(parse::parse_index_format("uint8"), None);

    assert_eq!(parse::parse_front_face(None), Some(wgpu::FrontFace::Ccw));
    assert_eq!(
        parse::parse_front_face(Some("cw")),
        Some(wgpu::FrontFace::Cw)
    );
    assert_eq!(parse::parse_front_face(Some("flip")), None);

    assert_eq!(parse::parse_cull_mode(None), Some(None));
    assert_eq!(
        parse::parse_cull_mode(Some("back")),
        Some(Some(wgpu::Face::Back))
    );
    assert_eq!(parse::parse_cull_mode(Some("both")), None);
}

#[test]
fn blend_compare_and_sampler_parsers_reject_invalid_values() {
    assert_eq!(
        parse::parse_power_preference(Some("low-power")),
        wgpu::PowerPreference::LowPower
    );
    assert_eq!(
        parse::parse_power_preference(Some("high-performance")),
        wgpu::PowerPreference::HighPerformance
    );
    assert_eq!(
        parse::parse_power_preference(Some("unknown")),
        wgpu::PowerPreference::None
    );

    assert_eq!(parse::parse_alpha_mode(None), Some(SurfaceAlpha::Opaque));
    assert_eq!(
        parse::parse_alpha_mode(Some("premultiplied")),
        Some(SurfaceAlpha::Premultiplied)
    );
    assert_eq!(parse::parse_alpha_mode(Some("straight")), None);

    assert_eq!(
        parse::parse_compare_function("less-equal"),
        Some(wgpu::CompareFunction::LessEqual)
    );
    assert_eq!(parse::parse_compare_function("approx"), None);

    assert_eq!(
        parse::parse_stencil_operation(Some("increment-wrap")),
        Some(wgpu::StencilOperation::IncrementWrap)
    );
    assert_eq!(parse::parse_stencil_operation(Some("bogus")), None);

    assert_eq!(
        parse::parse_blend_factor(None, wgpu::BlendFactor::One),
        Some(wgpu::BlendFactor::One)
    );
    assert_eq!(
        parse::parse_blend_factor(Some("one-minus-src-alpha"), wgpu::BlendFactor::Zero),
        Some(wgpu::BlendFactor::OneMinusSrcAlpha)
    );
    assert_eq!(
        parse::parse_blend_factor(Some("invalid"), wgpu::BlendFactor::Zero),
        None
    );
    assert_eq!(
        parse::parse_blend_operation(Some("reverse-subtract")),
        Some(wgpu::BlendOperation::ReverseSubtract)
    );
    assert_eq!(parse::parse_blend_operation(Some("mul")), None);

    assert_eq!(
        parse::parse_address_mode(Some("mirror-repeat")),
        Some(wgpu::AddressMode::MirrorRepeat)
    );
    assert_eq!(parse::parse_address_mode(Some("border")), None);
    assert_eq!(
        parse::parse_filter_mode(Some("linear")),
        Some(wgpu::FilterMode::Linear)
    );
    assert_eq!(parse::parse_filter_mode(Some("trilinear")), None);
    assert_eq!(
        parse::parse_mipmap_filter_mode(Some("linear")),
        Some(wgpu::MipmapFilterMode::Linear)
    );
    assert_eq!(parse::parse_mipmap_filter_mode(Some("cubic")), None);
}

#[test]
fn texture_binding_error_and_feature_parsers_reject_invalid_values() {
    assert_eq!(
        parse::parse_texture_dimension(Some("3d")),
        Some(wgpu::TextureDimension::D3)
    );
    assert_eq!(parse::parse_texture_dimension(Some("4d")), None);
    assert_eq!(
        parse::parse_texture_view_dimension("cube-array"),
        Some(wgpu::TextureViewDimension::CubeArray)
    );
    assert_eq!(parse::parse_texture_view_dimension("1d-array"), None);
    assert_eq!(
        parse::parse_texture_aspect(Some("depth-only")),
        Some(wgpu::TextureAspect::DepthOnly)
    );
    assert_eq!(parse::parse_texture_aspect(Some("color-only")), None);
    assert_eq!(
        parse::parse_store_op("discard"),
        Some(wgpu::StoreOp::Discard)
    );
    assert_eq!(parse::parse_store_op("clear"), None);

    assert_eq!(
        parse::parse_buffer_binding_type(Some("read-only-storage")),
        Some(wgpu::BufferBindingType::Storage { read_only: true })
    );
    assert_eq!(parse::parse_buffer_binding_type(Some("dynamic")), None);
    assert_eq!(
        parse::parse_sampler_binding_type(Some("comparison")),
        Some(wgpu::SamplerBindingType::Comparison)
    );
    assert_eq!(parse::parse_sampler_binding_type(Some("shadow")), None);
    assert_eq!(
        parse::parse_texture_sample_type(Some("unfilterable-float")),
        Some(wgpu::TextureSampleType::Float { filterable: false })
    );
    assert_eq!(parse::parse_texture_sample_type(Some("fixed")), None);
    assert_eq!(
        parse::parse_storage_texture_access(Some("read-write")),
        Some(wgpu::StorageTextureAccess::ReadWrite)
    );
    assert_eq!(parse::parse_storage_texture_access(Some("append")), None);

    assert_eq!(
        parse::parse_error_filter("out-of-memory"),
        Some(wgpu::ErrorFilter::OutOfMemory)
    );
    assert_eq!(parse::parse_error_filter("fatal"), None);

    let flags = parse::parse_feature("timestamp-query").expect("timestamp-query")
        | parse::parse_feature("shader-f16").expect("shader-f16");
    assert_eq!(parse::parse_feature("nonexistent-ext"), None);
    let names = parse::feature_names(flags);
    assert!(names.contains(&"timestamp-query"));
    assert!(names.contains(&"shader-f16"));
    assert_eq!(names.len(), 2);
}
