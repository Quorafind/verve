//! Comprehensive unit tests for `boa_mir` IR, builder, effects, verifier, and printer.

use boa_jit_abi::{RawValue, RuntimeFn, TargetLayout};

use crate::{
    AliasKinds, AliasSet, AtomId, BitOp, BlockId, BuiltinId, CallTarget, CompareBits,
    CompiledFunction, ConstSnap, ConstVal, Def, DeoptReason, Dependency, DependencyEpochs, DomTree,
    Effects, FieldKind, FloatCmp, FrameState, FsId, FsValue, Func, FuncBuilder, FunctionRef,
    FunctionSnap, HandlerSnap, HeapRef, IcSnap, IcState, Inst, InstId, IntCmp, IntrinsicOp,
    OnOverflow, Op, PropertyDetailsSnap, ProtectorId, Reg, Repr, SfiFlags, ShapeSnap, SlotSnap,
    Snapshot, StubField, StubSnap, Terminator, TypeBits, TypeSet, TypedArrayKind, ValueData,
    ValueId, VerifyError, VirtualObject, format_func, verify,
};

trait TermExt {
    fn jump(&mut self, target: BlockId, args: Vec<ValueId>);
    fn branch(&mut self, c: ValueId, t: BlockId, ta: Vec<ValueId>, e: BlockId, ea: Vec<ValueId>);
    fn return_val(&mut self, val: ValueId);
    fn deopt(&mut self, fs: FsId, reason: DeoptReason);
}

impl TermExt for FuncBuilder {
    fn jump(&mut self, target: BlockId, args: Vec<ValueId>) {
        self.terminate(Terminator::Jump { target, args });
    }
    fn branch(&mut self, c: ValueId, t: BlockId, ta: Vec<ValueId>, e: BlockId, ea: Vec<ValueId>) {
        self.terminate(Terminator::Branch {
            cond: c,
            then_target: t,
            then_args: ta,
            else_target: e,
            else_args: ea,
        });
    }
    fn return_val(&mut self, val: ValueId) {
        self.terminate(Terminator::Return(val));
    }
    fn deopt(&mut self, fs: FsId, reason: DeoptReason) {
        self.terminate(Terminator::Deopt { fs, reason });
    }
}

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

#[test]
fn valid_diamond_cfg_and_domtree() {
    let mut b = FuncBuilder::new();
    let (entry, then_bb, else_bb, merge_bb, dead_bb) = (
        b.entry_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
        b.create_block(),
    );

    let p0 = b.emit_val(Op::Param(0), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let fs0 = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs0));
    let x = b.emit_val(Op::UnboxInt32(p0), None);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Gt, x, zero), None);
    b.branch(cond, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    let inc = b.emit_val(Op::AddI32(x, one, OnOverflow::Wrap), None);
    b.jump(merge_bb, vec![inc]);

    b.switch_to_block(else_bb);
    let dec = b.emit_val(Op::SubI32(x, one, OnOverflow::Wrap), None);
    b.jump(merge_bb, vec![dec]);

    let merged = b.add_block_param(merge_bb, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(merge_bb);
    let boxed = b.emit_val(Op::BoxInt32(merged), None);
    b.return_val(boxed);

    b.switch_to_block(dead_bb);
    b.deopt(fs0, DeoptReason::Unreached);

    let func = b.finish();
    assert_eq!(verify(&func), Ok(()));

    let dom = DomTree::compute(&func);
    assert!(dom.is_reachable(entry) && dom.is_reachable(merge_bb) && !dom.is_reachable(dead_bb));
    assert_eq!(dom.idom(entry), None);
    assert_eq!(dom.idom(then_bb), Some(entry));
    assert_eq!(dom.idom(else_bb), Some(entry));
    assert_eq!(dom.idom(merge_bb), Some(entry));
    assert!(dom.strictly_dominates(entry, merge_bb) && !dom.dominates(then_bb, merge_bb));

    let text = format_func(&func);
    assert!(text.contains("func entry=bb0"));
    assert!(text.contains("guard.int32 v0 @fs0"));
    assert!(text.contains("branch "));
    assert!(text.contains("return "));
}

#[test]
fn valid_loop_with_backedge_block_params() {
    let mut b = FuncBuilder::new();
    let (header, body, exit) = (b.create_block(), b.create_block(), b.create_block());

    let limit_tagged = b.emit_val(Op::Param(0), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let fs_entry = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(limit_tagged)],
        ..empty_fs(0, 0)
    });
    b.emit_void(Op::GuardInt32(limit_tagged), Some(fs_entry));
    let limit = b.emit_val(Op::UnboxInt32(limit_tagged), None);
    b.jump(header, vec![zero, zero]);

    let idx = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let acc = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cont = b.emit_val(Op::CmpI32(IntCmp::Lt, idx, limit), None);
    b.branch(cont, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let fs_loop = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(idx), FsValue::Value(acc)],
        ..empty_fs(0, 16)
    });
    let next_acc = b.emit_val(Op::AddI32(acc, idx, OnOverflow::Deopt), Some(fs_loop));
    let next_idx = b.emit_val(Op::AddI32(idx, one, OnOverflow::Wrap), None);
    b.jump(header, vec![next_idx, next_acc]);

    b.switch_to_block(exit);
    let res = b.emit_val(Op::BoxInt32(acc), None);
    b.return_val(res);

    let func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let dom = DomTree::compute(&func);
    assert_eq!(dom.idom(body), Some(header));
    assert_eq!(dom.idom(exit), Some(header));

    let text = format_func(&func);
    assert!(text.contains("add.i32.deopt"));
    assert!(text.contains("jump bb1("));
}

#[test]
fn valid_inlined_frame_state_chain_and_materialize() {
    let mut b = FuncBuilder::new();
    let receiver = b.emit_val(Op::Param(0), None);
    let arg = b.emit_val(Op::Param(1), None);

    let outer_fs = b.create_frame_state(FrameState {
        function: FunctionRef::new(0),
        bytecode_offset: 24,
        outer: None,
        this: FsValue::Value(receiver),
        args: vec![FsValue::Value(arg)],
        registers: vec![FsValue::OptimizedOut],
        context: FsValue::Undefined,
        after_call: Some(Reg::new(2)),
    });
    let inner_alloc = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(10),
        words: 3,
        field_offsets: vec![32, 40],
        fields: vec![FsValue::Value(arg), FsValue::Const(ConstVal::Int32(7))],
        existing: None,
    });
    let outer_alloc = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(11),
        words: 2,
        field_offsets: vec![32],
        fields: vec![FsValue::Materialize(inner_alloc)],
        existing: None,
    });
    let inner_fs = b.create_frame_state(FrameState {
        function: FunctionRef::new(1),
        bytecode_offset: 8,
        outer: Some(outer_fs),
        this: FsValue::Value(receiver),
        args: vec![FsValue::Materialize(outer_alloc)],
        registers: vec![FsValue::Materialize(inner_alloc)],
        context: FsValue::Undefined,
        after_call: None,
    });

    b.emit_void(Op::GuardShape(receiver, HeapRef::new(3)), Some(inner_fs));
    let call_res = b.emit_val(
        Op::CallJs(CallTarget::Known(HeapRef::new(5)), receiver, vec![arg]),
        Some(inner_fs),
    );
    b.return_val(call_res);

    let func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let text = format_func(&func);
    assert!(text.contains("outer=fs0"));
    assert!(text.contains("after_call=r2"));
    assert!(text.contains("materialize(alloc0)"));
    assert!(text.contains("allocations:"));
}

#[test]
fn valid_osr_entry_elements_and_typed_array() {
    let mut b = FuncBuilder::new();
    let entry = b.entry_block();
    b.set_osr_entry(entry, 42);

    let arr = b.emit_val(Op::LoadFrameReg(Reg::new(0)), None);
    let ta = b.emit_val(Op::LoadFrameReg(Reg::new(1)), None);
    let fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(arr), FsValue::Value(ta)],
        ..empty_fs(0, 42)
    });

    b.emit_void(Op::GuardProtector(ProtectorId::new(1)), Some(fs));
    b.emit_void(Op::GuardValidity(HeapRef::new(2)), Some(fs));
    let len = b.emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    b.emit_void(Op::GuardBounds(zero, len), Some(fs));
    let elem = b.emit_val(Op::LoadElement(arr, zero), None);
    b.emit_void(Op::StoreElement(arr, zero, elem, true), None);
    let fval = b.emit_val(
        Op::LoadTypedElement(ta, zero, TypedArrayKind::Float64),
        None,
    );
    let abs_val = b.emit_val(Op::Intrinsic(IntrinsicOp::MathAbsF64(fval)), None);
    b.emit_void(
        Op::StoreTypedElement(ta, zero, abs_val, TypedArrayKind::Float64),
        None,
    );
    b.return_val(elem);

    let func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    let text = format_func(&func);
    assert!(text.contains("osr=bb0@42"));
    assert!(text.contains("load.typed.Float64"));
}

#[test]
fn valid_switch_allocate_fields_and_calls() {
    let mut b = FuncBuilder::new();
    let (case0_bb, default_bb) = (b.create_block(), b.create_block());
    let arg = b.emit_val(Op::Param(0), None);
    let discr = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(arg)],
        ..empty_fs(0, 4)
    });
    b.terminate(Terminator::Switch {
        discr,
        cases: vec![(0, case0_bb, vec![arg])],
        default_target: default_bb,
        default_args: vec![],
    });

    let p = b.add_block_param(case0_bb, Repr::Tagged, TypeSet::ANY_JS);
    b.switch_to_block(case0_bb);
    let obj = b.emit_val(Op::Allocate(HeapRef::new(9), 4), Some(fs));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 0, p, false), None);
    let loaded = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 0, Repr::Tagged), None);
    b.return_val(loaded);

    b.switch_to_block(default_bb);
    let rt = b.emit_val(
        Op::CallRuntime(RuntimeFn::AddGeneric, vec![arg, arg]),
        Some(fs),
    );
    let native = b.emit_val(Op::CallNative(BuiltinId::new(3), arg, vec![rt]), Some(fs));
    b.return_val(native);

    let func = b.finish();
    assert_eq!(verify(&func), Ok(()));
    assert!(format_func(&func).contains("switch "));
}

#[test]
fn invalid_same_block_use_before_def() {
    let mut b = FuncBuilder::new();
    let v0 = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let v1 = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let sum = b.emit_val(Op::AddI32(v0, v1, OnOverflow::Wrap), None);
    let boxed = b.emit_val(Op::BoxInt32(sum), None);
    b.return_val(boxed);

    let mut func = b.finish();
    func.blocks[BlockId::new(0)].insts.swap(1, 2);
    let errs = verify(&func).expect_err("use before def must fail");
    assert!(
        errs.iter()
            .any(|e| matches!(e, VerifyError::UseNotDominated(v, _, _) if *v == v1))
    );
}

#[test]
fn invalid_cross_branch_non_dominated_use() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, merge_bb) = (b.create_block(), b.create_block(), b.create_block());

    let flag = b.emit_val(Op::Const(ConstVal::Bool(true)), None);
    b.branch(flag, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    let only_in_then = b.emit_val(Op::Const(ConstVal::Undefined), None);
    b.jump(merge_bb, vec![]);

    b.switch_to_block(else_bb);
    b.jump(merge_bb, vec![]);

    b.switch_to_block(merge_bb);
    b.return_val(only_in_then);

    let errs = verify(&b.finish()).expect_err("cross-branch use must fail");
    assert!(errs.contains(&VerifyError::UseNotDominated(only_in_then, merge_bb, None)));
}

#[test]
fn invalid_frame_state_non_dominated_reference() {
    let mut b = FuncBuilder::new();
    let (then_bb, else_bb, merge_bb) = (b.create_block(), b.create_block(), b.create_block());

    let p0 = b.emit_val(Op::Param(0), None);
    let flag = b.emit_val(Op::Const(ConstVal::Bool(false)), None);
    b.branch(flag, then_bb, vec![], else_bb, vec![]);

    b.switch_to_block(then_bb);
    let branch_val = b.emit_val(Op::Const(ConstVal::Int32(9)), None);
    b.jump(merge_bb, vec![]);

    b.switch_to_block(else_bb);
    b.jump(merge_bb, vec![]);

    b.switch_to_block(merge_bb);
    let alloc = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(1),
        words: 2,
        field_offsets: vec![32],
        fields: vec![FsValue::Value(branch_val)],
        existing: None,
    });
    let bad_fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Materialize(alloc)],
        ..empty_fs(0, 10)
    });
    let guard_inst = b.emit_void(Op::GuardInt32(p0), Some(bad_fs));
    b.return_val(p0);

    let errs = verify(&b.finish()).expect_err("non-dominated frame state value must fail");
    assert!(errs.contains(&VerifyError::FrameStateValueNotDominated(
        bad_fs,
        branch_val,
        merge_bb,
        Some(guard_inst),
    )));
}

#[test]
fn invalid_block_arg_count_and_repr_mismatches() {
    let mut b = FuncBuilder::new();
    let target = b.create_block();
    let param = b.add_block_param(target, Repr::Tagged, TypeSet::ANY_JS);
    b.jump(target, vec![]);
    b.switch_to_block(target);
    b.return_val(param);
    let errs = verify(&b.finish()).expect_err("arg count mismatch must fail");
    assert!(errs.contains(&VerifyError::BlockArgCountMismatch(
        BlockId::new(0),
        target,
        1,
        0
    )));

    let mut b2 = FuncBuilder::new();
    let target2 = b2.create_block();
    let param2 = b2.add_block_param(target2, Repr::Tagged, TypeSet::ANY_JS);
    let raw_i32 = b2.emit_val(Op::Const(ConstVal::Int32(5)), None);
    b2.jump(target2, vec![raw_i32]);
    b2.switch_to_block(target2);
    b2.return_val(param2);
    let errs2 = verify(&b2.finish()).expect_err("arg repr mismatch must fail");
    assert!(errs2.contains(&VerifyError::BlockArgReprMismatch(
        BlockId::new(0),
        target2,
        0,
        Repr::Tagged,
        Repr::Int32,
    )));
}

#[test]
fn invalid_operand_result_and_terminator_reprs() {
    let mut b = FuncBuilder::new();
    let tagged = b.emit_val(Op::Param(0), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let (bad_add, sum_opt) = b.emit(Op::AddI32(tagged, one, OnOverflow::Wrap), None);
    b.return_val(sum_opt.unwrap());
    let errs = verify(&b.finish()).expect_err("AddI32(Tagged) and Return(Int32) must fail");
    assert!(errs.contains(&VerifyError::OperandReprMismatch(
        bad_add,
        0,
        Repr::Int32,
        Repr::Tagged
    )));
    assert!(errs.contains(&VerifyError::TerminatorReprMismatch(
        BlockId::new(0),
        Repr::Tagged,
        Repr::Int32,
    )));

    let mut b2 = FuncBuilder::new();
    let (const_inst, val_opt) = b2.emit(Op::Const(ConstVal::Int32(4)), None);
    let p0 = b2.emit_val(Op::Param(0), None);
    b2.return_val(p0);
    let mut func = b2.finish();
    func.values[val_opt.unwrap()].repr = Repr::Float64;
    let errs2 = verify(&func).expect_err("result repr mismatch must fail");
    assert!(errs2.contains(&VerifyError::ResultReprMismatch(
        const_inst,
        Some(Repr::Int32),
        Some(Repr::Float64),
    )));
}

#[test]
fn invalid_guard_and_call_missing_frame_state() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let guard_inst = b.emit_void(Op::GuardObject(p0), None);
    let (call_inst, res) = b.emit(Op::CallJs(CallTarget::Dynamic(p0), p0, vec![]), None);
    b.return_val(res.unwrap());

    let errs = verify(&b.finish()).expect_err("guard and call without fs must fail");
    assert!(errs.contains(&VerifyError::MissingFrameState(BlockId::new(0), guard_inst)));
    assert!(errs.contains(&VerifyError::MissingFrameState(BlockId::new(0), call_inst)));
}

#[test]
fn invalid_cycles_in_frame_states_and_virtual_objects() {
    let mut b = FuncBuilder::new();
    let fs0 = b.create_frame_state(empty_fs(0, 0));
    let fs1 = b.create_frame_state(FrameState {
        outer: Some(fs0),
        ..empty_fs(1, 4)
    });
    let a0 = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(1),
        words: 2,
        field_offsets: vec![],
        fields: vec![],
        existing: None,
    });
    let a1 = b.create_virtual_object(VirtualObject {
        shape: HeapRef::new(1),
        words: 2,
        field_offsets: vec![32],
        fields: vec![FsValue::Materialize(a0)],
        existing: None,
    });
    let p0 = b.emit_val(Op::Param(0), None);
    b.emit_void(Op::GuardInt32(p0), Some(fs1));
    b.return_val(p0);

    let mut func = b.finish();
    func.frame_states[fs0].outer = Some(fs1);
    func.allocations[a0].fields.push(FsValue::Materialize(a1));

    let errs = verify(&func).expect_err("cycles must fail");
    assert!(
        errs.iter()
            .any(|e| matches!(e, VerifyError::FrameStateCycle(_)))
    );
    assert!(
        errs.iter()
            .any(|e| matches!(e, VerifyError::VirtualObjectCycle(_)))
    );
}

#[test]
fn invalid_dangling_ids_and_def_mismatch() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let bad_target = BlockId::new(99);
    b.jump(bad_target, vec![]);

    let mut func = b.finish();
    func.values[p0].def = Def::Param(BlockId::new(0), 0);
    func.insts.push(Inst {
        op: Op::Const(ConstVal::Undefined),
        result: Some(ValueId::new(77)),
        fs: Some(FsId::new(88)),
    });
    func.blocks[BlockId::new(0)].insts.push(InstId::new(1));
    func.values.push(ValueData {
        repr: Repr::Tagged,
        ty: TypeSet::ANY,
        def: Def::Inst(InstId::new(50)),
    });

    let errs = verify(&func).expect_err("dangling ids must fail");
    assert!(errs.contains(&VerifyError::InvalidBlockRef(BlockId::new(0), bad_target)));
    assert!(errs.contains(&VerifyError::InvalidValueRef(ValueId::new(77))));
    assert!(errs.contains(&VerifyError::InvalidFrameStateRef(FsId::new(88))));
    assert!(errs.contains(&VerifyError::ValueDefMismatch(p0)));
}

#[test]
fn alias_set_intersects_and_union_semantics() {
    let (slot0, slot1) = (AliasSet::fixed_slot(0), AliasSet::fixed_slot(1));
    let (ctx0, ctx1) = (AliasSet::context_slot(0), AliasSet::context_slot(1));
    let all_fixed = AliasSet::from_kinds(AliasKinds::FIXED_SLOT);
    let elems = AliasSet::from_kinds(AliasKinds::ELEMENTS);

    assert!(!AliasSet::NONE.intersects(&AliasSet::ANY));
    assert!(slot0.intersects(&slot0) && !slot0.intersects(&slot1));
    assert!(slot0.intersects(&all_fixed) && slot0.intersects(&AliasSet::ANY));
    assert!(!slot0.intersects(&ctx0) && !slot0.intersects(&elems));

    let merged_same = slot0.union(slot0);
    assert_eq!(merged_same.slot, Some(0));
    assert!(!merged_same.intersects(&slot1));

    let merged_diff = slot0.union(slot1);
    assert_eq!(merged_diff.slot, None);
    assert!(merged_diff.intersects(&AliasSet::fixed_slot(99)) && !merged_diff.intersects(&elems));

    let mixed = slot0.union(ctx0);
    assert_eq!(mixed.slot, None);
    assert!(mixed.intersects(&ctx0) && mixed.intersects(&ctx1) && !mixed.intersects(&elems));
}

#[test]
fn op_effects_classification() {
    let (v0, v1) = (ValueId::new(0), ValueId::new(1));

    assert!(Op::Const(ConstVal::Int32(1)).effects().is_pure());
    assert!(Op::BitOpI32(BitOp::Xor, v0, v1).effects().is_pure());
    assert!(Op::CmpF64(FloatCmp::Le, v0, v1).effects().is_pure());
    assert!(Op::AddI32(v0, v1, OnOverflow::Wrap).effects().is_pure());

    let add_deopt = Op::AddI32(v0, v1, OnOverflow::Deopt).effects();
    assert!(add_deopt.can_deopt && add_deopt.requires_frame_state());

    let load_f0 = Op::LoadField(v0, FieldKind::Fixed, 0, Repr::Tagged).effects();
    let store_f1 = Op::StoreField(v0, FieldKind::Fixed, 1, v1, false).effects();
    let store_f0 = Op::StoreField(v0, FieldKind::Fixed, 0, v1, true).effects();
    assert!(!load_f0.reads.intersects(&store_f1.writes));
    assert!(load_f0.reads.intersects(&store_f0.writes));

    let alloc_eff = Op::Allocate(HeapRef::new(0), 4).effects();
    assert!(alloc_eff.can_gc && !alloc_eff.is_pure() && !alloc_eff.requires_frame_state());

    let call_eff = Op::CallRuntime(RuntimeFn::CallGeneric, vec![v0]).effects();
    assert_eq!(call_eff, Effects::CALL);
    assert!(call_eff.writes.intersects(&load_f0.reads));

    let arr_len = Op::Intrinsic(IntrinsicOp::ArrayLength(v0)).effects();
    assert_eq!(
        arr_len.reads,
        AliasSet::from_kinds(AliasKinds::ARRAY_LENGTH)
    );
    let concat = Op::Intrinsic(IntrinsicOp::StringConcat(v0, v1)).effects();
    assert!(concat.can_gc && concat.can_throw && concat.requires_frame_state());
}

#[test]
fn snapshot_and_compiled_function_are_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Snapshot>();
    assert_send::<CompiledFunction>();
    assert_send::<Func>();

    let snap = Snapshot {
        root: FunctionSnap {
            sfi: HeapRef::new(0),
            bytecode: Box::new([0x01, 0x02]),
            handlers: Box::new([HandlerSnap(0, 2, 2, Reg::new(0))]),
            feedback: Box::new([
                SlotSnap::BinaryOp(TypeBits::INT32),
                SlotSnap::Compare(CompareBits::INT32),
                SlotSnap::Call(Some(HeapRef::new(1)), Some(FunctionRef::new(0)), 100, false),
                SlotSnap::Ic(IcSnap {
                    state: IcState::Monomorphic,
                    stubs: Box::new([StubSnap {
                        ops: Box::new([1, 2]),
                        fields: Box::new([StubField::Shape(HeapRef::new(2)), StubField::Offset(0)]),
                    }]),
                }),
                SlotSnap::Literal(Some(HeapRef::new(2)), false),
                SlotSnap::Other,
            ]),
            register_count: 4,
            formal_count: 1,
            flags: SfiFlags::STRICT,
        },
        functions: Vec::new(),
        shapes: vec![ShapeSnap {
            id: 1,
            heap_ref: HeapRef::new(2),
            instance_type: 0,
            inobject_start: 4,
            properties: Box::new([(
                AtomId::new(0),
                PropertyDetailsSnap(true, 0, true, TypeSet::INT32),
            )]),
            prototype: None,
            stable: true,
        }],
        constants: vec![
            ConstSnap::Raw(RawValue::from_i32(42)),
            ConstSnap::Heap(HeapRef::new(1), TypeSet::OBJECT),
            ConstSnap::Atom(AtomId::new(0)),
        ],
        heap_refs: 3,
        epochs: DependencyEpochs {
            validity_cells: vec![(HeapRef::new(2), true)],
            protectors: vec![(ProtectorId::new(0), true)],
            stable_shapes: vec![(HeapRef::new(2), true)],
        },
        layout: &TargetLayout::HOST,
    };
    let compiled = CompiledFunction {
        code: vec![0xC3],
        deopt_table: vec![(0, FsId::new(0), DeoptReason::TypeMismatch)],
        safepoints: vec![(0, Box::new([8, 16]), None)],
        handlers: Vec::new(),
        constants: vec![HeapRef::new(0)],
        dependencies: vec![
            Dependency::StableShape(HeapRef::new(2)),
            Dependency::Protector(ProtectorId::new(0)),
        ],
    };
    assert_eq!(snap.heap_refs, 3);
    assert_eq!(compiled.code.len(), 1);
}
