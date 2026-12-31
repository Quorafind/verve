use super::*;
use crate::app::tests::open_test_browser;
use crate::shell::commands::{Mode, Name};
use crate::workspace::{Glass, SpaceColor};
use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext, point, size};

fn click(cx: &mut VisualTestContext, key: &'static str) {
    cx.run_until_parked();
    let target = cx
        .debug_bounds(key)
        .unwrap_or_else(|| panic!("missing {key}"));
    cx.simulate_click(target.center(), Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn space_and_theme_menus_follow_their_own_docks(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock};
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(size(px(1200.), px(760.)));
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        config.place(Component::Spaces, Dock::Right, None);
        config.right_width = 310.;
        b.workspace.set_component_config(config);
        cx.notify();
    });
    click(cx, "sidebar-library");
    let shelf = cx.debug_bounds("sidebar-library-menu").expect("library");
    let button = cx.debug_bounds("sidebar-library").expect("right button");
    assert!(shelf.left() >= px(890.) && shelf.right() <= px(1200.));
    assert!(shelf.left() <= button.center().x && shelf.right() >= button.center().x);
    assert!(shelf.top() >= button.bottom() && shelf.top() - button.bottom() <= px(10.));
    cx.simulate_keystrokes("escape");
    click(cx, "space-theme");
    let editor = cx.debug_bounds("space-theme-panel").expect("theme");
    assert!(editor.right() < px(600.));

    cx.simulate_keystrokes("escape");
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        config.place(Component::Address, Dock::Top, None);
        config.place(Component::Spaces, Dock::Top, None);
        b.workspace.set_component_config(config);
        cx.notify();
    });
    click(cx, "sidebar-library");
    let top_button = cx.debug_bounds("sidebar-library").expect("top library");
    let top_menu = cx.debug_bounds("sidebar-library-menu").expect("top menu");
    assert!((top_button.left() - top_menu.left()).abs() < px(3.));
    assert!(top_menu.top() >= top_button.bottom());
}

#[gpui::test]
fn feedback_menu_copies_a_report_for_the_active_tab(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    click(cx, "sidebar-library");
    click(cx, "copy-feedback-report");
    let report = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(report.lines().next(), Some("Verve Browser feedback v1"));
    view.read_with(cx, |b, _| {
        assert!(b.sidebar_menu.is_none());
        assert_eq!(b.tabs.len(), 1);
    });
}

#[gpui::test]
fn sidebar_actions_use_the_same_commands_as_the_palette(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    click(cx, "sidebar-create");
    let menu = cx.debug_bounds("sidebar-create-menu").expect("create menu");
    let button = cx.debug_bounds("sidebar-create").expect("create button");
    assert!(menu.bottom() <= button.top());
    cx.simulate_keystrokes("secondary-w enter");
    view.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 1);
        assert!(b.sidebar_menu.is_none());
        assert_eq!(b.commands.mode(), Some(Mode::Name(Name::NewSpace)));
    });
    cx.simulate_keystrokes("escape");
    click(cx, "sidebar-library");
    click(cx, "manage-profiles");
    view.read_with(cx, |b, _| {
        assert_eq!(b.commands.mode(), Some(Mode::Profiles))
    });
    cx.simulate_keystrokes("escape");
    click(cx, "sidebar-create");
    click(cx, "new-pane");
    view.read_with(cx, |b, _| {
        assert!(b.split_active());
        assert_eq!(b.workspace.current().split.panes.len(), 2);
        assert!(b.sidebar_menu.is_none());
    });
}

#[gpui::test]
fn theme_is_a_draft_until_done_even_when_dragging_outside_the_panel(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    click(cx, "space-theme");
    click(cx, "theme-color-Pine");
    let track = cx.debug_bounds("theme-grain").expect("grain track");
    let far = point(track.right() + px(40.), track.center().y + px(40.));
    let modifiers = Modifiers::default();
    cx.simulate_mouse_down(track.center(), MouseButton::Left, modifiers);
    cx.simulate_mouse_move(far, Some(MouseButton::Left), modifiers);
    cx.simulate_mouse_up(far, MouseButton::Left, modifiers);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        let draft = b.sidebar_menu.as_ref().expect("draft after release");
        assert_eq!(draft.color, SpaceColor::Pine);
        assert_eq!(draft.glass.grain, 100);
        assert_eq!(b.sidebar_slider, None);
        assert_eq!(b.workspace.current().glass, Glass::default());
        assert_eq!(b.workspace.current().color, SpaceColor::Iris);
    });
    click(cx, "theme-done");
    click(cx, "space-theme");
    click(cx, "theme-reset");
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |b, _| {
        assert!(!b.interaction_blocked());
        assert_eq!(b.workspace.current().color, SpaceColor::Pine);
        assert_eq!(b.workspace.current().glass.grain, 100);
    });
}

#[gpui::test]
fn theme_keys_and_dismissal_preserve_the_page_and_fit_a_short_window(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 2], cx);
    cx.simulate_resize(size(px(490.), px(256.)));
    cx.run_until_parked();
    let viewport = view.update_in(cx, |b, window, _| b.expected_viewport(window));
    click(cx, "space-theme");
    let panel = cx.debug_bounds("space-theme-panel").expect("theme");
    assert!(panel.right() <= px(490.) && panel.bottom() <= px(256.));
    cx.simulate_keystrokes("right tab left enter");
    view.update_in(cx, |b, window, _| {
        assert_eq!(b.workspace.current().color, SpaceColor::Lagoon);
        assert_eq!(
            b.workspace.current().glass.intensity,
            Glass::default().intensity - 5
        );
        assert_eq!(b.expected_viewport(window), viewport);
        assert!(!b.interaction_blocked());
    });
    click(cx, "space-theme");
    cx.simulate_keystrokes("right");
    cx.simulate_click(point(px(9.), px(9.)), Modifiers::default());
    cx.run_until_parked();
    view.update_in(cx, |b, w, cx| {
        assert!(!b.interaction_blocked());
        assert_eq!(b.workspace.current().color, SpaceColor::Lagoon);
        b.toggle_sidebar_menu(MenuKind::Theme, w, cx);
        b.select_tab(1, w, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert_eq!(b.active, 1);
        assert!(b.sidebar_menu.is_none());
    });
}

#[gpui::test]
fn floating_sidebar_paints_the_draft_without_resizing_and_closes_on_cancel(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let viewport = view.update_in(cx, |b, w, cx| {
        b.workspace.experiments.hover_sidebar = true;
        b.toggle_sidebar(w, cx);
        b.expected_viewport(w)
    });
    cx.run_until_parked();
    cx.simulate_mouse_move(point(px(5.), px(80.)), None, Modifiers::default());
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(200));
    click(cx, "space-theme");
    click(cx, "theme-color-Rose");
    let (width, glass) = view.update_in(cx, |b, w, _| {
        assert!(b.sidebar_hover.visible && !b.sidebar_open);
        assert_eq!(b.expected_viewport(w), viewport);
        assert_eq!(b.workspace.current().color, SpaceColor::Iris);
        let theme = BrowserTheme::for_glass(SpaceColor::Rose, Glass::default(), b.dark);
        (b.sidebar_width, theme.glass)
    });
    cx.update(|w, _| {
        let scale = w.scale_factor();
        let height = f32::from(w.viewport_size().height);
        let preview = crate::app::render::glass::gradient(glass, false);
        assert!(
            w.painted_quads().iter().any(|q| {
                (q.bounds.size.width.0 - width * scale).abs() <= 1.
                    && (q.bounds.size.height.0 - height * scale).abs() <= 1.
                    && q.background == preview
            }),
            "the floating sidebar must repaint, not just the swatch"
        );
    });
    click(cx, "theme-close");
    view.read_with(cx, |b, _| {
        assert!(!b.sidebar_hover.visible && !b.sidebar_open);
        assert_eq!(b.workspace.current().color, SpaceColor::Iris);
    });
}
