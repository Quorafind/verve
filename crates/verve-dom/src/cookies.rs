//! Where `document.cookie` reads and writes: the embedder's cookie jar, when it has one; and the
//! reading of a `Set-Cookie` line's `Expires` that every jar shares.

/// The cookies a page sees and sets as a script: the embedder's jar, shared with its network
/// stack. A page that has none keeps its cookies in the window for as long as it lives.
pub trait CookieBackend {
    /// What `document.cookie` reads at `url`: the `name=value` pairs of the cookies a script may
    /// see (the `HttpOnly` ones are not among them), joined with `; `.
    fn get(&self, url: &str) -> String;

    /// What `document.cookie = line` does at `url`: `line` is a `Set-Cookie` line, stored if the
    /// jar accepts it from a script.
    fn set(&self, url: &str, line: &str);
}

/// The time the last `Expires` attribute of the `Set-Cookie` line `line` names, in seconds since
/// the Unix epoch; `None` when it has none that reads as a date.
///
/// The date is read as RFC 6265 5.1.1 (and Chromium) reads it, not as HTTP dates are written:
/// the time, the day, the month and the year are found among the tokens in any order, so `05
/// Dec 2026 12:00:00 GMT` and `Wed, 05-Dec-26 12:00:00 GMT` are both read.
pub fn cookie_expires(line: &str) -> Option<i64> {
    line.split(';')
        .skip(1)
        .filter_map(|attribute| {
            let (name, value) = attribute.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("expires")
                .then(|| value.trim())
        })
        .last()
        .and_then(cookie_date)
}

/// Parses an HTTP date (`Last-Modified`, `Expires`, etc.) in seconds since the Unix epoch.
pub(crate) fn parse_http_date(text: &str) -> Option<i64> {
    cookie_date(text.trim())
}

/// RFC 6265 5.1.1's cookie-date, in seconds since the Unix epoch.
fn cookie_date(text: &str) -> Option<i64> {
    let delimiter = |c: char| matches!(c, '\t' | '\x20'..='\x2f' | '\x3b'..='\x40' | '\x5b'..='\x60' | '\x7b'..='\x7e');
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for token in text.split(delimiter).filter(|token| !token.is_empty()) {
        if time.is_none()
            && let Some(found) = clock(token)
        {
            time = Some(found);
        } else if day.is_none()
            && let Some(found) = digits(token, 1, 2)
        {
            day = Some(found);
        } else if month.is_none()
            && let Some(found) = month_of(token)
        {
            month = Some(found);
        } else if year.is_none()
            && let Some(found) = digits(token, 2, 4)
        {
            year = Some(found);
        }
    }
    let (hour, minute, second) = time?;
    let (day, month) = (day?, month?);
    let year = match year? {
        year @ 70..=99 => year + 1900,
        year @ 0..=69 => year + 2000,
        year => year,
    };
    if !(1..=31).contains(&day) || year < 1601 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days_in_month = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > days_in_month {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// `1*2DIGIT ":" 1*2DIGIT ":" 1*2DIGIT`, anything after the seconds' digits ignored.
fn clock(token: &str) -> Option<(i64, i64, i64)> {
    let mut parts = token.splitn(3, ':');
    let hour = digits(parts.next()?, 1, 2)?;
    let minute = digits(parts.next()?, 1, 2)?;
    let rest = parts.next()?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let second = digits(&rest[..end], 1, 2)?;
    Some((hour, minute, second))
}

/// Between `min` and `max` digits at the start of `token`, which may go on with anything but a
/// digit.
fn digits(token: &str, min: usize, max: usize) -> Option<i64> {
    let end = token
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(token.len());
    (min..=max)
        .contains(&end)
        .then(|| token[..end].parse().ok())?
}

/// The month a token names by its first three letters.
fn month_of(token: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let start = token.get(..3)?;
    MONTHS
        .iter()
        .position(|name| start.eq_ignore_ascii_case(name))
        .map(|at| at as i64 + 1)
}

/// Days from 1970-01-01 to the given date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let of_cycle = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
    era * 146_097 + of_cycle - 719_468
}

#[cfg(test)]
mod tests {
    use super::cookie_expires;

    #[test]
    fn an_expiry_is_read_however_it_is_written() {
        let at = 1_791_288_000; // 2026-10-06 12:00:00 UTC
        for line in [
            "a=1; Expires=Tue, 06 Oct 2026 12:00:00 GMT",
            "a=1; expires=06 Oct 2026 12:00:00 GMT",
            "a=1; Expires=Tuesday, 06-Oct-26 12:00:00 GMT; Path=/",
            "a=1; Expires=Tue Oct  6 12:00:00 2026",
            "a=1; Expires=Thu, 01 Jan 1970 00:00:00 GMT; expires=06 October 2026 12:00:00",
        ] {
            assert_eq!(cookie_expires(line), Some(at), "{line}");
        }
        assert_eq!(
            cookie_expires("a=1; Expires=Thu, 01 Jan 1970 00:00:01 GMT"),
            Some(1)
        );
        for line in [
            "a=1",
            "a=1; Max-Age=5",
            "a=1; Expires=31 Feb 2026 12:00:00",
            "a=1; Expires=06 Oct 1500 12:00:00",
            "a=1; Expires=tomorrow",
        ] {
            assert_eq!(cookie_expires(line), None, "{line}");
        }
    }
}
