//! Form controls as a person uses them, injected headless as the shell's messages would
//! (`ToRendererInput`), in the orders Electron 39.8.10 shows (P32 phase 2).

use crate::support::{App, TIMEOUT};
use verve_dom::{Key, Modifiers, Pointer};
use verve_electron::msg::{DialogResult, DialogSpec, PointerKind, ToRendererInput};

/// A checkbox at the top left (13 by 13), a select and a text field under it.
const PAGE: &str = r#"<style>html,body{margin:0}input,select{display:block;margin:0}</style>
<input id="c" type="checkbox"><select id="s"><option value="a">A</option><option value="b">B</option></select><input id="t" type="text">
<input id="f" type="text" value="abcd efgh"><textarea id="ta" rows="3" cols="8">one
two

four</textarea><span id="w" style="font:13.3333px Arial;white-space:pre">abc</span>
<input id="r" type="range" min="0" max="1" step="0.1" style="display:block;width:200px">
<input id="fi" type="file" style="display:block"><input id="fm" type="file" multiple accept=".png,image/*" style="display:block">
<input id="fp" type="file" style="display:block;padding:5px"><button id="bt" onclick="document.getElementById('fi').click()">go</button>
<select id="lb" multiple size="4" style="display:block"><option>A<option>B<option>C<option>D<option>E<option>F<option>G<option>H</select>
<select id="ls" size="3" style="display:block"><option>A<option>B<option>C<option>D</select>
<select id="lp" multiple size="4" style="display:block;height:200px;padding:6px;border:2px solid #000;line-height:20px"><option>A<option>B<option>C<option>D<option>E<option>F<option>G<option>H</select>
<textarea id="tn" wrap="off" rows="2" cols="8" style="display:block"></textarea>
<input id="pc" type="color" style="display:block"><input id="pd" type="date" style="display:block">
<label id="lab"><input id="lc" type="checkbox"> Remember</label> <a id="ln" href="other.html">more</a>"#;

const LISTEN: &str = r#"globalThis.heard = [];
for (const kind of ['click', 'input', 'change', 'cancel']) {
  document.addEventListener(kind, (e) => heard.push(kind + '#' + e.target.id));
}
0"#;

struct Page {
    app: App,
    contents: u32,
}

fn launch() -> Page {
    let page = serde_json::to_string(PAGE).expect("the page is text");
    let main = format!(
        "const {{ BrowserWindow }} = require('electron');
         const win = new BrowserWindow({{ title: 'forms', width: 400, height: 1000, show: false }});
         globalThis.win = win;
         win.webContents.on('did-finish-load', () => {{ globalThis.loads = (globalThis.loads || 0) + 1; }});
         win.loadURL('data:text/html,' + encodeURIComponent({page}));"
    );
    let app = App::launch_script(&main, &[]);
    let contents = app.window("forms").expect("the window was made").contents;
    let ready = |app: &App| {
        app.eval_renderer(
            contents,
            "document.getElementById('c') ? document.getElementById('c').getBoundingClientRect().width : 0",
        ) == "13"
    };
    assert!(app.run_until(ready, TIMEOUT), "the page was laid out");
    let loaded = |app: &App| app.eval_main("globalThis.loads || 0") == "1";
    assert!(app.run_until(loaded, TIMEOUT), "the page finished loading");
    app.eval_renderer(contents, LISTEN);
    Page { app, contents }
}

impl Page {
    fn send(&self, input: ToRendererInput) {
        self.app.hub.input(self.contents, input);
    }

    /// The renderer's number for the element with this `id`, from the page the shell last drew.
    fn node_of(&self, id: &str) -> verve_dom::NodeId {
        let window = self.app.window("forms").expect("the window").id;
        let snapshot = self
            .app
            .shell
            .snapshot(window)
            .expect("a page was published");
        let dom = &snapshot.dom;
        let found = dom
            .descendants(dom.document)
            .into_iter()
            .find(|node| dom.get_attr(*node, "id").as_deref() == Some(id));
        found.expect("the element is in the page")
    }

    fn eval(&self, js: &str) -> String {
        self.app.eval_renderer(self.contents, js)
    }

    fn click(&self, at: (f32, f32)) {
        self.press(at, 1, false);
    }

    fn key(&self, key: &str, modifiers: Modifiers) {
        for down in [true, false] {
            let key = Key {
                key: key.into(),
                code: String::new(),
                modifiers,
                repeat: false,
            };
            self.send(ToRendererInput::Key { down, key });
        }
    }

    /// The border box of the element with this `id`: left, top, width, height.
    fn rect(&self, id: &str) -> [f32; 4] {
        let js = format!(
            "JSON.stringify((r => [r.x, r.y, r.width, r.height])(document.getElementById('{id}').getBoundingClientRect()))"
        );
        let text: String = serde_json::from_str(&self.eval(&js)).expect("a string");
        serde_json::from_str(&text).expect("four numbers")
    }

    /// One press and release at `(x, y)` with the button count a click number gives.
    fn press(&self, at: (f32, f32), count: u32, shift: bool) {
        self.press_on(at, count, shift, None);
    }

    /// [`Page::press`] with the node the shell's hitboxes found under the pointer, as the window
    /// sends it (`None` leaves the finding to the page).
    fn press_on(
        &self,
        (x, y): (f32, f32),
        count: u32,
        shift: bool,
        target: Option<verve_dom::NodeId>,
    ) {
        let modifiers = Modifiers {
            shift,
            ..Modifiers::default()
        };
        for kind in [PointerKind::Down, PointerKind::Up] {
            let pointer = Pointer {
                x,
                y,
                count,
                buttons: u16::from(kind == PointerKind::Down),
                modifiers,
                ..Pointer::default()
            };
            self.send(ToRendererInput::Pointer {
                kind,
                pointer,
                target,
            });
        }
    }

    /// The pointer moved to `(x, y)` with the primary button held.
    fn drag_to(&self, (x, y): (f32, f32)) {
        let pointer = Pointer {
            x,
            y,
            buttons: 1,
            ..Pointer::default()
        };
        self.send(ToRendererInput::Pointer {
            kind: PointerKind::Move,
            pointer,
            target: None,
        });
    }

    /// Where a click lands in the text `chars` characters from the left of the field `id`: the
    /// field's border, padding and the width of that many characters of the page's font, and the
    /// middle of the row. The character width and the height of a line are the twin `<span>`'s,
    /// which the page's own layout gave (Chromium's 15 and 17 are not the headless measurer's).
    fn at_chars(&self, id: &str, chars: usize, row: usize) -> (f32, f32) {
        let [left, top, ..] = self.rect(id);
        let twin = "document.getElementById('w').getBoundingClientRect().width / 3";
        let each: f32 = self.eval(twin).parse().expect("a width");
        let (border, padding) = if id == "ta" { (1., 2.) } else { (2., 2.) };
        let line = self.rect("w")[3];
        (
            left + border + padding + each * chars as f32 + 0.1,
            top + border + padding + line * (row as f32 + 0.5),
        )
    }

    /// What `js` answered, a string as it is: the renderer answers JSON, which quotes it.
    fn text(&self, js: &str) -> String {
        serde_json::from_str(&self.eval(js)).expect("a string")
    }

    /// Waits until `js` answers the string `want`.
    fn says(&self, js: &str, want: &str) {
        let quoted = serde_json::to_string(want).expect("text");
        self.until(js, &quoted);
    }

    /// Waits until `js` answers `want`.
    fn until(&self, js: &str, want: &str) {
        assert!(
            self.app
                .run_until(|app| app.eval_renderer(self.contents, js) == want, TIMEOUT),
            "{js} was {} and not {want}",
            self.eval(js)
        );
    }
}

#[test]
fn the_shell_names_the_element_of_the_words_it_is_over_and_the_page_acts_on_it() {
    let page = launch();
    // The words of a label or a link make no box, so the shell sends their element
    // (`input::hit`): a click on the label's words toggles its checkbox, a click on the link is
    // the link's, and the link is hovered.
    let (label, link) = (page.node_of("lab"), page.node_of("ln"));
    let [x, y, ..] = page.rect("lab");
    page.press_on((x + 60., y + 6.), 1, false, Some(label));
    page.until("document.getElementById('lc').checked", "true");
    let [x, y, ..] = page.rect("ln");
    let pointer = Pointer {
        x: x + 4.,
        y: y + 4.,
        ..Pointer::default()
    };
    page.send(ToRendererInput::Pointer {
        kind: PointerKind::Move,
        pointer,
        target: Some(link),
    });
    page.until("document.getElementById('ln').matches(':hover')", "true");
    // The click is the link's to follow: it is heard, and kept from leaving the page.
    page.eval("document.getElementById('ln').addEventListener('click', (e) => e.preventDefault()); heard.length = 0");
    page.press_on((x + 4., y + 4.), 1, false, Some(link));
    page.says("heard.join()", "click#ln");
}

#[test]
fn an_answer_of_a_popup_that_was_open_over_a_reloaded_page_does_not_reach_the_new_document() {
    let page = launch();
    // The date input is the one the pop-up is for, and the select's pop-up is open too.
    page.eval("document.getElementById('pd').focus(); 0");
    let (date, select) = (page.node_of("pd"), page.node_of("s"));
    // The page goes to a new document before the shell has drawn it: the numbers of its elements
    // start again, so the date input and the select have the same ones.
    page.app.eval_main("win.reload(); 0");
    let loaded = |app: &App| app.eval_main("globalThis.loads || 0") == "2";
    assert!(page.app.run_until(loaded, TIMEOUT));
    page.eval(LISTEN);
    page.send(ToRendererInput::Pick {
        node: date,
        value: "2020-02-29".into(),
    });
    page.send(ToRendererInput::Choose { select, index: 1 });
    // Nothing in the new document was focused or opened, so neither answer was for it. The pick
    // that follows a real focus proves that the answers were not queued.
    page.eval("document.getElementById('pd').focus(); 0");
    page.send(ToRendererInput::Pick {
        node: date,
        value: "2021-03-01".into(),
    });
    page.until("heard.join(' ')", "\"input#pd change#pd\"");
    assert_eq!(page.eval("document.getElementById('s').value"), "\"a\"");
    assert_eq!(
        page.eval("document.getElementById('pd').value"),
        "\"2021-03-01\""
    );
}

#[test]
fn a_checkbox_toggles_when_it_is_clicked() {
    let page = launch();
    page.click((6., 6.));
    page.until("document.getElementById('c').checked", "true");
    page.click((6., 6.));
    page.until("document.getElementById('c').checked", "false");
}

#[test]
fn choosing_an_option_gives_input_then_change_and_choosing_it_again_gives_nothing() {
    let page = launch();
    // The pop-up is open for the select that has the focus.
    page.eval("document.getElementById('s').focus(); 0");
    page.send(ToRendererInput::Choose {
        select: page.node_of("s"),
        index: 1,
    });
    page.until("heard.join(' ')", "\"input#s change#s\"");
    page.eval("heard.length = 0");
    page.send(ToRendererInput::Choose {
        select: page.node_of("s"),
        index: 1,
    });
    // Nothing changed, so nothing is said; a later change shows the first one was not queued.
    page.send(ToRendererInput::Choose {
        select: page.node_of("s"),
        index: 0,
    });
    page.until("heard.join(' ')", "\"input#s change#s\"");
    assert_eq!(page.eval("document.getElementById('s').value"), "\"a\"");
}

#[test]
fn a_value_picked_in_a_colour_or_date_popup_is_the_inputs_and_fires_input_then_change() {
    let page = launch();
    // The pop-up is open for the input that has the focus.
    page.eval("document.getElementById('pc').focus(); 0");
    page.send(ToRendererInput::Pick {
        node: page.node_of("pc"),
        value: "#ff0000".into(),
    });
    page.until("heard.join(' ')", "\"input#pc change#pc\"");
    page.eval("heard.length = 0");
    // The same colour again, and a date that is not one, say nothing; the date after them proves
    // that neither was queued.
    page.send(ToRendererInput::Pick {
        node: page.node_of("pc"),
        value: "#FF0000".into(),
    });
    page.eval("document.getElementById('pd').focus(); 0");
    page.send(ToRendererInput::Pick {
        node: page.node_of("pd"),
        value: "2021-02-29".into(),
    });
    page.send(ToRendererInput::Pick {
        node: page.node_of("pd"),
        value: "2020-02-29".into(),
    });
    page.until("heard.join(' ')", "\"input#pd change#pd\"");
    assert_eq!(
        page.eval("document.getElementById('pc').value"),
        "\"#ff0000\""
    );
    assert_eq!(
        page.eval("document.getElementById('pd').value"),
        "\"2020-02-29\""
    );
}

#[test]
fn a_disabled_option_or_an_index_past_the_list_chooses_nothing() {
    let page = launch();
    page.eval("document.getElementById('s').focus(); 0");
    page.eval(
        "document.getElementById('s').insertAdjacentHTML('beforeend', \
         '<optgroup disabled><option value=c>C</option></optgroup><option value=d hidden>D</option>'); 0",
    );
    for index in [2, 3, 9] {
        page.send(ToRendererInput::Choose {
            select: page.node_of("s"),
            index,
        });
    }
    page.send(ToRendererInput::Choose {
        select: page.node_of("s"),
        index: 1,
    });
    page.until("heard.join(' ')", "\"input#s change#s\"");
    assert_eq!(page.eval("document.getElementById('s').value"), "\"b\"");
}

#[test]
fn control_z_after_a_script_set_the_value_keeps_that_value() {
    let page = launch();
    page.eval("document.getElementById('t').focus(); 0");
    for letter in ["a", "b", "c"] {
        page.key(letter, Modifiers::default());
    }
    page.eval("document.getElementById('t').value = 'xyz'; 0");
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    page.key("z", ctrl);
    // Electron 39.8.10: the history went with the old value, and the new one stays.
    page.until("document.getElementById('t').value", "\"xyz\"");
}

#[test]
fn control_z_takes_back_an_input_methods_commits_one_by_one() {
    use verve_electron::msg::CompositionEvent;
    let page = launch();
    page.eval("document.getElementById('t').focus(); 0");
    for letter in ["a", "b"] {
        page.key(letter, Modifiers::default());
    }
    for text in ["加", "载"] {
        page.send(ToRendererInput::Composition(CompositionEvent::Update {
            text: text.into(),
            selection: None,
        }));
        page.send(ToRendererInput::Composition(CompositionEvent::Commit(
            text.into(),
        )));
    }
    page.until("document.getElementById('t').value", "\"ab加载\"");
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    // Electron 39.8.10: "ab加" and then "".
    page.key("z", ctrl);
    page.until("document.getElementById('t').value", "\"ab加\"");
    page.key("z", ctrl);
    page.until("document.getElementById('t').value", "\"\"");
}

#[test]
fn control_z_in_a_field_takes_back_the_typing() {
    let page = launch();
    page.eval("document.getElementById('t').focus(); 0");
    for letter in ["h", "i"] {
        page.key(letter, Modifiers::default());
    }
    page.until("document.getElementById('t').value", "\"hi\"");
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    page.key("z", ctrl);
    page.until("document.getElementById('t').value", "\"\"");
    // Ctrl+Y (redo) brings it back.
    page.key("y", ctrl);
    page.until("document.getElementById('t').value", "\"hi\"");
}

#[test]
fn undo_by_script_menu_or_web_contents_reaches_the_focused_field() {
    let page = launch();
    let value = "document.getElementById('t').value";
    page.eval("document.getElementById('t').focus(); 0");
    for letter in ["h", "i"] {
        page.key(letter, Modifiers::default());
    }
    page.until(value, "\"hi\"");
    // `document.execCommand('undo')` goes to the field, as it does in Electron 39.8.10 for a
    // focused input, and so do redo and `webContents.undo()`.
    assert_eq!(page.eval("document.execCommand('undo')"), "true");
    page.until(value, "\"\"");
    assert_eq!(page.eval("document.execCommand('redo')"), "true");
    page.until(value, "\"hi\"");
    page.app.eval_main("win.webContents.undo()");
    page.until(value, "\"\"");
    // A script that sets the value ends the history, even when it sets the text it had.
    for letter in ["y", "o"] {
        page.key(letter, Modifiers::default());
    }
    page.until(value, "\"yo\"");
    page.eval("document.getElementById('t').value = 'yo'; 0");
    assert_eq!(page.eval("document.execCommand('undo')"), "false");
    assert_eq!(page.eval(value), "\"yo\"");
}

/// Control, its twin, and how the twin's width is taken: as it is, rounded or rounded up.
const TWINS: [(&str, &str, &str); 5] = [
    ("button", "t-button", "exact"),
    ("submit", "t-submit", "exact"),
    ("select", "t-select", "ceil"),
    ("list", "t-list", "exact"),
    ("textarea", "t-textarea", "ceil"),
];
/// The controls of each row of the fixture.
const ROWS: [&[&str]; 5] = [
    &["text", "password", "empty"],
    &["checkbox", "checked", "radio", "radio-on", "range", "color"],
    &["button", "submit", "select", "number"],
    &["progress", "meter", "date", "file"],
    &["textarea", "list"],
];

/// Every control of the fixture `tests/electron/apps/forms` is as big as Electron 39.8.10 made
/// it (`expected-geometry.json`, written by that app's `main.js` at a device scale factor of 1
/// and the language en-US).
///
/// A headless page measures text with `HeadlessMeasurer` (half an em a character), so a size
/// that follows the width of text cannot equal Chromium's. Each of those controls has a twin
/// `<span>` with its text beside it in the fixture, and what is compared is how much bigger the
/// control is than its twin, which does not depend on the measurer. A size that follows the font
/// size alone, and a position within 2px (the headless ascent is not Arial's), are compared
/// directly. Chromium lays out in 1/64 of a pixel.
#[test]
fn the_forms_fixture_has_the_geometry_chromium_gave_it() {
    const FIXTURE: &str = include_str!("../../../../tests/electron/apps/forms/index.html");
    const EXPECTED: &str =
        include_str!("../../../../tests/electron/apps/forms/expected-geometry.json");
    const LINE_OF_TEXT: [&str; 2] = ["button", "submit"];
    const STANDS_ON_TEXT: [&str; 2] = ["date", "select"];
    const SLACK: f64 = 0.02;
    let page = serde_json::to_string(FIXTURE).expect("the page is text");
    let main = format!(
        "const {{ BrowserWindow }} = require('electron');
         const win = new BrowserWindow({{ title: 'forms', width: 480, height: 270, show: false }});
         win.loadURL('data:text/html,' + encodeURIComponent({page}));"
    );
    let app = App::launch_script(&main, &[]);
    let contents = app.window("forms").expect("the window was made").contents;
    let ask = "JSON.stringify(Object.fromEntries([...document.querySelectorAll('[id]')].map((e) => { const r = e.getBoundingClientRect(); return [e.id, [r.x, r.y, r.width, r.height]]; })))";
    let ready = |app: &App| app.eval_renderer(contents, ask).len() > 100;
    assert!(app.run_until(ready, TIMEOUT), "the page was laid out");
    let ours: String = serde_json::from_str(&app.eval_renderer(contents, ask)).expect("a string");
    let rects = |text: &str| -> std::collections::BTreeMap<String, [f64; 4]> {
        serde_json::from_str(text).expect("rectangles")
    };
    let (ours, theirs) = (rects(&ours), rects(EXPECTED));
    // The top of a row's empty marker is the baseline of the row: how far a control is from it
    // does not depend on where the row is. It is exact for a box that stands on its edge. For one
    // that stands on its text it is off by the difference between the headless ascent (0.8em)
    // and Arial's (about 0.905em, 1.4px at 13.33px) plus Chromium's rounding of the line: 1.83px
    // for the date and the select, so those get 2.5px. A wrong baseline rule is off by 6px or
    // more, which both bounds still catch.
    let marker_gap = |boxes: &std::collections::BTreeMap<String, [f64; 4]>, id: &str, y: f64| {
        let row = ROWS
            .iter()
            .position(|row| row.contains(&id))
            .map_or(1, |at| at + 1);
        (boxes[&format!("m{row}")][1] - y).abs()
    };
    let twin_of = |id: &str| TWINS.iter().find(|(control, ..)| *control == id);
    let y_slack = |id: &str| {
        if STANDS_ON_TEXT.contains(&id) {
            2.5
        } else {
            2.
        }
    };
    let mut wrong = Vec::new();
    for (id, want) in &theirs {
        if id.starts_with("t-") {
            continue;
        }
        let got = ours.get(id).copied().unwrap_or_default();
        let (mut width, mut height) = ((got[2], want[2]), (got[3], want[3]));
        if let Some((_, twin, how)) = twin_of(id) {
            let (Some(here), Some(there)) = (ours.get(*twin).copied(), theirs.get(*twin).copied())
            else {
                wrong.push(format!(
                    "{id}: its twin {twin} is missing from {}",
                    if ours.contains_key(*twin) {
                        "expected-geometry.json"
                    } else {
                        "the page"
                    }
                ));
                continue;
            };
            let take = |size: f64| match *how {
                "ceil" => size.ceil(),
                "round" => size.round(),
                _ => size,
            };
            width = (got[2] - take(here[2]), want[2] - take(there[2]));
            if LINE_OF_TEXT.contains(&id.as_str()) {
                height = (got[3] - here[3], want[3] - there[3]);
            }
        }
        if (width.0 - width.1).abs() > SLACK
            || (height.0 - height.1).abs() > SLACK
            || (marker_gap(&ours, id, got[1]) - marker_gap(&theirs, id, want[1])).abs()
                > y_slack(id)
        {
            wrong.push(format!(
                "{id}: width {:.3} height {:.3} y {:.3}, Chromium {:.3} {:.3} {:.3}",
                width.0, height.0, got[1], width.1, height.1, want[1]
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_click_in_a_field_puts_the_caret_at_the_nearest_boundary() {
    let page = launch();
    page.press(page.at_chars("f", 3, 0), 1, false);
    page.until(
        "document.activeElement.id + document.getElementById('f').selectionStart",
        "\"f3\"",
    );
    // Past the end of the text, and left of the start.
    let [left, top, width, height] = page.rect("f");
    page.press((left + width - 3., top + height / 2.), 1, false);
    page.until("document.getElementById('f').selectionStart", "9");
    page.press((left + 1., top + height / 2.), 1, false);
    page.until("document.getElementById('f').selectionStart", "0");
    // A click in the third line of a text area, which is empty, and at the bottom of its box,
    // which is on the last line it shows ("four", of which x is past the end): the end of that
    // line (Electron 39.8.10, `p32c-review/fld-out.json`).
    page.press(page.at_chars("ta", 1, 2), 1, false);
    page.until("document.getElementById('ta').selectionStart", "8");
    let [tx, ty, tw, th] = page.rect("ta");
    page.press((tx + tw / 2., ty + th - 1.), 1, false);
    page.until("document.getElementById('ta').selectionStart", "13");
}

#[test]
fn a_click_below_the_text_of_an_input_goes_by_x_and_one_on_a_leading_empty_line_is_there() {
    let page = launch();
    // The padding under the row of an input is still its row: 3 characters in is 3, not the end.
    let (x, _) = page.at_chars("f", 3, 0);
    let [_, top, _, height] = page.rect("f");
    page.press((x, top + height - 0.5), 1, false);
    page.until("document.getElementById('f').selectionStart", "3");
    page.press((x, top + 0.5), 1, false);
    page.until("document.getElementById('f').selectionStart", "3");
    // A text area that starts with two empty lines: a click on the second is at 1, not the end.
    page.eval("document.getElementById('ta').value = '\\n\\nabc'; 0");
    page.press(page.at_chars("ta", 2, 1), 1, false);
    page.until("document.getElementById('ta').selectionStart", "1");
    page.press(page.at_chars("ta", 2, 0), 1, false);
    page.until("document.getElementById('ta').selectionStart", "0");
}

#[test]
fn a_mouse_move_does_not_scroll_a_field_back_to_its_caret() {
    let page = launch();
    let lines = "Array.from({ length: 12 }, (_, i) => 'line ' + i).join('\\n')";
    page.eval(&format!(
        "const ta = document.getElementById('ta'); ta.value = {lines}; ta.focus(); ta.setSelectionRange(0, 0); ta.scrollTop = 30; 0"
    ));
    page.until("document.getElementById('ta').scrollTop", "30");
    // Electron 39.8.10: a scrolled text area with the caret out of sight stays so through mouse
    // moves; only typing or the arrows bring the caret back.
    let [x, y, ..] = page.rect("ta");
    page.send(ToRendererInput::Pointer {
        kind: PointerKind::Move,
        pointer: Pointer {
            x: x + 5.,
            y: y + 5.,
            ..Pointer::default()
        },
        target: None,
    });
    assert_eq!(page.eval("document.getElementById('ta').scrollTop"), "30");
    // The caret's line is revealed from the padding box's top (2px of padding).
    page.key("ArrowRight", Modifiers::default());
    page.until("document.getElementById('ta').scrollTop", "2");
}

#[test]
fn double_click_takes_a_word_with_its_spaces_and_shift_click_and_drag_extend() {
    let page = launch();
    page.press(page.at_chars("f", 1, 0), 1, false);
    page.press(page.at_chars("f", 1, 0), 2, false);
    // Electron 39.8.10: the word under the pointer and the space after it.
    // macOS 上只选中单词。
    page.until("document.getElementById('f').value.slice(document.getElementById('f').selectionStart, document.getElementById('f').selectionEnd)", if cfg!(target_os = "macos") { "\"abcd\"" } else { "\"abcd \"" });
    page.press(page.at_chars("f", 1, 0), 1, false);
    page.press(page.at_chars("f", 6, 0), 1, true);
    page.until("document.getElementById('f').selectionStart + ',' + document.getElementById('f').selectionEnd", "\"1,6\"");
    // Triple click selects the whole input; in a text area, the line.
    page.press(page.at_chars("f", 2, 0), 3, false);
    page.until("document.getElementById('f').selectionEnd", "9");
    page.press(page.at_chars("ta", 1, 1), 3, false);
    page.until("document.getElementById('ta').selectionStart + ',' + document.getElementById('ta').selectionEnd", "\"4,8\"");
    // A drag from the second character to beyond the right edge reaches the end.
    let from = page.at_chars("f", 1, 0);
    let [left, _, width, _] = page.rect("f");
    page.send(ToRendererInput::Pointer {
        kind: PointerKind::Down,
        pointer: Pointer {
            x: from.0,
            y: from.1,
            count: 1,
            buttons: 1,
            ..Pointer::default()
        },
        target: None,
    });
    page.drag_to(page.at_chars("f", 4, 0));
    page.until("document.getElementById('f').selectionStart + ',' + document.getElementById('f').selectionEnd", "\"1,4\"");
    page.drag_to((left + width + 40., from.1 + 30.));
    page.until("document.getElementById('f').selectionEnd", "9");
}

#[test]
fn typing_past_the_edge_scrolls_the_field_to_the_caret_and_home_scrolls_back() {
    let page = launch();
    page.press(page.at_chars("f", 9, 0), 1, false);
    page.send(ToRendererInput::Text("0123456789".repeat(8)));
    page.until("document.getElementById('f').scrollLeft > 0", "true");
    // The caret is at the right edge, with the paddings after it: 89 characters in, less the
    // field's client width. (`scrollWidth` is rounded and `scrollLeft` is not, so they are not
    // compared; `clientWidth` is whole too, which the 1px of slack takes.)
    page.until(
        "(e => Math.abs(e.scrollLeft - (89 * document.getElementById('w').getBoundingClientRect().width / 3 + 4 - e.clientWidth)) < 1)(document.getElementById('f'))",
        "true",
    );
    page.key("Home", Modifiers::default());
    page.until("document.getElementById('f').scrollLeft", "0");
    // A text area follows the caret down its lines.
    page.press(page.at_chars("ta", 0, 0), 1, false);
    for _ in 0..8 {
        page.key("Enter", Modifiers::default());
    }
    page.until("document.getElementById('ta').scrollTop > 0", "true");
}

#[test]
fn the_keys_of_a_closed_select_change_its_choice_at_once() {
    let page = launch();
    page.eval("document.getElementById('s').focus(); 0");
    let value = "document.getElementById('s').value";
    // Electron 39.8.10: Down, Up, End, Home and a letter each change the value with `input` and
    // `change`, and Home on the first option changes nothing.
    page.key("ArrowDown", Modifiers::default());
    page.until(value, "\"b\"");
    page.until("heard.join(' ')", "\"input#s change#s\"");
    page.key("ArrowUp", Modifiers::default());
    page.until(value, "\"a\"");
    page.key("End", Modifiers::default());
    page.until(value, "\"b\"");
    page.key("a", Modifiers::default());
    page.until(value, "\"a\"");
    // Home and Up on the first option change nothing, and say nothing.
    page.eval("heard.length = 0");
    page.key("Home", Modifiers::default());
    page.key("ArrowUp", Modifiers::default());
    assert_eq!(page.eval("heard.join(' ')"), "\"\"");
    // Page Down is three options on, which is the end of two.
    page.key("PageDown", Modifiers::default());
    page.until(value, "\"b\"");
}

#[test]
fn a_range_follows_the_pointer_in_steps_and_says_change_when_it_is_let_go() {
    let page = launch();
    let value = "document.getElementById('r').value";
    // Electron 39.8.10: no attribute gives the middle; a press moves the thumb and says `input`.
    page.until(value, "\"0.5\"");
    let [left, top, width, height] = page.rect("r");
    let at = |share: f32| (left + 6. + (width - 12.) * share, top + height / 2.);
    page.eval("heard.length = 0");
    let down = |x: f32, y: f32| ToRendererInput::Pointer {
        kind: PointerKind::Down,
        pointer: Pointer {
            x,
            y,
            count: 1,
            buttons: 1,
            ..Pointer::default()
        },
        target: None,
    };
    page.send(down(at(0.32).0, at(0.32).1));
    page.until(value, "\"0.3\"");
    page.until("heard.join(' ')", "\"input#r\"");
    // Dragging past the end goes to the end, with `input` for each change and no `change` yet.
    page.drag_to((left + width + 40., top + height / 2.));
    page.until(value, "\"1\"");
    assert!(!page.eval("heard.join(' ')").contains("change"));
    page.send(ToRendererInput::Pointer {
        kind: PointerKind::Up,
        pointer: Pointer {
            x: left + width + 40.,
            y: top + height / 2.,
            count: 1,
            buttons: 0,
            ..Pointer::default()
        },
        target: None,
    });
    page.until(
        "heard.join(' ').startsWith('input#r input#r change#r')",
        "true",
    );
    // Keys: a step, a tenth of the range, and the ends.
    page.eval("heard.length = 0; document.getElementById('r').focus(); 0");
    page.key("ArrowLeft", Modifiers::default());
    page.until(value, "\"0.9\"");
    page.key("PageDown", Modifiers::default());
    page.until(value, "\"0.8\"");
    page.key("Home", Modifiers::default());
    page.until(value, "\"0\"");
    page.until(
        "heard.join(' ')",
        "\"input#r change#r input#r change#r input#r change#r\"",
    );
}

/// The middle of the element with this `id`.
fn middle(page: &Page, id: &str) -> (f32, f32) {
    let [x, y, width, height] = page.rect(id);
    (x + width / 2., y + height / 2.)
}

fn scratch_file(name: &str, text: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, text).expect("a scratch file");
    path
}

#[test]
fn a_file_dialog_that_is_cancelled_fires_cancel_and_nothing_else() {
    let page = launch();
    page.app.shell.queue_dialog_answer(DialogResult::Open {
        canceled: true,
        file_paths: Vec::new(),
    });
    page.click(middle(&page, "fi"));
    page.says("heard.join()", "click#fi,cancel#fi");
    assert_eq!(page.eval("document.getElementById('fi').files.length"), "0");
    let asked = page.app.shell.dialogs();
    let (
        _,
        DialogSpec::Open {
            properties,
            filters,
            ..
        },
    ) = &asked[0]
    else {
        panic!("{asked:?}");
    };
    assert!(!properties.multi_selections && filters.is_empty());
}

#[test]
fn a_chosen_file_is_set_and_input_then_change_fire_and_choosing_it_again_cancels() {
    let page = launch();
    let path = scratch_file("verve-p32-forms-a.txt", "hello");
    let answer = DialogResult::Open {
        canceled: false,
        file_paths: vec![path.clone()],
    };
    page.app.shell.queue_dialog_answer(answer.clone());
    page.click(middle(&page, "fi"));
    page.says("heard.join()", "click#fi,input#fi,change#fi");
    let named = "(f => [f.files.length, f.files[0].name, f.files[0].size].join())(document.getElementById('fi'))";
    assert_eq!(page.text(named), "1,verve-p32-forms-a.txt,5");
    page.eval("heard.length = 0");
    page.app.shell.queue_dialog_answer(answer);
    page.click(middle(&page, "fi"));
    page.says("heard.join()", "click#fi,cancel#fi");
    std::fs::remove_file(path).ok();
}

#[test]
fn a_multiple_file_input_takes_every_file_and_its_accept_becomes_a_filter() {
    let page = launch();
    let (a, b) = (
        scratch_file("verve-p32-forms-b.png", "1"),
        scratch_file("verve-p32-forms-c.png", "22"),
    );
    page.app.shell.queue_dialog_answer(DialogResult::Open {
        canceled: false,
        file_paths: vec![a.clone(), b.clone()],
    });
    page.click(middle(&page, "fm"));
    page.says("heard.join()", "click#fm,input#fm,change#fm");
    let names = "[...document.getElementById('fm').files].map(f => f.name).join()";
    assert_eq!(
        page.text(names),
        "verve-p32-forms-b.png,verve-p32-forms-c.png"
    );
    let asked = page.app.shell.dialogs();
    let (
        _,
        DialogSpec::Open {
            properties,
            filters,
            ..
        },
    ) = &asked[0]
    else {
        panic!("{asked:?}");
    };
    assert!(properties.multi_selections);
    assert_eq!(filters[0].extensions[0], "png");
    assert!(filters[0].extensions.contains(&"jpg".to_owned()));
    std::fs::remove_file(a).ok();
    std::fs::remove_file(b).ok();
}

#[test]
fn enter_and_space_on_a_focused_file_input_open_the_dialog() {
    let page = launch();
    page.eval("document.getElementById('fi').focus(); 0");
    page.key("Enter", Modifiers::default());
    page.says("heard.join()", "click#fi,cancel#fi");
    page.eval("heard.length = 0");
    page.key(" ", Modifiers::default());
    page.says("heard.join()", "click#fi,cancel#fi");
    assert_eq!(page.app.shell.dialogs().len(), 2);
}

#[test]
fn a_scripts_click_opens_the_dialog_only_inside_a_persons_activation() {
    let page = launch();
    // From the page itself, with nobody having pressed anything: the click is heard.
    page.eval("document.getElementById('fi').click(); 0");
    page.says("heard.join()", "click#fi");
    // From a button's handler, inside the press that gave it activation (the upload pattern).
    // The one `cancel` here is of the dialog this press asked for: a dialog the first click had
    // asked for would have cancelled before it, and the heard line would have two.
    page.click(middle(&page, "bt"));
    page.says("heard.join()", "click#fi,click#fi,click#bt,cancel#fi");
    assert_eq!(page.app.shell.dialogs().len(), 1);
}

#[test]
fn execute_javascript_with_a_user_gesture_gives_the_script_the_activation() {
    let page = launch();
    // Electron 39.8.10 (`p32f/act`, `p32h/act`): `executeJavaScript(code, true)` opens the chooser
    // from a script, and without the flag the same click opens nothing. The activation is
    // Blink's five seconds, so a click from a timer or after an `await` has it too. Each answer
    // is a `cancel` of its own, which the heard line counts: a dialog the click without the flag
    // asked for would have cancelled before the next one.
    let click = "document.getElementById('fi').click()";
    page.app
        .eval_main(&format!("win.webContents.executeJavaScript(\"{click}\")"));
    page.says("heard.join()", "click#fi");
    page.app.eval_main(&format!(
        "win.webContents.executeJavaScript(\"{click}\", true)"
    ));
    page.says("heard.join()", "click#fi,click#fi,cancel#fi");
    page.eval("heard.length = 0");
    let later = [
        format!("setTimeout(() => {click}, 0)"),
        format!("(async () => {{ await 0; {click} }})()"),
    ];
    for code in later {
        page.app.eval_main(&format!(
            "win.webContents.executeJavaScript({}, true)",
            serde_json::to_string(&code).expect("text")
        ));
        page.says("heard.join()", "click#fi,cancel#fi");
        page.eval("heard.length = 0");
    }
    assert_eq!(page.app.shell.dialogs().len(), 3);
}

#[test]
fn execute_javascript_in_an_isolated_world_takes_the_user_gesture_too() {
    let page = launch();
    // Electron 39.8.10 (`p32h/act`, `iso_sync_*`): the third argument is the flag here as well.
    let click = "[{ code: \"document.getElementById('fi').click()\" }]";
    page.app.eval_main(&format!(
        "win.webContents.executeJavaScriptInIsolatedWorld(1, {click})"
    ));
    page.says("heard.join()", "click#fi");
    page.app.eval_main(&format!(
        "win.webContents.executeJavaScriptInIsolatedWorld(1, {click}, true)"
    ));
    page.says("heard.join()", "click#fi,click#fi,cancel#fi");
    assert_eq!(page.app.shell.dialogs().len(), 1);
}

#[test]
fn an_answer_to_a_dialog_is_not_given_to_the_page_that_came_after_it() {
    assert_eq!(answered_after(true), 0, "a new document hears nothing");
    // The same steps with no reload give the file, so the check above can fail.
    assert_eq!(answered_after(false), 1);
}

/// How many files the file input has once its dialog, asked before a reload if `reload`, is
/// answered with one file.
fn answered_after(reload: bool) -> usize {
    let page = launch();
    page.app.shell.hold_dialogs(true);
    page.click(middle(&page, "fi"));
    assert!(
        page.app
            .run_until(|app| !app.shell.dialogs().is_empty(), TIMEOUT)
    );
    let (call, _) = page.app.shell.dialogs()[0].clone();
    if reload {
        // The page goes to a new document, which has a file input under the same number.
        page.app.eval_main("win.reload(); 0");
        let loaded = |app: &App| app.eval_main("globalThis.loads || 0") == "2";
        assert!(page.app.run_until(loaded, TIMEOUT));
        page.eval(LISTEN);
    }
    let path = scratch_file("verve-p32-forms-e.txt", "x");
    let answer = DialogResult::Open {
        canceled: false,
        file_paths: vec![path.clone()],
    };
    assert!(page.app.shell.answer_dialog(call, answer));
    // The main process has run the answer once it answers this, and what it sent the page is
    // queued ahead of the page's next job.
    page.app.eval_main("0");
    let count = page.eval("document.getElementById('fi').files.length");
    std::fs::remove_file(path).ok();
    count.parse().expect("a number")
}

/// The `button` width of the file input `id` in the display list the shell last drew.
fn file_button(page: &Page, id: &str) -> Option<f32> {
    let window = page.app.window("forms").expect("the window").id;
    let node = page.node_of(id);
    let (list, _) = page.app.shell.display_list(window)?;
    list.items.iter().find_map(|item| match item {
        verve_layout::PaintItem::Control(ctrl) if ctrl.node == node => match ctrl.kind {
            verve_layout::ControlKind::File { button, .. } => Some(button),
            _ => None,
        },
        _ => None,
    })
}

#[test]
fn a_file_input_is_drawn_with_a_button_that_holds_its_text_and_keeps_its_size() {
    let page = launch();
    assert_close(page.rect("fi")[2..].to_vec(), [253., 21.]);
    let empty = file_button(&page, "fi").expect("the file input draws a button");
    assert!(empty > 40. && empty < 130., "{empty}");
    let more = file_button(&page, "fm").expect("the multiple one too");
    assert!(
        more > empty,
        "Choose Files is wider than Choose File: {more} and {empty}"
    );
    let path = scratch_file("verve-p32-forms-d.txt", "x");
    page.app.shell.queue_dialog_answer(DialogResult::Open {
        canceled: false,
        file_paths: vec![path.clone()],
    });
    page.click(middle(&page, "fi"));
    page.until("document.getElementById('fi').files.length", "1");
    assert_close(page.rect("fi")[2..].to_vec(), [253., 21.]);
    std::fs::remove_file(path).ok();
}

/// `got` is within a 64th of a pixel of `want`: the layout rounds to that.
fn assert_close(got: Vec<f32>, want: [f32; 2]) {
    let near = got.len() == 2 && got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1. / 64.);
    assert!(near, "{got:?} is not {want:?}");
}

#[test]
fn an_authors_padding_adds_to_the_file_inputs_own_size() {
    let page = launch();
    // Chromium's file input has no padding of its own: 5px on each side makes 263 by 31, and
    // the button starts inside it.
    assert_close(page.rect("fp")[2..].to_vec(), [263., 31.]);
    let window = page.app.window("forms").expect("the window").id;
    let node = page.node_of("fp");
    let (list, _) = page.app.shell.display_list(window).expect("a list");
    let inset = list.items.iter().find_map(|item| match item {
        verve_layout::PaintItem::Control(ctrl) if ctrl.node == node => match ctrl.kind {
            verve_layout::ControlKind::File { inset, .. } => Some(inset),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(inset, Some([5.; 4]));
}

#[test]
fn an_input_answers_the_number_of_its_job_which_grows_with_each_one() {
    let page = launch();
    let first = page
        .app
        .hub
        .input(page.contents, ToRendererInput::Text("a".into()));
    let second = page
        .app
        .hub
        .input(page.contents, ToRendererInput::Text("b".into()));
    assert!(first > 0 && second > first, "{first} then {second}");
    let nobody = page
        .app
        .hub
        .input(page.contents + 1000, ToRendererInput::Text("c".into()));
    assert_eq!(nobody, 0, "a page that is not there takes no job");
}

const CTRL: Modifiers = Modifiers {
    ctrl: true,
    shift: false,
    alt: false,
    meta: false,
};
const SHIFT: Modifiers = Modifiers {
    ctrl: false,
    shift: true,
    alt: false,
    meta: false,
};

impl Page {
    /// The middle of row `row` of the list box `id` that `rows` rows of the same height fill
    /// inside a 1px border and no padding. A box with another border, a padding or a height of
    /// its own is [`Page::row_in`].
    fn row(&self, id: &str, rows: f32, row: usize) -> (f32, f32) {
        let [x, y, _, height] = self.rect(id);
        let each = (height - 2.) / rows;
        (x + 10., y + 1. + each * (row as f32 + 0.5))
    }

    /// The middle of row `row` of a list box `id` whose rows start `inside` below its top and
    /// are `each` apart: what its style says, not what its height comes to.
    fn row_in(&self, id: &str, (inside, each): (f32, f32), row: usize) -> (f32, f32) {
        let [x, y, ..] = self.rect(id);
        (x + 14., y + inside + each * (row as f32 + 0.5))
    }

    /// One press and release at `at` with `modifiers` held.
    fn click_with(&self, at: (f32, f32), modifiers: Modifiers) {
        self.press_at(at, PointerKind::Down, modifiers);
        self.press_at(at, PointerKind::Up, modifiers);
    }

    fn press_at(&self, (x, y): (f32, f32), kind: PointerKind, modifiers: Modifiers) {
        let pointer = Pointer {
            x,
            y,
            count: 1,
            buttons: u16::from(kind == PointerKind::Down),
            modifiers,
            ..Pointer::default()
        };
        self.send(ToRendererInput::Pointer {
            kind,
            pointer,
            target: None,
        });
    }

    /// Waits until the options of the select `id` that are chosen read `want` together.
    fn picked(&self, id: &str, want: &str) {
        let js = format!(
            "[...document.getElementById('{id}').selectedOptions].map(o => o.text).join('')"
        );
        self.says(&js, want);
    }

    fn chosen(&self, id: &str) -> String {
        let js = format!(
            "[...document.getElementById('{id}').selectedOptions].map(o => o.text).join('')"
        );
        self.text(&js)
    }
}

#[test]
fn clicking_a_row_of_a_list_box_picks_it_and_says_input_and_change_before_the_click() {
    let page = launch();
    // The click is on the row: its target is the option, which has no id (Electron 39.8.10,
    // `p32f/lb2`), where `input` and `change` are on the select.
    page.click(page.row("lb", 4., 2));
    page.says("heard.join()", "input#lb,change#lb,click#");
    assert_eq!(page.chosen("lb"), "C");
    page.eval("heard.length = 0");
    page.click(page.row("lb", 4., 0));
    page.says("heard.join()", "input#lb,change#lb,click#");
    assert_eq!(page.chosen("lb"), "A");
}

#[test]
fn the_mouse_events_of_a_list_box_target_the_option_under_the_pointer() {
    let page = launch();
    // Electron 39.8.10 (`p32f/lb2`, `target`): `mousedown`, `mouseup` and `click` say OPTION.
    page.eval(
        "globalThis.seen = []; for (const kind of ['mousedown', 'mouseup', 'click'])          document.getElementById('lb').addEventListener(kind, (e) =>          seen.push(kind + ':' + e.target.tagName + ':' + e.target.text)); 0",
    );
    page.click(page.row("lb", 4., 2));
    page.says(
        "seen.join(' ')",
        "mousedown:OPTION:C mouseup:OPTION:C click:OPTION:C",
    );
}

#[test]
fn the_mouse_events_of_a_list_box_target_the_option_when_the_shell_names_the_select() {
    let page = launch();
    // The window's hitbox over a list box is the select (its rows are text, not boxes), and it
    // sends that node with each pointer message. The row is still the target.
    page.eval(
        "globalThis.seen = []; for (const kind of ['mousedown', 'mouseup', 'click', 'mousemove'])          document.getElementById('lb').addEventListener(kind, (e) =>          seen.push(kind + ':' + e.target.tagName + ':' + e.target.text)); 0",
    );
    let (x, y) = page.row("lb", 4., 2);
    let select = page.node_of("lb");
    let pointer = Pointer {
        x,
        y,
        ..Pointer::default()
    };
    page.send(ToRendererInput::Pointer {
        kind: PointerKind::Move,
        pointer,
        target: Some(select),
    });
    page.press_on((x, y), 1, false, Some(select));
    page.says(
        "seen.join(' ')",
        "mousemove:OPTION:C mousedown:OPTION:C mouseup:OPTION:C click:OPTION:C",
    );
}

#[test]
fn a_list_box_has_no_choice_until_a_row_is_picked_and_the_first_row_can_be_picked() {
    let page = launch();
    // Electron 39.8.10 (`p32f/lb2`, `fresh_state`): no row chosen, so `value` is empty and
    // `selectedIndex` is -1, and a click on row 0 picks it and fires what any pick fires.
    let state = "(e => [e.value, e.selectedIndex, e.selectedOptions.length].join())";
    assert_eq!(
        page.text(&format!("{state}(document.getElementById('ls'))")),
        ",-1,0"
    );
    page.click(page.row("ls", 3., 0));
    page.says("heard.join()", "input#ls,change#ls,click#");
    assert_eq!(
        page.text(&format!("{state}(document.getElementById('ls'))")),
        "A,0,1"
    );
}

#[test]
fn ctrl_clicks_toggle_rows_and_shift_clicks_reach_from_the_anchor() {
    let page = launch();
    // Electron 39.8.10 (`p32f/lb2`, `ctrl`, `shift`, `ctrl_shift` of `p32e/lb`): Shift reaches from
    // the row last pressed and replaces the selection; a Ctrl press moves that row.
    page.click(page.row("lb", 4., 1));
    page.click_with(page.row("lb", 4., 3), SHIFT);
    page.picked("lb", "BCD");
    page.click_with(page.row("lb", 4., 0), SHIFT);
    page.picked("lb", "AB");
    page.click_with(page.row("lb", 4., 3), CTRL);
    page.picked("lb", "ABD");
    page.click_with(page.row("lb", 4., 3), CTRL);
    page.picked("lb", "AB");
    // The row of that last Ctrl press, D, is the anchor now.
    page.click_with(page.row("lb", 4., 3), SHIFT);
    page.picked("lb", "D");
    page.click_with(page.row("lb", 4., 0), SHIFT);
    page.picked("lb", "ABCD");
}

#[test]
fn ctrl_and_shift_together_reach_from_the_anchor_and_replace_the_selection() {
    let page = launch();
    // Electron 39.8.10 (`p32f/lb3`, `cs_selected`): B, Ctrl+D, Ctrl+Shift+D gives D (from the
    // anchor D, the old selection gone), and then Ctrl+Shift+B gives BCD.
    let both = Modifiers {
        shift: true,
        ..CTRL
    };
    page.click(page.row("lb", 4., 1));
    page.click_with(page.row("lb", 4., 3), CTRL);
    page.picked("lb", "BD");
    page.click_with(page.row("lb", 4., 3), both);
    page.picked("lb", "D");
    page.click_with(page.row("lb", 4., 1), both);
    page.picked("lb", "BCD");
}

#[test]
fn shift_reaches_from_the_chosen_option_when_no_row_was_pressed_yet() {
    let page = launch();
    page.eval("document.getElementById('lb').options[1].selected = true; 0");
    page.click_with(page.row("lb", 4., 3), SHIFT);
    page.until("document.getElementById('lb').selectedOptions.length", "3");
    assert_eq!(page.chosen("lb"), "BCD");
}

#[test]
fn dragging_over_rows_follows_the_pointer_and_the_page_hears_change_once_when_it_is_let_go() {
    let page = launch();
    page.press_at(
        page.row("lb", 4., 0),
        PointerKind::Down,
        Modifiers::default(),
    );
    page.drag_to(page.row("lb", 4., 2));
    page.until("document.getElementById('lb').selectedOptions.length", "3");
    assert_eq!(page.chosen("lb"), "ABC");
    assert_eq!(
        page.eval("heard.join()"),
        "\"\"",
        "nothing is said while the button is down"
    );
    page.drag_to(page.row("lb", 4., 1));
    page.until("document.getElementById('lb').selectedOptions.length", "2");
    // Below the box nothing is under the pointer, and the selection stays (`drag_out`).
    let [x, y, _, height] = page.rect("lb");
    page.drag_to((x + 10., y + height + 30.));
    page.eval("0");
    assert_eq!(page.chosen("lb"), "AB");
    page.drag_to(page.row("lb", 4., 1));
    assert_eq!(page.chosen("lb"), "AB");
    page.press_at(page.row("lb", 4., 1), PointerKind::Up, Modifiers::default());
    // The press was on row A and the release is on row B, so the click goes to their nearest
    // common ancestor, the select (UI Events: not observed in Electron, the `lb2` drag probe logs
    // selections only). A click on one row keeps `click#`, the option, in the tests above.
    page.says("heard.join()", "input#lb,change#lb,click#lb");
    assert_eq!(page.chosen("lb"), "AB");
}

#[test]
fn the_keys_of_a_list_box_pick_extend_move_and_toggle_and_keep_the_row_in_sight() {
    let page = launch();
    page.click(page.row("lb", 4., 1));
    page.eval("heard.length = 0");
    // A handler that reads geometry runs while the keys are handled.
    page.eval("document.getElementById('lb').addEventListener('change', e => { e.target.getBoundingClientRect(); }); 0");
    page.key("ArrowDown", Modifiers::default());
    page.until("document.getElementById('lb').value", "\"C\"");
    page.key("ArrowDown", SHIFT);
    page.key("ArrowDown", SHIFT);
    page.until("document.getElementById('lb').selectedOptions.length", "3");
    assert_eq!(page.chosen("lb"), "CDE");
    page.key("ArrowUp", SHIFT);
    page.until("document.getElementById('lb').selectedOptions.length", "2");
    page.key("End", Modifiers::default());
    page.until("document.getElementById('lb').value", "\"H\"");
    // The last four rows are in sight: the box has scrolled by the four above them.
    let bottom = "(e => Math.abs(e.scrollTop - (e.getBoundingClientRect().height - 2)) < 0.01)(document.getElementById('lb'))";
    page.until(bottom, "true");
    page.key("Home", Modifiers::default());
    page.until("document.getElementById('lb').value", "\"A\"");
    page.until("document.getElementById('lb').scrollTop", "0");
    // Ctrl moves the active row and picks nothing; Ctrl+Space turns it on, a second time off.
    page.key("ArrowDown", CTRL);
    page.key(" ", CTRL);
    page.until("document.getElementById('lb').selectedOptions.length", "2");
    assert_eq!(page.chosen("lb"), "AB");
    page.key(" ", CTRL);
    page.until("document.getElementById('lb').selectedOptions.length", "1");
}

#[test]
fn the_keys_of_a_list_box_with_no_active_row_start_from_its_ends() {
    let page = launch();
    // Electron 39.8.10 (`p32f/lb2`, `nofocus_*`): Down picks the first row, Up the last, Page
    // Down the third, Page Up the first; with Shift from the one picked.
    let value = "document.getElementById('lb').value";
    let focus = "document.getElementById('lb').focus(); 0";
    page.eval(focus);
    page.key("ArrowDown", Modifiers::default());
    page.says(value, "A");
    page.key("ArrowDown", Modifiers::default());
    page.says(value, "B");
    page.key("Home", SHIFT);
    page.until("document.getElementById('lb').selectedOptions.length", "2");
    assert_eq!(page.chosen("lb"), "AB");
    page.key("End", SHIFT);
    page.picked("lb", "BCDEFGH");
    let again = launch();
    again.eval(focus);
    again.key("ArrowUp", Modifiers::default());
    again.says(value, "H");
    let paged = launch();
    paged.eval(focus);
    paged.key("PageDown", Modifiers::default());
    paged.says(value, "C");
}

#[test]
fn a_key_after_the_options_changed_goes_to_a_row_that_is_there() {
    let page = launch();
    // The box has been to row 8; a script then trims it to three options. The marks the box
    // kept point past the end: Up and Page Up must not trip over them.
    page.eval("document.getElementById('lb').focus(); 0");
    page.key("End", Modifiers::default());
    page.says("document.getElementById('lb').value", "H");
    page.eval("(l => { while (l.options.length > 3) { l.remove(3); } })(document.getElementById('lb')); 0");
    page.key("ArrowUp", Modifiers::default());
    page.says("document.getElementById('lb').value", "C");
    page.key("PageUp", Modifiers::default());
    page.says("document.getElementById('lb').value", "A");
    // The renderer is still there to answer.
    assert_eq!(page.eval("1"), "1");
}

#[test]
fn the_rows_of_a_list_box_are_where_its_border_padding_and_line_height_put_them() {
    let page = launch();
    // 2px border, 6px padding and a 20px line (22px a row): row 2's middle is 2 + 6 + 55 down.
    // A box that guessed 1px and its height over its rows would be a different row.
    let at = |row| page.row_in("lp", (8., 22.), row);
    page.click(at(2));
    page.says("heard.join()", "input#lp,change#lp,click#");
    assert_eq!(page.chosen("lp"), "C");
    page.click(at(7));
    page.until("document.getElementById('lp').value", "\"H\"");
    // A page is `size` less one, whatever the height (Electron 39.8.10, `p32g/pick`: the same box
    // pages A, D, G): from A, Page Down reaches D.
    page.key("Home", Modifiers::default());
    page.says("document.getElementById('lp').value", "A");
    page.key("PageDown", Modifiers::default());
    page.says("document.getElementById('lp').value", "D");
}

#[test]
fn a_list_boxs_shade_is_laid_out_from_its_content_box_inside_its_scroll_frame() {
    let page = launch();
    // 2px border and 6px padding: the item the shell shades rows from starts 8px in, and is
    // as big as the room that is left (200 - 16), not the border box.
    let [x, y, width, _] = page.rect("lp");
    let window = page.app.window("forms").expect("the window").id;
    let node = page.node_of("lp");
    let (list, _) = page.app.shell.display_list(window).expect("a list");
    let bounds = list.items.iter().find_map(|item| match item {
        verve_layout::PaintItem::Control(ctrl) if ctrl.node == node => Some(ctrl.bounds),
        _ => None,
    });
    let bounds = bounds.expect("the list box has an item");
    let want = [x + 8., y + 8., width - 16., 184.];
    let got = [bounds.x, bounds.y, bounds.width, bounds.height];
    assert!(
        got.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.05),
        "{got:?} {want:?}"
    );
    // The keys scroll it: End shows the last rows, and the document says where it is now.
    page.eval("document.getElementById('lb').focus(); 0");
    page.key("End", Modifiers::default());
    page.until("document.getElementById('lb').scrollTop > 0", "true");
}

#[test]
fn a_list_box_that_takes_one_option_picks_one_whatever_is_held() {
    let page = launch();
    page.click(page.row("ls", 3., 1));
    page.click_with(page.row("ls", 3., 2), CTRL);
    page.until("document.getElementById('ls').value", "\"C\"");
    page.click_with(page.row("ls", 3., 0), SHIFT);
    page.until("document.getElementById('ls').value", "\"A\"");
    assert_eq!(
        page.eval("document.getElementById('ls').selectedOptions.length"),
        "1"
    );
}

#[test]
fn a_textarea_that_does_not_wrap_scrolls_along_its_line_to_keep_the_caret_in_sight() {
    let page = launch();
    page.eval("document.getElementById('tn').focus(); 0");
    page.send(ToRendererInput::Text(
        "abcdefghijklmnopqrstuvwxyz0123456789".into(),
    ));
    page.until("document.getElementById('tn').scrollLeft > 0", "true");
    // The line is still one line: nothing wrapped, and the vertical scroll did not move.
    assert_eq!(page.eval("document.getElementById('tn').scrollTop"), "0");
    page.send(ToRendererInput::Key {
        down: true,
        key: Key {
            key: "Home".into(),
            code: String::new(),
            modifiers: Modifiers::default(),
            repeat: false,
        },
    });
    page.until("document.getElementById('tn').scrollLeft", "0");
}
