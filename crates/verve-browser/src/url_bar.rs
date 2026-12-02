//! Address bar URL normalization and built-in start / error pages.

use url::form_urlencoded;

/// Built-in start page URL shown when opening a new tab or launching without arguments.
pub const START_URL: &str = "verve://start";

/// Normalizes user input from the address bar or CLI into a navigable URL.
///
/// Local `file://` URLs are intentionally blocked by the browser's zero-trust web sandbox.
pub fn normalize_input(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return START_URL.to_owned();
    }
    if trimmed.eq_ignore_ascii_case("about:blank") || trimmed.eq_ignore_ascii_case(START_URL) {
        return trimmed.to_ascii_lowercase();
    }
    if let Some((scheme, _)) = trimmed.split_once("://")
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        let lower = scheme.to_ascii_lowercase();
        if matches!(lower.as_str(), "http" | "https" | "verve") {
            return trimmed.to_owned();
        }
    }
    if trimmed.starts_with("data:") {
        return trimmed.to_owned();
    }
    if !trimmed.contains(char::is_whitespace) {
        if is_local_host(trimmed) {
            return format!("http://{trimmed}");
        }
        if looks_like_host(trimmed) {
            return format!("https://{trimmed}");
        }
    }
    let query: String = form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
    format!("https://duckduckgo.com/?q={query}")
}

fn is_local_host(text: &str) -> bool {
    let host = text.split('/').next().unwrap_or(text);
    let host_no_port = host.split(':').next().unwrap_or(host);
    host_no_port.eq_ignore_ascii_case("localhost")
        || host_no_port == "127.0.0.1"
        || host.starts_with("[::1]")
}

fn looks_like_host(text: &str) -> bool {
    let authority = text.split('/').next().unwrap_or(text);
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

const START_PAGE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Verve Browser</title>
<style>
  * { box-sizing: border-box; }
  body {
    margin: 0;
    padding: 56px 24px 64px;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: #f6f7f9;
    color: #1c2026;
  }
  .wrap { max-width: 760px; margin: 0 auto; }
  .badge {
    display: inline-block;
    padding: 4px 10px;
    border-radius: 999px;
    background: #e6f0ff;
    color: #1652c0;
    font-size: 12px;
    font-weight: 600;
    letter-spacing: 0.03em;
  }
  h1 { margin: 14px 0 8px; font-size: 32px; font-weight: 700; }
  .sub { margin: 0 0 28px; color: #5b6472; font-size: 15px; line-height: 1.6; }
  .grid {
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
    margin-bottom: 28px;
  }
  .card {
    display: block;
    width: 240px;
    padding: 16px 18px;
    border-radius: 12px;
    background: #ffffff;
    border: 1px solid #e2e6ec;
    text-decoration: none;
    color: inherit;
  }
  .card:hover { border-color: #3b82f6; background: #fbfdff; }
  .card-title { font-size: 15px; font-weight: 600; margin-bottom: 4px; color: #1652c0; }
  .card-url { font-size: 12px; color: #6b7280; }
  .panel {
    padding: 16px 20px;
    border-radius: 12px;
    background: #ffffff;
    border: 1px solid #e2e6ec;
    font-size: 13px;
    color: #374151;
    line-height: 1.7;
  }
  .ok { color: #0f766e; font-weight: 600; }
  code {
    padding: 2px 6px;
    border-radius: 4px;
    background: #f1f5f9;
    font-family: Consolas, monospace;
    font-size: 12px;
  }
</style>
</head>
<body>
  <div class="wrap">
    <span class="badge">PURE RUST ENGINE · ZERO ELECTRON</span>
    <h1>Verve Browser</h1>
    <p class="sub">
      A standalone, zero-trust multi-tab browser powered by Verve JS/JIT, verve-dom, verve-layout,
      verve-page, and GPUI verve-webview.
    </p>
    <div class="grid">
      <a class="card" href="https://example.com">
        <div class="card-title">Example Domain</div>
        <div class="card-url">https://example.com</div>
      </a>
      <a class="card" href="https://news.ycombinator.com">
        <div class="card-title">Hacker News</div>
        <div class="card-url">https://news.ycombinator.com</div>
      </a>
      <a class="card" href="https://en.wikipedia.org/wiki/Rust_(programming_language)">
        <div class="card-title">Wikipedia · Rust</div>
        <div class="card-url">en.wikipedia.org</div>
      </a>
      <a class="card" href="https://lobste.rs">
        <div class="card-title">Lobsters</div>
        <div class="card-url">https://lobste.rs</div>
      </a>
      <a class="card" href="https://httpbin.org/html">
        <div class="card-title">HTTPBin HTML</div>
        <div class="card-url">https://httpbin.org/html</div>
      </a>
      <a class="card" href="https://www.rust-lang.org">
        <div class="card-title">Rust Language</div>
        <div class="card-url">https://www.rust-lang.org</div>
      </a>
    </div>
    <div class="panel">
      <div><strong>Shortcuts:</strong> <code>Ctrl+T</code> New Tab · <code>Ctrl+W</code> Close Tab · <code>Ctrl+L</code> Address Bar · <code>Ctrl+R</code> Reload · <code>Alt+Left/Right</code> Back / Forward · <code>Ctrl+Tab</code> Next Tab</div>
      <div id="sandbox-status">Checking web sandbox...</div>
    </div>
  </div>
  <script>
    (function () {
      var clean = typeof process === "undefined" && typeof require === "undefined" && typeof Buffer === "undefined";
      var el = document.getElementById("sandbox-status");
      if (el) {
        el.innerHTML = clean
          ? '<span class="ok">Sandbox Verified:</span> No Node globals (<code>process</code>, <code>require</code>, <code>Buffer</code>) exposed; filesystem access denied.'
          : 'Warning: unexpected host globals detected.';
      }
    })();
  </script>
</body>
</html>"#;

/// Built-in minimalist start page rendered via `Document::load_html` with zero network I/O.
pub fn start_page_html() -> String {
    START_PAGE_HTML.to_owned()
}

/// Built-in error page rendered when a navigation fails.
pub fn error_page_html(url: &str, code: i32, description: &str) -> String {
    let safe_url = escape_html(url);
    let safe_desc = escape_html(description);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Unable to load page</title>
<style>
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
    background: #ffffff;
    border: 1px solid #e5e7eb;
    border-radius: 12px;
  }}
  h1 {{ margin: 0 0 12px; font-size: 22px; color: #b91c1c; }}
  p {{ margin: 0 0 10px; line-height: 1.6; color: #4b5563; }}
  code {{
    display: inline-block;
    padding: 2px 6px;
    background: #f3f4f6;
    border-radius: 4px;
    font-family: Consolas, monospace;
    font-size: 13px;
    color: #111827;
  }}
</style>
</head>
<body>
  <div class="box">
    <h1>This page could not be loaded</h1>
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
    fn escapes_error_page_inputs() {
        let html = error_page_html("https://x/<script>", -105, "ERR_NAME & <bad>");
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("ERR_NAME &amp; &lt;bad&gt;"));
    }
}
