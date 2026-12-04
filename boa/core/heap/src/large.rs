//! Independent allocation space for large cells (`> 8 KiB`).

#![forbid(unsafe_code)]

use core::cell::Cell;
use std::collections::HashMap;

use boa_jit_abi::CELL_ALIGN;

use crate::raw::{CellPtr, GlobalSlabPtr, RawRegion};

#[derive(Debug)]
pub(crate) struct LargeCell {
    _mem: RawRegion,
    pub(crate) cell: CellPtr,
    pub(crate) byte_size: usize,
    marked: bool,
    logged: Cell<bool>,
    has_finalize: bool,
}

#[derive(Debug, Default)]
pub(crate) struct LargeSpace {
    pub(crate) cells: HashMap<usize, LargeCell>,
    young_addrs: Vec<usize>,
}

impl LargeSpace {
    pub(crate) fn alloc_with(
        &mut self,
        owner_slab: GlobalSlabPtr,
        has_finalize: bool,
        byte_size: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let region_bytes = byte_size
            .checked_add(CELL_ALIGN)
            .expect("LargeSpace allocation size overflow");
        let mut mem = RawRegion::new_aligned(region_bytes, CELL_ALIGN);
        mem.write_slab_ptr(0, owner_slab);
        let cell = write(&mut mem, CELL_ALIGN);
        mem.set_prefix_slab(CELL_ALIGN);
        let addr = cell.addr();
        let entry = LargeCell {
            _mem: mem,
            cell,
            byte_size,
            marked: false,
            logged: Cell::new(false),
            has_finalize,
        };
        assert!(self.cells.insert(addr, entry).is_none());
        self.young_addrs.push(addr);
        cell
    }

    pub(crate) fn prepare_gc(&mut self) {
        self.young_addrs.clear();
        for cell in self.cells.values_mut() {
            cell.marked = false;
            cell.logged.set(false);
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

    pub(crate) fn is_young(&self, addr: usize) -> bool {
        self.cells.get(&addr).is_some_and(|e| !e.marked)
    }

    pub(crate) fn is_logged(&self, addr: usize) -> bool {
        self.cells.get(&addr).is_some_and(|e| e.logged.get())
    }

    pub(crate) fn try_log_old(&self, addr: usize) -> Option<bool> {
        let entry = self.cells.get(&addr)?;
        if !entry.marked || entry.logged.get() {
            return Some(false);
        }
        entry.logged.set(true);
        Some(true)
    }

    pub(crate) fn clear_logged(&self, addr: usize) {
        if let Some(entry) = self.cells.get(&addr) {
            entry.logged.set(false);
        }
    }

    pub(crate) fn collect_finalizers(&mut self, only_unmarked: bool, out: &mut Vec<CellPtr>) {
        for entry in self.cells.values_mut() {
            if entry.has_finalize && (!only_unmarked || !entry.marked) {
                entry.has_finalize = false;
                out.push(entry.cell);
            }
        }
    }

    pub(crate) fn collect_finalizers_minor(&mut self, out: &mut Vec<CellPtr>) {
        for &addr in &self.young_addrs {
            if let Some(entry) = self.cells.get_mut(&addr)
                && entry.has_finalize
                && !entry.marked
            {
                entry.has_finalize = false;
                out.push(entry.cell);
            }
        }
    }

    pub(crate) fn sweep(&mut self) {
        self.cells.retain(|_, entry| entry.marked);
    }

    pub(crate) fn sweep_minor(&mut self) {
        for addr in core::mem::take(&mut self.young_addrs) {
            if self.cells.get(&addr).is_some_and(|entry| !entry.marked) {
                self.cells.remove(&addr);
            }
        }
    }
}
