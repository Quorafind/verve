//! Monomorphic and 1–4 target polymorphic JS function & constructor inlining for T2 SSA MIR
//! (JIT v2 O3 + O6).
//!
//! General JS callees are inlined with exact multi-frame `FrameState.outer` chains so arbitrary
//! heap stores, nested `CallJs` calls, and cold deopt exits reconstruct both the caller and
//! every inlined callee frame seamlessly on deoptimization.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, OBJECT_SLOTS_OFFSET, call_state};
use boa_mir::{
    BitOp, BlockId, CallTarget, ConstVal, DeoptReason, FieldKind, FsId, HeapRef, IntCmp, Op, Repr,
    Terminator, TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use crate::Context;
use crate::builtins::function::ThisMode;
use crate::object::cell::{
    cell_ctor_super_ptr, cell_function_ctor_info, cell_function_direct_info,
    cell_function_feedback_cell, cell_function_initial_shape, cell_function_inline_info,
    cell_header, cell_shape_ptr,
};
use crate::object::dictionary::{NAME_DICT_VERSION_OFFSET, NameDictionary};
use crate::object::prototype::existing_valid_cell;
use crate::object::shape::slot::SlotAttributes;
use crate::object::shape::v2::{PropertyKind, ShapeCell, SlotLocation};
use crate::object::slots::SlotArray;
use crate::property::PropertyKey;
use crate::vm::CodeBlock;
use crate::vm::feedback::FeedbackCell;
use crate::vm::opcode::{Instruction, RegisterOperand};

use super::emit_mem::fixed_slot_off;
use super::graph::{
    BuildFailure, DecodedInst, GraphCtx, InlineFrame, PendingPolyMethod, ScannedT2, branch_target,
    compute_reg_liveness, scan_ctor_bytecode, scan_for_t2,
};
use super::snapshot::{BindingMeta, IcPlan, MonoIc, OptSnapshot};

/// Maximum nested inlining depth for general callees.
pub(super) const MAX_INLINE_DEPTH: u8 = 4;
/// Extra nested inlining depth granted to small loop-free leaf callees (`<= SMALL_LEAF_MAX_LEN`).
const SMALL_LEAF_EXTRA_DEPTH: u8 = 2;
/// Hard ceiling on nested inlining depth including small-leaf depth extension.
pub(super) const MAX_TOTAL_INLINE_DEPTH: u8 = MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH;
/// Maximum bytecode length for small leaf callees eligible for extra depth and half budget cost.
const SMALL_LEAF_MAX_LEN: usize = 320;
/// Maximum callee bytecode size in bytes eligible for inlining.
const MAX_INLINE_BYTECODE_LEN: usize = 1200;
/// Maximum callee virtual registers eligible for inlining.
const MAX_INLINE_REGISTERS: u32 = 32;
/// Total bytecode-byte budget inlined into a single top-level T2 function.
pub(super) const MAX_TOTAL_INLINE_BYTECODE: usize = 3600;
/// Outer-function bytecode size at or below which a higher polymorphic-dispatch budget applies.
pub(super) const MEDIUM_CALLER_BYTECODE_LEN: usize = 800;
/// Expanded bytecode-byte budget for compact dispatch-loop callers (e.g. scheduler loops).
pub(super) const MAX_MEDIUM_CALLER_INLINE_BYTECODE: usize = 5200;
/// Maximum bytecode length for a tiny single-loop helper inlined into a compact loop-free caller.
const SMALL_LOOP_CALLEE_IN_COMPACT_CALLER: usize = 160;
/// Maximum bytecode length for loop-containing callees inlined into loop-free or large callers.
const MAX_LOOP_CALLEE_IN_LARGE_CALLER: usize = 320;
/// Outer-function bytecode size above which large loop callees compile independently instead of
/// being duplicated into the outer CFG (preventing giant CFGs & deopt-slot blowups).
const LARGE_CALLER_BYTECODE_LEN: usize = 1200;
/// Safety headroom kept below `MAX_DEOPT_SLOTS` when deciding whether to inline another frame.
const DEOPT_SLOT_HEADROOM: usize = 64;
/// Minimum MIR instruction ceiling for non-leaf inlining in compact callers (scaled up for
/// larger callers like `raytrace::trace` up to `MAX_INLINE_MIR_INSTS_CAP`).
const MIN_INLINE_MIR_INSTS: usize = 520;
const MAX_INLINE_MIR_INSTS_CAP: usize = 1200;
/// Extra MIR instruction headroom granted to loop-free small helpers (`<= SMALL_LEAF_MAX_LEN`,
/// e.g. `Vec3` arithmetic methods) so scalar replacement (SRA) still eliminates temporary objects.
const SMALL_HELPER_MIR_HEADROOM: usize = 360;

/// Outcome of attempting to inline a call or constructor at the current MIR site.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineOutcome {
    /// Target was not eligible for inlining; emit general fallback or decline.
    NotInlined,
    /// Target was inlined and control continues in the current MIR block.
    Continued,
    /// Target was inlined in-place and terminated the current block via `Deopt`.
    Terminated,
}

/// Single prototype-chain node guard used when no shared `ValidityCell` exists yet.
#[derive(Clone, Copy)]
pub(super) enum ProtoNodeGuard {
    Shape {
        proto: CellPtr,
        shape: CellPtr,
    },
    Dict {
        proto: CellPtr,
        shape: CellPtr,
        dict: CellPtr,
        version: u32,
    },
}

/// Runtime guard validating that no prototype in the constructor's chain gained a conflicting setter.
#[derive(Clone)]
pub(super) enum ProtoChainGuard {
    Validity(CellPtr),
    Chain(Vec<ProtoNodeGuard>),
}

/// Single constructor stage inside an inlined base or derived constructor chain (`Derived -> ... -> Base`).
pub(super) struct CtorStage {
    pub(super) fn_cell: CellPtr,
    pub(super) ctor_shape: CellPtr,
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) is_strict: bool,
    pub(super) env_cell: Option<CellPtr>,
    pub(super) store_slots: FxHashMap<u32, u32>,
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) leaders: Vec<u32>,
    pub(super) live_in: FxHashMap<u32, u128>,
    pub(super) snap: Box<OptSnapshot>,
    /// First PC after all `this.<prop> = ...` stores where post-init method calls begin
    /// (transitions `InlineFrame::Ctor` into `InlineFrame::Call { is_construct: true }`).
    pub(super) tail_call_pc: Option<u32>,
}

/// Zero-GC snapshot of a verified monomorphic base or derived constructor chain eligible for T2 inlining.
pub(super) struct InlineCtor {
    pub(super) proto_dyn_idx: u32,
    pub(super) expected_proto: CellPtr,
    pub(super) proto_guard: ProtoChainGuard,
    pub(super) final_shape: CellPtr,
    pub(super) final_words: u16,
    /// Ordered outer-to-inner (`stages[0]` = leaf constructor being `new`-ed, `stages[last]` = base).
    pub(super) stages: Vec<CtorStage>,
}

/// Active constructor-chain emission state held on `GraphCtx` while lowering `new Derived(...)`.
pub(super) struct ActiveCtorChain {
    /// Super stages remaining to be consumed by `SuperCall` / `SuperCallDerived` (top = direct super).
    pub(super) pending_supers: Vec<CtorStage>,
    /// Consumed super stages stored in consumption order so `InlineCtor` can be restored cleanly.
    pub(super) completed_supers: Vec<CtorStage>,
    /// Outer caller `FrameState` immediately after `ConstructReg`, used by Phase 3 tail calls.
    pub(super) caller_after_fs: Option<FsId>,
    /// Outer caller `FrameState` at `ConstructReg`, used by pre-Phase-3 guards.
    pub(super) caller_fs: FsId,
    /// Optional Phase 3 activation info for the active stage: `(tail_call_pc, fn_href, raw_args)`.
    pub(super) cur_tail: Option<(u32, HeapRef, Vec<ValueId>)>,
    /// Full raw arguments of the active stage (forwarded verbatim by `SuperCallDerived`).
    pub(super) cur_raw_args: Vec<ValueId>,
    pub(super) cur_raw_arg_tys: Vec<TypeSet>,
}

/// Snapshot classification for a monomorphic constructor target.
pub(super) enum CtorSnap {
    Ready(InlineCtor),
    WarmingUp,
    Unsupported,
}

const CALLEE_FLAG_STRICT: u8 = 1 << 0;
const CALLEE_FLAG_USES_THIS: u8 = 1 << 1;
const CALLEE_FLAG_HAS_LOOP: u8 = 1 << 2;
const CALLEE_FLAG_SMALL_LEAF: u8 = 1 << 3;
const CALLEE_FLAG_WARM_DEOPT: u8 = 1 << 4;
const CALLEE_FLAG_MULTI_LOOP: u8 = 1 << 5;

/// Zero-GC snapshot of a verified ordinary JS callee eligible for T2 multi-frame inlining.
pub(super) struct InlineCallee {
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) bytecode_len: usize,
    pub(super) invocation_count: u32,
    flags: u8,
    pub(super) env_cell: Option<CellPtr>,
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) all_leaders: Vec<u32>,
    pub(super) reachable: Vec<u32>,
    pub(super) live_in: FxHashMap<u32, u128>,
    pub(super) snap: Box<OptSnapshot>,
}

impl InlineCallee {
    #[inline]
    const fn strict(&self) -> bool {
        (self.flags & CALLEE_FLAG_STRICT) != 0
    }
    #[inline]
    const fn uses_this(&self) -> bool {
        (self.flags & CALLEE_FLAG_USES_THIS) != 0
    }
    #[inline]
    const fn has_loop(&self) -> bool {
        (self.flags & CALLEE_FLAG_HAS_LOOP) != 0
    }
    #[inline]
    const fn has_multi_loop(&self) -> bool {
        (self.flags & CALLEE_FLAG_MULTI_LOOP) != 0
    }
    #[inline]
    const fn is_small_leaf(&self) -> bool {
        (self.flags & CALLEE_FLAG_SMALL_LEAF) != 0
    }
    #[inline]
    const fn warm_for_cold_deopt(&self) -> bool {
        (self.flags & CALLEE_FLAG_WARM_DEOPT) != 0
    }
}

/// Captures a zero-GC [`InlineCallee`] snapshot if `target_cell` is a small, same-realm,
/// ordinary JS function safe to inline with multi-frame `FrameState.outer` materialization.
pub(super) fn snapshot_inline_callee(
    context: &mut Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> Option<InlineCallee> {
    if depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH {
        return None;
    }
    let (code, target_global, env_clean) = cell_function_inline_info(target_cell)?;
    if target_global != caller_global || !env_clean {
        return None;
    }
    if !code.is_ordinary()
        || code.is_class_constructor()
        || code.is_derived_constructor()
        || code.in_class_field_initializer()
        || code.has_binding_identifier()
        || !code.handlers.is_empty()
    {
        return None;
    }
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty()
        || bytes.len() > MAX_INLINE_BYTECODE_LEN
        || code.register_count > MAX_INLINE_REGISTERS
    {
        return None;
    }

    // Support up to one captured lexical/module `ContextCell` (e.g. CJS/ESM top-level constants).
    let mut single_env_idx: Option<u32> = None;
    for b in &code.bindings {
        if let BindingLocatorScope::Stack(env_idx) = b.scope() {
            if let Some(prev) = single_env_idx
                && prev != env_idx
            {
                return None;
            }
            single_env_idx = Some(env_idx);
        }
    }
    let env_cell = if let Some(idx) = single_env_idx {
        let (_, direct_clean, env_bits) = cell_function_direct_info(target_cell, Some(idx))?;
        if !direct_clean {
            return None;
        }
        let addr = RawValue::from_bits(env_bits).as_pointer_addr()?;
        Some(CellPtr::from_addr(addr)?)
    } else {
        None
    };

    let scanned = scan_for_t2(bytes, &[])?;
    let back_edges = scanned
        .decoded
        .iter()
        .filter(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc))
        .count();
    // Never inline multi-loop compute kernels (e.g. 3-nested `linSolve`); let them compile and
    // OSR/T2 once on their own instead of duplicating giant CFGs into wrapper callers.
    if back_edges >= 2 {
        return None;
    }
    let fb_cell = cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector());
    if fb_cell.is_some_and(|fb| {
        (crate::vm::feedback::FeedbackVector::flags(fb)
            & (boa_jit_abi::feedback_flags::NO_SPECULATION
                | boa_jit_abi::feedback_flags::T2_FAILED))
            != 0
    }) {
        return None;
    }
    let has_loop = back_edges > 0;
    let has_call = scanned.decoded.iter().any(|d| match d.instr {
        Instruction::CallReg { slot, .. } => !is_fast_builtin_call_site(fb_cell, u32::from(slot)),
        _ => false,
    });
    let is_small_leaf = !has_loop && !has_call && bytes.len() <= SMALL_LEAF_MAX_LEN;
    if !is_small_leaf && depth >= MAX_INLINE_DEPTH {
        return None;
    }
    let uses_this = scanned
        .decoded
        .iter()
        .any(|d| matches!(d.instr, Instruction::This { .. }));
    if uses_this && code.this_mode == ThisMode::Lexical {
        return None;
    }
    if !check_vstack_balanced(&scanned) {
        return None;
    }

    let invocation_count = fb_cell.map_or(0, crate::vm::feedback::FeedbackVector::invocation_count);
    let callee_warm = warm_for_cold_deopt || invocation_count >= 16;
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        &code,
        fb_cell,
        depth + 1,
        callee_warm,
        env_cell,
        Some(target_cell),
    );
    if !callee_snapshot_ready(&scanned, code.register_count as usize, &snap, callee_warm) {
        return None;
    }
    let live_in = compute_reg_liveness(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
    );
    let flags = (u8::from(code.strict()) * CALLEE_FLAG_STRICT)
        | (u8::from(uses_this) * CALLEE_FLAG_USES_THIS)
        | (u8::from(has_loop) * CALLEE_FLAG_HAS_LOOP)
        | (u8::from(is_small_leaf) * CALLEE_FLAG_SMALL_LEAF)
        | (u8::from(callee_warm) * CALLEE_FLAG_WARM_DEOPT)
        | (u8::from(back_edges >= 2) * CALLEE_FLAG_MULTI_LOOP);
    Some(InlineCallee {
        reg_count: code.register_count as usize,
        max_arg_count: scanned.max_arg_count,
        bytecode_len: bytes.len(),
        invocation_count,
        flags,
        env_cell,
        decoded: scanned.decoded,
        all_leaders: scanned.all_leaders,
        reachable: scanned.reachable,
        live_in,
        snap: Box::new(snap),
    })
}

/// Returns `true` when a `CallReg` feedback slot is monomorphically bound to a zero-overhead
/// T2-lowered builtin (`Array.prototype.push`/`pop` or `Math.*`), preserving `is_small_leaf`.
fn is_fast_builtin_call_site(fb_cell: Option<CellPtr>, slot: u32) -> bool {
    use crate::builtins::{Array, Math};
    use crate::native_function::{NativeFunctionObject, NativeFunctionPointer};
    use crate::object::cell::cell_try_downcast_ref;
    use crate::vm::feedback::FeedbackVector;

    let Some(fb) = fb_cell else {
        return false;
    };
    let (state, target_opt, _) = FeedbackVector::call_feedback(fb, slot);
    if state != call_state::MONOMORPHIC_FN {
        return false;
    }
    let Some(target) = target_opt else {
        return false;
    };
    let Some(fp) =
        cell_try_downcast_ref::<NativeFunctionObject>(target).and_then(|nf| nf.f.as_fn_ptr())
    else {
        return false;
    };
    let builtins: [NativeFunctionPointer; 9] = [
        Array::push,
        Array::pop,
        Math::abs,
        Math::sqrt,
        Math::floor,
        Math::ceil,
        Math::trunc,
        Math::imul,
        Math::clz32,
    ];
    builtins.iter().any(|&b| core::ptr::fn_addr_eq(fp, b))
}

/// Maximum static class inheritance depth (`Derived -> ... -> Base`) inlined by T2.
const MAX_DERIVED_CTOR_CHAIN: usize = 4;

struct RawCtorStage {
    fn_cell: CellPtr,
    ctor_shape: CellPtr,
    code: crate::heap::HeapBox<CodeBlock>,
    is_derived: bool,
    env_cell: Option<CellPtr>,
    decoded: Vec<DecodedInst>,
    leaders: Vec<u32>,
    max_arg_count: u32,
}

/// Captures a zero-GC [`CtorSnap`] if `target_cell` is a small, same-realm, acyclic
/// base or derived class constructor chain whose `this.<prop> = ...` transition chain is warmed up.
pub(super) fn snapshot_inline_ctor(
    context: &mut Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> CtorSnap {
    if depth >= MAX_TOTAL_INLINE_DEPTH {
        return CtorSnap::Unsupported;
    }

    // Step 1: Collect outer-to-inner static inheritance chain `Derived -> ... -> Base`.
    let mut raw_stages: Vec<RawCtorStage> = Vec::with_capacity(MAX_DERIVED_CTOR_CHAIN);
    let mut cur_cell = target_cell;
    loop {
        if raw_stages.len() >= MAX_DERIVED_CTOR_CHAIN
            || raw_stages.iter().any(|s| s.fn_cell == cur_cell)
        {
            return CtorSnap::Unsupported;
        }
        let Some((code, target_global, env_clean, is_derived)) = cell_function_ctor_info(cur_cell)
        else {
            return CtorSnap::Unsupported;
        };
        if target_global != caller_global || !env_clean || !code.handlers.is_empty() {
            return CtorSnap::Unsupported;
        }
        if cell_function_feedback_cell(cur_cell)
            .and_then(|fc| FeedbackCell::from_cell(fc).vector())
            .is_some_and(|fb| {
                (crate::vm::feedback::FeedbackVector::flags(fb)
                    & (boa_jit_abi::feedback_flags::NO_SPECULATION
                        | boa_jit_abi::feedback_flags::T2_FAILED))
                    != 0
            })
        {
            return CtorSnap::Unsupported;
        }
        let bytes = &code.bytecode.bytes;
        if bytes.is_empty()
            || bytes.len() > MAX_INLINE_BYTECODE_LEN
            || code.register_count > MAX_INLINE_REGISTERS
        {
            return CtorSnap::Unsupported;
        }
        let mut single_env_idx: Option<u32> = None;
        for b in &code.bindings {
            if let BindingLocatorScope::Stack(env_idx) = b.scope() {
                if let Some(prev) = single_env_idx
                    && prev != env_idx
                {
                    return CtorSnap::Unsupported;
                }
                single_env_idx = Some(env_idx);
            }
        }
        let env_cell = if let Some(idx) = single_env_idx {
            let Some((_, direct_clean, env_bits)) = cell_function_direct_info(cur_cell, Some(idx))
            else {
                return CtorSnap::Unsupported;
            };
            if !direct_clean {
                return CtorSnap::Unsupported;
            }
            let Some(addr) = RawValue::from_bits(env_bits).as_pointer_addr() else {
                return CtorSnap::Unsupported;
            };
            let Some(c) = CellPtr::from_addr(addr) else {
                return CtorSnap::Unsupported;
            };
            Some(c)
        } else {
            None
        };

        let Some((decoded, leaders, max_arg_count)) = scan_ctor_bytecode(bytes) else {
            return CtorSnap::Unsupported;
        };
        if decoded
            .iter()
            .any(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc))
        {
            return CtorSnap::Unsupported;
        }

        let (ctor_shape, next_super) = if is_derived {
            let Some((sh, sup)) = cell_ctor_super_ptr(cur_cell) else {
                return CtorSnap::Unsupported;
            };
            (sh, Some(sup))
        } else {
            (cell_shape_ptr(cur_cell), None)
        };

        raw_stages.push(RawCtorStage {
            fn_cell: cur_cell,
            ctor_shape,
            code,
            is_derived,
            env_cell,
            decoded,
            leaders,
            max_arg_count,
        });
        if let Some(sup) = next_super {
            cur_cell = sup;
        } else {
            break;
        }
    }

    // Step 2: Validate leaf constructor's warmed-up `initial_shape` and `prototype` slot.
    let Some(init_shape) = cell_function_initial_shape(target_cell) else {
        return CtorSnap::WarmingUp;
    };
    // SAFETY: `init_shape` is a live `ShapeCell` referenced by `target_cell` under no-GC.
    let init_sc = unsafe { ShapeCell::from_cell(init_shape) };
    if !init_sc.is_ordinary_kind()
        || init_sc.is_dictionary()
        || init_sc.is_exclusive()
        || init_sc.property_count.get() != 0
    {
        return CtorSnap::Unsupported;
    }
    if init_sc.construction_counter.get() > 0 {
        return CtorSnap::WarmingUp;
    }
    let Some(expected_proto) = init_sc.prototype_ptr() else {
        return CtorSnap::Unsupported;
    };

    let leaf_ctor_shape = raw_stages[0].ctor_shape;
    // SAFETY: `leaf_ctor_shape` is a live `ShapeCell` under no-GC.
    let ctor_sc = unsafe { ShapeCell::from_cell(leaf_ctor_shape) };
    if ctor_sc.is_dictionary() {
        return CtorSnap::Unsupported;
    }
    let proto_key = PropertyKey::String(crate::js_string!("prototype"));
    let Some(proto_details) = ctor_sc.lookup(&proto_key) else {
        return CtorSnap::Unsupported;
    };
    if proto_details.kind != PropertyKind::Data {
        return CtorSnap::Unsupported;
    }
    let SlotLocation::OutOfObject(proto_dyn_idx) = proto_details.location else {
        return CtorSnap::Unsupported;
    };
    let Some(slots_arr) = SlotArray::from_raw_value(cell_header(target_cell).slots.get()) else {
        return CtorSnap::Unsupported;
    };
    if proto_dyn_idx >= slots_arr.used()
        || RawValue::from_bits(slots_arr.get(proto_dyn_idx).to_bits()).as_pointer_addr()
            != Some(expected_proto.addr())
    {
        return CtorSnap::Unsupported;
    }

    // Step 3: Determine which stage (if any) may carry post-init tail method calls: only the
    // outermost non-default-derived stage so all `this.<prop> = ...` stores precede any call.
    let mut tail_eligible_idx: Option<usize> = None;
    for (idx, stage) in raw_stages.iter().enumerate() {
        if !is_default_derived_ctor(&stage.decoded) {
            tail_eligible_idx = Some(idx);
            break;
        }
    }

    // Step 4: Simulate `this.<prop> = ...` transitions inner-to-outer (`Base -> ... -> Derived`).
    let mut cur_shape = init_shape;
    let mut added_keys: Vec<PropertyKey> = Vec::new();
    let mut analyzed: Vec<(FxHashMap<u32, u32>, Option<u32>)> =
        vec![(FxHashMap::default(), None); raw_stages.len()];
    for idx in (0..raw_stages.len()).rev() {
        let stage = &raw_stages[idx];
        let allow_tail = depth < MAX_INLINE_DEPTH && tail_eligible_idx == Some(idx);
        match analyze_ctor_stage(
            &stage.code,
            &stage.decoded,
            stage.is_derived,
            allow_tail,
            cur_shape,
        ) {
            CtorBodyPlan::Ready(next_shape, store_slots, stage_keys, tail_call_pc) => {
                cur_shape = next_shape;
                added_keys.extend(stage_keys);
                analyzed[idx] = (store_slots, tail_call_pc);
            }
            CtorBodyPlan::WarmingUp => return CtorSnap::WarmingUp,
            CtorBodyPlan::Unsupported => return CtorSnap::Unsupported,
        }
    }

    // SAFETY: `cur_shape` is a live `ShapeCell` under no-GC.
    let final_words = unsafe { ShapeCell::from_cell(cur_shape) }
        .instance_words
        .get();
    if final_words < 4 {
        return CtorSnap::Unsupported;
    }
    let Some(proto_guard) = snapshot_proto_chain_guard(expected_proto, &added_keys) else {
        return CtorSnap::Unsupported;
    };

    // Step 5: Capture snapshots and validate readiness for every stage.
    let mut stages: Vec<CtorStage> = Vec::with_capacity(raw_stages.len());
    for (stage, (store_slots, tail_call_pc)) in raw_stages.into_iter().zip(analyzed) {
        let fb_cell = cell_function_feedback_cell(stage.fn_cell)
            .and_then(|fc| FeedbackCell::from_cell(fc).vector());
        let stage_warm = warm_for_cold_deopt
            || fb_cell
                .is_some_and(|fb| crate::vm::feedback::FeedbackVector::invocation_count(fb) >= 16);
        let snap = OptSnapshot::capture_with_depth_and_env(
            context,
            &stage.code,
            fb_cell,
            depth + 1,
            stage_warm,
            stage.env_cell,
            Some(stage.fn_cell),
        );
        if !ctor_snapshot_ready(
            &stage.decoded,
            stage.code.register_count as usize,
            &snap,
            &store_slots,
            tail_call_pc,
        ) {
            return CtorSnap::Unsupported;
        }
        let live_in = if tail_call_pc.is_some() {
            compute_reg_liveness(
                &stage.decoded,
                &stage.leaders,
                stage.code.register_count as usize,
            )
        } else {
            FxHashMap::default()
        };
        stages.push(CtorStage {
            fn_cell: stage.fn_cell,
            ctor_shape: stage.ctor_shape,
            reg_count: stage.code.register_count as usize,
            max_arg_count: stage.max_arg_count,
            is_strict: stage.code.strict(),
            env_cell: stage.env_cell,
            store_slots,
            decoded: stage.decoded,
            leaders: stage.leaders,
            live_in,
            snap: Box::new(snap),
            tail_call_pc,
        });
    }

    CtorSnap::Ready(InlineCtor {
        proto_dyn_idx,
        expected_proto,
        proto_guard,
        final_shape: cur_shape,
        final_words,
        stages,
    })
}

fn is_default_derived_ctor(decoded: &[DecodedInst]) -> bool {
    decoded.len() >= 4
        && matches!(decoded[0].instr, Instruction::SuperCallDerived)
        && decoded.iter().all(|d| {
            matches!(
                d.instr,
                Instruction::SuperCallDerived
                    | Instruction::PopIntoRegister { .. }
                    | Instruction::BindThisValue { .. }
                    | Instruction::SetAccumulator { .. }
                    | Instruction::CheckReturn
                    | Instruction::Return
            )
        })
}

enum CtorBodyPlan {
    Ready(CellPtr, FxHashMap<u32, u32>, Vec<PropertyKey>, Option<u32>),
    WarmingUp,
    Unsupported,
}

#[allow(clippy::too_many_lines)]
fn analyze_ctor_stage(
    code: &CodeBlock,
    decoded: &[DecodedInst],
    is_derived: bool,
    allow_tail_calls: bool,
    init_shape: CellPtr,
) -> CtorBodyPlan {
    let reg_count = code.register_count as usize;
    let mut reg_is_this = vec![false; reg_count];
    let mut reg_is_undef = vec![false; reg_count];
    let mut reg_is_cur_fn = vec![false; reg_count];
    let mut reg_is_super_ctor = vec![false; reg_count];
    let mut vstack_flags: Vec<(bool, bool, bool)> = Vec::new();
    let mut cur_shape = init_shape;
    let mut store_slots: FxHashMap<u32, u32> = FxHashMap::default();
    let mut added_keys: Vec<PropertyKey> = Vec::new();
    let mut active_branch_end = 0u32;
    let mut seen_super_call = !is_derived;
    let mut pending_super_bind = false;
    let mut tail_call_pc: Option<u32> = None;
    let default_attrs =
        SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE;

    for item in decoded {
        // Once in Phase 3 (post-init tail method calls), disallow adding new properties or
        // returning a non-undefined/non-this value while allowing normal T2 method/property ops.
        if tail_call_pc.is_some() {
            if let Some(target) = branch_target(&item.instr) {
                if !vstack_flags.is_empty() || target <= item.pc {
                    return CtorBodyPlan::Unsupported;
                }
                active_branch_end = active_branch_end.max(target);
                continue;
            }
            match item.instr {
                Instruction::SuperCall { .. }
                | Instruction::SuperCallDerived
                | Instruction::BindThisValue { .. }
                | Instruction::GetFunctionObject { .. }
                | Instruction::GetPrototype { .. }
                | Instruction::SetPropertyByName { .. }
                | Instruction::SetPropertyByValue { .. }
                | Instruction::SetRegisterFromAccumulator { .. } => {
                    return CtorBodyPlan::Unsupported;
                }
                Instruction::StoreUndefined { dst } => {
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = true;
                }
                Instruction::This { dst } => {
                    let d = usize::from(dst);
                    reg_is_this[d] = true;
                    reg_is_undef[d] = false;
                }
                Instruction::Move { dst, src } => {
                    let (d, s) = (usize::from(dst), usize::from(src));
                    reg_is_this[d] = reg_is_this[s];
                    reg_is_undef[d] = reg_is_undef[s];
                }
                Instruction::SetAccumulator { src } => {
                    let s = usize::from(src);
                    if item.pc < active_branch_end || (!reg_is_undef[s] && !reg_is_this[s]) {
                        return CtorBodyPlan::Unsupported;
                    }
                }
                Instruction::CheckReturn | Instruction::Return => {
                    if item.pc < active_branch_end {
                        return CtorBodyPlan::Unsupported;
                    }
                }
                Instruction::CallReg { dst, .. }
                | Instruction::ConstructReg { dst, .. }
                | Instruction::GetPropertyByName { dst, .. }
                | Instruction::GetLengthProperty { dst, .. }
                | Instruction::GetPropertyByValue { dst, .. }
                | Instruction::GetPropertyByValuePush { dst, .. } => {
                    if !vstack_flags.is_empty() {
                        return CtorBodyPlan::Unsupported;
                    }
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = false;
                }
                _ => {
                    if !super::graph::is_supported_instr(&item.instr) {
                        return CtorBodyPlan::Unsupported;
                    }
                }
            }
            continue;
        }

        if let Some(target) = branch_target(&item.instr) {
            if !vstack_flags.is_empty() || target <= item.pc || pending_super_bind {
                return CtorBodyPlan::Unsupported;
            }
            if !check_ctor_branch_operands(&item.instr, &reg_is_this) {
                return CtorBodyPlan::Unsupported;
            }
            active_branch_end = active_branch_end.max(target);
            continue;
        }
        match item.instr {
            Instruction::GetFunctionObject { function_object } => {
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                {
                    return CtorBodyPlan::Unsupported;
                }
                let d = usize::from(function_object);
                reg_is_this[d] = false;
                reg_is_undef[d] = false;
                reg_is_cur_fn[d] = true;
                reg_is_super_ctor[d] = false;
            }
            Instruction::GetPrototype { object } => {
                let d = usize::from(object);
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                    || !reg_is_cur_fn[d]
                {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = true;
            }
            Instruction::SuperCall { argument_count } => {
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                {
                    return CtorBodyPlan::Unsupported;
                }
                let argc = usize::from(argument_count);
                if vstack_flags.len() < argc + 2 {
                    return CtorBodyPlan::Unsupported;
                }
                for _ in 0..argc {
                    let _ = vstack_flags.pop();
                }
                let Some((_, _, is_super)) = vstack_flags.pop() else {
                    return CtorBodyPlan::Unsupported;
                };
                if !is_super || vstack_flags.pop().is_none() {
                    return CtorBodyPlan::Unsupported;
                }
                // `SuperCall` pushes the initialized `this` onto `vstack`.
                vstack_flags.push((true, false, false));
                seen_super_call = true;
                pending_super_bind = true;
            }
            Instruction::SuperCallDerived => {
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                    || !vstack_flags.is_empty()
                {
                    return CtorBodyPlan::Unsupported;
                }
                vstack_flags.push((true, false, false));
                seen_super_call = true;
                pending_super_bind = true;
            }
            Instruction::BindThisValue { value } => {
                if !pending_super_bind || !reg_is_this[usize::from(value)] {
                    return CtorBodyPlan::Unsupported;
                }
                pending_super_bind = false;
            }
            Instruction::This { dst } => {
                if !seen_super_call || pending_super_bind || item.pc < active_branch_end {
                    return CtorBodyPlan::Unsupported;
                }
                let d = usize::from(dst);
                reg_is_this[d] = true;
                reg_is_undef[d] = false;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = false;
            }
            Instruction::StoreUndefined { dst } => {
                let d = usize::from(dst);
                reg_is_this[d] = false;
                reg_is_undef[d] = true;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = false;
            }
            Instruction::Move { dst, src } => {
                let (d, s) = (usize::from(dst), usize::from(src));
                if item.pc < active_branch_end && (reg_is_this[d] || reg_is_this[s]) {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = reg_is_this[s];
                reg_is_undef[d] = reg_is_undef[s];
                reg_is_cur_fn[d] = reg_is_cur_fn[s];
                reg_is_super_ctor[d] = reg_is_super_ctor[s];
            }
            Instruction::PushFromRegister { src } => {
                let s = usize::from(src);
                vstack_flags.push((reg_is_this[s], reg_is_undef[s], reg_is_super_ctor[s]));
            }
            Instruction::PopIntoRegister { dst } => {
                let Some((is_this, is_undef, is_super)) = vstack_flags.pop() else {
                    return CtorBodyPlan::Unsupported;
                };
                let d = usize::from(dst);
                if item.pc < active_branch_end && (reg_is_this[d] || is_this) {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = is_this;
                reg_is_undef[d] = is_undef;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = is_super;
            }
            Instruction::Pop => {
                if vstack_flags.pop().is_none() {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::SetPropertyByName {
                value,
                object,
                ic_index,
                ..
            } => {
                if !seen_super_call
                    || pending_super_bind
                    || !reg_is_this[usize::from(object)]
                    || reg_is_this[usize::from(value)]
                {
                    return CtorBodyPlan::Unsupported;
                }
                let Some(name) = code.ic.get(usize::from(ic_index)) else {
                    return CtorBodyPlan::Unsupported;
                };
                let key = PropertyKey::String(name.clone());
                // SAFETY: `cur_shape` is a live `ShapeCell` under no-GC.
                let sc = unsafe { ShapeCell::from_cell(cur_shape) };
                if let Some(existing) = sc.lookup(&key) {
                    if existing.kind != PropertyKind::Data || !existing.attributes.writable() {
                        return CtorBodyPlan::Unsupported;
                    }
                    let SlotLocation::InObject(slot_idx) = existing.location else {
                        return CtorBodyPlan::Unsupported;
                    };
                    store_slots.insert(item.pc, u32::from(slot_idx));
                } else {
                    if item.pc < active_branch_end {
                        return CtorBodyPlan::Unsupported;
                    }
                    let Some(next_shape) =
                        sc.lookup_add_property_transition(key.clone(), default_attrs)
                    else {
                        return CtorBodyPlan::WarmingUp;
                    };
                    // SAFETY: `next_shape` is a live `ShapeCell` under no-GC.
                    let next_sc = unsafe { ShapeCell::from_cell(next_shape) };
                    if !next_sc.is_ordinary_kind()
                        || next_sc.is_dictionary()
                        || next_sc.is_exclusive()
                    {
                        return CtorBodyPlan::Unsupported;
                    }
                    let Some(details) = next_sc.lookup(&key) else {
                        return CtorBodyPlan::Unsupported;
                    };
                    let SlotLocation::InObject(slot_idx) = details.location else {
                        return CtorBodyPlan::Unsupported;
                    };
                    store_slots.insert(item.pc, u32::from(slot_idx));
                    added_keys.push(key);
                    cur_shape = next_shape;
                }
            }
            Instruction::SetAccumulator { src } => {
                let s = usize::from(src);
                // Allow implicit `return undefined;` (explicit ctors) and `return this;` (default derived ctors).
                if item.pc < active_branch_end || (!reg_is_undef[s] && !reg_is_this[s]) {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::CheckReturn | Instruction::Return => {
                if item.pc < active_branch_end {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::StoreNewArray { dst } => {
                let d = usize::from(dst);
                if item.pc < active_branch_end && reg_is_this[d] {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = false;
                reg_is_undef[d] = false;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = false;
            }
            Instruction::GetPropertyByName { dst, value, .. }
                if reg_is_this[usize::from(value)] =>
            {
                if allow_tail_calls
                    && seen_super_call
                    && !pending_super_bind
                    && item.pc >= active_branch_end
                    && vstack_flags.is_empty()
                {
                    tail_call_pc = Some(item.pc);
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = false;
                } else {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::CallReg { dst, .. } => {
                if allow_tail_calls
                    && seen_super_call
                    && !pending_super_bind
                    && item.pc >= active_branch_end
                    && vstack_flags.is_empty()
                {
                    tail_call_pc = Some(item.pc);
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = false;
                } else {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::SetRegisterFromAccumulator { .. }
            | Instruction::SetPropertyByValue { .. }
            | Instruction::ConstructReg { .. }
            | Instruction::StoreEmptyObject { .. }
            | Instruction::StoreObjectLiteral { .. }
            | Instruction::InitInObjectSlot { .. }
            | Instruction::StoreArrayLiteral { .. }
            | Instruction::PushValueToArray { .. } => return CtorBodyPlan::Unsupported,
            ref other => {
                if !check_ctor_pure_op(
                    other,
                    item.pc < active_branch_end,
                    &mut reg_is_this,
                    &mut reg_is_undef,
                    &mut reg_is_cur_fn,
                    &mut reg_is_super_ctor,
                ) {
                    return CtorBodyPlan::Unsupported;
                }
            }
        }
    }
    if !seen_super_call || pending_super_bind || !vstack_flags.is_empty() {
        return CtorBodyPlan::Unsupported;
    }
    CtorBodyPlan::Ready(cur_shape, store_slots, added_keys, tail_call_pc)
}

fn check_ctor_branch_operands(instr: &Instruction, reg_is_this: &[bool]) -> bool {
    match *instr {
        Instruction::Jump { .. } => true,
        Instruction::JumpIfTrue { value, .. }
        | Instruction::JumpIfFalse { value, .. }
        | Instruction::JumpIfNotUndefined { value, .. }
        | Instruction::JumpIfNullOrUndefined { value, .. }
        | Instruction::LogicalAnd { value, .. }
        | Instruction::LogicalOr { value, .. }
        | Instruction::Coalesce { value, .. } => !reg_is_this[usize::from(value)],
        Instruction::JumpIfNotEqual { lhs, rhs, .. }
        | Instruction::Case {
            value: lhs,
            condition: rhs,
            ..
        }
        | Instruction::JumpIfNotLessThan { lhs, rhs, .. }
        | Instruction::JumpIfNotLessThanOrEqual { lhs, rhs, .. }
        | Instruction::JumpIfNotGreaterThan { lhs, rhs, .. }
        | Instruction::JumpIfNotGreaterThanOrEqual { lhs, rhs, .. } => {
            !reg_is_this[usize::from(lhs)] && !reg_is_this[usize::from(rhs)]
        }
        _ => false,
    }
}

fn check_ctor_pure_op(
    instr: &Instruction,
    in_branch: bool,
    reg_is_this: &mut [bool],
    reg_is_undef: &mut [bool],
    reg_is_cur_fn: &mut [bool],
    reg_is_super_ctor: &mut [bool],
) -> bool {
    let clear_dst = |r: RegisterOperand,
                     rt: &mut [bool],
                     ru: &mut [bool],
                     rcf: &mut [bool],
                     rsc: &mut [bool]|
     -> bool {
        let d = usize::from(r);
        if in_branch && rt[d] {
            return false;
        }
        rt[d] = false;
        ru[d] = false;
        rcf[d] = false;
        rsc[d] = false;
        true
    };
    match *instr {
        Instruction::StoreNull { dst }
        | Instruction::StoreTrue { dst }
        | Instruction::StoreFalse { dst }
        | Instruction::StoreZero { dst }
        | Instruction::StoreOne { dst }
        | Instruction::StoreInt8 { dst, .. }
        | Instruction::StoreInt16 { dst, .. }
        | Instruction::StoreInt32 { dst, .. }
        | Instruction::StoreFloat { dst, .. }
        | Instruction::StoreDouble { dst, .. }
        | Instruction::StoreLiteral { dst, .. }
        | Instruction::GetArgument { dst, .. }
        | Instruction::GetName { dst, .. }
        | Instruction::GetNameGlobal { dst, .. } => clear_dst(
            dst,
            reg_is_this,
            reg_is_undef,
            reg_is_cur_fn,
            reg_is_super_ctor,
        ),
        Instruction::GetPropertyByName { dst, value, .. }
        | Instruction::GetLengthProperty { dst, value, .. } => {
            !reg_is_this[usize::from(value)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::GetPropertyByValue {
            dst,
            key,
            receiver,
            object,
            ..
        } => {
            !reg_is_this[usize::from(key)]
                && !reg_is_this[usize::from(receiver)]
                && !reg_is_this[usize::from(object)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::Add { dst, lhs, rhs, .. }
        | Instruction::Sub { dst, lhs, rhs, .. }
        | Instruction::Mul { dst, lhs, rhs, .. }
        | Instruction::Div { dst, lhs, rhs, .. }
        | Instruction::Mod { dst, lhs, rhs, .. }
        | Instruction::BitAnd { dst, lhs, rhs, .. }
        | Instruction::BitOr { dst, lhs, rhs, .. }
        | Instruction::BitXor { dst, lhs, rhs, .. }
        | Instruction::ShiftLeft { dst, lhs, rhs, .. }
        | Instruction::ShiftRight { dst, lhs, rhs, .. }
        | Instruction::UnsignedShiftRight { dst, lhs, rhs, .. }
        | Instruction::LessThan { dst, lhs, rhs, .. }
        | Instruction::LessThanOrEq { dst, lhs, rhs, .. }
        | Instruction::GreaterThan { dst, lhs, rhs, .. }
        | Instruction::GreaterThanOrEq { dst, lhs, rhs, .. }
        | Instruction::StrictEq { dst, lhs, rhs, .. }
        | Instruction::StrictNotEq { dst, lhs, rhs, .. }
        | Instruction::Eq { dst, lhs, rhs, .. }
        | Instruction::NotEq { dst, lhs, rhs, .. } => {
            !reg_is_this[usize::from(lhs)]
                && !reg_is_this[usize::from(rhs)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::Inc { dst, src } | Instruction::Dec { dst, src } => {
            !reg_is_this[usize::from(src)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::Neg { value }
        | Instruction::BitNot { value }
        | Instruction::LogicalNot { value } => {
            !reg_is_this[usize::from(value)]
                && clear_dst(
                    value,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        _ => false,
    }
}

/// Verifies that no prototype in `expected_proto`'s chain defines any key in `added_keys`
/// (preventing missed setters or non-writable inherited properties) and returns a runtime guard.
fn snapshot_proto_chain_guard(
    expected_proto: CellPtr,
    added_keys: &[PropertyKey],
) -> Option<ProtoChainGuard> {
    if added_keys.is_empty() {
        return Some(ProtoChainGuard::Chain(Vec::new()));
    }
    let existing_vc = existing_valid_cell(expected_proto);
    let mut nodes = Vec::new();
    let mut cur = Some(expected_proto);
    let mut hops = 0usize;
    while let Some(proto) = cur {
        hops += 1;
        if hops > 8 {
            return None;
        }
        let shape = cell_shape_ptr(proto);
        // SAFETY: `shape` is a live `ShapeCell` under no-GC.
        let sc = unsafe { ShapeCell::from_cell(shape) };
        if sc.is_dictionary() {
            for key in added_keys {
                if sc.lookup_slot(key).is_some() {
                    return None;
                }
            }
            if existing_vc.is_none() {
                let dict = cell_header(proto).slots_ptr()?;
                if sc.descriptors_ptr() != Some(dict) {
                    return None;
                }
                let version = NameDictionary::from_cell(dict).version();
                nodes.push(ProtoNodeGuard::Dict {
                    proto,
                    shape,
                    dict,
                    version,
                });
            }
        } else {
            for key in added_keys {
                if sc.lookup(key).is_some() {
                    return None;
                }
            }
            if existing_vc.is_none() {
                nodes.push(ProtoNodeGuard::Shape { proto, shape });
            }
        }
        cur = sc.prototype_ptr();
    }
    if let Some(vc) = existing_vc {
        Some(ProtoChainGuard::Validity(vc))
    } else {
        Some(ProtoChainGuard::Chain(nodes))
    }
}

fn ctor_snapshot_ready(
    decoded: &[DecodedInst],
    reg_count: usize,
    snap: &OptSnapshot,
    store_slots: &FxHashMap<u32, u32>,
    tail_call_pc: Option<u32>,
) -> bool {
    for item in decoded {
        let in_tail = tail_call_pc.is_some_and(|tpc| item.pc >= tpc);
        match item.instr {
            Instruction::StoreLiteral { index, .. }
                if snap
                    .string_literals
                    .get(usize::from(index))
                    .and_then(|o| o.as_ref())
                    .is_none() =>
            {
                return false;
            }
            Instruction::StoreNewArray { .. } if snap.empty_array_shape.is_none() => return false,
            Instruction::GetName { binding_index, .. } => {
                if matches!(
                    snap.bindings
                        .get(usize::from(binding_index))
                        .copied()
                        .unwrap_or(BindingMeta::Other),
                    BindingMeta::Other
                ) {
                    return false;
                }
            }
            Instruction::GetNameGlobal {
                binding_index,
                ic_index,
                slot,
                ..
            } => {
                let ic_ok = matches!(
                    snap.ic_entries.get(usize::from(slot)),
                    Some(
                        IcPlan::Mono(
                            MonoIc::OwnFixedLoad { .. }
                                | MonoIc::OwnDynamicLoad { .. }
                                | MonoIc::ProtoLoad { .. }
                        ) | IcPlan::Poly(_)
                    )
                );
                if !ic_ok {
                    let has_dict = snap
                        .global_dict_slots
                        .get(usize::from(ic_index))
                        .copied()
                        .flatten()
                        .is_some()
                        && snap.global_env_len.is_some()
                        && matches!(
                            snap.bindings.get(usize::from(binding_index)),
                            Some(BindingMeta::Other)
                        );
                    if !has_dict {
                        return false;
                    }
                }
            }
            Instruction::CallReg {
                args_start,
                argument_count,
                slot,
                ..
            } => {
                if !in_tail || usize::from(args_start) + usize::from(argument_count) > reg_count {
                    return false;
                }
                let (cstate, _) = snap
                    .call_entries
                    .get(usize::from(slot))
                    .copied()
                    .unwrap_or((call_state::UNINITIALIZED, None));
                if cstate == call_state::UNINITIALIZED {
                    return false;
                }
            }
            Instruction::SetPropertyByName { .. } if store_slots.contains_key(&item.pc) => {}
            Instruction::GetPropertyByName { ic_index, slot, .. }
            | Instruction::GetLengthProperty { ic_index, slot, .. } => {
                let plan = snap.ic_entries.get(usize::from(slot));
                let ready = match plan {
                    Some(IcPlan::Poly(v)) => !v.is_empty(),
                    Some(IcPlan::Mono(MonoIc::Uninitialized)) => snap
                        .builtin_dict_slots
                        .get(usize::from(ic_index))
                        .is_some_and(|v| !v.is_empty()),
                    Some(IcPlan::Mono(MonoIc::Unsupported)) | None => false,
                    Some(IcPlan::Mono(_)) => true,
                };
                if !ready {
                    return false;
                }
            }
            Instruction::GetPropertyByValue { slot, .. }
            | Instruction::GetPropertyByValuePush { slot, .. } => {
                let ready = match snap.ic_entries.get(usize::from(slot)) {
                    Some(IcPlan::Poly(v)) => !v.is_empty(),
                    Some(IcPlan::Mono(MonoIc::Uninitialized | MonoIc::Unsupported)) | None => false,
                    Some(IcPlan::Mono(_)) => true,
                };
                if !ready {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// Verifies every reachable basic block starts and ends with an empty virtual operand stack and
/// never runs a frame-state-capturing opcode while `vstack` is non-empty.
fn check_vstack_balanced(scanned: &ScannedT2) -> bool {
    for &leader_pc in &scanned.reachable {
        let pos = scanned.all_leaders.binary_search(&leader_pc).unwrap_or(0);
        let next_bound = scanned
            .all_leaders
            .get(pos + 1)
            .copied()
            .unwrap_or(u32::MAX);
        let start = scanned.decoded.partition_point(|d| d.pc < leader_pc);
        let mut depth = 0usize;
        for item in &scanned.decoded[start..] {
            if item.pc >= next_bound {
                break;
            }
            if !super::graph::is_supported_instr(&item.instr) {
                if leader_pc == 0 || depth != 0 {
                    return false;
                }
                break;
            }
            match item.instr {
                Instruction::PushFromRegister { .. } => depth += 1,
                Instruction::PopIntoRegister { .. } | Instruction::Pop => {
                    let Some(next) = depth.checked_sub(1) else {
                        return false;
                    };
                    depth = next;
                }
                Instruction::Move { .. }
                | Instruction::StoreUndefined { .. }
                | Instruction::StoreNull { .. }
                | Instruction::StoreTrue { .. }
                | Instruction::StoreFalse { .. }
                | Instruction::StoreZero { .. }
                | Instruction::StoreOne { .. }
                | Instruction::StoreInt8 { .. }
                | Instruction::StoreInt16 { .. }
                | Instruction::StoreInt32 { .. }
                | Instruction::StoreFloat { .. }
                | Instruction::StoreDouble { .. }
                | Instruction::GetArgument { .. }
                | Instruction::This { .. }
                | Instruction::SetAccumulator { .. }
                | Instruction::SetRegisterFromAccumulator { .. }
                | Instruction::CheckReturn => {}
                _ => {
                    if depth != 0 {
                        return false;
                    }
                    if branch_target(&item.instr).is_some()
                        || matches!(item.instr, Instruction::Return)
                    {
                        break;
                    }
                }
            }
        }
        if depth != 0 {
            return false;
        }
    }
    true
}

/// Pre-checks that every reachable IC, binding, call, constructor, and literal inside a candidate
/// inline callee can be lowered without returning `Err` mid-CFG.
fn callee_snapshot_ready(
    scanned: &ScannedT2,
    reg_count: usize,
    snap: &OptSnapshot,
    warm_for_cold_deopt: bool,
) -> bool {
    for &leader_pc in &scanned.reachable {
        let pos = scanned.all_leaders.binary_search(&leader_pc).unwrap_or(0);
        let next_bound = scanned
            .all_leaders
            .get(pos + 1)
            .copied()
            .unwrap_or(u32::MAX);
        let start = scanned.decoded.partition_point(|d| d.pc < leader_pc);
        let allow_cold_deopt = warm_for_cold_deopt && leader_pc != 0;
        for item in &scanned.decoded[start..] {
            if item.pc >= next_bound {
                break;
            }
            if !super::graph::is_supported_instr(&item.instr) {
                if leader_pc == 0 {
                    return false;
                }
                break;
            }
            match item.instr {
                Instruction::GetFunctionObject { .. }
                | Instruction::GetHomeObject { .. }
                | Instruction::GetPrototype { .. }
                    if snap.super_meta.is_none() =>
                {
                    return false;
                }
                Instruction::GetPropertyByNameWithThis { ic_index, .. }
                    if snap
                        .super_meta
                        .as_ref()
                        .and_then(|m| m.slots.get(usize::from(ic_index)))
                        .and_then(Option::as_ref)
                        .is_none() =>
                {
                    return false;
                }
                Instruction::GetName { binding_index, .. } => {
                    if matches!(
                        snap.bindings
                            .get(usize::from(binding_index))
                            .copied()
                            .unwrap_or(BindingMeta::Other),
                        BindingMeta::Other
                    ) {
                        return false;
                    }
                }
                Instruction::GetNameGlobal {
                    binding_index,
                    ic_index,
                    slot,
                    ..
                } => {
                    let ic_ok = matches!(
                        snap.ic_entries.get(usize::from(slot)),
                        Some(
                            IcPlan::Mono(
                                MonoIc::OwnFixedLoad { .. }
                                    | MonoIc::OwnDynamicLoad { .. }
                                    | MonoIc::ProtoLoad { .. }
                            ) | IcPlan::Poly(_)
                        )
                    );
                    if !ic_ok {
                        let has_dict = snap
                            .global_dict_slots
                            .get(usize::from(ic_index))
                            .copied()
                            .flatten()
                            .is_some()
                            && snap.global_env_len.is_some();
                        if has_dict {
                            if !matches!(
                                snap.bindings.get(usize::from(binding_index)),
                                Some(BindingMeta::Other)
                            ) {
                                return false;
                            }
                        } else if !allow_cold_deopt {
                            return false;
                        }
                    }
                }
                Instruction::CallReg {
                    args_start,
                    argument_count,
                    slot,
                    ..
                } => {
                    if usize::from(args_start) + usize::from(argument_count) > reg_count {
                        return false;
                    }
                    let (cstate, _) = snap
                        .call_entries
                        .get(usize::from(slot))
                        .copied()
                        .unwrap_or((call_state::UNINITIALIZED, None));
                    if cstate == call_state::UNINITIALIZED && !allow_cold_deopt {
                        return false;
                    }
                }
                Instruction::ConstructReg {
                    args_start,
                    argument_count,
                    slot,
                    ..
                } => {
                    if usize::from(args_start) + usize::from(argument_count) > reg_count {
                        return false;
                    }
                    let (cstate, target) = snap
                        .call_entries
                        .get(usize::from(slot))
                        .copied()
                        .unwrap_or((call_state::UNINITIALIZED, None));
                    if cstate == call_state::UNINITIALIZED && !allow_cold_deopt {
                        return false;
                    }
                    if cstate == call_state::MONOMORPHIC_FN
                        && let Some(t) = target
                        && matches!(snap.inline_ctors.get(&t.addr()), Some(CtorSnap::WarmingUp))
                        && !warm_for_cold_deopt
                    {
                        return false;
                    }
                }
                Instruction::StoreEmptyObject { .. } if snap.empty_obj_shape.is_none() => {
                    return false;
                }
                Instruction::StoreObjectLiteral { index, .. }
                    if snap
                        .object_literal_shapes
                        .get(usize::from(index))
                        .copied()
                        .flatten()
                        .is_none()
                        && !allow_cold_deopt =>
                {
                    return false;
                }
                Instruction::StoreLiteral { index, .. }
                    if snap
                        .string_literals
                        .get(usize::from(index))
                        .and_then(|o| o.as_ref())
                        .is_none() =>
                {
                    return false;
                }
                Instruction::StoreNewArray { .. } if snap.empty_array_shape.is_none() => {
                    return false;
                }
                Instruction::StoreArrayLiteral { index, .. }
                    if snap
                        .array_literals
                        .get(usize::from(index))
                        .copied()
                        .flatten()
                        .is_none()
                        && !allow_cold_deopt =>
                {
                    return false;
                }
                Instruction::GetPropertyByName { ic_index, slot, .. }
                | Instruction::GetLengthProperty { ic_index, slot, .. } => {
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Poly(v)) => !v.is_empty(),
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => {
                            snap.builtin_dict_slots
                                .get(usize::from(ic_index))
                                .is_some_and(|v| !v.is_empty())
                                || snap
                                    .proto_dict_slots
                                    .get(usize::from(ic_index))
                                    .is_some_and(|v| !v.is_empty())
                                || (!snap.array_shapes.is_empty()
                                    && snap
                                        .array_proto_dict_slots
                                        .get(usize::from(ic_index))
                                        .copied()
                                        .flatten()
                                        .is_some())
                                || allow_cold_deopt
                        }
                        Some(IcPlan::Mono(
                            MonoIc::OwnFixedLoad { .. }
                            | MonoIc::OwnDynamicLoad { .. }
                            | MonoIc::ProtoLoad { .. }
                            | MonoIc::ArrayLength
                            | MonoIc::StringLength
                            | MonoIc::TypedArrayLength(_),
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                Instruction::SetPropertyByName { ic_index, slot, .. } => {
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Poly(v)) => !v.is_empty(),
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => {
                            snap.is_length_ic(ic_index) || allow_cold_deopt
                        }
                        Some(IcPlan::Mono(
                            MonoIc::OwnFixedStore { .. } | MonoIc::OwnDynamicStore { .. },
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                Instruction::GetPropertyByValue {
                    receiver,
                    object,
                    slot,
                    ..
                }
                | Instruction::GetPropertyByValuePush {
                    receiver,
                    object,
                    slot,
                    ..
                } => {
                    if u32::from(receiver) != u32::from(object) {
                        return false;
                    }
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => allow_cold_deopt,
                        Some(IcPlan::Mono(
                            MonoIc::DenseElementLoad | MonoIc::TypedElementLoad(_),
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                Instruction::SetPropertyByValue {
                    receiver,
                    object,
                    slot,
                    ..
                } => {
                    if u32::from(receiver) != u32::from(object) {
                        return false;
                    }
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => allow_cold_deopt,
                        Some(IcPlan::Mono(
                            MonoIc::DenseElementStore | MonoIc::TypedElementStore(_),
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                _ => {}
            }
            if branch_target(&item.instr).is_some() || matches!(item.instr, Instruction::Return) {
                break;
            }
        }
    }
    true
}

struct CalleeCfg {
    params: Vec<ValueId>,
    param_tys: Vec<TypeSet>,
    init_state: Vec<ValueId>,
    pc_map: FxHashMap<u32, BlockId>,
    bp_map: FxHashMap<BlockId, Vec<ValueId>>,
}

#[allow(clippy::struct_excessive_bools)]
struct SavedCallerFrame {
    reg_count: usize,
    max_arg_count: u32,
    pure_for_self_call: bool,
    cur_strict: bool,
    warm_for_cold_deopt: bool,
    cur_block_is_header: bool,
    pc_to_block: FxHashMap<u32, BlockId>,
    block_params: FxHashMap<BlockId, Vec<ValueId>>,
    state: Vec<ValueId>,
    state_ty: Vec<TypeSet>,
    reg_known_fns: Vec<Option<Vec<CellPtr>>>,
    pending_poly_method: Option<PendingPolyMethod>,
    inline_slot_depth: usize,
    params: Vec<ValueId>,
    param_tys: Vec<TypeSet>,
    this_param: ValueId,
    env_param: ValueId,
    env_stack_idx: Option<u32>,
    vstack: Vec<(ValueId, TypeSet)>,
    snap: OptSnapshot,
    live_in: FxHashMap<u32, u128>,
    inline_depth: u8,
    inline_frame: Option<InlineFrame>,
    inline_return_bb: Option<BlockId>,
    inline_in_place: bool,
    inline_ret_val: Option<ValueId>,
    inline_ret_ty: TypeSet,
    inline_is_ctor: bool,
    ctor_store_slots: Option<FxHashMap<u32, u32>>,
    ctor_chain: Option<Box<ActiveCtorChain>>,
}

impl GraphCtx {
    /// Avoid duplicating multi-loop kernels or large loop-containing callees into straight-line
    /// (loop-free) wrappers or large outer functions while still allowing tiny single-loop helpers
    /// (`<= SMALL_LOOP_CALLEE_IN_COMPACT_CALLER`) inside compact callers and small single-loop
    /// helpers (`<= MAX_LOOP_CALLEE_IN_LARGE_CALLER`) inside loop-containing callers.
    #[inline]
    const fn skip_loop_callee(&self, has_loop: bool, multi_loop: bool, bc_len: usize) -> bool {
        multi_loop
            || (has_loop && self.inline_depth >= 1 && bc_len > SMALL_LOOP_CALLEE_IN_COMPACT_CALLER)
            || (has_loop
                && !self.caller_has_loop
                && (bc_len > SMALL_LOOP_CALLEE_IN_COMPACT_CALLER
                    || self.outer_bytecode_len > MEDIUM_CALLER_BYTECODE_LEN))
            || (has_loop
                && bc_len > MAX_LOOP_CALLEE_IN_LARGE_CALLER
                && self.outer_bytecode_len > LARGE_CALLER_BYTECODE_LEN)
    }

    #[inline]
    fn can_fit_mir_budget(&self, has_loop: bool, bc_len: usize) -> bool {
        let base_cap =
            (self.outer_bytecode_len / 2).clamp(MIN_INLINE_MIR_INSTS, MAX_INLINE_MIR_INSTS_CAP);
        let limit = if !has_loop && bc_len <= SMALL_LEAF_MAX_LEN {
            base_cap + SMALL_HELPER_MIR_HEADROOM
        } else {
            base_cap
        };
        self.b.inst_count() < limit
    }

    /// Attempts to inline a monomorphic JS call directly into the current MIR CFG with exact
    /// multi-frame `FrameState.outer` chains.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.vstack.is_empty()
            || matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            || self.inline_stack.contains(&target_cell.addr())
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some((bc_len, callee_regs, has_loop, multi_loop, is_small_leaf)) =
            self.snap.inline_callees.get(&target_cell.addr()).map(|c| {
                (
                    c.bytecode_len,
                    c.reg_count,
                    c.has_loop(),
                    c.has_multi_loop(),
                    c.is_small_leaf(),
                )
            })
        else {
            return Ok(InlineOutcome::NotInlined);
        };
        if (!is_small_leaf && self.inline_depth >= MAX_INLINE_DEPTH)
            || self.skip_loop_callee(has_loop, multi_loop, bc_len)
            || !self.can_fit_mir_budget(has_loop, bc_len)
            || !self.can_fit_deopt_slots(callee_regs, argc)
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
        if cost > self.inline_budget {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };
        let Some(callee) = self.snap.inline_callees.remove(&target_cell.addr()) else {
            return Ok(InlineOutcome::NotInlined);
        };

        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();
        let fref = self.consts.intern(target_cell);
        self.b
            .emit_void(Op::GuardFunction(callee_val, fref), Some(call_fs));

        let ret_opt = self.emit_inlined_callee_body(
            callee,
            target_cell,
            fref,
            this_val,
            &raw_args,
            &raw_arg_tys,
            call_fs,
            outer_fs,
        )?;
        let Some((ret_val, ret_ty)) = ret_opt else {
            return Ok(InlineOutcome::Terminated);
        };
        self.set_reg(dst, ret_val, ret_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Attempts to devirtualize and inline a 1–4 target polymorphic method call loaded from a
    /// `ProtoLoad` IC via `CmpTaggedIdentity` dispatch chain with a zero-deopt `Op::CallJs` miss.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_poly_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        candidates: &[CellPtr],
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.vstack.is_empty()
            || matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
        {
            return Ok(InlineOutcome::NotInlined);
        }
        // Sort polymorphic candidates by observed `invocation_count` descending so the hottest
        // targets are dispatched first and claim inline budget before cold arms.
        let mut sorted_candidates: Vec<CellPtr> = candidates.to_vec();
        sorted_candidates.sort_by(|a, b| {
            let ha = self
                .snap
                .inline_callees
                .get(&a.addr())
                .map_or(0, |c| c.invocation_count);
            let hb = self
                .snap
                .inline_callees
                .get(&b.addr())
                .map_or(0, |c| c.invocation_count);
            hb.cmp(&ha)
        });
        let mut eligible: Vec<CellPtr> = Vec::new();
        let mut needed_budget = 0usize;
        let mut all_candidates_covered = true;
        for cand in sorted_candidates {
            if eligible.contains(&cand) {
                continue;
            }
            if self.inline_stack.contains(&cand.addr()) || self.snap.self_fn == Some(cand) {
                all_candidates_covered = false;
                continue;
            }
            if let Some(callee) = self.snap.inline_callees.get(&cand.addr()) {
                if (!callee.is_small_leaf() && self.inline_depth >= MAX_INLINE_DEPTH)
                    || self.skip_loop_callee(
                        callee.has_loop(),
                        callee.has_multi_loop(),
                        callee.bytecode_len,
                    )
                    || !self.can_fit_mir_budget(callee.has_loop(), callee.bytecode_len)
                    || !self.can_fit_deopt_slots(callee.reg_count, argc)
                {
                    all_candidates_covered = false;
                    continue;
                }
                let cost = if callee.is_small_leaf() {
                    callee.bytecode_len / 2
                } else {
                    callee.bytecode_len
                };
                if needed_budget + cost <= self.inline_budget {
                    needed_budget += cost;
                    eligible.push(cand);
                } else {
                    all_candidates_covered = false;
                }
            } else {
                all_candidates_covered = false;
            }
        }
        if eligible.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };

        self.is_pure_read_only = false;
        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();

        let merge_bb = self.b.create_block();
        let merged_res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let mut merged_ty = TypeSet::empty();

        for cand in eligible {
            let can_still_fit = self
                .snap
                .inline_callees
                .get(&cand.addr())
                .is_some_and(|c| self.can_fit_mir_budget(c.has_loop(), c.bytecode_len));
            if !can_still_fit {
                all_candidates_covered = false;
                continue;
            }
            let Some(callee) = self.snap.inline_callees.remove(&cand.addr()) else {
                continue;
            };
            let fref = self.consts.intern(cand);
            let exp = self.c_val(ConstVal::Heap(fref));
            let cond = self
                .b
                .emit_val(Op::CmpTaggedIdentity(callee_val, exp), None);
            let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
            self.b.terminate(Terminator::Branch {
                cond,
                then_target: hit_bb,
                then_args: Vec::new(),
                else_target: miss_bb,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(hit_bb);
            if let Some((ret_val, ret_ty)) = self.emit_inlined_callee_body(
                callee,
                cand,
                fref,
                this_val,
                &raw_args,
                &raw_arg_tys,
                call_fs,
                outer_fs,
            )? {
                merged_ty = merged_ty.union(ret_ty);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![ret_val],
                });
            }
            self.b.switch_to_block(miss_bb);
        }

        if all_candidates_covered {
            // Every shape permitted by the preceding polymorphic IC was inlined; an unseen callee
            // means a prototype slot was mutated, so deoptimize instead of polluting LICM/GVN/SRA
            // with an unreachable `Op::CallJs` merge edge.
            self.b.terminate(Terminator::Deopt {
                fs: call_fs,
                reason: DeoptReason::GuardFail,
            });
        } else {
            merged_ty = TypeSet::ANY_JS;
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(callee_val), this_val, raw_args),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        }
        self.b.switch_to_block(merge_bb);
        let final_ty = if merged_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            merged_ty
        };
        self.set_reg(dst, merged_res, final_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Single-pass fused polymorphic `ProtoLoad + CallReg`: emits one `TestShape(recv, shape_i)`
    /// chain where each hit branch verifies the prototype validity & method identity and directly
    /// inlines (or calls) the target while GVN propagates `GuardShape(recv, shape_i)` into the body.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_fused_poly_method_call(
        &mut self,
        dst: RegisterOperand,
        pending: PendingPolyMethod,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };
        self.is_pure_read_only = false;
        let this_val = pending.recv_val;
        let get_fs = pending.get_fs;
        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();

        let merge_bb = self.b.create_block();
        let merged_res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let mut merged_ty = TypeSet::empty();

        // Sort polymorphic method arms by callee `invocation_count` descending so the hottest
        // receiver shapes match earliest and take priority in `inline_budget`.
        let mut entries = pending.entries;
        entries.sort_by(|a, b| {
            let ha = self
                .snap
                .inline_callees
                .get(&a.fn_cell.addr())
                .map_or(0, |c| c.invocation_count);
            let hb = self
                .snap
                .inline_callees
                .get(&b.fn_cell.addr())
                .map_or(0, |c| c.invocation_count);
            hb.cmp(&ha)
        });

        // Group shapes sharing identical `(fn_cell, holder, in_object, slot_index)` while keeping
        // the hottest targets first so large/budget-tight inherited methods share a single inlined
        // body instead of blowing `inline_budget` across subclasses.
        let mut groups: Vec<Vec<super::graph::PolyMethodEntry>> = Vec::new();
        for entry in entries {
            if let Some(list) = groups.iter_mut().find(|list| {
                let rep = list[0];
                rep.fn_cell == entry.fn_cell
                    && rep.holder == entry.holder
                    && rep.in_object == entry.in_object
                    && rep.slot_index == entry.slot_index
            }) {
                list.push(entry);
            } else {
                groups.push(vec![entry]);
            }
        }
        let unshared_cost: usize = groups
            .iter()
            .map(|list| {
                let per_arm = self
                    .snap
                    .inline_callees
                    .get(&list[0].fn_cell.addr())
                    .map_or(0, |c| {
                        if c.is_small_leaf() {
                            c.bytecode_len / 2
                        } else {
                            c.bytecode_len
                        }
                    });
                per_arm.saturating_mul(list.len())
            })
            .sum();

        for group in groups {
            let rep = group[0];
            let share_body = group.len() >= 2
                && self
                    .snap
                    .inline_callees
                    .get(&rep.fn_cell.addr())
                    .is_none_or(|c| c.bytecode_len > 48 || unshared_cost > self.inline_budget);
            if share_body {
                let all_same_validity = group.iter().all(|e| e.validity == rep.validity);
                let group_hit_bb = self.b.create_block();
                let mut next_miss_bb = group_hit_bb;
                for entry in &group {
                    let sref = self.consts.intern(entry.shape);
                    let cond = self.b.emit_val(Op::TestShape(this_val, sref), None);
                    let miss_bb = self.b.create_block();
                    if all_same_validity {
                        self.b.terminate(Terminator::Branch {
                            cond,
                            then_target: group_hit_bb,
                            then_args: Vec::new(),
                            else_target: miss_bb,
                            else_args: Vec::new(),
                        });
                    } else {
                        let arm_bb = self.b.create_block();
                        self.b.terminate(Terminator::Branch {
                            cond,
                            then_target: arm_bb,
                            then_args: Vec::new(),
                            else_target: miss_bb,
                            else_args: Vec::new(),
                        });
                        self.b.switch_to_block(arm_bb);
                        let vref = self.consts.intern(entry.validity);
                        self.b.emit_void(Op::GuardValidity(vref), Some(get_fs));
                        self.b.terminate(Terminator::Jump {
                            target: group_hit_bb,
                            args: Vec::new(),
                        });
                    }
                    self.b.switch_to_block(miss_bb);
                    next_miss_bb = miss_bb;
                }
                self.b.switch_to_block(group_hit_bb);
                if all_same_validity {
                    let vref = self.consts.intern(rep.validity);
                    self.b.emit_void(Op::GuardValidity(vref), Some(get_fs));
                }
                let href = self.consts.intern(rep.holder);
                let hval = self.c_val(ConstVal::Heap(href));
                let loaded_fn = if rep.in_object {
                    let off = fixed_slot_off(rep.slot_index)?;
                    self.b.emit_val(
                        Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                        None,
                    )
                } else {
                    self.emit_load_dynamic_slot(hval, rep.slot_index, get_fs)?
                };
                self.emit_fused_poly_arm_call(
                    rep.fn_cell,
                    loaded_fn,
                    this_val,
                    &raw_args,
                    &raw_arg_tys,
                    (get_fs, outer_fs),
                    merge_bb,
                    &mut merged_ty,
                )?;
                self.b.switch_to_block(next_miss_bb);
                continue;
            }
            for entry in group {
                let sref = self.consts.intern(entry.shape);
                let cond = self.b.emit_val(Op::TestShape(this_val, sref), None);
                let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                self.b.terminate(Terminator::Branch {
                    cond,
                    then_target: hit_bb,
                    then_args: Vec::new(),
                    else_target: miss_bb,
                    else_args: Vec::new(),
                });
                self.b.switch_to_block(hit_bb);

                let (vref, href) = (
                    self.consts.intern(entry.validity),
                    self.consts.intern(entry.holder),
                );
                self.b.emit_void(Op::GuardValidity(vref), Some(get_fs));
                let hval = self.c_val(ConstVal::Heap(href));
                let loaded_fn = if entry.in_object {
                    let off = fixed_slot_off(entry.slot_index)?;
                    self.b.emit_val(
                        Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                        None,
                    )
                } else {
                    self.emit_load_dynamic_slot(hval, entry.slot_index, get_fs)?
                };
                self.emit_fused_poly_arm_call(
                    entry.fn_cell,
                    loaded_fn,
                    this_val,
                    &raw_args,
                    &raw_arg_tys,
                    (get_fs, outer_fs),
                    merge_bb,
                    &mut merged_ty,
                )?;
                self.b.switch_to_block(miss_bb);
            }
        }

        self.b.terminate(Terminator::Deopt {
            fs: get_fs,
            reason: DeoptReason::ShapeMismatch,
        });
        self.b.switch_to_block(merge_bb);
        let final_ty = if merged_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            merged_ty
        };
        self.set_reg(dst, merged_res, final_ty);
        Ok(InlineOutcome::Continued)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fused_poly_arm_call(
        &mut self,
        fn_cell: CellPtr,
        loaded_fn: ValueId,
        this_val: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
        fs_pair: (FsId, FsId),
        merge_bb: BlockId,
        merged_ty: &mut TypeSet,
    ) -> Result<(), BuildFailure> {
        let (get_fs, outer_fs) = fs_pair;
        let argc = raw_args.len();
        let can_inline = self.inline_depth < MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            && self.vstack.is_empty()
            && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            && !self.inline_stack.contains(&fn_cell.addr())
            && self.snap.self_fn != Some(fn_cell)
            && self
                .snap
                .inline_callees
                .get(&fn_cell.addr())
                .is_some_and(|c| {
                    let cost = if c.is_small_leaf() {
                        c.bytecode_len / 2
                    } else {
                        c.bytecode_len
                    };
                    (c.is_small_leaf() || self.inline_depth < MAX_INLINE_DEPTH)
                        && !self.skip_loop_callee(c.has_loop(), c.has_multi_loop(), c.bytecode_len)
                        && self.can_fit_mir_budget(c.has_loop(), c.bytecode_len)
                        && self.can_fit_deopt_slots(c.reg_count, argc)
                        && cost <= self.inline_budget
                });

        if can_inline && let Some(callee) = self.snap.inline_callees.remove(&fn_cell.addr()) {
            let fref = self.consts.intern(fn_cell);
            self.b
                .emit_void(Op::GuardFunction(loaded_fn, fref), Some(get_fs));
            if let Some((ret_val, ret_ty)) = self.emit_inlined_callee_body(
                callee,
                fn_cell,
                fref,
                this_val,
                raw_args,
                raw_arg_tys,
                get_fs,
                outer_fs,
            )? {
                *merged_ty = merged_ty.union(ret_ty);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![ret_val],
                });
            }
        } else {
            *merged_ty = TypeSet::ANY_JS;
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(loaded_fn), this_val, raw_args.to_vec()),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        }
        Ok(())
    }

    #[inline]
    const fn can_fit_deopt_slots(&self, callee_regs: usize, argc: usize) -> bool {
        self.inline_slot_depth + self.reg_count + callee_regs + argc + DEOPT_SLOT_HEADROOM
            <= super::runtime::MAX_DEOPT_SLOTS
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inlined_callee_body(
        &mut self,
        callee: InlineCallee,
        target_cell: CellPtr,
        fref: HeapRef,
        this_val: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
        call_fs: FsId,
        outer_fs: FsId,
    ) -> Result<Option<(ValueId, TypeSet)>, BuildFailure> {
        let budget_cost = if callee.is_small_leaf() {
            callee.bytecode_len / 2
        } else {
            callee.bytecode_len
        };
        self.inline_budget = self.inline_budget.saturating_sub(budget_cost);
        if callee.uses_this() && !callee.strict() {
            self.b.emit_void(Op::GuardObject(this_val), Some(call_fs));
        }
        let callee_env_val = self.emit_inline_env_guard(callee.env_cell, call_fs);

        let is_in_place = callee.reachable.len() == 1
            && !callee
                .decoded
                .iter()
                .any(|d| branch_target(&d.instr).is_some());
        let (reg_count, max_arg_count, callee_strict, callee_warm) = (
            callee.reg_count,
            callee.max_arg_count,
            callee.strict(),
            callee.warm_for_cold_deopt(),
        );
        let inline_frame = InlineFrame::Call {
            outer_fs,
            fn_href: fref,
            raw_args: raw_args.to_vec(),
            is_construct: false,
        };

        self.inline_stack.push(target_cell.addr());
        if is_in_place {
            let (params, param_tys, init_state) = self.prepare_in_place_args_from_vals(
                reg_count,
                max_arg_count,
                raw_args,
                raw_arg_tys,
            );
            let saved = self.enter_inline_in_place(
                (reg_count, max_arg_count),
                *callee.snap,
                callee.live_in,
                (params, param_tys, init_state),
                (this_val, callee_env_val, inline_frame, false, None),
            );
            self.cur_strict = callee_strict;
            self.warm_for_cold_deopt |= callee_warm;
            let res = self.emit_in_place_body(&callee.decoded);
            let ret_opt = self.inline_ret_val;
            let ret_ty = if self.inline_ret_ty.is_empty() {
                TypeSet::ANY_JS
            } else {
                self.inline_ret_ty
            };
            let (callee_snap, callee_live) = self.exit_inline_frame(saved);
            self.inline_stack.pop();
            self.snap.inline_callees.insert(
                target_cell.addr(),
                InlineCallee {
                    live_in: callee_live,
                    snap: Box::new(callee_snap),
                    ..callee
                },
            );
            res?;
            return Ok(ret_opt.map(|v| (v, ret_ty)));
        }

        let ret_bb = self.b.create_block();
        let ret_val = self
            .b
            .add_block_param(ret_bb, Repr::Tagged, TypeSet::ANY_JS);
        let cfg = self.prepare_cfg_from_vals(
            reg_count,
            max_arg_count,
            &callee.reachable,
            raw_args,
            raw_arg_tys,
        );
        self.b.terminate(Terminator::Jump {
            target: cfg.pc_map[&0],
            args: cfg.init_state.clone(),
        });

        let saved = self.enter_inline_frame(
            (reg_count, max_arg_count),
            *callee.snap,
            callee.live_in,
            cfg,
            (this_val, callee_env_val, inline_frame, ret_bb, false, None),
        );
        self.cur_strict = callee_strict;
        self.warm_for_cold_deopt |= callee_warm;
        let res = self.emit_blocks_in(&callee.decoded, &callee.all_leaders, &callee.reachable);
        let ret_ty = if self.inline_ret_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            self.inline_ret_ty
        };
        let (callee_snap, callee_live) = self.exit_inline_frame(saved);
        self.inline_stack.pop();
        self.snap.inline_callees.insert(
            target_cell.addr(),
            InlineCallee {
                live_in: callee_live,
                snap: Box::new(callee_snap),
                ..callee
            },
        );
        res?;
        self.b.switch_to_block(ret_bb);
        Ok(Some((ret_val, ret_ty)))
    }

    /// Attempts to inline a monomorphic base or derived constructor chain (`new Ctor(...)`)
    /// directly into the current MIR CFG, emitting a single `Op::Allocate(final_shape, final_words)`
    /// plus fixed-slot stores and optional post-init tail method calls.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_inlined_construct(
        &mut self,
        dst: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        if self.inline_depth >= MAX_TOTAL_INLINE_DEPTH || !self.vstack.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(CtorSnap::Ready(mut ctor)) = self.snap.inline_ctors.remove(&target_cell.addr())
        else {
            return Ok(InlineOutcome::NotInlined);
        };
        let has_tail = ctor.stages.iter().any(|s| s.tail_call_pc.is_some());
        if has_tail && self.inline_depth >= MAX_INLINE_DEPTH {
            self.snap
                .inline_ctors
                .insert(target_cell.addr(), CtorSnap::Ready(ctor));
            return Ok(InlineOutcome::NotInlined);
        }
        let (_pc, next_pc) = pc_span;
        let caller_after_fs = if has_tail {
            if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
                self.snap
                    .inline_ctors
                    .insert(target_cell.addr(), CtorSnap::Ready(ctor));
                return Ok(InlineOutcome::NotInlined);
            }
            let Some(afs) = self.after_call_frame_state(next_pc, dst) else {
                self.snap
                    .inline_ctors
                    .insert(target_cell.addr(), CtorSnap::Ready(ctor));
                return Ok(InlineOutcome::NotInlined);
            };
            Some(afs)
        } else {
            None
        };

        let (args_start, argc) = arg_span;
        let callee_val = self.reg_val(func);
        let fref = self.consts.intern(target_cell);
        self.b
            .emit_void(Op::GuardFunction(callee_val, fref), Some(fs));

        // Guard `Ctor.prototype === expected_proto` and every derived constructor's `[[Prototype]]`
        // link (via its shape) so `Object.setPrototypeOf(Derived, ...)` deoptimizes cleanly.
        let leaf_ctor_sref = self.consts.intern(ctor.stages[0].ctor_shape);
        self.b
            .emit_void(Op::GuardShape(callee_val, leaf_ctor_sref), Some(fs));
        let proto_val = self.emit_load_dynamic_slot(callee_val, ctor.proto_dyn_idx, fs)?;
        let exp_proto_ref = self.consts.intern(ctor.expected_proto);
        let exp_proto_val = self.c_val(ConstVal::Heap(exp_proto_ref));
        let same_proto = self
            .b
            .emit_val(Op::CmpTaggedIdentity(proto_val, exp_proto_val), None);
        self.emit_deopt_if_false(same_proto, fs, DeoptReason::ShapeMismatch);

        for stage in ctor.stages.iter().skip(1) {
            let cref = self.consts.intern(stage.fn_cell);
            let sref = self.consts.intern(stage.ctor_shape);
            let cval = self.c_val(ConstVal::Heap(cref));
            self.b.emit_void(Op::GuardShape(cval, sref), Some(fs));
        }

        // Guard that no prototype in the chain gained a conflicting setter or readonly property.
        match &ctor.proto_guard {
            ProtoChainGuard::Validity(vc) => {
                let vref = self.consts.intern(*vc);
                self.b.emit_void(Op::GuardValidity(vref), Some(fs));
            }
            ProtoChainGuard::Chain(nodes) => {
                for &node in nodes {
                    match node {
                        ProtoNodeGuard::Shape { proto, shape } => {
                            let pref = self.consts.intern(proto);
                            let sref = self.consts.intern(shape);
                            let pval = self.c_val(ConstVal::Heap(pref));
                            self.b.emit_void(Op::GuardShape(pval, sref), Some(fs));
                        }
                        ProtoNodeGuard::Dict {
                            proto,
                            shape,
                            dict,
                            version,
                        } => {
                            let pref = self.consts.intern(proto);
                            let sref = self.consts.intern(shape);
                            let dref = self.consts.intern(dict);
                            let pval = self.c_val(ConstVal::Heap(pref));
                            self.b.emit_void(Op::GuardShape(pval, sref), Some(fs));
                            #[allow(clippy::cast_possible_truncation)]
                            let actual_dict = self.b.emit_val(
                                Op::LoadField(
                                    pval,
                                    FieldKind::Fixed,
                                    OBJECT_SLOTS_OFFSET as u32,
                                    Repr::Tagged,
                                ),
                                None,
                            );
                            let exp_dict = self.c_val(ConstVal::Heap(dref));
                            let same_dict = self
                                .b
                                .emit_val(Op::CmpTaggedIdentity(actual_dict, exp_dict), None);
                            self.emit_deopt_if_false(same_dict, fs, DeoptReason::ShapeMismatch);
                            #[allow(clippy::cast_possible_truncation)]
                            let cur_ver = self.b.emit_val(
                                Op::LoadField(
                                    actual_dict,
                                    FieldKind::Fixed,
                                    NAME_DICT_VERSION_OFFSET as u32,
                                    Repr::Int32,
                                ),
                                None,
                            );
                            let exp_ver = self.c_i32(version.cast_signed());
                            let ver_ok = self
                                .b
                                .emit_val(Op::CmpI32(IntCmp::Eq, cur_ver, exp_ver), None);
                            self.emit_deopt_if_false(ver_ok, fs, DeoptReason::ShapeMismatch);
                        }
                    }
                }
            }
        }

        // Allocate the new instance at its warmed-up `final_shape` in the nursery TLAB.
        let final_sref = self.consts.intern(ctor.final_shape);
        let new_obj = self
            .b
            .emit_val(Op::Allocate(final_sref, ctor.final_words), Some(fs));

        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();

        let outer_stage = ctor.stages.remove(0);
        ctor.stages.reverse();
        let saved_chain = self.ctor_chain.replace(Box::new(ActiveCtorChain {
            pending_supers: ctor.stages,
            completed_supers: Vec::new(),
            caller_after_fs,
            caller_fs: fs,
            cur_tail: None,
            cur_raw_args: Vec::new(),
            cur_raw_arg_tys: Vec::new(),
        }));

        let stage_res = self.emit_ctor_stage(outer_stage, new_obj, &raw_args, &raw_arg_tys);
        let active_chain = self.ctor_chain.take();
        self.ctor_chain = saved_chain;

        let (ret_opt, recovered_outer) = stage_res?;
        let mut restored_stages = Vec::new();
        restored_stages.push(recovered_outer);
        if let Some(chain) = active_chain {
            restored_stages.extend(chain.completed_supers.into_iter().rev());
            restored_stages.extend(chain.pending_supers.into_iter().rev());
        }
        self.snap.inline_ctors.insert(
            target_cell.addr(),
            CtorSnap::Ready(InlineCtor {
                stages: restored_stages,
                ..ctor
            }),
        );
        let Some(ret_val) = ret_opt else {
            return Ok(InlineOutcome::Terminated);
        };
        self.set_reg(dst, ret_val, TypeSet::OBJECT);
        Ok(InlineOutcome::Continued)
    }

    fn emit_ctor_stage(
        &mut self,
        stage: CtorStage,
        new_obj: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
    ) -> Result<(Option<ValueId>, CtorStage), BuildFailure> {
        let caller_fs = self
            .ctor_chain
            .as_ref()
            .map_or_else(|| Err(BuildFailure::Unsupported), |c| Ok(c.caller_fs))?;
        let callee_env_val = self.emit_inline_env_guard(stage.env_cell, caller_fs);
        let stage_fref = self.consts.intern(stage.fn_cell);

        let prev_stage_meta = if let Some(ref mut chain) = self.ctor_chain {
            let prev_tail = chain.cur_tail.replace(
                stage
                    .tail_call_pc
                    .map(|tpc| (tpc, stage_fref, raw_args.to_vec()))
                    .unwrap_or((u32::MAX, stage_fref, Vec::new())),
            );
            let prev_args = core::mem::replace(&mut chain.cur_raw_args, raw_args.to_vec());
            let prev_arg_tys = core::mem::replace(&mut chain.cur_raw_arg_tys, raw_arg_tys.to_vec());
            Some((prev_tail, prev_args, prev_arg_tys))
        } else {
            None
        };

        let (reg_count, max_arg_count, is_strict) =
            (stage.reg_count, stage.max_arg_count, stage.is_strict);
        let is_in_place = stage.leaders.len() == 1;

        let (res, ret_opt, recovered_slots, ctor_snap, ctor_live) = if is_in_place {
            let (params, param_tys, init_state) = self.prepare_in_place_args_from_vals(
                reg_count,
                max_arg_count,
                raw_args,
                raw_arg_tys,
            );
            let saved = self.enter_inline_in_place(
                (reg_count, max_arg_count),
                *stage.snap,
                stage.live_in,
                (params, param_tys, init_state),
                (
                    new_obj,
                    callee_env_val,
                    InlineFrame::Ctor { caller_fs },
                    true,
                    Some(stage.store_slots),
                ),
            );
            self.cur_strict = is_strict;
            let res = self.emit_in_place_body(&stage.decoded);
            let ret_opt = self.inline_ret_val;
            let recovered_slots = self.ctor_store_slots.take().unwrap_or_default();
            let (ctor_snap, ctor_live) = self.exit_inline_frame(saved);
            (res, ret_opt, recovered_slots, ctor_snap, ctor_live)
        } else {
            let ret_bb = self.b.create_block();
            let ret_val = self
                .b
                .add_block_param(ret_bb, Repr::Tagged, TypeSet::OBJECT);
            let cfg = self.prepare_cfg_from_vals(
                reg_count,
                max_arg_count,
                &stage.leaders,
                raw_args,
                raw_arg_tys,
            );
            self.b.terminate(Terminator::Jump {
                target: cfg.pc_map[&0],
                args: cfg.init_state.clone(),
            });
            let saved = self.enter_inline_frame(
                (reg_count, max_arg_count),
                *stage.snap,
                stage.live_in,
                cfg,
                (
                    new_obj,
                    callee_env_val,
                    InlineFrame::Ctor { caller_fs },
                    ret_bb,
                    true,
                    Some(stage.store_slots),
                ),
            );
            self.cur_strict = is_strict;
            let res = self.emit_blocks(&stage.decoded, &stage.leaders);
            let recovered_slots = self.ctor_store_slots.take().unwrap_or_default();
            let (ctor_snap, ctor_live) = self.exit_inline_frame(saved);
            if res.is_ok() {
                self.b.switch_to_block(ret_bb);
            }
            (res, Some(ret_val), recovered_slots, ctor_snap, ctor_live)
        };

        if let (Some(chain), Some((prev_tail, prev_args, prev_arg_tys))) =
            (self.ctor_chain.as_mut(), prev_stage_meta)
        {
            chain.cur_tail = prev_tail;
            chain.cur_raw_args = prev_args;
            chain.cur_raw_arg_tys = prev_arg_tys;
        }
        res?;
        Ok((
            ret_opt,
            CtorStage {
                store_slots: recovered_slots,
                live_in: ctor_live,
                snap: Box::new(ctor_snap),
                ..stage
            },
        ))
    }

    /// Transitions an active inlined constructor stage from `InlineFrame::Ctor` into
    /// `InlineFrame::Call { is_construct: true }` upon reaching its post-init `tail_call_pc`.
    pub(super) fn maybe_activate_ctor_tail_frame(&mut self, pc: u32) {
        if !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            return;
        }
        let Some(chain) = self.ctor_chain.as_ref() else {
            return;
        };
        let Some(outer_fs) = chain.caller_after_fs else {
            return;
        };
        if let Some((tail_pc, fn_href, ref raw_args)) = chain.cur_tail
            && tail_pc == pc
        {
            self.inline_frame = Some(InlineFrame::Call {
                outer_fs,
                fn_href,
                raw_args: raw_args.clone(),
                is_construct: true,
            });
        }
    }

    /// Lowers `Instruction::GetFunctionObject` inside an inlined derived constructor stage to the
    /// statically guarded current constructor function cell.
    pub(super) fn emit_inlined_ctor_get_fn_obj(
        &mut self,
        dst: RegisterOperand,
    ) -> Result<(), BuildFailure> {
        if !self.inline_is_ctor {
            return Err(BuildFailure::Unsupported);
        }
        let fn_href = self
            .ctor_chain
            .as_ref()
            .and_then(|c| c.cur_tail.as_ref().map(|t| t.1))
            .ok_or(BuildFailure::Unsupported)?;
        let val = self.c_val(ConstVal::Heap(fn_href));
        self.set_reg(dst, val, TypeSet::OBJECT);
        Ok(())
    }

    /// Lowers `Instruction::GetPrototype` on the current derived constructor inside an inlined
    /// constructor stage to the statically guarded direct super constructor cell.
    pub(super) fn emit_inlined_ctor_get_super_proto(
        &mut self,
        dst: RegisterOperand,
    ) -> Result<(), BuildFailure> {
        if !self.inline_is_ctor {
            return Err(BuildFailure::Unsupported);
        }
        let super_cell = self
            .ctor_chain
            .as_ref()
            .and_then(|c| c.pending_supers.last().map(|s| s.fn_cell))
            .ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(super_cell);
        let val = self.c_val(ConstVal::Heap(sref));
        self.set_reg(dst, val, TypeSet::OBJECT);
        Ok(())
    }

    /// Lowers `Instruction::SuperCall { argument_count }` inside a derived constructor stage by
    /// popping `argc` arguments plus the calling-convention `(undefined, super_ctor)` pair from
    /// `vstack`, inlining the next super stage, and pushing `this_param`.
    pub(super) fn emit_inlined_super_call(&mut self, argc: usize) -> Result<(), BuildFailure> {
        if !self.inline_is_ctor || self.vstack.len() < argc + 2 {
            return Err(BuildFailure::Unsupported);
        }
        let mut sargs = Vec::with_capacity(argc);
        let mut sarg_tys = Vec::with_capacity(argc);
        for _ in 0..argc {
            let (v, ty) = self.vstack.pop().ok_or(BuildFailure::Unsupported)?;
            sargs.push(v);
            sarg_tys.push(ty);
        }
        // Discard `(super_ctor, undefined)` pushed by `GetFunctionObject; GetPrototype; Push*2`.
        let _ = self.vstack.pop().ok_or(BuildFailure::Unsupported)?;
        let _ = self.vstack.pop().ok_or(BuildFailure::Unsupported)?;
        sargs.reverse();
        sarg_tys.reverse();
        self.emit_inlined_super_stage(&sargs, &sarg_tys)
    }

    /// Lowers `Instruction::SuperCallDerived` by forwarding the derived stage's full raw args.
    pub(super) fn emit_inlined_super_call_derived(&mut self) -> Result<(), BuildFailure> {
        if !self.inline_is_ctor || !self.vstack.is_empty() {
            return Err(BuildFailure::Unsupported);
        }
        let (sargs, sarg_tys) = self
            .ctor_chain
            .as_ref()
            .map(|c| (c.cur_raw_args.clone(), c.cur_raw_arg_tys.clone()))
            .ok_or(BuildFailure::Unsupported)?;
        self.emit_inlined_super_stage(&sargs, &sarg_tys)
    }

    fn emit_inlined_super_stage(
        &mut self,
        sargs: &[ValueId],
        sarg_tys: &[TypeSet],
    ) -> Result<(), BuildFailure> {
        let super_stage = self
            .ctor_chain
            .as_mut()
            .and_then(|c| c.pending_supers.pop())
            .ok_or(BuildFailure::Unsupported)?;
        let this_obj = self.this_param;
        let (ret_opt, completed) = self.emit_ctor_stage(super_stage, this_obj, sargs, sarg_tys)?;
        if let Some(chain) = self.ctor_chain.as_mut() {
            chain.completed_supers.push(completed);
        }
        let ret_this = ret_opt.unwrap_or(this_obj);
        self.vstack.push((ret_this, TypeSet::OBJECT));
        Ok(())
    }

    fn emit_inline_env_guard(&mut self, env_cell: Option<CellPtr>, fs: FsId) -> ValueId {
        if let Some(cell) = env_cell {
            let eref = self.consts.intern(cell);
            let ev = self.c_val(ConstVal::Heap(eref));
            #[allow(clippy::cast_possible_truncation)]
            let flags = self.b.emit_val(
                Op::LoadField(
                    ev,
                    FieldKind::Context,
                    CONTEXT_FLAGS_OFFSET as u32,
                    Repr::Int32,
                ),
                None,
            );
            let mask = self.c_i32(CONTEXT_FLAG_POISONED.cast_signed());
            let masked = self.b.emit_val(Op::BitOpI32(BitOp::And, flags, mask), None);
            let zero = self.c_i32(0);
            let clean = self.b.emit_val(Op::CmpI32(IntCmp::Eq, masked, zero), None);
            self.emit_deopt_if_false(clean, fs, DeoptReason::Invalidated);
            ev
        } else {
            self.c_val(ConstVal::Undefined)
        }
    }

    fn prepare_in_place_args_from_vals(
        &mut self,
        reg_count: usize,
        max_arg_count: u32,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
    ) -> (Vec<ValueId>, Vec<TypeSet>, Vec<ValueId>) {
        let undef = self.c_val(ConstVal::Undefined);
        let mut params = Vec::with_capacity(max_arg_count as usize);
        let mut param_tys = Vec::with_capacity(max_arg_count as usize);
        for i in 0..max_arg_count as usize {
            params.push(raw_args.get(i).copied().unwrap_or(undef));
            param_tys.push(raw_arg_tys.get(i).copied().unwrap_or(TypeSet::UNDEFINED));
        }
        (params, param_tys, vec![undef; reg_count + 1])
    }

    fn emit_in_place_body(&mut self, decoded: &[DecodedInst]) -> Result<(), BuildFailure> {
        let mut terminated = false;
        for (idx, item) in decoded.iter().enumerate() {
            if terminated {
                break;
            }
            self.maybe_activate_ctor_tail_frame(item.pc);
            terminated =
                self.emit_instr(&item.instr, item.pc, item.next_pc, &decoded[idx + 1..])?;
        }
        if !self.vstack.is_empty() {
            return Err(BuildFailure::Unsupported);
        }
        if !terminated {
            self.terminate_return();
        }
        Ok(())
    }

    fn enter_inline_in_place(
        &mut self,
        counts: (usize, u32),
        callee_snap: OptSnapshot,
        callee_live: FxHashMap<u32, u128>,
        args: (Vec<ValueId>, Vec<TypeSet>, Vec<ValueId>),
        ctx: (
            ValueId,
            ValueId,
            InlineFrame,
            bool,
            Option<FxHashMap<u32, u32>>,
        ),
    ) -> SavedCallerFrame {
        let (reg_count, max_arg_count) = counts;
        let (params, param_tys, init_state) = args;
        let (this_val, env_val, frame, is_ctor, store_slots) = ctx;
        let slot_count = reg_count + 1;
        let saved = SavedCallerFrame {
            reg_count: core::mem::replace(&mut self.reg_count, reg_count),
            max_arg_count: core::mem::replace(&mut self.max_arg_count, max_arg_count),
            pure_for_self_call: core::mem::replace(&mut self.pure_for_self_call, false),
            cur_strict: self.cur_strict,
            warm_for_cold_deopt: self.warm_for_cold_deopt,
            cur_block_is_header: core::mem::replace(&mut self.cur_block_is_header, true),
            pc_to_block: core::mem::take(&mut self.pc_to_block),
            block_params: core::mem::take(&mut self.block_params),
            state: core::mem::replace(&mut self.state, init_state),
            state_ty: core::mem::replace(&mut self.state_ty, vec![TypeSet::ANY_JS; slot_count]),
            reg_known_fns: core::mem::replace(&mut self.reg_known_fns, vec![None; slot_count]),
            pending_poly_method: self.pending_poly_method.take(),
            inline_slot_depth: self.inline_slot_depth,
            params: core::mem::replace(&mut self.params, params),
            param_tys: core::mem::replace(&mut self.param_tys, param_tys),
            this_param: core::mem::replace(&mut self.this_param, this_val),
            env_param: core::mem::replace(&mut self.env_param, env_val),
            env_stack_idx: self.env_stack_idx,
            vstack: core::mem::take(&mut self.vstack),
            snap: core::mem::replace(&mut self.snap, callee_snap),
            live_in: core::mem::replace(&mut self.live_in, callee_live),
            inline_depth: self.inline_depth,
            inline_frame: self.inline_frame.replace(frame),
            inline_return_bb: self.inline_return_bb.take(),
            inline_in_place: core::mem::replace(&mut self.inline_in_place, true),
            inline_ret_val: self.inline_ret_val.take(),
            inline_ret_ty: core::mem::replace(&mut self.inline_ret_ty, TypeSet::empty()),
            inline_is_ctor: core::mem::replace(&mut self.inline_is_ctor, is_ctor),
            ctor_store_slots: core::mem::replace(&mut self.ctor_store_slots, store_slots),
            ctor_chain: if is_ctor {
                None
            } else {
                self.ctor_chain.take()
            },
        };
        self.inline_depth = saved.inline_depth + 1;
        self.inline_slot_depth = saved.inline_slot_depth
            + saved.reg_count
            + usize::try_from(saved.max_arg_count).unwrap_or(0)
            + 3;
        saved
    }

    fn prepare_cfg_from_vals(
        &mut self,
        reg_count: usize,
        max_arg_count: u32,
        leaders: &[u32],
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
    ) -> CalleeCfg {
        let slot_count = reg_count + 1;
        let mut pc_map = FxHashMap::default();
        let mut bp_map = FxHashMap::default();
        for &lpc in leaders {
            let bb = self.b.create_block();
            let mut ps = Vec::with_capacity(slot_count);
            for _ in 0..slot_count {
                ps.push(self.b.add_block_param(bb, Repr::Tagged, TypeSet::ANY_JS));
            }
            pc_map.insert(lpc, bb);
            bp_map.insert(bb, ps);
        }
        let undef = self.c_val(ConstVal::Undefined);
        let mut params = Vec::with_capacity(max_arg_count as usize);
        let mut param_tys = Vec::with_capacity(max_arg_count as usize);
        for i in 0..max_arg_count as usize {
            params.push(raw_args.get(i).copied().unwrap_or(undef));
            param_tys.push(raw_arg_tys.get(i).copied().unwrap_or(TypeSet::UNDEFINED));
        }
        CalleeCfg {
            params,
            param_tys,
            init_state: vec![undef; slot_count],
            pc_map,
            bp_map,
        }
    }

    fn enter_inline_frame(
        &mut self,
        counts: (usize, u32),
        callee_snap: OptSnapshot,
        callee_live: FxHashMap<u32, u128>,
        cfg: CalleeCfg,
        ctx: (
            ValueId,
            ValueId,
            InlineFrame,
            BlockId,
            bool,
            Option<FxHashMap<u32, u32>>,
        ),
    ) -> SavedCallerFrame {
        let (reg_count, max_arg_count) = counts;
        let (this_val, env_val, frame, ret_bb, is_ctor, store_slots) = ctx;
        let slot_count = reg_count + 1;
        let saved = SavedCallerFrame {
            reg_count: core::mem::replace(&mut self.reg_count, reg_count),
            max_arg_count: core::mem::replace(&mut self.max_arg_count, max_arg_count),
            pure_for_self_call: core::mem::replace(&mut self.pure_for_self_call, false),
            cur_strict: self.cur_strict,
            warm_for_cold_deopt: self.warm_for_cold_deopt,
            cur_block_is_header: core::mem::replace(&mut self.cur_block_is_header, true),
            pc_to_block: core::mem::replace(&mut self.pc_to_block, cfg.pc_map),
            block_params: core::mem::replace(&mut self.block_params, cfg.bp_map),
            state: core::mem::replace(&mut self.state, cfg.init_state),
            state_ty: core::mem::replace(&mut self.state_ty, vec![TypeSet::ANY_JS; slot_count]),
            reg_known_fns: core::mem::replace(&mut self.reg_known_fns, vec![None; slot_count]),
            pending_poly_method: self.pending_poly_method.take(),
            inline_slot_depth: self.inline_slot_depth,
            params: core::mem::replace(&mut self.params, cfg.params),
            param_tys: core::mem::replace(&mut self.param_tys, cfg.param_tys),
            this_param: core::mem::replace(&mut self.this_param, this_val),
            env_param: core::mem::replace(&mut self.env_param, env_val),
            env_stack_idx: self.env_stack_idx,
            vstack: core::mem::take(&mut self.vstack),
            snap: core::mem::replace(&mut self.snap, callee_snap),
            live_in: core::mem::replace(&mut self.live_in, callee_live),
            inline_depth: self.inline_depth,
            inline_frame: self.inline_frame.replace(frame),
            inline_return_bb: self.inline_return_bb.replace(ret_bb),
            inline_in_place: core::mem::replace(&mut self.inline_in_place, false),
            inline_ret_val: self.inline_ret_val.take(),
            inline_ret_ty: core::mem::replace(&mut self.inline_ret_ty, TypeSet::empty()),
            inline_is_ctor: core::mem::replace(&mut self.inline_is_ctor, is_ctor),
            ctor_store_slots: core::mem::replace(&mut self.ctor_store_slots, store_slots),
            ctor_chain: if is_ctor {
                None
            } else {
                self.ctor_chain.take()
            },
        };
        self.inline_depth = saved.inline_depth + 1;
        self.inline_slot_depth = saved.inline_slot_depth
            + saved.reg_count
            + usize::try_from(saved.max_arg_count).unwrap_or(0)
            + 3;
        saved
    }

    fn exit_inline_frame(
        &mut self,
        saved: SavedCallerFrame,
    ) -> (OptSnapshot, FxHashMap<u32, u128>) {
        let callee_snap = core::mem::replace(&mut self.snap, saved.snap);
        let callee_live = core::mem::replace(&mut self.live_in, saved.live_in);
        if saved.ctor_chain.is_some() {
            self.ctor_chain = saved.ctor_chain;
        }
        self.ctor_store_slots = saved.ctor_store_slots;
        self.inline_is_ctor = saved.inline_is_ctor;
        self.inline_ret_ty = saved.inline_ret_ty;
        self.inline_ret_val = saved.inline_ret_val;
        self.inline_in_place = saved.inline_in_place;
        self.inline_return_bb = saved.inline_return_bb;
        self.inline_frame = saved.inline_frame;
        self.inline_depth = saved.inline_depth;
        self.vstack = saved.vstack;
        self.env_stack_idx = saved.env_stack_idx;
        self.env_param = saved.env_param;
        self.this_param = saved.this_param;
        self.param_tys = saved.param_tys;
        self.params = saved.params;
        self.reg_known_fns = saved.reg_known_fns;
        self.pending_poly_method = saved.pending_poly_method;
        self.inline_slot_depth = saved.inline_slot_depth;
        self.state_ty = saved.state_ty;
        self.state = saved.state;
        self.block_params = saved.block_params;
        self.pc_to_block = saved.pc_to_block;
        self.cur_block_is_header = saved.cur_block_is_header;
        self.warm_for_cold_deopt = saved.warm_for_cold_deopt;
        self.cur_strict = saved.cur_strict;
        self.pure_for_self_call = saved.pure_for_self_call;
        self.max_arg_count = saved.max_arg_count;
        self.reg_count = saved.reg_count;
        (callee_snap, callee_live)
    }
}
