use gpui::TestAppContext;
#[cfg(debug_assertions)]
use gpui::{Modifiers, MouseUpEvent, VisualTestContext};

use super::*;
use crate::app::tests::open_test_browser;
use crate::workspace::Favorite;

#[cfg(debug_assertions)]
fn drag_row(source: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext) {
    drag_over(source, to, cx);
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
}

#[cfg(debug_assertions)]
fn drag_over(source: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext) {
    let start = cx.debug_bounds(source).expect("drag source").center();
    let modifiers = Modifiers::default();
    cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
    cx.simulate_mouse_move(
        start + gpui::point(px(9.), px(1.)),
        Some(MouseButton::Left),
        modifiers,
    );
    cx.simulate_mouse_move(to, Some(MouseButton::Left), modifiers);
}

#[cfg(debug_assertions)]
#[gpui::test]
fn docked_sections_keep_their_tab_actions_and_split_geometry(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock};
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    view.update_in(cx, |b, window, cx| {
        let mut config = b.component_config();
        config.place(Component::Tabs, Dock::Right, None);
        config.place(Component::Favorites, Dock::Top, None);
        config.right_width = 322.;
        b.workspace.set_component_config(config);
        b.change_tier(b.tabs[0].id, Tier::Pinned(None), cx);
        b.split_with(b.tabs[1].id, b.tabs[2].id, false, window, cx);
        cx.notify();
    });
    cx.run_until_parked();
    let pin = cx.debug_bounds("tab-0").expect("left pin");
    let shelf = cx.debug_bounds("quick-history").expect("top shelf");
    let group = cx.debug_bounds("split-row").expect("right split");
    assert!(pin.right() < shelf.left() && shelf.right() < group.left());
    assert!((group.size.width - px(322. - GUTTER * 2.)).abs() <= px(1.));
    let second = cx.debug_bounds("tab-2").expect("right member");
    assert!((group.right() - second.right()).abs() <= px(3.));
    cx.simulate_click(second.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| assert_eq!(b.active, 2));

    // 移动面板后普通标签仍可跨栏拖入固定区。
    let drop = cx.debug_bounds("pinned").expect("left drop target");
    drag_row("tab-2", drop.center(), cx);
    view.read_with(cx, |b, _| assert_eq!(b.tabs[2].tier, Tier::Pinned(None)));
}

#[cfg(debug_assertions)]
#[gpui::test]
fn horizontal_pins_preserve_item_menus_and_reach_the_layout_menu(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock};
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        config.place(Component::Pinned, Dock::Top, None);
        b.workspace.set_component_config(config);
        for i in [0, 1] {
            b.change_tier(b.tabs[i].id, Tier::Pinned(None), cx);
        }
        cx.notify();
    });
    cx.run_until_parked();
    let [a, b] = ["tab-0", "tab-1"].map(|k| cx.debug_bounds(k).expect("horizontal pin"));
    assert!(a.right() < b.left());
    assert_eq!(a.center().y, b.center().y);
    let right_click = |cx: &mut VisualTestContext, pos| {
        cx.simulate_mouse_down(pos, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(pos, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
    };
    right_click(cx, b.center());
    view.read_with(cx, |b, _| {
        assert_eq!(b.commands.mode(), Some(Mode::Tab(b.tabs[1].id)));
    });
    assert!(cx.debug_bounds("layout-menu").is_none());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let heading = cx.debug_bounds("manage-spaces").expect("header");
    right_click(cx, heading.center());
    assert!(cx.debug_bounds("layout-menu").is_some());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn selected_favorite_stays_visible_when_the_scrolled_shelf_changes_axis(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock};
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(gpui::size(px(1100.), px(640.)));
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        config.place(Component::Favorites, Dock::Top, None);
        b.workspace.set_component_config(config);
        for id in 100..=159 {
            b.workspace.favorites.push(Favorite {
                id,
                title: format!("Site {id}"),
                url: format!("https://site{id}.test/"),
            });
        }
        b.change_tier(b.tabs[0].id, Tier::Favorite(159), cx);
    });
    cx.run_until_parked();
    let selected = cx.debug_bounds("favorite-159").expect("top favorite");
    assert!(selected.left() > px(240.) && selected.right() <= px(1100.));
    assert!(cx.debug_bounds("favorite-100").is_none());

    view.update_in(cx, |b, w, cx| {
        use crate::shell::components::Edit;
        b.apply_layout_edit(Edit::Place(Component::Favorites, Dock::Right, None), w, cx);
    });
    cx.run_until_parked();
    let side = cx.debug_bounds("favorite-159").expect("right favorite");
    assert!(side.left() > px(850.) && side.right() <= px(1100.));
    assert!(side.top() >= px(0.) && side.bottom() <= px(640.));
}

#[cfg(debug_assertions)]
#[gpui::test]
fn adjacent_sections_share_scrolling_but_keep_independent_context_targets(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock, Edit};
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    view.update_in(cx, |b, w, cx| {
        b.apply_layout_edit(Edit::Place(Component::Tools, Dock::Right, None), w, cx);
    });
    cx.run_until_parked();
    for (key, component) in [
        ("quick-history", Component::Favorites),
        ("new-folder", Component::Pinned),
        ("new-tab", Component::Tabs),
        ("sidebar-library", Component::Spaces),
        ("sidebar-create", Component::Spaces),
        ("save-snapshot", Component::Tools),
        ("edit-boost", Component::Tools),
        ("split-view", Component::Tools),
        ("privacy-shield", Component::Tools),
    ] {
        let p = cx.debug_bounds(key).expect(key).center();
        cx.simulate_mouse_down(p, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(p, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |b, _| {
            let menu = b.component_editor.menu.as_ref().expect("layout menu");
            assert!(
                menu.entries
                    .iter()
                    .any(|e| e.action == Edit::Hide(component)),
                "wrong context for {key}"
            );
            assert!(b.sidebar_menu.is_none() && !b.palette_open());
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn tools_below_the_address_keep_controls_in_a_narrow_window(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Control, Dock, TOP_ROW_HEIGHT};
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(gpui::size(px(320.), px(760.)));
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        config.place(Component::Address, Dock::Top, Some(Component::Tools));
        config.set_control_visible(Control::SplitView, false);
        b.workspace.set_component_config(config);
        cx.notify();
    });
    cx.run_until_parked();
    let row = cx.debug_bounds("component-tools").expect("top tools");
    assert_eq!(row.size.height, px(TOP_ROW_HEIGHT));
    for key in ["save-snapshot", "edit-boost", "privacy-shield"] {
        assert!(row.contains(&cx.debug_bounds(key).expect(key).center()));
    }
    assert!(cx.debug_bounds("split-view").is_none());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn individual_controls_keep_siblings_and_restore_in_the_same_dock(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Control, Dock};
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    cx.run_until_parked();
    let original = cx.debug_bounds("space-switcher").unwrap().size.width;
    let buttons = [
        (Control::SaveSnapshot, "save-snapshot"),
        (Control::EditBoost, "edit-boost"),
        (Control::SplitView, "split-view"),
        (Control::PrivacyShield, "privacy-shield"),
        (Control::Library, "sidebar-library"),
        (Control::Create, "sidebar-create"),
    ];
    for hidden in 0..=buttons.len() {
        view.update_in(cx, |b, _, cx| {
            let mut config = b.component_config();
            config.place(Component::Tools, Dock::Right, None);
            for (i, &(control, _)) in buttons.iter().enumerate() {
                config.set_control_visible(control, i != hidden && hidden != buttons.len());
            }
            b.workspace.set_component_config(config);
            cx.notify();
        });
        cx.run_until_parked();
        for (i, &(_, key)) in buttons.iter().enumerate() {
            assert_eq!(
                cx.debug_bounds(key).is_some(),
                i != hidden && hidden != buttons.len(),
                "{key}"
            );
        }
        assert_eq!(
            cx.debug_bounds("component-tools").is_some(),
            hidden != buttons.len()
        );
        let switcher = cx.debug_bounds("space-switcher").unwrap();
        assert_eq!(switcher.size.width > original, hidden >= 4);
    }
    view.update_in(cx, |b, _, cx| {
        let mut config = b.component_config();
        config.set_control_visible(Control::SaveSnapshot, true);
        b.workspace.set_component_config(config);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("save-snapshot").unwrap().left() > px(600.));
    assert!(cx.debug_bounds("privacy-shield").is_none());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn row_side_drops_split_with_an_inactive_pin_without_moving_tabs(cx: &mut TestAppContext) {
    use std::rc::Rc;

    let (view, cx) = open_test_browser(
        vec![START_URL.into(), "about:blank".into(), START_URL.into()],
        cx,
    );
    let original = view.update_in(cx, |b, _, cx| {
        b.change_tier(b.tabs[1].id, Tier::Pinned(None), cx);
        b.tabs
            .iter()
            .map(|t| (t.id, t.tier, Rc::clone(&t.session)))
            .collect::<Vec<_>>()
    });
    cx.run_until_parked();
    for left in [true, false] {
        let target = cx.debug_bounds("tab-1").expect("inactive pin");
        let x = if left {
            target.origin.x + px(12.)
        } else {
            target.origin.x + target.size.width - px(12.)
        };
        drag_row("tab-2", gpui::point(x, target.center().y), cx);
        view.update_in(cx, |b, window, cx| {
            assert!(b.split_active());
            let panes = &b.workspace.current().split.panes;
            assert_eq!(panes.len(), 2);
            assert_eq!(panes[usize::from(!left)].id, original[2].0);
            assert_eq!(panes[usize::from(left)].id, original[1].0);
            assert_eq!(b.tabs.len(), original.len());
            for (tab, (id, tier, session)) in b.tabs.iter().zip(&original) {
                assert_eq!((tab.id, tab.tier), (*id, *tier));
                assert!(Rc::ptr_eq(&tab.session, session));
            }
            b.end_split(window, cx);
            b.select_tab(0, window, cx);
        });
        cx.run_until_parked();
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn row_top_and_bottom_at_side_edges_still_reorder(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    cx.run_until_parked();
    let ids = view.read_with(cx, |b, _| [b.tabs[0].id, b.tabs[1].id]);
    let first = cx.debug_bounds("tab-0").expect("first row");
    drag_row("tab-1", first.origin + gpui::point(px(12.), px(2.)), cx);
    view.read_with(cx, |b, _| {
        assert_eq!([b.tabs[0].id, b.tabs[1].id], [ids[1], ids[0]]);
        assert!(b.workspace.current().split.panes.is_empty());
    });
    let last = cx.debug_bounds("tab-1").expect("last row");
    let bottom = gpui::point(
        last.origin.x + last.size.width - px(12.),
        last.origin.y + last.size.height - px(2.),
    );
    drag_row("tab-0", bottom, cx);
    view.read_with(cx, |b, _| {
        assert_eq!([b.tabs[0].id, b.tabs[1].id], ids);
        assert!(b.workspace.current().split.panes.is_empty());
    });
}

#[gpui::test]
fn collapsed_folder_keeps_only_the_active_tab_and_its_peek_source(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    view.update_in(cx, |b, window, cx| {
        let folder = b.workspace.create_folder("Work".into());
        for i in 0..2 {
            b.change_tier(b.tabs[i].id, Tier::Pinned(Some(folder)), cx);
        }
        b.workspace.current_mut().folders[0].collapsed = true;
        let visible = |b: &BrowserWindow| {
            b.sidebar_rows()
                .into_iter()
                .filter_map(|r| match r {
                    Row::Tab(i) => Some(i),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(b), [0]);
        b.select_tab(1, window, cx);
        assert_eq!(visible(b), [1]);
        b.open_from_page(
            b.tabs[1].id,
            crate::page_guest::TabAction::Peek {
                url: "about:blank".into(),
                opening: Default::default(),
            },
            window,
            cx,
        );
        assert!(b.peek_parent().is_some());
        assert_eq!(visible(b), [1]);
        assert!(b.workspace.current().folders[0].collapsed);
        b.workspace.current_mut().folders[0].collapsed = false;
        assert_eq!(visible(b), [0, 1]);
    });
}

#[gpui::test]
fn compact_favorites_repack_without_losing_the_active_instance(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    view.update_in(cx, |b, _, cx| {
        for i in 0..5 {
            let id = b.workspace.next_id();
            b.workspace.favorites.push(Favorite {
                id,
                title: format!("Site {i}"),
                url: format!("https://site{i}.test/"),
            });
        }
        b.change_tier(
            b.tabs[0].id,
            Tier::Favorite(b.workspace.favorites[3].id),
            cx,
        );
        for (compact, offsets, active) in [
            (false, vec![0, 3], 3),
            (true, vec![0, 4], 0),
            (false, vec![0, 3], 3),
        ] {
            b.workspace.experiments.compact_favorites = compact;
            let rows = b.sidebar_rows();
            let mut seen = Vec::new();
            for row in rows {
                if let Row::Apps(start, _) = row {
                    assert_eq!(row.is_active(&b.tab_scope()), start == active);
                    seen.push(start);
                }
            }
            assert_eq!(seen, offsets);
        }
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn quick_tiles_give_way_to_favorites_and_both_accept_drops(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    cx.run_until_parked();
    let [history, saved, star] = ["quick-history", "quick-snapshots", "toggle-favorite"]
        .map(|key| cx.debug_bounds(key).expect("empty shelf action"));
    assert!(history.right() < saved.left() && saved.right() < star.left());
    assert_eq!(star.size.height, px(38.));
    let space = cx.debug_bounds("manage-spaces").expect("space title");
    let create = cx.debug_bounds("new-tab").expect("new tab");
    let today = cx.debug_bounds("tab-1").expect("today tab");
    assert!(star.bottom() <= space.top() && space.bottom() <= create.top());
    assert!(create.bottom() <= today.top());
    assert_eq!(today.size.height, px(ITEM_HEIGHT));
    let library = cx.debug_bounds("sidebar-library").expect("library");
    let plus = cx.debug_bounds("sidebar-create").expect("add");
    assert_eq!(library.center().y, plus.center().y);
    assert!(today.bottom() <= library.top() && library.right() < plus.left());

    drag_row("tab-0", saved.center(), cx);
    assert!(cx.debug_bounds("quick-history").is_none());
    let first = cx.debug_bounds("favorite-3").expect("favorite tile");
    assert_eq!(first.origin, history.origin);
    drag_row("tab-1", first.center(), cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.workspace.favorites.len(), 2);
        assert!(b.tabs.iter().all(|t| matches!(t.tier, Tier::Favorite(_))));
        assert!(!b.palette_open());
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn nested_pins_and_favorites_keep_one_split_row_when_suspended(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(
        vec![START_URL.into(), "about:blank".into(), START_URL.into()],
        cx,
    );
    let child = view.update_in(cx, |b, w, cx| {
        let folder = b.workspace.create_folder("Research".into());
        let child = b
            .workspace
            .create_subfolder(folder, "Reading")
            .expect("subfolder");
        b.favorite_tab(b.tabs[0].id, cx);
        b.change_tier(b.tabs[1].id, Tier::Pinned(Some(child)), cx);
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, w, cx);
        child
    });
    cx.run_until_parked();
    let group = cx.debug_bounds("split-row").expect("combined row");
    let shelf = cx.debug_bounds("favorites-0").expect("favorite shortcut");
    assert!(shelf.bottom() <= group.top());
    let unrelated = cx.debug_bounds("tab-2").expect("unrelated tab");
    assert!(unrelated.top() >= group.bottom() || unrelated.bottom() <= group.top());
    view.update_in(cx, |b, w, cx| b.select_tab(2, w, cx));
    cx.run_until_parked();
    assert!(!view.read_with(cx, |b, _| b.split_active()));
    let left = cx.debug_bounds("tab-0").expect("favorite in split");
    let right = cx.debug_bounds("tab-1").expect("pin in split");
    assert_eq!(left.center().y, right.center().y);
    assert!(left.right() <= right.left());
    cx.simulate_click(left.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| assert!(b.split_active() && b.active == 0));
    let pos = cx.debug_bounds("folder-1").expect("subfolder").center();
    cx.simulate_mouse_down(pos, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(pos, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert_eq!(b.commands.mode(), Some(Mode::ManageFolder(child)))
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn each_extra_pane_shrinks_the_same_row_and_preserves_hit_areas(cx: &mut TestAppContext) {
    use crate::shell::layout::{MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH};

    let (view, cx) = open_test_browser(vec![START_URL.into(); 4], cx);
    let mut previous = px(MAX_SIDEBAR_WIDTH);
    for n in 2..=4 {
        view.update_in(cx, |b, w, cx| {
            b.split_with(b.tabs[n - 2].id, b.tabs[n - 1].id, false, w, cx);
        });
        cx.run_until_parked();
        let row = cx.debug_bounds("split-row").expect("group");
        assert_eq!(row.size.height, px(ITEM_HEIGHT));
        let first = cx.debug_bounds("tab-0").expect("first member");
        assert!(first.size.width < previous);
        previous = first.size.width;
        let mut edge = row.left();
        for key in &["tab-0", "tab-1", "tab-2", "tab-3"][..n] {
            let cell = cx.debug_bounds(key).expect("group cell");
            assert_eq!(cell.center().y, row.center().y);
            assert!(cell.left() >= edge && cell.right() <= row.right());
            assert!((f32::from(cell.size.width - first.size.width)).abs() <= 1.);
            edge = cell.right();
        }
        assert!(edge >= row.right() - px(3.));
        view.read_with(cx, |b, _| {
            let rows = b.sidebar_rows();
            assert_eq!(
                rows.iter().filter(|r| matches!(r, Row::Split(_))).count(),
                1
            );
            assert!(!rows.iter().any(|r| matches!(r, Row::Tab(i) if *i < n)));
        });
    }
    view.update_in(cx, |b, w, cx| {
        let mut folder = b.workspace.create_folder("A".into());
        for name in ["B", "C", "D"] {
            folder = b.workspace.create_subfolder(folder, name).expect("child");
        }
        for i in 0..4 {
            b.change_tier(b.tabs[i].id, Tier::Pinned(Some(folder)), cx);
        }
        b.set_sidebar_width(MIN_SIDEBAR_WIDTH, w, cx);
    });
    cx.run_until_parked();
    let narrow = cx.debug_bounds("tab-0").expect("narrow member");
    assert!(narrow.size.width >= px(26.) && narrow.size.width < px(38.));
    assert!(cx.debug_bounds("split-title-0").is_none());
    cx.simulate_click(narrow.center(), Modifiers::default());
    cx.run_until_parked();
    view.update_in(cx, |b, w, cx| {
        assert_eq!(b.active, 0);
        b.set_sidebar_width(MAX_SIDEBAR_WIDTH, w, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("split-title-0").is_some());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn moving_an_inactive_pane_reveals_the_group_and_allows_rename(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(); 3], cx);
    view.update_in(cx, |b, w, cx| {
        b.split_with(1, 2, false, w, cx);
        b.select_tab(0, w, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |b, _, cx| {
        assert!(b.split_active() && b.active == 0);
        let folder = b.workspace.create_folder("Reading".into());
        b.reveal_tab = false;
        b.change_tier(3, Tier::Pinned(None), cx);
        assert!(!b.reveal_tab);
        b.change_tier(2, Tier::Pinned(Some(folder)), cx);
        assert!(b.reveal_tab);
    });
    cx.run_until_parked();
    let pin = cx.debug_bounds("tab-1").expect("pinned cell").center();
    cx.simulate_click(pin, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| assert!(b.active == 1 && !b.palette_open()));
    second_click(pin, cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.commands.mode(), Some(Mode::Name(Name::Pinned(2))));
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn switching_spaces_cancels_a_shared_favorite_drag(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    let (original, other) = view.update_in(cx, |b, w, cx| {
        let profile = b.active_profile();
        b.favorite_tab(1, cx);
        let other = b.workspace.create_space("Team".into(), Some(profile));
        b.split_with(1, 2, false, w, cx);
        (b.workspace.active, other)
    });
    cx.run_until_parked();
    let target = cx.debug_bounds("tab-1").expect("second pane").center();
    drag_over("favorite-3", target, cx);
    view.update_in(cx, |b, w, cx| {
        assert!(cx.has_active_drag());
        b.switch_space(other, w, cx);
        assert!(!cx.has_active_drag());
        assert!(b.pane_drop.is_none() && b.tab_drop_slot.is_none());
        b.workspace.create_folder("Team links".into());
        cx.notify();
    });
    cx.run_until_parked();
    let folder = cx.debug_bounds("folder-0").expect("new folder").center();
    let mods = Modifiers::default();
    cx.simulate_mouse_move(folder, Some(MouseButton::Left), mods);
    cx.simulate_mouse_up(folder, MouseButton::Left, mods);
    cx.run_until_parked();
    view.update_in(cx, |b, w, cx| {
        assert_eq!(b.workspace.favorites.len(), 1);
        b.switch_space(original, w, cx);
        assert!(matches!(b.tabs[0].tier, Tier::Favorite(_)));
        let panes = &b.workspace.current().split.panes;
        assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), [1, 2]);
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn full_split_only_previews_and_accepts_internal_reordering(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 5], cx);
    view.update_in(cx, |b, w, cx| {
        for host in 1..4 {
            b.split_with(host, host + 1, false, w, cx);
        }
    });
    cx.run_until_parked();
    let first = cx.debug_bounds("tab-0").expect("first cell");
    let before = gpui::point(first.left() + px(5.), first.center().y);
    for (source, expected) in [("tab-4", None), ("tab-3", Some((1, true)))] {
        drag_over(source, before, cx);
        view.read_with(cx, |b, _| {
            assert_eq!(b.pane_drop, expected);
            assert!(b.tab_drop_slot.is_none());
        });
        cx.simulate_mouse_up(before, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |b, _| {
            let panes = &b.workspace.current().split.panes;
            let ids: Vec<_> = panes.iter().map(|p| p.id).collect();
            let order = if expected.is_some() {
                [4, 1, 2, 3]
            } else {
                [1, 2, 3, 4]
            };
            assert_eq!(ids, order);
        });
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn right_and_top_split_drops_belong_to_the_group_not_its_page(cx: &mut TestAppContext) {
    use crate::shell::components::{Component, Dock, Edit};
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 4], cx);
    cx.simulate_resize(gpui::size(px(1440.), px(760.)));
    view.update_in(cx, |b, w, cx| b.split_with(1, 2, false, w, cx));
    for (dock, source, order) in [
        (Dock::Right, "tab-2", vec![3, 1, 2]),
        (Dock::Top, "tab-3", vec![3, 4, 1, 2]),
    ] {
        view.update_in(cx, |b, w, cx| {
            b.apply_layout_edit(Edit::Place(Component::Tabs, dock, None), w, cx);
        });
        cx.run_until_parked();
        let target = cx.debug_bounds("tab-0").expect("first pane's group cell");
        let before = gpui::point(target.left() + px(6.), target.center().y);
        drag_over(source, before, cx);
        cx.run_until_parked();
        // 网页和组合行复用同一窗格 ID，网页不能清除该行的落点或同时显示页面预览。
        view.read_with(cx, |b, _| {
            assert_eq!(b.pane_drop, Some((1, true)), "{dock:?}")
        });
        assert!(cx.debug_bounds("pane-drop-1").is_none());
        cx.simulate_mouse_up(before, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |b, _| {
            let panes = &b.workspace.current().split.panes;
            assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), order);
        });
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn split_cells_insert_on_both_halves_and_act_on_the_target_member(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 4], cx);
    view.update_in(cx, |b, w, cx| b.split_with(1, 2, false, w, cx));
    cx.run_until_parked();
    // 成员上沿和下沿都用于分屏插入，不能误走普通标签排序。
    let second = cx.debug_bounds("tab-1").expect("second pane");
    let before = gpui::point(second.center().x - px(8.), second.top() + px(2.));
    drag_row("tab-2", before, cx);
    let first = cx.debug_bounds("tab-0").expect("first pane");
    let after = gpui::point(first.center().x + px(8.), first.bottom() - px(2.));
    drag_row("tab-3", after, cx);
    view.read_with(cx, |b, _| {
        let panes = &b.workspace.current().split.panes;
        let ids: Vec<_> = panes.iter().map(|pane| pane.id).collect();
        assert_eq!(ids, [1, 4, 3, 2]);
        assert_eq!(
            b.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
    });
    let [first, fourth, third, second] = ["tab-0", "tab-3", "tab-2", "tab-1"]
        .map(|key| cx.debug_bounds(key).expect("cell").center());
    assert!(first.x < fourth.x && fourth.x < third.x && third.x < second.x);
    let mods = Modifiers::default();
    cx.simulate_mouse_down(third, MouseButton::Right, mods);
    cx.simulate_mouse_up(third, MouseButton::Right, mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| assert_eq!(b.commands.mode(), Some(Mode::Tab(3))));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.simulate_mouse_down(second, MouseButton::Middle, mods);
    cx.simulate_mouse_up(second, MouseButton::Middle, mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.split_active());
        assert_eq!(b.tabs[b.active].id, 4);
        assert!(b.tab_index(2).is_none());
        assert_eq!(b.workspace.current().split.panes.len(), 3);
    });
    // 关闭后标签索引已改变，继续拖动同一行内的成员时仍应按稳定 ID 操作。
    let first = cx.debug_bounds("tab-0").expect("first pane");
    let before = gpui::point(first.left() + px(4.), first.center().y);
    drag_row("tab-1", before, cx);
    view.read_with(cx, |b, _| {
        let panes = &b.workspace.current().split.panes;
        assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), [3, 1, 4]);
        assert_eq!(b.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 3, 4]);
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn theme_menu_keeps_floating_sidebar_while_previewing(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        b.workspace.experiments.hover_sidebar = true;
        b.toggle_sidebar(w, cx);
        b.sidebar_hover.visible = true;
    });
    cx.run_until_parked();
    let button = cx.debug_bounds("space-theme").expect("theme button");
    cx.simulate_click(button.center(), Modifiers::default());
    cx.run_until_parked();
    let panel = cx.debug_bounds("space-theme-panel").expect("theme panel");
    cx.simulate_mouse_move(panel.center(), None, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.sidebar_hover.visible && b.can_reveal_sidebar());
        assert!(!b.sidebar_open);
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(b.sidebar_menu.is_none());
        assert!(!b.sidebar_hover.visible && !b.sidebar_open);
    });
}

#[cfg(debug_assertions)]
fn second_click(position: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext) {
    cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::default());
    cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position,
        modifiers: Modifiers::default(),
        click_count: 2,
    });
    cx.run_until_parked();
}

#[cfg(debug_assertions)]
#[gpui::test]
fn pin_title_activates_or_renames_while_icon_returns_to_pin(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    let id = view.update_in(cx, |b, window, cx| {
        let id = b.tabs[0].id;
        b.change_tier(id, Tier::Pinned(None), cx);
        b.navigate_active("about:blank", window, cx);
        b.select_tab(1, window, cx);
        id
    });
    cx.run_until_parked();
    let title = cx.debug_bounds("pin-title-0").expect("pin title").center();
    cx.simulate_click(title, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert_eq!(b.active, 0);
        assert_eq!(b.tabs[0].session.borrow().url(), "about:blank");
        assert!(!b.palette_open());
    });
    second_click(title, cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.commands.mode(), Some(Mode::Name(Name::Pinned(id))));
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let back = cx
        .debug_bounds("back-to-pin")
        .expect("back to pin")
        .center();
    cx.simulate_click(back, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert_eq!(b.tabs[b.active].id, id);
        assert_eq!(b.tabs[b.active].session.borrow().url(), START_URL);
        assert_eq!(b.tabs.len(), 2);
        assert!(!b.palette_open());
    });
    assert!(cx.debug_bounds("back-to-pin").is_none());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn compact_favorite_double_click_returns_home_without_reloading_home(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    view.update_in(cx, |b, window, cx| {
        b.workspace.experiments.compact_favorites = true;
        b.workspace.favorites.push(Favorite {
            id: 42,
            title: "Home".into(),
            url: START_URL.into(),
        });
        b.change_tier(b.tabs[0].id, Tier::Favorite(42), cx);
        b.navigate_active("about:blank", window, cx);
        b.select_tab(1, window, cx);
    });
    cx.run_until_parked();
    let position = cx
        .debug_bounds("favorite-42")
        .expect("compact tile")
        .center();
    cx.simulate_click(position, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert_eq!(b.active, 0);
        assert_eq!(b.tabs[0].session.borrow().url(), "about:blank");
    });
    second_click(position, cx);
    let generation = view.read_with(cx, |b, _| {
        let session = b.tabs[0].session.borrow();
        assert_eq!(session.url(), START_URL);
        session.generation()
    });
    second_click(position, cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.tabs[0].session.borrow().generation(), generation);
    });
}
