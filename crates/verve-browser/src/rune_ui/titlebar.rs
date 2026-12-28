//! 在两种侧栏状态间移动同一组控件。窗口按钮、命中区和双击行为交由 Rune 处理。

use rune::{Color, El, col, el, row};
use verve_browser::page_guest::TabSession;
use verve_browser::shell::brand::Logo;
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::{TOP_FRAME_HEIGHT, TitlebarStyle as Bar, truncate_title};
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::START_URL;

use super::address::address;
use super::browser::Browser;
use super::view::{button, label};

pub(super) fn tab_title(session: &TabSession) -> &str {
    if session.url() == START_URL {
        "New Tab"
    } else if session.title().is_empty() {
        "Loading…"
    } else {
        session.title()
    }
}

fn toggle(t: Theme) -> El {
    button(
        t,
        "sidebar",
        "Toggle sidebar",
        Icon::Sidebar,
        true,
        Browser::toggle_sidebar,
    )
}

fn navigation(mut bar: El, s: &Browser, t: Theme, compact: bool) -> El {
    let session = &s.current().session;
    let loading = session.is_loading();
    bar = bar.child(button(
        t,
        "back",
        "Back",
        Icon::Back,
        session.can_back(),
        |b| b.navigate(Navigation::Back),
    ));
    if !compact {
        bar = bar.child(button(
            t,
            "forward",
            "Forward",
            Icon::Forward,
            session.can_forward(),
            |b| b.navigate(Navigation::Forward),
        ));
    }
    bar = bar.child(button(
        t,
        "reload",
        if loading { "Stop" } else { "Reload" },
        if loading { Icon::Stop } else { Icon::Reload },
        true,
        |b| b.navigate(Navigation::ReloadOrStop),
    ));
    if !compact {
        bar = bar.child(button(t, "home", "Home", Icon::Home, true, |b| {
            b.navigate(Navigation::Address(START_URL))
        }));
    }
    bar
}

pub(super) fn sidebar_header(s: &Browser, t: Theme, leading: f32) -> El {
    let header = row()
        .key("sidebar-header")
        .h(TOP_FRAME_HEIGHT)
        .w_full()
        .px(Bar::SIDEBAR_PADDING)
        .gap(Bar::SIDEBAR_GAP)
        .center_y()
        .window_drag()
        .child(
            super::icons::logo(
                Logo::for_load(s.current().session.is_loading(), s.workspace.reduce_motion),
                t.brand(),
                s.loader.frame,
                Bar::BRAND_SIZE,
            )
            .key("verve-brand"),
        )
        .child(toggle(t))
        .child(el().grow(1.));
    let header = navigation(header, s, t, false);
    if leading == 0. {
        return header;
    }
    // macOS 交通灯和左置窗口按钮独占首行，侧栏仍保留完整的导航操作。
    col()
        .w_full()
        .child(el().w_full().h(TOP_FRAME_HEIGHT).window_drag())
        .child(header)
}

pub(super) fn top(s: &Browser, t: Theme, width: f32, leading: f32, trailing: f32) -> El {
    let open = s.workspace.sidebar_open || s.sidebar_hover;
    let leading = if s.sidebar_hover {
        s.workspace.sidebar_width
    } else if open {
        0.
    } else {
        leading
    };
    let mut bar = row()
        .key("browser-top-frame")
        .w(width)
        .h(TOP_FRAME_HEIGHT)
        .pl(leading)
        .pr(trailing)
        .gap(Bar::GAP)
        .center_y()
        .window_drag();
    let title = truncate_title(tab_title(&s.current().session), Bar::MAX_TITLE_CHARS);
    let drag = row()
        .key("window-drag-space")
        .h_full()
        .min_w(Bar::MIN_DRAG_WIDTH)
        .grow(1.)
        .shrink()
        .center_y();
    let available = width - leading - trailing;
    let (tools, badge_width) = actions(s, t, available, open);
    if open {
        bar = bar.child(
            drag.child(
                label(&title, 12., 400., t.muted)
                    .key(format!("page-title:{title}"))
                    .min_w(0.)
                    .shrink(),
            ),
        );
    } else {
        // collapsed_layout 已计入新标签按钮，其他工具按其实际宽度扣除。
        let (compact, address_width) =
            collapsed_layout(available, tools.len().saturating_sub(1), badge_width);
        bar = navigation(bar.child(toggle(t)), s, t, compact)
            .child(
                row()
                    .key("top-address")
                    .w(address_width)
                    .min_w(0.)
                    .shrink()
                    .child(address(s, t).no_window_drag()),
            )
            .child(
                drag.child(
                    el().key(format!("page-title:{title}"))
                        .w_full()
                        .h_full()
                        .label(title),
                ),
            );
    }
    bar.children(tools)
}

// 为 11px 的 “999+” 和图标间距预留固定宽度，计数跳位时地址栏不会抖动。
const BADGE_WIDTH: f32 = 34.;

fn actions(s: &Browser, t: Theme, available: f32, open: bool) -> (Vec<El>, f32) {
    use verve_browser::shell::commands::{Action, Mode, Section};
    let mut tools = Vec::with_capacity(5);
    if !open {
        tools.push(button(
            t,
            "new-tab",
            "New tab",
            Icon::Plus,
            true,
            Browser::new_tab,
        ));
    }
    // 按实际可用空间保留拖动区域和可编辑的地址。窄窗口仍可从命令栏执行所有操作。
    let room = if open { available } else { available - 380. };
    if room > 340. && s.current().session.internal_page().is_none() {
        tools.push(button(
            t,
            "save-snapshot",
            "Save a snapshot of this view",
            Icon::Camera,
            true,
            |b| b.command(Action::Save),
        ));
        tools.push(button(
            t,
            "edit-boost",
            "Customize this site",
            Icon::Brush,
            true,
            |b| b.command(Action::Boosts),
        ));
    }
    if room > 242. {
        let split = button(t, "split-view", "Split view", Icon::Split, true, |b| {
            b.command(Action::Mode(Mode::Split))
        });
        tools.push(if s.model().split_active() {
            split.fill(Color::srgb(t.tab_active))
        } else {
            split
        });
    }
    let mut badge_width = 0.;
    if room > 64. {
        let mut shield = button(
            t,
            "privacy-shield",
            Bar::SHIELD_LABEL,
            Icon::Shield,
            true,
            |b| b.command(Action::Settings(Section::Protection)),
        );
        let count = s.cookies.protection().counts().total();
        if let Some(badge) = Bar::shield_count(count, room) {
            badge_width = BADGE_WIDTH;
            shield = shield
                .w(Bar::BUTTON_SIZE + badge_width)
                .gap(4.)
                .label(badge.hint.clone())
                .help(badge.hint)
                .child(label(badge.text, 11., 500., t.text));
        } else {
            shield = shield.help(Bar::SHIELD_LABEL);
        }
        tools.push(shield);
    }
    (tools, badge_width)
}

/// 地址栏和拖动区让出系统按钮的实际宽度，极窄时省略前进和主页。
fn collapsed_layout(available: f32, extra_buttons: usize, badge_width: f32) -> (bool, f32) {
    let step = Bar::BUTTON_SIZE + Bar::GAP;
    let available = available - extra_buttons as f32 * step - badge_width;
    let reserved = Bar::MIN_DRAG_WIDTH + Bar::GAP;
    // 常规显示侧栏开关、四个导航按钮和新标签按钮。
    let compact = available < reserved + 6. * step + Bar::MIN_ADDRESS_WIDTH;
    let buttons = if compact { 4. } else { 6. };
    let remaining = available - reserved - buttons * step;
    (compact, remaining.clamp(0., Bar::ADDRESS_WIDTH))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_drag_space_fit_the_minimum_window() {
        let available = 480. - 138. - 2. * Bar::PADDING;
        let (compact, address) = collapsed_layout(available, 0, 0.);
        assert!(compact);
        assert!(address >= Bar::MIN_ADDRESS_WIDTH);
        let used = 4. * (Bar::BUTTON_SIZE + Bar::GAP) + Bar::GAP + address;
        assert!(available - used >= Bar::MIN_DRAG_WIDTH);
        assert_eq!(collapsed_layout(1000., 0, 0.), (false, Bar::ADDRESS_WIDTH));
    }

    #[test]
    fn profile_badge_reserves_only_its_extra_width() {
        let available = 724.;
        let (_, plain) = collapsed_layout(available, 4, 0.);
        let (compact, address) = collapsed_layout(available, 4, BADGE_WIDTH);
        assert!(!compact);
        assert_eq!(plain - address, BADGE_WIDTH);
        assert!(address >= Bar::MIN_ADDRESS_WIDTH);
        let used = 10. * (Bar::BUTTON_SIZE + Bar::GAP) + Bar::GAP + address + BADGE_WIDTH;
        assert!(available - used >= Bar::MIN_DRAG_WIDTH);
    }
}
