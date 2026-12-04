//! Forward type propagation and redundant boxing/guard elimination pass.

use std::collections::HashMap;

use crate::index::{Idx, InstId, ValueId};
use crate::ir::{Def, Func, Op, Repr, TypeSet};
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
    for _ in 0..4 {
        let dom = DomTree::compute(func);
        stats.simplified += propagate_types_to_fixpoint(func, &dom);
        let (simplified, eliminated) = simplify_boxes_and_guards(func, &dom);
        stats.simplified += simplified;
        stats.eliminated += eliminated;
        if simplified == 0 && eliminated == 0 {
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
        Op::GuardShape(v, _) | Op::GuardFunction(v, _) => {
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
        | Op::Allocate(_, _)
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
