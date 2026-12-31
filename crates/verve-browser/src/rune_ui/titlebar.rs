//! 标题栏按停靠区域和窗口宽度接管收起的控件，保留原生按钮与窗口拖动区域。

use rune::{Color, El, el, row};
use verve_browser::page_guest::TabSession;
use verve_browser::shell::brand::Logo;
use verve_browser::shell::components::{Component, Config, Control, Dock, Resolved};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::{TOP_FRAME_HEIGHT, TitlebarStyle as Bar, truncate_title};
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::START_URL;

use super::address::address;
use super::browser::Browser;
use super::customize;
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

fn toggle(t: Theme, dock: Dock) -> El {
    if dock == Dock::Right {
        button(
            t,
            "sidebar-right",
            "Toggle right sidebar",
            Icon::SidebarRight,
            true,
            Browser::toggle_right_sidebar,
        )
        .help("Toggle right sidebar")
    } else {
        button(
            t,
            "sidebar",
            "Toggle left sidebar",
            Icon::Sidebar,
            true,
            Browser::toggle_sidebar,
        )
        .help("Toggle left sidebar")
    }
}

// 按优先级占位，再按视觉顺序排列。隐藏的按钮不参与窄窗取舍。
fn button_slots(config: &Config, mut limit: usize) -> impl FnMut(Control) -> bool + '_ {
    move |control| {
        if limit == 0 || !config.control_visible(control) {
            return false;
        }
        limit -= 1;
        true
    }
}

fn navigation_buttons(config: &Config, limit: usize) -> [bool; 4] {
    let mut take = button_slots(config, limit);
    let reload = take(Control::Reload);
    [
        take(Control::Back),
        take(Control::Forward),
        reload,
        take(Control::Home),
    ]
}

fn tool_buttons(config: &Config, limit: usize, site: bool) -> [bool; 4] {
    let mut take = button_slots(config, limit);
    let shield = take(Control::PrivacyShield);
    let split = take(Control::SplitView);
    [
        site && take(Control::SaveSnapshot),
        site && take(Control::EditBoost),
        split,
        shield,
    ]
}

fn navigation(mut bar: El, s: &Browser, t: Theme, count: usize) -> El {
    let [back, forward, reload, home] = navigation_buttons(s.component_config(), count);
    let session = &s.current().session;
    let loading = session.is_loading();
    if back {
        bar = bar.child(button(
            t,
            "back",
            "Back",
            Icon::Back,
            session.can_back(),
            |b| b.navigate(Navigation::Back),
        ));
    }
    if forward {
        bar = bar.child(button(
            t,
            "forward",
            "Forward",
            Icon::Forward,
            session.can_forward(),
            |b| b.navigate(Navigation::Forward),
        ));
    }
    if reload {
        bar = bar.child(button(
            t,
            "reload",
            if loading { "Stop" } else { "Reload" },
            if loading { Icon::Stop } else { Icon::Reload },
            true,
            |b| b.navigate(Navigation::ReloadOrStop),
        ));
    }
    if home {
        bar = bar.child(button(t, "home", "Home", Icon::Home, true, |b| {
            b.navigate(Navigation::Address(START_URL))
        }));
    }
    bar
}

pub(super) fn sidebar_header(s: &Browser, t: Theme, dock: Dock) -> El {
    let mut header = row()
        .key("sidebar-header")
        .h(TOP_FRAME_HEIGHT)
        .w_full()
        .px(Bar::SIDEBAR_PADDING)
        .gap(Bar::SIDEBAR_GAP)
        .center_y()
        .child(
            super::icons::logo(
                Logo::for_load(s.current().session.is_loading(), s.workspace.reduce_motion),
                t.brand(),
                s.loader.frame,
                Bar::BRAND_SIZE,
            )
            .key("verve-brand"),
        );
    if dock != Dock::Top {
        header = header.window_drag().child(toggle(t, dock));
    }
    navigation(header.child(el().grow(1.)), s, t, 4)
}

const STEP: f32 = Bar::BUTTON_SIZE + Bar::GAP;
const MIN_FIELD: f32 = 96.;

/// 标题栏和停靠面板读取同一帧的尺寸，跨窄窗断点时不会重复挂载地址输入。
struct Controls {
    left: bool,
    right: bool,
    plus: bool,
    tab_bar: bool,
    nav: usize,
    field: bool,
    floating: bool,
    room: f32,
}

impl Controls {
    fn resolve(
        config: &Config,
        frame: &Resolved,
        available: f32,
        hover: bool,
        editing: bool,
    ) -> Self {
        let mounted = |c| super::layout_actions::mounted(config, frame, c, hover);
        let collapsed = |c| config.is_visible(c) && !mounted(c);
        let nav = if collapsed(Component::Navigation) {
            navigation_buttons(config, 4)
                .into_iter()
                .filter(|shown| *shown)
                .count()
        } else {
            0
        };
        let tab_bar = mounted(Component::TabBar);
        // 回退只适用于折叠的栏。用户主动隐藏地址后仍能用 Ctrl+L 临时编辑。
        let mut room = (available - STEP).max(0.);
        let edit = editing && !mounted(Component::Address);
        let field = (collapsed(Component::Address) || edit)
            && room >= Bar::MIN_DRAG_WIDTH + Bar::GAP + MIN_FIELD;
        let reserved = Bar::MIN_DRAG_WIDTH + if field { MIN_FIELD + Bar::GAP } else { 0. };
        let mut reserve = |needed: bool| {
            let take = needed && room >= reserved + STEP;
            if take {
                room -= STEP;
            }
            take
        };
        let needs_toggle = |dock| {
            config.visible(dock).next().is_some()
                && !(config.dock(Component::Navigation) == dock && mounted(Component::Navigation))
        };
        Self {
            left: reserve(needs_toggle(Dock::Left)),
            right: reserve(needs_toggle(Dock::Right)),
            plus: reserve(collapsed(Component::Tabs) && !tab_bar),
            tab_bar,
            nav,
            field,
            floating: edit && !field,
            room,
        }
    }

    fn tools(&mut self, s: &Browser, t: Theme) -> Option<El> {
        let mut budget = self.room - Bar::MIN_DRAG_WIDTH - self.nav as f32 * STEP;
        if self.field {
            budget -= Bar::MIN_ADDRESS_WIDTH + Bar::GAP;
        }
        let (tools, badge) = actions(s, t, budget);
        self.room -= tools.len() as f32 * STEP + badge;
        (!tools.is_empty()).then(|| {
            customize::component(
                row()
                    .center_y()
                    .gap(Bar::GAP)
                    .no_window_drag()
                    .children(tools),
                Component::Tools,
            )
        })
    }
}

fn insets(s: &Browser, width: f32, leading: f32, trailing: f32) -> (f32, f32) {
    let leading = if s.sidebar_hover {
        s.workspace
            .sidebar_width
            .min((width - trailing - STEP).max(0.))
    } else {
        leading
    };
    (leading, (width - leading - trailing).max(0.))
}

// 标题栏太窄时，Ctrl+L 临时显示独立地址框。恢复焦点不会展开已隐藏的面板。
fn temporary_address(s: &Browser, t: Theme) -> El {
    let width = (s.window_size.0 - 16.).clamp(1., Bar::ADDRESS_WIDTH);
    customize::component(
        row()
            .absolute((s.window_size.0 - width) * 0.5, TOP_FRAME_HEIGHT + 4.)
            .w(width)
            .padding(6.)
            .radius(10.)
            .fill(Color::srgb(t.toolbar))
            .shadow(4., 12., Color::BLACK.alpha(0.15))
            .hit()
            .child(address(s, t)),
        Component::Address,
    )
}

pub(super) fn top(
    s: &Browser,
    t: Theme,
    width: f32,
    leading: f32,
    trailing: f32,
    frame: &Resolved,
) -> (El, Option<El>) {
    let (leading, available) = insets(s, width, leading, trailing);
    let mut bar = row()
        .key("browser-top-frame")
        .w(width)
        .h(TOP_FRAME_HEIGHT)
        .pl(leading)
        .pr(trailing)
        .gap(Bar::GAP)
        .center_y()
        .window_drag()
        .on_secondary_press(|b: &mut Browser, p, _| b.open_layout_menu(None, (p.x, p.y)));

    let mut slots = Controls::resolve(
        s.component_config(),
        frame,
        available,
        s.sidebar_hover,
        s.editing,
    );
    if slots.left {
        bar = bar.child(toggle(t, Dock::Left));
    }
    let tools = if frame.tools { slots.tools(s, t) } else { None };

    let (count, field_width) = collapsed_layout(slots.room, slots.nav, slots.field);
    if count > 0 {
        bar = bar.child(customize::component(
            navigation(row().gap(Bar::GAP).center_y().no_window_drag(), s, t, count),
            Component::Navigation,
        ));
    }
    if slots.field {
        bar = bar.child(customize::component(
            row()
                .w(field_width)
                .min_w(0.)
                .shrink()
                .no_window_drag()
                .child(row().key("top-address").w_full().child(address(s, t))),
            Component::Address,
        ));
    }

    let title = truncate_title(tab_title(&s.current().session), Bar::MAX_TITLE_CHARS);
    let key = format!("page-title:{title}");
    let caption = if slots.field || slots.tab_bar || s.model().split_active() {
        el().key(key).w_full().h_full().label(title)
    } else {
        label(title, 12., 400., t.muted).key(key).min_w(0.).shrink()
    };
    bar = bar.child(
        row()
            .key("window-drag-space")
            .h_full()
            .min_w(Bar::MIN_DRAG_WIDTH.min(slots.room))
            .grow(1.)
            .shrink()
            .center_y()
            .child(caption),
    );
    if slots.plus {
        bar = bar.child(customize::context(
            button(t, "new-tab", "New tab", Icon::Plus, true, Browser::new_tab),
            Component::Tabs,
        ));
    }
    if slots.right {
        bar = bar.child(toggle(t, Dock::Right));
    }
    (
        bar.children(tools).child(customize::handle(t)),
        slots.floating.then(|| temporary_address(s, t)),
    )
}

pub(super) fn side_tools(s: &Browser, t: Theme, width: f32) -> El {
    let (tools, _) = actions(s, t, width);
    row()
        .w_full()
        .h(TOP_FRAME_HEIGHT)
        .center()
        .gap(Bar::GAP)
        .children(tools)
}

// 为 11px 的 “999+” 和图标间距预留固定宽度，计数跳位时地址栏不会抖动。
const BADGE_WIDTH: f32 = 34.;

fn actions(s: &Browser, t: Theme, room: f32) -> (Vec<El>, f32) {
    use verve_browser::shell::commands::{Action, Mode, Section};
    let mut tools = Vec::with_capacity(5);
    let mut slots = (room / STEP) as usize;
    // 只在本次运行有下载时出现，用户正需要它，优先占位。
    if slots > 0
        && let Some(downloads) = s.downloads_button(t)
    {
        tools.push(downloads);
        slots -= 1;
    }
    let [save, boost, split, shield] = tool_buttons(
        s.component_config(),
        slots,
        s.current().session.internal_page().is_none(),
    );
    if save {
        tools.push(button(
            t,
            "save-snapshot",
            "Save a snapshot of this view",
            Icon::Camera,
            true,
            |b| b.command(Action::Save),
        ));
    }
    if boost {
        tools.push(button(
            t,
            "edit-boost",
            "Customize this site",
            Icon::Brush,
            true,
            |b| b.command(Action::Boosts),
        ));
    }
    if split {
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
    if shield {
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

/// 先让出实际占用的系统按钮、工具和调栏入口宽度，再按空间省略前进、主页或后退。
fn collapsed_layout(available: f32, nav: usize, field: bool) -> (usize, f32) {
    let usable = available - Bar::MIN_DRAG_WIDTH - if field { Bar::GAP } else { 0. };
    let min = if field { Bar::MIN_ADDRESS_WIDTH } else { 0. };
    let count = nav.min(((usable - min) / STEP) as usize);
    let remaining = if field {
        (usable - count as f32 * STEP).clamp(0., Bar::ADDRESS_WIDTH)
    } else {
        0.
    };
    (count, remaining)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_sidebar_keeps_one_address_and_hidden_components_stay_hidden() {
        let mut config = Config {
            left_open: false,
            ..Config::default()
        };
        let layout = config.resolve((850., 640.));
        let collapsed = Controls::resolve(&config, &layout, 600., false, false);
        assert!(collapsed.left && collapsed.nav == 4 && collapsed.field && collapsed.plus);
        let hover = Controls::resolve(&config, &layout, 600., true, false);
        assert!(!(hover.left || hover.nav > 0 || hover.field || hover.plus));

        for c in Component::ALL {
            config.set_visible(c, false);
        }
        let layout = config.resolve((480., 360.));
        let hidden = Controls::resolve(&config, &layout, 440., false, false);
        assert!(!(hidden.left || hidden.right || hidden.nav > 0 || hidden.field || hidden.plus));
        let editing = Controls::resolve(&config, &layout, 440., false, true);
        assert!(editing.field && !editing.floating);
        let narrow = Controls::resolve(&config, &layout, 80., false, true);
        assert!(!narrow.field && narrow.floating);
    }

    #[test]
    fn hidden_controls_release_space_even_in_collapsed_headers() {
        let mut config = Config {
            left_open: false,
            ..Config::default()
        };
        config.set_control_visible(Control::Home, false);
        config.set_control_visible(Control::Reload, false);
        let layout = config.resolve((850., 640.));
        let slots = Controls::resolve(&config, &layout, 520., false, false);
        assert_eq!(slots.nav, 2);
        assert_eq!(navigation_buttons(&config, 1), [true, false, false, false]);
        assert_eq!(navigation_buttons(&config, 4), [true, true, false, false]);
        let (_, field) = collapsed_layout(slots.room, slots.nav, true);
        assert_eq!(field - collapsed_layout(slots.room, 4, true).1, 2. * STEP);
    }

    #[test]
    fn tool_visibility_respects_page_type_and_available_space() {
        let mut config = Config::default();
        config.set_control_visible(Control::SaveSnapshot, false);
        config.set_control_visible(Control::PrivacyShield, false);
        assert_eq!(tool_buttons(&config, 4, true), [false, true, true, false]);
        assert_eq!(tool_buttons(&config, 4, false), [false, false, true, false]);
        assert_eq!(tool_buttons(&config, 1, true), [false, false, true, false]);
        config.set_control_visible(Control::SplitView, false);
        assert_eq!(tool_buttons(&config, 1, true), [false, true, false, false]);
    }

    #[test]
    fn window_width_changes_relocate_a_temporary_address_without_mutating_the_config() {
        let mut config = Config::default();
        config.place(Component::Address, Dock::Right, None);
        let wide = config.resolve((1200., 600.));
        let narrow = config.resolve((480., 600.));
        let resolve = |layout| Controls::resolve(&config, layout, 80., false, true);
        assert!(!resolve(&wide).floating);
        assert!(resolve(&narrow).floating);
        assert!(config.right_open && config.is_visible(Component::Address));
    }

    #[test]
    fn controls_and_drag_space_fit_the_minimum_window() {
        let available = 480. - 138. - 2. * Bar::PADDING;
        // 收起后的标题栏还要放下左栏开关、新建标签和布局入口。
        let (nav, address) = collapsed_layout(available - 3. * STEP, 4, true);
        assert!(nav < 4);
        assert!(address >= Bar::MIN_ADDRESS_WIDTH);
        let used = (nav as f32 + 3.) * STEP + Bar::GAP + address;
        assert!(available - used >= Bar::MIN_DRAG_WIDTH);
        assert_eq!(collapsed_layout(1000., 4, true), (4, Bar::ADDRESS_WIDTH));
    }

    #[test]
    fn profile_badge_reserves_only_its_extra_width() {
        let available = 724. - 7. * STEP;
        let (_, plain) = collapsed_layout(available, 4, true);
        let (nav, address) = collapsed_layout(available - BADGE_WIDTH, 4, true);
        assert_eq!(nav, 4);
        assert_eq!(plain - address, BADGE_WIDTH);
        assert!(address >= Bar::MIN_ADDRESS_WIDTH);
        let used = 4. * STEP + Bar::GAP + address + BADGE_WIDTH;
        assert!(available - used >= Bar::MIN_DRAG_WIDTH);
    }

    #[test]
    fn navigation_and_address_can_collapse_independently() {
        assert_eq!(collapsed_layout(240., 0, false), (0, 0.));
        assert_eq!(collapsed_layout(240., 4, false), (4, 0.));
        assert_eq!(collapsed_layout(240., 0, true), (0, 210.));
        assert_eq!(collapsed_layout(10., 4, true), (0, 0.));
    }
}
