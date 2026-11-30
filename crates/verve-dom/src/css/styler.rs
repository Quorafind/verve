//! The rules of every sheet, indexed so that an element is matched only against the rules that
//! could apply to it.

use std::collections::HashMap;
use std::sync::Arc;

use super::animate::Keyframes;
use super::cascade::{Origin, says_revert_layer};
use super::layer::LayerOrder;
use super::media::Environment;
use super::profile;
use super::pseudo::PseudoElement;
use super::scope::{Reach, ScopeIndex};
use super::selector::{Combinator, Compound, Pseudo, Visit};
use super::sheet::{Rule, Sheet};
use crate::dom::{Dom, NodeId};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum RuleKey {
    Id(String),
    Class(String),
    Tag(String),
    Any,
}

/// The rules by what their subject must be, each list in the order the rules came; found by a
/// borrowed name, so that asking for an element's candidates allocates nothing.
#[derive(Clone, Default)]
struct Buckets {
    any: Vec<(usize, usize)>,
    ids: HashMap<String, Vec<(usize, usize)>>,
    classes: HashMap<String, Vec<(usize, usize)>>,
    tags: HashMap<String, Vec<(usize, usize)>>,
}

/// A rule of a sheet: where it comes from, its place in the order of all rules, and the tree
/// its sheet is in (the user agent's apply in every tree).
#[derive(Clone)]
pub(super) struct RuleEntry {
    pub(super) origin: Origin,
    pub(super) order: usize,
    pub(super) tree: NodeId,
    /// The place of the `@layer` the rule is in among those of all sheets; `LAYERLESS` when it
    /// is in none.
    pub(super) layer: u32,
    /// Whether a selector of the rule picks the node itself: only those are candidates by tree.
    own: bool,
    pub(super) rule: Rule,
    /// For each selector of the rule, what the elements above its subject must have.
    pub(super) required: Vec<Vec<u64>>,
}

/// The rules of every sheet, filed by what their subjects must be, so a node is matched only
/// against the rules that could apply to it, and by the tree the sheet is in — a shadow tree's
/// rules are its own, `:host` and `::slotted` the rules that reach out of one.
#[derive(Clone, Default)]
pub struct Styler {
    pub(super) rules: Vec<RuleEntry>,
    buckets: Buckets,
    scope: ScopeIndex,
    env: Environment,
    /// How many layers the sheets declare: the order between two layers is their numbering.
    pub(super) layers: u32,
    /// Whether any declaration says `revert-layer`: the history it needs is kept only then.
    pub(super) revert_layer: bool,
    /// The parts of elements the rules are about — `::before`, `::-webkit-scrollbar-thumb` —
    /// which are worked out beside each element. A page that says nothing about them pays
    /// nothing for them.
    pub(super) parts: Vec<PseudoElement>,
    /// Whether any rule has a `:focus-within` selector: moving the focus then changes the
    /// style of the ancestors of the elements it leaves and reaches.
    focus_within: bool,
    /// What the selectors of the rules reach beyond the element they are about.
    features: Features,
    /// Every `@keyframes` the sheets declare, by name; a later one of the same name wins.
    keyframes: HashMap<String, Arc<Keyframes>>,
}

/// What the selectors of the rules in use read beside the element itself, which decides what
/// else has to be worked out again when an element changes.
///
/// A changed element is worked out again with everything below it, so the combinators that read
/// ancestors need no flag. What a change reaches beside that is listed here.
#[derive(Clone, Debug, Default)]
pub struct Features {
    /// A selector reads the siblings of its subject, or how many there are (`+`, `~`, `:nth-*`,
    /// `:first-child`): a change can reach the siblings of an element, and a child coming or
    /// going those of the other children.
    pub(super) sibling: bool,
    /// One of them counts what comes after the subject (`:nth-last-child(2n)`,
    /// `:last-of-type`): a change can reach any of the siblings before it, not only those after.
    pub(super) sibling_back: Vec<Compound>,
    /// One of them asks only whether anything comes after the subject (`:last-child`,
    /// `:only-child`): a change can reach the sibling just before it, and those after. What each
    /// says of its element.
    pub(super) sibling_edge: Vec<Compound>,
    /// A selector has `:has()`: a change can reach any ancestor, as the subject of the rule.
    pub(super) has: bool,
    /// A `:has()` starts with `+` or `~`: the subject can also be a sibling before the change,
    /// or before one of its ancestors.
    pub(super) has_before: bool,
    /// A selector has `:empty`: a text changing from empty to not, or back, reaches its parent.
    pub(super) empty: bool,
    /// A selector has `:active`: the elements a button is held down inside are all reached.
    pub(crate) active: bool,
    /// What `:has()`, `:empty` and `:active` stand next to somewhere other than the subject
    /// (`.callout:has(.x) > .title`): when an element like one of these is reached because its
    /// answer may have moved, what the selector goes on to may have changed too, so it is worked
    /// out again with everything below it and beside it. One the anchors do not describe is
    /// worked out alone.
    anchors: Vec<Compound>,
    /// The shapes of elements that any `:has()` selector can evaluate on: only ancestors (or
    /// earlier siblings for `:has(+ ...)`) matching one of these need re-evaluation.
    has_subjects: Vec<Compound>,
    /// The shapes of elements that any `:empty` selector can evaluate on.
    empty_subjects: Vec<Compound>,
}

impl Features {
    fn note(&mut self, visit: Visit<'_>, in_has: bool) {
        match visit {
            Visit::Combinator(Combinator::Next | Combinator::Subsequent) if !in_has => {
                self.sibling = true;
            }
            Visit::Relative(Combinator::Next | Combinator::Subsequent) => self.has_before = true,
            Visit::Pseudo(Pseudo::Has(_)) => self.has = true,
            Visit::Pseudo(Pseudo::Nth { .. }) if !in_has => self.sibling = true,
            Visit::Pseudo(Pseudo::Empty) => self.empty = true,
            Visit::Pseudo(Pseudo::Active) => self.active = true,
            Visit::Anchor(compound) => push_unique(&mut self.anchors, compound.anchor()),
            Visit::HasSubject(compound) => push_unique(&mut self.has_subjects, compound.anchor()),
            Visit::EmptySubject(compound) => {
                push_unique(&mut self.empty_subjects, compound.anchor());
            }
            _ => {}
        }
    }

    /// Whether the style of what is beside and below `id` may follow a change of the answer
    /// `id` gives to `:has()`, `:empty` or `:active`.
    pub(super) fn is_anchor(&self, dom: &Dom, id: NodeId) -> bool {
        self.anchors.iter().any(|anchor| anchor.is_on(dom, id))
    }

    /// Whether `id` could be evaluated against any `:has()` rule in the active stylesheets.
    pub(super) fn is_has_subject(&self, dom: &Dom, id: NodeId) -> bool {
        self.has_subjects.iter().any(|shape| shape.is_on(dom, id))
    }

    /// Whether `id` could be evaluated against any `:empty` rule in the active stylesheets.
    pub(super) fn is_empty_subject(&self, dom: &Dom, id: NodeId) -> bool {
        self.empty_subjects.iter().any(|shape| shape.is_on(dom, id))
    }
}

fn push_unique(list: &mut Vec<Compound>, shape: Compound) {
    if !list.contains(&shape) {
        list.push(shape);
    }
}

impl Styler {
    /// The cascade of `sheets`, in order, each with where it comes from and the tree it is in,
    /// for `env`.
    pub fn new(sheets: &[(Origin, &Sheet, NodeId)], env: &Environment) -> Self {
        let mut out = Styler {
            env: env.clone(),
            ..Styler::default()
        };
        let order = LayerOrder::new(
            &sheets
                .iter()
                .map(|(_, sheet, tree)| (*tree, *sheet))
                .collect::<Vec<_>>(),
        );
        out.layers = order.count();
        for (_, sheet, _) in sheets {
            out.keyframes
                .extend(sheet.keyframes.iter().map(|(n, k)| (n.clone(), k.clone())));
        }
        for (ordinal, (origin, sheet, tree)) in sheets.iter().enumerate() {
            for rule in sheet
                .rules
                .iter()
                .filter(|r| r.media.iter().all(|m| m.matches(env)))
            {
                out.revert_layer |= rule.declarations.iter().any(says_revert_layer);
                out.focus_within |= rule.selectors.says(&|p| matches!(p, Pseudo::FocusWithin));
                for selector in &rule.selectors.0 {
                    selector.visit(true, false, &mut |visit, in_has| {
                        out.features.note(visit, in_has);
                    });
                }
                out.add_rule(*origin, *tree, rule, order.place(ordinal, rule.layer));
            }
        }
        out
    }

    fn add_rule(&mut self, origin: Origin, tree: NodeId, rule: &Rule, layer: u32) {
        let index = self.rules.len();
        let mut own = false;
        for (k, selector) in rule.selectors.0.iter().enumerate() {
            let list = match selector.key() {
                RuleKey::Any => &mut self.buckets.any,
                RuleKey::Id(name) => self.buckets.ids.entry(name).or_default(),
                RuleKey::Class(name) => self.buckets.classes.entry(name).or_default(),
                RuleKey::Tag(name) => self.buckets.tags.entry(name).or_default(),
            };
            list.push((index, k));
            if let Some(part) = selector.pseudo_element()
                && !self.parts.contains(&part)
            {
                self.parts.push(part);
            }
            for (shape, edge) in selector.after_readers() {
                if edge {
                    self.features.sibling_edge.push(shape);
                } else {
                    self.features.sibling_back.push(shape);
                }
            }
            let reach = selector.subject().reach;
            own |= reach == Reach::Own;
            self.scope.add(tree, (index, k), reach);
        }
        let order = index + 1;
        self.rules.push(RuleEntry {
            origin,
            order,
            tree,
            layer,
            own,
            rule: rule.clone(),
            required: rule
                .selectors
                .0
                .iter()
                .map(|selector| selector.ancestor_tokens())
                .collect(),
        });
    }

    /// How the rules are filed and what they read, as lines of text: for the benchmark.
    #[doc(hidden)]
    pub fn report(&self) -> String {
        let count = |lists: &HashMap<String, Vec<(usize, usize)>>| {
            lists.values().map(Vec::len).sum::<usize>()
        };
        let any = &self.buckets.any;
        let selector = |(index, k): &(usize, usize)| &self.rules[*index].rule.selectors.0[*k];
        let with_ancestors = any
            .iter()
            .filter(|at| !self.rules[at.0].required[at.1].is_empty())
            .count();
        let parts = any
            .iter()
            .filter(|at| selector(at).pseudo_element().is_some())
            .count();
        let single = any
            .iter()
            .filter(|at| selector(at).part_count() == 1)
            .count();
        format!(
            "rules {}; buckets: any {} ({} need an ancestor, {} about a pseudo-element, {} one compound), id {}, class {}, tag {}
  after-readers: count {:?}
  edge {:?}",
            self.rules.len(),
            any.len(),
            with_ancestors,
            parts,
            single,
            count(&self.buckets.ids),
            count(&self.buckets.classes),
            count(&self.buckets.tags),
            self.features.sibling_back,
            self.features.sibling_edge,
        )
    }

    /// What the selectors reach beside the element they are about.
    pub(crate) fn features(&self) -> &Features {
        &self.features
    }

    /// Whether any rule has a `:focus-within` selector.
    pub(crate) fn focus_within(&self) -> bool {
        self.focus_within
    }

    /// The `@keyframes` a name stands for.
    pub(super) fn keyframes(&self, name: &str) -> Option<Arc<Keyframes>> {
        self.keyframes.get(name).cloned()
    }

    pub fn environment(&self) -> &Environment {
        &self.env
    }

    /// The rules that could apply to `id` from the tree it is in, each with the selector of it
    /// to try.
    pub(super) fn candidates(&self, dom: &Dom, id: NodeId, tree: NodeId) -> Vec<(usize, usize)> {
        let Some(node) = dom.get(id) else {
            return Vec::new();
        };
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut add = |list: &Vec<(usize, usize)>| {
            out.extend(
                list.iter()
                    .copied()
                    .filter(|(index, _)| self.applies(*index, tree)),
            );
        };
        add(&self.buckets.any);
        if let Some(list) = node.tag().and_then(|tag| self.buckets.tags.get(tag)) {
            add(list);
        }
        if let Some(list) = node.attr("id").and_then(|id| self.buckets.ids.get(id)) {
            add(list);
        }
        for class in &node.classes {
            if let Some(list) = self.buckets.classes.get(class.as_str()) {
                add(list);
            }
        }
        profile::count(profile::Counter::Candidates, out.len());
        out.extend(self.scope.extra_candidates(dom, id));
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether the rule `index` is the tree `tree`'s business: its own rules, or the user
    /// agent's. A `:host`, `::slotted` or `::part` rule is asked of the element it reaches,
    /// not found among a node's own candidates.
    fn applies(&self, index: usize, tree: NodeId) -> bool {
        let entry = &self.rules[index];
        entry.own && (entry.origin != Origin::Author || entry.tree == tree)
    }
}
