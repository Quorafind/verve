//! Full structural verifier for [`Heap`].

#![forbid(unsafe_code)]

use core::cell::Cell;
use std::collections::HashSet;

use boa_jit_abi::{
    CELL_ALIGN, FORWARDING_BIT, HEAP_SHAPE_BIT, RawValue, SHAPE_INSTANCE_KIND_OFFSET,
};

use crate::gc::{Heap, Visitor};
use crate::raw::{
    BLOCK_SIZE, CellPtr, HEADER_FLAGS_MASK, IMMIX_HEADER_BYTES, LINE_SIZE, PREFIX_SLAB_BIT,
    align_up, read_forwarding, read_owner_slab_checked,
};

/// Structural integrity violation detected by [`Heap::verify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyError {
    /// A root pointer does not refer to the start of a live cell.
    InvalidRoot(usize),
    /// A cell header word is null, misaligned, marked as forwarded, or names an unknown shape.
    InvalidHeader(usize),
    /// A cell reports a byte size smaller than [`crate::CellHeader`] or overflowing its bounds.
    InvalidCellSize {
        /// Address of the cell.
        cell: usize,
        /// Byte size reported by its [`crate::SizeRule`].
        size: usize,
    },
    /// An allocated `ImmixSpace` cell spans an unmarked (free) line.
    CellInFreeLine {
        /// Address of the cell.
        cell: usize,
        /// Zero-based line index (`0..128`) whose line mark was zero.
        line: u8,
    },
    /// A traced outgoing reference does not point to the start of any live cell.
    DanglingReference {
        /// Address of the source cell.
        from: usize,
        /// Target address that failed validation.
        target: usize,
    },
    /// A block in the `ImmixSpace` free pool retains non-empty side-table metadata.
    CorruptFreeBlock(usize),
    /// An old-generation cell holds a strong edge to a young cell without being logged in the
    /// generational remembered set.
    MissingWriteBarrier {
        /// Old-generation cell missing write-barrier logging.
        owner: CellPtr,
        /// Young-generation target referenced by `owner`.
        target: CellPtr,
    },
    /// An `ImmixSpace` block's `finalizers` list disagrees with its live finalizable cells.
    InconsistentFinalizers(usize),
    /// A tracked weak-container owner no longer points to a live cell.
    InvalidWeakOwner(usize),
    /// A pending `FinalizationRegistry` entry no longer points to a live cell.
    InvalidFinalizationReg(usize),
}

struct VerifyCtx<'a> {
    heap: &'a Heap,
    remembered: HashSet<CellPtr>,
    visitor: Visitor,
    errors: Vec<VerifyError>,
}

pub(crate) fn verify_heap(heap: &Heap, roots: &[CellPtr]) -> Result<(), Vec<VerifyError>> {
    verify_heap_inner(heap, roots, None)
}

pub(crate) fn verify_heap_with_visitor(
    heap: &Heap,
    root_visitor: &Visitor,
) -> Result<(), Vec<VerifyError>> {
    verify_heap_inner(heap, &[], Some(root_visitor))
}

fn verify_heap_inner(
    heap: &Heap,
    roots: &[CellPtr],
    root_visitor: Option<&Visitor>,
) -> Result<(), Vec<VerifyError>> {
    heap.flush_slab_dirty();
    let mut ctx = VerifyCtx {
        heap,
        remembered: heap.remembered.borrow().iter().copied().collect(),
        visitor: Visitor::new(),
        errors: Vec::new(),
    };
    ctx.verify_immix();
    ctx.verify_large();
    ctx.verify_perm();
    ctx.verify_roots(roots, root_visitor);
    ctx.verify_registries();
    if ctx.errors.is_empty() {
        Ok(())
    } else {
        Err(ctx.errors)
    }
}

impl VerifyCtx<'_> {
    fn verify_immix(&mut self) {
        let expected_slab = self.heap.global_slab.owner_ptr();
        for block in self.heap.immix.blocks.values() {
            let expected_side = Some(core::ptr::from_ref(&*block.side));
            if block.in_free_pool {
                if !block.side.is_empty()
                    || block.mem.read_slab_ptr(0) != Some(expected_slab)
                    || block.mem.read_side_table_ptr(CELL_ALIGN) != expected_side
                {
                    self.errors
                        .push(VerifyError::CorruptFreeBlock(block.mem.base_addr()));
                }
                continue;
            }
            if block.mem.read_slab_ptr(0) != Some(expected_slab)
                || block.mem.read_side_table_ptr(CELL_ALIGN) != expected_side
            {
                self.errors
                    .push(VerifyError::InvalidHeader(block.mem.base_addr()));
            }
            let mut expected_fin = HashSet::new();
            for off in block.side.iter_allocated_offsets() {
                if off < IMMIX_HEADER_BYTES {
                    self.errors
                        .push(VerifyError::InvalidHeader(block.mem.base_addr() + off));
                    continue;
                }
                let cell = block.mem.cell_at(off);
                let Some(sz) = self.verify_cell(cell, BLOCK_SIZE - off, false, false) else {
                    continue;
                };
                if block.side.has_finalizer(off) {
                    if cell.as_cell_ref().kind().finalize.is_none() {
                        self.errors
                            .push(VerifyError::InconsistentFinalizers(block.mem.base_addr()));
                    }
                    expected_fin.insert(u16::try_from(off).expect("u16 offset"));
                }
                for line in off / LINE_SIZE..=(off + sz - 1) / LINE_SIZE {
                    if block.side.line_mark(line) == 0 {
                        self.errors.push(VerifyError::CellInFreeLine {
                            cell: cell.addr(),
                            line: u8::try_from(line).expect("line fits in u8"),
                        });
                    }
                }
            }
            let mut seen_fin = HashSet::new();
            let mut fin_ok = true;
            for &off in &*block.side.finalizers() {
                if !expected_fin.contains(&off) || !seen_fin.insert(off) {
                    fin_ok = false;
                }
            }
            if !fin_ok || seen_fin.len() != expected_fin.len() {
                self.errors
                    .push(VerifyError::InconsistentFinalizers(block.mem.base_addr()));
            }
        }
    }

    fn verify_large(&mut self) {
        for entry in self.heap.large.cells.values() {
            let _ = self.verify_cell(entry.cell, entry.byte_size, true, true);
        }
    }

    fn verify_perm(&mut self) {
        for &addr in &self.heap.perm.cells {
            if let Some(cell) = CellPtr::from_addr(addr) {
                let _ = self.verify_cell(cell, usize::MAX, false, true);
            } else {
                self.errors.push(VerifyError::InvalidHeader(addr));
            }
        }
    }

    fn verify_roots(&mut self, extra_roots: &[CellPtr], root_visitor: Option<&Visitor>) {
        for &r in extra_roots {
            if !self.heap.is_live(r) {
                self.errors.push(VerifyError::InvalidRoot(r.addr()));
            }
        }
        if let Some(rv) = root_visitor {
            for &r in &rv.readonly_cells {
                if !self.heap.is_live(r) {
                    self.errors.push(VerifyError::InvalidRoot(r.addr()));
                }
            }
            for &addr in &rv.invalid_raw_targets {
                self.errors.push(VerifyError::InvalidRoot(addr));
            }
            for slot in &rv.value_slots {
                let raw = slot.get();
                if raw.is_gc_cell() {
                    match raw.as_pointer_addr() {
                        Some(addr) if self.heap.space_of_addr(addr).is_some() => {}
                        Some(addr) => self.errors.push(VerifyError::InvalidRoot(addr)),
                        None => self.errors.push(VerifyError::InvalidRoot(0)),
                    }
                }
            }
            for slot in &rv.weak_slots {
                if let Some(c) = slot.get()
                    && !self.heap.is_live(c)
                {
                    self.errors.push(VerifyError::InvalidRoot(c.addr()));
                }
            }
        }
        let mut check_slot = |slot: &Cell<RawValue>, immobile: bool| {
            let raw = slot.get();
            if raw.is_gc_cell() {
                match raw.as_pointer_addr() {
                    Some(addr) if self.heap.space_of_addr(addr).is_some() => {
                        if immobile {
                            let valid_immobile = CellPtr::from_addr(addr).is_some_and(|cell| {
                                self.heap.is_live(cell) && read_forwarding(cell).is_none()
                            });
                            if !valid_immobile {
                                self.errors.push(VerifyError::InvalidRoot(addr));
                            }
                        }
                    }
                    Some(addr) => self.errors.push(VerifyError::InvalidRoot(addr)),
                    None => self.errors.push(VerifyError::InvalidRoot(0)),
                }
            }
        };
        self.heap
            .scope_arena
            .0
            .visit_active_slots(&mut |slot: &Cell<RawValue>| check_slot(slot, false));
        self.heap
            .global_table
            .visit_live_slots(&mut |slot: &Cell<RawValue>| check_slot(slot, false));
        self.heap
            .global_slab
            .visit_live_slots_with_flags(&mut check_slot);
        self.heap
            .global_slab
            .visit_live_weak_slots(&mut |slot: &Cell<RawValue>| check_slot(slot, false));
    }

    fn verify_registries(&mut self) {
        for &owner in &self.heap.weak_owners {
            if !self.heap.is_live(owner) {
                self.errors
                    .push(VerifyError::InvalidWeakOwner(owner.addr()));
            }
        }
        for &(target, _) in &self.heap.finalization_regs {
            if !self.heap.is_live(target) {
                self.errors
                    .push(VerifyError::InvalidFinalizationReg(target.addr()));
            }
        }
    }

    fn verify_heap_shape(&self, addr: usize) -> Option<CellPtr> {
        let shape_ptr = CellPtr::from_addr(addr)?;
        if !self.heap.is_live(shape_ptr) {
            return None;
        }
        let shape_hdr = shape_ptr.read_header_word();
        if shape_hdr == 0
            || (shape_hdr & (FORWARDING_BIT | HEAP_SHAPE_BIT)) != 0
            || read_forwarding(shape_ptr).is_some()
        {
            return None;
        }
        let static_shape = shape_hdr & !HEADER_FLAGS_MASK;
        if !self.heap.known_shapes.contains(&static_shape) {
            return None;
        }
        if shape_ptr.as_cell_ref().byte_size() < SHAPE_INSTANCE_KIND_OFFSET + CELL_ALIGN {
            return None;
        }
        Some(shape_ptr)
    }

    fn verify_cell(
        &mut self,
        cell: CellPtr,
        bound: usize,
        exact: bool,
        expect_prefix_slab: bool,
    ) -> Option<usize> {
        let word = cell.read_header_word();
        let has_prefix = (word & PREFIX_SLAB_BIT) != 0;
        let has_heap_shape = (word & HEAP_SHAPE_BIT) != 0;
        let base_word = word & !HEADER_FLAGS_MASK;
        let base_ok = word != 0
            && (word & FORWARDING_BIT) == 0
            && has_prefix == expect_prefix_slab
            && read_forwarding(cell).is_none()
            && base_word != 0
            && base_word.is_multiple_of(CELL_ALIGN)
            && read_owner_slab_checked(cell) == Some(self.heap.global_slab.owner_ptr());
        let heap_shape = if !base_ok {
            self.errors.push(VerifyError::InvalidHeader(cell.addr()));
            return None;
        } else if has_heap_shape {
            let Some(shape_ptr) = self.verify_heap_shape(base_word) else {
                self.errors.push(VerifyError::InvalidHeader(cell.addr()));
                return None;
            };
            Some(shape_ptr)
        } else if self.heap.known_shapes.contains(&base_word) {
            None
        } else {
            self.errors.push(VerifyError::InvalidHeader(cell.addr()));
            return None;
        };
        let raw = cell.as_cell_ref().raw_byte_size();
        let aligned = align_up(raw, CELL_ALIGN);
        if raw < CELL_ALIGN || aligned > bound || (exact && aligned != bound) {
            self.errors.push(VerifyError::InvalidCellSize {
                cell: cell.addr(),
                size: raw,
            });
            return None;
        }
        self.visitor.clear(true);
        let r = cell.as_cell_ref();
        (r.kind().trace)(r, &mut self.visitor);
        self.verify_edges(cell, heap_shape);
        Some(aligned)
    }

    fn verify_edges(&mut self, owner: CellPtr, heap_shape: Option<CellPtr>) {
        let from = owner.addr();
        let mut check = |target: usize| {
            if self.heap.space_of_addr(target).is_none() {
                self.errors
                    .push(VerifyError::DanglingReference { from, target });
            }
        };
        self.visitor.cells.iter().for_each(|c| check(c.addr()));
        self.visitor
            .invalid_raw_targets
            .iter()
            .for_each(|&t| check(t));
        self.visitor.ephemerons.iter().for_each(|&(k, v)| {
            check(k.addr());
            check(v.addr());
        });
        let slots = self
            .visitor
            .weak_slots
            .iter()
            .copied()
            .chain(
                self.visitor
                    .ephemeron_slots
                    .iter()
                    .flat_map(|&(k, v)| [k, v]),
            )
            .chain(
                self.visitor
                    .ephemeron_value_slots
                    .iter()
                    .map(|&(k, _, _)| k),
            );
        slots
            .filter_map(crate::raw::WeakSlotRef::get)
            .for_each(|c| check(c.addr()));
        for &(_, val_slot, _) in &self.visitor.ephemeron_value_slots {
            let val = val_slot.get();
            if val.is_gc_cell() {
                check(val.as_pointer_addr().unwrap_or(0));
            }
        }
        if self.heap.is_generational()
            && self.heap.is_old(owner)
            && !(self.heap.is_logged(owner) && self.remembered.contains(&owner))
        {
            if let Some(shape) = heap_shape
                && self.heap.is_young(shape)
            {
                self.errors.push(VerifyError::MissingWriteBarrier {
                    owner,
                    target: shape,
                });
            }
            for &target in &self.visitor.cells {
                if self.heap.is_young(target) {
                    self.errors
                        .push(VerifyError::MissingWriteBarrier { owner, target });
                }
            }
        }
    }
}

impl Heap {
    /// Invokes `f` with `(cell, kind)` for every currently live cell across `ImmixSpace`,
    /// `LargeSpace`, and `PermSpace`.
    ///
    /// Callers must not allocate into the heap or trigger GC from inside `f`.
    pub fn for_each_live_cell(&self, mut f: impl FnMut(CellPtr, &'static crate::CellKind)) {
        for block in self.immix.blocks.values() {
            if block.in_free_pool {
                continue;
            }
            for off in block.side.iter_allocated_offsets() {
                let cell = block.mem.cell_at(off);
                f(cell, cell.as_cell_ref().kind());
            }
        }
        for entry in self.large.cells.values() {
            f(entry.cell, entry.cell.as_cell_ref().kind());
        }
        for &addr in &self.perm.cells {
            if let Some(cell) = CellPtr::from_addr(addr) {
                f(cell, cell.as_cell_ref().kind());
            }
        }
    }

    /// Visits only individual LargeSpace allocations above a size threshold. Returning
    /// `false` stops the walk. The visitor may not allocate in this heap or trigger GC.
    pub fn visit_large_cells(
        &self,
        min_size: usize,
        mut visit: impl FnMut(CellPtr, &'static crate::CellKind) -> bool,
    ) {
        for entry in self.large.cells.values() {
            if entry.byte_size >= min_size && !visit(entry.cell, entry.cell.as_cell_ref().kind()) {
                break;
            }
        }
    }

    /// Returns live cell counts and aligned byte totals grouped by `CellKind::name`, sorted by
    /// descending byte total.
    #[must_use]
    pub fn live_cell_histogram(&self) -> Vec<(&'static str, usize, usize)> {
        let mut by_kind: std::collections::HashMap<&'static str, (usize, usize)> =
            std::collections::HashMap::new();
        self.for_each_live_cell(|cell, kind| {
            let bytes = align_up(cell.as_cell_ref().raw_byte_size(), CELL_ALIGN);
            let entry = by_kind.entry(kind.name).or_insert((0, 0));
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
}
