use super::*;

fn specified(text: &str) -> String {
    specified_text(&parse(text).unwrap_or_else(|| panic!("{text} is a colour")))
}

fn computed(text: &str) -> String {
    let value = parse(text).unwrap_or_else(|| panic!("{text} is a colour"));
    let black = Color::new(Space::Srgb, [Some(0.); 3], Some(1.));
    computed_text(&value, Some(black), false).expect("a computed colour")
}

/// Numbers within `0.01` of each other, and the rest of the text the same: how the colour tests
/// of the web platform compare.
fn close(actual: &str, expected: &str) {
    let split = |text: &str| -> (Vec<f64>, String) {
        let numbers = text
            .split([' ', '(', ','])
            .filter_map(|part| {
                let end = part
                    .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e'))
                    .unwrap_or(part.len());
                part[..end].parse::<f64>().ok()
            })
            .collect();
        let rest = text.replace(|c: char| c.is_ascii_digit() || c == '.', "");
        (numbers, rest)
    };
    let (a, a_rest) = split(actual);
    let (b, b_rest) = split(expected);
    assert_eq!(a_rest, b_rest, "{actual} is written as {expected} is");
    assert_eq!(a.len(), b.len(), "{actual} against {expected}");
    for (x, y) in a.iter().zip(&b) {
        assert!((x - y).abs() <= 0.01, "{actual} is not close to {expected}");
    }
}

#[test]
fn legacy_colours_are_written_back_as_rgb() {
    assert_eq!(specified("#ABC"), "rgb(170, 187, 204)");
    assert_eq!(specified("rgba(10, 20, 30, 50%)"), "rgba(10, 20, 30, 0.5)");
    assert_eq!(specified("rgb(10% 20% 30% / 2)"), "rgb(26, 51, 77)");
    assert_eq!(specified("hsl(120deg 100% 25%)"), "rgb(0, 128, 0)");
    assert_eq!(specified("hwb(0 0% 0% / 0.2)"), "rgba(255, 0, 0, 0.2)");
    assert_eq!(specified("RebeccaPurple"), "rebeccapurple");
    assert_eq!(computed("rebeccapurple"), "rgb(102, 51, 153)");
    assert_eq!(computed("transparent"), "rgba(0, 0, 0, 0)");
}

#[test]
fn color_percentages_can_be_compared_before_layout() {
    for (source, specified, computed) in [
        ("clamp(50%, 80%, 70%)", "calc(70%)", "0.7"),
        ("max(0%, min(60%, 40%))", "calc(40%)", "0.4"),
        ("min(-40%, 50%)", "calc(-40%)", "0"),
    ] {
        assert_eq!(alpha_specified(source).as_deref(), Some(specified));
        assert_eq!(alpha_computed(source).as_deref(), Some(computed));
    }
    assert!(alpha_specified("min(1px, 50%)").is_none());
    assert_eq!(computed("rgb(max(50%, 100%) 0 0)"), "rgb(255, 0, 0)");
}

#[test]
fn byte_alpha_is_serialized_with_a_round_tripping_decimal() {
    assert_eq!(specified("#00800080"), "rgba(0, 128, 0, 0.5)");
    assert_eq!(computed("#00800080"), "rgba(0, 128, 0, 0.5)");
    assert_eq!(specified("#ff000001"), "rgba(255, 0, 0, 0.004)");
    assert_eq!(
        specified("rgba(0, 128, 0, 0.501234)"),
        "rgba(0, 128, 0, 0.501234)"
    );
}

#[test]
fn a_missing_channel_keeps_a_modern_notation() {
    assert_eq!(
        specified("rgb(none 20 30)"),
        "color(srgb none 0.0784314 0.117647)"
    );
    assert_eq!(specified("hsl(none 50% 50%)"), "hsl(none 50% 50%)");
    assert_eq!(
        specified("hwb(120 none 20% / none)"),
        "hwb(120 none 20% / none)"
    );
}

#[test]
fn modern_spaces_keep_their_function_and_clamp_what_they_must() {
    assert_eq!(specified("lab(110 -20 30 / 50%)"), "lab(100 -20 30 / 0.5)");
    assert_eq!(specified("lch(50 -10 -400deg)"), "lch(50 0 320)");
    assert_eq!(specified("oklab(40% 0.1 -50%)"), "oklab(0.4 0.1 -0.2)");
    assert_eq!(
        specified("color(xyz 0.1 20% 0.3)"),
        "color(xyz-d65 0.1 0.2 0.3)"
    );
    assert_eq!(
        specified("color(srgb calc(0.5 * 2) 0 0)"),
        "color(srgb calc(1) 0 0)"
    );
    assert_eq!(
        computed("color(srgb calc(0.5 * 2) 0 0)"),
        "color(srgb 1 0 0)"
    );
    assert_eq!(
        specified("lch(calc(-50 * 3) calc(0.5 + 1) calc(-20deg * 2) / calc(-0.5 * 2))"),
        "lch(calc(-150) calc(1.5) calc(-40deg) / calc(-1))"
    );
    assert_eq!(
        computed("lch(calc(-50 * 3) calc(0.5 + 1) calc(-20deg * 2) / calc(-0.5 * 2))"),
        "lch(0 1.5 320 / 0)"
    );
    assert_eq!(specified("lab(calc(0 / 0) 0 0)"), "lab(calc(NaN) 0 0)");
    assert_eq!(
        computed("lch(50 calc(infinity) 0)"),
        "lch(50 calc(infinity) 0)"
    );
    assert_eq!(specified("hsl(calc(infinity) 100% 50%)"), "rgb(255, 0, 0)");
}

#[test]
fn what_is_not_a_colour_is_refused() {
    for text in [
        "rgb(10, 20 30)",
        "rgb(10%, 20, 30)",
        "rgb(none, 20, 30)",
        "hsl(10, 20, 30%)",
        "color(srgb 1 2)",
        "color(srgb 1 2 3 4)",
        "color(unknown 1 2 3)",
        "lab(10deg 0 0)",
        "#12345",
        "rgb(1 2 3",
        "nosuchcolor",
        "color-mix(in srgb, red 120%, blue)",
        "color-mix(in srgb longer hue, red, blue)",
        "color-mix(in lch hue, red, blue)",
        "rgb(from red r g 10deg)",
        "hsl(from red h s calc(l + 10deg))",
    ] {
        assert_eq!(parse(text), None, "{text}");
    }
}

#[test]
fn alpha_and_contrast_colour_work_out_from_another_colour() {
    assert_eq!(specified("alpha(from red / 50%)"), "alpha(from red / 50%)");
    assert_eq!(computed("alpha(from red / 0.5)"), "color(srgb 1 0 0 / 0.5)");
    assert_eq!(
        computed("alpha(from rgb(0 none 0) / alpha)"),
        "color(srgb 0 none 0)"
    );
    assert_eq!(
        computed("alpha(from rgba(255, 0, 0, 0.8) / calc(alpha + 0.1))"),
        "color(srgb 1 0 0 / 0.9)"
    );
    assert_eq!(parse("alpha(from red)"), None);
    assert_eq!(computed("contrast-color(white)"), "rgb(0, 0, 0)");
    assert_eq!(computed("contrast-color(navy)"), "rgb(255, 255, 255)");
    assert_eq!(parse("contrast-color(white white)"), None);
}

#[test]
fn powerless_hues_go_over_as_grey_and_missing_channels_carry_over() {
    close(
        &computed("hsl(from hsl(180 0 50%) h s l)"),
        "color(srgb 0.5 0.5 0.5)",
    );
    close(
        &computed("hsl(from hwb(180 49.999% 50%) h calc(s * 1000) l)"),
        "hsl(none 0% 49.999%)",
    );
    close(
        &computed("hsl(from hwb(180 49.998% 50%) h calc(s * 1000) l)"),
        "color(srgb 0.48999 0.50999 0.50999)",
    );
    close(
        &computed("hsl(from oklch(0.2 0.000004 180) h calc(s * 1000) l)"),
        "hsl(none 0% 8.61042044%)",
    );
    close(
        &computed("color-mix(in hwb, lch(20 0.0015 180))"),
        "hwb(none 18.93757452% 81.06242548%)",
    );
    close(
        &computed("hsl(from hwb(180 none none) h s l)"),
        "hsl(180 none none)",
    );
    close(
        &computed("color-mix(in hsl, color(display-p3 none none none))"),
        "hsl(none none none)",
    );
    close(
        &computed("lch(from lab(50 none none) l c h)"),
        "lch(50 none none)",
    );
    close(
        &computed("color-mix(in hsl, lab(50 none none))"),
        "hsl(none none 46.63266093%)",
    );
    close(
        &computed("color-mix(in hwb, oklab(none 0.1 0.1))"),
        "color(srgb 0.00443054 0.00769076 -0.05597186)",
    );
}

#[test]
fn a_mix_is_written_back_with_its_weights_after_its_colours() {
    assert_eq!(
        specified("color-mix(in hsl, red 50%, blue)"),
        "color-mix(in hsl, red, blue)"
    );
    assert_eq!(
        specified("color-mix(in srgb, red 100%)"),
        "color-mix(in srgb, red)"
    );
    assert_eq!(
        specified("color-mix(in srgb, red 50%, green, blue)"),
        "color-mix(in srgb, red 50%, green 25%, blue 25%)"
    );
    assert_eq!(
        specified("color-mix(in srgb, red 60%, green, blue 50%)"),
        "color-mix(in srgb, red 60%, green 0%, blue 50%)"
    );
    assert_eq!(
        specified("color-mix(in srgb, red calc(60%), green, blue 50%)"),
        "color-mix(in srgb, red calc(60%), green, blue 50%)"
    );
    close(
        &computed("color-mix(in srgb, color(srgb .1 .2 .3 / .4) 0%, color(srgb .5 .6 .7 / .8) 0%)"),
        "color(srgb 0.366667 0.466667 0.566667 / 0)",
    );
    close(
        &computed("color-mix(in hsl, hsl(120deg 40% 40% / none), hsl(0deg 40% 40% / none))"),
        "hsl(60 40% 40% / none)",
    );
    assert_eq!(
        specified("color-mix(in srgb, 30% red, blue)"),
        "color-mix(in srgb, red 30%, blue 70%)"
    );
    assert_eq!(
        specified("color-mix(in oklab, red, blue)"),
        "color-mix(red, blue)"
    );
    assert_eq!(
        specified("color-mix(in lch longer hue, red, blue)"),
        "color-mix(in lch longer hue, red, blue)"
    );
}

#[test]
fn a_mix_is_worked_out_in_its_space() {
    close(
        &computed("color-mix(in srgb, red, blue)"),
        "color(srgb 0.5 0 0.5)",
    );
    close(
        &computed("color-mix(in lch, lch(10 20 30deg), lch(50 60 70deg))"),
        "lch(30 40 50)",
    );
    close(
        &computed("color-mix(in hsl, hsl(120deg 10% 20%) 25%, hsl(30deg 30% 40% / .8))"),
        "color(srgb 0.42346 0.402889 0.258893 / 0.85)",
    );
    close(
        &computed(
            "color-mix(in hsl, color(display-p3 0.49999645 0.50000513 0.50000531), hsl(11 33 44))",
        ),
        "color(srgb 0.45576023 0.54755258 0.39244741)",
    );
    close(
        &computed("color-mix(in hsl, hsl(180 50% none))"),
        "hsl(180 50% none)",
    );
    close(
        &computed("color-mix(in lch, oklch(0.2 0.2 none))"),
        "lch(5.10873217 59.48824051 none)",
    );
    close(
        &computed("color-mix(in hwb, lab(0 0 0))"),
        "hwb(none 0% 100%)",
    );
}

#[test]
fn a_relative_colour_is_written_back_as_written_and_worked_out_in_its_space() {
    assert_eq!(
        specified("rgba(from rgb(20%, 40%, 60%, 80%) r g b / alpha)"),
        "rgb(from rgba(51, 102, 153, 0.8) r g b / alpha)"
    );
    close(
        &computed("rgb(from rebeccapurple r g b)"),
        "color(srgb 0.4 0.2 0.6)",
    );
    close(
        &computed("hsl(from hsl(0 50% 50%) h s l)"),
        "color(srgb 0.75 0.25 0.25)",
    );
    close(
        &computed("hsl(from hwb(180 100% 25%) h s l)"),
        "hsl(none 0% 80%)",
    );
    close(
        &computed("lch(from hsl(180 0.0011% 50%) l c h)"),
        "lch(53.38927006 0 none)",
    );
    close(
        &computed("lch(from oklch(none 0.2 180) l c h)"),
        "lch(none 2.6503948 181.20369565)",
    );
    close(
        &computed("rgb(from rebeccapurple calc(r * 2) g b / calc(alpha / 2))"),
        "color(srgb 0.8 0.2 0.6 / 0.5)",
    );
}

#[test]
fn spaces_convert_by_the_published_matrices() {
    let base = "color(srgb 0.25 0.5 0.75)";
    for (space, channels, expected) in [
        ("srgb-linear", "r g b", "0.0508761 0.214041 0.522522"),
        ("display-p3", "r g b", "0.313005 0.494105 0.730151"),
        ("a98-rgb", "r g b", "0.346741 0.496104 0.736143"),
        ("prophoto-rgb", "r g b", "0.374929 0.416494 0.663803"),
        ("rec2020", "r g b", "0.420493 0.518024 0.741381"),
        ("xyz-d50", "x y z", "0.179385 0.196438 0.39462"),
        ("xyz-d65", "x y z", "0.191824 0.201616 0.52317"),
    ] {
        close(
            &computed(&format!("color(from {base} {space} {channels})")),
            &format!("color({space} {expected})"),
        );
    }
    close(
        &computed("lab(from color(srgb 1 1 1) l a b)"),
        "lab(100 0 0)",
    );
}

#[test]
fn numbers_have_neither_a_negative_zero_nor_an_exponent() {
    assert_eq!(number_text(-0.0000001), "0");
    assert_eq!(number_text(1e-12), "0");
    assert_eq!(number_text(123456.7), "123457");
    assert_eq!(number_text(73.338598), "73.3386");
    assert_eq!(number_text(0.0000041), "0.0000041");
    assert_eq!(number_text(0.1234567), "0.123457");
}
