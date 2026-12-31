//! Form controls (P32) with the headless measurer (a character is half an em wide): how they
//! size and stretch, and where their caret and selection are. The Chromium sizes the numbers
//! come from were observed in Electron 39.8.10 (`tests/electron/apps/forms`).

use std::sync::Arc;

use crate::common::{Laid, lay_out, lay_out_with, on_page};
use verve_dom::Rect;
use verve_layout::{
    ControlKind, FontKey, FontMetrics, FontRequest, HeadlessMeasurer, PaintItem, ShapedRun,
    TextMeasurer,
};

const BASE: &str = "<style>html,body{margin:0}</style>";

fn page(html: &str, script: &str) -> Laid {
    lay_out(&format!("{BASE}{html}"), script)
}

fn close(got: f32, want: f32) -> bool {
    (got - want).abs() < 0.02
}

/// The caret of the field `id`, in the frame its text is in.
fn caret(page: &Laid, id: &str) -> Rect {
    let node = page.node(id);
    page.list()
        .items
        .iter()
        .find_map(|item| match item {
            PaintItem::Control(ctrl) if ctrl.node == node => match ctrl.kind {
                ControlKind::TextField { caret, .. } => caret,
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("{id} has no caret"))
}

/// The boxes painted as a selection (the highlight colour), in paint order.
fn highlights(page: &Laid) -> Vec<Rect> {
    page.list()
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Box(b) if b.node == 0 && b.background_color[3] > 0. => Some(b.bounds),
            _ => None,
        })
        .collect()
}

#[test]
fn fields_stretch_in_a_column_flexbox_and_a_grid_as_they_did_in_chromium() {
    on_page(|| {
        // Observed in Electron 39.8.10 (stretch-out.json): 400 wide for every one of them, a
        // check box too (393: its margins are 4 and 3).
        let items = "<input id=a><textarea id=b></textarea><select id=c><option>One</select>\
                     <button id=d>Go</button><input id=e type=checkbox>";
        let column = page(
            &format!("<div style='display:flex;flex-direction:column;width:400px'>{items}</div>"),
            "",
        );
        for (id, width, height) in [
            ("a", 400., 19.),
            ("b", 400., 32.),
            ("c", 400., 17.),
            ("d", 400., 19.3333),
            ("e", 393., 13.),
        ] {
            let [_, _, w, h] = column.rect(id);
            assert!(close(w, width) && close(h, height), "{id}: {w}x{h}");
        }
        let grid = page(
            &format!(
                "<div style='display:grid;grid-template-columns:400px;width:400px'>{items}</div>"
            ),
            "",
        );
        assert!(close(grid.rect("a")[2], 400.) && close(grid.rect("c")[2], 400.));
        // In a row that is too short a field keeps its size.
        let row = page(
            "<div style='display:flex;width:100px'><input id=a></div>",
            "",
        );
        assert!(close(row.rect("a")[2], 177.), "{:?}", row.rect("a"));
    });
}

#[test]
fn an_input_keeps_its_own_size_in_flow() {
    on_page(|| {
        let flow = page(
            "<input id=a><input id=b size=5><textarea id=c></textarea>",
            "",
        );
        assert!(close(flow.rect("a")[2], 177.) && close(flow.rect("a")[3], 19.));
        assert!(close(flow.rect("b")[2], 72.), "{:?}", flow.rect("b"));
        // 20 columns of the headless "0" (6.667px), rounded up as Chromium does (134), the 15px
        // bar, and 3px of border and padding on each side; 2 rows of 13px headless metrics + 6px.
        assert!(
            close(flow.rect("c")[2], 155.) && close(flow.rect("c")[3], 32.),
            "{:?}",
            flow.rect("c")
        );
    });
}

#[test]
fn a_line_height_makes_a_field_taller() {
    on_page(|| {
        // Observed in Electron 39.8.10: `line-height: 30px` makes the input 36 high.
        let tall = page("<input id=a style='line-height:30px'>", "");
        assert!(close(tall.rect("a")[3], 36.), "{:?}", tall.rect("a"));
    });
}

#[test]
fn a_text_input_stands_on_its_text_and_a_check_box_on_its_bottom() {
    on_page(|| {
        // The headless font has an ascent of 0.8 em: 10.667px at 13.333px. The span's top is its
        // baseline less that; the input's text starts 3px down (2 border, 1 padding).
        let line = page(
            "<span id=s style='font:13.3333px Arial'>Hg</span><input id=a value=Hg>\
             <input id=c type=checkbox>",
            "",
        );
        let baseline = line.rect("s")[1] + 10.6667;
        let input = line.rect("a");
        assert!(
            close(input[1] + 3. + 10.6667, baseline),
            "{input:?} {baseline}"
        );
        // A check box's border box ends on the baseline; its bottom margin hangs below.
        let check = line.rect("c");
        assert!(close(check[1] + check[3], baseline), "{check:?} {baseline}");
    });
}

/// The glyph items of the field `id`: where each stands, and how many glyphs it has.
fn glyph_items(page: &Laid, id: &str) -> Vec<([f32; 2], usize)> {
    let node = page.node(id);
    (page.list().items.iter())
        .filter_map(|item| match item {
            PaintItem::Glyphs {
                node: n,
                origin,
                glyphs,
                ..
            } if *n == node => Some((*origin, glyphs.len())),
            _ => None,
        })
        .collect()
}

#[test]
fn an_empty_input_has_a_glyph_item_without_glyphs_that_stands_where_its_text_would() {
    on_page(|| {
        let page = page(
            "<input id=e><input id=t value=a><input id=p placeholder=hint><textarea id=x></textarea>",
            "",
        );
        let [(spot, glyphs)] = glyph_items(&page, "e")[..] else {
            panic!("{:?}", glyph_items(&page, "e"));
        };
        assert_eq!(glyphs, 0);
        let [(text, count)] = glyph_items(&page, "t")[..] else {
            panic!("{:?}", glyph_items(&page, "t"));
        };
        assert!(count > 0);
        // The same baseline and left edge as the characters will have (the fields are alike).
        assert!(close(
            spot[0] - page.rect("e")[0],
            text[0] - page.rect("t")[0]
        ));
        assert!(close(
            spot[1] - page.rect("e")[1],
            text[1] - page.rect("t")[1]
        ));
        // A field with a placeholder has its glyphs, and a textarea is not echoed.
        assert!(glyph_items(&page, "p").iter().all(|(_, n)| *n > 0));
        assert!(glyph_items(&page, "x").is_empty());
    });
}

#[test]
fn the_caret_stands_after_the_characters_before_it() {
    on_page(|| {
        // A character is 6.667 wide at 13.333px; the field's content starts 4px in (2 border,
        // 2 padding). "é" is two bytes and "😀" four, so the caret goes by bytes of the text.
        let field = page(
            "<input id=a value='héllo'>",
            "var a=document.getElementById('a'); a.focus(); a.setSelectionRange(2,2);",
        );
        let at = caret(&field, "a");
        assert!(close(at.x, 4. + 2. * 20. / 3.), "{at:?}");
        assert!(close(at.width, 0.) && close(at.height, 40. / 3.));
        let emoji = page(
            "<input id=a value='a😀b'>",
            "var a=document.getElementById('a'); a.focus(); a.setSelectionRange(3,3);",
        );
        assert!(close(caret(&emoji, "a").x, 4. + 2. * 20. / 3.));
    });
}

#[test]
fn a_password_caret_goes_by_its_bullets() {
    on_page(|| {
        let field = page(
            "<input id=a type=password value='abc'>",
            "var a=document.getElementById('a'); a.focus(); a.setSelectionRange(2,2);",
        );
        assert!(close(caret(&field, "a").x, 4. + 2. * 20. / 3.));
    });
}

#[test]
fn the_caret_after_a_trailing_newline_is_on_the_next_line() {
    on_page(|| {
        let field = page(
            "<textarea id=t></textarea>",
            "var t=document.getElementById('t'); t.value='ab\\n'; t.focus(); t.setSelectionRange(3,3);",
        );
        let at = caret(&field, "t");
        // The content starts 3px in and down (1 border, 2 padding), and a headless line is 13.333 high.
        assert!(close(at.x, 3.) && close(at.y, 3. + 40. / 3.), "{at:?}");
    });
}

#[test]
fn the_caret_after_a_blank_line_is_on_it_and_the_one_after_is_on_the_text() {
    on_page(|| {
        let at = |offset: u32| {
            let script = format!(
                "var t=document.getElementById('t'); t.value='ab\\n\\ncd'; t.focus(); t.setSelectionRange({offset},{offset});"
            );
            caret(&page("<textarea id=t></textarea>", &script), "t")
        };
        let line = 40. / 3.;
        // "ab", a blank line, "cd": the caret after the first break is on the blank line.
        assert!(
            close(at(3).x, 3.) && close(at(3).y, 3. + line),
            "{:?}",
            at(3)
        );
        assert!(
            close(at(4).x, 3.) && close(at(4).y, 3. + 2. * line),
            "{:?}",
            at(4)
        );
        assert!(
            close(at(2).x, 3. + 40. / 3.) && close(at(2).y, 3.),
            "{:?}",
            at(2)
        );
    });
}

#[test]
fn the_text_of_a_field_takes_its_colour_and_letter_spacing() {
    on_page(|| {
        let field = page(
            "<input id=a value='ab' style='color:red;letter-spacing:2px'>",
            "var a=document.getElementById('a'); a.focus(); a.setSelectionRange(2,2);",
        );
        let node = field.node("a");
        let red = field.list().items.iter().any(|item| {
            matches!(item, PaintItem::Glyphs { node: n, color, .. } if *n == node && color[0] > 0.99 && color[1] < 0.01)
        });
        assert!(red, "the glyphs are not red");
        // Two characters of 6.667px and 2px of spacing after each, from 4px in.
        assert!(close(caret(&field, "a").x, 4. + 2. * (20. / 3. + 2.)));
    });
}

#[test]
fn a_selection_over_two_lines_has_a_box_on_each() {
    on_page(|| {
        let field = page(
            "<textarea id=t></textarea>",
            "var t=document.getElementById('t'); t.value='abc\\ndef'; t.focus(); t.setSelectionRange(1,6);",
        );
        let boxes = highlights(&field);
        assert_eq!(boxes.len(), 2, "{boxes:?}");
        // "bc" on the first line and "de" on the second, 6.667 wide a character.
        assert!(close(boxes[0].width, 40. / 3.) && close(boxes[1].width, 40. / 3.));
        assert!(close(boxes[1].y - boxes[0].y, 40. / 3.));
        assert!(close(boxes[0].x, 3. + 20. / 3.) && close(boxes[1].x, 3.));
    });
}

#[test]
fn a_field_without_the_focus_paints_no_selection() {
    on_page(|| {
        let field = page(
            "<input id=a value='abc'><input id=b>",
            "var a=document.getElementById('a'); a.focus(); a.setSelectionRange(0,2); document.getElementById('b').focus();",
        );
        assert!(highlights(&field).is_empty());
    });
}

#[test]
fn an_appearance_none_field_keeps_its_caret() {
    on_page(|| {
        let field = page(
            "<input id=a style='appearance:none' value='abc'>",
            "var a=document.getElementById('a'); a.focus(); a.setSelectionRange(1,1);",
        );
        assert!(close(caret(&field, "a").x, 4. + 20. / 3.));
    });
}

#[test]
fn the_caret_of_a_scrolled_textarea_moves_with_the_scroll() {
    on_page(|| {
        let mut field = page(
            "<textarea id=t rows=2></textarea>",
            "var t=document.getElementById('t'); t.value='1\\n2\\n3\\n4\\n5\\n6'; t.focus(); t.setSelectionRange(11,11);",
        );
        field.scroll_to("t", 0., 1000.);
        let [_, y, _, height] = field.rect("t");
        let node = field.node("t");
        let in_window = field.list().caret_of(node).expect("a caret");
        assert!(
            in_window.y >= y && in_window.y + in_window.height <= y + height + 0.02,
            "{in_window:?} in {y} {height}"
        );
    });
}

#[test]
fn an_authors_text_indent_pushes_a_file_inputs_button_and_text_along() {
    on_page(|| {
        // Electron 39.8.10 (`p32g/pick`): `text-indent: 30px` puts the button 30px in (it is at the
        // box's left without it) and the box stays 253 x 21.
        let page = page(
            "<input id=a type=file><input id=b type=file style='text-indent:30px'>",
            "",
        );
        let inset = |id: &str| {
            let node = page.node(id);
            (page.list().items.iter())
                .find_map(|item| match item {
                    PaintItem::Control(ctrl) if ctrl.node == node => match ctrl.kind {
                        ControlKind::File { inset, .. } => Some(inset),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("a file control")
        };
        assert_eq!(inset("b")[3] - inset("a")[3], 30.);
        let [_, _, width, height] = page.rect("b");
        assert!(close(width, 253.) && close(height, 21.), "{width}x{height}");
        let (a, b) = (glyph_items(&page, "a"), glyph_items(&page, "b"));
        let moved = (b[0].0[0] - page.rect("b")[0]) - (a[0].0[0] - page.rect("a")[0]);
        assert!(close(moved, 30.), "{moved}");
    });
}

#[test]
fn a_tall_input_or_drop_down_centres_its_line_and_its_caret() {
    on_page(|| {
        // With the headless measurer (13px line at 13.3333px), a 60px input puts its text 23.5px
        // lower than a default 19px input, and a 60px drop-down 22.5px down inside its border
        // where a 17px drop-down has its text 1px down (difference 21.5px).
        let page = page(
            "<input id=a value=x><input id=b value=x style='height:60px'>\
             <select id=c><option>x</select><select id=d style='height:60px'><option>x</select>\
             <input id=e style='height:60px'><textarea id=f style='height:60px'>x</textarea>",
            "document.getElementById('b').focus()",
        );
        let top = |id: &str| glyph_items(&page, id)[0].0[1] - page.rect(id)[1];
        assert!(
            close(top("b") - top("a"), 23.5),
            "{} {}",
            top("a"),
            top("b")
        );
        assert!(
            close(top("d") - top("c"), 21.5),
            "{} {}",
            top("c"),
            top("d")
        );
        // The empty input's glyph item is lowered with the rest.
        assert!(close(top("e"), top("b")));
        // A textarea starts at the top.
        let [_, y, ..] = page.rect("f");
        let first = glyph_items(&page, "f")[0].0[1] - y;
        assert!(first < 20., "{first}");
    });
}

#[test]
fn a_field_that_centres_its_line_stands_on_the_baseline_the_line_has_after_it() {
    on_page(|| {
        // The text of the boxes of one line is on one baseline, so a box whose text is lowered
        // in it reaches higher above that baseline. Chromium's picture of the forms fixture
        // (`expected-chromium.png`, Electron 39.8.10) has the drop-down 1px below the inputs
        // beside it (73 against 72), where a baseline that ignored the lowering puts it 2 below.
        let page = page(
            "<input id=a value=x><input id=b value=x style='height:60px'>\
             <select id=c><option>x</select><input id=d value=x>",
            "",
        );
        let baseline = |id: &str| glyph_items(&page, id)[0].0[1];
        assert!(close(baseline("a"), baseline("b")), "{:?}", page.rect("b"));
        assert!(close(page.rect("a")[1] - page.rect("b")[1], 23.5));
        assert!(close(page.rect("c")[1] - page.rect("d")[1], 1.));
    });
}

#[test]
fn a_drop_down_is_19_high_and_26_high_at_20px_but_its_list_rows_stay_25() {
    on_page(|| {
        // With the headless measurer (1.0em normal line): 13 + 4 = 17 at 13.3333px, 20 + 4 = 24
        // at 20px, and 4 * (20 + 2) + 2 = 90 for a 4-row list box at 20px.
        let page = page(
            "<select id=a><option>Hello</select>\
             <select id=b style='font-size:20px'><option>Hello</select>\
             <select id=c size=4 style='font-size:20px'><option>Hello</select>",
            "",
        );
        assert!(close(page.rect("a")[3], 17.), "{:?}", page.rect("a"));
        assert!(close(page.rect("b")[3], 24.), "{:?}", page.rect("b"));
        assert!(close(page.rect("c")[3], 90.), "{:?}", page.rect("c"));
    });
}

/// A custom test measurer with configurable `(ascent, descent, line_gap)` ratios in ems.
struct MetricMeasurer {
    ascent: f32,
    descent: f32,
    line_gap: f32,
}

impl TextMeasurer for MetricMeasurer {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self
    }

    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        HeadlessMeasurer.resolve(families, request)
    }

    fn metrics(&self, _font: FontKey, size: f32) -> FontMetrics {
        FontMetrics {
            ascent: size * self.ascent,
            descent: size * self.descent,
            line_gap: size * self.line_gap,
            x_height: size * 0.5,
            cap_height: size * 0.7,
        }
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        HeadlessMeasurer.shape(text, font, size)
    }
}

#[test]
fn form_control_heights_track_real_font_metrics() {
    on_page(|| {
        // Non-Arial tall font: ascent=1.0em, descent=0.35em, line_gap=0.25em -> 1.6em normal line
        // (32px at 20px, vs 23px for Arial's 1.125 ratio).
        let tall_measurer = Arc::new(MetricMeasurer {
            ascent: 1.0,
            descent: 0.35,
            line_gap: 0.25,
        });
        let html = format!(
            "{BASE}\
             <input id=inp style='font-size:20px' value='x'>\
             <input id=tall style='font-size:20px;height:80px' value='x'>\
             <textarea id=ta rows=3 style='font-size:20px'></textarea>\
             <select id=dd style='font-size:20px'><option>One</select>\
             <select id=lb size=4 style='font-size:20px'><option>One<option>Two</select>"
        );
        let laid = lay_out_with(&html, "", tall_measurer);
        // input: 32px line + 4px border + 2px padding = 38px.
        assert!(close(laid.rect("inp")[3], 38.), "{:?}", laid.rect("inp"));
        // textarea (rows=3): 3 * 32px + 2px border + 4px padding = 102px.
        assert!(close(laid.rect("ta")[3], 102.), "{:?}", laid.rect("ta"));
        // dropdown: (32px + 2px) + 2px border = 36px.
        assert!(close(laid.rect("dd")[3], 36.), "{:?}", laid.rect("dd"));
        // listbox (size=4): 4 * (32px + 2px) + 2px border = 138px, row pitch = 34px.
        assert!(close(laid.rect("lb")[3], 138.), "{:?}", laid.rect("lb"));
        let (_, pitch, _) = laid
            .engine
            .list_rows(laid.node("lb"))
            .expect("list_rows for listbox");
        assert!(close(pitch, 34.), "pitch={pitch}");
        // Tall input (80px content height) centres its 32px line -> shifted down by (80-32)/2 = 24px.
        let top = |id: &str| glyph_items(&laid, id)[0].0[1] - laid.rect(id)[1];
        assert!(
            close(top("tall") - top("inp"), 24.),
            "inp={} tall={}",
            top("inp"),
            top("tall")
        );

        // Arial-like 1.125em font: 15px at 13.3333px; at 20px (22.5px raw), dropdown rounds
        // half-down to 22px (26px box) while listbox rows round to 23px (4 * 25 + 2 = 102px).
        let arial_measurer = Arc::new(MetricMeasurer {
            ascent: 0.9,
            descent: 0.225,
            line_gap: 0.0,
        });
        let arial_html = format!(
            "{BASE}\
             <input id=a>\
             <select id=b><option>Hello</select>\
             <select id=c style='font-size:20px'><option>Hello</select>\
             <select id=d size=4 style='font-size:20px'><option>Hello</select>"
        );
        let arial = lay_out_with(&arial_html, "", arial_measurer);
        assert!(close(arial.rect("a")[3], 21.), "{:?}", arial.rect("a"));
        assert!(close(arial.rect("b")[3], 19.), "{:?}", arial.rect("b"));
        assert!(close(arial.rect("c")[3], 26.), "{:?}", arial.rect("c"));
        assert!(close(arial.rect("d")[3], 102.), "{:?}", arial.rect("d"));
    });
}

#[test]
fn placeholder_alpha_tracks_focus_without_hiding_the_value_or_dimming_twice() {
    fn alpha(page: &Laid, id: &str) -> f32 {
        let field = page.node(id);
        page.list()
            .placed(&|_| None)
            .iter()
            .find_map(|placed| match placed.item {
                PaintItem::Glyphs {
                    node,
                    color,
                    glyphs,
                    ..
                } if *node == field && !glyphs.is_empty() => Some(color[3] * placed.opacity),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing generated glyphs for {id}"))
    }

    on_page(|| {
        let mut fields = page(
            r#"<style>
                input::placeholder { opacity: 0 }
                input:focus::placeholder { opacity: 1 }
                textarea { opacity: .5 }
                textarea::placeholder { color: rgba(20, 40, 60, .5); opacity: 50% }
                #hidden::placeholder { visibility: hidden }
            </style>
            <input id=email type=email placeholder="you@domain.com">
            <textarea id=note placeholder="Note"></textarea>
            <textarea id=hidden placeholder="Hidden"></textarea>"#,
            "",
        );
        assert!(close(alpha(&fields, "email"), 0.));
        assert!(close(alpha(&fields, "note"), 0.125));
        assert!(close(alpha(&fields, "hidden"), 0.));
        for (script, expected) in [
            ("document.getElementById('email').focus()", 1.),
            ("document.getElementById('email').blur()", 0.),
            ("document.getElementById('email').value = 'a@b.com'", 1.),
        ] {
            crate::common::incremental::run(&mut fields.runtime, script);
            let update = fields.document.update();
            fields.engine.update(&update.snapshot, &update.changes);
            fields.snapshot = update.snapshot;
            assert!(close(alpha(&fields, "email"), expected), "{script}");
        }
    });
}

#[test]
fn clicking_an_empty_field_with_a_placeholder_lands_at_byte_zero() {
    on_page(|| {
        let fields = page(
            "<input id=a placeholder='Enter a title'>\
             <input id=p type=password placeholder='Passphrase'>\
             <textarea id=t placeholder='First line\nSecond line'></textarea>",
            "document.getElementById('a').focus();",
        );
        for id in ["a", "p", "t"] {
            let [x, y, w, h] = fields.rect(id);
            let node = fields.node(id);
            for dx in [2., w * 0.25, w * 0.5, w - 2.] {
                for dy in [2., h * 0.5, h - 2.] {
                    assert_eq!(
                        fields.engine.field_offset_at(node, x + dx, y + dy),
                        Some((0, 0)),
                        "{id} at ({dx}, {dy})"
                    );
                }
            }
        }
        // Caret of the focused empty placeholder input sits at the start of its content box.
        let [x, _, _, _] = fields.rect("a");
        assert!(
            close(caret(&fields, "a").x, x + 4.),
            "{:?}",
            caret(&fields, "a")
        );
    });
}

#[test]
fn contenteditable_paints_and_moves_caret_for_text_and_empty_lines() {
    on_page(|| {
        let mut laid = page(
            r#"<div id="ed" contenteditable="true" style="font-size:16px;line-height:24px;caret-color:#ff0000">
                 <div id="line1">hello</div>
                 <div id="line2"><br></div>
               </div>"#,
            r#"
            document.getElementById('ed').focus();
            getSelection().collapse(document.getElementById('line1').firstChild, 2);
            "#,
        );
        let sel = laid.document.selection_boundaries(&mut laid.runtime);
        assert!(laid.engine.set_selection(sel));
        let line1 = laid.rect("line1");
        let first = caret(&laid, "ed");
        assert!(
            close(first.x, line1[0] + 16.) && first.height > 0.,
            "caret at offset 2: {first:?}, line1={line1:?}"
        );
        let ed_node = laid.node("ed");
        let color = laid
            .list()
            .items
            .iter()
            .find_map(|item| match item {
                PaintItem::Control(ctrl) if ctrl.node == ed_node => Some(ctrl.look.caret),
                _ => None,
            })
            .expect("caret control item");
        assert_eq!(color, [1., 0., 0., 1.]);

        laid.runtime
            .eval("getSelection().collapse(document.getElementById('line1').firstChild, 5);")
            .unwrap();
        let sel = laid.document.selection_boundaries(&mut laid.runtime);
        assert!(laid.engine.set_selection(sel));
        let moved = caret(&laid, "ed");
        assert!(
            close(moved.x, line1[0] + 40.),
            "caret at offset 5: {moved:?}, line1={line1:?}"
        );

        laid.runtime
            .eval("getSelection().collapse(document.getElementById('line2'), 0);")
            .unwrap();
        let sel = laid.document.selection_boundaries(&mut laid.runtime);
        assert!(laid.engine.set_selection(sel));
        let line2 = laid.rect("line2");
        let empty = caret(&laid, "ed");
        assert!(
            close(empty.x, line2[0]) && empty.y >= line2[1] - 1. && empty.height >= 16.,
            "empty line caret={empty:?}, line2={line2:?}"
        );
    });
}

#[test]
fn contenteditable_hides_caret_on_range_selection_transparent_color_and_blur() {
    on_page(|| {
        let mut laid = page(
            r#"<div id="ed" contenteditable="true" style="font-size:16px">hello</div>
               <button id="btn">other</button>"#,
            r#"
            const ed = document.getElementById('ed');
            ed.focus();
            getSelection().setBaseAndExtent(ed.firstChild, 0, ed.firstChild, 3);
            "#,
        );
        let ed_node = laid.node("ed");
        let sel = laid.document.selection_boundaries(&mut laid.runtime);
        assert!(laid.engine.set_selection(sel));
        assert_eq!(laid.list().caret_of(ed_node), None);

        laid.runtime
            .eval("getSelection().collapse(ed.firstChild, 1); ed.style.caretColor = 'transparent';")
            .unwrap();
        let update = laid.document.update();
        let sel = laid.document.selection_boundaries(&mut laid.runtime);
        laid.engine.update(&update.snapshot, &update.changes);
        laid.engine.set_selection(sel);
        assert_eq!(laid.list().caret_of(ed_node), None);

        laid.runtime
            .eval("document.getElementById('ed').style.caretColor = '';")
            .unwrap();
        let update = laid.document.update();
        laid.engine.update(&update.snapshot, &update.changes);
        assert!(laid.list().caret_of(ed_node).is_some());

        laid.runtime
            .eval("document.getElementById('btn').focus();")
            .unwrap();
        let update = laid.document.update();
        laid.engine.update(&update.snapshot, &update.changes);
        assert_eq!(laid.list().caret_of(ed_node), None);
    });
}

#[test]
fn field_sizing_content_sizes_controls_and_respects_size_containment() {
    on_page(|| {
        let mut laid = page(
            r#"<style>
                 input, textarea, select { font: 16px Arial; }
                 .fit { field-sizing: content; }
               </style>
               <input id="in_s" class="fit" value="a">
               <input id="in_l" class="fit" value="a much longer text value">
               <textarea id="ta_1" class="fit">one</textarea>
               <textarea id="ta_3" class="fit">one&#10;two&#10;three</textarea>
               <select id="sel_fix"><option>a</option><option>very wide option label</option></select>
               <select id="sel_fit" class="fit"><option>a</option><option>very wide option label</option></select>
               <select id="sel_list" class="fit" multiple><option>1</option><option>2</option></select>
               <select id="sel_empty"></select>
               <select id="sel_contain" class="fit" style="contain: size"><option>a</option><option>very wide option label</option></select>"#,
            "",
        );
        // Input and textarea grow with their content instead of using the default fixed box.
        assert!(
            laid.rect("in_s")[2] < laid.rect("in_l")[2],
            "short={:?} long={:?}",
            laid.rect("in_s"),
            laid.rect("in_l")
        );
        assert!(
            laid.rect("ta_1")[3] < laid.rect("ta_3")[3],
            "1-line={:?} 3-line={:?}",
            laid.rect("ta_1"),
            laid.rect("ta_3")
        );
        // Dropdown shrinks to the selected option; list box fits its option count (2 < default 4).
        assert!(
            laid.rect("sel_fit")[2] < laid.rect("sel_fix")[2],
            "fit={:?} fixed={:?}",
            laid.rect("sel_fit"),
            laid.rect("sel_fix")
        );
        assert!(
            laid.rect("sel_list")[3] < 4. * 18.,
            "2-option list box should not default to 4 rows: {:?}",
            laid.rect("sel_list")
        );
        // `contain: size` treats the dropdown as empty even with `field-sizing: content`,
        // and changing `selectedIndex` must not widen it.
        let empty_w = laid.rect("sel_empty")[2];
        let contain_w_before = laid.rect("sel_contain")[2];
        assert!(
            close(contain_w_before, empty_w),
            "contained={contain_w_before} empty={empty_w}"
        );
        laid.runtime
            .eval("document.getElementById('sel_contain').selectedIndex = 1;")
            .unwrap();
        let update = laid.document.update();
        laid.engine.update(&update.snapshot, &update.changes);
        assert!(
            close(laid.rect("sel_contain")[2], empty_w),
            "contained after change={} empty={empty_w}",
            laid.rect("sel_contain")[2]
        );
    });
}

fn text_glyph_origins(page: &Laid, id: &str) -> Vec<[f32; 2]> {
    let node = page.node(id);
    let snap = page.document.update().snapshot;
    let children = snap.dom.children(node);
    page.list()
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Glyphs {
                node: n,
                origin,
                glyphs,
                ..
            } if !glyphs.is_empty() && (*n == node || children.contains(n)) => Some(*origin),
            _ => None,
        })
        .collect()
}

#[test]
fn fixed_button_centers_flex_content_between_absolute_layers() {
    on_page(|| {
        let laid = page(
            "<style>button{align-self:center;position:relative;height:36px;border:0;padding:0 8px;font:14px/20px Arial}
             .layer{position:absolute;inset:0}
             #row{position:relative;display:flex;align-items:center;justify-content:center}
             #icon{position:absolute;left:0;width:20px;height:20px}
             #label{display:flex;margin-left:20px;white-space:nowrap;overflow:hidden}</style>
             <div style='display:flex'><button id=b><div class=layer></div><div class=layer></div><div id=row><span id=icon></span><span id=label>Mode</span></div></button></div>",
            "",
        );
        let button = laid.rect("b");
        for id in ["row", "icon", "label"] {
            let rect = laid.rect(id);
            let offset = rect[1] + rect[3] / 2. - button[1] - button[3] / 2.;
            assert!(offset.abs() < 1., "{id}: {rect:?} inside {button:?}");
        }
    });
}

#[test]
fn tall_button_centers_its_content_vertically() {
    on_page(|| {
        let laid = page(
            "<button id=b style='height:60px;font:16px Arial;border:0;padding:0'>Hi</button>",
            "",
        );
        let rect = laid.rect("b");
        let glyphs = text_glyph_origins(&laid, "b");
        assert!(!glyphs.is_empty(), "expected button glyphs");
        let baseline_y = glyphs[0][1];
        // Centered 16px text inside a 60px box sits near the middle, well below the top edge.
        assert!(
            baseline_y > rect[1] + 25. && baseline_y < rect[1] + 45.,
            "expected centered button text baseline, got y={baseline_y} in {rect:?}"
        );
    });
}

#[test]
fn buttons_color_inputs_and_unstyled_checkboxes_align_baselines_with_text() {
    on_page(|| {
        let laid = page(
            "<span id=s style='font:16px Arial'>Hg</span>\
             <button id=b style='font:16px Arial;height:40px'>Hg</button>\
             <input id=col type=color style='border:2px solid;padding:3px'>\
             <input id=cb type=checkbox style='appearance:none;width:12px;height:12px;margin:0 0 4px 0;border:0;padding:0'>",
            "",
        );
        let span_glyphs = text_glyph_origins(&laid, "s");
        let btn_glyphs = text_glyph_origins(&laid, "b");
        assert!(!span_glyphs.is_empty() && !btn_glyphs.is_empty());
        let baseline = span_glyphs[0][1];
        // Button text baseline lines up with surrounding inline text even when the button is tall.
        assert!(
            (btn_glyphs[0][1] - baseline).abs() < 0.6,
            "button baseline {} != text baseline {baseline}",
            btn_glyphs[0][1]
        );
        // Color input places its baseline 4px + border-bottom (2px) + padding-bottom (3px) above bottom.
        let col = laid.rect("col");
        assert!(
            ((col[1] + col[3] - 9.) - baseline).abs() < 0.6,
            "color input {col:?} baseline {} != {baseline}",
            col[1] + col[3] - 9.
        );
        // Unstyled checkbox (`appearance: none`) aligns its margin-box bottom (height + 4px margin) to baseline.
        let cb = laid.rect("cb");
        assert!(
            ((cb[1] + cb[3] + 4.) - baseline).abs() < 0.6,
            "unstyled checkbox {cb:?} margin bottom {} != {baseline}",
            cb[1] + cb[3] + 4.
        );
    });
}
