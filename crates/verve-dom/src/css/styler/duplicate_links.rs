use super::{Dom, Environment, Origin, Sheet, Styler};
use crate::css::Computed;
use url::Url;

fn link(css: &str) -> Sheet {
    Sheet::parse(css).with_base(Url::parse("https://example.org/a.css").expect("base"))
}

fn check_width(sheets: &[&Sheet], width: f32, rules: usize, expected: &str) {
    let dom = Dom::new();
    let entries: Vec<_> = sheets
        .iter()
        .map(|&s| (Origin::Author, s, dom.document))
        .collect();
    let styler = Styler::new(
        &entries,
        &Environment {
            width,
            ..Environment::default()
        },
    );
    assert_eq!(
        styler.rules.iter().filter(|rule| rule.active()).count(),
        rules
    );
    let computed = Computed::cascade(&dom, &styler);
    assert_eq!(computed.get(dom.body, "width"), Some(expected));
}

#[test]
fn last_copy_wins_and_removing_it_restores_the_intervening_sheet() {
    let first = link("body { width: 10px }");
    let middle = Sheet::parse("body { width: 20px }");
    let last = first.clone();
    check_width(&[&first, &middle, &last], 800., 2, "10px");
    check_width(&[&first, &middle], 800., 2, "20px");
    let changed = link("body { width: 30px }");
    check_width(&[&first, &middle, &changed], 800., 3, "30px");
}

#[test]
fn named_layers_keep_the_first_declaration_but_anonymous_layers_stay_distinct() {
    let a = link("@layer a { body { width: 10px } }");
    let b = Sheet::parse("@layer b { body { width: 20px } }");
    check_width(&[&a, &b, &a], 800., 2, "20px");
    let anonymous = link("@layer { body { width: 10px } }");
    check_width(&[&anonymous, &b, &anonymous], 800., 3, "10px");
}

#[test]
fn repeated_media_queries_share_only_the_current_cascades_answers() {
    let first = link("@media (min-width: 600px) { .a { width: 20px } .b { width: 34px } }");
    let second = link(
        "@media (min-width: 600px) { .a { height: 20px } }
                       @media (prefers-reduced-motion: reduce) { .c { height: 1px } }",
    );
    for (width, reduced) in [(800., false), (420., false), (800., true), (420., true)] {
        let env = Environment {
            width,
            reduced_motion: reduced,
            ..Environment::default()
        };
        let mut media = super::ActiveMedia::new(&env);
        let mut freq = super::FxHashMap::default();
        for rule in first.rules.iter().chain(second.rules.iter()) {
            let state = media.initial_state(rule, &mut freq);
            assert_eq!(
                state == super::RuleState::Active,
                rule.media.iter().all(|q| q.matches(&env))
            );
        }
        assert_eq!(freq.get("a").copied(), (width >= 600.).then_some(2));
        assert_eq!(freq.get("c").copied(), reduced.then_some(1));
        assert_eq!(media.results.len(), 2);
        for rule in first.rules.iter().chain(second.rules.iter()) {
            assert_eq!(
                media.matches(rule),
                rule.media.iter().all(|q| q.matches(&env))
            );
        }
        assert_eq!(media.results.len(), 2);
    }
}

#[test]
fn changing_one_inactive_media_condition_only_matters_when_the_rule_flips() {
    let one = link(
        "@media (min-width: 600px) { @media (prefers-reduced-motion: reduce) { .x { height: 1px } } }",
    );
    let two =
        link("@media (min-width: 600px) { @media (min-width: 900px) { .y { height: 2px } } }");
    let env = |width, reduced_motion| Environment {
        width,
        reduced_motion,
        ..Environment::default()
    };
    let mut dom = Dom::new();
    dom.set_attr(dom.body, "class", "x y");
    dom.take_changes();
    let changed = |before, after| {
        let mut styler = Styler::new(
            &[
                (Origin::Author, &one, dom.document),
                (Origin::Author, &two, dom.document),
            ],
            &before,
        );
        styler
            .set_environment(&after, &dom)
            .expect("local media rules")
            .contains(&dom.body)
    };
    assert!(!changed(env(500., false), env(700., false)));
    assert!(changed(env(700., false), env(700., true)));
    assert!(changed(env(700., true), env(500., true)));
    assert!(changed(env(800., false), env(900., false)));
    assert!(!changed(env(950., true), env(960., true)));
}

#[test]
fn media_is_rechecked_for_each_new_environment() {
    let a = link("@media (min-width: 600px) { body { width: 10px } }");
    let b = Sheet::parse("body { width: 20px }");
    check_width(&[&a, &b, &a], 400., 1, "20px");
    check_width(&[&a, &b, &a], 800., 2, "10px");
}

#[test]
fn only_identical_author_links_in_the_same_tree_and_scope_share_rules() {
    let a = link("body { width: 10px }");
    let base = a
        .clone()
        .with_base(Url::parse("https://example.org/b.css").expect("base"));
    let mut scoped = a.clone();
    scoped.set_scope_root(Some(5));
    let mut edited = a.clone();
    edited.rules = Sheet::parse("body { width: 30px }").rules;
    let inline = Sheet::parse("body { width: 10px }");
    let author = (Origin::Author, &a, 1);
    for other in [
        (Origin::Author, &base, 1),
        (Origin::Author, &scoped, 1),
        (Origin::Author, &edited, 1),
        (Origin::Author, &a, 2),
        (Origin::User, &a, 1),
    ] {
        assert_eq!(
            Styler::new(&[author, other], &Environment::default())
                .rules
                .len(),
            2
        );
    }
    check_width(&[&inline, &inline], 800., 2, "10px");
}
