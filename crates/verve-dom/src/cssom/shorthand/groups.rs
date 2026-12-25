//! The shorthands whose longhands are a plain group of the same or of a few kinds: the
//! flow-relative pairs (`margin-block`), the scroll boxes (`scroll-padding`), the borders of a
//! flow-relative side, the layers of `background` and `mask`, and the small shorthands
//! (`columns`, `container`, `text-box`, `text-decoration`).

use std::collections::HashMap;
use std::sync::OnceLock;

use super::{expand_box_4, parse_border_triple};
use crate::css::layers::{self, Layered};
use crate::css::words;

/// How a group's value is read and written.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// One value for both, or one each.
    Pair,
    /// Top, right, bottom and left.
    Sides,
    /// A width, a style and a colour, in any order.
    Border,
    /// [`Kind::Border`] for the start and the end.
    BothBorders,
    Columns,
    Container,
    TextBox,
    Layers(Layered),
    Decoration,
}

const GROUPS: &[(&str, Kind, &[&str])] = &[
    (
        "background",
        Kind::Layers(Layered::Background),
        layers::BACKGROUND,
    ),
    ("mask", Kind::Layers(Layered::Mask), layers::MASK),
    (
        "text-decoration",
        Kind::Decoration,
        &[
            "text-decoration-line",
            "text-decoration-thickness",
            "text-decoration-style",
            "text-decoration-color",
        ],
    ),
    (
        "margin-block",
        Kind::Pair,
        &["margin-block-start", "margin-block-end"],
    ),
    (
        "margin-inline",
        Kind::Pair,
        &["margin-inline-start", "margin-inline-end"],
    ),
    (
        "padding-block",
        Kind::Pair,
        &["padding-block-start", "padding-block-end"],
    ),
    (
        "padding-inline",
        Kind::Pair,
        &["padding-inline-start", "padding-inline-end"],
    ),
    (
        "inset-block",
        Kind::Pair,
        &["inset-block-start", "inset-block-end"],
    ),
    (
        "inset-inline",
        Kind::Pair,
        &["inset-inline-start", "inset-inline-end"],
    ),
    (
        "border-block-width",
        Kind::Pair,
        &["border-block-start-width", "border-block-end-width"],
    ),
    (
        "border-block-style",
        Kind::Pair,
        &["border-block-start-style", "border-block-end-style"],
    ),
    (
        "border-block-color",
        Kind::Pair,
        &["border-block-start-color", "border-block-end-color"],
    ),
    (
        "border-inline-width",
        Kind::Pair,
        &["border-inline-start-width", "border-inline-end-width"],
    ),
    (
        "border-inline-style",
        Kind::Pair,
        &["border-inline-start-style", "border-inline-end-style"],
    ),
    (
        "border-inline-color",
        Kind::Pair,
        &["border-inline-start-color", "border-inline-end-color"],
    ),
    (
        "border-block-start",
        Kind::Border,
        &[
            "border-block-start-width",
            "border-block-start-style",
            "border-block-start-color",
        ],
    ),
    (
        "border-block-end",
        Kind::Border,
        &[
            "border-block-end-width",
            "border-block-end-style",
            "border-block-end-color",
        ],
    ),
    (
        "border-inline-start",
        Kind::Border,
        &[
            "border-inline-start-width",
            "border-inline-start-style",
            "border-inline-start-color",
        ],
    ),
    (
        "border-inline-end",
        Kind::Border,
        &[
            "border-inline-end-width",
            "border-inline-end-style",
            "border-inline-end-color",
        ],
    ),
    (
        "border-block",
        Kind::BothBorders,
        &[
            "border-block-start-width",
            "border-block-start-style",
            "border-block-start-color",
            "border-block-end-width",
            "border-block-end-style",
            "border-block-end-color",
        ],
    ),
    (
        "border-inline",
        Kind::BothBorders,
        &[
            "border-inline-start-width",
            "border-inline-start-style",
            "border-inline-start-color",
            "border-inline-end-width",
            "border-inline-end-style",
            "border-inline-end-color",
        ],
    ),
    (
        "column-rule",
        Kind::Border,
        &[
            "column-rule-width",
            "column-rule-style",
            "column-rule-color",
        ],
    ),
    (
        "scroll-margin",
        Kind::Sides,
        &[
            "scroll-margin-top",
            "scroll-margin-right",
            "scroll-margin-bottom",
            "scroll-margin-left",
        ],
    ),
    (
        "scroll-padding",
        Kind::Sides,
        &[
            "scroll-padding-top",
            "scroll-padding-right",
            "scroll-padding-bottom",
            "scroll-padding-left",
        ],
    ),
    (
        "scroll-margin-block",
        Kind::Pair,
        &["scroll-margin-block-start", "scroll-margin-block-end"],
    ),
    (
        "scroll-margin-inline",
        Kind::Pair,
        &["scroll-margin-inline-start", "scroll-margin-inline-end"],
    ),
    (
        "scroll-padding-block",
        Kind::Pair,
        &["scroll-padding-block-start", "scroll-padding-block-end"],
    ),
    (
        "scroll-padding-inline",
        Kind::Pair,
        &["scroll-padding-inline-start", "scroll-padding-inline-end"],
    ),
    ("columns", Kind::Columns, &["column-width", "column-count"]),
    (
        "container",
        Kind::Container,
        &["container-name", "container-type"],
    ),
    (
        "text-box",
        Kind::TextBox,
        &["text-box-trim", "text-box-edge"],
    ),
];

fn group(name: &str) -> Option<&'static (&'static str, Kind, &'static [&'static str])> {
    GROUPS.iter().find(|(shorthand, ..)| *shorthand == name)
}

/// Whether `name` could be about one of the groups at all, which most properties are not.
fn may_be(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "margin-",
        "padding-",
        "inset-",
        "border-block",
        "border-inline",
        "scroll-",
        "column",
        "container",
        "text-box",
        "text-decoration",
        "background",
        "mask",
    ];
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// The longhands of the group `name`, none when it is no such shorthand.
pub(super) fn longhands(name: &str) -> &'static [&'static str] {
    if !may_be(name) {
        return &[];
    }
    group(name).map_or(&[], |(_, _, longhands)| longhands)
}

/// The groups the longhand `name` is in.
pub(super) fn parents(name: &str) -> &'static [&'static str] {
    static PARENTS: OnceLock<HashMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    if !may_be(name) {
        return &[];
    }
    let parents = PARENTS.get_or_init(|| {
        let mut out: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
        for (shorthand, _, longhands) in GROUPS {
            for longhand in *longhands {
                out.entry(longhand).or_default().push(shorthand);
            }
        }
        out
    });
    parents.get(name).map_or(&[], Vec::as_slice)
}

/// The shorthands `cssText` folds longhands back into, the wider ones first.
pub(super) fn names() -> impl Iterator<Item = &'static str> {
    let wide = |kind: Kind| kind == Kind::BothBorders;
    GROUPS
        .iter()
        .filter(move |(_, kind, _)| wide(*kind))
        .chain(GROUPS.iter().filter(move |(_, kind, _)| !wide(*kind)))
        .map(|(name, ..)| *name)
}

/// The longhands a valid `value` of the group `name` sets.
pub(super) fn expand(name: &str, value: &str) -> Option<Vec<(&'static str, String)>> {
    let (_, kind, longhands) = group(name)?;
    let values: Vec<String> = match kind {
        Kind::Pair => {
            let values = words(value);
            let first = (*values.first()?).to_owned();
            let second = values
                .get(1)
                .map_or_else(|| first.clone(), |v| (*v).to_owned());
            vec![first, second]
        }
        Kind::Sides => expand_box_4(value).into(),
        Kind::Border | Kind::BothBorders => {
            let (width, style, color) = parse_border_triple(value);
            let one = [width, style, color];
            one.iter().cycle().take(longhands.len()).cloned().collect()
        }
        Kind::Columns => {
            let (mut width, mut count) = (None, None);
            for word in words(value) {
                if word.eq_ignore_ascii_case("auto") {
                    continue;
                }
                if count.is_none() && word.parse::<u32>().is_ok_and(|n| n > 0) {
                    count = Some(word.to_owned());
                } else {
                    width = Some(word.to_owned());
                }
            }
            [width, count]
                .map(|v| v.unwrap_or_else(|| "auto".to_owned()))
                .into()
        }
        Kind::Container => {
            let (names, kind) = value.split_once('/').unwrap_or((value, "normal"));
            vec![names.trim().to_owned(), kind.trim().to_owned()]
        }
        Kind::Layers(kind) => return Some(layers::expand(*kind, value)),
        Kind::Decoration => decoration(value),
        Kind::TextBox => {
            let (mut trim, mut edge) = (None, Vec::new());
            for word in words(value) {
                let word = word.to_ascii_lowercase();
                if word == "normal" {
                    (trim, edge) = (Some("none".to_owned()), vec!["auto".to_owned()]);
                } else if word == "none" || word.starts_with("trim-") {
                    trim = Some(word);
                } else {
                    edge.push(word);
                }
            }
            // The edges alone trim both (CSS Inline 3 §5.4).
            vec![
                trim.unwrap_or_else(|| "trim-both".to_owned()),
                if edge.is_empty() {
                    "auto".to_owned()
                } else {
                    edge.join(" ")
                },
            ]
        }
    };
    Some(longhands.iter().copied().zip(values).collect())
}

/// The group `name` written from its longhands' values, `None` when it cannot say them.
pub(super) fn serialize(name: &str, val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let (_, kind, longhands) = group(name)?;
    if let Kind::Layers(kind) = kind {
        return layers::serialize(*kind, val);
    }
    let values: Vec<String> = longhands.iter().map(|longhand| val(longhand)).collect();
    // Every longhand is there to be written.
    if values.iter().any(String::is_empty) {
        return None;
    }
    Some(match (kind, values.as_slice()) {
        (Kind::Pair, [a, b]) => {
            if a == b {
                a.clone()
            } else {
                format!("{a} {b}")
            }
        }
        (Kind::Sides, [top, right, bottom, left]) => {
            crate::css::sides_text([top, right, bottom, left])
        }
        (Kind::Border, [width, style, color]) => border_text(width, style, color),
        (Kind::BothBorders, [w, s, c, w2, s2, c2]) => {
            if (w, s, c) != (w2, s2, c2) {
                return None;
            }
            border_text(w, s, c)
        }
        (Kind::Columns, [width, count]) => match (width.as_str(), count.as_str()) {
            ("auto", count) => count.to_owned(),
            (width, "auto") => width.to_owned(),
            (width, count) => format!("{width} {count}"),
        },
        (Kind::Container, [names, kind]) => {
            if kind == "normal" {
                names.clone()
            } else {
                format!("{names} / {kind}")
            }
        }
        (Kind::Decoration, values) => {
            let said: Vec<&str> = values
                .iter()
                .zip(DECORATION_INITIAL)
                .filter(|(value, initial)| !value.eq_ignore_ascii_case(initial))
                .map(|(value, _)| value.as_str())
                .collect();
            if said.is_empty() {
                "none".to_owned()
            } else {
                said.join(" ")
            }
        }
        (Kind::TextBox, [trim, edge]) => match (trim.as_str(), edge.as_str()) {
            ("none", "auto") => "normal".to_owned(),
            (trim, "auto") => trim.to_owned(),
            ("trim-both", edge) => edge.to_owned(),
            (trim, edge) => format!("{trim} {edge}"),
        },
        _ => return None,
    })
}

/// What the longhands of `text-decoration` start as, in their order.
const DECORATION_INITIAL: [&str; 4] = ["none", "auto", "solid", "currentcolor"];

/// The lines, thickness, style and colour of a `text-decoration`, in any order.
fn decoration(value: &str) -> Vec<String> {
    let mut parts: [Vec<&str>; 4] = Default::default();
    for word in words(value) {
        let at = match word.to_ascii_lowercase().as_str() {
            "none" | "underline" | "overline" | "line-through" | "blink" | "spelling-error"
            | "grammar-error" => 0,
            "auto" | "from-font" => 1,
            "solid" | "double" | "dotted" | "dashed" | "wavy" => 2,
            _ if crate::css::is_color(word) => 3,
            _ => 1,
        };
        parts[at].push(word);
    }
    parts
        .iter()
        .zip(DECORATION_INITIAL)
        .map(|(part, initial)| {
            if part.is_empty() {
                initial.to_owned()
            } else {
                part.join(" ")
            }
        })
        .collect()
}

/// A border's three values, those that are initial left out, all but the width when all are.
fn border_text(width: &str, style: &str, color: &str) -> String {
    let parts: Vec<&str> = [(width, "medium"), (style, "none"), (color, "currentcolor")]
        .into_iter()
        .filter(|(value, initial)| !value.eq_ignore_ascii_case(initial))
        .map(|(value, _)| value)
        .collect();
    if parts.is_empty() {
        "medium".to_owned()
    } else {
        parts.join(" ")
    }
}

/// `place-content`, `place-items` or `place-self` split into its two alignments (CSS Box
/// Alignment 3 §5.4): each one or two words, and the second the first again when it is not
/// there — but for a baseline `justify-content` does not take, which is `start`.
pub(crate) fn split_alignment(name: &str, value: &str) -> (String, String) {
    let words = words(value);
    let two = words.first().is_some_and(|first| {
        ["first", "last", "safe", "unsafe"]
            .iter()
            .any(|word| first.eq_ignore_ascii_case(word))
    });
    let (align, justify) = words.split_at(words.len().min(if two { 2 } else { 1 }));
    let align = align.join(" ");
    let justify = if !justify.is_empty() {
        justify.join(" ")
    } else if name == "place-content" && align.to_ascii_lowercase().ends_with("baseline") {
        "start".to_owned()
    } else {
        align.clone()
    };
    (align, justify)
}
