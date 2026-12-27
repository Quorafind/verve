use gpui::TestAppContext;
#[cfg(debug_assertions)]
use gpui::{Modifiers, MouseUpEvent, VisualTestContext};

use super::*;
use crate::app::tests::open_test_browser;
use crate::workspace::Favorite;

#[cfg(debug_assertions)]
fn drag_row(source: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext) {
    let start = cx.debug_bounds(source).expect("drag source").center();
    let modifiers = Modifiers::default();
    cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
    cx.simulate_mouse_move(
        start + gpui::point(px(9.), px(1.)),
        Some(MouseButton::Left),
        modifiers,
    );
    cx.simulate_mouse_move(to, Some(MouseButton::Left), modifiers);
    cx.simulate_mouse_up(to, MouseButton::Left, modifiers);
    cx.run_until_parked();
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
            (false, vec![0, 2, 4], 2),
            (true, vec![0, 4], 0),
            (false, vec![0, 2, 4], 2),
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
