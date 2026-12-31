//! CSSOM §6.7.2 shorthand expansion into longhands and reverse shorthand serialization.
//!
//! Hot-path longhand lookups (`width`, `left`, `color`, `opacity`, `display`, …) are rejected in
//! O(1) via first-byte dispatch in [`is_cssom_shorthand`] and [`parent_shorthands`] so ordinary
//! `el.style` operations incur zero extra allocations.

mod groups;
mod serialize;

use super::shown_value;
use crate::css::{Easing, length, split_outside, words};
pub(crate) use groups::split_alignment;
pub(crate) use serialize::{
    font_stretch_to_shorthand_keyword, serialize_block_with_shorthands, serialize_shorthand,
    serialize_shorthand_from_fn,
};

/// Whether `name` is a CSSOM shorthand handled by expansion and reverse serialization.
#[inline]
pub(crate) fn is_cssom_shorthand(name: &str) -> bool {
    let Some(&first) = name.as_bytes().first() else {
        return false;
    };
    let known = match first {
        b'a' => matches!(name, "animation" | "animation-range"),
        b'b' => matches!(
            name,
            "border"
                | "border-top"
                | "border-right"
                | "border-bottom"
                | "border-left"
                | "border-width"
                | "border-style"
                | "border-color"
                | "border-radius"
                | "border-image"
        ),
        b'c' => name == "contain-intrinsic-size",
        b'f' => matches!(
            name,
            "flex" | "flex-flow" | "font" | "font-synthesis" | "font-variant"
        ),
        b'g' => matches!(
            name,
            "gap" | "grid" | "grid-template" | "grid-area" | "grid-row" | "grid-column"
        ),
        b'i' => name == "inset",
        b'l' => name == "list-style",
        b'm' => name == "margin",
        b'o' => matches!(name, "overflow" | "outline"),
        b'p' => matches!(
            name,
            "padding" | "place-items" | "place-content" | "place-self"
        ),
        b't' => matches!(name, "transition" | "text-wrap"),
        b'w' => name == "white-space",
        _ => false,
    };
    known || !groups::longhands(name).is_empty()
}

/// Shorthands that might already exist unexpanded in a parsed HTML `style="..."` attribute and
/// own `longhand`. Returns `&[]` in O(1) for unrelated properties (`width`, `color`, `opacity`…).
#[inline]
pub(crate) fn parent_shorthands(longhand: &str) -> &'static [&'static str] {
    match physical_parents(longhand) {
        [] => groups::parents(longhand),
        found => found,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep the reverse shorthand index in a single byte-dispatched lookup table"
)]
fn physical_parents(longhand: &str) -> &'static [&'static str] {
    let Some(&first) = longhand.as_bytes().first() else {
        return &[];
    };
    match first {
        b'a' => match longhand {
            "align-items" => &["place-items"],
            "align-content" => &["place-content"],
            "align-self" => &["place-self"],
            "animation-range-start" | "animation-range-end" => &["animation", "animation-range"],
            _ if longhand.starts_with("animation-") => &["animation"],
            _ => &[],
        },
        b'b' => match longhand {
            "bottom" => &["inset"],
            _ if longhand.starts_with("border-top-")
                && longhand != "border-top-left-radius"
                && longhand != "border-top-right-radius" =>
            {
                &[
                    "border",
                    "border-top",
                    "border-width",
                    "border-style",
                    "border-color",
                ]
            }
            _ if longhand.starts_with("border-right-") => &[
                "border",
                "border-right",
                "border-width",
                "border-style",
                "border-color",
            ],
            _ if longhand.starts_with("border-bottom-")
                && longhand != "border-bottom-left-radius"
                && longhand != "border-bottom-right-radius" =>
            {
                &[
                    "border",
                    "border-bottom",
                    "border-width",
                    "border-style",
                    "border-color",
                ]
            }
            _ if longhand.starts_with("border-left-") => &[
                "border",
                "border-left",
                "border-width",
                "border-style",
                "border-color",
            ],
            _ if longhand.starts_with("border-image-") => &["border", "border-image"],
            "border-top-left-radius"
            | "border-top-right-radius"
            | "border-bottom-right-radius"
            | "border-bottom-left-radius" => &["border-radius"],
            _ => &[],
        },
        b'c' => match longhand {
            "column-gap" => &["gap"],
            "contain-intrinsic-width" | "contain-intrinsic-height" => &["contain-intrinsic-size"],
            _ => &[],
        },
        b'f' => match longhand {
            "flex-grow" | "flex-shrink" | "flex-basis" => &["flex"],
            "flex-direction" | "flex-wrap" => &["flex-flow"],
            "font-synthesis-weight"
            | "font-synthesis-style"
            | "font-synthesis-small-caps"
            | "font-synthesis-position" => &["font-synthesis"],
            _ if longhand.starts_with("font-variant-") => &["font", "font-variant"],
            _ if longhand.starts_with("font-") => &["font"],
            _ => &[],
        },
        b'g' => match longhand {
            "grid-template-rows" | "grid-template-columns" | "grid-template-areas" => {
                &["grid", "grid-template"]
            }
            "grid-auto-rows" | "grid-auto-columns" | "grid-auto-flow" => &["grid"],
            "grid-row-start" | "grid-row-end" => &["grid-area", "grid-row"],
            "grid-column-start" | "grid-column-end" => &["grid-area", "grid-column"],
            _ => &[],
        },
        b'j' => match longhand {
            "justify-items" => &["place-items"],
            "justify-content" => &["place-content"],
            "justify-self" => &["place-self"],
            _ => &[],
        },
        b'l' => match longhand {
            "left" => &["inset"],
            "line-height" => &["font"],
            "list-style-type" | "list-style-position" | "list-style-image" => &["list-style"],
            _ => &[],
        },
        b'm' => match longhand {
            "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => &["margin"],
            _ => &[],
        },
        b'o' => match longhand {
            "overflow-x" | "overflow-y" => &["overflow"],
            "outline-width" | "outline-style" | "outline-color" => &["outline"],
            _ => &[],
        },
        b'p' => match longhand {
            "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => &["padding"],
            _ => &[],
        },
        b'r' => match longhand {
            "right" => &["inset"],
            "row-gap" => &["gap"],
            _ => &[],
        },
        b't' => match longhand {
            "top" => &["inset"],
            "text-wrap-mode" => &["white-space", "text-wrap"],
            "text-wrap-style" => &["text-wrap"],
            _ if longhand.starts_with("transition-") => &["transition"],
            _ => &[],
        },
        b'w' => match longhand {
            "white-space-collapse" | "white-space-trim" => &["white-space"],
            _ => &[],
        },
        _ => &[],
    }
}

pub(crate) const FONT_ALL_LONGHANDS: &[&str] = &[
    "font-style",
    "font-variant-ligatures",
    "font-variant-caps",
    "font-variant-numeric",
    "font-variant-east-asian",
    "font-variant-alternates",
    "font-variant-position",
    "font-variant-emoji",
    "font-weight",
    "font-stretch",
    "font-size",
    "line-height",
    "font-family",
    "font-optical-sizing",
    "font-size-adjust",
    "font-kerning",
    "font-feature-settings",
    "font-variation-settings",
    "font-language-override",
];

pub(crate) const FONT_RESET_ONLY: &[(&str, &str)] = &[
    ("font-variant-ligatures", "normal"),
    ("font-variant-numeric", "normal"),
    ("font-variant-east-asian", "normal"),
    ("font-variant-alternates", "normal"),
    ("font-variant-position", "normal"),
    ("font-variant-emoji", "normal"),
    ("font-optical-sizing", "auto"),
    ("font-size-adjust", "none"),
    ("font-kerning", "auto"),
    ("font-feature-settings", "normal"),
    ("font-variation-settings", "normal"),
    ("font-language-override", "normal"),
];

const FONT_VARIANT_LONGHANDS: &[&str] = &[
    "font-variant-ligatures",
    "font-variant-caps",
    "font-variant-numeric",
    "font-variant-east-asian",
    "font-variant-alternates",
    "font-variant-position",
    "font-variant-emoji",
];

const BORDER_ALL_LONGHANDS: &[&str] = &[
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "border-image-source",
    "border-image-slice",
    "border-image-width",
    "border-image-outset",
    "border-image-repeat",
];

const BORDER_IMAGE_LONGHANDS: &[&str] = &[
    "border-image-source",
    "border-image-slice",
    "border-image-width",
    "border-image-outset",
    "border-image-repeat",
];

const ANIMATION_LONGHANDS: &[&str] = &[
    "animation-duration",
    "animation-timing-function",
    "animation-delay",
    "animation-iteration-count",
    "animation-direction",
    "animation-fill-mode",
    "animation-play-state",
    "animation-name",
    "animation-timeline",
    "animation-range-start",
    "animation-range-end",
];

const TRANSITION_LONGHANDS: &[&str] = &[
    "transition-behavior",
    "transition-duration",
    "transition-timing-function",
    "transition-delay",
    "transition-property",
];

const GRID_LONGHANDS: &[&str] = &[
    "grid-template-rows",
    "grid-template-columns",
    "grid-template-areas",
    "grid-auto-rows",
    "grid-auto-columns",
    "grid-auto-flow",
];

const GRID_TEMPLATE_LONGHANDS: &[&str] = &[
    "grid-template-rows",
    "grid-template-columns",
    "grid-template-areas",
];

/// Every longhand owned by `shorthand`.
#[expect(
    clippy::too_many_lines,
    reason = "Keep the shorthand expansion order in one table shared by parsing and serialization"
)]
pub(crate) fn shorthand_longhands(shorthand: &str) -> &'static [&'static str] {
    match shorthand {
        "margin" => &["margin-top", "margin-right", "margin-bottom", "margin-left"],
        "padding" => &[
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
        "inset" => &["top", "right", "bottom", "left"],
        "border-width" => &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
        "border-style" => &[
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
        "border-color" => &[
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        "border-top" => &["border-top-width", "border-top-style", "border-top-color"],
        "border-right" => &[
            "border-right-width",
            "border-right-style",
            "border-right-color",
        ],
        "border-bottom" => &[
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
        ],
        "border-left" => &[
            "border-left-width",
            "border-left-style",
            "border-left-color",
        ],
        "border-image" => BORDER_IMAGE_LONGHANDS,
        "border" => BORDER_ALL_LONGHANDS,
        "outline" => &["outline-width", "outline-style", "outline-color"],
        "border-radius" => &[
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ],
        "gap" => &["row-gap", "column-gap"],
        "overflow" => &["overflow-x", "overflow-y"],
        "place-items" => &["align-items", "justify-items"],
        "place-content" => &["align-content", "justify-content"],
        "place-self" => &["align-self", "justify-self"],
        "flex" => &["flex-grow", "flex-shrink", "flex-basis"],
        "flex-flow" => &["flex-direction", "flex-wrap"],
        "grid-row" => &["grid-row-start", "grid-row-end"],
        "grid-column" => &["grid-column-start", "grid-column-end"],
        "grid-area" => &[
            "grid-row-start",
            "grid-column-start",
            "grid-row-end",
            "grid-column-end",
        ],
        "grid-template" => GRID_TEMPLATE_LONGHANDS,
        "grid" => GRID_LONGHANDS,
        "transition" => TRANSITION_LONGHANDS,
        "animation" => ANIMATION_LONGHANDS,
        "animation-range" => &["animation-range-start", "animation-range-end"],
        "white-space" => &["white-space-collapse", "text-wrap-mode", "white-space-trim"],
        "text-wrap" => &["text-wrap-mode", "text-wrap-style"],
        "list-style" => &["list-style-position", "list-style-image", "list-style-type"],
        "contain-intrinsic-size" => &["contain-intrinsic-width", "contain-intrinsic-height"],
        "font-synthesis" => &[
            "font-synthesis-weight",
            "font-synthesis-style",
            "font-synthesis-small-caps",
            "font-synthesis-position",
        ],
        "font-variant" => FONT_VARIANT_LONGHANDS,
        "font" => FONT_ALL_LONGHANDS,
        _ => groups::longhands(shorthand),
    }
}

pub(super) fn is_css_wide(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer"
    )
}

/// Expands a validated shorthand declaration into its canonical longhand declarations.
/// Returns `None` for values that must stay unexpanded (e.g. `var()` / `env()` or system fonts).
pub(crate) fn expand_shorthand(name: &str, value: &str) -> Option<Vec<(&'static str, String)>> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.contains("var(") || trimmed.contains("env(") {
        return None;
    }
    let longhands = shorthand_longhands(name);
    if longhands.is_empty() {
        return None;
    }
    if is_css_wide(trimmed) {
        let kw = trimmed.to_ascii_lowercase();
        return Some(longhands.iter().map(|&lh| (lh, kw.clone())).collect());
    }
    match name {
        "margin" | "padding" | "inset" | "border-width" | "border-style" | "border-color" => {
            let sides = expand_box_4(trimmed);
            Some(
                longhands
                    .iter()
                    .zip(sides)
                    .map(|(&lh, v)| (lh, v))
                    .collect(),
            )
        }
        "border-top" | "border-right" | "border-bottom" | "border-left" | "outline" => {
            let (w, s, c) = parse_border_triple(trimmed);
            Some(vec![
                (longhands[0], w),
                (longhands[1], s),
                (longhands[2], c),
            ])
        }
        "border-image" => Some(expand_border_image(trimmed)),
        "border" => Some(expand_border_sides(trimmed)),
        "border-radius" => Some(expand_border_radius(trimmed)),
        "gap" => {
            let parts = words(trimmed);
            let row = parts.first().copied().unwrap_or("normal").to_owned();
            let col = parts
                .get(1)
                .copied()
                .map_or_else(|| row.clone(), str::to_owned);
            Some(vec![("row-gap", row), ("column-gap", col)])
        }
        "overflow" => {
            let parts = words(trimmed);
            let x = parts
                .first()
                .copied()
                .unwrap_or("visible")
                .to_ascii_lowercase();
            let y = parts
                .get(1)
                .map_or_else(|| x.clone(), |s| s.to_ascii_lowercase());
            Some(vec![("overflow-x", x), ("overflow-y", y)])
        }
        "place-items" | "place-content" | "place-self" => {
            let (align, justify) = split_alignment(name, trimmed);
            Some(vec![(longhands[0], align), (longhands[1], justify)])
        }
        "flex" => Some(expand_flex(trimmed)),
        "flex-flow" => expand_flex_flow(trimmed),
        "grid-row" => expand_grid_lines(trimmed, &["grid-row-start", "grid-row-end"]),
        "grid-column" => expand_grid_lines(trimmed, &["grid-column-start", "grid-column-end"]),
        "grid-area" => expand_grid_area(trimmed),
        "grid-template" => expand_grid_template(trimmed),
        "grid" => expand_grid(trimmed),
        "transition" => Some(expand_transition(trimmed)),
        "animation" => expand_animation(trimmed),
        "animation-range" => expand_animation_range(trimmed),
        "white-space" => expand_white_space(trimmed),
        "text-wrap" => expand_text_wrap(trimmed),
        "list-style" => Some(expand_list_style(trimmed)),
        "contain-intrinsic-size" => Some(expand_contain_intrinsic_size(trimmed)),
        "font-synthesis" => Some(expand_font_synthesis(trimmed)),
        "font-variant" => Some(expand_font_variant(trimmed)),
        "font" => expand_font(trimmed),
        _ => groups::expand(name, trimmed),
    }
}

fn expand_border_sides(trimmed: &str) -> Vec<(&'static str, String)> {
    let (w, s, c) = parse_border_triple(trimmed);
    vec![
        ("border-top-width", w.clone()),
        ("border-right-width", w.clone()),
        ("border-bottom-width", w.clone()),
        ("border-left-width", w),
        ("border-top-style", s.clone()),
        ("border-right-style", s.clone()),
        ("border-bottom-style", s.clone()),
        ("border-left-style", s),
        ("border-top-color", c.clone()),
        ("border-right-color", c.clone()),
        ("border-bottom-color", c.clone()),
        ("border-left-color", c),
        ("border-image-source", "none".to_owned()),
        ("border-image-slice", "100%".to_owned()),
        ("border-image-width", "1".to_owned()),
        ("border-image-outset", "0".to_owned()),
        ("border-image-repeat", "stretch".to_owned()),
    ]
}

fn expand_box_4(value: &str) -> [String; 4] {
    let parts: Vec<String> = split_outside(value, ' ')
        .into_iter()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    let p = |i: usize| parts.get(i).cloned().unwrap_or_else(|| "0px".to_owned());
    match parts.len() {
        1 => [p(0), p(0), p(0), p(0)],
        2 => [p(0), p(1), p(0), p(1)],
        3 => [p(0), p(1), p(2), p(1)],
        _ => [p(0), p(1), p(2), p(3)],
    }
}

fn parse_border_triple(value: &str) -> (String, String, String) {
    let mut width = "medium".to_owned();
    let mut style = "none".to_owned();
    let mut col = "currentcolor".to_owned();
    for tok in split_outside(value, ' ') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "thin" | "medium" | "thick")
            || length(tok, 16.).is_some()
            || lower.starts_with("calc(")
        {
            width = if tok == "0" {
                "0px".to_owned()
            } else {
                tok.to_owned()
            };
        } else if matches!(
            lower.as_str(),
            "none"
                | "hidden"
                | "solid"
                | "dashed"
                | "dotted"
                | "double"
                | "groove"
                | "ridge"
                | "inset"
                | "outset"
        ) {
            style = lower;
        } else {
            col = tok.to_owned();
        }
    }
    (width, style, col)
}

fn expand_border_image(value: &str) -> Vec<(&'static str, String)> {
    if value.eq_ignore_ascii_case("none") {
        return vec![
            ("border-image-source", "none".to_owned()),
            ("border-image-slice", "100%".to_owned()),
            ("border-image-width", "1".to_owned()),
            ("border-image-outset", "0".to_owned()),
            ("border-image-repeat", "stretch".to_owned()),
        ];
    }
    let mut source = "none".to_owned();
    let (mut slice_p, mut width_p, mut outset_p, mut repeat_p) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut stage = 0u8;
    for raw in split_outside(value, ' ') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let sub: Vec<String> = if !raw.contains('(') && raw.contains('/') {
            let mut v = Vec::new();
            for (i, part) in raw.split('/').enumerate() {
                if i > 0 {
                    v.push("/".to_owned());
                }
                if !part.is_empty() {
                    v.push(part.to_owned());
                }
            }
            v
        } else {
            vec![raw.to_owned()]
        };
        for tok in sub {
            let lower = tok.to_ascii_lowercase();
            if tok == "/" {
                stage = (stage + 1).min(2);
            } else if lower.starts_with("url(") || lower.contains("gradient(") {
                source = tok;
            } else if lower == "none" {
                source = "none".to_owned();
            } else if matches!(lower.as_str(), "stretch" | "repeat" | "round" | "space") {
                repeat_p.push(lower);
            } else if lower == "fill" {
                slice_p.push("fill".to_owned());
            } else {
                match stage {
                    0 => slice_p.push(tok),
                    1 => width_p.push(tok),
                    _ => outset_p.push(tok),
                }
            }
        }
    }
    let or = |v: Vec<String>, d: &str| {
        if v.is_empty() {
            d.to_owned()
        } else {
            v.join(" ")
        }
    };
    vec![
        ("border-image-source", source),
        ("border-image-slice", or(slice_p, "100%")),
        ("border-image-width", or(width_p, "1")),
        ("border-image-outset", or(outset_p, "0")),
        ("border-image-repeat", or(repeat_p, "stretch")),
    ]
}

fn expand_border_radius(value: &str) -> Vec<(&'static str, String)> {
    const CORNERS: [&str; 4] = [
        "border-top-left-radius",
        "border-top-right-radius",
        "border-bottom-right-radius",
        "border-bottom-left-radius",
    ];
    let (h_raw, v_raw) = match value.split_once('/') {
        Some((h, v)) => (h, Some(v)),
        None => (value, None),
    };
    let h = expand_box_4(h_raw);
    let v = v_raw.map(expand_box_4);
    CORNERS
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let val = match &v {
                Some(vs) if vs[i] != h[i] => format!("{} {}", h[i], vs[i]),
                _ => h[i].clone(),
            };
            (c, val)
        })
        .collect()
}

fn is_plain_num(s: &str) -> bool {
    let first = s.as_bytes().first().copied();
    first.is_some_and(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
        && s.parse::<f64>().is_ok_and(f64::is_finite)
}

fn expand_flex(value: &str) -> Vec<(&'static str, String)> {
    let parts = words(value);
    if parts.len() == 1 {
        let lower = parts[0].to_ascii_lowercase();
        if lower == "none" {
            return vec![
                ("flex-grow", "0".to_owned()),
                ("flex-shrink", "0".to_owned()),
                ("flex-basis", "auto".to_owned()),
            ];
        }
        if lower == "auto" {
            return vec![
                ("flex-grow", "1".to_owned()),
                ("flex-shrink", "1".to_owned()),
                ("flex-basis", "auto".to_owned()),
            ];
        }
    }
    let (mut grow, mut shrink, mut basis): (Option<String>, Option<String>, Option<String>) =
        (None, None, None);
    for tok in parts {
        if is_plain_num(tok) {
            if grow.is_none() {
                grow = Some(clean_num_str(tok));
            } else if shrink.is_none() {
                shrink = Some(clean_num_str(tok));
            } else {
                basis = Some(if tok == "0" {
                    "0px".to_owned()
                } else {
                    tok.to_owned()
                });
            }
        } else {
            basis = Some(tok.to_owned());
        }
    }
    vec![
        ("flex-grow", grow.unwrap_or_else(|| "1".to_owned())),
        ("flex-shrink", shrink.unwrap_or_else(|| "1".to_owned())),
        ("flex-basis", basis.unwrap_or_else(|| "0%".to_owned())),
    ]
}

fn clean_num_str(s: &str) -> String {
    if let Ok(n) = s.parse::<f64>()
        && n.is_finite()
    {
        if n == 0. {
            return "0".to_owned();
        }
        if n.fract() == 0. && n.abs() < 1e15 {
            return format!("{}", n as i64);
        }
        return format!("{n}");
    }
    s.to_owned()
}

fn expand_flex_flow(value: &str) -> Option<Vec<(&'static str, String)>> {
    let mut dir = "row".to_owned();
    let mut wrap = "nowrap".to_owned();
    for tok in words(value) {
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "nowrap" | "wrap" | "wrap-reverse") {
            wrap = lower;
        } else if matches!(
            lower.as_str(),
            "row" | "row-reverse" | "column" | "column-reverse"
        ) {
            dir = lower;
        } else {
            return None;
        }
    }
    Some(vec![("flex-direction", dir), ("flex-wrap", wrap)])
}

fn canonical_grid_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(s) = crate::css::specified_text("grid-row-start", trimmed) {
        return Some(s);
    }
    Some(trimmed.to_owned())
}

fn is_single_grid_ident(line: &str) -> bool {
    !line.contains(' ') && line != "auto" && !is_plain_num(line)
}

fn grid_line_default(start: &str) -> String {
    if is_single_grid_ident(start) {
        start.to_owned()
    } else {
        "auto".to_owned()
    }
}

fn expand_grid_lines(
    value: &str,
    targets: &[&'static str; 2],
) -> Option<Vec<(&'static str, String)>> {
    let parts = split_outside(value, '/');
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let start = canonical_grid_line(&parts[0])?;
    let end = match parts.get(1) {
        Some(p) => canonical_grid_line(p)?,
        None => grid_line_default(&start),
    };
    Some(vec![(targets[0], start), (targets[1], end)])
}

fn expand_grid_area(value: &str) -> Option<Vec<(&'static str, String)>> {
    let parts = split_outside(value, '/');
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let rs = canonical_grid_line(&parts[0])?;
    let cs = match parts.get(1) {
        Some(p) => canonical_grid_line(p)?,
        None => grid_line_default(&rs),
    };
    let re = match parts.get(2) {
        Some(p) => canonical_grid_line(p)?,
        None => grid_line_default(&rs),
    };
    let ce = match parts.get(3) {
        Some(p) => canonical_grid_line(p)?,
        None => grid_line_default(&cs),
    };
    Some(vec![
        ("grid-row-start", rs),
        ("grid-column-start", cs),
        ("grid-row-end", re),
        ("grid-column-end", ce),
    ])
}

fn clean_track_list(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "none".to_owned();
    }
    crate::css::specified_text("grid-template-rows", trimmed).unwrap_or_else(|| trimmed.to_owned())
}

fn expand_grid_template(value: &str) -> Option<Vec<(&'static str, String)>> {
    if value.eq_ignore_ascii_case("none") {
        return Some(vec![
            ("grid-template-rows", "none".to_owned()),
            ("grid-template-columns", "none".to_owned()),
            ("grid-template-areas", "none".to_owned()),
        ]);
    }
    let parts = split_outside(value, '/');
    if !value.contains(['"', '\'']) {
        if parts.len() != 2 {
            return None;
        }
        return Some(vec![
            ("grid-template-rows", clean_track_list(&parts[0])),
            ("grid-template-columns", clean_track_list(&parts[1])),
            ("grid-template-areas", "none".to_owned()),
        ]);
    }
    let rows_part = parts.first().map_or("", String::as_str);
    let cols_part = parts.get(1).map_or("none", |s| s.trim());
    let mut areas = Vec::new();
    let mut rows = Vec::new();
    let mut expect_size = false;
    for tok in words(rows_part) {
        if tok.starts_with(['"', '\'']) {
            if expect_size {
                rows.push("auto".to_owned());
            }
            if let Some(norm) = crate::css::specified_text("grid-template-areas", tok) {
                areas.push(norm);
            } else {
                areas.push(tok.to_owned());
            }
            expect_size = true;
        } else if tok.starts_with('[') {
            if expect_size {
                rows.push("auto".to_owned());
                expect_size = false;
            }
            rows.push(tok.to_owned());
        } else if expect_size {
            rows.push(tok.to_owned());
            expect_size = false;
        }
    }
    if expect_size {
        rows.push("auto".to_owned());
    }
    let rows_str = if rows.is_empty() {
        "none".to_owned()
    } else {
        clean_track_list(&rows.join(" "))
    };
    let cols_str = if cols_part.is_empty() || cols_part.eq_ignore_ascii_case("none") {
        "none".to_owned()
    } else {
        clean_track_list(cols_part)
    };
    let areas_str = if areas.is_empty() {
        "none".to_owned()
    } else {
        areas.join(" ")
    };
    Some(vec![
        ("grid-template-rows", rows_str),
        ("grid-template-columns", cols_str),
        ("grid-template-areas", areas_str),
    ])
}

fn expand_grid(value: &str) -> Option<Vec<(&'static str, String)>> {
    if value.eq_ignore_ascii_case("none") {
        return Some(vec![
            ("grid-template-rows", "none".to_owned()),
            ("grid-template-columns", "none".to_owned()),
            ("grid-template-areas", "none".to_owned()),
            ("grid-auto-rows", "auto".to_owned()),
            ("grid-auto-columns", "auto".to_owned()),
            ("grid-auto-flow", "row".to_owned()),
        ]);
    }
    let parts = split_outside(value, '/');
    let has_auto_flow = |s: &str| words(s).iter().any(|w| w.eq_ignore_ascii_case("auto-flow"));
    let extract_auto = |s: &str| -> (bool, String) {
        let mut dense = false;
        let mut tracks = Vec::new();
        for tok in words(s) {
            if tok.eq_ignore_ascii_case("auto-flow") {
                continue;
            }
            if tok.eq_ignore_ascii_case("dense") {
                dense = true;
            } else {
                tracks.push(tok);
            }
        }
        let track_str = if tracks.is_empty() {
            "auto".to_owned()
        } else {
            tracks.join(" ")
        };
        (dense, track_str)
    };
    if parts.len() == 2 && has_auto_flow(&parts[0]) {
        let (dense, auto_rows) = extract_auto(&parts[0]);
        let cols = clean_track_list(&parts[1]);
        return Some(vec![
            ("grid-template-rows", "none".to_owned()),
            ("grid-template-columns", cols),
            ("grid-template-areas", "none".to_owned()),
            ("grid-auto-rows", auto_rows),
            ("grid-auto-columns", "auto".to_owned()),
            (
                "grid-auto-flow",
                if dense { "row dense" } else { "row" }.to_owned(),
            ),
        ]);
    }
    if parts.len() == 2 && has_auto_flow(&parts[1]) {
        let rows = clean_track_list(&parts[0]);
        let (dense, auto_cols) = extract_auto(&parts[1]);
        return Some(vec![
            ("grid-template-rows", rows),
            ("grid-template-columns", "none".to_owned()),
            ("grid-template-areas", "none".to_owned()),
            ("grid-auto-rows", "auto".to_owned()),
            ("grid-auto-columns", auto_cols),
            (
                "grid-auto-flow",
                if dense { "column dense" } else { "column" }.to_owned(),
            ),
        ]);
    }
    let mut out = expand_grid_template(value)?;
    out.push(("grid-auto-rows", "auto".to_owned()));
    out.push(("grid-auto-columns", "auto".to_owned()));
    out.push(("grid-auto-flow", "row".to_owned()));
    Some(out)
}

fn is_time_tok(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    lower
        .strip_suffix("ms")
        .or_else(|| lower.strip_suffix('s'))
        .is_some_and(is_plain_num)
}

fn expand_transition(value: &str) -> Vec<(&'static str, String)> {
    let (mut props, mut durs, mut timings, mut delays, mut behaviors) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for layer in split_outside(value, ',') {
        let (mut prop, mut dur, mut timing, mut delay, mut beh) = (None, None, None, None, None);
        for tok in split_outside(&layer, ' ') {
            let tok = tok.trim();
            if tok.is_empty() {
                continue;
            }
            let lower = tok.to_ascii_lowercase();
            if is_time_tok(tok) {
                if dur.is_none() {
                    dur = Some(lower);
                } else if delay.is_none() {
                    delay = Some(lower);
                }
            } else if Easing::is_easing(tok) && timing.is_none() {
                timing = Some(shown_value("transition-timing-function", tok));
            } else if matches!(lower.as_str(), "normal" | "allow-discrete") && beh.is_none() {
                beh = Some(lower);
            } else if prop.is_none() {
                prop = Some(if matches!(lower.as_str(), "all" | "none") {
                    lower
                } else {
                    tok.to_owned()
                });
            }
        }
        props.push(prop.unwrap_or_else(|| "all".to_owned()));
        durs.push(dur.unwrap_or_else(|| "0s".to_owned()));
        timings.push(timing.unwrap_or_else(|| "ease".to_owned()));
        delays.push(delay.unwrap_or_else(|| "0s".to_owned()));
        behaviors.push(beh.unwrap_or_else(|| "normal".to_owned()));
    }
    vec![
        ("transition-behavior", behaviors.join(", ")),
        ("transition-duration", durs.join(", ")),
        ("transition-timing-function", timings.join(", ")),
        ("transition-delay", delays.join(", ")),
        ("transition-property", props.join(", ")),
    ]
}

fn expand_animation(value: &str) -> Option<Vec<(&'static str, String)>> {
    let (mut durs, mut timings, mut delays, mut counts, mut dirs, mut fills, mut states, mut names) = (
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    for layer in split_outside(value, ',') {
        let (mut dur, mut timing, mut delay, mut count, mut dir, mut fill, mut state, mut name) =
            (None, None, None, None, None, None, None, None);
        for tok in split_outside(&layer, ' ') {
            let tok = tok.trim();
            if tok.is_empty() {
                continue;
            }
            let lower = tok.to_ascii_lowercase();
            if is_time_tok(tok) {
                if dur.is_none() {
                    dur = Some(lower);
                } else if delay.is_none() {
                    delay = Some(lower);
                }
            } else if Easing::is_easing(tok) && timing.is_none() {
                timing = Some(shown_value("animation-timing-function", tok));
            } else if (lower == "infinite" || is_plain_num(tok)) && count.is_none() {
                count = Some(if lower == "infinite" {
                    lower
                } else {
                    clean_num_str(tok)
                });
            } else if matches!(
                lower.as_str(),
                "normal" | "reverse" | "alternate" | "alternate-reverse"
            ) && dir.is_none()
            {
                dir = Some(lower);
            } else if matches!(lower.as_str(), "none" | "forwards" | "backwards" | "both")
                && fill.is_none()
            {
                fill = Some(lower);
            } else if matches!(lower.as_str(), "running" | "paused") && state.is_none() {
                state = Some(lower);
            } else if name.is_none() {
                if tok.contains('(') && !tok.starts_with(['"', '\'']) {
                    return None;
                }
                name = Some(shown_value("animation-name", tok));
            }
        }
        durs.push(dur.unwrap_or_else(|| "auto".to_owned()));
        timings.push(timing.unwrap_or_else(|| "ease".to_owned()));
        delays.push(delay.unwrap_or_else(|| "0s".to_owned()));
        counts.push(count.unwrap_or_else(|| "1".to_owned()));
        dirs.push(dir.unwrap_or_else(|| "normal".to_owned()));
        fills.push(fill.unwrap_or_else(|| "none".to_owned()));
        states.push(state.unwrap_or_else(|| "running".to_owned()));
        names.push(name.unwrap_or_else(|| "none".to_owned()));
    }
    Some(vec![
        ("animation-duration", durs.join(", ")),
        ("animation-timing-function", timings.join(", ")),
        ("animation-delay", delays.join(", ")),
        ("animation-iteration-count", counts.join(", ")),
        ("animation-direction", dirs.join(", ")),
        ("animation-fill-mode", fills.join(", ")),
        ("animation-play-state", states.join(", ")),
        ("animation-name", names.join(", ")),
        ("animation-timeline", "auto".to_owned()),
        ("animation-range-start", "normal".to_owned()),
        ("animation-range-end", "normal".to_owned()),
    ])
}

const RANGE_NAMES: &[&str] = &[
    "cover",
    "contain",
    "entry",
    "exit",
    "entry-crossing",
    "exit-crossing",
    "scroll",
];

fn expand_animation_range(value: &str) -> Option<Vec<(&'static str, String)>> {
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    for layer in split_outside(value, ',') {
        let toks = words(&layer);
        if toks.is_empty() {
            return None;
        }
        let is_rname = |t: &str| RANGE_NAMES.contains(&t.to_ascii_lowercase().as_str());
        let (s_name, s_off, at) = if toks[0].eq_ignore_ascii_case("normal") {
            (None, Some("normal".to_owned()), 1)
        } else if is_rname(toks[0]) {
            let name = toks[0].to_ascii_lowercase();
            if let Some(&next) = toks.get(1)
                && !is_rname(next)
                && !next.eq_ignore_ascii_case("normal")
            {
                (Some(name), Some(shown_value("width", next)), 2)
            } else {
                (Some(name), None, 1)
            }
        } else {
            (None, Some(shown_value("width", toks[0])), 1)
        };
        let start_str = match (&s_name, &s_off) {
            (Some(n), Some(o)) if o != "0%" => format!("{n} {o}"),
            (Some(n), _) => n.clone(),
            (None, Some(o)) => o.clone(),
            (None, None) => "normal".to_owned(),
        };
        let end_str = if at >= toks.len() {
            match &s_name {
                Some(n) => n.clone(),
                None => "normal".to_owned(),
            }
        } else {
            let (e_name, e_off, end_at) = if toks[at].eq_ignore_ascii_case("normal") {
                (None, Some("normal".to_owned()), at + 1)
            } else if is_rname(toks[at]) {
                let name = toks[at].to_ascii_lowercase();
                if let Some(&next) = toks.get(at + 1)
                    && !is_rname(next)
                    && !next.eq_ignore_ascii_case("normal")
                {
                    (Some(name), Some(shown_value("width", next)), at + 2)
                } else {
                    (Some(name), None, at + 1)
                }
            } else {
                (None, Some(shown_value("width", toks[at])), at + 1)
            };
            if end_at != toks.len() {
                return None;
            }
            match (&e_name, &e_off) {
                (Some(n), Some(o)) if o != "100%" => format!("{n} {o}"),
                (Some(n), _) => n.clone(),
                (None, Some(o)) => o.clone(),
                (None, None) => "normal".to_owned(),
            }
        };
        starts.push(start_str);
        ends.push(end_str);
    }
    Some(vec![
        ("animation-range-start", starts.join(", ")),
        ("animation-range-end", ends.join(", ")),
    ])
}

pub(crate) fn parse_white_space_longhands(
    value: &str,
) -> Option<(&'static str, &'static str, String)> {
    let toks = words(value);
    if toks.len() == 1 {
        let lower = toks[0].to_ascii_lowercase();
        let single = match lower.as_str() {
            "normal" => Some(("collapse", "wrap", "none".to_owned())),
            "pre" => Some(("preserve", "nowrap", "none".to_owned())),
            "pre-wrap" => Some(("preserve", "wrap", "none".to_owned())),
            "pre-line" => Some(("preserve-breaks", "wrap", "none".to_owned())),
            "nowrap" => Some(("collapse", "nowrap", "none".to_owned())),
            "break-spaces" => Some(("break-spaces", "wrap", "none".to_owned())),
            _ => None,
        };
        if single.is_some() {
            return single;
        }
    }
    let (mut collapse, mut wrap) = ("collapse", "wrap");
    let mut trims: Vec<&str> = Vec::new();
    for tok in toks {
        match tok.to_ascii_lowercase().as_str() {
            "collapse" => collapse = "collapse",
            "preserve" => collapse = "preserve",
            "preserve-breaks" => collapse = "preserve-breaks",
            "preserve-spaces" => collapse = "preserve-spaces",
            "break-spaces" => collapse = "break-spaces",
            "wrap" => wrap = "wrap",
            "nowrap" => wrap = "nowrap",
            "none" => {}
            "discard-before" => trims.push("discard-before"),
            "discard-after" => trims.push("discard-after"),
            "discard-inner" => trims.push("discard-inner"),
            _ => return None,
        }
    }
    let trim_str = if trims.is_empty() {
        "none".to_owned()
    } else {
        ["discard-before", "discard-after", "discard-inner"]
            .into_iter()
            .filter(|k| trims.contains(k))
            .collect::<Vec<_>>()
            .join(" ")
    };
    Some((collapse, wrap, trim_str))
}

fn expand_white_space(value: &str) -> Option<Vec<(&'static str, String)>> {
    let (c, w, t) = parse_white_space_longhands(value)?;
    Some(vec![
        ("white-space-collapse", c.to_owned()),
        ("text-wrap-mode", w.to_owned()),
        ("white-space-trim", t),
    ])
}

fn expand_text_wrap(value: &str) -> Option<Vec<(&'static str, String)>> {
    let (mut mode, mut style) = ("wrap", "auto");
    for tok in words(value) {
        match tok.to_ascii_lowercase().as_str() {
            "wrap" => mode = "wrap",
            "nowrap" => mode = "nowrap",
            "auto" => style = "auto",
            "balance" => style = "balance",
            "stable" => style = "stable",
            "pretty" => style = "pretty",
            "avoid-orphans" => style = "avoid-orphans",
            _ => return None,
        }
    }
    Some(vec![
        ("text-wrap-mode", mode.to_owned()),
        ("text-wrap-style", style.to_owned()),
    ])
}

fn expand_list_style(value: &str) -> Vec<(&'static str, String)> {
    let mut position = "outside".to_owned();
    let mut image = None;
    let mut kind = None;
    let mut nones = 0;
    for tok in split_outside(value, ' ') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "inside" | "outside") {
            position = lower;
        } else if lower == "none" {
            nones += 1;
        } else if lower.starts_with("url(") || lower.contains("gradient(") {
            image = Some(tok.to_owned());
        } else {
            kind = Some(tok.to_owned());
        }
    }
    let kind = match kind {
        Some(k) => k,
        None if nones > 0 => "none".to_owned(),
        None => "disc".to_owned(),
    };
    vec![
        ("list-style-position", position),
        (
            "list-style-image",
            image.unwrap_or_else(|| "none".to_owned()),
        ),
        ("list-style-type", kind),
    ]
}

fn expand_contain_intrinsic_size(value: &str) -> Vec<(&'static str, String)> {
    let mut items = Vec::new();
    let toks = words(value);
    let mut i = 0;
    while i < toks.len() {
        if toks[i].eq_ignore_ascii_case("auto") && i + 1 < toks.len() {
            items.push(format!("auto {}", toks[i + 1]));
            i += 2;
        } else {
            items.push(toks[i].to_owned());
            i += 1;
        }
    }
    let (w, h) = match items.as_slice() {
        [one] => (one.clone(), one.clone()),
        [a, b, ..] => (a.clone(), b.clone()),
        [] => ("none".to_owned(), "none".to_owned()),
    };
    vec![
        ("contain-intrinsic-width", w),
        ("contain-intrinsic-height", h),
    ]
}

fn expand_font_synthesis(value: &str) -> Vec<(&'static str, String)> {
    let (mut w, mut s, mut c, mut p) = ("none", "none", "none", "none");
    for tok in words(value) {
        match tok.to_ascii_lowercase().as_str() {
            "weight" => w = "auto",
            "style" => s = "auto",
            "oblique-only" => s = "oblique-only",
            "small-caps" => c = "auto",
            "position" => p = "auto",
            _ => {}
        }
    }
    vec![
        ("font-synthesis-weight", w.to_owned()),
        ("font-synthesis-style", s.to_owned()),
        ("font-synthesis-small-caps", c.to_owned()),
        ("font-synthesis-position", p.to_owned()),
    ]
}

fn expand_font_variant(value: &str) -> Vec<(&'static str, String)> {
    let trimmed = value.trim().to_ascii_lowercase();
    if trimmed == "normal" {
        return FONT_VARIANT_LONGHANDS
            .iter()
            .map(|&lh| (lh, "normal".to_owned()))
            .collect();
    }
    if trimmed == "none" {
        return vec![
            ("font-variant-ligatures", "none".to_owned()),
            ("font-variant-caps", "normal".to_owned()),
            ("font-variant-numeric", "normal".to_owned()),
            ("font-variant-east-asian", "normal".to_owned()),
            ("font-variant-alternates", "normal".to_owned()),
            ("font-variant-position", "normal".to_owned()),
            ("font-variant-emoji", "normal".to_owned()),
        ];
    }
    let (mut lig, mut caps, mut num, mut ea, mut alt, mut pos, mut emoji) = (
        Vec::new(),
        "normal".to_owned(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        "normal".to_owned(),
        "normal".to_owned(),
    );
    for tok in words(value) {
        let lower = tok.to_ascii_lowercase();
        match lower.as_str() {
            "small-caps" | "all-small-caps" | "petite-caps" | "all-petite-caps" | "unicase"
            | "titling-caps" => caps = lower,
            "sub" | "super" => pos = lower,
            "text" | "emoji" | "unicode" => emoji = lower,
            "common-ligatures"
            | "no-common-ligatures"
            | "discretionary-ligatures"
            | "no-discretionary-ligatures"
            | "historical-ligatures"
            | "no-historical-ligatures"
            | "contextual"
            | "no-contextual" => lig.push(lower),
            "lining-nums" | "oldstyle-nums" | "proportional-nums" | "tabular-nums"
            | "diagonal-fractions" | "stacked-fractions" | "ordinal" | "slashed-zero" => {
                num.push(lower)
            }
            "jis78" | "jis83" | "jis90" | "jis04" | "simplified" | "traditional" | "full-width"
            | "proportional-width" | "ruby" => ea.push(lower),
            _ => alt.push(tok.to_owned()),
        }
    }
    let or = |v: Vec<String>| {
        if v.is_empty() {
            "normal".to_owned()
        } else {
            v.join(" ")
        }
    };
    vec![
        ("font-variant-ligatures", or(lig)),
        ("font-variant-caps", caps),
        ("font-variant-numeric", or(num)),
        ("font-variant-east-asian", or(ea)),
        ("font-variant-alternates", or(alt)),
        ("font-variant-position", pos),
        ("font-variant-emoji", emoji),
    ]
}

fn expand_font(value: &str) -> Option<Vec<(&'static str, String)>> {
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar"
    ) {
        // System fonts stay unexpanded on CSSOM specified values so `style.font` reads back the keyword.
        return None;
    }
    let core = crate::css::font_longhands(value)?;
    let mut out = Vec::with_capacity(FONT_ALL_LONGHANDS.len());
    let mut variant_caps = "normal".to_owned();
    for (k, v) in core {
        if k == "font-variant" {
            variant_caps = v;
        } else {
            out.push((k, v));
        }
    }
    out.push(("font-variant-caps", variant_caps));
    for &(lh, init) in FONT_RESET_ONLY {
        out.push((lh, init.to_owned()));
    }
    Some(out)
}
