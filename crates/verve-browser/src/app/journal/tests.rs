use super::*;
use crate::app::tests::open_test_browser;
use crate::timeline::{SnapshotFonts, Timeline};
use crate::url_bar::START_URL;
use std::sync::Arc;
use verve_layout::{HeadlessMeasurer, LayoutEngine};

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
        browser.copy_page(CopyKind::Screenshot, cx);
        check_snapshot_viewer(browser, window, cx);
        drop(browser.timeline.take());

        check_saved_history(browser, dir.path());
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let clip = loop {
        window.update_in(cx, |browser, _, cx| browser.pump_journal(cx));
        if let Some(clip) = cx.read_from_clipboard() {
            break clip;
        }
        assert!(Instant::now() < deadline, "no screenshot");
        std::thread::yield_now();
    };
    assert!(
        clip.entries().iter().any(|entry| matches!(
            entry,
            gpui::ClipboardEntry::Image(image)
                if image.format == gpui::ImageFormat::PNG && image.bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        )),
        "clipboard should contain an encoded PNG screenshot"
    );
}

fn check_snapshot_viewer(
    browser: &mut BrowserWindow,
    window: &mut Window,
    cx: &mut Context<BrowserWindow>,
) {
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
}

fn check_saved_history(browser: &BrowserWindow, dir: &std::path::Path) {
    let timeline = Timeline::new(dir.to_owned());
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
}
