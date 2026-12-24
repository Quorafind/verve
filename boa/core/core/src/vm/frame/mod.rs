//! Fixed-address virtual-memory [`JsStack`], [`FrameHeader`], and [`FrameView`] (JIT v2 J4).
//!
//! All `unsafe` memory operations live exclusively in [`view`]. This module defines the
//! `#[repr(C)]` [`FrameHeader`] layout verified at compile time against `boa_jit_abi` constants
//! and the typed [`Reg`] register index newtype.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod view;

use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};
use core::ptr;

use boa_heap::CELL_ALIGN;
use boa_jit_abi::{
    FRAME_ARG_SLOTS_OFFSET, FRAME_ARGC_OFFSET, FRAME_BYTECODE_OFFSET, FRAME_CALLER_FP_OFFSET,
    FRAME_CONTEXT_OFFSET, FRAME_FEEDBACK_OFFSET, FRAME_FLAGS_OFFSET, FRAME_FUNCTION_OFFSET,
    FRAME_HEADER_SIZE, FRAME_HEADER_WORDS, FRAME_NEW_TARGET_OFFSET, FRAME_PC_OFFSET,
    FRAME_REG_COUNT_OFFSET, FRAME_RETURN_PC_OFFSET, FrameHeaderFlags,
};

use crate::heap::TracedValue;

#[allow(unused_imports)]
pub use view::{DEFAULT_RESERVE_BYTES, FrameHeaderInit, FrameView, JsStack, StackOverflow};

/// Typed bytecode register index within a JS frame's register file.
#[cfg_attr(not(test), allow(dead_code))]
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reg(pub u16);

#[cfg_attr(not(test), allow(dead_code))]
impl Reg {
    /// Returns the zero-based register slot index as `usize`.
    #[inline]
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl From<u16> for Reg {
    #[inline]
    fn from(value: u16) -> Self {
        Self(value)
    }
}

/// Fixed 72-byte (9-word) JS call frame header stored directly on [`JsStack`] at `fp + 0`.
///
/// Layout relative to `fp`:
/// - `fp - 1 - arg_slots .. fp - 2`: `args[arg_slots - 1] .. args[0]` (`args[i]` at `fp - 16 - i * 8`)
/// - `fp - 1`: `this` (`fp - 8`)
/// - `fp + 0 .. fp + 72`: `FrameHeader`
/// - `fp + 72 ..`: `registers[0 .. reg_count]`
#[repr(C)]
#[derive(Debug)]
pub struct FrameHeader {
    /// Pointer to the caller's `FrameHeader`, or null at an entry frame.
    pub caller_fp: Cell<*mut Self>,
    #[cfg(target_pointer_width = "32")]
    _caller_fp_pad: u32,
    /// Bytecode offset in the caller to resume at (or `0` for native callers).
    pub return_pc: Cell<u32>,
    /// Number of arguments actually passed by the caller.
    pub argc: Cell<u32>,
    /// Callee `FunctionObject` (or `undefined` for script/module entry frames).
    pub function: TracedValue,
    /// Active closure `ContextCell` (or `null` when none is allocated).
    pub context: TracedValue,
    /// Constructor `new.target` (or `undefined` for non-construct calls).
    pub new_target: TracedValue,
    /// Active `FeedbackVector` cell (or `undefined` prior to feedback allocation).
    pub feedback: TracedValue,
    /// Active bytecode / `CodeBlock` heap cell (or `undefined`).
    pub bytecode: TracedValue,
    /// Current bytecode program counter, flushed before any call, throw, or GC safepoint.
    pub pc: Cell<u32>,
    /// Bitflags describing frame mode (`CONSTRUCT`, `ENTRY`, `BASELINE`, `EXIT_EARLY`, ...).
    pub flags: Cell<FrameHeaderFlags>,
    /// Total number of argument slots allocated below `this` (`max(argc, formal_count)`).
    pub arg_slots: Cell<u32>,
    /// Number of register slots allocated immediately above `FrameHeader`.
    pub reg_count: Cell<u32>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl FrameHeader {
    /// Initializes a frame header from `init` and the enclosing `caller_fp`.
    #[inline]
    pub fn new(caller_fp: *mut Self, init: FrameHeaderInit) -> Self {
        Self {
            caller_fp: Cell::new(caller_fp),
            #[cfg(target_pointer_width = "32")]
            _caller_fp_pad: 0,
            return_pc: Cell::new(init.return_pc),
            argc: Cell::new(init.argc),
            function: init.function,
            context: init.context,
            new_target: init.new_target,
            feedback: init.feedback,
            bytecode: init.bytecode,
            pc: Cell::new(init.pc),
            flags: Cell::new(init.flags),
            arg_slots: Cell::new(init.arg_slots),
            reg_count: Cell::new(init.reg_count),
        }
    }

    /// Returns an empty entry-frame header with null `caller_fp` and all value slots `undefined`.
    #[allow(dead_code)]
    #[inline]
    #[must_use]
    pub fn empty_entry() -> Self {
        Self::new(ptr::null_mut(), FrameHeaderInit::default())
    }
}

const _: () = {
    assert!(size_of::<FrameHeader>() == FRAME_HEADER_SIZE);
    assert!(size_of::<FrameHeader>() == FRAME_HEADER_WORDS * size_of::<TracedValue>());
    assert!(align_of::<FrameHeader>() == CELL_ALIGN);
    assert!(offset_of!(FrameHeader, caller_fp) == FRAME_CALLER_FP_OFFSET);
    assert!(offset_of!(FrameHeader, return_pc) == FRAME_RETURN_PC_OFFSET);
    assert!(offset_of!(FrameHeader, argc) == FRAME_ARGC_OFFSET);
    assert!(offset_of!(FrameHeader, function) == FRAME_FUNCTION_OFFSET);
    assert!(offset_of!(FrameHeader, context) == FRAME_CONTEXT_OFFSET);
    assert!(offset_of!(FrameHeader, new_target) == FRAME_NEW_TARGET_OFFSET);
    assert!(offset_of!(FrameHeader, feedback) == FRAME_FEEDBACK_OFFSET);
    assert!(offset_of!(FrameHeader, bytecode) == FRAME_BYTECODE_OFFSET);
    assert!(offset_of!(FrameHeader, pc) == FRAME_PC_OFFSET);
    assert!(offset_of!(FrameHeader, flags) == FRAME_FLAGS_OFFSET);
    assert!(offset_of!(FrameHeader, arg_slots) == FRAME_ARG_SLOTS_OFFSET);
    assert!(offset_of!(FrameHeader, reg_count) == FRAME_REG_COUNT_OFFSET);
};
