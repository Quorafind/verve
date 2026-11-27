//! What `getComputedStyle` answers from the cascade's cache: the style of a node in the
//! document, brought up to date; nothing for a node that is not in it (Chromium 39.8.10 answers
//! `""` for every property and `0` for `length`, however the element came to be outside); and
//! the ancestors of the focused element when a rule says `:focus-within`.

mod common;

use common::{Page, on_page};
use verve_dom::Options;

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

/// Chromium answers green after the box is checked; the restyle does not reach the `:has()`
/// subject's own style yet (P33's invalidation does), so the cache answers the old colour.
#[test]
#[ignore = "P33: :has() invalidation"]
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
