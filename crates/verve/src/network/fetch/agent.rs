//! The headers `fetch` sends: a page's request spells them as the page gave them, and a hop
//! keeps one value per name. The agent itself, and the retry of a request whose pooled
//! connection was closed, are the node client's and live with it (`native`).

/// `wire`'s names as a page's request sends them: as the page gave them (`spelled`), and the
/// browser's own as Chromium writes them, each word capitalised. Lower-cased elsewhere.
pub(super) fn spelled(
    wire: &[(String, String)],
    spelled: Option<&[String]>,
) -> Vec<(String, String)> {
    let Some(spelled) = spelled else {
        return wire.to_vec();
    };
    let chromium = |name: &str| {
        name.split('-')
            .map(|word| {
                let mut chars = word.chars();
                chars.next().map_or(String::new(), |first| {
                    first.to_ascii_uppercase().to_string() + chars.as_str()
                })
            })
            .collect::<Vec<_>>()
            .join("-")
    };
    wire.iter()
        .map(|(name, value)| {
            let given = spelled.iter().find(|s| s.eq_ignore_ascii_case(name));
            (
                given.cloned().unwrap_or_else(|| chromium(name)),
                value.clone(),
            )
        })
        .collect()
}

/// `headers` as the object `http.request` is given holds them: a name given twice is one header,
/// at the place of its first, with the value of its last.
pub(super) fn merged(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        match kept.iter_mut().find(|(known, _)| *known == name) {
            Some(held) => held.1 = value,
            None => kept.push((name, value)),
        }
    }
    kept
}

/// W3C Fetch Metadata & browser default HTTP headers for web-page requests.
pub(super) struct FetchMetadata {
    pub accept: &'static str,
    pub accept_language: String,
    pub dest: &'static str,
    pub mode: &'static str,
    pub site: &'static str,
    pub navigation_user: bool,
}

impl FetchMetadata {
    /// Computes W3C Fetch Metadata headers (`Sec-Fetch-Dest`, `Sec-Fetch-Mode`, `Sec-Fetch-Site`),
    /// standard `Accept`, and RFC 9110 `Accept-Language` for a browser page request.
    pub(super) fn for_request(
        url: &url::Url,
        resource_type: crate::browser_net::ResourceType,
        is_cors: bool,
        initiator_url: Option<&str>,
        accept_language: String,
    ) -> Self {
        use crate::browser_net::ResourceType;
        let dest = match resource_type {
            ResourceType::MainFrame => "document",
            ResourceType::SubFrame => "iframe",
            ResourceType::Script => "script",
            ResourceType::Stylesheet => "style",
            ResourceType::Image => "image",
            ResourceType::Font => "font",
            ResourceType::Media => "video",
            ResourceType::Object => "object",
            ResourceType::Xhr
            | ResourceType::Ping
            | ResourceType::CspReport
            | ResourceType::WebSocket
            | ResourceType::Other => "empty",
        };
        let mode = match resource_type {
            ResourceType::MainFrame | ResourceType::SubFrame => "navigate",
            ResourceType::Xhr | ResourceType::Ping | ResourceType::CspReport => "cors",
            _ if is_cors => "cors",
            _ => "no-cors",
        };
        let accept = match resource_type {
            ResourceType::MainFrame | ResourceType::SubFrame => {
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
            }
            ResourceType::Stylesheet => "text/css,*/*;q=0.1",
            ResourceType::Image => {
                "image/avif,image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5"
            }
            _ => "*/*",
        };
        let site = fetch_site(url, resource_type, initiator_url);
        Self {
            accept,
            accept_language,
            dest,
            mode,
            site,
            navigation_user: resource_type == ResourceType::MainFrame,
        }
    }
}

fn fetch_site(
    target_url: &url::Url,
    resource_type: crate::browser_net::ResourceType,
    initiator_url: Option<&str>,
) -> &'static str {
    let Some(raw) = initiator_url.filter(|s| !s.is_empty() && *s != "null") else {
        return if resource_type == crate::browser_net::ResourceType::MainFrame {
            "none"
        } else {
            "cross-site"
        };
    };
    let Some(init_origin) = crate::origin::OriginValue::parse(raw) else {
        return "cross-site";
    };
    let target_origin = crate::origin::OriginValue::from_url(target_url);
    if target_origin.is_same_origin(&init_origin) {
        "same-origin"
    } else if target_origin.site().is_some() && target_origin.site() == init_origin.site() {
        "same-site"
    } else {
        "cross-site"
    }
}
