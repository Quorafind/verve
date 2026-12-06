//! Comprehensive unit tests for `boa_mir` optimization passes and the default pipeline.

use boa_jit_abi::RawValue;

use crate::pass::{
    const_fold, dce, gvn, propagate_types_and_simplify_boxes, run_default_pipeline,
    run_default_pipeline_checked,
};
use crate::{
    BitOp, BlockId, CallTarget, ConstVal, DeoptReason, FieldKind, FloatCmp, FrameState, FsId,
    FsValue, Func, FuncBuilder, FunctionRef, HeapRef, IntCmp, OnOverflow, Op, ProtectorId, Repr,
    Terminator, TypeSet, ValueId, VirtualObject, verify,
};

fn empty_fs(function: u32, bytecode_offset: u32) -> FrameState {
    FrameState {
        function: FunctionRef::new(function),
        bytecode_offset,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers: Vec::new(),
        context: FsValue::Undefined,
        after_call: None,
    }
}

fn count_ops(func: &Func, pred: impl Fn(&Op) -> bool) -> usize {
    func.blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| pred(&func.insts[iid].op))
        .count()
}

fn total_insts(func: &Func) -> usize {
    func.blocks
        .iter_enumerated()
        .map(|(_, b)| b.insts.len())
        .sum()
}

fn jump(b: &mut FuncBuilder, target: BlockId, args: Vec<ValueId>) {
    b.terminate(Terminator::Jump { target, args });
}

fn branch(
    b: &mut FuncBuilder,
    cond: ValueId,
    then_target: BlockId,
    then_args: Vec<ValueId>,
    else_target: BlockId,
    else_args: Vec<ValueId>,
) {
    b.terminate(Terminator::Branch {
        cond,
        then_target,
        then_args,
        else_target,
        else_args,
    });
}

#[test]
fn repr_eliminates_box_unbox_roundtrips_and_redundant_guards() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let i_raw = b.emit_val(Op::Const(ConstVal::Int32(7)), None);
    let f_raw = b.emit_val(Op::Const(ConstVal::Float64(2.5_f64.to_bits())), None);
    let fs0 = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0)],
        ..empty_fs(0, 0)
    });

    let boxed_i = b.emit_val(Op::BoxInt32(i_raw), None);
    b.emit_void(Op::GuardInt32(boxed_i), Some(fs0));
    b.emit_void(Op::GuardNumber(boxed_i), Some(fs0));
    b.emit_void(Op::GuardNotHole(boxed_i), Some(fs0));
    let unboxed_i = b.emit_val(Op::UnboxInt32(boxed_i), None);

    let boxed_f = b.emit_val(Op::BoxFloat64(f_raw), None);
    b.emit_void(Op::GuardNumber(boxed_f), Some(fs0));
    b.emit_void(Op::GuardNotHole(boxed_f), Some(fs0));
    let unboxed_f = b.emit_val(Op::UnboxFloat64(boxed_f), None);

    b.emit_void(Op::GuardInt32(p0), Some(fs0));
    let u_p0 = b.emit_val(Op::UnboxInt32(p0), None);
    let reboxed_p0 = b.emit_val(Op::BoxInt32(u_p0), None);
    let fs1 = b.create_frame_state(FrameState {
        registers: vec![
            FsValue::Value(unboxed_i),
            FsValue::Value(unboxed_f),
            FsValue::Value(reboxed_p0),
        ],
        ..empty_fs(0, 12)
    });
    b.emit_void(Op::GuardBounds(unboxed_i, u_p0), Some(fs1));
    let sum_f = b.emit_val(Op::AddF64(unboxed_f, f_raw), None);
    let sum_i = b.emit_val(Op::TruncateToInt32(sum_f), None);
    let fin = b.emit_val(Op::AddI32(unboxed_i, sum_i, OnOverflow::Wrap), None);
    let out = b.emit_val(Op::BoxInt32(fin), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = propagate_types_and_simplify_boxes(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(
        stats.eliminated >= 8,
        "expected >= 8 eliminations, got {stats:?}"
    );
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardNumber(_))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardNotHole(_))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardInt32(_))), 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::UnboxFloat64(_))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::UnboxInt32(_))), 1);
}

#[test]
fn repr_propagates_types_across_diamond_and_loop_params() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, merge_bb, header, body, exit) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );
    let p0 = b.emit_val(Op::Param(0), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    let n = b.emit_val(Op::UnboxInt32(p0), None);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Gt, n, zero), None);
    branch(&mut b, cond, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    let bi = b.emit_val(Op::BoxInt32(one), None);
    jump(&mut b, merge_bb, vec![bi, bi]);

    b.switch_to_block(else_bb);
    let flt = b.emit_val(Op::Const(ConstVal::Float64(1.5_f64.to_bits())), None);
    let bf = b.emit_val(Op::BoxFloat64(flt), None);
    let bi2 = b.emit_val(Op::BoxInt32(zero), None);
    jump(&mut b, merge_bb, vec![bf, bi2]);

    let m_num = b.add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
    let m_i32 = b.add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(merge_bb);
    b.emit_void(Op::GuardNumber(m_num), Some(fs));
    b.emit_void(Op::GuardInt32(m_i32), Some(fs));
    jump(&mut b, header, vec![m_i32]);

    let acc = b.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(header);
    b.emit_void(Op::GuardInt32(acc), Some(fs));
    let acc_i = b.emit_val(Op::UnboxInt32(acc), None);
    let keep_going = b.emit_val(Op::CmpI32(IntCmp::Lt, acc_i, n), None);
    branch(&mut b, keep_going, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let next_i = b.emit_val(Op::AddI32(acc_i, one, OnOverflow::Wrap), None);
    let next_box = b.emit_val(Op::BoxInt32(next_i), None);
    jump(&mut b, header, vec![next_box]);

    b.switch_to_block(exit);
    b.terminate(Terminator::Return(acc));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = propagate_types_and_simplify_boxes(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.is_changed());
    let m_num_id = func.blocks[merge_bb].params[0];
    let m_i32_id = func.blocks[merge_bb].params[1];
    let acc_id = func.blocks[header].params[0];
    assert_eq!(func.values[m_num_id].ty, TypeSet::NUMBER);
    assert_eq!(func.values[m_i32_id].ty, TypeSet::INT32);
    assert_eq!(func.values[acc_id].ty, TypeSet::INT32);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardNumber(_))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardInt32(_))), 1);
}

#[test]
fn repr_does_not_leak_branch_guard_to_sibling_branch() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb) = (b.create_block(), b.create_block());
    let p0 = b.emit_val(Op::Param(0), None);
    let flag = b.emit_val(Op::CmpTaggedIdentity(p0, p0), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0)],
        ..empty_fs(0, 0)
    });
    branch(&mut b, flag, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    b.terminate(Terminator::Return(p0));

    b.switch_to_block(else_bb);
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    b.terminate(Terminator::Return(p0));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let _ = propagate_types_and_simplify_boxes(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardInt32(_))), 2);
}

#[test]
fn const_fold_i32_respects_overflow_and_division_traps() {
    let mut b = FuncBuilder::new();
    let fs = b.create_frame_state(empty_fs(0, 0));
    let max = b.emit_val(Op::Const(ConstVal::Int32(i32::MAX)), None);
    let min = b.emit_val(Op::Const(ConstVal::Int32(i32::MIN)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let neg_one = b.emit_val(Op::Const(ConstVal::Int32(-1)), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let twenty = b.emit_val(Op::Const(ConstVal::Int32(20)), None);
    let four = b.emit_val(Op::Const(ConstVal::Int32(4)), None);
    let shift33 = b.emit_val(Op::Const(ConstVal::Int32(33)), None);

    let wrap_ovf = b.emit_val(Op::AddI32(max, one, OnOverflow::Wrap), None);
    let safe_deopt = b.emit_val(Op::AddI32(twenty, four, OnOverflow::Deopt), Some(fs));
    let bad_deopt = b.emit_val(Op::AddI32(max, one, OnOverflow::Deopt), Some(fs));
    let safe_div = b.emit_val(Op::DivI32(twenty, four, OnOverflow::Deopt), Some(fs));
    let div_zero = b.emit_val(Op::DivI32(twenty, zero, OnOverflow::Deopt), Some(fs));
    let div_ovf = b.emit_val(Op::DivI32(min, neg_one, OnOverflow::Deopt), Some(fs));
    let mod_zero = b.emit_val(Op::ModI32(twenty, zero, OnOverflow::Deopt), Some(fs));
    let mod_ovf = b.emit_val(Op::ModI32(min, neg_one, OnOverflow::Deopt), Some(fs));
    let shl = b.emit_val(Op::BitOpI32(BitOp::Shl, one, shift33), None);
    let ushr = b.emit_val(Op::BitOpI32(BitOp::Ushr, neg_one, one), None);

    let acc1 = b.emit_val(Op::AddI32(wrap_ovf, safe_deopt, OnOverflow::Wrap), None);
    let acc2 = b.emit_val(Op::AddI32(acc1, safe_div, OnOverflow::Wrap), None);
    let acc3 = b.emit_val(Op::AddI32(acc2, shl, OnOverflow::Wrap), None);
    let acc4 = b.emit_val(Op::AddI32(acc3, ushr, OnOverflow::Wrap), None);
    let acc5 = b.emit_val(Op::AddI32(acc4, bad_deopt, OnOverflow::Wrap), None);
    let acc6 = b.emit_val(Op::AddI32(acc5, div_zero, OnOverflow::Wrap), None);
    let acc7 = b.emit_val(Op::AddI32(acc6, div_ovf, OnOverflow::Wrap), None);
    let acc8 = b.emit_val(Op::AddI32(acc7, mod_zero, OnOverflow::Wrap), None);
    let acc9 = b.emit_val(Op::AddI32(acc8, mod_ovf, OnOverflow::Wrap), None);
    let res = b.emit_val(Op::BoxInt32(acc9), None);
    b.terminate(Terminator::Return(res));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = const_fold(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.simplified >= 8);

    // Overflowing AddI32(Deopt) and trapping DivI32/ModI32(Deopt) must stay unfolded.
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        1
    );
    assert_eq!(count_ops(&func, |op| matches!(op, Op::DivI32(_, _, _))), 2);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::ModI32(_, _, _))), 2);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::BitOpI32(_, _, _))),
        0
    );

    // Check folded constant values directly on the folded instructions.
    let find_const = |v: ValueId| match func.values[v].def {
        crate::Def::Inst(iid) => func.insts[iid].op.clone(),
        crate::Def::Param(_, _) => panic!("expected inst"),
    };
    assert_eq!(find_const(wrap_ovf), Op::Const(ConstVal::Int32(i32::MIN)));
    assert_eq!(find_const(safe_deopt), Op::Const(ConstVal::Int32(24)));
    assert_eq!(find_const(safe_div), Op::Const(ConstVal::Int32(5)));
    assert_eq!(find_const(shl), Op::Const(ConstVal::Int32(2)));
    assert_eq!(find_const(ushr), Op::Const(ConstVal::Int32(i32::MAX)));
}

#[test]
fn const_fold_f64_ieee754_comparisons_conversions_and_guards() {
    let mut b = FuncBuilder::new();
    let fs = b.create_frame_state(empty_fs(0, 0));
    let neg_zero = b.emit_val(Op::Const(ConstVal::Float64((-0.0_f64).to_bits())), None);
    let pos_zero = b.emit_val(Op::Const(ConstVal::Float64(0.0_f64.to_bits())), None);
    let nan = b.emit_val(Op::Const(ConstVal::Float64(f64::NAN.to_bits())), None);
    let big = b.emit_val(
        Op::Const(ConstVal::Float64(2_147_483_648.0_f64.to_bits())),
        None,
    );
    let neg_one = b.emit_val(Op::Const(ConstVal::Int32(-1)), None);
    let two = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let five = b.emit_val(Op::Const(ConstVal::Int32(5)), None);
    let raw_i = b.emit_val(Op::Const(ConstVal::Raw(RawValue::from_i32(42))), None);
    let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
    let hole = b.emit_val(Op::Const(ConstVal::Hole), None);

    let sum_neg_zero = b.emit_val(Op::AddF64(neg_zero, neg_zero), None);
    let nan_eq = b.emit_val(Op::CmpF64(FloatCmp::Eq, nan, nan), None);
    let nan_ne = b.emit_val(Op::CmpF64(FloatCmp::Ne, nan, nan), None);
    let zero_eq = b.emit_val(Op::CmpF64(FloatCmp::Eq, neg_zero, pos_zero), None);
    let ult = b.emit_val(Op::CmpI32(IntCmp::Ult, neg_one, two), None);
    let id_eq = b.emit_val(Op::CmpTaggedIdentity(undef, undef), None);
    let trunc_big = b.emit_val(Op::TruncateToInt32(big), None);

    // Always-true constant guards must be eliminated.
    b.emit_void(Op::GuardInt32(raw_i), Some(fs));
    b.emit_void(Op::GuardNotHole(undef), Some(fs));
    b.emit_void(Op::GuardBounds(two, five), Some(fs));
    // Failing constant guards must be preserved.
    b.emit_void(Op::GuardNotHole(hole), Some(fs));
    b.emit_void(Op::GuardBounds(five, five), Some(fs));
    b.emit_void(Op::GuardBounds(neg_one, five), Some(fs));

    let keep_flag = b.emit_val(Op::CmpI32(IntCmp::Eq, trunc_big, two), None);
    let b1 = b.create_block();
    let b2 = b.create_block();
    let _ = (nan_eq, nan_ne, zero_eq, ult, id_eq, sum_neg_zero);
    branch(&mut b, keep_flag, b1, vec![], b2, vec![]);

    b.switch_to_block(b1);
    b.terminate(Terminator::Return(raw_i));
    b.switch_to_block(b2);
    b.terminate(Terminator::Return(undef));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = const_fold(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.eliminated, 3);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardInt32(_))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardNotHole(_))), 1);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        2
    );
    assert!(
        count_ops(
            &func,
            |op| matches!(op, Op::Const(ConstVal::Float64(bits)) if *bits == (-0.0_f64).to_bits())
        ) >= 2
    );
    assert!(
        count_ops(&func, |op| matches!(
            op,
            Op::Const(ConstVal::Int32(i32::MIN))
        )) >= 1
    );
    assert!(count_ops(&func, |op| matches!(op, Op::Const(ConstVal::Bool(true)))) >= 2);
    assert!(count_ops(&func, |op| matches!(op, Op::Const(ConstVal::Bool(false)))) >= 2);
}

#[test]
fn const_fold_branch_and_switch_with_dce_cleanup() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, case1_bb, default_bb) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );
    let cond = b.emit_val(Op::Const(ConstVal::Bool(true)), None);
    let v_then = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let v_else = b.emit_val(Op::Const(ConstVal::Int32(9)), None);
    branch(&mut b, cond, then_bb, vec![v_then], else_bb, vec![v_else]);

    let p_then = b.add_block_param(then_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(then_bb);
    let discr = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    b.terminate(Terminator::Switch {
        discr,
        cases: vec![(1, case1_bb, vec![p_then])],
        default_target: default_bb,
        default_args: vec![],
    });

    let p_else = b.add_block_param(else_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(else_bb);
    let dead_box = b.emit_val(Op::BoxInt32(p_else), None);
    b.terminate(Terminator::Return(dead_box));

    let p_case = b.add_block_param(case1_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(case1_bb);
    let res = b.emit_val(Op::BoxInt32(p_case), None);
    b.terminate(Terminator::Return(res));

    b.switch_to_block(default_bb);
    let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
    b.terminate(Terminator::Return(undef));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let fold_stats = const_fold(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(fold_stats.simplified, 2);
    assert!(matches!(
        func.blocks[func.entry].term,
        Terminator::Jump { target, .. } if target == then_bb
    ));
    assert!(matches!(
        func.blocks[then_bb].term,
        Terminator::Jump { target, .. } if target == case1_bb
    ));

    let dce_stats = dce(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(dce_stats.eliminated >= 2);
    assert_eq!(func.blocks.len(), 3);
}

#[test]
fn gvn_eliminates_dominated_pure_ops_and_guards_respecting_scope() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, merge_bb) = (b.create_block(), b.create_block(), b.create_block());
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    b.emit_void(Op::GuardInt32(p1), Some(fs));
    b.emit_void(Op::GuardShape(p0, HeapRef::new(5)), Some(fs));
    b.emit_void(Op::GuardProtector(ProtectorId::new(1)), Some(fs));
    let x = b.emit_val(Op::UnboxInt32(p0), None);
    let y = b.emit_val(Op::UnboxInt32(p1), None);
    let sum_dom = b.emit_val(Op::AddI32(x, y, OnOverflow::Wrap), None);
    let flag = b.emit_val(Op::CmpI32(IntCmp::Lt, x, y), None);
    branch(&mut b, flag, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    // Dominated duplicates: commutative AddI32, GuardInt32, GuardShape, GuardProtector.
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    b.emit_void(Op::GuardShape(p0, HeapRef::new(5)), Some(fs));
    b.emit_void(Op::GuardProtector(ProtectorId::new(1)), Some(fs));
    let sum_dup = b.emit_val(Op::AddI32(y, x, OnOverflow::Wrap), None);
    let diff_then = b.emit_val(Op::SubI32(x, y, OnOverflow::Wrap), None);
    let r_then = b.emit_val(Op::AddI32(sum_dup, diff_then, OnOverflow::Wrap), None);
    jump(&mut b, merge_bb, vec![r_then]);

    b.switch_to_block(else_bb);
    // Sibling branch has its own SubI32(x, y); must NOT be merged with then_bb's SubI32.
    let diff_else = b.emit_val(Op::SubI32(x, y, OnOverflow::Wrap), None);
    let r_else = b.emit_val(Op::AddI32(sum_dom, diff_else, OnOverflow::Wrap), None);
    jump(&mut b, merge_bb, vec![r_else]);

    let merged = b.add_block_param(merge_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(merge_bb);
    // Neither branch writes memory: both GuardInt32 and GuardShape survive the diamond merge.
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    b.emit_void(Op::GuardShape(p0, HeapRef::new(5)), Some(fs));
    let out = b.emit_val(Op::BoxInt32(merged), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = gvn(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.eliminated, 6);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardInt32(_))), 2);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardShape(_, _))), 1);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardProtector(_))),
        1
    );
    assert_eq!(count_ops(&func, |op| matches!(op, Op::SubI32(_, _, _))), 2);
}

#[test]
fn gvn_alias_safe_load_coalescing_and_write_invalidation() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, merge_bb) = (b.create_block(), b.create_block(), b.create_block());
    let obj = b.emit_val(Op::Param(0), None);
    let val = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(obj), FsValue::Value(val)],
        ..empty_fs(0, 0)
    });

    // 1. Two loads at slot 0 with a non-aliasing write to slot 1 in between -> MUST coalesce.
    let l0_a = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 1, val, false), None);
    let l0_b = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);

    // 2. Same-offset write to slot 0 invalidates slot 0 -> MUST NOT coalesce.
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 0, val, false), None);
    let l0_after_store = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);

    // 3. CallJs writes AliasSet::ANY -> invalidates slot 0 and GLOBAL guards, but not pure guards.
    b.emit_void(Op::GuardInt32(val), Some(fs));
    b.emit_void(Op::GuardShape(obj, HeapRef::new(9)), Some(fs));
    let _call = b.emit_val(
        Op::CallJs(CallTarget::Known(HeapRef::new(1)), obj, vec![l0_a, l0_b]),
        Some(fs),
    );
    b.emit_void(Op::GuardInt32(val), Some(fs));
    b.emit_void(Op::GuardShape(obj, HeapRef::new(9)), Some(fs));
    let l0_after_call = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);

    let flag = b.emit_val(Op::CmpTaggedIdentity(l0_after_store, l0_after_call), None);
    branch(&mut b, flag, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 0, val, false), None);
    jump(&mut b, merge_bb, vec![]);

    b.switch_to_block(else_bb);
    jump(&mut b, merge_bb, vec![]);

    // 4. Merge block has 2 predecessors -> MUST NOT reuse l0_after_call from entry.
    b.switch_to_block(merge_bb);
    let l0_merge = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.terminate(Terminator::Return(l0_merge));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let loads_before = count_ops(&func, |op| matches!(op, Op::LoadField(_, _, _, _)));
    assert_eq!(loads_before, 5);

    let stats = gvn(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.eliminated, 2);
    let loads_after = count_ops(&func, |op| matches!(op, Op::LoadField(_, _, _, _)));
    assert_eq!(loads_after, 4);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardInt32(_))), 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardShape(_, _))), 2);
}

#[test]
fn dce_preserves_side_effects_frame_states_and_virtual_objects() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let c1 = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let c2 = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let c3 = b.emit_val(Op::Const(ConstVal::Int32(3)), None);

    // Pure chain referenced only via VirtualObject -> outer FrameState -> GuardInt32.
    let kept_in_vobj = b.emit_val(Op::AddI32(c1, c2, OnOverflow::Wrap), None);
    let kept_in_outer = b.emit_val(Op::MulI32(c2, c3, OnOverflow::Wrap), None);
    // Pure dead chain referenced nowhere.
    let dead_a = b.emit_val(Op::SubI32(c3, c1, OnOverflow::Wrap), None);
    let _dead_b = b.emit_val(Op::MulI32(dead_a, c2, OnOverflow::Wrap), None);

    let inner_alloc = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(2),
        words: 2,
        field_offsets: vec![32],
        fields: vec![FsValue::Value(kept_in_vobj)],
        existing: None,
    });
    let outer_alloc = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(3),
        words: 2,
        field_offsets: vec![32],
        fields: vec![FsValue::Materialize(inner_alloc)],
        existing: None,
    });
    let outer_fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(kept_in_outer)],
        ..empty_fs(0, 4)
    });
    let inner_fs = b.create_frame_state(FrameState {
        outer: Some(outer_fs),
        args: vec![FsValue::Materialize(outer_alloc)],
        ..empty_fs(1, 8)
    });

    b.emit_void(Op::GuardInt32(p0), Some(inner_fs));
    let _unused_call = b.emit_val(
        Op::CallJs(CallTarget::Known(HeapRef::new(4)), p0, vec![]),
        Some(inner_fs),
    );
    b.terminate(Terminator::Return(p0));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = dce(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.eliminated, 2);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::SubI32(_, _, _))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::AddI32(_, _, _))), 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::MulI32(_, _, _))), 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::CallJs(_, _, _))), 1);
}

#[test]
fn dce_cleans_unreachable_blocks_and_unused_loop_params() {
    let mut b = FuncBuilder::new();
    let (header, body, exit, dead_bb) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );
    b.set_osr_entry(header, 16);

    let p0 = b.emit_val(Op::Param(0), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    let limit = b.emit_val(Op::UnboxInt32(p0), None);
    jump(&mut b, header, vec![zero, zero]);

    let idx = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let unused_acc = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Lt, idx, limit), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let next_idx = b.emit_val(Op::AddI32(idx, one, OnOverflow::Wrap), None);
    let next_unused = b.emit_val(Op::AddI32(unused_acc, one, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![next_idx, next_unused]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(idx), None);
    b.terminate(Terminator::Return(out));

    b.switch_to_block(dead_bb);
    let dead_c = b.emit_val(Op::Const(ConstVal::Undefined), None);
    b.terminate(Terminator::Return(dead_c));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(func.blocks.len(), 5);

    let stats = dce(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.eliminated >= 4);
    assert_eq!(func.blocks.len(), 4);
    assert_eq!(func.osr_entry, Some((BlockId::new(1), 16)));
    assert_eq!(func.blocks[BlockId::new(1)].params.len(), 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::AddI32(_, _, _))), 1);
}

#[test]
fn default_pipeline_optimizes_compound_function() {
    let mut b = FuncBuilder::new();
    let (live_bb, dead_bb, merge_bb) = (b.create_block(), b.create_block(), b.create_block());
    let obj = b.emit_val(Op::Param(0), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(obj)],
        ..empty_fs(0, 0)
    });

    b.emit_void(Op::GuardShape(obj, HeapRef::new(7)), Some(fs));
    let f0_a = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.emit_void(Op::GuardInt32(f0_a), Some(fs));
    let f0_b = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.emit_void(Op::GuardShape(obj, HeapRef::new(7)), Some(fs));

    let u1 = b.emit_val(Op::UnboxInt32(f0_a), None);
    let u2 = b.emit_val(Op::UnboxInt32(f0_b), None);
    let c3 = b.emit_val(Op::Const(ConstVal::Int32(3)), None);
    let c4 = b.emit_val(Op::Const(ConstVal::Int32(4)), None);
    let seven = b.emit_val(Op::AddI32(c3, c4, OnOverflow::Deopt), Some(fs));
    let sum1 = b.emit_val(Op::AddI32(u1, seven, OnOverflow::Wrap), None);
    let sum2 = b.emit_val(Op::AddI32(seven, u2, OnOverflow::Wrap), None);
    let boxed_sum = b.emit_val(Op::BoxInt32(sum1), None);
    let roundtrip = b.emit_val(Op::UnboxInt32(boxed_sum), None);
    let _dead_mul = b.emit_val(Op::MulI32(sum2, c4, OnOverflow::Wrap), None);

    let always_true = b.emit_val(Op::CmpI32(IntCmp::Eq, seven, seven), None);
    branch(
        &mut b,
        always_true,
        live_bb,
        vec![roundtrip, sum2],
        dead_bb,
        vec![u1, u2],
    );

    let live_used = b.add_block_param(live_bb, Repr::Int32, TypeSet::INT32);
    let _live_unused = b.add_block_param(live_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(live_bb);
    let doubled = b.emit_val(Op::AddI32(live_used, sum2, OnOverflow::Wrap), None);
    let boxed_out = b.emit_val(Op::BoxInt32(doubled), None);
    b.emit_void(Op::GuardInt32(boxed_out), Some(fs));
    jump(&mut b, merge_bb, vec![boxed_out]);

    let dead_p0 = b.add_block_param(dead_bb, Repr::Int32, TypeSet::INT32);
    let _dead_p1 = b.add_block_param(dead_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(dead_bb);
    let dead_box = b.emit_val(Op::BoxInt32(dead_p0), None);
    jump(&mut b, merge_bb, vec![dead_box]);

    let final_val = b.add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(merge_bb);
    b.terminate(Terminator::Return(final_val));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let before_insts = total_insts(&func);
    let before_blocks = func.blocks.len();

    let stats = run_default_pipeline_checked(&mut func).expect("pipeline must produce valid MIR");
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.total_eliminated() > 0 && stats.total_simplified() > 0);
    assert!(total_insts(&func) < before_insts / 2);
    assert_eq!(func.blocks.len(), before_blocks - 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardShape(_, _))), 1);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadField(_, _, _, _))),
        1
    );
    assert_eq!(count_ops(&func, |op| matches!(op, Op::MulI32(_, _, _))), 0);

    // Running the default pipeline a second time must be idempotent and keep MIR valid.
    let second = run_default_pipeline(&mut func).expect("second pipeline run must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(second.total_eliminated(), 0);
}

#[test]
fn empty_deopt_block_and_single_fs_are_handled_cleanly() {
    let mut b = FuncBuilder::new();
    let fs: FsId = b.create_frame_state(empty_fs(0, 0));
    b.terminate(Terminator::Deopt {
        fs,
        reason: DeoptReason::Unreached,
    });
    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let stats = run_default_pipeline_checked(&mut func).expect("valid trivial deopt func");
    assert_eq!(stats.total_eliminated(), 0);
    assert_eq!(stats.total_simplified(), 0);
    assert_eq!(verify(&func), Ok(()));
}
