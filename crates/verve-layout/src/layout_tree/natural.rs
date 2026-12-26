//! The size of replaced boxes whose height is a percentage. That is no height at all in a box of
//! no definite height (CSS Sizing 3 §5.2.1), which only layout can tell, so their size is found
//! while they are laid out and not written in their style.

use taffy::{BoxSizing, Dimension, LayoutInput, NodeId, RequestedAxis, Size, SizingMode, Style};

use super::LayoutTree;
use crate::props::default_svg_box;

/// What a replaced box is by itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Natural {
    /// Its width and height with no size given. `None` for a drawing that has a ratio and nothing
    /// else, which fills the width it is offered.
    pub size: Option<[f32; 2]>,
    /// Its width over its height.
    pub ratio: Option<f32>,
    /// Whether the ratio is of its border box and not of its content.
    pub is_border_box: bool,
}

impl Natural {
    /// The content size of the box in a layout: `around` is its padding and border, and `resolve`
    /// makes a length of one of its sizes if the length it is a share of is known.
    fn content(
        &self,
        style: &Style,
        inputs: &LayoutInput,
        around: Size<f32>,
        resolve: impl Fn(Dimension, Option<f32>) -> Option<f32>,
    ) -> Size<f32> {
        let (basis, known) = (inputs.parent_size, inputs.known_dimensions);
        let is_inherent = inputs.sizing_mode == SizingMode::InherentSize;
        let inner = |given: Dimension, share: Option<f32>, around: f32| {
            let given = resolve(given, share)?;
            let is_border_box = style.box_sizing == BoxSizing::BorderBox;
            Some((given - if is_border_box { around } else { 0. }).max(0.))
        };
        let width = known.width.map(|width| (width - around.width).max(0.));
        let width = width
            .or_else(|| inner(style.size.width, basis.width, around.width).filter(|_| is_inherent));
        let height = known.height.map(|height| (height - around.height).max(0.));
        let height = height.or_else(|| {
            inner(style.size.height, basis.height, around.height).filter(|_| is_inherent)
        });
        let extra = if self.is_border_box {
            around
        } else {
            Size::ZERO
        };
        let wide = |height: f32| {
            let ratio = self.ratio?;
            Some(((height + extra.height) * ratio - extra.width).max(0.))
        };
        let high = |width: f32| {
            let ratio = self.ratio.filter(|ratio| *ratio > 0.)?;
            Some(((width + extra.width) / ratio - extra.height).max(0.))
        };
        let [own_width, own_height] = self.size.unwrap_or_else(|| {
            let margin = |side: taffy::LengthPercentageAuto| {
                resolve(Dimension::from(side), basis.width).unwrap_or(0.)
            };
            let room = inputs.available_space.width.into_option();
            let room = room.or(basis.width).map(|room| {
                let margins = margin(style.margin.left) + margin(style.margin.right);
                (room - margins - around.width).max(0.)
            });
            match room.and_then(|width| Some([width, high(width)?])) {
                Some(filled) => filled,
                None => default_svg_box(self.ratio.unwrap_or(2.)),
            }
        });
        let [width, height] = match (width, height) {
            (Some(width), Some(height)) => [width, height],
            (Some(width), None) => [width, high(width).unwrap_or(own_height)],
            (None, Some(height)) => [wide(height).unwrap_or(own_width), height],
            (None, None) if self.ratio.is_some() && own_width > 0. && own_height > 0. => {
                // 内容测量时仅传递另一轴的约束；主轴限制由父布局在分配空间时应用。
                let limits = |size: Size<Dimension>| {
                    [
                        inner(size.width, basis.width, around.width)
                            .filter(|_| is_inherent || inputs.axis == RequestedAxis::Vertical),
                        inner(size.height, basis.height, around.height)
                            .filter(|_| is_inherent || inputs.axis == RequestedAxis::Horizontal),
                    ]
                };
                crate::layout::constrain(
                    [own_width, own_height],
                    limits(style.min_size),
                    limits(style.max_size),
                )
            }
            (None, None) => [own_width, own_height],
        };
        Size { width, height }
    }
}

impl<NodeContext> LayoutTree<NodeContext> {
    /// Says what the replaced box `node` is by itself, if its size is to be found in layout.
    pub(crate) fn set_natural(&mut self, node: NodeId, natural: Option<Natural>) {
        let key = usize::from(node) as u32;
        let was = match natural {
            Some(natural) => self.naturals.insert(key, natural),
            None => self.naturals.remove(&key),
        };
        if was != natural {
            let _ = self.mark_dirty(node);
        }
    }

    /// The content size of a replaced box whose size layout finds; `None` for any other box.
    pub(super) fn natural_content(&self, index: usize, inputs: &LayoutInput) -> Option<Size<f32>> {
        let natural = self.naturals.get(&(index as u32))?;
        let style = &*self.nodes[index].style;
        let around = self.around(style, inputs.parent_size.width);
        Some(natural.content(style, inputs, around, |given, share| {
            self.resolve_share(given, share)
        }))
    }

    /// The size of the border box of such a box that holds other boxes, which do not decide it: a
    /// frame with a document in it.
    pub(super) fn natural_box(&self, index: usize, inputs: &LayoutInput) -> Option<Size<f32>> {
        let content = self.natural_content(index, inputs)?;
        let style = &*self.nodes[index].style;
        let basis = inputs.parent_size;
        let around = self.around(style, basis.width);
        let limit = |given: Dimension, share: Option<f32>, around: f32| {
            let given = self.resolve_share(given, share)?;
            let is_content_box = style.box_sizing == BoxSizing::ContentBox;
            Some(given + if is_content_box { around } else { 0. })
        };
        let held = |size: f32, known: Option<f32>, [min, max]: [Option<f32>; 2], around: f32| {
            let size = known.unwrap_or(size + around);
            if known.is_some() || inputs.sizing_mode == SizingMode::ContentSize {
                return size;
            }
            let size = max.map_or(size, |max| size.min(max));
            min.map_or(size, |min| size.max(min)).max(around)
        };
        let (min, max, known) = (style.min_size, style.max_size, inputs.known_dimensions);
        let widths = [min.width, max.width].map(|given| limit(given, basis.width, around.width));
        let heights =
            [min.height, max.height].map(|given| limit(given, basis.height, around.height));
        Some(Size {
            width: held(content.width, known.width, widths, around.width),
            height: held(content.height, known.height, heights, around.height),
        })
    }

    /// The padding and the border of a box on both sides of each axis, in one of `basis` width.
    fn around(&self, style: &Style, basis: Option<f32>) -> Size<f32> {
        let side = |given: taffy::LengthPercentage| {
            self.resolve_compact(given.into_raw(), basis.unwrap_or(0.))
                .unwrap_or(0.)
        };
        let (padding, border) = (&style.padding, &style.border);
        Size {
            width: side(padding.left)
                + side(padding.right)
                + side(border.left)
                + side(border.right),
            height: side(padding.top)
                + side(padding.bottom)
                + side(border.top)
                + side(border.bottom),
        }
    }

    /// A length, or a share of `share` if that is known.
    fn resolve_share(&self, given: Dimension, share: Option<f32>) -> Option<f32> {
        let raw = given.into_raw();
        if raw.tag() == taffy::CompactLength::LENGTH_TAG {
            return Some(raw.value());
        }
        self.resolve_relative_compact(raw, share?)
    }
}
