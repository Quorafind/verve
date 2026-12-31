//! Host-authoritative network interception for renderer processes:
//! - `chrome-extension://` `web_accessible_resources` serving (zero VFS exposure to web renderers)
//! - Tracker `Protection` filtering
//! - `chrome.declarativeNetRequest` (`Block`, `Allow`, `Redirect`, `ModifyHeaders`)
//! - `chrome.webRequest` (`onBeforeRequest`, `onBeforeSendHeaders`, `onHeadersReceived`)

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use url::Url;
use verve::browser_net::ResourceType;
use verve_extensions::{DnrDecision, HeaderOperation, ModifyHeaderInfo, WebRequestDetails};

use super::Headers;
use crate::cookies::BrowserCookies;
use crate::protection::PageSite;

static NEXT_WEB_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Context carried into [`super::server::Relay`] to apply response-stage DNR and
/// `chrome.webRequest.onHeadersReceived` rules on the trusted host.
pub(super) struct ResponseIntercept {
    pub(super) dnr_headers: Vec<ModifyHeaderInfo>,
    pub(super) web_request: Option<Box<WebRequestContext>>,
}

pub(super) struct WebRequestContext {
    pub(super) request_id: String,
    pub(super) url: String,
    pub(super) method: String,
    pub(super) tab_id: i64,
    pub(super) resource_type: ResourceType,
    pub(super) initiator: Option<String>,
    pub(super) cookies: BrowserCookies,
}

/// Decision produced by host-side request interception before opening an upstream socket.
pub(super) enum RequestDecision {
    Continue(ResponseIntercept),
    Block,
    Redirect(String),
    Synthetic {
        status: u16,
        mime: &'static str,
        body: Vec<u8>,
    },
}

/// Evaluates `chrome-extension://` `web_accessible_resources` requests on the host using the
/// renderer's committed URL as the authoritative initiator.
pub(super) fn try_serve_web_accessible_extension(
    raw_url: &str,
    committed_url: &str,
    cookies: &BrowserCookies,
) -> Option<RequestDecision> {
    if !raw_url.starts_with("chrome-extension://") {
        return None;
    }
    let Ok(url) = Url::parse(raw_url) else {
        return Some(RequestDecision::Block);
    };
    let initiator = Url::parse(committed_url).ok();
    match cookies
        .extensions()
        .manager()
        .serve_extension_url(&url, initiator.as_ref(), None)
    {
        Ok(served) => Some(RequestDecision::Synthetic {
            status: served.status,
            mime: served.mime,
            body: served.bytes,
        }),
        Err(_) => Some(RequestDecision::Block),
    }
}

/// Evaluates `Protection`, `DnrEngine` (`Block`/`Allow`/`Redirect`/`ModifyHeaders`), and
/// `chrome.webRequest` (`onBeforeRequest`/`onBeforeSendHeaders`) on the trusted host.
pub(super) fn intercept_request(
    tab_id: u64,
    committed_url: &str,
    url: &Url,
    method: &str,
    resource_type: ResourceType,
    headers: &mut Headers,
    cookies: &BrowserCookies,
) -> RequestDecision {
    let initiator_url = Url::parse(committed_url).ok();
    let site = initiator_url
        .as_ref()
        .map(PageSite::from_url)
        .unwrap_or_default();
    let extensions = cookies.extensions();
    let mut dnr_resp_headers = Vec::new();
    if !extensions.is_empty()
        && let Some(decision) = extensions.dnr().evaluate_with_method(
            url,
            method,
            initiator_url.as_ref(),
            resource_type,
            tab_id as i64,
        )
    {
        match decision {
            DnrDecision::Block { .. } => return RequestDecision::Block,
            DnrDecision::Redirect { target, .. } => {
                // Serve authorized `chrome-extension://` surrogate redirects (e.g. uBO Lite
                // `web_accessible_resources/*.js`) directly so `<script>` / `fetch()` avoid
                // cross-scheme 307 redirects and preserve site compatibility with zero egress.
                if let Some(served) =
                    try_serve_web_accessible_extension(&target, committed_url, cookies)
                {
                    return served;
                }
                if cookies.protection.blocks(&site, url, resource_type) {
                    return RequestDecision::Block;
                }
                return RequestDecision::Redirect(target);
            }
            DnrDecision::ModifyHeaders {
                request_headers,
                response_headers,
            } => {
                apply_header_mods(headers, &request_headers, true);
                dnr_resp_headers = response_headers;
            }
            DnrDecision::Allow => {}
        }
    }
    if cookies.protection.blocks(&site, url, resource_type) {
        return RequestDecision::Block;
    }
    if extensions.is_empty() {
        return RequestDecision::Continue(ResponseIntercept {
            dnr_headers: Vec::new(),
            web_request: None,
        });
    }

    let mgr = extensions.manager();
    intercept_web_request_stages(
        &mgr,
        tab_id,
        url,
        method,
        resource_type,
        initiator_url.map(|u| u.origin().ascii_serialization()),
        headers,
        dnr_resp_headers,
        cookies,
    )
}

#[allow(clippy::too_many_arguments)]
fn intercept_web_request_stages(
    mgr: &verve_extensions::ExtensionManager,
    tab_id: u64,
    url: &Url,
    method: &str,
    resource_type: ResourceType,
    initiator: Option<String>,
    headers: &mut Headers,
    dnr_resp_headers: Vec<ModifyHeaderInfo>,
    cookies: &BrowserCookies,
) -> RequestDecision {
    let req_id = NEXT_WEB_REQUEST_ID
        .fetch_add(1, Ordering::Relaxed)
        .to_string();
    let mut details = WebRequestDetails {
        request_id: req_id.clone(),
        url: url.as_str().to_owned(),
        method: method.to_owned(),
        frame_id: 0,
        parent_frame_id: -1,
        tab_id: tab_id as i64,
        resource_type: resource_type_str(resource_type).to_owned(),
        time_stamp: now_ms(),
        initiator: initiator.clone(),
        request_headers: headers.clone(),
        response_headers: Vec::new(),
        status_code: None,
        error: None,
    };

    let before = mgr.inspect_request("webRequest.onBeforeRequest", &details, resource_type);
    if before.cancel {
        return RequestDecision::Block;
    }
    if let Some(target) = before.redirect_url {
        return RequestDecision::Redirect(target);
    }

    details.request_headers = headers.clone();
    let before_send =
        mgr.inspect_request("webRequest.onBeforeSendHeaders", &details, resource_type);
    if before_send.cancel {
        return RequestDecision::Block;
    }
    if let Some(target) = before_send.redirect_url {
        return RequestDecision::Redirect(target);
    }
    if let Some(override_headers) = before_send.request_headers {
        replace_safe_headers(headers, override_headers, true);
    }

    RequestDecision::Continue(ResponseIntercept {
        dnr_headers: dnr_resp_headers,
        web_request: Some(Box::new(WebRequestContext {
            request_id: req_id,
            url: url.as_str().to_owned(),
            method: method.to_owned(),
            tab_id: tab_id as i64,
            resource_type,
            initiator,
            cookies: cookies.clone(),
        })),
    })
}

/// Applies DNR `response_headers` and `chrome.webRequest.onHeadersReceived` mutations on the host
/// before forwarding `Response::Head` to the renderer process.
///
/// Returns `Ok(None)` to forward the (possibly mutated) response headers, `Ok(Some(redirect))` to
/// convert into a synthetic `307 Temporary Redirect`, or `Err(())` to cancel the request.
pub(super) fn intercept_response_head(
    intercept: &ResponseIntercept,
    status: u16,
    headers: &mut Headers,
) -> Result<Option<String>, ()> {
    if !intercept.dnr_headers.is_empty() {
        apply_header_mods(headers, &intercept.dnr_headers, false);
    }
    let Some(ctx) = &intercept.web_request else {
        return Ok(None);
    };
    let extensions = ctx.cookies.extensions();
    if extensions.is_empty() {
        return Ok(None);
    }
    let details = WebRequestDetails {
        request_id: ctx.request_id.clone(),
        url: ctx.url.clone(),
        method: ctx.method.clone(),
        frame_id: 0,
        parent_frame_id: -1,
        tab_id: ctx.tab_id,
        resource_type: resource_type_str(ctx.resource_type).to_owned(),
        time_stamp: now_ms(),
        initiator: ctx.initiator.clone(),
        request_headers: Vec::new(),
        response_headers: headers.clone(),
        status_code: Some(status),
        error: None,
    };
    let resp = extensions.manager().inspect_request(
        "webRequest.onHeadersReceived",
        &details,
        ctx.resource_type,
    );
    if resp.cancel {
        return Err(());
    }
    if let Some(target) = resp.redirect_url {
        return Ok(Some(target));
    }
    if let Some(override_headers) = resp.response_headers {
        replace_safe_headers(headers, override_headers, false);
    }
    Ok(None)
}

/// Applies DNR `ModifyHeaderInfo` operations (`Set`/`Append`/`Remove`), filtering out forbidden
/// hop-by-hop / framing headers on requests.
pub(super) fn apply_header_mods(
    headers: &mut Headers,
    mods: &[ModifyHeaderInfo],
    is_request: bool,
) {
    for item in mods {
        if !is_safe_header_name(&item.header, is_request) {
            continue;
        }
        match item.operation {
            HeaderOperation::Remove => {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case(&item.header));
            }
            HeaderOperation::Set => {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case(&item.header));
                if let Some(val) = &item.value
                    && is_safe_header_value(val)
                {
                    headers.push((item.header.clone(), val.clone()));
                }
            }
            HeaderOperation::Append => {
                if let Some(val) = &item.value
                    && is_safe_header_value(val)
                {
                    headers.push((item.header.clone(), val.clone()));
                }
            }
        }
    }
}

fn replace_safe_headers(headers: &mut Headers, incoming: Headers, is_request: bool) {
    let filtered: Headers = incoming
        .into_iter()
        .filter(|(n, v)| is_safe_header_name(n, is_request) && is_safe_header_value(v))
        .collect();
    if !filtered.is_empty() {
        *headers = filtered;
    }
}

fn is_safe_header_name(name: &str, is_request: bool) -> bool {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return false;
    }
    if !is_request {
        return !name.eq_ignore_ascii_case("set-cookie")
            && !name.eq_ignore_ascii_case("set-cookie2");
    }
    let lower = name.to_ascii_lowercase();
    !lower.starts_with("proxy-")
        && !matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "keep-alive"
                | "expect"
                | "content-length"
        )
}

fn is_safe_header_value(value: &str) -> bool {
    !value.bytes().any(|c| c < 32 && c != b'\t' || c == 127)
}

fn resource_type_str(kind: ResourceType) -> &'static str {
    match kind {
        ResourceType::MainFrame => "main_frame",
        ResourceType::SubFrame => "sub_frame",
        ResourceType::Stylesheet => "stylesheet",
        ResourceType::Script => "script",
        ResourceType::Image => "image",
        ResourceType::Font => "font",
        ResourceType::Object => "object",
        ResourceType::Xhr => "xmlhttprequest",
        ResourceType::Ping => "ping",
        ResourceType::CspReport => "csp_report",
        ResourceType::Media => "media",
        ResourceType::WebSocket => "websocket",
        ResourceType::Other => "other",
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
