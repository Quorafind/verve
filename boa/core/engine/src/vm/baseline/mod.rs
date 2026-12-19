//! T1 single-pass template baseline JIT engine (JIT v2 J6).
//!
//! Coordinates [`CodeCell`] compilation, [`T1Trampoline`] invocation, tiering thresholds, OSR
//! entry from T0, and [`JitStats`] reporting while preserving exact Moving GC safety.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "aarch64", test))]
mod aarch64;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod code_cell;
#[cfg(target_arch = "x86_64")]
mod compiler;
#[cfg(target_arch = "x86_64")]
mod emit_ic;
#[cfg(target_arch = "x86_64")]
mod emit_ops;
#[cfg(target_arch = "x86_64")]
mod ic_stubs;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod runtime;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod trampoline;

use std::ops::ControlFlow;
use std::rc::Rc;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::time::Instant;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_jit_abi::TierState;
use boa_masm::exec::{CodeLimits, LiveCode};

use crate::Context;
use crate::vm::jit_compat::DEOPT_REASON_COUNT;
use crate::vm::options::TierMode;
use crate::vm::{CompletionRecord, JitOptions, JitStats, JitUnavailable};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use crate::vm::opt::runtime::{T2SafepointTrampoline, T2Trampolines, build_runtime_table};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use {
    crate::object::shape::v2::TempRoot,
    crate::vm::CodeBlock,
    crate::vm::cache_ir::CacheIrStub,
    crate::vm::feedback::FeedbackVector,
    crate::vm::sfi::SharedFunctionInfo,
    boa_heap::CellPtr,
    code_cell::CodeCell,
    trampoline::{T1Exit, T1RuntimeCtx, T1Trampoline},
};

#[cfg(target_arch = "aarch64")]
use aarch64::{IcStubCache, compile_baseline};
#[cfg(target_arch = "x86_64")]
use compiler::compile_baseline;
#[cfg(target_arch = "x86_64")]
use ic_stubs::IcStubCache;

/// Per-`Vm` state for the T1 baseline JIT compiler and executable-memory accounting.
#[derive(Debug)]
pub(crate) struct BaselineEngine {
    live: Rc<LiveCode>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    trampoline_live: Rc<LiveCode>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    trampoline: Option<T1Trampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_call_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_alloc_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_construct_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_add_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_array_push_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_set_keyed_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_regexp_bool_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_set_array_length_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_concat_slice_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_add_chain_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_string_append_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_string_append_chain_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_new_map_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_new_set_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_get_sync_iter_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_iter_step_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_reflect_get_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_in_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_instance_of_trampoline: Option<T2SafepointTrampoline>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    t2_runtime_table: Option<Box<[*const u8; boa_jit_abi::RuntimeFn::COUNT]>>,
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
            trampoline_live: Rc::new(LiveCode::unlimited()),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_call_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_alloc_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_construct_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_add_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_array_push_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_set_keyed_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_regexp_bool_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_set_array_length_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_concat_slice_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_add_chain_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_string_append_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_string_append_chain_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_new_map_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_new_set_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_get_sync_iter_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_iter_step_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_reflect_get_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_in_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_instance_of_trampoline: None,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_runtime_table: None,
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
        let idx = crate::vm::jit_compat::deopt_reason_index(reason);
        self.deopts_by_reason[idx] += 1;
    }

    /// Returns a stable cached pointer to the T2 `RuntimeFn` dispatch table.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn ensure_t2_runtime_table_ptr(&mut self) -> usize {
        if let Some(table) = &self.t2_runtime_table {
            return table.as_ptr() as usize;
        }
        let tramps = self.ensure_t2_trampolines();
        let boxed = Box::new(build_runtime_table(tramps));
        let ptr = boxed.as_ptr() as usize;
        self.t2_runtime_table = Some(boxed);
        ptr
    }

    /// Ensures all shared T2 safepoint trampolines are compiled and returns their pointers.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) fn ensure_t2_trampolines(&mut self) -> T2Trampolines {
        if self.unavailable.is_some() {
            return T2Trampolines::null();
        }
        let ensure = |slot: &mut Option<T2SafepointTrampoline>,
                      live: &Rc<LiveCode>,
                      build: fn(
            &Rc<LiveCode>,
        )
            -> Result<T2SafepointTrampoline, boa_masm::exec::ExecError>,
                      unavailable: &mut Option<JitUnavailable>|
         -> *const u8 {
            if slot.is_none() {
                let Ok(t) = build(live) else {
                    *unavailable = Some(JitUnavailable::NoExecutableMemory);
                    return core::ptr::null();
                };
                *slot = Some(t);
            }
            slot.as_ref()
                .map_or(core::ptr::null(), T2SafepointTrampoline::entry_ptr)
        };
        let live = &self.trampoline_live;
        let unavail = &mut self.unavailable;
        T2Trampolines {
            call: ensure(
                &mut self.t2_call_trampoline,
                live,
                T2SafepointTrampoline::new_call_generic,
                unavail,
            ),
            alloc: ensure(
                &mut self.t2_alloc_trampoline,
                live,
                T2SafepointTrampoline::new_alloc_slow,
                unavail,
            ),
            construct: ensure(
                &mut self.t2_construct_trampoline,
                live,
                T2SafepointTrampoline::new_construct_generic,
                unavail,
            ),
            add: ensure(
                &mut self.t2_add_trampoline,
                live,
                T2SafepointTrampoline::new_add_generic,
                unavail,
            ),
            array_push: ensure(
                &mut self.t2_array_push_trampoline,
                live,
                T2SafepointTrampoline::new_array_push_slow,
                unavail,
            ),
            set_keyed: ensure(
                &mut self.t2_set_keyed_trampoline,
                live,
                T2SafepointTrampoline::new_set_keyed_generic,
                unavail,
            ),
            regexp_exec_bool: ensure(
                &mut self.t2_regexp_bool_trampoline,
                live,
                T2SafepointTrampoline::new_regexp_exec_bool,
                unavail,
            ),
            set_array_length: ensure(
                &mut self.t2_set_array_length_trampoline,
                live,
                T2SafepointTrampoline::new_set_array_length,
                unavail,
            ),
            concat_slice: ensure(
                &mut self.t2_concat_slice_trampoline,
                live,
                T2SafepointTrampoline::new_concat_slice,
                unavail,
            ),
            add_chain: ensure(
                &mut self.t2_add_chain_trampoline,
                live,
                T2SafepointTrampoline::new_add_chain,
                unavail,
            ),
            string_append_owned: ensure(
                &mut self.t2_string_append_trampoline,
                live,
                T2SafepointTrampoline::new_string_append_owned,
                unavail,
            ),
            string_append_chain: ensure(
                &mut self.t2_string_append_chain_trampoline,
                live,
                T2SafepointTrampoline::new_string_append_chain,
                unavail,
            ),
            new_map: ensure(
                &mut self.t2_new_map_trampoline,
                live,
                T2SafepointTrampoline::new_map,
                unavail,
            ),
            new_set: ensure(
                &mut self.t2_new_set_trampoline,
                live,
                T2SafepointTrampoline::new_set,
                unavail,
            ),
            get_sync_iter: ensure(
                &mut self.t2_get_sync_iter_trampoline,
                live,
                T2SafepointTrampoline::new_get_sync_iter,
                unavail,
            ),
            iter_step: ensure(
                &mut self.t2_iter_step_trampoline,
                live,
                T2SafepointTrampoline::new_iter_step,
                unavail,
            ),
            reflect_get: ensure(
                &mut self.t2_reflect_get_trampoline,
                live,
                T2SafepointTrampoline::new_reflect_get,
                unavail,
            ),
            in_op: ensure(
                &mut self.t2_in_trampoline,
                live,
                T2SafepointTrampoline::new_in,
                unavail,
            ),
            instance_of: ensure(
                &mut self.t2_instance_of_trampoline,
                live,
                T2SafepointTrampoline::new_instance_of,
                unavail,
            ),
        }
    }

    /// Ensures the single shared entry/exit trampoline is compiled.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn ensure_trampoline(&mut self) -> Option<&T1Trampoline> {
        if self.unavailable.is_some() {
            return None;
        }
        if self.trampoline.is_none() {
            let Ok(t) = T1Trampoline::new(&self.trampoline_live) else {
                self.unavailable = Some(JitUnavailable::NoExecutableMemory);
                return None;
            };
            self.trampoline = Some(t);
        }
        self.trampoline.as_ref()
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
    if !opts.enabled || opts.tier == TierMode::T0 || context.vm.baseline.unavailable.is_some() {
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
        && let Some(flow) = crate::vm::opt::try_enter_osr(context, false)
    {
        return Some(flow);
    }
    if let Some(flow) = crate::vm::opt::try_enter_t2(context, Some(code_root.cell_ptr())) {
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
    let score = invocs.saturating_add(ticks.saturating_mul(256));
    score >= opts.threshold
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn ensure_frame_baseline_code(context: &mut Context, opts: &JitOptions) -> Option<CellPtr> {
    let cb_cell = context.vm.frame().code_block.cell_ptr();
    let existing_sfi = context.vm.frame().code_block.sfi.get();
    if let Some(sfi_cell) = existing_sfi {
        let sfi = SharedFunctionInfo::from_cell(sfi_cell);
        if let Some(code_cell) = sfi.baseline_code_cell() {
            let _ = context.vm.baseline.ensure_trampoline()?;
            return Some(code_cell);
        }
        if sfi.tier() == TierState::BaselineFailed {
            return None;
        }
    }

    if !should_compile_frame(context, opts) {
        return None;
    }
    if context.vm.baseline.compiled >= opts.max_compiled_functions {
        return None;
    }

    // Ensure the trampoline is initialized before compiling the first function.
    let _ = context.vm.baseline.ensure_trampoline()?;

    // Materialize SFI if this top-level script or function did not allocate one yet.
    let sfi_cell = CodeBlock::shared_function_info_for_cell(cb_cell, &mut context.heap);
    let sfi_root = TempRoot::new(sfi_cell);
    let live = Rc::clone(&context.vm.baseline.live);

    let start = Instant::now();
    // Re-read CodeBlock after potential GC during SFI allocation.
    let cb = context.vm.frame().code_block.clone();
    let string_consts: Vec<Option<boa_jit_abi::RawValue>> = cb
        .constants
        .iter()
        .map(|c| match c {
            crate::vm::Constant::String(s) => context.intern_perm_latin1_string(s),
            _ => None,
        })
        .collect();
    let compiled = compile_baseline(
        &cb,
        &string_consts,
        opts.max_bytecode_len,
        &live,
        &mut context.heap,
    );
    let elapsed = start.elapsed();

    let live_sfi = sfi_root.cell_ptr();
    if let Ok(boxed) = compiled {
        let code_ptr = boxed.cell_ptr();
        SharedFunctionInfo::set_baseline_code(live_sfi, code_ptr);
        context.vm.baseline.compiled += 1;
        context.vm.baseline.t1_compiled += 1;
        context.vm.baseline.compile_time += elapsed;
        Some(code_ptr)
    } else {
        SharedFunctionInfo::set_tier(live_sfi, TierState::BaselineFailed);
        context.vm.baseline.rejected += 1;
        None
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
    context.vm.baseline.entries += 1;
    context.vm.baseline.t1_entries += 1;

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

        let trampoline_ptr = core::ptr::from_ref(
            context
                .vm
                .baseline
                .trampoline
                .as_ref()
                .expect("trampoline initialized before T1 execution"),
        );

        // SAFETY: `trampoline` and `entry_ptr` are live RX mappings rooted by `BaselineEngine`
        // and `code_root`; `rctx` lives on this stack frame and `js_fp` is fixed-address memory.
        let exit_code =
            unsafe { (*trampoline_ptr).call(entry_ptr, resume_ptr, &raw mut rctx, js_fp) };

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
