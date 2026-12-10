//! Loop predication for affine induction-variable bounds and overflow checks.
//!
//! Identifies single-entry, single-backedge natural loops whose primary induction variable `i`
//! increments by `+1` up to a loop-invariant bound (`i < limit` or `i <= limit`), together with
//! any lockstep `+1` secondary induction variables (e.g. `idx = j * row + 1; idx++`).
//!
//! When loop-body `GuardBounds(iv ± inv, len)` checks dominate the latch and the loop cannot
//! mutate array lengths or trigger GC/calls, the pass emits a zero-trip bypass in the preheader
//! and validates both loop endpoints (`v_0 ± inv` and `v_last ± inv`) once before entry, removing
//! every covered `GuardBounds` and downgrading covered `AddI32`/`SubI32` ops to `OnOverflow::Wrap`.

use std::collections::{HashMap, HashSet};

use crate::effects::AliasKinds;
use crate::index::{BlockId, FsId, Idx, InstId, ValueId};
use crate::ir::{
    Block, ConstVal, Def, Func, Inst, IntCmp, OnOverflow, Op, Repr, Terminator, TypeSet, ValueData,
};
use crate::pass::PassStats;
use crate::pass::rewrite::{
    build_osr_entry_fs, can_build_osr_entry_fs, clone_fs_substituting, compact_func,
};
use crate::verify::DomTree;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum AffineOffset {
    Zero,
    Add(ValueId),
    Sub(ValueId),
    Mul(ValueId),
    MulAdd(ValueId, ValueId),
    MulSub(ValueId, ValueId),
}

#[derive(Clone, Copy)]
struct LinearIv {
    init: ValueId,
    step_iid: InstId,
    step_ovf: OnOverflow,
}

#[derive(Clone, Copy)]
struct PredicatedCheck {
    guard_iid: InstId,
    iv_idx: usize,
    offset: AffineOffset,
    len: ValueId,
    arith_iid: Option<InstId>,
    mul_iid: Option<InstId>,
}

enum PreFsSource {
    OsrEntry,
    CloneWithMap(FsId, Vec<(ValueId, ValueId)>),
}

struct LoopPredPlan {
    header: BlockId,
    pre: BlockId,
    pre_args: Vec<ValueId>,
    primary_iv_idx: usize,
    limit: ValueId,
    strict: bool,
    ivs: Vec<LinearIv>,
    checks: Vec<PredicatedCheck>,
    pre_fs: PreFsSource,
}

/// Hoists affine induction-variable `GuardBounds` and overflow checks into guarded preheaders.
pub fn loop_predication(func: &mut Func) -> PassStats {
    if func.blocks.get(func.entry).is_none() {
        return PassStats::default();
    }
    let mut total = PassStats::default();
    // Cap iterations to avoid scanning endlessly on unusual graphs; each iteration mutates at
    // least one single-entry loop into a 2-predecessor guarded header so it cannot re-trigger.
    for _ in 0..32 {
        let Some(plan) = find_next_predicable_loop(func) else {
            break;
        };
        let stats = commit_loop_pred(func, plan);
        total.simplified += stats.simplified;
        total.eliminated += stats.eliminated;
    }
    if total.eliminated > 0 {
        compact_func(func, None);
    }
    total
}

fn find_next_predicable_loop(func: &Func) -> Option<LoopPredPlan> {
    let dom = DomTree::compute(func);
    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); func.blocks.len()];
    let mut in_edges: Vec<Vec<(BlockId, Vec<ValueId>)>> = vec![Vec::new(); func.blocks.len()];
    for &bid in dom.rpo() {
        func.blocks[bid].term.visit_edges(|dst, args| {
            if !preds[dst.index()].contains(&bid) {
                preds[dst.index()].push(bid);
            }
            in_edges[dst.index()].push((bid, args.to_vec()));
        });
    }
    let mut inst_block: Vec<Option<BlockId>> = vec![None; func.insts.len()];
    for &bid in dom.rpo() {
        for &iid in &func.blocks[bid].insts {
            inst_block[iid.index()] = Some(bid);
        }
    }

    for &header in dom.rpo() {
        let edges = &in_edges[header.index()];
        let mut outside = Vec::new();
        let mut back = Vec::new();
        for (src, args) in edges {
            if dom.dominates(header, *src) {
                back.push((*src, args.as_slice()));
            } else {
                outside.push((*src, args.as_slice()));
            }
        }
        if outside.len() != 1 || back.len() != 1 {
            continue;
        }
        let (pre, pre_args) = outside[0];
        let (latch, latch_args) = back[0];
        if !matches!(func.blocks[pre].term, Terminator::Jump { target, .. } if target == header) {
            continue;
        }
        if let Some(plan) = analyze_loop(
            func,
            &dom,
            &preds,
            &inst_block,
            header,
            pre,
            pre_args,
            latch,
            latch_args,
        ) {
            return Some(plan);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn analyze_loop(
    func: &Func,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    inst_block: &[Option<BlockId>],
    header: BlockId,
    pre: BlockId,
    pre_args: &[ValueId],
    latch: BlockId,
    latch_args: &[ValueId],
) -> Option<LoopPredPlan> {
    let in_loop = collect_loop_blocks(header, latch, preds, func.blocks.len());
    let val_in_loop = |v: ValueId| -> bool {
        match func.values[v].def {
            Def::Param(b, _) => in_loop[b.index()],
            Def::Inst(id) => inst_block[id.index()].is_some_and(|b| in_loop[b.index()]),
        }
    };

    // Ensure the loop body cannot mutate array lengths, detach buffers, or trigger GC/calls.
    let unsafe_writes = AliasKinds::ARRAY_LENGTH | AliasKinds::GLOBAL;
    for (b_idx, &member) in in_loop.iter().enumerate() {
        if !member {
            continue;
        }
        let bid = BlockId::from_index(b_idx);
        for &iid in &func.blocks[bid].insts {
            let eff = func.insts[iid].op.effects();
            if eff.can_gc || eff.can_throw || eff.writes.kinds.intersects(unsafe_writes) {
                return None;
            }
        }
    }

    let (primary_param, limit, strict, body_entry, body_args) =
        match_header_bound(func, &in_loop, header, &val_in_loop)?;
    let (ivs, iv_by_param) = collect_linear_ivs(func, header, pre_args, latch_args)?;
    let &primary_iv_idx = iv_by_param.get(&primary_param)?;

    // Collect all latch-dominating `GuardBounds(iv ± inv, inv_len)` checks inside the loop.
    let mut checks: Vec<PredicatedCheck> = Vec::new();
    for &bid in dom.rpo() {
        if !in_loop[bid.index()] || !dom.dominates(bid, latch) {
            continue;
        }
        for &iid in &func.blocks[bid].insts {
            let Op::GuardBounds(idx_val, len_val) = func.insts[iid].op else {
                continue;
            };
            if val_in_loop(len_val) {
                continue;
            }
            if let Some((iv_idx, offset, arith_iid, mul_iid)) =
                match_affine_iv(func, &iv_by_param, &val_in_loop, idx_val)
            {
                checks.push(PredicatedCheck {
                    guard_iid: iid,
                    iv_idx,
                    offset,
                    len: len_val,
                    arith_iid,
                    mul_iid,
                });
            }
        }
    }
    if checks.is_empty() {
        return None;
    }

    let pre_fs = find_preheader_fs(
        func, dom, preds, inst_block, header, body_entry, body_args, pre, pre_args,
    )?;

    Some(LoopPredPlan {
        header,
        pre,
        pre_args: pre_args.to_vec(),
        primary_iv_idx,
        limit,
        strict,
        ivs,
        checks,
        pre_fs,
    })
}

fn match_header_bound<'a>(
    func: &'a Func,
    in_loop: &[bool],
    header: BlockId,
    val_in_loop: &impl Fn(ValueId) -> bool,
) -> Option<(ValueId, ValueId, bool, BlockId, &'a [ValueId])> {
    let Terminator::Branch {
        cond,
        then_target,
        ref then_args,
        else_target,
        ref else_args,
    } = func.blocks[header].term
    else {
        return None;
    };
    if then_target == else_target {
        return None;
    }
    let (then_in, else_in) = (in_loop[then_target.index()], in_loop[else_target.index()]);
    if then_in == else_in {
        return None;
    }
    let Def::Inst(cid) = func.values[cond].def else {
        return None;
    };
    let Op::CmpI32(raw_cmp, a, b) = func.insts[cid].op else {
        return None;
    };
    let eff_cmp = if then_in {
        raw_cmp
    } else {
        invert_cmp(raw_cmp)
    };
    let (primary_param, limit, strict) = match eff_cmp {
        IntCmp::Lt => (a, b, true),
        IntCmp::Le => (a, b, false),
        IntCmp::Gt => (b, a, true),
        IntCmp::Ge => (b, a, false),
        _ => return None,
    };
    if val_in_loop(limit)
        || func.values[primary_param].repr != Repr::Int32
        || func.values[limit].repr != Repr::Int32
    {
        return None;
    }
    let (body_entry, body_args) = if then_in {
        (then_target, then_args.as_slice())
    } else {
        (else_target, else_args.as_slice())
    };
    Some((primary_param, limit, strict, body_entry, body_args))
}

fn collect_linear_ivs(
    func: &Func,
    header: BlockId,
    pre_args: &[ValueId],
    latch_args: &[ValueId],
) -> Option<(Vec<LinearIv>, HashMap<ValueId, usize>)> {
    let hdr_params = &func.blocks[header].params;
    if pre_args.len() != hdr_params.len() || latch_args.len() != hdr_params.len() {
        return None;
    }
    let mut ivs: Vec<LinearIv> = Vec::new();
    let mut iv_by_param: HashMap<ValueId, usize> = HashMap::new();
    for (p_idx, &p) in hdr_params.iter().enumerate() {
        if func.values[p].repr != Repr::Int32 {
            continue;
        }
        let Def::Inst(step_iid) = func.values[latch_args[p_idx]].def else {
            continue;
        };
        let Op::AddI32(sa, sb, ovf) = func.insts[step_iid].op else {
            continue;
        };
        let is_plus_one =
            (sa == p && is_const_i32_one(func, sb)) || (sb == p && is_const_i32_one(func, sa));
        if !is_plus_one {
            continue;
        }
        let iv_idx = ivs.len();
        ivs.push(LinearIv {
            init: pre_args[p_idx],
            step_iid,
            step_ovf: ovf,
        });
        iv_by_param.insert(p, iv_idx);
    }
    Some((ivs, iv_by_param))
}

fn match_scaled_iv(
    func: &Func,
    iv_by_param: &HashMap<ValueId, usize>,
    val_in_loop: &impl Fn(ValueId) -> bool,
    val: ValueId,
) -> Option<(usize, ValueId, InstId)> {
    let Def::Inst(iid) = func.values[val].def else {
        return None;
    };
    let Op::MulI32(a, b, ovf) = func.insts[iid].op else {
        return None;
    };
    if ovf == OnOverflow::Wrap {
        return None;
    }
    if let Some(&iv_idx) = iv_by_param.get(&a)
        && !val_in_loop(b)
    {
        return Some((iv_idx, b, iid));
    }
    if let Some(&iv_idx) = iv_by_param.get(&b)
        && !val_in_loop(a)
    {
        return Some((iv_idx, a, iid));
    }
    None
}

fn match_affine_iv(
    func: &Func,
    iv_by_param: &HashMap<ValueId, usize>,
    val_in_loop: &impl Fn(ValueId) -> bool,
    val: ValueId,
) -> Option<(usize, AffineOffset, Option<InstId>, Option<InstId>)> {
    if let Some(&iv_idx) = iv_by_param.get(&val) {
        return Some((iv_idx, AffineOffset::Zero, None, None));
    }
    if let Some((iv_idx, stride, mul_iid)) = match_scaled_iv(func, iv_by_param, val_in_loop, val) {
        return Some((iv_idx, AffineOffset::Mul(stride), None, Some(mul_iid)));
    }
    let Def::Inst(iid) = func.values[val].def else {
        return None;
    };
    match func.insts[iid].op {
        Op::AddI32(a, b, ovf) => {
            if let Some(&iv_idx) = iv_by_param.get(&a)
                && !val_in_loop(b)
            {
                return Some((iv_idx, AffineOffset::Add(b), Some(iid), None));
            }
            if let Some(&iv_idx) = iv_by_param.get(&b)
                && !val_in_loop(a)
            {
                return Some((iv_idx, AffineOffset::Add(a), Some(iid), None));
            }
            if ovf != OnOverflow::Wrap {
                if let Some((iv_idx, stride, mul_iid)) =
                    match_scaled_iv(func, iv_by_param, val_in_loop, a)
                    && !val_in_loop(b)
                {
                    return Some((
                        iv_idx,
                        AffineOffset::MulAdd(stride, b),
                        Some(iid),
                        Some(mul_iid),
                    ));
                }
                if let Some((iv_idx, stride, mul_iid)) =
                    match_scaled_iv(func, iv_by_param, val_in_loop, b)
                    && !val_in_loop(a)
                {
                    return Some((
                        iv_idx,
                        AffineOffset::MulAdd(stride, a),
                        Some(iid),
                        Some(mul_iid),
                    ));
                }
            }
            None
        }
        Op::SubI32(a, b, ovf) => {
            if let Some(&iv_idx) = iv_by_param.get(&a)
                && !val_in_loop(b)
            {
                return Some((iv_idx, AffineOffset::Sub(b), Some(iid), None));
            }
            if ovf != OnOverflow::Wrap
                && let Some((iv_idx, stride, mul_iid)) =
                    match_scaled_iv(func, iv_by_param, val_in_loop, a)
                && !val_in_loop(b)
            {
                return Some((
                    iv_idx,
                    AffineOffset::MulSub(stride, b),
                    Some(iid),
                    Some(mul_iid),
                ));
            }
            None
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn find_preheader_fs(
    func: &Func,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    inst_block: &[Option<BlockId>],
    header: BlockId,
    body_entry: BlockId,
    body_args: &[ValueId],
    pre: BlockId,
    pre_args: &[ValueId],
) -> Option<PreFsSource> {
    if pre == func.entry
        && let Some((osr_hdr, _)) = func.osr_entry
        && osr_hdr == header
        && can_build_osr_entry_fs(func)
    {
        return Some(PreFsSource::OsrEntry);
    }
    let mut map: HashMap<ValueId, ValueId> = func.blocks[header]
        .params
        .iter()
        .copied()
        .zip(pre_args.iter().copied())
        .collect();
    let mut header_pure = true;
    for &iid in &func.blocks[header].insts {
        let inst = &func.insts[iid];
        if let Some(fs_id) = inst.fs
            && fs_subst_dominated_by(func, dom, inst_block, fs_id, &map, pre)
        {
            return Some(PreFsSource::CloneWithMap(fs_id, map.into_iter().collect()));
        }
        let eff = inst.op.effects();
        if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
            header_pure = false;
            break;
        }
    }
    // `guard_bb` only executes when the loop enters `body_entry`; if `header` has no side effects
    // and `body_entry` is exclusively entered from `header`, map `body_entry` params through
    // `body_args -> pre_args` and reuse its first pre-effect `FrameState`.
    if header_pure
        && preds[body_entry.index()].len() == 1
        && func.blocks[body_entry].params.len() == body_args.len()
    {
        for (&bp, &arg) in func.blocks[body_entry].params.iter().zip(body_args) {
            let mapped = map.get(&arg).copied().unwrap_or(arg);
            map.insert(bp, mapped);
        }
        for &iid in &func.blocks[body_entry].insts {
            let inst = &func.insts[iid];
            if let Some(fs_id) = inst.fs
                && fs_subst_dominated_by(func, dom, inst_block, fs_id, &map, pre)
            {
                return Some(PreFsSource::CloneWithMap(fs_id, map.into_iter().collect()));
            }
            let eff = inst.op.effects();
            if !eff.writes.is_empty() || eff.can_gc || eff.can_throw {
                break;
            }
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
                crate::ir::FsValue::Value(v) => {
                    let mapped = map.get(&v).copied().unwrap_or(v);
                    let def_blk = match func.values[mapped].def {
                        Def::Param(b, _) => Some(b),
                        Def::Inst(id) => inst_block[id.index()],
                    };
                    if def_blk.is_none_or(|b| !dom.dominates(b, pre)) {
                        return false;
                    }
                }
                crate::ir::FsValue::Materialize(aid) if !seen_alloc.contains(&aid) => {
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

fn push_inst(
    func: &mut Func,
    bid: BlockId,
    op: Op,
    fs: Option<FsId>,
    res: Option<(Repr, TypeSet)>,
) -> ValueId {
    let iid = func.insts.push(Inst {
        op,
        result: None,
        fs,
    });
    let val = res.map_or(ValueId::new(0), |(repr, ty)| {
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

fn commit_loop_pred(func: &mut Func, plan: LoopPredPlan) -> PassStats {
    let Some(pre_fs) = materialize_pre_fs(func, &plan) else {
        return PassStats::default();
    };

    let guard_bb = func.blocks.push(Block {
        params: Vec::new(),
        insts: Vec::new(),
        term: Terminator::Jump {
            target: plan.header,
            args: plan.pre_args.clone(),
        },
    });

    // Zero-trip bypass in `pre`: enter `guard_bb` iff the loop executes at least once.
    let primary = plan.ivs[plan.primary_iv_idx];
    let enter_cmp = if plan.strict { IntCmp::Lt } else { IntCmp::Le };
    let cond_enter = push_inst(
        func,
        plan.pre,
        Op::CmpI32(enter_cmp, primary.init, plan.limit),
        None,
        Some((Repr::Bool, TypeSet::BOOL)),
    );
    func.blocks[plan.pre].term = Terminator::Branch {
        cond: cond_enter,
        then_target: guard_bb,
        then_args: Vec::new(),
        else_target: plan.header,
        else_args: plan.pre_args,
    };

    // Inside `guard_bb`: `i_0 <= last_i`, so `trip = last_i - i_0 >= 0`.
    let one = push_inst(
        func,
        guard_bb,
        Op::Const(ConstVal::Int32(1)),
        None,
        Some((Repr::Int32, TypeSet::INT32)),
    );
    let last_i = if plan.strict {
        push_inst(
            func,
            guard_bb,
            Op::SubI32(plan.limit, one, OnOverflow::Deopt),
            Some(pre_fs),
            Some((Repr::Int32, TypeSet::INT32)),
        )
    } else {
        plan.limit
    };
    let trip = push_inst(
        func,
        guard_bb,
        Op::SubI32(last_i, primary.init, OnOverflow::Deopt),
        Some(pre_fs),
        Some((Repr::Int32, TypeSet::INT32)),
    );

    // Compute `v_last` for each referenced IV and check `v_last + 1` so loop-body increments wrap safely.
    let mut iv_last: HashMap<usize, ValueId> = HashMap::from([(plan.primary_iv_idx, last_i)]);
    let mut checked_step_ivs: HashSet<usize> = HashSet::new();
    let mut used_ivs: Vec<usize> = Vec::new();
    used_ivs.push(plan.primary_iv_idx);
    for c in &plan.checks {
        if !used_ivs.contains(&c.iv_idx) {
            used_ivs.push(c.iv_idx);
        }
    }
    for &iv_idx in &used_ivs {
        let iv = plan.ivs[iv_idx];
        let v_last = *iv_last.entry(iv_idx).or_insert_with(|| {
            push_inst(
                func,
                guard_bb,
                Op::AddI32(iv.init, trip, OnOverflow::Deopt),
                Some(pre_fs),
                Some((Repr::Int32, TypeSet::INT32)),
            )
        });
        if iv.step_ovf == OnOverflow::Deopt {
            let _ = push_inst(
                func,
                guard_bb,
                Op::AddI32(v_last, one, OnOverflow::Deopt),
                Some(pre_fs),
                Some((Repr::Int32, TypeSet::INT32)),
            );
            checked_step_ivs.insert(iv_idx);
        }
    }

    let (remove_guards, mut wrap_arith) =
        emit_endpoint_checks(func, guard_bb, pre_fs, &plan.ivs, &plan.checks, &iv_last);
    for iv_idx in checked_step_ivs {
        wrap_arith.insert(plan.ivs[iv_idx].step_iid);
    }
    apply_loop_rewrites(func, &remove_guards, &wrap_arith)
}

fn materialize_pre_fs(func: &mut Func, plan: &LoopPredPlan) -> Option<FsId> {
    match &plan.pre_fs {
        PreFsSource::OsrEntry => build_osr_entry_fs(func),
        PreFsSource::CloneWithMap(seed_fs, entries) => {
            let map: HashMap<ValueId, ValueId> = entries.iter().copied().collect();
            Some(clone_fs_substituting(func, *seed_fs, &map))
        }
    }
}

fn apply_loop_rewrites(
    func: &mut Func,
    remove_guards: &HashSet<InstId>,
    wrap_arith: &HashSet<InstId>,
) -> PassStats {
    let mut stats = PassStats::default();
    for &iid in wrap_arith {
        match func.insts[iid].op {
            Op::AddI32(a, b, OnOverflow::Deopt) => {
                func.insts[iid].op = Op::AddI32(a, b, OnOverflow::NoOverflow);
                func.insts[iid].fs = None;
                stats.simplified += 1;
            }
            Op::SubI32(a, b, OnOverflow::Deopt) => {
                func.insts[iid].op = Op::SubI32(a, b, OnOverflow::NoOverflow);
                func.insts[iid].fs = None;
                stats.simplified += 1;
            }
            Op::MulI32(a, b, OnOverflow::Deopt) => {
                func.insts[iid].op = Op::MulI32(a, b, OnOverflow::NoOverflow);
                func.insts[iid].fs = None;
                stats.simplified += 1;
            }
            _ => {}
        }
    }
    for b_idx in 0..func.blocks.len() {
        let blk = &mut func.blocks[BlockId::from_index(b_idx)];
        let before = blk.insts.len();
        blk.insts.retain(|iid| !remove_guards.contains(iid));
        stats.eliminated += before - blk.insts.len();
    }
    stats
}

#[allow(clippy::too_many_arguments)]
fn emit_affine_endpoints(
    func: &mut Func,
    guard_bb: BlockId,
    pre_fs: FsId,
    offset: AffineOffset,
    v0: ValueId,
    v_last: ValueId,
    checked_strides: &mut HashSet<ValueId>,
    max_pos_const: &mut Option<ValueId>,
) -> (ValueId, ValueId) {
    fn emit_pair(
        func: &mut Func,
        guard_bb: BlockId,
        pre_fs: FsId,
        mk: fn(ValueId, ValueId, OnOverflow) -> Op,
        a0: ValueId,
        a1: ValueId,
        b: ValueId,
    ) -> (ValueId, ValueId) {
        let i32_res = Some((Repr::Int32, TypeSet::INT32));
        let e0 = push_inst(
            func,
            guard_bb,
            mk(a0, b, OnOverflow::Deopt),
            Some(pre_fs),
            i32_res,
        );
        let e1 = push_inst(
            func,
            guard_bb,
            mk(a1, b, OnOverflow::Deopt),
            Some(pre_fs),
            i32_res,
        );
        (e0, e1)
    }

    let (scale, add_sub) = match offset {
        AffineOffset::Zero => return (v0, v_last),
        AffineOffset::Add(d) => {
            return emit_pair(func, guard_bb, pre_fs, Op::AddI32, v0, v_last, d);
        }
        AffineOffset::Sub(d) => {
            return emit_pair(func, guard_bb, pre_fs, Op::SubI32, v0, v_last, d);
        }
        AffineOffset::Mul(s) => (s, None),
        AffineOffset::MulAdd(s, d) => (s, Some((true, d))),
        AffineOffset::MulSub(s, d) => (s, Some((false, d))),
    };
    if checked_strides.insert(scale) {
        let i32_res = Some((Repr::Int32, TypeSet::INT32));
        let max_pos = *max_pos_const.get_or_insert_with(|| {
            push_inst(
                func,
                guard_bb,
                Op::Const(ConstVal::Int32(i32::MAX)),
                None,
                i32_res,
            )
        });
        let _ = push_inst(
            func,
            guard_bb,
            Op::GuardBounds(scale, max_pos),
            Some(pre_fs),
            None,
        );
    }
    let (m0, m1) = emit_pair(func, guard_bb, pre_fs, Op::MulI32, v0, v_last, scale);
    match add_sub {
        None => (m0, m1),
        Some((true, d)) => emit_pair(func, guard_bb, pre_fs, Op::AddI32, m0, m1, d),
        Some((false, d)) => emit_pair(func, guard_bb, pre_fs, Op::SubI32, m0, m1, d),
    }
}

fn emit_endpoint_checks(
    func: &mut Func,
    guard_bb: BlockId,
    pre_fs: FsId,
    ivs: &[LinearIv],
    checks: &[PredicatedCheck],
    iv_last: &HashMap<usize, ValueId>,
) -> (HashSet<InstId>, HashSet<InstId>) {
    let mut seen_checks: HashSet<(usize, AffineOffset, ValueId)> = HashSet::new();
    let mut checked_strides: HashSet<ValueId> = HashSet::new();
    let mut max_pos_const: Option<ValueId> = None;
    let mut remove_guards: HashSet<InstId> = HashSet::new();
    let mut wrap_arith: HashSet<InstId> = HashSet::new();
    for c in checks {
        remove_guards.insert(c.guard_iid);
        if let Some(aiid) = c.arith_iid {
            wrap_arith.insert(aiid);
        }
        if let Some(miid) = c.mul_iid {
            wrap_arith.insert(miid);
        }
        if !seen_checks.insert((c.iv_idx, c.offset, c.len)) {
            continue;
        }
        let v0 = ivs[c.iv_idx].init;
        let v_last = iv_last[&c.iv_idx];
        let (lo, hi) = emit_affine_endpoints(
            func,
            guard_bb,
            pre_fs,
            c.offset,
            v0,
            v_last,
            &mut checked_strides,
            &mut max_pos_const,
        );
        let _ = push_inst(
            func,
            guard_bb,
            Op::GuardBounds(lo, c.len),
            Some(pre_fs),
            None,
        );
        let _ = push_inst(
            func,
            guard_bb,
            Op::GuardBounds(hi, c.len),
            Some(pre_fs),
            None,
        );
    }
    (remove_guards, wrap_arith)
}

fn collect_loop_blocks(
    header: BlockId,
    latch: BlockId,
    preds: &[Vec<BlockId>],
    n: usize,
) -> Vec<bool> {
    let mut in_loop = vec![false; n];
    in_loop[header.index()] = true;
    let mut work = Vec::new();
    if !core::mem::replace(&mut in_loop[latch.index()], true) {
        work.push(latch);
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

fn is_const_i32_one(func: &Func, v: ValueId) -> bool {
    matches!(
        func.values[v].def,
        Def::Inst(iid) if matches!(func.insts[iid].op, Op::Const(ConstVal::Int32(1)))
    )
}

const fn invert_cmp(cmp: IntCmp) -> IntCmp {
    use IntCmp as C;
    match cmp {
        C::Eq => C::Ne,
        C::Ne => C::Eq,
        C::Lt => C::Ge,
        C::Le => C::Gt,
        C::Gt => C::Le,
        C::Ge => C::Lt,
        C::Ult => C::Uge,
        C::Ule => C::Ugt,
        C::Ugt => C::Ule,
        C::Uge => C::Ult,
    }
}
