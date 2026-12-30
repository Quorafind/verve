//! Immix-style block and line allocator for small and medium cells (`<= 8 KiB`).

#![forbid(unsafe_code)]

use core::cell::{Cell, Ref, RefCell};
use core::hash::{BuildHasher, Hasher};
use core::marker::PhantomPinned;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Fast multiplicative hasher for 32 `KiB`-aligned internal [`BlockAddr`] keys.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BlockAddrBuildHasher;

pub(crate) struct BlockAddrHasher(u64);

impl Hasher for BlockAddrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = ((i as u64) >> 15).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl BuildHasher for BlockAddrBuildHasher {
    type Hasher = BlockAddrHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        BlockAddrHasher(0)
    }
}

pub(crate) type BlockMap<V> = HashMap<BlockAddr, V, BlockAddrBuildHasher>;
pub(crate) type BlockSet = HashSet<BlockAddr, BlockAddrBuildHasher>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImmixMarkResult {
    MarkedNew(usize),
    AlreadyMarked,
    NotInImmix,
}

use boa_jit_abi::{
    Bump, CELL_ALIGN, HEAP_SHAPE_BIT, IMMIX_BITMAP_WORDS, IMMIX_BLOCK_MASK, IMMIX_BLOCK_SIZE,
    IMMIX_LOGGED_BITMAP_OFFSET, IMMIX_MARK_BITMAP_OFFSET, IMMIX_SIDE_TABLE_PTR_OFFSET,
};

use crate::raw::{
    BITMAP_WORDS, BLOCK_MASK, BLOCK_SIZE, CellPtr, GlobalSlabPtr, IMMIX_HEADER_BYTES,
    ImmixBlockPool, LINE_SIZE, LINES_PER_BLOCK, RawRegion, SizeRule,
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
///
/// Marked `#[repr(C)]` and `!Unpin` and mutated strictly through interior mutability (`Cell` /
/// `RefCell`) so the block header's offset-8 `*const BlockSideTable` pointer stays valid across
/// `HashMap` moves and GC/allocation updates, and compiled T2 write barriers can read
/// `mark_bitmap` / `logged_bitmap` directly at fixed ABI offsets.
#[repr(C)]
#[derive(Debug)]
pub struct BlockSideTable {
    mark_bitmap: [Cell<u64>; BITMAP_WORDS],
    logged_bitmap: [Cell<u64>; BITMAP_WORDS],
    alloc_bitmap: [Cell<u64>; BITMAP_WORDS],
    line_marks: [Cell<u8>; LINES_PER_BLOCK],
    finalizer_bitmap: [Cell<u64>; BITMAP_WORDS],
    pinned_bitmap: RefCell<Option<Rc<[Cell<u64>; BITMAP_WORDS]>>>,
    finalizers: RefCell<Vec<u16>>,
    // 与旧代行标记同步。迁移源在 unmark 后统一重建，期间不读取此值。
    marked_bytes: Cell<usize>,
    _pinned: PhantomPinned,
}

const _: () = {
    assert!(BLOCK_SIZE == IMMIX_BLOCK_SIZE);
    assert!(BLOCK_MASK == IMMIX_BLOCK_MASK);
    assert!(BITMAP_WORDS == IMMIX_BITMAP_WORDS);
    assert!(IMMIX_HEADER_BYTES == 2 * IMMIX_SIDE_TABLE_PTR_OFFSET);
    assert!(core::mem::offset_of!(BlockSideTable, mark_bitmap) == IMMIX_MARK_BITMAP_OFFSET);
    assert!(core::mem::offset_of!(BlockSideTable, logged_bitmap) == IMMIX_LOGGED_BITMAP_OFFSET);
};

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
            mark_bitmap: [const { Cell::new(0) }; BITMAP_WORDS],
            alloc_bitmap: [const { Cell::new(0) }; BITMAP_WORDS],
            line_marks: [const { Cell::new(LINE_FREE) }; LINES_PER_BLOCK],
            logged_bitmap: [const { Cell::new(0) }; BITMAP_WORDS],
            finalizer_bitmap: [const { Cell::new(0) }; BITMAP_WORDS],
            pinned_bitmap: RefCell::new(None),
            finalizers: RefCell::new(Vec::new()),
            marked_bytes: Cell::new(0),
            _pinned: PhantomPinned,
        }
    }

    #[inline]
    fn test(bitmap: &[Cell<u64>; BITMAP_WORDS], offset: usize) -> bool {
        let w = offset / CELL_ALIGN;
        (bitmap[w / 64].get() & (1u64 << (w % 64))) != 0
    }

    fn mark_lines_young(&self, offset: usize, size: usize) {
        for mark in &self.line_marks[offset / LINE_SIZE..=(offset + size - 1) / LINE_SIZE] {
            if mark.get() == LINE_FREE {
                mark.set(LINE_YOUNG);
            }
        }
    }

    pub(crate) fn marked_bytes(&self) -> usize {
        self.marked_bytes.get()
    }

    fn mark_lines_old(&self, offset: usize, size: usize) {
        self.marked_bytes.set(self.marked_bytes.get() + size);
        debug_assert!(self.marked_bytes.get() <= BLOCK_SIZE - IMMIX_HEADER_BYTES);
        for mark in &self.line_marks[offset / LINE_SIZE..=(offset + size - 1) / LINE_SIZE] {
            mark.set(LINE_OLD);
        }
    }

    pub(crate) fn clear_young_lines(&self) {
        for mark in &self.line_marks {
            if mark.get() == LINE_YOUNG {
                mark.set(LINE_FREE);
            }
        }
    }

    #[inline]
    pub(crate) fn has_finalizer(&self, offset: usize) -> bool {
        Self::test(&self.finalizer_bitmap, offset)
    }

    /// Idempotently registers `offset` in this block's finalizer list.
    #[inline]
    pub(crate) fn register_finalizer(&self, offset: usize) {
        debug_assert!(offset >= IMMIX_HEADER_BYTES);
        let w = offset / CELL_ALIGN;
        let mask = 1u64 << (w % 64);
        let cell = &self.finalizer_bitmap[w / 64];
        let bits = cell.get();
        if (bits & mask) == 0 {
            cell.set(bits | mask);
            self.finalizers
                .borrow_mut()
                .push(u16::try_from(offset).expect("u16 offset"));
        }
    }

    pub(crate) fn record_alloc(&self, offset: usize, size: usize, has_finalize: bool) {
        debug_assert!(offset >= IMMIX_HEADER_BYTES);
        set_cell_bitmap_bit(&self.alloc_bitmap, offset, true);
        self.mark_lines_young(offset, size);
        if has_finalize {
            self.register_finalizer(offset);
        }
    }

    pub(crate) fn record_evacuated(&self, offset: usize, size: usize, has_finalize: bool) {
        debug_assert!(offset >= IMMIX_HEADER_BYTES);
        set_cell_bitmap_bit(&self.alloc_bitmap, offset, true);
        set_cell_bitmap_bit(&self.mark_bitmap, offset, true);
        self.mark_lines_old(offset, size);
        if has_finalize {
            self.register_finalizer(offset);
        }
    }

    pub(crate) fn unmark(&self, offset: usize) {
        set_cell_bitmap_bit(&self.mark_bitmap, offset, false);
    }

    pub(crate) fn finalizers(&self) -> Ref<'_, [u16]> {
        Ref::map(self.finalizers.borrow(), Vec::as_slice)
    }

    pub(crate) fn has_any_marked(&self) -> bool {
        self.mark_bitmap.iter().any(|w| w.get() != 0)
    }

    pub(crate) fn count_young_lines(&self) -> usize {
        self.line_marks
            .iter()
            .filter(|m| m.get() == LINE_YOUNG)
            .count()
    }

    pub(crate) fn line_fragmentation(&self) -> (usize, usize) {
        let mut live_lines = 0usize;
        let mut holes = 0usize;
        let mut seen_live = false;
        let mut in_hole = false;
        for mark in &self.line_marks {
            if mark.get() != LINE_FREE {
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
    #[inline]
    #[must_use]
    pub fn is_marked(&self, offset: usize) -> bool {
        Self::test(&self.mark_bitmap, offset)
    }

    /// Returns `true` if `offset` starts a currently allocated cell.
    #[inline]
    #[must_use]
    pub fn is_allocated(&self, offset: usize) -> bool {
        Self::test(&self.alloc_bitmap, offset)
    }

    /// Returns the line mark byte for `line` (`0` = free, `1` = young-only, `2` = old live).
    #[inline]
    #[must_use]
    pub fn line_mark(&self, line: usize) -> u8 {
        self.line_marks[line].get()
    }

    /// Returns `true` if the J2a write-barrier logged bit is set for `offset`.
    #[inline]
    #[must_use]
    pub fn is_logged(&self, offset: usize) -> bool {
        Self::test(&self.logged_bitmap, offset)
    }

    /// Sets or clears the J2a write-barrier logged bit for `offset`.
    pub fn set_logged(&mut self, offset: usize, value: bool) {
        self.set_logged_cell(offset, value);
    }

    pub(crate) fn set_logged_cell(&self, offset: usize, value: bool) {
        set_cell_bitmap_bit(&self.logged_bitmap, offset, value);
    }

    #[inline]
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
        self.pinned_bitmap
            .borrow()
            .as_ref()
            .is_some_and(|bm| Self::test(bm, offset))
    }

    /// Sets or clears the J2b pinned bit for `offset`.
    pub fn set_pinned(&mut self, offset: usize, value: bool) {
        self.set_pinned_cell(offset, value);
    }

    pub(crate) fn set_pinned_cell(&self, offset: usize, value: bool) {
        if value {
            let mut slot = self.pinned_bitmap.borrow_mut();
            let bm = slot.get_or_insert_with(|| Rc::new([const { Cell::new(0) }; BITMAP_WORDS]));
            set_cell_bitmap_bit(bm, offset, true);
        } else if let Some(bm) = self.pinned_bitmap.borrow().as_ref() {
            set_cell_bitmap_bit(bm, offset, false);
        }
    }

    pub(crate) fn pinned_bitmap_rc(&self) -> Rc<[Cell<u64>; BITMAP_WORDS]> {
        let mut slot = self.pinned_bitmap.borrow_mut();
        Rc::clone(slot.get_or_insert_with(|| Rc::new([const { Cell::new(0) }; BITMAP_WORDS])))
    }

    pub(crate) fn copy_marks_to_alloc(&self) {
        for (dst, src) in self.alloc_bitmap.iter().zip(&self.mark_bitmap) {
            dst.set(src.get());
        }
    }

    pub(crate) fn clear(&self, reset_all: bool) {
        self.marked_bytes.set(0);
        for word in &self.mark_bitmap {
            word.set(0);
        }
        for line in &self.line_marks {
            line.set(LINE_FREE);
        }
        for word in &self.logged_bitmap {
            word.set(0);
        }
        if reset_all {
            for word in &self.alloc_bitmap {
                word.set(0);
            }
            for word in &self.finalizer_bitmap {
                word.set(0);
            }
            if self.pinned_bitmap.borrow().is_some() {
                *self.pinned_bitmap.borrow_mut() = None;
            }
            self.finalizers.borrow_mut().clear();
        }
    }

    /// Fast reset for a young block with zero marked cells (`!has_any_marked()`), skipping
    /// redundant `mark_bitmap` / `finalizer_bitmap` zeroing when already clean.
    pub(crate) fn clear_dead_young(&self) {
        debug_assert!(!self.has_any_marked());
        self.marked_bytes.set(0);
        for word in &self.alloc_bitmap {
            word.set(0);
        }
        for line in &self.line_marks {
            line.set(LINE_FREE);
        }
        for word in &self.logged_bitmap {
            if word.get() != 0 {
                word.set(0);
            }
        }
        if self.finalizers.borrow().is_empty() {
            debug_assert!(self.finalizer_bitmap.iter().all(|w| w.get() == 0));
        } else {
            for word in &self.finalizer_bitmap {
                word.set(0);
            }
            self.finalizers.borrow_mut().clear();
        }
        if self.pinned_bitmap.borrow().is_some() {
            *self.pinned_bitmap.borrow_mut() = None;
        }
    }

    pub(crate) fn iter_allocated_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        iter_bitmap_offsets(&self.alloc_bitmap)
    }

    pub(crate) fn iter_marked_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        iter_bitmap_offsets(&self.mark_bitmap)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.alloc_bitmap.iter().all(|c| c.get() == 0)
            && self.line_marks.iter().all(|c| c.get() == LINE_FREE)
            && self.logged_bitmap.iter().all(|c| c.get() == 0)
            && self
                .pinned_bitmap
                .borrow()
                .as_ref()
                .is_none_or(|bm| bm.iter().all(|c| c.get() == 0))
            && self.finalizers.borrow().is_empty()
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

fn iter_bitmap_offsets(bitmap: &[Cell<u64>; BITMAP_WORDS]) -> impl Iterator<Item = usize> + '_ {
    bitmap.iter().enumerate().flat_map(|(w, cell)| {
        let mut rem = cell.get();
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
            if self.side.line_marks[i].get() != LINE_FREE {
                i += 1;
                continue;
            }
            let start = i;
            while i < LINES_PER_BLOCK && self.side.line_marks[i].get() == LINE_FREE {
                i += 1;
            }
            // Offset `0..IMMIX_HEADER_BYTES` holds the owning `GlobalSlabPtr` and `*const BlockSideTable`.
            let start_off = if start == 0 {
                IMMIX_HEADER_BYTES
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
            .filter(|m| m.get() != LINE_FREE)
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
    pub(crate) fn rebuild_lines_and_finalizers_from_marks(&self) {
        self.side.marked_bytes.set(0);
        for mark in &self.side.line_marks {
            mark.set(LINE_FREE);
        }
        let kept_offsets: Vec<usize> = self.side.iter_marked_offsets().collect();
        for off in kept_offsets {
            let size = self.mem.cell_at(off).as_cell_ref().byte_size();
            self.side.mark_lines_old(off, size);
        }
        let marks = &self.side.mark_bitmap;
        let fin_bits = &self.side.finalizer_bitmap;
        self.side.finalizers.borrow_mut().retain(|&off| {
            let keep = BlockSideTable::test(marks, usize::from(off));
            if !keep {
                set_cell_bitmap_bit(fin_bits, usize::from(off), false);
            }
            keep
        });
    }
}

#[derive(Debug, Default)]
pub(crate) struct ImmixSpace {
    pub(crate) blocks: BlockMap<ImmixBlock>,
    pub(crate) bump: Bump,
    overflow_bump: Bump,
    recyclable_blocks: Vec<BlockAddr>,
    free_blocks: Vec<BlockAddr>,
    young_blocks: Vec<BlockAddr>,
    pool: ImmixBlockPool,
}

impl ImmixSpace {
    pub(crate) fn take_free_block(&mut self, owner_slab: GlobalSlabPtr) -> BlockAddr {
        if let Some(id) = self.free_blocks.pop() {
            let blk = self.blocks.get_mut(&id).expect("pooled");
            blk.in_free_pool = false;
            debug_assert_eq!(blk.mem.read_slab_ptr(0), Some(owner_slab));
            debug_assert_eq!(
                blk.mem.read_side_table_ptr(CELL_ALIGN),
                Some(core::ptr::from_ref(&*blk.side))
            );
            return id;
        }
        let mut mem = self.pool.alloc_block();
        let side: Box<BlockSideTable> = Box::default();
        mem.write_slab_ptr(0, owner_slab);
        mem.write_side_table_ptr(CELL_ALIGN, core::ptr::from_ref(&*side));
        let id = BlockAddr(mem.base_addr());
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
                cursor: id.0 + IMMIX_HEADER_BYTES + size,
                limit: id.0 + BLOCK_SIZE,
            };
            return (id, IMMIX_HEADER_BYTES);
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

    pub(crate) fn commit_jit_bump(&mut self, start: usize, end: usize) {
        if end <= start {
            return;
        }
        assert!(
            start == self.bump.cursor && end <= self.bump.limit,
            "JIT bump range [{start:#x}, {end:#x}) outside active window [{:#x}, {:#x})",
            self.bump.cursor,
            self.bump.limit,
        );
        let base = start & BLOCK_MASK;
        assert_eq!(
            base,
            (end - 1) & BLOCK_MASK,
            "JIT bump crossed block boundary"
        );
        let id = BlockAddr(base);
        let b = self.blocks.get_mut(&id).expect("active immix block");
        let alloc_bitmap = &b.side.alloc_bitmap;
        let mut addr = start;
        // 4-entry header-word -> byte_size cache for fixed-size & heap-shaped cells (`ObjectCell`
        // sizes are uniquely determined by their `ShapeCell` header word), plus word-coalesced
        // `alloc_bitmap` writes to cut per-object metadata traffic during TLAB flush.
        let (mut c0_hdr, mut c0_sz) = (0usize, 0usize);
        let (mut c1_hdr, mut c1_sz) = (0usize, 0usize);
        let (mut c2_hdr, mut c2_sz) = (0usize, 0usize);
        let (mut c3_hdr, mut c3_sz) = (0usize, 0usize);
        let mut cur_word_idx = usize::MAX;
        let mut cur_word_mask = 0u64;
        while addr < end {
            let cell = CellPtr::from_addr(addr).expect("aligned JIT cell");
            let hdr = cell.read_header_word();
            let size = if hdr == c0_hdr {
                debug_assert_eq!(c0_sz, cell.as_cell_ref().byte_size());
                c0_sz
            } else if hdr == c1_hdr {
                debug_assert_eq!(c1_sz, cell.as_cell_ref().byte_size());
                c1_sz
            } else if hdr == c2_hdr {
                debug_assert_eq!(c2_sz, cell.as_cell_ref().byte_size());
                c2_sz
            } else if hdr == c3_hdr {
                debug_assert_eq!(c3_sz, cell.as_cell_ref().byte_size());
                c3_sz
            } else {
                let cell_ref = cell.as_cell_ref();
                let sz = cell_ref.byte_size();
                let cacheable = (hdr & HEAP_SHAPE_BIT) != 0
                    || matches!(cell_ref.kind().size, SizeRule::Fixed(_));
                if cacheable {
                    (c3_hdr, c3_sz) = (c2_hdr, c2_sz);
                    (c2_hdr, c2_sz) = (c1_hdr, c1_sz);
                    (c1_hdr, c1_sz) = (c0_hdr, c0_sz);
                    (c0_hdr, c0_sz) = (hdr, sz);
                }
                sz
            };
            assert!(
                size >= CELL_ALIGN && size.is_multiple_of(CELL_ALIGN) && addr + size <= end,
                "invalid JIT cell size {size} at {addr:#x} (end {end:#x})",
            );
            // JIT inline TLAB allocations carry no external RC leaves on creation; any subsequent
            // RC store lazily registers the cell via `register_cell_finalizer`.
            let w = (addr - base) / CELL_ALIGN;
            let wi = w / 64;
            let bit = 1u64 << (w % 64);
            if wi == cur_word_idx {
                cur_word_mask |= bit;
            } else {
                if cur_word_idx != usize::MAX {
                    let slot = &alloc_bitmap[cur_word_idx];
                    slot.set(slot.get() | cur_word_mask);
                }
                cur_word_idx = wi;
                cur_word_mask = bit;
            }
            addr += size;
        }
        if cur_word_idx != usize::MAX {
            let slot = &alloc_bitmap[cur_word_idx];
            slot.set(slot.get() | cur_word_mask);
        }
        b.side.mark_lines_young(start - base, end - start);
        if !b.has_young {
            b.has_young = true;
            self.young_blocks.push(id);
        }
        self.bump.cursor = end;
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

    pub(crate) fn mark_with_size_status(
        &self,
        addr: usize,
        size_fn: impl FnOnce() -> usize,
    ) -> ImmixMarkResult {
        if !addr.is_multiple_of(CELL_ALIGN) {
            return ImmixMarkResult::NotInImmix;
        }
        let base = addr & BLOCK_MASK;
        let Some(block) = self.blocks.get(&BlockAddr(base)) else {
            return ImmixMarkResult::NotInImmix;
        };
        let table = &*block.side;
        let off = addr - base;
        if !table.is_allocated(off) {
            return ImmixMarkResult::NotInImmix;
        }
        if table.is_marked(off) {
            return ImmixMarkResult::AlreadyMarked;
        }
        let size = size_fn();
        set_cell_bitmap_bit(&table.mark_bitmap, off, true);
        table.mark_lines_old(off, size);
        ImmixMarkResult::MarkedNew(size)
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
                    .filter(|m| m.get() != LINE_FREE)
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
            b.side.copy_marks_to_alloc();
            b.classify_after_sweep(id, max_pooled, free, recycle)
        });
    }

    /// Drops excess completely empty blocks from the free pool back to the allocator.
    pub(crate) fn trim_free_pool(&mut self, max_pooled: usize) {
        // 已在预算内时保留索引容量，显式清空仍归还整个分配。
        if max_pooled != 0 && self.free_blocks.len() <= max_pooled {
            return;
        }
        while self.free_blocks.len() > max_pooled {
            if let Some(id) = self.free_blocks.pop() {
                self.blocks.remove(&id);
            }
        }
        self.free_blocks.shrink_to_fit();
    }

    pub(crate) fn sweep_minor(&mut self, max_pooled: usize) {
        let young = core::mem::take(&mut self.young_blocks);
        for id in young {
            let keep = {
                let b = self.blocks.get_mut(&id).expect("young block exists");
                b.has_young = false;
                if b.side.has_any_marked() {
                    b.side.copy_marks_to_alloc();
                    b.side.clear_young_lines();
                    b.classify_after_sweep(
                        id,
                        max_pooled,
                        &mut self.free_blocks,
                        &mut self.recyclable_blocks,
                    )
                } else if self.free_blocks.len() < max_pooled {
                    b.side.clear_dead_young();
                    (b.next_scan_line, b.in_free_pool) = (0, true);
                    self.free_blocks.push(id);
                    true
                } else {
                    false
                }
            };
            if !keep {
                self.blocks.remove(&id);
            }
        }
    }
}

fn collect_block_finalizers(b: &ImmixBlock, only_unmarked: bool, out: &mut Vec<CellPtr>) {
    let (mem, marks, fin_bits) = (&b.mem, &b.side.mark_bitmap, &b.side.finalizer_bitmap);
    b.side.finalizers.borrow_mut().retain(|&off| {
        let keep = only_unmarked && BlockSideTable::test(marks, usize::from(off));
        if !keep {
            set_cell_bitmap_bit(fin_bits, usize::from(off), false);
            out.push(mem.cell_at(usize::from(off)));
        }
        keep
    });
}

#[test]
fn pool_budget_preserves_spare_indices_until_explicit_clear() {
    let mut space = ImmixSpace::default();
    space.free_blocks.reserve(32);
    let capacity = space.free_blocks.capacity();
    space.trim_free_pool(4);
    assert_eq!(space.free_blocks.capacity(), capacity);
    space.trim_free_pool(0);
    assert_eq!(space.free_blocks.capacity(), 0);
}
