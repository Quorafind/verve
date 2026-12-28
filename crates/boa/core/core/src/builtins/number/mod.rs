//! Core numeric primitives and IEEE-754 operations used across the VM, value model, and JIT.
//!
//! ECMAScript `Number` constructor, prototype methods, and global `isFinite`/`isNaN`/`parseInt`/`parseFloat`
//! live in `boa_builtins::number`.

use boa_macros::js_str;
use boa_string::JsStrVariant;

use crate::{
    JsStr, JsValue,
    value::{AbstractRelation, JsVariant},
};

mod conversions;
pub(crate) use conversions::{f64_to_int32, f64_to_uint32};

/// Core `Number` constants and abstract operations.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
#[allow(missing_docs, missing_copy_implementations)]
pub struct Number;

impl Number {
    /// The `Number.MAX_SAFE_INTEGER` constant (`2^53 - 1`).
    pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991_f64;

    /// The `Number.MIN_SAFE_INTEGER` constant (`-(2^53 - 1)`).
    pub const MIN_SAFE_INTEGER: f64 = -9_007_199_254_740_991_f64;

    /// The `Number.MAX_VALUE` constant (`f64::MAX`).
    pub const MAX_VALUE: f64 = f64::MAX;

    /// The `Number.MIN_VALUE` constant (smallest positive subnormal IEEE-754 `f64`).
    pub const MIN_VALUE: f64 = 5e-324;

    /// Checks if the argument is a finite integer number value.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_integer(val: &JsValue) -> bool {
        match val.variant() {
            JsVariant::Integer32(_) => true,
            JsVariant::Float64(number) => Self::is_float_integer(number),
            _ => false,
        }
    }

    /// Checks if the float argument is an integer.
    #[doc(hidden)]
    #[allow(missing_docs, clippy::float_cmp)]
    pub fn is_float_integer(number: f64) -> bool {
        number.is_finite() && number.trunc() == number
    }

    /// Abstract operation `Number::equal ( x, y )`.
    #[doc(hidden)]
    #[allow(missing_docs, clippy::float_cmp)]
    pub fn equal(x: f64, y: f64) -> bool {
        x == y
    }

    /// Abstract operation `Number::sameValue ( x, y )`.
    #[doc(hidden)]
    #[allow(missing_docs, clippy::float_cmp)]
    pub fn same_value(a: f64, b: f64) -> bool {
        if a.is_nan() && b.is_nan() {
            return true;
        }
        a == b && a.signum() == b.signum()
    }

    /// Abstract operation `Number::sameValueZero ( x, y )`.
    #[doc(hidden)]
    #[allow(missing_docs, clippy::float_cmp)]
    pub fn same_value_zero(x: f64, y: f64) -> bool {
        if x.is_nan() && y.is_nan() {
            return true;
        }
        x == y
    }

    #[doc(hidden)]
    #[allow(missing_docs, clippy::float_cmp)]
    pub fn less_than(x: f64, y: f64) -> AbstractRelation {
        if x.is_nan() || y.is_nan() {
            return AbstractRelation::Undefined;
        }
        if x == y || x == 0.0 && y == -0.0 || x == -0.0 && y == 0.0 {
            return AbstractRelation::False;
        }
        if x.is_infinite() && x.is_sign_positive() {
            return AbstractRelation::False;
        }
        if y.is_infinite() && y.is_sign_positive() {
            return AbstractRelation::True;
        }
        if x.is_infinite() && x.is_sign_negative() {
            return AbstractRelation::True;
        }
        if y.is_infinite() && y.is_sign_negative() {
            return AbstractRelation::False;
        }
        (x < y).into()
    }

    pub(crate) fn not(x: f64) -> i32 {
        let x = f64_to_int32(x);
        !x
    }
}

/// Zero-allocation ECMAScript `parseFloat` core operating directly on a [`JsStr`].
#[doc(hidden)]
#[allow(missing_docs)]
pub fn parse_float_js_str(input: JsStr<'_>) -> f64 {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return f64::NAN;
    }

    let (positive, prefix) = match trimmed.get_expect(0) {
        0x2B => (true, trimmed.get(1..).unwrap_or(JsStr::EMPTY)),
        0x2D => (false, trimmed.get(1..).unwrap_or(JsStr::EMPTY)),
        _ => (true, trimmed),
    };

    if prefix.starts_with(js_str!("Infinity")) {
        return if positive {
            f64::INFINITY
        } else {
            f64::NEG_INFINITY
        };
    }
    if matches!(prefix.get(0), Some(0x49 | 0x69)) {
        return f64::NAN;
    }

    let value = match trimmed.variant() {
        JsStrVariant::Latin1(s) => fast_float2::parse_partial::<f64, _>(s),
        JsStrVariant::Utf16(s) => {
            let s = String::from_utf16_lossy(s);
            fast_float2::parse_partial::<f64, _>(s.as_bytes())
        }
    };

    value.map_or(f64::NAN, |(f, len)| if len > 0 { f } else { f64::NAN })
}

const DEC_DIGITS_LUT: &[u8; 200] = b"0001020304050607080910111213141516171819\
    2021222324252627282930313233343536373839\
    4041424344454647484950515253545556575859\
    6061626364656667686970717273747576777879\
    8081828384858687888990919293949596979899";

/// Formats an `i32` in base 10 directly into a 12-byte stack buffer with zero heap allocation.
#[inline]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn format_i32_bytes(n: i32, buf: &mut [u8; 12]) -> &[u8] {
    let mut v = n.unsigned_abs();
    let mut pos = buf.len();
    while v >= 100 {
        let rem = ((v % 100) as usize) * 2;
        v /= 100;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[rem];
        buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
    }
    if v >= 10 {
        let rem = (v as usize) * 2;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[rem];
        buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
    } else {
        pos -= 1;
        buf[pos] = b'0' + (v as u8);
    }
    if n < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..]
}
