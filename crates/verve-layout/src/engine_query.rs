//! Read-only geometry queries and scroll actions on [`LayoutEngine`].

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::{
    Align, Boundary, GridTracks, LineStep, LineTarget, NodeId, OffsetBox, Rect, ResolvedLayout,
    ScrollRequest,
};

use crate::controls::field_line_step;
use crate::edit;
use crate::engine::{LayoutEngine, State};
use crate::engine_helpers::{aligned_in, layout_lines, nearest_scroll};
use crate::geometry::Geometry;
use crate::inline::Fragment;
use crate::inline::line_step::line_step;
use crate::inline::query::{self, Placement, View};
use crate::place::{self, scrollport_box};

#[cfg(test)]
mod lazy_tests;

impl LayoutEngine {
    /// Whether the boxes have been placed since the last update or scroll: what asks where they
    /// are (`rects`, sticky offsets, `scrollIntoView`) does that when first asked, so a scroll
    /// nobody asks about leaves this false.
    pub fn is_placed(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.located.get().is_some())
    }

    /// The border box of every element that has a box, in viewport coordinates (scrolling and
    /// `transform` applied).
    pub fn rects(&self) -> impl Iterator<Item = (NodeId, Rect)> + '_ {
        self.state
            .iter()
            .flat_map(|state| state.rects().iter().map(|(node, rect)| (*node, *rect)))
    }

    /// The `client*` box of an element: its padding box less reserved scrollbar gutters,
    /// relative to its border box. `None` for one with no box and an inline one.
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
        let sticky_shift = |index: usize| {
            let placed = if state.placed_fresh {
                &state.painted
            } else {
                &state.located().placed
            };
            placed
                .sticky
                .get(&(index as u32))
                .copied()
                .unwrap_or([0.; 2])
        };
        ask(&Geometry {
            snapshot: &state.snapshot,
            tree: &state.tree,
            laid: &state.laid,
            sticky_shift: &sticky_shift,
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

    /// Content-box `[width, height]` of every element establishing a CSS size container
    /// (`container-type: inline-size | size`) and of every iframe with a document, for feeding real
    /// layout widths back into `@container` and into the viewport units of the document.
    pub fn size_container_rects(&self) -> Vec<(NodeId, [f32; 2])> {
        let Some(state) = self.state.as_ref() else {
            return Vec::new();
        };
        // 匿名行盒会沿用宿主的 DOM 编号。按容器索引只取元素自己的盒，
        // 避免多次上报并让最后一段文字的宽度覆盖容器的内容宽。
        state
            .snapshot
            .styles
            .size_containers(&state.snapshot.dom)
            .filter_map(|id| {
                let index = state.tree.box_of(id)?;
                let border = state.laid.border[index];
                let padding = state.laid.padding[index];
                let size = state.laid.size[index];
                let cw = (size[0] - border[3] - border[1] - padding[3] - padding[1]).max(0.);
                let ch = (size[1] - border[0] - border[2] - padding[0] - padding[2]).max(0.);
                Some((id, [cw, ch]))
            })
            .collect()
    }

    /// Post-layout CSSOM resolved values (`width`, `height`, `margin-*`, `padding-*`, insets,
    /// `transform`, `transform-origin`, `grid-template-columns/rows`) for one rendered element.
    pub fn resolved_layout(&self, node: NodeId) -> Option<ResolvedLayout> {
        let state = self.state.as_ref()?;
        let tree = &state.tree;
        let snapshot = &state.snapshot;
        let root_fs = snapshot
            .style(snapshot.dom.html, "font-size")
            .and_then(|s| verve_dom::css::length(s, 16.))
            .unwrap_or(16.);
        let font_size = snapshot
            .style(node, "font-size")
            .and_then(|s| verve_dom::css::length(s, 16.))
            .unwrap_or(16.);
        let units = crate::value::Units::new(font_size, root_fs, tree.viewport);
        let Some(index) = tree.box_of(node) else {
            return self.resolve_without_box(state, node, &units);
        };
        let box_node = &tree.boxes[index];
        let origin = state.laid.origin[index];
        let size = state.laid.size[index];
        let border = state.laid.border[index];
        let padding = state.laid.padding[index];
        let border_box = Rect::new(origin[0], origin[1], size[0], size[1]);
        let content_w = (size[0] - border[3] - border[1] - padding[3] - padding[1]).max(0.);
        let content_h = (size[1] - border[0] - border[2] - padding[0] - padding[2]).max(0.);
        let content_box = Rect::new(
            origin[0] + border[3] + padding[3],
            origin[1] + border[0] + padding[0],
            content_w,
            content_h,
        );
        let margin = tree.taffy.layout(box_node.taffy).map_or([0.; 4], |l| {
            [l.margin.top, l.margin.right, l.margin.bottom, l.margin.left]
        });
        let (cb_padding_size, insets) = Self::box_insets(state, node, index, margin, &units);
        let transform = snapshot.style(node, "transform").and_then(|raw| {
            crate::transform::resolve_transform_property(raw, size[0], size[1], &units)
        });
        let origin_spec = snapshot
            .style(node, "transform-origin")
            .map(|raw| crate::transform::parse_transform_origin(raw, &units));
        let transform_origin = match origin_spec {
            Some([ox, oy]) => [
                ox.px + ox.percent / 100. * size[0],
                oy.px + oy.percent / 100. * size[1],
            ],
            None => [size[0] * 0.5, size[1] * 0.5],
        };
        let resolved = |tracks: &taffy::ResolvedGridTracks| GridTracks {
            sizes: tracks.sizes.clone(),
            explicit_start: tracks.explicit_start,
            explicit: tracks.explicit,
        };
        let (grid_columns, grid_rows) = if matches!(
            box_node.props.display,
            crate::props::Display::Grid | crate::props::Display::InlineGrid
        ) {
            match tree.taffy.grid_tracks(box_node.taffy) {
                Some((cols, rows)) => (Some(resolved(cols)), Some(resolved(rows))),
                None => (Some(GridTracks::default()), Some(GridTracks::default())),
            }
        } else {
            (None, None)
        };
        Some(ResolvedLayout {
            is_inline_non_replaced: false,
            border_box,
            content_box,
            margin,
            padding,
            insets,
            containing_block: cb_padding_size,
            transform,
            transform_origin,
            grid_columns,
            grid_rows,
        })
    }

    fn resolve_without_box(
        &self,
        state: &State,
        node: NodeId,
        units: &crate::value::Units,
    ) -> Option<ResolvedLayout> {
        let tree = &state.tree;
        let snapshot = &state.snapshot;
        if !snapshot.is_rendered(node) {
            return None;
        }
        let disp = snapshot.style(node, "display").unwrap_or("inline").trim();
        if matches!(disp, "none" | "contents") {
            return None;
        }
        // A row or a group of rows is as big as its cells (CSS 2.1 §17.5).
        if matches!(
            disp,
            "table-row" | "table-row-group" | "table-header-group" | "table-footer-group"
        ) && let Some(rect) = self.bounding_rect(node)
        {
            return Some(ResolvedLayout {
                border_box: rect,
                content_box: rect,
                ..ResolvedLayout::default()
            });
        }
        // Rendered inline element without a dedicated taffy box.
        let cb_box = self.nearest_box_parent(node);
        let cb = cb_box.map_or([tree.viewport.0, tree.viewport.1], |p| {
            let pad_sz = state.laid.client(p);
            let p_pad = state.laid.padding[p];
            [
                (pad_sz[0] - p_pad[3] - p_pad[1]).max(0.),
                (pad_sz[1] - p_pad[0] - p_pad[2]).max(0.),
            ]
        });
        let pos = snapshot.style(node, "position").unwrap_or("static").trim();
        let insets = if pos.eq_ignore_ascii_case("relative") {
            Some(resolve_relative_insets(snapshot, node, cb, units))
        } else if pos.eq_ignore_ascii_case("sticky") {
            let sticky_cb = sticky_scroll_container_content_size(tree, &state.laid, cb_box);
            Some(resolve_sticky_insets(snapshot, node, sticky_cb, units))
        } else {
            None
        };
        Some(ResolvedLayout {
            is_inline_non_replaced: true,
            containing_block: cb,
            insets,
            ..ResolvedLayout::default()
        })
    }

    fn box_insets(
        state: &State,
        node: NodeId,
        index: usize,
        margin: [f32; 4],
        units: &crate::value::Units,
    ) -> ([f32; 2], Option<[f32; 4]>) {
        let tree = &state.tree;
        let snapshot = &state.snapshot;
        let box_node = &tree.boxes[index];
        let origin = state.laid.origin[index];
        let size = state.laid.size[index];
        let (cb_origin, cb_padding_size, cb_content_size) = match box_node.parent() {
            Some(parent) => {
                let p_origin = state.laid.origin[parent];
                let p_border = state.laid.border[parent];
                let p_pad = state.laid.padding[parent];
                let pad_sz = state.laid.client(parent);
                let content_sz = [
                    (pad_sz[0] - p_pad[3] - p_pad[1]).max(0.),
                    (pad_sz[1] - p_pad[0] - p_pad[2]).max(0.),
                ];
                (
                    [p_origin[0] + p_border[3], p_origin[1] + p_border[0]],
                    pad_sz,
                    content_sz,
                )
            }
            None => (
                [0., 0.],
                [tree.viewport.0, tree.viewport.1],
                [tree.viewport.0, tree.viewport.1],
            ),
        };
        let insets = match box_node.props.position {
            crate::props::Position::Static => None,
            crate::props::Position::Relative => Some(resolve_relative_insets(
                snapshot,
                node,
                cb_content_size,
                units,
            )),
            crate::props::Position::Absolute | crate::props::Position::Fixed => {
                // CSSOM §4.3.2: an explicitly specified `<length-percentage>` inset resolves as
                // its own absolutized px value against the containing block's padding box even
                // when overconstrained; only `auto` sides fall back to the used layout distance.
                let used = [
                    (origin[1] - margin[0]) - cb_origin[1],
                    (cb_origin[0] + cb_padding_size[0]) - (origin[0] + size[0] + margin[1]),
                    (cb_origin[1] + cb_padding_size[1]) - (origin[1] + size[1] + margin[2]),
                    (origin[0] - margin[3]) - cb_origin[0],
                ];
                Some([
                    resolve_inset_length(snapshot.style(node, "top"), cb_padding_size[1], units)
                        .unwrap_or(used[0]),
                    resolve_inset_length(snapshot.style(node, "right"), cb_padding_size[0], units)
                        .unwrap_or(used[1]),
                    resolve_inset_length(snapshot.style(node, "bottom"), cb_padding_size[1], units)
                        .unwrap_or(used[2]),
                    resolve_inset_length(snapshot.style(node, "left"), cb_padding_size[0], units)
                        .unwrap_or(used[3]),
                ])
            }
            crate::props::Position::Sticky => {
                let sticky_cb =
                    sticky_scroll_container_content_size(tree, &state.laid, box_node.flat_parent());
                Some(resolve_sticky_insets(snapshot, node, sticky_cb, units))
            }
        };
        (cb_padding_size, insets)
    }

    fn nearest_box_parent(&self, node: NodeId) -> Option<usize> {
        let state = self.state.as_ref()?;
        let mut cur = state.snapshot.dom.flat_parent(node);
        while let Some(p) = cur {
            if let Some(idx) = state.tree.box_of(p) {
                return Some(idx);
            }
            cur = state.snapshot.dom.flat_parent(p);
        }
        None
    }

    /// One element's border box.
    pub fn rect(&self, node: NodeId) -> Option<Rect> {
        let state = self.state.as_ref()?;
        if let Some(index) = state.tree.box_of(node) {
            let placed = if state.placed_fresh {
                &state.painted
            } else {
                &state.located().placed
            };
            return Some(placed.rect[index]);
        }
        state.rects().get(&node).copied()
    }

    /// Bounding viewport rect for `node`: its own box if it has one, otherwise the union of all
    /// rendered descendants' rects (for `display: contents` or inline wrappers without their own
    /// box).
    pub fn bounding_rect(&self, node: NodeId) -> Option<Rect> {
        if let Some(rect) = self.rect(node) {
            return Some(rect);
        }
        let state = self.state.as_ref()?;
        let rects = state.rects();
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
        self.state.as_ref()?.spans().get(&node).cloned()
    }

    /// The boxes of an element that `getClientRects` lists: one for a block-level element, and
    /// for an inline element one on each line it has content on.
    pub fn client_rects(&self, node: NodeId) -> Vec<Rect> {
        match self
            .state
            .as_ref()
            .and_then(|state| state.spans().get(&node))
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
                .spans()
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

    pub(crate) fn view<'a>(&'a self, state: &'a State) -> View<'a> {
        View {
            snapshot: &state.snapshot,
            measurer: &*self.measurer,
            blocks: state.blocks(),
            ranks: &state.ranks,
        }
    }

    /// `[scrollWidth, scrollHeight]` of an element, and `None` for one with no box.
    pub fn scroll_extent(&self, node: NodeId) -> Option<[f32; 2]> {
        let state = self.state.as_ref()?;
        let index = state.tree.box_of(node)?;
        Some(
            state
                .scrollers
                .content_size(&state.tree, &state.laid, index),
        )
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
        let [top, _, _, left] = state.laid.around_lines(index);
        let offset = state.offset_of(index);
        let at = (
            x - (rect.x + left) + offset[0],
            y - (rect.y + top) + offset[1],
        );
        crate::controls::field_hit(&state.snapshot, &*self.measurer, node, lines, at)
    }

    /// 光标从 `from` 移动到视觉行的边缘或相邻行，见 [`verve_dom::LineProvider`]。
    /// `within` 是文本框或可编辑区域。
    pub fn line_step(
        &self,
        within: NodeId,
        from: Boundary,
        step: LineStep,
        x: Option<f32>,
    ) -> Option<LineTarget> {
        let state = self.state.as_ref()?;
        if from.0 != within || state.snapshot.dom.get(within)?.draft().is_none() {
            let node_of = |holder: usize| state.tree.boxes[holder].node;
            return line_step(&self.view(state), &node_of, within, from, step, x);
        }
        let lines = state.tree.inline[state.tree.box_of(within)?].as_deref()?;
        let measurer = &*self.measurer;
        let (to, x) = field_line_step(&state.snapshot, measurer, within, lines, from.1, step, x)?;
        Some((to.map(|byte| (within, byte)), x))
    }

    /// Where the rows of the list box `node` are: the top of its first row while it is not
    /// scrolled, the distance between rows, and the height of the room they show in, which is
    /// the content box. `None` for a node that is not a list box with a box.
    pub fn list_rows(&self, node: NodeId) -> Option<(f32, f32, f32)> {
        let state = self.state.as_ref()?;
        let index = state.tree.box_of(node)?;
        let pitch = crate::controls::list_pitch(&state.snapshot, &*self.measurer, node)?;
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
        let Some(caret) =
            crate::controls::caret_spot(&state.snapshot, &*self.measurer, node, lines)
        else {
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
                state.tree.viewport_rect()
            } else {
                scrollport_box(
                    &state.tree,
                    &state.laid,
                    state.located().placed.rect[index],
                    index,
                )
                .0
            };
            let shown = state.located().placed.rect[target];
            let current = state.offset_of(index);
            let back = place::scrolls_back_at(&state.tree, index);
            let (align_x, align_y) = if state.tree.boxes[index].props.writing_mode.is_vertical() {
                (block, inline)
            } else {
                (inline, block)
            };
            let wanted = [
                aligned_in(
                    align_x,
                    shown.x - port.x,
                    shown.width,
                    port.width,
                    current[0],
                    back[0],
                ),
                aligned_in(
                    align_y,
                    shown.y - port.y,
                    shown.height,
                    port.height,
                    current[1],
                    back[1],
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
        let shown = state.located().placed.rect[target];
        let first = state.tree.boxes[target].parent();
        Self::plan_scrolls(state, first, shown, |_, _| (block, inline))
    }

    /// 让一处匹配进入视野所需的滚动。已经能看到时不移动，否则放到容器中间。
    pub fn plan_reveal_match(
        &self,
        found: &crate::find::TextMatch,
    ) -> Vec<(NodeId, [f32; 2], [f32; 2])> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let Some(shown) = self.match_rects(std::slice::from_ref(found))[0] else {
            return Vec::new();
        };
        let dom = &state.snapshot.dom;
        let Some(element) = dom.flat_parent(found.start.0) else {
            return Vec::new();
        };
        let mut holder = Some(element);
        while let Some(node) = holder
            && state.tree.box_of(node).is_none()
        {
            holder = dom.flat_parent(node);
        }
        // 固定页眉会盖住视口里的文字，此时同样需要移到中间。
        let within = |node: NodeId, outer: NodeId| {
            std::iter::successors(Some(node), |at| dom.flat_parent(*at)).any(|at| at == outer)
        };
        let covered = self
            .hit_test(shown.x + shown.width / 2., shown.y + shown.height / 2.)
            .is_some_and(|hit| !within(hit, element) && !within(element, hit));
        let first = holder.and_then(|node| state.tree.box_of(node));
        Self::plan_scrolls(state, first, shown, |shown, port| {
            let inside = shown.y >= port.y && shown.y + shown.height <= port.y + port.height;
            let block = if inside && !covered {
                Align::Nearest
            } else {
                Align::Center
            };
            (block, Align::Nearest)
        })
        .into_iter()
        .map(|(node, from, to, _)| (node, from, to))
        .filter(|(_, from, to)| from != to)
        .collect()
    }

    /// 从 `first` 起由内向外计算各滚动容器的目标位置。`align` 依次返回块方向和行内方向的对齐方式。
    fn plan_scrolls(
        state: &State,
        first: Option<usize>,
        mut shown: Rect,
        align: impl Fn(Rect, Rect) -> (Align, Align),
    ) -> Vec<(NodeId, [f32; 2], [f32; 2], bool)> {
        let tree = &state.tree;
        let mut chain = Vec::new();
        let mut fixed = false;
        let mut at = first;
        while let Some(index) = at {
            if tree.boxes[index].props.is_scroll_container() && Some(index) != tree.html {
                chain.push(index);
            }
            fixed = tree.boxes[index].props.position == crate::props::Position::Fixed;
            at = tree.boxes[index].parent();
        }
        if !fixed {
            chain.extend(tree.html);
        }
        let placed = &state.located().placed;
        let mut out = Vec::new();
        for index in chain {
            let port = if Some(index) == tree.html {
                tree.viewport_rect()
            } else {
                scrollport_box(tree, &state.laid, placed.rect[index], index).0
            };
            let (block, inline) = align(shown, port);
            let current = state.offset_of(index);
            let back = place::scrolls_back_at(tree, index);
            let (align_x, align_y) = if tree.boxes[index].props.writing_mode.is_vertical() {
                (block, inline)
            } else {
                (inline, block)
            };
            let wanted = [
                aligned_in(
                    align_x,
                    shown.x - port.x,
                    shown.width,
                    port.width,
                    current[0],
                    back[0],
                ),
                aligned_in(
                    align_y,
                    shown.y - port.y,
                    shown.height,
                    port.height,
                    current[1],
                    back[1],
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

fn resolve_inset_length(raw: Option<&str>, basis: f32, units: &crate::value::Units) -> Option<f32> {
    let text = raw?.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("auto") {
        return None;
    }
    let calc =
        verve_dom::css::length_calc(text, units.font_size, units.root_font_size, &units.env)?;
    Some(calc.px + calc.percent / 100. * basis)
}

fn resolve_relative_insets(
    snapshot: &verve_dom::Snapshot,
    node: NodeId,
    cb_size: [f32; 2],
    units: &crate::value::Units,
) -> [f32; 4] {
    // CSSOM §4.3.2: for `position: relative`, explicitly specified insets resolve against the
    // containing block's content box as-is (even when both opposite sides are specified); only
    // `auto` sides resolve to the negation of their opposite side (or `0px` if both are `auto`).
    let top_raw = resolve_inset_length(snapshot.style(node, "top"), cb_size[1], units);
    let bottom_raw = resolve_inset_length(snapshot.style(node, "bottom"), cb_size[1], units);
    let left_raw = resolve_inset_length(snapshot.style(node, "left"), cb_size[0], units);
    let right_raw = resolve_inset_length(snapshot.style(node, "right"), cb_size[0], units);
    let (top, bottom) = match (top_raw, bottom_raw) {
        (Some(t), Some(b)) => (t, b),
        (Some(t), None) => (t, -t),
        (None, Some(b)) => (-b, b),
        (None, None) => (0., 0.),
    };
    let (left, right) = match (left_raw, right_raw) {
        (Some(l), Some(r)) => (l, r),
        (Some(l), None) => (l, -l),
        (None, Some(r)) => (-r, r),
        (None, None) => (0., 0.),
    };
    [top, right, bottom, left]
}

/// Nearest scroll container's content-box size for `position: sticky` percentage insets
/// (CSS Positioned Layout 3 §3.4), falling back to the viewport when none encloses the box.
fn sticky_scroll_container_content_size(
    tree: &crate::tree::BoxTree,
    laid: &crate::layout::Laid,
    start: Option<usize>,
) -> [f32; 2] {
    let mut cur = start;
    while let Some(idx) = cur {
        if tree.boxes[idx].props.is_scroll_container() {
            let pad_sz = laid.client(idx);
            let p_pad = laid.padding[idx];
            return [
                (pad_sz[0] - p_pad[3] - p_pad[1]).max(0.),
                (pad_sz[1] - p_pad[0] - p_pad[2]).max(0.),
            ];
        }
        cur = tree.boxes[idx].flat_parent();
    }
    [tree.viewport.0, tree.viewport.1]
}

fn resolve_sticky_insets(
    snapshot: &verve_dom::Snapshot,
    node: NodeId,
    cb_size: [f32; 2],
    units: &crate::value::Units,
) -> [f32; 4] {
    [
        resolve_inset_length(snapshot.style(node, "top"), cb_size[1], units).unwrap_or(f32::NAN),
        resolve_inset_length(snapshot.style(node, "right"), cb_size[0], units).unwrap_or(f32::NAN),
        resolve_inset_length(snapshot.style(node, "bottom"), cb_size[1], units).unwrap_or(f32::NAN),
        resolve_inset_length(snapshot.style(node, "left"), cb_size[0], units).unwrap_or(f32::NAN),
    ]
}
