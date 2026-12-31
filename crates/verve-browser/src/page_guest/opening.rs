//! 一次加载由谁发起，以及随它提交的表单内容。

use verve::browser_net::{PageReferrer, RequestSource};
use verve_dom::FormBody;

use super::TabEvent;

/// 表单内容的上限，与页面 `fetch` 上传的上限相同。
pub(super) const MAX_FORM: usize = 32 * 1024 * 1024;
pub(super) const FORM_TOO_LARGE: &str = "This form is too large to send. The limit is 32 MB.";

/// 默认值表示没有用户操作的宿主入口，例如恢复标签。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct Opening {
    pub source: RequestSource,
    /// 用 `POST` 提交的表单内容。刷新和后退只重新请求地址，不会再次提交。
    pub body: Option<FormBody>,
    /// `window.open` 申请的跨进程子窗口句柄，须由宿主通过 `WindowBroker::claim_child` 核验。
    #[cfg_attr(feature = "renderer-process", serde(default))]
    pub window_handle: Option<u64>,
    /// 宿主签发的打开者逻辑窗口句柄（仅由宿主写入，渲染进程上报的值一律丢弃）。
    #[cfg_attr(feature = "renderer-process", serde(default))]
    pub opener_window: Option<u64>,
}

impl From<RequestSource> for Opening {
    fn from(source: RequestSource) -> Self {
        Self {
            source,
            body: None,
            window_handle: None,
            opener_window: None,
        }
    }
}

impl Opening {
    /// 地址栏、书签、命令和启动参数等宿主入口。
    pub fn direct(user_activated: bool) -> Self {
        RequestSource {
            user_activated,
            ..Default::default()
        }
        .into()
    }

    /// 后退、前进和刷新重新请求一条历史记录，沿用它当初的来源。
    pub(super) fn revisit(user_activated: bool, referrer: Option<PageReferrer>) -> Self {
        RequestSource {
            origin: None,
            user_activated,
            referrer,
        }
        .into()
    }

    /// 核对页面进程报告的内容。内容过大时整条作废，改成不带内容的请求会是另一个操作。
    pub(super) fn reported(self) -> Option<Self> {
        let Self {
            source,
            body,
            window_handle,
            opener_window: _,
        } = self;
        if body.as_ref().is_some_and(|b| b.bytes.len() > MAX_FORM) {
            return None;
        }
        let source = reported(source);
        Some(Self {
            source,
            body,
            window_handle,
            opener_window: None,
        })
    }
}

/// 渲染进程只可报告序列化后的源，不能将缺失或异常的来源解释为宿主手势。
/// `Referer` 只能出自同一个源，否则页面进程可以冒充别的网站。
pub(super) fn reported(source: RequestSource) -> RequestSource {
    let known = |origin: &str| {
        origin == "null"
            || url::Url::parse(origin).is_ok_and(|url| url.origin().ascii_serialization() == origin)
    };
    let Some(origin) = source.origin.filter(|origin| known(origin)) else {
        return RequestSource {
            origin: Some("null".into()),
            ..Default::default()
        };
    };
    let own = |page: &PageReferrer| {
        url::Url::parse(&page.url).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https") && url.origin().ascii_serialization() == origin
        })
    };
    RequestSource {
        referrer: source.referrer.filter(own),
        origin: Some(origin),
        user_activated: source.user_activated,
    }
}

impl TabEvent {
    /// 随事件送来的文件或表单内容。它们可能很大，由页面进程在事件之前分块发送。
    #[cfg(feature = "renderer-process")]
    pub(super) fn content(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Download(download) => download.file.as_mut().map(|file| &mut file.bytes),
            Self::NavigateRequest { opening, .. } | Self::OpenTab { opening, .. } => {
                opening.body.as_mut().map(|body| &mut body.bytes)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_page(origin: Option<&str>, url: &str) -> RequestSource {
        RequestSource {
            origin: origin.map(str::to_owned),
            user_activated: true,
            referrer: Some(PageReferrer {
                url: url.into(),
                policy: "unsafe-url".into(),
            }),
        }
    }

    #[test]
    fn a_page_is_only_referred_from_its_own_origin() {
        let own = from_page(Some("https://site.test"), "https://site.test/page?q=1");
        assert_eq!(reported(own.clone()), own);
        for (origin, url) in [
            ("https://site.test", "https://bank.test/page"),
            ("https://site.test", "http://site.test/page"),
            ("https://site.test", "invalid"),
            ("null", "data:text/html,page"),
        ] {
            let source = reported(from_page(Some(origin), url));
            assert_eq!(source.origin.as_deref(), Some(origin));
            assert!(source.user_activated);
            assert_eq!(source.referrer, None, "{origin} {url}");
        }
    }

    #[test]
    fn a_page_cannot_claim_a_direct_visit() {
        for origin in [None, Some("invalid"), Some("https://site.test/private")] {
            let source = reported(from_page(origin, "https://site.test/private"));
            assert_eq!(source.origin.as_deref(), Some("null"));
            assert!(!source.user_activated && source.referrer.is_none());
        }
    }

    #[test]
    fn a_form_over_the_limit_is_not_sent_without_its_content() {
        let form = |size| Opening {
            source: from_page(Some("https://site.test"), "https://site.test/"),
            body: Some(FormBody {
                content_type: "text/plain".into(),
                bytes: vec![0; size],
            }),
            window_handle: None,
            opener_window: None,
        };
        assert!(form(MAX_FORM).reported().is_some());
        assert_eq!(form(MAX_FORM + 1).reported(), None);
    }
}
