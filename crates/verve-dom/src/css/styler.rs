//! The rules of every sheet, indexed so that an element is matched only against the rules that
//! could apply to it.

use std::collections::HashSet;
use std::sync::Arc;

use super::animate::Keyframes;
use super::apply::says_revert;
use super::bloom::{Bloom, bit_positions};
use super::calc::{has_sibling_count_fn, has_sibling_fn};
use super::cascade::Origin;
use super::font_units::{FontTable, SharedFontTable};
use super::layer::LayerOrder;
use super::logical::{WritingMode, maybe_logical, physical};
use super::media::Environment;
use super::profile;
use super::pseudo::PseudoElement;
use super::scope::{Reach, ScopeIndex};
use super::selector::{Combinator, Compound, Pseudo, Visit};
use super::sheet::{Declaration, RegisteredProperty, Rule, Sheet};
use super::shorthand::longhands;
use super::values::is_inherited;
use crate::dom::{Dom, Node, NodeId, NodeKind};
use crate::fxhash::{FxHashMap, FxHashSet};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum RuleKey {
    Id(String),
    Root,
    Class(String),
    Tag(String),
    Attr(String),
    Any,
}

const META_HAS_REQ: u32 = 1 << 20;
const META_MULTI_REQ: u32 = 1 << 21;
const META_PSEUDO: u32 = 1 << 22;
const META_POINTER: u32 = 1 << 23;
const META_AUTHOR: u32 = 1 << 24;

/// A compact inline bucket entry (12 bytes): rule and selector indices plus the first required
/// ancestor Bloom bit positions and flags, so unmatched candidates can be rejected in L1 cache
/// without chasing into `Styler::rules`.
#[derive(Clone, Copy)]
pub(super) struct BucketEntry {
    pub(super) rule: u32,
    pub(super) selector: u32,
    meta: u32,
}

impl BucketEntry {
    fn new(
        rule: usize,
        selector: usize,
        required: &[u64],
        pseudo: bool,
        pointer: bool,
        author: bool,
    ) -> Self {
        let mut meta = 0u32;
        if let Some(&first) = required.first() {
            let [b0, b1] = bit_positions(first);
            meta |= u32::from(b0) | (u32::from(b1) << 10) | META_HAS_REQ;
            if required.len() > 1 {
                meta |= META_MULTI_REQ;
            }
        }
        if pseudo {
            meta |= META_PSEUDO;
        }
        if pointer {
            meta |= META_POINTER;
        }
        if author {
            meta |= META_AUTHOR;
        }
        Self {
            rule: rule as u32,
            selector: selector as u32,
            meta,
        }
    }

    #[inline]
    pub(super) fn bit0(self) -> u16 {
        (self.meta & 0x3ff) as u16
    }

    #[inline]
    pub(super) fn bit1(self) -> u16 {
        ((self.meta >> 10) & 0x3ff) as u16
    }

    #[inline]
    pub(super) fn has_req(self) -> bool {
        self.meta & META_HAS_REQ != 0
    }

    #[inline]
    pub(super) fn has_multi_req(self) -> bool {
        self.meta & META_MULTI_REQ != 0
    }

    #[inline]
    pub(super) fn is_pseudo(self) -> bool {
        self.meta & META_PSEUDO != 0
    }

    #[inline]
    pub(super) fn is_pointer(self) -> bool {
        self.meta & META_POINTER != 0
    }

    #[inline]
    pub(super) fn is_author(self) -> bool {
        self.meta & META_AUTHOR != 0
    }
}

/// The rules by what their subject must be, each list in the order the rules came; found by a
/// borrowed name, so that asking for an element's candidates allocates nothing.
#[derive(Clone, Default)]
struct Buckets {
    any: Vec<BucketEntry>,
    root: Vec<BucketEntry>,
    ids: FxHashMap<String, Vec<BucketEntry>>,
    classes: FxHashMap<String, Vec<BucketEntry>>,
    tags: FxHashMap<String, Vec<BucketEntry>>,
    attrs: FxHashMap<String, Vec<BucketEntry>>,
}

impl Buckets {
    fn push(&mut self, key: RuleKey, entry: BucketEntry) {
        let list = match key {
            RuleKey::Any => &mut self.any,
            RuleKey::Root => &mut self.root,
            RuleKey::Id(name) => self.ids.entry(name).or_default(),
            RuleKey::Class(name) => self.classes.entry(name).or_default(),
            RuleKey::Tag(name) => self.tags.entry(name).or_default(),
            RuleKey::Attr(name) => self.attrs.entry(name).or_default(),
        };
        list.push(entry);
    }
}

/// A rule of a sheet: where it comes from, its place in the order of all rules, and the tree
/// its sheet is in (the user agent's apply in every tree).
#[derive(Clone)]
pub(super) struct RuleEntry {
    pub(super) origin: Origin,
    pub(super) order: usize,
    pub(super) tree: NodeId,
    /// Parent element of the owning `<style>` element for implicit `@scope` rules.
    pub(super) scope_root: Option<NodeId>,
    /// The place of the `@layer` the rule is in among those of all sheets; `LAYERLESS` when it
    /// is in none.
    pub(super) layer: u32,
    pub(super) rule: Arc<Rule>,
}

/// The rules of every sheet, filed by what their subjects must be, so a node is matched only
/// against the rules that could apply to it, and by the tree the sheet is in — a shadow tree's
/// rules are its own, `:host` and `::slotted` the rules that reach out of one.
#[derive(Clone, Default)]
pub struct Styler {
    pub(super) rules: Vec<RuleEntry>,
    buckets: Buckets,
    /// Subset of `buckets` whose selector can differ between identical siblings under the same
    /// parent (`+`/`~`, `:nth-*`, `:has()`, `:dir()`, `:scope`, or `@scope`).
    sibling_buckets: Buckets,
    has_sibling_buckets: bool,
    /// Subset of `buckets` whose non-subject ancestor chain depends on sibling position or
    /// combinators (e.g. `.row:nth-child(even) .label` or `.a + .row .label`), disqualifying
    /// cross-parent cousin style sharing for matching descendants.
    cousin_buckets: Buckets,
    has_cousin_buckets: bool,
    scope: ScopeIndex,
    env: Environment,
    /// What the fonts of the elements measure.
    fonts: SharedFontTable,
    /// If every author rule belongs to a single tree, that tree's root: allows skipping per-rule
    /// tree checks in the common non-shadow-DOM case.
    single_tree: Option<NodeId>,
    /// Whether any rule has required ancestor Bloom tokens.
    uses_ancestors: bool,
    /// How many layers the sheets declare: the order between two layers is their numbering.
    pub(super) layers: u32,
    /// Whether any declaration says `revert` or `revert-layer`: the history it needs is kept only then.
    pub(super) revert: bool,
    /// The parts of elements the rules are about — `::before`, `::-webkit-scrollbar-thumb` —
    /// which are worked out beside each element. A page that says nothing about them pays
    /// nothing for them.
    pub(super) parts: Vec<PseudoElement>,
    /// What the selectors of the rules reach beyond the element they are about.
    features: Features,
    /// Every `@keyframes` the sheets declare, by name; a later one of the same name wins.
    keyframes: FxHashMap<String, Arc<Keyframes>>,
    /// Whether any of them has a length in a unit of the viewport.
    viewport_keyframes: bool,
    /// Every valid `@property` definition across active sheets, keyed by custom property name.
    pub(super) properties: FxHashMap<String, RegisteredProperty>,
    /// Whether any active rule is enclosed in a `@container` query.
    pub(super) has_container_queries: bool,
    /// Whether any active rule is enclosed in a `@starting-style` block.
    pub(super) has_starting_style: bool,
}

/// A sibling compound on the right side of `+` or `~`, optionally bounded by a `>` parent shape.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SiblingTarget {
    shape: Compound,
    parent: Option<Compound>,
}

impl SiblingTarget {
    fn matches(&self, dom: &Dom, parent: NodeId, sibling: NodeId) -> bool {
        self.shape.is_on(dom, sibling)
            && self
                .parent
                .as_ref()
                .is_none_or(|want| want.is_on(dom, parent))
    }
}

/// What the selectors of the rules in use read beside the element itself, which decides what
/// else has to be worked out again when an element changes.
///
/// A changed element is worked out again with everything below it, so the combinators that read
/// ancestors need no flag. What a change reaches beside that is listed here.
#[derive(Clone, Debug, Default)]
pub struct Features {
    /// A selector reads the siblings of its subject, or how many there are (`+`, `~`, `:nth-*`,
    /// `:first-child`), or a declaration uses `sibling-index()` / `sibling-count()`: a change can
    /// reach the siblings of an element, and a child coming or going those of the other children.
    pub(super) sibling: bool,
    /// A declaration uses `sibling-count()`: adding or removing any child under a parent changes
    /// `sibling-count()` for all earlier siblings as well as later ones.
    pub(super) sibling_count: bool,
    /// A selector uses `:nth-*(... of S)` outside `:has()`: attribute/class changes on a sibling
    /// can change counts for both earlier and later siblings.
    pub(super) sibling_nth_of: bool,
    /// Targets reachable only as the immediate next sibling of a changed element (`+` without a
    /// preceding `+`/`~`).
    sibling_next: Vec<SiblingTarget>,
    /// Targets reachable as any later sibling of a changed element (`~`, chained `+`, or nested).
    sibling_subsequent: Vec<SiblingTarget>,
    /// One of them counts what comes after the subject (`:nth-last-child(2n)`,
    /// `:last-of-type`): a change can reach any of the siblings before it, not only those after.
    pub(super) sibling_back: Vec<Compound>,
    /// One of them asks only whether anything comes after the subject (`:last-child`,
    /// `:only-child`): a change can reach the sibling just before it, and those after. What each
    /// says of its element.
    pub(super) sibling_edge: Vec<Compound>,
    /// A selector reads the `style` attribute (`[style]`) or `content: attr(style)`.
    pub(super) reads_style_attr: bool,
    /// Non-inherited properties explicitly declared with `inherit` in any active rule.
    pub(super) explicit_inherits: HashSet<String>,
    /// An active rule declares `all: inherit`.
    pub(super) inherit_all: bool,
    /// A selector has `:has()`: a change can reach any ancestor, as the subject of the rule.
    pub(super) has: bool,
    /// A `:has()` starts with `+` or `~`: the subject can also be a sibling before the change,
    /// or before one of its ancestors.
    pub(super) has_before: bool,
    /// A selector has `:empty`: a text changing from empty to not, or back, reaches its parent.
    pub(super) empty: bool,
    /// A selector has `:active`: the elements a button is held down inside are all reached.
    pub(crate) active: bool,
    /// A selector or scope boundary tests `:focus-within`.
    focus_within: bool,
    /// A selector or scope boundary observes custom element upgrades.
    pub(super) defined: bool,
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
            Visit::Pseudo(Pseudo::Nth { of, .. }) if !in_has => {
                self.sibling = true;
                if of.is_some() {
                    self.sibling_nth_of = true;
                }
            }
            Visit::Pseudo(Pseudo::Empty) => self.empty = true,
            Visit::Pseudo(Pseudo::Active) => self.active = true,
            Visit::Pseudo(Pseudo::FocusWithin) => self.focus_within = true,
            Visit::Pseudo(Pseudo::Defined) => self.defined = true,
            Visit::StyleAttr => self.reads_style_attr = true,
            Visit::SiblingTarget {
                shape,
                parent,
                next_only,
            } if !in_has => {
                self.sibling = true;
                let target = SiblingTarget {
                    shape: shape.map_or_else(Compound::default, Compound::anchor),
                    parent: parent.map(Compound::anchor),
                };
                let list = if next_only {
                    &mut self.sibling_next
                } else {
                    &mut self.sibling_subsequent
                };
                if !list.contains(&target) {
                    list.push(target);
                }
            }
            Visit::Anchor(compound) => push_unique(&mut self.anchors, compound.anchor()),
            Visit::HasSubject(compound) => push_unique(&mut self.has_subjects, compound.anchor()),
            Visit::EmptySubject(compound) => {
                push_unique(&mut self.empty_subjects, compound.anchor());
            }
            _ => {}
        }
    }

    fn note_declarations(&mut self, declarations: &[Declaration]) {
        for decl in declarations {
            if has_sibling_fn(&decl.value) {
                self.sibling = true;
                if has_sibling_count_fn(&decl.value) {
                    self.sibling_count = true;
                }
            }
            if decl.name == "content"
                && decl.value.contains("attr(")
                && decl.value.to_ascii_lowercase().contains("style")
            {
                self.reads_style_attr = true;
            }
            if decl.value.trim().eq_ignore_ascii_case("inherit") {
                if decl.name == "all" {
                    self.inherit_all = true;
                } else {
                    let mut note_inherit = |prop: &str| {
                        for name in longhands(prop) {
                            if !is_inherited(&name) {
                                self.explicit_inherits.insert(name);
                            }
                        }
                    };
                    note_inherit(&decl.name);
                    if maybe_logical(&decl.name) {
                        for wm in [
                            WritingMode::HorizontalTb,
                            WritingMode::VerticalRl,
                            WritingMode::VerticalLr,
                        ] {
                            for rtl in [false, true] {
                                if let Some(mapped) = physical(&decl.name, "inherit", rtl, wm) {
                                    for (phys, _) in mapped {
                                        note_inherit(&phys);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Whether attribute/class mutations on an element can reach any sibling without a child-list
    /// mutation.
    pub(super) fn has_attr_sibling_reach(&self) -> bool {
        self.sibling_nth_of || !self.sibling_next.is_empty() || !self.sibling_subsequent.is_empty()
    }

    pub(super) fn has_subsequent_targets(&self) -> bool {
        !self.sibling_subsequent.is_empty()
    }

    pub(super) fn has_next_targets(&self) -> bool {
        !self.sibling_next.is_empty()
    }

    pub(super) fn is_subsequent_target(&self, dom: &Dom, parent: NodeId, sibling: NodeId) -> bool {
        self.sibling_subsequent
            .iter()
            .any(|target| target.matches(dom, parent, sibling))
    }

    pub(super) fn is_next_target(&self, dom: &Dom, parent: NodeId, sibling: NodeId) -> bool {
        self.sibling_next
            .iter()
            .any(|target| target.matches(dom, parent, sibling))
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
            fonts: SharedFontTable::default(),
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
            out.viewport_keyframes |= sheet.keyframes.iter().any(|(_, k)| k.uses_viewport());
            for prop in &sheet.properties {
                out.properties.insert(prop.name.clone(), prop.clone());
            }
        }
        let mut class_freq: FxHashMap<&str, usize> = FxHashMap::default();
        for (_, sheet, _) in sheets {
            for rule in &sheet.rules {
                if !rule.media.iter().all(|m| m.matches(env)) {
                    continue;
                }
                for selector in &rule.selectors.0 {
                    for class in selector.subject().classes() {
                        *class_freq.entry(class.as_str()).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut author_tree: Option<Option<NodeId>> = None;
        for (ordinal, (origin, sheet, tree)) in sheets.iter().enumerate() {
            for rule in sheet
                .rules
                .iter()
                .filter(|r| r.media.iter().all(|m| m.matches(env)))
            {
                if *origin == Origin::Author {
                    author_tree = Some(match author_tree {
                        None => Some(*tree),
                        Some(Some(prev)) if prev == *tree => Some(prev),
                        _ => None,
                    });
                }
                out.revert |= rule.declarations.iter().any(says_revert);
                out.has_container_queries |= !rule.containers.is_empty();
                out.has_starting_style |= rule.starting;
                out.features.note_declarations(&rule.declarations);
                for scope in &rule.scopes {
                    for list in scope.root.iter().chain(scope.limit.iter()) {
                        for selector in &list.0 {
                            selector.visit(false, false, &mut |visit, in_has| {
                                out.features.note(visit, in_has);
                            });
                        }
                    }
                }
                for selector in &rule.selectors.0 {
                    selector.visit(true, false, &mut |visit, in_has| {
                        out.features.note(visit, in_has);
                    });
                }
                out.add_rule(
                    *origin,
                    *tree,
                    sheet.scope_root(),
                    rule,
                    order.place(ordinal, rule.layer),
                    &class_freq,
                );
            }
        }
        out.single_tree = author_tree.flatten();
        out
    }

    fn add_rule(
        &mut self,
        origin: Origin,
        tree: NodeId,
        scope_root: Option<NodeId>,
        rule: &Arc<Rule>,
        layer: u32,
        class_freq: &FxHashMap<&str, usize>,
    ) {
        let index = self.rules.len();
        let author = origin == Origin::Author;
        let has_scopes = !rule.scopes.is_empty();
        let uses_sibling_fn = rule.declarations.iter().any(|d| has_sibling_fn(&d.value));
        for (k, selector) in rule.selectors.0.iter().enumerate() {
            let required = &rule.required[k];
            if !required.is_empty() {
                self.uses_ancestors = true;
            }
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
            let subject = selector.subject();
            let reach = subject.reach;
            let entry = BucketEntry::new(
                index,
                k,
                required,
                selector.pseudo_element().is_some(),
                rule.selector_pointer[k],
                author,
            );
            if reach == Reach::Own {
                if subject.foreign {
                    continue;
                }
                let key = selector.key_with(class_freq);
                if (has_scopes || uses_sibling_fn || selector.is_sibling_sensitive())
                    && !matches!(key, RuleKey::Root)
                {
                    self.sibling_buckets.push(key.clone(), entry);
                    self.has_sibling_buckets = true;
                }
                if selector.is_cousin_sensitive() && !matches!(key, RuleKey::Root) {
                    self.cousin_buckets.push(key.clone(), entry);
                    self.has_cousin_buckets = true;
                }
                self.buckets.push(key, entry);
            } else {
                self.scope.add(tree, entry, reach);
            }
        }
        let order = index + 1;
        self.rules.push(RuleEntry {
            origin,
            order,
            tree,
            scope_root,
            layer,
            rule: Arc::clone(rule),
        });
    }

    /// How the rules are filed and what they read, as lines of text: for the benchmark.
    #[doc(hidden)]
    pub fn report(&self) -> String {
        let count = |lists: &FxHashMap<String, Vec<BucketEntry>>| {
            lists.values().map(Vec::len).sum::<usize>()
        };
        let any = &self.buckets.any;
        let selector = |entry: &BucketEntry| {
            &self.rules[entry.rule as usize].rule.selectors.0[entry.selector as usize]
        };
        let with_ancestors = any.iter().filter(|at| at.has_req()).count();
        let parts = any.iter().filter(|at| at.is_pseudo()).count();
        let single = any
            .iter()
            .filter(|at| selector(at).part_count() == 1)
            .count();
        format!(
            "rules {}; buckets: any {} ({} need an ancestor, {} about a pseudo-element, {} one compound), root {}, id {}, class {}, tag {}, attr {}
  after-readers: count {:?}
  edge {:?}",
            self.rules.len(),
            any.len(),
            with_ancestors,
            parts,
            single,
            self.buckets.root.len(),
            count(&self.buckets.ids),
            count(&self.buckets.classes),
            count(&self.buckets.tags),
            count(&self.buckets.attrs),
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
        self.features.focus_within
    }

    /// The `@keyframes` a name stands for.
    pub(super) fn keyframes(&self, name: &str) -> Option<Arc<Keyframes>> {
        self.keyframes.get(name).cloned()
    }

    pub fn environment(&self) -> &Environment {
        &self.env
    }

    pub(super) fn fonts(&self) -> &FontTable {
        &self.fonts
    }

    pub(super) fn shared_fonts(&self) -> SharedFontTable {
        SharedFontTable::clone(&self.fonts)
    }

    /// Whether what an `@keyframes` rule comes to depends on the size of the window.
    pub(crate) fn viewport_keyframes(&self) -> bool {
        self.viewport_keyframes
    }

    /// Measures the fonts of the elements with `fonts` from here on.
    pub(crate) fn set_fonts(&mut self, fonts: SharedFontTable) {
        self.fonts = fonts;
    }

    /// Updates the stored environment in place when no `@media` query flipped.
    pub(crate) fn set_environment(&mut self, env: Environment) {
        self.env = env;
    }

    #[inline]
    pub(super) fn uses_ancestors(&self) -> bool {
        self.uses_ancestors
    }

    #[inline]
    pub(super) fn is_single_tree(&self, tree: NodeId) -> bool {
        self.single_tree == Some(tree)
    }

    #[inline]
    fn entry_passes_bloom(&self, cand: BucketEntry, bloom: Option<&Bloom>) -> bool {
        let Some(bloom) = bloom else {
            return true;
        };
        if cand.has_req() && !bloom.may_have_bits(cand.bit0(), cand.bit1()) {
            return false;
        }
        if cand.has_multi_req() {
            let entry = &self.rules[cand.rule as usize];
            if !entry.rule.required[cand.selector as usize][1..]
                .iter()
                .all(|token| bloom.may_have(*token))
            {
                return false;
            }
        }
        true
    }

    #[inline]
    pub(super) fn has_sibling_or_cousin_buckets(&self) -> bool {
        self.has_sibling_buckets || self.has_cousin_buckets
    }

    /// Whether any universal (`any`) sibling-sensitive rule passes the ancestor Bloom filter of
    /// the current parent. Computed once per parent and reused across all its children.
    pub(super) fn any_sibling_sensitive_active(&self, bloom: Option<&Bloom>) -> bool {
        self.has_sibling_buckets
            && self
                .sibling_buckets
                .any
                .iter()
                .any(|&cand| self.entry_passes_bloom(cand, bloom))
    }

    /// Whether any universal (`any`) cousin-sensitive rule passes the ancestor Bloom filter.
    pub(super) fn any_cousin_sensitive_active(&self, bloom: Option<&Bloom>) -> bool {
        self.has_cousin_buckets
            && self
                .cousin_buckets
                .any
                .iter()
                .any(|&cand| self.entry_passes_bloom(cand, bloom))
    }

    /// Whether any sibling-sensitive rule could candidate-match `node` under the current parent's
    /// ancestor Bloom filter. Returning `false` proves two identical siblings under this parent
    /// match the exact same rule set.
    pub(super) fn may_match_sibling_sensitive(
        &self,
        node: &Node,
        bloom: Option<&Bloom>,
        any_active: bool,
    ) -> bool {
        self.has_sibling_buckets
            && self.may_match_bucket_set(&self.sibling_buckets, node, bloom, any_active)
    }

    /// Whether any cousin-sensitive rule (an ancestor selector reading sibling state) could
    /// candidate-match `node` under the current ancestor Bloom filter.
    pub(super) fn may_match_cousin_sensitive(
        &self,
        node: &Node,
        bloom: Option<&Bloom>,
        any_active: bool,
    ) -> bool {
        self.has_cousin_buckets
            && self.may_match_bucket_set(&self.cousin_buckets, node, bloom, any_active)
    }

    fn may_match_bucket_set(
        &self,
        buckets: &Buckets,
        node: &Node,
        bloom: Option<&Bloom>,
        any_active: bool,
    ) -> bool {
        if any_active {
            return true;
        }
        let check = |list: &[BucketEntry]| {
            list.iter()
                .any(|&cand| self.entry_passes_bloom(cand, bloom))
        };
        if !buckets.tags.is_empty()
            && let Some(list) = node.tag().and_then(|tag| buckets.tags.get(tag))
            && check(list)
        {
            return true;
        }
        if !buckets.ids.is_empty()
            && let Some(list) = node.attr("id").and_then(|id| buckets.ids.get(id))
            && check(list)
        {
            return true;
        }
        if !buckets.classes.is_empty() {
            for class in node.classes() {
                if let Some(list) = buckets.classes.get(class.as_ref())
                    && check(list)
                {
                    return true;
                }
            }
        }
        if !buckets.attrs.is_empty() {
            for (name, _) in node.attrs() {
                if let Some(list) = buckets.attrs.get(name.as_ref())
                    && check(list)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Visits every candidate selector that could apply to `id` without allocating.
    /// `from_scope` is true for cross-tree candidates (`:host`, `::slotted`, `::part`).
    pub(super) fn for_each_candidate(
        &self,
        dom: &Dom,
        id: NodeId,
        mut visit: impl FnMut(BucketEntry, bool),
    ) {
        let Some(node) = dom.get(id) else {
            return;
        };
        let mut count = 0usize;
        let counting = profile::is_enabled();
        let mut emit = |list: &[BucketEntry], from_scope: bool| {
            if counting {
                count += list.len();
            }
            for &entry in list {
                visit(entry, from_scope);
            }
        };
        emit(&self.buckets.any, false);
        if !self.buckets.root.is_empty() && is_document_root(dom, node) {
            emit(&self.buckets.root, false);
        }
        if let Some(list) = node.tag().and_then(|tag| self.buckets.tags.get(tag)) {
            emit(list, false);
        }
        if let Some(list) = node.attr("id").and_then(|id| self.buckets.ids.get(id)) {
            emit(list, false);
        }
        let classes = node.classes();
        if !classes.is_empty() {
            self.for_each_class_candidate(classes, |list| emit(list, false));
        }
        if !self.buckets.attrs.is_empty() {
            for (name, _) in node.attrs() {
                if let Some(list) = self.buckets.attrs.get(name.as_ref()) {
                    emit(list, false);
                }
            }
        }
        if self.scope.has_any() {
            self.scope.for_each_extra(dom, id, |list| emit(list, true));
        }
        if counting {
            profile::count(profile::Counter::Candidates, count);
        }
    }

    fn for_each_class_candidate(&self, classes: &[Arc<str>], mut emit: impl FnMut(&[BucketEntry])) {
        if classes.len() == 1 {
            if let Some(list) = self.buckets.classes.get(classes[0].as_ref()) {
                emit(list);
            }
            return;
        }
        if classes.len() <= 8 {
            for (i, class) in classes.iter().enumerate() {
                if let Some(list) = self.buckets.classes.get(class.as_ref())
                    && !classes[..i].iter().any(|prev| prev == class)
                {
                    emit(list);
                }
            }
            return;
        }
        let mut seen_ptrs = [0usize; 16];
        let mut seen_len = 0usize;
        let mut overflow: Option<FxHashSet<usize>> = None;
        for class in classes {
            let Some(list) = self.buckets.classes.get(class.as_ref()) else {
                continue;
            };
            if list.is_empty() {
                continue;
            }
            let ptr = list.as_ptr() as usize;
            if let Some(set) = &mut overflow {
                if !set.insert(ptr) {
                    continue;
                }
            } else if seen_ptrs[..seen_len].contains(&ptr) {
                continue;
            } else if seen_len < seen_ptrs.len() {
                seen_ptrs[seen_len] = ptr;
                seen_len += 1;
            } else {
                let mut set: FxHashSet<usize> = seen_ptrs.into_iter().collect();
                if !set.insert(ptr) {
                    continue;
                }
                overflow = Some(set);
            }
            emit(list);
        }
    }
}

fn is_document_root(dom: &Dom, node: &Node) -> bool {
    node.parent()
        .is_some_and(|p| matches!(dom.get(p).map(|n| &n.kind), Some(NodeKind::Document)))
}
