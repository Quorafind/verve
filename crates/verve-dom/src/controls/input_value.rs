//! An `<input>`'s value as HTML keeps it for each type: the value modes, the value sanitization
//! algorithms, and what changes when the type does.
//!
//! The text a field shows and edits is its draft ([`crate::field::Draft`]); the value a script
//! reads is that text sanitized for the type (`" a@b "` of an email field is `"a@b"`, `"1e"` of a
//! number field is `""`), so a field being typed into keeps what is typed while `value` says what
//! HTML says it is.

use crate::dom::{Dom, NodeId};
use crate::field::Draft;

/// Where an input keeps its value, by type: HTML's value modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The text it holds, set or typed (`text`, `number`, `date`, …).
    Value,
    /// Its `value` attribute (`hidden` and the buttons).
    Default,
    /// Its `value` attribute, `on` without one (`checkbox`, `radio`).
    DefaultOn,
    /// The names of the files it holds (`file`).
    Filename,
}

/// The value mode of input type `kind`.
pub(crate) fn mode(kind: &str) -> Mode {
    match kind {
        "hidden" | "submit" | "image" | "reset" | "button" => Mode::Default,
        "checkbox" | "radio" => Mode::DefaultOn,
        "file" => Mode::Filename,
        _ => Mode::Value,
    }
}

/// Whether the selection APIs (`selectionStart`, `setSelectionRange()`, …) apply to inputs of
/// type `kind`.
pub(crate) fn selectable(kind: &str) -> bool {
    matches!(kind, "text" | "search" | "url" | "tel" | "password")
}

/// Whether the selection APIs apply to `id`: a textarea, or an input of a type they apply to.
pub(crate) fn selection_applies(dom: &Dom, id: NodeId) -> bool {
    match dom.get(id).and_then(|n| n.tag()) {
        Some("textarea") => true,
        Some("input") => selectable(&crate::bind::element::input_type(dom, id)),
        _ => false,
    }
}

/// The input type `declared` (a `type` attribute's value, if any) stands for.
pub(crate) fn type_of(declared: Option<&str>) -> String {
    let declared = declared.unwrap_or_default().to_ascii_lowercase();
    match declared.as_str() {
        "hidden" | "text" | "search" | "tel" | "url" | "email" | "password" | "date" | "month"
        | "week" | "time" | "datetime-local" | "number" | "range" | "color" | "checkbox"
        | "radio" | "file" | "submit" | "image" | "reset" | "button" => declared,
        _ => "text".to_owned(),
    }
}

const ASCII_WHITESPACE: [char; 5] = ['\t', '\n', '\x0c', '\r', ' '];

/// What an input's value sanitization goes by besides its type: whether an email field takes
/// a list, and the colour space and alpha of a colour one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facets {
    pub multiple: bool,
    pub display_p3: bool,
    pub alpha: bool,
}

impl Facets {
    /// The facets the attributes of the input `id` give it.
    pub(crate) fn of(dom: &Dom, id: NodeId) -> Self {
        Self {
            multiple: dom.get_attr(id, "multiple").is_some(),
            display_p3: (dom.get_attr(id, "colorspace"))
                .is_some_and(|space| space.eq_ignore_ascii_case("display-p3")),
            alpha: dom.get_attr(id, "alpha").is_some(),
        }
    }
}

/// HTML's value sanitization algorithm of input type `kind`, for the types whose value is the
/// text they hold. A range's is the arena's ([`Dom::range_value`]).
pub(crate) fn sanitize(kind: &str, value: &str, facets: Facets) -> String {
    let line = || value.replace(['\r', '\n'], "");
    match kind {
        "text" | "search" | "tel" | "password" => line(),
        "url" => line().trim_matches(ASCII_WHITESPACE).to_owned(),
        "email" if facets.multiple => line()
            .split(',')
            .map(|address| address.trim_matches(ASCII_WHITESPACE))
            .collect::<Vec<_>>()
            .join(","),
        "email" => line().trim_matches(ASCII_WHITESPACE).to_owned(),
        "number" if valid_float(value) => value.to_owned(),
        "number" => String::new(),
        "color" => color(value, facets),
        "date" => date(value).map(|_| value.to_owned()).unwrap_or_default(),
        "month" => month(value).map(|_| value.to_owned()).unwrap_or_default(),
        "week" => week(value).map(|_| value.to_owned()).unwrap_or_default(),
        "time" if time(value) => value.to_owned(),
        "time" => String::new(),
        "datetime-local" => local_date_time(value).unwrap_or_default(),
        _ => value.to_owned(),
    }
}

/// A colour field's value: `value` read as a CSS colour (black when it is none, and for
/// `currentcolor`) in the field's colour space, and written as HTML serializes a colour well's
/// colour: `#rrggbb` for an opaque sRGB one, `color()` otherwise, with the alpha only for a
/// field that takes one.
fn color(value: &str, facets: Facets) -> String {
    use crate::css::color_value::{self, Color, Space};
    let black = Color {
        space: Space::Srgb,
        channels: [Some(0.); 3],
        alpha: Some(1.),
    };
    let parsed = color_value::parse(value.trim_matches(ASCII_WHITESPACE))
        .and_then(|parsed| color_value::resolve(&parsed, Some(black), false))
        .unwrap_or(black);
    let space = if facets.display_p3 {
        Space::DisplayP3
    } else {
        Space::Srgb
    };
    let converted = parsed.to_space(space);
    let mut channels = converted.channels.map(|c| c.unwrap_or(0.));
    if !facets.display_p3 {
        channels = channels.map(|c| c.clamp(0., 1.));
    }
    let alpha = if facets.alpha {
        converted.alpha.unwrap_or(0.).clamp(0., 1.)
    } else {
        1.
    };
    if !facets.display_p3 && !facets.alpha {
        let [r, g, b] = channels.map(|c| (c * 255.).round() as u8);
        return format!("#{r:02x}{g:02x}{b:02x}");
    }
    let name = if facets.display_p3 {
        "display-p3"
    } else {
        "srgb"
    };
    let [r, g, b] = channels.map(color_value::number_text);
    if alpha < 1. {
        let alpha = color_value::number_text(alpha);
        format!("color({name} {r} {g} {b} / {alpha})")
    } else {
        format!("color({name} {r} {g} {b})")
    }
}

/// The number a value of input type `kind` stands for, as HTML reads one for `min`, `max` and
/// `step`: a number's own, milliseconds since 1970 for a date, a week and a local date and time,
/// months since 1970 for a month, and milliseconds since midnight for a time.
pub(crate) fn number_of(kind: &str, text: &str) -> Option<f64> {
    const DAY: f64 = 86_400_000.;
    match kind {
        "number" | "range" => valid_float(text).then(|| text.parse().ok()).flatten(),
        "date" => date(text).map(|(y, m, d)| days_since_epoch(y, m, d) as f64 * DAY),
        "month" => month(text).map(|(y, m)| (f64::from(y) - 1970.) * 12. + f64::from(m) - 1.),
        "week" => week(text).map(|(y, w)| {
            // Week 1 is the one with the year's first Thursday, so the one with 4 January.
            let monday = days_since_epoch(y, 1, 4) - i64::from(weekday(y, 1, 4));
            (monday + 7 * (i64::from(w) - 1)) as f64 * DAY
        }),
        "time" => time_ms(text),
        "datetime-local" => {
            let (d, t) = text.split_once(['T', ' '])?;
            let (y, m, day) = date(d)?;
            Some(days_since_epoch(y, m, day) as f64 * DAY + time_ms(t)?)
        }
        _ => None,
    }
}

/// The days from 1970-01-01 to a date, before it negative.
fn days_since_epoch(year: u32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - 1;
    let mut days = y * 365 + y / 4 - y / 100 + y / 400;
    for m in 1..month {
        days += i64::from(days_in(year, m));
    }
    // 0001-01-01 is 719 162 days before 1970-01-01.
    days + i64::from(day) - 1 - 719_162
}

/// A valid time string as milliseconds since midnight.
fn time_ms(text: &str) -> Option<f64> {
    if !time(text) {
        return None;
    }
    let mut parts = text.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next().map_or(Some(0.), |s| s.parse().ok())?;
    Some(((hours * 60. + minutes) * 60. + seconds) * 1000.)
}

/// A valid floating-point number: `-`, digits with or without a fraction, or a fraction alone,
/// and an exponent; nothing before or after.
pub(crate) fn valid_float(text: &str) -> bool {
    let text = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole.is_empty() || digits(whole)) && digits(fraction),
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['-', '+']).unwrap_or(e);
        digits(e)
    });
    mantissa_ok && exponent_ok
}

/// `n` digits exactly, as a number.
fn number(text: &str, digits: usize) -> Option<u32> {
    (text.len() == digits && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// A year: four digits or more, above zero.
fn year(text: &str) -> Option<u32> {
    (text.len() >= 4 && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
        .filter(|y| *y > 0)
}

fn leap(year: u32) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_in(year: u32, month: u32) -> u32 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// A valid month string, `YYYY-MM`.
fn month(text: &str) -> Option<(u32, u32)> {
    let (y, m) = text.rsplit_once('-')?;
    let (y, m) = (year(y)?, number(m, 2)?);
    (1..=12).contains(&m).then_some((y, m))
}

/// A valid date string, `YYYY-MM-DD`.
fn date(text: &str) -> Option<(u32, u32, u32)> {
    let (ym, d) = text.rsplit_once('-')?;
    let (y, m) = month(ym)?;
    let d = number(d, 2)?;
    (1..=days_in(y, m)).contains(&d).then_some((y, m, d))
}

/// A valid week string, `YYYY-Www`, as its year and week: week 53 only in a year that has one.
fn week(text: &str) -> Option<(u32, u32)> {
    let (y, w) = text.split_once("-W")?;
    let (y, w) = (year(y)?, number(w, 2)?);
    // A year has 53 weeks when it starts on a Thursday, or is a leap year starting on a
    // Wednesday (0 is Monday).
    let first = weekday(y, 1, 1);
    let weeks = if first == 3 || (leap(y) && first == 2) {
        53
    } else {
        52
    };
    (1..=weeks).contains(&w).then_some((y, w))
}

/// The day of the week of a date, 0 for Monday.
fn weekday(year: u32, month: u32, day: u32) -> u32 {
    // Days since 0001-01-01, a Monday.
    let y = year - 1;
    let mut days = y * 365 + y / 4 - y / 100 + y / 400;
    for m in 1..month {
        days += days_in(year, m);
    }
    (days + day - 1) % 7
}

/// A valid time string, `HH:MM`, `HH:MM:SS` or `HH:MM:SS.s` with one to three digits after
/// the point.
fn time(text: &str) -> bool {
    let mut parts = text.splitn(3, ':');
    let (Some(h), Some(m)) = (parts.next(), parts.next()) else {
        return false;
    };
    let hm = number(h, 2).is_some_and(|h| h < 24) && number(m, 2).is_some_and(|m| m < 60);
    hm && parts.next().is_none_or(|s| {
        let (whole, fraction) = s.split_once('.').unwrap_or((s, "1"));
        number(whole, 2).is_some_and(|s| s < 60)
            && (1..=3).contains(&fraction.len())
            && fraction.bytes().all(|b| b.is_ascii_digit())
    })
}

/// A valid local date and time string, `date` `T` (or a space) `time`, written as the normalized
/// one: with a `T`, and the time as short as it goes.
fn local_date_time(text: &str) -> Option<String> {
    let (d, t) = text.split_once(['T', ' '])?;
    date(d)?;
    if !time(t) {
        return None;
    }
    let (hm, seconds) = match t.splitn(3, ':').collect::<Vec<_>>()[..] {
        [h, m] => (format!("{h}:{m}"), None),
        [h, m, s] => (format!("{h}:{m}"), Some(s)),
        _ => return None,
    };
    let seconds = seconds.and_then(|s| {
        let (whole, fraction) = s.split_once('.').unwrap_or((s, ""));
        let fraction = fraction.trim_end_matches('0');
        match (whole, fraction) {
            ("00", "") => None,
            (whole, "") => Some(whole.to_owned()),
            (whole, fraction) => Some(format!("{whole}.{fraction}")),
        }
    });
    Some(match seconds {
        Some(s) => format!("{d}T{hm}:{s}"),
        None => format!("{d}T{hm}"),
    })
}

impl Dom {
    /// What a script reads of an input's `value`, by its type's mode and sanitization.
    pub(crate) fn input_value(&self, id: NodeId) -> String {
        let kind = crate::bind::element::input_type(self, id);
        let attribute = || self.get_attr(id, "value");
        match mode(&kind) {
            Mode::Default => attribute().unwrap_or_default(),
            Mode::DefaultOn => attribute().unwrap_or_else(|| "on".to_owned()),
            Mode::Filename | Mode::Value if kind == "range" => self.value(id),
            Mode::Filename | Mode::Value => sanitize(&kind, &self.value(id), Facets::of(self, id)),
        }
    }

    /// The input `id` changed type from `old`: its value is carried from the mode the old type
    /// keeps it in to the new type's, sanitized for the new type, and when the selection APIs
    /// come to apply, the selection is put at the start of the text.
    pub(crate) fn input_type_changed(&mut self, id: NodeId, old: &str) {
        let new = crate::bind::element::input_type(self, id);
        if new == old {
            return;
        }
        let (was, now) = (mode(old), mode(&new));
        // A range kept its value apart, sanitized: that value is what the new type has.
        if old == "range" && now == Mode::Value {
            let kept = self.range_value(id);
            if let Some(node) = self.get_mut(id) {
                let mut draft = Draft::new(&kept);
                draft.place(kept.len());
                node.set_draft(Some(draft));
            }
        }
        let text = self.value(id);
        match (was, now) {
            (Mode::Value, Mode::Default | Mode::DefaultOn | Mode::Filename) if !text.is_empty() => {
                self.set_attr(id, "value", &text);
            }
            (Mode::Default | Mode::DefaultOn | Mode::Filename, Mode::Value) => {
                let attribute = self.get_attr(id, "value").unwrap_or_default();
                if let Some(node) = self.get_mut(id) {
                    node.set_draft(Some(Draft::new(&attribute)));
                    node.set_dirty_value(false);
                }
            }
            _ => {}
        }
        if now == Mode::Filename
            && was != Mode::Filename
            && let Some(node) = self.get_mut(id)
        {
            node.set_draft(Some(Draft::default()));
        }
        if now == Mode::Value && new != "range" {
            let text = self.value(id);
            let clean = sanitize(&new, &text, Facets::of(self, id));
            if clean != text
                && let Some(node) = self.get_mut(id)
            {
                let mut draft = Draft::new(&clean);
                draft.place(clean.len());
                node.set_draft(Some(draft));
            }
        }
        if !selectable(old)
            && selectable(&new)
            && let Some(draft) = self.get_mut(id).and_then(|n| n.draft_mut())
        {
            draft.place(0);
        }
        self.mark(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_sanitized_as_their_type_says() {
        let none = Facets::default();
        let list = Facets {
            multiple: true,
            ..none
        };
        assert_eq!(sanitize("text", "  foo\rbar  ", none), "  foobar  ");
        assert_eq!(sanitize("url", "  foo\rbar  ", none), "foobar");
        assert_eq!(sanitize("email", " a@b , c@d ", list), "a@b,c@d");
        assert_eq!(sanitize("number", "-1.5e3", none), "-1.5e3");
        for wrong in ["+1", " 1", "1.", "1e", ".", "abc", ""] {
            assert_eq!(sanitize("number", wrong, none), "", "{wrong}");
        }
        assert_eq!(sanitize("color", "#ABCDEF", none), "#abcdef");
        assert_eq!(sanitize("color", " crimson ", none), "#dc143c");
        assert_eq!(sanitize("color", "#ffffff;", none), "#000000");
        let alpha = Facets {
            alpha: true,
            ..none
        };
        assert_eq!(
            sanitize("color", "transparent", alpha),
            "color(srgb 0 0 0 / 0)"
        );
        let p3 = Facets {
            display_p3: true,
            alpha: true,
            ..none
        };
        assert_eq!(
            sanitize("color", "color(display-p3 3 none .2 / .6)", p3),
            "color(display-p3 3 0 0.2 / 0.6)"
        );
        assert_eq!(sanitize("date", "2024-02-29", none), "2024-02-29");
        assert_eq!(sanitize("date", "2023-02-29", none), "");
        assert_eq!(sanitize("month", "2024-13", none), "");
        assert_eq!(sanitize("week", "2020-W53", none), "2020-W53");
        assert_eq!(sanitize("week", "2021-W53", none), "");
        assert_eq!(sanitize("time", "23:59:59.999", none), "23:59:59.999");
        assert_eq!(number_of("date", "1970-01-02"), Some(86_400_000.));
        assert_eq!(number_of("month", "1969-12"), Some(-1.));
        // 1970-W01 starts on Monday 29 December 1969.
        assert_eq!(number_of("week", "1970-W01"), Some(-259_200_000.));
        assert_eq!(number_of("time", "01:00:01.5"), Some(3_601_500.));
        assert_eq!(
            number_of("datetime-local", "1970-01-01 00:01"),
            Some(60_000.)
        );
        assert_eq!(number_of("number", "1e3"), Some(1000.));
        assert_eq!(sanitize("time", "24:00", none), "");
        assert_eq!(
            sanitize("datetime-local", "2024-01-02 03:04:00.000", none),
            "2024-01-02T03:04"
        );
        assert_eq!(
            sanitize("datetime-local", "2024-01-02T03:04:05.500", none),
            "2024-01-02T03:04:05.5"
        );
    }
}
