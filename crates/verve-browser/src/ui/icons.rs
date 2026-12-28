use gpui::prelude::*;
use gpui::{FontWeight, ImageFrame, RenderImage, SharedString, Svg, div, img, px, rgb, svg};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::shell::brand::{BrandPalette, FRAME_COUNT, FRAME_TIME, Logo, LogoCache, SIDE};
use crate::shell::sidebar::{QUICK_LINKS, QuickLink, SiteBadge, site_badge};

pub use crate::shell::icons::ChromeIcon;

pub fn quick_link(index: usize, size: f32) -> gpui::AnyElement {
    static IMAGES: [OnceLock<Arc<RenderImage>>; QUICK_LINKS.len()] =
        [const { OnceLock::new() }; QUICK_LINKS.len()];
    let Some(image) = IMAGES.get(index) else {
        return render_icon(ChromeIcon::Globe, size, 0x727682).into_any_element();
    };
    let data = image.get_or_init(|| {
        let frame = ImageFrame::from_bgra(
            QuickLink::SIDE,
            QuickLink::SIDE,
            QUICK_LINKS[index].bgra(),
            Duration::ZERO,
        )
        .expect("valid quick link icon");
        Arc::new(RenderImage::from_frames([frame]))
    });
    img(data.clone())
        .size(px(size))
        .flex_shrink_0()
        .into_any_element()
}

/// 浏览器和嵌入宿主共用本地站点徽标，不为绘制标签再发出网络请求。
pub fn site_symbol(url: &str, title: &str, dark: bool, size: f32) -> gpui::AnyElement {
    let (letter, background) = match site_badge(url, title, dark) {
        SiteBadge::Artwork(index) => return quick_link(index, size),
        SiteBadge::Letter(letter, color) => (letter, color),
    };
    div()
        .size(px(size))
        .flex_shrink_0()
        .rounded(px(size * 0.3))
        .bg(rgb(background))
        .text_color(rgb(0xffffff))
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(size * 0.65))
        .line_height(px(size))
        .flex()
        .justify_center()
        .items_center()
        .child(letter)
        .into_any_element()
}

/// 同一图像跨窗口复用。GPUI 仅在动画元素可见、窗口激活时推进帧。
pub fn logo(kind: Logo, palette: BrandPalette, size: f32) -> gpui::AnyElement {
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
