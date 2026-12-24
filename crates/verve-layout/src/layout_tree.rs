//! Thin Taffy tree implementation backed by dense vectors, content-shared `Arc<Style>`, compact
//! layout caching, and a deferred `calc()` expression pool so `calc(50% - 20px)`, `min()`, and
//! `clamp()` evaluate natively across block, flex, grid, and leaf layouts.

use std::rc::Rc;

use verve_dom::fxhash::FxHashMap;

use taffy::{
    AvailableSpace, BlockContext, BoxSizing, CacheTree, ClearState, CollapsibleMarginSet,
    CompactLength, CoreStyle, Dimension, Direction, Display, GridItemStyle, GridPlacement, Layout,
    LayoutBlockContainer, LayoutFlexboxContainer, LayoutGridContainer, LayoutInput, LayoutOutput,
    LayoutPartialTree, LengthPercentage, LengthPercentageAuto, Line, NodeId, Overflow, Point,
    Position, Rect, RequestedAxis, RunMode, Size, Style, TaffyError, TaffyResult,
    TraversePartialTree, TraverseTree, compute_block_layout, compute_cached_layout,
    compute_flexbox_layout, compute_grid_layout, compute_hidden_layout, compute_leaf_layout,
    compute_root_layout,
};

mod style_pool;

pub(crate) use style_pool::StylePool;

use crate::calc_expr::{CalcExpr, decode_calc_handle, encode_calc_handle};

/// Sentinel index for missing parent node in compact `u32` storage.
const NO_NODE: u32 = u32::MAX;

/// Number of per-node preliminary measurement cache slots used during a single layout pass.
const MEASURE_CACHE_SIZE: usize = 9;

/// `f32::INFINITY` bit pattern (encodes `None` / `MaxContent` in `CacheKey`).
const INFINITY_BITS: u32 = 0x7f80_0000;
/// `f32::NEG_INFINITY` bit pattern (encodes `MinContent` in `CacheKey`).
const NEG_INFINITY_BITS: u32 = 0xff80_0000;
/// Sign bit of a 32-bit float, reused to pack `RequestedAxis` into non-negative `parent_size`.
const SIGN_BIT: u32 = 1u32 << 31;
/// Mask removing the packed axis bit from a `parent_size` lane.
const NON_SIGN_MASK: u32 = !SIGN_BIT;

/// Bit flags stored on [`FinalCache`].
const CACHE_VALID: u8 = 1 << 0;
const CACHE_COLLAPSE_THROUGH: u8 = 1 << 1;
const CACHE_HAS_BASELINE_X: u8 = 1 << 2;
const CACHE_HAS_BASELINE_Y: u8 = 1 << 3;

/// Explicit grid placement override for table cells and captions.
///
/// Storing cell coordinates outside `taffy::Style` lets every cell in a table share the same
/// interned `Arc<Style>` instead of cloning a 552-byte style per row/column. `row == 0` means
/// no override (fall back to `style.grid_row` / `style.grid_column`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CellPlacement {
    pub row: u16,
    pub column: u16,
    pub row_span: u16,
    pub column_span: u16,
}

impl CellPlacement {
    pub(crate) const NONE: Self = Self {
        row: 0,
        column: 0,
        row_span: 0,
        column_span: 0,
    };

    #[inline]
    pub(crate) const fn is_set(self) -> bool {
        self.row != 0
    }
}

/// Compact 16-byte cache key matching Taffy's built-in `CacheKey` bit encoding.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CacheKey {
    kd_w: u32,
    kd_h: u32,
    parent_w: u32,
    parent_h: u32,
}

impl CacheKey {
    #[inline]
    fn from_input(input: &LayoutInput) -> Self {
        let (ax_w, ax_h) = match input.axis {
            RequestedAxis::Horizontal => (SIGN_BIT, 0),
            RequestedAxis::Vertical => (0, SIGN_BIT),
            RequestedAxis::Both => (SIGN_BIT, SIGN_BIT),
        };
        Self {
            kd_w: mixed_cache_key(input.known_dimensions.width, input.available_space.width),
            kd_h: mixed_cache_key(input.known_dimensions.height, input.available_space.height),
            parent_w: (option_cache_key(input.parent_size.width) & NON_SIGN_MASK) | ax_w,
            parent_h: (option_cache_key(input.parent_size.height) & NON_SIGN_MASK) | ax_h,
        }
    }

    #[inline]
    fn matches_measure(&self, other: &Self) -> bool {
        self.kd_w == other.kd_w
            && self.kd_h == other.kd_h
            && (self.parent_w & NON_SIGN_MASK) == (other.parent_w & NON_SIGN_MASK)
    }
}

#[inline]
fn option_cache_key(input: Option<f32>) -> u32 {
    input.map_or(INFINITY_BITS, f32::to_bits)
}

#[inline]
fn available_space_cache_key(input: AvailableSpace) -> u32 {
    match input {
        AvailableSpace::Definite(value) => (-value).to_bits(),
        AvailableSpace::MinContent => NEG_INFINITY_BITS,
        AvailableSpace::MaxContent => INFINITY_BITS,
    }
}

#[inline]
fn mixed_cache_key(kd: Option<f32>, avs: AvailableSpace) -> u32 {
    kd.map_or_else(|| available_space_cache_key(avs), f32::to_bits)
}

#[inline]
fn compute_measure_slot(
    known_dimensions: Size<Option<f32>>,
    available_space: Size<AvailableSpace>,
) -> usize {
    use AvailableSpace::{Definite, MaxContent, MinContent};

    let has_w = known_dimensions.width.is_some();
    let has_h = known_dimensions.height.is_some();
    if has_w && has_h {
        return 0;
    }
    if has_w {
        return 1 + usize::from(available_space.height == MinContent);
    }
    if has_h {
        return 3 + usize::from(available_space.width == MinContent);
    }
    match (available_space.width, available_space.height) {
        (MaxContent | Definite(_), MaxContent | Definite(_)) => 5,
        (MaxContent | Definite(_), MinContent) => 6,
        (MinContent, MaxContent | Definite(_)) => 7,
        (MinContent, MinContent) => 8,
    }
}

/// Persistent single-slot final layout cache (60 bytes, vs. 368 bytes for `taffy::Cache`).
///
/// Preliminary `ComputeSize` measurements are held in a transient map on [`LayoutView`] for the
/// duration of a single `compute_layout_with_measure` call and dropped immediately afterward.
#[derive(Clone, Copy)]
struct FinalCache {
    key: CacheKey,
    size: Size<f32>,
    content_size: Size<f32>,
    baseline_x: f32,
    baseline_y: f32,
    top_margin: CollapsibleMarginSet,
    bottom_margin: CollapsibleMarginSet,
    flags: u8,
}

impl FinalCache {
    const fn empty() -> Self {
        Self {
            key: CacheKey {
                kd_w: 0,
                kd_h: 0,
                parent_w: 0,
                parent_h: 0,
            },
            size: Size::ZERO,
            content_size: Size::ZERO,
            baseline_x: 0.0,
            baseline_y: 0.0,
            top_margin: CollapsibleMarginSet::ZERO,
            bottom_margin: CollapsibleMarginSet::ZERO,
            flags: 0,
        }
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        (self.flags & CACHE_VALID) == 0
    }

    #[inline]
    fn get(&self, key: CacheKey) -> Option<LayoutOutput> {
        if self.is_empty() || self.key != key {
            return None;
        }
        Some(LayoutOutput {
            size: self.size,
            content_size: self.content_size,
            first_baselines: Point {
                x: (self.flags & CACHE_HAS_BASELINE_X != 0).then_some(self.baseline_x),
                y: (self.flags & CACHE_HAS_BASELINE_Y != 0).then_some(self.baseline_y),
            },
            top_margin: self.top_margin,
            bottom_margin: self.bottom_margin,
            margins_can_collapse_through: (self.flags & CACHE_COLLAPSE_THROUGH) != 0,
        })
    }

    #[inline]
    fn store(&mut self, key: CacheKey, out: LayoutOutput) {
        let mut flags = CACHE_VALID;
        if out.margins_can_collapse_through {
            flags |= CACHE_COLLAPSE_THROUGH;
        }
        if let Some(x) = out.first_baselines.x {
            flags |= CACHE_HAS_BASELINE_X;
            self.baseline_x = x;
        }
        if let Some(y) = out.first_baselines.y {
            flags |= CACHE_HAS_BASELINE_Y;
            self.baseline_y = y;
        }
        self.key = key;
        self.size = out.size;
        self.content_size = out.content_size;
        self.top_margin = out.top_margin;
        self.bottom_margin = out.bottom_margin;
        self.flags = flags;
    }

    #[inline]
    fn clear(&mut self) -> ClearState {
        if self.is_empty() {
            ClearState::AlreadyEmpty
        } else {
            self.flags = 0;
            ClearState::Cleared
        }
    }
}

#[derive(Clone, Copy)]
struct MeasureEntry {
    key: CacheKey,
    size: Size<f32>,
}

/// Compact per-node preliminary measure cache (32 bytes vs. 252 bytes for an inline 9-slot array).
/// Most nodes are measured in only 1 slot during a layout pass; additional slots spill to a boxed
/// 9-slot table on demand.
enum MeasureSlots {
    One(u8, MeasureEntry),
    Many(Box<[Option<MeasureEntry>; MEASURE_CACHE_SIZE]>),
}

impl MeasureSlots {
    #[inline]
    fn get(&self, key: &CacheKey) -> Option<Size<f32>> {
        match self {
            Self::One(_, entry) => entry.key.matches_measure(key).then_some(entry.size),
            Self::Many(slots) => {
                for entry in slots.iter().flatten() {
                    if entry.key.matches_measure(key) {
                        return Some(entry.size);
                    }
                }
                None
            }
        }
    }

    #[inline]
    fn insert(&mut self, slot: usize, entry: MeasureEntry) {
        let slot_u8 = slot as u8;
        match self {
            Self::One(existing_slot, existing_entry) => {
                if *existing_slot == slot_u8 {
                    *existing_entry = entry;
                } else {
                    let mut table = Box::new([None; MEASURE_CACHE_SIZE]);
                    table[*existing_slot as usize] = Some(*existing_entry);
                    table[slot] = Some(entry);
                    *self = Self::Many(table);
                }
            }
            Self::Many(slots) => {
                slots[slot] = Some(entry);
            }
        }
    }
}

/// Layout storage for a single node in [`LayoutTree`].
struct NodeData {
    style: Rc<Style>,
    layout: Layout,
    cache: FinalCache,
    children_start: u32,
    children_len: u32,
    cell: CellPlacement,
}

impl NodeData {
    fn new(style: Rc<Style>) -> Self {
        Self {
            style,
            layout: Layout::new(),
            cache: FinalCache::empty(),
            children_start: 0,
            children_len: 0,
            cell: CellPlacement::NONE,
        }
    }
}

/// Grid item style adapter that overrides `grid_row`/`grid_column` for table cells without
/// cloning the shared `taffy::Style`.
struct GridChildStyle<'a> {
    style: &'a Style,
    cell: CellPlacement,
}

impl CoreStyle for GridChildStyle<'_> {
    type CustomIdent = String;

    #[inline(always)]
    fn box_generation_mode(&self) -> taffy::BoxGenerationMode {
        self.style.box_generation_mode()
    }
    #[inline(always)]
    fn is_block(&self) -> bool {
        self.style.is_block()
    }
    #[inline(always)]
    fn is_compressible_replaced(&self) -> bool {
        self.style.is_compressible_replaced()
    }
    #[inline(always)]
    fn box_sizing(&self) -> BoxSizing {
        self.style.box_sizing()
    }
    #[inline(always)]
    fn direction(&self) -> Direction {
        self.style.direction()
    }
    #[inline(always)]
    fn overflow(&self) -> Point<Overflow> {
        self.style.overflow()
    }
    #[inline(always)]
    fn scrollbar_width(&self) -> f32 {
        self.style.scrollbar_width()
    }
    #[inline(always)]
    fn position(&self) -> Position {
        self.style.position()
    }
    #[inline(always)]
    fn inset(&self) -> Rect<LengthPercentageAuto> {
        self.style.inset()
    }
    #[inline(always)]
    fn size(&self) -> Size<Dimension> {
        self.style.size()
    }
    #[inline(always)]
    fn min_size(&self) -> Size<Dimension> {
        self.style.min_size()
    }
    #[inline(always)]
    fn max_size(&self) -> Size<Dimension> {
        self.style.max_size()
    }
    #[inline(always)]
    fn aspect_ratio(&self) -> Option<f32> {
        self.style.aspect_ratio()
    }
    #[inline(always)]
    fn margin(&self) -> Rect<LengthPercentageAuto> {
        self.style.margin()
    }
    #[inline(always)]
    fn padding(&self) -> Rect<LengthPercentage> {
        self.style.padding()
    }
    #[inline(always)]
    fn border(&self) -> Rect<LengthPercentage> {
        self.style.border()
    }
}

impl GridItemStyle for GridChildStyle<'_> {
    #[inline(always)]
    fn grid_row(&self) -> Line<GridPlacement<Self::CustomIdent>> {
        if self.cell.is_set() {
            Line {
                start: taffy::style_helpers::line(i16::try_from(self.cell.row).unwrap_or(1)),
                end: taffy::style_helpers::span(self.cell.row_span),
            }
        } else {
            self.style.grid_row.clone()
        }
    }

    #[inline(always)]
    fn grid_column(&self) -> Line<GridPlacement<Self::CustomIdent>> {
        if self.cell.is_set() {
            Line {
                start: taffy::style_helpers::line(i16::try_from(self.cell.column).unwrap_or(1)),
                end: taffy::style_helpers::span(self.cell.column_span),
            }
        } else {
            self.style.grid_column.clone()
        }
    }

    #[inline(always)]
    fn align_self(&self) -> Option<taffy::AlignSelf> {
        self.style.align_self
    }

    #[inline(always)]
    fn justify_self(&self) -> Option<taffy::AlignSelf> {
        self.style.justify_self
    }
}

/// Iterator over a node's child [`NodeId`]s backed by the flat `child_pool`.
pub(crate) struct ChildIter<'a>(std::slice::Iter<'a, u32>);

impl Iterator for ChildIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|&idx| NodeId::from(idx as usize))
    }
}

/// Dense Taffy layout tree with shared `Arc<Style>`, flat child storage, compact layout cache,
/// and a per-tree `calc()` expression pool.
pub(crate) struct LayoutTree<NodeContext = ()> {
    nodes: Vec<NodeData>,
    child_pool: Vec<u32>,
    parents: Vec<u32>,
    /// Boxed: most nodes have none, and an inline formatting context is a few hundred bytes.
    contexts: Vec<Option<Box<NodeContext>>>,
    calcs: Vec<CalcExpr>,
    /// Recycled node indices released by incremental subtree replacements.
    free_list: Vec<u32>,
    /// Count of dead entries left in `child_pool` after child-list replacements and node frees.
    dead_child_slots: usize,
}

impl<NodeContext> LayoutTree<NodeContext> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            child_pool: Vec::with_capacity(capacity),
            parents: Vec::with_capacity(capacity),
            contexts: Vec::with_capacity(capacity),
            calcs: Vec::new(),
            free_list: Vec::new(),
            dead_child_slots: 0,
        }
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.nodes.shrink_to_fit();
        self.child_pool.shrink_to_fit();
        self.parents.shrink_to_fit();
        self.contexts.shrink_to_fit();
        self.calcs.shrink_to_fit();
        self.free_list.shrink_to_fit();
    }

    pub(crate) fn new_leaf(&mut self, style: Rc<Style>) -> TaffyResult<NodeId> {
        Ok(self.push_node(style, None))
    }

    pub(crate) fn new_leaf_with_context(
        &mut self,
        style: Rc<Style>,
        context: NodeContext,
    ) -> TaffyResult<NodeId> {
        Ok(self.push_node(style, Some(context)))
    }

    pub(crate) fn new_with_children(
        &mut self,
        style: Rc<Style>,
        children: &[NodeId],
    ) -> TaffyResult<NodeId> {
        for &child in children {
            if usize::from(child) >= self.nodes.len() {
                return Err(TaffyError::InvalidChildNode(child));
            }
        }
        let id = self.push_node(style, None);
        let idx = usize::from(id);
        let parent_u32 = idx as u32;
        let start = self.child_pool.len() as u32;
        for &child in children {
            let child_idx = usize::from(child);
            self.parents[child_idx] = parent_u32;
            self.child_pool.push(child_idx as u32);
        }
        self.nodes[idx].children_start = start;
        self.nodes[idx].children_len = children.len() as u32;
        Ok(id)
    }

    fn push_node(&mut self, style: Rc<Style>, context: Option<NodeContext>) -> NodeId {
        if let Some(free_idx) = self.free_list.pop() {
            let idx = free_idx as usize;
            self.nodes[idx] = NodeData::new(style);
            self.parents[idx] = NO_NODE;
            self.contexts[idx] = context.map(Box::new);
            return NodeId::from(idx);
        }
        let idx = self.nodes.len();
        self.nodes.push(NodeData::new(style));
        self.parents.push(NO_NODE);
        self.contexts.push(context.map(Box::new));
        NodeId::from(idx)
    }

    /// Releases a detached node slot back to `free_list` so repeated subtree rebuilds reuse
    /// storage without growing `nodes` or invalidating sibling `NodeId`s.
    pub(crate) fn free_node(&mut self, node: NodeId) {
        let idx = usize::from(node);
        if idx >= self.nodes.len() {
            return;
        }
        let start = self.nodes[idx].children_start as usize;
        let len = self.nodes[idx].children_len as usize;
        for i in start..start + len {
            let child = self.child_pool[i] as usize;
            if child < self.parents.len() && self.parents[child] == idx as u32 {
                self.parents[child] = NO_NODE;
            }
        }
        self.dead_child_slots += len;
        self.nodes[idx].children_start = 0;
        self.nodes[idx].children_len = 0;
        self.nodes[idx].cache.clear();
        self.nodes[idx].cell = CellPlacement::NONE;
        self.parents[idx] = NO_NODE;
        self.contexts[idx] = None;
        self.free_list.push(idx as u32);
    }

    /// Compacts `child_pool` when dead child slices exceed half of a sizable pool.
    pub(crate) fn compact_child_pool_if_needed(&mut self) {
        if self.child_pool.len() <= 4096 || self.dead_child_slots * 2 <= self.child_pool.len() {
            return;
        }
        let live: usize = self.nodes.iter().map(|n| n.children_len as usize).sum();
        let mut next = Vec::with_capacity(live);
        for node in &mut self.nodes {
            let len = node.children_len as usize;
            if len == 0 {
                node.children_start = 0;
                continue;
            }
            let start = node.children_start as usize;
            let new_start = next.len() as u32;
            next.extend_from_slice(&self.child_pool[start..start + len]);
            node.children_start = new_start;
        }
        self.child_pool = next;
        self.dead_child_slots = 0;
    }

    #[inline]
    pub(crate) fn set_cell(&mut self, node: NodeId, cell: CellPlacement) {
        if let Some(data) = self.nodes.get_mut(usize::from(node)) {
            data.cell = cell;
        }
    }

    #[inline]
    pub(crate) fn set_layout_location(&mut self, node: NodeId, location: Point<f32>) {
        if let Some(data) = self.nodes.get_mut(usize::from(node)) {
            data.layout.location = location;
        }
    }

    pub(crate) fn set_children(&mut self, parent: NodeId, children: &[NodeId]) -> TaffyResult<()> {
        let parent_idx = self.valid_index(parent, TaffyError::InvalidParentNode)?;
        let parent_u32 = parent_idx as u32;
        for &child in children {
            if usize::from(child) >= self.nodes.len() {
                return Err(TaffyError::InvalidChildNode(child));
            }
        }
        let old_start = self.nodes[parent_idx].children_start as usize;
        let old_len = self.nodes[parent_idx].children_len as usize;
        for i in old_start..old_start + old_len {
            let old_child = self.child_pool[i] as usize;
            self.parents[old_child] = NO_NODE;
        }
        for &child in children {
            let child_idx = usize::from(child);
            let prev_parent = self.parents[child_idx];
            if prev_parent != NO_NODE && prev_parent != parent_u32 {
                self.remove_child_from(prev_parent as usize, child_idx as u32);
                let _ = self.mark_dirty(NodeId::from(prev_parent as usize));
            }
            self.parents[child_idx] = parent_u32;
        }
        if children.len() <= old_len {
            for (offset, &child) in children.iter().enumerate() {
                self.child_pool[old_start + offset] = usize::from(child) as u32;
            }
            self.dead_child_slots += old_len - children.len();
            self.nodes[parent_idx].children_len = children.len() as u32;
        } else {
            self.dead_child_slots += old_len;
            let new_start = self.child_pool.len() as u32;
            self.child_pool
                .extend(children.iter().map(|&c| usize::from(c) as u32));
            self.nodes[parent_idx].children_start = new_start;
            self.nodes[parent_idx].children_len = children.len() as u32;
        }
        self.mark_dirty(parent)
    }

    fn remove_child_from(&mut self, parent_idx: usize, target: u32) {
        let start = self.nodes[parent_idx].children_start as usize;
        let len = self.nodes[parent_idx].children_len as usize;
        let slice = &mut self.child_pool[start..start + len];
        let mut write = 0;
        for read in 0..len {
            if slice[read] != target {
                slice[write] = slice[read];
                write += 1;
            }
        }
        self.nodes[parent_idx].children_len = write as u32;
    }

    pub(crate) fn children(&self, parent: NodeId) -> TaffyResult<Vec<NodeId>> {
        let idx = self.valid_index(parent, TaffyError::InvalidParentNode)?;
        Ok(self
            .child_slice(idx)
            .iter()
            .map(|&c| NodeId::from(c as usize))
            .collect())
    }

    #[inline]
    fn child_slice(&self, idx: usize) -> &[u32] {
        let data = &self.nodes[idx];
        let start = data.children_start as usize;
        let len = data.children_len as usize;
        &self.child_pool[start..start + len]
    }

    #[inline]
    pub(crate) fn style(&self, node: NodeId) -> TaffyResult<&Style> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        Ok(&self.nodes[idx].style)
    }

    #[inline]
    pub(crate) fn style_rc(&self, node: NodeId) -> TaffyResult<&Rc<Style>> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        Ok(&self.nodes[idx].style)
    }

    #[inline]
    pub(crate) fn set_style(&mut self, node: NodeId, style: Style) -> TaffyResult<()> {
        self.set_style_rc(node, Rc::new(style))
    }

    #[inline]
    pub(crate) fn set_style_rc(&mut self, node: NodeId, style: Rc<Style>) -> TaffyResult<()> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        self.nodes[idx].style = style;
        self.mark_dirty(node)
    }

    #[inline]
    pub(crate) fn layout(&self, node: NodeId) -> TaffyResult<&Layout> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        Ok(&self.nodes[idx].layout)
    }

    #[inline]
    pub(crate) fn get_node_context(&self, node: NodeId) -> Option<&NodeContext> {
        self.contexts.get(usize::from(node))?.as_deref()
    }

    #[inline]
    pub(crate) fn get_node_context_mut(&mut self, node: NodeId) -> Option<&mut NodeContext> {
        self.contexts.get_mut(usize::from(node))?.as_deref_mut()
    }

    #[inline]
    pub(crate) fn set_node_context(
        &mut self,
        node: NodeId,
        context: Option<NodeContext>,
    ) -> TaffyResult<()> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        self.contexts[idx] = context.map(Box::new);
        self.mark_dirty(node)
    }

    pub(crate) fn mark_dirty(&mut self, node: NodeId) -> TaffyResult<()> {
        let mut cur = self.valid_index(node, TaffyError::InvalidInputNode)? as u32;
        while cur != NO_NODE {
            let idx = cur as usize;
            match self.nodes[idx].cache.clear() {
                ClearState::AlreadyEmpty => break,
                ClearState::Cleared => cur = self.parents[idx],
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn dirty(&self, node: NodeId) -> TaffyResult<bool> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        Ok(self.nodes[idx].cache.is_empty())
    }

    pub(crate) fn compute_layout_with_measure<MeasureFunction>(
        &mut self,
        node_id: NodeId,
        available_space: Size<AvailableSpace>,
        measure_function: MeasureFunction,
    ) -> TaffyResult<()>
    where
        MeasureFunction: FnMut(
            Size<Option<f32>>,
            Size<AvailableSpace>,
            NodeId,
            Option<&mut NodeContext>,
            &Style,
        ) -> Size<f32>,
    {
        let _ = self.valid_index(node_id, TaffyError::InvalidInputNode)?;
        let mut view = LayoutView {
            tree: self,
            measure_function,
            measures: FxHashMap::default(),
        };
        compute_root_layout(&mut view, node_id, available_space);
        Ok(())
    }

    /// Registers `expr` into this tree's calc pool (deduplicating small pools so repeated
    /// restyles reuse handles instead of growing unboundedly).
    pub(crate) fn add_calc(&mut self, expr: CalcExpr) -> *const () {
        if self.calcs.len() <= 256
            && let Some(idx) = self.calcs.iter().position(|existing| existing == &expr)
        {
            return encode_calc_handle(idx);
        }
        let idx = self.calcs.len();
        self.calcs.push(expr);
        encode_calc_handle(idx)
    }

    /// Evaluates a calc handle stored in this tree against `basis`.
    #[inline]
    pub(crate) fn resolve_calc(&self, val: *const (), basis: f32) -> f32 {
        resolve_calc_in(&self.calcs, val, basis)
    }

    /// Resolves any definite [`CompactLength`] (`LENGTH_TAG`, `PERCENT_TAG`, or `calc()`) against
    /// `basis`, returning `None` for `auto` or intrinsic track keywords.
    #[inline]
    pub(crate) fn resolve_compact(&self, raw: CompactLength, basis: f32) -> Option<f32> {
        if raw.is_calc() {
            Some(self.resolve_calc(raw.calc_value(), basis))
        } else if raw.tag() == CompactLength::LENGTH_TAG {
            Some(raw.value())
        } else if raw.tag() == CompactLength::PERCENT_TAG {
            Some(raw.value() * basis)
        } else {
            None
        }
    }

    /// Resolves only basis-dependent [`CompactLength`] values (`PERCENT_TAG` and `calc()`),
    /// leaving pixel lengths and `auto` untouched.
    #[inline]
    pub(crate) fn resolve_relative_compact(&self, raw: CompactLength, basis: f32) -> Option<f32> {
        if raw.is_calc() {
            Some(self.resolve_calc(raw.calc_value(), basis))
        } else if raw.tag() == CompactLength::PERCENT_TAG {
            Some(raw.value() * basis)
        } else {
            None
        }
    }

    /// Materializes a shared `Rc<Style>` into `pool`, taking the fast pointer path when no
    /// box-local calc remapping is needed.
    pub(crate) fn materialize_style_rc_pooled(
        &mut self,
        style: &Rc<Style>,
        local_calcs: &[CalcExpr],
        pool: &mut StylePool,
    ) -> Rc<Style> {
        if local_calcs.is_empty() {
            return pool.intern_rc(Rc::clone(style));
        }
        let mut out = (**style).clone();
        self.remap_local_calcs(&mut out, local_calcs);
        pool.intern_owned(out)
    }

    /// Materializes a shared `Rc<Style>`, returning a cheap `Rc::clone` when `local_calcs` is
    /// empty.
    pub(crate) fn materialize_style_rc(
        &mut self,
        style: &Rc<Style>,
        local_calcs: &[CalcExpr],
    ) -> Rc<Style> {
        if local_calcs.is_empty() {
            return Rc::clone(style);
        }
        let mut out = (**style).clone();
        self.remap_local_calcs(&mut out, local_calcs);
        Rc::new(out)
    }

    fn remap_local_calcs(&mut self, out: &mut Style, local_calcs: &[CalcExpr]) {
        let mapped: Vec<*const ()> = local_calcs
            .iter()
            .map(|expr| self.add_calc(expr.clone()))
            .collect();
        remap_style_calcs(out, &mapped);
    }

    #[inline]
    fn valid_index(&self, node: NodeId, err: fn(NodeId) -> TaffyError) -> TaffyResult<usize> {
        let idx = usize::from(node);
        if idx < self.nodes.len() {
            Ok(idx)
        } else {
            Err(err(node))
        }
    }
}

#[inline]
fn resolve_calc_in(calcs: &[CalcExpr], val: *const (), basis: f32) -> f32 {
    decode_calc_handle(val)
        .and_then(|idx| calcs.get(idx))
        .map_or(0., |expr| expr.eval(basis))
}

fn remap_dim(val: &mut Dimension, mapped: &[*const ()]) {
    let raw = val.into_raw();
    if raw.is_calc()
        && let Some(idx) = decode_calc_handle(raw.calc_value())
        && let Some(&ptr) = mapped.get(idx)
    {
        *val = Dimension::calc(ptr);
    }
}

fn remap_lp(val: &mut LengthPercentage, mapped: &[*const ()]) {
    let raw = val.into_raw();
    if raw.is_calc()
        && let Some(idx) = decode_calc_handle(raw.calc_value())
        && let Some(&ptr) = mapped.get(idx)
    {
        *val = LengthPercentage::calc(ptr);
    }
}

fn remap_lpa(val: &mut LengthPercentageAuto, mapped: &[*const ()]) {
    let raw = val.into_raw();
    if raw.is_calc()
        && let Some(idx) = decode_calc_handle(raw.calc_value())
        && let Some(&ptr) = mapped.get(idx)
    {
        *val = LengthPercentageAuto::calc(ptr);
    }
}

fn remap_style_calcs(style: &mut Style, mapped: &[*const ()]) {
    remap_dim(&mut style.size.width, mapped);
    remap_dim(&mut style.size.height, mapped);
    remap_dim(&mut style.min_size.width, mapped);
    remap_dim(&mut style.min_size.height, mapped);
    remap_dim(&mut style.max_size.width, mapped);
    remap_dim(&mut style.max_size.height, mapped);
    remap_dim(&mut style.flex_basis, mapped);
    for side in [
        &mut style.inset.left,
        &mut style.inset.right,
        &mut style.inset.top,
        &mut style.inset.bottom,
        &mut style.margin.left,
        &mut style.margin.right,
        &mut style.margin.top,
        &mut style.margin.bottom,
    ] {
        remap_lpa(side, mapped);
    }
    for side in [
        &mut style.padding.left,
        &mut style.padding.right,
        &mut style.padding.top,
        &mut style.padding.bottom,
        &mut style.gap.width,
        &mut style.gap.height,
    ] {
        remap_lp(side, mapped);
    }
}

struct LayoutView<'t, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    tree: &'t mut LayoutTree<NodeContext>,
    measure_function: MeasureFunction,
    measures: FxHashMap<u32, MeasureSlots>,
}

impl<NodeContext, MeasureFunction> LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    fn compute_child(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        if inputs.run_mode == RunMode::PerformHiddenLayout {
            return compute_hidden_layout(self, node_id);
        }
        compute_cached_layout(self, node_id, inputs, |view, node_id, inputs| {
            let idx = usize::from(node_id);
            let display_mode = view.tree.nodes[idx].style.display;
            let has_children = view.tree.nodes[idx].children_len != 0;
            match (display_mode, has_children) {
                (Display::None, _) => compute_hidden_layout(view, node_id),
                (Display::Block, true) => compute_block_layout(view, node_id, inputs, block_ctx),
                (Display::FlowRoot, true) => compute_block_layout(view, node_id, inputs, None),
                (Display::Flex, true) => compute_flexbox_layout(view, node_id, inputs),
                (Display::Grid, true) => compute_grid_layout(view, node_id, inputs),
                (_, false) => {
                    let style = &*view.tree.nodes[idx].style;
                    let calcs = &view.tree.calcs;
                    let context = view.tree.contexts[idx].as_deref_mut();
                    let measure = |known, available| {
                        (view.measure_function)(known, available, node_id, context, style)
                    };
                    compute_leaf_layout(
                        inputs,
                        style,
                        |val, basis| resolve_calc_in(calcs, val, basis),
                        measure,
                    )
                }
            }
        })
    }
}

impl<NodeContext, MeasureFunction> TraversePartialTree
    for LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    type ChildIter<'a>
        = ChildIter<'a>
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, parent_node_id: NodeId) -> Self::ChildIter<'_> {
        ChildIter(self.tree.child_slice(usize::from(parent_node_id)).iter())
    }

    #[inline(always)]
    fn child_count(&self, parent_node_id: NodeId) -> usize {
        self.tree.nodes[usize::from(parent_node_id)].children_len as usize
    }

    #[inline(always)]
    fn get_child_id(&self, parent_node_id: NodeId, child_index: usize) -> NodeId {
        let child = self.tree.child_slice(usize::from(parent_node_id))[child_index];
        NodeId::from(child as usize)
    }
}

impl<NodeContext, MeasureFunction> TraverseTree for LayoutView<'_, NodeContext, MeasureFunction> where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>
{
}

impl<NodeContext, MeasureFunction> CacheTree for LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    #[inline(always)]
    fn cache_get(&self, node_id: NodeId, input: &LayoutInput) -> Option<LayoutOutput> {
        let key = CacheKey::from_input(input);
        match input.run_mode {
            RunMode::PerformLayout => self.tree.nodes[usize::from(node_id)].cache.get(key),
            RunMode::ComputeSize => {
                let idx = usize::from(node_id) as u32;
                let size = self.measures.get(&idx)?.get(&key)?;
                Some(LayoutOutput::from_outer_size(size))
            }
            RunMode::PerformHiddenLayout => None,
        }
    }

    #[inline(always)]
    fn cache_store(&mut self, node_id: NodeId, input: &LayoutInput, layout_output: LayoutOutput) {
        let key = CacheKey::from_input(input);
        match input.run_mode {
            RunMode::PerformLayout => {
                self.tree.nodes[usize::from(node_id)]
                    .cache
                    .store(key, layout_output);
            }
            RunMode::ComputeSize => {
                let idx = usize::from(node_id) as u32;
                let slot = compute_measure_slot(input.known_dimensions, input.available_space);
                let entry = MeasureEntry {
                    key,
                    size: layout_output.size,
                };
                match self.measures.get_mut(&idx) {
                    Some(slots) => slots.insert(slot, entry),
                    None => {
                        self.measures
                            .insert(idx, MeasureSlots::One(slot as u8, entry));
                    }
                }
            }
            RunMode::PerformHiddenLayout => {}
        }
    }

    #[inline(always)]
    fn cache_clear(&mut self, node_id: NodeId) {
        let idx = usize::from(node_id);
        self.tree.nodes[idx].cache.clear();
        self.measures.remove(&(idx as u32));
    }
}

impl<NodeContext, MeasureFunction> LayoutPartialTree
    for LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    type CoreContainerStyle<'a>
        = &'a Style
    where
        Self: 'a;

    type CustomIdent = String;

    #[inline(always)]
    fn get_core_container_style(&self, node_id: NodeId) -> Self::CoreContainerStyle<'_> {
        &self.tree.nodes[usize::from(node_id)].style
    }

    #[inline(always)]
    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.tree.nodes[usize::from(node_id)].layout = *layout;
    }

    #[inline(always)]
    fn resolve_calc_value(&self, val: *const (), basis: f32) -> f32 {
        self.tree.resolve_calc(val, basis)
    }

    #[inline(always)]
    fn compute_child_layout(&mut self, node_id: NodeId, inputs: LayoutInput) -> LayoutOutput {
        self.compute_child(node_id, inputs, None)
    }
}

impl<NodeContext, MeasureFunction> LayoutBlockContainer
    for LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    type BlockContainerStyle<'a>
        = &'a Style
    where
        Self: 'a;
    type BlockItemStyle<'a>
        = &'a Style
    where
        Self: 'a;

    #[inline(always)]
    fn get_block_container_style(&self, node_id: NodeId) -> Self::BlockContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    #[inline(always)]
    fn get_block_child_style(&self, child_node_id: NodeId) -> Self::BlockItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }

    #[inline(always)]
    fn compute_block_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        self.compute_child(node_id, inputs, block_ctx)
    }
}

impl<NodeContext, MeasureFunction> LayoutFlexboxContainer
    for LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    type FlexboxContainerStyle<'a>
        = &'a Style
    where
        Self: 'a;
    type FlexboxItemStyle<'a>
        = &'a Style
    where
        Self: 'a;

    #[inline(always)]
    fn get_flexbox_container_style(&self, node_id: NodeId) -> Self::FlexboxContainerStyle<'_> {
        &self.tree.nodes[usize::from(node_id)].style
    }

    #[inline(always)]
    fn get_flexbox_child_style(&self, child_node_id: NodeId) -> Self::FlexboxItemStyle<'_> {
        &self.tree.nodes[usize::from(child_node_id)].style
    }
}

impl<NodeContext, MeasureFunction> LayoutGridContainer
    for LayoutView<'_, NodeContext, MeasureFunction>
where
    MeasureFunction: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
    ) -> Size<f32>,
{
    type GridContainerStyle<'a>
        = &'a Style
    where
        Self: 'a;
    type GridItemStyle<'a>
        = GridChildStyle<'a>
    where
        Self: 'a;

    #[inline(always)]
    fn get_grid_container_style(&self, node_id: NodeId) -> Self::GridContainerStyle<'_> {
        &self.tree.nodes[usize::from(node_id)].style
    }

    #[inline(always)]
    fn get_grid_child_style(&self, child_node_id: NodeId) -> Self::GridItemStyle<'_> {
        let data = &self.tree.nodes[usize::from(child_node_id)];
        GridChildStyle {
            style: &data.style,
            cell: data.cell,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_data_size_stays_compact() {
        assert!(
            std::mem::size_of::<NodeData>() <= 176,
            "NodeData grew to {} bytes",
            std::mem::size_of::<NodeData>()
        );
    }

    #[test]
    fn style_pool_deduplicates_identical_styles() {
        let mut pool = StylePool::default();
        let a = pool.intern_ref(&Style::default());
        let b = pool.intern_ref(&Style::default());
        assert!(Rc::ptr_eq(&a, &b));

        let other = Style {
            display: Display::Block,
            ..Style::default()
        };
        let c = pool.intern_ref(&other);
        assert!(!Rc::ptr_eq(&a, &c));
        let d = pool.intern_rc(Rc::new(other));
        assert!(Rc::ptr_eq(&c, &d));
    }

    #[test]
    fn style_pool_resists_aba_address_reuse_across_temporary_rcs() {
        let mut pool = StylePool::default();
        let abs_style = Style {
            display: Display::Block,
            position: Position::Absolute,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::auto(),
            },
            ..Style::default()
        };
        let info_style = Style {
            display: Display::Block,
            position: Position::Relative,
            margin: Rect {
                left: LengthPercentageAuto::length(10.0),
                right: LengthPercentageAuto::length(0.0),
                top: LengthPercentageAuto::length(0.0),
                bottom: LengthPercentageAuto::length(0.0),
            },
            ..Style::default()
        };

        // 预先将 `abs_style` 放入池中作为 canonical，随后反复用临时 `Rc` 命中它再立即释放，
        // 迫使分配器把刚释放的 `RcBox` 地址复用于随后分配的 `info_style`。
        let abs_canonical = pool.intern_owned(abs_style.clone());
        for _ in 0..64 {
            let dup = Rc::new(abs_style.clone());
            let dup_hold = Rc::clone(&dup);
            let got = pool.intern_rc(dup);
            assert!(Rc::ptr_eq(&got, &abs_canonical));
            drop(dup_hold);

            let distinct = Rc::new(info_style.clone());
            let distinct_got = pool.intern_rc(distinct);
            assert_eq!(distinct_got.as_ref(), &info_style);
            assert_ne!(distinct_got.position, Position::Absolute);

            let owned_got = pool.intern_owned(info_style.clone());
            assert_eq!(owned_got.as_ref(), &info_style);
            assert!(Rc::ptr_eq(&distinct_got, &owned_got));
        }
    }

    #[test]
    fn materialize_style_rc_pooled_with_local_calcs_never_aliases_distinct_styles() {
        let mut tree: LayoutTree<()> = LayoutTree::with_capacity(64);
        let mut pool = StylePool::default();
        let calc_a = vec![
            CalcExpr::Linear {
                px: -10.0,
                share: 1.0,
            }
            .non_negative(),
        ];
        let calc_b = vec![
            CalcExpr::Linear {
                px: -151.0,
                share: 1.0,
            }
            .non_negative(),
        ];
        let style_a = Rc::new(Style {
            display: Display::Block,
            position: Position::Absolute,
            size: Size {
                width: Dimension::calc(encode_calc_handle(0)),
                height: Dimension::auto(),
            },
            ..Style::default()
        });
        let style_b = Rc::new(Style {
            display: Display::Block,
            position: Position::Relative,
            size: Size {
                width: Dimension::calc(encode_calc_handle(0)),
                height: Dimension::auto(),
            },
            margin: Rect {
                left: LengthPercentageAuto::length(10.0),
                right: LengthPercentageAuto::length(0.0),
                top: LengthPercentageAuto::length(0.0),
                bottom: LengthPercentageAuto::length(0.0),
            },
            ..Style::default()
        });

        let canon_a = tree.materialize_style_rc_pooled(&style_a, &calc_a, &mut pool);
        let canon_b = tree.materialize_style_rc_pooled(&style_b, &calc_b, &mut pool);
        assert_ne!(canon_a.as_ref(), canon_b.as_ref());
        for _ in 0..64 {
            let got_a = tree.materialize_style_rc_pooled(&style_a, &calc_a, &mut pool);
            let got_b = tree.materialize_style_rc_pooled(&style_b, &calc_b, &mut pool);
            assert!(Rc::ptr_eq(&got_a, &canon_a));
            assert!(Rc::ptr_eq(&got_b, &canon_b));
            assert_eq!(got_b.position, Position::Relative);
            assert_eq!(got_b.margin.left, LengthPercentageAuto::length(10.0));
        }
    }

    #[test]
    fn grid_track_distribution_terminates_on_f32_ulp_rounding() {
        // Reproduces the exact Hacker News comment table f32 pair where `a + (b - a) < b`
        // (47.76185 + (218.84532 - 47.76185) < 218.84532), which trapped upstream taffy 0.13.0
        // in an infinite loop inside `distribute_space_up_to_limits`.
        let mut tree: LayoutTree<(f32, f32)> = LayoutTree::with_capacity(4);
        let leaf_style = Rc::new(Style {
            display: Display::Block,
            ..Style::default()
        });
        let c0 = tree
            .new_leaf_with_context(Rc::clone(&leaf_style), (42.0, 42.0))
            .expect("c0");
        let c1 = tree
            .new_leaf_with_context(Rc::clone(&leaf_style), (16.0, 16.0))
            .expect("c1");
        let c2 = tree
            .new_leaf_with_context(leaf_style, (47.76185_f32, 218.84532_f32))
            .expect("c2");
        let grid_style = Rc::new(Style {
            display: Display::Grid,
            grid_template_columns: vec![
                taffy::GridTemplateComponent::Single(taffy::style_helpers::minmax(
                    taffy::style_helpers::min_content(),
                    taffy::style_helpers::max_content(),
                )),
                taffy::GridTemplateComponent::Single(taffy::style_helpers::minmax(
                    taffy::style_helpers::min_content(),
                    taffy::style_helpers::max_content(),
                )),
                taffy::GridTemplateComponent::Single(taffy::style_helpers::auto()),
            ],
            ..Style::default()
        });
        let grid = tree
            .new_with_children(grid_style, &[c0, c1, c2])
            .expect("grid");
        tree.compute_layout_with_measure(
            grid,
            Size {
                width: AvailableSpace::Definite(468.11584),
                height: AvailableSpace::MaxContent,
            },
            |known, available, _, ctx, _| {
                let (min_w, max_w) = ctx.copied().unwrap_or((0., 0.));
                let width = known.width.unwrap_or(match available.width {
                    AvailableSpace::MinContent => min_w,
                    AvailableSpace::MaxContent => max_w,
                    AvailableSpace::Definite(w) => w.min(max_w).max(min_w),
                });
                Size {
                    width,
                    height: known.height.unwrap_or(18.0),
                }
            },
        )
        .expect("grid layout must terminate");
        let layout = tree.layout(grid).expect("grid layout");
        assert!(layout.size.width > 200.0);
    }

    #[test]
    fn free_node_reuses_slots_without_growing_table() {
        let mut tree: LayoutTree<()> = LayoutTree::with_capacity(8);
        let style = Rc::new(Style::default());
        let parent = tree.new_leaf(Rc::clone(&style)).expect("parent");
        let kept = tree.new_leaf(Rc::clone(&style)).expect("kept");
        let mut batch = Vec::new();
        for _ in 0..8 {
            batch.push(tree.new_leaf(Rc::clone(&style)).expect("child"));
        }
        tree.set_children(parent, &batch).expect("set initial");
        let peak_after_first = tree.nodes.len();
        for _ in 0..50 {
            tree.set_children(parent, &[]).expect("detach");
            for id in batch.drain(..) {
                tree.free_node(id);
            }
            for _ in 0..8 {
                batch.push(tree.new_leaf(Rc::clone(&style)).expect("reused"));
            }
            tree.set_children(parent, &batch).expect("reattach");
            tree.compact_child_pool_if_needed();
        }
        assert_eq!(tree.nodes.len(), peak_after_first);
        assert!(tree.layout(kept).is_ok());
    }
}
