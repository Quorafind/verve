//! What `getComputedStyle` answers from the cascade's cache: the style of a node in the
//! document, brought up to date; nothing for a node that is not in it (Chromium 39.8.10 answers
//! `""` for every property and `0` for `length`, however the element came to be outside); and
//! the ancestors of the focused element when a rule says `:focus-within`.

use crate::common::{Page, on_page, style, styled};
use verve_dom::{FrameClock, Options};

#[test]
fn same_metadata_writes_do_not_restyle_descendants_of_has_anchors() {
    on_page(|| {
        use verve_dom::css::profile;

        let mut page = styled(
            ".row { color: black } main:has(a[aria-current=page][data-active=yes]) .row { color: red }",
            &format!(
                "<main><a aria-current=page data-active=yes>Current</a>{}</main>",
                "<div class=row>Content</div>".repeat(64)
            ),
        );
        assert_eq!(
            page.eval("getComputedStyle(document.querySelector('.row')).color"),
            "rgb(255, 0, 0)"
        );
        let initial = page.document.update();
        let link = page.find("a");

        profile::take();
        profile::enable(true);
        page.eval(
            r"
            (() => {
              const link = document.querySelector('a');
              for (let repeat = 0; repeat < 20; repeat++) {
                link.setAttribute('ARIA-CURRENT', 'page');
                link.setAttribute('data-active', 'yes');
              }
            })()
            ",
        );
        let unchanged = page.document.update();
        profile::enable(false);
        assert_eq!(profile::take().1, 0);
        assert!(unchanged.changes.is_empty());
        assert_eq!(unchanged.snapshot.revision, initial.snapshot.revision);

        page.eval("document.querySelector('a').setAttribute('aria-current', 'step')");
        let changed = page.document.update();
        assert!(changed.changes.nodes.contains(&link));
        assert_eq!(
            page.eval("getComputedStyle(document.querySelector('.row')).color"),
            "rgb(0, 0, 0)"
        );
        page.eval("document.querySelector('a').setAttribute('aria-current', 'page')");
        assert_eq!(
            page.eval("getComputedStyle(document.querySelector('.row')).color"),
            "rgb(255, 0, 0)"
        );
        page.eval("document.querySelector('a').setAttribute('data-active', 'no')");
        assert_eq!(
            page.eval("getComputedStyle(document.querySelector('.row')).color"),
            "rgb(0, 0, 0)"
        );
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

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

#[test]
fn identical_declarations_still_use_each_nodes_attributes_and_sibling_position() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            (() => {
                document.head.innerHTML = '<style>i { width: attr(data-w px, 1px) }</style>';
                document.body.innerHTML = '<i data-w="7"></i><i data-w="23"></i>' +
                    '<b style="order:sibling-index()"></b><b style="order:sibling-index()"></b>';
                const [a, b, c, d] = document.body.children;
                const read = () => [getComputedStyle(a).width, getComputedStyle(b).width,
                    getComputedStyle(c).order, getComputedStyle(d).order].join(',');
                const before = read();
                a.setAttribute('data-w', '19');
                document.body.insertBefore(d, c);
                return before + '|' + read();
            })()
            "#,
        );
        assert_eq!(out, "7px,23px,3,4|19px,23px,4,3");
    });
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

// 在 resize 监听器里立即读样式，避免 update() 先刷新缓存而掩盖事件中的旧值。
fn viewport_restyle_page(css: &str, body: &str, read: &str, initial: &str) -> Page {
    let mut page = styled(css, body);
    page.document.set_viewport(&mut page.runtime, 800., 600.);
    page.eval(&format!(
        "window.readViewport = () => {{
            const css = (id, pseudo = '') => getComputedStyle(document.getElementById(id), pseudo);
            return [{read}].join(',');
         }};
         window.addEventListener('resize', () => window.atResize = window.readViewport());"
    ));
    assert_eq!(page.eval("window.readViewport()"), initial);
    page.document.update();
    assert!(page.document.restyle_disagreements().is_empty());
    page
}

fn viewport_restyle_resize(page: &mut Page, width: f32, height: f32, expected: &str) {
    page.eval("window.atResize = null");
    page.document.set_viewport(&mut page.runtime, width, height);
    assert_eq!(page.eval("window.atResize"), expected);
    let disagreements = page.document.restyle_disagreements();
    assert!(disagreements.is_empty(), "stale nodes: {disagreements:?}");
}

#[test]
fn viewport_restyle_nested_container_reaches_descendants_without_restyling_the_page() {
    on_page(|| {
        let mut page = viewport_restyle_page(
            ".outer {container-type:inline-size;width:80vw} .leaf {height:10px} @container (min-width:700px) { .leaf {height:20px} }",
            "<main class=outer><section><div><b id=a class=leaf></b></div></section></main><aside>fixed</aside>",
            "css('a').height",
            "10px",
        );
        viewport_restyle_resize(&mut page, 1000., 660., "20px");
        assert!(!page.document.update().changes.restyled_all);
        viewport_restyle_resize(&mut page, 750., 680., "10px");
        assert!(!page.document.update().changes.restyled_all);
    });
}

#[test]
fn viewport_restyle_sparse_units_within_breakpoint_avoid_full_cascade() {
    on_page(|| {
        let mut page = viewport_restyle_page(
            "@media (min-width: 500px) { #box { width: 50vw; height: 25vh } }",
            &format!("<div id=box></div>{}", "<p>fixed</p>".repeat(64)),
            "css('box').width, css('box').height",
            "400px,150px",
        );
        viewport_restyle_resize(&mut page, 1000., 800., "500px,200px");
        assert!(!page.document.update().changes.restyled_all);
    });
}

#[test]
fn viewport_restyle_shared_siblings_and_distinct_parents() {
    on_page(|| {
        let mut page = viewport_restyle_page(
            ".box { width: 25vw }",
            "<div><i class=box id=a></i><i class=box id=b></i></div>\
             <div><i class=box id=c></i></div>",
            "css('a').width, css('b').width, css('c').width",
            "200px,200px,200px",
        );
        viewport_restyle_resize(&mut page, 1200., 600., "300px,300px,300px");
        page.document.update();
        viewport_restyle_resize(&mut page, 400., 600., "100px,100px,100px");
    });
}

#[test]
fn viewport_restyle_pseudo_elements_and_inherited_custom_properties() {
    on_page(|| {
        let mut page = viewport_restyle_page(
            "#host::before { content: 'x'; display: block; width: 50vw }
             section { --size: 5vh; font-size: var(--size) }
             #child { width: var(--size) }",
            "<div id=host></div><section><span id=child></span></section>",
            "css('host', '::before').width, css('child').fontSize, css('child').width",
            "400px,30px,30px",
        );
        viewport_restyle_resize(&mut page, 1000., 800., "500px,40px,40px");
        viewport_restyle_resize(&mut page, 1000., 400., "500px,20px,20px");
    });
}

#[test]
fn viewport_restyle_equal_values_switch_units_across_pending_dom_changes() {
    on_page(|| {
        let mut page = viewport_restyle_page(
            ".fluid { width: 50vw } .fixed { width: 400px }",
            "<div id=a class=fluid></div><div id=b class=fixed></div>",
            "css('a').width, css('b').width",
            "400px,400px",
        );
        // 像素值不变，视口依赖却从 a 移到了 b。
        page.eval(
            "document.getElementById('a').className = 'fixed';
             document.getElementById('b').className = 'fluid';",
        );
        assert_eq!(page.eval("window.readViewport()"), "400px,400px");
        page.document.update();
        viewport_restyle_resize(&mut page, 1000., 600., "400px,500px");
        // DOM 写入与下一次 resize 之间不读取样式。
        page.eval(
            "document.getElementById('a').style.width = '50vw';
             document.getElementById('b').style.width = '500px';",
        );
        viewport_restyle_resize(&mut page, 1200., 600., "600px,500px");
    });
}

#[test]
fn viewport_restyle_root_font_resolves_rem_and_inherited_sizes() {
    on_page(|| {
        let mut page = viewport_restyle_page(
            "html { font-size: 2vw } #scaled { font-size: 1.5rem }",
            "<div id=plain></div><div id=scaled><span id=child></span></div>",
            "css('plain').fontSize, css('scaled').fontSize, css('child').fontSize",
            "16px,24px,24px",
        );
        viewport_restyle_resize(&mut page, 1000., 600., "20px,30px,30px");
        page.eval("document.documentElement.style.fontSize = '18px'");
        viewport_restyle_resize(&mut page, 1200., 600., "18px,27px,27px");
    });
}

#[test]
fn viewport_restyle_named_container_toggles_deep_pseudo_elements_in_both_directions() {
    on_page(|| {
        // 只有伪元素的规则随断点变化，两个中间节点和宿主本身的样式保持不变。
        let mut page = viewport_restyle_page(
            ".outer { container-name: card; container-type: inline-size; width: 50vw }
             .leaf::before { content: 'x'; display: block; height: 10px }
             @container card (min-width: 450px) { .leaf::before { height: 20px } }",
            "<main class=outer><section><div><span id=a class=leaf></span>\
             <span id=b class=leaf></span></div></section></main>",
            "css('a', '::before').height, css('b', '::before').height",
            "10px,10px",
        );
        viewport_restyle_resize(&mut page, 1000., 600., "20px,20px");
        page.document.update();
        viewport_restyle_resize(&mut page, 800., 600., "10px,10px");
    });
}

#[test]
fn viewport_restyle_deep_container_units_distinguish_initially_equal_containers() {
    on_page(|| {
        // 两棵子树初始尺寸相同，仅第一棵的容器宽度依赖视口。
        let mut page = viewport_restyle_page(
            "main, aside { container-type: inline-size; width: 400px }
             main { width: 50vw }
             .leaf { width: 25cqw }",
            "<main><section><div><span id=a class=leaf></span>\
             <span id=b class=leaf></span></div></section></main>\
             <aside><section><div><span id=c class=leaf></span></div></section></aside>",
            "css('a').width, css('b').width, css('c').width",
            "100px,100px,100px",
        );
        viewport_restyle_resize(&mut page, 1200., 600., "150px,150px,100px");
        viewport_restyle_resize(&mut page, 640., 600., "80px,80px,100px");
    });
}

#[test]
fn registered_property_resets_and_explicit_inheritance_survive_parent_edits() {
    on_page(|| {
        // 跨过自定义属性链的深度上限，保留足够多的普通变量来覆盖共享层。
        let mut page = styled(
            "@property --gap { syntax: '<length>'; inherits: false; initial-value: 8px }
             main { --gap: 24px; --a: 1; --b: 2; --c: 3; --d: 4; --e: 5; --f: 6; --g: 7; --h: 8 }
             main, div { padding-left: var(--gap) }
             #inherit { --gap: inherit }
             #unset { --gap: unset }
             #initial { --gap: initial }",
            &format!(
                "<main id=parent><div id=normal></div><div id=unset></div><div id=initial></div>
                 <div id=inherit>{}<div id=deep></div>{}</div></main>",
                "<section>".repeat(12),
                "</section>".repeat(12)
            ),
        );
        // 让父值先与注册初值重合，再分离，显式继承者仍须随父值更新。
        for value in ["24px", "8px", "36px", "8px"] {
            if value != "24px" {
                page.eval(&format!(
                    "document.getElementById('parent').style.setProperty('--gap', '{value}')"
                ));
            }
            for id in ["parent", "inherit", "normal", "unset", "initial", "deep"] {
                let expected = if matches!(id, "parent" | "inherit") {
                    value
                } else {
                    "8px"
                };
                for property in ["--gap", "padding-left"] {
                    assert_eq!(
                        style(&mut page, id, property),
                        expected,
                        "{id} {property} at {value}"
                    );
                }
            }
            assert_eq!(style(&mut page, "deep", "--h"), "8");
            let missed = page.document.restyle_disagreements();
            assert!(missed.is_empty(), "parent {value}: {missed:?}");
        }
    });
}
