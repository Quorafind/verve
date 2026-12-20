//! Prototype `ValidityCell` and zero-allocation cascading chain invalidation (`docs/jit-v2/02-objects.md`).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::TypeId;
use core::cell::{Cell, RefCell};
use core::mem::{align_of, offset_of, size_of};

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, HeapCell, RawValue,
    SizeRule, Trace, Visitor, WeakSlot, cell_prefix_ref, cell_ptr_from_raw_value,
    managed_payload_ref, mark_dirty_cell, raw_value_slot_ref, weak_slot_ref,
};
use boa_jit_abi::ShapeFlags;

use super::cell::{cell_header, cell_shape_ptr};
use super::shape::v2::{ShapeCell, TempRoot, raw_from_opt_cell};

const INLINE_STACK_CAP: usize = 64;
const MAX_CHAIN_WALK: usize = 4096;

/// Fixed 16-byte heap cell proving that lookups through a prototype chain remain valid.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ValidityCell {
    header: CellHeader,
    valid: Cell<u8>,
    _pad: [u8; 7],
}

/// Byte offset of `ValidityCell::valid` (`u8`) readable directly by JIT IC guards.
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub(crate) const VALIDITY_CELL_VALID_OFFSET: usize = offset_of!(ValidityCell, valid);

const _: () = {
    assert!(size_of::<ValidityCell>() == 16 && align_of::<ValidityCell>() == CELL_ALIGN);
    assert!(offset_of!(ValidityCell, header) == 0);
    assert!(VALIDITY_CELL_VALID_OFFSET == 8);
};

impl HeapCell for ValidityCell {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

fn trace_empty(_cell: CellRef<'_>, _visitor: &mut Visitor) {}

static VALIDITY_CELL_KIND: CellKind = CellKind {
    name: "ValidityCell",
    size: SizeRule::Fixed(size_of::<ValidityCell>()),
    trace: trace_empty,
    finalize: None,
    type_id: TypeId::of::<ValidityCell>,
};
static VALIDITY_CELL_SHAPE: CellShape = CellShape {
    kind: &VALIDITY_CELL_KIND,
};

impl ValidityCell {
    #[cfg(feature = "jit")]
    pub(crate) fn new_in(heap: &mut Heap) -> CellPtr {
        heap.alloc_fixed(
            &VALIDITY_CELL_SHAPE,
            Self {
                header: CellHeader::new(&VALIDITY_CELL_SHAPE),
                valid: Cell::new(1),
                _pad: [0; 7],
            },
        )
    }

    pub(crate) fn is_valid_cell(cell: CellPtr) -> bool {
        // SAFETY: `cell` is a live `ValidityCell` accessed under no-GC.
        unsafe { cell_prefix_ref::<Self>(cell) }.valid.get() != 0
    }

    pub(crate) fn invalidate_cell(cell: CellPtr) -> bool {
        // SAFETY: `cell` is a live `ValidityCell` accessed under no-GC.
        let slot = &unsafe { cell_prefix_ref::<Self>(cell) }.valid;
        let was_valid = slot.get() != 0;
        if was_valid {
            slot.set(0);
        }
        was_valid
    }
}

/// Strong 8-byte in-heap reference to a [`ValidityCell`] (used by fast iterators).
#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct HeapValidityCell(Cell<RawValue>);

impl Clone for HeapValidityCell {
    fn clone(&self) -> Self {
        Self(Cell::new(self.0.get()))
    }
}

impl Trace for HeapValidityCell {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
    }
}

impl HeapValidityCell {
    pub(crate) fn from_cell_ptr(cell: CellPtr) -> Self {
        Self(Cell::new(raw_from_opt_cell(Some(cell))))
    }

    pub(crate) fn cell_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.0.get())
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.cell_ptr().is_some_and(ValidityCell::is_valid_cell)
    }

    pub(crate) fn invalidate(&self) {
        if let Some(cell) = self.cell_ptr() {
            ValidityCell::invalidate_cell(cell);
        }
    }
}

/// Per-prototype metadata holding three-state validity (`FALSE` = inactive, `TRUE` = active
/// ancestor without materialized cell, `OBJECT_TAG` = [`ValidityCell`]), weak child `users`,
/// and optional watched binding.
#[derive(Debug)]
pub(crate) struct ProtoInfo {
    validity: Cell<RawValue>,
    users: RefCell<Vec<WeakSlot>>,
    watched: Cell<RawValue>,
}

impl Trace for ProtoInfo {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.validity));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.watched));
        for slot in self.users.borrow().iter() {
            visitor.visit_weak_slot(weak_slot_ref(slot));
        }
    }
}

impl ProtoInfo {
    pub(crate) fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: `cell` is a live `ManagedCell<ProtoInfo>` while no GC runs.
        unsafe { managed_payload_ref::<Self>(cell) }
    }

    pub(crate) fn watched_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.watched.get())
    }

    pub(crate) fn set_watched(&self, owner: CellPtr, raw: RawValue) {
        self.watched.set(raw);
        if raw.is_object() {
            mark_dirty_cell(owner);
        }
    }

    pub(crate) fn register_user(&self, owner: CellPtr, user: CellPtr) -> bool {
        let mut users = self.users.borrow_mut();
        let (mut i, mut exists) = (0, false);
        while i < users.len() {
            match users[i].get() {
                None => {
                    users.swap_remove(i);
                }
                Some(entry) => {
                    exists |= entry == user;
                    i += 1;
                }
            }
        }
        if exists {
            return false;
        }
        users.push(WeakSlot::new(Some(user)));
        drop(users);
        mark_dirty_cell(owner);
        true
    }

    fn is_active(&self) -> bool {
        let raw = self.validity.get();
        raw == RawValue::TRUE
            || cell_ptr_from_raw_value(raw).is_some_and(ValidityCell::is_valid_cell)
    }

    #[cfg(test)]
    pub(crate) fn live_user_count(&self) -> usize {
        self.users
            .borrow()
            .iter()
            .filter(|s| s.get().is_some())
            .count()
    }
}

/// Ensures `obj` owns an exclusive `ShapeCell` carrying a [`ProtoInfo`] cell.
pub(crate) fn ensure_proto_info_in(
    obj: CellPtr,
    mark_as_prototype: bool,
    extra_flags: ShapeFlags,
    heap: &mut Heap,
) -> CellPtr {
    if mark_as_prototype {
        cell_header(obj).set_is_prototype();
    }
    let required = if mark_as_prototype {
        extra_flags.union(ShapeFlags::PROTOTYPE_SHAPE)
    } else {
        extra_flags
    };
    // SAFETY: `obj`'s `ShapeCell` is live on the mutator thread.
    let existing = unsafe { ShapeCell::from_cell(cell_shape_ptr(obj)) };
    let existing_info = existing.proto_info_ptr();
    if let Some(info) = existing_info
        && existing.is_exclusive()
        && existing.flags.get().contains(required)
    {
        return info;
    }

    let obj_root = TempRoot::new(obj);
    let info_root = TempRoot::new(existing_info.unwrap_or_else(|| {
        heap.alloc_managed_raw(ProtoInfo {
            validity: Cell::new(RawValue::FALSE),
            users: RefCell::new(Vec::new()),
            watched: Cell::new(RawValue::NULL),
        })
    }));
    let live_obj = obj_root.cell_ptr();
    let live_shape = cell_shape_ptr(live_obj);
    // SAFETY: `live_shape` is rooted via `obj_root`.
    if unsafe { ShapeCell::from_cell(live_shape) }.is_exclusive() {
        // SAFETY: Exclusive shape belongs solely to `live_obj`.
        let sc = unsafe { ShapeCell::from_cell(live_shape) };
        sc.flags.set(sc.flags.get().union(required));
        sc.set_proto_info(live_shape, raw_from_opt_cell(Some(info_root.cell_ptr())));
    } else {
        let exclusive = ShapeCell::clone_as_exclusive_in(
            live_shape,
            required,
            Some(info_root.cell_ptr()),
            heap,
        );
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_shape(live_obj, exclusive);
    }
    info_root.cell_ptr()
}

fn walk_ancestors_in(start_root: &TempRoot, activate: bool, heap: &mut Heap) {
    let mut child_root = TempRoot::new(start_root.cell_ptr());
    for _ in 0..MAX_CHAIN_WALK {
        let child = child_root.cell_ptr();
        // SAFETY: `child` is rooted by `child_root`.
        let Some(parent) = unsafe { ShapeCell::from_cell(cell_shape_ptr(child)) }.prototype_ptr()
        else {
            break;
        };
        if parent == child {
            break;
        }
        let parent_root = TempRoot::new(parent);
        let pinfo = ensure_proto_info_in(parent_root.cell_ptr(), true, ShapeFlags::EMPTY, heap);
        let info = ProtoInfo::from_cell(pinfo);
        let added = info.register_user(pinfo, child_root.cell_ptr());
        if activate {
            if info.is_active() {
                break;
            }
            info.validity.set(RawValue::TRUE);
        } else if !added {
            break;
        }
        child_root = parent_root;
    }
}

/// Idempotently marks `proto` as a prototype, attaches [`ProtoInfo`], and links ancestor `users`.
pub(crate) fn ensure_prototype_object(proto: CellPtr, heap: &mut Heap) -> CellPtr {
    let proto_root = TempRoot::new(proto);
    let info_root = TempRoot::new(ensure_proto_info_in(
        proto_root.cell_ptr(),
        true,
        ShapeFlags::EMPTY,
        heap,
    ));
    walk_ancestors_in(&proto_root, false, heap);
    info_root.cell_ptr()
}

/// Registers a prototype `child` under its new `parent` prototype (called on `setPrototypeOf`).
pub(crate) fn register_prototype_parent_in(child: CellPtr, parent: CellPtr, heap: &mut Heap) {
    if child != parent {
        let child_root = TempRoot::new(child);
        let parent_info = ensure_prototype_object(parent, heap);
        ProtoInfo::from_cell(parent_info).register_user(parent_info, child_root.cell_ptr());
    }
}

/// Returns `proto`'s current valid [`ValidityCell`] without allocating, if one exists.
pub(crate) fn existing_valid_cell(proto: CellPtr) -> Option<CellPtr> {
    // SAFETY: `proto`'s `ShapeCell` is live under no-GC.
    let info_ptr = unsafe { ShapeCell::from_cell(cell_shape_ptr(proto)) }.proto_info_ptr()?;
    let vc = cell_ptr_from_raw_value(ProtoInfo::from_cell(info_ptr).validity.get())?;
    ValidityCell::is_valid_cell(vc).then_some(vc)
}

/// Returns a valid [`ValidityCell`] for `proto` and activates all ancestors so mutations cascade.
pub(crate) fn ensure_valid_cell(proto: CellPtr, heap: &mut Heap) -> CellPtr {
    let proto_root = TempRoot::new(proto);
    let info_cell = ensure_prototype_object(proto_root.cell_ptr(), heap);
    if let Some(vc) = cell_ptr_from_raw_value(ProtoInfo::from_cell(info_cell).validity.get())
        && ValidityCell::is_valid_cell(vc)
    {
        return vc;
    }
    let info_root = TempRoot::new(info_cell);
    let vc_root = TempRoot::new(heap.alloc_fixed(
        &VALIDITY_CELL_SHAPE,
        ValidityCell {
            header: CellHeader::new(&VALIDITY_CELL_SHAPE),
            valid: Cell::new(1),
            _pad: [0; 7],
        },
    ));
    let live_info = info_root.cell_ptr();
    ProtoInfo::from_cell(live_info)
        .validity
        .set(raw_from_opt_cell(Some(vc_root.cell_ptr())));
    mark_dirty_cell(live_info);
    walk_ancestors_in(&proto_root, true, heap);
    vc_root.cell_ptr()
}

fn try_deactivate_node(node: CellPtr) -> Option<CellPtr> {
    if !cell_header(node).is_prototype() {
        return None;
    }
    // SAFETY: `node`'s `ShapeCell` is live under no-GC.
    let info_ptr = unsafe { ShapeCell::from_cell(cell_shape_ptr(node)) }.proto_info_ptr()?;
    let info = ProtoInfo::from_cell(info_ptr);
    let raw = info.validity.get();
    if raw == RawValue::FALSE {
        return None;
    }
    if let Some(vc) = cell_ptr_from_raw_value(raw) {
        return ValidityCell::invalidate_cell(vc).then_some(info_ptr);
    }
    info.validity.set(RawValue::FALSE);
    Some(info_ptr)
}

fn next_live_child_user(cur_node: CellPtr, cur_info: CellPtr, idx: &mut usize) -> Option<CellPtr> {
    let mut users = ProtoInfo::from_cell(cur_info).users.borrow_mut();
    while *idx < users.len() {
        let Some(user) = users[*idx].get() else {
            users.swap_remove(*idx);
            continue;
        };
        // SAFETY: `user` is a live JS object cell returned from `WeakSlot::get`.
        if unsafe { ShapeCell::from_cell(cell_shape_ptr(user)) }.prototype_ptr() != Some(cur_node) {
            users.swap_remove(*idx);
            continue;
        }
        *idx += 1;
        return Some(user);
    }
    None
}

/// Zero-allocation iterative invalidation of `proto` and all live descendant prototypes.
pub(crate) fn invalidate_prototype_chain(proto: CellPtr) {
    let Some(root_info) = try_deactivate_node(proto) else {
        return;
    };
    let (mut stack, mut len, mut overflow) = (
        [(proto, root_info, 0usize); INLINE_STACK_CAP],
        1usize,
        Vec::new(),
    );
    while let Some(top) = overflow
        .last_mut()
        .or_else(|| len.checked_sub(1).map(|i| &mut stack[i]))
    {
        let Some(child) = next_live_child_user(top.0, top.1, &mut top.2) else {
            if overflow.pop().is_none() {
                len -= 1;
            }
            continue;
        };
        if let Some(child_info) = try_deactivate_node(child) {
            if overflow.is_empty() && len < INLINE_STACK_CAP {
                stack[len] = (child, child_info, 0);
                len += 1;
            } else {
                overflow.push((child, child_info, 0));
            }
        }
    }
}
