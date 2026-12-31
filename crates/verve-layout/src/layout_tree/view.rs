use super::*;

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

    pub(super) fn compute_child(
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
    pub(super) fn compute_own(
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
