//! 用同一张本地文档验证原生窗口的选取、恢复、保存及脚本许可。

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{ClipboardItem, Modifiers, TestAppContext, point, px};

use super::*;
use crate::app::tests::open_test_browser;
use crate::page_guest::WebPageGuest;

const WAIT: Duration = Duration::from_secs(3);

#[gpui::test]
fn a_picker_click_previews_only_and_escape_reverses_the_change(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    session
        .borrow()
        .with_guest_blocking(WebPageGuest::load_boost_fixture, WAIT)
        .expect("load");
    let deadline = Instant::now() + WAIT;
    loop {
        browser.update_in(cx, |b, win, cx| b.pump(win, cx));
        cx.run_until_parked();
        let ready = browser.read_with(cx, |b, cx| {
            let read = b.tabs[b.active].view.read(cx).read_handle();
            let snapshot = read.snapshot()?;
            let element = snapshot.dom.query(snapshot.dom.document, "#ad")?;
            if read.hit_test(50., 50.) != Some(element) || session.borrow().is_loading() {
                return None;
            }
            Some(())
        });
        if ready.is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture did not reach the window"
        );
        std::thread::yield_now();
    }
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        b.boost_action(Action::Section(Section::Picker), win, cx);
    });
    cx.run_until_parked();
    let at = browser.read_with(cx, |b, cx| {
        let read = b.tabs[b.active].view.read(cx).read_handle();
        assert!(read.pointer_blocked(), "picker did not capture the page");
        assert_eq!(
            read.snapshot().unwrap().url.as_str(),
            "https://boost.test/read"
        );
        let [left, top] = read.window_origin();
        point(px(left + 50.), px(top + 50.))
    });
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.simulate_click(at, Modifiers::default());
    browser.read_with(cx, |b, _| {
        let edit = b
            .boost_panel
            .edit
            .as_ref()
            .expect("picker closed unexpectedly");
        assert_eq!(edit.model.draft().hidden, ["#ad"], "picker click at {at:?}");
        assert!(edit.model.previewed());
    });
    let status = || {
        session
            .borrow()
            .eval_blocking(
                "getComputedStyle(document.getElementById('ad')).display + '/' + window.clicks"
                    .into(),
                WAIT,
            )
            .expect("read style and click count")
    };
    assert_eq!(status(), "none/0");
    cx.simulate_keystrokes("escape");
    assert_eq!(status(), "block/0");
    browser.read_with(cx, |b, _| assert!(!b.boosts_open()));
}

#[gpui::test]
fn multiline_edits_run_only_after_explicit_approval(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    session
        .borrow()
        .with_guest_blocking(WebPageGuest::load_boost_fixture, WAIT)
        .expect("load");
    let deadline = Instant::now() + WAIT;
    loop {
        browser.update_in(cx, |b, win, cx| b.pump(win, cx));
        if session.borrow().url() == "https://boost.test/read" && !session.borrow().is_loading() {
            break;
        }
        assert!(Instant::now() < deadline, "fixture not committed");
        std::thread::yield_now();
    }
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        cx.write_to_clipboard(ClipboardItem::new_string(
            "// 自定义\nwindow.count = (window.count || 0) + 1".into(),
        ));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-tab ctrl-v");
    browser.update_in(cx, |b, win, cx| b.boost_action(Action::RunScript, win, cx));
    cx.simulate_keystrokes("ctrl-s");
    let count = || {
        session
            .borrow()
            .eval_blocking("window.count || 0".into(), WAIT)
            .expect("script counter")
    };
    assert_eq!(count(), "0");
    browser.update_in(cx, |b, win, cx| {
        assert!(
            b.boost_panel
                .edit
                .as_ref()
                .is_some_and(|edit| edit.model.section() == Section::Confirm)
        );
        b.boost_action(Action::Trust, win, cx);
        assert!(!b.boosts_open());
    });
    assert_eq!(count(), "1");
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        b.boost_action(Action::Font(Typeface::Serif), win, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab g enter");
    browser.read_with(cx, |b, _| {
        assert!(
            b.boost_panel
                .edit
                .as_ref()
                .is_some_and(|e| e.model.section() == Section::Custom(Field::Background))
        );
    });
    cx.simulate_keystrokes("ctrl-a a 3 f enter ctrl-s");
    browser.read_with(cx, |b, _| {
        let rule = b
            .workspace
            .boosts
            .rule(b.tabs[b.active].profile, "https://boost.test")
            .expect("saved");
        assert_eq!(rule.colors()[0], Some(0xaa33ff));
        assert_eq!(rule.font, Typeface::Serif);
    });
    assert_eq!(count(), "1");
}
