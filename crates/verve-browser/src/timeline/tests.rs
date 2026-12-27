use std::time::{Duration, Instant};

use super::*;

fn visit(tab: u64) -> Visit {
    Visit::new(
        1,
        2,
        tab,
        VisitKind::Navigate,
        "https://example.test/path#intro",
        "Verve 文档",
    )
}

#[test]
fn canonical_urls_keep_the_query_fragment_and_remove_userinfo_from_fallback_titles() {
    let entry = Visit::new(
        1,
        2,
        3,
        VisitKind::Open,
        " HTTPS://Example.TEST:443/old/../new?q=1&q=2#section ",
        "https://someone@example.test:443/new?q=1&q=2#section",
    );
    assert_eq!(entry.url, "https://example.test/new?q=1&q=2#section");
    assert_eq!(entry.title, entry.url);
    let titled = Visit::new(
        1,
        2,
        3,
        VisitKind::Navigate,
        &entry.url,
        "  Data: charts, tables & maps  ",
    );
    assert_eq!(titled.title, "Data: charts, tables & maps");
    let data = Visit::new(
        1,
        2,
        3,
        VisitKind::Snapshot,
        "data:text/html,document",
        "DATA:text/html,source",
    );
    assert_eq!(data.title, "Data page");
    assert_eq!(data.url, "data:");
}

#[test]
fn repeated_commits_keep_observed_order_and_original_times_across_clock_changes() -> io::Result<()>
{
    let dir = tempfile::tempdir()?;
    let (tx, rx) = async_channel::bounded(1);
    let worker = TimelineWorker::new(dir.path().into(), tx)?;
    let mut expected = Vec::new();
    for (unix_ms, kind, title) in [
        (1001, VisitKind::Open, "First"),
        (1001, VisitKind::SameDocument, "Second"),
        (998, VisitKind::Reload, "Third"),
    ] {
        let entry = Visit {
            unix_ms,
            kind,
            title: title.to_owned(),
            ..visit(7)
        };
        worker.append(entry.clone())?;
        expected.push(entry);
    }
    let id = worker.search(1, "", false, None, 3)?;
    let TimelineEvent::Page { request, result } = receive(&worker, &rx) else {
        panic!("expected history results");
    };
    assert_eq!(request, id);
    expected.reverse();
    assert_eq!(result?.entries, expected);
    Ok(())
}

#[test]
fn repeat_visits_survive_restart_and_are_scoped_to_a_profile() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    assert!(store.search(1, "", false, None, 10)?.entries.is_empty());
    assert!(!store.history.exists());
    assert!(!store.snapshots.exists());
    let mut events = Vec::new();
    for kind in [
        VisitKind::Open,
        VisitKind::Back,
        VisitKind::Forward,
        VisitKind::Reload,
        VisitKind::SameDocument,
    ] {
        let entry = Visit { kind, ..visit(4) };
        store.append(&entry)?;
        events.push(entry);
    }
    let other = Visit {
        profile: 9,
        ..visit(7)
    };
    store.append(&other)?;
    drop(store);

    let reopened = Timeline::new(dir.path().into());
    events.reverse();
    assert_eq!(
        reopened.search(1, "  vERVe ", false, None, 5)?.entries,
        events
    );
    assert_eq!(
        reopened
            .search(1, "EXAMPLE.TEST/path", false, None, 5)?
            .entries,
        events
    );
    assert_eq!(
        reopened.search(9, "文档", false, None, 5)?.entries,
        vec![other]
    );
    assert!(
        reopened
            .search(1, "other", false, None, 5)?
            .entries
            .is_empty()
    );
    Ok(())
}

#[test]
fn reverse_pagination_crosses_chunks_and_ignores_later_appends() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    store.append(&visit(1))?;
    let large = Visit {
        url: format!("https://large.test/{}", "a".repeat(BLOCK * 2 + 11)),
        ..visit(2)
    };
    store.append(&large)?;
    store.append(&Visit {
        title: "Different".into(),
        ..visit(3)
    })?;
    store.append(&visit(4))?;
    let first = store.search(1, "文档", false, None, 1)?;
    assert_eq!(first.entries[0].tab, 4);
    assert!(first.next.is_some());
    store.append(&visit(5))?;
    let second = store.search(1, "文档", false, first.next, 2)?;
    assert_eq!(second.entries[0], large);
    assert_eq!(second.entries[1].tab, 1);
    assert_eq!(second.next, None);
    assert_eq!(second.skipped, 0);
    assert!(store.search(1, "", false, None, 0).is_err());
    Ok(())
}

#[test]
fn corrupted_or_misplaced_rows_never_hide_older_or_newer_records() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    store.append(&visit(1))?;
    let mut file = OpenOptions::new()
        .append(true)
        .open(store.journal(1, false)?)?;
    serde_json::to_writer(
        &mut file,
        &Visit {
            profile: 2,
            ..visit(2)
        },
    )?;
    file.write_all(b"\n")?;
    file.write_all(&vec![b'X'; MAX_RECORD + 1])?;
    file.write_all(b"\n{truncated")?;
    drop(file);
    store.append(&visit(3))?;
    let page = store.search(1, "", false, None, 10)?;
    assert_eq!(page.skipped, 3);
    assert_eq!(
        page.entries.iter().map(|v| v.tab).collect::<Vec<_>>(),
        [3, 1]
    );
    Ok(())
}

#[test]
fn automatic_history_omits_userinfo_internal_pages_and_data_payloads() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    for url in [
        crate::url_bar::START_URL,
        "about:blank",
        "data:text/html,private",
        "  DaTa:text/html,private  ",
    ] {
        let entry = Visit::new(1, 1, 1, VisitKind::Open, url, url);
        assert!(!entry.is_recordable());
        assert!(!entry.url.contains("private"));
        assert!(!entry.title.contains("private"));
        store.append(&entry)?;
    }
    assert!(!store.history.exists());
    assert!(!store.snapshots.exists());
    let url = "https://name:password@site.test/a?b#section";
    let entry = Visit::new(1, 1, 1, VisitKind::Open, url, url);
    assert_eq!(entry.url, "https://site.test/a?b#section");
    assert_eq!(entry.title, entry.url);
    let long = Visit::new(1, 1, 1, VisitKind::Open, url, &"文".repeat(5000));
    assert_eq!(long.title.len(), 4095);
    Ok(())
}

#[test]
fn snapshot_is_a_local_png_plus_geometry_and_metadata() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    let entry = visit(7);
    store.append(&entry)?;
    let pixmap = tiny_skia::Pixmap::new(16, 16).expect("valid dimensions");
    let png = verve_webview::screenshot::encode_png(pixmap).map_err(io::Error::other)?;
    let elements = serde_json::json!({"revision": 100, "elements": [{"click": [2, 3]}]});
    let saved = store.write_snapshot(entry.clone(), &png, &elements)?;
    let second = store.write_snapshot(entry, &png, &elements)?;
    let path = store.snapshot_path(&saved)?;
    assert_ne!(path, store.snapshot_path(&second)?);
    assert_eq!(fs::read(&path)?, png);
    let manifest = fs::read(path.with_file_name("visit.json"))?;
    assert_eq!(serde_json::from_slice::<Visit>(&manifest)?, saved);
    let json = fs::read(path.with_file_name("elements.json"))?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json)?,
        elements
    );
    let page = store.search(1, "", true, None, 5)?;
    assert_eq!(page.entries, [second, saved.clone()]);
    let forged = Visit {
        snapshot: Some("../different".into()),
        ..saved
    };
    assert!(store.snapshot_path(&forged).is_err());
    assert!(store.append(&forged).is_err());
    assert!(store.snapshot_path(&visit(7)).is_err());
    Ok(())
}

#[test]
fn default_worker_and_explicit_default_directories_read_the_same_data() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (tx, rx) = async_channel::bounded(1);
    let original = TimelineWorker::new(root.into(), tx.clone())?;
    let first = visit(1);
    original.append(first.clone())?;
    drop(original);
    let explicit = TimelineWorker::with_dirs(root.join("history"), root.join("snapshots"), tx)?;
    explicit.search(1, "", false, None, 5)?;
    let TimelineEvent::Page { result, .. } = receive(&explicit, &rx) else {
        panic!("expected history page")
    };
    assert_eq!(result?.entries, [first]);
    let second = visit(2);
    explicit.append(second.clone())?;
    drop(explicit);
    let store = Timeline::new(root.into());
    assert_eq!(store.search(1, "", false, None, 1)?.entries, [second]);
    assert!(!root.join("snapshots").exists());
    Ok(())
}

#[test]
fn snapshot_index_follows_its_own_directory_even_if_history_is_unavailable() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let history = dir.path().join("访问记录");
    let snapshots = dir.path().join("离线 快照");
    let unavailable = tempfile::NamedTempFile::new()?;
    let store = Timeline::with_dirs(unavailable.path().into(), snapshots.clone());
    let entry = Visit::new(
        1,
        1,
        7,
        VisitKind::Snapshot,
        "data:text/html,private",
        "Offline",
    );
    let png =
        verve_webview::screenshot::encode_png(tiny_skia::Pixmap::new(5, 4).expect("valid size"))
            .map_err(io::Error::other)?;
    let saved = store.write_snapshot(entry, &png, &serde_json::json!({}))?;
    let path = store.snapshot_path(&saved)?;
    assert!(path.starts_with(&snapshots));
    assert_eq!(fs::read(&path)?, png);
    assert!(snapshots.join("1/snapshots.jsonl").is_file());

    let (tx, rx) = async_channel::bounded(1);
    let worker = TimelineWorker::with_dirs(history.clone(), snapshots.clone(), tx)?;
    worker.search(1, "offline", true, None, 5)?;
    let TimelineEvent::Page { result, .. } = receive(&worker, &rx) else {
        panic!("expected snapshots")
    };
    let page = result?;
    assert_eq!(worker.snapshot_path(&page.entries[0])?, path);
    assert_eq!(page.entries, [saved]);
    assert!(!history.exists());
    let only_visit = visit(9);
    worker.append(only_visit.clone())?;
    drop(worker);

    let changed = Timeline::with_dirs(history.clone(), dir.path().join("new-snapshots"));
    assert!(changed.search(1, "", true, None, 1)?.entries.is_empty());
    assert_eq!(changed.search(1, "", false, None, 5)?.entries, [only_visit]);
    assert!(!history.join("1/snapshots.jsonl").exists());
    assert!(!snapshots.join("1/visits.jsonl").exists());
    assert!(path.is_file());
    Ok(())
}

#[test]
fn shared_directories_keep_same_numbered_profiles_from_different_workspaces_apart() -> io::Result<()>
{
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_owned();
    let (tx, _) = async_channel::bounded(1);
    let worker = TimelineWorker::with_dirs(root.clone(), root.clone(), tx)?;
    worker.bind_profile(1, [0xab; 16])?;
    worker.bind_profile(1, [0xab; 16])?;
    assert!(worker.bind_profile(1, [0xcd; 16]).is_err());
    assert!(worker.bind_profile(2, [0xab; 16]).is_err());
    let entry = visit(11);
    worker.append(entry.clone())?;
    drop(worker);

    let first = Timeline::with_dirs(root.clone(), root.clone());
    first.bind_profile(1, [0xab; 16])?;
    let second = Timeline::with_dirs(root.clone(), root.clone());
    second.bind_profile(1, [0xcd; 16])?;
    second.append(&visit(22))?;
    let expected = root.join("ab".repeat(16));
    assert!(expected.join("visits.jsonl").is_file());
    assert_eq!(first.search(1, "", false, None, 2)?.entries, [entry]);
    assert!(first.search(2, "", false, None, 1).is_err());
    let saved = first.write_snapshot(visit(7), b"fixture", &serde_json::json!({}))?;
    assert!(first.snapshot_path(&saved)?.starts_with(expected));
    assert!(second.search(1, "", true, None, 2)?.entries.is_empty());
    assert!(!second.snapshot_path(&saved)?.exists());
    Ok(())
}

fn receive(worker: &TimelineWorker, wake: &async_channel::Receiver<()>) -> TimelineEvent {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if wake.try_recv().is_ok() {
            return worker.try_recv().expect("event queued before wakeup");
        }
        assert!(Instant::now() < until, "timed out waiting for timeline");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn worker_orders_search_after_writes_and_flushes_on_close() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (tx, rx) = async_channel::bounded(1);
    let worker = TimelineWorker::new(dir.path().into(), tx)?;
    worker.append(visit(1))?;
    worker.append(visit(2))?;
    let expected = worker.search(1, "", false, None, 5)?;
    let TimelineEvent::Page { request, result } = receive(&worker, &rx) else {
        panic!("expected history results")
    };
    assert_eq!(request, expected);
    let page = result?;
    assert_eq!(
        page.entries.iter().map(|v| v.tab).collect::<Vec<_>>(),
        [2, 1]
    );
    worker.append(visit(3))?;
    drop(worker);
    let store = Timeline::new(dir.path().into());
    assert_eq!(store.search(1, "", false, None, 3)?.entries[0].tab, 3);
    Ok(())
}

#[test]
fn worker_reports_disk_errors_to_the_window() -> io::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let (tx, rx) = async_channel::bounded(1);
    let worker = TimelineWorker::new(file.path().into(), tx)?;
    worker.append(visit(1))?;
    assert!(matches!(
        receive(&worker, &rx),
        TimelineEvent::WriteError(_)
    ));
    Ok(())
}

#[test]
fn simultaneous_windows_append_whole_records_without_overwriting() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    std::thread::scope(|scope| {
        for index in 0..3 {
            let writer = store.clone();
            scope.spawn(move || {
                for i in 0..8 {
                    writer.append(&visit(index * 8 + i)).expect("append a row");
                }
            });
        }
    });
    let page = store.search(1, "", false, None, 30)?;
    assert_eq!(page.skipped, 0);
    let mut ids = page.entries.iter().map(|v| v.tab).collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, (0..24).collect::<Vec<_>>());
    Ok(())
}

#[cfg(feature = "gpui")]
#[gpui::test]
fn saved_click_point_matches_the_png_after_the_view_navigates(cx: &mut gpui::TestAppContext) {
    use std::sync::Arc;
    use verve_layout::{HeadlessMeasurer, LayoutEngine};
    use verve_webview::DomView;

    let mut runtime = verve::Runtime::new();
    let document = verve_dom::install(&mut runtime, verve_dom::Options::default()).expect("DOM");
    runtime
        .eval(r##"document.body.innerHTML = '<div role="button" aria-label="Snapshot" ' +
            'style="position:absolute;left:40px;top:50px;width:40px;height:30px;background:#ff0000"></div>'"##)
        .expect("fixture");
    let update = document.update();
    let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    layout.update(&update.snapshot, &update.changes);
    let list = layout.ensure_display_list();
    let (window, cx) = cx.add_window_view(|_, cx| {
        cx.set_global(SnapshotFonts(gpui_platform::current_text_system()));
        let mut view = DomView::new(None);
        view.attach(cx);
        view.set_page(update.snapshot, (None, 1, &[]));
        view.show(list);
        view
    });
    cx.run_until_parked();
    let snapshot = window.read_with(cx, |view, cx| {
        let frame = crate::geometry::Frame::read(view, 7, 1, 1.).expect("published frame");
        SnapshotFrame::capture(view, cx, frame).expect("capture")
    });
    window.update(cx, |view, _| {
        view.note_document(2);
    });
    let dir = tempfile::tempdir().expect("test profile");
    let (tx, rx) = async_channel::bounded(1);
    let worker = TimelineWorker::new(dir.path().into(), tx).expect("history worker");
    worker.save_snapshot(visit(7), snapshot).expect("enqueue");
    let TimelineEvent::Saved(saved) = receive(&worker, &rx) else {
        panic!("expected snapshot");
    };
    let path = worker
        .snapshot_path(&saved.expect("snapshot saved"))
        .expect("path");
    let bytes = fs::read(&path).expect("PNG");
    let (width, _, pixels) = verve_dom::canvas::decode_straight_rgba(&bytes, None).expect("decode");
    let json = fs::read(path.with_file_name("elements.json")).expect("geometry");
    let frame: serde_json::Value = serde_json::from_slice(&json).expect("JSON");
    assert_eq!(frame["generation"], 1);
    let button = frame["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|el| el["label"] == "Snapshot")
        .expect("button");
    let x = button["click"][0].as_f64().expect("click x") as u32;
    let y = button["click"][1].as_f64().expect("click y") as u32;
    let start = ((y * width + x) * 4) as usize;
    assert_eq!(&pixels[start..start + 4], &[255, 0, 0, 255]);
}
