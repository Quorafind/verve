use std::time::Duration;

use verve_browser::discard::{Background, Policy};
use verve_browser::history::{History, fallback_title};
use verve_browser::url_bar::START_URL;

fn bg(index: usize, secs: u64) -> Background {
    Background {
        index,
        hidden_for: Duration::from_secs(secs),
    }
}

#[test]
fn discard_policy_respects_zero_live_idle_cap_and_exact_boundary() {
    // When live=0, every background tab uses grace (capped by idle).
    let zero_live = Policy {
        live: 0,
        grace: Duration::from_secs(30),
        idle: Duration::from_secs(120),
    };
    assert_eq!(zero_live.pick(&[bg(0, 30), bg(1, 29)]), vec![0]);
    assert_eq!(
        zero_live.next_due(&[bg(0, 30), bg(1, 29)]),
        Some(Duration::ZERO)
    );
    assert_eq!(
        zero_live.next_due(&[bg(1, 29)]),
        Some(Duration::from_secs(1))
    );

    // When idle < grace, allowance clamps to idle even for non-recent tabs.
    let short_idle = Policy {
        live: 1,
        grace: Duration::from_secs(600),
        idle: Duration::from_secs(45),
    };
    let mut picked = short_idle.pick(&[bg(0, 45), bg(1, 45), bg(2, 10)]);
    picked.sort_unstable();
    assert_eq!(picked, vec![0, 1]);
    assert_eq!(
        short_idle.next_due(&[bg(2, 10)]),
        Some(Duration::from_secs(35))
    );
}

#[test]
fn history_handles_duplicate_push_replace_title_and_redirect_updates() {
    // Empty history replace pushes initial entry.
    let mut empty = History::default();
    assert!(empty.current().is_none());
    empty.replace("https://first.test/".into());
    assert_eq!(
        empty.current().map(|e| (e.url.as_str(), e.title.as_str())),
        Some(("https://first.test/", "first.test"))
    );

    // Pushing the same URL is a no-op (does not duplicate history entries).
    let mut h = History::new("https://alpha.test/1".into());
    h.push("https://alpha.test/1".into());
    assert!(!h.can_back());

    // Blank/whitespace titles are ignored; real titles override fallback.
    h.update_title("   ".into());
    assert_eq!(h.current().unwrap().title, "alpha.test");
    h.update_url("https://redirected.test/1".into());
    assert_eq!(
        h.current().unwrap().title,
        "redirected.test",
        "fallback title follows redirect URL"
    );

    h.update_title("  Real Page Title  ".into());
    assert_eq!(h.current().unwrap().title, "Real Page Title");
    h.update_url("https://redirected.test/2".into());
    assert_eq!(
        h.current().unwrap().title,
        "Real Page Title",
        "explicit page title is preserved across pushState/redirect"
    );

    // Replace swaps URL in place without extending stack.
    h.push("https://beta.test/".into());
    assert!(h.can_back());
    h.replace("https://gamma.test/".into());
    assert_eq!(h.current().unwrap().url, "https://gamma.test/");
    assert_eq!(h.back().as_deref(), Some("https://redirected.test/2"));
    assert_eq!(h.forward().as_deref(), Some("https://gamma.test/"));

    // Fallback title formatting rules.
    assert_eq!(fallback_title(START_URL), "New Tab");
    assert_eq!(fallback_title(""), "New Tab");
    assert_eq!(
        fallback_title("https://sub.example.org/p"),
        "sub.example.org"
    );
    assert_eq!(fallback_title("about:blank"), "about:blank");
}
