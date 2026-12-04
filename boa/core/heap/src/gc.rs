//! Core garbage collector: [`Heap`], [`Visitor`], ephemeron fixed-point, and full mark-sweep.

#![forbid(unsafe_code)]

use core::any::TypeId;
use core::cell::Cell;
use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Instant;

use boa_jit_abi::{Bump, CELL_ALIGN, RawValue};

use crate::global::{Global, GlobalTable, GlobalValue};
use crate::handle::{Gc, HeapCell, NoGc, Value};
use crate::immix::ImmixSpace;
use crate::large::LargeSpace;
use crate::managed::ManagedCell;
use crate::perm::PermSpace;
use crate::raw::{
    CellPtr, CellRef, CellShape, EphemeronValueSlotRef, GlobalSlab, LARGE_THRESHOLD, LINE_SIZE,
    RawGlobalSlot, RawRegion, ScopeArena, SizeRule, WeakSlotRef, align_up,
};
use crate::scope::{Local, Scope};
use crate::stats::{HeapConfig, HeapStats};
use crate::trace::Trace;
use crate::verify::{VerifyError, verify_heap};

static NEXT_HEAP_ID: AtomicU64 = AtomicU64::new(1);

/// Space that owns a live cell inside [`Heap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellSpace {
    /// Block/line Immix space for cells `<= 8 KiB`.
    Immix,
    /// Independent large-object space for cells `> 8 KiB`.
    Large,
    /// Permanent non-collected space.
    Perm,
}

/// Opaque identifier queued when a registered finalization target is collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FinalizationToken(pub u64);

/// Reusable collector passed to [`crate::CellKind::trace`] to record outgoing edges.
#[derive(Debug, Default)]
pub struct Visitor {
    pub(crate) cells: Vec<CellPtr>,
    pub(crate) invalid_raw_targets: Vec<usize>,
    pub(crate) ephemerons: Vec<(CellPtr, CellPtr)>,
    pub(crate) weak_slots: Vec<WeakSlotRef>,
    pub(crate) ephemeron_slots: Vec<(WeakSlotRef, WeakSlotRef)>,
    pub(crate) ephemeron_value_slots: Vec<(WeakSlotRef, EphemeronValueSlotRef)>,
}

impl Visitor {
    /// Creates an empty visitor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&mut self, all: bool) {
        self.cells.clear();
        self.invalid_raw_targets.clear();
        if all {
            self.ephemerons.clear();
            self.weak_slots.clear();
            self.ephemeron_slots.clear();
            self.ephemeron_value_slots.clear();
        }
    }

    /// Returns all strong [`CellPtr`] roots or edges recorded in this visitor.
    #[must_use]
    pub fn cells(&self) -> &[CellPtr] {
        &self.cells
    }

    /// Records a strong outgoing reference to `cell`.
    pub fn visit_cell(&mut self, cell: CellPtr) {
        self.cells.push(cell);
    }

    /// Records a NaN-boxed [`RawValue`]; J1 traces object pointers (`ValueTag::Object`).
    pub fn visit_raw_value(&mut self, value: RawValue) {
        if let Some(addr) = value.is_object().then(|| value.as_pointer_addr()).flatten() {
            match CellPtr::from_addr(addr) {
                Some(ptr) => self.cells.push(ptr),
                None => self.invalid_raw_targets.push(addr),
            }
        }
    }

    /// Records an ephemeron dependency: `value` is marked only once `key` is marked.
    pub fn visit_ephemeron(&mut self, key: CellPtr, value: CellPtr) {
        self.ephemerons.push((key, value));
    }

    /// Records a weak slot cleared to `None` if its target remains unmarked after marking.
    pub fn visit_weak_slot(&mut self, slot: WeakSlotRef) {
        self.weak_slots.push(slot);
    }

    /// Records a weak-slot ephemeron pair; both slots are cleared automatically if `key` dies.
    pub fn visit_ephemeron_slots(&mut self, key: WeakSlotRef, value: WeakSlotRef) {
        self.ephemeron_slots.push((key, value));
        if let (Some(k), Some(v)) = (key.get(), value.get()) {
            self.ephemerons.push((k, v));
        }
    }

    /// Records a weak-key ephemeron pair whose value is an arbitrary [`RawValue`].
    ///
    /// If `key` stays live, any object pointer inside `value` is marked; if `key` dies,
    /// `key` is cleared to `None` and `value` is reset to [`RawValue::HOLE`].
    pub fn visit_ephemeron_value(&mut self, key: WeakSlotRef, value: EphemeronValueSlotRef) {
        self.ephemeron_value_slots.push((key, value));
        if let Some(k) = key.get() {
            let raw = value.get();
            if let Some(addr) = raw.is_object().then(|| raw.as_pointer_addr()).flatten() {
                match CellPtr::from_addr(addr) {
                    Some(v) => self.ephemerons.push((k, v)),
                    None => self.invalid_raw_targets.push(addr),
                }
            }
        }
    }
}

#[derive(Default)]
struct MarkWork {
    stack: Vec<CellPtr>,
    visitor: Visitor,
    marked_bytes: usize,
}

struct InGcGuard(Rc<Cell<bool>>);

impl Drop for InGcGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Single-threaded Immix-style garbage collected heap for Boa JIT v2 (J1 non-moving phase).
#[derive(Debug)]
pub struct Heap {
    id: u64,
    pub(crate) immix: ImmixSpace,
    pub(crate) large: LargeSpace,
    pub(crate) perm: PermSpace,
    pub(crate) known_shapes: HashSet<usize>,
    pub(crate) shape_types: HashMap<usize, TypeId>,
    pub(crate) scope_arena: ScopeArena,
    pub(crate) global_table: GlobalTable,
    pub(crate) global_slab: GlobalSlab,
    config: HeapConfig,
    stats: HeapStats,
    allocated_since_gc: usize,
    next_gc_threshold: usize,
    zeal_every: Option<u32>,
    zeal_counter: u32,
    verify_on_gc: bool,
    in_gc: Rc<Cell<bool>>,
    finalization_regs: Vec<(CellPtr, FinalizationToken)>,
    pending_cleanups: Vec<FinalizationToken>,
}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

impl Heap {
    /// Creates a new heap with [`HeapConfig::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(HeapConfig::default())
    }

    /// Creates a new heap with custom configuration.
    #[must_use]
    pub fn with_config(config: HeapConfig) -> Self {
        let id = NEXT_HEAP_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id,
            immix: ImmixSpace::default(),
            large: LargeSpace::default(),
            perm: PermSpace::default(),
            known_shapes: HashSet::new(),
            shape_types: HashMap::new(),
            scope_arena: ScopeArena::new(id),
            global_table: GlobalTable::new(id),
            global_slab: GlobalSlab::default(),
            next_gc_threshold: config.gc_threshold_bytes,
            config,
            stats: HeapStats::default(),
            allocated_since_gc: 0,
            zeal_every: None,
            zeal_counter: 0,
            verify_on_gc: false,
            in_gc: Rc::new(Cell::new(false)),
            finalization_regs: Vec::new(),
            pending_cleanups: Vec::new(),
        }
    }

    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    /// Registers a static [`CellShape`] as valid for heap verification.
    pub fn register_shape(&mut self, shape: &'static CellShape) {
        self.known_shapes
            .insert(core::ptr::from_ref(shape) as usize);
    }

    pub(crate) fn shape_matches_type<T: 'static>(&self, shape: &'static CellShape) -> bool {
        self.shape_types.get(&(core::ptr::from_ref(shape) as usize)) == Some(&TypeId::of::<T>())
    }

    fn prepare_fixed<T: 'static>(&mut self, shape: &'static CellShape) -> (usize, bool) {
        assert!(matches!(shape.kind.size, SizeRule::Fixed(n) if n == size_of::<T>()));
        let addr = core::ptr::from_ref(shape) as usize;
        self.known_shapes.insert(addr);
        if let Some(&prev) = self.shape_types.get(&addr) {
            assert_eq!(prev, TypeId::of::<T>(), "CellShape reused across types");
        } else {
            self.shape_types.insert(addr, TypeId::of::<T>());
        }
        (
            align_up(size_of::<T>(), CELL_ALIGN),
            shape.kind.finalize.is_some(),
        )
    }

    /// Borrows this heap immutably to open a no-GC window for [`Gc`] and [`Value`] handles.
    #[must_use]
    pub const fn no_gc(&self) -> NoGc<'_> {
        NoGc(self)
    }

    /// Enters a lexical root [`Scope`]; all [`Local`] slots are released on exit or panic unwind.
    pub fn scope<R>(&mut self, f: impl for<'s> FnOnce(&mut Self, &Scope<'s>) -> R) -> R {
        let (scope, _guard) = Scope::enter(Rc::clone(&self.scope_arena.0));
        f(self, &scope)
    }

    /// Enters a lexical root [`Scope`] on `heap_of(owner)` while passing `&mut T` into `f`.
    ///
    /// Enables safe wrappers such as `Context::scope` to lend both `&mut Context` and `&Scope<'s>`
    /// with zero `unsafe` code while preserving the `for<'s>` non-escape guarantee.
    pub fn scope_with<T, R>(
        owner: &mut T,
        heap_of: impl FnOnce(&T) -> &Self,
        f: impl for<'s> FnOnce(&mut T, &Scope<'s>) -> R,
    ) -> R {
        let arena = Rc::clone(&heap_of(owner).scope_arena.0);
        let (scope, _guard) = Scope::enter(arena);
        f(owner, &scope)
    }

    /// Allocates a [`ManagedCell<T>`] using its automatic per-type [`CellShape`] and roots it in `scope`.
    ///
    /// # Panics
    ///
    /// Panics if `scope` belongs to another heap or `align_of::<T>() > CELL_ALIGN`.
    #[must_use]
    pub fn alloc_managed<'s, T: Trace + 'static>(
        &mut self,
        scope: &Scope<'s>,
        value: T,
    ) -> Local<'s, ManagedCell<T>> {
        assert_eq!(scope.heap_id(), self.id, "Scope belongs to another Heap");
        let ptr = self.alloc_managed_raw(value);
        scope.root_cell_ptr(ptr)
    }

    /// Allocates a [`ManagedCell<T>`] without running a zeal collection hook (for callers that
    /// already performed a full-root zeal collection right before allocation).
    ///
    /// # Panics
    ///
    /// Panics if `scope` belongs to another heap or `align_of::<T>() > CELL_ALIGN`.
    #[must_use]
    pub fn alloc_managed_without_zeal<'s, T: Trace + 'static>(
        &mut self,
        scope: &Scope<'s>,
        value: T,
    ) -> Local<'s, ManagedCell<T>> {
        assert_eq!(scope.heap_id(), self.id, "Scope belongs to another Heap");
        let cell = ManagedCell::new(value);
        let shape = cell.cell_header().shape();
        let (aligned, fin) = self.prepare_fixed::<ManagedCell<T>>(shape);
        let ptr = self.alloc_in_space(fin, aligned, false, |m, o| m.write_fixed(o, shape, cell));
        scope.root_cell_ptr(ptr)
    }

    /// Allocates an unrooted [`ManagedCell<T>`] using its automatic per-type [`CellShape`].
    ///
    /// # Panics
    ///
    /// Panics if `align_of::<T>() > CELL_ALIGN`.
    pub fn alloc_managed_raw<T: Trace + 'static>(&mut self, value: T) -> CellPtr {
        let cell = ManagedCell::new(value);
        let shape = cell.cell_header().shape();
        self.alloc_fixed(shape, cell)
    }

    /// Allocates a persistent 8-byte immobile [`RawGlobalSlot`] rooted in this heap's slab.
    ///
    /// Does not trigger GC, so callers may invoke it inside a [`NoGc`] window.
    ///
    /// # Panics
    ///
    /// Panics if `value` carries an object pointer that is not live in this heap.
    #[must_use]
    pub fn alloc_raw_global(&self, value: RawValue) -> RawGlobalSlot {
        if let Some(ptr) = CellPtr::from_object_raw_value(value) {
            assert!(self.is_live(ptr), "RawGlobalSlot target not live in Heap");
        }
        self.global_slab.alloc(value)
    }

    /// Returns the number of live (`count > 0`) [`RawGlobalSlot`] entries in this heap.
    #[must_use]
    pub fn live_raw_globals(&self) -> usize {
        self.global_slab.live_count()
    }

    /// Returns the total number of slots allocated in this heap's [`RawGlobalSlot`] slab.
    #[must_use]
    pub fn raw_global_slot_count(&self) -> usize {
        self.global_slab.slot_count()
    }

    /// Configures GC zeal frequency (`Some(1)` for every allocation, `Some(n)` for every `n`,
    /// or `None` to disable). Values of `Some(0)` disable zeal.
    pub const fn set_zeal(&mut self, every_n_allocs: Option<u32>) {
        self.zeal_every = match every_n_allocs {
            Some(n) if n >= 1 => Some(n),
            _ => None,
        };
        self.zeal_counter = 0;
    }

    /// Returns the current GC zeal allocation interval, if enabled.
    #[must_use]
    pub const fn zeal(&self) -> Option<u32> {
        self.zeal_every
    }

    /// Enables or disables automatic pre- and post-GC structural verification.
    pub const fn set_verify_on_gc(&mut self, enabled: bool) {
        self.verify_on_gc = enabled;
    }

    /// Returns `true` if automatic pre- and post-GC verification is enabled.
    #[must_use]
    pub const fn verify_on_gc(&self) -> bool {
        self.verify_on_gc
    }

    /// Returns `true` if the next allocation would reach the configured GC zeal trigger.
    #[must_use]
    pub fn will_trigger_zeal(&self) -> bool {
        let Some(every) = self.zeal_every else {
            return false;
        };
        !self.in_gc.get() && self.zeal_counter.saturating_add(1) >= every
    }

    /// Records one allocation toward the configured GC zeal counter, collecting when reached.
    pub fn note_allocation_zeal(&mut self) {
        let Some(every) = self.zeal_every else {
            return;
        };
        if self.in_gc.get() {
            return;
        }
        self.zeal_counter = self.zeal_counter.saturating_add(1);
        if self.zeal_counter >= every {
            self.zeal_counter = 0;
            self.collect_with_verify(&[]);
        }
    }

    /// Safely allocates a fixed-size [`HeapCell`] and roots it inside `scope`.
    ///
    /// # Panics
    /// Panics if `scope` belongs to another heap or `init.cell_header()` disagrees with `shape`.
    #[must_use]
    pub fn alloc<'s, T: HeapCell>(
        &mut self,
        scope: &Scope<'s>,
        shape: &'static CellShape,
        init: T,
    ) -> Local<'s, T> {
        assert_eq!(scope.heap_id(), self.id, "Scope belongs to another Heap");
        assert!(
            core::ptr::eq(init.cell_header().shape(), shape),
            "header shape mismatch"
        );
        let ptr = self.alloc_fixed(shape, init);
        scope.root_cell_ptr(ptr)
    }

    /// Creates a persistent, reference-counted [`Global<T>`] root for a live cell.
    ///
    /// # Panics
    /// Panics if `value` does not belong to this heap.
    #[must_use]
    pub fn make_global<T: HeapCell>(&self, value: Gc<'_, T>) -> Global<T> {
        assert!(
            self.is_live(value.cell_ptr()),
            "Global target not live in Heap"
        );
        self.global_table.insert_typed(value.cell_ptr())
    }

    /// Creates a persistent, reference-counted [`GlobalValue`] root for an arbitrary value.
    ///
    /// # Panics
    /// Panics if `value` carries an object pointer not live in this heap.
    #[must_use]
    pub fn make_global_value(&self, value: Value<'_>) -> GlobalValue {
        if let Some(ptr) = value.as_cell_ptr() {
            assert!(self.is_live(ptr), "GlobalValue target not live in Heap");
        }
        self.global_table.insert_value(value.raw())
    }

    /// Returns a read-only view of this heap's persistent [`GlobalTable`].
    #[must_use]
    pub const fn global_table(&self) -> &GlobalTable {
        &self.global_table
    }

    /// Returns the number of currently live [`Global`] / [`GlobalValue`] root slots.
    #[must_use]
    pub fn live_globals(&self) -> usize {
        self.global_table.live_count()
    }

    /// Returns the number of currently active [`Local`] / [`LocalValue`] root slots.
    #[must_use]
    pub fn live_locals(&self) -> usize {
        self.scope_arena.0.live_count()
    }

    /// Generational write-barrier hook invoked by [`crate::Member::set`] and [`crate::HeapValue::set`].
    pub fn write_barrier(&self, owner: CellPtr, value: RawValue) {
        debug_assert!(self.is_live(owner));
        debug_assert!(CellPtr::from_object_raw_value(value).is_none_or(|t| self.is_live(t)));
    }

    fn alloc_in_space(
        &mut self,
        has_finalize: bool,
        aligned: usize,
        check_zeal: bool,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        if check_zeal {
            self.note_allocation_zeal();
        }
        let cell = if aligned <= LARGE_THRESHOLD {
            self.immix.alloc_with(has_finalize, aligned, write)
        } else {
            self.large.alloc_with(has_finalize, aligned, write)
        };
        self.stats.allocated_bytes += aligned;
        self.stats.live_bytes += aligned;
        (self.stats.immix_blocks, self.stats.large_objects) =
            (self.immix.blocks.len(), self.large.cells.len());
        self.allocated_since_gc += aligned;
        cell
    }

    /// Allocates and initializes a fixed-size cell in `ImmixSpace` (`<= 8 KiB`) or `LargeSpace`.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` mismatches `size_of::<T>()` or `init` lacks a matching [`crate::CellHeader`].
    pub fn alloc_fixed<T: 'static>(&mut self, shape: &'static CellShape, init: T) -> CellPtr {
        let (aligned, fin) = self.prepare_fixed::<T>(shape);
        self.alloc_in_space(fin, aligned, true, |m, o| m.write_fixed(o, shape, init))
    }

    /// Allocates a variable-size cell with an automatic [`crate::CellHeader`] and zeroed payload slice.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` is not `SizeRule::Dynamic`, `total_bytes < 8`, or the size rule disagrees.
    pub fn alloc_dynamic<F: FnOnce(&mut [u8])>(
        &mut self,
        shape: &'static CellShape,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        assert!(matches!(shape.kind.size, SizeRule::Dynamic(_)) && total_bytes >= CELL_ALIGN);
        self.register_shape(shape);
        let aligned = align_up(total_bytes, CELL_ALIGN);
        let fin = shape.kind.finalize.is_some();
        let cell = self.alloc_in_space(fin, aligned, true, |m, o| {
            m.write_dynamic(o, shape, total_bytes, init)
        });
        assert_eq!(cell.as_cell_ref().byte_size(), aligned);
        cell
    }

    /// Allocates an immortal, non-moving fixed-size cell in `PermSpace`.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` mismatches `size_of::<T>()` or `init` lacks a matching [`crate::CellHeader`].
    pub fn alloc_perm<T: 'static>(&mut self, shape: &'static CellShape, init: T) -> CellPtr {
        let (aligned, fin) = self.prepare_fixed::<T>(shape);
        let cell = self
            .perm
            .alloc_with(fin, aligned, |m, o| m.write_fixed(o, shape, init));
        self.stats.allocated_bytes += aligned;
        self.stats.live_bytes += aligned;
        (self.stats.perm_objects, self.stats.perm_bytes) =
            (self.perm.cells.len(), self.perm.total_bytes);
        cell
    }

    /// Borrows a validated [`CellRef`] if `cell` currently refers to a live cell in any space.
    #[must_use]
    pub fn cell_ref(&self, cell: CellPtr) -> Option<CellRef<'_>> {
        self.is_live(cell).then(|| cell.as_cell_ref())
    }

    /// Returns `true` if `cell` points to the start of a live cell in any space.
    #[must_use]
    pub fn is_live(&self, cell: CellPtr) -> bool {
        self.space_of(cell).is_some()
    }

    /// Identifies which [`CellSpace`] owns `cell`, or `None` if dead or foreign.
    #[must_use]
    pub fn space_of(&self, cell: CellPtr) -> Option<CellSpace> {
        self.space_of_addr(cell.addr())
    }

    pub(crate) fn space_of_addr(&self, addr: usize) -> Option<CellSpace> {
        let in_immix = self
            .immix
            .side_at(addr)
            .is_some_and(|(t, o)| t.is_allocated(o) && t.line_mark(o / LINE_SIZE) != 0);
        if in_immix {
            Some(CellSpace::Immix)
        } else if self.large.cells.contains_key(&addr) {
            Some(CellSpace::Large)
        } else if self.perm.cells.contains(&addr) {
            Some(CellSpace::Perm)
        } else {
            None
        }
    }

    /// Returns the active `ImmixSpace` fast-path [`Bump`] window.
    #[must_use]
    pub fn bump(&self) -> Bump {
        self.immix.bump
    }

    /// Returns `true` when bytes allocated since the last GC reached the current budget.
    #[must_use]
    pub fn should_collect(&self) -> bool {
        self.allocated_since_gc >= self.next_gc_threshold
    }

    /// Returns a snapshot of current heap statistics.
    #[must_use]
    pub fn stats(&self) -> HeapStats {
        self.stats
    }

    /// Registers a finalization cleanup `token` to be queued once `target` is collected.
    pub fn register_finalization(&mut self, target: CellPtr, token: FinalizationToken) {
        self.finalization_regs.push((target, token));
    }

    /// Drains all cleanup tokens whose registered targets died in preceding GC cycles.
    pub fn take_pending_cleanups(&mut self) -> Vec<FinalizationToken> {
        core::mem::take(&mut self.pending_cleanups)
    }

    /// Runs a full non-moving mark-sweep collection using all active [`Scope`] and [`GlobalTable`] roots.
    pub fn collect_auto(&mut self) {
        self.collect(&[]);
    }

    /// Runs [`Heap::collect`], verifying heap invariants before and after when `verify_on_gc` is set.
    ///
    /// # Panics
    ///
    /// Panics if `verify_on_gc` is enabled and [`Heap::verify`] detects any violation.
    pub fn collect_with_verify(&mut self, extra_roots: &[CellPtr]) {
        if self.verify_on_gc {
            let pre = self.verify(extra_roots);
            assert!(pre.is_ok(), "pre-GC heap verification failed: {pre:?}");
        }
        self.collect(extra_roots);
        if self.verify_on_gc {
            let post = self.verify(extra_roots);
            assert!(post.is_ok(), "post-GC heap verification failed: {post:?}");
        }
    }

    /// Runs a full non-moving mark-sweep collection from active [`Scope`]s, [`GlobalTable`],
    /// [`RawGlobalSlot`]s, and `roots`.
    pub fn collect(&mut self, roots: &[CellPtr]) {
        let started = Instant::now();
        self.in_gc.set(true);
        let _in_gc = InGcGuard(Rc::clone(&self.in_gc));
        self.immix.prepare_gc();
        self.large.prepare_gc();

        let mut work = MarkWork::default();
        for &root in roots {
            self.mark_cell(root, &mut work);
        }
        let mut handle_roots = Vec::new();
        let mut collect_slot = |slot: &Cell<RawValue>| {
            if let Some(ptr) = CellPtr::from_object_raw_value(slot.get()) {
                handle_roots.push(ptr);
            }
        };
        self.scope_arena.0.visit_active_slots(&mut collect_slot);
        self.global_table.visit_live_slots(&mut collect_slot);
        self.global_slab.visit_live_slots(&mut collect_slot);
        for root in handle_roots {
            self.mark_cell(root, &mut work);
        }
        self.mark_to_fixed_point(&mut work);
        self.clear_weak_and_cleanups(&work.visitor);

        let mut dead = Vec::new();
        self.immix.collect_finalizers(true, &mut dead);
        self.large.collect_finalizers(true, &mut dead);
        run_finalizers(&dead);
        self.immix.sweep(self.config.max_pooled_blocks);
        self.large.sweep();
        self.global_slab.reclaim_freed();

        let (elapsed, new_live) = (started.elapsed(), work.marked_bytes + self.perm.total_bytes);
        let s = &mut self.stats;
        s.collections += 1;
        s.reclaimed_bytes += s.live_bytes.saturating_sub(new_live);
        (s.live_bytes, s.last_pause, s.total_pause) = (new_live, elapsed, s.total_pause + elapsed);
        (s.immix_blocks, s.large_objects) = (self.immix.blocks.len(), self.large.cells.len());
        self.allocated_since_gc = 0;
        self.zeal_counter = 0;
        self.next_gc_threshold = self.config.next_threshold(new_live);
    }

    /// Verifies structural integrity of all spaces, active [`Scope`]s, and [`GlobalTable`] roots.
    ///
    /// # Errors
    ///
    /// Returns every detected [`VerifyError`] when any heap invariant fails.
    pub fn verify_auto(&self) -> Result<(), Vec<VerifyError>> {
        self.verify(&[])
    }

    /// Verifies structural integrity of all spaces, cell headers, line marks, edges, and roots.
    ///
    /// # Errors
    ///
    /// Returns every detected [`VerifyError`] when any heap invariant fails.
    pub fn verify(&self, roots: &[CellPtr]) -> Result<(), Vec<VerifyError>> {
        verify_heap(self, roots)
    }

    fn mark_cell(&mut self, cell: CellPtr, work: &mut MarkWork) -> bool {
        let addr = cell.addr();
        if self.perm.cells.contains(&addr) {
            return false;
        }
        let marked_size = if let Some(newly) = self.large.mark(addr) {
            newly.then(|| cell.as_cell_ref().byte_size())
        } else {
            self.immix
                .mark_with_size(addr, || cell.as_cell_ref().byte_size())
        };
        if let Some(size) = marked_size {
            work.marked_bytes += size;
            work.stack.push(cell);
            return true;
        }
        false
    }

    fn mark_to_fixed_point(&mut self, work: &mut MarkWork) {
        loop {
            while let Some(cell) = work.stack.pop() {
                work.visitor.clear(false);
                let r = cell.as_cell_ref();
                (r.kind().trace)(r, &mut work.visitor);
                for idx in 0..work.visitor.cells.len() {
                    self.mark_cell(work.visitor.cells[idx], work);
                }
            }
            let mut progressed = false;
            let mut remaining = Vec::new();
            for (key, value) in core::mem::take(&mut work.visitor.ephemerons) {
                if is_marked_addr(&self.perm, &self.immix, &self.large, key.addr()) {
                    progressed |= self.mark_cell(value, work);
                } else {
                    remaining.push((key, value));
                }
            }
            work.visitor.ephemerons = remaining;
            if !progressed {
                break;
            }
        }
    }

    fn clear_weak_and_cleanups(&mut self, visitor: &Visitor) {
        let (perm, immix, large, cleanups) = (
            &self.perm,
            &self.immix,
            &self.large,
            &mut self.pending_cleanups,
        );
        let alive = |a| is_marked_addr(perm, immix, large, a);
        for &slot in &visitor.weak_slots {
            if slot.get().is_some_and(|t| !alive(t.addr())) {
                slot.clear();
            }
        }
        for &(k, v) in &visitor.ephemeron_slots {
            if k.get().is_some_and(|c| !alive(c.addr())) {
                k.clear();
                v.clear();
            }
        }
        for &(k, v) in &visitor.ephemeron_value_slots {
            if k.get().is_some_and(|c| !alive(c.addr())) {
                k.clear();
                v.clear();
            }
        }
        self.finalization_regs.retain(|&(target, token)| {
            let keep = alive(target.addr());
            if !keep {
                cleanups.push(token);
            }
            keep
        });
    }
}

fn is_marked_addr(perm: &PermSpace, immix: &ImmixSpace, large: &LargeSpace, addr: usize) -> bool {
    perm.cells.contains(&addr)
        || immix.side_at(addr).is_some_and(|(t, o)| t.is_marked(o))
        || large.is_marked(addr)
}

fn run_finalizers(cells: &[CellPtr]) {
    for &cell in cells {
        let r = cell.as_cell_ref();
        if let Some(f) = r.kind().finalize {
            f(r);
        }
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        let mut all = core::mem::take(&mut self.perm.finalizers);
        self.immix.collect_finalizers(false, &mut all);
        self.large.collect_finalizers(false, &mut all);
        run_finalizers(&all);
    }
}
