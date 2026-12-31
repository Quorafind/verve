//! Property values checked against the grammars the CSS specifications give them.
//!
//! A grammar is written in the specifications' value definition syntax (CSS Values 4 § 2):
//! `auto | <length-percentage [0,∞]>`, `<'margin-top'>{1,4}`, `[ a || b ] && c`, `<time>#`.
//! [`checked`] tokenizes a value into component values and asks whether the property's grammar
//! takes all of them, the way a browser drops a declaration it cannot parse.
//!
//! It is lenient where it cannot be sure: a value with `var()`, `env()` or `attr()` in it waits
//! for computed-value time; a CSS-wide keyword is always taken; a mathematical function whose
//! type cannot be worked out here passes for any numeric type; and a property with no grammar in
//! [`PROPERTIES`] takes anything.

use std::sync::OnceLock;

use super::calc::{Metrics, math_text_with_vars};
use super::media::Environment;

mod components;
mod definition;
mod painting;
mod productions;
mod svg_path;
use components::{Token, tokens};
use definition::{Node, parse_grammar};
use productions::{PRODUCTIONS, PROPERTIES};

// ─── Matching ───────────────────────────────────────────────────────────────────────────────

/// What a mathematical function comes to, as far as types go.
#[derive(Clone, Copy, PartialEq)]
enum MathType {
    Number,
    Length,
    Percent,
    LengthPercent,
    Angle,
    Time,
    /// Not worked out here (a container unit, an anchor): taken for any numeric type.
    Unknown,
    /// No value at all (a `calc-mix()` of nothing, or of values of two types): no type takes it.
    Invalid,
}

const MATH_FUNCTIONS: &[&str] = &[
    "calc",
    "min",
    "max",
    "clamp",
    "round",
    "mod",
    "rem",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "atan2",
    "pow",
    "sqrt",
    "hypot",
    "log",
    "exp",
    "abs",
    "sign",
    "anchor",
    "anchor-size",
    "calc-size",
    "calc-mix",
    "progress",
    "random",
    "sibling-index",
    "sibling-count",
];

fn math_type(name: &str, text: &str) -> Option<MathType> {
    if !MATH_FUNCTIONS.contains(&name) {
        return None;
    }
    if name == "calc-size" {
        return Some(MathType::Invalid);
    }
    if name == "calc-mix" {
        return Some(calc_mix_type(text).unwrap_or(MathType::Invalid));
    }
    if !matches!(
        name,
        "calc"
            | "min"
            | "max"
            | "clamp"
            | "round"
            | "mod"
            | "rem"
            | "abs"
            | "sign"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "atan2"
            | "pow"
            | "sqrt"
            | "hypot"
            | "log"
            | "exp"
            | "progress"
    ) {
        return Some(MathType::Unknown);
    }
    let Some(out) = math_text_with_vars(
        text,
        Metrics::from_fonts(16., 16.),
        &Environment::default(),
        &[],
    ) else {
        return Some(fallback_math_type(name, text));
    };
    let out = out.trim();
    if out.contains('(') {
        // Kept as a function: a percentage of what layout has not said, or a unit the
        // reader leaves alone.
        return Some(if out.contains('%') || out.contains("px") {
            MathType::LengthPercent
        } else {
            MathType::Unknown
        });
    }
    Some(if out.ends_with("px") {
        // A sum of percentages that comes to nothing is written `0px`, and is still a
        // percentage.
        if text.contains('%') && !has_length_unit(text) {
            MathType::Percent
        } else {
            MathType::Length
        }
    } else if out.ends_with('%') {
        MathType::Percent
    } else if out.ends_with("deg") {
        MathType::Angle
    } else if out.ends_with('s') {
        MathType::Time
    } else {
        MathType::Number
    })
}

/// Fallback type inference when static evaluation of a math function returns `None`:
/// rejects syntax/type errors (`sin()`, `min(1px, 0)`, `asin(90px)`, `round(0px)`) as
/// [`MathType::Invalid`] while still permitting valid expressions that depend on runtime
/// layout/context (`%` inside `min`/`max`/`clamp`/`round`/`mod`/`rem`/`hypot`/`abs`/`sign`/
/// `progress`, container units, `anchor()`, `sibling-index()`, `random()`).
fn fallback_math_type(name: &str, text: &str) -> MathType {
    let lower = text.trim().to_ascii_lowercase();
    let Some(open) = lower.find('(') else {
        return MathType::Invalid;
    };
    let Some(inner) = lower.get(open + 1..).and_then(|s| s.strip_suffix(')')) else {
        return MathType::Invalid;
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return MathType::Invalid;
    }
    if inner.contains("calc-size(") {
        return MathType::Invalid;
    }
    // Runtime-only operands that `calc.rs` cannot evaluate at parse time.
    const RUNTIME_MARKERS: &[&str] = &[
        "sibling-index(",
        "sibling-count(",
        "anchor(",
        "anchor-size(",
        "random(",
        "var(",
        "env(",
        "attr(",
    ];
    if RUNTIME_MARKERS.iter().any(|m| inner.contains(m)) {
        return MathType::Unknown;
    }
    // Check whether percentages can legitimately prevent static evaluation in comparison/step/
    // sign/progress functions, and verify that replacing `%` with `px` makes the expression parse
    // and type-check cleanly.
    if inner.contains('%')
        && matches!(
            name,
            "calc"
                | "min"
                | "max"
                | "clamp"
                | "round"
                | "mod"
                | "rem"
                | "abs"
                | "sign"
                | "hypot"
                | "progress"
                | "atan2"
        )
    {
        // `atan2(90px, 100%)` is invalid per CSS Values 4 (percentages cannot be resolved in atan2
        // against lengths unless both are percentages, handled statically).
        if name == "atan2" {
            return MathType::Invalid;
        }
        let substituted = lower.replace('%', "px");
        if let Some(out) = math_text_with_vars(
            &substituted,
            Metrics::from_fonts(16., 16.),
            &Environment::default(),
            &[],
        ) {
            let out = out.trim();
            if out.ends_with("px") {
                return MathType::LengthPercent;
            }
            if out.ends_with("deg") {
                return MathType::Angle;
            }
            if out.ends_with('s') {
                return MathType::Time;
            }
            return MathType::Number;
        }
    }
    MathType::Invalid
}

/// The type of `calc-mix( [ <value> <percentage [0,100]>? ]# )`: values that are all of
/// one type (a length and a percentage come to a length-percentage).
fn calc_mix_type(text: &str) -> Option<MathType> {
    let inner = text.get(text.find('(')? + 1..)?.strip_suffix(')')?;
    let items = super::syntax::split_outside(inner, ',');
    if items.is_empty() || inner.trim_end().ends_with(',') {
        return None;
    }
    let mut kind = MathType::Unknown;
    for item in &items {
        let words = super::syntax::css_words(item.trim());
        let (value, weight): (&[&str], Option<&str>) = match words.as_slice() {
            [] => return None,
            [_] => (&words[..], None),
            [rest @ .., last] => (rest, Some(*last)),
        };
        if let Some(weight) = weight {
            // A literal weight is a percentage in 0..100; one a math function works out is
            // clamped to that when it is computed.
            match word_type(weight) {
                MathType::Percent | MathType::Unknown if weight.contains('(') => {}
                MathType::Percent => {
                    let v: f64 = weight.strip_suffix('%')?.parse().ok()?;
                    (0. ..=100.).contains(&v).then_some(())?;
                }
                _ => return None,
            }
        }
        let this = match value {
            [one] => word_type(one),
            _ => MathType::Unknown,
        };
        kind = match (kind, this) {
            (_, MathType::Invalid) => return None,
            (MathType::Unknown, other) | (other, MathType::Unknown) => other,
            (a, b) if a == b => a,
            (
                MathType::Length | MathType::Percent | MathType::LengthPercent,
                MathType::Length | MathType::Percent | MathType::LengthPercent,
            ) => MathType::LengthPercent,
            _ => return None,
        };
    }
    Some(kind)
}

/// The type of one value word: a number, a dimension, a percentage, or a math function.
fn word_type(word: &str) -> MathType {
    if let Some(open) = word.find('(') {
        let name = word[..open].to_ascii_lowercase();
        return math_type(&name, word).unwrap_or(MathType::Unknown);
    }
    let bytes = word.as_bytes();
    let mut at = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let digits = at;
    while at < bytes.len() && (bytes[at].is_ascii_digit() || bytes[at] == b'.') {
        at += 1;
    }
    if at == digits {
        return MathType::Invalid;
    }
    if at + 1 < bytes.len()
        && matches!(bytes[at], b'e' | b'E')
        && (bytes[at + 1].is_ascii_digit() || matches!(bytes[at + 1], b'+' | b'-'))
    {
        at += 2;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
    }
    let unit = word[at..].to_ascii_lowercase();
    match unit.as_str() {
        "" => MathType::Number,
        "%" => MathType::Percent,
        u if LENGTH_UNITS.contains(&u) => MathType::Length,
        u if ANGLE_UNITS.contains(&u) => MathType::Angle,
        u if TIME_UNITS.contains(&u) => MathType::Time,
        _ => MathType::Unknown,
    }
}

/// Whether `text` has a number with a length unit in it.
fn has_length_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() || (at > 0 && bytes[at - 1].is_ascii_alphabetic()) {
            at += 1;
            continue;
        }
        while at < bytes.len() && (bytes[at].is_ascii_digit() || bytes[at] == b'.') {
            at += 1;
        }
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_alphabetic() {
            at += 1;
        }
        if LENGTH_UNITS.contains(&text[start..at].to_ascii_lowercase().as_str()) {
            return true;
        }
    }
    false
}

const LENGTH_UNITS: &[&str] = &[
    "px", "cm", "mm", "q", "in", "pc", "pt", "em", "rem", "ex", "rex", "cap", "rcap", "ch", "rch",
    "ic", "ric", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb",
    "svmin", "svmax", "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb",
    "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
];
const ANGLE_UNITS: &[&str] = &["deg", "grad", "rad", "turn"];
const TIME_UNITS: &[&str] = &["s", "ms"];
const RESOLUTION_UNITS: &[&str] = &["dpi", "dpcm", "dppx", "x"];
const CSS_WIDE: &[&str] = &[
    "initial",
    "inherit",
    "unset",
    "revert",
    "revert-layer",
    "default",
];

/// Whether one token is of the basic type `name`, its literal value in `range`. `None` for a
/// name that is no basic type (a production of [`PRODUCTIONS`]).
fn basic(name: &str, token: &Token, range: Option<(f64, f64)>) -> Option<bool> {
    let within = |v: f64| range.is_none_or(|(low, high)| v >= low && v <= high);
    let math = match token {
        Token::Function(f, _, text) => math_type(f, text),
        _ => None,
    };
    let math_is =
        |kinds: &[MathType]| math.is_some_and(|m| m == MathType::Unknown || kinds.contains(&m));
    Some(match name {
        "length" => match token {
            Token::Dimension(v, unit) => LENGTH_UNITS.contains(&unit.as_str()) && within(*v),
            Token::Number(v, _) => *v == 0.,
            _ => math_is(&[MathType::Length]),
        },
        "percentage" => match token {
            Token::Percent(v) => within(*v),
            _ => math_is(&[MathType::Percent]),
        },
        "length-percentage" => match token {
            Token::Dimension(v, unit) => LENGTH_UNITS.contains(&unit.as_str()) && within(*v),
            Token::Percent(v) => within(*v),
            Token::Number(v, _) => *v == 0.,
            _ => math_is(&[MathType::Length, MathType::Percent, MathType::LengthPercent]),
        },
        "number" => match token {
            Token::Number(v, _) => within(*v),
            _ => math_is(&[MathType::Number]),
        },
        "integer" => match token {
            Token::Number(v, true) => within(*v),
            _ => math_is(&[MathType::Number]),
        },
        "number-percentage" => match token {
            Token::Number(v, _) => within(*v),
            Token::Percent(v) => within(*v),
            _ => math_is(&[MathType::Number, MathType::Percent]),
        },
        "zero" => matches!(token, Token::Number(v, _) if *v == 0.),
        "angle" => match token {
            Token::Dimension(v, unit) => match unit.as_str() {
                "deg" => within(*v),
                "grad" => within(*v * 0.9),
                "turn" => within(*v * 360.),
                "rad" => within(v.to_degrees()),
                _ => false,
            },
            _ => math_is(&[MathType::Angle]),
        },
        "angle-percentage" => match token {
            Token::Dimension(_, unit) => ANGLE_UNITS.contains(&unit.as_str()),
            Token::Percent(_) => true,
            _ => math_is(&[MathType::Angle, MathType::Percent]),
        },
        "time" => match token {
            Token::Dimension(v, unit) => TIME_UNITS.contains(&unit.as_str()) && within(*v),
            _ => math_is(&[MathType::Time]),
        },
        "resolution" => match token {
            Token::Dimension(v, unit) => RESOLUTION_UNITS.contains(&unit.as_str()) && within(*v),
            _ => false,
        },
        "flex" => matches!(token, Token::Dimension(v, unit) if unit == "fr" && within(*v)),
        _ => return non_numeric_type(name, token),
    })
}

fn non_numeric_type(name: &str, token: &Token) -> Option<bool> {
    Some(match name {
        "string" => matches!(token, Token::String(_)),
        "url" => {
            matches!(token, Token::Url) || matches!(token, Token::Function(f, _, _) if f == "src")
        }
        "ident" => matches!(token, Token::Ident(_)),
        "custom-ident" => {
            matches!(token, Token::Ident(word) if !CSS_WIDE.contains(&word.as_str()))
        }
        "dashed-ident" => matches!(token, Token::Ident(word) if word.starts_with("--")),
        "grid-ident" => grid_ident(token),
        // A property's name, which `none` is not.
        "property-ident" => matches!(token, Token::Ident(word)
            if !CSS_WIDE.contains(&word.as_str()) && word != "none"),
        "color" => color(token),
        "image" => image(token),
        // What a counter may be named: any identifier but `none`.
        "counter-name" => matches!(token, Token::Ident(word)
            if !CSS_WIDE.contains(&word.as_str()) && word != "none"),
        // A container's name, which the words of a container query cannot be.
        "container-ident" => matches!(token, Token::Ident(word)
            if !CSS_WIDE.contains(&word.as_str())
                && !matches!(word.as_str(), "none" | "and" | "or" | "not")),
        "change-hint" => matches!(token, Token::Ident(word)
            if !CSS_WIDE.contains(&word.as_str())
                && !matches!(word.as_str(), "none" | "all" | "auto" | "will-change")),
        "svg-path" => matches!(token, Token::String(data) if svg_path::is_path_data(data)),
        "line-names" => match token {
            Token::Block('[', inner) => inner.iter().all(|t| {
                matches!(t, Token::Ident(word)
                    if !CSS_WIDE.contains(&word.as_str()) && word != "span" && word != "auto")
            }),
            _ => false,
        },
        "opentype-tag" => matches!(token, Token::String(tag)
            if tag.chars().count() == 4 && tag.chars().all(|c| (' '..='~').contains(&c))),
        _ => return None,
    })
}

/// Whether a token is a colour, as CSS Color has them.
fn color(token: &Token) -> bool {
    let text = match token {
        Token::Ident(word) => word.clone(),
        Token::Hash(hex) => format!("#{hex}"),
        Token::Function(_, _, text) => text.clone(),
        _ => return false,
    };
    super::color_value::parse(&text).is_some()
}

const IMAGE_FUNCTIONS: &[&str] = &[
    "image",
    "image-set",
    "-webkit-image-set",
    "cross-fade",
    "-webkit-cross-fade",
    "element",
    "-moz-element",
    "paint",
    "src",
    "-webkit-linear-gradient",
    "-webkit-radial-gradient",
    "-webkit-repeating-linear-gradient",
    "-webkit-repeating-radial-gradient",
    "-webkit-gradient",
    "-moz-linear-gradient",
    "-moz-radial-gradient",
    "-o-linear-gradient",
    "light-dark",
];

fn image(token: &Token) -> bool {
    match token {
        Token::Url => true,
        Token::Function(name, ..) if name.ends_with("gradient") && !name.starts_with('-') => {
            grammar_of("gradient", false)
                .is_some_and(|gradient| !ends(gradient, std::slice::from_ref(token), 0).is_empty())
        }
        Token::Function(name, args, _) => {
            IMAGE_FUNCTIONS.contains(&name.as_str()) && !args.is_empty()
        }
        _ => false,
    }
}

// 属性表和类型表固定不变。编译时只建立槽号索引，进程内按需解析命中的语法。
// 分桶只用于缩小候选范围，必须核对完整名称。0 表示链尾，其余为序号加一。
type Rules = &'static [(&'static str, &'static str)];
const BUCKETS: usize = 512;

struct GrammarIndex<const N: usize> {
    base: Rules,
    painting: Rules,
    heads: [u16; BUCKETS],
    next: [u16; N],
    parsed: [OnceLock<Box<Node>>; N],
}

const fn bucket(name: &str) -> usize {
    let bytes = name.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    // 只要低位。自定义属性和无法识别的长名称也不能让下标计算溢出。
    let length = len % BUCKETS;
    (((length * 61 + bytes[0] as usize) * 61 + bytes[len - 1] as usize) * 61
        + bytes[len / 2] as usize)
        % BUCKETS
}

impl<const N: usize> GrammarIndex<N> {
    const fn new(base: Rules, painting: Rules) -> Self {
        assert!(N == base.len() + painting.len() && N <= u16::MAX as usize);
        let mut index = Self {
            base,
            painting,
            heads: [0; BUCKETS],
            next: [0; N],
            parsed: [const { OnceLock::new() }; N],
        };
        let mut i = 0;
        while i < N {
            let slot = bucket(index.rule(i).0);
            index.next[i] = index.heads[slot];
            #[allow(clippy::cast_possible_truncation)]
            let key = (i + 1) as u16;
            index.heads[slot] = key;
            i += 1;
        }
        index
    }

    const fn rule(&self, i: usize) -> (&'static str, &'static str) {
        if i < self.base.len() {
            self.base[i]
        } else {
            self.painting[i - self.base.len()]
        }
    }

    fn get(&self, name: &str) -> Option<&Node> {
        let mut key = self.heads[bucket(name)];
        while key != 0 {
            let i = usize::from(key - 1);
            let (candidate, text) = self.rule(i);
            if name == candidate {
                return Some(self.parsed[i].get_or_init(|| Box::new(parse_grammar(text))));
            }
            key = self.next[i];
        }
        None
    }
}

fn grammar_of(name: &str, property: bool) -> Option<&'static Node> {
    static PROPERTY_RULES: GrammarIndex<{ PROPERTIES.len() + painting::PROPERTIES.len() }> =
        GrammarIndex::new(PROPERTIES, painting::PROPERTIES);
    static TYPE_RULES: GrammarIndex<{ PRODUCTIONS.len() + painting::PRODUCTIONS.len() }> =
        GrammarIndex::new(PRODUCTIONS, painting::PRODUCTIONS);
    if property {
        PROPERTY_RULES.get(name)
    } else {
        TYPE_RULES.get(name)
    }
}

/// Every position the grammar can take the tokens from `at` up to.
#[allow(clippy::too_many_lines)]
fn ends(node: &Node, tokens: &[Token], at: usize) -> Vec<usize> {
    let mut out = match node {
        Node::Keyword(word) => match tokens.get(at) {
            Some(Token::Ident(found)) if found == word => vec![at + 1],
            _ => Vec::new(),
        },
        Node::Literal(c) => match (tokens.get(at), c) {
            (Some(Token::Comma), ',') => vec![at + 1],
            (Some(Token::Delim(d)), c) if d == c => vec![at + 1],
            _ => Vec::new(),
        },
        // Any tokens at all, one or more: what a function this checks no further takes.
        Node::Type(name, _) if name == "any-value" => (at + 1..=tokens.len()).collect(),
        Node::Type(name, range) => match tokens.get(at).map(|t| basic(name, t, *range)) {
            Some(Some(true)) => vec![at + 1],
            Some(Some(false)) => Vec::new(),
            _ => match grammar_of(name, false) {
                Some(grammar) => ends(grammar, tokens, at),
                None => Vec::new(),
            },
        },
        Node::Property(name) => match grammar_of(name, true) {
            Some(grammar) => ends(grammar, tokens, at),
            None => Vec::new(),
        },
        Node::Function(name, inner) => match tokens.get(at) {
            Some(Token::Function(found, args, _)) if found == name => {
                if ends(inner, args, 0).contains(&args.len()) {
                    vec![at + 1]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        },
        Node::Sequence(items) => {
            let mut positions = vec![at];
            for item in items {
                let mut next = Vec::new();
                for position in positions {
                    next.extend(ends(item, tokens, position));
                }
                next.sort_unstable();
                next.dedup();
                positions = next;
                if positions.is_empty() {
                    break;
                }
            }
            positions
        }
        Node::One(items) => items
            .iter()
            .flat_map(|item| ends(item, tokens, at))
            .collect(),
        Node::Any(items) => {
            let mut out = Vec::new();
            unordered(
                items,
                tokens,
                at,
                &mut vec![false; items.len()],
                false,
                &mut out,
            );
            out
        }
        Node::All(items) => {
            let mut out = Vec::new();
            unordered(
                items,
                tokens,
                at,
                &mut vec![false; items.len()],
                true,
                &mut out,
            );
            out
        }
        Node::Repeat {
            node,
            min,
            max,
            comma,
        } => {
            let mut out = Vec::new();
            if *min == 0 {
                out.push(at);
            }
            let mut frontier = vec![at];
            let mut count = 0;
            while !frontier.is_empty() && count < *max && count < tokens.len() + 1 {
                let mut next = Vec::new();
                for position in &frontier {
                    let start = if *comma && count > 0 {
                        match tokens.get(*position) {
                            Some(Token::Comma) => position + 1,
                            _ => continue,
                        }
                    } else {
                        *position
                    };
                    for end in ends(node, tokens, start) {
                        // An empty match does not move on, and is not counted again.
                        if end > *position {
                            next.push(end);
                        }
                    }
                }
                next.sort_unstable();
                next.dedup();
                count += 1;
                if count >= *min {
                    out.extend(&next);
                }
                frontier = next;
            }
            out
        }
        Node::Required(node) => ends(node, tokens, at)
            .into_iter()
            .filter(|end| *end > at)
            .collect(),
    };
    out.sort_unstable();
    out.dedup();
    out
}

/// `&&` and `||`: the items in any order, each once; all of them when `all`.
fn unordered(
    items: &[Node],
    tokens: &[Token],
    at: usize,
    used: &mut Vec<bool>,
    all: bool,
    out: &mut Vec<usize>,
) {
    for index in 0..items.len() {
        if used[index] {
            continue;
        }
        for end in ends(&items[index], tokens, at) {
            used[index] = true;
            let done = used.iter().all(|u| *u);
            if !all || done {
                out.push(end);
            }
            if !done && end > at {
                unordered(items, tokens, end, used, all, out);
            } else if !done && all {
                // An item that took nothing still counts as there.
                unordered(items, tokens, end, used, all, out);
            }
            used[index] = false;
        }
    }
}

/// The properties that have a grammar, and the grammar of each.
fn properties() -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    PROPERTIES.iter().chain(painting::PROPERTIES)
}

/// The properties that have a grammar.
pub(super) fn property_names() -> impl Iterator<Item = &'static str> {
    properties().map(|(name, _)| *name)
}

/// Whether every value of `property` is keywords, which are written back in lower case.
pub(super) fn is_keywords(property: &str) -> bool {
    fn keywords(node: &Node) -> bool {
        match node {
            Node::Keyword(_) => true,
            Node::Type(name, _) => grammar_of(name, false).is_some_and(keywords),
            Node::Property(name) => grammar_of(name, true).is_some_and(keywords),
            Node::Literal(_) | Node::Function(..) => false,
            Node::Sequence(items) | Node::All(items) | Node::Any(items) | Node::One(items) => {
                items.iter().all(keywords)
            }
            Node::Repeat { node, .. } | Node::Required(node) => keywords(node),
        }
    }
    grammar_of(property, true).is_some_and(keywords)
}

/// Whether no number `property` takes is below zero, so that what a mathematical function comes
/// to is held to that (CSS Values 4 §10.12): `padding-top` but not `margin-top`.
pub(super) fn is_non_negative(property: &str) -> bool {
    /// Whether every number in `node` is; `None` when there is none in it.
    fn floor(node: &Node) -> Option<bool> {
        let all = |items: &[Node]| items.iter().filter_map(floor).reduce(|all, one| all && one);
        match node {
            Node::Type(name, range) => match grammar_of(name, false) {
                Some(production) => floor(production),
                None if NUMERIC.contains(&name.as_str()) => {
                    Some(range.is_some_and(|(low, _)| low >= 0.))
                }
                None => None,
            },
            Node::Property(name) => grammar_of(name, true).and_then(floor),
            Node::Keyword(_) | Node::Literal(_) => None,
            Node::Function(_, node) | Node::Repeat { node, .. } | Node::Required(node) => {
                floor(node)
            }
            Node::Sequence(items) | Node::All(items) | Node::Any(items) | Node::One(items) => {
                all(items)
            }
        }
    }
    const NUMERIC: &[&str] = &[
        "length",
        "length-percentage",
        "percentage",
        "number",
        "integer",
        "time",
    ];
    grammar_of(property, true).and_then(floor) == Some(true)
}

/// Whether `value` is one `property` takes: `Some(true)` or `Some(false)`, and `None` when the
/// property has no grammar here (or the value cannot be judged before computed-value time).
pub(crate) fn checked(property: &str, value: &str) -> Option<bool> {
    if super::calc_size::has_calc_size(value) {
        let lower = value.trim().to_ascii_lowercase();
        if !lower.contains("var(") && !lower.contains("env(") && !lower.contains("attr(") {
            return Some(super::calc_size::validate(property, value));
        }
        return None;
    }
    let grammar = grammar_of(property, true)?;
    let lower = value.trim().to_ascii_lowercase();
    // An empty value removes the declaration; that is not for the grammar to refuse.
    if lower.is_empty() {
        return None;
    }
    // Substitution functions are read at computed-value time, and only then is there a value
    // to judge.
    const SUBSTITUTED: &[&str] = &[
        "var(",
        "env(",
        "attr(",
        "random-item(",
        "if(",
        "inherit(",
        "ident(",
    ];
    if SUBSTITUTED.iter().any(|f| lower.contains(f)) {
        return None;
    }
    if CSS_WIDE[..5].contains(&lower.as_str()) {
        return Some(true);
    }
    if property == "font-palette" {
        return Some(super::palette::is_valid_font_palette(value));
    }
    if property == "grid-template-areas" {
        return Some(super::serialize::grid_template_areas(value).is_some());
    }
    let Some(tokens) = tokens(value.trim()) else {
        return Some(false);
    };
    if matches!(
        property,
        "grid-row-start"
            | "grid-row-end"
            | "grid-column-start"
            | "grid-column-end"
            | "grid-row"
            | "grid-column"
            | "grid-area"
    ) && contains_zero_grid_line(&tokens)
    {
        return Some(false);
    }
    if property == "font-language-override" && matches!(&tokens[..], [Token::String(_)]) {
        return Some(super::serialize::language_tag(value.trim()).is_some());
    }
    Some(ends(grammar, &tokens, 0).contains(&tokens.len()))
}

fn contains_zero_grid_line(tokens: &[Token]) -> bool {
    tokens.iter().any(|token| match token {
        Token::Number(value, true) => *value == 0.,
        Token::Function(_, arguments, _) | Token::Block(_, arguments) => {
            contains_zero_grid_line(arguments)
        }
        _ => false,
    })
}

/// The identifiers a grid line may be named: not `span` nor `auto`.
fn grid_ident(token: &Token) -> bool {
    matches!(token, Token::Ident(word)
        if !CSS_WIDE.contains(&word.as_str()) && word != "span" && word != "auto")
}

#[cfg(test)]
mod tests;
