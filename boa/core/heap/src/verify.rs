//! Full structural verifier for [`Heap`].

#![forbid(unsafe_code)]

use core::cell::Cell;

use boa_jit_abi::{CELL_ALIGN, FORWARDING_BIT, RawValue};

use crate::gc::{Heap, Visitor};
use crate::raw::{BLOCK_SIZE, CellPtr, LINE_SIZE, align_up};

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
}

pub(crate) fn verify_heap(heap: &Heap, roots: &[CellPtr]) -> Result<(), Vec<VerifyError>> {
    let mut errors = Vec::new();
    let mut visitor = Visitor::new();
    for block in heap.immix.blocks.values() {
        if block.in_free_pool {
            if !block.side.is_empty() {
                errors.push(VerifyError::CorruptFreeBlock(block.mem.base_addr()));
            }
            continue;
        }
        for off in block.side.iter_allocated_offsets() {
            let cell = block.mem.cell_at(off);
            let Some(sz) = verify_cell(
                heap,
                cell,
                BLOCK_SIZE - off,
                false,
                &mut visitor,
                &mut errors,
            ) else {
                continue;
            };
            for line in off / LINE_SIZE..=(off + sz - 1) / LINE_SIZE {
                if block.side.line_mark(line) == 0 {
                    errors.push(VerifyError::CellInFreeLine {
                        cell: cell.addr(),
                        line: u8::try_from(line).expect("line fits in u8"),
                    });
                }
            }
        }
    }
    for entry in heap.large.cells.values() {
        let _ = verify_cell(
            heap,
            entry.cell,
            entry.byte_size,
            true,
            &mut visitor,
            &mut errors,
        );
    }
    for &addr in &heap.perm.cells {
        if let Some(c) = CellPtr::from_addr(addr) {
            let _ = verify_cell(heap, c, usize::MAX, false, &mut visitor, &mut errors);
        } else {
            errors.push(VerifyError::InvalidHeader(addr));
        }
    }
    verify_roots(heap, roots, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn verify_roots(heap: &Heap, extra_roots: &[CellPtr], errors: &mut Vec<VerifyError>) {
    for &r in extra_roots {
        if !heap.is_live(r) {
            errors.push(VerifyError::InvalidRoot(r.addr()));
        }
    }
    let mut check_slot = |slot: &Cell<RawValue>| {
        let raw = slot.get();
        if raw.is_object() {
            match raw.as_pointer_addr() {
                Some(addr) if heap.space_of_addr(addr).is_some() => {}
                Some(addr) => errors.push(VerifyError::InvalidRoot(addr)),
                None => errors.push(VerifyError::InvalidRoot(0)),
            }
        }
    };
    heap.scope_arena.0.visit_active_slots(&mut check_slot);
    heap.global_table.visit_live_slots(&mut check_slot);
    heap.global_slab.visit_live_slots(&mut check_slot);
}

fn verify_cell(
    heap: &Heap,
    cell: CellPtr,
    bound: usize,
    exact: bool,
    visitor: &mut Visitor,
    errors: &mut Vec<VerifyError>,
) -> Option<usize> {
    let word = cell.read_header_word();
    let ok = word != 0
        && (word & FORWARDING_BIT) == 0
        && word.is_multiple_of(CELL_ALIGN)
        && heap.known_shapes.contains(&word);
    if !ok {
        errors.push(VerifyError::InvalidHeader(cell.addr()));
        return None;
    }
    let raw = cell.as_cell_ref().raw_byte_size();
    let aligned = align_up(raw, CELL_ALIGN);
    if raw < CELL_ALIGN || aligned > bound || (exact && aligned != bound) {
        errors.push(VerifyError::InvalidCellSize {
            cell: cell.addr(),
            size: raw,
        });
        return None;
    }
    visitor.clear(true);
    let r = cell.as_cell_ref();
    (r.kind().trace)(r, visitor);
    let from = cell.addr();
    let mut check = |target: usize| {
        if heap.space_of_addr(target).is_none() {
            errors.push(VerifyError::DanglingReference { from, target });
        }
    };
    visitor.cells.iter().for_each(|c| check(c.addr()));
    visitor.invalid_raw_targets.iter().for_each(|&t| check(t));
    visitor.ephemerons.iter().for_each(|&(k, v)| {
        check(k.addr());
        check(v.addr());
    });
    let slots = visitor
        .weak_slots
        .iter()
        .copied()
        .chain(visitor.ephemeron_slots.iter().flat_map(|&(k, v)| [k, v]))
        .chain(visitor.ephemeron_value_slots.iter().map(|&(k, _)| k));
    slots
        .filter_map(crate::raw::WeakSlotRef::get)
        .for_each(|c| check(c.addr()));
    for &(_, val_slot) in &visitor.ephemeron_value_slots {
        let val = val_slot.get();
        if val.is_object() {
            check(val.as_pointer_addr().unwrap_or(0));
        }
    }
    Some(aligned)
}
