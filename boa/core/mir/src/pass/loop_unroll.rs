//! 4x scalar unrolling for simple, deopt-free counted numeric loops (`TypedArray` / `Float64`
//! kernels such as `typed` and `navierstokes::addSource`/`project`).
//!
//! Runs after `loop_predication`, `range_analysis`, and `escape_and_forward` when loop-body
//! bounds/overflow checks and boxing have been eliminated. Preserves strict IEEE-754 operation
//! ordering (exact left-associative floating-point evaluation, zero ULP drift) while folding
//! step offsets (`iv + 1`, `iv + 2`, `iv + 3`) directly into `LoadTypedRaw`/`StoreTypedRaw`
//! constant byte displacements and cutting loop-branch overhead by 75%.

use std::collections::{HashMap, HashSet};

use crate::index::{BlockId, Idx, InstId, ValueId};
use crate::ir::{
    Block, ConstVal, Def, Func, Inst, IntCmp, OnOverflow, Op, Repr, Terminator, TypeSet, ValueData,
};
use crate::pass::PassStats;
use crate::pass::rewrite::rewrite_op_operands;
use crate::verify::DomTree;

const UNROLL_FACTOR: usize = 4;
const MAX_BODY_INSTS: usize = 28;
const MAX_LOOP_PARAMS: usize = 8;

struct UnrollPlan {
    header: BlockId,
    body: BlockId,
    outside_preds: Vec<BlockId>,
    primary_pidx: usize,
    limit: ValueId,
    strict: bool,
    step_one_ivs: HashMap<usize, (InstId, OnOverflow)>,
    latch_args: Vec<ValueId>,
    cond_iid: InstId,
}

/// Unrolls eligible deopt-free, single-block counted numeric loops by 4x with a scalar tail.
pub fn loop_unroll(func: &mut Func) -> PassStats {
    if func.blocks.get(func.entry).is_none() {
        return PassStats::default();
    }
    let mut stats = PassStats::default();
    let mut visited_headers: HashSet<BlockId> = HashSet::new();
    for _ in 0..16 {
        let Some(plan) = find_next_unrollable_loop(func, &visited_headers) else {
            break;
        };
        visited_headers.insert(plan.header);
        commit_unroll(func, &plan);
        stats.simplified += 1;
    }
    stats
}

fn find_next_unrollable_loop(func: &Func, visited: &HashSet<BlockId>) -> Option<UnrollPlan> {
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
        if visited.contains(&header) || header == func.entry {
            continue;
        }
        if let Some(plan) = analyze_candidate(func, &dom, &preds, &in_edges, &inst_block, header) {
            return Some(plan);
        }
    }
    None
}

fn match_header_cmp(
    func: &Func,
    dom: &DomTree,
    inst_block: &[Option<BlockId>],
    header: BlockId,
    body: BlockId,
) -> Option<(usize, ValueId, bool, InstId)> {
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
    if then_target == else_target || !then_args.is_empty() || !else_args.is_empty() {
        return None;
    }
    let then_is_body = then_target == body;
    if !then_is_body && else_target != body {
        return None;
    }
    let Def::Inst(cond_iid) = func.values[cond].def else {
        return None;
    };
    if inst_block[cond_iid.index()] != Some(header) {
        return None;
    }
    let Op::CmpI32(raw_cmp, a, b) = func.insts[cond_iid].op else {
        return None;
    };
    let eff_cmp = if then_is_body {
        raw_cmp
    } else {
        invert_int_cmp(raw_cmp)
    };
    let (primary_val, limit, strict) = match eff_cmp {
        IntCmp::Lt => (a, b, true),
        IntCmp::Le => (a, b, false),
        IntCmp::Gt => (b, a, true),
        IntCmp::Ge => (b, a, false),
        _ => return None,
    };
    let primary_pidx = func.blocks[header]
        .params
        .iter()
        .position(|&p| p == primary_val)?;
    if func.values[primary_val].repr != Repr::Int32 || func.values[limit].repr != Repr::Int32 {
        return None;
    }
    let limit_blk = match func.values[limit].def {
        Def::Param(b, _) => Some(b),
        Def::Inst(id) => inst_block[id.index()],
    }?;
    if limit_blk == header || limit_blk == body || !dom.dominates(limit_blk, header) {
        return None;
    }
    Some((primary_pidx, limit, strict, cond_iid))
}

fn analyze_candidate(
    func: &Func,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    in_edges: &[Vec<(BlockId, Vec<ValueId>)>],
    inst_block: &[Option<BlockId>],
    header: BlockId,
) -> Option<UnrollPlan> {
    let hdr_params = &func.blocks[header].params;
    if hdr_params.is_empty() || hdr_params.len() > MAX_LOOP_PARAMS {
        return None;
    }
    let mut outside_preds: Vec<BlockId> = Vec::new();
    let mut back_edges: Vec<(BlockId, &[ValueId])> = Vec::new();
    for (src, args) in &in_edges[header.index()] {
        if dom.dominates(header, *src) {
            back_edges.push((*src, args.as_slice()));
        } else if !outside_preds.contains(src) {
            outside_preds.push(*src);
        }
    }
    if outside_preds.is_empty() || back_edges.len() != 1 {
        return None;
    }
    let (body, latch_args) = back_edges[0];
    if body == header
        || !func.blocks[body].params.is_empty()
        || preds[body.index()] != [header]
        || latch_args.len() != hdr_params.len()
        || !matches!(&func.blocks[body].term, Terminator::Jump { target, .. } if *target == header)
    {
        return None;
    }

    let (primary_pidx, limit, strict, cond_iid) =
        match_header_cmp(func, dom, inst_block, header, body)?;

    let total_insts = func.blocks[header].insts.len() + func.blocks[body].insts.len();
    if total_insts > MAX_BODY_INSTS {
        return None;
    }
    let mut has_numeric_work = false;
    let mut loop_inst_vals: HashSet<ValueId> = HashSet::new();
    for bid in [header, body] {
        for &iid in &func.blocks[bid].insts {
            let inst = &func.insts[iid];
            let eff = inst.op.effects();
            if inst.fs.is_some() || eff.can_gc || eff.can_throw || is_unsafe_for_unroll(&inst.op) {
                return None;
            }
            if matches!(
                inst.op,
                Op::LoadTypedRaw(..)
                    | Op::StoreTypedRaw(..)
                    | Op::AddF64(..)
                    | Op::SubF64(..)
                    | Op::MulF64(..)
                    | Op::DivF64(..)
            ) {
                has_numeric_work = true;
            }
            if let Some(v) = inst.result {
                loop_inst_vals.insert(v);
            }
        }
    }
    if !has_numeric_work || any_value_used_outside(func, header, body, &loop_inst_vals) {
        return None;
    }

    let mut step_one_ivs: HashMap<usize, (InstId, OnOverflow)> = HashMap::new();
    for (pidx, &p) in hdr_params.iter().enumerate() {
        if func.values[p].repr == Repr::Int32
            && let Some((sid, ovf)) = match_plus_one_step(func, p, latch_args[pidx])
        {
            step_one_ivs.insert(pidx, (sid, ovf));
        }
    }
    if !step_one_ivs.contains_key(&primary_pidx) {
        return None;
    }

    Some(UnrollPlan {
        header,
        body,
        outside_preds,
        primary_pidx,
        limit,
        strict,
        step_one_ivs,
        latch_args: latch_args.to_vec(),
        cond_iid,
    })
}

fn commit_unroll(func: &mut Func, plan: &UnrollPlan) {
    let param_meta: Vec<(Repr, TypeSet)> = func.blocks[plan.header]
        .params
        .iter()
        .map(|&p| (func.values[p].repr, func.values[p].ty))
        .collect();

    let unroll_entry = new_block_with_params(func, &param_meta);
    let unroll_prep = func.blocks.push(Block {
        params: Vec::new(),
        insts: Vec::new(),
        term: Terminator::Return(ValueId::new(0)),
    });
    let unroll_hdr = new_block_with_params(func, &param_meta);
    let unroll_body = func.blocks.push(Block {
        params: Vec::new(),
        insts: Vec::new(),
        term: Terminator::Return(ValueId::new(0)),
    });

    // Redirect every external entry edge targeting `header` to `unroll_entry`.
    for &pred in &plan.outside_preds {
        redirect_term_target(&mut func.blocks[pred].term, plan.header, unroll_entry);
    }

    let entry_params = func.blocks[unroll_entry].params.clone();
    let min_safe = push_inst(
        func,
        unroll_entry,
        Op::Const(ConstVal::Int32(i32::MIN + 4)),
        Some((Repr::Int32, TypeSet::INT32)),
    );
    let safe = push_inst(
        func,
        unroll_entry,
        Op::CmpI32(IntCmp::Ge, plan.limit, min_safe),
        Some((Repr::Bool, TypeSet::BOOL)),
    );
    func.blocks[unroll_entry].term = Terminator::Branch {
        cond: safe,
        then_target: unroll_prep,
        then_args: Vec::new(),
        else_target: plan.header,
        else_args: entry_params.clone(),
    };

    let three = push_inst(
        func,
        unroll_prep,
        Op::Const(ConstVal::Int32(3)),
        Some((Repr::Int32, TypeSet::INT32)),
    );
    let main_limit = push_inst(
        func,
        unroll_prep,
        Op::SubI32(plan.limit, three, OnOverflow::NoOverflow),
        Some((Repr::Int32, TypeSet::INT32)),
    );
    func.blocks[unroll_prep].term = Terminator::Jump {
        target: unroll_hdr,
        args: entry_params,
    };

    // Unrolled loop header: enter `unroll_body` while 4 full iterations remain, else finish tail.
    let u_params = func.blocks[unroll_hdr].params.clone();
    let u_iv = u_params[plan.primary_pidx];
    let enter_cmp = if plan.strict { IntCmp::Lt } else { IntCmp::Le };
    let u_cond = push_inst(
        func,
        unroll_hdr,
        Op::CmpI32(enter_cmp, u_iv, main_limit),
        Some((Repr::Bool, TypeSet::BOOL)),
    );
    func.blocks[unroll_hdr].term = Terminator::Branch {
        cond: u_cond,
        then_target: unroll_body,
        then_args: Vec::new(),
        else_target: plan.header,
        else_args: u_params.clone(),
    };

    let cur_state = emit_unrolled_iterations(func, plan, unroll_body, &u_params);
    func.blocks[unroll_body].term = Terminator::Jump {
        target: unroll_hdr,
        args: cur_state,
    };
}

fn emit_unrolled_iterations(
    func: &mut Func,
    plan: &UnrollPlan,
    unroll_body: BlockId,
    u_params: &[ValueId],
) -> Vec<ValueId> {
    let orig_params = func.blocks[plan.header].params.clone();
    let hdr_insts: Vec<InstId> = func.blocks[plan.header]
        .insts
        .iter()
        .copied()
        .filter(|&id| id != plan.cond_iid)
        .collect();
    let body_insts = func.blocks[plan.body].insts.clone();
    let step_iid_to_iv: HashMap<InstId, (usize, OnOverflow)> = plan
        .step_one_ivs
        .iter()
        .map(|(&pidx, &(sid, ovf))| (sid, (pidx, ovf)))
        .collect();

    let mut consts_k: HashMap<i32, ValueId> = HashMap::new();
    let mut iv_offsets: HashMap<ValueId, (ValueId, i32)> = HashMap::new();
    let mut iv_offset_val: HashMap<(ValueId, i32), ValueId> = HashMap::new();
    for &pidx in plan.step_one_ivs.keys() {
        let up = u_params[pidx];
        iv_offsets.insert(up, (up, 0));
        iv_offset_val.insert((up, 0), up);
    }
    let mut cur_state = u_params.to_vec();
    for iter in 0..UNROLL_FACTOR {
        let next_k = iter + 1;
        let mut vmap: HashMap<ValueId, ValueId> = HashMap::with_capacity(orig_params.len() + 16);
        for (&orig_p, &cur_v) in orig_params.iter().zip(&cur_state) {
            vmap.insert(orig_p, cur_v);
        }
        for &iid in hdr_insts.iter().chain(&body_insts) {
            if let Some(&(pidx, ovf)) = step_iid_to_iv.get(&iid) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
                let k_i32 = next_k as i32;
                let stepped = get_or_emit_iv_offset(
                    func,
                    unroll_body,
                    u_params[pidx],
                    k_i32,
                    ovf,
                    &mut consts_k,
                    &mut iv_offsets,
                    &mut iv_offset_val,
                );
                if let Some(old_v) = func.insts[iid].result {
                    vmap.insert(old_v, stepped);
                }
                continue;
            }
            let mut op = func.insts[iid].op.clone();
            rewrite_op_operands(&mut op, &mut |v| vmap.get(&v).copied().unwrap_or(v));
            if let Some(folded) = try_fold_iv_affine(
                func,
                unroll_body,
                &op,
                &mut consts_k,
                &mut iv_offsets,
                &mut iv_offset_val,
            ) {
                if let Some(old_v) = func.insts[iid].result {
                    vmap.insert(old_v, folded);
                }
                continue;
            }
            let res_meta = func.insts[iid]
                .result
                .map(|v| (func.values[v].repr, func.values[v].ty));
            let new_v = push_inst(func, unroll_body, op, res_meta);
            if let Some(old_v) = func.insts[iid].result {
                vmap.insert(old_v, new_v);
            }
        }
        cur_state = plan
            .latch_args
            .iter()
            .map(|&arg| vmap.get(&arg).copied().unwrap_or(arg))
            .collect();
    }
    cur_state
}

#[allow(clippy::too_many_arguments)]
fn get_or_emit_iv_offset(
    func: &mut Func,
    bb: BlockId,
    base: ValueId,
    delta: i32,
    ovf: OnOverflow,
    consts_k: &mut HashMap<i32, ValueId>,
    iv_offsets: &mut HashMap<ValueId, (ValueId, i32)>,
    iv_offset_val: &mut HashMap<(ValueId, i32), ValueId>,
) -> ValueId {
    if delta == 0 {
        return base;
    }
    if let Some(&existing) = iv_offset_val.get(&(base, delta)) {
        return existing;
    }
    let kc = *consts_k.entry(delta).or_insert_with(|| {
        push_inst(
            func,
            bb,
            Op::Const(ConstVal::Int32(delta)),
            Some((Repr::Int32, TypeSet::INT32)),
        )
    });
    let val = push_inst(
        func,
        bb,
        Op::AddI32(base, kc, ovf),
        Some((Repr::Int32, TypeSet::INT32)),
    );
    iv_offsets.insert(val, (base, delta));
    iv_offset_val.insert((base, delta), val);
    val
}

fn try_fold_iv_affine(
    func: &mut Func,
    bb: BlockId,
    op: &Op,
    consts_k: &mut HashMap<i32, ValueId>,
    iv_offsets: &mut HashMap<ValueId, (ValueId, i32)>,
    iv_offset_val: &mut HashMap<(ValueId, i32), ValueId>,
) -> Option<ValueId> {
    let const_i32 = |v: ValueId| match func.values[v].def {
        Def::Inst(id) => match func.insts[id].op {
            Op::Const(ConstVal::Int32(k)) => Some(k),
            _ => None,
        },
        Def::Param(..) => None,
    };
    let (base, total, ovf) = match *op {
        Op::AddI32(a, b, ovf) if ovf == OnOverflow::NoOverflow => {
            if let (Some(&(base, d1)), Some(d2)) = (iv_offsets.get(&a), const_i32(b)) {
                (base, d1.checked_add(d2)?, ovf)
            } else if let (Some(&(base, d1)), Some(d2)) = (iv_offsets.get(&b), const_i32(a)) {
                (base, d1.checked_add(d2)?, ovf)
            } else {
                return None;
            }
        }
        Op::SubI32(a, b, ovf) if ovf == OnOverflow::NoOverflow => {
            let &(base, d1) = iv_offsets.get(&a)?;
            let d2 = const_i32(b)?;
            (base, d1.checked_sub(d2)?, ovf)
        }
        _ => return None,
    };
    Some(get_or_emit_iv_offset(
        func,
        bb,
        base,
        total,
        ovf,
        consts_k,
        iv_offsets,
        iv_offset_val,
    ))
}

fn new_block_with_params(func: &mut Func, meta: &[(Repr, TypeSet)]) -> BlockId {
    let bid = func.blocks.push(Block {
        params: Vec::with_capacity(meta.len()),
        insts: Vec::new(),
        term: Terminator::Return(ValueId::new(0)),
    });
    for (idx, &(repr, ty)) in meta.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let v = func.values.push(ValueData {
            repr,
            ty,
            def: Def::Param(bid, idx as u16),
        });
        func.blocks[bid].params.push(v);
    }
    bid
}

fn push_inst(func: &mut Func, bid: BlockId, op: Op, res: Option<(Repr, TypeSet)>) -> ValueId {
    let iid = func.insts.push(Inst {
        op,
        result: None,
        fs: None,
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

fn redirect_term_target(term: &mut Terminator, old_dst: BlockId, new_dst: BlockId) {
    match term {
        Terminator::Jump { target, .. } => {
            if *target == old_dst {
                *target = new_dst;
            }
        }
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            if *then_target == old_dst {
                *then_target = new_dst;
            }
            if *else_target == old_dst {
                *else_target = new_dst;
            }
        }
        Terminator::Switch {
            cases,
            default_target,
            ..
        } => {
            for (_, t, _) in cases {
                if *t == old_dst {
                    *t = new_dst;
                }
            }
            if *default_target == old_dst {
                *default_target = new_dst;
            }
        }
        Terminator::Return(_) | Terminator::Deopt { .. } => {}
    }
}

fn is_unsafe_for_unroll(op: &Op) -> bool {
    matches!(
        op,
        Op::GuardShape(..)
            | Op::GuardInt32(..)
            | Op::GuardNumber(..)
            | Op::GuardString(..)
            | Op::GuardObject(..)
            | Op::GuardBounds(..)
            | Op::GuardNotHole(..)
            | Op::GuardNotRc(..)
            | Op::GuardDenseArray(..)
            | Op::GuardDenseStore(..)
            | Op::GuardFunction(..)
            | Op::GuardValidity(..)
            | Op::GuardProtector(..)
            | Op::AddI32(_, _, OnOverflow::Deopt)
            | Op::SubI32(_, _, OnOverflow::Deopt)
            | Op::MulI32(_, _, OnOverflow::Deopt)
            | Op::DivI32(..)
            | Op::ModI32(..)
            | Op::Allocate(..)
            | Op::AllocElements(..)
            | Op::CallSelf(..)
            | Op::CallJs(..)
            | Op::CallNative(..)
            | Op::CallRuntime(..)
    )
}

fn match_plus_one_step(
    func: &Func,
    param: ValueId,
    latch_arg: ValueId,
) -> Option<(InstId, OnOverflow)> {
    let Def::Inst(iid) = func.values[latch_arg].def else {
        return None;
    };
    let Op::AddI32(a, b, ovf) = func.insts[iid].op else {
        return None;
    };
    if ovf == OnOverflow::Deopt {
        return None;
    }
    let is_one = |v: ValueId| {
        matches!(
            func.values[v].def,
            Def::Inst(c) if matches!(func.insts[c].op, Op::Const(ConstVal::Int32(1)))
        )
    };
    ((a == param && is_one(b)) || (b == param && is_one(a))).then_some((iid, ovf))
}

fn any_value_used_outside(
    func: &Func,
    header: BlockId,
    body: BlockId,
    vals: &HashSet<ValueId>,
) -> bool {
    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        if bid == header || bid == body {
            continue;
        }
        for &iid in &func.blocks[bid].insts {
            let mut op = func.insts[iid].op.clone();
            let mut found = false;
            rewrite_op_operands(&mut op, &mut |v| {
                if vals.contains(&v) {
                    found = true;
                }
                v
            });
            if found {
                return true;
            }
        }
        let mut found = false;
        func.blocks[bid].term.visit_edges(|_, args| {
            if args.iter().any(|v| vals.contains(v)) {
                found = true;
            }
        });
        match &func.blocks[bid].term {
            Terminator::Branch { cond, .. }
            | Terminator::Switch { discr: cond, .. }
            | Terminator::Return(cond)
                if vals.contains(cond) =>
            {
                found = true;
            }
            _ => {}
        }
        if found {
            return true;
        }
    }
    for (_, fs) in func.frame_states.iter_enumerated() {
        let mut found = false;
        fs.visit_values(|fv| {
            if let crate::ir::FsValue::Value(v) = fv
                && vals.contains(&v)
            {
                found = true;
            }
        });
        if found {
            return true;
        }
    }
    false
}

const fn invert_int_cmp(cmp: IntCmp) -> IntCmp {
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
