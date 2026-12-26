//! Values: what each colour notation comes to in sRGB, what `getComputedStyle` writes back, and
//! how `calc()` folds into pixels or a `calc()` the drawer resolves.

use crate::common::{Page, on_page, style, styled};
use verve_dom::Options;
use verve_dom::css::{color, color_with};

#[test]
fn filter_colors_reset_to_their_own_initial_values() {
    on_page(|| {
        let mut page = styled(
            "#parent { flood-color:red; stop-color:red; lighting-color:red }
             #reset { flood-color:initial; stop-color:unset; lighting-color:initial }
             #copy { flood-color:inherit; stop-color:inherit; lighting-color:inherit }",
            "<div id=parent><div id=reset></div><div id=copy></div></div>",
        );
        page.document.update();
        for (property, initial) in [
            ("flood-color", "rgb(0, 0, 0)"),
            ("stop-color", "rgb(0, 0, 0)"),
            ("lighting-color", "rgb(255, 255, 255)"),
        ] {
            assert_eq!(style(&mut page, "reset", property), initial, "{property}");
            assert_eq!(style(&mut page, "copy", property), "rgb(255, 0, 0)");
        }
    });
}

#[test]
fn scrollbar_properties_inherit_and_serialize_independently() {
    on_page(|| {
        let mut page = styled(
            "#parent { scrollbar-color: #ff0000 #00ff00; scrollbar-width: thin }
             #reset { scrollbar-color: initial }
             #current { color: rgb(1, 2, 3); scrollbar-color: currentcolor transparent }",
            "<div id=parent><div id=child></div><div id=reset></div><div id=current></div></div>",
        );
        page.document.update();
        assert_eq!(
            style(&mut page, "child", "scrollbar-color"),
            "rgb(255, 0, 0) rgb(0, 255, 0)"
        );
        assert_eq!(style(&mut page, "child", "scrollbar-width"), "auto");
        assert_eq!(style(&mut page, "reset", "scrollbar-color"), "auto");
        assert_eq!(
            style(&mut page, "current", "scrollbar-color"),
            "rgb(1, 2, 3) rgba(0, 0, 0, 0)"
        );
        assert_eq!(
            page.eval("let s = document.getElementById('child').style; s.scrollbarColor = '#FF0000 #00FF00'; s.scrollbarColor"),
            "rgb(255, 0, 0) rgb(0, 255, 0)"
        );
        assert_eq!(
            page.eval("s.scrollbarColor = 'currentcolor currentcolor'; s.scrollbarColor"),
            "currentcolor currentcolor"
        );
        assert_eq!(
            page.eval("s.scrollbarColor = 'red'; s.scrollbarColor"),
            "currentcolor currentcolor"
        );
    });
}

/// Asserts two colours are the same, channel by channel.
fn near(actual: [f32; 4], expected: [f32; 4]) {
    for (a, e) in actual.iter().zip(expected) {
        assert!((a - e).abs() < 0.01, "{actual:?} is not {expected:?}");
    }
}

#[test]
fn every_color_notation_comes_to_srgb() {
    // The notations there were, and the ones Tailwind v4 writes.
    near(color("#1e90ff").unwrap(), [0.118, 0.565, 1., 1.]);
    near(color("#0f08").unwrap(), [0., 1., 0., 0.533]);
    near(color("rgb(30 144 255)").unwrap(), [0.118, 0.565, 1., 1.]);
    near(color("rgba(0, 0, 0, 0.5)").unwrap(), [0., 0., 0., 0.5]);
    near(color("hsl(210 100% 56%)").unwrap(), [0.12, 0.56, 1., 1.]);
    near(color("hsl(120 100% 25%)").unwrap(), [0., 0.5, 0., 1.]);
    near(color("rebeccapurple").unwrap(), [0.4, 0.2, 0.6, 1.]);
    near(color("transparent").unwrap(), [0., 0., 0., 0.]);
    near(color("hwb(120 0% 0%)").unwrap(), [0., 1., 0., 1.]);
    near(color("hwb(0 50% 50%)").unwrap(), [0.5, 0.5, 0.5, 1.]);
    near(
        color("oklch(0.62796 0.25768 29.234)").unwrap(),
        [1., 0., 0., 1.],
    );
    near(
        color("oklch(62.8% 0.2577 29.23)").unwrap(),
        [1., 0., 0., 1.],
    );
    near(
        color("oklab(0.6279 0.2249 0.1258)").unwrap(),
        [1., 0., 0., 1.],
    );
    // `lab()` and `lch()` are D50: red is not the same numbers as in D65.
    near(color("lab(54.29 80.8 69.89)").unwrap(), [1., 0., 0., 1.]);
    near(color("lch(54.29 106.83 40.85)").unwrap(), [1., 0., 0., 1.]);
    near(color("color(srgb 0 1 0)").unwrap(), [0., 1., 0., 1.]);
    near(color("oklch(1 0 0)").unwrap(), [1., 1., 1., 1.]);
    near(color("oklch(0 0 0)").unwrap(), [0., 0., 0., 1.]);
    // A grey has no hue and equal channels in every space.
    let grey = color("oklch(0.7 0 0)").unwrap();
    assert!((grey[0] - grey[1]).abs() < 0.01 && (grey[1] - grey[2]).abs() < 0.01);
    // Out-of-gamut channels are clipped, as a display does.
    let clipped = color("oklch(0.7 0.4 150)").unwrap();
    assert!(
        clipped.iter().all(|c| (0. ..=1.).contains(c)),
        "{clipped:?}"
    );
    assert_eq!(color("not-a-color"), None);
    assert_eq!(color("rgb(1 2)"), None);
}

#[test]
fn rgb_takes_percentages_for_its_channels() {
    // A percentage is of 255, not a number to be read as zero.
    near(color("rgb(50% 0% 0%)").unwrap(), [0.5, 0., 0., 1.]);
    near(color("rgb(100%, 50%, 0%)").unwrap(), [1., 0.5, 0., 1.]);
    near(color("rgb(0% 0% 100% / 25%)").unwrap(), [0., 0., 1., 0.25]);
}

#[test]
fn hsl_and_hwb_take_bare_numbers_and_chroma_takes_percentages() {
    // `hsl(120 100 50)` is green: the numbers are percentages without the sign.
    near(color("hsl(120 100 50)").unwrap(), [0., 1., 0., 1.]);
    near(color("hsl(120, 100, 25)").unwrap(), [0., 0.5, 0., 1.]);
    near(color("hwb(120 0 0)").unwrap(), [0., 1., 0., 1.]);
    near(color("hwb(0 50 50)").unwrap(), [0.5, 0.5, 0.5, 1.]);
    // 100% of a chroma or an axis is 0.4 in oklab and oklch, 150 in lch and 125 in lab.
    near(
        color("oklch(70% 50% 30)").unwrap(),
        color("oklch(0.7 0.2 30)").unwrap(),
    );
    near(
        color("oklab(70% 50% -50%)").unwrap(),
        color("oklab(0.7 0.2 -0.2)").unwrap(),
    );
    near(
        color("lch(50% 40% 30)").unwrap(),
        color("lch(50 60 30)").unwrap(),
    );
    near(
        color("lab(50% 40% -40%)").unwrap(),
        color("lab(50 50 -50)").unwrap(),
    );
}

#[test]
fn hwb_is_a_legacy_form_and_computes_to_rgb() {
    on_page(|| {
        let mut page = styled(
            "#target { color: hwb(120 0% 0%); background-color: hwb(0 0% 0% / 0.5) }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "color"), "rgb(0, 255, 0)");
        assert_eq!(
            style(&mut page, "target", "background-color"),
            "rgba(255, 0, 0, 0.5)"
        );
    });
}

#[test]
fn ua_controls_use_the_same_colors_as_system_keywords() {
    on_page(|| {
        for scheme in ["light", "dark"] {
            let css = format!(
                "html {{ color-scheme: {scheme} }}
                 #button-ref {{ color: ButtonText; background-color: ButtonFace;
                    border: 1px solid ButtonBorder }}
                 #field-ref {{ color: FieldText; background-color: Field }}
                 #canvas-ref {{ color: CanvasText }}"
            );
            let mut page = styled(
                &css,
                r#"<button id="button"></button><input id="submit" type="submit">
                   <input id="reset" type="reset"><input id="picker" type="color">
                   <input id="field"><textarea id="area"></textarea>
                   <div id="button-ref"></div><div id="field-ref"></div>
                   <div id="canvas-ref"></div>"#,
            );
            assert_eq!(
                page.eval("getComputedStyle(document.documentElement).color"),
                style(&mut page, "canvas-ref", "color"),
                "{scheme}: canvas"
            );
            for id in ["button", "submit", "reset", "picker"] {
                for property in ["color", "background-color", "border-top-color"] {
                    assert_eq!(
                        style(&mut page, id, property),
                        style(&mut page, "button-ref", property),
                        "{scheme}: {id} {property}"
                    );
                }
            }
            for id in ["field", "area"] {
                for property in ["color", "background-color"] {
                    assert_eq!(
                        style(&mut page, id, property),
                        style(&mut page, "field-ref", property),
                        "{scheme}: {id} {property}"
                    );
                }
            }
        }
    });
}

#[test]
fn currentcolor_is_the_color_the_caller_gives() {
    near(color("currentcolor").unwrap(), [0., 0., 0., 1.]);
    near(
        color_with("currentcolor", [0.5, 0.25, 0.75, 1.]).unwrap(),
        [0.5, 0.25, 0.75, 1.],
    );
    near(
        color_with("color-mix(in srgb, currentcolor, white)", [0., 0., 0., 1.]).unwrap(),
        [0.5, 0.5, 0.5, 1.],
    );
}

#[test]
fn color_mixes_weigh_their_operands() {
    near(
        color("color-mix(in srgb, red, blue)").unwrap(),
        [0.5, 0., 0.5, 1.],
    );
    near(
        color("color-mix(in srgb, red 25%, blue)").unwrap(),
        [0.25, 0., 0.75, 1.],
    );
    near(
        color("color-mix(in srgb, blue, 25% red)").unwrap(),
        [0.25, 0., 0.75, 1.],
    );
    near(
        color("color-mix(in srgb, red 40%, blue 60%)").unwrap(),
        [0.4, 0., 0.6, 1.],
    );
    // Weights that add up to less than 100% leave the mix that much more transparent.
    near(
        color("color-mix(in srgb, red 30%, blue 30%)").unwrap(),
        [0.5, 0., 0.5, 0.6],
    );
    // In oklab the mix is not the midpoint of the channels but of what they look like: half
    // of white is a mid grey, a little dark.
    let grey = color("color-mix(in oklab, white, black)").unwrap();
    assert!(grey[0] > 0.35 && grey[0] < 0.45, "{grey:?}");
    assert!((grey[0] - grey[1]).abs() < 0.01 && (grey[1] - grey[2]).abs() < 0.01);
    // A hue mixes the short way round: red and blue meet at magenta, not through green.
    let magenta = color("color-mix(in hsl, red, blue)").unwrap();
    assert!(
        magenta[0] > 0.9 && magenta[2] > 0.9 && magenta[1] < 0.1,
        "{magenta:?}"
    );
}

#[test]
fn a_mix_with_transparent_keeps_the_color_and_loses_alpha() {
    // Tailwind v4's `bg-red-500/50`: the other half is transparent, which is no color at all.
    // Mixed premultiplied the color stays what it was, in every space — darkening it
    // would be mixing it with black.
    let red = color("oklch(63.7% 0.237 25.331)").unwrap();
    for space in ["oklab", "oklch", "srgb", "hsl"] {
        let mixed = color(&format!(
            "color-mix(in {space}, oklch(63.7% 0.237 25.331) 50%, transparent)"
        ))
        .unwrap();
        near(mixed, [red[0], red[1], red[2], 0.5]);
        let reversed = color(&format!(
            "color-mix(in {space}, transparent, oklch(63.7% 0.237 25.331) 50%)"
        ))
        .unwrap();
        near(reversed, [red[0], red[1], red[2], 0.5]);
    }
}

#[test]
fn a_mix_reads_operands_that_hold_commas() {
    near(
        color("color-mix(in srgb, rgb(255, 0, 0) 30%, rgb(0, 0, 255))").unwrap(),
        [0.3, 0., 0.7, 1.],
    );
    near(
        color("color-mix(in srgb, rgba(255, 0, 0, 0.5), hsl(240, 100%, 50%) 50%)").unwrap(),
        [0.333, 0., 0.667, 0.75],
    );
}

#[test]
fn relative_colors_name_the_channels_of_the_color_they_start_from() {
    // Naming every channel gives the same color again.
    near(
        color("oklch(from #1e90ff l c h)").unwrap(),
        color("#1e90ff").unwrap(),
    );
    near(
        color("rgb(from red r g b / 50%)").unwrap(),
        [1., 0., 0., 0.5],
    );
    near(color("hsl(from red h s l)").unwrap(), [1., 0., 0., 1.]);
    // Half the lightness of red keeps its hue.
    let dim = color("oklch(from red 0.5 c h)").unwrap();
    assert!(dim[0] > 0.7 && dim[0] < 0.95, "{dim:?}");
    // The color it starts from may hold parentheses of its own.
    near(
        color("rgb(from color-mix(in srgb, red, blue) r g b)").unwrap(),
        [0.5, 0., 0.5, 1.],
    );
}

#[test]
fn a_computed_color_is_rgb_unless_it_keeps_its_space() {
    on_page(|| {
        let mut page = styled(
            "#target {
               color: #112233;
               border-top-color: hsl(120 100% 25%);
               outline-color: rebeccapurple;
               background-color: oklch(63.7% 0.237 25.331);
               caret-color: rgba(0, 0, 0, 0.5);
               text-decoration-color: currentcolor;
               fill: transparent;
             }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "color"), "rgb(17, 34, 51)");
        assert_eq!(
            style(&mut page, "target", "border-top-color"),
            "rgb(0, 128, 0)"
        );
        assert_eq!(
            style(&mut page, "target", "outline-color"),
            "rgb(102, 51, 153)"
        );
        // A color of the newer spaces keeps its space, its lightness a number.
        assert_eq!(
            style(&mut page, "target", "background-color"),
            "oklch(0.637 0.237 25.331)"
        );
        assert_eq!(
            style(&mut page, "target", "caret-color"),
            "rgba(0, 0, 0, 0.5)"
        );
        assert_eq!(style(&mut page, "target", "fill"), "rgba(0, 0, 0, 0)");
        // `currentcolor` in another color property is the element's own color.
        assert_eq!(
            style(&mut page, "target", "text-decoration-color"),
            "rgb(17, 34, 51)"
        );
        assert_eq!(page.console(), "");
    });
}

#[test]
fn a_variable_holding_a_color_reads_as_one() {
    on_page(|| {
        let mut page = styled(
            ":root { --brand: oklch(63.7% 0.237 25.331); --legacy: #008000 }
             #target { color: var(--legacy); background-color: var(--brand) }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "color"), "rgb(0, 128, 0)");
        assert_eq!(
            style(&mut page, "target", "background-color"),
            "oklch(0.637 0.237 25.331)"
        );
        // The custom property itself keeps what it was given, as a browser's does.
        assert_eq!(
            style(&mut page, "target", "--brand"),
            "oklch(63.7% 0.237 25.331)"
        );
    });
}

#[test]
fn calc_folds_absolute_lengths_into_pixels() {
    on_page(|| {
        let mut page = styled(
            "#target {
               --step: 6px;
               padding-left: calc(2 * var(--step));
               margin-top: calc(1rem + 2px);
               height: min(10px, 2em);
               border-top-width: max(1px, 2px);
               letter-spacing: calc(0.5px * 3);
               z-index: calc(2 + 3);
               font-size: calc(1em + 2px);
               line-height: calc(1.5 * 2);
               margin: 0 calc(1px + 2px);
             }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "padding-left"), "12px");
        assert_eq!(style(&mut page, "target", "border-top-width"), "2px");
        assert_eq!(style(&mut page, "target", "letter-spacing"), "1.5px");
        assert_eq!(style(&mut page, "target", "z-index"), "5");
        // A font size is computed first: `1em` is the parent's 16.
        assert_eq!(style(&mut page, "target", "font-size"), "18px");
        // A unitless line height reads as the pixels it makes (Electron 39.8.10): 3 × 18px.
        assert_eq!(style(&mut page, "target", "line-height"), "54px");
        // A function in a shorthand is folded in the longhand it lands in.
        assert_eq!(style(&mut page, "target", "margin-right"), "3px");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn em_and_rem_are_measured_from_the_font_sizes_they_belong_to() {
    on_page(|| {
        let mut page = styled(
            "html { font-size: 20px }
             #target { font-size: 10px; margin-top: calc(1rem + 2px); height: calc(2em + 1rem) }
             #big { font-size: 1.5rem }
             #wide { font-size: calc(1rem + 100%) }",
            r#"<div id="target">t</div><div id="big"></div><div id="wide"></div>"#,
        );
        // `rem` is the root element's font size, `em` the element's own.
        assert_eq!(style(&mut page, "target", "margin-top"), "22px");
        assert_eq!(style(&mut page, "target", "height"), "40px");
        assert_eq!(style(&mut page, "big", "font-size"), "30px");
        // A percentage in a font size is of the parent's.
        assert_eq!(style(&mut page, "wide", "font-size"), "40px");
        // Changing the root's size changes what its descendants' `rem` come to.
        page.eval("document.documentElement.style.fontSize = '10px'");
        assert_eq!(style(&mut page, "target", "margin-top"), "12px");
    });
}

#[test]
fn non_negative_sizes_clamp_only_resolved_math() {
    on_page(|| {
        let mut page = styled(
            "#target {
                font-size: 40px;
                min-width: calc(10px - 0.5em);
                max-width: calc(10px - 0.5em);
                min-height: calc(10px - 0.5em);
                max-height: calc(10px - 0.5em);
                flex-basis: calc(10px - 0.5em);
                grid-auto-rows: 5px calc(10px - 0.5em);
                grid-auto-columns: minmax(calc(10px - 0.5em), 1fr);
                margin-top: calc(10px - 0.5em);
                padding-left: calc(50% - 30px);
             }",
            "<div id=target></div>",
        );
        for property in [
            "min-width",
            "max-width",
            "min-height",
            "max-height",
            "flex-basis",
        ] {
            assert_eq!(style(&mut page, "target", property), "0px", "{property}");
        }
        assert_eq!(style(&mut page, "target", "grid-auto-rows"), "5px 0px");
        assert_eq!(
            style(&mut page, "target", "grid-auto-columns"),
            "minmax(0px, 1fr)"
        );
        assert_eq!(style(&mut page, "target", "margin-top"), "-10px");
        assert_eq!(
            style(&mut page, "target", "padding-left"),
            "calc(50% - 30px)"
        );
        assert_eq!(
            page.eval("document.getElementById('target').style.minWidth = 'calc(10px - 20px)'; document.getElementById('target').style.minWidth"),
            "calc(-10px)"
        );
    });
}

#[test]
fn a_calc_with_a_percentage_keeps_it_for_the_drawer() {
    on_page(|| {
        let mut page = styled(
            "#target {
               width: calc(100% - 12px);
               height: calc((100% - 20px) / 2);
               max-width: calc(50% + 10px);
               top: calc(25%);
               left: min(50%, 10px);
             }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "width"), "calc(100% - 12px)");
        assert_eq!(style(&mut page, "target", "height"), "calc(50% - 10px)");
        assert_eq!(style(&mut page, "target", "max-width"), "calc(50% + 10px)");
        assert_eq!(style(&mut page, "target", "top"), "25%");
        // `min()` of a percentage and a length needs the layout, so it keeps its text.
        assert_eq!(style(&mut page, "target", "left"), "min(50%, 10px)");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn a_slash_is_not_division_outside_a_math_function() {
    on_page(|| {
        // `col-span-full` and `aspect-video`: two numbers and a slash are a line range and a
        // ratio, and stay what they were written as.
        let mut page = styled(
            "#target {
               grid-column: 1 / -1;
               grid-row: 2 / span 2;
               aspect-ratio: 16 / 9;
               font: 12px/1.5 serif;
             }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "grid-column"), "1 / -1");
        assert_eq!(style(&mut page, "target", "grid-row"), "2 / span 2");
        assert_eq!(style(&mut page, "target", "aspect-ratio"), "16 / 9");
        // The `/1.5` of the `font` shorthand is the line height; read, it is 1.5 × 12px.
        assert_eq!(style(&mut page, "target", "line-height"), "18px");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn clamp_prefers_its_minimum_when_the_bounds_cross() {
    on_page(|| {
        // CSS Values 4: `clamp(MIN, VAL, MAX)` is `max(MIN, min(VAL, MAX))`, so MIN wins.
        let mut page = styled(
            "#target {
               width: clamp(100px, 5px, 20px);
               height: clamp(10px, 50px, 20px);
               top: clamp(10px, 15px, 20px);
               left: clamp(10px, 5px, 20px);
             }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(style(&mut page, "target", "width"), "100px");
        assert_eq!(style(&mut page, "target", "height"), "20px");
        assert_eq!(style(&mut page, "target", "top"), "15px");
        assert_eq!(style(&mut page, "target", "left"), "10px");
    });
}

#[test]
fn durations_keep_their_unit_and_only_a_number_divides() {
    on_page(|| {
        let mut page = styled(
            "#target {
               transition-duration: calc(0.3s);
               transition-delay: calc(1s + 500ms);
               animation-duration: calc(300ms);
               width: calc(10px / 2px);
               height: calc(10px / 2);
               top: calc(10px / 0);
             }",
            r#"<div id="target">t</div>"#,
        );
        // Chrome: `0.3s` and `1.5s` — a time is written in seconds, as a duration is.
        assert_eq!(style(&mut page, "target", "transition-duration"), "0.3s");
        assert_eq!(style(&mut page, "target", "transition-delay"), "1.5s");
        assert_eq!(style(&mut page, "target", "animation-duration"), "0.3s");
        // A length over a length is not a valid `<length>` for `width` (dropped per CSS Values 4);
        // a division by zero is infinity, which clamps to the largest length.
        assert_eq!(style(&mut page, "target", "width"), "auto");
        assert_eq!(style(&mut page, "target", "height"), "5px");
        assert_eq!(style(&mut page, "target", "top"), "33554400px");
    });
}

#[test]
fn lengths_are_read_by_one_table_of_units() {
    use verve_dom::css::length;
    assert_eq!(length("1.5em", 10.), Some(15.));
    assert_eq!(length("2rem", 10.), Some(32.));
    assert_eq!(length("12pt", 10.), Some(16.));
    assert_eq!(length("0", 10.), Some(0.));
    assert_eq!(length("-3px", 10.), Some(-3.));
    assert_eq!(length("calc(1px + 2px)", 10.), Some(3.));
    // A percentage is of something, and arithmetic outside a function is not a length.
    assert_eq!(length("50%", 10.), None);
    assert_eq!(length("1 / -1", 10.), None);
    assert_eq!(length("16 / 9", 10.), None);
    assert_eq!(length("45deg", 10.), None);
}

#[test]
fn the_drawer_resolves_a_length_against_its_basis() {
    let env = verve_dom::Environment {
        width: 800.,
        height: 600.,
        ..verve_dom::Environment::default()
    };
    let calc = |text: &str| verve_dom::css::length_calc(text, 16., 16., &env);
    let half = calc("calc(50% - 10px)").unwrap();
    assert_eq!((half.px, half.percent), (-10., 50.));
    assert_eq!(calc("10vw").unwrap().px, 80.);
    assert_eq!(calc("5vh").unwrap().px, 30.);
    assert_eq!(calc("2em").unwrap().px, 32.);
    assert_eq!(calc("calc(1rem + 2px)").unwrap().px, 18.);
    assert_eq!(calc("50%").unwrap().percent, 50.);
    // Without an enclosing size container, container units fall back to the small viewport size.
    assert_eq!(calc("10cqw").unwrap().px, 80.);
    assert_eq!(calc("10cqh").unwrap().px, 60.);
    assert_eq!(calc("10cqmin").unwrap().px, 60.);
    assert_eq!(calc("10cqmax").unwrap().px, 80.);
    assert_eq!(calc("10bogus"), None);
    assert_eq!(calc("auto"), None);
}

#[test]
fn infinity_is_the_largest_length_and_makes_a_pill() {
    on_page(|| {
        // Tailwind v4's `rounded-full` is `calc(infinity * 1px)`: a radius so large the corners
        // meet. Chrome writes it `3.35544e+07px`; the value is the same.
        let mut page = styled(
            "#target {
               border-radius: calc(infinity * 1px);
               top: calc(-infinity * 1px);
               left: calc(NaN * 1px);
               width: calc(pi * 1px);
               height: calc(e * 10px);
               z-index: calc(1 + infinity);
             }",
            r#"<div id="target">t</div>"#,
        );
        assert_eq!(
            style(&mut page, "target", "border-top-left-radius"),
            "33554400px"
        );
        assert_eq!(style(&mut page, "target", "top"), "-33554400px");
        assert_eq!(style(&mut page, "target", "left"), "0px");
        assert_eq!(style(&mut page, "target", "width"), "3.142px");
        assert_eq!(style(&mut page, "target", "height"), "27.183px");
    });
}

#[test]
fn angles_are_read_with_the_same_units() {
    near(color("hsl(0.5turn 100% 50%)").unwrap(), [0., 1., 1., 1.]);
    near(color("hsl(200grad 100% 50%)").unwrap(), [0., 1., 1., 1.]);
    near(color("hwb(3.14159rad 0% 0%)").unwrap(), [0., 1., 1., 1.]);
}

#[test]
fn a_textarea_that_does_not_wrap_is_found_whatever_the_case_of_its_wrap_value() {
    on_page(|| {
        // Chromium reads `wrap` without regard to case: the user-agent rule matches `OFF` too.
        let mut page = styled(
            "",
            "<textarea id=a wrap=off></textarea><textarea id=b wrap=OFF></textarea><textarea id=c></textarea>",
        );
        assert_eq!(style(&mut page, "a", "white-space"), "pre");
        assert_eq!(style(&mut page, "b", "white-space"), "pre");
        assert_ne!(style(&mut page, "c", "white-space"), "pre");
    });
}

/// A colour's channels may be mathematical functions, `var()` inside them included: Obsidian's
/// accent colours are `hsl(calc(var(--accent-h) - 1), calc(var(--accent-s) * 1.01), …)`. The
/// expected values are what Electron 39.8.10 answers.
#[test]
fn a_colour_channel_may_be_a_calc() {
    on_page(|| {
        let mut page = styled(
            ":root { --accent-h: 258; --accent-s: 88%; --accent-l: 66%; }
             #a { background-color: hsl(calc(var(--accent-h) - 1), calc(var(--accent-s) * 1.01), calc(var(--accent-l) * 1.075)); }
             #b { background-color: hsl(calc(258 - 3), calc(88% * 1.02), calc(66% * 1.15)); }
             #c { background-color: rgb(calc(100 + 20), 10, 10); }
             #d { background-color: hsl(258 88% 66% / calc(0.25 * 2)); }",
            "<div id=a></div><div id=b></div><div id=c></div><div id=d></div>",
        );
        assert_eq!(
            style(&mut page, "a", "background-color"),
            "rgb(152, 115, 247)"
        );
        assert_eq!(
            style(&mut page, "b", "background-color"),
            "rgb(166, 138, 249)"
        );
        assert_eq!(
            style(&mut page, "c", "background-color"),
            "rgb(120, 10, 10)"
        );
        assert_eq!(
            style(&mut page, "d", "background-color"),
            "rgba(138, 92, 245, 0.5)"
        );
    });
}

#[test]
fn css_values_math_validation_embedded_calc_and_logical_position() {
    on_page(|| {
        let mut page = styled(
            "#a { width: calc(1e2px + 20px); height: round(0px); }
             #b { writing-mode: vertical-rl; object-position: x-start 10px y-end 20px; }
             #c { transform: rotate(min(90deg, 180deg)); }",
            "<div id=a></div><div id=b></div><div id=c></div>",
        );
        // Scientific notation inside `calc()` evaluates cleanly; single-argument `round(<length>)` is invalid.
        assert_eq!(style(&mut page, "a", "width"), "120px");
        assert_eq!(style(&mut page, "a", "height"), "auto");
        // CSS Values 5 `x-start` in `vertical-rl` maps to right (`100% - 10px`), `y-end` to bottom (`100% - 20px`).
        assert_eq!(
            style(&mut page, "b", "object-position"),
            "calc(100% - 10px) calc(100% - 20px)"
        );
        // Embedded math function inside `transform` simplifies cleanly.
        assert_eq!(style(&mut page, "c", "transform"), "rotate(90deg)");
    });
}

#[test]
fn round2_attr_palette_mix_selectors_text_transform_and_calc_size() {
    on_page(|| {
        let mut page = styled(
            r#"@keyframes grow { from { min-width: auto; } to { min-width: 100px; } }
               #attr_el { width: attr(data-w px, 42px); color: attr(data-c type(<color>), red); }
               #pal { font-palette: palette-mix(in oklab, --a 25%, --b); }
               #sel[data-k="AbC" i] { opacity: 0.5; }
               #sel[data-k="abc" s] { opacity: 0.9; }
               #kana { text-transform: full-size-kana; }
               #math { text-transform: math-auto; }
               #cs_ok { width: calc-size(auto, 10px + size / 2); min-width: calc-size(min-content, size * 2); }
               #cs_bad { max-width: calc-size(auto, size); height: calc(calc-size(auto, size)); }
               #anim { interpolate-size: allow-keywords; animation: grow 10s -5s linear; }"#,
            r#"<div id=attr_el data-w="88" data-c="rgb(10, 20, 30)"></div>
               <div id=pal></div>
               <div id=sel data-k="abc"></div>
               <div id=kana>ぁぃぅ</div>
               <div id=math>x</div>
               <div id=cs_ok></div>
               <div id=cs_bad></div>
               <div id=anim></div>"#,
        );
        // CSS Values 5 `attr()` typed substitution.
        assert_eq!(style(&mut page, "attr_el", "width"), "88px");
        assert_eq!(style(&mut page, "attr_el", "color"), "rgb(10, 20, 30)");
        // CSS Fonts 4 `palette-mix()` canonical serialization omits default `in oklab` and normalizes weights.
        assert_eq!(
            style(&mut page, "pal", "font-palette"),
            "palette-mix(--a 25%, --b 75%)"
        );
        // CSS Selectors 4 attribute case-sensitivity flags (`i` vs `s`).
        assert_eq!(style(&mut page, "sel", "opacity"), "0.9");
        // CSS Text 3/4 `full-size-kana` and `math-auto` via `innerText`.
        assert_eq!(
            page.eval("document.getElementById('kana').innerText"),
            "あいう"
        );
        assert_eq!(page.eval("document.getElementById('math').innerText"), "𝑥");
        // CSS Values 5 `calc-size()` canonicalization & grammar rejection.
        assert_eq!(
            style(&mut page, "cs_ok", "width"),
            "calc-size(auto, 10px + (0.5 * size))"
        );
        assert_eq!(
            style(&mut page, "cs_ok", "min-width"),
            "calc-size(min-content, 2 * size)"
        );
        assert_eq!(style(&mut page, "cs_bad", "max-width"), "none");
        assert_eq!(style(&mut page, "cs_bad", "height"), "auto");
        // `interpolate-size: allow-keywords` animates `auto` -> `100px` at 50% progress.
        assert_eq!(
            style(&mut page, "anim", "min-width"),
            "calc-size(auto, 50px + (0.5 * size))"
        );
    });
}

#[test]
fn inline_if_tests_choose_a_branch_and_cycles_invalidate() {
    on_page(|| {
        let mut page = styled(
            r#"
            #target { --x: 3; --p: if(style(--x: 3): one; else: two); --q: if(style(--x: 0): one; else: two); }
            #media { --m: if(media(min-width: 1px): wide; else: narrow);
                     background-color: if(supports(display: grid): rgb(1, 2, 3); else: rgb(4, 5, 6)); }
            #cycle { --x: 3; --p: if(style(--x: 3): var(--p); else: value); }
            #nested { --x: 3; --a: if(style(--x: 3): if(style(--x: 3): deep; else: shallow); else: no); }
            #none { color: rgb(255, 0, 0); color: if(style(--x: 0): blue); }
            "#,
            r#"<div id="target"></div><div id="media"></div><div id="cycle"></div>
               <div id="nested"></div><div id="none"></div>"#,
        );
        assert_eq!(style(&mut page, "target", "--p"), "one");
        assert_eq!(style(&mut page, "target", "--q"), "two");
        assert_eq!(style(&mut page, "media", "--m"), "wide");
        assert_eq!(
            style(&mut page, "media", "background-color"),
            "rgb(1, 2, 3)"
        );
        // A branch that reads the property being computed is a cycle: the property is invalid.
        assert_eq!(style(&mut page, "cycle", "--p"), "");
        assert_eq!(style(&mut page, "nested", "--a"), "deep");
        // No test holds and there is no `else`: the declaration is invalid at computed-value
        // time, and an inherited property falls back to what it inherits.
        assert_eq!(style(&mut page, "none", "color"), "rgb(0, 0, 0)");
    });
}

#[test]
fn an_if_that_asks_of_the_window_is_asked_again_when_it_changes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.head.innerHTML = '<style>#b { width: if(media(width < 600px): 1px; else: 2px); \
               height: if(media(prefers-color-scheme: dark): 3px; else: 4px) }</style>'; \
             document.body.innerHTML = '<div id=b></div>';",
        );
        let mut sizes = |width: f32, dark: bool| {
            page.document.set_viewport(&mut page.runtime, width, 700.);
            page.document.set_color_scheme(&mut page.runtime, dark);
            page.document.update();
            page.eval(
                "(s => s.width + ' ' + s.height)(getComputedStyle(document.getElementById('b')))",
            )
        };
        assert_eq!(sizes(1000., false), "2px 4px");
        assert_eq!(sizes(500., false), "1px 4px");
        assert_eq!(sizes(500., true), "1px 3px");
        assert_eq!(sizes(1000., false), "2px 4px");
    });
}

#[test]
fn sibling_index_and_sibling_count_compute_and_invalidate_on_dom_mutations() {
    on_page(|| {
        let mut page = styled(
            r#"
            .item {
                order: sibling-index();
                z-index: sibling-count();
                width: calc(sibling-index() * 10px);
                height: calc(sibling-count() * 20px);
            }
            "#,
            r#"<div id="list"><div id="a" class="item"></div><div id="b" class="item"></div><div id="c" class="item"></div></div>"#,
        );
        assert_eq!(style(&mut page, "a", "order"), "1");
        assert_eq!(style(&mut page, "b", "order"), "2");
        assert_eq!(style(&mut page, "c", "order"), "3");
        assert_eq!(style(&mut page, "a", "width"), "10px");
        assert_eq!(style(&mut page, "b", "width"), "20px");
        assert_eq!(style(&mut page, "c", "width"), "30px");
        assert_eq!(style(&mut page, "a", "z-index"), "3");
        assert_eq!(style(&mut page, "a", "height"), "60px");

        // Append a 4th item at the end: earlier siblings must update `sibling-count()`.
        page.eval(
            "const d = document.createElement('div'); d.id = 'd'; d.className = 'item'; \
             document.getElementById('list').appendChild(d);",
        );
        page.document.update();
        assert_eq!(style(&mut page, "a", "z-index"), "4");
        assert_eq!(style(&mut page, "a", "height"), "80px");
        assert_eq!(style(&mut page, "d", "order"), "4");
        assert_eq!(style(&mut page, "d", "width"), "40px");

        // Remove the first item: remaining siblings shift indices and decrement count.
        page.eval("document.getElementById('a').remove();");
        page.document.update();
        assert_eq!(style(&mut page, "b", "order"), "1");
        assert_eq!(style(&mut page, "b", "width"), "10px");
        assert_eq!(style(&mut page, "c", "order"), "2");
        assert_eq!(style(&mut page, "d", "order"), "3");
        assert_eq!(style(&mut page, "d", "z-index"), "3");
    });
}

#[test]
fn calc_typed_arithmetic_and_math_serialization_and_folding() {
    on_page(|| {
        let mut page = styled(
            r#"
            #typed {
                width: calc(10px * 20px / 5px);
                height: calc(10px / 2s * 4s);
                z-index: calc(10px / 2px);
                margin-top: calc(10px * 10px);
                padding-left: round(up, 10px, 3px);
                padding-right: mod(-10px, 3px);
                padding-top: rem(-10px, 3px);
                padding-bottom: abs(-7px);
                opacity: calc(sign(-10px) + 1.5);
                flex-grow: calc(pow(2, 3) + sin(90deg) + cos(0deg) + tan(45deg));
            }
            "#,
            r#"<div id="typed"></div>"#,
        );
        assert_eq!(style(&mut page, "typed", "width"), "40px");
        assert_eq!(style(&mut page, "typed", "height"), "20px");
        assert_eq!(style(&mut page, "typed", "z-index"), "5");
        // Unresolved `px^2` is rejected by grammar and remains initial `0px`.
        assert_eq!(style(&mut page, "typed", "margin-top"), "0px");
        assert_eq!(style(&mut page, "typed", "padding-left"), "12px");
        assert_eq!(style(&mut page, "typed", "padding-right"), "2px");
        assert_eq!(style(&mut page, "typed", "padding-top"), "0px");
        assert_eq!(style(&mut page, "typed", "padding-bottom"), "7px");
        assert_eq!(style(&mut page, "typed", "opacity"), "0.5");
        assert_eq!(style(&mut page, "typed", "flex-grow"), "11");

        // Specified-value serialization of math functions and relative unit simplification.
        assert_eq!(
            page.eval(
                "const d = document.createElement('div'); \
                 d.style.width = 'calc(2em + 3em)'; \
                 const a = d.style.width; \
                 d.style.width = 'calc(10em / 2)'; \
                 const b = d.style.width; \
                 d.style.width = 'round(nearest, 1em, calc(1px + 2px))'; \
                 const c = d.style.width; \
                 d.style.width = 'round(up, 10px, 3px)'; \
                 const e = d.style.width; \
                 [a, b, c, e].join('|')"
            ),
            "calc(5em)|calc(5em)|round(1em, 3px)|calc(12px)"
        );
    });
}

#[test]
fn inline_if_cycles_keywords_and_registered_property_comparisons() {
    on_page(|| {
        let mut page = styled(
            r#"
            @property --len {
                syntax: "<length>";
                inherits: false;
                initial-value: 16px;
            }
            @property --col {
                syntax: "<color>";
                inherits: true;
                initial-value: rgb(255, 0, 0);
            }
            @property --cnt {
                syntax: "<integer>";
                inherits: true;
                initial-value: 3;
            }
            #self_cycle {
                --x: if(style(--x: 1): 2; else: 3);
            }
            #mutual_cycle {
                --a: if(style(--b: 1): 2; else: 3);
                --b: if(style(--a: 3): 1; else: 0);
            }
            #untaken_ok {
                --flag: 0;
                --v: if(style(--flag: 1): var(--v); else: safe);
            }
            #parent {
                --p: 10px;
                --len: 32px;
                --col: #ff0000;
                --cnt: 3;
            }
            #child_same {
                --inherit_ok: if(style(--p: inherit): yes; else: no);
                --unset_inh: if(style(--p: unset): yes; else: no);
                --len_init: if(style(--len: initial): yes; else: no);
                --len_unset: if(style(--len: unset): yes; else: no);
                --len_em: if(style(--len: 1em): yes; else: no);
                --len_bad: if(style(--len: red): yes; else: no);
                --col_eq: if(style(--col: red): yes; else: no);
                --col_bad: if(style(--col: 16px): yes; else: no);
                --cnt_calc: if(style(--cnt: calc(1 + 2)): yes; else: no);
            }
            #child_diff {
                --p: 20px;
                --len: 32px;
                --inherit_diff: if(style(--p: inherit): yes; else: no);
                --len_inh: if(style(--len: inherit): yes; else: no);
            }
            "#,
            r#"<div id="self_cycle"></div>
               <div id="mutual_cycle"></div>
               <div id="untaken_ok"></div>
               <div id="parent">
                 <div id="child_same"></div>
                 <div id="child_diff"></div>
               </div>"#,
        );
        // Cycles inside `if()` conditions invalidate rather than falling through to `else`.
        assert_eq!(style(&mut page, "self_cycle", "--x"), "");
        assert_eq!(style(&mut page, "mutual_cycle", "--a"), "");
        assert_eq!(style(&mut page, "mutual_cycle", "--b"), "");
        assert_eq!(style(&mut page, "untaken_ok", "--v"), "safe");

        // `inherit` / `unset` / `initial` and `@property` typed comparisons.
        assert_eq!(style(&mut page, "child_same", "--inherit_ok"), "yes");
        assert_eq!(style(&mut page, "child_same", "--unset_inh"), "yes");
        assert_eq!(style(&mut page, "child_same", "--len_init"), "yes");
        assert_eq!(style(&mut page, "child_same", "--len_unset"), "yes");
        assert_eq!(style(&mut page, "child_same", "--len_em"), "yes");
        assert_eq!(style(&mut page, "child_same", "--len_bad"), "no");
        assert_eq!(style(&mut page, "child_same", "--col_eq"), "yes");
        assert_eq!(style(&mut page, "child_same", "--col_bad"), "no");
        assert_eq!(style(&mut page, "child_same", "--cnt_calc"), "yes");
        assert_eq!(style(&mut page, "child_diff", "--inherit_diff"), "no");
        assert_eq!(style(&mut page, "child_diff", "--len_inh"), "yes");
    });
}

#[test]
fn forced_scrollbars_reduce_only_their_document_viewport() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (1000., 600.),
            ..Options::default()
        });
        page.eval(
            r#"
            document.documentElement.style.cssText = 'overflow-y:scroll;padding-left:10vw';
            document.body.innerHTML = '<div id="outer" style="width:100vw;height:100vh"></div><iframe style="width:200px;height:100px"></iframe>';
            const frame = document.querySelector('iframe');
            const doc = frame.contentDocument;
            doc.documentElement.style.overflow = 'scroll';
            doc.body.innerHTML = '<div style="width:100vw;height:100vh"></div>';
            const size = () => {
                const css = frame.contentWindow.getComputedStyle(doc.querySelector('div'));
                return css.width + ',' + css.height;
            };
            "#,
        );
        page.document.update();
        assert_eq!(page.eval("size()"), "200px,100px");
        assert_eq!(style(&mut page, "outer", "width"), "1000px");
        assert_eq!(
            page.eval("getComputedStyle(document.documentElement).paddingLeft"),
            "100px"
        );

        page.eval(
            "document.documentElement.style.scrollbarWidth = 'auto'; \
             doc.documentElement.style.scrollbarWidth = 'auto';",
        );
        page.document.update();
        assert_eq!(page.eval("size()"), "185px,85px");
        assert_eq!(style(&mut page, "outer", "width"), "985px");
        assert_eq!(style(&mut page, "outer", "height"), "600px");
        assert_eq!(
            page.eval("getComputedStyle(document.documentElement).paddingLeft"),
            "98.5px"
        );
        page.eval("doc.documentElement.style.scrollbarWidth = 'none'");
        assert_eq!(page.eval("size()"), "200px,100px");
    });
}

#[test]
fn viewport_units_vertical_vi_vb_and_scrollbar_gutter() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (1000., 600.),
            ..Options::default()
        });
        page.eval(
            "document.head.innerHTML = '<style>#box { width: 10vi; height: 10vb; left: 100vw; }</style>'; \
             document.body.innerHTML = '<div id=box></div>';",
        );
        page.document.update();
        assert_eq!(style(&mut page, "box", "width"), "100px");
        assert_eq!(style(&mut page, "box", "height"), "60px");
        assert_eq!(style(&mut page, "box", "left"), "1000px");

        // Vertical root writing-mode swaps `vi` (height) and `vb` (width).
        page.eval("document.documentElement.style.writingMode = 'vertical-rl';");
        page.document.update();
        assert_eq!(style(&mut page, "box", "width"), "60px");
        assert_eq!(style(&mut page, "box", "height"), "100px");

        page.eval(
            "document.documentElement.style.writingMode = 'horizontal-tb'; \
             document.documentElement.style.scrollbarGutter = 'stable';",
        );
        page.document.update();
        assert_eq!(style(&mut page, "box", "left"), "1000px");
        assert_eq!(style(&mut page, "box", "width"), "100px");

        page.eval(
            "document.documentElement.style.scrollbarWidth = 'auto'; \
             document.documentElement.style.overflow = 'clip';",
        );
        page.document.update();
        assert_eq!(style(&mut page, "box", "left"), "985px");

        page.eval("document.documentElement.style.scrollbarGutter = 'stable both-edges';");
        page.document.update();
        assert_eq!(style(&mut page, "box", "left"), "970px");

        page.eval("document.documentElement.style.scrollbarWidth = 'thin';");
        page.document.update();
        assert_eq!(style(&mut page, "box", "left"), "984px");

        page.eval("document.documentElement.style.scrollbarWidth = 'none';");
        page.document.update();
        assert_eq!(style(&mut page, "box", "left"), "1000px");
    });
}

#[test]
fn scope_boundaries_reject_invalid_branches_and_pseudo_elements() {
    on_page(|| {
        let mut page = styled(
            "@scope (.root) to (> .stop) { .item { color: red } }
             @scope (.root,) { .item { color: green } }
             @scope (.root, div::before) { .item { color: blue } }
             @scope (.root) to (::part(label)) { .item { color: purple } }
             @scope () {} @scope (.root) to () {} @scope (.root, <>) {}",
            "<div class=root><span id=target class=item></span></div>",
        );
        assert_eq!(style(&mut page, "target", "color"), "rgb(255, 0, 0)");
        assert_eq!(page.eval("document.styleSheets[0].cssRules.length"), "1");
    });
}

#[test]
fn at_scope_nesting_limit_ampersand_and_shadow_dom_encapsulation() {
    on_page(|| {
        let mut page = styled(
            r#"
            @scope (.outer) {
                @scope (& > .inner) to (& > .stop) {
                    & { border-top-style: solid; border-top-width: 2px; }
                    > p { color: rgb(0, 128, 0); }
                }
            }
            @scope (.donut) to (.hole) {
                p { margin-left: 5px; }
            }
            @scope (.card) to (&.skip) {
                p { padding-top: 7px; }
            }
            @scope (.shadow-leak) {
                .probe { color: rgb(255, 0, 0); }
            }
            "#,
            r#"
            <div class="outer">
              <div id="in_inner" class="inner">
                <p id="in_p"></p>
                <div class="stop"><p id="stopped_p"></p></div>
              </div>
            </div>
            <div id="stray_inner" class="inner"><p id="stray_p"></p></div>
            <div class="donut"><p id="d_outer"></p><div class="hole"><p id="d_inner"></p><div class="donut"><p id="d_reentered"></p></div></div></div>
            <div class="card"><p id="card_ok"></p></div>
            <div class="card skip"><p id="card_skip"></p></div>
            <div id="host" class="shadow-leak"></div>
            "#,
        );
        // Nested `@scope (& > .inner) to (& > .stop)` with `&` and leading `>`.
        assert_eq!(style(&mut page, "in_inner", "border-top-width"), "2px");
        assert_eq!(style(&mut page, "in_p", "color"), "rgb(0, 128, 0)");
        assert_eq!(style(&mut page, "stopped_p", "color"), "rgb(0, 0, 0)");
        assert_eq!(style(&mut page, "stray_p", "color"), "rgb(0, 0, 0)");
        // Donut `@scope (.donut) to (.hole)` styles `.donut`, excludes `.hole`, and re-enters on nested `.donut`.
        assert_eq!(style(&mut page, "d_outer", "margin-left"), "5px");
        assert_eq!(style(&mut page, "d_inner", "margin-left"), "0px");
        assert_eq!(style(&mut page, "d_reentered", "margin-left"), "5px");
        // Explicit `&` in `<scope-end>` (`to (&.skip)`) excludes the root itself when matching.
        assert_eq!(style(&mut page, "card_ok", "padding-top"), "7px");
        assert_eq!(style(&mut page, "card_skip", "padding-top"), "0px");

        // Shadow DOM encapsulation: outer `@scope (.shadow-leak)` must not match inside shadow
        // tree, and implicit `@scope` inside ShadowRoot scopes strictly to the shadow tree.
        page.eval(
            "const sr = document.getElementById('host').attachShadow({ mode: 'open' }); \
             sr.innerHTML = '<style>@scope { .probe { padding-left: 9px; } }</style><div id=sp class=probe></div>';",
        );
        page.document.update();
        assert_eq!(
            page.eval(
                "const s = getComputedStyle(document.getElementById('host').shadowRoot.getElementById('sp')); \
                 s.color + '|' + s.paddingLeft"
            ),
            "rgb(0, 0, 0)|9px"
        );
    });
}

#[test]
fn at_container_style_reuses_typed_and_range_comparison_engine() {
    on_page(|| {
        let mut page = styled(
            r#"
            @property --gap {
                syntax: "<length>";
                inherits: true;
                initial-value: 16px;
            }
            #outer { --p: 20px; container-name: box; --size: 150px; --col: rgb(255, 0, 0); --gap: 1em; --n: 5; }
            #inner { container-name: sub; --p: 20px; --size: 50px; }
            @container box style(--size > 100px) and style(--col: red) and style(--gap: 16px) {
                #t1 { width: 11px; }
            }
            @container box style(100px < --size <= 200px) and style(--n: calc(2 + 3)) {
                #t2 { width: 22px; }
            }
            @container sub style(--p: inherit) and style(--size < 100px) {
                #t3 { width: 33px; }
            }
            @container box style(--size > 200px) {
                #t4 { width: 44px; }
            }
            "#,
            r#"<div id="outer">
                 <div id="t1"></div>
                 <div id="t2"></div>
                 <div id="t4"></div>
                 <div id="inner"><div id="t3"></div></div>
               </div>"#,
        );
        assert_eq!(style(&mut page, "t1", "width"), "11px");
        assert_eq!(style(&mut page, "t2", "width"), "22px");
        assert_eq!(style(&mut page, "t3", "width"), "33px");
        assert_eq!(style(&mut page, "t4", "width"), "auto");
    });
}

#[test]
fn has_complex_incremental_invalidation_for_is_not_siblings_and_host() {
    on_page(|| {
        let mut page = styled(
            r#"
            .card:has(:is(.a, .b)) { border-top-width: 4px; }
            .box:has(:not(.off)) { border-left-width: 3px; }
            .item:has(+ .flag) { color: rgb(0, 128, 0); }
            .item:has(~ .tail) { padding-left: 6px; }
            "#,
            r#"
            <div id="card" class="card"><span id="s1"></span></div>
            <div id="box" class="box"><span id="s2" class="off"></span></div>
            <div id="sibs"><div id="item" class="item"></div><div id="flag" class="flag"></div><div id="tail" class="tail"></div></div>
            <div id="host"><span id="light"></span></div>
            "#,
        );
        page.eval(
            "const sr = document.getElementById('host').attachShadow({ mode: 'open' }); \
             sr.innerHTML = '<style>:host(:has(.hot)) { color: rgb(1, 2, 3); } \
             :host:has(> .hot) { padding-top: 7px; } \
             :host:has(.hot) > span { margin-left: 8px; }</style><slot></slot><span></span>';",
        );
        page.document.update();
        assert_eq!(style(&mut page, "card", "border-top-width"), "0px");
        assert_eq!(style(&mut page, "box", "border-left-width"), "0px");
        assert_eq!(style(&mut page, "item", "color"), "rgb(0, 128, 0)");
        assert_eq!(style(&mut page, "item", "padding-left"), "6px");
        assert_eq!(style(&mut page, "host", "color"), "rgb(0, 0, 0)");

        // Mutate `:is()` / `:not()` inside `:has()`, remove `+ .flag` / `~ .tail`, and toggle
        // `.hot` on a light child of `:host(:has(.hot))`.
        page.eval(
            "document.getElementById('s1').classList.add('b'); \
             document.getElementById('s2').classList.remove('off'); \
             document.getElementById('flag').remove(); \
             document.getElementById('tail').remove(); \
             document.getElementById('light').classList.add('hot');",
        );
        page.document.update();
        assert_eq!(style(&mut page, "card", "border-top-width"), "4px");
        assert_eq!(style(&mut page, "box", "border-left-width"), "3px");
        assert_eq!(style(&mut page, "item", "color"), "rgb(0, 0, 0)");
        assert_eq!(style(&mut page, "item", "padding-left"), "0px");
        assert_eq!(style(&mut page, "host", "color"), "rgb(1, 2, 3)");
        assert_eq!(style(&mut page, "host", "padding-top"), "0px");

        page.eval("document.getElementById('light').remove(); sr.append(document.createElement('i')); sr.lastChild.className = 'hot';");
        page.document.update();
        assert_eq!(style(&mut page, "host", "color"), "rgb(0, 0, 0)");
        assert_eq!(style(&mut page, "host", "padding-top"), "7px");
        assert_eq!(
            page.eval("getComputedStyle(sr.querySelector('span')).marginLeft"),
            "8px"
        );
        page.eval("sr.lastChild.remove()");
        page.document.update();
        assert_eq!(style(&mut page, "host", "padding-top"), "0px");
        assert_eq!(
            page.eval("getComputedStyle(sr.querySelector('span')).marginLeft"),
            "0px"
        );
    });
}
