//! List markers with the headless measurer (every character half an em wide, the ascent four
//! fifths of an em, `line-height: normal` an em), at `font-size: 10px`: a bullet is
//! `(8 * 2 / 3 + 1) / 2 = 3` across and a numbered marker `1. ` is 15 wide. The geometry is
//! Chromium's, from Electron 39.8.10's picture of `tests/electron/apps/lists`.

mod common;

use common::{Laid, lay_out, on_page};
use verve_layout::{Fragment, PaintItem};

const BASE: &str =
    "<style>html,body{margin:0}ul,ol{font-size:10px;margin:0;padding-left:40px}</style>";

fn lists(html: &str) -> Laid {
    lay_out(&format!("{BASE}{html}"), "")
}

/// The text the list item `id` shows in its marker: the glyph items about it, as
/// `(text, x, baseline y)`; the characters are their glyphs' ids.
fn glyphs_of(page: &Laid, id: &str) -> Vec<(String, f32, f32)> {
    let node = page.node(id);
    page.list()
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Glyphs {
                node: n,
                origin,
                glyphs,
                ..
            } if *n == node => Some((
                glyphs
                    .iter()
                    .filter_map(|glyph| char::from_u32(glyph.id))
                    .collect(),
                origin[0],
                origin[1],
            )),
            _ => None,
        })
        .collect()
}

/// The dots drawn for the list item `id`: `(x, y, side, corner radius)`.
fn dots_of(page: &Laid, id: &str) -> Vec<(f32, f32, f32, f32)> {
    page.items_of(id)
        .into_iter()
        .filter_map(|item| match item {
            PaintItem::Box {
                bounds,
                radii,
                background,
                ..
            } if !background.is_empty() => Some((bounds.x, bounds.y, bounds.width, radii[0])),
            _ => None,
        })
        .collect()
}

#[test]
fn a_numbered_marker_is_outside_the_content_on_the_baseline_and_moves_nothing() {
    on_page(|| {
        let page = lists("<ol><li id=a>x</li><li id=b>y</li></ol>");
        // `1. ` is three characters of 5, set so it ends where the content begins, at 40.
        assert_eq!(glyphs_of(&page, "a")[0], ("1. ".to_owned(), 25., 8.));
        assert_eq!(glyphs_of(&page, "b")[0], ("2. ".to_owned(), 25., 18.));
        // The item's box is the content's: the marker is in neither it nor its client rects.
        page.expect_rects(&[("a", [40., 0., 760., 10.]), ("b", [40., 10., 760., 10.])]);
        assert_eq!(page.engine.client_rects(page.node("a")).len(), 1);
    });
}

#[test]
fn the_bullets_are_dots_drawn_from_the_font_and_not_glyphs() {
    on_page(|| {
        let page = lists(
            "<ul id=d><li id=a>x</li></ul>
             <ul id=c style=\"list-style-type: circle\"><li id=b>y</li></ul>
             <ul style=\"list-style-type: square\"><li id=s>z</li></ul>",
        );
        // The ascent is 8, two thirds of it 5: the dot is 3 across, 12 (5 and 7) to the left of the
        // content, and 4 below the top of the text (3 * (8 - 5) / 2).
        assert_eq!(dots_of(&page, "a"), vec![(28., 4., 3., 1.5)]);
        // A circle is a one pixel line round the same square, half a pixel out.
        let circle = page.items_of("b");
        let PaintItem::Box {
            bounds,
            background,
            border,
            ..
        } = &circle[0]
        else {
            panic!("a box: {circle:?}");
        };
        assert_eq!((bounds.x, bounds.y, bounds.width), (27.5, 13.5, 4.));
        assert!(background.is_empty());
        assert_eq!(border.widths, [1.; 4]);
        assert_eq!(dots_of(&page, "s")[0].3, 0., "a square has no rounding");
        assert!(glyphs_of(&page, "a").is_empty());
    });
}

#[test]
fn none_and_an_empty_content_draw_no_marker() {
    on_page(|| {
        let page = lists(
            "<ul style=\"list-style-type: none\"><li id=a>x</li></ul>
             <ul><li id=b style=\"display: block\">y</li></ul>
             <ol><li id=c>z</li></ol>
             <style>#c::marker { content: none }</style>",
        );
        assert!(glyphs_of(&page, "a").is_empty() && dots_of(&page, "a").is_empty());
        assert!(glyphs_of(&page, "b").is_empty() && dots_of(&page, "b").is_empty());
        assert!(glyphs_of(&page, "c").is_empty() && dots_of(&page, "c").is_empty());
        // The content is where it was: nothing moves for a marker that is not there.
        assert_eq!(page.rect("a")[0], 40.);
    });
}

#[test]
fn a_string_marker_is_set_as_it_is() {
    on_page(|| {
        let page = lists("<ul style=\"list-style-type: '- '\"><li id=a>x</li></ul>");
        assert_eq!(glyphs_of(&page, "a")[0], ("- ".to_owned(), 30., 8.));
    });
}

#[test]
fn marker_content_and_colour_style_the_marker() {
    on_page(|| {
        let page = lists(
            "<style>#a::marker { content: '>> '; color: rgb(255, 0, 0) }</style>
             <ul><li id=a>x</li></ul>",
        );
        let item = glyphs_of(&page, "a");
        assert_eq!(item[0], (">> ".to_owned(), 25., 8.));
        let colour = page
            .list()
            .items
            .iter()
            .find_map(|item| match item {
                PaintItem::Glyphs { node, color, .. } if *node == page.node("a") => Some(*color),
                _ => None,
            })
            .expect("glyphs");
        assert_eq!(colour, [1., 0., 0., 1.]);
    });
}

#[test]
fn an_inside_marker_is_the_first_thing_in_the_line() {
    on_page(|| {
        let page = lists(
            "<ol style=\"list-style-position: inside; padding: 0\"><li id=a>x</li></ol>
             <ul style=\"list-style-position: inside; padding: 0\"><li id=b>y</li></ul>",
        );
        // `1. ` takes 15 and the text follows it; the marker is a fragment of the item's line.
        let text = {
            let node = page.snapshot.dom.children(page.node("a"))[0];
            page.engine.range_rects((node, 0), (node, 1))
        };
        assert_eq!(text[0].x, 15.);
        let lines = page.engine.inline_layout(page.node("a")).expect("lines");
        let Fragment::Text(first) = &lines.lines[0].fragments[0] else {
            panic!("text");
        };
        assert!(first.generated);
        assert_eq!((first.x, first.width), (0., 15.));
        // A bullet takes its dot, 1 and the font size: 14, and draws its dot at the start of the line.
        let node = page.snapshot.dom.children(page.node("b"))[0];
        assert_eq!(page.engine.range_rects((node, 0), (node, 1))[0].x, 14.);
        assert_eq!(dots_of(&page, "b"), vec![(0., 14., 3., 1.5)]);
        // The item is as high as its line, with or without the marker.
        assert_eq!(page.rect("a")[3], 10.);
    });
}

/// Chromium's numbers for a 20px list, where the ascent is 16 here and 18 in Arial: the old
/// formulas (the ascent and 2 outside, the ascent and 6 inside, half the ascent and 1 down) give
/// 18, 22 and 8 for it. Electron 39.8.10 measured the same rule at Arial's 10 to 32px and Segoe UI.
#[test]
fn a_bullet_at_other_sizes_is_where_chromium_puts_it() {
    on_page(|| {
        let page = lists(
            "<ul style=\"font-size: 20px\"><li id=a>x</li></ul>
             <ul style=\"font-size: 20px; list-style-position: inside; padding: 0\"><li id=b>y</li></ul>",
        );
        // The ascent is 16, two thirds of it 10: the dot is 5 across, 17 to the left of the content
        // (10 and 7), and 9 below the top of the text (3 * (16 - 10) / 2).
        assert_eq!(dots_of(&page, "a"), vec![(23., 9., 5., 2.5)]);
        // Inside it advances by its 5, 1 and the 20px of the font: 26, not the old 22.
        let node = page.snapshot.dom.children(page.node("b"))[0];
        assert_eq!(page.engine.range_rects((node, 0), (node, 1))[0].x, 26.);
        assert_eq!(dots_of(&page, "b"), vec![(0., 29., 5., 2.5)]);
    });
}

#[test]
fn the_marker_of_a_right_to_left_item_is_at_the_right() {
    on_page(|| {
        let page = lists(
            "<style>.r { direction: rtl; padding: 0 40px 0 0 }</style>
             <ol class=r><li id=a>x</li></ol>
             <ul class=r><li id=b>y</li></ul>",
        );
        // The content ends at 760. The number is read right to left, so it is ` .1`, set after it.
        assert_eq!(glyphs_of(&page, "a")[0], (" .1".to_owned(), 760., 8.));
        // The dot is 12 to the right of the content, mirrored.
        assert_eq!(dots_of(&page, "b"), vec![(769., 14., 3., 1.5)]);
    });
}

#[test]
fn a_marker_stands_on_the_first_line_of_the_first_block_in_the_item() {
    on_page(|| {
        let page = lists(
            "<ul><li id=a style=\"padding-top: 6px\"><div id=p>block</div><div>two</div></li></ul>",
        );
        // The line is at 6 and its baseline 8 below it.
        assert_eq!(dots_of(&page, "a"), vec![(28., 10., 3., 1.5)]);
        // Text before the block is the first line.
        let page = lists("<ol><li id=a>text<div>block</div></li></ol>");
        assert_eq!(glyphs_of(&page, "a")[0].2, 8.);
    });
}

#[test]
fn an_empty_item_has_a_line_for_its_marker() {
    on_page(|| {
        let page = lists("<ul><li id=a></li><li id=b></li></ul>");
        page.expect_rects(&[("a", [40., 0., 760., 10.]), ("b", [40., 10., 760., 10.])]);
        assert_eq!(dots_of(&page, "b"), vec![(28., 14., 3., 1.5)]);
    });
}

#[test]
fn the_numbers_follow_start_reversed_value_and_nesting() {
    on_page(|| {
        let page = lists(
            "<ol start=5><li id=a>x</li><li id=b>y</li></ol>
             <ol reversed><li id=c>x</li><li id=d>y</li></ol>
             <ol><li id=e>x</li><li id=f value=9>y<ol><li id=g>z</li></ol></li><li id=h>w</li></ol>",
        );
        let number = |id: &str| glyphs_of(&page, id)[0].0.clone();
        assert_eq!(
            ["a", "b", "c", "d", "e", "f", "g", "h"].map(number),
            ["5. ", "6. ", "2. ", "1. ", "1. ", "9. ", "1. ", "10. "]
        );
    });
}

#[test]
fn a_list_style_shorthand_places_and_types_the_marker() {
    on_page(|| {
        let page = lists(
            "<ul style=\"list-style: none\"><li id=a>x</li></ul>
             <ol style=\"list-style: upper-roman inside; padding: 0\"><li id=b>y</li></ol>",
        );
        assert!(glyphs_of(&page, "a").is_empty() && dots_of(&page, "a").is_empty());
        // Inside, in capitals: `I. ` before the text.
        let node = page.snapshot.dom.children(page.node("b"))[0];
        assert_eq!(page.engine.range_rects((node, 0), (node, 1))[0].x, 15.);
    });
}

#[test]
fn an_item_that_changes_its_text_keeps_its_marker() {
    on_page(|| {
        let mut page = lists("<ol><li id=a>x</li><li id=b>y</li></ol>");
        let before = glyphs_of(&page, "b");
        page.runtime
            .eval("document.getElementById('b').textContent = 'a longer item'")
            .expect("script");
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        page.snapshot = update.snapshot;
        assert_eq!(glyphs_of(&page, "b")[0], before[0]);
    });
}

#[test]
fn an_item_put_in_front_renumbers_the_ones_after_it() {
    on_page(|| {
        let mut page = lists("<ol id=l><li id=a>x</li><li id=b>y</li></ol>");
        assert_eq!(glyphs_of(&page, "b")[0].0, "2. ");
        page.runtime
            .eval(
                "const x = document.createElement('li'); x.textContent = 'new'; \
                 document.getElementById('l').prepend(x);",
            )
            .expect("script");
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        page.snapshot = update.snapshot;
        assert_eq!(glyphs_of(&page, "b")[0].0, "3. ");
        assert_eq!(glyphs_of(&page, "a")[0].0, "2. ");
    });
}

#[test]
fn a_marker_in_a_bigger_font_makes_the_first_line_taller() {
    on_page(|| {
        let page = lists(
            "<style>#a::marker { font-size: 20px }</style>
             <ol><li id=a>x</li><li id=b>y</li></ol>",
        );
        // The marker's line is 16 above its baseline and 4 below it, the text's 8 and 2: the line
        // has the bigger of each, and the text stands on the marker's baseline.
        page.expect_rects(&[("a", [40., 0., 760., 20.]), ("b", [40., 20., 760., 10.])]);
        // `1. ` is 3 characters of 10 now, ending at 40, on the baseline of the line.
        assert_eq!(glyphs_of(&page, "a")[0], ("1. ".to_owned(), 10., 16.));
    });
}

#[test]
fn half_of_the_leading_is_rounded_down_so_a_big_marker_does_not_add_half_a_pixel_to_its_line() {
    on_page(|| {
        // Chromium's `::marker { font-size: 24px }` in a 14px/20px list: the marker's font is 27
        // tall in a line of 20, so 3.5 less above and below; the line is 23 high, not 23.5, and
        // the next list sits a pixel higher than it did. Here the same with the headless
        // measurer's fonts: the marker's 15px font (12 above its baseline, 3 below) in a line of
        // 14, the text's 10px font (8 and 2) in the same.
        let page = lists(
            "<style>li { line-height: 14px } #a::marker { font-size: 15px }</style>
             <ol><li id=a>x</li><li id=b>y</li></ol>",
        );
        // The text's box has 2 of leading above and below: 10 above its baseline and 4 below.
        // The marker's has -0.5, rounded down to -1 above: 11 above and 3 below. The line is 11
        // above and 4 below.
        page.expect_rects(&[("a", [40., 0., 760., 15.]), ("b", [40., 15., 760., 14.])]);
        // `1. ` is 3 characters of 7.5, ending at 40, on the baseline of the line.
        assert_eq!(glyphs_of(&page, "a")[0], ("1. ".to_owned(), 17.5, 11.));
    });
}

#[test]
fn a_closed_details_shows_only_its_summary_so_the_open_one_below_it_has_a_triangle_too() {
    on_page(|| {
        let page = lists(
            "<details><summary id=c>Closed</summary>hidden</details>
             <details open><summary id=o>Open</summary>shown</details>",
        );
        // The page's 10px is for lists only, so each summary is a line of the default 16px, and the
        // closed one has nothing else: the open one's line is the second. Each has a triangle (a
        // row of boxes) in front of its text.
        let rows = |id: &str| {
            page.items_of(id).iter().filter(|item| matches!(item, PaintItem::Box { background, .. } if !background.is_empty())).count()
        };
        assert_eq!(rows("c"), 8, "the closed triangle's rows");
        assert_eq!(rows("o"), 7, "the open triangle's rows");
        page.expect_rects(&[("c", [0., 0., 800., 16.]), ("o", [0., 16., 800., 16.])]);
    });
}
