//! The display list: the boxes in the order CSS 2.1 Appendix E paints them.
//!
//! Each stacking context paints its own background and border, then the contexts with a negative
//! `z-index`, the in-flow blocks, the floats, the positioned boxes with `z-index: auto` or `0` in
//! tree order, and the contexts with a positive `z-index`. A positioned box with `z-index: auto`
//! paints like a context of its own, but what stacks inside it belongs to the context above.
//! Text and inline content go between the floats and the positioned boxes.
//!
//! Clips, scroll frames and opacity groups are not nested the way the boxes are: a box is cut by
//! the overflow of its containing blocks, which an absolute box does not share with its parent. So
//! the painter keeps the stack of effects that is open and, before each box, closes and opens the
//! difference. A scroll frame is a `PushScroll` after the clip of the container: the items inside
//! are placed as if it were not scrolled, and the replay moves them.

use std::sync::Arc;

use verve_dom::Rect;

#[cfg(test)]
mod around_tests;
mod control;
mod repaint;
mod text;

pub(crate) use text::{EditableCaret, Text};

use crate::chunks::ChunkAssembler;
use crate::display_list::{
    Border, BorderImageItem, BoxItem, Chunk, DisplayList, Fill, FilterItem, ObjectFit, PaintItem,
    PaintItems, RasterSpec, StickyItem, TransformItem, VectorSpec,
};
use crate::effects::{BlendMode, FilterOp};
use crate::layout::Laid;
use crate::mask::MaskItem;
use crate::place::{Around, Placed, around, around_into, clips_in_frame, scrollport_box};
use crate::props::Position;
use crate::replaced::fit_rect;
use crate::svg::{Drawing, content_box};
use crate::tree::BoxTree;

/// What is open around the items being painted.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Effect {
    Clip(Rect, [f32; 4]),
    /// The content of a scroll frame, moved by the container's offset when replayed.
    Scroll(verve_dom::NodeId),
    /// A dynamic sticky frame, moved by its sticky offset on replay.
    Sticky(Box<StickyItem>),
    /// An opacity group, told apart by the stacking context that makes it.
    Opacity(f32, usize),
    /// A mask, told apart by the stacking context that makes it.
    Mask(Arc<MaskItem>, usize),
    /// A non-translation 2D affine transform in its enclosing scroll + sticky frames' space.
    Transform([f32; 6], Vec<verve_dom::NodeId>, Option<StickyItem>, usize),
    /// A `filter` effect group in its enclosing scroll + sticky frames' space.
    Filter(
        Rect,
        Vec<FilterOp>,
        Vec<verve_dom::NodeId>,
        Option<StickyItem>,
        usize,
    ),
    /// A `mix-blend-mode` compositing group.
    Blend(BlendMode, usize),
}

/// How a box takes part in its stacking context.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A stacking context at this `z-index`.
    Context(i32),
    /// A positioned box with `z-index: auto`: painted as a unit in tree order above the floats.
    Positioned,
    Flow,
}

#[derive(Default)]
struct Layers {
    below: Vec<(i32, usize)>,
    middle: Vec<usize>,
    above: Vec<(i32, usize)>,
}

/// Allows [`build_with_skip`] to reuse self-contained chunks whose DFS box subtree is completely
/// disjoint from a single mutated subtree range `[dirty.start .. dirty.end)`.
pub(crate) struct CleanSkip {
    pub dirty: std::ops::Range<usize>,
    pub ancestors: Vec<usize>,
}

impl CleanSkip {
    #[inline]
    fn is_clean(&self, index: usize) -> bool {
        !self.dirty.contains(&index) && !self.ancestors.contains(&index)
    }
}

/// One entry queued during `flow` for the text/scroller pass of `flow_with_floats`.
enum HolderEntry {
    Box(usize, Option<usize>),
    /// A clean top-level chunk whose phase-0 boxes were reused verbatim from `before`; its
    /// phase-2 text chunk can likewise be reused verbatim (or expanded on mismatch).
    Skipped {
        top: usize,
        node: verve_dom::NodeId,
    },
}

struct Painter<'a> {
    text: &'a Text<'a>,
    tree: &'a BoxTree,
    laid: &'a Laid,
    placed: &'a Placed,
    items: Vec<PaintItem>,
    rasters: Vec<RasterSpec>,
    /// The inline SVGs, by box.
    drawings: &'a std::collections::HashMap<usize, Drawing>,
    vectors: Vec<VectorSpec>,
    open: Vec<Effect>,
    /// The opacity groups and masks of the stacking contexts being painted, outermost first.
    groups: Vec<Effect>,
    outlines: Vec<usize>,
    /// The box whose background was given to the canvas.
    canvas_from: Option<usize>,
    /// Streaming chunk assembler for full builds (`None` during single-chunk repaints).
    stream: Option<ChunkAssembler<'a>>,
    /// Optional clean-subtree skip filter enabled on isolated subtree updates.
    clean_skip: Option<CleanSkip>,
    /// Whether any chunk boundary mark was seen during a single-chunk repaint.
    saw_mark: bool,
    /// What was open at the last mark: shared by the marks that have the same, which are most.
    entry: Arc<Vec<Effect>>,
    /// Reusable scratch buffers avoiding per-box heap allocations for `around` and `wanted`.
    around_buf: Vec<Around>,
    wanted_buf: Vec<Effect>,
    /// 最近一次的直接父盒与首个影响裁剪、滚动或 sticky 的祖先（或根）。
    cached_parent: Option<(usize, usize)>,
    cached_parent_around: Vec<Around>,
}

/// What a page paints: the chunk-segmented items back to front, chunk metadata, reuse counters,
/// and the gradients/SVGs they ask the renderer to rasterise.
pub(crate) struct Painted {
    pub items: PaintItems,
    pub chunks: Vec<Chunk>,
    pub rebuilt: usize,
    pub reused: usize,
    pub rasters: Vec<RasterSpec>,
    pub vectors: Vec<VectorSpec>,
}

/// The chunk-segmented items for the page, back to front, and what they ask of the shell,
/// optionally skipping clean top-level flow/text chunks disjoint from `clean_skip`.
pub(crate) fn build_with_skip(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    text: &Text,
    drawings: &std::collections::HashMap<usize, Drawing>,
    before: Option<&DisplayList>,
    clean_skip: Option<CleanSkip>,
) -> Painted {
    let Some(html) = tree.html else {
        return Painted {
            items: PaintItems::default(),
            chunks: Vec::new(),
            rebuilt: 0,
            reused: 0,
            rasters: Vec::new(),
            vectors: Vec::new(),
        };
    };
    let root = tree.boxes[html].node;
    let mut painter = Painter::new(
        tree,
        laid,
        placed,
        text,
        drawings,
        Some(ChunkAssembler::new(root, before)),
        clean_skip,
    );
    painter.canvas(html);
    painter.context(html);
    painter.enter(&[]);
    for &top_idx in &tree.top_layer {
        if painter.has_hidden_ancestor(top_idx) {
            continue;
        }
        painter.paint_backdrop(top_idx);
        painter.context(top_idx);
        painter.enter(&[]);
    }
    let assembler = painter.stream.take().expect("full build uses stream");
    let (items, chunks, rebuilt, reused) = assembler.finish(&mut painter.items);
    Painted {
        items,
        chunks,
        rebuilt,
        reused,
        rasters: painter.rasters,
        vectors: painter.vectors,
    }
}

/// The chunks of `before` that hold the boxes `looks`, painted again from the tree as it is now:
/// for each, its place in the list and its new items. `None` when one is not a chunk that can be
/// made alone (see [`repaint`]). With `with_text`, the text of each of them is painted again as
/// well: for boxes whose lines or places changed and not only their looks.
pub(crate) fn repaint_chunks(
    (tree, laid, placed): (&BoxTree, &Laid, &Placed),
    (text, drawings): (&Text, &std::collections::HashMap<usize, Drawing>),
    (looks, with_text): (&[usize], bool),
    before: &DisplayList,
) -> Option<Vec<(usize, Vec<PaintItem>)>> {
    repaint::repaint(
        Painter::new(tree, laid, placed, text, drawings, None, None),
        looks,
        before,
        with_text,
    )
}

impl<'a> Painter<'a> {
    fn new(
        tree: &'a BoxTree,
        laid: &'a Laid,
        placed: &'a Placed,
        text: &'a Text<'a>,
        drawings: &'a std::collections::HashMap<usize, Drawing>,
        stream: Option<ChunkAssembler<'a>>,
        clean_skip: Option<CleanSkip>,
    ) -> Self {
        Painter {
            text,
            tree,
            laid,
            placed,
            items: Vec::new(),
            rasters: Vec::new(),
            drawings,
            vectors: Vec::new(),
            open: Vec::new(),
            groups: Vec::new(),
            outlines: Vec::new(),
            canvas_from: None,
            stream,
            clean_skip,
            saw_mark: false,
            entry: Arc::default(),
            around_buf: Vec::new(),
            wanted_buf: Vec::new(),
            cached_parent: None,
            cached_parent_around: Vec::new(),
        }
    }
}

impl Painter<'_> {
    fn has_hidden_ancestor(&self, index: usize) -> bool {
        let mut cur = self.tree.boxes[index].flat_parent();
        while let Some(anc) = cur {
            if self.tree.boxes[anc].props.hides_content() {
                return true;
            }
            cur = self.tree.boxes[anc].flat_parent();
        }
        false
    }

    /// The root element's background, or the body's when the root has none, covers the whole
    /// window and is not painted again by the element.
    fn canvas(&mut self, html: usize) {
        let tree = self.tree;
        let body = (!tree.boxes[html].props.hides_content())
            .then_some(tree.body)
            .flatten();
        let source = [Some(html), body].into_iter().flatten().find(|index| {
            let paint = &tree.boxes[*index].props.paint;
            paint.background_color[3] > 0. || !paint.layers().is_empty()
        });
        let Some(source) = source else { return };
        let (width, height) = tree.outer_viewport;
        let paint = &tree.boxes[source].props.paint;
        let item = if paint.layers().is_empty() {
            BoxItem::solid(
                tree.boxes[source].node,
                Rect::new(0., 0., width, height),
                [0.; 4],
                paint.background_color,
            )
        } else {
            let (background, background_blend) = paint.fills_and_blends(
                [width, height],
                self.laid.padding[source],
                tree.outer_viewport,
                &mut self.rasters,
            );
            BoxItem::from_parts(
                tree.boxes[source].node,
                Rect::new(0., 0., width, height),
                [0.; 4],
                None,
                background,
                background_blend,
                Border::NONE,
                Vec::new(),
            )
        };
        self.canvas_from = Some(source);
        self.items.push(PaintItem::Box(Box::new(item)));
    }

    /// Paints the full-viewport `::backdrop` behind a Top Layer element (e.g. `<dialog showModal>`).
    fn paint_backdrop(&mut self, index: usize) {
        let node = self.tree.boxes[index].node;
        let (width, height) = self.tree.outer_viewport;
        let snapshot = self.text.snapshot;
        let fallback_color = if snapshot.dom.is_fullscreen(node) {
            [0., 0., 0., 1.]
        } else {
            [0., 0., 0., 0.1]
        };
        let (background, background_blend) = if let Some(pseudo) = snapshot
            .pseudo
            .get(&(node, verve_dom::css::PseudoElement::Backdrop))
        {
            let units = crate::value::Units::new(16., 16., snapshot.viewport);
            let paint = crate::paint_style::Paint::read(
                snapshot,
                None,
                Some(&pseudo.style),
                &units,
                [0., 0., 0., 1.],
            );
            let (fills, blends) = paint.fills_and_blends(
                [width, height],
                [0.; 4],
                (width, height),
                &mut self.rasters,
            );
            if fills.is_empty() {
                (vec![Fill::Color(fallback_color)], Vec::new())
            } else {
                (fills, blends)
            }
        } else {
            (vec![Fill::Color(fallback_color)], Vec::new())
        };
        self.items.push(PaintItem::Box(Box::new(BoxItem::from_parts(
            node,
            Rect::new(0., 0., width, height),
            [0.; 4],
            None,
            background,
            background_blend,
            Border::NONE,
            Vec::new(),
        ))));
    }

    fn kind(&self, index: usize) -> Kind {
        let node = &self.tree.boxes[index];
        let flex_item = node
            .flat_parent()
            .is_some_and(|parent| self.tree.boxes[parent].props.display.is_flex_or_grid());
        let props = &node.props;
        if props.is_stacking_context(flex_item) {
            let stacked = props.position.is_positioned() || flex_item;
            Kind::Context(props.z_index.filter(|_| stacked).unwrap_or(0))
        } else if matches!(props.position, Position::Relative | Position::Absolute) {
            Kind::Positioned
        } else {
            Kind::Flow
        }
    }

    /// Paints a stacking context: `index` and everything stacked inside it.
    fn context(&mut self, index: usize) {
        let opacity = self.tree.boxes[index].props.opacity;
        let groups = self.groups.len();
        if opacity < 1. {
            self.groups.push(Effect::Opacity(opacity, index));
        }
        if let Some(clip_mask) = self.clip_shape_mask_of(index) {
            self.groups.push(Effect::Mask(clip_mask, index));
        }
        if let Some(mask) = self.mask_of(index) {
            self.groups.push(Effect::Mask(mask, index));
        }
        if let Some(matrix) = self.placed.transform_of(index) {
            let (scrolls, sticky) = self.scrolls_and_sticky_of(index);
            self.groups
                .push(Effect::Transform(matrix, scrolls, sticky, index));
        }
        let paint = &self.tree.boxes[index].props.paint;
        if !paint.filters().is_empty() {
            let (scrolls, sticky) = self.scrolls_and_sticky_of(index);
            self.groups.push(Effect::Filter(
                self.placed.paint_rect[index],
                paint.filters().to_vec(),
                scrolls,
                sticky,
                index,
            ));
        }
        if paint.blend_mode != BlendMode::Normal {
            self.groups.push(Effect::Blend(paint.blend_mode, index));
        }
        // Outlines wait for the end of the context they are painted in, not of an inner one.
        let outer_outlines = std::mem::take(&mut self.outlines);
        self.paint_box(index);
        if self.tree.boxes[index].props.hides_content() {
            self.flush_outlines();
            self.outlines = outer_outlines;
            self.groups.truncate(groups);
            return;
        }
        let mut layers = Layers::default();
        self.gather(index, &mut layers);
        layers.below.sort_by_key(|(z, _)| *z);
        layers.above.sort_by_key(|(z, _)| *z);
        for (_, below) in layers.below {
            self.layer(below);
        }
        self.flow_with_floats(index);
        for middle in layers.middle {
            self.layer(middle);
        }
        for (_, above) in layers.above {
            self.layer(above);
        }
        self.flush_outlines();
        self.outlines = outer_outlines;
        self.scroller(index);
        self.groups.truncate(groups);
    }

    /// Enclosing scroll-frame nodes of box `index`, outermost first.
    fn scrolls_of(&self, index: usize) -> Vec<verve_dom::NodeId> {
        around(self.tree, self.laid, self.placed, index)
            .into_iter()
            .filter_map(|entry| match entry {
                Around::Scroll(node) => Some(node),
                Around::Clip(..) | Around::Sticky(_) => None,
            })
            .collect()
    }

    /// Enclosing scroll-frame nodes and optional dynamic sticky constraint of box `index`.
    fn scrolls_and_sticky_of(&self, index: usize) -> (Vec<verve_dom::NodeId>, Option<StickyItem>) {
        let mut scrolls = Vec::new();
        let mut sticky = None;
        for entry in around(self.tree, self.laid, self.placed, index) {
            match entry {
                Around::Scroll(node) => scrolls.push(node),
                Around::Sticky(spec) => sticky = Some(*spec),
                Around::Clip(..) => {}
            }
        }
        (scrolls, sticky)
    }

    /// A geometric `clip-path` (`polygon()`, `circle()`, `ellipse()`, `path()`) turned into a
    /// `MaskItem`, in the frame the box is in.
    fn clip_shape_mask_of(&self, index: usize) -> Option<Arc<MaskItem>> {
        let node = &self.tree.boxes[index];
        let spec = node.props.paint.clip_shape()?;
        let rect = self.placed.paint_rect[index];
        let scrolls = self.scrolls_of(index);
        Some(Arc::new(MaskItem::from_clip_shape(
            rect,
            scrolls,
            spec.resolve(rect),
        )))
    }

    /// The mask of the box `index`, in the frame it is in.
    fn mask_of(&mut self, index: usize) -> Option<Arc<MaskItem>> {
        let node = &self.tree.boxes[index];
        let style = node.props.paint.mask()?;
        let rect = self.placed.paint_rect[index];
        let scrolls = self.scrolls_of(index);
        Some(Arc::new(style.item(
            ([rect.x, rect.y], [rect.width, rect.height]),
            (node.props.paint.border().widths, self.laid.padding[index]),
            scrolls,
            &mut self.rasters,
            &mut self.vectors,
        )))
    }

    fn layer(&mut self, index: usize) {
        match self.kind(index) {
            Kind::Context(_) => self.context(index),
            Kind::Positioned | Kind::Flow => self.unit(index),
        }
    }

    /// Paints a box that is not a stacking context as a unit: itself, its in-flow blocks and its
    /// floats.
    fn unit(&mut self, index: usize) {
        self.paint_box(index);
        if self.tree.boxes[index].props.hides_content() {
            return;
        }
        self.flow_with_floats(index);
        self.scroller(index);
    }

    fn flow_with_floats(&mut self, index: usize) {
        let mut floats = Vec::new();
        let initial_top = self.chunk_top(index);
        let mut holders = vec![HolderEntry::Box(index, initial_top)];
        let mut saw_scroller = false;
        self.flow_entries(
            index,
            initial_top,
            &mut floats,
            &mut holders,
            &mut saw_scroller,
        );
        for float in floats {
            self.unit(float);
        }
        // The text and inline boxes of the blocks go over the floats, as CSS 2.1 Appendix E has it.
        let mut block: Option<usize> = None;
        let mut active_text_mark: Option<(usize, usize, usize, usize)> = None;
        let finish_text_mark =
            |painter: &mut Self, active: &mut Option<(usize, usize, usize, usize)>| {
                if let Some((r0, v0, o0, m0)) = active.take()
                    && let Some(stream) = painter.stream.as_mut()
                {
                    let safe = painter.rasters.len() == r0
                        && painter.vectors.len() == v0
                        && painter.outlines.len() == o0
                        && stream.chunks_len() == m0;
                    stream.set_current_skip_safe(safe);
                }
            };
        for entry in &holders {
            match *entry {
                HolderEntry::Box(holder, top) => {
                    if top != block {
                        finish_text_mark(self, &mut active_text_mark);
                        block = top;
                        let target = top.unwrap_or(index);
                        self.mark(target, 2);
                        if top.is_some()
                            && let Some(stream) = self.stream.as_ref()
                        {
                            active_text_mark = Some((
                                self.rasters.len(),
                                self.vectors.len(),
                                self.outlines.len(),
                                stream.chunks_len(),
                            ));
                        }
                    }
                    self.inline_content(holder);
                }
                HolderEntry::Skipped { top, node } => {
                    finish_text_mark(self, &mut active_text_mark);
                    block = Some(top);
                    let id = crate::display_list::ChunkId {
                        node,
                        phase: 2,
                        ordinal: 0,
                    };
                    let reused = if let Some(stream) = self.stream.as_mut() {
                        if let Some((old_idx, exit_open)) =
                            stream.find_reusable_chunk(id, &self.open)
                        {
                            stream.emit_reused(&mut self.items, old_idx);
                            self.open = (*exit_open).clone();
                            self.cached_parent = None;
                            true
                        } else {
                            !stream.has_old_chunk(id)
                        }
                    } else {
                        false
                    };
                    if !reused {
                        self.mark(top, 2);
                        let mut fallback = Vec::new();
                        self.collect_flow_boxes(top, &mut fallback);
                        for h in fallback {
                            self.inline_content(h);
                        }
                    }
                }
            }
        }
        finish_text_mark(self, &mut active_text_mark);
        self.mark(index, 3);
        // A scroller's bars go over everything inside it, its text too: innermost first.
        for entry in holders.iter().skip(1).rev() {
            if let HolderEntry::Box(holder, _) = *entry {
                self.scroller(holder);
            }
        }
    }

    fn collect_flow_boxes(&self, box_idx: usize, out: &mut Vec<usize>) {
        if self.tree.boxes[box_idx].props.hides_content() {
            return;
        }
        out.push(box_idx);
        for &child in self.tree.children(box_idx) {
            let child = child as usize;
            if self.tree.boxes[child].props.top_layer
                || self.kind(child) != Kind::Flow
                || self.tree.boxes[child].props.float
            {
                continue;
            }
            self.collect_flow_boxes(child, out);
        }
    }

    /// The in-flow, non-positioned descendants of `parent`, painted in tree order; floats are
    /// set aside for after (used by single-chunk `repaint`).
    fn flow(
        &mut self,
        parent: usize,
        chunk_top: Option<usize>,
        floats: &mut Vec<usize>,
        holders: &mut Vec<(usize, Option<usize>)>,
    ) {
        let tree = self.tree;
        let chunked = self.is_chunk_parent(parent);
        for &child in tree.children(parent) {
            let child = child as usize;
            if tree.boxes[child].props.top_layer || self.kind(child) != Kind::Flow {
                continue;
            }
            if tree.boxes[child].props.float {
                floats.push(child);
                continue;
            }
            let child_top = if chunked { Some(child) } else { chunk_top };
            if chunked {
                self.mark(child, 0);
            }
            self.paint_box(child);
            if tree.boxes[child].props.hides_content() {
                continue;
            }
            holders.push((child, child_top));
            self.flow(child, child_top, floats, holders);
        }
        if chunked {
            self.mark(parent, 1);
        }
    }

    /// Full-build version of [`Self::flow`] that tracks `skip_safe` metadata on top-level chunks
    /// and skips clean subtrees in O(1) when [`Self::clean_skip`] is active.
    fn flow_entries(
        &mut self,
        parent: usize,
        chunk_top: Option<usize>,
        floats: &mut Vec<usize>,
        holders: &mut Vec<HolderEntry>,
        saw_impure: &mut bool,
    ) {
        let tree = self.tree;
        let chunked = self.is_chunk_parent(parent);
        for &child in tree.children(parent) {
            let child = child as usize;
            if tree.boxes[child].props.top_layer || self.kind(child) != Kind::Flow {
                *saw_impure = true;
                continue;
            }
            if tree.boxes[child].props.float {
                *saw_impure = true;
                floats.push(child);
                continue;
            }
            let child_top = if chunked { Some(child) } else { chunk_top };
            if chunked
                && self
                    .clean_skip
                    .as_ref()
                    .is_some_and(|cs| cs.is_clean(child))
                && let Some(stream) = self.stream.as_mut()
            {
                let child_node = tree.boxes[child].node;
                let id = crate::display_list::ChunkId {
                    node: child_node,
                    phase: 0,
                    ordinal: 0,
                };
                if let Some((old_idx, exit_open)) = stream.find_reusable_chunk(id, &self.open) {
                    stream.emit_reused(&mut self.items, old_idx);
                    self.open = (*exit_open).clone();
                    self.cached_parent = None;
                    holders.push(HolderEntry::Skipped {
                        top: child,
                        node: child_node,
                    });
                    continue;
                }
            }
            let track = if chunked {
                self.mark(child, 0);
                self.stream.as_ref().map(|s| {
                    (
                        self.rasters.len(),
                        self.vectors.len(),
                        self.outlines.len(),
                        floats.len(),
                        s.chunks_len(),
                    )
                })
            } else {
                None
            };
            let hides = tree.boxes[child].props.hides_content();
            let mut child_impure = !hides && self.placed.scrollers.contains_key(&(child as u32));
            self.paint_box(child);
            if !hides {
                holders.push(HolderEntry::Box(child, child_top));
                self.flow_entries(child, child_top, floats, holders, &mut child_impure);
            }
            *saw_impure |= child_impure;
            if let Some((r0, v0, o0, f0, m0)) = track
                && let Some(stream) = self.stream.as_mut()
            {
                let safe = !child_impure
                    && self.rasters.len() == r0
                    && self.vectors.len() == v0
                    && self.outlines.len() == o0
                    && floats.len() == f0
                    && stream.chunks_len() == m0;
                stream.set_current_skip_safe(safe);
            }
        }
        if chunked {
            self.mark(parent, 1);
        }
    }

    /// Whether the blocks inside `index` are chunks of their own: the content of a scroll
    /// container or the page is a long list of them, and one of them changes at a time.
    /// Also unwraps single-child normal-flow wrapper chains (e.g. `<div id="root">`) up to 8
    /// levels deep when they lead to a multi-child list container, preventing an entire page from
    /// collapsing into one giant chunk.
    fn is_chunk_parent(&self, index: usize) -> bool {
        if self.placed.is_frame(index) || Some(index) == self.tree.body {
            return true;
        }
        if self.tree.boxes[index].anonymous
            || self.tree.boxes[index].props.float
            || self.kind(index) != Kind::Flow
            || self.tree.children(index).len() < 2
        {
            return false;
        }
        let mut cur = index;
        for _ in 0..8 {
            let Some(parent) = self.tree.boxes[cur].flat_parent() else {
                return false;
            };
            if self.tree.children(parent).len() != 1 {
                return false;
            }
            if self.placed.is_frame(parent) || Some(parent) == self.tree.body {
                return true;
            }
            let p = &self.tree.boxes[parent];
            if p.anonymous || p.props.float || self.kind(parent) != Kind::Flow {
                return false;
            }
            cur = parent;
        }
        false
    }

    /// The block inside a chunk parent that holds `index`, if it is inside one.
    fn chunk_top(&self, index: usize) -> Option<usize> {
        let mut at = index;
        while let Some(parent) = self.tree.boxes[at].flat_parent() {
            if self.is_chunk_parent(parent) {
                return Some(at);
            }
            at = parent;
        }
        None
    }

    /// The next item begins a chunk.
    fn mark(&mut self, index: usize, phase: u8) {
        if *self.entry != self.open {
            self.entry = Arc::new(self.open.clone());
        }
        let node = self.tree.boxes[index].node;
        if let Some(stream) = &mut self.stream {
            stream.mark(&mut self.items, node, phase, Arc::clone(&self.entry));
        } else {
            self.saw_mark = true;
        }
    }

    /// Sorts the stacked descendants of `parent` into the layers of the context above them.
    fn gather(&self, parent: usize, layers: &mut Layers) {
        if self.tree.boxes[parent].props.hides_content() {
            return;
        }
        for &child in self.tree.children(parent) {
            let child = child as usize;
            if self.tree.boxes[child].props.top_layer {
                continue;
            }
            match self.kind(child) {
                Kind::Context(z) if z < 0 => layers.below.push((z, child)),
                Kind::Context(z) if z > 0 => layers.above.push((z, child)),
                Kind::Context(_) => layers.middle.push(child),
                Kind::Positioned => {
                    layers.middle.push(child);
                    self.gather(child, layers);
                }
                Kind::Flow => self.gather(child, layers),
            }
        }
    }

    /// Populates a cached or scratch `Around` slice for `index` without heap allocation on repeat hits.
    pub(super) fn fill_around_of(&mut self, index: usize) -> bool {
        let node = &self.tree.boxes[index];
        if let Some(parent) = node.parent()
            && Some(index) != self.tree.html
            && node.props.paint.clip_path().is_none()
            && !node.props.rendered_legend
            && self.placed.dynamic_sticky_of(index).is_none()
        {
            // 同一裁剪链下的兄弟分支可以共用结果。只跨过不改变 around_into
            // 输出的包含块，保留边界下的最后一层，避免在未命中时重复走这段路径。
            let mut child = index;
            let mut at = parent;
            loop {
                if let Some((last, boundary)) = self.cached_parent
                    && (at == last || at == boundary)
                {
                    self.cached_parent = Some((parent, boundary));
                    return true;
                }
                let ancestor = &self.tree.boxes[at];
                let Some(next) = ancestor.parent() else { break };
                if Some(at) == self.tree.html
                    || ancestor.props.rendered_legend
                    || ancestor.props.clips()
                    || ancestor.props.paint.clip_path().is_some()
                    || self.placed.dynamic_sticky_of(at).is_some()
                {
                    break;
                }
                child = at;
                at = next;
            }
            around_into(
                self.tree,
                self.laid,
                self.placed,
                child,
                &mut self.cached_parent_around,
            );
            self.cached_parent = Some((parent, at));
            return true;
        }
        around_into(
            self.tree,
            self.laid,
            self.placed,
            index,
            &mut self.around_buf,
        );
        false
    }

    /// Paints one box's own background, border and shadows, and its hitbox.
    fn paint_box(&mut self, index: usize) {
        let tree = self.tree;
        let node = &tree.boxes[index];
        let rect = self.placed.paint_rect[index];
        if node.anonymous || rect.width <= 0. || rect.height <= 0. || !node.props.input.visible {
            return;
        }
        let use_cached = self.fill_around_of(index);
        let around_slice = if use_cached {
            self.cached_parent_around.as_slice()
        } else {
            self.around_buf.as_slice()
        };
        let visible = visible_part(rect, clips_in_frame(around_slice));
        if visible.is_none() && node.props.paint.shadows().is_empty() {
            return;
        }
        self.open_current_around(use_cached);
        let paint = &node.props.paint;
        // The legend of a fieldset stands in front of its border, which starts lower for it.
        let (shown, gap) = crate::fieldset::painted(rect, tree.taffy.legend(node.taffy));
        let (radii, radii_y) = paint.radii_xy(shown.width, shown.height);
        if !paint.backdrop_filters().is_empty() {
            self.items.push(PaintItem::BackdropFilter {
                bounds: shown,
                radii,
                filters: paint.backdrop_filters().to_vec(),
            });
        }
        let (background_color, background, background_blend) =
            if self.canvas_from == Some(index) || paint.clip_text {
                ([0.; 4], Vec::new(), Vec::new())
            } else if paint.layers().is_empty() {
                (paint.background_color, Vec::new(), Vec::new())
            } else {
                let (fills, blends) = paint.fills_and_blends(
                    [shown.width, shown.height],
                    self.laid.padding[index],
                    self.tree.viewport,
                    &mut self.rasters,
                );
                ([0.; 4], fills, blends)
            };
        self.push_box_and_border_image(
            index,
            (shown, gap),
            (radii, radii_y),
            background_color,
            background,
            background_blend,
        );
        if !node.props.hides_content() {
            self.picture(index, rect, radii, radii_y);
            self.control(index, rect);
            self.marker(index, rect);
        }
        if paint.outline().is_some() {
            self.outlines.push(index);
        }
        if node.props.input.pointer_events
            && let Some(bounds) = visible
        {
            self.items.push(PaintItem::Hitbox {
                node: node.pseudo_of().unwrap_or(node.node),
                bounds,
                cursor: node.props.input.cursor,
                app_region: node.props.input.app_region,
            });
        }
    }

    /// The background, shadows and border of a box, the last not where the `gap` is.
    fn push_box_and_border_image(
        &mut self,
        index: usize,
        (rect, gap): (Rect, Option<Rect>),
        (radii, radii_y): ([f32; 4], Option<[f32; 4]>),
        background_color: [f32; 4],
        background: Vec<Fill>,
        background_blend: Vec<BlendMode>,
    ) {
        let node = &self.tree.boxes[index];
        let paint = &node.props.paint;
        let border = paint.border();
        let border_img = paint.border_image().and_then(|spec| {
            let (bounds, widths) = spec.resolve_geometry(rect, border.widths);
            if !widths.iter().any(|w| *w > 0.) && !spec.fill_center {
                return None;
            }
            let (fill, slice) =
                spec.resolve_fill([bounds.width, bounds.height], &mut self.rasters)?;
            Some(PaintItem::BorderImage(Box::new(BorderImageItem {
                node: node.node,
                bounds,
                widths,
                fill,
                slice,
                fill_center: spec.fill_center,
                repeat: spec.repeat,
            })))
        });
        let box_border = if border_img.is_some() {
            Border::NONE
        } else {
            border.clone()
        };
        let cut = gap.filter(|_| border_img.is_some() || box_border.is_visible());
        let border_item = cut.map(|_| {
            border_img.clone().unwrap_or_else(|| {
                PaintItem::Box(Box::new(BoxItem::from_solid_and_parts(
                    node.node,
                    rect,
                    radii,
                    radii_y,
                    [0.; 4],
                    Vec::new(),
                    Vec::new(),
                    box_border.clone(),
                    Vec::new(),
                )))
            })
        });
        let box_border = if cut.is_some() {
            Border::NONE
        } else {
            box_border
        };
        if background_color[3] > 0.
            || !background.is_empty()
            || box_border.is_visible()
            || !paint.shadows().is_empty()
        {
            let item = if background.is_empty() {
                BoxItem::from_solid_and_parts(
                    node.node,
                    rect,
                    radii,
                    radii_y,
                    background_color,
                    background,
                    background_blend,
                    box_border,
                    paint.shadows().to_vec(),
                )
            } else {
                BoxItem::from_parts(
                    node.node,
                    rect,
                    radii,
                    radii_y,
                    background,
                    background_blend,
                    box_border,
                    paint.shadows().to_vec(),
                )
            };
            self.items.push(PaintItem::Box(Box::new(item)));
        }
        if let (Some(gap), Some(item)) = (cut, border_item) {
            for bounds in crate::fieldset::pieces_round(rect, gap) {
                self.items.push(PaintItem::PushClip {
                    bounds,
                    radii: [0.; 4],
                });
                self.items.push(item.clone());
                self.items.push(PaintItem::PopClip);
            }
        } else if let Some(item) = border_img {
            self.items.push(item);
        }
        if !node.props.hides_content()
            && let Some(mc) = node.props.multicol()
            && mc.rule_width > 0.
            && mc.rule_style != crate::display_list::BorderLine::None
            && mc.rule_color[3] > 0.
        {
            self.paint_column_rules(index, self.placed.paint_rect[index], mc);
        }
    }

    /// Draws CSS Multi-column `column-rule` vertical separators centered inside each column gap.
    fn paint_column_rules(&mut self, index: usize, rect: Rect, mc: crate::props_anchor::MultiCol) {
        let taffy_node = self.tree.boxes[index].taffy;
        let Some((cols, _)) = self.tree.taffy.grid_tracks(taffy_node) else {
            return;
        };
        let cols = &cols.sizes;
        if cols.len() < 2 {
            return;
        }
        let [bt, _, bb, bl] = self.laid.border[index];
        let [pt, _, pb, pl] = self.laid.padding[index];
        let content_y = rect.y + bt + pt;
        let content_h = (rect.height - bt - bb - pt - pb).max(0.);
        if content_h <= 0. {
            return;
        }
        let mut x = rect.x + bl + pl;
        let node_id = self.tree.boxes[index].node;
        for col_w in &cols[..cols.len() - 1] {
            let rule_x = x + col_w + (mc.gap - mc.rule_width) * 0.5;
            let rule_rect = Rect::new(rule_x, content_y, mc.rule_width, content_h);
            let rule_border = Border {
                widths: [0., 0., 0., mc.rule_width],
                colors: [mc.rule_color; 4],
                styles: [
                    crate::display_list::BorderLine::None,
                    crate::display_list::BorderLine::None,
                    crate::display_list::BorderLine::None,
                    mc.rule_style,
                ],
            };
            self.items
                .push(PaintItem::Box(Box::new(BoxItem::from_solid_and_parts(
                    node_id,
                    rule_rect,
                    [0.; 4],
                    None,
                    [0.; 4],
                    Vec::new(),
                    Vec::new(),
                    rule_border,
                    Vec::new(),
                ))));
            x += col_w + mc.gap;
        }
    }

    /// The `outside` marker of a list item: at the start edge of its content, on the baseline of
    /// the first line there is in it. It is no part of the layout, so no box moves for it, and a
    /// box that changes its looks paints it again with the rest.
    fn marker(&mut self, index: usize, rect: Rect) {
        if !self.tree.markers.contains_key(&index) {
            return;
        }
        // The marker is a child of its item: an item that clips (`overflow: hidden`) clips it to
        // its padding box, which is where it is not, unless the padding is wide enough
        // (Electron 39.8.10 draws no marker for `li { overflow: hidden }`).
        let clipped = self.tree.boxes[index].props.clips() && Some(index) != self.tree.html;
        if clipped {
            let inside = self.content_around(index);
            self.open_around(&inside);
        }
        self.place_marker(index, rect);
        if clipped {
            let outside = around(self.tree, self.laid, self.placed, index);
            self.open_around(&outside);
        }
    }

    fn place_marker(&mut self, index: usize, rect: Rect) {
        let Some(marker) = self.tree.markers.get(&index) else {
            return;
        };
        let [top, right, _, left] = self.laid.around_lines(index);
        let first_line = self.tree.inline[index]
            .as_ref()
            .and_then(|layout| layout.lines.first());
        let from = rect.x + left + first_line.map_or(0., |l| l.rect.x);
        let to = first_line.map_or(rect.x + rect.width - right, |l| {
            rect.x + left + l.rect.x + l.rect.width
        });
        let baseline = self
            .first_baseline(index)
            .unwrap_or(rect.y + top + marker.baseline);
        if let Some(bullet) = marker.bullet {
            let x = bullet.outside_at(from, to);
            self.items
                .extend(bullet.items(marker.node, marker.color, x, baseline));
        } else if !marker.run.glyphs.is_empty() {
            let x = if marker.rtl {
                to
            } else {
                from - marker.run.width
            };
            self.items.push(PaintItem::Glyphs {
                node: marker.node,
                origin: [x, baseline],
                font: marker.run.font,
                size: marker.run.size,
                color: marker.color,
                glyphs: Arc::clone(&marker.run.glyphs).into(),
                orientation: crate::display_list::GlyphOrientation::Horizontal,
            });
        }
    }

    /// Where the baseline of the first line in box `index` is, in the space of the page: its own
    /// first line, or the first one in a box inside it that is in the flow.
    fn first_baseline(&self, index: usize) -> Option<f32> {
        let tree = self.tree;
        if let Some(line) = tree.inline[index]
            .as_ref()
            .and_then(|layout| layout.lines.first())
        {
            let paint = self.placed.paint_rect[index];
            let [top, ..] = self.laid.around_lines(index);
            return Some(paint.y + top + line.baseline);
        }
        tree.children(index).iter().find_map(|&child| {
            let child = child as usize;
            let props = &tree.boxes[child].props;
            let in_flow =
                !props.float && !props.position.is_out_of_flow() && !tree.boxes[child].atomic;
            if in_flow {
                self.first_baseline(child)
            } else {
                None
            }
        })
    }

    /// The picture of a replaced element, fitted into its content box.
    fn picture(&mut self, index: usize, rect: Rect, radii: [f32; 4], radii_y: Option<[f32; 4]>) {
        let node = &self.tree.boxes[index];
        let drawing = self.drawings.get(&index);
        let picture = node.props.picture();
        if drawing.is_none() && picture.is_none() {
            return;
        }
        let content = content_box(rect, self.laid, index);
        if content.width <= 0. || content.height <= 0. {
            return;
        }
        if let Some(drawing) = drawing {
            // Two copies of one icon are one drawing.
            if !self.vectors.iter().any(|spec| spec.key == drawing.key) {
                self.vectors.push(VectorSpec {
                    key: drawing.key,
                    source: std::sync::Arc::clone(&drawing.source),
                });
            }
            self.items.push(PaintItem::Image {
                node: node.node,
                bounds: content,
                clip: content,
                image: drawing.key,
                fit: ObjectFit::Fill,
                frame: 0,
            });
            return;
        }
        let Some(picture) = picture else {
            return;
        };
        if picture.natural.contains(&0.) {
            return;
        }
        let bounds = fit_rect(picture.fit, picture.natural, content, picture.position);
        match picture.kind {
            crate::replaced::ReplacedKind::Picture(image) => {
                // 圆角按边框盒缩放后再扣除边框和内边距。object-fit 可以改变图片大小，
                // 但裁剪始终以内容盒为准，不影响已画的边框或随后的兄弟元素。
                let inner = if radii == [0.; 4] {
                    [0.; 4]
                } else {
                    let border = self.laid.border[index];
                    let padding = self.laid.padding[index];
                    let inset = |side: usize| border[side] + padding[side];
                    let y = radii_y.unwrap_or(radii);
                    // PushClip 每角只有一个半径，与滚动区域一样取内缘两轴的较小值。
                    std::array::from_fn(|i| {
                        let dx = inset([3, 1, 1, 3][i]);
                        let dy = inset([0, 0, 2, 2][i]);
                        (radii[i] - dx).min(y[i] - dy).max(0.)
                    })
                };
                let rounded = inner != [0.; 4];
                if rounded {
                    self.items.push(PaintItem::PushClip {
                        bounds: content,
                        radii: inner,
                    });
                }
                self.items.push(PaintItem::Image {
                    node: node.node,
                    bounds,
                    clip: content,
                    image,
                    fit: picture.fit,
                    frame: 0,
                });
                if rounded {
                    self.items.push(PaintItem::PopClip);
                }
            }
            crate::replaced::ReplacedKind::Video => self.items.push(PaintItem::Video {
                node: node.node,
                bounds,
                clip: content,
                fit: picture.fit,
            }),
        }
    }

    /// Paints the outlines that waited for the end of their context.
    fn flush_outlines(&mut self) {
        let tree = self.tree;
        for index in std::mem::take(&mut self.outlines) {
            let node = &tree.boxes[index];
            let Some(outline) = node.props.paint.outline() else {
                continue;
            };
            let around = around(tree, self.laid, self.placed, index);
            self.open_around(&around);
            let rect = self.placed.paint_rect[index];
            let grow = outline.offset + outline.width;
            let line = outline.line;
            let radii = node
                .props
                .paint
                .radii(rect.width, rect.height)
                .map(|radius| {
                    if radius > 0. {
                        radius + grow
                    } else if outline.auto {
                        2.
                    } else {
                        0.
                    }
                });
            self.items
                .push(PaintItem::Box(Box::new(BoxItem::from_solid_and_parts(
                    node.node,
                    Rect::new(
                        rect.x - grow,
                        rect.y - grow,
                        rect.width + 2. * grow,
                        rect.height + 2. * grow,
                    ),
                    radii,
                    None,
                    [0.; 4],
                    Vec::new(),
                    Vec::new(),
                    Border {
                        widths: [outline.width; 4],
                        colors: [outline.color; 4],
                        styles: [line; 4],
                    },
                    Vec::new(),
                ))));
        }
    }

    /// The scrollbars' place for a box that is a frame; the scroll offset is read from here.
    fn scroller(&mut self, index: usize) {
        let tree = self.tree;
        let node = &tree.boxes[index];
        if !self.placed.is_frame(index) || !node.props.input.visible {
            return;
        }
        let around = around(tree, self.laid, self.placed, index);
        self.open_around(&around);
        let page = Some(index) == tree.html;
        let (viewport, gutters) = if page {
            (tree.viewport_rect(), tree.viewport_gutters)
        } else {
            (
                scrollport_box(tree, self.laid, self.placed.paint_rect[index], index).0,
                self.laid.gutters(index),
            )
        };
        let scrollbar_style = node.props.paint.scrollbar();
        let scrollbar = scrollbar_style.map_or(node.props.input.scrollbar, |s| {
            s.width != crate::display_list::ScrollbarWidth::None
        });
        let scrollbar_style = if gutters == [0.; 4] {
            scrollbar_style
        } else {
            let mut style = scrollbar_style.unwrap_or_default();
            style.gutters = gutters;
            style.tracks_on_start = crate::layout::scrollbar_tracks_on_start(tree, index);
            style.hidden_tracks = tree
                .scroll_overflow(index)
                .map(|clip| !matches!(clip, crate::props::Clip::Auto | crate::props::Clip::Scroll));
            Some(style)
        };
        self.items.push(PaintItem::Scroller {
            node: node.node,
            viewport,
            content: self.placed.content_of(index),
            back: crate::place::scrolls_back_at(tree, index),
            scrollbar,
            scrollbar_style: scrollbar_style.map(Box::new),
        });
    }

    /// 相邻盒子通常共享完整效果栈。直接比较借用的值，避免为每个盒子
    /// 复制变换、滤镜中的滚动链和 sticky 约束。层叠上下文也必须相同。
    fn already_open(open: &[Effect], groups: &[Effect], around: &[Around]) -> bool {
        if open.len() != groups.len() + around.len() {
            return false;
        }
        let (prefix, suffix) = open.split_at(groups.len());
        prefix == groups
            && suffix.iter().zip(around).all(|pair| match pair {
                (Effect::Clip(a, ra), Around::Clip(b, rb)) => a == b && ra == rb,
                (Effect::Scroll(a), Around::Scroll(b)) => a == b,
                (Effect::Sticky(a), Around::Sticky(b)) => a == b,
                _ => false,
            })
    }

    /// Opens effects for the slice held in either `cached_parent_around` (`use_cached`) or `around_buf`.
    fn open_current_around(&mut self, use_cached: bool) {
        let src = if use_cached {
            self.cached_parent_around.as_slice()
        } else {
            self.around_buf.as_slice()
        };
        if Self::already_open(&self.open, &self.groups, src) {
            return;
        }
        let mut wanted = std::mem::take(&mut self.wanted_buf);
        wanted.clear();
        wanted.extend(self.groups.iter().cloned());
        wanted.extend(src.iter().map(|entry| match entry {
            Around::Clip(rect, radii) => Effect::Clip(*rect, *radii),
            Around::Scroll(node) => Effect::Scroll(*node),
            Around::Sticky(spec) => Effect::Sticky(spec.clone()),
        }));
        self.enter(&wanted);
        self.wanted_buf = wanted;
    }

    /// Opens what the items of a box need around them: the opacity groups being painted, then
    /// the clips and scroll frames of its containing blocks.
    fn open_around(&mut self, around: &[Around]) {
        if Self::already_open(&self.open, &self.groups, around) {
            return;
        }
        let mut wanted = std::mem::take(&mut self.wanted_buf);
        wanted.clear();
        wanted.extend(self.groups.iter().cloned());
        wanted.extend(around.iter().map(|entry| match entry {
            Around::Clip(rect, radii) => Effect::Clip(*rect, *radii),
            Around::Scroll(node) => Effect::Scroll(*node),
            Around::Sticky(spec) => Effect::Sticky(spec.clone()),
        }));
        self.enter(&wanted);
        self.wanted_buf = wanted;
    }

    /// Closes the effects that are open and not wanted, and opens the wanted ones that are not.
    fn enter(&mut self, wanted: &[Effect]) {
        let shared = self
            .open
            .iter()
            .zip(wanted)
            .take_while(|(a, b)| a == b)
            .count();
        while self.open.len() > shared {
            match self.open.pop() {
                Some(Effect::Clip(..)) => self.items.push(PaintItem::PopClip),
                Some(Effect::Scroll(_)) => self.items.push(PaintItem::PopScroll),
                Some(Effect::Sticky(_)) => self.items.push(PaintItem::PopSticky),
                Some(Effect::Opacity(..)) => self.items.push(PaintItem::PopOpacity),
                Some(Effect::Mask(..)) => self.items.push(PaintItem::PopMask),
                Some(Effect::Transform(..)) => self.items.push(PaintItem::PopTransform),
                Some(Effect::Filter(..)) => self.items.push(PaintItem::PopFilter),
                Some(Effect::Blend(..)) => self.items.push(PaintItem::PopBlendMode),
                None => break,
            }
        }
        for effect in &wanted[shared..] {
            self.items.push(match effect {
                Effect::Clip(bounds, radii) => PaintItem::PushClip {
                    bounds: *bounds,
                    radii: *radii,
                },
                Effect::Scroll(node) => PaintItem::PushScroll { node: *node },
                Effect::Sticky(spec) => PaintItem::PushSticky(spec.clone()),
                Effect::Opacity(opacity, box_idx) => PaintItem::PushOpacity {
                    node: self.tree.boxes[*box_idx].node,
                    opacity: *opacity,
                },
                Effect::Mask(mask, _) => PaintItem::PushMask(Arc::clone(mask)),
                Effect::Transform(matrix, scrolls, sticky, _) => {
                    PaintItem::PushTransform(Box::new(TransformItem {
                        matrix: *matrix,
                        scrolls: scrolls.clone(),
                        sticky: sticky.clone(),
                    }))
                }
                Effect::Filter(bounds, filters, scrolls, sticky, _) => {
                    PaintItem::PushFilter(Box::new(FilterItem {
                        bounds: *bounds,
                        filters: filters.clone(),
                        scrolls: scrolls.clone(),
                        sticky: sticky.clone(),
                    }))
                }
                Effect::Blend(mode, _) => PaintItem::PushBlendMode(*mode),
            });
            self.open.push(effect.clone());
        }
    }
}

/// The part of `rect` that every clip leaves; `None` when nothing of it shows.
fn visible_part(rect: Rect, clips: impl Iterator<Item = (Rect, [f32; 4])>) -> Option<Rect> {
    let mut part = rect;
    for (clip, _) in clips {
        part = part.intersection(&clip)?;
    }
    (part.width > 0. && part.height > 0.).then_some(part)
}

#[test]
fn adjacent_boxes_share_only_identical_effect_stacks() {
    let rect = Rect::new(1., 2., 100., 80.);
    let open = [
        Effect::Opacity(0.5, 3),
        Effect::Scroll(7),
        Effect::Clip(rect, [2.; 4]),
    ];
    let around = [Around::Scroll(7), Around::Clip(rect, [2.; 4])];
    let groups = &open[..1];
    assert!(Painter::already_open(&open, groups, &around));
    assert!(!Painter::already_open(
        &open,
        &[Effect::Opacity(0.5, 4)],
        &around
    ));
    assert!(!Painter::already_open(&open, groups, &around[..1]));
    assert!(!Painter::already_open(
        &open,
        groups,
        &[Around::Scroll(8), around[1].clone()]
    ));
    assert!(!Painter::already_open(
        &open,
        groups,
        &[Around::Scroll(7), Around::Clip(rect, [0.; 4])]
    ));
}
