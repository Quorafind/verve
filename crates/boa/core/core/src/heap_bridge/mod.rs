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

    /// Runs a lightweight generational minor GC when generational mode is active (reclaiming dead
    /// nursery cells and running their finalizers without scanning old-generation spaces), falling
    /// back to [`Self::collect_heap`] otherwise.
    pub fn collect_heap_minor(&mut self) {
        if !self.heap.is_generational() {
            self.collect_heap();
            return;
        }
        #[cfg(feature = "jit")]
        (crate::vm::jit::hooks().poll_bg_compiles)(self);
        self.vm.construct_prototype_slot = None;
        self.vm.megamorphic_cache.clear();
        let mut visitor = Visitor::new();
        self.vm.trace_heap_roots(&mut visitor);
        Trace::trace(&self.root_shape, &mut visitor);
        Trace::trace(&self.private_elements, &mut visitor);
        self.heap.collect_minor_with_roots_visitor(&visitor);
        self.process_pending_finalizations();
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
    ///
    /// Caller must run a full GC immediately beforehand so `for_each_live_cell` visits only live,
    /// accurately relocated heap cells.
    #[cfg(feature = "jit")]
    fn age_cold_jit_code(&mut self) -> bool {
        if self.vm.frames.len() > 1 {
            return false;
        }
        let stats = self.vm.jit_state.stats();
        if stats.live_functions == 0 {
            return false;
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
        flushed > 0
    }

    /// Advances two-epoch bytecode and feedback-vector aging when no JS frame is active, flushing
    /// cold mmap-backed `CodeBlock`s back to their lazy stubs and detaching cold `FeedbackVector`s
    /// so a follow-up full GC reclaims their off-heap bytecode, constant pools, and scopes.
    ///
    /// Caller must run a full GC immediately beforehand so `for_each_live_cell` visits only live,
    /// accurately relocated heap cells (preventing dead old-gen cells from chasing relocated or
    /// freed young-gen `stub`/`sfi` pointers).
    fn age_cold_bytecode_and_feedback(&mut self, force: bool) -> bool {
        if self.vm.frames.len() > 1 {
            return false;
        }
        let code_block_kind = managed_shape::<crate::vm::CodeBlock>().kind;
        let mut flushed_codes = rustc_hash::FxHashMap::<usize, CellPtr>::default();
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, code_block_kind)
                && let Some(stub_cell) = crate::vm::CodeBlock::age_for_flush_cell(cell, force)
            {
                flushed_codes.insert(cell.addr(), stub_cell);
            }
        });
        let mut detached_any = !flushed_codes.is_empty();
        let fn_kind = &raw const crate::object::cell::FUNCTION_OBJECT_CELL_KIND;
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, fn_kind)
                && crate::object::cell::cell_function_flush_if_cold(cell, &flushed_codes)
            {
                detached_any = true;
            }
        });
        detached_any
    }

    /// Trims descriptor lookup hash caches and dead weak shape transition tables after full GC.
    fn trim_shape_caches(&self) {
        let shape_kind = &raw const crate::object::shape::v2::SHAPE_CELL_KIND;
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, shape_kind) {
                crate::object::shape::v2::ShapeCell::trim_idle_caches(cell);
            }
        });
    }

    /// Releases transient decoded string/scope caches retained by live mmap-backed `CachedModule`
    /// instances after full GC.
    fn trim_cached_modules(&self) {
        let code_block_kind = managed_shape::<crate::vm::CodeBlock>().kind;
        let gc_epoch = self.heap.stats().collections.wrapping_add(1).max(1);
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, code_block_kind) {
                crate::vm::CodeBlock::trim_cached_module_for_cell(cell, gc_epoch);
            }
        });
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
        // Run full GC first so every allocated cell visited below is guaranteed live and all
        // cross-cell pointers (`cached_stub`, `sfi`, `transitions`, etc.) have been relocated.
        self.collect_heap();
        #[cfg(feature = "jit")]
        let jit_flushed = self.age_cold_jit_code();
        #[cfg(not(feature = "jit"))]
        let jit_flushed = false;
        let bc_flushed = self.age_cold_bytecode_and_feedback(false);
        if jit_flushed || bc_flushed {
            self.collect_heap();
        }
        self.trim_shape_caches();
        self.trim_cached_modules();
        self.compress_idle_sources(false);
        self.heap.trim_free_pools(4);
        #[cfg(feature = "jit")]
        (crate::vm::jit::hooks().clear_thread_caches)();
    }

    /// Releases compiled JIT machine code, `FeedbackVector` / `CacheIR` caches, mmap-backed
    /// `CodeBlock` caches, and thread-local compiler caches when this context is idle (e.g. a
    /// hibernated background tab), preserving all live JavaScript objects and closures.
    ///
    /// No-op if any JavaScript frame is currently active on the call stack (beyond the permanent
    /// sentinel dummy frame at index 0).
    pub fn release_idle_caches(&mut self) {
        if self.vm.frames.len() > 1 {
            return;
        }
        #[cfg(feature = "jit")]
        self.vm.jit_state.flush_code_caches();
        crate::bytecompiler::clear_sym_string_cache_for(self.interner().id());

        // Collect dead cells first so cross-cell cache eviction only inspects live cells.
        self.collect_heap();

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
                crate::object::shape::v2::ShapeCell::trim_idle_caches(cell);
            }
        });

        let _ = self.age_cold_bytecode_and_feedback(true);
        self.collect_heap();
        self.trim_shape_caches();
        self.trim_cached_modules();
        self.compress_idle_sources(true);
        self.heap.trim_free_pools(0);
        #[cfg(feature = "jit")]
        (crate::vm::jit::hooks().clear_thread_caches)();
        purge_thread_allocator();
    }

    /// Verifies structural integrity of [`Context::heap`] against all active roots.
    pub fn verify_heap(&self) -> Result<(), Vec<VerifyError>> {
        let mut visitor = Visitor::new();
        self.trace_heap_roots(&mut visitor);
        self.heap.verify_with_visitor(&visitor)
    }

    /// Returns `(compiled_blocks, lazy_stubs, direct_offheap_bytes)` across all live `CodeBlock`
    /// cells on this context's heap (for memory telemetry).
    #[must_use]
    pub fn code_block_memory_summary(&self) -> (usize, usize, usize) {
        let code_block_kind = managed_shape::<crate::vm::CodeBlock>().kind;
        let (mut compiled, mut lazy, mut bytes) = (0usize, 0usize, 0usize);
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, code_block_kind) {
                let (is_compiled, sz) = crate::vm::CodeBlock::offheap_summary_for_cell(cell);
                if is_compiled {
                    compiled += 1;
                } else {
                    lazy += 1;
                }
                bytes = bytes.saturating_add(sz);
            }
        });
        (compiled, lazy, bytes)
    }

    /// Returns a formatted one-line breakdown of off-heap Bushtit metadata (`CodeBlock` buckets,
    /// source text buffers, `CachedModule` backings, and `DescriptorArrayData` tables).
    #[must_use]
    pub fn detailed_offheap_summary(&self) -> String {
        let cb_k = managed_shape::<crate::vm::CodeBlock>().kind;
        let desc_k = managed_shape::<crate::object::shape::v2::DescriptorArrayData>().kind;
        let mut seen_src = rustc_hash::FxHashSet::default();
        let mut seen_mod = rustc_hash::FxHashSet::default();
        let mut seen_sinfo = rustc_hash::FxHashSet::default();
        let mut acc = crate::vm::code_block::CodeBlockOffheapAcc::default();
        let mut desc_cnt = 0usize;
        let mut desc_bytes = 0usize;
        self.heap.for_each_live_cell(|cell, kind| {
            if core::ptr::eq(kind, cb_k) {
                crate::vm::CodeBlock::inspect_offheap_for_cell(
                    cell,
                    &mut seen_src,
                    &mut seen_mod,
                    &mut seen_sinfo,
                    &mut acc,
                );
            } else if core::ptr::eq(kind, desc_k) {
                desc_cnt += 1;
                desc_bytes +=
                    crate::object::shape::v2::DescriptorArrayData::estimated_offheap_bytes_for_cell(
                        cell,
                    );
            }
        });
        let mb = |b: usize| b as f64 / 1_048_576.0;
        format!(
            "cb_comp(stub={} nostub={} async={} jit={}) lazy(cc={} ast={}) bc={:.1}MB tbl={:.1}MB smap={:.1}MB({}) src(n={} u8={:.1}MB u16={:.1}MB comp={:.1}MB seek={:.1}MB) mod(n={} own={:.1}MB mmap={:.1}MB cache={}) scopes={} desc={:.1}MB({})",
            acc.comp_with_stub,
            acc.comp_no_stub,
            acc.comp_async,
            acc.comp_jit,
            acc.lazy_cached,
            acc.lazy_ast,
            mb(acc.bytecode_bytes),
            mb(acc.table_bytes),
            mb(acc.smap_bytes),
            acc.sinfo_count,
            acc.src_count,
            mb(acc.src_raw_u8),
            mb(acc.src_raw_u16),
            mb(acc.src_comp),
            mb(acc.src_seek),
            acc.mod_count,
            mb(acc.mod_owned_bytes),
            mb(acc.mod_shared_bytes),
            acc.mod_cache_entries,
            acc.scope_refs,
            mb(desc_bytes),
            desc_cnt,
        )
    }

    /// Detailed live-cell histogram distinguishing major `ManagedCell<T>` payloads by type name.
    #[must_use]
    pub fn detailed_cell_histogram(&self) -> Vec<(&'static str, usize, usize)> {
        let cb_k = managed_shape::<crate::vm::CodeBlock>().kind;
        let decl_k = managed_shape::<crate::environments::DeclarativeEnvironment>().kind;
        let env_node_k = managed_shape::<crate::environments::EnvironmentNode>().kind;
        let desc_k = managed_shape::<crate::object::shape::v2::DescriptorArrayData>().kind;
        let proto_k = managed_shape::<crate::object::prototype::ProtoInfo>().kind;
        let mut by_kind: rustc_hash::FxHashMap<&'static str, (usize, usize)> =
            rustc_hash::FxHashMap::default();
        for (name, cnt, bytes) in self.heap.live_cell_histogram() {
            if name != "ManagedCell" {
                by_kind.insert(name, (cnt, bytes));
            }
        }
        self.heap.for_each_live_cell(|_cell, kind| {
            if kind.name != "ManagedCell" {
                return;
            }
            let label = if core::ptr::eq(kind, cb_k) {
                "CodeBlock"
            } else if core::ptr::eq(kind, decl_k) {
                "DeclEnv"
            } else if core::ptr::eq(kind, env_node_k) {
                "EnvNode"
            } else if core::ptr::eq(kind, desc_k) {
                "DescArray"
            } else if core::ptr::eq(kind, proto_k) {
                "ProtoInfo"
            } else {
                "ManagedOther"
            };
            let raw = match kind.size {
                SizeRule::Fixed(n) => n,
                _ => 0,
            };
            let bytes = (raw + CELL_ALIGN - 1) & !(CELL_ALIGN - 1);
            let entry = by_kind.entry(label).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += bytes;
        });
        let mut rows: Vec<_> = by_kind
            .into_iter()
            .map(|(name, (cnt, bytes))| (name, cnt, bytes))
            .collect();
        rows.sort_by_key(|row| core::cmp::Reverse(row.2));
        rows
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
