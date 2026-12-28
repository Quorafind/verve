//! Dominator-scoped global value numbering (GVN) with alias-aware load and guard coalescing.

use std::collections::HashMap;

use crate::effects::{AliasKinds, AliasSet};
use crate::index::{BlockId, HeapRef, ValueId};
use crate::ir::{
    BitOp, ConstVal, Def, FloatCmp, Func, IntCmp, IntrinsicOp, ObjKindTest, Op, Terminator,
};
use crate::pass::PassStats;
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root, rewrite_op_operands};
use crate::verify::DomTree;

#[derive(Clone, Copy)]
struct MemEntry {
    result: Option<ValueId>,
    reads: AliasSet,
}

enum DfsEvent {
    Enter(BlockId),
    Leave(
        Vec<Op>,
        HashMap<Op, MemEntry>,
        HashMap<ValueId, HeapRef>,
        HashMap<ValueId, Vec<HeapRef>>,
    ),
}

#[derive(Default)]
struct GvnState {
    pure_table: HashMap<Op, Option<ValueId>>,
    mem_table: HashMap<Op, MemEntry>,
    known_shapes: HashMap<ValueId, HeapRef>,
    disproven_shapes: HashMap<ValueId, Vec<HeapRef>>,
    replacements: HashMap<ValueId, ValueId>,
    simplified: usize,
    eliminated: usize,
}

/// Eliminates dominated duplicate pure operations, guards, and alias-safe read operations.
pub fn gvn(func: &mut Func) -> PassStats {
    let mut stats = PassStats::default();
    if func.blocks.get(func.entry).is_none() {
        return stats;
    }
    let dom = DomTree::compute(func);
    let (children, preds, block_writes) = build_dom_cfg_info(func, &dom);
    let mut ctx = GvnState::default();
    let mut stack = vec![DfsEvent::Enter(func.entry)];
    while let Some(event) = stack.pop() {
        match event {
            DfsEvent::Enter(bid) => {
                let saved_mem = ctx.mem_table.clone();
                let saved_known = ctx.known_shapes.clone();
                let saved_disproven = ctx.disproven_shapes.clone();
                let pred_list = &preds[bid.index()];
                if pred_list.len() > 1 {
                    if let Some(idom) = dom.idom(bid) {
                        let path_writes = writes_between(idom, bid, &preds, &block_writes);
                        if !path_writes.is_empty() {
                            ctx.mem_table
                                .retain(|_, e| !e.reads.intersects(&path_writes));
                            if path_writes.intersects(&AliasSet::from_kinds(AliasKinds::GLOBAL)) {
                                ctx.known_shapes.clear();
                                ctx.disproven_shapes.clear();
                            }
                        }
                    } else {
                        ctx.mem_table.clear();
                        ctx.known_shapes.clear();
                        ctx.disproven_shapes.clear();
                    }
                } else if pred_list.is_empty() && bid != func.entry {
                    ctx.mem_table.clear();
                    ctx.known_shapes.clear();
                    ctx.disproven_shapes.clear();
                }
                let mut added_pure = Vec::new();
                if pred_list.len() == 1 {
                    refine_from_branch_pred(func, pred_list[0], bid, &mut ctx, &mut added_pure);
                }
                process_block(func, bid, &mut ctx, &mut added_pure);
                stack.push(DfsEvent::Leave(
                    added_pure,
                    saved_mem,
                    saved_known,
                    saved_disproven,
                ));
                for &child in children[bid.index()].iter().rev() {
                    stack.push(DfsEvent::Enter(child));
                }
            }
            DfsEvent::Leave(added_pure, saved_mem, saved_known, saved_disproven) => {
                for key in added_pure {
                    ctx.pure_table.remove(&key);
                }
                ctx.mem_table = saved_mem;
                ctx.known_shapes = saved_known;
                ctx.disproven_shapes = saved_disproven;
            }
        }
    }
    stats.simplified = ctx.simplified;
    stats.eliminated = ctx.eliminated;
    if !ctx.replacements.is_empty() {
        replace_uses(func, &ctx.replacements);
    }
    if stats.eliminated > 0 {
        compact_func(func, None);
    }
    stats
}

fn build_dom_cfg_info(
    func: &Func,
    dom: &DomTree,
) -> (Vec<Vec<BlockId>>, Vec<Vec<BlockId>>, Vec<AliasSet>) {
    let n = func.blocks.len();
    let (mut children, mut preds, mut block_writes) = (
        vec![Vec::new(); n],
        vec![Vec::new(); n],
        vec![AliasSet::NONE; n],
    );
    for &bid in dom.rpo() {
        if let Some(parent) = dom.idom(bid) {
            children[parent.index()].push(bid);
        }
        let mut writes = AliasSet::NONE;
        for &iid in &func.blocks[bid].insts {
            let w = func.insts[iid].op.effects().writes;
            if !w.is_empty() {
                writes = writes.union(w);
            }
        }
        block_writes[bid.index()] = writes;
        func.blocks[bid]
            .term
            .visit_edges(|dst, _| preds[dst.index()].push(bid));
    }
    (children, preds, block_writes)
}

fn writes_between(
    idom: BlockId,
    bid: BlockId,
    preds: &[Vec<BlockId>],
    block_writes: &[AliasSet],
) -> AliasSet {
    let mut acc = AliasSet::NONE;
    let mut visited = vec![false; preds.len()];
    let mut stack = Vec::new();
    for &p in &preds[bid.index()] {
        if p != idom && !visited[p.index()] {
            visited[p.index()] = true;
            stack.push(p);
        }
    }
    while let Some(u) = stack.pop() {
        acc = acc.union(block_writes[u.index()]);
        if acc.kinds == AliasKinds::ANY {
            break;
        }
        for &q in &preds[u.index()] {
            if q != idom && !visited[q.index()] {
                visited[q.index()] = true;
                stack.push(q);
            }
        }
    }
    acc
}

fn insert_pure_if_absent(state: &mut GvnState, added_pure: &mut Vec<Op>, key: Op) {
    if let std::collections::hash_map::Entry::Vacant(e) = state.pure_table.entry(key.clone()) {
        e.insert(None);
        added_pure.push(key);
    }
}

fn record_known_object(state: &mut GvnState, added_pure: &mut Vec<Op>, obj: ValueId) {
    insert_pure_if_absent(state, added_pure, Op::GuardObject(obj));
    insert_pure_if_absent(state, added_pure, Op::GuardNotRc(obj));
}

fn refine_from_branch_pred(
    func: &Func,
    pred: BlockId,
    bid: BlockId,
    state: &mut GvnState,
    added_pure: &mut Vec<Op>,
) {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
        ..
    } = func.blocks[pred].term
    else {
        return;
    };
    if then_target == else_target || (then_target != bid && else_target != bid) {
        return;
    }
    let is_then = then_target == bid;
    let root_cond = resolve_root(cond, &state.replacements);
    let Def::Inst(cid) = func.values[root_cond].def else {
        return;
    };
    let canon = canonicalize_op(&func.insts[cid].op, &state.replacements);
    match canon {
        Op::TestShape(obj, shape) if state.mem_table.contains_key(&canon) => {
            if is_then {
                state.mem_table.insert(
                    Op::GuardShape(obj, shape),
                    MemEntry {
                        result: None,
                        reads: AliasSet::from_kinds(AliasKinds::GLOBAL),
                    },
                );
                state.known_shapes.insert(obj, shape);
                record_known_object(state, added_pure, obj);
            } else {
                let list = state.disproven_shapes.entry(obj).or_default();
                if !list.contains(&shape) {
                    list.push(shape);
                }
            }
        }
        Op::TestDenseArray(obj, _) if is_then && state.mem_table.contains_key(&canon) => {
            state.mem_table.insert(
                Op::GuardDenseArray(obj),
                MemEntry {
                    result: None,
                    reads: AliasSet::from_kinds(AliasKinds::GLOBAL),
                },
            );
            record_known_object(state, added_pure, obj);
        }
        Op::TestNotRc(v) if is_then => {
            insert_pure_if_absent(state, added_pure, Op::GuardNotRc(v));
        }
        _ => {}
    }
}

fn process_block(func: &mut Func, bid: BlockId, state: &mut GvnState, added_pure: &mut Vec<Op>) {
    let old_insts = func.blocks[bid].insts.clone();
    let mut kept = Vec::with_capacity(old_insts.len());
    for iid in old_insts {
        let inst = &func.insts[iid];
        let eff = inst.op.effects();
        if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
            if !eff.writes.is_empty() {
                state
                    .mem_table
                    .retain(|_, e| !e.reads.intersects(&eff.writes));
                if eff
                    .writes
                    .intersects(&AliasSet::from_kinds(AliasKinds::GLOBAL))
                {
                    state.known_shapes.clear();
                    state.disproven_shapes.clear();
                }
            }
            if let Op::Allocate(shape, _) = inst.op
                && let Some(res) = inst.result
            {
                state.mem_table.insert(
                    Op::GuardShape(res, shape),
                    MemEntry {
                        result: None,
                        reads: AliasSet::from_kinds(AliasKinds::GLOBAL),
                    },
                );
                state.known_shapes.insert(res, shape);
                record_known_object(state, added_pure, res);
            } else if let Op::StoreHeaderShape(obj, shape) = inst.op {
                let root_obj = resolve_root(obj, &state.replacements);
                state.mem_table.insert(
                    Op::GuardShape(root_obj, shape),
                    MemEntry {
                        result: None,
                        reads: AliasSet::from_kinds(AliasKinds::GLOBAL),
                    },
                );
                state.known_shapes.insert(root_obj, shape);
                record_known_object(state, added_pure, root_obj);
            }
            kept.push(iid);
            continue;
        }
        let key = canonicalize_op(&inst.op, &state.replacements);
        if let Op::TestShape(obj, target_shape) = key {
            let folded = if let Some(&known) = state.known_shapes.get(&obj) {
                Some(known == target_shape)
            } else if state
                .disproven_shapes
                .get(&obj)
                .is_some_and(|list| list.contains(&target_shape))
            {
                Some(false)
            } else {
                None
            };
            if let Some(known_bool) = folded {
                let inst_mut = &mut func.insts[iid];
                inst_mut.op = Op::Const(ConstVal::Bool(known_bool));
                inst_mut.fs = None;
                state.simplified += 1;
                kept.push(iid);
                continue;
            }
        }
        if let Op::Intrinsic(IntrinsicOp::TestObjKind(
            obj,
            ObjKindTest::IsArray | ObjKindTest::TypeOfObject,
        )) = key
            && state.mem_table.contains_key(&Op::GuardDenseArray(obj))
        {
            let inst_mut = &mut func.insts[iid];
            inst_mut.op = Op::Const(ConstVal::Int32(1));
            inst_mut.fs = None;
            state.simplified += 1;
            kept.push(iid);
            continue;
        }
        let hit = if eff.reads.is_empty() {
            state.pure_table.get(&key).copied()
        } else {
            state.mem_table.get(&key).map(|e| e.result)
        };
        if let Some(existing) = hit {
            if let (Some(cur), Some(prev)) = (inst.result, existing) {
                state.replacements.insert(cur, prev);
            }
            state.eliminated += 1;
        } else if eff.reads.is_empty() {
            state.pure_table.insert(key.clone(), inst.result);
            added_pure.push(key);
            kept.push(iid);
        } else {
            if let Op::GuardShape(obj, shape) = key {
                state.known_shapes.insert(obj, shape);
                record_known_object(state, added_pure, obj);
            } else if let Op::GuardDenseArray(obj) = key {
                record_known_object(state, added_pure, obj);
            }
            state.mem_table.insert(
                key,
                MemEntry {
                    result: inst.result,
                    reads: eff.reads,
                },
            );
            kept.push(iid);
        }
    }
    func.blocks[bid].insts = kept;
}

fn canonicalize_op(op: &Op, replacements: &HashMap<ValueId, ValueId>) -> Op {
    let mut key = op.clone();
    rewrite_op_operands(&mut key, &mut |v| resolve_root(v, replacements));
    match &mut key {
        Op::AddI32(a, b, _)
        | Op::MulI32(a, b, _)
        | Op::AddF64(a, b)
        | Op::MulF64(a, b)
        | Op::CmpTaggedIdentity(a, b) => sort_pair(a, b),
        Op::BitOpI32(bit_op, a, b) => match *bit_op {
            BitOp::And | BitOp::Or | BitOp::Xor => sort_pair(a, b),
            BitOp::Shl | BitOp::Shr | BitOp::Ushr => {}
        },
        Op::CmpI32(cmp, a, b) => canonicalize_int_cmp(cmp, a, b),
        Op::CmpF64(cmp, a, b) => canonicalize_float_cmp(cmp, a, b),
        Op::Const(_)
        | Op::Param(_)
        | Op::LoadFrameReg(_)
        | Op::GuardShape(_, _)
        | Op::TestShape(_, _)
        | Op::TestShapeDynamic(_, _)
        | Op::ToBool(_)
        | Op::GuardInt32(_)
        | Op::GuardNumber(_)
        | Op::GuardString(_)
        | Op::GuardObject(_)
        | Op::GuardBounds(_, _)
        | Op::GuardNotHole(_)
        | Op::GuardNotRc(_)
        | Op::TestNotRc(_)
        | Op::GuardDenseArray(_)
        | Op::TestDenseArray(_, _)
        | Op::GuardDenseStore(_, _, _)
        | Op::TestDenseStore(_, _, _)
        | Op::GuardFunction(_, _)
        | Op::GuardValidity(_)
        | Op::GuardProtector(_)
        | Op::UnboxInt32(_)
        | Op::UnboxFloat64(_)
        | Op::BoxInt32(_)
        | Op::BoxFloat64(_)
        | Op::Int32ToFloat64(_)
        | Op::Uint32ToFloat64(_)
        | Op::TruncateToInt32(_)
        | Op::SubI32(_, _, _)
        | Op::DivI32(_, _, _)
        | Op::ModI32(_, _, _)
        | Op::SubF64(_, _)
        | Op::DivF64(_, _)
        | Op::LoadField(_, _, _, _)
        | Op::StoreField(_, _, _, _, _)
        | Op::StoreFieldRc(_, _, _)
        | Op::StoreFieldChecked(_, _, _, _, _)
        | Op::LoadElement(_, _)
        | Op::StoreElement(_, _, _, _)
        | Op::LoadTypedElement(_, _, _)
        | Op::StoreTypedElement(_, _, _, _)
        | Op::LoadTypedData(_, _)
        | Op::LoadTypedLength(_)
        | Op::LoadTypedRaw(_, _, _)
        | Op::StoreTypedRaw(_, _, _, _)
        | Op::Allocate(_, _)
        | Op::AllocElements(_, _)
        | Op::StoreHeaderShape(_, _)
        | Op::CallSelf(_)
        | Op::CallJs(_, _, _)
        | Op::CallRuntime(_, _)
        | Op::CallNative(_, _, _)
        | Op::Intrinsic(_) => {}
    }
    key
}

const fn canonicalize_int_cmp(cmp: &mut IntCmp, a: &mut ValueId, b: &mut ValueId) {
    match *cmp {
        IntCmp::Eq | IntCmp::Ne => sort_pair(a, b),
        IntCmp::Gt => (*cmp, *a, *b) = (IntCmp::Lt, *b, *a),
        IntCmp::Ge => (*cmp, *a, *b) = (IntCmp::Le, *b, *a),
        IntCmp::Ugt => (*cmp, *a, *b) = (IntCmp::Ult, *b, *a),
        IntCmp::Uge => (*cmp, *a, *b) = (IntCmp::Ule, *b, *a),
        IntCmp::Lt | IntCmp::Le | IntCmp::Ult | IntCmp::Ule => {}
    }
}

const fn canonicalize_float_cmp(cmp: &mut FloatCmp, a: &mut ValueId, b: &mut ValueId) {
    match *cmp {
        FloatCmp::Eq | FloatCmp::Ne => sort_pair(a, b),
        FloatCmp::Gt => (*cmp, *a, *b) = (FloatCmp::Lt, *b, *a),
        FloatCmp::Ge => (*cmp, *a, *b) = (FloatCmp::Le, *b, *a),
        FloatCmp::Lt | FloatCmp::Le => {}
    }
}

const fn sort_pair(a: &mut ValueId, b: &mut ValueId) {
    if a.raw() > b.raw() {
        core::mem::swap(a, b);
    }
}
