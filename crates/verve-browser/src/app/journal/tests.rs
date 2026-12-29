use super::*;
use crate::app::tests::open_test_browser;
use crate::timeline::{SnapshotFonts, Timeline};
use crate::url_bar::START_URL;
use std::sync::Arc;
use verve_layout::{HeadlessMeasurer, LayoutEngine};

#[test]
fn results_belong_to_one_profile_and_one_panel() {
    let visit = Visit::new(
        4,
        3,
        1,
        VisitKind::Navigate,
        "https://example.org/",
        "Sample",
    );
    let mut search = Search {
        profile: 4,
        cursors: vec![800],
        page: HistoryPage {
            entries: vec![visit.clone()],
            next: Some(400),
            skipped: 0,
        },
        ..Search::default()
    };
    assert!(search.visible(4, Some(false)));
    assert!(!search.visible(4, None));
    assert!(!search.visible(5, Some(false)));
    assert!(!search.visible(4, Some(true)));
    assert_eq!(search.choice(0), Some(Choice::Open(visit)));
    assert_eq!(search.choice(1), Some(Choice::Older(400)));
    assert_eq!(search.choice(2), Some(Choice::Newer));
    assert_eq!(search.choice(3), None);
    search.page.next = None;
    assert_eq!(search.choice(1), Some(Choice::Newer));
    search.pending = Some(2);
    assert_eq!(search.choice(0), None);
    assert_eq!(search.choice(1), None);
    search.pending = None;
    search.profile = 3;
    assert_eq!(search.choice(0), None);
}

#[test]
fn offline_pages_never_open_non_web_links() {
    assert!(web_url("https://example.org/item#two"));
    for url in [
        "file:///private",
        "data:",
        "javascript:void(0)",
        "https://me@example.org",
        "",
    ] {
        assert!(!web_url(url));
    }
    assert_eq!(timestamp(0), "1970-01-01 00:00:00 UTC");
    assert_eq!(timestamp(1_709_210_096_123), "2024-02-29 12:34:56 UTC");
    assert_eq!(timestamp(u64::MAX), "Unknown time");
    assert_eq!(preview(&"汉".repeat(180)).len(), 510);
}

#[gpui::test]
fn favorite_uses_current_space_and_snapshot_works_with_recording_off(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().expect("temporary journal");
    let (window, cx) = open_test_browser(vec![START_URL.to_owned()], cx);
    cx.run_until_parked();
    let mut runtime = verve::Runtime::new();
    let viewport = window.read_with(cx, |browser, _| browser.tabs[browser.active].last_viewport);
    let options = verve_dom::Options {
        viewport,
        ..Default::default()
    };
    let document = verve_dom::install(&mut runtime, options).expect("DOM");
    runtime
        .eval("document.body.innerHTML='<button>Offline</button>'")
        .expect("fixture");
    let update = document.update();
    let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    layout.update(&update.snapshot, &update.changes);
    let list = layout.ensure_display_list();
    window.update_in(cx, |browser, window, cx| {
        cx.set_global(SnapshotFonts(gpui_platform::current_text_system()));
        browser.timeline = Some(
            TimelineWorker::new(dir.path().to_owned(), browser.wake_tx.clone()).expect("worker"),
        );
        let index = browser.active;
        browser.tabs[index].tier = Tier::Favorite(99);
        browser.tabs[index].space = browser.workspace.active + 1;
        browser.workspace.record_history = true;
        browser.record_visit(index, VisitKind::Open, "https://example.org", "Visible", cx);
        browser.workspace.record_history = false;
        browser.record_visit(
            index,
            VisitKind::Reload,
            "https://example.org",
            "Suppressed",
            cx,
        );
        let generation = browser.tabs[index].session.borrow().generation();
        browser.tabs[index].view.update(cx, |view, _| {
            view.set_page(update.snapshot, (None, generation, &[]));
            view.show(list);
        });
        browser.tabs[index].last_viewport.0 += 100.;
        assert!(browser.save_snapshot(cx).is_err(), "stale viewport");
        browser.tabs[index].last_viewport = viewport;
        browser.save_snapshot(cx).expect("snapshot queued");
        browser.copy_page_screenshot(cx);
        let tabs = browser.tabs.len();
        browser.prompt(crate::app::commands::Mode::History(true), window, cx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while browser.journal.search.pending.is_some() && Instant::now() < deadline {
            browser.pump_journal(cx);
            std::thread::yield_now();
        }
        assert_eq!(browser.journal.search.page.entries.len(), 1);
        let notice = browser.notice.as_ref().expect("saved snapshot notice");
        assert!(
            notice.text.starts_with("Snapshot saved · ") && notice.text.ends_with("page.png"),
            "notice should include saved snapshot path: {}",
            notice.text
        );
        assert!(notice.snapshot.is_some());
        browser.open_notice_snapshot(window, cx);
        assert!(browser.snapshot_open());
        assert!(browser.notice.is_none());
        browser.close_snapshot(window, cx);
        assert!(!browser.snapshot_open());

        browser.choose_visit(0, window, cx);
        assert!(!browser.palette_open());
        assert!(browser.snapshot_open());
        assert_eq!(browser.tabs.len(), tabs);
        browser.close_snapshot(window, cx);
        assert!(!browser.snapshot_open());
        drop(browser.timeline.take());

        let timeline = Timeline::new(dir.path().to_owned());
        let profile = browser.active_profile();
        let history = timeline
            .search(profile, "", false, None, 10)
            .expect("history");
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].space, browser.workspace.active);
        assert_eq!(history.entries[0].title, "Visible");
        let snapshots = timeline
            .search(profile, "", true, None, 10)
            .expect("snapshots");
        assert_eq!(snapshots.entries.len(), 1);
        assert_eq!(snapshots.entries[0].space, browser.workspace.active);
        let png = timeline
            .snapshot_path(&snapshots.entries[0])
            .expect("valid file");
        assert!(png.is_file());
        assert!(png.with_file_name("elements.json").is_file());
    });
    cx.run_until_parked();
    let clip = cx.read_from_clipboard().expect("copied screenshot item");
    assert!(
        clip.entries().iter().any(|entry| matches!(
            entry,
            gpui::ClipboardEntry::Image(image)
                if image.format == gpui::ImageFormat::PNG && image.bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        )),
        "clipboard should contain an encoded PNG screenshot"
    );
}
