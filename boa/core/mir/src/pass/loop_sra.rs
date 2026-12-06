//! Loop-carried block-parameter scalar replacement (Loop Phi SRA).
//!
//! Eliminates repeated same-shape heap allocations fed back through a loop-header block
//! parameter (`let a = init; for (...) a = new A(...);`). When the entry object is an
//! unescaped allocation of the same shape, both allocations are eliminated; when the entry
//! object is external (e.g. an OSR `LoadFrameReg` or an aliased object), the loop carries
//! scalar fields plus an `existing` object slot (initial object on iteration 0, `undefined`
//! after the first loop allocation) so deoptimization preserves exact JS object identity.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::index::{AllocId, BlockId, FsId, FunctionRef, HeapRef, Idx, InstId, ValueId};
use crate::ir::{
    ConstVal, Def, FieldKind, FrameState, FsValue, Func, Inst, Op, Repr, Terminator, TypeSet,
    ValueData, VirtualObject,
};
use crate::pass::PassStats;
use crate::pass::escape::{clone_fs_replacing, fs_mentions_val};
use crate::pass::rewrite::{compact_func, replace_uses, resolve_root};
use crate::verify::DomTree;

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

enum PreFsPlan {
    AlreadyGuarded,
    OsrEntry,
    CloneHeader(FsId),
}

enum InitMode {
    EliminateAlloc(Box<LocalAllocInfo>),
    ExternalObject(PreFsPlan),
}

struct LoopPhiPlan {
    header: BlockId,
    pre: BlockId,
    p_idx: usize,
    param: ValueId,
    init_val: ValueId,
    shape: HeapRef,
    words: u16,
    offsets: Vec<u32>,
    init_mode: InitMode,
    back_allocs: HashMap<ValueId, LocalAllocInfo>,
    param_loads: Vec<(InstId, Option<ValueId>, usize)>,
    param_remove: Vec<InstId>,
    param_rewrites: Vec<(InstId, Op)>,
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
        for p_idx in 0..func.blocks[header].params.len() {
            let param = func.blocks[header].params[p_idx];
            if func.values[param].repr != Repr::Tagged {
                continue;
            }
            if let Some(plan) = analyze_loop_phi(
                func,
                &dom,
                &inst_block,
                header,
                pre,
                pre_args,
                &back_edges,
                p_idx,
                param,
            ) {
                let stats = commit_loop_phi(func, plan);
                compact_func(func, None);
                return stats;
            }
        }
    }
    PassStats::default()
}

#[allow(clippy::too_many_arguments)]
fn analyze_loop_phi(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    header: BlockId,
    pre: BlockId,
    pre_args: &[ValueId],
    back_edges: &[(BlockId, &[ValueId])],
    p_idx: usize,
    param: ValueId,
) -> Option<LoopPhiPlan> {
    let init_val = *pre_args.get(p_idx)?;
    if init_val == param {
        return None;
    }

    let (shape, words, back_alloc_ids) =
        collect_back_alloc_ids(func, dom, inst_block, header, back_edges, p_idx, param)?;

    let mut forbidden_stored: HashSet<ValueId> = back_alloc_ids.iter().copied().collect();
    forbidden_stored.insert(param);

    let mut back_allocs: HashMap<ValueId, LocalAllocInfo> = HashMap::new();
    let mut expected_offsets: Option<Vec<u32>> = None;
    for &bv in &back_alloc_ids {
        let info = analyze_local_alloc(
            func,
            dom,
            inst_block,
            bv,
            shape,
            words,
            header,
            p_idx,
            &forbidden_stored,
            None,
        )?;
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

    let (param_loads, param_remove, param_rewrites) =
        analyze_param_uses(func, header, p_idx, param, shape, &offsets)?;

    let init_mode = if let Some(init_info) = try_analyze_init_alloc(
        func,
        dom,
        inst_block,
        init_val,
        shape,
        words,
        header,
        pre,
        p_idx,
        &offsets,
        &forbidden_stored,
    ) {
        InitMode::EliminateAlloc(Box::new(init_info))
    } else {
        if !matches!(func.blocks[pre].term, Terminator::Jump { target, .. } if target == header) {
            return None;
        }
        let pre_fs = if pre_already_guards_shape(func, pre, init_val, shape) {
            PreFsPlan::AlreadyGuarded
        } else {
            find_or_plan_pre_fs(func, dom, inst_block, header, pre, pre_args)?
        };
        InitMode::ExternalObject(pre_fs)
    };

    Some(LoopPhiPlan {
        header,
        pre,
        p_idx,
        param,
        init_val,
        shape,
        words,
        offsets,
        init_mode,
        back_allocs,
        param_loads,
        param_remove,
        param_rewrites,
    })
}

fn collect_back_alloc_ids(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    header: BlockId,
    back_edges: &[(BlockId, &[ValueId])],
    p_idx: usize,
    param: ValueId,
) -> Option<(HeapRef, u16, Vec<ValueId>)> {
    let mut shape_words: Option<(HeapRef, u16)> = None;
    let mut back_alloc_ids: Vec<ValueId> = Vec::new();
    for &(src, args) in back_edges {
        let bv = *args.get(p_idx)?;
        if bv == param {
            continue;
        }
        let Def::Inst(alloc_iid) = func.values[bv].def else {
            return None;
        };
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
    }
    let (shape, words) = shape_words?;
    (!back_alloc_ids.is_empty()).then_some((shape, words, back_alloc_ids))
}

#[allow(clippy::too_many_arguments)]
fn try_analyze_init_alloc(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    init_val: ValueId,
    shape: HeapRef,
    words: u16,
    header: BlockId,
    pre: BlockId,
    p_idx: usize,
    offsets: &[u32],
    forbidden_stored: &HashSet<ValueId>,
) -> Option<LocalAllocInfo> {
    let Def::Inst(iid) = func.values[init_val].def else {
        return None;
    };
    let Op::Allocate(s, w) = func.insts[iid].op else {
        return None;
    };
    if s != shape || w != words {
        return None;
    }
    let alloc_blk = inst_block[iid.index()]?;
    if !dom.dominates(alloc_blk, pre) {
        return None;
    }
    let info = analyze_local_alloc(
        func,
        dom,
        inst_block,
        init_val,
        shape,
        words,
        header,
        p_idx,
        forbidden_stored,
        Some(pre),
    )?;
    let init_offs: Vec<u32> = info.final_slots.keys().copied().collect();
    (init_offs == offsets).then_some(info)
}

#[allow(clippy::too_many_arguments)]
fn analyze_local_alloc(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    obj: ValueId,
    shape: HeapRef,
    words: u16,
    header: BlockId,
    p_idx: usize,
    forbidden_stored: &HashSet<ValueId>,
    only_from_pre: Option<BlockId>,
) -> Option<LocalAllocInfo> {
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
                    _ => return None,
                }
            }
            if let Some(fs_id) = inst.fs
                && fs_mentions_val(func, fs_id, obj)
            {
                mentions_fs = true;
            }
        }
        if !term_only_passes_to_header_slot(&blk.term, obj, bid, header, p_idx, only_from_pre) {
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
        obj,
        alloc_iid,
        alloc_blk,
        shape,
        words,
        &offsets,
        &non_local_fs_blocks,
        remove_insts,
        rewrites,
    )
}

#[allow(clippy::too_many_arguments)]
fn simulate_local_alloc(
    func: &Func,
    obj: ValueId,
    alloc_iid: InstId,
    alloc_blk: BlockId,
    shape: HeapRef,
    words: u16,
    offsets: &[u32],
    non_local_fs_blocks: &[BlockId],
    mut remove_insts: Vec<InstId>,
    rewrites: Vec<(InstId, Op)>,
) -> Option<LocalAllocInfo> {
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
            Op::StoreField(o, FieldKind::Fixed, off, val, _) if o == obj => {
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

fn term_only_passes_to_header_slot(
    term: &Terminator,
    val: ValueId,
    bid: BlockId,
    header: BlockId,
    p_idx: usize,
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
        if dst == header && args.get(p_idx).copied() == Some(val) {
            allowed += 1;
        }
    });
    total == allowed
}

type ParamUses = (
    Vec<(InstId, Option<ValueId>, usize)>,
    Vec<InstId>,
    Vec<(InstId, Op)>,
);

fn analyze_param_uses(
    func: &Func,
    header: BlockId,
    p_idx: usize,
    param: ValueId,
    shape: HeapRef,
    offsets: &[u32],
) -> Option<ParamUses> {
    let mut loads = Vec::new();
    let mut remove = Vec::new();
    let mut rewrites = Vec::new();
    let mut saw_inst_use = false;

    for (bid, blk) in func.blocks.iter_enumerated() {
        for &iid in &blk.insts {
            let inst = &func.insts[iid];
            let mut hits = false;
            inst.op.visit_operands(|v| hits |= v == param);
            if !hits {
                continue;
            }
            saw_inst_use = true;
            match inst.op {
                Op::LoadField(o, FieldKind::Fixed, off, Repr::Tagged) if o == param => {
                    let slot_idx = offsets.iter().position(|&k| k == off)?;
                    loads.push((iid, inst.result, slot_idx));
                }
                Op::GuardShape(o, s) if o == param && s == shape => {
                    remove.push(iid);
                }
                Op::GuardObject(o) | Op::GuardNotRc(o) if o == param => {
                    remove.push(iid);
                }
                Op::TestShape(o, s) if o == param => {
                    rewrites.push((iid, Op::Const(ConstVal::Bool(s == shape))));
                }
                Op::TestNotRc(o) if o == param => {
                    rewrites.push((iid, Op::Const(ConstVal::Bool(true))));
                }
                _ => return None,
            }
        }
        if !term_only_passes_to_header_slot(&blk.term, param, bid, header, p_idx, None) {
            return None;
        }
    }
    saw_inst_use.then_some((loads, remove, rewrites))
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
    // OSR entry preheader: synthesize directly from `LoadFrameReg` instructions at `osr_pc`.
    if pre == func.entry
        && let Some((osr_hdr, _)) = func.osr_entry
        && osr_hdr == header
        && can_build_osr_pre_fs(func)
    {
        return Some(PreFsPlan::OsrEntry);
    }
    // Regular loop preheader: clone first top-level `FrameState` before any side effect in `header`.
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

fn can_build_osr_pre_fs(func: &Func) -> bool {
    for &iid in &func.blocks[func.entry].insts {
        let eff = func.insts[iid].op.effects();
        if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
            return false;
        }
    }
    let mut slot_count: Option<usize> = None;
    for (_, fs) in func.frame_states.iter_enumerated() {
        if fs.outer.is_some() {
            continue;
        }
        if fs.registers.is_empty() {
            return false;
        }
        match slot_count {
            None => slot_count = Some(fs.registers.len()),
            Some(n) if n != fs.registers.len() => return false,
            Some(_) => {}
        }
    }
    slot_count.is_some()
}

fn build_osr_pre_fs(func: &mut Func) -> FsId {
    let osr_pc = func.osr_entry.map_or(0, |(_, pc)| pc);
    let first_fs = func.frame_states.iter_enumerated().find_map(|(_, fs)| {
        fs.outer
            .is_none()
            .then_some((fs.function, fs.registers.len()))
    });
    let (function, slot_count) = first_fs.unwrap_or((FunctionRef::new(0), 0));
    let mut registers = vec![FsValue::OptimizedOut; slot_count];
    for &iid in &func.blocks[func.entry].insts {
        let inst = &func.insts[iid];
        if let Op::LoadFrameReg(reg) = inst.op
            && let Some(val) = inst.result
            && reg.index() < slot_count
        {
            registers[reg.index()] = FsValue::Value(val);
        }
    }
    func.frame_states.push(FrameState {
        function,
        bytecode_offset: osr_pc,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers,
        context: FsValue::Undefined,
        after_call: None,
    })
}

fn fs_subst_dominated_by(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    root: FsId,
    map: &HashMap<ValueId, ValueId>,
    pre: BlockId,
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
                    if def_blk.is_none_or(|b| !dom.dominates(b, pre)) {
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

fn clone_fs_with_map(func: &mut Func, fs_id: FsId, map: &HashMap<ValueId, ValueId>) -> FsId {
    let mut alloc_cache = HashMap::new();
    clone_fs_with_map_rec(func, fs_id, map, &mut alloc_cache)
}

fn clone_fs_with_map_rec(
    func: &mut Func,
    fs_id: FsId,
    map: &HashMap<ValueId, ValueId>,
    alloc_cache: &mut HashMap<AllocId, AllocId>,
) -> FsId {
    let new_outer = func.frame_states[fs_id]
        .outer
        .map(|o| clone_fs_with_map_rec(func, o, map, alloc_cache));
    let mut cloned = func.frame_states[fs_id].clone();
    cloned.outer = new_outer;
    cloned.this = remap_fv_with_map(func, cloned.this, map, alloc_cache);
    cloned.context = remap_fv_with_map(func, cloned.context, map, alloc_cache);
    for a in &mut cloned.args {
        *a = remap_fv_with_map(func, *a, map, alloc_cache);
    }
    for r in &mut cloned.registers {
        *r = remap_fv_with_map(func, *r, map, alloc_cache);
    }
    func.frame_states.push(cloned)
}

fn remap_fv_with_map(
    func: &mut Func,
    fv: FsValue,
    map: &HashMap<ValueId, ValueId>,
    alloc_cache: &mut HashMap<AllocId, AllocId>,
) -> FsValue {
    match fv {
        FsValue::Value(v) => FsValue::Value(map.get(&v).copied().unwrap_or(v)),
        FsValue::Materialize(aid) => {
            if let Some(&mapped) = alloc_cache.get(&aid) {
                return FsValue::Materialize(mapped);
            }
            let mut obj = func.allocations[aid].clone();
            let mut changed = false;
            if let Some(ex) = obj.existing {
                let next = remap_fv_with_map(func, ex, map, alloc_cache);
                if next != ex {
                    obj.existing = Some(next);
                    changed = true;
                }
            }
            for i in 0..obj.fields.len() {
                let cur = obj.fields[i];
                let next = remap_fv_with_map(func, cur, map, alloc_cache);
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
        FsValue::Const(_) | FsValue::Undefined | FsValue::OptimizedOut => fv,
    }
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

type InitSetup = (
    Vec<ValueId>,
    Option<ValueId>,
    Option<ValueId>,
    Option<LocalAllocInfo>,
);

fn prepare_loop_phi_init(func: &mut Func, plan: &LoopPhiPlan, init_mode: InitMode) -> InitSetup {
    match init_mode {
        InitMode::EliminateAlloc(info) => {
            let fields = plan.offsets.iter().map(|o| info.final_slots[o]).collect();
            (fields, None, None, Some(*info))
        }
        InitMode::ExternalObject(pre_plan) => {
            match pre_plan {
                PreFsPlan::AlreadyGuarded => {}
                PreFsPlan::OsrEntry => {
                    let gfs = build_osr_pre_fs(func);
                    let _ = push_block_inst(
                        func,
                        plan.pre,
                        Op::GuardShape(plan.init_val, plan.shape),
                        Some(gfs),
                        None,
                    );
                }
                PreFsPlan::CloneHeader(seed_fs) => {
                    let pre_args = match &func.blocks[plan.pre].term {
                        Terminator::Jump { args, .. } => args.clone(),
                        _ => Vec::new(),
                    };
                    let map: HashMap<ValueId, ValueId> = func.blocks[plan.header]
                        .params
                        .iter()
                        .take(pre_args.len())
                        .copied()
                        .zip(pre_args)
                        .collect();
                    let gfs = clone_fs_with_map(func, seed_fs, &map);
                    let _ = push_block_inst(
                        func,
                        plan.pre,
                        Op::GuardShape(plan.init_val, plan.shape),
                        Some(gfs),
                        None,
                    );
                }
            }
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
            let undef = push_block_inst(
                func,
                plan.pre,
                Op::Const(ConstVal::Undefined),
                None,
                Some((Repr::Tagged, TypeSet::UNDEFINED)),
            );
            #[allow(clippy::cast_possible_truncation)]
            let ex_idx = func.blocks[plan.header].params.len() as u16;
            let ex_phi = func.values.push(ValueData {
                repr: Repr::Tagged,
                ty: TypeSet::OBJECT | TypeSet::UNDEFINED,
                def: Def::Param(plan.header, ex_idx),
            });
            func.blocks[plan.header].params.push(ex_phi);
            (loads, Some(ex_phi), undef, None)
        }
    }
}

fn patch_loop_phi_frame_states(
    func: &mut Func,
    plan: &LoopPhiPlan,
    field_phis: &[ValueId],
    existing_phi: Option<ValueId>,
    all_allocs: &[LocalAllocInfo],
    repls: &HashMap<ValueId, ValueId>,
    stats: &mut PassStats,
) {
    let param_aid = func.allocations.push(VirtualObject {
        shape: plan.shape,
        words: plan.words,
        field_offsets: plan.offsets.clone(),
        fields: field_phis.iter().map(|&v| FsValue::Value(v)).collect(),
        existing: existing_phi.map(FsValue::Value),
    });
    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        let insts = func.blocks[bid].insts.clone();
        for iid in insts {
            if let Some(orig_fs) = func.insts[iid].fs
                && fs_mentions_val(func, orig_fs, plan.param)
            {
                let new_fs =
                    clone_fs_replacing(func, orig_fs, plan.param, FsValue::Materialize(param_aid));
                func.insts[iid].fs = Some(new_fs);
                stats.simplified += 1;
            }
        }
        if let Terminator::Deopt { fs: orig_fs, .. } = func.blocks[bid].term
            && fs_mentions_val(func, orig_fs, plan.param)
        {
            let new_fs =
                clone_fs_replacing(func, orig_fs, plan.param, FsValue::Materialize(param_aid));
            if let Terminator::Deopt { ref mut fs, .. } = func.blocks[bid].term {
                *fs = new_fs;
            }
            stats.simplified += 1;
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

#[allow(clippy::too_many_arguments)]
fn rewrite_header_edges(
    func: &mut Func,
    plan: &LoopPhiPlan,
    init_fields: &[ValueId],
    field_phis: &[ValueId],
    existing_phi: Option<ValueId>,
    undef_val: Option<ValueId>,
    repls: &HashMap<ValueId, ValueId>,
) {
    let rewrite_edge = |src: BlockId, args: &mut Vec<ValueId>| {
        let old_arg = args[plan.p_idx];
        if src == plan.pre && old_arg == plan.init_val {
            for &v in init_fields {
                args.push(resolve_root(v, repls));
            }
            if existing_phi.is_some() {
                args.push(plan.init_val);
            }
        } else if old_arg == plan.param {
            args.extend_from_slice(field_phis);
            if let Some(ex) = existing_phi {
                args.push(ex);
            }
        } else if let Some(binfo) = plan.back_allocs.get(&old_arg) {
            for off in &plan.offsets {
                args.push(resolve_root(binfo.final_slots[off], repls));
            }
            if let Some(u) = undef_val {
                args.push(u);
            }
        }
        args.remove(plan.p_idx);
    };
    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        match &mut func.blocks[bid].term {
            Terminator::Jump { target, args } if *target == plan.header => {
                rewrite_edge(bid, args);
            }
            Terminator::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => {
                if *then_target == plan.header {
                    rewrite_edge(bid, then_args);
                }
                if *else_target == plan.header {
                    rewrite_edge(bid, else_args);
                }
            }
            Terminator::Switch {
                cases,
                default_target,
                default_args,
                ..
            } => {
                for (_, target, args) in cases {
                    if *target == plan.header {
                        rewrite_edge(bid, args);
                    }
                }
                if *default_target == plan.header {
                    rewrite_edge(bid, default_args);
                }
            }
            _ => {}
        }
    }
}

fn commit_loop_phi(func: &mut Func, mut plan: LoopPhiPlan) -> PassStats {
    let mut stats = PassStats::default();
    let header = plan.header;
    let mut field_phis = Vec::with_capacity(plan.offsets.len());
    for _ in &plan.offsets {
        #[allow(clippy::cast_possible_truncation)]
        let idx = func.blocks[header].params.len() as u16;
        let v = func.values.push(ValueData {
            repr: Repr::Tagged,
            ty: TypeSet::ANY,
            def: Def::Param(header, idx),
        });
        func.blocks[header].params.push(v);
        field_phis.push(v);
    }

    let init_mode = core::mem::replace(
        &mut plan.init_mode,
        InitMode::ExternalObject(PreFsPlan::AlreadyGuarded),
    );
    let (init_fields, existing_phi, undef_val, init_alloc_opt) =
        prepare_loop_phi_init(func, &plan, init_mode);

    let mut repls: HashMap<ValueId, ValueId> = HashMap::new();
    let mut remove: HashSet<InstId> = plan.param_remove.iter().copied().collect();
    let mut rewrites: Vec<(InstId, Op)> = plan.param_rewrites.clone();
    for &(iid, res, slot_idx) in &plan.param_loads {
        remove.insert(iid);
        if let Some(r) = res {
            repls.insert(r, field_phis[slot_idx]);
        }
    }
    let all_allocs: Vec<LocalAllocInfo> = init_alloc_opt
        .into_iter()
        .chain(plan.back_allocs.values().cloned())
        .collect();
    for info in &all_allocs {
        remove.extend(info.remove_insts.iter().copied());
        rewrites.extend(info.rewrites.iter().cloned());
        for &(_, res, val) in &info.local_loads {
            repls.insert(res, resolve_root(val, &repls));
        }
    }

    patch_loop_phi_frame_states(
        func,
        &plan,
        &field_phis,
        existing_phi,
        &all_allocs,
        &repls,
        &mut stats,
    );
    rewrite_header_edges(
        func,
        &plan,
        &init_fields,
        &field_phis,
        existing_phi,
        undef_val,
        &repls,
    );

    func.blocks[header].params.remove(plan.p_idx);
    for (new_idx, &p) in func.blocks[header].params.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        {
            func.values[p].def = Def::Param(header, new_idx as u16);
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
