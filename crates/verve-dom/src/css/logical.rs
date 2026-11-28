//! Logical properties (`margin-inline-start`, `inset-block`, `border-start-start-radius`,
//! `inline-size`…) on a horizontal writing mode: each maps to the physical property an element's
//! own `direction` makes of it. The cascade swaps a logical declaration for the physical ones
//! where it stands in the order, so a later `margin-left` and an earlier `margin-inline-start`
//! compete as Chromium has them compete; `getComputedStyle` reads a logical name back from the
//! physical values.

use super::cascade::Style;
use super::syntax::css_words;
use super::values::value_or_initial;

/// The key under which a logical shorthand with a `var()` in it waits, with the direction it was
/// read in (`1` for right to left) before its text, to be mapped when the `var()` is known.
pub(super) const LOGICAL: &str = "\u{0}logical:";

/// Whether `name` could be a logical property. A cheap gate for the common case.
pub(super) fn maybe_logical(name: &str) -> bool {
    name.contains("inline")
        || name.contains("block")
        || name.starts_with("border-start-")
        || name.starts_with("border-end-")
}

/// The physical side of an edge: `inline` is the horizontal axis, `start` its first edge.
fn side(inline: bool, start: bool, rtl: bool) -> &'static str {
    match (inline, start, rtl) {
        (true, true, false) | (true, false, true) => "left",
        (true, _, _) => "right",
        (false, true, _) => "top",
        (false, false, _) => "bottom",
    }
}

/// `inline-start`, `block`… as (is the axis inline, which edge when it names one).
fn axis(word: &str) -> Option<(bool, Option<bool>)> {
    Some(match word {
        "inline-start" => (true, Some(true)),
        "inline-end" => (true, Some(false)),
        "block-start" => (false, Some(true)),
        "block-end" => (false, Some(false)),
        "inline" => (true, None),
        "block" => (false, None),
        _ => return None,
    })
}

/// The one or two values of a `-inline`/`-block` shorthand: the first is the start's, the
/// second the end's, which is the start's when missing. Three or more values are no value of
/// it (`<'margin-top'>{1,2}`): `None`. A value with a `var()` in it cannot be told yet, so each
/// edge keeps it whole until [`pair_of`] reads it again once the `var()` is substituted.
fn pair(value: &str) -> Option<(String, String)> {
    if value.contains("var(") {
        return Some((value.to_owned(), value.to_owned()));
    }
    pair_of(value)
}

/// [`pair`] for a value with no `var()` in it.
pub(super) fn pair_of(value: &str) -> Option<(String, String)> {
    let parts = css_words(value);
    if parts.len() > 2 {
        return None;
    }
    let first = parts.first().copied().unwrap_or("").to_owned();
    let second = parts
        .get(1)
        .map_or_else(|| first.clone(), |s| (*s).to_owned());
    Some((first, second))
}

/// Whether `name` is a logical shorthand of two values, one for each edge of an axis.
pub(super) fn is_pair(name: &str) -> bool {
    match name.split_once('-') {
        Some(("margin" | "padding" | "inset", rest)) => matches!(rest, "inline" | "block"),
        Some(("border", rest)) => matches!(
            rest,
            "inline-width"
                | "inline-style"
                | "inline-color"
                | "block-width"
                | "block-style"
                | "block-color"
        ),
        _ => false,
    }
}

/// The physical declarations `name: value` stands for on an element that reads `rtl`, in the
/// order they apply; `None` when `name` is no logical property. With an empty `value` the
/// names alone are right.
pub(super) fn physical(name: &str, value: &str, rtl: bool) -> Option<Vec<(String, String)>> {
    if !maybe_logical(name) {
        return None;
    }
    let one = |name: &str| Some(vec![(name.to_owned(), value.to_owned())]);
    match name {
        "inline-size" => return one("width"),
        "block-size" => return one("height"),
        "min-inline-size" => return one("min-width"),
        "min-block-size" => return one("min-height"),
        "max-inline-size" => return one("max-width"),
        "max-block-size" => return one("max-height"),
        "border-start-start-radius" => {
            return one(if rtl {
                "border-top-right-radius"
            } else {
                "border-top-left-radius"
            });
        }
        "border-start-end-radius" => {
            return one(if rtl {
                "border-top-left-radius"
            } else {
                "border-top-right-radius"
            });
        }
        "border-end-start-radius" => {
            return one(if rtl {
                "border-bottom-right-radius"
            } else {
                "border-bottom-left-radius"
            });
        }
        "border-end-end-radius" => {
            return one(if rtl {
                "border-bottom-left-radius"
            } else {
                "border-bottom-right-radius"
            });
        }
        _ => {}
    }
    let (family, rest) = name.split_once('-')?;
    if family == "border" {
        return border(rest, value, rtl);
    }
    let named = |side: &str| match family {
        "margin" | "padding" => format!("{family}-{side}"),
        _ => side.to_owned(),
    };
    if !matches!(family, "margin" | "padding" | "inset") {
        return None;
    }
    let (inline, edge) = axis(rest)?;
    Some(match edge {
        Some(start) => vec![(named(side(inline, start, rtl)), value.to_owned())],
        None => {
            let Some((first, second)) = pair(value) else {
                return Some(Vec::new());
            };
            vec![
                (named(side(inline, true, rtl)), first),
                (named(side(inline, false, rtl)), second),
            ]
        }
    })
}

/// `border-inline-start`, `border-block-end-width`, `border-inline-color`… (`rest` is what
/// follows `border-`).
fn border(rest: &str, value: &str, rtl: bool) -> Option<Vec<(String, String)>> {
    let (head, tail) = match rest.split_once('-') {
        Some((head, tail)) if head == "inline" || head == "block" => (head, tail),
        _ if rest == "inline" || rest == "block" => (rest, ""),
        _ => return None,
    };
    let inline = head == "inline";
    let physical = |start: bool, part: &str| {
        let side = side(inline, start, rtl);
        if part.is_empty() {
            format!("border-{side}")
        } else {
            format!("border-{side}-{part}")
        }
    };
    Some(match tail {
        // The shorthand for both edges: the same value on each.
        "" => vec![
            (physical(true, ""), value.to_owned()),
            (physical(false, ""), value.to_owned()),
        ],
        "start" | "end" => vec![(physical(tail == "start", ""), value.to_owned())],
        "width" | "style" | "color" => {
            let Some((first, second)) = pair(value) else {
                return Some(Vec::new());
            };
            vec![
                (physical(true, tail), first),
                (physical(false, tail), second),
            ]
        }
        _ => {
            let (edge, part) = tail.split_once('-')?;
            if !matches!(part, "width" | "style" | "color") || !matches!(edge, "start" | "end") {
                return None;
            }
            vec![(physical(edge == "start", part), value.to_owned())]
        }
    })
}

/// `property`'s computed value read from the physical ones of `style`, when it is a logical
/// property: the values a script reads as `getComputedStyle(el).marginInlineStart`.
pub(crate) fn computed(style: &Style, property: &str, tag: Option<&str>) -> Option<String> {
    let rtl = style
        .get("direction")
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"));
    let names = physical(property, "", rtl)?;
    let read = |name: &str| -> String {
        if name.matches('-').count() == 1 && name.starts_with("border-") {
            // A side's shorthand: width, style and color.
            let part = |p: &str| value_or_initial(style, &format!("{name}-{p}"), tag).to_owned();
            return format!("{} {} {}", part("width"), part("style"), part("color"));
        }
        value_or_initial(style, name, tag).to_owned()
    };
    let values: Vec<String> = names.iter().map(|(name, _)| read(name)).collect();
    Some(match values.as_slice() {
        [only] => only.clone(),
        [a, b] if a == b => a.clone(),
        // `border-inline` is a value only when both edges have the same.
        [_, _] if matches!(property, "border-inline" | "border-block") => String::new(),
        [a, b] => format!("{a} {b}"),
        _ => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(name: &str, rtl: bool) -> Vec<String> {
        physical(name, "1px", rtl)
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    }

    #[test]
    fn edges_follow_the_direction() {
        assert_eq!(names("margin-inline-start", false), ["margin-left"]);
        assert_eq!(names("margin-inline-start", true), ["margin-right"]);
        assert_eq!(names("padding-inline-end", false), ["padding-right"]);
        assert_eq!(names("inset-inline-end", true), ["left"]);
        assert_eq!(names("margin-block-end", true), ["margin-bottom"]);
        assert_eq!(names("border-inline-start", true), ["border-right"]);
        assert_eq!(
            names("border-block-start-width", true),
            ["border-top-width"]
        );
        assert_eq!(
            names("border-start-end-radius", true),
            ["border-top-left-radius"]
        );
        assert_eq!(names("inline-size", true), ["width"]);
        assert_eq!(names("max-block-size", false), ["max-height"]);
    }

    #[test]
    fn pairs_open_start_first() {
        let both = physical("margin-inline", "4px 5px", true).unwrap();
        assert_eq!(
            both,
            [
                ("margin-right".into(), "4px".into()),
                ("margin-left".into(), "5px".into())
            ]
        );
        let one = physical("padding-block", "3px", false).unwrap();
        assert_eq!(
            one,
            [
                ("padding-top".into(), "3px".into()),
                ("padding-bottom".into(), "3px".into())
            ]
        );
        let colors = physical("border-inline-color", "red rgb(1, 2, 3)", false).unwrap();
        assert_eq!(
            colors[1],
            ("border-right-color".into(), "rgb(1, 2, 3)".into())
        );
    }

    #[test]
    fn physical_names_are_not_logical() {
        for name in [
            "margin-left",
            "inset",
            "border-radius",
            "margin-trim",
            "display",
            "border-image",
        ] {
            assert!(physical(name, "1px", false).is_none(), "{name}");
        }
    }
}
