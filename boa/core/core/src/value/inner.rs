//! Module implementing the operations for the inner value of a `[super::JsValue]`.
use std::{
    mem::{self, ManuallyDrop},
    ptr::{self, NonNull},
};

use boa_heap::{RawValue, ValueTag};
use boa_string::JsString;

use crate::{JsBigInt, JsSymbol};

mod nan_boxed;
pub(crate) use nan_boxed::NanBoxedValue as InnerValue;

/// Packs an owned [`JsString`] into a `STRING_TAG` [`RawValue`] without touching refcount.
#[inline]
#[must_use]
pub fn pack_string_leaf(value: JsString) -> RawValue {
    let addr = value.into_raw().as_ptr().expose_provenance();
    RawValue::from_string_addr(addr).expect("JsString raw pointer fits in 48-bit aligned RawValue")
}

/// Packs an owned [`JsSymbol`] into a `SYMBOL_TAG` [`RawValue`] without touching refcount.
#[inline]
#[must_use]
pub fn pack_symbol_leaf(value: JsSymbol) -> RawValue {
    let addr = value.into_raw().as_ptr().expose_provenance();
    RawValue::from_symbol_addr(addr).expect("JsSymbol raw pointer fits in 48-bit RawValue")
}

/// Packs an owned [`JsBigInt`] into a `BIGINT_TAG` [`RawValue`] without touching refcount.
#[inline]
#[must_use]
pub fn pack_bigint_leaf(value: JsBigInt) -> RawValue {
    let addr = value.into_raw().as_ptr().expose_provenance();
    RawValue::from_bigint_addr(addr).expect("JsBigInt raw pointer fits in 48-bit aligned RawValue")
}

/// Retains one reference count on an external RC leaf (`JsString`, `JsSymbol`, or `JsBigInt`).
#[inline]
pub fn retain_external_leaf(raw: RawValue) {
    match raw.tag() {
        ValueTag::String => {
            if let Some(addr) = raw.as_pointer_addr()
                && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: `raw` was produced by `pack_string_leaf` and still owns a live `JsString`.
                let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
                mem::forget((*s).clone());
            }
        }
        ValueTag::Symbol => {
            if let Some(addr) = raw.as_pointer_addr()
                && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: `raw` was produced by `pack_symbol_leaf` and still owns a live `JsSymbol`.
                let s = unsafe { ManuallyDrop::new(JsSymbol::from_raw(ptr)) };
                mem::forget((*s).clone());
            }
        }
        ValueTag::BigInt => {
            if let Some(addr) = raw.as_pointer_addr()
                && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: `raw` was produced by `pack_bigint_leaf` and still owns a live `JsBigInt`.
                let b = unsafe { ManuallyDrop::new(JsBigInt::from_raw(ptr.as_ptr())) };
                mem::forget((*b).clone());
            }
        }
        _ => {}
    }
}

/// Releases one reference count on an external RC leaf (`JsString`, `JsSymbol`, or `JsBigInt`).
#[inline]
pub fn release_external_leaf(raw: RawValue) {
    match raw.tag() {
        ValueTag::String => {
            if let Some(addr) = raw.as_pointer_addr()
                && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: Caller transfers ownership of one `JsString` handle packed by `pack_string_leaf`.
                drop(unsafe { JsString::from_raw(ptr) });
            }
        }
        ValueTag::Symbol => {
            if let Some(addr) = raw.as_pointer_addr()
                && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: Caller transfers ownership of one `JsSymbol` handle packed by `pack_symbol_leaf`.
                drop(unsafe { JsSymbol::from_raw(ptr) });
            }
        }
        ValueTag::BigInt => {
            if let Some(addr) = raw.as_pointer_addr()
                && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: Caller transfers ownership of one `JsBigInt` handle packed by `pack_bigint_leaf`.
                drop(unsafe { JsBigInt::from_raw(ptr.as_ptr()) });
            }
        }
        _ => {}
    }
}

/// Clones out the [`JsString`] stored inside a `STRING_TAG` [`RawValue`].
#[inline]
#[must_use]
pub fn clone_string_leaf(raw: RawValue) -> Option<JsString> {
    if raw.tag() != ValueTag::String {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: `raw` was packed by `pack_string_leaf` and remains live for the duration of this borrow.
    let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
    Some((*s).clone())
}

/// Borrows the [`boa_string::JsStr`] stored inside a `STRING_TAG` [`RawValue`] without cloning.
#[inline]
pub fn with_string_leaf_str<R>(
    raw: RawValue,
    f: impl FnOnce(boa_string::JsStr<'_>) -> R,
) -> Option<R> {
    if raw.tag() != ValueTag::String {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: `raw` was packed by `pack_string_leaf` and remains live for the duration of this borrow.
    let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
    Some(f(s.as_str()))
}

/// Clones out the [`JsSymbol`] stored inside a `SYMBOL_TAG` [`RawValue`].
#[inline]
#[must_use]
pub fn clone_symbol_leaf(raw: RawValue) -> Option<JsSymbol> {
    if raw.tag() != ValueTag::Symbol {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: `raw` was packed by `pack_symbol_leaf` and remains live for the duration of this borrow.
    let s = unsafe { ManuallyDrop::new(JsSymbol::from_raw(ptr)) };
    Some((*s).clone())
}

/// Clones out the [`JsBigInt`] stored inside a `BIGINT_TAG` [`RawValue`].
#[inline]
#[must_use]
pub fn clone_bigint_leaf(raw: RawValue) -> Option<JsBigInt> {
    if raw.tag() != ValueTag::BigInt {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: `raw` was packed by `pack_bigint_leaf` and remains live for the duration of this borrow.
    let b = unsafe { ManuallyDrop::new(JsBigInt::from_raw(ptr.as_ptr())) };
    Some((*b).clone())
}

/// Transfers ownership of a [`JsString`] out of a `STRING_TAG` [`RawValue`] without touching refcount.
#[inline]
#[must_use]
pub fn unpack_string_leaf(raw: RawValue) -> Option<JsString> {
    if raw.tag() != ValueTag::String {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: Caller transfers ownership of one `JsString` handle packed by `pack_string_leaf`.
    Some(unsafe { JsString::from_raw(ptr) })
}

/// Transfers ownership of a [`JsSymbol`] out of a `SYMBOL_TAG` [`RawValue`] without touching refcount.
#[inline]
#[must_use]
pub fn unpack_symbol_leaf(raw: RawValue) -> Option<JsSymbol> {
    if raw.tag() != ValueTag::Symbol {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: Caller transfers ownership of one `JsSymbol` handle packed by `pack_symbol_leaf`.
    Some(unsafe { JsSymbol::from_raw(ptr) })
}

/// Transfers ownership of a [`JsBigInt`] out of a `BIGINT_TAG` [`RawValue`] without touching refcount.
#[inline]
#[must_use]
pub fn unpack_bigint_leaf(raw: RawValue) -> Option<JsBigInt> {
    if raw.tag() != ValueTag::BigInt {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
    // SAFETY: Caller transfers ownership of one `JsBigInt` handle packed by `pack_bigint_leaf`.
    Some(unsafe { JsBigInt::from_raw(ptr.as_ptr()) })
}
