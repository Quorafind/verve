//! Verve 网页绘制计划、软件截图及可选的 GPUI 视图。
//!
//! 各宿主都可用 [`plan`] 将 [`verve_layout::DisplayList`] 转成绘制命令，
//! 用 [`screenshot`] 在无窗口环境中生成图像，用 [`popup`] 管理选择框。均不依赖 Electron。
//! 默认的 `gpui` 特性提供 `DomView` 和 `GpuiMeasurer`，负责窗口绘制、文本测量、
//! 指针与滚动预测、输入法、弹层和文件拖放。其他宿主可关闭默认特性。

#[cfg(feature = "gpui")]
pub mod app_region;
#[cfg(all(test, feature = "gpui"))]
mod bench;
#[cfg(feature = "gpui")]
pub mod clipboard;
mod controls;
pub mod cursor;
#[cfg(feature = "gpui")]
mod dom_element;
#[cfg(feature = "gpui")]
mod dom_view;
#[cfg(feature = "gpui")]
mod drop;
#[cfg(all(windows, feature = "gpui"))]
mod dwrite_fonts;
#[cfg(feature = "gpui")]
mod echo;
mod effect_key;
#[cfg(feature = "gpui")]
mod effects_bake;
#[cfg(feature = "gpui")]
mod font_name;
#[cfg(feature = "gpui")]
pub mod frame_stats;
#[cfg(feature = "gpui")]
mod glyph_raster;
#[cfg(feature = "gpui")]
pub mod gpu_warm;
#[cfg(all(test, feature = "gpui"))]
mod hit_tests;
#[cfg(feature = "gpui")]
pub mod hooks;
#[cfg(feature = "gpui")]
mod ime;
#[cfg(feature = "gpui")]
pub(crate) mod img_diag;
#[cfg(feature = "gpui")]
mod input;
#[cfg(feature = "gpui")]
pub mod keymap;
pub mod link;
mod masked;
#[cfg(feature = "gpui")]
mod ot_halt;
#[cfg(feature = "gpui")]
mod picker;
#[cfg(feature = "gpui")]
mod pictures;
pub mod plan;
pub mod popup;
mod raster;
pub mod screenshot;
#[cfg(all(test, feature = "gpui"))]
mod support_tests;
#[cfg(feature = "gpui")]
mod text_measurer;
#[cfg(feature = "gpui")]
mod wheel;
#[cfg(feature = "renderer-process")]
mod window_tile;

#[cfg(feature = "gpui")]
pub use app_region::{AppRegion, drag_area, drag_area_without, project_drag_rect, regions_of};
#[cfg(feature = "gpui")]
pub use dom_view::{DomReadHandle, DomView, OverlayFn, Shown, white};
#[cfg(feature = "gpui")]
pub use text_measurer::GpuiMeasurer;
#[cfg(feature = "renderer-process")]
pub use window_tile::WindowTile;

/// Starts warming the GPU driver on a background thread; call as early as the process knows a
/// window will open. `VERVE_GPU_PREWARM=0` turns it off.
#[cfg(feature = "gpui")]
pub fn prewarm_gpu() {
    gpu_warm::start();
}

/// Releases the temporary GPU warm-up device once GPUI is running.
#[cfg(feature = "gpui")]
pub fn finish_gpu_prewarm() {
    gpu_warm::finish();
}

/// 在窗口所属的 UI 线程管理呈现缓冲。离屏及无原生句柄的测试窗口无需处理。
#[cfg(feature = "gpui")]
fn observe_window_buffers(_window: &gpui::Window) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = HasWindowHandle::window_handle(_window)
            && let RawWindowHandle::Win32(native) = handle.as_raw()
        {
            gpui_renderer_d3d11::observe_window_buffers(native.hwnd.get(), _window);
        }
    }
}
