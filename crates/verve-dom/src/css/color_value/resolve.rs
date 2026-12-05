//! Colour values worked out: `currentcolor`, system colours, layers, relative colours and
//! mixes, and the computed value `getComputedStyle` answers.

use super::convert::{convert, srgb_to_linear};
use super::parse::{
    Amount, angle_degrees, channel_names, clamp_channels, clamp_unit, evaluate, srgb_bytes,
};
use super::write::{legacy_rgb, legacy_text, modern_text};
use super::{Color, HueMethod, Mix, Notation, Relative, Space, Term, Value};

/// What a value comes to on an element whose colour is `current` (for `currentcolor`), in the
/// light or dark scheme. `None` for `currentcolor` when there is no colour to stand for it.
pub(crate) fn resolve(value: &Value, current: Option<Color>, dark: bool) -> Option<Color> {
    Some(match value {
        Value::Absolute(color, _) => *color,
        Value::Calc(color, _) => *color,
        Value::Alpha(base, alpha) => resolve_alpha(base, alpha, current, dark)?,
        Value::Contrast(base) => contrast(resolve(base, current, dark)?),
        Value::Layers(_, layers) => {
            let mut colors = Vec::new();
            for layer in layers {
                colors.push(resolve(layer, current, dark)?);
            }
            layered(&colors)
        }
        Value::Named(_, color) => *color,
        Value::Transparent => Color::new(Space::Srgb, [Some(0.); 3], Some(0.)),
        Value::CurrentColor => current?,
        Value::System(name) => srgb_bytes(system_color(name, dark)),
        Value::LightDark(light, dark_value) => {
            resolve(if dark { dark_value } else { light }, current, dark)?
        }
        Value::Mix(mix) => resolve_mix(mix, current, dark)?,
        Value::Relative(relative) => resolve_relative(relative, current, dark)?,
    })
}

/// `alpha(from <color> / <alpha>)`: the colour as it is, in its own space, with the alpha given
/// (which may say `alpha` for the colour's own).
fn resolve_alpha(base: &Value, alpha: &Term, current: Option<Color>, dark: bool) -> Option<Color> {
    let base = resolve(base, current, dark)?;
    let own = base.alpha.unwrap_or(0.);
    let alpha = match alpha {
        Term::None => None,
        Term::Keyword(_) => base.alpha,
        Term::Number(n) => Some(clamp_unit(*n)),
        Term::Percent(p) => Some(clamp_unit(p / 100.)),
        Term::Degrees(..) => return None,
        Term::Math(text) => {
            let open = text.find('(')?;
            let inner = &text[open + 1..text.len() - 1];
            Some(clamp_unit(
                match evaluate(&text[..open], inner, &[("alpha", own as f32)])? {
                    Amount::Number(n) => n,
                    Amount::Percent(p) => p / 100.,
                    Amount::Degrees(_) => return None,
                },
            ))
        }
    };
    Some(Color { alpha, ..base })
}

/// Colours laid one over another, the first at the bottom, as source-over lays them (in sRGB).
fn layered(colors: &[Color]) -> Color {
    let mut out = [0f64; 4];
    for color in colors {
        let [r, g, b] = convert(
            color.space,
            Space::Srgb,
            color.channels.map(|c| c.unwrap_or(0.)),
        );
        let a = color.alpha.unwrap_or(0.);
        let under = out[3] * (1. - a);
        let alpha = a + under;
        let blend = |top: f64, bottom: f64| {
            if alpha == 0. {
                0.
            } else {
                (top * a + bottom * under) / alpha
            }
        };
        out = [blend(r, out[0]), blend(g, out[1]), blend(b, out[2]), alpha];
    }
    Color::new(
        Space::Srgb,
        [Some(out[0]), Some(out[1]), Some(out[2])],
        Some(out[3]),
    )
}

/// White or black, whichever has the greater contrast (WCAG 2.1) with `color`; white on a tie.
fn contrast(color: Color) -> Color {
    let [r, g, b, _] = color.to_srgb_clipped();
    let linear = srgb_to_linear([r, g, b].map(f64::from));
    let luminance = 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2];
    let with_white = 1.05 / (luminance + 0.05);
    let with_black = (luminance + 0.05) / 0.05;
    let channel = if with_white >= with_black { 1. } else { 0. };
    Color::new(Space::Srgb, [Some(channel); 3], Some(1.))
}

fn resolve_relative(relative: &Relative, current: Option<Color>, dark: bool) -> Option<Color> {
    let base = resolve(&relative.base, current, dark)?.to_space(relative.space);
    let names = channel_names(relative.space);
    // The base's channels in the units the keywords stand for: `rgb()`'s out of 255.
    let scale = |at: usize, v: f64| {
        if relative.function == "rgb" {
            v * 255.
        } else {
            let _ = at;
            v
        }
    };
    let keyword_value = |word: &str| -> Option<Option<f64>> {
        if word == "alpha" {
            return Some(base.alpha);
        }
        let at = names.iter().position(|n| *n == word)?;
        Some(base.channels[at].map(|v| scale(at, v)))
    };
    let vars: Vec<(&str, f32)> = names
        .iter()
        .enumerate()
        .map(|(at, n)| (*n, scale(at, base.channels[at].unwrap_or(0.)) as f32))
        .chain(std::iter::once(("alpha", base.alpha.unwrap_or(0.) as f32)))
        .collect();
    let hue_at = relative.space.hue();
    let value_of = |term: &Term, at: Option<usize>| -> Option<Option<f64>> {
        let percent_full = |p: f64| match (relative.space, at) {
            (_, None) => p / 100.,
            (Space::Srgb, _) if relative.function == "rgb" => p / 100. * 255.,
            (Space::Hsl | Space::Hwb, _) => p,
            (Space::Lab | Space::Lch, Some(0)) => p,
            (Space::Lab, _) => p * 1.25,
            (Space::Lch, _) => p * 1.5,
            (Space::Oklab | Space::Oklch, Some(0)) => p / 100.,
            (Space::Oklab | Space::Oklch, _) => p * 0.004,
            _ => p / 100.,
        };
        Some(match term {
            Term::None => None,
            Term::Keyword(word) => keyword_value(word)?,
            Term::Number(n) => Some(*n),
            Term::Percent(p) => Some(percent_full(*p)),
            Term::Degrees(n, unit) => Some(angle_degrees(*n, unit)?),
            Term::Math(text) => {
                let open = text.find('(')?;
                let inner = &text[open + 1..text.len() - 1];
                match evaluate(&text[..open], inner, &vars)? {
                    Amount::Number(n) => Some(n),
                    Amount::Percent(p) => Some(percent_full(p)),
                    Amount::Degrees(d) => Some(d),
                }
            }
        })
    };
    let mut channels = [None; 3];
    for (at, term) in relative.channels.iter().enumerate() {
        let _ = hue_at;
        channels[at] = value_of(term, Some(at))?;
    }
    // Back from the keywords' units to the space's.
    if relative.function == "rgb" {
        channels = channels.map(|c| c.map(|v| v / 255.));
    }
    let alpha = match &relative.alpha {
        Some(term) => value_of(term, None)?.map(clamp_unit),
        None => base.alpha,
    };
    let channels = clamp_channels(relative.space, channels);
    Some(Color::new(relative.space, channels, alpha))
}

fn resolve_mix(mix: &Mix, current: Option<Color>, dark: bool) -> Option<Color> {
    let space = mix.space.unwrap_or(Space::Oklab);
    let mut colors = Vec::new();
    for (value, weight) in &mix.items {
        let color = resolve(value, current, dark)?.to_space(space);
        colors.push((color, weight.as_ref().map(|w| w.percent)));
    }
    // The weights: those not given share what the given leave of 100%.
    let given: f64 = colors.iter().filter_map(|(_, w)| *w).sum();
    let missing = colors.iter().filter(|(_, w)| w.is_none()).count();
    let share = if missing > 0 {
        ((100. - given) / missing as f64).max(0.)
    } else {
        0.
    };
    let weights: Vec<f64> = colors.iter().map(|(_, w)| w.unwrap_or(share)).collect();
    let total: f64 = weights.iter().sum();
    // Over 100% the weights are scaled down to it; under, what is missing is transparency. With
    // no weight at all the colours count alike, and the mix is transparent.
    let used = total.min(100.) / 100.;
    let normal: Vec<f64> = if total > 0. {
        weights.iter().map(|w| w / total).collect()
    } else {
        vec![1. / weights.len() as f64; weights.len()]
    };
    let colors: Vec<Color> = colors.into_iter().map(|(c, _)| c).collect();
    // A channel one colour leaves out takes what the others have.
    let filled = |values: Vec<Option<f64>>| -> Option<Vec<f64>> {
        let fill = weighted(&values, &normal)?;
        Some(values.into_iter().map(|v| v.unwrap_or(fill)).collect())
    };
    let alphas = filled(colors.iter().map(|c| c.alpha).collect());
    let alpha = alphas
        .as_ref()
        .map(|alphas| alphas.iter().zip(&normal).map(|(a, w)| a * w).sum::<f64>());
    let hue_at = space.hue();
    let mut channels = [None; 3];
    for (at, slot) in channels.iter_mut().enumerate() {
        let Some(values) = filled(colors.iter().map(|c| c.channels[at]).collect()) else {
            continue;
        };
        if hue_at == Some(at) {
            *slot = Some(mix_hue(&values, &normal, mix.hue));
            continue;
        }
        // Premultiplied by alpha, then divided back.
        *slot = Some(match (&alphas, alpha) {
            (Some(alphas), Some(alpha)) => {
                let premultiplied = values
                    .iter()
                    .zip(alphas)
                    .zip(&normal)
                    .map(|((v, a), w)| v * a * w)
                    .sum::<f64>();
                if alpha == 0. {
                    premultiplied
                } else {
                    premultiplied / alpha
                }
            }
            _ => values.iter().zip(&normal).map(|(v, w)| v * w).sum(),
        });
    }
    Some(Color::new(space, channels, alpha.map(|a| a * used)))
}

/// The weighted mean of the values given, `None` when none is.
fn weighted(values: &[Option<f64>], weights: &[f64]) -> Option<f64> {
    let pairs: Vec<(f64, f64)> = values
        .iter()
        .zip(weights)
        .filter_map(|(v, w)| v.map(|v| (v, *w)))
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let total: f64 = pairs.iter().map(|(_, w)| w).sum();
    if total == 0. {
        return Some(pairs.iter().map(|(v, _)| v).sum::<f64>() / pairs.len() as f64);
    }
    Some(pairs.iter().map(|(v, w)| v * w).sum::<f64>() / total)
}

/// Hues mixed by the weights, the way round `method` says, two at a time.
fn mix_hue(values: &[f64], weights: &[f64], method: HueMethod) -> f64 {
    let mut hue = values[0].rem_euclid(360.);
    let mut weight = weights[0];
    for (next, w) in values[1..].iter().zip(&weights[1..]) {
        let mut a = hue;
        let mut b = next.rem_euclid(360.);
        let difference = b - a;
        match method {
            HueMethod::Shorter => {
                if difference > 180. {
                    a += 360.;
                } else if difference < -180. {
                    b += 360.;
                }
            }
            HueMethod::Longer => {
                if (0. ..180.).contains(&difference) {
                    a += 360.;
                } else if (-180. ..=0.).contains(&difference) {
                    b += 360.;
                }
            }
            HueMethod::Increasing => {
                if difference < 0. {
                    b += 360.;
                }
            }
            HueMethod::Decreasing => {
                if difference > 0. {
                    a += 360.;
                }
            }
        }
        let total = weight + w;
        hue = if total == 0. {
            a
        } else {
            (a * weight + b * w) / total
        };
        weight = total;
    }
    hue.rem_euclid(360.)
}

/// The computed value of a colour, as `getComputedStyle` answers it: the sRGB notations as
/// `rgb()`; a mix or a relative colour worked out in its space; the rest as written, in its
/// own. `None` when it cannot be worked out here (`currentcolor` with nothing to stand for it).
pub(crate) fn computed_text(value: &Value, current: Option<Color>, dark: bool) -> Option<String> {
    Some(match value {
        Value::Absolute(color, Notation::Modern) => modern_text(color),
        Value::Calc(color, _) => modern_text(color),
        Value::Alpha(..) => result_text(resolve(value, current, dark)?),
        Value::Contrast(_) => {
            let color = resolve(value, current, dark)?;
            legacy_text(&color, Notation::Rgb)
        }
        Value::Layers(..) => result_text(resolve(value, current, dark)?),
        Value::Absolute(color, notation) => {
            if color.has_none() {
                legacy_text(color, *notation)
            } else {
                let rgb = convert(
                    color.space,
                    Space::Srgb,
                    color.channels.map(|c| c.unwrap_or(0.)),
                );
                legacy_rgb(rgb, color.alpha.unwrap_or(0.))
            }
        }
        Value::Named(_, color) => legacy_text(color, Notation::Rgb),
        Value::Transparent => "rgba(0, 0, 0, 0)".into(),
        Value::CurrentColor => {
            let color = current?;
            return computed_text(
                &Value::Absolute(color, notation_of(color.space)),
                None,
                dark,
            );
        }
        Value::System(name) => {
            let color = srgb_bytes(system_color(name, dark));
            legacy_text(&color, Notation::Rgb)
        }
        Value::LightDark(light, dark_value) => {
            return computed_text(if dark { dark_value } else { light }, current, dark);
        }
        Value::Mix(mix) => {
            let color = resolve_mix(mix, current, dark)?;
            result_text(color)
        }
        Value::Relative(relative) => {
            let color = resolve_relative(relative, current, dark)?;
            result_text(color)
        }
    })
}

fn notation_of(space: Space) -> Notation {
    match space {
        Space::Srgb => Notation::Rgb,
        _ => Notation::Modern,
    }
}

/// A worked-out colour (a mix, a relative colour): the sRGB family as `color(srgb …)` unless an
/// HSL or HWB channel is missing, the rest in their own function.
fn result_text(color: Color) -> String {
    match color.space {
        Space::Hsl | Space::Hwb if color.has_none() => modern_text(&color),
        Space::Hsl | Space::Hwb => {
            let rgb = convert(
                color.space,
                Space::Srgb,
                color.channels.map(|c| c.unwrap_or(0.)),
            );
            modern_text(&Color::new(Space::Srgb, rgb.map(Some), color.alpha))
        }
        _ => modern_text(&color),
    }
}

/// The CSS system colours, as a light page shows them, and their dark counterparts.
pub(super) const SYSTEM_COLORS: &[(&str, (u32, u32))] = &[
    ("AccentColor", (0x0075ff, 0x99c8ff)),
    ("AccentColorText", (0xffffff, 0x000000)),
    ("ActiveText", (0xff0000, 0xff6666)),
    ("ButtonBorder", (0x767676, 0x6b6b6b)),
    ("ButtonFace", (0xefefef, 0x6b6b6b)),
    ("ButtonText", (0x000000, 0xffffff)),
    ("Canvas", (0xffffff, 0x121212)),
    ("CanvasText", (0x000000, 0xffffff)),
    ("Field", (0xffffff, 0x3b3b3b)),
    ("FieldText", (0x000000, 0xffffff)),
    ("GrayText", (0x808080, 0x808080)),
    ("Highlight", (0xb5d5ff, 0x99c8ff)),
    ("HighlightText", (0x000000, 0x000000)),
    ("LinkText", (0x0000ee, 0x9e9eff)),
    ("Mark", (0xffff00, 0x666600)),
    ("MarkText", (0x000000, 0xffffff)),
    ("SelectedItem", (0x0075ff, 0x99c8ff)),
    ("SelectedItemText", (0xffffff, 0x000000)),
    ("VisitedText", (0x551a8b, 0xd0adf0)),
    // Deprecated system colours: each as the one it maps to.
    ("ActiveBorder", (0x767676, 0x6b6b6b)),
    ("ActiveCaption", (0xffffff, 0x121212)),
    ("AppWorkspace", (0xffffff, 0x121212)),
    ("Background", (0xffffff, 0x121212)),
    ("ButtonHighlight", (0x767676, 0x6b6b6b)),
    ("ButtonShadow", (0x767676, 0x6b6b6b)),
    ("CaptionText", (0x000000, 0xffffff)),
    ("InactiveBorder", (0x767676, 0x6b6b6b)),
    ("InactiveCaption", (0xffffff, 0x121212)),
    ("InactiveCaptionText", (0x808080, 0x808080)),
    ("InfoBackground", (0xffffff, 0x121212)),
    ("InfoText", (0x000000, 0xffffff)),
    ("Menu", (0xffffff, 0x121212)),
    ("MenuText", (0x000000, 0xffffff)),
    ("Scrollbar", (0xffffff, 0x121212)),
    ("ThreeDDarkShadow", (0x767676, 0x6b6b6b)),
    ("ThreeDFace", (0xefefef, 0x6b6b6b)),
    ("ThreeDHighlight", (0x767676, 0x6b6b6b)),
    ("ThreeDLightShadow", (0x767676, 0x6b6b6b)),
    ("ThreeDShadow", (0x767676, 0x6b6b6b)),
    ("Window", (0xffffff, 0x121212)),
    ("WindowFrame", (0x767676, 0x6b6b6b)),
    ("WindowText", (0x000000, 0xffffff)),
];

fn system_color(name: &str, dark: bool) -> u32 {
    SYSTEM_COLORS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(
            0,
            |(_, (light, dark_value))| if dark { *dark_value } else { *light },
        )
}
