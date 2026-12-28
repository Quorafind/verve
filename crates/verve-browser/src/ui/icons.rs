use gpui::prelude::*;
use gpui::{ImageFrame, RenderImage, SharedString, Svg, img, px, rgb, svg};
use std::sync::Arc;

use crate::shell::brand::{BrandPalette, FRAME_COUNT, FRAME_TIME, Logo, LogoCache, SIDE};

pub use crate::shell::icons::ChromeIcon;

/// 同一图像跨窗口复用。GPUI 仅在动画元素可见、窗口激活时推进帧。
pub(crate) fn logo(kind: Logo, palette: BrandPalette, size: f32) -> gpui::AnyElement {
    static IMAGES: LogoCache<Arc<RenderImage>> = LogoCache::new();
    let data = IMAGES.get(palette, kind, 0, || {
        let count = if kind == Logo::Loading {
            FRAME_COUNT
        } else {
            1
        };
        Arc::new(RenderImage::from_frames((0..count).map(|index| {
            ImageFrame::from_bgra(SIDE, SIDE, kind.bgra(palette, index), FRAME_TIME)
                .expect("valid Verve logo frame")
        })))
    });
    let image = img(data).size(px(size)).flex_shrink_0();
    if kind == Logo::Loading {
        image.id("verve-loader").into_any_element()
    } else {
        image.into_any_element()
    }
}

/// Renders a fixed-size monochrome vector icon tinted by `color`.
///
/// GPUI's `Svg` element reads `style.text.color` from its own computed style rather than
/// inheriting `window.text_style().color`, so both `.size(...)` and `.text_color(...)` are set
/// explicitly on the element.
pub fn render_icon(icon: ChromeIcon, size_px: f32, color: u32) -> Svg {
    svg()
        .data(icon.svg_bytes())
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(rgb(color))
}

/// Renders a vector icon that transitions to `hover_color` when the enclosing `.group(group)`
/// button is hovered.
pub fn render_hover_icon(
    icon: ChromeIcon,
    size_px: f32,
    color: u32,
    group: impl Into<SharedString>,
    hover_color: u32,
) -> Svg {
    render_icon(icon, size_px, color)
        .group_hover(group, move |style| style.text_color(rgb(hover_color)))
}
