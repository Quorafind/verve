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
fn tail_insert_prunes_unchanged_subject_position_readers() {
    let mut dom = Dom::new();
    let host = dom.create_element("div");
    dom.append(dom.body, host);
    for _ in 0..64 {
        let child = dom.create_element("span");
        dom.append(host, child);
    }
    let styler = rules(
        &dom,
        ".pagination > :nth-last-child(2) { width: 1px }
         :is(.danger .box):last-of-type { width: 2px }
         .bento > div:last-of-type { width: 3px }
         .pillar:not(.border .pillar:last-child) { width: 4px }
         div:last-child { height: 5px } div { height: 5px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(host, "height"), Some("5px"));
    let appended = dom.create_element("div");
    dom.append(dom.body, appended);
    let visited = update_pending(&mut dom, &styler, &mut computed);
    assert!(visited <= 3, "tail insertion visited {visited} nodes");
    dom.detach(appended);
    let visited = update_pending(&mut dom, &styler, &mut computed);
    assert!(visited <= 3, "tail removal visited {visited} nodes");
}

#[test]
fn tail_insert_keeps_independent_first_class_below_pruned_subject() {
    let mut dom = Dom::new();
    let host = dom.create_element("section");
    let middle = dom.create_element("div");
    let leaf = dom.create_element("span");
    dom.append(dom.body, host);
    dom.append(host, middle);
    dom.append(middle, leaf);
    for _ in 0..32 {
        let sibling = dom.create_element("span");
        dom.append(middle, sibling);
    }
    let styler = rules(
        &dom,
        "section:last-child { height: 5px } section { height: 5px }
         span:is([class=loaded]) { width: 21px }
         [class^=other] span { width: 33px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(leaf, "width"), None);

    // 祖先失去末项身份但计算值不变，后代仍有独立的样式变更。
    let appended = dom.create_element("aside");
    dom.append(dom.body, appended);
    dom.add_class_token(leaf, "loaded");
    let visited = update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(host, "height"), Some("5px"));
    assert_eq!(computed.get(leaf, "width"), Some("21px"));
    assert!(
        visited <= 4,
        "tail insertion and class change visited {visited} nodes"
    );
}

#[test]
fn tail_insert_propagates_variables_inheritance_generated_content_and_style_queries() {
    use crate::css::{ContentItem, PseudoElement};

    let mut dom = Dom::new();
    let host = dom.create_element("section");
    let child = dom.create_element("span");
    dom.append(dom.body, host);
    dom.append(host, child);
    let styler = rules(
        &dom,
        "section { container-name: card; --size: 10px; color: rgb(1, 2, 3) }
         section:last-child { --size: 20px; color: blue }
         section:last-child::before { content: 'last' }
         span { width: var(--size) }
         @container card style(--size: 20px) { span { height: 33px } }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("20px"));
    assert_eq!(computed.get(child, "height"), Some("33px"));
    let part = (host, PseudoElement::Before);
    assert_eq!(
        computed.pseudo()[&part].content,
        vec![ContentItem::Text("last".into())]
    );
    let appended = dom.create_element("div");
    dom.append(dom.body, appended);
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("10px"));
    assert_eq!(computed.get(child, "color"), Some("rgb(1, 2, 3)"));
    assert_eq!(computed.get(child, "height"), None);
    assert!(!computed.pseudo().contains_key(&part));
    dom.detach(appended);
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), Some("33px"));
}

#[test]
fn tail_insert_keeps_indirect_position_readers_even_after_subject_hits() {
    for rule in [
        "section:last-child span { width: 9px }",
        ":is(section:last-child span) { width: 9px }",
        ":where(:not(:not(section:last-of-type span))) { width: 9px }",
        "section:nth-last-child(1 of section) span { width: 9px }",
        "section:has(> span):last-child span { width: 9px }",
        "@scope (section:last-child) { span { width: 9px } }",
    ] {
        let mut dom = Dom::new();
        let host = dom.create_element("section");
        let child = dom.create_element("span");
        dom.append(dom.body, host);
        dom.append(host, child);
        let styler = rules(
            &dom,
            &format!(
                "section:last-of-type, section:last-child {{ height: 1px }}
                 section {{ height: 1px }} {rule}"
            ),
        );
        let mut computed = Computed::default();
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(child, "width"), Some("9px"), "{rule}");
        let appended = dom.create_element("section");
        dom.append(dom.body, appended);
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(child, "width"), None, "{rule}");
        dom.detach(appended);
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(child, "width"), Some("9px"), "{rule}");
    }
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
fn replacing_a_nonempty_text_run_does_not_revisit_unrelated_siblings() {
    let mut dom = Dom::new();
    let label = dom.create_element("span");
    dom.append(dom.body, label);
    dom.set_text(label, "225M+");
    for _ in 0..48 {
        let sibling = dom.create_element("aside");
        dom.append(dom.body, sibling);
    }
    let styler = rules(
        &dom,
        ":root:has(span:empty) aside { width: 5px }
         span.active ~ aside { height: 17px } span { color: green }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    for text in ["226M+", "226M+", "450M+"] {
        let old = dom.children(label)[0];
        dom.set_text(label, text);
        let fresh = dom.children(label)[0];
        assert_ne!(old, fresh);
        assert!(!dom.is_connected(old));
        assert_eq!(update_pending(&mut dom, &styler, &mut computed), 2);
        assert_eq!(computed.get(fresh, "color"), computed.get(label, "color"));
    }
    let current = dom.children(label)[0];
    dom.set_text(current, "451M+");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
    let sibling = dom.children(dom.body)[1];
    dom.set_text(label, "550M+");
    dom.set_text(dom.children(label)[0], "");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(sibling, "width"), Some("5px"));
    dom.set_text(label, "one");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(sibling, "width"), None);
    dom.set_text(label, "two");
    dom.add_class_token(label, "active");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(sibling, "height"), Some("17px"));
    dom.remove_class_token(label, "active");
    dom.set_text(label, "three");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(sibling, "height"), None);
}

#[test]
fn changing_strong_direction_keeps_dir_and_reverse_dependencies() {
    let mut dom = Dom::new();
    let label = dom.create_element("span");
    let next = dom.create_element("aside");
    dom.set_attr(label, "dir", "auto");
    dom.append(dom.body, label);
    dom.append(dom.body, next);
    dom.set_text(label, "one");
    let styler = rules(&dom, "span:dir(rtl) + aside { width: 31px }");
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_text(label, "שלום");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(next, "width"), Some("31px"));
}

#[test]
fn a_root_metadata_update_only_descends_when_needed() {
    let mut dom = Dom::new();
    let parent = dom.create_element("div");
    let text = dom.create_element("span");
    dom.append(dom.body, parent);
    dom.append(parent, text);
    let styler = rules(
        &dom,
        "html[data-big] { font-size: 30px } body { font-size: 10px }
         html[data-other] span { height: 7px } span { font-size: 2rem }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_attr(dom.html, "data-ready", "");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
    dom.set_attr(dom.html, "data-big", "");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(text, "font-size"), Some("60px"));
    dom.set_attr(dom.html, "data-other", "");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(text, "height"), Some("7px"));
}

#[test]
fn unobserved_attributes_only_refresh_their_host_and_generated_content() {
    use crate::css::{ContentItem, PseudoElement};

    let mut dom = Dom::new();
    let host = dom.create_element("section");
    let next = dom.create_element("aside");
    dom.append(dom.body, host);
    dom.append(dom.body, next);
    for _ in 0..64 {
        let child = dom.create_element("span");
        dom.append(host, child);
    }
    let styler = rules(
        &dom,
        ":root:has([data-other]) { width: 11px }
         [aria-expanded] + aside { width: 12px }
         section::before { content: attr(data-label) }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    for value in ["first", "second"] {
        dom.set_attr(host, "data-label", value);
        assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
        let generated = &computed.pseudo()[&(host, PseudoElement::Before)];
        assert_eq!(generated.content, vec![ContentItem::Text(value.into())]);
    }
    dom.remove_attr(host, "data-label");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
    dom.set_attr(host, "aria-label", "text");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
}

#[test]
fn attribute_values_still_propagate_inherited_and_explicitly_inherited_properties() {
    let mut dom = Dom::new();
    let host = dom.create_element("section");
    let child = dom.create_element("span");
    dom.append(dom.body, host);
    dom.append(host, child);
    let styler = rules(
        &dom,
        "section { width: attr(data-w px, 1px); color: attr(data-ink type(<color>), red) }
         span { width: inherit }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_attr(host, "data-w", "42");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("42px"));
    dom.set_attr(host, "data-ink", "rgb(3, 4, 5)");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "color"), Some("rgb(3, 4, 5)"));
}

#[test]
fn metadata_selectors_keep_nested_reverse_and_sibling_dependencies() {
    let mut dom = Dom::new();
    let first = dom.create_element("div");
    let host = dom.create_element("section");
    let next = dom.create_element("aside");
    dom.append(dom.body, first);
    dom.append(dom.body, host);
    dom.append(dom.body, next);
    let styler = rules(
        &dom,
        "div:has(+ :where(:is([ARIA-EXPANDED]))) { width: 11px }
         :root:has(:nth-child(1 of [*|data-nth])) { width: 12px }
         [data-nth] { width: 15px }
         :not(:not([aria-hidden])) + aside { width: 13px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_attr(host, "ARIA-expanded", "true");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(first, "width"), Some("11px"));
    dom.remove_attr(host, "aria-expanded");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(first, "width"), None);
    dom.set_attr(host, "data-nth", "");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(dom.html, "width"), Some("12px"));
    dom.set_attr(host, "aria-hidden", "true");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(next, "width"), Some("13px"));
}

#[test]
fn metadata_selectors_keep_scope_boundaries_and_mixed_writes() {
    let mut dom = Dom::new();
    let host = dom.create_element("section");
    let inner = dom.create_element("div");
    let child = dom.create_element("span");
    dom.append(dom.body, host);
    dom.append(host, inner);
    dom.append(inner, child);
    let styler = rules(
        &dom,
        ":root:has([data-other]) { height: 1px }
         @scope ([data-panel]) to ([data-stop]) { span { width: 14px } }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_attr(host, "data-panel", "");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 3);
    assert_eq!(computed.get(child, "width"), Some("14px"));
    dom.set_attr(inner, "data-stop", "");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), None);
    dom.remove_attr(inner, "data-stop");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("14px"));
    dom.set_attr(host, "data-other", "");
    dom.remove_attr(host, "data-panel");
    assert_eq!(dom.touch_of(host), None);
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), None);
}

#[test]
fn row_class_and_width_updates_preserve_independent_text_work() {
    let mut dom = Dom::new();
    let row = dom.create_element("div");
    dom.set_attr(row, "class", "row");
    dom.append(dom.body, row);
    let label = dom.create_element("span");
    dom.append(row, label);
    dom.set_text(label, "one");
    for _ in 0..64 {
        let button = dom.create_element("button");
        dom.append(row, button);
    }
    let styler = rules(
        &dom,
        ".row { height: 10px } .row.changed { height: 20px }
         .row button { width: 42px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    for (class, width, height, text) in [
        ("row changed", "101px", "20px", "two"),
        ("row", "102px", "10px", "three"),
    ] {
        dom.set_attr(row, "class", class);
        dom.set_style(row, "width", width);
        dom.set_text(label, text);
        let visited = update_pending(&mut dom, &styler, &mut computed);
        assert!(visited <= 3, "{class} visited {visited} nodes");
        assert_eq!(computed.get(row, "width"), Some(width));
        assert_eq!(computed.get(row, "height"), Some(height));
    }
}

#[test]
fn row_class_delta_checks_both_sides_and_preserves_observer_values() {
    use crate::dom::Mutation;

    let mut dom = Dom::new();
    let row = dom.create_element("section");
    dom.append(dom.body, row);
    dom.set_attr(row, "class", "row  end");
    let _ = dom.take_changes();
    dom.record_mutations = true;
    dom.set_attr(row, "class", "row changed end");
    assert_eq!(dom.touch_of(row), Some(Touch::class_token("changed")));
    assert_eq!(
        dom.take_mutations(),
        vec![Mutation::Attributes {
            target: row,
            name: "class".into(),
            old: Some("row  end".into()),
        }]
    );
    let _ = dom.take_changes();
    dom.set_style(row, "width", "5px");
    dom.set_attr(row, "class", "row end");
    assert!(matches!(dom.touch_of(row), Some(Touch::ClassAndStyle(_))));
    dom.set_attr(row, "class", "other row end");
    assert_eq!(dom.touch_of(row), None);
    dom.set_style(row, "width", "6px");
    assert_eq!(dom.touch_of(row), None);
    let _ = dom.take_changes();
    // 长度相差一项，但共同前缀后的尾部也变化了。
    dom.set_attr(row, "class", "other row changed new");
    assert_eq!(dom.touch_of(row), None);
    let _ = dom.take_changes();
    dom.set_attr(row, "class", "other changed row new");
    assert_eq!(dom.touch_of(row), None);
}

#[test]
fn row_class_after_inline_refresh_keeps_explicit_inheritance() {
    let mut dom = Dom::new();
    let row = dom.create_element("section");
    let child = dom.create_element("span");
    dom.append(dom.body, row);
    dom.append(row, child);
    dom.set_attr(row, "class", "row");
    let styler = rules(
        &dom,
        ".row { height: 10px } .changed { height: 30px } span { width: inherit }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);

    dom.set_attr(row, "style", "width: 42px");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("42px"));

    // 本轮只有父节点脏，不能沿用上轮纯内联写入的选择器匹配结果。
    dom.set_attr(row, "style", "width: 84px");
    dom.set_attr(row, "class", "row changed");
    assert!(matches!(dom.touch_of(row), Some(Touch::ClassAndStyle(_))));
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(row, "height"), Some("30px"));
    assert_eq!(computed.get(row, "width"), Some("84px"));
    assert_eq!(computed.get(child, "width"), Some("84px"));
}

#[test]
fn row_class_and_style_keep_nonlocal_selectors_and_inheritance() {
    for selector in [
        ".changed > span",
        ".changed + aside",
        "section:has(+ .changed)",
        "[class='row  end'] + aside",
        "[style] > span",
        ":root:has([style])",
    ] {
        let mut dom = Dom::new();
        let first = dom.create_element("section");
        let row = dom.create_element("div");
        let child = dom.create_element("span");
        let next = dom.create_element("aside");
        dom.append(dom.body, first);
        dom.append(dom.body, row);
        dom.append(row, child);
        dom.append(dom.body, next);
        dom.set_attr(row, "class", "row  end");
        let styler = rules(&dom, &format!("{selector} {{ height: 21px }}"));
        let mut computed = Computed::default();
        update_pending(&mut dom, &styler, &mut computed);
        dom.set_attr(row, "class", "row changed end");
        dom.set_style(row, "width", "9px");
        update_pending(&mut dom, &styler, &mut computed);
        dom.remove_attr(row, "style");
        dom.set_attr(row, "class", "row  end");
        update_pending(&mut dom, &styler, &mut computed);
    }

    let mut dom = Dom::new();
    let row = dom.create_element("div");
    let child = dom.create_element("span");
    dom.append(dom.body, row);
    dom.append(row, child);
    dom.set_attr(row, "class", "row");
    let styler = rules(
        &dom,
        ".changed { --size: 22px } span { height: var(--size); width: inherit }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_style(row, "width", "33px");
    dom.set_attr(row, "class", "changed row");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("33px"));
    assert_eq!(computed.get(child, "height"), Some("22px"));
}

#[test]
fn direct_class_and_attribute_subjects_only_refresh_their_own_style() {
    let mut dom = Dom::new();
    let panel = dom.create_element("section");
    let sibling = dom.create_element("aside");
    dom.append(dom.body, panel);
    dom.append(dom.body, sibling);
    for _ in 0..64 {
        let child = dom.create_element("i");
        dom.append(panel, child);
    }
    let styler = rules(
        &dom,
        ".active { opacity: 0.5 }
         [aria-busy] { width: 17px }
         [class*=active]::before { content: 'active' }
         .elsewhere ~ aside { width: 49px }
         :root:has(.watch) { height: 7px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(panel, "active");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
    assert_eq!(computed.get(panel, "opacity"), Some("0.5"));
    dom.set_attr(panel, "aria-busy", "true");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
    assert_eq!(computed.get(panel, "width"), Some("17px"));
    dom.remove_class_token(panel, "active");
    assert_eq!(update_pending(&mut dom, &styler, &mut computed), 1);
    dom.add_class_token(panel, "elsewhere");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(sibling, "width"), Some("49px"));
}

#[test]
fn first_class_skips_unmatched_raw_attribute_dependencies() {
    let mut dom = Dom::new();
    let host = dom.create_element("section");
    dom.append(dom.body, host);
    for _ in 0..64 {
        let child = dom.create_element("span");
        dom.append(host, child);
    }
    let styler = rules(
        &dom,
        "a:not([class]) { height: 1px }
         :is(:where([class])) { opacity: 0.5 }
         .layout [class^=container-] > span { height: 2px }
         [class*=Button] span { height: 3px }
         :root:has([class~=expanded]) { height: 4px }
         [class$=active] + aside { height: 5px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(host, "loaded");
    let visited = update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(visited, 1);
    assert_eq!(computed.get(host, "opacity"), Some("0.5"));
}

#[test]
fn first_class_keeps_matching_indirect_attributes_and_tokens() {
    for (css, target) in [
        ("[class] span", "child"),
        (":is(:where([CLASS^=LOA i])) > span", "child"),
        ("[*|class$=ded] + aside", "next"),
        ("section:not(:not([class*=oad])) ~ aside", "next"),
        (":root:has(:is([class~=loaded]))", "root"),
        (":nth-child(2 of :where([class]))", "next"),
        (":is([class] span)", "child"),
        (".loaded span", "child"),
    ] {
        let mut dom = Dom::new();
        let host = dom.create_element("section");
        let child = dom.create_element("span");
        let next = dom.create_element("aside");
        dom.append(dom.body, host);
        dom.append(host, child);
        dom.append(dom.body, next);
        dom.set_attr(next, "class", "other");
        let target = match target {
            "child" => child,
            "next" => next,
            _ => dom.html,
        };
        let styler = rules(&dom, &format!("{css} {{ width: 23px }}"));
        let mut computed = Computed::default();
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, "width"), None, "{css}");
        dom.add_class_token(host, "loaded");
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, "width"), Some("23px"), "{css}");
    }
}

#[test]
fn first_class_keeps_svg_namespaced_attributes_distinct() {
    use crate::dom::Namespace;

    let mut dom = Dom::new();
    let svg = dom.create_element_ns("svg", Namespace::Svg);
    let child = dom.create_element_ns("g", Namespace::Svg);
    dom.append(dom.body, svg);
    dom.append(svg, child);
    dom.set_attr_ns(svg, "urn:test", "class", "old");
    let styler = rules(
        &dom,
        "@namespace x 'urn:test';
         [*|class=old] > g { width: 11px }
         [|class=loaded] > g { height: 22px }
         [x|class=old] > g { margin-left: 33px }
         [x|class=loaded] > g { margin-left: 44px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("11px"));
    assert_eq!(computed.get(child, "height"), None);
    assert_eq!(computed.get(child, "margin-left"), Some("33px"));
    dom.add_class_token(svg, "loaded");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("11px"));
    assert_eq!(computed.get(child, "height"), Some("22px"));
    assert_eq!(computed.get(child, "margin-left"), Some("33px"));
}

#[test]
fn first_class_keeps_scope_and_existing_or_mixed_raw_writes() {
    let mut dom = Dom::new();
    let host = dom.create_element("section");
    let child = dom.create_element("span");
    dom.append(dom.body, host);
    dom.append(host, child);
    let styler = rules(
        &dom,
        "@scope (:is([class~=loaded])) { span { width: 31px } }
         [class=''] span { height: 4px }
         [class='a  b'] span { height: 8px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(host, "loaded");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "width"), Some("31px"));
    dom.remove_attr(host, "class");
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(host, "loaded");
    dom.remove_class_token(host, "loaded");
    assert_eq!(dom.touch_of(host), None);
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), Some("4px"));
    dom.add_class_token(host, "other");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), None);
    dom.set_attr(host, "class", "a  b");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), Some("8px"));
    dom.add_class_token(host, "a");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), None);
}

#[test]
fn nonlocal_class_reads_keep_scope_nth_filters_and_raw_attributes() {
    let mut dom = Dom::new();
    let panel = dom.create_element("section");
    let child = dom.create_element("span");
    let next = dom.create_element("aside");
    dom.append(dom.body, panel);
    dom.append(panel, child);
    dom.append(dom.body, next);
    dom.set_attr(next, "class", "marked");
    // 原始 [class] 依赖会使所有类名回退，必须分表验证每一种读取。
    for (css, name, target) in [
        ("@scope (.open) { span { width: 31px } }", "open", child),
        (":nth-child(2 of .marked) { width: 31px }", "marked", next),
        (":is([class~=wide]) > span { width: 31px }", "wide", child),
    ] {
        let styler = rules(&dom, css);
        let mut computed = Computed::default();
        update_pending(&mut dom, &styler, &mut computed);
        dom.add_class_token(panel, name);
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, "width"), Some("31px"), "{css}");
        dom.remove_class_token(panel, name);
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, "width"), None, "{css}");
    }
}

#[test]
fn slot_attributes_are_dependencies_of_the_assigned_elements() {
    let mut dom = Dom::new();
    let host = dom.create_element("div");
    dom.append(dom.body, host);
    let shadow = dom
        .attach_shadow(host, ShadowMode::Open, false, SlotAssignment::Named)
        .expect("shadow");
    let slot = dom.create_element("slot");
    dom.append(shadow, slot);
    let assigned = dom.create_element("span");
    dom.append(host, assigned);
    assert_eq!(dom.assigned_slot(assigned), Some(slot));
    let sheet = Sheet::parse(
        "slot.active::slotted(span) { width: 37px }
         slot[data-busy]::slotted(span) { height: 18px }",
    );
    let styler = Styler::new(&[(Origin::Author, &sheet, shadow)], &Environment::default());
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.add_class_token(slot, "active");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(assigned, "width"), Some("37px"));
    dom.set_attr(slot, "data-busy", "");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(assigned, "height"), Some("18px"));
    dom.remove_attr(slot, "data-busy");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(assigned, "height"), None);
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
fn inline_style_keeps_ordinary_selector_reach_without_expanding_unrelated_has() {
    let mut dom = Dom::new();
    let row = dom.create_element("section");
    let child = dom.create_element("span");
    let next = dom.create_element("aside");
    dom.set_attr(row, "class", "row");
    dom.append(dom.body, row);
    dom.append(row, child);
    dom.append(dom.body, next);
    for _ in 0..64 {
        let other = dom.create_element("div");
        dom.append(dom.body, other);
    }
    let styler = rules(
        &dom,
        "html:has(.flag) aside { height: 12px }
         section[STYLE*='width'] > span { height: 21px }
         section[style] + aside { width: 31px }",
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    dom.set_style(row, "width", "9px");
    assert_eq!(dom.touch_of(row), Some(Touch::Style));
    let visits = update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), Some("21px"));
    assert_eq!(computed.get(next, "width"), Some("31px"));
    assert_eq!(visits, 3, "only the row, its child and the adjacent aside");

    // 同批 class 变化仍可能改变祖先的 :has()，不能按纯 style 写入剪枝。
    dom.set_attr(row, "class", "row flag");
    dom.set_style(row, "width", "10px");
    assert!(matches!(dom.touch_of(row), Some(Touch::ClassAndStyle(_))));
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(next, "height"), Some("12px"));
    dom.remove_attr(row, "style");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(child, "height"), None);
    assert_eq!(computed.get(next, "width"), None);
    assert_eq!(computed.get(next, "height"), Some("12px"));
}

#[test]
fn inline_style_reaches_direct_nested_and_sibling_has_attribute_readers() {
    let mut dom = Dom::new();
    let previous = dom.create_element("section");
    let row = dom.create_element("div");
    let target = dom.create_element("aside");
    dom.append(dom.body, previous);
    dom.append(dom.body, row);
    dom.append(dom.body, target);
    for selector in [
        "html:has([style]) aside",
        "html:has(:is(:where([StYlE]))) aside",
        "body:has(:nth-child(1 of [*|style])) aside",
        "section:has(+ [STYLE]) ~ aside",
    ] {
        let styler = rules(&dom, &format!("{selector} {{ height: 17px }}"));
        let mut computed = Computed::default();
        update_pending(&mut dom, &styler, &mut computed);
        dom.set_attr(row, "style", "width: 9px");
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, "height"), Some("17px"), "{selector}");
        dom.remove_attr(row, "style");
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, "height"), None, "{selector}");
    }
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
        let (reached, _) = roots(
            &dom,
            styler.features(),
            &Computed::default(),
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

#[test]
fn replacing_sheet_tracks_inline_style_in_has_on_later_updates() {
    let mut dom = Dom::new();
    let section = dom.create_element("section");
    let row = dom.create_element("div");
    let target = dom.create_element("aside");
    dom.set_attr(row, "class", "row");
    dom.append(dom.body, section);
    dom.append(section, row);
    dom.append(section, target);
    for _ in 0..16 {
        let other = dom.create_element("div");
        dom.append(dom.body, other);
    }

    let initial = rules(&dom, "section:has(.row) aside { height: 9px }");
    let mut computed = Computed::default();
    computed.refresh(&dom, &initial, 0, &[], &HashMap::new(), &HashMap::new());
    assert_eq!(computed.get(target, "height"), Some("9px"));

    // 单独完成换表的全量级联，后续两次更新只依赖 style 变更传播。
    let replacement = rules(
        &dom,
        "section:has(.row:is([style*='width'])) aside { height: 17px }",
    );
    update_pending(&mut dom, &replacement, &mut computed);
    assert_eq!(computed.get(target, "height"), None);
    for expected in [Some("17px"), None] {
        if expected.is_some() {
            dom.set_style(row, "width", "9px");
        } else {
            dom.remove_attr(row, "style");
        }
        assert_eq!(dom.touch_of(row), Some(Touch::Style));
        let visits = update_pending(&mut dom, &replacement, &mut computed);
        assert_eq!(computed.get(target, "height"), expected);
        assert!((1..=3).contains(&visits), "visited {visits} nodes");
    }
}

#[test]
fn absent_html_and_body_has_keep_other_dirty_roots_and_local_child_changes() {
    for root in ["html:has(.a)", ":root:has(.a)", ":has(.a):root"] {
        check_absent_anchors(root);
    }
}

fn check_absent_anchors(root: &str) {
    let mut dom = Dom::new();
    let row = dom.create_element("section");
    let old = dom.create_element("span");
    let target = dom.create_element("aside");
    dom.append(dom.body, row);
    dom.append(row, old);
    dom.append(dom.body, target);
    for _ in 0..64 {
        let other = dom.create_element("div");
        dom.append(dom.body, other);
    }
    let styler = rules(
        &dom,
        &format!(
            "{root} aside {{ width: 11px }}
         body:has(.b) aside {{ height: 12px }}
         aside[data-step='2'] {{ left: 13px }}
         section[title='2'] span {{ top: 14px }}
         body[title] aside {{ right: 15px }}"
        ),
    );
    let mut computed = Computed::default();
    update_pending(&mut dom, &styler, &mut computed);
    // 首轮允许保守回溯，第二轮两个脏根都要更新，但无关分支不应被访问。
    for step in ["1", "2"] {
        dom.set_attr(target, "data-step", step);
        dom.set_attr(row, "title", step);
        assert!(matches!(dom.touch_of(target), Some(Touch::DataOrAria(_))));
        assert_eq!(dom.touch_of(row), None);
        let visits = update_pending(&mut dom, &styler, &mut computed);
        if step == "2" {
            assert!(visits <= 6, "mixed attributes visited {visits} nodes");
            assert_eq!(computed.get(target, "left"), Some("13px"));
            assert_eq!(computed.get(old, "top"), Some("14px"));
        }
    }
    let new = dom.create_element("span");
    dom.detach(old);
    dom.append(row, new);
    let visits = update_pending(&mut dom, &styler, &mut computed);
    assert!(visits <= 6, "child replacement visited {visits} nodes");
    assert_eq!(computed.get(new, "top"), Some("14px"));

    // 普通祖先属性仍能独立要求整棵子树更新。
    dom.set_attr(dom.body, "title", "on");
    update_pending(&mut dom, &styler, &mut computed);
    assert_eq!(computed.get(target, "right"), Some("15px"));
    for (class, property, value) in [("a", "width", "11px"), ("b", "height", "12px")] {
        dom.set_attr(new, "class", class);
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, property), Some(value));
        dom.remove_attr(new, "class");
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(computed.get(target, property), None);
        dom.set_attr(row, "title", class);
        let visits = update_pending(&mut dom, &styler, &mut computed);
        assert!(visits <= 6, "after removing {class} visited {visits} nodes");
    }
}

#[test]
fn replacing_absent_root_has_with_complex_branches_keeps_reverse_reach() {
    let mut dom = Dom::new();
    let row = dom.create_element("section");
    let target = dom.create_element("aside");
    dom.append(dom.body, row);
    dom.append(dom.body, target);
    let initial = rules(&dom, "html:has(.a) aside { height: 9px }");
    let mut computed = Computed::default();
    for value in ["1", "2", "3"] {
        dom.set_attr(row, "title", value);
        let c = dom.take_changes();
        computed.refresh(&dom, &initial, 0, &c.nodes, &c.touched, &c.child_from);
        assert!(computed.compare_fresh(&dom, &initial).is_empty());
    }
    let replacement = rules(
        &dom,
        "html:has(.a, body > section:is([title='on'])) aside { height: 17px }",
    );
    update_pending(&mut dom, &replacement, &mut computed);
    for (value, expected) in [("off", None), ("on", Some("17px")), ("off", None)] {
        dom.set_attr(row, "title", value);
        update_pending(&mut dom, &replacement, &mut computed);
        assert_eq!(computed.get(target, "height"), expected);
    }
}

#[test]
fn distinct_has_conditions_for_the_same_anchor_cannot_hide_each_other() {
    let mut dom = Dom::new();
    let trigger = dom.create_element("section");
    let target = dom.create_element("aside");
    dom.append(dom.body, trigger);
    dom.append(dom.body, target);
    let styler = rules(
        &dom,
        "body:has(.a) aside { width: 10px } body:has(.b) aside { height: 20px }",
    );
    let mut computed = Computed::default();
    for class in ["x", "y", "z", "b", "a", "x", "b"] {
        dom.set_attr(trigger, "class", class);
        update_pending(&mut dom, &styler, &mut computed);
        assert_eq!(
            computed.get(target, "width"),
            (class == "a").then_some("10px")
        );
        assert_eq!(
            computed.get(target, "height"),
            (class == "b").then_some("20px")
        );
    }
}
