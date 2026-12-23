//! In-heap [`CacheIrStub`] cells, [`FastStub`] shortcuts, and polymorphic chain management (J5-2).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};

use boa_heap::{CellPtr, Heap, ManagedCell, Trace, Visitor, WeakSlot, weak_slot_ref};
use boa_jit_abi::FeedbackIcState;

use crate::JsString;
use crate::heap::{HeapBox, HeapOptCell};
use crate::object::prototype::ValidityCell;
use crate::object::shape::v2::TempRoot;
use crate::vm::feedback::FeedbackVector;

use super::ops::{CacheIrDecoder, CacheIrInstr, hash_stub_ops, verify_cache_ir};

/// Maximum stubs chained in a single polymorphic IC slot before transitioning to `Megamorphic`.
pub const MAX_IC_STUBS: usize = 4;

/// Classification of an inline cache site.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum IcKind {
    GetNamed = 0,
    SetNamed = 1,
    GetKeyed = 2,
    SetKeyed = 3,
    GetGlobal = 4,
    HasProperty = 5,
    InstanceOf = 6,
}

impl IcKind {
    /// Expected number of initial input operands passed into stubs of this IC kind.
    #[inline]
    #[must_use]
    pub const fn input_count(self) -> u16 {
        match self {
            Self::GetNamed | Self::GetGlobal => 1,
            Self::SetNamed | Self::GetKeyed | Self::HasProperty | Self::InstanceOf => 2,
            Self::SetKeyed => 3,
        }
    }
}

/// Kind of weak heap cell held inside a [`StubFieldEntry`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StubFieldKind {
    Shape = 0,
    Holder = 1,
    ValidityCell = 2,
    Function = 3,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StubFieldTag {
    WeakCell = 0,
    Offset = 1,
    Int = 2,
    Key = 3,
}

/// Out-of-line constant data field referenced by `FieldIdx` from a `CacheIR` opcode stream.
///
/// Uses a fixed `#[repr(C)]` layout so compiled T1 `CacheIR` stubs read live GC-updated
/// [`WeakSlot`] pointers at offset `0` and scalar constants (`Offset`/`Int`) at offset `8`
/// directly from `fields_ptr + idx * STUB_FIELD_STRIDE`.
#[repr(C)]
#[derive(Debug)]
pub struct StubFieldEntry {
    weak: WeakSlot,
    scalar: u64,
    tag: StubFieldTag,
    weak_kind: StubFieldKind,
    key: Option<JsString>,
}

/// Byte stride between adjacent [`StubFieldEntry`] records in `CacheIrStub::fields`.
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const STUB_FIELD_STRIDE: usize = size_of::<StubFieldEntry>();
/// Byte offset of [`WeakSlot`] (`Option<CellPtr>`, 8B) inside [`StubFieldEntry`].
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const STUB_FIELD_WEAK_OFFSET: usize = offset_of!(StubFieldEntry, weak);
/// Byte offset of `scalar` (`u64`) inside [`StubFieldEntry`].
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const STUB_FIELD_SCALAR_OFFSET: usize = offset_of!(StubFieldEntry, scalar);

const _: () = {
    assert!(size_of::<WeakSlot>() == 8);
    assert!(STUB_FIELD_WEAK_OFFSET == 0);
    assert!(STUB_FIELD_SCALAR_OFFSET == 8);
};

impl StubFieldEntry {
    #[inline]
    #[must_use]
    pub fn weak_cell(kind: StubFieldKind, cell: CellPtr) -> Self {
        Self {
            weak: WeakSlot::new(Some(cell)),
            scalar: 0,
            tag: StubFieldTag::WeakCell,
            weak_kind: kind,
            key: None,
        }
    }

    #[inline]
    #[must_use]
    pub const fn offset(v: u32) -> Self {
        Self {
            weak: WeakSlot::new(None),
            scalar: v as u64,
            tag: StubFieldTag::Offset,
            weak_kind: StubFieldKind::Shape,
            key: None,
        }
    }

    #[inline]
    #[must_use]
    pub const fn int(v: i32) -> Self {
        Self {
            weak: WeakSlot::new(None),
            scalar: (v as i64).cast_unsigned(),
            tag: StubFieldTag::Int,
            weak_kind: StubFieldKind::Shape,
            key: None,
        }
    }

    #[inline]
    #[must_use]
    pub fn key(k: JsString) -> Self {
        Self {
            weak: WeakSlot::new(None),
            scalar: 0,
            tag: StubFieldTag::Key,
            weak_kind: StubFieldKind::Shape,
            key: Some(k),
        }
    }

    #[inline]
    #[must_use]
    pub fn as_cell(&self) -> Option<CellPtr> {
        (self.tag == StubFieldTag::WeakCell)
            .then(|| self.weak.get())
            .flatten()
    }

    #[inline]
    #[must_use]
    pub const fn as_offset(&self) -> Option<u32> {
        if matches!(self.tag, StubFieldTag::Offset) {
            #[allow(clippy::cast_possible_truncation)]
            Some(self.scalar as u32)
        } else {
            None
        }
    }

    #[inline]
    #[must_use]
    pub const fn as_int(&self) -> Option<i32> {
        if matches!(self.tag, StubFieldTag::Int) {
            #[allow(clippy::cast_possible_truncation)]
            Some((self.scalar as u32).cast_signed())
        } else {
            None
        }
    }

    #[inline]
    #[must_use]
    pub fn as_key(&self) -> Option<&JsString> {
        (self.tag == StubFieldTag::Key)
            .then_some(self.key.as_ref())
            .flatten()
    }

    /// Returns `true` if this field holds a dead weak reference or an invalidated `ValidityCell`.
    #[inline]
    #[must_use]
    pub fn is_stale(&self) -> bool {
        if self.tag != StubFieldTag::WeakCell {
            return false;
        }
        match self.weak.get() {
            None => true,
            Some(cell) if self.weak_kind == StubFieldKind::ValidityCell => {
                !ValidityCell::is_valid_cell(cell)
            }
            Some(_) => false,
        }
    }

    fn same_entry(&self, other: &Self) -> bool {
        if self.tag != other.tag {
            return false;
        }
        match self.tag {
            StubFieldTag::WeakCell => {
                self.weak_kind == other.weak_kind && self.weak.get() == other.weak.get()
            }
            StubFieldTag::Offset | StubFieldTag::Int => self.scalar == other.scalar,
            StubFieldTag::Key => self.key == other.key,
        }
    }
}

impl Trace for StubFieldEntry {
    fn trace(&self, visitor: &mut Visitor) {
        match self.tag {
            StubFieldTag::WeakCell => {
                visitor.note_weak_container();
                visitor.visit_weak_slot(weak_slot_ref(&self.weak));
            }
            StubFieldTag::Key => {
                if let Some(ref s) = self.key {
                    s.trace(visitor);
                }
            }
            StubFieldTag::Offset | StubFieldTag::Int => {}
        }
    }
}

/// Fast-path pre-decoded dispatch tag avoiding linear bytecode interpretation in T0 for the most
/// frequent property and element patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastStub {
    None,
    OwnFixedLoad {
        shape_field: u16,
        slot_index: u32,
    },
    OwnDynamicLoad {
        shape_field: u16,
        dynamic_index: u32,
    },
    ProtoLoad {
        shape_field: u16,
        validity_field: u16,
        holder_field: u16,
        slot_index: u32,
        in_object: bool,
    },
    ProtoGetter {
        shape_field: u16,
        validity_field: u16,
        getter_field: u16,
    },
    OwnFixedStore {
        shape_field: u16,
        slot_index: u32,
    },
    OwnDynamicStore {
        shape_field: u16,
        dynamic_index: u32,
    },
    ArrayLength,
    StringLength,
    StringChar,
    TypedArrayLengthSub {
        shape_field: u16,
        validity_field: u16,
    },
    DenseElementLoad,
    DenseElementStore,
    TypedElementLoad,
    TypedElementStore,
}

/// In-heap `CacheIR` stub cell linked from a [`FeedbackVector`] `Ic` slot.
///
/// The leading fields (`jit_entry`, `next`, `fields_ptr`) sit at fixed `#[repr(C)]` offsets inside
/// `ManagedCell<CacheIrStub>` so T1 IC sites can traverse the polymorphic chain and dispatch shared
/// compiled native stubs directly in machine code.
#[repr(C)]
#[derive(Debug)]
pub struct CacheIrStub {
    /// Compiled native stub entry address (`0` when unsupported or JIT is disabled).
    pub jit_entry: Cell<usize>,
    /// Next stub cell in polymorphic chain (`RawValue::NULL` or `OBJECT_TAG | next_cell`).
    pub next: HeapOptCell,
    /// Stable pointer to `fields[0]` (heap-allocated `Box<[StubFieldEntry]>` never moves).
    pub fields_ptr: *const StubFieldEntry,
    pub kind: IcKind,
    pub ops: Box<[u8]>,
    pub fields: Box<[StubFieldEntry]>,
    pub fast: FastStub,
    pub ops_hash: u64,
    /// `TypedArrayKind` discriminant (`u8::MAX` when not a `TypedArray` stub), used by T2 MIR.
    pub typed_kind: u8,
}

/// Byte offset from `ManagedCell<CacheIrStub>` start to `CacheIrStub::jit_entry` (`usize`).
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const STUB_JIT_ENTRY_OFFSET: usize =
    boa_heap::cell_header_payload_offset::<CacheIrStub>() + offset_of!(CacheIrStub, jit_entry);
/// Byte offset from `ManagedCell<CacheIrStub>` start to `CacheIrStub::next` (`RawValue`).
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const STUB_NEXT_OFFSET: usize =
    boa_heap::cell_header_payload_offset::<CacheIrStub>() + offset_of!(CacheIrStub, next);
/// Byte offset from `ManagedCell<CacheIrStub>` start to `CacheIrStub::fields_ptr` (`*const`).
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const STUB_FIELDS_PTR_OFFSET: usize =
    boa_heap::cell_header_payload_offset::<CacheIrStub>() + offset_of!(CacheIrStub, fields_ptr);

const _: () = {
    assert!(align_of::<CacheIrStub>() <= boa_heap::CELL_ALIGN);
    assert!(
        size_of::<ManagedCell<CacheIrStub>>()
            >= boa_heap::cell_header_payload_offset::<CacheIrStub>() + size_of::<CacheIrStub>()
    );
    assert!(STUB_JIT_ENTRY_OFFSET == 8);
    assert!(STUB_NEXT_OFFSET == 16);
    assert!(STUB_FIELDS_PTR_OFFSET == 24);
};

impl Trace for CacheIrStub {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        for field in &self.fields {
            field.trace(visitor);
        }
        self.next.trace(visitor);
    }
}

impl CacheIrStub {
    /// Verifies `ops` and constructs a new [`CacheIrStub`] with derived [`FastStub`] shortcut.
    pub fn new(
        kind: IcKind,
        ops: Box<[u8]>,
        fields: Box<[StubFieldEntry]>,
    ) -> Result<Self, &'static str> {
        verify_cache_ir(&ops, fields.len(), kind.input_count())?;
        let fast = detect_fast_stub(kind, &ops, &fields);
        let ops_hash = hash_stub_ops(kind as u8, &ops);
        let fields_ptr = fields.as_ptr();
        Ok(Self {
            jit_entry: Cell::new(0),
            next: HeapOptCell::none(),
            fields_ptr,
            kind,
            ops,
            fields,
            fast,
            ops_hash,
            typed_kind: u8::MAX,
        })
    }

    /// Returns `true` if any weak cell referenced by this stub was collected or invalidated.
    #[inline]
    #[must_use]
    pub fn is_stale(&self) -> bool {
        self.fields.iter().any(StubFieldEntry::is_stale)
    }

    /// Returns `true` when two stubs have identical opcode streams and live field data.
    #[must_use]
    pub fn matches_stub(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.ops_hash == other.ops_hash
            && self.ops == other.ops
            && self.fields.len() == other.fields.len()
            && self
                .fields
                .iter()
                .zip(other.fields.iter())
                .all(|(a, b)| a.same_entry(b))
    }

    /// Borrows a live `ManagedCell<CacheIrStub>` payload reference.
    ///
    /// # Safety
    /// Caller guarantees `cell` is a live, non-forwarded `ManagedCell<CacheIrStub>`.
    #[inline]
    #[must_use]
    pub unsafe fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Caller upholds live `ManagedCell<CacheIrStub>` invariant.
        unsafe { boa_heap::managed_payload_ref::<Self>(cell) }
    }
}

fn detect_fast_stub(kind: IcKind, ops: &[u8], fields: &[StubFieldEntry]) -> FastStub {
    use CacheIrInstr as I;
    let mut dec = CacheIrDecoder::new(ops);
    let mut instrs = [I::ReturnUndefined {}; 8];
    let mut len = 0usize;
    while let Ok(Some(ins)) = dec.next_instr() {
        if len >= instrs.len() {
            return FastStub::None;
        }
        instrs[len] = ins;
        len += 1;
    }
    let off = |f: u16| fields.get(f as usize).and_then(StubFieldEntry::as_offset);
    match (kind, &instrs[..len]) {
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardShape {
                    obj: 1,
                    shape_field,
                },
                I::LoadFixedSlot {
                    obj: 1,
                    slot_field,
                    dst: 2,
                },
                I::ReturnValue { val: 2 },
            ],
        ) => off(*slot_field).map_or(FastStub::None, |slot_index| FastStub::OwnFixedLoad {
            shape_field: *shape_field,
            slot_index,
        }),
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardShape {
                    obj: 1,
                    shape_field,
                },
                I::LoadDynamicSlot {
                    obj: 1,
                    slot_field,
                    dst: 2,
                },
                I::ReturnValue { val: 2 },
            ],
        ) => off(*slot_field).map_or(FastStub::None, |dynamic_index| FastStub::OwnDynamicLoad {
            shape_field: *shape_field,
            dynamic_index,
        }),
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardShape {
                    obj: 1,
                    shape_field,
                },
                I::GuardValidity { validity_field },
                I::LoadProtoFixedSlot {
                    holder_field,
                    slot_field,
                    dst: 2,
                },
                I::ReturnValue { val: 2 },
            ],
        ) => off(*slot_field).map_or(FastStub::None, |slot_index| FastStub::ProtoLoad {
            shape_field: *shape_field,
            validity_field: *validity_field,
            holder_field: *holder_field,
            slot_index,
            in_object: true,
        }),
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardShape {
                    obj: 1,
                    shape_field,
                },
                I::GuardValidity { validity_field },
                I::LoadProtoDynamicSlot {
                    holder_field,
                    slot_field,
                    dst: 2,
                },
                I::ReturnValue { val: 2 },
            ],
        ) => off(*slot_field).map_or(FastStub::None, |slot_index| FastStub::ProtoLoad {
            shape_field: *shape_field,
            validity_field: *validity_field,
            holder_field: *holder_field,
            slot_index,
            in_object: false,
        }),
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardShape {
                    obj: 1,
                    shape_field,
                },
                I::GuardValidity { validity_field },
                I::CallGetter {
                    receiver: 0,
                    getter_field,
                    dst: 2,
                },
                I::ReturnValue { val: 2 },
            ],
        ) => FastStub::ProtoGetter {
            shape_field: *shape_field,
            validity_field: *validity_field,
            getter_field: *getter_field,
        },
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardIsArray { obj: 1 },
                I::LoadArrayLength { obj: 1, dst: 2 },
                I::ReturnValue { val: 2 },
            ],
        ) => FastStub::ArrayLength,
        (
            IcKind::GetNamed,
            [
                I::GuardToObject { src: 0, dst: 1 },
                I::GuardShape {
                    obj: 1,
                    shape_field,
                },
                I::GuardValidity { validity_field },
                I::GuardInstanceType { obj: 1, .. },
                I::GuardProtector { .. },
                I::GuardNotDetached { obj: 1 },
                I::LoadTypedLength { obj: 1, dst: 2 },
                I::ReturnValue { val: 2 },
            ],
        ) => FastStub::TypedArrayLengthSub {
            shape_field: *shape_field,
            validity_field: *validity_field,
        },
        (
            IcKind::GetNamed,
            [
                I::GuardIsString { src: 0, dst: 1 },
                I::LoadStringLength { str_id: 1, dst: 2 },
                I::ReturnValue { val: 2 },
            ],
        ) => FastStub::StringLength,
        (
            IcKind::SetNamed,
            [
                I::GuardToObject { src: 0, dst: 2 },
                I::GuardShape {
                    obj: 2,
                    shape_field,
                },
                I::GuardNotPrototypeOrWatched { obj: 2 },
                I::StoreFixedSlot {
                    obj: 2,
                    slot_field,
                    val: 1,
                },
                I::ReturnUnit {},
            ],
        ) => off(*slot_field).map_or(FastStub::None, |slot_index| FastStub::OwnFixedStore {
            shape_field: *shape_field,
            slot_index,
        }),
        (
            IcKind::SetNamed,
            [
                I::GuardToObject { src: 0, dst: 2 },
                I::GuardShape {
                    obj: 2,
                    shape_field,
                },
                I::GuardNotPrototypeOrWatched { obj: 2 },
                I::StoreDynamicSlot {
                    obj: 2,
                    slot_field,
                    val: 1,
                },
                I::ReturnUnit {},
            ],
        ) => off(*slot_field).map_or(FastStub::None, |dynamic_index| FastStub::OwnDynamicStore {
            shape_field: *shape_field,
            dynamic_index,
        }),
        (
            IcKind::GetKeyed,
            [
                I::GuardToObject { src: 0, dst: 2 },
                I::GuardIsArray { obj: 2 },
                I::GuardIsInt32 { src: 1, dst: 3 },
                I::LoadDenseElement {
                    obj: 2,
                    index: 3,
                    dst: 4,
                },
                I::ReturnValue { val: 4 },
            ],
        ) => FastStub::DenseElementLoad,
        (
            IcKind::SetKeyed,
            [
                I::GuardToObject { src: 0, dst: 3 },
                I::GuardIsArray { obj: 3 },
                I::GuardIsInt32 { src: 1, dst: 4 },
                I::StoreDenseElement {
                    obj: 3,
                    index: 4,
                    val: 2,
                },
                I::ReturnUnit {},
            ],
        ) => FastStub::DenseElementStore,
        (
            IcKind::GetKeyed,
            [
                I::GuardToObject { src: 0, dst: 2 },
                I::GuardInstanceType { obj: 2, .. },
                I::GuardNotDetached { obj: 2 },
                I::GuardIsInt32 { src: 1, dst: 3 },
                I::LoadTypedElement {
                    obj: 2,
                    index: 3,
                    dst: 4,
                },
                I::ReturnValue { val: 4 },
            ],
        ) => FastStub::TypedElementLoad,
        (
            IcKind::SetKeyed,
            [
                I::GuardToObject { src: 0, dst: 3 },
                I::GuardInstanceType { obj: 3, .. },
                I::GuardNotDetached { obj: 3 },
                I::GuardIsInt32 { src: 1, dst: 4 },
                I::StoreTypedElement {
                    obj: 3,
                    index: 4,
                    val: 2,
                },
                I::ReturnUnit {},
            ],
        ) => FastStub::TypedElementStore,
        (
            IcKind::GetKeyed,
            [
                I::GuardIsString { src: 0, dst: 2 },
                I::GuardIsInt32 { src: 1, dst: 3 },
                I::LoadStringChar {
                    str_id: 2,
                    index: 3,
                    dst: 4,
                },
                I::ReturnValue { val: 4 },
            ],
        ) => FastStub::StringChar,
        _ => FastStub::None,
    }
}

/// Removes stale stubs from the chain at `(fb_cell, slot)` and returns `(live_head, live_count)`.
pub fn prune_stale_stubs(fb_cell: CellPtr, slot: u32) -> (Option<CellPtr>, usize) {
    let mut head = FeedbackVector::ic_stub_head(fb_cell, slot);
    let mut new_head: Option<CellPtr> = None;
    let mut prev: Option<CellPtr> = None;
    let mut count = 0usize;

    while let Some(cur) = head {
        // SAFETY: `cur` is a live `ManagedCell<CacheIrStub>` reachable from `fb_cell`.
        let stub = unsafe { CacheIrStub::from_cell(cur) };
        let next = stub.next.get();
        if stub.is_stale() {
            if let Some(p) = prev {
                // SAFETY: `p` is a live `ManagedCell<CacheIrStub>` in the same chain.
                let prev_stub = unsafe { CacheIrStub::from_cell(p) };
                if let Some(n) = next {
                    prev_stub.next.set(n);
                    boa_heap::mark_dirty_cell(p);
                } else {
                    prev_stub.next.clear();
                }
            }
        } else {
            if new_head.is_none() {
                new_head = Some(cur);
            }
            prev = Some(cur);
            count += 1;
        }
        head = next;
    }

    let state = FeedbackVector::ic_state(fb_cell, slot);
    if state != FeedbackIcState::Megamorphic {
        FeedbackVector::set_ic_head(fb_cell, slot, state, new_head);
    }
    (new_head, count)
}

/// Attaches `stub` to the IC feedback slot `(fb_cell, slot)`, pruning dead stubs, deduplicating,
/// and transitioning `Uninitialized -> Monomorphic -> Polymorphic (<=4) -> Megamorphic`.
pub fn attach_stub_to_slot(
    fb_cell: CellPtr,
    slot: u32,
    stub: CacheIrStub,
    heap: &mut Heap,
) -> FeedbackIcState {
    if FeedbackVector::ic_state(fb_cell, slot) == FeedbackIcState::Megamorphic {
        return FeedbackIcState::Megamorphic;
    }
    let (live_head, live_count) = prune_stale_stubs(fb_cell, slot);

    // Avoid attaching duplicate stubs already present in the chain.
    let mut cursor = live_head;
    while let Some(cur) = cursor {
        // SAFETY: `cur` is a live `ManagedCell<CacheIrStub>` in this chain.
        let existing = unsafe { CacheIrStub::from_cell(cur) };
        if existing.matches_stub(&stub) {
            return FeedbackVector::ic_state(fb_cell, slot);
        }
        cursor = existing.next.get();
    }

    if live_count >= MAX_IC_STUBS {
        FeedbackVector::set_ic_head(fb_cell, slot, FeedbackIcState::Megamorphic, None);
        return FeedbackIcState::Megamorphic;
    }

    let fb_root = TempRoot::new(fb_cell);
    let boxed = HeapBox::new_in(stub, heap);
    let new_cell = boxed.cell_ptr();
    let fb_live = fb_root.cell_ptr();

    // Re-read chain head after allocation (moving GC may have relocated every cell in the chain).
    let head_after = FeedbackVector::ic_stub_head(fb_live, slot);
    if let Some(prev_head) = head_after {
        boxed.next.set(prev_head);
        boxed.mark_dirty();
    }
    let next_state = if head_after.is_none() {
        FeedbackIcState::Monomorphic
    } else {
        FeedbackIcState::Polymorphic
    };
    FeedbackVector::set_ic_head(fb_live, slot, next_state, Some(new_cell));
    next_state
}
