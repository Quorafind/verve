//! Children that come and go among siblings that selectors read from the end (`:last-child`,
//! `:nth-last-child()`, `:last-of-type`, `:only-child`), in lists the selectors are about and in
//! lists they are not: the restyle reaches only the siblings such a selector could be about, and
//! the styles after each step must still be the ones a cascade from nothing gives.

mod common;

use common::{Page, on_page};
use verve_dom::Options;

const SHEET: &str = "
.item:last-child { color: rgb(1, 2, 3) }
.item:nth-last-child(2n) { margin-top: 3px }
.mark:last-of-type { margin-left: 4px }
.solo:only-child { margin-top: 9px }
.row + .row { margin-top: 1px }
.row:first-child { margin-left: 2px }
.line:not(:last-child) { color: rgb(9, 9, 9) }
*:last-child > .leaf { margin-top: 7px }
.item .leaf { color: rgb(5, 5, 5) }
";

const BODY: &str = "<div id=lists>
  <div id=items><i class=item></i><i class=item></i><i class=item></i></div>
  <div id=marks><b class=mark></b><u class=mark></u><b class=mark></b></div>
  <div id=solo><i class=solo></i></div>
  <div id=rows><i class=row></i><i class=row></i><i class=row></i></div>
  <div id=other><div class=line id=l1></div><div class=line id=l2></div><div class=line id=l3></div></div>
  <div id=deep><div><span class=leaf></span></div><div><span class=leaf></span></div></div>
</div>";

fn page() -> Page {
    let mut page = Page::new(Options::default());
    let sheet = serde_json::to_string(SHEET).expect("a string");
    let body = serde_json::to_string(BODY).expect("a string");
    page.eval(&format!(
        "document.head.innerHTML = '<style>' + {sheet} + '</style>'; document.body.innerHTML = {body};
         globalThis.add = (id, tag, cls, at) => {{
           const parent = document.getElementById(id);
           const el = document.createElement(tag); el.className = cls;
           parent.insertBefore(el, at === undefined ? null : parent.children[at]);
         }};
         globalThis.drop = (id, at) => document.getElementById(id).children[at].remove();"
    ));
    check(&mut page, "the first cascade");
    page
}

fn check(page: &mut Page, what: &str) {
    page.document.update();
    let wrong = page.document.restyle_disagreements();
    assert!(
        wrong.is_empty(),
        "{what}: {} nodes have a cached style that a cascade from nothing does not give",
        wrong.len()
    );
}

#[test]
fn children_among_siblings_read_from_the_end() {
    on_page(|| {
        let mut page = page();
        let steps = [
            // Lists the selectors are not about.
            "for (let i = 0; i < 20; i++) add('other', 'div', 'line')",
            "add('other', 'div', 'line', 0)",
            "drop('other', 5)",
            "drop('other', 0)",
            "drop('other', document.getElementById('other').children.length - 1)",
            // The ones they are about, at the end, in the middle and at the start.
            "add('items', 'i', 'item')",
            "add('items', 'i', 'item', 1)",
            "add('items', 'i', 'item', 0)",
            "drop('items', 3)",
            "drop('items', document.getElementById('items').children.length - 1)",
            "add('marks', 'b', 'mark')",
            "add('marks', 'u', 'mark', 0)",
            "drop('marks', 1)",
            "add('solo', 'i', 'solo')",
            "drop('solo', 1)",
            "drop('solo', 0)",
            "add('solo', 'i', 'solo')",
            "add('rows', 'i', 'row')",
            "add('rows', 'i', 'row', 0)",
            "drop('rows', 0)",
            "add('deep', 'div', 'leafwrap')",
            "drop('deep', 2)",
            // Appending to a list nothing is about while the sheet's selectors read from the end.
            "for (let i = 0; i < 50; i++) add('rows', 'i', 'other')",
        ];
        for (n, step) in steps.iter().enumerate() {
            page.eval(&format!("(() => {{ {step} }})()"));
            check(&mut page, &format!("step {n}: {step}"));
        }
    });
}
