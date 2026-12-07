//! What a laid-out page is drawn from: the items in paint order.
//!
//! The list is flat, and a replay keeps a stack of clips, opacity groups and scroll frames. A
//! scroll container a person can scroll is a *frame*: [`PaintItem::PushScroll`] opens it, and the
//! items until [`PaintItem::PopScroll`] are placed as if that container, and every frame outside
//! it, were not scrolled. The replay moves them by minus the container's offset — the shell's own
//! when it has scrolled since the list was made, otherwise the one in [`DisplayList::scrolls`] —
//! so a scroll changes that table and nothing else in the list: the engine makes the new list
//! from the old one's items. Sticky
//! boxes and `transform` translations, and the scrolling of containers that cannot be scrolled by
//! hand, are already in the positions. Colours are straight (not premultiplied) sRGB
//! `[r, g, b, a]` in `0..=1`.

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::{NodeId, Rect};

use crate::controls::{ControlKind, ControlLook};
use crate::effects::{BlendMode, BorderImageRepeat, FilterOp};
use crate::gradient::Gradient;
use crate::inline::DecorationStyle;
use crate::mask::MaskItem;
use crate::measure::{FontKey, Glyphs};
pub use crate::paint_items::PaintItems;
use crate::paint_items::{reframe, segment_needs_reframe};
use crate::transform::Affine2D;

/// A colour as red, green, blue and alpha, each in `0..=1`.
pub type Rgba = [f32; 4];

/// The items to draw, back to front.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayList {
    /// Different for every list a process makes, so two lists with one number are one list.
    pub revision: u64,
    /// Shared: the list a scroll or chunk repaint makes shares unchanged chunk segments.
    pub items: PaintItems,
    /// The gradients that [`Fill::Raster`] refers to, for the renderer to rasterise.
    pub rasters: Arc<Vec<RasterSpec>>,
    /// The page's own scroll container, where a wheel ends when nothing under the pointer takes
    /// it. `None` when the page does not scroll.
    pub root: Option<NodeId>,
    /// The SVG text that the pictures of vector images ([`PaintItem::Image`], [`Fill::Picture`])
    /// are drawn from, for the shell to rasterise at its scale (P35, appended).
    pub vectors: Arc<Vec<VectorSpec>>,
    /// A partition of `items` into the pieces that change one at a time (P33): empty for a list
    /// that was not made by the engine, or whose items were changed since. Use
    /// [`DisplayList::chunks`] to read it.
    pub chunks: Arc<Vec<Chunk>>,
    /// How far each scroll container that is a frame ([`PaintItem::PushScroll`]) is scrolled, by
    /// node; one that is not in it is at `[0, 0]`. This is where the offsets are: the items hold
    /// none, so scrolling a frame makes no item different.
    pub scrolls: HashMap<NodeId, [f32; 2]>,
    /// Scroll-frame nodes that enclose at least one `position: sticky` box. Their sticky items
    /// have their offset compensation baked into `items` at `scrolls`, so the shell must not
    /// speculatively shift these frames ahead of the renderer.
    pub sticky_scrolls: Arc<Vec<NodeId>>,
}

/// Names a chunk across the lists one engine makes, so that a chunk is known again when the list
/// is made again: the box whose content starts it, which part of the paint that is, and which of
/// that kind the list has (a box can start more than one).
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub struct ChunkId {
    pub node: NodeId,
    pub phase: u8,
    pub ordinal: u32,
}

/// A run of the items of a list that is made, and kept, as one: the backgrounds of one block
/// under a scroll container or the body, the text of one block of them, or what is left between.
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub id: ChunkId,
    /// Different for every state of the chunk's items a process has seen: a chunk made again
    /// from the same items keeps the number it had.
    pub revision: u64,
    /// The items of the chunk, by index in [`DisplayList::items`].
    pub range: std::ops::Range<usize>,
    /// Where the chunk draws, in the space of the frame it is in; `None` when none of its items
    /// has a known extent.
    pub bounds: Option<Rect>,
    /// Whether the chunk can be skipped whole: its pushes and pops pair off inside it and none of
    /// them is a scroll frame, so what it draws all lies in the space it starts in.
    pub cullable: bool,
    /// The clips and scroll frames that are open where the chunk begins, which a painter needs to
    /// make the chunk alone.
    pub(crate) entry: Arc<Vec<crate::paint::Effect>>,
}

impl DisplayList {
    /// The chunks of the list, or none when they do not cover its items.
    pub fn chunks(&self) -> &[Chunk] {
        let covers = self
            .chunks
            .first()
            .is_some_and(|first| first.range.start == 0)
            && self
                .chunks
                .last()
                .is_some_and(|last| last.range.end == self.items.len());
        if covers { &self.chunks } else { &[] }
    }

    /// Items belonging to chunk `at`, zero-copy when chunk-segmented.
    pub(crate) fn chunk_items(&self, at: usize) -> Option<&[PaintItem]> {
        let chunks = self.chunks();
        let segs = self.items.segments();
        if chunks.len() == segs.len() {
            return segs.get(at).map(Arc::as_ref);
        }
        let chunk = chunks.get(at)?;
        if segs.len() == 1 {
            return segs[0].get(chunk.range.clone());
        }
        None
    }

    /// The list with the pictures in `frames` showing the frame they are given, under a revision
    /// of its own: what the renderer makes of a list when an animation moves on.
    pub fn with_frames(&self, frames: &std::collections::HashMap<ImageKey, u32>) -> DisplayList {
        let mut list = self.clone();
        list.revision = crate::engine::next_revision();
        let segs = self.items.segments();
        let aligned = self.chunks().len() == segs.len() && !segs.is_empty();
        let mut next_segs = Vec::with_capacity(segs.len());
        let mut touched_segs = Vec::new();
        for (idx, seg) in segs.iter().enumerate() {
            if segment_needs_reframe(seg, frames) {
                let mut owned = seg.to_vec();
                for item in &mut owned {
                    reframe(item, &|key| frames.get(&key).copied());
                }
                next_segs.push(Arc::from(owned));
                touched_segs.push(idx);
            } else {
                next_segs.push(Arc::clone(seg));
            }
        }
        if !touched_segs.is_empty() {
            list.items = PaintItems::from_segments(next_segs);
        }
        let chunks = Arc::make_mut(&mut list.chunks);
        if aligned {
            for idx in touched_segs {
                chunks[idx].revision = crate::engine::next_revision();
            }
        } else {
            for chunk in chunks {
                chunk.revision = crate::engine::next_revision();
            }
        }
        list
    }

    /// Whether `other` is this list but for the frames of animated pictures: what a screenshot
    /// waits for to stop changing, a page with an animation that never ends never being still
    /// otherwise.
    pub fn same_but_frames(&self, other: &DisplayList) -> bool {
        let still = |item: &PaintItem| {
            let mut item = item.clone();
            reframe(&mut item, &|_| Some(0));
            item
        };
        self.items.len() == other.items.len()
            && self.rasters == other.rasters
            && self.vectors == other.vectors
            && self.root == other.root
            && self.scrolls == other.scrolls
            && self
                .items
                .iter()
                .zip(other.items.iter())
                .all(|(a, b)| a == b || still(a) == still(b))
    }

    /// The node whose [`PaintItem::Hitbox`] is topmost at `(x, y)` in the window. `offset_of`
    /// answers the offset the shell has scrolled a container to, if it is not the list's.
    pub fn hit_test(
        &self,
        x: f32,
        y: f32,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> Option<NodeId> {
        crate::hit_test::hit_test(self, x, y, offset_of)
    }

    /// Every hitbox in paint order (later covers earlier), in window coordinates: moved by the
    /// scroll of the frames it is in and cut to the clips it is under. This is what the cursor, the
    /// drag regions and hit testing read, so none of them follows the stack of frames itself.
    pub fn resolved_hitboxes(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> Vec<ResolvedHitbox> {
        self.placed(offset_of)
            .iter()
            .filter_map(Placed::hitbox)
            .collect()
    }

    /// The items that draw or hit (everything but the pushes and pops), each with the scroll, the
    /// clip and the opacity it is under, in paint order. This is the one place the stack of frames,
    /// clips and opacity groups is followed: the replay, the hitboxes and the wheel read it.
    /// `offset_of` answers the offset the shell has scrolled a container to, if it is not the one
    /// in the list.
    pub fn placed(&self, offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>) -> Vec<Placed<'_>> {
        self.walk(offset_of, None, &|_| true).placed
    }

    /// [`DisplayList::placed`] or [`DisplayList::placed_within`] (with a `window`), and the masks
    /// the items are in: [`Placed::mask`] is an index into them.
    pub fn placed_masked(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Option<Rect>,
    ) -> (Vec<Placed<'_>>, Vec<PlacedMask<'_>>) {
        let walk = self.walk(offset_of, window, &|_| true);
        (walk.placed, walk.masks)
    }

    /// [`DisplayList::placed`] without the chunks that lie wholly outside `window` (in window
    /// coordinates), or outside the clip they are under: what is left is all that can be seen,
    /// at a cost of the chunks and the items that are seen.
    pub fn placed_within(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Rect,
    ) -> Vec<Placed<'_>> {
        self.walk(offset_of, Some(window), &|_| true).placed
    }

    /// The caret of the text field `node` in the window, as wide as the caret is: where the
    /// shell puts a candidate window. `None` when the field has none (it has no focus).
    pub fn caret_of(&self, node: NodeId) -> Option<Rect> {
        let is_it = |item: &PaintItem| {
            matches!(
                item,
                PaintItem::Control(ctrl)
                    if ctrl.node == node
                        && matches!(ctrl.kind, ControlKind::TextField { caret: Some(_), .. })
            )
        };
        if !self.items.iter().any(is_it) {
            return None;
        }
        self.walk(&|_| None, None, &is_it)
            .placed
            .into_iter()
            .find_map(|placed| match placed.item {
                PaintItem::Control(ctrl) if is_it(placed.item) => match ctrl.kind {
                    ControlKind::TextField {
                        caret: Some(caret), ..
                    } => Some(placed.in_window(caret)),
                    _ => None,
                },
                _ => None,
            })
    }

    /// [`DisplayList::placed`], and the table of the frames the items are in; only the items
    /// `keep` says yes to are placed (the walk still follows all of them: what is not kept costs
    /// no room).
    fn walk(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Option<Rect>,
        keep: &dyn Fn(&PaintItem) -> bool,
    ) -> Walk<'_> {
        let mut walk = Walk {
            placed: Vec::new(),
            frames: Vec::new(),
            masks: Vec::new(),
        };
        // What each open effect had before it.
        let mut open: Vec<Under> = Vec::new();
        let mut now = Under::OUTSIDE;
        let chunks = self.chunks();
        let segs = self.items.segments();
        if !chunks.is_empty() && chunks.len() == segs.len() {
            for (seg_idx, (chunk, seg)) in chunks.iter().zip(segs.iter()).enumerate() {
                if let Some(window) = window
                    && chunk.cullable
                    && !chunk.is_seen(&now, &window)
                {
                    continue;
                }
                let base = chunk.range.start;
                for (local_idx, item) in seg.iter().enumerate() {
                    self.walk_step(
                        item,
                        base + local_idx,
                        (seg_idx, local_idx),
                        (&mut open, &mut now, &mut walk),
                        offset_of,
                        keep,
                    );
                }
            }
            return walk;
        }
        let mut chunks_iter = chunks.iter().peekable();
        let mut global = 0usize;
        for (seg_idx, seg) in segs.iter().enumerate() {
            let mut local = 0usize;
            while local < seg.len() {
                if let Some(window) = window {
                    while chunks_iter.next_if(|c| c.range.start < global).is_some() {}
                    if let Some(chunk) = chunks_iter.next_if(|c| c.range.start == global)
                        && chunk.cullable
                        && !chunk.is_seen(&now, &window)
                    {
                        let skip = chunk.range.end - global;
                        global = chunk.range.end;
                        local = local.saturating_add(skip);
                        continue;
                    }
                }
                let item = &seg[local];
                self.walk_step(
                    item,
                    global,
                    (seg_idx, local),
                    (&mut open, &mut now, &mut walk),
                    offset_of,
                    keep,
                );
                local += 1;
                global += 1;
            }
        }
        walk
    }

    fn walk_step<'a>(
        &'a self,
        item: &'a PaintItem,
        global_index: usize,
        item_loc: (usize, usize),
        state: (&mut Vec<Under>, &mut Under, &mut Walk<'a>),
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        keep: &dyn Fn(&PaintItem) -> bool,
    ) {
        let (open, now, walk) = state;
        match item {
            PaintItem::PushClip { .. }
            | PaintItem::PushScroll { .. }
            | PaintItem::PushOpacity(_)
            | PaintItem::PushMask(_)
            | PaintItem::PushTransform(_)
            | PaintItem::PushFilter(_)
            | PaintItem::PushBlendMode(_)
            | PaintItem::PushTextClip { .. } => {
                open.push(*now);
                self.push_effect(item, global_index, item_loc, now, walk, offset_of);
            }
            PaintItem::PopClip
            | PaintItem::PopScroll
            | PaintItem::PopOpacity
            | PaintItem::PopMask
            | PaintItem::PopTransform
            | PaintItem::PopFilter
            | PaintItem::PopBlendMode
            | PaintItem::PopTextClip => {
                *now = open.pop().unwrap_or(Under::OUTSIDE);
            }
            item if !keep(item) => {}
            item => walk.placed.push(self.place_item(item, now)),
        }
    }

    fn push_effect<'a>(
        &'a self,
        item: &'a PaintItem,
        item_index: usize,
        item_loc: (usize, usize),
        now: &mut Under,
        walk: &mut Walk<'a>,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) {
        match item {
            PaintItem::PushClip { bounds, radii } => {
                let seen = Rect::new(
                    bounds.x - now.shift[0],
                    bounds.y - now.shift[1],
                    bounds.width,
                    bounds.height,
                );
                now.clip = Some(now.clip.map_or(seen, |outer| meet(outer, seen)));
                if radii.iter().any(|&r| r > 0.01) {
                    now.rounded_clip = Some((seen, *radii));
                }
            }
            PaintItem::PushScroll { node } => {
                let offset = offset_of(*node)
                    .or_else(|| self.scrolls.get(node).copied())
                    .unwrap_or([0.; 2]);
                now.shift = [now.shift[0] + offset[0], now.shift[1] + offset[1]];
                walk.frames.push(Frame {
                    node: *node,
                    parent: now.frame,
                });
                now.frame = Some(walk.frames.len() - 1);
            }
            PaintItem::PushOpacity(alpha) => {
                if now.opacity_group.is_none() && *alpha > 0.001 && *alpha < 0.999 {
                    now.opacity_group = Some((item_index, *alpha));
                }
                now.opacity *= alpha;
            }
            PaintItem::PushMask(mask) => self.open_mask(mask, now, walk, offset_of),
            PaintItem::PushTransform(tf) => {
                // `PushTransform` opens in stacking-context order (before inner `PushScroll`
                // frames), so it derives its scroll shift from its own enclosing scroll chain —
                // matching `open_mask` — rather than `now.shift` (which is still `[0, 0]`).
                let tshift = self.scroll_shift(&tf.scrolls, offset_of);
                let in_window = Affine2D { m: tf.matrix }.around(-tshift[0], -tshift[1]);
                now.transform = Some(match now.transform {
                    Some(prev) => (Affine2D { m: prev } * in_window).m,
                    None => in_window.m,
                });
            }
            PaintItem::PushFilter(filter) => {
                let fshift = self.scroll_shift(&filter.scrolls, offset_of);
                now.filter = Some((item_loc, fshift));
            }
            PaintItem::PushBlendMode(mode) => now.blend_mode = *mode,
            PaintItem::PushTextClip { .. } => now.text_clip = Some((item_loc, now.shift)),
            _ => {}
        }
    }

    fn place_item<'a>(&'a self, item: &'a PaintItem, now: &Under) -> Placed<'a> {
        let segs = self.items.segments();
        let filter = now
            .filter
            .and_then(|((si, li), fshift)| match &segs[si][li] {
                PaintItem::PushFilter(filter) => Some((
                    Rect::new(
                        filter.bounds.x - fshift[0],
                        filter.bounds.y - fshift[1],
                        filter.bounds.width,
                        filter.bounds.height,
                    ),
                    filter.filters.as_slice(),
                )),
                _ => None,
            });
        let text_clip = now
            .text_clip
            .and_then(|((si, li), tshift)| match &segs[si][li] {
                PaintItem::PushTextClip { bounds, fills } => Some((
                    Rect::new(
                        bounds.x - tshift[0],
                        bounds.y - tshift[1],
                        bounds.width,
                        bounds.height,
                    ),
                    fills.as_slice(),
                )),
                _ => None,
            });
        let listed = match item {
            PaintItem::Scroller { node, .. } => self.scrolls.get(node).copied().unwrap_or([0.; 2]),
            _ => [0.; 2],
        };
        Placed {
            item,
            shift: now.shift,
            clip: now.clip,
            rounded_clip: now.rounded_clip,
            opacity: now.opacity,
            opacity_group: now.opacity_group,
            frame: now.frame,
            mask: now.mask,
            transform: now.transform,
            blend_mode: now.blend_mode,
            filter,
            text_clip,
            listed,
        }
    }

    /// Combined scroll shift for a list of enclosing scroll-frame nodes.
    pub(crate) fn scroll_shift(
        &self,
        scrolls: &[NodeId],
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> [f32; 2] {
        scrolls.iter().fold([0.; 2], |shift, node| {
            let offset = offset_of(*node)
                .or_else(|| self.scrolls.get(node).copied())
                .unwrap_or([0.; 2]);
            [shift[0] + offset[0], shift[1] + offset[1]]
        })
    }

    /// Opens `mask` in the walk: its box is moved by how far the scroll containers it is in have
    /// scrolled, together.
    fn open_mask<'a>(
        &self,
        mask: &'a MaskItem,
        now: &mut Under,
        walk: &mut Walk<'a>,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) {
        let shift = self.scroll_shift(&mask.scrolls, offset_of);
        walk.masks.push(PlacedMask {
            item: mask,
            shift,
            parent: now.mask,
        });
        now.mask = Some(walk.masks.len() - 1);
    }

    /// Every scroll container with its viewport in window coordinates, in paint order.
    pub fn resolved_scrollers(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> Vec<ResolvedScroller> {
        scrollers_of(&self.placed(offset_of), offset_of)
    }

    /// What the wheel does at `(x, y)` turned by `delta` (the amount the content moves up and to
    /// the left: positive scrolls down and right): the container to scroll and where it comes to.
    /// The wheel goes to the element on top at the point and up its scroll chain: the element
    /// itself if it scrolls, then the frames it is in from the innermost out, and last the page.
    /// The first of them that can move that way takes it. `None` when none can.
    pub fn wheel(
        &self,
        x: f32,
        y: f32,
        delta: [f32; 2],
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> Option<(NodeId, [f32; 2])> {
        // Only what is at the point can be hit, so the chunks that are not are left out of the
        // walk: a page of thousands of rows costs the rows near the pointer. What that finds is
        // taken only when every frame it is in showed its scroller; anything else, and a wheel
        // that moves nothing, is asked of the whole list.
        if !self.chunks().is_empty()
            && let Some(Some(found)) =
                self.wheel_walk(x, y, delta, offset_of, Some(Rect::new(x, y, 1., 1.)))
        {
            return Some(found);
        }
        self.wheel_walk(x, y, delta, offset_of, None).flatten()
    }

    /// [`DisplayList::wheel`] over the items in `window`; the outer `None` when `window` left out
    /// a scroller the answer needed.
    fn wheel_walk(
        &self,
        x: f32,
        y: f32,
        delta: [f32; 2],
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Option<Rect>,
    ) -> Option<Option<(NodeId, [f32; 2])>> {
        let walk = self.walk(offset_of, window, &|item| {
            matches!(item, PaintItem::Hitbox { .. } | PaintItem::Scroller { .. })
        });
        let scrollers = scrollers_of(&walk.placed, offset_of);
        let top = walk.placed.iter().rev().find_map(|placed| {
            let hitbox = placed.hitbox()?;
            hitbox
                .bounds
                .contains(x, y)
                .then_some((hitbox.node, placed.frame))
        });
        let mut chain = Vec::new();
        if let Some((node, mut frame)) = top {
            chain.push(node);
            while let Some(index) = frame {
                chain.push(walk.frames[index].node);
                frame = walk.frames[index].parent;
            }
        }
        // The frames the item is in, the item itself when it is a frame (its hitbox is the border
        // box and its scroller the padding box: they can be in different chunks), and the page are
        // scrollers, and a walk that left one out is not whole.
        let needed: Vec<NodeId> = chain
            .iter()
            .enumerate()
            .filter(|(at, node)| *at > 0 || self.scrolls.contains_key(node))
            .map(|(_, node)| *node)
            .chain(self.root)
            .collect();
        chain.extend(self.root);
        if window.is_some()
            && needed
                .iter()
                .any(|node| !scrollers.iter().any(|scroller| scroller.node == *node))
        {
            return None;
        }
        Some(chain.into_iter().find_map(|node| {
            let scroller = scrollers.iter().find(|scroller| scroller.node == node)?;
            let to = [
                (scroller.offset[0] + delta[0]).clamp(0., scroller.most[0]),
                (scroller.offset[1] + delta[1]).clamp(0., scroller.most[1]),
            ];
            (to != scroller.offset).then_some((node, to))
        }))
    }
}

impl Chunk {
    /// Whether any of what the chunk draws can be on show in `window` while the items are
    /// under `now`: false only when it is known to be out of the window or out of the clip.
    fn is_seen(&self, now: &Under, window: &Rect) -> bool {
        let Some(bounds) = self.bounds else {
            return true;
        };
        let mut shown = Rect::new(
            bounds.x - now.shift[0],
            bounds.y - now.shift[1],
            bounds.width,
            bounds.height,
        );
        if let Some(m) = now.transform {
            shown = Affine2D { m }.map_rect(shown);
        }
        shown.intersection(window).is_some()
            && now
                .clip
                .is_none_or(|clip| shown.intersection(&clip).is_some())
    }
}

impl PaintItem {
    /// Where the item can draw or take the pointer, in the space of the frame it is in, with room
    /// for what a box shadow, a blur or a wavy line adds; `None` for an item that does neither
    /// (the pushes and pops). A hitbox counts: a box with nothing to paint still takes the
    /// pointer where it is, and a chunk left out of the plan takes none.
    pub fn extent(&self) -> Option<Rect> {
        let grow = |rect: &Rect, by: f32| {
            Rect::new(
                rect.x - by,
                rect.y - by,
                rect.width + 2. * by,
                rect.height + 2. * by,
            )
        };
        match self {
            PaintItem::Box(item) => {
                let by = item
                    .shadows
                    .iter()
                    .map(|shadow| {
                        // GPUI takes the blur as the deviation of the blur and draws to three of
                        // them past the edge.
                        3. * shadow.blur
                            + shadow.spread.abs()
                            + shadow.offset[0].abs().max(shadow.offset[1].abs())
                    })
                    .fold(0., f32::max);
                Some(grow(&item.bounds, by))
            }
            PaintItem::Glyphs {
                origin,
                size,
                glyphs,
                ..
            } => {
                let reach = glyphs.iter().map(|glyph| glyph.x).fold(0., f32::max) + size * 1.5;
                Some(Rect::new(
                    origin[0] - size * 0.5,
                    origin[1] - size * 1.2,
                    reach,
                    size * 1.8,
                ))
            }
            PaintItem::Decoration { bounds, .. } => Some(grow(bounds, 2.)),
            // A control may draw a focus ring beyond its box.
            PaintItem::Image { bounds, .. }
            | PaintItem::Video { bounds, .. }
            | PaintItem::BackdropFilter { bounds, .. } => Some(grow(bounds, 4.)),
            PaintItem::Control(ctrl) => Some(grow(&ctrl.bounds, 4.)),
            PaintItem::BorderImage(img) => Some(grow(&img.bounds, 4.)),
            PaintItem::Scroller { viewport, .. } => Some(*viewport),
            PaintItem::Hitbox { bounds, .. } => Some(*bounds),
            _ => None,
        }
    }
}

/// The clip, scroll, opacity and frame the items being walked are under.
#[derive(Clone, Copy)]
struct Under {
    clip: Option<Rect>,
    rounded_clip: Option<(Rect, [f32; 4])>,
    shift: [f32; 2],
    opacity: f32,
    opacity_group: Option<(usize, f32)>,
    frame: Option<usize>,
    mask: Option<usize>,
    transform: Option<[f32; 6]>,
    blend_mode: BlendMode,
    filter: Option<((usize, usize), [f32; 2])>,
    text_clip: Option<((usize, usize), [f32; 2])>,
}

impl Under {
    /// Under nothing: the page before any effect opens.
    const OUTSIDE: Under = Under {
        clip: None,
        rounded_clip: None,
        shift: [0.; 2],
        opacity: 1.,
        opacity_group: None,
        frame: None,
        mask: None,
        transform: None,
        blend_mode: BlendMode::Normal,
        filter: None,
        text_clip: None,
    };
}

/// A scroll frame of a walk, and the frame it is in.
struct Frame {
    node: NodeId,
    parent: Option<usize>,
}

/// The placed items of a list and the frames they are in.
struct Walk<'a> {
    placed: Vec<Placed<'a>>,
    frames: Vec<Frame>,
    masks: Vec<PlacedMask<'a>>,
}

/// A mask of a walk, placed: where it is in the window is `item.bounds` minus `shift`.
#[derive(Clone, Copy, Debug)]
pub struct PlacedMask<'a> {
    pub item: &'a MaskItem,
    pub shift: [f32; 2],
    /// The mask it is inside, as an index into the walk's masks.
    pub parent: Option<usize>,
}

fn scrollers_of(
    placed: &[Placed<'_>],
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Vec<ResolvedScroller> {
    placed
        .iter()
        .filter_map(|placed| placed.scroller(offset_of))
        .collect()
}

/// A drawn or hit item and what it is under: see [`DisplayList::placed`].
#[derive(Clone, Copy, Debug)]
pub struct Placed<'a> {
    pub item: &'a PaintItem,
    /// How far the frames it is in are scrolled: the item is at its bounds minus this.
    pub shift: [f32; 2],
    /// The clips it is under, met, in window coordinates.
    pub clip: Option<Rect>,
    /// Active rounded clip (`overflow: hidden` with `border-radius` or `clip-path: inset(... round ...)`).
    pub rounded_clip: Option<(Rect, [f32; 4])>,
    /// The opacity of the groups it is in, multiplied.
    pub opacity: f32,
    /// Enclosing `PushOpacity` group `(item_index, alpha)` when `0 < alpha < 1`, for isolated
    /// group-opacity compositing when shapes within the group overlap.
    pub opacity_group: Option<(usize, f32)>,
    /// The innermost scroll frame it is in, as an index into the walk's frame table.
    frame: Option<usize>,
    /// The innermost mask it is in, as an index into the masks [`DisplayList::placed_masked`] gives.
    pub mask: Option<usize>,
    /// Cumulative 2D affine transform in window coordinates (`[a, b, c, d, e, f]`), if non-identity.
    pub transform: Option<[f32; 6]>,
    /// Active `mix-blend-mode` compositing mode.
    pub blend_mode: BlendMode,
    /// Active CSS `filter` bounds (window space) and operation list, if inside a filter group.
    pub filter: Option<(Rect, &'a [FilterOp])>,
    /// Active `background-clip: text` fill bounds (window space) and fills, if inside a text-clip group.
    pub text_clip: Option<(Rect, &'a [Fill])>,
    /// For a [`PaintItem::Scroller`], the offset the list has for it.
    listed: [f32; 2],
}

impl Placed<'_> {
    /// The hitbox this item is, placed in the window and cut to its clips; `None` for any other
    /// item, and for a hitbox nothing of which shows.
    pub fn hitbox(&self) -> Option<ResolvedHitbox> {
        let PaintItem::Hitbox {
            node,
            bounds,
            cursor,
            app_region,
        } = self.item
        else {
            return None;
        };
        let seen = self.in_window(*bounds);
        let seen = self.clip.map_or(seen, |clip| meet(clip, seen));
        (seen.width > 0. && seen.height > 0.).then_some(ResolvedHitbox {
            node: *node,
            bounds: seen,
            cursor: *cursor,
            app_region: *app_region,
        })
    }

    /// The scroll container this item is, with its viewport in the window; `None` for any other
    /// item. `offset_of` answers the offset the shell has scrolled a container to, if it is not
    /// the list's.
    pub fn scroller(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> Option<ResolvedScroller> {
        let PaintItem::Scroller {
            node,
            viewport,
            content,
            scrollbar,
        } = self.item
        else {
            return None;
        };
        let most = [
            (content[0] - viewport.width).max(0.),
            (content[1] - viewport.height).max(0.),
        ];
        let wanted = offset_of(*node).unwrap_or(self.listed);
        Some(ResolvedScroller {
            node: *node,
            viewport: self.in_window(*viewport),
            clip: self.clip,
            content: *content,
            offset: [wanted[0].clamp(0., most[0]), wanted[1].clamp(0., most[1])],
            most,
            scrollbar: *scrollbar,
            opacity: self.opacity,
        })
    }

    /// `rect`, a rectangle in the item's frame, in the window.
    pub fn in_window(&self, rect: Rect) -> Rect {
        Rect::new(
            rect.x - self.shift[0],
            rect.y - self.shift[1],
            rect.width,
            rect.height,
        )
    }
}

/// A scroll container placed in the window: see [`DisplayList::resolved_scrollers`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedScroller {
    pub node: NodeId,
    /// The visible part of the box, in the window.
    pub viewport: Rect,
    pub clip: Option<Rect>,
    pub content: [f32; 2],
    /// How far it is scrolled now: the shell's if it has one, else the list's.
    pub offset: [f32; 2],
    /// How far it can be scrolled.
    pub most: [f32; 2],
    pub scrollbar: bool,
    pub opacity: f32,
}

/// The part two rectangles share; zero-sized when they share none.
pub(crate) fn meet(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    Rect::new(x, y, (right - x).max(0.), (bottom - y).max(0.))
}

/// A [`PaintItem::Hitbox`] placed in the window: where a pointer reaches `node` now.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedHitbox {
    pub node: NodeId,
    pub bounds: Rect,
    pub cursor: Cursor,
    pub app_region: Option<AppRegionKind>,
}

/// Payload of [`PaintItem::Box`], boxed out of the enum so compact variants (`Glyphs`, `Hitbox`,
/// `PushClip`, etc.) stay small.
#[derive(Clone, Debug, PartialEq)]
pub struct BoxItem {
    pub node: NodeId,
    pub bounds: Rect,
    /// The radius (or horizontal radius when `radii_y` is `Some`) of each corner
    /// (top left, top right, bottom right, bottom left).
    pub radii: [f32; 4],
    /// Optional vertical radii for elliptical `border-radius: x / y` corners.
    pub radii_y: Option<[f32; 4]>,
    /// Back to front.
    pub background: Vec<Fill>,
    /// Per-layer `background-blend-mode` aligned with `background` (empty when all `Normal`).
    pub background_blend: Vec<BlendMode>,
    pub border: Border,
    /// First in the list is on top, as in CSS.
    pub shadows: Vec<Shadow>,
}

/// Payload of [`PaintItem::Control`], boxed out of the enum.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlItem {
    pub node: NodeId,
    pub bounds: Rect,
    pub kind: ControlKind,
    pub look: ControlLook,
}

/// Payload of [`PaintItem::BorderImage`], boxed out of the enum.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderImageItem {
    pub node: NodeId,
    pub bounds: Rect,
    pub widths: [f32; 4],
    pub fill: Fill,
    pub slice: [f32; 4],
    pub fill_center: bool,
    pub repeat: [BorderImageRepeat; 2],
}

/// Payload of [`PaintItem::PushTransform`], boxed out of the enum.
#[derive(Clone, Debug, PartialEq)]
pub struct TransformItem {
    pub matrix: [f32; 6],
    /// Enclosing scroll-frame nodes whose scroll offsets shift this transform's anchor into
    /// window space (matching [`MaskItem::scrolls`]).
    pub scrolls: Vec<NodeId>,
}

/// Payload of [`PaintItem::PushFilter`], boxed out of the enum.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterItem {
    pub bounds: Rect,
    pub filters: Vec<FilterOp>,
    /// Enclosing scroll-frame nodes whose scroll offsets shift `bounds` into window space.
    pub scrolls: Vec<NodeId>,
}

/// One thing to draw, or a change to how the items after it are drawn.
#[derive(Clone, Debug, PartialEq)]
pub enum PaintItem {
    /// A box: its shadows, then its backgrounds, then its border.
    Box(Box<BoxItem>),
    /// Text in one font and colour (P31).
    Glyphs {
        node: NodeId,
        origin: [f32; 2],
        font: FontKey,
        size: f32,
        color: Rgba,
        glyphs: Glyphs,
    },
    /// An underline, overline or line-through (P31).
    Decoration {
        kind: DecorationKind,
        bounds: Rect,
        color: Rgba,
        style: DecorationStyle,
    },
    /// A picture, the whole of it drawn into `bounds` (already fitted to its box) and cut to
    /// `clip` (P35). `fit` is the style's keyword, kept for the record; `frame` is the frame of
    /// an animation to show.
    Image {
        node: NodeId,
        bounds: Rect,
        clip: Rect,
        image: ImageKey,
        fit: ObjectFit,
        frame: u32,
    },
    /// Live video surface for a `<video>` element whose first frame is ready.
    /// Pixels are supplied via a separate per-node `VideoFrameTable` so advancing frames never
    /// clones the `DisplayList` or bumps its revision.
    Video {
        node: NodeId,
        bounds: Rect,
        clip: Rect,
        fit: ObjectFit,
    },
    /// A form control the shell draws in the platform's way (P32).
    Control(Box<ControlItem>),
    /// Everything up to the matching [`PaintItem::PopClip`] is cut to `bounds` with rounded corners.
    PushClip {
        bounds: Rect,
        radii: [f32; 4],
    },
    PopClip,
    /// The items up to the matching [`PaintItem::PopScroll`] are in the content space of the
    /// scroll container `node`: where they are with it, and every container outside it, scrolled
    /// to zero. The replay translates them by minus its offset.
    PushScroll {
        node: NodeId,
    },
    PopScroll,
    /// Everything up to the matching [`PaintItem::PopOpacity`] is drawn as one group at this opacity.
    PushOpacity(f32),
    PopOpacity,
    /// Everything up to the matching [`PaintItem::PopMask`] shows only where the mask does (P45).
    PushMask(Arc<MaskItem>),
    PopMask,
    /// Everything up to the matching [`PaintItem::PopTransform`] is drawn under the 2D affine
    /// transform `[a, b, c, d, e, f]` in the coordinate space of its enclosing scroll frames.
    PushTransform(Box<TransformItem>),
    PopTransform,
    /// Everything up to the matching [`PaintItem::PopFilter`] is rasterized and filtered.
    PushFilter(Box<FilterItem>),
    PopFilter,
    /// Filters the already-painted backdrop behind `bounds` before the box paints itself.
    BackdropFilter {
        bounds: Rect,
        radii: [f32; 4],
        filters: Vec<FilterOp>,
    },
    /// Everything up to the matching [`PaintItem::PopBlendMode`] is composited with `mix-blend-mode`.
    PushBlendMode(BlendMode),
    PopBlendMode,
    /// Clips `fills` to the glyphs emitted before [`PaintItem::PopTextClip`] (`background-clip: text`).
    PushTextClip {
        bounds: Rect,
        fills: Vec<Fill>,
    },
    PopTextClip,
    /// Nine-slice CSS `border-image` painted around `bounds`.
    BorderImage(Box<BorderImageItem>),
    /// Where the pointer reaches `node`. `bounds` is the border box in the space of the frames it
    /// is in, cut to the clips in the same frame; [`DisplayList::resolved_hitboxes`] places it.
    Hitbox {
        node: NodeId,
        bounds: Rect,
        cursor: Cursor,
        app_region: Option<AppRegionKind>,
    },
    /// A box that scrolls, outside its own frame: where its viewport is and how big its content
    /// is (how far it is scrolled is [`DisplayList::scrolls`]). The wheel scrolls the nearest one
    /// above the element under the pointer that can move that way, and the next one out when it
    /// cannot.
    Scroller {
        node: NodeId,
        viewport: Rect,
        content: [f32; 2],
        /// Whether the thin scrollbars are drawn (`scrollbar-width: none` leaves them out).
        scrollbar: bool,
    },
}

/// What a background layer is painted with.
#[derive(Clone, Debug, PartialEq)]
pub enum Fill {
    Color(Rgba),
    /// A linear gradient with two or more stops: the angle in degrees (CSS: `0` points up, `90`
    /// right), each stop a colour and its place along the line in `0..=1`.
    Linear {
        angle: f32,
        stops: Vec<(Rgba, f32)>,
    },
    /// A gradient too complex for the shell to paint as it is: the renderer rasterises it
    /// ([`DisplayList::rasters`]) and the picture is stretched over the box.
    Raster(ImageKey),
    /// A `background-image: url()` layer: the tiles of the picture, cut to `area`. Rectangles are
    /// relative to the top left of the box's border box unless `fixed` is true (viewport-relative).
    /// The tile at `(i, j)` is `tile` moved by `(i * step[0], j * step[1])`, for `i` below
    /// `count[0]` and `j` below `count[1]`.
    Picture {
        image: ImageKey,
        area: Rect,
        tile: Rect,
        step: [f32; 2],
        count: [u32; 2],
        frame: u32,
        /// Whether `background-attachment: fixed` anchors tiles to the viewport origin.
        fixed: bool,
    },
}

/// A picture the renderer owns, by number. The top two bits tell the kind: `1x` for a rasterised
/// gradient (the top bit set, the next one arbitrary), `01` for a canvas surface (P35: bits
/// 61–32 are the canvas's slot, bits 31–0 its generation, see `canvas_key`) and `00` for a
/// picture the page loads or an inline SVG (P35), whose other 62 bits are a hash of its address
/// or of its text, so two of them share a picture with a chance of 2^-62.
#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
pub struct ImageKey(pub u64);

/// The text of an SVG picture, for the shell to rasterise at the size it draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorSpec {
    pub key: ImageKey,
    pub source: std::sync::Arc<[u8]>,
}

/// A gradient the renderer rasterises for a [`Fill::Raster`].
#[derive(Clone, Debug, PartialEq)]
pub struct RasterSpec {
    pub key: ImageKey,
    pub gradient: Gradient,
    /// The box it fills, in CSS pixels.
    pub size: [f32; 2],
}

/// The four sides of a border, top first and then clockwise.
#[derive(Clone, Debug, PartialEq)]
pub struct Border {
    pub widths: [f32; 4],
    pub colors: [Rgba; 4],
    pub styles: [BorderLine; 4],
}

impl Border {
    /// A border that is not there.
    pub const NONE: Border = Border {
        widths: [0.; 4],
        colors: [[0.; 4]; 4],
        styles: [BorderLine::None; 4],
    };

    /// Whether any side draws anything.
    pub fn is_visible(&self) -> bool {
        (0..4).any(|side| {
            self.widths[side] > 0.
                && self.colors[side][3] > 0.
                && !matches!(self.styles[side], BorderLine::None | BorderLine::Hidden)
        })
    }
}

/// How a side of a border is drawn: CSS's `border-style`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BorderLine {
    None,
    Hidden,
    Solid,
    Dashed,
    Dotted,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
}

/// One `box-shadow`.
#[derive(Clone, Debug, PartialEq)]
pub struct Shadow {
    pub offset: [f32; 2],
    pub blur: f32,
    pub spread: f32,
    pub color: Rgba,
    pub inset: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DecorationKind {
    Underline,
    Overline,
    LineThrough,
}

/// How a picture fills its box: CSS's `object-fit`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ObjectFit {
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

/// A CSS `cursor`, inherited as the style is. A keyword this does not list is `Auto`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Cursor {
    Auto,
    Default,
    None,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    AllScroll,
    ColResize,
    RowResize,
    NResize,
    EResize,
    SResize,
    WResize,
    NeResize,
    NwResize,
    SeResize,
    SwResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ZoomIn,
    ZoomOut,
}

impl Cursor {
    /// The cursor a `cursor` value names: the last of its list, the keyword after any `url()`s.
    pub fn parse(list: &str) -> Cursor {
        let keyword = list.rsplit(',').next().unwrap_or(list).trim();
        match keyword {
            "default" => Cursor::Default,
            "none" => Cursor::None,
            "context-menu" => Cursor::ContextMenu,
            "help" => Cursor::Help,
            "pointer" => Cursor::Pointer,
            "progress" => Cursor::Progress,
            "wait" => Cursor::Wait,
            "cell" => Cursor::Cell,
            "crosshair" => Cursor::Crosshair,
            "text" => Cursor::Text,
            "vertical-text" => Cursor::VerticalText,
            "alias" => Cursor::Alias,
            "copy" => Cursor::Copy,
            "move" => Cursor::Move,
            "no-drop" => Cursor::NoDrop,
            "not-allowed" => Cursor::NotAllowed,
            "grab" => Cursor::Grab,
            "grabbing" => Cursor::Grabbing,
            "all-scroll" => Cursor::AllScroll,
            "col-resize" => Cursor::ColResize,
            "row-resize" => Cursor::RowResize,
            "n-resize" => Cursor::NResize,
            "e-resize" => Cursor::EResize,
            "s-resize" => Cursor::SResize,
            "w-resize" => Cursor::WResize,
            "ne-resize" => Cursor::NeResize,
            "nw-resize" => Cursor::NwResize,
            "se-resize" => Cursor::SeResize,
            "sw-resize" => Cursor::SwResize,
            "ew-resize" => Cursor::EwResize,
            "ns-resize" => Cursor::NsResize,
            "nesw-resize" => Cursor::NeswResize,
            "nwse-resize" => Cursor::NwseResize,
            "zoom-in" => Cursor::ZoomIn,
            "zoom-out" => Cursor::ZoomOut,
            _ => Cursor::Auto,
        }
    }
}

/// `-webkit-app-region`: the parts of a frameless window a person drags it by. P34's
/// `AppRegionKind` is a rectangle and a flag: it is `rect` = the resolved hitbox's bounds and
/// `drag` = `kind == AppRegionKind::Drag`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AppRegionKind {
    Drag,
    NoDrag,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hitbox(node: NodeId, x: f32) -> PaintItem {
        PaintItem::Hitbox {
            node,
            bounds: Rect::new(x, 0., 10., 10.),
            cursor: Cursor::Auto,
            app_region: None,
        }
    }

    #[test]
    fn the_last_hitbox_under_the_pointer_wins() {
        let list = DisplayList {
            revision: 1,
            items: vec![hitbox(1, 0.), hitbox(2, 5.), PaintItem::PopClip].into(),
            ..DisplayList::default()
        };
        let none = |_: NodeId| None;
        assert_eq!(list.hit_test(2., 2., &none), Some(1));
        assert_eq!(list.hit_test(7., 2., &none), Some(2));
        assert_eq!(list.hit_test(40., 2., &none), None);
        assert_eq!(list.resolved_hitboxes(&none).len(), 2);
    }

    #[test]
    fn a_frame_moves_its_hitboxes_by_the_offset_and_cuts_them_to_the_clip() {
        let port = Rect::new(0., 0., 100., 100.);
        let list = DisplayList {
            revision: 1,
            items: vec![
                PaintItem::PushClip {
                    bounds: port,
                    radii: [0.; 4],
                },
                PaintItem::PushScroll { node: 9 },
                hitbox(1, 150.),
                PaintItem::PopScroll,
                PaintItem::PopClip,
                PaintItem::Scroller {
                    node: 9,
                    viewport: port,
                    content: [300., 100.],
                    scrollbar: true,
                },
            ]
            .into(),
            scrolls: HashMap::from([(9, [120., 0.])]),
            ..DisplayList::default()
        };
        let own = |_: NodeId| None;
        // At the list's own offset the box (150..160 in the frame) is at 30..40 in the window.
        assert_eq!(list.hit_test(35., 5., &own), Some(1));
        assert_eq!(list.hit_test(155., 5., &own), None);
        // The shell has scrolled on to 145: the box is at 5..15, still in the clip.
        let shell = |node: NodeId| (node == 9).then_some([145., 0.]);
        assert_eq!(list.hit_test(10., 5., &shell), Some(1));
        assert_eq!(list.hit_test(35., 5., &shell), None);
        // Scrolled to zero it is outside the clip: nothing there to hit.
        let zero = |node: NodeId| (node == 9).then_some([0., 0.]);
        assert_eq!(list.hit_test(155., 5., &zero), None);
        assert!(list.resolved_hitboxes(&zero).is_empty());
    }

    #[test]
    fn the_wheel_scrolls_the_nearest_container_that_can_move_and_chains_outwards() {
        let scroller = |node: NodeId, size: f32, content: [f32; 2]| PaintItem::Scroller {
            node,
            viewport: Rect::new(0., 0., size, size),
            content,
            scrollbar: true,
        };
        let area = |node: NodeId, size: f32| PaintItem::Hitbox {
            node,
            bounds: Rect::new(0., 0., size, size),
            cursor: Cursor::Auto,
            app_region: None,
        };
        // Container 2 (50 wide, 100 of content, scrolled to its end) is inside container 1 (100
        // wide, 400 of content). Each container's box is a hitbox, its own outside its frame: the
        // wheel starts from the topmost one under the pointer.
        let list = DisplayList {
            revision: 1,
            items: vec![
                area(1, 100.),
                PaintItem::PushScroll { node: 1 },
                area(2, 50.),
                scroller(2, 50., [50., 100.]),
                PaintItem::PopScroll,
                scroller(1, 100., [100., 400.]),
            ]
            .into(),
            scrolls: HashMap::from([(2, [0., 50.])]),
            ..DisplayList::default()
        };
        let own = |_: NodeId| None;
        // Down: the inner one is at its end, so the outer takes it.
        assert_eq!(list.wheel(10., 10., [0., 40.], &own), Some((1, [0., 40.])));
        // Up: the inner one can.
        assert_eq!(list.wheel(10., 10., [0., -20.], &own), Some((2, [0., 30.])));
        // Outside the inner one, the outer.
        assert_eq!(
            list.wheel(80., 80., [0., 500.], &own),
            Some((1, [0., 300.]))
        );
        // Nothing sideways in boxes that have no width to scroll, and nothing outside them.
        assert_eq!(list.wheel(10., 10., [30., 0.], &own), None);
        assert_eq!(list.wheel(500., 10., [0., 10.], &own), None);
        // The shell's own offset is the one the wheel moves on from.
        let shell = |node: NodeId| (node == 1).then_some([0., 300.]);
        assert_eq!(list.wheel(80., 80., [0., 500.], &shell), None);
    }

    #[test]
    fn opacity_groups_multiply_and_end() {
        let list = DisplayList {
            revision: 1,
            items: vec![
                PaintItem::PushOpacity(0.5),
                hitbox(1, 0.),
                PaintItem::PushOpacity(0.5),
                hitbox(2, 0.),
                PaintItem::PopOpacity,
                PaintItem::PopOpacity,
                hitbox(3, 0.),
            ]
            .into(),
            ..DisplayList::default()
        };
        let seen: Vec<f32> = list
            .placed(&|_| None)
            .iter()
            .map(|placed| placed.opacity)
            .collect();
        assert_eq!(seen, [0.5, 0.25, 1.]);
    }

    #[test]
    fn a_border_is_visible_when_a_side_draws() {
        assert!(!Border::NONE.is_visible());
        let mut border = Border::NONE;
        border.widths[1] = 2.;
        border.styles[1] = BorderLine::Solid;
        assert!(!border.is_visible());
        border.colors[1] = [0., 0., 0., 1.];
        assert!(border.is_visible());
    }
}

#[cfg(test)]
mod frames {
    use super::*;

    fn picture(frame: u32) -> DisplayList {
        DisplayList {
            items: vec![PaintItem::Image {
                node: 1,
                bounds: Rect::new(0., 0., 1., 1.),
                clip: Rect::new(0., 0., 1., 1.),
                image: ImageKey(3),
                fit: ObjectFit::Fill,
                frame,
            }]
            .into(),
            ..DisplayList::default()
        }
    }

    #[test]
    fn a_list_that_differs_only_in_frames_is_the_same_for_a_screenshot() {
        let (first, next) = (picture(0), picture(1));
        assert!(first.same_but_frames(&next));
        let moved = with_bounds(&next);
        assert!(!first.same_but_frames(&moved));
        let frames = [(ImageKey(3), 1)].into();
        assert_eq!(first.with_frames(&frames).items, next.items);
    }

    fn with_bounds(list: &DisplayList) -> DisplayList {
        let mut list = list.clone();
        list.items.mutate_at(0, |item| {
            if let PaintItem::Image { bounds, .. } = item {
                bounds.x = 5.;
            }
        });
        list
    }

    #[test]
    fn paint_item_stays_compact() {
        assert!(std::mem::size_of::<PaintItem>() <= 72);
    }
}
