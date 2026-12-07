//! Parsing and formatting between WebGPU string enums (W3C WebGPU spec) and `wgpu` types.

use crate::surface::SurfaceAlpha;

/// Parses a `GPUPowerPreference` string.
pub fn parse_power_preference(name: Option<&str>) -> wgpu::PowerPreference {
    match name {
        Some("low-power") => wgpu::PowerPreference::LowPower,
        Some("high-performance") => wgpu::PowerPreference::HighPerformance,
        _ => wgpu::PowerPreference::None,
    }
}

/// Parses a `GPUCanvasAlphaMode` string.
pub fn parse_alpha_mode(name: Option<&str>) -> Option<SurfaceAlpha> {
    match name.unwrap_or("opaque") {
        "opaque" => Some(SurfaceAlpha::Opaque),
        "premultiplied" => Some(SurfaceAlpha::Premultiplied),
        _ => None,
    }
}

/// Formats a `wgpu::TextureFormat` back to its WebGPU string name.
pub fn format_name(format: wgpu::TextureFormat) -> &'static str {
    match format {
        wgpu::TextureFormat::R8Unorm => "r8unorm",
        wgpu::TextureFormat::R8Snorm => "r8snorm",
        wgpu::TextureFormat::R8Uint => "r8uint",
        wgpu::TextureFormat::R8Sint => "r8sint",
        wgpu::TextureFormat::R16Uint => "r16uint",
        wgpu::TextureFormat::R16Sint => "r16sint",
        wgpu::TextureFormat::R16Float => "r16float",
        wgpu::TextureFormat::Rg8Unorm => "rg8unorm",
        wgpu::TextureFormat::Rg8Snorm => "rg8snorm",
        wgpu::TextureFormat::Rg8Uint => "rg8uint",
        wgpu::TextureFormat::Rg8Sint => "rg8sint",
        wgpu::TextureFormat::R32Uint => "r32uint",
        wgpu::TextureFormat::R32Sint => "r32sint",
        wgpu::TextureFormat::R32Float => "r32float",
        wgpu::TextureFormat::Rg16Uint => "rg16uint",
        wgpu::TextureFormat::Rg16Sint => "rg16sint",
        wgpu::TextureFormat::Rg16Float => "rg16float",
        wgpu::TextureFormat::Rgba8Unorm => "rgba8unorm",
        wgpu::TextureFormat::Rgba8UnormSrgb => "rgba8unorm-srgb",
        wgpu::TextureFormat::Rgba8Snorm => "rgba8snorm",
        wgpu::TextureFormat::Rgba8Uint => "rgba8uint",
        wgpu::TextureFormat::Rgba8Sint => "rgba8sint",
        wgpu::TextureFormat::Bgra8Unorm => "bgra8unorm",
        wgpu::TextureFormat::Bgra8UnormSrgb => "bgra8unorm-srgb",
        wgpu::TextureFormat::Rgb9e5Ufloat => "rgb9e5ufloat",
        wgpu::TextureFormat::Rgb10a2Uint => "rgb10a2uint",
        wgpu::TextureFormat::Rgb10a2Unorm => "rgb10a2unorm",
        wgpu::TextureFormat::Rg11b10Ufloat => "rg11b10ufloat",
        wgpu::TextureFormat::Rg32Uint => "rg32uint",
        wgpu::TextureFormat::Rg32Sint => "rg32sint",
        wgpu::TextureFormat::Rg32Float => "rg32float",
        wgpu::TextureFormat::Rgba16Uint => "rgba16uint",
        wgpu::TextureFormat::Rgba16Sint => "rgba16sint",
        wgpu::TextureFormat::Rgba16Float => "rgba16float",
        wgpu::TextureFormat::Rgba32Uint => "rgba32uint",
        wgpu::TextureFormat::Rgba32Sint => "rgba32sint",
        wgpu::TextureFormat::Rgba32Float => "rgba32float",
        wgpu::TextureFormat::Stencil8 => "stencil8",
        wgpu::TextureFormat::Depth16Unorm => "depth16unorm",
        wgpu::TextureFormat::Depth24Plus => "depth24plus",
        wgpu::TextureFormat::Depth24PlusStencil8 => "depth24plus-stencil8",
        wgpu::TextureFormat::Depth32Float => "depth32float",
        wgpu::TextureFormat::Depth32FloatStencil8 => "depth32float-stencil8",
        _ => "rgba8unorm",
    }
}

/// Parses a `GPUTextureFormat` string.
pub fn parse_texture_format(name: &str) -> Option<wgpu::TextureFormat> {
    Some(match name {
        "r8unorm" => wgpu::TextureFormat::R8Unorm,
        "r8snorm" => wgpu::TextureFormat::R8Snorm,
        "r8uint" => wgpu::TextureFormat::R8Uint,
        "r8sint" => wgpu::TextureFormat::R8Sint,
        "r16uint" => wgpu::TextureFormat::R16Uint,
        "r16sint" => wgpu::TextureFormat::R16Sint,
        "r16float" => wgpu::TextureFormat::R16Float,
        "rg8unorm" => wgpu::TextureFormat::Rg8Unorm,
        "rg8snorm" => wgpu::TextureFormat::Rg8Snorm,
        "rg8uint" => wgpu::TextureFormat::Rg8Uint,
        "rg8sint" => wgpu::TextureFormat::Rg8Sint,
        "r32uint" => wgpu::TextureFormat::R32Uint,
        "r32sint" => wgpu::TextureFormat::R32Sint,
        "r32float" => wgpu::TextureFormat::R32Float,
        "rg16uint" => wgpu::TextureFormat::Rg16Uint,
        "rg16sint" => wgpu::TextureFormat::Rg16Sint,
        "rg16float" => wgpu::TextureFormat::Rg16Float,
        "rgba8unorm" => wgpu::TextureFormat::Rgba8Unorm,
        "rgba8unorm-srgb" => wgpu::TextureFormat::Rgba8UnormSrgb,
        "rgba8snorm" => wgpu::TextureFormat::Rgba8Snorm,
        "rgba8uint" => wgpu::TextureFormat::Rgba8Uint,
        "rgba8sint" => wgpu::TextureFormat::Rgba8Sint,
        "bgra8unorm" => wgpu::TextureFormat::Bgra8Unorm,
        "bgra8unorm-srgb" => wgpu::TextureFormat::Bgra8UnormSrgb,
        "rgb9e5ufloat" => wgpu::TextureFormat::Rgb9e5Ufloat,
        "rgb10a2uint" => wgpu::TextureFormat::Rgb10a2Uint,
        "rgb10a2unorm" => wgpu::TextureFormat::Rgb10a2Unorm,
        "rg11b10ufloat" => wgpu::TextureFormat::Rg11b10Ufloat,
        "rg32uint" => wgpu::TextureFormat::Rg32Uint,
        "rg32sint" => wgpu::TextureFormat::Rg32Sint,
        "rg32float" => wgpu::TextureFormat::Rg32Float,
        "rgba16uint" => wgpu::TextureFormat::Rgba16Uint,
        "rgba16sint" => wgpu::TextureFormat::Rgba16Sint,
        "rgba16float" => wgpu::TextureFormat::Rgba16Float,
        "rgba32uint" => wgpu::TextureFormat::Rgba32Uint,
        "rgba32sint" => wgpu::TextureFormat::Rgba32Sint,
        "rgba32float" => wgpu::TextureFormat::Rgba32Float,
        "stencil8" => wgpu::TextureFormat::Stencil8,
        "depth16unorm" => wgpu::TextureFormat::Depth16Unorm,
        "depth24plus" => wgpu::TextureFormat::Depth24Plus,
        "depth24plus-stencil8" => wgpu::TextureFormat::Depth24PlusStencil8,
        "depth32float" => wgpu::TextureFormat::Depth32Float,
        "depth32float-stencil8" => wgpu::TextureFormat::Depth32FloatStencil8,
        _ => return None,
    })
}

/// Parses a `GPUVertexFormat` string.
pub fn parse_vertex_format(name: &str) -> Option<wgpu::VertexFormat> {
    Some(match name {
        "uint8" => wgpu::VertexFormat::Uint8,
        "uint8x2" => wgpu::VertexFormat::Uint8x2,
        "uint8x4" => wgpu::VertexFormat::Uint8x4,
        "sint8" => wgpu::VertexFormat::Sint8,
        "sint8x2" => wgpu::VertexFormat::Sint8x2,
        "sint8x4" => wgpu::VertexFormat::Sint8x4,
        "unorm8" => wgpu::VertexFormat::Unorm8,
        "unorm8x2" => wgpu::VertexFormat::Unorm8x2,
        "unorm8x4" => wgpu::VertexFormat::Unorm8x4,
        "snorm8" => wgpu::VertexFormat::Snorm8,
        "snorm8x2" => wgpu::VertexFormat::Snorm8x2,
        "snorm8x4" => wgpu::VertexFormat::Snorm8x4,
        "uint16" => wgpu::VertexFormat::Uint16,
        "uint16x2" => wgpu::VertexFormat::Uint16x2,
        "uint16x4" => wgpu::VertexFormat::Uint16x4,
        "sint16" => wgpu::VertexFormat::Sint16,
        "sint16x2" => wgpu::VertexFormat::Sint16x2,
        "sint16x4" => wgpu::VertexFormat::Sint16x4,
        "unorm16" => wgpu::VertexFormat::Unorm16,
        "unorm16x2" => wgpu::VertexFormat::Unorm16x2,
        "unorm16x4" => wgpu::VertexFormat::Unorm16x4,
        "snorm16" => wgpu::VertexFormat::Snorm16,
        "snorm16x2" => wgpu::VertexFormat::Snorm16x2,
        "snorm16x4" => wgpu::VertexFormat::Snorm16x4,
        "float16" => wgpu::VertexFormat::Float16,
        "float16x2" => wgpu::VertexFormat::Float16x2,
        "float16x4" => wgpu::VertexFormat::Float16x4,
        "float32" => wgpu::VertexFormat::Float32,
        "float32x2" => wgpu::VertexFormat::Float32x2,
        "float32x3" => wgpu::VertexFormat::Float32x3,
        "float32x4" => wgpu::VertexFormat::Float32x4,
        "uint32" => wgpu::VertexFormat::Uint32,
        "uint32x2" => wgpu::VertexFormat::Uint32x2,
        "uint32x3" => wgpu::VertexFormat::Uint32x3,
        "uint32x4" => wgpu::VertexFormat::Uint32x4,
        "sint32" => wgpu::VertexFormat::Sint32,
        "sint32x2" => wgpu::VertexFormat::Sint32x2,
        "sint32x3" => wgpu::VertexFormat::Sint32x3,
        "sint32x4" => wgpu::VertexFormat::Sint32x4,
        "unorm10-10-10-2" => wgpu::VertexFormat::Unorm10_10_10_2,
        "unorm8x4-bgra" => wgpu::VertexFormat::Unorm8x4Bgra,
        _ => return None,
    })
}

pub fn parse_vertex_step_mode(name: Option<&str>) -> Option<wgpu::VertexStepMode> {
    Some(match name.unwrap_or("vertex") {
        "vertex" => wgpu::VertexStepMode::Vertex,
        "instance" => wgpu::VertexStepMode::Instance,
        _ => return None,
    })
}

pub fn parse_primitive_topology(name: Option<&str>) -> Option<wgpu::PrimitiveTopology> {
    Some(match name.unwrap_or("triangle-list") {
        "point-list" => wgpu::PrimitiveTopology::PointList,
        "line-list" => wgpu::PrimitiveTopology::LineList,
        "line-strip" => wgpu::PrimitiveTopology::LineStrip,
        "triangle-list" => wgpu::PrimitiveTopology::TriangleList,
        "triangle-strip" => wgpu::PrimitiveTopology::TriangleStrip,
        _ => return None,
    })
}

pub fn parse_index_format(name: &str) -> Option<wgpu::IndexFormat> {
    Some(match name {
        "uint16" => wgpu::IndexFormat::Uint16,
        "uint32" => wgpu::IndexFormat::Uint32,
        _ => return None,
    })
}

pub fn parse_front_face(name: Option<&str>) -> Option<wgpu::FrontFace> {
    Some(match name.unwrap_or("ccw") {
        "ccw" => wgpu::FrontFace::Ccw,
        "cw" => wgpu::FrontFace::Cw,
        _ => return None,
    })
}

pub fn parse_cull_mode(name: Option<&str>) -> Option<Option<wgpu::Face>> {
    Some(match name.unwrap_or("none") {
        "none" => None,
        "front" => Some(wgpu::Face::Front),
        "back" => Some(wgpu::Face::Back),
        _ => return None,
    })
}

pub fn parse_compare_function(name: &str) -> Option<wgpu::CompareFunction> {
    Some(match name {
        "never" => wgpu::CompareFunction::Never,
        "less" => wgpu::CompareFunction::Less,
        "equal" => wgpu::CompareFunction::Equal,
        "less-equal" => wgpu::CompareFunction::LessEqual,
        "greater" => wgpu::CompareFunction::Greater,
        "not-equal" => wgpu::CompareFunction::NotEqual,
        "greater-equal" => wgpu::CompareFunction::GreaterEqual,
        "always" => wgpu::CompareFunction::Always,
        _ => return None,
    })
}

pub fn parse_stencil_operation(name: Option<&str>) -> Option<wgpu::StencilOperation> {
    Some(match name.unwrap_or("keep") {
        "keep" => wgpu::StencilOperation::Keep,
        "zero" => wgpu::StencilOperation::Zero,
        "replace" => wgpu::StencilOperation::Replace,
        "invert" => wgpu::StencilOperation::Invert,
        "increment-clamp" => wgpu::StencilOperation::IncrementClamp,
        "decrement-clamp" => wgpu::StencilOperation::DecrementClamp,
        "increment-wrap" => wgpu::StencilOperation::IncrementWrap,
        "decrement-wrap" => wgpu::StencilOperation::DecrementWrap,
        _ => return None,
    })
}

pub fn parse_blend_factor(
    name: Option<&str>,
    default: wgpu::BlendFactor,
) -> Option<wgpu::BlendFactor> {
    let Some(name) = name else {
        return Some(default);
    };
    Some(match name {
        "zero" => wgpu::BlendFactor::Zero,
        "one" => wgpu::BlendFactor::One,
        "src" => wgpu::BlendFactor::Src,
        "one-minus-src" => wgpu::BlendFactor::OneMinusSrc,
        "src-alpha" => wgpu::BlendFactor::SrcAlpha,
        "one-minus-src-alpha" => wgpu::BlendFactor::OneMinusSrcAlpha,
        "dst" => wgpu::BlendFactor::Dst,
        "one-minus-dst" => wgpu::BlendFactor::OneMinusDst,
        "dst-alpha" => wgpu::BlendFactor::DstAlpha,
        "one-minus-dst-alpha" => wgpu::BlendFactor::OneMinusDstAlpha,
        "src-alpha-saturated" => wgpu::BlendFactor::SrcAlphaSaturated,
        "constant" => wgpu::BlendFactor::Constant,
        "one-minus-constant" => wgpu::BlendFactor::OneMinusConstant,
        "src1" => wgpu::BlendFactor::Src1,
        "one-minus-src1" => wgpu::BlendFactor::OneMinusSrc1,
        "src1-alpha" => wgpu::BlendFactor::Src1Alpha,
        "one-minus-src1-alpha" => wgpu::BlendFactor::OneMinusSrc1Alpha,
        _ => return None,
    })
}

pub fn parse_blend_operation(name: Option<&str>) -> Option<wgpu::BlendOperation> {
    Some(match name.unwrap_or("add") {
        "add" => wgpu::BlendOperation::Add,
        "subtract" => wgpu::BlendOperation::Subtract,
        "reverse-subtract" => wgpu::BlendOperation::ReverseSubtract,
        "min" => wgpu::BlendOperation::Min,
        "max" => wgpu::BlendOperation::Max,
        _ => return None,
    })
}

pub fn parse_address_mode(name: Option<&str>) -> Option<wgpu::AddressMode> {
    Some(match name.unwrap_or("clamp-to-edge") {
        "clamp-to-edge" => wgpu::AddressMode::ClampToEdge,
        "repeat" => wgpu::AddressMode::Repeat,
        "mirror-repeat" => wgpu::AddressMode::MirrorRepeat,
        _ => return None,
    })
}

pub fn parse_filter_mode(name: Option<&str>) -> Option<wgpu::FilterMode> {
    Some(match name.unwrap_or("nearest") {
        "nearest" => wgpu::FilterMode::Nearest,
        "linear" => wgpu::FilterMode::Linear,
        _ => return None,
    })
}

pub fn parse_mipmap_filter_mode(name: Option<&str>) -> Option<wgpu::MipmapFilterMode> {
    Some(match name.unwrap_or("nearest") {
        "nearest" => wgpu::MipmapFilterMode::Nearest,
        "linear" => wgpu::MipmapFilterMode::Linear,
        _ => return None,
    })
}

pub fn parse_texture_dimension(name: Option<&str>) -> Option<wgpu::TextureDimension> {
    Some(match name.unwrap_or("2d") {
        "1d" => wgpu::TextureDimension::D1,
        "2d" => wgpu::TextureDimension::D2,
        "3d" => wgpu::TextureDimension::D3,
        _ => return None,
    })
}

pub fn parse_texture_view_dimension(name: &str) -> Option<wgpu::TextureViewDimension> {
    Some(match name {
        "1d" => wgpu::TextureViewDimension::D1,
        "2d" => wgpu::TextureViewDimension::D2,
        "2d-array" => wgpu::TextureViewDimension::D2Array,
        "cube" => wgpu::TextureViewDimension::Cube,
        "cube-array" => wgpu::TextureViewDimension::CubeArray,
        "3d" => wgpu::TextureViewDimension::D3,
        _ => return None,
    })
}

pub fn parse_texture_aspect(name: Option<&str>) -> Option<wgpu::TextureAspect> {
    Some(match name.unwrap_or("all") {
        "all" => wgpu::TextureAspect::All,
        "stencil-only" => wgpu::TextureAspect::StencilOnly,
        "depth-only" => wgpu::TextureAspect::DepthOnly,
        _ => return None,
    })
}

pub fn parse_store_op(name: &str) -> Option<wgpu::StoreOp> {
    Some(match name {
        "store" => wgpu::StoreOp::Store,
        "discard" => wgpu::StoreOp::Discard,
        _ => return None,
    })
}

pub fn parse_buffer_binding_type(name: Option<&str>) -> Option<wgpu::BufferBindingType> {
    Some(match name.unwrap_or("uniform") {
        "uniform" => wgpu::BufferBindingType::Uniform,
        "storage" => wgpu::BufferBindingType::Storage { read_only: false },
        "read-only-storage" => wgpu::BufferBindingType::Storage { read_only: true },
        _ => return None,
    })
}

pub fn parse_sampler_binding_type(name: Option<&str>) -> Option<wgpu::SamplerBindingType> {
    Some(match name.unwrap_or("filtering") {
        "filtering" => wgpu::SamplerBindingType::Filtering,
        "non-filtering" => wgpu::SamplerBindingType::NonFiltering,
        "comparison" => wgpu::SamplerBindingType::Comparison,
        _ => return None,
    })
}

pub fn parse_texture_sample_type(name: Option<&str>) -> Option<wgpu::TextureSampleType> {
    Some(match name.unwrap_or("float") {
        "float" => wgpu::TextureSampleType::Float { filterable: true },
        "unfilterable-float" => wgpu::TextureSampleType::Float { filterable: false },
        "depth" => wgpu::TextureSampleType::Depth,
        "sint" => wgpu::TextureSampleType::Sint,
        "uint" => wgpu::TextureSampleType::Uint,
        _ => return None,
    })
}

pub fn parse_storage_texture_access(name: Option<&str>) -> Option<wgpu::StorageTextureAccess> {
    Some(match name.unwrap_or("write-only") {
        "write-only" => wgpu::StorageTextureAccess::WriteOnly,
        "read-only" => wgpu::StorageTextureAccess::ReadOnly,
        "read-write" => wgpu::StorageTextureAccess::ReadWrite,
        _ => return None,
    })
}

pub fn parse_error_filter(name: &str) -> Option<wgpu::ErrorFilter> {
    Some(match name {
        "validation" => wgpu::ErrorFilter::Validation,
        "out-of-memory" => wgpu::ErrorFilter::OutOfMemory,
        "internal" => wgpu::ErrorFilter::Internal,
        _ => return None,
    })
}

pub fn parse_feature(name: &str) -> Option<wgpu::Features> {
    Some(match name {
        "depth-clip-control" => wgpu::Features::DEPTH_CLIP_CONTROL,
        "depth32float-stencil8" => wgpu::Features::DEPTH32FLOAT_STENCIL8,
        "texture-compression-bc" => wgpu::Features::TEXTURE_COMPRESSION_BC,
        "texture-compression-etc2" => wgpu::Features::TEXTURE_COMPRESSION_ETC2,
        "texture-compression-astc" => wgpu::Features::TEXTURE_COMPRESSION_ASTC,
        "timestamp-query" => wgpu::Features::TIMESTAMP_QUERY,
        "indirect-first-instance" => wgpu::Features::INDIRECT_FIRST_INSTANCE,
        "shader-f16" => wgpu::Features::SHADER_F16,
        "rg11b10ufloat-renderable" => wgpu::Features::RG11B10UFLOAT_RENDERABLE,
        "bgra8unorm-storage" => wgpu::Features::BGRA8UNORM_STORAGE,
        "float32-filterable" => wgpu::Features::FLOAT32_FILTERABLE,
        "float32-blendable" => wgpu::Features::FLOAT32_BLENDABLE,
        "dual-source-blending" => wgpu::Features::DUAL_SOURCE_BLENDING,
        "clip-distances" => wgpu::Features::CLIP_DISTANCES,
        _ => return None,
    })
}

/// Lists standard WebGPU feature names supported by `features`.
pub fn feature_names(features: wgpu::Features) -> Vec<&'static str> {
    const TABLE: &[(&str, wgpu::Features)] = &[
        ("depth-clip-control", wgpu::Features::DEPTH_CLIP_CONTROL),
        (
            "depth32float-stencil8",
            wgpu::Features::DEPTH32FLOAT_STENCIL8,
        ),
        (
            "texture-compression-bc",
            wgpu::Features::TEXTURE_COMPRESSION_BC,
        ),
        (
            "texture-compression-etc2",
            wgpu::Features::TEXTURE_COMPRESSION_ETC2,
        ),
        (
            "texture-compression-astc",
            wgpu::Features::TEXTURE_COMPRESSION_ASTC,
        ),
        ("timestamp-query", wgpu::Features::TIMESTAMP_QUERY),
        (
            "indirect-first-instance",
            wgpu::Features::INDIRECT_FIRST_INSTANCE,
        ),
        ("shader-f16", wgpu::Features::SHADER_F16),
        (
            "rg11b10ufloat-renderable",
            wgpu::Features::RG11B10UFLOAT_RENDERABLE,
        ),
        ("bgra8unorm-storage", wgpu::Features::BGRA8UNORM_STORAGE),
        ("float32-filterable", wgpu::Features::FLOAT32_FILTERABLE),
        ("float32-blendable", wgpu::Features::FLOAT32_BLENDABLE),
        ("dual-source-blending", wgpu::Features::DUAL_SOURCE_BLENDING),
        ("clip-distances", wgpu::Features::CLIP_DISTANCES),
    ];
    TABLE
        .iter()
        .filter(|(_, flag)| features.contains(*flag))
        .map(|(name, _)| *name)
        .collect()
}
