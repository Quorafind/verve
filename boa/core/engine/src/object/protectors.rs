//! Per-realm global [`ProtectorCell`]s and `ObjectFlags::WATCHED` invalidation hooks
//! (`docs/jit-v2/02-objects.md`).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::TypeId;
use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, HeapCell, RawValue,
    SizeRule, Trace, Visitor, cell_prefix_ref, cell_ptr_from_raw_value, managed_payload_ref,
    raw_value_slot_ref,
};
use boa_jit_abi::ShapeFlags;
use boa_macros::js_str;

use crate::JsSymbol;
use crate::builtins::typed_array::TypedArrayKind;
use crate::context::intrinsics::Intrinsics;
use crate::property::PropertyKey;
use crate::string::StaticJsStrings;

use super::JsObject;
use super::cell::{cell_header, cell_shape_ptr};
use super::prototype::{ProtoInfo, ensure_proto_info_in};
use super::shape::v2::{ShapeCell, TempRoot, raw_from_opt_cell};

pub(crate) const PROTECTOR_COUNT: usize = 10;

/// Global invariant guarded by a per-realm [`ProtectorCell`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum ProtectorKind {
    NoElements = 0,
    ArraySpecies = 1,
    ArrayIterator = 2,
    TypedArrayLength = 3,
    RegExpExec = 4,
    StringIterator = 5,
    MapIterator = 6,
    SetIterator = 7,
    PromiseThen = 8,
    PromiseResolve = 9,
}

impl ProtectorKind {
    const fn bit(self) -> u16 {
        1u16 << (self as u8)
    }
}

const ALL_ITERATORS_MASK: u16 = ProtectorKind::ArrayIterator.bit()
    | ProtectorKind::StringIterator.bit()
    | ProtectorKind::MapIterator.bit()
    | ProtectorKind::SetIterator.bit();
const ALL_PROTECTORS_MASK: u16 = (1u16 << PROTECTOR_COUNT) - 1;

/// Fixed 16-byte heap cell representing a monotonic (one-way) global invariant.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ProtectorCell {
    header: CellHeader,
    intact: Cell<u8>,
    _pad: [u8; 7],
}

const _: () = {
    assert!(size_of::<ProtectorCell>() == 16 && align_of::<ProtectorCell>() == CELL_ALIGN);
    assert!(offset_of!(ProtectorCell, header) == 0);
};

impl HeapCell for ProtectorCell {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

fn trace_empty(_cell: CellRef<'_>, _visitor: &mut Visitor) {}

static PROTECTOR_CELL_KIND: CellKind = CellKind {
    name: "ProtectorCell",
    size: SizeRule::Fixed(size_of::<ProtectorCell>()),
    trace: trace_empty,
    finalize: None,
    type_id: TypeId::of::<ProtectorCell>,
};
static PROTECTOR_CELL_SHAPE: CellShape = CellShape {
    kind: &PROTECTOR_CELL_KIND,
};

#[derive(Debug)]
struct ProtectorsTable {
    cells: [Cell<RawValue>; PROTECTOR_COUNT],
    /// Monotonic bitmask of still-intact protectors (bit `i` == 1 iff `ProtectorKind(i)` intact)
    /// at a fixed off-heap address so T2 native calls verify all protector dependencies in O(1).
    intact_mask: Box<Cell<u16>>,
}

impl Trace for ProtectorsTable {
    fn trace(&self, visitor: &mut Visitor) {
        for slot in &self.cells {
            visitor.visit_raw_value_slot(raw_value_slot_ref(slot));
        }
    }
}

/// Per-realm table of 10 [`ProtectorCell`]s embedded on [`Intrinsics`].
#[derive(Debug)]
pub(crate) struct Protectors(Cell<RawValue>);

impl Trace for Protectors {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
    }
}

impl Protectors {
    pub(crate) fn new_in(heap: &mut Heap) -> Self {
        let mut roots = Vec::with_capacity(PROTECTOR_COUNT);
        for _ in 0..PROTECTOR_COUNT {
            roots.push(TempRoot::new(heap.alloc_fixed(
                &PROTECTOR_CELL_SHAPE,
                ProtectorCell {
                    header: CellHeader::new(&PROTECTOR_CELL_SHAPE),
                    intact: Cell::new(1),
                    _pad: [0; 7],
                },
            )));
        }
        let cells =
            core::array::from_fn(|i| Cell::new(raw_from_opt_cell(Some(roots[i].cell_ptr()))));
        let table_cell = heap.alloc_managed_raw(ProtectorsTable {
            cells,
            intact_mask: Box::new(Cell::new(ALL_PROTECTORS_MASK)),
        });
        Self(Cell::new(raw_from_opt_cell(Some(table_cell))))
    }

    fn table_ptr(&self) -> CellPtr {
        cell_ptr_from_raw_value(self.0.get()).expect("ProtectorsTable must stay live")
    }

    #[inline]
    pub(crate) fn is_intact(&self, kind: ProtectorKind) -> bool {
        // SAFETY: `ProtectorsTable` and its `ProtectorCell`s are live under no-GC.
        let table = unsafe { managed_payload_ref::<ProtectorsTable>(self.table_ptr()) };
        let cell = cell_ptr_from_raw_value(table.cells[kind as usize].get())
            .expect("ProtectorCell slot must stay live");
        unsafe { cell_prefix_ref::<ProtectorCell>(cell) }
            .intact
            .get()
            != 0
    }

    /// Returns the monotonic intact-protector bitmask (`bit i == 1` iff `ProtectorKind(i)` intact).
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub(crate) fn intact_mask(&self) -> u16 {
        // SAFETY: `ProtectorsTable` is live under no-GC.
        let table = unsafe { managed_payload_ref::<ProtectorsTable>(self.table_ptr()) };
        table.intact_mask.get()
    }

    /// Returns a stable off-heap pointer to the monotonic intact-protector bitmask (`u16`).
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub(crate) fn intact_mask_ptr(&self) -> *const u16 {
        // SAFETY: `ProtectorsTable` is live under no-GC and `intact_mask` is heap-boxed.
        let table = unsafe { managed_payload_ref::<ProtectorsTable>(self.table_ptr()) };
        table.intact_mask.as_ref().as_ptr().cast_const()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WatchedMutation<'a> {
    Property(&'a PropertyKey),
    Index,
    Prototype,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchedRole {
    ObjectProto,
    ArrayProto,
    ArrayCtor,
    IteratorProto,
    IterProto(ProtectorKind),
    IterableProto(ProtectorKind),
    TypedArrayProto,
    RegExpProto,
    PromiseCtor,
    PromiseProto,
}

#[derive(Debug)]
struct WatchedEntry {
    role: WatchedRole,
    protectors: Cell<RawValue>,
}

impl Trace for WatchedEntry {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.protectors));
    }
}

fn arm_obj(obj: &JsObject, role: WatchedRole, intrinsics: &Intrinsics, heap: &mut Heap) {
    let obj_root = TempRoot::new(obj.cell_ptr());
    let table_root = TempRoot::new(intrinsics.protectors().table_ptr());
    cell_header(obj_root.cell_ptr()).set_watched();
    let info_root = TempRoot::new(ensure_proto_info_in(
        obj_root.cell_ptr(),
        false,
        ShapeFlags::WATCHED,
        heap,
    ));
    let entry = heap.alloc_managed_raw(WatchedEntry {
        role,
        protectors: Cell::new(raw_from_opt_cell(Some(table_root.cell_ptr()))),
    });
    let live_info = info_root.cell_ptr();
    ProtoInfo::from_cell(live_info).set_watched(live_info, raw_from_opt_cell(Some(entry)));
}

/// Arms `ObjectFlags::WATCHED` on all protector-watched intrinsics at the end of `Realm::initialize`.
pub(crate) fn arm_watched_intrinsics(intrinsics: &Intrinsics, heap: &mut Heap) {
    let ctors = intrinsics.constructors();
    let iters = intrinsics.objects().iterator_prototypes();
    for (obj, role) in [
        (ctors.object().prototype(), WatchedRole::ObjectProto),
        (ctors.array().prototype(), WatchedRole::ArrayProto),
        (ctors.array().constructor(), WatchedRole::ArrayCtor),
        (ctors.iterator().prototype(), WatchedRole::IteratorProto),
        (
            ctors.typed_array().prototype(),
            WatchedRole::TypedArrayProto,
        ),
        (ctors.regexp().prototype(), WatchedRole::RegExpProto),
        (ctors.promise().constructor(), WatchedRole::PromiseCtor),
        (ctors.promise().prototype(), WatchedRole::PromiseProto),
    ] {
        arm_obj(&obj, role, intrinsics, heap);
    }
    for (obj, kind) in [
        (iters.array(), ProtectorKind::ArrayIterator),
        (iters.string(), ProtectorKind::StringIterator),
        (iters.map(), ProtectorKind::MapIterator),
        (iters.set(), ProtectorKind::SetIterator),
    ] {
        arm_obj(&obj, WatchedRole::IterProto(kind), intrinsics, heap);
    }
    for (obj, kind) in [
        (ctors.string().prototype(), ProtectorKind::StringIterator),
        (ctors.map().prototype(), ProtectorKind::MapIterator),
        (ctors.set().prototype(), ProtectorKind::SetIterator),
    ] {
        arm_obj(&obj, WatchedRole::IterableProto(kind), intrinsics, heap);
    }
    let ta_kinds = [
        TypedArrayKind::Int8,
        TypedArrayKind::Uint8,
        TypedArrayKind::Uint8Clamped,
        TypedArrayKind::Int16,
        TypedArrayKind::Uint16,
        TypedArrayKind::Int32,
        TypedArrayKind::Uint32,
        TypedArrayKind::BigInt64,
        TypedArrayKind::BigUint64,
        #[cfg(feature = "float16")]
        TypedArrayKind::Float16,
        TypedArrayKind::Float32,
        TypedArrayKind::Float64,
    ];
    for kind in ta_kinds {
        let proto = (kind.standard_constructor())(ctors).prototype();
        arm_obj(&proto, WatchedRole::TypedArrayProto, intrinsics, heap);
    }
}

fn is_str(key: &PropertyKey, expected: boa_string::JsStr<'_>) -> bool {
    matches!(key, PropertyKey::String(s) if *s == expected)
}

fn is_sym(key: &PropertyKey, expected: &JsSymbol) -> bool {
    matches!(key, PropertyKey::Symbol(s) if s == expected)
}

fn invalidation_mask(role: WatchedRole, mutation: WatchedMutation<'_>) -> u16 {
    let is_proto = matches!(mutation, WatchedMutation::Prototype);
    let key = match mutation {
        WatchedMutation::Property(k) => Some(k),
        _ => None,
    };
    let is_idx = matches!(
        mutation,
        WatchedMutation::Index | WatchedMutation::Property(PropertyKey::Index(_))
    );
    let is_iter_step = |k: &PropertyKey| is_str(k, js_str!("next")) || is_str(k, js_str!("return"));
    let is_ta_len = |k: &PropertyKey| {
        is_str(k, StaticJsStrings::LENGTH.as_str())
            || is_str(k, js_str!("byteLength"))
            || is_str(k, js_str!("byteOffset"))
    };
    match role {
        WatchedRole::ObjectProto if is_proto => ALL_PROTECTORS_MASK,
        WatchedRole::ObjectProto if is_idx => ProtectorKind::NoElements.bit(),
        WatchedRole::ObjectProto => match key {
            Some(k) if is_iter_step(k) || is_sym(k, &JsSymbol::iterator()) => ALL_ITERATORS_MASK,
            Some(k) if is_str(k, js_str!("then")) => ProtectorKind::PromiseThen.bit(),
            Some(k) if is_str(k, js_str!("constructor")) => {
                ProtectorKind::ArraySpecies.bit()
                    | ProtectorKind::PromiseThen.bit()
                    | ProtectorKind::PromiseResolve.bit()
            }
            Some(k) if is_ta_len(k) => ProtectorKind::TypedArrayLength.bit(),
            _ => 0,
        },
        WatchedRole::ArrayProto if is_proto => {
            ProtectorKind::NoElements.bit()
                | ProtectorKind::ArraySpecies.bit()
                | ProtectorKind::ArrayIterator.bit()
        }
        WatchedRole::ArrayProto if is_idx => ProtectorKind::NoElements.bit(),
        WatchedRole::ArrayProto => match key {
            Some(k) if is_str(k, js_str!("constructor")) => ProtectorKind::ArraySpecies.bit(),
            Some(k) if is_sym(k, &JsSymbol::iterator()) => ProtectorKind::ArrayIterator.bit(),
            _ => 0,
        },
        WatchedRole::ArrayCtor
            if is_proto || key.is_some_and(|k| is_sym(k, &JsSymbol::species())) =>
        {
            ProtectorKind::ArraySpecies.bit()
        }
        WatchedRole::IteratorProto if is_proto || key.is_some_and(is_iter_step) => {
            ALL_ITERATORS_MASK
        }
        WatchedRole::IterProto(kind) if is_proto || key.is_some_and(is_iter_step) => kind.bit(),
        WatchedRole::IterableProto(kind)
            if is_proto || key.is_some_and(|k| is_sym(k, &JsSymbol::iterator())) =>
        {
            kind.bit()
        }
        WatchedRole::TypedArrayProto if is_proto || key.is_some_and(is_ta_len) => {
            ProtectorKind::TypedArrayLength.bit()
        }
        WatchedRole::RegExpProto if is_proto || key.is_some() => ProtectorKind::RegExpExec.bit(),
        WatchedRole::PromiseCtor
            if is_proto
                || key.is_some_and(|k| {
                    is_str(k, js_str!("resolve")) || is_sym(k, &JsSymbol::species())
                }) =>
        {
            ProtectorKind::PromiseResolve.bit()
        }
        WatchedRole::PromiseProto
            if is_proto || key.is_some_and(|k| is_str(k, js_str!("constructor"))) =>
        {
            ProtectorKind::PromiseThen.bit() | ProtectorKind::PromiseResolve.bit()
        }
        WatchedRole::PromiseProto if key.is_some_and(|k| is_str(k, js_str!("then"))) => {
            ProtectorKind::PromiseThen.bit()
        }
        _ => 0,
    }
}

/// Invalidates the exact realm's [`ProtectorCell`]s affected by `mutation` on `obj_cell`.
#[inline]
pub(crate) fn notify_watched_mutation(obj_cell: CellPtr, mutation: WatchedMutation<'_>) {
    if cell_header(obj_cell).is_watched() {
        notify_watched_mutation_slow(obj_cell, mutation);
    }
}

#[cold]
fn notify_watched_mutation_slow(obj_cell: CellPtr, mutation: WatchedMutation<'_>) {
    // SAFETY: `obj_cell`'s `ShapeCell`, `ProtoInfo`, `WatchedEntry`, and `ProtectorsTable` are live under no-GC.
    let Some(info_ptr) = unsafe { ShapeCell::from_cell(cell_shape_ptr(obj_cell)) }.proto_info_ptr()
    else {
        return;
    };
    let Some(entry_ptr) = ProtoInfo::from_cell(info_ptr).watched_ptr() else {
        return;
    };
    let entry = unsafe { managed_payload_ref::<WatchedEntry>(entry_ptr) };
    let mask = invalidation_mask(entry.role, mutation);
    if mask != 0
        && let Some(table_ptr) = cell_ptr_from_raw_value(entry.protectors.get())
    {
        let table = unsafe { managed_payload_ref::<ProtectorsTable>(table_ptr) };
        table.intact_mask.set(table.intact_mask.get() & !mask);
        for idx in 0..PROTECTOR_COUNT {
            if (mask & (1u16 << idx)) != 0
                && let Some(cell) = cell_ptr_from_raw_value(table.cells[idx].get())
            {
                unsafe { cell_prefix_ref::<ProtectorCell>(cell) }
                    .intact
                    .set(0);
            }
        }
    }
}
