//! The layout engine: a snapshot in, geometry and a display list out.

mod position;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use verve_dom::{Changes, FontQuery, FontUnits, NodeId, Rect, Snapshot};

use crate::cache::LayoutCache;
use crate::chunks;
use crate::display_list::DisplayList;
use crate::edit::{self, Edits};
use crate::engine_helpers::{
    calm, canvas_frame_only, editable_caret, list_for, list_for_with_skip, opacity_change_only,
    placements, rects_of, reread_markers,
};
use crate::engine_paint::{build_located, scroll_steady};
use crate::find::Highlights;
use crate::fonts::{self, FontRegistry, Platform};
use crate::incremental::{
    PreparedPatch, Reread, Step, UpdateStats, classify, install, install_patch, prepare_patch,
    reread,
};
use crate::inline::InlineLayout;
use crate::inline::query::{self, Placement};
use crate::layout::{Laid, settle, settle_into, try_settle_subtree};
use crate::measure::{FontRequest, TextMeasurer};
use crate::paint::{self, Text};
use crate::place::{self, Placed, ScrollMap, Scrollers, place};
use crate::props::Position;
use crate::shaping::CachedMeasurer;
use crate::subtree::{PreparedSubtree, find_subtree_root, install_subtree, prepare_subtree};
use crate::svg::{self, Drawing};
use crate::trace;
use crate::tree::{BoxTree, build};

/// The number of the next list: lists are numbered across the process, so that a page that
/// replaces another one (a navigation makes a new engine) never repeats the number of a list a
/// window may still be showing.
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

/// A revision no list has had in this process.
pub(crate) fn next_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

/// Lays a document out and answers questions about the result.
///
/// [`LayoutEngine::update`] does as little as the change allows (see [`crate::incremental`]): a
/// change that only moves how some boxes look, or touches nothing on show, keeps the layout, and
/// anything else lays the whole tree out again; a scroll only moves what is already laid out.
pub struct LayoutEngine {
    /// What text is measured with: the one the engine was given, behind a cache of shaped runs.
    pub(crate) measurer: Arc<dyn TextMeasurer>,
    pub(crate) shapes: Arc<CachedMeasurer>,
    pub(crate) fonts: FontRegistry,
    /// The document's selection, as the DOM says its ends.
    pub(crate) selection: Option<Selection>,
    /// 页内查找正在高亮的结果。
    pub(crate) found: crate::find::Found,
    /// The boxes inside the inline SVGs of the last layout, by the text of the drawing.
    pub(crate) svg_cache: svg::Cache,
    /// Cross-layout cache of serialized inline `<svg>` drawings, keyed by root DOM node.
    pub(crate) svg_drawings: svg::DrawingCache,
    /// Bounded cache of parsed `BoxProps` and `TextStyle` shared across full rebuilds.
    pub(crate) cache: LayoutCache,
    /// The last built display list retained across deferred geometry updates so the next paint
    /// still reuses unchanged chunks.
    pub(crate) prior_list: Option<Arc<DisplayList>>,
    pub(crate) state: Option<State>,
    /// What the last update did.
    pub(crate) stats: UpdateStats,
    /// What the last update changed in the tables of geometry, when it says so
    /// ([`UpdateStats::edited`]).
    edits: Edits,
    /// Recycled [`Laid`] vector storage reused across incremental updates to avoid 5x per-box
    /// reallocations on every text edit.
    scratch_laid: Option<Laid>,
}

/// The two ends of a selection: a node and an offset each.
pub(crate) type Selection = ((NodeId, usize), (NodeId, usize));

/// Paint-only box changes accumulated while display-list construction is deferred.
pub(crate) struct PendingPaint {
    pub(crate) looks: Vec<usize>,
    pub(crate) calm: bool,
    pub(crate) canvas_only: bool,
    pub(crate) opacity_only: bool,
    pub(crate) moved: bool,
}

pub(crate) struct State {
    /// The snapshot's revision, the viewport and the faces it was laid out for.
    pub(crate) key: (u64, [u32; 2], u64),
    /// The document the boxes were made from, for the text of its nodes.
    pub(crate) snapshot: Snapshot,
    /// Where the boxes are on the screen and what the questions about geometry read: worked out
    /// when first asked, so that a scroll that moves frames only does not place the boxes.
    pub(crate) located: OnceLock<Located>,
    /// The places the painter reads (`paint_rect`, `frame`, `content`) of the last layout. A scroll
    /// that moves frames only changes none of them, so it is kept when `located` is dropped and a
    /// chunk repaint after a scroll places nothing. Its `rect` and `offset` may be stale: only the
    /// painter reads it.
    pub(crate) painted: Arc<Placed>,
    /// Whether `painted` lags behind `scroll` because a frame-only scroll ran while `list` was
    /// deferred (`None`).
    pub(crate) painted_stale: bool,
    /// Whether `painted` was computed from the current `scroll` offsets (false after any
    /// frame-only scroll until re-placed), allowing `located()` and geometry/scroll queries to
    /// reuse `painted` directly without re-running `place()`.
    pub(crate) placed_fresh: bool,
    /// Sparse clamped scroll offsets and frame flags for scroll containers (`box_idx -> (offset, frame)`).
    pub(crate) scroller_offsets: ScrollMap,
    /// Whether any box is sticky: where it sticks depends on the offsets, so it is in the items.
    pub(crate) sticky: bool,
    /// The same in layout coordinates (neither scrolled nor moved by a `transform`), worked out
    /// when `offset*` first asks for an inline element or what holds one.
    pub(crate) lines: OnceLock<HashMap<NodeId, Vec<Rect>>>,
    /// The document order of the nodes, for the questions about ranges; worked out at the first.
    pub(crate) ranks: OnceLock<HashMap<NodeId, usize>>,
    /// The scroll offsets the snapshot had when this was last brought up to date.
    pub(crate) snapshot_offsets: HashMap<NodeId, [f32; 2]>,
    pub(crate) tree: BoxTree,
    pub(crate) laid: Laid,
    /// The boxes that scroll, for this tree and layout.
    pub(crate) scrollers: Scrollers,
    /// The offsets scroll containers were asked to be at.
    pub(crate) scroll: HashMap<NodeId, [f32; 2]>,
    /// The inline SVGs, by box; `None` until needed for painting or SVG geometry queries.
    pub(crate) drawings: Option<HashMap<usize, Drawing>>,
    /// The display list; `None` while deferred by [`LayoutEngine::update_geometry`].
    pub(crate) list: Option<Arc<DisplayList>>,
    /// Box holding the `contenteditable` caret painted in `list`, if any.
    pub(crate) caret_box: Option<usize>,
    /// Paint-only box changes waiting to be applied to `list` when it is next requested.
    pub(crate) pending_paint: Option<PendingPaint>,
}

/// What an edit in place is made from: the layout before it.
struct Before<'a> {
    was: &'a Laid,
    scrollers: &'a Scrollers,
    painted: &'a Arc<Placed>,
    scroller_offsets: &'a ScrollMap,
    drawings: Option<&'a HashMap<usize, Drawing>>,
    list: Option<&'a Arc<DisplayList>>,
    sticky: bool,
    scroll: &'a HashMap<NodeId, [f32; 2]>,
    /// Pre-edit lines only for blocks whose lines changed during `settle`, and which blocks were read.
    changes: &'a [(usize, Option<Arc<InlineLayout>>)],
    read: &'a [usize],
    caret_box: Option<usize>,
}

/// What an edit in place comes to.
struct InPlace {
    list: Option<Arc<DisplayList>>,
    painted: Arc<Placed>,
    edits: Edits,
    /// Whether the list is not the one there was.
    changed: bool,
    caret_box: Option<usize>,
}

/// Lays the tree out, as the span `settle` says.
pub(crate) fn settled(tree: &mut BoxTree, measurer: &dyn TextMeasurer) -> Laid {
    let _span = trace::span("layout", "settle");
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::SETTLE);
    settle(tree, measurer)
}

/// The boxes of a layout where the offsets put them.
pub(crate) struct Located {
    pub(crate) placed: Arc<Placed>,
    /// The lines of every block of inline content, placed on the screen.
    pub(crate) blocks: OnceLock<Vec<Placement>>,
    /// The border box of an inline element on each line it has content on.
    pub(crate) spans: OnceLock<HashMap<NodeId, Vec<Rect>>>,
    pub(crate) rects: OnceLock<HashMap<NodeId, Rect>>,
}

impl State {
    #[inline]
    pub(crate) fn offset_of(&self, index: usize) -> [f32; 2] {
        self.scroller_offsets
            .get(&(index as u32))
            .map_or([0.; 2], |&(offset, _)| offset)
    }

    #[inline]
    pub(crate) fn is_frame(&self, index: usize) -> bool {
        self.scroller_offsets
            .get(&(index as u32))
            .is_some_and(|&(_, frame)| frame)
    }

    #[inline]
    pub(crate) fn set_offset(&mut self, index: usize, offset: [f32; 2]) {
        self.scroller_offsets
            .entry(index as u32)
            .and_modify(|(off, _)| *off = offset)
            .or_insert((offset, false));
    }

    pub(crate) fn located(&self) -> &Located {
        self.located.get_or_init(|| {
            let placed = if self.placed_fresh {
                Arc::clone(&self.painted)
            } else {
                let _span = trace::span("layout", "query_place");
                Arc::new(place(&self.tree, &self.laid, &self.scrollers, &self.scroll))
            };
            Located {
                placed,
                blocks: OnceLock::new(),
                spans: OnceLock::new(),
                rects: OnceLock::new(),
            }
        })
    }

    // 三张表随同一次定位一起失效。读取一个普通盒只需 placed，
    // 选区只需行盒，行内片段和完整矩形表分别在首次读取时构建。
    pub(crate) fn blocks(&self) -> &[Placement] {
        let located = self.located();
        located.blocks.get_or_init(|| {
            let _span = trace::span("layout", "query_blocks");
            placements(&self.tree, &self.laid, |index| located.placed.rect[index])
        })
    }

    pub(crate) fn spans(&self) -> &HashMap<NodeId, Vec<Rect>> {
        self.located().spans.get_or_init(|| {
            let blocks = self.blocks();
            let _span = trace::span("layout", "query_spans");
            query::span_rects(blocks)
        })
    }

    pub(crate) fn rects(&self) -> &HashMap<NodeId, Rect> {
        let located = self.located();
        located.rects.get_or_init(|| {
            let spans = self.spans();
            let _span = trace::span("layout", "query_rects");
            rects_of(
                &self.tree,
                &self.laid,
                &located.placed,
                spans,
                self.drawings.as_ref(),
            )
        })
    }

    /// Takes the scroll offsets of `snapshot` as the ones to place the boxes with. Answers whether
    /// they are not the ones the boxes were placed with.
    fn moved_by(&mut self, snapshot: &Snapshot) -> bool {
        let moved = self.snapshot_offsets != snapshot.scroll_offsets;
        if moved {
            self.snapshot_offsets = snapshot.scroll_offsets.clone();
            self.scroll = snapshot.scroll_offsets.clone();
        }
        moved
    }

    /// Takes `snapshot` as the document the boxes stand for: what is on show is what it was.
    fn adopt(&mut self, snapshot: &Snapshot, key: (u64, [u32; 2], u64)) {
        self.key = key;
        self.snapshot = snapshot.clone();
        self.ranks = OnceLock::new();
    }
}

impl LayoutEngine {
    pub fn new(measurer: Arc<dyn TextMeasurer>) -> Self {
        let shapes = Arc::new(CachedMeasurer::new(measurer));
        Self {
            measurer: shapes.clone(),
            shapes,
            fonts: FontRegistry::default(),
            selection: None,
            found: Default::default(),
            svg_cache: svg::Cache::new(),
            svg_drawings: svg::DrawingCache::new(),
            cache: LayoutCache::default(),
            prior_list: None,
            state: None,
            stats: UpdateStats::default(),
            edits: Edits::default(),
            scratch_laid: None,
        }
    }

    /// Notes a loaded `@font-face` and returns whether its descriptors are new.
    pub fn register_font(&mut self, family: &str, face: &crate::FaceDescriptors) -> bool {
        let new = self.fonts.register(family, face);
        if !new {
            // 层顺序变化可能让相同描述符指向另一份字库，原先的字形和几何均已失效。
            self.fonts.source_replaced();
            self.shapes.clear();
        }
        new
    }

    /// What the CSS units that are measures of a font come to in the one `query` asks for: the
    /// first of its families there is, or the one text falls back to.
    pub fn font_units(&self, query: &FontQuery<'_>) -> FontUnits {
        let declared = fonts::split_families(query.families);
        let families = fonts::stack(Platform::current(), &declared, None, &self.fonts);
        let request = FontRequest {
            weight: query.weight,
            slant: query.slant,
            stretch: query.stretch,
            lang: [0; 4],
        };
        let font = self.measurer.resolve(&families, request);
        let metrics = self.measurer.metrics(font, query.size);
        let advance = |text: &str| self.measurer.shape(text, font, query.size).width;
        let assumed = FontUnits::of_size(query.size);
        // A font without the character, or that does not say, is assumed to be as the spec has it.
        let or = |measured: f32, assumed: f32| if measured > 0. { measured } else { assumed };
        FontUnits {
            ex: or(metrics.x_height, assumed.ex),
            ch: or(advance("0"), assumed.ch),
            cap: or(metrics.cap_height, metrics.ascent),
            ic: or(advance("\u{6c34}"), assumed.ic),
        }
    }

    /// The measurer text is shaped with.
    pub fn measurer(&self) -> &Arc<dyn TextMeasurer> {
        &self.measurer
    }

    /// Drops the laid-out box tree, display list, and per-page caches so a background tab keeps
    /// minimal memory; the next layout update rebuilds from the live DOM snapshot.
    /// Whether the engine holds a laid-out tree or a display list: false after
    /// [`LayoutEngine::release_caches`] until something lays the document out again.
    pub fn holds_layout(&self) -> bool {
        self.state.is_some() || self.prior_list.is_some()
    }

    pub fn release_caches(&mut self) {
        self.state = None;
        self.prior_list = None;
        self.svg_cache = svg::Cache::new();
        self.svg_drawings.clear();
        self.cache = LayoutCache::default();
        self.shapes.clear();
        self.edits = Edits::default();
        self.scratch_laid = None;
    }

    /// Brings the layout up to date with `snapshot`, `changes` being what moved since the last
    /// call. Answers whether anything is not what it was.
    pub fn update(&mut self, snapshot: &Snapshot, changes: &Changes) -> bool {
        self.update_with_stats(snapshot, changes).changed
    }

    /// [`LayoutEngine::update`], answering what it did.
    pub fn update_with_stats(&mut self, snapshot: &Snapshot, changes: &Changes) -> UpdateStats {
        self.run_update(snapshot, changes, false)
    }

    /// Updates layout geometry for `snapshot` and `changes` while deferring `svg::drawings` and
    /// `DisplayList` construction until [`LayoutEngine::ensure_display_list`],
    /// [`LayoutEngine::svg_box`], or [`LayoutEngine::hit_test_mut`] asks for them.
    pub fn update_geometry(&mut self, snapshot: &Snapshot, changes: &Changes) -> UpdateStats {
        self.run_update(snapshot, changes, true)
    }

    fn run_update(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        defer_paint: bool,
    ) -> UpdateStats {
        let mut span = trace::span("layout", "renderer.update");
        self.shapes.take_counts();
        let changed = self.bring_up_to_date(snapshot, changes, defer_paint);
        self.stats.changed = changed;
        (self.stats.shaped_runs, self.stats.cache_hits) = self.shapes.take_counts();
        span.arg("relayout_nodes", self.stats.relayout_nodes as u64);
        span.arg("full", u64::from(self.stats.full));
        span.arg("nodes", changes.nodes.len() as u64);
        span.arg("restyled", changes.restyled.len() as u64);
        span.arg("removed", changes.removed.len() as u64);
        span.arg("shaped_runs", self.stats.shaped_runs as u64);
        span.arg("cache_hits", self.stats.cache_hits as u64);
        span.arg("changed", u64::from(changed));
        self.stats
    }

    /// What the last [`LayoutEngine::update`] did.
    pub fn stats(&self) -> UpdateStats {
        self.stats
    }

    /// What the last update changed in the tables of geometry (rects, fragments, extents), taken:
    /// empty unless it says it [edited](UpdateStats::edited).
    pub fn take_edits(&mut self) -> Edits {
        std::mem::take(&mut self.edits)
    }

    fn bring_up_to_date(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        defer_paint: bool,
    ) -> bool {
        self.stats = UpdateStats::default();
        self.edits = Edits::default();
        let key = (
            snapshot.revision,
            [snapshot.viewport.0.to_bits(), snapshot.viewport.1.to_bits()],
            self.fonts.generation(),
        );
        if let Some(changed) = self.try_same_key(snapshot, changes, key, defer_paint) {
            return changed;
        }
        if let Some(state) = &self.state {
            if state.key.2 != key.2 {
                self.svg_drawings.clear();
            } else {
                let _span = trace::span("layout", "invalidate_svg");
                svg::invalidate_drawings(
                    &mut self.svg_drawings,
                    &state.snapshot,
                    snapshot,
                    changes,
                );
            }
        }
        // 容器查询产生的第二遍与第一遍视口相同，只有继承自布局的实测值变化。
        // 同样沿用这棵树，避免把第一遍刚建立的测量缓存当作普通 DOM 补丁丢弃。
        let feedback = self.state.as_ref().is_some_and(|state| {
            state.key.1 == key.1
                && state.key.2 == key.2
                && changes.nodes.is_empty()
                && changes.removed.is_empty()
                && !changes.restyled_all
                && !changes.restyled.is_empty()
                && snapshot.styles.has_containers()
                && !state
                    .snapshot
                    .styles
                    .shares_container_measurements(&snapshot.styles)
                && state.tree.taffy.can_restore()
        });
        if !feedback
            && let Some(changed) = self.try_incremental(snapshot, changes, key, defer_paint)
        {
            return changed;
        }
        let _layout = trace::span("layout", "layout");
        let (previous, before) = self.take_previous(snapshot, changes, key, feedback);
        let rebuild = matches!(previous, Some(crate::tree::Reuse::Solver(_)));
        let mut tree = {
            let _span = trace::span("layout", "build_boxes");
            let _tag = verve::alloc_tag::scope(verve::alloc_tag::TREE);
            build(
                snapshot,
                &self.measurer,
                &self.fonts,
                &mut self.cache,
                previous,
            )
        };
        // DOM 结构变化仍需重建盒树拓扑，单独统计真正参加求解的盒数。
        let retained = tree.taffy.start_settle();
        self.stats.full = rebuild || !retained;
        let laid = self.settled_reusing(&mut tree);
        if trace::enabled() {
            tree.taffy.trace_probes();
        }
        self.stats.relayout_nodes = if !retained {
            tree.boxes.len()
        } else {
            tree.boxes
                .iter()
                .filter(|b| tree.taffy.solved(b.taffy))
                .count()
        };
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::PLACE_LIST);
        let changed = self.lay_out(snapshot, key, (tree, laid), before, None, defer_paint);
        if !snapshot.scroll_animations.is_empty() && !snapshot.scroll_offsets.is_empty() {
            let _ = self.apply_scroll_animations(defer_paint);
        }
        changed
    }

    /// 缩放和 DOM 变化都可保留静态分支。结构变化时还要重新校验求解节点身份。
    fn take_previous(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        key: (u64, [u32; 2], u64),
        feedback: bool,
    ) -> (Option<crate::tree::Reuse>, Option<Arc<DisplayList>>) {
        let Some(state) = self.state.take() else {
            return (None, self.prior_list.take());
        };
        let before = if state.key.1[0] == key.1[0] && state.key.2 == key.2 {
            state.list.or_else(|| self.prior_list.take())
        } else {
            self.prior_list = None;
            None
        };
        let resize = state.key.1 != key.1 || feedback;
        let dom_changed = !changes.nodes.is_empty();
        if state.key.2 != key.2
            || !changes.removed.is_empty()
            || (resize && dom_changed)
            || (!resize && !dom_changed)
        {
            return (None, before);
        }
        self.cache
            .rebind_viewport(&state.snapshot, snapshot, &changes.restyled, key.2);
        if changes.restyled_all {
            return (None, before);
        }
        self.scratch_laid = Some(state.laid);
        let old = &state.snapshot;
        if !state.tree.taffy.can_restore()
            || state.tree.floats
            || !state.tree.hoisted_parents.is_empty()
            || !old
                .dom
                .get(old.dom.html)
                .zip(snapshot.dom.get(snapshot.dom.html))
                .is_some_and(|(a, b)| std::ptr::eq(a, b))
            || !crate::incremental::same_inputs(old, snapshot, changes, &state.tree)
        {
            return (None, before);
        }
        if dom_changed {
            let solver = crate::tree::Reuse::Solver(crate::tree::Previous::for_dom(
                state.tree, old, snapshot, changes,
            ));
            return (Some(solver), before);
        }
        let _span = trace::span("layout", "viewport_inputs");
        let previous = crate::tree::Previous::new(state.tree, old, snapshot, &changes.restyled);
        (Some(crate::tree::Reuse::Viewport(previous)), before)
    }

    fn try_same_key(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        key: (u64, [u32; 2], u64),
        defer_paint: bool,
    ) -> Option<bool> {
        let state = self.state.as_mut()?;
        if state.key != key || !changes.is_empty() {
            return None;
        }
        if state.snapshot_offsets != snapshot.scroll_offsets {
            state.snapshot_offsets = snapshot.scroll_offsets.clone();
            state.scroll = snapshot.scroll_offsets.clone();
            let scrolled = self.scroll(defer_paint);
            if !defer_paint {
                let _ = self.ensure_display_list();
            }
            return Some(scrolled);
        }
        if !defer_paint && (state.list.is_none() || state.pending_paint.is_some()) {
            let _ = self.ensure_display_list();
            return Some(true);
        }
        Some(false)
    }

    fn try_incremental(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        key: (u64, [u32; 2], u64),
        defer_paint: bool,
    ) -> Option<bool> {
        let state = self.state.as_mut()?;
        if (state.key.1, state.key.2) != (key.1, key.2) {
            return None;
        }
        let step = classify(
            (&state.snapshot, snapshot),
            &state.tree,
            changes,
            &*self.measurer,
        );
        if let Some(movement) =
            position::Moves::prepare(state, snapshot, changes, &step, &*self.measurer)
        {
            let _span = trace::span("layout", "position");
            state
                .tree
                .note_look_change(&state.snapshot, snapshot, changes);
            let changed = movement.install(state);
            return Some(self.apply_paint_step(snapshot, key, changed, defer_paint, true));
        }
        if trace::enabled() {
            step.trace_update(&state.snapshot, snapshot, changes);
        }
        if matches!(&step, Step::Skip | Step::Paint(_)) {
            state
                .tree
                .note_look_change(&state.snapshot, snapshot, changes);
        }
        match step {
            Step::Skip => self.adopt_without_layout(snapshot, key, defer_paint),
            Step::Paint(patches) => {
                Some(self.apply_paint_step(snapshot, key, patches, defer_paint, false))
            }
            Step::Holders(holders) => {
                self.run_holders_step(snapshot, changes, key, &holders, defer_paint)
            }
            Step::Patch {
                looks,
                holders,
                restyles,
            } => {
                let Some(patch) = prepare_patch(
                    snapshot,
                    &state.tree,
                    &self.measurer,
                    &self.fonts,
                    &mut self.cache,
                    (&looks, &holders, &restyles),
                ) else {
                    return self.try_subtree_fallback(snapshot, changes, key, defer_paint);
                };
                if patch.can_repaint(&state.tree) {
                    state
                        .tree
                        .note_look_change(&state.snapshot, snapshot, changes);
                    return Some(self.apply_paint_step(
                        snapshot,
                        key,
                        patch.into_looks(),
                        defer_paint,
                        false,
                    ));
                }
                let _layout = trace::span("layout", "layout");
                let state = self.state.take().expect("the state was just read");
                Some(self.apply_patch_step(snapshot, key, state, patch, defer_paint))
            }
            Step::Subtree(container) => {
                self.run_subtree_step(snapshot, key, container, defer_paint)
            }
            Step::Full => None,
        }
    }

    fn adopt_without_layout(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        defer_paint: bool,
    ) -> Option<bool> {
        let state = self.state.as_mut()?;
        state.adopt(snapshot, key);
        let scrolled = state.moved_by(snapshot) && self.scroll(defer_paint);
        if !defer_paint
            && self
                .state
                .as_ref()
                .is_some_and(|s| s.list.is_none() || s.pending_paint.is_some())
        {
            let _ = self.ensure_display_list();
            return Some(true);
        }
        Some(scrolled)
    }

    fn run_holders_step(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        key: (u64, [u32; 2], u64),
        holders: &[usize],
        defer_paint: bool,
    ) -> Option<bool> {
        let state = self.state.as_ref()?;
        if let Some(rereads) = reread(
            snapshot,
            &state.tree,
            &self.measurer,
            &self.fonts,
            &mut self.cache,
            holders,
        ) {
            let _layout = trace::span("layout", "layout");
            if !defer_paint
                && self
                    .state
                    .as_ref()
                    .is_some_and(|s| s.pending_paint.is_some())
            {
                let _ = self.ensure_display_list();
            }
            let state = self.state.take().expect("the state was just read");
            return Some(self.reread_blocks(snapshot, key, state, rereads, defer_paint));
        }
        // A text-bearing block whose own box dimensions/margins changed (`height`, `width`, etc.)
        // cannot use `edit_in_place` (`allow_restyle = false`), but can still patch its Taffy
        // style in place via `Step::Patch` instead of rebuilding `BoxTree`.
        if let Some(patch) = prepare_patch(
            snapshot,
            &state.tree,
            &self.measurer,
            &self.fonts,
            &mut self.cache,
            (&[], holders, &[]),
        ) {
            let _layout = trace::span("layout", "layout");
            let state = self.state.take().expect("the state was just read");
            return Some(self.apply_patch_step(snapshot, key, state, patch, defer_paint));
        }
        self.try_subtree_fallback(snapshot, changes, key, defer_paint)
    }

    fn try_subtree_fallback(
        &mut self,
        snapshot: &Snapshot,
        changes: &Changes,
        key: (u64, [u32; 2], u64),
        defer_paint: bool,
    ) -> Option<bool> {
        let state = self.state.as_ref()?;
        let container = find_subtree_root((&state.snapshot, snapshot), &state.tree, changes)?;
        self.run_subtree_step(snapshot, key, container, defer_paint)
    }

    fn run_subtree_step(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        container: usize,
        defer_paint: bool,
    ) -> Option<bool> {
        let state = self.state.as_ref()?;
        let prepared = prepare_subtree(
            snapshot,
            &state.tree,
            &self.measurer,
            &self.fonts,
            &mut self.cache,
            container,
        )?;
        let _layout = trace::span("layout", "layout");
        let state = self.state.take().expect("the state was just read");
        Some(self.apply_subtree_step(snapshot, key, state, prepared, defer_paint))
    }

    fn apply_subtree_step(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        mut state: State,
        prepared: PreparedSubtree,
        defer_paint: bool,
    ) -> bool {
        state.tree.taffy.forget_settle();
        let container = prepared.container;
        let old_start = prepared.old_start;
        let old_end = prepared.old_end;
        let new_len = prepared.new_len();
        self.stats.relayout_nodes = install_subtree(&mut state.tree, &self.measurer, prepared);
        if self.try_apply_subtree_fast(
            snapshot,
            key,
            &mut state,
            (container, old_start, old_end, new_len),
            defer_paint,
        ) {
            self.state = Some(state);
            self.measurer.finish_layout();
            return true;
        }
        state.tree.skip_float_dirty = true;
        let laid = self.settled_reusing(&mut state.tree);
        state.tree.skip_float_dirty = false;
        let before = state.list.or_else(|| self.prior_list.take());
        self.scratch_laid = Some(state.laid);
        self.lay_out(snapshot, key, (state.tree, laid), before, None, defer_paint)
    }

    /// Runs an isolated `Step::Subtree` update entirely in O(subtree) time: local Taffy solve on
    /// `container`, in-place `Laid` / `Scrollers` / `Placed` splice, and clean-chunk skipping in
    /// `Painter`. Returns `false` (leaving `state.tree` spliced) to fall back to full settle+paint.
    fn try_apply_subtree_fast(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        state: &mut State,
        (container, old_start, old_end, new_len): (usize, usize, usize, usize),
        defer_paint: bool,
    ) -> bool {
        if defer_paint
            || !state.placed_fresh
            || state.painted_stale
            || state.sticky
            || state.painted.has_static_sticky
            || self.selection.is_some()
            || self.highlights_text()
            || state.snapshot_offsets != snapshot.scroll_offsets
            || state.list.is_none()
            || state.drawings.is_none()
        {
            return false;
        }
        if !try_settle_subtree(
            &mut state.tree,
            &*self.measurer,
            container,
            old_start,
            old_end,
            new_len,
            &mut state.laid,
        ) {
            return false;
        }
        if !state
            .scrollers
            .try_splice_subtree(&state.tree, old_start, old_end, new_len)
        {
            return false;
        }
        // Release `located` so `Arc::make_mut(&mut state.painted)` mutates in place with zero copy.
        state.located = OnceLock::new();
        let placed_mut = Arc::make_mut(&mut state.painted);
        if !placed_mut.try_splice_subtree(
            &state.tree,
            &state.laid,
            &state.scrollers,
            &state.scroll,
            container,
            old_start,
            old_end,
            new_len,
        ) {
            return false;
        }
        let delta = new_len as isize - (old_end - old_start) as isize;
        if delta != 0
            && let Some(drawings) = state.drawings.as_mut()
            && !drawings.is_empty()
        {
            let old = std::mem::take(drawings);
            *drawings = old
                .into_iter()
                .map(|(k, v)| {
                    let next = if k >= old_end {
                        (k as isize + delta) as usize
                    } else {
                        k
                    };
                    (next, v)
                })
                .collect();
        }
        self.repaint_subtree(snapshot, key, state, container, old_start + new_len);
        true
    }

    fn repaint_subtree(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        state: &mut State,
        container: usize,
        new_end: usize,
    ) {
        let mut ancestors = Vec::new();
        let mut cur = state.tree.boxes[container].flat_parent();
        while let Some(p) = cur {
            if !ancestors.contains(&p) {
                ancestors.push(p);
            }
            cur = state.tree.boxes[p].flat_parent();
        }
        let mut cur = state.tree.boxes[container].parent();
        while let Some(p) = cur {
            if !ancestors.contains(&p) {
                ancestors.push(p);
            }
            cur = state.tree.boxes[p].parent();
        }
        let clean_skip = paint::CleanSkip {
            dirty: container..new_end,
            ancestors,
        };
        let selection = Highlights::default();
        let caret = editable_caret(snapshot, &*self.measurer, &state.tree, self.selection);
        let text = Text {
            measurer: &*self.measurer,
            snapshot,
            selection: &selection,
            caret,
        };
        let drawings = state.drawings.as_ref().expect("drawings checked above");
        let before = state.list.take().or_else(|| self.prior_list.take());
        state.scroller_offsets = state.painted.scroll_map();
        let (built, rebuilt, reused) = list_for_with_skip(
            &state.tree,
            &state.laid,
            &state.scroller_offsets,
            &state.painted,
            &text,
            drawings,
            before.as_deref(),
            Some(clean_skip),
        );
        self.stats.moved = true;
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        let list = self.adopt(built);
        state.key = key;
        state.snapshot = snapshot.clone();
        state.lines = OnceLock::new();
        state.ranks = OnceLock::new();
        state.list = Some(list);
        state.caret_box = caret.map(|c| c.box_index);
        state.pending_paint = None;
    }

    fn settled_reusing(&mut self, tree: &mut BoxTree) -> Laid {
        let _span = trace::span("layout", "settle");
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::SETTLE);
        let laid = if let Some(mut laid) = self.scratch_laid.take() {
            settle_into(tree, &*self.measurer, &mut laid);
            laid
        } else {
            settle(tree, &*self.measurer)
        };
        self.cache.update_remembered_sizes(tree, &laid);
        laid
    }

    fn defer_paint_step(
        &mut self,
        looks: Vec<usize>,
        flags: (bool, bool, bool, bool),
        (touched_svg, scroll_moved, moved): (bool, bool, bool),
    ) -> bool {
        let (calm, canvas_only, opacity_only, _) = flags;
        let state = self.state.as_mut().expect("paint step has state");
        if touched_svg {
            if let Some(list) = state.list.take() {
                self.prior_list = Some(list);
            }
            state.pending_paint = None;
        } else if state.list.is_some() {
            let pending = state.pending_paint.get_or_insert(PendingPaint {
                looks: Vec::new(),
                calm: true,
                canvas_only: true,
                opacity_only: true,
                moved: false,
            });
            pending.looks.extend(looks);
            pending.calm &= calm;
            pending.canvas_only &= canvas_only;
            pending.opacity_only &= opacity_only;
            pending.moved |= moved;
        }
        if scroll_moved {
            let _ = self.scroll(true);
        }
        true
    }

    fn apply_paint_step(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        patches: Vec<(usize, Rc<crate::props::BoxProps>)>,
        defer_paint: bool,
        repositioned: bool,
    ) -> bool {
        let state = self.state.as_mut().expect("paint step has state");
        let looks: Vec<usize> = patches.iter().map(|(index, _)| *index).collect();
        let touched_svg = looks.iter().any(|&index| {
            !state.tree.boxes[index].anonymous
                && svg::is_root(snapshot, state.tree.boxes[index].node)
        });
        let placement_changed = repositioned
            || patches
                .iter()
                .any(|(i, p)| state.tree.boxes[*i].props.transform() != p.transform());
        let calm = !touched_svg
            && !placement_changed
            && patches
                .iter()
                .all(|(index, props)| calm(&state.tree.boxes[*index].props, props));
        let canvas_only = calm
            && patches.iter().all(|(i, p)| {
                let b = &state.tree.boxes[*i];
                !b.anonymous && canvas_frame_only(&b.props, p, &state.snapshot, snapshot, b.node)
            });
        let opacity_only = !touched_svg
            && !placement_changed
            && !canvas_only
            && patches.iter().all(|(i, p)| {
                let b = &state.tree.boxes[*i];
                !b.anonymous && opacity_change_only(&b.props, p, &state.snapshot, snapshot, b.node)
            });
        for (index, props) in patches {
            state.tree.boxes[index].props = props;
            state.tree.boxes[index].shed_style();
            state.tree.record_node_features(index);
        }
        if touched_svg {
            state.drawings = None;
            state.located = OnceLock::new();
        }
        let range_changed = if placement_changed {
            self.stats.moved = true;
            position::refresh(state, snapshot, &looks, repositioned, touched_svg)
        } else {
            false
        };
        // An outside marker is read again with its item: its colour is its own style's.
        reread_markers(
            &mut state.tree,
            snapshot,
            &self.measurer,
            &self.fonts,
            &looks,
        );
        state.adopt(snapshot, key);
        let scroll_moved = state.moved_by(snapshot);
        let moved = scroll_moved || placement_changed;
        if defer_paint {
            return self.defer_paint_step(
                looks,
                (calm, canvas_only, opacity_only, placement_changed),
                (touched_svg, scroll_moved || range_changed, moved),
            );
        }
        if state.list.is_none() || state.pending_paint.is_some() {
            if let Some(pending) = state.pending_paint.take() {
                let mut merged = pending.looks;
                merged.extend(looks);
                merged.sort_unstable();
                merged.dedup();
                return self.repaint(
                    &merged,
                    pending.calm && calm,
                    pending.canvas_only && canvas_only,
                    pending.opacity_only && opacity_only,
                    pending.moved || moved,
                );
            }
            let _ = self.ensure_display_list();
            return true;
        }
        self.repaint(&looks, calm, canvas_only, opacity_only, moved)
    }

    /// The blocks `rereads` were read again from `snapshot` and nothing else changed: their lines
    /// are put in the tree and it is laid out. When little moved ([`edit::changed_boxes`]) the
    /// places the painter reads are kept, only the chunks of the blocks are painted again and the
    /// tables of geometry are told what changed ([`LayoutEngine::edit_in_place`]); otherwise it is
    /// [`LayoutEngine::lay_out`].
    fn reread_blocks(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        mut state: State,
        rereads: Vec<Reread>,
        defer_paint: bool,
    ) -> bool {
        let read: Vec<usize> = rereads.iter().map(|read| read.index).collect();
        // What the old looks put outside the blocks' chunks (an outline, a group of opacity) is
        // not painted again by them, so the new looks have to keep it: `install` overwrites them.
        // A selection that highlights something is what the painter's tables here do not know.
        let quiet = !self.highlights_text()
            && rereads.iter().all(|read| {
                !state.tree.boxes[read.index].atomic
                    && !crate::incremental::inside_an_atom(&state.tree, read.index)
                    && calm(&state.tree.boxes[read.index].props, &read.props)
            });
        // 文字补丁可能引入相对单位，下一次缩放需重新核验这项条件。
        state.tree.recheck_units_on_resize();
        self.stats.relayout_nodes = install(&mut state.tree, &self.measurer, rereads);
        state.tree.inline_changes.clear();
        state.tree.track_inline_changes = true;
        let laid = self.settled_reusing(&mut state.tree);
        state.tree.track_inline_changes = false;
        let inline_changes = std::mem::take(&mut state.tree.inline_changes);
        let steady = quiet && scroll_steady(&state, &laid, snapshot);
        if steady {
            state.snapshot_offsets.clone_from(&snapshot.scroll_offsets);
            state.scroll.clone_from(&snapshot.scroll_offsets);
        }
        let fast = (steady && (defer_paint || (state.list.is_some() && state.drawings.is_some())))
            .then(|| {
                let before = Before {
                    was: &state.laid,
                    scrollers: &state.scrollers,
                    painted: &state.painted,
                    scroller_offsets: &state.scroller_offsets,
                    drawings: state.drawings.as_ref(),
                    list: state.list.as_ref(),
                    sticky: state.sticky,
                    scroll: &state.scroll,
                    changes: &inline_changes,
                    read: &read,
                    caret_box: state.caret_box,
                };
                self.edit_in_place(snapshot, (&state.tree, &laid), &before)
            })
            .flatten();
        let Some(InPlace {
            list,
            painted,
            edits,
            changed,
            caret_box,
        }) = fast
        else {
            // The styles are the same, so are which boxes scroll and are sticky.
            let same_styles = Some((state.sticky, state.scrollers));
            let before = state.list.or_else(|| self.prior_list.take());
            self.scratch_laid = Some(state.laid);
            return self.lay_out(
                snapshot,
                key,
                (state.tree, laid),
                before,
                same_styles,
                defer_paint,
            );
        };
        self.edits = edits;
        self.stats.edited = true;
        let placed_fresh = state.placed_fresh || !Arc::ptr_eq(&painted, &state.painted);
        let prev_laid = std::mem::replace(&mut state.laid, laid);
        self.scratch_laid = Some(prev_laid);
        self.state = Some(State {
            key,
            snapshot: snapshot.clone(),
            located: OnceLock::new(),
            painted,
            painted_stale: false,
            placed_fresh,
            lines: OnceLock::new(),
            ranks: OnceLock::new(),
            list,
            caret_box,
            pending_paint: None,
            ..state
        });
        self.measurer.finish_layout();
        changed
    }

    /// Applies an in-place [`PreparedPatch`] (combining paint-only props, inline rereads, and
    /// topology-preserving container Taffy style updates) without rebuilding `BoxTree`.
    fn apply_patch_step(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        mut state: State,
        patch: PreparedPatch,
        defer_paint: bool,
    ) -> bool {
        state.tree.recheck_units_on_resize();
        let (look_indices, dirty, out_of_flow_only) =
            install_patch(&mut state.tree, &self.measurer, patch);
        if !look_indices.is_empty() {
            reread_markers(
                &mut state.tree,
                snapshot,
                &self.measurer,
                &self.fonts,
                &look_indices,
            );
        }
        self.stats.relayout_nodes = dirty;
        state.tree.skip_float_dirty = out_of_flow_only;
        let laid = self.settled_reusing(&mut state.tree);
        state.tree.skip_float_dirty = false;
        let same_styles = Some((state.sticky, state.scrollers));
        let before = state.list.or_else(|| self.prior_list.take());
        self.scratch_laid = Some(state.laid);
        self.lay_out(
            snapshot,
            key,
            (state.tree, laid),
            before,
            same_styles,
            defer_paint,
        )
    }

    /// The list and places after an edit in place, or `None` when the whole layout is due: too
    /// much moved, something that scrolls or draws a picture did, or a chunk cannot be painted
    /// alone. The tables of geometry are told what moved ([`edit::edits_of`]) and nothing is
    /// placed for it.
    fn edit_in_place(
        &mut self,
        snapshot: &Snapshot,
        (tree, laid): (&BoxTree, &Laid),
        before: &Before,
    ) -> Option<InPlace> {
        let _span = trace::span("layout", "in_place");
        let changed = edit::changed_boxes(before.was, laid, tree)?;
        if !before.scrollers.same_page(tree, laid) {
            return None;
        }
        if (changed.moved.iter()).any(|index| {
            place::scrolls(tree, *index)
                || before.drawings.map_or_else(
                    || {
                        !tree.boxes[*index].anonymous
                            && svg::is_root(snapshot, tree.boxes[*index].node)
                    },
                    |drawings| drawings.contains_key(index),
                )
        }) {
            return None;
        }
        let placed = if changed.moved.is_empty() {
            before.painted.clone()
        } else if before.sticky {
            return None;
        } else {
            let placed = Arc::new(place(tree, laid, before.scrollers, before.scroll));
            placed
                .same_frames(before.scroller_offsets)
                .then_some(placed)?
        };
        // The blocks that have other lines than they had, which are the ones read again (their
        // looks may be new too) and any that was laid out to other lines without being read.
        let relaid: Vec<usize> = before
            .changes
            .iter()
            .filter(|(index, prev)| !edit::same_lines(prev, &tree.inline[*index]))
            .map(|(index, _)| *index)
            .collect();
        // What the tables are told comes first: a sticky box on the way ends it before any paint.
        let edits = edit::edits_of(
            tree,
            laid,
            before.scroller_offsets,
            &changed,
            (&relaid, before.changes),
        )?;
        let (Some(list_ref), Some(drawings_ref)) = (before.list, before.drawings) else {
            return Some(InPlace {
                list: None,
                painted: placed,
                edits,
                changed: true,
                caret_box: None,
            });
        };
        let dirty: Vec<usize> = (before.read.iter().chain(&relaid))
            .chain(&changed.moved)
            .copied()
            .collect();
        self.repaint_in_place(
            snapshot,
            (tree, laid, placed),
            (list_ref, drawings_ref, before.caret_box),
            (dirty, edits),
        )
    }

    fn repaint_in_place(
        &mut self,
        snapshot: &Snapshot,
        (tree, laid, placed): (&BoxTree, &Laid, Arc<Placed>),
        (list_ref, drawings_ref, prior_caret): (
            &Arc<DisplayList>,
            &HashMap<usize, Drawing>,
            Option<usize>,
        ),
        (mut dirty, edits): (Vec<usize>, Edits),
    ) -> Option<InPlace> {
        let caret = editable_caret(snapshot, &*self.measurer, tree, self.selection);
        let caret_box = caret.map(|c| c.box_index);
        dirty.extend(prior_caret);
        dirty.extend(caret_box);
        let selection = Highlights::default();
        let text = Text {
            measurer: &*self.measurer,
            snapshot,
            selection: &selection,
            caret,
        };
        let parts = (tree, laid, &*placed);
        let chunks = paint::repaint_chunks(parts, (&text, drawings_ref), (&dirty, true), list_ref)?;
        let (items, chunks, rebuilt, reused) = chunks::splice(list_ref, chunks);
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        let list = if rebuilt == 0 {
            list_ref.clone()
        } else {
            self.adopt(DisplayList {
                revision: 0,
                items,
                chunks,
                ..(**list_ref).clone()
            })
        };
        Some(InPlace {
            list: Some(list),
            painted: placed,
            edits,
            changed: rebuilt > 0,
            caret_box,
        })
    }

    /// Lays out `tree`, which stands for `snapshot`, and replaces what the engine keeps with the
    /// result. `before` is the list the engine had, for the chunks that did not change.
    /// When `defer_paint` is true, `svg::drawings` and `DisplayList` are deferred until requested.
    pub(crate) fn lay_out(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        (tree, laid): (BoxTree, Laid),
        before: Option<Arc<DisplayList>>,
        same_styles: Option<(bool, Scrollers)>,
        defer_paint: bool,
    ) -> bool {
        self.stats.moved = true;
        let (sticky, scrollers) = match same_styles {
            Some((sticky, scrollers)) => (sticky, scrollers.laid_again(&tree, &laid)),
            None => (
                tree.boxes
                    .iter()
                    .any(|node| node.props.position == Position::Sticky),
                Scrollers::of(&tree, &laid),
            ),
        };
        let scroll = snapshot.scroll_offsets.clone();
        let placing = trace::span("layout", "place");
        let placed = Arc::new(place(&tree, &laid, &scrollers, &scroll));
        let highlights = self.highlights_text();
        let blocks = (!defer_paint && highlights)
            .then(|| placements(&tree, &laid, |index| placed.rect[index]));
        drop(placing);
        let ranks = OnceLock::new();
        let scroller_offsets = placed.scroll_map();
        let (drawings, list, caret_box) = if defer_paint {
            if let Some(before) = before {
                self.prior_list = Some(before);
            }
            (None, None, None)
        } else {
            let (drawings, list, caret_box) = self.paint_fresh_list(
                snapshot,
                (&tree, &laid, &scroller_offsets, &placed),
                blocks.as_deref(),
                &ranks,
                before.as_deref(),
            );
            (Some(drawings), Some(list), caret_box)
        };
        let located = build_located(&placed, blocks);
        self.state = Some(State {
            key,
            snapshot: snapshot.clone(),
            located,
            painted: placed,
            painted_stale: false,
            placed_fresh: true,
            scroller_offsets,
            sticky,
            lines: OnceLock::new(),
            drawings,
            ranks,
            snapshot_offsets: snapshot.scroll_offsets.clone(),
            tree,
            laid,
            scrollers,
            scroll,
            list,
            caret_box,
            pending_paint: None,
        });
        self.measurer.finish_layout();
        true
    }

    fn paint_fresh_list(
        &mut self,
        snapshot: &Snapshot,
        (tree, laid, offsets, placed): (&BoxTree, &Laid, &ScrollMap, &Placed),
        blocks: Option<&[Placement]>,
        ranks: &OnceLock<HashMap<NodeId, usize>>,
        before: Option<&DisplayList>,
    ) -> (HashMap<usize, Drawing>, Arc<DisplayList>, Option<usize>) {
        let selection = match blocks {
            Some(blocks) => self.highlights(snapshot, blocks, ranks),
            None => Highlights::default(),
        };
        let caret = editable_caret(snapshot, &*self.measurer, tree, self.selection);
        let text = Text {
            measurer: &*self.measurer,
            snapshot,
            selection: &selection,
            caret,
        };
        let drawings = svg::drawings(
            snapshot,
            tree,
            laid,
            placed,
            &mut self.svg_cache,
            &mut self.svg_drawings,
        );
        let (built, rebuilt, reused) =
            list_for(tree, laid, offsets, placed, &text, &drawings, before);
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        let list = self.adopt(built);
        (drawings, list, caret.map(|c| c.box_index))
    }
}
