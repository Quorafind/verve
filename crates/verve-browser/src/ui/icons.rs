use gpui::prelude::*;
use gpui::{SharedString, Svg, px, rgb, svg};

/// Vector icons rendered natively by GPUI's SVG pipeline for browser chrome and DevTools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeIcon {
    Back,
    Forward,
    Reload,
    Stop,
    Home,
    Plus,
    TabClose,
    Sidebar,
    Lock,
    Globe,
    Sparkles,
    WindowMinimize,
    WindowMaximize,
    WindowRestore,
    WindowClose,
}

impl ChromeIcon {
    /// Complete list of chrome icons for exhaustive validation in tests.
    pub const ALL: [Self; 15] = [
        Self::Back,
        Self::Forward,
        Self::Reload,
        Self::Stop,
        Self::Home,
        Self::Plus,
        Self::TabClose,
        Self::Sidebar,
        Self::Lock,
        Self::Globe,
        Self::Sparkles,
        Self::WindowMinimize,
        Self::WindowMaximize,
        Self::WindowRestore,
        Self::WindowClose,
    ];

    /// Inline SVG source bytes rasterized into a 2× supersampled alpha mask by GPUI.
    pub const fn svg_bytes(self) -> &'static [u8] {
        match self {
            Self::Back => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path d="M19 12H5"/><path d="M12 19l-7-7 7-7"/></svg>"##
            }
            Self::Forward => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12 5l7 7-7 7"/></svg>"##
            }
            Self::Reload => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36L21 8"/><path d="M21 3v5h-5"/></svg>"##
            }
            Self::Stop => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6L6 18"/><path d="M6 6l12 12"/></svg>"##
            }
            Self::Home => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path d="M15 21v-8a1 1 0 0 0-1-1h-4a1 1 0 0 0-1 1v8"/><path d="M3 10a2 2 0 0 1 .709-1.528l7-5.999a2 2 0 0 1 2.582 0l7 5.999A2 2 0 0 1 21 10v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>"##
            }
            Self::Plus => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12 5v14"/></svg>"##
            }
            Self::TabClose => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round"><path d="M4.25 4.25l7.5 7.5"/><path d="M11.75 4.25l-7.5 7.5"/></svg>"##
            }
            Self::Sidebar => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="3"/><path d="M9 3v18"/></svg>"##
            }
            Self::Lock => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="10" x="5" y="11" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"##
            }
            Self::Globe => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3 12h18"/><path d="M12 3a14.5 14.5 0 0 0 0 18 14.5 14.5 0 0 0 0-18"/></svg>"##
            }
            Self::Sparkles => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l1.9 5.8a2 2 0 0 0 1.3 1.3L21 12l-5.8 1.9a2 2 0 0 0-1.3 1.3L12 21l-1.9-5.8a2 2 0 0 0-1.3-1.3L3 12l5.8-1.9a2 2 0 0 0 1.3-1.3L12 3z"/></svg>"##
            }
            Self::WindowMinimize => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="1.35" stroke-linecap="round"><path d="M3 8h10"/></svg>"##
            }
            Self::WindowMaximize => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="1.3" stroke-linejoin="round"><rect x="3" y="3" width="10" height="10" rx="1.5"/></svg>"##
            }
            Self::WindowRestore => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round"><rect x="2.75" y="5.25" width="8" height="8" rx="1.25"/><path d="M5.5 5.25V3.75A1.25 1.25 0 0 1 6.75 2.5h5.5a1.25 1.25 0 0 1 1.25 1.25v5.5a1.25 1.25 0 0 1-1.25 1.25H10.75"/></svg>"##
            }
            Self::WindowClose => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="1.35" stroke-linecap="round"><path d="M3.5 3.5l9 9"/><path d="M12.5 3.5l-9 9"/></svg>"##
            }
        }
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_chrome_icons_are_valid_unique_svg_documents() {
        let mut seen = HashSet::new();
        for icon in ChromeIcon::ALL {
            let bytes = icon.svg_bytes();
            assert!(!bytes.is_empty(), "{icon:?} svg bytes must not be empty");
            let text = std::str::from_utf8(bytes).expect("chrome icon svg must be valid UTF-8");
            assert!(
                text.starts_with("<svg "),
                "{icon:?} must start with <svg tag"
            );
            assert!(
                text.contains(r#"xmlns="http://www.w3.org/2000/svg""#),
                "{icon:?} must declare the SVG namespace"
            );
            assert!(
                text.contains(r#"viewBox=""#),
                "{icon:?} must declare a viewBox"
            );
            assert!(
                text.contains(r##"stroke="#000""##),
                "{icon:?} must use opaque #000 stroke for alpha-mask rasterization"
            );
            assert!(text.ends_with("</svg>"), "{icon:?} must end with </svg>");
            assert!(
                seen.insert(text),
                "{icon:?} shares identical SVG markup with another icon"
            );
        }
    }
}
