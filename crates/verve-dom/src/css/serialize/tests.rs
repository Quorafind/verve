use super::*;

fn shown(property: &str, value: &str) -> String {
    specified(property, value).unwrap_or_else(|| value.to_owned())
}

#[test]
fn font_leaves_out_what_is_normal_and_puts_the_rest_in_order() {
    assert_eq!(
        shown("font", "normal medium/normal sans-serif"),
        "medium sans-serif"
    );
    assert_eq!(
        shown("font", "normal normal xx-large/1.2 cursive"),
        "xx-large / 1.2 cursive"
    );
    assert_eq!(
        shown("font", "normal normal small-caps italic xx-small cursive"),
        "italic small-caps xx-small cursive"
    );
    assert_eq!(
        shown("font", "normal normal bold oblique 10px/normal serif"),
        "oblique bold 10px serif"
    );
    assert_eq!(
        shown("font", "normal normal small-caps 20%/1.2 FB Armada"),
        "small-caps 20% / 1.2 FB Armada"
    );
    assert_eq!(
        shown(
            "font",
            "normal normal normal bold calc(30% - 40px)/calc(120% + 1.2em) serif"
        ),
        "bold calc(30% - 40px) / calc(120% + 1.2em) serif"
    );
    assert_eq!(shown("font", "Menu"), "menu");
}

#[test]
fn families_are_identifiers_when_they_can_be() {
    assert_eq!(shown("font-family", "Serif"), "serif");
    assert_eq!(shown("font-family", "System-UI"), "system-ui");
    assert_eq!(
        shown("font-family", "\"New Century Schoolbook\", serif"),
        "New Century Schoolbook, serif"
    );
    assert_eq!(
        shown("font-family", "'21st Century', fantasy"),
        "\"21st Century\", fantasy"
    );
    assert_eq!(shown("font-family", "\"serif\""), "\"serif\"");
}

#[test]
fn shorthands_say_what_they_set() {
    assert_eq!(shown("flex", "none"), "0 0 auto");
    assert_eq!(shown("flex", "1"), "1 1 0%");
    assert_eq!(shown("flex", "6px 4 5"), "4 5 6px");
    assert_eq!(shown("flex", "8 auto"), "8 1 auto");
    assert_eq!(shown("flex", "1 1 0"), "1 1 0px");
    assert_eq!(shown("white-space", "collapse"), "normal");
    assert_eq!(shown("white-space", "nowrap preserve"), "pre");
    assert_eq!(shown("white-space", "preserve-breaks"), "pre-line");
    assert_eq!(
        shown("white-space", "preserve-breaks nowrap"),
        "preserve-breaks nowrap"
    );
    assert_eq!(shown("text-wrap", "auto"), "wrap");
    assert_eq!(shown("text-wrap", "balance nowrap"), "nowrap balance");
    assert_eq!(shown("text-wrap", "wrap pretty"), "pretty");
    assert_eq!(shown("display", "block grid-lanes"), "grid-lanes");
    assert_eq!(shown("display", "grid-lanes inline"), "inline grid-lanes");
    assert_eq!(
        shown("display", "list-item flow-root"),
        "flow-root list-item"
    );
    assert_eq!(shown("display", "flow list-item"), "list-item");
    assert_eq!(shown("display", "inline flow-root"), "inline-block");
    assert_eq!(shown("display", "INLINE-BLOCK"), "inline-block");
    assert_eq!(shown("aspect-ratio", "16 auto"), "auto 16 / 1");
    assert_eq!(shown("aspect-ratio", "16/9"), "16 / 9");
}

#[test]
fn keywords_go_in_the_grammars_order() {
    assert_eq!(
        shown("font-synthesis", "small-caps style weight "),
        "weight style small-caps"
    );
    assert_eq!(
        shown("text-transform", "full-size-kana lowercase full-width"),
        "lowercase full-width full-size-kana"
    );
    assert_eq!(
        shown("text-indent", "each-line hanging calc(2em + 3ex)"),
        "calc(2em + 3ex) hanging each-line"
    );
    assert_eq!(
        shown("object-position", "bottom 10% right 20%"),
        "right 20% bottom 10%"
    );
    assert_eq!(shown("object-position", "top"), "center top");
    assert_eq!(shown("object-position", "10%"), "10% center");
    assert_eq!(shown("object-position", "center left"), "left center");
}

#[test]
fn lengths_and_math_are_written_as_computed_from_what_is_absolute() {
    assert_eq!(shown("width", "0"), "0px");
    assert_eq!(shown("margin", "0 AUTO"), "0px auto");
    assert_eq!(shown("margin-top", "clamp(1px, 2px, 3px)"), "calc(2px)");
    assert_eq!(
        shown("margin-top", "calc(clamp(10px, 35px /*foo*/, 30px))"),
        "calc(30px)"
    );
    assert_eq!(shown("left", "calc(50px + calc(40%))"), "calc(40% + 50px)");
    assert_eq!(shown("left", "calc(1em + 2px)"), "calc(1em + 2px)");
    assert_eq!(shown("width", "min(10px, 5%)"), "min(10px, 5%)");
}

#[test]
fn transforms_are_written_in_their_canonical_form() {
    assert_eq!(shown("transform", "scale(250%)"), "scale(2.5)");
    // Chromium 142 keeps the capital letter of `scaleX()` and `skewX()`.
    assert_eq!(shown("transform", "scalex(720%)"), "scaleX(7.2)");
    assert_eq!(
        shown("transform", "translate(10px,20px)"),
        "translate(10px, 20px)"
    );
    assert_eq!(
        shown("rotate", "400grad 100 200 300"),
        "100 200 300 400grad"
    );
    assert_eq!(shown("rotate", "-0.5 0 0 400grad"), "x -400grad");
    assert_eq!(shown("rotate", "400grad z"), "400grad");
    assert_eq!(shown("scale", "100% 200% 1"), "1 2");
    assert_eq!(shown("scale", "100 100"), "100");
    assert_eq!(shown("translate", "100px 0px"), "100px");
    assert_eq!(shown("translate", "1px 2px 0"), "1px 2px");
    assert_eq!(shown("translate", "0"), "0px");
}

#[test]
fn grid_lines_leave_out_what_would_be_filled_in() {
    assert_eq!(shown("grid-area", "auto / auto / auto / auto"), "auto");
    assert_eq!(shown("grid-area", "i 2 SpAn"), "span 2 i");
    assert_eq!(shown("grid-area", "span 1 i"), "span i");
    assert_eq!(shown("grid-area", "1 / auto / i / auto"), "1 / auto / i");
    assert_eq!(shown("grid-area", "auto / i / auto / i"), "auto / i");
    assert_eq!(shown("grid-row", "i / i"), "i");
    assert_eq!(shown("grid-row", "2 i / auto"), "2 i");
    assert_eq!(shown("grid-column-start", "+90"), "90");
    assert_eq!(shown("grid-column-start", "Z -44"), "-44 Z");
    assert_eq!(shown("grid-template", "none / none"), "none");
    assert_eq!(
        shown("grid-template", "[] 10px [] / [] auto []"),
        "10px / auto"
    );
    assert_eq!(
        shown("grid-template-columns", "repeat(1, [] 10px [])"),
        "repeat(1, 10px)"
    );
    assert_eq!(
        shown("grid-template-rows", "repeat(2, [a] 10px [] 20px [b])"),
        "repeat(2, [a] 10px 20px [b])"
    );
    assert_eq!(shown("grid-auto-rows", "auto /**/"), "auto");
    assert_eq!(shown("grid-auto-columns", "10px 20px"), "10px 20px");
    assert_eq!(shown("grid", "\"a\" [a] [b] \"b\""), "\"a\" [a b] \"b\"");
    assert_eq!(shown("grid", "\"a\" auto"), "\"a\"");
    assert_eq!(shown("grid", "\"a\" / 0"), "\"a\" / 0px");
}

#[test]
fn grid_tracks_simplify_mixed_calc_sums_divided_by_scalars() {
    assert_eq!(
        shown(
            "grid-template-columns",
            "6.25rem calc((100% - 6.25rem) / 1)"
        ),
        "6.25rem calc(100% - 6.25rem)"
    );
    assert_eq!(
        shown(
            "grid-template-columns",
            "6.25rem 60% calc((40% - 6.25rem) / 2) calc((40% - 6.25rem) / 2)"
        ),
        "6.25rem 60% calc(20% - 3.125rem) calc(20% - 3.125rem)"
    );
}

#[test]
fn animations_and_transitions_leave_out_their_defaults() {
    assert_eq!(
        shown("animation-range", "entry 0% exit 0%"),
        "entry exit 0%"
    );
    assert_eq!(
        shown("animation-range", "normal cover 100%"),
        "normal cover"
    );
    assert_eq!(shown("animation-range", "entry 0% exit 100%"), "entry exit");
    assert_eq!(shown("animation-range", "0% 100%"), "0%");
    assert_eq!(shown("animation-range", "100px normal"), "100px");
    assert_eq!(shown("animation-range-start", "cover 0%"), "cover");
    assert_eq!(shown("animation-range-end", "cover 100%"), "cover");
    assert_eq!(shown("animation-name", "NONE"), "none");
    assert_eq!(shown("animation-name", "\"something\""), "something");
    assert_eq!(
        shown("transition-timing-function", "step-start"),
        "steps(1, start)"
    );
    assert_eq!(
        shown("transition-timing-function", "steps(2, jump-end)"),
        "steps(2)"
    );
    assert_eq!(
        shown("transition", "1s -3s cubic-bezier(0, -2, 1, 3) top"),
        "top 1s cubic-bezier(0, -2, 1, 3) -3s"
    );
    assert_eq!(shown("transition", "all 1s"), "1s");
    assert_eq!(
        shown(
            "transition",
            "allow-discrete display, normal opacity, color"
        ),
        "display allow-discrete, opacity, color"
    );
    assert_eq!(
        shown(
            "font-feature-settings",
            "\"dlig\" 1, \"smcp\" on, \"liga\" off"
        ),
        "\"dlig\", \"smcp\", \"liga\" 0"
    );
    assert_eq!(shown("font-style", "oblique 0deg"), "normal");
    assert_eq!(shown("font-size-adjust", "ex-height 0.5"), "0.5");
}

#[test]
fn what_the_tests_keep_as_written_stays() {
    assert_eq!(shown("transform", "translateX(-4px)"), "translateX(-4px)");
    assert_eq!(shown("translate", "100px 0%"), "100px 0%");
    assert_eq!(
        shown("grid-template-rows", "subgrid [a] [b] [] [c]"),
        "subgrid [a] [b] [] [c]"
    );
    assert_eq!(shown("animation-name", "\"revert\""), "\"revert\"");
    assert_eq!(shown("font-family", "'revert-layer'"), "\"revert-layer\"");
}
