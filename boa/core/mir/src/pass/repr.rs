//! Forward type propagation and redundant boxing/guard elimination pass.

use std::collections::HashMap;

use crate::index::{BlockId, Idx, InstId, ValueId};
use crate::ir::{Def, Func, Inst, Op, Repr, Terminator, TypeSet, ValueData};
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
        ReprOp::Other => BoxAction::Keep,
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
    for &bid in dom.rpo() {
        let params = func.blocks[bid].params.clone();
        if params.is_empty() {
            continue;
        }
        for (pidx, param) in params.into_iter().enumerate() {
            if func.values[param].repr != Repr::Tagged {
                continue;
            }
            let edges = collect_incoming_args(func, bid, pidx);
            if edges.is_empty() {
                continue;
            }
            let Some(kind) = detect_unboxable_param(func, param, &edges) else {
                continue;
            };
            apply_param_unbox(func, bid, param, pidx, kind);
            changed += 1;
        }
    }
    changed
}

fn collect_incoming_args(func: &Func, target_bid: BlockId, pidx: usize) -> Vec<ValueId> {
    let mut out = Vec::new();
    for idx in 0..func.blocks.len() {
        let src = BlockId::from_index(idx);
        func.blocks[src].term.visit_edges(|dst, args| {
            if dst == target_bid
                && let Some(&arg) = args.get(pidx)
            {
                out.push(arg);
            }
        });
    }
    out
}

fn detect_unboxable_param(func: &Func, param: ValueId, args: &[ValueId]) -> Option<UnboxKind> {
    let mut kind: Option<UnboxKind> = None;
    for &arg in args {
        if arg == param {
            continue;
        }
        let arg_kind = match def_op(func, arg)? {
            Op::BoxInt32(_) => UnboxKind::Int32,
            Op::BoxFloat64(_) => UnboxKind::Float64,
            _ => return None,
        };
        if let Some(prev) = kind {
            if prev != arg_kind {
                return None;
            }
        } else {
            kind = Some(arg_kind);
        }
    }
    kind
}

fn apply_param_unbox(func: &mut Func, bid: BlockId, param: ValueId, pidx: usize, kind: UnboxKind) {
    let (new_repr, new_ty, box_op) = match kind {
        UnboxKind::Int32 => (Repr::Int32, TypeSet::INT32, Op::BoxInt32(param)),
        UnboxKind::Float64 => (Repr::Float64, TypeSet::DOUBLE, Op::BoxFloat64(param)),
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

    // Rewrite every non-FrameState use of `param` to `box_val` first, then switch incoming edges
    // to `bid` directly to the unboxed operands (turning self-loops `box_val` back into `param`).
    let mut repls = HashMap::new();
    repls.insert(param, box_val);
    replace_uses_outside_frame_states(func, &repls, box_iid);

    func.values[param].repr = new_repr;
    func.values[param].ty = new_ty;
    rewrite_incoming_edges_unboxed(func, bid, param, box_val, pidx, kind);
    func.blocks[bid].insts.insert(0, box_iid);
}

fn rewrite_incoming_edges_unboxed(
    func: &mut Func,
    bid: BlockId,
    param: ValueId,
    box_val: ValueId,
    pidx: usize,
    kind: UnboxKind,
) {
    let unwrap = |f: &Func, v: ValueId| -> ValueId {
        if v == box_val || v == param {
            return param;
        }
        match def_op(f, v) {
            Some(Op::BoxInt32(x)) if kind == UnboxKind::Int32 => *x,
            Some(Op::BoxFloat64(x)) if kind == UnboxKind::Float64 => *x,
            _ => v,
        }
    };
    for src_idx in 0..func.blocks.len() {
        let src_bid = BlockId::from_index(src_idx);
        let mut updates: Vec<(usize, ValueId)> = Vec::new();
        match &func.blocks[src_bid].term {
            Terminator::Jump { target, args } if *target == bid => {
                if let Some(&a) = args.get(pidx) {
                    updates.push((0, unwrap(func, a)));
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
                    updates.push((0, unwrap(func, a)));
                }
                if *else_target == bid
                    && let Some(&a) = else_args.get(pidx)
                {
                    updates.push((1, unwrap(func, a)));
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
                        updates.push((ci, unwrap(func, v)));
                    }
                }
                if *default_target == bid
                    && let Some(&v) = default_args.get(pidx)
                {
                    updates.push((cases.len(), unwrap(func, v)));
                }
            }
            _ => {}
        }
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

fn replace_uses_outside_frame_states(
    func: &mut Func,
    repls: &HashMap<ValueId, ValueId>,
    skip_inst: InstId,
) {
    let saved_fs = func.frame_states.clone();
    let saved_allocs = func.allocations.clone();
    replace_uses(func, repls);
    // Restore FrameStates & VirtualObjects so deopt captures the unboxed param directly, and
    // restore `skip_inst`'s operand back to the unboxed `param`.
    func.frame_states = saved_fs;
    func.allocations = saved_allocs;
    let orig = *repls.keys().next().expect("single replacement");
    match &mut func.insts[skip_inst].op {
        Op::BoxInt32(v) | Op::BoxFloat64(v) => *v = orig,
        _ => {}
    }
}
