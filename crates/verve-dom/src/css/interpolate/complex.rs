//! Property-specific CSS value interpolators (CSS Transitions / Transforms / Filter Effects):
//! shadows (`box-shadow` / `text-shadow`), individual transform properties (`translate` / `scale` /
//! `rotate`), 2D matrix decomposition fallback for `transform`, and filter list padding.

use super::super::color::{color, srgb_text};
use super::super::serialize::held_amount;
use super::super::syntax::{css_words, decimal, function_parts, split_outside, split_trimmed};
use super::super::transform::parse_angle_rad;
use super::matrix3d::{
    IDENTITY, Mat4, eval_transform_4x4, interpolate_mat4, quat_from_axis_angle, quat_slerp,
    quat_to_axis_angle,
};
use super::{
    angle_measure, identity, length_percentage, linear_px_pct_info, measure, measured,
    mixed_px_percent, structure, tint,
};

/// `value` of a `property` that casts shadows with each of them written whole, its colour first
/// and computed: `box-shadow`, `text-shadow`, and the `drop-shadow()`s of a filter. `None` for
/// any other property, and for a value that is no list of shadows.
pub(crate) fn computed_shadows(property: &str, value: &str, current_color: &str) -> Option<String> {
    match property {
        "box-shadow" | "text-shadow" => {
            canonical_shadow(value, current_color, property == "box-shadow")
        }
        "filter" | "backdrop-filter" => {
            let mut cast = false;
            let words: Option<Vec<String>> = css_words(value)
                .into_iter()
                .map(|word| match function_parts(word) {
                    Some((name, shadow)) if name.eq_ignore_ascii_case("drop-shadow") => {
                        cast = true;
                        let shadow = canonical_shadow(shadow, current_color, false)?;
                        Some(format!("drop-shadow({shadow})"))
                    }
                    _ => Some(word.to_owned()),
                })
                .collect();
            words.filter(|_| cast).map(|words| words.join(" "))
        }
        _ => None,
    }
}

/// Dispatches property-specific interpolation before falling back to generic [`super::interpolate`].
pub(super) fn interpolate_special(property: &str, from: &str, to: &str, t: f32) -> Option<String> {
    match property {
        "visibility" => super::visibility(from, to, t),
        "box-shadow" => interpolate_shadows(from, to, t, true),
        "text-shadow" => interpolate_shadows(from, to, t, false),
        "scale" => interpolate_scale(from, to, t),
        "translate" => interpolate_translate(from, to, t),
        "rotate" => interpolate_rotate(from, to, t),
        "transform" => interpolate_transform(from, to, t),
        "transform-origin" => interpolate_transform_origin(from, to, t),
        "perspective-origin" => interpolate_perspective_origin(from, to, t),
        "vertical-align" => interpolate_vertical_align(from, to, t),
        "word-spacing" => interpolate_spacing(from, to, t, false),
        "letter-spacing" => interpolate_spacing(from, to, t, true),
        "text-indent" => interpolate_text_indent(from, to, t),
        "grid-template-columns" | "grid-template-rows" => {
            super::grid::interpolate_grid_template(from, to, t)
        }
        "font-palette" => super::super::palette::interpolate_font_palette(from, to, t),
        "font-variation-settings" => interpolate_font_variation_settings(from, to, t),
        "filter" | "backdrop-filter" => interpolate_filters(from, to, t),
        "font-style" => interpolate_font_style(from, to, t),
        "font-stretch" | "font-width" => interpolate_font_stretch(from, to, t),
        "font-size-adjust" => interpolate_font_size_adjust(from, to, t),
        "contain-intrinsic-width"
        | "contain-intrinsic-height"
        | "contain-intrinsic-inline-size"
        | "contain-intrinsic-block-size" => interpolate_intrinsic_axis(from, to, t),
        "contain-intrinsic-size" => interpolate_intrinsic_size(from, to, t),
        "hyphenate-limit-chars" => interpolate_hyphenate_limit_chars(from, to, t),
        "hyphenate-limit-lines" => interpolate_hyphenate_limit_lines(from, to, t),
        _ => None,
    }
}

fn interpolate_perspective_origin(from: &str, to: &str, t: f32) -> Option<String> {
    let fa = super::super::computed_position(from, "horizontal-tb", "ltr")?;
    let fb = super::super::computed_position(to, "horizontal-tb", "ltr")?;
    let wa = css_words(&fa);
    let wb = css_words(&fb);
    if wa.len() != 2 || wb.len() != 2 {
        return None;
    }
    let x = lerp_len(wa[0], wb[0], t)?;
    let y = lerp_len(wa[1], wb[1], t)?;
    Some(format!("{x} {y}"))
}

fn interpolate_vertical_align(from: &str, to: &str, t: f32) -> Option<String> {
    fn norm(s: &str) -> &str {
        if s.trim().eq_ignore_ascii_case("baseline") {
            "0px"
        } else {
            s.trim()
        }
    }
    let (a, b) = (norm(from), norm(to));
    let (a_px, a_pct, a_has_pct) = linear_px_pct_info(a)?;
    let (b_px, b_pct, b_has_pct) = linear_px_pct_info(b)?;
    Some(length_percentage(
        a_px + (b_px - a_px) * t,
        a_pct + (b_pct - a_pct) * t,
        a_has_pct || b_has_pct,
    ))
}

fn interpolate_spacing(
    from: &str,
    to: &str,
    t: f32,
    preserve_normal_at_ends: bool,
) -> Option<String> {
    let (f, b) = (from.trim(), to.trim());
    if preserve_normal_at_ends {
        if t == 0. && f.eq_ignore_ascii_case("normal") {
            return Some("normal".to_owned());
        }
        if t == 1. && b.eq_ignore_ascii_case("normal") {
            return Some("normal".to_owned());
        }
    }
    fn norm(s: &str) -> &str {
        if s.eq_ignore_ascii_case("normal") {
            "0px"
        } else {
            s
        }
    }
    lerp_len(norm(f), norm(b), t)
}

fn parse_text_indent(text: &str) -> Option<(&str, bool, bool)> {
    let mut len: Option<&str> = None;
    let mut hanging = false;
    let mut each_line = false;
    for w in css_words(text.trim()) {
        if w.eq_ignore_ascii_case("hanging") {
            if hanging {
                return None;
            }
            hanging = true;
        } else if w.eq_ignore_ascii_case("each-line") {
            if each_line {
                return None;
            }
            each_line = true;
        } else if len.is_none() {
            len = Some(w);
        } else {
            return None;
        }
    }
    Some((len?, hanging, each_line))
}

fn interpolate_text_indent(from: &str, to: &str, t: f32) -> Option<String> {
    let (la, ha, ea) = parse_text_indent(from)?;
    let (lb, hb, eb) = parse_text_indent(to)?;
    if ha != hb || ea != eb {
        return None;
    }
    let mut out = if t == 0. {
        la.to_owned()
    } else if t == 1. {
        lb.to_owned()
    } else {
        lerp_len(la, lb, t)?
    };
    if ha {
        out.push_str(" hanging");
    }
    if ea {
        out.push_str(" each-line");
    }
    Some(out)
}

fn parse_variation_map(text: &str) -> Option<Vec<(String, f64)>> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("normal") || trimmed.is_empty() {
        return None;
    }
    let mut map: Vec<(String, f64)> = Vec::new();
    for item in split_trimmed(trimmed, ',') {
        let words = css_words(item);
        let [raw_tag, raw_num] = words.as_slice() else {
            return None;
        };
        let quote = raw_tag.chars().next().filter(|&c| c == '"' || c == '\'')?;
        let tag = raw_tag.strip_prefix(quote)?.strip_suffix(quote)?;
        let num = raw_num.parse::<f64>().ok().filter(|n| n.is_finite())?;
        if let Some(slot) = map.iter_mut().find(|(k, _)| k == tag) {
            slot.1 = num;
        } else {
            map.push((tag.to_owned(), num));
        }
    }
    map.sort_by(|a, b| a.0.cmp(&b.0));
    (!map.is_empty()).then_some(map)
}

fn interpolate_font_variation_settings(from: &str, to: &str, t: f32) -> Option<String> {
    let a = parse_variation_map(from)?;
    let b = parse_variation_map(to)?;
    if a.len() != b.len() || a.iter().zip(&b).any(|((ka, _), (kb, _))| ka != kb) {
        return None;
    }
    let tf = f64::from(t);
    let mut out = Vec::with_capacity(a.len());
    for ((tag, va), (_, vb)) in a.iter().zip(&b) {
        let v = (va + (vb - va) * tf).clamp(f64::from(f32::MIN), f64::from(f32::MAX));
        out.push(format!(
            "\"{tag}\" {}",
            super::super::color_value::number_text(v)
        ));
    }
    Some(out.join(", "))
}

/// Parses `font-style` into its oblique angle in degrees (`normal` -> `0`, `oblique` -> `14`).
/// Returns `None` for `italic` (discrete interpolation).
pub(super) fn parse_font_style_deg(text: &str) -> Option<f32> {
    let words = css_words(text.trim());
    match words.as_slice() {
        [w] if w.eq_ignore_ascii_case("normal") => Some(0.),
        [w] if w.eq_ignore_ascii_case("oblique") => Some(14.),
        [w, ang] if w.eq_ignore_ascii_case("oblique") => {
            Some(parse_angle_rad(ang)?.to_degrees().clamp(-90., 90.))
        }
        _ => None,
    }
}

fn interpolate_font_style(from: &str, to: &str, t: f32) -> Option<String> {
    let a = parse_font_style_deg(from)?;
    let b = parse_font_style_deg(to)?;
    let deg = (a + (b - a) * t).clamp(-90., 90.);
    if deg.abs() < 1e-4 {
        Some("normal".to_owned())
    } else {
        Some(format!("oblique {}deg", decimal(deg)))
    }
}

/// Parses `transform-origin` into `(x, y, z)` strings with keywords expanded to percentages
/// (`left`/`top` -> `0%`, `center` -> `50%`, `right`/`bottom` -> `100%`) and default `z = "0px"`.
pub(crate) fn parse_transform_origin_triple(text: &str) -> Option<[String; 3]> {
    let words = css_words(text.trim());
    if words.is_empty() || words.len() > 3 {
        return None;
    }
    let is_h = |w: &str| w.eq_ignore_ascii_case("left") || w.eq_ignore_ascii_case("right");
    let is_v = |w: &str| w.eq_ignore_ascii_case("top") || w.eq_ignore_ascii_case("bottom");
    let map_kw = |w: &str| -> String {
        match w.to_ascii_lowercase().as_str() {
            "left" | "top" => "0%".to_owned(),
            "center" => "50%".to_owned(),
            "right" | "bottom" => "100%".to_owned(),
            _ => w.to_owned(),
        }
    };
    let (x, y, z) = match words.as_slice() {
        [a] if is_v(a) => ("50%".to_owned(), map_kw(a), "0px".to_owned()),
        [a] => (map_kw(a), "50%".to_owned(), "0px".to_owned()),
        [a, b] if is_v(a) || is_h(b) => (map_kw(b), map_kw(a), "0px".to_owned()),
        [a, b] => (map_kw(a), map_kw(b), "0px".to_owned()),
        [a, b, c] if is_v(a) || is_h(b) => (map_kw(b), map_kw(a), (*c).to_owned()),
        [a, b, c] => (map_kw(a), map_kw(b), (*c).to_owned()),
        _ => return None,
    };
    Some([x, y, z])
}

fn interpolate_transform_origin(from: &str, to: &str, t: f32) -> Option<String> {
    let a = parse_transform_origin_triple(from)?;
    let b = parse_transform_origin_triple(to)?;
    let x = lerp_len(&a[0], &b[0], t)?;
    let y = lerp_len(&a[1], &b[1], t)?;
    let z = lerp_len(&a[2], &b[2], t)?;
    if is_zero_px(&z) {
        Some(format!("{x} {y}"))
    } else {
        Some(format!("{x} {y} {z}"))
    }
}

/// Canonicalizes a `box-shadow` / `text-shadow` computed value with color first in `rgb()` form.
fn canonical_shadow(text: &str, current_color: &str, has_spread: bool) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let fallback = color(current_color).unwrap_or([0., 0., 0., 1.]);
    let layers: Option<Vec<String>> = split_trimmed(trimmed, ',')
        .into_iter()
        .map(|part| {
            let mut inset = false;
            let mut col: Option<[f32; 4]> = None;
            let mut lengths: Vec<&str> = Vec::with_capacity(4);
            for word in css_words(part) {
                if has_spread && word.eq_ignore_ascii_case("inset") {
                    if inset {
                        return None;
                    }
                    inset = true;
                } else if word.eq_ignore_ascii_case("currentcolor") {
                    if col.is_some() {
                        return None;
                    }
                    col = Some(fallback);
                } else if let Some(rgba) = color(word) {
                    if col.is_some() {
                        return None;
                    }
                    col = Some(rgba);
                } else if measured(word).is_some() {
                    lengths.push(word);
                } else {
                    return None;
                }
            }
            let max_len = if has_spread { 4 } else { 3 };
            if lengths.len() < 2 || lengths.len() > max_len {
                return None;
            }
            let c = col.unwrap_or(fallback);
            let col_text = srgb_text(c[0], c[1], c[2], c[3]);
            let x = if lengths[0] == "0" { "0px" } else { lengths[0] };
            let y = if lengths[1] == "0" { "0px" } else { lengths[1] };
            let blur = match lengths.get(2).copied() {
                Some("0") | None => "0px",
                Some(s) => s,
            };
            if has_spread {
                let spread = match lengths.get(3).copied() {
                    Some("0") | None => "0px",
                    Some(s) => s,
                };
                let suffix = if inset { " inset" } else { "" };
                Some(format!("{col_text} {x} {y} {blur} {spread}{suffix}"))
            } else {
                Some(format!("{col_text} {x} {y} {blur}"))
            }
        })
        .collect();
    layers.map(|list| list.join(", "))
}

pub(crate) fn font_stretch_percent(text: &str) -> Option<f32> {
    match text.trim().to_ascii_lowercase().as_str() {
        "ultra-condensed" => Some(50.),
        "extra-condensed" => Some(62.5),
        "condensed" => Some(75.),
        "semi-condensed" => Some(87.5),
        "normal" => Some(100.),
        "semi-expanded" => Some(112.5),
        "expanded" => Some(125.),
        "extra-expanded" => Some(150.),
        "ultra-expanded" => Some(200.),
        other => other
            .strip_suffix('%')
            .and_then(|n| n.trim().parse::<f32>().ok())
            .filter(|n| n.is_finite() && *n >= 0.),
    }
}

pub(crate) fn font_stretch_computed(text: &str) -> String {
    font_stretch_percent(text)
        .map(|p| format!("{}%", decimal(p)))
        .unwrap_or_else(|| text.trim().to_owned())
}

fn interpolate_font_stretch(from: &str, to: &str, t: f32) -> Option<String> {
    let a = font_stretch_percent(from)?;
    let b = font_stretch_percent(to)?;
    let v = (a + (b - a) * t).max(0.);
    Some(format!("{}%", decimal(v)))
}

pub(super) fn parse_font_size_adjust_val(text: &str) -> Option<(&'static str, f32)> {
    let words = css_words(text.trim());
    let (metric, raw_num) = match words.as_slice() {
        [n] => ("ex-height", *n),
        [m, n] => {
            let metric = match m.to_ascii_lowercase().as_str() {
                "ex-height" => "ex-height",
                "cap-height" => "cap-height",
                "ch-width" => "ch-width",
                "ic-width" => "ic-width",
                "ic-height" => "ic-height",
                _ => return None,
            };
            (metric, *n)
        }
        _ => return None,
    };
    let n = raw_num.parse::<f32>().ok().filter(|v| v.is_finite())?;
    Some((metric, n))
}

fn interpolate_font_size_adjust(from: &str, to: &str, t: f32) -> Option<String> {
    let (ma, a) = parse_font_size_adjust_val(from)?;
    let (mb, b) = parse_font_size_adjust_val(to)?;
    if ma != mb {
        return None;
    }
    let v = (a + (b - a) * t).max(0.);
    if ma == "ex-height" {
        Some(decimal(v))
    } else {
        Some(format!("{ma} {}", decimal(v)))
    }
}

fn parse_intrinsic_axis(text: &str) -> Option<(bool, Option<&str>)> {
    let words = css_words(text.trim());
    match words.as_slice() {
        [w] if w.eq_ignore_ascii_case("none") => Some((false, None)),
        [w] if measured(w).is_some() => Some((false, Some(*w))),
        [a, b] if a.eq_ignore_ascii_case("auto") && b.eq_ignore_ascii_case("none") => {
            Some((true, None))
        }
        [a, b] if a.eq_ignore_ascii_case("auto") && measured(b).is_some() => Some((true, Some(*b))),
        _ => None,
    }
}

fn interpolate_intrinsic_axis(from: &str, to: &str, t: f32) -> Option<String> {
    let (auto_a, len_a) = parse_intrinsic_axis(from)?;
    let (auto_b, len_b) = parse_intrinsic_axis(to)?;
    if auto_a != auto_b {
        return None;
    }
    let (la, lb) = (len_a?, len_b?);
    let raw = lerp_len(la, lb, t)?;
    let clamped = if let Some((n, unit)) = measured(&raw)
        && n < 0.
    {
        format!("0{unit}")
    } else {
        raw
    };
    Some(if auto_a {
        format!("auto {clamped}")
    } else {
        clamped
    })
}

fn split_intrinsic_pair(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let toks = css_words(trimmed);
    let mut parts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    let mut cursor = 0;
    while i < toks.len() {
        let start = trimmed[cursor..].find(toks[i])? + cursor;
        if toks[i].eq_ignore_ascii_case("auto") && i + 1 < toks.len() {
            let after_auto = start + toks[i].len();
            let second_start = trimmed[after_auto..].find(toks[i + 1])? + after_auto;
            let end = second_start + toks[i + 1].len();
            parts.push((start, end));
            cursor = end;
            i += 2;
        } else {
            let end = start + toks[i].len();
            parts.push((start, end));
            cursor = end;
            i += 1;
        }
    }
    match parts.as_slice() {
        [(s, e)] => Some((&trimmed[*s..*e], &trimmed[*s..*e])),
        [(s1, e1), (s2, e2)] => Some((&trimmed[*s1..*e1], &trimmed[*s2..*e2])),
        _ => None,
    }
}

fn interpolate_intrinsic_size(from: &str, to: &str, t: f32) -> Option<String> {
    let (fa, fb) = split_intrinsic_pair(from)?;
    let (ta, tb) = split_intrinsic_pair(to)?;
    let w = interpolate_intrinsic_axis(fa, ta, t)?;
    let h = interpolate_intrinsic_axis(fb, tb, t)?;
    Some(if w == h { w } else { format!("{w} {h}") })
}

fn parse_hyphenate_limit_chars(text: &str) -> Option<[Option<f32>; 3]> {
    let words = css_words(text.trim());
    let parse_slot = |w: &str| -> Option<Option<f32>> {
        if w.eq_ignore_ascii_case("auto") {
            Some(None)
        } else {
            w.parse::<f32>().ok().filter(|n| n.is_finite()).map(Some)
        }
    };
    match words.as_slice() {
        [a] => Some([parse_slot(a)?, None, None]),
        [a, b] => {
            let sb = parse_slot(b)?;
            Some([parse_slot(a)?, sb, sb])
        }
        [a, b, c] => Some([parse_slot(a)?, parse_slot(b)?, parse_slot(c)?]),
        _ => None,
    }
}

fn format_hyphenate_limit_chars(slots: [Option<i64>; 3]) -> String {
    let fmt = |v: Option<i64>| match v {
        None => "auto".to_owned(),
        Some(n) => n.to_string(),
    };
    if slots[0].is_none() && slots[1].is_none() && slots[2].is_none() {
        "auto".to_owned()
    } else if slots[1] == slots[2] {
        format!("{} {}", fmt(slots[0]), fmt(slots[1]))
    } else {
        format!("{} {} {}", fmt(slots[0]), fmt(slots[1]), fmt(slots[2]))
    }
}

pub(crate) fn canonical_hyphenate_limit_chars(text: &str) -> Option<String> {
    let slots = parse_hyphenate_limit_chars(text)?;
    Some(format_hyphenate_limit_chars([
        slots[0].map(|v| v.round() as i64),
        slots[1].map(|v| v.round() as i64),
        slots[2].map(|v| v.round() as i64),
    ]))
}

fn interpolate_hyphenate_limit_chars(from: &str, to: &str, t: f32) -> Option<String> {
    let a = parse_hyphenate_limit_chars(from)?;
    let b = parse_hyphenate_limit_chars(to)?;
    let mut out = [None; 3];
    for i in 0..3 {
        out[i] = match (a[i], b[i]) {
            (None, None) => None,
            (Some(va), Some(vb)) => Some((va + (vb - va) * t).round() as i64),
            _ => return None,
        };
    }
    Some(format_hyphenate_limit_chars(out))
}

fn interpolate_hyphenate_limit_lines(from: &str, to: &str, t: f32) -> Option<String> {
    let a = from.trim().parse::<f32>().ok().filter(|n| n.is_finite())?;
    let b = to.trim().parse::<f32>().ok().filter(|n| n.is_finite())?;
    let v = (a + (b - a) * t).round().max(0.) as i64;
    Some(v.to_string())
}

/// Whether `property` has a specialized interpolator that handles `(from, to)`.
pub(super) fn can_interpolate_special(property: &str, from: &str, to: &str) -> bool {
    interpolate_special(property, from, to, 0.5).is_some()
}

#[derive(Clone, Debug)]
struct Shadow<'a> {
    inset: bool,
    x: &'a str,
    y: &'a str,
    blur: &'a str,
    spread: &'a str,
    color: [f32; 4],
}

fn parse_shadow(text: &str, allow_inset_spread: bool) -> Option<Shadow<'_>> {
    let mut inset = false;
    let mut col: Option<[f32; 4]> = None;
    let mut lengths: Vec<&str> = Vec::with_capacity(4);
    for word in css_words(text) {
        if allow_inset_spread && word.eq_ignore_ascii_case("inset") {
            if inset {
                return None;
            }
            inset = true;
        } else if let Some(rgba) = color(word) {
            if col.is_some() {
                return None;
            }
            col = Some(rgba);
        } else if measured(word).is_some() {
            lengths.push(word);
        } else {
            return None;
        }
    }
    let max_len = if allow_inset_spread { 4 } else { 3 };
    if lengths.len() < 2 || lengths.len() > max_len {
        return None;
    }
    Some(Shadow {
        inset,
        x: lengths[0],
        y: lengths[1],
        blur: lengths.get(2).copied().unwrap_or("0px"),
        spread: lengths.get(3).copied().unwrap_or("0px"),
        color: col.unwrap_or([0., 0., 0., 1.]),
    })
}

fn parse_shadow_list(text: &str, allow_inset_spread: bool) -> Option<Vec<Shadow<'_>>> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    split_trimmed(trimmed, ',')
        .into_iter()
        .map(|part| parse_shadow(part, allow_inset_spread))
        .collect()
}

fn lerp_len(a: &str, b: &str, t: f32) -> Option<String> {
    if a == b {
        return Some(a.to_owned());
    }
    measure(a, b, t).or_else(|| mixed_px_percent(a, b, t))
}

fn lerp_shadow(a: &Shadow<'_>, b: &Shadow<'_>, t: f32, has_spread: bool) -> Option<String> {
    if a.inset != b.inset {
        return None;
    }
    let x = lerp_len(a.x, b.x, t)?;
    let y = lerp_len(a.y, b.y, t)?;
    let raw_blur = lerp_len(a.blur, b.blur, t)?;
    let blur = if let Some((n, unit)) = measured(&raw_blur)
        && n < 0.
    {
        format!("0{unit}")
    } else {
        raw_blur
    };
    let alpha = (a.color[3] + (b.color[3] - a.color[3]) * t).clamp(0., 1.);
    let col = if alpha <= 1e-6 {
        srgb_text(0., 0., 0., 0.)
    } else {
        // Premultiplied sRGB interpolation with clamped target alpha so t < 0 yields
        // transparent black and t > 1 extrapolates channels cleanly past 1.0 alpha.
        let ch = |i: usize| {
            let pa = a.color[i] * a.color[3];
            let pb = b.color[i] * b.color[3];
            ((pa + (pb - pa) * t) / alpha).clamp(0., 1.)
        };
        srgb_text(ch(0), ch(1), ch(2), alpha)
    };
    if has_spread {
        let spread = lerp_len(a.spread, b.spread, t)?;
        let suffix = if a.inset { " inset" } else { "" };
        Some(format!("{col} {x} {y} {blur} {spread}{suffix}"))
    } else {
        Some(format!("{col} {x} {y} {blur}"))
    }
}

fn interpolate_shadows(from: &str, to: &str, t: f32, has_spread: bool) -> Option<String> {
    let a = parse_shadow_list(from, has_spread)?;
    let b = parse_shadow_list(to, has_spread)?;
    let count = a.len().max(b.len());
    if count == 0 {
        return Some("none".to_owned());
    }
    let zero = |inset: bool| Shadow {
        inset,
        x: "0px",
        y: "0px",
        blur: "0px",
        spread: "0px",
        color: [0., 0., 0., 0.],
    };
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let out_layer = match (a.get(i), b.get(i)) {
            (Some(sa), Some(sb)) => lerp_shadow(sa, sb, t, has_spread)?,
            (Some(sa), None) => lerp_shadow(sa, &zero(sa.inset), t, has_spread)?,
            (None, Some(sb)) => lerp_shadow(&zero(sb.inset), sb, t, has_spread)?,
            (None, None) => unreachable!(),
        };
        out.push(out_layer);
    }
    Some(out.join(", "))
}

fn parse_scale_factor(word: &str) -> Option<f32> {
    if let Some(pct) = word.strip_suffix('%') {
        pct.parse::<f32>().ok().map(|p| p / 100.)
    } else {
        word.parse::<f32>().ok()
    }
}

pub(super) fn parse_scale_triple(text: &str) -> Option<[f32; 3]> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some([1., 1., 1.]);
    }
    let words = css_words(trimmed);
    match words.as_slice() {
        [x] => {
            let v = parse_scale_factor(x)?;
            Some([v, v, 1.])
        }
        [x, y] => Some([parse_scale_factor(x)?, parse_scale_factor(y)?, 1.]),
        [x, y, z] => Some([
            parse_scale_factor(x)?,
            parse_scale_factor(y)?,
            parse_scale_factor(z)?,
        ]),
        _ => None,
    }
}

fn interpolate_scale(from: &str, to: &str, t: f32) -> Option<String> {
    if from.trim().eq_ignore_ascii_case("none") && to.trim().eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let a = parse_scale_triple(from)?;
    let b = parse_scale_triple(to)?;
    let sx = a[0] + (b[0] - a[0]) * t;
    let sy = a[1] + (b[1] - a[1]) * t;
    let sz = a[2] + (b[2] - a[2]) * t;
    if (sz - 1.).abs() > 1e-5 {
        Some(format!("{} {} {}", decimal(sx), decimal(sy), decimal(sz)))
    } else if (sx - sy).abs() < 1e-5 {
        Some(decimal(sx))
    } else {
        Some(format!("{} {}", decimal(sx), decimal(sy)))
    }
}

pub(super) fn parse_translate_triple(text: &str) -> Option<[&str; 3]> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(["0px", "0px", "0px"]);
    }
    let words = css_words(trimmed);
    match words.as_slice() {
        [x] => Some([x, "0px", "0px"]),
        [x, y] => Some([x, y, "0px"]),
        [x, y, z] => Some([x, y, z]),
        _ => None,
    }
}

fn is_zero_px(s: &str) -> bool {
    matches!(s.trim(), "0" | "0px" | "-0px")
}

fn interpolate_translate(from: &str, to: &str, t: f32) -> Option<String> {
    if from.trim().eq_ignore_ascii_case("none") && to.trim().eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let a = parse_translate_triple(from)?;
    let b = parse_translate_triple(to)?;
    let x = lerp_len(a[0], b[0], t)?;
    let y = lerp_len(a[1], b[1], t)?;
    let z = lerp_len(a[2], b[2], t)?;
    if !is_zero_px(&z) {
        Some(format!("{x} {y} {z}"))
    } else if is_zero_px(&y) {
        Some(x)
    } else {
        Some(format!("{x} {y}"))
    }
}

pub(super) fn parse_rotate_axis_angle(text: &str) -> Option<([f32; 3], f32)> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(([0., 0., 1.], 0.));
    }
    let words = css_words(trimmed);
    match words.as_slice() {
        [ang] => Some(([0., 0., 1.], parse_angle_rad(ang)?.to_degrees())),
        [axis, ang] => {
            let deg = parse_angle_rad(ang)?.to_degrees();
            match axis.to_ascii_lowercase().as_str() {
                "x" => Some(([1., 0., 0.], deg)),
                "y" => Some(([0., 1., 0.], deg)),
                "z" => Some(([0., 0., 1.], deg)),
                _ => None,
            }
        }
        [x, y, z, ang] => {
            let vx = x.parse::<f32>().ok()?;
            let vy = y.parse::<f32>().ok()?;
            let vz = z.parse::<f32>().ok()?;
            let len = (vx * vx + vy * vy + vz * vz).sqrt();
            let axis = if len > 1e-6 {
                [vx / len, vy / len, vz / len]
            } else {
                [0., 0., 1.]
            };
            Some((axis, parse_angle_rad(ang)?.to_degrees()))
        }
        _ => None,
    }
}

fn interpolate_rotate(from: &str, to: &str, t: f32) -> Option<String> {
    if from.trim().eq_ignore_ascii_case("none") && to.trim().eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let (ax_a, deg_a) = parse_rotate_axis_angle(from)?;
    let (ax_b, deg_b) = parse_rotate_axis_angle(to)?;
    let is_z = |ax: [f32; 3]| ax[0].abs() < 1e-5 && ax[1].abs() < 1e-5 && (ax[2] - 1.).abs() < 1e-5;
    if is_z(ax_a) && is_z(ax_b) {
        let deg = deg_a + (deg_b - deg_a) * t;
        return Some(format!("{}deg", decimal(deg)));
    }
    let same_axis = (ax_a[0] - ax_b[0]).abs() < 1e-4
        && (ax_a[1] - ax_b[1]).abs() < 1e-4
        && (ax_a[2] - ax_b[2]).abs() < 1e-4;
    if same_axis || deg_a.abs() < 1e-5 || deg_b.abs() < 1e-5 {
        let axis = if deg_a.abs() < 1e-5 { ax_b } else { ax_a };
        let deg = deg_a + (deg_b - deg_a) * t;
        if is_z(axis) {
            return Some(format!("{}deg", decimal(deg)));
        }
        return Some(format!(
            "{} {} {} {}deg",
            decimal(axis[0]),
            decimal(axis[1]),
            decimal(axis[2]),
            decimal(deg)
        ));
    }
    // Different 3D rotation axes: interpolate via unit quaternion SLERP (with extrapolation).
    let qa = quat_from_axis_angle(
        [f64::from(ax_a[0]), f64::from(ax_a[1]), f64::from(ax_a[2])],
        f64::from(deg_a).to_radians(),
    );
    let qb = quat_from_axis_angle(
        [f64::from(ax_b[0]), f64::from(ax_b[1]), f64::from(ax_b[2])],
        f64::from(deg_b).to_radians(),
    );
    let (axis, rad) = quat_to_axis_angle(quat_slerp(qa, qb, f64::from(t)));
    let deg = rad.to_degrees() as f32;
    let ax32 = [axis[0] as f32, axis[1] as f32, axis[2] as f32];
    if is_z(ax32) {
        Some(format!("{}deg", decimal(deg)))
    } else {
        Some(format!(
            "{} {} {} {}deg",
            decimal(ax32[0]),
            decimal(ax32[1]),
            decimal(ax32[2]),
            decimal(deg)
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxisKind {
    X,
    Y,
    Z,
    TwoD,
    ThreeD,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RotateKind {
    Plain,
    X,
    Y,
    Z,
    ThreeD,
}

#[derive(Clone, Debug)]
enum TransformPrimitive {
    Translate([String; 3], AxisKind),
    Scale([f32; 3], AxisKind),
    Rotate([f64; 3], f64, RotateKind),
    SkewX(f64),
    SkewY(f64),
    Skew(f64, f64),
    /// Reciprocal perspective `-1 / d` in `[-1, 0]` (`0` for `perspective(none)`).
    Perspective(f64),
    Matrix(Mat4),
}

fn fmt_f64_trim(v: f64) -> String {
    let clean = if v.abs() < 1e-12 { 0. } else { v };
    let rounded = (clean * 1e9).round() / 1e9;
    let clean = if rounded == 0. { 0. } else { rounded };
    let s = format!("{clean:.9}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn parse_angle_deg_f64(text: &str) -> Option<f64> {
    let t = text.trim();
    if t == "0" {
        return Some(0.);
    }
    let lower = t.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        v.trim().parse::<f64>().ok().filter(|n| n.is_finite())
    } else if let Some(v) = lower.strip_suffix("turn") {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| n * 360.)
    } else if let Some(v) = lower.strip_suffix("grad") {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| n * 0.9)
    } else if let Some(v) = lower.strip_suffix("rad") {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(f64::to_degrees)
    } else {
        parse_angle_rad(t).map(|r| f64::from(r).to_degrees())
    }
}

fn parse_transform_primitive(word: &str) -> Option<TransformPrimitive> {
    let (name, args_str) = function_parts(word)?;
    let args = split_outside(args_str, ',');
    let lower = name.to_ascii_lowercase();
    let arg_s = |i: usize| args.get(i).map(|s| s.trim().to_owned());
    let arg_deg = |i: usize| parse_angle_deg_f64(args.get(i)?);
    let arg_f64 = |i: usize| {
        args.get(i)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    };
    match lower.as_str() {
        "translate" => Some(TransformPrimitive::Translate(
            [
                arg_s(0)?,
                arg_s(1).unwrap_or_else(|| "0px".to_owned()),
                "0px".to_owned(),
            ],
            AxisKind::TwoD,
        )),
        "translatex" => Some(TransformPrimitive::Translate(
            [arg_s(0)?, "0px".to_owned(), "0px".to_owned()],
            AxisKind::X,
        )),
        "translatey" => Some(TransformPrimitive::Translate(
            ["0px".to_owned(), arg_s(0)?, "0px".to_owned()],
            AxisKind::Y,
        )),
        "translatez" => Some(TransformPrimitive::Translate(
            ["0px".to_owned(), "0px".to_owned(), arg_s(0)?],
            AxisKind::Z,
        )),
        "translate3d" => Some(TransformPrimitive::Translate(
            [arg_s(0)?, arg_s(1)?, arg_s(2)?],
            AxisKind::ThreeD,
        )),
        "scale" => {
            let sx = parse_scale_factor(args.first()?.trim())?;
            let sy = match args.get(1) {
                Some(s) => parse_scale_factor(s.trim())?,
                None => sx,
            };
            Some(TransformPrimitive::Scale([sx, sy, 1.], AxisKind::TwoD))
        }
        "scalex" => Some(TransformPrimitive::Scale(
            [parse_scale_factor(args.first()?.trim())?, 1., 1.],
            AxisKind::X,
        )),
        "scaley" => Some(TransformPrimitive::Scale(
            [1., parse_scale_factor(args.first()?.trim())?, 1.],
            AxisKind::Y,
        )),
        "scalez" => Some(TransformPrimitive::Scale(
            [1., 1., parse_scale_factor(args.first()?.trim())?],
            AxisKind::Z,
        )),
        "scale3d" => Some(TransformPrimitive::Scale(
            [
                parse_scale_factor(args.first()?.trim())?,
                parse_scale_factor(args.get(1)?.trim())?,
                parse_scale_factor(args.get(2)?.trim())?,
            ],
            AxisKind::ThreeD,
        )),
        "rotate" => Some(TransformPrimitive::Rotate(
            [0., 0., 1.],
            arg_deg(0)?,
            RotateKind::Plain,
        )),
        "rotatez" => Some(TransformPrimitive::Rotate(
            [0., 0., 1.],
            arg_deg(0)?,
            RotateKind::Z,
        )),
        "rotatex" => Some(TransformPrimitive::Rotate(
            [1., 0., 0.],
            arg_deg(0)?,
            RotateKind::X,
        )),
        "rotatey" => Some(TransformPrimitive::Rotate(
            [0., 1., 0.],
            arg_deg(0)?,
            RotateKind::Y,
        )),
        "rotate3d" => {
            let (x, y, z, deg) = (arg_f64(0)?, arg_f64(1)?, arg_f64(2)?, arg_deg(3)?);
            let len = (x * x + y * y + z * z).sqrt();
            if len <= 1e-12 {
                Some(TransformPrimitive::Rotate(
                    [0., 0., 1.],
                    0.,
                    RotateKind::ThreeD,
                ))
            } else {
                Some(TransformPrimitive::Rotate(
                    [x / len, y / len, z / len],
                    deg,
                    RotateKind::ThreeD,
                ))
            }
        }
        "skewx" => Some(TransformPrimitive::SkewX(arg_deg(0)?)),
        "skewy" => Some(TransformPrimitive::SkewY(arg_deg(0)?)),
        "skew" => Some(TransformPrimitive::Skew(
            arg_deg(0)?,
            args.get(1)
                .and_then(|s| parse_angle_deg_f64(s))
                .unwrap_or(0.),
        )),
        "perspective" => {
            let raw = args.first()?.trim();
            if raw.eq_ignore_ascii_case("none") {
                Some(TransformPrimitive::Perspective(0.))
            } else {
                let m = eval_transform_4x4(word, None, 16., 16.)?;
                Some(TransformPrimitive::Perspective(m[11]))
            }
        }
        "matrix" | "matrix3d" => Some(TransformPrimitive::Matrix(eval_transform_4x4(
            word, None, 16., 16.,
        )?)),
        _ => None,
    }
}

fn identity_primitive(p: &TransformPrimitive) -> TransformPrimitive {
    match p {
        TransformPrimitive::Translate(_, d3) => TransformPrimitive::Translate(
            ["0px".to_owned(), "0px".to_owned(), "0px".to_owned()],
            *d3,
        ),
        TransformPrimitive::Scale(_, d3) => TransformPrimitive::Scale([1., 1., 1.], *d3),
        TransformPrimitive::Rotate(axis, _, d3) => TransformPrimitive::Rotate(*axis, 0., *d3),
        TransformPrimitive::SkewX(_) => TransformPrimitive::SkewX(0.),
        TransformPrimitive::SkewY(_) => TransformPrimitive::SkewY(0.),
        TransformPrimitive::Skew(_, _) => TransformPrimitive::Skew(0., 0.),
        TransformPrimitive::Perspective(_) => TransformPrimitive::Perspective(0.),
        TransformPrimitive::Matrix(_) => TransformPrimitive::Matrix(IDENTITY),
    }
}

fn lerp_primitive_pair(a: &TransformPrimitive, b: &TransformPrimitive, t: f32) -> Option<String> {
    let tf = f64::from(t);
    match (a, b) {
        (TransformPrimitive::Translate(va, ka), TransformPrimitive::Translate(vb, kb)) => {
            let x = lerp_len(&va[0], &vb[0], t)?;
            let y = lerp_len(&va[1], &vb[1], t)?;
            let z = lerp_len(&va[2], &vb[2], t)?;
            if *ka == AxisKind::Z && *kb == AxisKind::Z {
                Some(format!("translateZ({z})"))
            } else if *ka == AxisKind::ThreeD
                || *kb == AxisKind::ThreeD
                || *ka == AxisKind::Z
                || *kb == AxisKind::Z
                || !is_zero_px(&z)
            {
                Some(format!("translate3d({x}, {y}, {z})"))
            } else if *ka == AxisKind::X && *kb == AxisKind::X {
                Some(format!("translateX({x})"))
            } else if *ka == AxisKind::Y && *kb == AxisKind::Y {
                Some(format!("translateY({y})"))
            } else if is_zero_px(&y) {
                Some(format!("translate({x})"))
            } else {
                Some(format!("translate({x}, {y})"))
            }
        }
        (TransformPrimitive::Scale(va, ka), TransformPrimitive::Scale(vb, kb)) => {
            let sx = va[0] + (vb[0] - va[0]) * t;
            let sy = va[1] + (vb[1] - va[1]) * t;
            let sz = va[2] + (vb[2] - va[2]) * t;
            if *ka == AxisKind::Z && *kb == AxisKind::Z {
                Some(format!("scaleZ({})", decimal(sz)))
            } else if *ka == AxisKind::ThreeD
                || *kb == AxisKind::ThreeD
                || *ka == AxisKind::Z
                || *kb == AxisKind::Z
                || (sz - 1.).abs() > 1e-5
            {
                Some(format!(
                    "scale3d({}, {}, {})",
                    decimal(sx),
                    decimal(sy),
                    decimal(sz)
                ))
            } else if *ka == AxisKind::X && *kb == AxisKind::X {
                Some(format!("scaleX({})", decimal(sx)))
            } else if *ka == AxisKind::Y && *kb == AxisKind::Y {
                Some(format!("scaleY({})", decimal(sy)))
            } else if (sx - sy).abs() < 1e-5 {
                Some(format!("scale({})", decimal(sx)))
            } else {
                Some(format!("scale({}, {})", decimal(sx), decimal(sy)))
            }
        }
        (
            TransformPrimitive::Rotate(ax_a, deg_a, ka),
            TransformPrimitive::Rotate(ax_b, deg_b, kb),
        ) => {
            let dot = ax_a[0] * ax_b[0] + ax_a[1] * ax_b[1] + ax_a[2] * ax_b[2];
            let is_z = |ax: [f64; 3]| {
                ax[0].abs() < 1e-5 && ax[1].abs() < 1e-5 && (ax[2] - 1.).abs() < 1e-5
            };
            let same_axis = (dot - 1.).abs() < 1e-4;
            let opposite_axis = (dot + 1.).abs() < 1e-4;
            if same_axis || opposite_axis || deg_a.abs() < 1e-6 || deg_b.abs() < 1e-6 {
                let (axis, a_deg, b_deg) = if deg_a.abs() < 1e-6 {
                    (*ax_b, 0., *deg_b)
                } else if deg_b.abs() < 1e-6 {
                    (*ax_a, *deg_a, 0.)
                } else if opposite_axis {
                    (*ax_a, *deg_a, -*deg_b)
                } else {
                    (*ax_a, *deg_a, *deg_b)
                };
                let deg = a_deg + (b_deg - a_deg) * tf;
                if *ka == *kb {
                    match ka {
                        RotateKind::Plain => {
                            return Some(format!("rotate({}deg)", fmt_f64_trim(deg)));
                        }
                        RotateKind::X => return Some(format!("rotateX({}deg)", fmt_f64_trim(deg))),
                        RotateKind::Y => return Some(format!("rotateY({}deg)", fmt_f64_trim(deg))),
                        RotateKind::Z => return Some(format!("rotateZ({}deg)", fmt_f64_trim(deg))),
                        RotateKind::ThreeD => {}
                    }
                }
                if is_z(axis) && *ka == RotateKind::Plain && *kb == RotateKind::Plain {
                    return Some(format!("rotate({}deg)", fmt_f64_trim(deg)));
                }
                return Some(format!(
                    "rotate3d({}, {}, {}, {}deg)",
                    fmt_f64_trim(axis[0]),
                    fmt_f64_trim(axis[1]),
                    fmt_f64_trim(axis[2]),
                    fmt_f64_trim(deg)
                ));
            }
            let qa = quat_from_axis_angle(*ax_a, deg_a.to_radians());
            let qb = quat_from_axis_angle(*ax_b, deg_b.to_radians());
            let (axis, rad) = quat_to_axis_angle(quat_slerp(qa, qb, tf));
            Some(format!(
                "rotate3d({}, {}, {}, {}deg)",
                fmt_f64_trim(axis[0]),
                fmt_f64_trim(axis[1]),
                fmt_f64_trim(axis[2]),
                fmt_f64_trim(rad.to_degrees())
            ))
        }
        (TransformPrimitive::SkewX(a), TransformPrimitive::SkewX(b)) => {
            Some(format!("skewX({}deg)", fmt_f64_trim(a + (b - a) * tf)))
        }
        (TransformPrimitive::SkewY(a), TransformPrimitive::SkewY(b)) => {
            Some(format!("skewY({}deg)", fmt_f64_trim(a + (b - a) * tf)))
        }
        (TransformPrimitive::Skew(xa, ya), TransformPrimitive::Skew(xb, yb)) => Some(format!(
            "skew({}deg, {}deg)",
            fmt_f64_trim(xa + (xb - xa) * tf),
            fmt_f64_trim(ya + (yb - ya) * tf)
        )),
        (TransformPrimitive::Perspective(pa), TransformPrimitive::Perspective(pb)) => {
            let p = (pa + (pb - pa) * tf).clamp(-1., 0.);
            if p >= -1e-9 {
                Some("perspective(none)".to_owned())
            } else {
                Some(format!("perspective({}px)", fmt_f64_trim(-1. / p)))
            }
        }
        (TransformPrimitive::Matrix(ma), TransformPrimitive::Matrix(mb)) => {
            interpolate_mat4(*ma, *mb, tf)
        }
        _ => None,
    }
}

/// Interpolates CSS `transform` lists per CSS Transforms 1 §16 / Level 2 §10:
/// matching primitive prefixes interpolate pairwise (preserving percentages, multi-turn rotations,
/// skew angles, and per-function matrices), extra suffixes interpolate against their identity, and
/// any mismatched suffix pair falls back to 4×4 matrix decomposition.
fn interpolate_transform(from: &str, to: &str, t: f32) -> Option<String> {
    let (from_none, to_none) = (
        from.trim().eq_ignore_ascii_case("none"),
        to.trim().eq_ignore_ascii_case("none"),
    );
    if from_none && to_none {
        return Some("none".to_owned());
    }
    let words_a: Vec<&str> = if from_none {
        Vec::new()
    } else {
        css_words(from)
    };
    let words_b: Vec<&str> = if to_none { Vec::new() } else { css_words(to) };
    let mut out = Vec::with_capacity(words_a.len().max(words_b.len()));
    let mut i = 0usize;
    while i < words_a.len() || i < words_b.len() {
        match (words_a.get(i), words_b.get(i)) {
            (Some(&wa), Some(&wb)) => {
                if let (Some(pa), Some(pb)) =
                    (parse_transform_primitive(wa), parse_transform_primitive(wb))
                    && let Some(step) = lerp_primitive_pair(&pa, &pb, t)
                {
                    out.push(step);
                    i += 1;
                    continue;
                }
                // Mismatched primitive: compose remaining suffixes into 4×4 matrices.
                let tail_a = words_a[i..].join(" ");
                let tail_b = words_b[i..].join(" ");
                let ma = eval_transform_4x4(&tail_a, None, 16., 16.)?;
                let mb = eval_transform_4x4(&tail_b, None, 16., 16.)?;
                out.push(interpolate_mat4(ma, mb, f64::from(t))?);
                return Some(out.join(" "));
            }
            (Some(&wa), None) => {
                let pa = parse_transform_primitive(wa)?;
                let pb = identity_primitive(&pa);
                out.push(lerp_primitive_pair(&pa, &pb, t)?);
                i += 1;
            }
            (None, Some(&wb)) => {
                let pb = parse_transform_primitive(wb)?;
                let pa = identity_primitive(&pb);
                out.push(lerp_primitive_pair(&pa, &pb, t)?);
                i += 1;
            }
            (None, None) => break,
        }
    }
    Some(if out.is_empty() {
        "none".to_owned()
    } else {
        out.join(" ")
    })
}

fn lerp_filter_fn(a: &str, b: &str, t: f32) -> Option<String> {
    let ((na, ia), (nb, ib)) = (function_parts(a)?, function_parts(b)?);
    if !na.eq_ignore_ascii_case(nb) {
        return None;
    }
    if na.eq_ignore_ascii_case("drop-shadow") {
        let sa = parse_shadow(ia, false)?;
        let sb = parse_shadow(ib, false)?;
        return Some(format!("drop-shadow({})", lerp_shadow(&sa, &sb, t, false)?));
    }
    let inner = structure(ia, ib, t)
        .or_else(|| angle_measure(ia, ib, t))
        .or_else(|| measure(ia, ib, t))
        .or_else(|| tint(ia, ib, t))?;
    Some(format!("{na}({})", held_amount(na, inner)))
}

fn filter_words(s: &str) -> Vec<&str> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        Vec::new()
    } else {
        css_words(trimmed)
    }
}

fn interpolate_filters(from: &str, to: &str, t: f32) -> Option<String> {
    let (a, b) = (filter_words(from), filter_words(to));
    let count = a.len().max(b.len());
    if count == 0 {
        return Some("none".to_owned());
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let step = match (a.get(i), b.get(i)) {
            (Some(fa), Some(fb)) => lerp_filter_fn(fa, fb, t)?,
            (Some(fa), None) => lerp_filter_fn(fa, &identity(fa)?, t)?,
            (None, Some(fb)) => lerp_filter_fn(&identity(fb)?, fb, t)?,
            (None, None) => unreachable!(),
        };
        out.push(step);
    }
    Some(out.join(" "))
}
