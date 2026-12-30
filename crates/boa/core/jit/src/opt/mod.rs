//! T2 SSA optimizing compiler integration (`Bytecode + Feedback -> boa_mir -> Cranelift`)
//! (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod bg;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod code;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod deopt;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod direct;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod emit_call;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod emit_mem;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod for_of;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod graph;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod helpers;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod inline;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod native_call;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod osr;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod runtime;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod snapshot;

use std::ops::ControlFlow;

use boa_core::Context;
use boa_core::vm::CompletionRecord;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use crate::baseline::{
    code_cell::CodeCell,
    state::{jit_state, jit_state_mut},
};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use {
    boa_core::environments::DeclarativeEnvironment,
    boa_core::heap::{HeapBox, HeapOptCell},
    boa_core::object::shape::v2::TempRoot,
    boa_core::vm::CodeBlock,
    boa_core::vm::TierMode,
    boa_core::vm::feedback::FeedbackVector,
    boa_core::vm::sfi::SharedFunctionInfo,
    boa_heap::{CellPtr, RawValue},
    boa_jit_abi::{TierState, feedback_flags},
    boa_masm::exec::ExecRegion,
    boa_mir::lower::{FastRegExtra, LowerOptions, OptLevel, lower_and_compile},
    boa_mir::pass::run_default_pipeline,
    code::OptCode,
    core::cell::Cell,
    std::rc::Rc,
    std::time::Instant,
};

/// Minimum function invocations before compiling T2 in default `TierMode::Default`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const T2_INVOCATION_THRESHOLD: u32 = 48;
/// Minimum loop/return profiler ticks before compiling T2 in default `TierMode::Default`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const T2_TICK_THRESHOLD: u16 = 16;
/// Minimum profiler ticks before triggering T2 OSR at a hot loop header.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const T2_OSR_TICK_THRESHOLD: u16 = 12;
/// Maximum T2 compilation attempts per SFI before permanently sticking to T1.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const MAX_OPT_ATTEMPTS: u16 = 12;
/// Maximum concurrent OSR loop entries cached per function before refusing additional OSR compiles.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const MAX_OSR_ENTRIES: usize = 8;
/// Extra invocations/ticks allowed for `NeedsFeedback` warmup before bailing out on permanently
/// un-cacheable IC sites (e.g. unique-shape builtin prototypes).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const MAX_NEEDS_FB_INVOCATIONS: u32 = T2_INVOCATION_THRESHOLD + 96;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const MAX_NEEDS_FB_OSR_TICKS: u16 = T2_OSR_TICK_THRESHOLD + 16;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) fn opt_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("BOA_OPT_TRACE").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) fn format_cb_loc(cb: &CodeBlock) -> String {
    let name = cb.name().to_std_string_escaped();
    let name = if name.is_empty() {
        "<anon>".to_owned()
    } else {
        name
    };
    let path = cb.path().to_string();
    let short_path = path.rsplit('/').next().unwrap_or(&path);
    match cb.source_info.map().find(0) {
        Some(pos) => format!("{name} ({short_path}:{pos})"),
        None => format!("{name} ({short_path})"),
    }
}

/// Attempts to execute the active top JS frame in compiled T2 optimized machine code.
///
/// Returns `None` when the frame should continue in T1/T0 (including after a T2 deoptimization).
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn try_enter_t2(
    _context: &mut Context,
    _base_code_cell: Option<boa_heap::CellPtr>,
) -> Option<ControlFlow<CompletionRecord>> {
    None
}

/// Attempts to execute the active top JS frame in compiled T2 optimized machine code.
///
/// Returns `None` when the frame should continue in T1/T0 (including after a T2 deoptimization).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn try_enter_t2(
    context: &mut Context,
    base_code_cell: Option<CellPtr>,
) -> Option<ControlFlow<CompletionRecord>> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || jit_state(context).baseline.is_unavailable()
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
    {
        return None;
    }
    #[cfg(feature = "trace")]
    if context.vm.trace || context.vm.frame().code_block.traceable() {
        return None;
    }
    #[cfg(feature = "fuzz")]
    if context.instructions_remaining != usize::MAX {
        return None;
    }

    let base_code_cell = if jit_state(context).bg_opt.has_ready() {
        let base_root = base_code_cell.map(TempRoot::new);
        bg::poll_bg_compiles(context);
        base_root.as_ref().map(TempRoot::cell_ptr)
    } else {
        base_code_cell
    };

    let frame = context.vm.frame();
    if frame.pc != 0 || frame.construct() {
        return None;
    }
    let fb_cell = frame.feedback.get()?;

    if let Some(opt_cell) = FeedbackVector::optimized_code(fb_cell) {
        // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
        let valid = !unsafe { OptCode::from_cell(opt_cell) }.is_invalidated();
        if valid {
            jit_state_mut(context).baseline.record_t2_entry(false);
            return runtime::execute_opt_frame(context, opt_cell);
        }
        FeedbackVector::set_optimized_code(fb_cell, None);
    }

    let flags = FeedbackVector::flags(fb_cell);
    if (flags & feedback_flags::T2_QUEUED) != 0
        && frame.code_block.has_osr_rejected()
        && FeedbackVector::profiler_ticks(fb_cell) >= 128
    {
        let fb_root = TempRoot::new(fb_cell);
        bg::wait_and_poll_bg_compiles(context, std::time::Duration::from_millis(2));
        let fb_live = fb_root.cell_ptr();
        if let Some(opt_cell) = FeedbackVector::optimized_code(fb_live) {
            // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
            let valid = !unsafe { OptCode::from_cell(opt_cell) }.is_invalidated();
            if valid {
                jit_state_mut(context).baseline.record_t2_entry(false);
                return runtime::execute_opt_frame(context, opt_cell);
            }
            FeedbackVector::set_optimized_code(fb_live, None);
        }
        return None;
    }
    if (flags & feedback_flags::NO_SPECULATION) == 0
        && let Some(base) = base_code_cell
    {
        let cur_global = frame.realm.global_object_cell_ptr();
        if let Some(shared_opt) = try_reuse_shared_opt_code(base, cur_global) {
            FeedbackVector::set_optimized_code(fb_cell, Some(shared_opt));
            jit_state_mut(context).baseline.record_t2_entry(false);
            return runtime::execute_opt_frame(context, shared_opt);
        }
    }
    if (flags
        & (feedback_flags::T2_QUEUED | feedback_flags::T2_FAILED | feedback_flags::NO_SPECULATION))
        != 0
    {
        return None;
    }
    let sfi_opt = frame.code_block.sfi.get();
    let bc_len = frame.code_block.bytecode.bytes.len();
    let has_osr_rejected = frame.code_block.has_osr_rejected();
    if !should_compile_t2(fb_cell, sfi_opt, bc_len, has_osr_rejected, opts.tier) {
        return None;
    }

    let opt_cell = compile_and_install_t2(context, fb_cell, base_code_cell)?;
    jit_state_mut(context).baseline.record_t2_entry(false);
    runtime::execute_opt_frame(context, opt_cell)
}

/// 当前帧的函数槽可能不存在。仅在无 GC 的身份检查中使用该地址。
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn active_function_cell(context: &Context) -> Option<CellPtr> {
    let frame = context.vm.frames.last()?;
    context
        .vm
        .stack
        .get_slot_checked(frame.function_index())?
        .as_cell_ptr()
}

/// Returns a shareable whole-function `OptCode` anchored on `base_code_cell` if it is valid for
/// another closure instance of the same `SharedFunctionInfo` in `cur_global`'s realm.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
pub(super) fn try_reuse_shared_opt_code(
    base_code_cell: CellPtr,
    cur_global: CellPtr,
) -> Option<CellPtr> {
    let opt_cell = CodeCell::opt_code(base_code_cell)?;
    // SAFETY: `opt_cell` is strongly anchored in `CodeCell::opt_code`.
    let shareable = unsafe {
        let opt = OptCode::from_cell(opt_cell);
        !opt.is_invalidated()
            && opt.osr_pc.is_none()
            && opt.direct_call_ok
            && opt.global_env_len.is_none()
            && boa_heap::cell_ptr_from_raw_value(opt.expected_fn.get()).is_none()
            && (opt.fast.flags & code::OPT_FAST_OK) != 0
            && (opt.fast.flags & code::OPT_FAST_PIN_FN) == 0
            && opt.fast.realm_global.get().as_pointer_addr() == Some(cur_global.addr())
            && ((opt.env_stack_idx.is_none() && !opt.uses_env_chain)
                || (opt.fast.flags & code::OPT_FAST_TOP_CTX) != 0)
    };
    shareable.then_some(opt_cell)
}

/// Attempts to enter compiled T2 OSR machine code at the active frame's current loop header PC.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn try_enter_osr(
    _context: &mut Context,
    _from_backedge: bool,
) -> Option<ControlFlow<CompletionRecord>> {
    None
}

/// Attempts to enter compiled T2 OSR machine code at the active frame's current loop header PC.
///
/// When `from_backedge` is `false` (e.g. re-entering T1 after a call return), only already-compiled
/// OSR entries matching `frame.pc` are entered in `TierMode::Default`, avoiding spurious compile
/// attempts and false `OSR_FAILED` bailouts on non-loop-header PCs.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn try_enter_osr(
    context: &mut Context,
    from_backedge: bool,
) -> Option<ControlFlow<CompletionRecord>> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || jit_state(context).baseline.is_unavailable()
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
    {
        return None;
    }
    #[cfg(feature = "trace")]
    if context.vm.trace || context.vm.frame().code_block.traceable() {
        return None;
    }
    #[cfg(feature = "fuzz")]
    if context.instructions_remaining != usize::MAX {
        return None;
    }

    bg::poll_bg_compiles(context);

    let frame = context.vm.frame();
    let loop_pc = frame.pc;
    if loop_pc == 0 || frame.construct() {
        return None;
    }
    let fb_cell = frame.feedback.get()?;

    let mut valid_entries = 0usize;
    let mut has_enclosing_osr = false;
    let mut cur = FeedbackVector::osr_code(fb_cell);
    let mut new_head = cur;
    let mut head_pruned = false;
    let mut seen_valid = false;
    let mut steps = 0usize;
    while let Some(opt_cell) = cur {
        if steps >= MAX_OSR_ENTRIES * 2 {
            break;
        }
        steps += 1;
        // SAFETY: `opt_cell` is reachable from live `FeedbackVector::osr_code`.
        let (valid, pc, end_pc, next) = unsafe {
            let opt = OptCode::from_cell(opt_cell);
            (
                !opt.is_invalidated(),
                opt.osr_pc,
                opt.osr_end_pc,
                opt.next_osr_cell(),
            )
        };
        if valid {
            seen_valid = true;
            if pc == Some(loop_pc) {
                if head_pruned {
                    sync_osr_head(context, fb_cell, new_head);
                }
                jit_state_mut(context).baseline.record_t2_entry(true);
                let res = runtime::execute_osr_frame(context, opt_cell);
                if let Some(live_fb) = context.vm.frames.last().and_then(|f| f.feedback.get())
                    && FeedbackVector::optimized_code(live_fb).is_none()
                    && FeedbackVector::t2_retry_after_invoc(live_fb) > 0
                {
                    FeedbackVector::reset_budget(live_fb, 1);
                }
                return res;
            }
            if let Some(outer_pc) = pc
                && outer_pc < loop_pc
                && loop_pc <= end_pc
            {
                has_enclosing_osr = true;
            }
            valid_entries += 1;
        } else if !seen_valid {
            new_head = next;
            head_pruned = true;
        }
        cur = next;
    }
    if head_pruned {
        sync_osr_head(context, fb_cell, new_head);
    }
    // An enclosing outer loop already has valid compiled OSR code: skip compiling a redundant
    // inner OSR and arm the tiering budget so the very next outer back-edge enters it immediately.
    if has_enclosing_osr {
        FeedbackVector::reset_budget(fb_cell, 1);
        return None;
    }
    if valid_entries >= MAX_OSR_ENTRIES {
        return None;
    }

    let flags = FeedbackVector::flags(fb_cell);
    if context.vm.frame().code_block.is_osr_rejected(loop_pc) {
        // Once an OSR-rejected hot loop has accumulated plenty of backedges (so surrounding
        // outer loops and trailing code have warmed their feedback), pre-enqueue background
        // whole-function T2 so the very next invocation enters optimized code without cold deopts.
        let use_bg = opts.tier == TierMode::Default
            && !opts.t2_sync
            && opts.background
            && bg::bg_jit_enabled();
        let invocs = FeedbackVector::invocation_count(fb_cell);
        let retry_after = FeedbackVector::t2_retry_after_invoc(fb_cell);
        if from_backedge
            && use_bg
            && FeedbackVector::profiler_ticks(fb_cell) >= 64
            && (retry_after == 0 || invocs >= retry_after)
            && FeedbackVector::optimized_code(fb_cell).is_none()
            && (flags
                & (feedback_flags::T2_QUEUED
                    | feedback_flags::T2_FAILED
                    | feedback_flags::NO_SPECULATION))
                == 0
        {
            let sfi_opt = context.vm.frame().code_block.sfi.get();
            let deopts = sfi_opt.map_or(0, |s| SharedFunctionInfo::from_cell(s).deopt_count());
            if deopts == 0 {
                let base_code =
                    sfi_opt.and_then(|s| SharedFunctionInfo::from_cell(s).baseline_code_cell());
                let _ = compile_and_install_t2(context, fb_cell, base_code);
            }
        }
        return None;
    }
    if (flags
        & (feedback_flags::OSR_QUEUED
            | feedback_flags::OSR_FAILED
            | feedback_flags::NO_SPECULATION))
        != 0
    {
        return None;
    }
    if !from_backedge {
        if opts.tier != TierMode::T2Eager {
            return None;
        }
        if !osr::is_loop_header(&context.vm.frame().code_block, loop_pc) {
            return None;
        }
    }
    if opts.tier != TierMode::T2Eager {
        let cb = &context.vm.frame().code_block;
        let deopts = cb
            .sfi
            .get()
            .map_or(0, |s| SharedFunctionInfo::from_cell(s).deopt_count());
        let size_scale: u16 = if cb.bytecode.bytes.len() > 2048 { 2 } else { 1 };
        let backoff = 1u16 << deopts.min(3);
        let required_ticks = T2_OSR_TICK_THRESHOLD
            .saturating_mul(size_scale)
            .saturating_mul(backoff);
        if FeedbackVector::profiler_ticks(fb_cell) < required_ticks {
            return None;
        }
    }

    let opt_cell = compile_and_install_osr(context, fb_cell, loop_pc)?;
    jit_state_mut(context).baseline.record_t2_entry(true);
    runtime::execute_osr_frame(context, opt_cell)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn sync_osr_head(context: &Context, fb_cell: CellPtr, new_head: Option<CellPtr>) {
    FeedbackVector::set_osr_code(fb_cell, new_head);
    if let Some(sfi) = context.vm.frame().code_block.sfi.get()
        && let Some(base_code) = SharedFunctionInfo::from_cell(sfi).baseline_code_cell()
    {
        CodeCell::set_osr_code(base_code, new_head);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn should_compile_t2(
    fb_cell: CellPtr,
    sfi_opt: Option<CellPtr>,
    bc_len: usize,
    has_osr_rejected: bool,
    tier: TierMode,
) -> bool {
    if tier == TierMode::T2Eager {
        return true;
    }
    let invocs = FeedbackVector::invocation_count(fb_cell);
    let retry_after = FeedbackVector::t2_retry_after_invoc(fb_cell);
    if retry_after > 0 && invocs < retry_after {
        return false;
    }
    let deopts = sfi_opt.map_or(0, |s| SharedFunctionInfo::from_cell(s).deopt_count());
    let size_scale_u16: u16 = if bc_len > 2048 {
        4
    } else if bc_len > 1024 {
        2
    } else {
        1
    };
    let backoff_shift = deopts.saturating_sub(1).min(3);
    let backoff_u16 = (1u16 << backoff_shift).saturating_mul(size_scale_u16);
    let backoff_u32 = u32::from(backoff_u16);
    if invocs >= T2_INVOCATION_THRESHOLD.saturating_mul(backoff_u32) {
        return true;
    }
    let ticks = FeedbackVector::profiler_ticks(fb_cell);
    if ticks >= T2_TICK_THRESHOLD.saturating_mul(backoff_u16) {
        let enough_invocs = if deopts == 0 {
            FeedbackVector::osr_code(fb_cell).is_none()
                || has_osr_rejected
                || invocs >= 3
                || (ticks >= 64 && invocs >= 2)
        } else if deopts == 1 && (FeedbackVector::flags(fb_cell) & feedback_flags::OSR_FAILED) == 0
        {
            invocs >= 2
        } else {
            invocs >= 8u32.saturating_mul(backoff_u32)
        };
        return enough_invocs;
    }
    // Upgrade repeatedly-called loop-hot functions to whole-function T2 instead of repeatedly
    // entering OSR and deoptimizing at outer loop tails containing calls — but only before any
    // deopt/OSR bailout so unstable loops do not enter a rapid whole-function recompile loop.
    deopts == 0
        && (FeedbackVector::flags(fb_cell) & feedback_flags::OSR_FAILED) == 0
        && ticks >= T2_OSR_TICK_THRESHOLD.saturating_mul(size_scale_u16)
        && invocs >= 4u32.saturating_mul(u32::from(size_scale_u16))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn compile_and_install_t2(
    context: &mut Context,
    fb_cell: CellPtr,
    base_code_cell: Option<CellPtr>,
) -> Option<CellPtr> {
    let cb_cell = context.vm.frame().code_block.cell_ptr();
    let fb_root = TempRoot::new(fb_cell);
    let base_root = base_code_cell.map(TempRoot::new);

    // Ensure SFI and global declarative const validities exist before capturing raw `CellPtr`s
    // into `built.consts` (zero GC afterward).
    let sfi_cell = CodeBlock::shared_function_info_for_cell(cb_cell, &mut context.heap);
    let sfi_root = TempRoot::new(sfi_cell);
    let global_env = context.vm.frame().realm.environment().clone();
    DeclarativeEnvironment::ensure_global_const_validities(&global_env, &mut context.heap);
    ensure_frame_stack_const_validities(context);
    ensure_packed_array_shapes(context);

    let start = Instant::now();
    let cb = context.vm.frame().code_block.clone();
    let invocs = FeedbackVector::invocation_count(fb_root.cell_ptr());
    let ticks = FeedbackVector::profiler_ticks(fb_root.cell_ptr());
    let deopts = SharedFunctionInfo::from_cell(sfi_root.cell_ptr()).deopt_count();
    let warm_for_cold_deopt = if context.vm.jit_options.tier == TierMode::T2Eager {
        invocs >= 8 || ticks >= T2_OSR_TICK_THRESHOLD
    } else {
        invocs >= T2_INVOCATION_THRESHOLD || ticks >= T2_OSR_TICK_THRESHOLD
    };
    let built = match graph::build_mir_from_bytecode(
        context,
        &cb,
        Some(fb_root.cell_ptr()),
        warm_for_cold_deopt,
    ) {
        Ok(b) => b,
        Err(graph::BuildFailure::NeedsFeedback) => {
            if opt_trace_enabled() {
                eprintln!(
                    "[t2] kind=fn status=needs_fb bc={} total_us={} invocs={} ticks={} deopts={} fn={}",
                    cb.bytecode.bytes.len(),
                    start.elapsed().as_micros(),
                    invocs,
                    ticks,
                    deopts,
                    format_cb_loc(&cb)
                );
            }
            if invocs >= MAX_NEEDS_FB_INVOCATIONS {
                FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
            } else if context.vm.jit_options.tier != TierMode::T2Eager {
                let step = if context.vm.frame().pc == 0 {
                    if ticks >= 128 { 2 } else { 8 }
                } else {
                    1
                };
                FeedbackVector::set_t2_retry_after_invoc(
                    fb_root.cell_ptr(),
                    invocs.saturating_add(step),
                );
                if ticks >= 128 {
                    FeedbackVector::reset_budget(fb_root.cell_ptr(), 1);
                }
            }
            return None;
        }
        Err(graph::BuildFailure::Unsupported) => {
            if opt_trace_enabled() {
                eprintln!(
                    "[t2] kind=fn status=unsupported bc={} total_us={} invocs={} ticks={} deopts={} fn={}",
                    cb.bytecode.bytes.len(),
                    start.elapsed().as_micros(),
                    invocs,
                    ticks,
                    deopts,
                    format_cb_loc(&cb)
                );
            }
            FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
            jit_state_mut(context).baseline.record_t2_rejected();
            return None;
        }
    };
    let build_us = start.elapsed().as_micros();
    let mir_insts = built.func.insts.len();
    let mut meta = built.meta;
    let env_is_top_ctx = meta.env_stack_idx.is_some()
        && !meta.flags.has(OptMetaFlags::USES_NON_STACK_ENV)
        && !meta.flags.has(OptMetaFlags::USES_PARENT_ENV)
        && meta.global_env_len.is_none()
        && built.expected_fn.is_none()
        && !cb.has_function_scope()
        && active_function_cell(context).is_some_and(|fn_cell| {
            let Some(top_bits) = boa_core::object::cell::cell_function_context(fn_cell)
                .and_then(CellPtr::to_raw_value)
                .map(RawValue::to_bits)
            else {
                return false;
            };
            boa_core::object::cell::cell_function_direct_info(fn_cell, meta.env_stack_idx)
                .is_some_and(|(fn_global, env_clean, env_bits)| {
                    env_clean
                        && fn_global == context.vm.frame().realm.global_object_cell_ptr()
                        && env_bits == top_bits
                })
        });
    meta.flags = meta
        .flags
        .with(OptMetaFlags::ENV_IS_TOP_CTX, env_is_top_ctx);

    if SharedFunctionInfo::increment_opt_attempts(sfi_root.cell_ptr()) > MAX_OPT_ATTEMPTS {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    }

    let use_bg = context.vm.jit_options.tier == TierMode::Default
        && !context.vm.jit_options.t2_sync
        && context.vm.jit_options.background
        && bg::bg_jit_enabled();
    if use_bg {
        if !jit_state(context).bg_opt.can_enqueue() {
            return None;
        }
        let global_cell = context.vm.frame().realm.global_object().cell_ptr();
        let const_cells: Box<[Cell<RawValue>]> = built
            .consts
            .into_cells()
            .into_iter()
            .map(|c| bg::PendingBgJob::raw_or_null(Some(c)))
            .collect();
        let job_id = jit_state_mut(context).bg_opt.next_id();
        let job = bg::PendingBgJob {
            job_id,
            osr_pc: None,
            fb_cell: bg::PendingBgJob::raw_or_null(Some(fb_root.cell_ptr())),
            sfi_cell: bg::PendingBgJob::raw_or_null(Some(sfi_root.cell_ptr())),
            base_code_cell: bg::PendingBgJob::raw_or_null(
                base_root.as_ref().map(TempRoot::cell_ptr),
            ),
            global_cell: bg::PendingBgJob::raw_or_null(Some(global_cell)),
            expected_fn: bg::PendingBgJob::raw_or_null(built.expected_fn),
            cb,
            const_cells,
            meta,
            bc_len: context.vm.frame().code_block.bytecode.bytes.len(),
            mir_insts,
            build_us,
            invocs,
            ticks,
            deopts,
        };
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_QUEUED);
        jit_state_mut(context)
            .bg_opt
            .enqueue(job, built.func, default_lower_opts());
        return None;
    }

    let Some(compiled) = optimize_and_lower_mir(built.func, default_lower_opts()) else {
        if opt_trace_enabled() {
            eprintln!(
                "[t2] kind=fn status=lower_fail bc={} mir={} build_us={} total_us={} invocs={} ticks={} deopts={} fn={}",
                cb.bytecode.bytes.len(),
                mir_insts,
                build_us,
                start.elapsed().as_micros(),
                invocs,
                ticks,
                deopts,
                format_cb_loc(&cb)
            );
        }
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    };
    let pipe_us = compiled.pipe_us;
    let lower_us = compiled.lower_us;
    let Some((opt, const_cells, code_b, fast_reg)) = finalize_opt_code(
        compiled,
        |href| built.consts.resolve(href),
        &cb,
        meta,
        built.expected_fn.is_some(),
        context,
        None,
    ) else {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    };

    let global_cell = context.vm.frame().realm.global_object().cell_ptr();
    let opt_ptr = alloc_opt_code_in_heap(
        opt,
        const_cells,
        global_cell,
        built.expected_fn,
        &mut context.heap,
    );
    let opt_root = TempRoot::new(opt_ptr);
    let live_opt = opt_root.cell_ptr();
    FeedbackVector::set_t2_retry_after_invoc(fb_root.cell_ptr(), 0);
    FeedbackVector::set_optimized_code(fb_root.cell_ptr(), Some(live_opt));
    if let Some(base) = base_root.as_ref() {
        CodeCell::set_opt_code(base.cell_ptr(), Some(live_opt));
    }
    SharedFunctionInfo::set_tier(sfi_root.cell_ptr(), TierState::Optimized);
    let elapsed = start.elapsed();
    if opt_trace_enabled() {
        eprintln!(
            "[t2] kind=fn status=ok bc={} mir={} build_us={} pipe_us={} lower_us={} total_us={} code_b={} fast_reg={} invocs={} ticks={} deopts={} fn={}",
            cb.bytecode.bytes.len(),
            mir_insts,
            build_us,
            pipe_us,
            lower_us,
            elapsed.as_micros(),
            code_b,
            u8::from(fast_reg),
            invocs,
            ticks,
            deopts,
            format_cb_loc(&cb)
        );
    }
    jit_state_mut(context)
        .baseline
        .record_t2_compiled(elapsed, false);
    Some(live_opt)
}

/// Synchronously compiles and installs whole-function T2 for a warm small callback closure
/// (`bc_len <= 512`) invoked from a native batch loop (e.g. `RegExp.prototype[@@replace]`),
/// avoiding slow interpreter/T1 fallback while an async background job lags behind.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) fn compile_callee_t2_sync(
    context: &mut Context,
    callee_cell: CellPtr,
) -> Option<CellPtr> {
    use boa_core::object::cell::{
        cell_function_feedback_cell, cell_function_inline_info, cell_function_sfi,
    };
    use boa_core::vm::feedback::FeedbackCell;

    let callee_root = TempRoot::new(callee_cell);
    let cur_global = context.vm.frame().realm.global_object_cell_ptr();
    let (cb, fn_global, env_clean) = cell_function_inline_info(callee_root.cell_ptr())?;
    if fn_global != cur_global
        || !env_clean
        || !cb.is_ordinary()
        || cb.is_class_constructor()
        || cb.is_derived_constructor()
        || cb.bytecode.bytes.is_empty()
        || cb.bytecode.bytes.len() > 512
    {
        return None;
    }
    let fc_cell = cell_function_feedback_cell(callee_root.cell_ptr())?;
    let fb_cell = FeedbackCell::from_cell(fc_cell).vector()?;
    let flags = FeedbackVector::flags(fb_cell);
    if (flags
        & (feedback_flags::T2_QUEUED | feedback_flags::T2_FAILED | feedback_flags::NO_SPECULATION))
        != 0
    {
        return None;
    }
    if FeedbackVector::optimized_code(fb_cell).is_some() {
        return FeedbackVector::optimized_code(fb_cell);
    }
    let fb_root = TempRoot::new(fb_cell);
    let sfi_cell = cell_function_sfi(callee_root.cell_ptr()).unwrap_or_else(|| {
        CodeBlock::shared_function_info_for_cell(cb.cell_ptr(), &mut context.heap)
    });
    let sfi_root = TempRoot::new(sfi_cell);
    let base_root = SharedFunctionInfo::from_cell(sfi_root.cell_ptr())
        .baseline_code_cell()
        .map(TempRoot::new);

    let global_env = context.vm.frame().realm.environment().clone();
    DeclarativeEnvironment::ensure_global_const_validities(&global_env, &mut context.heap);
    ensure_packed_array_shapes(context);

    let start = Instant::now();
    let built = match graph::build_mir_from_bytecode_with_self(
        context,
        &cb,
        Some(fb_root.cell_ptr()),
        true,
        Some(callee_root.cell_ptr()),
    ) {
        Ok(b) => b,
        Err(graph::BuildFailure::NeedsFeedback) => {
            if opt_trace_enabled() {
                eprintln!(
                    "[t2] kind=fn_sync status=needs_fb bc={} total_us={} fn={}",
                    cb.bytecode.bytes.len(),
                    start.elapsed().as_micros(),
                    format_cb_loc(&cb)
                );
            }
            return None;
        }
        Err(graph::BuildFailure::Unsupported) => {
            if opt_trace_enabled() {
                eprintln!(
                    "[t2] kind=fn_sync status=unsupported bc={} total_us={} fn={}",
                    cb.bytecode.bytes.len(),
                    start.elapsed().as_micros(),
                    format_cb_loc(&cb)
                );
            }
            FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
            jit_state_mut(context).baseline.record_t2_rejected();
            return None;
        }
    };
    let mut meta = built.meta;
    let env_is_top_ctx = meta.env_stack_idx.is_some()
        && !meta.flags.has(OptMetaFlags::USES_NON_STACK_ENV)
        && !meta.flags.has(OptMetaFlags::USES_PARENT_ENV)
        && meta.global_env_len.is_none()
        && built.expected_fn.is_none()
        && !cb.has_function_scope()
        && {
            let fn_cell = callee_root.cell_ptr();
            boa_core::object::cell::cell_function_context(fn_cell)
                .and_then(CellPtr::to_raw_value)
                .map(RawValue::to_bits)
                .is_some_and(|top_bits| {
                    boa_core::object::cell::cell_function_direct_info(fn_cell, meta.env_stack_idx)
                        .is_some_and(|(fg, clean, env_bits)| {
                            clean && fg == cur_global && env_bits == top_bits
                        })
                })
        };
    meta.flags = meta
        .flags
        .with(OptMetaFlags::ENV_IS_TOP_CTX, env_is_top_ctx);

    if SharedFunctionInfo::increment_opt_attempts(sfi_root.cell_ptr()) > MAX_OPT_ATTEMPTS {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    }

    let Some(compiled) = optimize_and_lower_mir(built.func, default_lower_opts()) else {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    };
    let Some((opt, const_cells, _code_b, _fast_reg)) = finalize_opt_code(
        compiled,
        |href| built.consts.resolve(href),
        &cb,
        meta,
        built.expected_fn.is_some(),
        context,
        None,
    ) else {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::T2_FAILED);
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    };

    let global_cell = context.vm.frame().realm.global_object().cell_ptr();
    let opt_ptr = alloc_opt_code_in_heap(
        opt,
        const_cells,
        global_cell,
        built.expected_fn,
        &mut context.heap,
    );
    let opt_root = TempRoot::new(opt_ptr);
    let live_opt = opt_root.cell_ptr();
    FeedbackVector::set_t2_retry_after_invoc(fb_root.cell_ptr(), 0);
    FeedbackVector::set_optimized_code(fb_root.cell_ptr(), Some(live_opt));
    if let Some(base) = base_root.as_ref() {
        CodeCell::set_opt_code(base.cell_ptr(), Some(live_opt));
    }
    SharedFunctionInfo::set_tier(sfi_root.cell_ptr(), TierState::Optimized);
    jit_state_mut(context)
        .baseline
        .record_t2_compiled(start.elapsed(), false);
    Some(live_opt)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn compile_and_install_osr(
    context: &mut Context,
    fb_cell: CellPtr,
    loop_pc: u32,
) -> Option<CellPtr> {
    let cb_cell = context.vm.frame().code_block.cell_ptr();
    let fb_root = TempRoot::new(fb_cell);

    let sfi_cell = CodeBlock::shared_function_info_for_cell(cb_cell, &mut context.heap);
    let sfi_root = TempRoot::new(sfi_cell);
    let global_env = context.vm.frame().realm.environment().clone();
    DeclarativeEnvironment::ensure_global_const_validities(&global_env, &mut context.heap);
    ensure_frame_stack_const_validities(context);
    ensure_packed_array_shapes(context);

    let start = Instant::now();
    let cb = context.vm.frame().code_block.clone();
    let invocs = FeedbackVector::invocation_count(fb_root.cell_ptr());
    let ticks = FeedbackVector::profiler_ticks(fb_root.cell_ptr());
    let deopts = SharedFunctionInfo::from_cell(sfi_root.cell_ptr()).deopt_count();
    let warm_for_cold_deopt = context.vm.jit_options.tier != TierMode::T2Eager
        && (ticks >= T2_OSR_TICK_THRESHOLD + 2 || deopts >= 1);
    let built = match osr::build_osr_mir_from_bytecode(
        context,
        &cb,
        Some(fb_root.cell_ptr()),
        loop_pc,
        warm_for_cold_deopt,
    ) {
        Ok(b) => b,
        Err(graph::BuildFailure::NeedsFeedback) => {
            if opt_trace_enabled() {
                eprintln!(
                    "[t2] kind=osr status=needs_fb bc={} pc={} total_us={} invocs={} ticks={} deopts={} fn={}",
                    cb.bytecode.bytes.len(),
                    loop_pc,
                    start.elapsed().as_micros(),
                    invocs,
                    ticks,
                    deopts,
                    format_cb_loc(&cb)
                );
            }
            if FeedbackVector::profiler_ticks(fb_root.cell_ptr()) >= MAX_NEEDS_FB_OSR_TICKS {
                FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::OSR_FAILED);
            }
            return None;
        }
        Err(graph::BuildFailure::Unsupported) => {
            if opt_trace_enabled() {
                eprintln!(
                    "[t2] kind=osr status=unsupported bc={} pc={} total_us={} invocs={} ticks={} deopts={} fn={}",
                    cb.bytecode.bytes.len(),
                    loop_pc,
                    start.elapsed().as_micros(),
                    invocs,
                    ticks,
                    deopts,
                    format_cb_loc(&cb)
                );
            }
            // Record only this `loop_pc` as OSR-unsupported so subsequent hot loops in the same
            // function (e.g. a compute loop after a closure-creating setup loop) remain OSR-eligible.
            if cb.record_osr_rejected(loop_pc) {
                FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::OSR_FAILED);
            }
            let opts = context.vm.jit_options;
            let use_bg = opts.tier == TierMode::Default
                && !opts.t2_sync
                && opts.background
                && bg::bg_jit_enabled();
            let fb_live = fb_root.cell_ptr();
            let flags = FeedbackVector::flags(fb_live);
            let retry_after = FeedbackVector::t2_retry_after_invoc(fb_live);
            if use_bg
                && ticks >= 64
                && deopts == 0
                && (retry_after == 0 || invocs >= retry_after)
                && FeedbackVector::optimized_code(fb_live).is_none()
                && (flags
                    & (feedback_flags::T2_QUEUED
                        | feedback_flags::T2_FAILED
                        | feedback_flags::NO_SPECULATION))
                    == 0
            {
                let base_code =
                    SharedFunctionInfo::from_cell(sfi_root.cell_ptr()).baseline_code_cell();
                let _ = compile_and_install_t2(context, fb_live, base_code);
            }
            return None;
        }
    };
    let build_us = start.elapsed().as_micros();
    let mir_insts = built.func.insts.len();

    if SharedFunctionInfo::increment_opt_attempts(sfi_root.cell_ptr()) > MAX_OPT_ATTEMPTS {
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::OSR_FAILED);
        return None;
    }

    let use_bg = context.vm.jit_options.tier == TierMode::Default
        && !context.vm.jit_options.t2_sync
        && context.vm.jit_options.background
        && bg::bg_jit_enabled();
    if use_bg {
        if !jit_state(context).bg_opt.can_enqueue() {
            return None;
        }
        let global_cell = context.vm.frame().realm.global_object().cell_ptr();
        let const_cells: Box<[Cell<RawValue>]> = built
            .consts
            .into_cells()
            .into_iter()
            .map(|c| bg::PendingBgJob::raw_or_null(Some(c)))
            .collect();
        let job_id = jit_state_mut(context).bg_opt.next_id();
        let bc_len = cb.bytecode.bytes.len();
        let job = bg::PendingBgJob {
            job_id,
            osr_pc: Some(loop_pc),
            fb_cell: bg::PendingBgJob::raw_or_null(Some(fb_root.cell_ptr())),
            sfi_cell: bg::PendingBgJob::raw_or_null(Some(sfi_root.cell_ptr())),
            base_code_cell: Cell::new(RawValue::NULL),
            global_cell: bg::PendingBgJob::raw_or_null(Some(global_cell)),
            expected_fn: bg::PendingBgJob::raw_or_null(built.expected_fn),
            cb,
            const_cells,
            meta: built.meta,
            bc_len,
            mir_insts,
            build_us,
            invocs,
            ticks,
            deopts,
        };
        FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::OSR_QUEUED);
        jit_state_mut(context)
            .bg_opt
            .enqueue(job, built.func, default_lower_opts());
        return None;
    }

    let Some(compiled) = optimize_and_lower_mir(built.func, default_lower_opts()) else {
        if opt_trace_enabled() {
            eprintln!(
                "[t2] kind=osr status=lower_fail bc={} pc={} mir={} build_us={} total_us={} invocs={} ticks={} deopts={} fn={}",
                cb.bytecode.bytes.len(),
                loop_pc,
                mir_insts,
                build_us,
                start.elapsed().as_micros(),
                invocs,
                ticks,
                deopts,
                format_cb_loc(&cb)
            );
        }
        if cb.record_osr_rejected(loop_pc) {
            FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::OSR_FAILED);
        }
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    };
    let pipe_us = compiled.pipe_us;
    let lower_us = compiled.lower_us;
    let Some((opt, const_cells, code_b, fast_reg)) = finalize_opt_code(
        compiled,
        |href| built.consts.resolve(href),
        &cb,
        built.meta,
        built.expected_fn.is_some(),
        context,
        Some(loop_pc),
    ) else {
        if cb.record_osr_rejected(loop_pc) {
            FeedbackVector::or_flags(fb_root.cell_ptr(), feedback_flags::OSR_FAILED);
        }
        jit_state_mut(context).baseline.record_t2_rejected();
        return None;
    };

    // Root the current live OSR chain head across `alloc_opt_code_in_heap` (which may trigger GC).
    let mut old_head = FeedbackVector::osr_code(fb_root.cell_ptr());
    let mut skip = 0usize;
    while let Some(h) = old_head {
        if skip >= MAX_OSR_ENTRIES * 2 {
            old_head = None;
            break;
        }
        skip += 1;
        // SAFETY: `h` is reachable from live `FeedbackVector::osr_code`.
        let (valid, next) = unsafe {
            let o = OptCode::from_cell(h);
            (!o.is_invalidated(), o.next_osr_cell())
        };
        if valid {
            break;
        }
        old_head = next;
    }
    let old_head_root = old_head.map(TempRoot::new);

    let global_cell = context.vm.frame().realm.global_object().cell_ptr();
    let opt_ptr = alloc_opt_code_in_heap(
        opt,
        const_cells,
        global_cell,
        built.expected_fn,
        &mut context.heap,
    );
    let opt_root = TempRoot::new(opt_ptr);
    if let Some(prev) = old_head_root {
        // SAFETY: `opt_root` roots the newly allocated `OptCode`; `prev` is rooted across allocation.
        unsafe { OptCode::from_cell(opt_root.cell_ptr()) }
            .next_osr
            .set(prev.cell_ptr());
        boa_heap::mark_dirty_cell(opt_root.cell_ptr());
    }
    let live_opt = opt_root.cell_ptr();
    FeedbackVector::set_osr_code(fb_root.cell_ptr(), Some(live_opt));
    if let Some(base_cell) = SharedFunctionInfo::from_cell(sfi_root.cell_ptr()).baseline_code_cell()
    {
        CodeCell::set_osr_code(base_cell, Some(live_opt));
    }
    let elapsed = start.elapsed();
    if opt_trace_enabled() {
        eprintln!(
            "[t2] kind=osr status=ok bc={} pc={} mir={} build_us={} pipe_us={} lower_us={} total_us={} code_b={} fast_reg={} invocs={} ticks={} deopts={} fn={}",
            cb.bytecode.bytes.len(),
            loop_pc,
            mir_insts,
            build_us,
            pipe_us,
            lower_us,
            elapsed.as_micros(),
            code_b,
            u8::from(fast_reg),
            invocs,
            ticks,
            deopts,
            format_cb_loc(&cb)
        );
    }
    jit_state_mut(context)
        .baseline
        .record_t2_compiled(elapsed, true);
    Some(live_opt)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn ensure_packed_array_shapes(context: &mut Context) {
    use boa_core::object::shape::v2::ShapeCell;
    use boa_jit_abi::ElementsKind;
    let base = context.intrinsics().templates().array().shape().cell_ptr();
    let base_root = TempRoot::new(base);
    for kind in [
        ElementsKind::PackedInt32,
        ElementsKind::PackedNumber,
        ElementsKind::PackedAny,
    ] {
        let cur = base_root.cell_ptr();
        // SAFETY: `cur` is rooted by `base_root` and is a live `ShapeCell`.
        let exists = unsafe { ShapeCell::from_cell(cur) }
            .lookup_elements_kind_transition(kind)
            .is_some();
        if !exists {
            let _ = ShapeCell::transition_elements_kind_in(cur, kind, &mut context.heap);
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn ensure_frame_stack_const_validities(context: &mut Context) {
    let mut fn_envs = Vec::new();
    let mut mod_envs = Vec::new();
    {
        let envs = &context.vm.frame().environments;
        for idx in 0..envs.len() {
            if let Some(decl) = envs.get(idx).and_then(|e| e.as_declarative())
                && !decl.poisoned()
            {
                if decl.kind().as_function().is_some() {
                    fn_envs.push(decl.clone());
                } else if decl.kind().as_module().is_some() {
                    mod_envs.push(decl.clone());
                }
            }
        }
    }
    for decl in fn_envs {
        DeclarativeEnvironment::ensure_function_const_validities(&decl, &mut context.heap);
    }
    for decl in mod_envs {
        DeclarativeEnvironment::ensure_module_const_validities(&decl, &mut context.heap);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn alloc_opt_code_in_heap(
    opt: OptCode,
    const_cells: Vec<CellPtr>,
    global_cell: CellPtr,
    expected_fn: Option<CellPtr>,
    heap: &mut boa_heap::Heap,
) -> CellPtr {
    // Root every constant-pool heap cell across `HeapBox::new_in` so moving GC updates them live.
    let global_root = TempRoot::new(global_cell);
    let expected_fn_root = expected_fn.map(TempRoot::new);
    let const_roots: Vec<TempRoot> = const_cells.into_iter().map(TempRoot::new).collect();
    let boxed = HeapBox::new_in(opt, heap);
    let opt_ptr = boxed.cell_ptr();
    // SAFETY: `opt_ptr` is newly allocated and rooted via `boxed`; every root is live.
    unsafe {
        let opt_ref = OptCode::from_cell(opt_ptr);
        if let Some(raw) = global_root.cell_ptr().to_raw_value() {
            opt_ref.fast.realm_global.set(raw);
        }
        if let Some(fn_root) = expected_fn_root
            && let Some(raw) = fn_root.cell_ptr().to_raw_value()
        {
            opt_ref.expected_fn.set(raw);
            if (opt_ref.fast.flags & code::OPT_FAST_PIN_FN) != 0
                && (opt_ref.fast.flags & code::OPT_FAST_NEEDS_ENV) == 0
            {
                opt_ref.fast.cached_env_fn.set(raw);
            }
        }
        for (slot, root) in opt_ref.const_pool.iter().zip(&const_roots) {
            if let Some(raw) = root.cell_ptr().to_raw_value() {
                slot.set(raw);
            }
        }
    }
    boa_heap::mark_dirty_cell(opt_ptr);
    opt_ptr
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
const fn default_lower_opts() -> LowerOptions {
    LowerOptions {
        verify_mir: cfg!(debug_assertions),
        verify_clif: cfg!(debug_assertions),
        opt_level: OptLevel::Speed,
        inline_immix_wb: true,
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[allow(clippy::struct_excessive_bools)]
pub(super) struct MirEffectSummary {
    has_obj_alloc: bool,
    has_str_concat: bool,
    has_call_js: bool,
    has_other_side_effect: bool,
    may_gc: bool,
}

/// Pure-`Send` result of off-thread MIR optimization + Cranelift lowering.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) struct CompiledMirData {
    output: boa_mir::lower::LowerOutput,
    allocations: Vec<boa_mir::VirtualObject>,
    frame_states: Vec<boa_mir::FrameState>,
    try_exc_pcs: Vec<(u32, u32)>,
    binding_stacks: Vec<(u32, Box<[u32]>)>,
    effects: MirEffectSummary,
    pipe_us: u128,
    lower_us: u128,
}

/// Compact bitflags summarizing MIR-level function metadata shared across sync/bg T2 compilation.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[derive(Clone, Copy, Default)]
pub(super) struct OptMetaFlags(u8);

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
impl OptMetaFlags {
    pub(super) const USES_THIS: u8 = 1 << 0;
    pub(super) const USES_ENV_CHAIN: u8 = 1 << 1;
    pub(super) const PURE_READ_ONLY: u8 = 1 << 2;
    pub(super) const FOR_OF_HANDLERS: u8 = 1 << 3;
    pub(super) const ENV_IS_TOP_CTX: u8 = 1 << 4;
    pub(super) const USES_NON_STACK_ENV: u8 = 1 << 5;
    pub(super) const USES_PARENT_ENV: u8 = 1 << 6;

    #[inline]
    pub(super) const fn has(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    #[inline]
    pub(super) const fn with(self, bit: u8, enabled: bool) -> Self {
        if enabled {
            Self(self.0 | bit)
        } else {
            Self(self.0 & !bit)
        }
    }
}

/// Shared T2 compilation metadata passed from graph building through background queues to `OptCode`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) struct OptCompileMeta {
    pub(super) max_arg_count: u32,
    pub(super) flags: OptMetaFlags,
    pub(super) env_stack_idx: Option<u32>,
    pub(super) global_env_len: Option<usize>,
    pub(super) string_consts: Vec<boa_string::JsString>,
    pub(super) osr_end_pc: u32,
    pub(super) osr_enclosing_pc: Option<u32>,
    pub(super) osr_entry_for_of: bool,
    pub(super) iter_loop_count: u8,
    pub(super) for_in_mask: u16,
    pub(super) virtual_args: Option<(u16, u32)>,
}

/// Runs the MIR optimization pipeline and Cranelift lowering on a pure-`Send` [`boa_mir::Func`].
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) fn optimize_and_lower_mir(
    mut func: boa_mir::Func,
    lower_opts: LowerOptions,
) -> Option<CompiledMirData> {
    let pipe_start = Instant::now();
    if let Err(err) = run_default_pipeline(&mut func) {
        if opt_trace_enabled() {
            eprintln!("[t2] pipeline_err={err:?}");
        }
        return None;
    }
    fuse_string_add_chains(&mut func);
    let pipe_us = pipe_start.elapsed().as_micros();

    let lower_start = Instant::now();
    let output = match lower_and_compile(&func, &lower_opts) {
        Ok(out) => out,
        Err(err) => {
            if opt_trace_enabled() {
                eprintln!("[t2] lower_err={err:?}");
            }
            return None;
        }
    };
    let lower_us = lower_start.elapsed().as_micros();
    if output
        .deopt_layouts
        .iter()
        .any(|l| l.value_reprs.len().saturating_add(1) > runtime::MAX_DEOPT_SLOTS)
    {
        return None;
    }

    let mut has_obj_alloc = false;
    let mut has_str_concat = false;
    let mut has_call_js = false;
    let mut has_other_side_effect = false;
    let mut may_gc = false;
    for (_, inst) in func.insts.iter_enumerated() {
        match &inst.op {
            boa_mir::Op::Allocate(_, _) | boa_mir::Op::AllocElements(_, _) => {
                has_obj_alloc = true;
                may_gc = true;
            }
            boa_mir::Op::CallRuntime(
                boa_jit_abi::RuntimeFn::AddGeneric
                | boa_jit_abi::RuntimeFn::ConcatSlice
                | boa_jit_abi::RuntimeFn::AddChain,
                _,
            ) => {
                has_str_concat = true;
                may_gc = true;
            }
            boa_mir::Op::CallRuntime(
                boa_jit_abi::RuntimeFn::StringAppendOwned
                | boa_jit_abi::RuntimeFn::StringAppendChain
                | boa_jit_abi::RuntimeFn::RegExpExec
                | boa_jit_abi::RuntimeFn::StringSlice,
                _,
            ) => {
                has_str_concat = true;
                has_other_side_effect = true;
                may_gc = true;
            }
            boa_mir::Op::CallRuntime(
                boa_jit_abi::RuntimeFn::WriteBarrier
                | boa_jit_abi::RuntimeFn::Deoptimize
                | boa_jit_abi::RuntimeFn::StrictEq
                | boa_jit_abi::RuntimeFn::StringChar
                | boa_jit_abi::RuntimeFn::StringCmp
                | boa_jit_abi::RuntimeFn::ParseFloat
                | boa_jit_abi::RuntimeFn::ToNumber
                | boa_jit_abi::RuntimeFn::TypeOf
                | boa_jit_abi::RuntimeFn::GetActualArgc
                | boa_jit_abi::RuntimeFn::GetActualArg,
                _,
            ) => {}
            boa_mir::Op::CallRuntime(
                boa_jit_abi::RuntimeFn::MapGet
                | boa_jit_abi::RuntimeFn::MapHas
                | boa_jit_abi::RuntimeFn::MapDelete
                | boa_jit_abi::RuntimeFn::SetHas
                | boa_jit_abi::RuntimeFn::SetDelete
                | boa_jit_abi::RuntimeFn::WeakMapGet
                | boa_jit_abi::RuntimeFn::WeakMapHas
                | boa_jit_abi::RuntimeFn::WeakMapDelete,
                _,
            )
            | boa_mir::Op::StoreField(_, _, _, _, _)
            | boa_mir::Op::StoreFieldRc(_, _, _)
            | boa_mir::Op::StoreFieldChecked(_, _, _, _, _)
            | boa_mir::Op::StoreHeaderShape(_, _)
            | boa_mir::Op::StoreElement(_, _, _, _)
            | boa_mir::Op::StoreTypedElement(_, _, _, _)
            | boa_mir::Op::StoreTypedRaw(_, _, _, _) => has_other_side_effect = true,
            boa_mir::Op::CallJs(_, _, _) => {
                has_call_js = true;
                has_other_side_effect = true;
                may_gc = true;
            }
            boa_mir::Op::CallRuntime(_, _) | boa_mir::Op::CallNative(_, _, _) => {
                has_other_side_effect = true;
                may_gc = true;
            }
            _ => {}
        }
    }

    let allocations = func
        .allocations
        .iter_enumerated()
        .map(|(_, vobj)| vobj.clone())
        .collect();
    let frame_states = func
        .frame_states
        .iter_enumerated()
        .map(|(_, fs)| fs.clone())
        .collect();
    let try_exc_pcs = func
        .try_exc_pcs
        .iter()
        .map(|&(fs, pc)| (fs.raw(), pc))
        .collect();
    let binding_stacks = func
        .binding_stacks
        .iter()
        .map(|(fs, st)| (fs.raw(), st.clone()))
        .collect();
    Some(CompiledMirData {
        output,
        allocations,
        frame_states,
        try_exc_pcs,
        binding_stacks,
        effects: MirEffectSummary {
            has_obj_alloc,
            has_str_concat,
            has_call_js,
            has_other_side_effect,
            may_gc,
        },
        pipe_us,
        lower_us,
    })
}

/// Installs one completed background T2/OSR compilation on the main VM thread (Moving-GC safe).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn install_bg_compiled(context: &mut Context, job: bg::PendingBgJob, res: bg::BgCompileResult) {
    let install_start = Instant::now();
    let Some(fb_cell) = bg::PendingBgJob::cell_of(&job.fb_cell) else {
        return;
    };
    let Some(sfi_cell) = bg::PendingBgJob::cell_of(&job.sfi_cell) else {
        return;
    };
    let Some(global_cell) = bg::PendingBgJob::cell_of(&job.global_cell) else {
        return;
    };
    let expected_fn = bg::PendingBgJob::cell_of(&job.expected_fn);
    let base_code_cell = bg::PendingBgJob::cell_of(&job.base_code_cell);

    let queued_bit = if job.osr_pc.is_some() {
        feedback_flags::OSR_QUEUED
    } else {
        feedback_flags::T2_QUEUED
    };
    FeedbackVector::clear_flags(fb_cell, queued_bit);

    let flags = FeedbackVector::flags(fb_cell);
    let bail_mask = if job.osr_pc.is_some() {
        feedback_flags::OSR_FAILED | feedback_flags::NO_SPECULATION
    } else {
        feedback_flags::T2_FAILED | feedback_flags::NO_SPECULATION
    };
    if (flags & bail_mask) != 0 {
        return;
    }

    let Some(compiled) = res.compiled else {
        if let Some(loop_pc) = job.osr_pc {
            if job.cb.record_osr_rejected(loop_pc) {
                FeedbackVector::or_flags(fb_cell, feedback_flags::OSR_FAILED);
            }
        } else {
            FeedbackVector::or_flags(fb_cell, feedback_flags::T2_FAILED);
        }
        jit_state_mut(context).baseline.record_t2_rejected();
        if opt_trace_enabled() {
            eprintln!(
                "[t2] kind={} status=lower_fail bg_us={} bc={} mir={} build_us={} invocs={} ticks={} deopts={} fn={}",
                if job.osr_pc.is_some() { "osr" } else { "fn" },
                res.bg_us,
                job.bc_len,
                job.mir_insts,
                job.build_us,
                job.invocs,
                job.ticks,
                job.deopts,
                format_cb_loc(&job.cb)
            );
        }
        return;
    };

    let pipe_us = compiled.pipe_us;
    let lower_us = compiled.lower_us;
    let raw_consts = &job.const_cells;
    let Some((opt, const_cells, code_b, fast_reg)) = finalize_opt_code(
        compiled,
        |href| {
            raw_consts
                .get(href.index())
                .and_then(bg::PendingBgJob::cell_of)
        },
        &job.cb,
        job.meta,
        expected_fn.is_some(),
        context,
        job.osr_pc,
    ) else {
        if let Some(loop_pc) = job.osr_pc {
            if job.cb.record_osr_rejected(loop_pc) {
                FeedbackVector::or_flags(fb_cell, feedback_flags::OSR_FAILED);
            }
        } else {
            FeedbackVector::or_flags(fb_cell, feedback_flags::T2_FAILED);
        }
        jit_state_mut(context).baseline.record_t2_rejected();
        return;
    };

    // Root live VM cells across `alloc_opt_code_in_heap` (which may trigger moving GC).
    let fb_root = TempRoot::new(fb_cell);
    let sfi_root = TempRoot::new(sfi_cell);
    let base_root = base_code_cell.map(TempRoot::new);

    if let Some(loop_pc) = job.osr_pc {
        let mut old_head = FeedbackVector::osr_code(fb_root.cell_ptr());
        let mut skip = 0usize;
        while let Some(h) = old_head {
            if skip >= MAX_OSR_ENTRIES * 2 {
                old_head = None;
                break;
            }
            skip += 1;
            // SAFETY: `h` is reachable from live `FeedbackVector::osr_code`.
            let (valid, pc, next) = unsafe {
                let o = OptCode::from_cell(h);
                (!o.is_invalidated(), o.osr_pc, o.next_osr_cell())
            };
            if valid {
                if pc == Some(loop_pc) {
                    // Already installed for this loop PC.
                    return;
                }
                break;
            }
            old_head = next;
        }
        let old_head_root = old_head.map(TempRoot::new);
        let opt_ptr = alloc_opt_code_in_heap(
            opt,
            const_cells,
            global_cell,
            expected_fn,
            &mut context.heap,
        );
        let opt_root = TempRoot::new(opt_ptr);
        if let Some(prev) = old_head_root {
            // SAFETY: `opt_root` roots the newly allocated `OptCode`; `prev` is rooted across allocation.
            unsafe { OptCode::from_cell(opt_root.cell_ptr()) }
                .next_osr
                .set(prev.cell_ptr());
            boa_heap::mark_dirty_cell(opt_root.cell_ptr());
        }
        let live_opt = opt_root.cell_ptr();
        FeedbackVector::set_osr_code(fb_root.cell_ptr(), Some(live_opt));
        if let Some(base_cell) =
            SharedFunctionInfo::from_cell(sfi_root.cell_ptr()).baseline_code_cell()
        {
            CodeCell::set_osr_code(base_cell, Some(live_opt));
        }
    } else {
        let opt_ptr = alloc_opt_code_in_heap(
            opt,
            const_cells,
            global_cell,
            expected_fn,
            &mut context.heap,
        );
        let opt_root = TempRoot::new(opt_ptr);
        let base_cell = base_root
            .as_ref()
            .map(TempRoot::cell_ptr)
            .or_else(|| SharedFunctionInfo::from_cell(sfi_root.cell_ptr()).baseline_code_cell());
        let live_opt = opt_root.cell_ptr();
        FeedbackVector::set_t2_retry_after_invoc(fb_root.cell_ptr(), 0);
        FeedbackVector::set_optimized_code(fb_root.cell_ptr(), Some(live_opt));
        if let Some(base) = base_cell {
            CodeCell::set_opt_code(base, Some(live_opt));
        }
        SharedFunctionInfo::set_tier(sfi_root.cell_ptr(), TierState::Optimized);
    }

    let install_elapsed = install_start.elapsed();
    let main_us = job.build_us.saturating_add(install_elapsed.as_micros());
    if opt_trace_enabled() {
        eprintln!(
            "[t2] kind={} status=ok bg=1 bc={} mir={} build_us={} pipe_us={} lower_us={} bg_us={} install_us={} total_us={} code_b={} fast_reg={} invocs={} ticks={} deopts={} fn={}",
            if job.osr_pc.is_some() { "osr" } else { "fn" },
            job.bc_len,
            job.mir_insts,
            job.build_us,
            pipe_us,
            lower_us,
            res.bg_us,
            install_elapsed.as_micros(),
            main_us,
            code_b,
            u8::from(fast_reg),
            job.invocs,
            job.ticks,
            job.deopts,
            format_cb_loc(&job.cb)
        );
    }
    #[allow(clippy::cast_possible_truncation)]
    let main_dur = std::time::Duration::from_micros(main_us as u64);
    jit_state_mut(context)
        .baseline
        .record_t2_compiled(main_dur, job.osr_pc.is_some());
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn finalize_opt_code(
    compiled: CompiledMirData,
    resolve_const: impl Fn(boa_mir::HeapRef) -> Option<CellPtr>,
    cb: &CodeBlock,
    meta: OptCompileMeta,
    expected_fn_present: bool,
    context: &Context,
    osr_pc: Option<u32>,
) -> Option<(OptCode, Vec<CellPtr>, usize, bool)> {
    let output = compiled.output;
    let code_b = output.compiled.code.len();
    let has_fast_reg = output.fast_reg_offset.is_some();
    let baseline = &jit_state(context).baseline;
    baseline.sync_limits(&context.vm.jit_options);
    let live = Rc::clone(baseline.live_code());
    let region = ExecRegion::new(&output.compiled.code, &live, None).ok()?;

    let mut const_cells = Vec::with_capacity(output.compiled.constants.len());
    let mut href_to_pool: rustc_hash::FxHashMap<boa_mir::HeapRef, boa_mir::HeapRef> =
        rustc_hash::FxHashMap::default();
    for (idx, &href) in output.compiled.constants.iter().enumerate() {
        const_cells.push(resolve_const(href)?);
        let pool_ref = boa_mir::HeapRef::new(u32::try_from(idx).ok()?);
        href_to_pool.entry(href).or_insert(pool_ref);
    }
    let mut remap_href = |href: boa_mir::HeapRef| -> Option<boa_mir::HeapRef> {
        if let Some(&mapped) = href_to_pool.get(&href) {
            return Some(mapped);
        }
        let cell = resolve_const(href)?;
        let pool_ref = boa_mir::HeapRef::new(u32::try_from(const_cells.len()).ok()?);
        const_cells.push(cell);
        href_to_pool.insert(href, pool_ref);
        Some(pool_ref)
    };
    let mut allocations_vec = Vec::with_capacity(compiled.allocations.len());
    for mut cloned in compiled.allocations {
        cloned.shape = remap_href(cloned.shape)?;
        if let Some(boa_mir::FsValue::Const(boa_mir::ConstVal::Heap(ref mut h))) = cloned.existing {
            *h = remap_href(*h)?;
        }
        for fv in &mut cloned.fields {
            if let boa_mir::FsValue::Const(boa_mir::ConstVal::Heap(ref mut h)) = *fv {
                *h = remap_href(*h)?;
            }
        }
        allocations_vec.push(cloned);
    }
    let mut frame_states_vec = Vec::with_capacity(compiled.frame_states.len());
    for mut cloned in compiled.frame_states {
        if cloned.outer.is_some() {
            let mapped = remap_href(boa_mir::HeapRef::new(cloned.function.raw()))?;
            cloned.function = boa_mir::FunctionRef::new(mapped.raw());
        }
        if let boa_mir::FsValue::Const(boa_mir::ConstVal::Heap(ref mut h)) = cloned.this {
            *h = remap_href(*h)?;
        }
        if let boa_mir::FsValue::Const(boa_mir::ConstVal::Heap(ref mut h)) = cloned.context {
            *h = remap_href(*h)?;
        }
        for fv in cloned.args.iter_mut().chain(&mut cloned.registers) {
            if let boa_mir::FsValue::Const(boa_mir::ConstVal::Heap(ref mut h)) = *fv {
                *h = remap_href(*h)?;
            }
        }
        frame_states_vec.push(cloned);
    }
    let const_pool: Box<[Cell<RawValue>]> = (0..const_cells.len())
        .map(|_| Cell::new(RawValue::UNDEFINED))
        .collect();
    let frame_states = frame_states_vec.into_boxed_slice();
    let allocations = allocations_vec.into_boxed_slice();
    let mut safepoints: Vec<(u32, Box<[u32]>)> = output
        .compiled
        .safepoints
        .into_iter()
        .map(|(pc, offs, _)| (pc, offs))
        .collect();
    safepoints.sort_unstable_by_key(|(pc, _)| *pc);
    let is_strict = cb.strict();
    let MirEffectSummary {
        has_obj_alloc,
        has_str_concat,
        has_call_js,
        has_other_side_effect,
        may_gc,
    } = compiled.effects;
    // Include `has_call_js` so callers entering a native T2-to-T2 call tree refresh the TLAB
    // bump window once and share it across all nested native callees with zero per-call sync.
    let has_alloc = has_obj_alloc || has_str_concat || has_call_js;
    let meta_pure = meta.flags.has(OptMetaFlags::PURE_READ_ONLY);
    let uses_this = meta.flags.has(OptMetaFlags::USES_THIS);
    let uses_env_chain = meta.flags.has(OptMetaFlags::USES_ENV_CHAIN);
    let has_for_of_handlers = meta.flags.has(OptMetaFlags::FOR_OF_HANDLERS);
    let has_virtual_args = meta.virtual_args.is_some();
    let is_pure_read_only = meta_pure
        && !has_virtual_args
        && !has_obj_alloc
        && !has_str_concat
        && !has_other_side_effect;
    let is_pure_alloc_string = meta_pure
        && !has_virtual_args
        && has_str_concat
        && !has_obj_alloc
        && !has_other_side_effect;
    let direct_call_ok = osr_pc.is_none()
        && !(meta.iter_loop_count > 0 && !compiled.try_exc_pcs.is_empty())
        && cb.is_ordinary()
        && !cb.is_class_constructor()
        && !cb.is_derived_constructor()
        && !cb.in_class_field_initializer()
        && !cb.has_binding_identifier()
        && (!cb.has_function_scope() || meta.env_stack_idx.is_none())
        && !(uses_this && cb.this_mode == boa_core::builtins::function::ThisMode::Lexical);
    let mut dep_protector_mask = 0u16;
    let mut unknown_protector = false;
    for &dep in &output.compiled.dependencies {
        if let boa_mir::Dependency::Protector(pid) = dep {
            if usize::from(pid.raw()) < boa_core::object::protectors::PROTECTOR_COUNT {
                dep_protector_mask |= 1u16 << pid.raw();
            } else {
                unknown_protector = true;
            }
        }
    }
    let invalidated = Box::new(Cell::new(0u8));
    let source_info = Box::new(cb.source_info.clone());
    let entry_ptr = region.as_ptr() as usize;
    let (fast_reg_entry, fast_reg_extra) = match output.fast_reg_offset {
        Some((off, extra)) => (entry_ptr + off as usize, extra),
        None => (0, FastRegExtra::None),
    };
    let const_pool_ptr = if const_pool.is_empty() {
        0
    } else {
        const_pool.as_ptr() as usize
    };
    let inv_ptr = core::ptr::from_ref(invalidated.as_ref()) as usize;
    let source_info_ptr = core::ptr::from_ref(source_info.as_ref()) as usize;
    let mut fast_flags = 0u32;
    // 原生跳板与调用者共用执行上下文，通用迭代器在此处必须退优化。
    // 遇过退优化的迭代循环改用自带迭代器状态的直接调用，保留稳定数组的快路径。
    let needs_iter_context = meta.iter_loop_count != 0
        && cb
            .sfi
            .get()
            .is_some_and(|sfi| SharedFunctionInfo::from_cell(sfi).deopt_count() != 0);
    if direct_call_ok && !needs_iter_context && meta.global_env_len.is_none() && !unknown_protector
    {
        fast_flags |= code::OPT_FAST_OK;
    }
    if has_for_of_handlers {
        fast_flags |= code::OPT_FAST_FOR_OF;
    }
    if meta.env_stack_idx.is_some() || uses_env_chain {
        fast_flags |= code::OPT_FAST_NEEDS_ENV;
    }
    if uses_this && !is_strict {
        fast_flags |= code::OPT_FAST_SLOPPY_THIS;
    }
    if expected_fn_present {
        fast_flags |= code::OPT_FAST_PIN_FN;
    }
    if meta.flags.has(OptMetaFlags::ENV_IS_TOP_CTX)
        && (fast_flags & code::OPT_FAST_OK) != 0
        && (fast_flags & code::OPT_FAST_PIN_FN) == 0
    {
        fast_flags |= code::OPT_FAST_TOP_CTX;
    }
    if fast_reg_entry != 0
        && !has_virtual_args
        && !may_gc
        && !has_alloc
        && (fast_flags & code::OPT_FAST_OK) != 0
    {
        fast_flags |= code::OPT_FAST_REG;
        match fast_reg_extra {
            FastRegExtra::Env => fast_flags |= code::OPT_FAST_REG_ENV,
            FastRegExtra::This => fast_flags |= code::OPT_FAST_REG_THIS,
            FastRegExtra::EnvAndThis => {
                fast_flags |= code::OPT_FAST_REG_ENV | code::OPT_FAST_REG_THIS;
            }
            FastRegExtra::None => {}
        }
    }
    #[allow(clippy::cast_possible_truncation)]
    let clamped_max_args = meta.max_arg_count.min(graph::MAX_T2_ARGS) as u16;
    let fast = code::OptFastHeader {
        entry_ptr,
        const_pool_ptr,
        inv_ptr,
        realm_global: Cell::new(RawValue::UNDEFINED),
        cached_env_fn: Cell::new(RawValue::NULL),
        cached_env_ctx: Cell::new(RawValue::UNDEFINED),
        flags: fast_flags,
        dep_protector_mask,
        max_arg_count: clamped_max_args,
        source_info_ptr,
    };
    Some((
        OptCode {
            fast,
            region,
            const_pool,
            string_consts: meta.string_consts.into_boxed_slice(),
            expected_fn: Cell::new(RawValue::NULL),
            deopt_layouts: output.deopt_layouts.into_boxed_slice(),
            frame_states,
            allocations,
            safepoints: safepoints.into_boxed_slice(),
            register_count: cb.register_count,
            max_arg_count: meta.max_arg_count,
            uses_this,
            uses_env_chain,
            is_pure_read_only,
            is_pure_alloc_string,
            is_strict,
            direct_call_ok,
            has_alloc,
            may_gc,
            has_for_of_handlers,
            iter_loop_count: meta.iter_loop_count,
            for_in_mask: meta.for_in_mask,
            virtual_args: meta.virtual_args,
            osr_entry_for_of: meta.osr_entry_for_of,
            env_stack_idx: meta.env_stack_idx,
            global_env_len: meta.global_env_len,
            osr_pc,
            osr_end_pc: meta.osr_end_pc,
            osr_enclosing_pc: meta.osr_enclosing_pc,
            next_osr: HeapOptCell::none(),
            invalidated,
            source_info,
            stress_hits: Cell::new(0),
            fast_reg_entry,
            fast_reg_extra,
            dependencies: output.compiled.dependencies.into_boxed_slice(),
            try_exc_pcs: compiled.try_exc_pcs.into_boxed_slice(),
            binding_stacks: compiled.binding_stacks.into_boxed_slice(),
        },
        const_cells,
        code_b,
        has_fast_reg,
    ))
}

/// Fuses intra-block left-associative string `AddGeneric` chains (`'s' + a + '-' + i`) into a
/// single `RuntimeFn::AddChain` call, and fuses `s += (a + b + ...)` into
/// `RuntimeFn::StringAppendChain`, preserving exact JS evaluation and exception order.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn fuse_string_add_chains(func: &mut boa_mir::Func) {
    use boa_jit_abi::RuntimeFn;
    use boa_mir::{FsValue, Op, TypeSet};

    const MAX_CHAIN_PARTS: usize = 64;

    let mut uses = vec![0u32; func.values.len()];
    let mut visited_fs = vec![false; func.frame_states.len()];
    let mut visited_alloc = vec![false; func.allocations.len()];
    let mark_fs = |root: boa_mir::FsId,
                   uses: &mut [u32],
                   visited_fs: &mut [bool],
                   visited_alloc: &mut [bool]| {
        let mut cur = Some(root);
        while let Some(fs_id) = cur {
            if visited_fs[fs_id.index()] {
                break;
            }
            visited_fs[fs_id.index()] = true;
            let fs = &func.frame_states[fs_id];
            let mut work_alloc = Vec::new();
            fs.visit_values(|fv| match fv {
                FsValue::Value(v) => uses[v.index()] = uses[v.index()].saturating_add(1),
                FsValue::Materialize(aid) => work_alloc.push(aid),
                _ => {}
            });
            while let Some(aid) = work_alloc.pop() {
                if visited_alloc[aid.index()] {
                    continue;
                }
                visited_alloc[aid.index()] = true;
                func.allocations[aid].visit_values(|fv| match fv {
                    FsValue::Value(v) => uses[v.index()] = uses[v.index()].saturating_add(1),
                    FsValue::Materialize(nested) => work_alloc.push(nested),
                    _ => {}
                });
            }
            cur = fs.outer;
        }
    };
    for (_, blk) in func.blocks.iter_enumerated() {
        for &iid in &blk.insts {
            func.insts[iid].op.visit_operands(|v| {
                uses[v.index()] = uses[v.index()].saturating_add(1);
            });
            if let Some(fs_id) = func.insts[iid].fs {
                mark_fs(fs_id, &mut uses, &mut visited_fs, &mut visited_alloc);
            }
        }
        blk.term.visit_operands(|v| {
            uses[v.index()] = uses[v.index()].saturating_add(1);
        });
        if let boa_mir::Terminator::Deopt { fs, .. } = blk.term {
            mark_fs(fs, &mut uses, &mut visited_fs, &mut visited_alloc);
        }
    }

    let mut any_fused = false;
    let block_ids: Vec<_> = func.blocks.iter_enumerated().map(|(bid, _)| bid).collect();
    for bid in block_ids {
        let insts = func.blocks[bid].insts.clone();
        if insts.len() < 2 {
            continue;
        }
        let mut dead = vec![false; insts.len()];
        for k in 0..insts.len() {
            if dead[k] {
                continue;
            }
            let iid = insts[k];
            let Some(v_mid) = func.insts[iid].result else {
                continue;
            };
            if uses[v_mid.index()] != 1 {
                continue;
            }
            let is_str_add = match &func.insts[iid].op {
                Op::CallRuntime(RuntimeFn::AddGeneric, args) if args.len() == 2 => {
                    func.values[args[0]].ty == TypeSet::STRING
                        || func.values[args[1]].ty == TypeSet::STRING
                }
                Op::CallRuntime(RuntimeFn::AddChain, args) => args.len() >= 2,
                _ => false,
            };
            if !is_str_add {
                continue;
            }
            for j in (k + 1)..insts.len() {
                if dead[j] {
                    continue;
                }
                let next_iid = insts[j];
                let mut next_uses_mid = false;
                func.insts[next_iid].op.visit_operands(|v| {
                    if v == v_mid {
                        next_uses_mid = true;
                    }
                });
                if next_uses_mid {
                    let prev_parts = match &func.insts[iid].op {
                        Op::CallRuntime(RuntimeFn::AddGeneric | RuntimeFn::AddChain, args) => {
                            args.clone()
                        }
                        _ => break,
                    };
                    match &func.insts[next_iid].op {
                        Op::CallRuntime(RuntimeFn::AddGeneric, next_args)
                            if next_args.len() == 2
                                && next_args[0] == v_mid
                                && next_args[1] != v_mid
                                && prev_parts.len() < MAX_CHAIN_PARTS =>
                        {
                            let mut combined = prev_parts;
                            combined.push(next_args[1]);
                            func.insts[next_iid].op =
                                Op::CallRuntime(RuntimeFn::AddChain, combined);
                            if let Some(res) = func.insts[next_iid].result {
                                func.values[res].ty = TypeSet::STRING;
                            }
                            dead[k] = true;
                        }
                        Op::CallRuntime(RuntimeFn::StringAppendOwned, next_args)
                            if next_args.len() == 2
                                && next_args[1] == v_mid
                                && next_args[0] != v_mid
                                && prev_parts.len() < MAX_CHAIN_PARTS =>
                        {
                            let mut combined = Vec::with_capacity(prev_parts.len() + 1);
                            combined.push(next_args[0]);
                            combined.extend(prev_parts);
                            func.insts[next_iid].op =
                                Op::CallRuntime(RuntimeFn::StringAppendChain, combined);
                            if let Some(res) = func.insts[next_iid].result {
                                func.values[res].ty = TypeSet::STRING;
                            }
                            dead[k] = true;
                        }
                        _ => {}
                    }
                    break;
                }
                let eff = func.insts[next_iid].op.effects();
                if !eff.writes.is_empty() || eff.can_throw || eff.can_deopt || eff.can_gc {
                    break;
                }
            }
        }
        if dead.iter().any(|&d| d) {
            any_fused = true;
            let mut idx = 0usize;
            func.blocks[bid].insts.retain(|_| {
                let keep = !dead[idx];
                idx += 1;
                keep
            });
        }
    }
    if any_fused {
        let _ = boa_mir::pass::dce(func);
    }
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn debug_optimized_mir(
    context: &mut Context,
    cb: &CodeBlock,
    fb_cell: Option<CellPtr>,
) -> Result<boa_mir::Func, String> {
    debug_optimized_mir_with_self(context, cb, fb_cell, None)
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn debug_optimized_mir_with_self(
    context: &mut Context,
    cb: &CodeBlock,
    fb_cell: Option<CellPtr>,
    self_fn: Option<CellPtr>,
) -> Result<boa_mir::Func, String> {
    let global_env = context.vm.frame().realm.environment().clone();
    DeclarativeEnvironment::ensure_global_const_validities(&global_env, &mut context.heap);
    let mut built = graph::build_mir_from_bytecode_with_self(context, cb, fb_cell, true, self_fn)
        .map_err(|r| {
        format!(
            "build failed: needs_fb={}",
            r == graph::BuildFailure::NeedsFeedback
        )
    })?;
    run_default_pipeline(&mut built.func).map_err(|e| format!("pipeline error: {e:?}"))?;
    fuse_string_add_chains(&mut built.func);
    Ok(built.func)
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn diagnose_code_block(
    context: &mut Context,
    cb: &CodeBlock,
    fb_cell: Option<CellPtr>,
) -> Result<usize, String> {
    let bc = boa_core::vm::opcode::Bytecode {
        bytes: cb.bytecode.bytes.clone(),
    };
    let mut built =
        graph::build_mir_from_bytecode(context, cb, fb_cell, false).map_err(|reason| {
            let mut ops = Vec::new();
            let mut pc = 0usize;
            while pc < cb.bytecode.bytes.len() {
                let op = boa_core::vm::opcode::Opcode::decode(cb.bytecode.bytes[pc]).as_str();
                let (_, next) = bc.next_instruction(pc);
                ops.push(format!("{pc}:{op}"));
                pc = next;
            }
            format!(
                "graph rejected (needs_fb={}, regs={}, handlers={}, ops={ops:?})",
                reason == graph::BuildFailure::NeedsFeedback,
                cb.register_count,
                cb.handlers.len()
            )
        })?;
    run_default_pipeline(&mut built.func).map_err(|e| format!("pipeline error: {e:?}"))?;
    let lower_opts = LowerOptions {
        verify_mir: true,
        verify_clif: true,
        opt_level: OptLevel::Speed,
        inline_immix_wb: true,
    };
    let output =
        lower_and_compile(&built.func, &lower_opts).map_err(|e| format!("lower error: {e:?}"))?;
    Ok(output.compiled.code.len())
}
