use gpui::{ClipboardItem, TestAppContext};

use super::*;
use crate::app::commands::{Action, Mode, Name};
use crate::app::tests::open_test_browser;
use crate::workspace::WorkspaceFile;

#[gpui::test]
fn pinned_label_and_destination_survive_navigation_folders_and_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let id = browser.update_in(cx, |b, w, cx| {
        b.workspace_file = Some(
            WorkspaceFile::open(dir.path(), b.wake_tx.clone())
                .unwrap()
                .0,
        );
        let id = b.tabs[0].id;
        b.change_tier(id, Tier::Pinned(None), cx);
        b.prompt(Mode::Name(Name::Pinned(id)), w, cx);
        id
    });
    cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("  阅读清单  ".into())));
    cx.simulate_keystrokes("secondary-a secondary-v enter");
    cx.run_until_parked();
    let folder = browser.update_in(cx, |b, w, cx| {
        assert_eq!(b.pin_name(id), "阅读清单");
        b.navigate_active(START_URL, w, cx);
        let folder = b.workspace.create_folder("Research".into());
        b.change_tier(id, Tier::Pinned(Some(folder)), cx);
        assert_eq!(b.tabs[0].pin.as_ref().unwrap().url, "about:blank");
        b.run_action(Action::ReplacePin(id), "", w, cx);
        b.navigate_active("about:blank", w, cx);
        assert_eq!(b.pin_name(id), "阅读清单");
        // 普通网页的元数据按批写入。走真实关闭流程以触发最终保存。
        w.remove_window();
        folder
    });
    let closed = browser.downgrade();
    // 在 GPUI 更新周期内释放最后一个 Entity，确保析构及写线程收尾先于读档。
    cx.cx.update(|_| drop(browser));
    cx.run_until_parked();
    assert!(closed.upgrade().is_none());
    let saved = WorkspaceFile::read(dir.path()).unwrap();
    let tab = &saved.tabs[0];
    assert_eq!(tab.id, id);
    assert_eq!(tab.url, "about:blank");
    assert_eq!(tab.tier, Tier::Pinned(Some(folder)));
    let pin = tab.pin.as_ref().unwrap();
    assert_eq!(pin.url, START_URL);
    assert_eq!(pin.label.as_deref(), Some("阅读清单"));
    let (restored, cx) = cx.add_window_view(|w, cx| {
        BrowserWindow::with_data_dir(
            Vec::new(),
            Arc::new(verve_webview::GpuiMeasurer::new(Arc::clone(
                cx.text_system(),
            ))),
            crate::cookies::BrowserCookies::new(),
            async_channel::bounded(1).0,
            w,
            cx,
            Some(dir.path().to_owned()),
        )
    });
    restored.update_in(cx, |b, w, cx| {
        assert_eq!(b.pin_name(id), "阅读清单");
        assert_eq!(b.tabs[0].session.borrow().url(), "about:blank");
        b.run_action(Action::BackToPin(id), "", w, cx);
        assert_eq!(b.tabs[0].session.borrow().url(), START_URL);
        let before = b.tabs[0].session.borrow().generation();
        b.run_action(Action::BackToPin(id), "", w, cx);
        assert_eq!(b.tabs[0].session.borrow().generation(), before);
        b.run_action(Action::ResetTabName(id), "", w, cx);
        assert!(b.tabs[0].pin.as_ref().unwrap().label.is_none());
        b.change_tier(id, Tier::Today, cx);
        assert!(b.tabs[0].pin.is_none());
        assert!(b.tabs[0].saved().unwrap().pin.is_none());
    });
}

#[gpui::test]
fn temporary_navigation_keeps_the_saved_entry_but_never_the_temporary_document(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (browser, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    let (first, second) = browser.update_in(cx, |b, w, cx| {
        b.workspace_file = Some(
            WorkspaceFile::open(dir.path(), b.wake_tx.clone())
                .unwrap()
                .0,
        );
        let first = b.tabs[0].id;
        let second = b.tabs[1].id;
        b.change_tier(first, Tier::Pinned(None), cx);
        b.set_pin_name(first, Some("Project".into()), cx);
        b.navigate_active("data:text/html,<title>private-first</title>", w, cx);
        assert!(b.tabs[0].saved().is_none());
        b.split_with(first, second, false, w, cx);
        b.favorite_tab(second, cx);
        let Tier::Favorite(favorite) = b.tabs[1].tier else {
            panic!("favorite")
        };
        b.run_action(Action::Name(Name::Favorite(favorite)), "Shared", w, cx);
        b.navigate_active("data:text/html,<title>private-second</title>", w, cx);
        assert_eq!(
            b.tabs[1].display_title(&b.tabs[1].session.borrow(), &b.workspace),
            "Shared"
        );
        b.change_tier(second, Tier::Pinned(None), cx);
        assert!(b.tabs[1].session.borrow().url().starts_with("data:"));
        assert!(b.workspace.favorites.is_empty());
        drop(b.workspace_file.take());
        (first, second)
    });
    let raw = std::fs::read_to_string(dir.path().join("workspace.json")).unwrap();
    assert!(!raw.contains("private-") && !raw.contains("data:text"));
    let state = WorkspaceFile::read(dir.path()).unwrap();
    assert_eq!(state.tabs.len(), 2);
    assert_eq!(state.workspace.current().selected, Some(second));
    assert_eq!(state.workspace.current().split.panes.len(), 2);
    for (tab, id, url, label) in [
        (&state.tabs[0], first, START_URL, "Project"),
        (&state.tabs[1], second, "about:blank", "Shared"),
    ] {
        assert_eq!(tab.id, id);
        assert_eq!(tab.url, url);
        assert!(tab.title.is_empty());
        assert_eq!(tab.pin.as_ref().unwrap().label.as_deref(), Some(label));
    }
}

#[gpui::test]
fn stale_pin_actions_cannot_redirect_the_current_space(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec![START_URL.into()], cx);
    browser.update_in(cx, |b, w, cx| {
        let id = b.tabs[0].id;
        b.change_tier(id, Tier::Pinned(None), cx);
        b.navigate_active("about:blank", w, cx);
        let other = b
            .workspace
            .create_space("Other".into(), Some(b.active_profile()));
        b.switch_space(other, w, cx);
        let current = b.tabs[b.active].id;
        for action in [
            Action::ReplacePin(id),
            Action::Name(Name::Pinned(id)),
            Action::BackToPin(id),
        ] {
            b.run_action(action, "unrelated", w, cx);
        }
        assert_eq!(b.tabs[b.active].id, current);
        assert_eq!(b.tabs[0].session.borrow().url(), "about:blank");
        let pin = b.tabs[0].pin.as_ref().unwrap();
        assert_eq!(pin.url, START_URL);
        assert_eq!(pin.label, None);
    });
}
