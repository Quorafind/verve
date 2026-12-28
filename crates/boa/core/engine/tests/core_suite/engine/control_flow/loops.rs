use crate::{JsNativeErrorKind, TestAction, run_test_actions};
use boa_macros::js_str;
use indoc::indoc;

#[test]
fn do_while_loop() {
    run_test_actions([
        TestAction::assert_eq(
            indoc! {r#"
                a = 0;
                do {
                    a += 1;
                } while (a < 10);
                a
            "#},
            10,
        ),
        TestAction::assert_eq(
            indoc! {r#"
                pow = 0;
                b = 1;
                do {
                    pow += 1;
                    b *= 2;
                } while (pow < 8);
                b
            "#},
            256,
        ),
    ]);
}

#[test]
fn do_while_loop_at_least_once() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            a = 0;
            do
            {
                a += 1;
            }
            while (false);
            a
        "#},
        1,
    )]);
}

#[test]
fn do_while_post_inc() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            var i = 0;
            do {} while(i++ < 10) i;
        "#},
        11,
    )]);
}

#[test]
fn do_while_in_block() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            {
                var i = 0;
                do {
                    i += 1;
                }
                while(false);
                i;
            }
        "#},
        1,
    )]);
}

#[test]
fn for_loop() {
    run_test_actions([
        TestAction::assert_eq(
            indoc! {r#"
                {
                    const a = ['h', 'e', 'l', 'l', 'o'];
                    let b = '';
                    for (let i = 0; i < a.length; i++) {
                        b = b + a[i];
                    }
                    b
                }
            "#},
            js_str!("hello"),
        ),
        TestAction::assert_eq(
            indoc! {r#"
                {
                    let a = 0;
                    let i = 0;
                    for (;i < 10;) {
                        a = a + i;
                        i++;
                    }
                    a
                }
            "#},
            45,
        ),
        TestAction::assert_eq(
            indoc! {r#"
                {
                    let a = 0
                    for (;false;) {
                        a++;
                    }
                    a
                }
            "#},
            0,
        ),
    ]);
}

#[test]
fn for_loop_iteration_variable_does_not_leak() {
    run_test_actions([TestAction::assert_native_error(
        indoc! {r#"
            for (let i = 0;false;) {}
            i
        "#},
        JsNativeErrorKind::Reference,
        "i is not defined",
    )]);
}

#[test]
fn test_invalid_break_target() {
    run_test_actions([TestAction::assert_native_error(
        indoc! {r#"
            while (false) {
                break nonexistent;
            }
        "#},
        JsNativeErrorKind::Syntax,
        "undefined break target: nonexistent at line 1, col 1",
    )]);
}

#[test]
fn try_break_finally_edge_cases() {
    let scenario = r#"
        var a;
        var b;
        {
            while (true) {
                try {
                    try {
                        break;
                    } catch(a) {
                    } finally {
                    }
                } finally {
                }
            }
        }

        {
            while (true) {
                try {
                    try {
                        throw "b";
                    } catch (b) {
                        break;
                    } finally {
                        a = "foo"
                    }
                } finally {
                }
            }
        }

        {
            while (true) {
                try {
                    try {
                    } catch (c) {
                    } finally {
                        b = "bar"
                        break;
                    }
                } finally {
                }
            }
        }
        a + b
    "#;

    run_test_actions([TestAction::assert_eq(scenario, js_str!("foobar"))]);
}

#[test]
fn try_break_labels() {
    let scenario = r#"
        {
            var str = '';

            outer: {
                foo: {
                    bar: {
                        while (true) {
                            try {
                                try {
                                    break;
                                } catch(f) {
                                } finally {
                                    str = "fin";
                                    break foo;
                                    str += "This won't execute";
                                }
                            } finally {
                                str = str + "ally!"
                                break bar;
                            }
                        }
                        str += " oh no";
                    }
                    str += " :)";
                }
            }
            str
        }
    "#;

    run_test_actions([TestAction::assert_eq(scenario, js_str!("finally! :)"))]);
}

#[test]
fn break_nested_labels_loops_and_try() {
    let scenario = r#"
        function nestedLabels(x) {
            let str = "";
            foo: {
                spacer: {
                    bar: {
                        while(true) {
                            try {
                                try {
                                    break spacer;
                                } finally {
                                    str = "foo";
                                }
                            } catch(h) {} finally {
                                str += "bar"
                                if (x === true) {
                                    break foo;
                                } else {
                                    break bar;
                                }
                            }
                        }
                        str += " broke-while"
                    }
                    str += " broke-bar"
                }
                str += " broke-spacer"
            }
            str += " broke-foo";
            return str
        }
    "#;

    run_test_actions([
        TestAction::run(scenario),
        TestAction::assert_eq("nestedLabels(true)", js_str!("foobar broke-foo")),
        TestAction::assert_eq(
            "nestedLabels(false)",
            js_str!("foobar broke-bar broke-spacer broke-foo"),
        ),
    ]);
}

#[test]
fn break_environment_gauntlet() {
    // test that break handles popping environments correctly.
    let scenario = r#"
        let a = 0;

        while(true) {
            break;
        }

        while(true) break

        do {break} while(true);

        while (a < 3) {
            let a = 1;
            if (a == 1) {
                break;
            }

            let b = 2;
        }

        {
            b = 0;
            do {
                b = 2
                if (b == 2) {
                    break;
                }
                b++
            } while( i < 3);

            let c = 1;
        }

        {
            for (let r = 0; r< 3; r++) {
                if (r == 2) {
                    break;
                }
            }
        }

        basic: for (let a = 0; a < 2; a++) {
            break;
        }

        {
            let result = true;
            {
                let x = 2;
                L: {
                    let x = 3;
                    result &&= (x === 3);
                    break L;
                    result &&= (false);
                }
                result &&= (x === 2);
            }
            result;
        }

        {
            var str = "";

            far_outer: {
                outer: for (let i = 0; i < 5; i++) {
                    inner: for (let b = 5; b < 10; b++) {
                        if (b === 7) {
                            break far_outer;
                        }
                        str = str + b;
                    }
                    str = str + i;
                }
            }
            str
        }

        {
            for (let r = 0; r < 2; r++) {
                str = str + r
            }
        }

        {
            let result = "";
            lab_block: {
                try {
                    result = "try_block";
                    break lab_block;
                    result = "did not break"
                } catch (err) {}
            }
            str = str + result
            str
        }
    "#;

    run_test_actions([TestAction::assert_eq(scenario, js_str!("5601try_block"))]);
}

#[test]
fn while_loop_late_break() {
    // Ordering with statement before the break.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            let a = 1;
            while (a < 5) {
                a++;
                if (a == 3) {
                    break;
                }
            }
            a;
        "#},
        3,
    )]);
}

#[test]
fn while_loop_early_break() {
    // Ordering with statements after the break.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            let a = 1;
            while (a < 5) {
                if (a == 3) {
                    break;
                }
                a++;
            }
            a;
        "#},
        3,
    )]);
}

#[test]
fn for_loop_break() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            let a = 1;
            for (; a < 5; a++) {
                if (a == 3) {
                    break;
                }
            }
            a;
        "#},
        3,
    )]);
}

#[test]
fn for_loop_return() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            function foo() {
                for (let a = 1; a < 5; a++) {
                    if (a == 3) {
                        return a;
                    }
                }
            }
            foo();
        "#},
        3,
    )]);
}

#[test]
fn do_loop_late_break() {
    // Ordering with statement before the break.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            let a = 1;
            do {
                a++;
                if (a == 3) {
                    break;
                }
            } while (a < 5);
            a;
        "#},
        3,
    )]);
}

#[test]
fn do_loop_early_break() {
    // Ordering with statements after the break.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            let a = 1;
            do {
                if (a == 3) {
                    break;
                }
                a++;
            } while (a < 5);
            a;
        "#},
        3,
    )]);
}

#[test]
fn break_out_of_inner_loop() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var a = 0, b = 0;
                for (let i = 0; i < 2; i++) {
                    a++;
                    for (let j = 0; j < 10; j++) {
                        b++;
                        if (j == 3)
                            break;
                    }
                    a++;
                }
            "#}),
        TestAction::assert_eq("a", 4),
        TestAction::assert_eq("b", 8),
    ]);
}

#[test]
fn continue_inner_loop() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var a = 0, b = 0;
                for (let i = 0; i < 2; i++) {
                    a++;
                    for (let j = 0; j < 10; j++) {
                        if (j < 3)
                            continue;
                        b++;
                    }
                    a++;
                }
            "#}),
        TestAction::assert_eq("a", 4),
        TestAction::assert_eq("b", 14),
    ]);
}

#[test]
fn for_loop_continue_out_of_switch() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var a = 0, b = 0, c = 0;
                for (let i = 0; i < 3; i++) {
                    a++;
                    switch (i) {
                        case 0:
                            continue;
                            c++;
                        case 1:
                            continue;
                        case 5:
                            c++;
                    }
                    b++;
                }
            "#}),
        TestAction::assert_eq("a", 3),
        TestAction::assert_eq("b", 1),
        TestAction::assert_eq("c", 0),
    ]);
}

#[test]
fn while_loop_continue() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var i = 0, a = 0, b = 0;
                while (i < 3) {
                    i++;
                    if (i < 2) {
                        a++;
                        continue;
                    }
                    b++;
                }
            "#}),
        TestAction::assert_eq("a", 1),
        TestAction::assert_eq("b", 2),
    ]);
}

#[test]
fn do_while_loop_continue() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var i = 0, a = 0, b = 0;
                do {
                    i++;
                    if (i < 2) {
                        a++;
                        continue;
                    }
                    b++;
                } while (i < 3)
            "#}),
        TestAction::assert_eq("a", 1),
        TestAction::assert_eq("b", 2),
    ]);
}

#[test]
fn for_of_loop_declaration() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var result = 0;
                for (i of [1, 2, 3]) {
                    result = i;
                }
            "#}),
        TestAction::assert_eq("result", 3),
        TestAction::assert_eq("i", 3),
    ]);
}

#[test]
fn for_of_loop_var() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var result = 0;
                for (var i of [1, 2, 3]) {
                    result = i;
                }
            "#}),
        TestAction::assert_eq("result", 3),
        TestAction::assert_eq("i", 3),
    ]);
}

#[test]
fn for_of_loop_let() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var result = 0;
                for (let i of [1, 2, 3]) {
                    result = i;
                }
            "#}),
        TestAction::assert_eq("result", 3),
        TestAction::assert_native_error("i", JsNativeErrorKind::Reference, "i is not defined"),
    ]);
}

#[test]
fn for_of_loop_const() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var result = 0;
                for (let i of [1, 2, 3]) {
                    result = i;
                }
            "#}),
        TestAction::assert_eq("result", 3),
        TestAction::assert_native_error("i", JsNativeErrorKind::Reference, "i is not defined"),
    ]);
}

#[test]
fn for_of_loop_break() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var result = 0;
                for (var i of [1, 2, 3]) {
                    if (i > 1)
                        break;
                    result = i
                }
            "#}),
        TestAction::assert_eq("result", 1),
        TestAction::assert_eq("i", 2),
    ]);
}

#[test]
fn for_of_loop_continue() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var result = 0;
                for (var i of [1, 2, 3]) {
                    if (i == 3)
                        continue;
                    result = i
                }
            "#}),
        TestAction::assert_eq("result", 2),
        TestAction::assert_eq("i", 3),
    ]);
}

#[test]
fn for_of_loop_return() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                function foo() {
                    for (i of [1, 2, 3]) {
                        if (i > 1)
                            return i;
                    }
                }
            "#}),
        TestAction::assert_eq("foo()", 2),
    ]);
}

#[test]
fn for_loop_break_label() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            var str = "";

            outer: for (let i = 0; i < 5; i++) {
                inner: for (let b = 0; b < 5; b++) {
                    if (b === 2) {
                    break outer;
                    }
                    str = str + b;
                }
                str = str + i;
            }
            str
        "#},
        js_str!("01"),
    )]);
}

#[test]
fn for_loop_continue_label() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            var count = 0;
            label: for (let x = 0; x < 10;) {
                while (true) {
                    x++;
                    count++;
                    continue label;
                }
            }
            count
        "#},
        10,
    )]);
}

#[test]
fn for_in_declaration() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                let result = [];
                let obj = { a: "a", b: 2};
                var i;
                for (i in obj) {
                    result = result.concat([i]);
                }
            "#}),
        TestAction::assert("arrayEquals(result, ['a', 'b'])"),
    ]);
}

#[test]
fn for_in_var_object() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                let result = [];
                let obj = { a: "a", b: 2};
                for (var i in obj) {
                    result = result.concat([i]);
                }
            "#}),
        TestAction::assert("arrayEquals(result, ['a', 'b'])"),
    ]);
}

#[test]
fn for_in_var_array() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                let result = [];
                let arr = ["a", "b"];
                for (var i in arr) {
                    result = result.concat([i]);
                }
            "#}),
        TestAction::assert("arrayEquals(result, ['0', '1'])"),
    ]);
}

#[test]
fn for_in_let_object() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                let result = [];
                let obj = { a: "a", b: 2};
                for (let i in obj) {
                    result = result.concat([i]);
                }
            "#}),
        TestAction::assert("arrayEquals(result, ['a', 'b'])"),
    ]);
}

#[test]
fn for_in_const_array() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                let result = [];
                let arr = ["a", "b"];
                for (const i in arr) {
                    result = result.concat([i]);
                }
            "#}),
        TestAction::assert("arrayEquals(result, ['0', '1'])"),
    ]);
}

#[test]
fn for_in_break_label() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            var str = "";

            outer: for (let i in [1, 2]) {
                inner: for (let b in [2, 3, 4]) {
                    if (b === "1") {
                        break outer;
                    }
                    str = str + b;
                }
                str = str + i;
            }
            str
        "#},
        js_str!("0"),
    )]);
}

#[test]
fn for_in_continue_label() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            var str = "";

            outer: for (let i in [1, 2]) {
                inner: for (let b in [2, 3, 4]) {
                    if (b === "1") {
                        continue outer;
                    }
                    str = str + b;
                }
                str = str + i;
            }
            str
        "#},
        js_str!("00"),
    )]);
}

#[test]
fn for_in_reused_validity_survives_gc_and_prototype_changes() {
    use crate::{Context, JsValue, NativeFunction, js_string};
    use boa_parser::Source;

    let mut ctx = Context::default();
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);
    ctx.register_global_callable(
        js_string!("moveHeap"),
        0,
        NativeFunction::from_fn_ptr(|_, _, ctx| {
            ctx.collect_heap();
            Ok(JsValue::undefined())
        }),
    )
    .expect("register moving GC callback");
    let result = ctx
        .eval(Source::from_bytes(indoc! {r#"
            const parent = {};
            const obj = Object.create(parent);
            obj.a = 1;
            Object.defineProperty(obj, 'hidden', { value: 2 });
            obj.b = 3;
            obj.c = 4;
            function keys(o) {
                const out = [];
                for (const k in o) out.push(k);
                return out.join(',');
            }
            const before = keys(obj);
            moveHeap();
            const during = [];
            for (const k in obj) {
                during.push(k);
                if (k === 'a') {
                    moveHeap();
                    Object.setPrototypeOf(parent, { hidden: 5, extra: 6 });
                    moveHeap();
                }
            }
            Object.setPrototypeOf(parent, null);
            const refreshed = keys(obj);
            const after = [];
            for (const k in obj) {
                after.push(k);
                if (k === 'a') delete obj.b;
            }
            const proxy = new Proxy(obj, {
                ownKeys() { return ['c', 'hidden', 'a']; }
            });
            [before, during.join(','), refreshed, after.join(','), keys(proxy)].join('|')
        "#}))
        .expect("enumerate across moving GC and invalidation");
    assert_eq!(
        result.as_string().expect("string").to_std_string_escaped(),
        "a,b,c|a,b,c,extra|a,b,c|a,c|c,a"
    );
}

#[test]
fn for_in_fast_path_and_deopt_edge_cases() {
    run_test_actions([
        // Plain object & null-prototype object.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const a = { x: 1, y: 2, z: 3 };
                    const b = Object.create(null);
                    b.p = 10; b.q = 20;
                    const keys = [];
                    for (const k in a) keys.push(k);
                    for (const k in b) keys.push(k);
                    return keys.join(',');
                })()
            "#},
            js_str!("x,y,z,p,q"),
        ),
        // Deleting an unvisited key and turning an unvisited key non-enumerable during iteration.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const obj = { a: 1, b: 2, c: 3, d: 4 };
                    const keys = [];
                    for (const k in obj) {
                        keys.push(k);
                        if (k === 'a') {
                            delete obj.b;
                            Object.defineProperty(obj, 'c', { enumerable: false });
                        }
                    }
                    return keys.join(',');
                })()
            "#},
            js_str!("a,d"),
        ),
        // Non-enumerable own property shadows a key later added to Object.prototype during iteration.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const obj = { a: 1 };
                    Object.defineProperty(obj, 'hidden', { value: 2, enumerable: false, configurable: true });
                    obj.b = 3;
                    const keys = [];
                    try {
                        for (const k in obj) {
                            keys.push(k);
                            if (k === 'a') {
                                Object.prototype.hidden = 99;
                                Object.prototype.extra = 100;
                            }
                        }
                    } finally {
                        delete Object.prototype.hidden;
                        delete Object.prototype.extra;
                    }
                    return keys.join(',');
                })()
            "#},
            js_str!("a,b,extra"),
        ),
        // Proxy traps and inherited enumerable properties.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const parent = { p1: 1, p2: 2 };
                    const child = Object.create(parent);
                    child.c1 = 3;
                    Object.defineProperty(child, 'p1', { value: 9, enumerable: false });
                    const out = [];
                    for (const k in child) out.push(k);
                    const proxy = new Proxy({ m: 1, n: 2 }, {
                        ownKeys() { return ['n', 'm']; },
                    });
                    for (const k in proxy) out.push(k);
                    return out.join(',');
                })()
            "#},
            js_str!("c1,p2,n,m"),
        ),
        // Hot loop triggering JIT with for..in fast path + mid-loop deletion deopt.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    function sumKeys(o) {
                        let s = 0;
                        for (const k in o) s += o[k];
                        return s;
                    }
                    let total = 0;
                    const o = { a: 1, b: 2, c: 3 };
                    for (let i = 0; i < 600; i++) total += sumKeys(o);
                    return total;
                })()
            "#},
            3600,
        ),
    ]);
}
