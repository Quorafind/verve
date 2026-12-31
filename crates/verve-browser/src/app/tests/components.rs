//! 走真实 GPUI 命中和拖放。布局草稿、标签身份和网页视口必须各自独立。
use gpui::{Modifiers, size};

use super::*;
use crate::shell::components::{Component, Dock, Edit};
use crate::ui::components::LayoutHost;

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    let target = cx.debug_bounds(selector).expect(selector).center();
    cx.simulate_click(target, Modifiers::default());
    cx.run_until_parked();
}

fn secondary(selector: &'static str, cx: &mut VisualTestContext) {
    let target = cx.debug_bounds(selector).expect(selector).center();
    cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
}

fn drag(selector: &'static str, destination: &'static str, cx: &mut VisualTestContext) {
    let target = cx.debug_bounds(destination).expect(destination).center();
    workspaces::drag_over(selector, target, cx);
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn address_native_paste_uses_event_text_and_requires_focus(cx: &mut TestAppContext) {
    use crate::ui::{address_bar::Address, line_input};
    use gpui::{ClipboardItem, InputHandler};

    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_keystrokes("secondary-l");
    let focus = view.read_with(cx, |b, _| b.address_focus.clone());
    let mut input = line_input::handler(&view, Address, &focus);
    cx.update(|w, cx| {
        input.paste(ClipboardItem::new_string("🌱\n.test".into()), w, cx);
        assert_eq!(input.selected_text_range(false, w, cx).unwrap().range, 7..7);
        input.replace_and_mark_text_in_range(Some(0..2), "di", None, w, cx);
        assert_eq!(input.marked_text_range(w, cx), Some(0..2));
        input.replace_text_in_range(None, "地", w, cx);
    });
    cx.update(|w, cx| {
        assert_eq!(view.read(cx).url_editor.text(), "地.test");
        view.update(cx, |b, cx| b.focus_active_page(w, cx));
        // 在失焦重绘恢复当前 URL 前投递迟到的粘贴，确保仅靠焦点就能拒绝它。
        assert!(!focus.is_focused(w));
        assert!(view.read(cx).url_editor.is_editing());
        input.paste(ClipboardItem::new_string("ignored".into()), w, cx);
        assert_eq!(view.read(cx).url_editor.text(), "地.test");
    });
    cx.run_until_parked();
    view.read_with(cx, |b, _| assert_eq!(b.url_editor.text(), "about:blank"));
}

#[gpui::test]
fn address_menu_paste_and_shortcut_preserve_caret_without_navigating(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(size(px(1250.), px(820.)));
    cx.run_until_parked();
    let copy = |cx: &mut VisualTestContext, text: &str| {
        cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.into())));
    };
    copy(cx, "例子.test/\r\n");
    secondary("component-address", cx);
    click("address-paste", cx);
    view.update_in(cx, |b, w, _| {
        assert!(b.address_focus.is_focused(w));
        assert_eq!(b.url_editor.text(), "例子.test/");
    });
    cx.simulate_keystrokes("home");
    copy(cx, "https://");
    secondary("component-address", cx);
    click("address-paste", cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.url_editor.text(), "https://例子.test/")
    });
    copy(cx, "new.test");
    cx.simulate_keystrokes("secondary-a secondary-v");
    view.read_with(cx, |b, _| {
        assert_eq!(b.url_editor.text(), "new.test");
        assert_eq!(b.tabs[b.active].session.borrow().url(), "about:blank");
    });
}

#[gpui::test]
fn held_menu_keys_stop_after_one_layout_action(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_keystrokes("secondary-shift-u");
    let press = |cx: &mut VisualTestContext, key: &'static str| {
        let keystroke = gpui::Keystroke::parse(key).expect("key");
        for is_held in [false, true] {
            cx.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held,
                prefer_character_input: false,
            });
        }
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
    };
    press(cx, "space");
    view.read_with(cx, |b, _| {
        let editor = &b.component_editor;
        let draft = editor.draft.as_ref().expect("editing");
        assert!(!draft.is_visible(editor.selected().expect("selected")));
    });
    for key in ["escape", "enter"] {
        view.update_in(cx, |b, w, cx| {
            b.layout_menu(Some(Component::Address), (16., 16.), w, cx);
        });
        cx.run_until_parked();
        press(cx, key);
        view.read_with(cx, |b, _| {
            assert!(b.component_editor.menu.is_none());
            let draft = b.component_editor.draft.as_ref().expect("draft retained");
            assert_eq!(draft.is_visible(Component::Address), key == "escape");
            assert!(b.saved_component_config().is_visible(Component::Address));
        });
    }
    press(cx, "escape");
    view.read_with(cx, |b, _| assert!(!b.component_overlay_open()));
}

#[gpui::test]
fn navigation_choices_follow_the_panel_and_collapsed_title(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_resize(size(px(1360.), px(860.)));
    cx.run_until_parked();
    secondary("nav-home", cx);
    click("layout-control-home", cx);
    secondary("nav-reload", cx);
    click("layout-control-reload", cx);
    for dock in [Dock::Left, Dock::Top, Dock::Right] {
        view.update_in(cx, |b, w, cx| {
            b.edit_layout(Edit::Place(Component::Navigation, dock, None), w, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("nav-back").is_some());
        assert!(cx.debug_bounds("nav-forward").is_some());
        assert!(cx.debug_bounds("nav-home").is_none());
        assert!(cx.debug_bounds("nav-reload").is_none());
    }
    view.update_in(cx, |b, w, cx| {
        b.edit_layout(Edit::Toggle(Dock::Right), w, cx)
    });
    cx.run_until_parked();
    let width = cx.debug_bounds("component-navigation").unwrap().size.width;
    assert!(cx.debug_bounds("nav-forward").is_some());
    assert!(cx.debug_bounds("nav-reload").is_none());
    secondary("nav-forward", cx);
    click("layout-control-forward", cx);
    assert!(cx.debug_bounds("component-navigation").unwrap().size.width < width);
    assert!(cx.debug_bounds("nav-back").is_some());
    assert!(cx.debug_bounds("nav-forward").is_none());
    secondary("nav-back", cx);
    click("layout-control-home", cx);
    assert!(cx.debug_bounds("nav-home").is_some());
    cx.simulate_resize(size(px(640.), px(600.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("nav-reload").is_none());
    assert!(cx.debug_bounds("nav-forward").is_none());
}

#[gpui::test]
fn component_context_menu_and_drag_are_reversible(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    cx.simulate_resize(size(px(1360.), px(860.)));
    cx.run_until_parked();
    let original = view.read_with(cx, |b, _| b.component_config());
    assert!(cx.debug_bounds("component-tabBar").is_none());
    secondary("component-address", cx);
    assert!(cx.debug_bounds("layout-menu").is_some());
    click("layout-customize", cx);
    drag("layout-card-address", "layout-drop-right", cx);
    view.read_with(cx, |b, _| {
        let draft = b.component_editor.draft.as_ref().expect("草稿");
        assert_eq!(draft.dock(Component::Address), Dock::Right);
        assert_eq!(b.component_config(), original);
        assert!(b.interaction_blocked());
    });
    // 编辑器不能泄漏浏览器快捷键，关掉卡片菜单后仍留在编辑态。
    cx.simulate_keystrokes("secondary-w");
    secondary("layout-card-address", cx);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("layout-done").is_some());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(!b.interaction_blocked());
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.component_config(), original);
    });
    cx.simulate_keystrokes("secondary-shift-u");
    cx.run_until_parked();
    drag("layout-card-address", "layout-drop-right", cx);
    click("layout-done", cx);
    let address = cx.debug_bounds("component-address").expect("右栏地址");
    let page = cx.debug_bounds("pane-1").expect("网页");
    assert!(address.left() > page.right());
    click("layout-handle", cx);
    drag("layout-card-address", "layout-card-favorites", cx);
    click("layout-done", cx);
    view.read_with(cx, |b, _| {
        let layout = b.component_config();
        assert_eq!(layout.dock(Component::Address), Dock::Left);
        assert!(layout.right.is_empty());
    });
}

#[gpui::test]
fn horizontal_tabs_select_close_and_split_the_same_sessions(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(
        vec![START_URL.into(), "about:blank".into(), START_URL.into()],
        cx,
    );
    cx.simulate_resize(size(px(1480.), px(860.)));
    let initial = view.update_in(cx, |b, window, cx| {
        let size = b.expected_viewport(window);
        b.edit_layout(Edit::Show(Component::TabBar), window, cx);
        size
    });
    cx.run_until_parked();
    let first = cx.debug_bounds("pane-1").expect("网页");
    assert_eq!(f32::from(first.size.height), initial.1 - 40.);
    click("tabBar-tab-2", cx);
    view.read_with(cx, |b, _| assert_eq!(b.tabs[b.active].id, 2));
    secondary("tabBar-tab-1", cx);
    view.read_with(cx, |b, _| {
        assert!(b.palette_open());
        assert!(b.component_editor.menu.is_none());
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    click("tabBar-close-3", cx);
    let second = cx.debug_bounds("pane-2").expect("网页");
    let target = second.center() + point(px(40.), px(0.));
    workspaces::drag_over("tabBar-tab-1", target, cx);
    assert!(cx.debug_bounds("pane-drop-2").is_some());
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.split_active());
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.tabs[b.active].id, 1);
        assert!(b.tabs.iter().all(|tab| tab.hidden_since.is_none()));
    });
}

#[gpui::test]
fn right_grip_and_narrow_window_keep_the_content_rect_in_sync(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_resize(size(px(1340.), px(810.)));
    let initial = view.update_in(cx, |b, w, cx| {
        b.edit_layout(Edit::Place(Component::Tabs, Dock::Right, None), w, cx);
        b.edit_layout(Edit::Place(Component::Address, Dock::Top, None), w, cx);
        b.expected_viewport(w)
    });
    cx.run_until_parked();
    let grip = cx
        .debug_bounds("right-sidebar-resize-handle")
        .expect("右分隔条");
    let start = grip.center();
    let end = start - point(px(48.), px(0.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let page = cx.debug_bounds("pane-1").expect("网页");
    let config = view.update_in(cx, |b, w, _| {
        assert!(!b.dragging_resize());
        let (width, height) = b.expected_viewport(w);
        assert!(width < initial.0 - 40.);
        assert!((f32::from(page.size.width) - width).abs() <= 1.);
        assert!((f32::from(page.size.height) - height).abs() <= 1.);
        let (x, y) = b.window_layout(w).content_origin();
        assert_eq!(page.origin, point(px(x), px(y)));
        b.component_config()
    });
    cx.simulate_resize(size(px(480.), px(480.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("right-sidebar-resize-handle").is_none());
    assert!(cx.debug_bounds("layout-handle").is_some());
    cx.simulate_resize(size(px(1340.), px(810.)));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |b, _| b.component_config()), config);
    assert_eq!(cx.debug_bounds("pane-1"), Some(page));
}

#[gpui::test]
fn hidden_chrome_remains_recoverable_and_only_commits_are_saved(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().expect("workspace");
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    view.update_in(cx, |b, w, cx| {
        b.workspace_file = Some(
            WorkspaceFile::open(root.path(), b.wake_tx.clone())
                .expect("工作区")
                .0,
        );
        b.edit_layout(Edit::Start, w, cx);
        for component in Component::ALL {
            b.edit_layout(Edit::Hide(component), w, cx);
        }
        b.edit_layout(Edit::Done, w, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("component-address").is_none());
    click("layout-handle", cx);
    click("layout-reset", cx);
    view.update_in(cx, |b, _, _| {
        b.persist_workspace();
        drop(b.workspace_file.take());
    });
    let saved = WorkspaceFile::read(root.path()).expect("恢复工作区");
    let layout = saved.workspace.component_config();
    assert!(
        Component::ALL
            .into_iter()
            .all(|item| !layout.is_visible(item))
    );
    click("layout-done", cx);
    assert!(cx.debug_bounds("component-address").is_some());
}

#[gpui::test]
fn layout_menu_preserves_draft_and_hidden_address_can_be_used_temporarily(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_resize(size(px(1250.), px(820.)));
    cx.run_until_parked();
    click("component-address", cx);
    cx.simulate_keystrokes("d r a f t");
    let before = view.read_with(cx, |b, _| b.url_editor.text().to_owned());
    assert!(before.contains("draft"));
    secondary("component-address", cx);
    view.update_in(cx, |b, window, _| {
        assert!(b.component_focus.is_focused(window), "menu owns focus");
        assert_eq!(
            b.component_return_focus
                .as_ref()
                .and_then(|(_, focus)| focus.upgrade())
                .as_ref(),
            Some(&b.address_focus),
            "return target stays with the editor"
        );
        assert_eq!(b.url_editor.text(), before);
    });
    click("layout-top", cx);
    view.update_in(cx, |b, window, _| {
        assert_eq!(b.component_config().dock(Component::Address), Dock::Top);
        assert!(b.address_focus.is_focused(window));
        assert_eq!(b.url_editor.text(), before);
    });
    secondary("component-address", cx);
    click("layout-hide", cx);
    assert!(cx.debug_bounds("component-address").is_none());
    cx.simulate_keystrokes(LOCATION);
    cx.run_until_parked();
    view.update_in(cx, |b, w, _| {
        assert!(b.address_focus.is_focused(w));
        assert!(!b.component_config().is_visible(Component::Address));
    });
    assert!(cx.debug_bounds("component-address").is_some());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("component-address").is_none());
    secondary("layout-handle", cx);
    click("layout-show-address", cx);
    assert!(cx.debug_bounds("component-address").is_some());
    view.read_with(cx, |b, _| {
        assert_eq!(b.component_config().dock(Component::Address), Dock::Top)
    });
}

#[gpui::test]
fn address_completion_previews_and_accepts_a_local_link(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_keystrokes("secondary-l g i t");
    view.read_with(cx, |b, _| {
        assert_eq!(b.url_editor.text(), "git");
        assert_eq!(b.url_editor.completion(), "hub.com");
    });
    cx.simulate_keystrokes("right");
    view.read_with(cx, |b, _| {
        assert_eq!(b.url_editor.text(), "github.com");
        assert!(b.url_editor.completion().is_empty());
    });
}

#[gpui::test]
fn focus_address_reveals_the_last_scrolled_top_row(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(size(px(900.), px(360.)));
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        for item in [
            Component::Navigation,
            Component::Favorites,
            Component::Pinned,
            Component::Tabs,
            Component::Spaces,
            Component::TabBar,
            Component::Address,
        ] {
            config.place(item, Dock::Top, None);
        }
        b.workspace.set_component_config(config);
        cx.notify();
    });
    cx.run_until_parked();
    let top = cx.debug_bounds("top-components").unwrap();
    assert!(cx.debug_bounds("component-address").unwrap().bottom() > top.bottom());
    cx.simulate_keystrokes("secondary-l");
    cx.run_until_parked();
    let address = cx.debug_bounds("component-address").unwrap();
    assert!(address.top() >= top.top() && address.bottom() <= top.bottom());
    cx.simulate_keystrokes("x");
    view.update_in(cx, |b, w, _| {
        assert!(b.address_focus.is_focused(w));
        assert_eq!(b.url_editor.text(), "x");
    });
}

#[gpui::test]
fn focus_address_counts_grouped_rows_once_in_short_sidebars(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(size(px(900.), px(180.)));
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        for item in Component::ALL {
            if item != Component::Address {
                config.place(item, Dock::Right, None);
            }
        }
        config.place(Component::Address, Dock::Right, None);
        b.workspace.set_component_config(config);
        cx.notify();
    });
    cx.run_until_parked();
    let side = cx.debug_bounds("workspace-sidebar-right").unwrap();
    assert!(cx.debug_bounds("component-address").unwrap().bottom() > side.bottom());
    cx.simulate_keystrokes(LOCATION);
    cx.run_until_parked();
    let address = cx.debug_bounds("component-address").unwrap();
    assert!(address.top() >= side.top() && address.bottom() <= side.bottom());
    click("component-address", cx);
    view.update_in(cx, |b, w, _| assert!(b.address_focus.is_focused(w)));
}

#[gpui::test]
fn compressed_sidebars_resize_from_preference_without_jumping(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(size(px(640.), px(690.)));
    view.update_in(cx, |b, w, cx| {
        b.edit_layout(Edit::Place(Component::Tabs, Dock::Right, None), w, cx);
    });
    cx.run_until_parked();
    for (key, dx) in [
        ("sidebar-resize-handle", 4.),
        ("right-sidebar-resize-handle", -4.),
    ] {
        let start = cx.debug_bounds(key).unwrap().center();
        let end = start + point(px(dx), px(0.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds(key).unwrap().center(), start);
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds(key).unwrap().center().x,
            start.x + px(dx * 0.5)
        );
        cx.simulate_keystrokes("escape");
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds(key).unwrap().center(), start);
    }
}

#[gpui::test]
fn right_grip_cancel_and_temporary_shrink_do_not_rewrite_width(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_resize(size(px(1080.), px(690.)));
    let initial = view.update_in(cx, |b, w, cx| {
        b.edit_layout(Edit::Place(Component::Tabs, Dock::Right, None), w, cx);
        b.component_config()
    });
    cx.run_until_parked();
    let start = cx
        .debug_bounds("right-sidebar-resize-handle")
        .expect("右分隔条")
        .center();
    let end = start - point(px(35.), px(0.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.dragging_resize());
        assert!(b.component_config().right_width > initial.right_width);
        assert_eq!(b.saved_component_config(), initial);
    });
    cx.simulate_keystrokes("escape");
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |b, _| b.component_config()), initial);
    cx.simulate_resize(size(px(625.), px(690.)));
    cx.run_until_parked();
    click("right-sidebar-resize-handle", cx);
    assert_eq!(view.read_with(cx, |b, _| b.component_config()), initial);
}

#[gpui::test]
fn horizontal_scrolling_in_a_tab_strip_never_switches_spaces(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 4], cx);
    cx.simulate_resize(size(px(1100.), px(710.)));
    let (first, second) = view.update_in(cx, |b, _, _| {
        (
            b.workspace.active,
            b.workspace.create_space("Work".into(), None),
        )
    });
    let scroll = |position| ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(-100.), px(0.))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Started,
        source: ScrollSource::Pointer,
    };
    for dock in [Dock::Top, Dock::Right, Dock::Left] {
        view.update_in(cx, |b, w, cx| {
            b.edit_layout(Edit::Place(Component::TabBar, dock, None), w, cx);
        });
        cx.run_until_parked();
        let strip = cx.debug_bounds("component-tabBar").expect("横向标签栏");
        cx.simulate_event(scroll(strip.center()));
        assert_eq!(view.read_with(cx, |b, _| b.workspace.active), first);
    }
    let pane = cx.debug_bounds("pane-1").expect("网页");
    cx.simulate_event(scroll(pane.center()));
    assert_eq!(view.read_with(cx, |b, _| b.workspace.active), second);
}

#[gpui::test]
fn restored_mirrored_layout_toggles_its_only_sidebar(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().expect("workspace");
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_resize(size(px(1200.), px(810.)));
    view.update_in(cx, |b, w, cx| {
        b.workspace_file = Some(
            WorkspaceFile::open(root.path(), b.wake_tx.clone())
                .expect("工作区")
                .0,
        );
        b.set_sidebar_width(292., w, cx);
        b.edit_layout(Edit::SwapSides, w, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("workspace-sidebar").is_none());
    let right = cx
        .debug_bounds("workspace-sidebar-right")
        .expect("镜像右栏");
    assert_eq!(right.size.width, px(292.));
    cx.simulate_keystrokes("secondary-s");
    cx.run_until_parked();
    assert!(cx.debug_bounds("workspace-sidebar-right").is_none());
    assert!(cx.debug_bounds("component-address").is_some());
    click("right-sidebar-toggle", cx);
    assert_eq!(cx.debug_bounds("workspace-sidebar-right"), Some(right));
    let current = view.update_in(cx, |b, _, _| {
        drop(b.workspace_file.take());
        b.component_config()
    });
    let saved = WorkspaceFile::read(root.path()).expect("恢复工作区");
    assert_eq!(saved.workspace.component_config(), current);
}
