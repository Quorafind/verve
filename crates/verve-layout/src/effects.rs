//! Visual CSS effects beyond flat fills and rectangular clips:
//! - Geometric `clip-path` (`polygon()`, `circle()`, `ellipse()`, `path()`)
//! - CSS `filter` and `backdrop-filter` function chains
//! - CSS `mix-blend-mode` compositing modes
//! - CSS `border-image` 9-slice border specifications

use std::sync::Arc;

use verve_dom::css::{Style, color_with, length_calc, parse_angle_rad};
use verve_dom::{Rect, Snapshot};

use crate::background::Layer;
use crate::display_list::{Fill, RasterSpec, Rgba};
use crate::gradient;
use crate::images::key_for_url;
use crate::paint_style::fill_of;
use crate::replaced::{self, Pos};
use crate::value::{Dim, Units, call_arguments, number, pixels, split_outside, words};

/// Resolved CSS `clip-path` geometric shape in box-local CSS pixels (origin at border box top-left).
#[derive(Clone, Debug, PartialEq)]
pub enum ClipPathShape {
    Polygon {
        even_odd: bool,
        points: Vec<[f32; 2]>,
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
    },
    Ellipse {
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
    },
    Path {
        even_odd: bool,
        d: String,
    },
    /// Same-document SVG `<clipPath id="...">` synthesized as a standalone SVG document clipping
    /// a white rect of the box's size, rasterized via `resvg` into alpha coverage.
    SvgClip {
        svg: Arc<str>,
    },
}

/// Unresolved radius token for `circle()` / `ellipse()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ShapeRadius {
    ClosestSide,
    FarthestSide,
    Length(f32, f32), // (px, percent_fraction)
}

impl ShapeRadius {
    fn resolve(self, center: f32, extent: f32, ref_len: f32) -> f32 {
        match self {
            ShapeRadius::ClosestSide => center.min((extent - center).abs()).max(0.),
            ShapeRadius::FarthestSide => center.max((extent - center).abs()).max(0.),
            ShapeRadius::Length(px, pct) => (px + pct * ref_len).max(0.),
        }
    }
}

/// Parsed `clip-path` geometry before the box's final border-box dimensions are known.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ClipShapeSpec {
    Polygon {
        even_odd: bool,
        points: Vec<[(f32, f32); 2]>,
    },
    Circle {
        radius: ShapeRadius,
        center: [Pos; 2],
    },
    Ellipse {
        rx: ShapeRadius,
        ry: ShapeRadius,
        center: [Pos; 2],
    },
    Path {
        even_odd: bool,
        d: String,
    },
    /// Same-document SVG `<clipPath id="...">` resolved against the box's border-box dimensions.
    SvgClip {
        id: String,
        defs: String,
    },
}

impl ClipShapeSpec {
    pub(crate) fn parse_with_snapshot(
        snapshot: &Snapshot,
        text: &str,
        units: &Units,
    ) -> Option<Self> {
        if let Some(id) = crate::svg::extract_fragment_id(text, &snapshot.base_url)
            && let Some(defs) = crate::svg::write_clip_path_defs(snapshot, &id)
        {
            return Some(Self::SvgClip { id, defs });
        }
        Self::parse(text, units)
    }

    pub(crate) fn parse(text: &str, units: &Units) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        for token in words(trimmed) {
            if let Some(args) = call_arguments(token, "polygon") {
                return parse_polygon(args, units);
            }
            if let Some(args) = call_arguments(token, "circle") {
                return parse_circle(args, units);
            }
            if let Some(args) = call_arguments(token, "ellipse") {
                return parse_ellipse(args, units);
            }
            if let Some(args) = call_arguments(token, "path") {
                return parse_path(args);
            }
        }
        None
    }

    pub(crate) fn resolve(&self, bounds: Rect) -> ClipPathShape {
        let (w, h) = (bounds.width, bounds.height);
        match self {
            ClipShapeSpec::Polygon { even_odd, points } => ClipPathShape::Polygon {
                even_odd: *even_odd,
                points: points
                    .iter()
                    .map(|[(x_px, x_pct), (y_px, y_pct)]| [x_px + x_pct * w, y_px + y_pct * h])
                    .collect(),
            },
            ClipShapeSpec::Circle { radius, center } => {
                let cx = center[0].percent * w + center[0].px;
                let cy = center[1].percent * h + center[1].px;
                let diag = ((w * w + h * h) / 2.).sqrt();
                let r = match radius {
                    ShapeRadius::ClosestSide => {
                        let dx = cx.abs().min((w - cx).abs());
                        let dy = cy.abs().min((h - cy).abs());
                        dx.min(dy).max(0.)
                    }
                    ShapeRadius::FarthestSide => {
                        let dx = cx.abs().max((w - cx).abs());
                        let dy = cy.abs().max((h - cy).abs());
                        dx.max(dy).max(0.)
                    }
                    ShapeRadius::Length(px, pct) => (px + pct * diag).max(0.),
                };
                ClipPathShape::Circle { cx, cy, r }
            }
            ClipShapeSpec::Ellipse { rx, ry, center } => {
                let cx = center[0].percent * w + center[0].px;
                let cy = center[1].percent * h + center[1].px;
                ClipPathShape::Ellipse {
                    cx,
                    cy,
                    rx: rx.resolve(cx, w, w),
                    ry: ry.resolve(cy, h, h),
                }
            }
            ClipShapeSpec::Path { even_odd, d } => ClipPathShape::Path {
                even_odd: *even_odd,
                d: d.clone(),
            },
            ClipShapeSpec::SvgClip { id, defs } => {
                let w = w.max(1.);
                let h = h.max(1.);
                let svg = format!(
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" \
                     xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
                     width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\
                     {defs}\
                     <rect x=\"0\" y=\"0\" width=\"{w}\" height=\"{h}\" fill=\"#fff\" \
                      clip-path=\"url(#{id})\"/>\
                     </svg>"
                );
                ClipPathShape::SvgClip {
                    svg: Arc::from(svg),
                }
            }
        }
    }
}

fn read_coord(token: &str, units: &Units) -> Option<(f32, f32)> {
    let lc = length_calc(
        token.trim(),
        units.font_size,
        units.root_font_size,
        &units.env,
    )?;
    Some((lc.px, lc.percent / 100.))
}

fn parse_polygon(args: &str, units: &Units) -> Option<ClipShapeSpec> {
    let parts = split_outside(args, ',');
    if parts.is_empty() {
        return None;
    }
    let mut even_odd = false;
    let mut start = 0;
    let first = parts[0].trim();
    if first.eq_ignore_ascii_case("evenodd") {
        even_odd = true;
        start = 1;
    } else if first.eq_ignore_ascii_case("nonzero") {
        start = 1;
    }
    let mut points = Vec::new();
    for pair in &parts[start..] {
        let coords = words(pair);
        if coords.len() < 2 {
            return None;
        }
        points.push([read_coord(coords[0], units)?, read_coord(coords[1], units)?]);
    }
    (!points.is_empty()).then_some(ClipShapeSpec::Polygon { even_odd, points })
}

fn parse_shape_radius(token: &str, units: &Units) -> Option<ShapeRadius> {
    match token.trim().to_ascii_lowercase().as_str() {
        "closest-side" => Some(ShapeRadius::ClosestSide),
        "farthest-side" => Some(ShapeRadius::FarthestSide),
        _ => read_coord(token, units).map(|(px, pct)| ShapeRadius::Length(px, pct)),
    }
}

fn parse_circle(args: &str, units: &Units) -> Option<ClipShapeSpec> {
    let tokens = words(args);
    let at_pos = tokens.iter().position(|w| w.eq_ignore_ascii_case("at"));
    let (rad_tokens, pos_tokens) = match at_pos {
        Some(idx) => (&tokens[..idx], Some(&tokens[idx + 1..])),
        None => (&tokens[..], None),
    };
    let radius = match rad_tokens {
        [] => ShapeRadius::ClosestSide,
        [one] => parse_shape_radius(one, units)?,
        _ => return None,
    };
    let center = match pos_tokens {
        Some(toks) if !toks.is_empty() => replaced::position(&toks.join(" "), units)?,
        _ => [Pos::CENTER; 2],
    };
    Some(ClipShapeSpec::Circle { radius, center })
}

fn parse_ellipse(args: &str, units: &Units) -> Option<ClipShapeSpec> {
    let tokens = words(args);
    let at_pos = tokens.iter().position(|w| w.eq_ignore_ascii_case("at"));
    let (rad_tokens, pos_tokens) = match at_pos {
        Some(idx) => (&tokens[..idx], Some(&tokens[idx + 1..])),
        None => (&tokens[..], None),
    };
    let (rx, ry) = match rad_tokens {
        [] => (ShapeRadius::ClosestSide, ShapeRadius::ClosestSide),
        [a, b] => (parse_shape_radius(a, units)?, parse_shape_radius(b, units)?),
        _ => return None,
    };
    let center = match pos_tokens {
        Some(toks) if !toks.is_empty() => replaced::position(&toks.join(" "), units)?,
        _ => [Pos::CENTER; 2],
    };
    Some(ClipShapeSpec::Ellipse { rx, ry, center })
}

fn parse_path(args: &str) -> Option<ClipShapeSpec> {
    let parts = split_outside(args, ',');
    let (even_odd, raw) = match parts.as_slice() {
        [only] => (false, only.trim()),
        [rule, path] => (rule.trim().eq_ignore_ascii_case("evenodd"), path.trim()),
        _ => return None,
    };
    let d = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
    (!d.trim().is_empty()).then(|| ClipShapeSpec::Path {
        even_odd,
        d: d.to_owned(),
    })
}

/// One CSS `filter` / `backdrop-filter` operation.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterOp {
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    Saturate(f32),
    Sepia(f32),
    Invert(f32),
    HueRotate(f32), // radians
    Opacity(f32),
    DropShadow {
        offset: [f32; 2],
        blur: f32,
        color: Rgba,
    },
    /// Same-document SVG `<filter id="...">` reference (`filter: url(#id)`).
    SvgFilter {
        id: Arc<str>,
        defs: Arc<str>,
        margin: f32,
        scale: f32,
    },
}

fn parse_amount(raw: &str, default: f32) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(default);
    }
    if let Some(pct) = trimmed.strip_suffix('%') {
        pct.trim().parse::<f32>().ok().map(|p| (p / 100.).max(0.))
    } else {
        trimmed.parse::<f32>().ok().map(|v| v.max(0.))
    }
}

/// Parses a CSS `filter` / `backdrop-filter` list, resolving same-document `url(#id)` SVG
/// `<filter>` references against `snapshot`.
pub(crate) fn parse_filters(
    snapshot: &Snapshot,
    text: &str,
    color: Rgba,
    units: &Units,
) -> Vec<FilterOp> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for tok in words(trimmed) {
        if let Some(id) = crate::svg::extract_fragment_id(tok, &snapshot.base_url) {
            if let Some((defs, margin)) = crate::svg::write_filter_defs(snapshot, &id) {
                out.push(FilterOp::SvgFilter {
                    id: Arc::from(id),
                    defs: Arc::from(defs),
                    margin,
                    scale: 1.,
                });
            }
            continue;
        }
        if let Some(arg) = call_arguments(tok, "blur") {
            let r = if arg.trim().is_empty() {
                0.
            } else {
                pixels(arg.trim(), units).unwrap_or(0.).max(0.)
            };
            out.push(FilterOp::Blur(r));
        } else if let Some(arg) = call_arguments(tok, "brightness") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Brightness(v));
            }
        } else if let Some(arg) = call_arguments(tok, "contrast") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Contrast(v));
            }
        } else if let Some(arg) = call_arguments(tok, "grayscale") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Grayscale(v.min(1.)));
            }
        } else if let Some(arg) = call_arguments(tok, "saturate") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Saturate(v));
            }
        } else if let Some(arg) = call_arguments(tok, "sepia") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Sepia(v.min(1.)));
            }
        } else if let Some(arg) = call_arguments(tok, "invert") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Invert(v.min(1.)));
            }
        } else if let Some(arg) = call_arguments(tok, "opacity") {
            if let Some(v) = parse_amount(arg, 1.) {
                out.push(FilterOp::Opacity(v.min(1.)));
            }
        } else if let Some(arg) = call_arguments(tok, "hue-rotate") {
            let rad = if arg.trim().is_empty() {
                0.
            } else {
                parse_angle_rad(arg).unwrap_or(0.)
            };
            out.push(FilterOp::HueRotate(rad));
        } else if let Some(arg) = call_arguments(tok, "drop-shadow") {
            let mut lens = Vec::new();
            let mut shadow_color = color;
            for part in words(arg) {
                if let Some(px) = pixels(part, units) {
                    lens.push(px);
                } else if let Some(c) = color_with(part, color) {
                    shadow_color = c;
                }
            }
            if lens.len() >= 2 {
                out.push(FilterOp::DropShadow {
                    offset: [lens[0], lens[1]],
                    blur: lens.get(2).copied().unwrap_or(0.).max(0.),
                    color: shadow_color,
                });
            }
        }
    }
    out
}

/// CSS `mix-blend-mode` values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "multiply" => Self::Multiply,
            "screen" => Self::Screen,
            "overlay" => Self::Overlay,
            "darken" => Self::Darken,
            "lighten" => Self::Lighten,
            "color-dodge" => Self::ColorDodge,
            "color-burn" => Self::ColorBurn,
            "hard-light" => Self::HardLight,
            "soft-light" => Self::SoftLight,
            "difference" => Self::Difference,
            "exclusion" => Self::Exclusion,
            "hue" => Self::Hue,
            "saturation" => Self::Saturation,
            "color" => Self::Color,
            "luminosity" => Self::Luminosity,
            _ => Self::Normal,
        }
    }
}

/// CSS `border-image-repeat` keyword.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BorderImageRepeat {
    Stretch,
    Repeat,
    Round,
    Space,
}

impl BorderImageRepeat {
    fn parse(word: &str) -> Self {
        match word.trim().to_ascii_lowercase().as_str() {
            "repeat" => Self::Repeat,
            "round" => Self::Round,
            "space" => Self::Space,
            _ => Self::Stretch,
        }
    }
}

/// One side value of `border-image-width` (CSS Backgrounds 3 §6.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BorderImageWidth {
    Auto,
    Number(f32),
    Px(f32),
    Percent(f32),
}

/// One side value of `border-image-outset` (CSS Backgrounds 3 §6.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BorderImageOutset {
    Number(f32),
    Px(f32),
}

/// CSS `border-image` parsed from computed `border-image-*` properties.
#[derive(Clone, Debug)]
pub(crate) struct BorderImageSpec {
    pub source: Layer,
    pub slice: [Dim; 4],
    pub fill_center: bool,
    pub width: [BorderImageWidth; 4],
    pub outset: [BorderImageOutset; 4],
    pub repeat: [BorderImageRepeat; 2],
}

impl BorderImageSpec {
    pub(crate) fn read(
        snapshot: &Snapshot,
        style: &Style,
        color: Rgba,
        units: &Units,
    ) -> Option<Self> {
        let raw_source = style.get("border-image-source")?.trim();
        if raw_source.is_empty() || raw_source.eq_ignore_ascii_case("none") {
            return None;
        }
        let source = if let Some(grad) = gradient::parse(raw_source, color, units) {
            Layer::Gradient(grad)
        } else {
            let url = verve_dom::canvas::sources::url_of_layer_for(
                raw_source,
                snapshot.device_pixel_ratio,
            )
            .and_then(|raw| {
                verve_dom::canvas::sources::resolve_against(&snapshot.base_url, &raw)
            })?;
            let image = snapshot.images.get(&url)?;
            let natural = [image.natural.0 as f32, image.natural.1 as f32];
            Layer::Picture(Box::new(crate::background::BgPicture::simple(
                key_for_url(&url),
                natural,
            )))
        };
        let (slice, fill_center) = Self::read_slice(style);
        let width = Self::read_width(style, units);
        let outset_vals: Vec<BorderImageOutset> =
            words(style.get("border-image-outset").map_or("0", String::as_str))
                .into_iter()
                .filter_map(|tok| {
                    if let Some(px) = pixels(tok, units) {
                        Some(BorderImageOutset::Px(px.max(0.)))
                    } else {
                        number(tok).map(|n| BorderImageOutset::Number(n.max(0.)))
                    }
                })
                .collect();
        let outset = match outset_vals.as_slice() {
            [a] => [*a; 4],
            [v, h] => [*v, *h, *v, *h],
            [t, h, b] => [*t, *h, *b, *h],
            [t, r, b, l, ..] => [*t, *r, *b, *l],
            [] => [BorderImageOutset::Number(0.); 4],
        };
        let rep_words = words(
            style
                .get("border-image-repeat")
                .map_or("stretch", String::as_str),
        );
        let repeat = match rep_words.as_slice() {
            [one] => [BorderImageRepeat::parse(one); 2],
            [h, v, ..] => [BorderImageRepeat::parse(h), BorderImageRepeat::parse(v)],
            [] => [BorderImageRepeat::Stretch; 2],
        };
        Some(Self {
            source,
            slice,
            fill_center,
            width,
            outset,
            repeat,
        })
    }

    fn read_slice(style: &Style) -> ([Dim; 4], bool) {
        let mut fill_center = false;
        let mut slice_vals = Vec::new();
        for tok in words(
            style
                .get("border-image-slice")
                .map_or("100%", String::as_str),
        ) {
            if tok.eq_ignore_ascii_case("fill") {
                fill_center = true;
            } else if let Some(pct) = tok.strip_suffix('%') {
                if let Some(n) = number(pct) {
                    slice_vals.push(Dim::Percent((n / 100.).clamp(0., 1.)));
                }
            } else if let Some(n) = number(tok) {
                slice_vals.push(Dim::Px(n.max(0.)));
            }
        }
        let slice = match slice_vals.as_slice() {
            [a] => [*a; 4],
            [v, h] => [*v, *h, *v, *h],
            [t, h, b] => [*t, *h, *b, *h],
            [t, r, b, l, ..] => [*t, *r, *b, *l],
            [] => [Dim::Percent(1.); 4],
        };
        (slice, fill_center)
    }

    fn read_width(style: &Style, units: &Units) -> [BorderImageWidth; 4] {
        let width_vals: Vec<BorderImageWidth> =
            words(style.get("border-image-width").map_or("1", String::as_str))
                .into_iter()
                .filter_map(|tok| {
                    if tok.eq_ignore_ascii_case("auto") {
                        Some(BorderImageWidth::Auto)
                    } else if let Some(pct) = tok.strip_suffix('%') {
                        number(pct).map(|n| BorderImageWidth::Percent((n / 100.).max(0.)))
                    } else if let Some(px) = pixels(tok, units) {
                        Some(BorderImageWidth::Px(px.max(0.)))
                    } else {
                        number(tok).map(|n| BorderImageWidth::Number(n.max(0.)))
                    }
                })
                .collect();
        match width_vals.as_slice() {
            [a] => [*a; 4],
            [v, h] => [*v, *h, *v, *h],
            [t, h, b] => [*t, *h, *b, *h],
            [t, r, b, l, ..] => [*t, *r, *b, *l],
            [] => [BorderImageWidth::Number(1.); 4],
        }
    }

    /// Resolves effective border-image drawing bounds (expanded by `border-image-outset`) and
    /// per-side widths (`border-image-width` against element `border_widths`).
    pub(crate) fn resolve_geometry(&self, rect: Rect, border_widths: [f32; 4]) -> (Rect, [f32; 4]) {
        let outsets = [0, 1, 2, 3].map(|i| match self.outset[i] {
            BorderImageOutset::Px(px) => px,
            BorderImageOutset::Number(m) => m * border_widths[i],
        });
        let bounds = Rect::new(
            rect.x - outsets[3],
            rect.y - outsets[0],
            rect.width + outsets[1] + outsets[3],
            rect.height + outsets[0] + outsets[2],
        );
        let widths = [0, 1, 2, 3].map(|i| match self.width[i] {
            BorderImageWidth::Auto => border_widths[i],
            BorderImageWidth::Number(m) => m * border_widths[i],
            BorderImageWidth::Px(px) => px,
            BorderImageWidth::Percent(share) => {
                share
                    * if i % 2 == 0 {
                        bounds.height
                    } else {
                        bounds.width
                    }
            }
        });
        (bounds, widths)
    }

    pub(crate) fn resolve_fill(
        &self,
        size: [f32; 2],
        rasters: &mut Vec<RasterSpec>,
    ) -> Option<(Fill, [f32; 4])> {
        let (fill, src_size) = match &self.source {
            Layer::Gradient(g) => (fill_of(g, size, rasters), size),
            Layer::Picture(p) => (
                p.fill(size, [0.; 4], [0.; 4], (size[0], size[1]))?,
                p.natural(),
            ),
        };
        let to_frac = |dim: Dim, basis: f32| -> f32 {
            match dim {
                Dim::Percent(f) => f.clamp(0., 1.),
                Dim::Px(n) if basis > 0. => (n / basis).clamp(0., 1.),
                _ => 0.,
            }
        };
        let slice = [
            to_frac(self.slice[0], src_size[1]),
            to_frac(self.slice[1], src_size[0]),
            to_frac(self.slice[2], src_size[1]),
            to_frac(self.slice[3], src_size[0]),
        ];
        Some((fill, slice))
    }
}
