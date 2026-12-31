use gpui::TestAppContext;
use verve_dom::CookieBackend;
use verve_page::PageInput;

use super::*;

fn identity(browser: &BrowserWindow) -> (u64, u64, [u8; 16]) {
    let id = browser.active_profile();
    let profile = browser
        .workspace
        .profiles
        .iter()
        .find(|p| p.id == id)
        .expect("active profile");
    (browser.workspace.active, id, profile.identity)
}

fn main(cx: &mut TestAppContext) -> Handle {
    cx.open_window(size(px(1100.), px(700.)), |window, cx| {
        let (tx, _) = async_channel::bounded(1);
        BrowserWindow::new(
            vec![START_URL.into()],
            Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system()))),
            BrowserCookies::new(),
            tx,
            window,
            cx,
        )
    })
}

fn pump(handle: Handle, cx: &mut TestAppContext) {
    handle
        .update(cx, |browser, window, cx| {
            assert!(
                browser.wake_tx.is_closed(),
                "native wake receiver is still attached"
            );
            browser.pump(window, cx);
        })
        .expect("pump window on test thread");
}

fn preview(cx: &mut TestAppContext) -> Handle {
    let handle = cx
        .windows()
        .into_iter()
        .filter_map(|w| w.downcast::<BrowserWindow>())
        .find(|w| {
            w.read_with(cx, |b, _| b.little.is_some())
                .expect("read window")
        })
        .expect("Little window");
    pump(handle, cx);
    handle
}

#[gpui::test]
fn shortcut_opens_a_separate_window_and_keep_returns_to_the_source(cx: &mut TestAppContext) {
    let main = main(cx);
    main.update(cx, |browser, _, _| {
        browser.cookies.set("https://example.org/", "mode=purple");
    })
    .expect("set source preference");
    cx.simulate_keystrokes(main.into(), "secondary-shift-n");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
    let little = preview(cx);
    let source = main
        .read_with(cx, |browser, _| {
            assert_eq!(browser.tabs.len(), 1);
            identity(browser)
        })
        .expect("main window is still open");
    little
        .update(cx, |browser, window, cx| {
            assert_eq!(identity(browser), source);
            assert_eq!(browser.cookies.get("https://example.org/"), "mode=purple");
            assert!(!browser.sidebar_open);
            assert!(browser.address_focus.is_focused(window));
            browser.navigate_active("about:blank", window, cx);
        })
        .expect("navigate preview");
    cx.simulate_keystrokes(little.into(), "secondary-shift-enter");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    main.read_with(cx, |browser, _| {
        assert_eq!(browser.tabs.len(), 2);
        assert_eq!(
            browser.tabs[browser.active].session.borrow().url(),
            "about:blank"
        );
    })
    .expect("URL promoted to main window");
}

#[gpui::test]
fn typed_preview_stays_open_after_transfer_and_close_only_removes_the_preview(
    cx: &mut TestAppContext,
) {
    let main = main(cx);
    main.update(cx, |browser, window, cx| {
        browser.open_little("about:blank".into(), window, cx);
    })
    .expect("open preview");
    cx.run_until_parked();
    let little = preview(cx);
    little
        .update(cx, |browser, window, cx| {
            browser.tabs[0]
                .session
                .borrow()
                .send_input(PageInput::Text("draft".into()));
            browser.keep_little(window, cx);
        })
        .expect("keep page with edits");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
    cx.simulate_keystrokes(little.into(), "secondary-w");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(
        main.read_with(cx, |browser, _| browser.tabs.len())
            .expect("main"),
        2
    );
}

#[gpui::test]
fn standalone_little_can_create_a_main_window(cx: &mut TestAppContext) {
    let (tx, rx) = async_channel::bounded(1);
    tx.try_send("about:blank".to_owned())
        .expect("cold URL event");
    cx.update(|cx| launch(vec![], false, None, rx, cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "no extra main window at startup");
    let little = preview(cx);
    let source = little
        .read_with(cx, |browser, _| identity(browser))
        .expect("cold profile");
    little
        .update(cx, |browser, window, cx| {
            browser.cookies.set("https://example.org/", "theme=light");
            browser.keep_little(window, cx);
        })
        .expect("open a new main window");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    let main = cx.read(main_window).expect("main");
    pump(main, cx);
    main.read_with(cx, |browser, _| {
        assert_eq!(identity(browser), source);
        assert_eq!(browser.cookies.get("https://example.org/"), "theme=light");
        assert_eq!(
            browser.tabs[browser.active].session.borrow().url(),
            "about:blank"
        );
    })
    .expect("source profile has been retained");
    tx.try_send("about:blank".to_owned())
        .expect("queue URL event");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
    preview(cx)
        .read_with(cx, |browser, _| {
            assert_eq!(browser.tabs[0].session.borrow().url(), "about:blank");
        })
        .expect("URL event reaches a Little window");
}

#[gpui::test]
fn a_background_space_change_does_not_redirect_keep_to_another_profile(cx: &mut TestAppContext) {
    let main = main(cx);
    let original = main
        .update(cx, |browser, window, cx| {
            browser.cookies.set("https://example.org/", "mode=personal");
            browser.open_little("about:blank".into(), window, cx);
            identity(browser)
        })
        .expect("open Little in personal profile");
    cx.run_until_parked();
    let little = preview(cx);
    main.update(cx, |browser, window, cx| {
        let second = browser.workspace.create_space("Work".into(), None);
        browser.switch_space(second, window, cx);
        assert_ne!(browser.active_profile(), original.1);
        assert!(browser.cookies.get("https://example.org/").is_empty());
    })
    .expect("switch main window to a different account");
    little
        .update(cx, BrowserWindow::keep_little)
        .expect("keep preview");
    cx.run_until_parked();
    main.read_with(cx, |browser, _| {
        assert_eq!(identity(browser), original);
        assert_eq!(browser.cookies.get("https://example.org/"), "mode=personal");
        assert_eq!(
            browser.tabs[browser.active].session.borrow().url(),
            "about:blank"
        );
    })
    .expect("destination is the original space and account");
}

#[gpui::test]
fn profile_number_collisions_do_not_steal_another_windows_preview(cx: &mut TestAppContext) {
    let unrelated = main(cx);
    let owner = main(cx);
    let first = unrelated
        .read_with(cx, |b, _| identity(b))
        .expect("other window");
    owner
        .update(cx, |browser, window, cx| {
            let second = identity(browser);
            assert_eq!(first.1, second.1);
            assert_ne!(first.2, second.2);
            browser.open_little("about:blank".into(), window, cx);
        })
        .expect("spawn from the second window");
    cx.run_until_parked();
    preview(cx)
        .update(cx, BrowserWindow::keep_little)
        .expect("keep");
    cx.run_until_parked();
    assert_eq!(owner.read_with(cx, |b, _| b.tabs.len()).expect("owner"), 2);
    assert_eq!(
        unrelated
            .read_with(cx, |b, _| b.tabs.len())
            .expect("unrelated"),
        1
    );
}

#[gpui::test]
fn rebinding_the_source_space_uses_only_a_space_with_the_original_account(cx: &mut TestAppContext) {
    let owner = main(cx);
    let (personal, shared) = owner
        .update(cx, |browser, window, cx| {
            let personal = identity(browser);
            let shared = browser
                .workspace
                .create_space("Shared".into(), Some(personal.1));
            browser.open_little("about:blank".into(), window, cx);
            (personal, shared)
        })
        .expect("spawn preview");
    cx.run_until_parked();
    owner
        .update(cx, |browser, window, cx| {
            let work = browser.workspace.create_profile("Work".into());
            browser.switch_profile(work, window, cx);
            assert_ne!(identity(browser).2, personal.2);
        })
        .expect("rebind space");
    preview(cx)
        .update(cx, BrowserWindow::keep_little)
        .expect("keep");
    cx.run_until_parked();
    owner
        .read_with(cx, |browser, _| {
            assert_eq!(identity(browser), (shared, personal.1, personal.2));
            assert_eq!(browser.tabs[browser.active].profile, personal.1);
            assert_eq!(
                browser.tabs[browser.active].session.borrow().url(),
                "about:blank"
            );
        })
        .expect("opened in the space still using the source profile");
}

#[gpui::test]
fn unbound_original_profile_does_not_fall_through_to_the_replacement(cx: &mut TestAppContext) {
    let owner = main(cx);
    owner
        .update(cx, |browser, window, cx| {
            browser.open_little("about:blank".into(), window, cx);
        })
        .expect("open preview");
    cx.run_until_parked();
    let replacement = owner
        .update(cx, |browser, window, cx| {
            let work = browser.workspace.create_profile("Work".into());
            browser.switch_profile(work, window, cx);
            (identity(browser), browser.tabs.len())
        })
        .expect("replace profile");
    preview(cx)
        .update(cx, BrowserWindow::keep_little)
        .expect("attempt to keep");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2, "the source preview is still open");
    owner
        .read_with(cx, |browser, _| {
            assert_eq!((identity(browser), browser.tabs.len()), replacement);
        })
        .expect("no tab in the replacement account");
}
