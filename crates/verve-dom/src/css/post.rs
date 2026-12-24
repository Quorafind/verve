//! Post-declaration value normalization for the cascade: reusable color/math parse memos,
//! `currentcolor` resolution, computed `font-size`, and CSS math folding.

use super::calc::{Metrics, length, length_calc_with_metrics, math_text_with_metrics};
use super::color::{color_text_with_current, color_text_with_scheme};
use super::media::Environment;
use super::style::{CustomsPool, Style};
use super::values::format_px;
use super::{ROOT_FONT_SIZE, font_size_px};
use crate::fxhash::FxHashMap;

const MAX_MEMO_COLORS: usize = 4096;
const MAX_MEMO_MATH: usize = 4096;

type MathKey = (u32, u32, u32, u32, u32, u32);
type MathMemo = FxHashMap<MathKey, FxHashMap<String, Option<String>>>;

/// The computed text of colors and math functions already worked out, reused across refreshes.
#[derive(Default)]
pub(super) struct Memo {
    pub(super) colors_light: FxHashMap<String, Option<String>>,
    pub(super) colors_dark: FxHashMap<String, Option<String>>,
    /// By `(font_size, root_font_size, line_height, root_line_height)` bits -> `(value -> computed)`.
    /// Nested maps allow zero-allocation `&str` lookup on cache hit.
    math: MathMemo,
    math_entries: usize,
    /// Viewport `(width, height, dpr)` bits that `math` entries were resolved against.
    math_env: Option<(u32, u32, u32)>,
    /// Weak intern pool for `Customs` layers so unchanged `--*` maps reuse their `Arc` pointer.
    pub(super) customs: CustomsPool,
}

impl Memo {
    pub(super) fn sync_env(&mut self, env: &Environment) {
        let now = (
            env.width.to_bits(),
            env.height.to_bits(),
            env.device_pixel_ratio.to_bits(),
        );
        if self.math_env != Some(now) {
            self.math.clear();
            self.math_entries = 0;
            self.math_env = Some(now);
        }
    }
}

/// Whether `property` is a color's: what `getComputedStyle` answers as `rgb()`.
fn is_color_property(property: &str) -> bool {
    !property.starts_with("--")
        && (property == "color"
            || property.ends_with("-color")
            || matches!(property, "fill" | "stroke"))
}

/// Whether `light-dark()` resolves to its dark branch on an element with `style`.
fn is_dark_scheme(style: &Style, env_dark: bool) -> bool {
    let Some(cs) = style.get("color-scheme") else {
        return false;
    };
    let mut has_light = false;
    let mut has_dark = false;
    for word in cs.split_whitespace() {
        if word.eq_ignore_ascii_case("light") {
            has_light = true;
        } else if word.eq_ignore_ascii_case("dark") {
            has_dark = true;
        }
    }
    match (has_light, has_dark) {
        (false, true) => true,
        (true, true) => env_dark,
        _ => false,
    }
}

/// A color is computed to the sRGB it comes to, as `getComputedStyle` answers it, except for
/// those of the newer spaces, which keep the text and the space they were written in.
pub(super) fn normalize_colors(
    style: &mut Style,
    inherited: &Style,
    env_dark: bool,
    memo: &mut Memo,
    used_color_scheme: &mut bool,
) {
    let dark = is_dark_scheme(style, env_dark);
    let inherited_shared =
        style.shares_inherited_with(inherited) && dark == is_dark_scheme(inherited, env_dark);
    let color_memo = if dark {
        &mut memo.colors_dark
    } else {
        &mut memo.colors_light
    };
    let mut has_plain_currentcolor = false;
    // Colours with `currentcolor` inside them, worked out once the element's colour is.
    let mut with_current: Vec<String> = Vec::new();
    let mut normalize_entry = |property: &String, value: &mut String| {
        if super::color_value::is_alpha_property(property) {
            if let Some(text) = super::color_value::alpha_computed(value) {
                *value = text;
            }
            return;
        }
        if is_color_property(property) {
            if value.contains('(') && value.to_ascii_lowercase().contains("light-dark(") {
                *used_color_scheme = true;
            }
            if property != "color"
                && value.contains('(')
                && value.to_ascii_lowercase().contains("currentcolor")
            {
                with_current.push(property.clone());
                return;
            }
            if let Some(cached) = color_memo.get(value.as_str()) {
                if let Some(text) = cached {
                    value.clone_from(text);
                }
            } else {
                let computed = color_text_with_scheme(value, dark);
                if color_memo.len() < MAX_MEMO_COLORS {
                    color_memo.insert(value.clone(), computed.clone());
                }
                if let Some(text) = computed {
                    *value = text;
                }
            }
            if property.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
                has_plain_currentcolor = true;
            }
        }
    };
    for (property, value) in style.own_iter_mut() {
        normalize_entry(property, value);
    }
    if !inherited_shared && style.has_inherited() {
        for (property, value) in style.inherited_iter_mut() {
            normalize_entry(property, value);
        }
    }
    if !with_current.is_empty() {
        resolve_functional_currentcolor(style, &with_current, dark);
    }
    resolve_plain_currentcolor(style, inherited_shared, has_plain_currentcolor);
}

fn resolve_functional_currentcolor(style: &mut Style, with_current: &[String], dark: bool) {
    let current = style
        .get("color")
        .cloned()
        .unwrap_or_else(|| "rgb(0, 0, 0)".to_owned());
    for name in with_current {
        if let Some(value) = style.get_mut(name)
            && let Some(text) = color_text_with_current(value, &current, dark)
        {
            *value = text;
        }
    }
}

fn resolve_plain_currentcolor(
    style: &mut Style,
    inherited_shared: bool,
    has_plain_currentcolor: bool,
) {
    let has_custom_currentcolor = !style.touched().is_empty()
        && style.touched().iter().any(|name| {
            name.ends_with("-color")
                && style
                    .get(name)
                    .is_some_and(|v| v.eq_ignore_ascii_case("currentcolor"))
        });
    if !has_plain_currentcolor && !has_custom_currentcolor {
        return;
    }
    // `currentcolor` in any other color property computes to the element's own color, as
    // Chrome answers it.
    let current = style
        .get("color")
        .cloned()
        .unwrap_or_else(|| "rgb(0, 0, 0)".to_owned());
    if has_plain_currentcolor {
        for (property, value) in style.own_iter_mut() {
            if property.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
                value.clone_from(&current);
            }
        }
        if !inherited_shared && style.has_inherited() {
            for (property, value) in style.inherited_iter_mut() {
                if property.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
                    value.clone_from(&current);
                }
            }
        }
    }
    if has_custom_currentcolor {
        let own: Vec<String> = style.touched().to_vec();
        for name in &own {
            if name.ends_with("-color")
                && let Some(value) = style.get_mut(name)
                && value.eq_ignore_ascii_case("currentcolor")
            {
                value.clone_from(&current);
            }
        }
    }
}

/// Whether `text` mentions a viewport-relative length unit (`vw`, `vh`, `vi`, `vb`, `vmin`, `vmax`).
fn has_viewport_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if !b.eq_ignore_ascii_case(&b'v') {
            continue;
        }
        let next = bytes.get(i + 1).map(u8::to_ascii_lowercase);
        if matches!(next, Some(b'w' | b'h' | b'i' | b'b')) {
            return true;
        }
        if next == Some(b'm')
            && let Some(tail) = bytes.get(i + 2..i + 4)
            && (tail.eq_ignore_ascii_case(b"in") || tail.eq_ignore_ascii_case(b"ax"))
        {
            return true;
        }
    }
    false
}

/// Whether `text` mentions a container-query length unit (`cqw`, `cqh`, `cqi`, `cqb`, `cqmin`, `cqmax`).
pub(super) fn has_container_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i].eq_ignore_ascii_case(&b'c')
            && bytes[i + 1].eq_ignore_ascii_case(&b'q')
            && matches!(
                bytes[i + 2].to_ascii_lowercase(),
                b'w' | b'h' | b'i' | b'b' | b'm'
            )
        {
            return true;
        }
    }
    false
}

/// Resolved line height of an already-cascaded style (such as the parent or root element).
pub(super) fn resolved_line_height(style: &Style, font_size: f32) -> f32 {
    let Some(raw) = style.get("line-height").map(|s| s.trim()) else {
        return font_size * 1.2;
    };
    if raw.eq_ignore_ascii_case("normal") || raw.is_empty() {
        return font_size * 1.2;
    }
    if let Ok(factor) = raw.parse::<f32>()
        && factor.is_finite()
    {
        return factor * font_size;
    }
    if let Some(pct) = raw
        .strip_suffix('%')
        .and_then(|s| s.trim().parse::<f32>().ok())
    {
        return pct / 100. * font_size;
    }
    length(raw, font_size).unwrap_or(font_size * 1.2)
}

/// [`font_size_px`], with what `rem`, `lh`/`rlh` and the viewport units are measured against,
/// and `calc()` too.
fn computed_font_size(
    value: &str,
    metrics: Metrics,
    env: &Environment,
    used_viewport: &mut bool,
) -> Option<f32> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if value.contains('(')
        || lower.ends_with("rem")
        || lower.ends_with("lh")
        || has_container_unit(value)
        || has_foldable_unit_suffix(&lower)
    {
        if has_viewport_unit(value) || has_container_unit(value) {
            *used_viewport = true;
        }
        let amount = length_calc_with_metrics(value, metrics, env)?;
        return Some(amount.px + amount.percent / 100. * metrics.font_size);
    }
    font_size_px(value, metrics.font_size)
}

/// A font size is computed to pixels, so what inherits it inherits the size and not `1.5em`
/// to apply again. Answers the size in pixels, the node's own or its parent's.
pub(super) fn compute_font_size(
    style: &mut Style,
    inherited: &Style,
    (root_font, root_lh): (f32, f32),
    (container_width, container_height): (Option<f32>, Option<f32>),
    env: &Environment,
    used_viewport: &mut bool,
) -> f32 {
    let parent_size = inherited
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    if style.shares_inherited_with(inherited) {
        return parent_size;
    }
    let parent_lh = resolved_line_height(inherited, parent_size);
    let metrics = Metrics {
        font_size: parent_size,
        root_font_size: root_font,
        line_height: parent_lh,
        root_line_height: root_lh,
        container_width,
        container_height,
    };
    let own = style
        .get("font-size")
        .and_then(|size| computed_font_size(size, metrics, env, used_viewport));
    if let Some(px) = own {
        style.insert("font-size".into(), format_px(px));
        return px;
    }
    // Written in pixels already, or not a size at all: the parent's.
    style
        .get("font-size")
        .and_then(|size| length(size, parent_size))
        .unwrap_or(parent_size)
}

/// Resolves the element's `line-height` to pixels for `lh` / `rlh` unit evaluation.
/// If `line-height` itself references `lh` / `rlh` / `cq*`, it resolves against the parent's
/// line height / query container and writes back the computed pixel value.
pub(super) fn compute_line_height(
    style: &mut Style,
    inherited: &Style,
    font_size: f32,
    (root_font, root_lh): (f32, f32),
    (container_width, container_height): (Option<f32>, Option<f32>),
    env: &Environment,
    used_viewport: &mut bool,
) -> f32 {
    if style.shares_inherited_with(inherited) {
        return resolved_line_height(inherited, font_size);
    }
    let Some(raw) = style.get("line-height").cloned() else {
        return font_size * 1.2;
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("normal") || trimmed.is_empty() {
        return font_size * 1.2;
    }
    if let Ok(factor) = trimmed.parse::<f32>()
        && factor.is_finite()
    {
        return factor * font_size;
    }
    if let Some(pct) = trimmed
        .strip_suffix('%')
        .and_then(|s| s.trim().parse::<f32>().ok())
    {
        return pct / 100. * font_size;
    }
    if has_viewport_unit(trimmed) || has_container_unit(trimmed) {
        *used_viewport = true;
    }
    let parent_font = inherited
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    let parent_lh = resolved_line_height(inherited, parent_font);
    let metrics = Metrics {
        font_size,
        root_font_size: root_font,
        line_height: parent_lh,
        root_line_height: root_lh,
        container_width,
        container_height,
    };
    let Some(amount) = length_calc_with_metrics(trimmed, metrics, env) else {
        return font_size * 1.2;
    };
    let px = amount.px + amount.percent / 100. * font_size;
    if has_foldable_bare_unit(trimmed) {
        style.insert("line-height".into(), format_px(px));
    }
    px
}

fn has_foldable_unit_suffix(lower: &str) -> bool {
    lower.ends_with("rlh")
        || lower.ends_with("lh")
        || lower.ends_with("cqw")
        || lower.ends_with("cqh")
        || lower.ends_with("cqi")
        || lower.ends_with("cqb")
        || lower.ends_with("cqmin")
        || lower.ends_with("cqmax")
        || lower.ends_with("rcap")
        || lower.ends_with("cap")
        || lower.ends_with("ric")
        || lower.ends_with("ic")
        || lower.ends_with("rex")
        || lower.ends_with("rch")
        || lower.ends_with("vw")
        || lower.ends_with("vh")
        || lower.ends_with("vi")
        || lower.ends_with("vb")
        || lower.ends_with("vmin")
        || lower.ends_with("vmax")
}

/// Fast ASCII scan for bare length units that must be folded into pixels during cascade
/// (`lh`/`rlh`, `cq*`, `cap`/`rcap`, `ic`/`ric`, `rex`/`rch`, `vw`/`vh`/`vi`/`vb`/`vmin`/`vmax`).
fn has_foldable_bare_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !bytes.iter().any(u8::is_ascii_digit) {
        return false;
    }
    for i in 0..bytes.len().saturating_sub(1) {
        let a = bytes[i].to_ascii_lowercase();
        let b = bytes[i + 1].to_ascii_lowercase();
        if (a == b'l' && b == b'h')
            || (a == b'c' && b == b'q')
            || (a == b'i' && b == b'c')
            || (a == b'v' && matches!(b, b'w' | b'h' | b'i' | b'b' | b'm'))
            || (a == b'c'
                && b == b'a'
                && bytes
                    .get(i + 2)
                    .is_some_and(|c| c.eq_ignore_ascii_case(&b'p')))
            || (a == b'r'
                && matches!(b, b'e' | b'c')
                && bytes
                    .get(i + 2)
                    .is_some_and(|c| matches!(c.to_ascii_lowercase(), b'x' | b'h')))
        {
            return true;
        }
    }
    false
}

/// A value that is a mathematical function is computed: what is all absolute folds into
/// pixels, what has a percentage in it keeps a `calc()` for the drawer to resolve against its
/// basis. Bare `lh` / `rlh` and container-query (`cq*`) lengths are resolved to computed pixels
/// here as well.
pub(super) fn compute_math(
    style: &mut Style,
    inherited: &Style,
    metrics: Metrics,
    env: &Environment,
    memo: &mut Memo,
    used_viewport: &mut bool,
) {
    let key = (
        metrics.font_size.to_bits(),
        metrics.root_font_size.to_bits(),
        metrics.line_height.to_bits(),
        metrics.root_line_height.to_bits(),
        metrics.container_width.map_or(u32::MAX, f32::to_bits),
        metrics.container_height.map_or(u32::MAX, f32::to_bits),
    );
    let inherited_shared = style.shares_inherited_with(inherited);
    let mut fold_entry = |property: &String, value: &mut String| {
        if value.contains('(') {
            if has_viewport_unit(value) || has_container_unit(value) {
                *used_viewport = true;
            }
            let by_metrics = memo.math.entry(key).or_default();
            if let Some(cached) = by_metrics.get(value.as_str()) {
                if let Some(text) = cached {
                    value.clone_from(text);
                }
            } else {
                let computed = if super::calc_size::has_calc_size(value) {
                    super::calc_size::compute(property, value, metrics, env)
                } else {
                    math_text_with_metrics(value, metrics, env)
                        .map(|s| match s.as_str() {
                            "NaN" => "0".to_owned(),
                            "infinity" => "33554400".to_owned(),
                            "-infinity" => "-33554400".to_owned(),
                            _ => s,
                        })
                        .or_else(|| {
                            (!property.starts_with("--"))
                                .then(|| fold_embedded_math(value, metrics, env))
                                .flatten()
                        })
                };
                if memo.math_entries < MAX_MEMO_MATH {
                    by_metrics.insert(value.clone(), computed.clone());
                    memo.math_entries += 1;
                }
                if let Some(text) = computed {
                    *value = text;
                }
            }
        } else if !property.starts_with("--") && has_foldable_bare_unit(value) {
            if has_viewport_unit(value) || has_container_unit(value) {
                *used_viewport = true;
            }
            let mut changed = false;
            let words: Vec<String> = value
                .split_whitespace()
                .map(|word| {
                    let bare = word.trim_end_matches(',');
                    let lower = bare.to_ascii_lowercase();
                    if has_foldable_unit_suffix(&lower)
                        && let Some(calc) = length_calc_with_metrics(bare, metrics, env)
                        && calc.percent == 0.
                    {
                        changed = true;
                        return format!("{}{}", format_px(calc.px), &word[bare.len()..]);
                    }
                    word.to_owned()
                })
                .collect();
            if changed {
                *value = words.join(" ");
            }
        }
    };
    for (property, value) in style.own_iter_mut() {
        fold_entry(property, value);
    }
    if !inherited_shared && style.has_inherited() {
        for (property, value) in style.inherited_iter_mut() {
            fold_entry(property, value);
        }
    }
}

/// Folds math functions embedded inside multi-token lists or outer non-math functions (such as
/// `grid-template-columns: calc(6px + 8%) calc(12px + 12%) 34px` or `transform: rotate(min(90deg))`).
/// Returns `Some(rewritten)` only when at least one inner math function was folded.
fn fold_embedded_math(text: &str, metrics: Metrics, env: &Environment) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut changed = false;
    while i < bytes.len() {
        let b = bytes[i];
        // Copy quoted strings verbatim.
        if b == b'"' || b == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        // Look for an identifier followed by `(`.
        if b.is_ascii_alphabetic()
            && (i == 0
                || !bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i - 1] != b'-'
                    && bytes[i - 1] != b'_')
        {
            let name_start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'(' {
                let open = i;
                let mut depth = 1i32;
                let mut j = open + 1;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth == 0 {
                    let slice = &text[name_start..j];
                    let fn_name = &text[name_start..open];
                    if matches!(
                        fn_name.to_ascii_lowercase().as_str(),
                        "rgb"
                            | "rgba"
                            | "hsl"
                            | "hsla"
                            | "hwb"
                            | "lab"
                            | "oklab"
                            | "lch"
                            | "oklch"
                            | "color"
                            | "color-mix"
                            | "light-dark"
                    ) {
                        out.push_str(slice);
                        i = j;
                        continue;
                    }
                    if let Some(folded) = math_text_with_metrics(slice, metrics, env)
                        && !matches!(folded.as_str(), "infinity" | "-infinity" | "NaN")
                    {
                        out.push_str(&folded);
                        changed = true;
                        i = j;
                        continue;
                    }
                    // Not a math function itself (e.g. `rotate(...)`, `minmax(...)`, `repeat(...)`):
                    // recurse inside its argument list.
                    let inner = &text[open + 1..j - 1];
                    if inner.contains('(')
                        && let Some(inner_folded) = fold_embedded_math(inner, metrics, env)
                    {
                        out.push_str(&text[name_start..open + 1]);
                        out.push_str(&inner_folded);
                        out.push(')');
                        changed = true;
                        i = j;
                        continue;
                    }
                    out.push_str(slice);
                    i = j;
                    continue;
                }
            }
            out.push_str(&text[name_start..i]);
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    changed.then_some(out)
}
