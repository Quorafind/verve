//! Targeted unit tests for JIT v2 Phase J5-1:
//! - `FeedbackMetadata`, `FeedbackCell`, and `FeedbackVector` in-heap layouts and moving-GC safety
//! - Site-shared `FeedbackCell` across closures created from the same literal (`GetFunction`)
//! - Monotonic `BinaryOp` (including `INT32_OVERFLOWED`) and `Compare` (including fused branches)
//! - `Call` target state machine (`MonomorphicFn -> MonomorphicSfi -> Megamorphic`) and weak clearing
//! - `FeedbackVector::budget` / `profiler_ticks` / `invocation_count` accounting
//! - `code_cache` v8 roundtrip with `FeedbackMetadata` verification

use boa_jit_abi::{FeedbackSlotKind, call_state, compare_bits, type_bits};
use boa_parser::Source;
use indoc::indoc;

use crate::{
    Context, JsValue, Script,
    object::cell::{cell_function_feedback_cell, cell_function_sfi},
    vm::{
        SharedFunctionInfo,
        feedback::{FeedbackCell, FeedbackMetadata, FeedbackVector},
    },
};

fn eval(context: &mut Context, code: &str) -> JsValue {
    context
        .eval(Source::from_bytes(code))
        .expect("script should succeed")
}

fn function_feedback_vector(context: &mut Context, expr: &str) -> boa_heap::CellPtr {
    let obj = eval(context, expr).as_object().expect("function object");
    let fc = cell_function_feedback_cell(obj.cell_ptr()).expect("FeedbackCell attached");
    FeedbackCell::from_cell(fc)
        .vector()
        .expect("FeedbackVector allocated")
}

fn disable_eager_t2(context: &mut Context) {
    #[cfg(feature = "jit")]
    if context.jit_options().tier == crate::vm::TierMode::T2Eager {
        context
            .jit_options_mut()
            .apply_tier(crate::vm::TierMode::Default);
    }
    #[cfg(not(feature = "jit"))]
    let _ = context;
}

#[test]
fn binary_and_compare_feedback_collects_monotonically_including_int32_overflow() {
    let context = &mut Context::default();
    disable_eager_t2(context);
    eval(
        context,
        indoc! {r#"
            function add(a, b) { return a + b; }
            function cmp(a, b) {
                if (a < b) return 1;
                return a === b ? 0 : -1;
            }
            for (let i = 0; i < 8; i++) {
                add(10, 20);
                cmp(1, 2);
            }
        "#},
    );

    let add_fb = function_feedback_vector(context, "add");
    assert_eq!(FeedbackVector::invocation_count(add_fb), 8);
    assert_eq!(FeedbackVector::slot_count(add_fb), 1);
    assert_eq!(
        FeedbackVector::slot_bits(add_fb, 0),
        type_bits::INT32,
        "pure int32 addition records INT32 only"
    );

    // Overflow i32::MAX + 1 promotes to f64 and sets INT32_OVERFLOWED | DOUBLE.
    let overflowed = eval(context, "add(2147483647, 1)");
    assert_eq!(overflowed.as_number(), Some(2_147_483_648.0));
    let add_fb = function_feedback_vector(context, "add");
    assert_eq!(FeedbackVector::invocation_count(add_fb), 9);
    assert_eq!(
        FeedbackVector::slot_bits(add_fb, 0),
        type_bits::INT32 | type_bits::DOUBLE | type_bits::INT32_OVERFLOWED
    );

    // String concatenation adds STRING monotonically without clearing prior bits.
    eval(context, "add('hi', '!')");
    let add_fb = function_feedback_vector(context, "add");
    assert_eq!(
        FeedbackVector::slot_bits(add_fb, 0),
        type_bits::INT32 | type_bits::DOUBLE | type_bits::INT32_OVERFLOWED | type_bits::STRING
    );

    // Verify fused `JumpIfNotLessThan` (slot 0) and `StrictEq` (slot 1) compare feedback.
    let cmp_fb = function_feedback_vector(context, "cmp");
    assert_eq!(FeedbackVector::slot_bits(cmp_fb, 0), compare_bits::INT32);
    eval(context, "cmp(1.5, 1.5)");
    let cmp_fb = function_feedback_vector(context, "cmp");
    assert_eq!(
        FeedbackVector::slot_bits(cmp_fb, 0),
        compare_bits::INT32 | compare_bits::NUMBER
    );
    assert_eq!(FeedbackVector::slot_bits(cmp_fb, 1), compare_bits::NUMBER);

    eval(context, "cmp('a', null)");
    let cmp_fb = function_feedback_vector(context, "cmp");
    assert_eq!(
        FeedbackVector::slot_bits(cmp_fb, 0),
        compare_bits::INT32 | compare_bits::NUMBER | compare_bits::STRING | compare_bits::NULLISH
    );
}

#[test]
fn closures_from_same_site_share_feedback_cell_and_vector_across_moving_gc() {
    let context = &mut Context::default();
    disable_eager_t2(context);
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    eval(
        context,
        indoc! {r#"
            function makeAdder(base) {
                return (x) => base + x;
            }
            // Warm up `makeAdder` to allocate its FeedbackVector so its `GetFunction` slot shares
            // one `FeedbackCell` across subsequent closures created at the same site.
            for (let i = 0; i < 8; i++) makeAdder(i);
            const a1 = makeAdder(10);
            const a2 = makeAdder(20);
            for (let i = 0; i < 7; i++) a1(5);
            const r1 = a1(5);
            const r2 = a2(1.5);
        "#},
    );

    let a1 = eval(context, "a1").as_object().expect("a1");
    let a2 = eval(context, "a2").as_object().expect("a2");
    let fc1 = cell_function_feedback_cell(a1.cell_ptr()).expect("a1 feedback_cell");
    let fc2 = cell_function_feedback_cell(a2.cell_ptr()).expect("a2 feedback_cell");
    assert_eq!(
        fc1, fc2,
        "closures created at the same GetFunction site must share one FeedbackCell"
    );

    let sfi = cell_function_sfi(a1.cell_ptr()).expect("a1 sfi");
    let meta_cell = SharedFunctionInfo::from_cell(sfi)
        .feedback_metadata_cell()
        .expect("SFI must reference FeedbackMetadataCell");
    assert_eq!(FeedbackMetadata::cell_slot_count(meta_cell), 1);
    assert_eq!(
        FeedbackMetadata::cell_slot_kind(meta_cell, 0),
        Some(FeedbackSlotKind::BinaryOp)
    );

    let vec = FeedbackCell::from_cell(fc1)
        .vector()
        .expect("shared FeedbackVector");
    assert_eq!(FeedbackVector::invocation_count(vec), 9);
    assert_eq!(
        FeedbackVector::slot_bits(vec, 0),
        type_bits::INT32 | type_bits::DOUBLE
    );

    // Force full moving GC and confirm FeedbackCell/FeedbackVector/SFI links relocate cleanly.
    context.collect_heap();
    let a1_after = eval(context, "a1").as_object().expect("a1 after gc");
    let a2_after = eval(context, "a2").as_object().expect("a2 after gc");
    let fc1_after = cell_function_feedback_cell(a1_after.cell_ptr()).expect("fc1 after gc");
    let fc2_after = cell_function_feedback_cell(a2_after.cell_ptr()).expect("fc2 after gc");
    assert_eq!(fc1_after, fc2_after);
    let vec_after = FeedbackCell::from_cell(fc1_after)
        .vector()
        .expect("vector after gc");
    assert_eq!(FeedbackVector::invocation_count(vec_after), 9);
    assert_eq!(
        FeedbackVector::sfi_cell(vec_after),
        cell_function_sfi(a1_after.cell_ptr())
    );
}

#[test]
fn native_call_feedback_drops_incompatible_receiver_targets() {
    let context = &mut Context::default();
    disable_eager_t2(context);
    eval(
        context,
        indoc! {r#"
            function nativeFirst(f) { return f.call(null, -2.5); }
            function jsFirst(f) { return f.call(null, -2.5); }
            function mixed(f) { return f.call(null, -2.5); }
            function a(x) { return x + 1; }
            function b(x) { return x - 1; }
            for (let i = 0; i < 12; ++i) {
                nativeFirst(Math.abs);
                jsFirst(a);
                mixed(a);
            }
            mixed(b);
        "#},
    );
    let receiver = |context: &mut Context, name: &str| {
        let vector = function_feedback_vector(context, name);
        let sfi = FeedbackVector::sfi_cell(vector).expect("function SFI");
        let meta = SharedFunctionInfo::from_cell(sfi)
            .feedback_metadata_cell()
            .expect("feedback metadata");
        let slot = (0..FeedbackMetadata::cell_slot_count(meta))
            .find(|&i| FeedbackMetadata::cell_slot_kind(meta, i) == Some(FeedbackSlotKind::Call))
            .expect("call slot") as u32;
        assert_eq!(
            FeedbackVector::call_feedback(vector, slot).0,
            call_state::MONOMORPHIC_FN
        );
        FeedbackVector::call_receiver_feedback(vector, slot)
    };
    assert_eq!(
        receiver(context, "nativeFirst").0,
        call_state::MONOMORPHIC_FN
    );
    assert_eq!(receiver(context, "jsFirst").0, call_state::MONOMORPHIC_SFI);
    assert_eq!(receiver(context, "mixed").0, call_state::POLYMORPHIC);
    eval(
        context,
        "if (nativeFirst(Math.floor) !== -3 || jsFirst(Math.abs) !== 2.5 ||
             mixed(Math.ceil) !== -2) throw Error('wrong receiver');",
    );
    for name in ["nativeFirst", "jsFirst", "mixed"] {
        assert_eq!(
            receiver(context, name),
            (call_state::UNINITIALIZED, [None; 3])
        );
    }
}

#[test]
fn call_feedback_transitions_monomorphic_fn_to_sfi_to_megamorphic_and_clears_weak_targets() {
    let context = &mut Context::default();
    disable_eager_t2(context);
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    eval(
        context,
        indoc! {r#"
            function invoke(fn, x) { return fn(x); }
            function makeInc(k) { return (v) => v + k; }
            const f1 = makeInc(1);
            const f2 = makeInc(2);
            function other(v) { return v * 3; }
            function third(v) { return v - 1; }
            function fourth(v) { return v ^ 5; }

            for (let i = 0; i < 7; i++) invoke(f1, 10);
            invoke(f1, 10);
            invoke(f1, 20);
        "#},
    );

    let invoke_obj = eval(context, "invoke").as_object().expect("invoke");
    let f1_obj = eval(context, "f1").as_object().expect("f1");
    let fb_of = |obj: &crate::JsObject| {
        let fc = cell_function_feedback_cell(obj.cell_ptr()).expect("FeedbackCell attached");
        FeedbackCell::from_cell(fc)
            .vector()
            .expect("FeedbackVector allocated")
    };
    assert_eq!(
        FeedbackVector::call_feedback(fb_of(&invoke_obj), 0),
        (call_state::MONOMORPHIC_FN, Some(f1_obj.cell_ptr()), 2)
    );

    // Calling a second closure of the same SFI promotes MONOMORPHIC_FN -> MONOMORPHIC_SFI,
    // retaining a live weak example closure sharing `f1`'s `SharedFunctionInfo`.
    eval(context, "invoke(f2, 30)");
    let f1_sfi = cell_function_sfi(f1_obj.cell_ptr());
    let (sfi_state, sfi_example, sfi_cnt) = FeedbackVector::call_feedback(fb_of(&invoke_obj), 0);
    assert_eq!(sfi_state, call_state::MONOMORPHIC_SFI);
    assert_eq!(sfi_cnt, 3);
    assert_eq!(sfi_example.and_then(cell_function_sfi), f1_sfi);

    // Calling a 2nd and 3rd distinct SFI promotes MONOMORPHIC_SFI -> POLYMORPHIC (up to 3 SFIs).
    eval(context, "invoke(other, 5)");
    let invoke_fb = fb_of(&invoke_obj);
    assert_eq!(
        FeedbackVector::call_feedback(invoke_fb, 0),
        (call_state::POLYMORPHIC, None, 4)
    );
    let targets2 = FeedbackVector::poly_call_targets(invoke_fb, 0);
    assert_eq!(targets2.iter().flatten().count(), 2);

    eval(context, "invoke(third, 5)");
    let invoke_fb = fb_of(&invoke_obj);
    assert_eq!(
        FeedbackVector::call_feedback(invoke_fb, 0),
        (call_state::POLYMORPHIC, None, 5)
    );
    let targets3 = FeedbackVector::poly_call_targets(invoke_fb, 0);
    assert_eq!(targets3.iter().flatten().count(), 3);

    // Calling a 4th distinct SFI transitions to MEGAMORPHIC and drops the weak cell.
    eval(context, "invoke(fourth, 5)");
    assert_eq!(
        FeedbackVector::call_feedback(fb_of(&invoke_obj), 0),
        (call_state::MEGAMORPHIC, None, 6)
    );

    // Weak call target is cleared automatically when the callee closure dies during full GC.
    eval(
        context,
        indoc! {r#"
            function callOnce(fn) { return fn(); }
            (() => {
                const ephemeral = () => 42;
                for (let i = 0; i < 8; i++) callOnce(ephemeral);
            })();
        "#},
    );
    let fb_before = function_feedback_vector(context, "callOnce");
    let (state_before, target_before, count_before) = FeedbackVector::call_feedback(fb_before, 0);
    assert_eq!(state_before, call_state::MONOMORPHIC_FN);
    assert!(target_before.is_some());
    assert_eq!(count_before, 1);

    context.collect_heap();
    let fb_after = function_feedback_vector(context, "callOnce");
    let (state_after, target_after, count_after) = FeedbackVector::call_feedback(fb_after, 0);
    assert_eq!(state_after, call_state::MONOMORPHIC_FN);
    assert_eq!(
        target_after, None,
        "dead ephemeral closure must be cleared from weak call feedback slot"
    );
    assert_eq!(count_after, 1);
}

#[test]
fn feedback_vector_budget_drives_profiler_ticks_and_code_cache_v8_roundtrips() {
    let source = indoc! {r#"
        function sumLoop(n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc = acc + i;
            }
            return acc;
        }
        sumLoop(500);
        sumLoop
    "#};

    let ctx1 = &mut Context::default();
    disable_eager_t2(ctx1);
    let script1 = Script::parse(Source::from_bytes(source), None, ctx1).expect("parse");
    let bytes = script1
        .code_cache(ctx1)
        .expect("encode v8")
        .expect("cacheable");
    let fn1 = script1
        .evaluate(ctx1)
        .expect("eval1")
        .as_object()
        .expect("fn1");
    let fc1 = cell_function_feedback_cell(fn1.cell_ptr()).expect("fc1");
    let fb1 = FeedbackCell::from_cell(fc1).vector().expect("fb1");
    assert!(
        FeedbackVector::profiler_ticks(fb1) > 0,
        "hot JumpLoop must exhaust FeedbackVector::budget and bump profiler_ticks"
    );

    let ctx2 = &mut Context::default();
    disable_eager_t2(ctx2);
    ctx2.heap_mut().set_verify_on_gc(true);
    ctx2.heap_mut().set_move_all(true);
    let script2 = Script::from_code_cache(&bytes, source, None, None, ctx2).expect("decode v8");
    let fn2 = script2
        .evaluate(ctx2)
        .expect("eval2")
        .as_object()
        .expect("fn2");
    let fc2 = cell_function_feedback_cell(fn2.cell_ptr()).expect("fc2");
    let fb2 = FeedbackCell::from_cell(fc2).vector().expect("fb2");
    assert_eq!(FeedbackVector::invocation_count(fb2), 1);
    assert!(FeedbackVector::profiler_ticks(fb2) > 0);
    assert_eq!(
        FeedbackVector::slot_count(fb2),
        FeedbackVector::slot_count(fb1)
    );
}
