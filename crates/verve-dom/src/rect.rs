//! The box the drawer reports for an element: `getBoundingClientRect` and friends answer from it.

/// A box, in CSS pixels from the viewport's top left.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }

    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        (right >= x
            && bottom >= y
            && (right > x || bottom > y || self.width == 0. || self.height == 0.))
            .then_some(Rect {
                x,
                y,
                width: right - x,
                height: bottom - y,
            })
    }
}

impl crate::Document {
    /// The content box the layout provider keeps for `node` (its border box less borders and
    /// padding: where a media element or a control draws itself), laid out afresh first if the
    /// document changed. A provider that does not answer it gives the border box.
    pub fn content_rect(&self, node: crate::NodeId) -> Option<Rect> {
        let hook = self.laid().box_query_hook.clone();
        if let Some(hook) = hook
            && let crate::BoxAnswer::Rect(found) = hook(crate::BoxQuery::Content(node))
        {
            return found;
        }
        self.rect(node)
    }

    /// The box the layout provider (or the drawer, through [`Document::set_layout`](crate::Document::set_layout))
    /// keeps for `node`, laid out afresh first if the document changed: `None` for a node with no box.
    pub fn rect(&self, node: crate::NodeId) -> Option<Rect> {
        let (box_hook, svg_hook) = {
            let state = self.laid();
            if let Some(rect) = state.rects.get(&node).copied() {
                return Some(rect);
            }
            let svg = state
                .dom
                .get(node)
                .is_some_and(|n| {
                    n.namespace == crate::dom::Namespace::Svg && n.tag() != Some("svg")
                })
                .then(|| state.svg_hook.clone())
                .flatten();
            (state.box_query_hook.clone(), svg)
        };
        if let Some(hook) = box_hook
            && let crate::BoxAnswer::Rect(Some(rect)) = hook(crate::BoxQuery::Rect(node))
        {
            return Some(rect);
        }
        svg_hook.and_then(|hook| hook(node).client)
    }
}
