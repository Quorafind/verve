//! 用 Rune 控件键驱动真实窗口，既核对当前画面，也检查退出后实际保存的工作区。

use super::{Window, WorkspaceFile, capture_session};
use tempfile::TempDir;
use verve_browser::shell::components::{Component, Config, Control, Dock, TOP_ROW_HEIGHT};
use verve_browser::shell::layout::{DEFAULT_SIDEBAR_WIDTH, FRAME_PAD, TOP_FRAME_HEIGHT};
use verve_browser::url_bar::START_URL;

const DESKTOP: (u32, u32) = (1200, 800);

fn workspace_with(config: Config) -> TempDir {
    let root = tempfile::tempdir().expect("isolated layout workspace");
    let (store, mut state) = WorkspaceFile::open(root.path(), async_channel::bounded(1).0)
        .expect("create test workspace");
    state.workspace.set_component_config(config);
    store.save(state.workspace, state.tabs);
    drop(store);
    root
}

fn saved(root: &TempDir) -> Config {
    WorkspaceFile::read(root.path())
        .expect("workspace after shutdown")
        .workspace
        .component_config()
}

fn check_docks(w: &Window) {
    let [_, _, left, _] = w.rect("workspace-sidebar");
    let [right, _, width, _] = w.rect("workspace-sidebar-right");
    let [x, y, page_width, page_height] = w.rect("viewport");
    let [_, bar_y, _, bar_height] = w.rect("top-components");
    let inset = FRAME_PAD + 1.;
    assert_eq!(left, DEFAULT_SIDEBAR_WIDTH);
    assert_eq!(width, DEFAULT_SIDEBAR_WIDTH);
    assert_eq!(right + width, DESKTOP.0 as f32);
    assert_eq!((bar_y, bar_height), (TOP_FRAME_HEIGHT, TOP_ROW_HEIGHT));
    assert_eq!((x, y), (left + inset, bar_y + bar_height + 1.));
    assert_eq!(x + page_width + inset, right);
    assert_eq!(y + page_height + inset, DESKTOP.1 as f32);
    assert!(w.rect("address")[0] < left);
    assert!(w.rect("space-bar")[0] >= right);
    assert!(w.rect("tab-1")[0] >= right);
    assert!(w.rect("space-bar")[1] < w.rect("tab-1")[1]);
    assert!(w.rect("tabBar-tab-1")[1] < y);
    assert!(w.element("layout-editor").is_none());
}

#[test]
fn component_drags_sort_the_right_sidebar_and_survive_a_narrow_restart() {
    let root = tempfile::tempdir().expect("isolated layout workspace");
    // page-ready 只保证网页已完成重排。脚本在 0.79s 提交，留出 0.71s 让外框动画到达最终像素。
    let first = capture_session(
        Some(START_URL),
        Some("rune-layout-dock.json"),
        DESKTOP,
        Some(root.path()),
    );
    check_docks(&first);
    let layout = saved(&root);
    assert_eq!(layout.right, [Component::Spaces, Component::Tabs]);
    assert!(layout.is_visible(Component::TabBar));

    // 右栏因可用宽度不足而临时收起，退出时不能把窄屏状态写成用户选择。
    let narrow = capture_session(None, None, (480, 360), Some(root.path()));
    assert!(narrow.element("workspace-sidebar-right").is_none());
    assert!(narrow.element("layout-handle").is_some());
    let [x, y, width, height] = narrow.rect("viewport");
    assert!(width > 0. && height > 0. && x + width <= 480. && y + height <= 360.);
    assert_eq!(saved(&root), layout);
    check_docks(&capture_session(None, None, DESKTOP, Some(root.path())));
}

#[test]
fn dragging_back_to_the_left_hiding_and_resizing_commit_independently() {
    let mut config = Config::default();
    config.place(Component::Spaces, Dock::Right, None);
    config.place(Component::Tabs, Dock::Right, None);
    let root = workspace_with(config);
    let w = capture_session(
        Some(START_URL),
        Some("rune-layout-return.json"),
        DESKTOP,
        Some(root.path()),
    );
    let layout = saved(&root);
    assert_eq!(layout.right, [Component::Spaces]);
    assert_eq!(layout.left.last(), Some(&Component::Tabs));
    assert!(!layout.is_visible(Component::Address));
    assert!(w.element("address").is_none());
    assert!(w.rect("tab-1")[0] < w.rect("viewport")[0]);
    assert_eq!(layout.left_width, DEFAULT_SIDEBAR_WIDTH);
    assert!((layout.right_width - DEFAULT_SIDEBAR_WIDTH - 48.).abs() < 1.);
    assert_eq!(w.rect("workspace-sidebar-right")[2], layout.right_width);
}

#[test]
fn component_menu_restores_the_address_and_escape_discards_only_the_draft() {
    let mut config = Config::default();
    config.place(Component::Spaces, Dock::Right, None);
    config.set_visible(Component::TabBar, true);
    let root = workspace_with(config.clone());
    let w = capture_session(
        Some(START_URL),
        Some("rune-layout-menu.json"),
        DESKTOP,
        Some(root.path()),
    );
    assert!(w.element("layout-menu").is_none());
    assert!(w.element("layout-editor").is_none());
    assert!(w.rect("address")[0] < w.rect("viewport")[0]);
    assert!(w.rect("space-bar")[0] >= w.rect("workspace-sidebar-right")[0]);
    assert!(w.element("tabBar-tab-1").is_some());
    assert_eq!(saved(&root), config);
}

#[test]
fn top_tabs_select_and_close_real_pages_and_leave_the_viewport_clickable() {
    let mut config = Config::default();
    config.place(Component::Spaces, Dock::Right, None);
    config.set_visible(Component::TabBar, true);
    config.right_width = 310.;
    let root = workspace_with(config);
    // 脚本点击页面控件的中心。位置和大小必须同时考虑新增的顶栏与非对称侧栏。
    let html = r#"<!doctype html><title>Target</title>
        <button style="position:absolute;left:50%;top:50%;margin:-12px;width:24px;height:24px"
                onclick="document.title='Hit'">+</button>"#;
    let encoded: String = url::form_urlencoded::byte_serialize(html.as_bytes()).collect();
    let url = format!("data:text/html,{}", encoded.replace('+', "%20"));
    let w = capture_session(
        Some(url.as_str()),
        Some("rune-layout-tabs.json"),
        DESKTOP,
        Some(root.path()),
    );
    assert!(w.element("page-title:Hit").is_some());
    assert!(w.element("tabBar-tab-2").is_none());
    assert!(w.element("tab-2").is_none());
    assert!(w.element("tabBar-tab-1").is_some());
    assert_eq!(w.rect("viewport"), w.rect("viewport-1"));
}

#[test]
fn the_layout_handle_recovers_an_empty_window_and_swaps_the_whole_sidebar() {
    let mut config = Config::default();
    for component in Component::ALL {
        config.set_visible(component, false);
    }
    let root = workspace_with(config);
    let empty = capture_session(Some(START_URL), None, DESKTOP, Some(root.path()));
    for component in Component::ALL {
        let key = format!("component-{}", component.id());
        assert!(empty.element(&key).is_none(), "visible hidden panel: {key}");
    }
    for key in [
        "address",
        "tab-1",
        "workspace-sidebar",
        "workspace-sidebar-right",
    ] {
        assert!(
            empty.element(key).is_none(),
            "visible hidden control: {key}"
        );
    }
    assert!(empty.element("layout-handle").is_some());
    let w = capture_session(
        None,
        Some("rune-layout-recover.json"),
        DESKTOP,
        Some(root.path()),
    );
    assert!(w.element("workspace-sidebar").is_none());
    assert!(w.rect("tab-1")[0] >= w.rect("workspace-sidebar-right")[0]);
    assert!(w.rect("address")[1] >= TOP_FRAME_HEIGHT);
    assert!(w.rect("address")[1] + w.rect("address")[3] <= w.rect("viewport")[1]);
    assert_eq!(w.rect("viewport")[0], FRAME_PAD + 1.);
    let layout = saved(&root);
    assert!(layout.left.is_empty());
    assert_eq!(layout.dock(Component::Address), Dock::Top);
    assert_eq!(layout.dock(Component::Tabs), Dock::Right);
}

#[test]
fn outside_layout_editing_a_top_tab_still_drags_into_a_real_split() {
    let mut config = Config::default();
    config.set_visible(Component::TabBar, true);
    config.place(Component::Tabs, Dock::Right, None);
    let root = workspace_with(config.clone());
    let w = capture_session(
        Some(START_URL),
        Some("rune-layout-split.json"),
        DESKTOP,
        Some(root.path()),
    );
    let [a, y, width, height] = w.rect("viewport-1");
    let [b, y2, width2, height2] = w.rect("viewport-2");
    let [divider, _, gap, _] = w.rect("divider-0");
    assert_eq!((y, height), (y2, height2));
    assert!(y > TOP_FRAME_HEIGHT + TOP_ROW_HEIGHT);
    assert!(((a + width).min(b + width2) - divider).abs() <= 1.);
    assert!((a.max(b) - divider - gap).abs() <= 1.);
    assert_eq!(w.rect("viewport"), w.rect("viewport-1"));
    assert!(w.element("layout-editor").is_none());
    assert_eq!(saved(&root), config);
}

#[test]
fn right_clicking_native_buttons_changes_only_their_own_visibility() {
    let root = tempfile::tempdir().expect("isolated button preferences");
    let open = |start, script| capture_session(start, script, DESKTOP, Some(root.path()));
    let changed = open(Some("--demo"), Some("rune-layout-hide-controls.json"));
    // 直接右击 Home、分屏和创建按钮，不应导航、弹出命令栏或打开创建菜单。
    assert!(changed.element("page-title:Verve Garden").is_some());
    let mut expected = Config::default();
    for control in [Control::Home, Control::SplitView, Control::Create] {
        expected.set_control_visible(control, false);
    }
    assert_eq!(saved(&root), expected);
    let restarted = open(None, None);
    assert_eq!(saved(&root), expected);
    let restored = open(None, Some("rune-layout-restore-controls.json"));
    assert_eq!(saved(&root), Config::default());
    assert_eq!(restored.rect("viewport"), restarted.rect("viewport"));
    for (w, visible) in [(&changed, false), (&restarted, false), (&restored, true)] {
        for key in ["home", "split-view", "sidebar-create"] {
            assert_eq!(w.element(key).is_some(), visible, "{key}");
        }
        // 草稿里额外隐藏的 Reload 已取消，其他同组按钮也应保留。
        for key in [
            "back",
            "forward",
            "reload",
            "save-snapshot",
            "edit-boost",
            "privacy-shield",
            "sidebar-library",
        ] {
            assert!(w.element(key).is_some(), "missing sibling {key}");
        }
        for key in [
            "layout-editor",
            "layout-menu",
            "command-palette",
            "dismiss-sidebar-menu",
            "tab-2",
        ] {
            assert!(w.element(key).is_none(), "unexpected action opened {key}");
        }
    }
}

#[test]
fn dragging_sidebar_headings_swaps_full_order_and_width_and_can_be_cancelled() {
    use Component::{Address, Favorites, Navigation, Pinned, Spaces, TabBar, Tabs};
    let mut original = Config {
        left: vec![Navigation, Address, Pinned, Favorites],
        right: vec![Spaces, Tabs],
        left_width: 220.,
        right_width: 308.,
        ..Config::default()
    };
    original.set_visible(TabBar, true);
    let root = workspace_with(original.clone());
    let open = |start, script| capture_session(start, script, DESKTOP, Some(root.path()));
    // 首次把整栏拖到对侧卡片上并提交。第二次回拖到留白区后按 Esc，不应覆盖首次提交。
    let swapped = open(Some(START_URL), Some("rune-layout-swap-drag.json"));
    let expected = Config {
        left: original.right.clone(),
        right: original.left.clone(),
        left_width: original.right_width,
        right_width: original.left_width,
        ..original.clone()
    };
    assert_eq!(saved(&root), expected);
    let restarted = open(None, None);
    for w in [&swapped, &restarted] {
        let [right, _, right_width, _] = w.rect("workspace-sidebar-right");
        assert_eq!(right_width, expected.right_width);
        assert_eq!(w.rect("workspace-sidebar")[2], expected.left_width);
        assert!(w.rect("address")[0] >= right);
        assert!(w.rect("pinned")[0] >= right);
        assert!(w.rect("tab-1")[0] < expected.left_width);
        assert!(w.rect("space-bar")[1] < w.rect("tab-1")[1]);
        assert_eq!(w.rect("viewport")[0], expected.left_width + FRAME_PAD + 1.);
        assert!(w.element("tabBar-tab-1").is_some());
        assert!(w.element("layout-editor").is_none());
    }
    // 重复同一回拖并提交，两次方向都必须实际生效。
    let returned = open(None, Some("rune-layout-swap-back.json"));
    assert_eq!(saved(&root), original);
    assert_eq!(returned.rect("workspace-sidebar")[2], original.left_width);
    assert_eq!(
        returned.rect("workspace-sidebar-right")[2],
        original.right_width
    );
    assert!(returned.rect("tab-1")[0] >= returned.rect("workspace-sidebar-right")[0]);
    assert!(returned.rect("address")[0] < original.left_width);
}
