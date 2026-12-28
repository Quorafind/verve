//! Zero-frame direct native invocation of pure read-only T2 callbacks from Rust builtins
//! (`Array.prototype.{sort,map,filter,reduce,forEach}`) (JIT v2 J8).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::ptr;

use boa_heap::{Bump, CellPtr, RawValue};
use boa_jit_abi::{
    CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, FUNCTION_CONTEXT_OFFSET, HOLE_BITS, JitContext,
    MAX_T2_SELF_RECURSION, RuntimeFn, Status, UNDEFINED_BITS, feedback_flags,
};

use crate::baseline::state::{jit_state, jit_state_mut};
use boa_core::Context;
use boa_core::object::JsObject;
use boa_core::object::cell::{
    cell_function_direct_info, cell_function_feedback_cell, cell_function_sfi, cell_is_function,
};
use boa_core::value::JsValue;
use boa_core::vm::feedback::{FeedbackCell, FeedbackVector};
use boa_core::vm::jit::{DirectT2Batch, DirectT2Callback, T2FastRegFn};
use boa_core::vm::sfi::SharedFunctionInfo;
use boa_core::vm::{DeoptStress, TierMode};

use super::code::{OPT_FAST_REG, OPT_FAST_REG_ENV, OPT_FAST_REG_THIS, OPT_FAST_TOP_CTX, OptCode};
use super::deopt::resume_deopted_direct_t2;
use super::graph::MAX_T2_ARGS;
use super::helpers::{rt_direct_add_generic, rt_direct_concat_slice};
use super::native_call::T2ActiveExecGuard;
use super::runtime::{
    DirectShadowGuard, MAX_DEOPT_SLOTS, MAX_T2_NATIVE_DEPTH, T2EntryFn, T2ExecCtx,
    build_runtime_table_direct, compute_fast_call_limit, dependencies_intact, is_external_rc_bits,
    refresh_jit_bump, requests_flags_ptr, sync_jit_bump,
};
use super::snapshot::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};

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

/// Maximum deoptimizations tolerated by a single [`DirectT2CallbackImpl`] (e.g. `Int32 -> Float64`
/// feedback widening mid-loop) before permanently falling back to standard `JsObject::call`.
const MAX_DIRECT_DEOPT_RETRIES: u8 = 4;
/// Number of fallback calls skipped before probing `FeedbackVector` again after a deopt so the
/// callback has time to cross `T2_INVOCATION_THRESHOLD` and recompile with widened feedback.
const DEOPT_REWARM_SKIP: u8 = 52;

/// Reusable zero-frame direct caller for a pure read-only T2-compiled JS callback.
///
/// Tracks `heap.stats().collections` so any intervening moving GC refreshes cached pointers from
/// the rooted [`JsObject`] handle before invoking the native entry point.
pub(crate) struct DirectT2CallbackImpl {
    callback: JsObject,
    target: Option<DirectTarget>,
    table: [usize; RuntimeFn::COUNT],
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
pub(crate) struct DirectT2BatchImpl {
    entry_ptr: *const u8,
    fast_reg_entry: usize,
    fast_reg_uses_env: bool,
    env_bits: u64,
    exec_ctx: T2ExecCtx,
    args_buf: [u64; ARGS_BUF_LEN],
    is_alloc_string: bool,
    tlab_deopt_ptr: *const Cell<u8>,
}

impl Drop for DirectT2BatchImpl {
    #[inline]
    fn drop(&mut self) {
        let end = self.exec_ctx.jcx.bump.cursor;
        if self.exec_ctx.bump_start != 0 && end > self.exec_ctx.bump_start {
            // SAFETY: `self.exec_ctx.context` remains live for the entire `DirectT2BatchImpl`
            // lifetime and no other mutable borrow of `context.heap` exists while active.
            let context = unsafe { &mut *self.exec_ctx.context };
            context.heap.commit_jit_bump(self.exec_ctx.bump_start, end);
        }
        self.exec_ctx.jcx.bump = Bump::default();
        self.exec_ctx.bump_start = 0;
    }
}

impl DirectT2Batch for DirectT2BatchImpl {
    #[inline]
    fn is_alloc_string(&self) -> bool {
        self.is_alloc_string
    }

    #[inline]
    fn is_tlab_exhausted(&self) -> bool {
        if !self.is_alloc_string || self.tlab_deopt_ptr.is_null() {
            return false;
        }
        // SAFETY: `tlab_deopt_ptr` points into `DirectT2CallbackImpl::direct_deopt_flag`.
        unsafe { (*self.tlab_deopt_ptr).get() != 0 }
    }

    #[inline]
    fn fast_reg_2_parts(&mut self) -> Option<(T2FastRegFn, *mut JitContext, u64)> {
        if self.fast_reg_entry == 0 {
            return None;
        }
        // SAFETY: `fast_reg_entry` is a verified 16-byte-aligned `T2FastRegFn` entry inside `OptCode`.
        let func: T2FastRegFn = unsafe { core::mem::transmute(self.fast_reg_entry) };
        Some((func, &raw mut self.exec_ctx.jcx, self.env_bits))
    }

    #[inline]
    fn fast_reg_3_parts(&mut self) -> Option<(T2FastRegFn, *mut JitContext, u64, bool)> {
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
    fn call_2(&mut self, a: RawValue, b: RawValue) -> Option<RawValue> {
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
    fn call_3(&mut self, a: RawValue, b: RawValue, c: RawValue) -> Option<RawValue> {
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
    fn call_4(&mut self, a: RawValue, b: RawValue, c: RawValue, d: RawValue) -> Option<RawValue> {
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
}

impl DirectT2BatchImpl {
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

impl DirectT2CallbackImpl {
    /// Wraps `callback` for lazy direct T2 invocation once its `OptCode` is compiled and ready.
    #[inline]
    pub(crate) fn new(callback: JsObject) -> Self {
        let mut table = build_runtime_table_direct();
        table[RuntimeFn::TieringCheck.index()] = rt_direct_poll_requests as *const u8 as usize;
        table[RuntimeFn::AddGeneric.index()] = rt_direct_add_generic as *const u8 as usize;
        table[RuntimeFn::ConcatSlice.index()] = rt_direct_concat_slice as *const u8 as usize;
        table[RuntimeFn::AddChain.index()] = rt_direct_concat_slice as *const u8 as usize;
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

    #[inline]
    fn begin_batch_inner(
        &mut self,
        context: &mut Context,
        allow_alloc_string: bool,
    ) -> Option<Box<dyn DirectT2Batch>> {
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
            rc_pin_bytes: 0,
            direct_args_ptr: ptr::null(),
            direct_argc: 0,
        };
        Some(Box::new(DirectT2BatchImpl {
            entry_ptr: target.entry_ptr,
            fast_reg_entry: target.fast_reg_entry,
            fast_reg_uses_env: target.fast_reg_uses_env,
            env_bits: target.env_bits,
            exec_ctx,
            args_buf,
            is_alloc_string: target.is_alloc_string,
            tlab_deopt_ptr,
        }))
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
            || jit_state(context).baseline.is_unavailable()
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
            fast_reg_entry: if pure_ro
                && matches!(
                    opt.fast_reg_extra,
                    boa_mir::lower::FastRegExtra::None | boa_mir::lower::FastRegExtra::Env
                ) {
                opt.fast_reg_entry
            } else {
                0
            },
            fast_reg_uses_env: opt.fast_reg_extra == boa_mir::lower::FastRegExtra::Env,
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
    table: &[usize; RuntimeFn::COUNT],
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
        rc_pin_bytes: 0,
        direct_args_ptr: ptr::null(),
        direct_argc: 0,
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
    if let Some(raw) = boa_core::vm::jit::js_value_to_raw_fast(val) {
        return raw.to_bits();
    }
    boa_core::heap::TracedValue::from_js_value(val.clone()).to_bits()
}

/// Reads a closure's own top `ContextCell` raw bits directly from `FUNCTION_CONTEXT_OFFSET`
/// without `RefCell` borrowing or write-barrier cache churn when `OPT_FAST_TOP_CTX` holds.
#[inline]
pub(super) fn read_top_context_bits(callee_cell: CellPtr) -> Option<u64> {
    // SAFETY: `callee_cell` is a live `FunctionObjectCell` (`cell_is_function` checked);
    // `FUNCTION_CONTEXT_OFFSET` holds its `RawValue` top `ContextCell`.
    let raw = unsafe {
        let ptr = (callee_cell.addr() + FUNCTION_CONTEXT_OFFSET) as *const u64;
        RawValue::from_bits(ptr.read())
    };
    let ctx_cell = boa_heap::cell_ptr_from_raw_value(raw)?;
    // SAFETY: `ctx_cell` is a live `ContextCell`; `CONTEXT_FLAGS_OFFSET` holds its `u32` flags.
    let flags = unsafe {
        let ptr = (ctx_cell.addr() + CONTEXT_FLAGS_OFFSET) as *const u32;
        ptr.read()
    };
    if (flags & CONTEXT_FLAG_POISONED) != 0 {
        return None;
    }
    Some(raw.to_bits())
}

#[derive(Clone, Copy)]
struct StatefulT2Meta {
    opt_cell: CellPtr,
    entry_ptr: *const u8,
    fast_reg_entry: usize,
    fast_flags: u32,
    const_pool_ptr: usize,
    inv_ptr: usize,
    env_bits: u64,
    max_args: usize,
    has_alloc: bool,
    may_gc: bool,
    source_info_ptr: *const boa_core::vm::source_info::SourceInfo,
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
    let opt_cell = match FeedbackVector::optimized_code(fb) {
        Some(opt) => opt,
        None => {
            if (FeedbackVector::flags(fb) & feedback_flags::NO_SPECULATION) != 0 {
                return None;
            }
            let sfi = cell_function_sfi(callee_cell)?;
            let base = SharedFunctionInfo::from_cell(sfi).baseline_code_cell()?;
            let cur_global = context.vm.frame().realm.global_object().cell_ptr();
            let shared = super::try_reuse_shared_opt_code(base, cur_global)?;
            FeedbackVector::set_optimized_code(fb, Some(shared));
            shared
        }
    };
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`; read-only checks never GC.
    let (
        entry_ptr,
        fast_reg_entry,
        fast_flags,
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
            || opt.iter_loop_count > 0
            || opt.virtual_args.is_some()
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
            opt.fast_reg_entry,
            opt.fast.flags,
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
        UNDEFINED_BITS
    } else if global_env_len.is_none()
        && realm_global_raw.as_pointer_addr() == Some(cur_global.addr())
        && !context.vm.frame().realm.environment().poisoned()
    {
        if cached_env_fn_raw.as_pointer_addr() == Some(callee_cell.addr()) {
            cached_env_ctx_raw.to_bits()
        } else if (fast_flags & OPT_FAST_TOP_CTX) != 0 {
            read_top_context_bits(callee_cell)?
        } else {
            let (fn_global, env_clean, bits) = cell_function_direct_info(callee_cell, env_idx)?;
            if fn_global != cur_global || !env_clean {
                return None;
            }
            bits
        }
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
        fast_reg_entry,
        fast_flags,
        const_pool_ptr,
        inv_ptr,
        env_bits,
        max_args,
        has_alloc,
        may_gc,
        source_info_ptr,
    })
}

impl DirectT2Callback for DirectT2CallbackImpl {
    #[inline]
    fn begin_batch(&mut self, context: &mut Context) -> Option<Box<dyn DirectT2Batch>> {
        self.begin_batch_inner(context, false)
    }

    #[inline]
    fn begin_batch_with_alloc(&mut self, context: &mut Context) -> Option<Box<dyn DirectT2Batch>> {
        self.begin_batch_inner(context, true)
    }

    #[cold]
    fn note_deopt(&mut self) {
        self.target = None;
        self.deopt_retries = self.deopt_retries.saturating_add(1);
        if self.deopt_retries >= MAX_DIRECT_DEOPT_RETRIES {
            self.disabled = true;
        } else {
            self.rewarm_skip = DEOPT_REWARM_SKIP;
        }
    }

    #[inline]
    fn try_call_raw_bits(&mut self, args: &[RawValue], context: &mut Context) -> Option<RawValue> {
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
) -> boa_core::JsResult<u64> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || opts.deopt_stress != DeoptStress::Off
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
        || jit_state(context).active_t2_safepoints.len() >= MAX_T2_NATIVE_DEPTH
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
    if jit_state(context).bg_opt.has_ready() {
        super::bg::poll_bg_compiles(context);
    }
    let this_is_object = this_arg.is_object();
    let Some(mut meta) = resolve_stateful_t2_meta(callback, this_is_object, context) else {
        return Ok(0);
    };
    let table_ptr = jit_state_mut(context)
        .baseline
        .ensure_t2_runtime_table_ptr();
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
    let rc_base = jit_state(context).t2_rc_pin_pool.len();

    let mut deopt_buf = [0u64; MAX_DEOPT_SLOTS];
    let mut args_buf = [UNDEFINED_BITS; ARGS_BUF_LEN];
    let mut o_bits = o
        .cell_ptr()
        .to_raw_value()
        .map_or(UNDEFINED_BITS, RawValue::to_bits);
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
        rc_pin_bytes: 0,
        direct_args_ptr: ptr::null(),
        direct_argc: 0,
    };
    if meta.has_alloc {
        refresh_jit_bump(&mut exec_ctx, &context.heap);
    }

    let shadow_guard = DirectShadowGuard::push(context, meta.source_info_ptr);
    let exec_guard = T2ActiveExecGuard::push(context, &raw const exec_ctx);
    let mut gc_epoch = context.heap.stats().collections;
    let mut completed = 0u64;
    let mut exit_err: Option<boa_core::JsError> = None;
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
                .map_or(UNDEFINED_BITS, RawValue::to_bits);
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
        let Some(elem_raw) = boa_core::builtins::Array::dense_raw_element_at(o, k) else {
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
            .then(|| boa_core::heap::TracedValue::clone_from_raw(elem_raw));
        let elem_root = if meta.has_alloc || meta.may_gc {
            boa_heap::cell_ptr_from_raw_value(elem_raw)
                .map(boa_core::object::shape::v2::TempRoot::new)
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

        let mut out_ret = UNDEFINED_BITS;
        // SAFETY: `meta.entry_ptr` points to verified T2 code; `exec_ctx` is registered in
        // `active_t2_execs` pinning `opt_cell` & `const_pool`, and `args_buf`/`out_ret` live here.
        let status = unsafe {
            let func: T2EntryFn = core::mem::transmute(meta.entry_ptr);
            func(&raw mut exec_ctx.jcx, args_buf.as_ptr(), &raw mut out_ret)
        };
        let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
        if rc_pool.len() != rc_base {
            rc_pool.truncate(rc_base);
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
        let opt_root = boa_core::object::shape::v2::TempRoot::new(live_opt);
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
            0,
            0,
        )?);
        return Ok(k + 1);
    }
    Ok(completed)
}

/// Zero-`CallFrame` direct T2 invocation for arbitrary native-to-JS callbacks (`JsObject::call`),
/// eliminating `vm.stack` push/pop, `CallFrame` setup, and `context.run()` dispatch overhead for
/// hot T2-compiled callbacks (e.g. `EventEmitter.emit`, stream `'data'` handlers, host callbacks).
pub(crate) fn try_call_js_fast(
    callee: &JsObject,
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Option<boa_core::JsResult<JsValue>> {
    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || opts.deopt_stress != DeoptStress::Off
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
    {
        return None;
    }
    if context
        .vm
        .requests
        .as_deref()
        .is_some_and(|r| r.flags.load(core::sync::atomic::Ordering::Relaxed) != 0)
    {
        return None;
    }
    let (active_sp, active_execs, has_bg_ready) = {
        let st = jit_state(context);
        (
            st.active_t2_safepoints.len(),
            st.active_t2_execs.len(),
            st.bg_opt.has_ready(),
        )
    };
    let native_depth = active_sp.max(active_execs).max(context.vm.host_call_depth);
    if native_depth >= MAX_T2_NATIVE_DEPTH {
        return None;
    }
    let total_depth = context.vm.frames.len().saturating_add(native_depth);
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(total_depth);
    if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) + 1 {
        return None;
    }
    if has_bg_ready {
        super::bg::poll_bg_compiles(context);
    }

    let meta = resolve_stateful_t2_meta(callee, this.is_object(), context)?;

    // Fast lane 1: register-passed pure read-only leaf (`OPT_FAST_REG`). Zero `DirectShadowGuard`,
    // zero `T2ActiveExecGuard`, zero bump sync; returns `None` on `HOLE_BITS` so standard call retries.
    if (meta.fast_flags & OPT_FAST_REG) != 0 && meta.fast_reg_entry != 0 {
        let a0 = args.first().map_or(UNDEFINED_BITS, js_value_fresh_bits);
        let (a1, a2) = match (
            (meta.fast_flags & OPT_FAST_REG_ENV) != 0,
            (meta.fast_flags & OPT_FAST_REG_THIS) != 0,
        ) {
            (true, true) => (meta.env_bits, js_value_fresh_bits(this)),
            (true, false) => (
                args.get(1).map_or(UNDEFINED_BITS, js_value_fresh_bits),
                meta.env_bits,
            ),
            (false, true) => (
                args.get(1).map_or(UNDEFINED_BITS, js_value_fresh_bits),
                js_value_fresh_bits(this),
            ),
            (false, false) => (
                args.get(1).map_or(UNDEFINED_BITS, js_value_fresh_bits),
                args.get(2).map_or(UNDEFINED_BITS, js_value_fresh_bits),
            ),
        };
        let mut leaf_jcx = JitContext {
            side_table_base: 1,
            block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
            const_pool: meta.const_pool_ptr,
            code_invalidated: meta.inv_ptr,
            requests_flags_ptr: requests_flags_ptr(context),
            perm_latin1_chars: context.perm_latin1_chars_ptr_or_null(),
            ..JitContext::default()
        };
        // SAFETY: `meta.fast_reg_entry` is a verified pure read-only `T2FastRegFn` entry point;
        // it performs no GC, allocation, or host calls and signals deopt via `HOLE_BITS`.
        let ret_bits = unsafe {
            let func: T2FastRegFn = core::mem::transmute(meta.fast_reg_entry);
            func(&raw mut leaf_jcx, a0, a1, a2)
        };
        if ret_bits != HOLE_BITS {
            let val = if ret_bits == UNDEFINED_BITS {
                JsValue::undefined()
            } else {
                let raw = RawValue::from_bits(ret_bits);
                if let Some(i) = raw.as_i32() {
                    JsValue::new(i)
                } else if let Some(b) = raw.as_bool() {
                    JsValue::new(b)
                } else if raw == RawValue::NULL {
                    JsValue::null()
                } else {
                    boa_core::heap::TracedValue::clone_from_raw(raw).into_js_value()
                }
            };
            return Some(Ok(val));
        }
        return None;
    }

    // Fast lane 2: general stateful/closure/allocating T2 direct call without VM `CallFrame`.
    let (table_ptr, deopt_buf_ptr, rc_base) = {
        let st = jit_state_mut(context);
        let table = st.baseline.ensure_t2_runtime_table_ptr();
        let dbuf = st.t2_shared_deopt_buf.as_mut_ptr() as usize;
        let rc = st.t2_rc_pin_pool.len();
        (table, dbuf, rc)
    };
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
    let fast_call_limit = compute_fast_call_limit(context, native_depth);

    let mut args_uninit = core::mem::MaybeUninit::<[u64; ARGS_BUF_LEN]>::uninit();
    let args_base = args_uninit.as_mut_ptr().cast::<u64>();
    let needed_args = meta.max_args.min(MAX_T2_ARGS as usize);
    let copy_len = args.len().min(needed_args);
    // SAFETY: `needed_args <= MAX_T2_ARGS < ENV_PARAM_IDX < THIS_PARAM_IDX < ARGS_BUF_LEN`;
    // compiled T2 code only reads `0..needed_args`, `THIS_PARAM_IDX`, and `ENV_PARAM_IDX`.
    unsafe {
        for (i, val) in args[..copy_len].iter().enumerate() {
            args_base.add(i).write(js_value_fresh_bits(val));
        }
        for i in copy_len..needed_args {
            args_base.add(i).write(UNDEFINED_BITS);
        }
        args_base
            .add(usize::from(THIS_PARAM_IDX))
            .write(js_value_fresh_bits(this));
        args_base
            .add(usize::from(ENV_PARAM_IDX))
            .write(meta.env_bits);
    }

    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
            runtime_table: table_ptr,
            deopt_buf: deopt_buf_ptr,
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
        rc_pin_bytes: 0,
        direct_args_ptr: ptr::null(),
        direct_argc: 0,
    };
    if meta.has_alloc {
        refresh_jit_bump(&mut exec_ctx, &context.heap);
    }

    let shadow_guard = DirectShadowGuard::push(context, meta.source_info_ptr);
    let exec_guard = T2ActiveExecGuard::push(context, &raw const exec_ctx);

    let mut out_ret = UNDEFINED_BITS;
    // SAFETY: `meta.entry_ptr` points to verified T2 code; `exec_ctx` is registered in
    // `active_t2_execs` pinning `opt_cell` & `const_pool`, and `args_base`/`out_ret` live here.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(meta.entry_ptr);
        func(&raw mut exec_ctx.jcx, args_base, &raw mut out_ret)
    };

    drop(exec_guard);
    drop(shadow_guard);
    if meta.has_alloc || exec_ctx.bump_start != 0 {
        sync_jit_bump(&mut exec_ctx, &mut context.heap);
    }

    if status == Status::Ok as u32 {
        let val = boa_core::heap::TracedValue::clone_from_raw(RawValue::from_bits(out_ret))
            .into_js_value();
        let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
        if rc_pool.len() != rc_base {
            rc_pool.truncate(rc_base);
        }
        return Some(Ok(val));
    }

    let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
    if rc_pool.len() != rc_base {
        rc_pool.truncate(rc_base);
    }

    if status == Status::Exception as u32 {
        let err = context
            .vm
            .pending_exception
            .take()
            .unwrap_or_else(|| boa_core::JsNativeError::error().into());
        return Some(Err(err));
    }

    // Cold `Status::Deopt`: snapshot the shared deopt buffer and refresh potentially relocated
    // `callee`/`this`/`args` from the rooted caller references before resuming in VM.
    let deopt_copy: [u64; MAX_DEOPT_SLOTS] = *jit_state(context).t2_shared_deopt_buf;
    let live_opt = cell_function_feedback_cell(callee.cell_ptr())
        .and_then(|fc| FeedbackCell::from_cell(fc).vector())
        .and_then(FeedbackVector::optimized_code)
        .unwrap_or(meta.opt_cell);
    let opt_root = boa_core::object::shape::v2::TempRoot::new(live_opt);
    let fresh_this = js_value_fresh_bits(this);
    let mut fresh_args = Vec::with_capacity(args.len());
    for a in args {
        fresh_args.push(js_value_fresh_bits(a));
    }
    Some(resume_deopted_direct_t2(
        context,
        callee.cell_ptr(),
        fresh_this,
        &fresh_args,
        &opt_root,
        exec_ctx.last_deopt_id,
        &deopt_copy,
        exec_ctx.rc_pin_spill,
        0,
        0,
    ))
}

/// Zero-`CallFrame` stateful batch T2 execution for `RegExp.prototype[@@replace]` with a JS
/// replacer function on Latin-1 subjects and pre-collected flat capture spans.
///
/// Shares a single `T2ExecCtx`, `DirectShadowGuard`, `T2ActiveExecGuard`, and open nursery TLAB
/// across thousands of matches, allocating short Latin-1 capture slices directly into the TLAB
/// (`StringCell`) and streaming Latin-1 string return values straight into `out_latin1`.
///
/// Returns `(completed_idx, pending_utf16_replacement)`. When `pending_utf16_replacement` is
/// `Some(repl)`, callback `completed_idx` has already executed and produced a non-Latin-1
/// replacement `JsString` that the caller must emit at `completed_idx` before resuming at
/// `completed_idx + 1`.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn try_regexp_replace_latin1_t2(
    subject: &boa_core::JsString,
    stride: usize,
    flat_spans: &[u32],
    start_match_idx: usize,
    callable: &JsObject,
    out_latin1: &mut Vec<u8>,
    next_source_pos: &mut usize,
    context: &mut Context,
) -> boa_core::JsResult<(usize, Option<boa_core::JsString>)> {
    use boa_core::object::string_cell::{
        MAX_HEAP_STRING_BYTES, string_cell_as_js_str, try_bump_alloc_latin1_string_cell,
    };
    use boa_core::string::{JsStr, JsStrVariant, StaticJsStrings};

    if stride < 2 || !flat_spans.len().is_multiple_of(stride) {
        return Ok((start_match_idx, None));
    }
    let total_matches = flat_spans.len() / stride;
    if start_match_idx >= total_matches {
        return Ok((start_match_idx, None));
    }
    let JsStrVariant::Latin1(bytes) = subject.as_str().variant() else {
        return Ok((start_match_idx, None));
    };

    let opts = context.vm.jit_options;
    if !opts.enabled
        || matches!(opts.tier, TierMode::T0 | TierMode::T1Eager)
        || opts.deopt_stress != DeoptStress::Off
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
        || jit_state(context).active_t2_safepoints.len() >= MAX_T2_NATIVE_DEPTH
        || context.vm.host_call_depth >= MAX_T2_NATIVE_DEPTH
    {
        return Ok((start_match_idx, None));
    }
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(context.vm.frames.len());
    if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) {
        return Ok((start_match_idx, None));
    }
    if jit_state(context).bg_opt.has_ready() {
        super::bg::poll_bg_compiles(context);
    }
    let Some(mut meta) = resolve_stateful_t2_meta(callable, false, context).or_else(|| {
        if total_matches.saturating_sub(start_match_idx) >= 32 && start_match_idx >= 8 {
            if let Some(fc) = cell_function_feedback_cell(callable.cell_ptr())
                && let Some(fb) = FeedbackCell::from_cell(fc).vector()
                && (FeedbackVector::flags(fb) & feedback_flags::T2_QUEUED) != 0
            {
                super::bg::wait_and_poll_bg_compiles(context, std::time::Duration::from_millis(2));
            } else {
                let _ = super::compile_callee_t2_sync(context, callable.cell_ptr());
            }
            resolve_stateful_t2_meta(callable, false, context)
        } else {
            None
        }
    }) else {
        return Ok((start_match_idx, None));
    };

    let table_ptr = jit_state_mut(context)
        .baseline
        .ensure_t2_runtime_table_ptr();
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
    let rc_base = jit_state(context).t2_rc_pin_pool.len();
    let _ = context.perm_latin1_char_table();
    let perm_chars = context.perm_latin1_chars_ptr_or_null();
    let empty_str_bits =
        boa_core::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits();

    let n_caps = stride / 2 - 1;
    let needed_args = meta.max_args.min(MAX_T2_ARGS as usize);
    let needs_subject_arg = needed_args > n_caps + 2;
    let _pinned_subject = needs_subject_arg
        .then(|| boa_core::heap::TracedValue::from_js_value(JsValue::from(subject.clone())));
    let subject_bits = _pinned_subject
        .as_ref()
        .map_or(UNDEFINED_BITS, boa_core::heap::TracedValue::to_bits);

    let mut deopt_buf = [0u64; MAX_DEOPT_SLOTS];
    let mut args_buf = [UNDEFINED_BITS; ARGS_BUF_LEN];
    args_buf[usize::from(THIS_PARAM_IDX)] = UNDEFINED_BITS;
    args_buf[usize::from(ENV_PARAM_IDX)] = meta.env_bits;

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
            perm_latin1_chars: perm_chars,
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
        rc_pin_bytes: 0,
        direct_args_ptr: ptr::null(),
        direct_argc: 0,
    };
    refresh_jit_bump(&mut exec_ctx, &context.heap);

    let shadow_guard = DirectShadowGuard::push(context, meta.source_info_ptr);
    let exec_guard = T2ActiveExecGuard::push(context, &raw const exec_ctx);
    let mut gc_epoch = context.heap.stats().collections;
    let mut completed = start_match_idx;
    let mut exit_err: Option<boa_core::JsError> = None;
    let mut pending_utf16: Option<boa_core::JsString> = None;
    let mut deopt_info: Option<(usize, u32, bool)> = None;
    let mut non_latin1_ret: Option<(usize, RawValue)> = None;

    for match_idx in start_match_idx..total_matches {
        let cur_gc = context.heap.stats().collections;
        if cur_gc != gc_epoch {
            gc_epoch = cur_gc;
            let Some(refreshed) = resolve_stateful_t2_meta(callable, false, context) else {
                break;
            };
            if refreshed.opt_cell != meta.opt_cell {
                break;
            }
            meta = refreshed;
            exec_ctx.jcx.const_pool = meta.const_pool_ptr;
            exec_ctx.jcx.code_invalidated = meta.inv_ptr;
            exec_ctx.jcx.self_entry = meta.entry_ptr as usize;
            args_buf[usize::from(ENV_PARAM_IDX)] = meta.env_bits;
        }
        // SAFETY: `meta.inv_ptr` points to live `OptCode::invalidated`.
        if unsafe { *(meta.inv_ptr as *const u8) != 0 } {
            break;
        }

        let base = match_idx * stride;
        let m_start = flat_spans[base] as usize;
        let m_end = flat_spans[base + 1] as usize;

        // Pre-compute required TLAB bytes before writing any `HEAP_STRING_TAG` into `args_buf`
        // so zero GC can run mid-argument-pack.
        let mut need_tlab = 0usize;
        let cap_args_limit = needed_args.min(n_caps + 1);
        for g in 0..cap_args_limit {
            let gs = flat_spans[base + g * 2];
            if gs != u32::MAX {
                let glen = (flat_spans[base + g * 2 + 1] - gs) as usize;
                if glen >= 2 && glen <= MAX_HEAP_STRING_BYTES {
                    need_tlab += (16 + glen + 7) & !7;
                }
            }
        }
        if need_tlab > 0 {
            if exec_ctx.bump_start == 0 {
                refresh_jit_bump(&mut exec_ctx, &context.heap);
            }
            if exec_ctx
                .jcx
                .bump
                .limit
                .saturating_sub(exec_ctx.jcx.bump.cursor)
                < need_tlab
            {
                sync_jit_bump(&mut exec_ctx, &mut context.heap);
                // Break back to outer loop when nursery bump window is exhausted so standard
                // allocation can advance Immix lines / collect cleanly before re-entering batch.
                refresh_jit_bump(&mut exec_ctx, &context.heap);
                if exec_ctx
                    .jcx
                    .bump
                    .limit
                    .saturating_sub(exec_ctx.jcx.bump.cursor)
                    < need_tlab
                {
                    break;
                }
            }
        } else if meta.has_alloc && exec_ctx.bump_start == 0 {
            refresh_jit_bump(&mut exec_ctx, &context.heap);
        }

        // Pack only `0..needed_args` into `args_buf` with zero GC in this loop.
        for g in 0..cap_args_limit {
            let gs = flat_spans[base + g * 2];
            if gs == u32::MAX {
                args_buf[g] = UNDEFINED_BITS;
            } else {
                let sub = &bytes[gs as usize..flat_spans[base + g * 2 + 1] as usize];
                args_buf[g] = match sub.len() {
                    0 => empty_str_bits,
                    1 => {
                        if perm_chars != 0 {
                            // SAFETY: `perm_chars` points to 256 immortal Latin-1 `HeapString`s.
                            unsafe { *(perm_chars as *const u64).add(usize::from(sub[0])) }
                        } else {
                            boa_core::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(
                                sub[0],
                            ))
                            .to_bits()
                        }
                    }
                    n if n <= MAX_HEAP_STRING_BYTES => {
                        let Some(raw) =
                            try_bump_alloc_latin1_string_cell(&mut exec_ctx.jcx.bump, n, |dst| {
                                dst.copy_from_slice(sub)
                            })
                        else {
                            unreachable!("pre-checked TLAB headroom covers all short captures")
                        };
                        raw.to_bits()
                    }
                    _ => {
                        let traced = boa_core::heap::TracedValue::from_js_value(
                            boa_core::JsString::from(JsStr::latin1(sub)).into(),
                        );
                        let bits = traced.to_bits();
                        jit_state_mut(context).t2_rc_pin_pool.push(traced);
                        bits
                    }
                };
            }
        }
        if needed_args > n_caps + 1 {
            #[allow(clippy::cast_possible_wrap)]
            let pos_bits = if let Ok(i) = i32::try_from(m_start) {
                RawValue::from_i32(i).to_bits()
            } else {
                #[allow(clippy::cast_precision_loss)]
                RawValue::from_f64(m_start as f64).to_bits()
            };
            args_buf[n_caps + 1] = pos_bits;
        }
        if needs_subject_arg {
            args_buf[n_caps + 2] = subject_bits;
        }

        let mut out_ret = UNDEFINED_BITS;
        // SAFETY: `meta.entry_ptr` points to verified T2 code; `exec_ctx` is registered in
        // `active_t2_execs` pinning `opt_cell` & `const_pool`, and `args_buf`/`out_ret` live here.
        let status = unsafe {
            let func: T2EntryFn = core::mem::transmute(meta.entry_ptr);
            func(&raw mut exec_ctx.jcx, args_buf.as_ptr(), &raw mut out_ret)
        };

        if status == Status::Ok as u32 {
            let ret_raw = RawValue::from_bits(out_ret);
            let appended = if let Some(scell) = boa_heap::heap_string_ptr_from_raw_value(ret_raw) {
                // SAFETY: `scell` is a live `StringCell` returned by T2 with no intervening GC.
                let js_str = unsafe { string_cell_as_js_str(scell) };
                if let JsStrVariant::Latin1(rb) = js_str.variant() {
                    if m_start >= *next_source_pos {
                        out_latin1.extend_from_slice(&bytes[*next_source_pos..m_start]);
                        out_latin1.extend_from_slice(rb);
                        *next_source_pos = m_end;
                    }
                    true
                } else {
                    false
                }
            } else if ret_raw.tag() == boa_heap::ValueTag::String
                && let Some(addr) = ret_raw.as_pointer_addr()
                && let Some(p) = ptr::NonNull::new(ptr::with_exposed_provenance_mut(addr))
            {
                // SAFETY: `ret_raw` is a live `STRING_TAG` `JsString` pinned in `t2_rc_pin_pool` or static.
                let s = unsafe { core::mem::ManuallyDrop::new(boa_core::JsString::from_raw(p)) };
                if let JsStrVariant::Latin1(rb) = s.as_str().variant() {
                    if m_start >= *next_source_pos {
                        out_latin1.extend_from_slice(&bytes[*next_source_pos..m_start]);
                        out_latin1.extend_from_slice(rb);
                        *next_source_pos = m_end;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if appended {
                let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
                if rc_pool.len() != rc_base {
                    rc_pool.truncate(rc_base);
                }
                completed = match_idx + 1;
                continue;
            }
            // Non-Latin-1 or non-string return value: convert after tearing down batch guards.
            non_latin1_ret = Some((match_idx, ret_raw));
            break;
        }

        let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
        if rc_pool.len() != rc_base {
            rc_pool.truncate(rc_base);
        }

        if status == Status::Exception as u32 {
            exit_err = context.vm.pending_exception.take();
            break;
        }
        deopt_info = Some((match_idx, exec_ctx.last_deopt_id, exec_ctx.rc_pin_spill));
        break;
    }

    drop(exec_guard);
    drop(shadow_guard);
    if exec_ctx.bump_start != 0 {
        sync_jit_bump(&mut exec_ctx, &mut context.heap);
    }

    if let Some((match_idx, ret_raw)) = non_latin1_ret {
        let js_val = boa_core::heap::TracedValue::clone_from_raw(ret_raw).into_js_value();
        let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
        if rc_pool.len() != rc_base {
            rc_pool.truncate(rc_base);
        }
        let repl_str = js_val.to_string(context)?;
        if let JsStrVariant::Latin1(rb) = repl_str.as_str().variant() {
            let base = match_idx * stride;
            let m_start = flat_spans[base] as usize;
            let m_end = flat_spans[base + 1] as usize;
            if m_start >= *next_source_pos {
                out_latin1.extend_from_slice(&bytes[*next_source_pos..m_start]);
                out_latin1.extend_from_slice(rb);
                *next_source_pos = m_end;
            }
            return Ok((match_idx + 1, None));
        }
        pending_utf16 = Some(repl_str);
        return Ok((match_idx, pending_utf16));
    }

    let rc_pool = &mut jit_state_mut(context).t2_rc_pin_pool;
    if rc_pool.len() != rc_base {
        rc_pool.truncate(rc_base);
    }

    if let Some(err) = exit_err {
        return Err(err);
    }

    if let Some((match_idx, deopt_id, spill)) = deopt_info {
        let base = match_idx * stride;
        let m_start = flat_spans[base] as usize;
        let m_end = flat_spans[base + 1] as usize;
        let live_opt = cell_function_feedback_cell(callable.cell_ptr())
            .and_then(|fc| FeedbackCell::from_cell(fc).vector())
            .and_then(FeedbackVector::optimized_code)
            .unwrap_or(meta.opt_cell);
        let opt_root = boa_core::object::shape::v2::TempRoot::new(live_opt);
        // Re-materialize rooted arguments from the immutable `subject` so Moving GC cannot stale them.
        let mut fresh_vals = Vec::with_capacity(n_caps + 3);
        for g in 0..=n_caps {
            let gs = flat_spans[base + g * 2];
            if gs == u32::MAX {
                fresh_vals.push(JsValue::undefined());
            } else {
                let ge = flat_spans[base + g * 2 + 1] as usize;
                fresh_vals.push(JsValue::new(subject.get_expect(gs as usize..ge)));
            }
        }
        fresh_vals.push(JsValue::from(m_start));
        fresh_vals.push(JsValue::from(subject.clone()));
        let fresh_bits: Vec<u64> = fresh_vals.iter().map(js_value_fresh_bits).collect();
        let ret_val = resume_deopted_direct_t2(
            context,
            callable.cell_ptr(),
            UNDEFINED_BITS,
            &fresh_bits,
            &opt_root,
            deopt_id,
            &deopt_buf,
            spill,
            0,
            0,
        )?;
        let repl_str = ret_val.to_string(context)?;
        if let JsStrVariant::Latin1(rb) = repl_str.as_str().variant() {
            if m_start >= *next_source_pos {
                out_latin1.extend_from_slice(&bytes[*next_source_pos..m_start]);
                out_latin1.extend_from_slice(rb);
                *next_source_pos = m_end;
            }
            return Ok((match_idx + 1, None));
        }
        return Ok((match_idx, Some(repl_str)));
    }

    Ok((completed, pending_utf16))
}
