//! 后台页面线程连续发布，模拟 UI 线程尚未取帧时又收到了一次输入确认。

use super::*;
use crate::cookies::BrowserCookies;
use crate::page_guest::{TabInit, TabSession};
use verve_layout::HeadlessMeasurer;

const TIMEOUT: Duration = Duration::from_secs(3);

fn open() -> TabSession {
    TabSession::new(TabInit {
        id: 1,
        url: "about:blank".into(),
        viewport: (400., 300., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    })
}

fn edit(tab: &TabSession, marker: &str) {
    tab.eval_blocking(
        format!(
            "document.body.innerHTML = '<button>{marker}</button>'; document.body.id = '{marker}'"
        ),
        TIMEOUT,
    )
    .expect("change document");
}

fn barrier(tab: &TabSession) {
    // 每个任务执行前已经取完当轮批次。收到回复后再发下一任务，确保跨过 publish。
    tab.with_guest_blocking(|_| (), TIMEOUT).expect("next turn");
}

fn acknowledge(tab: &mut TabSession) -> PageView {
    tab.with_guest_blocking(|guest| guest.publish.ack_pending = true, TIMEOUT)
        .expect("acknowledge an input without changing DOM");
    barrier(tab);
    tab.poll().0.expect("published acknowledgement")
}

#[test]
fn acknowledgement_keeps_only_the_latest_unread_dom_update() {
    let mut tab = open();
    edit(&tab, "first");
    edit(&tab, "latest");
    let view = acknowledge(&mut tab);
    let update = view
        .update
        .expect("ack must not erase the only unread snapshot");
    let dom = &update.snapshot.dom;
    assert_eq!(dom.get_attr(dom.body, "id").as_deref(), Some("latest"));
    let later = acknowledge(&mut tab);
    assert!(later.applied > view.applied);
    assert!(later.update.is_none(), "already consumed DOM is not resent");
}

#[test]
fn navigation_cannot_merge_an_unread_snapshot_into_another_document() {
    let mut tab = open();
    edit(&tab, "old");
    barrier(&tab);
    let previous = tab.generation();
    tab.navigate("about:blank".into(), false);
    barrier(&tab);
    let view = acknowledge(&mut tab);
    assert!(tab.generation() > previous);
    let update = view.update.expect("new document");
    let dom = &update.snapshot.dom;
    assert_eq!(dom.get_attr(dom.body, "id"), None);
}
