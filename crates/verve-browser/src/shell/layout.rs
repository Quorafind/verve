//! 浏览器外框与网页使用同一组逻辑像素尺寸。窗口适配器只需传入可用尺寸。

pub use super::components::{DEFAULT_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH};
/// Height of the slim integrated top window frame bar above the canvas.
pub const TOP_FRAME_HEIGHT: f32 = 36.;

/// 两种桌面宿主共同使用的自绘顶栏尺寸，单位为逻辑像素。
pub struct TitlebarStyle;

/// 盾牌中只显示简短计数，悬停提示和无障碍名称保留当前账号的完整计数。
pub struct ShieldCount {
    pub text: String,
    pub hint: String,
}

impl TitlebarStyle {
    pub const PADDING: f32 = 8.;
    pub const GAP: f32 = 6.;
    pub const SIDEBAR_PADDING: f32 = 10.;
    pub const SIDEBAR_GAP: f32 = 4.;
    pub const BRAND_SIZE: f32 = 22.;
    pub const BUTTON_SIZE: f32 = 26.;
    pub const BUTTON_RADIUS: f32 = 7.;
    pub const ICON_SIZE: f32 = 15.;
    pub const MIN_DRAG_WIDTH: f32 = 24.;
    pub const ADDRESS_WIDTH: f32 = 420.;
    pub const MIN_ADDRESS_WIDTH: f32 = 160.;
    pub const MAX_TITLE_CHARS: usize = 72;
    /// macOS 红绿灯的左上角与整组按钮连同间隔的宽度，在 `TOP_FRAME_HEIGHT` 内垂直居中。
    pub const TRAFFIC_LIGHT_ORIGIN: (f32, f32) = (12., 11.);
    pub const TRAFFIC_LIGHTS: f32 = 76.;
    pub const SHIELD_LABEL: &'static str = "Ad and tracking protection";

    pub fn shield_count(count: u64, room: f32) -> Option<ShieldCount> {
        (count > 0 && room > 290.).then(|| ShieldCount {
            text: if count > 999 {
                "999+".to_owned()
            } else {
                count.to_string()
            },
            hint: format!("{count} requests blocked in this profile"),
        })
    }
}

/// 限制来自网页的标题长度。只遍历要显示的前缀，保留完整的 Unicode 字符。
pub fn truncate_title(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    if out.len() < text.len() {
        out.pop();
        out.push('…');
    }
    out
}
/// Uniform outer frame inset separating the rounded web canvas from window edges and sidebar.
pub const FRAME_PAD: f32 = 8.;

pub const FRAME_RADIUS: f32 = 12.;
pub const CONTENT_RADIUS: f32 = FRAME_RADIUS - 1.;

/// 隐藏侧栏时传入 `None`，全屏网页直接占用窗口。工具面板尺寸由宿主按停靠边提供。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowLayout {
    pub sidebar: Option<f32>,
    pub right_sidebar: Option<f32>,
    /// 自定义顶部组件占用的额外行高，系统标题栏单独计算。
    pub top_extra: f32,
    pub fullscreen: bool,
    pub tools_height: f32,
    pub tools_top: f32,
    pub tools_left: f32,
    pub tools_right: f32,
}

impl WindowLayout {
    /// 内容区左上角，供绘制、分隔条拖动和宿主命中共用。
    pub fn content_origin(self) -> (f32, f32) {
        if self.fullscreen {
            (0., 0.)
        } else {
            (
                self.sidebar.unwrap_or_default() + FRAME_PAD + self.tools_left + 1.,
                TOP_FRAME_HEIGHT + self.top_extra + self.tools_top + 1.,
            )
        }
    }
    pub fn content_size(self, (width, height): (f32, f32)) -> (f32, f32) {
        let (horizontal, vertical) = if self.fullscreen {
            (0., 0.)
        } else {
            (
                self.sidebar.unwrap_or_default()
                    + self.right_sidebar.unwrap_or_default()
                    + 2. * FRAME_PAD
                    + 2.
                    + self.tools_left
                    + self.tools_right,
                TOP_FRAME_HEIGHT
                    + self.top_extra
                    + FRAME_PAD
                    + 2.
                    + self.tools_top
                    + self.tools_height,
            )
        };
        ((width - horizontal).max(0.), (height - vertical).max(0.))
    }

    /// 页面尚未提交布局时，使用可供首次排版的最小尺寸。后续仍按窗口实际尺寸同步。
    pub fn initial_size(self, window: (f32, f32)) -> (f32, f32) {
        let (w, h) = self.content_size(window);
        (w.max(320.), h.max(240.))
    }
}

/// 忽略非有限值和不足半个逻辑像素的抖动，避免每次原始指针事件都通知网页。
pub fn resize_sidebar(width: &mut f32, target: f32) -> bool {
    if !target.is_finite() {
        return false;
    }
    let next = target.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
    if (*width - next).abs() < 0.5 {
        return false;
    }
    *width = next;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shield_count_keeps_full_profile_total_only_when_space_allows() {
        assert!(TitlebarStyle::shield_count(0, 800.).is_none());
        assert!(TitlebarStyle::shield_count(1, 290.).is_none());
        assert_eq!(TitlebarStyle::shield_count(999, 291.).unwrap().text, "999");
        let badge = TitlebarStyle::shield_count(1000, 291.).unwrap();
        assert_eq!(badge.text, "999+");
        assert_eq!(badge.hint, "1000 requests blocked in this profile");
    }

    #[test]
    fn title_is_bounded_without_splitting_utf8() {
        assert_eq!(truncate_title("🔍标签", 3), "🔍标签");
        assert_eq!(truncate_title("🔍标签", 2), "🔍…");
        assert_eq!(truncate_title("🔍标签", 0), "");
        assert_eq!(truncate_title("", 1), "");
    }

    #[test]
    fn window_insets_are_independent_from_startup_minimums() {
        let mut layout = WindowLayout {
            sidebar: Some(DEFAULT_SIDEBAR_WIDTH),
            tools_height: 150.,
            ..Default::default()
        };
        assert_eq!(layout.content_size((1200., 800.)), (938., 604.));
        layout.right_sidebar = Some(222.);
        layout.top_extra = 40.;
        assert_eq!(layout.content_origin(), (253., 77.));
        assert_eq!(layout.content_size((1200., 800.)), (716., 564.));
        layout.right_sidebar = None;
        layout.top_extra = 0.;
        layout.sidebar = None;
        assert_eq!(layout.content_size((1200., 800.)), (1182., 604.));
        assert_eq!(layout.content_size((15., 12.)), (0., 0.));
        assert_eq!(layout.initial_size((15., 12.)), (320., 240.));
        layout.fullscreen = true;
        layout.right_sidebar = Some(300.);
        layout.top_extra = 80.;
        assert_eq!(layout.content_origin(), (0., 0.));
        layout.tools_height = 0.;
        assert_eq!(layout.content_size((300., 150.)), (300., 150.));

        let top_tools = WindowLayout {
            sidebar: Some(DEFAULT_SIDEBAR_WIDTH),
            tools_top: 200.,
            ..Default::default()
        };
        assert_eq!(top_tools.content_origin(), (253., 237.));
        assert_eq!(top_tools.content_size((1200., 800.)), (938., 554.));

        let left_tools = WindowLayout {
            sidebar: Some(DEFAULT_SIDEBAR_WIDTH),
            tools_left: 360.,
            ..Default::default()
        };
        assert_eq!(left_tools.content_origin(), (613., 37.));
        assert_eq!(left_tools.content_size((1200., 800.)), (578., 754.));

        let right_tools = WindowLayout {
            sidebar: Some(DEFAULT_SIDEBAR_WIDTH),
            tools_right: 360.,
            ..Default::default()
        };
        assert_eq!(right_tools.content_origin(), (253., 37.));
        assert_eq!(right_tools.content_size((1200., 800.)), (578., 754.));
    }

    #[test]
    fn sidebar_drag_clamps_and_deduplicates() {
        let mut width = DEFAULT_SIDEBAR_WIDTH;
        assert!(!resize_sidebar(&mut width, f32::NAN));
        assert!(!resize_sidebar(&mut width, DEFAULT_SIDEBAR_WIDTH + 0.49));
        assert!(resize_sidebar(&mut width, 50.));
        assert_eq!(width, MIN_SIDEBAR_WIDTH);
        assert!(!resize_sidebar(&mut width, -1.));
        assert!(resize_sidebar(&mut width, 1000.));
        assert_eq!(width, MAX_SIDEBAR_WIDTH);
    }
}
