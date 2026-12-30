//! From the document to boxes: which elements make a box, which box each one sits in, and what
//! taffy is given.
//!
//! The boxes follow the flat tree (a shadow host's shadow root, a slot's assigned nodes). An
//! element with `display: none` and its subtree make no box; `contents`, an inline element and
//! the rows and row groups of a table make none of their own and their children stand in their
//! place. A block whose content is inline (text, inline elements, atomic inlines) is a leaf that
//! lays its lines out (see `crate::inline` and `flow.rs`); text makes no box of its own.
//!
//! Every box has two parents. Its *flat parent* is the box it is painted inside, which fixes the
//! stacking order. Its *layout parent* is the box taffy lays it out in, which differs for an
//! absolute or fixed box: it hangs under its containing block (taffy only knows its parent), and
//! a stand-in with the same insets stays under the flat parent to find where the box would have
//! stood, for the insets the style leaves `auto` on both sides.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use taffy::Size;
use taffy::style_helpers::{auto, length};
use verve_dom::css::{PseudoElement, ScrollbarPart, initial_value};
use verve_dom::fxhash::FxHashMap;
use verve_dom::{Namespace, NodeId, Rect, Snapshot};

use crate::cache::{LayoutCache, is_cacheable_box};
use crate::fonts::{FamilyStacks, FontRegistry};
use crate::grid::Areas;
use crate::inline::{Ifc, InlineLayout, Parts, RoomFit, TextDecoration};
use crate::layout_tree::{CellPlacement, LayoutTree, StylePool};
use crate::marker::Marker;
use crate::measure::TextMeasurer;
use crate::props::{BoxProps, Clip, Display, Position, ReadContext, effective_display, read};
use crate::value::{Units, pixels};

mod resize;
mod reuse;
pub(crate) use resize::Previous;
mod tables;

use reuse::Slots;

use tables::{Cell, place_cell};

/// Sentinel for an absent box/taffy/DOM index in compact `u32` fields on [`BoxNode`].
const NO_INDEX: u32 = u32::MAX;

#[inline]
fn pack_index(index: Option<usize>) -> u32 {
    index.map_or(NO_INDEX, |i| i as u32)
}

#[inline]
fn unpack_index(raw: u32) -> Option<usize> {
    (raw != NO_INDEX).then_some(raw as usize)
}

/// One box of the page (48 bytes).
#[derive(Clone)]
pub(crate) struct BoxNode {
    pub node: NodeId,
    pub props: Rc<BoxProps>,
    pub taffy: taffy::NodeId,
    /// The box taffy lays this one out in; `NO_INDEX` is the initial containing block.
    parent_raw: u32,
    /// The box this one is painted inside, in the flat tree.
    flat_parent_raw: u32,
    /// Where the box would be without its insets, for an absolute box laid out elsewhere.
    ghost_raw: u32,
    /// The element a generated box (`::before`, `::after`) is made for: `node` is the id of the
    /// box (see `verve_dom::dom::pseudo_node`), and what the pointer hits there is this element.
    pseudo_of_raw: u32,
    /// Range in [`BoxTree::child_pool`] of the boxes painted inside this one, in tree order
    /// (`order` applied for flex and grid).
    children_start: u32,
    children_len: u32,
    /// Which axes (x, y) take their position from the ghost.
    pub follows_ghost: [bool; 2],
    /// A box that holds a run of inline content beside block boxes: it stands for no element
    /// (`node` is the element it is in) and draws nothing.
    pub anonymous: bool,
    /// An atomic inline: a box in a line, laid out on its own and placed by the line.
    pub atomic: bool,
}

impl BoxNode {
    #[inline]
    pub(crate) fn parent(&self) -> Option<usize> {
        unpack_index(self.parent_raw)
    }

    #[inline]
    pub(crate) fn set_parent(&mut self, parent: Option<usize>) {
        self.parent_raw = pack_index(parent);
    }

    #[inline]
    pub(crate) fn flat_parent(&self) -> Option<usize> {
        unpack_index(self.flat_parent_raw)
    }

    #[inline]
    pub(crate) fn set_flat_parent(&mut self, parent: Option<usize>) {
        self.flat_parent_raw = pack_index(parent);
    }

    #[inline]
    pub(crate) fn set_children_range(&mut self, start: u32, len: u32) {
        self.children_start = start;
        self.children_len = len;
    }

    #[inline]
    pub(crate) fn ghost(&self) -> Option<taffy::NodeId> {
        unpack_index(self.ghost_raw).map(taffy::NodeId::from)
    }

    #[inline]
    pub(crate) fn set_ghost(&mut self, ghost: Option<taffy::NodeId>) {
        self.ghost_raw = ghost.map_or(NO_INDEX, |id| usize::from(id) as u32);
    }

    #[inline]
    pub(crate) fn pseudo_of(&self) -> Option<NodeId> {
        (self.pseudo_of_raw != NO_INDEX).then_some(self.pseudo_of_raw)
    }

    #[inline]
    pub(crate) fn has_children(&self) -> bool {
        self.children_len != 0
    }

    #[inline]
    pub(crate) fn new(
        node: NodeId,
        props: Rc<BoxProps>,
        parent: Option<usize>,
        flat_parent: Option<usize>,
        follows_ghost: [bool; 2],
        anonymous: bool,
        pseudo_of: Option<NodeId>,
    ) -> Self {
        Self {
            node,
            props,
            taffy: taffy::NodeId::new(0),
            parent_raw: pack_index(parent),
            flat_parent_raw: pack_index(flat_parent),
            ghost_raw: NO_INDEX,
            pseudo_of_raw: pseudo_of.unwrap_or(NO_INDEX),
            children_start: 0,
            children_len: 0,
            follows_ghost,
            anonymous,
            atomic: false,
        }
    }

    /// Whether layout changes this box's taffy style from the one its props say (a percentage
    /// padding or a size that follows what it holds, or a position that follows its ghost):
    /// such a box keeps its own copy of the style, to put back. Every other box's taffy style is
    /// the one read, and the box keeps none.
    pub(crate) fn settled(&self) -> bool {
        self.props.padding_percent != [None; 2]
            || self.props.follow.is_settled_after()
            || self.follows_ghost != [false; 2]
            || self.props.position.is_out_of_flow()
            || self.props.intrinsic_width.is_some()
            || self.props.intrinsic_limits().is_some()
            || self.props.calc_size().is_some()
            || self.props.display == Display::TableCaption
            || self.props.margin_trim != 0
            || self.props.has_calcs()
            || self.props.anchor().is_some()
            || self.props.subgrid != [false; 2]
            || self.props.multicol().is_some()
    }

    /// Lets go of the box's own style copy when unshared and taffy's is the same.
    pub(crate) fn shed_style(&mut self) {
        if !self.settled()
            && let Some(props) = Rc::get_mut(&mut self.props)
        {
            props.style = None;
        }
    }
}

impl BoxTree {
    pub(crate) fn scroll_overflow(&self, index: usize) -> [Clip; 2] {
        if Some(index) == self.html {
            self.viewport_overflow
        } else {
            self.boxes[index].props.overflow
        }
    }

    pub(crate) fn viewport_rect(&self) -> Rect {
        let [top, _, _, left] = self.viewport_gutters;
        Rect::new(left, top, self.viewport.0, self.viewport.1)
    }

    /// The style of box `index` as it was read: its own copy, or else taffy's, which is the same
    /// for a box that keeps none.
    pub(crate) fn style_of(&self, index: usize) -> Option<&taffy::Style> {
        let node = &self.boxes[index];
        node.props
            .style
            .as_deref()
            .or_else(|| self.taffy.style(node.taffy).ok())
    }

    /// The box indices painted inside box `index`, in tree order (`order` applied for flex/grid).
    #[inline]
    pub(crate) fn children(&self, index: usize) -> &[u32] {
        let node = &self.boxes[index];
        let start = node.children_start as usize;
        let len = node.children_len as usize;
        &self.child_pool[start..start + len]
    }

    /// Looks up the non-anonymous box index for `node`.
    #[inline]
    pub(crate) fn box_of(&self, node: NodeId) -> Option<usize> {
        self.by_node.get(&node).map(|&idx| idx as usize)
    }

    /// Replaces the flat child index pool after an incremental subtree splice.
    pub(crate) fn replace_child_pool(&mut self, pool: Vec<u32>) {
        self.child_pool = pool;
    }

    /// Invalidate cached `RoomFit` classification after any box style/topology mutation.
    #[inline]
    pub(crate) fn invalidate_room_fits(&mut self) {
        self.room_fits_cache = None;
    }

    /// Monotonically records any layout features introduced by updating box `index` in place.
    pub(crate) fn record_node_features(&mut self, index: usize) {
        let node = &self.boxes[index];
        let mut features = self.features;
        features.record_box(node, self.style_of(index));
        self.features = features;
        if node.props.float {
            self.floats = true;
        }
        if node.settled() && !self.settled_boxes.contains(&index) {
            self.settled_boxes.push(index);
        }
    }

    /// 改变变换可能让后代改用新的包含块。已有定位的盒子一直是
    /// absolute 的包含块，静态盒子则要同时检查 absolute 和 fixed。
    pub(crate) fn transform_rebinds_descendants(&self, root: usize) -> bool {
        let check_absolute = !self.boxes[root].props.position.is_positioned();
        let mut stack: Vec<usize> = self
            .children(root)
            .iter()
            .map(|&child| child as usize)
            .collect();
        while let Some(index) = stack.pop() {
            let position = self.boxes[index].props.position;
            if position == Position::Fixed || (check_absolute && position == Position::Absolute) {
                return true;
            }
            stack.extend(self.children(index).iter().map(|&child| child as usize));
        }
        false
    }

    /// Invalidates the nearest enclosing atomic inline box so `size_atoms` remeasures it.
    pub(crate) fn invalidate_enclosing_atom(&mut self, index: usize) {
        let mut at = Some(index);
        while let Some(up) = at {
            if self.boxes[up].atomic {
                let _ = self.taffy.mark_dirty(self.boxes[up].taffy);
                if let Some(pos) = self.atoms.iter().position(|a| a.box_index == up) {
                    self.atom_sized[pos] = None;
                }
                break;
            }
            at = self.boxes[up].parent();
        }
    }
}

/// An atomic inline, for the sizing that takes place before the lines are laid out.
pub(crate) struct AtomRef {
    pub box_index: usize,
    /// The box of the inline formatting context the atom is in.
    pub holder: usize,
    /// Its place among that context's atoms.
    pub slot: usize,
    /// How deep in the tree: the deepest are sized first.
    pub depth: usize,
}

/// Compact feature flags collected during [`BoxTree`] construction so `layout::settle` can
/// skip unused full-tree adjustment passes in O(1).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TreeFeatures(u16);

impl TreeFeatures {
    pub(crate) const SUBGRID: u16 = 1 << 0;
    pub(crate) const MULTICOL: u16 = 1 << 1;
    pub(crate) const PERCENT_PADDING: u16 = 1 << 2;
    pub(crate) const INTRINSIC_WIDTH: u16 = 1 << 3;
    pub(crate) const OUT_OF_FLOW: u16 = 1 << 4;
    pub(crate) const ROW_FLEX_AUTO_W: u16 = 1 << 5;
    pub(crate) const ANCHOR: u16 = 1 << 6;
    pub(crate) const FOLLOW: u16 = 1 << 7;
    pub(crate) const GHOSTS: u16 = 1 << 8;
    pub(crate) const RELATIVE: u16 = 1 << 9;
    pub(crate) const INTRINSIC_HEIGHT: u16 = 1 << 10;
    pub(crate) const CIS_AUTO: u16 = 1 << 11;
    pub(crate) const CLASSIC_SCROLLBAR: u16 = 1 << 12;
    pub(crate) const OVERFLOW_CLIP_EDGE: u16 = 1 << 13;
    pub(crate) const SVG_EFFECTS: u16 = 1 << 14;

    #[inline]
    pub(crate) fn has(self, flag: u16) -> bool {
        (self.0 & flag) != 0
    }

    #[inline]
    pub(crate) fn insert(&mut self, flag: u16) {
        self.0 |= flag;
    }

    #[inline]
    pub(crate) fn merge(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub(crate) fn record_box(&mut self, node: &BoxNode, style: Option<&taffy::Style>) {
        let props = &node.props;
        if props.subgrid != [false; 2] {
            self.insert(Self::SUBGRID);
        }
        if props.multicol().is_some() {
            self.insert(Self::MULTICOL);
        }
        if props.padding_percent != [None; 2] {
            self.insert(Self::PERCENT_PADDING);
        }
        if props.intrinsic_width.is_some()
            || props.intrinsic_limits().is_some()
            || props.calc_size().is_some()
            || props.display == Display::TableCaption
            || props.margin_trim != 0
        {
            self.insert(Self::INTRINSIC_WIDTH);
        }
        if props.intrinsic_height.is_some() {
            self.insert(Self::INTRINSIC_HEIGHT);
            if props.is_vertical_writing_mode() {
                self.insert(Self::INTRINSIC_WIDTH);
            }
        }
        if props.has_cis_auto() {
            self.insert(Self::CIS_AUTO);
        }
        if props
            .extras
            .as_ref()
            .is_some_and(|extras| extras.classic_scrollbar.is_some())
        {
            self.insert(Self::CLASSIC_SCROLLBAR);
        }
        if props.overflow_clip_edge().is_some() {
            self.insert(Self::OVERFLOW_CLIP_EDGE);
        }
        let paint = &props.paint;
        if paint.mask().is_some_and(|mask| mask.has_svg_mask())
            || matches!(
                paint.clip_shape(),
                Some(crate::effects::ClipShapeSpec::SvgClip { .. })
            )
            || paint
                .filters()
                .iter()
                .chain(paint.backdrop_filters())
                .any(|filter| matches!(filter, crate::effects::FilterOp::SvgFilter { .. }))
        {
            self.insert(Self::SVG_EFFECTS);
        }
        if props.position.is_out_of_flow() {
            self.insert(Self::OUT_OF_FLOW);
        } else if props.position == Position::Relative {
            self.insert(Self::RELATIVE);
        }
        if props.anchor().is_some() {
            self.insert(Self::ANCHOR);
        }
        if props.follow.is_settled_after() {
            self.insert(Self::FOLLOW);
        }
        if node.follows_ghost != [false; 2] {
            self.insert(Self::GHOSTS);
        }
        if let Some(style) = style
            && style.display == taffy::Display::Flex
            && matches!(
                style.flex_direction,
                taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse
            )
            && style.size.width.is_auto()
        {
            self.insert(Self::ROW_FLEX_AUTO_W);
        }
    }
}

/// The boxes of a page, in an order where a parent always comes before its children.
pub(crate) struct BoxTree {
    #[cfg(test)]
    pub(crate) preserved_boxes: usize,
    pub boxes: Vec<BoxNode>,
    /// Flat child index pool indexed by [`BoxNode::children_start`] and [`BoxNode::children_len`].
    child_pool: Vec<u32>,
    /// The tree taffy lays out; a block of inline content is a leaf holding its [`Ifc`].
    pub taffy: LayoutTree<Ifc>,
    /// The initial containing block: the viewport at the origin.
    pub root: taffy::NodeId,
    pub viewport: (f32, f32),
    pub outer_viewport: (f32, f32),
    pub viewport_gutters: [f32; 4],
    viewport_overflow: [Clip; 2],
    /// The box of the root element.
    pub html: Option<usize>,
    /// The box of `<body>`, whose background the page may take over.
    pub body: Option<usize>,
    pub by_node: FxHashMap<NodeId, u32>,
    /// How many style values fell back to their initial value.
    pub unsupported: u32,
    /// Every atomic inline, kept sorted deepest-first so `size_atoms` runs without sorting.
    pub atoms: Vec<AtomRef>,
    /// The boxes that hold inline content, in tree order.
    pub holders: Vec<usize>,
    /// The lines of each holder, once laid out (see `atoms.rs`).
    pub inline: Vec<Option<Arc<InlineLayout>>>,
    /// When true, `settle_inline` records the original pre-edit `inline[holder]` for changed holders.
    pub track_inline_changes: bool,
    /// `(holder_index, previous_layout)` recorded during an incremental `settle_inline`.
    pub inline_changes: Vec<(usize, Option<Arc<InlineLayout>>)>,
    /// Where each atomic inline is in its holder's content box (sparse; empty when there are none).
    pub atom_at: FxHashMap<u32, [f32; 2]>,
    /// Cached `RoomFit` per box across unchanged-topology incremental layouts.
    pub room_fits_cache: Option<Vec<RoomFit>>,
    /// Sparse list of box indices where `BoxNode::settled()` is true (for O(settled) restore).
    pub settled_boxes: Vec<usize>,
    /// Whether any box floats. Taffy's cache is keyed by a node's inputs and not by the float
    /// context it is laid out in, so a hit skips placing the floats inside it: boxes participating
    /// in a BFC that contains a float (`float_bfc_nodes`) are dirtied before re-running layout.
    pub floats: bool,
    /// Box indices belonging to any BFC that contains a float, dirtied before subsequent layouts
    /// instead of invalidating unrelated flex/grid/BFC subtrees.
    pub float_bfc_nodes: Vec<usize>,
    /// Whether `Step::Subtree` verified that no float BFC was touched so `compute_page` can skip
    /// invalidating unrelated external `float_bfc_nodes`.
    pub skip_float_dirty: bool,
    /// Parent box indices whose Taffy children were reordered by `hoist_floats`.
    pub hoisted_parents: Vec<usize>,
    /// Whether the tree was laid out once.
    pub laid_once: bool,
    /// For each atomic inline, the room (`avail`) it was last sized for, once it was: an atom
    /// whose taffy root has not been made dirty since, offered the same room, is as it was.
    pub atom_sized: Vec<Option<(Option<f32>, Option<f32>)>>,
    /// The `outside` list markers, by the box of their item: painted by it, in no line.
    pub markers: HashMap<usize, Marker>,
    /// Box indices of elements currently in the HTML Top Layer, bottom to top.
    pub top_layer: Vec<usize>,
    /// Bitflags summarizing layout features present anywhere in this tree.
    pub features: TreeFeatures,
    /// 是否已经排除布局阶段仍需按视口解析的长度。
    fixed_units: bool,
}

pub(crate) struct Builder<'a> {
    previous: Option<Box<Previous>>,
    pub snapshot: &'a Snapshot,
    pub root_font_size: f32,
    pub boxes: Vec<BoxNode>,
    /// Per-box children collected during tree construction and flattened into `BoxTree::child_pool`.
    pub box_children: Vec<Vec<usize>>,
    /// The ancestors that can contain absolute boxes, innermost last: a box, whether it is
    /// positioned and whether it has a transform.
    pub containers: Vec<(usize, bool, bool)>,
    cell: Option<Cell>,
    /// Table cell / caption grid placements installed onto `LayoutTree` nodes during `finish`.
    pub(crate) cell_placements: Vec<(usize, CellPlacement)>,
    pub unsupported: u32,
    pub measurer: Arc<dyn TextMeasurer>,
    fonts: &'a FontRegistry,
    family_stacks: OnceCell<Rc<FamilyStacks<'a>>>,
    pub cache: &'a mut LayoutCache,
    /// The inline content of the boxes that hold it, by box.
    pub ifcs: Vec<(usize, Parts)>,
    /// The `outside` list markers, by box.
    pub markers: Vec<(usize, Marker)>,
    /// Current CSS `open-quote` / `close-quote` nesting depth.
    pub quote_depth: usize,
    /// Memoized propagated ancestor `text-decoration` lists by DOM node.
    pub decor_cache: FxHashMap<NodeId, Arc<[TextDecoration]>>,
}

/// 视口更新有机会只修订尺寸。DOM 更新必须重建拓扑、验证节点身份并完整求解。
pub(crate) enum Reuse {
    Viewport(Box<Previous>),
    Solver(Box<Previous>),
}

/// The boxes of the document and a taffy tree holding their styles, ready to be laid out. Text is
/// measured with `measurer`; `fonts` are the faces the page registered.
pub(crate) fn build(
    snapshot: &Snapshot,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    cache: &mut LayoutCache,
    reuse: Option<Reuse>,
) -> BoxTree {
    let (mut previous, rebuild) = match reuse {
        Some(Reuse::Viewport(old)) => (Some(old), false),
        Some(Reuse::Solver(old)) => (Some(old), true),
        None => (None, false),
    };
    if let Some(prior) = &mut previous {
        if !rebuild && prior.patch_metrics(snapshot, measurer, fonts, cache) {
            return previous.expect("metrics patched").tree;
        }
        prior.prepare_branches(snapshot, rebuild);
    }
    let capacity = previous.as_ref().map_or(0, |p| p.tree.boxes.len());
    let boxes = Vec::with_capacity(capacity);
    let root_font_size = root_font_size(snapshot);
    cache.prepare(snapshot.viewport, root_font_size, fonts.generation());
    let mut builder = Builder {
        previous,
        snapshot,
        root_font_size,
        box_children: Vec::with_capacity(boxes.capacity()),
        boxes,
        containers: Vec::new(),
        cell: None,
        cell_placements: Vec::new(),
        unsupported: 0,
        measurer: measurer.clone(),
        fonts,
        family_stacks: OnceCell::new(),
        cache,
        ifcs: Vec::new(),
        markers: Vec::new(),
        quote_depth: 0,
        decor_cache: FxHashMap::default(),
    };
    let mut top = Vec::new();
    builder.visit(snapshot.dom.html, None, None, &mut top);
    builder.finish(snapshot.viewport, rebuild)
}

/// 片段引用会将外部定义嵌入盒属性，不能只按样式指针复用。此前尚未解析
/// 成功的引用也要检查，因为这次结构变更可能刚插入对应定义。
fn references_svg(style: &verve_dom::css::Style) -> bool {
    ["mask-image", "clip-path", "filter", "backdrop-filter"]
        .iter()
        .any(|key| style.get(key).is_some_and(|value| value.contains('#')))
}

impl<'a> Builder<'a> {
    /// 行内原子盒可能递归构造子树，用 Rc 让不同的收集器共享本次构树的字体族列表。
    pub(crate) fn family_stacks(&self) -> Rc<FamilyStacks<'a>> {
        Rc::clone(
            self.family_stacks
                .get_or_init(|| Rc::new(FamilyStacks::new(self.fonts))),
        )
    }

    /// A builder with no boxes, for reading again what an existing box holds (see
    /// `Builder::reread_inline`).
    pub(crate) fn scratch(
        snapshot: &'a Snapshot,
        measurer: &Arc<dyn TextMeasurer>,
        fonts: &'a FontRegistry,
        cache: &'a mut LayoutCache,
    ) -> Self {
        let root_font_size = root_font_size(snapshot);
        cache.prepare(snapshot.viewport, root_font_size, fonts.generation());
        Self {
            previous: None,
            snapshot,
            root_font_size,
            boxes: Vec::new(),
            box_children: Vec::new(),
            containers: Vec::new(),
            cell: None,
            cell_placements: Vec::new(),
            unsupported: 0,
            measurer: measurer.clone(),
            fonts,
            family_stacks: OnceCell::new(),
            cache,
            ifcs: Vec::new(),
            markers: Vec::new(),
            quote_depth: 0,
            decor_cache: FxHashMap::default(),
        }
    }

    /// A builder seeded with a single container stub at index `0` for rebuilding that
    /// container's descendants in isolation (see `subtree.rs`).
    pub(crate) fn for_subtree(
        snapshot: &'a Snapshot,
        measurer: &Arc<dyn TextMeasurer>,
        fonts: &'a FontRegistry,
        cache: &'a mut LayoutCache,
        container_node: NodeId,
        container_props: Rc<BoxProps>,
    ) -> Self {
        let positioned = container_props.position.is_positioned();
        let contains_fixed = container_props.contains_fixed;
        let mut builder = Self::scratch(snapshot, measurer, fonts, cache);
        builder.boxes.push(BoxNode::new(
            container_node,
            container_props,
            None,
            None,
            [false; 2],
            false,
            None,
        ));
        builder.box_children.push(Vec::new());
        builder.containers.push((0, positioned, contains_fixed));
        builder
    }

    /// Reads `BoxProps` for `node` using `self.cache` when the node's props depend purely on its
    /// interned `Arc<Style>` and layout context.
    pub(crate) fn read_box_props(
        &mut self,
        node: NodeId,
        areas: Option<&Areas>,
        blockify: bool,
        grid: crate::props::ParentFlow,
    ) -> Rc<BoxProps> {
        if let Some(props) = self.previous.as_mut().and_then(|prior| prior.props(node)) {
            return props;
        }
        let tag = self.snapshot.dom.get(node).and_then(|n| n.tag());
        if let Some(arc) = self.snapshot.node_style_arc(node)
            && !self.snapshot.dom.is_window_document_root(node)
            && !self.snapshot.dom.is_in_top_layer(node)
            && is_cacheable_box(tag, arc, areas)
            && !references_svg(arc)
            && (self.snapshot.pseudo.is_empty()
                || ![
                    ScrollbarPart::Scrollbar,
                    ScrollbarPart::Track,
                    ScrollbarPart::Thumb,
                ]
                .into_iter()
                .any(|part| {
                    self.snapshot
                        .pseudo
                        .contains_key(&(node, PseudoElement::WebkitScrollbar(part)))
                }))
        {
            let initial = Display::parse(initial_value("display", tag).unwrap_or("inline"));
            if let Some(cached) = self.cache.get_props(arc, initial, blockify, grid) {
                return cached;
            }
            let props = Rc::new(read_props(
                self.snapshot,
                &*self.measurer,
                self.root_font_size,
                node,
                (areas, blockify, grid),
                Some(&self.cache.remembered_sizes),
            ));
            self.cache
                .insert_props(arc, initial, blockify, grid, &props);
            return props;
        }
        Rc::new(read_props(
            self.snapshot,
            &*self.measurer,
            self.root_font_size,
            node,
            (areas, blockify, grid),
            Some(&self.cache.remembered_sizes),
        ))
    }
}

/// What layout and painting read of the element `node`: the style read, the form control's own
/// sizes put in, and a `<slot>` that no style names given `display: contents`. `areas` are the
/// grid areas of the box it is an item of, and `flex` is whether that box is a flex or grid
/// container.
pub(crate) fn read_props(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    root_font_size: f32,
    node: NodeId,
    (areas, flex, grid): (Option<&Areas>, bool, crate::props::ParentFlow),
    remembered: Option<&FxHashMap<NodeId, [f32; 2]>>,
) -> BoxProps {
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::PROPS);
    let context = ReadContext {
        snapshot,
        root_font_size,
        parent_areas: areas,
        blockify: flex,
        grid,
        remembered,
    };
    let mut props = read(&context, node);
    crate::controls::adjust(snapshot, measurer, node, &mut props, flex);
    let is_slot = snapshot.dom.get(node).and_then(|n| n.tag()) == Some("slot");
    if is_slot && snapshot.style(node, "display").is_none() {
        props.display = Display::Contents;
    }
    props
}

/// The font size of the root element, which `rem` is.
pub(crate) fn root_font_size(snapshot: &Snapshot) -> f32 {
    snapshot
        .style(snapshot.dom.html, "font-size")
        .and_then(|text| pixels(text, &Units::new(16., 16., snapshot.viewport)))
        .unwrap_or(16.)
}

impl Builder<'_> {
    /// Makes the boxes for `node`, appended to `out`: none for text, `display: none` and the
    /// like, one for an ordinary element, and its children's for a transparent one.
    fn visit(
        &mut self,
        node: NodeId,
        parent: Option<usize>,
        areas: Option<&Areas>,
        out: &mut Vec<usize>,
    ) {
        let Some(found) = self.snapshot.dom.get(node) else {
            return;
        };
        if !found.is_element() {
            return;
        }
        let container = parent.map(|p| self.boxes[p].props.display);
        let flex = container.is_some_and(Display::is_flex_or_grid);
        let display = effective_display(self.snapshot, node, flex);
        if display.is_transparent() {
            self.visit_children(node, parent, areas, out);
            return;
        }
        if !display.has_box() {
            return;
        }
        let default_grid = parent.map_or(crate::props::ParentFlow::Other, |p| {
            let pp = &self.boxes[p].props;
            crate::props::ParentFlow::from_box(pp.display, pp.is_vertical_writing_mode())
        });
        let (grid, cb_areas) = self.grid_context_for(node, default_grid, areas);
        let props = self.read_box_props(node, cb_areas.as_ref().or(areas), flex, grid);
        self.unsupported += props.unsupported;
        self.make_box(node, props, parent, out);
    }

    /// Resolves `(grid_context, containing_block_areas)` for `node`. For out-of-flow positioned boxes
    /// (`position: absolute` / `fixed`), CSS Grid 1 §9 uses the element's containing block rather
    /// than its flat parent to determine whether grid placement properties apply.
    pub(crate) fn grid_context_for(
        &self,
        node: NodeId,
        flat_grid: crate::props::ParentFlow,
        flat_areas: Option<&Areas>,
    ) -> (crate::props::ParentFlow, Option<Areas>) {
        let pos = Position::parse(self.snapshot.style(node, "position").unwrap_or("static"));
        if !pos.is_out_of_flow() || self.snapshot.dom.is_in_top_layer(node) {
            return (flat_grid, flat_areas.cloned());
        }
        let cb = match pos {
            Position::Absolute => self
                .containers
                .iter()
                .rev()
                .find(|(_, positioned, transformed)| *positioned || *transformed)
                .map(|(idx, _, _)| *idx),
            Position::Fixed => self
                .containers
                .iter()
                .rev()
                .find(|(_, _, transformed)| *transformed)
                .map(|(idx, _, _)| *idx),
            _ => None,
        };
        let Some(cb_idx) = cb else {
            return (crate::props::ParentFlow::Other, None);
        };
        let cb_props = &self.boxes[cb_idx].props;
        let ctx = crate::props::ParentFlow::from_box(
            cb_props.display,
            cb_props.is_vertical_writing_mode(),
        );
        if ctx.is_grid() {
            (ctx, cb_props.grid_areas().cloned())
        } else {
            (crate::props::ParentFlow::Other, None)
        }
    }

    pub(crate) fn visit_children(
        &mut self,
        node: NodeId,
        parent: Option<usize>,
        areas: Option<&Areas>,
        out: &mut Vec<usize>,
    ) {
        for child in self.snapshot.dom.flat_children(node) {
            self.visit(child, parent, areas, out);
        }
    }

    pub(crate) fn make_box(
        &mut self,
        node: NodeId,
        mut props: Rc<BoxProps>,
        parent: Option<usize>,
        out: &mut Vec<usize>,
    ) {
        if self.take_branch(node, parent, out) {
            return;
        }
        let placement = self.cell.take().map(|cell| {
            place_cell(&mut props, cell);
            cell.placement()
        });
        let index = self.boxes.len();
        if let Some(placement) = placement {
            self.cell_placements.push((index, placement));
        }
        let layout_parent = self.layout_parent(&props, parent);
        let ghost_axes = ghost_axes(&props, parent != layout_parent);
        let pseudo_of = self.snapshot.pseudo_source(node).map(|(source, _)| source);
        self.boxes.push(BoxNode::new(
            node,
            props,
            layout_parent,
            parent,
            ghost_axes,
            false,
            pseudo_of,
        ));
        self.box_children.push(Vec::new());
        let props = &self.boxes[index].props;
        let display = props.display;
        let areas = props.grid_areas().cloned();
        let container = (index, props.position.is_positioned(), props.contains_fixed);
        self.containers.push(container);
        let mut children = Vec::new();
        if display == Display::Table {
            self.visit_table(node, index, &mut children);
        } else {
            self.build_content(node, index, areas.as_ref(), &mut children);
        }
        self.containers.pop();
        if self.boxes[index].props.display.is_flex_or_grid() {
            let boxes = &self.boxes;
            children.sort_by_key(|child| boxes[*child].props.order);
        }
        self.box_children[index] = children;
        if display == Display::ListItem
            && let Some(marker) = self.outside_marker(node)
        {
            self.markers.push((index, marker));
        }
        out.push(index);
    }

    /// The box taffy lays a box out in: its flat parent, except for an absolute box (its
    /// containing block: the nearest positioned or transformed ancestor) and a fixed box (the
    /// nearest transformed one, else the viewport).
    fn layout_parent(&self, props: &BoxProps, flat_parent: Option<usize>) -> Option<usize> {
        if props.top_layer {
            let dom = &self.snapshot.dom;
            let frame = |entry: &&(usize, bool, bool)| {
                dom.iframe_document(self.boxes[entry.0].node).is_some()
            };
            return self
                .containers
                .iter()
                .rev()
                .find(frame)
                .map(|entry| entry.0);
        }
        let nearest = |wants: fn(&(usize, bool, bool)) -> bool| {
            self.containers
                .iter()
                .rev()
                .find(|entry| wants(entry))
                .map(|entry| entry.0)
        };
        match props.position {
            Position::Absolute => {
                nearest(|(_, positioned, transformed)| *positioned || *transformed)
            }
            Position::Fixed => nearest(|(_, _, transformed)| *transformed),
            _ => flat_parent,
        }
    }

    fn first_body_box(&self) -> Option<usize> {
        let dom = &self.snapshot.dom;
        let named = |node, tag| {
            dom.get(node).is_some_and(|element| {
                element.namespace == Namespace::Html && element.tag() == Some(tag)
            })
        };
        if !named(dom.html, "html") {
            return None;
        }
        let body = *dom
            .children(dom.html)
            .iter()
            .find(|&&id| named(id, "body"))?;
        self.boxes
            .iter()
            .position(|node| node.node == body && !node.anonymous)
    }

    fn propagate_to_viewport(&mut self, html: Option<usize>, body: Option<usize>) -> [Clip; 2] {
        let Some(root) = html else {
            return [Clip::Auto; 2];
        };
        let contained = |index: usize| {
            let node = &self.boxes[index];
            node.props.contains_bfc
                || self
                    .snapshot
                    .style(node.node, "contain")
                    .is_some_and(|value| !value.trim().eq_ignore_ascii_case("none"))
        };
        let body = body.filter(|&index| !contained(root) && !contained(index));
        if let Some(index) = body {
            // 主书写方向采用首个 body 的计算值，不修改根的级联值或继承链。
            let mode = self.boxes[index].props.writing_mode;
            let direction = self.boxes[index].props.style().direction;
            let props = Rc::make_mut(&mut self.boxes[root].props);
            props.writing_mode = mode;
            let style = props.style_mut();
            style.writing_mode = mode;
            style.direction = direction;
        }
        let source = body
            .filter(|_| self.boxes[root].props.overflow == [Clip::Visible; 2])
            .unwrap_or(root);
        let overflow = self.boxes[source].props.overflow;
        if overflow != [Clip::Visible; 2] {
            // 传播后只有视口裁剪和滚动，源盒不再建立第二个滚动容器。
            let props = Rc::make_mut(&mut self.boxes[source].props);
            props.overflow = [Clip::Visible; 2];
            props.style_mut().overflow = taffy::Point::default();
            if let Some(extras) = props.extras.as_mut() {
                extras.overflow_clip_edge = None;
                if source != root {
                    extras.classic_scrollbar = None;
                }
            }
        }
        overflow.map(|clip| match clip {
            Clip::Visible => Clip::Auto,
            Clip::Cut => Clip::Hidden,
            other => other,
        })
    }

    fn prepare_solver(
        &mut self,
        ghosts: usize,
        floats: bool,
        rebuild: bool,
    ) -> Option<(LayoutTree<Ifc>, Slots, Vec<usize>)> {
        let size = self.boxes.len() + ghosts + 1;
        let fresh = || {
            let _tag = verve::alloc_tag::scope(verve::alloc_tag::TAFFY);
            (
                LayoutTree::with_capacity(size),
                Slots::default(),
                Vec::new(),
            )
        };
        let Some(old) = self.previous.take() else {
            return Some(fresh());
        };
        if floats
            || !self.cell_placements.is_empty()
            || self.boxes.iter().any(|b| b.props.rendered_legend)
            || (rebuild && !old.tree.taffy.fits_rebuild(size))
        {
            // 已从新快照读取全部属性和行内内容时，只需丢弃旧求解器。
            // 仅检查 preserved 不够，原子盒也可能单独借用了旧属性。
            let complete = rebuild && old.preserved.is_empty() && !old.reused_props;
            drop(old);
            return complete.then(fresh);
        }
        let preserved = old.preserved;
        let (taffy, slots) = Slots::prepare(old.tree, &mut self.boxes, rebuild);
        // 复用段没有新建行内内容。若父级核对或匿名盒配对使旧槽失效，必须重读。
        if rebuild && !slots.retained_all(&self.boxes, &preserved) {
            return None;
        }
        crate::trace::instant(
            "layout",
            "splice_boxes",
            &[
                ("preserved", preserved.len() as u64),
                ("total", self.boxes.len() as u64),
                ("solver_only", u64::from(rebuild && preserved.is_empty())),
            ],
        );
        Some((taffy, slots, preserved))
    }

    fn index_boxes(&mut self) -> (Vec<usize>, FxHashMap<NodeId, u32>) {
        let mut by_node = FxHashMap::with_capacity_and_hasher(self.boxes.len(), Default::default());
        let mut settled = Vec::new();
        for (i, node) in self.boxes.iter_mut().enumerate() {
            if !node.anonymous {
                by_node.insert(node.node, i as u32);
            }
            if node.settled() {
                settled.push(i);
            }
            node.shed_style();
        }
        (settled, by_node)
    }

    /// Creates the taffy nodes and joins them as the boxes are joined.
    fn top_layer_indices(&self, by_node: &FxHashMap<NodeId, u32>) -> Vec<usize> {
        self.snapshot
            .dom
            .top_layer()
            .iter()
            .filter_map(|node| by_node.get(node).map(|&i| i as usize))
            .filter(|&idx| self.boxes[idx].props.top_layer)
            .collect()
    }

    fn finish(mut self, viewport: (f32, f32), rebuild: bool) -> BoxTree {
        // Room for every node at once (a box, a ghost for the ones that follow one, the root):
        // the tree's tables grow by doubling otherwise, which leaves up to half of each unused and
        // holds the old and the new table together while one grows.
        // Flatten and drop per-box child vectors before allocating the Taffy node table so both
        // do not overlap at peak memory.
        let child_pool = flatten_children(&mut self.boxes, &self.box_children);
        self.box_children = Vec::new();
        let html = self
            .boxes
            .iter()
            .position(|b| b.node == self.snapshot.dom.html);
        let body = self.first_body_box();
        let viewport_overflow = self.propagate_to_viewport(html, body);
        let (ghosts, floats, features) = scan_box_features(&self.boxes);
        let fixed_units = self
            .previous
            .as_ref()
            .is_some_and(|prior| prior.tree.fixed_units);
        let Some((mut taffy, slots, preserved)) = self.prepare_solver(ghosts, floats, rebuild)
        else {
            return build(self.snapshot, &self.measurer, self.fonts, self.cache, None);
        };
        // The root element starts a block formatting context: nothing collapses through it.
        if let Some(root) = html.map(|i| &mut self.boxes[i])
            && root.props.style().display == taffy::Display::Block
        {
            Rc::make_mut(&mut root.props).style_mut().display = taffy::Display::FlowRoot;
        }
        let mut style_pool = StylePool::default();
        #[cfg(test)]
        let preserved_boxes = preserved.len();
        let (mut atoms, holders) = self.make_nodes(&mut taffy, &mut style_pool, &slots, preserved);
        atoms.sort_by_key(|a| std::cmp::Reverse(a.depth));
        join_children(&mut self.boxes, &child_pool, &mut taffy, &mut style_pool);
        drop(style_pool);
        let (settled_boxes, by_node) = self.index_boxes();
        let root = Self::create_taffy_root(&mut taffy, &self.boxes, html, viewport, slots.root);
        if slots.root.is_some() {
            taffy.compact_child_pool_if_needed();
        } else {
            taffy.shrink_to_fit();
        }
        self.boxes.shrink_to_fit();
        let count = self.boxes.len();
        let float_bfc_nodes = if floats {
            collect_float_bfc_nodes(&self.boxes, &child_pool, html)
        } else {
            Vec::new()
        };
        let top_layer = self.top_layer_indices(&by_node);
        let atoms_count = atoms.len();
        BoxTree {
            #[cfg(test)]
            preserved_boxes,
            boxes: self.boxes,
            child_pool,
            taffy,
            root,
            viewport,
            outer_viewport: viewport,
            viewport_gutters: [0.; 4],
            viewport_overflow,
            html,
            body,
            by_node,
            unsupported: self.unsupported,
            atoms,
            holders,
            inline: vec![None; count],
            track_inline_changes: false,
            inline_changes: Vec::new(),
            atom_at: FxHashMap::default(),
            room_fits_cache: None,
            settled_boxes,
            floats,
            float_bfc_nodes,
            skip_float_dirty: false,
            hoisted_parents: Vec::new(),
            laid_once: false,
            atom_sized: vec![None; atoms_count],
            markers: self.markers.into_iter().collect(),
            top_layer,
            features,
            fixed_units,
        }
    }

    fn create_taffy_root(
        taffy: &mut LayoutTree<Ifc>,
        boxes: &[BoxNode],
        html: Option<usize>,
        viewport: (f32, f32),
        previous: Option<taffy::NodeId>,
    ) -> taffy::NodeId {
        let (width, height) = viewport;
        let document = html.and_then(|index| taffy.style(boxes[index].taffy).ok());
        let root_style = taffy::Style {
            display: taffy::Display::Block,
            writing_mode: document
                .map_or(taffy::WritingMode::HorizontalTb, |style| style.writing_mode),
            direction: document.map_or(taffy::Direction::Ltr, |style| style.direction),
            size: Size {
                width: length(width),
                height: length(height),
            },
            ..taffy::Style::default()
        };
        let top: Vec<taffy::NodeId> = boxes
            .iter()
            .filter(|node| node.parent().is_none())
            .map(|node| node.taffy)
            .collect();
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::TAFFY);
        if let Some(root) = previous {
            taffy.update_style(root, Rc::new(root_style));
            taffy.update_children(root, &top);
            root
        } else {
            taffy
                .new_with_children(Rc::new(root_style), &top)
                .expect("the root holds nodes of this tree")
        }
    }

    /// Creates the taffy node of every box: a leaf from its style, holding the inline content if
    /// the box has any. Answers the atomic inlines and the boxes that hold content.
    fn make_nodes(
        &mut self,
        taffy: &mut LayoutTree<Ifc>,
        style_pool: &mut StylePool,
        slots: &Slots,
        preserved: Vec<usize>,
    ) -> (Vec<AtomRef>, Vec<usize>) {
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::TAFFY);
        let mut raw_ifcs = std::mem::take(&mut self.ifcs);
        raw_ifcs.sort_unstable_by_key(|(idx, _)| *idx);
        let mut ifcs_iter = raw_ifcs.into_iter().peekable();
        let mut atoms = Vec::new();
        let mut holders = Vec::new();
        let mut kept = preserved.into_iter().peekable();
        for index in 0..self.boxes.len() {
            if kept.next_if_eq(&index).is_some() {
                let id = self.boxes[index].taffy;
                if let Some(ifc) = taffy.get_node_context_mut(id) {
                    // 整段复用时宿主和原子盒的相对序号不变，保留字形和折行。
                    let before = ifc.box_index as usize;
                    ifc.box_index = index as u32;
                    for (slot, atom) in ifc.atoms.iter_mut().enumerate() {
                        atom.box_index = index + (atom.box_index - before);
                        debug_assert_eq!(self.boxes[atom.box_index].node, atom.node);
                        atom.avail = None;
                        atom.avail_h = None;
                        atoms.push(AtomRef {
                            box_index: atom.box_index,
                            holder: index,
                            slot,
                            depth: self.depth_of(atom.box_index),
                        });
                    }
                    holders.push(index);
                }
                continue;
            }
            // A taffy node is made from the style and holds no copy the boxes could drift from.
            let style = taffy.materialize_style_rc_pooled(
                self.boxes[index].props.style_rc(),
                self.boxes[index].props.calcs(),
                style_pool,
            );
            let parts = ifcs_iter.next_if(|(idx, _)| *idx == index).map(|(_, p)| p);
            if let Some(parts) = &parts {
                for (slot, atom) in parts.atoms.iter().enumerate() {
                    atoms.push(AtomRef {
                        box_index: atom.box_index,
                        holder: index,
                        slot,
                        depth: self.depth_of(atom.box_index),
                    });
                }
                holders.push(index);
            }
            let taffy_node = slots.install(taffy, style, &self.boxes[index], index, parts);
            if let Some(shape) = self.boxes[index].props.shape_outside() {
                taffy.set_float_shape(taffy_node, Some(shape.clone()));
            }
            taffy.set_natural(taffy_node, self.boxes[index].props.follow.natural());
            self.boxes[index].taffy = taffy_node;
        }
        for (index, placement) in std::mem::take(&mut self.cell_placements) {
            taffy.set_cell(self.boxes[index].taffy, placement);
        }
        (atoms, holders)
    }

    fn depth_of(&self, index: usize) -> usize {
        let mut depth = 0;
        let mut at = self.boxes[index].parent();
        while let Some(parent) = at {
            depth += 1;
            at = self.boxes[parent].parent();
        }
        depth
    }
}

/// Sets each taffy node's children: its flat children that it lays out, in paint order, and then
/// the absolute boxes hung under it from elsewhere. A hung box's ghost stays in its flat parent.
fn join_children(
    boxes: &mut [BoxNode],
    child_pool: &[u32],
    taffy: &mut LayoutTree<Ifc>,
    style_pool: &mut StylePool,
) {
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::TAFFY);
    crate::props_anchor::init_ghosts_and_flipped_flex(boxes, taffy, style_pool);
    let mut reparented: HashMap<usize, Vec<taffy::NodeId>> = HashMap::new();
    let mut legends = Vec::new();
    for node in boxes.iter() {
        if node.props.rendered_legend
            && let Some(fieldset) = node.parent()
        {
            legends.push((boxes[fieldset].taffy, node.taffy));
        }
        if let Some(parent) = node.parent()
            && node.flat_parent() != Some(parent)
        {
            reparented.entry(parent).or_default().push(node.taffy);
        }
    }
    let mut scratch: Vec<taffy::NodeId> = Vec::new();
    for index in 0..boxes.len() {
        scratch.clear();
        let start = boxes[index].children_start as usize;
        let end = start + boxes[index].children_len as usize;
        for &raw_child in &child_pool[start..end] {
            let child = &boxes[raw_child as usize];
            // An atomic inline is placed by its line, not by taffy: it is no child of the leaf.
            if child.parent() == Some(index) && !child.atomic {
                scratch.push(child.taffy);
            }
            if let Some(ghost) = child.ghost() {
                scratch.push(ghost);
            }
        }
        if let Some(extra) = reparented.remove(&index) {
            scratch.extend(extra);
        }
        taffy.update_children(boxes[index].taffy, &scratch);
    }
    for (fieldset, legend) in legends {
        taffy.set_legend(fieldset, legend);
    }
}

/// Which axes need a ghost: the box hangs under a containing block that is not its flat parent,
/// and the style gives neither inset of the axis.
fn ghost_axes(props: &BoxProps, reparented: bool) -> [bool; 2] {
    if !reparented {
        return [false; 2];
    }
    let inset = &props.style().inset;
    [
        inset.left == auto() && inset.right == auto(),
        inset.top == auto() && inset.bottom == auto(),
    ]
}

/// Whether box `index` establishes an independent formatting context in Taffy (so floats do not
/// cross its boundary in either direction).
fn establishes_bfc(boxes: &[BoxNode], html: Option<usize>, index: usize) -> bool {
    let node = &boxes[index];
    Some(index) == html
        || node.props.float
        || node.props.position.is_out_of_flow()
        || node.props.clips()
        || node.props.contains_bfc
        || !matches!(node.props.display, Display::Block | Display::ListItem)
        || node
            .parent()
            .is_some_and(|p| boxes[p].props.display.is_flex_or_grid())
}

/// Collects every box index participating in any BFC that contains a float (including direct
/// child-BFC boundaries that must avoid sibling floats, without descending inside unrelated BFCs).
fn collect_float_bfc_nodes(
    boxes: &[BoxNode],
    child_pool: &[u32],
    html: Option<usize>,
) -> Vec<usize> {
    let mut bfc_roots: Vec<Option<usize>> = Vec::new();
    for node in boxes {
        if !node.props.float || node.props.position.is_out_of_flow() {
            continue;
        }
        let mut at = node.parent();
        while let Some(cur) = at {
            if establishes_bfc(boxes, html, cur) {
                break;
            }
            at = boxes[cur].parent();
        }
        if !bfc_roots.contains(&at) {
            bfc_roots.push(at);
        }
    }
    let mut visited = vec![false; boxes.len()];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for root in bfc_roots {
        match root {
            Some(r) => {
                if !visited[r] {
                    visited[r] = true;
                    out.push(r);
                    stack.push(r);
                }
            }
            None => {
                for (i, node) in boxes.iter().enumerate() {
                    if node.parent().is_none() && !visited[i] {
                        visited[i] = true;
                        out.push(i);
                        if !establishes_bfc(boxes, html, i) {
                            stack.push(i);
                        }
                    }
                }
            }
        }
        while let Some(cur) = stack.pop() {
            let start = boxes[cur].children_start as usize;
            let end = start + boxes[cur].children_len as usize;
            for &raw_child in &child_pool[start..end] {
                let child = raw_child as usize;
                let c = &boxes[child];
                if c.parent() != Some(cur) || c.atomic || c.props.position.is_out_of_flow() {
                    continue;
                }
                if !visited[child] {
                    visited[child] = true;
                    out.push(child);
                    if !establishes_bfc(boxes, html, child) {
                        stack.push(child);
                    }
                }
            }
        }
    }
    out
}

fn scan_box_features(boxes: &[BoxNode]) -> (usize, bool, TreeFeatures) {
    let mut ghosts = 0usize;
    let mut floats = false;
    let mut features = TreeFeatures::default();
    for node in boxes {
        if node.follows_ghost != [false; 2] {
            ghosts += 1;
        }
        floats |= node.props.float;
        features.record_box(node, node.props.style.as_deref());
    }
    (ghosts, floats, features)
}

fn flatten_children(boxes: &mut [BoxNode], box_children: &[Vec<usize>]) -> Vec<u32> {
    let total: usize = box_children.iter().map(Vec::len).sum();
    let mut pool = Vec::with_capacity(total);
    for (node, list) in boxes.iter_mut().zip(box_children) {
        node.children_start = pool.len() as u32;
        node.children_len = list.len() as u32;
        pool.extend(list.iter().map(|&c| c as u32));
    }
    pool
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint_style::Paint;

    #[test]
    fn dom_rebuild_keeps_an_unchanged_branch_and_rejects_global_inputs() {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let mut runtime = verve::Runtime::new();
                let document = verve_dom::install(&mut runtime, verve_dom::Options::default())
                    .expect("install document");
                runtime
                    .eval(
                        r#"document.body.innerHTML = '<main><div>initial</div></main><aside></aside><article><canvas></canvas></article>';
                        const feed = document.querySelector('main');
                        const c = document.querySelector('canvas');
                        document.querySelector('aside').innerHTML =
                            '<p>static <i style="display:inline-block">atom</i></p>'.repeat(20)"#,
                    )
                    .unwrap();
                let mut engine = crate::LayoutEngine::new(Arc::new(crate::HeadlessMeasurer));
                let first = document.update();
                engine.update(&first.snapshot, &first.changes);
                for (step, script) in [
                    "c.getContext('2d').fillRect(0, 0, 10, 10)",
                    "c.getContext('2d').fillRect(1, 1, 8, 8)",
                    "document.documentElement.style.fontSize = '22px'",
                ].into_iter().enumerate() {
                    runtime.eval(script).unwrap();
                    runtime.eval("feed.appendChild(document.createElement('div'))").unwrap();
                    let mut update = document.update();
                    let (&canvas, frame) = update.snapshot.canvases.iter().next().expect("painted canvas");
                    // 模拟帧与 DOM 独立提交，不能靠变化名单碰巧命中画布。
                    update.changes.nodes.retain(|&id| id != canvas);
                    let stats = engine.update_geometry(&update.snapshot, &update.changes);
                    assert!(stats.full, "{stats:?}");
                    let tree = &engine.state.as_ref().unwrap().tree;
                    let picture = tree.boxes[tree.box_of(canvas).unwrap()].props.picture().unwrap();
                    assert_eq!(picture.kind, crate::replaced::ReplacedKind::Picture(
                        crate::images::canvas_key(canvas, frame.generation)
                    ));
                    if step < 2 {
                        assert!(tree.preserved_boxes >= 20, "{}", tree.preserved_boxes);
                    } else {
                        assert_eq!(tree.preserved_boxes, 0);
                    }
                    let mut fresh = crate::LayoutEngine::new(Arc::new(crate::HeadlessMeasurer));
                    fresh.update(&update.snapshot, &verve_dom::Changes::default());
                    for (id, rect) in fresh.rects() {
                        assert_eq!(engine.rect(id), Some(rect));
                        assert_eq!(engine.offset_box(id), fresh.offset_box(id));
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    #[test]
    fn box_node_and_props_stay_compact() {
        assert!(
            std::mem::size_of::<BoxNode>() <= 56,
            "BoxNode grew to {} bytes",
            std::mem::size_of::<BoxNode>()
        );
        assert!(
            std::mem::size_of::<Paint>() <= 32,
            "Paint grew to {} bytes",
            std::mem::size_of::<Paint>()
        );
        assert!(
            std::mem::size_of::<BoxProps>() <= 176,
            "BoxProps grew to {} bytes",
            std::mem::size_of::<BoxProps>()
        );
    }
}
