//! Fast-helper bridge for typed-array `.length` reads from JIT-compiled code.
//!
//! After the J3-A2 cutover to 1-word `ShapeCell`s, the legacy two-word `SiteCache` probe is
//! retired and `typed_array_length` delegates directly to `typed_array_length_guard` and
//! `typed_array_length_read`.

use super::layout::SiteCache;
use crate::{
    Context, JsObject, JsValue,
    builtins::typed_array::object::{typed_array_length_guard, typed_array_length_read},
};

impl SiteCache {
    /// Maximum prototype chain depth reserved on `SiteCache`.
    pub(crate) const CHAIN: usize = 3;

    /// Returns the `length` of `object` when it is a typed array with the intrinsic getter.
    #[inline]
    #[allow(clippy::unused_self)]
    pub(crate) fn typed_array_length(
        &self,
        object: &JsObject,
        context: &Context,
    ) -> Option<JsValue> {
        if typed_array_length_guard(object, context) {
            typed_array_length_read(object)
        } else {
            None
        }
    }
}
