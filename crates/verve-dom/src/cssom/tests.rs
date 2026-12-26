use super::*;

fn texts(store: &Cssom, container: Id) -> Vec<String> {
    store
        .children(container)
        .map(|rules| rules.iter().map(|id| store.css_text(*id)).collect())
        .unwrap_or_default()
}

#[test]
fn a_sheet_is_read_into_rules_written_as_cssom_writes_them() {
    let mut store = Cssom::default();
    let sheet = store.element_sheet(
        7,
        "@import url(\"a.css\") screen;\n@namespace svg url(http://www.w3.org/2000/svg);\n\
         body { width: 50%; }\n#foo{height:100px}\n@media screen { div { color: red } }\n\
         p { bogus: 1; color: blue !important }\n123 { color: red }\n\
         @keyframes spin { from { opacity: 0 } to { opacity: 1 } }\n@layer a, b;\n\
         @font-face { font-family: test; src: local(\"test\") }",
    );
    assert_eq!(
        texts(&store, sheet),
        [
            "@import url(\"a.css\") screen;",
            "@namespace svg url(\"http://www.w3.org/2000/svg\");",
            "body { width: 50%; }",
            "#foo { height: 100px; }",
            "@media screen {\n  div { color: red; }\n}",
            "p { color: blue !important; }",
            "@keyframes spin {\n  0% { opacity: 0; }\n  100% { opacity: 1; }\n}",
            "@layer a, b;",
            "@font-face { font-family: test; src: local(\"test\"); }",
        ]
    );
}

#[test]
fn nested_rules_and_declarations_after_them_are_kept_in_order() {
    let mut store = Cssom::default();
    let sheet = store.element_sheet(
        1,
        ".a { color: red; &:hover { color: blue } > b { } top: 0px }",
    );
    let rule = store.children(sheet).unwrap()[0];
    assert_eq!(
        store.css_text(rule),
        ".a {\n  color: red;\n  &:hover { color: blue; }\n  > b { }\n  top: 0px;\n}"
    );
    let kinds: Vec<&str> = store
        .children(rule)
        .unwrap()
        .iter()
        .map(|id| store.rule(*id).unwrap().body.class())
        .collect();
    assert_eq!(
        kinds,
        ["CSSStyleRule", "CSSStyleRule", "CSSNestedDeclarations"]
    );
}

#[test]
fn rules_go_in_and_out_where_css_lets_them() {
    let mut store = Cssom::default();
    let sheet = store.element_sheet(1, "body { width: 50%; }\n#foo { height: 100px; }");
    assert_eq!(store.insert_rule(sheet, "#bar { margin: 10px; }", 1), Ok(1));
    assert_eq!(
        store.insert_rule(sheet, "#bar {}", 9),
        Err(Refusal::IndexSize)
    );
    assert_eq!(store.insert_rule(sheet, "???", 0), Err(Refusal::Syntax));
    assert_eq!(
        store.insert_rule(sheet, "a {} b {}", 0),
        Err(Refusal::Syntax)
    );
    assert_eq!(
        store.insert_rule(sheet, "@import url(x.css);", 1),
        Err(Refusal::HierarchyRequest)
    );
    assert_eq!(store.insert_rule(sheet, "@import url(x.css);", 0), Ok(0));
    assert_eq!(
        store.insert_rule(sheet, "@namespace url(x);", 1),
        Err(Refusal::InvalidState)
    );
    assert_eq!(store.delete_rule(sheet, 9), Err(Refusal::IndexSize));
    store.delete_rule(sheet, 0).unwrap();
    assert_eq!(
        texts(&store, sheet),
        [
            "body { width: 50%; }",
            "#bar { margin: 10px; }",
            "#foo { height: 100px; }"
        ]
    );
    let media = store.children(sheet).unwrap().len();
    store.insert_rule(sheet, "@media print {}", media).unwrap();
    let media = *store.children(sheet).unwrap().last().unwrap();
    assert_eq!(
        store.insert_rule(media, "@import url(x.css);", 0),
        Err(Refusal::HierarchyRequest)
    );
    store
        .insert_rule(media, "#foo { z-index: 23; float: left; }", 0)
        .unwrap();
    assert_eq!(
        store.css_text(media),
        "@media print {\n  #foo { z-index: 23; float: left; }\n}"
    );
}

#[test]
fn a_changed_sheet_is_what_the_cascade_reads_until_the_text_changes() {
    let mut store = Cssom::default();
    let text = "p { color: red }";
    let sheet = store.element_sheet(3, text);
    assert_eq!(store.effective_text(3, text), None);
    store.insert_rule(sheet, "a { color: blue }", 1).unwrap();
    assert_eq!(
        store.effective_text(3, text).as_deref(),
        Some("p { color: red; }\na { color: blue; }")
    );
    // The element's text changed: a new sheet, read from it.
    assert_eq!(store.effective_text(3, "b {}"), None);
    let again = store.element_sheet(3, "b {}");
    assert_ne!(again, sheet);
    assert_eq!(store.sheet(sheet).unwrap().owner, Owner::None);
}

#[test]
fn selector_text_takes_only_selectors() {
    let mut store = Cssom::default();
    let sheet = store.element_sheet(1, ".style0 { color: red }");
    let rule = store.children(sheet).unwrap()[0];
    for bad in [
        "",
        " ",
        "!!",
        "123",
        "-",
        "$",
        ":",
        "::",
        "::gibberish",
        ".",
        "#",
        "[]",
        "{}",
    ] {
        store.set_selector(rule, bad);
        assert!(store.css_text(rule).starts_with(".style0 {"), "{bad:?}");
    }
    store.set_selector(rule, "  span  div  ");
    assert!(store.css_text(rule).starts_with("span div {"));
    store.set_selector(rule, "*|div");
    assert!(store.css_text(rule).starts_with("div {"));
    store.set_selector(rule, "*:not(:active)");
    assert!(store.css_text(rule).starts_with(":not(:active) {"));
}

#[test]
fn keyframes_keys_are_percentages() {
    let mut store = Cssom::default();
    let sheet = store.element_sheet(
        1,
        "@keyframes k { from { opacity: 0 } 25%, 75% { opacity: 0.3 } }",
    );
    let keyframes = store.children(sheet).unwrap()[0];
    let frames = store.children(keyframes).unwrap().clone();
    assert_eq!(store.css_text(frames[1]), "25%, 75% { opacity: 0.3; }");
    assert_eq!(
        store.set_key_text(frames[0], "invalid"),
        Err(Refusal::Syntax)
    );
    store.set_key_text(frames[0], "from, to").unwrap();
    assert_eq!(store.css_text(frames[0]), "0%, 100% { opacity: 0; }");
    assert_eq!(store.find_keyframe(keyframes, "75%, 25%"), None);
    assert_eq!(store.find_keyframe(keyframes, "25%, 75%"), Some(frames[1]));
    store.append_keyframe(keyframes, "50% { opacity: 1 }");
    assert_eq!(store.children(keyframes).unwrap().len(), 3);
}

#[test]
fn namespace_prefixes_the_sheet_declares_make_selectors() {
    let mut store = Cssom::default();
    let sheet = store.element_sheet(1, "@namespace ns url(ns); ns|e {} *|e {} other|e {} |e {}");
    assert_eq!(
        texts(&store, sheet),
        ["@namespace ns url(\"ns\");", "ns|e { }", "e { }", "|e { }"]
    );
    let sheet = store.element_sheet(
        2,
        "@namespace url(d); @namespace dd url(d); *|e {} *|* {} dd|e {} dd|*.c {} *::before {}",
    );
    assert_eq!(
        texts(&store, sheet),
        [
            "@namespace url(\"d\");",
            "@namespace dd url(\"d\");",
            "*|e { }",
            "*|* { }",
            "e { }",
            ".c { }",
            "::before { }"
        ]
    );
    let sheet = store.element_sheet(3, "@namespace x\\* 'blah'; x\\*|test {}");
    assert_eq!(texts(&store, sheet)[1], "x\\*|test { }");
}

#[test]
fn a_style_attribute_drops_what_is_no_declaration() {
    let names = |text: &str| -> Vec<String> {
        split_declarations(text)
            .into_iter()
            .map(|d| format!("{}: {}", d.name, d.value))
            .collect()
    };
    assert!(names("}color: red").is_empty());
    assert_eq!(names("} color: red; z-index: 1"), ["z-index: 1"]);
    assert_eq!(names("}; z-index: 1"), ["z-index: 1"]);
    assert_eq!(names("z-index: 1; }color: red"), ["z-index: 1"]);
    assert!(names("{}color: red").is_empty());
    assert_eq!(names("@foo{}z-index: 1"), ["z-index: 1"]);
    // Each of a property is kept, for the cascade to take the last it understands.
    assert_eq!(
        names("width: 1px; width: bogus(2)"),
        ["width: 1px", "width: bogus(2)"]
    );
    assert_eq!(names("float: left; float: wrong"), ["float: left"]);
}

#[test]
fn font_feature_values_are_written_in_a_fixed_order() {
    let mut store = Cssom::default();
    let text = "@font-feature-values Example { @styleset { a: 1; b: 2; a: 3; b: -1; } \
                @swash { pretty: 1; } font-display: swap; @annotation { } @bogus { c: 1; } }\n\
                @font-feature-values sans-serif { @swash { a: 1; } }\n\
                @font-feature-values x { @character-variant { a: 1 2 3; b: 1 2; } }";
    let sheet = store.element_sheet(1, text);
    assert_eq!(
        texts(&store, sheet),
        [
            "@font-feature-values Example { font-display: swap; @swash { pretty: 1; } \
             @styleset { a: 3; b: 2; } }",
            "@font-feature-values x { @character-variant { b: 1 2; } }",
        ]
    );
}

#[test]
fn checked_value_fast_path_matches_grammar_and_rejects_invalid() {
    for (prop, val, expected) in [
        ("left", "12px", Some("12px")),
        ("left", "  -12.5px  ", Some("-12.5px")),
        ("left", "50%", Some("50%")),
        ("left", "0", Some("0")),
        ("left", "auto", Some("auto")),
        ("width", "100px", Some("100px")),
        ("width", "-10px", None),
        ("padding-left", "8px", Some("8px")),
        ("padding-left", "-4px", None),
        ("max-width", "none", Some("none")),
        ("opacity", "0.5", Some("0.5")),
        ("opacity", "-0.2", Some("-0.2")),
        ("opacity", "bogus", None),
        ("flood-opacity", "1.", None),
        ("flood-opacity", "1.%", None),
        ("flood-opacity", "-.5", Some("-.5")),
        ("flood-opacity", "+1.5e-1", Some("+1.5e-1")),
        ("z-index", "42", Some("42")),
        ("z-index", "-3", Some("-3")),
        ("z-index", "auto", Some("auto")),
        ("z-index", "1.5", None),
        ("display", "flex", Some("flex")),
        ("display", "not-a-display", None),
        ("position", "sticky", Some("sticky")),
        ("visibility", "hidden", Some("hidden")),
        ("pointer-events", "none", Some("none")),
    ] {
        assert_eq!(checked_value_str(prop, val), expected, "{prop}: {val:?}");
    }
}
