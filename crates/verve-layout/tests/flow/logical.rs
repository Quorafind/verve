//! Logical properties laid out (P39): the fixture `tests/electron/apps/logical` is laid out at
//! 800 by 600, and each box's border box is the rectangle Electron 39.8.10 answered for it
//! (`getBoundingClientRect` in `logical.json`, the window being 560 by 800 there: every cell is
//! absolutely placed, so the viewport does not move them). Left cell `uN-L` is left to right,
//! `uN-R` right to left, by the `dir` attribute on even rows and by `direction` on odd ones.
//!
//! Not compared, and why:
//! - `u10-R` (inline-blocks on a line right to left: where they stand is the inline layout's
//!   work, which the fixture's JSON has not been compared with) and rows 17 and 23 (text, which
//!   needs the real font's metrics);
//! - `u13-R`, and the x and width of `b1` and `b2` in `u19-R`: over-constrained boxes in a
//!   right-to-left context (`left` and `right`
//!   both set with a width; a fixed-width block with both margins fixed), where Chromium drops
//!   the start side and the layout engine drops the right one. That is the layout engine's
//!   direction support, not the mapping of properties;
//! - `u20` (`float: left; float: bogus`): see `an_unknown_float_value_floats_left_for_now`.

use crate::common::{Laid, lay_out, on_page};

/// Every id in a cell is made unique by its cell's: `u3-L.a`. The fixture reuses an id inside
/// a cell (`a` in a blockquote and in a dd; `li` in two lists), so the second of a name takes a
/// `2`: `u21-L.a2`.
const RENAME: &str = "document.querySelectorAll('.c').forEach((cell) => {
    const seen = new Set();
    cell.querySelectorAll('[id]').forEach((e) => {
        const name = seen.has(e.id) ? e.id + '2' : e.id;
        seen.add(e.id);
        e.id = cell.id + '.' + name;
    });
});";

fn fixture() -> Laid {
    lay_out(
        include_str!("../../../../tests/electron/apps/logical/index.html"),
        RENAME,
    )
}

/// (cell.id, [x, y, width, height]) as Electron laid them out.
const CHROMIUM: &[(&str, [f32; 4])] = &[
    ("u0-L.a", [34., 13., 232., 12.]),
    ("u0-R.a", [294., 13., 232., 12.]),
    ("u1-L.a", [4., 37., 272., 21.]),
    ("u1-L.b", [44., 46., 222., 12.]),
    ("u1-R.a", [284., 37., 272., 21.]),
    ("u1-R.b", [294., 46., 222., 12.]),
    ("u2-L.a", [4., 70., 272., 30.]),
    ("u2-L.b", [4., 79., 272., 12.]),
    ("u2-R.a", [284., 70., 272., 30.]),
    ("u2-R.b", [284., 79., 272., 12.]),
    ("u3-L.a", [24., 112., 222., 12.]),
    ("u3-R.a", [314., 112., 222., 12.]),
    ("u4-L.a", [10., 140., 96., 20.]),
    ("u4-L.b", [124., 146., 32., 10.]),
    ("u4-R.a", [454., 140., 96., 20.]),
    ("u4-R.b", [404., 146., 32., 10.]),
    ("u5-L.a", [44., 174., 212., 17.]),
    ("u5-L.b", [4., 169., 20., 6.]),
    ("u5-R.a", [324., 174., 212., 17.]),
    ("u5-R.b", [284., 169., 20., 6.]),
    ("u6-L.a", [4., 208., 272., 18.]),
    ("u6-R.a", [284., 208., 272., 18.]),
    ("u7-L.a", [4., 237., 272., 18.]),
    ("u7-R.a", [284., 237., 272., 18.]),
    ("u8-L.a", [4., 272., 272., 17.]),
    ("u8-R.a", [284., 272., 272., 17.]),
    ("u9-L.ss", [4., 301., 50., 30.]),
    ("u9-L.se", [64., 301., 50., 30.]),
    ("u9-L.es", [124., 301., 50., 30.]),
    ("u9-L.ee", [184., 301., 50., 30.]),
    ("u9-R.ss", [284., 301., 50., 30.]),
    ("u9-R.se", [344., 301., 50., 30.]),
    ("u9-R.es", [404., 301., 50., 30.]),
    ("u9-R.ee", [464., 301., 50., 30.]),
    // `font-size: 0` and no spaces between the inline-blocks: no font is in play. These are the
    // fixture's only check of `inline-size`, `block-size` and their `min-`/`max-`.
    ("u10-L.a", [4., 334., 70., 20.]),
    ("u10-L.b", [80., 334., 100., 24.]),
    ("u10-L.c", [186., 334., 40., 12.]),
    ("u11-L.a", [14., 367., 257., 12.]),
    ("u11-L.b", [54., 379., 192., 12.]),
    ("u11-R.a", [314., 367., 237., 12.]),
    ("u11-R.b", [314., 379., 237., 12.]),
    ("u12-L.a", [4., 400., 134., 21.]),
    ("u12-L.a1", [15., 409., 119., 12.]),
    ("u12-L.b", [142., 400., 134., 21.]),
    ("u12-L.b1", [178., 409., 78., 12.]),
    ("u12-R.a", [284., 400., 134., 21.]),
    ("u12-R.a1", [294., 409., 104., 12.]),
    ("u12-R.b", [422., 400., 134., 21.]),
    ("u12-R.b1", [432., 409., 104., 12.]),
    ("u13-L.a", [14., 435., 20., 10.]),
    ("u13-L.b", [104., 449., 20., 10.]),
    ("u13-L.c", [246., 435., 20., 10.]),
    ("u13-L.d", [156., 449., 20., 10.]),
    ("u14-L.a", [9., 466., 237., 12.]),
    ("u14-L.b", [24., 478., 222., 12.]),
    ("u14-R.a", [304., 466., 247., 12.]),
    ("u14-R.b", [304., 478., 222., 12.]),
    ("u15-L.a", [4., 499., 272., 25.]),
    ("u15-L.b", [24., 504., 220., 10.]),
    ("u15-L.c", [15., 514., 201., 10.]),
    ("u15-R.a", [284., 499., 272., 25.]),
    ("u15-R.b", [316., 504., 220., 10.]),
    ("u15-R.c", [344., 514., 201., 10.]),
    ("u16-L.a", [34., 532., 242., 7.]),
    ("u16-L.w1", [4., 539., 272., 7.]),
    ("u16-L.b", [4., 539., 242., 7.]),
    ("u16-L.w2", [4., 546., 272., 7.]),
    ("u16-L.c", [34., 546., 242., 7.]),
    ("u16-L.d", [4., 553., 242., 7.]),
    ("u16-R.a", [284., 532., 242., 7.]),
    ("u16-R.w1", [284., 539., 272., 7.]),
    ("u16-R.b", [284., 539., 242., 7.]),
    ("u16-R.w2", [284., 546., 272., 7.]),
    ("u16-R.c", [314., 546., 242., 7.]),
    ("u16-R.d", [284., 553., 242., 7.]),
    ("u18-L.w", [4., 598., 272., 12.]),
    ("u18-L.a", [4., 598., 40., 12.]),
    ("u18-L.b", [236., 598., 40., 12.]),
    ("u18-L.c", [44., 598., 40., 12.]),
    ("u18-L.d", [196., 598., 40., 12.]),
    ("u18-R.w", [284., 598., 272., 12.]),
    ("u18-R.a", [516., 598., 40., 12.]),
    ("u18-R.b", [284., 598., 40., 12.]),
    ("u18-R.c", [476., 598., 40., 12.]),
    ("u18-R.d", [324., 598., 40., 12.]),
    ("u19-L.w", [4., 631., 272., 30.]),
    ("u19-L.f1", [4., 631., 50., 10.]),
    ("u19-L.b1", [4., 641., 40., 6.]),
    ("u19-L.f2", [226., 647., 50., 10.]),
    ("u19-L.b2", [4., 657., 40., 4.]),
    // The floats of the right-to-left cell do not depend on the over-constrained block; the
    // clears are compared by `clear_in_a_right_to_left_container` (their x and width do).
    ("u19-R.f1", [506., 631., 50., 10.]),
    ("u19-R.f2", [284., 647., 50., 10.]),
    ("u21-L.c1", [4., 697., 88., 28.]),
    ("u21-L.li", [44., 705., 48., 12.]),
    ("u21-L.c2", [96., 697., 88., 28.]),
    ("u21-L.bq", [136., 705., 8., 12.]),
    ("u21-L.a", [136., 705., 8., 12.]),
    ("u21-L.c3", [188., 697., 88., 28.]),
    ("u21-L.dd", [228., 705., 48., 12.]),
    ("u21-L.a2", [228., 705., 48., 12.]),
    ("u21-R.c1", [284., 697., 88., 28.]),
    ("u21-R.li", [284., 705., 48., 12.]),
    ("u21-R.c2", [376., 697., 88., 28.]),
    ("u21-R.bq", [416., 705., 8., 12.]),
    ("u21-R.a", [416., 705., 8., 12.]),
    ("u21-R.c3", [468., 697., 88., 28.]),
    ("u21-R.dd", [468., 705., 48., 12.]),
    ("u21-R.a2", [468., 705., 48., 12.]),
    ("u22-L.c1", [4., 730., 88., 28.]),
    ("u22-L.li", [44., 738., 48., 12.]),
    ("u22-L.c2", [96., 730., 88., 28.]),
    ("u22-L.li2", [136., 738., 48., 12.]),
    ("u22-L.c3", [188., 730., 88., 28.]),
    ("u22-L.fig", [228., 738., 8., 12.]),
    ("u22-L.a", [228., 738., 8., 12.]),
    ("u22-R.c1", [284., 730., 88., 28.]),
    ("u22-R.li", [284., 738., 48., 12.]),
    ("u22-R.c2", [376., 730., 88., 28.]),
    ("u22-R.li2", [376., 738., 48., 12.]),
    ("u22-R.c3", [468., 730., 88., 28.]),
    ("u22-R.fig", [508., 738., 8., 12.]),
    ("u22-R.a", [508., 738., 8., 12.]),
];

#[test]
fn the_fixture_is_laid_out_as_chromium_lays_it() {
    on_page(|| {
        let page = fixture();
        page.expect_rects(CHROMIUM);
    });
}

#[test]
fn unknown_float_values_are_dropped_like_chromium() {
    on_page(|| {
        // `float: left; float: bogus`, `float: right; float: bogus`, `float: inline-start; float:
        // bogus`: unknown `float` values are dropped at parse time, preserving the preceding
        // valid float declaration just as Chromium does (`u20-L.b` at [236, 664, 40, 12]).
        let page = fixture();
        page.expect_rects(&[
            ("u20-L.a", [4., 664., 40., 12.]),
            ("u20-L.b", [236., 664., 40., 12.]),
            ("u20-L.c", [44., 664., 40., 12.]),
            ("u20-R.a", [284., 664., 40., 12.]),
            ("u20-R.b", [516., 664., 40., 12.]),
            ("u20-R.c", [476., 664., 40., 12.]),
        ]);
    });
}

#[test]
fn clear_in_a_right_to_left_container_clears_by_its_inline_sides() {
    on_page(|| {
        // `u19-R`: the clears are compared by where they stand down the page, which is what the
        // mapping of `clear` decides (their x and width are the over-constrained part).
        let page = fixture();
        let b1 = page.rect("u19-R.b1");
        let b2 = page.rect("u19-R.b2");
        assert_eq!(
            (b1[1], b1[3]),
            (641., 6.),
            "b1 clears the inline-start float"
        );
        assert_eq!((b2[1], b2[3]), (657., 4.), "b2 clears the inline-end float");
    });
}

#[test]
fn float_and_clear_take_the_direction_of_the_containing_block() {
    on_page(|| {
        // Electron: an `ltr` box with `float: inline-start` inside an `rtl` container floats to
        // the right (x 320 in a container at 200 and 150 wide), and an `ltr` `clear:
        // inline-start` there clears a right float (y 220 below a float of 20).
        let page = lay_out(
            "<style>html, body { margin: 0 } .c { position: absolute; width: 150px; top: 200px }</style>
             <div class=c id=c1 dir=rtl style='left: 200px; display: flow-root'>
               <div id=f dir=ltr style='float: inline-start; width: 30px; height: 10px'></div></div>
             <div class=c id=c2 dir=rtl style='left: 400px'>
               <div style='float: right; width: 50px; height: 20px'></div>
               <div id=cl dir=ltr style='clear: inline-start; height: 5px'></div></div>
             <div class=c id=c3 dir=ltr style='left: 600px; display: flow-root'>
               <div id=g dir=rtl style='float: inline-start; width: 30px; height: 10px'></div></div>
             <div class=c id=c4 dir=rtl style='left: 0; display: flow-root'>
               <span id=wrapper dir=ltr></span>
               <div id=wrapped-float style='float: inline-start; width: 30px; height: 10px'></div>
               <div id=wrapped-clear style='clear: inline-start; height: 5px'></div></div>",
            "document.getElementById('wrapper').append(
                document.getElementById('wrapped-float'), document.getElementById('wrapped-clear'));",
        );
        page.expect_rects(&[
            ("c1", [200., 200., 150., 10.]),
            ("f", [320., 200., 30., 10.]),
            ("c2", [400., 200., 150., 25.]),
            ("cl", [400., 220., 150., 5.]),
            // The other way round: the float's own `rtl` does not count.
            ("g", [600., 200., 30., 10.]),
            ("c4", [0., 200., 150., 15.]),
            ("wrapped-float", [120., 200., 30., 10.]),
            ("wrapped-clear", [0., 210., 150., 5.]),
        ]);
    });
}
