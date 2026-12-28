//! Thin Taffy tree implementation backed by dense vectors, content-shared `Arc<Style>`, compact
//! layout caching, and a deferred `calc()` expression pool so `calc(50% - 20px)`, `min()`, and
//! `clamp()` evaluate natively across block, flex, grid, and leaf layouts.

use std::rc::Rc;

use verve_dom::fxhash::FxHashMap;

use taffy::{
    AvailableSpace, BlockContext, BoxSizing, CacheTree, ClearState, CollapsibleMarginSet,
    CompactLength, CoreStyle, Dimension, Direction, Display, GridItemStyle, GridPlacement, Layout,
    LayoutBlockContainer, LayoutFlexboxContainer, LayoutGridContainer, LayoutInput, LayoutOutput,
    LayoutPartialTree, LeafOutput, LengthPercentage, LengthPercentageAuto, Line, NodeId, Overflow,
    Point, Position, Rect, ResolvedGridTracks, RunMode, Size, Style, TaffyError, TaffyResult,
    TraversePartialTree, TraverseTree, compute_block_layout, compute_cached_layout,
    compute_flexbox_layout, compute_grid_layout, compute_hidden_layout,
    compute_leaf_layout_with_inline_basis, compute_root_layout,
};

mod dependencies;
mod fieldset;
mod grid_area;
mod natural;
mod probes;
mod style_pool;

pub(crate) use fieldset::Legend;
pub(crate) use natural::Natural;
pub(crate) use style_pool::StylePool;

use crate::calc_expr::{CalcExpr, decode_calc_handle, encode_calc_handle};

/// Sentinel index for missing parent node in compact `u32` storage.
const NO_NODE: u32 = u32::MAX;

/// `f32::INFINITY` bit pattern (encodes `None` / `MaxContent` in `CacheKey`).
const INFINITY_BITS: u32 = 0x7f80_0000;
/// `f32::NEG_INFINITY` bit pattern (encodes `MinContent` in `CacheKey`).
const NEG_INFINITY_BITS: u32 = 0xff80_0000;

/// Bit flags stored on [`FinalCache`].
const CACHE_VALID: u8 = 1 << 0;
const CACHE_COLLAPSE_THROUGH: u8 = 1 << 1;
const CACHE_HAS_BASELINE_X: u8 = 1 << 2;
const CACHE_HAS_BASELINE_Y: u8 = 1 << 3;
const CACHE_HAS_LAST_BASELINE_X: u8 = 1 << 4;
const CACHE_HAS_LAST_BASELINE_Y: u8 = 1 << 5;
const CACHE_BFC_ROOT: u8 = 1 << 6;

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
        Self {
            kd_w: mixed_cache_key(input.known_dimensions.width, input.available_space.width),
            kd_h: mixed_cache_key(input.known_dimensions.height, input.available_space.height),
            parent_w: option_cache_key(input.parent_size.width),
            parent_h: option_cache_key(input.parent_size.height),
        }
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

/// 每个节点只有一份最终布局。预测量值独立存放，绝不代替最终几何。
#[derive(Clone, Copy)]
struct FinalCache {
    key: CacheKey,
    size: Size<f32>,
    content_size: Size<f32>,
    baseline_x: f32,
    baseline_y: f32,
    last_baseline_x: f32,
    last_baseline_y: f32,
    top_margin: CollapsibleMarginSet,
    bottom_margin: CollapsibleMarginSet,
    flags: u8,
    modes: u16,
    depends: dependencies::Dependencies,
}

impl FinalCache {
    fn empty(style: &Style) -> Self {
        Self {
            depends: dependencies::Dependencies::read(style),
            ..Self::blank()
        }
    }

    fn blank() -> Self {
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
            last_baseline_x: 0.0,
            last_baseline_y: 0.0,
            top_margin: CollapsibleMarginSet::ZERO,
            bottom_margin: CollapsibleMarginSet::ZERO,
            flags: 0,
            modes: 0,
            depends: dependencies::Dependencies::default(),
        }
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        (self.flags & CACHE_VALID) == 0
    }

    #[inline]
    fn baseline(&self, last: bool, vertical: bool) -> Option<f32> {
        let (flag, at) = match (last, vertical) {
            (false, false) => (CACHE_HAS_BASELINE_Y, self.baseline_y),
            (false, true) => (CACHE_HAS_BASELINE_X, self.baseline_x),
            (true, false) => (CACHE_HAS_LAST_BASELINE_Y, self.last_baseline_y),
            (true, true) => (CACHE_HAS_LAST_BASELINE_X, self.last_baseline_x),
        };
        (!self.is_empty() && (self.flags & flag != 0)).then_some(at)
    }

    #[inline]
    fn get(&self, key: CacheKey, modes: u16) -> Option<LayoutOutput> {
        if self.is_empty() || self.key != key || self.modes != modes {
            return None;
        }
        Some(LayoutOutput {
            size: self.size,
            content_size: self.content_size,
            first_baselines: Point {
                x: (self.flags & CACHE_HAS_BASELINE_X != 0).then_some(self.baseline_x),
                y: (self.flags & CACHE_HAS_BASELINE_Y != 0).then_some(self.baseline_y),
            },
            last_baselines: Point {
                x: (self.flags & CACHE_HAS_LAST_BASELINE_X != 0).then_some(self.last_baseline_x),
                y: (self.flags & CACHE_HAS_LAST_BASELINE_Y != 0).then_some(self.last_baseline_y),
            },
            top_margin: self.top_margin,
            bottom_margin: self.bottom_margin,
            margins_can_collapse_through: (self.flags & CACHE_COLLAPSE_THROUGH) != 0,
        })
    }

    #[inline]
    fn store(&mut self, key: CacheKey, out: LayoutOutput, modes: u16) {
        let mut flags = CACHE_VALID | (self.flags & CACHE_BFC_ROOT);
        self.modes = modes;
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
        if let Some(x) = out.last_baselines.x {
            flags |= CACHE_HAS_LAST_BASELINE_X;
            self.last_baseline_x = x;
        }
        if let Some(y) = out.last_baselines.y {
            flags |= CACHE_HAS_LAST_BASELINE_Y;
            self.last_baseline_y = y;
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
            self.flags &= CACHE_BFC_ROOT;
            ClearState::Cleared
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
            cache: FinalCache::empty(&style),
            style,
            layout: Layout::new(),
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
    has_intrinsic_ratio: bool,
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
    fn writing_mode(&self) -> taffy::WritingMode {
        self.style.writing_mode()
    }
    #[inline(always)]
    fn overflow(&self) -> Point<Overflow> {
        self.style.overflow()
    }
    #[inline(always)]
    fn scrollbar_width(&self) -> f32 {
        self.style.scrollbar_width()
    }
    fn scrollbar_gutter(&self) -> Option<taffy::Rect<f32>> {
        self.style.scrollbar_gutter()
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
    fn has_intrinsic_ratio(&self) -> bool {
        self.has_intrinsic_ratio
    }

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

/// 同一节点上只保留一个口径。原子盒的边框宽度与普通内容宽不能互用。
#[derive(Clone, Copy)]
pub(crate) enum IndependentSize {
    Content([Option<f32>; 2]),
    Atom {
        vertical: bool,
        widths: (f32, f32),
        fitted: Option<crate::atoms::AtomFit>,
    },
    BlockHeight {
        widths: [f32; 2],
        percentage_basis: Option<f32>,
        height: f32,
    },
}

/// 子树变化按父链失效，根盒样式单独校验以跨越求解器临时写入的使用值。
struct IndependentRecord {
    style: Rc<Style>,
    size: IndependentSize,
}

struct OriginalStyle {
    style: Rc<Style>,
    inset_only: bool,
}

/// 独立试算只在行文策略与页面相同时共用 ComputeSize。
/// 写回子项位置的 PerformLayout 始终区分页面与独立布局。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeasureScope {
    Page,
    SameLines,
    Local,
    GridTracks { share: bool },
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
    /// Active float intrusion bands recorded during the latest `PerformLayout` for leaf IFCs.
    leaf_floats: FxHashMap<u32, Box<[taffy::FloatBand]>>,
    /// Optional CSS `shape-outside` specs keyed by floated taffy node index.
    float_shapes: FxHashMap<u32, crate::shapes::ShapeOutside>,
    /// Resolved CSS Grid tracks `(columns, rows)` keyed by grid container node index.
    grid_tracks: FxHashMap<u32, (ResolvedGridTracks, ResolvedGridTracks)>,
    /// 仅保存绝对定位或需要独立测量的网格项，不扩展逐节点结构。
    grid_areas: FxHashMap<u32, Option<Rect<f32>>>,
    /// The legends of the fieldsets that have one, keyed by the fieldset's node index.
    legends: FxHashMap<u32, Legend>,
    /// What the replaced boxes whose size layout finds are by themselves, keyed by node index.
    naturals: FxHashMap<u32, Natural>,
    /// Count of dead entries left in `child_pool` after child-list replacements and node frees.
    dead_child_slots: usize,
    /// 只保留求解器覆写过的原始样式，供下一次视口更新恢复初始约束。
    before_settle: FxHashMap<u32, OriginalStyle>,
    save_styles: bool,
    reusing: bool,
    /// 按节点去重，布局探测和最终排版都计入本次缩放的工作量。
    solved: Vec<u8>,
    page_probes: probes::PageProbes,
    independent_sizes: FxHashMap<u32, IndependentRecord>,
    /// 行内根的宽度策略还取决于祖先，单靠本节点的样式和可用尺寸无法判断。
    page_fit: Vec<Option<crate::inline::RoomFit>>,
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
            leaf_floats: FxHashMap::default(),
            float_shapes: FxHashMap::default(),
            grid_tracks: FxHashMap::default(),
            grid_areas: FxHashMap::default(),
            legends: FxHashMap::default(),
            naturals: FxHashMap::default(),
            dead_child_slots: 0,
            before_settle: FxHashMap::default(),
            save_styles: false,
            reusing: false,
            solved: Vec::new(),
            page_probes: probes::PageProbes::default(),
            independent_sizes: FxHashMap::default(),
            page_fit: Vec::new(),
        }
    }

    /// 返回本次实际是否沿用旧树。下一次能否复用由 can_restore 单独判断。
    pub(crate) fn start_settle(&mut self) -> bool {
        self.before_settle.clear();
        self.save_styles = true;
        let retained = std::mem::take(&mut self.reusing);
        if retained || crate::trace::enabled() {
            self.solved.resize(self.nodes.len(), 0);
            self.solved.fill(0);
        }
        retained
    }

    pub(crate) fn probe_bytes(&self) -> usize {
        self.page_probes.bytes()
    }

    pub(crate) fn trace_probes(&self) {
        crate::trace::instant(
            "layout",
            "solver",
            &[
                (
                    "measure_nodes",
                    self.solved.iter().filter(|&&v| v & 1 != 0).count() as u64,
                ),
                (
                    "final_nodes",
                    self.solved.iter().filter(|&&v| v & 2 != 0).count() as u64,
                ),
                ("overrides", self.before_settle.len() as u64),
                ("intrinsic_entries", self.independent_sizes.len() as u64),
                ("probe_bytes", self.page_probes.bytes() as u64),
            ],
        );
    }

    pub(crate) fn solved(&self, node: NodeId) -> bool {
        self.solved.get(usize::from(node)).is_some_and(|&v| v != 0)
    }

    pub(crate) fn can_restore(&self) -> bool {
        self.save_styles
            && self.legends.is_empty()
            && self.calcs.len() <= 256
            && self.float_shapes.is_empty()
            && self.leaf_floats.is_empty()
            && !self.nodes.iter().any(|n| n.cell.is_set())
    }

    /// 连续删除大段内容时，释放不再合适的求解器高水位和测量缓存。
    pub(crate) fn fits_rebuild(&self, needed: usize) -> bool {
        self.nodes.len() <= needed.saturating_mul(2)
    }

    pub(crate) fn forget_settle(&mut self) {
        self.save_styles = false;
        self.independent_sizes.clear();
        self.before_settle.clear();
        self.solved.clear();
    }

    /// 应在设置新视口和合并变更的样式前调用。原子行内盒测量期间的临时
    /// 样式一般已自行复原，此时不应再向上清除其所有祖先的缓存。
    pub(crate) fn restore_styles(&mut self) {
        self.save_styles = false;
        self.reusing = true;
        let mut styles = std::mem::take(&mut self.before_settle);
        for (raw, original) in styles.drain() {
            let data = &mut self.nodes[raw as usize];
            if original.inset_only {
                data.style = original.style;
                self.invalidate_placement(raw);
            } else if !Rc::ptr_eq(&data.style, &original.style) && *data.style != *original.style {
                let previous = data.style.position;
                data.style = original.style;
                data.cache.depends = dependencies::Dependencies::read(&data.style);
                self.invalidate_style(raw, Some(previous));
            }
        }
        self.before_settle = styles;
    }

    /// 沿求解器的实际子边核对。定位元素可能已经被换到别的包含块，
    /// 不能只比较绘制树，也不能漏掉上次未参与页面测量的行内根。
    pub(crate) fn matches_page_fits(
        &self,
        root: NodeId,
        fit: impl Fn(&NodeContext) -> crate::inline::RoomFit,
    ) -> bool {
        if self.page_fit.is_empty() {
            return false;
        }
        let mut stack = vec![usize::from(root) as u32];
        while let Some(id) = stack.pop() {
            let i = id as usize;
            if let Some(context) = self.contexts[i].as_deref()
                && self.page_fit.get(i).copied().flatten() != Some(fit(context))
            {
                return false;
            }
            stack.extend_from_slice(self.child_slice(i));
        }
        true
    }

    pub(crate) fn track_page_fit(&mut self, node: NodeId, fit: crate::inline::RoomFit) {
        if self.page_fit.len() < self.nodes.len() {
            self.page_fit.resize(self.nodes.len(), None);
        }
        let prior = self.page_fit[usize::from(node)].replace(fit);
        if prior.is_some_and(|old| old != fit) {
            let _ = self.mark_dirty(node);
        }
    }

    /// 同一父级的所有待移除项在一趟遍历中断边。避免逐项删除反复扫描长列表。
    pub(crate) fn release_branches(&mut self, removed: &[NodeId]) {
        if removed.is_empty() {
            return;
        }
        let mut marked = vec![false; self.nodes.len()];
        let mut parents = verve_dom::fxhash::FxHashSet::default();
        for &id in removed {
            let index = usize::from(id);
            marked[index] = true;
            let parent = self.parents[index];
            if parent != NO_NODE {
                parents.insert(parent as usize);
            }
        }
        for idx in parents {
            if !marked[idx] {
                let children = self
                    .child_slice(idx)
                    .iter()
                    .filter(|&&child| !marked[child as usize])
                    .map(|&child| NodeId::from(child as usize))
                    .collect::<Vec<_>>();
                let _ = self.set_children(NodeId::from(idx), &children);
            }
        }
        let empty = Rc::new(Style::default());
        for &id in removed {
            self.free_node(id);
            let idx = usize::from(id);
            self.nodes[idx].style = empty.clone();
        }
    }

    /// 网格轨道和绝对定位区域属于求解时的父级。重新挂接时一并清除。
    fn detach_area(&mut self, idx: usize) {
        self.grid_areas.remove(&(idx as u32));
        if self.nodes[idx].cache.depends.has_edges() {
            self.nodes[idx].cache.clear();
            self.page_probes.clear(idx);
        }
    }

    /// 安装来自新快照的真实输入。即使新样式恰好等于上一轮的临时结果，
    /// 下一次缩放也不能再恢复该节点的旧约束。
    pub(crate) fn update_style(&mut self, node: NodeId, style: Rc<Style>) -> bool {
        let idx = usize::from(node);
        if self.save_styles {
            self.before_settle.remove(&(idx as u32));
        }
        let old = &self.nodes[idx].style;
        if !Rc::ptr_eq(old, &style) && **old != *style {
            if (old.display == Display::Grid || style.display == Display::Grid)
                && (old.display != style.display || old.writing_mode != style.writing_mode)
            {
                self.grid_tracks.remove(&(idx as u32));
                let start = self.nodes[idx].children_start as usize;
                for at in start..start + self.nodes[idx].children_len as usize {
                    self.detach_area(self.child_pool[at] as usize);
                }
            }
            self.replace_style(idx, style);
            return true;
        }
        false
    }

    pub(crate) fn update_children(&mut self, parent: NodeId, children: &[NodeId]) {
        if !self
            .child_slice(usize::from(parent))
            .iter()
            .copied()
            .eq(children.iter().map(|&id| usize::from(id) as u32))
        {
            let _ = self.set_children(parent, children);
        }
    }

    pub(crate) fn grid_tracks(
        &self,
        node: NodeId,
    ) -> Option<&(ResolvedGridTracks, ResolvedGridTracks)> {
        self.grid_tracks.get(&(usize::from(node) as u32))
    }

    #[inline]
    pub(crate) fn set_float_shape(
        &mut self,
        node: NodeId,
        shape: Option<crate::shapes::ShapeOutside>,
    ) {
        let key = usize::from(node) as u32;
        if let Some(s) = shape {
            self.float_shapes.insert(key, s);
        } else {
            self.float_shapes.remove(&key);
        }
    }

    #[inline]
    pub(crate) fn leaf_float_bands(&self, node: NodeId) -> &[taffy::FloatBand] {
        self.leaf_floats
            .get(&(usize::from(node) as u32))
            .map_or(&[], Box::as_ref)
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
                self.detach_area(child);
            }
        }
        self.dead_child_slots += len;
        self.nodes[idx].children_start = 0;
        self.nodes[idx].children_len = 0;
        self.nodes[idx].cache.clear();
        self.nodes[idx].cell = CellPlacement::NONE;
        self.parents[idx] = NO_NODE;
        self.contexts[idx] = None;
        self.leaf_floats.remove(&(idx as u32));
        self.float_shapes.remove(&(idx as u32));
        self.grid_tracks.remove(&(idx as u32));
        self.grid_areas.remove(&(idx as u32));
        self.legends.remove(&(idx as u32));
        self.naturals.remove(&(idx as u32));
        if let Some(slot) = self.page_fit.get_mut(idx) {
            *slot = None;
        }
        self.page_probes.release(idx);
        self.independent_sizes.remove(&(idx as u32));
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

    pub(crate) fn set_content_size(&mut self, node: NodeId, size: Size<f32>) {
        if let Some(data) = self.nodes.get_mut(usize::from(node)) {
            data.layout.content_size = size;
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
            self.detach_area(old_child);
        }
        for &child in children {
            let child_idx = usize::from(child);
            let prev_parent = self.parents[child_idx];
            if prev_parent != NO_NODE && prev_parent != parent_u32 {
                self.detach_area(child_idx);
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
        self.keep_legend_last(parent_idx);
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
        self.dead_child_slots += len - write;
        self.nodes[parent_idx].children_len = write as u32;
    }

    pub(crate) fn children(&self, parent: NodeId) -> TaffyResult<Vec<NodeId>> {
        Ok(self.iter_children(parent)?.collect())
    }

    pub(crate) fn iter_children(
        &self,
        parent: NodeId,
    ) -> TaffyResult<impl Iterator<Item = NodeId> + '_> {
        let idx = self.valid_index(parent, TaffyError::InvalidParentNode)?;
        Ok(self
            .child_slice(idx)
            .iter()
            .map(|&c| NodeId::from(c as usize)))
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
        self.remember_original(idx, false);
        self.replace_style(idx, style);
        Ok(())
    }

    fn replace_style(&mut self, idx: usize, style: Rc<Style>) {
        let previous = self.nodes[idx].style.position;
        self.nodes[idx].cache.depends = dependencies::Dependencies::read(&style);
        self.nodes[idx].style = style;
        self.invalidate_style(idx as u32, Some(previous));
    }

    /// 已验证的坐标变更属于下一轮布局的输入。不能像求解期间临时修正的
    /// inset 那样在恢复样式时撤回，否则下次调整视口会跳回移动前的位置。
    pub(crate) fn install_position(&mut self, node: NodeId, style: Rc<Style>) {
        let idx = usize::from(node);
        let absolute = style.position == Position::Absolute && self.parents[idx] != NO_NODE;
        self.before_settle.remove(&(idx as u32));
        self.nodes[idx].style = style;
        if absolute && self.legends.is_empty() {
            self.invalidate_placement(idx as u32);
        } else {
            self.invalidate_style(idx as u32, None);
        }
    }

    fn remember_original(&mut self, idx: usize, inset_only: bool) {
        if self.save_styles {
            self.before_settle
                .entry(idx as u32)
                .and_modify(|original| original.inset_only &= inset_only)
                .or_insert_with(|| OriginalStyle {
                    style: self.nodes[idx].style.clone(),
                    inset_only,
                });
        }
    }

    /// 绝对定位的偏移由包含块读取。若对边同时确定造成宽高变化，
    /// 下次对子项的真实请求会带着新的约束，仍须通过完整的缓存键验证。
    pub(crate) fn set_absolute_inset(
        &mut self,
        node: NodeId,
        inset: Rect<LengthPercentageAuto>,
    ) -> TaffyResult<()> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        let data = &self.nodes[idx];
        if data.style.position != Position::Absolute
            || self.parents[idx] == NO_NODE
            || !self.legends.is_empty()
        {
            let mut style = (*data.style).clone();
            style.inset = inset;
            return self.set_style(node, style);
        }
        self.remember_original(idx, true);
        Rc::make_mut(&mut self.nodes[idx].style).inset = inset;
        self.invalidate_placement(idx as u32);
        Ok(())
    }

    /// 脱离常规流的子项不会改变祖先的内容试算。最终坐标、滚动范围和
    /// 独立布局的基线仍由原求解器沿父链更新。
    fn invalidate_placement(&mut self, node: u32) {
        let mut next = self.parents[node as usize];
        while next != NO_NODE {
            let idx = next as usize;
            self.nodes[idx].cache.clear();
            self.independent_sizes.remove(&next);
            next = self.parents[idx];
        }
    }

    #[inline]
    pub(crate) fn layout(&self, node: NodeId) -> TaffyResult<&Layout> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        Ok(&self.nodes[idx].layout)
    }

    /// The cached baseline of the first line of `node`, or of its last, if any: from the top of its
    /// border box, or from its left for `vertical` lines.
    #[inline]
    pub(crate) fn baseline(&self, node: NodeId, last: bool, vertical: bool) -> Option<f32> {
        let cache = &self.nodes.get(usize::from(node))?.cache;
        cache.baseline(last, vertical)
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

    /// 新增子项、改文字或替换自然尺寸时，独立求宽的输入也变了。
    pub(crate) fn mark_dirty(&mut self, node: NodeId) -> TaffyResult<()> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        self.independent_sizes.remove(&(idx as u32));
        self.invalidate_style(idx as u32, None);
        Ok(())
    }

    /// 单纯切换约束不影响独立求宽的内容。该节点仍需校验自己的样式，
    /// 流内祖先必须丢弃旧测量，即使之前没有最终布局缓存。
    fn invalidate_style(&mut self, node: u32, previous: Option<Position>) {
        let mut cur = node;
        while cur != NO_NODE {
            let idx = cur as usize;
            if cur != node && !self.independent_sizes.is_empty() {
                self.independent_sizes.remove(&cur);
            }
            self.page_probes.clear(idx);
            self.nodes[idx].cache.clear();
            // 绝对定位的子树不参与祖先的常规流尺寸试算。若这次从流内
            // 转出，则仍要清除祖先此前包含它的尺寸。最终定位和溢出总是失效。
            if self.nodes[idx].style.position == Position::Absolute
                && (cur != node || previous.is_none_or(|p| p == Position::Absolute))
                && self.legends.is_empty()
            {
                self.invalidate_placement(cur);
                return;
            }
            cur = self.parents[idx];
        }
    }

    pub(crate) fn prepare_independent_measure(&mut self, node: NodeId) {
        let raw = usize::from(node) as u32;
        // 独立重排会写回几何，即使根样式没有变，也不能再假定是上次的行宽。
        if let Some(record) = self.independent_sizes.get_mut(&raw)
            && let IndependentSize::Atom { fitted, .. } = &mut record.size
        {
            *fitted = None;
        }
        self.invalidate_style(raw, None);
    }

    pub(crate) fn independent_size(&self, node: NodeId) -> Option<IndependentSize> {
        let idx = usize::from(node);
        let cached = self.independent_sizes.get(&(idx as u32))?;
        let style = &self.nodes[idx].style;
        (Rc::ptr_eq(style, &cached.style) || **style == *cached.style).then_some(cached.size)
    }

    pub(crate) fn remember_size(&mut self, node: NodeId, size: IndependentSize) {
        let idx = usize::from(node);
        if !self.save_styles
            || self.independent_sizes.len() >= 256
                && !self.independent_sizes.contains_key(&(idx as u32))
        {
            return;
        }
        self.independent_sizes.insert(
            idx as u32,
            IndependentRecord {
                style: self.nodes[idx].style.clone(),
                size,
            },
        );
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
        scope: MeasureScope,
        measure_function: MeasureFunction,
    ) -> TaffyResult<Size<f32>>
    where
        MeasureFunction: FnMut(
            Size<Option<f32>>,
            Size<AvailableSpace>,
            NodeId,
            Option<&mut NodeContext>,
            &Style,
            &[taffy::FloatBand],
            RunMode,
        ) -> LeafOutput,
    {
        let _ = self.valid_index(node_id, TaffyError::InvalidInputNode)?;
        if scope == MeasureScope::Page {
            self.page_probes.begin(self.nodes.len());
        }
        let trial = matches!(scope, MeasureScope::GridTracks { .. });
        let mut view = LayoutView {
            page: scope == MeasureScope::Page,
            probes: !matches!(
                scope,
                MeasureScope::Local | MeasureScope::GridTracks { share: false }
            ),
            trial,
            tree: self,
            measure_function,
            measures: FxHashMap::default(),
        };
        if trial {
            // 完整求解两轴轨道，但不给子项分配最终位置。根是独立测量的 Grid，
            // 不采用块级根的填充宽规则，两个可用空间都没有数值基准。
            debug_assert!(
                available_space.width.into_option().is_none()
                    && available_space.height.into_option().is_none()
            );
            if let Some(flag) = view.tree.solved.get_mut(usize::from(node_id)) {
                *flag |= 1;
            }
            return Ok(taffy::compute::measure_grid_tracks(
                &mut view,
                node_id,
                LayoutInput {
                    known_dimensions: Size::NONE,
                    parent_size: Size::NONE,
                    available_space,
                    run_mode: RunMode::PerformLayout,
                    sizing_mode: taffy::SizingMode::InherentSize,
                    axis: taffy::RequestedAxis::Both,
                    vertical_margins_are_collapsible: Line::FALSE,
                },
            ));
        }
        compute_root_layout(&mut view, node_id, available_space);
        Ok(self.nodes[usize::from(node_id)].layout.size)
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
    let remap_track =
        |track: &mut taffy::TrackSizingFunction| style_pool::remap_track(track, mapped);
    for list in [
        &mut style.grid_template_columns,
        &mut style.grid_template_rows,
    ] {
        for comp in list.iter_mut() {
            match comp {
                taffy::GridTemplateComponent::Single(t) => remap_track(t),
                taffy::GridTemplateComponent::Repeat(rep) => {
                    for t in &mut rep.tracks {
                        remap_track(t);
                    }
                }
            }
        }
    }
    for list in [&mut style.grid_auto_columns, &mut style.grid_auto_rows] {
        for t in list.iter_mut() {
            remap_track(t);
        }
    }
}

/// Leaf measurement callback used during [`LayoutTree::compute_layout_with_measure`].
pub(crate) trait MeasureFn<NodeContext>:
    FnMut(
    Size<Option<f32>>,
    Size<AvailableSpace>,
    NodeId,
    Option<&mut NodeContext>,
    &Style,
    &[taffy::FloatBand],
    RunMode,
) -> LeafOutput
{
}

impl<NodeContext, F> MeasureFn<NodeContext> for F where
    F: FnMut(
        Size<Option<f32>>,
        Size<AvailableSpace>,
        NodeId,
        Option<&mut NodeContext>,
        &Style,
        &[taffy::FloatBand],
        RunMode,
    ) -> LeafOutput
{
}

struct LayoutView<'t, NodeContext, MeasureFunction: MeasureFn<NodeContext>> {
    tree: &'t mut LayoutTree<NodeContext>,
    measure_function: MeasureFunction,
    probes: bool,
    page: bool,
    // 轨道试算中，嵌套 Flex 可以请求真实基线，但不能覆盖页面的布局和轨道。
    trial: bool,
    // bool 区分与页面不同的 BFC 身份，仅轨道试算会用到第二组约束。
    measures: FxHashMap<(u32, bool), probes::History>,
}

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>>
    LayoutView<'_, NodeContext, MeasureFunction>
{
    fn collect_leaf_bands(
        &self,
        idx: usize,
        inputs: &LayoutInput,
        ctx: &mut BlockContext<'_>,
    ) -> Vec<taffy::FloatBand> {
        let style = &*self.tree.nodes[idx].style;
        let calcs = &self.tree.calcs;
        let mut bands = Vec::new();
        let p_w = inputs.parent_size.width;
        let res = |lp: LengthPercentage| -> f32 {
            let r = lp.into_raw();
            if r.is_calc() {
                resolve_calc_in(calcs, r.calc_value(), p_w.unwrap_or(0.))
            } else if r.tag() == CompactLength::LENGTH_TAG {
                r.value()
            } else if r.tag() == CompactLength::PERCENT_TAG {
                p_w.map_or(0., |b| r.value() * b)
            } else {
                0.
            }
        };
        // The floats are where a tree whose lines are horizontal would have them.
        let mode = style.writing_mode;
        let (padding, border) = (style.padding, style.border);
        let top = res(padding.top) + res(border.top);
        let [pt, pl, pr] = if mode.is_vertical() {
            let first = if mode.is_block_rtl() {
                res(padding.right) + res(border.right)
            } else {
                res(padding.left) + res(border.left)
            };
            [first, top, res(padding.bottom) + res(border.bottom)]
        } else {
            [
                top,
                res(padding.left) + res(border.left),
                res(padding.right) + res(border.right),
            ]
        };
        let (known, room) = (inputs.known_dimensions, inputs.available_space);
        let outer_w = if mode.is_vertical() {
            known.height.or_else(|| room.height.into_option())
        } else {
            known.width.or_else(|| room.width.into_option())
        }
        .unwrap_or(0.);
        let content_w = (outer_w - pl - pr).max(0.);
        if self.tree.float_shapes.is_empty() {
            ctx.collect_float_bands(pt, pl, content_w, &mut bands);
        } else {
            crate::shapes::collect_shaped_float_bands(
                ctx,
                &self.tree.float_shapes,
                pt,
                pl,
                content_w,
                &mut bands,
            );
        }
        bands
    }

    fn compute_leaf(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        let idx = usize::from(node_id);
        let style = &*self.tree.nodes[idx].style;
        let calcs = &self.tree.calcs;
        let vertical_grid = self
            .tree
            .nodes
            .get(self.tree.parents[idx] as usize)
            .is_some_and(|parent| {
                parent.style.display == Display::Grid && parent.style.writing_mode.is_vertical()
            });
        let inline_basis = if vertical_grid {
            inputs.parent_size.height
        } else {
            inputs.parent_size.width
        };
        let bands = match block_ctx {
            Some(ctx) if ctx.has_floats() => self.collect_leaf_bands(idx, &inputs, ctx),
            _ => Vec::new(),
        };
        let run_mode = inputs.run_mode;
        let natural = self.tree.natural_content(idx, &inputs);
        let context = self.tree.contexts[idx].as_deref_mut();
        let measure = |known, available| match natural {
            Some(size) => LeafOutput {
                size,
                first_baselines: Point::NONE,
                last_baselines: Point::NONE,
            },
            None => {
                (self.measure_function)(known, available, node_id, context, style, &bands, run_mode)
            }
        };
        let out = compute_leaf_layout_with_inline_basis(
            inputs,
            inline_basis,
            style,
            |val, basis| resolve_calc_in(calcs, val, basis),
            measure,
        );
        if !self.trial && inputs.run_mode == RunMode::PerformLayout {
            if bands.is_empty() {
                self.tree.leaf_floats.remove(&(idx as u32));
            } else {
                self.tree
                    .leaf_floats
                    .insert(idx as u32, bands.into_boxed_slice());
            }
        }
        out
    }

    fn compute_child(
        &mut self,
        node_id: NodeId,
        mut inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        if inputs.run_mode == RunMode::PerformHiddenLayout {
            if let Some(flag) = self.tree.solved.get_mut(usize::from(node_id)) {
                *flag |= 2;
            }
            return compute_hidden_layout(self, node_id);
        }
        let idx = usize::from(node_id);
        let display_mode = self.tree.nodes[idx].style.display;
        let has_children = self.tree.nodes[idx].children_len != 0;
        if has_children && let Some(size) = self.tree.natural_box(idx, &inputs) {
            inputs.known_dimensions = size.map(Some);
        }
        let has_floats = block_ctx.as_deref().is_some_and(BlockContext::has_floats);
        if (has_floats || self.tree.leaf_floats.contains_key(&(idx as u32)))
            && let Some(flag) = self.tree.solved.get_mut(idx)
        {
            *flag |= if inputs.run_mode == RunMode::ComputeSize {
                1
            } else {
                2
            };
        }
        if has_floats && display_mode != Display::None {
            if !has_children && display_mode != Display::Grid {
                return self.compute_leaf(node_id, inputs, block_ctx);
            }
            if display_mode == Display::Block {
                return compute_block_layout(self, node_id, inputs, block_ctx);
            }
        }
        if !has_children
            && display_mode != Display::Grid
            && self.tree.leaf_floats.contains_key(&(idx as u32))
        {
            return self.compute_leaf(node_id, inputs, block_ctx);
        }
        if has_children && display_mode == Display::Block {
            let root = block_ctx.as_deref().is_none_or(BlockContext::is_bfc_root);
            let cache = &mut self.tree.nodes[idx].cache;
            if (cache.flags & CACHE_BFC_ROOT != 0) != root {
                if self.trial {
                    return self.trial_block(node_id, inputs, block_ctx);
                }
                cache.flags = if root { CACHE_BFC_ROOT } else { 0 };
                self.tree.page_probes.clear(idx);
                self.measures.remove(&(idx as u32, false));
            }
        }
        let normalize = self.page || (self.probes && inputs.run_mode == RunMode::ComputeSize);
        let key = if normalize
            && !self.tree.naturals.contains_key(&(idx as u32))
            && self.tree.legend(node_id).is_none()
        {
            let node = &self.tree.nodes[idx];
            node.cache.depends.key(
                inputs,
                &node.style,
                has_children,
                self.tree.contexts[idx].is_some(),
            )
        } else {
            inputs
        };
        compute_cached_layout(self, node_id, key, |view, node_id, _| {
            if let Some(flag) = view.tree.solved.get_mut(idx) {
                *flag |= if view.trial || inputs.run_mode == RunMode::ComputeSize {
                    1
                } else {
                    2
                };
            }
            if display_mode != Display::None && view.tree.legend(node_id).is_some() {
                view.compute_fieldset(node_id, inputs)
            } else {
                view.compute_own(node_id, inputs, block_ctx)
            }
        })
    }

    /// 在轨道试算里同一个块可能从独立根变为内部块。它的折叠规则不同，
    /// 不能读写页面的基线、尺寸历史或最终几何。
    fn trial_block(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        let idx = usize::from(node_id);
        let key = (idx as u32, true);
        if let Some(hit) = self
            .measures
            .get(&key)
            .and_then(|history| history.get(&inputs))
        {
            return hit;
        }
        if let Some(flag) = self.tree.solved.get_mut(idx) {
            *flag |= 1;
        }
        let result = compute_block_layout(self, node_id, inputs, block_ctx);
        self.measures
            .entry(key)
            .or_default()
            .store(&inputs, result, usize::MAX);
        result
    }

    /// Lays out a box the way its `display` says.
    fn compute_own(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        let idx = usize::from(node_id);
        let node = &self.tree.nodes[idx];
        let has_context = self.tree.contexts[idx].is_some();
        match (node.style.display, node.children_len != 0) {
            (Display::None, _) => compute_hidden_layout(self, node_id),
            (Display::Block, true) => compute_block_layout(self, node_id, inputs, block_ctx),
            (Display::FlowRoot, true) => compute_block_layout(self, node_id, inputs, None),
            (Display::Flex, true) => compute_flexbox_layout(self, node_id, inputs),
            (Display::Grid, true) => compute_grid_layout(self, node_id, inputs),
            (Display::Grid, false) if !has_context => compute_grid_layout(self, node_id, inputs),
            (_, false) => self.compute_leaf(node_id, inputs, block_ctx),
        }
    }
}

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> TraversePartialTree
    for LayoutView<'_, NodeContext, MeasureFunction>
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

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> TraverseTree
    for LayoutView<'_, NodeContext, MeasureFunction>
{
}

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> CacheTree
    for LayoutView<'_, NodeContext, MeasureFunction>
{
    #[inline(always)]
    fn cache_get(&self, node_id: NodeId, input: &LayoutInput) -> Option<LayoutOutput> {
        let key = CacheKey::from_input(input);
        match input.run_mode {
            RunMode::PerformLayout if !self.trial => self.tree.nodes[usize::from(node_id)]
                .cache
                .get(key, dependencies::modes(input, self.page)),
            RunMode::ComputeSize | RunMode::PerformLayout => {
                let idx = usize::from(node_id);
                if self.probes
                    && input.run_mode == RunMode::ComputeSize
                    && let Some(hit) = self.tree.page_probes.get(idx, input)
                {
                    return Some(hit);
                }
                if self.measures.is_empty() {
                    return None;
                }
                self.measures.get(&(idx as u32, false))?.get(input)
            }
            RunMode::PerformHiddenLayout => None,
        }
    }

    #[inline(always)]
    fn cache_store(&mut self, node_id: NodeId, input: &LayoutInput, layout_output: LayoutOutput) {
        let key = CacheKey::from_input(input);
        match input.run_mode {
            RunMode::PerformLayout if !self.trial => {
                self.tree.nodes[usize::from(node_id)].cache.store(
                    key,
                    layout_output,
                    dependencies::modes(input, self.page),
                );
            }
            RunMode::ComputeSize | RunMode::PerformLayout => {
                let idx = usize::from(node_id);
                if self.probes && input.run_mode == RunMode::ComputeSize {
                    let container = self.tree.nodes[idx].children_len != 0;
                    if self
                        .tree
                        .page_probes
                        .store(idx, input, layout_output, container)
                        || !container
                    {
                        return;
                    }
                    // 跨帧预算耗尽时，复杂容器仍可在本次调用内复用，
                    // 避免文档末尾的深层 flex/grid 因多次试算出现指数开销。
                }
                self.measures.entry((idx as u32, false)).or_default().store(
                    input,
                    layout_output,
                    usize::MAX,
                );
            }
            RunMode::PerformHiddenLayout => {}
        }
    }

    #[inline(always)]
    fn cache_clear(&mut self, node_id: NodeId) {
        if self.trial {
            return;
        }
        let idx = usize::from(node_id);
        self.tree.nodes[idx].cache.clear();
        self.tree.page_probes.clear(idx);
        self.measures.remove(&(idx as u32, false));
    }
}

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> LayoutPartialTree
    for LayoutView<'_, NodeContext, MeasureFunction>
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
        if self.trial {
            return;
        }
        let mut layout = *layout;
        if let Some(legend) = self.tree.legend(node_id) {
            layout.border = layout.border + legend.raised;
        }
        self.tree.nodes[usize::from(node_id)].layout = layout;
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

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> LayoutBlockContainer
    for LayoutView<'_, NodeContext, MeasureFunction>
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

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> LayoutFlexboxContainer
    for LayoutView<'_, NodeContext, MeasureFunction>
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

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>> LayoutGridContainer
    for LayoutView<'_, NodeContext, MeasureFunction>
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
            has_intrinsic_ratio: data.style.item_is_replaced
                && self
                    .tree
                    .naturals
                    .get(&(usize::from(child_node_id) as u32))
                    .is_some_and(|natural| natural.ratio.is_some()),
        }
    }

    fn set_grid_track_sizes(
        &mut self,
        node_id: NodeId,
        columns: ResolvedGridTracks,
        rows: ResolvedGridTracks,
    ) {
        if self.trial {
            return;
        }
        self.tree
            .grid_tracks
            .insert(usize::from(node_id) as u32, (columns, rows));
    }

    fn set_grid_area(&mut self, child: NodeId, area: Rect<f32>) {
        if self.trial {
            return;
        }
        self.tree.record_grid_area(child, area);
    }
}

#[cfg(test)]
mod tests;
