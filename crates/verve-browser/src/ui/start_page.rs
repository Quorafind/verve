const START_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Verve Browser</title>
<style>
  :root {
    color-scheme: light dark;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    color: #252630;
    background: #f5f5f8;
    --surface: rgba(255, 255, 255, .78);
    --stroke: rgba(37, 38, 48, .09);
    --muted: #777985;
    --accent: #6758e8;
  }
  * { box-sizing: border-box; }
  body {
    min-height: 100vh;
    margin: 0;
    padding: clamp(36px, 8vh, 84px) 28px 52px;
    background:
      radial-gradient(ellipse at 50% 0%, rgba(176, 168, 255, .20), transparent 42%),
      #f5f5f8;
  }
  .shell { width: min(760px, 100%); margin: 0 auto; }
  .brand { display: flex; align-items: center; gap: 10px; color: var(--muted); font-size: 12px; letter-spacing: .12em; text-transform: uppercase; }
  .mark { display: grid; width: 26px; height: 26px; place-items: center; border-radius: 9px; color: white; background: var(--accent); font-weight: 700; letter-spacing: 0; }
  h1 { margin: 30px 0 8px; font-size: clamp(34px, 6vw, 52px); line-height: 1.06; letter-spacing: -.045em; font-weight: 620; }
  .intro { max-width: 590px; margin: 0 0 34px; color: var(--muted); font-size: 15px; line-height: 1.65; }
  .section-label { margin: 0 0 12px 2px; color: var(--muted); font-size: 11px; letter-spacing: .1em; text-transform: uppercase; }
  .grid { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 11px; margin-bottom: 18px; }
  .card { min-height: 100px; padding: 17px; border: 1px solid var(--stroke); border-radius: 17px; color: inherit; background: var(--surface); text-decoration: none; box-shadow: 0 8px 26px rgba(29, 28, 45, .035); transition: transform .16s ease, border-color .16s ease, box-shadow .16s ease; }
  .card:hover { transform: translateY(-2px); border-color: rgba(103, 88, 232, .35); box-shadow: 0 12px 30px rgba(29, 28, 45, .08); }
  .card-title { margin-bottom: 7px; font-size: 14px; font-weight: 600; }
  .card-url { overflow: hidden; color: var(--muted); font-size: 11px; text-overflow: ellipsis; white-space: nowrap; }
  .panel { display: flex; flex-wrap: wrap; justify-content: space-between; gap: 12px 20px; padding: 15px 17px; border: 1px solid var(--stroke); border-radius: 16px; color: var(--muted); background: var(--surface); font-size: 11px; line-height: 1.7; }
  .shortcuts { flex: 1 1 400px; }
  .status { flex: 0 1 230px; text-align: right; }
  .ok { color: #138561; font-weight: 600; }
  code { padding: 2px 5px; border-radius: 5px; color: var(--accent); background: rgba(103, 88, 232, .09); font: 11px ui-monospace, SFMono-Regular, Consolas, monospace; }
  @media (max-width: 620px) { .grid { grid-template-columns: repeat(2, minmax(0, 1fr)); } .status { text-align: left; } }
  @media (max-width: 420px) { .grid { grid-template-columns: 1fr; } }
  @media (prefers-color-scheme: dark) {
    :root { color: #f0eff5; background: #17181e; --surface: rgba(38, 39, 47, .82); --stroke: rgba(240, 239, 245, .09); --muted: #a1a2ad; --accent: #a99aff; }
    body { background: radial-gradient(ellipse at 50% 0%, rgba(105, 87, 190, .18), transparent 42%), #17181e; }
    .ok { color: #72d8b0; }
  }
</style>
</head>
<body>
  <main class="shell">
    <div class="brand"><span class="mark">V</span><span>Verve Browser</span></div>
    <h1>A quieter place for the web.</h1>
    <p class="intro">A standalone browser built on Verve’s native Rust engine. Start with a page below, or search from the address bar.</p>
    <p class="section-label">Explore</p>
    <div class="grid">
      <a class="card" href="https://example.com"><div class="card-title">Example Domain</div><div class="card-url">example.com</div></a>
      <a class="card" href="https://news.ycombinator.com"><div class="card-title">Hacker News</div><div class="card-url">news.ycombinator.com</div></a>
      <a class="card" href="https://en.wikipedia.org/wiki/Rust_(programming_language)"><div class="card-title">Rust on Wikipedia</div><div class="card-url">wikipedia.org</div></a>
      <a class="card" href="https://lobste.rs"><div class="card-title">Lobsters</div><div class="card-url">lobste.rs</div></a>
      <a class="card" href="https://httpbin.org/html"><div class="card-title">HTTPBin</div><div class="card-url">httpbin.org</div></a>
      <a class="card" href="https://www.rust-lang.org"><div class="card-title">Rust Language</div><div class="card-url">rust-lang.org</div></a>
    </div>
    <div class="panel">
      <div class="shortcuts"><code>Ctrl+T</code> New tab · <code>Ctrl+W</code> Close · <code>Ctrl+L</code> Address · <code>Ctrl+S</code> Sidebar · <code>Ctrl+1–9</code> Switch tab · <code>Alt+←/→</code> Back / Forward</div>
      <div id="sandbox-status" class="status">Checking web sandbox…</div>
    </div>
  </main>
  <script>
    (function () {
      var clean = typeof process === "undefined" && typeof require === "undefined" && typeof Buffer === "undefined";
      var el = document.getElementById("sandbox-status");
      if (el) {
        el.innerHTML = clean
          ? '<span class="ok">Sandbox Verified</span> · host globals are isolated'
          : 'Unexpected host globals detected';
      }
    })();
  </script>
</body>
</html>"#;

pub fn render() -> String {
    START_PAGE.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tab_page_contains_browser_shortcuts_and_isolated_status() {
        let page = render();
        assert!(page.contains("A quieter place for the web."));
        assert!(page.contains("Ctrl+1–9"));
        assert!(page.contains("Sandbox Verified"));
    }
}
