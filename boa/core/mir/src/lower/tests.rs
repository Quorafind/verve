//! Unit tests for `boa_mir::lower` (CLIF text, MIR rejection, user stack maps, full op coverage).

use boa_jit_abi::{RawValue, RuntimeFn};
// `region` is exercised by `tests/lower_exec.rs`; keep `unused_crate_dependencies` clean on lib tests.
use region as _;

use crate::{
    BitOp, BuiltinId, CallTarget, ConstVal, DeoptReason, Dependency, FieldKind, FloatCmp,
    FrameState, FsValue, FuncBuilder, FunctionRef, HeapRef, IntCmp, IntrinsicOp, OnOverflow, Op,
    ProtectorId, Reg, Repr, Terminator, TypeSet, TypedArrayKind,
};

use super::{LowerError, LowerOptions, OptLevel, lower_and_compile, lower_to_clif_text};

fn empty_fs(offset: u32) -> FrameState {
    FrameState {
        function: FunctionRef::new(0),
        bytecode_offset: offset,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers: Vec::new(),
        context: FsValue::Undefined,
        after_call: None,
    }
}

#[test]
fn clif_text_contains_signature_guards_and_return() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0)],
        ..empty_fs(4)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    let x = b.emit_val(Op::UnboxInt32(p0), None);
    let sum = b.emit_val(Op::AddI32(x, one, OnOverflow::Deopt), Some(fs));
    let boxed = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(boxed));
    let func = b.finish();

    let text = lower_to_clif_text(&func, &LowerOptions::default()).expect("valid CLIF text");
    assert!(text.contains("function"));
    assert!(text.contains("brif"));
    assert!(text.contains("call_indirect"));
    assert!(text.contains("return"));
}

#[test]
fn invalid_mir_is_rejected_before_lowering() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    // Missing required frame state on GuardInt32.
    b.emit_void(Op::GuardInt32(p0), None);
    b.terminate(Terminator::Return(p0));
    let func = b.finish();

    let opts = LowerOptions {
        verify_mir: true,
        verify_clif: true,
        opt_level: OptLevel::None,
        inline_immix_wb: false,
    };
    let err = lower_and_compile(&func, &opts).expect_err("invalid MIR must fail verification");
    assert!(matches!(err, LowerError::VerifyFailed(errs) if !errs.is_empty()));

    let text_err = lower_to_clif_text(&func, &opts).expect_err("invalid MIR must fail CLIF text");
    assert!(matches!(text_err, LowerError::VerifyFailed(errs) if !errs.is_empty()));
}

#[test]
fn cross_call_tagged_value_emits_nonempty_user_stack_map() {
    let mut b = FuncBuilder::new();
    let then_bb = b.create_block();
    let else_bb = b.create_block();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(8)
    });
    let call_res = b.emit_val(
        Op::CallRuntime(RuntimeFn::AddGeneric, vec![p0, p1]),
        Some(fs),
    );
    // Keep `p0` live across `call_res` so Cranelift spills it into a user stack map slot.
    let eq = b.emit_val(Op::CmpTaggedIdentity(p0, call_res), None);
    b.terminate(Terminator::Branch {
        cond: eq,
        then_target: then_bb,
        then_args: vec![],
        else_target: else_bb,
        else_args: vec![],
    });
    b.switch_to_block(then_bb);
    b.terminate(Terminator::Return(p0));
    b.switch_to_block(else_bb);
    b.terminate(Terminator::Return(call_res));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile succeeds");
    assert!(!out.compiled.code.is_empty());
    assert!(
        out.compiled
            .safepoints
            .iter()
            .any(|(_, offsets, _)| !offsets.is_empty()),
        "expected at least one non-empty user stack map, got {:?}",
        out.compiled.safepoints
    );
}

#[test]
fn constant_pool_deduplicates_and_dependencies_are_recorded() {
    let mut b = FuncBuilder::new();
    let h3 = HeapRef::new(3);
    let h7 = HeapRef::new(7);
    let fs = b.create_frame_state(empty_fs(0));
    let c0 = b.emit_val(Op::Const(ConstVal::Heap(h3)), None);
    let _c1 = b.emit_val(Op::Const(ConstVal::Heap(h3)), None);
    b.emit_void(Op::GuardValidity(h7), Some(fs));
    b.emit_void(Op::GuardProtector(ProtectorId::new(2)), Some(fs));
    b.terminate(Terminator::Return(c0));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile succeeds");
    assert_eq!(out.compiled.constants, vec![h3, h7]);
    assert!(
        out.compiled
            .dependencies
            .contains(&Dependency::Validity(h7))
    );
    assert!(
        out.compiled
            .dependencies
            .contains(&Dependency::Protector(ProtectorId::new(2)))
    );
    // Both guards share `(fs, DeoptReason::Invalidated)` and deduplicate to a single cold exit.
    assert_eq!(out.deopt_layouts.len(), 1);
}

#[test]
fn scalar_arith_switch_and_guards_compile_cleanly() {
    let mut builder = FuncBuilder::new();
    let case_bb = builder.create_block();
    let def_bb = builder.create_block();
    let p0 = builder.emit_val(Op::Param(0), None);
    let r1 = builder.emit_val(Op::LoadFrameReg(Reg::new(1)), None);
    let fs = builder.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0), FsValue::Value(r1)],
        ..empty_fs(0)
    });
    builder.emit_void(Op::GuardNotHole(p0), Some(fs));
    builder.emit_void(Op::GuardNumber(r1), Some(fs));
    builder.emit_void(Op::GuardInt32(p0), Some(fs));
    let val = builder.emit_val(Op::UnboxInt32(p0), None);
    let three = builder.emit_val(Op::Const(ConstVal::Int32(3)), None);
    let quot = builder.emit_val(Op::DivI32(val, three, OnOverflow::Deopt), Some(fs));
    let rem = builder.emit_val(Op::ModI32(quot, three, OnOverflow::Wrap), None);
    let shifted = builder.emit_val(Op::BitOpI32(BitOp::Shl, rem, three), None);
    let _cmp = builder.emit_val(Op::CmpI32(IntCmp::Ule, shifted, three), None);
    let flt = builder.emit_val(Op::Int32ToFloat64(shifted), None);
    let _fcmp = builder.emit_val(Op::CmpF64(FloatCmp::Ne, flt, flt), None);
    let trunc = builder.emit_val(Op::TruncateToInt32(flt), None);
    builder.emit_void(Op::GuardBounds(trunc, three), Some(fs));
    builder.terminate(Terminator::Switch {
        discr: trunc,
        cases: vec![(0, case_bb, vec![trunc]), (1, case_bb, vec![shifted])],
        default_target: def_bb,
        default_args: vec![],
    });

    let param = builder.add_block_param(case_bb, Repr::Int32, TypeSet::INT32);
    builder.switch_to_block(case_bb);
    let ret = builder.emit_val(Op::BoxInt32(param), None);
    builder.terminate(Terminator::Return(ret));

    builder.switch_to_block(def_bb);
    builder.terminate(Terminator::Deopt {
        fs,
        reason: DeoptReason::Unreached,
    });

    let out =
        lower_and_compile(&builder.finish(), &LowerOptions::default()).expect("compile succeeds");
    assert!(!out.compiled.code.is_empty());
    assert!(out.deopt_layouts.len() >= 5);
}

#[test]
fn memory_typed_arrays_calls_and_intrinsics_compile_cleanly() {
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let idx = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let fs = b.create_frame_state(empty_fs(0));
    b.emit_void(Op::GuardObject(p0), Some(fs));
    b.emit_void(Op::GuardString(p1), Some(fs));
    b.emit_void(Op::GuardShape(p0, HeapRef::new(0)), Some(fs));
    b.emit_void(Op::GuardFunction(p0, HeapRef::new(1)), Some(fs));

    let obj = b.emit_val(Op::Allocate(HeapRef::new(0), 4), Some(fs));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 8, p0, true), None);
    let _f = b.emit_val(
        Op::LoadField(obj, FieldKind::Dynamic, 0, Repr::Tagged),
        None,
    );
    b.emit_void(Op::StoreElement(obj, idx, p0, true), None);
    let _e = b.emit_val(Op::LoadElement(obj, idx), None);

    for kind in [
        TypedArrayKind::Int8,
        TypedArrayKind::Uint8,
        TypedArrayKind::Uint8Clamped,
        TypedArrayKind::Int16,
        TypedArrayKind::Uint16,
        TypedArrayKind::Int32,
        TypedArrayKind::Uint32,
        TypedArrayKind::Float32,
        TypedArrayKind::Float64,
        TypedArrayKind::BigInt64,
        TypedArrayKind::BigUint64,
    ] {
        let v = b.emit_val(Op::LoadTypedElement(obj, idx, kind), None);
        b.emit_void(Op::StoreTypedElement(obj, idx, v, kind), None);
    }

    let _al = b.emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(obj)), None);
    let _sl = b.emit_val(Op::Intrinsic(IntrinsicOp::StringLength(p1)), None);
    let sc = b.emit_val(Op::Intrinsic(IntrinsicOp::StringConcat(p1, p1)), Some(fs));
    let c1 = b.emit_val(Op::CallJs(CallTarget::Dynamic(p0), obj, vec![sc]), Some(fs));
    let c2 = b.emit_val(Op::CallNative(BuiltinId::new(1), obj, vec![c1]), Some(fs));
    let _raw = b.emit_val(Op::Const(ConstVal::Raw(RawValue::TRUE)), None);
    b.terminate(Terminator::Return(c2));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile succeeds");
    assert!(!out.compiled.code.is_empty());
}

#[test]
fn o26_allocate_skips_redundant_undefined_init_before_safepoint() {
    // Cranelift formats 64-bit hex constants with `_` group separators.
    let undef_lit = "0x7ffb_0000_0000_0001";
    assert_eq!(boa_jit_abi::UNDEFINED_BITS, 0x7ffb_0000_0000_0001);

    // Case 1: all 3 inline slots (offsets 32, 40, 48) are immediately overwritten before any
    // safepoint -> zero `UNDEFINED_BITS` stores on the TLAB fast path.
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let p2 = b.emit_val(Op::Param(2), None);
    let fs = b.create_frame_state(empty_fs(0));
    let obj = b.emit_val(Op::Allocate(HeapRef::new(0), 7), Some(fs));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 32, p0, false), None);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 40, p1, false), None);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 48, p2, false), None);
    b.terminate(Terminator::Return(obj));
    let clif_all_init =
        lower_to_clif_text(&b.finish(), &LowerOptions::default()).expect("valid CLIF");
    assert!(
        !clif_all_init.contains(&undef_lit),
        "all 3 inline slots overwritten before safepoint should emit no UNDEFINED_BITS init:\n{clif_all_init}"
    );

    // Case 2: a safepoint (`GuardInt32`) sits between slot 0 (off 32) and slot 1 (off 40) ->
    // slot 0 skips init, slot 1 MUST still be initialized with `UNDEFINED_BITS`.
    let mut b2 = FuncBuilder::new();
    let p0 = b2.emit_val(Op::Param(0), None);
    let p1 = b2.emit_val(Op::Param(1), None);
    let fs = b2.create_frame_state(empty_fs(0));
    let obj = b2.emit_val(Op::Allocate(HeapRef::new(0), 6), Some(fs));
    b2.emit_void(Op::StoreField(obj, FieldKind::Fixed, 32, p0, false), None);
    b2.emit_void(Op::GuardInt32(p1), Some(fs));
    b2.emit_void(Op::StoreField(obj, FieldKind::Fixed, 40, p1, false), None);
    b2.terminate(Terminator::Return(obj));
    let clif_partial =
        lower_to_clif_text(&b2.finish(), &LowerOptions::default()).expect("valid CLIF");
    assert!(
        clif_partial.contains(&undef_lit),
        "slot written after a safepoint must retain UNDEFINED_BITS init:\n{clif_partial}"
    );
    assert!(
        clif_partial.contains("+40"),
        "expected UNDEFINED_BITS store to slot at +40:\n{clif_partial}"
    );
}
