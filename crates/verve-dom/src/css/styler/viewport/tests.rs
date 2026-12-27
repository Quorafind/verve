use super::{MAX_PER_NODE, NodeId};
use crate::css::reach::Axes;
use crate::css::scope::{ContainerBox, Matched, matched_rules_into};
use crate::css::selector::MatchCache;
use crate::css::{Environment, Origin, Sheet, Styler};
use crate::dom::{Dom, ShadowMode, SlotAssignment};
use crate::fxhash::FxHashMap;

fn env(width: f32) -> Environment {
    Environment {
        width,
        ..Environment::default()
    }
}

fn run<'a>(
    dom: &Dom,
    styler: &'a Styler,
    id: NodeId,
    width: f32,
    parts: bool,
    starting: bool,
) -> Matched<'a> {
    let mut matched = Matched::default();
    let mut containers = FxHashMap::default();
    containers.insert(
        dom.html,
        ContainerBox {
            names: Vec::new(),
            width: Some(width),
            height: None,
            style: None,
            parent_style: None,
        },
    );
    matched_rules_into(
        dom,
        styler,
        id,
        parts,
        starting,
        &mut MatchCache::default(),
        &containers,
        None,
        &mut matched,
        &mut Vec::new(),
    );
    matched
}

/// 克隆包含相同的规则顺序和媒体状态，未启用视口缓存，可直接作为冷路径对照。
fn check<'a>(dom: &Dom, styler: &'a Styler, id: NodeId, width: f32) -> Matched<'a> {
    let cold = styler.clone();
    assert!(cold.viewport.0.is_none());
    let expected = run(dom, &cold, id, width, true, false);
    let actual = run(dom, styler, id, width, true, false);
    assert_eq!(actual.element, expected.element);
    assert_eq!(actual.parts, expected.parts);
    assert_eq!(actual.container_axes, expected.container_axes);
    assert_eq!(actual.pointer, expected.pointer);
    actual
}

fn cached(dom: &Dom, styler: &Styler, id: NodeId) -> bool {
    styler
        .viewport
        .lookup(dom, id)
        .is_some_and(|row| row.hits().is_some())
}

fn siblings() -> (Dom, NodeId, NodeId) {
    let mut dom = Dom::new();
    let first = dom.create_element("i");
    let second = dom.create_element("b");
    dom.append(dom.body, first);
    dom.append(dom.body, second);
    dom.take_changes();
    (dom, first, second)
}

#[test]
fn container_axes_only_narrow_for_fixed_physical_width() {
    let dom = Dom::new();
    for (query, expected) in [
        ("(width>=28.5rem)", Axes::WIDTH),
        ("banner (width <= 500px)", Axes::WIDTH),
        ("(width: 400px)", Axes::WIDTH),
        ("(width > 10vh)", Axes::BOTH),
        ("(width > calc(1vh + 10px))", Axes::BOTH),
        ("(inline-size > 20px)", Axes::BOTH),
        ("(orientation: landscape)", Axes::BOTH),
        ("(aspect-ratio: 2/1)", Axes::BOTH),
        ("style(--flag: on)", Axes::BOTH),
        ("(width > 1px) and (height > 2px)", Axes::BOTH),
    ] {
        let sheet = Sheet::parse(&format!("@container {query} {{ body {{ top: 1px }} }}"));
        let s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(600.));
        assert_eq!(
            check(&dom, &s, dom.body, 500.).container_axes,
            expected,
            "{query}"
        );
    }
    let sheet = Sheet::parse(
        "@container (width > 900px) {
            @container (height > 2px) { body { top: 1px } }
         }",
    );
    let s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(600.));
    assert_eq!(check(&dom, &s, dom.body, 500.).container_axes, Axes::BOTH);
}

#[test]
fn container_axes_skip_height_but_preserve_named_measurements_and_pseudo_units() {
    use crate::css::Computed;
    use std::collections::HashMap;

    let mut dom = Dom::new();
    let inner = dom.create_element("div");
    dom.append(dom.body, inner);
    let [item, pseudo] = ["i", "b"].map(|tag| {
        let node = dom.create_element(tag);
        dom.append(inner, node);
        node
    });
    dom.take_changes();
    let sheet = Sheet::parse(
        "body { container-type: size; container-name: outer }
         div { container-type: size }
         i { left: 1px }
         @container outer (width >= 500px) {
             i { left: 2px }
             b::before { content: 'x'; top: 10vh }
         }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(600.));
    let mut computed = Computed::default();
    let refresh =
        |c: &mut Computed, s: &Styler| c.refresh(&dom, s, 1, &[], &HashMap::new(), &HashMap::new());
    refresh(&mut computed, &s);
    for (width, left) in [(490., "1px"), (510., "2px"), (490., "1px"), (510., "2px")] {
        assert!(
            computed
                .update_measured_containers(&[(dom.body, [width, 200.]), (inner, [100., 100.]),])
        );
        refresh(&mut computed, &s);
        assert_eq!(computed.get(item, "left"), Some(left));
        assert!(computed.compare_fresh(&dom, &s).is_empty());
    }
    assert_eq!(computed.viewport.nodes[&item], Axes::WIDTH);
    assert_eq!(computed.viewport.nodes[&pseudo], Axes::BOTH);
    let mut next = env(600.);
    next.height += 50.;
    assert!(!computed.viewport_changed(dom.html, &next));
    computed.media_changed(s.set_environment(&next, &dom).expect("local resize"));
    let changed = refresh(&mut computed, &s);
    assert!(!changed.before.contains_key(&item));
    assert!(changed.before.contains_key(&pseudo));
    assert!(computed.compare_fresh(&dom, &s).is_empty());
}

#[test]
fn new_bucket_evicts_pointer_probes_even_when_the_container_is_too_small() {
    let (dom, first, second) = siblings();
    let sheet = Sheet::parse(
        "i, b { left: 1px }
         @media (min-width: 600px) {
           @container (min-width: 700px) { i:hover { top: 2px } }
         }
         @media (min-width: 800px) { .absent { color: red } }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(400.));
    let _ = s.set_environment(&env(450.), &dom);
    check(&dom, &s, first, 450.);
    check(&dom, &s, second, 450.);
    assert!(cached(&dom, &s, first));
    let targets = s.set_environment(&env(610.), &dom).expect("local targets");
    assert!(targets.contains(&first));
    assert!(!cached(&dom, &s, first));
    assert!(cached(&dom, &s, second));
    let window = s.viewport.0.as_ref().expect("viewport");
    assert_eq!(window.rows.lock().expect("rows").count, 1);
    let narrow = check(&dom, &s, first, 610.);
    assert_eq!(narrow.container_axes, Axes::WIDTH);
    assert!(!narrow.pointer);
    let targets = s.set_environment(&env(810.), &dom).expect("local targets");
    assert!(targets.is_empty());
    assert!(cached(&dom, &s, first) && cached(&dom, &s, second));
    assert!(check(&dom, &s, first, 810.).pointer);
    check(&dom, &s, second, 810.);
}

#[test]
fn retained_row_includes_inactive_selectors_when_another_bucket_is_created() {
    let (dom, first, second) = siblings();
    let sheet = Sheet::parse(
        "@media (min-width: 700px) { i { left: 1px } }
         @media (max-width: 400px) { b { right: 2px } }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(800.));
    let _ = s.set_environment(&env(600.), &dom);
    assert!(check(&dom, &s, first, 600.).element.is_empty());
    assert!(check(&dom, &s, second, 600.).element.is_empty());
    let _ = s.set_environment(&env(300.), &dom);
    assert!(cached(&dom, &s, first));
    assert!(!cached(&dom, &s, second));
    assert_eq!(check(&dom, &s, second, 300.).element.len(), 1);
    let _ = s.set_environment(&env(750.), &dom);
    assert!(cached(&dom, &s, first) && cached(&dom, &s, second));
    assert_eq!(check(&dom, &s, first, 750.).element.len(), 1);
    assert!(check(&dom, &s, second, 750.).element.is_empty());
}

#[test]
fn unbounded_scope_and_other_documents_cannot_keep_stale_rows() {
    let (dom, first, second) = siblings();
    let sheet = Sheet::parse(
        "@media (min-width: 600px) { @scope (body) { i { left: 1px } } }
         @media (prefers-color-scheme: dark) { b { right: 2px } }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(400.));
    let _ = s.set_environment(&env(450.), &dom);
    check(&dom, &s, second, 450.);
    assert!(cached(&dom, &s, second));
    assert!(s.set_environment(&env(610.), &dom).is_none());
    assert!(!cached(&dom, &s, second));
    assert_eq!(check(&dom, &s, first, 610.).element.len(), 1);
    check(&dom, &s, second, 610.);
    let mut other = Dom::new();
    other.take_changes();
    // 只改变偏好，不走 resize。另一文档没有 b，空失效集合不能用于旧文档。
    let dark = Environment {
        dark: true,
        ..env(610.)
    };
    assert!(
        s.set_environment(&dark, &other)
            .expect("targets")
            .is_empty()
    );
    assert!(!cached(&dom, &s, first) && !cached(&dom, &s, second));
    assert_eq!(check(&dom, &s, second, 610.).element.len(), 1);
}

#[test]
fn first_activation_invalidates_then_reverse_resize_reuses_inactive_selectors() {
    let mut dom = Dom::new();
    dom.take_changes();
    let sheet = Sheet::parse(
        "@media (min-width: 600px) { body { left: 1px } }
         @media (min-width: 800px) { body { top: 2px } }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(400.));
    assert!(check(&dom, &s, dom.body, 400.).element.is_empty());
    assert!(s.viewport.0.is_none());
    for (width, reused, count) in [
        (450., false, 0),
        (650., false, 1),
        (850., false, 2),
        (500., true, 0),
        (700., true, 1),
        (900., true, 2),
    ] {
        let _ = s.set_environment(&env(width), &dom);
        assert_eq!(cached(&dom, &s, dom.body), reused);
        assert_eq!(check(&dom, &s, dom.body, width).element.len(), count);
    }
    // 新版本下在规则已停用时建行，再次启用时仍必须找到该选择器。
    dom.set_attr(dom.body, "class", "new");
    let _ = s.set_environment(&env(450.), &dom);
    assert!(check(&dom, &s, dom.body, 450.).element.is_empty());
    let _ = s.set_environment(&env(900.), &dom);
    assert!(cached(&dom, &s, dom.body));
    assert_eq!(check(&dom, &s, dom.body, 900.).element.len(), 2);
}

#[test]
fn container_and_later_pointer_probes_are_rechecked_on_every_hit() {
    let dom = Dom::new();
    let sheet = Sheet::parse(
        "@container (min-width: 700px) { body:hover { left: 1px } body { color: red } }
         @container (max-width: 400px) { body:active { top: 1px } }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(600.));
    let _ = s.set_environment(&env(601.), &dom);
    for (width, pointer, count) in [(800., true, 1), (500., false, 0), (320., true, 0)] {
        let matched = check(&dom, &s, dom.body, width);
        assert_eq!(matched.container_axes, Axes::WIDTH);
        assert_eq!(matched.pointer, pointer);
        assert_eq!(matched.element.len(), count);
        assert!(cached(&dom, &s, dom.body));
    }
}

#[test]
fn interaction_changes_and_diverged_documents_cannot_replay_old_rows() {
    let mut dom = Dom::new();
    let sheet = Sheet::parse(
        "body:hover { left: 2px } body:active { top: 2px }
         body:focus-visible { width: 3px } body:read-write { height: 4px }",
    );
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(400.));
    let _ = s.set_environment(&env(500.), &dom);
    check(&dom, &s, dom.body, 500.);
    assert!(cached(&dom, &s, dom.body));
    assert!(!cached(&dom.clone(), &s, dom.body));
    dom.focused = Some(dom.body);
    dom.focus_visible = true;
    dom.design_mode = true;
    assert!(!cached(&dom, &s, dom.body));
    check(&dom, &s, dom.body, 500.);
    let _ = s.set_environment(&env(510.), &dom);
    check(&dom, &s, dom.body, 510.);
    dom.set_hovered(vec![dom.body]);
    assert!(!cached(&dom, &s, dom.body));
    let _ = s.set_environment(&env(520.), &dom);
    check(&dom, &s, dom.body, 520.);
    dom.set_active(Some(dom.body), true);
    assert!(!cached(&dom, &s, dom.body));
    check(&dom, &s, dom.body, 520.);
}

#[test]
fn scope_ranks_host_and_parts_match_cold_while_starting_is_separate() {
    let mut dom = Dom::new();
    let host = dom.create_element("div");
    dom.append(dom.body, host);
    let shadow = dom
        .attach_shadow(host, ShadowMode::Open, false, SlotAssignment::Named)
        .expect("shadow");
    let outer = Sheet::parse(
        "@scope (body) { div { top: 3px } }
         div::before { content: 'x' }
         @starting-style { div { opacity: 0 } }",
    );
    let inner = Sheet::parse(":host { width: 2px }");
    let mut s = Styler::new(
        &[
            (Origin::Author, &outer, dom.document),
            (Origin::Author, &inner, shadow),
        ],
        &env(400.),
    );
    let _ = s.set_environment(&env(450.), &dom);
    let normal = check(&dom, &s, host, 450.);
    assert!(normal.element.iter().any(|(rank, _)| rank.proximity > 0));
    assert!(normal.element.iter().any(|(_, d)| d.name == "width"));
    assert!(!normal.parts.is_empty());
    assert!(cached(&dom, &s, host));
    assert!(run(&dom, &s, host, 450., false, false).parts.is_empty());
    let entering = run(&dom, &s, host, 450., true, true);
    assert_eq!(entering.element.len(), normal.element.len() + 1);
    check(&dom, &s, host, 450.);
}

#[test]
fn oversized_rows_never_return_a_truncated_match() {
    let dom = Dom::new();
    let sheet = Sheet::parse(&"body { top: 1px }".repeat(MAX_PER_NODE + 1));
    let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(300.));
    let _ = s.set_environment(&env(301.), &dom);
    for _ in 0..2 {
        assert_eq!(
            check(&dom, &s, dom.body, 301.).element.len(),
            MAX_PER_NODE + 1
        );
        assert!(!cached(&dom, &s, dom.body));
    }
}
