use verve::browser_net::PageReferrer;

use super::*;

fn init(url: &str) -> TabInit {
    TabInit {
        id: 81,
        url: url.into(),
        viewport: (640., 480., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(verve_layout::HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    }
}

#[test]
fn start_color_follows_the_workspace_without_navigating_or_restyling_other_pages() {
    let mut workspace = crate::workspace::Workspace::default();
    workspace.current_mut().color = SpaceColor::Pine;
    let mut tab = init(START_URL).open(
        &workspace,
        crate::workspace::Tier::Pinned(None),
        String::new(),
        false,
        Opening::default(),
    );
    let accent = |tab: &TabSession| {
        tab.eval_blocking(
            "getComputedStyle(document.documentElement).getPropertyValue('--accent').trim()".into(),
            Duration::from_secs(3),
        )
        .expect("read start page palette")
    };
    let generation = tab.generation();
    assert_eq!(accent(&tab), "#107663");
    tab.set_start_color(SpaceColor::Rose);
    assert_eq!(accent(&tab), "#b13f67");
    tab.set_dark(true);
    assert_eq!(accent(&tab), "#ff9fc2");
    tab.set_start_color(SpaceColor::Iris);
    assert_eq!(accent(&tab), "#b6aaff");
    assert_eq!(tab.generation(), generation);
    tab.navigate("about:blank".into(), false);
    tab.set_start_color(SpaceColor::Clay);
    assert_eq!(accent(&tab), "");
    assert!(tab.back());
    assert_eq!(accent(&tab), "#f5b081");
}

#[test]
fn workspace_session_applies_policies_before_first_show_and_locks_the_profile() {
    let mut workspace = crate::workspace::Workspace::default();
    workspace.reduce_motion = true;
    workspace.previews.shift_click = false;
    let mut tab = init("verve://settings").open(
        &workspace,
        crate::workspace::Tier::Pinned(None),
        "Old title".into(),
        true,
        Opening::direct(true),
    );
    assert!(tab.is_discarded() && tab.pinned && tab.reduce_motion && !tab.shift_click);
    assert!(tab.bind_unused_profile(&BrowserCookies::new()));
    tab.set_visible(true);
    assert_native(&mut tab, InternalPage::Settings);
    assert!(!tab.bind_unused_profile(&BrowserCookies::new()));
}

fn assert_native(tab: &mut TabSession, page: InternalPage) {
    assert_eq!(tab.internal_page(), Some(page));
    assert_eq!(tab.url(), page.url());
    assert_eq!(tab.title(), page.title());
    assert!(!tab.is_loading());
    assert!(!tab.is_discarded());
    assert!(tab.renderer.is_none());
    assert!(!tab.committed);
    let (view, actions) = tab.poll();
    assert!(view.is_none() && actions.is_empty());
}

#[test]
fn native_history_restores_without_creating_a_web_guest() {
    let mut tab = TabSession::new_discarded(init("VERVE://Settings/"));
    tab.restored("Old page title".into());
    assert_eq!(tab.url(), "verve://settings");
    assert_eq!(tab.title(), "Settings");
    assert_eq!(tab.internal_page(), Some(InternalPage::Settings));
    assert!(tab.is_discarded());
    assert_eq!(tab.generation(), 0);
    tab.set_visible(true);
    assert_native(&mut tab, InternalPage::Settings);
    tab.navigate("verve://flags/".into(), false);
    assert_native(&mut tab, InternalPage::Flags);
    tab.navigate("verve://flag".into(), false);
    assert!(tab.back());
    assert_native(&mut tab, InternalPage::Settings);
    assert!(!tab.can_back());
    assert!(tab.forward());
    let generation = tab.generation();
    tab.reload();
    assert_eq!(tab.generation(), generation + 1);
    assert_native(&mut tab, InternalPage::Flags);
    tab.navigate("verve://settings/storage".into(), true);
    assert_native(&mut tab, InternalPage::Storage);
    assert!(tab.back());
    assert_native(&mut tab, InternalPage::Settings);
}

#[test]
fn crossing_the_native_boundary_retires_and_recreates_the_web_guest() {
    let mut tab = TabSession::new(init("about:blank"));
    assert!(tab.renderer.is_some());
    let generation = tab.generation();
    let frames = tab.live_videos.clone();
    tab.navigate_with_activation("verve://settings/protection".into(), false, true);
    assert_eq!(tab.generation(), generation + 1);
    assert!(!Arc::ptr_eq(&frames, &tab.live_videos));
    assert_native(&mut tab, InternalPage::Protection);
    assert!(tab.back());
    assert!(tab.renderer.is_some());
    assert_eq!(tab.internal_page(), None);
    assert_eq!(tab.url(), "about:blank");
    assert!(tab.forward());
    assert_native(&mut tab, InternalPage::Protection);
}

fn from_page(url: &str) -> RequestSource {
    let page = url::Url::parse(url).unwrap();
    RequestSource {
        origin: Some(page.origin().ascii_serialization()),
        user_activated: true,
        referrer: Some(PageReferrer {
            url: page.into(),
            policy: String::new(),
        }),
    }
}

#[test]
fn renderer_navigation_keeps_the_initiator_and_cannot_claim_a_direct_visit() {
    let mut tab = TabSession::new_discarded(init("https://top.test/"));
    let mut nav = None;
    let mut reload = None;
    let mut actions = Vec::new();
    let source = from_page("https://frame.test/page");
    tab.apply_event(
        TabEvent::NavigateRequest {
            url: "https://target.test/page".into(),
            replace: true,
            opening: source.clone().into(),
        },
        &mut actions,
        &mut nav,
        &mut reload,
    );
    assert_eq!(nav.take().unwrap().2, source.into());
    for origin in [
        None,
        Some("invalid".into()),
        Some("https://site.test/private".into()),
    ] {
        tab.apply_event(
            TabEvent::ReloadRequest {
                source: RequestSource {
                    origin,
                    user_activated: true,
                    referrer: None,
                },
            },
            &mut actions,
            &mut nav,
            &mut reload,
        );
        let source = reload.take().unwrap();
        assert_eq!(source.origin.as_deref(), Some("null"));
        assert!(!source.user_activated);
    }
}

#[test]
fn guest_events_cannot_install_native_routes_in_the_session_or_history() {
    let mut tab = TabSession::new_discarded(init("https://site.test/"));
    let mut actions = Vec::new();
    let mut nav = None;
    let mut reload = None;
    let raw = "VERVE://Flags/";
    for event in [
        TabEvent::TitleChanged("Settings".into()),
        TabEvent::NavigateRequest {
            url: raw.into(),
            replace: true,
            opening: from_page(tab.url()).into(),
        },
        TabEvent::OpenTab {
            url: raw.into(),
            opening: from_page(tab.url()).into(),
        },
        TabEvent::Peek {
            url: raw.into(),
            opening: from_page(tab.url()).into(),
        },
        TabEvent::Committed { url: raw.into() },
        TabEvent::InPageUrl { url: raw.into() },
        TabEvent::LoadFailed {
            url: raw.into(),
            code: 400,
            description: String::new(),
        },
    ] {
        tab.apply_event(event, &mut actions, &mut nav, &mut reload);
        assert_eq!(tab.internal_page(), None);
        assert_eq!(tab.url(), "https://site.test/");
        assert!(!tab.can_back());
        assert!(actions.is_empty() && nav.is_none() && reload.is_none());
    }
}
