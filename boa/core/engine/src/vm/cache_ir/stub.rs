//! In-heap [`CacheIrStub`] cells, [`FastStub`] shortcuts, and polymorphic chain management (J5-2).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, Heap, Trace, Visitor, WeakSlot, weak_slot_ref};
use boa_jit_abi::FeedbackIcState;

use crate::JsString;
use crate::heap::{HeapBox, HeapOptCell};
use crate::object::prototype::ValidityCell;
use crate::object::shape::v2::TempRoot;
use crate::vm::feedback::FeedbackVector;

use super::ops::{CacheIrDecoder, CacheIrInstr, hash_stub_ops, verify_cache_ir};

/// Maximum stubs chained in a single polymorphic IC slot before transitioning to `Megamorphic`.
pub(crate) const MAX_IC_STUBS: usize = 4;

/// Classification of an inline cache site.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(crate) enum IcKind {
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
    pub(crate) const fn input_count(self) -> u16 {
        match self {
            Self::GetNamed | Self::GetGlobal => 1,
            Self::SetNamed | Self::GetKeyed | Self::HasProperty | Self::InstanceOf => 2,
            Self::SetKeyed => 3,
        }
    }
}

/// Kind of weak heap cell held inside a [`StubFieldEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum StubFieldKind {
    Shape,
    Holder,
    ValidityCell,
    Function,
}

/// Out-of-line constant data field referenced by `FieldIdx` from a `CacheIR` opcode stream.
#[derive(Debug)]
pub(crate) enum StubFieldEntry {
    WeakCell { kind: StubFieldKind, slot: WeakSlot },
    Offset(u32),
    Int(i32),
    Key(JsString),
}

impl StubFieldEntry {
    #[inline]
    #[must_use]
    pub(crate) fn weak_cell(kind: StubFieldKind, cell: CellPtr) -> Self {
        Self::WeakCell {
            kind,
            slot: WeakSlot::new(Some(cell)),
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn offset(v: u32) -> Self {
        Self::Offset(v)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn int(v: i32) -> Self {
        Self::Int(v)
    }

    #[inline]
    #[must_use]
    pub(crate) fn key(k: JsString) -> Self {
        Self::Key(k)
    }

    #[inline]
    #[must_use]
    pub(crate) fn as_cell(&self) -> Option<CellPtr> {
        match self {
            Self::WeakCell { slot, .. } => slot.get(),
            _ => None,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn as_offset(&self) -> Option<u32> {
        match self {
            Self::Offset(v) => Some(*v),
            _ => None,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn as_int(&self) -> Option<i32> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn as_key(&self) -> Option<&JsString> {
        match self {
            Self::Key(k) => Some(k),
            _ => None,
        }
    }

    /// Returns `true` if this field holds a dead weak reference or an invalidated `ValidityCell`.
    #[inline]
    #[must_use]
    pub(crate) fn is_stale(&self) -> bool {
        match self {
            Self::WeakCell { kind, slot } => match slot.get() {
                None => true,
                Some(cell) if *kind == StubFieldKind::ValidityCell => {
                    !ValidityCell::is_valid_cell(cell)
                }
                Some(_) => false,
            },
            Self::Offset(_) | Self::Int(_) | Self::Key(_) => false,
        }
    }

    fn same_entry(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::WeakCell { kind: k1, slot: s1 }, Self::WeakCell { kind: k2, slot: s2 }) => {
                k1 == k2 && s1.get() == s2.get()
            }
            (Self::Offset(a), Self::Offset(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Key(a), Self::Key(b)) => a == b,
            _ => false,
        }
    }
}

impl Trace for StubFieldEntry {
    fn trace(&self, visitor: &mut Visitor) {
        match self {
            Self::WeakCell { slot, .. } => {
                visitor.note_weak_container();
                visitor.visit_weak_slot(weak_slot_ref(slot));
            }
            Self::Key(s) => s.trace(visitor),
            Self::Offset(_) | Self::Int(_) => {}
        }
    }
}

/// Fast-path pre-decoded dispatch tag avoiding linear bytecode interpretation in T0 for the most
/// frequent property and element patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FastStub {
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
    DenseElementLoad,
    DenseElementStore,
}

/// In-heap `CacheIR` stub cell linked from a [`FeedbackVector`] `Ic` slot.
#[derive(Debug)]
pub(crate) struct CacheIrStub {
    pub(crate) kind: IcKind,
    pub(crate) ops: Box<[u8]>,
    pub(crate) fields: Box<[StubFieldEntry]>,
    pub(crate) fast: FastStub,
    pub(crate) ops_hash: u64,
    pub(crate) next: HeapOptCell,
}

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
    pub(crate) fn new(
        kind: IcKind,
        ops: Box<[u8]>,
        fields: Box<[StubFieldEntry]>,
    ) -> Result<Self, &'static str> {
        verify_cache_ir(&ops, fields.len(), kind.input_count())?;
        let fast = detect_fast_stub(kind, &ops, &fields);
        let ops_hash = hash_stub_ops(kind as u8, &ops);
        Ok(Self {
            kind,
            ops,
            fields,
            fast,
            ops_hash,
            next: HeapOptCell::none(),
        })
    }

    /// Returns `true` if any weak cell referenced by this stub was collected or invalidated.
    #[inline]
    #[must_use]
    pub(crate) fn is_stale(&self) -> bool {
        self.fields.iter().any(StubFieldEntry::is_stale)
    }

    /// Returns `true` when two stubs have identical opcode streams and live field data.
    #[must_use]
    pub(crate) fn matches_stub(&self, other: &Self) -> bool {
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
    pub(crate) unsafe fn from_cell<'a>(cell: CellPtr) -> &'a Self {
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
                I::GuardIsArray { obj: 1 },
                I::LoadArrayLength { obj: 1, dst: 2 },
                I::ReturnValue { val: 2 },
            ],
        ) => FastStub::ArrayLength,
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
        _ => FastStub::None,
    }
}

/// Removes stale stubs from the chain at `(fb_cell, slot)` and returns `(live_head, live_count)`.
pub(crate) fn prune_stale_stubs(fb_cell: CellPtr, slot: u32) -> (Option<CellPtr>, usize) {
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
pub(crate) fn attach_stub_to_slot(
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
