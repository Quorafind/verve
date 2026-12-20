//! Utilities to parse, validate and get options in `boa_builtins` (`Temporal`, `Intl`).

use std::{fmt, str::FromStr};

use boa_core::value::JsVariant;
use boa_core::{Context, JsNativeError, JsResult, JsString, JsValue, object::JsObject};

/// A type used as an option parameter for [`get_option`].
pub(crate) trait OptionType: Sized {
    /// Parses a [`JsValue`] into an instance of `Self`.
    fn from_value(value: JsValue, context: &mut Context) -> JsResult<Self>;
}

/// A type that implements [`OptionType`] by parsing a string.
pub(crate) trait ParsableOptionType: FromStr {}

impl<T: ParsableOptionType> OptionType for T
where
    T::Err: fmt::Display,
{
    fn from_value(value: JsValue, context: &mut Context) -> JsResult<Self> {
        value
            .to_string(context)?
            .to_std_string_escaped()
            .parse::<Self>()
            .map_err(|err| JsNativeError::range().with_message(err.to_string()).into())
    }
}

/// Abstract operation [`GetOption ( options, property, type, values, fallback )`][spec].
///
/// [spec]: https://tc39.es/ecma402/#sec-getoption
pub(crate) fn get_option<T: OptionType>(
    options: &JsObject,
    property: JsString,
    context: &mut Context,
) -> JsResult<Option<T>> {
    let value = options.get(property, context)?;
    if value.is_undefined() {
        return Ok(None);
    }
    T::from_value(value, context).map(Some)
}

impl OptionType for bool {
    fn from_value(value: JsValue, _: &mut Context) -> JsResult<Self> {
        Ok(value.to_boolean())
    }
}

impl OptionType for JsString {
    fn from_value(value: JsValue, context: &mut Context) -> JsResult<Self> {
        value.to_string(context)
    }
}

impl OptionType for f64 {
    fn from_value(value: JsValue, context: &mut Context) -> JsResult<Self> {
        value.to_number(context)
    }
}

impl OptionType for u8 {
    fn from_value(value: JsValue, context: &mut Context) -> JsResult<Self> {
        let number = value.to_number(context)?;
        if !number.is_finite() {
            return Err(JsNativeError::range()
                .with_message("numeric option must be finite")
                .into());
        }
        let int = number.trunc();
        if !(f64::from(Self::MIN)..=f64::from(Self::MAX)).contains(&int) {
            return Err(JsNativeError::range()
                .with_message("numeric option out of u8 range")
                .into());
        }
        Ok(int as Self)
    }
}

impl OptionType for JsValue {
    fn from_value(value: JsValue, _: &mut Context) -> JsResult<Self> {
        Ok(value)
    }
}

/// Abstract operation [`GetOptionsObject ( options )`][spec].
///
/// [spec]: https://tc39.es/ecma402/#sec-getoptionsobject
pub(crate) fn get_options_object(options: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    match options.variant() {
        JsVariant::Undefined => Ok(JsObject::with_null_proto_in(&mut context.heap)),
        JsVariant::Object(obj) => Ok(obj.clone()),
        _ => Err(JsNativeError::typ()
            .with_message("GetOptionsObject: provided options is not an object")
            .into()),
    }
}
