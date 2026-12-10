//! Embeddable GPUI webview component for Verve.
//!
//! Draws a [`verve_layout::DisplayList`] + [`verve_layout::ImageTable`] inside any GPUI view tree
//! (fullscreen window or embedded sub-region below a browser toolbar), handles pointer/wheel
//! prediction, IME composition, native `<select>` / picker popups, external file drops, and
//! software rasterisation — with zero dependency on `verve-electron`.

pub mod app_region;
#[cfg(test)]
mod bench;
mod controls;
mod cursor;
mod dom_element;
mod dom_view;
mod drop;
#[cfg(windows)]
mod dwrite_fonts;
mod echo;
mod effects_bake;
mod font_name;
pub mod frame_stats;
mod glyph_raster;
pub mod gpu_warm;
#[cfg(test)]
mod hit_tests;
pub mod hooks;
mod ime;
pub(crate) mod img_diag;
mod input;
pub mod keymap;
mod link;
mod masked;
mod picker;
mod pictures;
pub mod plan;
mod popup;
mod raster;
pub mod screenshot;
#[cfg(test)]
mod support_tests;
mod text_measurer;
mod wheel;

pub use app_region::{AppRegion, drag_area, drag_area_without, regions_of};
pub use dom_view::{DomReadHandle, DomView, OverlayFn, Shown, white};
pub use text_measurer::GpuiMeasurer;

/// Starts warming the GPU driver on a background thread; call as early as the process knows a
/// window will open. `VERVE_GPU_PREWARM=0` turns it off.
pub fn prewarm_gpu() {
    gpu_warm::start();
}

/// Releases the temporary GPU warm-up device once GPUI is running.
pub fn finish_gpu_prewarm() {
    gpu_warm::finish();
}
