use std::cell::RefCell;
use std::rc::Rc;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, point, size};
use verve_electron::msg::{BrowserPage, BrowserTab, BrowserTabs, WindowEvent, WindowOp};
use verve_webview::DomView;

use super::*;

type Events = Rc<RefCell<Vec<WindowEvent>>>;

fn open(cx: &mut TestAppContext) -> (Entity<ChromeRoot>, Events, &mut VisualTestContext) {
    let log = Events::default();
    let events = log.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let page = cx.new(|cx| {
            let mut page = DomView::new(None);
            page.attach(cx);
            page
        });
        let mut config = Config::default();
        config.place(Component::Tabs, Dock::Right, None);
        config.set_visible(Component::TabBar, true);
        let root = ChromeRoot::new(
            page,
            Some(config),
            move |event| events.borrow_mut().push(event),
            cx,
        );
        root.focus_page(window, cx);
        root
    });
    cx.simulate_resize(size(px(1200.), px(740.)));
    cx.run_until_parked();
    (root, log, cx)
}

fn click(cx: &mut VisualTestContext, id: &'static str) {
    let p = cx.debug_bounds(id).expect(id).center();
    cx.simulate_click(p, Modifiers::default());
    cx.run_until_parked();
}

fn drag(cx: &mut VisualTestContext, source: &'static str, destination: &'static str) {
    let start = cx.debug_bounds(source).expect(source).center();
    let end = cx.debug_bounds(destination).expect(destination).center();
    let modifiers = Modifiers::default();
    cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
    cx.simulate_mouse_move(start + point(px(9.), px(1.)), MouseButton::Left, modifiers);
    cx.simulate_mouse_move(end, MouseButton::Left, modifiers);
    cx.simulate_mouse_up(end, MouseButton::Left, modifiers);
    cx.run_until_parked();
}

#[gpui::test]
fn drag_between_docks_is_one_host_change_and_never_a_tab_command(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    let before = cx.debug_bounds("electron-page").expect("page");
    click(cx, "layout-handle");
    drag(cx, "layout-card-address", "layout-drop-right");
    drag(cx, "layout-card-tabs", "layout-drop-left");
    drag(cx, "layout-card-navigation", "layout-drop-top");
    assert!(log.borrow().is_empty());
    assert_eq!(cx.debug_bounds("electron-page"), Some(before));
    click(cx, "layout-done");
    assert!(
        matches!(log.borrow().as_slice(), [WindowEvent::BrowserComponentsChanged(config)]
        if config.dock(Component::Address) == Dock::Right
            && config.dock(Component::Tabs) == Dock::Left
            && config.dock(Component::Navigation) == Dock::Top)
    );
    let after = cx.debug_bounds("electron-page").expect("page");
    assert_eq!(before.origin.y + px(TOP_ROW_HEIGHT), after.origin.y);
    assert!(
        cx.debug_bounds("component-address")
            .expect("address")
            .left()
            > after.right()
    );
    assert!(cx.debug_bounds("component-tabs").expect("tabs").right() < after.left());
    root.read_with(cx, |root, _| assert!(!root.modal()));
}

#[gpui::test]
fn hidden_layout_occupies_no_page_space_and_still_accepts_customize(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    root.update_in(cx, |root, window, cx| {
        let config = Config {
            hidden: Component::ALL.to_vec(),
            ..Default::default()
        };
        root.apply(WindowOp::SetBrowserComponents(Some(config)), window, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("layout-handle").is_none());
    let page = cx.debug_bounds("electron-page").expect("page");
    assert_eq!(page.origin, point(px(0.), px(0.)));
    assert_eq!(page.size, size(px(1200.), px(740.)));
    cx.simulate_keystrokes("secondary-shift-u");
    click(cx, "layout-reset");
    click(cx, "layout-done");
    assert!(cx.debug_bounds("layout-handle").is_some());
    assert!(matches!(log.borrow().as_slice(), [
        WindowEvent::BrowserComponentsApplied,
        WindowEvent::BrowserComponentsChanged(c),
    ] if *c == Config::default()));
}

#[gpui::test]
fn individual_buttons_can_hide_and_inherit_panel_menus(cx: &mut TestAppContext) {
    use verve_browser::shell::components::Control;
    let (root, log, cx) = open(cx);
    root.update_in(cx, |root, window, cx| {
        let mut config = root.config.clone().expect("components");
        for control in [
            Control::Back,
            Control::Home,
            Control::EditBoost,
            Control::Create,
        ] {
            config.set_control_visible(control, false);
        }
        root.apply(WindowOp::SetBrowserComponents(Some(config)), window, cx);
    });
    cx.run_until_parked();
    for id in ["nav-back", "nav-home", "edit-boost", "sidebar-create"] {
        assert!(cx.debug_bounds(id).is_none(), "{id}");
    }
    log.borrow_mut().clear();
    for (id, menu, control, restored) in [
        (
            "nav-reload",
            "layout-control-home",
            Control::Home,
            "nav-home",
        ),
        (
            "split-view",
            "layout-control-edit-boost",
            Control::EditBoost,
            "edit-boost",
        ),
        (
            "sidebar-library",
            "layout-control-create",
            Control::Create,
            "sidebar-create",
        ),
    ] {
        let at = cx.debug_bounds(id).expect(id).center();
        cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        click(cx, menu);
        assert!(cx.debug_bounds(restored).is_some(), "{restored}");
        assert!(cx.debug_bounds("nav-back").is_none());
        assert!(
            matches!(log.borrow().as_slice(), [WindowEvent::BrowserComponentsChanged(c)] if c.control_visible(control)),
            "{id}"
        );
        log.borrow_mut().clear();
    }
}

#[gpui::test]
fn toolbar_commands_and_disabled_navigation(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    click(cx, "nav-back");
    click(cx, "nav-forward");
    assert!(log.borrow().is_empty());
    root.update_in(cx, |root, window, cx| {
        root.apply(
            WindowOp::SetBrowserPage(BrowserPage {
                can_go_back: true,
                can_go_forward: true,
                ..Default::default()
            }),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    for (selector, expected) in [
        ("nav-back", Action::Back),
        ("nav-forward", Action::Forward),
        ("nav-reload", Action::Reload),
        ("nav-home", Action::Command("home".into())),
        ("manage-spaces", Action::Command("spaces".into())),
        ("sidebar-create", Action::Command("create".into())),
        ("sidebar-library", Action::Command("library".into())),
        ("split-view", Action::Command("split-view".into())),
        ("privacy-shield", Action::Command("privacy-shield".into())),
        ("save-snapshot", Action::Command("save-snapshot".into())),
        ("edit-boost", Action::Command("edit-boost".into())),
    ] {
        click(cx, selector);
        assert!(
            matches!(log.borrow().as_slice(), [WindowEvent::BrowserAction(a)] if a == &expected),
            "{selector}"
        );
        log.borrow_mut().clear();
    }
}

#[gpui::test]
fn application_owns_tab_actions_and_navigation(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    root.update_in(cx, |root, window, cx| {
        let tabs = ["app", "help", "docs", "today"].map(|id| BrowserTab {
            id: id.into(),
            title: id.into(),
            favorite: id == "app",
            pinned: id == "help",
            ..Default::default()
        });
        root.apply(
            WindowOp::SetBrowserTabs(BrowserTabs {
                tabs: tabs.to_vec(),
                active_id: Some("docs".into()),
            }),
            window,
            cx,
        );
        root.apply(
            WindowOp::SetBrowserPage(BrowserPage {
                url: "app://index".into(),
                ..Default::default()
            }),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("tabs-tab-app").is_none());
    assert!(cx.debug_bounds("tabs-tab-help").is_none());
    click(cx, "favorites-tab-app");
    click(cx, "pinned-tab-help");
    click(cx, "tabBar-tab-today");
    click(cx, "tabs-close-docs");
    click(cx, "tabBar-new");
    cx.simulate_keystrokes("secondary-l a b c enter");
    let events = log.borrow();
    assert!(
        matches!(events.as_slice(), [
        WindowEvent::BrowserAction(Action::SelectTab(a)),
        WindowEvent::BrowserAction(Action::SelectTab(b)),
        WindowEvent::BrowserAction(Action::SelectTab(c)),
        WindowEvent::BrowserAction(Action::CloseTab(d)),
        WindowEvent::BrowserAction(Action::NewTab),
        WindowEvent::BrowserAction(Action::Navigate(text)),
    ] if (a.as_str(), b.as_str(), c.as_str(), d.as_str(), text.as_str()) == ("app", "help", "today", "docs", "abc")),
        "{events:?}"
    );
    root.read_with(cx, |root, _| {
        assert_eq!(root.tabs.active_id.as_deref(), Some("docs"));
        assert_eq!(root.page_info.url, "app://index");
        assert_eq!(root.url_editor.text(), "app://index");
    });
}

#[gpui::test]
fn focusing_address_reveals_a_clipped_panel_in_each_dock(cx: &mut TestAppContext) {
    let (root, _, cx) = open(cx);
    cx.simulate_resize(size(px(900.), px(208.)));
    for dock in [Dock::Top, Dock::Left, Dock::Right] {
        root.update_in(cx, |root, window, cx| {
            let mut config = Config::default();
            for item in Component::ALL {
                config.place(item, dock, None);
            }
            config.place(Component::Address, dock, None);
            root.apply(WindowOp::SetBrowserComponents(Some(config)), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("secondary-l");
        cx.run_until_parked();
        let field = cx.debug_bounds("component-address").expect("address");
        let limit = if dock == Dock::Top { 128. } else { 208. };
        assert!(
            field.origin.y >= px(0.) && field.origin.y + field.size.height <= px(limit),
            "{dock:?}: {field:?}"
        );
        cx.simulate_keystrokes("x");
        root.update_in(cx, |root, window, _| {
            assert!(root.address_focus.is_focused(window));
            assert_eq!(root.url_editor.text(), "x");
        });
    }
}

#[gpui::test]
fn address_draft_and_selection_survive_layout_focus(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    cx.simulate_keystrokes("secondary-l a b c left");
    let at = cx
        .debug_bounds("component-address")
        .expect("address")
        .center();
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    root.update_in(cx, |root, window, _| {
        assert!(root.layout_focus.is_focused(window));
        assert_eq!(root.url_editor.text(), "abc");
    });
    cx.simulate_keystrokes("escape");
    root.update_in(cx, |root, window, _| {
        assert!(root.address_focus.is_focused(window));
        assert_eq!(root.url_editor.caret(), 2);
        assert!(!root.url_editor.is_selected_all());
    });
    cx.simulate_keystrokes("x secondary-l secondary-shift-u");
    click(cx, "layout-done");
    root.update_in(cx, |root, window, _| {
        assert!(root.address_focus.is_focused(window));
        assert!(root.url_editor.is_selected_all());
        assert_eq!(root.url_editor.text(), "abxc");
    });
    for editing in [true, false] {
        root.update_in(cx, |root, window, cx| {
            root.apply(WindowOp::SetBrowserCustomizing(editing), window, cx);
        });
        cx.run_until_parked();
    }
    cx.simulate_keystrokes("y");
    root.read_with(cx, |root, _| assert_eq!(root.url_editor.text(), "y"));
    assert!(log.borrow().is_empty());
}

#[gpui::test]
fn layout_does_not_refocus_hidden_replaced_or_blurred_address(cx: &mut TestAppContext) {
    let (root, _, cx) = open(cx);
    for case in ["blur", "replace", "hide", "unmount"] {
        cx.simulate_keystrokes("secondary-l a secondary-shift-u");
        root.update_in(cx, |root, window, cx| {
            assert!(root.resume_address, "{case}");
            match case {
                "blur" => {
                    root.focus_page(window, cx);
                    root.edit_layout(Edit::Cancel, window, cx);
                }
                "hide" => {
                    root.edit_layout(Edit::Hide(Component::Address), window, cx);
                    root.edit_layout(Edit::Done, window, cx);
                }
                "replace" => root.apply(
                    WindowOp::SetBrowserComponents(Some(Config::default())),
                    window,
                    cx,
                ),
                _ => root.apply(WindowOp::SetBrowserComponents(None), window, cx),
            }
        });
        cx.run_until_parked();
        root.update_in(cx, |root, window, cx| {
            assert!(!root.address_focus.is_focused(window), "{case}");
            assert!(!root.url_editor.is_editing(), "{case}");
            assert!(!root.resume_address);
            if case == "hide" {
                root.apply(
                    WindowOp::SetBrowserComponents(Some(Config::default())),
                    window,
                    cx,
                );
            }
        });
        cx.run_until_parked();
    }
}

#[gpui::test]
fn held_layout_keys_cannot_repeat_into_another_layer(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    cx.simulate_keystrokes("secondary-l a secondary-shift-u");
    let press = |cx: &mut VisualTestContext, key: &'static str| {
        let keystroke = gpui::Keystroke::parse(key).expect("key");
        for is_held in [false, true] {
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held,
                prefer_character_input: false,
            });
        }
        cx.simulate_event(KeyUpEvent { keystroke });
    };
    press(cx, "space");
    root.read_with(cx, |root, _| {
        let draft = root.editor.draft.as_ref().expect("editing");
        assert!(!draft.is_visible(root.editor.selected().expect("selected")));
    });
    root.update_in(cx, |root, window, cx| {
        root.layout_menu(None, (12., 12.), window, cx)
    });
    cx.run_until_parked();
    press(cx, "escape");
    root.read_with(cx, |root, _| {
        assert!(root.editor.menu.is_none());
        assert!(root.editor.editing());
    });
    press(cx, "space");
    press(cx, "enter");
    root.update_in(cx, |root, window, _| {
        assert!(root.address_focus.is_focused(window));
        assert_eq!(root.url_editor.text(), "a");
    });
    assert!(log.borrow().is_empty());
}

#[gpui::test]
fn address_and_editor_keystrokes_stay_out_of_web_contents(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    let keys = Rc::new(RefCell::new(Vec::new()));
    let received = keys.clone();
    root.update_in(cx, |root, _, cx| {
        root.page.update(cx, |page, _| {
            page.on_keys(Rc::new(move |_, key| received.borrow_mut().push(key.key)));
        });
    });
    cx.simulate_keystrokes("secondary-l s e c r e t escape");
    cx.simulate_keystrokes("secondary-shift-u t a b escape");
    assert!(log.borrow().is_empty());
    assert!(keys.borrow().is_empty(), "{keys:?}");
    cx.simulate_keystrokes("x");
    assert!(keys.borrow().iter().any(|key| key == "x"));
}

#[gpui::test]
fn active_tab_is_revealed_in_both_lists_without_mounting_every_row(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    root.update_in(cx, |root, window, cx| {
        let tabs = (0..1024)
            .map(|i| BrowserTab {
                id: format!("t{i}"),
                title: format!("Page {i}"),
                ..Default::default()
            })
            .collect();
        root.apply(
            WindowOp::SetBrowserTabs(BrowserTabs {
                tabs,
                active_id: Some("t1023".into()),
            }),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    for (panel, tab, offscreen) in [
        ("component-tabs", "tabs-tab-t1023", "tabs-tab-t512"),
        ("component-tabBar", "tabBar-tab-t1023", "tabBar-tab-t512"),
    ] {
        let rect = cx.debug_bounds(panel).expect(panel);
        let active = cx.debug_bounds(tab).expect(tab);
        assert!(
            rect.contains(&active.center()),
            "{panel}: {rect:?}, {tab}: {active:?}"
        );
        assert!(cx.debug_bounds(offscreen).is_none());
        click(cx, tab);
    }
    assert!(matches!(log.borrow().as_slice(), [
        WindowEvent::BrowserAction(Action::SelectTab(a)),
        WindowEvent::BrowserAction(Action::SelectTab(b)),
    ] if a == "t1023" && b == "t1023"));
}

#[gpui::test]
fn editor_cancel_and_context_hide_keep_the_page(cx: &mut TestAppContext) {
    let (root, log, cx) = open(cx);
    let page = root.read_with(cx, |root, _| root.page.entity_id());
    let before = cx.debug_bounds("electron-page").expect("page");
    cx.simulate_keystrokes("secondary-shift-u");
    click(cx, "layout-swap");
    cx.simulate_keystrokes("escape");
    assert!(log.borrow().is_empty());
    assert_eq!(cx.debug_bounds("electron-page"), Some(before));
    let at = cx
        .debug_bounds("component-address")
        .expect("address")
        .center();
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    click(cx, "layout-hide");
    assert!(
        matches!(log.borrow().as_slice(), [WindowEvent::BrowserComponentsChanged(c)] if !c.is_visible(Component::Address))
    );
    assert!(cx.debug_bounds("component-address").is_none());
    root.update_in(cx, |root, window, cx| {
        root.apply(WindowOp::SetBrowserComponents(None), window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("secondary-shift-u");
    assert!(cx.debug_bounds("layout-done").is_none());
    root.read_with(cx, |root, _| assert_eq!(root.page.entity_id(), page));
}

#[gpui::test]
fn right_resize_commits_once_and_preserves_page_origin(cx: &mut TestAppContext) {
    let (_, log, cx) = open(cx);
    let before = cx.debug_bounds("electron-page").expect("page");
    let start = cx
        .debug_bounds("right-sidebar-resize-handle")
        .expect("grip")
        .center();
    let end = start - point(px(60.), px(0.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    assert!(log.borrow().is_empty());
    assert_eq!(cx.debug_bounds("electron-page"), Some(before));
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    assert!(matches!(
        log.borrow().as_slice(),
        [WindowEvent::BrowserComponentsChanged(_)]
    ));
    let after = cx.debug_bounds("electron-page").expect("resized");
    assert_eq!(after.origin, before.origin);
    assert!((f32::from(before.size.width - after.size.width) - 60.).abs() <= 3.);
}
