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

/// 按下鼠标打开下拉框，松开时页面往往又有更新。窗口一帧稍慢就会错过前一次发布，请求仍须送达。
#[test]
fn an_unread_select_survives_later_updates_until_its_node_is_removed() {
    let mut tab = open();
    edit(&tab, "select");
    let mut original = acknowledge(&mut tab);
    let update = original.update.as_ref().expect("first snapshot");
    let body = update.snapshot.dom.body;
    original.open_select = Some(body);
    let mut acknowledged = acknowledge(&mut tab);
    WebPageGuest::merge_pending_view(&mut acknowledged, &mut original);
    assert_eq!(acknowledged.open_select, Some(body));
    edit(&tab, "other");
    let mut changed = acknowledge(&mut tab);
    assert!(changed.update.is_some());
    WebPageGuest::merge_pending_view(&mut changed, &mut acknowledged);
    assert_eq!(changed.open_select, Some(body));

    tab.eval_blocking("document.body.remove()".into(), TIMEOUT)
        .expect("remove the control");
    let mut removed = acknowledge(&mut tab);
    assert!(removed.update.is_some());
    WebPageGuest::merge_pending_view(&mut removed, &mut changed);
    assert_eq!(removed.open_select, None);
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

#[test]
fn heavy_foreground_turns_defer_only_initial_post_load_sweep_with_cap() {
    let tab = open();
    tab.with_guest_blocking(
        |guest| {
            let now = Instant::now();
            guest.lifecycle.last_sweep = now;
            guest.lifecycle.load_finished_at = Some(now);
            guest.lifecycle.post_load_stage = 0;
            guest.lifecycle.last_scroll_input = None;

            let base_due = now + POST_LOAD_SWEEP_1;
            guest.lifecycle.last_heavy_turn = None;
            assert_eq!(guest.periodic_sweep_at(Some(base_due)), base_due);

            // 前台处于连续重负载启动帧时，首次加载后清理短暂避让 300ms。
            guest.lifecycle.last_heavy_turn = Some(base_due);
            assert_eq!(
                guest.periodic_sweep_at(Some(base_due)),
                base_due + HEAVY_SWEEP_QUIET
            );

            // 连续重负载不得无限推迟，严格锚定上限。
            guest.lifecycle.last_heavy_turn = Some(base_due + Duration::from_secs(10));
            assert_eq!(
                guest.periodic_sweep_at(Some(base_due)),
                base_due + HEAVY_SWEEP_MAX_DELAY
            );

            // 后续阶段不受首屏重负载避让影响。
            guest.lifecycle.post_load_stage = 1;
            assert_eq!(guest.periodic_sweep_at(Some(base_due)), base_due);
        },
        TIMEOUT,
    )
    .expect("verify foreground sweep deferral");
}

#[test]
fn hidden_tabs_never_defer_post_load_sweep_for_heavy_turns() {
    let mut tab = open();
    tab.set_visible(false);
    barrier(&tab);
    tab.with_guest_blocking(
        |guest| {
            let now = Instant::now();
            guest.lifecycle.last_sweep = now;
            guest.lifecycle.load_finished_at = Some(now);
            guest.lifecycle.post_load_stage = 0;
            let base_due = now + POST_LOAD_SWEEP_1;
            guest.lifecycle.last_heavy_turn = Some(base_due);
            assert_eq!(guest.periodic_sweep_at(Some(base_due)), base_due);
        },
        TIMEOUT,
    )
    .expect("verify hidden sweep unaffected");
}
