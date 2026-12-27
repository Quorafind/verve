//! Post-declaration value normalization for the cascade: reusable color/math parse memos,
//! `currentcolor` resolution, computed `font-size`, and CSS math folding.

use std::sync::Arc;

use super::calc::{
    Metrics, has_sibling_fn, length, length_calc_with_metrics, math_text_with_metrics,
};
use super::color::{color_text_with_current, color_text_with_scheme};
use super::font_units::{FontTable, SharedFontTable, has_font_unit};
use super::media::Environment;
use super::reach::Axes;
use super::scrollbar::{Gutter, classic_thickness};
use super::style::{CustomsPool, Style};
use super::styler::Styler;
use super::values::format_px;
use super::{ROOT_FONT_SIZE, font_size_px};
use crate::fxhash::FxHashMap;

const MAX_MEMO_COLORS: usize = 4096;
const MAX_MEMO_MATH: usize = 4096;

/// The font size, the root's, the line height, the root's, the container's width and height,
/// the viewport's, the root scrollbar gutter, and whether the root writing mode is vertical.
type MathKey = [u32; 11];
type MathMemo = FxHashMap<(MathKey, bool), FxHashMap<String, Option<String>>>;

/// 只保存一份根变量基表，和当前文档的其他级联备忘一起释放。
pub(super) struct RootTheme {
    pub(super) seed: Style,
    pub(super) resolved: Style,
    pub(super) raw: FxHashMap<String, String>,
    pub(super) readers: FxHashMap<String, Vec<String>>,
}

/// The computed text of colors and math functions already worked out, reused across refreshes.
#[derive(Default)]
pub(super) struct Memo {
    pub(super) inputs: super::cascade::Inputs,
    pub(super) root_theme: Option<Box<RootTheme>>,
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
    /// Whether a property takes a value, by property and then value: a theme sets the same few
    /// through `var()` on every element.
    taken: FxHashMap<String, FxHashMap<String, bool>>,
}

impl Memo {
    /// 与上次实际级联的尺寸比较。快照没有临时缓存时保留所有依赖。
    pub(super) fn resize_axes(&self, next: &Environment) -> Axes {
        let Some((w, h, dpr)) = self.math_env else {
            return Axes::BOTH;
        };
        if dpr != next.device_pixel_ratio.to_bits() {
            return Axes::BOTH;
        }
        match (w != next.width.to_bits(), h != next.height.to_bits()) {
            (true, false) => Axes::WIDTH,
            (false, true) => Axes::HEIGHT,
            _ => Axes::BOTH,
        }
    }

    /// Whether `property` takes `value`, judged as a declaration written with it is.
    pub(super) fn takes(&mut self, property: &str, value: &str) -> bool {
        if let Some(taken) = self
            .taken
            .get(property)
            .and_then(|values| values.get(value))
        {
            return *taken;
        }
        let taken = super::sheet::takes(property, value);
        if !self.taken.contains_key(property) {
            self.taken.insert(property.to_owned(), FxHashMap::default());
        }
        if let Some(values) = self.taken.get_mut(property)
            && values.len() < MAX_MEMO_COLORS
        {
            values.insert(value.to_owned(), taken);
        }
        taken
    }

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

/// Root element viewport state affecting viewport-percentage units (`vi`/`vb` axis orientation
/// and `scrollbar-gutter: stable` viewport adjustment).
pub(super) fn root_viewport_state(style: &Style) -> (bool, [f32; 2]) {
    let vertical = style.get("writing-mode").is_some_and(|w| {
        matches!(
            w.trim().to_ascii_lowercase().as_str(),
            "vertical-rl" | "vertical-lr" | "sideways-rl" | "sideways-lr"
        )
    });
    let value = |property: &str| style.get(property).map(String::as_str);
    let Some(width) = classic_thickness(value("scrollbar-width"), value("scrollbar-color")) else {
        return (vertical, [0., 0.]);
    };
    let gutter = Gutter::parse(value("scrollbar-gutter").unwrap_or_default());
    let reserve = |property: &str, inline: bool| match (inline, gutter) {
        (true, Gutter::BothEdges) => width * 2.,
        (true, Gutter::Stable) => width,
        _ if value(property).is_some_and(|value| value.trim().eq_ignore_ascii_case("scroll")) => {
            width
        }
        _ => 0.,
    };
    (
        vertical,
        [
            reserve("overflow-y", !vertical),
            reserve("overflow-x", vertical),
        ],
    )
}

/// What the lengths of an element are worked out in, beside its own font.
pub(super) struct Setting<'a> {
    pub(super) env: &'a Environment,
    pub(super) fonts: &'a FontTable,
    /// The root element's style; `None` for the root element itself.
    pub(super) root: Option<&'a Style>,
    /// The font size and the line height of the root element.
    pub(super) root_sizes: (f32, f32),
    /// The width and the height of the element's query containers.
    pub(super) container: (Option<f32>, Option<f32>),
    /// Whether the root element has a vertical writing mode (`vi`/`vb`).
    pub(super) root_vertical: bool,
    /// Reserved root scrollbar gutter `[width, height]`.
    pub(super) viewport_gutter: [f32; 2],
    /// `(sibling_index, sibling_count)` for `sibling-index()` / `sibling-count()`.
    pub(super) sibling_pos: (u32, u32),
}

impl Setting<'_> {
    pub(super) fn metrics(&self, font_size: f32, line_height: f32) -> Metrics {
        Metrics {
            line_height,
            root_line_height: self.root_sizes.1,
            container_width: self.container.0,
            container_height: self.container.1,
            root_vertical: self.root_vertical,
            viewport_gutter: self.viewport_gutter,
            sibling_index: self.sibling_pos.0,
            sibling_count: self.sibling_pos.1,
            ..Metrics::from_fonts(font_size, self.root_sizes.0)
        }
    }

    /// `metrics` with what the font of `style` measures, and the root's.
    fn measured(&self, metrics: Metrics, style: &Style) -> Metrics {
        let root = self.root.unwrap_or(style);
        Metrics {
            units: self.fonts.units(style, metrics.font_size),
            root_units: self.fonts.units(root, metrics.root_font_size),
            ..metrics
        }
    }

    /// [`Setting::measured`] if `text` has a unit that asks for it.
    fn measured_for(&self, text: &str, metrics: Metrics, style: &Style) -> Metrics {
        if has_font_unit(text) {
            self.measured(metrics, style)
        } else {
            metrics
        }
    }
}

/// What the lengths of a keyframe are worked out in: the window, or the frame, the element is in,
/// and the root element.
pub(crate) struct Surroundings {
    env: Environment,
    fonts: SharedFontTable,
    root: Arc<Style>,
}

impl Surroundings {
    /// Those of an element of a document with `root`, in the `viewport` of a frame if it is in one.
    pub(crate) fn new(styler: &Styler, root: Arc<Style>, viewport: Option<[f32; 2]>) -> Self {
        let mut env = styler.environment().clone();
        if let Some([width, height]) = viewport {
            [env.width, env.height] = [width, height];
        }
        Self {
            env,
            fonts: styler.shared_fonts(),
            root,
        }
    }

    pub(super) fn prefers_dark(&self) -> bool {
        self.env.dark
    }

    pub(super) fn root_font(&self) -> f32 {
        font_size_of(Some(&self.root))
    }

    /// `text` with its lengths in pixels, as [`Folder::with_pixels`] has it, on an element or for
    /// the size of a font below one, of `style`.
    pub(super) fn with_pixels(&self, text: &str, style: Option<&Style>) -> Option<String> {
        if !mentions_cascade_unit(text) {
            return None;
        }
        let initial = Style::new();
        let style = style.unwrap_or(&initial);
        let root_size = self.root_font();
        let (root_vertical, viewport_gutter) = root_viewport_state(&self.root);
        let setting = Setting {
            env: &self.env,
            fonts: &self.fonts,
            root: Some(&self.root),
            root_sizes: (root_size, resolved_line_height(&self.root, root_size)),
            container: (None, None),
            root_vertical,
            viewport_gutter,
            sibling_pos: (1, 1),
        };
        let font_size = font_size_of(Some(style));
        let metrics = setting.metrics(font_size, resolved_line_height(style, font_size));
        let folder = Folder {
            metrics: setting.measured_for(text, metrics, style),
            env: &self.env,
            used_viewport: &mut Axes::default(),
        };
        folder.with_pixels(text)
    }
}

/// The computed `font-size` of `style`, or the initial one.
pub(super) fn font_size_of(style: Option<&Style>) -> f32 {
    style
        .and_then(|style| style.get("font-size"))
        .and_then(|size| length(size, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE)
}

/// Whether `text` has a length in it that only the cascade can work out: in a unit of the font, of
/// the line height, of the viewport or of a container.
pub(super) fn mentions_cascade_unit(text: &str) -> bool {
    has_foldable_bare_unit(text) || has_font_unit(text)
}

/// Whether `property` is a color's: what `getComputedStyle` answers as `rgb()`.
pub(super) fn is_color_property(property: &str) -> bool {
    !property.starts_with("--")
        && (property == "color"
            || (property.ends_with("-color") && property != "scrollbar-color")
            || matches!(property, "fill" | "stroke"))
}

/// Whether `property` carries CSS `<image>` values that may contain `light-dark(<image>, <image>)`.
fn is_image_property(property: &str) -> bool {
    matches!(
        property,
        "background-image"
            | "mask-image"
            | "border-image-source"
            | "list-style-image"
            | "content"
            | "cursor"
            | "shape-outside"
    )
}

/// ASCII case-insensitive check for `light-dark(` in a CSS value.
fn has_light_dark(value: &str) -> bool {
    value.contains('(') && value.to_ascii_lowercase().contains("light-dark(")
}

/// Resolves every `light-dark(<light>, <dark>)` occurrence inside an image-bearing property value
/// (including nested gradients, `url(...)`, or nested `light-dark()` calls) to its active branch.
fn resolve_light_dark_images(text: &str, dark: bool) -> Option<String> {
    if !has_light_dark(text) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut changed = false;
    while i < bytes.len() {
        let b = bytes[i];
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
        let at_word_start = i == 0
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && bytes[i - 1] != b'-'
                && bytes[i - 1] != b'_');
        if at_word_start
            && bytes.len().saturating_sub(i) >= 11
            && bytes[i..i + 11].eq_ignore_ascii_case(b"light-dark(")
        {
            let open = i + 10;
            if let Some(close) = find_matching_paren(bytes, open) {
                let inner = &text[open + 1..close];
                if let Some((light_branch, dark_branch)) = split_two_top_level_commas(inner) {
                    let chosen = if dark { dark_branch } else { light_branch }.trim();
                    let resolved = resolve_light_dark_images(chosen, dark);
                    out.push_str(resolved.as_deref().unwrap_or(chosen));
                    changed = true;
                    i = close + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    changed.then_some(out)
}

/// Finds the matching `)` for `bytes[open] == b'('`, respecting nested parentheses and quotes.
fn find_matching_paren(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == q {
                        break;
                    }
                    i += 1;
                }
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits `inner` at a single top-level comma into two non-empty branches.
fn split_two_top_level_commas(inner: &str) -> Option<(&str, &str)> {
    let bytes = inner.as_bytes();
    let mut depth = 0i32;
    let mut comma = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == q {
                        break;
                    }
                    i += 1;
                }
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            b',' if depth == 0 => {
                if comma.is_some() {
                    return None;
                }
                comma = Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    let at = comma?;
    let first = inner[..at].trim();
    let second = inner[at + 1..].trim();
    (!first.is_empty() && !second.is_empty()).then_some((first, second))
}

/// Splits a CSS value by top-level whitespace, keeping parenthesized functions and quotes intact.
fn split_top_level_words(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut depth = 0i32;
        while i < bytes.len() {
            match bytes[i] {
                q @ (b'"' | b'\'') => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == q {
                            break;
                        }
                        i += 1;
                    }
                }
                b'(' => depth += 1,
                b')' => depth = (depth - 1).max(0),
                b if b.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&text[start..i]);
    }
    out
}

/// Normalizes a two-color `scrollbar-color: <thumb> <track>` value.
fn normalize_scrollbar_color(value: &str, current: Option<&str>, dark: bool) -> Option<String> {
    if value.trim().eq_ignore_ascii_case("auto") {
        return None;
    }
    let parts = split_top_level_words(value);
    if parts.len() != 2 {
        return None;
    }
    let resolve = |part: &str| {
        if let Some(cur) = current
            && part.to_ascii_lowercase().contains("currentcolor")
        {
            color_text_with_current(part, cur, dark).or_else(|| {
                part.eq_ignore_ascii_case("currentcolor")
                    .then(|| cur.to_owned())
            })
        } else {
            color_text_with_scheme(part, dark)
        }
    };
    let thumb = resolve(parts[0])?;
    let track = resolve(parts[1])?;
    Some(format!("{thumb} {track}"))
}

/// Whether `light-dark()` resolves to its dark branch on an element with `style`.
pub(super) fn is_dark_scheme(style: &Style, env_dark: bool) -> bool {
    style
        .get("color-scheme")
        .is_some_and(|scheme| takes_dark(scheme, env_dark))
}

/// Whether the `color-scheme` value `scheme` comes to the dark one, where the user prefers it
/// when `env_dark`.
pub(crate) fn takes_dark(cs: &str, env_dark: bool) -> bool {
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
    if style.get("color-scheme").is_some_and(|scheme| {
        scheme
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("light"))
            && scheme
                .split_whitespace()
                .any(|word| word.eq_ignore_ascii_case("dark"))
    }) {
        *used_color_scheme = true;
    }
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
        if property == "scrollbar-color" {
            if has_light_dark(value) {
                *used_color_scheme = true;
            }
            if value.to_ascii_lowercase().contains("currentcolor") {
                with_current.push(property.clone());
                return;
            }
            if let Some(resolved) = normalize_scrollbar_color(value, None, dark) {
                *value = resolved;
            }
            return;
        }
        if is_image_property(property) {
            if has_light_dark(value) {
                *used_color_scheme = true;
                if let Some(resolved) = resolve_light_dark_images(value, dark) {
                    *value = resolved;
                }
            }
            return;
        }
        if is_color_property(property) {
            if has_light_dark(value) {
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
        if name == "scrollbar-color" {
            if let Some(value) = style.get_mut(name)
                && let Some(text) = normalize_scrollbar_color(value, Some(&current), dark)
            {
                *value = text;
            }
            continue;
        }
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

/// 同时覆盖 dvw、svh 等前缀及表达式内的多个单位。实际容器尺寸变化
/// 由布局反馈单独触发，缺少容器时 cqw/cqh 分别回退到视口宽高。
fn unit_axes(text: &str) -> Axes {
    let mut axes = Axes::default();
    let bytes = text.as_bytes();
    for (at, pair) in bytes.windows(2).enumerate() {
        let container = match pair[0].to_ascii_lowercase() {
            b'v' => false,
            b'q' if at > 0 && bytes[at - 1].eq_ignore_ascii_case(&b'c') => true,
            _ => continue,
        };
        match pair[1].to_ascii_lowercase() {
            b'w' if container => axes |= Axes::CQ_WIDTH,
            b'h' if container => axes |= Axes::CQ_HEIGHT,
            b'w' => axes |= Axes::WIDTH,
            b'h' => axes |= Axes::HEIGHT,
            b'i' | b'b' | b'm' => return Axes::BOTH,
            _ => {}
        }
    }
    axes
}

/// Whether `text` mentions a viewport-relative length unit (`vw`, `vh`, `vi`, `vb`, `vmin`, `vmax`).
pub(super) fn has_viewport_unit(text: &str) -> bool {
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
    used_viewport: &mut Axes,
) -> Option<f32> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if value.contains('(')
        || lower.ends_with("rem")
        || lower.ends_with("lh")
        || has_container_unit(value)
        || has_foldable_unit_suffix(&lower)
        || has_font_unit(value)
    {
        *used_viewport |= unit_axes(value);
        let amount = length_calc_with_metrics(value, metrics, env)?;
        return Some((amount.px + amount.percent / 100. * metrics.font_size).max(0.));
    }
    font_size_px(value, metrics.font_size)
}

/// A font size is computed to pixels, so what inherits it inherits the size and not `1.5em`
/// to apply again. Answers the size in pixels, the node's own or its parent's.
pub(super) fn compute_font_size(
    style: &mut Style,
    inherited: &Style,
    setting: &Setting<'_>,
    used_viewport: &mut Axes,
) -> f32 {
    let parent_size = inherited
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    if style.shares_inherited_with(inherited) {
        return parent_size;
    }
    let parent_lh = resolved_line_height(inherited, parent_size);
    let metrics = setting.metrics(parent_size, parent_lh);
    // The size of a font is not measured in the font: its units are the parent's.
    let own = style.get("font-size").and_then(|size| {
        let metrics = setting.measured_for(size, metrics, inherited);
        computed_font_size(size, metrics, setting.env, used_viewport)
    });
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

/// `font-weight` computed to its number (CSS Fonts 4 §2.2): `normal` is 400 and `bold` 700, a
/// number is held to `[1, 1000]`, and `bolder` and `lighter` step from the parent's weight, so
/// that what inherits them inherits the step taken and not the word to take it again.
pub(super) fn compute_font_weight(style: &mut Style, inherited: &Style) {
    if style.shares_inherited_with(inherited) {
        return;
    }
    let Some(text) = style.get("font-weight").map(|text| text.trim()) else {
        return;
    };
    let parent = || {
        inherited
            .get("font-weight")
            .and_then(|text| text.trim().parse::<f32>().ok())
            .unwrap_or(400.)
    };
    let weight = if let Ok(number) = text.parse::<f32>() {
        if (1. ..=1000.).contains(&number) {
            return;
        }
        number.clamp(1., 1000.)
    } else if text.eq_ignore_ascii_case("normal") {
        400.
    } else if text.eq_ignore_ascii_case("bold") {
        700.
    } else if text.eq_ignore_ascii_case("bolder") {
        match parent() {
            w if w < 350. => 400.,
            w if w < 550. => 700.,
            w => w.max(900.),
        }
    } else if text.eq_ignore_ascii_case("lighter") {
        match parent() {
            w if w < 100. => w,
            w if w < 550. => 100.,
            w if w < 750. => 400.,
            _ => 700.,
        }
    } else {
        return;
    };
    style.insert("font-weight".into(), super::syntax::decimal(weight));
}

/// `text-align` computed to a side where it says to do as the parent does (CSS Text 3 §6.1), and
/// what a header cell has by the user agent's sheet: the centre unless its parent has an alignment
/// (HTML §15.3.9).
pub(super) fn compute_text_align(style: &mut Style, inherited: &Style) {
    if style.shares_inherited_with(inherited) {
        return;
    }
    let is_header = match style.get("text-align").map(|text| text.trim()) {
        Some("-internal-center") => true,
        Some("match-parent" | "-webkit-match-parent") => false,
        _ => return,
    };
    let parent = inherited
        .get("text-align")
        .map_or("start", |text| text.trim());
    let is_rtl = (inherited.get("direction")).is_some_and(|direction| direction.trim() == "rtl");
    let side = match (parent, is_header) {
        ("start", true) => "center",
        ("start", false) => ["left", "right"][usize::from(is_rtl)],
        ("end", false) => ["right", "left"][usize::from(is_rtl)],
        _ => parent,
    };
    let side = side.to_owned();
    style.insert("text-align".into(), side);
}

/// Resolves the element's `line-height` to pixels for `lh` / `rlh` unit evaluation.
/// If `line-height` itself references `lh` / `rlh` / `cq*`, it resolves against the parent's
/// line height / query container and writes back the computed pixel value.
pub(super) fn compute_line_height(
    style: &mut Style,
    inherited: &Style,
    font_size: f32,
    setting: &Setting<'_>,
    used_viewport: &mut Axes,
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
    *used_viewport |= unit_axes(trimmed);
    let parent_font = inherited
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    let parent_lh = resolved_line_height(inherited, parent_font);
    let metrics = setting.measured_for(trimmed, setting.metrics(font_size, parent_lh), style);
    if let Some(factor) = super::calc::math_number(trimmed, metrics, setting.env) {
        let factor = factor.max(0.);
        style.insert("line-height".into(), super::syntax::decimal(factor));
        return factor * font_size;
    }
    let Some(amount) = length_calc_with_metrics(trimmed, metrics, setting.env) else {
        return font_size * 1.2;
    };
    let px = (amount.px + amount.percent / 100. * font_size).max(0.);
    if trimmed.contains('(') || has_foldable_bare_unit(trimmed) {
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
        || lower.ends_with("ex")
        || lower.ends_with("ch")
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

/// 模板记录变量替换和颜色处理后的普通属性。函数都保留，裸单位沿用
/// Folder::fold 的判断（mentions_cascade_unit 也覆盖测量字体的第二轮）。
pub(super) fn needs_own_math(style: &Style) -> bool {
    style
        .own()
        .values()
        .any(|value| value.contains('(') || mentions_cascade_unit(value))
}

/// A value that is a mathematical function is computed: what is all absolute folds into
/// pixels, what has a percentage in it keeps a `calc()` for the drawer to resolve against its
/// basis. Bare `lh` / `rlh`, container-query (`cq*`) and viewport lengths, and those in a unit of
/// the font, are resolved to computed pixels here as well.
pub(super) fn compute_math(
    style: &mut Style,
    inherited: &Style,
    scan_own: bool,
    metrics: Metrics,
    setting: &Setting<'_>,
    memo: &mut Memo,
    used_viewport: &mut Axes,
) {
    let own_inherited = !style.shares_inherited_with(inherited) && style.has_inherited();
    if !scan_own && !own_inherited {
        return;
    }
    let env = setting.env;
    let key = [
        metrics.font_size.to_bits(),
        metrics.root_font_size.to_bits(),
        metrics.line_height.to_bits(),
        metrics.root_line_height.to_bits(),
        metrics.container_width.map_or(u32::MAX, f32::to_bits),
        metrics.container_height.map_or(u32::MAX, f32::to_bits),
        env.width.to_bits(),
        env.height.to_bits(),
        metrics.viewport_gutter[0].to_bits(),
        metrics.viewport_gutter[1].to_bits(),
        u32::from(metrics.root_vertical),
    ];
    let mut font_units = false;
    let mut folder = Folder {
        metrics,
        env,
        used_viewport,
    };
    let mut fold = |property: &str, value: &str| {
        if has_font_unit(value) {
            font_units = true;
            None
        } else {
            folder.fold(property, value, Some((memo, key)))
        }
    };
    if scan_own {
        style.update_own_values(&mut fold);
    }
    if own_inherited {
        for (property, value) in style.inherited_iter_mut() {
            if let Some(text) = fold(property, value) {
                *value = text;
            }
        }
    }
    if !font_units {
        return;
    }
    // Few values are written in the font's units, and only they need it measured.
    folder.metrics = setting.measured(metrics, style);
    if scan_own {
        style.update_own_values(|property, value| {
            if !has_font_unit(value) {
                return None;
            }
            folder
                .of_font_size(value)
                .filter(|_| !property.starts_with("--"))
                .or_else(|| folder.fold(property, value, None))
        });
    }
    if own_inherited {
        for (property, value) in style.inherited_iter_mut() {
            if has_font_unit(value)
                && let Some(text) = folder.fold(property, value, None)
            {
                *value = text;
            }
        }
    }
}

/// Computes the lengths in the values of one element.
struct Folder<'a> {
    metrics: Metrics,
    env: &'a Environment,
    used_viewport: &'a mut Axes,
}

impl Folder<'_> {
    /// Folds what is math in `value`, remembering in the memo, if there is one for it, what its
    /// text comes to with the metrics that are the key.
    fn fold(
        &mut self,
        property: &str,
        value: &str,
        memo: Option<(&mut Memo, MathKey)>,
    ) -> Option<String> {
        if value.contains('(') {
            self.note_viewport(value);
            // 相同的 calc 在尺寸和外边距中可得到不同结果，缓存必须区分取值范围。
            let non_negative =
                !property.starts_with("--") && super::grammar::is_non_negative(property);
            let Some((memo, key)) = memo.filter(|_| !has_sibling_fn(value)) else {
                return self.folded(property, value, non_negative);
            };
            let by_metrics = memo.math.entry((key, non_negative)).or_default();
            if let Some(cached) = by_metrics.get(value) {
                return cached
                    .as_ref()
                    .filter(|text| text.as_str() != value)
                    .cloned();
            }
            let computed = self.folded(property, value, non_negative);
            if memo.math_entries < MAX_MEMO_MATH {
                by_metrics.insert(value.to_owned(), computed.clone());
                memo.math_entries += 1;
            }
            computed
        } else if !property.starts_with("--")
            && mentions_cascade_unit(value)
            // What is in a string is not a length.
            && !value.contains(['"', '\''])
        {
            self.note_viewport(value);
            self.folded_words(value)
        } else {
            None
        }
    }

    /// A `value` that is one length in a unit of the element's own font, in `em`: it is as many
    /// of the font's size at any size, and so follows a `font-size` that an animation moves.
    fn of_font_size(&self, value: &str) -> Option<String> {
        let word = value.trim();
        let unit = word.trim_start_matches(|c: char| c.is_ascii_digit() || "+-.".contains(c));
        let own = ["ex", "ch", "cap", "ic"]
            .iter()
            .any(|own| unit.eq_ignore_ascii_case(own));
        if !own || self.metrics.font_size <= 0. {
            return None;
        }
        let length = length_calc_with_metrics(word, self.metrics, self.env)?;
        Some(format!("{}em", length.px / self.metrics.font_size))
    }

    fn note_viewport(&mut self, value: &str) {
        *self.used_viewport |= unit_axes(value);
    }

    /// The text of a `value` with a function in it, if there is math in it to fold.
    fn folded(&self, property: &str, value: &str, non_negative: bool) -> Option<String> {
        let (metrics, env) = (self.metrics, self.env);
        if super::calc_size::has_calc_size(value) {
            return super::calc_size::compute(property, value, metrics, env);
        }
        if let Some(folded) = math_text_with_metrics(value, metrics, env) {
            let text = match folded.as_str() {
                "NaN" => "0".to_owned(),
                "infinity" => "33554400".to_owned(),
                "-infinity" => "-33554400".to_owned(),
                _ => folded,
            };
            return Some(clamp_math(text, non_negative));
        }
        if property.starts_with("--") {
            return None;
        }
        let folded = fold_embedded_math(value, metrics, env, non_negative);
        let rest = folded.as_deref().unwrap_or(value);
        self.with_pixels(rest).or(folded)
    }

    /// `text` with every length in it that only the cascade can work out in pixels: what is left of
    /// a function that has a percentage in it, `min(65ch, 100%)`, is the drawer's to resolve.
    fn with_pixels(&self, text: &str) -> Option<String> {
        if !mentions_cascade_unit(text) {
            return None;
        }
        let bytes = text.as_bytes();
        let is_word =
            |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') || b >= 128;
        let mut out = String::with_capacity(text.len());
        let (mut at, mut copied) = (0, 0);
        while at < bytes.len() {
            let start = at;
            match bytes[at] {
                quote @ (b'"' | b'\'') => {
                    at += 1;
                    while at < bytes.len() && bytes[at] != quote {
                        at += if bytes[at] == b'\\' { 2 } else { 1 };
                    }
                    at += 1;
                }
                b if is_word(b) || matches!(b, b'#' | b'+') => {
                    at += 1;
                    while at < bytes.len() && is_word(bytes[at]) {
                        at += 1;
                    }
                    let word = &text[start..at];
                    if word.eq_ignore_ascii_case("url") && bytes.get(at) == Some(&b'(') {
                        at += text[at..].find(')').unwrap_or(text.len() - at);
                    } else if has_foldable_unit_suffix(&word.to_ascii_lowercase())
                        && let Some(length) = length_calc_with_metrics(word, self.metrics, self.env)
                    {
                        out.push_str(&text[copied..start]);
                        out.push_str(&format_px(length.px));
                        copied = at;
                    }
                }
                _ => at += 1,
            }
        }
        (copied > 0).then(|| {
            out.push_str(&text[copied..]);
            out
        })
    }

    /// The text of a `value` of bare words, if a length in it is one to fold.
    fn folded_words(&self, value: &str) -> Option<String> {
        let mut changed = false;
        let words: Vec<String> = value
            .split_whitespace()
            .map(|word| {
                let bare = word.trim_end_matches(',');
                let lower = bare.to_ascii_lowercase();
                if has_foldable_unit_suffix(&lower)
                    && let Some(calc) = length_calc_with_metrics(bare, self.metrics, self.env)
                    && calc.percent == 0.
                {
                    changed = true;
                    return format!("{}{}", format_px(calc.px), &word[bare.len()..]);
                }
                word.to_owned()
            })
            .collect();
        changed.then(|| words.join(" "))
    }
}

/// 百分比与长度的混合值需要布局基准，不能只截断其中的负项。
fn clamp_math(text: String, non_negative: bool) -> String {
    if non_negative && let Some(positive) = text.strip_prefix('-') {
        let unit = positive.trim_start_matches(|character: char| {
            character.is_ascii_digit() || matches!(character, '.' | 'e' | '+' | '-')
        });
        return format!("0{unit}");
    }
    text
}

/// Folds math functions embedded inside multi-token lists or outer non-math functions (such as
/// `grid-template-columns: calc(6px + 8%) calc(12px + 12%) 34px` or `transform: rotate(min(90deg))`).
/// Returns `Some(rewritten)` only when at least one inner math function was folded.
fn fold_embedded_math(
    text: &str,
    metrics: Metrics,
    env: &Environment,
    non_negative: bool,
) -> Option<String> {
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
                        out.push_str(&clamp_math(folded, non_negative));
                        changed = true;
                        i = j;
                        continue;
                    }
                    // Not a math function itself (e.g. `rotate(...)`, `minmax(...)`, `repeat(...)`):
                    // recurse inside its argument list.
                    let inner = &text[open + 1..j - 1];
                    let clamp_arguments = non_negative
                        && matches!(fn_name, "minmax" | "fit-content" | "repeat" | "stretch");
                    if inner.contains('(')
                        && let Some(inner_folded) =
                            fold_embedded_math(inner, metrics, env, clamp_arguments)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::sheet::takes;

    #[test]
    fn math_detaches_shared_properties_only_for_changed_values() {
        let setting = Setting {
            env: &Environment {
                width: 800.,
                ..Environment::default()
            },
            fonts: &SharedFontTable::default(),
            root: None,
            root_sizes: (16., 20.),
            container: (None, None),
            root_vertical: false,
            viewport_gutter: [0.; 2],
            sibling_pos: (1, 1),
        };
        let mut memo = Memo::default();
        let mut resolve = |style: &mut Style| {
            let mut axes = Axes::default();
            compute_math(
                style,
                &Style::new(),
                true,
                setting.metrics(16., 20.),
                &setting,
                &mut memo,
                &mut axes,
            );
            axes
        };
        let mut base = Style::new();
        base.insert("display".into(), "block".into());
        base.insert("left".into(), "8px".into());
        base.share_own();
        let mut unchanged = base.clone();
        resolve(&mut unchanged);
        assert!(std::ptr::eq(base.own(), unchanged.own()));

        base.insert("top".into(), "2ch".into());
        base.share_own();
        let mut font_only = base.clone();
        resolve(&mut font_only);
        assert!(font_only.own()["top"].ends_with("em"));
        assert_eq!(base.own()["top"], "2ch");

        base.insert("left".into(), "calc(10vw + 1px)".into());
        base.share_own();
        let before = base.content_hash();
        for _ in 0..2 {
            let mut changed = base.clone();
            assert_eq!(resolve(&mut changed), Axes::WIDTH);
            assert_eq!(changed.own()["left"], "81px");
            assert!(changed.own()["top"].ends_with("em"));
            assert_ne!(changed.content_hash(), before);
            assert_eq!(base.own()["left"], "calc(10vw + 1px)");
            assert_eq!(base.own()["top"], "2ch");
        }
    }

    #[test]
    fn scrollbar_color_grammar_accepts_auto_and_pair() {
        assert!(takes("scrollbar-color", "auto"));
        assert!(takes("scrollbar-color", "red blue"));
        assert!(takes("scrollbar-color", "#888 #222"));
        assert!(takes(
            "scrollbar-color",
            "rgb(10, 20, 30) rgba(0, 0, 0, 0.2)"
        ));
        assert!(!takes("scrollbar-color", "red"));
        assert!(!takes("scrollbar-color", "red green blue"));
    }

    #[test]
    fn scrollbar_color_normalizes_colors_and_light_dark() {
        let mut style = Style::new();
        style.insert("color-scheme".into(), "dark".into());
        style.insert("color".into(), "rgb(10, 20, 30)".into());
        style.insert(
            "scrollbar-color".into(),
            "light-dark(#444, #aaa) currentcolor".into(),
        );
        let inherited = Style::new();
        let mut memo = Memo::default();
        let mut used_scheme = false;
        normalize_colors(&mut style, &inherited, false, &mut memo, &mut used_scheme);
        assert!(used_scheme);
        assert_eq!(
            style.get("scrollbar-color").map(String::as_str),
            Some("rgb(170, 170, 170) rgb(10, 20, 30)")
        );
    }

    #[test]
    fn light_dark_image_resolves_for_light_and_dark_schemes() {
        assert!(takes(
            "background-image",
            "light-dark(url(light.png), url(dark.png))"
        ));
        assert!(takes(
            "background-image",
            "light-dark(linear-gradient(white, gray), linear-gradient(black, navy))"
        ));
        assert!(takes(
            "mask-image",
            "light-dark(url(a.svg), linear-gradient(black, transparent))"
        ));

        let expr = "light-dark(linear-gradient(to right, #fff, #eee), linear-gradient(to right, #111, #222))";
        let mut light = Style::new();
        light.insert("color-scheme".into(), "light".into());
        light.insert("background-image".into(), expr.into());
        let mut dark = Style::new();
        dark.insert("color-scheme".into(), "dark".into());
        dark.insert("background-image".into(), expr.into());
        let inherited = Style::new();
        let mut memo = Memo::default();
        let mut used = false;
        normalize_colors(&mut light, &inherited, false, &mut memo, &mut used);
        assert!(used);
        assert_eq!(
            light.get("background-image").map(String::as_str),
            Some("linear-gradient(to right, #fff, #eee)")
        );
        used = false;
        normalize_colors(&mut dark, &inherited, false, &mut memo, &mut used);
        assert!(used);
        assert_eq!(
            dark.get("background-image").map(String::as_str),
            Some("linear-gradient(to right, #111, #222)")
        );

        // `light dark` follows environment `env_dark`.
        let mut auto = Style::new();
        auto.insert("color-scheme".into(), "light dark".into());
        auto.insert(
            "background-image".into(),
            "light-dark(url(\"light,1.png\"), url(\"dark,2.png\"))".into(),
        );
        normalize_colors(&mut auto, &inherited, true, &mut memo, &mut used);
        assert_eq!(
            auto.get("background-image").map(String::as_str),
            Some("url(\"dark,2.png\")")
        );
    }
}
