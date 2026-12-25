//! One pass of the cascade over a tree: the rules that match each element, ranked and applied
//! over what it inherits, and the caches that let elements that come out the same share a style.

use std::sync::Arc;

use super::{Rank, Style};
use crate::css::ROOT_FONT_SIZE;
use crate::css::apply::{apply, resolve_variables, says_revert};
use crate::css::calc::Metrics;
use crate::css::hints;
use crate::css::media::Environment;
use crate::css::post::{
    Memo, compute_font_size, compute_line_height, compute_math, normalize_colors,
};
use crate::css::profile::{self, Phase};
use crate::css::pseudo::PseudoElement;
use crate::css::scope::{
    ContainerBox, Matched, matched_rules_into, query_container_sizes, record_container_box,
};
use crate::css::selector::MatchCache;
use crate::css::sharing::{SharedSibling, SiblingCache, SiblingProbe};
use crate::css::sheet::Declaration;
use crate::css::style_table::StyleTable;
use crate::css::styler::Styler;
use crate::css::values::absolutize_inherited_lengths;
use crate::dom::{Dom, Namespace, Node, NodeId};
use crate::fxhash::FxHashMap;

/// One pass of the cascade over a tree: what it reads, and what it keeps from one node to the
/// next.
pub(super) struct Walk<'a> {
    dom: &'a Dom,
    styler: &'a Styler,
    cache: MatchCache,
    /// The root element's font size, which `rem` is measured against; sixteen until the root
    /// is styled.
    root_font_size: f32,
    /// The root element's line height, which `rlh` is measured against.
    root_line_height: f32,
    /// What values came to, kept for the pass: a page says the same few hundred values over and
    /// over, and working one out is a parse.
    pub(super) memo: Memo,
    /// The styles of this pass, by what is in them: elements that come out the same (the rows of
    /// a list) share one map. Nothing changes a map once it is shared.
    pool: FxHashMap<u64, Vec<Arc<Style>>>,
    /// What elements with the same parent style, the same declarations and nothing of their own
    /// (no inline style) came to: they are the same style, worked out once. The parent's style is
    /// held with it, so that its address stays its own.
    shared: FxHashMap<Shared, (Arc<Style>, Arc<Style>, f32, f32)>,
    /// What pseudo-element parts with the same host element style and declarations came to
    /// (for instance a universal `::selection` rule matched on every element).
    part_shared: FxHashMap<PartShared, (Arc<Style>, Arc<Style>)>,
    /// Whether any `font-size` or math function in this pass read viewport units.
    pub(super) used_viewport: bool,
    /// Whether any color in this pass read `light-dark()`.
    pub(super) used_color_scheme: bool,
    /// Resolved size containers computed so far during this top-down walk (`@container` & `cq*`).
    pub(super) containers: FxHashMap<NodeId, ContainerBox>,
    /// Post-layout content-box sizes `[w, h]` measured for size containers in an earlier pass.
    pub(super) measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    /// Whether any element walked in this pass established a size container.
    pub(super) saw_container: bool,
    /// Reusable selector-matching buffer across elements.
    matched: Matched<'a>,
    part_pool: Vec<Vec<(Rank, &'a Declaration)>>,
    shared_scratch: Shared,
    part_shared_scratch: PartShared,
    siblings: SiblingCache,
}

/// Zero-allocation ASCII case-insensitive check for `attr(` inside a CSS declaration value.
#[inline]
fn has_attr_call(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 5
        && bytes.contains(&b'(')
        && bytes.windows(5).any(|w| w.eq_ignore_ascii_case(b"attr("))
}

/// Maximum inline declarations on an element that still participate in [`Walk::shared`].
const MAX_SHARED_INLINE: usize = 4;

/// What a style made by [`Walk::compute`] depends on, for elements with no or few inline styles.
#[derive(Default, PartialEq, Eq, Hash)]
struct Shared {
    /// The address of the style they inherit.
    parent: usize,
    /// The stylesheet declarations that apply (never local inline pointers), by rank and address.
    rules: Vec<(Rank, usize)>,
    /// Short inline declarations, by value.
    inline: Vec<(String, String, bool)>,
    /// HTML presentational hint declarations, by value.
    hints: Vec<(String, String)>,
    root: bool,
    hidden: bool,
    revert: bool,
    /// The root font size's bits.
    root_font_size: u32,
    /// The root line height's bits.
    root_line_height: u32,
    /// Nearest query-container `(width, height)` bits (`u32::MAX` when absent).
    container_size: (u32, u32),
}

/// What a pseudo-element style made by [`Walk::part_style_shared`] depends on.
#[derive(Default, PartialEq, Eq, Hash)]
struct PartShared {
    element: usize,
    rules: Vec<(Rank, usize)>,
    revert: bool,
    root_font_size: u32,
    root_line_height: u32,
    container_size: (u32, u32),
}

/// What the cascade makes of a node: its style, whether the pointer being on it would make
/// another rule apply, and the styles of those of its parts that are pseudo-elements.
pub(super) struct Styled {
    pub(super) style: Arc<Style>,
    pub(super) pointer: bool,
    pub(super) parts: Vec<(PseudoElement, Arc<Style>)>,
}

/// Which parts of an element are worked out beside it.
#[derive(Clone, Copy)]
pub(super) enum Parts {
    /// None: the style of an ancestor, or of a text node.
    No,
    /// Those that rules are written for and the element can have: what a drawer is given.
    Matching,
    /// This one, whatever the rules say: what `getComputedStyle(element, '::before')` answers.
    Only(PseudoElement),
}

/// What differs between the styles of the things a walk works out.
#[derive(Clone, Copy, Default)]
struct Cascading {
    /// It is the root element, whose `rem` is the initial font size.
    root: bool,
    /// It has the `hidden` attribute, which is the user agent's `display: none`.
    hidden: bool,
    /// Some declaration of it says `revert-layer`.
    revert: bool,
}

impl<'a> Walk<'a> {
    pub(super) fn new(dom: &'a Dom, styler: &'a Styler, root_metrics: (f32, f32)) -> Self {
        Self::new_with_memo(dom, styler, root_metrics, Memo::default(), Arc::default())
    }

    pub(super) fn new_with_memo(
        dom: &'a Dom,
        styler: &'a Styler,
        (root_font_size, root_line_height): (f32, f32),
        memo: Memo,
        measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    ) -> Self {
        Self {
            dom,
            styler,
            cache: MatchCache::default(),
            root_font_size,
            root_line_height,
            memo,
            pool: FxHashMap::default(),
            shared: FxHashMap::default(),
            part_shared: FxHashMap::default(),
            used_viewport: false,
            used_color_scheme: false,
            containers: FxHashMap::default(),
            measured_containers,
            saw_container: false,
            matched: Matched::default(),
            part_pool: Vec::new(),
            shared_scratch: Shared::default(),
            part_shared_scratch: PartShared::default(),
            siblings: SiblingCache::default(),
        }
    }

    fn fill_shared_key(
        &self,
        key: &mut Shared,
        inherited: &Arc<Style>,
        rules: &[(Rank, &Declaration)],
        extra: (&[Declaration], &[Declaration]),
        cascading: Cascading,
        container: (Option<f32>, Option<f32>),
    ) -> bool {
        let (inline, hints) = extra;
        if inline.len() + hints.len() > MAX_SHARED_INLINE
            || rules.iter().any(|(_, d)| has_attr_call(&d.value))
            || inline.iter().any(|d| has_attr_call(&d.value))
        {
            return false;
        }
        key.parent = Arc::as_ptr(inherited) as usize;
        key.rules.clear();
        key.rules.extend(
            rules
                .iter()
                .map(|(rank, declaration)| (*rank, std::ptr::from_ref(*declaration) as usize)),
        );
        key.inline.clear();
        key.inline.extend(
            inline
                .iter()
                .map(|d| (d.name.clone(), d.value.clone(), d.important)),
        );
        key.hints.clear();
        key.hints
            .extend(hints.iter().map(|d| (d.name.clone(), d.value.clone())));
        key.root = cascading.root;
        key.hidden = cascading.hidden;
        key.revert = cascading.revert;
        key.root_font_size = self.root_font_size.to_bits();
        key.root_line_height = self.root_line_height.to_bits();
        key.container_size = (
            container.0.map_or(u32::MAX, f32::to_bits),
            container.1.map_or(u32::MAX, f32::to_bits),
        );
        true
    }

    /// The style of one node from what it `inherited`, with those of its `wanted` parts.
    pub(super) fn styled(&mut self, id: NodeId, inherited: &Arc<Style>, wanted: Parts) -> Styled {
        self.styled_with(id, inherited, wanted, false)
    }

    fn probe_sibling(
        &mut self,
        id: NodeId,
        node: &crate::dom::Node,
        inherited: &Arc<Style>,
        root: bool,
    ) -> SiblingProbe {
        self.siblings.probe(
            self.dom,
            self.styler,
            &mut self.cache,
            id,
            node,
            inherited,
            root,
            (
                self.root_font_size.to_bits(),
                self.root_line_height.to_bits(),
            ),
        )
    }

    fn match_element_rules(
        &mut self,
        id: NodeId,
        want_parts: bool,
        include_starting: bool,
        parent_style: Option<&Style>,
    ) -> (Matched<'a>, Vec<Vec<(Rank, &'a Declaration)>>) {
        let mut matched = std::mem::take(&mut self.matched);
        let mut part_pool = std::mem::take(&mut self.part_pool);
        {
            let _time = profile::time(Phase::Matching);
            matched_rules_into(
                self.dom,
                self.styler,
                id,
                want_parts,
                include_starting,
                &mut self.cache,
                &self.containers,
                parent_style,
                &mut matched,
                &mut part_pool,
            );
        }
        matched.element.sort_by_key(|a| a.0);
        (matched, part_pool)
    }

    fn record_container_state(&mut self, id: NodeId, style: &Arc<Style>) -> bool {
        let size_container = is_size_container(style);
        let named_container = style
            .get("container-name")
            .is_some_and(|n| !n.trim().is_empty() && !n.trim().eq_ignore_ascii_case("none"));
        if self.styler.has_container_queries || size_container || named_container {
            if size_container {
                self.saw_container = true;
            }
            record_container_box(
                self.dom,
                id,
                style,
                self.styler.environment(),
                &self.measured_containers,
                &mut self.containers,
            );
        }
        size_container || named_container
    }

    pub(super) fn styled_with(
        &mut self,
        id: NodeId,
        inherited: &Arc<Style>,
        wanted: Parts,
        include_starting: bool,
    ) -> Styled {
        let Some(node) = self.dom.get(id).filter(|node| node.is_element()) else {
            return Styled {
                style: Arc::new(inheritable(inherited)),
                pointer: false,
                parts: Vec::new(),
            };
        };
        profile::element();
        let root = id == self.dom.html || self.dom.is_iframe_document_root(id);
        let pending_sibling = if matches!(wanted, Parts::Matching) && !include_starting {
            match self.probe_sibling(id, node, inherited, root) {
                SiblingProbe::Hit(hit) => {
                    return Styled {
                        style: hit.style,
                        pointer: hit.pointer,
                        parts: hit.parts,
                    };
                }
                SiblingProbe::Miss(pending) => Some(pending),
                SiblingProbe::Ineligible => None,
            }
        } else {
            None
        };
        let inline = inline_declarations(node);
        let hints = hints::presentational(self.dom, id, node);
        let (mut matched, part_pool) = self.match_element_rules(
            id,
            !matches!(wanted, Parts::No),
            include_starting,
            Some(inherited.as_ref()),
        );
        let has_revert = (self.styler.revert
            && matched.element.iter().any(|(_, d)| says_revert(d)))
            || inline.iter().any(says_revert);
        let cascading = Cascading {
            root,
            hidden: node.attr("hidden").is_some() && node.namespace == Namespace::Html,
            revert: has_revert,
        };
        let container = query_container_sizes(self.dom, id, &self.containers);
        let has_attr = matched.element.iter().any(|(_, d)| has_attr_call(&d.value))
            || inline.iter().any(|d| has_attr_call(&d.value));
        let style = self.resolve_element_style(
            Some(node),
            inherited,
            &matched.element,
            &inline,
            &hints,
            cascading,
            root,
            container,
        );
        let size_container = self.record_container_state(id, &style);
        let in_top_layer = self.dom.is_in_top_layer(id);
        self.part_pool = part_pool;
        let parts = {
            let _time = profile::time(Phase::Parts);
            self.wanted_parts(
                node,
                in_top_layer,
                &mut matched.parts,
                wanted,
                &style,
                container,
            )
        };
        let pointer = matched.pointer;
        self.matched = matched;
        if let Some(pending) = pending_sibling
            && !size_container
            && !has_attr
        {
            self.siblings.insert(
                pending,
                SharedSibling {
                    style: Arc::clone(&style),
                    pointer,
                    parts: parts.clone(),
                },
            );
        }
        Styled {
            style,
            pointer,
            parts,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_element_style<'b>(
        &mut self,
        node: Option<&Node>,
        inherited: &Arc<Style>,
        matched: &[(Rank, &'b Declaration)],
        inline: &'b [Declaration],
        hints: &'b [Declaration],
        cascading: Cascading,
        root: bool,
        container: (Option<f32>, Option<f32>),
    ) -> Arc<Style> {
        let lookup = profile::time(Phase::SharedLookup);
        let mut key = std::mem::take(&mut self.shared_scratch);
        let shareable = self.fill_shared_key(
            &mut key,
            inherited,
            matched,
            (inline, hints),
            cascading,
            container,
        );
        let found = shareable.then(|| self.shared.get(&key)).flatten();
        drop(lookup);
        if let Some((_, style, font_size, line_height)) = found {
            let style = Arc::clone(style);
            if root {
                self.root_font_size = *font_size;
                self.root_line_height = *line_height;
            }
            self.shared_scratch = key;
            return style;
        }
        let (style, font_size, line_height) = if !hints.is_empty() || !inline.is_empty() {
            let mut combined = Vec::with_capacity(matched.len() + hints.len() + inline.len());
            combined.extend_from_slice(matched);
            combined.extend(
                hints
                    .iter()
                    .enumerate()
                    .map(|(i, declaration)| (Rank::presentational(i), declaration)),
            );
            combined.extend(
                inline
                    .iter()
                    .map(|declaration| (Rank::inline(declaration.important), declaration)),
            );
            combined.sort_by_key(|a| a.0);
            self.compute(node, &combined, inherited, cascading, container)
        } else {
            self.compute(node, matched, inherited, cascading, container)
        };
        if root {
            self.root_font_size = font_size;
            self.root_line_height = line_height;
        }
        let style = {
            let _time = profile::time(Phase::Interning);
            intern(&mut self.pool, style)
        };
        if shareable {
            self.shared.insert(
                key,
                (
                    Arc::clone(inherited),
                    Arc::clone(&style),
                    font_size,
                    line_height,
                ),
            );
        } else {
            self.shared_scratch = key;
        }
        style
    }

    /// The styles of the parts of `node` (as `wanted` says) that `matched` has rules for, with
    /// `style` the node's own.
    fn wanted_parts(
        &mut self,
        node: &Node,
        in_top_layer: bool,
        matched: &mut Vec<(PseudoElement, Vec<(Rank, &'a Declaration)>)>,
        wanted: Parts,
        style: &Arc<Style>,
        container: (Option<f32>, Option<f32>),
    ) -> Vec<(PseudoElement, Arc<Style>)> {
        let mut parts = Vec::new();
        for (part, mut declarations) in matched.drain(..) {
            let is_wanted = match wanted {
                Parts::No => false,
                // A reset like `*, ::before, ::after { box-sizing: border-box }` is about every
                // element, but a generated box with no `content` is no box.
                Parts::Matching => {
                    let generated = matches!(part, PseudoElement::Before | PseudoElement::After);
                    part.is_part_of(node, style, in_top_layer)
                        && (!generated || declarations.iter().any(|(_, d)| d.name == "content"))
                }
                Parts::Only(only) => part == only,
            };
            if is_wanted {
                declarations.sort_by_key(|a| a.0);
                parts.push((
                    part,
                    self.part_style_shared(Some(node), &declarations, style, container),
                ));
            }
            declarations.clear();
            self.part_pool.push(declarations);
        }
        if let Parts::Only(only) = wanted
            && parts.is_empty()
        {
            parts.push((
                only,
                self.part_style_shared(Some(node), &[], style, container),
            ));
        }
        parts
    }

    /// The style of a part of an element, which inherits from the element and is set by the
    /// rules written for the part, shared across elements with the same host style and rules.
    pub(super) fn part_style_shared(
        &mut self,
        node: Option<&Node>,
        declarations: &[(Rank, &Declaration)],
        element: &Arc<Style>,
        container: (Option<f32>, Option<f32>),
    ) -> Arc<Style> {
        let has_attr = declarations.iter().any(|(_, d)| has_attr_call(&d.value));
        let has_revert = self.styler.revert && declarations.iter().any(|(_, d)| says_revert(d));
        let mut key = std::mem::take(&mut self.part_shared_scratch);
        key.element = Arc::as_ptr(element) as usize;
        key.rules.clear();
        key.rules.extend(
            declarations
                .iter()
                .map(|(rank, declaration)| (*rank, std::ptr::from_ref(*declaration) as usize)),
        );
        key.revert = has_revert;
        key.root_font_size = self.root_font_size.to_bits();
        key.root_line_height = self.root_line_height.to_bits();
        key.container_size = (
            container.0.map_or(u32::MAX, f32::to_bits),
            container.1.map_or(u32::MAX, f32::to_bits),
        );
        if !has_attr && let Some((_, style)) = self.part_shared.get(&key) {
            let style = Arc::clone(style);
            self.part_shared_scratch = key;
            return style;
        }
        let cascading = Cascading {
            revert: has_revert,
            ..Cascading::default()
        };
        let made = self
            .compute(node, declarations, element, cascading, container)
            .0;
        let style = intern(&mut self.pool, made);
        if !has_attr {
            self.part_shared
                .insert(key, (Arc::clone(element), Arc::clone(&style)));
        } else {
            self.part_shared_scratch = key;
        }
        style
    }

    /// The style `matched`, lowest rank first, makes over what is `inherited`, with the size of
    /// its font and line height in pixels.
    fn compute(
        &mut self,
        node: Option<&Node>,
        matched: &[(Rank, &Declaration)],
        inherited: &Style,
        cascading: Cascading,
        container: (Option<f32>, Option<f32>),
    ) -> (Style, f32, f32) {
        let mut style = {
            let _time = profile::time(Phase::Inheritance);
            inheritable(inherited)
        };
        self.seed_registered_properties(&mut style);
        // `hidden` is the user agent's `display: none`, under any author rule.
        if cascading.hidden {
            style.insert("display".into(), "none".into());
        }
        // What a node inherits is resolved already, so only a node that declares a custom
        // property or a `var()` has anything to work out; the rest would copy every inherited
        // custom property (a theme has hundreds) to find them unchanged.
        let varied = matched.iter().any(|(_, d)| {
            d.name.starts_with("--") || d.value.contains("var(") || d.value.contains("if(")
        });
        let has_attr = node.is_some() && matched.iter().any(|(_, d)| has_attr_call(&d.value));
        let font = {
            let _time = profile::time(Phase::Declarations);
            apply(
                &mut style,
                matched,
                inherited,
                cascading.revert,
                cascading.hidden,
            )
        };
        let attr_taint = if has_attr && let Some(el) = node {
            crate::css::attr_fn::resolve_attrs(&mut style, inherited, el)
        } else {
            None
        };
        {
            let _time = profile::time(Phase::Variables);
            if varied
                || has_attr
                || !self.styler.properties.is_empty()
                || style.own().keys().any(|key| key.starts_with('\u{0}'))
            {
                let env = self.styler.environment().clone();
                resolve_variables(&mut style, inherited, &env);
            }
        }
        if let Some(taint) = attr_taint {
            crate::css::attr_fn::enforce_attr_security(
                &mut style,
                inherited,
                &self.styler.properties,
                &taint,
            );
        }
        self.validate_registered_properties(&mut style, inherited);
        let env = self.styler.environment();
        {
            let _time = profile::time(Phase::Colors);
            normalize_colors(
                &mut style,
                inherited,
                env.dark,
                &mut self.memo,
                &mut self.used_color_scheme,
            );
        }
        font.open(&mut style);
        let (root_font, root_lh) = if cascading.root {
            (ROOT_FONT_SIZE, ROOT_FONT_SIZE * 1.2)
        } else {
            (self.root_font_size, self.root_line_height)
        };
        let (font_size, line_height) = self.resolve_font_and_math(
            &mut style,
            inherited,
            cascading.root,
            (root_font, root_lh),
            container,
        );
        {
            let _time = profile::time(Phase::Absolutize);
            absolutize_inherited_lengths(&mut style, inherited, font_size, root_font);
        }
        style.clear_touched();
        style.intern_customs(&mut self.memo.customs);
        (style, font_size, line_height)
    }

    fn seed_registered_properties(&self, style: &mut Style) {
        for reg in self.styler.properties.values() {
            if !reg.inherits {
                style.remove(&reg.name);
            }
            if style.get(&reg.name).is_none()
                && let Some(init) = &reg.initial_value
            {
                style.insert(reg.name.clone(), init.clone());
            }
        }
    }

    fn validate_registered_properties(&self, style: &mut Style, inherited: &Style) {
        for reg in self.styler.properties.values() {
            if let Some(val) = style.get(&reg.name)
                && !crate::css::sheet::matches_property_syntax(&reg.syntax, val)
            {
                let fallback = if reg.inherits {
                    inherited
                        .get(&reg.name)
                        .cloned()
                        .or_else(|| reg.initial_value.clone())
                } else {
                    reg.initial_value.clone()
                };
                match fallback {
                    Some(fb) => {
                        style.insert(reg.name.clone(), fb);
                    }
                    None => {
                        style.remove(&reg.name);
                    }
                }
            }
        }
    }

    fn resolve_font_and_math(
        &mut self,
        style: &mut Style,
        inherited: &Style,
        is_root: bool,
        (root_font, root_lh): (f32, f32),
        container: (Option<f32>, Option<f32>),
    ) -> (f32, f32) {
        let _time = profile::time(Phase::FontAndMath);
        let env = self.styler.environment();
        let font_size = compute_font_size(
            style,
            inherited,
            (root_font, root_lh),
            container,
            env,
            &mut self.used_viewport,
        );
        let line_height = compute_line_height(
            style,
            inherited,
            font_size,
            (root_font, root_lh),
            container,
            env,
            &mut self.used_viewport,
        );
        let metrics = Metrics {
            font_size,
            root_font_size: if is_root { font_size } else { root_font },
            line_height,
            root_line_height: if is_root { line_height } else { root_lh },
            container_width: container.0,
            container_height: container.1,
        };
        compute_math(
            style,
            inherited,
            metrics,
            env,
            &mut self.memo,
            &mut self.used_viewport,
        );
        (font_size, line_height)
    }
}

/// The map in `pool` equal to `style`, or `style` made shared and added to it.
fn intern(pool: &mut FxHashMap<u64, Vec<Arc<Style>>>, style: Style) -> Arc<Style> {
    let same = pool.entry(style.content_hash()).or_default();
    if let Some(found) = same.iter().find(|found| ***found == style) {
        return Arc::clone(found);
    }
    let made = Arc::new(style);
    same.push(Arc::clone(&made));
    made
}

/// The properties of a parent a child takes unless something says otherwise.
pub(super) fn inheritable(parent: &Style) -> Style {
    parent.inherit_from()
}

/// The declarations of an element's `style` attribute.
fn inline_declarations(node: &Node) -> Vec<Declaration> {
    node.style()
        .iter()
        .map(|(name, value)| Declaration {
            name: name.to_string(),
            value: value.to_string(),
            important: node.has_important(name),
        })
        .collect()
}

pub(super) fn is_size_container(style: &Style) -> bool {
    style.get("container-type").is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "inline-size" | "size"
        )
    })
}

pub(super) fn seed_ancestor_containers(
    dom: &Dom,
    root: NodeId,
    styles: &StyleTable,
    env: &Environment,
    measured: &FxHashMap<NodeId, [f32; 2]>,
    containers: &mut FxHashMap<NodeId, ContainerBox>,
) {
    let mut chain = Vec::new();
    let mut anc = dom.flat_parent(root);
    while let Some(id) = anc {
        chain.push(id);
        anc = dom.flat_parent(id);
    }
    for id in chain.into_iter().rev() {
        if let Some(style) = styles.get(id) {
            record_container_box(dom, id, style, env, measured, containers);
        }
    }
}
