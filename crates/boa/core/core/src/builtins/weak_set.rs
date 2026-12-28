//! Core `JsData` representation for ECMAScript `WeakSet` objects.
//!
//! Builtin constructor and `WeakSet.prototype` methods live in `boa_builtins::weak_set`.

use boa_heap::Trace;

use crate::{
    JsData,
    heap::{HeapWeakMap, RawValue},
    object::{JsObject, TracedWeakMap},
};

/// Internal GC-ephemeron set storage for `WeakSet` instances.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Trace, JsData)]
pub struct NativeWeakSet(TracedWeakMap);

#[allow(missing_docs)]
impl NativeWeakSet {
    #[doc(hidden)]
    #[must_use]
    pub fn new() -> Self {
        Self(TracedWeakMap(HeapWeakMap::new()))
    }

    #[doc(hidden)]
    #[must_use]
    pub fn contains_key(&self, key: &JsObject) -> bool {
        self.0
            .0
            .contains_key_hashed(key.cell_ptr(), key.identity_hash())
    }

    #[doc(hidden)]
    pub fn insert(&mut self, key: &JsObject) {
        let _ = self
            .0
            .0
            .insert_hashed(key.cell_ptr(), key.identity_hash(), RawValue::TRUE);
    }

    #[doc(hidden)]
    pub fn remove(&mut self, key: &JsObject) -> bool {
        self.0
            .0
            .remove_hashed(key.cell_ptr(), key.identity_hash())
            .is_some()
    }
}
