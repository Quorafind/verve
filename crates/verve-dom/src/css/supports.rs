//! `@supports` and `CSS.supports()` condition evaluation (CSS Conditional Rules Level 3/4).

use super::color;
use super::logical::{WritingMode, maybe_logical, physical};
use super::selector::SelectorList;
use super::shorthand::expansion;
use super::values::{initial_value, is_inherited};

/// Evaluates a `@supports` condition string such as `(display: grid) and (not (foo: bar))`.
pub(crate) fn evaluate(condition: &str) -> bool {
    let mut parser = Parser::new(condition.trim());
    let Some(result) = parser.condition() else {
        return false;
    };
    parser.skip_space();
    parser.done() && result
}

/// What the `supports()` of an `@import` or an `if()` holds: a condition, or a declaration
/// without the parentheses it has in one.
pub(crate) fn evaluate_bare(condition: &str) -> bool {
    evaluate(condition) || evaluate(&format!("({condition})"))
}

/// Evaluates whether a single `(property: value)` declaration is supported by this engine.
pub(crate) fn declaration_supported(property: &str, value: &str) -> bool {
    let prop = property.trim();
    if prop.is_empty() {
        return false;
    }
    let Some((val, _)) = super::split_important(value) else {
        return false;
    };
    if !balanced_delimiters(val) {
        return false;
    }
    if !super::variables::substitutions_parse(val) {
        return false;
    }
    if prop.starts_with("--") {
        return prop.len() > 2;
    }
    if val.is_empty() {
        return false;
    }
    let lower_prop = prop.to_ascii_lowercase();
    let canonical = super::aliases::unaliased(&lower_prop);
    if !is_known_property(canonical) {
        return false;
    }
    let lower_val = val.to_ascii_lowercase();
    if matches!(
        lower_val.as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer"
    ) || lower_val.contains("var(")
    {
        return true;
    }
    if canonical == "grid-template-areas" {
        return super::serialize::grid_template_areas(val).is_some();
    }
    // The prefixed property takes the operators it always had, by their old names.
    let grammar = super::aliases::grammar_name(&lower_prop);
    if grammar != canonical {
        return grammar_allows(grammar, &lower_val);
    }
    value_supported(canonical, &lower_val)
}

/// The formats of font file that load (`font-format()`, CSS Conditional 5 §2.1).
const FONT_FORMATS: &[&str] = &["collection", "opentype", "truetype", "woff", "woff2"];

/// What of a font file text is drawn with on every platform (`font-tech()`).
const FONT_TECHS: &[&str] = &["color-colrv0", "features-opentype", "variations"];

/// The at-rules a sheet's rules are read from (`at-rule()`).
const AT_RULES: &[&str] = &[
    "container",
    "counter-style",
    "font-face",
    "font-feature-values",
    "import",
    "keyframes",
    "layer",
    "media",
    "namespace",
    "page",
    "property",
    "scope",
    "starting-style",
    "supports",
];

/// 返回引擎属性表中的静态名称。性能跟踪只记录表内名称，避免写入网页自定义标识。
pub fn property_label(name: &str) -> Option<&'static str> {
    let name = super::aliases::unaliased(name);
    super::grammar::property_names()
        .chain(KNOWN_PROPERTIES.iter().copied())
        .find(|&item| item == name)
}

/// Every longhand there is a computed value of, in the order `getComputedStyle` lists them
/// (CSSOM §7.2): the same ones whatever sets them.
pub(crate) fn longhands() -> &'static [&'static str] {
    static NAMES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = super::grammar::property_names()
            .chain(KNOWN_PROPERTIES.iter().copied())
            .filter(|name| {
                *name != "all"
                    // A grammar alone is no support: what is checked but not drawn or laid out
                    // has no computed value either.
                    && is_known_property(name)
                    && *name == super::aliases::unaliased(name)
                    && expansion(name).is_none()
                    && !crate::cssom::shorthand::is_cssom_shorthand(name)
                    && physical(name, "", false, WritingMode::HorizontalTb).is_none_or(|mapped| {
                        matches!(mapped.as_slice(), [(name, _)] if expansion(name).is_none()
                            && !crate::cssom::shorthand::is_cssom_shorthand(name))
                    })
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    })
}

pub(crate) fn logical_longhands() -> impl Iterator<Item = &'static str> {
    longhands()
        .iter()
        .copied()
        .filter(|name| physical(name, "", false, WritingMode::HorizontalTb).is_some())
}

const KNOWN_PROPERTIES: &[&str] = &[
    "all",
    "display",
    "position",
    "anchor-name",
    "position-anchor",
    "position-area",
    "top",
    "right",
    "bottom",
    "left",
    "z-index",
    "float",
    "clear",
    "margin-trim",
    "width",
    "height",
    "min-width",
    "max-width",
    "min-height",
    "max-height",
    "aspect-ratio",
    "box-sizing",
    "box-shadow",
    "opacity",
    "overflow",
    "overflow-x",
    "overflow-y",
    "overscroll-behavior",
    "overscroll-behavior-x",
    "overscroll-behavior-y",
    "clip",
    "clip-path",
    "filter",
    "backdrop-filter",
    "mix-blend-mode",
    "border-image",
    "border-image-source",
    "border-image-slice",
    "border-image-width",
    "border-image-outset",
    "border-image-repeat",
    "isolation",
    "contain",
    "container",
    "container-type",
    "container-name",
    "animation-timeline",
    "scroll-timeline",
    "scroll-timeline-name",
    "scroll-timeline-axis",
    "view-timeline",
    "animation-range",
    "content",
    "counter-reset",
    "counter-increment",
    "counter-set",
    "transform",
    "transform-origin",
    "transform-box",
    "translate",
    "rotate",
    "scale",
    "will-change",
    "order",
    "flex-basis",
    "flex-direction",
    "flex-grow",
    "flex-shrink",
    "flex-wrap",
    "align-content",
    "align-items",
    "align-self",
    "justify-content",
    "justify-items",
    "justify-self",
    "row-gap",
    "column-gap",
    "grid-template-columns",
    "grid-template-rows",
    "grid-template-areas",
    "grid-auto-columns",
    "grid-auto-rows",
    "grid-auto-flow",
    "grid-column",
    "grid-column-start",
    "grid-column-end",
    "grid-row",
    "grid-row-start",
    "grid-row-end",
    "grid-area",
    "object-fit",
    "object-position",
    "outline-width",
    "outline-style",
    "outline-color",
    "outline-offset",
    "resize",
    "table-layout",
    "vertical-align",
    "unicode-bidi",
    "writing-mode",
    "columns",
    "column-count",
    "column-width",
    "column-rule",
    "column-rule-width",
    "column-rule-style",
    "column-rule-color",
    "column-span",
    "column-fill",
    "break-inside",
    "text-decoration",
    "text-decoration-line",
    "text-decoration-style",
    "text-decoration-color",
    "text-decoration-thickness",
    "text-underline-offset",
    "text-overflow",
    "hyphens",
    "-webkit-hyphens",
    "appearance",
    "accent-color",
    "touch-action",
    "scrollbar-width",
    "scrollbar-color",
    "scrollbar-gutter",
    "scroll-behavior",
    "scroll-snap-type",
    "scroll-snap-align",
    "scroll-margin-top",
    "scroll-margin-right",
    "scroll-margin-bottom",
    "scroll-margin-left",
    "scroll-padding-top",
    "scroll-padding-right",
    "scroll-padding-bottom",
    "scroll-padding-left",
    "background-attachment",
    "background-blend-mode",
    "mask-image",
    "mask-size",
    "mask-position",
    "mask-repeat",
    "mask-origin",
    "mask-clip",
    "mask-composite",
    "mask-mode",
    "mask-type",
    "transition-property",
    "transition-duration",
    "transition-delay",
    "transition-timing-function",
    "transition-behavior",
    "animation-name",
    "animation-duration",
    "animation-delay",
    "animation-timing-function",
    "animation-iteration-count",
    "animation-direction",
    "animation-fill-mode",
    "animation-play-state",
    "-webkit-box-orient",
    "-webkit-line-clamp",
    "line-clamp",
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
    "border-block-start-color",
    "border-block-end-color",
    "border-inline-start-color",
    "border-inline-end-color",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
];

/// Whether the engine knows `prop`, a lower-case CSS property name: it has an initial value, is
/// inherited, is a shorthand or a logical property, or is on the list. A `-webkit-` alias is
/// known as the property it stands for.
pub(crate) fn is_known_property(prop: &str) -> bool {
    let prop = super::aliases::unaliased(prop);
    if is_inherited(prop)
        || initial_value(prop, None).is_some()
        || expansion(prop).is_some()
        || maybe_logical(prop)
    {
        return true;
    }
    KNOWN_PROPERTIES.contains(&prop)
}

fn value_supported(prop: &str, val: &str) -> bool {
    if val.contains("anchor-size(") || val.contains("view(") {
        return false;
    }
    if let Some(checked) = super::color_value::checked(prop, val) {
        return checked.is_some();
    }
    match prop {
        "display" => {
            !val.split_whitespace()
                .any(|w| matches!(w, "grid-lanes" | "inline-grid-lanes"))
                && grammar_allows(prop, val)
        }
        "position" => matches!(val, "static" | "relative" | "absolute" | "fixed" | "sticky"),
        "box-sizing" => matches!(val, "content-box" | "border-box"),
        "overflow" | "overflow-x" | "overflow-y" => val.split_whitespace().all(|w| {
            matches!(
                w,
                "visible" | "hidden" | "clip" | "scroll" | "auto" | "overlay"
            )
        }),
        // Grids this engine does not lay out are not supported, whatever the grammar says.
        "grid-template-columns" | "grid-template-rows"
            if val.split_whitespace().any(|w| w == "masonry") =>
        {
            false
        }
        "mix-blend-mode" | "background-blend-mode" => {
            valid_blend_modes(val) && grammar_allows(prop, val)
        }
        "container-type" => {
            matches!(val, "normal" | "size" | "inline-size") && grammar_allows(prop, val)
        }
        "background-clip" => {
            val.split(',').all(|part| {
                matches!(
                    part.trim(),
                    "border-box" | "padding-box" | "content-box" | "text"
                )
            }) && grammar_allows(prop, val)
        }
        "opacity" => valid_opacity(val) && grammar_allows(prop, val),
        "z-index" => valid_z_index(val) && grammar_allows(prop, val),
        "accent-color" | "caret-color" => {
            (val == "auto" || color::color(val).is_some()) && grammar_allows(prop, val)
        }
        "color"
        | "background-color"
        | "border-top-color"
        | "border-right-color"
        | "border-bottom-color"
        | "border-left-color"
        | "outline-color"
        | "text-decoration-color"
        | "column-rule-color" => color::color(val).is_some() && grammar_allows(prop, val),
        // A value its property's grammar does not take is not supported either.
        _ => grammar_allows(prop, val),
    }
}

/// Whether the grammar of `prop` takes `val`, or has no say on it.
fn grammar_allows(prop: &str, val: &str) -> bool {
    super::grammar::checked(prop, val) != Some(false)
}

fn valid_blend_modes(val: &str) -> bool {
    val.split(',').all(|part| {
        matches!(
            part.trim(),
            "normal"
                | "multiply"
                | "screen"
                | "overlay"
                | "darken"
                | "lighten"
                | "color-dodge"
                | "color-burn"
                | "hard-light"
                | "soft-light"
                | "difference"
                | "exclusion"
                | "hue"
                | "saturation"
                | "color"
                | "luminosity"
        )
    })
}

fn starts_math_fn(val: &str) -> bool {
    val.starts_with("calc(")
        || val.starts_with("min(")
        || val.starts_with("max(")
        || val.starts_with("clamp(")
}

fn valid_opacity(val: &str) -> bool {
    if starts_math_fn(val) {
        return true;
    }
    let num = val.strip_suffix('%').unwrap_or(val);
    num.parse::<f32>().is_ok_and(f32::is_finite)
}

fn valid_z_index(val: &str) -> bool {
    val == "auto" || starts_math_fn(val) || val.parse::<i32>().is_ok()
}

fn balanced_delimiters(text: &str) -> bool {
    let mut stack: Vec<u8> = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => stack.push(b')'),
            (None, '[') => stack.push(b']'),
            (None, '{') => stack.push(b'}'),
            (None, ')' | ']' | '}') if stack.pop() != Some(c as u8) => return false,
            _ => {}
        }
    }
    quote.is_none() && stack.is_empty()
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            at: 0,
            depth: 0,
        }
    }

    fn done(&self) -> bool {
        self.at >= self.text.len()
    }

    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn skip_space(&mut self) {
        let rest = self.rest();
        let trimmed = rest.trim_start();
        self.at += rest.len() - trimmed.len();
    }

    fn consume_keyword(&mut self, kw: &str) -> bool {
        self.skip_space();
        let rest = self.rest();
        if rest.len() < kw.len() || !rest[..kw.len()].eq_ignore_ascii_case(kw) {
            return false;
        }
        let next = rest[kw.len()..].chars().next();
        if next.is_none_or(|c| c.is_whitespace() || c == '(') {
            self.at += kw.len();
            true
        } else {
            false
        }
    }

    fn condition(&mut self) -> Option<bool> {
        if self.depth >= 32 {
            return None;
        }
        self.depth += 1;
        let out = self.condition_inner();
        self.depth -= 1;
        out
    }

    fn condition_inner(&mut self) -> Option<bool> {
        self.skip_space();
        if self.consume_keyword("not") {
            return self.in_parens().map(|v| !v);
        }
        let mut acc = self.in_parens()?;
        let mut mode: Option<&str> = None;
        loop {
            self.skip_space();
            if self.done() {
                break;
            }
            let op = if self.consume_keyword("and") {
                "and"
            } else if self.consume_keyword("or") {
                "or"
            } else {
                return None;
            };
            if let Some(prev) = mode
                && prev != op
            {
                // Mixing `and` and `or` at the same level is invalid in CSS Conditional Rules.
                return None;
            }
            mode = Some(op);
            let rhs = self.in_parens()?;
            acc = if op == "and" { acc && rhs } else { acc || rhs };
        }
        Some(acc)
    }

    fn in_parens(&mut self) -> Option<bool> {
        self.skip_space();
        let rest = self.rest();
        if rest.starts_with('(') {
            let inner = self.take_parens()?;
            return Some(eval_group(inner, self.depth));
        }
        // Function syntax: `selector(...)`, `font-tech(...)`, etc.
        let open = rest.find('(')?;
        let fn_name = rest[..open].trim();
        if fn_name.is_empty()
            || !fn_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return None;
        }
        self.at += open;
        let inner = self.take_parens()?;
        let inner = inner.trim();
        let word = inner.to_ascii_lowercase();
        Some(match fn_name.to_ascii_lowercase().as_str() {
            "selector" => SelectorList::supported(inner),
            "font-format" => FONT_FORMATS.contains(&word.as_str()),
            "font-tech" => FONT_TECHS.contains(&word.as_str()),
            "at-rule" => word
                .strip_prefix('@')
                .is_some_and(|name| AT_RULES.contains(&name)),
            _ => false,
        })
    }

    fn take_parens(&mut self) -> Option<&'a str> {
        let rest = self.rest();
        if !rest.starts_with('(') {
            return None;
        }
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for (offset, c) in rest.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match (quote, c) {
                (_, '\\') => escaped = true,
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '(') => depth += 1,
                (None, ')') => {
                    depth -= 1;
                    if depth == 0 {
                        let inner = &rest[1..offset];
                        self.at += offset + 1;
                        return Some(inner);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

fn eval_group(inner: &str, depth: usize) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Nested condition: `(not ...)`, `((...) and (...))`, `(selector(...))`.
    let looks_like_condition = trimmed.starts_with('(')
        || trimmed
            .get(..3)
            .is_some_and(|p| p.eq_ignore_ascii_case("not"))
            && trimmed
                .as_bytes()
                .get(3)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
        || top_level_colon(trimmed).is_none();
    if looks_like_condition {
        let mut sub = Parser {
            text: trimmed,
            at: 0,
            depth,
        };
        if let Some(v) = sub.condition() {
            sub.skip_space();
            if sub.done() {
                return v;
            }
        }
        return false;
    }
    let Some(colon) = top_level_colon(trimmed) else {
        return false;
    };
    declaration_supported(&trimmed[..colon], &trimmed[colon + 1..])
}

fn top_level_colon(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = depth.saturating_sub(1),
            (None, ':') if depth == 0 => return Some(at),
            _ => {}
        }
    }
    None
}
