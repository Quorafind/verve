//! The pop-ups of colour, date and time inputs: when a click opens one, and what choosing in it
//! does. The clicks' own events are Electron 39.8.10's (hidden window, probe `p32g/pick`); what
//! Chromium fires on a choice was not observable there, so the log of a choice is Verve's rule.

mod common;

use common::Page;
use verve_dom::{NodeId, Options};

fn page() -> Page {
    let mut page = Page::new(Options::default());
    page.eval(
        "globalThis.log = [];
         document.body.innerHTML = '<input id=c type=color value=\"#112233\"><input id=d type=date>' +
             '<input id=t type=time readonly><input id=n type=datetime-local><input id=x type=text>' +
             '<input id=g type=date disabled>';
         for (const id of 'cdtnxg') for (const kind of ['input', 'change', 'click']) {
             document.getElementById(id).addEventListener(kind, (e) =>
                 log.push(id + ':' + kind + ':' + e.bubbles + ':' + e.composed + ':' + e.target.value));
         }",
    );
    page
}

fn node(page: &mut Page, id: &str) -> NodeId {
    let found = verve_dom::host::with_dom(page.runtime.context(), |dom| {
        dom.query(dom.body, &format!("#{id}"))
    });
    found.expect("the input is there")
}

fn log(page: &mut Page) -> String {
    page.eval("log.splice(0).join(' | ')")
        .trim_matches('\'')
        .to_owned()
}

#[test]
fn a_click_on_a_colour_date_or_time_input_asks_for_its_popup_and_a_script_needs_an_activation() {
    let mut page = page();
    page.eval("document.getElementById('c').click()");
    assert_eq!(page.document.take_open_select(), None, "no activation");
    for id in ["c", "d", "n"] {
        let node = node(&mut page, id);
        page.document.press(&mut page.runtime, node);
        assert_eq!(page.document.take_open_select(), Some(node), "{id}");
        assert_eq!(page.document.take_open_select(), None, "taken once");
    }
    for id in ["t", "x", "g"] {
        let node = node(&mut page, id);
        page.document.press(&mut page.runtime, node);
        assert_eq!(page.document.take_open_select(), None, "{id} has no popup");
    }
    // A click the page prevented opens nothing.
    page.eval("document.getElementById('d').addEventListener('click', (e) => e.preventDefault())");
    let d = node(&mut page, "d");
    page.document.press(&mut page.runtime, d);
    assert_eq!(page.document.take_open_select(), None);
}

#[test]
fn a_scripts_click_in_an_activation_opens_the_popup_of_an_input_without_the_focus() {
    let mut page = page();
    page.eval("document.body.insertAdjacentHTML('beforeend', '<button id=b>swatch</button>')");
    page.eval("document.getElementById('b').focus()");
    let c = node(&mut page, "c");
    // The button's handler clicks the colour input, inside the press that gave it activation.
    let document = &page.document;
    let runtime = &mut page.runtime;
    document.with_activation(|| runtime.eval("document.getElementById('c').click()").is_ok());
    assert_eq!(page.document.take_open_select(), Some(c));
    // The shell opens the pop-up for the focused input and answers for it, so the input has it.
    assert_eq!(page.eval("document.activeElement.id"), "c");
    page.document.pick_value(&mut page.runtime, c, "#ff0000");
    assert_eq!(page.eval("document.getElementById('c').value"), "#ff0000");
}

#[test]
fn a_scripts_click_on_an_input_with_no_box_opens_nothing_and_moves_no_focus() {
    let mut page = page();
    page.eval(
        "document.body.insertAdjacentHTML('beforeend', '<button id=b>swatch</button>' +
            '<input id=h type=color hidden><input id=v type=color style=\"visibility:hidden\">' +
            '<input id=z type=color style=\"display:none\">')",
    );
    for id in ["h", "v", "z"] {
        page.eval("document.getElementById('b').focus()");
        let document = &page.document;
        let runtime = &mut page.runtime;
        let script = format!("document.getElementById('{id}').click()");
        document.with_activation(|| runtime.eval(&script).is_ok());
        assert_eq!(page.document.take_open_select(), None, "{id}");
        assert_eq!(page.eval("document.activeElement.id"), "b", "{id}");
    }
}

fn focus(page: &mut Page, id: &str) {
    page.eval(&format!("document.getElementById('{id}').focus()"));
}

#[test]
fn a_value_picked_for_an_input_without_the_focus_is_stale_and_ignored() {
    let mut page = page();
    let d = node(&mut page, "d");
    log(&mut page);
    // The pop-up was opened for the date input, and the document went on (a reload gives another
    // input the same number): what is answered for an input that does not have the focus is ignored.
    focus(&mut page, "c");
    page.document.pick_value(&mut page.runtime, d, "2020-02-29");
    assert_eq!(log(&mut page), "");
    assert_eq!(page.eval("document.getElementById('d').value"), "");
    focus(&mut page, "d");
    page.document.pick_value(&mut page.runtime, d, "2020-02-29");
    assert_eq!(
        page.eval("document.getElementById('d').value"),
        "2020-02-29"
    );
}

#[test]
fn choosing_a_value_sets_it_and_fires_input_then_change_once() {
    let mut page = page();
    let (c, d, n) = (
        node(&mut page, "c"),
        node(&mut page, "d"),
        node(&mut page, "n"),
    );
    log(&mut page);
    // The shell answers for the input it opened the pop-up for, which has the focus.
    focus(&mut page, "c");
    page.document.pick_value(&mut page.runtime, c, "#FF8000");
    assert_eq!(
        log(&mut page),
        "c:input:true:true:#ff8000 | c:change:true:false:#ff8000"
    );
    page.document.pick_value(&mut page.runtime, c, "#ff8000");
    assert_eq!(log(&mut page), "", "the same value fires nothing");
    focus(&mut page, "d");
    page.document.pick_value(&mut page.runtime, d, "2020-02-30");
    assert_eq!(log(&mut page), "", "a day that does not exist is refused");
    page.document.pick_value(&mut page.runtime, d, "2020-02-29");
    assert_eq!(
        log(&mut page),
        "d:input:true:true:2020-02-29 | d:change:true:false:2020-02-29"
    );
    focus(&mut page, "n");
    page.document
        .pick_value(&mut page.runtime, n, "2020-03-04T13:05");
    assert_eq!(
        page.eval("document.getElementById('n').value"),
        "2020-03-04T13:05"
    );
    // A read-only, disabled or other input takes nothing.
    for id in ["t", "g", "x"] {
        let other = node(&mut page, id);
        focus(&mut page, id);
        page.document.pick_value(&mut page.runtime, other, "12:00");
    }
    assert_eq!(page.eval("document.getElementById('t').value"), "");
    assert_eq!(page.eval("document.getElementById('x').value"), "");
    // The default value is untouched: the choice is the input's value, not its attribute.
    assert_eq!(
        page.eval("document.getElementById('c').defaultValue"),
        "#112233"
    );
}
