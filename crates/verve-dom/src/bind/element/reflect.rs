//! Reflected attributes: properties that read and write an element's content attribute by the
//! HTML standard's rules for their IDL type — the keywords an enumerated attribute knows, how a
//! number is parsed out of the attribute's text, and how a set value is written back.

use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, property::PropertyDescriptor};
use verve::native::{arg, closure, js_text, text_of, type_error};

use super::absolute_url;
use crate::bind::dom_error;
use crate::bind::node::{read_dom, with_dom};
use crate::bind::node_of;

/// How a property reflects its attribute: its IDL type, with that type's defaults.
#[derive(Clone, Copy)]
pub enum Reflect {
    /// `DOMString`: the attribute's text, `""` when absent.
    Text,
    /// `DOMString` that `null` sets to `""` rather than `"null"` (`[LegacyNullToEmptyString]`).
    TextOrEmpty,
    /// `DOMString?`: the attribute's text, `null` when absent; setting `null` removes it.
    NullableText,
    /// `nonce`: the element's cryptographic nonce, which the attribute sets but setting the
    /// property does not write back, so a script cannot read it out of the markup.
    Nonce,
    /// `boolean`: whether the attribute is there.
    Flag,
    /// An address: the attribute resolved against the document's, as written when it cannot be.
    Url,
    /// An enumerated attribute: the keyword of the state its value stands for.
    Keyword(&'static Enumerated),
    /// `long`: the integer the attribute holds; the default when absent or not one.
    Long(i32),
    /// `long` limited to non-negative numbers: setting a negative one throws.
    NonNegative(i32),
    /// `unsigned long`: 0 to 2³¹−1.
    Unsigned(u32),
    /// `unsigned long` limited to positive numbers: setting 0 throws.
    Positive(u32),
    /// `unsigned long` limited to positive numbers, with fallback: setting 0 sets the default.
    PositiveOrDefault(u32),
    /// `unsigned long` clamped to a range.
    Clamped { default: u32, min: u32, max: u32 },
    /// `double`.
    Double(f64),
    /// `double` limited to positive numbers: setting zero or less does nothing.
    PositiveDouble(f64),
}

/// An enumerated attribute: its keywords, and what its absent and unknown values stand for.
pub struct Enumerated {
    /// The keywords, as the property gives them back; a value matches one ignoring ASCII case.
    pub keywords: &'static [&'static str],
    /// Keywords that stand for another's state: `("", "anonymous")`.
    pub aliases: &'static [(&'static str, &'static str)],
    /// What the property gives with no attribute; `None` for `null`, and then setting `null`
    /// removes the attribute.
    pub missing: Option<&'static str>,
    /// What it gives for a value that is none of the keywords; `None` for `null`.
    pub invalid: Option<&'static str>,
}

impl Enumerated {
    /// The keyword `value` stands for.
    fn keyword(&self, value: &str) -> Option<&'static str> {
        if let Some(keyword) = self.keywords.iter().find(|k| k.eq_ignore_ascii_case(value)) {
            return Some(keyword);
        }
        self.aliases
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(value))
            .map_or(self.invalid, |(_, keyword)| Some(keyword))
    }
}

/// What a reflected property captures: its attribute's name, and how it reflects it.
#[derive(Clone)]
struct Reflected(JsString, Reflect);

impl boa_gc::Finalize for Reflected {}
// SAFETY: a string and a plain enum of numbers and static data hold no garbage-collected value.
unsafe impl boa_gc::Trace for Reflected {
    boa_gc::empty_trace!();
}

/// Puts a property on `prototype` for each `(property, attribute, how)` it does not have yet:
/// a class's own accessor stands in for an attribute whose property does more than reflect it.
pub fn reflect(
    context: &mut Context,
    prototype: &JsObject,
    list: &[(&str, &str, Reflect)],
) -> JsResult<()> {
    for (property, attribute, how) in list {
        let key = JsString::from(*property);
        if prototype.has_own_property(key.clone(), context)? {
            continue;
        }
        let captures = Reflected(JsString::from(*attribute), *how);
        let getter = closure(
            context,
            &format!("get {property}"),
            0,
            reflected_get,
            captures.clone(),
        );
        let setter = closure(
            context,
            &format!("set {property}"),
            1,
            reflected_set,
            captures,
        );
        prototype.define_property_or_throw(
            key,
            PropertyDescriptor::builder()
                .get(getter)
                .set(setter)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}

/// The largest number an `unsigned long` attribute holds: 2³¹−1, as for a `long`.
const MAX: i64 = i32::MAX as i64;

fn reflected_get(
    this: &JsValue,
    _: &[JsValue],
    r: &Reflected,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let name = r.0.to_std_string_escaped();
    let value = read_dom(cx, |dom| dom.get_attr(id, &name));
    let text = value.as_deref();
    Ok(match r.1 {
        Reflect::Text | Reflect::TextOrEmpty => js_text(text.unwrap_or_default()),
        Reflect::NullableText => text.map_or(JsValue::null(), js_text),
        Reflect::Nonce => js_text(&read_dom(cx, |dom| dom.nonce(id))),
        Reflect::Flag => value.is_some().into(),
        Reflect::Url => js_text(&value.map_or(String::new(), |v| absolute_url(cx, id, v))),
        Reflect::Keyword(set) => text
            .map_or(set.missing, |text| set.keyword(text))
            .map_or(JsValue::null(), js_text),
        Reflect::Long(default) => text
            .and_then(parse_integer)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(default)
            .into(),
        Reflect::NonNegative(default) => text
            .and_then(parse_non_negative)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(default)
            .into(),
        Reflect::Unsigned(default) => unsigned(text, 0, default).into(),
        Reflect::Positive(default) | Reflect::PositiveOrDefault(default) => {
            unsigned(text, 1, default).into()
        }
        Reflect::Clamped { default, min, max } => text
            .and_then(parse_non_negative)
            .map_or(default, |n| n.clamp(min.into(), max.into()) as u32)
            .into(),
        Reflect::Double(default) => text.and_then(parse_float).unwrap_or(default).into(),
        Reflect::PositiveDouble(default) => text
            .and_then(parse_float)
            .filter(|n| *n > 0.)
            .unwrap_or(default)
            .into(),
    })
}

/// The number an `unsigned long` attribute holds when it is at least `min` and fits, else
/// `default`.
fn unsigned(text: Option<&str>, min: i64, default: u32) -> u32 {
    text.and_then(parse_non_negative)
        .filter(|n| (min..=MAX).contains(n))
        .map_or(default, |n| n as u32)
}

fn reflected_set(
    this: &JsValue,
    args: &[JsValue],
    r: &Reflected,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let name = r.0.to_std_string_escaped();
    let value = arg(args, 0);
    let text = match r.1 {
        Reflect::Flag => {
            let on = value.to_boolean();
            remove_or_set(cx, id, &name, on.then_some(""));
            return Ok(JsValue::undefined());
        }
        // A nullable string takes `undefined` as it takes `null`.
        Reflect::Keyword(Enumerated { missing: None, .. }) | Reflect::NullableText
            if value.is_null_or_undefined() =>
        {
            remove_or_set(cx, id, &name, None);
            return Ok(JsValue::undefined());
        }
        Reflect::TextOrEmpty if value.is_null() => String::new(),
        Reflect::Nonce => {
            let nonce = text_of(&value, cx)?;
            with_dom(cx, |dom| dom.set_nonce(id, &nonce));
            return Ok(JsValue::undefined());
        }
        Reflect::Text
        | Reflect::TextOrEmpty
        | Reflect::NullableText
        | Reflect::Url
        | Reflect::Keyword(_) => text_of(&value, cx)?,
        Reflect::Long(_) => value.to_i32(cx)?.to_string(),
        Reflect::NonNegative(_) => {
            let n = value.to_i32(cx)?;
            if n < 0 {
                return Err(index_size(cx, &name, n.into()));
            }
            n.to_string()
        }
        Reflect::Unsigned(default) | Reflect::Clamped { default, .. } => {
            in_range(value.to_u32(cx)?, 0, default).to_string()
        }
        Reflect::Positive(default) => {
            let n = value.to_u32(cx)?;
            if n == 0 {
                return Err(index_size(cx, &name, 0.));
            }
            in_range(n, 1, default).to_string()
        }
        Reflect::PositiveOrDefault(default) => in_range(value.to_u32(cx)?, 1, default).to_string(),
        Reflect::Double(_) => number_text(finite(&value, cx)?, cx)?,
        Reflect::PositiveDouble(_) => {
            let n = finite(&value, cx)?;
            if n <= 0. {
                return Ok(JsValue::undefined());
            }
            number_text(n, cx)?
        }
    };
    remove_or_set(cx, id, &name, Some(&text));
    Ok(JsValue::undefined())
}

fn remove_or_set(cx: &mut Context, id: crate::dom::NodeId, name: &str, value: Option<&str>) {
    with_dom(cx, |dom| match value {
        Some(value) => dom.set_attr(id, name, value),
        None => dom.remove_attr(id, name),
    });
}

/// `n` when it is at least `min` and fits in 31 bits, else `default`: what an `unsigned long`
/// writes to its attribute.
fn in_range(n: u32, min: u32, default: u32) -> u32 {
    if (min..=i32::MAX as u32).contains(&n) {
        n
    } else {
        default
    }
}

/// `value` as a `double`, which is never `NaN` nor infinite.
fn finite(value: &JsValue, cx: &mut Context) -> JsResult<f64> {
    let n = value.to_number(cx)?;
    if n.is_finite() {
        Ok(n)
    } else {
        Err(type_error("The provided double value is non-finite."))
    }
}

/// `n` written as JavaScript writes a number: `1e+25`, `0.5`.
fn number_text(n: f64, cx: &mut Context) -> JsResult<String> {
    Ok(JsValue::from(n).to_string(cx)?.to_std_string_escaped())
}

fn index_size(cx: &mut Context, name: &str, n: f64) -> boa_engine::JsError {
    dom_error(
        cx,
        &format!("The value provided ({n}) is outside the range the '{name}' attribute takes."),
        "IndexSizeError",
    )
}

// ─── The HTML standard's number parsers ─────────────────────────────────────────────────────

/// `text` without the ASCII whitespace it starts with: tab, line feed, form feed, carriage
/// return and space — not the other spaces Unicode knows.
fn skip_space(text: &str) -> &str {
    text.trim_start_matches(['\t', '\n', '\x0C', '\r', ' '])
}

/// The rules for parsing integers: after ASCII whitespace, an optional sign, then digits; what
/// follows the digits is ignored (`"5%"` is 5). Saturates far outside 32 bits.
pub(crate) fn parse_integer(text: &str) -> Option<i64> {
    let text = skip_space(text);
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let end = digits
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let magnitude = digits.as_bytes()[..end].iter().fold(0i64, |n, digit| {
        n.saturating_mul(10).saturating_add(i64::from(digit - b'0'))
    });
    Some(if negative { -magnitude } else { magnitude })
}

/// The rules for parsing non-negative integers: an integer not below zero (`"-0"` is zero).
pub(crate) fn parse_non_negative(text: &str) -> Option<i64> {
    parse_integer(text).filter(|n| *n >= 0)
}

/// The rules for parsing floating-point number values: after ASCII whitespace, an optional
/// sign, digits, a fraction and an exponent, each as far as it goes (`"1. 5"` is 1, `"1e"` is
/// 1, `"1.e2"` is 100: a point after digits may end them); `None` with no digits, or for a
/// number too large for a double.
pub(crate) fn parse_float(text: &str) -> Option<f64> {
    let text = skip_space(text);
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        bytes.get(from..).map_or(0, |rest| {
            rest.iter().take_while(|b| b.is_ascii_digit()).count()
        })
    };
    let start = usize::from(matches!(bytes.first(), Some(b'-' | b'+')));
    let whole = digits(start);
    let mut end = start + whole;
    // A point after digits is taken with what digits follow it, none or more; with no digits
    // before it, it needs one after.
    if bytes.get(end) == Some(&b'.') && (whole > 0 || digits(end + 1) > 0) {
        end += 1 + digits(end + 1);
    } else if whole == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'-' | b'+')));
        let power = digits(end + 1 + sign);
        if power > 0 {
            end += 1 + sign + power;
        }
    }
    let value: f64 = text[..end].parse().ok()?;
    // Adding zero turns -0 into 0, which the standard's set of results has in its place.
    value.is_finite().then_some(value + 0.)
}

#[cfg(test)]
mod tests {
    use super::{parse_float, parse_integer, parse_non_negative};

    #[test]
    fn integers_skip_ascii_whitespace_and_stop_at_the_first_non_digit() {
        assert_eq!(parse_integer(" \t\n7"), Some(7));
        assert_eq!(parse_integer("\u{0B}7"), None);
        assert_eq!(parse_integer("\u{A0}7"), None);
        assert_eq!(parse_integer("+100"), Some(100));
        assert_eq!(parse_integer("5%"), Some(5));
        assert_eq!(parse_integer("1.5"), Some(1));
        assert_eq!(parse_integer("-"), None);
        assert_eq!(parse_integer(""), None);
        assert_eq!(parse_integer("-2147483649"), Some(-2_147_483_649));
        assert_eq!(parse_integer("99999999999999999999999"), Some(i64::MAX));
        assert_eq!(parse_non_negative("-0"), Some(0));
        assert_eq!(parse_non_negative("-1"), None);
    }

    #[test]
    fn floats_take_a_fraction_and_exponent_only_as_far_as_they_go() {
        assert_eq!(parse_float("1."), Some(1.));
        assert_eq!(parse_float(".5"), Some(0.5));
        assert_eq!(parse_float("-.5"), Some(-0.5));
        assert_eq!(parse_float("1e2"), Some(100.));
        assert_eq!(parse_float("1.e2"), Some(100.));
        assert_eq!(parse_float("1. e2"), Some(1.));
        assert_eq!(parse_float(".e2"), None);
        assert_eq!(parse_float("1E-2"), Some(0.01));
        assert_eq!(parse_float("1. 1"), Some(1.));
        assert_eq!(parse_float("1e"), Some(1.));
        assert_eq!(parse_float("1e- 2"), Some(1.));
        assert_eq!(parse_float("+"), None);
        assert_eq!(parse_float("."), None);
        assert_eq!(parse_float("1.8e308"), None);
        assert_eq!(parse_float("-0").map(f64::is_sign_negative), Some(false));
    }
}
