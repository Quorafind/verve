//! Bridge between `boa_engine` (`Context` / `Vm`) and the J1 Immix garbage-collected [`Heap`].
//!
//! This module re-exports the safe handle families from [`boa_heap`], synchronizes [`HeapOptions`]
//! (`BOA_GC_ZEAL` / `BOA_HEAP_VERIFY`) into `Context::heap`, implements exact root tracing hooks
//! for `Vm` and `Context`, provides the 8-byte NaN-boxed [`FacadeValue`] / [`FacadeObject`] and
//! [`TracedValue`] prototypes, and exports the J1 transitional in-heap slot wrappers
//! ([`HeapVal`], [`HeapObj`], [`HeapWeakObj`], [`HeapBox`], [`HeapWeakBox`], [`HeapRefCell`]).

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
    EphemeronValueSlot, EphemeronValueSlotRef, FinalizationToken, Gc, Global, GlobalSlot,
    GlobalSlotHeader, GlobalTable, GlobalValue, Heap, HeapCell, HeapConfig, HeapStats, HeapValue,
    HeapWeakMap, Local, LocalValue, ManagedCell, Member, NoGc, RawGlobalSlot, RawValue, Scope,
    SizeRule, Trace, Value, ValueTag, VerifyError, Visitor, WeakMember, WeakSlot, WeakSlotRef,
    clone_raw_global, drop_raw_global, managed_shape, raw_global_value, trace_cell,
};
pub use facade::{FacadeObject, FacadeValue};
pub(crate) use slots::gc_collection_epoch;
pub use slots::{HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj};
pub use traced::TracedValue;

use crate::context::Context;
use crate::object::JsObject;
use crate::realm::Realm;
use crate::value::JsValue;
use crate::vm::{GcZeal, HeapOptions, Vm};

/// Converts `boa_gc`'s [`GcZeal`] mode into [`Heap::set_zeal`]'s allocation interval.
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

/// Synchronizes [`HeapOptions`] (`zeal` and `verify`) onto a [`Heap`] instance.
pub(crate) const fn sync_heap_options(options: &HeapOptions, heap: &mut Heap) {
    heap.set_zeal(gc_zeal_to_heap_every(options.zeal));
    heap.set_verify_on_gc(options.verify);
}

/// Transitional root hook for `JsValue` slots during J1-3 before `JsObject` migrates in J1-4.
#[inline]
const fn trace_js_value_root(_value: &JsValue, _visitor: &mut Visitor) {}

/// Transitional root hook for `JsObject` slots during J1-3 before `JsObject` migrates in J1-4.
#[inline]
const fn trace_js_object_root(_object: &JsObject, _visitor: &mut Visitor) {}

/// Transitional root hook for `Realm` slots during J1-3 before `Realm` migrates.
#[inline]
const fn trace_realm_root(_realm: &Realm, _visitor: &mut Visitor) {}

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
    /// Covers the VM's explicit managed root stack as well as the transitional hooks for
    /// `stack`, `return_value`, `pending_exception`, `native_active_function`, and `frames`.
    pub fn trace_heap_roots(&self, visitor: &mut Visitor) {
        for &cell in &self.heap_roots {
            visitor.visit_cell(cell);
        }
        for value in self.stack.as_slice() {
            trace_js_value_root(value, visitor);
        }
        trace_js_value_root(&self.return_value, visitor);
        if let Some(err) = &self.pending_exception
            && let Some(opaque) = err.as_opaque()
        {
            trace_js_value_root(opaque, visitor);
        }
        if let Some(active_fn) = &self.native_active_function {
            trace_js_object_root(active_fn, visitor);
        }
        for frame in &self.frames {
            trace_realm_root(&frame.realm, visitor);
        }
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
    ///
    /// The higher-ranked lifetime `for<'s>` prevents [`Local`] / [`LocalValue`] handles from
    /// escaping `f` without calling [`Scope::escape`].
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
            self.collect_heap();
            self.heap.alloc_managed_without_zeal(scope, value)
        } else {
            self.heap.alloc_managed(scope, value)
        }
    }

    /// Traces all exact [`boa_heap`] roots held directly by this [`Context`] and its [`Vm`].
    pub fn trace_heap_roots(&self, visitor: &mut Visitor) {
        self.vm.trace_heap_roots(visitor);
        for kept in &self.kept_alive {
            trace_js_object_root(kept, visitor);
        }
        trace_realm_root(self.realm(), visitor);
    }

    /// Runs an exact garbage collection on [`Context::heap`], scanning `Scope`, `GlobalTable`,
    /// `RawGlobalSlot`, `Vm`, and `Context` roots.
    ///
    /// When [`HeapOptions::verify`] (`BOA_HEAP_VERIFY`) is enabled, runs [`Heap::verify`] before
    /// and after collection and panics if any invariant fails.
    pub fn collect_heap(&mut self) {
        let mut visitor = Visitor::new();
        self.trace_heap_roots(&mut visitor);
        self.heap.collect_with_verify(visitor.cells());
    }

    /// Runs garbage collection across both the transitional `boa_gc` heap and [`Context::heap`].
    ///
    /// During the J1 transition, this collects `boa_gc` first and then runs an exact collection
    /// on [`Context::heap`].
    pub fn collect_gc(&mut self) {
        boa_gc::force_collect();
        self.collect_heap();
    }

    /// Verifies structural integrity of [`Context::heap`] against all active roots.
    pub fn verify_heap(&self) -> Result<(), Vec<VerifyError>> {
        let mut visitor = Visitor::new();
        self.trace_heap_roots(&mut visitor);
        self.heap.verify(visitor.cells())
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
