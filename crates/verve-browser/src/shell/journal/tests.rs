use super::*;

#[test]
fn current_query_alone_can_replace_the_visible_rows() {
    let workspace = Workspace::default();
    let profile = workspace.current().profile;
    let mut search = Search::new(profile, "Example", false);
    search.pending = Some(4);
    for (mode, request) in [(Some(false), 3), (Some(true), 4), (None, 4)] {
        assert!(
            search
                .receive(&workspace, mode, request, Ok(HistoryPage::default()))
                .is_none()
        );
        assert_eq!(search.pending, Some(4));
    }
    let page = HistoryPage {
        entries: vec![visit_for(&workspace)],
        next: Some(10),
        skipped: 0,
    };
    let rows = search
        .receive(&workspace, Some(false), 4, Ok(page))
        .unwrap();
    assert_eq!(rows[0].title, "Example");
    assert!(rows[0].detail.contains(&workspace.current().name));
    assert_eq!(rows[1].title, "Older results");
    assert_eq!(search.choice(1), Some(Choice::Older(10)));
    assert_eq!(search.select(profile, Some(true), 1), None);
    assert!(search.cursors.is_empty());
    assert_eq!(
        search.select(profile, Some(false), 1),
        Some(Choice::Older(10))
    );
    assert_eq!(search.cursors, vec![10]);
    assert_eq!(search.select(profile, Some(false), 2), Some(Choice::Newer));
    assert!(search.cursors.is_empty());
    assert_eq!(search.pending, None);
}

fn visit_for(workspace: &Workspace) -> Visit {
    let space = workspace.current();
    Visit::new(
        space.profile,
        space.id,
        8,
        VisitKind::Navigate,
        "https://example.org/",
        "Example",
    )
}

#[test]
fn unavailable_storage_clears_previous_selection() {
    let workspace = Workspace::default();
    let mut search = Search::new(workspace.current().profile, "", false);
    search.page.entries.push(visit_for(&workspace));
    assert!(search.choice(0).is_some());
    assert_eq!(search.request(None).title, "Search unavailable");
    assert_eq!(search.choice(0), None);
}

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
