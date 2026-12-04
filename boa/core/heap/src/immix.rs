//! Immix-style block and line allocator for small and medium cells (`<= 8 KiB`).

#![forbid(unsafe_code)]

use core::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use boa_jit_abi::{Bump, CELL_ALIGN};

use crate::raw::{
    BITMAP_WORDS, BLOCK_MASK, BLOCK_SIZE, CellPtr, GlobalSlabPtr, LINE_SIZE, LINES_PER_BLOCK,
    RawRegion,
};

const LINE_FREE: u8 = 0;
const LINE_YOUNG: u8 = 1;
const LINE_OLD: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BlockAddr(pub(crate) usize);

impl BlockAddr {
    pub(crate) const fn from_addr(addr: usize) -> Self {
        Self(addr & BLOCK_MASK)
    }

    pub(crate) const fn base(self) -> usize {
        self.0
    }
}

/// Per-block GC metadata stored outside the 32 `KiB` cell block.
#[derive(Debug)]
pub struct BlockSideTable {
    mark_bitmap: [u64; BITMAP_WORDS],
    alloc_bitmap: [u64; BITMAP_WORDS],
    line_marks: [u8; LINES_PER_BLOCK],
    logged_bitmap: [Cell<u64>; BITMAP_WORDS],
    pinned_bitmap: Rc<[Cell<u64>; BITMAP_WORDS]>,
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
            line_marks: [LINE_FREE; LINES_PER_BLOCK],
            logged_bitmap: [const { Cell::new(0) }; BITMAP_WORDS],
            pinned_bitmap: Rc::new([const { Cell::new(0) }; BITMAP_WORDS]),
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

    fn mark_lines_young(&mut self, offset: usize, size: usize) {
        for mark in &mut self.line_marks[offset / LINE_SIZE..=(offset + size - 1) / LINE_SIZE] {
            if *mark == LINE_FREE {
                *mark = LINE_YOUNG;
            }
        }
    }

    fn mark_lines_old(&mut self, offset: usize, size: usize) {
        self.line_marks[offset / LINE_SIZE..=(offset + size - 1) / LINE_SIZE].fill(LINE_OLD);
    }

    pub(crate) fn clear_young_lines(&mut self) {
        for mark in &mut self.line_marks {
            if *mark == LINE_YOUNG {
                *mark = LINE_FREE;
            }
        }
    }

    pub(crate) fn record_alloc(&mut self, offset: usize, size: usize, has_finalize: bool) {
        debug_assert!(offset >= CELL_ALIGN);
        Self::write_bit(&mut self.alloc_bitmap, offset, true);
        self.mark_lines_young(offset, size);
        if has_finalize {
            self.finalizers
                .push(u16::try_from(offset).expect("u16 offset"));
        }
    }

    pub(crate) fn record_evacuated(&mut self, offset: usize, size: usize, has_finalize: bool) {
        debug_assert!(offset >= CELL_ALIGN);
        Self::write_bit(&mut self.alloc_bitmap, offset, true);
        Self::write_bit(&mut self.mark_bitmap, offset, true);
        self.mark_lines_old(offset, size);
        if has_finalize {
            self.finalizers
                .push(u16::try_from(offset).expect("u16 offset"));
        }
    }

    pub(crate) fn unmark(&mut self, offset: usize) {
        Self::write_bit(&mut self.mark_bitmap, offset, false);
    }

    pub(crate) fn finalizers(&self) -> &[u16] {
        &self.finalizers
    }

    pub(crate) fn has_any_marked(&self) -> bool {
        self.mark_bitmap.iter().any(|&w| w != 0)
    }

    pub(crate) fn count_young_lines(&self) -> usize {
        let mut count = 0usize;
        for &m in &self.line_marks {
            if m == LINE_YOUNG {
                count += 1;
            }
        }
        count
    }

    pub(crate) fn line_fragmentation(&self) -> (usize, usize) {
        let mut live_lines = 0usize;
        let mut holes = 0usize;
        let mut seen_live = false;
        let mut in_hole = false;
        for &mark in &self.line_marks {
            if mark != LINE_FREE {
                live_lines += 1;
                if in_hole {
                    holes += 1;
                    in_hole = false;
                }
                seen_live = true;
            } else if seen_live {
                in_hole = true;
            }
        }
        (live_lines, holes)
    }

    /// Returns `true` if the cell at `offset` is marked (old/sticky or marked in current GC).
    #[must_use]
    pub fn is_marked(&self, offset: usize) -> bool {
        Self::test(&self.mark_bitmap, offset)
    }

    /// Returns `true` if `offset` starts a currently allocated cell.
    #[must_use]
    pub fn is_allocated(&self, offset: usize) -> bool {
        Self::test(&self.alloc_bitmap, offset)
    }

    /// Returns the line mark byte for `line` (`0` = free, `1` = young-only, `2` = old live).
    #[must_use]
    pub fn line_mark(&self, line: usize) -> u8 {
        self.line_marks[line]
    }

    /// Returns `true` if the J2a write-barrier logged bit is set for `offset`.
    #[must_use]
    pub fn is_logged(&self, offset: usize) -> bool {
        let w = offset / CELL_ALIGN;
        (self.logged_bitmap[w / 64].get() & (1u64 << (w % 64))) != 0
    }

    /// Sets or clears the J2a write-barrier logged bit for `offset`.
    pub fn set_logged(&mut self, offset: usize, value: bool) {
        self.set_logged_cell(offset, value);
    }

    pub(crate) fn set_logged_cell(&self, offset: usize, value: bool) {
        let w = offset / CELL_ALIGN;
        let mask = 1u64 << (w % 64);
        let cell = &self.logged_bitmap[w / 64];
        let bits = cell.get();
        if value {
            cell.set(bits | mask);
        } else {
            cell.set(bits & !mask);
        }
    }

    pub(crate) fn try_log(&self, offset: usize) -> bool {
        let w = offset / CELL_ALIGN;
        let mask = 1u64 << (w % 64);
        let cell = &self.logged_bitmap[w / 64];
        let bits = cell.get();
        if (bits & mask) != 0 {
            return false;
        }
        cell.set(bits | mask);
        true
    }

    /// Returns `true` if the J2b pinned bit is set for `offset`.
    #[must_use]
    pub fn is_pinned(&self, offset: usize) -> bool {
        let w = offset / CELL_ALIGN;
        (self.pinned_bitmap[w / 64].get() & (1u64 << (w % 64))) != 0
    }

    /// Sets or clears the J2b pinned bit for `offset`.
    pub fn set_pinned(&mut self, offset: usize, value: bool) {
        self.set_pinned_cell(offset, value);
    }

    pub(crate) fn set_pinned_cell(&self, offset: usize, value: bool) {
        set_cell_bitmap_bit(&self.pinned_bitmap, offset, value);
    }

    pub(crate) fn pinned_bitmap_rc(&self) -> Rc<[Cell<u64>; BITMAP_WORDS]> {
        Rc::clone(&self.pinned_bitmap)
    }

    pub(crate) fn clear(&mut self, reset_all: bool) {
        (self.mark_bitmap, self.line_marks) = ([0; BITMAP_WORDS], [LINE_FREE; LINES_PER_BLOCK]);
        for word in &mut self.logged_bitmap {
            *word.get_mut() = 0;
        }
        if reset_all {
            self.alloc_bitmap = [0; BITMAP_WORDS];
            self.pinned_bitmap = Rc::new([const { Cell::new(0) }; BITMAP_WORDS]);
            self.finalizers.clear();
        }
    }

    pub(crate) fn iter_allocated_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        iter_bitmap_offsets(&self.alloc_bitmap)
    }

    pub(crate) fn iter_marked_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        iter_bitmap_offsets(&self.mark_bitmap)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.alloc_bitmap == [0; BITMAP_WORDS]
            && self.line_marks == [LINE_FREE; LINES_PER_BLOCK]
            && self.logged_bitmap.iter().all(|c| c.get() == 0)
            && self.pinned_bitmap.iter().all(|c| c.get() == 0)
            && self.finalizers.is_empty()
    }
}

pub(crate) fn set_cell_bitmap_bit(bitmap: &[Cell<u64>; BITMAP_WORDS], offset: usize, value: bool) {
    let w = offset / CELL_ALIGN;
    let mask = 1u64 << (w % 64);
    let cell = &bitmap[w / 64];
    let bits = cell.get();
    if value {
        cell.set(bits | mask);
    } else {
        cell.set(bits & !mask);
    }
}

fn iter_bitmap_offsets(bitmap: &[u64; BITMAP_WORDS]) -> impl Iterator<Item = usize> + '_ {
    bitmap.iter().enumerate().flat_map(|(w, &bits)| {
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

#[derive(Debug)]
pub(crate) struct ImmixBlock {
    pub(crate) mem: RawRegion,
    pub(crate) side: Box<BlockSideTable>,
    next_scan_line: usize,
    pub(crate) in_free_pool: bool,
    has_young: bool,
}

impl ImmixBlock {
    fn find_free_lines(&mut self, min_bytes: usize) -> Option<(usize, usize)> {
        let mut i = self.next_scan_line;
        while i < LINES_PER_BLOCK {
            if self.side.line_marks[i] != LINE_FREE {
                i += 1;
                continue;
            }
            let start = i;
            while i < LINES_PER_BLOCK && self.side.line_marks[i] == LINE_FREE {
                i += 1;
            }
            // Offset `0..CELL_ALIGN` in every Immix block holds the owning `GlobalSlabPtr`.
            let start_off = if start == 0 {
                CELL_ALIGN
            } else {
                start * LINE_SIZE
            };
            let end_off = i * LINE_SIZE;
            if end_off.saturating_sub(start_off) >= min_bytes {
                self.next_scan_line = i;
                return Some((start_off, end_off));
            }
        }
        self.next_scan_line = LINES_PER_BLOCK;
        None
    }

    fn classify_after_sweep(
        &mut self,
        id: BlockAddr,
        max_pooled: usize,
        free: &mut Vec<BlockAddr>,
        recycle: &mut Vec<BlockAddr>,
    ) -> bool {
        let used = self
            .side
            .line_marks
            .iter()
            .filter(|&&m| m != LINE_FREE)
            .count();
        match used {
            0 if free.len() < max_pooled => {
                self.side.clear(true);
                (self.next_scan_line, self.in_free_pool) = (0, true);
                free.push(id);
                true
            }
            0 => false,
            n if n < LINES_PER_BLOCK => {
                self.next_scan_line = 0;
                recycle.push(id);
                true
            }
            _ => {
                self.next_scan_line = LINES_PER_BLOCK;
                true
            }
        }
    }
    pub(crate) fn rebuild_lines_and_finalizers_from_marks(&mut self) {
        self.side.line_marks.fill(LINE_FREE);
        let kept_offsets: Vec<usize> = self.side.iter_marked_offsets().collect();
        for off in kept_offsets {
            let size = self.mem.cell_at(off).as_cell_ref().byte_size();
            self.side.mark_lines_old(off, size);
        }
        let marks = &self.side.mark_bitmap;
        self.side
            .finalizers
            .retain(|&off| BlockSideTable::test(marks, usize::from(off)));
    }
}

#[derive(Debug, Default)]
pub(crate) struct ImmixSpace {
    pub(crate) blocks: HashMap<BlockAddr, ImmixBlock>,
    pub(crate) bump: Bump,
    overflow_bump: Bump,
    recyclable_blocks: Vec<BlockAddr>,
    free_blocks: Vec<BlockAddr>,
    young_blocks: Vec<BlockAddr>,
}

impl ImmixSpace {
    pub(crate) fn take_free_block(&mut self, owner_slab: GlobalSlabPtr) -> BlockAddr {
        if let Some(id) = self.free_blocks.pop() {
            let blk = self.blocks.get_mut(&id).expect("pooled");
            blk.in_free_pool = false;
            debug_assert_eq!(blk.mem.read_slab_ptr(0), Some(owner_slab));
            return id;
        }
        let mut mem = RawRegion::new_aligned(BLOCK_SIZE, BLOCK_SIZE);
        mem.write_slab_ptr(0, owner_slab);
        let id = BlockAddr(mem.base_addr());
        let side = Box::default();
        let blk = ImmixBlock {
            mem,
            side,
            next_scan_line: 0,
            in_free_pool: false,
            has_young: false,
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

    fn reserve(&mut self, owner_slab: GlobalSlabPtr, size: usize) -> (BlockAddr, usize) {
        if let Some(hit) = Self::try_bump(&mut self.bump, size) {
            return hit;
        }
        if size > LINE_SIZE {
            if let Some(hit) = Self::try_bump(&mut self.overflow_bump, size) {
                return hit;
            }
            let id = self.take_free_block(owner_slab);
            self.blocks.get_mut(&id).expect("overflow").next_scan_line = LINES_PER_BLOCK;
            self.overflow_bump = Bump {
                cursor: id.0 + CELL_ALIGN + size,
                limit: id.0 + BLOCK_SIZE,
            };
            return (id, CELL_ALIGN);
        }
        let next = (self.bump.limit != 0)
            .then(|| BlockAddr((self.bump.limit - 1) & BLOCK_MASK))
            .and_then(|id| {
                self.blocks
                    .get_mut(&id)?
                    .find_free_lines(size)
                    .map(|w| (id, w))
            });
        let (id, (s, e)) = if let Some(found) = next {
            found
        } else {
            let mut found = None;
            while let Some(cand) = self.recyclable_blocks.pop() {
                if let Some(w) = self
                    .blocks
                    .get_mut(&cand)
                    .expect("recyclable block")
                    .find_free_lines(size)
                {
                    found = Some((cand, w));
                    break;
                }
            }
            found.unwrap_or_else(|| {
                let id = self.take_free_block(owner_slab);
                let w = self
                    .blocks
                    .get_mut(&id)
                    .expect("next")
                    .find_free_lines(size)
                    .expect("free");
                (id, w)
            })
        };
        self.bump = Bump {
            cursor: id.0 + s + size,
            limit: id.0 + e,
        };
        (id, s)
    }

    pub(crate) fn alloc_with(
        &mut self,
        owner_slab: GlobalSlabPtr,
        has_finalize: bool,
        aligned_bytes: usize,
        write: impl FnOnce(&mut RawRegion, usize) -> CellPtr,
    ) -> CellPtr {
        let (id, off) = self.reserve(owner_slab, aligned_bytes);
        let b = self.blocks.get_mut(&id).expect("reserved");
        let ptr = write(&mut b.mem, off);
        b.side.record_alloc(off, aligned_bytes, has_finalize);
        if !b.has_young {
            b.has_young = true;
            self.young_blocks.push(id);
        }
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

    pub(crate) fn clear_logged_at(&self, addr: usize) {
        if let Some((table, off)) = self.side_at(addr) {
            table.set_logged_cell(off, false);
        }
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
        table.mark_lines_old(off, size);
        Some(size)
    }

    pub(crate) fn prepare_gc(&mut self) {
        (self.bump, self.overflow_bump) = (Bump::default(), Bump::default());
        self.recyclable_blocks.clear();
        self.young_blocks.clear();
        for b in self.blocks.values_mut().filter(|b| !b.in_free_pool) {
            b.has_young = false;
            b.side.clear(false);
        }
    }

    pub(crate) fn prepare_minor_gc(&mut self) {
        (self.bump, self.overflow_bump) = (Bump::default(), Bump::default());
    }

    pub(crate) fn collect_finalizers(&mut self, only_unmarked: bool, out: &mut Vec<CellPtr>) {
        for b in self.blocks.values_mut() {
            collect_block_finalizers(b, only_unmarked, out);
        }
    }

    pub(crate) fn collect_finalizers_minor(&mut self, out: &mut Vec<CellPtr>) {
        for &id in &self.young_blocks {
            if let Some(b) = self.blocks.get_mut(&id) {
                collect_block_finalizers(b, true, out);
            }
        }
    }

    pub(crate) fn young_blocks(&self) -> &[BlockAddr] {
        &self.young_blocks
    }

    pub(crate) fn finish_evac_blocks_minor(&mut self, evac_blocks: &[BlockAddr]) {
        for &id in evac_blocks {
            if let Some(b) = self.blocks.get_mut(&id) {
                let used = b
                    .side
                    .line_marks
                    .iter()
                    .filter(|&&m| m != LINE_FREE)
                    .count();
                if used < LINES_PER_BLOCK {
                    b.next_scan_line = 0;
                    self.recyclable_blocks.push(id);
                } else {
                    b.next_scan_line = LINES_PER_BLOCK;
                }
            }
        }
    }

    pub(crate) fn sweep(&mut self, max_pooled: usize) {
        let (free, recycle) = (&mut self.free_blocks, &mut self.recyclable_blocks);
        self.blocks.retain(|&id, b| {
            if b.in_free_pool {
                return true;
            }
            b.side.alloc_bitmap = b.side.mark_bitmap;
            b.classify_after_sweep(id, max_pooled, free, recycle)
        });
    }

    pub(crate) fn sweep_minor(&mut self, max_pooled: usize) {
        let young = core::mem::take(&mut self.young_blocks);
        for id in young {
            let keep = {
                let b = self.blocks.get_mut(&id).expect("young block exists");
                b.has_young = false;
                b.side.alloc_bitmap = b.side.mark_bitmap;
                b.side.clear_young_lines();
                b.classify_after_sweep(
                    id,
                    max_pooled,
                    &mut self.free_blocks,
                    &mut self.recyclable_blocks,
                )
            };
            if !keep {
                self.blocks.remove(&id);
            }
        }
    }
}

fn collect_block_finalizers(b: &mut ImmixBlock, only_unmarked: bool, out: &mut Vec<CellPtr>) {
    let (mem, marks) = (&b.mem, &b.side.mark_bitmap);
    b.side.finalizers.retain(|&off| {
        let keep = only_unmarked && BlockSideTable::test(marks, usize::from(off));
        if !keep {
            out.push(mem.cell_at(usize::from(off)));
        }
        keep
    });
}
