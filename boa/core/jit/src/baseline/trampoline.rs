//! Single entry/exit trampoline and runtime context shared across all T1 functions (J6-1/J6-6).
//!
//! This module is the sole `unsafe` boundary for calling compiled T1 machine code. Every T1
//! function uses the architecture's fixed frame prologue so native unwinding works identically for
//! normal entry, OSR entry, and catch-handler resume.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::offset_of;
use std::rc::Rc;

use boa_masm::exec::{ExecError, ExecRegion, LiveCode, UnwindSpec};

use boa_core::{Context, vm::CompletionRecord};

/// Exit status returned from compiled T1 machine code back to the Rust runtime loop.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum T1Exit {
    /// Helper completed normally; T1 continues at the next bytecode instruction.
    Continue = 0,
    /// Current JS frame popped (returned, yielded, or unwound by an uncaught exception).
    FrameExited = 1,
    /// Execution hit `ControlFlow::Break(CompletionRecord)` (stored in `T1RuntimeCtx::completion`).
    Break = 2,
    /// Current JS frame remains active, but `frame.pc` jumped (e.g. branch or caught exception).
    JumpPc = 3,
}

/// Fixed `#[repr(C)]` runtime context passed in callee-saved `R12` (`JCX`) into T1 machine code.
#[repr(C)]
pub(crate) struct T1RuntimeCtx {
    /// Active engine [`Context`] pointer (`offset 0`).
    pub(crate) context: *mut Context,
    /// Current frame's live `FeedbackVector` raw pointer, refreshed after every GC-capable helper
    /// (`offset 8`).
    pub(crate) fb_ptr: *mut u8,
    /// Current frame's fixed-address register base `registers[0]` (`offset 16`).
    pub(crate) js_fp: *mut u64,
    /// `vm.frames.len()` upon entering this T1 invocation (`offset 24`).
    pub(crate) frame_depth: usize,
    /// Target bytecode `pc` populated when returning [`T1Exit::JumpPc`] (`offset 32`).
    pub(crate) jump_pc: u32,
    /// Non-zero when a custom `loop_iteration_limit` or `BOA_GC_ZEAL` is active (`offset 36`).
    pub(crate) loop_limit_active: u8,
    /// Non-zero when the current JS frame is a constructor invocation (`offset 37`).
    pub(crate) is_construct: u8,
    /// Pointer to `context.vm.return_value` raw slot (`offset 40`).
    pub(crate) ret_val_ptr: *mut u64,
    /// Pointer to the current frame's first argument slot (`offset 48`).
    pub(crate) args_ptr: *const u64,
    /// Number of arguments passed to the current frame (`offset 56`).
    pub(crate) argc: u32,
    /// Current native T1-to-T1 inline call nesting depth (`offset 60`).
    pub(crate) native_depth: u32,
    /// Optional [`CompletionRecord`] populated when returning [`T1Exit::Break`].
    pub(crate) completion: Option<CompletionRecord>,
}

/// Byte offset of `T1RuntimeCtx::fb_ptr` loaded into `R14` after GC-capable runtime calls.
pub(crate) const RCTX_FB_PTR_OFFSET: i32 = offset_of!(T1RuntimeCtx, fb_ptr) as i32;
/// Byte offset of `T1RuntimeCtx::js_fp` loaded into `R13` after helpers that may shift `frame.rp`
/// (such as `RestParameterInit`).
pub(crate) const RCTX_JS_FP_OFFSET: i32 = offset_of!(T1RuntimeCtx, js_fp) as i32;
/// Byte offset of `T1RuntimeCtx::loop_limit_active` checked by inline `JumpLoop`.
pub(crate) const RCTX_LOOP_LIMIT_OFFSET: i32 = offset_of!(T1RuntimeCtx, loop_limit_active) as i32;
/// Byte offset of `T1RuntimeCtx::is_construct` checked by inline `CheckReturn`.
pub(crate) const RCTX_IS_CONSTRUCT_OFFSET: i32 = offset_of!(T1RuntimeCtx, is_construct) as i32;
/// Byte offset of `T1RuntimeCtx::ret_val_ptr` used by inline accumulator instructions.
pub(crate) const RCTX_RET_VAL_PTR_OFFSET: i32 = offset_of!(T1RuntimeCtx, ret_val_ptr) as i32;
/// Byte offset of `T1RuntimeCtx::args_ptr` used by inline `GetArgument`.
pub(crate) const RCTX_ARGS_PTR_OFFSET: i32 = offset_of!(T1RuntimeCtx, args_ptr) as i32;
/// Byte offset of `T1RuntimeCtx::argc` used by inline `GetArgument`.
pub(crate) const RCTX_ARGC_OFFSET: i32 = offset_of!(T1RuntimeCtx, argc) as i32;

const _: () = {
    assert!(offset_of!(T1RuntimeCtx, context) == 0);
    assert!(offset_of!(T1RuntimeCtx, fb_ptr) == 8);
    assert!(offset_of!(T1RuntimeCtx, js_fp) == 16);
    assert!(offset_of!(T1RuntimeCtx, frame_depth) == 24);
    assert!(offset_of!(T1RuntimeCtx, jump_pc) == 32);
    assert!(offset_of!(T1RuntimeCtx, loop_limit_active) == 36);
    assert!(offset_of!(T1RuntimeCtx, is_construct) == 37);
    assert!(offset_of!(T1RuntimeCtx, ret_val_ptr) == 40);
    assert!(offset_of!(T1RuntimeCtx, args_ptr) == 48);
    assert!(offset_of!(T1RuntimeCtx, argc) == 56);
    assert!(offset_of!(T1RuntimeCtx, native_depth) == 60);
};

/// Signature of the single generated x86-64 entry trampoline.
///
/// Arguments follow the host C ABI (`RCX, RDX, R8, R9` on Windows; `RDI, RSI, RDX, RCX` on SysV):
/// - `entry_fn`: start of the T1 `CodeCell` (offset 0, with fixed prologue)
/// - `resume_ptr`: `null` for normal entry at bytecode 0, or absolute native address for OSR/catch
/// - `rctx`: pointer to [`T1RuntimeCtx`] loaded into callee-saved `R12`
/// - `js_fp`: pointer to `registers[0]` loaded into callee-saved `R13`
///
/// `fb_ptr` is loaded from `[r12 + RCTX_FB_PTR_OFFSET]` into callee-saved `R14`.
type TrampolineFn = unsafe extern "C" fn(*const u8, *const u8, *mut T1RuntimeCtx, *mut u64) -> u32;

/// Compiled once per [`BaselineEngine`] and reused for every T1 entry.
#[derive(Debug)]
pub(crate) struct T1Trampoline {
    region: ExecRegion,
}

impl T1Trampoline {
    /// Emits and maps the native entry/exit trampoline.
    pub(crate) fn new(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        let bytes = super::backend::emit_trampoline_bytes()
            .map_err(|_| ExecError::MapFailed("trampoline assembly failed".into()))?;

        let region = ExecRegion::new(&bytes, live, None)?;
        Ok(Self { region })
    }

    /// Invokes a T1 compiled function at `entry_fn` (optionally resuming at `resume_ptr`).
    ///
    /// # Safety
    /// - `entry_fn` must point to offset 0 of a live T1 [`ExecRegion`] conforming to the T1 ABI.
    /// - `resume_ptr` must be either null or a valid instruction boundary inside `entry_fn`.
    /// - `rctx` must point to a valid [`T1RuntimeCtx`] whose `context` and `js_fp` remain live
    ///   for the duration of this call.
    #[inline]
    pub(crate) unsafe fn call(
        &self,
        entry_fn: *const u8,
        resume_ptr: *const u8,
        rctx: *mut T1RuntimeCtx,
        js_fp: *mut u64,
    ) -> u32 {
        let raw_ptr = self.region.as_ptr();
        // SAFETY: `self.region` holds verified x86-64 machine code matching `TrampolineFn`.
        let func: TrampolineFn = unsafe { core::mem::transmute(raw_ptr) };
        // SAFETY: Caller guarantees `entry_fn`, `resume_ptr`, `rctx`, and `js_fp` validity.
        unsafe { func(entry_fn, resume_ptr, rctx, js_fp) }
    }
}

/// Returns the matching [`UnwindSpec`] for every T1 function's fixed prologue.
#[inline]
#[must_use]
pub(crate) const fn t1_unwind_spec() -> UnwindSpec {
    UnwindSpec::for_fixed_prologue(super::backend::T1_FRAME_BYTES)
}
