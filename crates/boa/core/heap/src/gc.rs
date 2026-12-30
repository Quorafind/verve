//! Core garbage collector: [`Heap`], [`Visitor`], ephemeron fixed-point, and sticky generational GC.

#![forbid(unsafe_code)]

use core::any::TypeId;
use core::cell::{Cell, RefCell};
use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;
use web_time::Instant;

use boa_jit_abi::{Bump, CELL_ALIGN, FORWARDING_BIT, HEAP_SHAPE_BIT, RawValue};

use crate::global::{Global, GlobalTable, GlobalValue};
use crate::handle::{Gc, HeapCell, NoGc, Value};
use crate::immix::{BlockMap, ImmixMarkResult, ImmixSpace};
use crate::large::LargeSpace;
use crate::managed::ManagedCell;
use crate::moving::{
    EvacSummary, PinGuard, PinTable, YoungBlockSnapshot, evacuate_immix_cells, relocate_cell_list,
    relocate_root_tables, relocate_visitor_slots, select_full_candidates, select_minor_candidates,
    snapshot_young_blocks,
};
use crate::perm::PermSpace;
use crate::raw::{
    BLOCK_SIZE, CellHeader, CellPtr, CellRef, CellShape, EphemeronValueSlotRef, GlobalSlab,
    LARGE_THRESHOLD, LINE_SIZE, RawGlobalSlot, RawRegion, RawValueSlotRef, ScopeArena, SizeRule,
    WeakSlotRef, align_up, drop_raw_global, raw_global_cell_ptr, raw_global_from_cell,
    read_shape_instance_kind, shapes_match,
};
use crate::scope::{Local, Scope};
use crate::stats::{
    DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES, DEFAULT_MAX_POOLED_BLOCKS, HeapConfig, HeapStats,
};
use crate::trace::Trace;
use crate::verify::{VerifyError, verify_heap, verify_heap_with_visitor};

static NEXT_HEAP_ID: AtomicU64 = AtomicU64::new(1);
static THREAD_PURGE: OnceLock<fn()> = OnceLock::new();

/// Registers a process-wide callback invoked by long-lived worker threads (such as background JIT
/// compilers) after dropping thread-local caches so freed allocator segments are returned promptly
/// to the operating system. Subsequent registrations are ignored.
pub fn register_thread_purge(purge: fn()) {
    let _ = THREAD_PURGE.set(purge);
}

/// Invokes the registered thread-local allocator purge hook, if any.
#[inline]
pub fn purge_thread_allocator() {
    if let Some(purge) = THREAD_PURGE.get() {
        purge();
    }
}

thread_local! {
    static GLOBAL_COLLECTION_EPOCH: Cell<u64> = const { Cell::new(0) };
    /// Live off-heap bytes (such as owned `ArrayBuffer` backing stores) held on this thread.
    static THREAD_EXTERNAL_BYTES: Cell<usize> = const { Cell::new(0) };
}

/// Records `bytes` of newly allocated off-heap memory owned by a GC-managed object on this thread.
#[inline]
pub fn record_external_alloc(bytes: usize) {
    if bytes == 0 {
        return;
    }
    THREAD_EXTERNAL_BYTES.with(|total| {
        total.set(total.get().saturating_add(bytes));
    });
}

/// Records `bytes` of released off-heap memory previously registered with [`record_external_alloc`].
#[inline]
pub fn record_external_free(bytes: usize) {
    if bytes == 0 {
        return;
    }
    THREAD_EXTERNAL_BYTES.with(|total| {
        total.set(total.get().saturating_sub(bytes));
    });
}

/// Returns the total live off-heap bytes currently tracked on this thread.
#[must_use]
#[inline]
pub fn thread_external_bytes() -> usize {
    THREAD_EXTERNAL_BYTES.with(Cell::get)
}

/// Returns the monotonic garbage-collection epoch counter for the current thread.
///
/// Increments by `1` whenever any [`Heap`] on this thread completes a minor or full GC cycle.
#[must_use]
pub fn collection_epoch() -> u64 {
    GLOBAL_COLLECTION_EPOCH.with(Cell::get)
}

/// Returns a thread-stable pointer to the current thread's monotonic GC epoch [`Cell<u64>`].
///
/// The returned pointer remains valid for the lifetime of the current thread and can be embedded
/// into JIT inline caches to detect intervening collections without calling into the runtime.
#[must_use]
pub fn collection_epoch_ptr() -> *const Cell<u64> {
    GLOBAL_COLLECTION_EPOCH.with(core::ptr::from_ref)
}

fn bump_collection_epoch() {
    GLOBAL_COLLECTION_EPOCH.with(|epoch| {
        epoch.set(epoch.get().wrapping_add(1));
    });
}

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

/// Collection scope selected or executed by [`Heap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcKind {
    /// Generational minor collection scanning roots, remembered old owners, and young cells.
    Minor,
    /// Full-heap mark-sweep collection reclaiming unreachable old and young cells.
    Full,
}

/// Opaque identifier queued when a registered finalization target is collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FinalizationToken(pub u64);

type EphemeronValueEntry = (WeakSlotRef, EphemeronValueSlotRef, Option<fn(RawValue)>);

// 根访问器需在回收开始时重新读取可写槽，因此须将直接引用与槽分开。
// 内部标记只消费 cells 和隐式固定列表，迁移另需可写槽。所有模式都保持
// Trace 回调可见的 cells() 顺序，弱引用和条件引用的登记也完全相同。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum VisitMode {
    #[default]
    General,
    Mark,
    Relocate,
}

/// Reusable collector passed to [`crate::CellKind::trace`] to record outgoing edges.
#[derive(Debug, Default)]
pub struct Visitor {
    mode: VisitMode,
    // 仅本次空闲完整回收的标记工作队列为 true。逐单元 clear 不改变策略。
    release_idle_caches: bool,
    pub(crate) cells: Vec<CellPtr>,
    pub(crate) direct_cells: Vec<CellPtr>,
    pub(crate) value_slots: Vec<RawValueSlotRef>,
    pub(crate) readonly_cells: Vec<CellPtr>,
    pub(crate) invalid_raw_targets: Vec<usize>,
    pub(crate) ephemerons: Vec<(CellPtr, CellPtr)>,
    pub(crate) weak_slots: Vec<WeakSlotRef>,
    pub(crate) ephemeron_slots: Vec<(WeakSlotRef, WeakSlotRef)>,
    pub(crate) ephemeron_value_slots: Vec<EphemeronValueEntry>,
    pub(crate) saw_weak_or_ephemeron: bool,
}

impl Visitor {
    /// Creates an empty visitor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn marking() -> Self {
        Self {
            mode: VisitMode::Mark,
            ..Self::default()
        }
    }

    pub(crate) fn relocating() -> Self {
        Self {
            mode: VisitMode::Relocate,
            ..Self::default()
        }
    }

    /// True only while marking reachable cells in an idle collection. A tracer may
    /// discard its own reconstructible cache edges before registering any slots.
    /// Verification, root enumeration and relocation always use ordinary visitors.
    #[must_use]
    pub const fn releasing_idle_caches(&self) -> bool {
        self.release_idle_caches
    }

    pub(crate) fn clear(&mut self, all: bool) {
        self.cells.clear();
        self.direct_cells.clear();
        self.value_slots.clear();
        self.invalid_raw_targets.clear();
        self.saw_weak_or_ephemeron = false;
        if all {
            self.readonly_cells.clear();
            self.ephemerons.clear();
            self.weak_slots.clear();
            self.ephemeron_slots.clear();
            self.ephemeron_value_slots.clear();
        }
    }

    /// Marks the currently traced cell as a weak/ephemeron container so minor GC re-scans it even
    /// if it currently holds no entries when promoted to the old generation.
    pub const fn note_weak_container(&mut self) {
        self.saw_weak_or_ephemeron = true;
    }

    /// Returns all strong [`CellPtr`] roots or edges recorded in this visitor.
    #[must_use]
    pub fn cells(&self) -> &[CellPtr] {
        &self.cells
    }

    /// Records a read-only strong outgoing reference to `cell` (implicitly pins `cell` for the
    /// current collection since the caller did not expose a writable slot).
    pub fn visit_cell(&mut self, cell: CellPtr) {
        self.cells.push(cell);
        if self.mode == VisitMode::General {
            self.direct_cells.push(cell);
        }
        self.readonly_cells.push(cell);
    }

    /// Records a read-only NaN-boxed [`RawValue`]; traces GC cell pointers (`OBJECT_TAG` and
    /// `HEAP_STRING_TAG`) and implicitly pins any traced cell for the current collection.
    pub fn visit_raw_value(&mut self, value: RawValue) {
        if let Some(addr) = value
            .is_gc_cell()
            .then(|| value.as_pointer_addr())
            .flatten()
        {
            match CellPtr::from_addr(addr) {
                Some(ptr) => self.visit_cell(ptr),
                None => self.invalid_raw_targets.push(addr),
            }
        }
    }

    /// Records a relocatable [`Cell<RawValue>`] slot inside a live heap cell so moving GC can
    /// update relocated GC cell pointers in place.
    pub fn visit_raw_value_slot(&mut self, slot: RawValueSlotRef) {
        if self.mode != VisitMode::Mark {
            self.value_slots.push(slot);
        }
        let value = slot.get();
        if let Some(addr) = value
            .is_gc_cell()
            .then(|| value.as_pointer_addr())
            .flatten()
        {
            match CellPtr::from_addr(addr) {
                Some(ptr) => self.cells.push(ptr),
                None => self.invalid_raw_targets.push(addr),
            }
        }
    }

    /// Records a read-only ephemeron dependency: `value` is marked only once `key` is marked.
    pub fn visit_ephemeron(&mut self, key: CellPtr, value: CellPtr) {
        self.saw_weak_or_ephemeron = true;
        self.ephemerons.push((key, value));
        self.readonly_cells.push(key);
        self.readonly_cells.push(value);
    }

    /// Records a weak slot cleared to `None` if its target remains unmarked after marking.
    pub fn visit_weak_slot(&mut self, slot: WeakSlotRef) {
        self.saw_weak_or_ephemeron = true;
        self.weak_slots.push(slot);
    }

    /// Records a weak-slot ephemeron pair; both slots are cleared automatically if `key` dies.
    pub fn visit_ephemeron_slots(&mut self, key: WeakSlotRef, value: WeakSlotRef) {
        self.saw_weak_or_ephemeron = true;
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
        self.visit_ephemeron_value_with_drop(key, value, None);
    }

    /// Records a weak-key ephemeron value pair with an optional drop callback invoked when GC
    /// clears a dead key's non-`HOLE` value.
    pub fn visit_ephemeron_value_with_drop(
        &mut self,
        key: WeakSlotRef,
        value: EphemeronValueSlotRef,
        on_drop: Option<fn(RawValue)>,
    ) {
        self.saw_weak_or_ephemeron = true;
        self.ephemeron_value_slots.push((key, value, on_drop));
        if let Some(k) = key.get() {
            let raw = value.get();
            if let Some(addr) = raw.is_gc_cell().then(|| raw.as_pointer_addr()).flatten() {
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
    live_immix: Vec<CellPtr>,
    live_large: Vec<CellPtr>,
    unmovable: HashSet<CellPtr>,
}

impl MarkWork {
    fn new() -> Self {
        Self {
            visitor: Visitor::marking(),
            ..Self::default()
        }
    }
}

struct InGcGuard(Rc<Cell<bool>>);

impl Drop for InGcGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[derive(Debug, Clone, Copy)]
struct HeapFlags(u8);

impl HeapFlags {
    const VERIFY_ON_GC: u8 = 1 << 0;
    const MOVE_ALL: u8 = 1 << 1;
    const EVACUATE_YOUNG: u8 = 1 << 2;
    const GENERATIONAL: u8 = 1 << 3;
    const DEFER_ZEAL: u8 = 1 << 4;

    const fn default_flags() -> Self {
        Self(Self::GENERATIONAL)
    }

    const fn get(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    const fn set(&mut self, bit: u8, enabled: bool) {
        if enabled {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }
}

/// Single-threaded Immix-style sticky-generational garbage collected heap for Boa JIT v2.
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
    // Heap-boxed for address stability across `Heap` moves, and declared after `immix`, `large`,
    // and `perm` so all spaces and cell finalizers finish before `global_slab` is dropped.
    pub(crate) global_slab: Box<GlobalSlab>,
    pub(crate) remembered: RefCell<Vec<CellPtr>>,
    pub(crate) weak_owners: Vec<CellPtr>,
    weak_owners_set: HashSet<CellPtr>,
    pin_table: Rc<RefCell<PinTable>>,
    config: HeapConfig,
    stats: HeapStats,
    young_budget: usize,
    next_gc_threshold: usize,
    external_gc_threshold_bytes: usize,
    next_external_gc_threshold: usize,
    zeal_every: Option<u32>,
    zeal_counter: u32,
    flags: HeapFlags,
    in_gc: Rc<Cell<bool>>,
    pub(crate) finalization_regs: Vec<(CellPtr, FinalizationToken)>,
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
            global_slab: Box::default(),
            remembered: RefCell::new(Vec::new()),
            weak_owners: Vec::new(),
            weak_owners_set: HashSet::new(),
            pin_table: Rc::new(RefCell::new(PinTable::default())),
            young_budget: config.young_budget_bytes(),
            next_gc_threshold: config.gc_threshold_bytes,
            external_gc_threshold_bytes: DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES,
            next_external_gc_threshold: thread_external_bytes()
                .saturating_add(DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES),
            config,
            stats: HeapStats::default(),
            zeal_every: None,
            zeal_counter: 0,
            flags: HeapFlags::default_flags(),
            in_gc: Rc::new(Cell::new(false)),
            finalization_regs: Vec::new(),
            pending_cleanups: Vec::new(),
        }
    }

    /// Adjusts the young allocation budget, post-GC heap growth factor percentage, and off-heap
    /// external-byte GC trigger threshold for memory-constrained embedders (such as browser tab
    /// isolates).
    pub fn configure_memory_tuning(
        &mut self,
        gc_threshold_bytes: usize,
        growth_factor_percent: usize,
        external_gc_threshold_bytes: usize,
    ) {
        self.config.gc_threshold_bytes = gc_threshold_bytes.max(2 * 1024 * 1024);
        self.config.growth_factor_percent = growth_factor_percent.max(110);
        self.external_gc_threshold_bytes = external_gc_threshold_bytes.max(1024 * 1024);
        self.young_budget = self.config.young_budget_bytes();
        self.next_gc_threshold = self.config.next_threshold(self.stats.old_live_bytes);
        self.next_external_gc_threshold =
            thread_external_bytes().saturating_add(self.external_gc_threshold_bytes);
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
        (shape.kind.type_id)() == TypeId::of::<T>()
            || self.shape_types.get(&(core::ptr::from_ref(shape) as usize))
                == Some(&TypeId::of::<T>())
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
        let ptr = self.alloc_in_space(fin, fin, aligned, false, |m, o| {
            m.write_fixed(o, shape, cell)
        });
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

    /// Returns the number of live (`count > 0`) [`crate::RawWeakSlot`] entries in this heap.
    #[must_use]
    pub fn live_raw_weaks(&self) -> usize {
        self.global_slab.live_weak_count()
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
        self.flags.set(HeapFlags::VERIFY_ON_GC, enabled);
    }

    /// Returns `true` if automatic pre- and post-GC verification is enabled.
    #[must_use]
    pub const fn verify_on_gc(&self) -> bool {
        self.flags.get(HeapFlags::VERIFY_ON_GC)
    }

    /// Enables or disables `move_all` stress mode (corresponding to `BOA_GC_MOVE_ALL`), forcing
    /// every movable, unpinned `ImmixSpace` survivor to relocate on every minor and full GC.
    pub const fn set_move_all(&mut self, enabled: bool) {
        self.flags.set(HeapFlags::MOVE_ALL, enabled);
    }

    /// Returns `true` if `move_all` stress mode is currently enabled.
    #[must_use]
    pub const fn move_all(&self) -> bool {
        self.flags.get(HeapFlags::MOVE_ALL)
    }

    /// Enables or disables eager young-generation survivor evacuation during minor collections.
    pub const fn set_evacuate_young(&mut self, enabled: bool) {
        self.flags.set(HeapFlags::EVACUATE_YOUNG, enabled);
    }

    /// Returns `true` if eager young-generation survivor evacuation is enabled.
    #[must_use]
    pub const fn evacuate_young(&self) -> bool {
        self.flags.get(HeapFlags::EVACUATE_YOUNG)
    }

    /// Enables or disables sticky-generational minor collections and write-barrier verification.
    ///
    /// Transitional runtimes whose containers mutate in-heap fields without calling
    /// [`Heap::write_barrier`] should disable generational mode so automatic collections always
    /// run full-heap mark-evacuate-sweep cycles.
    pub const fn set_generational(&mut self, enabled: bool) {
        self.flags.set(HeapFlags::GENERATIONAL, enabled);
    }

    /// Returns `true` if generational minor collections and write-barrier checks are enabled.
    #[must_use]
    pub const fn is_generational(&self) -> bool {
        self.flags.get(HeapFlags::GENERATIONAL)
    }

    /// Enables or disables deferred zeal mode.
    ///
    /// When enabled, allocations increment the zeal counter without invoking an immediate
    /// rootless GC; callers drive collection at VM safepoints when [`Heap::should_collect`] is
    /// `true`.
    pub const fn set_defer_zeal(&mut self, enabled: bool) {
        self.flags.set(HeapFlags::DEFER_ZEAL, enabled);
    }

    /// Returns `true` if deferred zeal mode is enabled.
    #[must_use]
    pub const fn is_defer_zeal(&self) -> bool {
        self.flags.get(HeapFlags::DEFER_ZEAL)
    }

    /// Pins the cell referenced by `local` at its current address until the returned [`PinGuard`]
    /// is dropped. Multiple guards may pin the same cell concurrently.
    ///
    /// # Panics
    ///
    /// Panics if `local` belongs to another heap or does not point to a live cell.
    #[must_use]
    pub fn pin<T: HeapCell>(&self, local: Local<'_, T>) -> PinGuard {
        assert_eq!(local.heap_id(), self.id, "Local belongs to another Heap");
        self.pin_cell(local.cell_ptr())
    }

    /// Pins `cell` at its current address until the returned [`PinGuard`] is dropped.
    ///
    /// # Panics
    ///
    /// Panics if `cell` is not currently live in this heap.
    #[must_use]
    pub fn pin_cell(&self, cell: CellPtr) -> PinGuard {
        assert!(self.is_live(cell), "cannot pin dead or foreign cell");
        let bitmap = self
            .immix
            .side_at(cell.addr())
            .map(|(table, off)| (table.pinned_bitmap_rc(), off));
        PinTable::pin(&self.pin_table, cell, bitmap)
    }

    /// Returns `true` if `cell` is currently live and pinned against moving GC.
    #[must_use]
    pub fn is_pinned(&self, cell: CellPtr) -> bool {
        if !self.is_live(cell) {
            return false;
        }
        self.pin_table.borrow().is_pinned(cell.addr())
            || self
                .immix
                .side_at(cell.addr())
                .is_some_and(|(t, o)| t.is_pinned(o))
    }

    /// Returns `true` if the next allocation would reach the configured GC zeal trigger.
    #[must_use]
    pub fn will_trigger_zeal(&self) -> bool {
        let Some(every) = self.zeal_every else {
            return false;
        };
        !self.in_gc.get() && self.zeal_counter.saturating_add(1) >= every
    }

    /// Records one allocation toward the configured GC zeal counter, collecting when reached
    /// unless [`Heap::is_defer_zeal`] is enabled.
    pub fn note_allocation_zeal(&mut self) {
        let Some(every) = self.zeal_every else {
            return;
        };
        if self.in_gc.get() {
            return;
        }
        self.zeal_counter = self.zeal_counter.saturating_add(1);
        if !self.is_defer_zeal() && self.zeal_counter >= every {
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
            shapes_match::<T>(init.cell_header().shape(), shape),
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
    ///
    /// Fast-paths away non-object values, permanent/old targets, young owners, and already-logged
    /// owners; otherwise marks `owner` logged and pushes it onto the remembered set for minor GC.
    pub fn write_barrier(&self, owner: CellPtr, value: RawValue) {
        debug_assert!(self.is_live(owner));
        let Some(target) = CellPtr::from_object_raw_value(value) else {
            return;
        };
        debug_assert!(self.is_live(target));
        if !self.is_young(target) {
            return;
        }
        if self.try_log_old_owner(owner) {
            self.remembered.borrow_mut().push(owner);
        }
    }

    pub(crate) fn flush_slab_dirty(&self) {
        let mut pending = Vec::new();
        self.global_slab.drain_dirty(&mut pending);
        if pending.is_empty() {
            return;
        }
        let mut remembered = self.remembered.borrow_mut();
        for cell in pending {
            let addr = cell.addr();
            if let Some((table, off)) = self.immix.side_at(addr) {
                if table.is_allocated(off)
                    && table.line_mark(off / LINE_SIZE) != 0
                    && table.is_marked(off)
                    && table.is_logged(off)
                {
                    remembered.push(cell);
                }
            } else if self.large.try_log_old(addr).unwrap_or(false) || self.perm.try_log(addr) {
                remembered.push(cell);
            }
        }
    }

    fn try_log_old_owner(&self, owner: CellPtr) -> bool {
        let addr = owner.addr();
        if let Some((table, off)) = self.immix.side_at(addr) {
            return table.is_allocated(off)
                && table.line_mark(off / LINE_SIZE) != 0
                && table.is_marked(off)
                && table.try_log(off);
        }
        if let Some(logged) = self.large.try_log_old(addr) {
            return logged;
        }
        self.perm.try_log(addr)
    }

    fn clear_logged(&self, cell: CellPtr) {
        let addr = cell.addr();
        self.immix.clear_logged_at(addr);
        self.large.clear_logged(addr);
        self.perm.clear_logged(addr);
    }

    fn record_weak_owner(&mut self, cell: CellPtr) {
        if self.weak_owners_set.insert(cell) {
            self.weak_owners.push(cell);
        }
    }

    fn alloc_in_space(
        &mut self,
        immix_finalize: bool,
        large_finalize: bool,
        aligned: usize,
        check_zeal: bool,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        if check_zeal {
            self.note_allocation_zeal();
        }
        let owner_slab = self.global_slab.owner_ptr();
        let cell = if aligned <= LARGE_THRESHOLD {
            self.immix
                .alloc_with(owner_slab, immix_finalize, aligned, write)
        } else {
            self.large
                .alloc_with(owner_slab, large_finalize, aligned, write)
        };
        self.stats.allocated_bytes += aligned;
        self.stats.live_bytes += aligned;
        self.stats.young_allocated_bytes += aligned;
        (self.stats.immix_blocks, self.stats.large_objects) =
            (self.immix.blocks.len(), self.large.cells.len());
        cell
    }

    /// Allocates and initializes a fixed-size cell in `ImmixSpace` (`<= 8 KiB`) or `LargeSpace`.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` mismatches `size_of::<T>()` or `init` lacks a matching [`crate::CellHeader`].
    pub fn alloc_fixed<T: 'static>(&mut self, shape: &'static CellShape, init: T) -> CellPtr {
        let (aligned, fin) = self.prepare_fixed::<T>(shape);
        self.alloc_in_space(fin, fin, aligned, true, |m, o| {
            m.write_fixed(o, shape, init)
        })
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
        let (aligned, fin) = (
            align_up(total_bytes, CELL_ALIGN),
            shape.kind.finalize.is_some(),
        );
        let cell = self.alloc_in_space(fin, fin, aligned, true, |m, o| {
            m.write_dynamic(o, shape, total_bytes, init)
        });
        assert_eq!(cell.as_cell_ref().byte_size(), aligned);
        cell
    }

    /// Allocates a variable-size cell in `ImmixSpace` (`<= 8 KiB`) or `LargeSpace`, passing its
    /// `CELL_ALIGN`-aligned base pointer (`+0`, header written, bytes `8..total_bytes` zeroed) to `init`.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` is not `SizeRule::Dynamic`, `total_bytes < 8`, or the size rule disagrees.
    pub fn alloc_dynamic_raw<F: FnOnce(*mut u8)>(
        &mut self,
        shape: &'static CellShape,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        self.alloc_dynamic_raw_inner(shape, total_bytes, true, true, init)
    }

    /// Like [`Self::alloc_dynamic_raw`], but skips eager `ImmixSpace` finalizer registration so
    /// cells holding no external RC leaves die with zero finalization work; callers must invoke
    /// [`crate::register_cell_finalizer`] once an external RC leaf is stored.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` is not `SizeRule::Dynamic`, `total_bytes < 8`, or the size rule disagrees.
    pub fn alloc_dynamic_raw_lazy_fin<F: FnOnce(*mut u8)>(
        &mut self,
        shape: &'static CellShape,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        self.alloc_dynamic_raw_inner(shape, total_bytes, false, true, init)
    }

    /// Like [`Self::alloc_dynamic_raw_lazy_fin`], but skips pre-zeroing bytes `CELL_ALIGN..total_bytes`.
    ///
    /// Callers must initialize every payload field/slot read by `trace`, `finalize`, or mutators
    /// inside `init` (backing memory may retain recycled bytes from dead cells).
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` is not `SizeRule::Dynamic`, `total_bytes < 8`, or the size rule disagrees.
    pub fn alloc_dynamic_raw_dirty_lazy_fin<F: FnOnce(*mut u8)>(
        &mut self,
        shape: &'static CellShape,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        self.alloc_dynamic_raw_inner(shape, total_bytes, false, false, init)
    }

    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn alloc_dynamic_raw_inner<F: FnOnce(*mut u8)>(
        &mut self,
        shape: &'static CellShape,
        total_bytes: usize,
        register_immix_fin: bool,
        zero_payload: bool,
        init: F,
    ) -> CellPtr {
        assert!(matches!(shape.kind.size, SizeRule::Dynamic(_)) && total_bytes >= CELL_ALIGN);
        self.register_shape(shape);
        let (aligned, fin) = (
            align_up(total_bytes, CELL_ALIGN),
            shape.kind.finalize.is_some(),
        );
        let cell = self.alloc_in_space(register_immix_fin && fin, fin, aligned, true, |m, o| {
            if zero_payload {
                m.write_raw_cell(o, CellHeader::new(shape), total_bytes, init)
            } else {
                m.write_raw_cell_dirty(o, CellHeader::new(shape), total_bytes, init)
            }
        });
        assert_eq!(cell.as_cell_ref().byte_size(), aligned);
        cell
    }

    /// Allocates an immortal, non-moving variable-size cell in `PermSpace` with raw base-pointer init.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` is not `SizeRule::Dynamic`, `total_bytes < 8`, or the size rule disagrees.
    pub fn alloc_perm_dynamic_raw<F: FnOnce(*mut u8)>(
        &mut self,
        shape: &'static CellShape,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        assert!(matches!(shape.kind.size, SizeRule::Dynamic(_)) && total_bytes >= CELL_ALIGN);
        self.register_shape(shape);
        let (aligned, fin) = (
            align_up(total_bytes, CELL_ALIGN),
            shape.kind.finalize.is_some(),
        );
        let cell = self.alloc_in_perm(fin, aligned, |m, o| {
            m.write_raw_cell(o, CellHeader::new(shape), total_bytes, init)
        });
        assert_eq!(cell.as_cell_ref().byte_size(), aligned);
        cell
    }

    /// Allocates a heap-shaped cell (`HEAP_SHAPE_BIT`) in `ImmixSpace` or `LargeSpace`, writing
    /// `shape.addr() | HEAP_SHAPE_BIT [| PREFIX_SLAB_BIT]` at `+0` and passing `+0` to `init`.
    ///
    /// # Panics
    ///
    /// Panics if `shape` is not a live static-header cell, `total_bytes < 8`, or size mismatches.
    pub fn alloc_heap_shaped_raw<F: FnOnce(*mut u8)>(
        &mut self,
        shape: CellPtr,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        self.alloc_heap_shaped_raw_inner(shape, total_bytes, true, init)
    }

    /// Like [`Self::alloc_heap_shaped_raw`], but skips eager `ImmixSpace` finalizer registration
    /// until an external RC leaf is stored via [`crate::register_cell_finalizer`].
    ///
    /// # Panics
    ///
    /// Panics if `shape` is not a live static-header cell, `total_bytes < 8`, or size mismatches.
    pub fn alloc_heap_shaped_raw_lazy_fin<F: FnOnce(*mut u8)>(
        &mut self,
        shape: CellPtr,
        total_bytes: usize,
        init: F,
    ) -> CellPtr {
        self.alloc_heap_shaped_raw_inner(shape, total_bytes, false, init)
    }

    fn alloc_heap_shaped_raw_inner<F: FnOnce(*mut u8)>(
        &mut self,
        shape: CellPtr,
        total_bytes: usize,
        register_immix_fin: bool,
        init: F,
    ) -> CellPtr {
        assert!(
            self.is_live(shape)
                && (shape.read_header_word() & (FORWARDING_BIT | HEAP_SHAPE_BIT)) == 0
                && total_bytes >= CELL_ALIGN
        );
        let live_shape = if !self.is_defer_zeal() && self.will_trigger_zeal() {
            let root = raw_global_from_cell(shape);
            self.note_allocation_zeal();
            let updated = raw_global_cell_ptr(root).expect("rooted heap shape survived zeal GC");
            let _ = drop_raw_global(root);
            updated
        } else {
            self.note_allocation_zeal();
            shape
        };
        let kind = read_shape_instance_kind(live_shape);
        let aligned = align_up(total_bytes, CELL_ALIGN);
        if let SizeRule::Fixed(n) = kind.size {
            assert_eq!(align_up(n, CELL_ALIGN), aligned);
        }
        let fin = kind.finalize.is_some();
        let cell = self.alloc_in_space(register_immix_fin && fin, fin, aligned, false, |m, o| {
            m.write_raw_cell(
                o,
                CellHeader::from_heap_shape(live_shape),
                total_bytes,
                init,
            )
        });
        assert_eq!(cell.as_cell_ref().byte_size(), aligned);
        cell
    }

    fn alloc_in_perm(
        &mut self,
        has_finalize: bool,
        aligned: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let owner_slab = self.global_slab.owner_ptr();
        let cell = self
            .perm
            .alloc_with(owner_slab, has_finalize, aligned, write);
        self.stats.allocated_bytes += aligned;
        self.stats.live_bytes += aligned;
        (self.stats.perm_objects, self.stats.perm_bytes) =
            (self.perm.cells.len(), self.perm.total_bytes);
        let mut probe = Visitor::new();
        let cell_ref = cell.as_cell_ref();
        (cell_ref.kind().trace)(cell_ref, &mut probe);
        if probe.saw_weak_or_ephemeron {
            self.record_weak_owner(cell);
        }
        cell
    }

    /// Allocates an immortal, non-moving fixed-size cell in `PermSpace`.
    ///
    /// # Panics
    ///
    /// Panics if `shape.kind.size` mismatches `size_of::<T>()` or `init` lacks a matching [`crate::CellHeader`].
    pub fn alloc_perm<T: 'static>(&mut self, shape: &'static CellShape, init: T) -> CellPtr {
        let (aligned, fin) = self.prepare_fixed::<T>(shape);
        self.alloc_in_perm(fin, aligned, |m, o| m.write_fixed(o, shape, init))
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

    /// Returns `true` if `cell` is a live young-generation cell (unmarked since allocation).
    #[must_use]
    pub fn is_young(&self, cell: CellPtr) -> bool {
        let addr = cell.addr();
        if let Some((table, off)) = self.immix.side_at(addr) {
            return table.is_allocated(off)
                && table.line_mark(off / LINE_SIZE) != 0
                && !table.is_marked(off);
        }
        self.large.is_young(addr)
    }

    /// Returns `true` if `cell` is a live old-generation cell (sticky-marked or in `PermSpace`).
    #[must_use]
    pub fn is_old(&self, cell: CellPtr) -> bool {
        let addr = cell.addr();
        if let Some((table, off)) = self.immix.side_at(addr) {
            return table.is_allocated(off)
                && table.line_mark(off / LINE_SIZE) != 0
                && table.is_marked(off);
        }
        self.large.is_marked(addr) || self.perm.cells.contains(&addr)
    }

    /// Returns `true` if `cell` currently has its write-barrier logged bit set.
    #[must_use]
    pub fn is_logged(&self, cell: CellPtr) -> bool {
        self.flush_slab_dirty();
        let addr = cell.addr();
        if let Some((table, off)) = self.immix.side_at(addr) {
            return table.is_allocated(off)
                && table.line_mark(off / LINE_SIZE) != 0
                && table.is_logged(off);
        }
        self.large.is_logged(addr) || self.perm.is_logged(addr)
    }

    /// Returns the number of old-generation owners currently queued in the remembered set.
    #[must_use]
    pub fn remembered_len(&self) -> usize {
        self.flush_slab_dirty();
        self.remembered.borrow().len()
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

    /// Returns a fast-path [`Bump`] window safe for inline JIT nursery allocation,
    /// truncated so inline allocations cannot bypass the GC budget or zeal triggers.
    #[must_use]
    pub fn jit_bump_window(&self) -> Bump {
        if self.in_gc.get() || self.zeal_every.is_some() || self.should_collect() {
            return Bump::default();
        }
        let mut bump = self.immix.bump;
        if bump.cursor >= bump.limit {
            return Bump::default();
        }
        let rem = if self.is_generational() {
            self.young_budget
                .saturating_sub(self.stats.young_allocated_bytes)
        } else {
            self.next_gc_threshold.saturating_sub(self.stats.live_bytes)
        };
        bump.limit = bump.limit.min(bump.cursor.saturating_add(rem));
        if bump.cursor >= bump.limit {
            return Bump::default();
        }
        bump
    }

    /// Commits objects inline-allocated by JIT code in `[start, end)` into `ImmixSpace`
    /// side tables and heap statistics.
    ///
    /// # Panics
    ///
    /// Panics if `[start, end)` is outside the active `ImmixSpace` bump window or contains
    /// malformed cells.
    pub fn commit_jit_bump(&mut self, start: usize, end: usize) {
        if end <= start {
            return;
        }
        self.immix.commit_jit_bump(start, end);
        let bytes = end - start;
        self.stats.allocated_bytes += bytes;
        self.stats.live_bytes += bytes;
        self.stats.young_allocated_bytes += bytes;
    }

    /// Returns `true` when young-generation allocations reached the adaptive minor GC budget.
    #[must_use]
    pub const fn should_collect_minor(&self) -> bool {
        self.is_generational() && self.stats.young_allocated_bytes >= self.young_budget
    }

    /// Returns `true` when old-generation (or total, in non-generational mode) live bytes or
    /// off-heap external allocations reached the full GC threshold.
    #[must_use]
    pub fn should_collect_full(&self) -> bool {
        let live = if self.is_generational() {
            self.stats.old_live_bytes
        } else {
            self.stats.live_bytes
        };
        live >= self.next_gc_threshold || thread_external_bytes() >= self.next_external_gc_threshold
    }

    /// Returns `true` when a minor/full allocation budget or GC zeal trigger has been reached.
    #[must_use]
    pub fn should_collect(&self) -> bool {
        let zeal_due = if self.is_defer_zeal() {
            self.zeal_every
                .is_some_and(|every| self.zeal_counter >= every)
        } else {
            self.will_trigger_zeal()
        };
        !self.in_gc.get() && (self.should_collect_minor() || self.should_collect_full() || zeal_due)
    }

    /// Returns the current adaptive minor GC young-generation budget in bytes.
    #[must_use]
    pub const fn young_budget(&self) -> usize {
        self.young_budget
    }

    /// Overrides the current minor GC young-generation budget in bytes.
    pub const fn set_young_budget(&mut self, bytes: usize) {
        self.young_budget = bytes;
    }

    /// Returns the current old-generation full GC threshold in bytes.
    #[must_use]
    pub const fn full_gc_threshold(&self) -> usize {
        self.next_gc_threshold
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
        self.collect_full(&[]);
    }

    /// Runs a generational minor collection using all active [`Scope`], [`GlobalTable`], and
    /// [`RawGlobalSlot`] roots plus the remembered set.
    pub fn collect_minor_auto(&mut self) {
        self.collect_minor(&[]);
    }

    /// Runs [`Heap::collect_full`], verifying heap invariants before and after when `verify_on_gc` is set.
    ///
    /// # Panics
    ///
    /// Panics if `verify_on_gc` is enabled and [`Heap::verify`] detects any violation.
    pub fn collect_with_verify(&mut self, extra_roots: &[CellPtr]) {
        self.collect_kind_with_verify(GcKind::Full, extra_roots);
    }

    /// Runs [`Heap::collect_minor`], verifying heap invariants before and after when `verify_on_gc` is set.
    ///
    /// # Panics
    ///
    /// Panics if `verify_on_gc` is enabled and [`Heap::verify`] detects any violation.
    pub fn collect_minor_with_verify(&mut self, extra_roots: &[CellPtr]) {
        self.collect_kind_with_verify(GcKind::Minor, extra_roots);
    }

    fn collect_kind_with_verify(&mut self, kind: GcKind, extra_roots: &[CellPtr]) {
        if self.verify_on_gc() {
            let pre = self.verify(extra_roots);
            assert!(pre.is_ok(), "pre-GC heap verification failed: {pre:?}");
        }
        match kind {
            GcKind::Minor => self.collect_minor(extra_roots),
            GcKind::Full => self.collect_full(extra_roots),
        }
        if self.verify_on_gc() {
            let post = self.verify(extra_roots);
            assert!(post.is_ok(), "post-GC heap verification failed: {post:?}");
        }
    }

    /// Runs a full collection using an externally populated root [`Visitor`], verifying before
    /// and after when `verify_on_gc` is set and relocating any writable root slots in place.
    ///
    /// # Panics
    ///
    /// Panics if `verify_on_gc` is enabled and verification detects any violation.
    pub fn collect_with_roots_visitor(&mut self, root_visitor: &Visitor) {
        self.collect_full_with_visitor(root_visitor, false);
    }

    /// Like [`Self::collect_with_roots_visitor`], allowing reachable cells to drop
    /// idle cache edges during marking. The VM must be quiescent.
    pub fn collect_idle_with_roots_visitor(&mut self, root_visitor: &Visitor) {
        self.collect_full_with_visitor(root_visitor, true);
    }

    fn collect_full_with_visitor(&mut self, root_visitor: &Visitor, release_idle_caches: bool) {
        if self.verify_on_gc() {
            let pre = self.verify_with_visitor(root_visitor);
            assert!(pre.is_ok(), "pre-GC heap verification failed: {pre:?}");
        }
        self.collect_full_inner(&[], Some(root_visitor), release_idle_caches);
        if self.verify_on_gc() {
            let post = self.verify_with_visitor(root_visitor);
            assert!(post.is_ok(), "post-GC heap verification failed: {post:?}");
        }
    }

    /// Runs a minor collection using an externally populated root [`Visitor`], verifying before
    /// and after when `verify_on_gc` is set and relocating any writable root slots in place.
    ///
    /// # Panics
    ///
    /// Panics if `verify_on_gc` is enabled and verification detects any violation.
    pub fn collect_minor_with_roots_visitor(&mut self, root_visitor: &Visitor) {
        if self.verify_on_gc() {
            let pre = self.verify_with_visitor(root_visitor);
            assert!(pre.is_ok(), "pre-GC heap verification failed: {pre:?}");
        }
        self.collect_minor_inner(&[], Some(root_visitor));
        if self.verify_on_gc() {
            let post = self.verify_with_visitor(root_visitor);
            assert!(post.is_ok(), "post-GC heap verification failed: {post:?}");
        }
    }

    /// Runs either a full or minor collection with an externally populated root [`Visitor`] based
    /// on generational mode and the old-generation threshold, verifying before and after when
    /// `verify_on_gc` is set.
    ///
    /// # Panics
    ///
    /// Panics if `verify_on_gc` is enabled and verification detects any violation.
    pub fn collect_recommended_with_roots_visitor(&mut self, root_visitor: &Visitor) -> GcKind {
        if !self.is_generational() || self.should_collect_full() {
            self.collect_with_roots_visitor(root_visitor);
            GcKind::Full
        } else {
            self.collect_minor_with_roots_visitor(root_visitor);
            GcKind::Minor
        }
    }

    /// Runs either a full or minor collection based on the old-generation threshold and returns
    /// which [`GcKind`] was executed.
    pub fn collect_recommended(&mut self, roots: &[CellPtr]) -> GcKind {
        if !self.is_generational() || self.should_collect_full() {
            self.collect_full(roots);
            GcKind::Full
        } else {
            self.collect_minor(roots);
            GcKind::Minor
        }
    }

    /// Runs a full non-moving mark-sweep collection from active [`Scope`]s, [`GlobalTable`],
    /// [`RawGlobalSlot`]s, and `roots`.
    pub fn collect(&mut self, roots: &[CellPtr]) {
        self.collect_full(roots);
    }

    /// Runs a sticky-generational minor collection scanning roots, remembered old owners, and
    /// weak containers while leaving unreachable old cells untouched.
    pub fn collect_minor(&mut self, roots: &[CellPtr]) {
        self.collect_minor_inner(roots, None);
    }

    fn collect_minor_inner(&mut self, roots: &[CellPtr], root_visitor: Option<&Visitor>) {
        let started = Instant::now();
        self.in_gc.set(true);
        let _in_gc = InGcGuard(Rc::clone(&self.in_gc));

        self.flush_slab_dirty();
        let young_snaps = snapshot_young_blocks(&self.immix);
        self.immix.prepare_minor_gc();

        let mut work = MarkWork::new();
        self.mark_roots(roots, &mut work);
        if let Some(rv) = root_visitor {
            self.mark_root_visitor(rv, &mut work);
        }
        let scanned_remembered = self.scan_remembered(&mut work);
        self.scan_old_weak_owners(&mut work);
        self.mark_to_fixed_point(&mut work);
        work.unmovable
            .extend(work.visitor.readonly_cells.iter().copied());
        self.clear_weak_and_cleanups(&work.visitor);

        let mut dead = Vec::new();
        self.immix.collect_finalizers_minor(&mut dead);
        self.large.collect_finalizers_minor(&mut dead);
        run_finalizers(&dead);

        let evac = self.evacuate_and_relocate_minor(
            &mut work,
            &young_snaps,
            &scanned_remembered,
            root_visitor,
        );

        // Keep reclaimed young blocks pooled up to the active nursery budget (capped at 32 MiB)
        // during minor GC so steady-state allocation loops avoid repeated OS decommit/commit and
        // zero-page fault churn; full GC trims back down to `max_pooled_blocks` (4 MiB).
        let minor_max_pooled = if self.config.max_pooled_blocks >= DEFAULT_MAX_POOLED_BLOCKS {
            let young_blocks = self.young_budget / BLOCK_SIZE;
            self.config.max_pooled_blocks.max(young_blocks.min(1024))
        } else {
            self.config.max_pooled_blocks
        };
        self.immix.sweep_minor(minor_max_pooled);
        self.large.sweep_minor();
        self.prune_dead_pins();

        self.finish_minor_stats(
            started.elapsed(),
            work.marked_bytes,
            evac.moved_objects,
            evac.moved_bytes,
        );
    }

    /// Runs a full mark-evacuate-sweep collection across all spaces, compacting fragmented
    /// `ImmixSpace` blocks (or all movable blocks under `move_all`) and keeping survivors
    /// sticky-marked as old-generation cells.
    pub fn collect_full(&mut self, roots: &[CellPtr]) {
        self.collect_full_inner(roots, None, false);
    }

    /// Releases pooled empty Immix blocks above `max_pooled` back to the OS allocator.
    pub fn trim_free_pools(&mut self, max_pooled: usize) {
        self.immix.trim_free_pool(max_pooled);
        self.stats.immix_blocks = self.immix.blocks.len();
    }

    /// Visits whole unused pages inside partially occupied Immix blocks, coalescing
    /// adjacent pages. The callback may advise the OS to discard their contents, but
    /// must leave the memory committed, readable and writable for subsequent allocations.
    /// Call at a mutator safepoint, without re-entering the VM. Invalid or unsupported
    /// page sizes are ignored.
    pub fn for_each_unused_page(
        &mut self,
        page_size: usize,
        visit: impl FnMut(&mut [core::mem::MaybeUninit<u8>]),
    ) {
        if !self.in_gc.get() {
            crate::raw::visit_unused_immix_pages(&mut self.immix, page_size, visit);
        }
    }

    fn collect_full_inner(
        &mut self,
        roots: &[CellPtr],
        root_visitor: Option<&Visitor>,
        release_idle_caches: bool,
    ) {
        let started = Instant::now();
        self.in_gc.set(true);
        let _in_gc = InGcGuard(Rc::clone(&self.in_gc));

        self.global_slab.clear_dirty();
        self.remembered.get_mut().clear();
        self.weak_owners.clear();
        self.weak_owners_set.clear();
        self.immix.prepare_gc();
        self.large.prepare_gc();
        self.perm.clear_all_logged();

        let mut work = MarkWork::new();
        work.visitor.release_idle_caches = release_idle_caches;
        self.mark_roots(roots, &mut work);
        if let Some(rv) = root_visitor {
            self.mark_root_visitor(rv, &mut work);
        }
        self.trace_perm_roots(&mut work);
        self.mark_to_fixed_point(&mut work);
        work.visitor.release_idle_caches = false;
        work.unmovable
            .extend(work.visitor.readonly_cells.iter().copied());
        self.clear_weak_and_cleanups(&work.visitor);

        let mut dead = Vec::new();
        self.immix.collect_finalizers(true, &mut dead);
        self.large.collect_finalizers(true, &mut dead);
        run_finalizers(&dead);

        let evac = self.evacuate_and_relocate_full(&mut work, root_visitor);
        #[cfg(test)]
        if evac.moved_objects != 0 {
            crate::moving::assert_marked_bytes(&self.immix, &work.live_immix);
        }

        self.immix.sweep(self.config.max_pooled_blocks);
        self.immix.trim_free_pool(self.config.max_pooled_blocks);
        self.large.sweep();
        self.prune_dead_pins();

        self.finish_full_stats(
            started.elapsed(),
            work.marked_bytes,
            evac.moved_objects,
            evac.moved_bytes,
        );
    }

    fn evacuate_and_relocate_minor(
        &mut self,
        work: &mut MarkWork,
        young_snaps: &BlockMap<YoungBlockSnapshot>,
        scanned_remembered: &[CellPtr],
        root_visitor: Option<&Visitor>,
    ) -> EvacSummary {
        let candidates = select_minor_candidates(
            &work.live_immix,
            young_snaps,
            self.move_all(),
            self.evacuate_young(),
        );
        let owner_slab = self.global_slab.owner_ptr();
        let summary = evacuate_immix_cells(
            &mut self.immix,
            owner_slab,
            &mut work.live_immix,
            &candidates,
            &work.unmovable,
            &self.pin_table.borrow(),
        );
        if summary.moved_objects > 0 {
            self.immix.finish_evac_blocks_minor(&summary.evac_blocks);
            relocate_root_tables(
                &self.scope_arena,
                &self.global_table,
                &self.global_slab,
                &mut self.finalization_regs,
                &mut self.weak_owners,
                &mut self.weak_owners_set,
            );
            if let Some(rv) = root_visitor {
                relocate_visitor_slots(rv);
            }
            let mut visitor = Visitor::relocating();
            relocate_cell_list(scanned_remembered, &mut visitor);
            relocate_cell_list(&self.weak_owners, &mut visitor);
            relocate_cell_list(&work.live_large, &mut visitor);
            relocate_cell_list(&work.live_immix, &mut visitor);
        }
        summary
    }

    fn evacuate_and_relocate_full(
        &mut self,
        work: &mut MarkWork,
        root_visitor: Option<&Visitor>,
    ) -> EvacSummary {
        #[cfg(test)]
        crate::moving::assert_marked_bytes(&self.immix, &work.live_immix);
        let candidates = select_full_candidates(&self.immix, self.move_all());
        let owner_slab = self.global_slab.owner_ptr();
        let summary = evacuate_immix_cells(
            &mut self.immix,
            owner_slab,
            &mut work.live_immix,
            &candidates,
            &work.unmovable,
            &self.pin_table.borrow(),
        );
        if summary.moved_objects > 0 {
            relocate_root_tables(
                &self.scope_arena,
                &self.global_table,
                &self.global_slab,
                &mut self.finalization_regs,
                &mut self.weak_owners,
                &mut self.weak_owners_set,
            );
            if let Some(rv) = root_visitor {
                relocate_visitor_slots(rv);
            }
            let mut visitor = Visitor::relocating();
            let perm_cells: Vec<CellPtr> = self
                .perm
                .cells
                .iter()
                .filter_map(|&addr| CellPtr::from_addr(addr))
                .collect();
            relocate_cell_list(&perm_cells, &mut visitor);
            relocate_cell_list(&work.live_large, &mut visitor);
            relocate_cell_list(&work.live_immix, &mut visitor);
        }
        summary
    }

    fn prune_dead_pins(&self) {
        let (immix, large, perm) = (&self.immix, &self.large, &self.perm);
        self.pin_table.borrow_mut().prune_dead(|addr| {
            immix
                .side_at(addr)
                .is_some_and(|(t, o)| t.is_allocated(o) && t.line_mark(o / LINE_SIZE) != 0)
                || large.cells.contains_key(&addr)
                || perm.cells.contains(&addr)
        });
    }

    fn mark_root_visitor(&mut self, root_visitor: &Visitor, work: &mut MarkWork) {
        work.unmovable
            .extend(root_visitor.readonly_cells.iter().copied());
        work.visitor
            .ephemerons
            .extend(root_visitor.ephemerons.iter().copied());
        work.visitor
            .weak_slots
            .extend(root_visitor.weak_slots.iter().copied());
        work.visitor
            .ephemeron_slots
            .extend(root_visitor.ephemeron_slots.iter().copied());
        work.visitor
            .ephemeron_value_slots
            .extend(root_visitor.ephemeron_value_slots.iter().copied());
        for &cell in &root_visitor.direct_cells {
            self.mark_cell(cell, work);
        }
        for slot in &root_visitor.value_slots {
            if let Some(cell) = CellPtr::from_gc_raw_value(slot.get()) {
                self.mark_cell(cell, work);
            }
        }
    }

    fn mark_roots(&mut self, roots: &[CellPtr], work: &mut MarkWork) {
        for &root in roots {
            work.unmovable.insert(root);
            self.mark_cell(root, work);
        }
        let mut handle_roots = Vec::new();
        let mut collect_slot = |slot: &Cell<RawValue>, immobile: bool| {
            if let Some(ptr) = CellPtr::from_gc_raw_value(slot.get()) {
                handle_roots.push((ptr, immobile));
            }
        };
        self.scope_arena
            .0
            .visit_active_slots(&mut |slot: &Cell<RawValue>| collect_slot(slot, false));
        self.global_table
            .visit_live_slots(&mut |slot: &Cell<RawValue>| collect_slot(slot, false));
        self.global_slab
            .visit_live_slots_with_flags(&mut collect_slot);
        for (root, immobile) in handle_roots {
            if immobile {
                work.unmovable.insert(root);
            }
            self.mark_cell(root, work);
        }
    }

    fn trace_perm_roots(&mut self, work: &mut MarkWork) {
        let perm_cells: Vec<CellPtr> = self
            .perm
            .cells
            .iter()
            .filter_map(|&addr| CellPtr::from_addr(addr))
            .collect();
        for cell in perm_cells {
            work.visitor.clear(false);
            let r = cell.as_cell_ref();
            if let Some(shape) = r.heap_shape() {
                self.mark_cell(shape, work);
            }
            (r.kind().trace)(r, &mut work.visitor);
            if work.visitor.saw_weak_or_ephemeron {
                self.record_weak_owner(cell);
            }
            for idx in 0..work.visitor.cells.len() {
                self.mark_cell(work.visitor.cells[idx], work);
            }
        }
    }

    fn scan_remembered(&mut self, work: &mut MarkWork) -> Vec<CellPtr> {
        let remembered = core::mem::take(self.remembered.get_mut());
        let mut rem_visitor = Visitor::marking();
        for &owner in &remembered {
            self.clear_logged(owner);
            rem_visitor.clear(true);
            let r = owner.as_cell_ref();
            if let Some(shape) = r.heap_shape() {
                self.mark_cell(shape, work);
            }
            (r.kind().trace)(r, &mut rem_visitor);
            if rem_visitor.saw_weak_or_ephemeron {
                self.record_weak_owner(owner);
            }
            work.unmovable
                .extend(rem_visitor.readonly_cells.iter().copied());
            for &child in &rem_visitor.cells {
                self.mark_cell(child, work);
            }
        }
        remembered
    }

    fn scan_old_weak_owners(&self, work: &mut MarkWork) {
        for &owner in &self.weak_owners {
            work.visitor.clear(false);
            let r = owner.as_cell_ref();
            (r.kind().trace)(r, &mut work.visitor);
        }
    }

    fn finish_minor_stats(
        &mut self,
        elapsed: Duration,
        promoted_bytes: usize,
        moved_objects: u64,
        moved_bytes: usize,
    ) {
        let prev_young = self.stats.young_allocated_bytes;
        let reclaimed = prev_young.saturating_sub(promoted_bytes);
        let new_old = self.stats.old_live_bytes + promoted_bytes;
        let new_live = new_old + self.perm.total_bytes;

        let s = &mut self.stats;
        s.collections += 1;
        s.minor_collections += 1;
        s.reclaimed_bytes += reclaimed;
        s.moved_objects += moved_objects;
        s.moved_bytes += moved_bytes;
        s.young_allocated_bytes = 0;
        s.old_live_bytes = new_old;
        (s.live_bytes, s.last_pause, s.total_pause) = (new_live, elapsed, s.total_pause + elapsed);
        (s.immix_blocks, s.large_objects) = (self.immix.blocks.len(), self.large.cells.len());

        self.zeal_counter = 0;
        self.young_budget =
            self.config
                .adapt_young_budget(self.young_budget, prev_young, promoted_bytes);
        bump_collection_epoch();
    }

    fn finish_full_stats(
        &mut self,
        elapsed: Duration,
        marked_bytes: usize,
        moved_objects: u64,
        moved_bytes: usize,
    ) {
        let new_live = marked_bytes + self.perm.total_bytes;
        let s = &mut self.stats;
        s.collections += 1;
        s.full_collections += 1;
        s.reclaimed_bytes += s.live_bytes.saturating_sub(new_live);
        s.moved_objects += moved_objects;
        s.moved_bytes += moved_bytes;
        s.young_allocated_bytes = 0;
        s.old_live_bytes = marked_bytes;
        (s.live_bytes, s.last_pause, s.total_pause) = (new_live, elapsed, s.total_pause + elapsed);
        (s.immix_blocks, s.large_objects) = (self.immix.blocks.len(), self.large.cells.len());

        self.zeal_counter = 0;
        self.next_gc_threshold = self.config.next_threshold(marked_bytes);
        self.next_external_gc_threshold =
            thread_external_bytes().saturating_add(self.external_gc_threshold_bytes.max(1));
        bump_collection_epoch();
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

    /// Verifies structural integrity using an externally populated root [`Visitor`].
    ///
    /// # Errors
    ///
    /// Returns every detected [`VerifyError`] when any heap invariant fails.
    pub fn verify_with_visitor(&self, root_visitor: &Visitor) -> Result<(), Vec<VerifyError>> {
        verify_heap_with_visitor(self, root_visitor)
    }

    fn mark_cell(&mut self, cell: CellPtr, work: &mut MarkWork) -> bool {
        let addr = cell.addr();
        match self
            .immix
            .mark_with_size_status(addr, || cell.as_cell_ref().byte_size())
        {
            ImmixMarkResult::MarkedNew(size) => {
                work.marked_bytes += size;
                work.live_immix.push(cell);
                work.stack.push(cell);
                return true;
            }
            ImmixMarkResult::AlreadyMarked => return false,
            ImmixMarkResult::NotInImmix => {}
        }
        if !self.large.cells.is_empty()
            && let Some(newly) = self.large.mark(addr)
        {
            if newly {
                work.marked_bytes += cell.as_cell_ref().byte_size();
                work.live_large.push(cell);
                work.stack.push(cell);
                return true;
            }
            return false;
        }
        false
    }

    fn mark_to_fixed_point(&mut self, work: &mut MarkWork) {
        loop {
            while let Some(cell) = work.stack.pop() {
                work.visitor.clear(false);
                let r = cell.as_cell_ref();
                if let Some(shape) = r.heap_shape() {
                    self.mark_cell(shape, work);
                }
                (r.kind().trace)(r, &mut work.visitor);
                if work.visitor.saw_weak_or_ephemeron {
                    self.record_weak_owner(cell);
                }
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
        for &(k, v, on_drop) in &visitor.ephemeron_value_slots {
            if k.get().is_some_and(|c| !alive(c.addr())) {
                k.clear();
                let old_val = v.get();
                v.clear();
                if let Some(drop_fn) = on_drop
                    && !old_val.is_hole()
                {
                    drop_fn(old_val);
                }
            }
        }
        self.global_slab.clear_dead_weak_slots(alive);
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
