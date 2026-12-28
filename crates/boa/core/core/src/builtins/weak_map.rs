//! Core `JsData` representation for ECMAScript `WeakMap` objects.
//!
//! Builtin constructor and `WeakMap.prototype` methods live in `boa_builtins::weak_map`.

use boa_heap::Trace;

use crate::{
    JsData, JsValue,
    heap::{HeapWeakMap, TracedValue},
    object::{JsObject, TracedWeakMap},
};

/// Internal GC-ephemeron map storage for `WeakMap` instances.
#[derive(Debug, Trace, JsData)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct NativeWeakMap(TracedWeakMap);

#[allow(missing_docs)]
impl NativeWeakMap {
    #[doc(hidden)]
    #[must_use]
    pub fn new() -> Self {
        Self(TracedWeakMap(HeapWeakMap::with_value_drop(
            TracedValue::release_raw,
        )))
    }

    #[doc(hidden)]
    #[must_use]
    pub fn get(&self, key: &JsObject) -> Option<JsValue> {
        self.0
            .0
            .get_hashed(key.cell_ptr(), key.identity_hash())
            .map(|raw| TracedValue::clone_from_raw(raw).to_js_value())
    }

    #[doc(hidden)]
    #[must_use]
    pub fn contains_key(&self, key: &JsObject) -> bool {
        self.0
            .0
            .contains_key_hashed(key.cell_ptr(), key.identity_hash())
    }

    #[doc(hidden)]
    pub fn insert(&mut self, key: &JsObject, value: JsValue) {
        let raw = TracedValue::from_js_value(value).into_raw_forget();
        if let Some(prev) = self
            .0
            .0
            .insert_hashed(key.cell_ptr(), key.identity_hash(), raw)
        {
            TracedValue::release_raw(prev);
        }
    }

    #[doc(hidden)]
    pub fn remove(&mut self, key: &JsObject) -> bool {
        if let Some(prev) = self.0.0.remove_hashed(key.cell_ptr(), key.identity_hash()) {
            TracedValue::release_raw(prev);
            true
        } else {
            false
        }
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    #[doc(hidden)]
    pub fn get_raw(&self, key: boa_heap::CellPtr, hash: u32) -> Option<boa_heap::RawValue> {
        self.0.0.get_hashed(key, hash)
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    #[doc(hidden)]
    pub fn contains_key_raw(&self, key: boa_heap::CellPtr, hash: u32) -> bool {
        self.0.0.contains_key_hashed(key, hash)
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    #[doc(hidden)]
    pub fn insert_raw(&mut self, key: boa_heap::CellPtr, hash: u32, value: boa_heap::RawValue) {
        let raw = TracedValue::clone_from_raw(value).into_raw_forget();
        if let Some(prev) = self.0.0.insert_hashed(key, hash, raw) {
            TracedValue::release_raw(prev);
        }
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    #[doc(hidden)]
    pub fn remove_raw(&mut self, key: boa_heap::CellPtr, hash: u32) -> bool {
        if let Some(prev) = self.0.0.remove_hashed(key, hash) {
            TracedValue::release_raw(prev);
            true
        } else {
            false
        }
    }
}
