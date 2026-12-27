use super::*;

fn page(html: &str) -> WebPageGuest {
    let mut guest = tests::headless_guest(true);
    guest
        .document
        .load_html(&mut guest.runtime, "https://site.test/", html);
    guest.collect_load_events();
    guest
}

fn navigations(guest: &mut WebPageGuest) -> Vec<String> {
    guest
        .pending_events
        .drain(..)
        .filter_map(|event| match event {
            TabEvent::Committed { url } => Some(format!("commit {url}")),
            TabEvent::InPageUrl { url } => Some(url),
            TabEvent::LoadFinished => Some("loaded".into()),
            _ => None,
        })
        .collect()
}

#[test]
fn inline_spa_navigation_stays_between_commit_and_load_including_identical_pushes() {
    let mut guest = page(
        r#"<!doctype html><script>
            history.pushState({n:1}, '', '/first');
            history.pushState({n:2}, '', '/first');
            history.replaceState({n:3}, '', '/last');
        </script>"#,
    );
    guest.tick();
    assert_eq!(
        navigations(&mut guest),
        [
            "commit https://site.test/",
            "https://site.test/first",
            "https://site.test/first",
            "https://site.test/last",
            "loaded",
        ]
    );
    assert_eq!(guest.url, "https://site.test/last");
    guest.collect_load_events();
    assert!(navigations(&mut guest).is_empty());
}

#[test]
fn one_turn_keeps_intermediate_hash_and_traversal_even_when_final_url_is_unchanged() {
    let mut guest = page("<!doctype html><body></body>");
    guest.tick();
    guest.pending_events.clear();
    guest
        .eval_string(
            r#"
        history.pushState(null, '', '/first');
        location.hash = 'anchor';
        history.back();
        history.forward();
        history.go(-2);
        history.back();
        try { history.pushState(null, '', 'https://other.test/'); } catch (_) {}
        "#,
        )
        .expect("history script");
    guest.collect_load_events();
    assert_eq!(
        navigations(&mut guest),
        [
            "https://site.test/first",
            "https://site.test/first#anchor",
            "https://site.test/first",
            "https://site.test/first#anchor",
            "https://site.test/",
        ]
    );
    // popstate 监听器会异步触发，不能为同一次遍历二次上报。
    guest.tick();
    assert!(navigations(&mut guest).is_empty());
}
