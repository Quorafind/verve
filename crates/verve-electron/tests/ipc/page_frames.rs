//! `requestAnimationFrame` callbacks and CSS animation events run in a page of the app: the shell
//! sends the page a `Frame` while it wants one (the headless shell on a 16 ms gate, the GPUI shell
//! at the display's next frame, or on a timer for a window it does not draw). Obsidian's
//! reading view starts its first render from an `animationstart`, so without frames it stayed
//! blank. The page below is written from scratch for the test.
#![allow(clippy::unwrap_used)]

use crate::support;
#[test]
fn a_page_gets_animation_frames_and_css_animation_events() {
    let out = support::report_of(
        r"
const { app, BrowserWindow, protocol, ipcMain } = require('electron');
globalThis.out = {};
protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }]);
app.whenReady().then(() => {
  protocol.handle('app', () => new Response(
    `<style>.go { animation: ni 0.05s } @keyframes ni { from { opacity: 0.99 } to { opacity: 1 } }</style>
<div id=e>hello</div>
<script>
const seen = [];
let frames = 0;
const e = document.getElementById('e');
e.addEventListener('animationstart', (ev) => seen.push('start:' + ev.animationName));
e.addEventListener('animationend', (ev) => {
  seen.push('end');
  require('electron').ipcRenderer.send('got', frames + '|' + seen.join(','));
});
requestAnimationFrame(function f() { frames++; if (frames < 3) requestAnimationFrame(f); else e.className = 'go'; });
</script>`,
    { headers: { 'content-type': 'text/html' } }));
  ipcMain.on('got', (event, value) => { out.got = value; out.done = true; });
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
  win.loadURL('app://host/index.html');
});
",
        &[],
    );
    assert_eq!(out["got"], "3|start:ni,end");
}

// ---------- Which windows run frames, and what the page's own clock does with them ----------

use crate::support::{App, TIMEOUT};
use std::time::Duration;
use verve_electron::msg::ToRendererInput;

/// A page that counts its animation frames with a `requestAnimationFrame` loop. Written from
/// scratch for the test.
const COUNTER: &str = r#"<div id=box style="width:10px;height:10px;opacity:1"></div>
<script>
window.n = 0; window.stamps = [];
(function f(ts) { n++; if (stamps.length < 3) stamps.push(ts); requestAnimationFrame(f); })(0);
</script>"#;

/// What the pages below share: a box, and what it hears when an animation or a transition ends.
/// There is no `requestAnimationFrame` loop in them, so only the page's own clock can move what
/// they start.
const QUIET_SCRIPT: &str = r#"<div id=box style="width:10px;height:10px;opacity:1"></div>
<script>
window.n = 0; window.ended = [];
const box = document.getElementById('box');
box.addEventListener('animationend', () => ended.push('animation'));
box.addEventListener('transitionend', () => ended.push('transition'));
window.fade = () => { box.style.animation = 'fade 400ms linear 1'; };
window.slide = () => { getComputedStyle(box).opacity; setTimeout(() => { box.style.transition = 'opacity 200ms'; box.style.opacity = '0'; }, 20); };
</script>"#;

/// A page with a `@keyframes` in its sheet, and nothing about transitions.
fn animating() -> String {
    format!(
        "<style>@keyframes fade {{ from {{ opacity: 1 }} to {{ opacity: 0.2 }} }}</style>{QUIET_SCRIPT}"
    )
}

fn window_with(options: &str) -> (App, u32) {
    window_on(COUNTER, options)
}

fn window_on(html: &str, options: &str) -> (App, u32) {
    let page = serde_json::to_string(html).unwrap();
    let main = format!(
        "const {{ BrowserWindow }} = require('electron');
         globalThis.win = new BrowserWindow({{ title: 'f', width: 300, height: 200, show: false {options} }});
         win.loadURL('data:text/html,' + encodeURIComponent({page}));"
    );
    let app = App::launch_script(&main, &[]);
    let contents = app.window("f").expect("the window was made").contents;
    let ready = |app: &App| app.eval_renderer(contents, "typeof window.n") == "\"number\"";
    assert!(app.run_until(ready, TIMEOUT), "the page loaded");
    (app, contents)
}

fn frames(app: &App, contents: u32) -> u64 {
    app.eval_renderer(contents, "n").parse().unwrap_or(0)
}

/// Lets the app run for `ms`, whatever happens.
fn let_pass(app: &App, ms: u64) {
    app.run_until(|_| false, Duration::from_millis(ms));
}

#[test]
fn a_quiet_hidden_editor_can_answer_without_being_shown() {
    let (app, page) = window_on(
        r#"<input id="draft"><script>window.n = 0</script>"#,
        ", paintWhenInitiallyHidden: false",
    );
    assert_eq!(
        app.eval_renderer(
            page,
            r#"(() => {
                const field = document.getElementById('draft');
                field.value = '未保存';
                field.setSelectionRange(1, 2);
                const bytes = new Uint8Array(2097152);
                bytes.fill(41);
                window.readDraft = () => document.hidden && field.value === '未保存'
                    && field.selectionStart === 1 && field.selectionEnd === 2
                    && bytes[1048576] === 41 && ++window.n;
                return document.hidden;
            })()"#,
        ),
        "true"
    );
    for expected in ["1", "2"] {
        // 没有可见性事件，唯一的唤醒来源是宿主发来的执行请求。
        let_pass(&app, 1800);
        assert_eq!(app.eval_renderer(page, "readDraft()"), expected);
    }
}

/// Electron 39.8.10: a window made with `show: false` has a visible page that runs frames; one
/// with `paintWhenInitiallyHidden: false` is hidden, with no frames, until it is shown; a window
/// that is hidden again stops its frames.
#[test]
fn only_a_window_that_paints_nothing_until_shown_starts_with_a_hidden_page() {
    let (app, page) = window_with("");
    assert!(app.run_until(|app| frames(app, page) >= 3, TIMEOUT));
    assert_eq!(app.eval_renderer(page, "document.hidden"), "false");

    let (app, page) = window_with(", paintWhenInitiallyHidden: false");
    assert_eq!(app.eval_renderer(page, "document.hidden"), "true");
    let_pass(&app, 300);
    assert!(frames(&app, page) <= 1, "a hidden page runs no frames");
    app.eval_main("win.showInactive()");
    assert!(app.run_until(|app| frames(app, page) >= 5, TIMEOUT));
    assert_eq!(app.eval_renderer(page, "document.hidden"), "false");

    app.eval_main("win.hide()");
    let_pass(&app, 100);
    assert_eq!(app.eval_renderer(page, "document.hidden"), "true");
    let at = frames(&app, page);
    let_pass(&app, 300);
    assert_eq!(frames(&app, page), at, "a window hidden again runs none");
}

/// Electron 39.8.10: a CSS animation keeps its clock while the window is hidden and ends once it
/// is shown again.
#[test]
fn a_css_animation_goes_on_when_its_window_is_shown_again() {
    // No frame loop and one `@keyframes`: only the page's own clock moves the animation.
    let (app, page) = window_on(&animating(), "");
    // Shown first, as a window hides only from being shown.
    app.eval_main("win.showInactive()");
    let_pass(&app, 100);
    app.eval_renderer(page, "fade()");
    let_pass(&app, 100);
    app.eval_main("win.hide()");
    let_pass(&app, 600);
    assert_eq!(app.eval_renderer(page, "ended.length"), "0");
    app.eval_main("win.showInactive()");
    let heard = |app: &App| app.eval_renderer(page, "ended.join()") == "\"animation\"";
    assert!(
        app.run_until(heard, TIMEOUT),
        "the animation ended after the show"
    );
}

/// Electron 39.8.10: a transition that only an inline style starts runs (`transitionend` at
/// 206 ms), where no sheet says anything about transitions.
#[test]
fn a_transition_set_only_by_an_inline_style_runs() {
    // No frame loop, and no sheet that mentions a transition or an animation.
    let (app, page) = window_on(QUIET_SCRIPT, "");
    app.eval_renderer(page, "slide()");
    let heard = |app: &App| app.eval_renderer(page, "ended.join()") == "\"transition\"";
    assert!(app.run_until(heard, TIMEOUT), "the transition ended");
}

/// The renderer runs the page's frames on its own clock, whatever `now` the shell's message
/// carried: the timestamp of the first frames is `performance.now()`'s, not the message's.
#[test]
fn a_frame_message_ticks_a_page_on_the_renderers_own_clock() {
    let (app, page) = window_with("");
    app.hub.input(page, ToRendererInput::Frame { now: 1.0e9 });
    app.hub.input(page, ToRendererInput::Frame { now: 2.0e9 });
    assert!(app.run_until(|app| frames(app, page) >= 3, TIMEOUT));
    assert_eq!(
        app.eval_renderer(page, "stamps.every((t) => t < 1e8)"),
        "true"
    );
}

/// Chromium throttles a hidden page's `setTimeout` and `setInterval` to one a second, and nothing
/// else: a message channel, an image's `load` and `setImmediate` run as fast as in a shown page
/// (a 20-hop ping-pong takes a few milliseconds; React's scheduler and an image preloader live on
/// these). The window is `paintWhenInitiallyHidden: false`, so its page is hidden.
#[test]
fn a_hidden_page_throttles_only_its_script_timers() {
    let (app, page) = window_with(
        ", paintWhenInitiallyHidden: false, webPreferences: { nodeIntegration: true, contextIsolation: false }",
    );
    assert_eq!(app.eval_renderer(page, "document.hidden"), "true");
    // Let a held beat pass, so what follows is not just riding the first one.
    let_pass(&app, 100);
    app.eval_renderer(
        page,
        "window.ticks = 0; window.pong = -1; window.loads = -1; window.later = -1; \
         setInterval(() => ticks++, 100); \
         { const c = new MessageChannel(); let k = 0; const t = performance.now(); \
           c.port1.onmessage = () => { if (++k < 20) c.port2.postMessage(0); else pong = performance.now() - t; }; \
           c.port2.postMessage(0); } \
         { let k = 0; const t = performance.now(); const gif = 'data:image/gif;base64,R0lGODlhAQABAAAAACH5BAEKAAEALAAAAAABAAEAAAICTAEAOw=='; \
           const next = () => { const i = new Image(); i.onload = () => { if (++k < 6) next(); else loads = performance.now() - t; }; i.src = gif; }; next(); } \
         { const t = performance.now(); let k = 0; \
           const again = () => { if (++k < 20) setImmediate(again); else later = performance.now() - t; }; setImmediate(again); } \
         0",
    );
    let done = |app: &App| {
        ["pong", "loads", "later"]
            .iter()
            .all(|name| app.eval_renderer(page, name).parse::<f64>().unwrap_or(-1.) >= 0.)
    };
    assert!(
        app.run_until(done, Duration::from_millis(900)),
        "a message ping-pong, an image chain and setImmediate chain finished within 0.9 s hidden: pong {} loads {} later {}",
        app.eval_renderer(page, "pong"),
        app.eval_renderer(page, "loads"),
        app.eval_renderer(page, "later"),
    );
    let pong: f64 = app.eval_renderer(page, "pong").parse().unwrap();
    assert!(pong < 300., "20 hops took {pong} ms hidden");
    let_pass(&app, 1300);
    let ticks: u32 = app.eval_renderer(page, "ticks").parse().unwrap();
    assert!(
        (1..=3).contains(&ticks),
        "a hidden page's setInterval(100) fired {ticks} times in about 2 s: once a second"
    );
}
