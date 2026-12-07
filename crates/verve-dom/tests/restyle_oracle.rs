//! The incremental restyle against the whole one. The styles the document keeps from one change
//! to the next must be, after any change, the styles a cascade from nothing gives: every node of
//! the page, and the boxes of its pseudo-elements. The edits are the ones a restyle that works out
//! less than everything can get wrong: a selector that reads an ancestor, a sibling, the children,
//! `:has()`, `:empty`, `:active`, a subtree that changes while it is out of the page, the root's
//! font size, a field set's `disabled`, an editing host, a chosen option, slots, the sheets and the
//! viewport. Each runs under two sheets, one with combinators and the rest of what reaches other
//! elements, and one with none, which is the page the narrowest restyle is for.
//!
//! The edits come twice: as a list that names each, and as seeded random walks, so a failure of
//! the second names the seed and the step that reproduce it.

mod common;

use common::{Page, on_page};
use verve_dom::{NodeId, Pointer};

/// Rules that reach other elements: ancestors, siblings, `:has()` with and without a rule that
/// goes on from it, `:empty`, `:active`, structural pseudo-classes, attribute selectors, a
/// complex `:not()`, generated content that reads an attribute, `rem` and `em`, a media query.
const WITH_COMBINATORS: &str = "
.hide { display: none }
.a .y { color: rgb(255, 0, 0) }
.a > .y + .y { margin-left: 3px }
.x ~ li { color: rgb(0, 0, 255) }
.x + .y { margin-top: 5px }
.card:has(.x) { background-color: rgb(255, 255, 0) }
.card:has(.x) .hd { color: rgb(0, 128, 0) }
.card:has(+ .badge) { margin-top: 2px }
li:nth-child(2 of .x) { color: rgb(128, 0, 128) }
.badge:empty { display: none }
.badge:empty + p { color: rgb(0, 128, 128) }
[data-x] .y { color: rgb(255, 165, 0) }
:not(.a .b) > .p { color: rgb(128, 128, 128) }
button:active { background-color: rgb(255, 0, 0) }
button:active span { color: rgb(255, 192, 203) }
input:disabled { color: rgb(1, 2, 3) }
p:read-write { color: rgb(9, 9, 9) }
option:checked { color: rgb(4, 5, 6) }
span.y::before { content: attr(data-x) }
p { font-size: 1rem } em { font-size: 2em }
html.big { font-size: 20px }
.row:has(input:checked) { color: rgb(7, 7, 7) }
.row:has(> .cell > input:checked) .cell { margin-left: 4px }
@media (max-width: 500px) { .x { color: rgb(0, 255, 255) } }
";

/// Rules about the element itself and nothing else: no combinator, so what a change reaches is
/// the element and what inherits from it.
const WITHOUT_COMBINATORS: &str = "
.hide { display: none }
.x { color: rgb(255, 0, 0) } .y { margin-left: 2px } .z { color: rgb(0, 0, 255) }
p { font-size: 1rem } em { font-size: 2em } .big { font-size: 20px }
input:disabled { color: rgb(1, 2, 3) } [contenteditable] { background-color: rgb(238, 238, 238) }
p:read-write { color: rgb(9, 9, 9) } option:checked { color: rgb(4, 5, 6) }
.badge:empty { display: none } button:active { background-color: rgb(255, 0, 0) }
[data-x] { margin-top: 1px } span.y::before { content: attr(data-x) }
@media (max-width: 500px) { .x { color: rgb(0, 255, 255) } }
";

const BODY: &str = "<div id=app>
  <div id=a class=a><span class=y data-x=1>one</span><span class=y>two</span></div>
  <div id=card class=card><div class=hd>h</div><ul id=ul><li class=x>1</li><li>2</li><li class=y>3</li></ul></div>
  <span id=badge class=badge></span>
  <p id=after class=p>after<em id=em>em</em></p>
  <fieldset id=fs><input id=i1><input id=i2 disabled><select id=sel><option id=o1>a</option><option id=o2>b</option></select></fieldset>
  <button id=btn><span id=lbl>Save</span></button>
  <div id=ed><p id=edp>text</p></div>
  <div id=host><i id=lx slot=a class=x></i><i id=ly slot=b class=y></i></div>
  <ol id=num><li id=n1>a</li><li id=n2>b<ol id=inner><li>x</li></ol></li><li id=n3>c</li></ol>
  <div id=wrap><ol id=num2><li id=m1>a</li><li id=m2>b</li><li id=m3>c</li></ol></div>
  <details id=det><summary>s</summary><ol><li>d</li></ol></details>
  <div id=row2 class=row><div class=cell><input type=checkbox id=chk></div></div>
</div>";

const SETUP: &str = "
document.head.innerHTML = '<style>' + SHEET + '</style>';
document.body.innerHTML = BODY;
globalThis.E = () => [...document.querySelectorAll('#app *')];
globalThis.T = () => {
  const out = [];
  (function walk(n) { for (const c of n.childNodes) { if (c.nodeType === 3) out.push(c); else walk(c); } })(document.getElementById('app'));
  return out;
};
globalThis.stash = [];
const root = document.getElementById('host').attachShadow({ mode: 'open' });
root.innerHTML = '<style>:host(.on) .in { color: rgb(1, 1, 1) } .in { margin-left: 1px }</style><slot name=a></slot><slot name=b><b class=in id=fb>fallback</b></slot>';
";

fn page(sheet: &str) -> Page {
    let mut page = Page::new(verve_dom::Options::default());
    let sheet = serde_json::to_string(sheet).expect("a string");
    let body = serde_json::to_string(BODY).expect("a string");
    page.eval(&SETUP.replace("SHEET", &sheet).replace("BODY", &body));
    check(&mut page, "the first cascade");
    page
}

/// The page's cached styles are the ones a cascade from nothing gives, or says which are not.
fn check(page: &mut Page, what: &str) {
    page.document.update();
    let wrong = page.document.restyle_disagreements();
    if wrong.is_empty() {
        return;
    }
    let dom = page.document.dom();
    let names: Vec<String> = wrong
        .iter()
        .map(|id| {
            dom.get(*id).map_or_else(
                || format!("{id} (gone)"),
                |node| {
                    format!(
                        "{}#{}.{}",
                        node.tag().unwrap_or("#text"),
                        node.attr("id").unwrap_or(""),
                        node.classes()
                            .iter()
                            .map(AsRef::as_ref)
                            .collect::<Vec<&str>>()
                            .join(".")
                    )
                },
            )
        })
        .collect();
    panic!(
        "{what}: the cached style of {} is not what a cascade from nothing gives",
        names.join(", ")
    );
}

/// Runs each script of `steps` and checks the styles after it.
fn run(sheet: &str, name: &str, steps: &[&str]) {
    let (sheet, name, steps) = (
        sheet.to_owned(),
        name.to_owned(),
        steps.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
    );
    on_page(move || {
        let mut page = page(&sheet);
        for (n, step) in steps.iter().enumerate() {
            page.eval(&format!("(() => {{ {step} }})()"));
            check(&mut page, &format!("{name}, step {n}: {step}"));
        }
    });
}

/// Each edit by itself, as a list of scripts that follow one another on one page.
const EDITS: &[(&str, &[&str])] = &[
    (
        "a class on an ancestor",
        &[
            "document.getElementById('a').classList.remove('a')",
            "document.getElementById('a').classList.add('a')",
            "document.getElementById('app').classList.add('x')",
        ],
    ),
    (
        "an attribute on an ancestor",
        &[
            "document.getElementById('app').setAttribute('data-x', '1')",
            "document.getElementById('app').removeAttribute('data-x')",
            "document.querySelector('#a .y').setAttribute('data-x', 'two')",
        ],
    ),
    (
        "has() and what it goes on to",
        &[
            "document.querySelectorAll('#ul li')[1].classList.add('x')",
            "document.querySelectorAll('#ul li')[1].classList.remove('x')",
            "document.querySelector('#ul .x').remove()",
            "const li = document.createElement('li'); li.className = 'x'; document.getElementById('ul').appendChild(li)",
            "document.getElementById('badge').classList.remove('badge')",
            "document.getElementById('badge').classList.add('badge')",
            "document.getElementById('chk').checked = true",
            "document.getElementById('chk').checked = false",
        ],
    ),
    (
        ":empty on a text that gains data",
        &[
            "const t = document.createTextNode(''); document.getElementById('badge').appendChild(t); globalThis.t = t",
            "globalThis.t.data = '3'",
            "globalThis.t.data = ''",
            "globalThis.t.data = 'x'",
            "document.getElementById('badge').removeChild(globalThis.t)",
        ],
    ),
    (
        "a subtree that changes while it is out of the page",
        &[
            "globalThis.row = document.getElementById('a'); globalThis.row.remove()",
            "const s = globalThis.row.querySelector('.y'); s.className = 'x'",
            "globalThis.row.setAttribute('data-x', '1')",
            "document.getElementById('app').appendChild(globalThis.row)",
            "globalThis.row.querySelector('.x').className = 'y'",
        ],
    ),
    (
        "a field set that is disabled",
        &[
            "document.getElementById('fs').setAttribute('disabled', '')",
            "document.getElementById('fs').removeAttribute('disabled')",
        ],
    ),
    (
        "an editing host",
        &[
            "document.getElementById('ed').setAttribute('contenteditable', 'true')",
            "document.getElementById('ed').removeAttribute('contenteditable')",
        ],
    ),
    (
        "the root's font size",
        &[
            "document.documentElement.classList.add('big')",
            "document.documentElement.classList.remove('big')",
        ],
    ),
    (
        "the chosen option",
        &[
            "document.getElementById('sel').selectedIndex = 1",
            "document.getElementById('sel').selectedIndex = 0",
        ],
    ),
    (
        "slots",
        &[
            "globalThis.ly = document.getElementById('ly'); globalThis.ly.remove()",
            "document.getElementById('host').appendChild(globalThis.ly)",
            "document.getElementById('lx').setAttribute('slot', 'b')",
            "document.getElementById('lx').setAttribute('slot', 'a')",
            "document.getElementById('host').classList.add('on')",
            "document.getElementById('lx').classList.remove('x')",
        ],
    ),
    (
        "the sheets",
        &[
            "const s = document.createElement('style'); s.id = 'extra'; s.textContent = '.y { color: rgb(9, 8, 7) } .x + .y { margin-top: 1px }'; document.head.appendChild(s)",
            "document.getElementById('extra').remove()",
        ],
    ),
    (
        "numbered lists",
        &[
            "document.getElementById('num').setAttribute('reversed', '')",
            "document.getElementById('num').setAttribute('start', '7')",
            "document.getElementById('n2').setAttribute('value', '20')",
            "document.getElementById('n2').style.display = 'none'",
            "document.getElementById('n2').style.display = ''",
            "document.getElementById('n1').style.color = 'rgb(1, 2, 3)'",
            "const li = document.createElement('li'); document.getElementById('num').insertBefore(li, document.getElementById('n1'))",
            "document.getElementById('num').removeAttribute('reversed')",
            "document.getElementById('n3').style.listStyleType = 'lower-roman'",
            "document.getElementById('n3').style.listStyleType = 'none'",
            "document.getElementById('n3').style.listStyleType = ''",
            "document.getElementById('num').style.display = 'none'",
            "document.getElementById('num').style.display = ''",
            "document.getElementById('n2').removeAttribute('value')",
            "document.getElementById('n1').remove()",
        ],
    ),
    (
        "a numbered list whose items come and go by class, wrapper and script",
        &[
            "document.getElementById('m2').classList.add('hide')",
            "document.getElementById('m2').classList.remove('hide')",
            "document.getElementById('m2').style.display = 'none'",
            "document.getElementById('m2').style.display = ''",
            "document.getElementById('wrap').classList.add('hide')",
            "document.getElementById('wrap').classList.remove('hide')",
            "document.getElementById('wrap').style.display = 'none'",
            "document.getElementById('wrap').style.display = ''",
            "document.getElementById('wrap').hidden = true",
            "document.getElementById('wrap').hidden = false",
            "document.getElementById('num2').setAttribute('start', '5')",
            "document.getElementById('m3').value = 9",
            "document.getElementById('m3').setAttribute('value', '4')",
            "document.getElementById('m3').removeAttribute('value')",
            "document.getElementById('num2').setAttribute('reversed', '')",
            "document.getElementById('num2').start = 2",
            "document.getElementById('m1').setAttribute('value', '8')",
        ],
    ),
    (
        "a details that opens and closes",
        &[
            "document.getElementById('det').setAttribute('open', '')",
            "document.getElementById('det').removeAttribute('open')",
            "document.getElementById('det').open = true",
            "document.getElementById('det').lastChild.remove()",
            "document.getElementById('det').open = false",
        ],
    ),
    (
        "inline style and text",
        &[
            "document.getElementById('em').style.color = 'rgb(1, 2, 3)'",
            "document.getElementById('em').style.color = ''",
            "document.getElementById('after').firstChild.data = 'changed'",
            "document.getElementById('after').insertBefore(document.createElement('b'), document.getElementById('em'))",
        ],
    ),
];

#[test]
fn every_edit_leaves_the_styles_a_cascade_from_nothing_gives_with_combinators() {
    for (name, steps) in EDITS {
        run(WITH_COMBINATORS, name, steps);
    }
}

#[test]
fn every_edit_leaves_the_styles_a_cascade_from_nothing_gives_without_combinators() {
    for (name, steps) in EDITS {
        run(WITHOUT_COMBINATORS, name, steps);
    }
}

fn pointer() -> Pointer {
    Pointer {
        x: 5.,
        y: 5.,
        count: 1,
        ..Pointer::default()
    }
}

/// A press on the span in a button reaches the button, which `:active` is true for too.
fn press_on_a_child(sheet: &str) {
    let sheet = sheet.to_owned();
    on_page(move || {
        let mut page = page(&sheet);
        let label = page.find("#lbl");
        page.document
            .hover(&mut page.runtime, Some(label), &pointer());
        check(&mut page, "the pointer over the label");
        page.document
            .pointer_down_on(&mut page.runtime, label, &pointer());
        check(&mut page, "the press on the label");
        page.document
            .pointer_up_on(&mut page.runtime, label, &pointer());
        check(&mut page, "the release on the label");
        page.document.hover(&mut page.runtime, None, &pointer());
        check(&mut page, "the pointer away");
    });
}

#[test]
fn a_press_on_a_child_restyles_the_button_with_combinators() {
    press_on_a_child(WITH_COMBINATORS);
}

#[test]
fn a_press_on_a_child_restyles_the_button_without_combinators() {
    press_on_a_child(WITHOUT_COMBINATORS);
}

#[test]
fn a_press_on_a_child_makes_the_button_active() {
    on_page(|| {
        let mut page = page(WITHOUT_COMBINATORS);
        let (button, label) = (page.find("#btn"), page.find("#lbl"));
        page.document
            .hover(&mut page.runtime, Some(label), &pointer());
        page.document.update();
        let red = |page: &Page| {
            page.document.computed().get(button, "background-color") == Some("rgb(255, 0, 0)")
        };
        assert!(!red(&page));
        page.document
            .pointer_down_on(&mut page.runtime, label, &pointer());
        page.document.update();
        assert!(
            red(&page),
            "the button is not active while its child is pressed"
        );
        page.document
            .pointer_up_on(&mut page.runtime, label, &pointer());
        page.document.update();
        assert!(!red(&page), "the button stays active after the release");
    });
}

/// A small seeded generator: xorshift64*.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One random edit as a script, or `None` for one the test makes with the pointer or the window.
fn random_edit(rng: &mut Seeded) -> Option<String> {
    let n = rng.below(1000);
    let v = rng.below(100);
    let class = ["x", "y", "a", "on", "badge", "z"][(v % 6) as usize];
    let pick = format!("const L = E(); const e = L[{n} % L.length]; if (!e) return;");
    let body = match rng.below(19) {
        0 => format!("e.classList.toggle('{class}');"),
        1 if v.is_multiple_of(2) => format!("e.setAttribute('data-x', '{v}');"),
        1 => "e.removeAttribute('data-x');".to_owned(),
        2 => format!(
            "if (e.parentNode) {{ const i = document.createElement('i'); i.className = '{class}'; e.parentNode.insertBefore(i, e); }}"
        ),
        3 => format!(
            "const i = document.createElement('div'); i.className = '{class}'; i.textContent = 't{v}'; e.appendChild(i);"
        ),
        4 => "if (e.id !== 'app') { stash.push(e); e.remove(); }".to_owned(),
        5 => "const s = stash.pop(); if (s && !s.contains(e)) e.appendChild(s);".to_owned(),
        6 => format!(
            "const t = T(); if (t.length) t[{n} % t.length].data = {};",
            if v.is_multiple_of(3) { "''".to_owned() } else { format!("'v{v}'") }
        ),
        7 => "e.appendChild(document.createTextNode(''));".to_owned(),
        8 => format!(
            "const s = stash[stash.length - 1]; if (s) {{ const q = s.querySelector('*') || s; q.classList.toggle('{class}'); }}"
        ),
        9 => "const f = document.getElementById('fs'); if (f) { if (f.hasAttribute('disabled')) f.removeAttribute('disabled'); else f.setAttribute('disabled', ''); }".to_owned(),
        10 => "if (e.hasAttribute('contenteditable')) e.removeAttribute('contenteditable'); else e.setAttribute('contenteditable', 'true');".to_owned(),
        11 => "document.documentElement.classList.toggle('big');".to_owned(),
        12 => "const s = document.getElementById('sel'); if (s) s.selectedIndex = s.selectedIndex ? 0 : 1;".to_owned(),
        13 => "const c = document.getElementById('chk'); if (c) c.checked = !c.checked;".to_owned(),
        14 => format!(
            "const x = document.getElementById('{}'); if (x) x.setAttribute('slot', '{}');",
            if v.is_multiple_of(2) { "lx" } else { "ly" },
            ["a", "b", "c"][(v % 3) as usize]
        ),
        15 => "const s = document.getElementById('extra'); if (s) s.remove(); else { const t = document.createElement('style'); t.id = 'extra'; t.textContent = '.y { color: rgb(9, 8, 7) } .x + .y { margin-top: 1px }'; document.head.appendChild(t); }".to_owned(),
        16 => format!("e.style.color = '{}';", if v.is_multiple_of(2) { "rgb(3, 2, 1)" } else { "" }),
        _ => return None,
    };
    Some(format!("{pick} {body}"))
}

fn walk(sheet: &'static str, name: &'static str) {
    on_page(move || {
        for seed in 1..=6_u64 {
            let mut page = page(sheet);
            let mut rng = Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut wide = true;
            for step in 0..40 {
                let at = format!("{name}, seed {seed}, step {step}");
                match random_edit(&mut rng) {
                    Some(script) => {
                        page.eval(&format!("(() => {{ {script} }})()"));
                        check(&mut page, &format!("{at}: {script}"));
                    }
                    None if rng.below(2) == 0 => {
                        wide = !wide;
                        let width = if wide { 800. } else { 400. };
                        page.document.set_viewport(&mut page.runtime, width, 600.);
                        check(&mut page, &format!("{at}: the viewport is {width} wide"));
                    }
                    None => {
                        let ids = ["#lbl", "#btn", "#i1", "#chk", "#after"];
                        let id: Option<NodeId> = {
                            let dom = page.document.dom();
                            dom.query(dom.document, ids[rng.below(5) as usize])
                        };
                        let Some(id) = id else { continue };
                        page.document.hover(&mut page.runtime, Some(id), &pointer());
                        check(&mut page, &format!("{at}: the pointer over {id}"));
                        page.document
                            .pointer_down_on(&mut page.runtime, id, &pointer());
                        check(&mut page, &format!("{at}: pressed on {id}"));
                        page.document
                            .pointer_up_on(&mut page.runtime, id, &pointer());
                        check(&mut page, &format!("{at}: released on {id}"));
                    }
                }
            }
        }
    });
}

#[test]
fn after_random_edits_the_styles_are_the_whole_cascade_with_combinators() {
    walk(WITH_COMBINATORS, "with combinators");
}

#[test]
fn after_random_edits_the_styles_are_the_whole_cascade_without_combinators() {
    walk(WITHOUT_COMBINATORS, "without combinators");
}

#[test]
fn filtered_has_empty_and_selection_match_whole_cascade() {
    const SHEET: &str = "
      body { --accent: rgb(10, 20, 30); --sel: rgb(1, 2, 3); }
      body.dark { --accent: rgb(200, 100, 50); --sel: rgb(4, 5, 6); }
      ::selection { background-color: var(--sel); color: var(--accent); }
      .cm-line { color: var(--accent); }
      .cm-line:not(.hdr):not(:has(> br:only-child)) { margin-left: 4px; }
      :is(.card, .panel):has(.x) { border-left-width: 2px; }
      :is(.flag, :has(> .pin)) { padding-left: 3px; }
      .deep:not(.outer:has(.hit) .deep) { margin-top: 6px; }
      :is(.slot-a, .slot-b):empty { display: none; }
      .cm-line::before { content: attr(data-mark); color: var(--accent); }
    ";
    const HTML: &str = "
      <div class='outer' id='outer'>
        <div class='card' id='card'><span id='in-card'></span></div>
        <div class='panel' id='panel'><span id='in-panel'></span></div>
        <div id='pin-host'><span></span></div>
        <div class='deep' id='deep'></div>
        <div class='cm-line' id='l1' data-mark='a'><br id='br1'></div>
        <div class='cm-line' id='l2'>hello</div>
        <div class='slot-a' id='sa'></div>
        <div class='slot-b' id='sb'>text</div>
      </div>
    ";
    let steps = [
        // Toggle theme custom properties on body so universal ::selection and ::before refresh.
        "document.body.classList.add('dark')",
        "document.body.classList.remove('dark')",
        // Single-compound :not(:has(> br:only-child)) transitions both ways.
        "document.getElementById('l1').appendChild(document.createElement('span'))",
        "document.getElementById('l1').lastChild.remove()",
        "document.getElementById('l1').classList.add('hdr')",
        "document.getElementById('l1').classList.remove('hdr')",
        // :is(.card, .panel):has(.x) and :is(.flag, :has(> .pin)).
        "document.getElementById('in-card').classList.add('x')",
        "document.getElementById('in-panel').classList.add('x')",
        "document.getElementById('in-card').classList.remove('x')",
        "document.getElementById('pin-host').firstChild.classList.add('pin')",
        "document.getElementById('pin-host').firstChild.classList.remove('pin')",
        // Multi-compound :not(.outer:has(.hit) .deep) falls back conservatively.
        "const h = document.createElement('i'); h.className = 'hit'; document.getElementById('outer').appendChild(h)",
        "document.querySelector('#outer .hit').remove()",
        // :is(.slot-a, .slot-b):empty via text data and child mutations.
        "const t = document.createTextNode(''); document.getElementById('sa').appendChild(t); globalThis._t = t",
        "globalThis._t.data = 'ok'",
        "globalThis._t.data = ''",
        "document.getElementById('sb').firstChild.data = ''",
        "document.getElementById('sb').firstChild.data = 'back'",
    ];
    on_page(move || {
        let mut page = Page::new(verve_dom::Options::default());
        let sheet = serde_json::to_string(SHEET).expect("a string");
        let html = serde_json::to_string(HTML).expect("a string");
        page.eval(&format!(
            "document.head.innerHTML = '<style>' + {sheet} + '</style>'; document.body.innerHTML = {html};"
        ));
        check(&mut page, "filtered features initial cascade");
        for (n, step) in steps.iter().enumerate() {
            page.eval(&format!("(() => {{ {step} }})()"));
            check(&mut page, &format!("filtered features step {n}: {step}"));
        }
    });
}

#[test]
fn inline_style_and_sibling_target_reach_match_whole_cascade() {
    const SHEET: &str = "
      body { --theme: rgb(10, 20, 30); color: var(--theme); }
      body.is-frameless > .app-container ~ * { margin-top: 8px; }
      .row > .a + .b { padding-left: 4px; }
      .row > .a + .b + .c { padding-right: 6px; }
      .box { border-width: 1px; }
      .box > .inherits-border { border-left-width: inherit; }
      .box > .uses-var { background-color: var(--local, rgb(1, 1, 1)); }
      .box > .uses-current { border-top-color: currentcolor; }
      .box > .uses-em { font-size: 2em; }
    ";
    const HTML: &str = "
      <div class='app-container' id='ac'>
        <div class='row' id='row'>
          <span class='a' id='s1'>1</span>
          <span class='b' id='s2'>2</span>
          <span class='c' id='s3'>3</span>
          <span class='d' id='s4'>4</span>
        </div>
        <div class='box' id='box'>
          <div class='inherits-border' id='ib'></div>
          <div class='uses-var' id='uv'></div>
          <div class='uses-current' id='uc'></div>
          <div class='uses-em' id='ue'></div>
        </div>
      </div>
      <div id='after-ac'></div>
    ";
    let steps = [
        // Non-inherited inline style (must prune children safely).
        "document.getElementById('box').style.width = '240px'",
        "document.getElementById('box').style.display = 'flex'",
        // Non-inherited property explicitly inherited by a child (`border-left-width: inherit`).
        "document.getElementById('box').style.borderLeftWidth = '5px'",
        "document.getElementById('box').style.borderLeftWidth = ''",
        // Inherited property (`color`) affecting `currentcolor` child.
        "document.getElementById('box').style.color = 'rgb(200, 10, 20)'",
        // Custom property (`--local`) affecting `var(--local)` child.
        "document.getElementById('box').style.setProperty('--local', 'rgb(5, 6, 7)')",
        "document.getElementById('box').style.removeProperty('--local')",
        // `font-size` affecting `em` child and `html` `font-size` affecting `rem`.
        "document.getElementById('box').style.fontSize = '20px'",
        "document.documentElement.style.fontSize = '24px'",
        // Inline `inherit` keyword set dynamically.
        "document.getElementById('ib').style.paddingTop = 'inherit'",
        "document.getElementById('box').style.paddingTop = '9px'",
        // Chained `+` siblings and `body.is-frameless > .app-container ~ *`.
        "document.getElementById('s1').classList.remove('a')",
        "document.getElementById('s1').classList.add('a')",
        "document.body.classList.add('is-frameless')",
        "document.getElementById('ac').classList.remove('app-container')",
        "document.getElementById('ac').classList.add('app-container')",
        // Batch append of many siblings under one parent (O(N) sibling resolution).
        "const row = document.getElementById('row'); for (let i = 0; i < 40; i++) { const d = document.createElement('span'); d.className = 'd'; row.appendChild(d); }",
    ];
    on_page(move || {
        let mut page = Page::new(verve_dom::Options::default());
        let sheet = serde_json::to_string(SHEET).expect("a string");
        let html = serde_json::to_string(HTML).expect("a string");
        page.eval(&format!(
            "document.head.innerHTML = '<style>' + {sheet} + '</style>'; document.body.innerHTML = {html};"
        ));
        check(&mut page, "inline & sibling target initial cascade");
        for (n, step) in steps.iter().enumerate() {
            page.eval(&format!("(() => {{ {step} }})()"));
            check(
                &mut page,
                &format!("inline & sibling target step {n}: {step}"),
            );
        }
    });
}

#[test]
fn style_attribute_selector_disables_inline_pruning_shortcut() {
    const SHEET: &str = "
      .item[style] + .peer { color: rgb(9, 8, 7); }
      .wrap:has(> .item[style]) { margin-left: 12px; }
    ";
    const HTML: &str = "<div class='wrap' id='w'><div class='item' id='i'></div><div class='peer' id='p'></div></div>";
    on_page(move || {
        let mut page = Page::new(verve_dom::Options::default());
        let sheet = serde_json::to_string(SHEET).expect("a string");
        let html = serde_json::to_string(HTML).expect("a string");
        page.eval(&format!(
            "document.head.innerHTML = '<style>' + {sheet} + '</style>'; document.body.innerHTML = {html};"
        ));
        check(&mut page, "style attr selector initial");
        page.eval("document.getElementById('i').style.width = '10px'");
        check(&mut page, "style attr selector set inline style");
        page.eval("document.getElementById('i').removeAttribute('style')");
        check(&mut page, "style attr selector remove style attr");
    });
}
