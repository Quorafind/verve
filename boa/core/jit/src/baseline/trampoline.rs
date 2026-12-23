//! Single entry/exit trampoline and runtime context shared across all T1 functions (J6-1/J6-6).
//!
//! This module is the sole `unsafe` boundary for calling compiled T1 machine code. Every T1
//! function uses the architecture's fixed frame prologue so native unwinding works identically for
//! normal entry, OSR entry, and catch-handler resume.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::offset_of;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::sync::OnceLock;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_jit_abi::RuntimeFn;
use boa_masm::exec::UnwindSpec;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_masm::exec::{ExecError, StaticExecRegion};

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

/// Process-wide singleton holding the T1 entry trampoline, the T2 `CallGeneric` native call
/// trampoline, and all 18 T2 safepoint helper trampolines packed into a single W^X executable
/// page (`StaticExecRegion`), eliminating 20 per-context OS page mappings (80 KiB x64 / 320 KiB
/// Apple Silicon) and iTLB fragmentation across isolates, tabs, and workers.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[derive(Debug)]
pub(crate) struct SharedJitTrampolines {
    #[allow(dead_code)]
    region: StaticExecRegion,
    t1_entry: usize,
    t2_runtime_table: [usize; RuntimeFn::COUNT],
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
static SHARED_TRAMPOLINES: OnceLock<SharedJitTrampolines> = OnceLock::new();

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn pad_trap_16(buf: &mut Vec<u8>) {
    #[cfg(target_arch = "x86_64")]
    {
        while !buf.len().is_multiple_of(16) {
            buf.push(0xCC);
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        debug_assert!(buf.len().is_multiple_of(4));
        let brk = 0xD420_0000_u32.to_le_bytes();
        while !buf.len().is_multiple_of(16) {
            buf.extend_from_slice(&brk);
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
impl SharedJitTrampolines {
    /// Returns the process-wide shared trampoline page, lazily assembling and mapping it once.
    pub(crate) fn get_or_init() -> Result<&'static Self, ExecError> {
        if let Some(shared) = SHARED_TRAMPOLINES.get() {
            return Ok(shared);
        }
        let built = Self::build()?;
        Ok(SHARED_TRAMPOLINES.get_or_init(|| built))
    }

    fn build() -> Result<Self, ExecError> {
        use crate::opt::runtime::{
            T2_SAFEPOINT_TARGET_COUNT, build_runtime_table_direct,
            emit_t2_call_generic_trampoline_bytes, emit_t2_safepoint_trampoline_bytes,
            t2_safepoint_targets,
        };

        let mut image = Vec::with_capacity(4096);

        let t1_off = image.len();
        let t1_bytes = super::backend::emit_trampoline_bytes()
            .map_err(|_| ExecError::MapFailed("trampoline assembly failed".into()))?;
        image.extend_from_slice(&t1_bytes);
        pad_trap_16(&mut image);

        let call_generic_off = image.len();
        let call_bytes = emit_t2_call_generic_trampoline_bytes()?;
        image.extend_from_slice(&call_bytes);
        pad_trap_16(&mut image);

        let targets = t2_safepoint_targets();
        let mut target_offs = [(RuntimeFn::AllocSlow, 0usize); T2_SAFEPOINT_TARGET_COUNT];
        for (slot, (rf, addr)) in target_offs.iter_mut().zip(targets) {
            let off = image.len();
            let sf_bytes = emit_t2_safepoint_trampoline_bytes(addr as u64)?;
            image.extend_from_slice(&sf_bytes);
            pad_trap_16(&mut image);
            *slot = (rf, off);
        }

        let region = StaticExecRegion::new(&image)?;
        let base = region.as_ptr() as usize;

        let mut t2_runtime_table = build_runtime_table_direct();
        t2_runtime_table[RuntimeFn::CallGeneric.index()] = base + call_generic_off;
        for (rf, off) in target_offs {
            t2_runtime_table[rf.index()] = base + off;
        }

        Ok(Self {
            region,
            t1_entry: base + t1_off,
            t2_runtime_table,
        })
    }

    /// Invokes a T1 compiled function at `entry_fn` (optionally resuming at `resume_ptr`).
    ///
    /// # Safety
    /// - `entry_fn` must point to offset 0 of a live T1 [`boa_masm::exec::ExecRegion`] conforming
    ///   to the T1 ABI.
    /// - `resume_ptr` must be either null or a valid instruction boundary inside `entry_fn`.
    /// - `rctx` must point to a valid [`T1RuntimeCtx`] whose `context` and `js_fp` remain live
    ///   for the duration of this call.
    #[inline]
    pub(crate) unsafe fn call_t1(
        &self,
        entry_fn: *const u8,
        resume_ptr: *const u8,
        rctx: *mut T1RuntimeCtx,
        js_fp: *mut u64,
    ) -> u32 {
        let raw_ptr = self.t1_entry as *const u8;
        // SAFETY: `self.region` holds verified machine code matching `TrampolineFn`.
        let func: TrampolineFn = unsafe { core::mem::transmute(raw_ptr) };
        // SAFETY: Caller guarantees `entry_fn`, `resume_ptr`, `rctx`, and `js_fp` validity.
        unsafe { func(entry_fn, resume_ptr, rctx, js_fp) }
    }

    /// Returns a stable process-static pointer to the full T2 `RuntimeFn` dispatch table.
    #[inline]
    #[must_use]
    pub(crate) fn t2_runtime_table_ptr(&self) -> usize {
        self.t2_runtime_table.as_ptr() as usize
    }

    /// Returns the mapped byte size of the single shared trampoline region.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn mapped_len(&self) -> usize {
        self.region.mapped_len()
    }
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::SharedJitTrampolines;

    #[test]
    fn shared_trampolines_pack_into_single_process_page() {
        let a = SharedJitTrampolines::get_or_init().expect("shared trampolines map cleanly");
        let b = SharedJitTrampolines::get_or_init().expect("second lookup reuses singleton");
        assert!(std::ptr::eq(a, b));
        assert_eq!(a.t2_runtime_table_ptr(), b.t2_runtime_table_ptr());
        // All 20 trampolines (T1 + CallGeneric + 18 safepoint helpers) fit inside 1 OS page.
        assert!(
            a.mapped_len() <= 16384,
            "expected single shared page, got {} bytes",
            a.mapped_len()
        );
    }
}

/// Returns the matching [`UnwindSpec`] for every T1 function's fixed prologue.
#[inline]
#[must_use]
pub(crate) const fn t1_unwind_spec() -> UnwindSpec {
    UnwindSpec::for_fixed_prologue(super::backend::T1_FRAME_BYTES)
}
