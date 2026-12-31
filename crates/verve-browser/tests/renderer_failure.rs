//! 启动失败也只通知一次。独立的测试进程可以使用不存在的渲染程序，不影响其他用例。
#![cfg(feature = "renderer-process")]

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabAction, TabInit, TabSession, process};
use verve_browser::url_bar::START_URL;
use verve_layout::HeadlessMeasurer;

#[test]
fn failed_start_never_runs_untrusted_document_in_browser_or_restarts() {
    let scratch = tempfile::tempdir().expect("test folder");
    process::enable(
        scratch.path().join("missing-renderer"),
        process::Mode::Headless,
    );
    verve_browser::locations::initialize(None).expect("in-memory workspace");
    let (tx, rx) = mpsc::sync_channel(1);
    let mut tab = TabSession::new(TabInit {
        id: 9,
        url: "data:text/html,<title>should never run</title>".into(),
        viewport: (640., 360., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(move || {
            let _ = tx.try_send(());
        }),
    });
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let (view, events) = tab.poll();
        assert!(view.is_none());
        if !events.is_empty() {
            assert_eq!(events, [TabAction::RendererExited]);
            break;
        }
        rx.recv_timeout(end.saturating_duration_since(Instant::now()))
            .expect("renderer exit wakes the host");
    }
    assert!(!tab.is_loading());
    assert!(tab.renderer_pid().is_none());
    assert!(tab.poll().1.is_empty());
    let failure = tab.feedback_report();
    assert!(failure.contains("state=renderer_exited"), "{failure}");
    assert!(failure.contains("ipc_phase=launch"), "{failure}");
    assert!(!failure.contains("missing-renderer"));
    assert!(!failure.contains("should never run"));
    tab.show_crashed_page();
    assert_eq!(tab.feedback_report(), failure);
    tab.navigate(START_URL.into(), false);
    assert!(!tab.feedback_report().contains("state=renderer_exited"));
    assert!(tab.renderer_pid().is_none());
    assert_eq!(
        tab.eval_blocking("document.URL".into(), Duration::from_secs(3))
            .expect("local start page")
            .trim_end_matches('/'),
        START_URL
    );
}
