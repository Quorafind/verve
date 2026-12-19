//! C-ABI state layout, status codes, and compile-time `offset_of!` assertions for regex JIT.

#![forbid(unsafe_code)]

/// Execution outcome returned by compiled native regex machine code.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum JitStatus {
    /// No match succeeded at the attempted starting offset.
    NoMatch = 0,
    /// Match succeeded; `match_start`, `match_end`, and `captures_ptr` hold the result.
    Matched = 1,
    /// Backtracking step budget (`steps_left`) was exhausted.
    StepLimit = 2,
    /// Explicit backtrack stack (`bt_cap`) was exhausted; caller falls back to the R1 VM.
    StackOverflow = 3,
}

impl JitStatus {
    /// Decodes a raw `u32` return status from machine code into a typed [`JitStatus`].
    #[must_use]
    pub(crate) const fn from_u32(code: u32) -> Self {
        match code {
            0 => Self::NoMatch,
            1 => Self::Matched,
            2 => Self::StepLimit,
            _ => Self::StackOverflow,
        }
    }
}

/// Unified `#[repr(C)]` state block passed by single pointer to native regex machine code.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct JitMatchState {
    /// Pointer to the input buffer (`*const u8` for Latin-1, cast `*const u16` for UTF-16).
    pub(crate) input_ptr: *const u8,
    /// Number of code units in the input buffer.
    pub(crate) input_len: usize,
    /// Candidate starting code-unit offset for this execution attempt.
    pub(crate) start_pos: usize,
    /// Recorded match start offset on [`JitStatus::Matched`].
    pub(crate) match_start: usize,
    /// Recorded match end offset on [`JitStatus::Matched`].
    pub(crate) match_end: usize,
    /// Mutable buffer of `2 * capture_count` `i64` slots (`-1` means unset).
    pub(crate) captures_ptr: *mut i64,
    /// Number of `i64` slots in `captures_ptr`.
    pub(crate) capture_slots: usize,
    /// Explicit off-CPU-stack backtracking buffer of `u64` words.
    pub(crate) bt_stack_ptr: *mut u64,
    /// Capacity of `bt_stack_ptr` in `u64` words.
    pub(crate) bt_cap: usize,
    /// Current stack depth in `u64` words (written back on exit).
    pub(crate) bt_sp: usize,
    /// Zero-width repetition progress mark buffer of `mark_count` `i64` entries.
    pub(crate) marks_ptr: *mut i64,
    /// Number of mark entries in `marks_ptr`.
    pub(crate) mark_count: usize,
    /// Remaining step budget; decremented on splits, jumps, and backtracks, written back on exit.
    pub(crate) steps_left: u64,
    /// Mirrors the returned [`JitStatus`] discriminant.
    pub(crate) status: u32,
    /// Optional flat `[start0, end0, start1, end1, ...]` output buffer for batched range scans.
    /// Null (with `batch_cap == 0`) selects standard single-match mode.
    pub(crate) batch_ptr: *mut usize,
    /// Maximum number of `(start, end)` pairs writable into `batch_ptr`.
    pub(crate) batch_cap: usize,
    /// Number of `(start, end)` pairs written into `batch_ptr` during this invocation.
    pub(crate) batch_len: usize,
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod offsets {
    use core::mem::offset_of;

    use super::{JitMatchState, JitStatus};

    const fn off(offset: usize) -> i32 {
        assert!(offset <= i32::MAX as usize, "ABI field offset exceeds i32");
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        {
            offset as i32
        }
    }

    pub(crate) const INPUT_PTR: i32 = off(offset_of!(JitMatchState, input_ptr));
    pub(crate) const INPUT_LEN: i32 = off(offset_of!(JitMatchState, input_len));
    pub(crate) const START_POS: i32 = off(offset_of!(JitMatchState, start_pos));
    pub(crate) const MATCH_START: i32 = off(offset_of!(JitMatchState, match_start));
    pub(crate) const MATCH_END: i32 = off(offset_of!(JitMatchState, match_end));
    pub(crate) const CAPTURES_PTR: i32 = off(offset_of!(JitMatchState, captures_ptr));
    pub(crate) const BT_STACK_PTR: i32 = off(offset_of!(JitMatchState, bt_stack_ptr));
    pub(crate) const BT_CAP: i32 = off(offset_of!(JitMatchState, bt_cap));
    pub(crate) const BT_SP: i32 = off(offset_of!(JitMatchState, bt_sp));
    pub(crate) const MARKS_PTR: i32 = off(offset_of!(JitMatchState, marks_ptr));
    pub(crate) const STEPS_LEFT: i32 = off(offset_of!(JitMatchState, steps_left));
    pub(crate) const STATUS: i32 = off(offset_of!(JitMatchState, status));
    pub(crate) const BATCH_PTR: i32 = off(offset_of!(JitMatchState, batch_ptr));
    pub(crate) const BATCH_CAP: i32 = off(offset_of!(JitMatchState, batch_cap));
    pub(crate) const BATCH_LEN: i32 = off(offset_of!(JitMatchState, batch_len));

    const _: () = {
        assert!(size_of::<usize>() == 8 && size_of::<*const u8>() == 8);
        assert!(INPUT_PTR == 0 && INPUT_LEN == 8 && START_POS == 16);
        assert!(MATCH_START == 24 && MATCH_END == 32 && CAPTURES_PTR == 40);
        assert!(offset_of!(JitMatchState, capture_slots) == 48);
        assert!(BT_STACK_PTR == 56 && BT_CAP == 64 && BT_SP == 72);
        assert!(MARKS_PTR == 80 && offset_of!(JitMatchState, mark_count) == 88);
        assert!(STEPS_LEFT == 96 && STATUS == 104);
        assert!(BATCH_PTR == 112 && BATCH_CAP == 120 && BATCH_LEN == 128);
        assert!(JitStatus::NoMatch as u32 == 0 && JitStatus::Matched as u32 == 1);
        assert!(JitStatus::StepLimit as u32 == 2 && JitStatus::StackOverflow as u32 == 3);
    };
}
