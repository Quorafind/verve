//! OS-backed 32 `KiB`-aligned chunk pool for [`crate::immix::ImmixSpace`] blocks.
//!
//! Requesting individual `(32 KiB, align = 32 KiB)` allocations from general-purpose allocators
//! such as `mimalloc` falls out of normal 64 `KiB` page bins into large over-aligned spans and
//! inflates private committed memory by >4x. Managing 1 `MiB` (32-block) OS-aligned chunks
//! directly keeps committed memory strictly proportional to live Immix blocks (`1.0x`) and
//! decommits / releases freed blocks back to the operating system immediately.

use core::cell::Cell;
use core::ptr::NonNull;
use std::rc::{Rc, Weak};

use super::BLOCK_SIZE;

/// Number of 32 `KiB` Immix blocks carved from one OS virtual-memory chunk (32 × 32 `KiB` = 1 `MiB`).
const SLOTS_PER_CHUNK: usize = 32;
const CHUNK_BYTES: usize = SLOTS_PER_CHUNK * BLOCK_SIZE;

#[cfg(windows)]
mod os {
    use core::ffi::c_void;
    use core::ptr::{self, NonNull};

    use super::{BLOCK_SIZE, CHUNK_BYTES};

    const MEM_COMMIT: u32 = 0x0000_1000;
    const MEM_RESERVE: u32 = 0x0000_2000;
    const MEM_DECOMMIT: u32 = 0x0000_4000;
    const MEM_RELEASE: u32 = 0x0000_8000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READWRITE: u32 = 0x04;

    unsafe extern "system" {
        fn VirtualAlloc(
            lp_address: *mut c_void,
            dw_size: usize,
            fl_allocation_type: u32,
            fl_protect: u32,
        ) -> *mut c_void;
        fn VirtualFree(lp_address: *mut c_void, dw_size: usize, dw_free_type: u32) -> i32;
    }

    pub(super) fn reserve_chunk() -> NonNull<u8> {
        // SAFETY: Reserving an anonymous `PAGE_NOACCESS` region of `CHUNK_BYTES` has no memory
        // preconditions; Windows guarantees 64 `KiB` allocation granularity (multiple of 32 `KiB`).
        let raw = unsafe { VirtualAlloc(ptr::null_mut(), CHUNK_BYTES, MEM_RESERVE, PAGE_NOACCESS) };
        let base = NonNull::new(raw.cast::<u8>()).expect("VirtualAlloc(MEM_RESERVE) failed");
        assert!(
            (base.as_ptr() as usize).is_multiple_of(BLOCK_SIZE),
            "VirtualAlloc base must be 32 KiB aligned"
        );
        base
    }

    pub(super) fn commit_slot(slot_ptr: NonNull<u8>, _reused: bool) {
        // SAFETY: `slot_ptr..slot_ptr + BLOCK_SIZE` lies within a reserved chunk belonging to this
        // `ImmixChunk`; `MEM_COMMIT` on decommitted/reserved pages returns OS-zeroed RW pages.
        let ok = unsafe {
            VirtualAlloc(
                slot_ptr.as_ptr().cast::<c_void>(),
                BLOCK_SIZE,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        assert!(!ok.is_null(), "VirtualAlloc(MEM_COMMIT) failed");
    }

    pub(super) fn decommit_slot(slot_ptr: NonNull<u8>) {
        // SAFETY: `slot_ptr..slot_ptr + BLOCK_SIZE` is an exclusively owned committed slot;
        // `MEM_DECOMMIT` immediately returns physical and commit-charge pages to Windows.
        let _ =
            unsafe { VirtualFree(slot_ptr.as_ptr().cast::<c_void>(), BLOCK_SIZE, MEM_DECOMMIT) };
    }

    pub(super) fn release_chunk(base: NonNull<u8>) {
        // SAFETY: `base` was returned by `VirtualAlloc(MEM_RESERVE)` and `dw_size == 0` with
        // `MEM_RELEASE` unmaps the entire chunk once no live slots remain.
        let _ = unsafe { VirtualFree(base.as_ptr().cast::<c_void>(), 0, MEM_RELEASE) };
    }
}

#[cfg(unix)]
mod os {
    use core::ffi::c_void;
    use core::ptr::{self, NonNull};

    use super::{BLOCK_SIZE, CHUNK_BYTES};

    const PROT_READ: i32 = 0x1;
    const PROT_WRITE: i32 = 0x2;
    const MAP_PRIVATE: i32 = 0x02;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    const MAP_ANON: i32 = 0x1000;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    const MAP_ANON: i32 = 0x20;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
    const MADV_DONTNEED: i32 = 4;

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: isize,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> i32;
        fn madvise(addr: *mut c_void, length: usize, advice: i32) -> i32;
    }

    pub(super) fn reserve_chunk() -> NonNull<u8> {
        let over = CHUNK_BYTES + BLOCK_SIZE;
        // SAFETY: Anonymous private RW mapping of `over` bytes; trimmed below to exact 32 `KiB` alignment.
        let raw = unsafe {
            mmap(
                ptr::null_mut(),
                over,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            )
        };
        assert!(raw != MAP_FAILED, "mmap failed for ImmixChunk");
        let raw_addr = raw as usize;
        let aligned_addr = (raw_addr + BLOCK_SIZE - 1) & !(BLOCK_SIZE - 1);
        let prefix = aligned_addr - raw_addr;
        if prefix > 0 {
            // SAFETY: Unmaps the leading unaligned page-multiple slice exclusively owned by `raw`.
            let _ = unsafe { munmap(raw, prefix) };
        }
        let suffix_addr = aligned_addr + CHUNK_BYTES;
        let suffix = (raw_addr + over) - suffix_addr;
        if suffix > 0 {
            // SAFETY: Unmaps the trailing excess page-multiple slice exclusively owned by `raw`.
            let _ = unsafe { munmap(suffix_addr as *mut c_void, suffix) };
        }
        NonNull::new(aligned_addr as *mut u8).expect("aligned mmap base is non-null")
    }

    pub(super) fn commit_slot(slot_ptr: NonNull<u8>, reused: bool) {
        if reused {
            // SAFETY: `slot_ptr..slot_ptr + BLOCK_SIZE` is an exclusively owned RW slot inside this
            // chunk; zeroing guarantees fresh Immix blocks start clean even when `MADV_DONTNEED`
            // does not zero pages (e.g. macOS).
            unsafe {
                slot_ptr.as_ptr().write_bytes(0, BLOCK_SIZE);
            }
        }
    }

    pub(super) fn decommit_slot(slot_ptr: NonNull<u8>) {
        // SAFETY: `slot_ptr..slot_ptr + BLOCK_SIZE` is an exclusively owned page-aligned slot;
        // advising `MADV_DONTNEED` lets the OS reclaim backing physical pages immediately.
        let _ = unsafe {
            madvise(
                slot_ptr.as_ptr().cast::<c_void>(),
                BLOCK_SIZE,
                MADV_DONTNEED,
            )
        };
    }

    pub(super) fn release_chunk(base: NonNull<u8>) {
        // SAFETY: `base..base + CHUNK_BYTES` is the exact trimmed mapping created in `reserve_chunk`.
        let _ = unsafe { munmap(base.as_ptr().cast::<c_void>(), CHUNK_BYTES) };
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    use core::alloc::Layout;
    use core::ptr::NonNull;
    use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error};

    use super::{BLOCK_SIZE, CHUNK_BYTES};

    pub(super) fn reserve_chunk() -> NonNull<u8> {
        let layout = Layout::from_size_align(CHUNK_BYTES, BLOCK_SIZE).expect("valid chunk layout");
        // SAFETY: `CHUNK_BYTES` and `BLOCK_SIZE` are valid non-zero power-of-two layout values.
        let raw = unsafe { alloc_zeroed(layout) };
        NonNull::new(raw).unwrap_or_else(|| handle_alloc_error(layout))
    }

    pub(super) fn commit_slot(slot_ptr: NonNull<u8>, reused: bool) {
        if reused {
            // SAFETY: `slot_ptr..slot_ptr + BLOCK_SIZE` is an exclusively owned RW slot.
            unsafe {
                slot_ptr.as_ptr().write_bytes(0, BLOCK_SIZE);
            }
        }
    }

    pub(super) fn decommit_slot(_slot_ptr: NonNull<u8>) {}

    pub(super) fn release_chunk(base: NonNull<u8>) {
        let layout = Layout::from_size_align(CHUNK_BYTES, BLOCK_SIZE).expect("valid chunk layout");
        // SAFETY: `base` was allocated with `layout` in `reserve_chunk`.
        unsafe { dealloc(base.as_ptr(), layout) };
    }
}

#[derive(Debug)]
pub(super) struct ImmixChunk {
    base: NonNull<u8>,
    /// Bit `i == 1` indicates slot `i` (`base + i * BLOCK_SIZE`) is currently free.
    free_mask: Cell<u32>,
    /// Bit `i == 1` indicates slot `i` was previously used and must be zeroed on Unix reuse.
    dirty_mask: Cell<u32>,
}

impl ImmixChunk {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            base: os::reserve_chunk(),
            free_mask: Cell::new(u32::MAX),
            dirty_mask: Cell::new(0),
        })
    }

    fn slot_ptr(&self, slot: u8) -> NonNull<u8> {
        let offset = usize::from(slot) * BLOCK_SIZE;
        // SAFETY: `slot < SLOTS_PER_CHUNK`, so `base + offset` stays within `CHUNK_BYTES`.
        unsafe { NonNull::new_unchecked(self.base.as_ptr().add(offset)) }
    }

    fn try_take_slot(self: &Rc<Self>) -> Option<(NonNull<u8>, ImmixSlotLease)> {
        let free = self.free_mask.get();
        if free == 0 {
            return None;
        }
        let slot = u8::try_from(free.trailing_zeros()).expect("u32 trailing_zeros < 32");
        let bit = 1u32 << slot;
        self.free_mask.set(free & !bit);
        let reused = (self.dirty_mask.get() & bit) != 0;
        let ptr = self.slot_ptr(slot);
        os::commit_slot(ptr, reused);
        let _ = ptr.as_ptr().expose_provenance();
        Some((
            ptr,
            ImmixSlotLease {
                chunk: Rc::clone(self),
                slot,
            },
        ))
    }

    fn release_slot(&self, slot: u8) {
        let bit = 1u32 << slot;
        debug_assert!(
            (self.free_mask.get() & bit) == 0,
            "double-free of Immix slot"
        );
        let ptr = self.slot_ptr(slot);
        os::decommit_slot(ptr);
        self.dirty_mask.set(self.dirty_mask.get() | bit);
        self.free_mask.set(self.free_mask.get() | bit);
    }
}

impl Drop for ImmixChunk {
    fn drop(&mut self) {
        debug_assert_eq!(self.free_mask.get(), u32::MAX);
        os::release_chunk(self.base);
    }
}

/// RAII lease keeping one 32 `KiB` slot committed inside its parent [`ImmixChunk`].
///
/// Dropping the lease immediately decommits the 32 `KiB` slot back to the OS, and dropping the
/// final live lease in a chunk drops the `Rc<ImmixChunk>`, releasing the 1 `MiB` mapping.
#[derive(Debug)]
pub(super) struct ImmixSlotLease {
    chunk: Rc<ImmixChunk>,
    slot: u8,
}

impl Drop for ImmixSlotLease {
    fn drop(&mut self) {
        self.chunk.release_slot(self.slot);
    }
}

/// Per-[`crate::immix::ImmixSpace`] slab pool of 1 `MiB` OS-aligned chunks.
///
/// Stores only [`Weak`] handles to active chunks so completely empty chunks release their OS
/// virtual-memory mapping immediately when their last [`super::RawRegion`] drops.
#[derive(Debug, Default)]
pub(crate) struct ImmixBlockPool {
    chunks: Vec<Weak<ImmixChunk>>,
}

impl ImmixBlockPool {
    /// Allocates one zero-initialized, 32 `KiB`-aligned `BLOCK_SIZE` [`super::RawRegion`].
    pub(crate) fn alloc_block(&mut self) -> super::RawRegion {
        let mut idx = 0;
        while idx < self.chunks.len() {
            if let Some(chunk) = self.chunks[idx].upgrade() {
                if let Some((ptr, lease)) = chunk.try_take_slot() {
                    return super::RawRegion::from_immix_slot(ptr, lease);
                }
                idx += 1;
            } else {
                drop(self.chunks.swap_remove(idx));
            }
        }
        let chunk = ImmixChunk::new();
        self.chunks.push(Rc::downgrade(&chunk));
        let (ptr, lease) = chunk
            .try_take_slot()
            .expect("fresh ImmixChunk always has free slots");
        super::RawRegion::from_immix_slot(ptr, lease)
    }

    #[cfg(test)]
    pub(crate) fn live_chunk_count(&mut self) -> usize {
        self.chunks.retain(|weak| weak.strong_count() > 0);
        self.chunks.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::CELL_ALIGN;

    #[test]
    fn immix_pool_aligns_zeroes_reuses_and_releases_chunks() {
        let mut pool = ImmixBlockPool::default();
        let mut first_batch = Vec::new();
        for _ in 0..(SLOTS_PER_CHUNK + 4) {
            let block = pool.alloc_block();
            assert!(block.base_addr().is_multiple_of(BLOCK_SIZE));
            assert_eq!(block.layout.size(), BLOCK_SIZE);
            assert!(block.read_slab_ptr(0).is_none());
            first_batch.push(block);
        }
        assert_eq!(pool.live_chunk_count(), 2);

        // Dirty a slot from the first chunk, drop it, and confirm reuse returns zeroed memory.
        let mut reused = first_batch.remove(0);
        let addr = reused.base_addr();
        reused.write_side_table_ptr(CELL_ALIGN, addr as *const _);
        assert!(reused.read_side_table_ptr(CELL_ALIGN).is_some());
        drop(reused);

        let fresh = pool.alloc_block();
        assert_eq!(fresh.base_addr(), addr);
        assert!(fresh.read_side_table_ptr(CELL_ALIGN).is_none());
        drop(fresh);

        // Dropping all remaining blocks must release every OS chunk immediately.
        drop(first_batch);
        assert_eq!(pool.live_chunk_count(), 0);
    }
}
