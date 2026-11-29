//! What a script and the input that names no element find under a point where a `::before` or an
//! `::after` is: the element they belong to, as Electron 39.8.10 answered for the same cells
//! (`tests/electron/apps/pseudo-boxes`, `hit` and `hover` of its `pseudo.json`). The page is the
//! fixture's cells 18, 19, 33 and 34 at the fixture's places, in a 560 x 800 window.
#![allow(clippy::unwrap_used)]

mod support;

use support::run;

const PAGE: &str = r#"<style>
html,body{margin:0;padding:0}
.c{position:absolute;width:132px;height:68px}
.src{position:absolute;left:0;top:0;width:30px;height:30px;z-index:1;background:#bbb}
.under{position:absolute;left:0;top:0;width:90px;height:30px;background:#ddd}
.k18::after{content:'';position:absolute;left:30px;top:0;width:30px;height:30px;background:#000}
.k19::after{content:'';position:absolute;left:30px;top:0;width:30px;height:30px;background:#000;pointer-events:none}
.hv{position:relative;width:50px;height:24px;background:#eee}
.hv::before{content:'';display:block;width:30px;height:10px;background:#ddd}
.hv:hover::before{background:#000}
.hv::after{content:'';position:absolute;left:60px;top:0;width:20px;height:20px;background:#ddd}
.hv:hover::after{background:#000}
.k34::after{pointer-events:none}
</style>
<div class="c" id="c18" style="left:144px;top:292px"><div class="under" id="u18"></div><div class="src k18" id="s18"></div></div>
<div class="c" id="c19" style="left:284px;top:292px"><div class="under" id="u19"></div><div class="src k19" id="s19"></div></div>
<div class="c" id="c33" style="left:4px;top:580px"><div id="s33" class="hv k33"></div></div>
<div class="c" id="c34" style="left:144px;top:580px"><div id="s34" class="hv k34"></div></div>"#;

fn page_says(script: &str) -> Vec<String> {
    run(&format!(
        r#"
    const win = new BrowserWindow({{ show: false, width: 560, height: 800 }});
    const wc = win.webContents;
    await load(win, `{PAGE}`);
    log(await wc.executeJavaScript(`{script}`));
    "#
    ))
}

#[test]
fn the_element_from_a_point_over_a_pseudo_element_is_its_source() {
    // The `hit` answers of Electron's capture: (x, y) and the target.
    let lines = page_says(
        r#"(() => [[189, 307], [219, 307], [329, 307], [359, 307], [74, 590], [214, 590]]
          .map(([x, y]) => document.elementFromPoint(x, y).id).join(' '))()"#,
    );
    // s18 pseudo -> s18, s18 under -> u18, s19 pseudo (pointer-events none) -> u19, s19 under -> u19,
    // s33 pseudo -> s33, s34 pseudo (pointer-events none) -> c34.
    assert_eq!(lines, ["s18 u18 u19 u19 s33 c34"]);
}

#[test]
fn the_stack_under_a_point_over_a_pseudo_element_starts_with_its_source() {
    let lines = page_says(
        r#"(() => document.elementsFromPoint(74, 590).map((e) => e.id || e.tagName).join(' '))()"#,
    );
    assert_eq!(lines, ["s33 c33 HTML"]);
}

#[test]
fn a_pointer_over_a_pseudo_element_hovers_its_source() {
    // Electron's `hover33`: the pointer over the `::after` of cell 33 hovers `s33` (and its
    // pseudo-elements' `:hover` rules apply); over the `pointer-events: none` one of cell 34, not.
    let lines = run(&format!(
        r#"
    const win = new BrowserWindow({{ show: false, width: 560, height: 800 }});
    const wc = win.webContents;
    await load(win, `{PAGE}`);
    const state = () => wc.executeJavaScript(
      `['s33', 's34'].map((id) => document.getElementById(id).matches(':hover')).join(' ')`);
    wc.sendInputEvent({{ type: 'mouseMove', x: 74, y: 590 }});
    await sleep(100);
    log(await state());
    wc.sendInputEvent({{ type: 'mouseMove', x: 214, y: 590 }});
    await sleep(100);
    log(await state());
    "#
    ));
    assert_eq!(lines, ["true false", "false false"]);
}
