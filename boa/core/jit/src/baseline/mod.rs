//! T1 single-pass template baseline JIT engine (JIT v2 J6).
//!
//! Coordinates [`CodeCell`] compilation, [`T1Trampoline`] invocation, tiering thresholds, OSR
//! entry from T0, and [`JitStats`] reporting while preserving exact Moving GC safety.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod backend;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod code_cell;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod compiler;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod ic_stubs;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod ops;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod runtime;
pub(crate) mod state;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod trampoline;

use std::ops::ControlFlow;
use std::rc::Rc;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::time::Instant;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_jit_abi::TierState;
use boa_masm::exec::{CodeLimits, LiveCode};

use boa_core::Context;
use boa_core::vm::jit::DEOPT_REASON_COUNT;
use boa_core::vm::{CompletionRecord, JitOptions, JitStats, JitUnavailable, TierMode};
use state::{jit_state, jit_state_mut};

/// Maps a [`boa_mir::DeoptReason`] to its fixed index in [`JitStats::deopts_by_reason`].
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
#[must_use]
const fn deopt_reason_index(reason: boa_mir::DeoptReason) -> usize {
    match reason {
        boa_mir::DeoptReason::GuardFail => 0,
        boa_mir::DeoptReason::ShapeMismatch => 1,
        boa_mir::DeoptReason::TypeMismatch => 2,
        boa_mir::DeoptReason::BoundsCheck => 3,
        boa_mir::DeoptReason::HoleCheck => 4,
        boa_mir::DeoptReason::Overflow => 5,
        boa_mir::DeoptReason::DivisionByZero => 6,
        boa_mir::DeoptReason::Invalidated => 7,
        boa_mir::DeoptReason::OsrMismatch => 8,
        boa_mir::DeoptReason::Unreached => 9,
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use crate::opt::runtime::direct_runtime_table_ptr;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use {
    boa_core::object::shape::v2::TempRoot,
    boa_core::vm::CodeBlock,
    boa_core::vm::cache_ir::CacheIrStub,
    boa_core::vm::feedback::FeedbackVector,
    boa_core::vm::sfi::SharedFunctionInfo,
    boa_heap::CellPtr,
    code_cell::CodeCell,
    trampoline::{SharedJitTrampolines, T1Exit, T1RuntimeCtx},
};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use {backend::ActiveBaselineBackend, compiler::compile_baseline, ic_stubs::IcStubCache};

/// Per-`Vm` state for the T1 baseline JIT compiler and executable-memory accounting.
#[derive(Debug)]
pub(crate) struct BaselineEngine {
    live: Rc<LiveCode>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    ic_stubs: IcStubCache,
    compiled: u64,
    rejected: u64,
    entries: u64,
    t1_compiled: u64,
    t1_entries: u64,
    t2_compiled: u64,
    t2_osr_compiled: u64,
    t2_entries: u64,
    t2_osr_entries: u64,
    t2_rejected: u64,
    deopts: u64,
    deopts_by_reason: [u64; DEOPT_REASON_COUNT],
    compile_time: std::time::Duration,
    unavailable: Option<JitUnavailable>,
}

fn jit_stats_on_drop_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        ["BOA_T2_STATS", "BOA_JIT_STATS"].iter().any(|var| {
            std::env::var_os(var).is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
        })
    })
}

impl Drop for BaselineEngine {
    fn drop(&mut self) {
        if jit_stats_on_drop_enabled() && (self.compiled > 0 || self.entries > 0 || self.deopts > 0)
        {
            eprintln!("{}", self.stats().format_summary());
        }
    }
}

impl BaselineEngine {
    /// Creates a new baseline engine configured with `options`.
    #[must_use]
    pub(crate) fn new(options: &JitOptions) -> Self {
        let limits = CodeLimits {
            max_live_bytes: options.max_live_code_bytes,
            max_total_bytes: options.max_total_code_bytes,
        };
        let live = Rc::new(LiveCode::new(limits));
        Self {
            live,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            ic_stubs: IcStubCache::new(),
            compiled: 0,
            rejected: 0,
            entries: 0,
            t1_compiled: 0,
            t1_entries: 0,
            t2_compiled: 0,
            t2_osr_compiled: 0,
            t2_entries: 0,
            t2_osr_entries: 0,
            t2_rejected: 0,
            deopts: 0,
            deopts_by_reason: [0; DEOPT_REASON_COUNT],
            compile_time: std::time::Duration::ZERO,
            unavailable: if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
                None
            } else {
                Some(JitUnavailable::NoExecutableMemory)
            },
        }
    }

    /// Snapshot of compilation, entry, and live executable memory statistics.
    #[must_use]
    pub(crate) fn stats(&self) -> JitStats {
        JitStats {
            compiled: self.compiled,
            rejected: self.rejected,
            entries: self.entries,
            t1_compiled: self.t1_compiled,
            t1_entries: self.t1_entries,
            t2_compiled: self.t2_compiled,
            t2_osr_compiled: self.t2_osr_compiled,
            t2_entries: self.t2_entries,
            t2_osr_entries: self.t2_osr_entries,
            t2_rejected: self.t2_rejected,
            deopts: self.deopts,
            deopts_by_reason: self.deopts_by_reason,
            code_bytes: self.live.total_bytes(),
            live_code_bytes: self.live.live_bytes(),
            live_functions: self.live.regions(),
            compile_time: self.compile_time,
        }
    }

    /// Compiles (or reuses) shared native machine code for a `CacheIR` stub pattern.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) fn compile_ic_stub(&mut self, stub: &CacheIrStub, char_table_ptr: usize) -> usize {
        if self.unavailable.is_some() {
            return 0;
        }
        self.ic_stubs.get_or_compile(stub, char_table_ptr)
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    #[must_use]
    pub(crate) const fn is_unavailable(&self) -> bool {
        self.unavailable.is_some()
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    #[must_use]
    pub(crate) const fn live_code(&self) -> &Rc<LiveCode> {
        &self.live
    }

    /// Synchronizes [`LiveCode`] ceilings with mutable runtime [`JitOptions`] (for embedders that
    /// clamp budgets via `Context::jit_options_mut` after `Context::new`).
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn sync_limits(&self, options: &JitOptions) {
        self.live.set_limits(CodeLimits {
            max_live_bytes: options.max_live_code_bytes,
            max_total_bytes: options.max_total_code_bytes,
        });
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn record_t2_entry(&mut self, is_osr: bool) {
        self.entries += 1;
        if is_osr {
            self.t2_osr_entries += 1;
        } else {
            self.t2_entries += 1;
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn record_t2_compiled(&mut self, elapsed: std::time::Duration, is_osr: bool) {
        self.compiled += 1;
        if is_osr {
            self.t2_osr_compiled += 1;
        } else {
            self.t2_compiled += 1;
        }
        self.compile_time += elapsed;
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn record_t2_rejected(&mut self) {
        self.rejected += 1;
        self.t2_rejected += 1;
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn record_deopt(&mut self, reason: boa_mir::DeoptReason) {
        self.deopts += 1;
        let idx = deopt_reason_index(reason);
        self.deopts_by_reason[idx] += 1;
    }

    /// Returns a stable process-static pointer to the T2 `RuntimeFn` dispatch table.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn ensure_t2_runtime_table_ptr(&mut self) -> usize {
        if self.unavailable.is_some() {
            return direct_runtime_table_ptr();
        }
        if let Ok(tramps) = SharedJitTrampolines::get_or_init() {
            tramps.t2_runtime_table_ptr()
        } else {
            self.unavailable = Some(JitUnavailable::NoExecutableMemory);
            direct_runtime_table_ptr()
        }
    }

    /// Ensures the process-shared JIT trampoline page is mapped.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn ensure_trampoline(&mut self) -> Option<&'static SharedJitTrampolines> {
        if self.unavailable.is_some() {
            return None;
        }
        match SharedJitTrampolines::get_or_init() {
            Ok(tramps) => Some(tramps),
            Err(_) => {
                self.unavailable = Some(JitUnavailable::NoExecutableMemory);
                None
            }
        }
    }
}

/// Checks whether the active top JS frame should run in native JIT code (T1/T2/OSR) and
/// executes it until it returns, yields, or throws out of the frame.
///
/// Returns `None` when the frame should remain in T0.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn try_enter_t1(_context: &mut Context) -> Option<ControlFlow<CompletionRecord>> {
    None
}

/// Checks whether the active top JS frame should run in T1 (compiling it if hot or eager) and
/// executes it in native machine code until it returns, yields, or throws out of the frame.
///
/// Returns `None` when the frame should remain in T0.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn try_enter_t1(context: &mut Context) -> Option<ControlFlow<CompletionRecord>> {
    try_enter_t1_at_depth(context, 0)
}

/// Attempts to enter T1 for the active top frame at the given native inline call depth.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn try_enter_t1_at_depth(
    context: &mut Context,
    native_depth: u32,
) -> Option<ControlFlow<CompletionRecord>> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || opts.tier == TierMode::T0
        || jit_state(context).baseline.unavailable.is_some()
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

    let code_cell_ptr = ensure_frame_baseline_code(context, &opts)?;
    let code_root = TempRoot::new(code_cell_ptr);
    if context.vm.frame().pc > 0
        && let Some(flow) = crate::opt::try_enter_osr(context, false)
    {
        return Some(flow);
    }
    if let Some(flow) = crate::opt::try_enter_t2(context, Some(code_root.cell_ptr())) {
        return Some(flow);
    }
    Some(execute_t1_frame(
        context,
        code_root.cell_ptr(),
        native_depth,
    ))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn should_compile_frame(context: &Context, opts: &JitOptions) -> bool {
    if opts.threshold == 0 || matches!(opts.tier, TierMode::T1Eager | TierMode::T2Eager) {
        return true;
    }
    let Some(fb) = context.vm.frame().feedback.get() else {
        return false;
    };
    let ticks = u32::from(FeedbackVector::profiler_ticks(fb));
    let invocs = FeedbackVector::invocation_count(fb);
    if invocs >= opts.threshold {
        return true;
    }
    // Scale loop/return tick requirements by bytecode size and the configured invocation
    // threshold so large one-shot init functions cannot bypass `opts.threshold` via
    // `handle_return` ticks and saturate executable code slabs, while genuine loops still
    // tier up within fractions of a millisecond via `JumpLoop` ticks.
    let bc_len = context.vm.frame().code_block.bytecode.bytes.len();
    let size_min_ticks = if bc_len > 4096 {
        12
    } else if bc_len > 1024 {
        8
    } else {
        4
    };
    let min_ticks = size_min_ticks.max(opts.threshold / 8);
    ticks >= min_ticks
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn ensure_frame_baseline_code(context: &mut Context, opts: &JitOptions) -> Option<CellPtr> {
    let cb_cell = context.vm.frame().code_block.cell_ptr();
    let existing_sfi = context.vm.frame().code_block.sfi.get();
    if let Some(sfi_cell) = existing_sfi {
        let sfi = SharedFunctionInfo::from_cell(sfi_cell);
        if let Some(code_cell) = sfi.baseline_code_cell() {
            SharedFunctionInfo::mark_jit_used(sfi_cell);
            let _ = jit_state_mut(context).baseline.ensure_trampoline()?;
            return Some(code_cell);
        }
        if sfi.tier() == TierState::BaselineFailed {
            return None;
        }
    }

    if !should_compile_frame(context, opts) {
        return None;
    }
    if jit_state(context).baseline.compiled >= opts.max_compiled_functions {
        return None;
    }

    // Ensure the trampoline is initialized before compiling the first function.
    let _ = jit_state_mut(context).baseline.ensure_trampoline()?;

    // Materialize SFI if this top-level script or function did not allocate one yet.
    let sfi_cell = CodeBlock::shared_function_info_for_cell(cb_cell, &mut context.heap);
    let sfi_root = TempRoot::new(sfi_cell);
    jit_state(context).baseline.sync_limits(opts);
    let live = Rc::clone(&jit_state(context).baseline.live);

    let start = Instant::now();
    // Re-read CodeBlock after potential GC during SFI allocation.
    let cb = context.vm.frame().code_block.clone();
    let string_consts: Vec<Option<boa_jit_abi::RawValue>> = cb
        .constants
        .iter()
        .map(|c| match c {
            boa_core::vm::Constant::String(s) => context.intern_perm_latin1_string(s),
            _ => None,
        })
        .collect();
    let compiled = compile_baseline::<ActiveBaselineBackend>(
        &cb,
        &string_consts,
        opts.max_bytecode_len,
        &live,
        &mut context.heap,
    );
    let elapsed = start.elapsed();

    let live_sfi = sfi_root.cell_ptr();
    match compiled {
        Ok(boxed) => {
            let code_ptr = boxed.cell_ptr();
            SharedFunctionInfo::set_baseline_code(live_sfi, code_ptr);
            let base = &mut jit_state_mut(context).baseline;
            base.compiled += 1;
            base.t1_compiled += 1;
            base.compile_time += elapsed;
            Some(code_ptr)
        }
        Err(err) => {
            SharedFunctionInfo::set_tier(live_sfi, TierState::BaselineFailed);
            if matches!(
                err,
                ops::CompileError::Exec(boa_masm::exec::ExecError::LimitExceeded)
            ) {
                SharedFunctionInfo::mark_jit_budget_deferred(live_sfi);
            }
            jit_state_mut(context).baseline.rejected += 1;
            None
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn execute_t1_frame(
    context: &mut Context,
    code_cell_ptr: CellPtr,
    native_depth: u32,
) -> ControlFlow<CompletionRecord> {
    let code_root = TempRoot::new(code_cell_ptr);
    let frame_depth = context.vm.frames.len();
    {
        let base = &mut jit_state_mut(context).baseline;
        base.entries += 1;
        base.t1_entries += 1;
    }

    loop {
        let frame = context.vm.frame();
        let pc = frame.pc;
        let rp = frame.rp as usize;
        let is_construct = u8::from(frame.construct());
        let arg_range = frame.arguments_range();
        let fb_ptr = frame
            .feedback
            .get()
            .map_or(core::ptr::null_mut(), CellPtr::as_ptr);
        let js_fp = context.vm.stack.slot_raw_ptr(rp);
        let args_ptr = if arg_range.is_empty() {
            core::ptr::null()
        } else {
            context.vm.stack.slot_raw_ptr(arg_range.start).cast_const()
        };
        let argc = arg_range.len() as u32;

        // SAFETY: `code_root` roots `ManagedCell<CodeCell>` across any GC in this loop.
        let (entry_ptr, resume_ptr) = unsafe {
            let cell = CodeCell::from_cell(code_root.cell_ptr());
            let entry = cell.entry_ptr();
            let resume = if pc == 0 {
                core::ptr::null()
            } else if let Some(ptr) = cell.native_ptr_for_pc(pc) {
                ptr
            } else {
                // Unknown PC (should never happen for valid bytecode); fall back to T0.
                return ControlFlow::Continue(());
            };
            (entry, resume)
        };

        let loop_limit_active = u8::from(
            context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
                || context.heap.zeal().is_some(),
        );
        let ret_val_ptr = (&raw mut context.vm.return_value).cast::<u64>();
        let mut rctx = T1RuntimeCtx {
            context: core::ptr::from_mut(context),
            fb_ptr,
            js_fp,
            frame_depth,
            jump_pc: 0,
            loop_limit_active,
            is_construct,
            ret_val_ptr,
            args_ptr,
            argc,
            native_depth,
            completion: None,
        };

        let tramps = SharedJitTrampolines::get_or_init()
            .expect("shared trampolines initialized before T1 execution");

        // SAFETY: `tramps` and `entry_ptr` are live RX mappings rooted process-wide and via
        // `code_root`; `rctx` lives on this stack frame and `js_fp` is fixed-address memory.
        let exit_code = unsafe { tramps.call_t1(entry_ptr, resume_ptr, &raw mut rctx, js_fp) };

        match exit_code {
            x if x == T1Exit::Break as u32 => {
                if let Some(record) = rctx.completion.take() {
                    return ControlFlow::Break(record);
                }
                return ControlFlow::Continue(());
            }
            x if x == T1Exit::FrameExited as u32 => {
                return ControlFlow::Continue(());
            }
            x if x == T1Exit::JumpPc as u32 => {
                context.vm.frame_mut().pc = rctx.jump_pc;
            }
            _ => {
                return ControlFlow::Continue(());
            }
        }
    }
}
