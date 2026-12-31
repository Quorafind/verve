//! 仅接受当前文档发起、目标为无凭据 HTTP(S) 地址的表单。

use super::Opening;

pub(super) fn reported(current: &str, url: &str, opening: Opening) -> Option<Opening> {
    if opening.body.is_some() {
        let target = url::Url::parse(url).ok()?;
        let origin = url::Url::parse(current)
            .ok()?
            .origin()
            .ascii_serialization();
        if !matches!(target.scheme(), "http" | "https")
            || !target.username().is_empty()
            || target.password().is_some()
            || opening.source.origin.as_deref() != Some(origin.as_str())
        {
            return None;
        }
    }
    opening.reported()
}

#[test]
fn form_navigation_uses_the_current_document_origin_and_a_web_destination() {
    use verve::browser_net::RequestSource;

    let current = "https://forum.test/login";
    let page_source = |url: &str, user_activated| RequestSource {
        origin: Some(url::Url::parse(url).unwrap().origin().ascii_serialization()),
        user_activated,
        ..Default::default()
    };
    let submit = |source, target: &str| {
        reported(
            current,
            target,
            Opening {
                source,
                body: Some(verve_dom::FormBody::default()),
                ..Default::default()
            },
        )
    };
    let target = "https://accounts.test/choose";
    let nav = submit(page_source(current, true), target).unwrap();
    assert_eq!(nav.source.origin.as_deref(), Some("https://forum.test"));
    assert!(nav.body.is_some());
    assert!(submit(page_source("https://other.test", true), target).is_none());
    assert!(submit(RequestSource::default(), target).is_none());
    for invalid in [
        "about:blank",
        "verve://start",
        "https://name@forum.test/login",
    ] {
        assert!(submit(page_source(current, true), invalid).is_none());
    }
}
