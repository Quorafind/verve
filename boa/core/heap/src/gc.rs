//! Core garbage collector: [`Heap`], [`Visitor`], ephemeron fixed-point, and full mark-sweep.

#![forbid(unsafe_code)]

use core::mem::size_of;
use std::collections::HashSet;
use std::time::Instant;

use boa_jit_abi::{Bump, CELL_ALIGN, RawValue};

use crate::immix::ImmixSpace;
use crate::large::LargeSpace;
use crate::perm::PermSpace;
use crate::raw::{
    CellPtr, CellRef, CellShape, LARGE_THRESHOLD, LINE_SIZE, RawRegion, SizeRule, WeakSlotRef,
    align_up,
};
use crate::stats::{HeapConfig, HeapStats};
use crate::verify::{VerifyError, verify_heap};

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
        }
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
}

#[derive(Default)]
struct MarkWork {
    stack: Vec<CellPtr>,
    visitor: Visitor,
    marked_bytes: usize,
}

/// Single-threaded Immix-style garbage collected heap for Boa JIT v2 (J1 non-moving phase).
#[derive(Debug)]
pub struct Heap {
    pub(crate) immix: ImmixSpace,
    pub(crate) large: LargeSpace,
    pub(crate) perm: PermSpace,
    pub(crate) known_shapes: HashSet<usize>,
    config: HeapConfig,
    stats: HeapStats,
    allocated_since_gc: usize,
    next_gc_threshold: usize,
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
        Self {
            immix: ImmixSpace::default(),
            large: LargeSpace::default(),
            perm: PermSpace::default(),
            known_shapes: HashSet::new(),
            next_gc_threshold: config.gc_threshold_bytes,
            config,
            stats: HeapStats::default(),
            allocated_since_gc: 0,
            finalization_regs: Vec::new(),
            pending_cleanups: Vec::new(),
        }
    }

    /// Registers a static [`CellShape`] as valid for heap verification.
    pub fn register_shape(&mut self, shape: &'static CellShape) {
        self.known_shapes
            .insert(core::ptr::from_ref(shape) as usize);
    }

    fn alloc_managed(
        &mut self,
        has_finalize: bool,
        aligned: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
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
        assert!(matches!(shape.kind.size, SizeRule::Fixed(n) if n == size_of::<T>()));
        self.register_shape(shape);
        let aligned = align_up(size_of::<T>(), CELL_ALIGN);
        let fin = shape.kind.finalize.is_some();
        self.alloc_managed(fin, aligned, |m, o| m.write_fixed(o, shape, init))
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
        let cell = self.alloc_managed(fin, aligned, |m, o| {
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
        assert!(matches!(shape.kind.size, SizeRule::Fixed(n) if n == size_of::<T>()));
        self.register_shape(shape);
        let aligned = align_up(size_of::<T>(), CELL_ALIGN);
        let fin = shape.kind.finalize.is_some();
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

    /// Runs a full non-moving mark-sweep collection starting from `roots`.
    pub fn collect(&mut self, roots: &[CellPtr]) {
        let started = Instant::now();
        self.immix.prepare_gc();
        self.large.prepare_gc();

        let mut work = MarkWork::default();
        for &root in roots {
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

        let (elapsed, new_live) = (started.elapsed(), work.marked_bytes + self.perm.total_bytes);
        let s = &mut self.stats;
        s.collections += 1;
        s.reclaimed_bytes += s.live_bytes.saturating_sub(new_live);
        (s.live_bytes, s.last_pause, s.total_pause) = (new_live, elapsed, s.total_pause + elapsed);
        (s.immix_blocks, s.large_objects) = (self.immix.blocks.len(), self.large.cells.len());
        self.allocated_since_gc = 0;
        self.next_gc_threshold = self.config.next_threshold(new_live);
    }

    /// Verifies structural integrity of all spaces, cell headers, line marks, edges, and `roots`.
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
