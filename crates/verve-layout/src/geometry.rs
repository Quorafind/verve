//! What `client*`, `offsetTop`, `offsetLeft`, `offsetWidth`, `offsetHeight` and `offsetParent`
//! answer for one element, in layout coordinates: where it is before scrolling and `transform`,
//! and which ancestor its offsets are from. Nothing is kept per layout: a script's read asks for
//! the element it reads, and the answer is worked out from the boxes then.
//!
//! The rules are CSSOM View's as Electron 39.8.10 (Chromium 142) answers them: a `transform`,
//! `filter`, `perspective`, `will-change: transform` or `contain: layout` ancestor is an
//! `offsetParent` like a positioned one, a sticky box's push is in `offsetTop` and a scroll is
//! not, an inline element is at its first line fragment and as big as all of them, a row is as big
//! as its cells, a table's `clientWidth` takes its border in, and the `<body>` is at 0.

use std::collections::HashMap;
use std::sync::OnceLock;

use verve_dom::{NodeId, OffsetBox, Rect, Snapshot};

use crate::layout::Laid;
use crate::props::{Display, Position};
use crate::tree::BoxTree;

/// What the answers are worked out from: the boxes as laid out, how far the sticky ones are pushed,
/// and the lines of each inline element in layout coordinates.
pub(crate) struct Geometry<'a> {
    pub snapshot: &'a Snapshot,
    pub tree: &'a BoxTree,
    pub laid: &'a Laid,
    pub sticky_shift: &'a dyn Fn(usize) -> [f32; 2],
    /// The lines of each inline element in layout coordinates, worked out by `fill` when first
    /// wanted: most reads are of boxes.
    pub lines: &'a OnceLock<HashMap<NodeId, Vec<Rect>>>,
    pub fill: &'a dyn Fn() -> HashMap<NodeId, Vec<Rect>>,
}

impl Geometry<'_> {
    /// The `client*` box of an element: its padding box less reserved scrollbars,
    /// relative to its border box. The root element's is the viewport, a table's
    /// takes in its border, and a row's is the row. `None` for an element with no box and an inline
    /// one.
    pub(crate) fn client(&self, node: NodeId) -> Option<Rect> {
        let tree = self.tree;
        let Some(index) = tree.box_of(node) else {
            let span = self
                .display_is_table_part(node)
                .then(|| self.cells(node))
                .flatten()?;
            return Some(Rect::new(0., 0., span.width, span.height));
        };
        let [top, _, _, left] = self.laid.border[index];
        if Some(index) == tree.html {
            return Some(Rect::new(left, top, tree.viewport.0, tree.viewport.1));
        }
        let [width, height] = if tree.boxes[index].props.display == Display::Table {
            self.laid.size[index]
        } else {
            self.laid.client(index)
        };
        let [gutter_top, _, _, gutter_left] = self.laid.gutters(index);
        Some(Rect::new(
            left + gutter_left,
            top + gutter_top,
            width,
            height,
        ))
    }

    /// An element's place for `offset*`; `None` for one with no box and nothing on a line (it
    /// reads 0 and has no parent).
    pub(crate) fn offset(&self, node: NodeId) -> Option<OffsetBox> {
        if let Some(index) = self.tree.box_of(node) {
            return Some(self.of_box(index));
        }
        let (rect, contained) = match self
            .lines()
            .get(&node)
            .and_then(|lines| lines.split_first())
        {
            Some((first, rest)) => {
                let all = rest.iter().fold(*first, |all, line| all.union(line));
                (Rect::new(first.x, first.y, all.width, all.height), true)
            }
            None => (self.unboxed(node)?, true),
        };
        Some(self.relative(self.parent_of(node), rect, contained))
    }

    fn lines(&self) -> &HashMap<NodeId, Vec<Rect>> {
        self.lines.get_or_init(self.fill)
    }

    /// The place of an element that is rendered but has neither a box nor a line: a row or a
    /// group of rows is as big as its cells, an inline element is as big as what is in it, and
    /// with nothing in it a point in the content box of the box it is in.
    fn unboxed(&self, node: NodeId) -> Option<Rect> {
        let dom = &self.snapshot.dom;
        let display = self.snapshot.style(node, "display").unwrap_or("inline");
        if !self.snapshot.is_rendered(node) || matches!(display, "none" | "contents") {
            return None;
        }
        let table_part = self.display_is_table_part(node);
        let found = if table_part {
            self.cells(node)
        } else {
            self.spanning(node)
        };
        found.or_else(|| {
            let holder = self.nearest_box(dom.flat_parent(node)?)?;
            let [top, _, _, left] = self.laid.border[holder];
            let [pad_top, _, _, pad_left] = self.laid.padding[holder];
            let at = self.laid.origin[holder];
            Some(Rect::new(
                at[0] + left + pad_left,
                at[1] + top + pad_top,
                0.,
                0.,
            ))
        })
    }

    /// The box `node` or its nearest ancestor makes.
    fn nearest_box(&self, node: NodeId) -> Option<usize> {
        let dom = &self.snapshot.dom;
        let mut at = Some(node);
        while let Some(found) = at {
            if let Some(index) = self.tree.box_of(found) {
                return Some(index);
            }
            at = dom.flat_parent(found);
        }
        None
    }

    fn display_is_table_part(&self, node: NodeId) -> bool {
        self.snapshot
            .style(node, "display")
            .is_some_and(|display| display.starts_with("table-"))
    }

    /// The bounding box, in layout coordinates, of the boxes and lines of what is under `node` in
    /// the flat tree.
    fn spanning(&self, node: NodeId) -> Option<Rect> {
        let dom = &self.snapshot.dom;
        let mut all: Option<Rect> = None;
        let mut take = |rect: Rect| all = Some(all.map_or(rect, |all| all.union(&rect)));
        let mut pending = dom.flat_children(node);
        while let Some(below) = pending.pop() {
            match self.tree.box_of(below) {
                Some(index) => take(self.border_box(index)),
                None => pending.extend(dom.flat_children(below)),
            }
            self.lines()
                .get(&below)
                .into_iter()
                .flatten()
                .for_each(|line| take(*line));
        }
        all
    }

    /// The bounding box of the cells of a row, or of the rows of a row group.
    fn cells(&self, node: NodeId) -> Option<Rect> {
        let dom = &self.snapshot.dom;
        let mut all: Option<Rect> = None;
        let mut pending = dom.flat_children(node);
        while let Some(child) = pending.pop() {
            match self.tree.box_of(child) {
                Some(index) => {
                    let rect = self.border_box(index);
                    all = Some(all.map_or(rect, |all| all.union(&rect)));
                }
                None if self.display_is_table_part(child) => {
                    pending.extend(dom.flat_children(child))
                }
                None => {}
            }
        }
        all
    }

    fn border_box(&self, index: usize) -> Rect {
        let [x, y] = self.laid.origin[index];
        let [width, height] = self.laid.size[index];
        Rect::new(x, y, width, height)
    }

    fn of_box(&self, index: usize) -> OffsetBox {
        let node = &self.tree.boxes[index];
        let [width, height] = self.laid.size[index];
        let dom = &self.snapshot.dom;
        let at = self.laid.origin[index];
        if node.node == dom.html {
            return OffsetBox {
                parent: None,
                rect: Rect::new(at[0], at[1], width, height),
            };
        }
        if node.node == dom.body {
            return OffsetBox {
                parent: None,
                rect: Rect::new(0., 0., width, height),
            };
        }
        // 只有粘性盒本身的偏移包含吸附位移。子孙仍按布局坐标计算，
        // 滚动后读取它们或 client* 时不需要重建整页的视口位置表。
        let pushed = if node.props.position == Position::Sticky {
            (self.sticky_shift)(index)
        } else {
            [0.; 2]
        };
        let rect = Rect::new(at[0] + pushed[0], at[1] + pushed[1], width, height);
        let parent = if node.props.position == Position::Fixed {
            self.fixed_parent(node.node, node.parent())
        } else {
            self.parent_of(node.node)
        };
        let contained = node.parent().is_some();
        self.relative(parent, rect, contained)
    }

    /// `rect`, in layout coordinates, made relative to the padding edge of `parent`. What the
    /// `<body>` is the parent of is from the `<body>`'s border box when that is positioned, and
    /// else from the root element's when it is in the flow of the root element; what is placed in
    /// the initial containing block (`contained` is false) is from the document's origin.
    fn relative(&self, parent: Option<NodeId>, rect: Rect, contained: bool) -> OffsetBox {
        let tree = self.tree;
        let origin = |index: usize| self.laid.origin[index];
        let base = match parent.and_then(|parent| Some((parent, tree.box_of(parent)?))) {
            Some((parent, index)) if parent == self.snapshot.dom.body => {
                let positioned = tree.boxes[index].props.position.is_positioned();
                match tree.html.filter(|_| contained && !positioned) {
                    Some(html) => origin(html),
                    None if positioned => origin(index),
                    None => [0.; 2],
                }
            }
            Some((_, index)) => {
                let [top, _, _, left] = self.laid.border[index];
                [origin(index)[0] + left, origin(index)[1] + top]
            }
            None => [0.; 2],
        };
        OffsetBox {
            parent,
            rect: Rect::new(rect.x - base[0], rect.y - base[1], rect.width, rect.height),
        }
    }

    /// The `offsetParent` of a fixed box: none in the viewport. In a transformed ancestor (its
    /// containing block, `container`) it is that ancestor when the element can see it, and else
    /// what is found above it; the root element, which is never one, is passed over.
    fn fixed_parent(&self, node: NodeId, container: Option<usize>) -> Option<NodeId> {
        let holder = self.tree.boxes[container?].node;
        if holder == self.snapshot.dom.html {
            return self.parent_of(node);
        }
        if self.sees(node, holder) {
            return Some(holder);
        }
        self.climb(node, self.snapshot.dom.flat_parent(holder))
    }

    /// The `offsetParent` of an element that is not fixed.
    fn parent_of(&self, node: NodeId) -> Option<NodeId> {
        self.climb(node, self.snapshot.dom.flat_parent(node))
    }

    /// The first of `from` and what is above it in the flat tree that is an `offsetParent` of
    /// `node`: it has a box and is the `<body>`, is positioned or holds fixed boxes, or is a `td`,
    /// `th` or `table` for an element that is not positioned. An ancestor in a shadow tree that the
    /// element is not in or under is passed over.
    fn climb(&self, node: NodeId, from: Option<NodeId>) -> Option<NodeId> {
        let dom = &self.snapshot.dom;
        let is_static = self.tree.box_of(node).map_or_else(
            || {
                self.snapshot
                    .style(node, "position")
                    .is_none_or(|position| position == "static")
            },
            |index| self.tree.boxes[index].props.position == Position::Static,
        );
        let mut at = from;
        while let Some(ancestor) = at {
            if let Some(index) = self.tree.box_of(ancestor) {
                let props = &self.tree.boxes[index].props;
                let tag = dom.get(ancestor).and_then(|found| found.tag());
                let cell = is_static && matches!(tag, Some("td" | "th" | "table"));
                let makes_one = ancestor == dom.body
                    || props.position.is_positioned()
                    || props.contains_fixed
                    || cell;
                if makes_one && self.sees(node, ancestor) {
                    return Some(ancestor);
                }
            }
            at = dom.flat_parent(ancestor);
        }
        None
    }

    /// Whether `ancestor` is in the tree of `node` or in one that holds it, shadow trees included.
    fn sees(&self, node: NodeId, ancestor: NodeId) -> bool {
        let dom = &self.snapshot.dom;
        let wanted = dom.root_of(ancestor);
        let mut root = dom.root_of(node);
        loop {
            if root == wanted {
                return true;
            }
            match dom.shadow_host(root) {
                Some(host) => root = dom.root_of(host),
                None => return false,
            }
        }
    }
}
