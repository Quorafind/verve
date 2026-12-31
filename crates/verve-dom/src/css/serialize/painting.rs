//! How the properties that paint and scroll are written back: images and gradients, shapes,
//! filters, shadows, and the lists of layers a background or a mask is.

use super::super::color_value::{self, Value};
use super::super::media::Environment;
use super::super::values::ROOT_FONT_SIZE;
use super::units::{angles_in_degrees, is_angle};
use super::{
    by_commas, by_slashes, in_order, is_keyword, is_zero, join, length_text, math, number_text,
    parts, percent, plain_number, position, sides_text, string_text, string_value,
};

/// `value`'s parts as `property` writes them, or `None` for a property written another way.
pub(super) fn specified(property: &str, parts: &[String]) -> Option<String> {
    let specified_color = |text: &str| color_value::parse(text).map(|c| colour(&c));
    match property {
        "scrollbar-color" => match parts {
            [auto] if auto.eq_ignore_ascii_case("auto") => Some("auto".to_owned()),
            [thumb, track] => Some(format!(
                "{} {}",
                specified_color(thumb)?,
                specified_color(track)?
            )),
            _ => None,
        },
        "background-image"
        | "mask-image"
        | "border-image-source"
        | "list-style-image"
        | "content" => {
            let writer = Writer {
                color: &specified_color,
                computed: false,
            };
            images(parts, writer)
        }
        "background-position" | "mask-position" => layers(parts, position),
        "background-position-x"
        | "background-position-y"
        | "scroll-margin-top"
        | "scroll-margin-right"
        | "scroll-margin-bottom"
        | "scroll-margin-left"
        | "scroll-padding-top"
        | "scroll-padding-right"
        | "scroll-padding-bottom"
        | "scroll-padding-left"
        | "offset-distance" => super::lengths(parts),
        "background-repeat" | "mask-repeat" => layers(parts, repeat_style),
        "background-size" | "mask-size" => layers(parts, layer_size),
        "box-shadow" | "text-shadow" => shadows(parts),
        "filter" | "backdrop-filter" => filters(parts),
        "clip-path" | "offset-path" | "shape-outside" | "object-view-box" => shape(parts),
        "border-block"
        | "border-block-start"
        | "border-block-end"
        | "border-inline"
        | "border-inline-start"
        | "border-inline-end" => border(parts),
        "border-block-color" | "border-inline-color" => pair(parts, |p| {
            specified_color(p).unwrap_or_else(|| p.to_owned())
        }),
        "border-block-width"
        | "border-inline-width"
        | "border-block-style"
        | "border-inline-style"
        | "scroll-snap-align" => pair(parts, length_text),
        "columns" => columns(parts),
        "overflow-clip-margin" => overflow_clip_margin(parts),
        "counter-reset" | "counter-set" => counters(parts, "0"),
        "counter-increment" => counters(parts, "1"),
        "offset-rotate" => offset_rotate(parts),
        _ => specified_keywords(property, parts),
    }
}

fn specified_keywords(property: &str, parts: &[String]) -> Option<String> {
    match property {
        "scroll-snap-type" => Some(
            join(parts)
                .to_ascii_lowercase()
                .trim_end_matches(" proximity")
                .to_owned(),
        ),
        "initial-letter" => match parts {
            [sink, size] if is_keyword(sink, &["drop", "raise"]) => {
                Some(format!("{size} {}", sink.to_ascii_lowercase()))
            }
            _ => None,
        },
        "text-box-edge" => Some(match join(parts).to_ascii_lowercase().as_str() {
            "text text" => "text".to_owned(),
            other => other.to_owned(),
        }),
        "list-style-type" => match parts {
            [one] => one
                .strip_prefix("symbols(symbolic ")
                .map(|rest| format!("symbols({rest}")),
            _ => None,
        },
        "grid-auto-flow" => {
            let text = in_order(parts, &[&["row", "column"], &["dense"]])?;
            Some(if text == "row dense" {
                "dense".to_owned()
            } else {
                text
            })
        }
        "contain" => in_order(
            parts,
            &[
                &["none", "strict", "content"],
                &["size", "inline-size"],
                &["layout"],
                &["style"],
                &["paint"],
            ],
        ),
        "text-decoration-line" => in_order(
            parts,
            &[
                &["none", "spelling-error", "grammar-error"],
                &["underline"],
                &["overline"],
                &["line-through"],
                &["blink"],
            ],
        ),
        "text-underline-position" => in_order(
            parts,
            &[&["auto", "from-font", "under"], &["left", "right"]],
        ),
        "scrollbar-gutter" => in_order(parts, &[&["auto", "stable"], &["both-edges"]]),
        _ => None,
    }
}

/// A shape as `getComputedStyle` writes it: the rectangles as the `inset()` they come to (CSS
/// Shapes 1 §3.1), a radius not below zero.
pub(super) fn computed_shape(parts: &[String]) -> Option<String> {
    let parts: Vec<String> = parts
        .iter()
        .map(|part| computed_rectangle(part).unwrap_or_else(|| part.clone()))
        .collect();
    shape(&parts)
}

fn computed_rectangle(part: &str) -> Option<String> {
    let (name, arguments) = call_parts(part)?;
    if matches!(name.as_str(), "circle" | "ellipse") {
        let at = arguments.iter().position(|p| p.eq_ignore_ascii_case("at"));
        let radii = at.unwrap_or(arguments.len());
        let words: Vec<String> = arguments
            .iter()
            .enumerate()
            .map(|(index, word)| match word.strip_prefix('-') {
                Some(size) if index < radii && !size.contains('(') => {
                    let unit = size.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
                    format!("0{unit}")
                }
                _ => word.clone(),
            })
            .collect();
        // Where its centre is, as distances from the corner.
        let words = match at {
            Some(at) => {
                let place = position(&words[at + 1..])?;
                let place = super::math::computed_position(&place, "horizontal-tb", "ltr")?;
                format!("{} at {place}", join(&words[..at]))
            }
            None => join(&words),
        };
        return Some(format!("{name}({})", words.trim_start()));
    }
    let round = arguments
        .iter()
        .position(|p| p.eq_ignore_ascii_case("round"));
    let (sides, radii) = arguments.split_at(round.unwrap_or(arguments.len()));
    // From the far edges: `100% - x - width`.
    let from_end = |lengths: &[&str]| {
        let zero = |length: &&&str| !is_zero(length);
        let less: String = lengths
            .iter()
            .filter(zero)
            .map(|length| format!(" - {length}"))
            .collect();
        folded(&format!("calc(100%{less})"))
    };
    let sides: Vec<&str> = sides.iter().map(String::as_str).collect();
    let (top, right, bottom, left) = match (name.as_str(), sides.as_slice()) {
        ("xywh", &[x, y, width, height]) => (
            y.to_owned(),
            from_end(&[x, width]),
            from_end(&[y, height]),
            x.to_owned(),
        ),
        ("rect", &[top, right, bottom, left]) => {
            let far = |side: &str| match side {
                "auto" => "0%".to_owned(),
                side => from_end(&[side]),
            };
            let near = |side: &str| if side == "auto" { "0%" } else { side }.to_owned();
            (near(top), far(right), far(bottom), near(left))
        }
        _ => return None,
    };
    let radii = if radii.is_empty() {
        String::new()
    } else {
        format!(" {}", join(radii))
    };
    Some(format!("inset({top} {right} {bottom} {left}{radii})"))
}

/// A `calc()` worked out as far as it can be without a box.
fn folded(text: &str) -> String {
    super::super::calc::math_text(
        text,
        ROOT_FONT_SIZE,
        ROOT_FONT_SIZE,
        &Environment::default(),
    )
    .unwrap_or_else(|| text.to_owned())
}

/// The images and gradients in `value` as `getComputedStyle` writes them: their colours worked
/// out, `current` for `currentcolor`, and their angles in degrees. `None` when it has none.
pub(crate) fn computed_images(value: &str, current: &str, dark: bool) -> Option<String> {
    if !value.contains("gradient(") && !value.contains("image-set(") {
        return None;
    }
    let computed_color =
        |text: &str| super::super::color::color_text_with_current(text, current, dark);
    let writer = Writer {
        color: &computed_color,
        computed: true,
    };
    images(&parts(value), writer).map(|text| angles_in_degrees(&text))
}

/// How the parts of an image are written.
#[derive(Clone, Copy)]
struct Writer<'a> {
    /// Writes a colour, `None` for what is none.
    color: &'a dyn Fn(&str) -> Option<String>,
    /// Whether resolutions are worked out to the canonical unit, `dppx`.
    computed: bool,
}

fn colour(value: &Value) -> String {
    color_value::specified_text(value)
}

/// Each comma-separated layer written by `one`.
fn layers(parts: &[String], one: fn(&[String]) -> Option<String>) -> Option<String> {
    let out: Option<Vec<String>> = by_commas(parts).into_iter().map(one).collect();
    Some(out?.join(", "))
}

/// Two values, the second left out when it is the first again.
fn pair(parts: &[String], one: impl Fn(&str) -> String) -> Option<String> {
    let out: Vec<String> = parts.iter().map(|p| one(p)).collect();
    Some(match out.as_slice() {
        [a, b] if a == b => a.clone(),
        _ => out.join(" "),
    })
}

/// `<repeat-style>`: the one-word form when there is one.
fn repeat_style(parts: &[String]) -> Option<String> {
    let lower = join(parts).to_ascii_lowercase();
    let words: Vec<&str> = lower.split(' ').collect();
    Some(match words.as_slice() {
        ["repeat", "no-repeat"] => "repeat-x".to_owned(),
        ["no-repeat", "repeat"] => "repeat-y".to_owned(),
        [a, b] if a == b => (*a).to_owned(),
        _ => lower,
    })
}

/// `<bg-size>`: a height of `auto` goes without saying.
fn layer_size(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| length_text(p)).collect();
    Some(match lower.as_slice() {
        [width, height] if height == "auto" => width.clone(),
        _ => lower.join(" "),
    })
}

/// The shadows of a `box-shadow`: each its colour, its lengths, and `inset`.
fn shadows(parts: &[String]) -> Option<String> {
    layers(parts, |shadow| {
        let (mut color, mut lengths, mut inset) = (None, Vec::new(), false);
        for part in shadow {
            if part.eq_ignore_ascii_case("inset") {
                inset = true;
            } else if part.eq_ignore_ascii_case("none") {
                return Some("none".to_owned());
            } else if let Some(value) = color_value::parse(part) {
                color = Some(colour(&value));
            } else {
                lengths.push(length_text(part));
            }
        }
        let out: Vec<String> = color
            .into_iter()
            .chain(lengths)
            .chain(inset.then(|| "inset".to_owned()))
            .collect();
        Some(out.join(" "))
    })
}

/// A border's width, style and colour in that order, its initial values left out.
fn border(parts: &[String]) -> Option<String> {
    const STYLES: &[&str] = &[
        "none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset",
        "outset",
    ];
    let (mut width, mut style, mut color) = (None, None, None);
    for part in parts {
        if is_keyword(part, STYLES) {
            style = Some(part.to_ascii_lowercase()).filter(|s| s != "none");
        } else if let Some(value) = color_value::parse(part) {
            color = Some(colour(&value)).filter(|c| c != "currentcolor");
        } else {
            width = Some(length_text(part)).filter(|w| w != "medium");
        }
    }
    let out: Vec<String> = [width, style, color].into_iter().flatten().collect();
    Some(if out.is_empty() {
        // Every part is its initial value: the width stands for them all.
        parts
            .iter()
            .find(|p| p.eq_ignore_ascii_case("none"))
            .map_or_else(|| "medium".to_owned(), |_| "none".to_owned())
    } else {
        out.join(" ")
    })
}

/// `columns`: the width, then the count, `auto` left out beside a value.
fn columns(parts: &[String]) -> Option<String> {
    let (mut width, mut count) = (None, None);
    let mut autos = 0;
    let whole = |part: &str| plain_number(part).is_some_and(|n| n.fract() == 0. && n > 0.);
    for part in parts {
        if part.eq_ignore_ascii_case("auto") {
            autos += 1;
        } else if whole(part) && count.is_none() {
            count = Some(part.clone());
        } else {
            width = Some(length_text(part));
        }
    }
    let out: Vec<String> = [width, count].into_iter().flatten().collect();
    (autos + out.len() == parts.len()).then(|| {
        if out.is_empty() {
            "auto".to_owned()
        } else {
            out.join(" ")
        }
    })
}

/// `overflow-clip-margin`: the box, unless it is the initial `padding-box`, and the length,
/// unless it is zero beside a box.
fn overflow_clip_margin(parts: &[String]) -> Option<String> {
    let is_box = |p: &&String| p.to_ascii_lowercase().ends_with("-box");
    let edge = parts
        .iter()
        .find(is_box)
        .map(|b| b.to_ascii_lowercase())
        .filter(|b| b != "padding-box");
    let length = parts.iter().find(|p| !is_box(p)).map(|p| length_text(p));
    Some(match (edge, length) {
        (Some(edge), Some(length)) if length != "0px" => format!("{edge} {length}"),
        (Some(edge), _) => edge,
        (None, length) => length.unwrap_or_else(|| "0px".to_owned()),
    })
}

/// The counters a list names, each with its number.
fn counters(parts: &[String], default: &str) -> Option<String> {
    if let [one] = parts
        && one.eq_ignore_ascii_case("none")
    {
        return Some("none".to_owned());
    }
    let mut out: Vec<String> = Vec::new();
    let mut named = false;
    for part in parts {
        let number = plain_number(part).is_some() || part.contains('(');
        if number {
            out.push(math(part).unwrap_or_else(|| part.clone()));
        } else {
            if named {
                out.push(default.to_owned());
            }
            out.push(part.clone());
        }
        named = !number;
    }
    if named {
        out.push(default.to_owned());
    }
    Some(out.join(" "))
}

/// `offset-rotate`: the keyword first, and an angle of zero left out beside it.
fn offset_rotate(parts: &[String]) -> Option<String> {
    let [a, b] = parts else {
        return None;
    };
    let (keyword, angle) = if is_keyword(a, &["auto", "reverse"]) {
        (a, b)
    } else {
        (b, a)
    };
    let keyword = keyword.to_ascii_lowercase();
    Some(if is_zero(angle) {
        keyword
    } else {
        format!("{keyword} {}", length_text(angle))
    })
}

// ─── Filters and shapes ─────────────────────────────────────────────────────────────────────

/// A function's lower-cased name and the parts of its arguments, or `None` for no function.
fn call_parts(part: &str) -> Option<(String, Vec<String>)> {
    let (name, rest) = part.split_once('(')?;
    if name.is_empty() {
        return None;
    }
    let inner = rest.strip_suffix(')')?;
    Some((name.to_ascii_lowercase(), parts(inner)))
}

fn filters(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for part in parts {
        let Some((name, arguments)) = call_parts(part).filter(|(name, _)| name != "url") else {
            out.push(if part.contains('(') {
                part.clone()
            } else {
                part.to_ascii_lowercase()
            });
            continue;
        };
        let text = match (name.as_str(), arguments.as_slice()) {
            ("drop-shadow", _) => shadows(&arguments)?,
            ("blur", [radius]) => length_text(radius),
            ("hue-rotate", [angle]) if is_zero(angle) && !is_angle(angle) => "0deg".to_owned(),
            ("hue-rotate", [angle]) => {
                let lower = angle.to_ascii_lowercase();
                match lower.strip_suffix("deg").and_then(plain_number) {
                    Some(degrees) => format!("{}deg", number_text(degrees)),
                    None => math(angle).unwrap_or(lower),
                }
            }
            (_, [amount]) => amount_text(&name, amount),
            _ => join(&arguments),
        };
        out.push(format!("{name}({text})"));
    }
    Some(out.join(" "))
}

/// `clip`: `rect()` with its four sides set apart by commas, which it may also be written without.
pub(super) fn clip(parts: &[String]) -> Option<String> {
    let [rect] = parts else {
        return None;
    };
    let (name, arguments) = call_parts(rect)?;
    let sides: Vec<String> = arguments
        .iter()
        .filter(|side| *side != ",")
        .map(|side| length_text(side))
        .collect();
    (name == "rect" && sides.len() == 4).then(|| format!("rect({})", sides.join(", ")))
}

/// The filters as `getComputedStyle` writes them.
pub(super) fn computed_filters(parts: &[String]) -> Option<String> {
    let whole: Vec<String> = parts
        .iter()
        .map(|part| whole_filter(part).unwrap_or_else(|| part.clone()))
        .collect();
    filters(&whole)
}

/// A filter function with its amount said, as a number or in degrees: `blur()` is `blur(0px)`,
/// `sepia(50%)` is `sepia(0.5)`. `None` for one that has nothing to work out.
fn whole_filter(part: &str) -> Option<String> {
    let (name, arguments) = call_parts(part)?;
    let amount = match (name.as_str(), arguments.as_slice()) {
        ("blur", []) => "0px".to_owned(),
        ("blur", [radius]) => radius.clone(),
        ("hue-rotate", []) => "0deg".to_owned(),
        ("hue-rotate", [angle]) => {
            let degrees = angles_in_degrees(angle);
            if degrees != *angle {
                degrees
            } else {
                let degrees =
                    f64::from(super::super::transform::parse_angle_rad(angle)?).to_degrees();
                format!("{}deg", number_text(degrees))
            }
        }
        (
            "brightness" | "contrast" | "saturate" | "grayscale" | "sepia" | "invert" | "opacity",
            arguments,
        ) => match arguments {
            [] => "1".to_owned(),
            [amount] => match percent(amount) {
                Some(percent) => number_text(percent / 100.),
                None => amount.clone(),
            },
            _ => return None,
        },
        _ => return None,
    };
    Some(format!("{name}({})", held_amount(&name, amount)))
}

/// `amount` held to what the filter function `name` takes: none is below zero but an angle, and
/// those that are a share of an effect go no further than the whole of it.
pub(in crate::css) fn held_amount(name: &str, amount: String) -> String {
    let most = match name.to_ascii_lowercase().as_str() {
        "blur" | "brightness" | "contrast" | "saturate" => f64::INFINITY,
        "grayscale" | "sepia" | "invert" | "opacity" => 1.,
        _ => return amount,
    };
    let unit =
        amount.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'));
    match amount[..amount.len() - unit.len()].parse::<f64>() {
        Ok(n) if n < 0. => format!("0{unit}"),
        Ok(n) if n > most && unit.is_empty() => "1".to_owned(),
        _ => amount,
    }
}

/// A filter's amount: those a whole effect is the most of go no further than it.
fn amount_text(name: &str, amount: &str) -> String {
    let capped = matches!(name, "grayscale" | "sepia" | "invert" | "opacity");
    if let Some(number) = plain_number(amount) {
        return number_text(if capped { number.min(1.) } else { number });
    }
    if let Some(number) = percent(amount) {
        return format!(
            "{}%",
            number_text(if capped { number.min(100.) } else { number })
        );
    }
    length_text(amount)
}

/// A shape and the box it is in, `border-box` left out beside a shape.
fn shape(parts: &[String]) -> Option<String> {
    let mut shape = None;
    let mut edge = None;
    for part in parts {
        if part.contains('(') {
            shape = Some(shape_function(part)?);
        } else {
            edge = Some(part.to_ascii_lowercase());
        }
    }
    Some(match (shape, edge) {
        (Some(shape), Some(edge)) if edge != "border-box" => format!("{shape} {edge}"),
        (Some(shape), _) => shape,
        (None, edge) => edge?,
    })
}

fn shape_function(part: &str) -> Option<String> {
    let (name, arguments) = call_parts(part)?;
    let text = match name.as_str() {
        "inset" | "xywh" | "rect" => {
            let round = arguments
                .iter()
                .position(|p| p.eq_ignore_ascii_case("round"));
            let (offsets, radii) = match round {
                Some(at) => (&arguments[..at], Some(&arguments[at + 1..])),
                None => (&arguments[..], None),
            };
            let offsets: Vec<String> = offsets.iter().map(|p| length_text(p)).collect();
            let offsets = if name == "inset" {
                collapsed(&offsets)?
            } else {
                offsets.join(" ")
            };
            match radii.map(radius_text) {
                Some(radii) if radii.as_deref() != Some("0px") => {
                    format!("{offsets} round {}", radii?)
                }
                _ => offsets,
            }
        }
        "circle" | "ellipse" => {
            let at = arguments.iter().position(|p| p.eq_ignore_ascii_case("at"));
            let (radii, place) = match at {
                Some(at) => (&arguments[..at], Some(&arguments[at + 1..])),
                None => (&arguments[..], None),
            };
            let mut out: Vec<String> = radii.iter().map(|p| length_text(p)).collect();
            if out.iter().all(|r| r == "closest-side") {
                out.clear();
            }
            if let Some(place) = place {
                out.push(format!("at {}", position(place)?));
            }
            out.join(" ")
        }
        "polygon" => {
            let points: Vec<String> = by_commas(&arguments)
                .into_iter()
                .map(|point| {
                    let point: Vec<String> = point.iter().map(|p| length_text(p)).collect();
                    point.join(" ")
                })
                .filter(|point| point != "nonzero")
                .collect();
            points.join(", ")
        }
        "path" => {
            let pieces: Vec<String> = arguments
                .iter()
                .filter(|p| *p != ",")
                .map(|p| {
                    string_value(p).map_or_else(|| p.to_ascii_lowercase(), |s| string_text(&s))
                })
                .filter(|p| p != "nonzero")
                .collect();
            pieces.join(", ")
        }
        "shape" => shape_commands(&arguments),
        "ray" => ray(&arguments)?,
        _ => return Some(part.to_owned()),
    };
    Some(format!("{name}({text})"))
}

/// The commands of a `shape()`, the defaults of an arc (`small`, `ccw`, no turn) and the
/// `nonzero` rule left out.
fn shape_commands(arguments: &[String]) -> String {
    let commands: Vec<String> = by_commas(arguments)
        .into_iter()
        .enumerate()
        .map(|(index, command)| {
            let mut words: Vec<String> = command.iter().map(|p| length_text(p)).collect();
            if index == 0 {
                words.retain(|w| w != "nonzero");
            }
            // A control point is measured from the corner of the box, and that of a command that
            // goes `by` a distance from where it starts, until it says otherwise.
            if index > 0 {
                let default = if words.get(1).is_some_and(|w| w == "by") {
                    "start"
                } else {
                    "origin"
                };
                while let Some(at) = words
                    .windows(2)
                    .position(|pair| pair[0] == "from" && pair[1] == default)
                {
                    words.drain(at..at + 2);
                }
            }
            if words.first().is_some_and(|w| w == "arc") {
                words.retain(|w| w != "small" && w != "ccw");
                let turn = words.iter().position(|w| w == "rotate");
                let turn: Vec<String> = turn
                    .map(|at| words.drain(at..(at + 2).min(words.len())).collect())
                    .unwrap_or_default();
                for flag in ["cw", "large"] {
                    if let Some(at) = words.iter().position(|w| w == flag) {
                        let flag = words.remove(at);
                        words.push(flag);
                    }
                }
                if turn.get(1).is_some_and(|angle| !is_zero(angle)) {
                    words.extend(turn);
                }
            }
            words.join(" ")
        })
        .collect();
    commands.join(", ")
}

/// `ray()`: the angle, the size unless it is `closest-side`, `contain`, and where it starts.
fn ray(arguments: &[String]) -> Option<String> {
    let at = arguments.iter().position(|p| p.eq_ignore_ascii_case("at"));
    let (words, place) = match at {
        // What is not a part of the position goes on after it.
        Some(at) => {
            let mut end = at + 1;
            while arguments.get(end).is_some_and(|p| {
                !is_angle(p)
                    && !p.eq_ignore_ascii_case("contain")
                    && !p.contains("-side")
                    && !p.contains("-corner")
                    && !p.eq_ignore_ascii_case("sides")
            }) {
                end += 1;
            }
            let mut words = arguments[..at].to_vec();
            words.extend_from_slice(&arguments[end..]);
            (words, Some(&arguments[at + 1..end]))
        }
        None => (arguments.to_vec(), None),
    };
    let mut out = Vec::new();
    out.extend(
        words
            .iter()
            .find(|p| is_angle(p) || p.contains('('))
            .map(|p| length_text(p)),
    );
    out.extend(
        words
            .iter()
            .map(|p| p.to_ascii_lowercase())
            .find(|p| p.ends_with("-corner") || p == "farthest-side" || p == "sides"),
    );
    if words.iter().any(|p| p.eq_ignore_ascii_case("contain")) {
        out.push("contain".to_owned());
    }
    if let Some(place) = place {
        out.push(format!("at {}", position(place)?));
    }
    Some(out.join(" "))
}

/// One to four sides, the ones opposite each other written once.
fn collapsed(sides: &[String]) -> Option<String> {
    let at = |index: usize| sides.get(index).map(String::as_str);
    let top = at(0)?;
    let right = at(1).unwrap_or(top);
    let bottom = at(2).unwrap_or(top);
    let left = at(3).unwrap_or(right);
    Some(sides_text([top, right, bottom, left]))
}

/// `<'border-radius'>`: the horizontal radii, and the vertical ones when they are others.
fn radius_text(radii: &[String]) -> Option<String> {
    let halves: Option<Vec<String>> = by_slashes(radii)
        .into_iter()
        .map(|half| collapsed(&half.iter().map(|p| length_text(p)).collect::<Vec<_>>()))
        .collect();
    let halves = halves?;
    Some(match halves.as_slice() {
        [horizontal, vertical] if horizontal != vertical => format!("{horizontal} / {vertical}"),
        [horizontal, ..] => horizontal.clone(),
        [] => return None,
    })
}

// ─── Images ─────────────────────────────────────────────────────────────────────────────────

/// A value with images in it, each written as `color` writes the colours of its gradients.
fn images(parts: &[String], writer: Writer) -> Option<String> {
    let out: Option<Vec<String>> = parts
        .iter()
        .map(|part| {
            if part.eq_ignore_ascii_case("none") {
                return Some("none".to_owned());
            }
            image(part, writer).or_else(|| Some(part.clone()))
        })
        .collect();
    Some(join(&out?))
}

/// One image function written back, or `None` for what is written as it is.
fn image(part: &str, writer: Writer) -> Option<String> {
    let (name, arguments) = call_parts(part)?;
    if name.ends_with("gradient") && !name.starts_with('-') {
        return gradient(&name, &arguments, writer);
    }
    if matches!(name.as_str(), "image-set" | "-webkit-image-set") {
        return image_set(&arguments, writer);
    }
    None
}

/// `image-set()`: every image a `url()` or a function, with its resolution, `1x` when it has
/// none, and its type.
fn image_set(arguments: &[String], writer: Writer) -> Option<String> {
    let options: Option<Vec<String>> = by_commas(arguments)
        .into_iter()
        .map(|option| {
            let first = option.first()?;
            let image = match string_value(first) {
                Some(address) => format!("url({})", string_text(&address)),
                None => image(first, writer).unwrap_or_else(|| first.clone()),
            };
            let (mut resolution, mut kind) = (None, None);
            for part in &option[1..] {
                if part.to_ascii_lowercase().starts_with("type(") {
                    kind = Some(part.clone());
                } else {
                    resolution = Some(math(part).unwrap_or_else(|| part.to_ascii_lowercase()));
                }
            }
            let resolution = resolution.unwrap_or_else(|| "1x".to_owned());
            let resolution = if writer.computed {
                dots_per_pixel(&resolution).unwrap_or(resolution)
            } else {
                resolution
            };
            let mut out = format!("{image} {resolution}");
            if let Some(kind) = kind {
                out.push(' ');
                out.push_str(&kind);
            }
            Some(out)
        })
        .collect();
    Some(format!("image-set({})", options?.join(", ")))
}

/// A resolution in `dppx`, none below zero.
fn dots_per_pixel(text: &str) -> Option<String> {
    let text = text
        .strip_prefix("calc(")
        .and_then(|inner| inner.strip_suffix(')'))
        .unwrap_or(text);
    let unit = text.find(|c: char| c.is_ascii_alphabetic() && c != 'e')?;
    let (number, unit) = text.split_at(unit);
    let dots: f64 = number.trim().parse().ok()?;
    let dots = match unit {
        "x" | "dppx" => dots,
        "dpi" => dots / 96.,
        "dpcm" => dots * 2.54 / 96.,
        _ => return None,
    };
    Some(format!("{}dppx", number_text(dots.max(0.))))
}

/// A gradient (CSS Images 4 §3) as Chromium writes it: its shape or line and where it is, all
/// left out when they are the default, the space it is worked out in, and its stops.
fn gradient(name: &str, arguments: &[String], writer: Writer) -> Option<String> {
    let segments = by_commas(arguments);
    let first = *segments.first()?;
    let prelude = first
        .first()
        .is_some_and(|part| color_value::parse(part).is_none());
    let (before, stops) = if prelude {
        (first, &segments[1..])
    } else {
        (&first[..0], &segments[..])
    };
    let (space, before) = without_space(before);
    let mut out: Vec<String> = Vec::new();
    if name.contains("linear") {
        out.extend(line(&before));
    } else {
        let at = before.iter().position(|p| p.eq_ignore_ascii_case("at"));
        let end = at.unwrap_or(before.len());
        if name.contains("radial") {
            out.extend(ending_shape(&before[..end]));
        } else if let Some(angle) = before[..end].get(1)
            && !is_zero(angle)
        {
            out.push(format!("from {}", length_text(angle)));
        }
        if let Some(at) = at {
            let mut place = position(&before[at + 1..])?;
            if writer.computed
                && let Some(from_start) =
                    super::math::computed_position(&place, "horizontal-tb", "ltr")
            {
                place = from_start;
            }
            if !matches!(
                place.as_str(),
                "center center" | "50% 50%" | "center 50%" | "50% center"
            ) {
                out.push(format!("at {place}"));
            }
        }
    }
    let legacy = stops
        .iter()
        .filter_map(|stop| color_value::parse(stop.first()?))
        .all(|color| color.is_legacy());
    // What the colours are mixed in when nothing says so is not written.
    let default = if legacy { "srgb" } else { "oklab" };
    out.extend(
        space
            .filter(|space| space != default)
            .map(|space| format!("in {space}")),
    );
    let mut pieces: Vec<String> = Vec::new();
    if !out.is_empty() {
        pieces.push(out.join(" "));
    }
    let angular = name.contains("conic");
    for stop in stops {
        let (first, places) = stop.split_first()?;
        let place = |text: &str| {
            if angular && text == "0" {
                "0deg".to_owned()
            } else {
                length_text(text)
            }
        };
        let Some(color) = (writer.color)(first) else {
            if color_value::parse(first).is_some() {
                return None;
            }
            pieces.push(place(first));
            continue;
        };
        if places.is_empty() {
            pieces.push(color);
        } else {
            // A colour at two places is two stops.
            pieces.extend(places.iter().map(|p| format!("{color} {}", place(p))));
        }
    }
    Some(format!("{name}({})", pieces.join(", ")))
}

/// The space `in …` names, as it is written, and the parts without it.
fn without_space(parts: &[String]) -> (Option<String>, Vec<String>) {
    let Some(at) = parts.iter().position(|p| p.eq_ignore_ascii_case("in")) else {
        return (None, parts.to_vec());
    };
    let mut end = at + 2;
    let mut space = parts
        .get(at + 1)
        .map(|space| space.to_ascii_lowercase())
        .unwrap_or_default();
    if space == "xyz" {
        space.push_str("-d65");
    }
    if parts
        .get(at + 3)
        .is_some_and(|word| word.eq_ignore_ascii_case("hue"))
    {
        end = at + 4;
        if !parts[at + 2].eq_ignore_ascii_case("shorter") {
            space.push_str(&format!(" {} hue", parts[at + 2].to_ascii_lowercase()));
        }
    }
    let mut rest = parts[..at].to_vec();
    rest.extend_from_slice(parts.get(end..).unwrap_or_default());
    (Some(space), rest)
}

/// A linear gradient's line: `to left top`, or its angle; nothing for the default, down.
fn line(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    match lower.as_slice() {
        [to, side] if to == "to" => (side != "bottom").then(|| format!("to {side}")),
        [to, a, b] if to == "to" => Some(if matches!(a.as_str(), "top" | "bottom") {
            format!("to {b} {a}")
        } else {
            format!("to {a} {b}")
        }),
        [angle] => {
            if plain_number(angle) == Some(0.) {
                return Some("0deg".to_owned());
            }
            (angles_in_degrees(angle) != "180deg").then(|| length_text(angle))
        }
        _ => None,
    }
}

/// A radial gradient's shape and size, what the rest already says left out.
fn ending_shape(parts: &[String]) -> Option<String> {
    let mut circle = false;
    let mut sizes = Vec::new();
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "circle" => circle = true,
            "ellipse" => {}
            _ => sizes.push(length_text(part)),
        }
    }
    let extent = sizes
        .first()
        .is_none_or(|size| size.ends_with("-side") || size.ends_with("-corner"));
    let mut out = Vec::new();
    if circle && extent {
        out.push("circle".to_owned());
    }
    out.extend(sizes.into_iter().filter(|size| size != "farthest-corner"));
    (!out.is_empty()).then(|| out.join(" "))
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn hue_rotate_serializes_decimal_degrees() {
        assert_eq!(
            filters(&["hue-rotate(10.0deg)".to_owned()]).as_deref(),
            Some("hue-rotate(10deg)")
        );
        assert_eq!(
            filters(&["hue-rotate(-10.0deg)".to_owned()]).as_deref(),
            Some("hue-rotate(-10deg)")
        );
        assert_eq!(
            filters(&["hue-rotate(0)".to_owned()]).as_deref(),
            Some("hue-rotate(0deg)")
        );
    }
}
