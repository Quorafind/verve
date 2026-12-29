//! Unit tests for LICM, integer range analysis, escape analysis/SRA, write-barrier
//! elimination, intra-block load forwarding/DSE, and full O-4 pipeline integration.

use crate::pass::{
    IntRange, escape_and_forward, licm, range_analysis, run_default_pipeline_checked,
};
use crate::{
    BitOp, BlockId, CallTarget, ConstVal, DeoptReason, FieldKind, FloatCmp, FrameState, FsValue,
    Func, FuncBuilder, FunctionRef, HeapRef, IntCmp, IntrinsicOp, OnOverflow, Op, ProtectorId,
    Repr, Terminator, TypeSet, TypedArrayKind, ValueId, verify,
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

fn count_ops_in(func: &Func, bid: BlockId, pred: impl Fn(&Op) -> bool) -> usize {
    func.blocks[bid]
        .insts
        .iter()
        .filter(|&&iid| pred(&func.insts[iid].op))
        .count()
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
fn licm_hoists_pure_ops_alias_safe_loads_and_dominating_guards() {
    let mut b = FuncBuilder::new();
    let (header, body, cond_bb, latch, exit) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );
    let (obj, p_n, p_val) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
        b.emit_val(Op::Param(2), None),
    );
    let fs_entry = b.create_frame_state(FrameState {
        args: vec![
            FsValue::Value(obj),
            FsValue::Value(p_n),
            FsValue::Value(p_val),
        ],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs_entry));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let two = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    jump(&mut b, header, vec![zero, zero]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let acc = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let fs_loop = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(acc)],
        ..empty_fs(0, 12)
    });
    // Dominating guards + alias-safe Fixed[0] load + pure chain -> must hoist to entry.
    b.emit_void(Op::GuardShape(obj, HeapRef::new(3)), Some(fs_loop));
    let inv_load = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.emit_void(Op::GuardInt32(inv_load), Some(fs_loop));
    let inv_i = b.emit_val(Op::UnboxInt32(inv_load), None);
    let inv_mul = b.emit_val(Op::MulI32(inv_i, two, OnOverflow::Wrap), None);
    // Conflicting Fixed[8] load (written below) -> must NOT hoist.
    let alias_load = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 8, Repr::Tagged), None);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 8, p_val, false), None);
    let is_even = b.emit_val(Op::CmpI32(IntCmp::Eq, i, zero), None);
    branch(&mut b, is_even, cond_bb, vec![], latch, vec![acc]);

    // Non-dominating branch guard -> must NOT hoist.
    b.switch_to_block(cond_bb);
    b.emit_void(Op::GuardInt32(p_val), Some(fs_loop));
    let cond_acc = b.emit_val(Op::AddI32(acc, inv_mul, OnOverflow::Wrap), None);
    jump(&mut b, latch, vec![cond_acc]);

    let next_acc = b.add_block_param(latch, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(latch);
    let alias_i = b.emit_val(Op::UnboxInt32(alias_load), None);
    let next_sum = b.emit_val(Op::AddI32(next_acc, alias_i, OnOverflow::Wrap), None);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![next_i, next_sum]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(acc), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let entry = func.entry;

    let stats = licm(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.simplified >= 5);
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::GuardShape(_, _))),
        1
    );
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(
            op,
            Op::LoadField(_, FieldKind::Fixed, 0, _)
        )),
        1
    );
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::MulI32(_, _, _))),
        1
    );
    // Hoisted GuardShape must carry `fs_entry`, not `fs_loop`.
    let hoisted_shape_fs = func.blocks[entry]
        .insts
        .iter()
        .find_map(|&iid| {
            matches!(func.insts[iid].op, Op::GuardShape(_, _)).then(|| func.insts[iid].fs)
        })
        .flatten();
    assert_eq!(hoisted_shape_fs, Some(fs_entry));
    // Conflicting Fixed[8] load stays in body; non-dominating guard stays in cond_bb.
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(
            op,
            Op::LoadField(_, FieldKind::Fixed, 8, _)
        )),
        1
    );
    assert_eq!(
        count_ops_in(&func, cond_bb, |op| matches!(op, Op::GuardInt32(_))),
        1
    );
}

#[test]
fn licm_creates_preheader_forwarding_block_params_for_multi_entry_loop() {
    let mut b = FuncBuilder::new();
    let (left, right, header, body, exit) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );
    let p_flag = b.emit_val(Op::Param(0), None);
    let p_n = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_flag), FsValue::Value(p_n)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let ten = b.emit_val(Op::Const(ConstVal::Int32(10)), None);
    let is_zero = b.emit_val(Op::CmpI32(IntCmp::Eq, n, zero), None);
    branch(&mut b, is_zero, left, vec![], right, vec![]);

    b.switch_to_block(left);
    jump(&mut b, header, vec![zero, one]);

    b.switch_to_block(right);
    jump(&mut b, header, vec![one, ten]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let acc = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    // Pure invariant inside loop with two outside predecessors -> forces preheader creation.
    let inv = b.emit_val(Op::MulI32(n, ten, OnOverflow::Wrap), None);
    let next_acc = b.emit_val(Op::AddI32(acc, inv, OnOverflow::Wrap), None);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![next_i, next_acc]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(acc), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    let blocks_before = func.blocks.len();
    assert_eq!(verify(&func), Ok(()));

    let stats = licm(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.simplified, 1);
    assert_eq!(func.blocks.len(), blocks_before + 1);
    let preheader = BlockId::new(u32::try_from(blocks_before).unwrap());
    assert_eq!(func.blocks[preheader].params.len(), 2);
    assert_eq!(
        count_ops_in(&func, preheader, |op| matches!(op, Op::MulI32(_, _, _))),
        1
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::MulI32(_, _, _))),
        0
    );
}

#[test]
fn licm_nested_loops_hoist_inner_to_outer() {
    let mut b = FuncBuilder::new();
    let (outer_hdr, inner_hdr, inner_body, outer_latch, exit) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );
    let p_n = b.emit_val(Op::Param(0), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_n)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let seven = b.emit_val(Op::Const(ConstVal::Int32(7)), None);
    jump(&mut b, outer_hdr, vec![zero, zero]);

    let i = b.add_block_param(outer_hdr, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(outer_hdr, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(outer_hdr);
    let outer_cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    branch(&mut b, outer_cond, inner_hdr, vec![zero, sum], exit, vec![]);

    let j = b.add_block_param(inner_hdr, Repr::Int32, TypeSet::INT32);
    let inner_sum = b.add_block_param(inner_hdr, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(inner_hdr);
    let inner_cond = b.emit_val(Op::CmpI32(IntCmp::Lt, j, n), None);
    branch(&mut b, inner_cond, inner_body, vec![], outer_latch, vec![]);

    b.switch_to_block(inner_body);
    // `n * 7` is invariant to both loops -> hoists inner -> outer preheader (entry)!
    // `i + 7` is invariant only to inner loop -> hoists to inner preheader!
    let both_inv = b.emit_val(Op::MulI32(n, seven, OnOverflow::Wrap), None);
    let inner_inv = b.emit_val(Op::AddI32(i, seven, OnOverflow::Wrap), None);
    let step = b.emit_val(Op::AddI32(both_inv, inner_inv, OnOverflow::Wrap), None);
    let next_sum = b.emit_val(Op::AddI32(inner_sum, step, OnOverflow::Wrap), None);
    let next_j = b.emit_val(Op::AddI32(j, one, OnOverflow::Wrap), None);
    jump(&mut b, inner_hdr, vec![next_j, next_sum]);

    b.switch_to_block(outer_latch);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    jump(&mut b, outer_hdr, vec![next_i, inner_sum]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let entry = func.entry;

    let stats = licm(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.simplified >= 3);
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::MulI32(_, _, _))),
        1
    );
    assert_eq!(
        count_ops_in(&func, inner_body, |op| matches!(op, Op::MulI32(_, _, _))),
        0
    );
    // Only `next_sum` and `next_j` remain as AddI32 inside `inner_body`.
    assert_eq!(
        count_ops_in(&func, inner_body, |op| matches!(op, Op::AddI32(_, _, _))),
        2
    );
}

#[test]
fn int_range_arithmetic_and_bounds_helpers() {
    let a = IntRange::new(0, 100);
    let b = IntRange::new(-50, 200);
    assert_eq!(a.join(b), IntRange::new(-50, 200));
    assert_eq!(a.intersect(b), IntRange::new(0, 100));
    assert_eq!(a.add(b), IntRange::new(-50, 300));
    assert_eq!(a.sub(b), IntRange::new(-200, 150));
    assert_eq!(a.mul(b), IntRange::new(-5_000, 20_000));
    assert!(a.mul(b).fits_i32());

    let big = IntRange::new(100_000, 100_000);
    assert!(!big.mul(big).fits_i32());
    assert!(IntRange::const_val(i32::MAX).fits_i32());
    assert!(
        !IntRange::const_val(i32::MAX)
            .add(IntRange::const_val(1))
            .fits_i32()
    );
    assert!(IntRange::NON_NEG_I32.fits_i32());
    assert!(IntRange::new(5, 3).is_empty());
    assert!(!IntRange::new(5, 3).fits_i32());
}

#[test]
fn range_eliminates_loop_bounds_and_safe_overflow_while_preserving_risky_ops() {
    let mut b = FuncBuilder::new();
    let (header, body, exit) = (b.create_block(), b.create_block(), b.create_block());
    let arr = b.emit_val(Op::Param(0), None);
    let big_p = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(arr), FsValue::Value(big_p)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(big_p), Some(fs));
    let big = b.emit_val(Op::UnboxInt32(big_p), None);
    let len = b.emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let mask63 = b.emit_val(Op::Const(ConstVal::Int32(63)), None);
    // `small` in [0, 63]: add/sub/mul with [0, 63] cannot overflow i32.
    let small = b.emit_val(Op::BitOpI32(BitOp::And, big, mask63), None);
    let safe_add = b.emit_val(Op::AddI32(small, mask63, OnOverflow::Deopt), Some(fs));
    let safe_sub = b.emit_val(Op::SubI32(safe_add, small, OnOverflow::Deopt), Some(fs));
    let safe_mul = b.emit_val(Op::MulI32(safe_sub, mask63, OnOverflow::Deopt), Some(fs));
    // `big + big` can overflow i32 -> MUST stay Deopt.
    let risky_add = b.emit_val(Op::AddI32(big, big, OnOverflow::Deopt), Some(fs));
    let init_sum = b.emit_val(Op::AddI32(safe_mul, risky_add, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![zero, init_sum]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, len), None);
    branch(&mut b, cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    // 0 <= i < len -> GuardBounds eliminated; i + 1 <= len <= i32::MAX -> Wrap!
    b.emit_void(Op::GuardBounds(i, len), Some(fs));
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Deopt), Some(fs));
    let next_sum = b.emit_val(Op::AddI32(sum, i, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![next_i, next_sum]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = range_analysis(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.eliminated, 1);
    assert_eq!(stats.simplified, 4);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        0
    );
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
                | Op::SubI32(_, _, OnOverflow::Deopt)
                | Op::MulI32(_, _, OnOverflow::Deopt)
        )),
        1
    );
}

#[test]
fn range_branch_narrowing_isolates_then_and_else_subtrees() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, merge_bb) = (b.create_block(), b.create_block(), b.create_block());
    let p = b.emit_val(Op::Param(0), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p), Some(fs));
    let x = b.emit_val(Op::UnboxInt32(p), None);
    let c100 = b.emit_val(Op::Const(ConstVal::Int32(100)), None);
    let c1 = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, x, c100), None);
    branch(&mut b, cond, then_bb, vec![], else_bb, vec![]);

    // In then_bb: x <= 99 -> x + 1 cannot overflow, downgraded to Wrap.
    b.switch_to_block(then_bb);
    let t_inc = b.emit_val(Op::AddI32(x, c1, OnOverflow::Deopt), Some(fs));
    jump(&mut b, merge_bb, vec![t_inc]);

    // In else_bb: x >= 100 -> x + 1 may overflow at i32::MAX, MUST stay Deopt.
    b.switch_to_block(else_bb);
    let e_inc = b.emit_val(Op::AddI32(x, c1, OnOverflow::Deopt), Some(fs));
    jump(&mut b, merge_bb, vec![e_inc]);

    let res = b.add_block_param(merge_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(merge_bb);
    let out = b.emit_val(Op::BoxInt32(res), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = range_analysis(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.simplified, 1);
    assert_eq!(
        count_ops_in(&func, then_bb, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::NoOverflow)
        )),
        1
    );
    assert_eq!(
        count_ops_in(&func, else_bb, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        1
    );
}

#[test]
fn range_ushr_and_string_length_eliminate_overflow_and_bounds() {
    let mut b = FuncBuilder::new();
    let (p_str, p_x) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_str), FsValue::Value(p_x)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardString(p_str), Some(fs));
    b.emit_void(Op::GuardInt32(p_x), Some(fs));
    let x = b.emit_val(Op::UnboxInt32(p_x), None);
    let slen = b.emit_val(Op::Intrinsic(IntrinsicOp::StringLength(p_str)), None);
    let shift24 = b.emit_val(Op::Const(ConstVal::Int32(24)), None);
    let byte_val = b.emit_val(Op::BitOpI32(BitOp::Ushr, x, shift24), None);
    // byte_val in [0, 255] -> byte_val * byte_val in [0, 65025] -> safe Wrap!
    let sq = b.emit_val(Op::MulI32(byte_val, byte_val, OnOverflow::Deopt), Some(fs));
    let then_bb = b.create_block();
    let else_bb = b.create_block();
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, byte_val, slen), None);
    branch(&mut b, cond, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    // byte_val >= 0 (from Ushr 24) and byte_val < slen (from branch) -> GuardBounds eliminated!
    b.emit_void(Op::GuardBounds(byte_val, slen), Some(fs));
    let out_t = b.emit_val(Op::BoxInt32(sq), None);
    b.terminate(Terminator::Return(out_t));

    b.switch_to_block(else_bb);
    let out_e = b.emit_val(Op::BoxInt32(slen), None);
    b.terminate(Terminator::Return(out_e));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = range_analysis(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.simplified, 1);
    assert_eq!(stats.eliminated, 1);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        0
    );
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::MulI32(_, _, OnOverflow::NoOverflow)
        )),
        1
    );
}

#[test]
fn escape_sra_eliminates_non_escaping_object_and_materializes_deopt_snapshots() {
    let mut b = FuncBuilder::new();
    let (p0, p1) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs_alloc = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(0, 0)
    });
    let obj = b.emit_val(Op::Allocate(HeapRef::new(11), 4), Some(fs_alloc));
    let fs_with_obj = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(obj)],
        ..empty_fs(0, 8)
    });
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 8, p0, true), None);
    // First deopt point sees { off 8: p0, off 16: Undefined }.
    b.emit_void(Op::GuardInt32(p0), Some(fs_with_obj));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 16, p1, true), None);
    b.emit_void(Op::GuardShape(obj, HeapRef::new(11)), Some(fs_with_obj));
    // Second deopt point shares `fs_with_obj` originally, sees { off 8: p0, off 16: p1 }.
    b.emit_void(Op::GuardInt32(p1), Some(fs_with_obj));

    let lx = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 8, Repr::Tagged), None);
    let ly = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 16, Repr::Tagged), None);
    let ux = b.emit_val(Op::UnboxInt32(lx), None);
    let uy = b.emit_val(Op::UnboxInt32(ly), None);
    let sum = b.emit_val(Op::AddI32(ux, uy, OnOverflow::Wrap), None);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = escape_and_forward(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.eliminated >= 6);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::Allocate(_, _))), 0);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::StoreField(_, _, _, _, _))),
        0
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadField(_, _, _, _))),
        0
    );
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardShape(_, _))), 0);
    assert_eq!(func.allocations.len(), 2);

    // Check the two GuardInt32 instructions received distinct Materialize snapshots.
    let guard_allocs: Vec<_> = func.blocks[func.entry]
        .insts
        .iter()
        .filter(|&&iid| matches!(func.insts[iid].op, Op::GuardInt32(_)))
        .map(|&iid| {
            let fid = func.insts[iid].fs.unwrap();
            match func.frame_states[fid].registers[0] {
                FsValue::Materialize(aid) => aid,
                other => panic!("expected Materialize, got {other:?}"),
            }
        })
        .collect();
    assert_eq!(guard_allocs.len(), 2);
    assert_ne!(guard_allocs[0], guard_allocs[1]);
    assert_eq!(
        func.allocations[guard_allocs[0]].fields[1],
        FsValue::Undefined
    );
    assert!(matches!(
        func.allocations[guard_allocs[1]].fields[1],
        FsValue::Value(_)
    ));
}

#[test]
fn escape_preserves_escaping_allocs_and_removes_young_write_barriers() {
    let mut b = FuncBuilder::new();
    let (p0, p1) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(0, 0)
    });
    // Escapes via Return: Allocate stays, pre-GC StoreField loses write barrier, post-GC keeps it.
    let obj1 = b.emit_val(Op::Allocate(HeapRef::new(1), 4), Some(fs));
    b.emit_void(Op::StoreField(obj1, FieldKind::Fixed, 8, p0, true), None);
    let _call = b.emit_val(
        Op::CallJs(CallTarget::Known(HeapRef::new(2)), p1, vec![obj1]),
        Some(fs),
    );
    b.emit_void(Op::StoreField(obj1, FieldKind::Fixed, 16, p1, true), None);
    b.terminate(Terminator::Return(obj1));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = escape_and_forward(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.simplified, 1);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::Allocate(_, _))), 1);
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::StoreField(_, FieldKind::Fixed, 8, _, false)
        )),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::StoreField(_, FieldKind::Fixed, 16, _, true)
        )),
        1
    );
}

#[test]
fn escape_keeps_alloc_escaping_to_field_self_store_and_loop_backedge_store() {
    let mut b = FuncBuilder::new();
    let (header, body, exit) = (b.create_block(), b.create_block(), b.create_block());
    let (host, p_n) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(host), FsValue::Value(p_n)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);

    // 1. Escapes into another object's field -> kept.
    let field_esc = b.emit_val(Op::Allocate(HeapRef::new(1), 2), Some(fs));
    b.emit_void(
        Op::StoreField(host, FieldKind::Fixed, 8, field_esc, false),
        None,
    );

    // 2. Self-referential store `self_obj[8] = self_obj` -> kept (prevents VirtualObject cycle).
    let self_obj = b.emit_val(Op::Allocate(HeapRef::new(2), 2), Some(fs));
    b.emit_void(
        Op::StoreField(self_obj, FieldKind::Fixed, 8, self_obj, false),
        None,
    );

    // 3. Allocated outside loop, mutated inside dominated inner loop body -> now scalar-replaced
    //    via a loop-header field phi (`header` receives `p_n` on entry and `bi` on back-edge).
    let loop_obj = b.emit_val(Op::Allocate(HeapRef::new(3), 2), Some(fs));
    b.emit_void(
        Op::StoreField(loop_obj, FieldKind::Fixed, 8, p_n, false),
        None,
    );
    jump(&mut b, header, vec![zero]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    branch(&mut b, cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let bi = b.emit_val(Op::BoxInt32(i), None);
    b.emit_void(
        Op::StoreField(loop_obj, FieldKind::Fixed, 8, bi, false),
        None,
    );
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![next_i]);

    b.switch_to_block(exit);
    let loaded = b.emit_val(
        Op::LoadField(loop_obj, FieldKind::Fixed, 8, Repr::Tagged),
        None,
    );
    b.terminate(Terminator::Return(loaded));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let _ = escape_and_forward(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(count_ops(&func, |op| matches!(op, Op::Allocate(_, _))), 2);
    assert_eq!(func.blocks[header].params.len(), 2);
    assert!(matches!(
        func.blocks[exit].term,
        Terminator::Return(v) if v == func.blocks[header].params[1]
    ));
}

#[test]
fn forward_and_dse_respects_alias_and_deopt_barriers() {
    let mut b = FuncBuilder::new();
    let (o1, o2, v1, v2) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
        b.emit_val(Op::Param(2), None),
        b.emit_val(Op::Param(3), None),
    );
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(o1), FsValue::Value(v1)],
        ..empty_fs(0, 0)
    });
    // 1. Store -> Load forwarding + subsequent overwrite kills dead first store!
    b.emit_void(Op::StoreField(o1, FieldKind::Fixed, 0, v1, false), None);
    let fwd = b.emit_val(Op::LoadField(o1, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.emit_void(Op::StoreField(o1, FieldKind::Fixed, 0, v2, false), None);

    // 2. Aliasing write on `o2[0]` blocks forwarding `o1[0]`.
    b.emit_void(Op::StoreField(o2, FieldKind::Fixed, 0, v1, false), None);
    let reloaded = b.emit_val(Op::LoadField(o1, FieldKind::Fixed, 0, Repr::Tagged), None);

    // 3. Guard (`can_deopt`) between two stores to `o1[8]` blocks DSE.
    b.emit_void(Op::StoreField(o1, FieldKind::Fixed, 8, fwd, false), None);
    b.emit_void(Op::GuardInt32(reloaded), Some(fs));
    b.emit_void(Op::StoreField(o1, FieldKind::Fixed, 8, v2, false), None);
    b.terminate(Terminator::Return(reloaded));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let stats = escape_and_forward(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.eliminated, 2);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadField(_, _, _, _))),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::StoreField(_, _, _, _, _))),
        4
    );
}

#[test]
fn default_pipeline_combines_licm_range_escape_gvn_and_dce_idempotently() {
    let mut b = FuncBuilder::new();
    let (header, body, exit) = (b.create_block(), b.create_block(), b.create_block());
    let (arr, cfg_obj) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs_entry = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(arr), FsValue::Value(cfg_obj)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardObject(arr), Some(fs_entry));
    let len = b.emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    jump(&mut b, header, vec![zero, zero]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, len), None);
    branch(&mut b, cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let fs_loop = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(sum)],
        ..empty_fs(0, 20)
    });
    // Loop-invariant shape guard + fixed field load (offset 24, disjoint from tmp's 8/16).
    b.emit_void(Op::GuardShape(cfg_obj, HeapRef::new(9)), Some(fs_loop));
    let factor_t = b.emit_val(
        Op::LoadField(cfg_obj, FieldKind::Fixed, 24, Repr::Tagged),
        None,
    );
    b.emit_void(Op::GuardInt32(factor_t), Some(fs_loop));
    // Redundant bounds check & safe i+1 overflow check.
    b.emit_void(Op::GuardBounds(i, len), Some(fs_loop));
    // Non-escaping temporary object inside loop body.
    let tmp = b.emit_val(Op::Allocate(HeapRef::new(4), 3), Some(fs_loop));
    let boxed_i = b.emit_val(Op::BoxInt32(i), None);
    b.emit_void(
        Op::StoreField(tmp, FieldKind::Fixed, 8, boxed_i, true),
        None,
    );
    b.emit_void(
        Op::StoreField(tmp, FieldKind::Fixed, 16, factor_t, true),
        None,
    );
    b.emit_void(Op::GuardShape(tmp, HeapRef::new(4)), Some(fs_loop));
    let lx = b.emit_val(Op::LoadField(tmp, FieldKind::Fixed, 8, Repr::Tagged), None);
    let ly = b.emit_val(Op::LoadField(tmp, FieldKind::Fixed, 16, Repr::Tagged), None);
    let ux = b.emit_val(Op::UnboxInt32(lx), None);
    let uy = b.emit_val(Op::UnboxInt32(ly), None);
    let term = b.emit_val(Op::AddI32(ux, uy, OnOverflow::Wrap), None);
    let next_sum = b.emit_val(Op::AddI32(sum, term, OnOverflow::Wrap), None);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Deopt), Some(fs_loop));
    jump(&mut b, header, vec![next_i, next_sum]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let entry = func.entry;

    let stats = run_default_pipeline_checked(&mut func).expect("pipeline must preserve valid MIR");
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.licm.simplified >= 3);
    assert!(stats.range.eliminated >= 1 && stats.range.simplified >= 1);
    assert!(stats.escape.eliminated >= 5);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::Allocate(_, _))), 0);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        0
    );
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        0
    );
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(
            op,
            Op::LoadField(_, FieldKind::Fixed, 24, _)
        )),
        1
    );

    // Second pass folds newly exposed UnboxInt32(BoxInt32) and hoists UnboxInt32(factor_t);
    // third pass reaches a strict fixpoint.
    let _second = run_default_pipeline_checked(&mut func).expect("second run must stay valid");
    let third = run_default_pipeline_checked(&mut func).expect("third run must stay valid");
    assert_eq!(third.total_eliminated(), 0);
    assert_eq!(third.total_simplified(), 0);
}

#[test]
fn licm_synthesizes_preheader_fs_hoists_typed_len_and_forwards_typed_raw() {
    let mut b = FuncBuilder::new();
    let arr = b.emit_val(Op::Param(0), None);
    let zero_i = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one_i = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let zero_f = b.emit_val(Op::Const(ConstVal::Float64(0.0_f64.to_bits())), None);
    let one_f = b.emit_val(Op::Const(ConstVal::Float64(1.0_f64.to_bits())), None);
    // Entry has NO FrameState at all — LICM must synthesize one from `header`!
    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();
    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(header, Repr::Float64, TypeSet::DOUBLE);
    jump(&mut b, header, vec![zero_i, zero_f]);

    b.switch_to_block(header);
    // Header FrameState mentions loop header params `i` and `sum`.
    let fs_hdr = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(arr)],
        registers: vec![FsValue::Value(i), FsValue::Value(sum)],
        ..empty_fs(0, 12)
    });
    let _d0 = b.emit_val(
        Op::LoadTypedData(arr, TypedArrayKind::Float64),
        Some(fs_hdr),
    );
    let len0 = b.emit_val(Op::LoadTypedLength(arr), Some(fs_hdr));
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, len0), None);
    b.terminate(Terminator::Branch {
        cond,
        then_target: body,
        then_args: Vec::new(),
        else_target: exit,
        else_args: Vec::new(),
    });

    b.switch_to_block(body);
    let d1 = b.emit_val(
        Op::LoadTypedData(arr, TypedArrayKind::Float64),
        Some(fs_hdr),
    );
    let len1 = b.emit_val(Op::LoadTypedLength(arr), Some(fs_hdr));
    b.emit_void(Op::GuardBounds(i, len1), Some(fs_hdr));
    let cur = b.emit_val(Op::LoadTypedRaw(d1, i, TypedArrayKind::Float64), None);
    let updated = b.emit_val(Op::AddF64(cur, one_f), None);
    b.emit_void(
        Op::StoreTypedRaw(d1, i, updated, TypedArrayKind::Float64),
        None,
    );
    // Redundant reload immediately after Float64 store must be forwarded.
    let reloaded = b.emit_val(Op::LoadTypedRaw(d1, i, TypedArrayKind::Float64), None);
    let next_sum = b.emit_val(Op::AddF64(sum, reloaded), None);
    let next_i = b.emit_val(Op::AddI32(i, one_i, OnOverflow::Deopt), Some(fs_hdr));
    jump(&mut b, header, vec![next_i, next_sum]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxFloat64(sum), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let entry = func.entry;

    let _stats = run_default_pipeline_checked(&mut func).expect("pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    // Both LoadTypedData and LoadTypedLength hoisted completely out of header/body into entry.
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::LoadTypedData(_, _))),
        1
    );
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::LoadTypedLength(_))),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadTypedData(_, _))),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadTypedLength(_))),
        1
    );
    // Bounds check and loop-counter overflow check completely eliminated.
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        0
    );
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        0
    );
    // Second LoadTypedRaw forwarded from StoreTypedRaw -> only 1 LoadTypedRaw remains in the
    // scalar tail body (and 4x unrolled main body adds 4 copies = 5 total across both bodies).
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::LoadTypedRaw(_, _, _))),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadTypedRaw(_, _, _))),
        5
    );
}

#[test]
fn escape_does_not_forward_lossy_narrow_typed_store() {
    // Narrow typed array (Uint8) must NOT forward un-truncated i32 across StoreTypedRaw.
    let mut b2 = FuncBuilder::new();
    let p_ta = b2.emit_val(Op::Param(0), None);
    let p_val = b2.emit_val(Op::Param(1), None);
    let fs2 = b2.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_ta), FsValue::Value(p_val)],
        ..empty_fs(0, 0)
    });
    let uval = b2.emit_val(Op::UnboxInt32(p_val), None);
    let ptr = b2.emit_val(Op::LoadTypedData(p_ta, TypedArrayKind::Uint8), Some(fs2));
    let idx0 = b2.emit_val(Op::Const(ConstVal::Int32(0)), None);
    b2.emit_void(
        Op::StoreTypedRaw(ptr, idx0, uval, TypedArrayKind::Uint8),
        None,
    );
    let read_back = b2.emit_val(Op::LoadTypedRaw(ptr, idx0, TypedArrayKind::Uint8), None);
    let boxed = b2.emit_val(Op::BoxInt32(read_back), None);
    b2.terminate(Terminator::Return(boxed));
    let mut f2 = b2.finish();
    let _ = escape_and_forward(&mut f2);
    assert_eq!(verify(&f2), Ok(()));
    assert_eq!(
        count_ops(&f2, |op| matches!(
            op,
            Op::LoadTypedRaw(_, _, TypedArrayKind::Uint8)
        )),
        1
    );
}

#[test]
fn trivial_param_and_nested_float_acc_unbox() {
    // Nested loop where outer `arr` is threaded as a trivial block param through both headers,
    // and `sum` starts as BoxInt32(0) and is updated in the inner loop as BoxFloat64(sum + v).
    let mut b = FuncBuilder::new();
    let arr0 = b.emit_val(Op::Param(0), None);
    let zero_i = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one_i = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let five_i = b.emit_val(Op::Const(ConstVal::Int32(5)), None);
    let zero_box = b.emit_val(Op::BoxInt32(zero_i), None);
    let outer_hdr = b.create_block();
    let inner_hdr = b.create_block();
    let inner_body = b.create_block();
    let outer_latch = b.create_block();
    let exit = b.create_block();

    let r = b.add_block_param(outer_hdr, Repr::Int32, TypeSet::INT32);
    let arr_o = b.add_block_param(outer_hdr, Repr::Tagged, TypeSet::ANY_JS);
    let sum_o = b.add_block_param(outer_hdr, Repr::Tagged, TypeSet::ANY_JS);

    let i = b.add_block_param(inner_hdr, Repr::Int32, TypeSet::INT32);
    let arr_i = b.add_block_param(inner_hdr, Repr::Tagged, TypeSet::ANY_JS);
    let sum_i = b.add_block_param(inner_hdr, Repr::Tagged, TypeSet::ANY_JS);

    jump(&mut b, outer_hdr, vec![zero_i, arr0, zero_box]);

    b.switch_to_block(outer_hdr);
    let cond_r = b.emit_val(Op::CmpI32(IntCmp::Lt, r, five_i), None);
    b.terminate(Terminator::Branch {
        cond: cond_r,
        then_target: inner_hdr,
        then_args: vec![zero_i, arr_o, sum_o],
        else_target: exit,
        else_args: Vec::new(),
    });

    b.switch_to_block(inner_hdr);
    let fs_i = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(arr_i)],
        registers: vec![FsValue::Value(i), FsValue::Value(sum_i)],
        ..empty_fs(0, 20)
    });
    let len = b.emit_val(Op::LoadTypedLength(arr_i), Some(fs_i));
    let cond_i = b.emit_val(Op::CmpI32(IntCmp::Lt, i, len), None);
    b.terminate(Terminator::Branch {
        cond: cond_i,
        then_target: inner_body,
        then_args: Vec::new(),
        else_target: outer_latch,
        else_args: Vec::new(),
    });

    b.switch_to_block(inner_body);
    let data = b.emit_val(
        Op::LoadTypedData(arr_i, TypedArrayKind::Float64),
        Some(fs_i),
    );
    let len2 = b.emit_val(Op::LoadTypedLength(arr_i), Some(fs_i));
    b.emit_void(Op::GuardBounds(i, len2), Some(fs_i));
    let elem = b.emit_val(Op::LoadTypedRaw(data, i, TypedArrayKind::Float64), None);
    b.emit_void(Op::GuardNumber(sum_i), Some(fs_i));
    let sum_f = b.emit_val(Op::UnboxFloat64(sum_i), None);
    let next_sum_f = b.emit_val(Op::AddF64(sum_f, elem), None);
    let next_sum_box = b.emit_val(Op::BoxFloat64(next_sum_f), None);
    let next_i = b.emit_val(Op::AddI32(i, one_i, OnOverflow::Deopt), Some(fs_i));
    jump(&mut b, inner_hdr, vec![next_i, arr_i, next_sum_box]);

    b.switch_to_block(outer_latch);
    let next_r = b.emit_val(Op::AddI32(r, one_i, OnOverflow::Wrap), None);
    jump(&mut b, outer_hdr, vec![next_r, arr_o, sum_i]);

    b.switch_to_block(exit);
    b.terminate(Terminator::Return(sum_o));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let _stats =
        run_default_pipeline_checked(&mut func).expect("nested loop pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));

    // Trivial `arr_o`/`arr_i` params eliminated -> LoadTypedData/LoadTypedLength hoisted to entry!
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadTypedData(_, _))),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadTypedLength(_))),
        1
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        0
    );
    // Nested `sum_o`/`sum_i` unboxed to Float64 -> zero GuardNumber/UnboxFloat64 inside loop!
    assert_eq!(count_ops(&func, |op| matches!(op, Op::GuardNumber(_))), 0);
    assert_eq!(count_ops(&func, |op| matches!(op, Op::UnboxFloat64(_))), 0);
}

#[test]
fn osr_entry_load_frame_reg_unboxes_int32_and_float64_loop_params() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let (hdr, body, exit) = (b.create_block(), b.create_block(), b.create_block());

    let r_arr = b.emit_val(Op::LoadFrameReg(crate::Reg::new(0)), None);
    let r_i = b.emit_val(Op::LoadFrameReg(crate::Reg::new(1)), None);
    let r_sum = b.emit_val(Op::LoadFrameReg(crate::Reg::new(2)), None);
    b.set_osr_entry(hdr, 24);
    jump(&mut b, hdr, vec![r_arr, r_i, r_sum]);

    let p_arr = b.add_block_param(hdr, Repr::Tagged, TypeSet::ANY_JS);
    let p_i = b.add_block_param(hdr, Repr::Tagged, TypeSet::ANY_JS);
    let p_sum = b.add_block_param(hdr, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(hdr);
    let fs_hdr = b.create_frame_state(FrameState {
        registers: vec![
            FsValue::Value(p_arr),
            FsValue::Value(p_i),
            FsValue::Value(p_sum),
        ],
        ..empty_fs(0, 24)
    });
    b.emit_void(Op::GuardInt32(p_i), Some(fs_hdr));
    let i_u = b.emit_val(Op::UnboxInt32(p_i), None);
    let len = b.emit_val(Op::LoadTypedLength(p_arr), Some(fs_hdr));
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i_u, len), None);
    branch(&mut b, cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let data = b.emit_val(
        Op::LoadTypedData(p_arr, TypedArrayKind::Float64),
        Some(fs_hdr),
    );
    b.emit_void(Op::GuardBounds(i_u, len), Some(fs_hdr));
    let elem = b.emit_val(Op::LoadTypedRaw(data, i_u, TypedArrayKind::Float64), None);
    b.emit_void(Op::GuardNumber(p_sum), Some(fs_hdr));
    let sum_f = b.emit_val(Op::UnboxFloat64(p_sum), None);
    let next_sum = b.emit_val(Op::AddF64(sum_f, elem), None);
    let next_sum_box = b.emit_val(Op::BoxFloat64(next_sum), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let next_i = b.emit_val(Op::AddI32(i_u, one, OnOverflow::Deopt), Some(fs_hdr));
    let next_i_box = b.emit_val(Op::BoxInt32(next_i), None);
    jump(&mut b, hdr, vec![p_arr, next_i_box, next_sum_box]);

    b.switch_to_block(exit);
    b.terminate(Terminator::Return(p_sum));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("osr unbox pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));

    // Loop header params `p_i` and `p_sum` are unboxed to Int32 and Float64; guards moved to entry.
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::GuardInt32(_))),
        1
    );
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::GuardNumber(_))),
        1
    );
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(op, Op::LoadTypedData(_, _))),
        1
    );
    assert_eq!(
        count_ops_in(&func, hdr, |op| matches!(op, Op::GuardInt32(_))),
        0
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::GuardNumber(_))),
        0
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::BoxInt32(_))),
        0
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::BoxFloat64(_))),
        0
    );
}

#[test]
fn non_object_write_barriers_and_heap_const_guards_eliminated() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    b.switch_to_block(entry);
    let obj = b.emit_val(Op::Param(0), None);
    let dyn_val = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        function: FunctionRef::new(0),
        bytecode_offset: 0,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers: vec![FsValue::Value(obj), FsValue::Value(dyn_val)],
        context: FsValue::Undefined,
        after_call: None,
    });
    let forty_two = b.emit_val(
        Op::Const(ConstVal::Raw(boa_jit_abi::RawValue::from_i32(42))),
        None,
    );
    b.emit_void(
        Op::StoreField(obj, FieldKind::Fixed, 32, forty_two, true),
        None,
    );
    b.emit_void(
        Op::StoreField(obj, FieldKind::Fixed, 40, dyn_val, true),
        None,
    );
    let fn_const = b.emit_val(Op::Const(ConstVal::Heap(HeapRef::new(3))), None);
    b.emit_void(Op::GuardObject(fn_const), Some(fs));
    b.emit_void(Op::GuardNotRc(fn_const), Some(fs));
    b.emit_void(Op::GuardFunction(fn_const, HeapRef::new(3)), Some(fs));
    b.terminate(Terminator::Return(fn_const));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("O5 pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));

    let mut wb_true = 0usize;
    let mut wb_false = 0usize;
    for &iid in &func.blocks[entry].insts {
        if let Op::StoreField(_, FieldKind::Fixed, _, _, wb) = func.insts[iid].op {
            if wb {
                wb_true += 1;
            } else {
                wb_false += 1;
            }
        }
    }
    assert_eq!(wb_false, 1, "scalar Int32 store must drop write barrier");
    assert_eq!(wb_true, 1, "unknown Tagged store must retain write barrier");
    assert_eq!(
        count_ops_in(&func, entry, |op| matches!(
            op,
            Op::GuardObject(_) | Op::GuardNotRc(_) | Op::GuardFunction(_, _)
        )),
        0,
        "heap constant guards must fold away"
    );
}

#[test]
fn o8_nested_sra_and_loop_phi_sra_eliminate_allocs_with_exact_virtual_objects() {
    // Part 1: 2-level nested SRA (`outer = { inner }`, `inner = { x }`) eliminates both
    // allocations and nests `FsValue::Materialize(inner_aid)` inside `outer_aid`.
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    b.switch_to_block(entry);
    let p0 = b.emit_val(Op::Param(0), None);
    let fs_init = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p0)],
        ..empty_fs(0, 0)
    });
    let inner = b.emit_val(Op::Allocate(HeapRef::new(1), 5), Some(fs_init));
    b.emit_void(Op::StoreField(inner, FieldKind::Fixed, 32, p0, true), None);
    let outer = b.emit_val(Op::Allocate(HeapRef::new(2), 5), Some(fs_init));
    b.emit_void(
        Op::StoreField(outer, FieldKind::Fixed, 32, inner, true),
        None,
    );
    let fs_mid = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(outer), FsValue::Value(inner)],
        ..empty_fs(0, 8)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs_mid));
    let load_inner = b.emit_val(
        Op::LoadField(outer, FieldKind::Fixed, 32, Repr::Tagged),
        None,
    );
    let load_x = b.emit_val(
        Op::LoadField(load_inner, FieldKind::Fixed, 32, Repr::Tagged),
        None,
    );
    b.terminate(Terminator::Return(load_x));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("nested SRA pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::Allocate(_, _))),
        0,
        "both outer and inner allocations must be scalar-replaced"
    );
    let has_nested_mat = func.allocations.iter_enumerated().any(|(_, o)| {
        o.fields
            .iter()
            .any(|fv| matches!(fv, FsValue::Materialize(_)))
    });
    assert!(
        has_nested_mat,
        "outer VirtualObject must reference inner FsValue::Materialize"
    );

    // Part 2: OSR Loop-Carried Phi SRA (`a = new A(a.x + 1)`) eliminates loop allocations,
    // preserves `existing` for iteration-0 identity, and unboxes the carried Int32 field.
    let mut b2 = FuncBuilder::new();
    let e2 = b2.entry_block();
    let header = b2.create_block();
    let body = b2.create_block();
    let exit = b2.create_block();
    b2.set_osr_entry(header, 16);

    b2.switch_to_block(e2);
    let r_i = b2.emit_val(Op::LoadFrameReg(crate::Reg::new(0)), None);
    let r_a = b2.emit_val(Op::LoadFrameReg(crate::Reg::new(1)), None);
    let n_const = b2.emit_val(Op::Const(ConstVal::Int32(100)), None);
    let one = b2.emit_val(Op::Const(ConstVal::Int32(1)), None);
    jump(&mut b2, header, vec![r_i, r_a]);

    let p_i = b2.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    let p_a = b2.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    let fs_hdr = b2.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p_i), FsValue::Value(p_a)],
        ..empty_fs(0, 16)
    });
    b2.switch_to_block(header);
    b2.emit_void(Op::GuardInt32(p_i), Some(fs_hdr));
    let i_u = b2.emit_val(Op::UnboxInt32(p_i), None);
    let cond = b2.emit_val(Op::CmpI32(IntCmp::Lt, i_u, n_const), None);
    b2.terminate(Terminator::Branch {
        cond,
        then_target: body,
        then_args: Vec::new(),
        else_target: exit,
        else_args: Vec::new(),
    });

    b2.switch_to_block(body);
    b2.emit_void(Op::GuardShape(p_a, HeapRef::new(7)), Some(fs_hdr));
    let ax = b2.emit_val(Op::LoadField(p_a, FieldKind::Fixed, 32, Repr::Tagged), None);
    b2.emit_void(Op::GuardInt32(ax), Some(fs_hdr));
    let ax_u = b2.emit_val(Op::UnboxInt32(ax), None);
    let ax_next = b2.emit_val(Op::AddI32(ax_u, one, OnOverflow::Deopt), Some(fs_hdr));
    let ax_box = b2.emit_val(Op::BoxInt32(ax_next), None);
    let a_next = b2.emit_val(Op::Allocate(HeapRef::new(7), 5), Some(fs_hdr));
    b2.emit_void(
        Op::StoreField(a_next, FieldKind::Fixed, 32, ax_box, true),
        None,
    );
    let i_next = b2.emit_val(Op::AddI32(i_u, one, OnOverflow::Deopt), Some(fs_hdr));
    let i_box = b2.emit_val(Op::BoxInt32(i_next), None);
    jump(&mut b2, header, vec![i_box, a_next]);

    b2.switch_to_block(exit);
    b2.terminate(Terminator::Deopt {
        fs: fs_hdr,
        reason: DeoptReason::Unreached,
    });

    let mut func2 = b2.finish();
    assert_eq!(verify(&func2), Ok(()));
    run_default_pipeline_checked(&mut func2).expect("OSR loop phi SRA pipeline must stay valid");
    assert_eq!(verify(&func2), Ok(()));
    assert_eq!(
        count_ops(&func2, |op| matches!(op, Op::Allocate(_, _))),
        0,
        "loop-carried allocation must be completely eliminated"
    );
    assert!(
        func2
            .allocations
            .iter_enumerated()
            .any(|(_, o)| o.existing.is_some()),
        "external OSR entry object must be preserved via VirtualObject::existing"
    );
    let int32_params = func2.blocks[header]
        .params
        .iter()
        .filter(|&&v| func2.values[v].repr == Repr::Int32)
        .count();
    assert!(
        int32_params >= 2,
        "both loop counter and scalar-replaced field must unbox to Repr::Int32 (got {int32_params})"
    );
}

#[test]
fn o8_cross_block_gvn_known_shape_and_dom_forwarding() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let then_bb = b.create_block();
    let else_bb = b.create_block();
    let merge_bb = b.create_block();

    b.switch_to_block(entry);
    let obj = b.emit_val(Op::Param(0), None);
    let flag = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(obj), FsValue::Value(flag)],
        ..empty_fs(0, 0)
    });
    let s1 = HeapRef::new(5);
    b.emit_void(Op::GuardShape(obj, s1), Some(fs));
    let x0 = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 32, Repr::Tagged), None);
    let cond = b.emit_val(Op::TestShape(flag, HeapRef::new(9)), None);
    b.terminate(Terminator::Branch {
        cond,
        then_target: then_bb,
        then_args: Vec::new(),
        else_target: else_bb,
        else_args: Vec::new(),
    });

    b.switch_to_block(then_bb);
    // Redundant GuardShape after dominating TestShape true branch must be eliminated by GVN.
    b.emit_void(Op::GuardShape(flag, HeapRef::new(9)), Some(fs));
    jump(&mut b, merge_bb, Vec::new());

    b.switch_to_block(else_bb);
    jump(&mut b, merge_bb, Vec::new());

    b.switch_to_block(merge_bb);
    // Neither branch wrote memory: GuardShape and LoadField after diamond merge must GVN away.
    b.emit_void(Op::GuardShape(obj, s1), Some(fs));
    let x1 = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 32, Repr::Tagged), None);
    let fresh = b.emit_val(Op::Allocate(HeapRef::new(11), 5), Some(fs));
    b.emit_void(Op::GuardShape(fresh, HeapRef::new(11)), Some(fs));
    b.emit_void(Op::StoreField(fresh, FieldKind::Fixed, 32, x0, true), None);
    b.emit_void(Op::StoreField(fresh, FieldKind::Fixed, 40, x1, true), None);
    b.terminate(Terminator::Return(fresh));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("O8 GVN pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardShape(_, _))),
        1,
        "only the entry GuardShape(obj, s1) should remain"
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadField(_, _, _, _))),
        1,
        "post-merge LoadField must be eliminated by cross-block GVN"
    );
}

#[test]
fn o8_range_descending_loop_and_affine_bounds_elimination() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();

    b.switch_to_block(entry);
    let ta = b.emit_val(Op::Param(0), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(ta)],
        ..empty_fs(0, 0)
    });
    let ptr = b.emit_val(Op::LoadTypedData(ta, TypedArrayKind::Int32), Some(fs));
    let len = b.emit_val(Op::LoadTypedLength(ta), Some(fs));
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let start = b.emit_val(Op::SubI32(len, one, OnOverflow::Deopt), Some(fs));
    jump(&mut b, header, vec![start, zero]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let acc = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Ge, i, zero), None);
    b.terminate(Terminator::Branch {
        cond,
        then_target: body,
        then_args: Vec::new(),
        else_target: exit,
        else_args: Vec::new(),
    });

    b.switch_to_block(body);
    b.emit_void(Op::GuardBounds(i, len), Some(fs));
    let v = b.emit_val(Op::LoadTypedRaw(ptr, i, TypedArrayKind::Int32), None);
    let next_acc = b.emit_val(Op::AddI32(acc, v, OnOverflow::Wrap), None);
    let next_i = b.emit_val(Op::SubI32(i, one, OnOverflow::Deopt), Some(fs));
    jump(&mut b, header, vec![next_i, next_acc]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(acc), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("descending range pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::GuardBounds(_, _))),
        0,
        "descending loop bounds check `i < len` must be eliminated"
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(
            op,
            Op::SubI32(_, _, OnOverflow::Deopt)
        )),
        0,
        "descending loop decrement `i - 1` must downgrade to Wrap"
    );
}

#[test]
fn o15_merge_phi_sra_eliminates_nullable_chained_hitinfo_and_nested_vec3() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let (s_hit, s_miss, s_ret) = (b.create_block(), b.create_block(), b.create_block());
    let (p_hit, p_miss, p_ret) = (b.create_block(), b.create_block(), b.create_block());
    let (merge_bb, check_bb, ret_true, ret_false) = (
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );

    b.switch_to_block(entry);
    let sel = b.emit_val(Op::Param(0), None);
    let dist_arg = b.emit_val(Op::Param(1), None);
    let limit_arg = b.emit_val(Op::Param(2), None);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![
            FsValue::Value(sel),
            FsValue::Value(dist_arg),
            FsValue::Value(limit_arg),
        ],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(sel), Some(fs0));
    let sel_i = b.emit_val(Op::UnboxInt32(sel), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let two = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let null_v = b.emit_val(Op::Const(ConstVal::Null), None);
    let hit_shape = HeapRef::new(11);
    let vec_shape = HeapRef::new(12);

    let is_sphere = b.emit_val(Op::CmpI32(IntCmp::Lt, sel_i, two), None);
    let sphere_branch = b.create_block();
    let plane_branch = b.create_block();
    branch(
        &mut b,
        is_sphere,
        sphere_branch,
        vec![],
        plane_branch,
        vec![],
    );

    b.switch_to_block(sphere_branch);
    let s_ok = b.emit_val(Op::CmpI32(IntCmp::Eq, sel_i, zero), None);
    branch(&mut b, s_ok, s_hit, vec![], s_miss, vec![]);

    b.switch_to_block(s_hit);
    let pt_s = b.emit_val(Op::Allocate(vec_shape, 5), Some(fs0));
    b.emit_void(
        Op::StoreField(pt_s, FieldKind::Fixed, 32, dist_arg, false),
        None,
    );
    let hit_s = b.emit_val(Op::Allocate(hit_shape, 6), Some(fs0));
    b.emit_void(
        Op::StoreField(hit_s, FieldKind::Fixed, 32, dist_arg, false),
        None,
    );
    b.emit_void(
        Op::StoreField(hit_s, FieldKind::Fixed, 40, pt_s, false),
        None,
    );
    jump(&mut b, s_ret, vec![hit_s]);

    b.switch_to_block(s_miss);
    jump(&mut b, s_ret, vec![null_v]);

    let s_res = b.add_block_param(s_ret, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(s_ret);
    jump(&mut b, merge_bb, vec![s_res]);

    b.switch_to_block(plane_branch);
    let p_ok = b.emit_val(Op::CmpI32(IntCmp::Eq, sel_i, two), None);
    branch(&mut b, p_ok, p_hit, vec![], p_miss, vec![]);

    b.switch_to_block(p_hit);
    let pt_p = b.emit_val(Op::Allocate(vec_shape, 5), Some(fs0));
    b.emit_void(
        Op::StoreField(pt_p, FieldKind::Fixed, 32, dist_arg, false),
        None,
    );
    let hit_p = b.emit_val(Op::Allocate(hit_shape, 6), Some(fs0));
    b.emit_void(
        Op::StoreField(hit_p, FieldKind::Fixed, 32, dist_arg, false),
        None,
    );
    b.emit_void(
        Op::StoreField(hit_p, FieldKind::Fixed, 40, pt_p, false),
        None,
    );
    jump(&mut b, p_ret, vec![hit_p]);

    b.switch_to_block(p_miss);
    jump(&mut b, p_ret, vec![null_v]);

    let p_res = b.add_block_param(p_ret, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(p_ret);
    jump(&mut b, merge_bb, vec![p_res]);

    let hit = b.add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(merge_bb);
    let is_null = b.emit_val(Op::CmpTaggedIdentity(hit, null_v), None);
    branch(&mut b, is_null, ret_false, vec![], check_bb, vec![]);

    b.switch_to_block(check_bb);
    let fs_chk = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(hit)],
        ..empty_fs(0, 24)
    });
    b.emit_void(Op::GuardShape(hit, hit_shape), Some(fs_chk));
    let d_val = b.emit_val(Op::LoadField(hit, FieldKind::Fixed, 32, Repr::Tagged), None);
    b.emit_void(Op::GuardInt32(d_val), Some(fs_chk));
    b.emit_void(Op::GuardInt32(limit_arg), Some(fs_chk));
    let d_i = b.emit_val(Op::UnboxInt32(d_val), None);
    let lim_i = b.emit_val(Op::UnboxInt32(limit_arg), None);
    let closer = b.emit_val(Op::CmpI32(IntCmp::Lt, d_i, lim_i), None);
    let _ = one;
    branch(&mut b, closer, ret_true, vec![], ret_false, vec![]);

    b.switch_to_block(ret_true);
    let t_v = b.emit_val(Op::Const(ConstVal::Raw(boa_jit_abi::RawValue::TRUE)), None);
    b.terminate(Terminator::Return(t_v));

    b.switch_to_block(ret_false);
    let f_v = b.emit_val(Op::Const(ConstVal::Raw(boa_jit_abi::RawValue::FALSE)), None);
    b.terminate(Terminator::Return(f_v));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("nullable merge SRA pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::Allocate(_, _))),
        0,
        "all chained nullable HitInfo and nested Vec3 allocations must be scalar-replaced"
    );
    assert!(
        func.allocations
            .iter_enumerated()
            .any(|(_, v)| v.existing.is_some()),
        "nullable virtual object must retain its `existing` null-tag for deopt materialization"
    );
}

#[test]
fn o15_loop_predication_hoists_secondary_iv_affine_bounds_and_overflow() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();

    b.switch_to_block(entry);
    let ta = b.emit_val(Op::Param(0), None);
    let p_n = b.emit_val(Op::Param(1), None);
    let p_row = b.emit_val(Op::Param(2), None);
    let p_idx0 = b.emit_val(Op::Param(3), None);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![
            FsValue::Value(ta),
            FsValue::Value(p_n),
            FsValue::Value(p_row),
            FsValue::Value(p_idx0),
        ],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs0));
    b.emit_void(Op::GuardInt32(p_row), Some(fs0));
    b.emit_void(Op::GuardInt32(p_idx0), Some(fs0));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let row = b.emit_val(Op::UnboxInt32(p_row), None);
    let idx0 = b.emit_val(Op::UnboxInt32(p_idx0), None);
    let ptr = b.emit_val(Op::LoadTypedData(ta, TypedArrayKind::Float64), Some(fs0));
    let len = b.emit_val(Op::LoadTypedLength(ta), Some(fs0));
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let zf = b.emit_val(Op::Const(ConstVal::Float64(0.0f64.to_bits())), None);
    jump(&mut b, header, vec![one, idx0, zf]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let idx = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let acc = b.add_block_param(header, Repr::Float64, TypeSet::DOUBLE);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Le, i, n), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let fs_body = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(idx), FsValue::Value(acc)],
        ..empty_fs(0, 16)
    });
    let im1 = b.emit_val(Op::SubI32(idx, one, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(im1, len), Some(fs_body));
    let v1 = b.emit_val(Op::LoadTypedRaw(ptr, im1, TypedArrayKind::Float64), None);

    let ip1 = b.emit_val(Op::AddI32(idx, one, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(ip1, len), Some(fs_body));
    let v2 = b.emit_val(Op::LoadTypedRaw(ptr, ip1, TypedArrayKind::Float64), None);

    let imr = b.emit_val(Op::SubI32(idx, row, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(imr, len), Some(fs_body));
    let v3 = b.emit_val(Op::LoadTypedRaw(ptr, imr, TypedArrayKind::Float64), None);

    let ipr = b.emit_val(Op::AddI32(idx, row, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(ipr, len), Some(fs_body));
    let v4 = b.emit_val(Op::LoadTypedRaw(ptr, ipr, TypedArrayKind::Float64), None);

    b.emit_void(Op::GuardBounds(idx, len), Some(fs_body));
    let s1 = b.emit_val(Op::AddF64(v1, v2), None);
    let s2 = b.emit_val(Op::AddF64(v3, v4), None);
    let sum = b.emit_val(Op::AddF64(s1, s2), None);
    b.emit_void(
        Op::StoreTypedRaw(ptr, idx, sum, TypedArrayKind::Float64),
        None,
    );
    let next_acc = b.emit_val(Op::AddF64(acc, sum), None);
    let next_idx = b.emit_val(Op::AddI32(idx, one, OnOverflow::Deopt), Some(fs_body));
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Deopt), Some(fs_body));
    jump(&mut b, header, vec![next_i, next_idx, next_acc]);

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxFloat64(acc), None);
    b.terminate(Terminator::Return(out));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("loop predication pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::GuardBounds(_, _))),
        0,
        "all 5 affine secondary-IV GuardBounds checks must be hoisted out of the loop body"
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt) | Op::SubI32(_, _, OnOverflow::Deopt)
        )),
        0,
        "all 6 affine & IV step overflow checks inside the loop body must downgrade to Wrap"
    );
}

#[test]
fn o19_loop_sra_inner_merge_nullable_and_exit_materialization() {
    // Pattern 1: `let best = null; for (let i = 0; i < n; i++) { if (i & 1) best = new Hit(i); } return best;`
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let header = b.create_block();
    let body = b.create_block();
    let take_bb = b.create_block();
    let latch = b.create_block();
    let exit = b.create_block();

    let hit_shape = HeapRef::new(42);
    b.switch_to_block(entry);
    let p_n = b.emit_val(Op::Param(0), None);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_n)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs0));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let null_v = b.emit_val(Op::Const(ConstVal::Null), None);
    jump(&mut b, header, vec![zero, null_v]);

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let best = b.add_block_param(header, Repr::Tagged, TypeSet::OBJECT | TypeSet::NULL);
    b.switch_to_block(header);
    let fs_hdr = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(best)],
        ..empty_fs(0, 8)
    });
    b.emit_void(Op::GuardProtector(ProtectorId::new(0)), Some(fs_hdr));
    let cont = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let odd = b.emit_val(Op::BitOpI32(BitOp::And, i, one), None);
    let is_odd = b.emit_val(Op::CmpI32(IntCmp::Ne, odd, zero), None);
    branch(&mut b, is_odd, take_bb, vec![], latch, vec![best]);

    b.switch_to_block(take_bb);
    let fs_take = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(best)],
        ..empty_fs(0, 16)
    });
    let h = b.emit_val(Op::Allocate(hit_shape, 5), Some(fs_take));
    let bi = b.emit_val(Op::BoxInt32(i), None);
    b.emit_void(Op::StoreField(h, FieldKind::Fixed, 32, bi, false), None);
    jump(&mut b, latch, vec![h]);

    let next_best = b.add_block_param(latch, Repr::Tagged, TypeSet::OBJECT | TypeSet::NULL);
    b.switch_to_block(latch);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    jump(&mut b, header, vec![next_i, next_best]);

    b.switch_to_block(exit);
    b.terminate(Terminator::Return(best));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("O19 nullable loop exit SRA must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops_in(&func, take_bb, |op| matches!(op, Op::Allocate(_, _))),
        0,
        "loop-body Hit allocation must be eliminated"
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::Allocate(_, _))),
        1,
        "exactly one lazy exit materialization allocation must remain outside the loop"
    );
}

#[test]
fn o23_loop_pred_scaled_affine_iv_bce() {
    // Models `FluidSolver::setBnd`: `for (i = 1; i <= n; i++) x[i * row] = x[1 + i * row];`.
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();

    b.switch_to_block(entry);
    let p_ta = b.emit_val(Op::Param(0), None);
    let p_n = b.emit_val(Op::Param(1), None);
    let p_row = b.emit_val(Op::Param(2), None);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![
            FsValue::Value(p_ta),
            FsValue::Value(p_n),
            FsValue::Value(p_row),
        ],
        ..empty_fs(0, 0)
    });
    let ptr = b.emit_val(Op::LoadTypedData(p_ta, TypedArrayKind::Float64), Some(fs0));
    let len = b.emit_val(Op::LoadTypedLength(p_ta), Some(fs0));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let row = b.emit_val(Op::UnboxInt32(p_row), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    jump(&mut b, header, vec![one]);

    let iv = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Le, iv, n), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let fs_body = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(iv)],
        ..empty_fs(0, 12)
    });
    let prod = b.emit_val(Op::MulI32(iv, row, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(prod, len), Some(fs_body));
    let idx1 = b.emit_val(Op::AddI32(prod, one, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(idx1, len), Some(fs_body));
    let val = b.emit_val(Op::LoadTypedRaw(ptr, idx1, TypedArrayKind::Float64), None);
    b.emit_void(
        Op::StoreTypedRaw(ptr, prod, val, TypedArrayKind::Float64),
        None,
    );
    let next_iv = b.emit_val(Op::AddI32(iv, one, OnOverflow::Deopt), Some(fs_body));
    jump(&mut b, header, vec![next_iv]);

    b.switch_to_block(exit);
    let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
    b.terminate(Terminator::Return(undef));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("O23 scaled affine BCE must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(op, Op::GuardBounds(_, _))),
        0,
        "scaled `i * row` and `1 + i * row` GuardBounds must be hoisted out of loop body"
    );
    assert_eq!(
        count_ops_in(&func, body, |op| matches!(
            op,
            Op::MulI32(_, _, OnOverflow::Deopt) | Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        0,
        "scaled `MulI32` and `AddI32` overflow checks inside body must downgrade to NoOverflow"
    );
}

#[test]
fn o23_range_float_clamp_trunc_to_i32() {
    // Models `FluidSolver::advect` clamp:
    // `if (x < 0.5) x = 0.5; else if (x > 48.5) x = 48.5; if (|x| < 2^63) { i0 = x | 0; i1 = i0 + 1; }`
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let check_hi = b.create_block();
    let merge = b.create_block();
    let safe_bb = b.create_block();
    let bail_bb = b.create_block();

    b.switch_to_block(entry);
    let p_x = b.emit_val(Op::Param(0), None);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_x)],
        ..empty_fs(0, 0)
    });
    let x0 = b.emit_val(Op::UnboxFloat64(p_x), None);
    let lo_c = b.emit_val(Op::Const(ConstVal::Float64(0.5_f64.to_bits())), None);
    let hi_c = b.emit_val(Op::Const(ConstVal::Float64(48.5_f64.to_bits())), None);
    let lt_lo = b.emit_val(Op::CmpF64(FloatCmp::Lt, x0, lo_c), None);
    branch(&mut b, lt_lo, merge, vec![lo_c], check_hi, vec![]);

    b.switch_to_block(check_hi);
    let gt_hi = b.emit_val(Op::CmpF64(FloatCmp::Gt, x0, hi_c), None);
    branch(&mut b, gt_hi, merge, vec![hi_c], merge, vec![x0]);

    let x_clamped = b.add_block_param(merge, Repr::Float64, TypeSet::DOUBLE);
    b.switch_to_block(merge);
    let abs_x = b.emit_val(Op::Intrinsic(IntrinsicOp::MathAbsF64(x_clamped)), None);
    let lim = b.emit_val(
        Op::Const(ConstVal::Float64(9_223_372_036_854_775_808.0_f64.to_bits())),
        None,
    );
    let ok = b.emit_val(Op::CmpF64(FloatCmp::Lt, abs_x, lim), None);
    branch(&mut b, ok, safe_bb, vec![], bail_bb, vec![]);

    b.switch_to_block(safe_bb);
    let i0 = b.emit_val(Op::TruncateToInt32(x_clamped), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let i1 = b.emit_val(Op::AddI32(i0, one, OnOverflow::Deopt), Some(fs0));
    let cap50 = b.emit_val(Op::Const(ConstVal::Int32(50)), None);
    b.emit_void(Op::GuardBounds(i1, cap50), Some(fs0));
    let res = b.emit_val(Op::BoxInt32(i1), None);
    b.terminate(Terminator::Return(res));

    b.switch_to_block(bail_bb);
    b.terminate(Terminator::Deopt {
        fs: fs0,
        reason: DeoptReason::Overflow,
    });

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("O23 float clamp range must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops_in(&func, safe_bb, |op| matches!(op, Op::GuardBounds(_, _))),
        0,
        "clamped `[0.5, 48.5]` -> `i1 in [1, 49] < 50` must eliminate GuardBounds"
    );
    assert_eq!(
        count_ops_in(&func, safe_bb, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        0,
        "clamped `i0 + 1` must downgrade to NoOverflow"
    );
}

#[test]
fn o23_loop_unroll_4x_and_stencil_forward() {
    // Models Gauss-Seidel stencil `x[idx] = x[idx - 1] + 1.0`: after 4x unrolling, iterations
    // 1..3 must forward `x[(idx+k)-1]` directly from the previous iteration's `StoreTypedRaw`,
    // leaving only 1 `LoadTypedRaw` in the 4x unrolled body instead of 4.
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();

    b.switch_to_block(entry);
    let p_ta = b.emit_val(Op::Param(0), None);
    let p_n = b.emit_val(Op::Param(1), None);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(p_ta), FsValue::Value(p_n)],
        ..empty_fs(0, 0)
    });
    let ptr = b.emit_val(Op::LoadTypedData(p_ta, TypedArrayKind::Float64), Some(fs0));
    let len = b.emit_val(Op::LoadTypedLength(p_ta), Some(fs0));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let one_f = b.emit_val(Op::Const(ConstVal::Float64(1.0_f64.to_bits())), None);
    jump(&mut b, header, vec![one]);

    let idx = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Lt, idx, n), None);
    branch(&mut b, cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let fs_body = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(idx)],
        ..empty_fs(0, 12)
    });
    let im1 = b.emit_val(Op::SubI32(idx, one, OnOverflow::Deopt), Some(fs_body));
    b.emit_void(Op::GuardBounds(im1, len), Some(fs_body));
    b.emit_void(Op::GuardBounds(idx, len), Some(fs_body));
    let prev = b.emit_val(Op::LoadTypedRaw(ptr, im1, TypedArrayKind::Float64), None);
    let next_v = b.emit_val(Op::AddF64(prev, one_f), None);
    b.emit_void(
        Op::StoreTypedRaw(ptr, idx, next_v, TypedArrayKind::Float64),
        None,
    );
    let next_idx = b.emit_val(Op::AddI32(idx, one, OnOverflow::Deopt), Some(fs_body));
    jump(&mut b, header, vec![next_idx]);

    b.switch_to_block(exit);
    let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
    b.terminate(Terminator::Return(undef));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("O23 4x unroll stencil must stay valid");
    assert_eq!(verify(&func), Ok(()));
    // Scalar tail has 1 Load + 1 Store; 4x unrolled body has 4 Stores and ONLY 1 Load (3 forwarded!).
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::StoreTypedRaw(_, _, _, _))),
        5,
        "4x unrolled body (4 stores) + scalar tail (1 store) = 5 stores"
    );
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::LoadTypedRaw(_, _, _))),
        2,
        "3 of 4 stencil loads inside the 4x unrolled body must be register-forwarded"
    );
}

#[test]
fn o27_sra_eliminates_alloc_across_diamond_field_mutation() {
    // `let o = { x: a, y: b }; if (cond) { o.x = c; } return o.x + o.y;`
    let mut b = FuncBuilder::new();
    let cond_raw = b.emit_val(Op::Param(0), None);
    let a = b.emit_val(Op::Param(1), None);
    let b_val = b.emit_val(Op::Param(2), None);
    let c = b.emit_val(Op::Param(3), None);
    let fs0 = b.create_frame_state(empty_fs(0, 0));
    let cond = b.emit_val(Op::ToBool(cond_raw), Some(fs0));
    let obj = b.emit_val(Op::Allocate(HeapRef::new(0), 6), Some(fs0));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 32, a, false), None);
    b.emit_void(
        Op::StoreField(obj, FieldKind::Fixed, 40, b_val, false),
        None,
    );

    let then_bb = b.create_block();
    let else_bb = b.create_block();
    let merge_bb = b.create_block();
    branch(&mut b, cond, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 32, c, false), None);
    jump(&mut b, merge_bb, vec![]);

    b.switch_to_block(else_bb);
    jump(&mut b, merge_bb, vec![]);

    b.switch_to_block(merge_bb);
    let fs_merge = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(obj)],
        ..empty_fs(0, 42)
    });
    b.emit_void(Op::GuardShape(obj, HeapRef::new(0)), Some(fs_merge));
    let x = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 32, Repr::Tagged), None);
    let y = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 40, Repr::Tagged), None);
    let xi = b.emit_val(Op::UnboxInt32(x), None);
    let yi = b.emit_val(Op::UnboxInt32(y), None);
    let sum = b.emit_val(Op::AddI32(xi, yi, OnOverflow::Deopt), Some(fs_merge));
    let boxed = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(boxed));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let stats = escape_and_forward(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert!(stats.eliminated > 0, "expected SRA to eliminate allocation");
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::Allocate(_, _))),
        0,
        "diamond field mutation must not block scalar replacement"
    );
    // Only the mutated field `x` needs a phi at `merge_bb`; untouched field `y` forwards directly.
    assert_eq!(
        func.blocks[merge_bb].params.len(),
        1,
        "expected exactly 1 field phi on merge_bb for mutated field x"
    );
    // VirtualObject in `fs_merge` must reference the new phi for `x` and `b_val` for `y`.
    assert_eq!(func.allocations.len(), 1);
    let vobj = &func.allocations[crate::index::AllocId::new(0)];
    assert_eq!(vobj.field_offsets, vec![32, 40]);
    assert_eq!(
        vobj.fields,
        vec![
            FsValue::Value(func.blocks[merge_bb].params[0]),
            FsValue::Value(b_val)
        ]
    );
}

#[test]
fn o27_sra_handles_conditional_uninitialized_field_and_chained_diamonds() {
    // `let o = { x: a }; if (c1) { o.y = b; } if (c2) { o.x = c; } return o.y;`
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let fs0 = b.create_frame_state(empty_fs(0, 0));
    let c1 = b.emit_val(Op::ToBool(p0), Some(fs0));
    let c2 = b.emit_val(Op::ToBool(p1), Some(fs0));
    let a = b.emit_val(Op::Param(2), None);
    let b_val = b.emit_val(Op::Param(3), None);
    let c_val = b.emit_val(Op::Param(4), None);

    let obj = b.emit_val(Op::Allocate(HeapRef::new(0), 6), Some(fs0));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 32, a, false), None);

    let t1 = b.create_block();
    let m1 = b.create_block();
    let t2 = b.create_block();
    let m2 = b.create_block();
    branch(&mut b, c1, t1, vec![], m1, vec![]);

    b.switch_to_block(t1);
    b.emit_void(
        Op::StoreField(obj, FieldKind::Fixed, 40, b_val, false),
        None,
    );
    jump(&mut b, m1, vec![]);

    b.switch_to_block(m1);
    branch(&mut b, c2, t2, vec![], m2, vec![]);

    b.switch_to_block(t2);
    b.emit_void(
        Op::StoreField(obj, FieldKind::Fixed, 32, c_val, false),
        None,
    );
    jump(&mut b, m2, vec![]);

    b.switch_to_block(m2);
    let fs_deopt = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(obj)],
        ..empty_fs(0, 77)
    });
    let y = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 40, Repr::Tagged), None);
    let x = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 32, Repr::Tagged), None);
    let _ = b.emit_val(Op::CmpTaggedIdentity(x, y), None);
    b.terminate(Terminator::Deopt {
        fs: fs_deopt,
        reason: DeoptReason::GuardFail,
    });

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let _ = escape_and_forward(&mut func);
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::Allocate(_, _))),
        0,
        "chained diamonds with conditionally-initialized field must scalar-replace cleanly"
    );
    assert_eq!(func.blocks[m1].params.len(), 1);
    assert_eq!(func.blocks[m2].params.len(), 1);
}

#[test]
fn gvn_folds_nested_test_shape_and_prunes_dead_poly_arm() {
    // Outer `TestShape(obj, S1)` then-branch tests `TestShape(obj, S2)` (must fold to false) and
    // `TestShape(obj, S1)` (must fold to true), eliminating the dead `S2` branch completely.
    let mut b = FuncBuilder::new();
    let obj = b.emit_val(Op::Param(0), None);
    let s1 = HeapRef::new(1);
    let s2 = HeapRef::new(2);
    let fs0 = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(obj)],
        ..empty_fs(0, 0)
    });

    let c_s1 = b.emit_val(Op::TestShape(obj, s1), None);
    let then_s1 = b.create_block();
    let else_s1 = b.create_block();
    branch(&mut b, c_s1, then_s1, vec![], else_s1, vec![]);

    b.switch_to_block(then_s1);
    let inner_s2 = b.emit_val(Op::TestShape(obj, s2), None);
    let dead_s2 = b.create_block();
    let check_s1 = b.create_block();
    branch(&mut b, inner_s2, dead_s2, vec![], check_s1, vec![]);

    b.switch_to_block(dead_s2);
    let bad = b.emit_val(Op::Const(ConstVal::Int32(999)), None);
    let bad_box = b.emit_val(Op::BoxInt32(bad), None);
    b.terminate(Terminator::Return(bad_box));

    b.switch_to_block(check_s1);
    let inner_s1 = b.emit_val(Op::TestShape(obj, s1), None);
    let ok_bb = b.create_block();
    let dead_deopt = b.create_block();
    branch(&mut b, inner_s1, ok_bb, vec![], dead_deopt, vec![]);

    b.switch_to_block(ok_bb);
    let one = b.emit_val(Op::Const(ConstVal::Int32(42)), None);
    let one_box = b.emit_val(Op::BoxInt32(one), None);
    b.terminate(Terminator::Return(one_box));

    b.switch_to_block(dead_deopt);
    b.terminate(Terminator::Deopt {
        fs: fs0,
        reason: DeoptReason::ShapeMismatch,
    });

    // In `else_s1`, `S1` is disproven: a repeated `TestShape(obj, S1)` must also fold to false.
    b.switch_to_block(else_s1);
    let repeat_s1 = b.emit_val(Op::TestShape(obj, s1), None);
    let dead_rep = b.create_block();
    let else_ok = b.create_block();
    branch(&mut b, repeat_s1, dead_rep, vec![], else_ok, vec![]);

    b.switch_to_block(dead_rep);
    let bad2 = b.emit_val(Op::Const(ConstVal::Int32(777)), None);
    let bad2_box = b.emit_val(Op::BoxInt32(bad2), None);
    b.terminate(Terminator::Return(bad2_box));

    b.switch_to_block(else_ok);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let zero_box = b.emit_val(Op::BoxInt32(zero), None);
    b.terminate(Terminator::Return(zero_box));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(count_ops(&func, |op| matches!(op, Op::TestShape(_, _))), 4);

    let stats = run_default_pipeline_checked(&mut func).expect("pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(stats.gvn.simplified, 3);
    assert_eq!(
        count_ops(&func, |op| matches!(op, Op::TestShape(_, _))),
        1,
        "all 3 dominated/disproven TestShape checks must fold away"
    );
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::Const(ConstVal::Int32(999 | 777))
        )),
        0,
        "dead polymorphic arms must be pruned by const_fold + dce"
    );
}

#[test]
fn o31_typeof_fusion_dce_eliminates_unused_runtime_typeof_and_lowers() {
    use crate::ir::{JsTypeTag, ObjKindTest};
    use crate::lower::{LowerOptions, lower_to_clif_text};
    use boa_jit_abi::RuntimeFn;

    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    // Unused `CallRuntime(RuntimeFn::TypeOf)` left behind after `typeof x === "string"` fusion.
    let _dead_typeof = b.emit_val(Op::CallRuntime(RuntimeFn::TypeOf, vec![p0]), None);
    let is_str = b.emit_val(
        Op::Intrinsic(IntrinsicOp::TestTypeTag(p0, JsTypeTag::String)),
        None,
    );
    let is_num = b.emit_val(
        Op::Intrinsic(IntrinsicOp::TestTypeTag(p0, JsTypeTag::Number)),
        None,
    );
    let obj_kind = b.emit_val(
        Op::Intrinsic(IntrinsicOp::TestObjKind(p0, ObjKindTest::TypeOfObject)),
        None,
    );
    let arr_kind = b.emit_val(
        Op::Intrinsic(IntrinsicOp::TestObjKind(p0, ObjKindTest::IsArray)),
        None,
    );
    let bb_str = b.create_block();
    let bb_other = b.create_block();
    let bb_num = b.create_block();
    let bb_obj = b.create_block();
    branch(&mut b, is_str, bb_str, vec![], bb_other, vec![]);

    b.switch_to_block(bb_str);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let one_box = b.emit_val(Op::BoxInt32(one), None);
    b.terminate(Terminator::Return(one_box));

    b.switch_to_block(bb_other);
    branch(&mut b, is_num, bb_num, vec![], bb_obj, vec![]);

    b.switch_to_block(bb_num);
    let two = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let two_box = b.emit_val(Op::BoxInt32(two), None);
    b.terminate(Terminator::Return(two_box));

    b.switch_to_block(bb_obj);
    let sum = b.emit_val(Op::AddI32(obj_kind, arr_kind, OnOverflow::Wrap), None);
    let sum_box = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(sum_box));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::CallRuntime(RuntimeFn::TypeOf, _)
        )),
        1
    );

    run_default_pipeline_checked(&mut func).expect("pipeline must stay valid");
    assert_eq!(verify(&func), Ok(()));
    assert_eq!(
        count_ops(&func, |op| matches!(
            op,
            Op::CallRuntime(RuntimeFn::TypeOf, _)
        )),
        0,
        "unused CallRuntime(TypeOf) must be eliminated by DCE after typeof fusion"
    );

    let clif = lower_to_clif_text(
        &func,
        &LowerOptions {
            verify_clif: true,
            ..LowerOptions::default()
        },
    )
    .expect("TestTypeTag and TestObjKind must lower to valid verified CLIF");
    assert!(!clif.is_empty());
}

#[test]
fn string_eq_short_latin1_lowers_all_lengths_to_verified_clif() {
    use crate::lower::{LowerOptions, lower_to_clif_text};

    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let mut acc = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    for (len, packed) in [
        (0u8, 0u64),
        (1, u64::from(b'e')),
        (2, u64::from(u16::from_le_bytes(*b"ok"))),
        (
            3,
            u64::from(u16::from_le_bytes(*b"di")) | (u64::from(b'v') << 16),
        ),
        (4, u64::from(u32::from_le_bytes(*b"LINK"))),
        (
            5,
            u64::from(u32::from_le_bytes(*b"chil")) | (u64::from(b'd') << 32),
        ),
        (
            6,
            u64::from(u32::from_le_bytes(*b"stri")) | (u64::from(u16::from_le_bytes(*b"ng")) << 32),
        ),
        (
            7,
            u64::from(u32::from_le_bytes(*b"bool"))
                | (u64::from(u16::from_le_bytes(*b"ea")) << 32)
                | (u64::from(b'n') << 48),
        ),
        (8, u64::from_le_bytes(*b"function")),
    ] {
        let code = b.emit_val(
            Op::Intrinsic(IntrinsicOp::StringEqShortLatin1(p0, len, packed)),
            None,
        );
        acc = b.emit_val(Op::AddI32(acc, code, OnOverflow::Wrap), None);
    }
    let boxed = b.emit_val(Op::BoxInt32(acc), None);
    b.terminate(Terminator::Return(boxed));
    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    run_default_pipeline_checked(&mut func).expect("pipeline must stay valid");
    let clif = lower_to_clif_text(
        &func,
        &LowerOptions {
            verify_clif: true,
            ..LowerOptions::default()
        },
    )
    .expect("StringEqShortLatin1 must lower to valid verified CLIF for lengths 0..=8");
    assert!(!clif.is_empty());
}

#[test]
fn osr_hoisted_guard_uses_explicit_osr_entry_fs_instead_of_clobbering_extra_slots() {
    use crate::index::Reg;
    use crate::pass::repr::propagate_types_and_simplify_boxes;

    // Mimic an OSR function with 2 base register slots (r0, acc) and 2 extra virtual-iterator
    // slots (r2, r3). OSR entry loads r0..r1 from frame regs 0..1, then loads `this` (reg 2) and
    // `env` (reg 3), and `neg_slot` (reg 4) into virtual slot 3.
    let mut b = FuncBuilder::new();
    let r0 = b.emit_val(Op::LoadFrameReg(Reg::new(0)), None);
    let r1 = b.emit_val(Op::LoadFrameReg(Reg::new(1)), None);
    let this_v = b.emit_val(Op::LoadFrameReg(Reg::new(2)), None);
    let env_v = b.emit_val(Op::LoadFrameReg(Reg::new(3)), None);
    let neg_iter_slot = b.emit_val(Op::LoadFrameReg(Reg::new(4)), None);
    let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
    let entry_fs = b.create_frame_state(FrameState {
        registers: vec![
            FsValue::Value(r0),
            FsValue::Value(r1),
            FsValue::OptimizedOut,
            FsValue::Value(neg_iter_slot),
        ],
        this: FsValue::Value(this_v),
        context: FsValue::Value(env_v),
        ..empty_fs(0, 42)
    });
    b.set_osr_entry_fs(entry_fs);

    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();
    let p_r0 = b.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    let p_r1 = b.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    let p_iter_v = b.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    let p_iter_idx = b.add_block_param(header, Repr::Tagged, TypeSet::ANY_JS);
    b.set_osr_entry(header, 42);
    jump(&mut b, header, vec![r0, r1, undef, neg_iter_slot]);

    b.switch_to_block(header);
    let fs_hdr = b.create_frame_state(FrameState {
        registers: vec![
            FsValue::Value(p_r0),
            FsValue::Value(p_r1),
            FsValue::Value(p_iter_v),
            FsValue::Value(p_iter_idx),
        ],
        this: FsValue::Value(this_v),
        context: FsValue::Value(env_v),
        ..empty_fs(0, 42)
    });
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let lim = b.emit_val(Op::Const(ConstVal::Int32(10)), None);
    b.emit_void(Op::GuardInt32(p_r0), Some(fs_hdr));
    let u0 = b.emit_val(Op::UnboxInt32(p_r0), None);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, u0, lim), None);
    branch(&mut b, cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let next_i = b.emit_val(Op::AddI32(u0, one, OnOverflow::Deopt), Some(fs_hdr));
    let next_box = b.emit_val(Op::BoxInt32(next_i), None);
    jump(&mut b, header, vec![next_box, p_r1, p_iter_v, p_iter_idx]);

    b.switch_to_block(exit);
    b.terminate(Terminator::Return(p_r0));

    let mut func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let _ = propagate_types_and_simplify_boxes(&mut func);
    assert_eq!(verify(&func), Ok(()));

    let entry = func.entry;
    let hoisted_guard = func.blocks[entry]
        .insts
        .iter()
        .copied()
        .find(|&iid| matches!(func.insts[iid].op, Op::GuardInt32(_)))
        .expect("repr must hoist loop-carried GuardInt32 to OSR entry");
    let guard_fs_id = func.insts[hoisted_guard]
        .fs
        .expect("hoisted guard must carry a FrameState");
    assert_eq!(guard_fs_id, entry_fs);
    let guard_fs = &func.frame_states[guard_fs_id];
    assert_eq!(guard_fs.registers[2], FsValue::OptimizedOut);
    assert_eq!(guard_fs.registers[3], FsValue::Value(neg_iter_slot));
    assert_ne!(guard_fs.registers[2], FsValue::Value(this_v));
    assert_ne!(guard_fs.registers[3], FsValue::Value(env_v));
}
