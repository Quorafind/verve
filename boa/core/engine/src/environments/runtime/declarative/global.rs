use std::cell::{Cell, RefCell};

use crate::{
    JsValue,
    heap::{HeapRefCell, HeapVal},
    object::prototype::HeapValidityCell,
};
#[cfg(feature = "jit")]
use crate::{heap::HeapBox, object::prototype::ValidityCell};
use boa_heap::Trace;
#[cfg(feature = "jit")]
use boa_heap::{CellPtr, Heap, RawValue};

#[cfg(feature = "jit")]
use super::DeclarativeEnvironment;

#[derive(Debug, Trace)]
pub(crate) struct GlobalEnvironment {
    bindings: HeapRefCell<Vec<Option<HeapVal>>>,
    #[boa_heap(ignore)]
    mutated: RefCell<Vec<bool>>,
    slot_validities: HeapRefCell<Vec<Option<HeapValidityCell>>>,
    /// Invalidated whenever `bindings` grows via `Realm::resize_global_env`, allowing T2 global
    /// dictionary loads to guard global declarative binding count via `Op::GuardValidity`.
    bindings_len_validity: HeapRefCell<Option<HeapValidityCell>>,
    /// Stable off-heap byte (`0` = clean, `1` = poisoned) for O(1) T2 native-call env guards.
    #[boa_heap(ignore)]
    poisoned_flag: Box<Cell<u8>>,
}

impl GlobalEnvironment {
    /// Creates a new `GlobalEnvironment`.
    pub(crate) fn new() -> Self {
        Self {
            bindings: HeapRefCell::new(Vec::new()),
            mutated: RefCell::new(Vec::new()),
            slot_validities: HeapRefCell::new(Vec::new()),
            bindings_len_validity: HeapRefCell::new(None),
            poisoned_flag: Box::new(Cell::new(0)),
        }
    }

    #[inline]
    pub(crate) fn invalidate_bindings_len_validity(&self) {
        if let Some(vc) = self.bindings_len_validity.borrow_mut().take() {
            vc.invalidate();
        }
    }

    #[cfg(feature = "jit")]
    #[inline]
    pub(crate) fn bindings_len_validity_cell(&self) -> Option<CellPtr> {
        let vc = self.bindings_len_validity.borrow().as_ref()?.cell_ptr()?;
        ValidityCell::is_valid_cell(vc).then_some(vc)
    }

    #[inline]
    pub(super) fn mark_poisoned(&self) {
        self.poisoned_flag.set(1);
    }

    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub(crate) fn poisoned_flag_ptr(&self) -> *const u8 {
        self.poisoned_flag.as_ref().as_ptr().cast_const()
    }

    /// Gets the binding value from the environment by it's index.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range or not initialized.
    #[track_caller]
    pub(crate) fn get(&self, index: u32) -> Option<JsValue> {
        self.bindings.borrow()[index as usize]
            .as_ref()
            .map(HeapVal::to_js_value)
    }

    /// Sets the binding value from the environment by index.
    ///
    /// Overwriting an already-initialized slot marks it mutated and invalidates any T2
    /// constant-folding [`ValidityCell`] attached to that slot.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range.
    #[track_caller]
    pub(super) fn set(&self, index: u32, value: JsValue) {
        let idx = index as usize;
        let was_initialized = {
            let mut bindings = self.bindings.borrow_mut();
            let prev = bindings[idx].replace(HeapVal::from_js_value(value));
            prev.is_some()
        };
        if was_initialized {
            let mut mutated = self.mutated.borrow_mut();
            if mutated.len() <= idx {
                mutated.resize(idx + 1, false);
            }
            mutated[idx] = true;
            drop(mutated);
            if let Some(Some(vc)) = self.slot_validities.borrow().get(idx) {
                vc.invalidate();
            }
        }
    }

    /// Ensures every initialized, never-overwritten global declarative slot has a live
    /// [`ValidityCell`] so T2 snapshots can constant-fold global `const`/`class`/`let` reads.
    #[cfg(feature = "jit")]
    pub(crate) fn ensure_const_validities(
        owner: &HeapBox<DeclarativeEnvironment>,
        heap: &mut Heap,
    ) {
        let (needed, need_len_validity): (Vec<usize>, bool) = {
            let Some(global) = owner.kind().as_global() else {
                return;
            };
            let bindings = global.bindings.borrow();
            let mutated = global.mutated.borrow();
            let validities = global.slot_validities.borrow();
            let mut out = Vec::new();
            for (idx, slot) in bindings.iter().enumerate() {
                if slot.is_some()
                    && !mutated.get(idx).copied().unwrap_or(false)
                    && !validities
                        .get(idx)
                        .and_then(Option::as_ref)
                        .is_some_and(HeapValidityCell::is_valid)
                {
                    out.push(idx);
                }
            }
            let need_len = !global
                .bindings_len_validity
                .borrow()
                .as_ref()
                .is_some_and(HeapValidityCell::is_valid);
            (out, need_len)
        };
        if needed.is_empty() && !need_len_validity {
            return;
        }
        let mut touched = false;
        if need_len_validity {
            let vc = ValidityCell::new_in(heap);
            let Some(global) = owner.kind().as_global() else {
                return;
            };
            *global.bindings_len_validity.borrow_mut() = Some(HeapValidityCell::from_cell_ptr(vc));
            touched = true;
        }
        for idx in needed {
            let vc = ValidityCell::new_in(heap);
            let Some(global) = owner.kind().as_global() else {
                return;
            };
            if global.mutated.borrow().get(idx).copied().unwrap_or(false) {
                continue;
            }
            let mut validities = global.slot_validities.borrow_mut();
            if validities.len() <= idx {
                validities.resize(idx + 1, None);
            }
            validities[idx] = Some(HeapValidityCell::from_cell_ptr(vc));
            touched = true;
        }
        if touched {
            owner.mark_dirty();
        }
    }

    /// Zero-GC snapshot of a never-overwritten initialized global declarative slot.
    #[cfg(feature = "jit")]
    pub(crate) fn const_slot_snapshot(&self, index: u32) -> Option<(RawValue, CellPtr)> {
        let idx = index as usize;
        if self.mutated.borrow().get(idx).copied().unwrap_or(false) {
            return None;
        }
        let raw = self.bindings.borrow().get(idx)?.as_ref()?.raw();
        if raw.is_hole() {
            return None;
        }
        let vc = self
            .slot_validities
            .borrow()
            .get(idx)?
            .as_ref()?
            .cell_ptr()?;
        ValidityCell::is_valid_cell(vc).then_some((raw, vc))
    }

    /// Gets the bindings of this poisonable environment.
    pub(crate) const fn bindings(&self) -> &HeapRefCell<Vec<Option<HeapVal>>> {
        &self.bindings
    }
}
