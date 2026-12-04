//! Independent allocation space for large cells (`> 8 KiB`).

#![forbid(unsafe_code)]

use std::collections::HashMap;

use boa_jit_abi::CELL_ALIGN;

use crate::raw::{CellPtr, RawRegion};

#[derive(Debug)]
pub(crate) struct LargeCell {
    _mem: RawRegion,
    pub(crate) cell: CellPtr,
    pub(crate) byte_size: usize,
    marked: bool,
    has_finalize: bool,
}

#[derive(Debug, Default)]
pub(crate) struct LargeSpace {
    pub(crate) cells: HashMap<usize, LargeCell>,
}

impl LargeSpace {
    pub(crate) fn alloc_with(
        &mut self,
        has_finalize: bool,
        byte_size: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let mut mem = RawRegion::new_aligned(byte_size, CELL_ALIGN);
        let cell = write(&mut mem, 0);
        let entry = LargeCell {
            _mem: mem,
            cell,
            byte_size,
            marked: false,
            has_finalize,
        };
        assert!(self.cells.insert(cell.addr(), entry).is_none());
        cell
    }

    pub(crate) fn prepare_gc(&mut self) {
        for cell in self.cells.values_mut() {
            cell.marked = false;
        }
    }

    pub(crate) fn mark(&mut self, addr: usize) -> Option<bool> {
        let entry = self.cells.get_mut(&addr)?;
        let newly = !entry.marked;
        entry.marked = true;
        Some(newly)
    }

    pub(crate) fn is_marked(&self, addr: usize) -> bool {
        self.cells.get(&addr).is_some_and(|e| e.marked)
    }

    pub(crate) fn collect_finalizers(&mut self, only_unmarked: bool, out: &mut Vec<CellPtr>) {
        for entry in self.cells.values_mut() {
            if entry.has_finalize && (!only_unmarked || !entry.marked) {
                entry.has_finalize = false;
                out.push(entry.cell);
            }
        }
    }

    pub(crate) fn sweep(&mut self) {
        self.cells.retain(|_, entry| entry.marked);
    }
}
