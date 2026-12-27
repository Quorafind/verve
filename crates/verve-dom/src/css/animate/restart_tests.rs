use super::*;
use crate::css::{Environment, Origin, Sheet};

fn pseudo_styles(dom: &Dom, css: &str) -> (Styler, Computed) {
    let sheet = Sheet::parse(css);
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    let computed = Computed::cascade(dom, &styler);
    (styler, computed)
}

#[test]
fn pseudo_hosts_filter_static_content_for_local_and_broad_updates() {
    let mut dom = Dom::new();
    let mut nodes = Vec::new();
    for tag in ["span", "b", "i", "i", "i", "i"] {
        let node = dom.create_element(tag);
        dom.append(dom.body, node);
        nodes.push(node);
    }
    let (_, after) = pseudo_styles(
        &dom,
        "span::before { content: 'a'; animation-name: fade }
         b::after { content: 'b'; transition-duration: 100ms }
         i::before { content: 'c'; animation-name: none }",
    );
    assert!(after.cascaded_pseudo_map().len() >= 6);
    let selected = |nodes: &[NodeId]| {
        pseudo_restart_hosts(
            (&HashMap::new(), &HashMap::new(), &after),
            nodes,
            &[],
            &HashSet::new(),
            false,
        )
    };
    assert_eq!(selected(&nodes), HashSet::from([nodes[0], nodes[1]]));
    for &node in &nodes {
        let hosts = selected(&[node]);
        assert_eq!(hosts.contains(&node), nodes[..2].contains(&node));
    }
}

#[test]
fn idle_pseudos_require_known_equal_endpoints_and_stable_display() {
    let mut dom = Dom::new();
    let nodes = ["b", "i", "a", "div", "span", "p", "em", "u"].map(|tag| {
        let node = dom.create_element(tag);
        dom.append(dom.body, node);
        node
    });
    let rules = "p { display: block }
                 *::after { content: 'x'; display: inline; opacity: 0; transition: opacity 1s }
                 i::after { transform: scale(1); transition-property: transform }
                 a::after { transition-property: --alpha }
                 div::after { animation-name: fade }";
    let (_, initial) = pseudo_styles(&dom, rules);
    let (_, after) = pseudo_styles(
        &dom,
        &format!(
            "{rules} *::after {{ --unused: 1 }}
         span::after {{ opacity: 1 }}
         p {{ display: inline }}
         em::after {{ display: block }}
         u::after {{ transition-property: all }}"
        ),
    );
    let before = nodes.iter().map(|&id| (id, initial.cascaded(id))).collect();
    let selected = |ids: &[NodeId], running: &HashSet<NodeId>, starting| {
        pseudo_restart_hosts(
            (&before, initial.cascaded_pseudo_map(), &after),
            ids,
            &[],
            running,
            starting,
        )
    };
    let empty = HashSet::new();
    let hosts = selected(&nodes, &empty, false);
    for (index, &node) in nodes.iter().enumerate() {
        assert_eq!(hosts.contains(&node), index >= 2, "index {index}");
        assert_eq!(selected(&[node], &empty, false).contains(&node), index >= 2);
    }
    assert!(selected(&nodes, &empty, true).contains(&nodes[0]));
    assert!(selected(&nodes, &HashSet::from([nodes[1]]), false).contains(&nodes[1]));
}

#[test]
fn idle_pseudo_does_not_suppress_the_hosts_own_transition() {
    let mut dom = Dom::new();
    let node = dom.create_element("span");
    dom.append(dom.body, node);
    let rules = "span::after { content: 'x'; opacity: 0; transition: opacity 1s }
                 span { transition: opacity 1s }";
    let (_, initial) = pseudo_styles(&dom, &format!("{rules} span {{ opacity: 0 }}"));
    let (styler, after) = pseudo_styles(&dom, &format!("{rules} span {{ opacity: 1 }}"));
    let before = HashMap::from([(node, initial.cascaded(node))]);
    let mut store = AnimationStore::default();
    store.restart(
        &dom,
        &styler,
        (&before, initial.cascaded_pseudo_map(), &after),
        &[node],
        &|_| None,
    );
    assert!(store.transition_of((node, None), "opacity").is_some());
    assert_eq!(store.running.len(), 1);
}

#[test]
fn pseudo_transition_uses_previous_style_and_cancels_on_removal() {
    let mut dom = Dom::new();
    let node = dom.create_element("span");
    dom.append(dom.body, node);
    let (_, initial) = pseudo_styles(&dom, "span::after { content: 'a'; opacity: 0 }");
    let (styler, changed) = pseudo_styles(
        &dom,
        "span::after { content: 'a'; opacity: 1; transition: opacity 1s -100ms }",
    );
    let mut store = AnimationStore::default();
    store.restart(
        &dom,
        &styler,
        (&HashMap::new(), initial.cascaded_pseudo_map(), &changed),
        &[node],
        &|_| None,
    );
    store.advance(0., |_| true);
    let events = store.take_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, EventKind::TransitionRun);
    assert_eq!(events[1].kind, EventKind::TransitionStart);
    assert!((events[1].elapsed - 100.).abs() < 0.01);
    let (styler, removed) = pseudo_styles(&dom, "");
    store.restart(
        &dom,
        &styler,
        (&HashMap::new(), changed.cascaded_pseudo_map(), &removed),
        &[node],
        &|_| None,
    );
    let events = store.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::TransitionCancel);
    assert_eq!(events[0].pseudo, Some(PseudoElement::After));
}

#[test]
fn pseudo_negative_delay_and_cancellation_survive_host_filtering() {
    let mut dom = Dom::new();
    let node = dom.create_element("span");
    dom.append(dom.body, node);
    let css = "@keyframes fade { from { opacity: 0 } to { opacity: 1 } }
               span::before { content: 'a'; animation: fade 1s -100ms }";
    let (styler, initial) = pseudo_styles(&dom, css);
    for replacement in [
        "",
        "span::before { content: 'a'; animation-name: none }",
        &format!("{css} body {{ display: none }}"),
    ] {
        let mut store = AnimationStore::default();
        store.restart(
            &dom,
            &styler,
            (&HashMap::new(), &HashMap::new(), &initial),
            &[node],
            &|_| None,
        );
        store.advance(0., |_| true);
        let events = store.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::AnimationStart);
        assert!((events[0].elapsed - 100.).abs() < 0.01);
        let (styler, after) = pseudo_styles(&dom, replacement);
        store.restart(
            &dom,
            &styler,
            (&HashMap::new(), initial.cascaded_pseudo_map(), &after),
            &[node],
            &|_| None,
        );
        assert!(store.is_empty());
        let events = store.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::AnimationCancel);
        assert_eq!(events[0].pseudo, Some(PseudoElement::Before));
    }
}

#[test]
fn restart_candidates_skip_unrelated_nodes_and_preserve_first_seen_siblings() {
    let mut dom = Dom::new();
    let parent = dom.create_element("section");
    let child = dom.create_element("span");
    let pseudo = dom.create_element("aside");
    let running = dom.create_element("div");
    dom.append(dom.body, parent);
    dom.append(parent, child);
    dom.append(dom.body, pseudo);
    dom.append(dom.body, running);
    let mut nodes = vec![child, running, pseudo, parent, child, pseudo, parent];
    for _ in 0..256 {
        let spare = dom.create_element("i");
        dom.append(dom.body, spare);
        nodes.push(spare);
    }
    let sheet = Sheet::parse(
        ":root { --gap: 5px } section { transition-duration: 100ms } span { animation-name: fade }",
    );
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    let after = Computed::cascade(&dom, &styler);
    // 父级比子级早处理，同层次仍按输入顺序。仅有旧动画或伪元素的宿主也要保留。
    let before = HashMap::from([(parent, Some(Arc::new(Style::new())))]);
    assert_eq!(
        restart_candidates(
            &dom,
            (&before, &HashMap::new(), &after),
            &nodes,
            &HashSet::from([running]),
            &HashSet::from([pseudo]),
            false
        ),
        [running, pseudo, parent, child],
    );

    let mut store = AnimationStore::default();
    store.restart(
        &dom,
        &styler,
        (&HashMap::new(), &HashMap::new(), &after),
        &nodes,
        &|node| dom.parent(node).and_then(|p| after.cascaded(p)),
    );
    assert_eq!(store.examined(), nodes.len());
}

#[test]
fn first_style_requires_starting_style_for_idle_transitions_only() {
    let mut dom = Dom::new();
    let nodes = ["b", "i", "a", "span", "div"].map(|tag| {
        let node = dom.create_element(tag);
        dom.append(dom.body, node);
        node
    });
    let (_, after) = pseudo_styles(
        &dom,
        "* { transition: opacity 1s }
         i { transition-property: none }
         a { animation-name: fade }
         span, div { transition-property: none }",
    );
    let candidates = |starting| {
        restart_candidates(
            &dom,
            (&HashMap::new(), &HashMap::new(), &after),
            &nodes,
            &HashSet::from([nodes[3]]),
            &HashSet::from([nodes[4]]),
            starting,
        )
    };
    assert_eq!(candidates(false), nodes[2..]);
    assert_eq!(candidates(true), [nodes[0], nodes[2], nodes[3], nodes[4]]);
}

#[test]
fn transition_all_keeps_removed_changed_relative_and_discrete_endpoints() {
    let mut dom = Dom::new();
    let node = dom.create_element("div");
    dom.append(dom.body, node);
    let (_, initial) = pseudo_styles(
        &dom,
        "div { display: block; font-size: 10px; width: 2em; opacity: 0 }",
    );
    let (styler, after) = pseudo_styles(
        &dom,
        "div { display: none; font-size: 20px; width: 2em; transition: all 1s allow-discrete }",
    );
    let before = HashMap::from([(node, initial.cascaded(node))]);
    let mut store = AnimationStore::default();
    store.restart(
        &dom,
        &styler,
        (&before, initial.cascaded_pseudo_map(), &after),
        &[node],
        &|_| None,
    );
    for property in ["display", "font-size", "width", "opacity"] {
        assert!(
            store.transition_of((node, None), property).is_some(),
            "{property}"
        );
    }
}

#[test]
fn explicit_idle_endpoints_ignore_unrelated_changes_only() {
    let mut old = Style::new();
    for (name, value) in [
        ("font-size", "16px"),
        ("transform", "translateX(1em)"),
        ("opacity", "0.5"),
        ("width", "10px"),
    ] {
        old.insert(name.to_owned(), value.to_owned());
    }
    let mut current = old.clone();
    current.insert("width".to_owned(), "20px".to_owned());
    for list in ["opacity", "transform", "transform, opacity"] {
        current.insert("transition-property".to_owned(), list.to_owned());
        assert!(idle_transition(&current, Some(&old), false));
        assert!(!idle_transition(&current, Some(&old), true));
        for property in list.split(',').map(str::trim) {
            let from = resolved_transition_value(&old, property, 16.).unwrap();
            let to = resolved_transition_value(&current, property, 16.).unwrap();
            assert_eq!(from, to);
            assert!(!can_interpolate_property_ex(property, &from, &to, false));
        }
    }
    for (name, value) in [
        ("opacity", "1"),
        ("transform", "none"),
        ("font-size", "32px"),
        ("display", "none"),
        ("transition-property", "all"),
        ("transition-property", "opacity, width"),
        ("transition-property", "opacity, --alpha"),
        ("transition-property", "transform, display"),
    ] {
        let mut changed = current.clone();
        changed.insert(name.to_owned(), value.to_owned());
        assert!(
            !idle_transition(&changed, Some(&old), false),
            "{name}={value}"
        );
    }
}

#[test]
fn unrelated_change_does_not_skip_live_or_pseudo_targets() {
    let mut dom = Dom::new();
    let nodes = ["b", "i", "a", "span"].map(|tag| {
        let node = dom.create_element(tag);
        dom.append(dom.body, node);
        node
    });
    let rules = "* { transition: opacity 1s, transform 1s } span { animation-name: fade }";
    let (_, initial) = pseudo_styles(&dom, &format!("{rules} * {{ width: 10px }}"));
    let (_, after) = pseudo_styles(&dom, &format!("{rules} * {{ width: 20px }}"));
    let before = nodes.iter().map(|&id| (id, initial.cascaded(id))).collect();
    assert_eq!(
        restart_candidates(
            &dom,
            (&before, initial.cascaded_pseudo_map(), &after),
            &nodes,
            &HashSet::from([nodes[1]]),
            &HashSet::from([nodes[2]]),
            false,
        ),
        nodes[1..]
    );
}

#[test]
fn inherited_variable_change_skips_only_idle_ordinary_transitions() {
    let mut dom = Dom::new();
    let nodes = ["b", "i", "a", "span", "div", "p"].map(|tag| {
        let node = dom.create_element(tag);
        dom.append(dom.body, node);
        node
    });
    let rules = "* { transition: opacity 1s }
                 i { transition-property: opacity, --alpha }
                 a { animation-name: fade }
                 p { opacity: var(--alpha) }";
    let (_, initial) = pseudo_styles(&dom, &format!(":root {{ --alpha: 0 }} {rules}"));
    let (_, after) = pseudo_styles(&dom, &format!(":root {{ --alpha: 1 }} {rules}"));
    let before = nodes.iter().map(|&id| (id, initial.cascaded(id))).collect();
    let candidates = |starting| {
        restart_candidates(
            &dom,
            (&before, initial.cascaded_pseudo_map(), &after),
            &nodes,
            &HashSet::from([nodes[3]]),
            &HashSet::from([nodes[4]]),
            starting,
        )
    };
    assert_eq!(candidates(false), nodes[1..]);
    assert_eq!(candidates(true), nodes);
}

#[test]
fn running_keyframes_read_updated_variables_and_fallbacks() {
    let mut dom = Dom::new();
    let node = dom.create_element("span");
    dom.append(dom.body, node);
    let rules = "@keyframes fade { from { opacity: var(--missing, var(--alpha)) }
                                  to { opacity: 1 } }
                 span { animation: fade 1s linear }";
    let (styler, initial) = pseudo_styles(&dom, &format!(":root {{ --alpha: 0 }} {rules}"));
    let (changed, after) = pseudo_styles(&dom, &format!(":root {{ --alpha: 1 }} {rules}"));
    let mut store = AnimationStore::default();
    store.restart(
        &dom,
        &styler,
        (&HashMap::new(), &HashMap::new(), &initial),
        &[node],
        &|_| None,
    );
    store.advance(0., |_| true);
    let opacity = |store: &AnimationStore| {
        store.animated(node, 0.).unwrap()["opacity"]
            .parse::<f32>()
            .unwrap()
    };
    assert!(opacity(&store).abs() < 0.01);
    let before = HashMap::from([(node, initial.cascaded(node))]);
    store.restart(
        &dom,
        &changed,
        (&before, initial.cascaded_pseudo_map(), &after),
        &[node],
        &|_| None,
    );
    assert!((opacity(&store) - 1.).abs() < 0.01);
}

#[test]
fn pseudo_only_restart_does_not_reorder_hosts_by_depth() {
    let mut dom = Dom::new();
    let outer = dom.create_element("div");
    let inner = dom.create_element("span");
    dom.append(dom.body, outer);
    dom.append(outer, inner);
    let styler = Styler::new(&[], &Environment::default());
    let after = Computed::cascade(&dom, &styler);
    assert_eq!(
        restart_candidates(
            &dom,
            (&HashMap::new(), &HashMap::new(), &after),
            &[inner, outer, inner],
            &HashSet::new(),
            &HashSet::from([outer, inner]),
            false,
        ),
        [inner, outer],
    );
}
