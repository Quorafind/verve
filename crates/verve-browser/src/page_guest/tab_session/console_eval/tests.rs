use super::*;
use crate::cookies::BrowserCookies;
use crate::page_guest::TabInit;
use std::sync::{Arc, mpsc};

const WAIT: Duration = Duration::from_secs(3);

fn page() -> TabSession {
    let tab = TabSession::new(TabInit {
        id: 9735,
        url: "about:blank".into(),
        viewport: (640., 480., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(verve_layout::HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    assert_eq!(tab.eval_blocking("1".into(), WAIT).unwrap(), "1");
    tab
}

fn hold(tab: &TabSession) -> mpsc::Sender<()> {
    let (started, ready) = mpsc::channel();
    let (release, signal) = mpsc::channel();
    let page = tab.renderer.as_ref().unwrap().local().unwrap();
    page.send(move |_, _| {
        let _ = started.send(());
        let _ = signal.recv_timeout(WAIT);
    });
    ready.recv_timeout(WAIT).unwrap();
    release
}

#[test]
fn queued_eval_does_not_run_after_timeout() {
    let tab = page();
    let release = hold(&tab);
    // 等待上限先到，再放行页面。后续读取必须经过同一队列。
    let err = tab.eval_blocking("window.late = 1".into(), Duration::from_millis(5));
    assert!(err.unwrap_err().contains("eval timed out"));
    release.send(()).unwrap();
    assert_eq!(
        tab.eval_blocking("typeof window.late".into(), WAIT)
            .unwrap(),
        "undefined"
    );
}

#[test]
fn console_expiry_skips_an_older_job_only() {
    let tab = page();
    let release = hold(&tab);
    let limit = Instant::now() + Duration::from_millis(20);
    let first = tab.eval_console("window.value = 9".into(), Some(limit));
    let second = tab.eval_console("window.value = (window.value || 0) + 1".into(), None);
    assert_eq!(first.deadline(), limit);
    assert!(second.try_result().is_none());
    std::thread::sleep(limit.saturating_duration_since(Instant::now()));
    assert!(
        first
            .try_result()
            .unwrap()
            .unwrap_err()
            .contains("eval timed out")
    );
    drop(first);
    release.send(()).unwrap();
    assert_eq!(tab.eval_blocking("window.value".into(), WAIT).unwrap(), "1");
    assert_eq!(second.try_result().unwrap().as_deref(), Ok("1"));
}

#[test]
fn console_wait_reports_a_closed_channel_separately() {
    let (sender, receiver) = async_channel::bounded(1);
    let pending = ConsoleEval {
        receiver,
        deadline: Instant::now() + WAIT,
    };
    drop(sender);
    assert!(
        pending
            .try_result()
            .unwrap()
            .unwrap_err()
            .contains("disconnected")
    );
}

#[test]
fn console_reply_stays_with_the_original_page() {
    let mut tab = page();
    let old = tab.eval_console("window.exclusive = 119".into(), None);
    assert_eq!(
        tab.eval_blocking("window.exclusive".into(), WAIT).unwrap(),
        "119"
    );
    tab.navigate("data:text/html,<title>new</title>".into(), false);
    assert_eq!(old.try_result().unwrap().as_deref(), Ok("119"));
    assert_eq!(
        tab.eval_blocking("typeof window.exclusive".into(), WAIT)
            .unwrap(),
        "undefined"
    );
}
