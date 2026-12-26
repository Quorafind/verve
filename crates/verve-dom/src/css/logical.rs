//! Logical properties (`margin-inline-start`, `inset-block`, `border-start-start-radius`,
//! `inline-size`…) on a horizontal writing mode: each maps to the physical property an element's
//! own `direction` makes of it. The cascade swaps a logical declaration for the physical ones
//! where it stands in the order, so a later `margin-left` and an earlier `margin-inline-start`
//! compete as Chromium has them compete; `getComputedStyle` reads a logical name back from the
//! physical values.

use super::syntax::css_words;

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

/// CSS `writing-mode` simplified to the physical axis orientations relevant to logical
/// property mapping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum WritingMode {
    #[default]
    HorizontalTb,
    VerticalRl,
    VerticalLr,
    SidewaysLr,
}

impl WritingMode {
    pub(super) fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "vertical-rl" | "sideways-rl" => Self::VerticalRl,
            "vertical-lr" => Self::VerticalLr,
            "sideways-lr" => Self::SidewaysLr,
            _ => Self::HorizontalTb,
        }
    }

    pub(super) fn is_vertical(self) -> bool {
        !matches!(self, Self::HorizontalTb)
    }

    pub(super) fn code(self) -> char {
        match self {
            Self::HorizontalTb => 'h',
            Self::VerticalRl => 'r',
            Self::VerticalLr => 'l',
            Self::SidewaysLr => 's',
        }
    }

    pub(super) fn from_code(ch: char) -> Self {
        match ch {
            'r' => Self::VerticalRl,
            'l' => Self::VerticalLr,
            's' => Self::SidewaysLr,
            _ => Self::HorizontalTb,
        }
    }
}

/// The physical side of an edge under `(direction, writing-mode)` (CSS Logical Properties 1 §2).
fn side(inline: bool, start: bool, rtl: bool, wm: WritingMode) -> &'static str {
    match wm {
        WritingMode::HorizontalTb => match (inline, start, rtl) {
            (true, true, false) | (true, false, true) => "left",
            (true, _, _) => "right",
            (false, true, _) => "top",
            (false, false, _) => "bottom",
        },
        WritingMode::VerticalRl => match (inline, start, rtl) {
            (true, true, false) | (true, false, true) => "top",
            (true, _, _) => "bottom",
            (false, true, _) => "right",
            (false, false, _) => "left",
        },
        WritingMode::VerticalLr => match (inline, start, rtl) {
            (true, true, false) | (true, false, true) => "top",
            (true, _, _) => "bottom",
            (false, true, _) => "left",
            (false, false, _) => "right",
        },
        WritingMode::SidewaysLr => match (inline, start, rtl) {
            (true, true, false) | (true, false, true) => "bottom",
            (true, _, _) => "top",
            (false, true, _) => "left",
            (false, false, _) => "right",
        },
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
        Some(("scroll", rest)) => matches!(
            rest,
            "margin-inline" | "margin-block" | "padding-inline" | "padding-block"
        ),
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

/// The physical declarations `name: value` stands for on an element with `(rtl, wm)`, in the
/// order they apply; `None` when `name` is no logical property. With an empty `value` the
/// names alone are right.
pub(super) fn physical(
    name: &str,
    value: &str,
    rtl: bool,
    wm: WritingMode,
) -> Option<Vec<(String, String)>> {
    if !maybe_logical(name) {
        return None;
    }
    let one = |name: &str| Some(vec![(name.to_owned(), value.to_owned())]);
    let vert = wm.is_vertical();
    match name {
        "inline-size" => return one(if vert { "height" } else { "width" }),
        "block-size" => return one(if vert { "width" } else { "height" }),
        "min-inline-size" => return one(if vert { "min-height" } else { "min-width" }),
        "min-block-size" => return one(if vert { "min-width" } else { "min-height" }),
        "max-inline-size" => return one(if vert { "max-height" } else { "max-width" }),
        "max-block-size" => return one(if vert { "max-width" } else { "max-height" }),
        "overflow-inline" => return one(if vert { "overflow-y" } else { "overflow-x" }),
        "overflow-block" => return one(if vert { "overflow-x" } else { "overflow-y" }),
        "overscroll-behavior-inline" => {
            return one(if vert {
                "overscroll-behavior-y"
            } else {
                "overscroll-behavior-x"
            });
        }
        "overscroll-behavior-block" => {
            return one(if vert {
                "overscroll-behavior-x"
            } else {
                "overscroll-behavior-y"
            });
        }
        "contain-intrinsic-inline-size" => {
            return one(if vert {
                "contain-intrinsic-height"
            } else {
                "contain-intrinsic-width"
            });
        }
        "contain-intrinsic-block-size" => {
            return one(if vert {
                "contain-intrinsic-width"
            } else {
                "contain-intrinsic-height"
            });
        }
        "border-start-start-radius"
        | "border-start-end-radius"
        | "border-end-start-radius"
        | "border-end-end-radius" => {
            let block_start = name.starts_with("border-start-");
            let inline_start = name.ends_with("-start-radius");
            let b = side(false, block_start, rtl, wm);
            let i = side(true, inline_start, rtl, wm);
            let (v, h) = if matches!(b, "top" | "bottom") {
                (b, i)
            } else {
                (i, b)
            };
            return Some(vec![(format!("border-{v}-{h}-radius"), value.to_owned())]);
        }
        _ => {}
    }
    if let Some(rest) = name.strip_prefix("scroll-margin-") {
        let (inline, edge) = axis(rest)?;
        return Some(match edge {
            Some(start) => vec![(
                format!("scroll-margin-{}", side(inline, start, rtl, wm)),
                value.to_owned(),
            )],
            None => {
                let Some((first, second)) = pair(value) else {
                    return Some(Vec::new());
                };
                vec![
                    (
                        format!("scroll-margin-{}", side(inline, true, rtl, wm)),
                        first,
                    ),
                    (
                        format!("scroll-margin-{}", side(inline, false, rtl, wm)),
                        second,
                    ),
                ]
            }
        });
    }
    if let Some(rest) = name.strip_prefix("scroll-padding-") {
        let (inline, edge) = axis(rest)?;
        return Some(match edge {
            Some(start) => vec![(
                format!("scroll-padding-{}", side(inline, start, rtl, wm)),
                value.to_owned(),
            )],
            None => {
                let Some((first, second)) = pair(value) else {
                    return Some(Vec::new());
                };
                vec![
                    (
                        format!("scroll-padding-{}", side(inline, true, rtl, wm)),
                        first,
                    ),
                    (
                        format!("scroll-padding-{}", side(inline, false, rtl, wm)),
                        second,
                    ),
                ]
            }
        });
    }
    let (family, rest) = name.split_once('-')?;
    if family == "border" {
        return border(rest, value, rtl, wm);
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
        Some(start) => vec![(named(side(inline, start, rtl, wm)), value.to_owned())],
        None => {
            let Some((first, second)) = pair(value) else {
                return Some(Vec::new());
            };
            vec![
                (named(side(inline, true, rtl, wm)), first),
                (named(side(inline, false, rtl, wm)), second),
            ]
        }
    })
}

/// `border-inline-start`, `border-block-end-width`, `border-inline-color`… (`rest` is what
/// follows `border-`).
fn border(rest: &str, value: &str, rtl: bool, wm: WritingMode) -> Option<Vec<(String, String)>> {
    let (head, tail) = match rest.split_once('-') {
        Some((head, tail)) if head == "inline" || head == "block" => (head, tail),
        _ if rest == "inline" || rest == "block" => (rest, ""),
        _ => return None,
    };
    let inline = head == "inline";
    let physical = |start: bool, part: &str| {
        let side = side(inline, start, rtl, wm);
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

/// `property`'s computed value read from its mapped physical properties, when it is a logical
/// property: the values a script reads as `getComputedStyle(el).marginInlineStart`.
pub(crate) fn computed_with<'a>(
    property: &str,
    mut read_raw: impl FnMut(&str) -> Option<&'a str>,
    mut resolve: impl FnMut(&str) -> String,
) -> Option<String> {
    if !maybe_logical(property) {
        return None;
    }
    let rtl = read_raw("direction").is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"));
    let wm = read_raw("writing-mode").map_or(WritingMode::HorizontalTb, WritingMode::parse);
    let names = physical(property, "", rtl, wm)?;
    let mut read = |name: &str| -> String {
        if name.matches('-').count() == 1 && name.starts_with("border-") {
            // A side's shorthand: width, style and color.
            let width = resolve(&format!("{name}-width"));
            let style = resolve(&format!("{name}-style"));
            let color = resolve(&format!("{name}-color"));
            return format!("{width} {style} {color}");
        }
        resolve(name)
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
        physical(name, "1px", rtl, WritingMode::HorizontalTb)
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
        let h = WritingMode::HorizontalTb;
        let both = physical("margin-inline", "4px 5px", true, h).unwrap();
        assert_eq!(
            both,
            [
                ("margin-right".into(), "4px".into()),
                ("margin-left".into(), "5px".into())
            ]
        );
        let one = physical("padding-block", "3px", false, h).unwrap();
        assert_eq!(
            one,
            [
                ("padding-top".into(), "3px".into()),
                ("padding-bottom".into(), "3px".into())
            ]
        );
        let colors = physical("border-inline-color", "red rgb(1, 2, 3)", false, h).unwrap();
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
            assert!(
                physical(name, "1px", false, WritingMode::HorizontalTb).is_none(),
                "{name}"
            );
        }
    }

    #[test]
    fn vertical_writing_mode_rotates_axes() {
        let vrl = WritingMode::VerticalRl;
        assert_eq!(
            physical("inline-size", "80px", false, vrl).unwrap(),
            [("height".into(), "80px".into())]
        );
        assert_eq!(
            physical("block-size", "40px", false, vrl).unwrap(),
            [("width".into(), "40px".into())]
        );
        assert_eq!(
            physical("margin-block-start", "10px", false, vrl).unwrap(),
            [("margin-right".into(), "10px".into())]
        );
        assert_eq!(
            physical("margin-inline-start", "5px", false, vrl).unwrap(),
            [("margin-top".into(), "5px".into())]
        );
    }

    #[test]
    fn sideways_lr_reverses_inline_edges_without_reversing_block_edges() {
        let mode = WritingMode::parse("sideways-lr");
        assert_eq!(mode, WritingMode::SidewaysLr);
        assert_eq!(WritingMode::from_code(mode.code()), mode);
        for (rtl, start, end) in [(false, "bottom", "top"), (true, "top", "bottom")] {
            assert_eq!(side(true, true, rtl, mode), start);
            assert_eq!(side(true, false, rtl, mode), end);
            assert_eq!(side(false, true, rtl, mode), "left");
            assert_eq!(side(false, false, rtl, mode), "right");
        }
        assert_eq!(
            physical("margin-inline", "3px 7px", false, mode).unwrap(),
            [
                ("margin-bottom".into(), "3px".into()),
                ("margin-top".into(), "7px".into())
            ]
        );
        assert_eq!(
            physical("border-start-start-radius", "2px", false, mode).unwrap(),
            [("border-bottom-left-radius".into(), "2px".into())]
        );
        assert_eq!(WritingMode::parse("vertical-lr"), WritingMode::VerticalLr);
    }
}
