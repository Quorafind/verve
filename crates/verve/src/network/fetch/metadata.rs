//! 根据发起方、资源用途和当前跳生成浏览器请求头。生成值不进入脚本的 Headers，
//! 也不参与 CORS 预检字段计算，重定向时重新检查目标是否可信。

use boa_engine::Context;
use url::Url;

use super::{Hop, HostOptions, InternalFetch, ResourceType, referrer::trustworthy};
use crate::navigator::Identity;
use crate::origin::OriginValue;

const DOCUMENT_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// 跨源和跨站信息只能累积，不能在返回原站时消失。
enum SiteContext {
    Unknown,
    Direct,
    Page {
        origin: OriginValue,
        same_origin: bool,
    },
    CrossSite,
}

impl SiteContext {
    fn visit(&mut self, target: &Url) -> Option<&'static str> {
        match self {
            Self::Unknown => None,
            Self::Direct => Some("none"),
            Self::CrossSite => Some("cross-site"),
            Self::Page {
                origin,
                same_origin,
            } => {
                let to = OriginValue::from_url(target);
                if !origin.is_same_site(&to) {
                    *self = Self::CrossSite;
                    return Some("cross-site");
                }
                *same_origin &= origin.is_same_origin(&to);
                Some(if *same_origin {
                    "same-origin"
                } else {
                    "same-site"
                })
            }
        }
    }
}

pub(super) struct Metadata {
    mode: &'static str,
    destination: Option<&'static str>,
    site: SiteContext,
    user_activated: bool,
}

impl Metadata {
    pub(super) fn new(how: &InternalFetch, mode: &str, host: Option<&HostOptions>) -> Self {
        use ResourceType::*;
        let destination = match how.resource_type {
            MainFrame => Some("document"),
            SubFrame => Some("iframe"),
            Stylesheet => Some("style"),
            Script => Some("script"),
            Image => Some("image"),
            Font => Some("font"),
            Object => Some("object"),
            Xhr | Ping => Some("empty"),
            CspReport => Some("report"),
            // 当前宿主没有区分 audio 和 video。
            Media | WebSocket | Other => None,
        };
        let cors = host.is_some_and(|h| h.cors) || how.client.is_some();
        let mode = match how.resource_type {
            MainFrame | SubFrame => "navigate",
            WebSocket => "websocket",
            Script | Stylesheet | Image | Font | Media | Object if !cors => "no-cors",
            _ => match mode {
                "same-origin" => "same-origin",
                "no-cors" => "no-cors",
                _ => "cors",
            },
        };
        let user_activated = host.is_some_and(|h| h.user_activated) && mode == "navigate";
        let origin = how
            .client
            .as_ref()
            .map(|c| c.origin.as_str())
            .or(how.initiator.as_deref());
        let site = match origin {
            Some(value) => match OriginValue::parse(value) {
                Some(origin) => SiteContext::Page {
                    origin,
                    same_origin: true,
                },
                None => SiteContext::CrossSite,
            },
            None if user_activated && how.resource_type == MainFrame => SiteContext::Direct,
            None => SiteContext::Unknown,
        };
        Self {
            mode,
            destination,
            site,
            user_activated,
        }
    }

    fn apply(
        &mut self,
        url: &Url,
        preflight: bool,
        identity: &Identity,
        override_agent: bool,
        set: &mut impl FnMut(&str, &str),
    ) {
        let accept = match self.destination {
            Some("document" | "iframe") if !preflight => DOCUMENT_ACCEPT,
            Some("style") if !preflight => "text/css,*/*;q=0.1",
            Some("image") if !preflight => "image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            _ => "*/*",
        };
        set("accept", accept);
        set("accept-language", &identity.accept_language());
        if !preflight && self.destination == Some("document") {
            // 主文档可以边接收边解析。保留 RFC 9218 的默认紧急度。
            set("priority", "i");
        }
        let site = self.site.visit(url);
        if !trustworthy(url) {
            return;
        }
        set("sec-fetch-mode", if preflight { "cors" } else { self.mode });
        if let Some(destination) = self.destination {
            set("sec-fetch-dest", destination);
        }
        if let Some(site) = site {
            set("sec-fetch-site", site);
        }
        if !preflight && self.user_activated {
            set("sec-fetch-user", "?1");
        }
        // 只发送低熵提示。调用方覆盖 UA 时不能附带默认产品的品牌。
        if url.scheme() == "https" && !override_agent && !identity.agent().sec_ch_ua.is_empty() {
            set("sec-ch-ua", &identity.agent().sec_ch_ua);
            set("sec-ch-ua-mobile", "?0");
            set("sec-ch-ua-platform", Identity::platform_header());
        }
    }
}

impl Hop {
    pub(super) fn wire_list(
        &mut self,
        list: Vec<(String, String)>,
        agent: Option<&str>,
        cx: &Context,
    ) -> Vec<(String, String)> {
        let mut joined: Vec<(String, String)> = Vec::with_capacity(list.len() + 12);
        for (name, value) in list {
            if let Some((_, old)) = joined.iter_mut().find(|(n, _)| *n == name) {
                old.push_str(", ");
                old.push_str(&value);
            } else {
                joined.push((name, value));
            }
        }
        let override_agent = agent.is_some() || joined.iter().any(|(n, _)| n == "user-agent");
        let mut set = |name: &str, value: &str| {
            if !joined.iter().any(|(n, _)| n == name) {
                joined.push((name.to_owned(), value.to_owned()));
            }
        };
        if let Some(metadata) = &mut self.metadata {
            let shared = crate::shared(cx);
            let identity = shared.navigator.borrow();
            // 导航没有 CORS 客户端。逐跳生成 Origin，POST 转为 GET 后不再携带。
            if metadata.mode == "navigate" && self.method == "POST" && !self.preflight {
                let origin = match &metadata.site {
                    SiteContext::Page { origin, .. } if !self.cross_origin_redirect => {
                        origin.serialize()
                    }
                    _ => "null".to_owned(),
                };
                let downgrade = !trustworthy(&self.url)
                    && Url::parse(&origin).is_ok_and(|from| trustworthy(&from));
                set("origin", if downgrade { "null" } else { &origin });
            }
            metadata.apply(
                &self.url,
                self.preflight,
                &identity,
                override_agent,
                &mut set,
            );
            set("user-agent", agent.unwrap_or(&identity.agent().value));
        } else {
            // 通用 fetch 保留原有的 undici 默认值。
            set("accept", "*/*");
            set("accept-language", "*");
            set("sec-fetch-mode", "cors");
            set("user-agent", agent.unwrap_or("Verve"));
        }
        set("accept-encoding", "gzip, deflate, br");
        if !self.preflight {
            match &self.body {
                Some(bytes) => set("content-length", &bytes.len().to_string()),
                None if matches!(self.method.as_str(), "POST" | "PUT" | "PATCH") => {
                    set("content-length", "0")
                }
                None => {}
            }
        }
        joined
    }
}
