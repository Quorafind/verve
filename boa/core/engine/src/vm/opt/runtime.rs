//! T2 execution boundary, `RuntimeFn` dispatch table, and exact deoptimization materializer
//! (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::ops::ControlFlow;
use std::ptr;

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{JitContext, RuntimeFn, Status, feedback_flags};
use boa_mir::lower::DeoptLayout;
use boa_mir::{ConstVal, FrameState, FsValue, Repr};

use crate::Context;
use crate::heap::TracedValue;
use crate::object::shape::v2::TempRoot;
use crate::vm::CompletionRecord;
use crate::vm::baseline::code_cell::CodeCell;
use crate::vm::feedback::FeedbackVector;
use crate::vm::sfi::SharedFunctionInfo;

use super::code::OptCode;
use super::graph::MAX_T2_ARGS;

/// Maximum number of deoptimization buffer slots supported per exit point.
const MAX_DEOPT_SLOTS: usize = 128;
/// Maximum deoptimizations before marking a function `NO_SPECULATION` to prevent deopt loops.
const MAX_DEOPTS_BEFORE_BAIL: u16 = 8;

/// Uniform C ABI entry signature emitted by `boa_mir::lower`.
type T2EntryFn = unsafe extern "C" fn(*mut JitContext, *const u64, *mut u64) -> u32;

/// Execution context passed via `jcx: *mut JitContext` (`offset 0`) into compiled T2 machine code.
#[repr(C)]
struct T2ExecCtx {
    jcx: JitContext,
    context: *mut Context,
    last_deopt_id: u32,
}

const _: () = assert!(core::mem::offset_of!(T2ExecCtx, jcx) == 0);

extern "C" fn rt_t2_deoptimize(jcx: *mut JitContext, deopt_id: u32) {
    // SAFETY: `jcx` points to offset `0` of the live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    exec.last_deopt_id = deopt_id;
}

extern "C" fn rt_t2_write_barrier(_jcx: *mut JitContext, owner_bits: u64, val_bits: u64) {
    let val = RawValue::from_bits(val_bits);
    if !val.is_object() {
        return;
    }
    if let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(owner_bits)) {
        boa_heap::mark_dirty_cell(cell);
    }
}

fn build_runtime_table() -> [*const u8; RuntimeFn::COUNT] {
    let mut table = [ptr::null::<u8>(); RuntimeFn::COUNT];
    table[RuntimeFn::Deoptimize.index()] = rt_t2_deoptimize as *const u8;
    table[RuntimeFn::WriteBarrier.index()] = rt_t2_write_barrier as *const u8;
    table
}

/// Executes the active top JS frame in compiled T2 machine code.
///
/// Returns `Some(ControlFlow)` when the frame completed (`Status::Ok`) or threw
/// (`Status::Exception`), and `None` when it deoptimized (`Status::Deopt`) so the caller resumes
/// seamlessly in T1/T0 from the exact materialized `FrameState`.
pub(crate) fn execute_opt_frame(
    context: &mut Context,
    opt_cell: CellPtr,
) -> Option<ControlFlow<CompletionRecord>> {
    let opt_root = TempRoot::new(opt_cell);
    // SAFETY: `opt_root` keeps `ManagedCell<OptCode>` rooted; no GC runs during pure T2 execution.
    let (entry_ptr, const_pool_ptr, inv_ptr, max_args) = unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        if opt.is_invalidated() {
            return None;
        }
        (
            opt.entry_ptr(),
            opt.const_pool_ptr(),
            opt.invalidated_ptr(),
            opt.max_arg_count as usize,
        )
    };

    let mut args_buf = [RawValue::UNDEFINED.to_bits(); MAX_T2_ARGS as usize];
    {
        let frame = context.vm.frame();
        let raw_args = context.vm.stack.get_arguments_raw(frame);
        let copy_len = raw_args.len().min(max_args.min(args_buf.len()));
        for (dst, src) in args_buf[..copy_len].iter_mut().zip(&raw_args[..copy_len]) {
            *dst = src.to_bits();
        }
    }

    let table = build_runtime_table();
    let mut deopt_buf = [0u64; MAX_DEOPT_SLOTS];
    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            runtime_table: table.as_ptr() as usize,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            const_pool: const_pool_ptr,
            code_invalidated: inv_ptr,
            ..JitContext::default()
        },
        context: ptr::from_mut(context),
        last_deopt_id: u32::MAX,
    };

    let mut out_ret = RawValue::UNDEFINED.to_bits();
    // SAFETY: `entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `exec_ctx`, `args_buf`, and `out_ret` remain live for the duration of the call.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(entry_ptr);
        func(&raw mut exec_ctx.jcx, args_buf.as_ptr(), &raw mut out_ret)
    };

    match status {
        x if x == Status::Ok as u32 => {
            let ret_val = TracedValue::clone_from_raw(RawValue::from_bits(out_ret));
            context.vm.set_return_value_raw(ret_val);
            Some(context.handle_return())
        }
        x if x == Status::Deopt as u32 => {
            handle_t2_deopt(
                context,
                opt_root.cell_ptr(),
                exec_ctx.last_deopt_id,
                &deopt_buf,
            );
            None
        }
        _ => Some(context.handle_throw()),
    }
}

fn handle_t2_deopt(
    context: &mut Context,
    opt_cell: CellPtr,
    deopt_id: u32,
    deopt_buf: &[u64; MAX_DEOPT_SLOTS],
) {
    // SAFETY: `opt_cell` is rooted by caller's `TempRoot` and no GC runs while reading metadata.
    let (resume_pc, materialized) = unsafe {
        let opt = OptCode::from_cell(opt_cell);
        opt.invalidate();
        let layout = &opt.deopt_layouts[deopt_id as usize];
        let fs = &opt.frame_states[layout.fs.index()];
        let vals = materialize_frame_state(fs, layout, deopt_buf, &opt.const_pool);
        (fs.bytecode_offset, vals)
    };

    let reg_count = context.vm.frame().code_block.register_count as usize;
    for (idx, raw) in materialized.iter().copied().enumerate() {
        let val = TracedValue::clone_from_raw(raw);
        if idx < reg_count {
            context.vm.set_register_raw(idx, val);
        } else if idx == reg_count {
            context.vm.set_return_value_raw(val);
        }
    }
    context.vm.frame_mut().pc = resume_pc;

    // Clear the invalidated optimized code so T1 collects fresh feedback before re-optimizing,
    // and permanently bail out to T1 if deoptimizations exceed `MAX_DEOPTS_BEFORE_BAIL`.
    if let Some(fb) = context.vm.frame().feedback.get() {
        FeedbackVector::set_optimized_code(fb, None);
        if let Some(sfi) = context.vm.frame().code_block.sfi.get() {
            if let Some(base_code) = SharedFunctionInfo::from_cell(sfi).baseline_code_cell() {
                CodeCell::set_opt_code(base_code, None);
            }
            if SharedFunctionInfo::increment_deopt_count(sfi) >= MAX_DEOPTS_BEFORE_BAIL {
                FeedbackVector::or_flags(fb, feedback_flags::NO_SPECULATION);
            }
        }
    }
}

fn materialize_frame_state(
    fs: &FrameState,
    layout: &DeoptLayout,
    deopt_buf: &[u64],
    const_pool: &[core::cell::Cell<RawValue>],
) -> Vec<RawValue> {
    let mut cursor = 0usize;
    let mut out = Vec::with_capacity(fs.registers.len());
    for &fv in &fs.registers {
        let raw = match fv {
            FsValue::Value(_) => {
                let bits = deopt_buf
                    .get(cursor)
                    .copied()
                    .unwrap_or(RawValue::UNDEFINED.to_bits());
                let repr = layout
                    .value_reprs
                    .get(cursor)
                    .copied()
                    .unwrap_or(Repr::Tagged);
                cursor += 1;
                decode_deopt_slot(bits, repr)
            }
            FsValue::Const(c) => decode_const_val(c, const_pool),
            FsValue::Undefined | FsValue::OptimizedOut | FsValue::Materialize(_) => {
                RawValue::UNDEFINED
            }
        };
        out.push(raw);
    }
    out
}

#[inline]
fn decode_deopt_slot(bits: u64, repr: Repr) -> RawValue {
    match repr {
        Repr::Tagged | Repr::Word => RawValue::from_bits(bits),
        Repr::Int32 =>
        {
            #[allow(clippy::cast_possible_truncation)]
            RawValue::from_i32((bits as u32).cast_signed())
        }
        Repr::Float64 => RawValue::from_f64(f64::from_bits(bits)),
        Repr::Bool => RawValue::from_bool(bits != 0),
    }
}

#[inline]
fn decode_const_val(c: ConstVal, const_pool: &[core::cell::Cell<RawValue>]) -> RawValue {
    match c {
        ConstVal::Undefined => RawValue::UNDEFINED,
        ConstVal::Null => RawValue::NULL,
        ConstVal::Hole => RawValue::HOLE,
        ConstVal::Bool(b) => RawValue::from_bool(b),
        ConstVal::Int32(n) => RawValue::from_i32(n),
        ConstVal::Float64(bits) => RawValue::from_f64(f64::from_bits(bits)),
        ConstVal::Word(w) => RawValue::from_bits(w),
        ConstVal::Heap(href) => const_pool
            .get(href.index())
            .map_or(RawValue::UNDEFINED, core::cell::Cell::get),
        ConstVal::Raw(r) => r,
    }
}
