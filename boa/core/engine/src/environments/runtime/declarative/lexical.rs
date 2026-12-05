use boa_heap::{CellPtr, Heap, Trace};

use crate::JsValue;
use crate::environments::ContextCellHandle;

#[derive(Debug, Trace)]
pub(crate) struct LexicalEnvironment {
    bindings: ContextCellHandle,
}

impl LexicalEnvironment {
    /// Creates a new `LexicalEnvironment` backed by an in-heap `ContextCell`.
    pub(crate) fn new_in(parent: Option<CellPtr>, bindings: u32, heap: &mut Heap) -> Self {
        Self {
            bindings: ContextCellHandle::alloc_in(parent, bindings, heap),
        }
    }

    /// Returns the underlying `ContextCell` pointer.
    #[inline]
    pub(crate) fn context_cell(&self) -> CellPtr {
        self.bindings.cell_ptr()
    }

    /// Sets or clears the `CONTEXT_FLAG_POISONED` flag on the backing `ContextCell`.
    #[inline]
    pub(crate) fn set_poisoned(&self, poisoned: bool) {
        self.bindings.set_poisoned(poisoned);
    }

    /// Gets the binding value from the environment by its index.
    ///
    /// # Panics
    ///
    /// Panics if the binding index is out of range.
    #[track_caller]
    #[inline]
    pub(crate) fn get(&self, index: u32) -> Option<JsValue> {
        self.bindings.get(index)
    }

    /// Sets the binding value from the environment by index.
    ///
    /// # Panics
    ///
    /// Panics if the binding index is out of range.
    #[track_caller]
    #[inline]
    pub(super) fn set(&self, index: u32, value: JsValue) {
        self.bindings.set(index, value);
    }
}
