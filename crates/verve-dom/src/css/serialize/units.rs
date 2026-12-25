//! Times and angles in the unit a computed value is written in: seconds and degrees (CSSOM
//! "serialize a CSS component value", CSS Values 4 §6.2 and §6.3).

use super::super::color_value::number_text;
use super::super::syntax::split_outside;
use super::{MATH_FUNCTIONS, plain_number};

/// The degrees in one of each angle unit. `grad` comes before `rad`, which it ends with.
const ANGLE_UNITS: [(&str, f64); 4] = [
    ("deg", 1.),
    ("grad", 0.9),
    ("rad", 180. / std::f64::consts::PI),
    ("turn", 360.),
];

/// The seconds in one of each time unit. `ms` comes before `s`, which it ends with.
const TIME_UNITS: [(&str, f64); 2] = [("ms", 0.001), ("s", 1.)];

/// The amount `part` comes to in the canonical unit of `units`, if it is written in one of them.
fn amount(part: &str, units: &[(&str, f64)]) -> Option<f64> {
    let lower = part.to_ascii_lowercase();
    units
        .iter()
        .find_map(|(unit, scale)| Some(plain_number(lower.strip_suffix(unit)?)? * scale))
}

/// Whether `part` is an angle: a number with an angle unit, or a mathematical function.
pub(super) fn is_angle(part: &str) -> bool {
    let name = part.split('(').next().unwrap_or("").to_ascii_lowercase();
    amount(part, &ANGLE_UNITS).is_some() || MATH_FUNCTIONS.contains(&name.as_str())
}

/// `text` with the angles among its words in degrees: `x 400grad` is `x 360deg`.
pub(super) fn angles_in_degrees(text: &str) -> String {
    let words: Vec<String> = text
        .split(' ')
        .map(|word| match amount(word, &ANGLE_UNITS) {
            Some(degrees) => format!("{}deg", number_text(degrees)),
            None => word.to_owned(),
        })
        .collect();
    words.join(" ")
}

/// Whether the longhand `property` is a list of times.
pub(crate) fn is_time_property(property: &str) -> bool {
    matches!(
        property,
        "transition-delay" | "transition-duration" | "animation-delay" | "animation-duration"
    )
}

/// A comma-separated list with its times in seconds: `.3s, 10ms` is `0.3s, 0.01s`. What is not a
/// time (`auto`) is kept.
pub(crate) fn times_in_seconds(value: &str) -> String {
    let times: Vec<String> = split_outside(value, ',')
        .into_iter()
        .map(|time| match amount(time.trim(), &TIME_UNITS) {
            Some(seconds) => format!("{}s", number_text(seconds)),
            None => time.trim().to_owned(),
        })
        .collect();
    times.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_written_in_seconds() {
        assert_eq!(times_in_seconds(".0s"), "0s");
        assert_eq!(times_in_seconds("1s, .1S,10ms"), "1s, 0.1s, 0.01s");
        assert_eq!(times_in_seconds("10200ms"), "10.2s");
        assert_eq!(times_in_seconds("-500ms, auto"), "-0.5s, auto");
    }

    #[test]
    fn angles_are_written_in_degrees() {
        assert_eq!(angles_in_degrees("400grad"), "360deg");
        assert_eq!(angles_in_degrees("x -0.5turn"), "x -180deg");
        assert_eq!(
            angles_in_degrees("100 200 300 1rad"),
            "100 200 300 57.2958deg"
        );
        assert_eq!(angles_in_degrees("none"), "none");
    }
}
