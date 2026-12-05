//! The inputs whose values are numbers, dates and times, as numbers: `valueAsNumber`,
//! `valueAsDate`, and `stepUp()` and `stepDown()`. Each type's value converts to a number (by
//! [`number_of`]) and back (by [`string_of`]), and HTML's stepping algorithm moves the number by
//! whole steps from the step base, within the minimum and maximum.

use super::input_value::number_of;
use super::range_drag::{decimals, js_number, tidy};
use crate::dom::{Dom, NodeId};

const DAY: f64 = 86_400_000.;

/// The input types `valueAsNumber`, `stepUp()` and `stepDown()` apply to.
pub(crate) const NUMERIC: &[&str] = &[
    "date",
    "month",
    "week",
    "time",
    "datetime-local",
    "number",
    "range",
];

/// The input types `valueAsDate` applies to.
pub(crate) const DATED: &[&str] = &["date", "month", "week", "time"];

/// The value input type `kind` writes `number` as: HTML's "convert a number to a string" for
/// the type. `None` for a number no value of the type stands for.
pub(crate) fn string_of(kind: &str, number: f64) -> Option<String> {
    if !number.is_finite() {
        return None;
    }
    match kind {
        "number" | "range" => Some(js_number(number)),
        "date" => {
            let (y, m, d) = civil((number / DAY).floor() as i64)?;
            Some(format!("{y:04}-{m:02}-{d:02}"))
        }
        "month" => {
            let months = number.floor() as i64;
            let year = 1970 + months.div_euclid(12);
            let month = months.rem_euclid(12) + 1;
            (year > 0).then(|| format!("{year:04}-{month:02}"))
        }
        "week" => {
            let (year, week) = iso_week((number / DAY).floor() as i64)?;
            Some(format!("{year:04}-W{week:02}"))
        }
        "time" => Some(time_string(number.rem_euclid(DAY))),
        "datetime-local" => {
            let days = (number / DAY).floor();
            let (y, m, d) = civil(days as i64)?;
            let time = time_string(number - days * DAY);
            Some(format!("{y:04}-{m:02}-{d:02}T{time}"))
        }
        _ => None,
    }
}

/// The time `ms` milliseconds after midnight, as short as it is written: no seconds when there
/// are none, and no trailing zeros in their fraction.
fn time_string(ms: f64) -> String {
    let total = ms.floor() as i64;
    let (hours, rest) = (total / 3_600_000, total % 3_600_000);
    let (minutes, rest) = (rest / 60_000, rest % 60_000);
    let (seconds, milli) = (rest / 1000, rest % 1000);
    match (seconds, milli) {
        (0, 0) => format!("{hours:02}:{minutes:02}"),
        (seconds, 0) => format!("{hours:02}:{minutes:02}:{seconds:02}"),
        (seconds, milli) => {
            let fraction = format!("{milli:03}");
            let fraction = fraction.trim_end_matches('0');
            format!("{hours:02}:{minutes:02}:{seconds:02}.{fraction}")
        }
    }
}

/// The date `days` days after 1970-01-01 (before it when negative), as year, month and day;
/// `None` before the year 1.
pub(crate) fn civil(days: i64) -> Option<(i64, u32, u32)> {
    // Count from 0000-03-01, so that each year's leap day is its last day, in 400-year eras.
    let from_march = days + 719_468;
    let era = from_march.div_euclid(146_097);
    let day_of_era = from_march.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year >= 1).then_some((year, month as u32, day as u32))
}

/// The ISO week the day `days` after 1970-01-01 is in: the year its Thursday is in, and its
/// number in that year.
fn iso_week(days: i64) -> Option<(i64, i64)> {
    // 1970-01-01 was a Thursday; 0 is Monday.
    let weekday = (days + 3).rem_euclid(7);
    let thursday = days - weekday + 3;
    let (year, _, _) = civil(thursday)?;
    let first = days_before(year)?;
    Some((year, (thursday - first) / 7 + 1))
}

/// The days from 1970-01-01 to 1 January of `year`.
fn days_before(year: i64) -> Option<i64> {
    let y = year.checked_sub(1)?;
    Some(y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) - 719_162)
}

/// The number `valueAsDate` stands for, in milliseconds since 1970 for a value of type `kind`
/// that is `number` by [`number_of`]: a month's is its first day's.
pub(crate) fn date_ms(kind: &str, number: f64) -> Option<f64> {
    if kind != "month" {
        return Some(number);
    }
    let months = number.floor() as i64;
    let year = 1970 + months.div_euclid(12);
    let month = months.rem_euclid(12);
    let mut days = days_before(year)?;
    for m in 0..month {
        days += match m + 1 {
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
    }
    Some(days as f64 * DAY)
}

/// The number a `Date` of `ms` milliseconds since 1970 is for an input of type `kind`: a
/// month's is the months since January 1970.
pub(crate) fn number_of_date(kind: &str, ms: f64) -> Option<f64> {
    if kind != "month" {
        return Some(ms);
    }
    let (year, month, _) = civil((ms / DAY).floor() as i64)?;
    Some(((year - 1970) * 12 + i64::from(month) - 1) as f64)
}

/// Why stepping does not apply to an input.
pub(crate) struct NotSteppable;

impl Dom {
    /// The `min` and `max` of the numeric input `id`, a range's defaults with them.
    fn numeric_bounds(&self, id: NodeId, kind: &str) -> (Option<f64>, Option<f64>) {
        if kind == "range" {
            let (min, max, _) = self.range_limits(id);
            return (Some(min), Some(max));
        }
        let bound = |name: &str| self.get_attr(id, name).and_then(|t| number_of(kind, &t));
        (bound("min"), bound("max"))
    }

    /// The value `stepUp(n)` (`up`) or `stepDown(n)` gives the input `id`, by HTML's stepping
    /// algorithm: `None` when it leaves the value as it is.
    pub(crate) fn stepped_value(
        &self,
        id: NodeId,
        n: f64,
        up: bool,
    ) -> Result<Option<String>, NotSteppable> {
        let kind = crate::bind::element::input_type(self, id);
        if !NUMERIC.contains(&kind.as_str()) {
            return Err(NotSteppable);
        }
        let step = self.allowed_step(id, &kind).ok_or(NotSteppable)?;
        let base = self.step_base(id, &kind);
        let (min, max) = self.numeric_bounds(id, &kind);
        if let (Some(min), Some(max)) = (min, max) {
            // No value on a step lies between them.
            if min > max || base + ((min - base) / step).ceil() * step > max {
                return Ok(None);
            }
        }
        // An input with no value steps from 0, and is then always given the value it comes to.
        let parsed = number_of(&kind, &self.input_value(id));
        let before = parsed.unwrap_or(0.);
        let offset = (before - base) / step;
        let direction = if up { 1. } else { -1. };
        let mut value = if (offset - offset.round()).abs() > 1e-9 * offset.abs().max(1.) {
            // Off the steps: to the next one in the direction asked for.
            let steps = if up { offset.ceil() } else { offset.floor() };
            base + steps * step
        } else {
            before + direction * step * n
        };
        if let Some(min) = min.filter(|min| value < *min) {
            value = base + ((min - base) / step).ceil() * step;
        }
        if let Some(max) = max.filter(|max| value > *max) {
            value = base + ((max - base) / step).floor() * step;
        }
        if parsed.is_some() && ((up && value < before) || (!up && value > before)) {
            return Ok(None);
        }
        // Steps like 0.1 add up to 0.30000000000000004: kept to the places the numbers have.
        let places = [step, base, before]
            .into_iter()
            .map(decimals)
            .try_fold(0, |most, places| places.map(|p| most.max(p)));
        let value = places.map_or(value, |places| tidy(value, places));
        Ok(string_of(&kind, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_written_as_each_type_writes_its_values() {
        assert_eq!(
            string_of("date", 1_575_936_000_000.).as_deref(),
            Some("2019-12-10")
        );
        assert_eq!(
            string_of("date", 1_456_704_000_000.).as_deref(),
            Some("2016-02-29")
        );
        assert_eq!(string_of("month", 599.).as_deref(), Some("2019-12"));
        assert_eq!(string_of("month", -1.).as_deref(), Some("1969-12"));
        assert_eq!(string_of("week", 0.).as_deref(), Some("1970-W01"));
        assert_eq!(
            string_of("week", 1_575_849_600_000.).as_deref(),
            Some("2019-W50")
        );
        assert_eq!(
            string_of("week", -20_217_600_000.).as_deref(),
            Some("1969-W20")
        );
        assert_eq!(string_of("time", -3_600_000.).as_deref(), Some("23:00"));
        assert_eq!(
            string_of("time", 2.734333707189448e26).as_deref(),
            Some("10:54:10.944")
        );
        assert_eq!(
            string_of("datetime-local", -86_400_000.).as_deref(),
            Some("1969-12-31T00:00")
        );
        assert_eq!(string_of("number", 0.5).as_deref(), Some("0.5"));
        assert_eq!(date_ms("month", 599.), Some(1_575_158_400_000.));
        assert_eq!(number_of_date("month", 1_575_158_400_000.), Some(599.));
        for days in [-700_000, -1, 0, 59, 18_000, 1_000_000] {
            let (y, m, d) = civil(days).unwrap();
            let text = format!("{y:04}-{m:02}-{d:02}");
            assert_eq!(number_of("date", &text), Some(days as f64 * DAY), "{text}");
        }
    }
}
