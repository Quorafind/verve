//! 宿主侧跨进程 iframe / 子资源安全策略网关（零信任渲染子进程）。
//!
//! 在响应体离开宿主进程之前权威执行：
//! 1. `Sec-Fetch-Dest` / `Sec-Fetch-Mode` / `Sec-Fetch-Site` 剥离与宿主权威签发；
//! 2. `SameSite` Cookie 上下文判定（跨站 `<iframe>` 严格禁发 `Strict`/`Lax` Cookie）；
//! 3. `X-Frame-Options` 与 `Content-Security-Policy: frame-ancestors` 宿主拦截（覆盖整条祖先链）；
//! 4. `Cross-Origin-Resource-Policy` (`same-origin` / `same-site`) 宿主响应拦截；
//! 5. OOPIF 主帧跨源 3xx 重定向检测，供宿主触发进程切换而非在旧源进程中接收新源响应体。

use url::Url;
use verve::browser_net::ResourceType;
use verve::origin::OriginValue;
use verve_dom::{FramingRefusal, SandboxFlags, check_framing_policy};

use super::Headers;
use crate::cookies::SameSiteContext;

/// 每个渲染进程在宿主侧持有的不可变安全上下文。
#[derive(Clone, Debug, Default)]
pub(crate) struct FrameSecurityContext {
    /// 当前进程是否为独立跨源 `<iframe>`（OOPIF）。
    pub is_subframe: bool,
    /// 自父帧向顶层帧排列的宿主权威祖先源列表；`None` 表示不透明源（如无 `allow-same-origin` 沙箱）。
    pub ancestor_origins: Vec<Option<Url>>,
    /// 自祖先帧单调收紧继承的 `SandboxFlags`。
    pub sandbox: SandboxFlags,
    /// 顶层文档的站点标识（`OriginValue::site()`），用于判定第一方/第三方上下文。
    pub top_level_site: Option<String>,
}

impl FrameSecurityContext {
    /// 普通顶层标签页默认上下文。
    pub(crate) fn top_level(committed_url: &str) -> Self {
        Self {
            is_subframe: false,
            ancestor_origins: Vec::new(),
            sandbox: SandboxFlags::NONE,
            top_level_site: site_of_str(committed_url),
        }
    }

    /// 根据当前已提交 URL 刷新顶层站点（仅在顶层主帧导航提交后调用）。
    pub(crate) fn update_top_level(&mut self, committed_url: &str) {
        if !self.is_subframe {
            self.top_level_site = site_of_str(committed_url);
        }
    }

    /// 当前文档对脚本/Cookie 而言是否处于第三方（跨站或不透明沙箱）上下文。
    pub(crate) fn is_third_party(&self, doc_url: &str) -> bool {
        if !self.sandbox.allows_same_origin() {
            return true;
        }
        let Some(doc_site) = site_of_str(doc_url) else {
            return true;
        };
        if let Some(top) = &self.top_level_site
            && top != &doc_site
        {
            return true;
        }
        self.ancestor_origins
            .iter()
            .any(|anc| anc.as_ref().and_then(site_of_url).as_deref() != Some(doc_site.as_str()))
    }

    /// 计算出站 HTTP 请求对应的 `SameSite` Cookie 判定上下文。
    pub(crate) fn same_site_context(
        &self,
        request_url: &Url,
        method: &str,
        resource_type: ResourceType,
    ) -> SameSiteContext {
        if !self.sandbox.allows_same_origin() {
            return SameSiteContext::CrossSite;
        }
        let Some(req_site) = site_of_url(request_url) else {
            return SameSiteContext::CrossSite;
        };
        let ancestors_match = self
            .ancestor_origins
            .iter()
            .all(|anc| anc.as_ref().and_then(site_of_url).as_deref() == Some(req_site.as_str()));
        let top_matches = self
            .top_level_site
            .as_deref()
            .is_none_or(|top| top == req_site);
        if ancestors_match && top_matches {
            return SameSiteContext::SameSite;
        }
        if !self.is_subframe && resource_type == ResourceType::MainFrame && is_safe_method(method) {
            return SameSiteContext::TopLevelCrossSiteNavigation;
        }
        SameSiteContext::CrossSite
    }
}

/// 宿主网络网关在响应头阶段阻断响应的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HostResponseBlock {
    FramingRefused(FramingRefusal),
    CorpBlocked,
}

/// 剥离渲染子进程可能伪造的 `Sec-Fetch-*` 请求头，并由宿主按真实上下文权威签发。
/// 返回权威 `Sec-Fetch-Mode` 值（用于后续 CORP 响应校验）。
pub(crate) fn stamp_sec_fetch_headers(
    headers: &mut Headers,
    committed_url: &str,
    request_url: &Url,
    resource_type: ResourceType,
    ctx: &FrameSecurityContext,
) -> &'static str {
    let mut hinted_mode: Option<String> = None;
    headers.retain(|(name, value)| {
        if name.eq_ignore_ascii_case("sec-fetch-mode") {
            hinted_mode = Some(value.trim().to_ascii_lowercase());
            return false;
        }
        !name.to_ascii_lowercase().starts_with("sec-fetch-")
    });
    let dest = match resource_type {
        ResourceType::MainFrame if ctx.is_subframe => "iframe",
        ResourceType::MainFrame => "document",
        ResourceType::SubFrame => "iframe",
        ResourceType::Stylesheet => "style",
        ResourceType::Script => "script",
        ResourceType::Image => "image",
        ResourceType::Font => "font",
        ResourceType::Object => "object",
        ResourceType::CspReport => "report",
        ResourceType::Media => "video",
        ResourceType::Xhr | ResourceType::Ping | ResourceType::WebSocket | ResourceType::Other => {
            "empty"
        }
    };
    let mode: &'static str = match resource_type {
        ResourceType::MainFrame | ResourceType::SubFrame => "navigate",
        _ => match hinted_mode.as_deref() {
            Some("cors") => "cors",
            Some("same-origin") => "same-origin",
            Some("no-cors") => "no-cors",
            _ => match resource_type {
                ResourceType::Font | ResourceType::Xhr | ResourceType::Other => "cors",
                _ => "no-cors",
            },
        },
    };
    let site = compute_sec_fetch_site(committed_url, request_url, resource_type, ctx);
    headers.push(("Sec-Fetch-Dest".into(), dest.into()));
    headers.push(("Sec-Fetch-Mode".into(), mode.into()));
    headers.push(("Sec-Fetch-Site".into(), site.into()));
    mode
}

fn compute_sec_fetch_site(
    committed_url: &str,
    request_url: &Url,
    resource_type: ResourceType,
    ctx: &FrameSecurityContext,
) -> &'static str {
    if !ctx.sandbox.allows_same_origin() {
        return "cross-site";
    }
    let req_origin = OriginValue::from_url(request_url);
    if req_origin.is_opaque() {
        return "cross-site";
    }
    if ctx.is_subframe && resource_type == ResourceType::MainFrame {
        return relation_to_ancestors(&ctx.ancestor_origins, &req_origin);
    }
    let Ok(committed) = Url::parse(committed_url) else {
        return "none";
    };
    let doc_origin = OriginValue::from_url(&committed);
    if doc_origin.is_opaque() {
        return "cross-site";
    }
    let mut relation = origin_relation(&doc_origin, &req_origin);
    if resource_type == ResourceType::SubFrame && !ctx.ancestor_origins.is_empty() {
        let anc_rel = relation_to_ancestors(&ctx.ancestor_origins, &req_origin);
        relation = stricter_relation(relation, anc_rel);
    }
    relation
}

fn relation_to_ancestors(ancestors: &[Option<Url>], target: &OriginValue) -> &'static str {
    if ancestors.is_empty() {
        return "none";
    }
    let mut rel = "same-origin";
    for anc in ancestors {
        let Some(anc_url) = anc else {
            return "cross-site";
        };
        let anc_origin = OriginValue::from_url(anc_url);
        rel = stricter_relation(rel, origin_relation(&anc_origin, target));
        if rel == "cross-site" {
            return "cross-site";
        }
    }
    rel
}

fn origin_relation(a: &OriginValue, b: &OriginValue) -> &'static str {
    if a.is_opaque() || b.is_opaque() {
        return "cross-site";
    }
    if a == b {
        return "same-origin";
    }
    if a.site().is_some() && a.site() == b.site() {
        return "same-site";
    }
    "cross-site"
}

fn stricter_relation(a: &'static str, b: &'static str) -> &'static str {
    match (a, b) {
        ("cross-site", _) | (_, "cross-site") => "cross-site",
        ("same-site", _) | (_, "same-site") => "same-site",
        _ => "same-origin",
    }
}

/// 在响应头到达宿主时权威执行 `X-Frame-Options`、CSP `frame-ancestors` 与 `CORP` 策略。
/// 必须在任何响应体转发给渲染进程之前调用。
pub(crate) fn check_response_security(
    status: u16,
    headers: &[(String, String)],
    request_url: &Url,
    committed_url: &str,
    resource_type: ResourceType,
    fetch_mode: &str,
    ctx: &FrameSecurityContext,
) -> Result<(), HostResponseBlock> {
    let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
    let is_subframe_nav = resource_type == ResourceType::SubFrame
        || (ctx.is_subframe && resource_type == ResourceType::MainFrame);
    if is_subframe_nav && !is_redirect {
        let mut ancestors = Vec::with_capacity(ctx.ancestor_origins.len() + 1);
        if resource_type == ResourceType::SubFrame {
            // 同进程子帧请求：当前文档本身即直接父祖先。
            let parent = if ctx.sandbox.allows_same_origin() {
                Url::parse(committed_url)
                    .ok()
                    .filter(|u| !OriginValue::from_url(u).is_opaque())
            } else {
                None
            };
            ancestors.push(parent);
        }
        ancestors.extend(ctx.ancestor_origins.iter().cloned());
        if !ancestors.is_empty()
            && let Some(refusal) = check_framing_policy(&ancestors, request_url, headers)
        {
            return Err(HostResponseBlock::FramingRefused(refusal));
        }
    }
    if !is_subframe_nav
        && resource_type != ResourceType::MainFrame
        && !is_redirect
        && fetch_mode == "no-cors"
    {
        check_corp(headers, request_url, committed_url, ctx)?;
    }
    Ok(())
}

fn check_corp(
    headers: &[(String, String)],
    request_url: &Url,
    committed_url: &str,
    ctx: &FrameSecurityContext,
) -> Result<(), HostResponseBlock> {
    let policy = headers
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("cross-origin-resource-policy"))
        .map(|(_, v)| v.trim().to_ascii_lowercase());
    let Some(policy) = policy else {
        return Ok(());
    };
    let req_origin = OriginValue::from_url(request_url);
    let doc_origin = if ctx.sandbox.allows_same_origin() {
        Url::parse(committed_url)
            .ok()
            .map(|u| OriginValue::from_url(&u))
    } else {
        None
    };
    match policy.as_str() {
        "same-origin" => {
            if doc_origin
                .as_ref()
                .is_none_or(|doc| doc.is_opaque() || doc != &req_origin)
            {
                return Err(HostResponseBlock::CorpBlocked);
            }
        }
        "same-site" => {
            let same_site = doc_origin.as_ref().is_some_and(|doc| {
                !doc.is_opaque()
                    && !req_origin.is_opaque()
                    && doc.site().is_some()
                    && doc.site() == req_origin.site()
            });
            if !same_site {
                return Err(HostResponseBlock::CorpBlocked);
            }
        }
        _ => {}
    }
    Ok(())
}

/// 若 OOPIF 主帧导航收到跨源 3xx 重定向，返回解析后的目标 URL 供宿主触发进程切换。
pub(crate) fn cross_origin_redirect_target(
    status: u16,
    headers: &[(String, String)],
    request_url: &Url,
) -> Option<Url> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let (_, loc) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))?;
    let target = request_url.join(loc.trim()).ok()?;
    let from_origin = OriginValue::from_url(request_url);
    let to_origin = OriginValue::from_url(&target);
    (from_origin != to_origin).then_some(target)
}

fn is_safe_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
        || method.eq_ignore_ascii_case("HEAD")
        || method.eq_ignore_ascii_case("OPTIONS")
        || method.eq_ignore_ascii_case("TRACE")
}

fn site_of_url(url: &Url) -> Option<String> {
    OriginValue::from_url(url).site()
}

fn site_of_str(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    site_of_url(&url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn host_blocks_xfo_and_csp_frame_ancestors_across_multi_hop_ancestors() {
        let bank = url("https://bank.example/widget");
        let mid = Some(url("https://bank.example/middle"));
        let evil_top = Some(url("https://evil.example/"));
        let ctx = FrameSecurityContext {
            is_subframe: true,
            ancestor_origins: vec![mid, evil_top],
            sandbox: SandboxFlags::NONE,
            top_level_site: Some("https://evil.example".into()),
        };

        // X-Frame-Options: SAMEORIGIN must inspect ALL ancestors, not only direct parent!
        let xfo = vec![("X-Frame-Options".into(), "SAMEORIGIN".into())];
        assert!(matches!(
            check_response_security(
                200,
                &xfo,
                &bank,
                bank.as_str(),
                ResourceType::MainFrame,
                "navigate",
                &ctx
            ),
            Err(HostResponseBlock::FramingRefused(
                FramingRefusal::FrameOptions { .. }
            ))
        ));

        // CSP frame-ancestors overrides XFO when explicitly allowing both ancestors.
        let csp_allow = vec![
            ("X-Frame-Options".into(), "DENY".into()),
            (
                "Content-Security-Policy".into(),
                "frame-ancestors 'self' https://evil.example".into(),
            ),
        ];
        assert!(
            check_response_security(
                200,
                &csp_allow,
                &bank,
                bank.as_str(),
                ResourceType::MainFrame,
                "navigate",
                &ctx
            )
            .is_ok()
        );

        // CSP frame-ancestors 'self' blocks because evil.example is an ancestor.
        let csp_deny = vec![(
            "Content-Security-Policy".into(),
            "frame-ancestors 'self'".into(),
        )];
        assert!(matches!(
            check_response_security(
                200,
                &csp_deny,
                &bank,
                bank.as_str(),
                ResourceType::MainFrame,
                "navigate",
                &ctx
            ),
            Err(HostResponseBlock::FramingRefused(
                FramingRefusal::FrameAncestors { .. }
            ))
        ));
    }

    #[test]
    fn host_stamps_authoritative_sec_fetch_and_blocks_spoofing() {
        let ctx = FrameSecurityContext {
            is_subframe: true,
            ancestor_origins: vec![Some(url("https://evil.example/"))],
            sandbox: SandboxFlags::NONE,
            top_level_site: Some("https://evil.example".into()),
        };
        let mut headers = vec![
            ("Sec-Fetch-Site".into(), "same-origin".into()),
            ("Sec-Fetch-Dest".into(), "document".into()),
            ("Sec-Fetch-User".into(), "?1".into()),
        ];
        let mode = stamp_sec_fetch_headers(
            &mut headers,
            "https://bank.example/",
            &url("https://bank.example/embed"),
            ResourceType::MainFrame,
            &ctx,
        );
        assert_eq!(mode, "navigate");
        assert!(
            !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("sec-fetch-user"))
        );
        assert!(headers.contains(&("Sec-Fetch-Dest".into(), "iframe".into())));
        assert!(headers.contains(&("Sec-Fetch-Site".into(), "cross-site".into())));
        assert!(headers.contains(&("Sec-Fetch-Mode".into(), "navigate".into())));
    }

    #[test]
    fn cross_site_iframe_gets_cross_site_cookie_context_and_corp_blocks_no_cors() {
        let ctx = FrameSecurityContext {
            is_subframe: true,
            ancestor_origins: vec![Some(url("https://evil.example/"))],
            sandbox: SandboxFlags::NONE,
            top_level_site: Some("https://evil.example".into()),
        };
        assert_eq!(
            ctx.same_site_context(
                &url("https://bank.example/embed"),
                "GET",
                ResourceType::MainFrame
            ),
            SameSiteContext::CrossSite
        );

        let top_ctx = FrameSecurityContext::top_level("https://evil.example/");
        assert_eq!(
            top_ctx.same_site_context(
                &url("https://bank.example/"),
                "GET",
                ResourceType::MainFrame
            ),
            SameSiteContext::TopLevelCrossSiteNavigation
        );

        // CORP: same-origin blocks cross-origin no-cors subresource.
        let corp = vec![("Cross-Origin-Resource-Policy".into(), "same-origin".into())];
        assert_eq!(
            check_response_security(
                200,
                &corp,
                &url("https://bank.example/secret.json"),
                "https://evil.example/",
                ResourceType::Image,
                "no-cors",
                &top_ctx
            ),
            Err(HostResponseBlock::CorpBlocked)
        );
        // Same-origin subresource passes CORP: same-origin.
        assert!(
            check_response_security(
                200,
                &corp,
                &url("https://evil.example/logo.png"),
                "https://evil.example/",
                ResourceType::Image,
                "no-cors",
                &top_ctx
            )
            .is_ok()
        );
    }
}
