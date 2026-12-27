//! CSS masks: `mask-image` and its longhands, read from a box's computed style and laid out for
//! the box's size as [`MaskItem`]s.
//!
//! A mask layer is placed the way a background layer is (see [`crate::background`]): its picture
//! or gradient becomes the same [`Fill`]s, and the painters draw them to find how much of the box
//! shows. `mask-origin` and `mask-clip` start from the border box, not the padding box; layers
//! combine with `mask-composite` and `mask-mode: luminance` reads the colour instead of the alpha.

use std::sync::Arc;

use verve_dom::css::Style;
use verve_dom::{NodeId, Rect, Snapshot};

use crate::background::{Layer, MASK_PROPS, nth, read_prefixed};
use crate::display_list::{Fill, RasterSpec, Rgba, VectorSpec};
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

/// One parsed mask layer source: either a CSS gradient/image layer or a same-document SVG `<mask>`.
#[derive(Clone, Debug)]
enum MaskSource {
    Css(Layer),
    SvgMask { id: String, defs: String },
}

/// The mask of a box as its style says, before the box has a size.
#[derive(Clone, Debug)]
pub(crate) struct MaskStyle {
    /// Top first, with the position each had in `mask-image` for the layers that arrived.
    layers: Vec<(MaskSource, Composite, bool)>,
}

impl MaskStyle {
    pub(crate) fn has_svg_mask(&self) -> bool {
        self.layers
            .iter()
            .any(|(source, _, _)| matches!(source, MaskSource::SvgMask { .. }))
    }

    /// The mask of `style`, if its `mask-image` names a picture, gradient, or same-document SVG
    /// `<mask>` (`url(#id)`). A picture that has not arrived is a layer that shows nothing.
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
        let css_layers: std::collections::HashMap<usize, Layer> = read_prefixed(
            snapshot,
            Some(style),
            color,
            units,
            &MASK_PROPS,
            "border-box",
        )
        .into_iter()
        .collect();
        let raw_layers = split_outside(value, ',');
        let mut layers = Vec::new();
        for (index, raw) in raw_layers.iter().enumerate() {
            let composite = Composite::parse(nth(&composites, index, "add"));
            let mode = nth(&modes, index, "match-source");
            if let Some(id) = crate::svg::extract_fragment_id(raw, &snapshot.base_url)
                && let Some(defs) = crate::svg::write_mask_defs(snapshot, &id, mode)
            {
                layers.push((MaskSource::SvgMask { id, defs }, composite, false));
            } else if let Some(layer) = css_layers.get(&index) {
                layers.push((
                    MaskSource::Css(layer.clone()),
                    composite,
                    mode.trim() == "luminance",
                ));
            }
        }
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
        vectors: &mut Vec<VectorSpec>,
    ) -> MaskItem {
        let layers = self
            .layers
            .iter()
            .map(|(source, composite, luminance)| {
                let fills = match source {
                    MaskSource::Css(Layer::Gradient(gradient)) => {
                        vec![fill_of(gradient, size, rasters)]
                    }
                    MaskSource::Css(Layer::Picture(picture)) => picture
                        .fill(size, border, padding, (size[0], size[1]))
                        .into_iter()
                        .collect(),
                    MaskSource::SvgMask { id, defs } if size[0] > 0. && size[1] > 0. => {
                        let (w, h) = (size[0], size[1]);
                        let svg = format!(
                            "<svg xmlns=\"http://www.w3.org/2000/svg\" \
                             xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
                             width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\
                             {defs}\
                             <rect x=\"0\" y=\"0\" width=\"{w}\" height=\"{h}\" fill=\"#fff\" \
                              mask=\"url(#{id})\"/>\
                             </svg>"
                        );
                        let key = crate::svg::key_of(&svg);
                        if !vectors.iter().any(|spec| spec.key == key) {
                            vectors.push(VectorSpec {
                                key,
                                source: Arc::from(svg.into_bytes()),
                            });
                        }
                        let area = Rect::new(0., 0., w, h);
                        vec![Fill::Picture {
                            image: key,
                            area,
                            tile: area,
                            step: [w, h],
                            count: [1, 1],
                            frame: 0,
                            fixed: false,
                        }]
                    }
                    MaskSource::SvgMask { .. } => Vec::new(),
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
