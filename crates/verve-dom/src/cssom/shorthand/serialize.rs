//! CSSOM §6.7.2 reverse shorthand serialization and declaration-block folding.

use std::collections::HashMap;

use super::{FONT_RESET_ONLY, is_css_wide, parent_shorthands, shorthand_longhands};
use crate::css::{split_outside, words};
use crate::cssom::{Decl, shown_value};

/// Maps a `font-stretch` keyword, percentage, or static `calc()` percentage to its CSS Fonts 4
/// keyword for `font` shorthand serialization; returns `Some("")` for `normal`/`100%` (omitted),
/// `Some(kw)` for representable keywords, and `None` when unrepresentable (prevents `font`
/// shorthand serialization).
pub(crate) fn font_stretch_to_shorthand_keyword(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "normal" => return Some(""),
        "ultra-condensed" => return Some("ultra-condensed"),
        "extra-condensed" => return Some("extra-condensed"),
        "condensed" => return Some("condensed"),
        "semi-condensed" => return Some("semi-condensed"),
        "semi-expanded" => return Some("semi-expanded"),
        "expanded" => return Some("expanded"),
        "extra-expanded" => return Some("extra-expanded"),
        "ultra-expanded" => return Some("ultra-expanded"),
        _ => {}
    }
    let pct_val = if let Some(p) = lower.strip_suffix('%') {
        p.trim().parse::<f64>().ok().filter(|n| n.is_finite())?
    } else if lower.contains('(') {
        let simplified = crate::css::specified_text("width", &lower)?;
        let inner = simplified.strip_prefix("calc(")?.strip_suffix(')')?;
        inner.strip_suffix('%')?.trim().parse::<f64>().ok()?
    } else {
        return None;
    };
    const TABLE: &[(f64, &str)] = &[
        (50., "ultra-condensed"),
        (62.5, "extra-condensed"),
        (75., "condensed"),
        (87.5, "semi-condensed"),
        (100., ""),
        (112.5, "semi-expanded"),
        (125., "expanded"),
        (150., "extra-expanded"),
        (200., "ultra-expanded"),
    ];
    TABLE
        .iter()
        .find(|&&(p, _)| (pct_val - p).abs() < 1e-6)
        .map(|&(_, kw)| kw)
}

/// Attempts to serialize `shorthand` from the declarations in `decls` per CSSOM §6.7.2.
/// Returns `Some((value, important))` when every longhand is present with matching priority and
/// representable by `shorthand`, or `None` otherwise (`""` in CSSOM).
pub(crate) fn serialize_shorthand(shorthand: &str, decls: &[Decl]) -> Option<(String, bool)> {
    let longhands = shorthand_longhands(shorthand);
    if longhands.is_empty() {
        return None;
    }
    let mut found: Vec<(&str, &Decl)> = Vec::with_capacity(longhands.len());
    let mut important = None;
    for &lh in longhands {
        let decl = decls.iter().rev().find(|d| d.name == lh)?;
        match important {
            None => important = Some(decl.important),
            Some(prev) if prev != decl.important => return None,
            _ => {}
        }
        found.push((lh, decl));
    }
    let imp = important.unwrap_or(false);
    // Longhands that wait for a `var()` each have a value the shorthand cannot say (§6.7.2).
    if found.iter().any(|(_, d)| d.value.contains("var(")) {
        return None;
    }
    // CSS-wide keyword: valid only when every longhand has the exact same keyword.
    if found.iter().any(|(_, d)| is_css_wide(&d.value)) {
        let first = found[0].1.value.trim().to_ascii_lowercase();
        return found
            .iter()
            .all(|(_, d)| d.value.trim().eq_ignore_ascii_case(&first))
            .then_some((first, imp));
    }
    let mut val = |lh: &str| -> String {
        found
            .iter()
            .find(|(k, _)| *k == lh)
            .map(|(_, d)| shown_value(lh, &d.value))
            .unwrap_or_default()
    };
    let serialized = serialize_shorthand_from_fn(shorthand, &mut val)?;
    Some((serialized, imp))
}

/// Serializes `shorthand` from a callback returning each longhand's canonical value.
/// Used by both CSSOM specified-value serialization and `getComputedStyle` shorthand synthesis.
pub(crate) fn serialize_shorthand_from_fn(
    shorthand: &str,
    val: &mut dyn FnMut(&str) -> String,
) -> Option<String> {
    let longhands = shorthand_longhands(shorthand);
    if longhands.is_empty() {
        return None;
    }
    let serialized = match shorthand {
        "margin" | "padding" | "inset" | "border-width" | "border-style" | "border-color" => {
            let v: Vec<String> = longhands.iter().map(|lh| val(lh)).collect();
            crate::css::sides_text([&v[0], &v[1], &v[2], &v[3]])
        }
        "border-top" | "border-right" | "border-bottom" | "border-left" | "outline" => {
            serialize_border_triple(&val(longhands[0]), &val(longhands[1]), &val(longhands[2]))
        }
        "border-image" => {
            let src = val("border-image-source");
            let sl = val("border-image-slice");
            let wi = val("border-image-width");
            let ou = val("border-image-outset");
            let rp = val("border-image-repeat");
            if src == "none"
                && sl == "100%"
                && wi == "1"
                && (ou == "0" || ou == "0px")
                && rp == "stretch"
            {
                "none".to_owned()
            } else {
                return None;
            }
        }
        "border" => {
            // All four sides must match and border-image longhands must be reset (`initial` or initial values).
            let w0 = val("border-top-width");
            let s0 = val("border-top-style");
            let c0 = val("border-top-color");
            if val("border-right-width") != w0
                || val("border-bottom-width") != w0
                || val("border-left-width") != w0
                || val("border-right-style") != s0
                || val("border-bottom-style") != s0
                || val("border-left-style") != s0
                || val("border-right-color") != c0
                || val("border-bottom-color") != c0
                || val("border-left-color") != c0
            {
                return None;
            }
            let img_reset = [
                ("border-image-source", "none"),
                ("border-image-slice", "100%"),
                ("border-image-width", "1"),
                ("border-image-outset", "0"),
                ("border-image-repeat", "stretch"),
            ]
            .iter()
            .all(|&(lh, init)| {
                let raw = val(lh).trim().to_ascii_lowercase();
                raw == "initial" || raw == init || (init == "0" && raw == "0px")
            });
            if !img_reset {
                return None;
            }
            serialize_border_triple(&w0, &s0, &c0)
        }
        "border-radius" => {
            let v: Vec<String> = longhands.iter().map(|lh| val(lh)).collect();
            if v.iter().any(|s| s.contains(' ')) {
                let mut hs = Vec::with_capacity(4);
                let mut vs = Vec::with_capacity(4);
                for s in &v {
                    let parts = words(s);
                    hs.push(parts.first().copied().unwrap_or("0px").to_owned());
                    vs.push(
                        parts
                            .get(1)
                            .or(parts.first())
                            .copied()
                            .unwrap_or("0px")
                            .to_owned(),
                    );
                }
                format!(
                    "{} / {}",
                    crate::css::sides_text([&hs[0], &hs[1], &hs[2], &hs[3]]),
                    crate::css::sides_text([&vs[0], &vs[1], &vs[2], &vs[3]])
                )
            } else {
                crate::css::sides_text([&v[0], &v[1], &v[2], &v[3]])
            }
        }
        "gap" => {
            let (r, c) = (val("row-gap"), val("column-gap"));
            if r == c { r } else { format!("{r} {c}") }
        }
        "overflow" => {
            let (x, y) = (val("overflow-x"), val("overflow-y"));
            if x == y { x } else { format!("{x} {y}") }
        }
        "place-items" | "place-content" | "place-self" => {
            let (a, j) = (val(longhands[0]), val(longhands[1]));
            if a == j { a } else { format!("{a} {j}") }
        }
        "flex" => format!(
            "{} {} {}",
            val("flex-grow"),
            val("flex-shrink"),
            val("flex-basis")
        ),
        "flex-flow" => {
            let (d, w) = (val("flex-direction"), val("flex-wrap"));
            match (d.as_str(), w.as_str()) {
                ("row", "nowrap") => "row".to_owned(),
                ("row", _) => w,
                (_, "nowrap") => d,
                _ => format!("{d} {w}"),
            }
        }
        "grid-row" => {
            let raw = format!("{} / {}", val("grid-row-start"), val("grid-row-end"));
            crate::css::specified_text("grid-row", &raw).unwrap_or(raw)
        }
        "grid-column" => {
            let raw = format!("{} / {}", val("grid-column-start"), val("grid-column-end"));
            crate::css::specified_text("grid-column", &raw).unwrap_or(raw)
        }
        "grid-area" => {
            let raw = format!(
                "{} / {} / {} / {}",
                val("grid-row-start"),
                val("grid-column-start"),
                val("grid-row-end"),
                val("grid-column-end")
            );
            crate::css::specified_text("grid-area", &raw).unwrap_or(raw)
        }
        "grid-template" => serialize_grid_template(
            &val("grid-template-rows"),
            &val("grid-template-columns"),
            &val("grid-template-areas"),
        )?,
        "grid" => serialize_grid(
            &val("grid-template-rows"),
            &val("grid-template-columns"),
            &val("grid-template-areas"),
            &val("grid-auto-rows"),
            &val("grid-auto-columns"),
            &val("grid-auto-flow"),
        )?,
        "white-space" => serialize_white_space(
            &val("white-space-collapse"),
            &val("text-wrap-mode"),
            &val("white-space-trim"),
        )?,
        "text-wrap" => {
            let raw = format!("{} {}", val("text-wrap-mode"), val("text-wrap-style"));
            crate::css::specified_text("text-wrap", &raw)?
        }
        "list-style" => serialize_list_style(
            &val("list-style-position"),
            &val("list-style-image"),
            &val("list-style-type"),
        ),
        "contain-intrinsic-size" => {
            let (w, h) = (
                val("contain-intrinsic-width"),
                val("contain-intrinsic-height"),
            );
            if w == h { w } else { format!("{w} {h}") }
        }
        "font-synthesis" => {
            let mut out = Vec::new();
            if val("font-synthesis-weight") != "none" {
                out.push("weight");
            }
            match val("font-synthesis-style").as_str() {
                "none" => {}
                "oblique-only" => out.push("oblique-only"),
                _ => out.push("style"),
            }
            if val("font-synthesis-small-caps") != "none" {
                out.push("small-caps");
            }
            if val("font-synthesis-position") != "none" {
                out.push("position");
            }
            if out.is_empty() {
                "none".to_owned()
            } else {
                out.join(" ")
            }
        }
        "font-variant" => serialize_font_variant(val)?,
        "font" => serialize_font_shorthand(val)?,
        "animation-range" => {
            serialize_animation_range(&val("animation-range-start"), &val("animation-range-end"))?
        }
        "transition" => serialize_transition(val)?,
        "animation" => serialize_animation(val)?,
        _ => super::groups::serialize(shorthand, val)?,
    };
    Some(serialized)
}

fn serialize_border_triple(w: &str, s: &str, c: &str) -> String {
    let mut parts = Vec::new();
    if !w.eq_ignore_ascii_case("medium") {
        parts.push(w);
    }
    if !s.eq_ignore_ascii_case("none") {
        parts.push(s);
    }
    if !c.eq_ignore_ascii_case("currentcolor") {
        parts.push(c);
    }
    if parts.is_empty() {
        "none".to_owned()
    } else {
        parts.join(" ")
    }
}

fn serialize_list_style(pos: &str, img: &str, kind: &str) -> String {
    let mut out = Vec::new();
    if pos != "outside" {
        out.push(pos);
    }
    if img != "none" {
        out.push(img);
    }
    if kind != "disc" || out.is_empty() {
        out.push(kind);
    }
    out.join(" ")
}

fn serialize_white_space(collapse: &str, wrap: &str, trim: &str) -> Option<String> {
    let mut parts = Vec::new();
    if collapse != "collapse" {
        parts.push(collapse);
    }
    if wrap != "wrap" {
        parts.push(wrap);
    }
    if trim != "none" {
        parts.push(trim);
    }
    let raw = if parts.is_empty() {
        "collapse wrap".to_owned()
    } else {
        parts.join(" ")
    };
    crate::css::specified_text("white-space", &raw)
}

fn serialize_grid_template(rows: &str, cols: &str, areas: &str) -> Option<String> {
    if areas == "none" {
        if rows == "none" && cols == "none" {
            return Some("none".to_owned());
        }
        return Some(format!("{rows} / {cols}"));
    }
    // Named template areas cannot combine with `repeat()` or `subgrid` or mismatched row counts.
    if rows == "none"
        || rows.to_ascii_lowercase().contains("repeat(")
        || rows.to_ascii_lowercase().starts_with("subgrid")
        || cols.to_ascii_lowercase().starts_with("subgrid")
    {
        return None;
    }
    let area_rows: Vec<&str> = words(areas);
    let row_tokens = words(rows);
    // Walk `[line-names]` and track sizes and pair with each quoted area row.
    let mut segments: Vec<(Option<String>, String)> = Vec::new();
    let mut pending_line: Option<String> = None;
    let mut trailing_line: Option<String> = None;
    for tok in row_tokens {
        if tok.starts_with('[') {
            if segments.len() == area_rows.len() {
                trailing_line = Some(tok.to_owned());
            } else {
                pending_line = Some(tok.to_owned());
            }
        } else {
            segments.push((pending_line.take(), tok.to_owned()));
        }
    }
    if segments.len() != area_rows.len() {
        return None;
    }
    let mut out = Vec::new();
    for ((line, size), area) in segments.into_iter().zip(area_rows) {
        if let Some(l) = line {
            out.push(l);
        }
        out.push(area.to_owned());
        if size != "auto" {
            out.push(size);
        }
    }
    if let Some(t) = trailing_line {
        out.push(t);
    }
    if cols != "none" {
        out.push("/".to_owned());
        out.push(cols.to_owned());
    }
    Some(out.join(" "))
}

fn serialize_grid(
    rows: &str,
    cols: &str,
    areas: &str,
    auto_rows: &str,
    auto_cols: &str,
    auto_flow: &str,
) -> Option<String> {
    if auto_rows == "auto" && auto_cols == "auto" && auto_flow == "row" {
        return serialize_grid_template(rows, cols, areas);
    }
    if areas != "none" {
        return None;
    }
    let flow_words = words(auto_flow);
    let is_col = flow_words.iter().any(|w| w.eq_ignore_ascii_case("column"));
    let dense = flow_words.iter().any(|w| w.eq_ignore_ascii_case("dense"));
    if !is_col {
        // `[ auto-flow && dense? ] <auto-rows>? / <template-columns>`
        if rows != "none" || auto_cols != "auto" {
            return None;
        }
        let mut lhs = vec!["auto-flow"];
        if dense {
            lhs.push("dense");
        }
        if auto_rows != "auto" {
            lhs.push(auto_rows);
        }
        Some(format!("{} / {cols}", lhs.join(" ")))
    } else {
        // `<template-rows> / [ auto-flow && dense? ] <auto-columns>?`
        if cols != "none" || auto_rows != "auto" {
            return None;
        }
        let mut rhs = vec!["auto-flow"];
        if dense {
            rhs.push("dense");
        }
        if auto_cols != "auto" {
            rhs.push(auto_cols);
        }
        Some(format!("{rows} / {}", rhs.join(" ")))
    }
}

fn serialize_font_variant(val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let lig = val("font-variant-ligatures");
    let caps = val("font-variant-caps");
    let num = val("font-variant-numeric");
    let ea = val("font-variant-east-asian");
    let alt = val("font-variant-alternates");
    let pos = val("font-variant-position");
    let emoji = val("font-variant-emoji");
    if lig == "none" {
        return ([caps, num, ea, alt, pos, emoji]
            .iter()
            .all(|v| v == "normal"))
        .then(|| "none".to_owned());
    }
    let mut out = Vec::new();
    for v in [lig, caps, alt, num, ea, pos, emoji] {
        if v != "normal" {
            out.push(v);
        }
    }
    Some(if out.is_empty() {
        "normal".to_owned()
    } else {
        out.join(" ")
    })
}

fn serialize_font_shorthand(val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    // Any reset-only subproperty with a non-initial value prevents `font` shorthand serialization.
    for &(lh, init) in FONT_RESET_ONLY {
        if !val(lh).eq_ignore_ascii_case(init) {
            return None;
        }
    }
    let caps = val("font-variant-caps");
    let variant = match caps.to_ascii_lowercase().as_str() {
        "normal" => None,
        "small-caps" => Some("small-caps".to_owned()),
        _ => return None,
    };
    let stretch_kw = font_stretch_to_shorthand_keyword(&val("font-stretch"))?;
    let stretch = (!stretch_kw.is_empty()).then(|| stretch_kw.to_owned());
    let style_v = val("font-style");
    let style = match style_v.to_ascii_lowercase().as_str() {
        "normal" => None,
        "italic" | "oblique" => Some(style_v.to_ascii_lowercase()),
        _ if style_v.to_ascii_lowercase().starts_with("oblique ") => {
            Some(style_v.to_ascii_lowercase())
        }
        _ => return None,
    };
    let weight_v = val("font-weight");
    let weight = match weight_v.to_ascii_lowercase().as_str() {
        "normal" | "400" => None,
        _ => Some(weight_v),
    };
    let size = val("font-size");
    let lh = val("line-height");
    let family = val("font-family");
    if size.is_empty() || family.is_empty() {
        return None;
    }
    let mut out: Vec<String> = [style, variant, weight, stretch]
        .into_iter()
        .flatten()
        .collect();
    out.push(size);
    if !lh.eq_ignore_ascii_case("normal") {
        out.push("/".to_owned());
        out.push(lh);
    }
    out.push(family);
    Some(out.join(" "))
}

fn serialize_animation_range(start: &str, end: &str) -> Option<String> {
    let s_layers = split_outside(start, ',');
    let e_layers = split_outside(end, ',');
    if s_layers.len() != e_layers.len() {
        return None;
    }
    let mut out = Vec::with_capacity(s_layers.len());
    for (s, e) in s_layers.iter().zip(&e_layers) {
        let raw = format!("{} {}", s.trim(), e.trim());
        out.push(crate::css::specified_text("animation-range", &raw)?);
    }
    Some(out.join(", "))
}

fn serialize_transition(val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let props = split_outside(&val("transition-property"), ',');
    let durs = split_outside(&val("transition-duration"), ',');
    let timings = split_outside(&val("transition-timing-function"), ',');
    let delays = split_outside(&val("transition-delay"), ',');
    let behs = split_outside(&val("transition-behavior"), ',');
    let n = props.len();
    if durs.len() != n || timings.len() != n || delays.len() != n || behs.len() != n {
        return None;
    }
    let mut layers = Vec::with_capacity(n);
    for i in 0..n {
        let raw = format!(
            "{} {} {} {} {}",
            props[i].trim(),
            durs[i].trim(),
            timings[i].trim(),
            delays[i].trim(),
            behs[i].trim()
        );
        layers.push(crate::css::specified_text("transition", &raw)?);
    }
    Some(layers.join(", "))
}

fn serialize_animation(val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    if val("animation-timeline") != "auto"
        || val("animation-range-start") != "normal"
        || val("animation-range-end") != "normal"
    {
        return None;
    }
    let names = split_outside(&val("animation-name"), ',');
    let durs = split_outside(&val("animation-duration"), ',');
    let timings = split_outside(&val("animation-timing-function"), ',');
    let delays = split_outside(&val("animation-delay"), ',');
    let counts = split_outside(&val("animation-iteration-count"), ',');
    let dirs = split_outside(&val("animation-direction"), ',');
    let fills = split_outside(&val("animation-fill-mode"), ',');
    let states = split_outside(&val("animation-play-state"), ',');
    let n = names.len();
    if [
        durs.len(),
        timings.len(),
        delays.len(),
        counts.len(),
        dirs.len(),
        fills.len(),
        states.len(),
    ]
    .iter()
    .any(|&l| l != n)
    {
        return None;
    }
    let mut layers = Vec::with_capacity(n);
    for i in 0..n {
        let mut w = Vec::new();
        let (dur, delay, timing, count, dir, fill, state, name) = (
            durs[i].trim(),
            delays[i].trim(),
            timings[i].trim(),
            counts[i].trim(),
            dirs[i].trim(),
            fills[i].trim(),
            states[i].trim(),
            names[i].trim(),
        );
        let zero_delay = matches!(delay, "0s" | "0ms" | "0");
        let name_lower = name.to_ascii_lowercase();
        let name_is_timing = matches!(
            name_lower.as_str(),
            "ease" | "ease-in" | "ease-out" | "ease-in-out" | "linear" | "step-start" | "step-end"
        );
        let name_is_count = name_lower == "infinite";
        let name_is_dir = matches!(
            name_lower.as_str(),
            "normal" | "reverse" | "alternate" | "alternate-reverse"
        );
        let name_is_fill = matches!(name_lower.as_str(), "forwards" | "backwards" | "both");
        let name_is_state = matches!(name_lower.as_str(), "running" | "paused");
        if dur != "auto" && (dur != "0s" || !zero_delay) {
            w.push(dur);
        } else if !zero_delay {
            w.push(if dur == "auto" { "0s" } else { dur });
        }
        if timing != "ease" || name_is_timing {
            w.push(timing);
        }
        if !zero_delay {
            w.push(delay);
        }
        if count != "1" || name_is_count {
            w.push(count);
        }
        if dir != "normal" || name_is_dir {
            w.push(dir);
        }
        if fill != "none" || name_is_fill {
            w.push(fill);
        }
        if state != "running" || name_is_state {
            w.push(state);
        }
        if name != "none" || w.is_empty() {
            w.push(name);
        }
        layers.push(w.join(" "));
    }
    Some(layers.join(", "))
}

/// Candidate shorthands tried (most-encompassing first) when collapsing a declaration block into
/// `cssText` per CSSOM §6.7.2.
const BLOCK_SHORTHANDS: &[&str] = &[
    "border",
    "border-width",
    "border-style",
    "border-color",
    "border-top",
    "border-right",
    "border-bottom",
    "border-left",
    "border-image",
    "border-radius",
    "outline",
    "margin",
    "padding",
    "inset",
    "gap",
    "overflow",
    "place-items",
    "place-content",
    "place-self",
    "flex",
    "flex-flow",
    "grid",
    "grid-template",
    "grid-area",
    "grid-row",
    "grid-column",
    "list-style",
    "font",
    "font-synthesis",
    "contain-intrinsic-size",
    "white-space",
    "text-wrap",
    "animation",
    "animation-range",
    "transition",
];

/// Serializes a declaration list as CSSOM `cssText`, collapsing complete same-priority longhand
/// groups back into canonical shorthands (e.g. `margin-top/right/bottom/left` -> `margin`).
pub(crate) fn serialize_block_with_shorthands(decls: &[Decl]) -> String {
    if decls.is_empty() {
        return String::new();
    }
    // Fast path: if no declaration belongs to any collapsible shorthand, skip grouping completely.
    if !decls.iter().any(|d| !parent_shorthands(&d.name).is_empty()) {
        return decls
            .iter()
            .map(format_one_decl)
            .collect::<Vec<_>>()
            .join(" ");
    }
    let mut consumed = vec![false; decls.len()];
    let mut name_to_idx: HashMap<&str, usize> = HashMap::with_capacity(decls.len());
    for (idx, d) in decls.iter().enumerate() {
        name_to_idx.insert(d.name.as_str(), idx);
    }
    let mut replacements: Vec<(usize, String)> = Vec::new();
    for sh in BLOCK_SHORTHANDS
        .iter()
        .copied()
        .chain(super::groups::names())
    {
        let lhs = shorthand_longhands(sh);
        // Quick presence + unconsumed + matching-priority check before invoking serializer.
        let mut indices = Vec::with_capacity(lhs.len());
        let mut all_ok = true;
        let mut first_pos = usize::MAX;
        for &lh in lhs {
            let Some(&idx) = name_to_idx.get(lh) else {
                all_ok = false;
                break;
            };
            if consumed[idx] {
                all_ok = false;
                break;
            }
            first_pos = first_pos.min(idx);
            indices.push(idx);
        }
        if !all_ok {
            continue;
        }
        if let Some((text, imp)) = serialize_shorthand(sh, decls) {
            for idx in indices {
                consumed[idx] = true;
            }
            let suffix = if imp { " !important" } else { "" };
            replacements.push((first_pos, format!("{sh}: {text}{suffix};")));
        }
    }
    let mut out: Vec<(usize, String)> = replacements;
    for (idx, d) in decls.iter().enumerate() {
        if !consumed[idx] {
            out.push((idx, format_one_decl(d)));
        }
    }
    out.sort_by_key(|(pos, _)| *pos);
    out.into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_one_decl(decl: &Decl) -> String {
    let value = if decl.name.starts_with("--") {
        // Of an empty value only the space after the colon is written.
        decl.value.trim().to_owned()
    } else {
        shown_value(&decl.name, &decl.value)
    };
    let important = if decl.important { " !important" } else { "" };
    format!("{}: {value}{important};", decl.name)
}
