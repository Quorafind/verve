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
use crate::inline::DecorationStyle;
use crate::mask::MaskItem;
use crate::measure::{FontKey, Glyphs};
pub use crate::paint_items::PaintItems;
use crate::paint_items::{reframe, segment_needs_reframe};
use crate::transform::Affine2D;

mod types;
pub use types::{
    AppRegionKind, Border, BorderLine, Cursor, DecorationKind, Fill, GlyphOrientation, ImageKey,
    ObjectFit, RasterSpec, ScrollbarStyle, ScrollbarWidth, Shadow, VectorSpec,
};

/// A colour as red, green, blue and alpha, each in `0..=1`.
pub type Rgba = [f32; 4];

/// Approximate pointer hit-test rectangle for a shaped glyph run, shared between layout hit
/// testing and shell text-cursor/link resolution.
pub fn glyph_hit_rect(
    origin: [f32; 2],
    size: f32,
    end_x: f32,
    orientation: GlyphOrientation,
) -> Rect {
    let reach = end_x + size * 0.6;
    match orientation {
        GlyphOrientation::Horizontal => {
            Rect::new(origin[0], origin[1] - size * 0.95, reach, size * 1.25)
        }
        GlyphOrientation::VerticalUpright | GlyphOrientation::VerticalSideways => {
            Rect::new(origin[0] - size * 0.6, origin[1], size * 1.2, reach)
        }
        GlyphOrientation::SidewaysLr => {
            Rect::new(origin[0] - size * 0.6, origin[1] - reach, size * 1.2, reach)
        }
    }
}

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
    /// For projected (pre-rasterized) frames whose visual items are already baked at the
    /// renderer's scroll offsets: maps each projected scroll container to the offset baked into
    /// its tiles, so `PushScroll` translates by `effective_offset - baked_offset`.
    /// Always empty for engine-generated display lists.
    pub baked_scrolls: HashMap<NodeId, [f32; 2]>,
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
    /// Whether this top-level flow/text chunk is self-contained (no floats, outlines, rasters,
    /// vectors, inner chunk marks, or inner scrollers) so a subtree update that does not touch
    /// its boxes can reuse its `Arc<[PaintItem]>` segment in O(1) without walking its boxes.
    pub(crate) skip_safe: bool,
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
            && self.baked_scrolls == other.baked_scrolls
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
        crate::hit_test::hit_test(self, x, y, offset_of, None)
    }

    /// Topmost node at `(x, y)` across both [`PaintItem::Hitbox`] and inline [`PaintItem::Glyphs`]
    /// runs (excluding text shadows), resolving each text node to its target element through
    /// `resolve_text`.
    pub fn hit_test_with_text(
        &self,
        x: f32,
        y: f32,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        resolve_text: &dyn Fn(NodeId) -> Option<NodeId>,
    ) -> Option<NodeId> {
        crate::hit_test::hit_test(self, x, y, offset_of, Some(resolve_text))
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
        let walk = self.walk(offset_of, window.map(CullWindow::Exact), &|_| true);
        (walk.placed, walk.masks)
    }

    /// 图片解码所需的绘制项及全部遮罩。遍历仍处理滚动、裁剪和变换等作用域，
    /// 只省去文字、纯色框等无图片项的定位与临时存储。
    pub fn placed_for_images(
        &self,
        window: Option<Rect>,
    ) -> (Vec<Placed<'_>>, Vec<PlacedMask<'_>>) {
        let keep = |item: &PaintItem| match item {
            PaintItem::Image { .. } => true,
            PaintItem::Box(item) => !item.extra_fills().is_empty(),
            _ => false,
        };
        let walk = self.walk(&|_| None, window.map(CullWindow::Exact), &keep);
        (walk.placed, walk.masks)
    }

    /// 保留与视口相交的小圆角组的完整绘制内容，便于滚动时复用整层像素。
    pub fn placed_for_paint(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Rect,
    ) -> (Vec<Placed<'_>>, Vec<PlacedMask<'_>>) {
        let walk = self.walk(offset_of, Some(CullWindow::Paint(window)), &|_| true);
        (walk.placed, walk.masks)
    }

    /// 只需绘制命令时，命中框不参与文字光标定位。按绘制顺序直接解析
    /// 或略过它们，不为每个框存储整套效果状态。完整交互计划仍用 placed_for_paint。
    pub fn placed_for_draw(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Rect,
        include_hits: bool,
    ) -> (Vec<Placed<'_>>, Vec<PlacedMask<'_>>, Vec<ResolvedHitbox>) {
        let walk = self.walk_with_hits(
            offset_of,
            Some(CullWindow::Paint(window)),
            &|item| !matches!(item, PaintItem::Hitbox { .. }),
            include_hits,
        );
        (walk.placed, walk.masks, walk.hits.unwrap_or_default())
    }

    /// [`DisplayList::placed`] without the chunks that lie wholly outside `window` (in window
    /// coordinates), or outside the clip they are under: what is left is all that can be seen,
    /// at a cost of the chunks and the items that are seen.
    pub fn placed_within(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Rect,
    ) -> Vec<Placed<'_>> {
        self.walk(offset_of, Some(CullWindow::Exact(window)), &|_| true)
            .placed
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
        window: Option<CullWindow>,
        keep: &dyn Fn(&PaintItem) -> bool,
    ) -> Walk<'_> {
        self.walk_with_hits(offset_of, window, keep, false)
    }

    fn walk_with_hits(
        &self,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        window: Option<CullWindow>,
        keep: &dyn Fn(&PaintItem) -> bool,
        collect_hits: bool,
    ) -> Walk<'_> {
        let mut walk = Walk {
            placed: Vec::new(),
            frames: Vec::new(),
            masks: Vec::new(),
            hits: collect_hits.then(Vec::new),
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
                    && !chunk.is_seen(&now, window)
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
                        && !chunk.is_seen(&now, window)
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
            | PaintItem::PushSticky(_)
            | PaintItem::PushOpacity { .. }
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
            | PaintItem::PopSticky
            | PaintItem::PopOpacity
            | PaintItem::PopMask
            | PaintItem::PopTransform
            | PaintItem::PopFilter
            | PaintItem::PopBlendMode
            | PaintItem::PopTextClip => {
                *now = open.pop().unwrap_or(Under::OUTSIDE);
            }
            item => {
                if matches!(item, PaintItem::Hitbox { .. })
                    && let Some(hits) = &mut walk.hits
                {
                    if let Some(hit) = resolve_hitbox(item, now.shift, now.clip) {
                        hits.push(hit);
                    }
                } else if keep(item) {
                    walk.placed.push(self.place_item(item, now));
                }
            }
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
                let offset = self.scroll_delta(*node, offset_of);
                now.shift = [now.shift[0] + offset[0], now.shift[1] + offset[1]];
                walk.frames.push(Frame {
                    node: *node,
                    parent: now.frame,
                });
                now.frame = Some(walk.frames.len() - 1);
            }
            PaintItem::PushSticky(spec) => {
                let scroll = offset_of(spec.scroller)
                    .or_else(|| self.scrolls.get(&spec.scroller).copied())
                    .unwrap_or([0.; 2]);
                let delta = spec.shift(scroll);
                now.shift = [now.shift[0] - delta[0], now.shift[1] - delta[1]];
            }
            PaintItem::PushOpacity { opacity: alpha, .. } => {
                if now.opacity_group.is_none() && *alpha > 0.001 && *alpha < 0.999 {
                    now.opacity_group = Some((item_index, *alpha));
                }
                now.opacity *= alpha;
            }
            PaintItem::PushMask(mask) => self.open_mask(mask, now, walk, offset_of),
            PaintItem::PushTransform(tf) => {
                // `PushTransform` opens in stacking-context order (before inner `PushScroll`
                // frames), so it derives its shift from its own enclosing scroll + sticky chain —
                // matching `open_mask` — rather than `now.shift` (which is still `[0, 0]`).
                let tshift = self.effect_shift(&tf.scrolls, tf.sticky.as_ref(), offset_of);
                let in_window = Affine2D { m: tf.matrix }.around(-tshift[0], -tshift[1]);
                now.transform = Some(match now.transform {
                    Some(prev) => (Affine2D { m: prev } * in_window).m,
                    None => in_window.m,
                });
            }
            PaintItem::PushFilter(filter) => {
                let fshift = self.effect_shift(&filter.scrolls, filter.sticky.as_ref(), offset_of);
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

    /// Translation delta contributed by scroll container `node` during replay.
    ///
    /// Normal display lists store content unscrolled, so replay subtracts the full effective
    /// offset. Projected frames bake tiles at [`Self::baked_scrolls`], so replay only subtracts
    /// the unconfirmed prediction delta (`effective - baked`).
    pub(crate) fn scroll_delta(
        &self,
        node: NodeId,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> [f32; 2] {
        let effective = offset_of(node)
            .or_else(|| self.scrolls.get(&node).copied())
            .unwrap_or([0.; 2]);
        match self.baked_scrolls.get(&node) {
            Some(&baked) => [effective[0] - baked[0], effective[1] - baked[1]],
            None => effective,
        }
    }

    /// Combined scroll shift for a list of enclosing scroll-frame nodes.
    pub(crate) fn scroll_shift(
        &self,
        scrolls: &[NodeId],
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> [f32; 2] {
        scrolls.iter().fold([0.; 2], |shift, node| {
            let offset = self.scroll_delta(*node, offset_of);
            [shift[0] + offset[0], shift[1] + offset[1]]
        })
    }

    /// Combined scroll + optional dynamic sticky compensation shift for effects opened in stacking
    /// context order (`PushTransform` / `PushFilter`).
    pub(crate) fn effect_shift(
        &self,
        scrolls: &[NodeId],
        sticky: Option<&StickyItem>,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> [f32; 2] {
        let mut shift = self.scroll_shift(scrolls, offset_of);
        if let Some(spec) = sticky {
            let scroll = offset_of(spec.scroller)
                .or_else(|| self.scrolls.get(&spec.scroller).copied())
                .unwrap_or([0.; 2]);
            let delta = spec.shift(scroll);
            shift[0] -= delta[0];
            shift[1] -= delta[1];
        }
        shift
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
        let walk = self.walk(offset_of, window.map(CullWindow::Exact), &|item| {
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
        // Projected frames flatten nested scroll containers into viewport-space hitboxes and
        // scrollers in paint order. Include any visible non-root scroller covering `(x, y)` from
        // innermost to outermost before falling back to `self.root`, so scrolling over a nested
        // overflow box chains properly and never falsely jumps the root viewport.
        if !self.baked_scrolls.is_empty() {
            for scroller in scrollers.iter().rev() {
                if Some(scroller.node) == self.root || chain.contains(&scroller.node) {
                    continue;
                }
                let visible = scroller
                    .clip
                    .map_or(scroller.viewport, |clip| meet(clip, scroller.viewport));
                if visible.contains(x, y) {
                    chain.push(scroller.node);
                }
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
                (scroller.offset[0] + delta[0]).clamp(scroller.least[0], scroller.most[0]),
                (scroller.offset[1] + delta[1]).clamp(scroller.least[1], scroller.most[1]),
            ];
            (to != scroller.offset).then_some((node, to))
        }))
    }
}

#[derive(Clone, Copy)]
enum CullWindow {
    Exact(Rect),
    Paint(Rect),
}

impl Chunk {
    /// Whether any of what the chunk draws can be on show in `window` while the items are
    /// under `now`: false only when it is known to be out of the window or out of the clip.
    fn is_seen(&self, now: &Under, window: CullWindow) -> bool {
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
        let (CullWindow::Paint(view) | CullWindow::Exact(view)) = window;
        // 小圆角层按整层缓存。滚动时若逐行剔除其子块，内容键会在每行出入视口时改变。
        // 只扩展绘制遍历；长列表、整层离屏和指针命中仍按原窗口剔除。
        (shown.intersection(&view).is_some()
            || matches!(window, CullWindow::Paint(_))
                && now.rounded_clip.is_some_and(|(bounds, _)| {
                    bounds.width <= view.width
                        && bounds.height <= view.height
                        && bounds.intersection(&view).is_some()
                }))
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
                    .shadows()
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
                orientation,
                ..
            } => {
                let reach = glyphs.iter().map(|glyph| glyph.x).fold(0., f32::max) + size * 1.5;
                Some(match orientation {
                    GlyphOrientation::Horizontal => Rect::new(
                        origin[0] - size * 0.5,
                        origin[1] - size * 1.2,
                        reach,
                        size * 1.8,
                    ),
                    GlyphOrientation::VerticalUpright | GlyphOrientation::VerticalSideways => {
                        Rect::new(
                            origin[0] - size * 1.2,
                            origin[1] - size * 0.5,
                            size * 2.4,
                            reach,
                        )
                    }
                    GlyphOrientation::SidewaysLr => Rect::new(
                        origin[0] - size * 1.2,
                        origin[1] - reach,
                        size * 2.4,
                        reach + size * 0.5,
                    ),
                })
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
    hits: Option<Vec<ResolvedHitbox>>,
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
        resolve_hitbox(self.item, self.shift, self.clip)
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
            back,
            scrollbar,
            scrollbar_style,
        } = self.item
        else {
            return None;
        };
        let range = [
            (content[0] - viewport.width).max(0.),
            (content[1] - viewport.height).max(0.),
        ];
        let ends = |axis: usize| match back[axis] {
            true => (-range[axis], 0.),
            false => (0., range[axis]),
        };
        let ((left, right), (top, bottom)) = (ends(0), ends(1));
        let wanted = offset_of(*node).unwrap_or(self.listed);
        let style = scrollbar_style
            .as_deref()
            .copied()
            .unwrap_or_else(|| ScrollbarStyle {
                width: if *scrollbar {
                    ScrollbarWidth::Auto
                } else {
                    ScrollbarWidth::None
                },
                ..ScrollbarStyle::default()
            });
        Some(ResolvedScroller {
            node: *node,
            viewport: self.in_window(*viewport),
            clip: self.clip,
            content: *content,
            offset: [wanted[0].clamp(left, right), wanted[1].clamp(top, bottom)],
            least: [left, top],
            most: [right, bottom],
            scrollbar: *scrollbar,
            scrollbar_style: style,
            opacity: self.opacity,
        })
    }

    /// `rect`, a rectangle in the item's frame, in the window.
    pub fn in_window(&self, rect: Rect) -> Rect {
        shifted_rect(rect, self.shift)
    }
}

fn shifted_rect(rect: Rect, shift: [f32; 2]) -> Rect {
    Rect::new(
        rect.x - shift[0],
        rect.y - shift[1],
        rect.width,
        rect.height,
    )
}

fn resolve_hitbox(item: &PaintItem, shift: [f32; 2], clip: Option<Rect>) -> Option<ResolvedHitbox> {
    let PaintItem::Hitbox {
        node,
        bounds,
        cursor,
        app_region,
    } = item
    else {
        return None;
    };
    let seen = shifted_rect(*bounds, shift);
    let seen = clip.map_or(seen, |clip| meet(clip, seen));
    (seen.width > 0. && seen.height > 0.).then_some(ResolvedHitbox {
        node: *node,
        bounds: seen,
        cursor: *cursor,
        app_region: *app_region,
    })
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
    /// The offsets it can be scrolled to: from here…
    pub least: [f32; 2],
    /// …to here.
    pub most: [f32; 2],
    pub scrollbar: bool,
    pub scrollbar_style: ScrollbarStyle,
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

/// Cold box-painting fields boxed out of [`BoxItem`] so common solid-colour boxes fit in 64 bytes
/// with zero inner heap allocations.
#[derive(Clone, Debug, PartialEq)]
pub struct BoxItemExtras {
    /// Optional vertical radii for elliptical `border-radius: x / y` corners.
    pub radii_y: Option<[f32; 4]>,
    /// Additional background layers painted above [`BoxItem::background_color`] (or all layers in
    /// paint order when `background_blend` is non-empty).
    pub background: Vec<Fill>,
    /// Per-layer `background-blend-mode` aligned with `background` (empty when all `Normal`).
    pub background_blend: Vec<BlendMode>,
    pub border: Border,
    /// First in the list is on top, as in CSS.
    pub shadows: Vec<Shadow>,
}

impl Default for BoxItemExtras {
    fn default() -> Self {
        Self {
            radii_y: None,
            background: Vec::new(),
            background_blend: Vec::new(),
            border: Border::NONE,
            shadows: Vec::new(),
        }
    }
}

/// Payload of [`PaintItem::Box`] (64 bytes), boxed out of the enum so compact variants (`Glyphs`,
/// `Hitbox`, `PushClip`, etc.) stay small and common solid-colour boxes avoid inner `Vec`
/// allocations.
#[derive(Clone, Debug, PartialEq)]
pub struct BoxItem {
    pub node: NodeId,
    pub bounds: Rect,
    /// The radius (or horizontal radius when `radii_y` is `Some`) of each corner
    /// (top left, top right, bottom right, bottom left).
    pub radii: [f32; 4],
    /// Base solid background colour (`alpha == 0` when none); painted beneath any extra layers in
    /// `extras.background`.
    pub background_color: Rgba,
    /// Cold box-painting fields (`radii_y`, extra background layers, blend modes, border, shadows).
    pub extras: Option<Box<BoxItemExtras>>,
}

impl BoxItem {
    /// Constructs a solid-colour box with no border, shadows, elliptical radii, or extra layers.
    #[inline]
    pub fn solid(node: NodeId, bounds: Rect, radii: [f32; 4], background_color: Rgba) -> Self {
        Self {
            node,
            bounds,
            radii,
            background_color,
            extras: None,
        }
    }

    /// Constructs a [`BoxItem`] from full CSS box parts, folding a leading solid colour into
    /// `background_color` and omitting `extras` whenever no cold field is present.
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        node: NodeId,
        bounds: Rect,
        radii: [f32; 4],
        radii_y: Option<[f32; 4]>,
        mut background: Vec<Fill>,
        background_blend: Vec<BlendMode>,
        border: Border,
        shadows: Vec<Shadow>,
    ) -> Self {
        let mut background_color = [0.; 4];
        if background_blend.is_empty()
            && let Some(&Fill::Color(color)) = background.first()
        {
            background_color = color;
            if background.len() == 1 {
                background = Vec::new();
            } else {
                background.remove(0);
            }
        }
        Self::from_solid_and_parts(
            node,
            bounds,
            radii,
            radii_y,
            background_color,
            background,
            background_blend,
            border,
            shadows,
        )
    }

    /// Constructs a [`BoxItem`] when a base solid `background_color` is already separated from
    /// any extra background layers, allocating `extras` only if needed.
    #[allow(clippy::too_many_arguments)]
    pub fn from_solid_and_parts(
        node: NodeId,
        bounds: Rect,
        radii: [f32; 4],
        radii_y: Option<[f32; 4]>,
        background_color: Rgba,
        background: Vec<Fill>,
        background_blend: Vec<BlendMode>,
        border: Border,
        shadows: Vec<Shadow>,
    ) -> Self {
        let needs_extras = radii_y.is_some()
            || !background.is_empty()
            || !background_blend.is_empty()
            || border != Border::NONE
            || !shadows.is_empty();
        let extras = needs_extras.then(|| {
            Box::new(BoxItemExtras {
                radii_y,
                background,
                background_blend,
                border,
                shadows,
            })
        });
        Self {
            node,
            bounds,
            radii,
            background_color,
            extras,
        }
    }

    #[inline]
    pub fn radii_y(&self) -> Option<[f32; 4]> {
        self.extras.as_deref().and_then(|e| e.radii_y)
    }

    #[inline]
    pub fn border(&self) -> &Border {
        self.extras.as_deref().map_or(&Border::NONE, |e| &e.border)
    }

    #[inline]
    pub fn shadows(&self) -> &[Shadow] {
        self.extras.as_deref().map_or(&[], |e| &e.shadows)
    }

    /// Extra background layers above `background_color` (or all layers when `background_blend` is
    /// non-empty).
    #[inline]
    pub fn extra_fills(&self) -> &[Fill] {
        self.extras.as_deref().map_or(&[], |e| &e.background)
    }

    #[inline]
    pub fn extra_fills_mut(&mut self) -> &mut [Fill] {
        self.extras
            .as_deref_mut()
            .map_or(&mut [], |e| &mut e.background)
    }

    #[inline]
    pub fn background_blend(&self) -> &[BlendMode] {
        self.extras.as_deref().map_or(&[], |e| &e.background_blend)
    }

    /// Whether this box paints any background (either `background_color` or `extra_fills`).
    #[inline]
    pub fn has_background(&self) -> bool {
        self.background_color[3] > 0. || !self.extra_fills().is_empty()
    }

    /// Materializes all background layers in back-to-front paint order.
    pub fn fills_vec(&self) -> Vec<Fill> {
        let extra = self.extra_fills();
        let has_solid = self.background_color[3] > 0.;
        let mut out = Vec::with_capacity(usize::from(has_solid) + extra.len());
        if has_solid {
            out.push(Fill::Color(self.background_color));
        }
        out.extend_from_slice(extra);
        out
    }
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

/// Dynamic `position: sticky` constraint evaluated on replay against the live scroll offset of
/// `scroller` (including UI-side speculative wheel offsets), so pages with sticky headers/sidebars
/// keep zero-rebuild scrolling and smooth wheel prediction.
#[derive(Clone, Debug, PartialEq)]
pub struct StickyItem {
    /// Scroll-frame node whose scroll offset drives this sticky box.
    pub scroller: NodeId,
    /// Unscrolled natural origin `[x, y]` of the sticky box within `scroller`'s frame space.
    pub natural: [f32; 2],
    /// Size `[width, height]` of the sticky box.
    pub size: [f32; 2],
    /// Resolved insets `[top, right, bottom, left]` in pixels (`None` for `auto`).
    pub insets: [Option<f32>; 4],
    /// Fixed scrollport rectangle `[x0, y0, x1, y1]`.
    pub port: [f32; 4],
    /// Pre-computed parent clamp bounds `[low_x, high_x, low_y, high_y]` (scroll-invariant).
    pub clamp: [f32; 4],
}

impl StickyItem {
    /// Evaluates the sticky compensation `[dx, dy]` at scroll offset `scroll`.
    pub fn shift(&self, scroll: [f32; 2]) -> [f32; 2] {
        [
            stick(
                self.natural[0] - scroll[0],
                self.size[0],
                [self.insets[3], self.insets[1]],
                [self.port[0], self.port[2]],
                [self.clamp[0], self.clamp[1]],
            ),
            stick(
                self.natural[1] - scroll[1],
                self.size[1],
                [self.insets[0], self.insets[2]],
                [self.port[1], self.port[3]],
                [self.clamp[2], self.clamp[3]],
            ),
        ]
    }
}

/// One axis of [`StickyItem::shift`]: the box at `at` of length `len`, with the insets from the
/// start and end of the scrollport, moved by no more than `limits`. A box already past a limit is
/// not pushed back to it.
fn stick(at: f32, len: f32, insets: [Option<f32>; 2], port: [f32; 2], limits: [f32; 2]) -> f32 {
    let mut shift = 0.;
    if let Some(end) = insets[1] {
        shift = (port[1] - end - len - at).min(0.).max(limits[0].min(0.));
    }
    if let Some(start) = insets[0] {
        let room = (limits[1] - shift).max(0.);
        shift += (port[0] + start - at - shift).max(0.).min(room);
    }
    shift
}

/// Payload of [`PaintItem::PushTransform`], boxed out of the enum.
#[derive(Clone, Debug, PartialEq)]
pub struct TransformItem {
    pub matrix: [f32; 6],
    /// Enclosing scroll-frame nodes whose scroll offsets shift this transform's anchor into
    /// window space (matching [`MaskItem::scrolls`]).
    pub scrolls: Vec<NodeId>,
    /// Enclosing dynamic sticky constraint when this transform lives inside a dynamic sticky box.
    pub sticky: Option<StickyItem>,
}

/// Payload of [`PaintItem::PushFilter`], boxed out of the enum.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterItem {
    pub bounds: Rect,
    pub filters: Vec<FilterOp>,
    /// Enclosing scroll-frame nodes whose scroll offsets shift `bounds` into window space.
    pub scrolls: Vec<NodeId>,
    /// Enclosing dynamic sticky constraint when this filter lives inside a dynamic sticky box.
    pub sticky: Option<StickyItem>,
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
        orientation: GlyphOrientation,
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
    /// Dynamic `position: sticky` scope evaluated on replay from the enclosing scroll offset.
    PushSticky(Box<StickyItem>),
    PopSticky,
    /// Everything up to the matching [`PaintItem::PopOpacity`] is drawn as one group at this opacity.
    PushOpacity {
        node: NodeId,
        opacity: f32,
    },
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
        /// Whether it scrolls to the left, and to the top: its offsets go below zero.
        back: [bool; 2],
        /// Whether the thin scrollbars are drawn (`scrollbar-width: none` leaves them out).
        scrollbar: bool,
        /// Optional custom scrollbar styling (`scrollbar-width`, `scrollbar-color`,
        /// `color-scheme`, `::-webkit-scrollbar*`). `None` uses default light auto style.
        scrollbar_style: Option<Box<ScrollbarStyle>>,
    },
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod frames;
