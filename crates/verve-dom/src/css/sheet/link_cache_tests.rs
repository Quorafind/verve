use super::*;

const ORIGIN: &str = "https://example.org";
const CSS: &str = ".a { background-image: url(logo.png) }";

#[test]
fn rule_hints_preserve_selector_order_and_ancestor_tokens() {
    let sheet = Sheet::parse(
        ".only:hover { color: red } .parent .child, .other:active, #p.tag > span { color: blue }",
    );
    assert!(matches!(sheet.rules[0].hints, SelectorHints::One(_)));
    assert!(sheet.rules[0].hints()[0].pointer);
    let hints = sheet.rules[1].hints();
    assert_eq!(hints.len(), 3);
    assert_eq!(
        hints.iter().map(|h| h.pointer).collect::<Vec<_>>(),
        [false, true, false]
    );
    assert_eq!(
        hints.iter().map(|h| h.required.len()).collect::<Vec<_>>(),
        [1, 0, 2]
    );
}

#[test]
fn linked_declarations_keep_utf8_and_embedded_semicolons() {
    let text = r#"a { content: "汉字;😀"; --x: uRl(raw); background-image: URL(icon.png); }"#;
    let sheet = Sheet::from_link(
        text.into(),
        url::Url::parse("https://cdn.test/a/main.css").unwrap(),
    );
    let fields = &sheet.rules[0].declarations;
    assert_eq!(fields[0].value, r#""汉字;😀""#);
    assert!(!names_address(&fields[1]));
    assert!(fields[2].value.contains("https://cdn.test/a/icon.png"));
    for (value, expected) in [
        ("中文(😀)", false),
        ("var(--a, ImAge-SeT('a.png' 1x))", true),
        ("linear-gradient(red,blue)", false),
        ("x(漢字) UrL(icon.png)", true),
    ] {
        assert_eq!(
            names_address(&Declaration {
                name: "background-image".into(),
                value: value.into(),
                important: false,
            }),
            expected
        );
    }
}

#[test]
fn link_cache_shares_rules_but_not_document_versions_or_mutations() {
    fn shared<T: Send + Sync + Clone>() {}
    shared::<LinkSheetCache>();
    let cache = LinkSheetCache::default();
    let url = url::Url::parse("https://cdn.test/a/main.css").unwrap();
    let mut first = cache.parse(ORIGIN, &url, CSS.into());
    let next = cache.clone().parse(ORIGIN, &url, CSS.into());
    assert_ne!(first.id(), next.id());
    assert!(Arc::ptr_eq(&first.rules, &next.rules));
    assert!(Arc::ptr_eq(&first.rules[0], &next.rules[0]));
    assert!(Arc::ptr_eq(&first.source, &next.source));

    first.set_scope_root(Some(12));
    Arc::make_mut(&mut Arc::make_mut(&mut first.rules)[0])
        .declarations
        .clear();
    assert!(!Arc::ptr_eq(&first.rules, &next.rules));
    let third = cache.parse(ORIGIN, &url, CSS.into());
    assert_eq!(third.scope_root(), None);
    assert!(
        third.rules[0].declarations[0]
            .value
            .contains("https://cdn.test/a/logo.png")
    );
    assert!(Arc::ptr_eq(&next.rules[0], &third.rules[0]));
}

#[test]
fn link_cache_checks_profile_origin_response_url_and_complete_source() {
    let cache = LinkSheetCache::default();
    let url = url::Url::parse("https://cdn.test/a/main.css").unwrap();
    let first = cache.parse(ORIGIN, &url, CSS.into());
    let redirected = url.join("../b/main.css").unwrap();
    for other in [
        LinkSheetCache::default().parse(ORIGIN, &url, CSS.into()),
        cache.parse("https://sub.example.org", &url, CSS.into()),
        cache.parse(ORIGIN, &redirected, CSS.into()),
        cache.parse(ORIGIN, &url, CSS.replace("logo", "icon").into()),
    ] {
        assert!(!Arc::ptr_eq(&first.rules[0], &other.rules[0]));
    }
    let opaque = cache.parse("null", &url, CSS.into());
    let another = cache.parse("null", &url, CSS.into());
    assert!(!Arc::ptr_eq(&opaque.rules[0], &another.rules[0]));
    let changed = cache.parse(ORIGIN, &url, CSS.replace("logo", "icon").into());
    assert!(
        changed.rules[0].declarations[0]
            .value
            .contains("https://cdn.test/a/icon.png")
    );
}

#[test]
fn link_cache_charges_expanded_selectors_and_copied_conditions() {
    let url = url::Url::parse("https://cdn.test/expanded.css").unwrap();
    let long = "a".repeat(8192);
    // 原文很小，但每条子规则各自保存展开的父选择器或外层条件。
    for (outer, inner, count) in [
        (format!(".{long}"), "&.x{color:red}", 128),
        (format!(".{long}"), "@media all{color:red}", 128),
        (format!("@media ({long})"), ".x{color:red}", 1024),
        (
            format!("@container {long} (width > 0px)"),
            ".x{color:red}",
            1024,
        ),
        (format!("@scope (.{long})"), ".x{color:red}", 2),
    ] {
        let cache = LinkSheetCache::default();
        let text: Arc<str> = format!("{outer}{{{}}}", inner.repeat(count)).into();
        assert!(text.len() < LinkSheetCache::MAX_SINGLE);
        let sheet = cache.parse(ORIGIN, &url, text);
        assert_eq!(sheet.rules.len(), count);
        assert!(cache.0.lock().unwrap().is_empty());
    }
    let cache = LinkSheetCache::default();
    let namespaced = "@namespace x 'urn:test'; [x|class] { color: red }";
    let sheet = cache.parse(ORIGIN, &url, namespaced.into());
    assert_eq!(sheet.rules.len(), 1);
    assert!(cache.0.lock().unwrap().is_empty());
}

#[test]
fn link_cache_keeps_ordinary_media_and_nested_rules() {
    let cache = LinkSheetCache::default();
    let url = url::Url::parse("https://cdn.test/media.css").unwrap();
    let text = "@media (min-width: 30em) { .card { &.active { color: red } } }";
    let first = cache.parse(ORIGIN, &url, text.into());
    let second = cache.parse(ORIGIN, &url, text.into());
    assert_eq!(first.rules.len(), 1);
    assert_eq!(first.rules[0].media.len(), 1);
    assert!(Arc::ptr_eq(&first.rules[0], &second.rules[0]));
}

#[test]
fn link_cache_evicts_least_recently_used_and_skips_oversize_sources() {
    let cache = LinkSheetCache::default();
    let url = |i| url::Url::parse(&format!("https://cdn.test/{i}.css")).unwrap();
    let first = cache.parse(ORIGIN, &url(0), CSS.into());
    let second = cache.parse(ORIGIN, &url(1), CSS.into());
    for i in 2..LinkSheetCache::MAX_ENTRIES {
        cache.parse(ORIGIN, &url(i), CSS.into());
    }
    cache.parse(ORIGIN, &url(0), CSS.into());
    cache.parse(ORIGIN, &url(LinkSheetCache::MAX_ENTRIES), CSS.into());
    let kept = cache.parse(ORIGIN, &url(0), CSS.into());
    let evicted = cache.parse(ORIGIN, &url(1), CSS.into());
    assert!(Arc::ptr_eq(&kept.rules[0], &first.rules[0]));
    assert!(!Arc::ptr_eq(&evicted.rules[0], &second.rules[0]));

    let large: Arc<str> = format!("{CSS}{}", " ".repeat(LinkSheetCache::MAX_SINGLE)).into();
    let a = cache.parse(ORIGIN, &url(0), large.clone());
    let b = cache.parse(ORIGIN, &url(0), large);
    assert!(!Arc::ptr_eq(&a.rules[0], &b.rules[0]));
}
