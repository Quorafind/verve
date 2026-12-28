//! Exact T2 deoptimization materialization and frame chain restoration (Moving-GC safe).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::ops::ControlFlow;

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{
    CELL_ALIGN, INOBJECT_SLOTS_OFFSET, InstanceType, ObjectFlags, UNDEFINED_BITS, feedback_flags,
};
use boa_mir::{AllocId, ConstVal, DeoptReason, FsValue, Repr, VirtualObject};
use rustc_hash::FxHashMap;

use crate::baseline::code_cell::CodeCell;
use boa_core::Context;
use boa_core::builtins::function::{
    OrdinaryFunction, callee_parts, enter_inlined_construct_frame, enter_ordinary_function,
};
use boa_core::builtins::iterable::StoredIteratorRecord;
use boa_core::error::JsNativeError;
use boa_core::heap::TracedValue;
use boa_core::object::cell::{alloc_map_cell_in, alloc_ordinary_cell_in, cell_set_inobject};
use boa_core::object::protectors::ProtectorKind;
use boa_core::object::shape::v2::{ShapeCell, TempRoot};
use boa_core::object::{ErasedObjectData, JsObject, cell_to_js_object};
use boa_core::value::JsValue;
use boa_core::vm::CallFrame;
use boa_core::vm::feedback::FeedbackVector;
use boa_core::vm::sfi::SharedFunctionInfo;

use super::code::OptCode;
use super::runtime::MAX_DEOPT_SLOTS;

/// Maximum deoptimizations before marking a function `NO_SPECULATION` to prevent deopt loops.
const MAX_DEOPTS_BEFORE_BAIL: u16 = 6;
/// Maximum OSR deoptimizations before marking a function `OSR_FAILED` so unstable loops stop
/// triggering synchronous Cranelift recompiles while still allowing whole-function T2.
const MAX_OSR_DEOPTS_BEFORE_BAIL: u16 = 3;

#[allow(clippy::too_many_arguments)]
pub(super) fn resume_deopted_direct_t2(
    context: &mut Context,
    callee_cell: CellPtr,
    this_bits: u64,
    args_slice: &[u64],
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64; MAX_DEOPT_SLOTS],
    rc_pin_spill: bool,
    base_iter_len: usize,
    active_generic_iters: u32,
) -> boa_core::JsResult<JsValue> {
    // Detach any generic `for-of` iterators pushed onto the parent VM frame by this direct T2
    // callee before pushing its materialized `CallFrame`, keeping them rooted across allocations.
    let moved_generic: Vec<StoredIteratorRecord> = if active_generic_iters > 0 {
        let iters = &mut context.vm.frame_mut().iterators;
        if base_iter_len < iters.len() {
            iters.drain(base_iter_len..).collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let moved_generic_rooted: Vec<_> = moved_generic
        .into_iter()
        .map(|rec| rec.into_rooted_with_context(context))
        .collect();
    // Root `callee`, `this`, and `args` before materialization (which may allocate virtual objects).
    let callee_obj = cell_to_js_object::<ErasedObjectData>(callee_cell);
    let this_val = TracedValue::clone_from_raw(RawValue::from_bits(this_bits)).into_js_value();
    let mut js_args = Vec::with_capacity(args_slice.len());
    for &bits in args_slice {
        js_args.push(TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value());
    }

    let try_exc_pc = if context.vm.pending_exception.is_some() {
        // SAFETY: `opt_root` roots the live `OptCode`.
        unsafe { OptCode::from_cell(opt_root.cell_ptr()).try_exc_pc_for_deopt(deopt_id) }
    } else {
        None
    };

    // SAFETY: `opt_root` roots the live `OptCode`.
    if try_exc_pc.is_none() {
        unsafe {
            let opt = OptCode::from_cell(opt_root.cell_ptr());
            if rc_pin_spill {
                opt.invalidated.set(0);
            } else {
                opt.invalidate();
            }
        }
    }
    let materialized_chain =
        materialize_frame_chain_js(context, opt_root, deopt_id, deopt_buf, try_exc_pc.is_some());

    context.vm.stack.push(this_val);
    context.vm.stack.push(callee_obj.clone());
    let arg_count = js_args.len();
    context.vm.stack.calling_convention_push_arguments(&js_args);

    let setup_res = (|| {
        let function = callee_obj
            .downcast_ref::<OrdinaryFunction>()
            .ok_or_else(|| JsNativeError::typ().with_message("not a callable function"))?;
        let parts = callee_parts(&callee_obj, function, 1, arg_count, context)?;
        enter_ordinary_function(context, &callee_obj, parts, arg_count)
    })();
    if let Err(err) = setup_res {
        for _ in 0..(arg_count + 2) {
            drop(context.vm.stack.pop());
        }
        return Err(err);
    }

    if try_exc_pc.is_none()
        && !rc_pin_spill
        && let Some(fb) = context.vm.frame().feedback.get()
    {
        FeedbackVector::set_optimized_code(fb, None);
        FeedbackVector::reset_tiering_counters(fb);
        if let Some(sfi) = context.vm.frame().code_block.sfi.get() {
            if let Some(base_code) = SharedFunctionInfo::from_cell(sfi).baseline_code_cell() {
                CodeCell::set_opt_code(base_code, None);
            }
            // SAFETY: `opt_root` roots the live `OptCode`.
            let reason = unsafe {
                OptCode::from_cell(opt_root.cell_ptr()).deopt_layouts[deopt_id as usize].reason
            };
            crate::baseline::state::jit_state_mut(context)
                .baseline
                .record_deopt(reason);
            let deopts = SharedFunctionInfo::increment_deopt_count(sfi);
            if super::opt_trace_enabled() {
                let pc = materialized_chain.first().map_or(0, |f| f.pc);
                eprintln!(
                    "[deopt] kind=direct reason={reason:?} pc={pc} deopts={deopts} fn={}",
                    super::format_cb_loc(&context.vm.frame().code_block)
                );
            }
            if deopts >= MAX_DEOPTS_BEFORE_BAIL {
                FeedbackVector::or_flags(fb, feedback_flags::NO_SPECULATION);
            }
        }
    }

    // SAFETY: `opt_root` roots the live `OptCode`.
    let (iter_loop_count, for_in_mask, virtual_args, binding_stack) = unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        (
            opt.iter_loop_count,
            opt.for_in_mask,
            opt.virtual_args,
            opt.binding_stack_for_deopt(deopt_id).map(<[u32]>::to_vec),
        )
    };
    context.vm.frame_mut().set_exit_early(true);
    let moved_generic_stored: Vec<StoredIteratorRecord> = moved_generic_rooted
        .into_iter()
        .map(boa_core::builtins::iterable::IteratorRecord::into_stored)
        .collect();
    if let Some(exc_pc) = try_exc_pc {
        if let Some(outer) = materialized_chain.into_iter().next() {
            write_frame_registers_and_pc(
                context,
                outer.registers,
                exc_pc.saturating_add(1),
                0,
                0,
                0,
                virtual_args,
                None,
                false,
                Vec::new(),
            );
        }
        if let Some(err) = context.vm.pending_exception.take()
            && let ControlFlow::Break(record) = context.handle_error(err)
        {
            if let Some(frame) = context.vm.pop_frame() {
                context.vm.stack.truncate_to_frame(&frame);
            }
            return record.consume();
        }
    } else {
        let _pushed = apply_materialized_chain(
            context,
            materialized_chain,
            base_iter_len,
            iter_loop_count,
            for_in_mask,
            virtual_args,
            binding_stack.as_deref(),
            moved_generic_stored,
        )?;
    }

    context.vm.host_call_depth += 1;
    let result = context.run().consume();
    context.vm.host_call_depth = context.vm.host_call_depth.saturating_sub(1);
    if let Some(frame) = context.vm.pop_frame() {
        context.vm.stack.truncate_to_frame(&frame);
    }
    result
}

/// Materializes the outermost T2 frame on an in-frame `try/catch/finally` exception without
/// invalidating the compiled `OptCode` or bumping `deopt_count`, then dispatches `pending_exception`
/// through `Context::handle_error` at `exc_pc`.
pub(super) fn handle_t2_try_exception(
    context: &mut Context,
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64],
    exc_pc: u32,
    base_iter_len: usize,
) -> ControlFlow<boa_core::vm::CompletionRecord> {
    // SAFETY: `opt_root` roots the live `OptCode`.
    let virtual_args = unsafe { OptCode::from_cell(opt_root.cell_ptr()).virtual_args };
    let materialized = materialize_frame_chain_js(context, opt_root, deopt_id, deopt_buf, true);
    if let Some(outer) = materialized.into_iter().next() {
        write_frame_registers_and_pc(
            context,
            outer.registers,
            exc_pc.saturating_add(1),
            base_iter_len,
            0,
            0,
            virtual_args,
            None,
            false,
            Vec::new(),
        );
    }
    if let Some(err) = context.vm.pending_exception.take() {
        context.handle_error(err)
    } else {
        ControlFlow::Continue(())
    }
}

pub(super) fn handle_t2_deopt(
    context: &mut Context,
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64],
    is_osr: bool,
    rc_pin_spill: bool,
    base_iter_len: usize,
) -> bool {
    // SAFETY: `opt_root` roots the live `OptCode` and no GC runs while reading metadata.
    let (reason, iter_loop_count, for_in_mask, virtual_args, binding_stack, osr_enclosing_pc) = unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        let layout = &opt.deopt_layouts[deopt_id as usize];
        let reason = layout.reason;
        let iter_count = opt.iter_loop_count;
        let for_in = opt.for_in_mask;
        let vargs = opt.virtual_args;
        let bstack = opt.binding_stack_for_deopt(deopt_id).map(<[u32]>::to_vec);
        let enclosing = opt.osr_enclosing_pc;
        if rc_pin_spill {
            opt.invalidated.set(0);
        } else if !(is_osr && reason == DeoptReason::Unreached) {
            opt.invalidate();
        }
        (reason, iter_count, for_in, vargs, bstack, enclosing)
    };
    let materialized = materialize_frame_chain_js(context, opt_root, deopt_id, deopt_buf, false);

    // When a nested inner OSR exits cleanly via `Unreached` back to T1, arm the tiering budget
    // so an eligible enclosing outer loop back-edge can tier up instead of phase-locking on the
    // inner loop.
    if is_osr
        && reason == DeoptReason::Unreached
        && let Some(outer_pc) = osr_enclosing_pc
        && !context.vm.frame().code_block.is_osr_rejected(outer_pc)
        && let Some(fb) = context.vm.frame().feedback.get()
        && (FeedbackVector::flags(fb)
            & (feedback_flags::OSR_FAILED
                | feedback_flags::OSR_QUEUED
                | feedback_flags::NO_SPECULATION))
            == 0
    {
        FeedbackVector::reset_budget(fb, 1);
    }

    // Clear the invalidated optimized code on the active outer frame BEFORE pushing any
    // inlined callee frames on top of `context.vm.frames`.
    if !(rc_pin_spill || (is_osr && reason == DeoptReason::Unreached))
        && let Some(fb) = context.vm.frame().feedback.get()
    {
        crate::baseline::state::jit_state_mut(context)
            .baseline
            .record_deopt(reason);
        let sfi_opt = context.vm.frame().code_block.sfi.get();
        let base_code =
            sfi_opt.and_then(|sfi| SharedFunctionInfo::from_cell(sfi).baseline_code_cell());
        if is_osr {
            if FeedbackVector::osr_code(fb) == Some(opt_root.cell_ptr()) {
                // SAFETY: `opt_root` roots the live `OptCode` cell.
                let next = unsafe { OptCode::from_cell(opt_root.cell_ptr()) }.next_osr_cell();
                FeedbackVector::set_osr_code(fb, next);
                if let Some(bc) = base_code {
                    CodeCell::set_osr_code(bc, next);
                }
            }
            // Cool down OSR ticks so T1 executes enough loop iterations to collect widened
            // feedback instead of recompiling the same OSR loop on the very next back-edge.
            FeedbackVector::reset_profiler_ticks(fb);
        } else {
            FeedbackVector::set_optimized_code(fb, None);
            FeedbackVector::set_osr_code(fb, None);
            FeedbackVector::reset_tiering_counters(fb);
            if let Some(bc) = base_code {
                CodeCell::set_opt_code(bc, None);
                CodeCell::set_osr_code(bc, None);
            }
        }
        if let Some(sfi) = sfi_opt {
            let deopts = SharedFunctionInfo::increment_deopt_count(sfi);
            if super::opt_trace_enabled() {
                let pc = materialized.first().map_or(0, |f| f.pc);
                eprintln!(
                    "[deopt] kind={} reason={reason:?} pc={pc} deopts={deopts} fn={}",
                    if is_osr { "osr" } else { "fn" },
                    super::format_cb_loc(&context.vm.frame().code_block)
                );
            }
            if is_osr && deopts >= MAX_OSR_DEOPTS_BEFORE_BAIL {
                FeedbackVector::or_flags(fb, feedback_flags::OSR_FAILED);
            }
            if deopts >= MAX_DEOPTS_BEFORE_BAIL {
                FeedbackVector::or_flags(fb, feedback_flags::NO_SPECULATION);
            }
        }
    }

    let pushed = apply_materialized_chain(
        context,
        materialized,
        base_iter_len,
        iter_loop_count,
        for_in_mask,
        virtual_args,
        binding_stack.as_deref(),
        Vec::new(),
    )
    .unwrap_or(0);
    if pushed > 0 && context.vm.jit_options.enabled {
        context.vm.jit_check_pending.set(true);
    }
    pushed > 0
}

struct MaterializedFrame {
    callee: Option<JsObject>,
    this_val: JsValue,
    args: Vec<JsValue>,
    registers: Vec<JsValue>,
    pc: u32,
    after_call: Option<u32>,
    is_construct: bool,
}

/// Applies an outer-to-inner chain of materialized frames: restores registers & `pc` on the
/// active outermost VM frame, then pushes and initializes each inlined callee frame in order.
#[allow(clippy::too_many_arguments)]
fn apply_materialized_chain(
    context: &mut Context,
    frames: Vec<MaterializedFrame>,
    base_iter_len: usize,
    iter_loop_count: u8,
    for_in_mask: u16,
    virtual_args: Option<(u16, u32)>,
    binding_stack: Option<&[u32]>,
    moved_generic: Vec<StoredIteratorRecord>,
) -> boa_core::JsResult<usize> {
    let mut iter = frames.into_iter();
    let Some(outer) = iter.next() else {
        return Ok(0);
    };
    write_frame_registers_and_pc(
        context,
        outer.registers,
        outer.pc,
        base_iter_len,
        iter_loop_count,
        for_in_mask,
        virtual_args,
        binding_stack,
        true,
        moved_generic,
    );
    let mut pending_ret_dst = outer.after_call;
    let mut pushed = 0usize;

    for inner in iter {
        let Some(callee_obj) = inner.callee else {
            return Err(JsNativeError::typ()
                .with_message("missing inlined callee during deoptimization")
                .into());
        };
        let arg_count = inner.args.len();
        let construct_this = inner
            .is_construct
            .then(|| inner.this_val.as_object())
            .flatten();
        context.vm.stack.push(inner.this_val);
        context.vm.stack.push(callee_obj.clone());
        context
            .vm
            .stack
            .calling_convention_push_arguments(&inner.args);

        let setup_res = (|| {
            let function = callee_obj
                .downcast_ref::<OrdinaryFunction>()
                .ok_or_else(|| JsNativeError::typ().with_message("not a callable function"))?;
            let parts = callee_parts(&callee_obj, function, 1, arg_count, context)?;
            if let Some(ref this_obj) = construct_this {
                enter_inlined_construct_frame(context, &callee_obj, this_obj, parts, arg_count)
            } else {
                enter_ordinary_function(context, &callee_obj, parts, arg_count)
            }
        })();
        if let Err(err) = setup_res {
            for _ in 0..(arg_count + 2) {
                drop(context.vm.stack.pop());
            }
            return Err(err);
        }

        context.vm.frame_mut().ret_dst = pending_ret_dst.unwrap_or(CallFrame::DISCARD_RET);
        write_frame_registers_and_pc(
            context,
            inner.registers,
            inner.pc,
            0,
            0,
            0,
            None,
            None,
            false,
            Vec::new(),
        );
        pending_ret_dst = inner.after_call;
        pushed += 1;
    }
    Ok(pushed)
}

#[allow(clippy::too_many_arguments)]
fn write_frame_registers_and_pc(
    context: &mut Context,
    registers: Vec<JsValue>,
    pc: u32,
    base_iter_len: usize,
    iter_loop_count: u8,
    for_in_mask: u16,
    virtual_args: Option<(u16, u32)>,
    binding_stack: Option<&[u32]>,
    restore_try_vstack: bool,
    moved_generic: Vec<StoredIteratorRecord>,
) {
    let reg_count = context.vm.frame().code_block.register_count as usize;
    let extra_start = reg_count + 1;
    let extra_len = registers.len().saturating_sub(extra_start);
    let mut extra_iters = Vec::new();
    for (idx, js_val) in registers.into_iter().enumerate() {
        if idx < reg_count {
            let val = TracedValue::from_js_value(js_val);
            context.vm.set_register_raw(idx, val);
        } else if idx == reg_count {
            let val = TracedValue::from_js_value(js_val);
            context.vm.set_return_value_raw(val);
        } else if extra_len >= 2 {
            extra_iters.push(js_val);
        }
    }
    if let Some((args_reg, create_end_pc)) = virtual_args
        && pc >= create_end_pc
        && usize::from(args_reg) < reg_count
    {
        let raw_args = context
            .vm
            .stack
            .get_arguments_raw(context.vm.frame())
            .to_vec();
        let js_args: Vec<JsValue> = raw_args
            .into_iter()
            .map(TracedValue::into_js_value)
            .collect();
        let args_obj =
            boa_core::builtins::function::arguments::UnmappedArguments::new(&js_args, context);
        let tv = TracedValue::from_js_value(args_obj.into());
        context.vm.set_register_raw(usize::from(args_reg), tv);
    }
    if iter_loop_count > 0 && extra_iters.len() >= 2 {
        let mut existing_generic: Vec<Option<StoredIteratorRecord>> = if !moved_generic.is_empty() {
            moved_generic.into_iter().map(Some).collect()
        } else {
            let iters = &mut context.vm.frame_mut().iterators;
            if base_iter_len < iters.len() {
                iters.drain(base_iter_len..).map(Some).collect()
            } else {
                Vec::new()
            }
        };
        let intact = context.protectors().is_intact(ProtectorKind::ArrayIterator);
        let mut cursor = 0usize;
        for loop_id in 0..usize::from(iter_loop_count) {
            let is_for_in = (for_in_mask & (1u16 << loop_id)) != 0;
            if is_for_in {
                if cursor + 3 > extra_iters.len() {
                    break;
                }
                let obj_val = &extra_iters[cursor];
                let keys_val = &extra_iters[cursor + 1];
                let idx_val = &extra_iters[cursor + 2];
                cursor += 3;
                let neg_handle = idx_val
                    .as_i32()
                    .filter(|&n| n < 0)
                    .or_else(|| keys_val.as_i32().filter(|&n| n < 0));
                if let Some(neg) = neg_handle {
                    if let Ok(slot) = usize::try_from(-i64::from(neg) - 1)
                        && let Some(rel) = slot.checked_sub(base_iter_len)
                        && let Some(rec) = existing_generic.get_mut(rel).and_then(Option::take)
                    {
                        context.vm.frame_mut().iterators.push(rec);
                    }
                } else if let Some(idx_i32) = idx_val.as_i32()
                    && idx_i32 >= 0
                    && let Some(obj) = obj_val.as_object()
                    && let Some(keys_obj) = keys_val.as_object()
                {
                    let elems =
                        boa_core::object::elements::Elements::from_cell(keys_obj.cell_ptr());
                    let cap = elems.capacity() as usize;
                    let split = (2usize + idx_i32 as usize).min(cap);
                    let mut visited = Vec::with_capacity(split.saturating_sub(2));
                    let mut remaining = Vec::with_capacity(cap.saturating_sub(split));
                    for i in 2..split {
                        #[allow(clippy::cast_possible_truncation)]
                        if let Some(v) = elems.get_js_value(i as u32)
                            && let Some(s) = v.as_string()
                        {
                            visited.push(s.clone());
                        }
                    }
                    for i in split..cap {
                        #[allow(clippy::cast_possible_truncation)]
                        if let Some(v) = elems.get_js_value(i as u32)
                            && let Some(s) = v.as_string()
                        {
                            remaining.push(s.clone());
                        }
                    }
                    let iter_obj = boa_core::builtins::object::for_in_iterator::ForInIterator::create_for_in_iterator_at(
                        obj,
                        visited,
                        remaining,
                        context,
                    );
                    let rec = boa_core::builtins::iterable::IteratorRecord::with_stepper(
                        iter_obj,
                        JsValue::undefined(),
                        boa_core::builtins::iterable::Stepper::ForIn,
                    )
                    .into_stored();
                    context.vm.frame_mut().iterators.push(rec);
                }
            } else {
                if cursor + 2 > extra_iters.len() {
                    break;
                }
                let arr_val = &extra_iters[cursor];
                let idx_val = &extra_iters[cursor + 1];
                cursor += 2;
                if let Some(idx_i32) = idx_val.as_i32() {
                    if idx_i32 >= 0
                        && let Some(arr) = arr_val.as_object()
                    {
                        let mut rec =
                            StoredIteratorRecord::new_inline_array_at(arr, idx_i32 as u64);
                        if !intact {
                            rec = rec.into_rooted_with_context(context).into_stored();
                        }
                        context.vm.frame_mut().iterators.push(rec);
                    } else if idx_i32 < 0
                        && let Ok(slot) = usize::try_from(-i64::from(idx_i32) - 1)
                        && let Some(rel) = slot.checked_sub(base_iter_len)
                        && let Some(rec) = existing_generic.get_mut(rel).and_then(Option::take)
                    {
                        context.vm.frame_mut().iterators.push(rec);
                    }
                }
            }
        }
    } else if iter_loop_count == 0
        && restore_try_vstack
        && extra_iters.len() == 2
        && extra_iters[0].as_boolean() == Some(true)
    {
        context.vm.stack.push(extra_iters[1].clone());
    }
    if let Some(indices) = binding_stack {
        let bindings = context.vm.frame().code_block.bindings.clone();
        for &bidx in indices {
            if let Some(mut loc) = bindings.get(bidx as usize).cloned() {
                drop(context.find_runtime_binding(&mut loc));
                context.vm.frame_mut().binding_stack.push(loc);
            }
        }
    }
    context.vm.frame_mut().pc = pc;
}

/// Materializes an entire deoptimized frame chain (`outermost .. innermost`) into GC-rooted
/// [`MaterializedFrame`]s, allocating any escape-analyzed [`VirtualObject`]s in exact
/// Moving-GC-safe order matching `boa_mir::lower::deopt::collect_live_values`.
fn materialize_frame_chain_js(
    context: &mut Context,
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64],
    skip_after_call: bool,
) -> Vec<MaterializedFrame> {
    // Phase 1 (zero GC): walk `fs -> fs.outer -> ...` and decode every raw `deopt_buf` slot into
    // GC-rooted `JsValue`s before any heap allocation can occur.
    // SAFETY: `opt_root` roots `OptCode`; no heap allocation occurs in this block.
    let (chain, allocs, slots, mut after_call_ret) = unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        let layout = &opt.deopt_layouts[deopt_id as usize];
        let mut chain = Vec::new();
        let mut seen = Vec::new();
        let mut cur = Some(layout.fs);
        while let Some(fid) = cur.filter(|id| !seen.contains(id)) {
            seen.push(fid);
            let fs = &opt.frame_states[fid.index()];
            cur = fs.outer;
            chain.push(fs.clone());
        }
        let mut slots = Vec::with_capacity(layout.value_reprs.len());
        for (i, &repr) in layout.value_reprs.iter().enumerate() {
            let bits = deopt_buf.get(i).copied().unwrap_or(UNDEFINED_BITS);
            let raw = decode_deopt_slot(bits, repr);
            slots.push(TracedValue::clone_from_raw(raw).into_js_value());
        }
        let after_call_ret = if skip_after_call {
            None
        } else {
            chain.first().and_then(|inner| {
                inner.after_call.map(|_| {
                    let ret_bits = deopt_buf
                        .get(layout.value_reprs.len())
                        .copied()
                        .unwrap_or(UNDEFINED_BITS);
                    TracedValue::clone_from_raw(RawValue::from_bits(ret_bits)).into_js_value()
                })
            })
        };
        let has_mat = chain.iter().any(|fs| {
            matches!(fs.this, FsValue::Materialize(_))
                || matches!(fs.context, FsValue::Materialize(_))
                || fs
                    .args
                    .iter()
                    .chain(&fs.registers)
                    .any(|v| matches!(v, FsValue::Materialize(_)))
        });
        let allocs = if has_mat {
            opt.allocations.to_vec()
        } else {
            Vec::new()
        };
        (chain, allocs, slots, after_call_ret)
    };

    // Phase 2 (Moving-GC safe): walk `chain` inner-to-outer in exact lockstep with
    // `boa_mir::lower::deopt::collect_live_values`, sharing `cursor` and `mat_cache`.
    let mut cursor = 0usize;
    let mut mat_cache: FxHashMap<AllocId, JsValue> = FxHashMap::default();
    let mut frames_inner_to_outer = Vec::with_capacity(chain.len());

    for (depth_idx, fs) in chain.iter().enumerate() {
        let this_val = resolve_fs_value(
            fs.this,
            &mut cursor,
            &slots,
            &allocs,
            opt_root,
            &mut mat_cache,
            context,
        );
        let context_val = resolve_fs_value(
            fs.context,
            &mut cursor,
            &slots,
            &allocs,
            opt_root,
            &mut mat_cache,
            context,
        );
        let mut args = Vec::with_capacity(fs.args.len());
        for &fv in &fs.args {
            args.push(resolve_fs_value(
                fv,
                &mut cursor,
                &slots,
                &allocs,
                opt_root,
                &mut mat_cache,
                context,
            ));
        }
        let mut registers = Vec::with_capacity(fs.registers.len());
        for &fv in &fs.registers {
            registers.push(resolve_fs_value(
                fv,
                &mut cursor,
                &slots,
                &allocs,
                opt_root,
                &mut mat_cache,
                context,
            ));
        }
        if depth_idx == 0
            && let (Some(dst_reg), Some(ret_val)) = (fs.after_call, after_call_ret.take())
        {
            let idx = usize::from(dst_reg.raw());
            if idx < registers.len() {
                registers[idx] = ret_val;
            }
        }
        let callee = if fs.outer.is_some() {
            if let Some(dyn_callee) = context_val.as_object() {
                Some(dyn_callee)
            } else {
                // Re-read the (possibly GC-relocated) callee cell from `OptCode::const_pool`.
                // SAFETY: `opt_root` keeps `OptCode` and its traced `const_pool` live.
                let raw = unsafe {
                    let opt = OptCode::from_cell(opt_root.cell_ptr());
                    opt.const_pool
                        .get(fs.function.raw() as usize)
                        .map_or(RawValue::UNDEFINED, core::cell::Cell::get)
                };
                boa_heap::cell_ptr_from_raw_value(raw).map(cell_to_js_object::<ErasedObjectData>)
            }
        } else {
            None
        };
        let is_construct = matches!(
            fs.context,
            FsValue::Const(ConstVal::Raw(r)) if r.to_bits() == RawValue::TRUE.to_bits()
        );
        frames_inner_to_outer.push(MaterializedFrame {
            callee,
            this_val,
            args,
            registers,
            pc: fs.bytecode_offset,
            after_call: fs.after_call.map(|r| u32::from(r.raw())),
            is_construct,
        });
    }

    frames_inner_to_outer.reverse();
    frames_inner_to_outer
}

fn resolve_fs_value(
    fv: FsValue,
    cursor: &mut usize,
    slots: &[JsValue],
    allocs: &[VirtualObject],
    opt_root: &TempRoot,
    mat_cache: &mut FxHashMap<AllocId, JsValue>,
    context: &mut Context,
) -> JsValue {
    match fv {
        FsValue::Value(_) => {
            let val = slots.get(*cursor).cloned().unwrap_or_default();
            *cursor += 1;
            val
        }
        FsValue::Const(c) => {
            // SAFETY: `opt_root` keeps `OptCode` live and relocated across any prior materializations.
            let raw = unsafe {
                let opt = OptCode::from_cell(opt_root.cell_ptr());
                decode_const_val(c, &opt.const_pool)
            };
            TracedValue::clone_from_raw(raw).into_js_value()
        }
        FsValue::Undefined | FsValue::OptimizedOut => JsValue::undefined(),
        FsValue::Materialize(aid) => {
            if let Some(existing) = mat_cache.get(&aid) {
                return existing.clone();
            }
            let Some(vobj) = allocs.get(aid.index()) else {
                return JsValue::undefined();
            };
            // Resolve `existing` and every field value first so `cursor` advances identically
            // to `boa_mir::lower::deopt::collect_fs_value`.
            let existing_val = vobj.existing.map(|ex| {
                resolve_fs_value(ex, cursor, slots, allocs, opt_root, mat_cache, context)
            });
            let mut field_vals = Vec::with_capacity(vobj.fields.len());
            for &field_fv in &vobj.fields {
                field_vals.push(resolve_fs_value(
                    field_fv, cursor, slots, allocs, opt_root, mat_cache, context,
                ));
            }
            if let Some(ex_val) = existing_val.as_ref() {
                if ex_val.is_null() {
                    mat_cache.insert(aid, JsValue::null());
                    return JsValue::null();
                }
                if let Some(ex_obj) = ex_val.as_object() {
                    let out = JsValue::from(ex_obj.clone());
                    mat_cache.insert(aid, out.clone());
                    return out;
                }
            }
            // Fetch the up-to-date (possibly GC-relocated) shape cell from `OptCode::const_pool`.
            // SAFETY: `opt_root` roots `OptCode` and its traced `const_pool`.
            let shape_raw = unsafe {
                let opt = OptCode::from_cell(opt_root.cell_ptr());
                opt.const_pool
                    .get(vobj.shape.index())
                    .map_or(RawValue::UNDEFINED, core::cell::Cell::get)
            };
            let Some(shape_cell) = boa_heap::cell_ptr_from_raw_value(shape_raw) else {
                return JsValue::undefined();
            };
            // SAFETY: `shape_cell` is a live `ShapeCell` under no-GC before allocation.
            let is_map =
                unsafe { ShapeCell::from_cell(shape_cell) }.instance_type == InstanceType::Map;
            let obj_cell = if is_map {
                alloc_map_cell_in(shape_cell, ObjectFlags::EMPTY, None, &mut context.heap)
            } else {
                alloc_ordinary_cell_in(shape_cell, ObjectFlags::EMPTY, &mut context.heap)
            };
            let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
            for (&off, val) in vobj.field_offsets.iter().zip(field_vals) {
                let off_usize = off as usize;
                if off_usize >= INOBJECT_SLOTS_OFFSET
                    && (off_usize - INOBJECT_SLOTS_OFFSET).is_multiple_of(CELL_ALIGN)
                {
                    let slot_idx = (off_usize - INOBJECT_SLOTS_OFFSET) / CELL_ALIGN;
                    cell_set_inobject(obj.cell_ptr(), slot_idx, TracedValue::from_js_value(val));
                }
            }
            let out = JsValue::from(obj);
            mat_cache.insert(aid, out.clone());
            out
        }
    }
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
