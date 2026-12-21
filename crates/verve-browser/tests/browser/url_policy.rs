use std::sync::Arc;
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{PageConfig, TabAction, TabInit, TabSession, WebPageGuest};
use verve_browser::url_bar::{START_URL, escape_html, is_allowed_navigation, normalize_input};
use verve_layout::HeadlessMeasurer;

#[test]
fn url_normalization_and_scheme_policy_block_disallowed_schemes() {
    assert_eq!(normalize_input("ABOUT:BLANK"), "about:blank");
    assert_eq!(normalize_input("VERVE://START"), START_URL);
    assert_eq!(
        normalize_input("http://example.com/a"),
        "http://example.com/a"
    );
    assert_eq!(
        normalize_input("data:text/html,<h1>hi</h1>"),
        "data:text/html,<h1>hi</h1>"
    );
    assert_eq!(
        normalize_input("[::1]:8080/health"),
        "http://[::1]:8080/health"
    );
    assert_eq!(
        normalize_input("sub.domain.dev:8443/app"),
        "https://sub.domain.dev:8443/app"
    );
    // Leading/trailing dots or spaces fall back to search instead of bogus URLs.
    assert!(normalize_input(".leadingdot.com").starts_with("https://duckduckgo.com/?q="));
    assert!(normalize_input("trailingdot.").starts_with("https://duckduckgo.com/?q="));

    // Local filesystem and dangerous schemes are never allowed for navigation.
    for blocked in [
        "file:///etc/passwd",
        "file:///C:/Windows/win.ini",
        "javascript:alert(1)",
        "vbscript:msgbox(1)",
        "ftp://example.com/archive.tar",
        "chrome://settings",
        "ws://localhost:9000",
        "blob:https://example.com/1234",
    ] {
        assert!(
            !is_allowed_navigation(blocked),
            "must block disallowed scheme: {blocked}"
        );
    }

    for allowed in [
        "about:blank",
        "ABOUT:BLANK",
        START_URL,
        "http://127.0.0.1:8080/",
        "https://example.com/",
        "data:text/plain,hello",
    ] {
        assert!(
            is_allowed_navigation(allowed),
            "must allow safe navigation: {allowed}"
        );
    }

    assert_eq!(
        escape_html(r#"<a href="x&y">'z'</a>"#),
        "&lt;a href=&quot;x&amp;y&quot;&gt;&#39;z&#39;&lt;/a&gt;"
    );
}

#[test]
fn guest_blocks_disallowed_schemes_with_err_disallowed_url_scheme_error_page() {
    let mut guest = WebPageGuest::new(PageConfig {
        viewport: (800., 600.),
        scale: 1.,
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        frame_waker: None,
        live_videos: None,
    });

    for bad_url in [
        "file:///C:/Windows/win.ini",
        "javascript:alert('<xss>')",
        "ftp://files.example.test/secret",
    ] {
        guest.load_url(bad_url);
        let text = guest
            .eval_string("document.body.textContent")
            .expect("error page body");
        assert!(
            text.contains("ERR_DISALLOWED_URL_SCHEME") && text.contains("-301"),
            "expected ERR_DISALLOWED_URL_SCHEME (-301) for {bad_url}, got: {text}"
        );
        // Ensure script tags in blocked URLs are escaped and never execute.
        let scripts = guest
            .eval_string("String(document.querySelectorAll('script').length)")
            .expect("script count");
        assert_eq!(scripts, "0");
    }
}

#[test]
fn tab_session_ignores_disallowed_scheme_window_open_requests() {
    let mut tab = TabSession::new(TabInit {
        id: 501,
        url: "about:blank".into(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    let _ = tab.eval_blocking(
        "window.open('file:///etc/passwd', '_blank'); window.open('javascript:alert(1)', '_blank'); window.open('https://allowed.test/ok', '_blank'); 'done'".into(),
        Duration::from_secs(5),
    );

    let mut opened = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && opened.is_empty() {
        let (_, actions) = tab.poll();
        for action in actions {
            if let TabAction::OpenTab { url, .. } = action {
                opened.push(url);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(opened, vec!["https://allowed.test/ok".to_owned()]);
    tab.close();
}
