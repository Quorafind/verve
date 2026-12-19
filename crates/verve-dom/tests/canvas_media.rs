//! Consolidated Canvas 2D, media, MSE, WebGL, and WebGPU DOM tests.

mod common;

#[cfg(feature = "canvas")]
#[path = "canvas_media/canvas.rs"]
mod canvas;
#[cfg(not(feature = "canvas"))]
#[path = "canvas_media/canvas_off.rs"]
mod canvas_off;
#[path = "canvas_media/media.rs"]
mod media;
#[path = "canvas_media/mse.rs"]
mod mse;
#[cfg(feature = "gpu")]
#[path = "canvas_media/webgl.rs"]
mod webgl;
#[cfg(feature = "gpu")]
#[path = "canvas_media/webgpu.rs"]
mod webgpu;
