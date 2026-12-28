//! Dead-code, unreachable-block, and unused-block-parameter elimination pass.
//!
//! Liveness seeding preserves all side-effecting instructions, guards, terminators, and every
//! SSA value referenced transitively by live `FrameState` chains and `VirtualObject` fields.

use std::collections::HashMap;

use crate::index::{AllocId, BlockId, FsId, InstId, ValueId};
use crate::ir::{Def, FsValue, Func, Terminator};
use crate::pass::PassStats;
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root};
use crate::verify::DomTree;

struct Liveness {
    live_inst: Vec<bool>,
    live_val: Vec<bool>,
    visited_fs: Vec<bool>,
    visited_alloc: Vec<bool>,
    val_work: Vec<ValueId>,
    fs_work: Vec<FsId>,
}

impl Liveness {
    fn new(func: &Func) -> Self {
        Self {
            live_inst: vec![false; func.insts.len()],
            live_val: vec![false; func.values.len()],
            visited_fs: vec![false; func.frame_states.len()],
            visited_alloc: vec![false; func.allocations.len()],
            val_work: Vec::new(),
            fs_work: Vec::new(),
        }
    }
    fn mark_val(&mut self, val: ValueId) {
        if !core::mem::replace(&mut self.live_val[val.index()], true) {
            self.val_work.push(val);
        }
    }
    fn mark_fs(&mut self, fs: FsId) {
        if !core::mem::replace(&mut self.visited_fs[fs.index()], true) {
            self.fs_work.push(fs);
        }
    }
    fn mark_inst(&mut self, func: &Func, iid: InstId) {
        if core::mem::replace(&mut self.live_inst[iid.index()], true) {
            return;
        }
        let inst = &func.insts[iid];
        inst.op.visit_operands(|v| self.mark_val(v));
        if let Some(fs) = inst.fs {
            self.mark_fs(fs);
        }
    }
    fn push_fs_value(&mut self, value: FsValue, alloc_stack: &mut Vec<AllocId>) {
        match value {
            FsValue::Value(v) => self.mark_val(v),
            FsValue::Materialize(aid) => {
                if !core::mem::replace(&mut self.visited_alloc[aid.index()], true) {
                    alloc_stack.push(aid);
                }
            }
            FsValue::Const(_) | FsValue::Undefined | FsValue::OptimizedOut => {}
        }
    }
    fn propagate(&mut self, func: &Func, in_edges: &[Vec<&[ValueId]>]) {
        let mut alloc_stack = Vec::new();
        while !self.val_work.is_empty() || !self.fs_work.is_empty() {
            while let Some(fs_id) = self.fs_work.pop() {
                let fs = &func.frame_states[fs_id];
                if let Some(outer) = fs.outer {
                    self.mark_fs(outer);
                }
                fs.visit_values(|fv| self.push_fs_value(fv, &mut alloc_stack));
                while let Some(aid) = alloc_stack.pop() {
                    func.allocations[aid]
                        .visit_values(|fv| self.push_fs_value(fv, &mut alloc_stack));
                }
            }
            while let Some(val) = self.val_work.pop() {
                match func.values[val].def {
                    Def::Inst(iid) => self.mark_inst(func, iid),
                    Def::Param(bid, idx) => {
                        for args in &in_edges[bid.index()] {
                            if let Some(&arg) = args.get(usize::from(idx)) {
                                self.mark_val(arg);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Removes unreachable blocks, trivial block parameters, dead pure instructions, and unused
/// block parameters while keeping all live `FrameState` and `VirtualObject` dependencies intact.
pub fn dce(func: &mut Func) -> PassStats {
    let mut stats = PassStats::default();
    if func.blocks.get(func.entry).is_none() {
        return stats;
    }
    stats.simplified += simplify_trivial_params(func);
    let dom = DomTree::compute(func);
    let mut reachable = vec![false; func.blocks.len()];
    for &bid in dom.rpo() {
        reachable[bid.index()] = true;
    }
    let (live_inst, live_val) = compute_liveness(func, &dom);

    let mut keep_params: Vec<Vec<bool>> = vec![Vec::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        let blk = &mut func.blocks[bid];
        let before_insts = blk.insts.len();
        blk.insts.retain(|iid| live_inst[iid.index()]);
        stats.eliminated += before_insts - blk.insts.len();

        let param_mask: Vec<bool> = blk.params.iter().map(|p| live_val[p.index()]).collect();
        let removed_params = param_mask.iter().filter(|&&keep| !keep).count();
        if removed_params > 0 {
            filter_args(&mut blk.params, &param_mask);
            stats.eliminated += removed_params;
        }
        keep_params[bid.index()] = param_mask;
    }

    for &bid in dom.rpo() {
        prune_term_edge_args(&mut func.blocks[bid].term, &keep_params);
    }

    // Collapse dead boolean-boxing diamonds (`br cond, t_bb(), f_bb()` where both arms are empty
    // parameterless trampolines jumping with no args to the same merge block) into a direct jump.
    let mut collapsed_diamond = false;
    for &bid in dom.rpo() {
        let collapse_target = match &func.blocks[bid].term {
            Terminator::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } if *then_target != *else_target && then_args.is_empty() && else_args.is_empty() => {
                let tb = &func.blocks[*then_target];
                let eb = &func.blocks[*else_target];
                match (&tb.term, &eb.term) {
                    (
                        Terminator::Jump {
                            target: tm,
                            args: ta,
                        },
                        Terminator::Jump {
                            target: em,
                            args: ea,
                        },
                    ) if tb.insts.is_empty()
                        && tb.params.is_empty()
                        && eb.insts.is_empty()
                        && eb.params.is_empty()
                        && ta.is_empty()
                        && ea.is_empty()
                        && *tm == *em =>
                    {
                        Some(*tm)
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(merge_target) = collapse_target {
            func.blocks[bid].term = Terminator::Jump {
                target: merge_target,
                args: Vec::new(),
            };
            stats.simplified += 1;
            collapsed_diamond = true;
        }
    }
    if collapsed_diamond {
        let dom2 = DomTree::compute(func);
        reachable.fill(false);
        for &bid in dom2.rpo() {
            reachable[bid.index()] = true;
        }
    }

    for (bid, blk) in func.blocks.iter_enumerated() {
        if !reachable[bid.index()] {
            stats.eliminated += 1 + blk.insts.len();
        }
    }

    compact_func(func, Some(&reachable));
    stats
}

/// Replaces trivial block parameters whose non-self incoming values from reachable predecessors
/// all resolve to a single dominating SSA value (exposing loop-invariant outer values to LICM,
/// GVN, and range analysis).
fn simplify_trivial_params(func: &mut Func) -> usize {
    let dom = DomTree::compute(func);
    let mut inst_block = vec![None; func.insts.len()];
    for &bid in dom.rpo() {
        for &iid in &func.blocks[bid].insts {
            inst_block[iid.index()] = Some(bid);
        }
    }
    let mut in_edges: Vec<Vec<Vec<ValueId>>> = vec![Vec::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        func.blocks[bid]
            .term
            .visit_edges(|dst, args| in_edges[dst.index()].push(args.to_vec()));
    }
    let def_block = |v: ValueId| -> Option<BlockId> {
        match func.values[v].def {
            Def::Param(b, _) => Some(b),
            Def::Inst(iid) => inst_block[iid.index()],
        }
    };

    let mut repls: HashMap<ValueId, ValueId> = HashMap::new();
    let mut changed = true;
    while core::mem::take(&mut changed) {
        for &bid in dom.rpo() {
            let edges = &in_edges[bid.index()];
            if edges.is_empty() {
                continue;
            }
            for (idx, &param) in func.blocks[bid].params.iter().enumerate() {
                if repls.contains_key(&param) {
                    continue;
                }
                let mut unique: Option<ValueId> = None;
                let mut conflict = false;
                for args in edges {
                    let Some(&raw_arg) = args.get(idx) else {
                        conflict = true;
                        break;
                    };
                    let arg = resolve_root(raw_arg, &repls);
                    if arg == param {
                        continue;
                    }
                    match unique {
                        None => unique = Some(arg),
                        Some(prev) if prev == arg => {}
                        Some(_) => {
                            conflict = true;
                            break;
                        }
                    }
                }
                if conflict {
                    continue;
                }
                if let Some(cand) = unique
                    && func.values[cand].repr == func.values[param].repr
                    && let Some(cand_blk) = def_block(cand)
                    && cand_blk != bid
                    && dom.dominates(cand_blk, bid)
                {
                    repls.insert(param, cand);
                    changed = true;
                }
            }
        }
    }
    if repls.is_empty() {
        return 0;
    }
    let count = repls.len();
    replace_uses(func, &repls);
    count
}

fn compute_liveness(func: &Func, dom: &DomTree) -> (Vec<bool>, Vec<bool>) {
    let mut in_edges: Vec<Vec<&[ValueId]>> = vec![Vec::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        func.blocks[bid]
            .term
            .visit_edges(|dst, args| in_edges[dst.index()].push(args));
    }
    let mut state = Liveness::new(func);
    for &bid in dom.rpo() {
        let blk = &func.blocks[bid];
        match blk.term {
            Terminator::Branch { cond: v, .. }
            | Terminator::Switch { discr: v, .. }
            | Terminator::Return(v) => state.mark_val(v),
            Terminator::Deopt { fs, .. } => state.mark_fs(fs),
            Terminator::Jump { .. } => {}
        }
        for &iid in &blk.insts {
            let eff = func.insts[iid].op.effects();
            if !eff.writes.is_empty() || eff.can_gc || eff.can_throw || eff.can_deopt {
                state.mark_inst(func, iid);
            }
        }
    }
    state.propagate(func, &in_edges);
    (state.live_inst, state.live_val)
}

fn filter_args(args: &mut Vec<ValueId>, mask: &[bool]) {
    if mask.iter().all(|&keep| keep) {
        return;
    }
    let mut idx = 0usize;
    args.retain(|_| {
        let keep = mask.get(idx).copied().unwrap_or(true);
        idx += 1;
        keep
    });
}

fn prune_term_edge_args(term: &mut Terminator, keep_params: &[Vec<bool>]) {
    match term {
        Terminator::Jump { target, args } => filter_args(args, &keep_params[target.index()]),
        Terminator::Branch {
            then_target,
            then_args,
            else_target,
            else_args,
            ..
        } => {
            filter_args(then_args, &keep_params[then_target.index()]);
            filter_args(else_args, &keep_params[else_target.index()]);
        }
        Terminator::Switch {
            cases,
            default_target,
            default_args,
            ..
        } => {
            for (_, target, args) in cases {
                filter_args(args, &keep_params[target.index()]);
            }
            filter_args(default_args, &keep_params[default_target.index()]);
        }
        Terminator::Return(_) | Terminator::Deopt { .. } => {}
    }
}
