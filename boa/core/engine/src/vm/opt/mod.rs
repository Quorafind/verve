//! T2 SSA optimizing compiler integration (`Bytecode + Feedback -> boa_mir -> Cranelift`)
//! (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(target_arch = "x86_64")]
pub(crate) mod code;
#[cfg(target_arch = "x86_64")]
mod graph;
#[cfg(target_arch = "x86_64")]
mod runtime;

use std::ops::ControlFlow;

use crate::Context;
use crate::vm::CompletionRecord;

#[cfg(target_arch = "x86_64")]
use {
    crate::heap::HeapBox,
    crate::object::shape::v2::TempRoot,
    crate::vm::CodeBlock,
    crate::vm::baseline::code_cell::CodeCell,
    crate::vm::feedback::FeedbackVector,
    crate::vm::options::TierMode,
    crate::vm::sfi::SharedFunctionInfo,
    boa_heap::{CellPtr, RawValue},
    boa_jit_abi::{TierState, feedback_flags},
    boa_masm::exec::ExecRegion,
    boa_mir::lower::{LowerOptions, OptLevel, lower_and_compile},
    boa_mir::pass::run_default_pipeline,
    code::OptCode,
    core::cell::Cell,
    std::rc::Rc,
    std::time::Instant,
};

/// Minimum function invocations before compiling T2 in default `TierMode::Tiered`.
#[cfg(target_arch = "x86_64")]
const T2_INVOCATION_THRESHOLD: u32 = 20;
/// Minimum loop/return profiler ticks before compiling T2 in default `TierMode::Tiered`.
#[cfg(target_arch = "x86_64")]
const T2_TICK_THRESHOLD: u16 = 8;
/// Maximum T2 compilation attempts per SFI before permanently sticking to T1.
#[cfg(target_arch = "x86_64")]
const MAX_OPT_ATTEMPTS: u16 = 10;

/// Attempts to execute the active top JS frame in compiled T2 optimized machine code.
///
/// Returns `None` when the frame should continue in T1/T0 (including after a T2 deoptimization).
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn try_enter_t2(
    _context: &mut Context,
    _base_code_cell: boa_heap::CellPtr,
) -> Option<ControlFlow<CompletionRecord>> {
    None
}

/// Attempts to execute the active top JS frame in compiled T2 optimized machine code.
///
/// Returns `None` when the frame should continue in T1/T0 (including after a T2 deoptimization).
#[cfg(target_arch = "x86_64")]
pub(crate) fn try_enter_t2(
    context: &mut Context,
    base_code_cell: CellPtr,
) -> Option<ControlFlow<CompletionRecord>> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || context.vm.baseline.is_unavailable()
        || context.vm.requests.is_some()
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
    {
        return None;
    }
    #[cfg(feature = "trace")]
    if context.vm.trace || context.vm.frame().code_block.traceable() {
        return None;
    }
    #[cfg(feature = "fuzz")]
    {
        return None;
    }

    let frame = context.vm.frame();
    if frame.pc != 0 || frame.construct() {
        return None;
    }
    let fb_cell = frame.feedback.get()?;

    if let Some(opt_cell) = FeedbackVector::optimized_code(fb_cell) {
        // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
        let valid = !unsafe { OptCode::from_cell(opt_cell) }.is_invalidated();
        if valid {
            context.vm.baseline.record_entry();
            return runtime::execute_opt_frame(context, opt_cell);
        }
        FeedbackVector::set_optimized_code(fb_cell, None);
    }

    let flags = FeedbackVector::flags(fb_cell);
    if (flags & (feedback_flags::T2_FAILED | feedback_flags::NO_SPECULATION)) != 0 {
        return None;
    }
    if !should_compile_t2(fb_cell, opts.tier) {
        return None;
    }

    let opt_cell = compile_and_install_t2(context, fb_cell, base_code_cell)?;
    context.vm.baseline.record_entry();
    runtime::execute_opt_frame(context, opt_cell)
}

#[cfg(target_arch = "x86_64")]
fn should_compile_t2(fb_cell: CellPtr, tier: TierMode) -> bool {
    if tier == TierMode::T2Eager {
        return true;
    }
    FeedbackVector::invocation_count(fb_cell) >= T2_INVOCATION_THRESHOLD
        || FeedbackVector::profiler_ticks(fb_cell) >= T2_TICK_THRESHOLD
}

#[cfg(target_arch = "x86_64")]
fn compile_and_install_t2(
    context: &mut Context,
    fb_cell: CellPtr,
    base_code_cell: CellPtr,
) -> Option<CellPtr> {
    let cb_cell = context.vm.frame().code_block.cell_ptr();
    let fb_root = TempRoot::new(fb_cell);
    let base_root = TempRoot::new(base_code_cell);

    // Ensure SFI exists so deopt/attempt counters are tracked across invocations.
    let sfi_cell = CodeBlock::shared_function_info_for_cell(cb_cell, &mut context.heap);
    let sfi_root = TempRoot::new(sfi_cell);

    if SharedFunctionInfo::increment_opt_attempts(sfi_root.cell_ptr()) > MAX_OPT_ATTEMPTS {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        return None;
    }

    let start = Instant::now();
    let cb = context.vm.frame().code_block.clone();
    let Some(mut built) = graph::build_mir_from_bytecode(&cb, Some(fb_root.cell_ptr())) else {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        return None;
    };
    let Some(opt) = lower_mir_to_opt_code(&mut built, &cb, context) else {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        return None;
    };

    let boxed = HeapBox::new_in(opt, &mut context.heap);
    let opt_ptr = boxed.cell_ptr();
    FeedbackVector::set_optimized_code(fb_root.cell_ptr(), Some(opt_ptr));
    CodeCell::set_opt_code(base_root.cell_ptr(), Some(opt_ptr));
    SharedFunctionInfo::set_tier(sfi_root.cell_ptr(), TierState::Optimized);
    context.vm.baseline.record_compiled(start.elapsed());
    Some(opt_ptr)
}

#[cfg(target_arch = "x86_64")]
fn lower_mir_to_opt_code(
    built: &mut graph::BuiltMir,
    cb: &CodeBlock,
    context: &Context,
) -> Option<OptCode> {
    run_default_pipeline(&mut built.func).ok()?;
    let lower_opts = LowerOptions {
        verify_mir: cfg!(debug_assertions),
        verify_clif: cfg!(debug_assertions),
        opt_level: OptLevel::Speed,
    };
    let output = lower_and_compile(&built.func, &lower_opts).ok()?;
    let live = Rc::clone(context.vm.baseline.live_code());
    let region = ExecRegion::new(&output.compiled.code, &live, None).ok()?;

    let const_pool: Box<[Cell<RawValue>]> = output
        .compiled
        .constants
        .iter()
        .map(|_| Cell::new(RawValue::UNDEFINED))
        .collect();
    let frame_states: Box<[_]> = built
        .func
        .frame_states
        .iter_enumerated()
        .map(|(_, fs)| fs.clone())
        .collect();
    Some(OptCode {
        region,
        const_pool,
        deopt_layouts: output.deopt_layouts.into_boxed_slice(),
        frame_states,
        register_count: cb.register_count,
        max_arg_count: built.max_arg_count,
        osr_pc: None,
        invalidated: Box::new(Cell::new(0)),
        dependencies: output.compiled.dependencies.into_boxed_slice(),
    })
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) fn diagnose_code_block(cb: &CodeBlock) -> Result<usize, String> {
    let bc = crate::vm::opcode::Bytecode {
        bytes: cb.bytecode.bytes.clone(),
    };
    let mut built = graph::build_mir_from_bytecode(cb, None).ok_or_else(|| {
        let mut ops = Vec::new();
        let mut pc = 0usize;
        while pc < cb.bytecode.bytes.len() {
            let op = crate::vm::opcode::Opcode::decode(cb.bytecode.bytes[pc]).as_str();
            let (_, next) = bc.next_instruction(pc);
            ops.push(format!("{pc}:{op}"));
            pc = next;
        }
        format!(
            "graph rejected (regs={}, handlers={}, ops={ops:?})",
            cb.register_count,
            cb.handlers.len()
        )
    })?;
    run_default_pipeline(&mut built.func).map_err(|e| format!("pipeline error: {e:?}"))?;
    let lower_opts = LowerOptions {
        verify_mir: true,
        verify_clif: true,
        opt_level: OptLevel::Speed,
    };
    let output =
        lower_and_compile(&built.func, &lower_opts).map_err(|e| format!("lower error: {e:?}"))?;
    Ok(output.compiled.code.len())
}
