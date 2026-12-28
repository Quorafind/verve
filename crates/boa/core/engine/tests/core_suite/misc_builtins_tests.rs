//! Built-in-dependent tests migrated from inline `boa_core` modules (`symbol`,
//! `native_function`, `script`, `jsarray`, `elements`, and `value::conversions`).

use std::collections::{BTreeMap, HashMap};

use boa_jit_abi::ElementsKind;
use boa_macros::js_str;
use indoc::indoc;
use serde_json::json;

use crate::{
    Context, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, TestAction, js_string,
    native_function::NativeCallBehavior,
    object::{FunctionObjectBuilder, builtins::JsArray},
    property::Attribute,
    run_test_actions,
    value::{TryFromJs, TryIntoJs},
};

#[test]
fn symbol_type_conversions() {
    run_test_actions([
        TestAction::assert_eq(
            r#"
            let symbol = Symbol("symbol");
            typeof symbol
        "#,
            js_str!("symbol"),
        ),
        TestAction::assert(
            r#"
            symbol == Object(symbol)
        "#,
        ),
    ]);
}

#[test]
fn native_call_behavior_forward_and_reject() {
    let mut ctx = Context::default();
    let realm = ctx.realm().clone();

    let forward = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|this, _, cx| {
            if cx.is_native_construct() {
                let obj = JsObject::with_object_proto_in(
                    cx.intrinsics().constructors().object().prototype(),
                    cx.heap_mut(),
                );
                obj.set(js_string!("kind"), js_string!("new"), false, cx)?;
                return Ok(obj.into());
            }
            if let Some(target) = this.as_object() {
                target.set(js_string!("kind"), js_string!("call"), false, cx)?;
                return Ok(target.into());
            }
            Ok(js_string!("bare").into())
        }),
    )
    .name(js_string!("Forward"))
    .constructor(true)
    .call_behavior(NativeCallBehavior::ForwardThis)
    .build_in(ctx.heap_mut());

    let reject_class = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|_, _, cx| {
            assert!(cx.is_native_construct());
            Ok(JsObject::with_object_proto_in(
                cx.intrinsics().constructors().object().prototype(),
                cx.heap_mut(),
            )
            .into())
        }),
    )
    .name(js_string!("OnlyClass"))
    .constructor(true)
    .call_behavior(NativeCallBehavior::RejectClass)
    .build_in(ctx.heap_mut());

    let reject_native = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|_, _, cx| {
            assert!(cx.is_native_construct());
            Ok(JsObject::with_object_proto_in(
                cx.intrinsics().constructors().object().prototype(),
                cx.heap_mut(),
            )
            .into())
        }),
    )
    .name(js_string!("OnlyNative"))
    .constructor(true)
    .call_behavior(NativeCallBehavior::RejectNative)
    .build_in(ctx.heap_mut());

    for (name, func) in [
        ("Forward", forward),
        ("OnlyClass", reject_class),
        ("OnlyNative", reject_native),
    ] {
        ctx.register_global_property(
            JsString::from(name),
            func,
            Attribute::WRITABLE | Attribute::CONFIGURABLE,
        )
        .unwrap();
    }

    let res = ctx
        .eval(Source::from_bytes(
            r"
            const a = new Forward();
            const holder = {};
            Forward.call(holder);
            const bare = Forward();
            let classErr = '';
            try { OnlyClass(); } catch (e) { classErr = e.name + ':' + e.message; }
            let nativeErr = '';
            try { OnlyNative.call({}); } catch (e) { nativeErr = e.name + ':' + e.message; }
            const c = new OnlyClass();
            const n = new OnlyNative();
            [a.kind, holder.kind, bare, classErr, nativeErr, typeof c, typeof n].join('|')
            ",
        ))
        .unwrap();
    assert_eq!(
        res.to_string(&mut ctx).unwrap().to_std_string_escaped(),
        "new|call|bare|TypeError:Class constructor OnlyClass cannot be invoked without 'new'|Error:Requires constructor call|object|object"
    );
}

fn eval_js(src: &str) -> JsValue {
    let mut ctx = Context::default();
    ctx.eval(Source::from_bytes(src))
        .expect("script should evaluate without error")
}

#[test]
fn lazy_div_regex_and_template_runtime() {
    let val = eval_js(
        r#"
        function calc(a, b) {
            let x = a / b;
            x /= 2;
            const re = /foo\/bar/g;
            const ok = re.test("foo/bar") ? 1 : 0;
            const tpl = `${a / b}`;
            const arr = [12];
            const d = arr[0] / 3;
            return x + ok + Number(tpl) + d;
        }
        calc(20, 5);
        "#,
    );
    assert_eq!(val.to_i32(&mut Context::default()).unwrap(), 2 + 1 + 4 + 4);
}

#[test]
fn lazy_tostring_and_stack_line_numbers_with_unicode() {
    let val = eval_js(
        r#"
        // Line 2 with emoji 🚀🔥 and 中文 to shift UTF-8 vs UTF-16 offsets
        const prefix = "🚀🔥中文";
        function targetFn(x) {
            const nested = function innerFn(y) {
                return y + 1;
            };
            if (x < 0) {
                throw new Error("boom");
            }
            return nested(x) + "|" + nested.toString();
        }
        let stackLine = "";
        try {
            targetFn(-1);
        } catch (e) {
            stackLine = String(e.stack);
        }
        targetFn.toString() + "---" + targetFn(41) + "---" + stackLine;
        "#,
    );
    let s = val
        .as_string()
        .expect("string result")
        .to_std_string_escaped();
    assert!(
        s.contains("function targetFn(x) {"),
        "outer lazy fn toString mismatch: {s}"
    );
    assert!(
        s.contains("42|function innerFn(y) {"),
        "nested fn toString inside re-parsed lazy fn mismatch: {s}"
    );
    assert!(
        s.contains(":9:"),
        "expected accurate line 9 in stack trace, got: {s}"
    );
}

#[test]
fn lazy_destructuring_arrows_and_nested_generator_runtime() {
    let val = eval_js(
        r#"
        function makeRunner(factor) {
            function run(pairs) {
                const sums = pairs.map(([a, b]) => a * factor + b);
                const objs = pairs.map(([a, b]) => ({ a, b }));
                const withDef = objs.map(({ a, b = 10 }) => a + b);
                function* gen(xs) {
                    for (const x of xs) {
                        yield x + factor;
                    }
                    yield* [100];
                }
                let total = 0;
                for (const v of gen(sums)) total += v;
                for (const v of withDef) total += v;
                return total;
            }
            return run([[1, 2], [3, 4]]);
        }
        makeRunner(10);
        "#,
    );
    assert_eq!(val.to_i32(&mut Context::default()).unwrap(), 176);
}

#[test]
fn jsarray_splice_remove() {
    let context = &mut Context::default();
    let array = JsArray::from_iter([1, 2, 3].map(JsValue::from), context);
    let removed = array.splice(1, Some(1), &[], context).unwrap();
    assert_eq!(array.length(context).unwrap(), 2);
    assert_eq!(removed.length(context).unwrap(), 1);
}

#[test]
fn jsarray_splice_insert() {
    let context = &mut Context::default();
    let array = JsArray::from_iter([1, 2, 3].map(JsValue::from), context);
    let removed = array
        .splice(1, Some(0), &[JsValue::from(10), JsValue::from(20)], context)
        .unwrap();
    assert_eq!(array.length(context).unwrap(), 5);
    assert_eq!(removed.length(context).unwrap(), 0);
}

#[test]
fn jsarray_splice_replace() {
    let context = &mut Context::default();
    let array = JsArray::from_iter([1, 2, 3].map(JsValue::from), context);
    let removed = array
        .splice(1, Some(1), &[JsValue::from(99)], context)
        .unwrap();
    assert_eq!(array.length(context).unwrap(), 3);
    assert_eq!(removed.length(context).unwrap(), 1);
}

#[test]
fn jsarray_splice_from_start() {
    let context = &mut Context::default();
    let array = JsArray::from_iter([1, 2, 3].map(JsValue::from), context);
    let removed = array.splice(0, Some(1), &[], context).unwrap();
    assert_eq!(array.length(context).unwrap(), 2);
    assert_eq!(removed.length(context).unwrap(), 1);
}

#[test]
fn jsarray_splice_empty_array() {
    let context = &mut Context::default();
    let array = JsArray::new(context).unwrap();
    let removed = array.splice(0, Some(0), &[], context).unwrap();
    assert_eq!(array.length(context).unwrap(), 0);
    assert_eq!(removed.length(context).unwrap(), 0);
}

#[test]
fn array_object_cell_elements_kinds_sparse_frozen_and_gc_stress() {
    let mut context = Context::default();
    context.heap_mut().set_generational(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_verify_on_gc(true);

    let arr = context
        .eval(Source::from_bytes("const a = []; a"))
        .expect("empty array")
        .as_object()
        .expect("object");
    assert_eq!(
        arr.borrow().properties().elements_kind(),
        ElementsKind::Empty
    );

    context
        .eval(Source::from_bytes("a.push(1, 2, 3);"))
        .expect("push ints");
    assert_eq!(
        arr.borrow().properties().elements_kind(),
        ElementsKind::PackedInt32
    );

    context
        .eval(Source::from_bytes("a.push(-0.0);"))
        .expect("push -0.0");
    assert_eq!(
        arr.borrow().properties().elements_kind(),
        ElementsKind::PackedNumber
    );
    assert_eq!(
        context
            .eval(Source::from_bytes("Object.is(a[3], -0)"))
            .expect("Object.is(-0)")
            .as_boolean(),
        Some(true)
    );

    context
        .eval(Source::from_bytes("a.push('str');"))
        .expect("push string");
    assert_eq!(
        arr.borrow().properties().elements_kind(),
        ElementsKind::PackedAny
    );

    let huge = context
        .eval(Source::from_bytes("new Array(1_000_000)"))
        .expect("huge array")
        .as_object()
        .expect("object");
    assert_eq!(huge.array_length(), 1_000_000);
    assert_eq!(
        huge.borrow().properties().elements_kind(),
        ElementsKind::HoleyInt32
    );
    assert!(huge.borrow().properties().dense_elements().is_none());

    let holey = context
        .eval(Source::from_bytes("[1, , 3]"))
        .expect("holey literal")
        .as_object()
        .expect("object");
    assert_eq!(holey.array_length(), 3);
    assert_eq!(
        holey.borrow().properties().elements_kind(),
        ElementsKind::HoleyInt32
    );

    let sparse = context
        .eval(Source::from_bytes("const sp = [1, 2]; sp[5000] = 3; sp"))
        .expect("sparse array")
        .as_object()
        .expect("object");
    assert_eq!(sparse.array_length(), 5001);
    assert_eq!(
        sparse.borrow().properties().elements_kind(),
        ElementsKind::Dictionary
    );

    let checks = context
        .eval(Source::from_bytes(
            r#"
            const frozen = Object.freeze([10, 20]);
            const sealed = Object.seal([30, 40]);
            const parent = [1, 2];
            const sub = Object.create(parent);
            sub.length = 99;
            const locked = [1, 2, 3, 4];
            Object.defineProperty(locked, 2, { configurable: false });
            let shrunk = false;
            try {
                Object.defineProperty(locked, 'length', { value: 1, writable: false });
            } catch (e) {
                shrunk = e instanceof TypeError;
            }
            const lenDesc = Object.getOwnPropertyDescriptor(locked, 'length');
            Object.isFrozen(frozen)
                && Object.isSealed(sealed)
                && parent.length === 2
                && sub.length === 99
                && shrunk
                && locked.length === 3
                && lenDesc.writable === false
                && locked[3] === undefined
                && locked[2] === 3;
            "#,
        ))
        .expect("exotic semantics checks");
    assert_eq!(checks.as_boolean(), Some(true));

    context.collect_heap();
    assert!(context.verify_heap().is_ok());
}

#[test]
fn large_array_fill_and_array_like_copy_gc_zeal_stress() {
    let mut context = Context::default();
    context.heap_mut().set_generational(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_zeal(Some(64));

    let res = context
        .eval(Source::from_bytes(
            r#"
            for (let round = 0; round < 2; round++) {
                var array = [];
                array.length = 10000;
                array.fill(7, 0);
                var arr = Array.from(array);
                var obj = { length: arr.length };
                for (var i = 0; i < obj.length; i++) obj[i] = arr[i];
                var ta = new Uint8Array(obj);
                if (ta.length !== 10000 || ta[9999] !== 7) throw new Error("bad ta");
            }
            true
            "#,
        ))
        .expect("large array + array-like TypedArray stress");
    assert_eq!(res.as_boolean(), Some(true));
    context.collect_heap();
    assert!(context.verify_heap().is_ok());
}

#[test]
fn json_conversions() {
    const DATA: &str = indoc! {r#"
        {
            "name": "John Doe",
            "age": 43,
            "minor": false,
            "adult": true,
            "extra": { "address": null },
            "phones": ["+44 1234567", -45, {}, true],
            "7.3": "random text",
            "100": 1000,
            "24": 42
        }
    "#};

    run_test_actions([TestAction::inspect_context(|ctx| {
        let json: serde_json::Value = serde_json::from_str(DATA).unwrap();
        let value = JsValue::from_json(&json, ctx).unwrap();
        let obj = value.as_object().unwrap();
        assert_eq!(
            obj.get(js_str!("name"), ctx).unwrap(),
            js_str!("John Doe").into()
        );
        assert_eq!(obj.get(js_str!("age"), ctx).unwrap(), 43_i32.into());
        let phones = obj
            .get(js_str!("phones"), ctx)
            .unwrap()
            .as_object()
            .unwrap();
        let arr = JsArray::from_object(phones).unwrap();
        assert_eq!(arr.at(0, ctx).unwrap(), js_str!("+44 1234567").into());
        assert_eq!(arr.at(1, ctx).unwrap(), JsValue::from(-45_i32));
        assert!(arr.at(2, ctx).unwrap().is_object());
        assert_eq!(arr.at(3, ctx).unwrap(), true.into());
        assert_eq!(Some(json), value.to_json(ctx).unwrap());
    })]);
}

#[test]
fn to_json_undefined_in_structure() {
    let mut context = Context::default();
    let inner = JsObject::with_null_proto();
    inner
        .create_data_property(js_string!("inner_a"), JsValue::undefined(), &mut context)
        .expect("should add property");
    let array = JsArray::new(&mut context).expect("creating array");
    array.push(2, &mut context).expect("push");
    array
        .push(JsValue::undefined(), &mut context)
        .expect("push");
    array.push(3, &mut context).expect("push");
    array.push(inner, &mut context).expect("push");

    let outer = JsObject::with_null_proto();
    outer
        .create_data_property(js_string!("outer_a"), JsValue::new(1), &mut context)
        .expect("add");
    outer
        .create_data_property(js_string!("outer_b"), JsValue::undefined(), &mut context)
        .expect("add");
    outer
        .create_data_property(js_string!("outer_c"), array, &mut context)
        .expect("add");

    assert_eq!(
        Some(json!({ "outer_a": 1, "outer_c": [2, null, 3, {}] })),
        JsValue::from(outer).to_json(&mut context).unwrap()
    );
}

#[test]
fn js_map_into_rust_map() -> JsResult<()> {
    let js_code = "new Map([['a', 1], ['b', 3], ['aboba', 42024]])";
    let mut context = Context::default();
    let js_value = context.eval(Source::from_bytes(js_code))?;
    let hash_map = HashMap::<String, i32>::try_from_js(&js_value, &mut context)?;
    let btree_map = BTreeMap::<String, i32>::try_from_js(&js_value, &mut context)?;
    let expect = [("a".into(), 1), ("aboba".into(), 42024), ("b".into(), 3)];
    assert_eq!(expect.iter().cloned().collect::<HashMap<_, _>>(), hash_map);
    assert_eq!(
        expect.iter().cloned().collect::<BTreeMap<_, _>>(),
        btree_map
    );
    Ok(())
}

#[test]
fn try_into_js_int_tuple() -> JsResult<()> {
    let mut context = Context::default();
    let tuple_initial = (
        -42i8,
        42u8,
        1764i16,
        7641u16,
        -((1 << 27) + 13),
        (1 << 27) + 72u32,
        (1 << 49) + 1793i64,
        (1 << 49) + 1793u64,
        -((1 << 49) + 7193i128),
        (1 << 49) + 9173u128,
    );
    let js_value = tuple_initial.try_into_js(&mut context)?;
    let tuple_after: (_, _, _, _, _, _, _, _, _, _) =
        TryFromJs::try_from_js(&js_value, &mut context)?;
    assert_eq!(tuple_initial, tuple_after);
    Ok(())
}

#[test]
fn try_into_js_vec() -> JsResult<()> {
    let mut context = Context::default();
    let vec_init = vec![(-4i64, 2u64), (15, 15), (32, 23)];
    let js_value = vec_init.try_into_js(&mut context)?;
    let vec: Vec<(i64, u64)> = TryFromJs::try_from_js(&js_value, &mut context)?;
    assert_eq!(vec_init, vec);
    Ok(())
}
