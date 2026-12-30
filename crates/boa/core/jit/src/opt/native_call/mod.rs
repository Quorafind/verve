//! Shared native T2-to-T2 call trampoline (x86-64 and `AArch64`), stack-linked Moving-GC
//! safepoint chain, O24 zero-`NativeT2Link` `fast_reg` direct-call path, and cold deoptimization
//! / external-RC helpers (O18-1 + O24).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "aarch64", test))]
mod a64;
#[cfg(target_arch = "x86_64")]
mod x64;

#[cfg(target_arch = "aarch64")]
pub(super) use a64::emit_native_t2_call_trampoline_bytes;
#[cfg(target_arch = "x86_64")]
pub(super) use x64::emit_native_t2_call_trampoline_bytes;

use core::mem::{offset_of, size_of};
use std::ptr;

use boa_heap::{CellPtr, RawValue, Visitor, raw_value_slot_ref};
use boa_jit_abi::{UNDEFINED_BITS, jit_context_offsets};

use boa_core::Context;
use boa_core::error::JsNativeError;
use boa_core::heap::TracedValue;
use boa_core::object::protectors::ProtectorKind;
use boa_core::object::shape::v2::TempRoot;
use boa_core::object::{ErasedObjectData, cell_to_js_object};
use boa_core::vm::Lent;
use boa_core::vm::source_info::SourceInfo;

use super::code::{OPT_CELL_PAYLOAD_OFFSET, OptCode, OptFastHeader};
use super::deopt::resume_deopted_direct_t2;
use super::runtime::{
    MAX_DEOPT_SLOTS, T2BumpRefreshGuard, T2ExecCtx, close_invalidated_array_iter_on_throw,
    is_external_rc_bits, pin_rc_return, sync_jit_bump, trace_opt_const_pool, trace_opt_safepoint,
};
use super::snapshot::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};

/// Shared field byte offsets used by both the x86-64 and `AArch64` trampoline emitters.
pub(super) mod off {
    use super::{
        OPT_CELL_PAYLOAD_OFFSET, OptCode, OptFastHeader, T2ExecCtx, jit_context_offsets, offset_of,
    };

    pub(super) const SF_PC: i32 = offset_of!(T2ExecCtx, safepoint_ret_pc) as i32;
    pub(super) const SF_SP: i32 = offset_of!(T2ExecCtx, safepoint_caller_sp) as i32;
    pub(super) const OPT_CELL: i32 = offset_of!(T2ExecCtx, opt_cell) as i32;
    pub(super) const NATIVE_HEAD: i32 = offset_of!(T2ExecCtx, native_sp_head) as i32;
    pub(super) const CUR_GLOBAL: i32 = offset_of!(T2ExecCtx, cur_global_bits) as i32;
    pub(super) const PROT_MASK_PTR: i32 = offset_of!(T2ExecCtx, protectors_mask_ptr) as i32;
    pub(super) const ENV_POISON_PTR: i32 = offset_of!(T2ExecCtx, global_env_poisoned_ptr) as i32;
    pub(super) const FAST_DEPTH: i32 = offset_of!(T2ExecCtx, fast_call_depth) as i32;
    pub(super) const FAST_LIMIT: i32 = offset_of!(T2ExecCtx, fast_call_limit) as i32;

    pub(super) const JCX_CONST_POOL: i32 = jit_context_offsets::CONST_POOL as i32;
    pub(super) const JCX_CODE_INV: i32 = jit_context_offsets::CODE_INVALIDATED as i32;
    pub(super) const JCX_PENDING_EXC: i32 = jit_context_offsets::PENDING_EXCEPTION as i32;
    pub(super) const JCX_SELF_DEPTH: i32 = jit_context_offsets::SELF_DEPTH as i32;
    pub(super) const JCX_SELF_ENTRY: i32 = jit_context_offsets::SELF_ENTRY as i32;
    pub(super) const JCX_REQUESTS_FLAGS_PTR: i32 = jit_context_offsets::REQUESTS_FLAGS_PTR as i32;

    const PAYLOAD: i32 = OPT_CELL_PAYLOAD_OFFSET as i32;
    pub(super) const OPT_ENTRY: i32 = PAYLOAD + offset_of!(OptFastHeader, entry_ptr) as i32;
    pub(super) const OPT_CONST_POOL: i32 =
        PAYLOAD + offset_of!(OptFastHeader, const_pool_ptr) as i32;
    pub(super) const OPT_INV_PTR: i32 = PAYLOAD + offset_of!(OptFastHeader, inv_ptr) as i32;
    pub(super) const OPT_REALM_GLOBAL: i32 =
        PAYLOAD + offset_of!(OptFastHeader, realm_global) as i32;
    pub(super) const OPT_CACHED_FN: i32 = PAYLOAD + offset_of!(OptFastHeader, cached_env_fn) as i32;
    pub(super) const OPT_CACHED_CTX: i32 =
        PAYLOAD + offset_of!(OptFastHeader, cached_env_ctx) as i32;
    pub(super) const OPT_FLAGS: i32 = PAYLOAD + offset_of!(OptFastHeader, flags) as i32;
    pub(super) const OPT_DEP_PROT: i32 =
        PAYLOAD + offset_of!(OptFastHeader, dep_protector_mask) as i32;
    pub(super) const OPT_MAX_ARGS: i32 = PAYLOAD + offset_of!(OptFastHeader, max_arg_count) as i32;
    pub(super) const OPT_SOURCE_INFO: i32 =
        PAYLOAD + offset_of!(OptFastHeader, source_info_ptr) as i32;
    pub(super) const OPT_FAST_REG_ENTRY: i32 = PAYLOAD + offset_of!(OptCode, fast_reg_entry) as i32;
}

/// Stack-allocated 80-byte safepoint and frame link chained through `T2ExecCtx::native_sp_head`
/// for zero-heap-allocation native T2-to-T2 calls.
#[repr(C)]
pub(crate) struct NativeT2Link {
    pub(crate) prev: *const Self,
    /// Suspended caller's `ManagedCell<OptCode>` raw address.
    pub(crate) opt_cell: usize,
    /// Suspended caller's return PC inside its compiled code region.
    pub(crate) ret_pc: usize,
    /// Suspended caller's stack pointer for Cranelift `user_stack_maps` lookup.
    pub(crate) caller_sp: usize,
    /// Callee function NaN-boxed `RawValue` bits.
    pub(crate) callee_bits: u64,
    /// Receiver `this` NaN-boxed `RawValue` bits.
    pub(crate) this_bits: u64,
    /// Pointer to caller's original argument array (needed for exact cold deopt).
    pub(crate) orig_args_ptr: *const u64,
    /// Caller's original argument count.
    pub(crate) orig_argc: u32,
    /// Number of initialized argument slots in `args_buf[0..needed_args]`.
    pub(crate) needed_args: u32,
    /// Pointer to the child's `[u64; ARGS_BUF_LEN]` stack argument buffer.
    pub(crate) args_buf_ptr: *const u64,
    /// Stable pointer to the callee's heap-boxed `SourceInfo` for lazy `ShadowStack` synthesis.
    pub(crate) source_info_ptr: usize,
}

const _: () = {
    assert!(size_of::<NativeT2Link>() == 80);
    assert!(ARGS_BUF_LEN == 16);
    assert!(THIS_PARAM_IDX == 15);
    assert!(ENV_PARAM_IDX == 14);
};

// Trampoline stack-frame layout (288 bytes = 18 * 16, 16-byte aligned on both x86-64 and AArch64).
pub(super) const OUT_RET_OFF: i32 = 32;
pub(super) const SAVED_OPT_CELL_OFF: i32 = 40;
pub(super) const SAVED_CONST_POOL_OFF: i32 = 48;
pub(super) const SAVED_CODE_INV_OFF: i32 = 56;
pub(super) const SAVED_SELF_ENTRY_OFF: i32 = 64;
pub(super) const LINK_OFF: i32 = 80;
pub(super) const ARGS_BUF_OFF: i32 = 160;
pub(super) const FRAME_SIZE: i32 = 288;

const _: () = {
    assert!(LINK_OFF + size_of::<NativeT2Link>() as i32 == ARGS_BUF_OFF);
    assert!(ARGS_BUF_OFF + (ARGS_BUF_LEN * 8) as i32 == FRAME_SIZE);
    assert!(FRAME_SIZE % 16 == 0);
};

/// RAII guard registering a live stack-allocated [`T2ExecCtx`] with `Vm::active_t2_execs`
/// so Moving GC traces `cur_global_bits`, `opt_cell`, and the full `NativeT2Link` chain.
pub(super) struct T2ActiveExecGuard {
    context: *mut Context,
}

impl T2ActiveExecGuard {
    #[inline]
    pub(super) fn push(context: &mut Context, exec: *const T2ExecCtx) -> Self {
        crate::baseline::state::jit_state_mut(context)
            .active_t2_execs
            .push(exec);
        Self {
            context: ptr::from_mut(context),
        }
    }
}

impl Drop for T2ActiveExecGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `context` outlives the guard across the entire T2 execution.
        unsafe {
            crate::baseline::state::jit_state_mut(&mut *self.context)
                .active_t2_execs
                .pop()
        };
    }
}

/// Lazily pushes any unsynced native T2-to-T2 frames from `head` down to `exec.shadow_synced_head`
/// onto `Vm::shadow_stack` before crossing into arbitrary JS/native code (keeping `Error.stack`
/// 100% accurate with zero overhead on the native fast path).
pub(super) struct NativeShadowSyncGuard {
    exec: *mut T2ExecCtx,
    context: *mut Context,
    prev_synced: *const NativeT2Link,
    pushed: usize,
}

impl NativeShadowSyncGuard {
    #[inline]
    pub(super) fn sync_from(
        exec: &mut T2ExecCtx,
        context: &mut Context,
        head: *const NativeT2Link,
    ) -> Self {
        let prev_synced = exec.shadow_synced_head;
        if head.is_null() || ptr::eq(head, prev_synced) {
            return Self {
                exec: ptr::from_mut(exec),
                context: ptr::from_mut(context),
                prev_synced,
                pushed: 0,
            };
        }
        Self::sync_slow(exec, context, head, prev_synced)
    }

    #[cold]
    fn sync_slow(
        exec: &mut T2ExecCtx,
        context: &mut Context,
        head: *const NativeT2Link,
        prev_synced: *const NativeT2Link,
    ) -> Self {
        let mut cur = head;
        let frames = std::iter::from_fn(|| {
            while !cur.is_null() && !ptr::eq(cur, prev_synced) {
                // SAFETY: 每个链接都位于仍在执行的原生跳板帧上。
                let link = unsafe { &*cur };
                cur = link.prev;
                if link.source_info_ptr != 0 {
                    let info = link.source_info_ptr as *const SourceInfo;
                    // SAFETY: NativeT2Link 固定了 OptCode 中的源信息，
                    // 此借用只保留到本次同步的守卫弹出对应帧为止。
                    return Some(unsafe { Lent::lend(&*info) });
                }
            }
            None
        });
        let pushed = context.vm.shadow_stack.push_native_chain(frames);
        // 空链不会在 Drop 中弹栈，也不能留下已失效的原生帧地址。
        if pushed != 0 {
            exec.shadow_synced_head = head;
        }
        Self {
            exec: ptr::from_mut(exec),
            context: ptr::from_mut(context),
            prev_synced,
            pushed,
        }
    }
}

impl Drop for NativeShadowSyncGuard {
    #[inline]
    fn drop(&mut self) {
        if self.pushed > 0 {
            // SAFETY: `context` and `exec` outlive this guard across the cold call.
            unsafe {
                let ctx = &mut *self.context;
                for _ in 0..self.pushed {
                    ctx.vm.shadow_stack.pop();
                }
                (*self.exec).shadow_synced_head = self.prev_synced;
            }
        }
    }
}

/// Traces and pins all active T2 execution contexts and their stack-linked `NativeT2Link` chains.
pub(crate) fn trace_active_t2_execs(active: &[*const T2ExecCtx], visitor: &mut Visitor) {
    for &exec_ptr in active {
        if exec_ptr.is_null() {
            continue;
        }
        // SAFETY: `exec_ptr` is registered by `T2ActiveExecGuard` and lives on an active frame.
        let exec = unsafe { &*exec_ptr };
        visitor.visit_raw_value_slot(raw_value_slot_ref(&exec.cur_global_bits));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&exec.iter_entry_val));
        if let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) {
            visitor.visit_cell(opt_cell);
            trace_opt_const_pool(opt_cell, visitor);
        }
        let mut cur = exec.native_sp_head;
        while !cur.is_null() {
            // SAFETY: Every `NativeT2Link` in the chain sits on an active trampoline stack frame.
            let link = unsafe { &*cur };
            if let Some(opt_cell) = CellPtr::from_addr(link.opt_cell) {
                trace_opt_safepoint(opt_cell, link.ret_pc, link.caller_sp, visitor);
            }
            visitor.visit_raw_value(RawValue::from_bits(link.callee_bits));
            visitor.visit_raw_value(RawValue::from_bits(link.this_bits));
            let orig_argc = link.orig_argc as usize;
            if orig_argc > 0 && !link.orig_args_ptr.is_null() {
                // SAFETY: `orig_args_ptr` points to `orig_argc` live `u64` words on the caller frame.
                let args = unsafe { core::slice::from_raw_parts(link.orig_args_ptr, orig_argc) };
                for &bits in args {
                    visitor.visit_raw_value(RawValue::from_bits(bits));
                }
            }
            if !link.args_buf_ptr.is_null() {
                let needed = (link.needed_args as usize).min(usize::from(ENV_PARAM_IDX));
                // SAFETY: `args_buf_ptr` points to `[u64; ARGS_BUF_LEN]` with `0..needed`,
                // `ENV_PARAM_IDX`, and `THIS_PARAM_IDX` initialized.
                unsafe {
                    for i in 0..needed {
                        visitor.visit_raw_value(RawValue::from_bits(*link.args_buf_ptr.add(i)));
                    }
                    visitor.visit_raw_value(RawValue::from_bits(
                        *link.args_buf_ptr.add(usize::from(ENV_PARAM_IDX)),
                    ));
                    visitor.visit_raw_value(RawValue::from_bits(
                        *link.args_buf_ptr.add(usize::from(THIS_PARAM_IDX)),
                    ));
                }
            }
            cur = link.prev;
        }
    }
}

/// Cold helper invoked by the native T2-to-T2 trampoline only when a callee returns an external
/// ref-counted value (`String` / `Symbol` / `BigInt`) that must be pinned in `t2_rc_pin_pool`.
pub(super) extern "C" fn rt_t2_pin_rc_ret(exec_ptr: *mut T2ExecCtx, ret_bits: u64) -> u64 {
    // SAFETY: `exec_ptr` and `exec.context` are live across the trampoline return.
    let exec = unsafe { &mut *exec_ptr };
    let context = unsafe { &mut *exec.context };
    let retained = TracedValue::clone_from_raw(RawValue::from_bits(ret_bits));
    pin_rc_return(exec, context, retained);
    ret_bits
}

/// Cold helper invoked when a natively dispatched T2 callee with lowered `for-of` loops unwinds
/// via `Status::Exception`: closes an invalidated `%ArrayIteratorPrototype%.return` if user code
/// broke `ProtectorKind::ArrayIterator` before throwing.
pub(super) extern "C" fn rt_t2_native_call_for_of_exc(exec_ptr: *mut T2ExecCtx) {
    // SAFETY: `exec_ptr` and `exec.context` are live with `NativeT2Link` still linked for GC.
    let exec = unsafe { &mut *exec_ptr };
    let context = unsafe { &mut *exec.context };
    let is_engine_err = context
        .vm
        .pending_exception
        .as_ref()
        .is_some_and(|e| e.as_engine().is_some());
    if !is_engine_err && !context.protectors().is_intact(ProtectorKind::ArrayIterator) {
        let had_bump = exec.bump_start != 0;
        let _bump_guard = if had_bump {
            sync_jit_bump(exec, &mut context.heap);
            Some(T2BumpRefreshGuard::new(exec))
        } else {
            None
        };
        let _shadow_guard = NativeShadowSyncGuard::sync_from(exec, context, exec.native_sp_head);
        close_invalidated_array_iter_on_throw(context);
    }
}

/// Cold helper invoked when a natively dispatched T2 callee exits with `Status::Deopt`.
///
/// The caller's `NativeT2Link` remains linked at `exec.native_sp_head` throughout this helper so
/// every enclosing T2 frame is fully rooted across materialization and interpreter resumption.
pub(super) extern "C" fn rt_t2_native_call_deopt(
    exec_ptr: *mut T2ExecCtx,
    child_opt_addr: usize,
    link_ptr: *const NativeT2Link,
) -> u64 {
    // SAFETY: `exec_ptr`, `exec.context`, and `link_ptr` are live on the active stack.
    let exec = unsafe { &mut *exec_ptr };
    let context = unsafe { &mut *exec.context };
    let link = unsafe { &*link_ptr };

    let deopt_id = exec.last_deopt_id;
    let spill = core::mem::replace(&mut exec.rc_pin_spill, false);
    exec.jcx.pending_exception = 0;

    let Some(child_opt_cell) = CellPtr::from_addr(child_opt_addr) else {
        return UNDEFINED_BITS;
    };
    let opt_root = TempRoot::new(child_opt_cell);

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    // Sync enclosing native frames above `link` (`link.prev`), since `callee_obj.call` /
    // `resume_deopted_direct_t2` will push the callee's own JS frame onto `shadow_stack`.
    let _shadow_guard = NativeShadowSyncGuard::sync_from(exec, context, link.prev);

    let Some(callee_cell) =
        boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(link.callee_bits))
    else {
        context.vm.pending_exception = Some(
            JsNativeError::typ()
                .with_message("not a callable function")
                .into(),
        );
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    };
    let arg_count = link.orig_argc as usize;
    let orig_args: &[u64] = if arg_count == 0 || link.orig_args_ptr.is_null() {
        &[]
    } else {
        // SAFETY: `link.orig_args_ptr` points to `arg_count` live `u64` words on the caller frame.
        unsafe { core::slice::from_raw_parts(link.orig_args_ptr, arg_count) }
    };

    // SAFETY: `opt_root` roots the live child `OptCode`.
    let is_pure = unsafe { OptCode::from_cell(opt_root.cell_ptr()).is_pure_read_only };
    let res = if is_pure {
        if spill {
            // SAFETY: `opt_root` roots the live child `OptCode`.
            unsafe { OptCode::from_cell(opt_root.cell_ptr()).invalidated.set(0) };
        }
        let callee_obj = cell_to_js_object::<ErasedObjectData>(callee_cell);
        let this_val =
            TracedValue::clone_from_raw(RawValue::from_bits(link.this_bits)).into_js_value();
        let mut js_args = Vec::with_capacity(orig_args.len());
        for &bits in orig_args {
            js_args.push(TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value());
        }
        callee_obj.call(&this_val, &js_args, context)
    } else {
        // SAFETY: `exec.jcx.deopt_buf` points to the live `[u64; MAX_DEOPT_SLOTS]` buffer.
        let deopt_buf = unsafe { &*(exec.jcx.deopt_buf as *const [u64; MAX_DEOPT_SLOTS]) };
        resume_deopted_direct_t2(
            context,
            callee_cell,
            link.this_bits,
            orig_args,
            &opt_root,
            deopt_id,
            deopt_buf,
            spill,
            0,
            0,
        )
    };

    if spill {
        exec.rc_pin_spill = true;
        let inv_ptr = exec.jcx.code_invalidated as *mut u8;
        if !inv_ptr.is_null() {
            // SAFETY: `code_invalidated` points to the caller's live `OptCode::invalidated` byte.
            unsafe { *inv_ptr = 1 };
        }
    }

    match res {
        Ok(val) => {
            let traced = TracedValue::from_js_value(val);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(exec, context, traced);
            }
            bits
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

#[test]
fn native_shadow_sync_skips_missing_sources_and_restores_nested_heads() {
    use boa_core::vm::shadow_stack::ShadowEntry;
    use core::cell::Cell;
    // 仅测试影子栈链，不运行机器码。栈上链接和源信息均比守卫活得长。
    fn link(prev: *const NativeT2Link, source: Option<&SourceInfo>) -> NativeT2Link {
        NativeT2Link {
            prev,
            opt_cell: 0,
            ret_pc: 0,
            caller_sp: 0,
            callee_bits: UNDEFINED_BITS,
            this_bits: UNDEFINED_BITS,
            orig_args_ptr: ptr::null(),
            orig_argc: 0,
            needed_args: 0,
            args_buf_ptr: ptr::null(),
            source_info_ptr: source.map_or(0, |s| ptr::from_ref(s) as usize),
        }
    }
    let mut cx = Context::default();
    let initial = cx.vm.shadow_stack.entries().len();
    let mut exec = T2ExecCtx {
        jcx: Default::default(),
        context: ptr::from_mut(&mut cx),
        opt_cell: 0,
        bump_start: 0,
        safepoint_ret_pc: 0,
        safepoint_caller_sp: 0,
        last_deopt_id: 0,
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
    let sources = [SourceInfo::default(), SourceInfo::default()];
    let empty = link(ptr::null(), None);
    let outer = link(&empty, Some(&sources[0]));
    let gap = link(&outer, None);
    let inner = link(&gap, Some(&sources[1]));
    {
        let _no_frames = NativeShadowSyncGuard::sync_from(&mut exec, &mut cx, &empty);
        assert!(exec.shadow_synced_head.is_null());
    }
    {
        let _outer = NativeShadowSyncGuard::sync_from(&mut exec, &mut cx, &outer);
        assert!(ptr::eq(exec.shadow_synced_head, &outer));
        {
            let _inner = NativeShadowSyncGuard::sync_from(&mut exec, &mut cx, &inner);
            let _again = NativeShadowSyncGuard::sync_from(&mut exec, &mut cx, &inner);
            let entries = &cx.vm.shadow_stack.entries()[initial..];
            assert_eq!(entries.len(), 2);
            for (entry, info) in entries.iter().zip(&sources) {
                assert!(
                    matches!(entry, ShadowEntry::Bytecode { source_info, .. } if source_info.ptr_eq(info))
                );
            }
        }
        assert!(ptr::eq(exec.shadow_synced_head, &outer));
        assert_eq!(cx.vm.shadow_stack.entries().len(), initial + 1);
    }
    assert!(exec.shadow_synced_head.is_null());
    assert_eq!(cx.vm.shadow_stack.entries().len(), initial);
}
