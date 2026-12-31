use crate::app::tests::open_test_browser;
use gpui::{Modifiers, TestAppContext, point, px};
use std::time::Duration;

#[cfg(debug_assertions)]
#[gpui::test]
fn other_docks_do_not_close_the_floating_list_during_a_drag(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock};
    use gpui::{MouseButton, size};
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
    cx.simulate_resize(size(px(1200.), px(780.)));
    view.update_in(cx, |b, w, cx| {
        b.workspace.experiments.hover_sidebar = true;
        let mut config = b.component_config();
        config.place(Component::Favorites, Dock::Top, None);
        config.place(Component::Spaces, Dock::Right, None);
        b.workspace.set_component_config(config);
        b.toggle_sidebar(w, cx);
        b.sidebar_hover.visible = true;
    });
    cx.run_until_parked();
    let mods = Modifiers::default();
    let source = cx.debug_bounds("tab-2").expect("floating tab").center();
    let target = cx.debug_bounds("tab-1").expect("target");
    let before = point(target.left() + px(12.), target.center().y);
    cx.simulate_mouse_down(source, MouseButton::Left, mods);
    cx.simulate_mouse_move(
        source + point(px(10.), px(1.)),
        Some(MouseButton::Left),
        mods,
    );
    cx.simulate_mouse_move(before, Some(MouseButton::Left), mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.sidebar_hover.visible);
        assert_eq!(b.pane_drop, Some((b.tabs[1].id, true)));
    });
    let right = cx.debug_bounds("space-bar").expect("right dock").center();
    cx.simulate_mouse_move(right, Some(MouseButton::Left), mods);
    cx.simulate_mouse_up(right, MouseButton::Left, mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(!b.sidebar_hover.visible);
        assert!(b.pane_drop.is_none());
        assert!(!b.split_active());
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn floating_rows_keep_the_drag_until_it_moves_onto_the_canvas(cx: &mut TestAppContext) {
    use gpui::MouseButton;
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
    view.update_in(cx, |b, w, cx| {
        b.workspace.experiments.hover_sidebar = true;
        b.toggle_sidebar(w, cx);
    });
    let mods = Modifiers::default();
    let down = MouseButton::Left;
    cx.run_until_parked();
    cx.simulate_mouse_move(point(px(5.), px(80.)), None, mods);
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    let source = cx.debug_bounds("tab-2").expect("floating source").center();
    let target = cx.debug_bounds("tab-1").expect("inactive target");
    let edge = point(target.origin.x + px(12.), target.center().y);
    cx.simulate_mouse_down(source, down, mods);
    cx.simulate_mouse_move(source + point(px(10.), px(1.)), Some(down), mods);
    cx.run_until_parked();
    cx.simulate_mouse_move(edge, Some(down), mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.sidebar_hover.visible);
        assert_eq!(b.pane_drop, Some((b.tabs[1].id, true)));
    });
    cx.simulate_mouse_move(point(px(60.), px(80.)), Some(down), mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.sidebar_hover.visible);
        assert!(b.pane_drop.is_none());
    });
    let canvas = point(px(400.), px(220.));
    cx.simulate_mouse_move(canvas, Some(down), mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(!b.sidebar_hover.visible);
        assert_eq!(b.pane_drop.map(|(id, _)| id), Some(b.tabs[0].id));
    });
    cx.simulate_mouse_up(canvas, down, mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.split_active());
        assert_eq!(b.active, 2);
        assert!(b.workspace.current().split.contains(b.tabs[0].id));
    });
}

#[gpui::test]
fn hovering_the_edge_temporarily_shows_tabs_without_resizing(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_keystrokes("secondary-s");
    cx.run_until_parked();
    let viewport = browser.update_in(cx, |b, w, cx| {
        assert!(!b.sidebar_open && !b.can_reveal_sidebar());
        b.workspace.experiments.hover_sidebar = true;
        cx.notify();
        b.expected_viewport(w)
    });
    cx.run_until_parked();
    let edge = point(px(5.), px(80.));
    let away = point(px(400.), px(80.));
    cx.simulate_mouse_move(edge, None, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_mouse_move(away, None, Modifiers::default());
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    browser.read_with(cx, |b, _| assert!(!b.sidebar_hover.visible));
    cx.simulate_mouse_move(edge, None, Modifiers::default());
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    browser.update_in(cx, |b, w, _| {
        assert!(b.sidebar_hover.visible && !b.sidebar_open);
        assert_eq!(b.expected_viewport(w), viewport);
    });
    cx.simulate_mouse_move(point(px(122.), px(120.)), None, Modifiers::default());
    cx.run_until_parked();
    browser.read_with(cx, |b, _| assert!(b.sidebar_hover.visible));
    cx.simulate_mouse_move(away, None, Modifiers::default());
    cx.run_until_parked();
    browser.read_with(cx, |b, _| {
        assert!(!b.sidebar_hover.visible && !b.sidebar_open)
    });
}
