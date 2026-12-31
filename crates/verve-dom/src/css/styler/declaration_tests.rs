use super::*;
use crate::css::scope::{Matched, matched_rules_into};
use crate::css::selector::MatchCache;

#[test]
fn rebuilding_reuses_only_declaration_bits_and_rechecks_media_conditions() {
    let dom = Dom::new();
    let sheet = Sheet::parse(
        ".base { color: red } @media (min-width: 800px) {
            .tile { --x: sibling-count(); color: revert-layer; content: attr(style) }
        }",
    );
    let build = |width| {
        Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &Environment {
                width,
                ..Environment::default()
            },
        )
    };
    let hint = |i: usize| sheet.rules[i].declaration_hints.0.load(Ordering::Relaxed);
    let narrow = build(500.);
    assert_eq!(hint(0), DeclarationHints::KNOWN);
    assert_eq!(hint(1), 0);
    assert!(!narrow.buckets.classes.contains_key("tile"));
    drop(narrow);
    for _ in 0..2 {
        let wide = build(900.);
        assert!(wide.features.sibling_count && wide.features.reads_style_attr);
        assert!(wide.rules[1].declarations.attr && wide.rules[1].declarations.revert);
        assert_eq!(wide.sibling_buckets.classes["tile"].len(), 1);
        assert_ne!(hint(1), 0);
    }
    let narrow = build(500.);
    assert!(!narrow.rules[1].active());
    assert!(!narrow.features.sibling_count && !narrow.features.reads_style_attr);
    assert!(!narrow.revert);
}

#[test]
fn rewriting_urls_invalidates_previously_scanned_declarations() {
    let dom = Dom::new();
    let sheet = Sheet::parse("body { background-image: url(logo.png) }");
    let first = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    assert!(!first.rules[0].declarations.attr);
    drop(first);
    let sheet = sheet.with_base(url::Url::parse("https://example.com/assets/main.css").unwrap());
    assert_eq!(
        sheet.rules[0].declaration_hints.0.load(Ordering::Relaxed),
        0
    );
    let second = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    assert_eq!(
        second.rules[0].declarations.attr,
        sheet.rules[0]
            .declarations
            .iter()
            .any(|d| has_attr_call(&d.value))
    );
    assert_ne!(
        sheet.rules[0].declaration_hints.0.load(Ordering::Relaxed),
        0
    );
}

#[test]
fn singleton_and_promoted_buckets_preserve_order_and_ignore_duplicate_classes() {
    let dom = Dom::new();
    let sheet = Sheet::parse(
        ".one, .shared { color: red } .shared { width: 1px }
         .shared + .dest { color: blue } .shared { width: 2px }",
    );
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    assert!(matches!(styler.buckets.classes["one"], Bucket::One(_)));
    assert!(matches!(styler.buckets.classes["shared"], Bucket::Many(_)));
    assert!(styler.features.sibling);
    assert!(styler.sibling_buckets.classes.contains_key("dest"));
    let names: Vec<Arc<str>> = ["one", "shared", "one", "shared", "a", "b", "c", "d", "one"]
        .into_iter()
        .map(Arc::from)
        .collect();
    let mut entries = Vec::new();
    styler.buckets.for_each_class_candidate(&names, |list| {
        entries.extend(list.iter().map(|e| (e.rule, e.selector)));
    });
    assert_eq!(entries, [(0, 0), (0, 1), (1, 0), (3, 0)]);
}

#[test]
fn matched_features_equal_rescanning_without_leaking_between_elements() {
    let dom = Dom::new();
    let sheet = Sheet::parse(
        "body { --a: attr(title) } body { --b: calc(sibling-count() + 1); color: revert-layer }
         head::before { content: attr(title); width: revert; --c: sibling-index() }
         head { color: red } html { --d: sibling-index() }",
    );
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    let mut matched = Matched::default();
    let mut cache = MatchCache::default();
    let mut pool = Vec::new();
    for (id, expected) in [
        (dom.body, [true, true, true]),
        (dom.head, [false, false, false]),
        (dom.html, [false, true, false]),
        (dom.body, [true, true, true]),
    ] {
        matched_rules_into(
            &dom,
            &styler,
            id,
            true,
            false,
            &mut cache,
            &FxHashMap::default(),
            None,
            &mut matched,
            &mut pool,
        );
        let flags = matched.element_features;
        assert_eq!([flags.attr, flags.sibling, flags.revert], expected);
        assert_eq!(
            flags.attr,
            matched.element.iter().any(|(_, d)| has_attr_call(&d.value))
        );
        assert_eq!(
            flags.sibling,
            matched
                .element
                .iter()
                .any(|(_, d)| has_sibling_fn(&d.value))
        );
        assert_eq!(
            flags.revert,
            matched.element.iter().any(|(_, d)| says_revert(d))
        );
        if id == dom.head {
            assert!(!matched.parts.is_empty());
        }
    }
}

#[test]
fn function_checks_match_ascii_window_search_including_unicode_prefixes() {
    for text in [
        "",
        "a(",
        "calc(颜色 + AtTr(title))",
        "SIBLING-INDEX(",
        "éSiBlInG-CoUnT()",
        "attr (title)",
        "sibling-foo()",
        "函数(foo) var(名) calc(sibling-index())",
        "xattr(",
        "📝(📝(📝(📝(",
        "sibling-index(1) attr(x)",
    ] {
        let contains = |needle: &[u8]| {
            text.as_bytes()
                .windows(needle.len())
                .any(|w| w.eq_ignore_ascii_case(needle))
        };
        assert_eq!(has_attr_call(text), contains(b"attr("));
        assert_eq!(
            has_sibling_fn(text),
            contains(b"sibling-index(") || contains(b"sibling-count(")
        );
    }
}
