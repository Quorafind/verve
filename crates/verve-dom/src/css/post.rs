//! Post-declaration value normalization for the cascade: reusable color/math parse memos,
//! `currentcolor` resolution, computed `font-size`, and CSS math folding.

use std::collections::HashMap;

use super::calc::{length, length_calc, math_text};
use super::color::color_text;
use super::media::Environment;
use super::style::{CustomsPool, Style};
use super::values::format_px;
use super::{ROOT_FONT_SIZE, font_size_px};

const MAX_MEMO_COLORS: usize = 4096;
const MAX_MEMO_MATH: usize = 4096;

/// The computed text of colors and math functions already worked out, reused across refreshes.
#[derive(Default)]
pub(super) struct Memo {
    pub(super) colors: HashMap<String, Option<String>>,
    /// By `(font_size.to_bits(), root_font_size.to_bits())` -> `(value -> computed)`.
    /// Nested maps allow zero-allocation `&str` lookup on cache hit.
    math: HashMap<(u32, u32), HashMap<String, Option<String>>>,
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

/// A color is computed to the sRGB it comes to, as `getComputedStyle` answers it, except for
/// those of the newer spaces, which keep the text and the space they were written in.
pub(super) fn normalize_colors(style: &mut Style, memo: &mut HashMap<String, Option<String>>) {
    let mut has_plain_currentcolor = false;
    for (property, value) in style.plain_iter_mut() {
        if is_color_property(property) {
            if let Some(cached) = memo.get(value.as_str()) {
                if let Some(text) = cached {
                    value.clone_from(text);
                }
            } else {
                let computed = color_text(value);
                if memo.len() < MAX_MEMO_COLORS {
                    memo.insert(value.clone(), computed.clone());
                }
                if let Some(text) = computed {
                    *value = text;
                }
            }
            if property.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
                has_plain_currentcolor = true;
            }
        }
    }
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
        for (property, value) in style.plain_iter_mut() {
            if property.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
                value.clone_from(&current);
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

/// Whether `text` mentions a viewport-relative length unit (`vw`, `vh`, `vmin`, `vmax`).
fn has_viewport_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if !b.eq_ignore_ascii_case(&b'v') {
            continue;
        }
        let next = bytes.get(i + 1).map(u8::to_ascii_lowercase);
        if matches!(next, Some(b'w' | b'h')) {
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

/// [`font_size_px`], with what `rem` and the viewport units are measured against, and
/// `calc()` too.
fn computed_font_size(
    value: &str,
    parent: f32,
    root: f32,
    env: &Environment,
    used_viewport: &mut bool,
) -> Option<f32> {
    let value = value.trim();
    if value.contains('(') || value.ends_with("rem") {
        if has_viewport_unit(value) {
            *used_viewport = true;
        }
        let amount = length_calc(value, parent, root, env)?;
        return Some(amount.px + amount.percent / 100. * parent);
    }
    font_size_px(value, parent)
}

/// A font size is computed to pixels, so what inherits it inherits the size and not `1.5em`
/// to apply again. Answers the size in pixels, the node's own or its parent's.
pub(super) fn compute_font_size(
    style: &mut Style,
    inherited: &Style,
    root: f32,
    env: &Environment,
    used_viewport: &mut bool,
) -> f32 {
    let parent_size = inherited
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    let own = style
        .get("font-size")
        .and_then(|size| computed_font_size(size, parent_size, root, env, used_viewport));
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

/// A value that is a mathematical function is computed: what is all absolute folds into
/// pixels, what has a percentage in it keeps a `calc()` for the drawer to resolve against its
/// basis.
pub(super) fn compute_math(
    style: &mut Style,
    (font_size, root): (f32, f32),
    env: &Environment,
    memo: &mut Memo,
    used_viewport: &mut bool,
) {
    let font_key = (font_size.to_bits(), root.to_bits());
    for (_, value) in style.plain_iter_mut() {
        if !value.contains('(') {
            continue;
        }
        if has_viewport_unit(value) {
            *used_viewport = true;
        }
        let by_font = memo.math.entry(font_key).or_default();
        if let Some(cached) = by_font.get(value.as_str()) {
            if let Some(text) = cached {
                value.clone_from(text);
            }
        } else {
            let computed = math_text(value, font_size, root, env);
            if memo.math_entries < MAX_MEMO_MATH {
                by_font.insert(value.clone(), computed.clone());
                memo.math_entries += 1;
            }
            if let Some(text) = computed {
                *value = text;
            }
        }
    }
}
