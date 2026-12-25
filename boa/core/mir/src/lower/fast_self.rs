//! Dual-entry `CallConv::Fast` lowering for pure `Int32` self-recursive MIR functions.
//!
//! When a MIR function has no GC allocations, no memory stores, no external calls, and passes
//! only `Int32` arguments/results across `Op::CallSelf` (`1..=4` arguments), this module emits:
//! 1. An outer C-ABI wrapper at offset `0` that validates arguments, closure/global guards, and
//!    recursion headroom once, then invokes the inner body with `call rel32`.
//! 2. A 16-byte-aligned `CallConv::Fast` inner function `(rem_depth: I32, a0..ak: I32) -> I64`
//!    that recurses with direct `call rel32`, keeps `rem_depth` and arguments in registers with
//!    zero NaN-boxing or stack spill slots, and returns `(0 << 32) | (res as u32)` on success or
//!    `1 << 32` to trigger deoptimization at the outer entry frame state.

use std::collections::{HashMap, HashSet};

use boa_jit_abi::{INT32_TAG, MAX_T2_SELF_RECURSION, RuntimeFn, Status, jit_context_offsets};
use cranelift_codegen::Context as ClifContext;
use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Ieee64;
use cranelift_codegen::ir::types::{F64, I8, I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, BlockArg, ExtFuncData, ExternalName, FuncRef, Function, InstBuilder,
    MemFlagsData, SigRef, Signature, Type, UserExternalName, UserFuncName, Value,
};
use cranelift_codegen::isa::{CallConv, TargetIsa};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

use crate::index::{BlockId, FsId, HeapRef, ProtectorId, ValueId};
use crate::ir::{
    BitOp, ConstVal, Def, DeoptReason, FieldKind, FloatCmp, FsValue, Func, IntCmp, IntrinsicOp,
    OnOverflow, Op, Repr, Terminator,
};
use crate::snapshot::CompiledFunction;
use crate::verify::DomTree;

use super::deopt::collect_live_values;
use super::{
    BUILDER_CTX_CACHE, CLIF_CTX_CACHE, LowerError, LowerMeta, LowerOptions, LowerOutput, Lowerer,
    SigCache, jcx_offset, pad_trap_to, repr_to_clif,
};

/// Maximum `Int32` parameter count supported by the register-passed fast self-recursion ABI.
const MAX_FAST_ARGS: usize = 4;
/// Reserved `args_buf` parameter index for a single captured closure environment `ContextCell`.
const ENV_PARAM_IDX: u16 = 14;
/// Return sentinel indicating deoptimization from `fast_self` (upper 32 bits == 1).
const DEOPT_SENTINEL: i64 = 1_i64 << 32;
/// Return sentinel indicating an engine interrupt exception from `fast_self` (upper 32 bits == 2).
const EXC_SENTINEL: i64 = 2_i64 << 32;

type CompiledPart = (Vec<u8>, Vec<(u32, i64, Reloc)>);

struct FastSelfPlan {
    rpo: Vec<BlockId>,
    real_argc: usize,
    env_param: Option<ValueId>,
    entry_fs: FsId,
    guard_roots: Vec<ValueId>,
    logical_i32: Vec<bool>,
    skip_inst: Vec<bool>,
    simplified_branch: HashMap<BlockId, BlockId>,
}

/// Returns `true` when `func` is eligible for the dual-entry `CallConv::Fast` self-recursion ABI.
#[must_use]
pub fn is_fast_self_eligible(func: &Func) -> bool {
    analyze(func).is_some()
}

/// Attempts to compile `func` using the dual-entry `CallConv::Fast` self-recursion ABI.
///
/// Returns `Ok(None)` when `func` is not eligible so the caller falls back to standard lowering.
pub(super) fn try_lower_and_compile(
    func: &Func,
    isa: &dyn TargetIsa,
    options: LowerOptions,
) -> Result<Option<LowerOutput>, LowerError> {
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) || isa.pointer_type() != I64 {
        return Ok(None);
    }
    let Some(plan) = analyze(func) else {
        return Ok(None);
    };

    let inner_clif = build_inner_clif(func, &plan, isa)?;
    if options.verify_clif {
        cranelift_codegen::verify_function(&inner_clif, isa)
            .map_err(|errs| LowerError::Cranelift(errs.to_string()))?;
    }
    let Some((inner_code, inner_relocs)) = compile_part(inner_clif, isa)? else {
        return Ok(None);
    };

    let (wrap_clif, meta) = build_wrapper_clif(func, &plan, isa)?;
    if options.verify_clif {
        cranelift_codegen::verify_function(&wrap_clif, isa)
            .map_err(|errs| LowerError::Cranelift(errs.to_string()))?;
    }
    let Some((wrap_code, wrap_relocs)) = compile_part(wrap_clif, isa)? else {
        return Ok(None);
    };

    let inner_offset = (wrap_code.len() + 15) & !15;
    let mut code = Vec::with_capacity(inner_offset + inner_code.len());
    code.extend_from_slice(&wrap_code);
    pad_trap_to(&mut code, inner_offset);
    code.extend_from_slice(&inner_code);

    if !patch_call_relocs(&mut code, 0, &wrap_relocs, inner_offset)
        || !patch_call_relocs(&mut code, inner_offset, &inner_relocs, inner_offset)
    {
        return Ok(None);
    }

    Ok(Some(LowerOutput {
        compiled: CompiledFunction {
            code,
            deopt_table: meta.deopt_table,
            safepoints: Vec::new(),
            handlers: Vec::new(),
            constants: meta.constants,
            dependencies: meta.dependencies,
        },
        deopt_layouts: meta.deopt_layouts,
        fast_reg_offset: None,
    }))
}

fn compile_part(
    clif_func: Function,
    isa: &dyn TargetIsa,
) -> Result<Option<CompiledPart>, LowerError> {
    let compile_with = |ctx: &mut ClifContext| -> Result<Option<CompiledPart>, LowerError> {
        ctx.clear();
        ctx.func = clif_func;
        let compiled = ctx
            .compile(isa, &mut ControlPlane::default())
            .map_err(|err| LowerError::Cranelift(format!("{:?}", err.inner)))?;
        let mut relocs = Vec::with_capacity(compiled.buffer.relocs().len());
        for reloc in compiled.buffer.relocs() {
            match reloc.kind {
                Reloc::X86CallPCRel4 | Reloc::Arm64Call => {
                    relocs.push((reloc.offset, reloc.addend, reloc.kind));
                }
                _ => {
                    ctx.clear();
                    return Ok(None);
                }
            }
        }
        let code = compiled.code_buffer().to_vec();
        ctx.clear();
        Ok(Some((code, relocs)))
    };
    CLIF_CTX_CACHE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            compile_with(&mut guard)
        } else {
            let mut fallback = ClifContext::new();
            compile_with(&mut fallback)
        }
    })
}

fn patch_call_relocs(
    code: &mut [u8],
    part_base: usize,
    relocs: &[(u32, i64, Reloc)],
    target_offset: usize,
) -> bool {
    let Ok(target_i64) = i64::try_from(target_offset) else {
        return false;
    };
    for &(rel_off, addend, kind) in relocs {
        let patch_pos = part_base + rel_off as usize;
        let Some(end) = patch_pos.checked_add(4) else {
            return false;
        };
        let Ok(patch_i64) = i64::try_from(patch_pos) else {
            return false;
        };
        if end > code.len() {
            return false;
        }
        let disp64 = target_i64.wrapping_sub(patch_i64).wrapping_add(addend);
        match kind {
            Reloc::X86CallPCRel4 => {
                let Ok(disp32) = i32::try_from(disp64) else {
                    return false;
                };
                code[patch_pos..end].copy_from_slice(&disp32.to_le_bytes());
            }
            Reloc::Arm64Call => {
                if (disp64 & 3) != 0 {
                    return false;
                }
                let imm26 = disp64 >> 2;
                let min = -(1_i64 << 25);
                let max = (1_i64 << 25) - 1;
                if imm26 < min || imm26 > max {
                    return false;
                }
                let mut raw = [0_u8; 4];
                raw.copy_from_slice(&code[patch_pos..end]);
                let insn = u32::from_le_bytes(raw);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let patched = (insn & 0xFC00_0000) | ((imm26 as u32) & 0x03FF_FFFF);
                code[patch_pos..end].copy_from_slice(&patched.to_le_bytes());
            }
            _ => return false,
        }
    }
    true
}

fn analyze(func: &Func) -> Option<FastSelfPlan> {
    let dom = DomTree::compute(func);
    let rpo = dom.rpo().to_vec();
    if rpo.is_empty() || !func.blocks[func.entry].params.is_empty() {
        return None;
    }

    let (real_argc, env_param) = scan_signature(func, &rpo)?;
    let entry_fs = find_entry_fs(func, &rpo, real_argc)?;
    let (guard_roots, mut skip_inst, simplified_branch) =
        collect_invariants(func, &rpo, env_param)?;
    let logical_i32 = compute_logical_i32(func, &rpo, real_argc, &simplified_branch);
    validate_body(
        func,
        &rpo,
        real_argc,
        env_param,
        &logical_i32,
        &mut skip_inst,
        &simplified_branch,
    )?;

    Some(FastSelfPlan {
        rpo,
        real_argc,
        env_param,
        entry_fs,
        guard_roots,
        logical_i32,
        skip_inst,
        simplified_branch,
    })
}

fn scan_signature(func: &Func, rpo: &[BlockId]) -> Option<(usize, Option<ValueId>)> {
    let mut has_self_call = false;
    let mut real_argc = 0usize;
    let mut env_param = None;
    for &bid in rpo {
        for &iid in &func.blocks[bid].insts {
            match &func.insts[iid].op {
                Op::CallSelf(_) => has_self_call = true,
                Op::Param(i) => {
                    let idx = usize::from(*i);
                    if idx < MAX_FAST_ARGS {
                        real_argc = real_argc.max(idx + 1);
                    } else if *i == ENV_PARAM_IDX {
                        env_param = func.insts[iid].result;
                    } else {
                        return None;
                    }
                }
                _ => {}
            }
        }
    }
    (has_self_call && (1..=MAX_FAST_ARGS).contains(&real_argc)).then_some((real_argc, env_param))
}

type InvariantInfo = (Vec<ValueId>, Vec<bool>, HashMap<BlockId, BlockId>);

fn collect_invariants(
    func: &Func,
    rpo: &[BlockId],
    env_param: Option<ValueId>,
) -> Option<InvariantInfo> {
    let num_vals = func.values.len();
    let mut is_inv = vec![false; num_vals];
    let mut verified_obj = vec![false; num_vals];
    let mut guard_roots = Vec::new();
    let mut skip_inst = vec![false; func.insts.len()];
    let mut simplified_branch = HashMap::new();

    for &bid in rpo {
        for &iid in &func.blocks[bid].insts {
            let inst = &func.insts[iid];
            match &inst.op {
                Op::Const(
                    ConstVal::Heap(_)
                    | ConstVal::Int32(_)
                    | ConstVal::Raw(_)
                    | ConstVal::Undefined
                    | ConstVal::Null
                    | ConstVal::Hole
                    | ConstVal::Bool(_),
                ) => {
                    if let Some(res) = inst.result {
                        is_inv[res.index()] = true;
                        if matches!(inst.op, Op::Const(ConstVal::Heap(_))) {
                            verified_obj[res.index()] = true;
                        }
                    }
                }
                Op::Param(i) if *i == ENV_PARAM_IDX => {
                    if let Some(res) = inst.result {
                        is_inv[res.index()] = true;
                        skip_inst[iid.index()] = true;
                    }
                }
                Op::LoadField(
                    base,
                    FieldKind::Fixed | FieldKind::Context,
                    _,
                    Repr::Tagged | Repr::Int32,
                ) if is_inv[base.index()] => {
                    if !verified_obj[base.index()] && Some(*base) != env_param {
                        return None;
                    }
                    is_inv[inst.result?.index()] = true;
                    skip_inst[iid.index()] = true;
                }
                Op::CmpTaggedIdentity(a, b) | Op::CmpI32(_, a, b)
                    if is_inv[a.index()] && is_inv[b.index()] =>
                {
                    is_inv[inst.result?.index()] = true;
                    skip_inst[iid.index()] = true;
                }
                Op::GuardValidity(_) | Op::GuardProtector(_) => {
                    skip_inst[iid.index()] = true;
                }
                Op::GuardShape(v, _) | Op::GuardObject(v) | Op::GuardFunction(v, _)
                    if is_inv[v.index()] =>
                {
                    verified_obj[v.index()] = true;
                    guard_roots.push(*v);
                    skip_inst[iid.index()] = true;
                }
                Op::GuardNotHole(v) if is_inv[v.index()] => {
                    guard_roots.push(*v);
                    skip_inst[iid.index()] = true;
                }
                _ => {}
            }
        }
        if let Terminator::Branch {
            cond,
            then_target,
            then_args,
            else_target,
            else_args,
        } = &func.blocks[bid].term
            && is_inv[cond.index()]
        {
            if is_pure_deopt_block(func, *else_target) && then_args.is_empty() {
                mark_verified_if_eq_heap(func, *cond, true, &mut verified_obj);
                guard_roots.push(*cond);
                simplified_branch.insert(bid, *then_target);
            } else if is_pure_deopt_block(func, *then_target) && else_args.is_empty() {
                mark_verified_if_eq_heap(func, *cond, false, &mut verified_obj);
                guard_roots.push(*cond);
                simplified_branch.insert(bid, *else_target);
            } else {
                return None;
            }
        }
    }
    Some((guard_roots, skip_inst, simplified_branch))
}

fn compute_logical_i32(
    func: &Func,
    rpo: &[BlockId],
    real_argc: usize,
    simplified_branch: &HashMap<BlockId, BlockId>,
) -> Vec<bool> {
    let num_vals = func.values.len();
    let mut logical_i32 = vec![false; num_vals];
    for &bid in rpo {
        for &iid in &func.blocks[bid].insts {
            let inst = &func.insts[iid];
            let Some(res) = inst.result else {
                continue;
            };
            match &inst.op {
                Op::Param(i) if usize::from(*i) < real_argc => logical_i32[res.index()] = true,
                Op::BoxInt32(_) | Op::CallSelf(_) => logical_i32[res.index()] = true,
                Op::Const(ConstVal::Raw(raw)) if raw.as_i32().is_some() => {
                    logical_i32[res.index()] = true;
                }
                _ => {}
            }
        }
    }
    let mut incoming: Vec<Vec<ValueId>> = vec![Vec::new(); num_vals];
    for &bid in rpo {
        if !simplified_branch.contains_key(&bid) {
            visit_term_edge_args(func, bid, |dst_param, arg| {
                incoming[dst_param.index()].push(arg);
            });
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &bid in rpo {
            for &pv in &func.blocks[bid].params {
                if func.values[pv].repr == Repr::Tagged
                    && !logical_i32[pv.index()]
                    && !incoming[pv.index()].is_empty()
                    && incoming[pv.index()].iter().all(|&a| logical_i32[a.index()])
                {
                    logical_i32[pv.index()] = true;
                    changed = true;
                }
            }
        }
    }
    logical_i32
}

fn validate_body(
    func: &Func,
    rpo: &[BlockId],
    real_argc: usize,
    env_param: Option<ValueId>,
    logical_i32: &[bool],
    skip_inst: &mut [bool],
    simplified_branch: &HashMap<BlockId, BlockId>,
) -> Option<()> {
    let mut needed = vec![false; func.values.len()];
    for &bid in rpo {
        for &pv in &func.blocks[bid].params {
            let repr = func.values[pv].repr;
            if (repr == Repr::Tagged && !logical_i32[pv.index()]) || repr == Repr::Word {
                return None;
            }
        }
        for &iid in &func.blocks[bid].insts {
            if skip_inst[iid.index()] {
                continue;
            }
            validate_body_inst(
                func,
                iid,
                real_argc,
                env_param,
                logical_i32,
                skip_inst,
                &mut needed,
            )?;
        }
        if !simplified_branch.contains_key(&bid) {
            validate_body_term(&func.blocks[bid].term, logical_i32, &mut needed)?;
        }
    }
    for &bid in rpo {
        for &iid in &func.blocks[bid].insts {
            if skip_inst[iid.index()]
                && let Some(res) = func.insts[iid].result
                && needed[res.index()]
            {
                return None;
            }
        }
    }
    Some(())
}

fn validate_body_inst(
    func: &Func,
    iid: crate::index::InstId,
    real_argc: usize,
    env_param: Option<ValueId>,
    logical_i32: &[bool],
    skip_inst: &mut [bool],
    needed: &mut [bool],
) -> Option<()> {
    match &func.insts[iid].op {
        Op::Param(i) if usize::from(*i) < real_argc => {}
        Op::Const(ConstVal::Int32(_) | ConstVal::Bool(_) | ConstVal::Float64(_)) => {}
        Op::Const(ConstVal::Undefined | ConstVal::Heap(_)) => skip_inst[iid.index()] = true,
        Op::Const(ConstVal::Raw(raw)) if raw.as_i32().is_some() => {}
        Op::GuardInt32(v) if logical_i32[v.index()] => skip_inst[iid.index()] = true,
        Op::UnboxInt32(v) if logical_i32[v.index()] => needed[v.index()] = true,
        Op::BoxInt32(v)
        | Op::Int32ToFloat64(v)
        | Op::Uint32ToFloat64(v)
        | Op::TruncateToInt32(v) => needed[v.index()] = true,
        Op::CallSelf(args) => {
            if args.len() < real_argc {
                return None;
            }
            for &a in &args[..real_argc] {
                if !logical_i32[a.index()] {
                    return None;
                }
                needed[a.index()] = true;
            }
            for (off, &a) in args[real_argc..].iter().enumerate() {
                let slot = real_argc + off;
                let ok = is_undef_const(func, a)
                    || (slot == usize::from(ENV_PARAM_IDX) && Some(a) == env_param);
                if !ok {
                    return None;
                }
            }
        }
        Op::AddI32(a, b, _)
        | Op::SubI32(a, b, _)
        | Op::MulI32(a, b, _)
        | Op::DivI32(a, b, _)
        | Op::ModI32(a, b, _)
        | Op::BitOpI32(_, a, b)
        | Op::CmpI32(_, a, b)
        | Op::AddF64(a, b)
        | Op::SubF64(a, b)
        | Op::MulF64(a, b)
        | Op::DivF64(a, b)
        | Op::CmpF64(_, a, b) => {
            needed[a.index()] = true;
            needed[b.index()] = true;
        }
        Op::Intrinsic(iop) => match *iop {
            IntrinsicOp::MathAbsF64(v)
            | IntrinsicOp::MathSqrtF64(v)
            | IntrinsicOp::MathFloorF64(v)
            | IntrinsicOp::MathCeilF64(v)
            | IntrinsicOp::MathTruncF64(v)
            | IntrinsicOp::MathClz32I32(v) => needed[v.index()] = true,
            IntrinsicOp::MathImulI32(a, b) => {
                needed[a.index()] = true;
                needed[b.index()] = true;
            }
            _ => return None,
        },
        _ => return None,
    }
    Some(())
}

fn validate_body_term(term: &Terminator, logical_i32: &[bool], needed: &mut [bool]) -> Option<()> {
    match term {
        Terminator::Jump { args, .. } => {
            for &a in args {
                needed[a.index()] = true;
            }
        }
        Terminator::Branch {
            cond,
            then_args,
            else_args,
            ..
        } => {
            needed[cond.index()] = true;
            for &a in then_args.iter().chain(else_args) {
                needed[a.index()] = true;
            }
        }
        Terminator::Switch {
            discr,
            cases,
            default_args,
            ..
        } => {
            needed[discr.index()] = true;
            for (_, _, args) in cases {
                for &a in args {
                    needed[a.index()] = true;
                }
            }
            for &a in default_args {
                needed[a.index()] = true;
            }
        }
        Terminator::Return(val) => {
            if !logical_i32[val.index()] {
                return None;
            }
            needed[val.index()] = true;
        }
        Terminator::Deopt { .. } => {}
    }
    Some(())
}

fn find_entry_fs(func: &Func, rpo: &[BlockId], real_argc: usize) -> Option<FsId> {
    let is_valid_entry_fs = |fs_id: FsId| -> bool {
        let Some(fs) = func.frame_states.get(fs_id) else {
            return false;
        };
        if fs.outer.is_some() || fs.after_call.is_some() {
            return false;
        }
        let mut has_mat = false;
        fs.visit_values(|fv| {
            if matches!(fv, FsValue::Materialize(_)) {
                has_mat = true;
            }
        });
        if has_mat {
            return false;
        }
        let Ok(live) = collect_live_values(func, fs_id) else {
            return false;
        };
        live.into_iter().all(|vid| match func.values[vid].def {
            Def::Inst(iid) => match &func.insts[iid].op {
                Op::Param(i) => usize::from(*i) < real_argc || *i == ENV_PARAM_IDX,
                Op::Const(_) => true,
                _ => false,
            },
            Def::Param(_, _) => false,
        })
    };

    // Walk the pure entry chain (`bb0 -> bb1 -> ...` via arg-less `Jump` with only pure
    // non-branching `Param`/`Const` instructions) to reach the first guard's `FrameState`.
    let mut cur = func.entry;
    let mut visited = 0usize;
    while visited < rpo.len() {
        visited += 1;
        for &iid in &func.blocks[cur].insts {
            if let Some(fs_id) = func.insts[iid].fs
                && is_valid_entry_fs(fs_id)
            {
                return Some(fs_id);
            }
            let eff = func.insts[iid].op.effects();
            if !eff.writes.is_empty() || eff.can_gc || eff.can_throw || eff.can_deopt {
                break;
            }
        }
        if let Terminator::Deopt { fs, .. } = func.blocks[cur].term
            && is_valid_entry_fs(fs)
        {
            return Some(fs);
        }
        match &func.blocks[cur].term {
            Terminator::Jump { target, args } if args.is_empty() => {
                cur = *target;
            }
            _ => break,
        }
    }
    for &bid in rpo {
        for &iid in &func.blocks[bid].insts {
            if let Some(fs_id) = func.insts[iid].fs
                && func.frame_states[fs_id].bytecode_offset == 0
                && is_valid_entry_fs(fs_id)
            {
                return Some(fs_id);
            }
        }
    }
    None
}

fn is_pure_deopt_block(func: &Func, bid: BlockId) -> bool {
    func.blocks[bid].insts.is_empty() && matches!(func.blocks[bid].term, Terminator::Deopt { .. })
}

fn is_undef_const(func: &Func, vid: ValueId) -> bool {
    matches!(
        func.values[vid].def,
        Def::Inst(iid) if matches!(func.insts[iid].op, Op::Const(ConstVal::Undefined))
    )
}

fn mark_verified_if_eq_heap(
    func: &Func,
    cond: ValueId,
    expect_true: bool,
    verified_obj: &mut [bool],
) {
    if !expect_true {
        return;
    }
    if let Def::Inst(iid) = func.values[cond].def
        && let Op::CmpTaggedIdentity(a, b) = func.insts[iid].op
    {
        if verified_obj[b.index()] {
            verified_obj[a.index()] = true;
        }
        if verified_obj[a.index()] {
            verified_obj[b.index()] = true;
        }
    }
}

fn visit_term_edge_args(func: &Func, bid: BlockId, mut f: impl FnMut(ValueId, ValueId)) {
    let mut pair = |target: BlockId, args: &[ValueId]| {
        for (&pv, &av) in func.blocks[target].params.iter().zip(args) {
            f(pv, av);
        }
    };
    match &func.blocks[bid].term {
        Terminator::Jump { target, args } => pair(*target, args),
        Terminator::Branch {
            then_target,
            then_args,
            else_target,
            else_args,
            ..
        } => {
            pair(*then_target, then_args);
            pair(*else_target, else_args);
        }
        Terminator::Switch {
            cases,
            default_target,
            default_args,
            ..
        } => {
            for (_, t, args) in cases {
                pair(*t, args);
            }
            pair(*default_target, default_args);
        }
        Terminator::Return(_) | Terminator::Deopt { .. } => {}
    }
}

fn fast_sig(real_argc: usize, ptr_ty: Type) -> Signature {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(ptr_ty));
    sig.params.push(AbiParam::new(I32));
    for _ in 0..real_argc {
        sig.params.push(AbiParam::new(I32));
    }
    sig.returns.push(AbiParam::new(I64));
    sig
}

fn import_fast_self_ref(clif: &mut Function, real_argc: usize, ptr_ty: Type) -> FuncRef {
    let sig_ref = clif.import_signature(fast_sig(real_argc, ptr_ty));
    let uref = clif.declare_imported_user_function(UserExternalName::new(0, 0));
    clif.import_function(ExtFuncData {
        name: ExternalName::User(uref),
        signature: sig_ref,
        colocated: true,
        patchable: false,
    })
}

fn emit_inner_requests_poll(
    b: &mut FunctionBuilder<'_>,
    jcx: Value,
    ptr_ty: Type,
    poll_sig: SigRef,
    exc_bb: Block,
) {
    let req_ptr = b.ins().load(
        ptr_ty,
        MemFlagsData::trusted(),
        jcx,
        jcx_offset(jit_context_offsets::REQUESTS_FLAGS_PTR),
    );
    let flag = b.ins().atomic_load(I8, MemFlagsData::trusted(), req_ptr);
    let (cold_bb, cont_bb) = (b.create_block(), b.create_block());
    b.set_cold_block(cold_bb);
    let nz = b.ins().icmp_imm_s(IntCC::NotEqual, flag, 0);
    b.ins().brif(nz, cold_bb, &[], cont_bb, &[]);

    b.switch_to_block(cold_bb);
    let table = b.ins().load(
        ptr_ty,
        MemFlagsData::trusted(),
        jcx,
        jcx_offset(jit_context_offsets::RUNTIME_TABLE),
    );
    let load_fn_bb = b.create_block();
    b.set_cold_block(load_fn_bb);
    let has_table = b.ins().icmp_imm_s(IntCC::NotEqual, table, 0);
    b.ins().brif(has_table, load_fn_bb, &[], cont_bb, &[]);

    b.switch_to_block(load_fn_bb);
    let fn_ptr = b.ins().load(
        ptr_ty,
        MemFlagsData::trusted(),
        table,
        jcx_offset(RuntimeFn::TieringCheck.table_byte_offset()),
    );
    let call_bb = b.create_block();
    b.set_cold_block(call_bb);
    let has_fn = b.ins().icmp_imm_s(IntCC::NotEqual, fn_ptr, 0);
    b.ins().brif(has_fn, call_bb, &[], cont_bb, &[]);

    b.switch_to_block(call_bb);
    let call = b.ins().call_indirect(poll_sig, fn_ptr, &[jcx]);
    let interrupted = b.inst_results(call)[0];
    let is_exc = b.ins().icmp_imm_s(IntCC::NotEqual, interrupted, 0);
    b.ins().brif(is_exc, exc_bb, &[], cont_bb, &[]);

    b.switch_to_block(cont_bb);
}

fn build_inner_clif(
    func: &Func,
    plan: &FastSelfPlan,
    isa: &dyn TargetIsa,
) -> Result<Function, LowerError> {
    let ptr_ty = isa.pointer_type();
    let mut clif =
        Function::with_name_signature(UserFuncName::default(), fast_sig(plan.real_argc, ptr_ty));
    let self_ref = import_fast_self_ref(&mut clif, plan.real_argc, ptr_ty);
    let mut poll_sig_data = Signature::new(CallConv::triple_default(isa.triple()));
    poll_sig_data.params.push(AbiParam::new(ptr_ty));
    poll_sig_data.returns.push(AbiParam::new(I64));
    let mut build_with = |bctx: &mut FunctionBuilderContext| -> Result<(), LowerError> {
        let mut b = FunctionBuilder::new(&mut clif, bctx);
        let poll_sig = b.import_signature(poll_sig_data.clone());
        let prologue = b.create_block();
        b.append_block_params_for_function_params(prologue);
        b.switch_to_block(prologue);
        let p = b.block_params(prologue).to_vec();
        let jcx = p[0];
        let rem_depth = p[1];
        let arg_vals = p[2..].to_vec();

        let deopt_bb = b.create_block();
        b.set_cold_block(deopt_bb);
        let exc_bb = b.create_block();
        b.set_cold_block(exc_bb);

        let mut blocks: Vec<Option<Block>> = vec![None; func.blocks.len()];
        let mut values: Vec<Option<Value>> = vec![None; func.values.len()];

        let mut rpo_pos = vec![usize::MAX; func.blocks.len()];
        for (pos, &bid) in plan.rpo.iter().enumerate() {
            rpo_pos[bid.index()] = pos;
        }
        let mut is_loop_header = vec![false; func.blocks.len()];
        for (pos, &bid) in plan.rpo.iter().enumerate() {
            let mut mark = |target: BlockId| {
                if rpo_pos[target.index()] <= pos {
                    is_loop_header[target.index()] = true;
                }
            };
            if let Some(&target) = plan.simplified_branch.get(&bid) {
                mark(target);
                continue;
            }
            match &func.blocks[bid].term {
                Terminator::Jump { target, .. } => mark(*target),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } => {
                    mark(*then_target);
                    mark(*else_target);
                }
                Terminator::Switch {
                    cases,
                    default_target,
                    ..
                } => {
                    for (_, target, _) in cases {
                        mark(*target);
                    }
                    mark(*default_target);
                }
                Terminator::Return(_) | Terminator::Deopt { .. } => {}
            }
        }

        for &bid in &plan.rpo {
            let bb = b.create_block();
            blocks[bid.index()] = Some(bb);
            for &pv in &func.blocks[bid].params {
                let ty = if plan.logical_i32[pv.index()] {
                    I32
                } else {
                    repr_to_clif(func.values[pv].repr, ptr_ty)
                };
                values[pv.index()] = Some(b.append_block_param(bb, ty));
            }
        }
        let entry_bb = blocks[func.entry.index()]
            .ok_or_else(|| LowerError::Cranelift("missing fast_self entry block".to_owned()))?;
        b.ins().jump(entry_bb, &[]);

        for &bid in &plan.rpo {
            let bb = blocks[bid.index()]
                .ok_or_else(|| LowerError::Cranelift("missing fast_self block".to_owned()))?;
            b.switch_to_block(bb);
            if is_loop_header[bid.index()] {
                emit_inner_requests_poll(&mut b, jcx, ptr_ty, poll_sig, exc_bb);
            }
            for &iid in &func.blocks[bid].insts {
                if plan.skip_inst[iid.index()] {
                    continue;
                }
                let inst = &func.insts[iid];
                let out = lower_inner_op(
                    &mut b, &inst.op, &values, &arg_vals, jcx, ptr_ty, poll_sig, rem_depth,
                    self_ref, deopt_bb, exc_bb,
                )?;
                if let (Some(vid), Some(cv)) = (inst.result, out) {
                    values[vid.index()] = Some(cv);
                }
            }
            if let Some(&target) = plan.simplified_branch.get(&bid) {
                let dst = blocks[target.index()]
                    .ok_or_else(|| LowerError::Cranelift("missing branch target".to_owned()))?;
                b.ins().jump(dst, &[]);
                continue;
            }
            lower_inner_term(&mut b, &func.blocks[bid].term, &blocks, &values, deopt_bb)?;
        }

        b.switch_to_block(deopt_bb);
        let sentinel = b.ins().iconst(I64, DEOPT_SENTINEL);
        b.ins().return_(&[sentinel]);
        b.switch_to_block(exc_bb);
        let exc_sentinel = b.ins().iconst(I64, EXC_SENTINEL);
        b.ins().return_(&[exc_sentinel]);
        b.seal_all_blocks();
        b.finalize(isa.frontend_config());
        Ok(())
    };
    BUILDER_CTX_CACHE.with(|cell| {
        if let Ok(mut bctx) = cell.try_borrow_mut() {
            build_with(&mut bctx)
        } else {
            let mut fallback = FunctionBuilderContext::new();
            build_with(&mut fallback)
        }
    })?;
    Ok(clif)
}

fn inner_val(values: &[Option<Value>], vid: ValueId) -> Result<Value, LowerError> {
    values
        .get(vid.index())
        .copied()
        .flatten()
        .ok_or_else(|| LowerError::Cranelift(format!("undefined fast_self value {vid}")))
}

#[allow(clippy::too_many_arguments)]
fn lower_inner_op(
    b: &mut FunctionBuilder<'_>,
    op: &Op,
    values: &[Option<Value>],
    arg_vals: &[Value],
    jcx: Value,
    ptr_ty: Type,
    poll_sig: SigRef,
    rem_depth: Value,
    self_ref: FuncRef,
    deopt_bb: Block,
    exc_bb: Block,
) -> Result<Option<Value>, LowerError> {
    let val = match op {
        Op::Param(i) => arg_vals[usize::from(*i)],
        Op::Const(ConstVal::Int32(n)) => b.ins().iconst(I32, i64::from(*n)),
        Op::Const(ConstVal::Bool(v)) => b.ins().iconst(I8, i64::from(*v)),
        Op::Const(ConstVal::Float64(bits)) => b.ins().f64const(Ieee64::with_bits(*bits)),
        Op::Const(ConstVal::Raw(raw)) => {
            let n = raw.as_i32().ok_or_else(|| {
                LowerError::Cranelift("non-i32 raw const in fast_self".to_owned())
            })?;
            b.ins().iconst(I32, i64::from(n))
        }
        Op::UnboxInt32(v) | Op::BoxInt32(v) => inner_val(values, *v)?,
        Op::Int32ToFloat64(v) => b.ins().fcvt_from_sint(F64, inner_val(values, *v)?),
        Op::Uint32ToFloat64(v) => b.ins().fcvt_from_uint(F64, inner_val(values, *v)?),
        Op::TruncateToInt32(v) => lower_inner_trunc_i32(b, inner_val(values, *v)?),
        Op::AddI32(x, y, ov) => lower_inner_i32_bin(b, 0, *x, *y, *ov, values, deopt_bb)?,
        Op::SubI32(x, y, ov) => lower_inner_i32_bin(b, 1, *x, *y, *ov, values, deopt_bb)?,
        Op::MulI32(x, y, ov) => lower_inner_i32_bin(b, 2, *x, *y, *ov, values, deopt_bb)?,
        Op::DivI32(x, y, ov) => lower_inner_divmod(b, false, *x, *y, *ov, values, deopt_bb)?,
        Op::ModI32(x, y, ov) => lower_inner_divmod(b, true, *x, *y, *ov, values, deopt_bb)?,
        Op::BitOpI32(kind, x, y) => {
            lower_inner_bit_op(b, *kind, inner_val(values, *x)?, inner_val(values, *y)?)
        }
        Op::AddF64(x, y) => b.ins().fadd(inner_val(values, *x)?, inner_val(values, *y)?),
        Op::SubF64(x, y) => b.ins().fsub(inner_val(values, *x)?, inner_val(values, *y)?),
        Op::MulF64(x, y) => b.ins().fmul(inner_val(values, *x)?, inner_val(values, *y)?),
        Op::DivF64(x, y) => b.ins().fdiv(inner_val(values, *x)?, inner_val(values, *y)?),
        Op::CmpI32(cc, x, y) => {
            lower_inner_cmp_i32(b, *cc, inner_val(values, *x)?, inner_val(values, *y)?)
        }
        Op::CmpF64(cc, x, y) => {
            lower_inner_cmp_f64(b, *cc, inner_val(values, *x)?, inner_val(values, *y)?)
        }
        Op::Intrinsic(iop) => lower_inner_intrinsic(b, *iop, values)?,
        Op::CallSelf(args) => lower_inner_call_self(
            b,
            args,
            values,
            arg_vals.len(),
            jcx,
            ptr_ty,
            poll_sig,
            rem_depth,
            self_ref,
            deopt_bb,
            exc_bb,
        )?,
        _ => return Err(LowerError::UnsupportedOp("fast_self op")),
    };
    Ok(Some(val))
}

fn lower_inner_trunc_i32(b: &mut FunctionBuilder<'_>, f: Value) -> Value {
    let (mag, inf) = (b.ins().fabs(f), b.ins().f64const(f64::INFINITY));
    let is_finite = b.ins().fcmp(FloatCC::LessThan, mag, inf);
    let wide = b.ins().fcvt_to_sint_sat(I64, f);
    let (low, zero) = (b.ins().ireduce(I32, wide), b.ins().iconst(I32, 0));
    b.ins().select(is_finite, low, zero)
}

fn lower_inner_bit_op(b: &mut FunctionBuilder<'_>, kind: BitOp, x: Value, y: Value) -> Value {
    match kind {
        BitOp::And => b.ins().band(x, y),
        BitOp::Or => b.ins().bor(x, y),
        BitOp::Xor => b.ins().bxor(x, y),
        BitOp::Shl | BitOp::Shr | BitOp::Ushr => {
            let amt = b.ins().band_imm_s(y, 31);
            match kind {
                BitOp::Shl => b.ins().ishl(x, amt),
                BitOp::Shr => b.ins().sshr(x, amt),
                BitOp::Ushr => b.ins().ushr(x, amt),
                _ => unreachable!(),
            }
        }
    }
}

fn lower_inner_cmp_i32(b: &mut FunctionBuilder<'_>, cc: IntCmp, x: Value, y: Value) -> Value {
    let icc = match cc {
        IntCmp::Eq => IntCC::Equal,
        IntCmp::Ne => IntCC::NotEqual,
        IntCmp::Lt => IntCC::SignedLessThan,
        IntCmp::Le => IntCC::SignedLessThanOrEqual,
        IntCmp::Gt => IntCC::SignedGreaterThan,
        IntCmp::Ge => IntCC::SignedGreaterThanOrEqual,
        IntCmp::Ult => IntCC::UnsignedLessThan,
        IntCmp::Ule => IntCC::UnsignedLessThanOrEqual,
        IntCmp::Ugt => IntCC::UnsignedGreaterThan,
        IntCmp::Uge => IntCC::UnsignedGreaterThanOrEqual,
    };
    b.ins().icmp(icc, x, y)
}

fn lower_inner_cmp_f64(b: &mut FunctionBuilder<'_>, cc: FloatCmp, x: Value, y: Value) -> Value {
    let fcc = match cc {
        FloatCmp::Eq => FloatCC::Equal,
        FloatCmp::Ne => FloatCC::NotEqual,
        FloatCmp::Lt => FloatCC::LessThan,
        FloatCmp::Le => FloatCC::LessThanOrEqual,
        FloatCmp::Gt => FloatCC::GreaterThan,
        FloatCmp::Ge => FloatCC::GreaterThanOrEqual,
    };
    b.ins().fcmp(fcc, x, y)
}

fn lower_inner_intrinsic(
    b: &mut FunctionBuilder<'_>,
    iop: IntrinsicOp,
    values: &[Option<Value>],
) -> Result<Value, LowerError> {
    Ok(match iop {
        IntrinsicOp::MathAbsF64(v) => b.ins().fabs(inner_val(values, v)?),
        IntrinsicOp::MathSqrtF64(v) => b.ins().sqrt(inner_val(values, v)?),
        IntrinsicOp::MathFloorF64(v) => b.ins().floor(inner_val(values, v)?),
        IntrinsicOp::MathCeilF64(v) => b.ins().ceil(inner_val(values, v)?),
        IntrinsicOp::MathTruncF64(v) => b.ins().trunc(inner_val(values, v)?),
        IntrinsicOp::MathImulI32(x, y) => {
            b.ins().imul(inner_val(values, x)?, inner_val(values, y)?)
        }
        IntrinsicOp::MathClz32I32(v) => b.ins().clz(inner_val(values, v)?),
        _ => return Err(LowerError::UnsupportedOp("fast_self intrinsic")),
    })
}

#[allow(clippy::too_many_arguments)]
fn lower_inner_call_self(
    b: &mut FunctionBuilder<'_>,
    args: &[ValueId],
    values: &[Option<Value>],
    real_argc: usize,
    jcx: Value,
    ptr_ty: Type,
    poll_sig: SigRef,
    rem_depth: Value,
    self_ref: FuncRef,
    deopt_bb: Block,
    exc_bb: Block,
) -> Result<Value, LowerError> {
    emit_inner_requests_poll(b, jcx, ptr_ty, poll_sig, exc_bb);
    let has_depth = b.ins().icmp_imm_s(IntCC::NotEqual, rem_depth, 0);
    let call_bb = b.create_block();
    b.ins().brif(has_depth, call_bb, &[], deopt_bb, &[]);
    b.switch_to_block(call_bb);

    let next_rem = b.ins().iadd_imm_s(rem_depth, -1);
    let mut call_args = Vec::with_capacity(real_argc + 2);
    call_args.push(jcx);
    call_args.push(next_rem);
    for &a in &args[..real_argc] {
        call_args.push(inner_val(values, a)?);
    }
    let call = b.ins().call(self_ref, &call_args);
    let packed = b.inst_results(call)[0];
    let hi = b.ins().ushr_imm_s(packed, 32);
    let ok = b.ins().icmp_imm_s(IntCC::Equal, hi, 0);
    let ok_bb = b.create_block();
    let non_ok_bb = b.create_block();
    b.set_cold_block(non_ok_bb);
    b.ins().brif(ok, ok_bb, &[], non_ok_bb, &[]);

    b.switch_to_block(non_ok_bb);
    let is_exc = b.ins().icmp_imm_s(IntCC::Equal, hi, 2);
    b.ins().brif(is_exc, exc_bb, &[], deopt_bb, &[]);

    b.switch_to_block(ok_bb);
    Ok(b.ins().ireduce(I32, packed))
}

fn lower_inner_i32_bin(
    b: &mut FunctionBuilder<'_>,
    kind: u8,
    x: ValueId,
    y: ValueId,
    ov: OnOverflow,
    values: &[Option<Value>],
    deopt_bb: Block,
) -> Result<Value, LowerError> {
    let (xv, yv) = (inner_val(values, x)?, inner_val(values, y)?);
    match ov {
        OnOverflow::Wrap | OnOverflow::NoOverflow => Ok(match kind {
            0 => b.ins().iadd(xv, yv),
            1 => b.ins().isub(xv, yv),
            _ => b.ins().imul(xv, yv),
        }),
        OnOverflow::Deopt => {
            let (x64, y64) = (b.ins().sextend(I64, xv), b.ins().sextend(I64, yv));
            let res64 = match kind {
                0 => b.ins().iadd(x64, y64),
                1 => b.ins().isub(x64, y64),
                _ => b.ins().imul(x64, y64),
            };
            let res32 = b.ins().ireduce(I32, res64);
            let back64 = b.ins().sextend(I64, res32);
            let mut ok = b.ins().icmp(IntCC::Equal, res64, back64);
            if kind == 2 {
                let is_zero = b.ins().icmp_imm_s(IntCC::Equal, res32, 0);
                let or_xy = b.ins().bor(xv, yv);
                let has_neg = b.ins().icmp_imm_s(IntCC::SignedLessThan, or_xy, 0);
                let neg_zero = b.ins().band(is_zero, has_neg);
                let not_nz = b.ins().icmp_imm_s(IntCC::Equal, neg_zero, 0);
                ok = b.ins().band(ok, not_nz);
            }
            let cont_bb = b.create_block();
            b.ins().brif(ok, cont_bb, &[], deopt_bb, &[]);
            b.switch_to_block(cont_bb);
            Ok(res32)
        }
    }
}

fn lower_inner_divmod(
    b: &mut FunctionBuilder<'_>,
    is_rem: bool,
    x: ValueId,
    y: ValueId,
    ov: OnOverflow,
    values: &[Option<Value>],
    deopt_bb: Block,
) -> Result<Value, LowerError> {
    let (xv, yv) = (inner_val(values, x)?, inner_val(values, y)?);
    let y_zero = b.ins().icmp_imm_s(IntCC::Equal, yv, 0);
    let x_min = b.ins().icmp_imm_s(IntCC::Equal, xv, i64::from(i32::MIN));
    let y_neg1 = b.ins().icmp_imm_s(IntCC::Equal, yv, -1);
    let min_neg1 = b.ins().band(x_min, y_neg1);
    let bad = b.ins().bor(y_zero, min_neg1);
    match ov {
        OnOverflow::Deopt => {
            let safe = b.ins().icmp_imm_s(IntCC::Equal, bad, 0);
            let cont_bb = b.create_block();
            b.ins().brif(safe, cont_bb, &[], deopt_bb, &[]);
            b.switch_to_block(cont_bb);
            Ok(if is_rem {
                b.ins().srem(xv, yv)
            } else {
                b.ins().sdiv(xv, yv)
            })
        }
        OnOverflow::Wrap | OnOverflow::NoOverflow => {
            let (div_bb, trap_bb, done_bb) = (b.create_block(), b.create_block(), b.create_block());
            b.set_cold_block(trap_bb);
            b.append_block_param(done_bb, I32);
            b.ins().brif(bad, trap_bb, &[], div_bb, &[]);

            b.switch_to_block(div_bb);
            let res = if is_rem {
                b.ins().srem(xv, yv)
            } else {
                b.ins().sdiv(xv, yv)
            };
            b.ins().jump(done_bb, &[BlockArg::Value(res)]);

            b.switch_to_block(trap_bb);
            let zero = b.ins().iconst(I32, 0);
            let fb = if is_rem {
                zero
            } else {
                let min_v = b.ins().iconst(I32, i64::from(i32::MIN));
                b.ins().select(min_neg1, min_v, zero)
            };
            b.ins().jump(done_bb, &[BlockArg::Value(fb)]);
            b.switch_to_block(done_bb);
            Ok(b.block_params(done_bb)[0])
        }
    }
}

fn lower_inner_term(
    b: &mut FunctionBuilder<'_>,
    term: &Terminator,
    blocks: &[Option<Block>],
    values: &[Option<Value>],
    deopt_bb: Block,
) -> Result<(), LowerError> {
    let get_bb = |bid: BlockId| {
        blocks[bid.index()]
            .ok_or_else(|| LowerError::Cranelift(format!("undefined fast_self block {bid}")))
    };
    let get_args = |args: &[ValueId]| -> Result<Vec<BlockArg>, LowerError> {
        args.iter()
            .map(|&v| inner_val(values, v).map(BlockArg::Value))
            .collect()
    };
    match term {
        Terminator::Jump { target, args } => {
            let (dst, a) = (get_bb(*target)?, get_args(args)?);
            b.ins().jump(dst, &a);
        }
        Terminator::Branch {
            cond,
            then_target,
            then_args,
            else_target,
            else_args,
        } => {
            let c = inner_val(values, *cond)?;
            let (tb, eb) = (get_bb(*then_target)?, get_bb(*else_target)?);
            let (ta, ea) = (get_args(then_args)?, get_args(else_args)?);
            b.ins().brif(c, tb, &ta, eb, &ea);
        }
        Terminator::Switch {
            discr,
            cases,
            default_target,
            default_args,
        } => {
            let d = inner_val(values, *discr)?;
            let (def_bb, def_args) = (get_bb(*default_target)?, get_args(default_args)?);
            if cases.is_empty() {
                b.ins().jump(def_bb, &def_args);
            } else {
                for (idx, (val, target, args)) in cases.iter().enumerate() {
                    let cmp = b.ins().icmp_imm_s(IntCC::Equal, d, i64::from(*val));
                    let (tb, ta) = (get_bb(*target)?, get_args(args)?);
                    if idx + 1 == cases.len() {
                        b.ins().brif(cmp, tb, &ta, def_bb, &def_args);
                    } else {
                        let next_bb = b.create_block();
                        b.ins().brif(cmp, tb, &ta, next_bb, &[]);
                        b.switch_to_block(next_bb);
                    }
                }
            }
        }
        Terminator::Return(val) => {
            let i32_res = inner_val(values, *val)?;
            let packed = b.ins().uextend(I64, i32_res);
            b.ins().return_(&[packed]);
        }
        Terminator::Deopt { .. } => {
            b.ins().jump(deopt_bb, &[]);
        }
    }
    Ok(())
}

fn collect_wrapper_needed_vals(
    func: &Func,
    plan: &FastSelfPlan,
) -> Result<HashSet<ValueId>, LowerError> {
    let mut needed: HashSet<ValueId> = collect_live_values(func, plan.entry_fs)?
        .into_iter()
        .collect();
    needed.extend(plan.guard_roots.iter().copied());
    let mut stack: Vec<ValueId> = needed.iter().copied().collect();
    while let Some(vid) = stack.pop() {
        if let Def::Inst(iid) = func.values[vid].def {
            match func.insts[iid].op {
                Op::LoadField(base, _, _, _) if needed.insert(base) => stack.push(base),
                Op::CmpTaggedIdentity(a, b) | Op::CmpI32(_, a, b) => {
                    if needed.insert(a) {
                        stack.push(a);
                    }
                    if needed.insert(b) {
                        stack.push(b);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(needed)
}

fn build_wrapper_clif(
    func: &Func,
    plan: &FastSelfPlan,
    isa: &dyn TargetIsa,
) -> Result<(Function, LowerMeta), LowerError> {
    let (call_conv, ptr_ty) = (CallConv::triple_default(isa.triple()), isa.pointer_type());
    let mut sig = Signature::new(call_conv);
    sig.params.extend([AbiParam::new(ptr_ty); 3]);
    sig.returns.push(AbiParam::new(I32));

    let mut clif = Function::with_name_signature(UserFuncName::default(), sig);
    let inner_ref = import_fast_self_ref(&mut clif, plan.real_argc, ptr_ty);
    let needed_vals = collect_wrapper_needed_vals(func, plan)?;

    let mut build_with = |bctx: &mut FunctionBuilderContext| -> Result<LowerMeta, LowerError> {
        let mut builder = FunctionBuilder::new(&mut clif, bctx);
        let prologue = builder.create_block();
        builder.append_block_params_for_function_params(prologue);
        builder.switch_to_block(prologue);
        let p = builder.block_params(prologue);
        let (jcx, args_ptr, out_ret) = (p[0], p[1], p[2]);

        let mut lowerer = Lowerer {
            func,
            b: builder,
            call_conv,
            ptr_ty,
            jcx,
            args_ptr,
            out_ret,
            cached_req_ptr: None,
            mode: super::EntryMode::Standard,
            inline_immix_wb: false,
            blocks: vec![None; func.blocks.len()],
            values: vec![None; func.values.len()],
            const_map: HashMap::new(),
            deopt_dedup: HashMap::new(),
            pending_deopts: Vec::new(),
            exception_block: None,
            sigs: SigCache::default(),
            meta: LowerMeta::default(),
        };

        for &bid in &plan.rpo {
            for &iid in &func.blocks[bid].insts {
                if let Some(res) = func.insts[iid].result
                    && needed_vals.contains(&res)
                    && matches!(func.insts[iid].op, Op::Param(_) | Op::Const(_))
                {
                    lowerer.lower_inst(iid, &[])?;
                }
            }
        }

        let i32_args = emit_wrapper_arg_guards(&mut lowerer, plan)?;
        if let Some(env_vid) = plan.env_param
            && needed_vals.contains(&env_vid)
        {
            lowerer.lower_guard_tag(env_vid, boa_jit_abi::OBJECT_TAG, plan.entry_fs)?;
        }
        emit_wrapper_invariants(&mut lowerer, func, plan, &needed_vals)?;
        emit_wrapper_call_and_return(&mut lowerer, plan, inner_ref, &i32_args)?;

        lowerer.emit_pending_deopts()?;
        if let Some(bb) = lowerer.exception_block {
            lowerer.b.switch_to_block(bb);
            lowerer.ret_status(Status::Exception);
        }
        lowerer.b.seal_all_blocks();
        lowerer.b.finalize(isa.frontend_config());
        Ok(lowerer.meta)
    };
    let meta = BUILDER_CTX_CACHE.with(|cell| {
        if let Ok(mut bctx) = cell.try_borrow_mut() {
            build_with(&mut bctx)
        } else {
            let mut fallback = FunctionBuilderContext::new();
            build_with(&mut fallback)
        }
    })?;
    Ok((clif, meta))
}

fn emit_wrapper_arg_guards(
    lowerer: &mut Lowerer<'_, '_>,
    plan: &FastSelfPlan,
) -> Result<Vec<Value>, LowerError> {
    let mut i32_args = Vec::with_capacity(plan.real_argc);
    for arg_idx in 0..plan.real_argc {
        let off = i32::try_from(arg_idx * 8)
            .map_err(|_| LowerError::Cranelift("arg offset overflow".to_owned()))?;
        let raw = lowerer.load_t(I64, lowerer.args_ptr, off);
        let mask = lowerer.iconst64(boa_jit_abi::TAG_MASK);
        let exp = lowerer.iconst64(INT32_TAG);
        let tag = lowerer.b.ins().band(raw, mask);
        let ok = lowerer.b.ins().icmp(IntCC::Equal, tag, exp);
        lowerer.emit_guard_check(ok, plan.entry_fs, DeoptReason::TypeMismatch)?;
        i32_args.push(lowerer.b.ins().ireduce(I32, raw));
    }
    Ok(i32_args)
}

fn emit_wrapper_call_and_return(
    lowerer: &mut Lowerer<'_, '_>,
    plan: &FastSelfPlan,
    inner_ref: FuncRef,
    i32_args: &[Value],
) -> Result<(), LowerError> {
    let depth_off = jcx_offset(jit_context_offsets::SELF_DEPTH);
    let depth = lowerer.load_t(I32, lowerer.jcx, depth_off);
    let max_depth = i64::from(MAX_T2_SELF_RECURSION);
    let depth_ok = lowerer
        .b
        .ins()
        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, depth, max_depth);
    lowerer.emit_guard_check(depth_ok, plan.entry_fs, DeoptReason::GuardFail)?;
    let max_v = lowerer.b.ins().iconst(I32, max_depth);
    let rem = lowerer.b.ins().isub(max_v, depth);

    let mut call_args = Vec::with_capacity(plan.real_argc + 2);
    call_args.push(lowerer.jcx);
    call_args.push(rem);
    call_args.extend_from_slice(i32_args);
    let call = lowerer.b.ins().call(inner_ref, &call_args);
    let packed = lowerer.b.inst_results(call)[0];
    let hi = lowerer.b.ins().ushr_imm_s(packed, 32);
    let ok = lowerer.b.ins().icmp_imm_s(IntCC::Equal, hi, 0);
    let ok_bb = lowerer.b.create_block();
    let non_ok_bb = lowerer.cold_block();
    lowerer.b.ins().brif(ok, ok_bb, &[], non_ok_bb, &[]);

    lowerer.b.switch_to_block(non_ok_bb);
    let is_exc = lowerer.b.ins().icmp_imm_s(IntCC::Equal, hi, 2);
    let exc_bb = lowerer.exception_exit_block();
    let deopt_bb = lowerer.register_deopt(plan.entry_fs, DeoptReason::GuardFail)?;
    lowerer.b.ins().brif(is_exc, exc_bb, &[], deopt_bb, &[]);

    lowerer.b.switch_to_block(ok_bb);

    let res32 = lowerer.b.ins().ireduce(I32, packed);
    let wide = lowerer.b.ins().uextend(I64, res32);
    let tag = lowerer.iconst64(INT32_TAG);
    let boxed = lowerer.b.ins().bor(wide, tag);
    lowerer.store_t(boxed, lowerer.out_ret, 0);
    lowerer.ret_status(Status::Ok);
    Ok(())
}

fn emit_wrapper_invariants(
    lowerer: &mut Lowerer<'_, '_>,
    func: &Func,
    plan: &FastSelfPlan,
    needed_vals: &HashSet<ValueId>,
) -> Result<(), LowerError> {
    let mut emitted_validity: HashSet<HeapRef> = HashSet::new();
    let mut emitted_protector: HashSet<ProtectorId> = HashSet::new();
    let mut emitted_shape: HashSet<(ValueId, HeapRef)> = HashSet::new();
    let mut emitted_fn: HashSet<(ValueId, HeapRef)> = HashSet::new();
    let fs = plan.entry_fs;

    for &bid in &plan.rpo {
        for &iid in &func.blocks[bid].insts {
            if !plan.skip_inst[iid.index()] {
                continue;
            }
            let inst = &func.insts[iid];
            match &inst.op {
                Op::LoadField(_, _, _, _) | Op::CmpTaggedIdentity(_, _) | Op::CmpI32(_, _, _) => {
                    if let Some(res) = inst.result
                        && needed_vals.contains(&res)
                        && lowerer.values[res.index()].is_none()
                    {
                        lowerer.lower_inst(iid, &[])?;
                    }
                }
                Op::GuardValidity(h) if emitted_validity.insert(*h) => {
                    lowerer.lower_guard_validity(*h, fs)?;
                }
                Op::GuardProtector(p) if emitted_protector.insert(*p) => {
                    lowerer.lower_guard_protector(*p, fs)?;
                }
                Op::GuardShape(o, s) if emitted_shape.insert((*o, *s)) => {
                    lowerer.lower_guard_shape(*o, *s, fs)?;
                }
                Op::GuardObject(o) => {
                    lowerer.lower_guard_tag(*o, boa_jit_abi::OBJECT_TAG, fs)?;
                }
                Op::GuardNotHole(v) => {
                    lowerer.lower_guard_not_hole(*v, fs)?;
                }
                Op::GuardFunction(c, f) if emitted_fn.insert((*c, *f)) => {
                    lowerer.lower_guard_function(*c, *f, fs)?;
                }
                _ => {}
            }
        }
        if plan.simplified_branch.contains_key(&bid)
            && let Terminator::Branch {
                cond, else_target, ..
            } = func.blocks[bid].term
        {
            let cval = lowerer.clif_val(cond)?;
            let expect_true = is_pure_deopt_block(func, else_target);
            let ok = if expect_true {
                cval
            } else {
                lowerer.b.ins().icmp_imm_s(IntCC::Equal, cval, 0)
            };
            lowerer.emit_guard_check(ok, fs, DeoptReason::ShapeMismatch)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use boa_masm as _;

    use super::{Reloc, patch_call_relocs};

    #[test]
    fn patch_arm64_call_forward_backward_and_errors() {
        let mut code = Vec::new();
        // 0x00: `BL #0` (wrapper -> inner at 0x10, +4 insns)
        code.extend_from_slice(&0x9400_0000_u32.to_le_bytes());
        code.extend_from_slice(&0xD503_201F_u32.to_le_bytes());
        code.extend_from_slice(&0xD420_0000_u32.to_le_bytes());
        code.extend_from_slice(&0xD420_0000_u32.to_le_bytes());
        // 0x10: inner entry; 0x14: recursive `BL #0` (-1 insn back to 0x10)
        code.extend_from_slice(&0xD503_201F_u32.to_le_bytes());
        code.extend_from_slice(&0x9400_0000_u32.to_le_bytes());

        assert!(patch_call_relocs(
            &mut code,
            0,
            &[(0, 0, Reloc::Arm64Call)],
            0x10
        ));
        assert!(patch_call_relocs(
            &mut code,
            0x10,
            &[(4, 0, Reloc::Arm64Call)],
            0x10
        ));

        let fwd = u32::from_le_bytes(code[0..4].try_into().unwrap());
        let bwd = u32::from_le_bytes(code[0x14..0x18].try_into().unwrap());
        assert_eq!(fwd, 0x9400_0004);
        assert_eq!(bwd, 0x97FF_FFFF);

        // Misaligned target and out-of-range (±128 MiB) addend must be rejected cleanly.
        assert!(!patch_call_relocs(
            &mut code,
            0,
            &[(0, 0, Reloc::Arm64Call)],
            0x12
        ));
        assert!(!patch_call_relocs(
            &mut code,
            0,
            &[(0, 1_i64 << 28, Reloc::Arm64Call)],
            0x10
        ));
    }
}
