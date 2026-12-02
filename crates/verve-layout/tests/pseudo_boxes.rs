//! `::before` and `::after` as boxes, with the headless measurer (every character half an em wide,
//! the ascent four fifths of an em, `line-height: normal` an em), at `font-size: 10px`. The cases
//! are the cells of `tests/electron/apps/pseudo-boxes`, whose Electron 39.8.10 picture says what
//! Chromium does with each; the numbers here follow from those rules and the measurer, not from
//! the pictures' pixels (`verve-gpui/tests/pseudo_boxes.rs` holds those).
#![allow(clippy::unwrap_used)]

mod common;

use common::{Laid, lay_out, on_page};
use verve_dom::css::PseudoElement;
use verve_layout::PaintItem;

const BASE: &str = "<style>html,body{margin:0} body{font-size:10px}</style>";

fn page(html: &str) -> Laid {
    lay_out(&format!("{BASE}{html}"), "")
}

/// `[x, y, width, height]` of the box `part` of the element `id` makes, `None` when it makes none.
fn rect_of(page: &Laid, id: &str, part: PseudoElement) -> Option<[f32; 4]> {
    let made = verve_dom::dom::pseudo_node(page.node(id), part).unwrap();
    page.engine
        .rect(made)
        .map(|r| [r.x, r.y, r.width, r.height])
}

fn expect(got: Option<[f32; 4]>, want: [f32; 4], what: &str) {
    let got = got.unwrap_or_else(|| panic!("{what} has no box"));
    assert!(
        got.iter().zip(want).all(|(a, b)| (a - b).abs() <= 0.02),
        "{what}: got {got:?}, want {want:?}"
    );
}

#[test]
fn block_pseudo_elements_are_the_first_and_last_boxes_in_the_flow() {
    on_page(|| {
        // Cell 5. `flow-root` keeps the margin of the first one inside the box.
        let page = page(
            "<style>#a{width:90px;display:flow-root}
             #a::before{content:'';display:block;width:60px;height:8px;margin:4px 0 4px 10px;background:#000}
             #a::after{content:'';display:block;width:40px;height:6px;background:#000}</style>
             <div id=a>ab</div>",
        );
        expect(
            rect_of(&page, "a", PseudoElement::Before),
            [10., 4., 60., 8.],
            "before",
        );
        // The line of text is under the box and its margin: 4 + 8 + 4, and ten high.
        expect(
            rect_of(&page, "a", PseudoElement::After),
            [0., 26., 40., 6.],
            "after",
        );
        // The source's box holds them: 4 + 8 + 4 + 10 + 6.
        page.expect_rects(&[("a", [0., 0., 90., 32.])]);
    });
}

#[test]
fn a_float_pseudo_element_is_a_float_the_text_goes_round() {
    on_page(|| {
        // Cell 6: the text is as long as two lines in what is left of 110px beside it.
        let page = page(
            "<style>#a{width:110px;display:flow-root}
             #a::before{content:'';float:left;width:20px;height:20px;margin-right:6px;background:#000}</style>
             <div id=a>aa bb cc dd ee ff gg</div>",
        );
        expect(
            rect_of(&page, "a", PseudoElement::Before),
            [0., 0., 20., 20.],
            "before",
        );
        page.expect_rects(&[("a", [0., 0., 110., 20.])]);
    });
}

#[test]
fn pseudo_elements_are_flex_items_with_order_and_gap() {
    on_page(|| {
        // Cell 8: `::after` first (order -1), the span, `::before` last (order 2), centred across.
        let page = page(
            "<style>#a{display:flex;align-items:center;gap:4px}
             #a::before{content:'';order:2;width:12px;height:12px;background:#000}
             #a::after{content:'';order:-1;width:20px;height:6px;background:#000}</style>
             <div id=a><span id=t>ab</span></div>",
        );
        expect(
            rect_of(&page, "a", PseudoElement::After),
            [0., 3., 20., 6.],
            "after",
        );
        page.expect_rects(&[("t", [24., 1., 10., 10.]), ("a", [0., 0., 800., 12.])]);
        expect(
            rect_of(&page, "a", PseudoElement::Before),
            [38., 0., 12., 12.],
            "before",
        );
    });
}

#[test]
fn an_absolute_pseudo_element_is_placed_by_its_insets_in_the_positioned_parent() {
    on_page(|| {
        // Cell 11.
        let page = page(
            "<style>#a{position:relative;width:110px;height:40px}
             #a::after{content:'';position:absolute;right:4px;top:4px;width:16px;height:16px;background:#000}
             #a::before{content:'';position:absolute;left:4px;bottom:4px;width:10px;height:10px;background:#000}</style>
             <div id=a>ab</div>",
        );
        expect(
            rect_of(&page, "a", PseudoElement::After),
            [90., 4., 16., 16.],
            "after",
        );
        expect(
            rect_of(&page, "a", PseudoElement::Before),
            [4., 26., 10., 10.],
            "before",
        );
    });
}

/// Obsidian's `.list-bullet` rules (`app.css`), the variables filled in: `0.3em`, `50%`, none.
const BULLET: &str = "<style>
.list-bullet { color: transparent; position: relative; display: inline-flex; justify-content: center; align-items: center; }
.list-bullet:before { content: '\\200B'; }
.list-bullet:after { position: absolute; content: '\\200B'; pointer-events: none; color: #333; border-radius: 50%;
  width: 0.3em; height: 0.3em; border: none; transform: none; background-color: #333; transition: transform 0.15s, box-shadow 0.15s; }
.markdown-rendered .list-bullet { float: left; margin-inline-start: -0.8em; }
</style>";

/// The centre of a rectangle.
fn centre(r: [f32; 4]) -> [f32; 2] {
    [r[0] + r[2] / 2., r[1] + r[3] / 2.]
}

#[test]
fn the_dot_of_a_list_bullet_is_centred_in_its_inline_flex_box_by_its_static_position() {
    on_page(|| {
        // Cells 14 and 15: `::after` is absolute with no inset in a flex container, so it is where
        // `justify-content` and `align-items` put it: in the middle. The size is 0.3em.
        let page = page(&format!(
            "{BULLET}<div>ab<div id=b class=list-bullet></div>cd</div>
             <div style=\"font-size:40px\"><div id=c class=list-bullet></div></div>"
        ));
        for (id, side) in [("b", 3.), ("c", 12.)] {
            let bullet = page.rect(id);
            let dot = rect_of(&page, id, PseudoElement::After).unwrap();
            assert!(
                (dot[2] - side).abs() < 0.02 && (dot[3] - side).abs() < 0.02,
                "{id}: the dot is {dot:?}, {side} across"
            );
            let (a, b) = (centre(bullet), centre(dot));
            assert!(
                (a[0] - b[0]).abs() < 0.02 && (a[1] - b[1]).abs() < 0.02,
                "{id}: the dot {dot:?} is not in the middle of the bullet {bullet:?}"
            );
        }
        // Its `::before` (a zero-width space) is a flex item of the bullet, and so makes the bullet
        // a line high: the dot does not take up room.
        assert!(rect_of(&page, "b", PseudoElement::Before).is_some());
        assert!(page.rect("b")[3] >= 10.);
    });
}

#[test]
fn a_floated_list_bullet_of_the_reading_view_has_its_dot_in_the_middle_of_it() {
    on_page(|| {
        // Cell 16: `ul.has-list-bullet > li > .list-bullet`, floated and pulled out by 0.8em. The
        // pull is `margin-left` here, so that this does not depend on `margin-inline-start`
        // (P39); it comes after BULLET's rule and wins over it either way.
        let page = page(&format!(
            "{BULLET}<style>.markdown-rendered .list-bullet {{ margin-left: -0.8em }}</style>
             <div class=markdown-rendered><ul style=\"margin:0;padding-left:30px;list-style-type:'\\200B'\">
             <li>One<div id=b class=list-bullet></div></li><li><div id=c class=list-bullet></div>Two</li></ul></div>"
        ));
        for id in ["b", "c"] {
            let bullet = page.rect(id);
            let dot = rect_of(&page, id, PseudoElement::After).unwrap();
            let (a, b) = (centre(bullet), centre(dot));
            assert!(
                (a[0] - b[0]).abs() < 0.02 && (a[1] - b[1]).abs() < 0.02,
                "{id}: the dot {dot:?} is not in the middle of the bullet {bullet:?}"
            );
        }
        // The second bullet is floated 0.8em (8px) before the content, which starts at 30. The
        // first, floated after the text `One` on that text's line (Chromium floats at the top of
        // the line it is met on), is not a line lower beside it: that put this one at 35.
        assert!(
            (page.rect("c")[0] - 22.).abs() < 0.02,
            "{:?}",
            page.rect("c")
        );
    });
}

#[test]
fn what_hits_a_pseudo_element_is_its_source_unless_pointer_events_is_none() {
    on_page(|| {
        // Cells 18 and 19: `::after` outside its source's box, over an element beneath.
        let page = page(
            "<style>.s{position:absolute;left:0;width:30px;height:30px;z-index:1}
             .u{position:absolute;left:0;width:90px;height:30px}
             .s::after{content:'';position:absolute;left:30px;top:0;width:30px;height:30px;background:#000}
             #s2::after{pointer-events:none}</style>
             <div class=u id=u1 style=\"top:0\"></div><div class=s id=s1 style=\"top:0\"></div>
             <div class=u id=u2 style=\"top:40px\"></div><div class=s id=s2 style=\"top:40px\"></div>",
        );
        page.expect_hits(&[
            (15., 15., "s1"),
            (45., 15., "s1"),
            (75., 15., "u1"),
            (15., 55., "s2"),
            (45., 55., "u2"),
            (75., 55., "u2"),
        ]);
    });
}

#[test]
fn only_a_content_that_generates_something_makes_a_box() {
    on_page(|| {
        // Cells 21 to 23: `''` makes the box, `none` and `normal` do not, nor does `display: none`.
        let page = page(
            "<style>div::before{width:10px;height:10px;background:#000;display:inline-block}
             #a::before{content:''} #b::before{content:none} #c::before{content:normal}
             #d::before{content:'';display:none}</style>
             <div id=a>ab</div><div id=b>ab</div><div id=c>ab</div><div id=d>ab</div>",
        );
        expect(
            rect_of(&page, "a", PseudoElement::Before),
            [0., 0., 10., 10.],
            "a::before",
        );
        for id in ["b", "c", "d"] {
            assert_eq!(
                rect_of(&page, id, PseudoElement::Before),
                None,
                "{id}::before"
            );
        }
    });
}

#[test]
fn an_inline_pseudo_element_with_padding_takes_room_and_paints_its_background() {
    on_page(|| {
        // Cell 4: an empty inline `::after` with padding and a margin: 4 + 8 + 8 after the text.
        let page = page(
            "<style>#a::after{content:'';background:#000;padding:0 8px;margin-left:4px}</style>
             <div id=a>ab</div>",
        );
        let made = verve_dom::dom::pseudo_node(page.node("a"), PseudoElement::After).unwrap();
        let backgrounds: Vec<_> = page
            .list()
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Box { node, bounds, .. } if *node == made => Some(*bounds),
                _ => None,
            })
            .collect();
        assert_eq!(backgrounds.len(), 1, "{backgrounds:?}");
        assert!(
            (backgrounds[0].x - 14.).abs() < 0.02,
            "{:?}",
            backgrounds[0]
        );
        assert!(
            (backgrounds[0].width - 16.).abs() < 0.02,
            "{:?}",
            backgrounds[0]
        );
    });
}

#[test]
fn the_scroll_size_of_the_source_holds_its_pseudo_elements() {
    on_page(|| {
        // Cell 36: an inline-block `::after` 150 wide after 10 of text, and a block one 50 high.
        let page = page(
            "<style>#a{display:inline-block;width:60px;height:20px;overflow:hidden;white-space:nowrap}
             #a::after{content:'';display:inline-block;width:150px;height:5px;background:#000}
             #b{width:60px;height:20px;overflow:hidden}
             #b::after{content:'';display:block;width:10px;height:50px;background:#000}</style>
             <div id=a>ab</div><div id=b>ab</div>",
        );
        let a = page.engine.scroll_extent(page.node("a")).unwrap();
        let b = page.engine.scroll_extent(page.node("b")).unwrap();
        assert_eq!(a[0], 160., "{a:?}");
        assert_eq!(b[1], 60., "{b:?}");
    });
}

#[test]
fn a_float_after_one_line_of_text_is_on_that_line_and_one_after_a_break_is_not_hoisted() {
    on_page(|| {
        // An element, not a pseudo-element: Chromium floats it at the top of the line it is met
        // on, so it is beside the text, at the right edge of the 100 wide block, not under it.
        let page = page(
            "<div style=\"width:100px\"><span>abcd</span><span id=f style=\"float:right;width:20px;height:10px\"></span></div>
             <div style=\"width:100px\">aa<br>bb<span id=g style=\"float:left;width:20px;height:20px\"></span></div>",
        );
        let f = page.rect("f");
        assert!(
            (f[0] - 80.).abs() < 0.02 && f[1].abs() < 0.02,
            "the float is on the line of the text: {f:?}"
        );
        // After a `<br>` the run is two lines. Chromium has the float at the top of the second,
        // y = 20 (the block is at 10), with `bb` beside it; it stays under the run, at y = 30,
        // one line lower (a known gap: the anchor's line is not worked out).
        let g = page.rect("g");
        assert!((g[0]).abs() < 0.02 && (g[1] - 30.).abs() < 0.02, "{g:?}");
    });
}

#[test]
fn a_float_that_does_not_fit_beside_the_line_it_is_met_on_goes_under_the_line() {
    on_page(|| {
        // Electron (review-obs q1): 100 wide, text 80.6 of it on one line, a 60 wide float
        // after: the text stays at y = 0 and the float is under the line, at the right.
        let page = page(
            "<div style=\"width:100px\"><span id=t>abcdefghijklmnopq</span><span id=h style=\"float:right;width:60px;height:10px\"></span></div>
             <div style=\"width:60px;margin-top:30px\">aaa bbb ccc ddd eee fff<span id=k style=\"float:right;width:10px;height:10px\"></span></div>",
        );
        page.expect_rects(&[("h", [40., 10., 60., 10.])]);
        // Electron (q3): after two lines the float is at the top of the last one, which is at
        // y = 50 here (the block is at 40), at the right. Here it is under the run, at 60 (a
        // known gap).
        let k = page.rect("k");
        assert!(
            (k[0] - 50.).abs() < 0.02 && (k[1] - 60.).abs() < 0.02,
            "{k:?}"
        );
    });
}

#[test]
fn a_point_over_the_text_of_a_pseudo_element_is_a_text_position_of_the_real_text() {
    on_page(|| {
        // Electron (review-obs q4): over an inline-block `::before`'s text, offset 0 of the
        // element's text; over a block `::after`'s text, the end of the text before it.
        let page = page(
            "<style>#a::before{content:'PSEUDO';display:inline-block}
             #b::after{content:'AFTERTEXT';display:block}</style>
             <div id=a>real</div><div id=b>block</div>",
        );
        let dom = page.document.dom();
        let parent_of = |node| dom.parent(node);
        let (over_before, over_after) = (
            page.engine.text_position_at(10., 5.),
            page.engine.text_position_at(10., 25.),
        );
        let (node, offset) = over_before.expect("a position over the inline-block");
        assert_eq!((parent_of(node), offset), (Some(page.node("a")), 0));
        let (node, offset) = over_after.expect("a position over the block");
        assert_eq!((parent_of(node), offset), (Some(page.node("b")), 5));
    });
}

#[test]
fn the_controls_that_have_pseudo_element_boxes_are_the_ones_electron_gives_them() {
    on_page(|| {
        // Electron 39.8.10 (review-obs q6): a black `::before` box was drawn at each of these.
        // Yes: progress, meter, radio, checkbox, range, button. No: select, textarea, text.
        let page = page(
            "<style>.x{display:inline-block;width:40px;height:16px}
             .x::before{content:'';position:absolute;width:5px;height:5px;background:#000}
             .x::after{content:'';position:absolute;width:5px;height:5px;background:#000}</style>
             <progress class=x id=progress></progress><meter class=x id=meter value=0.5></meter>
             <select class=x id=select><option>a</option></select><textarea class=x id=textarea></textarea>
             <input class=x type=radio id=radio><input class=x type=range id=range>
             <input class=x type=text id=text><input class=x type=checkbox id=checkbox
             style=\"appearance:none\"><button class=x id=button>b</button>",
        );
        for (id, yes) in [
            ("progress", true),
            ("meter", true),
            ("select", false),
            ("textarea", false),
            ("radio", true),
            ("range", true),
            ("text", false),
            ("checkbox", true),
            ("button", true),
        ] {
            for part in [PseudoElement::Before, PseudoElement::After] {
                assert_eq!(
                    rect_of(&page, id, part).is_some(),
                    yes,
                    "{id} {part:?} has a box"
                );
            }
        }
    });
}
