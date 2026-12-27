use crate::css::{Computed, Environment, Origin, Sheet, Styler, profile};
use crate::dom::Dom;
use std::collections::HashMap;

#[test]
fn ready_custom_summaries_only_reject_different_styles() {
    use super::super::{Compared, is_same_style};
    use super::Style;
    use std::sync::Arc;

    let make = |value: &str| {
        let mut style = Style::new();
        style.insert("--x".into(), value.into());
        Arc::new(style)
    };
    let (old, new, equal) = (make("first"), make("second"), make("first"));
    assert!(!old.customs_definitely_differ(&new));
    let mut compared = Compared::default();
    assert!(!is_same_style(&mut compared, &old, &new));
    assert!(old.customs_definitely_differ(&new));
    compared.clear();
    assert!(!is_same_style(&mut compared, &old, &new));
    assert!(compared.is_empty());
    assert!(is_same_style(&mut compared, &old, &equal));
    assert!(!old.customs_definitely_differ(&equal));
    let mut ordinary = (*equal).clone();
    ordinary.insert("left".into(), "1px".into());
    assert!(!is_same_style(&mut compared, &old, &Arc::new(ordinary)));
    assert_eq!(old.get("--x").map(String::as_str), Some("first"));
}

#[test]
fn checked_parent_still_checks_each_reader_and_real_tree() {
    use super::{MediaRestyle, Style};
    use std::sync::Arc;

    let mut dom = Dom::new();
    let [plain, reader, inline] = ["i", "a", "b"].map(|tag| {
        let id = dom.create_element(tag);
        dom.append(dom.body, id);
        id
    });
    dom.set_attr(inline, "style", "left: var(--x)");
    let detached = dom.create_element("section");
    let outside = dom.create_element("i");
    dom.append(detached, outside);
    let mut previous = Style::new();
    previous.insert("--x".into(), "1px".into());
    let mut parent = previous.clone();
    parent.insert("--x".into(), "2px".into());
    let (previous, parent) = (Arc::new(previous), Arc::new(parent));
    let mut pass = MediaRestyle::default();
    pass.names.insert("--x".into());
    pass.dirty.insert(reader);
    pass.variable_only.insert(reader);
    let mut check =
        |id, current: &Arc<Style>| pass.inherit(&dom, id, &previous, &previous, current);
    let made = check(plain, &parent).expect("plain child");
    assert_eq!(made.get("--x").map(String::as_str), Some("2px"));
    for id in [reader, inline, outside] {
        assert!(check(id, &parent).is_none());
    }
    let mut changed = (*parent).clone();
    changed.insert("color".into(), "red".into());
    assert!(check(plain, &Arc::new(changed)).is_none());
    assert!(Arc::ptr_eq(
        &check(reader, &previous).expect("same variables"),
        &previous
    ));
}

#[test]
fn rebase_shares_local_variables_across_distinct_styles_but_not_different_parents() {
    use super::{MediaRestyle, Style};
    use std::sync::Arc;
    let mut dom = Dom::new();
    let nodes = ["p", "a", "div"].map(|tag| {
        let id = dom.create_element(tag);
        dom.append(dom.body, id);
        id
    });
    let mut previous = Style::new();
    for i in 0..20 {
        previous.insert(format!("--v{i}"), "old".into());
    }
    let mut local = previous.clone();
    local.insert("--extra".into(), "value".into());
    local.remove("--v1");
    let mut other = local.clone();
    other.insert("left".into(), "1px".into());
    let first = Arc::new(local);
    let second = Arc::new(other);
    let mut parent = previous.clone();
    parent.insert("--v0".into(), "new".into());
    let mut alt = previous.clone();
    alt.insert("--v0".into(), "alt".into());
    let (previous, parent, alt) = (Arc::new(previous), Arc::new(parent), Arc::new(alt));
    let mut pass = MediaRestyle::default();
    pass.names.insert("--v0".into());
    let a = pass
        .inherit(&dom, nodes[0], &first, &previous, &parent)
        .unwrap();
    let b = pass
        .inherit(&dom, nodes[1], &second, &previous, &parent)
        .unwrap();
    let c = pass
        .inherit(&dom, nodes[2], &second, &previous, &alt)
        .unwrap();
    assert_eq!(a.custom_key(), b.custom_key());
    assert_ne!(a.custom_key(), c.custom_key());
    assert!(a.get("left").is_none());
    assert_eq!(b.get("left").map(String::as_str), Some("1px"));
    assert_eq!(b.get("--extra").map(String::as_str), Some("value"));
    assert!(b.get("--v1").is_none());
    assert_eq!(b.get("--v0").map(String::as_str), Some("new"));
    assert_eq!(c.get("--v0").map(String::as_str), Some("alt"));
    assert_eq!(first.get("--v0").map(String::as_str), Some("old"));
    assert_eq!(
        pass.pairs.get(&(first.custom_key(), a.custom_key())),
        Some(&true)
    );
}

fn resize(dom: &Dom, styler: &mut Styler, computed: &mut Computed, width: f32) -> usize {
    let env = Environment {
        width,
        ..Environment::default()
    };
    assert!(!computed.viewport_changed(dom.html, &env));
    let targets = styler
        .set_environment(&env, dom)
        .expect("ordinary author rules");
    computed.media_changed(targets);
    profile::take();
    profile::enable(true);
    computed.refresh(dom, styler, 1, &[], &HashMap::new(), &HashMap::new());
    profile::enable(false);
    let (_, elements) = profile::take();
    assert!(
        computed
            .disagreements(&Computed::cascade(dom, styler))
            .is_empty()
    );
    elements
}

#[test]
fn rebase_keeps_before_values_and_updates_text_and_pseudos() {
    let mut dom = Dom::new();
    let item = dom.create_element("li");
    let text = dom.create_text("one");
    dom.append(dom.body, item);
    dom.append(item, text);
    dom.take_changes();
    let sheet = Sheet::parse(
        r#"
        @property --offset {syntax:"<length>"; inherits:false; initial-value:2px}
        :root {--theme:1px}
        li {display:list-item;counter-increment:line;left:var(--offset)}
        li::before {content:'a'}
        @media(min-width:800px) {:root {--theme:5px}}
    "#,
    );
    let env = |width| Environment {
        width,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(650.));
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for (width, old, new) in [(810., "1px", "5px"), (630., "5px", "1px")] {
        let next = env(width);
        assert!(!computed.viewport_changed(dom.html, &next));
        computed.media_changed(styler.set_environment(&next, &dom).expect("media"));
        let refreshed = computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
        for id in [item, text] {
            let previous = refreshed.before[&id].as_ref().unwrap();
            assert_eq!(previous.get("--theme").map(String::as_str), Some(old));
            assert_eq!(computed.get(id, "--theme"), Some(new));
        }
        let pseudo = computed
            .cascaded_pseudo(item, super::super::PseudoElement::Before)
            .unwrap();
        assert_eq!(pseudo.get("--theme").map(String::as_str), Some(new));
        assert_eq!(computed.get(item, "left"), Some("2px"));
        assert!(computed.compare_fresh(&dom, &styler).is_empty());
    }
}

#[test]
fn large_root_theme_matches_fresh_on_first_and_repeated_media_changes() {
    use std::fmt::Write;

    let mut css = String::from(":root{");
    for i in 0..320 {
        write!(css, "--base{i}:{i}px;--alias{i}:var(--base{i});").expect("CSS");
    }
    css.push_str(
        "--step:var(--alias1);--end:var(--absent,var(--step));--copy:var(--end)}
         main{left:var(--copy);top:var(--alias2)}
         @media (min-width:700px){:root{--base1:12px;--base2:var(--copy)}}
         @media (min-width:790px){:root{--step:var(--copy)}}
         @media (min-width:800px){:root{--step:var(--alias3);--absent:33px}}
         @media (min-width:900px){:root{--step:var(--copy);--absent:initial}}",
    );
    let mut dom = Dom::new();
    let main = dom.create_element("main");
    dom.append(dom.body, main);
    let sheet = Sheet::parse(&css);
    let mut styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment {
            width: 640.,
            ..Environment::default()
        },
    );
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    assert!(computed.memo.0.root_theme.is_some());
    for w in [740., 660., 780., 795., 850., 980., 720., 680.] {
        resize(&dom, &mut styler, &mut computed, w);
        if w == 795. {
            assert!(computed.get(main, "--copy").is_none());
            continue;
        }
        if w < 900. {
            let dx = if w < 700. {
                "1px"
            } else if w < 800. {
                "12px"
            } else {
                "33px"
            };
            assert_eq!(computed.get(main, "left"), Some(dx));
            assert_eq!(
                computed.get(main, "top"),
                Some(if w < 700. { "2px" } else { dx })
            );
        }
    }
}

#[test]
fn registered_and_color_dependent_root_variables_keep_normal_resolution() {
    let mut dom = Dom::new();
    dom.take_changes();
    let large = (0..300)
        .map(|i| format!("--k{i}:{i}px;"))
        .collect::<String>();
    let css = format!(
        r#"
        @property --side {{ syntax:"<length>"; inherits:true; initial-value:2px }}
        :root {{{large} color:red;--theme-color:currentcolor;--side:var(--k1)}}
        body {{left:var(--side)}}
        @media (min-width:700px) {{ :root {{color:blue;--side:orange}} }}
    "#
    );
    let sheet = Sheet::parse(&css);
    let mut styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment {
            width: 640.,
            ..Environment::default()
        },
    );
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    assert!(computed.memo.0.root_theme.is_none());
    for w in [760., 650., 720.] {
        resize(&dom, &mut styler, &mut computed, w);
        assert_eq!(
            computed.get(dom.html, "--theme-color"),
            computed.get(dom.html, "color")
        );
    }
}

#[test]
fn changing_many_rules_and_a_root_variable_only_recascades_consumers() {
    let mut dom = Dom::new();
    let mut css = String::from(
        "
      :root { --dx: 7px; --computed: var(--dx) }
      #box { left: var(--computed) }
      @media (min-width: 768px) {
        :root { --dx: 11px }
        section > [data-y] { top: 6px }",
    );
    for i in 0..160 {
        css.push_str(&format!(".off{i} {{ opacity: 0 }}"));
    }
    css.push('}');
    let sheet = Sheet::parse(&css);
    let section = dom.create_element("section");
    let target = dom.create_element("b");
    dom.set_attr(target, "id", "box");
    dom.set_attr(target, "data-y", "yes");
    dom.append(dom.body, section);
    dom.append(section, target);
    let mut spare = section;
    for _ in 0..360 {
        spare = dom.create_element("i");
        dom.append(section, spare);
    }
    let mut styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment {
            width: 650.,
            ..Environment::default()
        },
    );
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for (w, dx) in [(790., "11px"), (728., "7px"), (850., "11px"), (767., "7px")] {
        let count = resize(&dom, &mut styler, &mut computed, w);
        assert!(count <= 3, "recomputed {count} elements at {w}");
        assert_eq!(computed.get(target, "left"), Some(dx));
        assert_eq!(computed.get(target, "top"), (w >= 768.).then_some("6px"));
        // 不消费变量的兄弟也必须能同步读取新值。
        assert_eq!(computed.get(spare, "--computed"), Some(dx));
    }
}

#[test]
fn several_resize_notifications_before_one_refresh_keep_all_targets() {
    let mut dom = Dom::new();
    let node = dom.create_element("main");
    dom.append(dom.body, node);
    let second = dom.create_element("aside");
    dom.append(dom.body, second);
    let third = dom.create_element("article");
    dom.append(dom.body, third);
    let sheet = Sheet::parse(
        "
        @media (min-width: 700px) { main { top: 10px } }
        @media (min-width: 800px) { aside { left: 20px } }
        @media (min-width: 900px) { article { right: 30px } }",
    );
    let env = |width| Environment {
        width,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(640.));
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for width in [710., 920., 705.] {
        computed.viewport_changed(dom.html, &env(width));
        computed.media_changed(styler.set_environment(&env(width), &dom).expect("media"));
    }
    resize(&dom, &mut styler, &mut computed, 830.);
    assert_eq!(computed.get(node, "top"), Some("10px"));
    assert_eq!(computed.get(second, "left"), Some("20px"));
    assert_eq!(computed.get(third, "right"), None);
}

#[test]
fn resize_only_revisits_the_axes_read_before_folding() {
    let mut dom = Dom::new();
    let [width, cq, height, mixed, pseudo, second] =
        ["wide", "cq", "tall", "mixed", "pseudo", "pseudo"].map(|class| {
            let id = dom.create_element("div");
            dom.set_attr(id, "class", class);
            dom.append(dom.body, id);
            id
        });
    let sheet = Sheet::parse(
        ".wide {font-size:2vw;line-height:3vw}
         .cq {left:10cqw}
         .tall {top:10vh}
         .mixed {left:calc(2vw + 3vh)}
         .pseudo::before {content:'x';font-size:2vh}",
    );
    let env = |width, height| Environment {
        width,
        height,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(800., 600.));
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    let mut update = |steps: &[(f32, f32)]| {
        for &(w, h) in steps {
            let next = env(w, h);
            assert!(!computed.viewport_changed(dom.html, &next));
            computed.media_changed(styler.set_environment(&next, &dom).expect("media"));
        }
        let updated = computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
        assert!(computed.compare_fresh(&dom, &styler).is_empty());
        [width, cq, height, mixed, pseudo, second].map(|id| updated.before.contains_key(&id))
    };
    assert_eq!(
        update(&[(800., 640.)]),
        [false, false, true, true, true, true]
    );
    assert_eq!(
        update(&[(820., 640.)]),
        [true, true, false, true, false, false]
    );
    assert_eq!(update(&[(840., 640.), (820., 650.)]), [true; 6]);
}

#[test]
fn resize_visits_nested_dependencies_once_even_when_an_ancestor_prunes() {
    let mut dom = Dom::new();
    let outer = dom.create_element("section");
    let inner = dom.create_element("article");
    let child = dom.create_element("div");
    dom.append(dom.body, outer);
    dom.append(outer, inner);
    dom.append(inner, child);
    dom.take_changes();
    let sheet = Sheet::parse(
        "section {font-size:min(2vw, 16px)}
         article {margin-left:2vw}
         div {font-size:3vw}",
    );
    let mut styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment {
            width: 600.,
            ..Environment::default()
        },
    );
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    // 前两步字号改变，第一遍已覆盖后代。最后一步祖先字号不变，
    // 两个后代仍各自依赖视口，不能在生成根列表时直接删除。
    for width in [700., 800., 900.] {
        assert_eq!(resize(&dom, &mut styler, &mut computed, width), 3);
    }
    assert_eq!(computed.get(inner, "margin-left"), Some("18px"));
    assert_eq!(computed.get(child, "font-size"), Some("27px"));
}

#[test]
fn width_based_root_font_ignores_height_but_preserves_pending_width_change() {
    let mut dom = Dom::new();
    dom.take_changes();
    let sheet = Sheet::parse(":root {font-size:2vw} body {margin-left:1rem}");
    let env = |width, height| Environment {
        width,
        height,
        ..Environment::default()
    };
    let styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(800., 600.));
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    assert!(!computed.viewport_changed(dom.html, &env(800., 650.)));
    assert!(computed.viewport_changed(dom.html, &env(820., 650.)));
    assert!(computed.viewport_changed(dom.html, &env(800., 660.)));
}

#[test]
fn height_resize_and_container_measurement_keep_width_feedback_in_either_order() {
    let mut dom = Dom::new();
    let child = dom.create_element("div");
    dom.append(dom.body, child);
    dom.take_changes();
    let sheet = Sheet::parse("body {container-type:size;width:400px} div {left:10cqw}");
    let env = |height| Environment {
        width: 800.,
        height,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(600.));
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    assert_eq!(computed.get(child, "left"), Some("40px"));
    for (height, measured, expected, first) in
        [(610., 500., "50px", true), (620., 600., "60px", false)]
    {
        let sizes = [(dom.body, [measured, 250.])];
        if first {
            assert!(computed.update_measured_containers(&sizes));
        }
        let next = env(height);
        assert!(!computed.viewport_changed(dom.html, &next));
        computed.media_changed(styler.set_environment(&next, &dom).expect("media"));
        if !first {
            assert!(computed.update_measured_containers(&sizes));
        }
        computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
        assert_eq!(computed.get(child, "left"), Some(expected));
        assert!(computed.compare_fresh(&dom, &styler).is_empty());
    }
}

#[test]
fn an_unmatched_rule_writing_a_theme_variable_does_not_restyle_its_readers() {
    let mut dom = Dom::new();
    let container = dom.create_element("article");
    dom.append(dom.body, container);
    for _ in 0..180 {
        let child = dom.create_element("i");
        dom.append(container, child);
    }
    let sheet = Sheet::parse(
        "
        :root { --x: 1px; --theme: 0.5 }
        i { opacity: var(--theme) }
        @media(min-width: 760px) {
            :root { --x: 2px }
            .absent { --theme: 0.8 }
        }",
    );
    let mut styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment {
            width: 600.,
            ..Environment::default()
        },
    );
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for width in [810., 740., 910.] {
        assert!(resize(&dom, &mut styler, &mut computed, width) <= 2);
        let value = if width >= 760. { "2px" } else { "1px" };
        assert_eq!(computed.get(container, "--x"), Some(value));
    }
}

#[test]
fn reverse_media_match_observes_dom_and_editability_changes() {
    let mut dom = Dom::new();
    let first = dom.create_element("main");
    let second = dom.create_element("aside");
    dom.append(dom.body, first);
    dom.append(dom.body, second);
    dom.set_attr(first, "class", "target");
    dom.take_changes();
    let sheet = Sheet::parse(
        "
        @media (min-width: 800px) {
            .target { width: 60px }
            aside:read-write { left: 10px }
        }",
    );
    let env = |width| Environment {
        width,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(740.));
    let matched = styler.set_environment(&env(810.), &dom).unwrap();
    assert!(matched.contains(&first) && !matched.contains(&second));
    dom.design_mode = true;
    assert!(
        styler
            .set_environment(&env(799.), &dom)
            .unwrap()
            .contains(&second)
    );
    dom.design_mode = false;
    dom.set_attr(second, "class", "target");
    dom.take_changes();
    assert!(
        styler
            .set_environment(&env(812.), &dom)
            .unwrap()
            .contains(&second)
    );
    dom.set_attr(first, "class", "moved");
    assert!(styler.set_environment(&env(790.), &dom).is_none());
}

#[test]
fn a_local_custom_property_only_restyles_users_inside_its_subtree() {
    let mut dom = Dom::new();
    let panel = dom.create_element("section");
    let moved = dom.create_element("main");
    let outside = dom.create_element("aside");
    dom.append(dom.body, panel);
    dom.append(panel, moved);
    dom.append(dom.body, outside);
    for _ in 0..200 {
        let sibling = dom.create_element("i");
        dom.set_attr(sibling, "style", "opacity:var(--untouched,0.5)");
        dom.append(panel, sibling);
    }
    let sheet = Sheet::parse(
        "
        :root { --untouched: 0.8 }
        section { --left: 3px }
        main, aside { left: var(--left, 5px) }
        @media(min-width: 800px) { section { --left: 13px } }",
    );
    let mut styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment {
            width: 700.,
            ..Environment::default()
        },
    );
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for (width, dx) in [(810., "13px"), (750., "3px"), (901., "13px")] {
        let count = resize(&dom, &mut styler, &mut computed, width);
        assert!(count <= 2, "recomputed {count} elements at {width}");
        assert_eq!(computed.get(moved, "left"), Some(dx));
        assert_eq!(computed.get(outside, "left"), Some("5px"));
    }
}

#[test]
fn masked_readers_reuse_styles_but_direct_targets_and_inherited_inputs_still_update() {
    let mut dom = Dom::new();
    let mask = dom.create_element("section");
    dom.append(dom.body, mask);
    let live = dom.create_element("i");
    dom.append(dom.body, live);
    let [stable, direct, explicit, fluid] =
        ["stable", "direct", "explicit", "fluid"].map(|class| {
            let id = dom.create_element("i");
            dom.set_attr(id, "class", class);
            dom.append(mask, id);
            id
        });
    for _ in 0..64 {
        let id = dom.create_element("i");
        dom.append(mask, id);
    }
    dom.take_changes();
    let sheet = Sheet::parse(
        ":root { --dx: 2px }
         section { --dx: 4px; top: 3px }
         i { --alias: var(--missing, var(--dx)); left: var(--alias) }
         i::before { content: 'x'; left: var(--dx) }
         .explicit { top: inherit }
         .fluid { font-size: 2vw }
         .direct { right: 5px }
         @media (min-width: 800px) {
            :root { --dx: 8px }
            section { top: 9px }
            .direct { right: 11px }
         }",
    );
    let env = Environment {
        width: 600.,
        ..Environment::default()
    };
    let mut styler = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env);
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for (width, dx, top, right, font) in [
        (900., "8px", "9px", "11px", "18px"),
        (600., "2px", "3px", "5px", "12px"),
    ] {
        let elements = resize(&dom, &mut styler, &mut computed, width);
        assert!(elements < 12, "recascaded {elements} elements");
        assert_eq!(computed.get(live, "left"), Some(dx));
        assert_eq!(computed.get(stable, "left"), Some("4px"));
        assert_eq!(computed.get(direct, "right"), Some(right));
        assert_eq!(computed.get(explicit, "top"), Some(top));
        assert_eq!(computed.get(fluid, "font-size"), Some(font));
        for (id, expected) in [(stable, "4px"), (live, dx)] {
            let pseudo = computed
                .cascaded_pseudo(id, super::super::PseudoElement::Before)
                .expect("generated content");
            assert_eq!(pseudo.get("left").map(String::as_str), Some(expected));
        }
    }
}

#[test]
fn dynamic_pseudo_and_registered_variables_keep_full_evaluation() {
    use super::{FxHashSet, MediaRestyle};
    let mut dom = Dom::new();
    let plain = dom.create_element("i");
    let dynamic = dom.create_element("b");
    dom.append(dom.body, plain);
    dom.append(dom.body, dynamic);
    dom.take_changes();
    let sheet = Sheet::parse(
        r#"@property --registered { syntax: "<length>"; inherits: true; initial-value: 1px }
        i, b { left: var(--dx) }
        b::before { content: attr(data-title) }"#,
    );
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    let computed = Computed::cascade(&dom, &styler);
    let mut pass = MediaRestyle::default();
    assert!(pass.collect(
        &dom,
        dom.document,
        &styler,
        &computed,
        FxHashSet::from_iter(["--dx"])
    ));
    assert!(pass.variable_only.contains(&plain));
    assert!(pass.dirty.contains(&dynamic) && !pass.variable_only.contains(&dynamic));
    assert!(!MediaRestyle::default().collect(
        &dom,
        dom.document,
        &styler,
        &computed,
        FxHashSet::from_iter(["--registered"])
    ));
}

#[test]
fn inline_coordinates_only_recascade_their_actual_consumers() {
    let mut dom = Dom::new();
    let panel = dom.create_element("section");
    let moved = dom.create_element("main");
    dom.append(dom.body, panel);
    dom.append(panel, moved);
    let mut spare = panel;
    for _ in 0..200 {
        spare = dom.create_element("i");
        dom.append(panel, spare);
    }
    let sheet = Sheet::parse(
        "
        section { position: relative }
        main { top: var(--y, 20px); left: var(--x, 10px) }
        aside { top: inherit }",
    );
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    for (name, value) in [
        ("left", "10px"),
        ("top", "15px"),
        ("--x", "31px"),
        ("--y", "47px"),
        ("--x", "61px"),
    ] {
        dom.set_style(panel, name, value);
        let changed = dom.take_changes();
        profile::take();
        profile::enable(true);
        computed.refresh(
            &dom,
            &styler,
            1,
            &changed.nodes,
            &changed.touched,
            &changed.child_from,
        );
        profile::enable(false);
        let (_, count) = profile::take();
        assert!(count <= 2, "{name} recomputed {count} elements");
        assert!(
            computed
                .disagreements(&Computed::cascade(&dom, &styler))
                .is_empty()
        );
    }
    assert_eq!(computed.get(spare, "--x"), Some("61px"));
    assert_eq!(computed.get(moved, "left"), Some("61px"));
    assert_eq!(computed.get(moved, "top"), Some("47px"));
}

#[test]
fn named_style_query_crosses_an_unchanged_variable_override() {
    // 具名祖先的变量变化要穿过遮蔽它的中间层。
    check_named_query(
        "section { container-name: box }
         @container box style(--p: 2px) { i { left: 9px } }",
    );
}

#[test]
fn named_style_query_compares_the_new_parent_when_the_container_stays_the_same() {
    // inherit 比较容器与其父元素，即使容器自身的计算值不变也必须更新。
    check_named_query(
        "div { container-name: box }
         @container box style(--p: inherit) { i { left: 9px } }",
    );
}

fn check_named_query(rules: &str) {
    let mut dom = Dom::new();
    let container = dom.create_element("section");
    let wrapper = dom.create_element("div");
    let target = dom.create_element("i");
    dom.append(dom.body, container);
    dom.append(container, wrapper);
    dom.append(wrapper, target);
    let sheet = Sheet::parse(&format!(
        "section {{ --p: 1px }} div {{ --p: 2px }} i {{ left: 0px }} {rules}"
    ));
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Environment::default(),
    );
    dom.take_changes();
    let mut computed = Computed::default();
    computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
    assert_eq!(computed.get(target, "left"), Some("0px"));

    for (value, left) in [("2px", "9px"), ("1px", "0px")] {
        dom.set_style(container, "--p", value);
        let changed = dom.take_changes();
        computed.refresh(
            &dom,
            &styler,
            1,
            &changed.nodes,
            &changed.touched,
            &changed.child_from,
        );
        let fresh = Computed::cascade(&dom, &styler);
        assert_eq!(fresh.get(target, "left"), Some(left));
        assert_eq!(computed.get(wrapper, "--p"), Some("2px"));
        assert_eq!(computed.get(target, "left"), Some(left), "--p: {value}");
        assert!(computed.disagreements(&fresh).is_empty());
    }
}
