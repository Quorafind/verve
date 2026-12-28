use crate::{
    JsNativeErrorKind, JsValue, TestAction,
    error::JsNativeError,
    heap::HeapObj,
    js_string,
    native_function::NativeFunction,
    object::{FunctionObjectBuilder, JsObject},
    property::{Attribute, PropertyDescriptor},
    run_test_actions,
};
use boa_macros::js_str;
use indoc::indoc;

#[allow(clippy::float_cmp)]
#[test]
fn arguments_object() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                function jason(a, b) {
                    return arguments[0];
                }
            "#}),
        TestAction::assert_eq("jason(100, 6)", 100),
    ]);
}

#[test]
fn self_mutating_function_when_calling() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                function x() {
                    x.y = 3;
                }
                x();
            "#}),
        TestAction::assert_eq("x.y", 3),
    ]);
}

#[test]
fn self_mutating_function_when_constructing() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                function x() {
                    x.y = 3;
                }
                new x();
            "#}),
        TestAction::assert_eq("x.y", 3),
    ]);
}

#[test]
fn function_prototype() {
    run_test_actions([
        TestAction::assert_eq("Function.prototype.name", js_string!()),
        TestAction::assert_eq("Function.prototype.length", 0),
        TestAction::assert_eq("Function.prototype()", JsValue::undefined()),
        TestAction::assert_eq(
            "Function.prototype(1, '', new String(''))",
            JsValue::undefined(),
        ),
        TestAction::assert_native_error(
            "new Function.prototype()",
            JsNativeErrorKind::Type,
            "not a constructor",
        ),
    ]);
}

#[test]
fn function_prototype_call() {
    run_test_actions([TestAction::assert_eq(
        "Object.prototype.toString.call(new Error())",
        js_str!("[object Error]"),
    )]);
}

#[test]
fn function_prototype_call_throw() {
    run_test_actions([TestAction::assert_native_error(
        indoc! {r#"
            let call = Function.prototype.call;
            call(call)
        "#},
        JsNativeErrorKind::Type,
        "undefined is not a function",
    )]);
}

#[test]
fn function_prototype_call_multiple_args() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            function f(a, b) {
                this.a = a;
                this.b = b;
            }
            let o = {a: 0, b: 0};
            f.call(o, 1, 2);
        "#}),
        TestAction::assert_eq("o.a", 1),
        TestAction::assert_eq("o.b", 2),
    ]);
}

#[test]
fn function_prototype_apply() {
    run_test_actions([
        TestAction::run("const numbers = [6, 7, 3, 4, 2]"),
        TestAction::assert_eq("Math.max.apply(null, numbers)", 7),
        TestAction::assert_eq("Math.min.apply(null, numbers)", 2),
    ]);
}

#[test]
fn function_prototype_apply_on_object() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                function f(a, b) {
                    this.a = a;
                    this.b = b;
                }
                let o = {a: 0, b: 0};
                f.apply(o, [1, 2]);
            "#}),
        TestAction::assert_eq("o.a", 1),
        TestAction::assert_eq("o.b", 2),
    ]);
}

#[test]
fn closure_capture_clone() {
    run_test_actions([
        TestAction::inspect_context(|ctx| {
            let string = js_string!("Hello");
            let object = JsObject::with_object_proto(ctx.intrinsics());
            object
                .define_property_or_throw(
                    js_string!("key"),
                    PropertyDescriptor::builder()
                        .value(js_string!(" world!"))
                        .writable(false)
                        .enumerable(false)
                        .configurable(false),
                    ctx,
                )
                .unwrap();

            let func = FunctionObjectBuilder::new(
                ctx.realm(),
                NativeFunction::from_copy_closure_with_captures(
                    |_, _, captures, context| {
                        let (string, object) = &captures;

                        let hw = js_string!(
                            string,
                            &object
                                .to_js_object()
                                .__get_own_property__(
                                    &js_string!("key").into(),
                                    &mut context.into()
                                )?
                                .and_then(|prop| prop.value().and_then(JsValue::as_string))
                                .ok_or_else(
                                    || JsNativeError::typ().with_message("invalid `key` property")
                                )?
                        );
                        Ok(hw.into())
                    },
                    (string, HeapObj::from_js_object(object)),
                ),
            )
            .name(js_str!("closure"))
            .build();

            ctx.register_global_property(js_str!("closure"), func, Attribute::default())
                .unwrap();
        }),
        TestAction::assert_eq("closure()", js_str!("Hello world!")),
    ]);
}

#[test]
fn function_constructor_early_errors_super() {
    run_test_actions([
        TestAction::assert_native_error(
            "Function('super()')()",
            JsNativeErrorKind::Syntax,
            "invalid `super` call",
        ),
        TestAction::assert_native_error(
            "Function('super.a')()",
            JsNativeErrorKind::Syntax,
            "invalid `super` reference",
        ),
    ]);
}

/// `Function.prototype.toString` returns a function's source text, a class constructor's
/// included: libraries tell classes from functions with `/^class[\s{]/`.
#[test]
fn function_prototype_to_string_source_text() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            const str = (f) => Function.prototype.toString.call(f);
            class A{}
            class D extends A { constructor() { super(); } static s() {} get g() { return 1; } }
            const C = class /* c */ { m() {} };
        "#}),
        TestAction::assert_eq("str(A)", js_str!("class A{}")),
        TestAction::assert_eq(
            "str(class B extends Object { x(){} })",
            js_str!("class B extends Object { x(){} }"),
        ),
        TestAction::assert_eq("str(C)", js_str!("class /* c */ { m() {} }")),
        TestAction::assert(r"/^class[\s{]/.test(str(D)) && str(D).endsWith('return 1; } }')"),
        TestAction::assert_eq("str(D.s)", js_str!("s() {}")),
        TestAction::assert_eq(
            "str(Object.getOwnPropertyDescriptor(D.prototype, 'g').get)",
            js_str!("get g() { return 1; }"),
        ),
        TestAction::assert_eq("str(({ m() { return 1 } }).m)", js_str!("m() { return 1 }")),
        TestAction::assert_eq("str(async () => 1)", js_str!("async () => 1")),
        TestAction::assert_eq("str(function* g() {})", js_str!("function* g() {}")),
        TestAction::assert_eq(
            "str(async function af() {})",
            js_str!("async function af() {}"),
        ),
        TestAction::assert_eq(
            "str(new Function('a', 'b', 'return a'))",
            js_str!("function anonymous(a,b\n) {\nreturn a\n}"),
        ),
        TestAction::assert_eq("str(Math.max)", js_str!("function max() { [native code] }")),
        TestAction::assert_eq(
            "str(function f() {}.bind(null))",
            js_str!("function () { [native code] }"),
        ),
    ]);
}

#[test]
fn apply_dense_array_and_unmapped_arguments_edge_cases() {
    run_test_actions([
        // 0 args, <= 8 args (stack path), and > 8 args (heap path) with i32/f64/mixed.
        TestAction::assert_eq("((...a) => a.length).apply(null, [])", 0),
        TestAction::assert_eq("((a, b, c) => a + b + c).apply(null, [1, 2, 3])", 6),
        TestAction::assert_eq("((a, b) => a + b).apply(null, [1.5, 2.25])", 3.75),
        TestAction::assert_eq(
            "((...a) => a.join(',')).apply(null, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10])",
            js_str!("1,2,3,4,5,6,7,8,9,10"),
        ),
        // Callee mutating the passed array must not trigger RefCell re-entrancy borrow panic.
        TestAction::assert_eq(
            indoc! {r#"
                const arr = [10, 20];
                function f(a, b) { arr.push(30); return a + b + arr.length; }
                f.apply(null, arr);
            "#},
            33,
        ),
        // Strict-mode `arguments` (UnmappedArguments), including mutated length & deleted index.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    'use strict';
                    function sum() {
                        let s = 0;
                        for (let i = 0; i < arguments.length; i++) s += arguments[i];
                        return s;
                    }
                    function fwd() { return sum.apply(null, arguments); }
                    function trimmed() { arguments.length = 2; return sum.apply(null, arguments); }
                    function deleted() { delete arguments[1]; return ((a, b, c) => [a, b, c].map(String).join(',')).apply(null, arguments); }
                    return [fwd(1, 2, 3, 4), trimmed(1, 2, 3, 4), deleted(1, 2, 3)].join('|');
                })()
            "#},
            js_str!("10|3|1,undefined,3"),
        ),
        // Sparse array with prototype element and accessor array-like fall back properly.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    Array.prototype[1] = 99;
                    try {
                        const sp = [1, , 3];
                        const r1 = ((a, b, c) => a + b + c).apply(null, sp);
                        let hits = 0;
                        const like = { length: 2, 0: 'a', get 1() { hits++; return 'b'; } };
                        const r2 = ((x, y) => x + y).apply(null, like);
                        return `${r1}:${r2}:${hits}`;
                    } finally {
                        delete Array.prototype[1];
                    }
                })()
            "#},
            js_str!("103:ab:1"),
        ),
        // Reflect.apply shares CreateListFromArrayLike fast path.
        TestAction::assert_eq("Reflect.apply((a, b, c) => a * b + c, null, [3, 4, 5])", 17),
    ]);
}
