// 保持工作区图标的线宽和像素网格一致。静态拼接，绘制时无需分配字符串。
macro_rules! line_icon {
    ($body:literal) => {
        concat!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"##,
            $body,
            "</svg>"
        ).as_bytes()
    };
}

/// 浏览器和开发者工具共用的图标。宿主也可将枚举映射到原生资源。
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
    SidebarRight,
    Layout,
    TabBar,
    Lock,
    Shield,
    Globe,
    Sparkles,
    Search,
    Pin,
    Star,
    Palette,
    Split,
    Spaces,
    History,
    Camera,
    Folder,
    Restore,
    More,
    Archive,
    External,
    Check,
    Chevron,
    Eye,
    Profile,
    Terminal,
    View,
    Circle,
    Settings,
    Copy,
    ArrowRight,
    ClosePane,
    FolderOpen,
    Clock,
    Brush,
    ChevronDown,
    ChevronUp,
    Layers,
    Moon,
    Sun,
    WindowMinimize,
    WindowMaximize,
    WindowRestore,
    WindowClose,
    Download,
    DockLeft,
    DockBottom,
    DockTop,
    DockRight,
}

impl ChromeIcon {
    pub fn for_component(component: super::components::Component) -> Self {
        use super::components::Component;
        match component {
            Component::Navigation => Self::Back,
            Component::Address => Self::Search,
            Component::Favorites => Self::Star,
            Component::Pinned => Self::Pin,
            Component::Tabs => Self::Layers,
            Component::TabBar => Self::TabBar,
            Component::Spaces => Self::Spaces,
            Component::Tools => Self::Settings,
        }
    }

    /// Complete list of chrome icons for exhaustive validation in tests.
    pub const ALL: [Self; 56] = [
        Self::Back,
        Self::Forward,
        Self::Reload,
        Self::Stop,
        Self::Home,
        Self::Plus,
        Self::TabClose,
        Self::Sidebar,
        Self::SidebarRight,
        Self::Layout,
        Self::TabBar,
        Self::Lock,
        Self::Shield,
        Self::Globe,
        Self::Sparkles,
        Self::Search,
        Self::Pin,
        Self::Star,
        Self::Palette,
        Self::Split,
        Self::Spaces,
        Self::History,
        Self::Camera,
        Self::Folder,
        Self::Restore,
        Self::More,
        Self::Archive,
        Self::External,
        Self::Check,
        Self::Chevron,
        Self::Eye,
        Self::Profile,
        Self::Terminal,
        Self::View,
        Self::Circle,
        Self::Settings,
        Self::Copy,
        Self::ArrowRight,
        Self::ClosePane,
        Self::FolderOpen,
        Self::Clock,
        Self::Brush,
        Self::ChevronDown,
        Self::ChevronUp,
        Self::Layers,
        Self::Moon,
        Self::Sun,
        Self::WindowMinimize,
        Self::WindowMaximize,
        Self::WindowRestore,
        Self::WindowClose,
        Self::Download,
        Self::DockLeft,
        Self::DockBottom,
        Self::DockTop,
        Self::DockRight,
    ];

    /// 内置单色 SVG，宿主按其主题着色。
    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive icon-to-SVG mapping in one const match"
    )]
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
            Self::SidebarRight => line_icon!(r#"<rect width="18" height="18" x="3" y="3" rx="3"/><path d="M15 3v18"/>"#),
            Self::Layout => line_icon!(r#"<rect x="2" y="3" width="20" height="18" rx="3"/><path d="M2 9h20M8 9v12M16 9v12"/>"#),
            Self::TabBar => line_icon!(r#"<rect x="2" y="4" width="20" height="16" rx="3"/><path d="M2 10h20M10 4v6M17 4v6"/>"#),
            Self::Sidebar => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="3"/><path d="M9 3v18"/></svg>"##
            }
            Self::Shield => line_icon!(r#"<path d="M12 2.5l8 3.3v5.4c0 4.1-3.3 7.9-8 10.3-4.7-2.4-8-6.2-8-10.3V5.8L12 2.5Z"/><path d="M8.5 11.7l2.4 2.5 4.9-5"/>"#),
            Self::Lock => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="10" x="5" y="11" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"##
            }
            Self::Globe => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3 12h18"/><path d="M12 3a14.5 14.5 0 0 0 0 18 14.5 14.5 0 0 0 0-18"/></svg>"##
            }
            Self::Sparkles => {
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l1.9 5.8a2 2 0 0 0 1.3 1.3L21 12l-5.8 1.9a2 2 0 0 0-1.3 1.3L12 21l-1.9-5.8a2 2 0 0 0-1.3-1.3L3 12l5.8-1.9a2 2 0 0 0 1.3-1.3L12 3z"/></svg>"##
            }
            Self::Search => line_icon!(r#"<circle cx="10.5" cy="10.5" r="7.25"/><path d="M16 16l5 5"/>"#),
            Self::Pin => line_icon!(r#"<path d="M15 3l6 6-2 1-4 4v4l-1 1-9-9 1-1h4l4-4zM9.5 14.5L3 21"/>"#),
            Self::Star => line_icon!(r#"<path d="M12 2.5l3 6.2 6.8 1-4.9 4.8 1.2 6.8-6.1-3.2-6.1 3.2 1.2-6.8-4.9-4.8 6.8-1z"/>"#),
            Self::Palette => line_icon!(r#"<path d="M21.5 11a5 5 0 0 1-5 5h-2a1.7 1.7 0 0 0-1.5 2.5A2 2 0 0 1 11.2 21a9.2 9.2 0 1 1 .8-18.4c5.4 0 9.5 3.6 9.5 8.4z"/><path d="M7 12h.3M9 7.8h.3M13.5 6.8h.3M17 10h.3" stroke-width="2.5"/>"#),
            Self::Split => line_icon!(r#"<rect x="2.5" y="4" width="19" height="16" rx="3"/><path d="M12 4v16"/>"#),
            Self::Spaces => line_icon!(r#"<rect x="3" y="3" width="7" height="7" rx="2"/><rect x="14" y="3" width="7" height="7" rx="2"/><rect x="3" y="14" width="7" height="7" rx="2"/><rect x="14" y="14" width="7" height="7" rx="2"/>"#),
            Self::History => line_icon!(r#"<path d="M3 5v5h5M3.4 10a9 9 0 1 1 .6 6M12 7v5l3 2"/>"#),
            Self::Camera => line_icon!(r#"<path d="M5 6.5h3l1.5-3h5l1.5 3h3a2.5 2.5 0 0 1 2.5 2.5v9a2.5 2.5 0 0 1-2.5 2.5H5A2.5 2.5 0 0 1 2.5 18V9A2.5 2.5 0 0 1 5 6.5z"/><circle cx="12" cy="13" r="4"/>"#),
            Self::Folder => line_icon!(r#"<path d="M2.5 6a2 2 0 0 1 2-2h5l2.5 3h7.5a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2h-15a2 2 0 0 1-2-2z"/>"#),
            Self::Restore => line_icon!(r#"<path d="M9 4l-6 6 6 6M3 10h11a6.5 6.5 0 0 1 6.5 6.5V20"/>"#),
            Self::More => line_icon!(r#"<path d="M5 12h.2M12 12h.2M19 12h.2" stroke-width="3.5"/>"#),
            Self::Archive => line_icon!(r#"<rect x="2.5" y="3.5" width="19" height="5" rx="1.5"/><path d="M4.5 8.5v10a2 2 0 0 0 2 2h11a2 2 0 0 0 2-2v-10M10 13h4"/>"#),
            Self::Download => line_icon!(r#"<path d="M12 3.5v11M7.5 10.5L12 15l4.5-4.5M4.5 20h15"/>"#),
            Self::External => line_icon!(r#"<path d="M13.5 3H21v7.5M21 3L10 14M10 4H5a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2h13a2 2 0 0 0 2-2v-5"/>"#),
            Self::Check => line_icon!(r#"<path d="M4 12l5 5L20 6"/>"#),
            Self::Chevron => line_icon!(r#"<path d="M9 5l7 7-7 7"/>"#),
            Self::Eye => line_icon!(r#"<path d="M2 12s3.2-7 10-7 10 7 10 7-3.2 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/>"#),
            Self::Profile => line_icon!(r#"<circle cx="12" cy="7.5" r="4.5"/><path d="M4 21a8 6 0 0 1 16 0"/>"#),
            Self::Terminal => line_icon!(r#"<rect x="2.5" y="4" width="19" height="16" rx="3"/><path d="M6.5 9l3 3-3 3M13 15h4"/>"#),
            Self::View => line_icon!(r#"<rect x="2.5" y="3.5" width="19" height="14" rx="2.5"/><path d="M12 17.5V21M8 21h8"/>"#),
            Self::Circle => line_icon!(r#"<circle cx="12" cy="12" r="9"/>"#),
            Self::Settings => line_icon!(r#"<path d="M4 6h8m5 0h3M4 12h3m5 0h8M4 18h8m5 0h3"/><circle cx="14.5" cy="6" r="2.5"/><circle cx="9.5" cy="12" r="2.5"/><circle cx="14.5" cy="18" r="2.5"/>"#),
            Self::Copy => line_icon!(r#"<rect x="8" y="8" width="13" height="13" rx="2.5"/><path d="M15 5V4.5A1.5 1.5 0 0 0 13.5 3h-9A1.5 1.5 0 0 0 3 4.5v9A1.5 1.5 0 0 0 4.5 15H5"/>"#),
            Self::ArrowRight => line_icon!(r#"<path d="M4 12h16M14 6l6 6-6 6"/>"#),
            Self::ClosePane => line_icon!(r#"<rect x="2.5" y="4" width="19" height="16" rx="3"/><path d="M10 4v16M14 10l4 4m0-4-4 4"/>"#),
            Self::FolderOpen => line_icon!(r#"<path d="M2.5 18V6a2 2 0 0 1 2-2H9l2.5 3H18a2 2 0 0 1 2 2v1.5M2.5 18l2.3-6a2 2 0 0 1 2-1.5h14.7L19 18.7a2 2 0 0 1-2 1.3H4a1.5 1.5 0 0 1-1.5-2z"/>"#),
            Self::Clock => line_icon!(r#"<circle cx="12" cy="12" r="9.25"/><path d="M12 7v5.5l4 2"/>"#),
            Self::Brush => line_icon!(r#"<path d="M9 13l9-9a2.2 2.2 0 0 1 3 3l-9 9M4.5 16.5A3.75 3.75 0 1 1 12 17c-.3 3-3 4-6 4H2.5c1.5-1.2 2-2.5 2-4.5z"/>"#),
            Self::ChevronDown => line_icon!(r#"<path d="M5 9l7 7 7-7"/>"#),
            Self::ChevronUp => line_icon!(r#"<path d="M5 15l7-7 7 7"/>"#),
            Self::Layers => line_icon!(r#"<path d="M12 2.5l10 5-10 5-10-5zM2 12l10 5 10-5M2 16.5l10 5 10-5"/>"#),
            Self::Moon => line_icon!(r#"<path d="M21 14a9.25 9.25 0 0 1-11-11A9.25 9.25 0 1 0 21 14z"/>"#),
            Self::Sun => line_icon!(r#"<circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.4 1.4m11.2 11.2L19 19M5 19l1.4-1.4M17.6 6.4L19 5"/>"#),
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
            Self::DockLeft => line_icon!(
                r#"<rect x="3" y="3" width="18" height="18" rx="3"/><path d="M9.5 3v18M6.25 6.5v11"/>"#
            ),
            Self::DockBottom => line_icon!(
                r#"<rect x="3" y="3" width="18" height="18" rx="3"/><path d="M3 14.5h18M6.5 17.75h11"/>"#
            ),
            Self::DockTop => line_icon!(
                r#"<rect x="3" y="3" width="18" height="18" rx="3"/><path d="M3 9.5h18M6.5 6.25h11"/>"#
            ),
            Self::DockRight => line_icon!(
                r#"<rect x="3" y="3" width="18" height="18" rx="3"/><path d="M14.5 3v18M17.75 6.5v11"/>"#
            ),
        }
    }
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
