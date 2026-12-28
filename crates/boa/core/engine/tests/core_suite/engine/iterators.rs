use boa_parser::Source;
use indoc::indoc;

use crate::{
    Context, JsValue, TestAction,
    builtins::map::{MapIterator, map_iterator::RawMapStep, ordered_map::OrderedMap},
    run_test_actions,
};

#[test]
fn map_raw_step_empty_map_locks_survive_growth_and_gc() {
    let ctx = &mut Context::default();
    ctx.heap_mut().set_generational(true);
    ctx.heap_mut().set_verify_on_gc(true);
    ctx.heap_mut().set_move_all(true);
    let map = ctx
        .eval(Source::from_bytes("const m = new Map(); m"))
        .expect("create empty map")
        .as_object()
        .expect("map");
    let entries = |ctx: &mut Context| {
        ctx.eval(Source::from_bytes("m.entries()"))
            .expect("create iterator")
            .as_object()
            .expect("iterator")
    };
    let a = entries(ctx);
    let b = entries(ctx);
    ctx.collect_heap();
    ctx.eval(Source::from_bytes("m.set(1, {}).set(2, { id: 22 }); 0"))
        .expect("insert after creating both iterators");
    ctx.collect_heap_minor();
    let step = |it: &crate::JsObject| MapIterator::advance_raw_cell(it.cell_ptr());
    assert!(matches!(
        step(&b),
        RawMapStep::Next(k, Some(_)) if k.as_i32() == Some(1)
    ));
    ctx.eval(Source::from_bytes("m.delete(1)")).expect("delete");
    assert!(matches!(
        step(&a),
        RawMapStep::Next(k, Some(_)) if k.as_i32() == Some(2)
    ));
    assert!(matches!(step(&a), RawMapStep::Done));
    let span = || {
        map.downcast_ref::<OrderedMap<JsValue>>()
            .expect("map")
            .full_len()
    };
    // b 的游标仍指向原索引 1，a 结束时不能压缩墓碑。
    assert_eq!(span(), 2);
    ctx.collect_heap();
    assert!(matches!(
        step(&b),
        RawMapStep::Next(k, Some(_)) if k.as_i32() == Some(2)
    ));
    assert!(matches!(step(&b), RawMapStep::Done));
    assert_eq!(span(), 1);
    assert_eq!(
        ctx.eval(Source::from_bytes("m.get(2).id")).expect("read"),
        JsValue::new(22)
    );
}

#[test]
fn map_raw_step_respects_exclusive_borrows() {
    let ctx = &mut Context::default();
    let iter = ctx
        .eval(Source::from_bytes(
            "const map = new Map([[1, 11], [2, 22]]); map.entries()",
        ))
        .expect("create entries iterator")
        .as_object()
        .expect("iterator");
    let map = ctx
        .eval(Source::from_bytes("map"))
        .expect("get map")
        .as_object()
        .expect("map");
    let step = || MapIterator::advance_raw_cell(iter.cell_ptr());
    assert!(matches!(
        MapIterator::advance_raw_cell(map.cell_ptr()),
        RawMapStep::NotApplicable
    ));
    let shared = iter.downcast_ref::<MapIterator>().expect("shared");
    assert!(matches!(step(), RawMapStep::NotApplicable));
    drop(shared);
    let exclusive = iter.downcast_mut::<MapIterator>().expect("exclusive");
    assert!(matches!(step(), RawMapStep::NotApplicable));
    drop(exclusive);
    let writing = map
        .downcast_mut::<OrderedMap<JsValue>>()
        .expect("map write");
    assert!(matches!(step(), RawMapStep::NotApplicable));
    drop(writing);
    assert!(matches!(
        step(),
        RawMapStep::Next(k, Some(v)) if k.as_i32() == Some(1) && v.as_i32() == Some(11)
    ));
    ctx.eval(Source::from_bytes("map.delete(2)"))
        .expect("delete");
    let shared = iter.downcast_ref::<MapIterator>().expect("held at end");
    assert!(matches!(step(), RawMapStep::NotApplicable));
    drop(shared);
    let span = || {
        map.downcast_ref::<OrderedMap<JsValue>>()
            .expect("map")
            .full_len()
    };
    assert_eq!(span(), 2);
    assert!(matches!(step(), RawMapStep::Done));
    assert_eq!(span(), 1);
    ctx.eval(Source::from_bytes("map.set(3, 33)"))
        .expect("append");
    assert!(matches!(step(), RawMapStep::Done));
}

#[cfg(feature = "jit")]
#[test]
fn map_raw_step_entry_guard_keeps_keys_iterator_position() {
    let ctx = &mut Context::default();
    let keys = ctx
        .eval(Source::from_bytes("new Map([[7, 8]]).keys()"))
        .expect("create keys iterator")
        .as_object()
        .expect("keys");
    assert!(matches!(
        MapIterator::advance_entry_raw_cell(keys.cell_ptr()),
        RawMapStep::NotApplicable
    ));
    assert!(matches!(
        MapIterator::advance_raw_cell(keys.cell_ptr()),
        RawMapStep::Next(k, None) if k.as_i32() == Some(7)
    ));
}

#[test]
fn map_raw_step_tracks_mutation_and_moving_gc() {
    let ctx = &mut Context::default();
    #[cfg(feature = "jit")]
    ctx.jit_options_mut().apply_tier(crate::vm::TierMode::T0);
    check_map_iteration(ctx);
}

#[cfg(feature = "jit")]
#[test]
fn map_raw_step_tracks_mutation_and_moving_gc_t2_eager() {
    let ctx = &mut Context::default();
    ctx.jit_options_mut()
        .apply_tier(crate::vm::TierMode::T2Eager);
    check_map_iteration(ctx);
}

fn check_map_iteration(ctx: &mut Context) {
    ctx.heap_mut().set_verify_on_gc(true);
    ctx.heap_mut().set_move_all(true);
    let gc = crate::NativeFunction::from_fn_ptr(|_, _, ctx| {
        ctx.collect_heap();
        Ok(JsValue::undefined())
    });
    ctx.register_global_builtin_callable(crate::js_string!("__move"), 0, gc)
        .expect("register __move");
    let result = ctx
        .eval(Source::from_bytes(
            r#"
        function scan(move) {
            const map = new Map([[1, {id: 1}], [2, {id: 2}], [3, {id: 3}]]);
            const it = map.entries();
            let count = 0;
            for (const [k, item] of it) {
                const expected = count === 1 ? 3 : count === 2 ? 2 : count + 1;
                if (k !== expected || item.id !== k || ++count > 131) return false;
                if (k === 1) {
                    map.delete(2);
                    map.set(2, {id: 2});
                    if (move) __move();
                } else if (k === 2) {
                    map.clear();
                    for (let i = 4; i <= 131; ++i) map.set(i, {id: i});
                    if (move) __move();
                }
            }
            map.set(132, {id: 132});
            return count === 131 && it.next().done;
        }
        for (let i = 0; i < 16; ++i) if (!scan(false)) throw Error("warmup");
        scan(true)
        "#,
        ))
        .expect("iterate a changing map");
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn iterator_close_in_continue_before_jobs() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
            var actual = [];

            var iter = {
                [Symbol.iterator]() {
                    return this;
                },
                next() {
                    actual.push("call next");
                    return {
                        done: false,
                    };
                },
                get return() {
                    actual.push("get return");
                    return function () {
                        actual.push("return call");
                        return {
                            done: true
                        }
                    }
                }
            };

            Promise.resolve(0)
                .then(() => actual.push("tick 1"))
                .then(() => actual.push("tick 2"));

            void async function f() {
                actual.push("async fn start");
                let count = 0;
                loop: while (count === 0) {
                    count++;
                    for (_ of iter) {
                        continue loop;
                    }
                }
                actual.push("async fn end");
            }();
        "#}),
        TestAction::inspect_context(|ctx| ctx.run_jobs().unwrap()),
        TestAction::assert(indoc! {r#"
            arrayEquals(
                actual,
                [
                    "async fn start",
                    "call next",
                    "get return",
                    "return call",
                    "async fn end",
                    "tick 1",
                    "tick 2",
                ]
            )
            "#}),
    ]);
}

#[test]
fn async_iterator_close_in_continue_is_awaited() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
            var actual = [];

            var asyncIter = {
                [Symbol.asyncIterator]() {
                    return this;
                },
                next() {
                    actual.push("async call next");
                    return {
                        done: false,
                    };
                },
                get return() {
                    actual.push("get async return");
                    return function () {
                        actual.push("async return call");
                        return {
                            done: true
                        };
                    }
                }
            };

            Promise.resolve(0)
                .then(() => actual.push("tick 1"))
                .then(() => actual.push("tick 2"))
                .then(() => actual.push("tick 3"));

            void async function f() {
                actual.push("async fn start");
                let count = 0;
                loop: while (count === 0) {
                    count++;
                    for await (__ of asyncIter) {
                        continue loop;
                    }
                }
                actual.push("async fn end");
            }();
        "#}),
        TestAction::inspect_context(|ctx| ctx.run_jobs().unwrap()),
        TestAction::assert(indoc! {r#"
            arrayEquals(
                actual,
                [
                    "async fn start",
                    "async call next",
                    "tick 1",
                    "get async return",
                    "async return call",
                    "tick 2",
                    "async fn end",
                    "tick 3"
                ]
            )
        "#}),
    ]);
}

#[test]
fn mixed_iterators_close_in_continue() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
            var actual = [];

            var iter = {
                [Symbol.iterator]() {
                    return this;
                },
                next() {
                    actual.push("call next");
                    return {
                        done: false,
                    };
                },
                get return() {
                    actual.push("get return");
                    return function () {
                        actual.push("return call");
                        return {
                            done: true
                        }
                    }
                }
            };

            var asyncIter = {
                [Symbol.asyncIterator]() {
                    return this;
                },
                next() {
                    actual.push("async call next");
                    return {
                        done: false,
                    };
                },
                get return() {
                    actual.push("get async return");
                    return function () {
                        actual.push("async return call");
                        return {
                            done: true
                        };
                    }
                }
            };

            Promise.resolve(0)
                .then(() => actual.push("tick 1"))
                .then(() => actual.push("tick 2"))
                .then(() => actual.push("tick 3"));

            void async function f() {
                actual.push("async fn start");
                let count = 0;
                loop: while (count === 0) {
                    count++;
                    for (_ of iter) {
                        for await (__ of asyncIter) {
                            continue loop;
                        }
                    }
                }
                actual.push("async fn end");
            }();
        "#}),
        TestAction::inspect_context(|ctx| ctx.run_jobs().unwrap()),
        TestAction::assert(indoc! {r#"
            arrayEquals(
                actual,
                [
                    "async fn start",
                    "call next",
                    "async call next",
                    "tick 1",
                    "get async return",
                    "async return call",
                    "tick 2",
                    "get return",
                    "return call",
                    "async fn end",
                    "tick 3",
                ]
            )
        "#}),
    ]);
}

#[test]
fn string_iteration_yields_each_code_point() {
    run_test_actions([
        TestAction::assert(indoc! {r#"
            const text = 'a\u00e9\u00ff\u0100\u20ac\ud83d\ude00\ud83dz\ude00 \u0000';
            const seen = [...text];
            seen.map((c) => c.codePointAt(0)).join() === '97,233,255,256,8364,128512,55357,122,56832,32,0'
                && seen.map((c) => c.length).join() === '1,1,1,1,1,2,1,1,1,1,1'
        "#}),
        TestAction::assert(indoc! {r#"
            let all = '';
            for (let code = 0; code < 256; code++) {
                const ch = String.fromCharCode(code);
                const [first] = ch + ch;
                if (first !== ch || first.length !== 1 || first.charCodeAt(0) !== code) throw code;
                all += first;
            }
            const wide = '\u20ac' + all;
            [...wide].length === 257 && [...wide].slice(1).join('') === all
        "#}),
    ]);
}
