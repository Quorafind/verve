//! Fixed-address virtual-memory [`JsStack`] and [`FrameView`] (isolated `unsafe` boundary).
//!
//! Per `docs/jit-v2/rust-rules.md` §3, this module is the single `unsafe` boundary for JS stack
//! memory reservation, demand-commit, slot reads/writes, and frame-chain walking.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::mem::size_of;
use core::ptr::{self, NonNull};
use core::slice;

use boa_heap::{NoGc, Trace, Value, Visitor};
use boa_jit_abi::{
    FRAME_ARG0_OFFSET, FRAME_HEADER_SIZE, FRAME_HEADER_WORDS, FRAME_REG0_OFFSET, FRAME_THIS_OFFSET,
    FrameHeaderFlags,
};

use super::{FrameHeader, Reg};
use crate::heap::TracedValue;
use crate::vm::{CallFrame, PoppedArguments};
use crate::{JsObject, JsValue};

/// Granularity for incremental virtual-memory commits (`64 KiB` = 8,192 slots).
const COMMIT_CHUNK_BYTES: usize = 64 * 1024;
/// Size of the uncommitted guard region trailing the usable stack (`64 KiB`).
const GUARD_BYTES: usize = 64 * 1024;
/// Default usable virtual reservation (`8 MiB + 64 KiB` usable, plus `64 KiB` trailing guard).
pub const DEFAULT_RESERVE_BYTES: usize = 8 * 1024 * 1024 + COMMIT_CHUNK_BYTES;
/// Safety cushion kept below the hard reservation ceiling for `runtime_limits_exceeded`.
const SOFT_MARGIN_SLOTS: usize = 4096;

/// Error returned when pushing a frame would exceed [`JsStack`]'s reserved capacity.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackOverflow;

/// Initial values written into a newly pushed [`FrameHeader`].
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug)]
pub struct FrameHeaderInit {
    pub return_pc: u32,
    pub argc: u32,
    pub function: TracedValue,
    pub context: TracedValue,
    pub new_target: TracedValue,
    pub feedback: TracedValue,
    pub bytecode: TracedValue,
    pub pc: u32,
    pub flags: FrameHeaderFlags,
    pub arg_slots: u32,
    pub reg_count: u32,
}

impl Default for FrameHeaderInit {
    fn default() -> Self {
        Self {
            return_pc: 0,
            argc: 0,
            function: TracedValue::undefined(),
            context: TracedValue::null(),
            new_target: TracedValue::undefined(),
            feedback: TracedValue::undefined(),
            bytecode: TracedValue::undefined(),
            pc: 0,
            flags: FrameHeaderFlags::EMPTY,
            arg_slots: 0,
            reg_count: 0,
        }
    }
}

#[cfg(windows)]
mod os_mem {
    use core::ffi::c_void;
    use core::ptr::{self, NonNull};

    const MEM_COMMIT: u32 = 0x0000_1000;
    const MEM_RESERVE: u32 = 0x0000_2000;
    const MEM_RELEASE: u32 = 0x0000_8000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READWRITE: u32 = 0x04;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(
            lp_address: *mut c_void,
            dw_size: usize,
            fl_allocation_type: u32,
            fl_protect: u32,
        ) -> *mut c_void;
        fn VirtualFree(lp_address: *mut c_void, dw_size: usize, dw_free_type: u32) -> i32;
    }

    pub(super) struct ReservedMemory {
        base: NonNull<u8>,
        usable_bytes: usize,
        committed_bytes: usize,
    }

    impl ReservedMemory {
        pub(super) fn new(usable_bytes: usize, guard_bytes: usize, initial_commit: usize) -> Self {
            let total = usable_bytes
                .checked_add(guard_bytes)
                .expect("JsStack virtual reservation overflow");
            // SAFETY: Reserving anonymous virtual address space with `PAGE_NOACCESS` cannot alias
            // existing allocations; trailing `guard_bytes` stays uncommitted as a hard guard page.
            let raw = unsafe { VirtualAlloc(ptr::null_mut(), total, MEM_RESERVE, PAGE_NOACCESS) };
            let base = NonNull::new(raw.cast::<u8>())
                .expect("VirtualAlloc(MEM_RESERVE) failed for JsStack");
            let mut mem = Self {
                base,
                usable_bytes,
                committed_bytes: 0,
            };
            mem.commit_to(initial_commit.min(usable_bytes));
            mem
        }

        #[inline]
        pub(super) const fn base(&self) -> NonNull<u8> {
            self.base
        }

        #[inline]
        pub(super) const fn usable_bytes(&self) -> usize {
            self.usable_bytes
        }

        #[inline]
        pub(super) const fn committed_bytes(&self) -> usize {
            self.committed_bytes
        }

        pub(super) fn commit_to(&mut self, target_bytes: usize) {
            debug_assert!(target_bytes <= self.usable_bytes);
            if target_bytes <= self.committed_bytes {
                return;
            }
            let delta = target_bytes - self.committed_bytes;
            // SAFETY: `base + committed_bytes .. base + target_bytes` lies inside the usable prefix
            // of our reserved region and strictly below the guard region.
            let addr = unsafe { self.base.as_ptr().add(self.committed_bytes) };
            // SAFETY: Committing previously reserved pages within our own reservation is valid.
            let ok =
                unsafe { VirtualAlloc(addr.cast::<c_void>(), delta, MEM_COMMIT, PAGE_READWRITE) };
            assert!(!ok.is_null(), "VirtualAlloc(MEM_COMMIT) failed for JsStack");
            self.committed_bytes = target_bytes;
        }
    }

    impl Drop for ReservedMemory {
        fn drop(&mut self) {
            // SAFETY: `self.base` was returned by `VirtualAlloc(MEM_RESERVE)` and `dwSize = 0` with
            // `MEM_RELEASE` releases the entire reservation exactly once on drop.
            let ok = unsafe { VirtualFree(self.base.as_ptr().cast::<c_void>(), 0, MEM_RELEASE) };
            debug_assert!(ok != 0, "VirtualFree(MEM_RELEASE) failed for JsStack");
        }
    }
}

#[cfg(unix)]
mod os_mem {
    use core::ffi::c_void;
    use core::ptr::{self, NonNull};

    const PROT_NONE: i32 = 0x0;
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

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: isize,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, length: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, length: usize) -> i32;
    }

    pub(super) struct ReservedMemory {
        base: NonNull<u8>,
        usable_bytes: usize,
        total_bytes: usize,
        committed_bytes: usize,
    }

    impl ReservedMemory {
        pub(super) fn new(usable_bytes: usize, guard_bytes: usize, initial_commit: usize) -> Self {
            let total_bytes = usable_bytes
                .checked_add(guard_bytes)
                .expect("JsStack virtual reservation overflow");
            // SAFETY: Anonymous `PROT_NONE` mapping reserves fresh address space with a trailing
            // inaccessible guard region.
            let raw = unsafe {
                mmap(
                    ptr::null_mut(),
                    total_bytes,
                    PROT_NONE,
                    MAP_PRIVATE | MAP_ANON,
                    -1,
                    0,
                )
            };
            assert!(raw != MAP_FAILED, "mmap failed for JsStack");
            let base = NonNull::new(raw.cast::<u8>()).expect("mmap returned null for JsStack");
            let mut mem = Self {
                base,
                usable_bytes,
                total_bytes,
                committed_bytes: 0,
            };
            mem.commit_to(initial_commit.min(usable_bytes));
            mem
        }

        #[inline]
        pub(super) const fn base(&self) -> NonNull<u8> {
            self.base
        }

        #[inline]
        pub(super) const fn usable_bytes(&self) -> usize {
            self.usable_bytes
        }

        #[inline]
        pub(super) const fn committed_bytes(&self) -> usize {
            self.committed_bytes
        }

        pub(super) fn commit_to(&mut self, target_bytes: usize) {
            debug_assert!(target_bytes <= self.usable_bytes);
            if target_bytes <= self.committed_bytes {
                return;
            }
            let delta = target_bytes - self.committed_bytes;
            // SAFETY: Range stays strictly inside our usable mapped prefix.
            let addr = unsafe { self.base.as_ptr().add(self.committed_bytes) };
            // SAFETY: Enabling RW access on our reserved anonymous pages is valid.
            let rc = unsafe { mprotect(addr.cast::<c_void>(), delta, PROT_READ | PROT_WRITE) };
            assert!(rc == 0, "mprotect failed for JsStack");
            self.committed_bytes = target_bytes;
        }
    }

    impl Drop for ReservedMemory {
        fn drop(&mut self) {
            // SAFETY: Unmaps the exact region created by `mmap` once on drop.
            let rc = unsafe { munmap(self.base.as_ptr().cast::<c_void>(), self.total_bytes) };
            debug_assert!(rc == 0, "munmap failed for JsStack");
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod os_mem {
    use core::mem::MaybeUninit;
    use core::ptr::NonNull;

    pub(super) struct ReservedMemory {
        buf: Box<[MaybeUninit<u64>]>,
    }

    impl ReservedMemory {
        pub(super) fn new(
            usable_bytes: usize,
            _guard_bytes: usize,
            _initial_commit: usize,
        ) -> Self {
            let words = (usable_bytes / 8).max(1);
            let buf = vec![MaybeUninit::<u64>::uninit(); words].into_boxed_slice();
            Self { buf }
        }

        #[inline]
        pub(super) fn base(&self) -> NonNull<u8> {
            // SAFETY: `words >= 1`, so boxed slice pointer is always non-null and 8-byte aligned.
            unsafe { NonNull::new_unchecked(self.buf.as_ptr().cast_mut().cast::<u8>()) }
        }

        #[inline]
        pub(super) fn usable_bytes(&self) -> usize {
            self.buf.len() * 8
        }

        #[inline]
        pub(super) fn committed_bytes(&self) -> usize {
            self.usable_bytes()
        }

        pub(super) fn commit_to(&mut self, _target_bytes: usize) {}
    }
}

/// Fixed-address virtual-memory JS stack storing 8-byte NaN-boxed [`TracedValue`] slots and
/// [`FrameHeader`]s without ever relocating its base pointer.
pub struct JsStack {
    mem: os_mem::ReservedMemory,
    base: NonNull<TracedValue>,
    capacity_slots: usize,
    committed_slots: usize,
    top: Cell<NonNull<TracedValue>>,
    current_fp: Cell<Option<NonNull<FrameHeader>>>,
}

impl fmt::Debug for JsStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsStack")
            .field("base", &self.base)
            .field("len", &self.len())
            .field("committed_slots", &self.committed_slots)
            .field("capacity_slots", &self.capacity_slots)
            .field("has_native_frame", &self.current_fp.get().is_some())
            .finish_non_exhaustive()
    }
}

impl JsStack {
    /// Creates a [`JsStack`] with the default 8 `MiB` usable reservation (+ 64 `KiB` guard).
    #[must_use]
    pub fn new() -> Self {
        Self::with_reserve_bytes(DEFAULT_RESERVE_BYTES)
    }

    /// Creates a [`JsStack`] reserving at least `reserve_bytes` of usable virtual memory
    /// (rounded up to 64 `KiB`) followed by a 64 `KiB` uncommitted guard region.
    #[must_use]
    pub fn with_reserve_bytes(reserve_bytes: usize) -> Self {
        let usable = reserve_bytes
            .max(COMMIT_CHUNK_BYTES)
            .next_multiple_of(COMMIT_CHUNK_BYTES);
        let mem = os_mem::ReservedMemory::new(usable, GUARD_BYTES, COMMIT_CHUNK_BYTES);
        let base = mem.base().cast::<TracedValue>();
        debug_assert!((base.as_ptr() as usize).is_multiple_of(size_of::<TracedValue>()));
        Self {
            capacity_slots: mem.usable_bytes() / size_of::<TracedValue>(),
            committed_slots: mem.committed_bytes() / size_of::<TracedValue>(),
            mem,
            base,
            top: Cell::new(base),
            current_fp: Cell::new(None),
        }
    }

    /// Returns the immutable base address of this stack (never moves for the lifetime of `self`).
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    #[must_use]
    pub fn base_addr(&self) -> usize {
        self.base.as_ptr() as usize
    }

    /// Returns the exclusive usable upper-bound address of this stack (`base + usable_bytes`).
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    #[must_use]
    pub fn limit_addr(&self) -> usize {
        self.base_addr() + self.capacity_slots * size_of::<TracedValue>()
    }

    /// Returns the number of currently active 8-byte slots on the stack.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        // SAFETY: `top` is always in `base..=base + committed_slots` within one allocation.
        let diff = unsafe { self.top.get().as_ptr().offset_from(self.base.as_ptr()) };
        debug_assert!(diff >= 0);
        diff as usize
    }

    /// Returns the currently committed slot count.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    #[must_use]
    pub const fn committed_slots(&self) -> usize {
        self.committed_slots
    }

    /// Returns the total usable slot capacity before the guard page.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    #[must_use]
    pub const fn capacity_slots(&self) -> usize {
        self.capacity_slots
    }

    /// Returns the soft slot ceiling enforced by `runtime_limits_exceeded` before hitting the
    /// reserved capacity boundary.
    #[inline]
    #[must_use]
    pub const fn soft_limit_slots(&self) -> usize {
        self.capacity_slots.saturating_sub(SOFT_MARGIN_SLOTS)
    }

    #[inline]
    fn set_len(&self, new_len: usize) {
        debug_assert!(new_len <= self.committed_slots);
        // SAFETY: `new_len <= committed_slots` stays within the committed writable prefix.
        let ptr = unsafe { NonNull::new_unchecked(self.base.as_ptr().add(new_len)) };
        self.top.set(ptr);
    }

    /// Ensures at least `needed_slots` are committed and writable. Returns `false` if `needed_slots`
    /// exceeds the reserved usable capacity.
    #[inline]
    pub fn try_ensure_committed(&mut self, needed_slots: usize) -> bool {
        if needed_slots <= self.committed_slots {
            return true;
        }
        if needed_slots > self.capacity_slots {
            return false;
        }
        let target_bytes = (needed_slots * size_of::<TracedValue>())
            .next_multiple_of(COMMIT_CHUNK_BYTES)
            .min(self.capacity_slots * size_of::<TracedValue>());
        self.mem.commit_to(target_bytes);
        self.committed_slots = self.mem.committed_bytes() / size_of::<TracedValue>();
        true
    }

    #[inline]
    fn ensure_committed(&mut self, needed_slots: usize) {
        assert!(
            self.try_ensure_committed(needed_slots),
            "JS stack overflow past reserved limit ({needed_slots} > {} slots)",
            self.capacity_slots
        );
    }

    /// Returns a slice over all active value slots `[0..len)` (only valid when not using native
    /// `FrameHeader` chaining).
    #[inline]
    fn live_value_slots(&self) -> &[TracedValue] {
        debug_assert!(self.current_fp.get().is_none());
        let len = self.len();
        if len == 0 {
            return &[];
        }
        // SAFETY: `[base..base + len)` holds initialized `TracedValue` slots in flat-stack mode.
        unsafe { slice::from_raw_parts(self.base.as_ptr(), len) }
    }

    /// Traces every live GC object pointer stored on this stack (both flat-stack and native
    /// `FrameHeader` modes), registering slots for in-place moving GC relocation.
    pub fn trace_roots(&self, visitor: &mut Visitor) {
        if self.current_fp.get().is_some() {
            self.trace_frame_chain(visitor);
        } else {
            for slot in self.live_value_slots() {
                slot.trace(visitor);
            }
        }
    }

    // ---- Native FrameHeader / FrameView API (J4-3 foundation, J4-4/J6 consumer) ----

    /// Pushes a full JS frame (`args[arg_slots-1..0]`, `this`, `FrameHeader`, `regs[0..reg_count]`)
    /// onto the top of this stack, padding missing formal arguments with `undefined`.
    ///
    /// Returns [`Err(StackOverflow)`] without modifying stack state if the frame would exceed the
    /// reserved usable capacity.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn push_frame_header(
        &mut self,
        this: TracedValue,
        args: &[TracedValue],
        formal_count: u32,
        mut init: FrameHeaderInit,
    ) -> Result<FrameView<'_>, StackOverflow> {
        let passed_count = args.len() as u32;
        let arg_slots = passed_count.max(formal_count);
        let reg_count = init.reg_count;
        let frame_words = (arg_slots as usize)
            .checked_add(1)
            .and_then(|n| n.checked_add(FRAME_HEADER_WORDS))
            .and_then(|n| n.checked_add(reg_count as usize))
            .ok_or(StackOverflow)?;
        let old_len = self.len();
        let new_len = old_len.checked_add(frame_words).ok_or(StackOverflow)?;
        if !self.try_ensure_committed(new_len) {
            return Err(StackOverflow);
        }

        init.argc = passed_count;
        init.arg_slots = arg_slots;
        let caller_fp = self
            .current_fp
            .get()
            .map_or(ptr::null_mut(), NonNull::as_ptr);

        // SAFETY: `old_len + frame_words <= committed_slots`; each word in `[old_len..new_len)` is
        // initialized exactly once before `top` and `current_fp` advance.
        let fp = unsafe {
            let start = self.base.as_ptr().add(old_len);
            let fp_slots = start.add(arg_slots as usize + 1);
            // Layout below `fp`: `args[i]` sits at `fp - 2 - i`, `this` sits at `fp - 1`.
            for i in 0..(arg_slots as usize) {
                let val = args.get(i).cloned().unwrap_or_else(TracedValue::undefined);
                fp_slots.sub(2 + i).write(val);
            }
            fp_slots.sub(1).write(this);
            let hdr_ptr = fp_slots.cast::<FrameHeader>();
            hdr_ptr.write(FrameHeader::new(caller_fp, init));
            let regs_ptr = fp_slots.add(FRAME_HEADER_WORDS);
            for i in 0..(reg_count as usize) {
                regs_ptr.add(i).write(TracedValue::undefined());
            }
            NonNull::new_unchecked(hdr_ptr)
        };
        self.set_len(new_len);
        self.current_fp.set(Some(fp));
        Ok(FrameView {
            fp,
            _stack: PhantomData,
        })
    }

    /// Pops the top native frame, dropping all external RC leaves held by its header, arguments,
    /// `this`, and registers, and restoring `top` and `current_fp` to the caller.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn pop_frame_header(&mut self) -> bool {
        let Some(fp) = self.current_fp.get() else {
            return false;
        };
        // SAFETY: `fp` is the live top `FrameHeader` pushed by `push_frame_header`.
        let (caller_fp, restore_len) = unsafe {
            let hdr = fp.as_ref();
            let arg_slots = hdr.arg_slots.get() as usize;
            let reg_count = hdr.reg_count.get() as usize;
            let caller = NonNull::new(hdr.caller_fp.get());
            drop_frame_slots(fp, arg_slots, reg_count);
            let frame_bottom = fp.as_ptr().cast::<TracedValue>().sub(arg_slots + 1);
            let diff = frame_bottom.offset_from(self.base.as_ptr());
            debug_assert!(diff >= 0);
            (caller, diff as usize)
        };
        self.current_fp.set(caller_fp);
        self.set_len(restore_len);
        true
    }

    /// Returns a [`FrameView`] for the current top native frame, if any.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    #[must_use]
    pub fn current_frame(&self) -> Option<FrameView<'_>> {
        self.current_fp.get().map(|fp| FrameView {
            fp,
            _stack: PhantomData,
        })
    }

    /// Traces every frame on the native `caller_fp` chain, visiting only `RawValue` fields in each
    /// [`FrameHeader`] plus its `this`, argument slots, and registers (never integer header words).
    pub fn trace_frame_chain(&self, visitor: &mut Visitor) {
        let mut cursor = self.current_fp.get();
        while let Some(fp) = cursor {
            // SAFETY: Every link on the `caller_fp` chain is an initialized live `FrameHeader`
            // within `[base..top)` pushed by `push_frame_header`.
            unsafe {
                let hdr = fp.as_ref();
                hdr.function.trace(visitor);
                hdr.context.trace(visitor);
                hdr.new_target.trace(visitor);
                hdr.feedback.trace(visitor);
                hdr.bytecode.trace(visitor);

                let arg_slots = hdr.arg_slots.get() as usize;
                let reg_count = hdr.reg_count.get() as usize;
                let fp_slots = fp.as_ptr().cast::<TracedValue>();
                // `this` and `args[0..arg_slots]` sit contiguously in `[fp - 1 - arg_slots .. fp)`.
                let below = slice::from_raw_parts(fp_slots.sub(arg_slots + 1), arg_slots + 1);
                for slot in below {
                    slot.trace(visitor);
                }
                let regs = slice::from_raw_parts(fp_slots.add(FRAME_HEADER_WORDS), reg_count);
                for slot in regs {
                    slot.trace(visitor);
                }
                cursor = NonNull::new(hdr.caller_fp.get());
            }
        }
    }

    // ---- Flat value-slot operations (replaces legacy `Stack { Vec<JsValue> }`) ----

    /// Returns a raw `*mut u64` pointer to the `index`-th slot in this fixed-address stack.
    ///
    /// Because [`JsStack`] lives in fixed virtual memory, this pointer remains stable across
    /// moving GC cycles while the owning frame is live.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub fn slot_raw_ptr(&self, index: usize) -> *mut u64 {
        debug_assert!(
            index <= self.len(),
            "JsStack raw pointer out of bounds: index {index}, len {}",
            self.len()
        );
        // SAFETY: `TracedValue` is `#[repr(transparent)]` over 8-byte `Cell<RawValue>` and
        // `index <= len() <= committed_slots`.
        unsafe { self.base.as_ptr().add(index).cast::<u64>() }
    }

    /// Returns an immutable reference to the [`TracedValue`] at absolute stack slot `index`.
    #[inline]
    #[track_caller]
    #[must_use]
    pub fn get_slot(&self, index: usize) -> &TracedValue {
        debug_assert!(
            index < self.len(),
            "JsStack slot out of bounds: index {index}, len {}",
            self.len()
        );
        // SAFETY: `index < len() <= committed_slots` is initialized in flat-stack mode.
        unsafe { &*self.base.as_ptr().add(index) }
    }

    /// Returns an immutable reference to the [`TracedValue`] at `index`, or `None` if out of bounds.
    #[inline]
    #[must_use]
    pub fn get_slot_checked(&self, index: usize) -> Option<&TracedValue> {
        if index < self.len() {
            // SAFETY: Bounds checked above.
            Some(unsafe { &*self.base.as_ptr().add(index) })
        } else {
            None
        }
    }

    /// Overwrites absolute stack slot `index` with `value`, releasing any prior external RC leaf.
    #[inline]
    #[track_caller]
    pub fn set_slot(&mut self, index: usize, value: TracedValue) {
        debug_assert!(
            index < self.len(),
            "JsStack slot out of bounds: index {index}, len {}",
            self.len()
        );
        // SAFETY: `index < len() <= committed_slots` is initialized.
        let slot = unsafe { &*self.base.as_ptr().add(index) };
        drop(slot.replace(value));
    }

    /// Takes the value out of absolute stack slot `index`, replacing it with `undefined`.
    #[inline]
    #[track_caller]
    #[must_use]
    pub fn take_slot(&mut self, index: usize) -> TracedValue {
        debug_assert!(
            index < self.len(),
            "JsStack slot out of bounds: index {index}, len {}",
            self.len()
        );
        // SAFETY: `index < len() <= committed_slots` is initialized.
        unsafe { (*self.base.as_ptr().add(index)).take() }
    }

    /// Pushes a raw [`TracedValue`] onto the top of the stack without allocating a `RawGlobalSlot`.
    #[inline]
    pub fn push_raw(&mut self, value: TracedValue) {
        let len = self.len();
        self.ensure_committed(len + 1);
        // SAFETY: `len < committed_slots`, and `base + len` is uninitialized writable memory.
        unsafe { self.base.as_ptr().add(len).write(value) };
        self.set_len(len + 1);
    }

    /// Pushes a [`JsValue`] (or convertible value) onto the stack as a 8-byte [`TracedValue`].
    #[inline]
    pub fn push<T: Into<JsValue>>(&mut self, value: T) {
        self.push_raw(TracedValue::from_js_value(value.into()));
    }

    /// Pops the top [`TracedValue`] off the stack without touching external RC counts.
    #[inline]
    #[track_caller]
    #[must_use]
    pub fn pop_raw(&mut self) -> TracedValue {
        let len = self.len();
        assert!(len > 0, "stack was empty");
        let new_len = len - 1;
        self.set_len(new_len);
        // SAFETY: `new_len` held an initialized `TracedValue`; moving it out transfers ownership.
        unsafe { self.base.as_ptr().add(new_len).read() }
    }

    /// Pops the top value off the stack as a rooted [`JsValue`].
    #[inline]
    #[track_caller]
    #[must_use]
    pub fn pop(&mut self) -> JsValue {
        self.pop_raw().into_js_value()
    }

    /// Pushes `count` `undefined` slots directly onto the stack in one commit check.
    #[inline]
    pub fn extend_undefined(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let len = self.len();
        let new_len = len + count;
        self.ensure_committed(new_len);
        // SAFETY: `[len..new_len)` is committed writable uninitialized memory.
        unsafe {
            let dst = self.base.as_ptr().add(len);
            for i in 0..count {
                dst.add(i).write(TracedValue::undefined());
            }
        }
        self.set_len(new_len);
    }

    /// Truncates the stack to `new_len`, releasing any external RC leaves above `new_len`.
    #[inline]
    pub fn truncate(&mut self, new_len: usize) {
        let old_len = self.len();
        if new_len >= old_len {
            return;
        }
        self.set_len(new_len);
        // SAFETY: `[new_len..old_len)` held initialized `TracedValue`s; dropping releases RC leaves.
        unsafe {
            let base = self.base.as_ptr();
            for i in new_len..old_len {
                ptr::drop_in_place(base.add(i));
            }
        }
    }

    /// Drains `[from..len)` out of the stack into a `Vec<TracedValue>` without cloning RC leaves.
    pub fn drain_from(&mut self, from: usize) -> Vec<TracedValue> {
        let old_len = self.len();
        debug_assert!(from <= old_len);
        let count = old_len.saturating_sub(from);
        if count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count);
        self.set_len(from);
        // SAFETY: `[from..old_len)` held initialized `TracedValue`s; moving them into `out`
        // transfers ownership of any external RC leaves once.
        unsafe {
            ptr::copy_nonoverlapping(self.base.as_ptr().add(from), out.as_mut_ptr(), count);
            out.set_len(count);
        }
        out
    }

    /// Non-destructively clones `[from..len)` into a `Vec<TracedValue>` (for `await_native`).
    pub fn snapshot_from(&self, from: usize) -> Vec<TracedValue> {
        let old_len = self.len();
        debug_assert!(from <= old_len);
        let count = old_len.saturating_sub(from);
        if count == 0 {
            return Vec::new();
        }
        // SAFETY: `[from..old_len)` holds initialized `TracedValue`s.
        let slice = unsafe { slice::from_raw_parts(self.base.as_ptr().add(from), count) };
        slice.to_vec()
    }

    /// Appends all elements of `values` onto the top of the stack, transferring ownership.
    pub fn extend_from_vec(&mut self, mut values: Vec<TracedValue>) {
        let count = values.len();
        if count == 0 {
            return;
        }
        let len = self.len();
        let new_len = len + count;
        self.ensure_committed(new_len);
        // SAFETY: `[len..new_len)` is committed uninitialized memory; moving elements out of
        // `values` and setting its length to 0 transfers ownership without dropping them twice.
        unsafe {
            ptr::copy_nonoverlapping(values.as_ptr(), self.base.as_ptr().add(len), count);
            values.set_len(0);
        }
        self.set_len(new_len);
    }

    /// Truncates the stack back to `frame`'s frame pointer.
    #[inline]
    pub fn truncate_to_frame(&mut self, frame: &CallFrame) {
        self.truncate(frame.frame_pointer());
    }

    /// Returns the `this` value of `frame`.
    #[inline]
    pub fn get_this(&self, frame: &CallFrame) -> JsValue {
        self.get_slot(frame.this_index()).to_js_value()
    }

    /// Sets the `this` value of `frame`.
    #[inline]
    pub fn set_this(&mut self, frame: &CallFrame, this: JsValue) {
        self.set_slot(frame.this_index(), TracedValue::from_js_value(this));
    }

    /// Returns the callee function object of `frame`, if the slot holds an object.
    #[inline]
    pub fn get_function(&self, frame: &CallFrame) -> Option<JsObject> {
        self.get_slot(frame.function_index()).as_object()
    }

    /// Returns a raw slice over `frame`'s argument slots.
    #[inline]
    pub fn get_arguments_raw(&self, frame: &CallFrame) -> &[TracedValue] {
        let range = frame.arguments_range();
        debug_assert!(range.end <= self.len());
        if range.is_empty() {
            return &[];
        }
        // SAFETY: `range` lies within `[0..len)` of initialized `TracedValue`s.
        unsafe { slice::from_raw_parts(self.base.as_ptr().add(range.start), range.len()) }
    }

    /// Materializes `frame`'s arguments as owned [`JsValue`]s.
    pub fn get_arguments_vec(&self, frame: &CallFrame) -> Vec<JsValue> {
        self.get_arguments_raw(frame)
            .iter()
            .map(TracedValue::to_js_value)
            .collect()
    }

    /// Returns a cloned raw [`TracedValue`] for `frame`'s `index`-th argument (or `undefined`).
    #[inline]
    pub fn get_argument_raw(&self, frame: &CallFrame, index: usize) -> TracedValue {
        self.get_arguments_raw(frame)
            .get(index)
            .cloned()
            .unwrap_or_else(TracedValue::undefined)
    }

    /// Drains the trailing rest arguments from `frame` and compacts upper slots down.
    pub fn pop_rest_arguments(&mut self, frame: &CallFrame) -> Option<Vec<JsValue>> {
        let argument_count = frame.argument_count as usize;
        let param_count = frame.code_block().parameter_length as usize;
        if argument_count < param_count {
            return None;
        }
        let args_start = frame.fp as usize + CallFrame::FUNCTION_PROLOGUE as usize;
        let args_end = args_start + argument_count;
        let rest_count = argument_count - param_count + 1;
        let drain_start = args_end - rest_count;
        let old_len = self.len();
        debug_assert!(args_end <= old_len);

        let mut rest = Vec::with_capacity(rest_count);
        // SAFETY: `drain_start..args_end` holds initialized `TracedValue`s; reading moves them out,
        // and `ptr::copy` shifts `args_end..old_len` down by `rest_count` slots.
        unsafe {
            let base = self.base.as_ptr();
            for i in drain_start..args_end {
                rest.push(base.add(i).read().into_js_value());
            }
            let tail = old_len - args_end;
            if tail > 0 {
                ptr::copy(base.add(args_end), base.add(drain_start), tail);
            }
        }
        self.set_len(old_len - rest_count);
        Some(rest)
    }

    /// Pops the top `argument_count` values into [`PoppedArguments`].
    #[inline]
    pub fn calling_convention_pop_arguments(&mut self, argument_count: usize) -> PoppedArguments {
        let old_len = self.len();
        debug_assert!(argument_count <= old_len);
        let start = old_len - argument_count;
        self.set_len(start);
        if argument_count <= PoppedArguments::INLINE {
            let mut inline = arrayvec::ArrayVec::new();
            // SAFETY: `[start..old_len)` held initialized `TracedValue`s; reading moves them out.
            unsafe {
                let base = self.base.as_ptr().add(start);
                for i in 0..argument_count {
                    inline.push(base.add(i).read().into_js_value());
                }
            }
            PoppedArguments::Inline(inline)
        } else {
            let mut heap = Vec::with_capacity(argument_count);
            // SAFETY: `[start..old_len)` held initialized `TracedValue`s; reading moves them out.
            unsafe {
                let base = self.base.as_ptr().add(start);
                for i in 0..argument_count {
                    heap.push(base.add(i).read().into_js_value());
                }
            }
            PoppedArguments::Heap(heap)
        }
    }

    /// Pushes `values` onto the stack according to the calling convention.
    #[inline]
    pub fn calling_convention_push_arguments(&mut self, values: &[JsValue]) {
        if values.is_empty() {
            return;
        }
        let len = self.len();
        let new_len = len + values.len();
        self.ensure_committed(new_len);
        // SAFETY: `[len..new_len)` is committed uninitialized memory.
        unsafe {
            let dst = self.base.as_ptr().add(len);
            for (i, v) in values.iter().enumerate() {
                dst.add(i).write(TracedValue::from_js_value_ref(v));
            }
        }
        self.set_len(new_len);
    }

    /// Pushes `[this, func, args_start..args_start+argc]` directly from the caller frame's
    /// register slots onto the stack in one commit check without allocating `RawGlobalSlot`s.
    #[inline]
    pub fn push_call_slots_from_regs(
        &mut self,
        rp: usize,
        this_reg: usize,
        func_reg: usize,
        args_start: usize,
        argc: usize,
    ) {
        let len = self.len();
        let new_len = len + 2 + argc;
        debug_assert!(rp + this_reg < len && rp + func_reg < len && rp + args_start + argc <= len);
        self.ensure_committed(new_len);
        // SAFETY: `this_reg`, `func_reg`, and `args_start..args_start+argc` lie in initialized
        // `[0..len)` and `[len..new_len)` is committed uninitialized writable memory.
        // `this_reg`, `func_reg`, and `args_start..args_start+argc` are dedicated call temporaries
        // deallocated immediately after `CallReg`; moving them out as `undefined` avoids redundant
        // RC traffic and prevents dead temporaries (including methods carrying `[[HomeObject]]` or
        // closures) from pinning large buffers or native-finalized objects across subsequent GCs.
        unsafe {
            let base = self.base.as_ptr();
            let dst = base.add(len);
            let this_slot = base.add(rp + this_reg);
            let this_val = if this_reg == func_reg {
                (*this_slot).clone()
            } else {
                ptr::replace(this_slot, TracedValue::undefined())
            };
            dst.write(this_val);
            dst.add(1).write(ptr::replace(
                base.add(rp + func_reg),
                TracedValue::undefined(),
            ));
            let args_src = base.add(rp + args_start);
            for i in 0..argc {
                dst.add(2 + i)
                    .write(ptr::replace(args_src.add(i), TracedValue::undefined()));
            }
        }
        self.set_len(new_len);
    }

    /// Pushes `[undefined, func, args_start..args_start+argc, func]` (with trailing `new.target`)
    /// directly from the caller frame's register slots in one commit check.
    #[inline]
    pub fn push_construct_slots_from_regs(
        &mut self,
        rp: usize,
        func_reg: usize,
        args_start: usize,
        argc: usize,
    ) {
        let len = self.len();
        let new_len = len + 3 + argc;
        debug_assert!(rp + func_reg < len && rp + args_start + argc <= len);
        self.ensure_committed(new_len);
        // SAFETY: `func_reg` and `args_start..args_start+argc` lie in initialized `[0..len)`
        // and `[len..new_len)` is committed uninitialized writable memory.
        // `func_reg` and `args_start..args_start+argc` are dedicated temporaries deallocated right
        // after `ConstructReg`; moving them out prevents dead temporaries from retaining GC roots.
        unsafe {
            let base = self.base.as_ptr();
            let dst = base.add(len);
            let func_val = ptr::replace(base.add(rp + func_reg), TracedValue::undefined());
            dst.write(TracedValue::undefined());
            dst.add(1).write(func_val.clone());
            let args_src = base.add(rp + args_start);
            for i in 0..argc {
                dst.add(2 + i)
                    .write(ptr::replace(args_src.add(i), TracedValue::undefined()));
            }
            dst.add(2 + argc).write(func_val);
        }
        self.set_len(new_len);
    }

    /// Returns the raw slot `n` positions below the top of the stack (`0` is top).
    #[inline]
    #[must_use]
    pub fn nth_from_top(&self, n: usize) -> Option<&TracedValue> {
        self.len()
            .checked_sub(n + 1)
            .and_then(|i| self.get_slot_checked(i))
    }

    /// Returns the function slot at `len - 1 - argument_count`.
    #[inline]
    #[track_caller]
    #[must_use]
    pub fn calling_convention_get_function(&self, argument_count: usize) -> &TracedValue {
        let index = self.len() - 1 - argument_count;
        self.get_slot_checked(index)
            .expect("invalid calling convention function index")
    }

    /// Sets the function slot at `len - 1 - argument_count`.
    #[inline]
    #[track_caller]
    pub fn calling_convention_set_function(&mut self, argument_count: usize, function: JsValue) {
        let index = self.len() - 1 - argument_count;
        self.set_slot(index, TracedValue::from_js_value(function));
    }

    /// Sets the `this` slot at `len - 2 - argument_count`.
    #[inline]
    #[track_caller]
    pub fn calling_convention_set_this(&mut self, argument_count: usize, this_value: JsValue) {
        let index = self.len() - 2 - argument_count;
        self.set_slot(index, TracedValue::from_js_value(this_value));
    }

    /// Inserts `arguments` before the top `existing_argument_count` values on the stack.
    pub fn calling_convention_insert_arguments(
        &mut self,
        existing_argument_count: usize,
        arguments: &[JsValue],
    ) {
        let insert_len = arguments.len();
        if insert_len == 0 {
            return;
        }
        let old_len = self.len();
        debug_assert!(existing_argument_count <= old_len);
        let index = old_len - existing_argument_count;
        let new_len = old_len + insert_len;
        self.ensure_committed(new_len);
        // SAFETY: `new_len <= committed_slots`; shifting `existing_argument_count` initialized slots
        // up by `insert_len` leaves `[index..index + insert_len)` ready for initialization.
        unsafe {
            let base = self.base.as_ptr();
            if existing_argument_count > 0 {
                ptr::copy(
                    base.add(index),
                    base.add(index + insert_len),
                    existing_argument_count,
                );
            }
            for (i, arg) in arguments.iter().enumerate() {
                base.add(index + i)
                    .write(TracedValue::from_js_value_ref(arg));
            }
        }
        self.set_len(new_len);
    }

    #[cfg(feature = "trace")]
    pub fn display_trace(&self, frame: &CallFrame, frame_count: usize) -> String {
        let total = self.len();
        if total == 0 {
            return "[ <empty> ]".to_string();
        }
        format!(
            "[ {total} slots |{frame_count}| fp={} ]",
            frame.frame_pointer()
        )
    }
}

impl Drop for JsStack {
    fn drop(&mut self) {
        if self.current_fp.get().is_some() {
            while self.pop_frame_header() {}
        } else {
            self.truncate(0);
        }
    }
}

/// Drops all `TracedValue` slots owned by a single native frame without touching integer fields.
///
/// # Safety
/// `fp` must point to an initialized live `FrameHeader` with `arg_slots` below `this` and
/// `reg_count` registers above the header.
unsafe fn drop_frame_slots(fp: NonNull<FrameHeader>, arg_slots: usize, reg_count: usize) {
    // SAFETY: Caller guarantees `fp` and its surrounding argument/register slots are initialized.
    unsafe {
        let hdr = fp.as_ref();
        hdr.function.clear();
        hdr.context.clear();
        hdr.new_target.clear();
        hdr.feedback.clear();
        hdr.bytecode.clear();

        let fp_slots = fp.as_ptr().cast::<TracedValue>();
        let bottom = fp_slots.sub(arg_slots + 1);
        for i in 0..=arg_slots {
            ptr::drop_in_place(bottom.add(i));
        }
        let regs = fp_slots.add(FRAME_HEADER_WORDS);
        for i in 0..reg_count {
            ptr::drop_in_place(regs.add(i));
        }
    }
}

/// Safe view over a single live [`FrameHeader`] on [`JsStack`].
///
/// All negative (`this`, `args`) and positive (`registers`) frame pointer arithmetic is isolated
/// here and checked against `boa_jit_abi` constants at compile time.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy)]
pub struct FrameView<'f> {
    fp: NonNull<FrameHeader>,
    _stack: PhantomData<&'f JsStack>,
}

const _: () = {
    assert!(FRAME_THIS_OFFSET == -(size_of::<TracedValue>() as isize));
    assert!(FRAME_ARG0_OFFSET == -2 * (size_of::<TracedValue>() as isize));
    assert!(FRAME_REG0_OFFSET == FRAME_HEADER_SIZE as isize);
};

#[cfg_attr(not(test), allow(dead_code))]
impl<'f> FrameView<'f> {
    /// Returns the stable raw address of this frame's `FrameHeader`.
    #[inline]
    #[must_use]
    pub fn fp_addr(self) -> usize {
        self.fp.as_ptr() as usize
    }

    /// Returns a reference to the underlying [`FrameHeader`].
    #[inline]
    #[must_use]
    pub fn header(self) -> &'f FrameHeader {
        // SAFETY: `FrameView<'f>` borrows `&'f JsStack`, keeping this frame header alive.
        unsafe { self.fp.as_ref() }
    }

    /// Returns the caller frame view, or `None` if this is an entry frame.
    #[inline]
    #[must_use]
    pub fn caller(self) -> Option<Self> {
        NonNull::new(self.header().caller_fp.get()).map(|fp| Self {
            fp,
            _stack: PhantomData,
        })
    }

    /// Returns the frame's `this` slot (`fp - 8`).
    #[inline]
    #[must_use]
    pub fn this_slot(self) -> &'f TracedValue {
        // SAFETY: Every pushed frame initializes `this` at `fp - 1` word (`FRAME_THIS_OFFSET`).
        unsafe { &*self.fp.as_ptr().cast::<TracedValue>().sub(1) }
    }

    /// Overwrites the frame's `this` slot (`fp - 8`).
    #[inline]
    pub fn set_this(self, value: TracedValue) {
        drop(self.this_slot().replace(value));
    }

    /// Returns the total argument slots allocated below `this` (`max(argc, formal_count)`).
    #[inline]
    #[must_use]
    pub fn arg_slots(self) -> u32 {
        self.header().arg_slots.get()
    }

    /// Returns a reference to `args[index]` (`fp - 16 - index * 8`), or `None` if out of range.
    #[inline]
    #[must_use]
    pub fn arg_slot(self, index: u32) -> Option<&'f TracedValue> {
        if index >= self.arg_slots() {
            return None;
        }
        // SAFETY: `index < arg_slots`; `args[index]` was initialized at `fp - 2 - index` words.
        Some(unsafe {
            &*self
                .fp
                .as_ptr()
                .cast::<TracedValue>()
                .sub(2 + index as usize)
        })
    }

    /// Overwrites `args[index]` (`fp - 16 - index * 8`).
    #[inline]
    pub fn set_arg(self, index: u32, value: TracedValue) {
        if let Some(slot) = self.arg_slot(index) {
            drop(slot.replace(value));
        }
    }

    /// Returns a reference to register `r` (`fp + FRAME_HEADER_SIZE + r * 8`).
    #[inline]
    #[must_use]
    pub fn reg_slot(self, r: Reg) -> &'f TracedValue {
        debug_assert!(
            r.index() < self.header().reg_count.get() as usize,
            "register {} out of bounds (reg_count = {})",
            r.index(),
            self.header().reg_count.get()
        );
        // SAFETY: Bytecode validation guarantees `r < reg_count` and registers were initialized.
        unsafe {
            &*self
                .fp
                .as_ptr()
                .cast::<TracedValue>()
                .add(FRAME_HEADER_WORDS + r.index())
        }
    }

    /// Reads register `r` as an unrooted GC-checked [`Value<'_>`] bound to `no_gc`.
    #[inline]
    #[must_use]
    pub fn reg_heap_value(self, r: Reg, no_gc: NoGc<'_>) -> Option<Value<'_>> {
        self.reg_slot(r).get_heap_value(no_gc)
    }

    /// Overwrites register `r` with `value`, releasing any previous external RC leaf.
    #[inline]
    pub fn set_reg(self, r: Reg, value: TracedValue) {
        drop(self.reg_slot(r).replace(value));
    }
}

#[test]
fn borrowed_call_arguments_keep_identity_and_own_external_leaves() {
    use crate::{Context, JsBigInt, JsString, JsSymbol};

    let ctx = Context::default();
    let object = ctx.global_object();
    let symbol = JsSymbol::new(None).expect("symbol");
    let mut stack = JsStack::new();
    stack.calling_convention_push_arguments(&[
        symbol.clone().into(),
        JsBigInt::from(123_456_789_012_345_678_i64).into(),
    ]);
    stack.calling_convention_insert_arguments(
        2,
        &[
            object.clone().into(),
            JsString::from("borrowed argument").into(),
        ],
    );

    assert_eq!(
        stack.pop().as_bigint(),
        Some(JsBigInt::from(123_456_789_012_345_678_i64))
    );
    assert_eq!(stack.pop().as_symbol(), Some(symbol));
    assert_eq!(
        stack.pop().as_string(),
        Some(JsString::from("borrowed argument"))
    );
    assert_eq!(stack.pop_raw().as_cell_ptr(), Some(object.cell_ptr()));
}
