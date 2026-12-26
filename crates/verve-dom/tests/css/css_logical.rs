//! Logical properties on a horizontal writing mode (P39): `margin-inline-start`, `inset-block`,
//! `border-start-start-radius`, `inline-size`… are swapped for the physical properties the
//! element's own `direction` maps them to, in the place they stand in the cascade. The expected
//! values are Electron 39.8.10's, from `tests/electron/apps/logical` (its `logical.json`).

use crate::common;
use crate::common::{on_page, style, styled};

/// `(margin-left, margin-right)` of `id`, as `getComputedStyle` answers them.
fn margins(page: &mut common::Page, id: &str) -> (String, String) {
    (
        style(page, id, "margin-left"),
        style(page, id, "margin-right"),
    )
}

fn pair(left: &str, right: &str) -> (String, String) {
    (left.to_owned(), right.to_owned())
}

#[test]
fn computed_style_lists_logical_longhands_but_not_shorthands() {
    on_page(|| {
        let mut page = styled(
            "",
            "<div id=target dir=rtl style='margin-inline-start: 7px'></div>",
        );
        let result = page.eval(
            "(() => {
                const computed = getComputedStyle(document.getElementById('target'));
                const names = new Set(Array.from({ length: computed.length }, (_, index) => computed.item(index)));
                const keys = new Set(Reflect.ownKeys(Reflect.getPrototypeOf(computed)));
                const edges = ['block-start', 'block-end', 'inline-start', 'inline-end'];
                const longhands = ['inline-size', 'block-size', 'min-inline-size', 'min-block-size',
                    'max-inline-size', 'max-block-size'];
                for (const edge of edges) {
                    for (const family of ['margin', 'padding', 'inset']) longhands.push(`${family}-${edge}`);
                    for (const part of ['width', 'style', 'color']) longhands.push(`border-${edge}-${part}`);
                }
                const shorthands = ['margin-inline', 'padding-block', 'inset-inline', 'border-inline-start',
                    'border-block-width'];
                return [longhands.every(name => names.has(name)),
                    longhands.every(name => keys.has(name)),
                    shorthands.every(name => !names.has(name)),
                    computed.getPropertyValue('margin-inline-start'),
                    computed.getPropertyValue('margin-right')].join('|');
            })()",
        );
        assert_eq!(result, "true|true|true|7px|7px");
    });
}

#[test]
fn the_later_of_a_physical_and_a_logical_declaration_wins() {
    on_page(|| {
        // Chromium: s1 2px, s2 1px, s3 left 1px (important), s4 inline-start 2px (important),
        // s7 left 6px and right 5px, s8 left 4px and right 5px.
        let mut page = styled(
            "#s1 { margin-left: 1px; margin-inline-start: 2px }
             #s2 { margin-inline-start: 2px; margin-left: 1px }
             #s3 { margin-left: 1px !important; margin-inline-start: 2px }
             #s4 { margin-inline-start: 2px !important; margin-left: 1px }
             #s7 { margin-inline: 4px 5px; margin-left: 6px }
             #s8 { margin-left: 6px; margin-inline: 4px 5px }",
            "<div id=s1></div><div id=s2></div><div id=s3></div><div id=s4></div>
             <div id=s7></div><div id=s8></div>",
        );
        assert_eq!(margins(&mut page, "s1"), pair("2px", "0px"));
        assert_eq!(margins(&mut page, "s2"), pair("1px", "0px"));
        assert_eq!(margins(&mut page, "s3"), pair("1px", "0px"));
        assert_eq!(margins(&mut page, "s4"), pair("2px", "0px"));
        assert_eq!(margins(&mut page, "s7"), pair("6px", "5px"));
        assert_eq!(margins(&mut page, "s8"), pair("4px", "5px"));
    });
}

#[test]
fn the_direction_of_the_element_itself_maps_the_edges() {
    on_page(|| {
        // Chromium: s5 and s6 (direction: rtl, in either order) have right 3px, left 0.
        let mut page = styled(
            "#s5 { direction: rtl; margin-inline-start: 3px }
             #s6 { margin-inline-start: 3px; direction: rtl }
             #own { direction: rtl; margin-inline-start: 7px }",
            "<div id=s5></div><div id=s6></div><div dir=rtl><div id=own style='direction: ltr'></div></div>",
        );
        assert_eq!(margins(&mut page, "s5"), pair("0px", "3px"));
        assert_eq!(margins(&mut page, "s6"), pair("0px", "3px"));
        // An inline style over the sheet's `direction: rtl`: the element is ltr, so start is left.
        assert_eq!(margins(&mut page, "own"), pair("7px", "0px"));
    });
}

#[test]
fn direction_is_inherited_and_the_dir_attribute_sets_it() {
    on_page(|| {
        // Chromium: inside an rtl element, `margin-inline-start: 7px` is on the right; with its own
        // `direction: ltr` it is on the left.
        let mut page = styled(
            "",
            "<div dir=rtl><div id=inner style='margin-inline-start: 7px'></div>
             <div id=flip style='margin-inline-start: 7px; direction: ltr'></div>
             <span id=upper dir=RTL></span><span id=ltr dir=ltr></span></div>",
        );
        assert_eq!(margins(&mut page, "inner"), pair("0px", "7px"));
        assert_eq!(margins(&mut page, "flip"), pair("7px", "0px"));
        assert_eq!(style(&mut page, "inner", "direction"), "rtl");
        // `[dir=rtl i]`: the attribute value is case-insensitive.
        assert_eq!(style(&mut page, "upper", "direction"), "rtl");
        assert_eq!(style(&mut page, "ltr", "direction"), "ltr");
    });
}

#[test]
fn every_logical_name_reads_back_the_physical_value() {
    on_page(|| {
        let declarations = "margin-inline-start:11px;margin-inline-end:12px;margin-block-start:13px;margin-block-end:14px;\
            padding-inline-start:21px;padding-inline-end:22px;padding-block-start:23px;padding-block-end:24px;\
            position:relative;inset-inline-start:31px;inset-inline-end:32px;inset-block-start:33px;inset-block-end:34px;\
            border-inline-start:3px solid red;border-inline-end:4px dashed blue;\
            border-start-start-radius:1px;border-start-end-radius:2px;border-end-start-radius:3px;border-end-end-radius:4px;\
            inline-size:41px;block-size:42px;min-inline-size:5px;max-block-size:99px";
        let mut page = styled(
            "",
            &format!(
                "<div id=l dir=ltr style='{declarations}'></div><div id=r dir=rtl style='{declarations}'></div>"
            ),
        );
        // Chromium (logical.json, `computed.ltr` and `computed.rtl`).
        for (id, physical) in [
            (
                "l",
                [
                    ("margin-left", "11px"),
                    ("margin-right", "12px"),
                    ("padding-left", "21px"),
                    ("padding-right", "22px"),
                    ("left", "31px"),
                    ("right", "32px"),
                    ("border-left-width", "3px"),
                    ("border-right-style", "dashed"),
                    ("border-top-left-radius", "1px"),
                    ("border-top-right-radius", "2px"),
                    ("border-bottom-left-radius", "3px"),
                    ("border-bottom-right-radius", "4px"),
                ],
            ),
            (
                "r",
                [
                    ("margin-left", "12px"),
                    ("margin-right", "11px"),
                    ("padding-left", "22px"),
                    ("padding-right", "21px"),
                    ("left", "32px"),
                    ("right", "31px"),
                    ("border-left-width", "4px"),
                    ("border-right-style", "solid"),
                    ("border-top-left-radius", "2px"),
                    ("border-top-right-radius", "1px"),
                    ("border-bottom-left-radius", "4px"),
                    ("border-bottom-right-radius", "3px"),
                ],
            ),
        ] {
            for (property, value) in physical {
                assert_eq!(style(&mut page, id, property), value, "{id} {property}");
            }
            // The logical names answer the same in both directions: they are the author's.
            for (property, value) in [
                ("margin-inline-start", "11px"),
                ("margin-inline-end", "12px"),
                ("margin-block-start", "13px"),
                ("margin-block-end", "14px"),
                ("padding-inline-start", "21px"),
                ("padding-block-end", "24px"),
                ("inset-inline-start", "31px"),
                ("inset-block-end", "34px"),
                ("border-start-start-radius", "1px"),
                ("border-end-end-radius", "4px"),
                ("margin-inline", "11px 12px"),
                ("margin-block", "13px 14px"),
                ("padding-inline", "21px 22px"),
                ("inset-inline", "31px 32px"),
                ("inset-block", "33px 34px"),
                ("border-inline-start-width", "3px"),
                ("border-inline-end-style", "dashed"),
            ] {
                assert_eq!(style(&mut page, id, property), value, "{id} {property}");
            }
        }
        // The sizes, which do not depend on the direction.
        assert_eq!(style(&mut page, "l", "width"), "41px");
        assert_eq!(style(&mut page, "l", "height"), "42px");
        assert_eq!(style(&mut page, "l", "min-width"), "5px");
        assert_eq!(style(&mut page, "l", "max-height"), "99px");
        assert_eq!(style(&mut page, "l", "inline-size"), "41px");
    });
}

#[test]
fn two_value_shorthands_give_the_start_the_first() {
    on_page(|| {
        let mut page = styled(
            "",
            "<div id=l style='margin-inline: 1px 2px; padding-block: 3px 4px; border-inline-width: 5px 6px; border-inline-style: solid'></div>
             <div id=r dir=rtl style='margin-inline: 1px 2px; padding-inline: 8px; inset-inline: 9px 10px'></div>",
        );
        assert_eq!(margins(&mut page, "l"), pair("1px", "2px"));
        assert_eq!(style(&mut page, "l", "padding-top"), "3px");
        assert_eq!(style(&mut page, "l", "padding-bottom"), "4px");
        assert_eq!(style(&mut page, "l", "border-left-width"), "5px");
        assert_eq!(style(&mut page, "l", "border-right-width"), "6px");
        assert_eq!(margins(&mut page, "r"), pair("2px", "1px"));
        assert_eq!(style(&mut page, "r", "padding-left"), "8px");
        assert_eq!(style(&mut page, "r", "padding-right"), "8px");
    });
}

#[test]
fn the_user_agent_sheet_indents_by_the_inline_start() {
    on_page(|| {
        // Chromium (logical.json, `u21` and `u22`, font size 8px): `ul` has its 40px of padding on
        // the inline start; `blockquote` and `figure` 40px both sides; `dd` 40px on the start.
        let mut page = styled(
            "",
            "<ul id=ul1><li>x</li></ul><ul id=ul2 dir=rtl><li>x</li></ul>
             <ol id=ol2 dir=rtl><li>x</li></ol>
             <blockquote id=bq dir=rtl>x</blockquote>
             <dl dir=rtl><dd id=dd>x</dd></dl><dl><dd id=dd1>x</dd></dl>
             <figure id=fig dir=rtl>x</figure>",
        );
        assert_eq!(style(&mut page, "ul1", "padding-left"), "40px");
        assert_eq!(style(&mut page, "ul1", "padding-right"), "0px");
        assert_eq!(style(&mut page, "ul2", "padding-left"), "0px");
        assert_eq!(style(&mut page, "ul2", "padding-right"), "40px");
        assert_eq!(style(&mut page, "ol2", "padding-right"), "40px");
        assert_eq!(style(&mut page, "ul2", "margin-top"), "16px");
        assert_eq!(style(&mut page, "ul2", "margin-bottom"), "16px");
        assert_eq!(margins(&mut page, "bq"), pair("40px", "40px"));
        assert_eq!(margins(&mut page, "fig"), pair("40px", "40px"));
        assert_eq!(margins(&mut page, "dd"), pair("0px", "40px"));
        assert_eq!(margins(&mut page, "dd1"), pair("40px", "0px"));
    });
}

#[test]
fn logical_lengths_are_read_as_pixels() {
    on_page(|| {
        // Chromium computes every length to pixels, whatever name it is read by. The element's
        // font size is 10px, the root's 20px.
        let mut page = styled(
            "html { font-size: 20px }
             .a { font-size: 10px; margin-inline-start: 2em; margin-block: 1em 0.5em;
                  padding-inline: 1.5em 3pt; inset-inline-end: 1rem; position: relative;
                  border-inline-start: 0.5em solid red; border-block-end-width: 2em;
                  border-block-end-style: solid; border-start-end-radius: 1em;
                  inline-size: 12em; min-block-size: 3rem }",
            "<div id=l class=a></div><div id=r class=a dir=rtl></div>",
        );
        for (id, start, end) in [("l", "left", "right"), ("r", "right", "left")] {
            assert_eq!(
                style(&mut page, id, &format!("margin-{start}")),
                "20px",
                "{id} margin start"
            );
            assert_eq!(
                style(&mut page, id, &format!("margin-{end}")),
                "0px",
                "{id} margin end"
            );
            assert_eq!(
                style(&mut page, id, &format!("padding-{start}")),
                "15px",
                "{id} padding start"
            );
            assert_eq!(
                style(&mut page, id, &format!("padding-{end}")),
                "4px",
                "{id} padding end"
            );
            assert_eq!(style(&mut page, id, end), "20px", "{id} inset end");
            assert_eq!(
                style(&mut page, id, &format!("border-{start}-width")),
                "5px",
                "{id} border start"
            );
            assert_eq!(style(&mut page, id, "margin-top"), "10px");
            assert_eq!(style(&mut page, id, "margin-bottom"), "5px");
            assert_eq!(style(&mut page, id, "border-bottom-width"), "20px");
            assert_eq!(style(&mut page, id, "width"), "120px");
            assert_eq!(style(&mut page, id, "min-height"), "60px");
            // The logical names read back the same pixels.
            assert_eq!(style(&mut page, id, "margin-inline-start"), "20px");
            assert_eq!(style(&mut page, id, "margin-block"), "10px 5px");
            assert_eq!(style(&mut page, id, "padding-inline"), "15px 4px");
            assert_eq!(style(&mut page, id, "inline-size"), "120px");
        }
        assert_eq!(style(&mut page, "l", "border-top-right-radius"), "10px");
        assert_eq!(style(&mut page, "r", "border-top-left-radius"), "10px");
        assert_eq!(
            style(&mut page, "l", "border-inline-start"),
            "5px solid rgb(255, 0, 0)"
        );
    });
}

#[test]
fn an_author_physical_padding_still_beats_the_user_agent_logical_one() {
    on_page(|| {
        let mut page = styled(
            "ul { padding-left: 5px }",
            "<ul id=a dir=rtl><li>x</li></ul>",
        );
        // Both the sheet's `padding-left: 5px` and the user agent's inline-start (the right).
        assert_eq!(style(&mut page, "a", "padding-left"), "5px");
        assert_eq!(style(&mut page, "a", "padding-right"), "40px");
    });
}

#[test]
fn float_and_clear_keep_their_logical_keywords() {
    on_page(|| {
        // Chromium: the computed `float` of `inline-start` is `inline-start`, in either direction;
        // verve-layout reads it with the element's direction.
        let mut page = styled(
            "",
            "<div id=a style='float: inline-start; clear: inline-end'></div>
             <div id=b dir=rtl style='float: inline-end'></div>",
        );
        assert_eq!(style(&mut page, "a", "float"), "inline-start");
        assert_eq!(style(&mut page, "a", "clear"), "inline-end");
        assert_eq!(style(&mut page, "b", "float"), "inline-end");
        assert_eq!(style(&mut page, "b", "direction"), "rtl");
    });
}

#[test]
fn el_style_writes_and_keeps_the_logical_names() {
    on_page(|| {
        let mut page = styled("", "<div id=a></div><div id=b dir=rtl></div>");
        let out = page.eval(
            "const a = document.getElementById('a'), b = document.getElementById('b');
             a.style.marginInlineStart = '5px';
             b.style.setProperty('margin-inline-start', '6px');
             [a.style.marginInlineStart, a.style.getPropertyValue('margin-inline-start'), a.style.marginLeft,
              a.style.cssText, getComputedStyle(a).marginLeft, getComputedStyle(b).marginRight,
              getComputedStyle(b).marginInlineStart].join('|')",
        );
        assert_eq!(
            out, "5px|5px||margin-inline-start: 5px;|5px|6px|6px",
            "Chromium reads style.marginLeft as empty and keeps the name in cssText"
        );
    });
}

/// The page's cached styles are the ones a cascade from nothing gives.
fn consistent(page: &mut common::Page, what: &str) {
    page.document.update();
    assert!(
        page.document.restyle_disagreements().is_empty(),
        "{what}: the cached styles are not what a cascade from nothing gives"
    );
}

#[test]
fn a_logical_pair_takes_one_or_two_values_and_no_more() {
    on_page(|| {
        // Electron: `padding-left: 5px; padding-inline: 1px 2px 3px` is 5px and 0px, the declaration
        // being invalid; so is `padding-inline: var(--a) 0 var(--a) 4px` (Obsidian's `app.css`),
        // which is invalid at computed-value time and so unset: 0px and 0px.
        let mut page = styled(
            "#a { padding-left: 5px } #a { padding-inline: 1px 2px 3px }
             #b { --a: 12px; padding-inline: var(--a) 0 var(--a) 4px }
             #c { padding-left: 5px; --a: 12px; padding-inline: var(--a) 0 var(--a) 4px }
             #d { margin-block: 1px 2px 3px; border-inline-width: 1px 2px 3px; inset-inline: 1px 2px 3px }
             #e { margin-inline: 1px\t2px }",
            "<div id=a></div><div id=b></div><div id=c></div><div id=d></div><div id=e></div>",
        );
        assert_eq!(style(&mut page, "a", "padding-left"), "5px");
        assert_eq!(style(&mut page, "a", "padding-right"), "0px");
        assert_eq!(style(&mut page, "b", "padding-left"), "0px");
        assert_eq!(style(&mut page, "b", "padding-right"), "0px");
        // The invalid declaration is unset, not dropped, so it takes the 5px with it.
        assert_eq!(style(&mut page, "c", "padding-left"), "0px");
        assert_eq!(style(&mut page, "d", "margin-top"), "0px");
        assert_eq!(style(&mut page, "d", "border-left-width"), "0px");
        // A tab separates values as a space does.
        assert_eq!(margins(&mut page, "e"), pair("1px", "2px"));
    });
}

#[test]
fn a_var_that_stands_for_several_words_is_opened_after_it_is_read() {
    on_page(|| {
        // Electron: `--m: 1px 2px; margin-inline: var(--m)` is 1px and 2px; `--b: 2px solid red;
        // border-inline-start: var(--b)` is a 2px solid rgb(255, 0, 0) left border.
        let mut page = styled(
            ":root { --m: 1px 2px; --b: 2px solid red; --c: red blue; --p: 3px }
             #a { margin-inline: var(--m); border-inline-start: var(--b); padding-inline: var(--p) }
             #b { margin: var(--m); border-left: var(--b) }
             #r { margin-inline: var(--m); border-inline-start: var(--b) }
             #w { margin-inline: var(--m); margin-left: 9px }
             #x { margin-left: 9px; margin-inline: var(--m) }
             #t { border: var(--b) }
             #k { border-inline-color: var(--c); border-inline-style: solid }
             #f { border-inline-start: var(--none, 3px dotted red) }",
            "<div id=a></div><div id=b></div><div id=r dir=rtl></div><div id=w></div><div id=x></div>
             <div id=t></div><div id=k></div><div id=f></div>",
        );
        assert_eq!(margins(&mut page, "a"), pair("1px", "2px"));
        assert_eq!(style(&mut page, "a", "border-left-width"), "2px");
        assert_eq!(style(&mut page, "a", "border-left-style"), "solid");
        assert_eq!(style(&mut page, "a", "border-left-color"), "rgb(255, 0, 0)");
        assert_eq!(style(&mut page, "a", "border-right-width"), "0px");
        assert_eq!(style(&mut page, "a", "padding-left"), "3px");
        assert_eq!(style(&mut page, "a", "padding-right"), "3px");
        // The physical shorthands have the same gap and the same fix.
        assert_eq!(style(&mut page, "b", "margin-top"), "1px");
        assert_eq!(style(&mut page, "b", "margin-right"), "2px");
        assert_eq!(style(&mut page, "b", "border-left-width"), "2px");
        assert_eq!(style(&mut page, "b", "border-left-color"), "rgb(255, 0, 0)");
        // Right to left: the first is the right's.
        assert_eq!(margins(&mut page, "r"), pair("2px", "1px"));
        assert_eq!(style(&mut page, "r", "border-right-width"), "2px");
        assert_eq!(style(&mut page, "r", "border-left-width"), "0px");
        // The later of a longhand and the shorthand wins.
        assert_eq!(margins(&mut page, "w"), pair("9px", "2px"));
        assert_eq!(margins(&mut page, "x"), pair("1px", "2px"));
        for side in ["top", "right", "bottom", "left"] {
            assert_eq!(
                style(&mut page, "t", &format!("border-{side}-width")),
                "2px"
            );
        }
        assert_eq!(style(&mut page, "k", "border-left-color"), "rgb(255, 0, 0)");
        assert_eq!(
            style(&mut page, "k", "border-right-color"),
            "rgb(0, 0, 255)"
        );
        assert_eq!(style(&mut page, "f", "border-left-width"), "3px");
        assert_eq!(style(&mut page, "f", "border-left-style"), "dotted");
    });
}

#[test]
fn inherited_lengths_are_pixels_where_they_are_declared() {
    on_page(|| {
        // Electron: `line-height: 2em` at 10px, read on a 20px child, is 20px; `line-height: 1.5`
        // at 12px reads 18px; a number is inherited as a number, so a 20px child reads 30px.
        let mut page = styled(
            "#p { font-size: 10px; line-height: 2em; letter-spacing: 0.5em; text-indent: 3em; word-spacing: 1em }
             #s { font-size: 20px }
             #n { font-size: 12px; line-height: 1.5 }
             #m { font-size: 20px }
             #c { font-size: 10px; line-height: 150% }
             #d { font-size: 20px }",
            "<div id=p><span id=s>x</span></div><div id=n><span id=m>x</span></div>
             <div id=c><span id=d>x</span></div>",
        );
        assert_eq!(style(&mut page, "p", "line-height"), "20px");
        assert_eq!(style(&mut page, "s", "line-height"), "20px");
        assert_eq!(style(&mut page, "s", "letter-spacing"), "5px");
        assert_eq!(style(&mut page, "s", "text-indent"), "30px");
        assert_eq!(style(&mut page, "s", "word-spacing"), "10px");
        assert_eq!(style(&mut page, "n", "line-height"), "18px");
        assert_eq!(style(&mut page, "m", "line-height"), "30px");
        assert_eq!(style(&mut page, "d", "line-height"), "15px");
    });
}

#[test]
fn computed_lengths_leave_what_is_not_a_relative_length_alone() {
    on_page(|| {
        let mut page = styled(
            "#a { font: 2em Arial; background-position: 1em 2em, 3em 4em; stroke-dasharray: 1em, 2em;
                 width: 50%; margin-left: -1em; padding-left: 12pt; border-top-width: 0;
                 line-height: normal; --x: 1em; transform: translate(1em, 2em); top: calc(1em + 2px) }",
            "<div id=a><span id=b>x</span></div>",
        );
        // Electron: `font: 2em Arial` under 16px is `32px Arial`, and so for what inherits it.
        assert_eq!(style(&mut page, "a", "font"), "32px Arial");
        assert_eq!(style(&mut page, "b", "font"), "32px Arial");
        // Every item of a list (the element's font size is 32px).
        assert_eq!(
            style(&mut page, "a", "background-position"),
            "32px 64px, 96px 128px"
        );
        assert_eq!(style(&mut page, "a", "stroke-dasharray"), "32px, 64px");
        assert_eq!(style(&mut page, "a", "width"), "50%");
        assert_eq!(style(&mut page, "a", "margin-left"), "-32px");
        assert_eq!(style(&mut page, "a", "padding-left"), "16px");
        assert_eq!(style(&mut page, "a", "border-top-width"), "0px");
        assert_eq!(style(&mut page, "a", "line-height"), "normal");
        assert_eq!(style(&mut page, "a", "--x"), "1em");
        assert_eq!(style(&mut page, "a", "top"), "34px");
    });
}

#[test]
fn direction_revert_is_the_user_agents_and_keywords_are_not_case_sensitive() {
    on_page(|| {
        // Electron: under `dir=rtl`, `direction: revert` is `rtl` (the user agent's `[dir=rtl]`)
        // and `margin-inline-start: 7px` is on the right.
        let mut page = styled(
            "",
            "<div dir=rtl><p id=p style='direction: revert; margin-inline-start: 7px'></p></div>
             <div style='direction: rtl'><p id=q style='direction: revert; margin-inline-start: 7px'></p></div>
             <div id=u style='direction: RTL'><span id=c style='margin-inline-start: 3px'></span></div>",
        );
        assert_eq!(style(&mut page, "p", "direction"), "rtl");
        assert_eq!(margins(&mut page, "p"), pair("0px", "7px"));
        // No user agent rule: what it inherits.
        assert_eq!(style(&mut page, "q", "direction"), "rtl");
        assert_eq!(margins(&mut page, "q"), pair("0px", "7px"));
        assert_eq!(style(&mut page, "u", "direction"), "rtl");
        assert_eq!(margins(&mut page, "c"), pair("0px", "3px"));
    });
}

#[test]
fn a_direction_changed_while_the_page_runs_maps_again() {
    on_page(|| {
        let mut page = styled(
            "",
            "<div id=o><div id=i style='margin-inline-start: 7px; float: inline-start'>
             <div id=g style='margin-inline-end: 4px'></div></div></div>",
        );
        assert_eq!(margins(&mut page, "i"), pair("7px", "0px"));
        assert_eq!(margins(&mut page, "g"), pair("0px", "4px"));
        // An ancestor's attribute, then the element's own property, then both taken away.
        page.eval("document.getElementById('o').setAttribute('dir', 'rtl')");
        consistent(&mut page, "dir on an ancestor");
        assert_eq!(margins(&mut page, "i"), pair("0px", "7px"));
        assert_eq!(margins(&mut page, "g"), pair("4px", "0px"));
        page.eval("document.getElementById('i').style.direction = 'ltr'");
        consistent(&mut page, "direction on the element");
        assert_eq!(margins(&mut page, "i"), pair("7px", "0px"));
        assert_eq!(margins(&mut page, "g"), pair("0px", "4px"));
        page.eval(
            "document.getElementById('i').style.direction = '';
             document.getElementById('o').removeAttribute('dir')",
        );
        consistent(&mut page, "both taken away");
        assert_eq!(margins(&mut page, "i"), pair("7px", "0px"));
        assert_eq!(margins(&mut page, "g"), pair("0px", "4px"));
    });
}

#[test]
fn logical_names_take_keywords_important_and_the_later_direction() {
    on_page(|| {
        let mut page = styled(
            "#k { margin-left: 10px; margin-right: 20px }
             #m { margin-inline-start: inherit; margin-inline-end: initial }
             #u { margin-inline-start: unset }
             #d { direction: rtl !important }",
            "<div id=k dir=ltr><div id=m dir=rtl></div><div id=u dir=rtl></div></div>
             <div id=i style='margin-inline-start: 2px; margin-left: 3px !important'></div>
             <div id=d style='direction: ltr; margin-inline-start: 5px'></div>",
        );
        // Electron: `inherit` on a logical name inherits the physical side it maps to (here the
        // right's, 20px), not the parent's `inline-start`.
        assert_eq!(style(&mut page, "m", "margin-right"), "20px");
        assert_eq!(style(&mut page, "m", "margin-left"), "0px");
        assert_eq!(margins(&mut page, "u"), pair("0px", "0px"));
        // An `!important` inline declaration beats a later one that is not.
        assert_eq!(margins(&mut page, "i"), pair("3px", "0px"));
        // An `!important` direction in a sheet beats the inline one, and the mapping follows it.
        assert_eq!(style(&mut page, "d", "direction"), "rtl");
        assert_eq!(margins(&mut page, "d"), pair("0px", "5px"));
    });
}

#[test]
fn el_style_moves_a_property_that_is_set_again_to_the_end() {
    on_page(|| {
        // Electron: marginInlineStart '2px', marginLeft '1px', marginInlineStart '3px' gives
        // `margin-left: 1px; margin-inline-start: 3px;` and a computed margin-left of 3px.
        let mut page = styled("", "<div id=a></div>");
        let out = page.eval(
            "const a = document.getElementById('a');
             a.style.marginInlineStart = '2px'; a.style.marginLeft = '1px'; a.style.marginInlineStart = '3px';
             [a.style.cssText, getComputedStyle(a).marginLeft].join('|')",
        );
        assert_eq!(out, "margin-left: 1px; margin-inline-start: 3px;|3px");
    });
}
