//! Scoped integration tests for `verve-gpu` (WebGPU/WebGL state machines, validation,
//! surface lifecycle, enum parsing, and GLSL ES -> WGSL translation).

#[path = "gpu/glsl.rs"]
mod glsl;
#[path = "gpu/parse.rs"]
mod parse;
#[path = "gpu/surface.rs"]
mod surface;
#[path = "gpu/webgl.rs"]
mod webgl;
#[path = "gpu/webgpu.rs"]
mod webgpu;
