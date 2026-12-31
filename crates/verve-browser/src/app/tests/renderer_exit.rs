use super::*;

#[gpui::test]
fn renderer_exit_shows_sad_tab_for_visible_split_and_last_tab_without_losing_history(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        let first = b.tabs[0].id;
        let second = b.tabs[1].id;
        b.split_with(first, second, false, w, cx);
        let generation = b.tabs[1].session.borrow().generation();
        // Stale generation is ignored.
        b.renderer_exited(second, generation - 1, w, cx);
        assert!(b.split_active());
        assert!(!b.tabs[1].session.borrow().is_crashed());

        // Visible split pane transitions to Sad Tab while keeping split layout and neighbor intact.
        b.renderer_exited(second, generation, w, cx);
        assert!(b.split_active());
        assert_eq!(b.tabs.len(), 2);
        assert!(b.tabs[1].session.borrow().is_crashed());
        assert!(b.tabs[1].session.borrow().generation() > generation);
        assert_eq!(b.tabs[1].session.borrow().url(), "about:blank");
        assert!(!b.tabs[0].session.borrow().is_crashed());

        // Reloading the crashed tab clears Sad Tab state and starts a fresh document generation.
        let crashed_gen = b.tabs[1].session.borrow().generation();
        b.tabs[1].session.borrow_mut().reload();
        assert!(!b.tabs[1].session.borrow().is_crashed());
        assert!(b.tabs[1].session.borrow().generation() > crashed_gen);

        // Visible first tab crashing also shows Sad Tab rather than deleting the tab.
        let first_gen = b.tabs[0].session.borrow().generation();
        b.renderer_exited(first, first_gen, w, cx);
        assert_eq!(b.tabs.len(), 2);
        assert!(b.tabs[0].session.borrow().is_crashed());
        assert_eq!(b.tabs[0].session.borrow().url(), START_URL);
    });
}

#[gpui::test]
fn feedback_shortcut_copies_the_exit_report_without_reloading(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        let tab = &b.tabs[b.active];
        let id = tab.id;
        let generation = tab.session.borrow().generation();
        b.renderer_exited(id, generation, w, cx);
    });
    cx.simulate_keystrokes("secondary-shift-p");
    let report = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(report.lines().next(), Some("Verve Browser feedback v1"));
    assert!(report.contains("state=renderer_exited"));
    view.read_with(cx, |b, _| {
        assert!(b.tabs[b.active].session.borrow().is_crashed());
    });
}

#[gpui::test]
fn renderer_exit_from_another_space_discards_without_changing_focus(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    view.update_in(cx, |b, w, cx| {
        let id = b.tabs[0].id;
        let generation = b.tabs[0].session.borrow().generation();
        let space = b.workspace.create_space("Other".into(), None);
        b.switch_space(space, w, cx);
        let selected = b.tabs[b.active].id;
        b.renderer_exited(id, generation, w, cx);
        let idx = b.tab_index(id).expect("tab in other space stays preserved");
        assert!(b.tabs[idx].session.borrow().is_discarded());
        assert!(!b.tabs[idx].session.borrow().is_crashed());
        assert_eq!(b.workspace.active, space);
        assert_eq!(b.tabs[b.active].id, selected);
    });
}

#[gpui::test]
fn renderer_exit_keeps_hidden_pin_dormant_until_selected(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(), START_URL.into()], cx);
    view.update_in(cx, |b, w, cx| {
        let id = b.tabs[0].id;
        b.tabs[0].tier = Tier::Pinned(None);
        b.select_tab(1, w, cx);
        let generation = b.tabs[0].session.borrow().generation();
        b.renderer_exited(id, generation, w, cx);
        let pin = b.tab_index(id).expect("pin kept");
        assert_ne!(b.active, pin);
        assert!(b.tabs[pin].session.borrow().is_discarded());
        b.select_tab(pin, w, cx);
        assert_eq!(b.active, pin);
        assert!(!b.tabs[pin].session.borrow().is_discarded());
        assert!(b.tabs[pin].session.borrow().generation() > generation);
    });
}
