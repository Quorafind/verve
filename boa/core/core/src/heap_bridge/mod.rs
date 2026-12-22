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

pub use boa_heap::{
    Bump, CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, CellSpace,
    EphemeronValueSlot, EphemeronValueSlotRef, FinalizationToken, Gc, GcKind, Global, GlobalSlot,
    GlobalSlotHeader, GlobalTable, GlobalValue, Heap, HeapCell, HeapConfig, HeapStats, HeapValue,
    HeapWeakMap, Local, LocalValue, ManagedCell, Member, NoGc, RawGlobalSlot, RawValue,
    RawWeakSlot, Scope, SizeRule, Trace, Value, ValueTag, VerifyError, Visitor, WeakMember,
    WeakSlot, WeakSlotRef, clone_raw_global, clone_raw_weak, collection_epoch, drop_raw_global,
    drop_raw_weak, managed_shape, mark_dirty_cell, purge_thread_allocator, raw_global_value,
    raw_weak_cell_ptr, raw_weak_from_cell, record_external_alloc, record_external_free,
    register_thread_purge, thread_external_bytes, trace_cell,
};
pub use facade::{FacadeObject, FacadeValue};
#[cfg(feature = "jit")]
#[doc(hidden)]
pub use slots::raw_same_value_zero;
pub use slots::{HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj};
#[doc(hidden)]
pub use slots::{HeapOptCell, RootedBox, hash_raw_value};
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
        #[cfg(feature = "jit")]
        self.jit_state.trace_roots(visitor);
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
        self.enforce_heap_limit_at_gc_safepoint();
        kind
    }

    /// Runs an exact full garbage collection on [`Context::heap`], scanning `Scope`, `GlobalTable`,
    /// `RawGlobalSlot`, `Vm`, and `Context` roots, relocating movable root slots in place, and
    /// routing any newly dead `FinalizationRegistry` targets into pending cleanups.
    pub fn collect_heap(&mut self) {
        #[cfg(feature = "jit")]
        (crate::vm::jit::hooks().poll_bg_compiles)(self);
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

    /// Ages compiled JIT code across idle GC cycles when no JS frame is active, detaching
    /// unexecuted cold functions so the immediately following heap collection reclaims their
    /// executable slabs and T2 metadata.
    #[cfg(feature = "jit")]
    fn age_cold_jit_code(&mut self) {
        if self.vm.frames.len() > 1 {
            return;
        }
        let stats = self.vm.jit_state.stats();
        if stats.live_functions == 0 {
            return;
        }
        let max_live = self.vm.jit_options.max_live_code_bytes;
        let high_pressure = max_live > 0 && stats.live_code_bytes >= max_live.saturating_mul(3) / 4;
        let mut flushed = 0usize;
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, &raw const crate::vm::sfi::SFI_CELL_KIND)
                && crate::vm::sfi::SharedFunctionInfo::age_jit_code(cell, high_pressure)
            {
                flushed += 1;
            }
        });
        if flushed > 0 {
            self.heap.for_each_live_cell(|cell, kind| {
                if core::ptr::eq(kind, &raw const crate::vm::sfi::SFI_CELL_KIND) {
                    crate::vm::sfi::SharedFunctionInfo::retry_budget_deferred(cell);
                }
            });
        }
    }

    /// Compresses large idle UTF-8 script source buffers held by live `CodeBlock` cells.
    fn compress_idle_sources(&self, force: bool) {
        let code_block_kind = managed_shape::<crate::vm::CodeBlock>().kind;
        let gc_epoch = self.heap.stats().collections.wrapping_add(1).max(1);
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, code_block_kind) {
                crate::vm::CodeBlock::compress_source_if_idle_for_cell(cell, gc_epoch, force);
            }
        });
    }

    /// Runs garbage collection on [`Context::heap`] and trims idle allocator/compiler caches.
    pub fn collect_gc(&mut self) {
        crate::bytecompiler::clear_sym_string_cache_for(self.interner().id());
        #[cfg(feature = "jit")]
        self.age_cold_jit_code();
        self.collect_heap();
        self.compress_idle_sources(false);
        self.heap.trim_free_pools(4);
        #[cfg(feature = "jit")]
        (crate::vm::jit::hooks().clear_thread_caches)();
    }

    /// Releases compiled JIT machine code, `FeedbackVector` / `CacheIR` caches, and thread-local
    /// compiler caches when this context is idle (e.g. a hibernated background tab), preserving
    /// all live JavaScript objects, closures, and bytecode.
    ///
    /// No-op if any JavaScript frame is currently active on the call stack (beyond the permanent
    /// sentinel dummy frame at index 0).
    pub fn release_idle_caches(&mut self) {
        if self.vm.frames.len() > 1 {
            return;
        }
        #[cfg(feature = "jit")]
        self.vm.jit_state.flush_code_caches();

        self.heap.for_each_live_cell(|cell, kind| {
            #[cfg(feature = "jit")]
            if core::ptr::eq(kind, &raw const crate::vm::sfi::SFI_CELL_KIND) {
                crate::vm::sfi::SharedFunctionInfo::clear_baseline_code(cell);
                return;
            }
            if core::ptr::eq(kind, &raw const crate::vm::feedback::FEEDBACK_CELL_KIND) {
                crate::vm::feedback::FeedbackCell::clear_vector(cell);
                return;
            }
            if core::ptr::eq(kind, &raw const crate::vm::feedback::FEEDBACK_VECTOR_KIND) {
                crate::vm::feedback::FeedbackVector::clear_caches_for_idle(cell);
                return;
            }
            if core::ptr::eq(kind, &raw const crate::object::shape::v2::SHAPE_CELL_KIND) {
                crate::object::shape::v2::ShapeCell::clear_descriptor_index_cache(cell);
            }
        });

        crate::bytecompiler::clear_sym_string_cache_for(self.interner().id());
        self.collect_gc();
        self.compress_idle_sources(true);
        self.heap.trim_free_pools(0);
        purge_thread_allocator();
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
