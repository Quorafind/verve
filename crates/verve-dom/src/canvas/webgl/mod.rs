//! WebGL 1 and WebGL 2 WebIDL class installation, GL constant tables, and canvas context wiring.

mod draw;
mod resources;
mod shaders;
mod state_ops;
pub(super) mod trace;

use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue};
use verve::native::{get, illegal_constructor, js_text};
use verve_gpu::webgl::constants as gl;
use verve_gpu::webgl::state::WebGlAttributes;

use crate::bind::{Accessor, Kind, WebIdlClass, extend_prototype, handle_of, webidl_class};
use crate::canvas::context2d::CanvasOwner;
use crate::canvas::store::{
    CanvasId, CanvasStore, ContextMode, canvas_object, illegal_invocation, owner_value_of,
};
use crate::dom::{Dom, Namespace, NodeId};
use crate::state::shared;

/// Extracts the `CanvasId` behind a `WebGLRenderingContext` or `WebGL2RenderingContext`.
pub(crate) fn gl_id(this: &JsValue) -> JsResult<CanvasId> {
    handle_of(this, Kind::WebGlContext)
        .or_else(|| handle_of(this, Kind::WebGl2Context))
        .ok_or_else(|| illegal_invocation("WebGLRenderingContext"))
}

const CONTEXT_ACCESSORS: &[Accessor] = &[
    (
        "canvas",
        Some(|this, _, cx| owner_value_of(gl_id(this)?, cx)),
        None,
    ),
    (
        "drawingBufferWidth",
        Some(|this, _, cx| {
            let id = gl_id(this)?;
            let w = shared(cx)
                .borrow()
                .canvas
                .gpu
                .webgl
                .get(&id)
                .map_or(0, |g| g.drawing_buffer_size().0);
            Ok(w.into())
        }),
        None,
    ),
    (
        "drawingBufferHeight",
        Some(|this, _, cx| {
            let id = gl_id(this)?;
            let h = shared(cx)
                .borrow()
                .canvas
                .gpu
                .webgl
                .get(&id)
                .map_or(0, |g| g.drawing_buffer_size().1);
            Ok(h.into())
        }),
        None,
    ),
    (
        "drawingBufferColorSpace",
        Some(|_, _, _| Ok(js_text("srgb"))),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
    (
        "unpackColorSpace",
        Some(|_, _, _| Ok(js_text("srgb"))),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
];

const HANDLE_CLASSES: &[&str] = &[
    "WebGLBuffer",
    "WebGLTexture",
    "WebGLShader",
    "WebGLProgram",
    "WebGLFramebuffer",
    "WebGLRenderbuffer",
    "WebGLVertexArrayObject",
    "WebGLSampler",
    "WebGLUniformLocation",
    "WebGLSync",
    "WebGLQuery",
    "WebGLTransformFeedback",
    "WebGLActiveInfo",
    "WebGLShaderPrecisionFormat",
];

/// Registers `WebGLRenderingContext`, `WebGL2RenderingContext`, handle classes, and all GL enums.
pub fn install(context: &mut Context) -> JsResult<()> {
    for &name in HANDLE_CLASSES {
        webidl_class(
            context,
            WebIdlClass {
                name,
                length: 0,
                construct: illegal_constructor,
                parent: None,
                methods: &[],
                accessors: &[],
                statics: &[],
                global: true,
            },
        )?;
    }
    for ctx_name in ["WebGLRenderingContext", "WebGL2RenderingContext"] {
        let (ctor, proto) = webidl_class(
            context,
            WebIdlClass {
                name: ctx_name,
                length: 0,
                construct: illegal_constructor,
                parent: None,
                methods: state_ops::STATE_METHODS,
                accessors: CONTEXT_ACCESSORS,
                statics: &[],
                global: true,
            },
        )?;
        extend_prototype(context, &proto, shaders::SHADER_METHODS, &[])?;
        extend_prototype(context, &proto, resources::RESOURCE_METHODS, &[])?;
        extend_prototype(context, &proto, draw::DRAW_METHODS, &[])?;
        install_gl_constants(context, &ctor)?;
        install_gl_constants(context, &proto)?;
    }
    Ok(())
}

// 离树的能力探测只有在同文档已有绘制目标时才值得预热。只在首个上下文尝试
// 有界查找，避免构造整棵 DOM 的后代列表或触发布局。漏判仍走正常的资源初始化。
fn should_prewarm_adapter(
    dom: &Dom,
    canvas: &CanvasStore,
    node: NodeId,
    hidden: bool,
    first: bool,
) -> bool {
    const PROBE_SLOTS: usize = 2048;
    let html_canvas = |id| {
        dom.get(id).is_some_and(|n| {
            n.namespace == Namespace::Html
                && n.tag() == Some("canvas")
                && n.attr("hidden").is_none()
        })
    };
    if hidden || !html_canvas(node) {
        return false;
    }
    if dom.is_connected(node) {
        return true;
    }
    if !first {
        return false;
    }
    let document = dom.node_document(node);
    (0..PROBE_SLOTS)
        .filter_map(|index| dom.id_at(index))
        .any(|id| {
            // 已返回过上下文的画布已锁定模式，不是离树探测之后的新绘制目标。
            dom.is_connected(id)
                && html_canvas(id)
                && !canvas.elements.contains_key(&id)
                && dom.node_document(id) == document
        })
}

/// Returns (or creates) a WebGL 1 or WebGL 2 context for `<canvas>` `node`.
pub fn context_for_element(
    node: NodeId,
    (width, height): (u32, u32),
    is_webgl2: bool,
    options: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mode = if is_webgl2 {
        ContextMode::WebGl2
    } else {
        ContextMode::WebGl
    };
    let attrs = extract_attrs(options, context)?;
    let id = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if let Some(&existing) = state.canvas.elements.get(&node) {
            if state.canvas.modes.get(&existing).copied() != Some(mode) {
                return Ok(JsValue::null());
            }
            existing
        } else {
            let id = state.canvas.allocate();
            if !state.canvas.gpu.register_webgl(
                id,
                CanvasOwner::Element(node),
                width,
                height,
                is_webgl2,
                attrs,
            ) {
                return Ok(JsValue::null());
            }
            state.canvas.owners.insert(id, CanvasOwner::Element(node));
            state.canvas.modes.insert(id, mode);
            state.canvas.elements.insert(node, id);
            let first = state.canvas.gpu.webgl.len() == 1 || state.canvas.elements.len() == 1;
            if should_prewarm_adapter(&state.dom, &state.canvas, node, state.hidden, first) {
                verve_gpu::webgl::prewarm_shared_webgl_adapter();
            }
            id
        }
    };
    let class = if is_webgl2 {
        (Kind::WebGl2Context, "WebGL2RenderingContext")
    } else {
        (Kind::WebGlContext, "WebGLRenderingContext")
    };
    Ok(canvas_object(context, id, class).into())
}

/// Returns (or creates) a WebGL 1 or WebGL 2 context for an `OffscreenCanvas`.
pub fn context_for_offscreen(
    id: CanvasId,
    is_webgl2: bool,
    options: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mode = if is_webgl2 {
        ContextMode::WebGl2
    } else {
        ContextMode::WebGl
    };
    let attrs = extract_attrs(options, context)?;
    let ok = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        match state.canvas.modes.get(&id).copied() {
            Some(existing) if existing == mode => true,
            Some(_) => false,
            None => {
                let (w, h) = state.canvas.canvas_size(id).unwrap_or((300, 150));
                if !state.canvas.gpu.register_webgl(
                    id,
                    CanvasOwner::Offscreen,
                    w,
                    h,
                    is_webgl2,
                    attrs,
                ) {
                    return Ok(JsValue::null());
                }
                state.canvas.canvases.remove(&id);
                state.canvas.modes.insert(id, mode);
                true
            }
        }
    };
    if !ok {
        return Ok(JsValue::null());
    }
    let class = if is_webgl2 {
        (Kind::WebGl2Context, "WebGL2RenderingContext")
    } else {
        (Kind::WebGlContext, "WebGLRenderingContext")
    };
    Ok(canvas_object(context, id, class).into())
}

fn extract_attrs(opts: &JsValue, context: &mut Context) -> JsResult<WebGlAttributes> {
    let mut a = WebGlAttributes::default();
    if !opts.is_object() {
        return Ok(a);
    }
    let flag = |key: &str, default: bool, cx: &mut Context| -> JsResult<bool> {
        let v = get(opts, key, cx)?;
        Ok(if v.is_undefined() {
            default
        } else {
            v.to_boolean()
        })
    };
    a.alpha = flag("alpha", a.alpha, context)?;
    a.depth = flag("depth", a.depth, context)?;
    a.stencil = flag("stencil", a.stencil, context)?;
    a.antialias = flag("antialias", a.antialias, context)?;
    a.premultiplied_alpha = flag("premultipliedAlpha", a.premultiplied_alpha, context)?;
    a.preserve_drawing_buffer = flag("preserveDrawingBuffer", a.preserve_drawing_buffer, context)?;
    Ok(a)
}

const GL_CONSTANTS: &[(&str, u32)] = &[
    ("DEPTH_BUFFER_BIT", gl::DEPTH_BUFFER_BIT),
    ("STENCIL_BUFFER_BIT", gl::STENCIL_BUFFER_BIT),
    ("COLOR_BUFFER_BIT", gl::COLOR_BUFFER_BIT),
    ("POINTS", gl::POINTS),
    ("LINES", gl::LINES),
    ("LINE_LOOP", gl::LINE_LOOP),
    ("LINE_STRIP", gl::LINE_STRIP),
    ("TRIANGLES", gl::TRIANGLES),
    ("TRIANGLE_STRIP", gl::TRIANGLE_STRIP),
    ("TRIANGLE_FAN", gl::TRIANGLE_FAN),
    ("ZERO", gl::ZERO),
    ("ONE", gl::ONE),
    ("SRC_COLOR", gl::SRC_COLOR),
    ("ONE_MINUS_SRC_COLOR", gl::ONE_MINUS_SRC_COLOR),
    ("SRC_ALPHA", gl::SRC_ALPHA),
    ("ONE_MINUS_SRC_ALPHA", gl::ONE_MINUS_SRC_ALPHA),
    ("DST_ALPHA", gl::DST_ALPHA),
    ("ONE_MINUS_DST_ALPHA", gl::ONE_MINUS_DST_ALPHA),
    ("DST_COLOR", gl::DST_COLOR),
    ("ONE_MINUS_DST_COLOR", gl::ONE_MINUS_DST_COLOR),
    ("SRC_ALPHA_SATURATE", gl::SRC_ALPHA_SATURATE),
    ("CONSTANT_COLOR", gl::CONSTANT_COLOR),
    ("ONE_MINUS_CONSTANT_COLOR", gl::ONE_MINUS_CONSTANT_COLOR),
    ("CONSTANT_ALPHA", gl::CONSTANT_ALPHA),
    ("ONE_MINUS_CONSTANT_ALPHA", gl::ONE_MINUS_CONSTANT_ALPHA),
    ("FUNC_ADD", gl::FUNC_ADD),
    ("FUNC_SUBTRACT", gl::FUNC_SUBTRACT),
    ("FUNC_REVERSE_SUBTRACT", gl::FUNC_REVERSE_SUBTRACT),
    ("MIN", gl::MIN),
    ("MAX", gl::MAX),
    ("BLEND_EQUATION", gl::BLEND_EQUATION),
    ("BLEND_EQUATION_RGB", gl::BLEND_EQUATION_RGB),
    ("BLEND_EQUATION_ALPHA", gl::BLEND_EQUATION_ALPHA),
    ("BLEND_DST_RGB", gl::BLEND_DST_RGB),
    ("BLEND_SRC_RGB", gl::BLEND_SRC_RGB),
    ("BLEND_DST_ALPHA", gl::BLEND_DST_ALPHA),
    ("BLEND_SRC_ALPHA", gl::BLEND_SRC_ALPHA),
    ("BLEND_COLOR", gl::BLEND_COLOR),
    ("ARRAY_BUFFER", gl::ARRAY_BUFFER),
    ("ELEMENT_ARRAY_BUFFER", gl::ELEMENT_ARRAY_BUFFER),
    ("UNIFORM_BUFFER", gl::UNIFORM_BUFFER),
    ("COPY_READ_BUFFER", gl::COPY_READ_BUFFER),
    ("COPY_WRITE_BUFFER", gl::COPY_WRITE_BUFFER),
    ("PIXEL_PACK_BUFFER", gl::PIXEL_PACK_BUFFER),
    ("PIXEL_UNPACK_BUFFER", gl::PIXEL_UNPACK_BUFFER),
    ("TRANSFORM_FEEDBACK_BUFFER", gl::TRANSFORM_FEEDBACK_BUFFER),
    ("STREAM_DRAW", gl::STREAM_DRAW),
    ("STATIC_DRAW", gl::STATIC_DRAW),
    ("DYNAMIC_DRAW", gl::DYNAMIC_DRAW),
    ("BUFFER_SIZE", gl::BUFFER_SIZE),
    ("BUFFER_USAGE", gl::BUFFER_USAGE),
    ("CULL_FACE", gl::CULL_FACE),
    ("BLEND", gl::BLEND),
    ("DITHER", gl::DITHER),
    ("STENCIL_TEST", gl::STENCIL_TEST),
    ("DEPTH_TEST", gl::DEPTH_TEST),
    ("SCISSOR_TEST", gl::SCISSOR_TEST),
    ("POLYGON_OFFSET_FILL", gl::POLYGON_OFFSET_FILL),
    ("SAMPLE_ALPHA_TO_COVERAGE", gl::SAMPLE_ALPHA_TO_COVERAGE),
    ("SAMPLE_COVERAGE", gl::SAMPLE_COVERAGE),
    ("RASTERIZER_DISCARD", gl::RASTERIZER_DISCARD),
    ("FRONT", gl::FRONT),
    ("BACK", gl::BACK),
    ("FRONT_AND_BACK", gl::FRONT_AND_BACK),
    ("CW", gl::CW),
    ("CCW", gl::CCW),
    ("NO_ERROR", gl::NO_ERROR),
    ("INVALID_ENUM", gl::INVALID_ENUM),
    ("INVALID_VALUE", gl::INVALID_VALUE),
    ("INVALID_OPERATION", gl::INVALID_OPERATION),
    ("OUT_OF_MEMORY", gl::OUT_OF_MEMORY),
    (
        "INVALID_FRAMEBUFFER_OPERATION",
        gl::INVALID_FRAMEBUFFER_OPERATION,
    ),
    ("CONTEXT_LOST_WEBGL", gl::CONTEXT_LOST_WEBGL),
    ("NEVER", gl::NEVER),
    ("LESS", gl::LESS),
    ("EQUAL", gl::EQUAL),
    ("LEQUAL", gl::LEQUAL),
    ("GREATER", gl::GREATER),
    ("NOTEQUAL", gl::NOTEQUAL),
    ("GEQUAL", gl::GEQUAL),
    ("ALWAYS", gl::ALWAYS),
    ("KEEP", gl::KEEP),
    ("REPLACE", gl::REPLACE),
    ("INCR", gl::INCR),
    ("DECR", gl::DECR),
    ("INVERT", gl::INVERT),
    ("INCR_WRAP", gl::INCR_WRAP),
    ("DECR_WRAP", gl::DECR_WRAP),
    ("BYTE", gl::BYTE),
    ("UNSIGNED_BYTE", gl::UNSIGNED_BYTE),
    ("SHORT", gl::SHORT),
    ("UNSIGNED_SHORT", gl::UNSIGNED_SHORT),
    ("INT", gl::INT),
    ("UNSIGNED_INT", gl::UNSIGNED_INT),
    ("FLOAT", gl::FLOAT),
    ("HALF_FLOAT", gl::HALF_FLOAT),
    ("UNSIGNED_SHORT_4_4_4_4", gl::UNSIGNED_SHORT_4_4_4_4),
    ("UNSIGNED_SHORT_5_5_5_1", gl::UNSIGNED_SHORT_5_5_5_1),
    ("UNSIGNED_SHORT_5_6_5", gl::UNSIGNED_SHORT_5_6_5),
    ("UNSIGNED_INT_24_8", gl::UNSIGNED_INT_24_8),
    (
        "UNSIGNED_INT_2_10_10_10_REV",
        gl::UNSIGNED_INT_2_10_10_10_REV,
    ),
    (
        "UNSIGNED_INT_10F_11F_11F_REV",
        gl::UNSIGNED_INT_10F_11F_11F_REV,
    ),
    (
        "FLOAT_32_UNSIGNED_INT_24_8_REV",
        gl::FLOAT_32_UNSIGNED_INT_24_8_REV,
    ),
    ("DEPTH_COMPONENT", gl::DEPTH_COMPONENT),
    ("ALPHA", gl::ALPHA),
    ("RGB", gl::RGB),
    ("RGBA", gl::RGBA),
    ("LUMINANCE", gl::LUMINANCE),
    ("LUMINANCE_ALPHA", gl::LUMINANCE_ALPHA),
    ("RED", gl::RED),
    ("RG", gl::RG),
    ("RED_INTEGER", gl::RED_INTEGER),
    ("RG_INTEGER", gl::RG_INTEGER),
    ("RGB_INTEGER", gl::RGB_INTEGER),
    ("RGBA_INTEGER", gl::RGBA_INTEGER),
    ("DEPTH_STENCIL", gl::DEPTH_STENCIL),
    ("R8", gl::R8),
    ("R8_SNORM", gl::R8_SNORM),
    ("RG8", gl::RG8),
    ("RG8_SNORM", gl::RG8_SNORM),
    ("RGB8", gl::RGB8),
    ("RGBA8", gl::RGBA8),
    ("RGBA8_SNORM", gl::RGBA8_SNORM),
    ("SRGB", gl::SRGB),
    ("SRGB8", gl::SRGB8),
    ("SRGB8_ALPHA8", gl::SRGB8_ALPHA8),
    ("R16F", gl::R16F),
    ("RG16F", gl::RG16F),
    ("RGB16F", gl::RGB16F),
    ("RGBA16F", gl::RGBA16F),
    ("R32F", gl::R32F),
    ("RG32F", gl::RG32F),
    ("RGB32F", gl::RGB32F),
    ("RGBA32F", gl::RGBA32F),
    ("R11F_G11F_B10F", gl::R11F_G11F_B10F),
    ("RGB9_E5", gl::RGB9_E5),
    ("RGB10_A2", gl::RGB10_A2),
    ("R8I", gl::R8I),
    ("R8UI", gl::R8UI),
    ("R16I", gl::R16I),
    ("R16UI", gl::R16UI),
    ("R32I", gl::R32I),
    ("R32UI", gl::R32UI),
    ("RG8I", gl::RG8I),
    ("RG8UI", gl::RG8UI),
    ("RG16I", gl::RG16I),
    ("RG16UI", gl::RG16UI),
    ("RG32I", gl::RG32I),
    ("RG32UI", gl::RG32UI),
    ("RGBA8I", gl::RGBA8I),
    ("RGBA8UI", gl::RGBA8UI),
    ("RGBA16I", gl::RGBA16I),
    ("RGBA16UI", gl::RGBA16UI),
    ("RGBA32I", gl::RGBA32I),
    ("RGBA32UI", gl::RGBA32UI),
    ("RGBA4", gl::RGBA4),
    ("RGB5_A1", gl::RGB5_A1),
    ("RGB565", gl::RGB565),
    ("DEPTH_COMPONENT16", gl::DEPTH_COMPONENT16),
    ("DEPTH_COMPONENT24", gl::DEPTH_COMPONENT24),
    ("DEPTH_COMPONENT32F", gl::DEPTH_COMPONENT32F),
    ("DEPTH24_STENCIL8", gl::DEPTH24_STENCIL8),
    ("DEPTH32F_STENCIL8", gl::DEPTH32F_STENCIL8),
    ("STENCIL_INDEX8", gl::STENCIL_INDEX8),
    ("TEXTURE_2D", gl::TEXTURE_2D),
    ("TEXTURE_3D", gl::TEXTURE_3D),
    ("TEXTURE_CUBE_MAP", gl::TEXTURE_CUBE_MAP),
    (
        "TEXTURE_CUBE_MAP_POSITIVE_X",
        gl::TEXTURE_CUBE_MAP_POSITIVE_X,
    ),
    (
        "TEXTURE_CUBE_MAP_NEGATIVE_X",
        gl::TEXTURE_CUBE_MAP_NEGATIVE_X,
    ),
    (
        "TEXTURE_CUBE_MAP_POSITIVE_Y",
        gl::TEXTURE_CUBE_MAP_POSITIVE_Y,
    ),
    (
        "TEXTURE_CUBE_MAP_NEGATIVE_Y",
        gl::TEXTURE_CUBE_MAP_NEGATIVE_Y,
    ),
    (
        "TEXTURE_CUBE_MAP_POSITIVE_Z",
        gl::TEXTURE_CUBE_MAP_POSITIVE_Z,
    ),
    (
        "TEXTURE_CUBE_MAP_NEGATIVE_Z",
        gl::TEXTURE_CUBE_MAP_NEGATIVE_Z,
    ),
    ("TEXTURE_2D_ARRAY", gl::TEXTURE_2D_ARRAY),
    ("NEAREST", gl::NEAREST),
    ("LINEAR", gl::LINEAR),
    ("NEAREST_MIPMAP_NEAREST", gl::NEAREST_MIPMAP_NEAREST),
    ("LINEAR_MIPMAP_NEAREST", gl::LINEAR_MIPMAP_NEAREST),
    ("NEAREST_MIPMAP_LINEAR", gl::NEAREST_MIPMAP_LINEAR),
    ("LINEAR_MIPMAP_LINEAR", gl::LINEAR_MIPMAP_LINEAR),
    ("TEXTURE_MAG_FILTER", gl::TEXTURE_MAG_FILTER),
    ("TEXTURE_MIN_FILTER", gl::TEXTURE_MIN_FILTER),
    ("TEXTURE_WRAP_S", gl::TEXTURE_WRAP_S),
    ("TEXTURE_WRAP_T", gl::TEXTURE_WRAP_T),
    ("TEXTURE_WRAP_R", gl::TEXTURE_WRAP_R),
    ("TEXTURE_BASE_LEVEL", gl::TEXTURE_BASE_LEVEL),
    ("TEXTURE_MAX_LEVEL", gl::TEXTURE_MAX_LEVEL),
    ("TEXTURE_MIN_LOD", gl::TEXTURE_MIN_LOD),
    ("TEXTURE_MAX_LOD", gl::TEXTURE_MAX_LOD),
    ("TEXTURE_COMPARE_MODE", gl::TEXTURE_COMPARE_MODE),
    ("TEXTURE_COMPARE_FUNC", gl::TEXTURE_COMPARE_FUNC),
    ("COMPARE_REF_TO_TEXTURE", gl::COMPARE_REF_TO_TEXTURE),
    ("REPEAT", gl::REPEAT),
    ("CLAMP_TO_EDGE", gl::CLAMP_TO_EDGE),
    ("MIRRORED_REPEAT", gl::MIRRORED_REPEAT),
    ("FRAGMENT_SHADER", gl::FRAGMENT_SHADER),
    ("VERTEX_SHADER", gl::VERTEX_SHADER),
    ("COMPILE_STATUS", gl::COMPILE_STATUS),
    ("LINK_STATUS", gl::LINK_STATUS),
    ("VALIDATE_STATUS", gl::VALIDATE_STATUS),
    ("DELETE_STATUS", gl::DELETE_STATUS),
    ("SHADER_TYPE", gl::SHADER_TYPE),
    ("ATTACHED_SHADERS", gl::ATTACHED_SHADERS),
    ("ACTIVE_UNIFORMS", gl::ACTIVE_UNIFORMS),
    ("ACTIVE_ATTRIBUTES", gl::ACTIVE_ATTRIBUTES),
    ("ACTIVE_UNIFORM_BLOCKS", gl::ACTIVE_UNIFORM_BLOCKS),
    ("UNIFORM_BLOCK_DATA_SIZE", gl::UNIFORM_BLOCK_DATA_SIZE),
    (
        "UNIFORM_BLOCK_ACTIVE_UNIFORMS",
        gl::UNIFORM_BLOCK_ACTIVE_UNIFORMS,
    ),
    ("INVALID_INDEX", gl::INVALID_INDEX),
    ("FRAMEBUFFER", gl::FRAMEBUFFER),
    ("READ_FRAMEBUFFER", gl::READ_FRAMEBUFFER),
    ("DRAW_FRAMEBUFFER", gl::DRAW_FRAMEBUFFER),
    ("RENDERBUFFER", gl::RENDERBUFFER),
    ("DEPTH_ATTACHMENT", gl::DEPTH_ATTACHMENT),
    ("STENCIL_ATTACHMENT", gl::STENCIL_ATTACHMENT),
    ("DEPTH_STENCIL_ATTACHMENT", gl::DEPTH_STENCIL_ATTACHMENT),
    ("FRAMEBUFFER_COMPLETE", gl::FRAMEBUFFER_COMPLETE),
    (
        "FRAMEBUFFER_INCOMPLETE_ATTACHMENT",
        gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT,
    ),
    (
        "FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT",
        gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT,
    ),
    ("NONE", gl::NONE),
    ("COLOR", 0x1800),
    ("DEPTH", 0x1801),
    ("STENCIL", 0x1802),
    ("PACK_ALIGNMENT", gl::PACK_ALIGNMENT),
    ("UNPACK_ALIGNMENT", gl::UNPACK_ALIGNMENT),
    ("UNPACK_FLIP_Y_WEBGL", gl::UNPACK_FLIP_Y_WEBGL),
    (
        "UNPACK_PREMULTIPLY_ALPHA_WEBGL",
        gl::UNPACK_PREMULTIPLY_ALPHA_WEBGL,
    ),
    (
        "UNPACK_COLORSPACE_CONVERSION_WEBGL",
        gl::UNPACK_COLORSPACE_CONVERSION_WEBGL,
    ),
    ("UNPACK_ROW_LENGTH", gl::UNPACK_ROW_LENGTH),
    ("UNPACK_SKIP_PIXELS", gl::UNPACK_SKIP_PIXELS),
    ("UNPACK_SKIP_ROWS", gl::UNPACK_SKIP_ROWS),
    ("BROWSER_DEFAULT_WEBGL", 0x9244),
    ("VENDOR", gl::VENDOR),
    ("RENDERER", gl::RENDERER),
    ("VERSION", gl::VERSION),
    ("SHADING_LANGUAGE_VERSION", gl::SHADING_LANGUAGE_VERSION),
    ("MAX_TEXTURE_SIZE", gl::MAX_TEXTURE_SIZE),
    ("MAX_CUBE_MAP_TEXTURE_SIZE", gl::MAX_CUBE_MAP_TEXTURE_SIZE),
    ("MAX_3D_TEXTURE_SIZE", gl::MAX_3D_TEXTURE_SIZE),
    ("MAX_ARRAY_TEXTURE_LAYERS", gl::MAX_ARRAY_TEXTURE_LAYERS),
    ("MAX_RENDERBUFFER_SIZE", gl::MAX_RENDERBUFFER_SIZE),
    ("MAX_VIEWPORT_DIMS", gl::MAX_VIEWPORT_DIMS),
    ("MAX_VERTEX_ATTRIBS", gl::MAX_VERTEX_ATTRIBS),
    ("MAX_VERTEX_UNIFORM_VECTORS", gl::MAX_VERTEX_UNIFORM_VECTORS),
    (
        "MAX_FRAGMENT_UNIFORM_VECTORS",
        gl::MAX_FRAGMENT_UNIFORM_VECTORS,
    ),
    ("MAX_VARYING_VECTORS", gl::MAX_VARYING_VECTORS),
    (
        "MAX_VERTEX_TEXTURE_IMAGE_UNITS",
        gl::MAX_VERTEX_TEXTURE_IMAGE_UNITS,
    ),
    ("MAX_TEXTURE_IMAGE_UNITS", gl::MAX_TEXTURE_IMAGE_UNITS),
    (
        "MAX_COMBINED_TEXTURE_IMAGE_UNITS",
        gl::MAX_COMBINED_TEXTURE_IMAGE_UNITS,
    ),
    ("MAX_COLOR_ATTACHMENTS", gl::MAX_COLOR_ATTACHMENTS),
    ("MAX_DRAW_BUFFERS", gl::MAX_DRAW_BUFFERS),
    ("MAX_SAMPLES", gl::MAX_SAMPLES),
    (
        "MAX_UNIFORM_BUFFER_BINDINGS",
        gl::MAX_UNIFORM_BUFFER_BINDINGS,
    ),
    ("MAX_UNIFORM_BLOCK_SIZE", gl::MAX_UNIFORM_BLOCK_SIZE),
    (
        "UNIFORM_BUFFER_OFFSET_ALIGNMENT",
        gl::UNIFORM_BUFFER_OFFSET_ALIGNMENT,
    ),
    ("VIEWPORT", gl::VIEWPORT),
    ("SCISSOR_BOX", gl::SCISSOR_BOX),
    ("COLOR_CLEAR_VALUE", gl::COLOR_CLEAR_VALUE),
    ("DEPTH_CLEAR_VALUE", gl::DEPTH_CLEAR_VALUE),
    ("STENCIL_CLEAR_VALUE", gl::STENCIL_CLEAR_VALUE),
    ("COLOR_WRITEMASK", gl::COLOR_WRITEMASK),
    ("DEPTH_WRITEMASK", gl::DEPTH_WRITEMASK),
    ("CURRENT_PROGRAM", gl::CURRENT_PROGRAM),
    ("FRAMEBUFFER_BINDING", gl::FRAMEBUFFER_BINDING),
    ("RENDERBUFFER_BINDING", gl::RENDERBUFFER_BINDING),
    ("ARRAY_BUFFER_BINDING", gl::ARRAY_BUFFER_BINDING),
    (
        "ELEMENT_ARRAY_BUFFER_BINDING",
        gl::ELEMENT_ARRAY_BUFFER_BINDING,
    ),
    ("ACTIVE_TEXTURE", gl::ACTIVE_TEXTURE),
    ("TEXTURE_BINDING_2D", gl::TEXTURE_BINDING_2D),
    ("TEXTURE_BINDING_CUBE_MAP", gl::TEXTURE_BINDING_CUBE_MAP),
    ("VERTEX_ARRAY_BINDING", gl::VERTEX_ARRAY_BINDING),
    ("SAMPLES", gl::SAMPLES),
    ("SAMPLE_BUFFERS", gl::SAMPLE_BUFFERS),
    ("SUBPIXEL_BITS", gl::SUBPIXEL_BITS),
    ("RED_BITS", gl::RED_BITS),
    ("GREEN_BITS", gl::GREEN_BITS),
    ("BLUE_BITS", gl::BLUE_BITS),
    ("ALPHA_BITS", gl::ALPHA_BITS),
    ("DEPTH_BITS", gl::DEPTH_BITS),
    ("STENCIL_BITS", gl::STENCIL_BITS),
    ("ALIASED_LINE_WIDTH_RANGE", gl::ALIASED_LINE_WIDTH_RANGE),
    ("ALIASED_POINT_SIZE_RANGE", gl::ALIASED_POINT_SIZE_RANGE),
    ("LOW_FLOAT", gl::LOW_FLOAT),
    ("MEDIUM_FLOAT", gl::MEDIUM_FLOAT),
    ("HIGH_FLOAT", gl::HIGH_FLOAT),
    ("LOW_INT", gl::LOW_INT),
    ("MEDIUM_INT", gl::MEDIUM_INT),
    ("HIGH_INT", gl::HIGH_INT),
    ("FLOAT_VEC2", 0x8B50),
    ("FLOAT_VEC3", 0x8B51),
    ("FLOAT_VEC4", 0x8B52),
    ("INT_VEC2", 0x8B53),
    ("INT_VEC3", 0x8B54),
    ("INT_VEC4", 0x8B55),
    ("BOOL", 0x8B56),
    ("BOOL_VEC2", 0x8B57),
    ("BOOL_VEC3", 0x8B58),
    ("BOOL_VEC4", 0x8B59),
    ("FLOAT_MAT2", 0x8B5A),
    ("FLOAT_MAT3", 0x8B5B),
    ("FLOAT_MAT4", 0x8B5C),
    ("SAMPLER_2D", 0x8B5E),
    ("SAMPLER_CUBE", 0x8B60),
    ("SAMPLER_3D", 0x8B5F),
    ("SAMPLER_2D_ARRAY", 0x8DC1),
    ("DONT_CARE", 0x1100),
    ("FASTEST", 0x1101),
    ("NICEST", 0x1102),
    ("GENERATE_MIPMAP_HINT", 0x8192),
    ("SYNC_GPU_COMMANDS_COMPLETE", 0x9117),
    ("ALREADY_SIGNALED", 0x911A),
    ("CONDITION_SATISFIED", 0x911C),
    ("WAIT_FAILED", 0x911D),
    ("SIGNALED", 0x9119),
];

fn install_gl_constants(context: &mut Context, target: &JsObject) -> JsResult<()> {
    use boa_engine::string::{JsStr, StaticString};

    // 两个构造器及各自的原型只共享只读键名，属性仍按表中顺序逐个定义。
    static NAMES: [StaticString; GL_CONSTANTS.len()] = {
        let mut names = [StaticString::new(JsStr::latin1(b"")); GL_CONSTANTS.len()];
        let mut i = 0;
        while i < GL_CONSTANTS.len() {
            let name = GL_CONSTANTS[i].0;
            assert!(name.is_ascii());
            names[i] = StaticString::new(JsStr::latin1(name.as_bytes()));
            i += 1;
        }
        names
    };
    for (name, &(_, value)) in NAMES.iter().zip(GL_CONSTANTS) {
        define_const(context, target, JsString::from_static(name), value)?;
    }
    for i in 0..32u32 {
        let name = JsString::from(format!("TEXTURE{i}"));
        define_const(context, target, name, gl::TEXTURE0 + i)?;
    }
    for i in 0..16u32 {
        define_const(
            context,
            target,
            JsString::from(format!("COLOR_ATTACHMENT{i}")),
            gl::COLOR_ATTACHMENT0 + i,
        )?;
    }
    Ok(())
}

fn define_const(
    context: &mut Context,
    target: &JsObject,
    name: JsString,
    value: u32,
) -> JsResult<()> {
    target.define_property_or_throw(
        name,
        PropertyDescriptor::builder()
            .value(value)
            .writable(false)
            .enumerable(true)
            .configurable(false),
        context,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_prewarm_requires_a_foreground_html_canvas_in_the_same_document() {
        let mut dom = Dom::new();
        let canvas = CanvasStore::default();
        let eligible = |dom: &Dom, node, hidden, first| {
            should_prewarm_adapter(dom, &canvas, node, hidden, first)
        };
        let body = dom.body;
        let probe = dom.create_element("canvas");
        assert!(!eligible(&dom, probe, false, true));
        let foreign = dom.create_element_ns("canvas", Namespace::Svg);
        assert!(dom.append(body, foreign));
        assert!(!eligible(&dom, probe, false, true));

        let target = dom.create_element("canvas");
        assert!(dom.append(body, target));
        assert!(eligible(&dom, probe, false, true));
        assert!(!eligible(&dom, probe, true, true));
        assert!(!eligible(&dom, probe, false, false));
        assert!(!eligible(&dom, foreign, false, true));
        assert!(!eligible(&dom, target, true, true));
        assert!(eligible(&dom, target, false, false));

        let other = dom.create_document();
        dom.set_owner(probe, other);
        assert!(!eligible(&dom, probe, false, true));
    }

    #[test]
    fn adapter_prewarm_skips_hidden_and_locked_targets() {
        let mut dom = Dom::new();
        let mut canvas = CanvasStore::default();
        let probe = dom.create_element("canvas");
        let target = dom.create_element("canvas");
        assert!(dom.append(dom.body, target));
        dom.set_attr(target, "hidden", "");
        assert!(!should_prewarm_adapter(&dom, &canvas, probe, false, true));
        assert!(!should_prewarm_adapter(&dom, &canvas, target, false, true));
        dom.remove_attr(target, "hidden");
        assert!(should_prewarm_adapter(&dom, &canvas, probe, false, true));
        let id = canvas.allocate();
        canvas.elements.insert(target, id);
        canvas.modes.insert(id, ContextMode::TwoD);
        assert!(!should_prewarm_adapter(&dom, &canvas, probe, false, true));
        let free = dom.create_element("canvas");
        assert!(dom.append(dom.body, free));
        assert!(should_prewarm_adapter(&dom, &canvas, probe, false, true));
    }
}
