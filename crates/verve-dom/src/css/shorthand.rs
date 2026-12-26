//! Shorthand properties opened into their longhands: `padding` into its four sides, `border`
//! into widths, styles and colors. What this engine reads of a value is its longhands; the
//! shorthand is kept too, as written, for `getComputedStyle` to answer.

use super::calc::{length, milliseconds};
use super::cascade::Style;
use super::easing::Easing;
use super::layers::Layered;
use super::syntax::{split_outside, words};
use super::values::ROOT_FONT_SIZE;
use crate::cssom::shorthand::{FONT_ALL_LONGHANDS, FONT_RESET_ONLY};

/// 按字体长属性的语法区分简写前缀与字号，避免把数字型 calc 当成长度。
pub(crate) fn font_longhands(value: &str) -> Option<Vec<(&'static str, String)>> {
    let parts = super::serialize::parts(value);
    if let [system] = parts.as_slice()
        && matches!(
            system.to_ascii_lowercase().as_str(),
            "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar"
        )
    {
        return Some(vec![
            ("font-style", "normal".into()),
            ("font-variant", "normal".into()),
            ("font-variant-caps", "normal".into()),
            ("font-weight", "400".into()),
            ("font-stretch", "100%".into()),
            ("font-size", "16px".into()),
            ("line-height", "normal".into()),
            ("font-family", "sans-serif".into()),
        ]);
    }
    let mut style = "normal".to_owned();
    let mut variant = "normal".to_owned();
    let mut weight = "normal".to_owned();
    let mut stretch = "normal".to_owned();
    let mut prefix_count = 0;
    let mut index = 0;
    while let Some(part) = parts.get(index) {
        let lower = part.to_ascii_lowercase();
        // 数字型 calc 可作权重，长度型 calc 和带单位的零应保留为字号。
        if super::grammar::checked("font-size", part) == Some(true) {
            break;
        }
        prefix_count += 1;
        if prefix_count > 4 {
            return None;
        }
        match lower.as_str() {
            "normal" => {}
            "italic" if style == "normal" => style = lower,
            "oblique" if style == "normal" => {
                style = lower;
                if let Some(angle) = parts.get(index + 1)
                    && super::grammar::checked("font-style", &format!("oblique {angle}"))
                        == Some(true)
                {
                    style = format!("oblique {angle}");
                    index += 1;
                }
            }
            "small-caps" if variant == "normal" => variant = lower,
            "condensed" | "expanded" | "semi-condensed" | "semi-expanded" | "extra-condensed"
            | "extra-expanded" | "ultra-condensed" | "ultra-expanded"
                if stretch == "normal" =>
            {
                stretch = lower;
            }
            _ if weight == "normal"
                && super::grammar::checked("font-weight", part) == Some(true) =>
            {
                weight = lower;
            }
            _ => return None,
        }
        index += 1;
    }
    let size = parts.get(index)?.clone();
    index += 1;
    let line_height = if parts.get(index).is_some_and(|part| part == "/") {
        let line = parts.get(index + 1)?.clone();
        index += 2;
        line
    } else {
        "normal".to_owned()
    };
    let family = super::serialize::by_commas(parts.get(index..)?)
        .into_iter()
        .map(|words| words.join(" "))
        .collect::<Vec<_>>()
        .join(", ");
    if family.is_empty() || super::grammar::checked("line-height", &line_height) != Some(true) {
        return None;
    }
    Some(vec![
        ("font-style", style),
        ("font-variant", variant.clone()),
        ("font-variant-caps", variant),
        ("font-weight", weight),
        ("font-stretch", stretch),
        ("font-size", size),
        ("line-height", line_height),
        ("font-family", family),
    ])
}

/// Opens one shorthand: writes its longhands and itself into the style.
type Expand = fn(&mut Style, &str, &str);

/// The expansion of the shorthand `key`, if it is one.
pub(super) fn expansion(key: &str) -> Option<Expand> {
    Some(match key {
        "padding" | "margin" | "inset" | "scroll-margin" | "scroll-padding" => sides,
        "border-width" | "border-style" | "border-color" => border_sides,
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" | "outline"
        | "column-rule" => border,
        "border-radius" => radius,
        "border-image" => border_image,
        "background" => background,
        "mask" => mask,
        "text-decoration" => text_decoration,
        "gap" => gap,
        "grid-template" => grid_template,
        "grid" => grid,
        "grid-row" => grid_line_shorthand,
        "grid-column" => grid_line_shorthand,
        "grid-area" => grid_line_shorthand,
        "flex" => flex,
        "flex-flow" => flex_flow,
        "overflow" => overflow,
        "place-items" | "place-content" | "place-self" => place,
        "list-style" => list_style,
        "transition" => transition,
        "animation" => animation,
        "animation-range" => animation_range,
        "container" => container,
        "columns" => columns,
        "text-wrap" => text_wrap,
        "white-space" => white_space,
        "contain-intrinsic-size" => contain_intrinsic_size,
        "font" => font,
        "font-synthesis" => font_synthesis,
        "font-variant" => font_variant,
        "text-spacing" => text_spacing,
        _ => return None,
    })
}

/// The properties a declaration of `name` sets: `name` itself, and what it opens into when it is
/// a shorthand.
pub(super) fn longhands(name: &str) -> Vec<String> {
    if name == "font" {
        // No one value opens it into all it resets.
        let set = FONT_ALL_LONGHANDS.iter().chain(&["font-variant", "font"]);
        return set.map(|&longhand| longhand.to_owned()).collect();
    }
    let mut opened = Style::new();
    if let Some(expand) = expansion(name) {
        expand(&mut opened, name, "0");
    }
    opened.insert(name.to_owned(), String::new());
    opened.into_keys().collect()
}

const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

/// The key that says some longhand is marked [`pending`]: a declaration clears a mark only when
/// there is one, which is rare, so the common one pays a lookup and not a key to build.
pub(super) const VARIED: &str = "\u{0}varied";

/// Marks `longhand` as made by a shorthand whose value has a `var()` in it (`varied`), which is a
/// guess until the `var()` is read; or takes the mark off, a shorthand without one having set
/// it for good.
pub(super) fn note_var(style: &mut Style, longhand: &str, varied: bool) {
    if varied {
        style.insert(pending(longhand), String::new());
        style.insert(VARIED.to_owned(), String::new());
    } else if style.contains_key(VARIED) {
        style.remove(&pending(longhand));
    }
}

fn sides(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    let targets: [&'static str; 4] = match key {
        "padding" => [
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
        "margin" => ["margin-top", "margin-right", "margin-bottom", "margin-left"],
        "inset" => ["top", "right", "bottom", "left"],
        "scroll-margin" => [
            "scroll-margin-top",
            "scroll-margin-right",
            "scroll-margin-bottom",
            "scroll-margin-left",
        ],
        "scroll-padding" => [
            "scroll-padding-top",
            "scroll-padding-right",
            "scroll-padding-bottom",
            "scroll-padding-left",
        ],
        _ => {
            for (side, v) in SIDES.iter().zip(box_sides(value)) {
                let name = format!("{key}-{side}");
                note_var(style, &name, varied);
                style.insert(name, v);
            }
            style.insert(key.to_owned(), value.to_owned());
            return;
        }
    };
    for (name, v) in targets.into_iter().zip(box_sides(value)) {
        note_var(style, name, varied);
        style.insert(name.to_owned(), v);
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn text_wrap(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    note_var(style, "text-wrap-mode", varied);
    note_var(style, "text-wrap-style", varied);
    let mut mode = "wrap";
    let mut wrap_style = "auto";
    if !varied {
        for tok in words(value) {
            match tok.to_ascii_lowercase().as_str() {
                "wrap" => mode = "wrap",
                "nowrap" => mode = "nowrap",
                "auto" => wrap_style = "auto",
                "balance" => wrap_style = "balance",
                "pretty" => wrap_style = "pretty",
                "stable" => wrap_style = "stable",
                _ => {}
            }
        }
    }
    style.insert("text-wrap-mode".into(), mode.into());
    style.insert("text-wrap-style".into(), wrap_style.into());
    style.insert(key.to_owned(), value.to_owned());
}

fn white_space(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    note_var(style, "white-space-collapse", varied);
    note_var(style, "text-wrap-mode", varied);
    note_var(style, "white-space-trim", varied);
    if !varied
        && let Some((collapse, wrap, trim)) =
            crate::cssom::shorthand::parse_white_space_longhands(value)
    {
        style.insert("white-space-collapse".into(), collapse.into());
        style.insert("text-wrap-mode".into(), wrap.into());
        style.insert("white-space-trim".into(), trim);
    } else {
        style.insert("white-space-collapse".into(), "collapse".into());
        style.insert("text-wrap-mode".into(), "wrap".into());
        style.insert("white-space-trim".into(), "none".into());
    }
    style.insert(key.to_owned(), value.to_owned());
}

/// `font` sets the longhands it can name and puts every other property of the font back to its
/// initial value (CSS Fonts 4 §2.9).
fn font(style: &mut Style, key: &str, value: &str) {
    if value.contains("var(") {
        for longhand in FONT_ALL_LONGHANDS.iter().chain(&["font-variant"]) {
            note_var(style, longhand, true);
        }
    } else if let Some(opened) = font_longhands(value) {
        for (longhand, _) in FONT_RESET_ONLY {
            note_var(style, longhand, false);
            if style.contains_key(*longhand) {
                style.remove(longhand);
            }
        }
        for (longhand, value) in opened {
            note_var(style, longhand, false);
            style.insert(longhand.to_owned(), value);
        }
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn font_variant(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    const LHS: &[&str] = &[
        "font-variant-ligatures",
        "font-variant-caps",
        "font-variant-numeric",
        "font-variant-east-asian",
        "font-variant-alternates",
        "font-variant-position",
        "font-variant-emoji",
    ];
    for lh in LHS {
        note_var(style, lh, varied);
    }
    if !varied && let Some(pairs) = crate::cssom::shorthand::expand_shorthand("font-variant", value)
    {
        for (lh, v) in pairs {
            style.insert(lh.to_owned(), v);
        }
    } else {
        for lh in LHS {
            style.insert((*lh).to_owned(), "normal".to_owned());
        }
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn contain_intrinsic_size(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    note_var(style, "contain-intrinsic-width", varied);
    note_var(style, "contain-intrinsic-height", varied);
    let (w, h) = if varied {
        ("none".to_owned(), "none".to_owned())
    } else {
        let mut items: Vec<String> = Vec::new();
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
        match items.as_slice() {
            [one] => (one.clone(), one.clone()),
            [a, b, ..] => (a.clone(), b.clone()),
            [] => ("none".to_owned(), "none".to_owned()),
        }
    };
    style.insert("contain-intrinsic-width".to_owned(), w);
    style.insert("contain-intrinsic-height".to_owned(), h);
    style.insert(key.to_owned(), value.to_owned());
}

fn font_synthesis(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    for longhand in [
        "font-synthesis-weight",
        "font-synthesis-style",
        "font-synthesis-small-caps",
        "font-synthesis-position",
    ] {
        note_var(style, longhand, varied);
    }
    let (mut weight, mut style_v, mut small_caps, mut position) = ("none", "none", "none", "none");
    if !varied {
        for tok in words(value) {
            match tok.to_ascii_lowercase().as_str() {
                "weight" => weight = "auto",
                "style" => style_v = "auto",
                "oblique-only" => style_v = "oblique-only",
                "small-caps" => small_caps = "auto",
                "position" => position = "auto",
                _ => {}
            }
        }
    }
    style.insert("font-synthesis-weight".to_owned(), weight.to_owned());
    style.insert("font-synthesis-style".to_owned(), style_v.to_owned());
    style.insert(
        "font-synthesis-small-caps".to_owned(),
        small_caps.to_owned(),
    );
    style.insert("font-synthesis-position".to_owned(), position.to_owned());
    style.insert(key.to_owned(), value.to_owned());
}

fn text_spacing(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    note_var(style, "text-autospace", varied);
    note_var(style, "text-spacing-trim", varied);
    let (autospace, trim) = if varied {
        ("normal".to_owned(), "normal".to_owned())
    } else {
        text_spacing_longhands(value)
    };
    style.insert("text-autospace".to_owned(), autospace);
    style.insert("text-spacing-trim".to_owned(), trim);
    style.insert(key.to_owned(), value.to_owned());
}

/// The `text-autospace` and `text-spacing-trim` a `text-spacing` stands for (CSS Text 4 §8.3):
/// a `normal` beside another keyword says nothing.
fn text_spacing_longhands(value: &str) -> (String, String) {
    let lower = value.trim().to_ascii_lowercase();
    match lower.as_str() {
        "none" => return ("no-autospace".to_owned(), "space-all".to_owned()),
        "auto" => return ("auto".to_owned(), "auto".to_owned()),
        _ => {}
    }
    let mut autospace = Vec::new();
    let mut trim = "normal";
    for word in lower.split_whitespace() {
        match word {
            "space-all" | "trim-start" | "space-first" | "trim-both" | "trim-all" => trim = word,
            "normal" => {}
            _ => autospace.push(word),
        }
    }
    let autospace = if autospace.is_empty() {
        "normal".to_owned()
    } else {
        autospace.join(" ")
    };
    (autospace, trim.to_owned())
}

/// `text-spacing` as CSSOM writes it: the keyword for both longhands when there is one, and
/// otherwise the trim before the autospace, a `normal` one left out.
pub(super) fn text_spacing_text(value: &str) -> String {
    let (autospace, trim) = text_spacing_longhands(value);
    match (autospace.as_str(), trim.as_str()) {
        ("no-autospace", "space-all") => "none".to_owned(),
        ("auto", "auto") => "auto".to_owned(),
        (autospace, "normal") => autospace.to_owned(),
        ("normal", trim) => trim.to_owned(),
        (autospace, trim) => format!("{trim} {autospace}"),
    }
}

fn columns(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    note_var(style, "column-width", varied);
    note_var(style, "column-count", varied);
    let mut col_width = "auto".to_owned();
    let mut col_count = "auto".to_owned();
    for tok in words(value) {
        if tok.eq_ignore_ascii_case("auto") {
            continue;
        }
        if tok.parse::<u32>().is_ok() {
            col_count = tok.to_owned();
        } else {
            col_width = tok.to_owned();
        }
    }
    style.insert("column-width".into(), col_width);
    style.insert("column-count".into(), col_count);
    style.insert(key.to_owned(), value.to_owned());
}

fn container(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    let (name, kind) = match value.split_once('/') {
        Some((n, t)) => (n.trim(), t.trim()),
        None => (value.trim(), "normal"),
    };
    note_var(style, "container-name", varied);
    note_var(style, "container-type", varied);
    style.insert(
        "container-name".into(),
        if name.is_empty() { "none" } else { name }.to_owned(),
    );
    style.insert(
        "container-type".into(),
        if kind.is_empty() { "normal" } else { kind }.to_owned(),
    );
    style.insert(key.to_owned(), value.to_owned());
}

fn border_sides(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    let targets: [&'static str; 4] = match key {
        "border-width" => [
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
        "border-style" => [
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
        "border-color" => [
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        _ => {
            let part = key.trim_start_matches("border-");
            for (side, v) in SIDES.iter().zip(box_sides(value)) {
                let name = format!("border-{side}-{part}");
                note_var(style, &name, varied);
                style.insert(name, v);
            }
            style.insert(key.to_owned(), value.to_owned());
            return;
        }
    };
    for (name, v) in targets.into_iter().zip(box_sides(value)) {
        note_var(style, name, varied);
        style.insert(name.to_owned(), v);
    }
    style.insert(key.to_owned(), value.to_owned());
}

const BORDER_ALL_SIDES: [(&str, &str, &str, &str); 4] = [
    (
        "border-top",
        "border-top-width",
        "border-top-style",
        "border-top-color",
    ),
    (
        "border-right",
        "border-right-width",
        "border-right-style",
        "border-right-color",
    ),
    (
        "border-bottom",
        "border-bottom-width",
        "border-bottom-style",
        "border-bottom-color",
    ),
    (
        "border-left",
        "border-left-width",
        "border-left-style",
        "border-left-color",
    ),
];

fn border(style: &mut Style, key: &str, value: &str) {
    let (width, line, color) = if key == "outline" {
        outline_parts(value)
    } else {
        border_parts(value)
    };
    let varied = value.contains("var(");
    let single: Option<(&str, &str, &str, &str)> = match key {
        "border-top" => Some(BORDER_ALL_SIDES[0]),
        "border-right" => Some(BORDER_ALL_SIDES[1]),
        "border-bottom" => Some(BORDER_ALL_SIDES[2]),
        "border-left" => Some(BORDER_ALL_SIDES[3]),
        "outline" => Some(("outline", "outline-width", "outline-style", "outline-color")),
        _ => None,
    };
    if let Some((target, w_name, s_name, c_name)) = single {
        note_var(style, w_name, varied);
        style.insert(w_name.to_owned(), width);
        note_var(style, s_name, varied);
        style.insert(s_name.to_owned(), line);
        note_var(style, c_name, varied);
        style.insert(c_name.to_owned(), color);
        style.insert(target.to_owned(), value.to_owned());
        return;
    }
    if key == "border" {
        for (target, w_name, s_name, c_name) in BORDER_ALL_SIDES {
            note_var(style, w_name, varied);
            style.insert(w_name.to_owned(), width.clone());
            note_var(style, s_name, varied);
            style.insert(s_name.to_owned(), line.clone());
            note_var(style, c_name, varied);
            style.insert(c_name.to_owned(), color.clone());
            style.insert(target.to_owned(), value.to_owned());
        }
        note_var(style, "border-width", varied);
        style.insert("border-width".to_owned(), width);
        note_var(style, "border-style", varied);
        style.insert("border-style".to_owned(), line);
        note_var(style, "border-color", varied);
        style.insert("border-color".to_owned(), color);
        style.insert("border".to_owned(), value.to_owned());
        return;
    }
    for (part, text) in [("width", &width), ("style", &line), ("color", &color)] {
        let name = format!("{key}-{part}");
        note_var(style, &name, varied);
        style.insert(name, text.clone());
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn radius(style: &mut Style, key: &str, value: &str) {
    const CORNERS: [&str; 4] = [
        "border-top-left-radius",
        "border-top-right-radius",
        "border-bottom-right-radius",
        "border-bottom-left-radius",
    ];
    let varied = value.contains("var(");
    let (horiz_raw, vert_raw) = match value.split_once('/') {
        Some((h, v)) => (h, Some(v)),
        None => (value, None),
    };
    let horiz = box_sides(horiz_raw);
    let vert = vert_raw.map(box_sides);
    for (idx, name) in CORNERS.into_iter().enumerate() {
        note_var(style, name, varied);
        let h = &horiz[idx];
        let combined = match &vert {
            Some(vs) if &vs[idx] != h => format!("{h} {}", vs[idx]),
            _ => h.clone(),
        };
        style.insert(name.to_owned(), combined);
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn border_image_tokens(value: &str) -> Vec<String> {
    split_outside(value, ' ')
        .into_iter()
        .flat_map(|w| {
            let w = w.trim().to_owned();
            if w.contains('(') || !w.contains('/') {
                return vec![w];
            }
            let mut out = Vec::new();
            for (i, part) in w.split('/').enumerate() {
                if i > 0 {
                    out.push("/".to_owned());
                }
                if !part.is_empty() {
                    out.push(part.to_owned());
                }
            }
            out
        })
        .filter(|tok| !tok.is_empty())
        .collect()
}

fn border_image(style: &mut Style, key: &str, value: &str) {
    const LONGHANDS: [(&str, &str); 5] = [
        ("border-image-source", "none"),
        ("border-image-slice", "100%"),
        ("border-image-width", "1"),
        ("border-image-outset", "0"),
        ("border-image-repeat", "stretch"),
    ];
    style.insert(key.to_owned(), value.to_owned());
    let varied = value.contains("var(");
    for (longhand, initial) in LONGHANDS {
        note_var(style, longhand, varied);
        if varied {
            style.insert(longhand.into(), initial.into());
        }
    }
    if varied {
        return;
    }
    let mut source = "none".to_owned();
    let (mut slice_parts, mut width_parts, mut outset_parts, mut repeat_parts) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut slash_stage = 0u8;
    for tok in border_image_tokens(value) {
        if tok == "/" {
            slash_stage = (slash_stage + 1).min(2);
        } else if tok.starts_with("url(") || tok.contains("gradient(") {
            source = tok;
        } else if tok.eq_ignore_ascii_case("none") {
            source = "none".to_owned();
        } else if matches!(
            tok.to_ascii_lowercase().as_str(),
            "stretch" | "repeat" | "round" | "space"
        ) {
            repeat_parts.push(tok.to_ascii_lowercase());
        } else if tok.eq_ignore_ascii_case("fill") {
            slice_parts.push("fill".to_owned());
        } else {
            match slash_stage {
                0 => slice_parts.push(tok),
                1 => width_parts.push(tok),
                _ => outset_parts.push(tok),
            }
        }
    }
    let join_or = |parts: Vec<String>, fallback: &str| {
        if parts.is_empty() {
            fallback.to_owned()
        } else {
            parts.join(" ")
        }
    };
    style.insert("border-image-source".into(), source);
    style.insert("border-image-slice".into(), join_or(slice_parts, "100%"));
    style.insert("border-image-width".into(), join_or(width_parts, "1"));
    style.insert("border-image-outset".into(), join_or(outset_parts, "0"));
    style.insert(
        "border-image-repeat".into(),
        join_or(repeat_parts, "stretch"),
    );
}

fn background(style: &mut Style, key: &str, value: &str) {
    layered(style, key, value, Layered::Background);
}

/// `mask`, which `-webkit-mask` reaches here as.
fn mask(style: &mut Style, key: &str, value: &str) {
    layered(style, key, value, Layered::Mask);
}

fn layered(style: &mut Style, key: &str, value: &str, kind: Layered) {
    // A `var()` cannot be split before it is read: the longhands hold their initial values,
    // marked as a guess, until the cascade reads the variable and opens the shorthand again.
    if value.contains("var(") {
        for (longhand, initial) in kind.longhands().iter().zip(kind.initial()) {
            note_var(style, longhand, true);
            style.insert((*longhand).to_owned(), (*initial).to_owned());
        }
    } else {
        for (longhand, text) in super::layers::expand(kind, value) {
            note_var(style, longhand, false);
            style.insert(longhand.to_owned(), text);
        }
    }
    if kind == Layered::Background {
        super::values::forget_position_axes(style);
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn text_decoration(style: &mut Style, key: &str, value: &str) {
    const INITIAL: [(&str, &str); 4] = [
        ("text-decoration-line", "none"),
        ("text-decoration-thickness", "auto"),
        ("text-decoration-style", "solid"),
        ("text-decoration-color", "currentcolor"),
    ];
    let varied = value.contains("var(");
    let read = if varied {
        None
    } else {
        crate::cssom::shorthand::expand_shorthand(key, value)
    };
    for (longhand, initial) in INITIAL {
        note_var(style, longhand, varied);
        let text = read
            .iter()
            .flatten()
            .find(|(name, _)| *name == longhand)
            .map_or(initial, |(_, text)| text.as_str());
        style.insert(longhand.to_owned(), text.to_owned());
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn gap(style: &mut Style, _: &str, value: &str) {
    let parts = words(value);
    let row = parts.first().copied().unwrap_or("0").to_owned();
    let column = parts
        .get(1)
        .copied()
        .map_or_else(|| row.clone(), str::to_owned);
    style.insert("row-gap".into(), row);
    style.insert("column-gap".into(), column);
    style.insert("gap".into(), value.to_owned());
}

fn grid_template(style: &mut Style, key: &str, value: &str) {
    const LONGHANDS: [&str; 3] = [
        "grid-template-rows",
        "grid-template-columns",
        "grid-template-areas",
    ];
    style.insert(key.to_owned(), value.to_owned());
    let varied = value.contains("var(");
    for longhand in LONGHANDS {
        note_var(style, longhand, varied);
    }
    if varied || value.trim().eq_ignore_ascii_case("none") {
        for longhand in LONGHANDS {
            style.insert(longhand.into(), "none".into());
        }
        return;
    }
    let parts = split_outside(value, '/');
    if !value.contains(['"', '\'']) {
        if parts.len() == 2 {
            style.insert("grid-template-rows".into(), parts[0].trim().to_owned());
            style.insert("grid-template-columns".into(), parts[1].trim().to_owned());
            style.insert("grid-template-areas".into(), "none".into());
        }
        return;
    }
    let rows_part = parts.first().map_or("", String::as_str);
    let cols_part = parts.get(1).map_or("none", |s| s.trim());
    let mut areas = Vec::new();
    let mut rows = Vec::new();
    let mut expect_size = false;
    for token in words(rows_part) {
        if token.starts_with(['"', '\'']) {
            if expect_size {
                rows.push("auto".to_owned());
            }
            areas.push(token.to_owned());
            expect_size = true;
        } else if token.starts_with('[') {
            if expect_size {
                rows.push("auto".to_owned());
                expect_size = false;
            }
            rows.push(token.to_owned());
        } else if expect_size {
            rows.push(token.to_owned());
            expect_size = false;
        }
    }
    if expect_size {
        rows.push("auto".to_owned());
    }
    style.insert(
        "grid-template-areas".into(),
        if areas.is_empty() {
            "none".into()
        } else {
            areas.join(" ")
        },
    );
    style.insert(
        "grid-template-rows".into(),
        if rows.is_empty() {
            "none".into()
        } else {
            rows.join(" ")
        },
    );
    style.insert(
        "grid-template-columns".into(),
        if cols_part.is_empty() {
            "none".into()
        } else {
            cols_part.to_owned()
        },
    );
}

/// CSS Grid 1 §7.5 `grid` shorthand: expands `<'grid-template'>`,
/// `<'grid-template-rows'> / [ auto-flow && dense? ] <'grid-auto-columns'>?`, and
/// `[ auto-flow && dense? ] <'grid-auto-rows'>? / <'grid-template-columns'>`.
fn grid(style: &mut Style, key: &str, value: &str) {
    const LONGHANDS: [&str; 6] = [
        "grid-template-rows",
        "grid-template-columns",
        "grid-template-areas",
        "grid-auto-rows",
        "grid-auto-columns",
        "grid-auto-flow",
    ];
    let varied = value.contains("var(");
    for longhand in LONGHANDS {
        note_var(style, longhand, varied);
    }
    if varied || value.trim().eq_ignore_ascii_case("none") {
        style.insert("grid-template-rows".into(), "none".into());
        style.insert("grid-template-columns".into(), "none".into());
        style.insert("grid-template-areas".into(), "none".into());
        style.insert("grid-auto-rows".into(), "auto".into());
        style.insert("grid-auto-columns".into(), "auto".into());
        style.insert("grid-auto-flow".into(), "row".into());
        style.insert(key.to_owned(), value.to_owned());
        return;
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
        let cols = parts[1].trim();
        style.insert("grid-template-rows".into(), "none".into());
        style.insert(
            "grid-template-columns".into(),
            if cols.is_empty() { "none" } else { cols }.to_owned(),
        );
        style.insert("grid-template-areas".into(), "none".into());
        style.insert("grid-auto-rows".into(), auto_rows);
        style.insert("grid-auto-columns".into(), "auto".into());
        style.insert(
            "grid-auto-flow".into(),
            if dense { "row dense" } else { "row" }.into(),
        );
        style.insert(key.to_owned(), value.to_owned());
        return;
    }
    if parts.len() == 2 && has_auto_flow(&parts[1]) {
        let rows = parts[0].trim();
        let (dense, auto_cols) = extract_auto(&parts[1]);
        style.insert(
            "grid-template-rows".into(),
            if rows.is_empty() { "none" } else { rows }.to_owned(),
        );
        style.insert("grid-template-columns".into(), "none".into());
        style.insert("grid-template-areas".into(), "none".into());
        style.insert("grid-auto-rows".into(), "auto".into());
        style.insert("grid-auto-columns".into(), auto_cols);
        style.insert(
            "grid-auto-flow".into(),
            if dense { "column dense" } else { "column" }.into(),
        );
        style.insert(key.to_owned(), value.to_owned());
        return;
    }
    grid_template(style, "grid-template", value);
    style.insert("grid-auto-rows".into(), "auto".into());
    style.insert("grid-auto-columns".into(), "auto".into());
    style.insert("grid-auto-flow".into(), "row".into());
    style.insert(key.to_owned(), value.to_owned());
}

fn grid_line_shorthand(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    let lhs = crate::cssom::shorthand::shorthand_longhands(key);
    for &lh in lhs {
        note_var(style, lh, varied);
    }
    if !varied && let Some(pairs) = crate::cssom::shorthand::expand_shorthand(key, value) {
        for (lh, v) in pairs {
            style.insert(lh.to_owned(), v);
        }
    } else {
        for &lh in lhs {
            style.insert(lh.to_owned(), "auto".to_owned());
        }
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn animation_range(style: &mut Style, key: &str, value: &str) {
    let varied = value.contains("var(");
    note_var(style, "animation-range-start", varied);
    note_var(style, "animation-range-end", varied);
    if !varied
        && let Some(pairs) = crate::cssom::shorthand::expand_shorthand("animation-range", value)
    {
        for (lh, v) in pairs {
            style.insert(lh.to_owned(), v);
        }
    } else {
        style.insert("animation-range-start".into(), "normal".into());
        style.insert("animation-range-end".into(), "normal".into());
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn flex(style: &mut Style, key: &str, value: &str) {
    let (grow, shrink, basis) = flex_parts(value);
    style.insert("flex-grow".into(), grow);
    style.insert("flex-shrink".into(), shrink);
    style.insert("flex-basis".into(), basis);
    style.insert(key.to_owned(), value.to_owned());
}

fn flex_flow(style: &mut Style, key: &str, value: &str) {
    style.insert("flex-direction".into(), "row".into());
    style.insert("flex-wrap".into(), "nowrap".into());
    for part in value.split_whitespace() {
        if part.contains("wrap") {
            style.insert("flex-wrap".into(), part.to_owned());
        } else {
            style.insert("flex-direction".into(), part.to_owned());
        }
    }
    style.insert(key.to_owned(), value.to_owned());
}

fn overflow(style: &mut Style, key: &str, value: &str) {
    let mut parts = value.split_whitespace();
    let x = parts.next().unwrap_or("visible").to_owned();
    let y = parts.next().map_or_else(|| x.clone(), str::to_owned);
    style.insert("overflow-x".into(), x);
    style.insert("overflow-y".into(), y);
    style.insert(key.to_owned(), value.to_owned());
}

fn place(style: &mut Style, key: &str, value: &str) {
    let part = key.trim_start_matches("place-");
    let (align, justify) = crate::cssom::shorthand::split_alignment(key, value);
    style.insert(format!("align-{part}"), align);
    style.insert(format!("justify-{part}"), justify);
    style.insert(key.to_owned(), value.to_owned());
}

/// `list-style: square inside url(a.png)` as its three longhands: a word that is `inside` or
/// `outside` is the position, a `url()` or gradient the image, and the rest (a keyword or a string)
/// the type. A `none` stands for whichever of the type and the image is not given.
fn list_style(style: &mut Style, key: &str, value: &str) {
    const LONGHANDS: [(&str, &str); 3] = [
        ("list-style-type", "disc"),
        ("list-style-position", "outside"),
        ("list-style-image", "none"),
    ];
    // A `var()` cannot be split before it is read (`--x: square inside`): the longhands hold
    // their initial values, marked as a guess, until the cascade reads it and opens the
    // shorthand again.
    let varied = value.contains("var(");
    for (longhand, initial) in LONGHANDS {
        note_var(style, longhand, varied);
        if varied {
            style.insert(longhand.into(), initial.into());
        }
    }
    if varied {
        style.insert(key.to_owned(), value.to_owned());
        return;
    }
    let mut position = "outside".to_owned();
    let mut image = None;
    let mut kind = None;
    let mut nones = 0;
    for word in split_outside(value, ' ') {
        let word = word.trim();
        let lower = word.to_ascii_lowercase();
        if word.is_empty() {
            continue;
        } else if matches!(lower.as_str(), "inside" | "outside") {
            position = lower;
        } else if lower == "none" {
            nones += 1;
        } else if lower.starts_with("url(")
            || lower.contains("gradient(")
            || lower.starts_with("image-set(")
        {
            image = Some(word.to_owned());
        } else {
            kind = Some(word.to_owned());
        }
    }
    // The type is `disc` when nothing says otherwise; the first `none` is the type's unless it is
    // given, the second (or the first, with a type) the image's.
    let kind = match kind {
        Some(kind) => kind,
        None if nones > 0 => "none".to_owned(),
        None => "disc".to_owned(),
    };
    style.insert("list-style-type".into(), kind);
    style.insert("list-style-position".into(), position);
    style.insert(
        "list-style-image".into(),
        image.unwrap_or_else(|| "none".to_owned()),
    );
    style.insert(key.to_owned(), value.to_owned());
}

fn border_parts(value: &str) -> (String, String, String) {
    let mut width = "medium".to_owned();
    let mut line = "none".to_owned();
    let mut color = "currentcolor".to_owned();
    for part in split_outside(value, ' ') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if length(part, ROOT_FONT_SIZE).is_some() || matches!(part, "thin" | "medium" | "thick") {
            width = part.to_owned();
        } else if matches!(
            part,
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
            line = part.to_owned();
        } else {
            color = part.to_owned();
        }
    }
    if line == "none" {
        width = "0".to_owned();
    }
    (width, line, color)
}

fn outline_parts(value: &str) -> (String, String, String) {
    let mut width = "medium".to_owned();
    let mut line: Option<String> = None;
    let mut color: Option<String> = None;
    for part in split_outside(value, ' ') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if length(part, ROOT_FONT_SIZE).is_some()
            || part.eq_ignore_ascii_case("thin")
            || part.eq_ignore_ascii_case("medium")
            || part.eq_ignore_ascii_case("thick")
        {
            width = part.to_owned();
        } else if part.eq_ignore_ascii_case("auto") {
            if line.is_none() {
                line = Some("auto".to_owned());
            } else {
                color = Some("auto".to_owned());
            }
        } else if matches!(
            part.to_ascii_lowercase().as_str(),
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
            line = Some(part.to_ascii_lowercase());
        } else {
            color = Some(part.to_owned());
        }
    }
    let line = line.unwrap_or_else(|| "none".to_owned());
    let color = color.unwrap_or_else(|| {
        if line == "auto" {
            "auto".to_owned()
        } else {
            "currentcolor".to_owned()
        }
    });
    if line == "none" {
        width = "0".to_owned();
    }
    (width, line, color)
}

fn flex_parts(value: &str) -> (String, String, String) {
    let parts = words(value);
    match parts.as_slice() {
        ["none"] => ("0".into(), "0".into(), "auto".into()),
        ["auto"] => ("1".into(), "1".into(), "auto".into()),
        [one] if one.parse::<f32>().is_ok() => ((*one).into(), "1".into(), "0%".into()),
        [one] => ("1".into(), "1".into(), (*one).into()),
        [a, b] if b.parse::<f32>().is_ok() => ((*a).into(), (*b).into(), "0%".into()),
        [a, b] => ((*a).into(), "1".into(), (*b).into()),
        [a, b, c, ..] => ((*a).into(), (*b).into(), (*c).into()),
        [] => ("0".into(), "1".into(), "auto".into()),
    }
}

fn box_sides(value: &str) -> [String; 4] {
    let parts: Vec<String> = split_outside(value, ' ')
        .into_iter()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    let pick = |i: usize| parts.get(i).cloned().unwrap_or_else(|| "0".to_owned());
    match parts.len() {
        1 => [pick(0), pick(0), pick(0), pick(0)],
        2 => [pick(0), pick(1), pick(0), pick(1)],
        3 => [pick(0), pick(1), pick(2), pick(1)],
        _ => [pick(0), pick(1), pick(2), pick(3)],
    }
}

/// One longhand of a shorthand that is a list of layers: which word of a layer fills it, and
/// what it is when none does. A word fills the first slot that takes it and is still empty, so
/// the first time is the duration and the second the delay.
struct Slot {
    longhand: &'static str,
    takes: fn(&str) -> bool,
    initial: &'static str,
}

const TRANSITION: &[Slot] = &[
    Slot {
        longhand: "transition-duration",
        takes: is_time,
        initial: "0s",
    },
    Slot {
        longhand: "transition-delay",
        takes: is_time,
        initial: "0s",
    },
    Slot {
        longhand: "transition-timing-function",
        takes: Easing::is_easing,
        initial: "ease",
    },
    Slot {
        longhand: "transition-behavior",
        takes: |word| matches!(word, "normal" | "allow-discrete"),
        initial: "normal",
    },
    Slot {
        longhand: "transition-property",
        takes: is_name,
        initial: "all",
    },
];

const ANIMATION: &[Slot] = &[
    Slot {
        longhand: "animation-duration",
        takes: is_time,
        initial: "0s",
    },
    Slot {
        longhand: "animation-delay",
        takes: is_time,
        initial: "0s",
    },
    Slot {
        longhand: "animation-timing-function",
        takes: Easing::is_easing,
        initial: "ease",
    },
    Slot {
        longhand: "animation-iteration-count",
        takes: |word| word == "infinite" || word.parse::<f32>().is_ok(),
        initial: "1",
    },
    Slot {
        longhand: "animation-direction",
        takes: |word| {
            matches!(
                word,
                "normal" | "reverse" | "alternate" | "alternate-reverse"
            )
        },
        initial: "normal",
    },
    Slot {
        longhand: "animation-fill-mode",
        takes: |word| matches!(word, "none" | "forwards" | "backwards" | "both"),
        initial: "none",
    },
    Slot {
        longhand: "animation-play-state",
        takes: |word| matches!(word, "running" | "paused"),
        initial: "running",
    },
    Slot {
        longhand: "animation-name",
        takes: is_name,
        initial: "none",
    },
];

/// Whether a word is a time: a number with `s` or `ms`. Not a name that ends in `s`.
fn is_time(word: &str) -> bool {
    milliseconds(word).is_some()
}

/// Whether a word can be a property or animation name; a `var()` is not yet known to be.
fn is_name(word: &str) -> bool {
    !word.contains('(')
}

fn transition(style: &mut Style, key: &str, value: &str) {
    layers(style, key, value, TRANSITION);
}

fn animation(style: &mut Style, key: &str, value: &str) {
    layers(style, key, value, ANIMATION);
}

/// `opacity 150ms ease 50ms, transform 1s`: each comma-separated layer's words into the slots,
/// and each slot's layers into the longhand's list, which line up by position.
fn layers(style: &mut Style, key: &str, value: &str, slots: &[Slot]) {
    let mut lists: Vec<Vec<String>> = vec![Vec::new(); slots.len()];
    for layer in split_outside(value, ',') {
        let mut filled: Vec<Option<String>> = vec![None; slots.len()];
        for word in split_outside(&layer, ' ') {
            let word = word.trim();
            let found = slots
                .iter()
                .zip(&filled)
                .position(|(slot, taken)| taken.is_none() && (slot.takes)(word));
            if let Some(at) = found.filter(|_| !word.is_empty()) {
                filled[at] = Some(word.to_owned());
            }
        }
        for ((list, slot), word) in lists.iter_mut().zip(slots).zip(filled) {
            list.push(word.unwrap_or_else(|| slot.initial.to_owned()));
        }
    }
    let varied = value.contains("var(");
    for (slot, list) in slots.iter().zip(lists) {
        note_var(style, slot.longhand, varied);
        style.insert(slot.longhand.to_owned(), list.join(", "));
    }
    style.insert(key.to_owned(), value.to_owned());
}

/// The key that marks `longhand` as still holding what a shorthand with a `var()` in it made of
/// it, which is a guess until the `var()` is read. A declaration of the longhand itself takes
/// the mark away, so that reading the shorthand later does not overwrite what won over it.
pub(super) fn pending(longhand: &str) -> String {
    format!("\u{0}pending:{longhand}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(key: &str, value: &str) -> Style {
        let mut style = Style::new();
        expansion(key).expect("a shorthand")(&mut style, key, value);
        style
    }

    #[test]
    fn a_background_shorthand_opens_into_its_layers() {
        let style = opened(
            "background",
            "url(a/b.png) no-repeat center/cover content-box, linear-gradient(red, blue) 10px 20px / 5px auto, #fff",
        );
        assert_eq!(
            style["background-image"],
            "url(a/b.png), linear-gradient(red, blue), none"
        );
        assert_eq!(style["background-position"], "center, 10px 20px, 0% 0%");
        assert_eq!(style["background-size"], "cover, 5px auto, auto");
        assert_eq!(style["background-repeat"], "no-repeat, repeat, repeat");
        assert_eq!(
            style["background-origin"],
            "content-box, padding-box, padding-box"
        );
        assert_eq!(style["background-color"], "#fff");
    }

    #[test]
    fn a_mask_shorthand_opens_into_its_layers() {
        let style = opened(
            "mask",
            "url(a.svg) 50% 50% / 65% no-repeat content-box, linear-gradient(red, blue) subtract, none luminance",
        );
        assert_eq!(
            style["mask-image"],
            "url(a.svg), linear-gradient(red, blue), none"
        );
        assert_eq!(style["mask-position"], "50% 50%, 0% 0%, 0% 0%");
        assert_eq!(style["mask-size"], "65%, auto, auto");
        assert_eq!(style["mask-repeat"], "no-repeat, repeat, repeat");
        assert_eq!(style["mask-origin"], "content-box, border-box, border-box");
        assert_eq!(style["mask-clip"], "content-box, border-box, border-box");
        assert_eq!(style["mask-composite"], "add, subtract, add");
        assert_eq!(style["mask-mode"], "match-source, match-source, luminance");
        let boxes = opened("mask", "url(a.svg) padding-box border-box");
        assert_eq!(boxes["mask-origin"], "padding-box");
        assert_eq!(boxes["mask-clip"], "border-box");
    }

    #[test]
    fn a_background_without_an_image_resets_every_longhand() {
        let style = opened("background", "red");
        assert_eq!(style["background-color"], "red");
        for (longhand, initial) in [
            ("background-image", "none"),
            ("background-position", "0% 0%"),
            ("background-size", "auto"),
            ("background-repeat", "repeat"),
            ("background-origin", "padding-box"),
            ("background-clip", "border-box"),
        ] {
            assert_eq!(style[longhand], initial, "{longhand}");
        }
        let style = opened("background", "var(--bg)");
        assert_eq!(style["background-repeat"], "repeat");
        assert!(style.contains_key(&pending("background-repeat")));
    }

    #[test]
    fn grid_gap_is_gap() {
        let mut style = Style::new();
        super::super::values::set_declared(&mut style, "grid-gap", "4px 8px", &Style::new());
        assert_eq!(style["gap"], "4px 8px");
        assert_eq!(
            (style["row-gap"].as_str(), style["column-gap"].as_str()),
            ("4px", "8px")
        );
        assert!(!style.contains_key("grid-gap"));
    }

    #[test]
    fn transition_layers_line_up_by_position() {
        let style = opened("transition", "opacity 150ms ease-in 50ms, transform 1s");
        assert_eq!(style["transition-property"], "opacity, transform");
        assert_eq!(style["transition-duration"], "150ms, 1s");
        assert_eq!(style["transition-delay"], "50ms, 0s");
        assert_eq!(style["transition-timing-function"], "ease-in, ease");
        let style = opened("transition", "all 0.3s cubic-bezier(0.4, 0, 0.2, 1)");
        assert_eq!(style["transition-property"], "all");
        assert_eq!(
            style["transition-timing-function"],
            "cubic-bezier(0.4, 0, 0.2, 1)"
        );
    }

    #[test]
    fn a_name_that_ends_in_s_is_a_name_not_a_time() {
        // `spin-forms` ends in `s` and `forms` in `ms`; neither is a duration.
        let style = opened("animation", "spin-forms 2s ease-in-out 3 alternate both");
        assert_eq!(style["animation-name"], "spin-forms");
        assert_eq!(style["animation-duration"], "2s");
        assert_eq!(style["animation-iteration-count"], "3");
        assert_eq!(style["animation-direction"], "alternate");
        assert_eq!(style["animation-fill-mode"], "both");
        let style = opened("animation", "ms 1s, fade-in-s 1s infinite");
        assert_eq!(style["animation-name"], "ms, fade-in-s");
        assert_eq!(style["animation-iteration-count"], "1, infinite");
    }
}
