//! Transitional JIT v1 object-layout bridge kept while JIT v2 (J4+) replaces Cranelift inline
//! object accesses.
//!
//! After the J3-A2 cutover to 32B `ObjectHeader` + `HEAP_SHAPE_BIT` 1-word `ShapeCell`, the legacy
//! `VTableObject`/`PropertyMap` inline probes intentionally return `None` so compiled code routes
//! property and element accesses through the fast helpers (`vm/jit/helpers.rs`).

use std::{cell::Cell, mem::offset_of};

use super::typed_elements::TypedLayout;
use crate::JsObject;

/// Legacy byte-offset table retained so `vm/jit/compiler.rs` compiles cleanly while JIT v2
/// (Phase J4) is being built. Always `None` from [`object_layout`] after J3-A2.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct ObjectLayout {
    pub(crate) flag: i32,
    pub(crate) vtable: i32,
    pub(crate) shape: i32,
    pub(crate) storage_ptr: i32,
    pub(crate) storage_len: i32,
    pub(crate) extensible: i32,
    pub(crate) indexed: i32,
    pub(crate) thin_len: i32,
    pub(crate) thin_data: i32,
    pub(crate) collections: *const Cell<u64>,
    pub(crate) typed: Option<TypedLayout>,
}

impl ObjectLayout {
    pub(crate) const DENSE_I32: i64 = 0;
    pub(crate) const DENSE_F64: i64 = 1;
    pub(crate) const DENSE_ELEMENT: i64 = 2;
}

/// Returns `None` after the J3-A2 object layout cutover; compiled code uses the fast helpers until
/// JIT v2 inline caches land in J4+.
#[inline]
pub(crate) const fn object_layout() -> Option<ObjectLayout> {
    None
}

/// Per-site cache structure kept for Cranelift codegen compatibility until JIT v2 replaces it.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct SiteCache {
    pub(crate) shape: [Cell<u64>; 2],
    pub(crate) collections: Cell<u64>,
    pub(crate) slot: Cell<u64>,
    pub(crate) chain: [[Cell<u64>; 2]; Self::CHAIN],
    pub(crate) lens: [Cell<u32>; Self::CHAIN + 1],
    pub(crate) objects: [Cell<u64>; Self::CHAIN],
    pub(crate) getter: Cell<u64>,
    pub(crate) depth: Cell<u32>,
}

impl SiteCache {
    pub(crate) const SHAPE: i32 = offset_of!(Self, shape) as i32;
    pub(crate) const COLLECTIONS: i32 = offset_of!(Self, collections) as i32;
    pub(crate) const SLOT: i32 = offset_of!(Self, slot) as i32;

    pub(crate) fn new() -> Self {
        Self {
            shape: [Cell::new(0), Cell::new(0)],
            collections: Cell::new(u64::MAX),
            slot: Cell::new(0),
            chain: std::array::from_fn(|_| [Cell::new(0), Cell::new(0)]),
            lens: std::array::from_fn(|_| Cell::new(0)),
            objects: std::array::from_fn(|_| Cell::new(0)),
            getter: Cell::new(0),
            depth: Cell::new(0),
        }
    }

    /// No-op after J3-A2 (`object_layout()` is always `None`).
    #[inline]
    #[allow(clippy::unused_self)]
    pub(crate) fn fill(&self, _object: &JsObject, _slot: u32, _layout: &ObjectLayout) {}
}

#[cfg(test)]
thread_local! {
    /// How many times a site was filled on this thread (`0` after J3-A2 cutover).
    pub(crate) static FILLS: Cell<u64> = const { Cell::new(0) };
}
