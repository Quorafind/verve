//! GPUI 主窗使用系统模糊。渐变和噪点覆盖外框，网页保持自己的不透明底色。

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    App, Background, Bounds, ImageFrame, Pixels, RenderImage, Window, canvas, div,
    linear_color_stop, linear_gradient, point, px, rgb, size,
};

use crate::shell::layout::WindowLayout;
use crate::shell::theme::GlassSurface;

pub(super) fn native(window: &mut Window, cx: &mut App) -> bool {
    if !super::super::little::supports_backdrop(cx) {
        return false;
    }
    // 查询显卡型号可能触发驱动调用，每个窗口只在首次绘制时查询。
    let hardware = window.use_state(cx, |window, _| {
        window
            .gpu_specs()
            .is_some_and(|gpu| !gpu.is_software_emulated)
    });
    *hardware.read(cx) && (!cfg!(windows) || window.is_window_active())
}

pub(in crate::app) fn gradient(surface: GlassSurface, translucent: bool) -> Background {
    let alpha = if translucent { surface.opacity } else { 1. };
    linear_gradient(
        GlassSurface::ANGLE,
        linear_color_stop(rgb(surface.start), 0.).opacity(alpha),
        linear_color_stop(rgb(surface.end), 1.).opacity(alpha),
    )
}

/// 固定面板仅铺外框，悬浮面板传 None 覆盖整个元素。
pub(in crate::app) fn grain(
    surface: GlassSurface,
    layout: Option<WindowLayout>,
) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .opacity(surface.grain_opacity)
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| paint_grain(bounds, layout, window),
            )
            .size_full(),
        )
}

fn paint_grain(bounds: Bounds<Pixels>, layout: Option<WindowLayout>, window: &mut Window) {
    static NOISE: LazyLock<Arc<RenderImage>> = LazyLock::new(|| {
        let frame = ImageFrame::from_bgra(
            GlassSurface::TILE,
            GlassSurface::TILE,
            GlassSurface::grain_pixels(),
            Duration::ZERO,
        )
        .expect("valid glass grain tile");
        Arc::new(RenderImage::from_frames([frame]))
    });
    let extent = bounds.size.map(f32::from);
    let tile = GlassSurface::TILE as usize;
    let side = px(tile as f32);
    let regions = GlassSurface::grain_regions_for(
        (extent.width, extent.height),
        layout.unwrap_or(WindowLayout {
            sidebar: Some(extent.width),
            ..Default::default()
        }),
    );
    for [x, y, width, height] in regions {
        let origin = bounds.origin + point(px(x), px(y));
        let clip = Bounds::new(origin, size(px(width), px(height)));
        for dy in (0..height.ceil() as usize).step_by(tile) {
            for dx in (0..width.ceil() as usize).step_by(tile) {
                let at = origin + point(px(dx as f32), px(dy as f32));
                let image = Bounds::new(at, size(side, side));
                if window
                    .paint_image(clip, image, Default::default(), NOISE.clone(), 0, false)
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}
