//! Loop-carried block-parameter scalar replacement (Loop Phi SRA).
//!
//! Eliminates repeated same-shape heap allocations fed back through a loop-header block
//! parameter (`let a = init; for (...) a = new A(...);`), including:
//! - Loop-internal acyclic merge back-edges (`if (cond) a = new A(...);` joined before header);
//! - Nullable loop phis initialized to `null` (`let best = null; for (...) if (...) best = hit;`);
//! - External initial objects (`existing` slot preserves JS identity on iteration 0 deopt/exit);
//! - Single lazy exit materialization when the loop-carried object escapes only after loop exit
//!   (e.g. `return color;` or `return closest;`), keeping the loop body 100% allocation-free.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::index::{BlockId, FsId, HeapRef, Idx, InstId, ValueId};
use crate::ir::{
    Block, ConstVal, Def, FieldKind, FsValue, Func, Inst, Op, Repr, Terminator, TypeSet, ValueData,
    VirtualObject,
};
use crate::pass::PassStats;
use crate::pass::escape::{clone_fs_replacing, fs_mentions_val};
use crate::pass::merge_sra::{is_const_null, is_proven_non_null};
use crate::pass::rewrite::{
    build_osr_entry_fs, can_build_osr_entry_fs, clone_fs_substituting, compact_func, replace_uses,
    resolve_root, rewrite_op_operands,
};
use crate::verify::DomTree;

/// Maximum number of loop-internal merge block parameters folded together with the header phi.
const MAX_INNER_MERGES: usize = 16;

#[derive(Clone, Copy)]
struct MergeSlot {
    blk: BlockId,
    p_idx: usize,
    param: ValueId,
}

#[derive(Clone)]
struct LocalAllocInfo {
    obj: ValueId,
    shape: HeapRef,
    words: u16,
    final_slots: BTreeMap<u32, ValueId>,
    local_loads: Vec<(InstId, ValueId, ValueId)>,
    remove_insts: Vec<InstId>,
    rewrites: Vec<(InstId, Op)>,
    fs_sites: Vec<(Result<InstId, BlockId>, FsId, Vec<FsValue>)>,
}

#[derive(Clone, Copy)]
enum PreFsPlan {
    AlreadyGuarded,
    OsrEntry,
    CloneHeader(FsId),
}

enum InitMode {
    EliminateAlloc(Box<LocalAllocInfo>),
    ExternalObject(PreFsPlan),
    Null,
}

enum NodeRewrite {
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

struct ExitMatPlan {
    exit_bb: BlockId,
    /// Earliest post-loop escaping instruction in `exit_bb`, or `None` to insert before terminator.
    insert_before_inst: Option<InstId>,
}

struct LoopPhiPlan {
    /// `nodes[0]` is the loop header phi; `nodes[1..]` are loop-internal acyclic merge phis.
    nodes: Vec<MergeSlot>,
    node_by_param: HashMap<ValueId, usize>,
    node_by_block: HashMap<BlockId, usize>,
    pre: BlockId,
    init_val: ValueId,
    shape: HeapRef,
    words: u16,
    offsets: Vec<u32>,
    init_mode: InitMode,
    is_nullable: bool,
    back_allocs: HashMap<ValueId, LocalAllocInfo>,
    /// `(iid, result, node_idx, slot_idx)` for scalarized fixed-field loads.
    node_loads: Vec<(InstId, Option<ValueId>, usize, usize)>,
    node_remove: Vec<InstId>,
    node_rewrites: Vec<NodeRewrite>,
    exit_mat: Option<ExitMatPlan>,
}

/// Performs one loop-carried block-parameter SRA step if an eligible candidate exists.
pub(crate) fn run_loop_phi_sra_once(func: &mut Func) -> PassStats {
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
    let ctx = LoopFuncCtx {
        func,
        dom: &dom,
        in_edges: &in_edges,
        inst_block: &inst_block,
    };

    for &header in dom.rpo() {
        let edges = &in_edges[header.index()];
        let mut entry_edges = Vec::new();
        let mut back_edges = Vec::new();
        for (src, args) in edges {
            if dom.dominates(header, *src) {
                back_edges.push((*src, args.as_slice()));
            } else {
                entry_edges.push((*src, args.as_slice()));
            }
        }
        if entry_edges.len() != 1 || back_edges.is_empty() {
            continue;
        }
        let (pre, pre_args) = entry_edges[0];
        let header_cfg = LoopHeaderCfg {
            header,
            pre,
            pre_args,
            back_edges: &back_edges,
        };
        for p_idx in 0..func.blocks[header].params.len() {
            let param = func.blocks[header].params[p_idx];
            if func.values[param].repr != Repr::Tagged {
                continue;
            }
            if let Some(plan) = analyze_loop_phi(&ctx, &header_cfg, p_idx, param) {
                let stats = commit_loop_phi(func, plan);
                compact_func(func, None);
                return stats;
            }
        }
    }
    PassStats::default()
}

struct LoopFuncCtx<'a> {
    func: &'a Func,
    dom: &'a DomTree,
    in_edges: &'a [Vec<(BlockId, Vec<ValueId>)>],
    inst_block: &'a [Option<BlockId>],
}

struct LoopHeaderCfg<'a> {
    header: BlockId,
    pre: BlockId,
    pre_args: &'a [ValueId],
    back_edges: &'a [(BlockId, &'a [ValueId])],
}

#[derive(Clone, Copy)]
struct AllocTarget {
    obj: ValueId,
    shape: HeapRef,
    words: u16,
}

struct LocalAllocSeed<'a> {
    target: AllocTarget,
    alloc_iid: InstId,
    alloc_blk: BlockId,
    offsets: &'a [u32],
    non_local_fs_blocks: &'a [BlockId],
    remove_insts: Vec<InstId>,
    rewrites: Vec<(InstId, Op)>,
}

struct NodeUseAcc {
    loads: Vec<(InstId, Option<ValueId>, usize, usize)>,
    remove: Vec<InstId>,
    rewrites: Vec<NodeRewrite>,
    escape_sites: Vec<(BlockId, Option<usize>)>,
}

#[derive(Clone, Copy)]
struct NodeInstSite {
    bid: BlockId,
    pos: usize,
    iid: InstId,
    nidx: usize,
    p: ValueId,
    non_null_ok: bool,
    in_loop: bool,
}

struct CommitPhis<'a> {
    field_phis: &'a [Vec<ValueId>],
    existing_phis: &'a [Option<ValueId>],
    repls: &'a HashMap<ValueId, ValueId>,
}

struct BackCluster {
    nodes: Vec<MergeSlot>,
    node_by_param: HashMap<ValueId, usize>,
    node_by_block: HashMap<BlockId, usize>,
    shape: HeapRef,
    words: u16,
    back_alloc_ids: Vec<ValueId>,
    has_null_back: bool,
}

fn analyze_loop_phi(
    ctx: &LoopFuncCtx<'_>,
    cfg: &LoopHeaderCfg<'_>,
    p_idx: usize,
    param: ValueId,
) -> Option<LoopPhiPlan> {
    let init_val = *cfg.pre_args.get(p_idx)?;
    if init_val == param {
        return None;
    }

    let loop_blocks =
        collect_natural_loop_blocks(ctx.dom, ctx.in_edges, cfg.header, cfg.back_edges);
    let cluster = collect_back_cluster(ctx, &loop_blocks, cfg, p_idx, param)?;

    let mut forbidden_stored: HashSet<ValueId> = cluster.back_alloc_ids.iter().copied().collect();
    for node in &cluster.nodes {
        forbidden_stored.insert(node.param);
    }

    let mut back_allocs: HashMap<ValueId, LocalAllocInfo> = HashMap::new();
    let mut expected_offsets: Option<Vec<u32>> = None;
    for &bv in &cluster.back_alloc_ids {
        let target = AllocTarget {
            obj: bv,
            shape: cluster.shape,
            words: cluster.words,
        };
        let info = analyze_local_alloc(ctx, target, &cluster.nodes, &forbidden_stored, None)?;
        let offs: Vec<u32> = info.final_slots.keys().copied().collect();
        if offs.is_empty() {
            return None;
        }
        match &expected_offsets {
            None => expected_offsets = Some(offs),
            Some(prev) if *prev == offs => {}
            Some(_) => return None,
        }
        back_allocs.insert(bv, info);
    }
    let offsets = expected_offsets?;

    let init_mode = select_init_mode(ctx, cfg, &cluster, init_val, &offsets, &forbidden_stored)?;
    let is_nullable = matches!(init_mode, InitMode::Null) || cluster.has_null_back;

    let (node_loads, node_remove, node_rewrites, escape_sites) =
        analyze_cluster_uses(ctx, &loop_blocks, &cluster, &offsets, is_nullable)?;

    let exit_mat = if escape_sites.is_empty() {
        None
    } else {
        Some(plan_exit_materialization(
            ctx.func,
            ctx.dom,
            ctx.in_edges,
            &loop_blocks,
            cfg.header,
            &escape_sites,
        )?)
    };

    Some(LoopPhiPlan {
        nodes: cluster.nodes,
        node_by_param: cluster.node_by_param,
        node_by_block: cluster.node_by_block,
        pre: cfg.pre,
        init_val,
        shape: cluster.shape,
        words: cluster.words,
        offsets,
        init_mode,
        is_nullable,
        back_allocs,
        node_loads,
        node_remove,
        node_rewrites,
        exit_mat,
    })
}

fn select_init_mode(
    ctx: &LoopFuncCtx<'_>,
    cfg: &LoopHeaderCfg<'_>,
    cluster: &BackCluster,
    init_val: ValueId,
    offsets: &[u32],
    forbidden_stored: &HashSet<ValueId>,
) -> Option<InitMode> {
    if is_const_null(ctx.func, init_val) {
        return Some(InitMode::Null);
    }
    let target = AllocTarget {
        obj: init_val,
        shape: cluster.shape,
        words: cluster.words,
    };
    if let Some(init_info) = try_analyze_init_alloc(
        ctx,
        target,
        &cluster.nodes,
        cfg.pre,
        offsets,
        forbidden_stored,
    ) {
        return Some(InitMode::EliminateAlloc(Box::new(init_info)));
    }
    // Keep `ExternalObject` non-nullable so `existing_phi` distinguishes initial external
    // object vs fresh allocation (`Undefined`) without colliding with `Null`.
    if cluster.has_null_back
        || !matches!(ctx.func.blocks[cfg.pre].term, Terminator::Jump { target, .. } if target == cfg.header)
    {
        return None;
    }
    let pre_fs = if pre_already_guards_shape(ctx.func, cfg.pre, init_val, cluster.shape) {
        PreFsPlan::AlreadyGuarded
    } else {
        find_or_plan_pre_fs(
            ctx.func,
            ctx.dom,
            ctx.inst_block,
            cfg.header,
            cfg.pre,
            cfg.pre_args,
        )?
    };
    Some(InitMode::ExternalObject(pre_fs))
}

fn collect_natural_loop_blocks(
    dom: &DomTree,
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    header: BlockId,
    back_edges: &[(BlockId, &[ValueId])],
) -> HashSet<BlockId> {
    let mut blocks = HashSet::from([header]);
    let mut stack: Vec<BlockId> = back_edges.iter().map(|&(src, _)| src).collect();
    while let Some(b) = stack.pop() {
        if blocks.insert(b) {
            for &(pred, _) in &in_edges[b.index()] {
                if dom.dominates(header, pred) && !blocks.contains(&pred) {
                    stack.push(pred);
                }
            }
        }
    }
    blocks
}

fn collect_back_cluster(
    ctx: &LoopFuncCtx<'_>,
    loop_blocks: &HashSet<BlockId>,
    cfg: &LoopHeaderCfg<'_>,
    p_idx: usize,
    param: ValueId,
) -> Option<BackCluster> {
    let (func, dom, in_edges, inst_block) = (ctx.func, ctx.dom, ctx.in_edges, ctx.inst_block);
    let header = cfg.header;
    let back_edges = cfg.back_edges;
    let mut nodes = vec![MergeSlot {
        blk: header,
        p_idx,
        param,
    }];
    let mut node_by_param: HashMap<ValueId, usize> = HashMap::from([(param, 0)]);
    let mut node_by_block: HashMap<BlockId, usize> = HashMap::from([(header, 0)]);
    let mut shape_words: Option<(HeapRef, u16)> = None;
    let mut back_alloc_ids: Vec<ValueId> = Vec::new();
    let mut has_null_back = false;

    let mut inspect_edge_val = |src: BlockId,
                                bv: ValueId,
                                nodes: &mut Vec<MergeSlot>,
                                node_by_param: &mut HashMap<ValueId, usize>,
                                node_by_block: &mut HashMap<BlockId, usize>|
     -> Option<()> {
        if bv == param || node_by_param.contains_key(&bv) {
            return Some(());
        }
        if is_const_null(func, bv) {
            has_null_back = true;
            return Some(());
        }
        match func.values[bv].def {
            Def::Inst(alloc_iid) => {
                let Op::Allocate(s, w) = func.insts[alloc_iid].op else {
                    return None;
                };
                let alloc_blk = inst_block[alloc_iid.index()]?;
                if !dom.dominates(header, alloc_blk) || !dom.dominates(alloc_blk, src) {
                    return None;
                }
                match shape_words {
                    None => shape_words = Some((s, w)),
                    Some((es, ew)) if es == s && ew == w => {}
                    Some(_) => return None,
                }
                if !back_alloc_ids.contains(&bv) {
                    back_alloc_ids.push(bv);
                }
                Some(())
            }
            Def::Param(m_blk, m_idx_u16) => {
                if nodes.len() > MAX_INNER_MERGES
                    || m_blk == header
                    || !loop_blocks.contains(&m_blk)
                    || !dom.dominates(header, m_blk)
                    || node_by_block.contains_key(&m_blk)
                    || func.values[bv].repr != Repr::Tagged
                {
                    return None;
                }
                let m_edges = &in_edges[m_blk.index()];
                if m_edges.len() < 2 || m_edges.iter().any(|(s, _)| dom.dominates(m_blk, *s)) {
                    return None;
                }
                let next_idx = nodes.len();
                nodes.push(MergeSlot {
                    blk: m_blk,
                    p_idx: usize::from(m_idx_u16),
                    param: bv,
                });
                node_by_param.insert(bv, next_idx);
                node_by_block.insert(m_blk, next_idx);
                Some(())
            }
        }
    };

    for &(src, args) in back_edges {
        let bv = *args.get(p_idx)?;
        inspect_edge_val(src, bv, &mut nodes, &mut node_by_param, &mut node_by_block)?;
    }

    let mut cursor = 1usize;
    while cursor < nodes.len() {
        let cur = nodes[cursor];
        cursor += 1;
        for (src, args) in &in_edges[cur.blk.index()] {
            let bv = *args.get(cur.p_idx)?;
            inspect_edge_val(*src, bv, &mut nodes, &mut node_by_param, &mut node_by_block)?;
        }
    }

    let (shape, words) = shape_words?;
    (!back_alloc_ids.is_empty()).then_some(BackCluster {
        nodes,
        node_by_param,
        node_by_block,
        shape,
        words,
        back_alloc_ids,
        has_null_back,
    })
}

fn try_analyze_init_alloc(
    ctx: &LoopFuncCtx<'_>,
    target: AllocTarget,
    nodes: &[MergeSlot],
    pre: BlockId,
    offsets: &[u32],
    forbidden_stored: &HashSet<ValueId>,
) -> Option<LocalAllocInfo> {
    let Def::Inst(iid) = ctx.func.values[target.obj].def else {
        return None;
    };
    let Op::Allocate(s, w) = ctx.func.insts[iid].op else {
        return None;
    };
    if s != target.shape || w != target.words {
        return None;
    }
    let alloc_blk = ctx.inst_block[iid.index()]?;
    if !ctx.dom.dominates(alloc_blk, pre) {
        return None;
    }
    let info = analyze_local_alloc(ctx, target, nodes, forbidden_stored, Some(pre))?;
    let init_offs: Vec<u32> = info.final_slots.keys().copied().collect();
    (init_offs == offsets).then_some(info)
}

fn analyze_local_alloc(
    ctx: &LoopFuncCtx<'_>,
    target: AllocTarget,
    nodes: &[MergeSlot],
    forbidden_stored: &HashSet<ValueId>,
    only_from_pre: Option<BlockId>,
) -> Option<LocalAllocInfo> {
    let (func, dom, inst_block) = (ctx.func, ctx.dom, ctx.inst_block);
    let AllocTarget { obj, shape, .. } = target;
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
                        if o == obj
                            && bid == alloc_blk
                            && val != obj
                            && !forbidden_stored.contains(&val) =>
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
                    Op::CmpTaggedIdentity(a, b)
                        if (a == obj && is_const_null(func, b))
                            || (b == obj && is_const_null(func, a)) =>
                    {
                        rewrites.push((iid, Op::Const(ConstVal::Bool(false))));
                    }
                    Op::ToBool(o) if o == obj => {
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
        if !term_only_passes_to_cluster_slots(&blk.term, obj, bid, nodes, only_from_pre) {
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
    simulate_local_alloc(
        func,
        LocalAllocSeed {
            target,
            alloc_iid,
            alloc_blk,
            offsets: &offsets,
            non_local_fs_blocks: &non_local_fs_blocks,
            remove_insts,
            rewrites,
        },
    )
}

fn simulate_local_alloc(func: &Func, seed: LocalAllocSeed<'_>) -> Option<LocalAllocInfo> {
    let LocalAllocSeed {
        target: AllocTarget { obj, shape, words },
        alloc_iid,
        alloc_blk,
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

    Some(LocalAllocInfo {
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

fn term_only_passes_to_cluster_slots(
    term: &Terminator,
    val: ValueId,
    bid: BlockId,
    nodes: &[MergeSlot],
    only_from_pre: Option<BlockId>,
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
    if let Some(req_pre) = only_from_pre
        && bid != req_pre
    {
        return false;
    }
    let mut allowed = 0usize;
    term.visit_edges(|dst, args| {
        let targets = if only_from_pre.is_some() {
            &nodes[..1]
        } else {
            nodes
        };
        if targets
            .iter()
            .any(|n| n.blk == dst && args.get(n.p_idx).copied() == Some(val))
        {
            allowed += 1;
        }
    });
    total == allowed
}

type ClusterUses = (
    Vec<(InstId, Option<ValueId>, usize, usize)>,
    Vec<InstId>,
    Vec<NodeRewrite>,
    Vec<(BlockId, Option<usize>)>,
);

fn analyze_cluster_uses(
    ctx: &LoopFuncCtx<'_>,
    loop_blocks: &HashSet<BlockId>,
    cluster: &BackCluster,
    offsets: &[u32],
    is_nullable: bool,
) -> Option<ClusterUses> {
    let (func, dom, in_edges) = (ctx.func, ctx.dom, ctx.in_edges);
    let mut acc = NodeUseAcc {
        loads: Vec::new(),
        remove: Vec::new(),
        rewrites: Vec::new(),
        escape_sites: Vec::new(),
    };
    let mut saw_any_use = false;

    let header_param = cluster.nodes[0].param;

    for (bid, blk) in func.blocks.iter_enumerated() {
        let in_loop = loop_blocks.contains(&bid);
        for (pos, &iid) in blk.insts.iter().enumerate() {
            let inst = &func.insts[iid];
            let mut hit_node: Option<usize> = None;
            let mut hit_count = 0usize;
            inst.op.visit_operands(|v| {
                if let Some(&nidx) = cluster.node_by_param.get(&v) {
                    hit_count += 1;
                    hit_node = Some(nidx);
                }
            });
            if hit_count == 0 {
                continue;
            }
            saw_any_use = true;
            if hit_count > 1 {
                if !in_loop
                    && hit_node == Some(0)
                    && only_hits_header_param(&inst.op, header_param, &cluster.node_by_param)
                {
                    acc.escape_sites.push((bid, Some(pos)));
                    continue;
                }
                return None;
            }
            let nidx = hit_node?;
            let node = cluster.nodes[nidx];
            let p = node.param;
            let non_null_ok =
                !is_nullable || is_proven_non_null(func, dom, in_edges, bid, node.blk, p);
            let site = NodeInstSite {
                bid,
                pos,
                iid,
                nidx,
                p,
                non_null_ok,
                in_loop,
            };
            classify_node_inst(func, site, cluster.shape, offsets, is_nullable, &mut acc)?;
        }

        // Check terminator operands for every cluster node.
        for (nidx, node) in cluster.nodes.iter().enumerate() {
            if !term_only_passes_to_cluster_slots(&blk.term, node.param, bid, &cluster.nodes, None)
            {
                if !in_loop && nidx == 0 {
                    saw_any_use = true;
                    acc.escape_sites.push((bid, None));
                } else {
                    return None;
                }
            }
        }
    }

    saw_any_use.then_some((acc.loads, acc.remove, acc.rewrites, acc.escape_sites))
}

fn classify_node_inst(
    func: &Func,
    site: NodeInstSite,
    shape: HeapRef,
    offsets: &[u32],
    is_nullable: bool,
    acc: &mut NodeUseAcc,
) -> Option<()> {
    let NodeInstSite {
        bid,
        pos,
        iid,
        nidx,
        p,
        non_null_ok,
        in_loop,
    } = site;
    let inst = &func.insts[iid];
    match inst.op {
        Op::LoadField(o, FieldKind::Fixed, off, Repr::Tagged) if o == p && non_null_ok => {
            let slot_idx = offsets.iter().position(|&k| k == off)?;
            acc.loads.push((iid, inst.result, nidx, slot_idx));
        }
        Op::GuardShape(o, s) if o == p && s == shape && non_null_ok => {
            acc.remove.push(iid);
        }
        Op::GuardObject(o) | Op::GuardNotRc(o) if o == p && non_null_ok => {
            acc.remove.push(iid);
        }
        Op::TestShape(o, s) if o == p && non_null_ok => {
            acc.rewrites.push(NodeRewrite::ReplaceOp(
                iid,
                Op::Const(ConstVal::Bool(s == shape)),
            ));
        }
        Op::TestNotRc(o) if o == p => {
            acc.rewrites
                .push(NodeRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(true))));
        }
        Op::CmpTaggedIdentity(a, b) if a == p && is_const_null(func, b) => {
            acc.rewrites.push(if is_nullable {
                NodeRewrite::CmpNull {
                    iid,
                    node_idx: nidx,
                    null_val: b,
                    param_on_lhs: true,
                }
            } else {
                NodeRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(false)))
            });
        }
        Op::CmpTaggedIdentity(a, b) if b == p && is_const_null(func, a) => {
            acc.rewrites.push(if is_nullable {
                NodeRewrite::CmpNull {
                    iid,
                    node_idx: nidx,
                    null_val: a,
                    param_on_lhs: false,
                }
            } else {
                NodeRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(false)))
            });
        }
        Op::ToBool(o) if o == p => {
            acc.rewrites.push(if is_nullable {
                NodeRewrite::IsNonNull {
                    iid,
                    node_idx: nidx,
                }
            } else {
                NodeRewrite::ReplaceOp(iid, Op::Const(ConstVal::Bool(true)))
            });
        }
        _ if !in_loop && nidx == 0 => {
            acc.escape_sites.push((bid, Some(pos)));
        }
        _ => return None,
    }
    Some(())
}

fn only_hits_header_param(
    op: &Op,
    header_param: ValueId,
    node_by_param: &HashMap<ValueId, usize>,
) -> bool {
    let mut ok = true;
    op.visit_operands(|v| {
        if v != header_param && node_by_param.contains_key(&v) {
            ok = false;
        }
    });
    ok
}

fn plan_exit_materialization(
    func: &Func,
    dom: &DomTree,
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    loop_blocks: &HashSet<BlockId>,
    header: BlockId,
    escape_sites: &[(BlockId, Option<usize>)],
) -> Option<ExitMatPlan> {
    // Find the lowest common dominator of all post-loop escape sites.
    let mut exit_bb = escape_sites[0].0;
    for &(b, _) in &escape_sites[1..] {
        exit_bb = lca_dom(dom, exit_bb, b)?;
    }
    if loop_blocks.contains(&exit_bb) || !dom.dominates(header, exit_bb) {
        return None;
    }
    let exit_in = &in_edges[exit_bb.index()];
    if exit_in.is_empty() || !exit_in.iter().all(|(src, _)| loop_blocks.contains(src)) {
        return None;
    }

    let mut insert_pos = func.blocks[exit_bb].insts.len();
    for &(b, pos_opt) in escape_sites {
        if b == exit_bb
            && let Some(pos) = pos_opt
        {
            insert_pos = insert_pos.min(pos);
        }
    }
    let insert_before_inst = func.blocks[exit_bb].insts.get(insert_pos).copied();
    Some(ExitMatPlan {
        exit_bb,
        insert_before_inst,
    })
}

fn lca_dom(dom: &DomTree, mut a: BlockId, mut b: BlockId) -> Option<BlockId> {
    while a != b {
        if dom.dominates(a, b) {
            return Some(a);
        }
        if dom.dominates(b, a) {
            return Some(b);
        }
        a = dom.idom(a)?;
        if dom.dominates(a, b) {
            return Some(a);
        }
        b = dom.idom(b)?;
    }
    Some(a)
}

fn pre_already_guards_shape(func: &Func, pre: BlockId, val: ValueId, shape: HeapRef) -> bool {
    let mut guarded = false;
    for &iid in &func.blocks[pre].insts {
        let op = &func.insts[iid].op;
        if let Op::GuardShape(o, s) = *op
            && o == val
            && s == shape
        {
            guarded = true;
        } else if !op.effects().writes.is_empty() {
            guarded = false;
        }
    }
    guarded
}

fn find_or_plan_pre_fs(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    header: BlockId,
    pre: BlockId,
    pre_args: &[ValueId],
) -> Option<PreFsPlan> {
    if pre == func.entry
        && let Some((osr_hdr, _)) = func.osr_entry
        && osr_hdr == header
        && can_build_osr_entry_fs(func)
    {
        return Some(PreFsPlan::OsrEntry);
    }
    let map: HashMap<ValueId, ValueId> = func.blocks[header]
        .params
        .iter()
        .copied()
        .zip(pre_args.iter().copied())
        .collect();
    for &iid in &func.blocks[header].insts {
        let inst = &func.insts[iid];
        if let Some(fs_id) = inst.fs
            && func.frame_states[fs_id].outer.is_none()
            && fs_subst_dominated_by(func, dom, inst_block, fs_id, &map, pre)
        {
            return Some(PreFsPlan::CloneHeader(fs_id));
        }
        let eff = inst.op.effects();
        if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
            break;
        }
    }
    None
}

fn fs_subst_dominated_by(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    root: FsId,
    map: &HashMap<ValueId, ValueId>,
    target: BlockId,
) -> bool {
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
                FsValue::Value(v) => {
                    let mapped = map.get(&v).copied().unwrap_or(v);
                    let def_blk = match func.values[mapped].def {
                        Def::Param(b, _) => Some(b),
                        Def::Inst(id) => inst_block[id.index()],
                    };
                    if def_blk.is_none_or(|b| !dom.dominates(b, target)) {
                        return false;
                    }
                }
                FsValue::Materialize(aid) if !seen_alloc.contains(&aid) => {
                    seen_alloc.push(aid);
                    if let Some(o) = func.allocations.get(aid) {
                        o.visit_values(|v| work.push(v));
                    }
                }
                _ => {}
            }
        }
        cur = fs.outer;
    }
    true
}

fn push_block_inst(
    func: &mut Func,
    bid: BlockId,
    op: Op,
    fs: Option<FsId>,
    res: Option<(Repr, TypeSet)>,
) -> Option<ValueId> {
    let iid = func.insts.push(Inst {
        op,
        result: None,
        fs,
    });
    let val = res.map(|(repr, ty)| {
        let v = func.values.push(ValueData {
            repr,
            ty,
            def: Def::Inst(iid),
        });
        func.insts[iid].result = Some(v);
        v
    });
    func.blocks[bid].insts.push(iid);
    val
}

fn new_inst_detached(
    func: &mut Func,
    op: Op,
    fs: Option<FsId>,
    res: Option<(Repr, TypeSet)>,
) -> (InstId, Option<ValueId>) {
    let iid = func.insts.push(Inst {
        op,
        result: None,
        fs,
    });
    let val = res.map(|(repr, ty)| {
        let v = func.values.push(ValueData {
            repr,
            ty,
            def: Def::Inst(iid),
        });
        func.insts[iid].result = Some(v);
        v
    });
    (iid, val)
}

struct InitSetup {
    init_fields: Vec<ValueId>,
    init_existing: Option<ValueId>,
    undef_val: Option<ValueId>,
    null_val: Option<ValueId>,
    init_alloc: Option<LocalAllocInfo>,
}

fn prepare_loop_phi_init(
    func: &mut Func,
    plan: &LoopPhiPlan,
    init_mode: InitMode,
    needs_existing: bool,
) -> InitSetup {
    let header = plan.nodes[0].blk;
    let undef_val = if needs_existing {
        push_block_inst(
            func,
            plan.pre,
            Op::Const(ConstVal::Undefined),
            None,
            Some((Repr::Tagged, TypeSet::UNDEFINED)),
        )
    } else {
        None
    };
    let null_val = if plan.is_nullable {
        push_block_inst(
            func,
            plan.pre,
            Op::Const(ConstVal::Null),
            None,
            Some((Repr::Tagged, TypeSet::NULL)),
        )
    } else {
        None
    };

    match init_mode {
        InitMode::EliminateAlloc(info) => {
            let fields = plan.offsets.iter().map(|o| info.final_slots[o]).collect();
            InitSetup {
                init_fields: fields,
                init_existing: undef_val,
                undef_val,
                null_val,
                init_alloc: Some(*info),
            }
        }
        InitMode::Null => {
            let u = undef_val.expect("undef_val emitted for InitMode::Null");
            let n = null_val.expect("null_val emitted for InitMode::Null");
            let fields = vec![u; plan.offsets.len()];
            InitSetup {
                init_fields: fields,
                init_existing: Some(n),
                undef_val,
                null_val,
                init_alloc: None,
            }
        }
        InitMode::ExternalObject(pre_plan) => {
            emit_pre_shape_guard(func, header, plan.pre, plan.init_val, plan.shape, pre_plan);
            let mut loads = Vec::with_capacity(plan.offsets.len());
            for &off in &plan.offsets {
                if let Some(val) = push_block_inst(
                    func,
                    plan.pre,
                    Op::LoadField(plan.init_val, FieldKind::Fixed, off, Repr::Tagged),
                    None,
                    Some((Repr::Tagged, TypeSet::ANY)),
                ) {
                    loads.push(val);
                }
            }
            InitSetup {
                init_fields: loads,
                init_existing: Some(plan.init_val),
                undef_val,
                null_val,
                init_alloc: None,
            }
        }
    }
}

fn emit_pre_shape_guard(
    func: &mut Func,
    header: BlockId,
    pre: BlockId,
    init_val: ValueId,
    shape: HeapRef,
    pre_plan: PreFsPlan,
) {
    match pre_plan {
        PreFsPlan::AlreadyGuarded => {}
        PreFsPlan::OsrEntry => {
            if let Some(gfs) = build_osr_entry_fs(func) {
                let _ =
                    push_block_inst(func, pre, Op::GuardShape(init_val, shape), Some(gfs), None);
            }
        }
        PreFsPlan::CloneHeader(seed_fs) => {
            let pre_args = match &func.blocks[pre].term {
                Terminator::Jump { args, .. } => args.clone(),
                _ => Vec::new(),
            };
            let map: HashMap<ValueId, ValueId> = func.blocks[header]
                .params
                .iter()
                .take(pre_args.len())
                .copied()
                .zip(pre_args)
                .collect();
            let gfs = clone_fs_substituting(func, seed_fs, &map);
            let _ = push_block_inst(func, pre, Op::GuardShape(init_val, shape), Some(gfs), None);
        }
    }
}

fn patch_cluster_frame_states(
    func: &mut Func,
    plan: &LoopPhiPlan,
    phis: &CommitPhis<'_>,
    all_allocs: &[LocalAllocInfo],
    stats: &mut PassStats,
) {
    let (node_field_phis, node_existing_phis, repls) =
        (phis.field_phis, phis.existing_phis, phis.repls);
    let mut node_aids = Vec::with_capacity(plan.nodes.len());
    for (nidx, _) in plan.nodes.iter().enumerate() {
        let aid = func.allocations.push(VirtualObject {
            shape: plan.shape,
            words: plan.words,
            field_offsets: plan.offsets.clone(),
            fields: node_field_phis[nidx]
                .iter()
                .map(|&v| FsValue::Value(v))
                .collect(),
            existing: node_existing_phis[nidx].map(FsValue::Value),
        });
        node_aids.push(aid);
    }

    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        let insts = func.blocks[bid].insts.clone();
        for iid in insts {
            for (nidx, node) in plan.nodes.iter().enumerate() {
                if let Some(orig_fs) = func.insts[iid].fs
                    && fs_mentions_val(func, orig_fs, node.param)
                {
                    let new_fs = clone_fs_replacing(
                        func,
                        orig_fs,
                        node.param,
                        FsValue::Materialize(node_aids[nidx]),
                    );
                    func.insts[iid].fs = Some(new_fs);
                    stats.simplified += 1;
                }
            }
        }
        for (nidx, node) in plan.nodes.iter().enumerate() {
            if let Terminator::Deopt { fs: orig_fs, .. } = func.blocks[bid].term
                && fs_mentions_val(func, orig_fs, node.param)
            {
                let new_fs = clone_fs_replacing(
                    func,
                    orig_fs,
                    node.param,
                    FsValue::Materialize(node_aids[nidx]),
                );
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

fn rewrite_cluster_edges(
    func: &mut Func,
    plan: &LoopPhiPlan,
    setup: &InitSetup,
    phis: &CommitPhis<'_>,
) {
    let (node_field_phis, node_existing_phis, repls) =
        (phis.field_phis, phis.existing_phis, phis.repls);
    let header = plan.nodes[0].blk;
    let values = &func.values;
    let insts = &func.insts;
    let is_null_val = |v: ValueId| -> bool {
        matches!(
            values[v].def,
            Def::Inst(iid)
                if matches!(
                    insts[iid].op,
                    Op::Const(ConstVal::Null | ConstVal::Raw(boa_jit_abi::RawValue::NULL))
                )
        )
    };
    let rewrite_edge = |src: BlockId, dst: BlockId, args: &mut Vec<ValueId>| {
        let Some(&dst_nidx) = plan.node_by_block.get(&dst) else {
            return;
        };
        let p_idx = plan.nodes[dst_nidx].p_idx;
        let old_arg = args[p_idx];
        let wants_ex = node_existing_phis[dst_nidx].is_some();

        if dst == header && src == plan.pre && old_arg == plan.init_val {
            for &v in &setup.init_fields {
                args.push(resolve_root(v, repls));
            }
            if wants_ex && let Some(ex) = setup.init_existing {
                args.push(resolve_root(ex, repls));
            }
        } else if let Some(&src_nidx) = plan.node_by_param.get(&old_arg) {
            args.extend_from_slice(&node_field_phis[src_nidx]);
            if wants_ex && let Some(ex) = node_existing_phis[src_nidx] {
                args.push(ex);
            }
        } else if let Some(binfo) = plan.back_allocs.get(&old_arg) {
            for off in &plan.offsets {
                args.push(resolve_root(binfo.final_slots[off], repls));
            }
            if wants_ex && let Some(u) = setup.undef_val {
                args.push(u);
            }
        } else if is_null_val(old_arg) {
            if let Some(u) = setup.undef_val {
                for _ in &plan.offsets {
                    args.push(u);
                }
            }
            if wants_ex && let Some(n) = setup.null_val {
                args.push(n);
            }
        }
        args.remove(p_idx);
    };

    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        match &mut func.blocks[bid].term {
            Terminator::Jump { target, args } => {
                rewrite_edge(bid, *target, args);
            }
            Terminator::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => {
                rewrite_edge(bid, *then_target, then_args);
                rewrite_edge(bid, *else_target, else_args);
            }
            Terminator::Switch {
                cases,
                default_target,
                default_args,
                ..
            } => {
                for (_, target, args) in cases {
                    rewrite_edge(bid, *target, args);
                }
                rewrite_edge(bid, *default_target, default_args);
            }
            _ => {}
        }
    }
}

/// Inserts a single lazy object materialization at `exit_mat.exit_bb` and replaces all remaining
/// post-loop escape uses of `header_param` with the materialized value.
fn emit_exit_materialization(
    func: &mut Func,
    plan: &LoopPhiPlan,
    exit_mat: &ExitMatPlan,
    phis: &CommitPhis<'_>,
    undef_val: Option<ValueId>,
    stats: &mut PassStats,
) {
    let field_phis = &phis.field_phis[0];
    let existing_phi = phis.existing_phis[0];
    let header_param = plan.nodes[0].param;
    let insert_pos = exit_mat
        .insert_before_inst
        .and_then(|iid| {
            func.blocks[exit_mat.exit_bb]
                .insts
                .iter()
                .position(|&id| id == iid)
        })
        .unwrap_or(func.blocks[exit_mat.exit_bb].insts.len());

    let mat_val = if let (Some(ex_phi), Some(u_val)) = (existing_phi, undef_val) {
        emit_exit_diamond_mat(
            func,
            plan,
            (exit_mat.exit_bb, insert_pos),
            field_phis,
            (ex_phi, u_val),
        )
    } else {
        let mut inserted = Vec::with_capacity(plan.offsets.len() + 1);
        let (alloc_iid, obj_opt) = new_inst_detached(
            func,
            Op::Allocate(plan.shape, plan.words),
            None,
            Some((Repr::Tagged, TypeSet::OBJECT)),
        );
        let obj = obj_opt.expect("Allocate produces object");
        inserted.push(alloc_iid);
        for (&off, &fv) in plan.offsets.iter().zip(field_phis) {
            let (st_iid, _) = new_inst_detached(
                func,
                Op::StoreField(obj, FieldKind::Fixed, off, fv, true),
                None,
                None,
            );
            inserted.push(st_iid);
        }
        func.blocks[exit_mat.exit_bb]
            .insts
            .splice(insert_pos..insert_pos, inserted);
        obj
    };
    stats.simplified += 1;

    // Replace every remaining instruction/terminator operand referencing `header_param` with `mat_val`.
    let mut map_v = |v: ValueId| if v == header_param { mat_val } else { v };
    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        let insts = func.blocks[bid].insts.clone();
        for iid in insts {
            rewrite_op_operands(&mut func.insts[iid].op, &mut map_v);
        }
        rewrite_term_val(&mut func.blocks[bid].term, header_param, mat_val);
    }
}

fn emit_exit_diamond_mat(
    func: &mut Func,
    plan: &LoopPhiPlan,
    (exit_bb, insert_pos): (BlockId, usize),
    field_phis: &[ValueId],
    (ex_phi, u_val): (ValueId, ValueId),
) -> ValueId {
    let tail_insts = func.blocks[exit_bb].insts.split_off(insert_pos);
    let orig_term = core::mem::replace(
        &mut func.blocks[exit_bb].term,
        Terminator::Jump {
            target: exit_bb,
            args: Vec::new(),
        },
    );

    let is_new = push_block_inst(
        func,
        exit_bb,
        Op::CmpTaggedIdentity(ex_phi, u_val),
        None,
        Some((Repr::Bool, TypeSet::BOOL)),
    )
    .expect("CmpTaggedIdentity produces bool");

    let alloc_bb = func.blocks.push(Block {
        params: Vec::new(),
        insts: Vec::new(),
        term: Terminator::Jump {
            target: exit_bb,
            args: Vec::new(),
        },
    });
    let cont_bb = func.blocks.push(Block {
        params: Vec::new(),
        insts: tail_insts,
        term: orig_term,
    });
    let mat_param = func.values.push(ValueData {
        repr: Repr::Tagged,
        ty: if plan.is_nullable {
            TypeSet::OBJECT | TypeSet::NULL
        } else {
            TypeSet::OBJECT
        },
        def: Def::Param(cont_bb, 0),
    });
    func.blocks[cont_bb].params.push(mat_param);

    func.blocks[exit_bb].term = Terminator::Branch {
        cond: is_new,
        then_target: alloc_bb,
        then_args: Vec::new(),
        else_target: cont_bb,
        else_args: vec![ex_phi],
    };

    let obj = push_block_inst(
        func,
        alloc_bb,
        Op::Allocate(plan.shape, plan.words),
        None,
        Some((Repr::Tagged, TypeSet::OBJECT)),
    )
    .expect("Allocate produces object");
    for (&off, &fv) in plan.offsets.iter().zip(field_phis) {
        let _ = push_block_inst(
            func,
            alloc_bb,
            Op::StoreField(obj, FieldKind::Fixed, off, fv, true),
            None,
            None,
        );
    }
    func.blocks[alloc_bb].term = Terminator::Jump {
        target: cont_bb,
        args: vec![obj],
    };
    mat_param
}

fn rewrite_term_val(term: &mut Terminator, from: ValueId, to: ValueId) {
    let rep = |v: &mut ValueId| {
        if *v == from {
            *v = to;
        }
    };
    match term {
        Terminator::Jump { args, .. } => args.iter_mut().for_each(rep),
        Terminator::Branch {
            cond,
            then_args,
            else_args,
            ..
        } => {
            rep(cond);
            then_args.iter_mut().for_each(rep);
            else_args.iter_mut().for_each(rep);
        }
        Terminator::Switch {
            discr,
            cases,
            default_args,
            ..
        } => {
            rep(discr);
            for (_, _, args) in cases {
                args.iter_mut().for_each(rep);
            }
            default_args.iter_mut().for_each(rep);
        }
        Terminator::Return(v) => rep(v),
        Terminator::Deopt { .. } => {}
    }
}

fn allocate_cluster_scalar_phis(
    func: &mut Func,
    plan: &LoopPhiPlan,
    needs_existing: bool,
) -> (Vec<Vec<ValueId>>, Vec<Option<ValueId>>) {
    let mut node_field_phis: Vec<Vec<ValueId>> = Vec::with_capacity(plan.nodes.len());
    let mut node_existing_phis: Vec<Option<ValueId>> = Vec::with_capacity(plan.nodes.len());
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
        let ex_phi = if needs_existing {
            #[allow(clippy::cast_possible_truncation)]
            let ex_idx = func.blocks[node.blk].params.len() as u16;
            let ty = if plan.is_nullable {
                TypeSet::NULL | TypeSet::UNDEFINED
            } else {
                TypeSet::OBJECT | TypeSet::UNDEFINED
            };
            let v = func.values.push(ValueData {
                repr: Repr::Tagged,
                ty,
                def: Def::Param(node.blk, ex_idx),
            });
            func.blocks[node.blk].params.push(v);
            Some(v)
        } else {
            None
        };
        node_field_phis.push(fphis);
        node_existing_phis.push(ex_phi);
    }
    (node_field_phis, node_existing_phis)
}

fn expand_node_rewrites(
    node_rewrites: &[NodeRewrite],
    node_existing_phis: &[Option<ValueId>],
    undef_val: Option<ValueId>,
) -> Vec<(InstId, Op)> {
    let mut rewrites = Vec::with_capacity(node_rewrites.len());
    for rw in node_rewrites {
        match *rw {
            NodeRewrite::ReplaceOp(iid, ref op) => rewrites.push((iid, op.clone())),
            NodeRewrite::CmpNull {
                iid,
                node_idx,
                null_val,
                param_on_lhs,
            } => {
                if let Some(ex) = node_existing_phis[node_idx] {
                    let op = if param_on_lhs {
                        Op::CmpTaggedIdentity(ex, null_val)
                    } else {
                        Op::CmpTaggedIdentity(null_val, ex)
                    };
                    rewrites.push((iid, op));
                }
            }
            NodeRewrite::IsNonNull { iid, node_idx } => {
                if let (Some(ex), Some(u)) = (node_existing_phis[node_idx], undef_val) {
                    rewrites.push((iid, Op::CmpTaggedIdentity(ex, u)));
                }
            }
        }
    }
    rewrites
}

fn commit_loop_phi(func: &mut Func, mut plan: LoopPhiPlan) -> PassStats {
    let mut stats = PassStats::default();
    let needs_existing = plan.is_nullable || matches!(plan.init_mode, InitMode::ExternalObject(_));

    let init_mode = core::mem::replace(
        &mut plan.init_mode,
        InitMode::ExternalObject(PreFsPlan::AlreadyGuarded),
    );
    let setup = prepare_loop_phi_init(func, &plan, init_mode, needs_existing);
    let (node_field_phis, node_existing_phis) =
        allocate_cluster_scalar_phis(func, &plan, needs_existing);

    let mut repls: HashMap<ValueId, ValueId> = HashMap::new();
    let mut remove: HashSet<InstId> = plan.node_remove.iter().copied().collect();
    let mut rewrites =
        expand_node_rewrites(&plan.node_rewrites, &node_existing_phis, setup.undef_val);
    for &(iid, res, nidx, slot_idx) in &plan.node_loads {
        remove.insert(iid);
        if let Some(r) = res {
            repls.insert(r, node_field_phis[nidx][slot_idx]);
        }
    }

    let all_allocs: Vec<LocalAllocInfo> = setup
        .init_alloc
        .iter()
        .cloned()
        .chain(plan.back_allocs.values().cloned())
        .collect();
    for info in &all_allocs {
        remove.extend(info.remove_insts.iter().copied());
        rewrites.extend(info.rewrites.iter().cloned());
        for &(_, res, val) in &info.local_loads {
            repls.insert(res, resolve_root(val, &repls));
        }
    }

    let commit_phis = CommitPhis {
        field_phis: &node_field_phis,
        existing_phis: &node_existing_phis,
        repls: &repls,
    };
    patch_cluster_frame_states(func, &plan, &commit_phis, &all_allocs, &mut stats);
    rewrite_cluster_edges(func, &plan, &setup, &commit_phis);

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

    if let Some(ref exit_mat) = plan.exit_mat {
        emit_exit_materialization(
            func,
            &plan,
            exit_mat,
            &commit_phis,
            setup.undef_val,
            &mut stats,
        );
    }

    for node in &plan.nodes {
        func.blocks[node.blk].params.remove(node.p_idx);
        for (new_idx, &p) in func.blocks[node.blk].params.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            {
                func.values[p].def = Def::Param(node.blk, new_idx as u16);
            }
        }
    }
    stats
}
