//! Escape analysis, scalar replacement of aggregates (SRA), young-object write-barrier
//! elimination, and intra-block load forwarding / dead-store elimination.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::effects::{AliasKinds, AliasSet};
use crate::index::{AllocId, BlockId, FsId, HeapRef, Idx, InstId, ValueId};
use crate::ir::{
    ConstVal, Def, FieldKind, FsValue, Func, Op, Repr, Terminator, TypeSet, TypedArrayKind,
    VirtualObject,
};
use crate::pass::PassStats;
use crate::pass::dce::dce;
use crate::pass::loop_sra::run_loop_phi_sra_once;
use crate::pass::merge_sra::run_merge_phi_sra_once;
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root};
use crate::verify::DomTree;

type FieldKey = (ValueId, FieldKind, u32);
type FsPatch = (Result<InstId, BlockId>, FsId, Vec<FsValue>);

#[derive(Clone, Copy)]
struct AllocCand {
    obj: ValueId,
    alloc_iid: InstId,
    alloc_blk: BlockId,
    shape: HeapRef,
    words: u16,
}

enum SraOp {
    LoadFixed(u32, Repr),
    StoreFixed(u32, ValueId),
    MatchingGuardShape,
    TestShape(bool),
    Escaping,
}

struct EscapeInfo {
    uses: HashSet<BlockId>,
    tree: HashSet<BlockId>,
    stores_local: bool,
    offsets: Vec<u32>,
}

struct SraPlan {
    remove: HashSet<InstId>,
    repls: HashMap<ValueId, ValueId>,
    rewrites: Vec<(InstId, Op)>,
    patches: Vec<FsPatch>,
}

/// Performs iterative escape analysis with scalar replacement (including nested virtual objects
/// and loop-carried phis), young-object write-barrier elimination, and dominator-scoped load
/// forwarding / intra-block dead-store elimination.
pub fn escape_and_forward(func: &mut Func) -> PassStats {
    if func.blocks.get(func.entry).is_none() {
        return PassStats::default();
    }
    let mut sra = PassStats::default();
    for _ in 0..8 {
        let single = run_scalar_replacement(func);
        let merge_phi = run_merge_phi_sra_once(func);
        let loop_phi = run_loop_phi_sra_once(func);
        sra.simplified += single.simplified + merge_phi.simplified + loop_phi.simplified;
        sra.eliminated += single.eliminated + merge_phi.eliminated + loop_phi.eliminated;
        if !single.is_changed() && !merge_phi.is_changed() && !loop_phi.is_changed() {
            break;
        }
        if merge_phi.is_changed() || loop_phi.is_changed() {
            // Drop unused scalarized field phis immediately so nested allocations (e.g. `Vec3`
            // stored inside an eliminated `HitInfo`) become dead and scalar-replaceable next round.
            let _ = dce(func);
        }
    }
    let dom = DomTree::compute(func);
    let wb = eliminate_young_write_barriers(func, &dom);
    let fwd = forward_and_dse(func, &dom);
    PassStats {
        simplified: sra.simplified + wb + fwd.simplified,
        eliminated: sra.eliminated + fwd.eliminated,
    }
}

impl AllocCand {
    fn classify(self, op: &Op) -> SraOp {
        if let Op::LoadField(o, FieldKind::Fixed, off, repr) = *op
            && o == self.obj
        {
            SraOp::LoadFixed(off, repr)
        } else if let Op::StoreField(o, FieldKind::Fixed, off, val, _) = *op
            && o == self.obj
            && val != self.obj
        {
            SraOp::StoreFixed(off, val)
        } else if let Op::GuardShape(o, s) = *op
            && o == self.obj
            && s == self.shape
        {
            SraOp::MatchingGuardShape
        } else if let Op::GuardObject(o) | Op::GuardNotRc(o) = *op
            && o == self.obj
        {
            SraOp::MatchingGuardShape
        } else if let Op::TestShape(o, s) = *op
            && o == self.obj
        {
            SraOp::TestShape(s == self.shape)
        } else if let Op::TestNotRc(o) = *op
            && o == self.obj
        {
            SraOp::TestShape(true)
        } else {
            SraOp::Escaping
        }
    }

    fn analyze(self, func: &Func, dom: &DomTree, in_edges: &[usize]) -> Option<EscapeInfo> {
        let (mut uses, mut stores, mut offsets) = (
            HashSet::from([self.alloc_blk]),
            HashSet::new(),
            BTreeSet::new(),
        );
        for (bid, blk) in func.blocks.iter_enumerated() {
            let mut used_here = false;
            for &iid in &blk.insts {
                if iid == self.alloc_iid {
                    continue;
                }
                let inst = &func.insts[iid];
                let mut hits = false;
                inst.op.visit_operands(|v| hits |= v == self.obj);
                if hits {
                    match self.classify(&inst.op) {
                        SraOp::LoadFixed(_, _)
                        | SraOp::MatchingGuardShape
                        | SraOp::TestShape(_) => used_here = true,
                        SraOp::StoreFixed(off, _) => {
                            used_here = true;
                            stores.insert(bid);
                            offsets.insert(off);
                        }
                        SraOp::Escaping => return None,
                    }
                }
                used_here |= inst
                    .fs
                    .is_some_and(|fs| fs_mentions_val(func, fs, self.obj));
            }
            let mut term_esc = false;
            blk.term.visit_operands(|v| term_esc |= v == self.obj);
            if term_esc {
                return None;
            }
            if let Terminator::Deopt { fs, .. } = blk.term {
                used_here |= fs_mentions_val(func, fs, self.obj);
            }
            if used_here {
                if !dom.dominates(self.alloc_blk, bid) {
                    return None;
                }
                uses.insert(bid);
            }
        }
        let stores_local = stores.iter().all(|&b| b == self.alloc_blk);
        let mut tree = HashSet::new();
        if !stores_local {
            tree.insert(self.alloc_blk);
            for &bid in &uses {
                let mut cur = bid;
                while cur != self.alloc_blk {
                    if in_edges[cur.index()] != 1 {
                        return None;
                    }
                    tree.insert(cur);
                    cur = dom.idom(cur)?;
                }
            }
        }
        Some(EscapeInfo {
            uses,
            tree,
            stores_local,
            offsets: offsets.into_iter().collect(),
        })
    }

    fn plan_sra(
        self,
        func: &Func,
        children: &[Vec<BlockId>],
        info: &EscapeInfo,
    ) -> Option<SraPlan> {
        let mut plan = SraPlan {
            remove: HashSet::from([self.alloc_iid]),
            repls: HashMap::new(),
            rewrites: Vec::new(),
            patches: Vec::new(),
        };
        let mut slots = BTreeMap::new();
        self.sim_block(
            func,
            self.alloc_blk,
            true,
            &info.offsets,
            &mut slots,
            &mut plan,
        )?;
        let mut stack: Vec<(BlockId, BTreeMap<u32, FsValue>)> = if info.stores_local {
            info.uses
                .iter()
                .copied()
                .filter(|&b| b != self.alloc_blk)
                .map(|b| (b, slots.clone()))
                .collect()
        } else {
            children[self.alloc_blk.index()]
                .iter()
                .rev()
                .filter(|b| info.tree.contains(b))
                .map(|&c| (c, slots.clone()))
                .collect()
        };
        while let Some((bid, mut cur)) = stack.pop() {
            self.sim_block(func, bid, false, &info.offsets, &mut cur, &mut plan)?;
            if !info.stores_local {
                for &c in children[bid.index()].iter().rev() {
                    if info.tree.contains(&c) {
                        stack.push((c, cur.clone()));
                    }
                }
            }
        }
        Some(plan)
    }

    fn sim_block(
        self,
        func: &Func,
        bid: BlockId,
        after_alloc: bool,
        offsets: &[u32],
        slots: &mut BTreeMap<u32, FsValue>,
        plan: &mut SraPlan,
    ) -> Option<()> {
        let mut push_fs =
            |site: Result<InstId, BlockId>, fs_id: FsId, s: &BTreeMap<u32, FsValue>| {
                if fs_mentions_val(func, fs_id, self.obj) {
                    let fields = offsets
                        .iter()
                        .map(|o| s.get(o).copied().unwrap_or(FsValue::Undefined))
                        .collect();
                    plan.patches.push((site, fs_id, fields));
                }
            };
        let start = if after_alloc {
            func.blocks[bid]
                .insts
                .iter()
                .position(|&id| id == self.alloc_iid)
                .map_or(func.blocks[bid].insts.len(), |p| p + 1)
        } else {
            0
        };
        for &iid in &func.blocks[bid].insts[start..] {
            let inst = &func.insts[iid];
            match self.classify(&inst.op) {
                SraOp::StoreFixed(off, val) => {
                    slots.insert(off, FsValue::Value(resolve_root(val, &plan.repls)));
                    plan.remove.insert(iid);
                }
                SraOp::LoadFixed(off, repr) => {
                    let Some(&FsValue::Value(v)) = slots.get(&off) else {
                        return None;
                    };
                    if func.values[v].repr != repr {
                        return None;
                    }
                    if let Some(res) = inst.result {
                        plan.repls.insert(res, v);
                    }
                    plan.remove.insert(iid);
                }
                SraOp::MatchingGuardShape => {
                    plan.remove.insert(iid);
                }
                SraOp::TestShape(matched) => {
                    plan.rewrites
                        .push((iid, Op::Const(ConstVal::Bool(matched))));
                }
                SraOp::Escaping => {
                    if let Some(fs_id) = inst.fs {
                        push_fs(Ok(iid), fs_id, slots);
                    }
                }
            }
        }
        if let Terminator::Deopt { fs, .. } = func.blocks[bid].term {
            push_fs(Err(bid), fs, slots);
        }
        Some(())
    }
}

fn run_scalar_replacement(func: &mut Func) -> PassStats {
    let (mut stats, dom, n) = (
        PassStats::default(),
        DomTree::compute(func),
        func.blocks.len(),
    );
    let (mut children, mut in_edges, mut cands) =
        (vec![Vec::new(); n], vec![0usize; n], Vec::new());
    for &bid in dom.rpo() {
        if let Some(p) = dom.idom(bid) {
            children[p.index()].push(bid);
        }
        func.blocks[bid]
            .term
            .visit_edges(|dst, _| in_edges[dst.index()] += 1);
        for &iid in &func.blocks[bid].insts {
            if let Op::Allocate(shape, words) = func.insts[iid].op
                && let Some(obj) = func.insts[iid].result
            {
                cands.push(AllocCand {
                    obj,
                    alloc_iid: iid,
                    alloc_blk: bid,
                    shape,
                    words,
                });
            }
        }
    }
    for cand in cands {
        if let Some(info) = cand.analyze(func, &dom, &in_edges)
            && let Some(plan) = cand.plan_sra(func, &children, &info)
        {
            commit_sra(func, cand, &info.offsets, plan, &mut stats);
        }
    }
    if stats.eliminated > 0 {
        compact_func(func, None);
    }
    stats
}

fn commit_sra(
    func: &mut Func,
    cand: AllocCand,
    field_offsets: &[u32],
    plan: SraPlan,
    stats: &mut PassStats,
) {
    for (site, orig_fs, fields) in plan.patches {
        let aid = func.allocations.push(VirtualObject {
            shape: cand.shape,
            words: cand.words,
            field_offsets: field_offsets.to_vec(),
            fields,
            existing: None,
        });
        let new_fs = clone_fs_replacing(func, orig_fs, cand.obj, FsValue::Materialize(aid));
        match site {
            Ok(iid) => func.insts[iid].fs = Some(new_fs),
            Err(bid) => {
                if let Terminator::Deopt { ref mut fs, .. } = func.blocks[bid].term {
                    *fs = new_fs;
                }
            }
        }
        stats.simplified += 1;
    }
    for (iid, op) in plan.rewrites {
        func.insts[iid].op = op;
        stats.simplified += 1;
    }
    replace_uses(func, &plan.repls);
    for b_idx in 0..func.blocks.len() {
        let blk = &mut func.blocks[BlockId::from_index(b_idx)];
        let before = blk.insts.len();
        blk.insts.retain(|iid| !plan.remove.contains(iid));
        stats.eliminated += before - blk.insts.len();
    }
}

pub(crate) fn clone_fs_replacing(
    func: &mut Func,
    fs_id: FsId,
    target: ValueId,
    repl: FsValue,
) -> FsId {
    let mut alloc_cache = HashMap::new();
    clone_fs_replacing_rec(func, fs_id, target, repl, &mut alloc_cache)
}

fn clone_fs_replacing_rec(
    func: &mut Func,
    fs_id: FsId,
    target: ValueId,
    repl: FsValue,
    alloc_cache: &mut HashMap<AllocId, AllocId>,
) -> FsId {
    if !fs_mentions_val(func, fs_id, target) {
        return fs_id;
    }
    let new_outer = func.frame_states[fs_id]
        .outer
        .map(|o| clone_fs_replacing_rec(func, o, target, repl, alloc_cache));
    let mut cloned = func.frame_states[fs_id].clone();
    cloned.outer = new_outer;
    cloned.this = replace_fs_val_rec(func, cloned.this, target, repl, alloc_cache);
    cloned.context = replace_fs_val_rec(func, cloned.context, target, repl, alloc_cache);
    for a in &mut cloned.args {
        *a = replace_fs_val_rec(func, *a, target, repl, alloc_cache);
    }
    for r in &mut cloned.registers {
        *r = replace_fs_val_rec(func, *r, target, repl, alloc_cache);
    }
    func.frame_states.push(cloned)
}

fn replace_fs_val_rec(
    func: &mut Func,
    fv: FsValue,
    target: ValueId,
    repl: FsValue,
    alloc_cache: &mut HashMap<AllocId, AllocId>,
) -> FsValue {
    match fv {
        FsValue::Value(v) if v == target => repl,
        FsValue::Materialize(aid) => {
            if let Some(&mapped) = alloc_cache.get(&aid) {
                return FsValue::Materialize(mapped);
            }
            let mut obj = func.allocations[aid].clone();
            let mut changed = false;
            if let Some(ex) = obj.existing {
                let next = replace_fs_val_rec(func, ex, target, repl, alloc_cache);
                if next != ex {
                    obj.existing = Some(next);
                    changed = true;
                }
            }
            for i in 0..obj.fields.len() {
                let cur = obj.fields[i];
                let next = replace_fs_val_rec(func, cur, target, repl, alloc_cache);
                if next != cur {
                    obj.fields[i] = next;
                    changed = true;
                }
            }
            let out_aid = if changed {
                func.allocations.push(obj)
            } else {
                aid
            };
            alloc_cache.insert(aid, out_aid);
            FsValue::Materialize(out_aid)
        }
        FsValue::Value(_) | FsValue::Const(_) | FsValue::Undefined | FsValue::OptimizedOut => fv,
    }
}

pub(crate) fn fs_mentions_val(func: &Func, root: FsId, target: ValueId) -> bool {
    let (mut seen_fs, mut seen_alloc, mut work) = (Vec::new(), Vec::new(), Vec::new());
    let mut cur = Some(root);
    while let Some(fid) = cur.filter(|id| !seen_fs.contains(id)) {
        let Some(fs) = func.frame_states.get(fid) else {
            break;
        };
        seen_fs.push(fid);
        fs.visit_values(|fv| work.push(fv));
        while let Some(fv) = work.pop() {
            match fv {
                FsValue::Value(v) if v == target => return true,
                FsValue::Materialize(aid) if !seen_alloc.contains(&aid) => {
                    seen_alloc.push(aid);
                    if let Some(o) = func.allocations.get(aid) {
                        o.visit_values(|v| work.push(v));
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
    false
}

fn eliminate_young_write_barriers(func: &mut Func, dom: &DomTree) -> usize {
    let mut simplified = 0usize;
    let n = func.blocks.len();
    let mut reach_preds = vec![0usize; n];
    let mut single_pred = vec![None; n];
    for &bid in dom.rpo() {
        func.blocks[bid].term.visit_edges(|dst, _| {
            let idx = dst.index();
            reach_preds[idx] += 1;
            single_pred[idx] = Some(bid);
        });
    }
    let mut exit_young: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    for &bid in dom.rpo() {
        let mut young: HashSet<ValueId> = if reach_preds[bid.index()] == 1
            && let Some(pred) = single_pred[bid.index()]
        {
            exit_young[pred.index()].clone()
        } else {
            HashSet::new()
        };
        for &iid in &func.blocks[bid].insts {
            let can_gc = func.insts[iid].op.effects().can_gc;
            match func.insts[iid].op {
                Op::Allocate(_, _) | Op::AllocElements(_, _) => {
                    young.clear();
                    young.extend(func.insts[iid].result);
                }
                Op::StoreField(o, kind, off, val, true) => {
                    let ty = func.values[val].ty;
                    let is_raw_const = matches!(
                        func.values[val].def,
                        Def::Inst(def_id) if matches!(func.insts[def_id].op, Op::Const(ConstVal::Raw(_)))
                    );
                    let non_young = is_raw_const
                        || (!ty.is_empty()
                            && !ty.contains(TypeSet::OBJECT)
                            && !ty.contains(TypeSet::STRING));
                    let young_ok =
                        matches!(kind, FieldKind::Fixed | FieldKind::Context) && young.contains(&o);
                    if non_young || young_ok {
                        func.insts[iid].op = Op::StoreField(o, kind, off, val, false);
                        simplified += 1;
                    }
                }
                Op::StoreElement(o, idx, val, true) => {
                    let ty = func.values[val].ty;
                    let is_raw_const = matches!(
                        func.values[val].def,
                        Def::Inst(def_id) if matches!(func.insts[def_id].op, Op::Const(ConstVal::Raw(_)))
                    );
                    let non_young = is_raw_const
                        || (!ty.is_empty()
                            && !ty.contains(TypeSet::OBJECT)
                            && !ty.contains(TypeSet::STRING));
                    if non_young || young.contains(&o) {
                        func.insts[iid].op = Op::StoreElement(o, idx, val, false);
                        simplified += 1;
                    }
                }
                _ if can_gc => young.clear(),
                _ => {}
            }
        }
        exit_young[bid.index()] = young;
    }
    simplified
}

type KnownFieldMap = HashMap<FieldKey, (ValueId, AliasSet)>;
type KnownTypedMap = HashMap<(ValueId, ValueId, TypedArrayKind), ValueId>;

fn forward_and_dse(func: &mut Func, dom: &DomTree) -> PassStats {
    let n = func.blocks.len();
    let (mut children, mut pred_count) = (vec![Vec::new(); n], vec![0usize; n]);
    for &bid in dom.rpo() {
        if let Some(p) = dom.idom(bid) {
            children[p.index()].push(bid);
        }
        func.blocks[bid]
            .term
            .visit_edges(|dst, _| pred_count[dst.index()] += 1);
    }
    let (mut stats, mut repls) = (PassStats::default(), HashMap::new());
    let mut stack: Vec<(BlockId, KnownFieldMap, KnownTypedMap)> =
        vec![(func.entry, HashMap::new(), HashMap::new())];
    while let Some((bid, mut known, mut known_typed)) = stack.pop() {
        if pred_count[bid.index()] != 1 && bid != func.entry {
            known.clear();
            known_typed.clear();
        }
        forward_block(
            func,
            bid,
            &mut known,
            &mut known_typed,
            &mut repls,
            &mut stats,
        );
        for &child in children[bid.index()].iter().rev() {
            if pred_count[child.index()] == 1 {
                stack.push((child, known.clone(), known_typed.clone()));
            } else {
                stack.push((child, HashMap::new(), HashMap::new()));
            }
        }
    }
    if !repls.is_empty() {
        replace_uses(func, &repls);
    }
    if stats.eliminated > 0 {
        compact_func(func, None);
    }
    stats
}

fn forward_block(
    func: &mut Func,
    bid: BlockId,
    known: &mut KnownFieldMap,
    known_typed: &mut KnownTypedMap,
    repls: &mut HashMap<ValueId, ValueId>,
    stats: &mut PassStats,
) {
    let typed_alias = AliasSet::from_kinds(AliasKinds::TYPED_DATA);
    let old = func.blocks[bid].insts.clone();
    let mut kept: Vec<Option<InstId>> = Vec::with_capacity(old.len());
    let mut pending: HashMap<FieldKey, (usize, AliasSet)> = HashMap::new();
    for iid in old {
        let inst = &func.insts[iid];
        let eff = inst.op.effects();
        if let Op::LoadField(obj, kind, off, repr) = inst.op {
            let key = (resolve_root(obj, repls), kind, off);
            if let Some(&(val, _)) = known.get(&key)
                && func.values[val].repr == repr
            {
                if let Some(res) = inst.result {
                    repls.insert(res, val);
                }
                stats.eliminated += 1;
                continue;
            }
            pending.retain(|_, (_, wa)| !eff.reads.intersects(wa));
            if let Some(res) = inst.result {
                known.insert(key, (res, eff.reads));
            }
            kept.push(Some(iid));
            continue;
        }
        if let Op::LoadTypedRaw(ptr, idx, kind) = inst.op {
            let tkey = (resolve_root(ptr, repls), resolve_root(idx, repls), kind);
            if let Some(&val) = known_typed.get(&tkey)
                && let Some(res) = inst.result
                && func.values[val].repr == func.values[res].repr
            {
                repls.insert(res, val);
                stats.eliminated += 1;
                continue;
            }
            pending.retain(|_, (_, wa)| !eff.reads.intersects(wa));
            if let Some(res) = inst.result {
                known_typed.insert(tkey, res);
            }
            kept.push(Some(iid));
            continue;
        }
        if eff.can_deopt || eff.can_throw || eff.can_gc {
            pending.clear();
        } else if !eff.reads.is_empty() {
            pending.retain(|_, (_, wa)| !eff.reads.intersects(wa));
        }
        if let Op::StoreField(obj, kind, off, val, _) = inst.op {
            let key = (resolve_root(obj, repls), kind, off);
            if let Some((prev, _)) = pending.remove(&key) {
                kept[prev] = None;
                stats.eliminated += 1;
            }
            known.retain(|_, (_, ka)| !eff.writes.intersects(ka));
            known.insert(key, (resolve_root(val, repls), eff.writes));
            pending.insert(key, (kept.len(), eff.writes));
            kept.push(Some(iid));
            continue;
        }
        if let Op::StoreTypedRaw(ptr, idx, val, kind) = inst.op {
            known_typed.clear();
            // Only lossless-width kinds can forward the stored register directly to a load.
            if matches!(kind, TypedArrayKind::Float64 | TypedArrayKind::Int32) {
                let tkey = (resolve_root(ptr, repls), resolve_root(idx, repls), kind);
                known_typed.insert(tkey, resolve_root(val, repls));
            }
            known.retain(|_, (_, ka)| !eff.writes.intersects(ka));
            kept.push(Some(iid));
            continue;
        }
        if !eff.writes.is_empty() {
            known.retain(|_, (_, ka)| !eff.writes.intersects(ka));
            if eff.writes.intersects(&typed_alias) {
                known_typed.clear();
            }
        }
        kept.push(Some(iid));
    }
    func.blocks[bid].insts = kept.into_iter().flatten().collect();
}
