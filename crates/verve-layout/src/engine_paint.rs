//! Display-list painting, chunk repainting, scroll fast paths, selection, SVG materialization,
//! and memory reporting for [`LayoutEngine`].

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use verve_dom::css::{ScrollAxis, ScrollSource, Style};
use verve_dom::{NodeId, Rect, Snapshot, SvgBox};

use crate::chunks;
use crate::display_list::DisplayList;
use crate::engine::{LayoutEngine, Located, Selection, State, next_revision, settled};
use crate::engine_helpers::{
    editable_caret, is_editable_focus, list_changed, list_for, placements, rects_of, scroll_table,
};
use crate::inline::query::{self, Placement, View};
use crate::layout::Laid;
use crate::paint::{self, Text};
use crate::place::{self, Placed, ScrollMap, place};
use crate::svg::{self, Drawing};
use crate::trace;
use crate::tree::BoxTree;

pub(crate) mod translation;

/// Placement output computed when materializing a deferred display list.
struct ResolvedPlacement {
    placed: Arc<Placed>,
    scroller_offsets: ScrollMap,
    blocks: Option<Vec<Placement>>,
    located: Option<OnceLock<Located>>,
}

impl LayoutEngine {
    /// Repaints the boxes in `looks` whose appearance changed. When every changed box sits in a
    /// chunk that can be painted alone (`calm` says the change keeps what the painter keeps
    /// outside them) and nothing moved, only those chunks are made again, and no box is placed
    /// again; otherwise [`LayoutEngine::replace`]. Answers whether the list changed.
    pub(crate) fn repaint(
        &mut self,
        looks: &[usize],
        calm: bool,
        canvas_only: bool,
        opacity_only: bool,
        moved: bool,
    ) -> bool {
        let _span = trace::span("layout", "repaint");
        if canvas_only
            && !moved
            && let Some(changed) = self.repaint_canvases(looks)
        {
            return changed;
        }
        if opacity_only
            && !moved
            && let Some(changed) = self.repaint_opacities(looks)
        {
            return changed;
        }
        if calm && let Some(changed) = self.repaint_chunks(looks, moved) {
            return changed;
        }
        // The boxes are placed again, but a change of looks and offsets that are the ones they
        // were placed with put every box where it was: that is no move for whoever keeps rects.
        let was = self.stats.moved;
        let changed = self.replace();
        if !moved {
            self.stats.moved = was;
        }
        changed
    }

    /// Fast path for same-size `<canvas>` frame commits: updates `PaintItem::Image` keys in place
    /// and bumps only the affected chunks' revisions without running `place()` or `paint::build()`.
    fn repaint_canvases(&mut self, looks: &[usize]) -> Option<bool> {
        let state = self.state.as_ref()?;
        let list_ref = state.list.as_ref()?;
        if state.painted_stale || looks.is_empty() {
            return None;
        }
        let mut updates: Vec<(NodeId, crate::display_list::ImageKey)> =
            Vec::with_capacity(looks.len());
        for &index in looks {
            let box_node = state.tree.boxes.get(index)?;
            let picture = box_node.props.picture()?;
            let crate::replaced::ReplacedKind::Picture(new_key) = picture.kind else {
                return None;
            };
            crate::images::canvas_slot(new_key)?;
            updates.push((box_node.node, new_key));
        }
        let mut matched_nodes = 0usize;
        let mut any_changed = false;
        let segs = list_ref.items.segments();
        let aligned = !list_ref.chunks().is_empty() && list_ref.chunks().len() == segs.len();
        if !aligned {
            return None;
        }
        let mut touched_segs: Vec<usize> = Vec::with_capacity(updates.len());
        for (seg_idx, seg) in segs.iter().enumerate() {
            let mut seg_changed = false;
            for item in seg.iter() {
                if let crate::display_list::PaintItem::Image { node, image, .. } = item
                    && let Some((_, new_key)) = updates.iter().find(|(n, _)| n == node)
                {
                    matched_nodes += 1;
                    if *image != *new_key {
                        any_changed = true;
                        seg_changed = true;
                    }
                }
            }
            if seg_changed {
                touched_segs.push(seg_idx);
            }
        }
        if matched_nodes < updates.len() {
            // A canvas was not painted in the previous list (e.g. newly sized or unclipped): fall
            // back to a full repaint so it is emitted cleanly.
            return None;
        }
        if !any_changed {
            self.stats.rebuilt_chunks = 0;
            self.stats.reused_chunks = list_ref.chunks().len();
            return Some(false);
        }
        let mut next_segs: Vec<Arc<[crate::display_list::PaintItem]>> =
            segs.iter().map(Arc::clone).collect();
        let mut chunks = (*list_ref.chunks).clone();
        for &seg_idx in &touched_segs {
            let mut owned = segs[seg_idx].to_vec();
            for item in &mut owned {
                if let crate::display_list::PaintItem::Image { node, image, .. } = item
                    && let Some((_, new_key)) = updates.iter().find(|(n, _)| n == node)
                {
                    *image = *new_key;
                }
            }
            next_segs[seg_idx] = Arc::from(owned);
            chunks[seg_idx].revision = next_revision();
        }
        let rebuilt = touched_segs.len();
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = chunks.len().saturating_sub(rebuilt);
        let list = DisplayList {
            revision: 0,
            items: crate::display_list::PaintItems::from_segments(next_segs),
            chunks: chunks.into(),
            ..(**list_ref).clone()
        };
        let list = self.adopt(list);
        if let Some(state) = &mut self.state {
            state.list = Some(list);
        }
        Some(true)
    }

    /// Fast path for translucent-to-translucent `opacity` transitions/animations: patches matching
    /// `PaintItem::PushOpacity` items in place and bumps only the affected chunks' revisions
    /// without running `place()`, `paint::build()`, or `chunks::assemble()`.
    fn repaint_opacities(&mut self, looks: &[usize]) -> Option<bool> {
        let state = self.state.as_ref()?;
        let list_ref = state.list.as_ref()?;
        if state.painted_stale || looks.is_empty() {
            return None;
        }
        let mut updates: Vec<(NodeId, f32)> = Vec::with_capacity(looks.len());
        for &index in looks {
            let box_node = state.tree.boxes.get(index)?;
            let alpha = box_node.props.opacity;
            if alpha >= 1. {
                return None;
            }
            updates.push((box_node.node, alpha));
        }
        let segs = list_ref.items.segments();
        let aligned = !list_ref.chunks().is_empty() && list_ref.chunks().len() == segs.len();
        if !aligned {
            return None;
        }
        let mut matched = vec![false; updates.len()];
        let mut any_changed = false;
        let mut touched_segs: Vec<usize> = Vec::with_capacity(updates.len());
        for (seg_idx, seg) in segs.iter().enumerate() {
            let mut seg_changed = false;
            for item in seg.iter() {
                if let crate::display_list::PaintItem::PushOpacity { node, opacity } = item
                    && let Some(pos) = updates.iter().position(|(n, _)| n == node)
                {
                    matched[pos] = true;
                    if *opacity != updates[pos].1 {
                        any_changed = true;
                        seg_changed = true;
                    }
                }
            }
            if seg_changed {
                touched_segs.push(seg_idx);
            }
        }
        if !matched.iter().all(|&seen| seen) {
            return None;
        }
        if !any_changed {
            self.stats.rebuilt_chunks = 0;
            self.stats.reused_chunks = list_ref.chunks().len();
            return Some(false);
        }
        let mut next_segs: Vec<Arc<[crate::display_list::PaintItem]>> =
            segs.iter().map(Arc::clone).collect();
        let mut chunks = (*list_ref.chunks).clone();
        for &seg_idx in &touched_segs {
            let mut owned = segs[seg_idx].to_vec();
            for item in &mut owned {
                if let crate::display_list::PaintItem::PushOpacity { node, opacity } = item
                    && let Some((_, next_alpha)) = updates.iter().find(|(n, _)| n == node)
                {
                    *opacity = *next_alpha;
                }
            }
            next_segs[seg_idx] = Arc::from(owned);
            chunks[seg_idx].revision = next_revision();
        }
        let rebuilt = touched_segs.len();
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = chunks.len().saturating_sub(rebuilt);
        let list = DisplayList {
            revision: 0,
            items: crate::display_list::PaintItems::from_segments(next_segs),
            chunks: chunks.into(),
            ..(**list_ref).clone()
        };
        let list = self.adopt(list);
        if let Some(state) = &mut self.state {
            state.list = Some(list);
        }
        Some(true)
    }

    fn repaint_chunks(&mut self, looks: &[usize], moved: bool) -> Option<bool> {
        let state = self.state.as_ref()?;
        let (Some(list_ref), Some(drawings_ref)) = (state.list.as_ref(), state.drawings.as_ref())
        else {
            return None;
        };
        if state.painted_stale {
            return None;
        }
        // The document's offsets are the ones the boxes were placed with, or it is a replace.
        if moved {
            let now = place::scrolling(&state.tree, &state.laid, &state.scrollers, &state.scroll);
            if now.iter().any(|at| {
                at.offset != state.offset_of(at.index) || at.frame != state.is_frame(at.index)
            }) {
                return None;
            }
        }
        // The places the painter reads are the ones of the last layout, whatever scrolled since.
        let placed = &*state.painted;
        let caret = editable_caret(
            &state.snapshot,
            &*self.measurer,
            &state.tree,
            self.selection,
        );
        let caret_box = caret.map(|c| c.box_index);
        if caret_box != state.caret_box {
            return None;
        }
        let selection = HashMap::new();
        let text = Text {
            measurer: &*self.measurer,
            snapshot: &state.snapshot,
            selection: &selection,
            caret,
        };
        let parts = (&state.tree, &state.laid, placed);
        let chunks = paint::repaint_chunks(parts, (&text, drawings_ref), (looks, false), list_ref)?;
        let (items, chunks, rebuilt, reused) = chunks::splice(list_ref, chunks);
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        if rebuilt == 0 {
            return Some(false);
        }
        let list = DisplayList {
            revision: 0,
            items,
            chunks: chunks.into(),
            ..(**list_ref).clone()
        };
        let list = self.adopt(list);
        if let Some(state) = &mut self.state {
            state.list = Some(list);
        }
        Some(true)
    }

    /// Places the laid-out boxes again without building a display list, when painting is deferred.
    pub(crate) fn replace_deferred(&mut self) -> bool {
        self.stats.moved = true;
        let Some(state) = &mut self.state else {
            return false;
        };
        let placed = Arc::new(place(
            &state.tree,
            &state.laid,
            &state.scrollers,
            &state.scroll,
        ));
        let scroller_offsets = placed.scroll_map();
        state.located = OnceLock::new();
        state.painted = placed;
        state.painted_stale = false;
        state.placed_fresh = true;
        state.scroller_offsets = scroller_offsets;
        true
    }

    /// Places the laid-out boxes again, for new scroll offsets. Answers whether the list changed.
    pub(crate) fn replace(&mut self) -> bool {
        self.stats.moved = true;
        self.ensure_drawings();
        let Some(mut state) = self.state.take() else {
            return false;
        };
        state.pending_paint = None;
        // 局部平移已刷新位置，仍需让绘制器重新决定层叠、剪裁与分块。
        let placed = if translation::reusable(&state) {
            Arc::clone(&state.painted)
        } else {
            Arc::new(place(
                &state.tree,
                &state.laid,
                &state.scrollers,
                &state.scroll,
            ))
        };
        let blocks = self
            .selection
            .is_some()
            .then(|| placements(&state.tree, &state.laid, |index| placed.rect[index]));
        let selection = match blocks.as_deref() {
            Some(blocks) => self.selection_boxes(&state.snapshot, blocks, &state.ranks),
            None => HashMap::new(),
        };
        let caret = editable_caret(
            &state.snapshot,
            &*self.measurer,
            &state.tree,
            self.selection,
        );
        let text = Text {
            measurer: &*self.measurer,
            snapshot: &state.snapshot,
            selection: &selection,
            caret,
        };
        let drawings = state.drawings.as_ref().expect("drawings were ensured");
        let before = state.list.take().or_else(|| self.prior_list.take());
        let scroller_offsets = placed.scroll_map();
        let (built, rebuilt, reused) = list_for(
            &state.tree,
            &state.laid,
            &scroller_offsets,
            &placed,
            &text,
            drawings,
            before.as_deref(),
        );
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        // Chunks are told apart by comparing their items, so the list is the one it was when
        // every chunk is the chunk of that name it was (the same revision) in the same place:
        // comparing the items again is the cost of the list over.
        let changed = before
            .as_deref()
            .is_none_or(|old| list_changed(&built, old));
        let list = if changed {
            self.adopt(built)
        } else {
            before.expect("unchanged list came from before")
        };
        let located = build_located(
            &state.tree,
            &state.laid,
            &placed,
            blocks,
            state.drawings.as_ref(),
        );
        self.state = Some(State {
            located,
            painted: placed,
            painted_stale: false,
            placed_fresh: true,
            scroller_offsets,
            list: Some(list),
            caret_box: caret.map(|c| c.box_index),
            ..state
        });
        self.measurer.finish_layout();
        changed
    }

    /// Takes the scroll offsets in `state.scroll` for the ones the boxes are at. When only boxes
    /// that are frames moved, and no sticky box can be painted differently for it (a selection
    /// cannot: its rects are relative to their block, which the painter shifts by the box's place),
    /// the new list is the old one with a new table of offsets: no chunk is made again and the
    /// boxes are not placed (what asks where they are does that when it is asked). Anything
    /// else is [`LayoutEngine::replace`]. Answers whether the list changed.
    pub(crate) fn scroll(&mut self, defer_paint: bool) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        let no_list = state.list.is_none();
        if state.painted.has_static_sticky {
            let moved = if defer_paint || no_list {
                if let Some(state) = &mut self.state {
                    if let Some(list) = state.list.take() {
                        self.prior_list = Some(list);
                    }
                    state.pending_paint = None;
                }
                self.replace_deferred()
            } else {
                self.replace()
            };
            return self.apply_scroll_animations(defer_paint) || moved;
        }
        // Only the boxes that scroll can differ: the rest are at zero and are no frames.
        let now = place::scrolling(&state.tree, &state.laid, &state.scrollers, &state.scroll);
        let moved = |at: &place::Scrolled| at.offset != state.offset_of(at.index);
        if now
            .iter()
            .any(|at| at.frame != state.is_frame(at.index) || (moved(at) && !at.frame))
        {
            let changed = if defer_paint || no_list {
                if let Some(state) = &mut self.state {
                    if let Some(list) = state.list.take() {
                        self.prior_list = Some(list);
                    }
                    state.pending_paint = None;
                }
                self.replace_deferred()
            } else {
                self.replace()
            };
            return self.apply_scroll_animations(defer_paint) || changed;
        }
        if !now.iter().any(moved) {
            return false;
        }
        self.stats.moved = true;
        if no_list {
            if let Some(state) = &mut self.state {
                for at in &now {
                    state.set_offset(at.index, at.offset);
                }
                state.located = OnceLock::new();
                state.painted_stale = true;
                state.placed_fresh = false;
            }
            let _ = self.apply_scroll_animations(true);
            return true;
        }
        let scrolls = scroll_table(
            &state.tree,
            now.iter().map(|at| (at.index, at.offset, at.frame)),
        );
        // The list is the old one with another table: its items are shared, not copied.
        let mut list = (**state.list.as_ref().expect("list is present")).clone();
        list.scrolls = scrolls;
        let list = self.adopt(list);
        self.stats.rebuilt_chunks = 0;
        self.stats.reused_chunks = list.chunks().len();
        if let Some(state) = &mut self.state {
            state.list = Some(list);
            for at in &now {
                state.set_offset(at.index, at.offset);
            }
            state.located = OnceLock::new();
            state.placed_fresh = false;
        }
        let _ = self.apply_scroll_animations(defer_paint);
        true
    }

    fn collect_scroll_overrides(&self) -> Option<HashMap<NodeId, Style>> {
        let state = self.state.as_ref()?;
        if state.snapshot.scroll_animations.is_empty() {
            return None;
        }
        let mut map: HashMap<NodeId, Style> = HashMap::new();
        let mut any_diff = false;
        for spec in state.snapshot.scroll_animations.iter() {
            let Some(box_idx) = state.tree.box_of(spec.node) else {
                continue;
            };
            let scroller_idx = match spec.timeline.source {
                ScrollSource::Self_ => Some(box_idx),
                ScrollSource::Root => state.tree.html,
                ScrollSource::Nearest => {
                    let mut cur = state.tree.boxes[box_idx].parent();
                    let mut found = None;
                    while let Some(anc) = cur {
                        if place::scrolls(&state.tree, anc) {
                            found = Some(anc);
                            break;
                        }
                        cur = state.tree.boxes[anc].parent();
                    }
                    found.or(state.tree.html)
                }
            };
            let Some(sidx) = scroller_idx else { continue };
            let port = if Some(sidx) == state.tree.html {
                [state.tree.viewport.0, state.tree.viewport.1]
            } else {
                state.laid.client(sidx)
            };
            let content = state.painted.content_of(sidx);
            let max = [
                (content[0] - port[0]).max(0.),
                (content[1] - port[1]).max(0.),
            ];
            let offset = state.offset_of(sidx);
            let axis = match spec.timeline.axis {
                ScrollAxis::Inline | ScrollAxis::X => 0,
                ScrollAxis::Block | ScrollAxis::Y => 1,
            };
            let progress = if max[axis] > 0. {
                (offset[axis] / max[axis]).clamp(0., 1.)
            } else {
                0.
            };
            let evaluated = spec.evaluate(progress);
            for (k, v) in evaluated.iter() {
                if state.snapshot.style(spec.node, k) != Some(v.as_str()) {
                    any_diff = true;
                }
            }
            let entry = map.entry(spec.node).or_default();
            for (k, v) in evaluated.iter() {
                entry.insert(k.clone(), v.clone());
            }
        }
        any_diff.then_some(map)
    }

    /// Evaluates active `animation-timeline: scroll(...)` specs against current scroll positions
    /// and updates layout when any scroll-driven property changed.
    pub(crate) fn apply_scroll_animations(&mut self, defer_paint: bool) -> bool {
        let Some(overrides) = self.collect_scroll_overrides() else {
            return false;
        };
        self.svg_drawings.clear();
        let prev = self.state.take().expect("state checked");
        let saved_key = prev.key;
        let saved_scroll = prev.scroll;
        let saved_snapshot_offsets = prev.snapshot_offsets;
        let before_list = prev.list.or_else(|| self.prior_list.take());
        let driven = prev.snapshot.with_style_overrides(&overrides);
        let mut tree =
            crate::tree::build(&driven, &self.measurer, &self.fonts, &mut self.cache, None);
        let laid = settled(&mut tree, &*self.measurer);
        self.lay_out(
            &driven,
            saved_key,
            (tree, laid),
            before_list,
            None,
            defer_paint,
        );
        if let Some(state) = self.state.as_mut() {
            state.snapshot_offsets = saved_snapshot_offsets;
            if state.scroll != saved_scroll {
                state.scroll = saved_scroll;
                let placed = Arc::new(place(
                    &state.tree,
                    &state.laid,
                    &state.scrollers,
                    &state.scroll,
                ));
                state.scroller_offsets = placed.scroll_map();
                state.painted = placed;
                state.located = OnceLock::new();
                state.placed_fresh = true;
            }
        }
        true
    }

    /// Sets the document's selection: the display list shows it from now on. Answers whether the
    /// list changed.
    pub fn set_selection(&mut self, selection: Option<Selection>) -> bool {
        if self.selection == selection {
            return false;
        }
        // A collapsed selection highlights nothing, except when focus sits inside a
        // `contenteditable` editing host where moving the caret moves the painted caret item.
        let nothing = |it: Option<Selection>| it.is_none_or(|(from, to)| from == to);
        let editing = self
            .state
            .as_ref()
            .is_some_and(|state| is_editable_focus(&state.snapshot));
        let quiet = !editing && nothing(self.selection) && nothing(selection);
        self.selection = selection;
        if quiet {
            return false;
        }
        if self
            .state
            .as_ref()
            .is_some_and(|state| state.list.is_none())
        {
            return true;
        }
        self.replace()
    }

    /// The selected parts of the lines of each block, by the block's box.
    pub(crate) fn selection_boxes(
        &self,
        snapshot: &Snapshot,
        blocks: &[Placement],
        ranks: &OnceLock<HashMap<NodeId, usize>>,
    ) -> HashMap<usize, Vec<Rect>> {
        let Some((start, end)) = self.selection else {
            return HashMap::new();
        };
        let (Some(from), Some(to)) = (
            query::text_position(snapshot, start, true),
            query::text_position(snapshot, end, false),
        ) else {
            return HashMap::new();
        };
        let view = View {
            snapshot,
            measurer: &*self.measurer,
            blocks,
            ranks,
        };
        query::selection_rects(&view, from, to)
    }

    /// Numbers a list that is not the one before it, which keeps its `Arc` when nothing changed.
    pub(crate) fn adopt(&mut self, mut list: DisplayList) -> Arc<DisplayList> {
        list.revision = next_revision();
        Arc::new(list)
    }

    /// The element painted topmost at `(x, y)`, in viewport coordinates; the root element for a
    /// point inside the window that nothing else covers.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        let state = self.state.as_ref()?;
        let hit = state
            .list
            .as_ref()
            .and_then(|list| list.hit_test(x, y, &|_| None));
        hit.or_else(|| {
            let (width, height) = state.tree.viewport;
            let inside = x >= 0. && y >= 0. && x < width && y < height;
            let html = state.tree.html?;
            inside.then_some(state.tree.boxes[html].node)
        })
    }

    /// [`LayoutEngine::hit_test`], materializing a deferred display list first when needed.
    pub fn hit_test_mut(&mut self, x: f32, y: f32) -> Option<NodeId> {
        let _ = self.ensure_display_list();
        self.hit_test(x, y)
    }

    /// Materializes `svg::drawings` for the current state if they were deferred.
    pub fn ensure_drawings(&mut self) {
        let Some(state) = &mut self.state else { return };
        if state.drawings.is_some() {
            return;
        }
        let drawings = svg::drawings(
            &state.snapshot,
            &state.tree,
            &state.laid,
            &state.painted,
            &mut self.svg_cache,
            &mut self.svg_drawings,
        );
        state.drawings = Some(drawings);
    }

    /// Viewport border box and local `getBBox` for an element inside an inline `<svg>`,
    /// materializing `svg::drawings` on demand.
    pub fn svg_box(&mut self, node: NodeId) -> SvgBox {
        self.ensure_drawings();
        let Some(state) = &self.state else {
            return SvgBox::default();
        };
        let Some(drawings) = state.drawings.as_ref() else {
            return SvgBox::default();
        };
        let bbox = svg::bbox(drawings, node);
        let placed = if state.placed_fresh {
            &state.painted
        } else {
            &state.located().placed
        };
        let client = svg::client_rect(&state.laid, placed, drawings, node);
        SvgBox { client, bbox }
    }

    /// Whether the current state already holds a built display list (with no pending repaint).
    pub fn has_display_list(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.list.is_some() && state.pending_paint.is_none())
    }

    /// Whether the current state already materialized inline SVG drawings.
    pub fn has_drawings(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.drawings.is_some())
    }

    /// The box of each element inside an inline SVG in the drawing's own pixels: what `getBBox`
    /// answers.
    pub fn svg_boxes(&self) -> impl Iterator<Item = (NodeId, Rect)> + '_ {
        self.state
            .iter()
            .flat_map(|state| state.drawings.iter().flat_map(|d| d.values()))
            .flat_map(|drawing| drawing.bboxes.iter().copied())
    }

    /// Ensures the display list is built for the current state (flushing any deferred layout or
    /// paint-only updates) and returns it.
    pub fn ensure_display_list(&mut self) -> Arc<DisplayList> {
        let Some(state) = &mut self.state else {
            return Arc::default();
        };
        if let Some(pending) = state.pending_paint.take()
            && state.list.is_some()
        {
            let mut looks = pending.looks;
            looks.sort_unstable();
            looks.dedup();
            let _ = self.repaint(
                &looks,
                pending.calm,
                pending.canvas_only,
                pending.opacity_only,
                pending.moved,
            );
            return self.display_list();
        }
        if let Some(list) = &state.list {
            return list.clone();
        }
        self.build_deferred_list()
    }

    fn build_deferred_list(&mut self) -> Arc<DisplayList> {
        self.ensure_drawings();
        let Some(state) = self.state.take() else {
            return Arc::default();
        };
        let before = self.prior_list.take();
        let resolved = self.resolved_placement(state.painted_stale, &state);
        let selection = match resolved.blocks.as_deref() {
            Some(blocks) => self.selection_boxes(&state.snapshot, blocks, &state.ranks),
            None => HashMap::new(),
        };
        let caret = editable_caret(
            &state.snapshot,
            &*self.measurer,
            &state.tree,
            self.selection,
        );
        let text = Text {
            measurer: &*self.measurer,
            snapshot: &state.snapshot,
            selection: &selection,
            caret,
        };
        let drawings = state.drawings.as_ref().expect("drawings were ensured");
        let (built, rebuilt, reused) = list_for(
            &state.tree,
            &state.laid,
            &resolved.scroller_offsets,
            &resolved.placed,
            &text,
            drawings,
            before.as_deref(),
        );
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        let changed = before
            .as_deref()
            .is_none_or(|old| list_changed(&built, old));
        let list = if changed {
            self.adopt(built)
        } else {
            before.expect("unchanged list came from before")
        };
        let placed_fresh = state.painted_stale || state.placed_fresh;
        self.state = Some(State {
            located: resolved.located.unwrap_or(state.located),
            painted: resolved.placed,
            painted_stale: false,
            placed_fresh,
            scroller_offsets: resolved.scroller_offsets,
            list: Some(list.clone()),
            caret_box: caret.map(|c| c.box_index),
            pending_paint: None,
            ..state
        });
        self.measurer.finish_layout();
        list
    }

    fn resolved_placement(&self, stale: bool, state: &State) -> ResolvedPlacement {
        let need_blocks = self.selection.is_some();
        if stale {
            let placed = Arc::new(place(
                &state.tree,
                &state.laid,
                &state.scrollers,
                &state.scroll,
            ));
            let scroller_offsets = placed.scroll_map();
            let (blocks, located) = if need_blocks {
                let blocks = placements(&state.tree, &state.laid, |index| placed.rect[index]);
                let spans = query::span_rects(&blocks);
                let located = OnceLock::from(Located {
                    rects: rects_of(
                        &state.tree,
                        &state.laid,
                        &placed,
                        &spans,
                        state.drawings.as_ref(),
                    ),
                    placed: placed.clone(),
                    blocks: blocks.clone(),
                    spans,
                });
                (Some(blocks), Some(located))
            } else {
                (None, Some(OnceLock::new()))
            };
            ResolvedPlacement {
                placed,
                scroller_offsets,
                blocks,
                located,
            }
        } else {
            let placed = state.painted.clone();
            let blocks = need_blocks.then(|| {
                state
                    .located
                    .get()
                    .map(|loc| loc.blocks.clone())
                    .unwrap_or_else(|| {
                        placements(&state.tree, &state.laid, |index| placed.rect[index])
                    })
            });
            ResolvedPlacement {
                placed,
                scroller_offsets: state.scroller_offsets.clone(),
                blocks,
                located: None,
            }
        }
    }

    /// The display list to paint.
    pub fn display_list(&self) -> Arc<DisplayList> {
        self.state
            .as_ref()
            .and_then(|state| state.list.clone())
            .or_else(|| self.prior_list.clone())
            .unwrap_or_default()
    }

    /// What the engine holds, as `(name, count or bytes)` pairs for a host's memory trace: the
    /// document it was laid out from, the boxes, the display list (its items counted by their
    /// own size, not what they point to) and the cache of shaped runs. Changes nothing.
    pub fn memory(&self) -> Vec<(&'static str, u64)> {
        use crate::display_list::PaintItem;
        let (runs, run_bytes) = self.shapes.memory();
        let mut out = vec![
            ("shaped_runs", runs as u64),
            ("shaped_run_bytes", run_bytes as u64),
        ];
        let Some(state) = &self.state else {
            return out;
        };
        let list = state.list.as_deref().or(self.prior_list.as_deref());
        let (items, chunks, rasters, vectors) = list.map_or((0, 0, 0, 0), |list| {
            (
                list.items.len(),
                list.chunks.len(),
                list.rasters.len(),
                list.vectors.len(),
            )
        });
        let styles = state.snapshot.styles.memory();
        let canvas: usize = state
            .snapshot
            .canvases
            .values()
            .map(|c| c.pixels.len())
            .sum();
        let held: usize = state.snapshot.images.values().map(|i| i.bytes.len()).sum();
        out.extend([
            ("dom_nodes", state.snapshot.dom.len() as u64),
            ("style_nodes", styles.nodes),
            ("style_maps", styles.maps),
            ("style_distinct", styles.distinct),
            ("style_entries", styles.entries),
            ("style_bytes", styles.bytes),
            ("style_distinct_bytes", styles.distinct_bytes),
            ("boxes", state.tree.boxes.len() as u64),
            (
                "box_bytes",
                std::mem::size_of_val(state.tree.boxes.as_slice()) as u64,
            ),
            ("holders", state.tree.holders.len() as u64),
            (
                "layout_measure_bytes",
                state.tree.taffy.probe_bytes() as u64,
            ),
            ("items", items as u64),
            (
                "item_bytes",
                (items * std::mem::size_of::<PaintItem>()) as u64,
            ),
            ("chunks", chunks as u64),
            ("rasters", rasters as u64),
            ("vectors", vectors as u64),
            ("canvas_bytes", canvas as u64),
            ("image_source_bytes", held as u64),
        ]);
        out
    }

    /// How many style values the page used that layout could not read (see `BoxProps`).
    pub fn unsupported(&self) -> u32 {
        self.state
            .as_ref()
            .map_or(0, |state| state.tree.unsupported)
    }
}

/// Whether a block edit keeps the scroll positions and frames that `state` was placed with.
pub(crate) fn scroll_steady(state: &State, laid: &Laid, snapshot: &Snapshot) -> bool {
    !state.painted_stale
        && state.pending_paint.is_none()
        && (snapshot.scroll_offsets == state.snapshot_offsets
            || place::scrolling(
                &state.tree,
                laid,
                &state.scrollers,
                &snapshot.scroll_offsets,
            )
            .iter()
            .all(|at| {
                at.offset == state.offset_of(at.index) && at.frame == state.is_frame(at.index)
            }))
}

/// Builds a pre-populated [`Located`] cell when `blocks` were already placed for a selection, or
/// leaves the cell empty so full-tree rect/span tables are built lazily on demand.
pub(crate) fn build_located(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Arc<Placed>,
    blocks: Option<Vec<Placement>>,
    drawings: Option<&HashMap<usize, Drawing>>,
) -> OnceLock<Located> {
    let Some(blocks) = blocks else {
        return OnceLock::new();
    };
    let _locating = trace::span("layout", "locate");
    let spans = query::span_rects(&blocks);
    OnceLock::from(Located {
        rects: rects_of(tree, laid, placed, &spans, drawings),
        placed: Arc::clone(placed),
        blocks,
        spans,
    })
}
