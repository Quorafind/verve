//! What `getComputedStyle` answers from the cascade's cache: the style of a node in the
//! document, brought up to date; nothing for a node that is not in it (Chromium 39.8.10 answers
//! `""` for every property and `0` for `length`, however the element came to be outside); and
//! the ancestors of the focused element when a rule says `:focus-within`.

use crate::common::{Page, on_page, style, styled};
use verve_dom::{FrameClock, Options};

#[test]
fn a_cached_read_follows_a_class_change() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.a { color: rgb(255, 0, 0) } .b { color: rgb(0, 0, 255) }';
              document.head.append(style);
              const el = document.createElement('div');
              el.className = 'a';
              document.body.append(el);
              const out = [getComputedStyle(el).color];
              el.className = 'b';
              out.push(getComputedStyle(el).color);
              return out.join('|');
            })()
            ",
        );
        assert_eq!(out, "rgb(255, 0, 0)|rgb(0, 0, 255)");
    });
}

#[test]
fn an_element_that_left_the_document_has_no_computed_style() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.a { color: rgb(255, 0, 0) } .b { color: rgb(0, 0, 255) }';
              document.head.append(style);
              const el = document.createElement('div');
              el.className = 'a';
              document.body.append(el);
              const out = [getComputedStyle(el).color];
              el.remove();
              out.push(JSON.stringify(getComputedStyle(el).color));
              el.className = 'b';
              out.push(JSON.stringify(getComputedStyle(el).color));
              out.push(JSON.stringify(getComputedStyle(el).getPropertyValue('display')));
              out.push(getComputedStyle(el).length);
              document.body.append(el);
              out.push(getComputedStyle(el).color);
              return out.join('|');
            })()
            ",
        );
        assert_eq!(
            out, r#"rgb(255, 0, 0)|""|""|""|0|rgb(0, 0, 255)"#,
            "removed, then changed, then put back"
        );
    });
}

#[test]
fn an_element_that_was_never_in_the_document_has_no_computed_style_either() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.a { color: rgb(255, 0, 0) }';
              document.head.append(style);
              const lone = document.createElement('div');
              lone.className = 'a';
              lone.style.width = '5px';
              const child = document.createElement('span');
              lone.append(child);
              return [getComputedStyle(lone).color, getComputedStyle(lone).width,
                      getComputedStyle(child).color, getComputedStyle(child).display,
                      getComputedStyle(lone).length].map((v) => JSON.stringify(v)).join('|');
            })()
            ",
        );
        assert_eq!(out, r#"""|""|""|""|0"#);
    });
}

#[test]
fn a_focus_within_rule_restyles_the_ancestors_of_the_focused_element() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.card:focus-within { color: rgb(255, 0, 0) }';
              document.head.append(style);
              const host = document.createElement('div');
              host.innerHTML = '<div class=card><div><input></div></div>';
              document.body.append(host);
              const card = host.querySelector('.card');
              const input = host.querySelector('input');
              const out = [getComputedStyle(card).color];
              input.focus();
              out.push(getComputedStyle(card).color);
              input.blur();
              out.push(getComputedStyle(card).color);
              return out.join('|');
            })()
            ",
        );
        assert_eq!(out, "rgb(0, 0, 0)|rgb(255, 0, 0)|rgb(0, 0, 0)");
    });
}

#[test]
fn removing_a_focused_subtree_invalidates_the_former_focus_chain() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.card:focus-within { background-color: red }';
              document.head.append(style);
              const card = document.createElement('div');
              card.className = 'card';
              const wrapper = document.createElement('div');
              card.append(wrapper);
              document.body.append(card);
              const shadow = wrapper.attachShadow({mode: 'open'});
              const input = document.createElement('input');
              shadow.append(input);
              let blurred = false;
              input.addEventListener('blur', () => blurred = true);
              input.focus();
              const before = getComputedStyle(card).backgroundColor;
              wrapper.remove();
              return [before, getComputedStyle(card).backgroundColor, input.matches(':focus'),
                      card.matches(':focus-within'), document.activeElement === document.body,
                      blurred].join('|');
            })()
            ",
        );
        assert_eq!(
            out,
            "rgb(255, 0, 0)|rgba(0, 0, 0, 0)|false|false|true|false"
        );
    });
}

#[test]
fn the_innermost_top_layer_element_bounds_the_focus_within_rule() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = ':focus-within { background-color: red }';
              document.head.append(style);
              const outer = document.createElement('div');
              outer.innerHTML = '<dialog open><div popover style=display:block><input></div></dialog>';
              document.body.append(outer);
              const dialog = outer.firstElementChild;
              const popover = dialog.firstElementChild;
              const input = popover.firstElementChild;
              const results = [];
              const record = () => {
                for (const element of [outer, dialog, popover, input]) {
                  results.push(element.matches(':focus-within'),
                               getComputedStyle(element).backgroundColor === 'rgb(255, 0, 0)');
                }
              };
              input.focus();
              record();
              dialog.removeAttribute('open');
              dialog.showModal();
              record();
              popover.showPopover();
              record();
              popover.hidePopover();
              record();
              return results.map(Number).join('');
            })()
            ",
        );
        assert_eq!(out, "11111111001111110000111100111111");
    });
}

#[test]
fn reassigning_a_focused_slottable_restyles_both_slot_ancestors() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const host = document.createElement('div');
              const input = document.createElement('input');
              const shadow = host.attachShadow({mode: 'open'});
              shadow.innerHTML =
                '<style>.branch:focus-within { background-color: red }</style>' +
                '<div class=branch><slot name=left></slot></div>' +
                '<div class=branch><slot name=right></slot></div>';
              input.setAttribute('slot', 'left');
              host.append(input);
              document.body.append(host);
              const branches = [...shadow.querySelectorAll('.branch')];
              const active = () => branches.flatMap(branch => [
                branch.matches(':focus-within'),
                getComputedStyle(branch).backgroundColor === 'rgb(255, 0, 0)',
              ]);
              input.focus();
              const before = active();
              input.setAttribute('slot', 'right');
              return [...before, ...active()].map(Number).join('');
            })()
            ",
        );
        assert_eq!(out, "11000011");
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn focus_is_cleared_when_slot_changes_hide_a_connected_element() {
    on_page(|| {
        for change in ["rename", "remove", "fallback"] {
            let mut page = Page::new(Options {
                frames: FrameClock::Host,
                ..Options::default()
            });
            page.eval(
                r"
                const host = document.body.appendChild(document.createElement('div'));
                const shadow = host.attachShadow({mode: 'open'});
                shadow.innerHTML = '<slot><input></slot>';
                const slot = shadow.querySelector('slot');
                const seen = [];
                function probe(change) {
                  const field = change === 'fallback'
                    ? slot.firstChild : host.appendChild(document.createElement('input'));
                  field.addEventListener('blur', event => seen.push('blur:' + event.isTrusted));
                  field.focus();
                  seen.push(field.matches(':focus'), host.matches(':focus-within'));
                  if (change === 'fallback') host.appendChild(document.createElement('input'));
                  else if (change === 'rename') slot.name = 'other';
                  else slot.remove();
                  seen.push(field.isConnected, field.matches(':focus'));
                  requestAnimationFrame(() => {
                    seen.push(field.matches(':focus'), host.matches(':focus-within'),
                              document.activeElement === document.body);
                  });
                }
                ",
            );
            page.eval(&format!("probe('{change}')"));
            page.document.frame(&mut page.runtime, 16.);
            assert_eq!(
                page.eval("seen.join('|')"),
                "true|true|true|true|blur:true|false|false|true",
                "{change}"
            );
            assert!(page.document.restyle_disagreements().is_empty());
        }
    });
}

#[test]
fn a_focus_within_anchor_invalidates_descendants_and_dependent_siblings() {
    on_page(|| {
        let mut page = styled(
            ".branch:focus-within #flag, .branch:focus-within + #peer,
             #standby:nth-child(1 of :focus-within, #standby) { background-color: red }",
            "<div><section class=branch><input id=target><span id=flag></span></section>
             <aside id=peer></aside><aside id=standby></aside></div>",
        );
        let active = |page: &mut Page| {
            ["flag", "peer", "standby"]
                .map(|id| style(page, id, "background-color") == "rgb(255, 0, 0)")
        };
        assert_eq!(active(&mut page), [false, false, true]);
        page.eval("target.focus()");
        assert_eq!(active(&mut page), [true, true, false]);
        page.eval("target.blur()");
        assert_eq!(active(&mut page), [false, false, true]);
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn a_focus_area_hidden_by_its_ancestor_blurs_before_frame_callbacks() {
    on_page(|| {
        for frames in [FrameClock::Timer, FrameClock::Host] {
            let mut page = Page::new(Options {
                frames,
                ..Options::default()
            });
            page.eval(
                r"
                document.body.innerHTML = '<div id=wrapper><input id=field></div>';
                const seen = [];
                field.addEventListener('blur', event => seen.push('blur:' + event.isTrusted));
                field.focus();
                seen.push(field.matches(':focus'));
                wrapper.style.display = 'none';
                requestAnimationFrame(() => {
                  seen.push(field.matches(':focus'), wrapper.matches(':focus-within'),
                            document.activeElement === document.body);
                });
                ",
            );
            if frames == FrameClock::Host {
                page.document.frame(&mut page.runtime, 16.);
            } else {
                page.settle_for(32.);
            }
            assert_eq!(
                page.eval("seen.join('|')"),
                "true|blur:true|false|false|true"
            );
        }
    });
}

/// Moving the focus from one card to another changes the two cards; the ancestor both are under
/// keeps what it had (`:focus-within` is true throughout).
#[test]
fn a_focus_move_restyles_the_cards_it_leaves_and_reaches_and_not_the_common_ancestor() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.card:focus-within, .host:focus-within { background-color: rgb(255, 0, 0) }';
              document.head.append(style);
              const host = document.createElement('div');
              host.className = 'host';
              host.innerHTML = '<div class=card id=a><div><input id=i></div></div><div class=card id=b><div><input id=j></div></div>';
              document.body.append(host);
              // background-color does not inherit, so a card is red only for what is inside it.
              const color = (el) => getComputedStyle(el).backgroundColor === 'rgb(255, 0, 0)';
              const a = host.querySelector('#a'), b = host.querySelector('#b');
              const out = [color(a), color(b), color(host)];
              host.querySelector('#i').focus();
              out.push(color(a), color(b), color(host));
              host.querySelector('#j').focus();
              out.push(color(a), color(b), color(host));
              return out.join('|');
            })()
            ",
        );
        let (black, red) = ("false", "true");
        let expected = [[black, black, black], [red, black, red], [black, red, red]];
        let expected: Vec<&str> = expected.iter().flatten().copied().collect();
        assert_eq!(out, expected.join("|"));
    });
}

/// Chromium answers green after the box is checked: the restyle reaches the `:has()` subject,
/// which is an ancestor of what changed.
#[test]
fn a_has_rule_restyles_the_subject_when_something_inside_it_changes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const style = document.createElement('style');
              style.textContent = '.row:has(input:checked) { color: rgb(0, 255, 0) }';
              document.head.append(style);
              const host = document.createElement('div');
              host.innerHTML = '<div class=row><div><input type=checkbox></div></div>';
              document.body.append(host);
              const row = host.querySelector('.row');
              const out = [getComputedStyle(row).color];
              host.querySelector('input').checked = true;
              out.push(getComputedStyle(row).color);
              return out.join('|');
            })()
            ",
        );
        assert_eq!(out, "rgb(0, 0, 0)|rgb(0, 255, 0)");
    });
}

/// The colours of the elements `read` lists (`-` for one that is not there yet), before and after `change`, from a page whose
/// style sheet is `sheet` and whose body is `html`.
fn colours(sheet: &str, html: &str, change: &str, read: &str) -> String {
    let source = format!(
        r"
        (() => {{
          const style = document.createElement('style');
          style.textContent = {sheet:?};
          document.head.append(style);
          const host = document.createElement('div');
          host.innerHTML = {html:?};
          document.body.append(host);
          const read = () => [{read}].map((e) => (e ? getComputedStyle(e).color : '-')).join(',');
          const before = read();
          {change}
          return before + '|' + read();
        }})()
        "
    );
    on_page(move || Page::new(Options::default()).eval(&source))
}

const BLACK: &str = "rgb(0, 0, 0)";
const RED: &str = "rgb(255, 0, 0)";

#[test]
fn a_descendant_rule_follows_a_class_put_on_an_ancestor() {
    let out = colours(
        ".on .x { color: red }",
        "<div id=p><div><span class=x></span></div></div>",
        "host.querySelector('#p').className = 'on';",
        "host.querySelector('.x')",
    );
    assert_eq!(out, format!("{BLACK}|{RED}"));
}

#[test]
fn a_sibling_rule_reaches_the_next_sibling_and_a_structural_one_the_rest() {
    let out = colours(
        ".a + .b { color: red } .b:first-child { color: red }",
        "<div id=p><i class=a></i><i class=b></i></div>",
        "host.querySelector('.a').remove();",
        "host.querySelector('.b')",
    );
    // With `.a` gone `.b` is the first child, whose rule says red; the sibling rule no longer
    // matches it.
    assert_eq!(out, format!("{RED}|{RED}"));
    let out = colours(
        ".a + .b { color: red }",
        "<div id=p><i class=a></i><i class=b></i></div>",
        "host.querySelector('.a').className = 'z';",
        "host.querySelector('.b')",
    );
    assert_eq!(out, format!("{RED}|{BLACK}"));
}

#[test]
fn an_empty_rule_restyles_the_element_that_gets_its_first_child() {
    let out = colours(
        ".box:empty { color: red }",
        "<div class=box></div>",
        "host.querySelector('.box').append(document.createElement('i'));",
        "host.querySelector('.box')",
    );
    assert_eq!(out, format!("{RED}|{BLACK}"));
}

#[test]
fn a_value_inherited_reaches_what_is_below_the_changed_element() {
    let out = colours(
        ".p { color: red }",
        "<div id=p><div><span class=x></span></div></div>",
        "host.querySelector('#p').className = 'p';",
        "host.querySelector('.x')",
    );
    assert_eq!(out, format!("{BLACK}|{RED}"));
}

#[test]
fn a_child_put_in_is_styled_from_its_parent() {
    let out = colours(
        ".p { color: red }",
        "<div id=p class=p><i class=old></i></div>",
        "host.querySelector('#p').append(document.createElement('b'));",
        "host.querySelector('#p b'), host.querySelector('.old')",
    );
    assert_eq!(out, format!("-,{RED}|{RED},{RED}"));
}

const BLUE: &str = "rgb(0, 0, 255)";

/// The five cases a restyle that stops below an element whose own style came out the same gets
/// wrong, each on a sheet with no combinator: a restyle that works out only what a change
/// reaches has to reach what is below the changed element all the same.
#[test]
fn a_subtree_changed_out_of_the_page_is_styled_when_it_is_put_back() {
    let out = colours(
        ".a { color: red } .b { color: blue }",
        "<div id=list><div id=row><span class=a></span></div></div>",
        "const row = host.querySelector('#row'); row.remove(); read();
         row.firstChild.className = 'b'; read(); host.querySelector('#list').append(row);",
        "host.querySelector('span')",
    );
    assert_eq!(out, format!("{RED}|{BLUE}"));
}

#[test]
fn a_field_set_that_is_disabled_reaches_its_inputs() {
    let out = colours(
        "input:disabled { color: red }",
        "<fieldset id=fs><input></fieldset>",
        "host.querySelector('#fs').setAttribute('disabled', '');",
        "host.querySelector('input')",
    );
    assert_eq!(out, format!("{BLACK}|{RED}"));
}

#[test]
fn a_sibling_outside_has_can_change_a_nested_selector() {
    for (condition, expected) in [
        ("is", format!("{BLACK}|{RED}")),
        ("where", format!("{BLACK}|{RED}")),
        ("not", format!("{RED}|{BLACK}")),
    ] {
        let out = colours(
            &format!(".card:has(.item:{condition}(.flag + section .item)) ~ p {{ color: red }}"),
            "<i></i><section><div class=card><b class=item></b></div><p></p></section>",
            "host.querySelector('i').className = 'flag';",
            "host.querySelector('p')",
        );
        assert_eq!(out, expected, "{condition}");
    }
}

#[test]
fn an_editing_host_reaches_what_it_holds() {
    let out = colours(
        "p:read-write { color: red }",
        "<div id=ed><p></p></div>",
        "host.querySelector('#ed').setAttribute('contenteditable', 'true');",
        "host.querySelector('p')",
    );
    assert_eq!(out, format!("{BLACK}|{RED}"));
}

#[test]
fn the_chosen_option_is_styled_as_chosen() {
    let out = colours(
        "option:checked { color: red }",
        "<select id=s><option>a</option><option>b</option></select>",
        "host.querySelector('#s').selectedIndex = 1;",
        "host.querySelectorAll('option')[1]",
    );
    assert_eq!(out, format!("{BLACK}|{RED}"));
}

#[test]
fn what_a_slot_falls_back_to_is_styled_when_the_last_node_leaves_it() {
    let out = colours(
        "b { color: red }",
        "<i slot=a></i>",
        "const root = host.attachShadow({ mode: 'open' });
         root.innerHTML = '<style>b { color: red }</style><slot name=a><b>fallback</b></slot>'; read();
         host.querySelector('i').remove();",
        "host.shadowRoot && host.shadowRoot.querySelector('b')",
    );
    assert!(out.ends_with(&format!("|{RED}")), "{out}");
}

#[test]
fn the_root_font_size_reaches_what_is_in_rem() {
    on_page(|| {
        let mut page = styled(
            "body { font-size: 14px } p { font-size: 1rem } html.big { font-size: 20px }",
            "<p id=p></p>",
        );
        assert_eq!(style(&mut page, "p", "font-size"), "16px");
        page.eval("document.documentElement.classList.add('big')");
        assert_eq!(style(&mut page, "p", "font-size"), "20px");
    });
}

#[test]
fn an_empty_rule_follows_the_data_of_a_text_in_the_element() {
    let out = colours(
        ".badge:empty { color: red }",
        "<span class=badge></span>",
        "const b = host.querySelector('.badge'); const t = document.createTextNode('');
         b.append(t); read(); t.data = '3';",
        "host.querySelector('.badge')",
    );
    assert_eq!(out, format!("{RED}|{BLACK}"));
}

/// A rule that goes on from what `:has()` is on (`.card:has(.x) > .title`) reaches what is below
/// and beside the subject, and one that stops at the subject restyles only the subject.
#[test]
fn a_has_rule_that_goes_on_from_its_subject_restyles_what_it_reaches() {
    let out = colours(
        ".card:has(.x) > .title { color: red }",
        "<div class=card><div class=title></div><div class=body><i class=y></i></div></div>",
        "host.querySelector('.y').className = 'x';",
        "host.querySelector('.title')",
    );
    assert_eq!(out, format!("{BLACK}|{RED}"));
}

/// Sibling rules read the DOM's siblings: a slotted node and the one after it are not in the
/// same slot.
#[test]
fn a_sibling_rule_reaches_the_next_sibling_though_it_is_in_another_slot() {
    let out = colours(
        ".x + .y { color: red }",
        "<i slot=a class=x></i><i slot=b class=y></i>",
        "const root = host.attachShadow({ mode: 'open' });
         root.innerHTML = '<slot name=a></slot><slot name=b></slot>'; read();
         host.querySelector('.x').classList.remove('x');",
        "host.querySelector('.y')",
    );
    assert_eq!(out, format!("{RED}|{BLACK}"));
}

/// Gap 16: a closed `<details>` hides its non-`<summary>` children from layout's `flat_children`,
/// yet style cascade keeps their computed styles cached and up to date on class changes.
#[test]
fn closed_details_hidden_children_stay_cached_without_entering_flat_tree() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r"
            (() => {
              const s = document.createElement('style');
              s.textContent = 'details { color: rgb(1, 2, 3) } .hi { color: rgb(255, 0, 0) }';
              document.head.append(s);
              document.body.innerHTML =
                '<details id=d><summary id=s>Title</summary><p id=h>Hidden</p></details>';
              const h = document.getElementById('h');
              const before = getComputedStyle(h).color;
              h.className = 'hi';
              const after = getComputedStyle(h).color;
              return before + '|' + after;
            })()
            ",
        );
        assert_eq!(out, "rgb(1, 2, 3)|rgb(255, 0, 0)");

        let details = page.find("#d");
        let summary = page.find("#s");
        let hidden = page.find("#h");
        let snapshot = page.document.snapshot();
        assert_eq!(
            snapshot.dom.flat_children(details),
            vec![summary],
            "closed details must still expose only summary to layout"
        );
        assert_eq!(
            snapshot.styles.get(hidden, "color"),
            Some("rgb(255, 0, 0)"),
            "hidden child style must be present in the cascade cache"
        );
    });
}
