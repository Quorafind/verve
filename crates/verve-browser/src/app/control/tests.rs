use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext};
use serde_json::Value;

use super::*;
use crate::app::tests::open_test_browser;
use crate::ctl::parse_command;

// 复用正式请求队列和后台执行器，不启动网络服务，也不触碰真实用户数据。
fn request(browser: &Entity<BrowserWindow>, cx: &mut VisualTestContext, command: &str) -> String {
    let result = enqueue(browser, cx, command);
    wait_reply(cx, command, result)
}

fn enqueue(
    browser: &Entity<BrowserWindow>,
    cx: &mut VisualTestContext,
    command: &str,
) -> mpsc::Receiver<String> {
    let (request, result) = ControlRequest::new(parse_command(command).expect("valid command"));
    let (tx, rx) = async_channel::bounded(1);
    tx.try_send(request).expect("queue request");
    browser.update_in(cx, |view, window, cx| {
        view.ctl_rx = Some(rx);
        view.drain_control_requests(window, cx);
    });
    result
}

fn wait_reply(cx: &mut VisualTestContext, command: &str, result: mpsc::Receiver<String>) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        match result.try_recv() {
            Ok(reply) => return reply,
            Err(TryRecvError::Empty) if Instant::now() < deadline => std::thread::yield_now(),
            Err(err) => panic!("{command}: {err}"),
        }
    }
}

#[gpui::test]
fn busy_page_keeps_console_and_cli_responsive(cx: &mut TestAppContext) {
    // 回包来自真实页面线程，使用 GPUI 的外部唤醒模式，结束后恢复测试调度。
    let executor = cx.background_executor.clone();
    executor.allow_parking();
    let (browser, cx) = open_test_browser(vec!["about:blank".to_owned()], cx);
    cx.run_until_parked();
    let session = browser.read_with(cx, |view, _| Rc::clone(&view.tabs[view.active].session));
    let (started, ready) = mpsc::channel();
    let (release, signal) = mpsc::channel();
    // 零时限只放弃调用端的等待。页面线程收到放行信号前无法处理求值。
    let _ = session.borrow().with_guest_blocking(
        move |_| {
            let _ = started.send(());
            let _ = signal.recv_timeout(Duration::from_secs(3));
        },
        Duration::ZERO,
    );
    ready
        .recv_timeout(Duration::from_secs(5))
        .expect("page busy");

    browser.update_in(cx, |view, window, cx| {
        view.submit_devtools_input("window.consoleProbe = 40".into(), window, cx);
        view.submit_devtools_input(":eval window.consoleProbe += 2".into(), window, cx);
    });
    let result = enqueue(&browser, cx, "eval window.consoleProbe");
    let tabs = enqueue(&browser, cx, "tabs");
    assert!(tabs.try_recv().unwrap().starts_with("tabs="));
    assert_eq!(result.try_recv(), Err(TryRecvError::Empty));
    release
        .send(())
        .expect("UI must dispatch while page is busy");
    assert_eq!(wait_reply(cx, "eval", result), "OK 42");
    executor.forbid_parking();
}

#[gpui::test]
fn cli_eval_reports_exceptions_and_recovers(cx: &mut TestAppContext) {
    // 回包来自真实页面线程，使用 GPUI 的外部唤醒模式，结束后恢复测试调度。
    let executor = cx.background_executor.clone();
    executor.allow_parking();
    let (browser, cx) = open_test_browser(vec!["about:blank".to_owned()], cx);
    cx.run_until_parked();
    let error = request(&browser, cx, "eval throw new Error('console-probe')");
    assert!(
        error.starts_with("ERR ") && error.contains("console-probe"),
        "{error}"
    );
    assert_eq!(request(&browser, cx, "eval 6 * 7"), "OK 42");
    executor.forbid_parking();
}

fn painted_button(browser: &Entity<BrowserWindow>, cx: &mut VisualTestContext) -> (String, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        browser.update_in(cx, |view, window, cx| view.pump(window, cx));
        cx.run_until_parked();
        let reply = request(browser, cx, "elements");
        if let Ok(page) = serde_json::from_str::<Value>(&reply)
            && let Some(button) = page["elements"]
                .as_array()
                .expect("elements")
                .iter()
                .find(|e| e["label"] == "Count")
        {
            let id = format!(
                "{} {} {}",
                page["tab_id"], page["generation"], button["node"]
            );
            let point = button["window_click"].as_array().expect("clickable button");
            let at = format!("{} {}", point[0], point[1]);
            return (id, at);
        }
        assert!(
            Instant::now() < deadline,
            "waiting for button, last reply: {reply}"
        );
        std::thread::yield_now();
    }
}

#[gpui::test]
fn control_clicks_use_live_geometry_and_reject_misdirected_input(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".to_owned()], cx);
    cx.run_until_parked();
    let session = browser.read_with(cx, |view, _| Rc::clone(&view.tabs[view.active].session));
    let eval = |script: &str| {
        session
            .borrow()
            .eval_blocking(script.to_owned(), Duration::from_secs(2))
            .expect("page evaluation")
    };
    eval(
        r#"document.body.innerHTML = '<button aria-label="Count" style="position:absolute;left:40px;top:40px;width:120px;height:48px"></button>';
        window.events = [];
        for (const type of ['pointerdown', 'pointerup', 'click']) {
            document.addEventListener(type, e => events.push(e.type + ':' + e.isTrusted));
        }
        'ready'"#,
    );
    let (id, point) = painted_button(&browser, cx);
    let click = format!("click {id}");
    let absolute = format!("click-at {id} {point}");
    // 模拟通过窗口队列检查后才超时。真实页面线程必须拒绝，后续事件总数不变。
    let (mut expired, response) = ControlRequest::new(parse_command(&absolute).unwrap());
    expired.deadline = Instant::now();
    browser.update_in(cx, |view, window, cx| {
        assert!(view.control_click(expired, window, cx));
    });
    assert_eq!(
        response.recv_timeout(Duration::from_secs(2)).as_deref(),
        Ok("ERR command expired")
    );
    for command in [&click, &absolute] {
        let reply = request(&browser, cx, command);
        assert!(reply.starts_with("OK clicked"), "{reply}");
    }
    assert_eq!(
        eval("events.join(',')"),
        "pointerdown:true,pointerup:true,click:true,pointerdown:true,pointerup:true,click:true"
    );
    assert!(request(&browser, cx, &format!("click-at {id} 0 0")).starts_with("ERR"));
    assert!(request(&browser, cx, "click 9999 1 1").contains("document changed"));

    // 故意不把新帧送至窗口，模拟 UI 正在显示上一帧。页面线程必须拒绝遮挡后的点击。
    eval(
        r#"const mask = document.createElement('div');
        mask.style.cssText = 'position:absolute;left:0;top:0;width:220px;height:140px;z-index:99;background:red';
        document.body.appendChild(mask); 'covered'"#,
    );
    let reply = request(&browser, cx, &absolute);
    assert!(reply.contains("changed before dispatch"), "{reply}");
    assert_eq!(eval("String(events.length)"), "6");

    cx.simulate_resize(gpui::size(gpui::px(876.), gpui::px(612.)));
    cx.run_until_parked();
    for command in ["elements", "snapshot", &absolute] {
        let reply = request(&browser, cx, command);
        assert!(reply.contains("waiting for the current page"), "{reply}");
    }
    assert_eq!(eval("String(events.length)"), "6");
    assert!(request(&browser, cx, "nav about:blank").starts_with("OK"));
    assert!(request(&browser, cx, &click).contains("document changed"));
}

#[gpui::test]
fn control_refuses_modal_background_and_expired_commands(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".to_owned()], cx);
    cx.run_until_parked();
    cx.simulate_keystrokes("secondary-t");
    for command in ["click 1 1 1", "snapshot", "elements"] {
        assert!(
            request(&browser, cx, command).contains("covered"),
            "{command}"
        );
    }
    cx.simulate_keystrokes("escape");
    let (mut req, reply) = ControlRequest::new(ControlCommand::Open {
        url: "about:blank".to_owned(),
        activate: true,
    });
    req.deadline = Instant::now();
    let (tx, rx) = async_channel::bounded(1);
    tx.try_send(req).expect("queue expired command");
    browser.update_in(cx, |view, window, cx| {
        view.ctl_rx = Some(rx);
        assert!(!view.drain_control_requests(window, cx));
        assert_eq!(view.tabs.len(), 1);
    });
    assert_eq!(reply.try_recv().as_deref(), Ok("ERR command expired"));
}

#[gpui::test]
fn control_open_reports_reused_index_and_respects_workspace_search(cx: &mut TestAppContext) {
    let (browser, cx) =
        open_test_browser(vec!["verve://settings".into(), "about:blank".into()], cx);
    assert!(request(&browser, cx, "select 1").starts_with("OK active=1 "));
    assert_eq!(
        request(&browser, cx, "open verve://settings/storage"),
        "OK opened tab[0] activate=true url=verve://settings/storage total_tabs=2"
    );
    browser.update_in(cx, |view, _, _| {
        view.workspace.search_engine = crate::url_bar::SearchEngine::Bing;
        // 新后台标签保持休眠，测试不向搜索服务发请求。
        view.discard.live = 0;
    });
    assert_eq!(
        request(&browser, cx, "open --bg browser tabs"),
        "OK opened tab[2] activate=false url=https://www.bing.com/search?q=browser+tabs total_tabs=3"
    );
    browser.read_with(cx, |view, _| {
        assert_eq!(view.control_active(), 0);
        assert!(view.tabs[2].session.borrow().is_discarded());
    });
}

#[gpui::test]
fn control_navigate_keeps_peek_before_opening_a_native_page(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let preview = browser.update_in(cx, |view, window, cx| {
        let parent = view.tabs[view.active].id;
        view.open_from_page(
            parent,
            crate::page_guest::TabAction::Peek {
                url: "about:blank".into(),
                opening: Default::default(),
            },
            window,
            cx,
        );
        assert_eq!(view.peek_parent(), Some(parent));
        view.tabs[view.active].id
    });
    assert_eq!(
        request(&browser, cx, "nav VERVE://Flags/"),
        "OK navigated active=1 url=verve://flag"
    );
    browser.read_with(cx, |view, _| {
        assert_eq!(view.tabs.len(), 2);
        assert!(view.peek_parent().is_none());
        assert_eq!(view.tabs[view.active].id, preview);
        assert!(view.tabs[view.active].settings.is_some());
    });
    for command in ["elements", "click 1 1 1"] {
        assert!(request(&browser, cx, command).contains("no web page"));
    }
    assert_eq!(request(&browser, cx, "back"), "OK back active=1");
    browser.read_with(cx, |view, _| {
        assert!(view.tabs[view.active].settings.is_none());
        assert_eq!(view.tabs[view.active].session.borrow().url(), "about:blank");
    });
}

#[gpui::test]
fn control_indices_only_address_this_space(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.run_until_parked();
    let (personal, first, second) = browser.update_in(cx, |view, window, cx| {
        let personal = view.workspace.active;
        let first = view.tabs[view.active].session.borrow().id();
        let other = view.workspace.create_space("Other".into(), None);
        view.switch_space(other, window, cx);
        let second = view.tabs[view.active].session.borrow().id();
        (personal, first, second)
    });
    assert_ne!(first, second);
    let listing = request(&browser, cx, "tabs");
    assert!(listing.starts_with("tabs=1 active=0 "), "{listing}");
    assert!(listing.contains(&format!("*[0] id={second} ")), "{listing}");
    assert!(!listing.contains(&format!("id={first} ")));
    for command in ["select 1", "close 1", "freeze 1", "resume 1", "discard 1"] {
        assert!(
            request(&browser, cx, command).contains("out of range"),
            "{command}"
        );
    }
    assert!(request(&browser, cx, "select 0").starts_with("OK active=0 "));
    browser.update_in(cx, |view, window, cx| {
        view.switch_space(personal, window, cx)
    });
    let listing = request(&browser, cx, "tabs");
    assert!(listing.contains(&format!("*[0] id={first} ")), "{listing}");
    assert!(!listing.contains(&format!("id={second} ")));
}
