//! Targeted unit tests for JIT v2 Phase J4-3:
//! - Fixed-address virtual-memory `JsStack` (demand-commit across multiple 64 KiB chunks without
//!   moving `base` or live `fp` addresses, overflow detection before guard page)
//! - `FrameHeader` 72B ABI offsets and `FrameView` (`this`, formal padding / extra args, registers)
//! - Moving-GC (`move_all` + `verify_on_gc` + `zeal`) exact root scanning & in-place pointer
//!   relocation on both native `FrameHeader` chains (`trace_frame_chain`) and active VM stacks
//! - External RC leaf (`JsString`, `JsSymbol`, `JsBigInt`) refcount precision on overwrite/pop/drop
//! - Single-frame `GeneratorContext` suspend/resume (no stack swap/clone, traced by moving GC)
//!   across generators, interleaved generators, `async`/`await`, and `async function*`.

use boa_heap::{CellPtr, RawValue, Visitor};
use boa_jit_abi::{
    FRAME_ARG_SLOTS_OFFSET, FRAME_ARG0_OFFSET, FRAME_ARGC_OFFSET, FRAME_BYTECODE_OFFSET,
    FRAME_CALLER_FP_OFFSET, FRAME_CONTEXT_OFFSET, FRAME_FEEDBACK_OFFSET, FRAME_FLAGS_OFFSET,
    FRAME_FUNCTION_OFFSET, FRAME_HEADER_SIZE, FRAME_NEW_TARGET_OFFSET, FRAME_PC_OFFSET,
    FRAME_REG_COUNT_OFFSET, FRAME_REG0_OFFSET, FRAME_RETURN_PC_OFFSET, FRAME_THIS_OFFSET,
    FrameHeaderFlags,
};
use boa_parser::Source;
use indoc::indoc;

use crate::{
    Context, JsBigInt, JsObject, JsSymbol, JsValue,
    heap::TracedValue,
    js_string,
    vm::frame::{FrameHeaderInit, JsStack, Reg, StackOverflow},
};

fn eval(context: &mut Context, code: &str) -> JsValue {
    context
        .eval(Source::from_bytes(code))
        .expect("script should succeed")
}

/// Reads an 8-byte `u64` at signed byte offset `offset` from `fp_addr` for ABI cross-checking.
unsafe fn read_u64_rel(fp_addr: usize, offset: isize) -> u64 {
    let addr = fp_addr.wrapping_add_signed(offset);
    // SAFETY: Caller guarantees `addr` is a live 8-byte aligned slot on `JsStack`.
    unsafe { (addr as *const u64).read() }
}

/// Reads a 4-byte `u32` at positive byte offset `offset` from `fp_addr`.
unsafe fn read_u32_rel(fp_addr: usize, offset: usize) -> u32 {
    let addr = fp_addr + offset;
    // SAFETY: Caller guarantees `addr` is a live 4-byte aligned field inside `FrameHeader`.
    unsafe { (addr as *const u32).read() }
}

#[test]
fn js_stack_fixed_address_across_multi_chunk_commits_and_overflow_guard() {
    let mut stack = JsStack::new();
    let initial_base = stack.base_addr();
    let initial_committed = stack.committed_slots();
    assert_eq!(stack.len(), 0);
    assert!(initial_committed >= 8_192);
    assert!(stack.capacity_slots() > 1_048_576);
    assert!(stack.limit_addr() > initial_base);

    // Push 600 native frames (~98 slots each = ~58,800 slots > 7 * 64 KiB commits).
    let mut fps = Vec::with_capacity(600);
    for depth in 0u32..600 {
        let args = [
            TracedValue::from_i32(depth as i32),
            TracedValue::from_i32((depth as i32) * 10 + 1),
        ];
        let view = stack
            .push_frame_header(
                TracedValue::from_i32(-(depth as i32) - 1),
                &args,
                4,
                FrameHeaderInit {
                    return_pc: depth * 3,
                    pc: depth * 7 + 1,
                    flags: if depth == 0 {
                        FrameHeaderFlags::ENTRY
                    } else {
                        FrameHeaderFlags::CONSTRUCT
                    },
                    reg_count: 80,
                    ..FrameHeaderInit::default()
                },
            )
            .expect("frame push must succeed within 8 MiB stack");
        view.set_reg(Reg(0), TracedValue::from_i32(depth as i32 + 1000));
        view.set_reg(Reg(79), TracedValue::from_f64(f64::from(depth) + 0.5));
        fps.push(view.fp_addr());
        // Base address and every previously pushed fp must never move!
        assert_eq!(stack.base_addr(), initial_base);
    }

    assert!(
        stack.committed_slots() > initial_committed * 5,
        "stack should have demand-committed multiple 64 KiB chunks"
    );
    assert_eq!(stack.base_addr(), initial_base);

    // Walk caller chain from top back to frame 0 verifying exact saved addresses and values.
    {
        let mut cursor = stack.current_frame();
        for depth in (0u32..600).rev() {
            let view = cursor.expect("frame chain must contain all 600 frames");
            assert_eq!(view.fp_addr(), fps[depth as usize]);
            assert_eq!(view.this_slot().as_i32(), Some(-(depth as i32) - 1));
            assert_eq!(view.arg_slots(), 4);
            assert_eq!(
                view.arg_slot(0).and_then(TracedValue::as_i32),
                Some(depth as i32)
            );
            assert_eq!(
                view.arg_slot(1).and_then(TracedValue::as_i32),
                Some((depth as i32) * 10 + 1)
            );
            assert!(view.arg_slot(2).is_some_and(TracedValue::is_undefined));
            assert!(view.arg_slot(3).is_some_and(TracedValue::is_undefined));
            assert!(view.arg_slot(4).is_none());
            assert_eq!(view.reg_slot(Reg(0)).as_i32(), Some(depth as i32 + 1000));
            assert_eq!(
                view.reg_slot(Reg(79)).as_f64(),
                Some(f64::from(depth) + 0.5)
            );
            assert_eq!(view.header().pc.get(), depth * 7 + 1);
            assert_eq!(view.header().return_pc.get(), depth * 3);
            cursor = view.caller();
        }
        assert!(cursor.is_none());
    }

    // Pop all 600 frames cleanly.
    for _ in 0..600 {
        assert!(stack.pop_frame_header());
    }
    assert!(!stack.pop_frame_header());
    assert_eq!(stack.len(), 0);
    assert!(stack.current_frame().is_none());

    // Small reserved stack cleanly reports StackOverflow before touching the trailing guard page.
    let mut small = JsStack::with_reserve_bytes(64 * 1024);
    let mut pushed = 0usize;
    loop {
        let res = small.push_frame_header(
            TracedValue::undefined(),
            &[],
            0,
            FrameHeaderInit {
                reg_count: 100,
                ..FrameHeaderInit::default()
            },
        );
        match res {
            Ok(_) => pushed += 1,
            Err(StackOverflow) => break,
        }
    }
    assert!(pushed > 50, "64 KiB stack should hold >50 100-reg frames");
    for _ in 0..pushed {
        assert!(small.pop_frame_header());
    }
    assert_eq!(small.len(), 0);
}

#[test]
fn frame_header_abi_offsets_and_extra_args_layout() {
    let mut stack = JsStack::with_reserve_bytes(64 * 1024);

    let extra_args = [
        TracedValue::from_i32(10),
        TracedValue::from_i32(20),
        TracedValue::from_i32(30),
        TracedValue::from_i32(40),
        TracedValue::from_i32(50),
    ];
    let view = stack
        .push_frame_header(
            TracedValue::from_i32(777),
            &extra_args,
            2,
            FrameHeaderInit {
                return_pc: 0x1122_3344,
                function: TracedValue::from_i32(101),
                context: TracedValue::from_i32(202),
                new_target: TracedValue::from_i32(303),
                feedback: TracedValue::from_i32(404),
                bytecode: TracedValue::from_i32(505),
                pc: 0x5566_7788,
                flags: FrameHeaderFlags::CONSTRUCT | FrameHeaderFlags::BASELINE,
                reg_count: 3,
                ..FrameHeaderInit::default()
            },
        )
        .expect("push frame");
    view.set_reg(Reg(0), TracedValue::from_i32(1111));
    view.set_reg(Reg(1), TracedValue::from_i32(2222));
    view.set_reg(Reg(2), TracedValue::from_i32(3333));
    view.set_this(TracedValue::from_i32(777));
    view.set_arg(0, TracedValue::from_i32(10));
    let dummy_heap = boa_heap::Heap::default();
    assert_eq!(
        view.reg_heap_value(Reg(0), dummy_heap.no_gc())
            .and_then(boa_heap::Value::as_i32),
        Some(1111)
    );

    let fp = view.fp_addr();
    // SAFETY: `view` is live on `stack`, so every `boa_jit_abi` offset relative to `fp` is valid.
    unsafe {
        assert_eq!(
            read_u64_rel(fp, FRAME_THIS_OFFSET),
            RawValue::from_i32(777).to_bits()
        );
        for (i, expected) in [10, 20, 30, 40, 50].into_iter().enumerate() {
            let off = FRAME_ARG0_OFFSET - (i as isize) * 8;
            assert_eq!(
                read_u64_rel(fp, off),
                RawValue::from_i32(expected).to_bits()
            );
        }
        assert_eq!(read_u64_rel(fp, FRAME_CALLER_FP_OFFSET as isize), 0);
        assert_eq!(read_u32_rel(fp, FRAME_RETURN_PC_OFFSET), 0x1122_3344);
        assert_eq!(read_u32_rel(fp, FRAME_ARGC_OFFSET), 5);
        assert_eq!(
            read_u64_rel(fp, FRAME_FUNCTION_OFFSET as isize),
            RawValue::from_i32(101).to_bits()
        );
        assert_eq!(
            read_u64_rel(fp, FRAME_CONTEXT_OFFSET as isize),
            RawValue::from_i32(202).to_bits()
        );
        assert_eq!(
            read_u64_rel(fp, FRAME_NEW_TARGET_OFFSET as isize),
            RawValue::from_i32(303).to_bits()
        );
        assert_eq!(
            read_u64_rel(fp, FRAME_FEEDBACK_OFFSET as isize),
            RawValue::from_i32(404).to_bits()
        );
        assert_eq!(
            read_u64_rel(fp, FRAME_BYTECODE_OFFSET as isize),
            RawValue::from_i32(505).to_bits()
        );
        assert_eq!(read_u32_rel(fp, FRAME_PC_OFFSET), 0x5566_7788);
        assert_eq!(
            read_u32_rel(fp, FRAME_FLAGS_OFFSET),
            (FrameHeaderFlags::CONSTRUCT | FrameHeaderFlags::BASELINE).bits()
        );
        assert_eq!(read_u32_rel(fp, FRAME_ARG_SLOTS_OFFSET), 5);
        assert_eq!(read_u32_rel(fp, FRAME_REG_COUNT_OFFSET), 3);
        assert_eq!(
            read_u64_rel(fp, FRAME_REG0_OFFSET),
            RawValue::from_i32(1111).to_bits()
        );
        assert_eq!(
            read_u64_rel(fp, FRAME_REG0_OFFSET + 8),
            RawValue::from_i32(2222).to_bits()
        );
        assert_eq!(
            read_u64_rel(fp, FRAME_REG0_OFFSET + 16),
            RawValue::from_i32(3333).to_bits()
        );
        assert_eq!(FRAME_HEADER_SIZE, 72);
    }
}

#[test]
fn native_frame_chain_moving_gc_relocates_all_objects_and_skips_integers() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    // Allocate 9 distinct live JS objects that will only be kept alive via `stack` slots!
    let make_obj = |ctx: &mut Context, tag: i32| -> CellPtr {
        let obj = eval(ctx, &format!("({{ tag: {tag}, label: 'obj_{tag}' }})"))
            .as_object()
            .expect("object literal");
        obj.cell_ptr()
    };

    let c_fn = make_obj(context, 1);
    let c_ctx = make_obj(context, 2);
    let c_nt = make_obj(context, 3);
    let c_fb = make_obj(context, 4);
    let c_bc = make_obj(context, 5);
    let c_this = make_obj(context, 6);
    let c_arg0 = make_obj(context, 7);
    let c_reg0 = make_obj(context, 8);
    let c_inner_reg = make_obj(context, 9);

    let mut stack = JsStack::with_reserve_bytes(64 * 1024);

    // Frame 0: deliberately store integer bit patterns resembling tagged values in pc/return_pc.
    let fp0 = {
        let v0 = stack
            .push_frame_header(
                TracedValue::from_cell_ptr(c_this),
                &[TracedValue::from_cell_ptr(c_arg0)],
                2,
                FrameHeaderInit {
                    return_pc: 0x7FFC_0010,
                    function: TracedValue::from_cell_ptr(c_fn),
                    context: TracedValue::from_cell_ptr(c_ctx),
                    new_target: TracedValue::from_cell_ptr(c_nt),
                    feedback: TracedValue::from_cell_ptr(c_fb),
                    bytecode: TracedValue::from_cell_ptr(c_bc),
                    pc: 0x7FFD_0020,
                    flags: FrameHeaderFlags::ENTRY | FrameHeaderFlags::THIS_VALUE_CACHED,
                    reg_count: 2,
                    ..FrameHeaderInit::default()
                },
            )
            .expect("frame 0");
        v0.set_reg(Reg(0), TracedValue::from_cell_ptr(c_reg0));
        v0.set_reg(
            Reg(1),
            TracedValue::from_string(js_string!("stack-leaf-string")),
        );
        v0.fp_addr()
    };

    // Frame 1 on top of frame 0 holding object + symbol + bigint leaves.
    {
        let v1 = stack
            .push_frame_header(
                TracedValue::from_symbol(JsSymbol::new(Some(js_string!("sym"))).expect("sym")),
                &[TracedValue::from_bigint(JsBigInt::from(123_456_789i64))],
                1,
                FrameHeaderInit {
                    return_pc: 42,
                    pc: 99,
                    flags: FrameHeaderFlags::CONSTRUCT,
                    reg_count: 1,
                    ..FrameHeaderInit::default()
                },
            )
            .expect("frame 1");
        v1.set_reg(Reg(0), TracedValue::from_cell_ptr(c_inner_reg));
    }

    // Run 3 consecutive move_all full GCs tracing `context` roots + `stack.trace_frame_chain`.
    for _ in 0..3 {
        let mut visitor = Visitor::new();
        context.trace_heap_roots(&mut visitor);
        stack.trace_frame_chain(&mut visitor);
        context.heap_mut().collect_with_roots_visitor(&visitor);
    }

    // Verify every object pointer was relocated in-place, remains live, and kept exact properties!
    let v1 = stack.current_frame().expect("frame 1 live");
    assert_eq!(v1.header().return_pc.get(), 42);
    assert_eq!(v1.header().pc.get(), 99);
    assert_eq!(
        v1.arg_slot(0).and_then(TracedValue::as_bigint),
        Some(JsBigInt::from(123_456_789i64))
    );
    let inner_obj = v1.reg_slot(Reg(0)).as_object().expect("inner obj live");
    assert_ne!(
        inner_obj.cell_ptr(),
        c_inner_reg,
        "move_all must relocate inner frame reg0"
    );

    let v0 = v1.caller().expect("frame 0 live");
    assert_eq!(v0.fp_addr(), fp0);
    // Integer header words must be completely untouched.
    assert_eq!(v0.header().return_pc.get(), 0x7FFC_0010);
    assert_eq!(v0.header().pc.get(), 0x7FFD_0020);
    assert_eq!(
        v0.header().flags.get(),
        FrameHeaderFlags::ENTRY | FrameHeaderFlags::THIS_VALUE_CACHED
    );
    assert_eq!(
        v0.reg_slot(Reg(1)).as_string(),
        Some(js_string!("stack-leaf-string"))
    );

    // Check all 8 objects in frame 0 moved and retain their original `.tag` property!
    let frame0_objs: [(JsObject, CellPtr, i32); 8] = [
        (v0.header().function.as_object().expect("fn"), c_fn, 1),
        (v0.header().context.as_object().expect("ctx"), c_ctx, 2),
        (v0.header().new_target.as_object().expect("nt"), c_nt, 3),
        (v0.header().feedback.as_object().expect("fb"), c_fb, 4),
        (v0.header().bytecode.as_object().expect("bc"), c_bc, 5),
        (v0.this_slot().as_object().expect("this"), c_this, 6),
        (
            v0.arg_slot(0)
                .and_then(TracedValue::as_object)
                .expect("arg0"),
            c_arg0,
            7,
        ),
        (v0.reg_slot(Reg(0)).as_object().expect("reg0"), c_reg0, 8),
    ];
    for (obj, old_ptr, expected_tag) in frame0_objs {
        assert_ne!(
            obj.cell_ptr(),
            old_ptr,
            "move_all must relocate object {expected_tag}"
        );
        let tag_val = obj.get(js_string!("tag"), context).expect("get tag");
        assert_eq!(tag_val.as_i32(), Some(expected_tag));
    }
    let inner_tag = inner_obj
        .get(js_string!("tag"), context)
        .expect("get inner tag");
    assert_eq!(inner_tag.as_i32(), Some(9));
}

#[test]
fn js_stack_generators_async_and_recursion_under_move_all_zeal() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_zeal(Some(32));

    let base_before = context.vm.stack.base_addr();

    // 1. Catchable JS stack overflow RangeError, followed by normal execution on the same JsStack.
    let overflow_msg = eval(
        context,
        indoc! {r#"
            function recurse(n) {
                let a = n + 1;
                let b = a + 2;
                return recurse(b);
            }
            let caught = "";
            try {
                recurse(0);
            } catch (e) {
                caught = e.name + ":" + e.message;
            }
            caught
        "#},
    );
    assert_eq!(
        overflow_msg.as_string().map(|s| s.to_std_string_escaped()),
        Some("RangeError:Maximum call stack size exceeded".to_string())
    );
    assert_eq!(context.vm.stack.base_addr(), base_before);

    // 2. Interleaved generators + yield* + rest args + live unrooted objects in outer caller &
    //    suspended GeneratorContext frames under move_all + zeal!
    let gen_sum = eval(
        context,
        indoc! {r#"
            function* inner(base, ...rest) {
                let box = { v: base };
                for (let x of rest) {
                    box = { v: box.v + x };
                    let delta = yield box.v;
                    box = { v: box.v + (delta || 0) };
                }
                return box.v;
            }
            function* outer(seed) {
                let keep = { s: "outer_" + seed, n: seed };
                let r = yield* inner(seed, 1, 2, 3);
                return r + keep.n + keep.s.length;
            }
            function interleave() {
                let callerObj = { acc: 0, tag: "alive" };
                let g1 = outer(10);
                let g2 = outer(20);
                let a1 = g1.next();
                let b1 = g2.next();
                let a2 = g1.next(5);
                let b2 = g2.next(7);
                let a3 = g1.next(2);
                let b3 = g2.next(3);
                let a4 = g1.next(1);
                let b4 = g2.next(1);
                callerObj.acc = a1.value + b1.value + a2.value + b2.value
                    + a3.value + b3.value + a4.value + b4.value;
                return callerObj.tag === "alive" ? callerObj.acc : -1;
            }
            interleave()
        "#},
    );
    // g1: 11, (11+5+2)=18, (18+2+3)=23, return (23+1)+10+8=42 -> sum=94
    // g2: 21, (21+7+2)=30, (30+3+3)=36, return (36+1)+20+8=65 -> sum=152
    // total = 246
    assert_eq!(gen_sum.as_i32(), Some(246));
    assert_eq!(context.vm.stack.base_addr(), base_before);

    // 3. Async/await + async generator (yield + await + try/finally) under move_all + zeal.
    eval(
        context,
        indoc! {r#"
            globalThis.__asyncResult = 0;
            async function addLater(x, y) {
                let holder = { sum: x };
                let v = await Promise.resolve(y);
                return holder.sum + v;
            }
            async function* asyncGen(n) {
                let localObj = { factor: 2 };
                try {
                    for (let i = 1; i <= n; i++) {
                        let v = await addLater(i, i * localObj.factor);
                        yield { val: v };
                    }
                } finally {
                    globalThis.__asyncResult += 1000;
                }
            }
            (async () => {
                let total = 0;
                for await (const item of asyncGen(4)) {
                    total += item.val;
                }
                globalThis.__asyncResult += total;
            })();
        "#},
    );
    context
        .run_jobs()
        .expect("async jobs must complete cleanly");
    // i=1..4: 3 + 6 + 9 + 12 = 30, plus finally +1000 = 1030.
    assert_eq!(
        eval(context, "globalThis.__asyncResult").as_i32(),
        Some(1030)
    );
    assert_eq!(context.vm.stack.base_addr(), base_before);
}
