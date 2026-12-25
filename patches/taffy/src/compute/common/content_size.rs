//! Generic CSS content size code that is shared between all CSS algorithms.
use crate::geometry::{Point, Rect, Size};
use crate::style::Overflow;
use crate::tree::Layout;
use crate::util::sys::f32_max;

/// The edges a container's content is measured from: those it scrolls away from. What is before
/// them cannot be scrolled to, and is no part of the content size (CSS Overflow 3 §2.2).
#[derive(Clone, Copy)]
pub(crate) struct ContentEdges {
    /// The border box size of the container.
    pub container: Size<f32>,
    /// The borders of the container.
    pub border: Rect<f32>,
    /// The room its scrollbars take up: to the right or, in a right-to-left container, to the
    /// left; and at the bottom.
    pub scrollbars: Rect<f32>,
    /// The axes on which the content starts at the right and at the bottom edge.
    pub reversed: Point<bool>,
    /// Whether the container is a scroll container.
    pub scrolls: bool,
}

impl ContentEdges {
    /// How far the near edge of the box of `size` at `location` is from the container's edges.
    fn distance(&self, location: Point<f32>, size: Size<f32>) -> Point<f32> {
        let (container, border, bars) = (self.container, self.border, self.scrollbars);
        Point {
            x: if self.reversed.x {
                container.width - (location.x + size.width) - border.right - bars.right
            } else {
                location.x - border.left - bars.left
            },
            y: if self.reversed.y {
                container.height - (location.y + size.height) - border.bottom - bars.bottom
            } else {
                location.y - border.top - bars.top
            },
        }
    }
}

/// How far the content of a container goes from its [`ContentEdges`].
#[derive(Clone, Copy)]
pub(crate) struct ContentExtent {
    /// Its children's border boxes, and what overflows those.
    reached: Size<f32>,
    /// The margin boxes of its in-flow children, as they are before a relative offset.
    in_flow: Size<f32>,
}

impl ContentExtent {
    /// The extent of a container with nothing in it.
    pub const ZERO: Self = Self { reached: Size::ZERO, in_flow: Size::ZERO };

    /// Counts a child whose place does not make room for the container's end padding: one that is
    /// out of flow.
    pub fn add(&mut self, edges: &ContentEdges, child: &Layout, overflow: Point<Overflow>) {
        #[cfg(feature = "content_size")]
        let content = child.content_size;
        #[cfg(not(feature = "content_size"))]
        let content = child.size;
        let reach = Size {
            width: match overflow.x {
                Overflow::Visible => f32_max(child.size.width, content.width),
                _ => child.size.width,
            },
            height: match overflow.y {
                Overflow::Visible => f32_max(child.size.height, content.height),
                _ => child.size.height,
            },
        };
        let from = edges.distance(child.location, child.size);
        let to = Point { x: from.x + reach.width, y: from.y + reach.height };
        // A box with no area overflows nothing, and neither does one a scroll container has no
        // area of because it is all before its edges.
        let hidden = if edges.scrolls {
            to.x <= f32_max(from.x, 0.0) || to.y <= f32_max(from.y, 0.0)
        } else {
            reach.width <= 0.0 || reach.height <= 0.0
        };
        if !hidden {
            self.reached = self.reached.f32_max(Size { width: to.x, height: to.y });
        }
    }

    /// Counts an in-flow child, which `offset` moved from where it lies in the flow.
    pub fn add_in_flow(&mut self, edges: &ContentEdges, child: &Layout, overflow: Point<Overflow>, offset: Point<f32>) {
        self.add(edges, child, overflow);
        let lies = Point { x: child.location.x - offset.x, y: child.location.y - offset.y };
        self.add_flow_box(edges, lies, child.size, child.margin);
    }

    /// Counts a box in the flow with its margins: the end padding of the container comes after it.
    pub fn add_flow_box(&mut self, edges: &ContentEdges, location: Point<f32>, size: Size<f32>, margin: Rect<f32>) {
        let from = edges.distance(location, size);
        self.in_flow = self.in_flow.f32_max(Size {
            width: from.x + size.width + if edges.reversed.x { margin.left } else { margin.right },
            height: from.y + size.height + if edges.reversed.y { margin.top } else { margin.bottom },
        });
    }

    /// Moves the in-flow content down by `offset`: its children are to be counted again, by
    /// [`ContentExtent::add`].
    pub fn move_flow(&mut self, offset: f32) {
        self.in_flow.height += offset;
        self.reached = Size::ZERO;
    }

    /// Counts in-flow content that ends at `bottom`, from the top edge of the container.
    pub fn add_flow_end(&mut self, edges: &ContentEdges, bottom: f32) {
        self.in_flow.height = f32_max(self.in_flow.height, bottom - edges.border.top);
    }

    /// The content size of the container. In a scroll container `padding` comes after the content
    /// that is in flow, so that the end of it can be scrolled to as the start of it can.
    pub fn content_size(self, edges: &ContentEdges, padding: Rect<f32>) -> Size<f32> {
        if !edges.scrolls {
            return self.reached;
        }
        self.reached.f32_max(Size {
            width: self.in_flow.width + if edges.reversed.x { padding.left } else { padding.right },
            height: self.in_flow.height + if edges.reversed.y { padding.top } else { padding.bottom },
        })
    }
}
