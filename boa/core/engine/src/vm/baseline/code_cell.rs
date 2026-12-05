//! In-heap [`CodeCell`] owning an executable W^X [`ExecRegion`] and bytecode-to-native PC map
//! (JIT v2 J6-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::cell::Cell;

use boa_heap::{CellPtr, Trace, Visitor, managed_payload_ref, mark_dirty_cell};
use boa_masm::exec::ExecRegion;

use crate::heap::HeapOptCell;

/// Compilation tier of a [`CodeCell`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum CodeKind {
    /// Single-pass T1 template baseline machine code.
    Baseline,
    /// Optimizing SSA T2 machine code (J7).
    Optimized,
}

/// GC-managed code object wrapping an [`ExecRegion`] plus metadata.
///
/// When a `CodeCell` becomes unreachable, `ManagedCell<CodeCell>` runs its `Drop` finalizer,
/// dropping `ExecRegion` which unregisters Windows SEH unwind tables (`RtlDeleteFunctionTable`),
/// releases executable pages, and decrements [`boa_masm::exec::LiveCode`] accounting.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct CodeCell {
    pub(crate) region: ExecRegion,
    /// Sorted `(bytecode_pc, native_offset)` entries for OSR entry and catch-handler resume.
    pub(crate) pc_map: Box<[(u32, u32)]>,
    pub(crate) register_count: u32,
    pub(crate) kind: CodeKind,
    /// Non-zero once invalidated by a speculative dependency change (used by T2 in J7).
    pub(crate) invalidated: Box<Cell<u8>>,
    /// Strong root keeping the latest live T2 `OptCode` alive alongside this function's T1 code.
    pub(crate) opt_code: HeapOptCell,
    /// Strong root keeping the latest live T2 OSR `OptCode` alive alongside this function's T1 code.
    pub(crate) osr_code: HeapOptCell,
}

impl Trace for CodeCell {
    fn trace(&self, visitor: &mut Visitor) {
        self.opt_code.trace(visitor);
        self.osr_code.trace(visitor);
    }
}

impl CodeCell {
    /// Constructs a new [`CodeCell`] owning `region` and sorted `pc_map`.
    #[must_use]
    pub(crate) fn new(
        region: ExecRegion,
        pc_map: Box<[(u32, u32)]>,
        register_count: u32,
        kind: CodeKind,
    ) -> Self {
        debug_assert!(pc_map.windows(2).all(|w| w[0].0 < w[1].0));
        Self {
            region,
            pc_map,
            register_count,
            kind,
            invalidated: Box::new(Cell::new(0)),
            opt_code: HeapOptCell::none(),
            osr_code: HeapOptCell::none(),
        }
    }

    /// Strongly anchors `opt_cell` to `code_cell` so moving GC preserves the T2 code while live.
    #[inline]
    pub(crate) fn set_opt_code(code_cell: CellPtr, opt_cell: Option<CellPtr>) {
        // SAFETY: Caller passes a live `ManagedCell<CodeCell>`.
        let cell = unsafe { Self::from_cell(code_cell) };
        if let Some(opt) = opt_cell {
            cell.opt_code.set(opt);
            mark_dirty_cell(code_cell);
        } else {
            cell.opt_code.clear();
        }
    }

    /// Strongly anchors the head of the T2 OSR `OptCode` chain to `code_cell`.
    #[inline]
    pub(crate) fn set_osr_code(code_cell: CellPtr, opt_cell: Option<CellPtr>) {
        // SAFETY: Caller passes a live `ManagedCell<CodeCell>`.
        let cell = unsafe { Self::from_cell(code_cell) };
        if let Some(opt) = opt_cell {
            cell.osr_code.set(opt);
            mark_dirty_cell(code_cell);
        } else {
            cell.osr_code.clear();
        }
    }

    /// Raw entry pointer to byte offset `0` of the executable mapping.
    #[inline]
    #[must_use]
    pub(crate) fn entry_ptr(&self) -> *const u8 {
        self.region.as_ptr()
    }

    /// Resolves `bytecode_pc` to a native machine-code byte offset via binary search.
    #[inline]
    #[must_use]
    pub(crate) fn native_offset_for_pc(&self, bytecode_pc: u32) -> Option<u32> {
        let idx = self
            .pc_map
            .binary_search_by_key(&bytecode_pc, |&(pc, _)| pc)
            .ok()?;
        Some(self.pc_map[idx].1)
    }

    /// Resolves `bytecode_pc` to an absolute machine-code pointer inside this region.
    #[inline]
    #[must_use]
    pub(crate) fn native_ptr_for_pc(&self, bytecode_pc: u32) -> Option<*const u8> {
        let off = self.native_offset_for_pc(bytecode_pc)? as usize;
        debug_assert!(off < self.region.code_len());
        // SAFETY: `off < self.region.code_len()` lies inside the live executable mapping.
        Some(unsafe { self.region.as_ptr().add(off) })
    }

    /// Borrows a live `ManagedCell<CodeCell>` payload reference.
    ///
    /// # Safety
    /// Caller guarantees `cell` is a live, non-forwarded `ManagedCell<CodeCell>`.
    #[inline]
    #[must_use]
    pub(crate) unsafe fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Caller upholds live `ManagedCell<CodeCell>` invariant.
        unsafe { managed_payload_ref::<Self>(cell) }
    }
}
