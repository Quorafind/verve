//! Permanent non-moving, non-collected allocation space.

#![forbid(unsafe_code)]

use core::cell::RefCell;
use std::collections::HashSet;

use boa_jit_abi::CELL_ALIGN;

use crate::raw::{BLOCK_SIZE, CellPtr, GlobalSlabPtr, RawRegion};

#[derive(Debug, Default)]
pub(crate) struct PermSpace {
    chunks: Vec<RawRegion>,
    cursor: usize,
    pub(crate) cells: HashSet<usize>,
    logged: RefCell<HashSet<usize>>,
    pub(crate) finalizers: Vec<CellPtr>,
    pub(crate) total_bytes: usize,
}

impl PermSpace {
    fn reserve(&mut self, aligned_bytes: usize) -> (usize, usize) {
        if let Some(last) = self.chunks.last()
            && let Some(end) = self.cursor.checked_add(aligned_bytes)
            && end <= last.layout.size()
        {
            let offset = self.cursor;
            self.cursor = end;
            return (self.chunks.len() - 1, offset);
        }
        self.chunks.push(RawRegion::new_aligned(
            aligned_bytes.max(BLOCK_SIZE),
            CELL_ALIGN,
        ));
        self.cursor = aligned_bytes;
        (self.chunks.len() - 1, 0)
    }

    pub(crate) fn alloc_with(
        &mut self,
        owner_slab: GlobalSlabPtr,
        has_finalize: bool,
        aligned_bytes: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let slot_bytes = aligned_bytes
            .checked_add(CELL_ALIGN)
            .expect("PermSpace allocation size overflow");
        let (chunk_idx, offset) = self.reserve(slot_bytes);
        let chunk = &mut self.chunks[chunk_idx];
        chunk.write_slab_ptr(offset, owner_slab);
        let ptr = write(chunk, offset + CELL_ALIGN);
        chunk.set_prefix_slab(offset + CELL_ALIGN);
        assert!(self.cells.insert(ptr.addr()), "duplicate PermSpace address");
        if has_finalize {
            self.finalizers.push(ptr);
        }
        self.total_bytes += aligned_bytes;
        ptr
    }

    pub(crate) fn is_logged(&self, addr: usize) -> bool {
        self.logged.borrow().contains(&addr)
    }

    pub(crate) fn try_log(&self, addr: usize) -> bool {
        self.cells.contains(&addr) && self.logged.borrow_mut().insert(addr)
    }

    pub(crate) fn clear_logged(&self, addr: usize) {
        self.logged.borrow_mut().remove(&addr);
    }

    pub(crate) fn clear_all_logged(&mut self) {
        self.logged.get_mut().clear();
    }
}
