//! Geometry a page's script reads right after it changed the document: the page lays itself out
//! on its own thread, so the numbers are those of the document as it is, not as it was when a
//! shell last measured it. These are Verve's own rules (the headless text measurer, no text
//! layout before P31); the pages have no text. The last test holds a page to the numbers Electron
//! 39.8.10 gave for the same page.
#![allow(clippy::unwrap_used)]

use crate::support::run;

/// A page `wc` runs `script` in, after `html` loaded in a 400 x 300 window; logs what it returns.
fn page_says(html: &str, script: &str) -> Vec<String> {
    run(&format!(
        r#"
    const win = new BrowserWindow({{ show: false, width: 400, height: 300 }});
    const wc = win.webContents;
    await load(win, '<style>html,body{{margin:0;padding:0}}</style>{html}');
    log(await wc.executeJavaScript(`{script}`));
    "#
    ))
}

#[test]
fn a_style_set_on_the_line_before_is_in_the_box_read_on_the_next() {
    let lines = page_says(
        r#"<div id="e"></div><div id="n"></div>"#,
        r#"(() => {
          const el = document.getElementById('e');
          el.style.width = '123px';
          const width = el.getBoundingClientRect().width;
          el.style.height = '45px';
          const after = document.getElementById('n').getBoundingClientRect().y;
          return [width, el.offsetWidth, el.clientHeight, after].join(' ');
        })()"#,
    );
    assert_eq!(lines, ["123 123 45 45"]);
}

#[test]
fn the_element_from_a_point_is_the_one_laid_out_there() {
    let lines = page_says(
        r#"<div id="a" style="height:20px"></div><div id="b" style="height:20px"></div>"#,
        r#"(() => {
          const at = (y) => document.elementFromPoint(5, y).id;
          const before = [at(10), at(30)];
          document.getElementById('a').style.height = '40px';
          return [...before, at(30)].join(' ');
        })()"#,
    );
    assert_eq!(lines, ["a b a"]);
}

#[test]
fn a_container_scrolls_at_once_and_stays_inside_what_it_can_reach() {
    let lines = page_says(
        r#"<div id="c" style="width:100px;height:100px;overflow:auto"><div id="k" style="height:400px"></div></div>"#,
        r#"(async () => {
          const c = document.getElementById('c');
          const k = document.getElementById('k');
          const tick = () => new Promise((resolve) => setTimeout(resolve, 20));
          const said = [c.scrollHeight];
          c.scrollTop = 150;
          said.push(c.scrollTop, k.getBoundingClientRect().y, c.scrollHeight);
          await tick();
          c.scrollTop = 9999;
          said.push(c.scrollTop);
          await tick();
          said.push(c.scrollTop, k.getBoundingClientRect().y, c.scrollHeight);
          return said.join(' ');
        })()"#,
    );
    // `scrollHeight` is the content's, not what is left of it after the scroll; a scroll past the end
    // reads back clamped at once.
    assert_eq!(lines, ["400 150 -150 400 300 300 -300 400"]);
}

#[test]
fn the_page_scrolls_with_the_window() {
    let lines = page_says(
        r#"<div id="t" style="height:2000px"></div>"#,
        r#"(async () => {
          window.scrollTo(0, 500);
          await new Promise((resolve) => setTimeout(resolve, 20));
          const top = document.getElementById('t').getBoundingClientRect().y;
          window.scrollTo(0, 99999);
          await new Promise((resolve) => setTimeout(resolve, 20));
          return [top, scrollY === 2000 - innerHeight].join(' ');
        })()"#,
    );
    // The page scrolls as far as its height less the viewport's (`innerHeight`), and no further.
    assert_eq!(lines, ["-500 true"]);
}

#[test]
fn the_wheel_scrolls_the_container_under_the_pointer_and_then_the_page() {
    // The wheel moves the nearest container under the pointer that can move that way; when that
    // one is at its end the next one out takes it. A listener that prevents `wheel` stops it.
    // Electron's `deltaY` is Blink's: negative scrolls down, positive up. Real Electron 39.8.10
    // (Windows, DPR 1): `deltaY: 70` gave a `wheel` event with `deltaY` -70 and no scroll at the
    // top, `deltaY: -20` gave `deltaY` 20 and `scrollY` 20.
    let lines = run(r#"
    const win = new BrowserWindow({ show: false, width: 400, height: 300 });
    const wc = win.webContents;
    await load(win, '<style>html,body{margin:0;padding:0}</style><div id="c" style="width:100px;height:100px;overflow:auto"><div style="height:150px"></div></div><div style="height:1000px"></div>');
    const read = () => wc.executeJavaScript('[document.getElementById("c").scrollTop, scrollY].join(" ")');
    const turn = async (deltaY) => {
      wc.sendInputEvent({ type: 'mouseWheel', x: 10, y: 10, deltaX: 0, deltaY });
      await sleep(100);
      return read();
    };
    log(await turn(-30));
    log(await turn(-500));
    log(await turn(-40));
    log(await turn(25));
    await wc.executeJavaScript('document.addEventListener("wheel", (e) => e.preventDefault(), { passive: false })');
    log(await turn(-40));
    "#);
    // The container has 50 px to scroll; what it cannot take goes to the page, from then on, and
    // a wheel turned the other way moves the container back first.
    assert_eq!(lines, ["30 0", "50 0", "50 40", "25 40", "25 40"]);
}

#[test]
fn scroll_by_adds_once_and_the_last_of_two_scrolls_to_wins() {
    let lines = page_says(
        r#"<div id="c" style="width:100px;height:100px;overflow:auto"><div style="height:400px"></div></div>"#,
        r#"(async () => {
          const c = document.getElementById('c');
          c.scrollBy(0, 50);
          c.scrollBy(0, 50);
          const by = c.scrollTop;
          c.scrollTo(0, 100);
          c.scrollTo(0, 200);
          const to = c.scrollTop;
          await new Promise((resolve) => setTimeout(resolve, 20));
          return [by, to, c.scrollTop].join(' ');
        })()"#,
    );
    assert_eq!(lines, ["100 200 200"]);
}

#[test]
fn a_resize_observer_hears_of_a_box_when_it_is_observed_and_when_it_changes() {
    // The page lays itself out, and nobody reports the boxes to it: the observer hears at the end
    // of the turn that observed or changed the box.
    let lines = run(r#"
    const win = new BrowserWindow({ show: false, width: 400, height: 300 });
    const wc = win.webContents;
    await load(win, '<style>html,body{margin:0;padding:0}</style><div id="e" style="width:100px;height:20px"></div>');
    await wc.executeJavaScript(`window.seen = []; new ResizeObserver((entries) => entries.forEach((e) => seen.push(e.contentRect.width))).observe(document.getElementById('e')); 0`);
    await sleep(100);
    log(await wc.executeJavaScript('seen.join()'));
    await wc.executeJavaScript("document.getElementById('e').style.width = '150px'; 0");
    await sleep(100);
    log(await wc.executeJavaScript('seen.join()'));
    "#);
    assert_eq!(lines, ["100", "100,150"]);
}

/// What Verve does not do as Electron 39.8.10 does yet, by element: skipped by the fixture test
/// with the reason, and where the gap is recorded (P36's 「状态」).
const GAPS: &[(&str, &str)] = &[
    (
        "card",
        "a block in an inline reads as wide as the container: the inline's box is the block's",
    ),
    (
        "empty-span",
        "an empty inline is where it would flow: the layout puts it at the box's content origin",
    ),
    (
        "ibox4",
        "a positioned inline is not a box, so it is not the offsetParent of what is in it",
    ),
    (
        "rs",
        "a positioned inline is not a box, so it is not the offsetParent of what is in it",
    ),
    (
        "ria",
        "a positioned inline is not a box, so it is not the offsetParent of what is in it",
    ),
    (
        "rsabs",
        "a positioned inline is not a box, so it is not the offsetParent of what is in it",
    ),
];

/// Every element of the fixture page `page` of `tests/electron/apps/geometry` reads `client*`,
/// `offset*`, `offsetParent` and `scroll*` as Electron 39.8.10 read them (`expected` is what
/// `measure.js` answered there, written by that app's `main.js` at a device scale factor of 1 and
/// the language en-US, in a frameless 600 x 400 window), to the pixel. `scrollWidth` and
/// `scrollHeight` are compared for the boxes that do not overflow, which read their client size;
/// the extent of what overflows is the layout engine's own (P30) and its numbers are not P36's.
fn the_page_reads_as_chromium_read_it(page: &str, expected: &str) {
    const MEASURE: &str = include_str!("../../../../tests/electron/apps/geometry/measure.js");
    let page = serde_json::to_string(page).expect("the page is text");
    let lines = run(&format!(
        r#"
    const win = new BrowserWindow({{ show: false, width: 600, height: 400, frame: false, useContentSize: true }});
    await load(win, {page});
    log(await win.webContents.executeJavaScript({}));
    "#,
        serde_json::to_string(&format!(
            "{MEASURE}
JSON.stringify(measure())"
        ))
        .expect("text")
    ));
    let read = |text: &str| -> serde_json::Value { serde_json::from_str(text).expect("JSON") };
    let (ours, theirs) = (read(&lines[0]), read(expected));
    let mut wrong = Vec::new();
    for (id, want) in theirs.as_object().expect("an object") {
        if GAPS.iter().any(|(gap, _)| gap == id) {
            continue;
        }
        let Some(got) = ours.get(id) else {
            wrong.push(format!("{id}: not measured"));
            continue;
        };
        let overflows = want["scrollWidth"] != want["clientWidth"]
            || want["scrollHeight"] != want["clientHeight"];
        let differ: Vec<String> = want
            .as_object()
            .expect("the numbers of an element")
            .iter()
            .filter(|(name, _)| !(overflows && name.starts_with("scroll")))
            .filter(|(name, value)| got[name.as_str()] != **value)
            .map(|(name, value)| format!("{name} {} (Chromium {value})", got[name.as_str()]))
            .collect();
        if !differ.is_empty() {
            wrong.push(format!("{id}: {}", differ.join(", ")));
        }
    }
    assert!(
        wrong.is_empty(),
        "{}",
        wrong.join(
            "
"
        )
    );
}

macro_rules! fixture {
    ($name:ident, $page:literal, $expected:literal) => {
        #[test]
        fn $name() {
            the_page_reads_as_chromium_read_it(
                include_str!(concat!("../../../../tests/electron/apps/geometry/", $page)),
                include_str!(concat!(
                    "../../../../tests/electron/apps/geometry/",
                    $expected
                )),
            );
        }
    };
}

fixture!(
    the_geometry_fixture_reads_as_chromium_read_it,
    "index.html",
    "expected.json"
);
fixture!(
    a_positioned_body_is_the_origin_of_what_is_in_it,
    "positioned-body.html",
    "expected-positioned-body.json"
);
fixture!(
    the_root_element_margin_is_not_in_what_the_body_holds,
    "html-margin.html",
    "expected-html-margin.json"
);

#[test]
fn a_sticky_box_reads_where_it_was_pushed_after_the_wheel_scrolled_the_page() {
    let lines = run(r#"
    const win = new BrowserWindow({ show: false, width: 400, height: 300, frame: false });
    const wc = win.webContents;
    await load(win, '<style>html,body{margin:0}</style><div style="height:20px"></div><div id="st" style="position:sticky;top:0;height:10px"></div><div style="height:2000px"></div>');
    const read = () => wc.executeJavaScript('document.getElementById("st").offsetTop');
    log(await read());
    wc.sendInputEvent({ type: 'mouseWheel', x: 10, y: 100, deltaX: 0, deltaY: -40 });
    await sleep(150);
    log(await read());
    "#);
    // In the flow it is 20 down; the page scrolled by 40 holds it at the top of the viewport, 40
    // down in the document (Electron 39.8.10: a push counts in `offsetTop`).
    assert_eq!(lines, ["20", "40"]);
}
