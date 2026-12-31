//! 仅接受当前文档发起、目标为无凭据 HTTP(S) 地址的表单。

use super::{Duration, Instant, Opening};

pub(super) fn reported(
    current: &str,
    url: &str,
    mut opening: Opening,
    activated: Option<Instant>,
) -> Option<Opening> {
    if opening.body.is_some() {
        // 与 DOM 的瞬时激活窗口一致。异步表单仍可携带手势，脚本不能凭空制造手势。
        opening.source.user_activated &=
            activated.is_some_and(|at| at.elapsed() < Duration::from_secs(5));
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
    let post = |source, target: &str, activated| {
        reported(
            current,
            target,
            Opening {
                source,
                body: Some(verve_dom::FormBody::default()),
                ..Default::default()
            },
            activated,
        )
    };
    let target = "https://accounts.test/choose";
    let submit = |source, target: &str| post(source, target, Some(Instant::now()));
    let untrusted = post(page_source(current, true), target, None).unwrap();
    assert!(!untrusted.source.user_activated);
    let nav = submit(page_source(current, true), target).unwrap();
    assert!(nav.source.user_activated);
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
