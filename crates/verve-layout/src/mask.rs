//! CSS masks: `mask-image` and its longhands, read from a box's computed style and laid out for
//! the box's size as [`MaskItem`]s.
//!
//! A mask layer is placed the way a background layer is (see [`crate::background`]): its picture
//! or gradient becomes the same [`Fill`]s, and the painters draw them to find how much of the box
//! shows. `mask-origin` and `mask-clip` start from the border box, not the padding box; layers
//! combine with `mask-composite` and `mask-mode: luminance` reads the colour instead of the alpha.

use verve_dom::css::Style;
use verve_dom::{NodeId, Rect, Snapshot};

use crate::background::{Layer, MASK_PROPS, nth, read_prefixed};
use crate::display_list::{Fill, RasterSpec, Rgba};
use crate::effects::ClipPathShape;
use crate::paint_style::fill_of;
use crate::value::{Units, split_outside};

/// How a mask layer combines with the layers under it (`mask-composite`, and Chromium's
/// `-webkit-mask-composite` keywords for the same).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Composite {
    /// The layer over the others (`add`, `source-over`).
    Add,
    /// The layer where the others are not (`subtract`, `source-out`).
    Subtract,
    /// The layer where the others are too (`intersect`, `source-in`).
    Intersect,
    /// Where one of the two is (`exclude`, `xor`).
    Exclude,
    /// The others where the layer is not (`destination-out`).
    DestinationOut,
}

impl Composite {
    fn parse(word: &str) -> Composite {
        match word.trim() {
            "subtract" | "source-out" => Composite::Subtract,
            "intersect" | "source-in" => Composite::Intersect,
            "exclude" | "xor" => Composite::Exclude,
            "destination-out" => Composite::DestinationOut,
            _ => Composite::Add,
        }
    }
}

/// One layer of a mask, placed in a box: what draws it, and how it combines.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskLayer {
    /// Back to front, in the box's own coordinates, like a background's.
    pub fills: Vec<Fill>,
    /// With the layers under it.
    pub composite: Composite,
    /// Whether the mask is the layer's luminance (`mask-mode: luminance`) and not its alpha.
    pub luminance: bool,
}

/// What a mask covers and is made of: the items between [`crate::PaintItem::PushMask`] and its
/// pop show only where it does.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskItem {
    /// The border box of the masked box, in the space of the frame it is in.
    pub bounds: Rect,
    /// The scroll containers the box is in: where it is in the window moves with them.
    pub scrolls: Vec<NodeId>,
    /// The first layer is on top, as in CSS. No layers is a mask that shows nothing (unless
    /// `clip_shape` is set).
    pub layers: Vec<MaskLayer>,
    /// Optional geometric `clip-path` (`polygon()`, `circle()`, `ellipse()`, `path()`) mask.
    pub clip_shape: Option<ClipPathShape>,
}

impl MaskItem {
    pub(crate) fn from_clip_shape(
        bounds: Rect,
        scrolls: Vec<NodeId>,
        shape: ClipPathShape,
    ) -> Self {
        Self {
            bounds,
            scrolls,
            layers: Vec::new(),
            clip_shape: Some(shape),
        }
    }
}

/// The mask of a box as its style says, before the box has a size.
#[derive(Clone, Debug)]
pub(crate) struct MaskStyle {
    /// Top first, with the position each had in `mask-image` for the layers that arrived.
    layers: Vec<(Layer, Composite, bool)>,
}

impl MaskStyle {
    /// The mask of `style`, if its `mask-image` names a picture or a gradient. A picture that has
    /// not arrived is a layer that shows nothing.
    pub(crate) fn read(
        snapshot: &Snapshot,
        style: Option<&Style>,
        color: Rgba,
        units: &Units,
    ) -> Option<MaskStyle> {
        let style = style?;
        let value = style.get("mask-image")?;
        if !value.contains("url(") && !value.contains("gradient(") {
            return None;
        }
        let list = |property: &str| -> Vec<&str> {
            style
                .get(property)
                .map(|value| split_outside(value, ','))
                .unwrap_or_default()
        };
        let (composites, modes) = (list("mask-composite"), list("mask-mode"));
        let layers = read_prefixed(
            snapshot,
            Some(style),
            color,
            units,
            &MASK_PROPS,
            "border-box",
        )
        .into_iter()
        .map(|(index, layer)| {
            (
                layer,
                Composite::parse(nth(&composites, index, "add")),
                nth(&modes, index, "match-source").trim() == "luminance",
            )
        })
        .collect();
        Some(MaskStyle { layers })
    }

    /// The mask for a box of `size` at `at` with these `border` widths and `padding` (top, right,
    /// bottom, left), inside `scrolls`.
    pub(crate) fn item(
        &self,
        (at, size): ([f32; 2], [f32; 2]),
        (border, padding): ([f32; 4], [f32; 4]),
        scrolls: Vec<NodeId>,
        rasters: &mut Vec<RasterSpec>,
    ) -> MaskItem {
        let layers = self
            .layers
            .iter()
            .map(|(layer, composite, luminance)| {
                let fills = match layer {
                    Layer::Gradient(gradient) => vec![fill_of(gradient, size, rasters)],
                    Layer::Picture(picture) => picture
                        .fill(size, border, padding, (size[0], size[1]))
                        .into_iter()
                        .collect(),
                };
                MaskLayer {
                    fills,
                    composite: *composite,
                    luminance: *luminance,
                }
            })
            .collect();
        MaskItem {
            bounds: Rect::new(at[0], at[1], size[0], size[1]),
            scrolls,
            layers,
            clip_shape: None,
        }
    }
}
