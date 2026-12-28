//! Address bar URL normalization and built-in start / error pages.

use serde::{Deserialize, Serialize};
use url::form_urlencoded;

// 内置 HTML 也是无窗口页面会话的导航目标，加载它无需初始化桌面前端。
// 起始页依赖桌面壳层配色与快捷链接，关闭 shell 时整块裁剪。
#[cfg(feature = "shell")]
#[path = "ui/start_page.rs"]
pub mod start_page;

/// Built-in start page URL shown when opening a new tab or launching without arguments.
pub const START_URL: &str = "verve://start";

/// 由宿主绘制、没有网页脚本环境的内部页面。起始页仍由网页引擎绘制。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InternalPage {
    Settings,
    Protection,
    Extensions,
    Storage,
    Flags,
}

impl InternalPage {
    pub const ALL: [Self; 5] = [
        Self::Settings,
        Self::Protection,
        Self::Extensions,
        Self::Storage,
        Self::Flags,
    ];

    /// 精确匹配整条路由。拒绝用户信息、端口、查询参数和未经声明的路径。
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.strip_suffix('/').unwrap_or(raw);
        if raw.eq_ignore_ascii_case("verve://flags") {
            return Some(Self::Flags);
        }
        Self::ALL
            .into_iter()
            .find(|page| raw.eq_ignore_ascii_case(page.url()))
    }

    pub fn url(self) -> &'static str {
        match self {
            Self::Settings => "verve://settings",
            Self::Protection => "verve://settings/protection",
            Self::Extensions => "verve://settings/extensions",
            Self::Storage => "verve://settings/storage",
            Self::Flags => "verve://flag",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::Protection => "Protection",
            Self::Extensions => "Extensions",
            Self::Storage => "Storage",
            Self::Flags => "Experiments",
        }
    }

    pub fn is_settings(self) -> bool {
        !matches!(self, Self::Flags)
    }

    #[cfg(feature = "shell")]
    pub(crate) fn canonical_url(raw: String) -> String {
        Self::parse(&raw).map_or(raw, |page| page.url().to_owned())
    }
}

/// 搜索服务只参与纯搜索词的转换，不改写实际地址或内部页面。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum SearchEngine {
    #[default]
    DuckDuckGo,
    Google,
    Bing,
}

impl SearchEngine {
    pub const ALL: [Self; 3] = [Self::DuckDuckGo, Self::Google, Self::Bing];

    pub fn name(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Google => "Google",
            Self::Bing => "Bing",
        }
    }

    pub fn normalize(self, raw: &str) -> String {
        let trimmed = raw.trim();
        if let Some(address) = address(trimmed) {
            return address;
        }
        let base = match self {
            Self::DuckDuckGo => "https://duckduckgo.com/?q=",
            Self::Google => "https://www.google.com/search?q=",
            Self::Bing => "https://www.bing.com/search?q=",
        };
        let mut target = String::from(base);
        target.extend(form_urlencoded::byte_serialize(trimmed.as_bytes()));
        target
    }
}

/// 用输入语义区分搜索和访问搜索结果链接，避免依赖特定引擎的网址前缀。
pub fn is_search_input(raw: &str) -> bool {
    address(raw.trim()).is_none()
}

/// Normalizes user input from the address bar or CLI into a navigable URL.
///
/// Local `file://` URLs are intentionally blocked by the browser's zero-trust web sandbox.
pub fn normalize_input(raw: &str) -> String {
    SearchEngine::default().normalize(raw)
}

fn address(trimmed: &str) -> Option<String> {
    if trimmed.is_empty() {
        return Some(START_URL.to_owned());
    }
    if let Some(page) = InternalPage::parse(trimmed) {
        return Some(page.url().to_owned());
    }
    if trimmed.eq_ignore_ascii_case("about:blank") || trimmed.eq_ignore_ascii_case(START_URL) {
        return Some(trimmed.to_ascii_lowercase());
    }
    if let Some((scheme, _)) = trimmed.split_once("://")
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        let lower = scheme.to_ascii_lowercase();
        if matches!(lower.as_str(), "http" | "https" | "verve") {
            return Some(trimmed.to_owned());
        }
    }
    if trimmed.starts_with("data:") {
        return Some(trimmed.to_owned());
    }
    if !trimmed.contains(char::is_whitespace) {
        if is_local_host(trimmed) {
            return Some(format!("http://{trimmed}"));
        }
        if looks_like_host(trimmed) {
            return Some(format!("https://{trimmed}"));
        }
    }
    None
}

fn is_local_host(text: &str) -> bool {
    let host = text.split(['/', '?', '#']).next().unwrap_or(text);
    let host_no_port = host.split(':').next().unwrap_or(host);
    host_no_port.eq_ignore_ascii_case("localhost")
        || host_no_port == "127.0.0.1"
        || host.starts_with("[::1]")
}

fn looks_like_host(text: &str) -> bool {
    let authority = text.split(['/', '?', '#']).next().unwrap_or(text);
    let host = authority.split(':').next().unwrap_or(authority);
    !host.is_empty()
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

/// Returns whether `url` is allowed to be navigated to by the sandboxed web browser.
/// Host-only [InternalPage] routes are deliberately excluded from web navigation.
pub fn is_allowed_navigation(url: &str) -> bool {
    url.eq_ignore_ascii_case("about:blank")
        || url.eq_ignore_ascii_case(START_URL)
        || url.starts_with("http://")
        || url.starts_with("https://")
        || url.starts_with("data:")
}

/// Escapes HTML special characters for safe interpolation into built-in pages.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Built-in start page rendered by the browser UI without network I/O.
#[cfg(feature = "shell")]
pub fn start_page_html() -> String {
    start_page::render()
}

/// 错误页使用透明线稿，描边与圆点需要和面板底色保持对比。
#[cfg(feature = "shell")]
fn error_palette_css(background: u32, accent: u32) -> String {
    let palette = crate::shell::brand::BrandPalette::new(background, accent);
    format!(
        "--mark-bg: #{background:06x}; --accent: #{accent:06x}; \
         --line-ink: #{:06x}; --line-dot: #{:06x};",
        palette.mark, palette.mark_dot
    )
}

/// Built-in error page rendered when a navigation fails.
#[cfg(feature = "shell")]
pub fn error_page_html(url: &str, code: i32, description: &str) -> String {
    const MARK: &str = include_str!("../../../assets/verve-icons/verve-line-mark.svg");
    let light = error_palette_css(0xffffff, 0x4b5563);
    let dark = error_palette_css(0x242730, 0xc2cbdb);
    let safe_url = escape_html(url);
    let safe_desc = escape_html(description);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Unable to load page</title>
<style>
  :root {{ color-scheme: light dark; {light} }}
  body {{
    margin: 0;
    padding: 72px 24px;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: #f8f9fb;
    color: #1f2937;
  }}
  .box {{
    max-width: 600px;
    margin: 0 auto;
    padding: 28px 32px;
    background: var(--mark-bg);
    border: 1px solid #e5e7eb;
    border-radius: 12px;
  }}
  h1 {{
    display: flex;
    gap: 10px;
    align-items: center;
    margin: 0 0 12px;
    font-size: 22px;
    color: #b91c1c;
  }}
  h1 svg {{ display: block; width: 32px; height: 32px; }}
  h1 svg g {{ stroke: var(--line-ink); }}
  h1 svg circle {{ stroke: var(--line-dot); }}
  p {{ margin: 0 0 10px; line-height: 1.6; color: var(--accent); }}
  code {{
    display: inline;
    padding: 2px 6px;
    background: #f3f4f6;
    border-radius: 4px;
    font-family: Consolas, monospace;
    font-size: 13px;
    color: #111827;
  }}
  @media (prefers-color-scheme: dark) {{
    :root {{ {dark} }}
    body {{ background: #15171d; color: #f4f6fc; }}
    .box {{ border-color: #393f4c; }}
    h1 {{ color: #ff9b96; }}
    code {{ background: #181a22; color: #f4f6fc; }}
  }}
</style>
</head>
<body>
  <div class="box">
    <h1><span aria-hidden="true">{MARK}</span><span>This page could not be loaded</span></h1>
    <p>Verve Browser could not open <code>{safe_url}</code>.</p>
    <p>Error: <code>{safe_desc} ({code})</code></p>
  </div>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_only_encode_search_terms_once_and_keep_navigation_independent() {
        let query = "中文 C++ & 20%?=#";
        assert!(is_search_input(query));
        for (engine, base) in SearchEngine::ALL.into_iter().zip([
            "https://duckduckgo.com/?q=",
            "https://www.google.com/search?q=",
            "https://www.bing.com/search?q=",
        ]) {
            let encoded = engine.normalize(&format!("  {query}  "));
            assert_eq!(
                encoded,
                format!("{base}%E4%B8%AD%E6%96%87+C%2B%2B+%26+20%25%3F%3D%23")
            );
            for (raw, expected) in [
                ("example.org?q=a+b", "https://example.org?q=a+b"),
                ("localhost#view", "http://localhost#view"),
                ("verve://flags/", "verve://flag"),
                ("data:text/plain,hello world", "data:text/plain,hello world"),
                ("about:blank", "about:blank"),
                ("", START_URL),
                (encoded.as_str(), encoded.as_str()),
            ] {
                assert!(!is_search_input(raw));
                assert_eq!(engine.normalize(raw), expected);
            }
        }
    }

    #[test]
    fn native_routes_only_accept_declared_aliases_and_are_never_web_targets() {
        for page in [
            InternalPage::Settings,
            InternalPage::Protection,
            InternalPage::Extensions,
            InternalPage::Storage,
            InternalPage::Flags,
        ] {
            let alias = format!("{}/", page.url().to_ascii_uppercase());
            assert_eq!(InternalPage::parse(&alias), Some(page));
            assert_eq!(normalize_input(&alias), page.url());
            assert!(!is_allowed_navigation(&alias));
            assert!(!is_allowed_navigation(page.url()));
            assert_eq!(page.is_settings(), page != InternalPage::Flags);
        }
        assert_eq!(normalize_input("  VERVE://Flags/  "), "verve://flag");
        for raw in [
            START_URL,
            "verve://settings//",
            "verve://settings/unknown",
            "verve://settings/../flag",
            "verve://settings%2Fprotection",
            "verve://flags?enabled=true",
            "verve://flag#enable",
            "verve://settings:80",
            "verve://user@settings",
            "verve://settings.example",
            "https://settings",
        ] {
            assert_eq!(InternalPage::parse(raw), None, "{raw}");
        }
    }

    #[test]
    fn normalizes_hosts_localhost_schemes_and_search_queries() {
        assert_eq!(normalize_input(""), START_URL);
        assert_eq!(normalize_input("   "), START_URL);
        assert_eq!(normalize_input("example.com"), "https://example.com");
        assert_eq!(
            normalize_input("news.ycombinator.com/newest"),
            "https://news.ycombinator.com/newest"
        );
        assert_eq!(normalize_input("localhost:3000"), "http://localhost:3000");
        assert_eq!(
            normalize_input("127.0.0.1:8080/test"),
            "http://127.0.0.1:8080/test"
        );
        assert_eq!(
            normalize_input("https://rust-lang.org"),
            "https://rust-lang.org"
        );
        assert_eq!(
            normalize_input("rust browser engine"),
            "https://duckduckgo.com/?q=rust+browser+engine"
        );
        assert!(!is_allowed_navigation("file:///C:/Windows/win.ini"));
        assert!(is_allowed_navigation("https://example.com"));
        assert!(is_allowed_navigation(START_URL));
    }

    #[test]
    #[cfg(feature = "shell")]
    fn escapes_error_page_inputs() {
        let html = error_page_html("https://x/<script>", -105, "ERR_NAME & <bad>");
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("ERR_NAME &amp; &lt;bad&gt;"));
    }

    #[test]
    #[cfg(feature = "shell")]
    fn error_page_uses_one_inline_mark_for_both_panel_colors() {
        let html = error_page_html("https://example.org", -1, "offline");
        assert_eq!(html.matches("<svg ").count(), 1);
        assert!(html.contains(&error_palette_css(0xffffff, 0x4b5563)));
        assert!(html.contains(&error_palette_css(0x242730, 0xc2cbdb)));
        assert!(html.contains("stroke: var(--line-ink)"));
        assert!(html.contains("stroke: var(--line-dot)"));
        assert!(html.contains("fill=\"none\""));
        assert!(!html.contains("<script"));
    }
}
