//! Permanent non-moving, non-collected allocation space.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use boa_jit_abi::CELL_ALIGN;

use crate::raw::{BLOCK_SIZE, CellPtr, RawRegion};

#[derive(Debug, Default)]
pub(crate) struct PermSpace {
    chunks: Vec<RawRegion>,
    cursor: usize,
    pub(crate) cells: HashSet<usize>,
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
        has_finalize: bool,
        aligned_bytes: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let (chunk_idx, offset) = self.reserve(aligned_bytes);
        let ptr = write(&mut self.chunks[chunk_idx], offset);
        assert!(self.cells.insert(ptr.addr()), "duplicate PermSpace address");
        if has_finalize {
            self.finalizers.push(ptr);
        }
        self.total_bytes += aligned_bytes;
        ptr
    }
}
