//! What the two ends of an animation are before anything moves between them (Web Animations 1
//! §5.2, "computed value"): a position as distances from the corner, a shape as the `inset()` it
//! comes to, a filter with the amount it leaves out, and two lists of layers made as long as each
//! other. Interpolation, composition, and the question whether a value moves at all ask it here,
//! so that they agree.

use std::borrow::Cow;

use super::super::syntax::{css_words, function_parts, split_trimmed};
use super::super::{computed_edge, computed_position, computed_text};

/// The properties a `none` of is the start of any list: each function in the other one moves
/// from what does nothing. `none` is no more than a keyword everywhere else.
pub(super) fn moves_from_none(property: &str) -> bool {
    matches!(
        property,
        "transform"
            | "translate"
            | "rotate"
            | "scale"
            | "filter"
            | "backdrop-filter"
            | "box-shadow"
            | "text-shadow"
    )
}

/// Whether one of two values of `property` is one nothing moves to or from: a `none` that is only
/// a keyword, a filter that is somewhere else (`url()`), a circle as large as its box lets it be.
pub(super) fn never_moves(property: &str, from: &str, to: &str) -> bool {
    [from, to].iter().any(|value| {
        if value.eq_ignore_ascii_case("none") {
            !moves_from_none(property)
        } else if is_filter(property) {
            value.contains("url(")
        } else {
            is_shape(property) && has_keyword_radius(value)
        }
    })
}

fn is_filter(property: &str) -> bool {
    matches!(property, "filter" | "backdrop-filter")
}

/// Whether `shape` is a `circle()` or an `ellipse()` whose radii are not lengths; it is
/// `closest-side` that one without any has.
fn has_keyword_radius(shape: &str) -> bool {
    css_words(shape).into_iter().any(|word| {
        function_parts(word).is_some_and(|(name, arguments)| {
            (name.eq_ignore_ascii_case("circle") || name.eq_ignore_ascii_case("ellipse"))
                && css_words(arguments)
                    .into_iter()
                    .take_while(|w| !w.eq_ignore_ascii_case("at"))
                    .try_fold(0, |radii, w| {
                        (!w.ends_with("-side") && !w.ends_with("-corner")).then_some(radii + 1)
                    })
                    .is_none_or(|radii| radii == 0)
        })
    })
}

/// `value` of `property` as computed, where that is not how it is written.
pub(super) fn computed<'a>(property: &str, value: &'a str) -> Cow<'a, str> {
    let value = value.trim();
    let text = match property {
        "background-position" | "mask-position" | "object-position" | "perspective-origin" => {
            each_layer(value, |layer| {
                computed_position(layer, "horizontal-tb", "ltr")
            })
        }
        "background-position-x" | "background-position-y" => {
            let axis = &property["background-position-".len()..];
            each_layer(value, |layer| {
                computed_edge(layer, axis, "horizontal-tb", "ltr")
            })
        }
        "clip-path" | "shape-outside" | "offset-path" if value.contains('(') => {
            computed_text(property, value)
        }
        "clip" | "filter" | "backdrop-filter" => computed_text(property, value),
        "border-spacing" => match css_words(value).as_slice() {
            [one] => Some(format!("{one} {one}")),
            _ => None,
        },
        _ if property.ends_with("-width") => match value.to_ascii_lowercase().as_str() {
            "thin" => Some("1px".to_owned()),
            "medium" => Some("3px".to_owned()),
            "thick" => Some("5px".to_owned()),
            _ => None,
        },
        _ => None,
    };
    text.map_or(Cow::Borrowed(value), Cow::Owned)
}

fn each_layer(value: &str, computed: impl Fn(&str) -> Option<String>) -> Option<String> {
    let layers: Option<Vec<String>> = split_trimmed(value, ',')
        .into_iter()
        .map(computed)
        .collect();
    Some(layers?.join(", "))
}

/// Whether `property` at one of the ends is still written as it is on the way: lists of layers
/// have as many layers there, and a filter's amount is held to what it can be.
pub(super) fn is_alike_at_the_ends(property: &str) -> bool {
    is_layered(property) || is_shape(property) || is_filter(property)
}

fn is_shape(property: &str) -> bool {
    matches!(property, "clip-path" | "shape-outside" | "offset-path")
}

fn is_layered(property: &str) -> bool {
    matches!(
        property,
        "background-position"
            | "background-position-x"
            | "background-position-y"
            | "background-size"
            | "mask-position"
            | "mask-size"
    )
}

/// Two values of `property` with what one says and the other leaves out said in both, so that
/// their parts line up. `None` when they do as they are, or never will.
/// Where the two only choose one of two ways (the sweep of an arc), `t` says which it is.
pub(super) fn alike(property: &str, from: &str, to: &str, t: f32) -> Option<(String, String)> {
    if is_shape(property) {
        alike_shapes(from, to).or_else(|| alike_arcs(from, to, t))
    } else if is_layered(property) {
        repeated(from, to)
    } else {
        None
    }
}

/// Two shapes of one function: the `inset()` with its four sides and, if either is rounded, its
/// eight radii; the `circle()` or `ellipse()` with its radii and, if either has one, its centre.
fn alike_shapes(from: &str, to: &str) -> Option<(String, String)> {
    let split = |value| {
        let words = css_words(value);
        let (name, arguments) = function_parts(words.first()?)?;
        Some((name, css_words(arguments), words[1..].join(" ")))
    };
    let ((name, a, edge), (other, b, other_edge)) = (split(from)?, split(to)?);
    if !name.eq_ignore_ascii_case(other) || edge != other_edge {
        return None;
    }
    let divided = |list: &[&str], word: &str| {
        let at = list.iter().position(|w| w.eq_ignore_ascii_case(word));
        let end = at.unwrap_or(list.len());
        let after: Vec<&str> = list.iter().skip(end + 1).copied().collect();
        (list[..end].join(" "), at.map(|_| after.join(" ")))
    };
    let four = |sides: &str| {
        let sides = css_words(sides);
        let at = |index: usize, otherwise: usize| sides.get(index).or(sides.get(otherwise));
        let top = sides.first().copied().unwrap_or("0px");
        let right = at(1, 0).copied().unwrap_or(top);
        let bottom = at(2, 0).copied().unwrap_or(top);
        let left = sides.get(3).copied().unwrap_or(right);
        format!("{top} {right} {bottom} {left}")
    };
    let whole = |list: &[&str], both: bool| match name.to_ascii_lowercase().as_str() {
        "inset" => {
            let (sides, radii) = divided(list, "round");
            let sides = four(&sides);
            if !both {
                return Some(sides);
            }
            let radii = radii.unwrap_or_else(|| "0px".to_owned());
            let (across, down) = radii.split_once('/').unwrap_or((&radii, &radii));
            Some(format!("{sides} round {} / {}", four(across), four(down)))
        }
        "circle" | "ellipse" => {
            let (radii, centre) = divided(list, "at");
            let centre = centre.unwrap_or_else(|| "50% 50%".to_owned());
            Some(if both {
                format!("{radii} at {centre}")
            } else {
                radii
            })
        }
        _ => None,
    };
    let either = [&a, &b]
        .iter()
        .any(|list| list.iter().any(|w| matches!(*w, "round" | "at")));
    let written = |arguments: String| format!("{name}({arguments}) {edge}").trim_end().to_owned();
    Some((written(whole(&a, either)?), written(whole(&b, either)?)))
}

/// Two `shape()`s with an `arc` in them: which way round each goes (`cw`) and whether it is the
/// `large` one is a 0 or a 1 that moves as a number does, and anything over 0 is a yes; the
/// turn is said on both sides.
fn alike_arcs(from: &str, to: &str, t: f32) -> Option<(String, String)> {
    let split = |value| {
        let words = css_words(value);
        let [shape] = words.as_slice() else {
            return None;
        };
        let (name, arguments) = function_parts(shape)?;
        (name.eq_ignore_ascii_case("shape") && arguments.contains("arc "))
            .then(|| split_trimmed(arguments, ','))
    };
    let (a, b) = (split(from)?, split(to)?);
    if a.len() != b.len() {
        return None;
    }
    let mut out = (Vec::new(), Vec::new());
    for (a, b) in a.into_iter().zip(b) {
        let (mut left, mut right) = (css_words(a), css_words(b));
        if left.first() != Some(&"arc") || right.first() != Some(&"arc") {
            out.0.push(a.to_owned());
            out.1.push(b.to_owned());
            continue;
        }
        let mut flags = String::new();
        for flag in ["cw", "large"] {
            let said = |words: &mut Vec<&str>| {
                let count = words.len();
                words.retain(|w| *w != flag);
                f32::from(u8::from(words.len() < count))
            };
            let (a, b) = (said(&mut left), said(&mut right));
            if a + (b - a) * t > 0. {
                flags.push(' ');
                flags.push_str(flag);
            }
        }
        let turned = left.contains(&"rotate") || right.contains(&"rotate");
        let written = |mut words: Vec<&str>| {
            let turn = match words.iter().position(|w| *w == "rotate") {
                Some(at) => words.drain(at..).collect::<Vec<_>>().join(" "),
                None => "rotate 0deg".to_owned(),
            };
            let turn = if turned {
                format!(" {turn}")
            } else {
                String::new()
            };
            format!("{}{flags}{turn}", words.join(" "))
        };
        out.0.push(written(left));
        out.1.push(written(right));
    }
    let whole = |commands: Vec<String>| format!("shape({})", commands.join(", "));
    Some((whole(out.0), whole(out.1)))
}

/// Two lists of layers that are not as long as each other, each repeated until
/// they are (the least common multiple of the two): the shorter one is used again and again for
/// the layers it says nothing of. `None` when there is nothing to repeat.
fn repeated(from: &str, to: &str) -> Option<(String, String)> {
    /// More layers than this are not worth the text of them.
    const MOST: usize = 256;
    let (a, b) = (split_trimmed(from, ','), split_trimmed(to, ','));
    if a.len() == b.len() || a.is_empty() || b.is_empty() {
        return None;
    }
    let count = a.len() / common_divisor(a.len(), b.len()) * b.len();
    if count > MOST {
        return None;
    }
    let long = |list: &[&str]| {
        let layers: Vec<&str> = list.iter().copied().cycle().take(count).collect();
        layers.join(", ")
    };
    Some((long(&a), long(&b)))
}

fn common_divisor(a: usize, b: usize) -> usize {
    if b == 0 { a } else { common_divisor(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_are_computed_before_they_move() {
        for (property, value, want) in [
            (
                "background-position",
                "right 20px top",
                "calc(100% - 20px) 0%",
            ),
            ("background-position-x", "right, left 1px", "100%, 1px"),
            ("border-spacing", "3px", "3px 3px"),
            ("outline-width", "thick", "5px"),
            (
                "filter",
                "blur() sepia(50%) opacity(300%)",
                "blur(0px) sepia(0.5) opacity(1)",
            ),
            ("filter", "hue-rotate(100grad)", "hue-rotate(90deg)"),
            ("color", " red ", "red"),
        ] {
            assert_eq!(computed(property, value), want, "{property}: {value}");
        }
    }

    #[test]
    fn values_are_made_alike_before_they_move() {
        assert_eq!(
            alike("background-size", "1px, 2px", "3px, 4px, 5px", 0.5),
            Some((
                "1px, 2px, 1px, 2px, 1px, 2px".to_owned(),
                "3px, 4px, 5px, 3px, 4px, 5px".to_owned()
            ))
        );
        assert_eq!(alike("background-size", "1px, 2px", "3px, 4px", 0.5), None);
        assert_eq!(
            alike("clip-path", "inset(1px)", "inset(2px 3px round 4px)", 0.5),
            Some((
                "inset(1px 1px 1px 1px round 0px 0px 0px 0px / 0px 0px 0px 0px)".to_owned(),
                "inset(2px 3px 2px 3px round 4px 4px 4px 4px / 4px 4px 4px 4px)".to_owned()
            ))
        );
        assert_eq!(
            alike("clip-path", "circle(4px)", "circle(5px at 1px 2px)", 0.5),
            Some((
                "circle(4px at 50% 50%)".to_owned(),
                "circle(5px at 1px 2px)".to_owned()
            ))
        );
        assert_eq!(
            alike(
                "clip-path",
                "shape(from 0px 0px, arc to 1px 1px of 2px large)",
                "shape(from 0px 0px, arc to 1px 1px of 2px cw rotate 9deg)",
                0.5
            ),
            Some((
                "shape(from 0px 0px, arc to 1px 1px of 2px cw large rotate 0deg)".to_owned(),
                "shape(from 0px 0px, arc to 1px 1px of 2px cw large rotate 9deg)".to_owned()
            ))
        );
        for (property, from, to, want) in [
            ("clip-path", "circle()", "circle(5px)", true),
            (
                "clip-path",
                "circle(farthest-side at 1px 1px)",
                "circle(5px)",
                true,
            ),
            ("clip-path", "circle(1px at 1px 1px)", "circle(5px)", false),
            ("filter", "none", "blur(1px)", false),
            ("filter", "url(#a)", "blur(1px)", true),
            ("clip", "none", "rect(1px, 1px, 1px, 1px)", true),
        ] {
            assert_eq!(never_moves(property, from, to), want, "{property}: {from}");
        }
        assert_eq!(alike("clip-path", "circle()", "inset(1px)", 0.5), None);
        assert_eq!(alike("box-shadow", "none", "1px 1px, 2px 2px", 0.5), None);
    }
}
