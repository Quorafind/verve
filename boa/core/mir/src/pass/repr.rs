//! Forward type propagation and redundant boxing/guard elimination pass.

use std::collections::HashMap;

use crate::index::{BlockId, FsId, FunctionRef, Idx, InstId, ValueId};
use crate::ir::{
    ConstVal, Def, FrameState, FsValue, Func, Inst, Op, Repr, Terminator, TypeSet, ValueData,
};
use crate::pass::PassStats;
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root};
use crate::verify::DomTree;

/// Propagates narrowed [`TypeSet`] facts forward across blocks and eliminates redundant
/// `Box`/`Unbox` round-trips and always-true type guards.
pub fn propagate_types_and_simplify_boxes(func: &mut Func) -> PassStats {
    let mut stats = PassStats::default();
    if func.blocks.get(func.entry).is_none() {
        return stats;
    }
    for _ in 0..6 {
        let dom = DomTree::compute(func);
        stats.simplified += propagate_types_to_fixpoint(func, &dom);
        let unboxed = unbox_tagged_block_params(func, &dom);
        stats.simplified += unboxed;
        let (simplified, eliminated) = simplify_boxes_and_guards(func, &dom);
        stats.simplified += simplified;
        stats.eliminated += eliminated;
        if unboxed == 0 && simplified == 0 && eliminated == 0 {
            break;
        }
    }
    stats
}

enum ReprOp {
    TypeGuard(ValueId, TypeSet),
    NarrowOnlyGuard(ValueId, TypeSet),
    UnboxI32(ValueId),
    UnboxF64(ValueId),
    BoxI32(ValueId),
    BoxF64(ValueId),
    TruncI32(ValueId),
    Other,
}

const fn classify_repr_op(op: &Op) -> ReprOp {
    match *op {
        Op::GuardInt32(v) => ReprOp::TypeGuard(v, TypeSet::INT32),
        Op::GuardNumber(v) => ReprOp::TypeGuard(v, TypeSet::NUMBER),
        Op::GuardString(v) => ReprOp::TypeGuard(v, TypeSet::STRING),
        Op::GuardObject(v) => ReprOp::TypeGuard(v, TypeSet::OBJECT),
        Op::GuardNotHole(v) => ReprOp::TypeGuard(v, TypeSet::ANY_JS),
        Op::GuardNotRc(v) => ReprOp::TypeGuard(
            v,
            TypeSet::UNDEFINED
                .union(TypeSet::NULL)
                .union(TypeSet::BOOL)
                .union(TypeSet::NUMBER)
                .union(TypeSet::OBJECT),
        ),
        Op::GuardShape(v, _) | Op::GuardDenseArray(v) | Op::GuardFunction(v, _) => {
            ReprOp::NarrowOnlyGuard(v, TypeSet::OBJECT)
        }
        Op::UnboxInt32(v) => ReprOp::UnboxI32(v),
        Op::UnboxFloat64(v) => ReprOp::UnboxF64(v),
        Op::BoxInt32(v) => ReprOp::BoxI32(v),
        Op::BoxFloat64(v) => ReprOp::BoxF64(v),
        Op::TruncateToInt32(v) => ReprOp::TruncI32(v),
        Op::Const(_)
        | Op::Param(_)
        | Op::LoadFrameReg(_)
        | Op::GuardBounds(_, _)
        | Op::TestShape(_, _)
        | Op::TestNotRc(_)
        | Op::TestDenseArray(_, _)
        | Op::TestDenseStore(_, _, _)
        | Op::ToBool(_)
        | Op::GuardDenseStore(_, _, _)
        | Op::GuardValidity(_)
        | Op::GuardProtector(_)
        | Op::Int32ToFloat64(_)
        | Op::AddI32(_, _, _)
        | Op::SubI32(_, _, _)
        | Op::MulI32(_, _, _)
        | Op::DivI32(_, _, _)
        | Op::ModI32(_, _, _)
        | Op::BitOpI32(_, _, _)
        | Op::AddF64(_, _)
        | Op::SubF64(_, _)
        | Op::MulF64(_, _)
        | Op::DivF64(_, _)
        | Op::CmpI32(_, _, _)
        | Op::CmpF64(_, _, _)
        | Op::CmpTaggedIdentity(_, _)
        | Op::LoadField(_, _, _, _)
        | Op::StoreField(_, _, _, _, _)
        | Op::LoadElement(_, _)
        | Op::StoreElement(_, _, _, _)
        | Op::LoadTypedElement(_, _, _)
        | Op::StoreTypedElement(_, _, _, _)
        | Op::LoadTypedData(_, _)
        | Op::LoadTypedLength(_)
        | Op::LoadTypedRaw(_, _, _)
        | Op::StoreTypedRaw(_, _, _, _)
        | Op::Allocate(_, _)
        | Op::CallSelf(_)
        | Op::CallJs(_, _, _)
        | Op::CallRuntime(_, _)
        | Op::CallNative(_, _, _)
        | Op::Intrinsic(_) => ReprOp::Other,
    }
}

const fn repr_type_bound(repr: Repr) -> TypeSet {
    match repr {
        Repr::Int32 => TypeSet::INT32,
        Repr::Float64 => TypeSet::DOUBLE,
        Repr::Bool => TypeSet::BOOL,
        Repr::Word => TypeSet::empty(),
        Repr::Tagged => TypeSet::ANY,
    }
}

fn eff_ty(val: ValueId, base: &[TypeSet], refined: &HashMap<ValueId, TypeSet>) -> TypeSet {
    refined
        .get(&val)
        .map_or(base[val.index()], |&r| base[val.index()].intersection(r))
}

fn refine_type(refined: &mut HashMap<ValueId, TypeSet>, val: ValueId, mask: TypeSet) {
    refined
        .entry(val)
        .and_modify(|t| *t = t.intersection(mask))
        .or_insert(mask);
}

fn propagate_types_to_fixpoint(func: &mut Func, dom: &DomTree) -> usize {
    let orig: Vec<TypeSet> = func.values.iter_enumerated().map(|(_, d)| d.ty).collect();
    let mut types = orig.clone();
    let mut has_pred = vec![false; func.blocks.len()];
    for &bid in dom.rpo() {
        func.blocks[bid]
            .term
            .visit_edges(|dst, _| has_pred[dst.index()] = true);
    }
    let mut exit_refined: Vec<HashMap<ValueId, TypeSet>> = vec![HashMap::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        if has_pred[bid.index()] {
            for &p in &func.blocks[bid].params {
                types[p.index()] = TypeSet::empty();
            }
        }
        let mut local = dom
            .idom(bid)
            .map(|id| exit_refined[id.index()].clone())
            .unwrap_or_default();
        for &iid in &func.blocks[bid].insts {
            if let Some(res) = func.insts[iid].result {
                let bound = func.insts[iid]
                    .op
                    .default_type()
                    .intersection(repr_type_bound(func.values[res].repr));
                types[res.index()] = types[res.index()].intersection(bound);
            }
            if let ReprOp::TypeGuard(v, mask) | ReprOp::NarrowOnlyGuard(v, mask) =
                classify_repr_op(&func.insts[iid].op)
            {
                refine_type(&mut local, v, mask);
            }
        }
        exit_refined[bid.index()] = local;
    }
    let mut changed = true;
    while core::mem::take(&mut changed) {
        let mut unions: Vec<Option<TypeSet>> = vec![None; func.values.len()];
        for &bid in dom.rpo() {
            let refined = &exit_refined[bid.index()];
            func.blocks[bid].term.visit_edges(|dst, args| {
                for (&param, &arg) in func.blocks[dst].params.iter().zip(args) {
                    let arg_ty = eff_ty(arg, &types, refined);
                    let slot = &mut unions[param.index()];
                    *slot = Some(slot.map_or(arg_ty, |acc| acc.union(arg_ty)));
                }
            });
        }
        for &bid in dom.rpo() {
            if !has_pred[bid.index()] {
                continue;
            }
            for &p in &func.blocks[bid].params {
                if let Some(u) = unions[p.index()] {
                    let next = u
                        .intersection(orig[p.index()])
                        .intersection(repr_type_bound(func.values[p].repr));
                    if next != types[p.index()] {
                        types[p.index()] = next;
                        changed = true;
                    }
                }
            }
        }
    }
    let mut updated = 0usize;
    for (idx, &new_ty) in types.iter().enumerate() {
        let vid = ValueId::from_index(idx);
        if func.values[vid].ty != new_ty {
            func.values[vid].ty = new_ty;
            updated += 1;
        }
    }
    updated
}

enum BoxAction {
    Keep,
    KeepAndRefine(ValueId, TypeSet),
    ReplaceWith(ValueId),
    RewriteOp(Op),
    EliminateGuard,
}

fn def_op(func: &Func, val: ValueId) -> Option<&Op> {
    match func.values[val].def {
        Def::Inst(iid) => Some(&func.insts[iid].op),
        Def::Param(_, _) => None,
    }
}

fn classify_inst(
    func: &Func,
    iid: InstId,
    base: &[TypeSet],
    refined: &HashMap<ValueId, TypeSet>,
    repls: &HashMap<ValueId, ValueId>,
) -> BoxAction {
    let r = |v| resolve_root(v, repls);
    match classify_repr_op(&func.insts[iid].op) {
        ReprOp::TypeGuard(v, mask) => {
            let rv = r(v);
            let ty = eff_ty(rv, base, refined);
            if !ty.is_empty() && ty.difference(mask).is_empty() {
                BoxAction::EliminateGuard
            } else {
                BoxAction::KeepAndRefine(rv, mask)
            }
        }
        ReprOp::NarrowOnlyGuard(v, mask) => BoxAction::KeepAndRefine(r(v), mask),
        ReprOp::UnboxI32(v) => {
            if let Some(Op::BoxInt32(x)) = def_op(func, r(v)) {
                return BoxAction::ReplaceWith(r(*x));
            }
            BoxAction::Keep
        }
        ReprOp::UnboxF64(v) => match def_op(func, r(v)) {
            Some(Op::BoxFloat64(x)) => BoxAction::ReplaceWith(r(*x)),
            Some(Op::BoxInt32(x)) => BoxAction::RewriteOp(Op::Int32ToFloat64(r(*x))),
            Some(_) | None => BoxAction::Keep,
        },
        ReprOp::BoxI32(v) => {
            if let Some(Op::UnboxInt32(x)) = def_op(func, r(v))
                && eff_ty(r(*x), base, refined) == TypeSet::INT32
            {
                return BoxAction::ReplaceWith(r(*x));
            }
            BoxAction::Keep
        }
        ReprOp::BoxF64(v) => {
            if let Some(Op::UnboxFloat64(x)) = def_op(func, r(v))
                && eff_ty(r(*x), base, refined) == TypeSet::DOUBLE
            {
                return BoxAction::ReplaceWith(r(*x));
            }
            BoxAction::Keep
        }
        ReprOp::TruncI32(v) => {
            if let Some(Op::Int32ToFloat64(x)) = def_op(func, r(v)) {
                return BoxAction::ReplaceWith(r(*x));
            }
            BoxAction::Keep
        }
        ReprOp::Other => match func.insts[iid].op {
            Op::StoreField(o, k, off, val, true) => {
                let ty = eff_ty(r(val), base, refined);
                if !ty.is_empty() && !ty.contains(TypeSet::OBJECT) {
                    BoxAction::RewriteOp(Op::StoreField(o, k, off, val, false))
                } else {
                    BoxAction::Keep
                }
            }
            Op::StoreElement(o, idx, val, true) => {
                let ty = eff_ty(r(val), base, refined);
                if !ty.is_empty() && !ty.contains(TypeSet::OBJECT) {
                    BoxAction::RewriteOp(Op::StoreElement(o, idx, val, false))
                } else {
                    BoxAction::Keep
                }
            }
            _ => BoxAction::Keep,
        },
    }
}

fn simplify_boxes_and_guards(func: &mut Func, dom: &DomTree) -> (usize, usize) {
    let base: Vec<TypeSet> = func.values.iter_enumerated().map(|(_, d)| d.ty).collect();
    let mut exit_refined: Vec<HashMap<ValueId, TypeSet>> = vec![HashMap::new(); func.blocks.len()];
    let mut repls: HashMap<ValueId, ValueId> = HashMap::new();
    let (mut simplified, mut eliminated) = (0usize, 0usize);

    for &bid in dom.rpo() {
        let mut local = dom
            .idom(bid)
            .map(|id| exit_refined[id.index()].clone())
            .unwrap_or_default();
        let old_insts = func.blocks[bid].insts.clone();
        let mut kept = Vec::with_capacity(old_insts.len());
        for iid in old_insts {
            match classify_inst(func, iid, &base, &local, &repls) {
                BoxAction::Keep => kept.push(iid),
                BoxAction::KeepAndRefine(v, mask) => {
                    refine_type(&mut local, v, mask);
                    kept.push(iid);
                }
                BoxAction::ReplaceWith(target) => {
                    if let Some(res) = func.insts[iid].result {
                        repls.insert(res, target);
                    }
                    eliminated += 1;
                }
                BoxAction::RewriteOp(new_op) => {
                    func.insts[iid].op = new_op;
                    func.insts[iid].fs = None;
                    simplified += 1;
                    kept.push(iid);
                }
                BoxAction::EliminateGuard => eliminated += 1,
            }
        }
        func.blocks[bid].insts = kept;
        exit_refined[bid.index()] = local;
    }

    if !repls.is_empty() {
        replace_uses(func, &repls);
    }
    if eliminated > 0 {
        compact_func(func, None);
    }
    (simplified, eliminated)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnboxKind {
    Int32,
    Float64,
}

fn unbox_tagged_block_params(func: &mut Func, dom: &DomTree) -> usize {
    let mut changed = 0usize;
    let can_osr = can_guard_osr_entry(func);
    let mut osr_fs: Option<FsId> = None;
    for &bid in dom.rpo() {
        let params = func.blocks[bid].params.clone();
        if params.is_empty() {
            continue;
        }
        for (pidx, param) in params.into_iter().enumerate() {
            if func.values[param].repr != Repr::Tagged {
                continue;
            }
            let Some((group, kind, needs_osr_fs)) =
                collect_unboxable_group(func, (bid, pidx, param), can_osr)
            else {
                continue;
            };
            let entry_fs = if needs_osr_fs {
                let Some(fs) = osr_fs.or_else(|| build_osr_entry_fs(func)) else {
                    continue;
                };
                osr_fs = Some(fs);
                Some(fs)
            } else {
                None
            };
            apply_group_unbox(func, &group, kind, entry_fs);
            changed += group.len();
        }
    }
    changed
}

fn can_guard_osr_entry(func: &Func) -> bool {
    let Some((osr_hdr, _)) = func.osr_entry else {
        return false;
    };
    let jumps_to_hdr = matches!(
        func.blocks[func.entry].term,
        Terminator::Jump { target, .. } if target == osr_hdr
    );
    if !jumps_to_hdr {
        return false;
    }
    for &iid in &func.blocks[func.entry].insts {
        let eff = func.insts[iid].op.effects();
        if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
            return false;
        }
    }
    let mut slot_count: Option<usize> = None;
    for (_, fs) in func.frame_states.iter_enumerated() {
        if fs.outer.is_some() {
            continue;
        }
        if fs.registers.is_empty() {
            return false;
        }
        match slot_count {
            None => slot_count = Some(fs.registers.len()),
            Some(n) if n != fs.registers.len() => return false,
            Some(_) => {}
        }
    }
    slot_count.is_some()
}

fn build_osr_entry_fs(func: &mut Func) -> Option<FsId> {
    let (_, osr_pc) = func.osr_entry?;
    let first_fs = func
        .frame_states
        .iter_enumerated()
        .find_map(|(_, fs)| fs.outer.is_none().then_some(fs))?;
    let slot_count = first_fs.registers.len();
    let function: FunctionRef = first_fs.function;
    let mut registers = vec![FsValue::OptimizedOut; slot_count];
    for &iid in &func.blocks[func.entry].insts {
        let inst = &func.insts[iid];
        if let Op::LoadFrameReg(reg) = inst.op
            && let Some(val) = inst.result
        {
            let idx = reg.index();
            if idx < slot_count {
                registers[idx] = FsValue::Value(val);
            }
        }
    }
    Some(func.frame_states.push(FrameState {
        function,
        bytecode_offset: osr_pc,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers,
        context: FsValue::Undefined,
        after_call: None,
    }))
}

fn collect_incoming_args(func: &Func, target_bid: BlockId, pidx: usize) -> Vec<(BlockId, ValueId)> {
    let mut out = Vec::new();
    for idx in 0..func.blocks.len() {
        let src = BlockId::from_index(idx);
        func.blocks[src].term.visit_edges(|dst, args| {
            if dst == target_bid
                && let Some(&arg) = args.get(pidx)
            {
                out.push((src, arg));
            }
        });
    }
    out
}

type ParamSlot = (BlockId, usize, ValueId);

/// Collects a closed connected component of `Repr::Tagged` block parameters (e.g. a loop-carried
/// accumulator threaded through nested loops) whose external incoming values are all `BoxInt32`,
/// `BoxFloat64`, or guardable OSR entry `LoadFrameReg`s. Mixed `BoxInt32` + `BoxFloat64` promotes
/// losslessly to `UnboxKind::Float64`.
fn collect_unboxable_group(
    func: &Func,
    seed: ParamSlot,
    can_osr: bool,
) -> Option<(Vec<ParamSlot>, UnboxKind, bool)> {
    let osr_hdr = func.osr_entry.map(|(h, _)| h);
    let mut group = vec![seed];
    let mut work = vec![seed];
    let mut saw_int = false;
    let mut saw_float = false;
    let mut saw_osr_load = false;

    while let Some((bid, pidx, _param)) = work.pop() {
        let edges = collect_incoming_args(func, bid, pidx);
        if edges.is_empty() {
            return None;
        }
        for (src_bid, arg) in edges {
            if group.iter().any(|&(_, _, p)| p == arg) {
                continue;
            }
            match func.values[arg].def {
                Def::Param(abid, aidx) if func.values[arg].repr == Repr::Tagged => {
                    let item = (abid, usize::from(aidx), arg);
                    group.push(item);
                    work.push(item);
                }
                Def::Inst(iid) => match func.insts[iid].op {
                    Op::BoxInt32(_) => saw_int = true,
                    Op::BoxFloat64(_) => saw_float = true,
                    Op::Const(ConstVal::Raw(raw)) if raw.as_i32().is_some() => saw_int = true,
                    Op::Const(ConstVal::Raw(raw)) if raw.as_f64().is_some() => saw_float = true,
                    Op::LoadFrameReg(_)
                    | Op::LoadField(_, crate::ir::FieldKind::Fixed, _, Repr::Tagged)
                        if can_osr && src_bid == func.entry && Some(bid) == osr_hdr =>
                    {
                        saw_osr_load = true;
                    }
                    _ => return None,
                },
                Def::Param(_, _) => return None,
            }
        }
    }

    let (mut has_float_use, mut has_int_use) = (false, false);
    if saw_osr_load || (saw_float && saw_int) {
        for (_, inst) in func.insts.iter_enumerated() {
            match inst.op {
                Op::UnboxFloat64(v) if group.iter().any(|&(_, _, p)| p == v) => {
                    has_float_use = true;
                }
                Op::GuardInt32(v) | Op::UnboxInt32(v) if group.iter().any(|&(_, _, p)| p == v) => {
                    has_int_use = true;
                }
                _ => {}
            }
        }
    }

    let kind = if saw_osr_load {
        if saw_int && !saw_float && has_int_use {
            UnboxKind::Int32
        } else if saw_float && has_float_use && !has_int_use {
            UnboxKind::Float64
        } else {
            return None;
        }
    } else if saw_float && !saw_int {
        UnboxKind::Float64
    } else if saw_int && !saw_float {
        UnboxKind::Int32
    } else if saw_float && saw_int && has_float_use && !has_int_use {
        // Mixed Int32 + Float64 phis only promote to unboxed Float64 when consumed as Float64
        // (e.g. `let s = 0; for (...) s += f[i]`) and never guarded/unboxed as Int32.
        UnboxKind::Float64
    } else {
        return None;
    };
    Some((group, kind, saw_osr_load))
}

fn apply_group_unbox(
    func: &mut Func,
    group: &[ParamSlot],
    kind: UnboxKind,
    osr_entry_fs: Option<FsId>,
) {
    let (new_repr, new_ty) = match kind {
        UnboxKind::Int32 => (Repr::Int32, TypeSet::INT32),
        UnboxKind::Float64 => (Repr::Float64, TypeSet::DOUBLE),
    };

    // Phase 1: insert a re-box at each block entry and rewrite non-FrameState uses of each param.
    let mut box_for_param: HashMap<ValueId, ValueId> = HashMap::with_capacity(group.len());
    let mut param_for_box: HashMap<ValueId, ValueId> = HashMap::with_capacity(group.len());
    let mut box_insts: Vec<(BlockId, InstId, ValueId)> = Vec::with_capacity(group.len());
    for &(bid, _, param) in group {
        let box_op = match kind {
            UnboxKind::Int32 => Op::BoxInt32(param),
            UnboxKind::Float64 => Op::BoxFloat64(param),
        };
        let box_iid = func.insts.push(Inst {
            op: box_op,
            result: None,
            fs: None,
        });
        let box_val = func.values.push(ValueData {
            repr: Repr::Tagged,
            ty: new_ty,
            def: Def::Inst(box_iid),
        });
        func.insts[box_iid].result = Some(box_val);
        box_for_param.insert(param, box_val);
        param_for_box.insert(box_val, param);
        box_insts.push((bid, box_iid, param));
    }

    let saved_fs = func.frame_states.clone();
    let saved_allocs = func.allocations.clone();
    replace_uses(func, &box_for_param);
    func.frame_states = saved_fs;
    func.allocations = saved_allocs;
    for &(bid, box_iid, param) in &box_insts {
        match &mut func.insts[box_iid].op {
            Op::BoxInt32(v) | Op::BoxFloat64(v) => *v = param,
            _ => {}
        }
        func.values[param].repr = new_repr;
        func.values[param].ty = new_ty;
        func.blocks[bid].insts.insert(0, box_iid);
    }

    // Phase 2: rewrite every incoming edge of every param in the group directly to unboxed values.
    for &(bid, pidx, _param) in group {
        rewrite_incoming_edges_unboxed(func, bid, pidx, kind, &param_for_box, osr_entry_fs);
    }
}

fn emit_unboxed_raw_const(
    f: &mut Func,
    src_bid: BlockId,
    fallback: ValueId,
    raw: boa_jit_abi::RawValue,
    kind: UnboxKind,
) -> ValueId {
    let (const_op, repr, ty) = match kind {
        UnboxKind::Int32 => {
            let Some(n) = raw.as_i32() else {
                return fallback;
            };
            (Op::Const(ConstVal::Int32(n)), Repr::Int32, TypeSet::INT32)
        }
        UnboxKind::Float64 => {
            let bits = if let Some(fl) = raw.as_f64() {
                fl.to_bits()
            } else if let Some(n) = raw.as_i32() {
                f64::from(n).to_bits()
            } else {
                return fallback;
            };
            (
                Op::Const(ConstVal::Float64(bits)),
                Repr::Float64,
                TypeSet::DOUBLE,
            )
        }
    };
    let cid = f.insts.push(Inst {
        op: const_op,
        result: None,
        fs: None,
    });
    let cval = f.values.push(ValueData {
        repr,
        ty,
        def: Def::Inst(cid),
    });
    f.insts[cid].result = Some(cval);
    f.blocks[src_bid].insts.push(cid);
    cval
}

fn unwrap_incoming_val(
    f: &mut Func,
    src_bid: BlockId,
    v: ValueId,
    kind: UnboxKind,
    param_for_box: &HashMap<ValueId, ValueId>,
    osr_entry_fs: Option<FsId>,
) -> ValueId {
    if let Some(&orig_param) = param_for_box.get(&v) {
        return orig_param;
    }
    if f.values[v].repr
        == match kind {
            UnboxKind::Int32 => Repr::Int32,
            UnboxKind::Float64 => Repr::Float64,
        }
    {
        return v;
    }
    match def_op(f, v).cloned() {
        Some(Op::BoxInt32(x)) if kind == UnboxKind::Int32 => x,
        Some(Op::BoxFloat64(x)) if kind == UnboxKind::Float64 => x,
        Some(Op::Const(ConstVal::Raw(raw))) => emit_unboxed_raw_const(f, src_bid, v, raw, kind),
        Some(Op::BoxInt32(x)) if kind == UnboxKind::Float64 => {
            // Promote Int32 entry edge losslessly to Float64 at the end of `src_bid`.
            let cvt_iid = f.insts.push(Inst {
                op: Op::Int32ToFloat64(x),
                result: None,
                fs: None,
            });
            let cvt_val = f.values.push(ValueData {
                repr: Repr::Float64,
                ty: TypeSet::DOUBLE,
                def: Def::Inst(cvt_iid),
            });
            f.insts[cvt_iid].result = Some(cvt_val);
            f.blocks[src_bid].insts.push(cvt_iid);
            cvt_val
        }
        Some(
            Op::LoadFrameReg(_) | Op::LoadField(_, crate::ir::FieldKind::Fixed, _, Repr::Tagged),
        ) if src_bid == f.entry => {
            let (guard_op, unbox_op, repr, ty) = match kind {
                UnboxKind::Int32 => (
                    Op::GuardInt32(v),
                    Op::UnboxInt32(v),
                    Repr::Int32,
                    TypeSet::INT32,
                ),
                UnboxKind::Float64 => (
                    Op::GuardNumber(v),
                    Op::UnboxFloat64(v),
                    Repr::Float64,
                    TypeSet::DOUBLE,
                ),
            };
            let guard_iid = f.insts.push(Inst {
                op: guard_op,
                result: None,
                fs: osr_entry_fs,
            });
            f.blocks[src_bid].insts.push(guard_iid);
            let unbox_iid = f.insts.push(Inst {
                op: unbox_op,
                result: None,
                fs: None,
            });
            let unbox_val = f.values.push(ValueData {
                repr,
                ty,
                def: Def::Inst(unbox_iid),
            });
            f.insts[unbox_iid].result = Some(unbox_val);
            f.blocks[src_bid].insts.push(unbox_iid);
            unbox_val
        }
        _ => v,
    }
}

fn rewrite_incoming_edges_unboxed(
    func: &mut Func,
    bid: BlockId,
    pidx: usize,
    kind: UnboxKind,
    param_for_box: &HashMap<ValueId, ValueId>,
    osr_entry_fs: Option<FsId>,
) {
    for src_idx in 0..func.blocks.len() {
        let src_bid = BlockId::from_index(src_idx);
        let mut raw_slots: Vec<(usize, ValueId)> = Vec::new();
        match &func.blocks[src_bid].term {
            Terminator::Jump { target, args } if *target == bid => {
                if let Some(&a) = args.get(pidx) {
                    raw_slots.push((0, a));
                }
            }
            Terminator::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => {
                if *then_target == bid
                    && let Some(&a) = then_args.get(pidx)
                {
                    raw_slots.push((0, a));
                }
                if *else_target == bid
                    && let Some(&a) = else_args.get(pidx)
                {
                    raw_slots.push((1, a));
                }
            }
            Terminator::Switch {
                cases,
                default_target,
                default_args,
                ..
            } => {
                for (ci, (_, t, a)) in cases.iter().enumerate() {
                    if *t == bid
                        && let Some(&v) = a.get(pidx)
                    {
                        raw_slots.push((ci, v));
                    }
                }
                if *default_target == bid
                    && let Some(&v) = default_args.get(pidx)
                {
                    raw_slots.push((cases.len(), v));
                }
            }
            _ => {}
        }
        if raw_slots.is_empty() {
            continue;
        }
        let updates: Vec<(usize, ValueId)> = raw_slots
            .into_iter()
            .map(|(slot, a)| {
                (
                    slot,
                    unwrap_incoming_val(func, src_bid, a, kind, param_for_box, osr_entry_fs),
                )
            })
            .collect();
        apply_edge_updates(&mut func.blocks[src_bid].term, pidx, &updates);
    }
}

fn apply_edge_updates(term: &mut Terminator, pidx: usize, updates: &[(usize, ValueId)]) {
    if updates.is_empty() {
        return;
    }
    match term {
        Terminator::Jump { args, .. } => args[pidx] = updates[0].1,
        Terminator::Branch {
            then_args,
            else_args,
            ..
        } => {
            for &(slot, val) in updates {
                if slot == 0 {
                    then_args[pidx] = val;
                } else {
                    else_args[pidx] = val;
                }
            }
        }
        Terminator::Switch {
            cases,
            default_args,
            ..
        } => {
            let n = cases.len();
            for &(slot, val) in updates {
                if slot == n {
                    default_args[pidx] = val;
                } else {
                    cases[slot].2[pidx] = val;
                }
            }
        }
        Terminator::Return(_) | Terminator::Deopt { .. } => {}
    }
}
