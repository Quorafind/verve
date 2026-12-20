//! Intrinsic storage for ECMAScript URI Handling Functions (`decodeURI`, `decodeURIComponent`,
//! `encodeURI`, `encodeURIComponent`).
//!
//! The URI encoder/decoder implementations live in `boa_builtins::uri`.

use boa_heap::Trace;

use crate::{
    heap::HeapObj,
    object::{JsFunction, JsObject},
};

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

    /// Collects all 4 URI handling intrinsic functions in canonical order for snapshot capture.
    pub(crate) fn collect_slots(&self, out: &mut Vec<JsObject>) {
        out.push(self.decode_uri.to_js_object());
        out.push(self.decode_uri_component.to_js_object());
        out.push(self.encode_uri.to_js_object());
        out.push(self.encode_uri_component.to_js_object());
    }

    /// Reconstructs [`UriFunctions`] from canonical snapshot slots.
    pub(crate) fn from_slots(slots: &mut impl Iterator<Item = JsObject>) -> Option<Self> {
        Some(Self {
            decode_uri: HeapObj::from_js_object(slots.next()?),
            decode_uri_component: HeapObj::from_js_object(slots.next()?),
            encode_uri: HeapObj::from_js_object(slots.next()?),
            encode_uri_component: HeapObj::from_js_object(slots.next()?),
        })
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
