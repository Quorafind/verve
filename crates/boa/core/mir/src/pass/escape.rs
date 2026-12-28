//! Escape analysis, scalar replacement of aggregates (SRA), young-object write-barrier
//! elimination, and intra-block load forwarding / dead-store elimination.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::effects::{AliasKinds, AliasSet};
use crate::index::{AllocId, BlockId, FsId, HeapRef, Idx, InstId, ValueId};
use crate::ir::{
    ConstVal, Def, FieldKind, FsValue, Func, Inst, Op, Repr, Terminator, TypeSet, TypedArrayKind,
    ValueData, VirtualObject,
};
use crate::pass::PassStats;
use crate::pass::dce::dce;
use crate::pass::loop_sra::run_loop_phi_sra_once;
use crate::pass::merge_sra::run_merge_phi_sra_once;
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root};
use crate::verify::DomTree;

type FieldKey = (ValueId, FieldKind, u32);
type FsPatch = (Result<InstId, BlockId>, FsId, Vec<PlanVal>);

/// Maximum blocks in an acyclic multi-block SRA region for a single allocation.
const MAX_SRA_REGION_BLOCKS: usize = 64;
/// Maximum field phis inserted for a single allocation across acyclic control-flow merges.
const MAX_SRA_FIELD_PHIS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanVal {
    Existing(FsValue),
    Phi(usize),
}

struct FieldPhiSpec {
    blk: BlockId,
    repr: Repr,
    ty: TypeSet,
    incoming: BTreeMap<BlockId, PlanVal>,
}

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
    region: HashSet<BlockId>,
    stores_local: bool,
    offsets: Vec<u32>,
}

struct SraPlan {
    remove: HashSet<InstId>,
    repls: HashMap<ValueId, PlanVal>,
    rewrites: Vec<(InstId, Op)>,
    patches: Vec<FsPatch>,
    phis: Vec<FieldPhiSpec>,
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
        } else if let Op::StoreField(o, FieldKind::Fixed, off, val, _)
        | Op::StoreFieldChecked(o, off, val, _, false) = *op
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

    fn analyze(self, func: &Func, dom: &DomTree, preds: &[Vec<BlockId>]) -> Option<EscapeInfo> {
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
        let mut region = HashSet::new();
        if !stores_local {
            // Ensure `alloc_blk` is not itself a loop header of a cycle dominated by `alloc_blk`,
            // so every execution of `alloc_blk` starts a fresh, non-overlapping object lifetime
            // while still allowing dominated inner sub-loops inside `region` (e.g. `ev` updated
            // across inner capture/bubble loops in `eventBus`).
            if preds[self.alloc_blk.index()]
                .iter()
                .any(|&p| dom.dominates(self.alloc_blk, p))
            {
                return None;
            }
            region.insert(self.alloc_blk);
            let mut work: Vec<BlockId> = uses
                .iter()
                .copied()
                .filter(|&b| b != self.alloc_blk)
                .collect();
            for &b in &work {
                region.insert(b);
            }
            while let Some(cur) = work.pop() {
                let cur_preds = &preds[cur.index()];
                if cur_preds.is_empty() {
                    return None;
                }
                for &p in cur_preds {
                    if !dom.dominates(self.alloc_blk, p) {
                        return None;
                    }
                    if region.insert(p) {
                        if region.len() > MAX_SRA_REGION_BLOCKS {
                            return None;
                        }
                        if p != self.alloc_blk {
                            work.push(p);
                        }
                    }
                }
            }
        }
        Some(EscapeInfo {
            uses,
            region,
            stores_local,
            offsets: offsets.into_iter().collect(),
        })
    }

    fn plan_sra(
        self,
        func: &Func,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        info: &EscapeInfo,
    ) -> Option<SraPlan> {
        let mut plan = SraPlan {
            remove: HashSet::from([self.alloc_iid]),
            repls: HashMap::new(),
            rewrites: Vec::new(),
            patches: Vec::new(),
            phis: Vec::new(),
        };
        let mut slots: BTreeMap<u32, PlanVal> = BTreeMap::new();
        self.sim_block(
            func,
            self.alloc_blk,
            true,
            &info.offsets,
            &mut slots,
            &mut plan,
        )?;
        if info.stores_local {
            for &bid in dom.rpo() {
                if bid != self.alloc_blk && info.uses.contains(&bid) {
                    let mut cur = slots.clone();
                    self.sim_block(func, bid, false, &info.offsets, &mut cur, &mut plan)?;
                }
            }
            return Some(plan);
        }

        let mut out_slots: HashMap<BlockId, BTreeMap<u32, PlanVal>> =
            HashMap::from([(self.alloc_blk, slots)]);
        let mut incomplete_phis: Vec<(BlockId, u32, usize)> = Vec::new();
        for &bid in dom.rpo() {
            if bid == self.alloc_blk || !info.region.contains(&bid) {
                continue;
            }
            let cur_preds = &preds[bid.index()];
            let mut cur_slots = if cur_preds.len() == 1 {
                out_slots.get(&cur_preds[0])?.clone()
            } else if cur_preds.iter().all(|p| out_slots.contains_key(p)) {
                merge_pred_slots(func, bid, cur_preds, &info.offsets, &out_slots, &mut plan)?
            } else {
                // Dominated inner loop header inside `region`: create placeholder field phis from
                // already-visited forward predecessors and seal their back-edge inputs after RPO.
                let visited_preds: Vec<BlockId> = cur_preds
                    .iter()
                    .copied()
                    .filter(|p| out_slots.contains_key(p))
                    .collect();
                if visited_preds.is_empty() {
                    return None;
                }
                let mut hdr_slots = BTreeMap::new();
                let mut added_for_blk = 0usize;
                for &off in &info.offsets {
                    if plan.phis.len() >= MAX_SRA_FIELD_PHIS
                        || func.blocks[bid].params.len() + added_for_blk >= usize::from(u16::MAX)
                    {
                        return None;
                    }
                    let mut repr_opt: Option<Repr> = None;
                    let mut has_undef = false;
                    for &vp in &visited_preds {
                        let pv = out_slots[&vp]
                            .get(&off)
                            .copied()
                            .unwrap_or(PlanVal::Existing(FsValue::Undefined));
                        match pv {
                            PlanVal::Existing(FsValue::Value(v)) => {
                                let r = func.values[v].repr;
                                if repr_opt.is_some_and(|prev| prev != r) {
                                    return None;
                                }
                                repr_opt = Some(r);
                            }
                            PlanVal::Phi(pidx) => {
                                let r = plan.phis[pidx].repr;
                                if repr_opt.is_some_and(|prev| prev != r) {
                                    return None;
                                }
                                repr_opt = Some(r);
                            }
                            PlanVal::Existing(FsValue::Undefined) => has_undef = true,
                            PlanVal::Existing(_) => return None,
                        }
                    }
                    let repr = repr_opt.unwrap_or(Repr::Tagged);
                    if has_undef && repr != Repr::Tagged {
                        return None;
                    }
                    let phi_idx = plan.phis.len();
                    plan.phis.push(FieldPhiSpec {
                        blk: bid,
                        repr,
                        ty: TypeSet::empty(),
                        incoming: BTreeMap::new(),
                    });
                    added_for_blk += 1;
                    incomplete_phis.push((bid, off, phi_idx));
                    hdr_slots.insert(off, PlanVal::Phi(phi_idx));
                }
                hdr_slots
            };
            self.sim_block(func, bid, false, &info.offsets, &mut cur_slots, &mut plan)?;
            out_slots.insert(bid, cur_slots);
        }

        // Seal placeholder field phis on dominated inner loop headers once all back-edges ran.
        for (hdr_bid, off, phi_idx) in incomplete_phis {
            let expected_repr = plan.phis[phi_idx].repr;
            let mut incoming = BTreeMap::new();
            let mut ty = TypeSet::empty();
            for &pred in &preds[hdr_bid.index()] {
                let pv = out_slots
                    .get(&pred)?
                    .get(&off)
                    .copied()
                    .unwrap_or(PlanVal::Existing(FsValue::Undefined));
                match pv {
                    PlanVal::Existing(FsValue::Value(v)) => {
                        let vd = func.values[v];
                        if vd.repr != expected_repr {
                            return None;
                        }
                        ty = ty.union(vd.ty);
                    }
                    PlanVal::Phi(other_idx) => {
                        let spec = &plan.phis[other_idx];
                        if spec.repr != expected_repr {
                            return None;
                        }
                        if other_idx != phi_idx {
                            ty = ty.union(spec.ty);
                        }
                    }
                    PlanVal::Existing(FsValue::Undefined) => {
                        if expected_repr != Repr::Tagged {
                            return None;
                        }
                        ty = ty.union(TypeSet::UNDEFINED);
                    }
                    PlanVal::Existing(_) => return None,
                }
                incoming.insert(pred, pv);
            }
            if ty.is_empty() {
                ty = TypeSet::ANY_JS;
            }
            plan.phis[phi_idx].ty = ty;
            plan.phis[phi_idx].incoming = incoming;
        }
        Some(plan)
    }

    fn sim_block(
        self,
        func: &Func,
        bid: BlockId,
        after_alloc: bool,
        offsets: &[u32],
        slots: &mut BTreeMap<u32, PlanVal>,
        plan: &mut SraPlan,
    ) -> Option<()> {
        let mut push_fs =
            |site: Result<InstId, BlockId>, fs_id: FsId, s: &BTreeMap<u32, PlanVal>| {
                if fs_mentions_val(func, fs_id, self.obj) {
                    let fields = offsets
                        .iter()
                        .map(|o| {
                            s.get(o)
                                .copied()
                                .unwrap_or(PlanVal::Existing(FsValue::Undefined))
                        })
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
                    let pv = resolve_plan_val(val, &plan.repls);
                    slots.insert(off, pv);
                    plan.remove.insert(iid);
                }
                SraOp::LoadFixed(off, repr) => {
                    let &pv = slots.get(&off)?;
                    let pv_repr = match pv {
                        PlanVal::Existing(FsValue::Value(v)) => func.values[v].repr,
                        PlanVal::Phi(phi_idx) => plan.phis[phi_idx].repr,
                        PlanVal::Existing(_) => return None,
                    };
                    if pv_repr != repr {
                        return None;
                    }
                    if let Some(res) = inst.result {
                        plan.repls.insert(res, pv);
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

fn resolve_plan_val(mut v: ValueId, repls: &HashMap<ValueId, PlanVal>) -> PlanVal {
    for _ in 0..repls.len().min(64) {
        match repls.get(&v) {
            Some(&PlanVal::Existing(FsValue::Value(next))) if next != v => v = next,
            Some(&other) => return other,
            None => break,
        }
    }
    PlanVal::Existing(FsValue::Value(v))
}

fn merge_pred_slots(
    func: &Func,
    bid: BlockId,
    cur_preds: &[BlockId],
    offsets: &[u32],
    out_slots: &HashMap<BlockId, BTreeMap<u32, PlanVal>>,
    plan: &mut SraPlan,
) -> Option<BTreeMap<u32, PlanVal>> {
    let mut merged = BTreeMap::new();
    let mut added_for_blk = 0usize;
    for &off in offsets {
        let mut incoming: BTreeMap<BlockId, PlanVal> = BTreeMap::new();
        let mut first_val: Option<PlanVal> = None;
        let mut all_same = true;
        for &pred in cur_preds {
            let pv = out_slots
                .get(&pred)?
                .get(&off)
                .copied()
                .unwrap_or(PlanVal::Existing(FsValue::Undefined));
            if let Some(first) = first_val {
                if pv != first {
                    all_same = false;
                }
            } else {
                first_val = Some(pv);
            }
            incoming.insert(pred, pv);
        }
        let first = first_val?;
        if all_same {
            if !matches!(first, PlanVal::Existing(FsValue::Undefined)) {
                merged.insert(off, first);
            }
            continue;
        }
        if plan.phis.len() >= MAX_SRA_FIELD_PHIS
            || func.blocks[bid].params.len() + added_for_blk >= usize::from(u16::MAX)
        {
            return None;
        }
        let mut repr_opt: Option<Repr> = None;
        let mut ty = TypeSet::empty();
        let mut has_undef = false;
        for &pv in incoming.values() {
            match pv {
                PlanVal::Existing(FsValue::Value(v)) => {
                    let vd = func.values[v];
                    if let Some(r) = repr_opt {
                        if r != vd.repr {
                            return None;
                        }
                    } else {
                        repr_opt = Some(vd.repr);
                    }
                    ty = ty.union(vd.ty);
                }
                PlanVal::Phi(phi_idx) => {
                    let spec = &plan.phis[phi_idx];
                    if let Some(r) = repr_opt {
                        if r != spec.repr {
                            return None;
                        }
                    } else {
                        repr_opt = Some(spec.repr);
                    }
                    ty = ty.union(spec.ty);
                }
                PlanVal::Existing(FsValue::Undefined) => {
                    has_undef = true;
                    ty = ty.union(TypeSet::UNDEFINED);
                }
                PlanVal::Existing(_) => return None,
            }
        }
        let repr = repr_opt?;
        if has_undef && repr != Repr::Tagged {
            return None;
        }
        if ty.is_empty() {
            ty = TypeSet::ANY_JS;
        }
        let phi_idx = plan.phis.len();
        plan.phis.push(FieldPhiSpec {
            blk: bid,
            repr,
            ty,
            incoming,
        });
        added_for_blk += 1;
        merged.insert(off, PlanVal::Phi(phi_idx));
    }
    Some(merged)
}

fn run_scalar_replacement(func: &mut Func) -> PassStats {
    let (mut stats, dom, n) = (
        PassStats::default(),
        DomTree::compute(func),
        func.blocks.len(),
    );
    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    for (bid, blk) in func.blocks.iter_enumerated() {
        blk.term.visit_edges(|dst, _| preds[dst.index()].push(bid));
    }
    let mut cands = Vec::new();
    for &bid in dom.rpo() {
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
        if let Some(info) = cand.analyze(func, &dom, &preds)
            && let Some(plan) = cand.plan_sra(func, &dom, &preds, &info)
        {
            commit_sra(func, cand, &info.offsets, plan, &mut stats);
        }
    }
    if stats.eliminated > 0 {
        compact_func(func, None);
    }
    stats
}

fn ensure_entry_undefined(func: &mut Func, cached: &mut Option<ValueId>) -> ValueId {
    if let Some(v) = *cached {
        return v;
    }
    let entry = func.entry;
    for &iid in &func.blocks[entry].insts {
        if matches!(func.insts[iid].op, Op::Const(ConstVal::Undefined))
            && let Some(v) = func.insts[iid].result
        {
            *cached = Some(v);
            return v;
        }
    }
    let val = func.values.push(ValueData {
        repr: Repr::Tagged,
        ty: TypeSet::UNDEFINED,
        def: Def::Inst(InstId::from_index(func.insts.len())),
    });
    let iid = func.insts.push(Inst {
        op: Op::Const(ConstVal::Undefined),
        result: Some(val),
        fs: None,
    });
    func.values[val].def = Def::Inst(iid);
    func.blocks[entry].insts.insert(0, iid);
    *cached = Some(val);
    val
}

fn commit_sra(
    func: &mut Func,
    cand: AllocCand,
    field_offsets: &[u32],
    plan: SraPlan,
    stats: &mut PassStats,
) {
    let mut undef_cache: Option<ValueId> = None;
    let mut phi_vals: Vec<ValueId> = Vec::with_capacity(plan.phis.len());
    for spec in &plan.phis {
        let p_idx = u16::try_from(func.blocks[spec.blk].params.len())
            .expect("field phi param count checked during planning");
        let val = func.values.push(ValueData {
            repr: spec.repr,
            ty: spec.ty,
            def: Def::Param(spec.blk, p_idx),
        });
        func.blocks[spec.blk].params.push(val);
        phi_vals.push(val);
    }
    // Append incoming values onto every predecessor edge targeting each new field phi block.
    for spec in &plan.phis {
        for (&pred, &pv) in &spec.incoming {
            let arg_val = match pv {
                PlanVal::Existing(FsValue::Value(v)) => v,
                PlanVal::Phi(idx) => phi_vals[idx],
                PlanVal::Existing(FsValue::Undefined) => {
                    ensure_entry_undefined(func, &mut undef_cache)
                }
                PlanVal::Existing(_) => unreachable!("validated during planning"),
            };
            let target_blk = spec.blk;
            match &mut func.blocks[pred].term {
                Terminator::Jump { target, args } => {
                    if *target == target_blk {
                        args.push(arg_val);
                    }
                }
                Terminator::Branch {
                    then_target,
                    then_args,
                    else_target,
                    else_args,
                    ..
                } => {
                    if *then_target == target_blk {
                        then_args.push(arg_val);
                    }
                    if *else_target == target_blk {
                        else_args.push(arg_val);
                    }
                }
                Terminator::Switch {
                    cases,
                    default_target,
                    default_args,
                    ..
                } => {
                    for (_, target, args) in cases {
                        if *target == target_blk {
                            args.push(arg_val);
                        }
                    }
                    if *default_target == target_blk {
                        default_args.push(arg_val);
                    }
                }
                Terminator::Return(_) | Terminator::Deopt { .. } => {}
            }
        }
        stats.simplified += 1;
    }

    for (site, orig_fs, plan_fields) in plan.patches {
        let fields = plan_fields
            .into_iter()
            .map(|pv| match pv {
                PlanVal::Existing(fv) => fv,
                PlanVal::Phi(idx) => FsValue::Value(phi_vals[idx]),
            })
            .collect();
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
    let repls: HashMap<ValueId, ValueId> = plan
        .repls
        .into_iter()
        .filter_map(|(k, pv)| match pv {
            PlanVal::Existing(FsValue::Value(v)) => Some((k, v)),
            PlanVal::Phi(idx) => Some((k, phi_vals[idx])),
            PlanVal::Existing(_) => None,
        })
        .collect();
    replace_uses(func, &repls);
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
    let new_id = func.frame_states.push(cloned);
    func.propagate_try_exc_pc(fs_id, new_id);
    new_id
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

fn compute_young_in_sets(func: &Func, dom: &DomTree) -> Vec<Option<HashSet<ValueId>>> {
    let n = func.blocks.len();
    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    for &bid in dom.rpo() {
        func.blocks[bid]
            .term
            .visit_edges(|dst, _| preds[dst.index()].push(bid));
    }

    // Standard forward must-analysis (set intersection across all reachable predecessors):
    // an allocation stays in `young` at block entry iff it is guaranteed young on EVERY incoming
    // path (preserving young across non-GC diamonds like `if/else` in constructors while clearing
    // whenever any predecessor calls a non-TLAB GC-capable helper or loops back).
    let mut in_young: Vec<Option<HashSet<ValueId>>> = vec![None; n];
    let mut out_young: Vec<Option<HashSet<ValueId>>> = vec![None; n];
    for _ in 0..8 {
        let mut changed = false;
        for &bid in dom.rpo() {
            let entry_set = if bid == func.entry || preds[bid.index()].is_empty() {
                HashSet::new()
            } else {
                let mut acc: Option<HashSet<ValueId>> = None;
                let mut any_unvisited = false;
                for &p in &preds[bid.index()] {
                    if let Some(ref po) = out_young[p.index()] {
                        match &mut acc {
                            None => acc = Some(po.clone()),
                            Some(cur) => cur.retain(|v| po.contains(v)),
                        }
                    } else {
                        any_unvisited = true;
                    }
                }
                if any_unvisited {
                    HashSet::new()
                } else {
                    acc.unwrap_or_default()
                }
            };
            let mut young = entry_set.clone();
            for &iid in &func.blocks[bid].insts {
                let op = &func.insts[iid].op;
                if matches!(op, Op::Allocate(_, _) | Op::AllocElements(_, _)) {
                    // Retain previously allocated young objects across adjacent TLAB allocations;
                    // `rt_t2_alloc_slow` conservatively marks all live safepoint objects dirty if
                    // a slow-path TLAB refill actually triggers a GC cycle.
                    young.extend(func.insts[iid].result);
                } else if op.effects().can_gc {
                    young.clear();
                }
            }
            if in_young[bid.index()].as_ref() != Some(&entry_set)
                || out_young[bid.index()].as_ref() != Some(&young)
            {
                in_young[bid.index()] = Some(entry_set);
                out_young[bid.index()] = Some(young);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    in_young
}

fn eliminate_young_write_barriers(func: &mut Func, dom: &DomTree) -> usize {
    let mut in_young = compute_young_in_sets(func, dom);
    let mut simplified = 0usize;
    for &bid in dom.rpo() {
        let mut young = in_young[bid.index()].take().unwrap_or_default();
        for &iid in &func.blocks[bid].insts {
            let can_gc = func.insts[iid].op.effects().can_gc;
            match func.insts[iid].op {
                Op::Allocate(_, _) | Op::AllocElements(_, _) => {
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
                Op::StoreFieldChecked(o, off, val, wb, check_val) if wb || check_val => {
                    let ty = func.values[val].ty;
                    let is_raw_const = matches!(
                        func.values[val].def,
                        Def::Inst(def_id) if matches!(func.insts[def_id].op, Op::Const(ConstVal::Raw(_)))
                    );
                    let non_young = is_raw_const
                        || (!ty.is_empty()
                            && !ty.contains(TypeSet::OBJECT)
                            && !ty.contains(TypeSet::STRING));
                    let new_wb = wb && !(non_young || young.contains(&o));
                    let new_cv = check_val && !is_known_non_rc(func, val);
                    if new_wb != wb || new_cv != check_val {
                        func.insts[iid].op = Op::StoreFieldChecked(o, off, val, new_wb, new_cv);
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
    }
    simplified
}

type KnownFieldMap = HashMap<FieldKey, (ValueId, AliasSet)>;
type KnownTypedMap = HashMap<(ValueId, ValueId, TypedArrayKind), ValueId>;

fn is_known_non_rc(func: &Func, v: ValueId) -> bool {
    let ty = func.values[v].ty;
    if !ty.is_empty() && !ty.intersects(TypeSet::STRING | TypeSet::SYMBOL | TypeSet::BIGINT) {
        return true;
    }
    let Def::Inst(iid) = func.values[v].def else {
        return false;
    };
    match func.insts[iid].op {
        Op::Const(
            ConstVal::Undefined
            | ConstVal::Null
            | ConstVal::Hole
            | ConstVal::Bool(_)
            | ConstVal::Int32(_)
            | ConstVal::Float64(_)
            | ConstVal::Word(_)
            | ConstVal::Heap(_),
        )
        | Op::BoxInt32(_)
        | Op::BoxFloat64(_)
        | Op::Allocate(_, _)
        | Op::AllocElements(_, _) => true,
        Op::Const(ConstVal::Raw(raw)) => {
            let top16 = (raw.to_bits() >> 48) as u16;
            !(0x7FFD..=0x7FFF).contains(&top16)
        }
        _ => false,
    }
}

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
    let mut stack: Vec<(BlockId, KnownFieldMap, KnownTypedMap, HashSet<ValueId>)> =
        vec![(func.entry, HashMap::new(), HashMap::new(), HashSet::new())];
    while let Some((bid, mut known, mut known_typed, mut fresh_non_rc)) = stack.pop() {
        if pred_count[bid.index()] != 1 && bid != func.entry {
            known.clear();
            known_typed.clear();
            fresh_non_rc.clear();
        }
        forward_block(
            func,
            bid,
            &mut known,
            &mut known_typed,
            &mut fresh_non_rc,
            &mut repls,
            &mut stats,
        );
        for &child in children[bid.index()].iter().rev() {
            if pred_count[child.index()] == 1 {
                stack.push((
                    child,
                    known.clone(),
                    known_typed.clone(),
                    fresh_non_rc.clone(),
                ));
            } else {
                stack.push((child, HashMap::new(), HashMap::new(), HashSet::new()));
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

struct ForwardCtx<'a> {
    known: &'a mut KnownFieldMap,
    known_typed: &'a mut KnownTypedMap,
    pending: PendingStores,
    fresh_non_rc: &'a mut HashSet<ValueId>,
    repls: &'a mut HashMap<ValueId, ValueId>,
    kept: Vec<Option<InstId>>,
    stats: &'a mut PassStats,
}

fn forward_block(
    func: &mut Func,
    bid: BlockId,
    known: &mut KnownFieldMap,
    known_typed: &mut KnownTypedMap,
    fresh_non_rc: &mut HashSet<ValueId>,
    repls: &mut HashMap<ValueId, ValueId>,
    stats: &mut PassStats,
) {
    let typed_alias = AliasSet::from_kinds(AliasKinds::TYPED_DATA);
    let old = func.blocks[bid].insts.clone();
    let mut fctx = ForwardCtx {
        known,
        known_typed,
        pending: HashMap::new(),
        fresh_non_rc,
        repls,
        kept: Vec::with_capacity(old.len()),
        stats,
    };
    for iid in old {
        let op = func.insts[iid].op.clone();
        let res = func.insts[iid].result;
        let eff = op.effects();
        if matches!(op, Op::Allocate(_, _)) {
            if let Some(r) = res {
                fctx.fresh_non_rc.insert(r);
            }
            if eff.can_deopt || eff.can_throw || eff.can_gc {
                fctx.pending.clear();
            }
            fctx.kept.push(Some(iid));
            continue;
        }
        if try_forward_load(func, iid, &op, res, eff.reads, &mut fctx) {
            continue;
        }
        if eff.can_deopt || eff.can_throw || eff.can_gc {
            fctx.pending.clear();
        } else if !eff.reads.is_empty() {
            fctx.pending.retain(|_, (_, wa)| !eff.reads.intersects(wa));
        }
        match op {
            Op::StoreField(obj, kind, off, val, _) => {
                forward_store_field(func, iid, (obj, kind, off, val), eff.writes, &mut fctx);
                continue;
            }
            Op::StoreFieldChecked(obj, off, val, wb, check_val) => {
                forward_store_field_checked(
                    func,
                    iid,
                    (obj, off, val, wb, check_val),
                    eff.writes,
                    &mut fctx,
                );
                continue;
            }
            Op::StoreTypedRaw(ptr, idx, val, kind) => {
                fctx.known_typed.clear();
                if matches!(kind, TypedArrayKind::Float64 | TypedArrayKind::Int32) {
                    let tkey = (
                        resolve_root(ptr, fctx.repls),
                        resolve_root(idx, fctx.repls),
                        kind,
                    );
                    fctx.known_typed.insert(tkey, resolve_root(val, fctx.repls));
                }
                fctx.known.retain(|_, (_, ka)| !eff.writes.intersects(ka));
                fctx.kept.push(Some(iid));
                continue;
            }
            _ => {}
        }
        if !fctx.fresh_non_rc.is_empty() && !is_non_escaping_guard(&op) {
            op.visit_operands(|v| {
                let vr = resolve_root(v, fctx.repls);
                fctx.fresh_non_rc.remove(&vr);
            });
        }
        if !eff.writes.is_empty() {
            fctx.known.retain(|_, (_, ka)| !eff.writes.intersects(ka));
            if eff.writes.intersects(&typed_alias) {
                fctx.known_typed.clear();
            }
        }
        fctx.kept.push(Some(iid));
    }
    func.blocks[bid].insts = fctx.kept.into_iter().flatten().collect();
}

type PendingStores = HashMap<FieldKey, (usize, AliasSet)>;

const fn is_non_escaping_guard(op: &Op) -> bool {
    matches!(
        op,
        Op::GuardShape(_, _)
            | Op::GuardObject(_)
            | Op::GuardNotRc(_)
            | Op::TestShape(_, _)
            | Op::TestShapeDynamic(_, _)
            | Op::TestNotRc(_)
            | Op::CmpTaggedIdentity(_, _)
    )
}

fn try_forward_load(
    func: &Func,
    iid: InstId,
    op: &Op,
    res: Option<ValueId>,
    reads: AliasSet,
    fctx: &mut ForwardCtx<'_>,
) -> bool {
    match *op {
        Op::LoadField(obj, kind, off, repr) => {
            let key = (resolve_root(obj, fctx.repls), kind, off);
            if let Some(&(val, _)) = fctx.known.get(&key)
                && func.values[val].repr == repr
            {
                if let Some(r) = res {
                    fctx.repls.insert(r, val);
                }
                fctx.stats.eliminated += 1;
                return true;
            }
            fctx.pending.retain(|_, (_, wa)| !reads.intersects(wa));
            if let Some(r) = res {
                fctx.known.insert(key, (r, reads));
            }
            fctx.kept.push(Some(iid));
            true
        }
        Op::LoadTypedRaw(ptr, idx, kind) => {
            let tkey = (
                resolve_root(ptr, fctx.repls),
                resolve_root(idx, fctx.repls),
                kind,
            );
            if let Some(&val) = fctx.known_typed.get(&tkey)
                && let Some(r) = res
                && func.values[val].repr == func.values[r].repr
            {
                fctx.repls.insert(r, val);
                fctx.stats.eliminated += 1;
                return true;
            }
            fctx.pending.retain(|_, (_, wa)| !reads.intersects(wa));
            if let Some(r) = res {
                fctx.known_typed.insert(tkey, r);
            }
            fctx.kept.push(Some(iid));
            true
        }
        _ => false,
    }
}

fn forward_store_field(
    func: &Func,
    iid: InstId,
    store: (ValueId, FieldKind, u32, ValueId),
    writes: AliasSet,
    fctx: &mut ForwardCtx<'_>,
) {
    let (obj, kind, off, val) = store;
    let obj_r = resolve_root(obj, fctx.repls);
    let val_r = resolve_root(val, fctx.repls);
    if val_r != obj_r {
        fctx.fresh_non_rc.remove(&val_r);
    }
    if kind == FieldKind::Fixed && !is_known_non_rc(func, val_r) {
        fctx.fresh_non_rc.remove(&obj_r);
    }
    let key = (obj_r, kind, off);
    if let Some((prev, _)) = fctx.pending.remove(&key) {
        fctx.kept[prev] = None;
        fctx.stats.eliminated += 1;
    }
    fctx.known.retain(|_, (_, ka)| !writes.intersects(ka));
    fctx.known.insert(key, (val_r, writes));
    fctx.pending.insert(key, (fctx.kept.len(), writes));
    fctx.kept.push(Some(iid));
}

fn forward_store_field_checked(
    func: &mut Func,
    iid: InstId,
    store: (ValueId, u32, ValueId, bool, bool),
    writes: AliasSet,
    fctx: &mut ForwardCtx<'_>,
) {
    let (obj, off, val, wb, check_val) = store;
    let obj_r = resolve_root(obj, fctx.repls);
    let val_r = resolve_root(val, fctx.repls);
    if val_r != obj_r {
        fctx.fresh_non_rc.remove(&val_r);
    }
    let key = (obj_r, FieldKind::Fixed, off);
    let val_non_rc = !check_val || is_known_non_rc(func, val_r);
    let old_non_rc = fctx
        .known
        .get(&key)
        .is_some_and(|&(pv, _)| is_known_non_rc(func, pv))
        || (fctx.fresh_non_rc.contains(&obj_r) && !fctx.known.contains_key(&key));
    if val_non_rc && old_non_rc {
        func.insts[iid].op = Op::StoreField(obj, FieldKind::Fixed, off, val, wb);
        fctx.stats.simplified += 1;
        if let Some((prev, _)) = fctx.pending.remove(&key) {
            fctx.kept[prev] = None;
            fctx.stats.eliminated += 1;
        }
        fctx.known.retain(|_, (_, ka)| !writes.intersects(ka));
        fctx.known.insert(key, (val_r, writes));
        fctx.pending.insert(key, (fctx.kept.len(), writes));
        fctx.kept.push(Some(iid));
        return;
    }
    if !val_non_rc {
        fctx.fresh_non_rc.remove(&obj_r);
    } else if check_val {
        func.insts[iid].op = Op::StoreFieldChecked(obj, off, val, wb, false);
        fctx.stats.simplified += 1;
    }
    fctx.pending.remove(&key);
    fctx.known.retain(|_, (_, ka)| !writes.intersects(ka));
    fctx.known.insert(key, (val_r, writes));
    fctx.kept.push(Some(iid));
}
