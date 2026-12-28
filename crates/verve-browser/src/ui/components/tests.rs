//! 使用最小 GPUI 宿主检查真实命中、滚动和拖放，标签不需要创建网页线程。

use super::*;
use crate::shell::components::Config;
use gpui::{Modifiers, TestAppContext, VisualTestContext, point, size};

#[derive(Default)]
struct Host {
    layout: Config,
    editor: Editor,
    active: usize,
    reads: Cell<usize>,
    actions: Vec<TabAction<usize>>,
}

impl LayoutHost for Host {
    type TabId = usize;

    fn layout_editor(&mut self) -> &mut Editor {
        &mut self.editor
    }

    fn edit_layout(&mut self, action: Edit, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(config) = self.editor.apply(action, &self.layout) {
            self.layout = config;
        }
        cx.notify();
    }

    fn layout_menu(
        &mut self,
        target: Option<Component>,
        position: (f32, f32),
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.open_menu(target, position, &self.layout);
        cx.notify();
    }

    fn tab_action(&mut self, action: TabAction<usize>, _: &mut Window, _: &mut Context<Self>) {
        self.actions.push(action);
    }
}

impl Render for Host {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reads.set(0);
        let theme = BrowserTheme::new(false);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(tab_bar(
                Component::TabBar,
                (0..2000).collect(),
                Some(self.active),
                |host: &Self, id| {
                    host.reads.set(host.reads.get() + 1);
                    Some(Tab {
                        id,
                        title: format!("Page {id}"),
                        active: id == host.active,
                        drag_id: None,
                    })
                },
                theme,
                cx,
            ))
            .child(handle(theme, cx))
            .children(overlay(&self.editor, theme, window, cx))
    }
}

fn click(cx: &mut VisualTestContext, name: &'static str) {
    let point = cx.debug_bounds(name).expect(name).center();
    cx.simulate_click(point, Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn long_tab_strip_renders_only_nearby_pages_and_follows_selection(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| Host::default());
    cx.simulate_resize(size(px(480.), px(360.)));
    cx.run_until_parked();
    for (index, key) in [
        (1999, "tabBar-tab-1999"),
        (1010, "tabBar-tab-1010"),
        (0, "tabBar-tab-0"),
    ] {
        view.update_in(cx, |host, _, cx| {
            host.active = index;
            cx.notify();
        });
        cx.run_until_parked();
        let strip = cx.debug_bounds("component-tabBar").expect("strip");
        let page = cx.debug_bounds(key).expect(key);
        assert!(strip.contains(&page.center()), "{page:?} outside {strip:?}");
        click(cx, key);
        view.read_with(cx, |host, _| {
            assert!(host.reads.get() < 10, "{} visible titles", host.reads.get());
            assert_eq!(host.actions.last(), Some(&TabAction::Select(index)));
        });
    }
    click(cx, "tabBar-close-0");
    view.read_with(cx, |host, _| {
        assert_eq!(host.actions.len(), 4);
        assert_eq!(host.actions.last(), Some(&TabAction::Close(0)));
    });
}

fn drag(cx: &mut VisualTestContext, from: &'static str, to: &'static str, dy: f32) {
    let start = cx.debug_bounds(from).expect(from).center();
    let end = cx.debug_bounds(to).expect(to).center() + point(px(0.), px(dy));
    let mods = Modifiers::default();
    cx.simulate_mouse_down(start, MouseButton::Left, mods);
    cx.simulate_mouse_move(start + point(px(9.), px(0.)), Some(MouseButton::Left), mods);
    cx.simulate_mouse_move(end, Some(MouseButton::Left), mods);
    cx.simulate_mouse_up(end, MouseButton::Left, mods);
    cx.run_until_parked();
}

#[gpui::test]
fn sidebar_titles_swap_whole_columns_without_toggling_or_moving_cards(cx: &mut TestAppContext) {
    let initial = Config {
        left_width: 221.,
        right_width: 310.,
        right_open: false,
        hidden: vec![Component::TabBar, Component::Favorites],
        ..Config::default()
    };
    let (view, cx) = cx.add_window_view(|_, _| Host {
        layout: initial.clone(),
        ..Host::default()
    });
    cx.simulate_resize(size(px(480.), px(360.)));
    cx.run_until_parked();
    click(cx, "layout-handle");
    for invalid in [
        "layout-heading-top",
        "layout-drop-hidden",
        "layout-card-address",
    ] {
        drag(cx, "layout-heading-left", invalid, 0.);
        view.read_with(cx, |host, _| {
            assert_eq!(host.editor.draft.as_ref(), Some(&initial))
        });
    }
    drag(cx, "layout-heading-left", "layout-drop-right", 0.);
    view.read_with(cx, |host, _| {
        let draft = host.editor.draft.as_ref().unwrap();
        assert!(draft.left.is_empty());
        assert_eq!(draft.right, initial.left);
        assert_eq!(draft.hidden, initial.hidden);
        assert!(!draft.left_open && draft.right_open);
        assert_eq!((draft.left_width, draft.right_width), (310., 221.));
        assert_eq!(host.layout, initial);
    });
    drag(cx, "layout-heading-right", "layout-heading-left", 0.);
    view.read_with(cx, |host, _| {
        assert_eq!(host.editor.draft.as_ref(), Some(&initial))
    });
    // 空栏的标题也可作为拖动起点，目标卡片的前后插入区不应截获整栏。
    drag(cx, "layout-heading-right", "layout-card-navigation", -8.);
    click(cx, "layout-done");
    view.read_with(cx, |host, _| {
        assert_eq!(host.layout.right, initial.left);
        assert_eq!(host.layout.hidden, initial.hidden);
        assert_eq!(host.layout.top, initial.top);
        assert_eq!(host.layout.right_width, initial.left_width);
        assert!(host.layout.right_open && !host.layout.left_open);
    });
}

#[gpui::test]
fn short_window_keeps_the_selected_menu_command_visible_across_dividers(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| Host::default());
    cx.simulate_resize(size(px(390.), px(236.)));
    view.update_in(cx, |host, window, cx| {
        host.layout_menu(Some(Component::Navigation), (382., 220.), window, cx);
    });
    cx.run_until_parked();
    for (key, item) in [("end", "layout-reset"), ("home", "layout-hide")] {
        view.update_in(cx, |host, _, cx| {
            assert_eq!(host.editor.key(key), None);
            cx.notify();
        });
        cx.run_until_parked();
        let popup = cx.debug_bounds("layout-menu").expect("menu");
        let line = cx.debug_bounds(item).expect(item);
        assert!(
            popup.contains(&line.center()),
            "{item} outside the visible part of the menu"
        );
    }
    click(cx, "layout-hide");
    view.read_with(cx, |host, _| {
        assert!(!host.layout.is_visible(Component::Navigation));
        assert!(host.editor.menu.is_none());
    });
}

#[gpui::test]
fn compact_editor_inserts_before_after_and_recovers_from_hidden(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| Host::default());
    cx.simulate_resize(size(px(480.), px(360.)));
    cx.run_until_parked();
    click(cx, "layout-handle");
    drag(cx, "layout-card-tabBar", "layout-card-tools", -8.);
    view.read_with(cx, |host, _| {
        let draft = host.editor.draft.as_ref().expect("editing");
        assert_eq!(draft.top, [Component::TabBar, Component::Tools]);
        assert!(draft.hidden.is_empty());
    });
    drag(cx, "layout-card-tabBar", "layout-card-tools", 8.);
    drag(cx, "layout-card-navigation", "layout-drop-hidden", 0.);
    view.read_with(cx, |host, _| {
        let draft = host.editor.draft.as_ref().expect("editing");
        assert_eq!(draft.top, [Component::Tools, Component::TabBar]);
        assert_eq!(draft.hidden, [Component::Navigation]);
        assert_eq!(host.layout, Config::default());
        assert!(host.actions.is_empty());
    });
    drag(cx, "layout-card-navigation", "layout-drop-right", 0.);
    click(cx, "layout-heading-right");
    click(cx, "layout-done");
    view.read_with(cx, |host, _| {
        assert_eq!(host.layout.right, [Component::Navigation]);
        assert!(host.layout.hidden.is_empty());
        assert!(!host.layout.right_open);
        assert!(!host.editor.editing());
    });
}
