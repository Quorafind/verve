//! 网页发起的导航只能使用所属文档的来源。宿主在替换文档和历史之前检查。

use super::{FormPost, RequestSource, is_allowed_navigation};

// 表单正文只随本次导航交给新文档，不进入历史、会话恢复或刷新路径。
pub(super) struct PendingNavigation {
    pub(super) url: String,
    pub(super) replace: bool,
    pub(super) source: RequestSource,
    pub(super) post: Option<FormPost>,
}

// 在替换历史前只取发起文档的源。无法解析的来源也不能被误认成地址栏直达。
pub(super) fn page_source(url: &str, user_activated: bool) -> RequestSource {
    let origin = url::Url::parse(url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "null".into());
    RequestSource {
        origin: Some(origin),
        user_activated,
    }
}

// 渲染进程只可报告序列化后的源，不能将缺失或异常的来源解释为宿主手势。
pub(super) fn renderer_source(source: RequestSource) -> RequestSource {
    if let Some(origin) = source.origin.as_deref()
        && (origin == "null"
            || url::Url::parse(origin)
                .is_ok_and(|url| url.origin().ascii_serialization() == origin))
    {
        return source;
    }
    RequestSource {
        origin: Some("null".into()),
        user_activated: false,
    }
}

impl PendingNavigation {
    pub(super) fn from_renderer(
        current: &str,
        url: String,
        replace: bool,
        source: RequestSource,
        post: Option<FormPost>,
    ) -> Option<Self> {
        if !is_allowed_navigation(&url) {
            return None;
        }
        let source = renderer_source(source);
        if post.is_some() {
            // 只处理顶层表单。禁用带凭据的目标，且不允许借用其他站点的 Origin。
            let target = url::Url::parse(&url).ok()?;
            if !matches!(target.scheme(), "http" | "https")
                || !target.username().is_empty()
                || target.password().is_some()
                || source.origin != page_source(current, false).origin
            {
                return None;
            }
        }
        Some(Self {
            url,
            replace,
            source,
            post,
        })
    }
}

#[cfg(all(test, feature = "renderer-process"))]
#[test]
fn form_navigation_uses_the_current_document_origin_and_a_web_destination() {
    let current = "https://forum.test/login";
    let submit = |source, target: &str| {
        let body = serde_json::from_str::<FormPost>(r#""name=value""#).unwrap();
        PendingNavigation::from_renderer(current, target.into(), false, source, Some(body))
    };
    let target = "https://accounts.test/choose";
    let nav = submit(page_source(current, true), target).unwrap();
    assert_eq!(nav.url, target);
    assert_eq!(nav.source.origin.as_deref(), Some("https://forum.test"));
    assert!(nav.post.is_some());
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
