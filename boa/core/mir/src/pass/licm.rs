//! Natural loop detection and loop-invariant code motion (LICM) pass.
//!
//! Identifies natural loops via the dominator tree, processes nested loops inner-to-outer,
//! lazily reuses or creates dedicated preheaders, and hoists invariant pure ops, alias-safe
//! reads, and back-edge-dominating guards with pre-loop `FrameState` substitution.

use std::collections::{HashMap, HashSet};

use crate::effects::{AliasKinds, AliasSet};
use crate::index::{BlockId, FsId, InstId, ValueId};
use crate::ir::{Block, Def, FsValue, Func, Op, Terminator, ValueData};
use crate::pass::PassStats;
use crate::verify::DomTree;

enum HoistKind {
    Pure,
    Read,
    Guard,
}

struct LoopState {
    header: BlockId,
    back_edges: Vec<BlockId>,
    outside_preds: Vec<BlockId>,
    in_loop: Vec<bool>,
    inst_block: Vec<Option<BlockId>>,
    writes_any: bool,
    write_sets: Vec<AliasSet>,
    preheader: Option<BlockId>,
    preheader_fs: Option<FsId>,
    header_synth_fs: Option<FsId>,
}

impl LoopState {
    fn val_in_loop(&self, func: &Func, val: ValueId) -> bool {
        match func.values[val].def {
            Def::Param(bid, _) => self.in_loop.get(bid.index()).copied().unwrap_or(false),
            Def::Inst(iid) => self.inst_block[iid.index()]
                .and_then(|b| self.in_loop.get(b.index()).copied())
                .unwrap_or(false),
        }
    }

    fn is_fs_invariant(&self, func: &Func, root: FsId) -> bool {
        self.check_fs_values(func, root, false)
    }

    fn is_fs_header_substitutable(&self, func: &Func, root: FsId) -> bool {
        self.check_fs_values(func, root, true)
    }

    fn check_fs_values(&self, func: &Func, root: FsId, allow_header_params: bool) -> bool {
        let hdr_params = &func.blocks[self.header].params;
        let (mut seen_fs, mut seen_alloc, mut work) = (Vec::new(), Vec::new(), Vec::new());
        let mut cur = Some(root);
        while let Some(fid) = cur.filter(|id| !seen_fs.contains(id)) {
            let Some(fs) = func.frame_states.get(fid) else {
                return false;
            };
            seen_fs.push(fid);
            fs.visit_values(|fv| work.push(fv));
            while let Some(fv) = work.pop() {
                match fv {
                    FsValue::Value(v) if self.val_in_loop(func, v) => {
                        if !(allow_header_params && hdr_params.contains(&v)) {
                            return false;
                        }
                    }
                    FsValue::Materialize(aid) if !seen_alloc.contains(&aid) => {
                        seen_alloc.push(aid);
                        if let Some(obj) = func.allocations.get(aid) {
                            obj.visit_values(|v| work.push(v));
                        }
                    }
                    FsValue::Value(_)
                    | FsValue::Materialize(_)
                    | FsValue::Const(_)
                    | FsValue::Undefined
                    | FsValue::OptimizedOut => {}
                }
            }
            cur = fs.outer;
        }
        true
    }

    fn scan_header_synth_fs(&self, func: &Func) -> Option<FsId> {
        for &iid in &func.blocks[self.header].insts {
            let inst = &func.insts[iid];
            let eff = inst.op.effects();
            let barrier = !eff.writes.is_empty() || eff.can_gc || eff.can_throw;
            if let Some(fs) = inst
                .fs
                .filter(|&f| self.is_fs_header_substitutable(func, f))
            {
                return Some(fs);
            }
            if barrier {
                break;
            }
        }
        None
    }

    fn materialize_preheader_fs(&mut self, func: &mut Func, ph: BlockId) -> Option<FsId> {
        if let Some(fs) = self.preheader_fs {
            return Some(fs);
        }
        let hdr_fs = self.header_synth_fs?;
        let args = match &func.blocks[ph].term {
            Terminator::Jump { target, args } if *target == self.header => args.clone(),
            _ => return None,
        };
        let hdr_params = func.blocks[self.header].params.clone();
        if args.len() != hdr_params.len() || args.iter().any(|&a| self.val_in_loop(func, a)) {
            return None;
        }
        let map: HashMap<ValueId, ValueId> = hdr_params.into_iter().zip(args).collect();
        let synth = clone_fs_substituting(func, hdr_fs, &map);
        self.preheader_fs = Some(synth);
        Some(synth)
    }

    fn scan_safe_fs(&self, func: &Func, bid: BlockId, from_end: bool) -> Option<FsId> {
        let insts = &func.blocks[bid].insts;
        let len = insts.len();
        for step in 0..len {
            let iid = insts[if from_end { len - 1 - step } else { step }];
            let inst = &func.insts[iid];
            let eff = inst.op.effects();
            let barrier = !eff.writes.is_empty() || eff.can_gc || eff.can_throw;
            if from_end && barrier {
                break;
            }
            if let Some(fs) = inst.fs.filter(|&f| self.is_fs_invariant(func, f)) {
                return Some(fs);
            }
            if barrier {
                break;
            }
        }
        None
    }

    fn can_hoist(
        &self,
        func: &Func,
        dom: &DomTree,
        bid: BlockId,
        iid: InstId,
        guarded: &(HashSet<ValueId>, bool),
    ) -> Option<HoistKind> {
        let op = &func.insts[iid].op;
        let mut all_out = !matches!(op, Op::LoadFrameReg(_));
        op.visit_operands(|v| all_out &= !self.val_in_loop(func, v));
        if !all_out {
            return None;
        }
        let eff = op.effects();
        if eff.is_pure() {
            return Some(HoistKind::Pure);
        }
        let global = AliasSet::from_kinds(AliasKinds::GLOBAL);
        let writes_conflict = !eff.reads.is_empty()
            && (self.writes_any || self.write_sets.iter().any(|w| eff.reads.intersects(w)));
        if !eff.writes.is_empty()
            || eff.can_gc
            || eff.can_throw
            || writes_conflict
            || !self.back_edges.iter().all(|&t| dom.dominates(bid, t))
        {
            return None;
        }
        if !eff.can_deopt {
            let mut blocked = guarded.1 && eff.reads.intersects(&global);
            op.visit_operands(|v| blocked |= guarded.0.contains(&v));
            return (!blocked).then_some(HoistKind::Read);
        }
        (self.preheader_fs.is_some() || self.header_synth_fs.is_some()).then_some(HoistKind::Guard)
    }
}

/// Hoists loop-invariant pure ops, alias-safe reads, and back-edge-dominating guards
/// out of every natural loop into a dedicated preheader block.
pub fn licm(func: &mut Func) -> PassStats {
    let mut stats = PassStats::default();
    if func.blocks.get(func.entry).is_none() {
        return stats;
    }
    for header in find_loop_headers_inner_first(func) {
        hoist_loop(func, header, &mut stats);
    }
    stats
}

fn find_loop_headers_inner_first(func: &Func) -> Vec<BlockId> {
    let dom = DomTree::compute(func);
    let preds = build_preds(func, &dom);
    let mut rpo_pos = vec![0usize; func.blocks.len()];
    for (idx, &bid) in dom.rpo().iter().enumerate() {
        rpo_pos[bid.index()] = idx;
    }
    let mut back_edges: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
    for &bid in dom.rpo() {
        func.blocks[bid].term.visit_edges(|dst, _| {
            if dom.dominates(dst, bid) {
                back_edges.entry(dst).or_default().push(bid);
            }
        });
    }
    let mut loops: Vec<(BlockId, usize, usize)> = back_edges
        .into_iter()
        .map(|(h, tails)| {
            let size = collect_loop_body(h, &tails, &preds, func.blocks.len())
                .into_iter()
                .filter(|&b| b)
                .count();
            (h, size, rpo_pos[h.index()])
        })
        .collect();
    loops.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)));
    loops.into_iter().map(|(h, _, _)| h).collect()
}

fn build_preds(func: &Func, dom: &DomTree) -> Vec<Vec<BlockId>> {
    let mut preds = vec![Vec::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        func.blocks[bid].term.visit_edges(|dst, _| {
            let list = &mut preds[dst.index()];
            if !list.contains(&bid) {
                list.push(bid);
            }
        });
    }
    preds
}

fn collect_loop_body(
    header: BlockId,
    back_edges: &[BlockId],
    preds: &[Vec<BlockId>],
    n: usize,
) -> Vec<bool> {
    let (mut in_loop, mut work) = (vec![false; n], Vec::new());
    in_loop[header.index()] = true;
    for &tail in back_edges {
        if !core::mem::replace(&mut in_loop[tail.index()], true) {
            work.push(tail);
        }
    }
    while let Some(cur) = work.pop() {
        for &p in &preds[cur.index()] {
            if !core::mem::replace(&mut in_loop[p.index()], true) {
                work.push(p);
            }
        }
    }
    in_loop
}

fn hoist_loop(func: &mut Func, header: BlockId, stats: &mut PassStats) {
    let dom = DomTree::compute(func);
    let Some(mut lp) = build_loop_state(func, &dom, header) else {
        return;
    };
    loop {
        let guarded = collect_loop_guards(func, &dom, &lp.in_loop);
        let mut moved = 0usize;
        for &bid in dom.rpo() {
            if !lp.in_loop[bid.index()] {
                continue;
            }
            let old_insts = func.blocks[bid].insts.clone();
            let mut kept = Vec::with_capacity(old_insts.len());
            for iid in old_insts {
                if let Some(kind) = lp.can_hoist(func, &dom, bid, iid, &guarded) {
                    let ph = if let Some(ph) = lp.preheader {
                        ph
                    } else {
                        let created = create_preheader(func, lp.header, &lp.outside_preds);
                        lp.in_loop.push(false);
                        lp.preheader = Some(created);
                        created
                    };
                    if matches!(kind, HoistKind::Guard) {
                        let Some(fs_id) = lp.materialize_preheader_fs(func, ph) else {
                            kept.push(iid);
                            continue;
                        };
                        func.insts[iid].fs = Some(fs_id);
                    }
                    func.blocks[ph].insts.push(iid);
                    lp.inst_block[iid.index()] = Some(ph);
                    moved += 1;
                } else {
                    kept.push(iid);
                }
            }
            func.blocks[bid].insts = kept;
        }
        stats.simplified += moved;
        if moved == 0 {
            break;
        }
    }
}

fn build_loop_state(func: &Func, dom: &DomTree, header: BlockId) -> Option<LoopState> {
    if !dom.is_reachable(header) {
        return None;
    }
    let preds = build_preds(func, dom);
    let back_edges: Vec<BlockId> = preds[header.index()]
        .iter()
        .copied()
        .filter(|&p| dom.dominates(header, p))
        .collect();
    if back_edges.is_empty() {
        return None;
    }
    let in_loop = collect_loop_body(header, &back_edges, &preds, func.blocks.len());
    let outside_preds: Vec<BlockId> = preds[header.index()]
        .iter()
        .copied()
        .filter(|&p| !in_loop[p.index()])
        .collect();
    if outside_preds.is_empty() {
        return None;
    }
    let (mut writes_any, mut write_sets) = (false, Vec::new());
    for &bid in dom.rpo().iter().filter(|b| in_loop[b.index()]) {
        for &iid in &func.blocks[bid].insts {
            let w = func.insts[iid].op.effects().writes;
            if w == AliasSet::ANY {
                writes_any = true;
            } else if !w.is_empty() && !write_sets.contains(&w) {
                write_sets.push(w);
            }
        }
    }
    let mut inst_block = vec![None; func.insts.len()];
    for (bid, blk) in func.blocks.iter_enumerated() {
        for &iid in &blk.insts {
            inst_block[iid.index()] = Some(bid);
        }
    }
    let preheader = (outside_preds.len() == 1).then(|| outside_preds[0]).filter(
        |&p| matches!(func.blocks[p].term, Terminator::Jump { target, .. } if target == header),
    );
    let mut lp = LoopState {
        header,
        back_edges,
        outside_preds,
        in_loop,
        inst_block,
        writes_any,
        write_sets,
        preheader,
        preheader_fs: None,
        header_synth_fs: None,
    };
    lp.preheader_fs = find_preheader_fs(func, dom, &lp);
    if lp.preheader_fs.is_none() {
        lp.header_synth_fs = lp.scan_header_synth_fs(func);
    }
    Some(lp)
}

fn collect_loop_guards(func: &Func, dom: &DomTree, in_loop: &[bool]) -> (HashSet<ValueId>, bool) {
    let (mut vals, mut global_guard, global) = (
        HashSet::new(),
        false,
        AliasSet::from_kinds(AliasKinds::GLOBAL),
    );
    for &bid in dom.rpo().iter().filter(|b| in_loop[b.index()]) {
        for &iid in &func.blocks[bid].insts {
            let inst = &func.insts[iid];
            let eff = inst.op.effects();
            if inst.result.is_none() && eff.can_deopt {
                let mut had_op = false;
                inst.op.visit_operands(|v| {
                    had_op = true;
                    vals.insert(v);
                });
                global_guard |= !had_op && eff.reads.intersects(&global);
            }
        }
    }
    (vals, global_guard)
}

fn find_preheader_fs(func: &Func, dom: &DomTree, lp: &LoopState) -> Option<FsId> {
    let from_ph = lp.preheader.and_then(|ph| lp.scan_safe_fs(func, ph, true));
    let from_idom = || {
        let idom = dom.idom(lp.header)?;
        let pure_preds = lp.outside_preds.iter().all(|&p| {
            p == idom
                || (dom.idom(p) == Some(idom)
                    && !func.blocks[p].insts.iter().any(|&i| {
                        let e = func.insts[i].op.effects();
                        !e.writes.is_empty() || e.can_gc || e.can_throw
                    }))
        });
        pure_preds
            .then(|| lp.scan_safe_fs(func, idom, true))
            .flatten()
    };
    from_ph
        .or_else(from_idom)
        .or_else(|| lp.scan_safe_fs(func, lp.header, false))
}

fn create_preheader(func: &mut Func, header: BlockId, outside_preds: &[BlockId]) -> BlockId {
    let preheader = func.blocks.push(Block {
        params: Vec::new(),
        insts: Vec::new(),
        term: Terminator::Jump {
            target: header,
            args: Vec::new(),
        },
    });
    let ph_params: Vec<ValueId> = func.blocks[header]
        .params
        .clone()
        .into_iter()
        .enumerate()
        .map(|(idx, p)| {
            let d = func.values[p];
            let p_idx = u16::try_from(idx).expect("header parameter count exceeds u16::MAX");
            func.values.push(ValueData {
                repr: d.repr,
                ty: d.ty,
                def: Def::Param(preheader, p_idx),
            })
        })
        .collect();
    func.blocks[preheader].params.clone_from(&ph_params);
    func.blocks[preheader].term = Terminator::Jump {
        target: header,
        args: ph_params,
    };
    for &pred in outside_preds {
        let patch = |dst: &mut BlockId| {
            if *dst == header {
                *dst = preheader;
            }
        };
        match &mut func.blocks[pred].term {
            Terminator::Jump { target, .. } => patch(target),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                patch(then_target);
                patch(else_target);
            }
            Terminator::Switch {
                cases,
                default_target,
                ..
            } => {
                for (_, target, _) in cases {
                    patch(target);
                }
                patch(default_target);
            }
            Terminator::Return(_) | Terminator::Deopt { .. } => {}
        }
    }
    preheader
}

fn remap_fs_value_subst(func: &mut Func, fv: FsValue, map: &HashMap<ValueId, ValueId>) -> FsValue {
    match fv {
        FsValue::Value(v) => FsValue::Value(map.get(&v).copied().unwrap_or(v)),
        FsValue::Materialize(aid) => {
            let mut obj = func.allocations[aid].clone();
            let mut changed = false;
            if let Some(ex) = obj.existing {
                let next = remap_fs_value_subst(func, ex, map);
                if next != ex {
                    obj.existing = Some(next);
                    changed = true;
                }
            }
            for i in 0..obj.fields.len() {
                let cur = obj.fields[i];
                let next = remap_fs_value_subst(func, cur, map);
                if next != cur {
                    obj.fields[i] = next;
                    changed = true;
                }
            }
            if changed {
                FsValue::Materialize(func.allocations.push(obj))
            } else {
                FsValue::Materialize(aid)
            }
        }
        FsValue::Const(_) | FsValue::Undefined | FsValue::OptimizedOut => fv,
    }
}

fn clone_fs_substituting(func: &mut Func, fs_id: FsId, map: &HashMap<ValueId, ValueId>) -> FsId {
    let new_outer = func.frame_states[fs_id]
        .outer
        .map(|o| clone_fs_substituting(func, o, map));
    let mut cloned = func.frame_states[fs_id].clone();
    cloned.outer = new_outer;
    cloned.this = remap_fs_value_subst(func, cloned.this, map);
    cloned.context = remap_fs_value_subst(func, cloned.context, map);
    for a in &mut cloned.args {
        *a = remap_fs_value_subst(func, *a, map);
    }
    for r in &mut cloned.registers {
        *r = remap_fs_value_subst(func, *r, map);
    }
    func.frame_states.push(cloned)
}
