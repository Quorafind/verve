//! Zero-frame direct native invocation of pure read-only T2 callbacks from Rust builtins
//! (`Array.prototype.{sort,map,filter,reduce,forEach}`) (JIT v2 J8).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::ptr;

use boa_heap::{Bump, CellPtr, RawValue};
use boa_jit_abi::{
    HOLE_BITS, JitContext, MAX_T2_SELF_RECURSION, RuntimeFn, Status, feedback_flags,
};

use crate::Context;
use crate::object::JsObject;
use crate::object::cell::{
    cell_function_direct_info, cell_function_feedback_cell, cell_is_function,
};
use crate::value::{JsValue, JsVariant};
use crate::vm::feedback::{FeedbackCell, FeedbackVector};
use crate::vm::options::{DeoptStress, TierMode};

use super::code::OptCode;
use super::deopt::resume_deopted_direct_t2;
use super::graph::MAX_T2_ARGS;
use super::helpers::{rt_direct_add_generic, rt_direct_concat_slice};
use super::native_call::T2ActiveExecGuard;
use super::runtime::{
    DirectShadowGuard, MAX_DEOPT_SLOTS, MAX_T2_NATIVE_DEPTH, T2EntryFn, T2ExecCtx, T2Trampolines,
    build_runtime_table, compute_fast_call_limit, dependencies_intact, is_external_rc_bits,
    refresh_jit_bump, requests_flags_ptr, sync_jit_bump,
};
use super::snapshot::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};

/// Register-passed C ABI entry for pure read-only leaf T2 callbacks (`HOLE_BITS` on deopt).
pub(crate) type T2FastRegFn = unsafe extern "C" fn(*mut JitContext, u64, u64, u64) -> u64;

#[derive(Clone, Copy)]
struct DirectTarget {
    entry_ptr: *const u8,
    fast_reg_entry: usize,
    fast_reg_uses_env: bool,
    const_pool_ptr: usize,
    inv_ptr: usize,
    env_bits: u64,
    max_args: usize,
    global_env_len: Option<usize>,
    uses_env_chain: bool,
    is_alloc_string: bool,
    gc_epoch: u64,
}

struct OptMeta {
    entry_ptr: *const u8,
    fast_reg_entry: usize,
    fast_reg_uses_env: bool,
    const_pool_ptr: usize,
    inv_ptr: usize,
    max_args: usize,
    env_idx: Option<u32>,
    uses_env_chain: bool,
    is_alloc_string: bool,
    global_env_len: Option<usize>,
}

/// Converts a non-refcounted [`JsValue`] (`Int32`/`Float64`/`Bool`/`Undefined`/`Null`/`Object`)
/// into a [`RawValue`] without touching refcounts or triggering GC.
#[inline]
pub(crate) fn js_value_to_raw_fast(value: &JsValue) -> Option<RawValue> {
    match value.variant() {
        JsVariant::Undefined => Some(RawValue::UNDEFINED),
        JsVariant::Null => Some(RawValue::NULL),
        JsVariant::Boolean(b) => Some(RawValue::from_bool(b)),
        JsVariant::Integer32(i) => Some(RawValue::from_i32(i)),
        JsVariant::Float64(f) => Some(RawValue::from_f64(f)),
        JsVariant::Object(o) => o.cell_ptr().to_raw_value(),
        JsVariant::String(_) | JsVariant::Symbol(_) | JsVariant::BigInt(_) => None,
    }
}

/// Maximum deoptimizations tolerated by a single [`DirectT2Callback`] (e.g. `Int32 -> Float64`
/// feedback widening mid-loop) before permanently falling back to standard `JsObject::call`.
const MAX_DIRECT_DEOPT_RETRIES: u8 = 4;
/// Number of fallback calls skipped before probing `FeedbackVector` again after a deopt so the
/// callback has time to cross `T2_INVOCATION_THRESHOLD` and recompile with widened feedback.
const DEOPT_REWARM_SKIP: u8 = 52;

/// Reusable zero-frame direct caller for a pure read-only T2-compiled JS callback.
///
/// Tracks `heap.stats().collections` so any intervening moving GC refreshes cached pointers from
/// the rooted [`JsObject`] handle before invoking the native entry point.
pub(crate) struct DirectT2Callback {
    callback: JsObject,
    target: Option<DirectTarget>,
    table: [*const u8; RuntimeFn::COUNT],
    deopt_buf: [u64; MAX_DEOPT_SLOTS],
    args_buf: [u64; ARGS_BUF_LEN],
    direct_deopt_flag: Box<Cell<u8>>,
    deopt_retries: u8,
    rewarm_skip: u8,
    disabled: bool,
}

/// Tight-loop direct execution session for a verified pure read-only or pure nursery-string-alloc
/// T2 callback.
///
/// Automatically commits any consumed TLAB bump range back to `Heap` on [`Drop`].
pub(crate) struct DirectT2Batch {
    entry_ptr: *const u8,
    fast_reg_entry: usize,
    fast_reg_uses_env: bool,
    env_bits: u64,
    exec_ctx: T2ExecCtx,
    args_buf: [u64; ARGS_BUF_LEN],
    is_alloc_string: bool,
    tlab_deopt_ptr: *const Cell<u8>,
}

impl Drop for DirectT2Batch {
    #[inline]
    fn drop(&mut self) {
        let end = self.exec_ctx.jcx.bump.cursor;
        if self.exec_ctx.bump_start != 0 && end > self.exec_ctx.bump_start {
            // SAFETY: `self.exec_ctx.context` remains live for the entire `DirectT2Batch` lifetime
            // and no other mutable borrow of `context.heap` exists while the batch is active.
            let context = unsafe { &mut *self.exec_ctx.context };
            context.heap.commit_jit_bump(self.exec_ctx.bump_start, end);
        }
        self.exec_ctx.jcx.bump = Bump::default();
        self.exec_ctx.bump_start = 0;
    }
}

impl DirectT2Batch {
    /// Returns `true` when this batch allocates nursery `StringCell`s via TLAB.
    #[inline]
    #[must_use]
    pub(crate) const fn is_alloc_string(&self) -> bool {
        self.is_alloc_string
    }

    /// Returns `true` when the last `invoke()` exited because the nursery TLAB block filled up
    /// (or hit a non-Latin-1/long string), rather than a speculative type deoptimization.
    #[inline]
    #[must_use]
    pub(crate) fn is_tlab_exhausted(&self) -> bool {
        if !self.is_alloc_string || self.tlab_deopt_ptr.is_null() {
            return false;
        }
        // SAFETY: `tlab_deopt_ptr` points into `DirectT2Callback::direct_deopt_flag`.
        unsafe { (*self.tlab_deopt_ptr).get() != 0 }
    }
    /// Returns raw `(fn_ptr, jcx_ptr, env_bits)` for zero-branch register-passed 2-arg calls
    /// (e.g. `Array.prototype.sort` inner loops) when the callback has a compiled `fast_reg` entry.
    #[inline]
    #[must_use]
    pub(crate) fn fast_reg_2_parts(&mut self) -> Option<(T2FastRegFn, *mut JitContext, u64)> {
        if self.fast_reg_entry == 0 {
            return None;
        }
        // SAFETY: `fast_reg_entry` is a verified 16-byte-aligned `T2FastRegFn` entry inside `OptCode`.
        let func: T2FastRegFn = unsafe { core::mem::transmute(self.fast_reg_entry) };
        Some((func, &raw mut self.exec_ctx.jcx, self.env_bits))
    }

    /// Returns raw `(fn_ptr, jcx_ptr, env_bits, uses_env)` for hoisted `map`/`filter`/`reduce`
    /// inner loops using the register-passed pure read-only `fast_reg` entry.
    #[inline]
    #[must_use]
    pub(crate) fn fast_reg_3_parts(&mut self) -> Option<(T2FastRegFn, *mut JitContext, u64, bool)> {
        if self.fast_reg_entry == 0 {
            return None;
        }
        // SAFETY: `fast_reg_entry` is a verified 16-byte-aligned `T2FastRegFn` entry inside `OptCode`.
        let func: T2FastRegFn = unsafe { core::mem::transmute(self.fast_reg_entry) };
        Some((
            func,
            &raw mut self.exec_ctx.jcx,
            self.env_bits,
            self.fast_reg_uses_env,
        ))
    }

    #[inline]
    pub(crate) fn call_2(&mut self, a: RawValue, b: RawValue) -> Option<RawValue> {
        if self.fast_reg_entry != 0 {
            // SAFETY: `fast_reg_entry` is a pure read-only `T2FastRegFn` entry; unused 3rd arg
            // is `env_bits` (which is `UNDEFINED_BITS` when `!fast_reg_uses_env`).
            let bits = unsafe {
                let func: T2FastRegFn = core::mem::transmute(self.fast_reg_entry);
                func(
                    &raw mut self.exec_ctx.jcx,
                    a.to_bits(),
                    b.to_bits(),
                    self.env_bits,
                )
            };
            return (bits != HOLE_BITS).then(|| RawValue::from_bits(bits));
        }
        self.args_buf[0] = a.to_bits();
        self.args_buf[1] = b.to_bits();
        self.invoke()
    }

    #[inline]
    pub(crate) fn call_3(&mut self, a: RawValue, b: RawValue, c: RawValue) -> Option<RawValue> {
        if self.fast_reg_entry != 0 {
            let third = if self.fast_reg_uses_env {
                self.env_bits
            } else {
                c.to_bits()
            };
            // SAFETY: `fast_reg_entry` is a pure read-only `T2FastRegFn` entry.
            let bits = unsafe {
                let func: T2FastRegFn = core::mem::transmute(self.fast_reg_entry);
                func(&raw mut self.exec_ctx.jcx, a.to_bits(), b.to_bits(), third)
            };
            return (bits != HOLE_BITS).then(|| RawValue::from_bits(bits));
        }
        self.args_buf[0] = a.to_bits();
        self.args_buf[1] = b.to_bits();
        self.args_buf[2] = c.to_bits();
        self.invoke()
    }

    #[inline]
    pub(crate) fn call_4(
        &mut self,
        a: RawValue,
        b: RawValue,
        c: RawValue,
        d: RawValue,
    ) -> Option<RawValue> {
        if self.fast_reg_entry != 0 {
            let third = if self.fast_reg_uses_env {
                self.env_bits
            } else {
                c.to_bits()
            };
            // SAFETY: `fast_reg_entry` was verified not to read `Param(3)` (and not `Param(2)`
            // when `fast_reg_uses_env` is set).
            let bits = unsafe {
                let func: T2FastRegFn = core::mem::transmute(self.fast_reg_entry);
                func(&raw mut self.exec_ctx.jcx, a.to_bits(), b.to_bits(), third)
            };
            return (bits != HOLE_BITS).then(|| RawValue::from_bits(bits));
        }
        self.args_buf[0] = a.to_bits();
        self.args_buf[1] = b.to_bits();
        self.args_buf[2] = c.to_bits();
        self.args_buf[3] = d.to_bits();
        self.invoke()
    }

    #[inline]
    fn invoke(&mut self) -> Option<RawValue> {
        let mut out_ret = RawValue::UNDEFINED.to_bits();
        // SAFETY: `self.entry_ptr` points to verified pure read-only Cranelift machine code
        // matching `T2EntryFn`; `exec_ctx`, `args_buf`, and `out_ret` stay live across the call
        // and no GC or heap mutation can occur inside a pure read-only T2 callee.
        let status = unsafe {
            let func: T2EntryFn = core::mem::transmute(self.entry_ptr);
            func(
                &raw mut self.exec_ctx.jcx,
                self.args_buf.as_ptr(),
                &raw mut out_ret,
            )
        };
        (status == Status::Ok as u32).then(|| RawValue::from_bits(out_ret))
    }
}

/// Cold request poll for `DirectT2Callback`: serves profiler samples in place without deopting,
/// and returns `1` on pending `INTERRUPT` (leaving the bit set) so the caller exits cleanly to
/// the standard JS call path where `check_interrupt` throws `RuntimeLimitError::Interrupted`.
extern "C" fn rt_direct_poll_requests(jcx: *mut JitContext) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    if exec.context.is_null() {
        return 0;
    }
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };
    u64::from(context.serve_direct_requests())
}

impl DirectT2Callback {
    /// Wraps `callback` for lazy direct T2 invocation once its `OptCode` is compiled and ready.
    #[inline]
    pub(crate) fn new(callback: JsObject) -> Self {
        let mut table = build_runtime_table(T2Trampolines::null());
        table[RuntimeFn::TieringCheck.index()] = rt_direct_poll_requests as *const u8;
        table[RuntimeFn::AddGeneric.index()] = rt_direct_add_generic as *const u8;
        table[RuntimeFn::ConcatSlice.index()] = rt_direct_concat_slice as *const u8;
        table[RuntimeFn::AddChain.index()] = rt_direct_concat_slice as *const u8;
        Self {
            callback,
            target: None,
            table,
            deopt_buf: [0u64; MAX_DEOPT_SLOTS],
            args_buf: [RawValue::UNDEFINED.to_bits(); ARGS_BUF_LEN],
            direct_deopt_flag: Box::new(Cell::new(0)),
            deopt_retries: 0,
            rewarm_skip: 0,
            disabled: false,
        }
    }

    /// Records a deoptimization from a direct T2 call so the callback can re-collect widened
    /// feedback (e.g. `Int32 -> Float64`) and resume direct T2 execution after recompilation.
    #[cold]
    pub(crate) fn note_deopt(&mut self) {
        self.target = None;
        self.deopt_retries = self.deopt_retries.saturating_add(1);
        if self.deopt_retries >= MAX_DIRECT_DEOPT_RETRIES {
            self.disabled = true;
        } else {
            self.rewarm_skip = DEOPT_REWARM_SKIP;
        }
    }

    /// Prepares a tight-loop [`DirectT2Batch`] for a pure read-only T2 callback.
    #[inline]
    pub(crate) fn begin_batch(&mut self, context: &mut Context) -> Option<DirectT2Batch> {
        self.begin_batch_inner(context, false)
    }

    /// Prepares a tight-loop [`DirectT2Batch`] also accepting pure nursery-string-allocating
    /// callbacks (e.g. template literals in `Array.prototype.map`).
    #[inline]
    pub(crate) fn begin_batch_with_alloc(
        &mut self,
        context: &mut Context,
    ) -> Option<DirectT2Batch> {
        self.begin_batch_inner(context, true)
    }

    #[inline]
    fn begin_batch_inner(
        &mut self,
        context: &mut Context,
        allow_alloc_string: bool,
    ) -> Option<DirectT2Batch> {
        if self.disabled {
            return None;
        }
        if self.rewarm_skip > 0 {
            self.rewarm_skip -= 1;
            return None;
        }
        let target = self.ensure_target(context)?;
        if target.is_alloc_string && !allow_alloc_string {
            return None;
        }
        if !fast_guard_intact(context, target) {
            self.target = None;
            return None;
        }
        let avail = context
            .runtime_limits()
            .recursion_limit()
            .saturating_sub(context.vm.frames.len());
        if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) {
            return None;
        }
        let init_self_depth = MAX_T2_SELF_RECURSION
            .saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));
        let mut args_buf = [RawValue::UNDEFINED.to_bits(); ARGS_BUF_LEN];
        args_buf[usize::from(ENV_PARAM_IDX)] = target.env_bits;
        let (bump, bump_start, inv_ptr, tlab_deopt_ptr) = if target.is_alloc_string {
            let bump = context.heap.jit_bump_window();
            if bump.cursor == 0 || bump.limit <= bump.cursor {
                return None;
            }
            self.direct_deopt_flag.set(0);
            let flag_ptr = ptr::from_ref(self.direct_deopt_flag.as_ref());
            (
                bump,
                bump.cursor,
                self.direct_deopt_flag.as_ptr() as usize,
                flag_ptr,
            )
        } else {
            (Bump::default(), 0, target.inv_ptr, ptr::null())
        };
        let exec_ctx = T2ExecCtx {
            jcx: JitContext {
                bump,
                side_table_base: 1,
                block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
                runtime_table: self.table.as_ptr() as usize,
                deopt_buf: self.deopt_buf.as_mut_ptr() as usize,
                const_pool: target.const_pool_ptr,
                code_invalidated: inv_ptr,
                self_depth: init_self_depth,
                self_entry: target.entry_ptr as usize,
                requests_flags_ptr: requests_flags_ptr(context),
                perm_latin1_chars: context.perm_latin1_chars_ptr_or_null(),
                ..JitContext::default()
            },
            context: ptr::from_mut(context),
            opt_cell: 0,
            bump_start,
            safepoint_ret_pc: 0,
            safepoint_caller_sp: 0,
            last_deopt_id: u32::MAX,
            rc_pin_spill: false,
            rc_pin_base: 0,
            active_generic_iters: 0,
            native_sp_head: ptr::null(),
            shadow_synced_head: ptr::null(),
            cur_global_bits: Cell::new(RawValue::UNDEFINED),
            protectors_mask_ptr: ptr::null(),
            global_env_poisoned_ptr: ptr::null(),
            fast_call_depth: 0,
            fast_call_limit: 0,
            iter_entry_val: Cell::new(RawValue::UNDEFINED),
        };
        Some(DirectT2Batch {
            entry_ptr: target.entry_ptr,
            fast_reg_entry: target.fast_reg_entry,
            fast_reg_uses_env: target.fast_reg_uses_env,
            env_bits: target.env_bits,
            exec_ctx,
            args_buf,
            is_alloc_string: target.is_alloc_string,
            tlab_deopt_ptr,
        })
    }

    /// Invokes the callback directly in T2 machine code and returns the raw NaN-boxed result.
    ///
    /// Returns `None` if the callback is not yet compiled to pure read-only T2, invalidated, or
    /// deoptimized; callers fall back seamlessly to standard `JsObject::call` with zero duplicate
    /// side effects (enforced by `OptCode::is_pure_read_only`).
    #[inline]
    pub(crate) fn try_call_raw_bits(
        &mut self,
        args: &[RawValue],
        context: &mut Context,
    ) -> Option<RawValue> {
        if self.disabled {
            return None;
        }
        if self.rewarm_skip > 0 {
            self.rewarm_skip -= 1;
            return None;
        }
        let target = self.ensure_target(context)?;
        if target.is_alloc_string {
            return None;
        }
        if !fast_guard_intact(context, target) {
            self.target = None;
            return None;
        }
        let Some(raw) = invoke_direct(
            target,
            args,
            &self.table,
            &mut self.deopt_buf,
            &mut self.args_buf,
            context,
        ) else {
            self.note_deopt();
            return None;
        };
        Some(raw)
    }

    #[inline]
    fn ensure_target(&mut self, context: &Context) -> Option<DirectTarget> {
        if let Some(t) = self.target
            && context.heap.stats().collections == t.gc_epoch
        {
            return Some(t);
        }
        self.refresh(context)
    }

    #[cold]
    #[inline(never)]
    fn refresh(&mut self, context: &Context) -> Option<DirectTarget> {
        let opts = context.vm.jit_options;
        if !opts.enabled
            || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
            || opts.deopt_stress != DeoptStress::Off
            || context.vm.baseline.is_unavailable()
            || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
            || context.vm.frames.is_empty()
        {
            self.disabled = true;
            return None;
        }

        let cb_cell = self.callback.cell_ptr();
        if !cell_is_function(cb_cell) {
            self.disabled = true;
            return None;
        }
        let Some(fc) = cell_function_feedback_cell(cb_cell) else {
            self.disabled = true;
            return None;
        };
        let fb = FeedbackCell::from_cell(fc).vector()?;
        let flags = FeedbackVector::flags(fb);
        if (flags & (feedback_flags::T2_FAILED | feedback_flags::NO_SPECULATION)) != 0 {
            self.disabled = true;
            return None;
        }
        let opt_cell = FeedbackVector::optimized_code(fb)?;
        let Some(meta) = load_pure_opt_meta(opt_cell, context) else {
            self.disabled = true;
            return None;
        };
        let Some((fn_global, env_clean, env_bits)) =
            cell_function_direct_info(cb_cell, meta.env_idx)
        else {
            self.disabled = true;
            return None;
        };
        let cur_global = context.vm.frame().realm.global_object().cell_ptr();
        if fn_global != cur_global
            || ((meta.uses_env_chain || meta.global_env_len.is_some()) && !env_clean)
        {
            self.disabled = true;
            return None;
        }

        let target = DirectTarget {
            entry_ptr: meta.entry_ptr,
            fast_reg_entry: meta.fast_reg_entry,
            fast_reg_uses_env: meta.fast_reg_uses_env,
            const_pool_ptr: meta.const_pool_ptr,
            inv_ptr: meta.inv_ptr,
            env_bits,
            max_args: meta.max_args,
            global_env_len: meta.global_env_len,
            uses_env_chain: meta.uses_env_chain,
            is_alloc_string: meta.is_alloc_string,
            gc_epoch: context.heap.stats().collections,
        };
        self.target = Some(target);
        Some(target)
    }
}

fn load_pure_opt_meta(opt_cell: CellPtr, context: &Context) -> Option<OptMeta> {
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`; read-only check never GCs.
    unsafe {
        let opt = OptCode::from_cell(opt_cell);
        let pure_ro = opt.is_pure_read_only && !opt.has_alloc;
        let pure_str = opt.is_pure_alloc_string;
        if (!pure_ro && !pure_str) || opt.uses_this || opt.osr_pc.is_some() || opt.is_invalidated()
        {
            return None;
        }
        if !dependencies_intact(context, &opt.dependencies) {
            opt.invalidate();
            return None;
        }
        Some(OptMeta {
            entry_ptr: opt.entry_ptr(),
            fast_reg_entry: if pure_ro { opt.fast_reg_entry } else { 0 },
            fast_reg_uses_env: opt.fast_reg_uses_env,
            const_pool_ptr: opt.const_pool_ptr(),
            inv_ptr: opt.invalidated_ptr(),
            max_args: opt.max_arg_count as usize,
            env_idx: opt.env_stack_idx,
            uses_env_chain: opt.uses_env_chain,
            is_alloc_string: pure_str,
            global_env_len: opt.global_env_len,
        })
    }
}

#[inline]
fn fast_guard_intact(context: &Context, target: DirectTarget) -> bool {
    // SAFETY: `target.inv_ptr` points to the heap-allocated `Box<Cell<u8>>` owned by `OptCode`,
    // guaranteed alive while `target.gc_epoch == context.heap.stats().collections`.
    if unsafe { *(target.inv_ptr as *const u8) } != 0 {
        return false;
    }
    if target.uses_env_chain || target.global_env_len.is_some() {
        let env = context.vm.frame().realm.environment();
        if env.poisoned() {
            return false;
        }
        if let Some(expected_len) = target.global_env_len
            && env
                .kind()
                .as_global()
                .is_none_or(|g| g.bindings().borrow().len() != expected_len)
        {
            return false;
        }
    }
    true
}

#[inline]
fn invoke_direct(
    target: DirectTarget,
    args: &[RawValue],
    table: &[*const u8; RuntimeFn::COUNT],
    deopt_buf: &mut [u64; MAX_DEOPT_SLOTS],
    args_buf: &mut [u64; ARGS_BUF_LEN],
    context: &mut Context,
) -> Option<RawValue> {
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(context.vm.frames.len());
    if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) {
        return None;
    }
    let init_self_depth =
        MAX_T2_SELF_RECURSION.saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));

    let copy_len = args.len().min(target.max_args.min(MAX_T2_ARGS as usize));
    for (dst, src) in args_buf[..copy_len].iter_mut().zip(&args[..copy_len]) {
        *dst = src.to_bits();
    }
    for slot in &mut args_buf[copy_len..target.max_args.min(MAX_T2_ARGS as usize)] {
        *slot = RawValue::UNDEFINED.to_bits();
    }
    args_buf[usize::from(ENV_PARAM_IDX)] = target.env_bits;

    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
            runtime_table: table.as_ptr() as usize,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            const_pool: target.const_pool_ptr,
            code_invalidated: target.inv_ptr,
            self_depth: init_self_depth,
            self_entry: target.entry_ptr as usize,
            requests_flags_ptr: requests_flags_ptr(context),
            perm_latin1_chars: context.perm_latin1_chars_ptr_or_null(),
            ..JitContext::default()
        },
        context: ptr::from_mut(context),
        opt_cell: 0,
        bump_start: 0,
        safepoint_ret_pc: 0,
        safepoint_caller_sp: 0,
        last_deopt_id: u32::MAX,
        rc_pin_spill: false,
        rc_pin_base: 0,
        active_generic_iters: 0,
        native_sp_head: ptr::null(),
        shadow_synced_head: ptr::null(),
        cur_global_bits: Cell::new(RawValue::UNDEFINED),
        protectors_mask_ptr: ptr::null(),
        global_env_poisoned_ptr: ptr::null(),
        fast_call_depth: 0,
        fast_call_limit: 0,
        iter_entry_val: Cell::new(RawValue::UNDEFINED),
    };

    let mut out_ret = RawValue::UNDEFINED.to_bits();
    // SAFETY: `target.entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `exec_ctx`, `args_buf`, and `out_ret` remain live for the duration of the call.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(target.entry_ptr);
        func(&raw mut exec_ctx.jcx, args_buf.as_ptr(), &raw mut out_ret)
    };
    (status == Status::Ok as u32).then(|| RawValue::from_bits(out_ret))
}

#[inline]
fn js_value_fresh_bits(val: &JsValue) -> u64 {
    if let Some(obj) = val.as_object() {
        return obj
            .cell_ptr()
            .to_raw_value()
            .map_or(boa_jit_abi::UNDEFINED_BITS, RawValue::to_bits);
    }
    crate::heap::TracedValue::from_js_value(val.clone()).to_bits()
}

#[derive(Clone, Copy)]
struct StatefulT2Meta {
    opt_cell: CellPtr,
    entry_ptr: *const u8,
    const_pool_ptr: usize,
    inv_ptr: usize,
    env_bits: u64,
    max_args: usize,
    has_alloc: bool,
    may_gc: bool,
    source_info_ptr: *const crate::vm::source_info::SourceInfo,
}

fn resolve_stateful_t2_meta(
    callback: &JsObject,
    this_is_object: bool,
    context: &Context,
) -> Option<StatefulT2Meta> {
    let callee_cell = callback.cell_ptr();
    if !cell_is_function(callee_cell) {
        return None;
    }
    let fb_cell = cell_function_feedback_cell(callee_cell)?;
    let fb = FeedbackCell::from_cell(fb_cell).vector()?;
    let opt_cell = FeedbackVector::optimized_code(fb)?;
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`; read-only checks never GC.
    let (
        entry_ptr,
        const_pool_ptr,
        inv_ptr,
        max_args,
        uses_this,
        is_strict,
        has_alloc,
        may_gc,
        env_idx,
        uses_env_chain,
        global_env_len,
        realm_global_raw,
        cached_env_fn_raw,
        cached_env_ctx_raw,
        source_info_ptr,
    ) = unsafe {
        let opt = OptCode::from_cell(opt_cell);
        if !opt.direct_call_ok
            || opt.osr_pc.is_some()
            || opt.is_invalidated()
            || opt.has_for_of_handlers
        {
            return None;
        }
        if let Some(exp_fn) = boa_heap::cell_ptr_from_raw_value(opt.expected_fn.get())
            && exp_fn != callee_cell
        {
            return None;
        }
        let dep_mask = opt.fast.dep_protector_mask;
        if dep_mask != 0 && (context.protectors().intact_mask() & dep_mask) != dep_mask {
            opt.invalidate();
            return None;
        }
        if !opt.dependencies.is_empty() && !dependencies_intact(context, &opt.dependencies) {
            opt.invalidate();
            return None;
        }
        (
            opt.entry_ptr(),
            opt.const_pool_ptr(),
            opt.invalidated_ptr(),
            opt.max_arg_count as usize,
            opt.uses_this,
            opt.is_strict,
            opt.has_alloc,
            opt.may_gc,
            opt.env_stack_idx,
            opt.uses_env_chain,
            opt.global_env_len,
            opt.fast.realm_global.get(),
            opt.fast.cached_env_fn.get(),
            opt.fast.cached_env_ctx.get(),
            ptr::from_ref(opt.source_info.as_ref()),
        )
    };
    if uses_this && !is_strict && !this_is_object {
        return None;
    }
    let cur_global = context.vm.frame().realm.global_object().cell_ptr();
    let env_bits = if env_idx.is_none() && !uses_env_chain && global_env_len.is_none() {
        if realm_global_raw.as_pointer_addr() != Some(cur_global.addr()) {
            return None;
        }
        boa_jit_abi::UNDEFINED_BITS
    } else if global_env_len.is_none()
        && realm_global_raw.as_pointer_addr() == Some(cur_global.addr())
        && cached_env_fn_raw.as_pointer_addr() == Some(callee_cell.addr())
        && !context.vm.frame().realm.environment().poisoned()
    {
        cached_env_ctx_raw.to_bits()
    } else {
        let (fn_global, env_clean, bits) = cell_function_direct_info(callee_cell, env_idx)?;
        if fn_global != cur_global || !env_clean {
            return None;
        }
        if let Some(expected_len) = global_env_len {
            let env = context.vm.frame().realm.environment();
            if env
                .kind()
                .as_global()
                .is_none_or(|g| g.bindings().borrow().len() != expected_len)
            {
                return None;
            }
        }
        bits
    };
    Some(StatefulT2Meta {
        opt_cell,
        entry_ptr,
        const_pool_ptr,
        inv_ptr,
        env_bits,
        max_args,
        has_alloc,
        may_gc,
        source_info_ptr,
    })
}

/// Zero-CallFrame batch T2 execution for `Array.prototype.forEach` on plain dense arrays.
///
/// Supports arbitrary stateful/allocating/side-effecting T2 callbacks (property writes, nested
/// calls, GC, exceptions, and exact deopt fallback). Returns the number of elements `0..=len`
/// completed so `Array::for_each` seamlessly resumes from `k` in the spec loop on any fallback.
pub(crate) fn try_for_each_dense_t2(
    o: &JsObject,
    len: u64,
    callback: &JsObject,
    this_arg: &JsValue,
    context: &mut Context,
) -> crate::JsResult<u64> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || opts.deopt_stress != DeoptStress::Off
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
        || context.vm.active_t2_safepoints.len() >= MAX_T2_NATIVE_DEPTH
        || context.vm.host_call_depth >= MAX_T2_NATIVE_DEPTH
    {
        return Ok(0);
    }
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(context.vm.frames.len());
    if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) {
        return Ok(0);
    }
    if context.vm.bg_opt.has_ready() {
        super::bg::poll_bg_compiles(context);
    }
    let this_is_object = this_arg.is_object();
    let Some(mut meta) = resolve_stateful_t2_meta(callback, this_is_object, context) else {
        return Ok(0);
    };
    let table_ptr = context.vm.baseline.ensure_t2_runtime_table_ptr();
    let init_self_depth =
        MAX_T2_SELF_RECURSION.saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));
    let cur_global_raw = context
        .vm
        .frame()
        .realm
        .global_object()
        .cell_ptr()
        .to_raw_value()
        .unwrap_or(RawValue::UNDEFINED);
    let prot_mask_ptr = context.protectors().intact_mask_ptr();
    let env_poison_ptr = context
        .vm
        .frame()
        .realm
        .environment()
        .global_poisoned_flag_ptr()
        .unwrap_or(ptr::null());
    let fast_call_limit = compute_fast_call_limit(context, 0);
    let rc_base = context.vm.t2_rc_pin_pool.len();

    let mut deopt_buf = [0u64; MAX_DEOPT_SLOTS];
    let mut args_buf = [boa_jit_abi::UNDEFINED_BITS; ARGS_BUF_LEN];
    let mut o_bits = o
        .cell_ptr()
        .to_raw_value()
        .map_or(boa_jit_abi::UNDEFINED_BITS, RawValue::to_bits);
    let mut this_bits = js_value_fresh_bits(this_arg);
    args_buf[usize::from(THIS_PARAM_IDX)] = this_bits;
    args_buf[usize::from(ENV_PARAM_IDX)] = meta.env_bits;
    if meta.max_args > 2 {
        args_buf[2] = o_bits;
    }

    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
            runtime_table: table_ptr,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            const_pool: meta.const_pool_ptr,
            code_invalidated: meta.inv_ptr,
            self_depth: init_self_depth,
            self_entry: meta.entry_ptr as usize,
            requests_flags_ptr: requests_flags_ptr(context),
            perm_latin1_chars: context.perm_latin1_chars_ptr_or_null(),
            ..JitContext::default()
        },
        context: ptr::from_mut(context),
        opt_cell: meta.opt_cell.addr(),
        bump_start: 0,
        safepoint_ret_pc: 0,
        safepoint_caller_sp: 0,
        last_deopt_id: u32::MAX,
        rc_pin_spill: false,
        rc_pin_base: rc_base,
        active_generic_iters: 0,
        native_sp_head: ptr::null(),
        shadow_synced_head: ptr::null(),
        cur_global_bits: Cell::new(cur_global_raw),
        protectors_mask_ptr: prot_mask_ptr,
        global_env_poisoned_ptr: env_poison_ptr,
        fast_call_depth: 0,
        fast_call_limit,
        iter_entry_val: Cell::new(RawValue::UNDEFINED),
    };
    if meta.has_alloc {
        refresh_jit_bump(&mut exec_ctx, &context.heap);
    }

    let shadow_guard = DirectShadowGuard::push(context, meta.source_info_ptr);
    let exec_guard = T2ActiveExecGuard::push(context, &raw const exec_ctx);
    let mut gc_epoch = context.heap.stats().collections;
    let mut completed = 0u64;
    let mut exit_err: Option<crate::JsError> = None;
    let mut deopt_info: Option<(u64, u64, u64, u64, u32, bool)> = None;

    for k in 0..len {
        let cur_gc = context.heap.stats().collections;
        if cur_gc != gc_epoch {
            gc_epoch = cur_gc;
            let Some(refreshed) = resolve_stateful_t2_meta(callback, this_is_object, context)
            else {
                break;
            };
            if refreshed.opt_cell != meta.opt_cell {
                break;
            }
            meta = refreshed;
            exec_ctx.jcx.const_pool = meta.const_pool_ptr;
            exec_ctx.jcx.code_invalidated = meta.inv_ptr;
            exec_ctx.jcx.self_entry = meta.entry_ptr as usize;
            o_bits = o
                .cell_ptr()
                .to_raw_value()
                .map_or(boa_jit_abi::UNDEFINED_BITS, RawValue::to_bits);
            this_bits = js_value_fresh_bits(this_arg);
            args_buf[usize::from(THIS_PARAM_IDX)] = this_bits;
            args_buf[usize::from(ENV_PARAM_IDX)] = meta.env_bits;
            if meta.max_args > 2 {
                args_buf[2] = o_bits;
            }
        }
        // SAFETY: `meta.inv_ptr` points to live `OptCode::invalidated`.
        if unsafe { *(meta.inv_ptr as *const u8) != 0 } {
            break;
        }
        let Some(elem_raw) = crate::builtins::Array::dense_raw_element_at(o, k) else {
            break;
        };
        let elem_bits = elem_raw.to_bits();
        let k_bits = if let Ok(i) = i32::try_from(k) {
            RawValue::from_i32(i).to_bits()
        } else {
            #[allow(clippy::cast_precision_loss)]
            RawValue::from_f64(k as f64).to_bits()
        };
        // Root GC-managed elements across allocations/GC and pin external RC leaves across mutation.
        let _pinned_rc = is_external_rc_bits(elem_bits)
            .then(|| crate::heap::TracedValue::clone_from_raw(elem_raw));
        let elem_root = if meta.has_alloc || meta.may_gc {
            boa_heap::cell_ptr_from_raw_value(elem_raw).map(crate::object::shape::v2::TempRoot::new)
        } else {
            None
        };
        args_buf[0] = elem_bits;
        args_buf[1] = k_bits;
        if meta.max_args > 2 {
            args_buf[2] = o_bits;
        }
        if meta.has_alloc && exec_ctx.bump_start == 0 {
            refresh_jit_bump(&mut exec_ctx, &context.heap);
        }

        let mut out_ret = boa_jit_abi::UNDEFINED_BITS;
        // SAFETY: `meta.entry_ptr` points to verified T2 code; `exec_ctx` is registered in
        // `active_t2_execs` pinning `opt_cell` & `const_pool`, and `args_buf`/`out_ret` live here.
        let status = unsafe {
            let func: T2EntryFn = core::mem::transmute(meta.entry_ptr);
            func(&raw mut exec_ctx.jcx, args_buf.as_ptr(), &raw mut out_ret)
        };
        if context.vm.t2_rc_pin_pool.len() != rc_base {
            context.vm.t2_rc_pin_pool.truncate(rc_base);
        }

        if status == Status::Ok as u32 {
            completed = k + 1;
            continue;
        }
        if status == Status::Exception as u32 {
            exit_err = context.vm.pending_exception.take();
            break;
        }
        // `Status::Deopt`: refresh potentially relocated `elem`, `o`, and `this` before resuming.
        let fresh_elem_bits = elem_root
            .as_ref()
            .and_then(|r| {
                let raw = r.cell_ptr().to_raw_value()?;
                Some(if elem_raw.tag() == boa_heap::ValueTag::HeapString {
                    RawValue::from_bits(
                        boa_jit_abi::HEAP_STRING_TAG | (raw.to_bits() & boa_jit_abi::POINTER_MASK),
                    )
                    .to_bits()
                } else {
                    raw.to_bits()
                })
            })
            .unwrap_or(elem_bits);
        let fresh_o_bits = o
            .cell_ptr()
            .to_raw_value()
            .map_or(o_bits, RawValue::to_bits);
        let fresh_this_bits = js_value_fresh_bits(this_arg);
        deopt_info = Some((
            k,
            fresh_elem_bits,
            k_bits,
            fresh_o_bits,
            exec_ctx.last_deopt_id,
            exec_ctx.rc_pin_spill,
        ));
        this_bits = fresh_this_bits;
        break;
    }

    drop(exec_guard);
    drop(shadow_guard);
    if meta.has_alloc || exec_ctx.bump_start != 0 {
        sync_jit_bump(&mut exec_ctx, &mut context.heap);
    }

    if let Some(err) = exit_err {
        return Err(err);
    }
    if let Some((k, elem_b, k_b, o_b, deopt_id, spill)) = deopt_info {
        let live_opt = cell_function_feedback_cell(callback.cell_ptr())
            .and_then(|fc| FeedbackCell::from_cell(fc).vector())
            .and_then(FeedbackVector::optimized_code)
            .unwrap_or(meta.opt_cell);
        let opt_root = crate::object::shape::v2::TempRoot::new(live_opt);
        let call_args = [elem_b, k_b, o_b];
        drop(resume_deopted_direct_t2(
            context,
            callback.cell_ptr(),
            this_bits,
            &call_args,
            &opt_root,
            deopt_id,
            &deopt_buf,
            spill,
        )?);
        return Ok(k + 1);
    }
    Ok(completed)
}
