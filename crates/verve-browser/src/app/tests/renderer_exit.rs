use super::*;

#[gpui::test]
fn renderer_exit_tracks_split_identity_and_keeps_the_last_window(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        let first = b.tabs[0].id;
        let second = b.tabs[1].id;
        b.split_with(first, second, false, w, cx);
        let generation = b.tabs[1].session.borrow().generation();
        b.renderer_exited(second, generation - 1, w, cx);
        assert!(b.split_active());
        b.renderer_exited(second, generation, w, cx);
        assert!(!b.split_active());
        assert_eq!(b.tabs.len(), 1);
        assert_eq!(b.tabs[b.active].id, first);
        let generation = b.tabs[0].session.borrow().generation();
        b.renderer_exited(first, generation, w, cx);
        assert_eq!(b.tabs.len(), 1);
        assert_ne!(b.tabs[b.active].id, first);
        assert_eq!(b.tabs[b.active].session.borrow().url(), START_URL);
    });
}

#[gpui::test]
fn renderer_exit_from_another_space_does_not_change_focus(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        let id = b.tabs[0].id;
        let generation = b.tabs[0].session.borrow().generation();
        let space = b.workspace.create_space("Other".into(), None);
        b.switch_space(space, w, cx);
        let selected = b.tabs[b.active].id;
        b.renderer_exited(id, generation, w, cx);
        assert!(b.tab_index(id).is_none());
        assert_eq!(b.workspace.active, space);
        assert_eq!(b.tabs[b.active].id, selected);
    });
}

#[gpui::test]
fn renderer_exit_keeps_a_pin_dormant_until_selected(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        let id = b.tabs[0].id;
        let generation = b.tabs[0].session.borrow().generation();
        b.tabs[0].tier = Tier::Pinned(None);
        b.renderer_exited(id, generation, w, cx);
        let pin = b.tab_index(id).unwrap();
        assert_ne!(b.active, pin);
        assert!(b.tabs[pin].session.borrow().is_discarded());
        b.select_tab(pin, w, cx);
        assert_eq!(b.active, pin);
        assert!(b.tabs[pin].session.borrow().generation() > generation);
    });
}
