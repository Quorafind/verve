use gpui::{
    MouseButton, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, VisualTestContext, point,
    px,
};

use super::*;

fn open_test_browser(
    urls: Vec<String>,
    cx: &mut TestAppContext,
) -> (Entity<BrowserWindow>, &mut VisualTestContext) {
    let (wake_tx, _wake_rx) = async_channel::bounded::<()>(16);
    let cookies = BrowserCookies::new();
    cx.add_window_view(|window, cx| {
        let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
        BrowserWindow::new(urls, measurer, cookies, wake_tx, window, cx)
    })
}

#[gpui::test]
fn mouse_move_click_wheel_keys_and_tabs_do_not_panic(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();
    window.update_in(cx, |view, window, cx| view.pump(window, cx));

    // 1. Move, click, release, and scroll inside the embedded webview (below 92px chrome).
    let in_page = point(px(300.), px(260.));
    cx.simulate_mouse_move(in_page, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(in_page, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(in_page, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_event(ScrollEvent {
        position: in_page,
        delta: ScrollDelta::Lines(point(0., -3.)),
        modifiers: gpui::Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });

    // 2. Typing while the page has focus routes through `DomView::on_keys`.
    cx.simulate_keystrokes("a");

    // 3. Click the address bar, type a URL, and cancel with Escape.
    let in_addr = point(px(360.), px(56.));
    cx.simulate_mouse_down(in_addr, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(in_addr, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_keystrokes("example.com");
    cx.simulate_keystrokes("escape");

    // 4. Open a second tab, switch between tabs, and close the extra tab.
    cx.simulate_keystrokes("ctrl-t");
    let count = window.read_with(cx, |view, _| view.tabs.len());
    assert_eq!(count, 2);
    cx.simulate_keystrokes("ctrl-1");
    assert_eq!(window.read_with(cx, |view, _| view.active), 0);
    cx.simulate_keystrokes("ctrl-2");
    assert_eq!(window.read_with(cx, |view, _| view.active), 1);
    cx.simulate_keystrokes("ctrl-tab");
    cx.simulate_keystrokes("ctrl-w");
    let count = window.read_with(cx, |view, _| view.tabs.len());
    assert_eq!(count, 1);
}

#[gpui::test]
fn a_discarded_background_tab_loads_again_when_selected(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();

    // A second tab sends the first to the background, where a policy without grace lets
    // its page go at the next pump.
    cx.simulate_keystrokes("ctrl-t");
    let generation = window.update_in(cx, |view, window, cx| {
        view.discard = Policy {
            live: 0,
            grace: Duration::ZERO,
            idle: Duration::ZERO,
        };
        view.pump(window, cx);
        let session = view.tabs[0].session.borrow();
        assert!(session.is_discarded(), "the background tab was discarded");
        assert!(
            !view.tabs[1].session.borrow().is_discarded(),
            "not the shown one"
        );
        session.generation()
    });

    // Selecting it again loads its page in a new generation.
    cx.simulate_keystrokes("ctrl-tab");
    window.read_with(cx, |view, _| {
        assert_eq!(view.active, 0);
        let session = view.tabs[0].session.borrow();
        assert!(!session.is_discarded());
        assert_eq!(session.generation(), generation + 1);
        assert_eq!(session.url(), START_URL);
    });
}

#[gpui::test]
fn closing_a_tab_lets_its_page_and_view_go(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-t");
    cx.run_until_parked();
    let (session, view) = window.read_with(cx, |browser, _| {
        let tab = &browser.tabs[1];
        (Rc::downgrade(&tab.session), tab.view.downgrade())
    });

    cx.simulate_keystrokes("ctrl-w");
    cx.run_until_parked();
    assert_eq!(window.read_with(cx, |browser, _| browser.tabs.len()), 1);
    assert!(
        view.upgrade().is_none(),
        "the closed tab's view is released"
    );
    assert!(
        session.upgrade().is_none(),
        "the closed tab's session, and with it its page, is dropped"
    );
}

#[gpui::test]
fn dom_fullscreen_hides_chrome_and_escape_exits(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();

    // Trigger requestFullscreen() inside the active page isolate.
    let session = window.read_with(cx, |browser, _| Rc::clone(&browser.tabs[0].session));
    let entered = session
        .borrow()
        .eval_blocking(
            "document.body.requestFullscreen(); String(document.fullscreenElement === document.body)"
                .to_owned(),
            Duration::from_secs(5),
        )
        .expect("eval fullscreen enter");
    assert_eq!(entered, "true");

    // Poll until the isolate delivers TabAction::FullscreenChanged(true).
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let is_fs = window.update_in(cx, |browser, window, cx| {
            browser.pump(window, cx);
            browser.dom_fullscreen
        });
        if is_fs {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        window.read_with(cx, |browser, _| browser.dom_fullscreen
            && browser.tabs[0].fullscreen),
        "browser window enters DOM fullscreen mode"
    );
    cx.run_until_parked();

    // Press Escape to exit fullscreen; both browser chrome and DOM state must clear.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(
        window.read_with(cx, |browser, _| !browser.dom_fullscreen
            && !browser.tabs[0].fullscreen),
        "Escape exits browser DOM fullscreen mode"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut cleared = false;
    while Instant::now() < deadline {
        let res = session
            .borrow()
            .eval_blocking(
                "String(document.fullscreenElement === null)".to_owned(),
                Duration::from_secs(5),
            )
            .expect("eval fullscreen exit");
        if res == "true" {
            cleared = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(cleared, "DOM fullscreenElement cleared after Escape");
}

#[gpui::test]
fn tab_strip_switching_and_closing_adjusts_active_index_correctly(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(
        vec![
            START_URL.to_owned(),
            "about:blank".to_owned(),
            "data:text/html,<title>Third</title>".to_owned(),
        ],
        cx,
    );
    cx.run_until_parked();

    window.update_in(cx, |browser, window, cx| {
        assert_eq!(browser.tabs.len(), 3);
        assert_eq!(browser.active, 0);
        assert!(browser.tabs[0].hidden_since.is_none());
        assert!(browser.tabs[1].hidden_since.is_some());
        assert!(browser.tabs[2].hidden_since.is_some());

        // Select middle tab (index 1); tab 0 becomes hidden, tab 1 becomes active.
        browser.select_tab(1, window, cx);
        assert_eq!(browser.active, 1);
        assert!(browser.tabs[0].hidden_since.is_some());
        assert!(browser.tabs[1].hidden_since.is_none());
        assert_eq!(browser.url_editor.text(), "about:blank");

        // Closing an earlier non-active tab (0) shifts active index down to keep the same tab active.
        let active_id = browser.tabs[1].session.borrow().id();
        browser.close_tab(0, window, cx);
        assert_eq!(browser.tabs.len(), 2);
        assert_eq!(browser.active, 0);
        assert_eq!(
            browser.tabs[browser.active].session.borrow().id(),
            active_id
        );

        // Select last tab (index 1) and close it; active clamps back to 0.
        browser.select_tab(1, window, cx);
        assert_eq!(browser.active, 1);
        browser.close_tab(1, window, cx);
        assert_eq!(browser.tabs.len(), 1);
        assert_eq!(browser.active, 0);
        assert_eq!(browser.tabs[0].session.borrow().id(), active_id);
    });
}

#[gpui::test]
fn active_tab_navigation_back_and_forward_updates_url_bar(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();

    window.update_in(cx, |browser, window, cx| {
        // On the start page, the address bar stays blank while the tab URL is `verve://start`.
        assert_eq!(browser.url_editor.text(), "");
        assert_eq!(browser.tabs[0].session.borrow().url(), START_URL);

        browser.navigate_active("about:blank", window, cx);
        assert_eq!(browser.url_editor.text(), "about:blank");
        assert!(browser.tabs[0].session.borrow().can_back());
        assert!(!browser.tabs[0].session.borrow().can_forward());

        browser.navigate_active("data:text/plain,hello", window, cx);
        assert_eq!(browser.url_editor.text(), "data:text/plain,hello");

        browser.go_back(window, cx);
        assert_eq!(browser.url_editor.text(), "about:blank");
        assert!(browser.tabs[0].session.borrow().can_back());
        assert!(browser.tabs[0].session.borrow().can_forward());

        browser.go_back(window, cx);
        assert_eq!(browser.url_editor.text(), "");
        assert_eq!(browser.tabs[0].session.borrow().url(), START_URL);
        assert!(!browser.tabs[0].session.borrow().can_back());

        browser.go_forward(window, cx);
        assert_eq!(browser.url_editor.text(), "about:blank");
    });
}
