use super::*;

use crate::css::cascade::{Origin, Precedence};
use crate::css::sheet::Sheet;
use crate::css::styler::Styler;

fn declarations(name: &str, value: &str) -> Vec<RuleEntry> {
    let sheet = Sheet::parse("p { display: block; left: 1px; margin-inline-start: 1em; }");
    let mut entries = Styler::new(&[(Origin::Author, &sheet, 0)], &Default::default()).rules;
    Arc::make_mut(&mut entries[0].rule).declarations[1] = Declaration {
        name: name.into(),
        value: value.into(),
        important: false,
    };
    entries
}

fn ranked(entries: &[RuleEntry]) -> Vec<(Rank, &Declaration)> {
    let entry = &entries[0];
    let mut matched: Vec<_> = entry
        .rule
        .declarations
        .iter()
        .map(|d| {
            let mut rank = Rank::presentational(entry.order);
            rank.precedence = if d.important {
                Precedence::ImportantAuthor
            } else {
                Precedence::Author
            };
            (rank, d)
        })
        .collect();
    matched.sort_by_key(|(rank, _)| *rank);
    matched
}

fn parent() -> Style {
    let mut style = Style::new();
    for (k, v) in [
        ("font-size", "16px"),
        ("direction", "ltr"),
        ("writing-mode", "horizontal-tb"),
        ("color", "red"),
        ("--fallback", "4px"),
    ] {
        style.insert(k.into(), v.into());
    }
    style
}

#[test]
fn math_plan_uses_the_substituted_value_not_the_declaration() {
    let rules = declarations("left", "var(--gap)");
    let matched = ranked(&rules);
    for (value, scan) in [
        ("8px", false),
        ("50%", false),
        ("10vw", true),
        ("1dvh", true),
        ("2cqw", true),
        ("3lh", true),
        ("2ch", true),
        ("calc(50% + 1px)", true),
        ("min(20px, 4cqh)", true),
    ] {
        let mut parent = parent();
        parent.insert("--gap".into(), value.into());
        let mut style = parent.inherit_from();
        style.insert("left".into(), value.into());
        let mut inputs = Inputs::default();
        inputs.remember(&rules, &matched, &parent, &mut style, false, false);
        let replay = inputs.apply(&rules, &matched, &parent, false).unwrap();
        assert_eq!(replay.scan_own_math, scan, "{value}");
    }
}

#[test]
fn static_own_values_keep_font_container_and_animation_dependencies() {
    use super::super::{Axes, Cascading, Dom, Walk};

    let dom = Dom::new();
    let sheet = Sheet::parse(
        "p { width: 50%; font-size: 2vw; line-height: 150%; text-indent: 10cqw;
             letter-spacing: 1ch; animation-name: shift }
         @keyframes shift { to { left: 1vw } }",
    );
    let styler = Styler::new(
        &[(Origin::Author, &sheet, dom.document)],
        &Default::default(),
    );
    let matched = ranked(&styler.rules);
    let parent = parent();
    let mut walk = Walk::new(&dom, &styler, (16., 20.));
    let compute = |walk: &mut Walk<'_>, template, width, container| {
        walk.env.width = width;
        walk.used_viewport = Axes::default();
        walk.compute(
            None,
            &matched,
            &parent,
            Cascading {
                template,
                ..Cascading::default()
            },
            (Some(container), None),
            (1, 1),
        )
    };
    compute(&mut walk, true, 800., 200.);
    let replay = walk
        .memo
        .inputs
        .apply(&styler.rules, &matched, &parent, walk.env.dark)
        .unwrap();
    assert!(!replay.scan_own_math);
    let actual = compute(&mut walk, true, 1000., 400.);
    let mut fresh = Walk::new(&dom, &styler, (16., 20.));
    assert_eq!(actual, compute(&mut fresh, false, 1000., 400.));
    assert_eq!(actual.1, 20.);
    assert_eq!(actual.2, 30.);
    assert_eq!(actual.0.get("text-indent").unwrap(), "40px");
    assert_eq!(actual.0.get("width").unwrap(), "50%");
    assert_eq!(walk.used_viewport, fresh.used_viewport);
}

#[test]
fn mixed_importance_and_repeated_matches_keep_exact_declaration_order() {
    let mut rules = declarations("left", "1px");
    Arc::make_mut(&mut rules[0].rule).declarations[1].important = true;
    let mut matched = ranked(&rules);
    matched.extend_from_within(..);
    matched.sort_by_key(|(rank, _)| *rank);
    let saved = Rules::capture(&rules, &matched).unwrap();
    assert_eq!(saved.runs.len(), 2);
    assert_eq!(&*saved.indices, &[0, 2, 0, 2, 1, 1]);
    assert!(saved.matches(&rules, &matched));
    assert!(!saved.matches(&rules, &matched[..3]));
    matched.swap(0, 1);
    assert!(!saved.matches(&rules, &matched));
    matched.swap(0, 1);
    matched[2].0.proximity += 1;
    assert!(!saved.matches(&rules, &matched));
}

#[test]
fn expired_or_replaced_rules_and_foreign_declarations_cannot_replay() {
    let replacement = declarations("left", "1px");
    let saved = {
        let rules = declarations("left", "1px");
        let saved = Rules::capture(&rules, &ranked(&rules)).unwrap();
        assert!(Rules::capture(&rules, &ranked(&replacement)).is_none());
        assert!(!saved.matches(&rules, &ranked(&replacement)));
        saved
    };
    assert!(saved.runs[0].rule.upgrade().is_none());
    assert!(!saved.matches(&replacement, &ranked(&replacement)));
    assert!(!saved.matches(&[], &ranked(&replacement)));
}

#[test]
fn rejects_starting_rules_and_invalid_order() {
    let mut rules = declarations("left", "1px");
    let mut matched = ranked(&rules);
    matched[0].0.order = 0;
    assert!(Rules::capture(&rules, &matched).is_none());
    matched[0].0.order = 2;
    assert!(Rules::capture(&rules, &matched).is_none());
    Arc::make_mut(&mut rules[0].rule).starting = true;
    assert!(Rules::capture(&rules, &ranked(&rules)).is_none());
}

#[test]
fn an_overridden_inherit_is_still_excluded() {
    let parent = parent();
    let mut rules = declarations("left", " InHerit ");
    let last = &mut Arc::make_mut(&mut rules[0].rule).declarations[2];
    last.name = "left".into();
    last.value = "1px".into();
    let matched = ranked(&rules);
    let mut style = parent.inherit_from();
    super::super::apply(&mut style, &matched, &parent, false, None);
    assert!(!style.has_explicit_inherits());
    let mut inputs = Inputs::default();
    inputs.remember(&rules, &matched, &parent, &mut style, false, false);
    assert!(inputs.groups.is_empty());
}

#[test]
fn replay_checks_missing_and_fallback_variables_but_rebinds_unread_values() {
    let parent = parent();
    let rules = declarations("left", "var(--gap, var(--fallback))");
    let matched = ranked(&rules);
    let mut style = parent.inherit_from();
    style.insert("left".into(), "4px".into());
    let mut inputs = Inputs::default();
    inputs.remember(&rules, &matched, &parent, &mut style, false, true);
    let mut next = parent.clone();
    next.insert("--other".into(), "blue".into());
    next.insert("font-size".into(), "20px".into());
    let replay = inputs.apply(&rules, &matched, &next, false).unwrap();
    assert!(replay.uses_scheme);
    assert!(!replay.scan_own_math);
    let replayed = replay.style;
    assert!(replayed.shares_inherited_with(&next));
    assert_eq!(replayed.get("--other"), next.get("--other"));
    assert_eq!(replayed.own()["left"], "4px");
    assert!(inputs.apply(&rules, &matched, &next, true).is_none());
    for (k, v) in [
        ("--gap", "3px"),
        ("--fallback", "5px"),
        ("color", "green"),
        ("writing-mode", "vertical-lr"),
        ("direction", "rtl"),
    ] {
        let mut changed = next.clone();
        changed.insert(k.into(), v.into());
        assert!(
            inputs.apply(&rules, &matched, &changed, false).is_none(),
            "{k}"
        );
    }
    let changed = declarations("left", "6px");
    assert!(
        inputs
            .apply(&changed, &ranked(&changed), &next, false)
            .is_none()
    );
    let mut reranked = matched.clone();
    reranked[1].0.layer += 1;
    assert!(inputs.apply(&rules, &reranked, &next, false).is_none());
}

#[test]
fn changed_font_size_only_replays_implicit_inheritance() {
    let parent = parent();
    let mut next = parent.clone();
    next.insert("font-size".into(), "21px".into());
    for (name, value, allowed) in [
        ("font", "16px serif", false),
        ("font-size", "16px", false),
        ("margin", "1em", true),
    ] {
        let rules = declarations(name, value);
        let matched = ranked(&rules);
        let mut inputs = Inputs::default();
        let mut style = parent.inherit_from();
        style.insert("color".into(), "blue".into());
        inputs.remember(&rules, &matched, &parent, &mut style, false, false);
        assert!(inputs.apply(&rules, &matched, &parent, false).is_some());
        let result = inputs.apply(&rules, &matched, &next, false);
        assert_eq!(result.is_some(), allowed);
        if let Some(Replay { style, .. }) = result {
            assert_eq!(style.get("font-size"), next.get("font-size"));
            assert_eq!(style.get("color").unwrap(), "blue");
        }
    }
}

#[test]
fn explicit_font_inherit_requires_exact_inherited_values() {
    let mut parent = parent();
    parent.insert("font-weight".into(), "400".into());
    parent.insert("font-family".into(), "serif".into());
    parent.insert("line-height".into(), "20px".into());
    parent.insert("left".into(), "2px".into());
    for name in ["font", "font-family", "font-size", "line-height"] {
        let rules = declarations(name, " InHeRiT ");
        let matched = ranked(&rules);
        let mut style = parent.inherit_from();
        super::super::apply(&mut style, &matched, &parent, false, None);
        let mut inputs = Inputs::default();
        inputs.remember(&rules, &matched, &parent, &mut style, false, false);
        let mut other = parent.clone();
        other.insert("left".into(), "7px".into());
        let replay = inputs.apply(&rules, &matched, &other, false).unwrap();
        assert_eq!(replay.style, style);
        assert!(!replay.style.contains_key("left"));
        for (key, value) in [
            ("font-weight", "700"),
            ("font-size", "18px"),
            ("font-family", "sans-serif"),
            ("line-height", "24px"),
            ("color", "green"),
        ] {
            let mut changed = parent.clone();
            changed.insert(key.into(), value.into());
            assert!(
                inputs.apply(&rules, &matched, &changed, false).is_none(),
                "{name}/{key}"
            );
        }
        style.mark_explicit_inherit("left");
        let mut blocked = Inputs::default();
        blocked.remember(&rules, &matched, &parent, &mut style, false, false);
        assert!(blocked.groups.is_empty());
    }
}

#[test]
fn long_font_rule_preserves_the_last_u8_index() {
    let mut rules = declarations("font", "inherit");
    let declarations = &mut Arc::make_mut(&mut rules[0].rule).declarations;
    declarations.resize(MAX_DECLARATIONS, declarations[0].clone());
    let parent = parent();
    let mut style = parent.inherit_from();
    let matched = ranked(&rules);
    super::super::apply(&mut style, &matched, &parent, false, None);
    let mut inputs = Inputs::default();
    inputs.remember(&rules, &matched, &parent, &mut style, false, false);
    assert!(inputs.apply(&rules, &matched, &parent, false).is_some());
    assert_eq!(
        inputs.groups[&key(&matched)].rules.indices.last(),
        Some(&u8::MAX)
    );
    let declarations = &mut Arc::make_mut(&mut rules[0].rule).declarations;
    declarations.push(declarations[0].clone());
    assert!(Rules::capture(&rules, &ranked(&rules)).is_none());
}

#[test]
fn rejects_dynamic_inputs_and_explicit_parent_reads() {
    let mut parent = parent();
    parent.insert("--indirect".into(), "var(--other)".into());
    for (name, value) in [
        ("--own", "1px"),
        ("all", "unset"),
        ("left", "attr(x px)"),
        ("left", "if(media(width > 1px): 2px; else: 3px)"),
        ("left", "var(--indirect)"),
        ("left", "var(var(--name))"),
        ("left", "inherit"),
        ("color", "inherit"),
        ("font-weight", "inherit"),
    ] {
        let rules = declarations(name, value);
        let matched = ranked(&rules);
        let mut inputs = Inputs::default();
        let mut style = parent.inherit_from();
        super::super::apply(&mut style, &matched, &parent, false, None);
        inputs.remember(&rules, &matched, &parent, &mut style, false, false);
        assert!(inputs.groups.is_empty(), "{name} {value}");
    }
}

#[test]
fn bounds_retained_inputs_without_charging_parent_own_or_unread_variables() {
    let mut parent = parent();
    parent.insert("background-image".into(), "x".repeat(BUDGET));
    parent.insert("--large".into(), "x".repeat(BUDGET));
    let mut style = parent.inherit_from();
    let mut inputs = Inputs::default();
    let reads = (0..=MAX_READS)
        .map(|i| format!("var(--x{i})"))
        .collect::<String>();
    for value in ["var(--large)", &reads, &"x".repeat(BUDGET)] {
        let rules = declarations("left", value);
        inputs.remember(&rules, &ranked(&rules), &parent, &mut style, false, false);
        assert_eq!(inputs.bytes, 0);
    }
    let mut rules = declarations("left", "1vw");
    rules.resize(MAX_GROUPS + 1, rules[0].clone());
    for (i, entry) in rules.iter_mut().enumerate() {
        entry.order = i + 1;
    }
    for order in 0..=MAX_GROUPS {
        let matched = ranked(&rules[order..]);
        inputs.remember(&rules, &matched, &parent, &mut style, false, false);
    }
    assert_eq!(inputs.groups.len(), MAX_GROUPS);
    assert!(inputs.bytes <= BUDGET);
    for template in inputs.groups.values() {
        assert_eq!(template.before_lengths.custom_key(), 0);
        assert_eq!(template.inherited.custom_key(), 0);
        assert!(template.inherited.own().is_empty());
    }
}
