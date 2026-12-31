//! 起始页只使用内联资源。进入站点和打开命令面板都走原生链接激活流程。

use std::sync::LazyLock;

use crate::shell::sidebar::QUICK_LINKS;
use crate::shell::theme::BrowserTheme;
use crate::workspace::SpaceColor;

const TEMPLATE: &str = concat!(
    r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Verve Browser</title>
<style>
  :root {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    color-scheme: light dark;
    color: #20213a;
    background: #f7f8fc;
    --base: #f7f8fc;
    --edge: rgba(247, 248, 252, 0);
    --surface: #fff;
    --line: rgba(66, 59, 120, .13);
    --muted: #62647c;
    --hover: rgba(255, 255, 255, .75);
    --keys: #f0f0f8;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      color: #f1f1fc;
      background: #15151f;
      --base: #15151f;
      --edge: rgba(21, 21, 31, 0);
      --surface: #29293a;
      --line: rgba(203, 196, 248, .17);
      --muted: #b3b4cd;
      --hover: rgba(215, 208, 255, .07);
      --keys: #353548;
    }
  }
  /* space palette */
  * { box-sizing: border-box; }
  body {
    min-height: 100vh;
    margin: 0;
    padding: 32px 24px 20px;
    display: flex;
    flex-direction: column;
    align-items: center;
    /* 轴向渐变直接交给 GPU，分屏改变宽度时无需重新栅格化整页背景。 */
    background: linear-gradient(90deg, var(--base) 5%, var(--edge) 50%, var(--base) 95%),
                linear-gradient(180deg, var(--top), var(--mark-bg) 8%, var(--base) 91%);
  }
  main {
    width: 100%;
    max-width: 600px;
    margin: auto 0;
    padding-bottom: 7vh;
  }
  h1 {
    display: flex;
    justify-content: center;
    align-items: center;
    gap: 13px;
    margin: 0 0 34px;
    font-size: 44px;
    line-height: 1.15;
    font-weight: 650;
    letter-spacing: -.05em;
  }
  .mark svg { display: block; width: 52px; height: 52px; }
  .mark stop[offset="0"] { stop-color: var(--mark-top); }
  .mark stop[offset="1"] { stop-color: var(--mark-bottom); }
  .mark g path { fill: var(--mark-ink); stroke: var(--mark-ink); }
  .mark circle { fill: var(--mark-dot); }
  a {
    color: inherit;
    text-decoration: none;
    border: 1px solid transparent;
  }
  a:focus-visible { outline: 2px solid var(--accent); outline-offset: 3px; }
  #open-command-bar {
    display: flex;
    align-items: center;
    gap: 14px;
    min-height: 60px;
    padding: 12px 16px 12px 20px;
    border-radius: 18px;
    border-color: var(--line);
    background: var(--surface);
    box-shadow: 0 9px 28px rgba(36, 28, 95, .08);
    cursor: text;
    color: var(--muted);
    font-size: 16px;
  }
  #open-command-bar:hover { border-color: var(--accent); }
  .find { flex: none; color: var(--accent); }
  .prompt { flex: 1; }
  kbd {
    display: inline-block;
    border: 1px solid var(--line);
    border-radius: 6px;
    padding: 3px 7px;
    font-family: inherit;
    font-size: 12px;
    font-weight: 500;
    background: var(--keys);
    white-space: nowrap;
  }
  nav {
    margin: 26px auto 0;
    max-width: 480px;
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 6px;
  }
  nav a {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 10px;
    padding: 14px 0;
    border-radius: 14px;
    color: var(--muted);
    font-size: 13px;
    font-weight: 500;
  }
  nav a:hover { background: var(--hover); border-color: var(--line); color: var(--accent); }
  nav svg { border-radius: 13px; }
  footer {
    width: 100%;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: 10px 22px;
    color: var(--muted);
    font-size: 12px;
  }
  footer span { white-space: nowrap; }
  footer kbd { margin-right: 5px; }
  #sandbox-status { color: #c93752; text-align: center; }
  @media (max-width: 510px) {
    body { padding: 24px 14px 14px; }
    main { padding-bottom: 24px; }
    h1 { font-size: 36px; margin-bottom: 24px; }
    #open-command-bar { min-height: 52px; padding: 12px; font-size: 14px; gap: 10px; }
    nav { max-width: 280px; margin-top: 14px; grid-template-columns: repeat(2, minmax(0, 1fr)); }
    footer .extra { display: none; }
  }
  @media (max-width: 340px) {
    #open-command-bar kbd, footer { display: none; }
  }
  @media (max-height: 420px) {
    body { padding-top: 14px; }
    main { padding-bottom: 0; }
    h1 { margin-bottom: 14px; font-size: 30px; }
    nav { margin-top: 8px; }
    footer { display: none; }
  }
</style>
</head>
<body>
  <main>
    <h1>
      <span class="mark" aria-hidden="true">"##,
    include_str!("../../../../assets/verve-icons/verve-shape-squircle.svg"),
    r##"</span>
      <span>Verve</span>
    </h1>
    <!-- 内部操作交由宿主的 Open 请求处理，页面本身只允许导航至 HTTP(S)。 -->
    <a id="open-command-bar" href="verve://command" target="_blank" aria-label="Open command bar">
      <svg class="find" width="21" height="21" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
        <circle cx="10.5" cy="10.5" r="7.25"/><path d="M16 16l5 5"/>
      </svg>
      <span class="prompt">Search or enter a URL</span>
      <kbd>Ctrl+T</kbd>
    </a>
    <nav aria-label="Quick links">
      <!-- quick links -->
    </nav>
  </main>
  <footer aria-label="Keyboard shortcuts">
    <span><kbd>Ctrl+S</kbd> Sidebar</span>
    <span class="extra"><kbd>Ctrl+1–9</kbd> Tabs</span>
    <span><kbd><!-- spaces keys --></kbd> Spaces</span>
    <span class="extra"><kbd>Ctrl+Shift+N</kbd> Little Verve</span>
  </footer>
  <div id="sandbox-status" role="status">Checking web sandbox…</div>
  <script>
    (function () {
      var clean = typeof process === "undefined" && typeof require === "undefined" && typeof Buffer === "undefined";
      var el = document.getElementById("sandbox-status");
      el.textContent = clean ? "Sandbox Verified" : "Unexpected host globals detected";
      if (clean) el.style.display = "none";
    })();
  </script>
</body>
</html>"##
);

/// 与窗口使用同一套空间色。两种外观放在同一张样式表，改变明暗无需重新载入文档。
pub(crate) fn palette_css(color: SpaceColor) -> String {
    // 宿主样式表在文档样式之前插入，换色规则要比内置默认值更具体。
    let selector = if color == SpaceColor::Iris {
        ":root"
    } else {
        "html:root"
    };
    let rule = |dark| {
        let theme = BrowserTheme::new(dark).tinted(color, dark);
        let mark = theme.brand();
        format!(
            "{selector} {{ --top: #{:06x}; --mark-bg: #{:06x}; --accent: #{:06x}; \
             --mark-top: #{:06x}; --mark-bottom: #{:06x}; --mark-ink: #{:06x}; --mark-dot: #{:06x}; }}",
            theme.chrome, theme.address, theme.accent, mark.top, mark.bottom, mark.ink, mark.dot
        )
    };
    format!(
        "{}\n  @media (prefers-color-scheme: dark) {{ {} }}",
        rule(false),
        rule(true)
    )
}

/// 切换空间的快捷键，见 `desk_shortcut`。
const SPACE_KEYS: &str = if cfg!(target_os = "macos") {
    "Ctrl+Alt+←/→"
} else {
    "Ctrl+Shift+←/→"
};

static START_PAGE: LazyLock<String> = LazyLock::new(|| {
    let links = QUICK_LINKS
        .iter()
        .map(|link| {
            format!(
                r#"<a href="https://{}/">{}<span>{}</span></a>"#,
                link.host, link.svg, link.name
            )
        })
        .collect::<String>();
    let page = TEMPLATE
        .replace("/* space palette */", &palette_css(SpaceColor::Iris))
        .replace("<!-- quick links -->", &links)
        .replace("<!-- spaces keys -->", SPACE_KEYS);
    // 每个键帽都按当前平台的写法显示。
    page.split("<kbd>")
        .enumerate()
        .map(|(index, part)| match part.split_once("</kbd>") {
            Some((keys, rest)) if index > 0 => {
                format!("<kbd>{}</kbd>{rest}", crate::shell::components::chord(keys))
            }
            _ => part.to_owned(),
        })
        .collect()
});

pub fn render() -> String {
    START_PAGE.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tab_offers_commands_and_platform_shortcuts() {
        let page = render();
        assert!(page.contains(r#"id="open-command-bar" href="verve://command" target="_blank""#));
        for key in ["Ctrl+T", "Ctrl+1–9", "Ctrl+Shift+N", SPACE_KEYS, "Ctrl+S"] {
            let keys = crate::shell::components::chord(key);
            assert!(page.contains(&format!("<kbd>{keys}</kbd>")));
        }
        assert!(page.contains("Sandbox Verified"));
    }

    #[test]
    fn default_page_preserves_the_original_icon_when_the_page_theme_changes() {
        let page = render();
        let original = "--mark-top: #ddf84a; --mark-bottom: #b9e51c; --mark-ink: #24124d; --mark-dot: #ff4b33;";
        assert_eq!(page.matches(original).count(), 2);
        for color in SpaceColor::ALL {
            if color != SpaceColor::Iris {
                assert!(!palette_css(color).contains(original));
            }
        }
    }

    #[test]
    fn one_gradient_tracks_both_page_themes() {
        let page = render();
        assert_eq!(page.matches("id=\"lime\"").count(), 1);
        assert!(page.contains(&palette_css(SpaceColor::Iris)));
        for color in SpaceColor::ALL {
            let css = palette_css(color);
            for dark in [false, true] {
                assert!(css.contains(&format!("--accent: #{:06x}", color.accent(dark))));
            }
        }
        assert!(page.contains("stop-color: var(--mark-top)"));
        assert!(page.contains("stop-color: var(--mark-bottom)"));
        assert!(page.contains("fill: var(--mark-dot)"));
    }

    #[test]
    fn start_page_does_not_load_third_party_assets() {
        let page = render();
        assert!(!page.contains(" src="));
        // 品牌图标中的渐变仅引用同一 SVG 内的片段。
        assert!(page.split("url(").skip(1).all(|url| url.starts_with('#')));
        assert!(page.contains(include_str!(
            "../../../../assets/verve-icons/verve-shape-squircle.svg"
        )));
        assert!(!page.contains("<link "));
        assert_eq!(page.matches("href=\"https://").count(), 4);
    }
}
