//! A `transform` list read into its functions and their arguments. The cascade leaves the list
//! as text; layout takes the translations and matrices it carries out from this one reading.
//!
//! Not on it yet: `DOMMatrix(string)` (`bind/platform/dom_geometry.rs`), which composes the list
//! in `f64` and still trims `px` and `deg` by hand, and `interpolate.rs`, which moves the list
//! as text.

use super::calc::{LengthCalc, length_calc};
use super::media::Environment;
use super::syntax::{function_name, function_parts, split_trimmed, words};

/// One argument of a transform function, with every reading its text has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransformArgument {
    /// The text as a plain number (`2`, `-0.5`), for the entries of a matrix or `scale()`.
    pub number: Option<f32>,
    /// The text as a length or a percentage, `calc()` included; a bare `0` is one, and so is a
    /// bare number as `length_calc` reads it.
    pub length: Option<LengthCalc>,
    /// The text as an angle in radians (`deg`, `rad`, `grad`, `turn`, or bare `0`).
    pub angle: Option<f32>,
    /// The text as a percentage fraction (`200%` -> `2.0`), for `scale()`.
    pub percent: Option<f32>,
}

/// Parses a CSS `<angle>` token (`deg`, `rad`, `grad`, `turn`, or bare `0`) into radians.
pub fn parse_angle_rad(text: &str) -> Option<f32> {
    let trimmed = text.trim();
    if trimmed == "0" {
        return Some(0.);
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        return v.trim().parse::<f32>().ok().map(f32::to_radians);
    }
    // `grad` before the `rad` it ends in.
    if let Some(v) = lower.strip_suffix("grad") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .map(|g| g * std::f32::consts::PI / 200.);
    }
    if let Some(v) = lower.strip_suffix("rad") {
        return v.trim().parse::<f32>().ok();
    }
    if let Some(v) = lower.strip_suffix("turn") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .map(|t| t * std::f32::consts::TAU);
    }
    None
}

impl TransformArgument {
    fn read(text: &str, font_size: f32, root_font_size: f32, env: &Environment) -> Self {
        let trimmed = text.trim();
        Self {
            number: trimmed.parse().ok(),
            length: length_calc(trimmed, font_size, root_font_size, env),
            angle: parse_angle_rad(trimmed),
            percent: trimmed
                .strip_suffix('%')
                .and_then(|v| v.trim().parse::<f32>().ok())
                .map(|p| p / 100.),
        }
    }
}

/// A function of a transform list: its lower-cased name and its comma-separated arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct TransformFunction {
    pub name: String,
    pub arguments: Vec<TransformArgument>,
}

/// The words of a transform list as functions; `None` for a word that is not one. Lengths are
/// read against `font_size`, `root_font_size` and `env`.
pub fn transform_list(
    text: &str,
    font_size: f32,
    root_font_size: f32,
    env: &Environment,
) -> Vec<Option<TransformFunction>> {
    words(text)
        .into_iter()
        .map(|call| {
            let name = function_name(call)?;
            let (_, arguments) = function_parts(call)?;
            Some(TransformFunction {
                name,
                arguments: split_trimmed(arguments, ',')
                    .into_iter()
                    .map(|argument| {
                        TransformArgument::read(argument, font_size, root_font_size, env)
                    })
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_reads_into_functions_with_their_arguments() {
        let env = Environment::default();
        let list = transform_list("translate(1em, 50%) matrix(1, NaN) 2 none", 10., 16., &env);
        assert_eq!(list.len(), 4);
        let translate = list[0].as_ref().unwrap();
        assert_eq!(translate.name, "translate");
        assert_eq!(
            translate.arguments[0].length,
            Some(LengthCalc {
                px: 10.,
                percent: 0.,
                has_percent: false,
            })
        );
        assert_eq!(translate.arguments[0].number, None);
        assert_eq!(
            translate.arguments[1].length,
            Some(LengthCalc {
                px: 0.,
                percent: 50.,
                has_percent: true,
            })
        );
        let matrix = list[1].as_ref().unwrap();
        assert_eq!(matrix.arguments[0].number, Some(1.));
        assert!(matrix.arguments[1].number.is_some_and(f32::is_nan));
        assert!(list[2].is_none() && list[3].is_none());
        // A number with an exponent is a number to a matrix and no length to a translation.
        let exponent = transform_list("translateX(1e1)", 10., 16., &env);
        assert_eq!(exponent[0].as_ref().unwrap().arguments[0].number, Some(10.));
        assert_eq!(exponent[0].as_ref().unwrap().arguments[0].length, None);
    }
}
