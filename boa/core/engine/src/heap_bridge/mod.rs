//! Bridge between `boa_engine` (`Context` / `Vm`) and the J1 Immix garbage-collected [`Heap`].
//!
//! Re-exports the safe handle families from [`boa_heap`], synchronizes [`HeapOptions`]
//! (`BOA_GC_ZEAL`, `BOA_HEAP_VERIFY`, `BOA_GC_MOVE_ALL`) into `Context::heap`, implements exact
//! root tracing for `Vm` and `Context`, and exports the in-heap slot wrappers ([`HeapVal`],
//! [`HeapObj`], [`HeapWeakObj`], [`HeapBox`], [`HeapWeakBox`], [`HeapRefCell`], [`TracedValue`]).

#![forbid(unsafe_code)]

mod facade;
mod slots;
#[cfg(test)]
mod tests;
mod traced;
#[cfg(test)]
mod traced_tests;

pub use boa_heap::{
    Bump, CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, CellSpace,
    EphemeronValueSlot, EphemeronValueSlotRef, FinalizationToken, Gc, GcKind, Global, GlobalSlot,
    GlobalSlotHeader, GlobalTable, GlobalValue, Heap, HeapCell, HeapConfig, HeapStats, HeapValue,
    HeapWeakMap, Local, LocalValue, ManagedCell, Member, NoGc, RawGlobalSlot, RawValue,
    RawWeakSlot, Scope, SizeRule, Trace, Value, ValueTag, VerifyError, Visitor, WeakMember,
    WeakSlot, WeakSlotRef, clone_raw_global, clone_raw_weak, collection_epoch, drop_raw_global,
    drop_raw_weak, managed_shape, mark_dirty_cell, raw_global_value, raw_weak_cell_ptr,
    raw_weak_from_cell, trace_cell,
};
pub use facade::{FacadeObject, FacadeValue};
#[cfg(feature = "jit")]
pub(crate) use slots::raw_same_value_zero;
pub use slots::{HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj};
pub(crate) use slots::{HeapOptCell, RootedBox, hash_raw_value};
pub use traced::TracedValue;

use crate::context::Context;
use crate::vm::{GcZeal, HeapOptions, Vm};

/// Converts [`GcZeal`] into [`Heap::set_zeal`]'s allocation interval.
#[must_use]
pub(crate) const fn gc_zeal_to_heap_every(zeal: GcZeal) -> Option<u32> {
    match zeal {
        GcZeal::Off | GcZeal::Safepoint => None,
        GcZeal::Alloc => Some(1),
        GcZeal::FullEvery(n) => {
            if n >= 1 {
                Some(n)
            } else {
                None
            }
        }
    }
}

/// Synchronizes [`HeapOptions`] (`zeal`, `verify`, `move_all`) onto a [`Heap`] instance.
pub(crate) const fn sync_heap_options(options: &HeapOptions, heap: &mut Heap) {
    heap.set_zeal(gc_zeal_to_heap_every(options.zeal));
    heap.set_verify_on_gc(options.verify);
    heap.set_move_all(options.move_all);
}

impl Vm {
    /// Pushes a managed [`CellPtr`] onto the VM's exact root stack.
    pub(crate) fn push_heap_root(&mut self, cell: CellPtr) {
        self.heap_roots.push(cell);
    }

    /// Pops the top managed [`CellPtr`] from the VM's exact root stack.
    pub(crate) fn pop_heap_root(&mut self) -> Option<CellPtr> {
        self.heap_roots.pop()
    }

    /// Returns the currently active exact heap roots tracked by the VM.
    #[must_use]
    pub(crate) fn heap_roots(&self) -> &[CellPtr] {
        &self.heap_roots
    }

    /// Traces all exact [`boa_heap`] roots reachable from this [`Vm`].
    ///
    /// Covers the VM's explicit managed root stack, every active call frame, the fixed-address
    /// [`JsStack`](crate::vm::JsStack) slots, and `return_value`. `pending_exception`,
    /// `native_active_function`, and `vm.realm` hold `RawGlobalSlot` roots scanned by
    /// `boa_heap::GlobalSlab`.
    pub fn trace_heap_roots(&self, visitor: &mut Visitor) {
        for &cell in &self.heap_roots {
            visitor.visit_cell(cell);
        }
        for frame in &self.frames {
            Trace::trace(frame, visitor);
        }
        self.stack.trace_roots(visitor);
        self.return_value.trace(visitor);
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if !self.active_t2_safepoints.is_empty() {
            crate::vm::opt::runtime::trace_active_t2_safepoints(
                &self.active_t2_safepoints,
                visitor,
            );
        }
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if !self.active_t2_execs.is_empty() {
            crate::vm::opt::native_call::trace_active_t2_execs(&self.active_t2_execs, visitor);
        }
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        self.bg_opt.trace_roots(visitor);
    }
}

impl Context {
    /// Returns an immutable reference to this context's J1 [`Heap`].
    #[inline]
    #[must_use]
    pub const fn heap(&self) -> &Heap {
        &self.heap
    }

    /// Returns a mutable reference to this context's J1 [`Heap`].
    #[inline]
    pub const fn heap_mut(&mut self) -> &mut Heap {
        &mut self.heap
    }

    /// Opens a no-GC window bound to `&self` for zero-cost [`Gc`] and [`Value`] handles.
    #[inline]
    #[must_use]
    pub const fn no_gc(&self) -> NoGc<'_> {
        self.heap.no_gc()
    }

    /// Enters a lexical root [`Scope`], lending both `&mut Context` and `&Scope<'s>` to `f`.
    pub fn scope<R>(&mut self, f: impl for<'s> FnOnce(&mut Self, &Scope<'s>) -> R) -> R {
        Heap::scope_with(self, |ctx| &ctx.heap, f)
    }

    /// Allocates a [`ManagedCell<T>`] in this context's heap and roots it in `scope`.
    ///
    /// When GC zeal triggers on this allocation, full [`Context`] and [`Vm`] roots are traced
    /// before allocating the new cell.
    #[must_use]
    pub fn alloc_managed<'s, T: Trace + 'static>(
        &mut self,
        scope: &Scope<'s>,
        value: T,
    ) -> Local<'s, ManagedCell<T>> {
        if self.heap.will_trigger_zeal() {
            let _ = self.collect_heap_auto();
            self.heap.alloc_managed_without_zeal(scope, value)
        } else {
            self.heap.alloc_managed(scope, value)
        }
    }

    /// Traces all exact [`boa_heap`] roots held directly by this [`Context`] and its [`Vm`].
    pub fn trace_heap_roots(&self, visitor: &mut Visitor) {
        self.vm.trace_heap_roots(visitor);
        Trace::trace(&self.root_shape, visitor);
        Trace::trace(&self.private_elements, visitor);
    }

    /// Runs an automatic generational (minor or full) garbage collection on [`Context::heap`]
    /// according to the heap's current thresholds and generational mode.
    pub fn collect_heap_auto(&mut self) -> GcKind {
        // Clear off-heap weak caches before GC so no `WeakSlot` dangles.
        self.vm.construct_prototype_slot = None;
        self.vm.megamorphic_cache.clear();
        let mut visitor = Visitor::new();
        self.vm.trace_heap_roots(&mut visitor);
        Trace::trace(&self.root_shape, &mut visitor);
        Trace::trace(&self.private_elements, &mut visitor);
        let kind = self.heap.collect_recommended_with_roots_visitor(&visitor);
        self.process_pending_finalizations();
        kind
    }

    /// Runs an exact full garbage collection on [`Context::heap`], scanning `Scope`, `GlobalTable`,
    /// `RawGlobalSlot`, `Vm`, and `Context` roots, relocating movable root slots in place, and
    /// routing any newly dead `FinalizationRegistry` targets into pending cleanups.
    pub fn collect_heap(&mut self) {
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        crate::vm::opt::bg::poll_bg_compiles(self);
        // Clear off-heap weak caches before GC so no `WeakSlot` dangles.
        self.vm.construct_prototype_slot = None;
        self.vm.megamorphic_cache.clear();
        let mut visitor = Visitor::new();
        self.vm.trace_heap_roots(&mut visitor);
        Trace::trace(&self.root_shape, &mut visitor);
        Trace::trace(&self.private_elements, &mut visitor);
        self.heap.collect_with_roots_visitor(&visitor);
        self.process_pending_finalizations();
    }

    /// Runs garbage collection on [`Context::heap`] and trims idle allocator/compiler caches.
    pub fn collect_gc(&mut self) {
        self.collect_heap();
        self.heap.trim_free_pools(16);
        #[cfg(feature = "jit")]
        boa_mir::lower::clear_thread_caches();
    }

    /// Verifies structural integrity of [`Context::heap`] against all active roots.
    pub fn verify_heap(&self) -> Result<(), Vec<VerifyError>> {
        let mut visitor = Visitor::new();
        self.trace_heap_roots(&mut visitor);
        self.heap.verify_with_visitor(&visitor)
    }

    /// Returns a snapshot of runtime statistics for [`Context::heap`].
    #[inline]
    #[must_use]
    pub fn heap_stats(&self) -> HeapStats {
        self.heap.stats()
    }

    /// Pushes a managed [`CellPtr`] onto the VM's exact root stack.
    pub fn push_vm_heap_root(&mut self, cell: CellPtr) {
        self.vm.push_heap_root(cell);
    }

    /// Pops the most recent managed [`CellPtr`] from the VM's exact root stack.
    pub fn pop_vm_heap_root(&mut self) -> Option<CellPtr> {
        self.vm.pop_heap_root()
    }

    /// Returns the slice of managed [`CellPtr`] roots currently registered on the VM stack.
    #[must_use]
    pub fn vm_heap_roots(&self) -> &[CellPtr] {
        self.vm.heap_roots()
    }
}
