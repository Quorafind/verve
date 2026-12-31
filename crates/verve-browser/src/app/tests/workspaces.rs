//! 由真实 GPUI 事件穿过命令面板、页面和侧栏，验证标签身份及可见性。
use gpui::{ClipboardItem, Modifiers, TouchPhase};
use verve_dom::CookieBackend;

use super::*;
use crate::app::commands::{Action, Mode};
use crate::workspace::{Expiry, SpaceColor, WorkspaceFile, now_ms};

#[cfg(debug_assertions)]
pub(super) fn drag_over(
    selector: &'static str,
    to: gpui::Point<gpui::Pixels>,
    cx: &mut VisualTestContext,
) {
    let start = cx.debug_bounds(selector).expect("drag origin").center();
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(
        start + point(px(9.), px(1.)),
        Some(MouseButton::Left),
        Modifiers::default(),
    );
    cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
    cx.run_until_parked();
}

#[cfg(debug_assertions)]
fn drag_to(selector: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext) {
    drag_over(selector, to, cx);
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
}

#[cfg(debug_assertions)]
#[gpui::test]
fn drag_tab_into_folder_and_back_to_today(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    cx.run_until_parked();
    let add = cx.debug_bounds("new-folder").expect("folder button");
    cx.simulate_click(add.center(), Modifiers::default());
    submit("Research", cx);
    let folder = cx.debug_bounds("folder-0").expect("new folder").center();
    drag_to("tab-1", folder, cx);
    view.read_with(cx, |b, _| {
        let id = b.workspace.current().folders[0].id;
        assert_eq!(b.tabs[1].tier, Tier::Pinned(Some(id)));
    });
    cx.simulate_click(folder, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("tab-1").is_none());
    cx.simulate_click(folder, Modifiers::default());
    let today = cx.debug_bounds("today").expect("today group").center();
    drag_to("tab-1", today, cx);
    assert_eq!(view.read_with(cx, |b, _| b.tabs[1].tier), Tier::Today);
}

#[cfg(debug_assertions)]
#[gpui::test]
fn drag_into_pane_resize_and_reorder_preserves_both_sessions(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    cx.run_until_parked();
    let pane = cx.debug_bounds("pane-1").expect("page");
    drag_to("tab-1", pane.center() + point(px(50.), px(0.)), cx);
    let divider = cx.debug_bounds("divider-0").expect("divider").center();
    let shifted = divider + point(px(60.), px(0.));
    cx.simulate_mouse_down(divider, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(shifted, Some(MouseButton::Left), Modifiers::default());
    cx.simulate_mouse_up(shifted, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let first = cx.debug_bounds("pane-1").expect("first pane");
    let second = cx.debug_bounds("pane-2").expect("second pane");
    assert!(first.size.width > second.size.width);
    let split = view.update_in(cx, |b, w, cx| {
        assert_eq!(b.active, 1);
        let sizes = b.pane_viewports(w);
        assert_eq!(sizes.len(), 2);
        assert!((sizes[0].1.0 - f32::from(first.size.width)).abs() <= 1.);
        assert!((sizes[1].1.0 - f32::from(second.size.width)).abs() <= 1.);
        assert!(b.tabs.iter().all(|t| t.hidden_since.is_none()));
        assert!(b.move_tab_to_slot(0, 2, w, cx));
        b.workspace.current().split.clone()
    });
    cx.simulate_click(first.center(), Modifiers::default());
    view.update_in(cx, |b, w, cx| {
        assert_eq!(b.tabs[b.active].id, 1);
        assert_eq!(b.workspace.current().split, split);
        b.open_tab(START_URL.into(), true, w, cx);
        assert!(!b.split_active());
        b.select_tab(0, w, cx);
        assert!(b.split_active());
        assert_eq!(b.workspace.current().split, split);
        b.close_tab(0, w, cx);
        assert!(!b.split_active());
        assert_eq!(
            b.tabs.iter().filter(|t| t.hidden_since.is_none()).count(),
            1
        );
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn dropping_on_a_webpage_previews_and_splits_only_the_chosen_half(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 5], cx);
    cx.simulate_resize(gpui::size(px(1600.), px(840.)));
    cx.run_until_parked();
    // 先在左边创建第二栏，然后依次在左栏右侧、右栏左侧插入，均落在整窗中间。
    for (source, host, left, expected) in [
        ("tab-1", 1, true, &[2, 1][..]),
        ("tab-2", 2, false, &[2, 3, 1]),
        ("tab-3", 1, true, &[2, 3, 4, 1]),
    ] {
        let before = view.read_with(cx, |b, _| {
            b.tabs
                .iter()
                .map(|t| (t.id, t.last_viewport))
                .collect::<Vec<_>>()
        });
        let (page, overlay) = if host == 1 {
            ("pane-1", "pane-drop-1")
        } else {
            ("pane-2", "pane-drop-2")
        };
        let pane = cx.debug_bounds(page).expect("target page");
        let half = pane.size.width * 0.25;
        let to = point(
            pane.center().x + if left { -half } else { half },
            pane.center().y,
        );
        drag_over(source, to, cx);
        let preview = cx.debug_bounds(overlay).expect("page preview");
        assert!(preview.contains(&to));
        assert!(preview.size.width <= pane.size.width * 0.5 + px(1.));
        view.read_with(cx, |b, _| {
            assert_eq!(b.pane_drop, Some((host, left)));
            assert!(
                b.tabs
                    .iter()
                    .zip(&before)
                    .all(|(t, &(_, vp))| t.last_viewport == vp)
            );
        });
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |b, _| {
            let panes = &b.workspace.current().split.panes;
            assert!(panes.iter().map(|p| p.id).eq(expected.iter().copied()));
            let added = panes.len() as u64;
            assert_eq!(b.tabs[b.active].id, added);
            assert!(b.pane_drop.is_none() && b.tab_drop_slot.is_none());
            for (tab, (id, old)) in b.tabs.iter().zip(before) {
                assert_eq!(tab.id, id);
                if id == host || id == added {
                    let target = (f32::from(pane.size.width) - crate::workspace::Split::GAP) / 2.;
                    assert!((tab.last_viewport.0 - target).abs() <= 1.);
                } else if expected.contains(&id) {
                    assert!((tab.last_viewport.0 - old.0).abs() <= 1.);
                }
            }
        });
    }
    let first = cx.debug_bounds("pane-2").expect("left pane").center();
    drag_over("tab-4", first, cx);
    assert!(cx.debug_bounds("pane-drop-2").is_none());
    cx.simulate_mouse_up(first, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        let panes = &b.workspace.current().split.panes;
        assert!(panes.iter().map(|p| p.id).eq([2, 3, 4, 1]));
        assert_eq!(b.tabs[b.active].id, 4);
    });
}

pub(super) fn submit(query: &str, cx: &mut VisualTestContext) {
    cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(query.into())));
    cx.simulate_keystrokes("secondary-v enter");
    cx.run_until_parked();
}

#[gpui::test]
fn commands_filter_tabs_and_spaces_create_isolated_accounts_and_preserve_session(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    let (first, profile, original) = view.update_in(cx, |b, _, _| {
        b.cookies.set("https://site.test/", "account=first");
        b.tabs[1]
            .session
            .borrow_mut()
            .restored("Meeting notes".into());
        (
            b.workspace.active,
            b.active_profile(),
            Rc::clone(&b.tabs[1].session),
        )
    });
    cx.simulate_keystrokes("secondary-t");
    submit("@mtgnts", cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.active, 1);
        assert!(Rc::ptr_eq(&original, &b.tabs[b.active].session));
    });
    cx.simulate_keystrokes("secondary-t");
    submit("#new space", cx);
    assert!(view.read_with(cx, |b, _| b.palette_open()));
    submit("项目空间", cx);
    let next = view.update_in(cx, |b, window, cx| {
        assert_ne!(b.active_profile(), profile);
        assert_eq!(b.workspace.current().name, "项目空间");
        assert!(b.cookies.get("https://site.test/").is_empty());
        b.cookies.set("https://site.test/", "account=second");
        assert_eq!(b.current_indices().len(), 1);
        let (_, actions) = b.results(Mode::Search, "@mtgnts");
        assert!(actions.is_empty());
        b.run_action(Action::Color(SpaceColor::Rose), "", window, cx);
        b.workspace.active
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "alt-cmd-left"
    } else {
        "ctrl-shift-left"
    });
    view.read_with(cx, |b, _| {
        assert_eq!(b.workspace.active, first);
        assert!(Rc::ptr_eq(&b.tabs[b.active].session, &original));
        assert_eq!(b.cookies.get("https://site.test/"), "account=first");
    });
    cx.simulate_keystrokes("secondary-t");
    submit("#项目", cx);
    view.update_in(cx, |b, window, cx| {
        assert_eq!(b.workspace.active, next);
        assert_eq!(b.workspace.current().color, SpaceColor::Rose);
        assert_eq!(b.cookies.get("https://site.test/"), "account=second");
        let previous = b.active_profile();
        b.switch_profile(profile, window, cx);
        assert_eq!(b.cookies.get("https://site.test/"), "account=first");
        assert_eq!(b.current_indices().len(), 1);
        assert_eq!(b.results(Mode::Search, "@mtgnts").1.len(), 1);
        b.switch_profile(previous, window, cx);
        assert_eq!(b.cookies.get("https://site.test/"), "account=second");
    });
    cx.simulate_keystrokes("secondary-t");
    submit(">tglsdb", cx);
    assert!(!view.read_with(cx, |b, _| b.sidebar_open));
}

#[gpui::test]
fn favorites_share_the_entry_and_only_share_the_instance_with_the_same_profile(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    cx.simulate_keystrokes("secondary-shift-d");
    view.update_in(cx, |b, window, cx| {
        let favorite = b.workspace.favorites[0].id;
        let first = b.workspace.active;
        let profile = b.active_profile();
        let original = b.tabs[b.active].id;
        assert_eq!(b.tabs[0].tier, Tier::Favorite(favorite));
        let separate = b.workspace.create_space("Private".into(), None);
        b.switch_space(separate, window, cx);
        assert!(b.favorite_index(favorite).is_none());
        b.select_favorite(favorite, window, cx);
        let other = b.tabs[b.active].id;
        assert_ne!(original, other);
        let same = b.workspace.create_space("Team".into(), Some(profile));
        b.switch_space(same, window, cx);
        b.select_favorite(favorite, window, cx);
        assert_eq!(b.tabs[b.active].id, original);
        b.switch_space(first, window, cx);
        b.favorite_tab(original, cx);
        assert!(b.workspace.favorites.is_empty());
        assert!(b.tabs.iter().all(|t| t.tier == Tier::Today));
        assert_eq!(b.current_indices().len(), 2);
        b.switch_space(same, window, cx);
        assert_ne!(b.tabs[b.active].id, original);
        assert_eq!(b.current_indices().len(), 1);
        b.switch_space(separate, window, cx);
        assert_eq!(b.tabs[b.active].id, other);
    });
}

#[gpui::test]
fn automatic_archive_ignores_visible_and_fixed_tabs_and_restores_as_a_new_session(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    view.update_in(cx, |b, window, cx| {
        let mut add = |url: &str, tier: Tier| {
            let mut tab = b.fresh_tab(url.to_owned(), tier);
            tab.last_seen = now_ms().saturating_sub(13 * 3_600_000);
            b.push_tab(tab, false, Opening::default(), true, window, cx)
        };
        add("https://example.test/old", Tier::Today);
        add("https://example.test/fixed", Tier::Pinned(None));
        b.tabs[0].last_seen = 0;
        let expired = b.tabs[1].id;
        b.archive_check = None;
        assert!(!b.check_archive(window, cx));
        b.run_action(Action::Expiry(Expiry::Never), "", window, cx);
        assert_eq!(b.tabs.len(), 3);
        b.run_action(Action::Expiry(Expiry::TwelveHours), "", window, cx);
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.tabs[1].tier, Tier::Pinned(None));
        assert!(
            b.workspace
                .archive
                .iter()
                .any(|record| record.tab.id == expired)
        );
        assert_eq!(
            b.results(Mode::Archive, "old").1,
            [Action::Restore(expired)]
        );
        let space = b.workspace.create_space("Private".into(), None);
        let original = b.workspace.active;
        b.switch_space(space, window, cx);
        assert!(b.results(Mode::Archive, "old").1.is_empty());
        b.restore_archived(expired, window, cx);
        assert_eq!(b.workspace.archive.len(), 1);
        b.switch_space(original, window, cx);
        // 用内部地址代替网络请求，只校验会话恢复流程。
        b.workspace.archive_mut()[0].tab.url = "about:blank".into();
        b.restore_archived(expired, window, cx);
        assert!(b.workspace.archive.is_empty());
        assert_ne!(b.tabs[b.active].id, expired);
        assert_eq!(b.tabs[b.active].tier, Tier::Today);
        assert!(b.tabs[b.active].hidden_since.is_none());
    });
}

#[gpui::test]
fn metadata_bursts_share_one_save_and_explicit_saves_flush_pending_changes(
    cx: &mut TestAppContext,
) {
    let root = tempfile::tempdir().expect("workspace");
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    view.update_in(cx, |b, _, cx| {
        b.workspace_file = Some(
            WorkspaceFile::open(root.path(), b.wake_tx.clone())
                .expect("open")
                .0,
        );
        let start = Instant::now();
        b.persist_metadata(true, start, cx);
        let due = b.metadata_due.expect("one pending save");
        for i in 1..100 {
            b.persist_metadata(true, start + Duration::from_millis(i), cx);
        }
        assert_eq!(b.metadata_due, Some(due));
        b.persist_metadata(false, due, cx);
        assert_eq!(b.metadata_due, None);
        b.persist_metadata(true, due, cx);
        b.workspace.current_mut().name = "Personal".into();
        b.persist_workspace();
        assert_eq!(b.metadata_due, None);
        drop(b.workspace_file.take());
    });
    let state = WorkspaceFile::read(root.path()).expect("read workspace");
    assert_eq!(state.workspace.current().name, "Personal");
    assert_eq!(state.tabs.len(), 1);
}

#[gpui::test]
fn hidden_current_space_and_split_survive_a_real_file_roundtrip(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().expect("workspace");
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    let (selected, active, profile, folder) = view.update_in(cx, |b, window, cx| {
        let folder = b.workspace.create_folder("Docs".into());
        b.change_tier(b.tabs[1].id, Tier::Pinned(Some(folder)), cx);
        b.split_with(b.tabs[0].id, b.tabs[1].id, true, window, cx);
        let active = b.workspace.active;
        let selected = b.tabs[b.active].id;
        let profile = b.active_profile();
        let other = b.workspace.create_space("Separate".into(), None);
        b.switch_space(other, window, cx);
        b.toggle_sidebar(window, cx);
        b.workspace_file = Some(
            WorkspaceFile::open(root.path(), b.wake_tx.clone())
                .expect("open")
                .0,
        );
        b.persist_workspace();
        drop(b.workspace_file.take());
        (selected, active, profile, folder)
    });
    let another = cx.update(|window, cx| {
        let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
        let (wake_tx, _) = async_channel::bounded(1);
        cx.new(|cx| {
            BrowserWindow::with_data_dir(
                vec![],
                measurer,
                BrowserCookies::new(),
                wake_tx,
                window,
                cx,
                Some(root.path().to_owned()),
            )
        })
    });
    cx.update(|window, cx| {
        another.update(cx, |b, cx| {
            assert!(!b.sidebar_open);
            assert_ne!(b.workspace.active, active);
            assert_ne!(b.active_profile(), profile);
            assert_eq!(b.current_indices().len(), 1);
            assert!(b.tabs[0].session.borrow().is_discarded());
            b.switch_space(active, window, cx);
            assert_eq!(b.active_profile(), profile);
            assert_eq!(b.tabs[b.active].id, selected);
            assert_eq!(b.tabs[b.active].tier, Tier::Pinned(Some(folder)));
            assert_eq!(b.pane_viewports(window).len(), 2);
            assert_eq!(
                b.tabs.iter().filter(|t| t.hidden_since.is_none()).count(),
                2
            );
            drop(b.workspace_file.take());
        });
    });
}

#[gpui::test]
fn swipe_obeys_axis_threshold_and_only_switches_once_per_gesture(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    let (first, second) = view.update_in(cx, |b, _, _| {
        (
            b.workspace.active,
            b.workspace.create_space("Other".into(), None),
        )
    });
    let scroll = |dx, dy, phase| ScrollEvent {
        position: point(px(95.), px(130.)),
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::default(),
        touch_phase: phase,
        source: ScrollSource::Pointer,
    };
    cx.simulate_event(scroll(0., -120., TouchPhase::Started));
    cx.simulate_event(scroll(-36., 1., TouchPhase::Started));
    assert_eq!(view.read_with(cx, |b, _| b.workspace.active), first);
    cx.simulate_event(scroll(-38., 1., TouchPhase::Moved));
    assert_eq!(view.read_with(cx, |b, _| b.workspace.active), second);
    cx.simulate_event(scroll(-260., 1., TouchPhase::Moved));
    assert_eq!(view.read_with(cx, |b, _| b.workspace.active), second);
    cx.simulate_event(scroll(112., 1., TouchPhase::Started));
    assert_eq!(view.read_with(cx, |b, _| b.workspace.active), first);
}

#[gpui::test]
fn preview_is_transient_modal_and_keeps_its_original_page_session(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    let peek = |b: &mut BrowserWindow, w: &mut Window, cx: &mut Context<BrowserWindow>| {
        b.open_from_page(
            b.tabs[0].id,
            TabAction::Peek {
                url: "about:blank".into(),
                opening: Default::default(),
            },
            w,
            cx,
        );
        assert_eq!(b.current_indices(), [0]);
        assert_eq!(b.pane_viewports(w).len(), 2);
        assert!(b.tabs[1].saved().is_none());
        Rc::clone(&b.tabs[1].session)
    };
    view.update_in(cx, peek);
    cx.run_until_parked();
    // 原地址栏位置落在遮罩内，点击后应仅关闭预览。
    cx.simulate_click(point(px(15.), px(20.)), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 1);
        assert_eq!(b.active, 0);
        assert!(b.sidebar_open);
    });
    view.update_in(cx, peek);
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(cx, |b, _| b.peek_parent().is_none()));
    let session = view.update_in(cx, peek);
    cx.run_until_parked();
    if cfg!(debug_assertions) {
        let keep = cx.debug_bounds("keep-peek").expect("keep button");
        cx.simulate_click(keep.center(), Modifiers::default());
    } else {
        cx.simulate_keystrokes("secondary-shift-enter");
    }
    view.read_with(cx, |b, _| {
        assert_eq!(b.current_indices(), [0, 1]);
        assert!(Rc::ptr_eq(&b.tabs[b.active].session, &session));
        assert!(b.peek_parent().is_none());
        assert_eq!(b.tabs[0].tier, Tier::Today);
    });
}
