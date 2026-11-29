//! The layout engine: a snapshot in, geometry and a display list out.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use verve_dom::{Align, Changes, NodeId, OffsetBox, Rect, ScrollRequest, Snapshot};

use crate::chunks;
use crate::display_list::DisplayList;
use crate::edit::{self, Edits};
use crate::fonts::FontRegistry;
use crate::geometry::Geometry;
use crate::incremental::{Reread, Step, UpdateStats, classify, install, reread};
use crate::inline::query::{self, Placement, View};
use crate::inline::{Fragment, InlineLayout};
use crate::layout::{Laid, settle};
use crate::measure::TextMeasurer;
use crate::paint::{self, Text};
use crate::place::{self, Placed, Scrollers, padding_box, place};
use crate::props::Position;
use crate::shaping::CachedMeasurer;
use crate::svg::{self, Drawing};
use crate::trace;
use crate::tree::{BoxTree, Builder, build};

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
    measurer: Arc<dyn TextMeasurer>,
    shapes: Arc<CachedMeasurer>,
    fonts: FontRegistry,
    /// The document's selection, as the DOM says its ends.
    selection: Option<Selection>,
    /// The boxes inside the inline SVGs of the last layout, by the text of the drawing.
    svg_cache: svg::Cache,
    state: Option<State>,
    /// What the last update did.
    stats: UpdateStats,
    /// What the last update changed in the tables of geometry, when it says so
    /// ([`UpdateStats::edited`]).
    edits: Edits,
}

/// The two ends of a selection: a node and an offset each.
type Selection = ((NodeId, usize), (NodeId, usize));

struct State {
    /// The snapshot's revision, the viewport and the faces it was laid out for.
    key: (u64, [u32; 2], u64),
    /// The document the boxes were made from, for the text of its nodes.
    snapshot: Snapshot,
    /// Where the boxes are on the screen and what the questions about geometry read: worked out
    /// when first asked, so that a scroll that moves frames only does not place the boxes.
    located: OnceLock<Located>,
    /// The places the painter reads (`paint_rect`, `frame`, `content`) of the last layout. A scroll
    /// that moves frames only changes none of them, so it is kept when `located` is dropped and a
    /// chunk repaint after a scroll places nothing. Its `rect` and `offset` may be stale: only the
    /// painter reads it.
    painted: Arc<Placed>,
    /// How far each box was scrolled (clamped) when the list was made, by box; and which boxes
    /// are frames. A scroll that moves frames only is a new table of offsets over the same items.
    offsets: Vec<[f32; 2]>,
    frames: Vec<bool>,
    /// Whether any box is sticky: where it sticks depends on the offsets, so it is in the items.
    sticky: bool,
    /// The same in layout coordinates (neither scrolled nor moved by a `transform`), worked out
    /// when `offset*` first asks for an inline element or what holds one.
    lines: OnceLock<HashMap<NodeId, Vec<Rect>>>,
    /// The document order of the nodes, for the questions about ranges; worked out at the first.
    ranks: OnceLock<HashMap<NodeId, usize>>,
    /// The scroll offsets the snapshot had when this was last brought up to date.
    snapshot_offsets: HashMap<NodeId, [f32; 2]>,
    tree: BoxTree,
    laid: Laid,
    /// The boxes that scroll, for this tree and layout.
    scrollers: Scrollers,
    /// The offsets scroll containers were asked to be at.
    scroll: HashMap<NodeId, [f32; 2]>,
    /// The inline SVGs, by box.
    drawings: HashMap<usize, Drawing>,
    list: Arc<DisplayList>,
}

/// What an edit in place is made from: the layout before it.
struct Before<'a> {
    was: &'a Laid,
    scrollers: &'a Scrollers,
    painted: &'a Arc<Placed>,
    offsets: &'a [[f32; 2]],
    frames: &'a [bool],
    drawings: &'a HashMap<usize, Drawing>,
    list: &'a Arc<DisplayList>,
    sticky: bool,
    scroll: &'a HashMap<NodeId, [f32; 2]>,
    /// The lines of each box before the blocks were read again, and which blocks were.
    lines: &'a [Option<Arc<InlineLayout>>],
    read: &'a [usize],
}

/// What an edit in place comes to.
struct InPlace {
    list: Arc<DisplayList>,
    painted: Arc<Placed>,
    edits: Edits,
    /// Whether the list is not the one there was.
    changed: bool,
}

/// Lays the tree out, as the span `settle` says.
fn settled(tree: &mut BoxTree) -> Laid {
    let _span = trace::span("layout", "settle");
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::SETTLE);
    settle(tree)
}

/// The boxes of a layout where the offsets put them.
struct Located {
    placed: Arc<Placed>,
    /// The lines of every block of inline content, placed on the screen.
    blocks: Vec<Placement>,
    /// The border box of an inline element on each line it has content on.
    spans: HashMap<NodeId, Vec<Rect>>,
    rects: HashMap<NodeId, Rect>,
}

impl State {
    fn located(&self) -> &Located {
        self.located.get_or_init(|| {
            let placed = Arc::new(place(&self.tree, &self.laid, &self.scrollers, &self.scroll));
            let blocks = placements(&self.tree, &self.laid, |index| placed.rect[index]);
            let spans = query::span_rects(&blocks);
            let rects = rects_of(&self.tree, &self.laid, &placed, &spans, &self.drawings);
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
        let mut span = trace::span("layout", "renderer.update");
        self.shapes.take_counts();
        let changed = self.bring_up_to_date(snapshot, changes);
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

    fn bring_up_to_date(&mut self, snapshot: &Snapshot, changes: &Changes) -> bool {
        self.stats = UpdateStats::default();
        self.edits = Edits::default();
        let key = (
            snapshot.revision,
            [snapshot.viewport.0.to_bits(), snapshot.viewport.1.to_bits()],
            self.fonts.generation(),
        );
        if let Some(state) = &mut self.state
            && state.key == key
            && changes.is_empty()
        {
            if state.snapshot_offsets == snapshot.scroll_offsets {
                return false;
            }
            state.snapshot_offsets = snapshot.scroll_offsets.clone();
            state.scroll = snapshot.scroll_offsets.clone();
            return self.scroll();
        }
        if let Some(state) = &mut self.state
            && (state.key.1, state.key.2) == (key.1, key.2)
        {
            match classify(
                (&state.snapshot, snapshot),
                &state.tree,
                changes,
                &*self.measurer,
            ) {
                Step::Skip => {
                    state.adopt(snapshot, key);
                    return state.moved_by(snapshot) && self.scroll();
                }
                Step::Paint(patches) => {
                    let looks: Vec<usize> = patches.iter().map(|(index, _)| *index).collect();
                    let calm = patches
                        .iter()
                        .all(|(index, props)| calm(&state.tree.boxes[*index].props, props));
                    for (index, props) in patches {
                        state.tree.boxes[index].props = props;
                        state.tree.boxes[index].shed_style();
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
                    return self.repaint(&looks, calm, moved);
                }
                Step::Holders(holders) => {
                    let rereads =
                        reread(snapshot, &state.tree, &self.measurer, &self.fonts, &holders);
                    if let Some(rereads) = rereads {
                        let _layout = trace::span("layout", "layout");
                        let state = self.state.take().expect("the state was just read");
                        return self.reread_blocks(snapshot, key, state, rereads);
                    }
                }
                Step::Full => {}
            }
        }
        let _layout = trace::span("layout", "layout");
        // A whole new tree is made from the snapshot alone: the old state is of use only for the
        // list it drew (chunks that did not change are kept from it). Letting the rest go first
        // keeps the peak at one tree and its tables, not two.
        let before = self.state.take().map(|state| state.list);
        let mut tree = {
            let _tag = verve::alloc_tag::scope(verve::alloc_tag::TREE);
            build(snapshot, &self.measurer, &self.fonts)
        };
        self.stats.relayout_nodes = tree.boxes.len();
        let laid = settled(&mut tree);
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::PLACE_LIST);
        self.lay_out(snapshot, key, (tree, laid), before, None)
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
        state: State,
        rereads: Vec<Reread>,
    ) -> bool {
        let State {
            mut tree,
            laid: was,
            list,
            sticky,
            scrollers,
            painted,
            offsets,
            frames,
            drawings,
            mut snapshot_offsets,
            mut scroll,
            ..
        } = state;
        let lines = tree.inline.clone();
        let read: Vec<usize> = rereads.iter().map(|read| read.index).collect();
        // What the old looks put outside the blocks' chunks (an outline, a group of opacity) is
        // not painted again by them, so the new looks have to keep it: `install` overwrites them.
        // A selection that highlights something is what the painter's tables here do not know.
        let quiet = self.selection.is_none_or(|(from, to)| from == to)
            && (rereads.iter()).all(|read| calm(&tree.boxes[read.index].props, &read.props));
        self.stats.relayout_nodes = install(&mut tree, &self.measurer, rereads);
        let laid = settled(&mut tree);
        // The document's offsets are the ones the boxes were placed with, once clamped: a wheel
        // moves the map but not the boxes of a block that cannot scroll further.
        let steady = quiet
            && (snapshot.scroll_offsets == snapshot_offsets
                || place::scrolling(&tree, &laid, &scrollers, &snapshot.scroll_offsets)
                    .iter()
                    .all(|at| at.offset == offsets[at.index] && at.frame == frames[at.index]));
        if steady {
            snapshot_offsets.clone_from(&snapshot.scroll_offsets);
            scroll.clone_from(&snapshot.scroll_offsets);
        }
        let fast = if steady {
            let before = Before {
                was: &was,
                scrollers: &scrollers,
                painted: &painted,
                offsets: &offsets,
                frames: &frames,
                drawings: &drawings,
                list: &list,
                sticky,
                scroll: &scroll,
                lines: &lines,
                read: &read,
            };
            self.edit_in_place(snapshot, (&tree, &laid), &before)
        } else {
            None
        };
        let Some(InPlace {
            list,
            painted,
            edits,
            changed,
        }) = fast
        else {
            // The styles are the same, so are which boxes scroll and are sticky.
            let same_styles = Some((sticky, scrollers));
            return self.lay_out(snapshot, key, (tree, laid), Some(list), same_styles);
        };
        self.edits = edits;
        self.stats.edited = true;
        self.state = Some(State {
            key,
            snapshot: snapshot.clone(),
            located: OnceLock::new(),
            painted,
            offsets,
            frames,
            sticky,
            lines: OnceLock::new(),
            ranks: OnceLock::new(),
            snapshot_offsets,
            tree,
            laid,
            scrollers,
            scroll,
            drawings,
            list,
        });
        self.measurer.finish_layout();
        changed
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
        if (changed.moved.iter())
            .any(|index| place::scrolls(tree, *index) || before.drawings.contains_key(index))
        {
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
        let dirty: Vec<usize> = (before.read.iter().chain(&relaid))
            .chain(&changed.moved)
            .copied()
            .collect();
        let selection = HashMap::new();
        let text = Text {
            measurer: &*self.measurer,
            snapshot,
            selection: &selection,
        };
        // What the tables are told comes first: a sticky box on the way ends it before any paint.
        let edits = edit::edits_of(
            tree,
            laid,
            before.offsets,
            &changed,
            (&relaid, before.lines),
        )?;
        let parts = (tree, laid, &*placed);
        let chunks =
            paint::repaint_chunks(parts, (&text, before.drawings), (&dirty, true), before.list)?;
        let (items, chunks, rebuilt, reused) = chunks::splice(before.list, chunks);
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        let list = if rebuilt == 0 {
            before.list.clone()
        } else {
            self.adopt(DisplayList {
                revision: 0,
                items: items.into(),
                chunks: chunks.into(),
                ..(**before.list).clone()
            })
        };
        Some(InPlace {
            list,
            painted: placed,
            edits,
            changed: rebuilt > 0,
        })
    }

    /// Lays out `tree`, which stands for `snapshot`, and replaces what the engine keeps with the
    /// result. `before` is the list the engine had, for the chunks that did not change.
    fn lay_out(
        &mut self,
        snapshot: &Snapshot,
        key: (u64, [u32; 2], u64),
        (tree, laid): (BoxTree, Laid),
        before: Option<Arc<DisplayList>>,
        same_styles: Option<(bool, Scrollers)>,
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
        let blocks = placements(&tree, &laid, |index| placed.rect[index]);
        drop(placing);
        let ranks = OnceLock::new();
        let selection = self.selection_boxes(snapshot, &blocks, &ranks);
        let text = Text {
            measurer: &*self.measurer,
            snapshot,
            selection: &selection,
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
        let locating = trace::span("layout", "locate");
        let spans = query::span_rects(&blocks);
        let (offsets, frames) = (placed.offset.clone(), placed.frame.clone());
        let located = OnceLock::from(Located {
            rects: rects_of(&tree, &laid, &placed, &spans, &drawings),
            placed: placed.clone(),
            blocks,
            spans,
        });
        drop(locating);
        self.state = Some(State {
            key,
            snapshot: snapshot.clone(),
            located,
            painted: placed,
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
        let selection = HashMap::new();
        let text = Text {
            measurer: &*self.measurer,
            snapshot: &state.snapshot,
            selection: &selection,
        };
        let parts = (&state.tree, &state.laid, placed);
        let chunks =
            paint::repaint_chunks(parts, (&text, &state.drawings), (looks, false), &state.list)?;
        let (items, chunks, rebuilt, reused) = chunks::splice(&state.list, chunks);
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        if rebuilt == 0 {
            return Some(false);
        }
        let list = DisplayList {
            revision: 0,
            items: items.into(),
            chunks: chunks.into(),
            ..(*state.list).clone()
        };
        let list = self.adopt(list);
        if let Some(state) = &mut self.state {
            state.list = list;
        }
        Some(true)
    }

    /// Places the laid-out boxes again, for new scroll offsets. Answers whether the list changed.
    fn replace(&mut self) -> bool {
        self.stats.moved = true;
        let Some(state) = self.state.take() else {
            return false;
        };
        let placed = Arc::new(place(
            &state.tree,
            &state.laid,
            &state.scrollers,
            &state.scroll,
        ));
        let blocks = placements(&state.tree, &state.laid, |index| placed.rect[index]);
        let selection = self.selection_boxes(&state.snapshot, &blocks, &state.ranks);
        let text = Text {
            measurer: &*self.measurer,
            snapshot: &state.snapshot,
            selection: &selection,
        };
        let (built, rebuilt, reused) = list_for(
            &state.tree,
            &state.laid,
            &state.scrollers,
            &placed,
            &text,
            &state.drawings,
            Some(&state.list),
        );
        self.stats.rebuilt_chunks = rebuilt;
        self.stats.reused_chunks = reused;
        // Chunks are told apart by comparing their items, so the list is the one it was when
        // every chunk is the chunk of that name it was (the same revision) in the same place:
        // comparing the items again is the cost of the list over.
        let old = state.list.chunks();
        let changed = built.chunks.len() != old.len()
            || built.items.len() != state.list.items.len()
            || built.scrolls != state.list.scrolls
            || built
                .chunks
                .iter()
                .zip(old)
                .any(|(now, was)| now.id != was.id || now.revision != was.revision);
        let list = if changed {
            self.adopt(built)
        } else {
            state.list
        };
        let spans = query::span_rects(&blocks);
        let (offsets, frames) = (placed.offset.clone(), placed.frame.clone());
        self.state = Some(State {
            located: OnceLock::from(Located {
                rects: rects_of(&state.tree, &state.laid, &placed, &spans, &state.drawings),
                placed: placed.clone(),
                blocks,
                spans,
            }),
            painted: placed,
            offsets,
            frames,
            list,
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
    fn scroll(&mut self) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        if state.sticky {
            return self.replace();
        }
        // Only the boxes that scroll can differ: the rest are at zero and are no frames.
        let now = place::scrolling(&state.tree, &state.laid, &state.scrollers, &state.scroll);
        let moved = |at: &place::Scrolled| at.offset != state.offsets[at.index];
        if now
            .iter()
            .any(|at| at.frame != state.frames[at.index] || (moved(at) && !at.frame))
        {
            return self.replace();
        }
        if !now.iter().any(moved) {
            return false;
        }
        self.stats.moved = true;
        let scrolls = scroll_table(
            &state.tree,
            now.iter().map(|at| (at.index, at.offset, at.frame)),
        );
        // The list is the old one with another table: its items are shared, not copied.
        let mut list = (*state.list).clone();
        list.scrolls = scrolls;
        let list = self.adopt(list);
        self.stats.rebuilt_chunks = 0;
        self.stats.reused_chunks = list.chunks().len();
        if let Some(state) = &mut self.state {
            state.list = list;
            for at in &now {
                state.offsets[at.index] = at.offset;
            }
            state.located = OnceLock::new();
        }
        true
    }

    /// Sets the document's selection: the display list shows it from now on. Answers whether the
    /// list changed.
    pub fn set_selection(&mut self, selection: Option<Selection>) -> bool {
        if self.selection == selection {
            return false;
        }
        // A caret (or no selection) highlights nothing: moving it changes no item, and typing
        // moves it at every key.
        let nothing = |it: Option<Selection>| it.is_none_or(|(from, to)| from == to);
        let quiet = nothing(self.selection) && nothing(selection);
        self.selection = selection;
        if quiet { false } else { self.replace() }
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

    /// Whether the boxes have been placed since the last update or scroll: what asks where they
    /// are (`rects`, `offset*`, `scrollIntoView`) does that when it is first asked, so a scroll
    /// nobody asks about leaves this false.
    pub fn is_placed(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.located.get().is_some())
    }

    /// The border box of every element that has a box, in viewport coordinates (scrolling and
    /// `transform` applied).
    pub fn rects(&self) -> impl Iterator<Item = (NodeId, Rect)> + '_ {
        self.state.iter().flat_map(|state| {
            state
                .located()
                .rects
                .iter()
                .map(|(node, rect)| (*node, *rect))
        })
    }

    /// The `client*` box of an element: its padding box (the scrollbars overlay, so they take
    /// nothing off) relative to its border box. `None` for one with no box and an inline one.
    pub fn client_box(&self, node: NodeId) -> Option<Rect> {
        self.geometry(|geometry| geometry.client(node))
    }

    /// An element's place for `offset*`: its `offsetParent` and its border box relative to that
    /// parent's padding edge, in layout coordinates (see [`OffsetBox`]). `None` for an element that
    /// is not rendered.
    pub fn offset_box(&self, node: NodeId) -> Option<OffsetBox> {
        self.geometry(|geometry| geometry.offset(node))
    }

    fn geometry<T>(&self, ask: impl FnOnce(&Geometry) -> Option<T>) -> Option<T> {
        let state = self.state.as_ref()?;
        let fill = || layout_lines(&state.tree, &state.laid);
        ask(&Geometry {
            snapshot: &state.snapshot,
            tree: &state.tree,
            laid: &state.laid,
            sticky: &state.located().placed.sticky,
            lines: &state.lines,
            fill: &fill,
        })
    }

    /// One element's border box.
    pub fn rect(&self, node: NodeId) -> Option<Rect> {
        self.state.as_ref()?.located().rects.get(&node).copied()
    }

    /// The boxes of an element that `getClientRects` lists: one for a block-level element, and
    /// for an inline element one on each line it has content on.
    pub fn client_rects(&self, node: NodeId) -> Vec<Rect> {
        match self
            .state
            .as_ref()
            .and_then(|state| state.located().spans.get(&node))
        {
            Some(lines) => lines.clone(),
            None => self.rect(node).into_iter().collect(),
        }
    }

    /// The lines of a block that holds inline content (text, inline elements, atomic inlines),
    /// laid out: `None` for an element that does not.
    pub fn inline_layout(&self, node: NodeId) -> Option<Arc<crate::InlineLayout>> {
        let state = self.state.as_ref()?;
        let index = *state.tree.by_node.get(&node)?;
        state.tree.inline[index].clone()
    }

    /// The boxes inline elements have on each of their lines, by element: what `getClientRects`
    /// of an element split over lines answers.
    pub fn fragments(&self) -> impl Iterator<Item = (NodeId, Vec<Rect>)> + '_ {
        self.state.iter().flat_map(|state| {
            state
                .located()
                .spans
                .iter()
                .map(|(node, rects)| (*node, rects.clone()))
        })
    }

    /// The text position nearest the point `(x, y)` in the window: the text node and the offset
    /// in it, in UTF-16 units. `None` where there is no text to be near.
    pub fn text_position_at(&self, x: f32, y: f32) -> Option<(NodeId, usize)> {
        let state = self.state.as_ref()?;
        query::position_at(&self.view(state), x, y)
    }

    /// The boxes of the text between two positions, one for each piece of text on each line: what
    /// a range's `getClientRects` answers. A position is a node and an offset, a UTF-16 offset in
    /// a text node and a child index in an element.
    pub fn range_rects(&self, start: (NodeId, usize), end: (NodeId, usize)) -> Vec<Rect> {
        let Some(state) = self.state.as_ref() else {
            return Vec::new();
        };
        let snapshot = &state.snapshot;
        let (Some(from), Some(to)) = (
            query::text_position(snapshot, start, true),
            query::text_position(snapshot, end, false),
        ) else {
            return Vec::new();
        };
        // A caret is in one block, and the block is placed from what is laid out and how far the
        // boxes above it are scrolled: an editor's caret, asked for after every scroll, does not
        // place the page.
        if from == to
            && let Some(block) = self.block_of(state, from.0)
        {
            let view = View {
                snapshot,
                measurer: &*self.measurer,
                blocks: std::slice::from_ref(&block),
                ranks: &state.ranks,
            };
            let rects = query::range_rects(&view, from, to);
            if !rects.is_empty() {
                return rects;
            }
        }
        query::range_rects(&self.view(state), from, to)
    }

    /// The lines of the block that holds the text node `text`, placed on the screen as
    /// [`State::located`] would place them but without placing the other boxes. `None` when it
    /// cannot be told so (the text is in no block, a sticky box is on the way); the caller asks
    /// the whole layout.
    fn block_of(&self, state: &State, text: NodeId) -> Option<Placement> {
        let dom = &state.snapshot.dom;
        // The first box above the text in the flat tree (a slot's content is laid out under the
        // slot) is the one that holds it, if it holds any text at all and has a line of it.
        let mut at = dom.flat_parent(text);
        let index = loop {
            let node = at?;
            if let Some(&index) = state.tree.by_node.get(&node) {
                break index;
            }
            at = dom.flat_parent(node);
        };
        let layout = state.tree.inline[index].as_ref()?;
        let holds = layout.lines.iter().any(|line| {
            line.fragments
                .iter()
                .any(|fragment| matches!(fragment, Fragment::Text(piece) if piece.node == text))
        });
        if !holds || state.tree.holders.binary_search(&index).is_err() {
            return None;
        }
        let at = match state.located.get() {
            Some(located) => {
                let rect = located.placed.rect[index];
                [rect.x, rect.y]
            }
            None => place::screen_of(&state.tree, &state.laid, &state.offsets, index)?,
        };
        edit::placement(&state.tree, &state.laid, index, at)
    }

    fn view<'a>(&'a self, state: &'a State) -> View<'a> {
        View {
            snapshot: &state.snapshot,
            measurer: &*self.measurer,
            blocks: &state.located().blocks,
            ranks: &state.ranks,
        }
    }

    /// `[scrollWidth, scrollHeight]` of an element, and `None` for one with no box.
    pub fn scroll_extent(&self, node: NodeId) -> Option<[f32; 2]> {
        let state = self.state.as_ref()?;
        let index = *state.tree.by_node.get(&node)?;
        let located = state.located();
        Some(if place::scrolls(&state.tree, index) {
            located.placed.content[index]
        } else {
            state.laid.scroll_size(index)
        })
    }

    /// How far an element is scrolled; `[0, 0]` for one that does not scroll.
    pub fn scroll_offset(&self, node: NodeId) -> [f32; 2] {
        self.state
            .as_ref()
            .and_then(|state| Some(state.offsets[*state.tree.by_node.get(&node)?]))
            .unwrap_or([0.; 2])
    }

    /// The scroll offsets in effect: every scroll container and the page, by node.
    pub fn scroll_offsets(&self) -> HashMap<NodeId, [f32; 2]> {
        self.state
            .as_ref()
            .map(|state| place::offsets(&state.tree, &state.scrollers, &state.offsets))
            .unwrap_or_default()
    }

    /// Where in the value of the text field `node` the point `(x, y)` of the window falls: the
    /// byte nearest to it, and the byte of the character it is over. `None` for a node that is
    /// not a field with a box.
    pub fn field_offset_at(&self, node: NodeId, x: f32, y: f32) -> Option<(usize, usize)> {
        let state = self.state.as_ref()?;
        let index = *state.tree.by_node.get(&node)?;
        let lines = state.tree.inline[index].as_deref()?;
        let rect = state.located().placed.rect[index];
        let [top, _, _, left] = state.laid.border[index];
        let [pad_top, _, _, pad_left] = state.laid.padding[index];
        let offset = state.offsets[index];
        let at = (
            x - (rect.x + left + pad_left) + offset[0],
            y - (rect.y + top + pad_top) + offset[1],
        );
        crate::controls::field_hit(&state.snapshot, node, lines, at)
    }

    /// Where the rows of the list box `node` are: the top of its first row while it is not
    /// scrolled, the distance between rows, and the height of the room they show in, which is
    /// the content box. `None` for a node that is not a list box with a box.
    pub fn list_rows(&self, node: NodeId) -> Option<(f32, f32, f32)> {
        let state = self.state.as_ref()?;
        let index = *state.tree.by_node.get(&node)?;
        let pitch = crate::controls::list_pitch(&state.snapshot, node)?;
        let rect = state.located().placed.rect[index];
        let [border_top, _, border_bottom, _] = state.laid.border[index];
        let [pad_top, _, pad_bottom, _] = state.laid.padding[index];
        let height = rect.height - border_top - border_bottom - pad_top - pad_bottom;
        Some((rect.y + border_top + pad_top, pitch, height))
    }

    /// Scrolls the focused text field `node` just far enough that its caret shows, as typing
    /// does. A single line follows the caret sideways (the caret at the right edge once it is
    /// past it, with the paddings after it), a `<textarea>` follows it down the lines (the line
    /// at the bottom edge, from the padding box's top); both as Electron 39.8.10 left
    /// `scrollLeft` and `scrollTop` (`p32c/click`). Answers the boxes that moved, as
    /// [`LayoutEngine::apply_scroll`] does.
    pub fn reveal_caret(&mut self, node: NodeId) -> Vec<(NodeId, [f32; 2])> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let Some(&index) = state.tree.by_node.get(&node) else {
            return Vec::new();
        };
        let lines = state.tree.inline[index].as_deref();
        let Some(caret) = crate::controls::caret_spot(&state.snapshot, node, lines) else {
            return Vec::new();
        };
        let [pad_top, pad_right, _, pad_left] = state.laid.padding[index];
        let client = state.laid.client(index);
        let current = state.offsets[index];
        let multiline = state.snapshot.dom.get(node).and_then(|n| n.tag()) == Some("textarea");
        let mut wanted = current;
        if multiline {
            let top = pad_top + caret.y;
            wanted[1] = nearest_scroll(current[1], top, top + caret.height - client[1]);
        }
        // A field that does not wrap (an input, or a textarea with `wrap=off`) follows the caret
        // along its line as well.
        let wraps = state
            .snapshot
            .style(node, "white-space")
            .is_none_or(|mode| {
                matches!(
                    mode.trim(),
                    "normal" | "pre-wrap" | "pre-line" | "break-spaces"
                )
            });
        if !multiline || !wraps {
            let right = caret.x + pad_left + pad_right - client[0];
            wanted[0] = nearest_scroll(current[0], caret.x, right);
        }
        if wanted == current {
            return Vec::new();
        }
        let request = ScrollRequest::To {
            node,
            left: Some(wanted[0]),
            top: Some(wanted[1]),
        };
        self.apply_scroll(&request)
    }

    /// Does a scroll a script asked for: the offset clamped to what the box can scroll to.
    /// Answers the boxes that moved, with their new offsets. The caller reports them to the
    /// document ([`verve_dom::Document::set_scroll_offsets`]).
    pub fn apply_scroll(&mut self, request: &ScrollRequest) -> Vec<(NodeId, [f32; 2])> {
        let Some(before) = self
            .state
            .as_ref()
            .map(|state| place::offsets(&state.tree, &state.scrollers, &state.offsets))
        else {
            return Vec::new();
        };
        match request {
            ScrollRequest::To { node, left, top } => {
                let current = self.scroll_offset(*node);
                self.set_scroll(
                    *node,
                    [left.unwrap_or(current[0]), top.unwrap_or(current[1])],
                );
            }
            ScrollRequest::By { node, left, top } => {
                let current = self.scroll_offset(*node);
                self.set_scroll(*node, [current[0] + left, current[1] + top]);
            }
            ScrollRequest::Reveal {
                node,
                block,
                inline,
                ..
            } => self.reveal(*node, *block, *inline),
        }
        let after = self.scroll_offsets();
        let mut moved: Vec<(NodeId, [f32; 2])> = after
            .into_iter()
            .filter(|(node, offset)| before.get(node) != Some(offset))
            .collect();
        moved.sort_by_key(|(node, _)| *node);
        moved
    }

    fn set_scroll(&mut self, node: NodeId, offset: [f32; 2]) {
        let Some(state) = &mut self.state else { return };
        let Some(&index) = state.tree.by_node.get(&node) else {
            return;
        };
        if !place::scrolls(&state.tree, index) {
            return;
        }
        state.scroll.insert(node, offset);
        self.scroll();
        // What is kept is where the box came to rest, not where it was asked to go.
        if let Some(state) = &mut self.state {
            state.scroll.insert(node, state.offsets[index]);
        }
    }

    /// `scrollIntoView`: scrolls the containers above `node`, innermost first, until it shows.
    fn reveal(&mut self, node: NodeId, block: Align, inline: Align) {
        let Some(state) = &self.state else { return };
        let Some(&target) = state.tree.by_node.get(&node) else {
            return;
        };
        let tree = &state.tree;
        let mut chain = Vec::new();
        let mut at = tree.boxes[target].parent;
        while let Some(index) = at {
            if tree.boxes[index].props.clips() && Some(index) != tree.html {
                chain.push(tree.boxes[index].node);
            }
            at = tree.boxes[index].parent;
        }
        chain.extend(tree.html.map(|html| tree.boxes[html].node));
        for container in chain {
            let Some(state) = &self.state else { return };
            let Some(&index) = state.tree.by_node.get(&container) else {
                continue;
            };
            let port = if Some(index) == state.tree.html {
                Rect::new(0., 0., state.tree.viewport.0, state.tree.viewport.1)
            } else {
                padding_box(
                    &state.tree,
                    &state.laid,
                    state.located().placed.rect[index],
                    index,
                )
                .0
            };
            let shown = state.located().placed.rect[target];
            let current = state.offsets[index];
            let wanted = [
                aligned(
                    inline,
                    shown.x - port.x,
                    shown.width,
                    port.width,
                    current[0],
                ),
                aligned(
                    block,
                    shown.y - port.y,
                    shown.height,
                    port.height,
                    current[1],
                ),
            ];
            self.set_scroll(container, wanted);
        }
    }

    /// The element painted topmost at `(x, y)`, in viewport coordinates; the root element for a
    /// point inside the window that nothing else covers.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        let state = self.state.as_ref()?;
        state.list.hit_test(x, y, &|_| None).or_else(|| {
            let (width, height) = state.tree.viewport;
            let inside = x >= 0. && y >= 0. && x < width && y < height;
            let html = state.tree.html?;
            inside.then_some(state.tree.boxes[html].node)
        })
    }

    /// The box of each element inside an inline SVG in the drawing's own pixels: what `getBBox`
    /// answers.
    pub fn svg_boxes(&self) -> impl Iterator<Item = (NodeId, Rect)> + '_ {
        self.state
            .iter()
            .flat_map(|state| state.drawings.values())
            .flat_map(|drawing| drawing.bboxes.iter().copied())
    }

    /// The display list to paint.
    pub fn display_list(&self) -> Arc<DisplayList> {
        self.state
            .as_ref()
            .map_or_else(Arc::default, |state| state.list.clone())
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
        let list = &state.list;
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
            ("items", list.items.len() as u64),
            (
                "item_bytes",
                (list.items.len() * std::mem::size_of::<PaintItem>()) as u64,
            ),
            ("chunks", list.chunks.len() as u64),
            ("rasters", list.rasters.len() as u64),
            ("vectors", list.vectors.len() as u64),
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

/// Whether a box's looks are all that change between two props, and in a way the painter's chunks
/// do not depend on: not whether the box is a group of its own (opacity) and not an outline,
/// which is painted at the end of the stacking context it is in.
fn calm(old: &crate::props::BoxProps, new: &crate::props::BoxProps) -> bool {
    // A box that clips cuts its descendants by its rounded corners, which are in their chunks.
    let clip_kept = !old.clips() || old.paint.same_corners(&new.paint);
    clip_kept
        && old.opacity == new.opacity
        && old.paint.mask.is_none()
        && new.paint.mask.is_none()
        && old.input.visible == new.input.visible
        && old.paint.outline.is_none()
        && new.paint.outline.is_none()
}

fn list_for(
    tree: &BoxTree,
    laid: &Laid,
    scrollers: &Scrollers,
    placed: &Placed,
    text: &Text,
    drawings: &HashMap<usize, Drawing>,
    before: Option<&DisplayList>,
) -> (DisplayList, usize, usize) {
    let _span = trace::span("layout", "display_list");
    let paint::Painted {
        items,
        rasters,
        vectors,
        marks,
    } = paint::build(tree, laid, placed, text, drawings);
    let root = tree
        .html
        .filter(|html| placed.frame[*html])
        .map(|html| tree.boxes[html].node);
    let first = tree.html.map_or(0, |html| tree.boxes[html].node);
    let (chunks, rebuilt, reused) = chunks::assemble(&items, &marks, first, before);
    let scrolls = scroll_table(
        tree,
        scrollers
            .boxes
            .iter()
            .map(|&index| (index, placed.offset[index], placed.frame[index])),
    );
    let list = DisplayList {
        revision: 0,
        items: items.into(),
        rasters: rasters.into(),
        vectors: vectors.into(),
        root,
        chunks: chunks.into(),
        scrolls,
    };
    (list, rebuilt, reused)
}

/// How far each frame is scrolled, by node, from each scroll container's box, offset and whether
/// it is a frame.
fn scroll_table(
    tree: &BoxTree,
    containers: impl Iterator<Item = (usize, [f32; 2], bool)>,
) -> HashMap<NodeId, [f32; 2]> {
    containers
        .filter(|(_, _, frame)| *frame)
        .map(|(index, offset, _)| (tree.boxes[index].node, offset))
        .collect()
}

fn rects_of(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    spans: &HashMap<NodeId, Vec<Rect>>,
    drawings: &HashMap<usize, Drawing>,
) -> HashMap<NodeId, Rect> {
    let mut rects: HashMap<NodeId, Rect> = spans
        .iter()
        .filter_map(|(node, lines)| {
            let first = *lines.first()?;
            Some((*node, lines.iter().fold(first, |all, line| all.union(line))))
        })
        .collect();
    rects.extend(
        tree.boxes
            .iter()
            .zip(&placed.rect)
            .filter(|(node, _)| !node.anonymous)
            .map(|(node, rect)| (node.node, *rect)),
    );
    rects.extend(svg::client_rects(laid, placed, drawings));
    rects
}

/// The lines of every block of inline content, in the places `rect_of` says its box is.
fn placements(tree: &BoxTree, laid: &Laid, rect_of: impl Fn(usize) -> Rect) -> Vec<Placement> {
    tree.holders
        .iter()
        .filter_map(|&index| {
            let layout = tree.inline[index].clone()?;
            let rect = rect_of(index);
            let [top, _, _, left] = laid.border[index];
            let [pad_top, _, _, pad_left] = laid.padding[index];
            Some(Placement {
                holder: index,
                origin: [rect.x + left + pad_left, rect.y + top + pad_top],
                layout,
                bounds: rect,
            })
        })
        .collect()
}

/// The border box of an inline element on each of its lines in layout coordinates.
fn layout_lines(tree: &BoxTree, laid: &Laid) -> HashMap<NodeId, Vec<Rect>> {
    let blocks = placements(tree, laid, |index| {
        let [x, y] = laid.origin[index];
        Rect::new(x, y, laid.size[index][0], laid.size[index][1])
    });
    query::span_rects(&blocks)
}

/// The scroll offset that lines a box of `length` at `start` (from the start of the scrollport,
/// which is `port` long) up as `align` asks, given the offset `current`.
fn aligned(align: Align, start: f32, length: f32, port: f32, current: f32) -> f32 {
    match align {
        Align::Start => current + start,
        Align::Center => current + start + (length - port) / 2.,
        Align::End => current + start + length - port,
        Align::Nearest if start < 0. => current + start,
        Align::Nearest if start + length > port && length <= port => {
            current + start + length - port
        }
        Align::Nearest if start + length > port && start > 0. => current + start,
        Align::Nearest => current,
    }
}

/// The offset closest to `current` that is at most `most` and at least `least`: a caret already
/// in sight moves nothing.
fn nearest_scroll(current: f32, most: f32, least: f32) -> f32 {
    if current > most {
        most
    } else if current < least {
        least
    } else {
        current
    }
}

/// Reads the outside markers of the items `looks` again: a repaint of an item may change the
/// colour of its marker.
fn reread_markers(
    tree: &mut BoxTree,
    snapshot: &Snapshot,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    looks: &[usize],
) {
    if tree.markers.is_empty() {
        return;
    }
    let builder = Builder::scratch(snapshot, measurer, fonts);
    for &index in looks {
        if tree.markers.contains_key(&index) {
            match builder.outside_marker(tree.boxes[index].node) {
                Some(marker) => {
                    tree.markers.insert(index, marker);
                }
                None => {
                    tree.markers.remove(&index);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_scrolls_the_least_that_shows_the_box() {
        // A 20 long box at 150 in a port of 100, scrolled to 0: nearest brings its end in.
        assert_eq!(aligned(Align::Nearest, 150., 20., 100., 0.), 70.);
        // Already in sight: nothing.
        assert_eq!(aligned(Align::Nearest, 10., 20., 100., 30.), 30.);
        // Above the port: its start comes down to the edge.
        assert_eq!(aligned(Align::Nearest, -15., 20., 100., 30.), 15.);
        assert_eq!(aligned(Align::Start, 150., 20., 100., 0.), 150.);
        assert_eq!(aligned(Align::Center, 150., 20., 100., 0.), 110.);
        assert_eq!(aligned(Align::End, 150., 20., 100., 0.), 70.);
    }
}
