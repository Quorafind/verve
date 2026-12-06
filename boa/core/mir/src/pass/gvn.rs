//! Dominator-scoped global value numbering (GVN) with alias-aware load and guard coalescing.

use std::collections::HashMap;

use crate::effects::AliasSet;
use crate::index::{BlockId, ValueId};
use crate::ir::{BitOp, FloatCmp, Func, IntCmp, Op};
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
    Leave(Vec<Op>, HashMap<Op, MemEntry>),
}

#[derive(Default)]
struct GvnState {
    pure_table: HashMap<Op, Option<ValueId>>,
    mem_table: HashMap<Op, MemEntry>,
    replacements: HashMap<ValueId, ValueId>,
    eliminated: usize,
}

/// Eliminates dominated duplicate pure operations, guards, and alias-safe read operations.
pub fn gvn(func: &mut Func) -> PassStats {
    let mut stats = PassStats::default();
    if func.blocks.get(func.entry).is_none() {
        return stats;
    }
    let dom = DomTree::compute(func);
    let (children, pred_count) = build_dom_children_and_preds(func, &dom);
    let mut ctx = GvnState::default();
    let mut stack = vec![DfsEvent::Enter(func.entry)];
    while let Some(event) = stack.pop() {
        match event {
            DfsEvent::Enter(bid) => {
                let saved_mem = ctx.mem_table.clone();
                if pred_count[bid.index()] != 1 {
                    ctx.mem_table.clear();
                }
                let added_pure = process_block(func, bid, &mut ctx);
                stack.push(DfsEvent::Leave(added_pure, saved_mem));
                for &child in children[bid.index()].iter().rev() {
                    stack.push(DfsEvent::Enter(child));
                }
            }
            DfsEvent::Leave(added_pure, saved_mem) => {
                for key in added_pure {
                    ctx.pure_table.remove(&key);
                }
                ctx.mem_table = saved_mem;
            }
        }
    }
    stats.eliminated = ctx.eliminated;
    if !ctx.replacements.is_empty() {
        replace_uses(func, &ctx.replacements);
    }
    if stats.eliminated > 0 {
        compact_func(func, None);
    }
    stats
}

fn build_dom_children_and_preds(func: &Func, dom: &DomTree) -> (Vec<Vec<BlockId>>, Vec<usize>) {
    let (mut children, mut preds) = (
        vec![Vec::new(); func.blocks.len()],
        vec![0; func.blocks.len()],
    );
    for &bid in dom.rpo() {
        if let Some(parent) = dom.idom(bid) {
            children[parent.index()].push(bid);
        }
        func.blocks[bid]
            .term
            .visit_edges(|dst, _| preds[dst.index()] += 1);
    }
    (children, preds)
}

fn process_block(func: &mut Func, bid: BlockId, state: &mut GvnState) -> Vec<Op> {
    let old_insts = func.blocks[bid].insts.clone();
    let (mut kept, mut added_pure) = (Vec::with_capacity(old_insts.len()), Vec::new());
    for iid in old_insts {
        let inst = &func.insts[iid];
        let eff = inst.op.effects();
        if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
            if !eff.writes.is_empty() {
                state
                    .mem_table
                    .retain(|_, e| !e.reads.intersects(&eff.writes));
            }
            kept.push(iid);
            continue;
        }
        let key = canonicalize_op(&inst.op, &state.replacements);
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
    added_pure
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
        | Op::TruncateToInt32(_)
        | Op::SubI32(_, _, _)
        | Op::DivI32(_, _, _)
        | Op::ModI32(_, _, _)
        | Op::SubF64(_, _)
        | Op::DivF64(_, _)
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
