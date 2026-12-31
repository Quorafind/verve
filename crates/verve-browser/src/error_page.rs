//! 网页打不开时的说明。错误页和下载列表使用同一套文字，编号与 Chromium 的 `net::ERR_*` 相同。

use verve::browser_net::NetError;

use crate::url_bar::escape_html;

/// 地址使用了浏览器不打开的协议。
pub const DISALLOWED_SCHEME: i32 = -301;

/// 出了什么问题，以及用户可以做什么。
pub struct Problem {
    pub summary: &'static str,
    pub advice: &'static str,
}

impl Problem {
    pub fn of(code: i32) -> Self {
        let (summary, advice) = match code {
            -106 => (
                "You're offline",
                "Check your network connection, then try again.",
            ),
            -105 => (
                "The site can't be found",
                "Check the address for typing mistakes.",
            ),
            -102 => (
                "The server refused the connection",
                "The site may be down. If you typed the address, check it.",
            ),
            -118 => (
                "The server took too long to respond",
                "The site may be busy. Try again in a moment.",
            ),
            -109 => (
                "The server can't be reached",
                "Check your network connection, and your VPN if you use one.",
            ),
            -100 | -101 | -103 | -324 => (
                "The connection was interrupted",
                "Try again. If it keeps happening, check your network connection.",
            ),
            -111 | -130 => (
                "The proxy refused the connection",
                "Check your proxy settings.",
            ),
            -107 => (
                "A secure connection isn't possible",
                "The site didn't answer with a secure connection that Verve supports.",
            ),
            -201 => (
                "The server's certificate has the wrong dates",
                "It has expired or isn't valid yet. Check that your computer's date and time are \
                 right.",
            ),
            -200 | -202 | -206 | -207 => (
                "The server's certificate isn't valid",
                "Verve stopped here to protect you. The site may be set up wrongly, or someone \
                 may be imitating it.",
            ),
            -310 => (
                "The site redirects in a circle",
                "Clearing site data in Settings → Storage may help. It signs you out of websites.",
            ),
            -300 => (
                "The address isn't valid",
                "Check the address for typing mistakes.",
            ),
            DISALLOWED_SCHEME | -302 => (
                "Verve can't open this address",
                "Verve Browser opens websites. It does not open files on this computer or links \
                 for other apps.",
            ),
            _ => (
                "This page could not be loaded",
                "Something went wrong on the way. Try again in a moment.",
            ),
        };
        Self { summary, advice }
    }

    /// 网络服务使用 Node 的错误码。
    pub fn of_node_code(code: &str) -> Self {
        Self::of(NetError::from_node_code(code).or_offline().code)
    }
}

/// 错误页使用透明线稿，描边与圆点需要和面板底色保持对比。
fn palette_css(background: u32, accent: u32) -> String {
    let palette = crate::shell::brand::BrandPalette::new(background, accent);
    format!(
        "--mark-bg: #{background:06x}; --accent: #{accent:06x}; \
         --line-ink: #{:06x}; --line-dot: #{:06x};",
        palette.mark, palette.mark_dot
    )
}

pub fn render(url: &str, code: i32, description: &str) -> String {
    let Problem { summary, advice } = Problem::of(code);
    // 地址本身打不开时，重试没有意义。
    let retry = if matches!(code, DISALLOWED_SCHEME | -302 | -300) {
        ""
    } else {
        r#"<button autofocus onclick="location.reload()">Try again</button>"#
    };
    let detail = format!("{} ({code})", escape_html(description));
    render_shell(summary, url, advice, retry, &detail)
}

/// 渲染子进程异常退出时的恢复页（Sad Tab），保留地址与导航历史并提供单键重启按钮。
#[cfg(feature = "renderer-process")]
pub fn render_crashed(url: &str) -> String {
    let shortcut = crate::shell::components::chord(crate::shell::commands::FEEDBACK_SHORTCUT);
    let actions = format!(
        r#"<button autofocus onclick="location.reload()">Reload</button>
    <p>Before reloading, press <strong>{shortcut}</strong> to copy a feedback report. Nothing is sent.</p>"#
    );
    render_shell(
        "This tab stopped unexpectedly",
        url,
        "The page's process ended unexpectedly. Reload to start a fresh process while keeping your history.",
        &actions,
        "RENDERER_PROCESS_EXITED",
    )
}

fn render_shell(summary: &str, url: &str, advice: &str, action_html: &str, detail: &str) -> String {
    const MARK: &str = include_str!("../../../assets/verve-icons/verve-line-mark.svg");
    let light = palette_css(0xffffff, 0x4b5563);
    let dark = palette_css(0x242730, 0xc2cbdb);
    let safe_url = escape_html(url);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>{summary}</title>
<style>
  :root {{ color-scheme: light dark; {light} }}
  body {{
    margin: 0;
    padding: 72px 24px;
    font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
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
  }}
  h1 svg {{ display: block; width: 32px; height: 32px; }}
  h1 svg g {{ stroke: var(--line-ink); }}
  h1 svg circle {{ stroke: var(--line-dot); }}
  p {{ margin: 0 0 14px; line-height: 1.6; color: var(--accent); }}
  .address {{ color: inherit; font-weight: 600; overflow-wrap: anywhere; }}
  .detail {{ margin: 0; font-size: 12px; overflow-wrap: anywhere; }}
  button {{
    margin: 4px 0 18px;
    padding: 8px 16px;
    font: inherit;
    font-size: 14px;
    font-weight: 600;
    color: #ffffff;
    background: #374151;
    border: 0;
    border-radius: 8px;
  }}
  button:hover {{ background: #1f2937; }}
  @media (prefers-color-scheme: dark) {{
    :root {{ {dark} }}
    body {{ background: #15171d; color: #f4f6fc; }}
    .box {{ border-color: #393f4c; }}
    button {{ color: #15171d; background: #dfe5f0; }}
    button:hover {{ background: #ffffff; }}
  }}
</style>
</head>
<body>
  <div class="box">
    <h1><span aria-hidden="true">{MARK}</span><span>{summary}</span></h1>
    <p class="address">{safe_url}</p>
    <p>{advice}</p>
    {action_html}
    <p class="detail">{detail}</p>
  </div>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_escaped() {
        let html = render("https://x/<script>", -105, "ERR_NAME & <bad>");
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("ERR_NAME &amp; &lt;bad&gt;"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn one_inline_mark_serves_both_panel_colors() {
        let html = render("https://example.org", -1, "offline");
        assert_eq!(html.matches("<svg").count(), 1);
        assert!(html.contains(&palette_css(0xffffff, 0x4b5563)));
        assert!(html.contains(&palette_css(0x242730, 0xc2cbdb)));
        assert!(html.contains("stroke: var(--line-ink)"));
        assert!(html.contains("stroke: var(--line-dot)"));
        assert!(html.contains("fill=\"none\""));
    }

    #[test]
    fn a_failure_is_explained_and_can_be_retried_when_that_can_help() {
        let missing = render("http://nope.invalid/", -105, "ERR_NAME_NOT_RESOLVED");
        assert!(missing.contains("The site can't be found") && missing.contains("Try again<"));
        let file = render("file:///etc/hosts", DISALLOWED_SCHEME, "x");
        assert!(file.contains("does not open files") && !file.contains("<button"));
        assert_eq!(
            Problem::of_node_code("CERT_HAS_EXPIRED").summary,
            "The server's certificate has the wrong dates"
        );
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn crashed_page_escapes_url_and_offers_reload_button() {
        let html = render_crashed("https://example.test/app?q=<script>");
        assert!(html.contains("This tab stopped unexpectedly"));
        assert!(html.contains("https://example.test/app?q=&lt;script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains(r#"onclick="location.reload()">Reload</button>"#));
        assert!(html.contains("RENDERER_PROCESS_EXITED"));
        assert!(html.contains("copy a feedback report. Nothing is sent."));
        assert!(html.contains(if cfg!(target_os = "macos") {
            "⇧⌘P"
        } else {
            "Ctrl+Shift+P"
        }));
    }
}
