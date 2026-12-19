//! End-to-end host execution tests for `boa_mir::lower` compiled machine code.
//!
//! Maps `CompiledFunction::code` into executable pages via [`boa_masm::exec::ExecRegion`]
//! (handling W^X, macOS `MAP_JIT`, and non-x86-64 icache coherence) and invokes the
//! compiled C-ABI entry points against a real `JitContext` and runtime dispatch table.

#![allow(clippy::unwrap_used, unused_crate_dependencies)]

use std::cell::Cell;
use std::ptr;
use std::rc::Rc;

use boa_jit_abi::{
    Bump, CANONICAL_NAN, InstanceType, JitContext, RawValue, RuntimeFn, SHAPE_INSTANCE_TYPE_OFFSET,
    Status,
};
use boa_masm::exec::{ExecRegion, LiveCode};
use boa_mir::lower::{LowerOptions, LowerOutput, lower_and_compile};
use boa_mir::pass::run_default_pipeline_checked;
use boa_mir::{
    CallTarget, ConstVal, DeoptReason, FieldKind, FrameState, FsValue, Func, FuncBuilder,
    FunctionRef, HeapRef, IntCmp, IntrinsicOp, OnOverflow, Op, Reg, Repr, Terminator, TypeSet,
    TypedArrayKind,
};

type JitEntryFn = extern "C" fn(*mut JitContext, *const u64, *mut u64) -> u32;

struct ExecCode {
    region: ExecRegion,
}

impl ExecCode {
    fn from_bytes(code: &[u8]) -> Self {
        assert!(!code.is_empty(), "compiled machine code must not be empty");
        let live = Rc::new(LiveCode::unlimited());
        let region = ExecRegion::new(code, &live, None).expect("map executable code region");
        Self { region }
    }

    fn ptr(&self) -> *const u8 {
        self.region.as_ptr()
    }

    fn call(&self, jcx: &mut JitContext, args: &[u64]) -> (u32, u64) {
        let mut out_ret = 0u64;
        // SAFETY: `self.ptr()` points to executable machine code compiled by `boa_mir::lower`
        // with signature `extern "C" fn(*mut JitContext, *const u64, *mut u64) -> u32`.
        let entry: JitEntryFn = unsafe { std::mem::transmute(self.ptr()) };
        let status = entry(
            ptr::from_mut(jcx),
            args.as_ptr(),
            ptr::from_mut(&mut out_ret),
        );
        (status, out_ret)
    }
}

thread_local! {
    static DEOPT_CALLS: Cell<u32> = const { Cell::new(0) };
    static LAST_DEOPT_ID: Cell<u32> = const { Cell::new(u32::MAX) };
    static ALLOC_SLOW_CALLS: Cell<u32> = const { Cell::new(0) };
    static LAST_ALLOC_SHAPE: Cell<u64> = const { Cell::new(0) };
    static LAST_ALLOC_BYTES: Cell<u64> = const { Cell::new(0) };
    static ALLOC_SLOW_RESULT: Cell<u64> = const { Cell::new(0) };
    static ADD_MODE: Cell<u8> = const { Cell::new(0) };
}

fn reset_tls() {
    DEOPT_CALLS.with(|c| c.set(0));
    LAST_DEOPT_ID.with(|c| c.set(u32::MAX));
    ALLOC_SLOW_CALLS.with(|c| c.set(0));
    LAST_ALLOC_SHAPE.with(|c| c.set(0));
    LAST_ALLOC_BYTES.with(|c| c.set(0));
    ALLOC_SLOW_RESULT.with(|c| c.set(0));
    ADD_MODE.with(|c| c.set(0));
}

extern "C" fn rt_deoptimize(_jcx: *mut JitContext, deopt_id: u32) {
    DEOPT_CALLS.with(|c| c.set(c.get() + 1));
    LAST_DEOPT_ID.with(|c| c.set(deopt_id));
}

extern "C" fn rt_alloc_slow(_jcx: *mut JitContext, shape_bits: u64, bytes: u64) -> u64 {
    ALLOC_SLOW_CALLS.with(|c| c.set(c.get() + 1));
    LAST_ALLOC_SHAPE.with(|c| c.set(shape_bits));
    LAST_ALLOC_BYTES.with(|c| c.set(bytes));
    ALLOC_SLOW_RESULT.with(Cell::get)
}

extern "C" fn rt_add_generic(jcx: *mut JitContext, lhs: u64, rhs: u64) -> u64 {
    let mode = ADD_MODE.with(Cell::get);
    if mode == 1 {
        // SAFETY: `jcx` is a valid mutable pointer passed from the test harness.
        unsafe { (*jcx).pending_exception = 1 };
        return RawValue::UNDEFINED.to_bits();
    }
    if mode == 2 {
        // SAFETY: `jcx` is valid and `code_invalidated` points to the test's `u8` flag.
        let inv_ptr = unsafe { (*jcx).code_invalidated } as *mut u8;
        if !inv_ptr.is_null() {
            // SAFETY: `inv_ptr` points to a live mutable `u8` owned by the test.
            unsafe { *inv_ptr = 1 };
        }
    }
    let a = RawValue::from_bits(lhs).as_i32().unwrap_or(0);
    let b = RawValue::from_bits(rhs).as_i32().unwrap_or(0);
    RawValue::from_i32(a.wrapping_add(b)).to_bits()
}

fn make_runtime_table() -> [*const u8; RuntimeFn::COUNT] {
    let mut table = [ptr::null::<u8>(); RuntimeFn::COUNT];
    table[RuntimeFn::Deoptimize.index()] = rt_deoptimize as *const u8;
    table[RuntimeFn::AllocSlow.index()] = rt_alloc_slow as *const u8;
    table[RuntimeFn::AddGeneric.index()] = rt_add_generic as *const u8;
    table
}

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

fn build_checked_loop_sum() -> LowerOutput {
    let mut b = FuncBuilder::new();
    let header = b.create_block();
    let body = b.create_block();
    let exit = b.create_block();

    let p_n = b.emit_val(Op::Param(0), None);
    let p_step = b.emit_val(Op::Param(1), None);
    let fs_entry = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p_n), FsValue::Value(p_step)],
        ..empty_fs(0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs_entry));
    b.emit_void(Op::GuardInt32(p_step), Some(fs_entry));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let step = b.emit_val(Op::UnboxInt32(p_step), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    b.terminate(Terminator::Jump {
        target: header,
        args: vec![zero, zero],
    });

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    b.terminate(Terminator::Branch {
        cond,
        then_target: body,
        then_args: vec![],
        else_target: exit,
        else_args: vec![],
    });

    b.switch_to_block(body);
    let fs_loop = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(sum), FsValue::Value(step)],
        ..empty_fs(16)
    });
    let next_sum = b.emit_val(Op::AddI32(sum, step, OnOverflow::Deopt), Some(fs_loop));
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    b.terminate(Terminator::Jump {
        target: header,
        args: vec![next_i, next_sum],
    });

    b.switch_to_block(exit);
    let boxed = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(boxed));

    lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile loop sum")
}

#[test]
fn exec_checked_int32_loop_sum_and_overflow_deopt() {
    reset_tls();
    let out = build_checked_loop_sum();
    let exec = ExecCode::from_bytes(&out.compiled.code);
    let table = make_runtime_table();
    let mut deopt_buf = [0u64; 8];
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        deopt_buf: deopt_buf.as_mut_ptr() as usize,
        ..JitContext::default()
    };

    // Normal completion: 10 * 5 = 50.
    let args_ok = [
        RawValue::from_i32(10).to_bits(),
        RawValue::from_i32(5).to_bits(),
    ];
    let (status, ret) = exec.call(&mut jcx, &args_ok);
    assert_eq!(status, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret).as_i32(), Some(50));
    assert_eq!(DEOPT_CALLS.with(Cell::get), 0);

    // Overflow on iteration 2: 0 -> 1e9 -> 2e9 -> 3e9 (overflow!).
    let args_ov = [
        RawValue::from_i32(5).to_bits(),
        RawValue::from_i32(1_000_000_000).to_bits(),
    ];
    let (status, _) = exec.call(&mut jcx, &args_ov);
    assert_eq!(status, Status::Deopt as u32);
    assert_eq!(DEOPT_CALLS.with(Cell::get), 1);
    let deopt_id = LAST_DEOPT_ID.with(Cell::get);
    let layout = &out.deopt_layouts[deopt_id as usize];
    assert_eq!(layout.reason, DeoptReason::Overflow);
    assert_eq!(
        layout.value_reprs,
        vec![Repr::Int32, Repr::Int32, Repr::Int32]
    );
    assert_eq!(deopt_buf[0].cast_signed(), 2);
    assert_eq!(deopt_buf[1].cast_signed(), 2_000_000_000);
    assert_eq!(deopt_buf[2].cast_signed(), 1_000_000_000);

    // Type mismatch on entry guard when passing `undefined`.
    let args_bad = [
        RawValue::UNDEFINED.to_bits(),
        RawValue::from_i32(1).to_bits(),
    ];
    let (status, _) = exec.call(&mut jcx, &args_bad);
    assert_eq!(status, Status::Deopt as u32);
    let guard_layout = &out.deopt_layouts[LAST_DEOPT_ID.with(Cell::get) as usize];
    assert_eq!(guard_layout.reason, DeoptReason::TypeMismatch);
}

#[test]
fn exec_f64_arithmetic_intrinsics_and_boxing_roundtrip() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(0)
    });
    b.emit_void(Op::GuardNumber(p0), Some(fs));
    b.emit_void(Op::GuardNumber(p1), Some(fs));
    let fa = b.emit_val(Op::UnboxFloat64(p0), None);
    let fb = b.emit_val(Op::UnboxFloat64(p1), None);
    let abs_a = b.emit_val(Op::Intrinsic(IntrinsicOp::MathAbsF64(fa)), None);
    let root = b.emit_val(Op::Intrinsic(IntrinsicOp::MathSqrtF64(abs_a)), None);
    let flr = b.emit_val(Op::Intrinsic(IntrinsicOp::MathFloorF64(fb)), None);
    let two = b.emit_val(Op::Const(ConstVal::Float64(2.0f64.to_bits())), None);
    let prod = b.emit_val(Op::MulF64(root, flr), None);
    let half = b.emit_val(Op::DivF64(fb, two), None);
    let sum = b.emit_val(Op::AddF64(prod, half), None);
    let boxed = b.emit_val(Op::BoxFloat64(sum), None);
    b.terminate(Terminator::Return(boxed));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile f64");
    let exec = ExecCode::from_bytes(&out.compiled.code);
    let table = make_runtime_table();
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        ..JitContext::default()
    };

    // (-9.0, 4.5) -> sqrt(9) * floor(4.5) + 4.5 / 2 = 3 * 4 + 2.25 = 14.25.
    let args = [
        RawValue::from_f64(-9.0).to_bits(),
        RawValue::from_f64(4.5).to_bits(),
    ];
    let (status, ret) = exec.call(&mut jcx, &args);
    assert_eq!(status, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret).as_f64(), Some(14.25));

    // Mixed Int32 + Float64: (-16, 2.5) -> 4 * 2 + 1.25 = 9.25.
    let mixed = [
        RawValue::from_i32(-16).to_bits(),
        RawValue::from_f64(2.5).to_bits(),
    ];
    let (status, ret) = exec.call(&mut jcx, &mixed);
    assert_eq!(status, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret).as_f64(), Some(9.25));

    // NaN canonicalization on BoxFloat64.
    let nan_args = [
        RawValue::from_f64(f64::NAN).to_bits(),
        RawValue::from_f64(1.0).to_bits(),
    ];
    let (status, ret) = exec.call(&mut jcx, &nan_args);
    assert_eq!(status, Status::Ok as u32);
    assert_eq!(ret, CANONICAL_NAN);

    // Non-numeric boolean triggers GuardNumber deopt.
    let bad = [
        RawValue::from_bool(true).to_bits(),
        RawValue::from_f64(1.0).to_bits(),
    ];
    let (status, _) = exec.call(&mut jcx, &bad);
    assert_eq!(status, Status::Deopt as u32);
}

#[test]
fn exec_const_pool_heap_ref_loading() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let then_bb = b.create_block();
    let else_bb = b.create_block();
    let p0 = b.emit_val(Op::Param(0), None);
    let zero = b.emit_val(Op::Const(ConstVal::Raw(RawValue::from_i32(0))), None);
    let is_zero = b.emit_val(Op::CmpTaggedIdentity(p0, zero), None);
    b.terminate(Terminator::Branch {
        cond: is_zero,
        then_target: then_bb,
        then_args: vec![],
        else_target: else_bb,
        else_args: vec![],
    });

    b.switch_to_block(then_bb);
    let h0 = b.emit_val(Op::Const(ConstVal::Heap(HeapRef::new(10))), None);
    b.terminate(Terminator::Return(h0));

    b.switch_to_block(else_bb);
    let h1 = b.emit_val(Op::Const(ConstVal::Heap(HeapRef::new(20))), None);
    b.terminate(Terminator::Return(h1));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile const pool");
    assert_eq!(
        out.compiled.constants,
        vec![HeapRef::new(10), HeapRef::new(20)]
    );

    let exec = ExecCode::from_bytes(&out.compiled.code);
    let val0 = RawValue::from_object_addr(0x0000_0010_0000).unwrap();
    let val1 = RawValue::from_string_addr(0x0000_0020_0000).unwrap();
    let const_pool = [val0.to_bits(), val1.to_bits()];
    let mut jcx = JitContext {
        const_pool: const_pool.as_ptr() as usize,
        ..JitContext::default()
    };

    let (s0, r0) = exec.call(&mut jcx, &[RawValue::from_i32(0).to_bits()]);
    assert_eq!(s0, Status::Ok as u32);
    assert_eq!(r0, val0.to_bits());

    let (s1, r1) = exec.call(&mut jcx, &[RawValue::from_i32(1).to_bits()]);
    assert_eq!(s1, Status::Ok as u32);
    assert_eq!(r1, val1.to_bits());
}

#[test]
fn exec_inline_allocate_fast_and_slow_path() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0)],
        ..empty_fs(0)
    });
    let obj = b.emit_val(Op::Allocate(HeapRef::new(0), 6), Some(fs));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 32, p0, false), None);
    b.terminate(Terminator::Return(obj));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile allocate");
    let exec = ExecCode::from_bytes(&out.compiled.code);
    let table = make_runtime_table();

    let mut bump_mem = [0u64; 12];
    let mut slow_mem = [0u64; 6];
    let slow_obj = RawValue::from_object_addr(slow_mem.as_mut_ptr() as usize).unwrap();
    ALLOC_SLOW_RESULT.with(|c| c.set(slow_obj.to_bits()));

    let shape_addr = 0x0000_1234_5678_9AB0usize;
    let shape_raw = RawValue::from_object_addr(shape_addr).unwrap().to_bits();
    let expected_hdr = (shape_addr as u64) | (boa_jit_abi::HEAP_SHAPE_BIT as u64);
    let const_pool = [shape_raw];
    let bump_start = bump_mem.as_mut_ptr() as usize;
    let mut jcx = JitContext {
        bump: Bump {
            cursor: bump_start,
            limit: bump_start + 96,
        },
        runtime_table: table.as_ptr() as usize,
        const_pool: const_pool.as_ptr() as usize,
        ..JitContext::default()
    };

    // First fast allocation (48 bytes = 6 words: 4 header + 2 in-object slots).
    let payload1 = RawValue::from_i32(111).to_bits();
    let (s1, r1) = exec.call(&mut jcx, &[payload1]);
    assert_eq!(s1, Status::Ok as u32);
    assert_eq!(
        r1,
        RawValue::from_object_addr(bump_start).unwrap().to_bits()
    );
    assert_eq!(jcx.bump.cursor, bump_start + 48);
    assert_eq!(bump_mem[0], expected_hdr);
    assert_eq!(bump_mem[1], boa_jit_abi::NULL_BITS);
    assert_eq!(bump_mem[2], boa_jit_abi::NULL_BITS);
    assert_eq!(bump_mem[3], 0);
    assert_eq!(bump_mem[4], payload1);
    assert_eq!(bump_mem[5], boa_jit_abi::UNDEFINED_BITS);
    assert_eq!(ALLOC_SLOW_CALLS.with(Cell::get), 0);

    // Second fast allocation (48 bytes, fills bump window exactly).
    let payload2 = RawValue::from_i32(222).to_bits();
    let (s2, r2) = exec.call(&mut jcx, &[payload2]);
    assert_eq!(s2, Status::Ok as u32);
    assert_eq!(
        r2,
        RawValue::from_object_addr(bump_start + 48)
            .unwrap()
            .to_bits()
    );
    assert_eq!(jcx.bump.cursor, bump_start + 96);
    assert_eq!(bump_mem[6], expected_hdr);
    assert_eq!(bump_mem[7], boa_jit_abi::NULL_BITS);
    assert_eq!(bump_mem[8], boa_jit_abi::NULL_BITS);
    assert_eq!(bump_mem[9], 0);
    assert_eq!(bump_mem[10], payload2);
    assert_eq!(bump_mem[11], boa_jit_abi::UNDEFINED_BITS);
    assert_eq!(ALLOC_SLOW_CALLS.with(Cell::get), 0);

    // Third allocation overflows bump window and invokes RuntimeFn::AllocSlow(jcx, shape_raw, bytes).
    let payload3 = RawValue::from_i32(333).to_bits();
    let (s3, r3) = exec.call(&mut jcx, &[payload3]);
    assert_eq!(s3, Status::Ok as u32);
    assert_eq!(r3, slow_obj.to_bits());
    assert_eq!(ALLOC_SLOW_CALLS.with(Cell::get), 1);
    assert_eq!(LAST_ALLOC_SHAPE.with(Cell::get), shape_raw);
    assert_eq!(LAST_ALLOC_BYTES.with(Cell::get), 48);
    assert_eq!(slow_mem[4], payload3);
}

#[test]
fn exec_call_runtime_stack_map_exception_and_invalidation() {
    reset_tls();
    let mut builder = FuncBuilder::new();
    let lhs = builder.emit_val(Op::Param(0), None);
    let rhs = builder.emit_val(Op::Param(1), None);
    let fs = builder.create_frame_state(FrameState {
        registers: vec![FsValue::Value(lhs), FsValue::Value(rhs)],
        ..empty_fs(24)
    });
    let res = builder.emit_val(
        Op::CallRuntime(RuntimeFn::AddGeneric, vec![lhs, rhs]),
        Some(fs),
    );
    // Keep `lhs` live across the call so it must occupy a user stack map slot.
    builder.emit_void(Op::GuardInt32(lhs), Some(fs));
    builder.emit_void(Op::GuardInt32(res), Some(fs));
    let lhs_i32 = builder.emit_val(Op::UnboxInt32(lhs), None);
    let res_i32 = builder.emit_val(Op::UnboxInt32(res), None);
    let total = builder.emit_val(Op::AddI32(lhs_i32, res_i32, OnOverflow::Wrap), None);
    let boxed = builder.emit_val(Op::BoxInt32(total), None);
    builder.terminate(Terminator::Return(boxed));

    let out = lower_and_compile(&builder.finish(), &LowerOptions::default())
        .expect("compile runtime call");
    assert!(
        out.compiled
            .safepoints
            .iter()
            .any(|(_, offsets, _)| !offsets.is_empty()),
        "expected non-empty user stack map for live tagged param across CallRuntime"
    );

    let exec = ExecCode::from_bytes(&out.compiled.code);
    let table = make_runtime_table();
    let mut deopt_buf = [0u64; 4];
    let mut invalidated = 0u8;
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        deopt_buf: deopt_buf.as_mut_ptr() as usize,
        code_invalidated: ptr::from_mut(&mut invalidated) as usize,
        ..JitContext::default()
    };
    let args = [
        RawValue::from_i32(10).to_bits(),
        RawValue::from_i32(7).to_bits(),
    ];

    // 1. Normal call: a + (a + c) = 10 + 17 = 27.
    ADD_MODE.with(|m| m.set(0));
    let (s_ok, r_ok) = exec.call(&mut jcx, &args);
    assert_eq!(s_ok, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(r_ok).as_i32(), Some(27));

    // 2. Pending exception flag raised during runtime call.
    ADD_MODE.with(|m| m.set(1));
    let (s_exc, _) = exec.call(&mut jcx, &args);
    assert_eq!(s_exc, Status::Exception as u32);
    jcx.pending_exception = 0;

    // 3. Code invalidation flag raised during runtime call triggers lazy deopt.
    ADD_MODE.with(|m| m.set(2));
    let (s_inv, _) = exec.call(&mut jcx, &args);
    assert_eq!(s_inv, Status::Deopt as u32);
    assert_eq!(DEOPT_CALLS.with(Cell::get), 1);
    let layout = &out.deopt_layouts[LAST_DEOPT_ID.with(Cell::get) as usize];
    assert_eq!(layout.reason, DeoptReason::Invalidated);
    assert_eq!(layout.value_reprs, vec![Repr::Tagged, Repr::Tagged]);
    assert_eq!(deopt_buf[0], args[0]);
    assert_eq!(deopt_buf[1], args[1]);
}

fn count_mir_ops(func: &Func, pred: impl Fn(&Op) -> bool) -> usize {
    func.blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| pred(&func.insts[iid].op))
        .count()
}

fn compile_pair(func: &Func) -> (LowerOutput, LowerOutput, Func) {
    let opts = LowerOptions::default();
    let unopt = lower_and_compile(func, &opts).expect("compile unoptimized MIR");
    let mut opt_func = func.clone();
    run_default_pipeline_checked(&mut opt_func).expect("optimize MIR");
    let opt = lower_and_compile(&opt_func, &opts).expect("compile optimized MIR");
    (unopt, opt, opt_func)
}

fn build_licm_loop_func() -> Func {
    let mut b = FuncBuilder::new();
    let (header, body, exit) = (b.create_block(), b.create_block(), b.create_block());
    let (obj, p_n) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs_entry = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(obj), FsValue::Value(p_n)],
        ..empty_fs(0)
    });
    b.emit_void(Op::GuardInt32(p_n), Some(fs_entry));
    let n = b.emit_val(Op::UnboxInt32(p_n), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let three = b.emit_val(Op::Const(ConstVal::Int32(3)), None);
    b.terminate(Terminator::Jump {
        target: header,
        args: vec![zero, zero],
    });

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, n), None);
    b.terminate(Terminator::Branch {
        cond,
        then_target: body,
        then_args: vec![],
        else_target: exit,
        else_args: vec![],
    });

    b.switch_to_block(body);
    let fs_loop = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(sum)],
        ..empty_fs(16)
    });
    b.emit_void(Op::GuardShape(obj, HeapRef::new(0)), Some(fs_loop));
    let field = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 8, Repr::Tagged), None);
    b.emit_void(Op::GuardInt32(field), Some(fs_loop));
    let f_i32 = b.emit_val(Op::UnboxInt32(field), None);
    let scaled = b.emit_val(Op::MulI32(f_i32, three, OnOverflow::Wrap), None);
    let next_sum = b.emit_val(Op::AddI32(sum, scaled, OnOverflow::Wrap), None);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Wrap), None);
    b.terminate(Terminator::Jump {
        target: header,
        args: vec![next_i, next_sum],
    });

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));
    b.finish()
}

#[test]
fn exec_opt_equiv_licm_loop_hoisting_and_shape_deopt() {
    reset_tls();
    let func = build_licm_loop_func();
    let (unopt, opt, opt_func) = compile_pair(&func);
    // GuardShape, LoadField, and MulI32 must be hoisted into entry block.
    let entry_insts = &opt_func.blocks[opt_func.entry].insts;
    assert!(
        entry_insts
            .iter()
            .any(|&i| matches!(opt_func.insts[i].op, Op::GuardShape(_, _)))
    );
    assert!(
        entry_insts
            .iter()
            .any(|&i| matches!(opt_func.insts[i].op, Op::LoadField(_, _, 8, _)))
    );
    assert!(
        entry_insts
            .iter()
            .any(|&i| matches!(opt_func.insts[i].op, Op::MulI32(_, _, _)))
    );

    let (ex_u, ex_o) = (
        ExecCode::from_bytes(&unopt.compiled.code),
        ExecCode::from_bytes(&opt.compiled.code),
    );
    let table = make_runtime_table();
    let shape_ok = 0x0000_2222_3333_4440u64;
    let const_pool = [shape_ok];
    let mut obj_ok = [shape_ok, RawValue::from_i32(7).to_bits(), 0, 0];
    let mut obj_bad = [
        0x0000_9999_8888_7770u64,
        RawValue::from_i32(7).to_bits(),
        0,
        0,
    ];
    let ok_val = RawValue::from_object_addr(obj_ok.as_mut_ptr() as usize).unwrap();
    let bad_val = RawValue::from_object_addr(obj_bad.as_mut_ptr() as usize).unwrap();

    let mut deopt_buf = [0u64; 8];
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        const_pool: const_pool.as_ptr() as usize,
        deopt_buf: deopt_buf.as_mut_ptr() as usize,
        ..JitContext::default()
    };

    let args_ok = [ok_val.to_bits(), RawValue::from_i32(10).to_bits()];
    let (su, ru) = ex_u.call(&mut jcx, &args_ok);
    let (so, ro) = ex_o.call(&mut jcx, &args_ok);
    assert_eq!((su, ru), (so, ro));
    assert_eq!(so, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ro).as_i32(), Some(210));

    let args_bad = [bad_val.to_bits(), RawValue::from_i32(5).to_bits()];
    let (unopt_deopt_status, _) = ex_u.call(&mut jcx, &args_bad);
    let reason_u = unopt.deopt_layouts[LAST_DEOPT_ID.with(Cell::get) as usize].reason;
    let (opt_deopt_status, _) = ex_o.call(&mut jcx, &args_bad);
    let reason_o = opt.deopt_layouts[LAST_DEOPT_ID.with(Cell::get) as usize].reason;
    assert_eq!(unopt_deopt_status, Status::Deopt as u32);
    assert_eq!(opt_deopt_status, Status::Deopt as u32);
    assert_eq!(reason_u, DeoptReason::ShapeMismatch);
    assert_eq!(reason_o, DeoptReason::ShapeMismatch);
}

#[repr(C, align(8))]
struct FakeArrayHeader {
    _header_words: [u64; 4],
    length: u32,
    _pad: u32,
}

#[repr(C, align(8))]
struct AlignedI32Buf([i32; 8]);

fn build_range_sum_func() -> Func {
    let mut b = FuncBuilder::new();
    let (header, body, exit) = (b.create_block(), b.create_block(), b.create_block());
    let (arr, elems) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let len = b.emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
    let zero = b.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    b.terminate(Terminator::Jump {
        target: header,
        args: vec![zero, zero],
    });

    let i = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    let sum = b.add_block_param(header, Repr::Int32, TypeSet::INT32);
    b.switch_to_block(header);
    let cond = b.emit_val(Op::CmpI32(IntCmp::Lt, i, len), None);
    b.terminate(Terminator::Branch {
        cond,
        then_target: body,
        then_args: vec![],
        else_target: exit,
        else_args: vec![],
    });

    b.switch_to_block(body);
    let fs_loop = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(i), FsValue::Value(sum)],
        ..empty_fs(20)
    });
    b.emit_void(Op::GuardBounds(i, len), Some(fs_loop));
    let elem = b.emit_val(Op::LoadTypedElement(elems, i, TypedArrayKind::Int32), None);
    let next_sum = b.emit_val(Op::AddI32(sum, elem, OnOverflow::Wrap), None);
    let next_i = b.emit_val(Op::AddI32(i, one, OnOverflow::Deopt), Some(fs_loop));
    b.terminate(Terminator::Jump {
        target: header,
        args: vec![next_i, next_sum],
    });

    b.switch_to_block(exit);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));
    b.finish()
}

#[test]
fn exec_opt_equiv_range_eliminates_bounds_and_overflow_checks() {
    reset_tls();
    let func = build_range_sum_func();
    let (unopt, opt, opt_func) = compile_pair(&func);
    assert_eq!(
        count_mir_ops(&opt_func, |op| matches!(op, Op::GuardBounds(_, _))),
        0
    );
    assert_eq!(
        count_mir_ops(&opt_func, |op| matches!(
            op,
            Op::AddI32(_, _, OnOverflow::Deopt)
        )),
        0
    );

    let (ex_u, ex_o) = (
        ExecCode::from_bytes(&unopt.compiled.code),
        ExecCode::from_bytes(&opt.compiled.code),
    );
    let table = make_runtime_table();
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        ..JitContext::default()
    };
    let mut elems = AlignedI32Buf([1, 2, 3, 4, 5, 6, 7, 8]);
    let elems_val = RawValue::from_object_addr(ptr::from_mut(&mut elems) as usize).unwrap();

    for len in [8u32, 3, 0] {
        let mut arr = FakeArrayHeader {
            _header_words: [0; 4],
            length: len,
            _pad: 0,
        };
        let arr_val = RawValue::from_object_addr(ptr::from_mut(&mut arr) as usize).unwrap();
        let args = [arr_val.to_bits(), elems_val.to_bits()];
        let (su, ru) = ex_u.call(&mut jcx, &args);
        let (so, ro) = ex_o.call(&mut jcx, &args);
        assert_eq!((su, ru), (so, ro));
        assert_eq!(so, Status::Ok as u32);
        let expected = i32::try_from((len * (len + 1)) / 2).unwrap();
        assert_eq!(RawValue::from_bits(ro).as_i32(), Some(expected));
    }
    assert_eq!(DEOPT_CALLS.with(Cell::get), 0);
}

fn build_sra_point_func() -> Func {
    let mut b = FuncBuilder::new();
    let (p0, p1) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
    );
    let fs_entry = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(0)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs_entry));
    b.emit_void(Op::GuardInt32(p1), Some(fs_entry));

    let obj = b.emit_val(Op::Allocate(HeapRef::new(0), 4), Some(fs_entry));
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 8, p0, false), None);
    b.emit_void(Op::StoreField(obj, FieldKind::Fixed, 16, p1, false), None);
    let fs_obj = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(obj)],
        ..empty_fs(12)
    });
    b.emit_void(Op::GuardShape(obj, HeapRef::new(0)), Some(fs_obj));
    let lx = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 8, Repr::Tagged), None);
    let ly = b.emit_val(Op::LoadField(obj, FieldKind::Fixed, 16, Repr::Tagged), None);
    let x = b.emit_val(Op::UnboxInt32(lx), None);
    let y = b.emit_val(Op::UnboxInt32(ly), None);
    let sum = b.emit_val(Op::AddI32(x, y, OnOverflow::Deopt), Some(fs_obj));
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));
    b.finish()
}

#[test]
fn exec_opt_equiv_escape_sra_eliminates_allocation_and_materializes_deopt() {
    reset_tls();
    let func = build_sra_point_func();
    let (unopt, opt, opt_func) = compile_pair(&func);
    assert_eq!(
        count_mir_ops(&opt_func, |op| matches!(op, Op::Allocate(_, _))),
        0
    );
    assert_eq!(
        count_mir_ops(&opt_func, |op| matches!(op, Op::GuardShape(_, _))),
        0
    );
    assert_eq!(opt_func.allocations.len(), 1);

    let (ex_u, ex_o) = (
        ExecCode::from_bytes(&unopt.compiled.code),
        ExecCode::from_bytes(&opt.compiled.code),
    );
    let table = make_runtime_table();
    let shape_word = 0x0000_5555_6666_7770u64;
    let const_pool = [shape_word];
    let mut bump_mem = [0u64; 16];
    let bump_base = bump_mem.as_mut_ptr() as usize;
    let mut deopt_buf = [0u64; 8];
    let mut jcx = JitContext {
        bump: Bump {
            cursor: bump_base,
            limit: bump_base + 128,
        },
        runtime_table: table.as_ptr() as usize,
        const_pool: const_pool.as_ptr() as usize,
        deopt_buf: deopt_buf.as_mut_ptr() as usize,
        ..JitContext::default()
    };

    // Normal execution: unopt bumps 32 bytes, opt consumes 0 heap bytes, identical result 42.
    let args_ok = [
        RawValue::from_i32(15).to_bits(),
        RawValue::from_i32(27).to_bits(),
    ];
    let (su, ru) = ex_u.call(&mut jcx, &args_ok);
    assert_eq!(jcx.bump.cursor, bump_base + 32);
    let cursor_before_opt = jcx.bump.cursor;
    let (so, ro) = ex_o.call(&mut jcx, &args_ok);
    assert_eq!(jcx.bump.cursor, cursor_before_opt);
    assert_eq!((su, ru), (so, ro));
    assert_eq!(so, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ro).as_i32(), Some(42));

    // Overflow deopt: both deopt with Overflow; opt spills materialized fields [p0, p1].
    let args_ov = [
        RawValue::from_i32(i32::MAX).to_bits(),
        RawValue::from_i32(1).to_bits(),
    ];
    let (unopt_deopt_status, _) = ex_u.call(&mut jcx, &args_ov);
    assert_eq!(unopt_deopt_status, Status::Deopt as u32);
    let (opt_deopt_status, _) = ex_o.call(&mut jcx, &args_ov);
    assert_eq!(opt_deopt_status, Status::Deopt as u32);
    let opt_layout = &opt.deopt_layouts[LAST_DEOPT_ID.with(Cell::get) as usize];
    assert_eq!(opt_layout.reason, DeoptReason::Overflow);
    assert_eq!(opt_layout.value_reprs, vec![Repr::Tagged, Repr::Tagged]);
    assert_eq!(deopt_buf[0], args_ov[0]);
    assert_eq!(deopt_buf[1], args_ov[1]);
}

#[test]
fn exec_opt_equiv_intra_block_forwarding_and_dse_memory_side_effects() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let (target, v1, v2) = (
        b.emit_val(Op::Param(0), None),
        b.emit_val(Op::Param(1), None),
        b.emit_val(Op::Param(2), None),
    );
    let fs = b.create_frame_state(FrameState {
        args: vec![FsValue::Value(v1), FsValue::Value(v2)],
        ..empty_fs(0)
    });
    b.emit_void(Op::GuardInt32(v1), Some(fs));
    b.emit_void(Op::GuardInt32(v2), Some(fs));
    // Dead first store after r1 is forwarded to v1; second store remains and forwards to r2.
    b.emit_void(Op::StoreField(target, FieldKind::Fixed, 8, v1, false), None);
    let r1 = b.emit_val(
        Op::LoadField(target, FieldKind::Fixed, 8, Repr::Tagged),
        None,
    );
    b.emit_void(Op::StoreField(target, FieldKind::Fixed, 8, v2, false), None);
    let r2 = b.emit_val(
        Op::LoadField(target, FieldKind::Fixed, 8, Repr::Tagged),
        None,
    );
    let u1 = b.emit_val(Op::UnboxInt32(r1), None);
    let u2 = b.emit_val(Op::UnboxInt32(r2), None);
    let sum = b.emit_val(Op::AddI32(u1, u2, OnOverflow::Wrap), None);
    let out = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(out));

    let func = b.finish();
    let (unopt, opt, opt_func) = compile_pair(&func);
    assert_eq!(
        count_mir_ops(&opt_func, |op| matches!(op, Op::LoadField(_, _, _, _))),
        0
    );
    assert_eq!(
        count_mir_ops(&opt_func, |op| matches!(op, Op::StoreField(_, _, _, _, _))),
        1
    );

    let (ex_u, ex_o) = (
        ExecCode::from_bytes(&unopt.compiled.code),
        ExecCode::from_bytes(&opt.compiled.code),
    );
    let table = make_runtime_table();
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        ..JitContext::default()
    };
    let (mut mem_u, mut mem_o) = ([0u64; 4], [0u64; 4]);
    let obj_u = RawValue::from_object_addr(mem_u.as_mut_ptr() as usize).unwrap();
    let obj_o = RawValue::from_object_addr(mem_o.as_mut_ptr() as usize).unwrap();
    let (a1, a2) = (
        RawValue::from_i32(10).to_bits(),
        RawValue::from_i32(32).to_bits(),
    );

    let (su, ru) = ex_u.call(&mut jcx, &[obj_u.to_bits(), a1, a2]);
    let (so, ro) = ex_o.call(&mut jcx, &[obj_o.to_bits(), a1, a2]);
    assert_eq!((su, ru), (so, ro));
    assert_eq!(so, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ro).as_i32(), Some(42));
    assert_eq!(mem_u, mem_o);
    assert_eq!(mem_o[1], a2);
}

#[test]
fn exec_call_self_fib_and_guard_not_rc() {
    reset_tls();
    // Build recursive fib(n) using Op::CallSelf.
    let mut b = FuncBuilder::new();
    let (base_bb, rec_bb) = (b.create_block(), b.create_block());
    let p0 = b.emit_val(Op::Param(0), None);
    let fs = b.create_frame_state(FrameState {
        function: FunctionRef::new(0),
        bytecode_offset: 0,
        outer: None,
        this: FsValue::Undefined,
        args: vec![FsValue::Value(p0)],
        registers: vec![],
        context: FsValue::Undefined,
        after_call: None,
    });
    b.emit_void(Op::GuardNotRc(p0), Some(fs));
    b.emit_void(Op::GuardInt32(p0), Some(fs));
    let n = b.emit_val(Op::UnboxInt32(p0), None);
    let two = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let is_base = b.emit_val(Op::CmpI32(IntCmp::Lt, n, two), None);
    b.terminate(Terminator::Branch {
        cond: is_base,
        then_target: base_bb,
        then_args: vec![],
        else_target: rec_bb,
        else_args: vec![],
    });

    b.switch_to_block(base_bb);
    b.terminate(Terminator::Return(p0));

    b.switch_to_block(rec_bb);
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let n1 = b.emit_val(Op::SubI32(n, one, OnOverflow::Deopt), Some(fs));
    let n2 = b.emit_val(Op::SubI32(n, two, OnOverflow::Deopt), Some(fs));
    let bn1 = b.emit_val(Op::BoxInt32(n1), None);
    let bn2 = b.emit_val(Op::BoxInt32(n2), None);
    let r1 = b.emit_val(Op::CallSelf(vec![bn1]), Some(fs));
    let r2 = b.emit_val(Op::CallSelf(vec![bn2]), Some(fs));
    b.emit_void(Op::GuardInt32(r1), Some(fs));
    b.emit_void(Op::GuardInt32(r2), Some(fs));
    let u1 = b.emit_val(Op::UnboxInt32(r1), None);
    let u2 = b.emit_val(Op::UnboxInt32(r2), None);
    let sum = b.emit_val(Op::AddI32(u1, u2, OnOverflow::Deopt), Some(fs));
    let boxed = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(boxed));

    let mut func = b.finish();
    boa_mir::pass::run_default_pipeline(&mut func).expect("pipeline");
    let out = lower_and_compile(&func, &LowerOptions::default()).expect("compile fib");
    let exec = ExecCode::from_bytes(&out.compiled.code);
    let table = make_runtime_table();
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        self_entry: exec.ptr() as usize,
        ..JitContext::default()
    };

    let (st, ret) = exec.call(&mut jcx, &[RawValue::from_i32(15).to_bits()]);
    assert_eq!(st, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret).as_i32(), Some(610));
    assert_eq!(jcx.self_depth, 0);

    // String tag triggers GuardNotRc deopt.
    let str_val = RawValue::from_string_addr(0x0000_0010_0000).unwrap();
    let (st_rc, _) = exec.call(&mut jcx, &[str_val.to_bits()]);
    assert_eq!(st_rc, Status::Deopt as u32);
}

#[test]
fn exec_test_shape() {
    reset_tls();
    let mut shape_ord = [0u8; 96];
    shape_ord[SHAPE_INSTANCE_TYPE_OFFSET] = InstanceType::Ordinary as u8;
    let mut shape_host = [0u8; 96];
    shape_host[SHAPE_INSTANCE_TYPE_OFFSET] = InstanceType::Host as u8;

    let mut obj_a = [0u64; 4];
    obj_a[0] = (shape_ord.as_ptr() as u64) | 0x4;
    let mut obj_host = [0u64; 4];
    obj_host[0] = (shape_host.as_ptr() as u64) | 0x4;

    let shape_ord_raw = RawValue::from_object_addr(shape_ord.as_ptr() as usize).unwrap();
    let obj_a_raw = RawValue::from_object_addr(obj_a.as_ptr() as usize).unwrap();
    let obj_host_raw = RawValue::from_object_addr(obj_host.as_ptr() as usize).unwrap();
    let const_pool = [shape_ord_raw.to_bits()];

    let mut b = FuncBuilder::new();
    let (t_bb, f_bb) = (b.create_block(), b.create_block());
    let p0 = b.emit_val(Op::Param(0), None);
    let hit = b.emit_val(Op::TestShape(p0, HeapRef::new(0)), None);
    b.terminate(Terminator::Branch {
        cond: hit,
        then_target: t_bb,
        then_args: vec![],
        else_target: f_bb,
        else_args: vec![],
    });
    b.switch_to_block(t_bb);
    let c1 = b.emit_val(Op::Const(ConstVal::Raw(RawValue::from_i32(1))), None);
    b.terminate(Terminator::Return(c1));
    b.switch_to_block(f_bb);
    let c0 = b.emit_val(Op::Const(ConstVal::Raw(RawValue::from_i32(0))), None);
    b.terminate(Terminator::Return(c0));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile test_shape");
    let exec = ExecCode::from_bytes(&out.compiled.code);
    let table = make_runtime_table();
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        const_pool: const_pool.as_ptr() as usize,
        ..JitContext::default()
    };
    assert_eq!(
        exec.call(&mut jcx, &[obj_a_raw.to_bits()]),
        (Status::Ok as u32, RawValue::from_i32(1).to_bits())
    );
    assert_eq!(
        exec.call(&mut jcx, &[obj_host_raw.to_bits()]),
        (Status::Ok as u32, RawValue::from_i32(0).to_bits())
    );
    assert_eq!(
        exec.call(&mut jcx, &[RawValue::NULL.to_bits()]),
        (Status::Ok as u32, RawValue::from_i32(0).to_bits())
    );
}

#[test]
fn exec_to_bool() {
    reset_tls();
    let mut shape_ord = [0u8; 96];
    shape_ord[SHAPE_INSTANCE_TYPE_OFFSET] = InstanceType::Ordinary as u8;
    let mut shape_host = [0u8; 96];
    shape_host[SHAPE_INSTANCE_TYPE_OFFSET] = InstanceType::Host as u8;

    let mut obj_a = [0u64; 4];
    obj_a[0] = (shape_ord.as_ptr() as u64) | 0x4;
    let mut obj_host = [0u64; 4];
    obj_host[0] = (shape_host.as_ptr() as u64) | 0x4;
    let obj_a_raw = RawValue::from_object_addr(obj_a.as_ptr() as usize).unwrap();
    let obj_host_raw = RawValue::from_object_addr(obj_host.as_ptr() as usize).unwrap();

    let mut b2 = FuncBuilder::new();
    let (tb, fb) = (b2.create_block(), b2.create_block());
    let arg = b2.emit_val(Op::Param(0), None);
    let fs = b2.create_frame_state(empty_fs(0));
    let tb_val = b2.emit_val(Op::ToBool(arg), Some(fs));
    b2.terminate(Terminator::Branch {
        cond: tb_val,
        then_target: tb,
        then_args: vec![],
        else_target: fb,
        else_args: vec![],
    });
    b2.switch_to_block(tb);
    let t_ret = b2.emit_val(Op::Const(ConstVal::Raw(RawValue::TRUE)), None);
    b2.terminate(Terminator::Return(t_ret));
    b2.switch_to_block(fb);
    let f_ret = b2.emit_val(Op::Const(ConstVal::Raw(RawValue::FALSE)), None);
    b2.terminate(Terminator::Return(f_ret));

    let out2 = lower_and_compile(&b2.finish(), &LowerOptions::default()).expect("compile to_bool");
    let exec2 = ExecCode::from_bytes(&out2.compiled.code);
    let table = make_runtime_table();
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        ..JitContext::default()
    };
    let cases = [
        (RawValue::TRUE.to_bits(), true),
        (RawValue::FALSE.to_bits(), false),
        (RawValue::NULL.to_bits(), false),
        (RawValue::UNDEFINED.to_bits(), false),
        (RawValue::from_i32(0).to_bits(), false),
        (RawValue::from_i32(-7).to_bits(), true),
        (0.0f64.to_bits(), false),
        ((-0.0f64).to_bits(), false),
        (CANONICAL_NAN, false),
        (3.5f64.to_bits(), true),
        ((-0.25f64).to_bits(), true),
        (obj_a_raw.to_bits(), true),
    ];
    for (input, expected) in cases {
        let (st, ret) = exec2.call(&mut jcx, &[input]);
        assert_eq!(st, Status::Ok as u32, "unexpected deopt for {input:#x}");
        assert_eq!(
            RawValue::from_bits(ret).as_bool(),
            Some(expected),
            "wrong ToBool for {input:#x}"
        );
    }
    assert_eq!(
        exec2.call(&mut jcx, &[obj_host_raw.to_bits()]).0,
        Status::Deopt as u32
    );
    let empty_str_vtable = [0u8; 64];
    let mut nonempty_str_vtable = [0u8; 64];
    nonempty_str_vtable[boa_jit_abi::JS_STRING_LEN_OFFSET..boa_jit_abi::JS_STRING_LEN_OFFSET + 8]
        .copy_from_slice(&5u64.to_le_bytes());
    let empty_str_raw = RawValue::from_string_addr(empty_str_vtable.as_ptr() as usize).unwrap();
    let nonempty_str_raw =
        RawValue::from_string_addr(nonempty_str_vtable.as_ptr() as usize).unwrap();
    let (st_empty, ret_empty) = exec2.call(&mut jcx, &[empty_str_raw.to_bits()]);
    assert_eq!(st_empty, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret_empty).as_bool(), Some(false));
    let (st_nonempty, ret_nonempty) = exec2.call(&mut jcx, &[nonempty_str_raw.to_bits()]);
    assert_eq!(st_nonempty, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret_nonempty).as_bool(), Some(true));

    let bigint_raw = boa_jit_abi::BIGINT_TAG | 0x0000_0020_0000;
    assert_eq!(exec2.call(&mut jcx, &[bigint_raw]).0, Status::Deopt as u32);
}

#[repr(C)]
struct SafepointTestExec {
    jcx: JitContext,
    ret_pc: usize,
    caller_sp: usize,
    code_base: usize,
    expected_a: u64,
    expected_b: u64,
    safepoints_ptr: *const (u32, Box<[u32]>, Option<boa_mir::FsId>),
    safepoints_len: usize,
    found_a: bool,
    found_b: bool,
    mode: u8,
}

extern "C" fn rt_call_generic_safepoint_test(
    jcx: *mut JitContext,
    callee: u64,
    recv: u64,
    args_ptr: *const u64,
    arg_count: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset 0 of `SafepointTestExec`.
    let te = unsafe { &mut *jcx.cast::<SafepointTestExec>() };
    assert_eq!(arg_count, 2);
    let count = usize::try_from(arg_count).expect("arg_count fits usize");
    // SAFETY: `args_ptr` points to 2 contiguous `u64` stack arguments.
    let vals = unsafe { std::slice::from_raw_parts(args_ptr, count) };
    assert_eq!(callee, RawValue::from_i32(77).to_bits());
    assert_eq!(recv, RawValue::from_i32(88).to_bits());
    assert_eq!(vals[0], RawValue::from_i32(10).to_bits());
    assert_eq!(vals[1], RawValue::from_i32(20).to_bits());

    // Inspect Cranelift `user_stack_maps` using trampoline-captured `(ret_pc, caller_sp)`.
    let rel_pc = u32::try_from(te.ret_pc - te.code_base).expect("rel_pc fits u32");
    // SAFETY: `safepoints_ptr` lives on the test stack for the entire call.
    let sps = unsafe { std::slice::from_raw_parts(te.safepoints_ptr, te.safepoints_len) };
    let (_, offsets, _) = sps
        .iter()
        .find(|(off, _, _)| *off == rel_pc)
        .expect("matching Cranelift user_stack_map entry at ret_pc");
    for &slot_off in offsets {
        // SAFETY: `caller_sp + slot_off` is a live 8-byte stackmap slot in caller's frame.
        let val = unsafe { *((te.caller_sp + slot_off as usize) as *const u64) };
        if val == te.expected_a {
            te.found_a = true;
        }
        if val == te.expected_b {
            te.found_b = true;
        }
    }

    if te.mode == 1 {
        te.jcx.pending_exception = 1;
        return RawValue::UNDEFINED.to_bits();
    }
    if te.mode == 2 {
        // SAFETY: `code_invalidated` points to test's live `u8`.
        unsafe { *(te.jcx.code_invalidated as *mut u8) = 1 };
    }
    RawValue::from_i32(123).to_bits()
}

#[cfg(target_arch = "x86_64")]
fn build_test_safepoint_trampoline() -> ExecCode {
    let off_pc = u32::try_from(core::mem::offset_of!(SafepointTestExec, ret_pc)).unwrap();
    let off_sp = u32::try_from(core::mem::offset_of!(SafepointTestExec, caller_sp)).unwrap();
    let target = rt_call_generic_safepoint_test as *const () as usize as u64;
    let mut code = Vec::with_capacity(48);
    // mov rax, [rsp]
    code.extend_from_slice(&[0x48, 0x8B, 0x04, 0x24]);
    // mov [arg0 + off_pc], rax  (Win64: rcx=0x81, SysV: rdi=0x87)
    #[cfg(windows)]
    code.extend_from_slice(&[0x48, 0x89, 0x81]);
    #[cfg(not(windows))]
    code.extend_from_slice(&[0x48, 0x89, 0x87]);
    code.extend_from_slice(&off_pc.to_le_bytes());
    // lea rax, [rsp + 8]
    code.extend_from_slice(&[0x48, 0x8D, 0x44, 0x24, 0x08]);
    // mov [arg0 + off_sp], rax
    #[cfg(windows)]
    code.extend_from_slice(&[0x48, 0x89, 0x81]);
    #[cfg(not(windows))]
    code.extend_from_slice(&[0x48, 0x89, 0x87]);
    code.extend_from_slice(&off_sp.to_le_bytes());
    // mov rax, imm64; jmp rax
    code.extend_from_slice(&[0x48, 0xB8]);
    code.extend_from_slice(&target.to_le_bytes());
    code.extend_from_slice(&[0xFF, 0xE0]);
    ExecCode::from_bytes(&code)
}

#[cfg(target_arch = "aarch64")]
fn build_test_safepoint_trampoline() -> ExecCode {
    use boa_masm::Assembler;
    use boa_masm::aarch64::{AArch64, Gpr, Mem};

    let off_pc = i32::try_from(core::mem::offset_of!(SafepointTestExec, ret_pc)).unwrap();
    let off_sp = i32::try_from(core::mem::offset_of!(SafepointTestExec, caller_sp)).unwrap();
    let target = rt_call_generic_safepoint_test as *const () as usize as u64;

    let mut asm = Assembler::<AArch64>::with_capacity(32);
    asm.str(Gpr::X30, Mem::disp(Gpr::X0, off_pc));
    asm.mov_rr(Gpr::X16, Gpr::Sp);
    asm.str(Gpr::X16, Mem::disp(Gpr::X0, off_sp));
    asm.mov_imm64(Gpr::X16, target);
    asm.br(Gpr::X16);
    ExecCode::from_bytes(&asm.finish().unwrap())
}

#[test]
fn exec_generic_call_fixed_abi_after_call_deopt_and_safepoint_stackmap() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let p2 = b.emit_val(Op::Param(2), None);
    let p3 = b.emit_val(Op::Param(3), None);
    let a0 = b.emit_val(Op::Const(ConstVal::Raw(RawValue::from_i32(10))), None);
    let a1 = b.emit_val(Op::Const(ConstVal::Raw(RawValue::from_i32(20))), None);
    let fs_after = b.create_frame_state(FrameState {
        function: FunctionRef::new(0),
        bytecode_offset: 42,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers: vec![FsValue::Value(p0), FsValue::Value(p1)],
        context: FsValue::Undefined,
        after_call: Some(Reg::new(1)),
    });
    let call_res = b.emit_val(
        Op::CallJs(CallTarget::Dynamic(p2), p3, vec![a0, a1]),
        Some(fs_after),
    );
    let fs_post = b.create_frame_state(empty_fs(42));
    b.emit_void(Op::GuardInt32(p0), Some(fs_post));
    b.emit_void(Op::GuardInt32(p1), Some(fs_post));
    b.emit_void(Op::GuardInt32(call_res), Some(fs_post));
    let u0 = b.emit_val(Op::UnboxInt32(p0), None);
    let u1 = b.emit_val(Op::UnboxInt32(p1), None);
    let ur = b.emit_val(Op::UnboxInt32(call_res), None);
    let s1 = b.emit_val(Op::AddI32(u0, u1, OnOverflow::Wrap), None);
    let s2 = b.emit_val(Op::AddI32(s1, ur, OnOverflow::Wrap), None);
    let boxed = b.emit_val(Op::BoxInt32(s2), None);
    b.terminate(Terminator::Return(boxed));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile call_js");
    let exec = ExecCode::from_bytes(&out.compiled.code);
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let tramp = build_test_safepoint_trampoline();

    let mut table = make_runtime_table();
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        table[RuntimeFn::CallGeneric.index()] = tramp.ptr();
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        table[RuntimeFn::CallGeneric.index()] = rt_call_generic_safepoint_test as *const u8;
    }

    let mut deopt_buf = [0u64; 8];
    let mut inv_flag = 0u8;
    let a_bits = RawValue::from_i32(1000).to_bits();
    let b_bits = RawValue::from_i32(2000).to_bits();
    let callee_bits = RawValue::from_i32(77).to_bits();
    let recv_bits = RawValue::from_i32(88).to_bits();

    let mut te = SafepointTestExec {
        jcx: JitContext {
            runtime_table: table.as_ptr() as usize,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            code_invalidated: ptr::from_mut(&mut inv_flag) as usize,
            ..JitContext::default()
        },
        ret_pc: 0,
        caller_sp: 0,
        code_base: exec.ptr() as usize,
        expected_a: a_bits,
        expected_b: b_bits,
        safepoints_ptr: out.compiled.safepoints.as_ptr(),
        safepoints_len: out.compiled.safepoints.len(),
        found_a: false,
        found_b: false,
        mode: 0,
    };

    let (st, ret) = exec.call(&mut te.jcx, &[a_bits, b_bits, callee_bits, recv_bits]);
    assert_eq!(st, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(ret).as_i32(), Some(3123));
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        assert!(te.found_a, "stackmap must report live Tagged p0");
        assert!(te.found_b, "stackmap must report live Tagged p1");
    }

    te.mode = 1;
    let (st_exc, _) = exec.call(&mut te.jcx, &[a_bits, b_bits, callee_bits, recv_bits]);
    assert_eq!(st_exc, Status::Exception as u32);
    te.jcx.pending_exception = 0;

    te.mode = 2;
    deopt_buf.fill(0);
    let (st_deopt, _) = exec.call(&mut te.jcx, &[a_bits, b_bits, callee_bits, recv_bits]);
    assert_eq!(st_deopt, Status::Deopt as u32);
    assert_eq!(deopt_buf[0], a_bits);
    assert_eq!(deopt_buf[1], b_bits);
    assert_eq!(deopt_buf[2], RawValue::from_i32(123).to_bits());
}

#[test]
fn exec_fast_self_recursion_fib_closure_guard_overflow_and_depth_limit() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let base_bb = b.create_block();
    let rec_bb = b.create_block();

    let p0 = b.emit_val(Op::Param(0), None);
    let env = b.emit_val(Op::Param(14), None);
    let fs_entry = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0)],
        ..empty_fs(0)
    });
    b.emit_void(Op::GuardInt32(p0), Some(fs_entry));
    let n = b.emit_val(Op::UnboxInt32(p0), None);
    let two = b.emit_val(Op::Const(ConstVal::Int32(2)), None);
    let is_base = b.emit_val(Op::CmpI32(IntCmp::Lt, n, two), None);
    b.terminate(Terminator::Branch {
        cond: is_base,
        then_target: base_bb,
        then_args: Vec::new(),
        else_target: rec_bb,
        else_args: Vec::new(),
    });

    b.switch_to_block(base_bb);
    let base_ret = b.emit_val(Op::BoxInt32(n), None);
    b.terminate(Terminator::Return(base_ret));

    b.switch_to_block(rec_bb);
    let callee = b.emit_val(Op::LoadField(env, FieldKind::Fixed, 24, Repr::Tagged), None);
    b.emit_void(Op::GuardFunction(callee, HeapRef::new(0)), Some(fs_entry));
    let one = b.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
    let n1 = b.emit_val(Op::SubI32(n, one, OnOverflow::Deopt), Some(fs_entry));
    let n1_b = b.emit_val(Op::BoxInt32(n1), None);
    let mut args1 = vec![undef; 15];
    args1[0] = n1_b;
    args1[14] = env;
    let r1 = b.emit_val(Op::CallSelf(args1), Some(fs_entry));
    b.emit_void(Op::GuardInt32(r1), Some(fs_entry));
    let u1 = b.emit_val(Op::UnboxInt32(r1), None);

    let n2 = b.emit_val(Op::SubI32(n, two, OnOverflow::Deopt), Some(fs_entry));
    let n2_b = b.emit_val(Op::BoxInt32(n2), None);
    let mut args2 = vec![undef; 15];
    args2[0] = n2_b;
    args2[14] = env;
    let r2 = b.emit_val(Op::CallSelf(args2), Some(fs_entry));
    b.emit_void(Op::GuardInt32(r2), Some(fs_entry));
    let u2 = b.emit_val(Op::UnboxInt32(r2), None);

    let sum = b.emit_val(Op::AddI32(u1, u2, OnOverflow::Deopt), Some(fs_entry));
    let ret = b.emit_val(Op::BoxInt32(sum), None);
    b.terminate(Terminator::Return(ret));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile fast_self");
    let exec = ExecCode::from_bytes(&out.compiled.code);

    let fake_fn = RawValue::from_object_addr(0x0000_0000_1234_5670)
        .unwrap()
        .to_bits();
    let mut env_cell = [0u64; 4];
    env_cell[3] = fake_fn; // offset 24
    let env_raw = RawValue::from_object_addr(env_cell.as_mut_ptr() as usize)
        .unwrap()
        .to_bits();
    let const_pool = [fake_fn];
    let table = make_runtime_table();
    let mut deopt_buf = [0u64; 4];
    let mut jcx = JitContext {
        runtime_table: table.as_ptr() as usize,
        const_pool: const_pool.as_ptr() as usize,
        deopt_buf: deopt_buf.as_mut_ptr() as usize,
        self_entry: 0, // Must work with direct PC-relative call rel32 without self_entry.
        self_depth: 0,
        ..JitContext::default()
    };

    let mut args = [boa_jit_abi::UNDEFINED_BITS; 15];
    args[0] = RawValue::from_i32(20).to_bits();
    args[14] = env_raw;
    let (st, res) = exec.call(&mut jcx, &args);
    assert_eq!(st, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(res).as_i32(), Some(6765));

    // Non-Int32 argument deoptimizes cleanly preserving the exact Float64 payload.
    let f_bits = RawValue::from_f64(1.5).to_bits();
    args[0] = f_bits;
    deopt_buf.fill(0);
    let (st_f, _) = exec.call(&mut jcx, &args);
    assert_eq!(st_f, Status::Deopt as u32);
    assert_eq!(deopt_buf[0], f_bits);

    // Depth-limit breach deoptimizes cleanly.
    args[0] = RawValue::from_i32(5).to_bits();
    jcx.self_depth = boa_jit_abi::MAX_T2_SELF_RECURSION - 2;
    let (st_d, _) = exec.call(&mut jcx, &args);
    assert_eq!(st_d, Status::Deopt as u32);
    jcx.self_depth = 0;

    // Int32 overflow inside recursion (`add` overflows immediately on `n = -1`? No, test `n = -2147483648` -> `SubI32(n, 1)` underflows!).
    args[0] = RawValue::from_i32(i32::MIN).to_bits();
    deopt_buf.fill(0);
    // `n = i32::MIN < 2` takes base branch and returns `i32::MIN` cleanly without overflow.
    let (st_min, res_min) = exec.call(&mut jcx, &args);
    assert_eq!(st_min, Status::Ok as u32);
    assert_eq!(RawValue::from_bits(res_min).as_i32(), Some(i32::MIN));

    // Mutated closure binding fails hoisted GuardFunction and deoptimizes cleanly.
    args[0] = RawValue::from_i32(5).to_bits();
    unsafe {
        ptr::write_volatile(
            env_cell.as_mut_ptr().add(3),
            RawValue::from_object_addr(0x0000_0000_2222_2220)
                .unwrap()
                .to_bits(),
        );
    }
    let (st_fn, _) = exec.call(&mut jcx, &args);
    assert_eq!(st_fn, Status::Deopt as u32);

    // Separate small recursive doubler `f(n) = n <= 0 ? (i32::MAX / 2 + 10) : f(n - 1) + f(n - 1)`
    // that overflows `AddI32(..., OnOverflow::Deopt)` at depth 1 in nanoseconds.
    let mut b2 = FuncBuilder::new();
    let base2 = b2.create_block();
    let rec2 = b2.create_block();
    let q0 = b2.emit_val(Op::Param(0), None);
    let fs2 = b2.create_frame_state(FrameState {
        registers: vec![FsValue::Value(q0)],
        ..empty_fs(0)
    });
    b2.emit_void(Op::GuardInt32(q0), Some(fs2));
    let qn = b2.emit_val(Op::UnboxInt32(q0), None);
    let zero2 = b2.emit_val(Op::Const(ConstVal::Int32(0)), None);
    let le0 = b2.emit_val(Op::CmpI32(IntCmp::Le, qn, zero2), None);
    b2.terminate(Terminator::Branch {
        cond: le0,
        then_target: base2,
        then_args: Vec::new(),
        else_target: rec2,
        else_args: Vec::new(),
    });
    b2.switch_to_block(base2);
    let big = b2.emit_val(Op::Const(ConstVal::Int32(i32::MAX / 2 + 10)), None);
    let big_b = b2.emit_val(Op::BoxInt32(big), None);
    b2.terminate(Terminator::Return(big_b));
    b2.switch_to_block(rec2);
    let one2 = b2.emit_val(Op::Const(ConstVal::Int32(1)), None);
    let qn1 = b2.emit_val(Op::SubI32(qn, one2, OnOverflow::Deopt), Some(fs2));
    let qn1_b = b2.emit_val(Op::BoxInt32(qn1), None);
    let qr = b2.emit_val(Op::CallSelf(vec![qn1_b]), Some(fs2));
    b2.emit_void(Op::GuardInt32(qr), Some(fs2));
    let qu = b2.emit_val(Op::UnboxInt32(qr), None);
    let qsum = b2.emit_val(Op::AddI32(qu, qu, OnOverflow::Deopt), Some(fs2));
    let qret = b2.emit_val(Op::BoxInt32(qsum), None);
    b2.terminate(Terminator::Return(qret));

    let out2 = lower_and_compile(&b2.finish(), &LowerOptions::default()).expect("compile doubler");
    let exec2 = ExecCode::from_bytes(&out2.compiled.code);
    deopt_buf.fill(0);
    let arg_ov = [RawValue::from_i32(1).to_bits()];
    let (st_ov, _) = exec2.call(&mut jcx, &arg_ov);
    assert_eq!(st_ov, Status::Deopt as u32);
    assert_eq!(deopt_buf[0], arg_ov[0]);
}

#[test]
fn exec_o25_inline_short_latin1_concat_fast_paths() {
    reset_tls();
    let mut b = FuncBuilder::new();
    let p0 = b.emit_val(Op::Param(0), None);
    let p1 = b.emit_val(Op::Param(1), None);
    let fs = b.create_frame_state(FrameState {
        registers: vec![FsValue::Value(p0), FsValue::Value(p1)],
        ..empty_fs(0)
    });
    let res = b.emit_val(
        Op::CallRuntime(RuntimeFn::AddGeneric, vec![p0, p1]),
        Some(fs),
    );
    b.terminate(Terminator::Return(res));

    let out = lower_and_compile(&b.finish(), &LowerOptions::default()).expect("compile o25");
    let exec = ExecCode::from_bytes(&out.compiled.code);

    // Helper to build an 8-byte-aligned synthetic Latin-1 StringCell on the stack.
    let fake_shape_addr = 0x0000_0000_0012_3450u64;
    let make_cell = |bytes: &[u8], flags: u32, hdr_low_bits: u64| -> [u64; 4] {
        let mut cell = [0u64; 4];
        cell[0] = fake_shape_addr | hdr_low_bits;
        cell[1] = u64::from(bytes.len() as u32) | (u64::from(flags) << 32);
        let mut dst = [0u8; 16];
        dst[..bytes.len()].copy_from_slice(bytes);
        cell[2] = u64::from_le_bytes(dst[0..8].try_into().unwrap());
        cell[3] = u64::from_le_bytes(dst[8..16].try_into().unwrap());
        cell
    };

    let read_cell = |raw_bits: u64| -> (u64, u32, Vec<u8>) {
        let rv = RawValue::from_bits(raw_bits);
        assert_eq!(rv.tag(), boa_jit_abi::ValueTag::HeapString);
        let ptr = (raw_bits & boa_jit_abi::POINTER_MASK) as *const u8;
        // SAFETY: `ptr` points inside `tlab` owned by this test.
        unsafe {
            let hdr = ptr.cast::<u64>().read();
            let len = ptr.add(8).cast::<u32>().read();
            let flags = ptr.add(12).cast::<u32>().read();
            let data = core::slice::from_raw_parts(ptr.add(16), len as usize).to_vec();
            (hdr, flags, data)
        }
    };

    let mut tlab = vec![0u64; 512];
    let table = make_runtime_table();
    let mut jcx = JitContext {
        bump: Bump {
            cursor: tlab.as_mut_ptr() as usize,
            limit: tlab.as_mut_ptr() as usize + tlab.len() * 8,
        },
        runtime_table: table.as_ptr() as usize,
        ..JitContext::default()
    };

    // 1. HeapString(Latin1, 1..=8) + Int32(0..=999_999), including PermSpace PREFIX_SLAB_BIT stripping.
    let prefix_k = make_cell(b"k", 0, 0x2);
    let prefix_k_raw = RawValue::from_heap_string_addr(prefix_k.as_ptr() as usize).unwrap();
    for n in [0i32, 7, 10, 42, 99, 100, 999, 1000, 12_345, 999_999] {
        let cursor_before = jcx.bump.cursor;
        let (st, ret) = exec.call(
            &mut jcx,
            &[prefix_k_raw.to_bits(), RawValue::from_i32(n).to_bits()],
        );
        assert_eq!(st, Status::Ok as u32);
        let (hdr, flags, data) = read_cell(ret);
        let expected = format!("k{n}");
        assert_eq!(hdr, fake_shape_addr, "PermSpace flag bits must be stripped");
        assert_eq!(flags, 0);
        assert_eq!(data, expected.as_bytes());
        let expected_step = (16 + expected.len() + 7) & !7;
        assert_eq!(jcx.bump.cursor - cursor_before, expected_step);
    }

    // 2. HeapString(Latin1, 1..=8) + HeapString(Latin1, 1..=8) across every (l, r) length pair.
    let alpha = b"abcdefgh";
    let digits = b"12345678";
    for l in 1..=8 {
        let lhs = make_cell(&alpha[..l], 0, 0x2);
        let lhs_raw = RawValue::from_heap_string_addr(lhs.as_ptr() as usize).unwrap();
        for r in 1..=8 {
            let rhs = make_cell(&digits[..r], 0, 0);
            let rhs_raw = RawValue::from_heap_string_addr(rhs.as_ptr() as usize).unwrap();
            let cursor_before = jcx.bump.cursor;
            let (st, ret) = exec.call(&mut jcx, &[lhs_raw.to_bits(), rhs_raw.to_bits()]);
            assert_eq!(st, Status::Ok as u32);
            let (hdr, flags, data) = read_cell(ret);
            let mut expected = Vec::with_capacity(l + r);
            expected.extend_from_slice(&alpha[..l]);
            expected.extend_from_slice(&digits[..r]);
            assert_eq!(hdr, fake_shape_addr);
            assert_eq!(flags, 0);
            assert_eq!(data, expected, "mismatch for l={l}, r={r}");
            let expected_step = (16 + l + r + 7) & !7;
            assert_eq!(jcx.bump.cursor - cursor_before, expected_step);
        }
    }
}
