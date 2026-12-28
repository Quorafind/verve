use super::*;

fn takes(property: &str, value: &str) -> bool {
    checked(property, value) == Some(true)
}

fn refuses(property: &str, value: &str) -> bool {
    checked(property, value) == Some(false)
}

#[test]
fn grammar_cache_only_parses_referenced_rules_once() {
    // 相同长度、首尾和中间字节，必须沿同一条链按完整名称查找。
    let index = GrammarIndex::<2>::new(&[("abca", "one | two")], &[("axca", "<color>")]);
    assert_eq!(bucket("abca"), bucket("axca"));
    for missing in ["", "ayca", "未知", "ABCA"] {
        assert!(index.get(missing).is_none());
    }
    assert!(index.parsed.iter().all(|slot| slot.get().is_none()));
    let first = index.get("abca").unwrap();
    assert!(matches!(first, Node::One(_)));
    assert!(std::ptr::eq(first, index.get("abca").unwrap()));
    assert!(index.parsed[1].get().is_none());
    assert!(matches!(index.get("axca"), Some(Node::Type(name, _)) if name == "color"));
}

#[test]
fn grammar_index_keeps_the_last_rule_for_a_duplicate_name() {
    let index = GrammarIndex::<2>::new(&[("same", "bad")], &[("same", "new")]);
    assert!(matches!(index.get("same"), Some(Node::Keyword(value)) if value == "new"));
    assert!(index.parsed[0].get().is_none());
}

#[test]
fn every_grammar_is_read() {
    for (name, _) in PRODUCTIONS.iter().chain(painting::PRODUCTIONS) {
        assert!(grammar_of(name, false).is_some(), "<{name}>");
    }
    for (name, _) in properties() {
        assert!(grammar_of(name, true).is_some(), "{name}");
    }
}

#[test]
fn lengths_and_percentages_are_held_to_their_ranges() {
    assert!(takes("width", "10px"));
    assert!(takes("width", "50%"));
    assert!(takes("width", "0"));
    assert!(takes("width", "auto"));
    assert!(takes("width", "fit-content(10px)"));
    assert!(takes("width", "calc(100% - 20px)"));
    assert!(takes("width", "min(10px, 5%)"));
    assert!(refuses("width", "-10px"));
    assert!(refuses("width", "10"));
    assert!(refuses("width", "10deg"));
    assert!(refuses("width", "10px 20px"));
    assert!(refuses("width", "none"));
    assert!(takes("margin-left", "-10px"));
    assert!(takes("margin", "0 auto"));
    assert!(takes("margin", "1px 2px 3px 4px"));
    assert!(refuses("margin", "1px 2px 3px 4px 5px"));
    assert!(refuses("padding", "-1px"));
    assert!(refuses("border-left-width", "calc(10px + 5%)"));
}

#[test]
fn keywords_combine_as_the_grammar_says() {
    assert!(takes("display", "flex"));
    assert!(takes("display", "inline flex"));
    assert!(takes("display", "flow list-item block"));
    assert!(takes("display", "-webkit-box"));
    assert!(refuses("display", "flex flex"));
    assert!(refuses("display", "list-item list-item"));
    assert!(takes("border", "1px solid red"));
    assert!(takes("border", "solid"));
    assert!(takes("border", "red 1px"));
    assert!(refuses("border", "1px 2px"));
    assert!(takes("justify-content", "safe center"));
    assert!(refuses("justify-content", "safe"));
    assert!(takes("align-items", "first baseline"));
    assert!(takes("justify-items", "legacy left"));
    assert!(takes("justify-items", "left legacy"));
}

#[test]
fn lists_repeat_with_commas() {
    assert!(takes("transition-delay", "1s, -2s"));
    assert!(refuses("transition-delay", "1s,"));
    assert!(refuses("transition-delay", "1s 2s"));
    assert!(refuses("transition-duration", "-1s"));
    assert!(takes("transition", "opacity 0.3s ease-in-out"));
    assert!(takes(
        "transition",
        "transform .3s cubic-bezier(.4,0,.2,1), opacity 1s"
    ));
    assert!(refuses("transition", "1s 2s 3s"));
    assert!(takes("transition-property", "opacity, transform"));
    assert!(refuses("transition-property", "none, opacity"));
    assert!(takes("animation-timing-function", "steps(4, jump-end)"));
    assert!(refuses("animation-timing-function", "steps(0)"));
    assert!(takes("animation-timing-function", "linear(0, 0.25 75%, 1)"));
    assert!(takes(
        "background-image",
        "url(a.png), linear-gradient(red, blue)"
    ));
    assert!(takes(
        "box-shadow",
        "0 0 10px rgba(0, 0, 0, 0.5), inset 0 1px 0 #fff"
    ));
    assert!(refuses("box-shadow", "0 0 -10px red"));
    assert!(takes(
        "font-family",
        "system-ui, -apple-system, \"Segoe UI\", Arial Black"
    ));
    assert!(refuses("font-family", "serif,"));
}

#[test]
fn functions_take_what_their_arguments_are() {
    assert!(takes("transform", "translate(-50%, -50%) rotate(45deg)"));
    assert!(takes("transform", "translate3d(0, 0, 0) scale(1.5)"));
    assert!(takes("transform", "matrix(1, 0, 0, 1, 0, 0)"));
    assert!(takes("transform", "rotate(0)"));
    assert!(refuses("transform", "matrix(1, 0, 0, 1, 0)"));
    assert!(refuses("transform", "translate(10deg)"));
    assert!(refuses("transform", "translatez(10%)"));
    assert!(refuses("transform", "rotate(10px)"));
    assert!(takes("filter", "blur(2px) drop-shadow(red 1px 1px)"));
    assert!(refuses("filter", "blur(-2px)"));
    assert!(takes(
        "grid-template-columns",
        "repeat(auto-fill, minmax(100px, 1fr))"
    ));
    assert!(takes("grid-template-columns", "[a] 1fr [b c] 2fr"));
    assert!(takes("grid-template-columns", "subgrid [a] repeat(2, [b])"));
    assert!(refuses("grid-template-columns", "repeat(auto-fill, 1fr)"));
    assert!(refuses("grid-template-columns", "1fr [span]"));
    assert!(takes("grid-row", "1 / span 2"));
    assert!(takes("grid-area", "a / b / c / d"));
    assert!(refuses("grid-area", "a / b / c / d / e"));
}

#[test]
fn filter_urls_and_blur_radii_are_validated() {
    for property in ["filter", "backdrop-filter"] {
        for value in [
            "blur(0px)",
            "blur(calc(1px - 2px))",
            "drop-shadow(-1px -2px 3px red)",
            "drop-shadow(red -1px 2px calc(1px - 2px))",
            "hue-rotate(-10deg)",
            "url(#a)",
            "url( #a )",
            "url(\"#a #b\")",
            "url(#a\\ #b)",
        ] {
            assert!(takes(property, value), "{property}: {value}");
        }
        for value in [
            "blur(-1px)",
            "drop-shadow(red 10px 10px -1px)",
            "drop-shadow(-1px -2px -3px red)",
            "url(#a #b)",
        ] {
            assert!(refuses(property, value), "{property}: {value}");
        }
    }
}

#[test]
fn url_tokens_distinguish_css_whitespace_and_escaped_characters() {
    for property in ["filter", "background-image"] {
        for value in ["url(a\u{a0}b)", r"url(#a\20 b)", r"url(a\000020b)"] {
            assert!(takes(property, value), "{property}: {value}");
        }
        for value in ["url(a b)", "url(a\\\nb)", r#"url("a" "b")"#] {
            assert!(refuses(property, value), "{property}: {value}");
        }
    }
}

#[test]
fn what_cannot_be_judged_yet_passes() {
    assert_eq!(checked("width", "var(--w)"), None);
    assert_eq!(checked("width", ""), None);
    assert_eq!(checked("not-a-property", "anything"), None);
    assert!(takes("width", "inherit"));
    assert!(takes("width", "revert-layer"));
    assert!(takes("width", "anchor-size(width)"));
    assert!(takes("top", "anchor(--a top)"));
}

#[test]
fn exponential_and_progress_functions_have_their_types() {
    assert!(takes("opacity", "calc(1)") || checked("opacity", "calc(1)").is_none());
    assert!(takes("width", "calc(10px * pow(2, 3))"));
    assert!(takes("width", "hypot(3px, 4px)"));
    assert!(refuses("width", "sqrt(4)"));
    assert!(takes("flex-grow", "progress(50px, 0px, 100px)"));
    assert!(refuses("width", "progress(50px, 0px, 100px)"));
}

#[test]
fn shorthands_take_their_longhands_in_their_places() {
    assert!(takes(
        "font",
        "bold 12px/1.5 'Helvetica Neue', Arial, sans-serif"
    ));
    assert!(takes("font", "italic small-caps 700 condensed 16px serif"));
    assert!(takes("font", "menu"));
    assert!(refuses("font", "12px"));
    assert!(refuses("font", "menu icon"));
    assert!(refuses("font", "italic oblique xx-small serif"));
    assert!(takes("animation", "spin 1s linear infinite"));
    assert!(takes(
        "animation",
        "fade-in 0.3s ease-out forwards, pulse 2s"
    ));
    assert!(refuses("animation", "1s 2s 3s"));
    assert!(takes(
        "grid-template",
        "\"a a\" 10px \"b b\" 20px / 1fr 1fr"
    ));
    assert!(takes("grid-template", "auto 1fr / repeat(3, 10px)"));
    assert!(refuses("grid-template", "none none"));
    assert!(takes("grid", "auto-flow dense / 40px 40px"));
    assert!(takes("grid", "100px / auto-flow 10px"));
    assert!(refuses("grid", "10px"));
    assert!(takes("font-variant", "small-caps slashed-zero ruby"));
    assert!(refuses("font-variant", "normal none"));
    assert!(takes("font-palette", "palette-mix(in lch, light, dark)"));
    assert!(takes("animation-range", "entry 10% exit 90%, cover"));
    assert!(refuses("animation-range", "entry 50% 0s"));
    assert!(takes("contain-intrinsic-size", "auto 10px auto none"));
    assert!(refuses("contain-intrinsic-size", "legacy"));
}

#[test]
fn values_grid_tests_set_are_taken() {
    assert!(takes("grid-column", "10"));
    assert!(takes("grid-row", "15"));
    assert!(takes("grid-column", "1 / 3"));
    for property in ["grid-row", "grid-column", "grid-row-start", "grid-area"] {
        assert!(refuses(property, "0"), "{property}");
        assert!(refuses(property, "2 / 0"), "{property}");
    }
    assert!(takes("grid-template-rows", "repeat(auto-fill, auto)"));
}

#[test]
fn newer_values_browsers_take_are_taken() {
    assert!(takes(
        "background-image",
        "url(\"a.png\" cross-origin(anonymous))"
    ));
    assert!(takes("background-image", "url(a.png)"));
    assert!(takes(
        "grid-template-columns",
        "repeat(auto-fit, [three] auto [four])"
    ));
    assert!(takes("white-space", "discard-before"));
    assert!(takes("object-position", "x-start 10% top 20px"));
    assert!(takes("max-width", "stretch(calc(10% - 0.5em))"));
    assert!(takes("flex-flow", "column wrap-reverse balance"));
    assert!(takes("grid-column-end", r"\31 st"));
    assert!(takes("font-stretch", "calc(0%)"));
    assert!(refuses("font-stretch", "calc(0px)"));
}

#[test]
fn calc_mix_takes_values_of_one_type() {
    assert_eq!(checked("scale", "calc-mix(1 25%)"), Some(true));
    assert_eq!(checked("scale", "calc-mix(1 25%, 3 75%)"), Some(true));
    assert_eq!(
        checked("text-indent", "calc-mix(10px 25%, 3em 25%)"),
        Some(true)
    );
    assert_eq!(
        checked("scale", "calc-mix(1 calc(50% * sibling-index()), 3)"),
        Some(true)
    );
    for wrong in [
        "calc-mix()",
        "calc-mix( )",
        "calc-mix(,)",
        "calc-mix(1, )",
        "calc-mix(0,, 0)",
        "calc-mix(1 50, 3)",
        "calc-mix(1 150%, 3)",
        "calc-mix(1px 50%, 3px 50%)",
        "calc-mix(1% 50%, 3 50%)",
    ] {
        assert_eq!(checked("scale", wrong), Some(false), "{wrong}");
    }
    assert_eq!(checked("column-span", "2"), Some(true));
    assert_eq!(checked("column-span", "0"), Some(false));
}
