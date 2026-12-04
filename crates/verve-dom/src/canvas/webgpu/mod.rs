//! WebGPU WebIDL classes, global usage namespaces, `navigator.gpu`, and `GPUCanvasContext`.

mod device;
mod extract;
mod passes;
mod resources;

use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};
use verve::native::{self, illegal_constructor};

use crate::bind::{Accessor, Kind, Method, WebIdlClass, native_instance, webidl_class};
use crate::canvas::context2d::CanvasOwner;
use crate::canvas::store::{CanvasId, ContextMode, canvas_object};
use crate::dom::NodeId;
use crate::state::shared;

struct GpuClass {
    name: &'static str,
    parent: Option<&'static str>,
    methods: &'static [Method],
    accessors: &'static [Accessor],
}

const fn gpu_class(
    name: &'static str,
    methods: &'static [Method],
    accessors: &'static [Accessor],
) -> GpuClass {
    GpuClass {
        name,
        parent: None,
        methods,
        accessors,
    }
}

const CLASSES: &[GpuClass] = &[
    gpu_class("GPU", device::GPU_METHODS, device::GPU_ACCESSORS),
    gpu_class(
        "GPUAdapter",
        device::ADAPTER_METHODS,
        device::ADAPTER_ACCESSORS,
    ),
    gpu_class("GPUAdapterInfo", &[], &[]),
    gpu_class("GPUSupportedLimits", &[], &[]),
    gpu_class("GPUDeviceLostInfo", &[], &[]),
    GpuClass {
        name: "GPUDevice",
        parent: Some("EventTarget"),
        methods: device::DEVICE_METHODS,
        accessors: device::DEVICE_ACCESSORS,
    },
    gpu_class("GPUQueue", device::QUEUE_METHODS, &[]),
    gpu_class(
        "GPUBuffer",
        resources::BUFFER_METHODS,
        resources::BUFFER_ACCESSORS,
    ),
    gpu_class(
        "GPUTexture",
        resources::TEXTURE_METHODS,
        resources::TEXTURE_ACCESSORS,
    ),
    gpu_class("GPUTextureView", &[], &[]),
    gpu_class("GPUSampler", &[], &[]),
    gpu_class("GPUBindGroupLayout", &[], &[]),
    gpu_class("GPUBindGroup", &[], &[]),
    gpu_class("GPUPipelineLayout", &[], &[]),
    gpu_class("GPUShaderModule", resources::SHADER_MODULE_METHODS, &[]),
    gpu_class("GPUCompilationInfo", &[], &[]),
    gpu_class("GPUCompilationMessage", &[], &[]),
    gpu_class("GPURenderPipeline", resources::RENDER_PIPELINE_METHODS, &[]),
    gpu_class(
        "GPUComputePipeline",
        resources::COMPUTE_PIPELINE_METHODS,
        &[],
    ),
    gpu_class("GPUCommandEncoder", passes::COMMAND_ENCODER_METHODS, &[]),
    gpu_class("GPURenderPassEncoder", passes::RENDER_PASS_METHODS, &[]),
    gpu_class("GPUComputePassEncoder", passes::COMPUTE_PASS_METHODS, &[]),
    gpu_class("GPUCommandBuffer", &[], &[]),
    gpu_class(
        "GPUQuerySet",
        resources::QUERY_SET_METHODS,
        resources::QUERY_SET_ACCESSORS,
    ),
    gpu_class(
        "GPUCanvasContext",
        resources::CANVAS_CONTEXT_METHODS,
        resources::CANVAS_CONTEXT_ACCESSORS,
    ),
    gpu_class("GPUError", &[], &[]),
    GpuClass {
        name: "GPUValidationError",
        parent: Some("GPUError"),
        methods: &[],
        accessors: &[],
    },
    GpuClass {
        name: "GPUOutOfMemoryError",
        parent: Some("GPUError"),
        methods: &[],
        accessors: &[],
    },
    GpuClass {
        name: "GPUInternalError",
        parent: Some("GPUError"),
        methods: &[],
        accessors: &[],
    },
];

const BUFFER_USAGE: &[(&str, u32)] = &[
    ("MAP_READ", 0x0001),
    ("MAP_WRITE", 0x0002),
    ("COPY_SRC", 0x0004),
    ("COPY_DST", 0x0008),
    ("INDEX", 0x0010),
    ("VERTEX", 0x0020),
    ("UNIFORM", 0x0040),
    ("STORAGE", 0x0080),
    ("INDIRECT", 0x0100),
    ("QUERY_RESOLVE", 0x0200),
];

const TEXTURE_USAGE: &[(&str, u32)] = &[
    ("COPY_SRC", 0x01),
    ("COPY_DST", 0x02),
    ("TEXTURE_BINDING", 0x04),
    ("STORAGE_BINDING", 0x08),
    ("RENDER_ATTACHMENT", 0x10),
];

const SHADER_STAGE: &[(&str, u32)] = &[("VERTEX", 0x1), ("FRAGMENT", 0x2), ("COMPUTE", 0x4)];

const MAP_MODE: &[(&str, u32)] = &[("READ", 0x0001), ("WRITE", 0x0002)];

const COLOR_WRITE: &[(&str, u32)] = &[
    ("RED", 0x1),
    ("GREEN", 0x2),
    ("BLUE", 0x4),
    ("ALPHA", 0x8),
    ("ALL", 0xF),
];

/// Registers all WebGPU WebIDL classes and global flag namespaces (`GPUBufferUsage`, etc.).
pub fn install(context: &mut Context) -> JsResult<()> {
    for entry in CLASSES {
        webidl_class(
            context,
            WebIdlClass {
                name: entry.name,
                length: 0,
                construct: illegal_constructor,
                parent: entry.parent,
                methods: entry.methods,
                accessors: entry.accessors,
                statics: &[],
                global: true,
            },
        )?;
    }
    install_namespace(context, "GPUBufferUsage", BUFFER_USAGE)?;
    install_namespace(context, "GPUTextureUsage", TEXTURE_USAGE)?;
    install_namespace(context, "GPUShaderStage", SHADER_STAGE)?;
    install_namespace(context, "GPUMapMode", MAP_MODE)?;
    install_namespace(context, "GPUColorWrite", COLOR_WRITE)?;
    if let Ok(nav) = context
        .global_object()
        .get(js_string!("navigator"), context)
        && let Some(navigator) = nav.as_object()
    {
        install_navigator_gpu(context, &navigator)?;
    }
    Ok(())
}

/// Mounts `navigator.gpu` onto `navigator`.
pub fn install_navigator_gpu(context: &mut Context, navigator: &JsObject) -> JsResult<()> {
    let gpu = native_instance(context, "GPU", Kind::Gpu, 1);
    navigator.define_property_or_throw(
        js_string!("gpu"),
        PropertyDescriptor::builder()
            .value(gpu)
            .writable(false)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

fn install_namespace(context: &mut Context, name: &str, entries: &[(&str, u32)]) -> JsResult<()> {
    let ns = native::object(context);
    for &(key, val) in entries {
        ns.define_property_or_throw(
            JsString::from(key),
            PropertyDescriptor::builder()
                .value(val)
                .writable(false)
                .enumerable(true)
                .configurable(false),
            context,
        )?;
    }
    context.register_global_property(
        JsString::from(name),
        ns,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    Ok(())
}

/// Returns (or creates) the `GPUCanvasContext` for `<canvas>` `node`, or `null` if the element is
/// locked to a different context mode.
pub fn context_for_element(
    node: NodeId,
    (width, height): (u32, u32),
    context: &mut Context,
) -> JsValue {
    let id = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if let Some(&existing) = state.canvas.elements.get(&node) {
            if state.canvas.modes.get(&existing).copied() != Some(ContextMode::WebGpu) {
                return JsValue::null();
            }
            existing
        } else {
            let id = state.canvas.allocate();
            state.canvas.owners.insert(id, CanvasOwner::Element(node));
            state.canvas.modes.insert(id, ContextMode::WebGpu);
            state.canvas.elements.insert(node, id);
            state
                .canvas
                .gpu
                .register_webgpu(id, CanvasOwner::Element(node), width, height);
            id
        }
    };
    canvas_object(context, id, (Kind::GpuCanvasContext, "GPUCanvasContext")).into()
}

/// Returns (or creates) the `GPUCanvasContext` for an `OffscreenCanvas`, or `null` if locked to
/// another mode.
pub fn context_for_offscreen(id: CanvasId, context: &mut Context) -> JsValue {
    let allowed = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        match state.canvas.modes.get(&id).copied() {
            Some(ContextMode::WebGpu) => true,
            Some(_) => false,
            None => {
                let (w, h) = state.canvas.canvas_size(id).unwrap_or((300, 150));
                state.canvas.canvases.remove(&id);
                state.canvas.modes.insert(id, ContextMode::WebGpu);
                state
                    .canvas
                    .gpu
                    .register_webgpu(id, CanvasOwner::Offscreen, w, h);
                true
            }
        }
    };
    if !allowed {
        return JsValue::null();
    }
    canvas_object(context, id, (Kind::GpuCanvasContext, "GPUCanvasContext")).into()
}
