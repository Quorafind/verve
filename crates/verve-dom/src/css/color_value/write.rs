//! Colours written back as specified values (`style.color`): numbers, channels and alpha
//! as browsers write them.

use super::convert::convert;
use super::{Color, HueMethod, Mix, Notation, Relative, Space, Term, Value, Weight};

/// A number as browsers write it in a colour: six significant digits, no exponent, no `-0`.
pub(crate) fn number_text(value: f64) -> String {
    if value.is_nan() {
        return "0".into();
    }
    if value.is_infinite() {
        return if value > 0. {
            "calc(infinity)".into()
        } else {
            "calc(-infinity)".into()
        };
    }
    // Below the sixth decimal is the noise of the conversions, not a colour's own.
    if value.abs() < 5e-7 {
        return "0".into();
    }
    let magnitude = value.abs().log10().floor() as i32 + 1;
    let decimals = (6 - magnitude).clamp(0, 15) as usize;
    let mut text = format!("{value:.decimals$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" { "0".into() } else { text }
}

fn alpha_suffix(alpha: Option<f64>) -> String {
    match alpha {
        Some(a) if a >= 1. => String::new(),
        Some(a) => format!(" / {}", number_text(a)),
        None => " / none".into(),
    }
}

fn legacy_alpha_text(alpha: f64) -> String {
    let byte = (alpha * 255.).round();
    if (alpha - byte / 255.).abs() < 1e-12 {
        for scale in [100., 1000.] {
            let rounded = (alpha * scale).round() / scale;
            if (rounded * 255.).round() == byte {
                return number_text(rounded);
            }
        }
    }
    number_text(alpha)
}

/// `rgb(r, g, b)` or `rgba(r, g, b, a)`, channels rounded to bytes.
pub(super) fn legacy_rgb([r, g, b]: [f64; 3], alpha: f64) -> String {
    let byte = |v: f64| {
        if v.is_nan() {
            0
        } else {
            // A half that fell short in the arithmetic before it is still a half.
            (v * 255. + 1e-4).round().clamp(0., 255.) as u8
        }
    };
    if alpha >= 1. {
        format!("rgb({}, {}, {})", byte(r), byte(g), byte(b))
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            byte(r),
            byte(g),
            byte(b),
            legacy_alpha_text(alpha)
        )
    }
}

/// A colour written in its own space's function: `lab(…)`, `hsl(…)`, `color(srgb …)`.
pub(super) fn modern_text(color: &Color) -> String {
    modern_text_with(color, &[None, None, None, None])
}

/// [`modern_text`], with the channels and alpha given in `math` written as they are.
fn modern_text_with(color: &Color, math: &[Option<String>; 4]) -> String {
    let hue = color.space.hue();
    let percent = matches!(color.space, Space::Hsl | Space::Hwb);
    let texts: Vec<String> = color
        .channels
        .iter()
        .enumerate()
        .map(|(at, value)| {
            if let Some(text) = &math[at] {
                return text.clone();
            }
            let Some(value) = value else {
                return "none".into();
            };
            if hue == Some(at) {
                let turned = if value.is_finite() {
                    value.rem_euclid(360.)
                } else {
                    0.
                };
                return number_text(turned);
            }
            if percent {
                format!("{}%", number_text(*value))
            } else {
                number_text(*value)
            }
        })
        .collect();
    let alpha = match &math[3] {
        Some(text) => format!(" / {text}"),
        None => alpha_suffix(color.alpha),
    };
    let channels = texts.join(" ");
    match color.space {
        Space::Hsl | Space::Hwb | Space::Lab | Space::Lch | Space::Oklab | Space::Oklch => {
            format!("{}({channels}{alpha})", color.space.name())
        }
        space => format!("color({} {channels}{alpha})", space.name()),
    }
}

/// A colour of the sRGB notations as `rgb()`, or in `color(srgb …)` / its own function when it
/// leaves a channel out, which `rgb()` cannot say.
pub(super) fn legacy_text(color: &Color, notation: Notation) -> String {
    if color.has_none() {
        return match notation {
            Notation::Rgb => modern_text(&Color {
                space: Space::Srgb,
                ..*color
            }),
            _ => modern_text(color),
        };
    }
    let rgb = convert(
        color.space,
        Space::Srgb,
        color.channels.map(|c| c.unwrap_or(0.)),
    );
    legacy_rgb(rgb, color.alpha.unwrap_or(0.))
}

/// The specified value of a colour, as `style.color` answers it.
pub(crate) fn specified_text(value: &Value) -> String {
    match value {
        Value::Absolute(color, Notation::Modern) => modern_text(color),
        Value::Absolute(color, notation) => legacy_text(color, *notation),
        Value::Calc(color, math) => modern_text_with(color, math),
        Value::Alpha(base, alpha) => {
            format!(
                "alpha(from {} / {})",
                specified_text(base),
                term_text(alpha)
            )
        }
        Value::Contrast(base) => format!("contrast-color({})", specified_text(base)),
        Value::Layers(blend, layers) => {
            let layers: Vec<String> = layers.iter().map(specified_text).collect();
            match blend {
                Some(blend) => format!("color-layers({blend}, {})", layers.join(", ")),
                None => format!("color-layers({})", layers.join(", ")),
            }
        }
        Value::Named(name, _) => (*name).to_owned(),
        Value::Transparent => "transparent".into(),
        Value::CurrentColor => "currentcolor".into(),
        Value::System(name) => name.to_ascii_lowercase(),
        Value::LightDark(light, dark) => {
            format!(
                "light-dark({}, {})",
                specified_text(light),
                specified_text(dark)
            )
        }
        Value::Mix(mix) => mix_text(mix),
        Value::Relative(relative) => relative_text(relative),
    }
}

fn mix_text(mix: &Mix) -> String {
    let mut out = String::from("color-mix(");
    if let Some(space) = mix
        .space
        .filter(|s| *s != Space::Oklab || mix.hue != HueMethod::Shorter)
    {
        out.push_str("in ");
        out.push_str(space.name());
        let method = match mix.hue {
            HueMethod::Shorter => "",
            HueMethod::Longer => " longer hue",
            HueMethod::Increasing => " increasing hue",
            HueMethod::Decreasing => " decreasing hue",
        };
        out.push_str(method);
        out.push_str(", ");
    }
    let weights = written_weights(&mix.items);
    let items: Vec<String> = mix
        .items
        .iter()
        .zip(weights)
        .map(|((color, _), weight)| match weight {
            Some(weight) => format!("{} {weight}", specified_text(color)),
            None => specified_text(color),
        })
        .collect();
    out.push_str(&items.join(", "));
    out.push(')');
    out
}

/// The weights a mix writes: as given when one is a function; otherwise those not given share
/// what the given leave of 100% (none below zero), and all go when they are equal and make up
/// 100%.
fn written_weights(items: &[(Value, Option<Weight>)]) -> Vec<Option<String>> {
    if items.iter().all(|(_, w)| w.is_none()) {
        return vec![None; items.len()];
    }
    if items
        .iter()
        .any(|(_, w)| w.as_ref().is_some_and(|w| w.text.is_some()))
    {
        return items
            .iter()
            .map(|(_, w)| {
                w.as_ref().map(|w| {
                    w.text
                        .clone()
                        .unwrap_or_else(|| format!("{}%", number_text(w.percent)))
                })
            })
            .collect();
    }
    let given: f64 = items
        .iter()
        .filter_map(|(_, w)| w.as_ref())
        .map(|w| w.percent)
        .sum();
    let missing = items.iter().filter(|(_, w)| w.is_none()).count();
    let share = if missing > 0 {
        ((100. - given) / missing as f64).max(0.)
    } else {
        0.
    };
    let weights: Vec<f64> = items
        .iter()
        .map(|(_, w)| w.as_ref().map_or(share, |w| w.percent))
        .collect();
    let total: f64 = weights.iter().sum();
    let equal = weights.iter().all(|w| (w - weights[0]).abs() < 1e-9);
    if equal && (total - 100.).abs() < 1e-9 {
        return vec![None; items.len()];
    }
    weights
        .into_iter()
        .map(|w| Some(format!("{}%", number_text(w))))
        .collect()
}

fn term_text(term: &Term) -> String {
    match term {
        Term::None => "none".into(),
        Term::Keyword(word) => word.clone(),
        Term::Number(n) => number_text(*n),
        Term::Percent(p) => format!("{}%", number_text(*p)),
        Term::Degrees(n, unit) => format!("{}{unit}", number_text(*n)),
        Term::Math(text) => text.clone(),
    }
}

fn relative_text(relative: &Relative) -> String {
    let channels: Vec<String> = relative.channels.iter().map(term_text).collect();
    let alpha = relative
        .alpha
        .as_ref()
        .map(|a| format!(" / {}", term_text(a)))
        .unwrap_or_default();
    let space = if relative.function == "color" {
        format!(" {}", relative.space.name())
    } else {
        String::new()
    };
    format!(
        "{}(from {}{space} {}{alpha})",
        relative.function,
        specified_text(&relative.base),
        channels.join(" ")
    )
}
