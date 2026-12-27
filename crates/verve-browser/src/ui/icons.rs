use gpui::prelude::*;
use gpui::{SharedString, Svg, px, rgb, svg};

pub use crate::shell::icons::ChromeIcon;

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
