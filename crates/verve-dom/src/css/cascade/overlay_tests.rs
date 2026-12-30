use super::*;
use crate::css::{Environment, Sheet};

fn opacity(value: &str) -> Arc<Style> {
    let mut style = Style::new();
    style.insert("opacity".to_string(), value.to_string());
    Arc::new(style)
}

fn refresh(computed: &mut Computed, dom: &Dom, key: u64, css: &str) {
    let sheet = Sheet::parse(css);
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    computed.refresh(dom, &styler, key, &[], &HashMap::new(), &HashMap::new());
}

#[test]
fn equal_samples_keep_identity_and_changes_are_sorted() {
    let mut computed = Computed::default();
    let old = opacity("1");
    assert_eq!(
        computed.set_overlay(HashMap::from([
            (8, old.clone()),
            (3, opacity("0")),
            (5, opacity("1"))
        ])),
        [3, 5, 8]
    );
    assert_eq!(
        computed.set_overlay(HashMap::from([
            (8, opacity("1")),
            (3, opacity("1")),
            (1, opacity("0"))
        ])),
        [1, 3, 5]
    );
    assert!(Arc::ptr_eq(computed.style_arc(8).unwrap(), &old));
    assert_eq!(computed.set_overlay(HashMap::new()), [1, 3, 8]);
    assert!(computed.style_arc(8).is_none());
}

#[test]
fn pseudo_samples_preserve_snapshots_and_restore_removed_styles() {
    let dom = Dom::new();
    let mut computed = Computed::default();
    refresh(
        &mut computed,
        &dom,
        1,
        "body::before {content:'a'} body::after {content:'b'}",
    );
    let before = (dom.body, PseudoElement::Before);
    let after = (dom.body, PseudoElement::After);
    let sample = |value| HashMap::from([(before, opacity(value)), (after, opacity("0"))]);
    assert_eq!(computed.set_pseudo_overlay(sample("0")), [dom.body]);
    let old = Arc::clone(computed.pseudo());
    assert!(computed.set_pseudo_overlay(sample("0")).is_empty());
    assert!(Arc::ptr_eq(computed.pseudo(), &old));
    assert_eq!(computed.set_pseudo_overlay(sample("1")), [dom.body]);
    assert_eq!(old[&before].style, opacity("0"));
    assert_eq!(computed.pseudo()[&before].style, opacity("1"));
    let addr = Arc::as_ptr(computed.pseudo());
    assert_eq!(
        computed.set_pseudo_overlay(HashMap::from([(after, opacity("0"))])),
        [dom.body]
    );
    assert_eq!(addr, Arc::as_ptr(computed.pseudo()));
    assert!(Arc::ptr_eq(
        &computed.pseudo()[&before].style,
        &computed.cascaded_pseudo_map()[&before].style
    ));
    assert_eq!(computed.set_pseudo_overlay(HashMap::new()), [dom.body]);
    assert!(Arc::ptr_eq(
        computed.pseudo(),
        computed.cascaded_pseudo_map()
    ));
}

#[test]
fn unchanged_overlay_tracks_generated_content_after_full_refresh() {
    let dom = Dom::new();
    let mut computed = Computed::default();
    let key = (dom.body, PseudoElement::Before);
    let sample = || HashMap::from([(key, opacity("0"))]);
    refresh(&mut computed, &dom, 1, "body::before {content:'a'}");
    computed.set_pseudo_overlay(sample());
    let old = Arc::clone(computed.pseudo());
    refresh(&mut computed, &dom, 2, "body::before {content:'b'}");
    assert!(computed.set_pseudo_overlay(sample()).is_empty());
    assert_ne!(old[&key].content, computed.pseudo()[&key].content);
    assert_eq!(
        computed.pseudo()[&key].content,
        computed.cascaded_pseudo_map()[&key].content
    );
    refresh(&mut computed, &dom, 3, "body {color:blue}");
    assert!(computed.set_pseudo_overlay(sample()).is_empty());
    assert!(!computed.pseudo().contains_key(&key));
}
