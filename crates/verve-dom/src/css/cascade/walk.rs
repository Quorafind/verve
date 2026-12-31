//! One pass of the cascade over a tree: the rules that match each element, ranked and applied
//! over what it inherits, and the caches that let elements that come out the same share a style.

use std::sync::Arc;

mod inputs;
mod theme;

pub(in crate::css) use inputs::Inputs;

use super::{Axes, Rank, Style};
use crate::css::ROOT_FONT_SIZE;
use crate::css::apply::{apply, computed_axes, resolve_variables, says_revert, with_keywords};
use crate::css::attr_fn::has_attr_call;
use crate::css::calc::has_sibling_fn;
use crate::css::hints;
use crate::css::logical::WritingMode;
use crate::css::media::Environment;
use crate::css::post::{
    Memo, Setting, compute_font_size, compute_font_weight, compute_line_height, compute_math,
    compute_text_align, font_size_of, is_dark_scheme, normalize_colors, resolved_line_height,
    root_viewport_state,
};
use crate::css::profile::{self, Phase};
use crate::css::pseudo::PseudoElement;
use crate::css::scope::{
    ContainerBox, Matched, frame_viewport, matched_rules_into, query_container_sizes,
    record_container_box,
};
use crate::css::selector::MatchCache;
use crate::css::sharing::{SharedSibling, SiblingCache, SiblingProbe};
use crate::css::sheet::Declaration;
use crate::css::style_table::StyleTable;
use crate::css::styler::Styler;
use crate::css::values::{CssKeyword, absolutize_inherited_lengths, css_keyword};
use crate::dom::{Dom, Node, NodeId};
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
    /// Whether the root element has a vertical writing mode (`vi`/`vb`).
    root_vertical: bool,
    /// Reserved root scrollbar gutter `[width, height]` subtracted from viewport units.
    viewport_gutter: [f32; 2],
    /// What values came to, kept for the pass: a page says the same few hundred values over and
    /// over, and working one out is a parse.
    pub(super) memo: Memo,
    /// The styles of this pass, by what is in them: elements that come out the same (the rows of
    /// a list) share one map. Nothing changes a map once it is shared.
    pool: FxHashMap<u64, Vec<Arc<Style>>>,
    /// What elements with the same parent style, the same declarations and nothing of their own
    /// (no inline style) came to: they are the same style, worked out once. The parent's style is
    /// held with it, so that its address stays its own.
    shared: FxHashMap<Shared, (CachedStyle, f32, f32)>,
    /// What pseudo-element parts with the same host element style and declarations came to
    /// (for instance a universal `::selection` rule matched on every element).
    part_shared: FxHashMap<PartShared, CachedStyle>,
    /// 仅保留本轮已验证的自定义属性层，不持有父节点的普通样式。
    defaults: Option<FxHashMap<usize, Style>>,
    /// Whether any `font-size` or math function in this pass read viewport units.
    pub(super) used_viewport: Axes,
    /// Whether any color in this pass read `light-dark()`.
    pub(super) used_color_scheme: bool,
    /// Whether any declaration in this pass read `sibling-index()` or `sibling-count()`.
    pub(super) used_sibling_fn: bool,
    /// Resolved size containers computed so far during this top-down walk (`@container` & `cq*`).
    pub(super) containers: FxHashMap<NodeId, ContainerBox>,
    /// Post-layout content-box sizes `[w, h]` measured for size containers in an earlier pass.
    pub(super) measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    /// The style of the root element, whose font `rex`, `rch`, `rcap` and `ric` are measures of.
    pub(super) root_style: Option<Arc<Style>>,
    /// The viewports of the documents in iframes, by the iframe.
    pub(super) frames: FxHashMap<NodeId, [f32; 2]>,
    active_frame: Option<NodeId>,
    document_roots: FxHashMap<Option<NodeId>, Arc<Style>>,
    /// What the element being worked out is styled in: the window's environment, with the
    /// viewport of the document the element is in.
    env: Environment,
    /// Reusable selector-matching buffer across elements.
    matched: Matched<'a>,
    part_pool: Vec<Vec<(Rank, &'a Declaration)>>,
    shared_scratch: Shared,
    part_shared_scratch: PartShared,
    siblings: SiblingCache,
}

// 不同声明可能得到同一个 intern 后的 Style，视口依赖只属于本次计算的缓存项。
struct CachedStyle {
    _parent: Arc<Style>,
    style: Arc<Style>,
    used_viewport: Axes,
}

impl CachedStyle {
    fn new(parent: &Arc<Style>, style: &Arc<Style>, used_viewport: Axes) -> Self {
        Self {
            _parent: Arc::clone(parent),
            style: Arc::clone(style),
            used_viewport,
        }
    }

    fn reuse(&self, used_viewport: &mut Axes) -> Arc<Style> {
        *used_viewport |= self.used_viewport;
        Arc::clone(&self.style)
    }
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
    revert: bool,
    /// The root font size's bits.
    root_font_size: u32,
    /// The root line height's bits.
    root_line_height: u32,
    /// The bits of what [`Walk::sizes`] says.
    sizes: [u32; 7],
}

/// What a pseudo-element style made by [`Walk::part_style_shared`] depends on.
#[derive(Default, PartialEq, Eq, Hash)]
struct PartShared {
    element: usize,
    rules: Vec<(Rank, usize)>,
    revert: bool,
    root_font_size: u32,
    root_line_height: u32,
    sizes: [u32; 7],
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

#[derive(Clone, Copy)]
struct LengthPlan {
    root: bool,
    scan_own_math: bool,
}

/// What differs between the styles of the things a walk works out.
#[derive(Clone, Copy, Default)]
struct Cascading {
    /// It is the root element, whose `rem` is the initial font size.
    root: bool,
    /// Some declaration of it says `revert-layer`.
    revert: bool,
    /// 只对本轮声明有效，变量替换生成新的声明列表后需要重新检查。
    reads_attributes: bool,
    template: bool,
    resolved_axes: Option<(bool, WritingMode)>,
}

struct AppliedDeclarations<'a> {
    style: Style,
    plan: Option<theme::Plan<'a>>,
    mapped_axes: Option<(bool, WritingMode)>,
    attr_taint: Option<crate::css::attr_fn::AttrTaint>,
    said: Option<Vec<(Rank, Declaration)>>,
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
            root_vertical: false,
            viewport_gutter: [0., 0.],
            memo,
            pool: FxHashMap::default(),
            shared: FxHashMap::default(),
            part_shared: FxHashMap::default(),
            defaults: constant_registrations(styler).then(FxHashMap::default),
            used_viewport: Axes::default(),
            used_color_scheme: false,
            used_sibling_fn: false,
            containers: FxHashMap::default(),
            measured_containers,
            root_style: None,
            frames: FxHashMap::default(),
            active_frame: None,
            document_roots: FxHashMap::default(),
            env: styler.environment().clone(),
            matched: Matched::default(),
            part_pool: Vec::new(),
            shared_scratch: Shared::default(),
            part_shared_scratch: PartShared::default(),
            siblings: SiblingCache::default(),
        }
    }

    /// Seeds root viewport orientation and scrollbar-gutter from an already-cascaded root style.
    pub(super) fn sync_root_viewport(&mut self) {
        let root = self.root_style.as_deref();
        self.root_font_size = font_size_of(root);
        self.root_line_height = root.map_or(ROOT_FONT_SIZE * 1.2, |style| {
            resolved_line_height(style, self.root_font_size)
        });
        (self.root_vertical, self.viewport_gutter) =
            root.map(root_viewport_state).unwrap_or_default();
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
        if inline.len() + hints.len() > MAX_SHARED_INLINE {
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
        key.revert = cascading.revert;
        key.root_font_size = self.root_font_size.to_bits();
        key.root_line_height = self.root_line_height.to_bits();
        key.sizes = self.sizes(container);
        true
    }

    /// The bits of the sizes the units of an element's lengths depend on: its query containers'
    /// width and height (`u32::MAX` when absent), its viewport's, root scrollbar gutter, and root
    /// writing-mode orientation.
    fn sizes(&self, container: (Option<f32>, Option<f32>)) -> [u32; 7] {
        [
            container.0.map_or(u32::MAX, f32::to_bits),
            container.1.map_or(u32::MAX, f32::to_bits),
            self.env.width.to_bits(),
            self.env.height.to_bits(),
            self.viewport_gutter[0].to_bits(),
            self.viewport_gutter[1].to_bits(),
            u32::from(self.root_vertical),
        ]
    }

    /// Makes `env` that of the document `id` is in.
    pub(super) fn enter_document_of(&mut self, id: NodeId) {
        if self.frames.is_empty() {
            return;
        }
        let frame = self.dom.iframe_host(self.dom.node_document(id));
        if self.active_frame == frame {
            return;
        }
        // 跨文档遍历时同步切换根字体、书写方向和滚动条占位。
        if let Some(root) = self.root_style.take() {
            self.document_roots.insert(self.active_frame, root);
        }
        self.active_frame = frame;
        self.root_style = self.document_roots.remove(&frame);
        self.sync_root_viewport();
        let window = self.styler.environment();
        [self.env.width, self.env.height] = frame
            .and_then(|host| self.frames.get(&host).copied())
            .unwrap_or([window.width, window.height]);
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

    pub(super) fn record_container_state(
        &mut self,
        id: NodeId,
        style: &Arc<Style>,
        parent_style: Option<&Arc<Style>>,
    ) -> bool {
        if self.dom.iframe_document(id).is_some() {
            let viewport = frame_viewport(
                self.dom,
                id,
                style,
                &self.env,
                &self.measured_containers,
                &self.containers,
            );
            self.frames.insert(id, viewport);
        }
        let size_container = is_size_container(style);
        let named_container = is_named_container(style);
        if self.styler.has_container_queries || size_container || named_container {
            record_container_box(
                self.dom,
                id,
                style,
                parent_style,
                &self.env,
                &self.measured_containers,
                &mut self.containers,
            );
        }
        size_container || named_container
    }

    /// 具名容器可越过遮蔽变量的中间层。style(--x: inherit) 还会比较
    /// 容器和其父元素，因此不能仅凭容器自身的样式相等就停止遍历。
    pub(super) fn query_changed(
        &self,
        id: NodeId,
        old: Option<&Style>,
        style: &Style,
        inherited: &Style,
        before: Option<&super::PreviousStyles>,
        container: bool,
    ) -> bool {
        if !self.styler.has_container_queries {
            return false;
        }
        if old.is_some_and(|s| s.get("container-name") != style.get("container-name")) {
            return true;
        }
        self.styler.has_style_queries
            && (container || is_named_container(style))
            && (old.is_some_and(|s| !s.same_customs(style))
                || self
                    .dom
                    .flat_parent(id)
                    .and_then(|p| before?.get(&p)?.as_ref())
                    .is_some_and(|s| !s.same_customs(inherited)))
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
        self.enter_document_of(id);
        let root = self.dom.is_window_document_root(id);
        let pending_sibling = if matches!(wanted, Parts::Matching) && !include_starting {
            match self.probe_sibling(id, node, inherited, root) {
                SiblingProbe::Hit(hit) => {
                    self.used_viewport |= hit.used_viewport;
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
        let previous = std::mem::take(&mut self.used_viewport);
        let (styled, reusable) =
            self.style_element(id, node, inherited, wanted, include_starting, root);
        if let Some(pending) = pending_sibling
            && reusable
        {
            self.siblings.insert(
                pending,
                SharedSibling {
                    style: Arc::clone(&styled.style),
                    pointer: styled.pointer,
                    parts: styled.parts.clone(),
                    used_viewport: self.used_viewport,
                },
            );
        }
        self.used_viewport |= previous;
        styled
    }

    fn sibling_position(&mut self, id: Option<NodeId>, has_sib: bool) -> (u32, u32) {
        if !has_sib {
            return (1, 1);
        }
        self.used_sibling_fn = true;
        id.map_or((1, 1), |id| self.dom.sibling_position(id))
    }

    fn style_element(
        &mut self,
        id: NodeId,
        node: &Node,
        inherited: &Arc<Style>,
        wanted: Parts,
        include_starting: bool,
        root: bool,
    ) -> (Styled, bool) {
        let inline = inline_declarations(node);
        let hints = hints::presentational(self.dom, &self.env, id, node);
        let (mut matched, part_pool) = self.match_element_rules(
            id,
            !matches!(wanted, Parts::No),
            include_starting,
            Some(inherited.as_ref()),
        );
        let flags = matched.element_features;
        let has_revert = flags.revert || inline.iter().chain(&hints).any(says_revert);
        let container = query_container_sizes(self.dom, id, &self.containers);
        let has_attr = flags.attr || inline.iter().chain(&hints).any(|d| has_attr_call(&d.value));
        let has_sib = flags.sibling
            || inline
                .iter()
                .chain(&hints)
                .any(|d| has_sibling_fn(&d.value));
        let sibling_pos = self.sibling_position(Some(id), has_sib);
        // 两级样式缓存共用同一判定，避免为命中的规则、内联样式和 HTML 提示重复扫描。
        let can_share = !has_attr && !has_sib;
        let cascading = Cascading {
            root,
            revert: has_revert,
            reads_attributes: has_attr,
            template: self.memo.inputs.enabled
                && can_share
                && !root
                && !include_starting
                && !has_revert
                && inline.is_empty()
                && hints.is_empty()
                && self.active_frame.is_none()
                && (3..=inputs::MAX_DECLARATIONS).contains(&matched.element.len()),
            ..Cascading::default()
        };
        let style = self.resolve_element_style(
            Some(node),
            inherited,
            &matched.element,
            &inline,
            &hints,
            cascading,
            can_share,
            container,
            sibling_pos,
        );
        let size_container = self.record_container_state(id, &style, Some(inherited));
        let in_top_layer = self.dom.is_in_top_layer(id);
        self.part_pool = part_pool;
        let parts = {
            let _time = profile::time(Phase::Parts);
            self.wanted_parts(
                id,
                node,
                in_top_layer,
                &mut matched.parts,
                wanted,
                &style,
                container,
            )
        };
        let pointer = matched.pointer;
        // 条件未命中也要记录在宿主和兄弟缓存上，不污染相同声明的共享样式。
        self.used_viewport |= matched.container_axes;
        self.matched = matched;
        (
            Styled {
                style,
                pointer,
                parts,
            },
            !size_container && can_share,
        )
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
        can_share: bool,
        container: (Option<f32>, Option<f32>),
        sibling_pos: (u32, u32),
    ) -> Arc<Style> {
        let lookup = profile::time(Phase::SharedLookup);
        let mut key = std::mem::take(&mut self.shared_scratch);
        let shareable = can_share
            && self.fill_shared_key(
                &mut key,
                inherited,
                matched,
                (inline, hints),
                cascading,
                container,
            );
        let found = shareable.then(|| self.shared.get(&key)).flatten();
        drop(lookup);
        if let Some((cached, font_size, line_height)) = found {
            let style = cached.reuse(&mut self.used_viewport);
            if cascading.root {
                self.root_font_size = *font_size;
                self.root_line_height = *line_height;
                let (vertical, gutter) = root_viewport_state(&style);
                self.root_vertical = vertical;
                self.viewport_gutter = gutter;
                self.root_style = Some(Arc::clone(&style));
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
            self.compute(
                node,
                &combined,
                inherited,
                cascading,
                container,
                sibling_pos,
            )
        } else {
            self.compute(node, matched, inherited, cascading, container, sibling_pos)
        };
        if cascading.root {
            self.root_font_size = font_size;
            self.root_line_height = line_height;
            let (vertical, gutter) = root_viewport_state(&style);
            self.root_vertical = vertical;
            self.viewport_gutter = gutter;
        }
        let style = {
            let _time = profile::time(Phase::Interning);
            intern(&mut self.pool, style)
        };
        if cascading.root {
            self.root_style = Some(Arc::clone(&style));
        }
        if shareable {
            self.shared.insert(
                key,
                (
                    CachedStyle::new(inherited, &style, self.used_viewport),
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
    #[allow(clippy::too_many_arguments)]
    fn wanted_parts(
        &mut self,
        id: NodeId,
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
                    self.part_style_shared(Some(id), Some(node), &declarations, style, container),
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
                self.part_style_shared(Some(id), Some(node), &[], style, container),
            ));
        }
        parts
    }

    /// The style of a part of an element, which inherits from the element and is set by the
    /// rules written for the part, shared across elements with the same host style and rules.
    pub(super) fn part_style_shared(
        &mut self,
        id: Option<NodeId>,
        node: Option<&Node>,
        declarations: &[(Rank, &Declaration)],
        element: &Arc<Style>,
        container: (Option<f32>, Option<f32>),
    ) -> Arc<Style> {
        let has_attr = declarations.iter().any(|(_, d)| has_attr_call(&d.value));
        let has_sib = declarations.iter().any(|(_, d)| has_sibling_fn(&d.value));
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
        key.sizes = self.sizes(container);
        if !has_attr
            && !has_sib
            && let Some(cached) = self.part_shared.get(&key)
        {
            let style = cached.reuse(&mut self.used_viewport);
            self.part_shared_scratch = key;
            return style;
        }
        let sibling_pos = self.sibling_position(id, has_sib);
        let cascading = Cascading {
            revert: has_revert,
            reads_attributes: has_attr,
            ..Cascading::default()
        };
        // 当前伪元素独立记账，不能把宿主或前一个伪元素的依赖写入它的缓存。
        let previous = std::mem::take(&mut self.used_viewport);
        let made = self
            .compute(
                node,
                declarations,
                element,
                cascading,
                container,
                sibling_pos,
            )
            .0;
        let style = intern(&mut self.pool, made);
        if !has_attr && !has_sib {
            self.part_shared
                .insert(key, CachedStyle::new(element, &style, self.used_viewport));
        } else {
            self.part_shared_scratch = key;
        }
        self.used_viewport |= previous;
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
        sibling_pos: (u32, u32),
    ) -> (Style, f32, f32) {
        let registered = !self.styler.properties.is_empty()
            && (cascading.root
                || cascading.revert
                || cascading.reads_attributes
                || !self.reuses_defaults(matched, inherited));
        let template = cascading.template && !registered;
        if template
            && let Some(replay) =
                self.memo
                    .inputs
                    .apply(&self.styler.rules, matched, inherited, self.env.dark)
        {
            self.used_color_scheme |= replay.uses_scheme;
            let plan = LengthPlan {
                root: false,
                scan_own_math: replay.scan_own_math,
            };
            return self.finish_values(replay.style, inherited, plan, container, sibling_pos);
        }
        let AppliedDeclarations {
            mut style,
            plan,
            mapped_axes,
            attr_taint,
            said,
        } = self.apply_declarations(node, matched, inherited, cascading, registered);
        if let Some(said) = said {
            // Each time round one declaration more has no substitution left in it.
            let said: Vec<_> = said.iter().map(|(rank, d)| (*rank, d)).collect();
            let revert = cascading.revert || said.iter().any(|(_, d)| says_revert(d));
            let cascading = Cascading {
                template: false,
                revert,
                reads_attributes: said.iter().any(|(_, d)| has_attr_call(&d.value)),
                resolved_axes: None,
                ..cascading
            };
            return self.compute(node, &said, inherited, cascading, container, sibling_pos);
        }
        if let Some(taint) = attr_taint {
            crate::css::attr_fn::enforce_attr_security(
                &mut style,
                inherited,
                &self.styler.properties,
                &taint,
            );
        }
        if let Some(mapped) = mapped_axes
            && cascading.resolved_axes.is_none()
        {
            let axes = computed_axes(&style);
            if mapped != axes {
                let cascading = Cascading {
                    template: false,
                    resolved_axes: Some(axes),
                    ..cascading
                };
                return self.compute(node, matched, inherited, cascading, container, sibling_pos);
            }
        }
        if let Some(theme::Plan::Remember(base)) = plan {
            self.memo.root_theme = theme::finish(base, &style);
        }
        let style = self.normalize_declarations(
            style,
            inherited,
            matched,
            cascading.root,
            template,
            registered,
        );
        let plan = LengthPlan {
            root: cascading.root,
            scan_own_math: true,
        };
        self.finish_values(style, inherited, plan, container, sibling_pos)
    }

    fn apply_declarations<'d>(
        &mut self,
        node: Option<&Node>,
        matched: &[(Rank, &'d Declaration)],
        inherited: &Style,
        cascading: Cascading,
        registered: bool,
    ) -> AppliedDeclarations<'d> {
        let mut style = {
            let _time = profile::time(Phase::Inheritance);
            inheritable(inherited)
        };
        if registered {
            self.seed_registered_properties(&mut style);
        }
        let plan = if cascading.root
            && !cascading.revert
            && !cascading.reads_attributes
            && inherited.custom_key() == 0
            && self.active_frame.is_none()
        {
            theme::plan(
                matched,
                self.styler,
                &mut style,
                self.memo.root_theme.as_deref(),
            )
        } else {
            None
        };
        // What a node inherits is resolved already, so only a node that declares a custom
        // property or a `var()` has anything to work out; the rest would copy every inherited
        // custom property (a theme has hundreds) to find them unchanged.
        let varied = matched.iter().any(|(_, d)| {
            d.name.starts_with("--") || d.value.contains("var(") || d.value.contains("if(")
        });
        if varied {
            self.note_window_conditions(matched);
        }
        let has_attr = node.is_some() && cascading.reads_attributes;
        let mapped_axes = {
            let _time = profile::time(Phase::Declarations);
            apply(
                &mut style,
                match &plan {
                    Some(theme::Plan::Patch(patch)) => patch,
                    _ => matched,
                },
                inherited,
                cascading.revert,
                cascading.resolved_axes,
            )
        };
        let attr_taint = node
            .filter(|_| has_attr)
            .and_then(|el| crate::css::attr_fn::resolve_attrs(&mut style, inherited, el));
        let said = {
            let _time = profile::time(Phase::Variables);
            let substitutes = varied
                || has_attr
                || registered
                || style.own().keys().any(|key| key.starts_with('\u{0}'));
            // 主题计划已确认没有声明注册属性，无需再逐一反查整张声明表。
            if registered && plan.is_none() {
                self.reset_registered_properties(&mut style, matched);
            }
            substitutes
                .then(|| self.substitute(&mut style, matched, inherited))
                .flatten()
        };
        AppliedDeclarations {
            style,
            plan,
            mapped_axes,
            attr_taint,
            said,
        }
    }

    fn normalize_declarations(
        &mut self,
        mut style: Style,
        inherited: &Style,
        matched: &[(Rank, &Declaration)],
        root: bool,
        template: bool,
        registered: bool,
    ) -> Style {
        if registered {
            self.validate_registered_properties(&mut style, inherited);
        }
        if let Some(areas) = style.get_mut("grid-template-areas")
            && let Some(normalized) = crate::css::serialize::grid_template_areas(areas)
        {
            *areas = normalized;
        }
        let mut uses_scheme = false;
        {
            let _time = profile::time(Phase::Colors);
            if root && !style.contains_key("color") && is_dark_scheme(&style, self.env.dark) {
                style.insert("color".into(), "CanvasText".into());
            }
            normalize_colors(
                &mut style,
                inherited,
                self.env.dark,
                &mut self.memo,
                &mut uses_scheme,
            );
            self.used_color_scheme |= uses_scheme;
        }
        if root {
            let (vertical, gutter) = root_viewport_state(&style);
            self.root_vertical = vertical;
            self.viewport_gutter = gutter;
        }
        if template {
            self.memo.inputs.remember(
                &self.styler.rules,
                matched,
                inherited,
                &mut style,
                self.env.dark,
                uses_scheme,
            );
        }
        style
    }

    fn finish_values(
        &mut self,
        mut style: Style,
        inherited: &Style,
        plan: LengthPlan,
        container: (Option<f32>, Option<f32>),
        sibling_pos: (u32, u32),
    ) -> (Style, f32, f32) {
        self.note_viewport_keyframes(&style);
        let (font_size, line_height) =
            self.resolve_lengths(&mut style, inherited, plan, container, sibling_pos);
        style.clear_touched();
        style.intern_customs(&mut self.memo.customs);
        style.share_own();
        (style, font_size, line_height)
    }

    /// Puts the sizes and the math of `style` in pixels, as far as they are known before layout.
    /// Answers the size of its font and its line height.
    fn resolve_lengths(
        &mut self,
        style: &mut Style,
        inherited: &Style,
        plan: LengthPlan,
        container: (Option<f32>, Option<f32>),
        sibling_pos: (u32, u32),
    ) -> (f32, f32) {
        let root_sizes = if plan.root {
            (ROOT_FONT_SIZE, ROOT_FONT_SIZE * 1.2)
        } else {
            (self.root_font_size, self.root_line_height)
        };
        let sizes =
            self.resolve_font_and_math(style, inherited, plan, root_sizes, container, sibling_pos);
        let _time = profile::time(Phase::Absolutize);
        absolutize_inherited_lengths(style, inherited, sizes.0, root_sizes.0);
        sizes
    }

    /// Puts what the substitutions of `matched` come to into `style`. When one of them comes to a
    /// CSS-wide keyword, answers the declarations with it in its place, to be cascaded again.
    fn substitute(
        &mut self,
        style: &mut Style,
        matched: &[(Rank, &Declaration)],
        inherited: &Style,
    ) -> Option<Vec<(Rank, Declaration)>> {
        let env = self.env.clone();
        let memo = &mut self.memo;
        // Of what a shorthand set, the shorthand's own grammar is the one to ask.
        let mut takes = |name: &str, value: &str| {
            !matched.iter().any(|(_, d)| d.name == name) || memo.takes(name, value)
        };
        let keywords =
            resolve_variables(style, inherited, &self.styler.properties, &env, &mut takes);
        with_keywords(matched, &keywords)
    }

    /// An `if()` that asks about the window has another answer in another window.
    fn note_window_conditions(&mut self, matched: &[(Rank, &Declaration)]) {
        if matched
            .iter()
            .any(|(_, d)| d.value.contains("if(") && d.value.contains("media("))
        {
            self.used_viewport = Axes::BOTH;
            self.used_color_scheme = true;
        }
    }

    /// The keyframes an element of `style` runs may have a length in a unit of the viewport.
    fn note_viewport_keyframes(&mut self, style: &Style) {
        if self.styler.viewport_keyframes()
            && style
                .get("animation-name")
                .is_some_and(|name| name.trim() != "none")
        {
            self.used_viewport = Axes::BOTH;
        }
    }

    // 非继承属性每次都要复位。只有父表已经是全部初值、且本轮没有写入
    // 注册项时才能共用；var() 和未注册变量的替换仍走正常路径。
    fn reuses_defaults(&mut self, matched: &[(Rank, &Declaration)], inherited: &Style) -> bool {
        let Some(defaults) = &mut self.defaults else {
            return false;
        };
        let properties = &self.styler.properties;
        if matched.iter().any(|(_, d)| {
            d.name == "all" || (d.name.starts_with("--") && properties.contains_key(&d.name))
        }) {
            return false;
        }
        let key = inherited.custom_key();
        if defaults.contains_key(&key) {
            return true;
        }
        if !properties
            .values()
            .all(|reg| inherited.get(&reg.name) == reg.initial_value.as_ref())
        {
            return false;
        }
        if defaults.len() < 32 {
            defaults.insert(key, Style::new().replace_customs(inherited));
        }
        true
    }

    fn seed_registered_properties(&self, style: &mut Style) {
        for reg in self.styler.properties.values() {
            style.seed_registered(&reg.name, reg.inherits, reg.initial_value.as_deref());
        }
    }

    /// Gives the registered properties whose own declaration resets them the initial value they
    /// are registered with, which applying a declaration does not know of.
    fn reset_registered_properties(&self, style: &mut Style, matched: &[(Rank, &Declaration)]) {
        // 仅有 var() 的读取者也会走变量替换，无自定义属性声明时无需逐项反查。
        if self.styler.properties.is_empty()
            || !matched.iter().any(|(_, d)| d.name.starts_with("--"))
        {
            return;
        }
        for reg in self.styler.properties.values() {
            let mut own = matched.iter().filter(|(_, d)| d.name == reg.name);
            let reset = match own.next_back().and_then(|(_, d)| css_keyword(&d.value)) {
                Some(CssKeyword::Initial) => true,
                Some(CssKeyword::Unset) => !reg.inherits,
                // There is nothing to go back to but what `unset` gives.
                Some(CssKeyword::Revert | CssKeyword::RevertLayer) => {
                    !reg.inherits && own.next().is_none()
                }
                Some(CssKeyword::Inherit) | None => false,
            };
            match &reg.initial_value {
                Some(initial) if reset => style.insert(reg.name.clone(), initial.clone()),
                None if reset => style.remove(&reg.name),
                _ => None,
            };
        }
    }

    fn validate_registered_properties(&self, style: &mut Style, inherited: &Style) {
        for reg in self.styler.properties.values() {
            let needs_fallback = match style.get(&reg.name) {
                Some(val) => !crate::css::sheet::matches_property_syntax(&reg.syntax, val),
                None => reg.initial_value.is_some() || reg.inherits,
            };
            if needs_fallback {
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
        plan: LengthPlan,
        root_sizes: (f32, f32),
        container: (Option<f32>, Option<f32>),
        sibling_pos: (u32, u32),
    ) -> (f32, f32) {
        let _time = profile::time(Phase::FontAndMath);
        let mut setting = Setting {
            env: &self.env,
            fonts: self.styler.fonts(),
            root: self.root_style.as_deref().filter(|_| !plan.root),
            root_sizes,
            container,
            root_vertical: self.root_vertical,
            viewport_gutter: self.viewport_gutter,
            sibling_pos,
        };
        let font_size = compute_font_size(style, inherited, &setting, &mut self.used_viewport);
        let line_height = compute_line_height(
            style,
            inherited,
            font_size,
            &setting,
            &mut self.used_viewport,
        );
        if plan.root {
            setting.root_sizes = (font_size, line_height);
        }
        // 字号、行高只改继承表，普通属性仍是模板判定过的输入。
        compute_math(
            style,
            inherited,
            plan.scan_own_math,
            setting.metrics(font_size, line_height),
            &setting,
            &mut self.memo,
            &mut self.used_viewport,
        );
        compute_font_weight(style, inherited);
        compute_text_align(style, inherited);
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

/// 只接受已通过语法检查的简单字面量，避免跳过变量/属性替换、颜色解析和长度限制。
fn constant_registrations(styler: &Styler) -> bool {
    !styler.properties.is_empty()
        && styler.properties.values().all(|reg| {
            !reg.inherits
                && reg.initial_value.as_deref().is_none_or(|value| {
                    !value.is_empty()
                        && value.len() <= 64
                        && value
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b".#-+%".contains(&c))
                        && !value.eq_ignore_ascii_case("currentcolor")
                        && css_keyword(value).is_none()
                        && crate::css::sheet::matches_property_syntax(&reg.syntax, value)
                })
        })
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

fn is_named_container(style: &Style) -> bool {
    style
        .get("container-name")
        .is_some_and(|n| !n.trim().is_empty() && !n.trim().eq_ignore_ascii_case("none"))
}

pub(super) fn is_size_container(style: &Style) -> bool {
    style.get("container-type").is_some_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("inline-size") || v.eq_ignore_ascii_case("size")
    })
}

/// Records the containers and the iframes `root` is inside for a `walk` that starts at it.
pub(super) fn seed_ancestor_containers(walk: &mut Walk<'_>, root: NodeId, styles: &StyleTable) {
    let _time = profile::time(Phase::Containers);
    let dom = walk.dom;
    let mut chain = Vec::new();
    let mut anc = dom.flat_parent(root);
    while let Some(id) = anc {
        chain.push(id);
        anc = dom.flat_parent(id);
    }
    for id in chain.into_iter().rev() {
        if let Some(style) = styles.get(id) {
            let parent_style = dom.flat_parent(id).and_then(|p| styles.get(p));
            walk.enter_document_of(id);
            if dom.is_window_document_root(id) {
                walk.root_style = Some(Arc::clone(style));
                walk.sync_root_viewport();
            }
            walk.record_container_state(id, style, parent_style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::{Origin, Sheet};

    #[test]
    fn constant_registrations_skip_only_matching_initial_layers() {
        let mut dom = Dom::new();
        let section = dom.create_element("section");
        let normal = dom.create_element("span");
        let reset = dom.create_element("strong");
        let invalid = dom.create_element("b");
        let explicit = dom.create_element("i");
        dom.append(dom.body, section);
        dom.append(dom.body, normal);
        for child in [reset, invalid, explicit] {
            dom.append(section, child);
        }
        dom.set_style(explicit, "--x", "inherit");
        let sheet = Sheet::parse(
            r#"
            @property --x { syntax:"<length>"; inherits:false; initial-value:8px }
            @property --empty { syntax:"*"; inherits:false }
            :root { --shift:3px }
            section { --x:12px; --empty:5px; container-name:box }
            b { --x:orange }
            span, strong, i { left:var(--x); top:var(--empty,var(--shift)) }
            @container box style(--x:12px) { strong { right:var(--x) } }
        "#,
        );
        let styler = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &Environment::default(),
        );
        let mut walk = Walk::new(&dom, &styler, (16., 19.2));
        let mut fresh = Walk::new(&dom, &styler, (16., 19.2));
        fresh.defaults = None;
        let empty = Arc::new(Style::new());
        let html = walk.styled(dom.html, &empty, Parts::Matching).style;
        let body = walk.styled(dom.body, &html, Parts::Matching).style;
        assert!(
            walk.defaults
                .as_ref()
                .unwrap()
                .contains_key(&html.custom_key())
        );
        let parent = walk.styled(section, &body, Parts::Matching).style;
        assert_eq!(parent.get("--x").map(String::as_str), Some("12px"));
        fresh.styled(section, &body, Parts::Matching);
        for (id, inherited, x) in [
            (normal, &body, "8px"),
            (reset, &parent, "8px"),
            (invalid, &parent, "8px"),
            (explicit, &parent, "12px"),
        ] {
            let actual = walk.styled(id, inherited, Parts::Matching).style;
            let full = fresh.styled(id, inherited, Parts::Matching).style;
            assert_eq!(actual, full);
            assert_eq!(actual.get("--x").map(String::as_str), Some(x));
            assert!(actual.get("--empty").is_none());
            if id != invalid {
                assert_eq!(actual.get("left").map(String::as_str), Some(x));
                assert_eq!(actual.get("top").map(String::as_str), Some("3px"));
            }
            if id == reset {
                assert_eq!(actual.get("right").map(String::as_str), Some("8px"));
            }
        }
    }

    #[test]
    fn viewport_dependency_follows_cache_entries_not_interned_values() {
        let mut dom = Dom::new();
        let nodes = [
            ("fluid shared", true),
            ("fixed shared", false),
            ("fixed generated", true),
            ("fixed generated", true),
            ("fixed shared", false),
            ("fluid shared", true),
        ]
        .map(|(class, expected)| {
            let id = dom.create_element("div");
            dom.set_attr(id, "class", class);
            dom.append(dom.body, id);
            (id, expected)
        });
        let css = ".fluid { font-size: 2vw } .fixed { font-size: 20px }
                   .shared::before { content: 'x'; font-size: 10px }
                   .generated::before { content: 'x'; font-size: 1vw }";
        let styler = Styler::new(
            &[(Origin::Author, &Sheet::parse(css), dom.document)],
            &Environment {
                width: 1000.,
                ..Environment::default()
            },
        );
        let inherited = Arc::new(Style::new());
        for wanted in [Parts::Only(PseudoElement::Before), Parts::Matching] {
            let mut walk = Walk::new(&dom, &styler, (16., 19.2));
            for (id, expected) in nodes {
                let styled = walk.styled(id, &inherited, wanted);
                assert!(
                    styled
                        .style
                        .get("font-size")
                        .is_some_and(|size| size == "20px")
                );
                assert_eq!(
                    std::mem::take(&mut walk.used_viewport),
                    if expected {
                        Axes::WIDTH
                    } else {
                        Axes::default()
                    },
                    "node {id:?}"
                );
            }
        }
    }
}
