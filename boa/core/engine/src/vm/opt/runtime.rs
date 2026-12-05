//! T2 execution boundary, `RuntimeFn` dispatch table, and exact deoptimization materializer
//! (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::ops::ControlFlow;
use std::ptr;

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{
    HOLE_BITS, JitContext, MAX_T2_SELF_RECURSION, RuntimeFn, Status, feedback_flags,
};
use boa_mir::lower::DeoptLayout;
use boa_mir::{ConstVal, DeoptReason, Dependency, FrameState, FsValue, Repr};

use crate::Context;
use crate::environments::Environment;
use crate::heap::TracedValue;
use crate::object::protectors::ProtectorKind;
use crate::object::shape::v2::TempRoot;
use crate::vm::CompletionRecord;
use crate::vm::baseline::code_cell::CodeCell;
use crate::vm::feedback::FeedbackVector;
use crate::vm::options::DeoptStress;
use crate::vm::sfi::SharedFunctionInfo;

use super::code::OptCode;
use super::emit_mem::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};
use super::graph::MAX_T2_ARGS;
use super::osr::OSR_BUF_LEN;

/// Maximum number of deoptimization buffer slots supported per exit point.
pub(super) const MAX_DEOPT_SLOTS: usize = 128;
/// Maximum deoptimizations before marking a function `NO_SPECULATION` to prevent deopt loops.
const MAX_DEOPTS_BEFORE_BAIL: u16 = 8;

/// Uniform C ABI entry signature emitted by `boa_mir::lower`.
pub(super) type T2EntryFn = unsafe extern "C" fn(*mut JitContext, *const u64, *mut u64) -> u32;

/// Execution context passed via `jcx: *mut JitContext` (`offset 0`) into compiled T2 machine code.
#[repr(C)]
pub(super) struct T2ExecCtx {
    pub(super) jcx: JitContext,
    pub(super) context: *mut Context,
    pub(super) last_deopt_id: u32,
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

extern "C" fn rt_t2_get_global_decl(jcx: *mut JitContext, idx_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx`; read-only access never triggers GC.
    let context = unsafe { &*(*jcx.cast::<T2ExecCtx>()).context };
    let Some(idx_i32) = RawValue::from_bits(idx_bits).as_i32() else {
        return HOLE_BITS;
    };
    let Ok(idx) = u32::try_from(idx_i32) else {
        return HOLE_BITS;
    };
    let env = context.vm.frame().realm.environment();
    if env.poisoned() {
        return HOLE_BITS;
    }
    env.get(idx)
        .map_or(HOLE_BITS, |v| TracedValue::from_js_value(v).to_bits())
}

pub(super) fn build_runtime_table() -> [*const u8; RuntimeFn::COUNT] {
    let mut table = [ptr::null::<u8>(); RuntimeFn::COUNT];
    table[RuntimeFn::Deoptimize.index()] = rt_t2_deoptimize as *const u8;
    table[RuntimeFn::WriteBarrier.index()] = rt_t2_write_barrier as *const u8;
    table[RuntimeFn::GetNamedGeneric.index()] = rt_t2_get_global_decl as *const u8;
    table
}

pub(super) fn dependencies_intact(context: &Context, deps: &[Dependency]) -> bool {
    let protectors = context.protectors();
    for &dep in deps {
        if let Dependency::Protector(pid) = dep {
            let kind = match pid.raw() {
                0 => ProtectorKind::NoElements,
                1 => ProtectorKind::ArraySpecies,
                2 => ProtectorKind::ArrayIterator,
                3 => ProtectorKind::TypedArrayLength,
                4 => ProtectorKind::RegExpExec,
                5 => ProtectorKind::StringIterator,
                6 => ProtectorKind::MapIterator,
                7 => ProtectorKind::SetIterator,
                8 => ProtectorKind::PromiseThen,
                9 => ProtectorKind::PromiseResolve,
                _ => return false,
            };
            if !protectors.is_intact(kind) {
                return false;
            }
        }
    }
    true
}

fn should_force_stress_deopt(stress: DeoptStress, opt: &OptCode) -> bool {
    match stress {
        DeoptStress::Off => false,
        DeoptStress::First => {
            let n = opt.stress_hits.get();
            opt.stress_hits.set(n.saturating_add(1));
            n == 0
        }
        DeoptStress::Random { seed, probability } => {
            let n = opt.stress_hits.get();
            opt.stress_hits.set(n.saturating_add(1));
            let mut x = seed.wrapping_add(u64::from(n).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^= x >> 31;
            #[allow(clippy::cast_precision_loss)]
            let unit = ((x >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
            unit < probability
        }
    }
}

fn env_chain_intact(
    context: &Context,
    uses_env_chain: bool,
    global_env_len: Option<usize>,
) -> (bool, bool) {
    if uses_env_chain || global_env_len.is_some() {
        let global = context.vm.frame().realm.environment();
        let clean = !global.poisoned()
            && context
                .vm
                .frame()
                .environments
                .current_declarative_ref(global)
                .is_some_and(|env| !env.with() && !env.poisoned());
        if !clean {
            return (false, false);
        }
    }
    if let Some(expected_len) = global_env_len {
        let env = context.vm.frame().realm.environment();
        let intact = env
            .kind()
            .as_global()
            .is_some_and(|g| g.bindings().borrow().len() == expected_len);
        if !intact {
            return (false, true);
        }
    }
    (true, false)
}

struct OptLaunch {
    entry_ptr: *const u8,
    const_pool_ptr: usize,
    inv_ptr: usize,
    max_args: usize,
    uses_this: bool,
    env_idx: Option<u32>,
    init_self_depth: u32,
}

fn validate_opt_launch(context: &Context, opt_cell: CellPtr) -> Option<OptLaunch> {
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(context.vm.frames.len());
    if avail <= usize::from(super::inline::MAX_INLINE_DEPTH) {
        return None;
    }
    // SAFETY: Caller roots `opt_cell` via `TempRoot`; read-only checks never trigger GC.
    unsafe {
        let opt = OptCode::from_cell(opt_cell);
        if opt.is_invalidated() {
            return None;
        }
        if !dependencies_intact(context, &opt.dependencies) {
            opt.invalidate();
            return None;
        }
        let (ok, invalidate) = env_chain_intact(context, opt.uses_env_chain, opt.global_env_len);
        if !ok {
            if invalidate {
                opt.invalidate();
            }
            return None;
        }
        if should_force_stress_deopt(context.jit_options().deopt_stress, opt) {
            return None;
        }
        let init_self_depth = MAX_T2_SELF_RECURSION
            .saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));
        Some(OptLaunch {
            entry_ptr: opt.entry_ptr(),
            const_pool_ptr: opt.const_pool_ptr(),
            inv_ptr: opt.invalidated_ptr(),
            max_args: opt.max_arg_count as usize,
            uses_this: opt.uses_this,
            env_idx: opt.env_stack_idx,
            init_self_depth,
        })
    }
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
    let launch = validate_opt_launch(context, opt_root.cell_ptr())?;

    let mut args_buf = [RawValue::UNDEFINED.to_bits(); ARGS_BUF_LEN];
    if !populate_t2_args(
        context,
        &mut args_buf,
        launch.max_args,
        launch.uses_this,
        launch.env_idx,
    ) {
        return None;
    }
    invoke_opt_code(context, &opt_root, &launch, args_buf.as_ptr(), false)
}

/// Executes the active top JS frame starting from a compiled T2 OSR loop entry.
pub(crate) fn execute_osr_frame(
    context: &mut Context,
    opt_cell: CellPtr,
) -> Option<ControlFlow<CompletionRecord>> {
    let opt_root = TempRoot::new(opt_cell);
    let launch = validate_opt_launch(context, opt_root.cell_ptr())?;
    let mut osr_buf = [RawValue::UNDEFINED.to_bits(); OSR_BUF_LEN];
    if !populate_osr_args(
        context,
        &mut osr_buf,
        launch.max_args,
        launch.uses_this,
        launch.env_idx,
    ) {
        return None;
    }
    invoke_opt_code(context, &opt_root, &launch, osr_buf.as_ptr(), true)
}

fn invoke_opt_code(
    context: &mut Context,
    opt_root: &TempRoot,
    launch: &OptLaunch,
    args_ptr: *const u64,
    is_osr: bool,
) -> Option<ControlFlow<CompletionRecord>> {
    let table = build_runtime_table();
    let mut deopt_buf = [0u64; MAX_DEOPT_SLOTS];
    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            runtime_table: table.as_ptr() as usize,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            const_pool: launch.const_pool_ptr,
            code_invalidated: launch.inv_ptr,
            self_depth: launch.init_self_depth,
            self_entry: if is_osr { 0 } else { launch.entry_ptr as usize },
            ..JitContext::default()
        },
        context: ptr::from_mut(context),
        last_deopt_id: u32::MAX,
    };

    let mut out_ret = RawValue::UNDEFINED.to_bits();
    // SAFETY: `launch.entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `exec_ctx`, `args_ptr`, and `out_ret` remain live for the duration of the call.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(launch.entry_ptr);
        func(&raw mut exec_ctx.jcx, args_ptr, &raw mut out_ret)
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
                is_osr,
            );
            None
        }
        _ => Some(context.handle_throw()),
    }
}

fn resolve_env_cell_bits(context: &Context, idx: u32) -> Option<u64> {
    let env = context.vm.frame().environments.get(idx as usize)?;
    let Environment::Declarative(decl) = env else {
        return None;
    };
    if decl.poisoned() {
        return None;
    }
    let ctx_cell = decl.context_cell()?;
    ctx_cell.to_raw_value().map(RawValue::to_bits)
}

fn populate_osr_args(
    context: &Context,
    osr_buf: &mut [u64; OSR_BUF_LEN],
    max_args: usize,
    uses_this: bool,
    env_idx: Option<u32>,
) -> bool {
    let frame = context.vm.frame();
    let reg_count = frame.code_block.register_count as usize;
    let slot_count = reg_count + 1;
    let needed = slot_count + 2 + max_args.min(MAX_T2_ARGS as usize);
    if needed > OSR_BUF_LEN {
        return false;
    }
    let rp = frame.rp as usize;
    for (i, dst) in osr_buf[..reg_count].iter_mut().enumerate() {
        *dst = context.vm.stack.get_slot(rp + i).to_bits();
    }
    osr_buf[reg_count] = context.vm.get_return_value_raw().to_bits();
    if uses_this {
        if !frame.has_this_value_cached() {
            return false;
        }
        osr_buf[slot_count] = context.vm.stack.get_slot(frame.this_index()).to_bits();
    }
    if let Some(idx) = env_idx {
        let Some(bits) = resolve_env_cell_bits(context, idx) else {
            return false;
        };
        osr_buf[slot_count + 1] = bits;
    }
    let raw_args = context.vm.stack.get_arguments_raw(frame);
    let copy_len = raw_args.len().min(max_args.min(MAX_T2_ARGS as usize));
    for (dst, src) in osr_buf[slot_count + 2..slot_count + 2 + copy_len]
        .iter_mut()
        .zip(&raw_args[..copy_len])
    {
        *dst = src.to_bits();
    }
    true
}

fn populate_t2_args(
    context: &Context,
    args_buf: &mut [u64; ARGS_BUF_LEN],
    max_args: usize,
    uses_this: bool,
    env_idx: Option<u32>,
) -> bool {
    let frame = context.vm.frame();
    if uses_this {
        if !frame.has_this_value_cached() {
            return false;
        }
        args_buf[usize::from(THIS_PARAM_IDX)] =
            context.vm.stack.get_slot(frame.this_index()).to_bits();
    }
    if let Some(idx) = env_idx {
        let Some(bits) = resolve_env_cell_bits(context, idx) else {
            return false;
        };
        args_buf[usize::from(ENV_PARAM_IDX)] = bits;
    }
    let raw_args = context.vm.stack.get_arguments_raw(frame);
    let copy_len = raw_args.len().min(max_args.min(MAX_T2_ARGS as usize));
    for (dst, src) in args_buf[..copy_len].iter_mut().zip(&raw_args[..copy_len]) {
        *dst = src.to_bits();
    }
    true
}

fn handle_t2_deopt(
    context: &mut Context,
    opt_cell: CellPtr,
    deopt_id: u32,
    deopt_buf: &[u64; MAX_DEOPT_SLOTS],
    is_osr: bool,
) {
    // SAFETY: `opt_cell` is rooted by caller's `TempRoot` and no GC runs while reading metadata.
    let (resume_pc, reason, materialized) = unsafe {
        let opt = OptCode::from_cell(opt_cell);
        let layout = &opt.deopt_layouts[deopt_id as usize];
        let reason = layout.reason;
        if !(is_osr && reason == DeoptReason::Unreached) {
            opt.invalidate();
        }
        let fs = &opt.frame_states[layout.fs.index()];
        let vals = materialize_frame_state(fs, layout, deopt_buf, &opt.const_pool);
        (fs.bytecode_offset, reason, vals)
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

    if is_osr && reason == DeoptReason::Unreached {
        return;
    }

    // Clear the invalidated optimized code so T1 collects fresh feedback before re-optimizing,
    // and permanently bail out to T1 if deoptimizations exceed `MAX_DEOPTS_BEFORE_BAIL`.
    if let Some(fb) = context.vm.frame().feedback.get() {
        if is_osr {
            FeedbackVector::set_osr_code(fb, None);
        } else {
            FeedbackVector::set_optimized_code(fb, None);
        }
        if let Some(sfi) = context.vm.frame().code_block.sfi.get() {
            if !is_osr
                && let Some(base_code) = SharedFunctionInfo::from_cell(sfi).baseline_code_cell()
            {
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
