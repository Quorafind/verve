//! Thin Taffy tree implementation backed by dense vectors and a deferred `calc()` expression
//! pool so `calc(50% - 20px)`, `min(50%, 180px)`, and `clamp()` evaluate natively across block,
//! flex, grid, and leaf layouts.

use taffy::{
    AvailableSpace, BlockContext, Cache, CacheTree, ClearState, CompactLength, Dimension, Display,
    Layout, LayoutBlockContainer, LayoutFlexboxContainer, LayoutGridContainer, LayoutInput,
    LayoutOutput, LayoutPartialTree, LengthPercentage, LengthPercentageAuto, NodeId, RoundTree,
    RunMode, Size, Style, TaffyError, TaffyResult, TraversePartialTree, TraverseTree,
    compute_block_layout, compute_cached_layout, compute_flexbox_layout, compute_grid_layout,
    compute_hidden_layout, compute_leaf_layout, compute_root_layout, round_layout,
};

use crate::calc_expr::{CalcExpr, decode_calc_handle, encode_calc_handle};

/// Layout storage for a single node in [`LayoutTree`].
struct NodeData {
    style: Style,
    unrounded_layout: Layout,
    final_layout: Layout,
    cache: Cache,
}

impl NodeData {
    const fn new(style: Style) -> Self {
        Self {
            style,
            unrounded_layout: Layout::new(),
            final_layout: Layout::new(),
            cache: Cache::new(),
        }
    }
}

/// Iterator over a node's child [`NodeId`]s.
pub(crate) struct ChildIter<'a>(std::slice::Iter<'a, NodeId>);

impl Iterator for ChildIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().copied()
    }
}

/// Dense Taffy layout tree with a per-tree `calc()` expression pool.
pub(crate) struct LayoutTree<NodeContext = ()> {
    nodes: Vec<NodeData>,
    children: Vec<Vec<NodeId>>,
    parents: Vec<Option<NodeId>>,
    /// Boxed: most nodes have none, and an inline formatting context is a few hundred bytes.
    contexts: Vec<Option<Box<NodeContext>>>,
    calcs: Vec<CalcExpr>,
    use_rounding: bool,
}

impl<NodeContext> LayoutTree<NodeContext> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            children: Vec::with_capacity(capacity),
            parents: Vec::with_capacity(capacity),
            contexts: Vec::with_capacity(capacity),
            calcs: Vec::new(),
            use_rounding: true,
        }
    }

    pub(crate) fn disable_rounding(&mut self) {
        self.use_rounding = false;
    }

    pub(crate) fn new_leaf(&mut self, style: Style) -> TaffyResult<NodeId> {
        Ok(self.push_node(style, None))
    }

    pub(crate) fn new_leaf_with_context(
        &mut self,
        style: Style,
        context: NodeContext,
    ) -> TaffyResult<NodeId> {
        Ok(self.push_node(style, Some(context)))
    }

    pub(crate) fn new_with_children(
        &mut self,
        style: Style,
        children: &[NodeId],
    ) -> TaffyResult<NodeId> {
        for &child in children {
            if usize::from(child) >= self.nodes.len() {
                return Err(TaffyError::InvalidChildNode(child));
            }
        }
        let id = self.push_node(style, None);
        let idx = usize::from(id);
        for &child in children {
            self.parents[usize::from(child)] = Some(id);
        }
        self.children[idx] = children.to_vec();
        Ok(id)
    }

    fn push_node(&mut self, style: Style, context: Option<NodeContext>) -> NodeId {
        let idx = self.nodes.len();
        self.nodes.push(NodeData::new(style));
        self.children.push(Vec::new());
        self.parents.push(None);
        self.contexts.push(context.map(Box::new));
        NodeId::from(idx)
    }

    pub(crate) fn set_children(&mut self, parent: NodeId, children: &[NodeId]) -> TaffyResult<()> {
        let parent_idx = self.valid_index(parent, TaffyError::InvalidParentNode)?;
        for &child in children {
            if usize::from(child) >= self.nodes.len() {
                return Err(TaffyError::InvalidChildNode(child));
            }
        }
        let old = std::mem::take(&mut self.children[parent_idx]);
        for child in old {
            self.parents[usize::from(child)] = None;
        }
        for &child in children {
            let child_idx = usize::from(child);
            if let Some(prev_parent) = self.parents[child_idx] {
                let prev_idx = usize::from(prev_parent);
                self.children[prev_idx].retain(|&id| id != child);
                let _ = self.mark_dirty(prev_parent);
            }
            self.parents[child_idx] = Some(parent);
        }
        self.children[parent_idx] = children.to_vec();
        self.mark_dirty(parent)
    }

    pub(crate) fn children(&self, parent: NodeId) -> TaffyResult<Vec<NodeId>> {
        let idx = self.valid_index(parent, TaffyError::InvalidParentNode)?;
        Ok(self.children[idx].clone())
    }

    #[inline]
    pub(crate) fn style(&self, node: NodeId) -> TaffyResult<&Style> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        Ok(&self.nodes[idx].style)
    }

    #[inline]
    pub(crate) fn set_style(&mut self, node: NodeId, style: Style) -> TaffyResult<()> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        self.nodes[idx].style = style;
        self.mark_dirty(node)
    }

    #[inline]
    pub(crate) fn layout(&self, node: NodeId) -> TaffyResult<&Layout> {
        let idx = self.valid_index(node, TaffyError::InvalidInputNode)?;
        let data = &self.nodes[idx];
        Ok(if self.use_rounding {
            &data.final_layout
        } else {
            &data.unrounded_layout
        })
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
        let mut cur = Some(self.valid_index(node, TaffyError::InvalidInputNode)?);
        while let Some(idx) = cur {
            match self.nodes[idx].cache.clear() {
                ClearState::AlreadyEmpty => break,
                ClearState::Cleared => cur = self.parents[idx].map(usize::from),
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
        let use_rounding = self.use_rounding;
        let mut view = LayoutView {
            tree: self,
            measure_function,
        };
        compute_root_layout(&mut view, node_id, available_space);
        if use_rounding {
            round_layout(&mut view, node_id);
        }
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

    /// Clones `style` and remaps any box-local calc handles (indexing into `local_calcs`) into
    /// handles owned by this tree's calc pool.
    pub(crate) fn materialize_style(&mut self, style: &Style, local_calcs: &[CalcExpr]) -> Style {
        let mut out = style.clone();
        if local_calcs.is_empty() {
            return out;
        }
        let mapped: Vec<*const ()> = local_calcs
            .iter()
            .map(|expr| self.add_calc(expr.clone()))
            .collect();
        remap_style_calcs(&mut out, &mapped);
        out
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
            let has_children = !view.tree.children[idx].is_empty();
            match (display_mode, has_children) {
                (Display::None, _) => compute_hidden_layout(view, node_id),
                (Display::Block, true) => compute_block_layout(view, node_id, inputs, block_ctx),
                (Display::FlowRoot, true) => compute_block_layout(view, node_id, inputs, None),
                (Display::Flex, true) => compute_flexbox_layout(view, node_id, inputs),
                (Display::Grid, true) => compute_grid_layout(view, node_id, inputs),
                (_, false) => {
                    let style = &view.tree.nodes[idx].style;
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
        ChildIter(self.tree.children[usize::from(parent_node_id)].iter())
    }

    #[inline(always)]
    fn child_count(&self, parent_node_id: NodeId) -> usize {
        self.tree.children[usize::from(parent_node_id)].len()
    }

    #[inline(always)]
    fn get_child_id(&self, parent_node_id: NodeId, child_index: usize) -> NodeId {
        self.tree.children[usize::from(parent_node_id)][child_index]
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
        self.tree.nodes[usize::from(node_id)].cache.get(input)
    }

    #[inline(always)]
    fn cache_store(&mut self, node_id: NodeId, input: &LayoutInput, layout_output: LayoutOutput) {
        self.tree.nodes[usize::from(node_id)]
            .cache
            .store(input, layout_output);
    }

    #[inline(always)]
    fn cache_clear(&mut self, node_id: NodeId) {
        self.tree.nodes[usize::from(node_id)].cache.clear();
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
        self.tree.nodes[usize::from(node_id)].unrounded_layout = *layout;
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
        = &'a Style
    where
        Self: 'a;

    #[inline(always)]
    fn get_grid_container_style(&self, node_id: NodeId) -> Self::GridContainerStyle<'_> {
        &self.tree.nodes[usize::from(node_id)].style
    }

    #[inline(always)]
    fn get_grid_child_style(&self, child_node_id: NodeId) -> Self::GridItemStyle<'_> {
        &self.tree.nodes[usize::from(child_node_id)].style
    }
}

impl<NodeContext, MeasureFunction> RoundTree for LayoutView<'_, NodeContext, MeasureFunction>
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
    fn get_unrounded_layout(&self, node: NodeId) -> Layout {
        self.tree.nodes[usize::from(node)].unrounded_layout
    }

    #[inline(always)]
    fn set_final_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.tree.nodes[usize::from(node_id)].final_layout = *layout;
    }
}
