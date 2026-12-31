use gpui::{
    MouseButton, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, VisualTestContext, point,
    px,
};

use super::*;

#[cfg(debug_assertions)]
mod components;
mod paint;
mod pictures;
#[cfg(feature = "renderer-process")]
mod renderer_exit;
mod split_motion;
mod workspaces;

/// 后退、前进和定位地址栏。macOS 的 Option 组合键用于按词移动和输入符号。
pub(super) const BACK: &str = if cfg!(target_os = "macos") {
    "cmd-["
} else {
    "alt-left"
};
pub(super) const FORWARD: &str = if cfg!(target_os = "macos") {
    "cmd-]"
} else {
    "alt-right"
};
pub(super) const LOCATION: &str = if cfg!(target_os = "macos") {
    "cmd-l"
} else {
    "alt-d"
};

pub(super) fn open_test_browser(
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

#[cfg(feature = "devtools")]
fn wait_for_background_state(
    window: &Entity<BrowserWindow>,
    cx: &mut VisualTestContext,
    predicate: impl Fn(&TabSession) -> bool,
) {
    let session = window.read_with(cx, |browser, _| Rc::clone(&browser.tabs[1].session));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        session
            .borrow()
            .with_guest_blocking(|_| (), Duration::from_secs(1))
            .expect("page barrier completes");
        window.update_in(cx, |browser, window, cx| browser.pump(window, cx));
        if predicate(&session.borrow()) {
            return;
        }
        std::thread::yield_now();
    }
    panic!("background tab did not reach the expected state");
}

#[cfg(feature = "devtools")]
#[gpui::test]
fn control_freeze_and_resume_validate_and_confirm_requests(cx: &mut TestAppContext) {
    use crate::ctl::ControlCommand;

    let (window, cx) = open_test_browser(vec![START_URL.to_owned(), "about:blank".to_owned()], cx);
    cx.run_until_parked();
    wait_for_background_state(&window, cx, |session| {
        session.can_toggle_background_freeze()
    });

    window.update_in(cx, |browser, window, cx| {
        for command in [ControlCommand::Freeze(0), ControlCommand::Resume(0)] {
            let (reply, changed) = browser.exec_control_command(command, window, cx);
            assert!(!changed);
            assert!(reply.contains("foreground"), "{reply}");
        }
        for command in [ControlCommand::Freeze(2), ControlCommand::Resume(2)] {
            let (reply, changed) = browser.exec_control_command(command, window, cx);
            assert!(!changed);
            assert!(reply.contains("out of range"), "{reply}");
        }
        let (reply, changed) = browser.exec_control_command(ControlCommand::Resume(1), window, cx);
        assert!(!changed);
        assert!(reply.starts_with("ERR"), "{reply}");

        let (reply, changed) = browser.exec_control_command(ControlCommand::Freeze(1), window, cx);
        assert!(changed);
        assert!(reply.contains("queued"), "{reply}");
        assert!(!browser.tabs[1].session.borrow().can_schedule_auto_discard());
        for command in [ControlCommand::Freeze(1), ControlCommand::Resume(1)] {
            let (reply, changed) = browser.exec_control_command(command, window, cx);
            assert!(!changed);
            assert!(reply.contains("pending"), "{reply}");
        }
    });
    wait_for_background_state(&window, cx, |session| {
        session.is_frozen() && session.can_toggle_background_freeze()
    });
    window.update_in(cx, |browser, window, cx| {
        assert!(!browser.tabs[1].session.borrow().can_schedule_auto_discard());
        let (reply, changed) = browser.exec_control_command(ControlCommand::Resume(1), window, cx);
        assert!(changed);
        assert!(reply.contains("queued"), "{reply}");
    });
    wait_for_background_state(&window, cx, |session| {
        !session.is_frozen() && session.can_toggle_background_freeze()
    });
    window.read_with(cx, |browser, _| {
        assert!(
            !browser.tabs[1].session.borrow().can_schedule_auto_discard(),
            "a manually resumed background tab remains held"
        );
    });
}

#[cfg(feature = "devtools")]
#[gpui::test]
fn control_freeze_protects_automatically_frozen_tabs_and_rejects_discarded(
    cx: &mut TestAppContext,
) {
    use crate::ctl::ControlCommand;

    let (window, cx) = open_test_browser(vec![START_URL.to_owned(), "about:blank".to_owned()], cx);
    cx.run_until_parked();
    wait_for_background_state(&window, cx, |session| {
        session.can_toggle_background_freeze()
    });
    window.update_in(cx, |browser, _, _| {
        assert!(browser.tabs[1].session.borrow_mut().request_early_freeze());
    });
    wait_for_background_state(&window, cx, |session| {
        session.is_frozen() && session.can_discard_automatically()
    });
    window.update_in(cx, |browser, window, cx| {
        let (reply, changed) = browser.exec_control_command(ControlCommand::Freeze(1), window, cx);
        assert!(changed);
        assert!(reply.contains("queued"), "{reply}");
    });
    wait_for_background_state(&window, cx, |session| {
        session.is_frozen()
            && session.can_toggle_background_freeze()
            && !session.can_schedule_auto_discard()
    });
    window.update_in(cx, |browser, window, cx| {
        assert!(browser.tabs[1].session.borrow_mut().discard());
        for command in [ControlCommand::Freeze(1), ControlCommand::Resume(1)] {
            let (reply, changed) = browser.exec_control_command(command, window, cx);
            assert!(!changed);
            assert!(reply.contains("discarded"), "{reply}");
        }
    });
}

#[gpui::test]
fn mouse_move_click_wheel_keys_and_tabs_do_not_panic(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();
    window.update_in(cx, |view, window, cx| view.pump(window, cx));

    // 1. Move, click, release, and scroll inside the framed web canvas (right of 244px sidebar).
    let in_page = point(px(360.), px(260.));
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

    // 3. Click the sidebar address bar, type a URL, and cancel with Escape.
    #[cfg(target_os = "macos")]
    let addr_y = 82.;
    #[cfg(not(target_os = "macos"))]
    let addr_y = 54.;
    let in_addr = point(px(120.), px(addr_y));
    cx.simulate_mouse_down(in_addr, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(in_addr, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_keystrokes("example.com");
    cx.simulate_keystrokes("escape");

    // 4. Open a second tab, switch between tabs, and close the extra tab.
    cx.simulate_keystrokes("secondary-t");
    assert_eq!(window.read_with(cx, |view, _| view.tabs.len()), 1);
    cx.simulate_keystrokes("enter");
    let count = window.read_with(cx, |view, _| view.tabs.len());
    assert_eq!(count, 2);
    cx.simulate_keystrokes("secondary-1");
    assert_eq!(window.read_with(cx, |view, _| view.active), 0);
    cx.simulate_keystrokes("secondary-2");
    assert_eq!(window.read_with(cx, |view, _| view.active), 1);
    cx.simulate_keystrokes("ctrl-tab");
    cx.simulate_keystrokes("secondary-w");
    let count = window.read_with(cx, |view, _| view.tabs.len());
    assert_eq!(count, 1);
}

#[gpui::test]
fn a_discarded_background_tab_loads_again_when_selected(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();

    cx.simulate_keystrokes("secondary-t enter");
    let (session, generation) = window.update_in(cx, |view, window, cx| {
        view.discard = Policy {
            live: 0,
            grace: Duration::ZERO,
            idle: Duration::ZERO,
        };
        view.pump(window, cx);
        let session = Rc::clone(&view.tabs[0].session);
        let generation = session.borrow().generation();
        assert!(
            !session.borrow().is_discarded(),
            "freeze must be confirmed first"
        );
        assert!(
            !view.tabs[1].session.borrow().is_discarded(),
            "not the shown one"
        );
        (session, generation)
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session.borrow().is_discarded() && Instant::now() < deadline {
        session
            .borrow()
            .with_guest_blocking(|_| (), Duration::from_secs(1))
            .expect("page barrier completes");
        window.update_in(cx, |view, window, cx| view.pump(window, cx));
        std::thread::yield_now();
    }
    assert!(
        session.borrow().is_discarded(),
        "confirmed background tab is discarded"
    );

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
    cx.simulate_keystrokes("secondary-t enter");
    cx.run_until_parked();
    let (session, view) = window.read_with(cx, |browser, _| {
        let tab = &browser.tabs[1];
        (Rc::downgrade(&tab.session), tab.view.downgrade())
    });

    cx.simulate_keystrokes("secondary-w");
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

#[gpui::test]
fn chrome_svg_icons_render_through_gpui_pipeline(cx: &mut TestAppContext) {
    use crate::ui::icons::{ChromeIcon, render_hover_icon, render_icon};

    struct AllChromeIconsView;

    impl gpui::Render for AllChromeIconsView {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let mut row = gpui::div()
                .id("all-chrome-icons")
                .group("all-chrome-icons")
                .flex()
                .flex_row()
                .gap(px(4.));
            for icon in ChromeIcon::ALL {
                row = row
                    .child(render_icon(icon, 16., 0x0023_252c))
                    .child(render_hover_icon(
                        icon,
                        14.,
                        0x0076_7983,
                        "all-chrome-icons",
                        0x00ff_ffff,
                    ));
            }
            row
        }
    }

    let (_, icon_cx) = cx.add_window_view(|_window, _cx| AllChromeIconsView);
    icon_cx.run_until_parked();

    let (window, browser_cx) =
        open_test_browser(vec![START_URL.to_owned(), "about:blank".to_owned()], cx);
    browser_cx.run_until_parked();
    #[cfg(feature = "devtools")]
    window.update_in(browser_cx, |browser, _window, cx| {
        browser.devtools.state.open = true;
        cx.notify();
    });
    browser_cx.run_until_parked();
    assert_eq!(
        window.read_with(browser_cx, |browser, _| browser.tabs.len()),
        2
    );
}

#[gpui::test]
fn tab_drag_reorder_updates_tab_order_and_tracks_active_tab(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(
        vec![
            START_URL.to_owned(),
            "about:blank".to_owned(),
            "data:text/html,<title>Third</title>".to_owned(),
            "data:text/html,<title>Fourth</title>".to_owned(),
        ],
        cx,
    );
    cx.run_until_parked();

    let tab_ids = |browser: &BrowserWindow| -> Vec<u64> {
        browser
            .tabs
            .iter()
            .map(|t| t.session.borrow().id())
            .collect()
    };
    let initial = window.read_with(cx, |browser, _| tab_ids(browser));
    assert_eq!(initial.len(), 4);

    window.update_in(cx, |browser, window, cx| {
        assert_eq!(browser.active, 0);
        // No-op drops onto the same tab's own leading/trailing slots.
        assert!(!browser.move_tab_to_slot(0, 0, window, cx));
        assert!(!browser.move_tab_to_slot(0, 1, window, cx));

        // Move active tab (0) past index 2 -> becomes index 2.
        assert!(browser.move_tab_to_slot(0, 3, window, cx));
        assert_eq!(
            tab_ids(browser),
            vec![initial[1], initial[2], initial[0], initial[3]]
        );
        assert_eq!(browser.active, 2);

        // Move tab from before active (0) to tail (slot 4) -> active shifts left to 1.
        assert!(browser.move_tab_to_slot(0, 4, window, cx));
        assert_eq!(
            tab_ids(browser),
            vec![initial[2], initial[0], initial[3], initial[1]]
        );
        assert_eq!(browser.active, 1);

        // Move tab from after active (3) to top (slot 0) -> active shifts right to 2.
        assert!(browser.move_tab_to_slot(3, 0, window, cx));
        assert_eq!(
            tab_ids(browser),
            vec![initial[1], initial[2], initial[0], initial[3]]
        );
        assert_eq!(browser.active, 2);
    });
    cx.run_until_parked();

    // 使用列表本次布局的真实坐标，不依赖标题栏、地址框和平台边距。
    let (start, mid, end) = window.read_with(cx, |browser, _| {
        let scroll = browser.sidebar_scroll[0].0.borrow();
        let origin = scroll.base_handle.bounds().origin + scroll.base_handle.offset();
        let height = scroll
            .last_item_size
            .expect("sidebar layout")
            .contents
            .height
            / browser.sidebar_rows().len() as f32;
        let position = |row: f32| origin + point(px(80.), height * row);
        (position(3.5), position(4.5), position(5.75))
    });
    #[cfg(debug_assertions)]
    {
        assert!(
            cx.debug_bounds("tab-0")
                .expect("first tab")
                .contains(&start)
        );
        assert!(cx.debug_bounds("tab-2").expect("last tab").contains(&end));
    }
    let before_drag = window.read_with(cx, |browser, _| tab_ids(browser));

    cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(mid, Some(MouseButton::Left), gpui::Modifiers::default());
    cx.simulate_mouse_move(end, Some(MouseButton::Left), gpui::Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::default());
    cx.run_until_parked();

    let after_drag = window.read_with(cx, |browser, _| tab_ids(browser));
    assert_eq!(
        after_drag[2], before_drag[0],
        "dragging tab 0 to the lower half of tab 2 must reorder via GPUI drag-and-drop: before={before_drag:?} after={after_drag:?}"
    );
}

#[gpui::test]
fn sidebar_toggle_and_resize_update_expected_viewport(cx: &mut TestAppContext) {
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();

    let (open_w, init_sidebar_w) = window.update_in(cx, |browser, window, _cx| {
        assert!(browser.sidebar_open);
        assert!((browser.sidebar_width - DEFAULT_SIDEBAR_WIDTH).abs() < 0.1);
        (browser.expected_viewport(window).0, browser.sidebar_width)
    });

    // Ctrl+S collapses the sidebar and widens the framed canvas viewport by sidebar_width.
    cx.simulate_keystrokes("secondary-s");
    cx.run_until_parked();
    let collapsed_w = window.update_in(cx, |browser, window, _cx| {
        assert!(!browser.sidebar_open);
        browser.expected_viewport(window).0
    });
    assert!(
        ((collapsed_w - open_w) - init_sidebar_w).abs() < 0.5,
        "collapsing sidebar must widen viewport by sidebar_width ({init_sidebar_w}): open={open_w} collapsed={collapsed_w}"
    );

    // Ctrl+S expands the sidebar back; width clamping updates the viewport accordingly.
    cx.simulate_keystrokes("secondary-s");
    cx.run_until_parked();
    window.update_in(cx, |browser, window, cx| {
        assert!(browser.sidebar_open);
        browser.set_sidebar_width(80., window, cx);
        assert!((browser.sidebar_width - MIN_SIDEBAR_WIDTH).abs() < 0.1);
        let min_vp_w = browser.expected_viewport(window).0;

        browser.set_sidebar_width(600., window, cx);
        assert!((browser.sidebar_width - MAX_SIDEBAR_WIDTH).abs() < 0.1);
        let max_vp_w = browser.expected_viewport(window).0;

        let expected_delta = MAX_SIDEBAR_WIDTH - MIN_SIDEBAR_WIDTH;
        assert!(
            ((min_vp_w - max_vp_w) - expected_delta).abs() < 0.5,
            "resizing sidebar from min to max must shrink viewport by {expected_delta}: min_vp_w={min_vp_w} max_vp_w={max_vp_w}"
        );
    });
}

#[gpui::test]
fn the_address_bar_selects_with_the_mouse_and_accepts_an_input_method(cx: &mut TestAppContext) {
    use crate::ui::address_bar::Address;
    use crate::ui::line_input;
    use gpui::{InputHandler, Modifiers, MouseMoveEvent};

    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.simulate_resize(gpui::size(px(1250.), px(820.)));
    cx.simulate_keystrokes("secondary-l");
    cx.simulate_input("wide.example");
    cx.run_until_parked();
    let bar = cx.debug_bounds("component-address").expect("address bar");
    let left = point(bar.left() + px(4.), bar.center().y);
    let right = point(bar.right() - px(40.), bar.center().y);
    let line = |window: &gpui::Entity<BrowserWindow>, cx: &VisualTestContext| {
        window.read_with(cx, |b, _| {
            let draft = b.url_editor.line().draft();
            (draft.caret(), draft.selected_text().to_owned())
        })
    };
    cx.simulate_click(right, Modifiers::default());
    assert_eq!(line(&window, cx), (12, String::new()));
    // 从末尾拖到输入框左侧之外。
    cx.simulate_mouse_down(right, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_event(MouseMoveEvent {
        position: left,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::default(),
    });
    cx.simulate_mouse_up(left, MouseButton::Left, Modifiers::default());
    assert_eq!(line(&window, cx), (0, "wide.example".into()));

    let focus = window.read_with(cx, |b, _| b.address_focus.clone());
    let mut input = line_input::handler(&window, Address, &focus);
    cx.update(|w, cx| {
        input.replace_and_mark_text_in_range(None, "ni hao", None, w, cx);
        assert_eq!(input.marked_text_range(w, cx), Some(0..6));
        input.replace_text_in_range(None, "你好", w, cx);
    });
    assert_eq!(line(&window, cx), ("你好".len(), String::new()));
}
