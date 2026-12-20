//! Acyclic merge-block parameter scalar replacement (Nullable-Phi & multi-alloc merge SRA).
//!
//! Eliminates unescaped same-shape heap allocations flowing through one or more acyclic merge
//! block parameters, including nullable merges (`Phi(Null, Allocate(shape))` and chained merges
//! such as polymorphic inlined methods returning `HitInfo | null`).
//!
//! When any incoming edge supplies `ConstVal::Null`, each merged parameter is accompanied by an
//! `existing` tag parameter (`Null` on null edges, `Undefined` on allocation edges) so
//! `CmpTaggedIdentity(p, Null)` / `ToBool(p)` lower to pure register comparisons and deopt
//! `VirtualObject`s materialize either `null` or the reconstructed object identically.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::index::{BlockId, FsId, HeapRef, Idx, InstId, ValueId};
use crate::ir::{
    ConstVal, Def, FieldKind, FsValue, Func, Inst, Op, Repr, Terminator, TypeSet, ValueData,
    VirtualObject,
};
use crate::pass::PassStats;
use crate::pass::escape::{clone_fs_replacing, fs_mentions_val};
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root};
use crate::verify::DomTree;

/// Maximum number of chained merge block parameters folded in a single cluster.
const MAX_CLUSTER_NODES: usize = 16;

#[derive(Clone)]
struct MergeNode {
    blk: BlockId,
    p_idx: usize,
    param: ValueId,
}

#[derive(Clone)]
struct MergeAllocInfo {
    obj: ValueId,
    shape: HeapRef,
    words: u16,
    final_slots: BTreeMap<u32, ValueId>,
    local_loads: Vec<(InstId, ValueId, ValueId)>,
    remove_insts: Vec<InstId>,
    rewrites: Vec<(InstId, Op)>,
    fs_sites: Vec<(Result<InstId, BlockId>, FsId, Vec<FsValue>)>,
}

enum ParamRewrite {
    ReplaceOp(InstId, Op),
    CmpNull {
        iid: InstId,
        node_idx: usize,
        null_val: ValueId,
        param_on_lhs: bool,
    },
    IsNonNull {
        iid: InstId,
        node_idx: usize,
    },
}

struct MergePhiPlan {
    nodes: Vec<MergeNode>,
    node_by_param: HashMap<ValueId, usize>,
    node_by_block: HashMap<BlockId, usize>,
    shape: HeapRef,
    words: u16,
    offsets: Vec<u32>,
    has_null: bool,
    allocs: HashMap<ValueId, MergeAllocInfo>,
    param_loads: Vec<(InstId, Option<ValueId>, usize, usize)>,
    param_remove: Vec<InstId>,
    param_rewrites: Vec<ParamRewrite>,
}

/// Performs one acyclic merge-block (including nullable-phi) SRA step if an eligible cluster exists.
pub(crate) fn run_merge_phi_sra_once(func: &mut Func) -> PassStats {
    if func.blocks.get(func.entry).is_none() {
        return PassStats::default();
    }
    let dom = DomTree::compute(func);
    let mut in_edges: Vec<Vec<(BlockId, Vec<ValueId>)>> = vec![Vec::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        func.blocks[bid]
            .term
            .visit_edges(|dst, args| in_edges[dst.index()].push((bid, args.to_vec())));
    }
    let mut inst_block: Vec<Option<BlockId>> = vec![None; func.insts.len()];
    for &bid in dom.rpo() {
        for &iid in &func.blocks[bid].insts {
            inst_block[iid.index()] = Some(bid);
        }
    }

    // Visit RPO in reverse so outermost consumers (e.g. polymorphic call merge blocks) are tried
    // before inner return-merge blocks, folding multi-level merge trees in one step.
    for &bid in dom.rpo().iter().rev() {
        let edges = &in_edges[bid.index()];
        if edges.len() < 2 || edges.iter().any(|(src, _)| dom.dominates(bid, *src)) {
            continue;
        }
        for p_idx in 0..func.blocks[bid].params.len() {
            let param = func.blocks[bid].params[p_idx];
            if func.values[param].repr != Repr::Tagged {
                continue;
            }
            if let Some(plan) =
                analyze_merge_cluster(func, &dom, &in_edges, &inst_block, bid, p_idx, param)
            {
                let stats = commit_merge_phi(func, &plan);
                compact_func(func, None);
                return stats;
            }
        }
    }
    PassStats::default()
}

pub(super) fn is_const_null(func: &Func, v: ValueId) -> bool {
    matches!(
        func.values[v].def,
        Def::Inst(iid)
            if matches!(
                func.insts[iid].op,
                Op::Const(ConstVal::Null | ConstVal::Raw(boa_jit_abi::RawValue::NULL))
            )
    )
}

fn is_const_bool(func: &Func, v: ValueId) -> Option<bool> {
    let Def::Inst(iid) = func.values[v].def else {
        return None;
    };
    match func.insts[iid].op {
        Op::Const(ConstVal::Bool(b)) => Some(b),
        Op::Const(ConstVal::Raw(r)) if r == boa_jit_abi::RawValue::TRUE => Some(true),
        Op::Const(ConstVal::Raw(r)) if r == boa_jit_abi::RawValue::FALSE => Some(false),
        _ => None,
    }
}

struct RawCluster {
    nodes: Vec<MergeNode>,
    node_by_param: HashMap<ValueId, usize>,
    node_by_block: HashMap<BlockId, usize>,
    leaf_alloc_ids: Vec<ValueId>,
    shape: HeapRef,
    words: u16,
    has_null: bool,
}

fn collect_cluster_nodes(
    func: &Func,
    dom: &DomTree,
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    inst_block: &[Option<BlockId>],
    root_blk: BlockId,
    root_p_idx: usize,
    root_param: ValueId,
) -> Option<RawCluster> {
    let mut nodes: Vec<MergeNode> = vec![MergeNode {
        blk: root_blk,
        p_idx: root_p_idx,
        param: root_param,
    }];
    let mut node_by_param: HashMap<ValueId, usize> = HashMap::from([(root_param, 0)]);
    let mut node_by_block: HashMap<BlockId, usize> = HashMap::from([(root_blk, 0)]);
    let mut leaf_alloc_ids: Vec<ValueId> = Vec::new();
    let mut shape_words: Option<(HeapRef, u16)> = None;
    let mut has_null = false;

    let mut cursor = 0usize;
    while cursor < nodes.len() {
        let cur_blk = nodes[cursor].blk;
        let cur_p_idx = nodes[cursor].p_idx;
        cursor += 1;

        let edges = &in_edges[cur_blk.index()];
        if edges.is_empty() || edges.iter().any(|(src, _)| dom.dominates(cur_blk, *src)) {
            return None;
        }
        for (src, args) in edges {
            let arg = *args.get(cur_p_idx)?;
            if is_const_null(func, arg) {
                has_null = true;
                continue;
            }
            match func.values[arg].def {
                Def::Inst(alloc_iid) => {
                    let Op::Allocate(s, w) = func.insts[alloc_iid].op else {
                        return None;
                    };
                    let alloc_blk = inst_block[alloc_iid.index()]?;
                    if !dom.dominates(alloc_blk, *src) {
                        return None;
                    }
                    match shape_words {
                        None => shape_words = Some((s, w)),
                        Some((es, ew)) if es == s && ew == w => {}
                        Some(_) => return None,
                    }
                    if !leaf_alloc_ids.contains(&arg) {
                        leaf_alloc_ids.push(arg);
                    }
                }
                Def::Param(up_blk, up_idx_u16) => {
                    if node_by_param.contains_key(&arg) {
                        continue;
                    }
                    if nodes.len() >= MAX_CLUSTER_NODES
                        || node_by_block.contains_key(&up_blk)
                        || func.values[arg].repr != Repr::Tagged
                    {
                        return None;
                    }
                    let up_edges = &in_edges[up_blk.index()];
                    if up_edges.is_empty()
                        || up_edges.iter().any(|(s, _)| dom.dominates(up_blk, *s))
                    {
                        return None;
                    }
                    let next_idx = nodes.len();
                    nodes.push(MergeNode {
                        blk: up_blk,
                        p_idx: usize::from(up_idx_u16),
                        param: arg,
                    });
                    node_by_param.insert(arg, next_idx);
                    node_by_block.insert(up_blk, next_idx);
                }
            }
        }
    }

    let (shape, words) = shape_words?;
    (!leaf_alloc_ids.is_empty()).then_some(RawCluster {
        nodes,
        node_by_param,
        node_by_block,
        leaf_alloc_ids,
        shape,
        words,
        has_null,
    })
}

struct MergeFuncCtx<'a> {
    func: &'a Func,
    dom: &'a DomTree,
    in_edges: &'a [Vec<(BlockId, Vec<ValueId>)>],
    inst_block: &'a [Option<BlockId>],
}

struct MergeAllocSeed<'a> {
    obj: ValueId,
    alloc_iid: InstId,
    alloc_blk: BlockId,
    shape: HeapRef,
    words: u16,
    offsets: &'a [u32],
    non_local_fs_blocks: &'a [BlockId],
    remove_insts: Vec<InstId>,
    rewrites: Vec<(InstId, Op)>,
}

struct ParamUseAcc {
    loads: Vec<(InstId, Option<ValueId>, usize, usize)>,
    remove: Vec<InstId>,
    rewrites: Vec<ParamRewrite>,
}

struct MergeCommitPhis<'a> {
    field_phis: &'a [Vec<ValueId>],
    ex_phis: &'a [Option<ValueId>],
    undef_val: ValueId,
    null_val: Option<ValueId>,
    repls: &'a HashMap<ValueId, ValueId>,
}

fn analyze_merge_cluster(
    func: &Func,
    dom: &DomTree,
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    inst_block: &[Option<BlockId>],
    root_blk: BlockId,
    root_p_idx: usize,
    root_param: ValueId,
) -> Option<MergePhiPlan> {
    let ctx = MergeFuncCtx {
        func,
        dom,
        in_edges,
        inst_block,
    };
    let raw = collect_cluster_nodes(
        func, dom, in_edges, inst_block, root_blk, root_p_idx, root_param,
    )?;

    let mut forbidden_stored: HashSet<ValueId> = raw.leaf_alloc_ids.iter().copied().collect();
    forbidden_stored.extend(raw.node_by_param.keys().copied());

    let mut allocs: HashMap<ValueId, MergeAllocInfo> = HashMap::new();
    let mut expected_offsets: Option<Vec<u32>> = None;
    for &av in &raw.leaf_alloc_ids {
        let info = analyze_merge_alloc(&ctx, &raw, av, &forbidden_stored)?;
        let offs: Vec<u32> = info.final_slots.keys().copied().collect();
        if offs.is_empty() {
            return None;
        }
        match &expected_offsets {
            None => expected_offsets = Some(offs),
            Some(prev) if *prev == offs => {}
            Some(_) => return None,
        }
        allocs.insert(av, info);
    }
    let offsets = expected_offsets?;

    let (param_loads, param_remove, param_rewrites) =
        analyze_cluster_param_uses(&ctx, &raw, &offsets)?;

    Some(MergePhiPlan {
        nodes: raw.nodes,
        node_by_param: raw.node_by_param,
        node_by_block: raw.node_by_block,
        shape: raw.shape,
        words: raw.words,
        offsets,
        has_null: raw.has_null,
        allocs,
        param_loads,
        param_remove,
        param_rewrites,
    })
}

fn term_only_passes_to_cluster(
    term: &Terminator,
    val: ValueId,
    nodes: &[MergeNode],
    node_by_block: &HashMap<BlockId, usize>,
) -> bool {
    let mut total = 0usize;
    term.visit_operands(|v| {
        if v == val {
            total += 1;
        }
    });
    if total == 0 {
        return true;
    }
    let mut allowed = 0usize;
    term.visit_edges(|dst, args| {
        if let Some(&nidx) = node_by_block.get(&dst)
            && args.get(nodes[nidx].p_idx).copied() == Some(val)
        {
            allowed += 1;
        }
    });
    total == allowed
}

fn analyze_merge_alloc(
    ctx: &MergeFuncCtx<'_>,
    raw: &RawCluster,
    obj: ValueId,
    forbidden_stored: &HashSet<ValueId>,
) -> Option<MergeAllocInfo> {
    let (func, dom, inst_block) = (ctx.func, ctx.dom, ctx.inst_block);
    let (shape, words, nodes, node_by_block) =
        (raw.shape, raw.words, &raw.nodes, &raw.node_by_block);
    let Def::Inst(alloc_iid) = func.values[obj].def else {
        return None;
    };
    let alloc_blk = inst_block[alloc_iid.index()]?;
    let mut offsets_set = BTreeSet::new();
    let mut remove_insts = vec![alloc_iid];
    let mut rewrites = Vec::new();
    let mut non_local_fs_blocks = Vec::new();

    for (bid, blk) in func.blocks.iter_enumerated() {
        let mut mentions_fs = false;
        for &iid in &blk.insts {
            if iid == alloc_iid {
                continue;
            }
            let inst = &func.insts[iid];
            let mut hits = false;
            inst.op.visit_operands(|v| hits |= v == obj);
            if hits {
                match inst.op {
                    Op::StoreField(o, FieldKind::Fixed, off, val, _)
                    | Op::StoreFieldChecked(o, off, val, _, false)
                        if o == obj && bid == alloc_blk && !forbidden_stored.contains(&val) =>
                    {
                        offsets_set.insert(off);
                        remove_insts.push(iid);
                    }
                    Op::LoadField(o, FieldKind::Fixed, _, Repr::Tagged)
                        if o == obj && bid == alloc_blk => {}
                    Op::GuardShape(o, s) if o == obj && s == shape => {
                        remove_insts.push(iid);
                    }
                    Op::GuardObject(o) | Op::GuardNotRc(o) if o == obj => {
                        remove_insts.push(iid);
                    }
                    Op::TestShape(o, s) if o == obj => {
                        rewrites.push((iid, Op::Const(ConstVal::Bool(s == shape))));
                    }
                    Op::TestNotRc(o) if o == obj => {
                        rewrites.push((iid, Op::Const(ConstVal::Bool(true))));
                    }
                    _ => return None,
                }
            }
            if let Some(fs_id) = inst.fs
                && fs_mentions_val(func, fs_id, obj)
            {
                mentions_fs = true;
            }
        }
        if !term_only_passes_to_cluster(&blk.term, obj, nodes, node_by_block) {
            return None;
        }
        if let Terminator::Deopt { fs, .. } = blk.term
            && fs_mentions_val(func, fs, obj)
        {
            mentions_fs = true;
        }
        if mentions_fs && bid != alloc_blk {
            if !dom.dominates(alloc_blk, bid) {
                return None;
            }
            non_local_fs_blocks.push(bid);
        }
    }

    let offsets: Vec<u32> = offsets_set.into_iter().collect();
    if offsets.is_empty() {
        return None;
    }
    simulate_merge_alloc(
        func,
        MergeAllocSeed {
            obj,
            alloc_iid,
            alloc_blk,
            shape,
            words,
            offsets: &offsets,
            non_local_fs_blocks: &non_local_fs_blocks,
            remove_insts,
            rewrites,
        },
    )
}

fn simulate_merge_alloc(func: &Func, seed: MergeAllocSeed<'_>) -> Option<MergeAllocInfo> {
    let MergeAllocSeed {
        obj,
        alloc_iid,
        alloc_blk,
        shape,
        words,
        offsets,
        non_local_fs_blocks,
        mut remove_insts,
        rewrites,
    } = seed;
    let mut slots: BTreeMap<u32, ValueId> = BTreeMap::new();
    let mut local_loads = Vec::new();
    let mut fs_sites = Vec::new();
    let snap_fields = |s: &BTreeMap<u32, ValueId>| -> Vec<FsValue> {
        offsets
            .iter()
            .map(|o| s.get(o).copied().map_or(FsValue::Undefined, FsValue::Value))
            .collect()
    };
    let start = func.blocks[alloc_blk]
        .insts
        .iter()
        .position(|&id| id == alloc_iid)?
        + 1;
    for &iid in &func.blocks[alloc_blk].insts[start..] {
        let inst = &func.insts[iid];
        match inst.op {
            Op::StoreField(o, FieldKind::Fixed, off, val, _)
            | Op::StoreFieldChecked(o, off, val, _, false)
                if o == obj =>
            {
                slots.insert(off, val);
            }
            Op::LoadField(o, FieldKind::Fixed, off, Repr::Tagged) if o == obj => {
                let &val = slots.get(&off)?;
                if let Some(res) = inst.result {
                    local_loads.push((iid, res, val));
                }
                remove_insts.push(iid);
            }
            _ => {
                if let Some(fs_id) = inst.fs
                    && fs_mentions_val(func, fs_id, obj)
                {
                    fs_sites.push((Ok(iid), fs_id, snap_fields(&slots)));
                }
            }
        }
    }
    if let Terminator::Deopt { fs, .. } = func.blocks[alloc_blk].term
        && fs_mentions_val(func, fs, obj)
    {
        fs_sites.push((Err(alloc_blk), fs, snap_fields(&slots)));
    }
    let final_fields = snap_fields(&slots);
    for &bid in non_local_fs_blocks {
        for &iid in &func.blocks[bid].insts {
            if let Some(fs_id) = func.insts[iid].fs
                && fs_mentions_val(func, fs_id, obj)
            {
                fs_sites.push((Ok(iid), fs_id, final_fields.clone()));
            }
        }
        if let Terminator::Deopt { fs, .. } = func.blocks[bid].term
            && fs_mentions_val(func, fs, obj)
        {
            fs_sites.push((Err(bid), fs, final_fields.clone()));
        }
    }

    Some(MergeAllocInfo {
        obj,
        shape,
        words,
        final_slots: slots,
        local_loads,
        remove_insts,
        rewrites,
        fs_sites,
    })
}

/// Returns `true` if `bid` is dominated by a null-exclusion edge proving `target_val !== null`.
pub(super) fn is_proven_non_null(
    func: &Func,
    dom: &DomTree,
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    bid: BlockId,
    def_blk: BlockId,
    target_val: ValueId,
) -> bool {
    let mut cur = bid;
    while cur != def_blk {
        let edges = &in_edges[cur.index()];
        if edges.len() == 1 {
            let pred = edges[0].0;
            if let Terminator::Branch {
                cond,
                then_target,
                else_target,
                ..
            } = func.blocks[pred].term
                && then_target != else_target
            {
                let took_then = cur == then_target;
                if branch_cond_proves_non_null(func, in_edges, cond, took_then, target_val) {
                    return true;
                }
            }
        }
        let Some(idom) = dom.idom(cur) else {
            break;
        };
        cur = idom;
    }
    false
}

fn branch_cond_proves_non_null(
    func: &Func,
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    cond: ValueId,
    took_then: bool,
    target_val: ValueId,
) -> bool {
    match func.values[cond].def {
        Def::Inst(cid) => match func.insts[cid].op {
            Op::CmpTaggedIdentity(a, b)
                if (a == target_val && is_const_null(func, b))
                    || (b == target_val && is_const_null(func, a)) =>
            {
                !took_then
            }
            Op::CmpTaggedIdentity(a, b) => {
                if let Some(c) = is_const_bool(func, b) {
                    branch_cond_proves_non_null(func, in_edges, a, took_then == c, target_val)
                } else if let Some(c) = is_const_bool(func, a) {
                    branch_cond_proves_non_null(func, in_edges, b, took_then == c, target_val)
                } else {
                    false
                }
            }
            Op::ToBool(v) if v == target_val => took_then,
            Op::ToBool(v) => branch_cond_proves_non_null(func, in_edges, v, took_then, target_val),
            _ => false,
        },
        // Recognizes `box_bool_inverted` (`let b = hit !== null; if (b)`): a 2-predecessor bool
        // merge whose `took_then` constant originates exclusively from a non-null branch edge.
        Def::Param(m_blk, m_idx) => {
            let edges = &in_edges[m_blk.index()];
            if edges.len() != 2 {
                return false;
            }
            let idx = usize::from(m_idx);
            let mut matched = false;
            for (src, args) in edges {
                let Some(val_bool) = args.get(idx).and_then(|&v| is_const_bool(func, v)) else {
                    return false;
                };
                if val_bool != took_then {
                    continue;
                }
                let src_edges = &in_edges[src.index()];
                if src_edges.len() != 1 {
                    return false;
                }
                let grand = src_edges[0].0;
                let Terminator::Branch {
                    cond: gcond,
                    then_target: gt,
                    else_target: ge,
                    ..
                } = func.blocks[grand].term
                else {
                    return false;
                };
                if gt == ge {
                    return false;
                }
                let g_then = *src == gt;
                if !matches!(
                    func.values[gcond].def,
                    Def::Inst(gcid) if match func.insts[gcid].op {
                        Op::CmpTaggedIdentity(a, b)
                            if (a == target_val && is_const_null(func, b))
                                || (b == target_val && is_const_null(func, a)) => !g_then,
                        Op::ToBool(v) if v == target_val => g_then,
                        _ => false,
                    }
                ) {
                    return false;
                }
                matched = true;
            }
            matched
        }
    }
}

type ClusterParamUses = (
    Vec<(InstId, Option<ValueId>, usize, usize)>,
    Vec<InstId>,
    Vec<ParamRewrite>,
);

fn analyze_cluster_param_uses(
    ctx: &MergeFuncCtx<'_>,
    raw: &RawCluster,
    offsets: &[u32],
) -> Option<ClusterParamUses> {
    let (func, dom, in_edges) = (ctx.func, ctx.dom, ctx.in_edges);
    let mut acc = ParamUseAcc {
        loads: Vec::new(),
        remove: Vec::new(),
        rewrites: Vec::new(),
    };

    for (bid, blk) in func.blocks.iter_enumerated() {
        for &iid in &blk.insts {
            let inst = &func.insts[iid];
            let mut hit_node: Option<(usize, ValueId)> = None;
            let mut multi_hit = false;
            inst.op.visit_operands(|v| {
                if let Some(&nidx) = raw.node_by_param.get(&v) {
                    if let Some((prev, _)) = hit_node
                        && prev != nidx
                    {
                        multi_hit = true;
                    }
                    hit_node = Some((nidx, v));
                }
            });
            if multi_hit {
                return None;
            }
            let Some((nidx, pval)) = hit_node else {
                continue;
            };
            let def_blk = raw.nodes[nidx].blk;
            let non_null =
                !raw.has_null || is_proven_non_null(func, dom, in_edges, bid, def_blk, pval);
            classify_cluster_op(func, raw, (iid, nidx, pval), offsets, non_null, &mut acc)?;
        }
        for node in &raw.nodes {
            if !term_only_passes_to_cluster(&blk.term, node.param, &raw.nodes, &raw.node_by_block) {
                return None;
            }
        }
    }
    Some((acc.loads, acc.remove, acc.rewrites))
}

fn classify_cluster_op(
    func: &Func,
    raw: &RawCluster,
    (iid, nidx, pval): (InstId, usize, ValueId),
    offsets: &[u32],
    non_null: bool,
    acc: &mut ParamUseAcc,
) -> Option<()> {
    let (shape, has_null) = (raw.shape, raw.has_null);
    let (loads, remove, rewrites) = (&mut acc.loads, &mut acc.remove, &mut acc.rewrites);
    let inst = &func.insts[iid];
    match inst.op {
        Op::LoadField(o, FieldKind::Fixed, off, Repr::Tagged) if o == pval => {
            if !non_null {
                return None;
            }
            let slot_idx = offsets.iter().position(|&k| k == off)?;
            loads.push((iid, inst.result, nidx, slot_idx));
        }
        Op::GuardShape(o, s) if o == pval && s == shape => {
            if !non_null {
                return None;
            }
            remove.push(iid);
        }
        Op::GuardObject(o) | Op::GuardNotRc(o) if o == pval => {
            if !non_null {
                return None;
            }
            remove.push(iid);
        }
        Op::CmpTaggedIdentity(a, b) if a == pval && is_const_null(func, b) => {
            rewrites.push(if has_null {
                ParamRewrite::CmpNull {
                    iid,
                    node_idx: nidx,
                    null_val: b,
                    param_on_lhs: true,
                }
            } else {
                ParamRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(false)))
            });
        }
        Op::CmpTaggedIdentity(a, b) if b == pval && is_const_null(func, a) => {
            rewrites.push(if has_null {
                ParamRewrite::CmpNull {
                    iid,
                    node_idx: nidx,
                    null_val: a,
                    param_on_lhs: false,
                }
            } else {
                ParamRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(false)))
            });
        }
        Op::ToBool(o) if o == pval => {
            rewrites.push(if non_null {
                ParamRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(true)))
            } else {
                ParamRewrite::IsNonNull {
                    iid,
                    node_idx: nidx,
                }
            });
        }
        Op::TestShape(o, s) if o == pval => {
            rewrites.push(if non_null {
                ParamRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(s == shape)))
            } else if s != shape {
                ParamRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(false)))
            } else {
                ParamRewrite::IsNonNull {
                    iid,
                    node_idx: nidx,
                }
            });
        }
        Op::TestNotRc(o) if o == pval => {
            rewrites.push(ParamRewrite::ReplaceOp(
                iid,
                Op::Const(ConstVal::Bool(true)),
            ));
        }
        _ => return None,
    }
    Some(())
}

fn append_entry_const(func: &mut Func, c: ConstVal, ty: TypeSet) -> ValueId {
    let entry = func.entry;
    let iid = func.insts.push(Inst {
        op: Op::Const(c),
        result: None,
        fs: None,
    });
    let val = func.values.push(ValueData {
        repr: Repr::Tagged,
        ty,
        def: Def::Inst(iid),
    });
    func.insts[iid].result = Some(val);
    func.blocks[entry].insts.push(iid);
    val
}

fn commit_merge_phi(func: &mut Func, plan: &MergePhiPlan) -> PassStats {
    let mut stats = PassStats::default();
    let undef_val = append_entry_const(func, ConstVal::Undefined, TypeSet::UNDEFINED);
    let null_val = plan
        .has_null
        .then(|| append_entry_const(func, ConstVal::Null, TypeSet::NULL));

    let (node_field_phis, node_ex_phis) = create_cluster_scalar_params(func, plan);
    let (repls, remove, rewrites, all_allocs) =
        collect_cluster_edits(plan, &node_field_phis, &node_ex_phis, undef_val);

    let commit_phis = MergeCommitPhis {
        field_phis: &node_field_phis,
        ex_phis: &node_ex_phis,
        undef_val,
        null_val,
        repls: &repls,
    };
    patch_merge_frame_states(
        func,
        plan,
        &node_field_phis,
        &node_ex_phis,
        &all_allocs,
        &repls,
        &mut stats,
    );
    rewrite_cluster_edges(func, plan, &commit_phis);

    for node in &plan.nodes {
        func.blocks[node.blk].params.remove(node.p_idx);
        for (new_idx, &p) in func.blocks[node.blk].params.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            {
                func.values[p].def = Def::Param(node.blk, new_idx as u16);
            }
        }
    }
    for (iid, op) in rewrites {
        func.insts[iid].op = op;
        stats.simplified += 1;
    }
    replace_uses(func, &repls);
    for b_idx in 0..func.blocks.len() {
        let blk = &mut func.blocks[BlockId::from_index(b_idx)];
        let before = blk.insts.len();
        blk.insts.retain(|iid| !remove.contains(iid));
        stats.eliminated += before - blk.insts.len();
    }
    stats
}

fn create_cluster_scalar_params(
    func: &mut Func,
    plan: &MergePhiPlan,
) -> (Vec<Vec<ValueId>>, Vec<Option<ValueId>>) {
    let mut node_field_phis = Vec::with_capacity(plan.nodes.len());
    let mut node_ex_phis = Vec::with_capacity(plan.nodes.len());
    for node in &plan.nodes {
        let mut fphis = Vec::with_capacity(plan.offsets.len());
        for _ in &plan.offsets {
            #[allow(clippy::cast_possible_truncation)]
            let idx = func.blocks[node.blk].params.len() as u16;
            let v = func.values.push(ValueData {
                repr: Repr::Tagged,
                ty: TypeSet::ANY,
                def: Def::Param(node.blk, idx),
            });
            func.blocks[node.blk].params.push(v);
            fphis.push(v);
        }
        let ex_phi = plan.has_null.then(|| {
            #[allow(clippy::cast_possible_truncation)]
            let idx = func.blocks[node.blk].params.len() as u16;
            let v = func.values.push(ValueData {
                repr: Repr::Tagged,
                ty: TypeSet::NULL | TypeSet::UNDEFINED,
                def: Def::Param(node.blk, idx),
            });
            func.blocks[node.blk].params.push(v);
            v
        });
        node_field_phis.push(fphis);
        node_ex_phis.push(ex_phi);
    }
    (node_field_phis, node_ex_phis)
}

type ClusterEdits = (
    HashMap<ValueId, ValueId>,
    HashSet<InstId>,
    Vec<(InstId, Op)>,
    Vec<MergeAllocInfo>,
);

fn collect_cluster_edits(
    plan: &MergePhiPlan,
    node_field_phis: &[Vec<ValueId>],
    node_ex_phis: &[Option<ValueId>],
    undef_val: ValueId,
) -> ClusterEdits {
    let mut repls: HashMap<ValueId, ValueId> = HashMap::new();
    let mut remove: HashSet<InstId> = plan.param_remove.iter().copied().collect();
    let mut rewrites: Vec<(InstId, Op)> = Vec::new();
    for &(iid, res, nidx, slot_idx) in &plan.param_loads {
        remove.insert(iid);
        if let Some(r) = res {
            repls.insert(r, node_field_phis[nidx][slot_idx]);
        }
    }
    for pr in &plan.param_rewrites {
        match *pr {
            ParamRewrite::ReplaceOp(iid, ref op) => rewrites.push((iid, op.clone())),
            ParamRewrite::CmpNull {
                iid,
                node_idx,
                null_val: nv,
                param_on_lhs,
            } => {
                if let Some(ex) = node_ex_phis[node_idx] {
                    let op = if param_on_lhs {
                        Op::CmpTaggedIdentity(ex, nv)
                    } else {
                        Op::CmpTaggedIdentity(nv, ex)
                    };
                    rewrites.push((iid, op));
                }
            }
            ParamRewrite::IsNonNull { iid, node_idx } => {
                if let Some(ex) = node_ex_phis[node_idx] {
                    rewrites.push((iid, Op::CmpTaggedIdentity(ex, undef_val)));
                }
            }
        }
    }
    let all_allocs: Vec<MergeAllocInfo> = plan.allocs.values().cloned().collect();
    for info in &all_allocs {
        remove.extend(info.remove_insts.iter().copied());
        rewrites.extend(info.rewrites.iter().cloned());
        for &(_, res, val) in &info.local_loads {
            repls.insert(res, resolve_root(val, &repls));
        }
    }
    (repls, remove, rewrites, all_allocs)
}

fn patch_merge_frame_states(
    func: &mut Func,
    plan: &MergePhiPlan,
    node_field_phis: &[Vec<ValueId>],
    node_ex_phis: &[Option<ValueId>],
    all_allocs: &[MergeAllocInfo],
    repls: &HashMap<ValueId, ValueId>,
    stats: &mut PassStats,
) {
    let node_aids: Vec<(ValueId, crate::index::AllocId)> = plan
        .nodes
        .iter()
        .enumerate()
        .map(|(nidx, node)| {
            let aid = func.allocations.push(VirtualObject {
                shape: plan.shape,
                words: plan.words,
                field_offsets: plan.offsets.clone(),
                fields: node_field_phis[nidx]
                    .iter()
                    .map(|&v| FsValue::Value(v))
                    .collect(),
                existing: node_ex_phis[nidx].map(FsValue::Value),
            });
            (node.param, aid)
        })
        .collect();

    for &(param, param_aid) in &node_aids {
        for b_idx in 0..func.blocks.len() {
            let bid = BlockId::from_index(b_idx);
            let insts = func.blocks[bid].insts.clone();
            for iid in insts {
                if let Some(orig_fs) = func.insts[iid].fs
                    && fs_mentions_val(func, orig_fs, param)
                {
                    let new_fs =
                        clone_fs_replacing(func, orig_fs, param, FsValue::Materialize(param_aid));
                    func.insts[iid].fs = Some(new_fs);
                    stats.simplified += 1;
                }
            }
            if let Terminator::Deopt { fs: orig_fs, .. } = func.blocks[bid].term
                && fs_mentions_val(func, orig_fs, param)
            {
                let new_fs =
                    clone_fs_replacing(func, orig_fs, param, FsValue::Materialize(param_aid));
                if let Terminator::Deopt { ref mut fs, .. } = func.blocks[bid].term {
                    *fs = new_fs;
                }
                stats.simplified += 1;
            }
        }
    }

    for info in all_allocs {
        for (site, orig_fs, raw_fields) in &info.fs_sites {
            let fields = raw_fields
                .iter()
                .map(|&fv| match fv {
                    FsValue::Value(v) => FsValue::Value(resolve_root(v, repls)),
                    other => other,
                })
                .collect();
            let aid = func.allocations.push(VirtualObject {
                shape: info.shape,
                words: info.words,
                field_offsets: plan.offsets.clone(),
                fields,
                existing: None,
            });
            let cur_fs = match *site {
                Ok(iid) => func.insts[iid].fs.unwrap_or(*orig_fs),
                Err(bid) => match func.blocks[bid].term {
                    Terminator::Deopt { fs, .. } => fs,
                    _ => *orig_fs,
                },
            };
            if fs_mentions_val(func, cur_fs, info.obj) {
                let new_fs = clone_fs_replacing(func, cur_fs, info.obj, FsValue::Materialize(aid));
                match *site {
                    Ok(iid) => func.insts[iid].fs = Some(new_fs),
                    Err(bid) => {
                        if let Terminator::Deopt { ref mut fs, .. } = func.blocks[bid].term {
                            *fs = new_fs;
                        }
                    }
                }
                stats.simplified += 1;
            }
        }
    }
}

fn rewrite_cluster_edges(func: &mut Func, plan: &MergePhiPlan, phis: &MergeCommitPhis<'_>) {
    let (node_field_phis, node_ex_phis, undef_val, null_val, repls) = (
        phis.field_phis,
        phis.ex_phis,
        phis.undef_val,
        phis.null_val,
        phis.repls,
    );
    let rewrite_edge = |target: BlockId, args: &mut Vec<ValueId>| {
        let Some(&nidx) = plan.node_by_block.get(&target) else {
            return;
        };
        let p_idx = plan.nodes[nidx].p_idx;
        let old_arg = args[p_idx];
        if let Some(&up_idx) = plan.node_by_param.get(&old_arg) {
            args.extend_from_slice(&node_field_phis[up_idx]);
            if let Some(ex) = node_ex_phis[up_idx] {
                args.push(ex);
            }
        } else if let Some(binfo) = plan.allocs.get(&old_arg) {
            for off in &plan.offsets {
                args.push(resolve_root(binfo.final_slots[off], repls));
            }
            if plan.has_null {
                args.push(undef_val);
            }
        } else if let Some(nv) = null_val {
            // Fill field slots with `Null` on null edges so nested virtual objects stored in
            // fields (e.g. `HitInfo.point: Vec3`) also form clean `Phi(Null, Allocate)` clusters
            // on the next SRA iteration; deopt ignores fields whenever `existing` is `Null`.
            for _ in &plan.offsets {
                args.push(nv);
            }
            args.push(nv);
        }
        args.remove(p_idx);
    };

    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        match &mut func.blocks[bid].term {
            Terminator::Jump { target, args } => rewrite_edge(*target, args),
            Terminator::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => {
                rewrite_edge(*then_target, then_args);
                rewrite_edge(*else_target, else_args);
            }
            Terminator::Switch {
                cases,
                default_target,
                default_args,
                ..
            } => {
                for (_, target, args) in cases {
                    rewrite_edge(*target, args);
                }
                rewrite_edge(*default_target, default_args);
            }
            Terminator::Return(_) | Terminator::Deopt { .. } => {}
        }
    }
}
