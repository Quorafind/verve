use super::*;

fn math(text: &str) -> Option<String> {
    math_text_with_vars(
        text,
        Metrics::from_fonts(16., 16.),
        &Environment::default(),
        &[],
    )
}

#[test]
fn progress_and_the_exponential_functions_come_to_numbers() {
    assert_eq!(math("progress(50px, 0px, 100px)").as_deref(), Some("0.5"));
    assert_eq!(math("progress(200px, 0px, 100px)").as_deref(), Some("1"));
    assert_eq!(
        math("progress(no-clamp 200px, 0px, 100px)").as_deref(),
        Some("2")
    );
    assert_eq!(
        math("progress(1%, (10% - 10%), 100%)").as_deref(),
        Some("0.01")
    );
    assert_eq!(math("progress(10em, 0px, 10rem)").as_deref(), Some("1"));
    assert_eq!(math("progress(2rad, 1rad, 1rad)").as_deref(), Some("0"));
    assert_eq!(math("progress(50px, 0px, 100%)"), None);
    assert_eq!(math("pow(2, 10)").as_deref(), Some("1024"));
    assert_eq!(math("sqrt(16)").as_deref(), Some("4"));
    assert_eq!(math("hypot(3px, 4px)").as_deref(), Some("5px"));
    assert_eq!(math("log(8, 2)").as_deref(), Some("3"));
    assert_eq!(math("exp(0)").as_deref(), Some("1"));
    assert_eq!(math("calc(1px * pow(2, 3))").as_deref(), Some("8px"));
}

#[test]
fn calc_mix_is_the_sum_of_the_shares() {
    for (mix, want) in [
        ("calc-mix(1)", "1"),
        ("calc-mix(1 25%, 3 25%, 7 0%, 5 50%)", "3.5"),
        ("calc-mix(1, 3, 5 50%)", "3.5"),
        ("calc-mix(1 75%, 3 75%, 5, 7)", "2"),
        ("calc-mix(1 25%, 3 25%)", "1"),
        ("calc-mix(1 calc(-50%), 3 100%)", "3"),
        ("calc-mix(10em 50%, 30px 50%)", "95px"),
        ("calc-mix(1% 0%, 3px 0%)", "0%"),
        (
            "calc(10px + calc-mix(10% 50%, 30% 50%))",
            "calc(20% + 10px)",
        ),
    ] {
        assert_eq!(math(mix).as_deref(), Some(want), "{mix}");
    }
    for wrong in [
        "calc-mix()",
        "calc-mix(1 50, 3)",
        "calc-mix(1 1px, 3)",
        "calc-mix(1, 2px)",
    ] {
        assert_eq!(math(wrong), None, "{wrong}");
    }
}

#[test]
fn min_and_max_order_negative_zero_below_zero() {
    assert_eq!(
        apply("max", &[Amount::Number(-0.), Amount::Number(0.)], false)
            .map(|a| a.plain().unwrap().is_sign_positive()),
        Some(true)
    );
    assert_eq!(
        apply("min", &[Amount::Number(0.), Amount::Number(-0.)], false)
            .map(|a| a.plain().unwrap().is_sign_negative()),
        Some(true)
    );
    assert_eq!(
        apply("sign", &[Amount::Number(-0.)], false).map(|a| a.plain().unwrap().is_sign_negative()),
        Some(true)
    );
    assert_eq!(
        apply("sign", &[Amount::Number(0.)], false).and_then(Amount::plain),
        Some(0.)
    );
}

#[test]
fn an_angle_may_be_written_with_an_exponent() {
    // CSS Syntax 3 section 4.3.12: a number token takes `e` and an exponent.
    assert_eq!(degrees("1e2deg"), Some(100.));
    assert_eq!(degrees("1e1"), Some(10.));
    assert_eq!(degrees("0.25turn"), Some(90.));
    assert_eq!(degrees("deg"), None);
    let hue = |text: &str| crate::css::color(text).unwrap();
    assert_eq!(hue("hsl(1e2deg 50% 50%)"), hue("hsl(100deg 50% 50%)"));
}

#[test]
fn a_token_with_a_multibyte_character_is_no_angle_and_no_panic() {
    for text in ["45\u{b0}", "\u{ff11}\u{ff12}deg", "45\u{e9}", "45\u{a0}deg"] {
        assert_eq!(degrees(text), None, "{text}");
    }
    let hue = |text: &str| crate::css::color(text).unwrap();
    let (odd, zero) = (hue("hsl(45\u{b0} 50% 50%)"), hue("hsl(0 50% 50%)"));
    assert!(
        odd.iter().zip(zero).all(|(a, b)| (a - b).abs() < 1e-5),
        "{odd:?}"
    );
}

#[test]
fn angle_wants_a_unit() {
    assert_eq!(angle("1e2deg"), Some(100.));
    assert_eq!(angle("0.25turn"), Some(90.));
    assert_eq!(angle("5"), None);
    assert_eq!(angle("45 deg"), None);
    assert_eq!(angle("45\tdeg"), None);
    assert_eq!(angle("45deg "), Some(45.));
    assert_eq!(angle("1e39deg"), None);
}

#[test]
fn an_angle_that_overflows_is_none() {
    // `1e39` is past f32; it was no angle before the exponent was read and is none now.
    assert_eq!(degrees("1e39deg"), None);
    assert_eq!(degrees("1e39"), None);
}

#[test]
fn typed_arithmetic_cancels_dimensions_and_rejects_unresolved_powers() {
    assert_eq!(math("calc(10px / 2px)").as_deref(), Some("5"));
    assert_eq!(math("calc(10px * 20px / 5px)").as_deref(), Some("40px"));
    assert_eq!(math("calc(10px / 2s * 4s)").as_deref(), Some("20px"));
    assert_eq!(math("calc(90deg / 1turn)").as_deref(), Some("0.25"));
    assert_eq!(math("calc(100% / 25%)").as_deref(), Some("4"));
    assert_eq!(math("calc(10px * (50% / 25%))").as_deref(), Some("20px"));
    assert_eq!(math("calc(100vw / 1px)").as_deref(), Some("1280"));
    assert_eq!(math("calc(10px * 10px)"), None);
    assert_eq!(math("calc(10px / 2s)"), None);
    // A ratio of lengths is a number, never a length.
    assert_eq!(length("calc(10px / 2px)", 16.), None);
    assert_eq!(
        specified_math_text("calc(10px / 2px)").as_deref(),
        Some("calc(5)")
    );
    assert_eq!(
        specified_math_text("calc(10px * 20px / 5px)").as_deref(),
        Some("calc(40px)")
    );
}

#[test]
fn sibling_index_count_and_exact_math_functions_fold() {
    let mut metrics = Metrics::from_fonts(16., 16.);
    metrics.sibling_index = 3;
    metrics.sibling_count = 5;
    let env = Environment::default();
    assert_eq!(
        math_text_with_metrics("sibling-index()", metrics, &env).as_deref(),
        Some("3")
    );
    assert_eq!(
        math_text_with_metrics("sibling-count()", metrics, &env).as_deref(),
        Some("5")
    );
    assert_eq!(
        math_text_with_metrics("calc(sibling-index() * 10px)", metrics, &env).as_deref(),
        Some("30px")
    );
    assert_eq!(
        math_text_with_metrics("calc(sibling-index() / sibling-count())", metrics, &env).as_deref(),
        Some("0.6")
    );
    assert_eq!(math("tan(90deg)").as_deref(), Some("infinity"));
    assert_eq!(math("tan(270deg)").as_deref(), Some("-infinity"));
    assert_eq!(math("tan(45deg)").as_deref(), Some("1"));
    assert_eq!(math("cos(90deg)").as_deref(), Some("0"));
    assert_eq!(math("sin(180deg)").as_deref(), Some("0"));
    assert_eq!(math("round(10px, 3px)").as_deref(), Some("9px"));
    assert_eq!(math("round(up, 10px, 3px)").as_deref(), Some("12px"));
    assert_eq!(math("mod(-10px, 3px)").as_deref(), Some("2px"));
    assert_eq!(math("rem(-10px, 3px)").as_deref(), Some("-1px"));
    assert_eq!(math("abs(-10px)").as_deref(), Some("10px"));
    assert_eq!(math("sign(-10px)").as_deref(), Some("-1"));
}

#[test]
fn viewport_units_respect_root_writing_mode_and_scrollbar_gutter() {
    let env = Environment {
        width: 1000.,
        height: 600.,
        ..Environment::default()
    };
    let mut metrics = Metrics::from_fonts(16., 16.);
    assert_eq!(
        length_calc_with_metrics("10vi", metrics, &env).map(|l| l.px),
        Some(100.)
    );
    assert_eq!(
        length_calc_with_metrics("10vb", metrics, &env).map(|l| l.px),
        Some(60.)
    );
    metrics.root_vertical = true;
    assert_eq!(
        length_calc_with_metrics("10vi", metrics, &env).map(|l| l.px),
        Some(60.)
    );
    assert_eq!(
        length_calc_with_metrics("10vb", metrics, &env).map(|l| l.px),
        Some(100.)
    );
    metrics.root_vertical = false;
    metrics.viewport_gutter = [15., 0.];
    assert_eq!(
        math_text_with_metrics("calc(100vw)", metrics, &env).as_deref(),
        Some("985px")
    );
    assert_eq!(
        math_text_with_metrics("calc(100vi)", metrics, &env).as_deref(),
        Some("985px")
    );
    assert_eq!(
        math_text_with_metrics("calc(100vh)", metrics, &env).as_deref(),
        Some("600px")
    );
}
