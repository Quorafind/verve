//! 原生窗口中的按键、焦点与查找会话。

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{Entity, InputHandler as _, TestAppContext, VisualTestContext};

use super::*;
use crate::app::boosts::interaction::ready_fixture;
use crate::app::tests::open_test_browser;

/// 等页面返回计数。
fn wait_for(browser: &Entity<BrowserWindow>, cx: &mut VisualTestContext, count: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        browser.update_in(cx, |b, win, cx| b.pump(win, cx));
        cx.run_until_parked();
        let shown = browser.read_with(cx, |b, _| {
            b.find.bar.count(&b.tabs[b.active].session.borrow())
        });
        if shown == count {
            return;
        }
        assert!(Instant::now() < deadline, "{shown:?} instead of {count:?}");
        std::thread::yield_now();
    }
}

#[gpui::test]
fn typing_stepping_and_closing_move_focus_between_the_bar_and_the_page(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    ready_fixture(&browser, &session, cx);
    let typing = |browser: &Entity<BrowserWindow>, cx: &mut VisualTestContext| {
        browser.update_in(cx, |b, win, _| b.find.focus.is_focused(win))
    };

    browser.update_in(cx, |b, win, cx| b.run_action(Action::Find, "", win, cx));
    cx.run_until_parked();
    assert!(typing(&browser, cx));
    // 页面文字是“Hide me”。
    cx.simulate_keystrokes("e");
    wait_for(&browser, cx, "1 of 2");
    cx.simulate_keystrokes("enter");
    wait_for(&browser, cx, "2 of 2");
    cx.simulate_keystrokes("enter");
    wait_for(&browser, cx, "1 of 2");
    cx.simulate_keystrokes("shift-enter");
    wait_for(&browser, cx, "2 of 2");
    cx.simulate_keystrokes("backspace");
    wait_for(&browser, cx, "");

    cx.simulate_keystrokes("z z q escape");
    cx.run_until_parked();
    assert!(!typing(&browser, cx));
    browser.read_with(cx, |b, _| {
        assert!(!b.find.bar.is_open());
        assert_eq!(b.find.bar.query(), "zzq");
    });
    assert!(session.borrow().found().is_none());

    // 重新打开时选中上次的内容，键入即替换。编辑键与地址栏一致。
    cx.simulate_keystrokes("secondary-f");
    cx.run_until_parked();
    cx.simulate_keystrokes("m e");
    wait_for(&browser, cx, "1 of 1");
    cx.simulate_keystrokes("secondary-z secondary-z");
    browser.read_with(cx, |b, _| assert_eq!(b.find.bar.query(), "zzq"));
    // 撤销也恢复了选区，新文字替换整段。拼写确认之前不查找。
    let focus = browser.read_with(cx, |b, _| b.find.focus.clone());
    let mut input = line_input::handler(&browser, Query, &focus);
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "hz", None, window, cx);
        assert_eq!(browser.read(cx).find.bar.query(), "zzq");
        input.replace_text_in_range(None, "hz", window, cx);
        assert_eq!(browser.read(cx).find.bar.query(), "hz");
    });
    cx.simulate_keystrokes("escape");

    // 沿用上次的内容，离开标签后关闭。
    browser.update_in(cx, |b, win, cx| {
        b.run_action(Action::FindNext(true), "", win, cx)
    });
    wait_for(&browser, cx, "No results");
    assert!(!typing(&browser, cx));
    browser.update_in(cx, |b, win, cx| {
        b.open_tab("about:blank".into(), true, win, cx);
        b.pump(win, cx);
        assert!(!b.find.bar.is_open());
    });
    assert!(session.borrow().found().is_none());
}
