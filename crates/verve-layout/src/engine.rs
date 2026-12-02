//! The layout engine: a snapshot in, geometry and a display list out.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use verve_dom::{Changes, NodeId, Rect, Snapshot, SvgBox};

use crate::cache::LayoutCache;
use crate::chunks;
use crate::display_list::DisplayList;
use crate::edit::{self, Edits};
use crate::engine_helpers::{
    calm, editable_caret, is_editable_focus, list_changed, list_for, placements, rects_of,
    reread_markers, scroll_table,
};
use crate::fonts::FontRegistry;
use crate::incremental::{
    PreparedPatch, Reread, Step, UpdateStats, classify, install, install_patch, prepare_patch,
    reread,
};
use crate::inline::InlineLayout;
use crate::inline::query::{self, Placement, View};
use crate::layout::{Laid, settle};
use crate::measure::TextMeasurer;
use crate::paint::{self, Text};
use crate::place::{self, Placed, Scrollers, place};
use crate::props::Position;
use crate::shaping::CachedMeasurer;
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
    shapes: Arc<CachedMeasurer>,
    fonts: FontRegistry,
    /// The document's selection, as the DOM says its ends.
    selection: Option<Selection>,
    /// The boxes inside the inline SVGs of the last layout, by the text of the drawing.
    svg_cache: svg::Cache,
    /// Bounded cache of parsed `BoxProps` and `TextStyle` shared across full rebuilds.
    cache: LayoutCache,
    /// The last built display list retained across deferred geometry updates so the next paint
    /// still reuses unchanged chunks.
    prior_list: Option<Arc<DisplayList>>,
    pub(crate) state: Option<State>,
    /// What the last update did.
    stats: UpdateStats,
    /// What the last update changed in the tables of geometry, when it says so
    /// ([`UpdateStats::edited`]).
    edits: Edits,
}

/// The two ends of a selection: a node and an offset each.
type Selection = ((NodeId, usize), (NodeId, usize));

/// Paint-only box changes accumulated while display-list construction is deferred.
struct PendingPaint {
    looks: Vec<usize>,
    calm: bool,
    moved: bool,
}

pub(crate) struct State {
    /// The snapshot's revision, the viewport and the faces it was laid out for.
    key: (u64, [u32; 2], u64),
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
    painted_stale: bool,
    /// Whether `painted` was computed from the current `scroll` offsets (false after any
    /// frame-only scroll until re-placed), allowing `located()` and geometry/scroll queries to
    /// reuse `painted` directly without re-running `place()`.
    pub(crate) placed_fresh: bool,
    /// How far each box was scrolled (clamped) when the list was made, by box; and which boxes
    /// are frames. A scroll that moves frames only is a new table of offsets over the same items.
    pub(crate) offsets: Vec<[f32; 2]>,
    frames: Vec<bool>,
    /// Whether any box is sticky: where it sticks depends on the offsets, so it is in the items.
    sticky: bool,
    /// The same in layout coordinates (neither scrolled nor moved by a `transform`), worked out
    /// when `offset*` first asks for an inline element or what holds one.
    pub(crate) lines: OnceLock<HashMap<NodeId, Vec<Rect>>>,
    /// The document order of the nodes, for the questions about ranges; worked out at the first.
    pub(crate) ranks: OnceLock<HashMap<NodeId, usize>>,
    /// The scroll offsets the snapshot had when this was last brought up to date.
    snapshot_offsets: HashMap<NodeId, [f32; 2]>,
    pub(crate) tree: BoxTree,
    pub(crate) laid: Laid,
    /// The boxes that scroll, for this tree and layout.
    pub(crate) scrollers: Scrollers,
    /// The offsets scroll containers were asked to be at.
    pub(crate) scroll: HashMap<NodeId, [f32; 2]>,
    /// The inline SVGs, by box; `None` until needed for painting or SVG geometry queries.
    drawings: Option<HashMap<usize, Drawing>>,
    /// The display list; `None` while deferred by [`LayoutEngine::update_geometry`].
    pub(crate) list: Option<Arc<DisplayList>>,
    /// Box holding the `contenteditable` caret painted in `list`, if any.
    caret_box: Option<usize>,
    /// Paint-only box changes waiting to be applied to `list` when it is next requested.
    pending_paint: Option<PendingPaint>,
}

/// What an edit in place is made from: the layout before it.
struct Before<'a> {
    was: &'a Laid,
    scrollers: &'a Scrollers,
    painted: &'a Arc<Placed>,
    offsets: &'a [[f32; 2]],
    frames: &'a [bool],
    drawings: Option<&'a HashMap<usize, Drawing>>,
    list: Option<&'a Arc<DisplayList>>,
    sticky: bool,
    scroll: &'a HashMap<NodeId, [f32; 2]>,
    /// The lines of each box before the blocks were read again, and which blocks were.
    lines: &'a [Option<Arc<InlineLayout>>],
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
fn settled(tree: &mut BoxTree) -> Laid {
    let _span = trace::span("layout", "settle");
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::SETTLE);
    settle(tree)
}

/// The boxes of a layout where the offsets put them.
pub(crate) struct Located {
    pub(crate) placed: Arc<Placed>,
    /// The lines of every block of inline content, placed on the screen.
    pub(crate) blocks: Vec<Placement>,
    /// The border box of an inline element on each line it has content on.
    pub(crate) spans: HashMap<NodeId, Vec<Rect>>,
    pub(crate) rects: HashMap<NodeId, Rect>,
}

impl State {
    pub(crate) fn located(&self) -> &Located {
        self.located.get_or_init(|| {
            let placed = if self.placed_fresh {
                Arc::clone(&self.painted)
            } else {
                Arc::new(place(&self.tree, &self.laid, &self.scrollers, &self.scroll))
            };
            let blocks = placements(&self.tree, &self.laid, |index| placed.rect[index]);
            let spans = query::span_rects(&blocks);
            let rects = rects_of(
                &self.tree,
                &self.laid,
                &placed,
                &spans,
                self.drawings.as_ref(),
            );
            Located {
                placed,
                blocks,
                spans,
                rects,
            }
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
            svg_cache: svg::Cache::new(),
            cache: LayoutCache::default(),
            prior_list: None,
            state: None,
            stats: UpdateStats::default(),
            edits: Edits::default(),
        }
    }

    /// Notes a face the page registered with `@font-face`; every later layout asks for it by its
    /// family. Answers whether the face is new, in which case the next [`LayoutEngine::update`]
    /// lays everything out again (text laid out in a fallback font is shaped again).
    pub fn register_font(&mut self, family: &str, weight: f32, italic: bool) -> bool {
        self.fonts.register(family, weight, italic)
    }

    /// The measurer text is shaped with.
    pub fn measurer(&self) -> &Arc<dyn TextMeasurer> {
        &self.measurer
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
        if let Some(changed) = self.try_incremental(snapshot, changes, key, defer_paint) {
            return changed;
        }
        let _layout = trace::span("layout", "layout");
        // A whole new tree is made from the snapshot alone: the old state is of use only for the
        // list it drew (chunks that did not change are kept from it). Letting the rest go first
        // keeps the peak at one tree and its tables, not two.
        let before = self
            .state
            .take()
            .and_then(|state| state.list)
            .or_else(|| self.prior_list.take());
        let mut tree = {
            let _tag = verve::alloc_tag::scope(verve::alloc_tag::TREE);
            build(snapshot, &self.measurer, &self.fonts, &mut self.cache)
        };
        self.stats.relayout_nodes = tree.boxes.len();
        self.stats.full = true;
        let laid = settled(&mut tree);
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::PLACE_LIST);
        self.lay_out(snapshot, key, (tree, laid), before, None, defer_paint)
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
        match classify(
            (&state.snapshot, snapshot),
            &state.tree,
            changes,
            &*self.measurer,
        ) {
            Step::Skip => {
                state.adopt(snapshot, key);
                let moved = state.moved_by(snapshot);
                let scrolled = moved && self.scroll(defer_paint);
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
            Step::Paint(patches) => {
                Some(self.apply_paint_step(snapshot, key, patches, defer_paint))
            }
            Step::Holders(holders) => {
                let rereads = reread(
                    snapshot,
                    &state.tree,
                    &self.measurer,
                    &self.fonts,
                    &mut self.cache,
                    &holders,
                )?;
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
                Some(self.reread_blocks(snapshot, key, state, rereads, defer_paint))
            }
            Step::Patch {
                looks,
                holders,
                restyles,
            } => {
                let patch = prepare_patch(
                    snapshot,
                    &state.tree,
                    &self.measurer,
                    &self.fonts,
                    &mut self.cache,
                    (&looks, &holders, &restyles),
                )?;
                let _layout = trace::span("layout", "layout");
                let state = self.state.take().expect("the state was just read");
                Some(self.apply_patch_step(snapshot, key, state, patch, defer_paint))
            }
            Step::Full => None,
        }
    }

    fn apply_paint_step(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        patches: Vec<(usize, crate::props::BoxProps)>,
        defer_paint: bool,
    ) -> bool {
        let state = self.state.as_mut().expect("paint step has state");
        let looks: Vec<usize> = patches.iter().map(|(index, _)| *index).collect();
        let touched_svg = looks.iter().any(|&index| {
            !state.tree.boxes[index].anonymous
                && svg::is_root(snapshot, state.tree.boxes[index].node)
        });
        let calm = !touched_svg
            && patches
                .iter()
                .all(|(index, props)| calm(&state.tree.boxes[*index].props, props));
        for (index, props) in patches {
            state.tree.boxes[index].props = props;
            state.tree.boxes[index].shed_style();
        }
        if touched_svg {
            state.drawings = None;
            state.located = OnceLock::new();
        }
        // An outside marker is read again with its item: its colour is its own style's.
        reread_markers(
            &mut state.tree,
            snapshot,
            &self.measurer,
            &self.fonts,
            &looks,
        );
        state.adopt(snapshot, key);
        let moved = state.moved_by(snapshot);
        if defer_paint {
            if touched_svg {
                if let Some(list) = state.list.take() {
                    self.prior_list = Some(list);
                }
                state.pending_paint = None;
            } else if state.list.is_some() {
                match &mut state.pending_paint {
                    Some(pending) => {
                        pending.looks.extend(looks);
                        pending.calm &= calm;
                        pending.moved |= moved;
                    }
                    None => {
                        state.pending_paint = Some(PendingPaint { looks, calm, moved });
                    }
                }
            }
            if moved {
                let _ = self.scroll(true);
            }
            return true;
        }
        if state.list.is_none() || state.pending_paint.is_some() {
            if let Some(pending) = state.pending_paint.take() {
                let mut merged = pending.looks;
                merged.extend(looks);
                merged.sort_unstable();
                merged.dedup();
                return self.repaint(&merged, pending.calm && calm, pending.moved || moved);
            }
            let _ = self.ensure_display_list();
            return true;
        }
        self.repaint(&looks, calm, moved)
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
        let lines = state.tree.inline.clone();
        let read: Vec<usize> = rereads.iter().map(|read| read.index).collect();
        // What the old looks put outside the blocks' chunks (an outline, a group of opacity) is
        // not painted again by them, so the new looks have to keep it: `install` overwrites them.
        // A selection that highlights something is what the painter's tables here do not know.
        let quiet = self.selection.is_none_or(|(from, to)| from == to)
            && rereads
                .iter()
                .all(|read| calm(&state.tree.boxes[read.index].props, &read.props));
        self.stats.relayout_nodes = install(&mut state.tree, &self.measurer, rereads);
        let laid = settled(&mut state.tree);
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
                    offsets: &state.offsets,
                    frames: &state.frames,
                    drawings: state.drawings.as_ref(),
                    list: state.list.as_ref(),
                    sticky: state.sticky,
                    scroll: &state.scroll,
                    lines: &lines,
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
        self.state = Some(State {
            key,
            snapshot: snapshot.clone(),
            located: OnceLock::new(),
            painted,
            painted_stale: false,
            placed_fresh,
            lines: OnceLock::new(),
            ranks: OnceLock::new(),
            laid,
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
        let (look_indices, dirty) = install_patch(&mut state.tree, &self.measurer, patch);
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
        let laid = settled(&mut state.tree);
        let same_styles = Some((state.sticky, state.scrollers));
        let before = state.list.or_else(|| self.prior_list.take());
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
            (placed.frame == before.frames).then_some(placed)?
        };
        // The blocks that have other lines than they had, which are the ones read again (their
        // looks may be new too) and any that was laid out to other lines without being read.
        let relaid: Vec<usize> = (tree.holders.iter().copied())
            .filter(|&index| !edit::same_lines(&before.lines[index], &tree.inline[index]))
            .collect();
        // What the tables are told comes first: a sticky box on the way ends it before any paint.
        let edits = edit::edits_of(
            tree,
            laid,
            before.offsets,
            &changed,
            (&relaid, before.lines),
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
        let selection = HashMap::new();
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
                items: items.into(),
                chunks: chunks.into(),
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
    fn lay_out(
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
        let has_selection = self.selection.is_some();
        let blocks = (!defer_paint && has_selection)
            .then(|| placements(&tree, &laid, |index| placed.rect[index]));
        drop(placing);
        let ranks = OnceLock::new();
        let (drawings, list, caret_box) = if defer_paint {
            if let Some(before) = before {
                self.prior_list = Some(before);
            }
            (None, None, None)
        } else {
            let selection = match blocks.as_deref() {
                Some(blocks) => self.selection_boxes(snapshot, blocks, &ranks),
                None => HashMap::new(),
            };
            let caret = editable_caret(snapshot, &*self.measurer, &tree, self.selection);
            let text = Text {
                measurer: &*self.measurer,
                snapshot,
                selection: &selection,
                caret,
            };
            let drawings = svg::drawings(snapshot, &tree, &laid, &placed, &mut self.svg_cache);
            let (built, rebuilt, reused) = list_for(
                &tree,
                &laid,
                &scrollers,
                &placed,
                &text,
                &drawings,
                before.as_deref(),
            );
            self.stats.rebuilt_chunks = rebuilt;
            self.stats.reused_chunks = reused;
            let list = self.adopt(built);
            (Some(drawings), Some(list), caret.map(|c| c.box_index))
        };
        let (offsets, frames) = (placed.offset.clone(), placed.frame.clone());
        let located = build_located(&tree, &laid, &placed, blocks, drawings.as_ref());
        self.state = Some(State {
            key,
            snapshot: snapshot.clone(),
            located,
            painted: placed,
            painted_stale: false,
            placed_fresh: true,
            offsets,
            frames,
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

    /// The boxes `looks` look different and nothing else changed. When the chunks they are in can
    /// be painted alone (`calm` says the change keeps what the painter keeps outside them) and
    /// nothing moved, only those chunks are made again, and no box is placed again; otherwise
    /// [`LayoutEngine::replace`]. Answers whether the list changed.
    fn repaint(&mut self, looks: &[usize], calm: bool, moved: bool) -> bool {
        let _span = trace::span("layout", "repaint");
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
                at.offset != state.offsets[at.index] || at.frame != state.frames[at.index]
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
            items: items.into(),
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
    fn replace_deferred(&mut self) -> bool {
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
        let (offsets, frames) = (placed.offset.clone(), placed.frame.clone());
        state.located = OnceLock::new();
        state.painted = placed;
        state.painted_stale = false;
        state.placed_fresh = true;
        state.offsets = offsets;
        state.frames = frames;
        true
    }

    /// Places the laid-out boxes again, for new scroll offsets. Answers whether the list changed.
    fn replace(&mut self) -> bool {
        self.stats.moved = true;
        self.ensure_drawings();
        let Some(mut state) = self.state.take() else {
            return false;
        };
        state.pending_paint = None;
        let placed = Arc::new(place(
            &state.tree,
            &state.laid,
            &state.scrollers,
            &state.scroll,
        ));
        let blocks = placements(&state.tree, &state.laid, |index| placed.rect[index]);
        let selection = self.selection_boxes(&state.snapshot, &blocks, &state.ranks);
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
        let (built, rebuilt, reused) = list_for(
            &state.tree,
            &state.laid,
            &state.scrollers,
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
        let spans = query::span_rects(&blocks);
        let (offsets, frames) = (placed.offset.clone(), placed.frame.clone());
        self.state = Some(State {
            located: OnceLock::from(Located {
                rects: rects_of(
                    &state.tree,
                    &state.laid,
                    &placed,
                    &spans,
                    state.drawings.as_ref(),
                ),
                placed: placed.clone(),
                blocks,
                spans,
            }),
            painted: placed,
            painted_stale: false,
            placed_fresh: true,
            offsets,
            frames,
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
        if state.sticky {
            return if defer_paint || no_list {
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
        }
        // Only the boxes that scroll can differ: the rest are at zero and are no frames.
        let now = place::scrolling(&state.tree, &state.laid, &state.scrollers, &state.scroll);
        let moved = |at: &place::Scrolled| at.offset != state.offsets[at.index];
        if now
            .iter()
            .any(|at| at.frame != state.frames[at.index] || (moved(at) && !at.frame))
        {
            return if defer_paint || no_list {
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
        }
        if !now.iter().any(moved) {
            return false;
        }
        self.stats.moved = true;
        if no_list {
            if let Some(state) = &mut self.state {
                for at in &now {
                    state.offsets[at.index] = at.offset;
                }
                state.located = OnceLock::new();
                state.painted_stale = true;
                state.placed_fresh = false;
            }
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
                state.offsets[at.index] = at.offset;
            }
            state.located = OnceLock::new();
            state.placed_fresh = false;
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
    fn selection_boxes(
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
    fn adopt(&mut self, mut list: DisplayList) -> Arc<DisplayList> {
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
            let _ = self.repaint(&looks, pending.calm, pending.moved);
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
        let (placed, offsets, frames, blocks, located) =
            self.resolved_placement(state.painted_stale, &state);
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
        let (built, rebuilt, reused) = list_for(
            &state.tree,
            &state.laid,
            &state.scrollers,
            &placed,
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
            located: located.unwrap_or(state.located),
            painted: placed,
            painted_stale: false,
            placed_fresh,
            offsets,
            frames,
            list: Some(list.clone()),
            caret_box: caret.map(|c| c.box_index),
            pending_paint: None,
            ..state
        });
        self.measurer.finish_layout();
        list
    }

    #[allow(clippy::type_complexity)]
    fn resolved_placement(
        &self,
        stale: bool,
        state: &State,
    ) -> (
        Arc<Placed>,
        Vec<[f32; 2]>,
        Vec<bool>,
        Option<Vec<Placement>>,
        Option<OnceLock<Located>>,
    ) {
        let need_blocks = self.selection.is_some();
        if stale {
            let placed = Arc::new(place(
                &state.tree,
                &state.laid,
                &state.scrollers,
                &state.scroll,
            ));
            let (offsets, frames) = (placed.offset.clone(), placed.frame.clone());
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
            (placed, offsets, frames, blocks, located)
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
            (
                placed,
                state.offsets.clone(),
                state.frames.clone(),
                blocks,
                None,
            )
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
fn scroll_steady(state: &State, laid: &Laid, snapshot: &Snapshot) -> bool {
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
            .all(|at| at.offset == state.offsets[at.index] && at.frame == state.frames[at.index]))
}

/// Builds a pre-populated [`Located`] cell when `blocks` were already placed for a selection, or
/// leaves the cell empty so full-tree rect/span tables are built lazily on demand.
fn build_located(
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
