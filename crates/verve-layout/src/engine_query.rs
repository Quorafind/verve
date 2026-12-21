//! Read-only geometry queries and scroll actions on [`LayoutEngine`].

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::{Align, NodeId, OffsetBox, Rect, ScrollRequest};

use crate::edit;
use crate::engine::{LayoutEngine, State};
use crate::engine_helpers::{aligned, layout_lines, nearest_scroll};
use crate::geometry::Geometry;
use crate::inline::Fragment;
use crate::inline::query::{self, Placement, View};
use crate::place::{self, padding_box};

impl LayoutEngine {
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
        let sticky = if state.placed_fresh {
            &state.painted.sticky
        } else {
            &state.located().placed.sticky
        };
        ask(&Geometry {
            snapshot: &state.snapshot,
            tree: &state.tree,
            laid: &state.laid,
            sticky,
            lines: &state.lines,
            fill: &fill,
        })
    }

    /// One element's content box: its border box less its borders and padding, the area a
    /// media element or a control draws itself in (as the painter places it).
    pub fn content_rect(&self, node: NodeId) -> Option<Rect> {
        let rect = self.rect(node)?;
        let state = self.state.as_ref()?;
        let index = state.tree.box_of(node)?;
        Some(crate::svg::content_box(rect, &state.laid, index))
    }

    /// One element's border box.
    pub fn rect(&self, node: NodeId) -> Option<Rect> {
        let state = self.state.as_ref()?;
        if state.placed_fresh
            && let Some(index) = state.tree.box_of(node)
        {
            return Some(state.painted.rect[index]);
        }
        state.located().rects.get(&node).copied()
    }

    /// Bounding viewport rect for `node`: its own box if it has one, otherwise the union of all
    /// rendered descendants' rects (for `display: contents` or inline wrappers without their own
    /// box).
    pub fn bounding_rect(&self, node: NodeId) -> Option<Rect> {
        if let Some(rect) = self.rect(node) {
            return Some(rect);
        }
        let state = self.state.as_ref()?;
        let rects = &state.located().rects;
        if let Some(rect) = rects.get(&node).copied() {
            return Some(rect);
        }
        let mut out: Option<Rect> = None;
        let mut stack = vec![node];
        while let Some(id) = stack.pop() {
            if id != node
                && let Some(rect) = rects.get(&id)
            {
                out = Some(match out {
                    None => *rect,
                    Some(prev) => prev.union(rect),
                });
            }
            for &child in state.snapshot.dom.children(id) {
                stack.push(child);
            }
        }
        out
    }

    /// Line fragments for an inline element, or `None` when `node` is not an inline span with line
    /// fragments.
    pub fn inline_fragments(&self, node: NodeId) -> Option<Vec<Rect>> {
        self.state.as_ref()?.located().spans.get(&node).cloned()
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
        let index = state.tree.box_of(node)?;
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
            if let Some(index) = state.tree.box_of(node) {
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
            None => place::screen_of(&state.tree, &state.laid, &state.scroller_offsets, index)?,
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
        let index = state.tree.box_of(node)?;
        Some(if place::scrolls(&state.tree, index) {
            if state.placed_fresh {
                state.painted.content_of(index)
            } else {
                state.located().placed.content_of(index)
            }
        } else {
            state.laid.scroll_size(index)
        })
    }

    /// How far an element is scrolled; `[0, 0]` for one that does not scroll.
    pub fn scroll_offset(&self, node: NodeId) -> [f32; 2] {
        self.state
            .as_ref()
            .and_then(|state| Some(state.offset_of(state.tree.box_of(node)?)))
            .unwrap_or([0.; 2])
    }

    /// The scroll offsets in effect: every scroll container and the page, by node.
    pub fn scroll_offsets(&self) -> HashMap<NodeId, [f32; 2]> {
        self.state
            .as_ref()
            .map(|state| place::offsets(&state.tree, &state.scrollers, &state.scroller_offsets))
            .unwrap_or_default()
    }

    /// Where in the value of the text field `node` the point `(x, y)` of the window falls: the
    /// byte nearest to it, and the byte of the character it is over. `None` for a node that is
    /// not a field with a box.
    pub fn field_offset_at(&self, node: NodeId, x: f32, y: f32) -> Option<(usize, usize)> {
        let state = self.state.as_ref()?;
        let index = state.tree.box_of(node)?;
        let lines = state.tree.inline[index].as_deref()?;
        let rect = state.located().placed.rect[index];
        let [top, _, _, left] = state.laid.border[index];
        let [pad_top, _, _, pad_left] = state.laid.padding[index];
        let offset = state.offset_of(index);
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
        let index = state.tree.box_of(node)?;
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
        let Some(index) = state.tree.box_of(node) else {
            return Vec::new();
        };
        let lines = state.tree.inline[index].as_deref();
        let Some(caret) = crate::controls::caret_spot(&state.snapshot, node, lines) else {
            return Vec::new();
        };
        let [pad_top, pad_right, _, pad_left] = state.laid.padding[index];
        let client = state.laid.client(index);
        let current = state.offset_of(index);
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
        self.apply_scroll_inner(request, false)
    }

    /// Like [`LayoutEngine::apply_scroll`], but defers rebuilding the [`DisplayList`] until
    /// [`LayoutEngine::ensure_display_list`] is called so scroll-triggered JS `scroll` / `rAF`
    /// updates coalesce with sticky placement into one display list per frame.
    pub fn apply_scroll_deferred(&mut self, request: &ScrollRequest) -> Vec<(NodeId, [f32; 2])> {
        self.apply_scroll_inner(request, true)
    }

    fn apply_scroll_inner(
        &mut self,
        request: &ScrollRequest,
        defer_paint: bool,
    ) -> Vec<(NodeId, [f32; 2])> {
        let Some(before) = self
            .state
            .as_ref()
            .map(|state| place::offsets(&state.tree, &state.scrollers, &state.scroller_offsets))
        else {
            return Vec::new();
        };
        match request {
            ScrollRequest::To { node, left, top } | ScrollRequest::SmoothTo { node, left, top } => {
                let current = self.scroll_offset(*node);
                self.set_scroll(
                    *node,
                    [left.unwrap_or(current[0]), top.unwrap_or(current[1])],
                    defer_paint,
                );
            }
            ScrollRequest::By { node, left, top } | ScrollRequest::SmoothBy { node, left, top } => {
                let current = self.scroll_offset(*node);
                self.set_scroll(*node, [current[0] + left, current[1] + top], defer_paint);
            }
            ScrollRequest::Reveal {
                node,
                block,
                inline,
                ..
            } => self.reveal(*node, *block, *inline, defer_paint),
        }
        let after = self.scroll_offsets();
        let mut moved: Vec<(NodeId, [f32; 2])> = after
            .into_iter()
            .filter(|(node, offset)| before.get(node) != Some(offset))
            .collect();
        moved.sort_by_key(|(node, _)| *node);
        moved
    }

    fn set_scroll(&mut self, node: NodeId, offset: [f32; 2], defer_paint: bool) {
        let Some(state) = &mut self.state else { return };
        let Some(index) = state.tree.box_of(node) else {
            return;
        };
        if !place::scrolls(&state.tree, index) {
            return;
        }
        let defer = defer_paint || state.list.is_none();
        state.scroll.insert(node, offset);
        self.scroll(defer);
        // What is kept is where the box came to rest, not where it was asked to go.
        if let Some(state) = &mut self.state {
            let offset = state.offset_of(index);
            state.scroll.insert(node, offset);
        }
    }

    /// `scrollIntoView`: scrolls the containers above `node`, innermost first, until it shows.
    fn reveal(&mut self, node: NodeId, block: Align, inline: Align, defer_paint: bool) {
        let Some(state) = &self.state else { return };
        let Some(target) = state.tree.box_of(node) else {
            return;
        };
        let tree = &state.tree;
        let mut chain = Vec::new();
        let mut root = target;
        let mut at = tree.boxes[target].parent();
        while let Some(index) = at {
            root = index;
            if tree.boxes[index].props.is_scroll_container() && Some(index) != tree.html {
                chain.push(tree.boxes[index].node);
            }
            at = tree.boxes[index].parent();
        }
        if tree.boxes[root].props.position != crate::props::Position::Fixed {
            chain.extend(tree.html.map(|html| tree.boxes[html].node));
        }
        for container in chain {
            let Some(state) = &self.state else { return };
            let Some(index) = state.tree.box_of(container) else {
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
            let current = state.offset_of(index);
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
            self.set_scroll(container, wanted, defer_paint);
        }
    }

    /// Returns `(current, clamped_target)` for `node` if it is a scroll container, without
    /// mutating scroll state (used by smooth programmatic scrolling to aim [`crate::Glides`]).
    pub fn clamped_scroll(&self, node: NodeId, wanted: [f32; 2]) -> Option<([f32; 2], [f32; 2])> {
        let state = self.state.as_ref()?;
        let index = state.tree.box_of(node)?;
        if !place::scrolls(&state.tree, index) {
            return None;
        }
        let here = state.offset_of(index);
        let (clamped, _, _) =
            place::clamp_scroll_offset(&state.tree, &state.laid, &state.scrollers, index, wanted);
        Some((here, clamped))
    }

    /// Computes each ancestor scroll container's `(container, current, clamped_target, css_smooth)`
    /// needed to reveal `node` without mutating scroll state, so smooth `scrollIntoView` and
    /// `scroll-behavior: smooth` containers can animate via [`crate::Glides`].
    pub fn plan_reveal(
        &self,
        node: NodeId,
        block: Align,
        inline: Align,
    ) -> Vec<(NodeId, [f32; 2], [f32; 2], bool)> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let Some(target) = state.tree.box_of(node) else {
            return Vec::new();
        };
        let tree = &state.tree;
        let mut chain = Vec::new();
        let mut root = target;
        let mut at = tree.boxes[target].parent();
        while let Some(index) = at {
            root = index;
            if tree.boxes[index].props.is_scroll_container() && Some(index) != tree.html {
                chain.push(index);
            }
            at = tree.boxes[index].parent();
        }
        if tree.boxes[root].props.position != crate::props::Position::Fixed {
            chain.extend(tree.html);
        }
        let placed = &state.located().placed;
        let mut shown = placed.rect[target];
        let mut out = Vec::new();
        for index in chain {
            let port = if Some(index) == tree.html {
                Rect::new(0., 0., tree.viewport.0, tree.viewport.1)
            } else {
                padding_box(tree, &state.laid, placed.rect[index], index).0
            };
            let current = state.offset_of(index);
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
            let (clamped, _, _) =
                place::clamp_scroll_offset(tree, &state.laid, &state.scrollers, index, wanted);
            let container = tree.boxes[index].node;
            let css_smooth = state
                .snapshot
                .style(container, "scroll-behavior")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("smooth"));
            shown.x -= clamped[0] - current[0];
            shown.y -= clamped[1] - current[1];
            out.push((container, current, clamped, css_smooth));
        }
        out
    }
}
