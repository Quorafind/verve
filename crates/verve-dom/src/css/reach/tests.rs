use super::*;
use crate::css::{Environment, Origin, Sheet, Styler};
use crate::dom::{ShadowMode, SlotAssignment};

fn rules(dom: &Dom, css: &str) -> Styler {
    Styler::new(
        &[(Origin::Author, &Sheet::parse(css), dom.document)],
        &Environment::default(),
    )
}

fn update(dom: &Dom, styler: &Styler, computed: &mut Computed, changed: &[NodeId]) -> usize {
    let refreshed = computed.refresh(dom, styler, 1, changed, &HashMap::new(), &HashMap::new());
    assert_eq!(
        computed.disagreements(&Computed::cascade(dom, styler)),
        Vec::<NodeId>::new()
    );
    refreshed.before.len()
}

fn update_pending(dom: &mut Dom, styler: &Styler, computed: &mut Computed) -> usize {
    let changes = dom.take_changes();
    let refreshed = computed.refresh(
        dom,
        styler,
        1,
        &changes.nodes,
        &changes.touched,
        &changes.child_from,
    );
    assert_eq!(
        computed.disagreements(&Computed::cascade(dom, styler)),
        Vec::<NodeId>::new()
    );
    refreshed.before.len()
}

#[test]
fn measured_query_units_follow_actual_sources_per_axis_and_keep_inheritance() {
    let mut dom = Dom::new();
    let inner = dom.create_element("section");
    dom.append(dom.body, inner);
    let [width, height, mixed, query, child] =
        ["wide", "high", "mixed", "query", "child"].map(|class| {
            let id = dom.create_element("div");
            dom.set_attr(id, "class", class);
            id
        });
    for id in [width, height, mixed, query] {
        dom.append(inner, id);
    }
    dom.append(width, child);
    dom.take_changes();
    let sheet = Sheet::parse(
        "
        body {container-type:size}
        section {container-type:inline-size}
        .wide {font-size:10cqw}
        .high {top:10cqh}
        .mixed {left:calc(1vw + 10cqw)}
        @container (min-width:450px) {.query {top:12px}}
    ",
    );
    let env = |width| Environment {
        width,
        height: 600.,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(800.));
    let mut computed = Computed::default();
    let refresh = |computed: &mut Computed, styler: &Styler| {
        let result = computed.refresh(&dom, styler, 1, &[], &HashMap::new(), &HashMap::new());
        assert!(computed.compare_fresh(&dom, styler).is_empty());
        result.before
    };
    refresh(&mut computed, &styler);
    assert!(
        computed.update_measured_containers(&[(dom.body, [650., 300.]), (inner, [400., 100.])])
    );
    refresh(&mut computed, &styler);
    assert_eq!(computed.get(child, "font-size"), Some("40px"));
    assert_eq!(computed.get(height, "top"), Some("30px"));
    assert!(!computed.viewport_changed(dom.html, &env(900.)));
    computed.media_changed(styler.set_environment(&env(900.), &dom).expect("media"));
    let first = refresh(&mut computed, &styler);
    assert!(!first.contains_key(&width) && !first.contains_key(&height));
    assert!(first.contains_key(&mixed) && first.contains_key(&query));
    assert_eq!(computed.get(mixed, "left"), Some("49px"));
    // 外部容器的宽度被内部容器遮蔽，内部容器又不提供高度。
    assert!(
        computed.update_measured_containers(&[(dom.body, [700., 300.]), (inner, [400., 150.])])
    );
    let same = refresh(&mut computed, &styler);
    assert!(!same.contains_key(&width) && !same.contains_key(&height));
    assert!(computed.update_measured_containers(&[(inner, [500., 150.])]));
    let resized = refresh(&mut computed, &styler);
    assert!(resized.contains_key(&width) && resized.contains_key(&child));
    assert!(!resized.contains_key(&height));
    assert_eq!(computed.get(child, "font-size"), Some("50px"));
    assert_eq!(computed.get(query, "top"), Some("12px"));
    assert!(computed.update_measured_containers(&[(dom.body, [700., 350.])]));
    let taller = refresh(&mut computed, &styler);
    assert!(!taller.contains_key(&width) && taller.contains_key(&height));
    assert_eq!(computed.get(height, "top"), Some("35px"));
}

#[test]
fn responsive_container_switch_rebinds_units_before_measurement() {
    let mut dom = Dom::new();
    let section = dom.create_element("section");
    let child = dom.create_element("div");
    dom.append(dom.body, section);
    dom.append(section, child);
    dom.take_changes();
    let sheet = Sheet::parse(
        "body {container-type:size}
         div {top:10cqw}
         @media(min-width:850px) { section {container-type:inline-size;width:300px} }",
    );
    let env = |width| Environment {
        width,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(800.));
    let mut computed = Computed::default();
    let refresh = |computed: &mut Computed, styler: &Styler| {
        let update = computed.refresh(&dom, styler, 1, &[], &HashMap::new(), &HashMap::new());
        assert!(computed.compare_fresh(&dom, styler).is_empty());
        update.before.contains_key(&child)
    };
    refresh(&mut computed, &styler);
    let original = computed.clone();
    assert!(original.shares_container_measurements(&computed));
    assert!(computed.update_measured_containers(&[(dom.body, [600., 200.])]));
    assert!(!original.shares_container_measurements(&computed));
    refresh(&mut computed, &styler);
    assert_eq!(computed.get(child, "top"), Some("60px"));
    for (width, expected, visited) in [
        (900., "30px", true),
        // 不能越过尚无实测的 section 去复用 body 的实测宽度。
        (910., "30px", true),
        (800., "60px", true),
        (790., "60px", false),
    ] {
        let next = env(width);
        assert!(!computed.viewport_changed(dom.html, &next));
        computed.media_changed(styler.set_environment(&next, &dom).expect("media"));
        assert_eq!(refresh(&mut computed, &styler), visited);
        assert_eq!(computed.get(child, "top"), Some(expected));
    }
}

#[test]
fn unrelated_class_token_skips_has_but_keeps_siblings_and_descendants() {
    let mut dom = Dom::new();
    let item = dom.create_element("div");
    let child = dom.create_element("span");
    let next = dom.create_element("input");
    dom.append(dom.body, item);
    dom.append(item, child);
    dom.append(dom.body, next);
    let styler = rules(
        &dom,
        ":root:has(.nav) { width: 33px }
         .local { width: 7px }
         .local span { width: 8px }
         [class~=local] + input { width: 9px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(item, "local");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 3);
    assert_eq!(computed.get(item, "width"), Some("7px"));
    assert_eq!(computed.get(child, "width"), Some("8px"));
    assert_eq!(computed.get(next, "width"), Some("9px"));
    dom.remove_class_token(item, "local");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 3);
}

#[test]
fn class_token_keeps_nested_has_and_raw_class_attribute_dependencies() {
    for selector in [
        ":root:has(.Nav)",
        ":root:has(:is(:where(.Nav)))",
        ":root:has(:nth-child(1 of .Nav))",
        ":root:has(:is([class*=av]))",
    ] {
        let mut dom = Dom::new();
        let input = dom.create_element("input");
        dom.append(dom.body, input);
        let styler = rules(&dom, &format!("{selector} {{ width: 33px }}"));
        let mut computed = Computed::default();
        update_pending(&mut dom, &styler, &mut computed);
        dom.add_class_token(input, "Nav");
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(dom.html, "width"), Some("33px"), "{selector}");
        dom.remove_class_token(input, "Nav");
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(dom.html, "width"), None, "{selector}");
    }
}

#[test]
fn class_token_preserves_reverse_sibling_has_and_mixed_changes() {
    let mut dom = Dom::new();
    let first = dom.create_element("div");
    let next = dom.create_element("input");
    dom.append(dom.body, first);
    dom.append(dom.body, next);
    let styler = rules(
        &dom,
        "div:has(+ :is(.nav)) { width: 17px }
         :root:has([data-on]) { height: 21px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(next, "nav");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(first, "width"), Some("17px"));
    dom.remove_class_token(next, "nav");
    dom.add_class_token(next, "local");
    assert_eq!(dom.touch_of(next), None);
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(first, "width"), None);
    dom.set_attr(next, "data-on", "");
    dom.remove_class_token(next, "local");
    assert_eq!(dom.touch_of(next), None);
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(dom.html, "height"), Some("21px"));
}

#[test]
fn unrelated_hover_anchor_does_not_expand_has_to_the_whole_document() {
    let mut dom = Dom::new();
    let leaf = dom.create_element("span");
    dom.append(dom.body, leaf);
    for _ in 0..20 {
        let other = dom.create_element("div");
        dom.append(dom.body, other);
    }
    for selector in [":root:has(.x)", ":has(.x)"] {
        let styler = rules(
            &dom,
            &format!("{selector} {{ width: 12px }} :hover + .item .label {{ color: red }}"),
        );
        let mut computed = Computed::default();
        update(&dom, &styler, &mut computed, &[]);
        dom.set_attr(leaf, "class", "other");
        let visits = update(&dom, &styler, &mut computed, &[leaf]);
        assert_eq!(visits, if selector.starts_with(":root") { 2 } else { 3 });
        dom.set_attr(leaf, "class", "x");
        update(&dom, &styler, &mut computed, &[leaf]);
        assert_eq!(computed.get(dom.html, "width"), Some("12px"));
        dom.set_attr(leaf, "class", "");
    }
}

#[test]
fn descendant_has_does_not_expand_an_unrelated_sibling_branch() {
    let mut dom = Dom::new();
    for _ in 0..24 {
        let other = dom.create_element("div");
        dom.append(dom.body, other);
    }
    let leaf = dom.create_element("input");
    dom.append(dom.body, leaf);
    let styler = rules(
        &dom,
        "
        :has(> svg) { width: 3px }
        .tracker:has(+ .active) { height: 4px }
    ",
    );
    let mut computed = Computed::default();
    update(&dom, &styler, &mut computed, &[]);
    dom.set_attr(leaf, "class", "active");
    // 输入框及其 body、html 祖先。前面的 24 个 div 均不是 tracker。
    assert_eq!(update(&dom, &styler, &mut computed, &[leaf]), 3);
}

#[test]
fn sibling_has_keeps_chains_lists_nested_and_unqualified_subjects() {
    let mut dom = Dom::new();
    let first = dom.create_element("div");
    let middle = dom.create_element("div");
    let last = dom.create_element("div");
    dom.set_attr(first, "class", "tracker");
    dom.set_attr(middle, "class", "middle");
    dom.append(dom.body, first);
    dom.append(dom.body, middle);
    dom.append(dom.body, last);
    for selector in [
        ".tracker:has(> svg, + .middle + .active)",
        ".tracker:not(:is(:not(:has(~ .active))))",
        ":has(~ .active)",
        ":nth-child(1 of :has(~ .active))",
    ] {
        let styler = rules(&dom, &format!("{selector} {{ width: 7px }}"));
        let mut computed = Computed::default();
        update(&dom, &styler, &mut computed, &[]);
        assert_eq!(computed.get(first, "width"), None, "{selector}");
        dom.set_attr(last, "class", "active");
        update(&dom, &styler, &mut computed, &[last]);
        assert_eq!(computed.get(first, "width"), Some("7px"), "{selector}");
        dom.set_attr(last, "class", "");
        update(&dom, &styler, &mut computed, &[last]);
    }
}

#[test]
fn removing_a_sibling_reaches_the_preceding_has_subject() {
    let mut dom = Dom::new();
    let first = dom.create_element("div");
    dom.append(dom.body, first);
    let input = dom.create_element("input");
    dom.append(dom.body, input);
    let styler = rules(&dom, "div:has(+ input) { width: 17px }");
    let mut computed = Computed::default();
    update(&dom, &styler, &mut computed, &[]);
    assert_eq!(computed.get(first, "width"), Some("17px"));
    dom.detach(input);
    let touched = HashMap::from([(dom.body, Touch::Children)]);
    let from = HashMap::from([(dom.body, 1)]);
    computed.refresh(&dom, &styler, 1, &[dom.body], &touched, &from);
    assert_eq!(computed.get(first, "width"), None);
    assert!(
        computed
            .disagreements(&Computed::cascade(&dom, &styler))
            .is_empty()
    );
}

#[test]
fn has_in_multiple_positions_still_reaches_descendants_and_siblings() {
    let mut dom = Dom::new();
    let parent = dom.create_element("div");
    let leaf = dom.create_element("span");
    let desc = dom.create_element("span");
    let next = dom.create_element("div");
    dom.append(dom.body, parent);
    dom.append(parent, leaf);
    dom.append(parent, desc);
    dom.append(dom.body, next);
    dom.set_attr(parent, "class", "parent");
    dom.set_attr(desc, "class", "desc");
    dom.set_attr(next, "class", "next");
    let styler = rules(
        &dom,
        "
        .parent:has(.x) .desc { width: 11px }
        .parent:not(:has(.x)) + .next { height: 12px }
        .parent:has(.x) ~ .next:not(:has(.missing)) { width: 13px }
        .parent:is(:has(.x)) > .desc { height: 14px }
    ",
    );
    let mut computed = Computed::default();
    update(&dom, &styler, &mut computed, &[]);
    assert_eq!(computed.get(next, "height"), Some("12px"));
    dom.set_attr(leaf, "class", "x");
    update(&dom, &styler, &mut computed, &[leaf]);
    assert_eq!(computed.get(desc, "width"), Some("11px"));
    assert_eq!(computed.get(desc, "height"), Some("14px"));
    assert_eq!(computed.get(next, "width"), Some("13px"));
    assert_eq!(computed.get(next, "height"), None);
}

#[test]
fn simultaneous_state_change_can_promote_a_has_subject_to_whole() {
    let mut dom = Dom::new();
    let leaf = dom.create_element("span");
    dom.append(dom.body, leaf);
    let styler = rules(
        &dom,
        "body:has(.x) { width: 1px } body:hover span { height: 2px }",
    );
    let touched = HashMap::from([(dom.body, Touch::Subject)]);
    for changed in [[leaf, dom.body], [dom.body, leaf]] {
        let reached = roots(
            &dom,
            styler.features(),
            false,
            &changed,
            &touched,
            &HashMap::new(),
            None,
        );
        assert_eq!(reached, [(dom.body, RootMode::Whole)]);
    }
}

#[test]
fn root_has_shape_uses_the_owning_document_not_shadow_or_top_level_only() {
    let mut dom = Dom::new();
    let frame = dom.create_element("iframe");
    dom.append(dom.body, frame);
    let document = dom.ensure_iframe_document(frame).expect("frame document");
    let html = dom.children(document)[0];
    let host = dom.create_element("div");
    dom.append(dom.body, host);
    let shadow = dom
        .attach_shadow(host, ShadowMode::Open, false, SlotAssignment::Named)
        .expect("shadow");
    let child = dom.create_element("span");
    dom.append(shadow, child);
    let styler = rules(&dom, ":root:has(.x) { width: 1px }");
    let features = styler.features();
    assert!(features.is_has_subject(&dom, dom.html));
    assert!(features.is_has_subject(&dom, html));
    assert!(!features.is_has_subject(&dom, dom.body));
    assert!(!features.is_has_subject(&dom, child));
}
