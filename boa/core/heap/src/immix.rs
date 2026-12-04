//! Immix-style block and line allocator for small and medium cells (`<= 8 KiB`).

#![forbid(unsafe_code)]

use std::collections::HashMap;

use boa_jit_abi::{Bump, CELL_ALIGN};

use crate::raw::{
    BITMAP_WORDS, BLOCK_MASK, BLOCK_SIZE, CellPtr, LINE_SIZE, LINES_PER_BLOCK, RawRegion,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BlockAddr(usize);

/// Per-block GC metadata stored outside the 32 `KiB` cell block.
#[derive(Debug)]
pub struct BlockSideTable {
    mark_bitmap: [u64; BITMAP_WORDS],
    alloc_bitmap: [u64; BITMAP_WORDS],
    line_marks: [u8; LINES_PER_BLOCK],
    logged_bitmap: [u64; BITMAP_WORDS],
    pinned_bitmap: [u64; BITMAP_WORDS],
    finalizers: Vec<u16>,
}

impl Default for BlockSideTable {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockSideTable {
    /// Creates an empty side table with all bitmaps and line marks cleared.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mark_bitmap: [0; BITMAP_WORDS],
            alloc_bitmap: [0; BITMAP_WORDS],
            line_marks: [0; LINES_PER_BLOCK],
            logged_bitmap: [0; BITMAP_WORDS],
            pinned_bitmap: [0; BITMAP_WORDS],
            finalizers: Vec::new(),
        }
    }

    const fn test(bitmap: &[u64; BITMAP_WORDS], offset: usize) -> bool {
        let w = offset / CELL_ALIGN;
        (bitmap[w / 64] & (1u64 << (w % 64))) != 0
    }

    const fn write_bit(bitmap: &mut [u64; BITMAP_WORDS], offset: usize, value: bool) {
        let w = offset / CELL_ALIGN;
        let mask = 1u64 << (w % 64);
        if value {
            bitmap[w / 64] |= mask;
        } else {
            bitmap[w / 64] &= !mask;
        }
    }

    fn mark_lines(&mut self, offset: usize, size: usize) {
        self.line_marks[offset / LINE_SIZE..=(offset + size - 1) / LINE_SIZE].fill(1);
    }

    pub(crate) fn record_alloc(&mut self, offset: usize, size: usize, has_finalize: bool) {
        Self::write_bit(&mut self.alloc_bitmap, offset, true);
        self.mark_lines(offset, size);
        if has_finalize {
            self.finalizers
                .push(u16::try_from(offset).expect("u16 offset"));
        }
    }

    /// Returns `true` if the cell at `offset` was marked in the current GC cycle.
    #[must_use]
    pub fn is_marked(&self, offset: usize) -> bool {
        Self::test(&self.mark_bitmap, offset)
    }

    /// Returns `true` if `offset` starts a currently allocated cell.
    #[must_use]
    pub fn is_allocated(&self, offset: usize) -> bool {
        Self::test(&self.alloc_bitmap, offset)
    }

    /// Returns the line mark byte for `line` (`0` = free, non-zero = occupied).
    #[must_use]
    pub fn line_mark(&self, line: usize) -> u8 {
        self.line_marks[line]
    }

    /// Returns `true` if the J2a write-barrier logged bit is set for `offset`.
    #[must_use]
    pub fn is_logged(&self, offset: usize) -> bool {
        Self::test(&self.logged_bitmap, offset)
    }

    /// Sets or clears the J2a write-barrier logged bit for `offset`.
    pub fn set_logged(&mut self, offset: usize, value: bool) {
        Self::write_bit(&mut self.logged_bitmap, offset, value);
    }

    /// Returns `true` if the J2b pinned bit is set for `offset`.
    #[must_use]
    pub fn is_pinned(&self, offset: usize) -> bool {
        Self::test(&self.pinned_bitmap, offset)
    }

    /// Sets or clears the J2b pinned bit for `offset`.
    pub fn set_pinned(&mut self, offset: usize, value: bool) {
        Self::write_bit(&mut self.pinned_bitmap, offset, value);
    }

    pub(crate) fn clear(&mut self, reset_all: bool) {
        (self.mark_bitmap, self.line_marks) = ([0; BITMAP_WORDS], [0; LINES_PER_BLOCK]);
        if reset_all {
            self.alloc_bitmap = [0; BITMAP_WORDS];
            self.logged_bitmap = [0; BITMAP_WORDS];
            self.pinned_bitmap = [0; BITMAP_WORDS];
            self.finalizers.clear();
        }
    }

    pub(crate) fn iter_allocated_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.alloc_bitmap.iter().enumerate().flat_map(|(w, &bits)| {
            let mut rem = bits;
            core::iter::from_fn(move || {
                (rem != 0).then(|| {
                    let tz = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    (w * 64 + tz) * CELL_ALIGN
                })
            })
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.alloc_bitmap == [0; BITMAP_WORDS]
            && self.line_marks == [0; LINES_PER_BLOCK]
            && self.finalizers.is_empty()
    }
}

#[derive(Debug)]
pub(crate) struct ImmixBlock {
    pub(crate) mem: RawRegion,
    pub(crate) side: Box<BlockSideTable>,
    next_scan_line: usize,
    pub(crate) in_free_pool: bool,
}

impl ImmixBlock {
    fn find_free_lines(&mut self, min_bytes: usize) -> Option<(usize, usize)> {
        let needed = min_bytes.div_ceil(LINE_SIZE);
        let mut i = self.next_scan_line;
        while i < LINES_PER_BLOCK {
            if self.side.line_marks[i] != 0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < LINES_PER_BLOCK && self.side.line_marks[i] == 0 {
                i += 1;
            }
            if i - start >= needed {
                self.next_scan_line = i;
                return Some((start * LINE_SIZE, i * LINE_SIZE));
            }
        }
        self.next_scan_line = LINES_PER_BLOCK;
        None
    }
}

#[derive(Debug, Default)]
pub(crate) struct ImmixSpace {
    pub(crate) blocks: HashMap<BlockAddr, ImmixBlock>,
    pub(crate) bump: Bump,
    overflow_bump: Bump,
    recyclable_blocks: Vec<BlockAddr>,
    free_blocks: Vec<BlockAddr>,
}

impl ImmixSpace {
    fn take_free_block(&mut self) -> BlockAddr {
        if let Some(id) = self.free_blocks.pop() {
            self.blocks.get_mut(&id).expect("pooled").in_free_pool = false;
            return id;
        }
        let mem = RawRegion::new_aligned(BLOCK_SIZE, BLOCK_SIZE);
        let id = BlockAddr(mem.base_addr());
        let side = Box::default();
        let blk = ImmixBlock {
            mem,
            side,
            next_scan_line: 0,
            in_free_pool: false,
        };
        assert!(self.blocks.insert(id, blk).is_none());
        id
    }

    fn try_bump(bump: &mut Bump, size: usize) -> Option<(BlockAddr, usize)> {
        let next = (bump.limit != 0).then(|| bump.cursor.checked_add(size))??;
        (next <= bump.limit).then(|| {
            let addr = bump.cursor;
            bump.cursor = next;
            (BlockAddr(addr & BLOCK_MASK), addr & (BLOCK_SIZE - 1))
        })
    }

    fn reserve(&mut self, size: usize) -> (BlockAddr, usize) {
        if let Some(hit) = Self::try_bump(&mut self.bump, size) {
            return hit;
        }
        if size > LINE_SIZE {
            if let Some(hit) = Self::try_bump(&mut self.overflow_bump, size) {
                return hit;
            }
            let id = self.take_free_block();
            self.blocks.get_mut(&id).expect("overflow").next_scan_line = LINES_PER_BLOCK;
            self.overflow_bump = Bump {
                cursor: id.0 + size,
                limit: id.0 + BLOCK_SIZE,
            };
            return (id, 0);
        }
        let next = (self.bump.limit != 0)
            .then(|| BlockAddr((self.bump.limit - 1) & BLOCK_MASK))
            .and_then(|id| {
                self.blocks
                    .get_mut(&id)?
                    .find_free_lines(size)
                    .map(|w| (id, w))
            });
        let (id, (s, e)) = next.unwrap_or_else(|| {
            let id = self
                .recyclable_blocks
                .pop()
                .unwrap_or_else(|| self.take_free_block());
            let w = self
                .blocks
                .get_mut(&id)
                .expect("next")
                .find_free_lines(size)
                .expect("free");
            (id, w)
        });
        self.bump = Bump {
            cursor: id.0 + s + size,
            limit: id.0 + e,
        };
        (id, s)
    }

    pub(crate) fn alloc_with(
        &mut self,
        has_finalize: bool,
        aligned_bytes: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let (id, off) = self.reserve(aligned_bytes);
        let b = self.blocks.get_mut(&id).expect("reserved");
        let ptr = write(&mut b.mem, off);
        b.side.record_alloc(off, aligned_bytes, has_finalize);
        ptr
    }

    pub(crate) fn side_at(&self, addr: usize) -> Option<(&BlockSideTable, usize)> {
        let base = addr
            .is_multiple_of(CELL_ALIGN)
            .then_some(addr & BLOCK_MASK)?;
        self.blocks
            .get(&BlockAddr(base))
            .map(|b| (&*b.side, addr - base))
    }

    pub(crate) fn mark_with_size(
        &mut self,
        addr: usize,
        size_fn: impl FnOnce() -> usize,
    ) -> Option<usize> {
        let base = addr
            .is_multiple_of(CELL_ALIGN)
            .then_some(addr & BLOCK_MASK)?;
        let table = &mut self.blocks.get_mut(&BlockAddr(base))?.side;
        let off = addr - base;
        if !table.is_allocated(off) || table.is_marked(off) {
            return None;
        }
        let size = size_fn();
        BlockSideTable::write_bit(&mut table.mark_bitmap, off, true);
        table.mark_lines(off, size);
        Some(size)
    }

    pub(crate) fn prepare_gc(&mut self) {
        (self.bump, self.overflow_bump) = (Bump::default(), Bump::default());
        self.recyclable_blocks.clear();
        for b in self.blocks.values_mut().filter(|b| !b.in_free_pool) {
            b.side.clear(false);
        }
    }

    pub(crate) fn collect_finalizers(&mut self, only_unmarked: bool, out: &mut Vec<CellPtr>) {
        for b in self.blocks.values_mut() {
            let (mem, marks) = (&b.mem, &b.side.mark_bitmap);
            b.side.finalizers.retain(|&off| {
                let keep = only_unmarked && BlockSideTable::test(marks, usize::from(off));
                if !keep {
                    out.push(mem.cell_at(usize::from(off)));
                }
                keep
            });
        }
    }

    pub(crate) fn sweep(&mut self, max_pooled: usize) {
        let (free, recycle) = (&mut self.free_blocks, &mut self.recyclable_blocks);
        self.blocks.retain(|&id, b| {
            if b.in_free_pool {
                return true;
            }
            b.side.alloc_bitmap = b.side.mark_bitmap;
            match b.side.line_marks.iter().filter(|&&m| m != 0).count() {
                0 if free.len() < max_pooled => {
                    b.side.clear(true);
                    (b.next_scan_line, b.in_free_pool) = (0, true);
                    free.push(id);
                }
                0 => return false,
                n if n < LINES_PER_BLOCK => {
                    b.next_scan_line = 0;
                    recycle.push(id);
                }
                _ => b.next_scan_line = LINES_PER_BLOCK,
            }
            true
        });
    }
}
