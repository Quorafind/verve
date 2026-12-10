//! Targeted unit tests for JIT v2 Phase J4-4:
//! - Single direct-match T0 interpreter loop (`vm/interp/`) with no 256-entry indirect table
//! - `Opcode::JumpLoop` back-edge merging (no redundant `IncrementLoopIteration` in loops,
//!   backward `continue` upgraded to `JumpLoop`, loop-iteration limits, interrupt handling)
//! - Tiering budget deduction and cold `tiering_safepoint` (interrupt + automatic GC in loops)
//! - Value-stack-free register-range calls (`CallReg`, `ConstructReg`) across ordinary functions,
//!   methods, optional chaining, constructors, native functions, proxies, bound functions,
//!   generators, async functions, exception cleanup, and `code_cache` v7 verification.

use boa_parser::Source;
use indoc::indoc;

use crate::{
    Context, JsValue, Script,
    error::RuntimeLimitError,
    vm::{InstructionIterator, Opcode},
};

fn eval(context: &mut Context, code: &str) -> JsValue {
    context
        .eval(Source::from_bytes(code))
        .expect("script should succeed")
}

fn collect_opcodes(code: &str, context: &mut Context) -> Vec<Opcode> {
    let script = Script::parse(Source::from_bytes(code), None, context).expect("parse script");
    let cb = script.codeblock(context).expect("compile script");
    InstructionIterator::new(&cb.bytecode)
        .map(|(_, op, _)| op)
        .collect()
}

#[test]
fn call_reg_and_construct_reg_eliminate_value_stack_opcodes() {
    let context = &mut Context::default();

    let ops = collect_opcodes(
        indoc! {r#"
            function add(a, b) { return a + b; }
            class Point { constructor(x, y) { this.x = x; this.y = y; } }
            let obj = { m(v) { return v * 2; } };
            let r1 = add(1, 2);
            let r2 = obj.m(r1);
            let p = new Point(r1, r2);
            add(p.x, p.y);
            let opt = obj?.m?.(10);
        "#},
        context,
    );

    assert!(ops.contains(&Opcode::CallReg), "must emit CallReg: {ops:?}");
    assert!(
        ops.contains(&Opcode::ConstructReg),
        "must emit ConstructReg: {ops:?}"
    );
    assert!(
        !ops.contains(&Opcode::PushFromRegister),
        "regular calls must not emit PushFromRegister: {ops:?}"
    );
    assert!(
        !ops.contains(&Opcode::PopIntoRegister),
        "regular calls must not emit PopIntoRegister: {ops:?}"
    );
    assert!(
        !ops.contains(&Opcode::Pop),
        "discarded regular calls must not emit Pop: {ops:?}"
    );
    assert!(
        !ops.contains(&Opcode::Call),
        "regular calls must not emit legacy Call: {ops:?}"
    );
    assert!(
        !ops.contains(&Opcode::New),
        "regular new must not emit legacy New: {ops:?}"
    );

    let out = eval(
        context,
        indoc! {r#"
            function add(a, b) { return a + b; }
            class Point { constructor(x, y) { this.x = x; this.y = y; } }
            let obj = { m(v) { return v * 2; } };
            let r1 = add(1, 2);
            let r2 = obj.m(r1);
            let p = new Point(r1, r2);
            add(p.x, p.y);
            let opt = obj?.m?.(10);
            r1 + r2 + p.x + p.y + opt
        "#},
    );
    // r1=3, r2=6, p.x=3, p.y=6, opt=20 => 38
    assert_eq!(out.as_i32(), Some(38));
}

#[test]
fn jump_loop_merges_back_edges_continue_and_drives_tiering_safepoints() {
    let context = &mut Context::default();

    let ops = collect_opcodes(
        indoc! {r#"
            let s = 0;
            for (let i = 0; i < 10; i++) {
                if (i === 3) continue;
                s += i;
            }
            while (s > 100) { s--; }
            do { s++; } while (s < 50);
            for (let k in { a: 1, b: 2 }) { s += k.length; }
            for (let v of [1, 2, 3]) { s += v; }
        "#},
        context,
    );

    let jump_loop_count = ops.iter().filter(|&&op| op == Opcode::JumpLoop).count();
    assert!(
        jump_loop_count >= 6,
        "all 5 loop kinds + backward continue must emit JumpLoop, got {jump_loop_count}"
    );
    assert!(
        !ops.contains(&Opcode::IncrementLoopIteration),
        "loops must no longer emit standalone IncrementLoopIteration: {ops:?}"
    );

    // Backward `continue` loop must enforce `loop_iteration_limit`!
    context.runtime_limits_mut().set_loop_iteration_limit(10);
    let err = context
        .eval(Source::from_bytes("while (true) { continue; }"))
        .expect_err("infinite continue loop must hit loop iteration limit");
    assert!(
        matches!(err.as_opaque(), None)
            && format!("{err:?}").contains(&format!("{:?}", RuntimeLimitError::LoopIteration)),
        "expected LoopIteration error, got {err:?}"
    );
    context.runtime_limits_mut().disable_loop_iteration_limit();

    // Hot loop must drive tiering_safepoint and trigger automatic GC when allocating heavily.
    let safepoints_before = context.vm.safepoint_count.get();
    let total = eval(
        context,
        indoc! {r#"
            let sum = 0;
            for (let i = 0; i < 4000; i++) {
                let tmp = { a: i, b: i + 1 };
                sum += tmp.a & 7;
            }
            sum
        "#},
    );
    assert_eq!(total.as_i32(), Some(14_000));
    assert!(
        context.vm.safepoint_count.get() > safepoints_before,
        "JumpLoop budget expiration must invoke tiering_safepoint"
    );
}

#[test]
fn call_reg_construct_reg_edge_cases_and_try_catch_stack_hygiene() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_zeal(Some(64));

    let res = eval(
        context,
        indoc! {r#"
            // Nested call argument evaluation order (left-to-right, callee before args).
            let order = [];
            function record(tag, val) { order.push(tag); return val; }
            function combine(a, b, c) { return a * 100 + b * 10 + c; }
            let combined = record("callee", combine)(
                record("a0", 1),
                record("a1", combine(0, 2, 3)),
                record("a2", 4)
            );

            // Bound function & Proxy & native function & generator & derived class via CallReg/ConstructReg.
            function mul(x, y) { return (this?.k ?? 1) * x * y; }
            const bound = mul.bind({ k: 3 }, 4);
            const proxied = new Proxy(bound, {
                apply(target, thisArg, argList) {
                    return Reflect.apply(target, thisArg, argList) + 1;
                }
            });
            class Base { constructor(x) { this.x = x; } }
            class Sub extends Base { constructor(x, y) { super(x + 1); this.y = y; } }
            const sub = new Sub(5, 7);

            function* gen(a, b) { yield a + b; return a * b; }
            const g = gen(6, 7);
            const g1 = g.next().value;
            const g2 = g.next().value;

            // Repeated failing CallReg / ConstructReg in try/catch must not leak JsStack slots.
            let errors = 0;
            for (let i = 0; i < 120; i++) {
                try { (42)(1, 2, 3); } catch (e) { errors++; }
                try { new ({})(1, 2); } catch (e) { errors++; }
                try { Base(1); } catch (e) { errors++; }
            }

            // Discarded return value from native + JS + constructor calls.
            Math.max(1, 2, 3);
            mul(2, 3);
            new Sub(1, 2);

            order.join(",") + "|" + combined + "|" + proxied(5) + "|" + sub.x + ":" + sub.y
                + "|" + g1 + ":" + g2 + "|" + errors
        "#},
    );
    // combined = 1*100 + 23*10 + 4 = 334; proxied(5) = 3*4*5 + 1 = 61; sub = 6:7; g = 13:42; errors = 360.
    assert_eq!(
        res.as_string().map(|s| s.to_std_string_escaped()),
        Some("callee,a0,a1,a2|334|61|6:7|13:42|360".to_string())
    );
    assert_eq!(
        context.vm.stack.len(),
        0,
        "JsStack must return to 0 active slots after try/catch CallReg/ConstructReg errors"
    );
}

#[test]
fn code_cache_v7_roundtrip_with_call_reg_construct_reg_and_jump_loop() {
    let source_str = indoc! {r#"
        function fib(n) {
            if (n <= 1) return n;
            return fib(n - 1) + fib(n - 2);
        }
        class Acc {
            constructor(init) { this.total = init; }
            add(v) { this.total += v; return this.total; }
        }
        let acc = new Acc(0);
        for (let i = 0; i < 8; i++) {
            if (i === 4) continue;
            acc.add(fib(i));
        }
        acc.total
    "#};

    let ctx1 = &mut Context::default();
    let script1 = Script::parse(Source::from_bytes(source_str), None, ctx1).expect("parse");
    let bytes = script1
        .code_cache(ctx1)
        .expect("encode code cache v7")
        .expect("script should be cacheable");
    let expected = script1.evaluate(ctx1).expect("eval original");

    let ctx2 = &mut Context::default();
    ctx2.heap_mut().set_verify_on_gc(true);
    ctx2.heap_mut().set_move_all(true);
    let script2 = Script::from_code_cache(&bytes, source_str, None, None, ctx2).expect("decode v7");
    let actual = script2.evaluate(ctx2).expect("eval cached");
    assert_eq!(actual, expected);
    // fib(0..7) minus fib(4)=3 => (0+1+1+2+5+8+13) = 30
    assert_eq!(actual.as_i32(), Some(30));
}

#[test]
fn call_reg_and_construct_reg_do_not_pin_temporary_args_across_gc() {
    use crate::{NativeFunction, js_string, property::Attribute};

    let ctx = &mut Context::default();
    let gc_fn = NativeFunction::from_fn_ptr(|_, _, context| {
        context.clear_kept_objects();
        context.collect_heap();
        Ok(JsValue::undefined())
    });
    ctx.register_global_property(
        js_string!("gcNow"),
        gc_fn.to_js_function(ctx.realm()),
        Attribute::all(),
    )
    .expect("register gcNow");

    let res = eval(
        ctx,
        indoc! {r"
            function inspect(v) { return typeof v; }
            function Box(v) { this.kind = typeof v; }

            function testPlainArg() {
                let obj = { tag: 1 };
                const wr = new WeakRef(obj);
                inspect(obj);
                obj = null;
                gcNow();
                return wr.deref() === undefined;
            }

            function testReceiverAndArg() {
                let obj = {
                    tag: 2,
                    ping(x) { return x.tag; },
                };
                const wr = new WeakRef(obj);
                obj.ping(obj);
                obj = null;
                gcNow();
                return wr.deref() === undefined;
            }

            function testConstructArg() {
                let obj = { tag: 3 };
                const wr = new WeakRef(obj);
                new Box(obj);
                obj = null;
                gcNow();
                return wr.deref() === undefined;
            }

            [testPlainArg(), testReceiverAndArg(), testConstructArg()].join(',')
        "},
    );
    assert_eq!(
        res.as_string()
            .map(|s| s.to_std_string_escaped())
            .as_deref(),
        Some("true,true,true")
    );
}
