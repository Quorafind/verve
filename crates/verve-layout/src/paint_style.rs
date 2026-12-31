//! What a box looks like, read from its computed style: backgrounds, border, corner radii,
//! shadows and outline.
//!
//! Sizes that depend on the box (a `50%` radius, a gradient's line) are kept as the style gave
//! them and resolved when the box has its final size, in [`Paint::radii`] and [`Paint::fills`].

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use verve_dom::css::{PseudoElement, ScrollbarPart, Style, color_with, length_calc};
use verve_dom::{NodeId, Rect, Snapshot};

use crate::background::{Layer, read_layers};
use crate::display_list::{
    Border, BorderLine, Fill, ImageKey, RasterSpec, Rgba, ScrollbarStyle, ScrollbarWidth, Shadow,
};
use crate::effects::{BlendMode, BorderImageSpec, ClipShapeSpec, FilterOp, parse_filters};
use crate::gradient::{Gradient, gradient_line};
use crate::mask::MaskStyle;
use crate::shadow;
use crate::value::{Dim, Units, call_arguments, length_percent, pixels, words};

/// Set in the `ImageKey` of a rasterised gradient.
pub(crate) const RASTER_KEY_BIT: u64 = 1 << 63;

const RADIUS_CORNERS: [&str; 4] = [
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
];
const BORDER_SIDES: [(&str, &str, &str); 4] = [
    ("border-top-style", "border-top-width", "border-top-color"),
    (
        "border-right-style",
        "border-right-width",
        "border-right-color",
    ),
    (
        "border-bottom-style",
        "border-bottom-width",
        "border-bottom-color",
    ),
    (
        "border-left-style",
        "border-left-width",
        "border-left-color",
    ),
];

/// A line around the outside of a box that takes no room.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Outline {
    pub width: f32,
    pub line: BorderLine,
    pub color: Rgba,
    pub offset: f32,
    /// `outline-style: auto` (UA focus ring styling).
    pub auto: bool,
}

/// A `clip-path: inset(top right bottom left [round radii])`, each side/radius stored as
/// `(pixels, percent_fraction)` so `calc()` mixtures of length and percentage resolve against the
/// box's final size.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClipInset {
    sides: [(f32, f32); 4],
    radii: [(f32, f32); 4],
}

impl ClipInset {
    pub(crate) fn parse(text: &str, units: &Units) -> Option<Self> {
        let inner = words(text)
            .into_iter()
            .find_map(|word| call_arguments(word, "inset"))?;
        let tokens = words(inner);
        let round_at = tokens
            .iter()
            .position(|word| word.eq_ignore_ascii_case("round"));
        let side_tokens = round_at.map_or(&tokens[..], |at| &tokens[..at]);
        if side_tokens.is_empty() || side_tokens.len() > 4 {
            return None;
        }
        let read = |token: &str| {
            let amount = length_calc(
                token.trim(),
                units.font_size,
                units.root_font_size,
                &units.env,
            )?;
            Some((amount.px, amount.percent / 100.))
        };
        let parsed_sides: Option<Vec<(f32, f32)>> = side_tokens.iter().map(|t| read(t)).collect();
        let sides = expand_four(&parsed_sides?)?;
        let radii = match round_at {
            None => [(0., 0.); 4],
            Some(at) => {
                let raw = &tokens[at + 1..];
                let horiz = raw
                    .iter()
                    .position(|w| *w == "/")
                    .map_or(raw, |slash| &raw[..slash]);
                if horiz.is_empty() || horiz.len() > 4 {
                    return None;
                }
                let parsed: Option<Vec<(f32, f32)>> = horiz.iter().map(|t| read(t)).collect();
                expand_four(&parsed?)?
            }
        };
        Some(Self { sides, radii })
    }

    /// Resolves the clip rectangle and corner radii against the box's border box.
    pub(crate) fn clip_rect(&self, bounds: Rect) -> (Rect, [f32; 4]) {
        let [t, r, b, l] = self.sides;
        let top = t.0 + t.1 * bounds.height;
        let right = r.0 + r.1 * bounds.width;
        let bottom = b.0 + b.1 * bounds.height;
        let left = l.0 + l.1 * bounds.width;
        let width = (bounds.width - left - right).max(0.);
        let height = (bounds.height - top - bottom).max(0.);
        let rect = Rect::new(bounds.x + left, bounds.y + top, width, height);
        let mut radii = self
            .radii
            .map(|(px, pct)| (px + pct * width.min(height)).max(0.));
        let [tl, tr, br, bl] = radii;
        let scale = [
            width / (tl + tr),
            height / (tr + br),
            width / (br + bl),
            height / (bl + tl),
        ]
        .into_iter()
        .filter(|ratio| ratio.is_finite())
        .fold(1_f32, f32::min);
        if scale < 1. {
            radii = radii.map(|radius| radius * scale);
        }
        (rect, radii)
    }
}

fn expand_four(values: &[(f32, f32)]) -> Option<[(f32, f32); 4]> {
    match *values {
        [a] => Some([a, a, a, a]),
        [v, h] => Some([v, h, v, h]),
        [t, h, b] => Some([t, h, b, h]),
        [t, r, b, l] => Some([t, r, b, l]),
        _ => None,
    }
}

const ZERO_RADII: [(Dim, Dim); 4] = [(Dim::Px(0.), Dim::Px(0.)); 4];

/// Rarely-set visual effects boxed out of [`Paint`] so ordinary boxes stay compact.
#[derive(Clone)]
pub(crate) struct PaintExtras {
    pub border: Border,
    /// The gradients and pictures of `background-image`, the first layer on top.
    pub layers: Vec<Layer>,
    /// Per-layer `background-blend-mode` aligned with `layers` (empty when all `Normal`).
    pub background_blend: Vec<BlendMode>,
    /// Each corner's horizontal and vertical radius.
    pub radii: [(Dim, Dim); 4],
    pub shadows: Vec<Shadow>,
    pub outline: Option<Outline>,
    /// The box's `mask-image`, if it has one.
    pub mask: Option<MaskStyle>,
    /// The box's `clip-path: inset(...)`, if it has one.
    pub clip_path: Option<ClipInset>,
    /// The box's geometric `clip-path` (`polygon()`, `circle()`, `ellipse()`, `path()`).
    pub clip_shape: Option<ClipShapeSpec>,
    /// CSS `filter` operations.
    pub filters: Vec<FilterOp>,
    /// CSS `backdrop-filter` operations.
    pub backdrop_filters: Vec<FilterOp>,
    /// CSS `border-image` 9-slice specification.
    pub border_image: Option<BorderImageSpec>,
    /// Custom scrollbar styling (`scrollbar-width`, `scrollbar-color`, `color-scheme`,
    /// `::-webkit-scrollbar*`).
    pub scrollbar: Option<ScrollbarStyle>,
}

/// The look of one box (32 bytes).
#[derive(Clone)]
pub(crate) struct Paint {
    pub background_color: Rgba,
    /// CSS `mix-blend-mode`.
    pub blend_mode: BlendMode,
    /// Whether `background-clip: text` clips backgrounds to the element's text glyphs.
    pub clip_text: bool,
    /// Rarely-set paint attributes (border, radii, shadows, layers, filters, outline, mask,
    /// clip-path).
    pub extras: Option<Box<PaintExtras>>,
}

impl Paint {
    /// The look of a box that draws nothing: the anonymous boxes that hold inline content.
    pub(crate) fn none() -> Paint {
        Paint {
            background_color: [0.; 4],
            blend_mode: BlendMode::Normal,
            clip_text: false,
            extras: None,
        }
    }

    #[inline]
    pub(crate) fn border(&self) -> &Border {
        self.extras.as_deref().map_or(&Border::NONE, |e| &e.border)
    }

    /// Mutable access to this box's border, allocating [`PaintExtras`] on demand.
    pub(crate) fn border_mut(&mut self) -> &mut Border {
        let extras = self.extras.get_or_insert_with(|| {
            Box::new(PaintExtras {
                border: Border::NONE,
                layers: Vec::new(),
                background_blend: Vec::new(),
                radii: ZERO_RADII,
                shadows: Vec::new(),
                outline: None,
                mask: None,
                clip_path: None,
                clip_shape: None,
                filters: Vec::new(),
                backdrop_filters: Vec::new(),
                border_image: None,
                scrollbar: None,
            })
        });
        &mut extras.border
    }

    #[inline]
    pub(crate) fn layers(&self) -> &[Layer] {
        self.extras.as_deref().map_or(&[], |e| &e.layers)
    }

    #[inline]
    pub(crate) fn background_blends(&self) -> &[BlendMode] {
        self.extras.as_deref().map_or(&[], |e| &e.background_blend)
    }

    #[inline]
    pub(crate) fn shadows(&self) -> &[Shadow] {
        self.extras.as_deref().map_or(&[], |e| &e.shadows)
    }

    #[inline]
    pub(crate) fn outline(&self) -> Option<&Outline> {
        self.extras.as_deref().and_then(|e| e.outline.as_ref())
    }

    #[inline]
    pub(crate) fn mask(&self) -> Option<&MaskStyle> {
        self.extras.as_deref().and_then(|e| e.mask.as_ref())
    }

    #[inline]
    pub(crate) fn clip_path(&self) -> Option<&ClipInset> {
        self.extras.as_deref().and_then(|e| e.clip_path.as_ref())
    }

    #[inline]
    pub(crate) fn clip_shape(&self) -> Option<&ClipShapeSpec> {
        self.extras.as_deref().and_then(|e| e.clip_shape.as_ref())
    }

    #[inline]
    pub(crate) fn filters(&self) -> &[FilterOp] {
        self.extras.as_deref().map_or(&[], |e| &e.filters)
    }

    #[inline]
    pub(crate) fn backdrop_filters(&self) -> &[FilterOp] {
        self.extras.as_deref().map_or(&[], |e| &e.backdrop_filters)
    }

    #[inline]
    pub(crate) fn border_image(&self) -> Option<&BorderImageSpec> {
        self.extras.as_deref().and_then(|e| e.border_image.as_ref())
    }

    #[inline]
    pub(crate) fn scrollbar(&self) -> Option<ScrollbarStyle> {
        self.extras.as_deref().and_then(|e| e.scrollbar)
    }

    #[inline]
    pub(crate) fn has_clip_or_mask(&self) -> bool {
        self.extras
            .as_deref()
            .is_some_and(|e| e.mask.is_some() || e.clip_path.is_some() || e.clip_shape.is_some())
    }

    #[inline]
    fn radii_raw(&self) -> &[(Dim, Dim); 4] {
        self.extras.as_deref().map_or(&ZERO_RADII, |e| &e.radii)
    }

    pub(crate) fn read(
        snapshot: &Snapshot,
        node: Option<NodeId>,
        style: Option<&Style>,
        units: &Units,
        color: Rgba,
    ) -> Paint {
        let Some(style) = style else {
            return Paint::none();
        };
        let text = |property: &str| style.get(property).map(String::as_str);
        let mut border = read_border(&text, units, color);
        let mut background_color = text("background-color")
            .and_then(|value| color_with(value, color))
            .unwrap_or([0.; 4]);
        if let Some(id) = node {
            apply_dark_control_defaults(snapshot, id, &mut background_color, &mut border);
        }
        let (layers, background_blend) = read_layers(snapshot, Some(style), color, units);
        let radii = RADIUS_CORNERS.map(|prop| radius(text(prop), units));
        let shadows = text("box-shadow")
            .map(|value| shadow::parse(value, color, units))
            .unwrap_or_default();
        let raw_clip = text("clip-path");
        let clip_path = raw_clip.and_then(|value| ClipInset::parse(value, units));
        let clip_shape = if clip_path.is_none() {
            raw_clip.and_then(|value| ClipShapeSpec::parse_with_snapshot(snapshot, value, units))
        } else {
            None
        };
        let filters = text("filter")
            .map(|v| parse_filters(snapshot, v, color, units))
            .unwrap_or_default();
        let backdrop_filters = text("backdrop-filter")
            .map(|v| parse_filters(snapshot, v, color, units))
            .unwrap_or_default();
        let blend_mode = text("mix-blend-mode").map_or(BlendMode::Normal, BlendMode::parse);
        let clip_text = text("background-clip").is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("text"))
        });
        let border_image = BorderImageSpec::read(snapshot, style, color, units);
        let outline = outline(&text, units, color);
        let mask = MaskStyle::read(snapshot, Some(style), color, units);
        let scrollbar =
            node.and_then(|id| parse_scrollbar_style(snapshot, id, style, units, color));
        let has_border = border.is_visible()
            || border.widths.iter().any(|&w| w > 0.)
            || border.styles.contains(&BorderLine::Hidden);
        let has_extras = has_border
            || !layers.is_empty()
            || !background_blend.is_empty()
            || radii != ZERO_RADII
            || !shadows.is_empty()
            || outline.is_some()
            || mask.is_some()
            || clip_path.is_some()
            || clip_shape.is_some()
            || !filters.is_empty()
            || !backdrop_filters.is_empty()
            || border_image.is_some()
            || scrollbar.is_some();
        let extras = has_extras.then(|| {
            Box::new(PaintExtras {
                border,
                layers,
                background_blend,
                radii,
                shadows,
                outline,
                mask,
                clip_path,
                clip_shape,
                filters,
                backdrop_filters,
                border_image,
                scrollbar,
            })
        });
        Paint {
            background_color,
            blend_mode,
            clip_text,
            extras,
        }
    }

    /// Lightweight paint reader for inline spans: skips background layers, masks, and shadows,
    /// returning `None` immediately when background, border, and outline are all invisible.
    pub(crate) fn read_span(
        style: Option<&Style>,
        units: &Units,
        color: Rgba,
    ) -> Option<(Rgba, Border, [f32; 4], Option<Outline>)> {
        let style = style?;
        let text = |property: &str| style.get(property).map(String::as_str);
        let background = text("background-color")
            .and_then(|value| color_with(value, color))
            .unwrap_or([0.; 4]);
        let border = read_border(&text, units, color);
        let outline = outline(&text, units, color);
        if background[3] <= 0. && !border.is_visible() && outline.is_none() {
            return None;
        }
        let radii = RADIUS_CORNERS.map(|prop| {
            let (x, y) = radius(text(prop), units);
            let px = |dim: Dim| if let Dim::Px(px) = dim { px } else { 0. };
            px(x).min(px(y)).max(0.)
        });
        Some((background, border, radii, outline))
    }

    /// Whether the corners are the same as `other`'s.
    pub(crate) fn same_corners(&self, other: &Paint) -> bool {
        self.radii_raw() == other.radii_raw()
    }

    /// Resolves elliptical corner radii `(rx, Option<ry>)` with CSS Backgrounds 3 corner overlap
    /// scaling. Returns `ry = None` when all four corners are circular (`rx == ry`).
    pub(crate) fn radii_xy(&self, width: f32, height: f32) -> ([f32; 4], Option<[f32; 4]>) {
        let Some(extras) = self.extras.as_deref() else {
            return ([0.; 4], None);
        };
        if extras.radii == ZERO_RADII {
            return ([0.; 4], None);
        }
        let mut rx = [0.; 4];
        let mut ry = [0.; 4];
        for i in 0..4 {
            rx[i] = resolve(extras.radii[i].0, width).max(0.);
            ry[i] = resolve(extras.radii[i].1, height).max(0.);
        }
        let ratios = [
            width / (rx[0] + rx[1]),
            width / (rx[2] + rx[3]),
            height / (ry[1] + ry[2]),
            height / (ry[3] + ry[0]),
        ];
        let scale = ratios
            .into_iter()
            .filter(|ratio| ratio.is_finite())
            .fold(1_f32, f32::min);
        if scale < 1. {
            rx = rx.map(|r| r * scale);
            ry = ry.map(|r| r * scale);
        }
        let elliptical = (0..4).any(|i| (rx[i] - ry[i]).abs() > 1e-3);
        if elliptical {
            (rx, Some(ry))
        } else {
            (rx, None)
        }
    }

    /// The corner radii in a box of `width` by `height`: an elliptical corner takes the smaller of
    /// its two radii, and radii that would overlap are scaled down together (CSS Backgrounds 3,
    /// "Corner Overlap").
    pub(crate) fn radii(&self, width: f32, height: f32) -> [f32; 4] {
        let Some(extras) = self.extras.as_deref() else {
            return [0.; 4];
        };
        if extras.radii == ZERO_RADII {
            return [0.; 4];
        }
        let mut resolved = extras.radii.map(|(x, y)| {
            let x = resolve(x, width);
            let y = resolve(y, height);
            x.min(y).max(0.)
        });
        let [tl, tr, br, bl] = resolved;
        let ratios = [
            width / (tl + tr),
            height / (tr + br),
            width / (br + bl),
            height / (bl + tl),
        ];
        let scale = ratios
            .into_iter()
            .filter(|ratio| ratio.is_finite())
            .fold(1_f32, f32::min);
        if scale < 1. {
            resolved = resolved.map(|radius| radius * scale);
        }
        resolved
    }

    /// The backgrounds back to front for a box of `size`. Gradients the shell cannot paint as
    /// they are become [`Fill::Raster`] with a spec added to `rasters`. `padding` is what layout
    /// gave the box (top, right, bottom, left), where `background-origin: content-box` starts.
    pub(crate) fn fills(
        &self,
        size: [f32; 2],
        padding: [f32; 4],
        viewport: (f32, f32),
        rasters: &mut Vec<RasterSpec>,
    ) -> Vec<Fill> {
        self.fills_and_blends(size, padding, viewport, rasters).0
    }

    /// The backgrounds back to front along with their aligned `background-blend-mode` list
    /// (empty when every layer uses `Normal`).
    pub(crate) fn fills_and_blends(
        &self,
        size: [f32; 2],
        padding: [f32; 4],
        viewport: (f32, f32),
        rasters: &mut Vec<RasterSpec>,
    ) -> (Vec<Fill>, Vec<BlendMode>) {
        let mut fills = Vec::new();
        let layer_blends = self.background_blends();
        let track_blend = !layer_blends.is_empty();
        let mut blends = Vec::new();
        if self.background_color[3] > 0. {
            fills.push(Fill::Color(self.background_color));
            if track_blend {
                blends.push(BlendMode::Normal);
            }
        }
        if size[0] <= 0. || size[1] <= 0. {
            return (fills, Vec::new());
        }
        for (idx, layer) in self.layers().iter().enumerate().rev() {
            let mode = layer_blends.get(idx).copied().unwrap_or(BlendMode::Normal);
            match layer {
                Layer::Gradient(gradient) => {
                    fills.push(fill_of(gradient, size, rasters));
                    if track_blend {
                        blends.push(mode);
                    }
                }
                Layer::Picture(picture) => {
                    let [top, right, bottom, left] = self.border().widths;
                    if let Some(fill) =
                        picture.fill(size, [top, right, bottom, left], padding, viewport)
                    {
                        fills.push(fill);
                        if track_blend {
                            blends.push(mode);
                        }
                    }
                }
            }
        }
        if blends.iter().all(|m| *m == BlendMode::Normal) {
            blends.clear();
        }
        (fills, blends)
    }
}

fn resolve(dim: Dim, basis: f32) -> f32 {
    match dim {
        Dim::Px(px) => px,
        Dim::Percent(f) => f * basis,
        Dim::Auto => 0.,
    }
}

pub(crate) fn fill_of(layer: &Gradient, size: [f32; 2], rasters: &mut Vec<RasterSpec>) -> Fill {
    if let Some(fill) = linear_fill(layer, size) {
        return fill;
    }
    let mut hasher = DefaultHasher::new();
    layer.fingerprint().hash(&mut hasher);
    size.map(f32::to_bits).hash(&mut hasher);
    // The top bit keeps these apart from the pictures the page loads.
    let key = ImageKey(hasher.finish() | RASTER_KEY_BIT);
    if !rasters.iter().any(|spec| spec.key == key) {
        rasters.push(RasterSpec {
            key,
            gradient: layer.clone(),
            size,
        });
    }
    Fill::Raster(key)
}

/// A linear gradient the shell paints as it is: two stops at any angle, or more along an axis.
fn linear_fill(layer: &Gradient, size: [f32; 2]) -> Option<Fill> {
    if layer.is_repeating() {
        return None;
    }
    let angle = layer.line_angle(size)?;
    let axis_aligned = (angle.rem_euclid(90.)).abs() < 1e-3;
    if layer.stops().len() != 2 && !axis_aligned {
        return None;
    }
    let (_, length) = gradient_line(angle, size);
    Some(Fill::Linear {
        angle,
        stops: layer.stops_along(length),
    })
}

fn read_border<'a>(text: &impl Fn(&str) -> Option<&'a str>, units: &Units, color: Rgba) -> Border {
    let mut border = Border::NONE;
    for (side, &(style_prop, width_prop, color_prop)) in BORDER_SIDES.iter().enumerate() {
        let style_text = text(style_prop);
        let line = line_of(style_text);
        border.styles[side] = line;
        if matches!(line, BorderLine::None | BorderLine::Hidden) {
            border.colors[side] = color;
            continue;
        }
        border.widths[side] = border_width_for_line(text(width_prop), units);
        border.colors[side] = text(color_prop)
            .and_then(|value| color_with(value, color))
            .unwrap_or(color);
    }
    border
}

/// Reads the four CSS border sides of an arbitrary DOM node (e.g. `<table>`, `<tr>`, `<col>`).
pub(crate) fn read_node_border(snapshot: &Snapshot, node: NodeId, units: &Units) -> Border {
    let Some(style) = snapshot.node_style(node) else {
        return Border::NONE;
    };
    let color = style
        .get("color")
        .and_then(|v| color_with(v, [0., 0., 0., 1.]))
        .unwrap_or([0., 0., 0., 1.]);
    let text = |property: &str| style.get(property).map(String::as_str);
    read_border(&text, units, color)
}

fn line_of(text: Option<&str>) -> BorderLine {
    match text.map(str::trim) {
        Some("solid") => BorderLine::Solid,
        Some("dashed") => BorderLine::Dashed,
        Some("dotted") => BorderLine::Dotted,
        Some("double") => BorderLine::Double,
        Some("groove") => BorderLine::Groove,
        Some("ridge") => BorderLine::Ridge,
        Some("inset") => BorderLine::Inset,
        Some("outset") => BorderLine::Outset,
        Some("hidden") => BorderLine::Hidden,
        _ => BorderLine::None,
    }
}

fn border_width_for_line(width: Option<&str>, units: &Units) -> f32 {
    match width.map(str::trim) {
        None | Some("medium") => 3.,
        Some("thin") => 1.,
        Some("thick") => 5.,
        Some(text) => pixels(text, units).filter(|px| *px >= 0.).unwrap_or(0.),
    }
}

/// A border side's width. It is nothing when its style is `none` or `hidden` (or missing, which
/// is `none`), and `thin`, `medium`, `thick` are 1, 3 and 5 pixels.
pub(crate) fn border_side_width(width: Option<&str>, line: Option<&str>, units: &Units) -> f32 {
    if matches!(line_of(line), BorderLine::None | BorderLine::Hidden) {
        return 0.;
    }
    border_width_for_line(width, units)
}

fn radius(text: Option<&str>, units: &Units) -> (Dim, Dim) {
    let Some(text) = text else {
        return (Dim::Px(0.), Dim::Px(0.));
    };
    let parts = words(text);
    let read = |at: usize| {
        parts
            .get(at)
            .and_then(|part| length_percent(part, units))
            .filter(|dim| !matches!(dim, Dim::Px(px) if *px < 0.))
    };
    let x = read(0).unwrap_or(Dim::Px(0.));
    (x, read(1).unwrap_or(x))
}

const LIGHT_FOCUS_RING: Rgba = [0.0, 0.373, 0.8, 1.];
const DARK_FOCUS_RING: Rgba = [0.6, 0.784, 1., 1.];

fn color_scheme_is_dark(raw: Option<&str>) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    let mut has_light = false;
    let mut has_dark = false;
    for word in raw.split_whitespace() {
        if word.eq_ignore_ascii_case("light") {
            has_light = true;
        } else if word.eq_ignore_ascii_case("dark") {
            has_dark = true;
        }
    }
    has_dark && !has_light
}

fn outline<'a>(
    text: &impl Fn(&str) -> Option<&'a str>,
    units: &Units,
    color: Rgba,
) -> Option<Outline> {
    let raw_style = text("outline-style");
    let is_auto = raw_style.is_some_and(|s| s.trim().eq_ignore_ascii_case("auto"));
    // `auto` is the focus ring: drawn as a solid line.
    let style = raw_style.map(|style| if is_auto { "solid" } else { style });
    let line = line_of(style);
    let raw_width = border_side_width(text("outline-width"), style, units);
    if line == BorderLine::None || line == BorderLine::Hidden || raw_width <= 0. {
        return None;
    }
    let width = if is_auto {
        raw_width.max(2.)
    } else {
        raw_width
    };
    let default_ring = if color_scheme_is_dark(text("color-scheme")) {
        DARK_FOCUS_RING
    } else {
        LIGHT_FOCUS_RING
    };
    let resolved_color = match text("outline-color").map(str::trim) {
        None | Some("") => {
            if is_auto {
                default_ring
            } else {
                color
            }
        }
        Some(v) if v.eq_ignore_ascii_case("auto") => {
            if is_auto {
                default_ring
            } else {
                color
            }
        }
        Some(v) if v.eq_ignore_ascii_case("-webkit-focus-ring-color") => default_ring,
        Some(v) => color_with(v, color).unwrap_or(color),
    };
    Some(Outline {
        width,
        line,
        color: resolved_color,
        offset: text("outline-offset")
            .and_then(|value| pixels(value, units))
            .unwrap_or(0.),
        auto: is_auto,
    })
}

/// Whether `node`'s computed `color-scheme` resolves to dark (`dark` or `only dark`).
pub(crate) fn is_dark_color_scheme(snapshot: &Snapshot, node: NodeId) -> bool {
    color_scheme_is_dark(snapshot.style(node, "color-scheme"))
}

/// 网页没有自己的背景时，画布下方铺的底色。
///
/// 只有根元素实际采用深色方案才用深底，与系统颜色 `Canvas` 一致。没有声明 `color-scheme` 的
/// 网页按浅色设计，系统偏好深色时仍是白底，否则默认的黑字会看不清。
pub fn canvas_color(snapshot: Option<&Snapshot>, prefers_dark: bool) -> Rgba {
    const DARK: f32 = 0x12 as f32 / 255.;
    let dark = snapshot
        .and_then(|snapshot| snapshot.style(snapshot.dom.html, "color-scheme"))
        .is_some_and(|scheme| verve_dom::css::takes_dark(scheme, prefers_dark));
    if dark {
        [DARK, DARK, DARK, 1.]
    } else {
        [1.; 4]
    }
}

/// Resolves `(accent, color, caret, dark)` for [`crate::controls::ControlLook`], applying dark
/// `color-scheme` defaults for native controls whose `appearance` is not `none`.
pub(crate) fn control_look_colors(
    snapshot: &Snapshot,
    node: NodeId,
    is_plain: bool,
    light_accent: Rgba,
) -> (Rgba, Rgba, Rgba, bool) {
    const DARK_ACCENT: Rgba = [0.6, 0.784, 1., 1.];
    let dark = is_dark_color_scheme(snapshot, node);
    let mut ink = snapshot
        .style(node, "color")
        .and_then(|text| color_with(text, [0., 0., 0., 1.]))
        .unwrap_or([0., 0., 0., 1.]);
    if dark && !is_plain && approx_rgba(ink, [0., 0., 0., 1.]) {
        ink = [1., 1., 1., 1.];
    }
    let default_accent = if dark { DARK_ACCENT } else { light_accent };
    let accent = snapshot
        .style(node, "accent-color")
        .and_then(|text| color_with(text, [0., 0., 0., 1.]))
        .unwrap_or(default_accent);
    let caret = snapshot
        .style(node, "caret-color")
        .and_then(|text| color_with(text, ink))
        .unwrap_or(ink);
    (accent, ink, caret, dark)
}

fn approx_rgba(a: Rgba, b: Rgba) -> bool {
    (0..4).all(|i| (a[i] - b[i]).abs() < 0.01)
}

/// Adapts UA default light-mode control box backgrounds and borders to Chromium's dark-mode
/// control palette when `color-scheme: dark` is active and `appearance` is not `none`.
fn apply_dark_control_defaults(
    snapshot: &Snapshot,
    node: NodeId,
    background_color: &mut Rgba,
    border: &mut Border,
) {
    if !is_dark_color_scheme(snapshot, node) || crate::controls::is_plain(snapshot, node) {
        return;
    }
    let tag = snapshot.dom.get(node).and_then(|n| n.tag());
    let is_control = crate::controls::sort_of(snapshot, node).is_some() || tag == Some("button");
    if !is_control {
        return;
    }
    // UA default white field (#fff) -> Chromium dark Field (#3b3b3b).
    const DARK_FIELD: Rgba = [
        0x3b as f32 / 255.,
        0x3b as f32 / 255.,
        0x3b as f32 / 255.,
        1.,
    ];
    // UA default button face (#f0f0f0) -> Chromium dark ButtonFace (#4a4a4a).
    const UA_BUTTON: Rgba = [
        0xf0 as f32 / 255.,
        0xf0 as f32 / 255.,
        0xf0 as f32 / 255.,
        1.,
    ];
    const DARK_BUTTON: Rgba = [
        0x4a as f32 / 255.,
        0x4a as f32 / 255.,
        0x4a as f32 / 255.,
        1.,
    ];
    // UA default control edge (#767676) -> Chromium dark control border (#858585).
    const UA_EDGE: Rgba = [
        0x76 as f32 / 255.,
        0x76 as f32 / 255.,
        0x76 as f32 / 255.,
        1.,
    ];
    const DARK_EDGE: Rgba = [
        0x85 as f32 / 255.,
        0x85 as f32 / 255.,
        0x85 as f32 / 255.,
        1.,
    ];
    if approx_rgba(*background_color, [1., 1., 1., 1.]) {
        *background_color = DARK_FIELD;
    } else if approx_rgba(*background_color, UA_BUTTON) {
        *background_color = DARK_BUTTON;
    }
    for side in 0..4 {
        if border.widths[side] > 0. && approx_rgba(border.colors[side], UA_EDGE) {
            border.colors[side] = DARK_EDGE;
        }
    }
}

/// Parses CSS `scrollbar-width`, `scrollbar-color`, `color-scheme`, and `::-webkit-scrollbar*`
/// pseudo-element styles for `node`.
fn parse_scrollbar_style(
    snapshot: &Snapshot,
    node: NodeId,
    style: &Style,
    units: &Units,
    color: Rgba,
) -> Option<ScrollbarStyle> {
    let mut out = ScrollbarStyle {
        width: match style
            .get("scrollbar-width")
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("none") => ScrollbarWidth::None,
            Some("thin") => ScrollbarWidth::Thin,
            _ => ScrollbarWidth::Auto,
        },
        dark: is_dark_color_scheme(snapshot, node),
        ..ScrollbarStyle::default()
    };
    let has_std_color = apply_scrollbar_color(&mut out, style, color);
    // Read `::-webkit-scrollbar`, `::-webkit-scrollbar-thumb`, and `::-webkit-scrollbar-track`
    // when standard `scrollbar-width` / `scrollbar-color` do not override them.
    let std_active = out.width != ScrollbarWidth::Auto || has_std_color;
    if !std_active {
        let pseudo_of = |part: ScrollbarPart| {
            snapshot
                .pseudo
                .get(&(node, PseudoElement::WebkitScrollbar(part)))
                .map(|p| &p.style)
        };
        if let Some(bar) = pseudo_of(ScrollbarPart::Scrollbar) {
            if bar
                .get("display")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"))
            {
                out.width = ScrollbarWidth::None;
            }
            if let Some(w) = bar
                .get("width")
                .and_then(|v| pixels(v, units))
                .filter(|v| v.is_finite() && *v >= 0.)
            {
                out.custom_width = Some(w);
            }
            if let Some(h) = bar
                .get("height")
                .and_then(|v| pixels(v, units))
                .filter(|v| v.is_finite() && *v >= 0.)
            {
                out.custom_height = Some(h);
            }
            if let Some(bg) = bar
                .get("background-color")
                .and_then(|v| color_with(v, color))
                .filter(|c| c[3] > 0.)
            {
                out.track = Some(bg);
            }
        }
        if let Some(track) = pseudo_of(ScrollbarPart::Track)
            && let Some(bg) = track
                .get("background-color")
                .and_then(|v| color_with(v, color))
        {
            out.track = Some(bg);
        }
        if let Some(thumb) = pseudo_of(ScrollbarPart::Thumb) {
            if let Some(bg) = thumb
                .get("background-color")
                .and_then(|v| color_with(v, color))
            {
                out.thumb = Some(bg);
            }
            if let Some(r) = thumb
                .get("border-top-left-radius")
                .and_then(|v| words(v).into_iter().next())
                .and_then(|v| pixels(v, units))
                .filter(|v| v.is_finite() && *v >= 0.)
            {
                out.thumb_radius = Some(r);
            }
        }
    }
    out.is_custom().then_some(out)
}

fn apply_scrollbar_color(out: &mut ScrollbarStyle, style: &Style, color: Rgba) -> bool {
    if let Some(raw) = style.get("scrollbar-color").map(String::as_str)
        && !raw.trim().eq_ignore_ascii_case("auto")
    {
        let tokens = words(raw);
        if tokens.len() == 2
            && let (Some(thumb), Some(track)) =
                (color_with(tokens[0], color), color_with(tokens[1], color))
        {
            out.thumb = Some(thumb);
            out.track = Some(track);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gradient::{self, LinearDirection};

    fn direction_of(layer: &Gradient) -> Option<LinearDirection> {
        match layer {
            Gradient::Linear { direction, .. } => Some(*direction),
            _ => None,
        }
    }

    fn units() -> Units {
        Units::new(16., 16., (800., 600.))
    }

    fn gradient(text: &str) -> Gradient {
        gradient::parse(text, [0., 0., 0., 1.], &units()).expect("a gradient")
    }

    #[test]
    fn border_widths_follow_their_style_and_keywords() {
        let units = units();
        assert_eq!(border_side_width(Some("2px"), Some("solid"), &units), 2.);
        assert_eq!(border_side_width(Some("2px"), Some("none"), &units), 0.);
        assert_eq!(border_side_width(Some("2px"), None, &units), 0.);
        assert_eq!(border_side_width(None, Some("dashed"), &units), 3.);
        assert_eq!(border_side_width(Some("thin"), Some("solid"), &units), 1.);
        assert_eq!(border_side_width(Some("thick"), Some("solid"), &units), 5.);
        assert_eq!(border_side_width(Some("0.5em"), Some("solid"), &units), 8.);
    }

    fn paint_with_radii(radii: [(Dim, Dim); 4]) -> Paint {
        Paint {
            extras: Some(Box::new(PaintExtras {
                border: Border::NONE,
                layers: Vec::new(),
                background_blend: Vec::new(),
                radii,
                shadows: Vec::new(),
                outline: None,
                mask: None,
                clip_path: None,
                clip_shape: None,
                filters: Vec::new(),
                backdrop_filters: Vec::new(),
                border_image: None,
                scrollbar: None,
            })),
            ..Paint::none()
        }
    }

    #[test]
    fn radii_take_the_smaller_ellipse_axis_and_never_overlap() {
        let round = (Dim::Percent(0.5), Dim::Percent(0.5));
        let paint = paint_with_radii([round; 4]);
        assert_eq!(paint.radii(100., 100.), [50.; 4]);
        // 50% of a 100 by 40 box is 50 across and 20 down: the corner takes 20.
        assert_eq!(paint.radii(100., 40.), [20.; 4]);
        let big = (Dim::Px(30.), Dim::Px(30.));
        let overlapping = paint_with_radii([big; 4]);
        assert_eq!(overlapping.radii(40., 40.), [20.; 4]);
        let ellipse = paint_with_radii([(Dim::Px(10.), Dim::Px(20.)); 4]);
        assert_eq!(ellipse.radii(100., 100.), [10.; 4]);
    }

    #[test]
    fn two_stop_gradients_and_axis_aligned_ones_stay_linear() {
        let mut paint = paint_with_radii(ZERO_RADII);
        paint.extras.as_mut().expect("extras").layers = [
            "linear-gradient(45deg, red, blue)",
            "linear-gradient(to right, red, lime, blue)",
            "linear-gradient(30deg, red, lime, blue)",
            "radial-gradient(red, blue)",
            "repeating-linear-gradient(red, blue 10px)",
        ]
        .map(|text| Layer::Gradient(gradient(text)))
        .to_vec();
        let mut rasters = Vec::new();
        let fills = paint.fills([100., 50.], [0.; 4], (100., 50.), &mut rasters);
        // Back to front: the last layer is first.
        assert_eq!(fills.len(), 5);
        assert!(matches!(fills[0], Fill::Raster(_)));
        assert!(matches!(fills[1], Fill::Raster(_)));
        assert!(matches!(fills[2], Fill::Raster(_)));
        assert!(matches!(fills[3], Fill::Linear { .. }));
        assert!(matches!(fills[4], Fill::Linear { .. }));
        assert_eq!(rasters.len(), 3);
        assert_eq!(rasters[0].size, [100., 50.]);
        // The same gradient at the same size is the same picture.
        let mut again = Vec::new();
        paint.fills([100., 50.], [0.; 4], (100., 50.), &mut again);
        assert_eq!(again, rasters);
    }

    #[test]
    fn a_gradient_with_a_corner_direction_is_read_against_the_box() {
        let layer = gradient("linear-gradient(to bottom right, red, blue)");
        assert_eq!(
            direction_of(&layer),
            Some(LinearDirection::Corner {
                right: true,
                bottom: true
            })
        );
        let mut rasters = Vec::new();
        let Fill::Linear { angle, .. } = fill_of(&layer, [100., 100.], &mut rasters) else {
            panic!("two stops stay linear");
        };
        assert!((angle - 135.).abs() < 1e-3);
    }
}
