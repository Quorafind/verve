use std::rc::Rc;

use super::*;
use crate::app::commands::Mode;
use crate::workspace::Experiments;

fn submit(cx: &mut VisualTestContext, input: &str) {
    cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(input.into())));
    cx.simulate_keystrokes("secondary-v enter");
    cx.run_until_parked();
}

#[gpui::test]
fn settings_and_flags_reuse_their_tabs_and_return_to_the_opener(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into(), START_URL.into()], cx);
    let original = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    let generation = original.borrow().generation();
    cx.simulate_keystrokes("secondary-, secondary-, right right");
    let id = browser.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 3);
        assert!(!b.interaction_blocked());
        let tab = &b.tabs[b.active];
        assert_eq!(tab.session.borrow().url(), "verve://settings/extensions");
        assert!(tab.session.borrow().can_back());
        tab.id
    });
    cx.simulate_keystrokes("secondary-1 secondary-,");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.tabs[b.active].id, id);
        assert_eq!(b.active_settings().unwrap().section, Section::Extensions);
    });
    cx.simulate_keystrokes(BACK);
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Protection)
    });
    cx.simulate_keystrokes(FORWARD);
    cx.simulate_keystrokes("secondary-r secondary-t");
    submit(cx, "verve://flags/");
    cx.simulate_keystrokes("secondary-t");
    submit(cx, ">flags");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 4);
        let session = b.tabs[b.active].session.borrow();
        assert_eq!(session.url(), "verve://flag");
        assert!(!session.is_loading());
        assert_eq!(b.active_settings().unwrap().section, Section::Flags);
    });
    cx.simulate_keystrokes("secondary-w");
    browser.read_with(cx, |b, _| assert_eq!(b.tabs[b.active].id, id));
    cx.simulate_keystrokes("secondary-w");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 2);
        assert!(Rc::ptr_eq(&b.tabs[b.active].session, &original));
        assert_eq!(original.borrow().generation(), generation);
    });
}

#[gpui::test]
fn searching_for_an_experiment_focuses_it_without_switching_it_on(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec![START_URL.into()], cx);
    cx.simulate_keystrokes("secondary-t");
    submit(cx, ">recent tab switcher");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Flags);
        assert_eq!(b.workspace.experiments, Experiments::default());
    });
    cx.simulate_keystrokes("enter");
    browser.read_with(cx, |b, _| {
        assert!(b.workspace.experiments.tab_switcher);
        assert!(!b.workspace.experiments.compact_favorites);
        assert!(!b.workspace.experiments.hover_sidebar);
    });
}

#[gpui::test]
fn returning_from_flags_does_not_replace_the_original_opener(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    browser.update_in(cx, |b, w, cx| {
        let origin = b.tabs[b.active].id;
        b.open_settings(Section::Settings, w, cx);
        let settings = b.tabs[b.active].id;
        b.open_settings(Section::Flags, w, cx);
        assert_eq!(b.active_settings().unwrap().return_to, Some(settings));
        b.open_internal(Section::Storage, w, cx);
        assert_eq!(b.tabs[b.active].id, settings);
        assert_eq!(b.active_settings().unwrap().return_to, Some(origin));
        b.close_tab(b.active, w, cx);
        assert_eq!(b.tabs[b.active].id, origin);
    });
}

#[gpui::test]
fn explicit_launch_activates_the_first_saved_internal_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (browser, cx) = open_test_browser(vec!["verve://settings".into(), START_URL.into()], cx);
    let first = browser.update_in(cx, |b, w, cx| {
        b.workspace_file = Some(
            WorkspaceFile::open(dir.path(), b.wake_tx.clone())
                .unwrap()
                .0,
        );
        b.select_tab(1, w, cx);
        drop(b.workspace_file.take());
        b.tabs[0].id
    });
    let (restored, cx) = cx.add_window_view(|w, cx| {
        BrowserWindow::with_data_dir(
            vec!["verve://settings".into()],
            Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system()))),
            BrowserCookies::new(),
            async_channel::bounded(1).0,
            w,
            cx,
            Some(dir.path().to_owned()),
        )
    });
    cx.run_until_parked();
    restored.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.tabs[b.active].id, first);
        assert_eq!(b.workspace.current().selected, Some(first));
        assert!(b.tabs[b.active].hidden_since.is_none());
        assert!(!b.tabs[b.active].session.borrow().is_discarded());
        assert_eq!(b.active_settings().unwrap().return_to, None);
        assert!(b.active_settings().unwrap().site.is_none());
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn split_pages_route_clicks_and_keyboard_to_the_correct_document(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["verve://settings".into()], cx);
    cx.simulate_resize(size(px(1280.), px(800.)));
    browser.update_in(cx, |b, w, cx| {
        let settings = b.tabs[b.active].id;
        b.open_settings(Section::Flags, w, cx);
        let flags = b.tabs[b.active].id;
        b.split_with(flags, settings, false, w, cx);
        assert_eq!(b.active_settings().unwrap().section, Section::Settings);
    });
    cx.run_until_parked();
    let toggle = cx
        .debug_bounds("settings-Off-0")
        .expect("compact favorites");
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Flags);
        assert!(b.workspace.experiments.compact_favorites);
        assert!(!b.workspace.reduce_motion);
    });
    let title = cx
        .debug_bounds("settings-heading-0")
        .expect("general title");
    cx.simulate_click(title.center(), Modifiers::default());
    cx.simulate_keystrokes("secondary-l");
    cx.simulate_click(title.center(), Modifiers::default());
    cx.simulate_keystrokes("right");
    browser.read_with(cx, |b, _| {
        assert!(b.split_active());
        assert_eq!(b.active, 0);
        assert_eq!(b.active_settings().unwrap().section, Section::Protection);
        assert_eq!(b.tabs[1].settings.as_ref().unwrap().section, Section::Flags);
    });
}

#[gpui::test]
fn shield_uses_only_the_explicit_source_host_in_the_current_space(cx: &mut TestAppContext) {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!(
        "http://{}/article?q=private#part",
        server.local_addr().unwrap()
    );
    let (browser, cx) = open_test_browser(vec![address, START_URL.into()], cx);
    browser.update_in(cx, |b, w, cx| {
        let origin = b.tabs[b.active].id;
        b.open_settings(Section::Protection, w, cx);
        let settings = b.tabs[b.active].id;
        assert_eq!(
            b.active_settings().unwrap().site.as_deref(),
            Some("127.0.0.1")
        );
        assert!(
            b.settings_rows(b.active, Section::Protection)
                .iter()
                .any(|row| {
                    row.controls
                        .iter()
                        .any(|c| c.action == Some(Action::Rule(Change::Pause("127.0.0.1".into()))))
                })
        );
        assert_eq!(
            b.tabs[b.active].saved().unwrap().url,
            "verve://settings/protection"
        );
        b.select_tab(1, w, cx);
        b.open_settings(Section::Protection, w, cx);
        assert_eq!(b.tabs[b.active].id, settings);
        assert_eq!(b.active_settings().unwrap().site, None);
        b.select_tab(b.tab_index(origin).unwrap(), w, cx);
        b.open_settings(Section::Protection, w, cx);
        b.favorite_tab(settings, cx);
        let work = b
            .workspace
            .create_space("Work".into(), Some(b.active_profile()));
        b.switch_space(work, w, cx);
        let page = b.tabs[b.tab_index(settings).unwrap()]
            .settings
            .as_ref()
            .unwrap();
        assert_eq!(page.site, None);
        assert_eq!(page.return_to, None);
    });
}

#[gpui::test]
fn address_bar_crosses_native_document_boundaries_in_both_directions(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.simulate_keystrokes(LOCATION);
    submit(cx, "VERVE://SETTINGS/storage/");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 1);
        assert_eq!(b.active_settings().unwrap().section, Section::Storage);
    });
    cx.simulate_keystrokes("secondary-shift-c");
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("verve://settings/storage")
    );
    cx.simulate_keystrokes(BACK);
    browser.read_with(cx, |b, _| {
        assert!(b.active_settings().is_none());
        assert_eq!(b.tabs[b.active].session.borrow().url(), "about:blank");
    });
    cx.simulate_keystrokes(FORWARD);
    cx.simulate_keystrokes("left");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Extensions)
    });
    cx.simulate_keystrokes("secondary-l");
    submit(cx, "about:blank");
    browser.read_with(cx, |b, _| assert!(b.active_settings().is_none()));
}

#[gpui::test]
fn flags_and_general_preferences_persist_but_reset_only_changes_experiments(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (browser, cx) = open_saved_settings(dir.path(), Section::Settings, cx);
    cx.simulate_keystrokes("down down enter");
    browser.update_in(cx, |b, w, cx| {
        assert_eq!(b.workspace.search_engine, SearchEngine::Google);
        let (rows, _) = b.results(Mode::Search, "rust browser");
        assert!(rows[0].detail.contains("Google"));
        b.settings_action(Action::Expiry(Expiry::ThirtyDays), w, cx);
        b.settings_action(Action::Motion, w, cx);
        b.settings_action(Action::PinnedPeek, w, cx);
        b.settings_action(Action::ShiftPeek, w, cx);
        b.open_settings(Section::Flags, w, cx);
    });
    cx.simulate_keystrokes("down enter down enter down enter");
    browser.update_in(cx, |b, _, _| {
        assert_eq!(
            b.workspace.experiments,
            Experiments {
                compact_favorites: true,
                tab_switcher: true,
                hover_sidebar: true
            }
        );
        drop(b.workspace_file.take());
    });
    let saved = WorkspaceFile::read(dir.path()).unwrap();
    assert_eq!(
        saved
            .tabs
            .iter()
            .filter(|t| t.url == "verve://flag")
            .count(),
        1
    );
    assert_eq!(saved.workspace.search_engine, SearchEngine::Google);
    assert_eq!(saved.workspace.archive_after, Expiry::ThirtyDays);
    assert!(
        saved.workspace.reduce_motion
            && !saved.workspace.previews.shift_click
            && !saved.workspace.previews.pinned_links
    );
    assert!(saved.workspace.experiments.tab_switcher);
    let (restored, cx) = cx.add_window_view(|w, cx| {
        BrowserWindow::with_data_dir(
            vec![],
            Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system()))),
            BrowserCookies::new(),
            async_channel::bounded(1).0,
            w,
            cx,
            Some(dir.path().to_owned()),
        )
    });
    cx.run_until_parked();
    restored.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Flags);
        assert!(b.workspace.experiments.hover_sidebar);
    });
    cx.simulate_keystrokes("up enter");
    restored.update_in(cx, |b, _, _| drop(b.workspace_file.take()));
    let reset = WorkspaceFile::read(dir.path()).unwrap();
    assert_eq!(reset.workspace.experiments, Experiments::default());
    assert_eq!(reset.workspace.search_engine, saved.workspace.search_engine);
    assert_eq!(reset.workspace.previews, saved.workspace.previews);
    assert_eq!(reset.workspace.archive_after, saved.workspace.archive_after);
}

#[gpui::test]
fn profile_and_space_are_both_part_of_tab_reuse(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec![START_URL.into()], cx);
    browser.update_in(cx, |b, w, cx| {
        let first_space = b.workspace.active;
        let profile = b.active_profile();
        b.open_settings(Section::Protection, w, cx);
        let first = b.tabs[b.active].id;
        let work = b.workspace.create_space("Work".into(), Some(profile));
        b.switch_space(work, w, cx);
        b.open_settings(Section::Settings, w, cx);
        let second = b.tabs[b.active].id;
        assert_ne!(second, first);
        let other = b.workspace.create_profile("Other".into());
        b.switch_profile(other, w, cx);
        b.open_settings(Section::Protection, w, cx);
        assert_ne!(b.tabs[b.active].id, second);
        assert_eq!(b.tabs[b.active].profile, other);
        b.switch_space(first_space, w, cx);
        b.open_settings(Section::Settings, w, cx);
        assert_eq!(b.tabs[b.active].id, first);
    });
}

#[gpui::test]
fn picker_cannot_apply_to_a_different_settings_document(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let pack = dir.path().join("rules.txt");
    fs::write(&pack, "||tracking.test^").unwrap();
    let (browser, cx) = open_saved_settings(dir.path(), Section::Extensions, cx);
    cx.simulate_keystrokes("tab enter");
    browser.update_in(cx, |b, w, cx| {
        assert!(b.settings.busy());
        b.reload_or_stop(w, cx);
    });
    cx.simulate_path_prompt_response(|_| Some(vec![pack]));
    cx.run_until_parked();
    browser.read_with(cx, |b, _| {
        assert!(!b.settings.busy());
        assert!(b.protections[&b.active_profile()].plugins.is_empty());
    });
}
