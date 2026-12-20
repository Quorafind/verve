//! Intrinsic storage for ECMAScript URI Handling Functions (`decodeURI`, `decodeURIComponent`,
//! `encodeURI`, `encodeURIComponent`).
//!
//! The URI encoder/decoder implementations live in `boa_builtins::uri`.

use boa_heap::Trace;

use crate::{heap::HeapObj, object::JsFunction};

/// Intrinsics for the [`URI Handling Functions`][spec].
///
/// [spec]: https://tc39.es/ecma262/multipage/global-object.html#sec-uri-handling-functions
#[derive(Debug, Trace)]
pub struct UriFunctions {
    /// `%decodeURI%`
    decode_uri: HeapObj,
    /// `%decodeURIComponent%`
    decode_uri_component: HeapObj,
    /// `%encodeURI%`
    encode_uri: HeapObj,
    /// `%encodeURIComponent%`
    encode_uri_component: HeapObj,
}

impl UriFunctions {
    pub(crate) fn uninit(heap: &mut boa_heap::Heap) -> Self {
        let empty_fn = |heap: &mut boa_heap::Heap| {
            HeapObj::from_js_object(JsFunction::empty_intrinsic_function_in(false, heap).into())
        };
        Self {
            decode_uri: empty_fn(heap),
            decode_uri_component: empty_fn(heap),
            encode_uri: empty_fn(heap),
            encode_uri_component: empty_fn(heap),
        }
    }

    /// Returns the `%decodeURI%` intrinsic function.
    #[doc(hidden)]
    #[must_use]
    pub fn decode_uri(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.decode_uri.to_js_object())
    }

    /// Returns the `%decodeURIComponent%` intrinsic function.
    #[doc(hidden)]
    #[must_use]
    pub fn decode_uri_component(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.decode_uri_component.to_js_object())
    }

    /// Returns the `%encodeURI%` intrinsic function.
    #[doc(hidden)]
    #[must_use]
    pub fn encode_uri(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.encode_uri.to_js_object())
    }

    /// Returns the `%encodeURIComponent%` intrinsic function.
    #[doc(hidden)]
    #[must_use]
    pub fn encode_uri_component(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.encode_uri_component.to_js_object())
    }
}
