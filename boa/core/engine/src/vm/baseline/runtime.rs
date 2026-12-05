//! `extern "C"` runtime helpers invoked from compiled T1 machine code (JIT v2 J6-1).
//!
//! Every helper receives `rctx: *mut T1RuntimeCtx` (`R12`), synchronizes `frame.pc`, executes the
//! exact same Rust semantics as T0, and refreshes `rctx.fb_ptr` before returning so moving GC
//! never leaves `R14` stale. Frame pushes (`CallReg`/`ConstructReg`) and pops (`Return`/`Yield`)
//! unwind straight back to the flat top-level interpreter loop (`O(1)` native stack depth).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::ops::ControlFlow;

use boa_heap::CellPtr;

use crate::Context;
use crate::heap::TracedValue;
use crate::vm::opcode::{Opcode, dispatch_opcode};

use boa_jit_abi::RawValue;

use super::trampoline::{T1Exit, T1RuntimeCtx};

/// Write-barrier helper called from compiled T1 `CacheIR` store stubs when writing a heap object
/// pointer into an existing cell (`OrdinaryObjectCell`, `SlotArrayCell`, or `ElementsCell`).
pub(crate) extern "C" fn rt_mark_dirty_cell(cell_ptr: *mut u8) {
    if let Some(cell) = CellPtr::from_addr(cell_ptr as usize) {
        boa_heap::mark_dirty_cell(cell);
    }
}

/// Slow-path register write invoked when a T1 IC load produces an external reference-counted leaf
/// (`String` / `Symbol` / `BigInt`). Retains one reference count and updates `dst` without GC.
pub(crate) extern "C" fn rt_store_cloned_raw(rctx_ptr: *mut T1RuntimeCtx, dst: u32, raw_bits: u64) {
    // SAFETY: `rctx_ptr` and `rctx.context` are live during T1 execution; `raw_bits` is a live
    // NaN-boxed value read from a rooted object/array slot with no GC in between.
    let context = unsafe { &mut *(*rctx_ptr).context };
    let val = TracedValue::clone_from_raw(RawValue::from_bits(raw_bits));
    context.vm.set_register_raw(dst as usize, val);
}

/// Slow-path register write invoked when overwriting a slot that currently holds an external
/// reference-counted leaf (`String` / `Symbol` / `BigInt`) with a non-RC `RawValue`.
pub(crate) extern "C" fn rt_store_non_rc_slot(
    rctx_ptr: *mut T1RuntimeCtx,
    dst: u32,
    raw_bits: u64,
) {
    // SAFETY: `rctx_ptr` and `rctx.context` are live during T1 execution; `raw_bits` is a non-RC
    // scalar or heap object bit pattern.
    let context = unsafe { &mut *(*rctx_ptr).context };
    let val = TracedValue::from_non_rc_bits(raw_bits);
    context.vm.set_register_raw(dst as usize, val);
}

/// Slow-path register-to-register move invoked when either `src` or the overwritten `dst` holds an
/// external reference-counted leaf (`String` / `Symbol` / `BigInt`).
pub(crate) extern "C" fn rt_move_slot(rctx_ptr: *mut T1RuntimeCtx, dst: u32, src: u32) {
    // SAFETY: `rctx_ptr` and `rctx.context` are live during T1 execution.
    let context = unsafe { &mut *(*rctx_ptr).context };
    let val = context.vm.get_register_slot(src as usize).clone();
    context.vm.set_register_raw(dst as usize, val);
}

/// Refreshes `rctx.fb_ptr` and `rctx.js_fp` from the active top frame after any helper call.
#[inline]
fn refresh_frame_ptrs(rctx: &mut T1RuntimeCtx, context: &Context) {
    let Some(frame) = context.vm.frames.last() else {
        rctx.fb_ptr = core::ptr::null_mut();
        return;
    };
    rctx.fb_ptr = frame
        .feedback
        .get()
        .map_or(core::ptr::null_mut(), CellPtr::as_ptr);
    rctx.js_fp = context.vm.stack.slot_raw_ptr(frame.rp as usize);
}

/// Executes any single bytecode instruction at `pc` using the canonical T0 dispatcher.
pub(crate) extern "C" fn rt_exec_opcode(
    rctx_ptr: *mut T1RuntimeCtx,
    pc: u32,
    expected_next_pc: u32,
) -> u32 {
    // SAFETY: T1 guarantees `rctx_ptr` and `rctx.context` point to the live active `Context`.
    let (rctx, context) = unsafe {
        let rctx = &mut *rctx_ptr;
        let context = &mut *rctx.context;
        (rctx, context)
    };

    let depth = rctx.frame_depth;
    debug_assert_eq!(context.vm.frames.len(), depth);

    let byte = context.vm.frame().code_block.bytecode.bytes[pc as usize];
    let opcode = Opcode::decode(byte);
    context.vm.frame_mut().pc = pc;

    let flow = dispatch_opcode(context, opcode, pc as usize);
    finish_helper_flow(rctx, context, depth, expected_next_pc, flow)
}

/// Finishes any T1 runtime helper by handling `Break`, zeal GC, frame pushes/pops (yielding back
/// to the flat top-level loop for `O(1)` native stack usage), and non-sequential `pc` changes.
pub(crate) fn finish_helper_flow(
    rctx: &mut T1RuntimeCtx,
    context: &mut Context,
    depth: usize,
    expected_next_pc: u32,
    flow: ControlFlow<crate::vm::CompletionRecord>,
) -> u32 {
    if let ControlFlow::Break(record) = flow {
        rctx.completion = Some(record);
        return T1Exit::Break as u32;
    }

    if context.heap.zeal().is_some() && context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }

    // Any frame push (`CallReg`/`ConstructReg`) or pop (`Return`/`Yield`/unwind) returns to the
    // flat outer loop so arbitrarily deep JS recursion uses O(1) native stack space.
    if context.vm.frames.len() != depth {
        if context.vm.jit_options.enabled {
            context.vm.jit_check_pending.set(true);
        }
        return T1Exit::FrameExited as u32;
    }

    refresh_frame_ptrs(rctx, context);

    let cur_pc = context.vm.frame().pc;
    if cur_pc != expected_next_pc {
        rctx.jump_pc = cur_pc;
        return T1Exit::JumpPc as u32;
    }

    T1Exit::Continue as u32
}
