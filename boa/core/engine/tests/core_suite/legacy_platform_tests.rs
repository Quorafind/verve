use std::cell::{Cell, RefCell};

use indoc::indoc;

use crate::object::internal_methods::legacy_platform::LegacyPlatformObject;
use crate::{
    Context, JsResult, JsString, JsValue, TestAction, js_string, object::JsObject,
    property::Attribute, run_test_actions,
};

thread_local! {
    /// What `o.foo` is: tests change it between reads to see nothing was cached.
    static FOO: Cell<i32> = const { Cell::new(1) };
    /// The values the indexed setter was given.
    static SET: RefCell<Vec<(u32, String)>> = const { RefCell::new(Vec::new()) };
}

/// `o`: indices 0 and 1, named properties `foo` and `bar`; `bar` is also on its prototype.
struct Plain;

impl LegacyPlatformObject for Plain {
    const INDEXED: bool = true;
    const NAMED: bool = true;

    fn length(_: &JsObject, _: &mut Context) -> JsResult<u32> {
        Ok(2)
    }

    fn get_index(_: &JsObject, index: u32, _: &mut Context) -> JsResult<JsValue> {
        Ok(js_string!(if index == 0 { "a" } else { "b" }).into())
    }

    fn get_named(_: &JsObject, name: &JsString, _: &mut Context) -> JsResult<Option<JsValue>> {
        Ok(match name.to_std_string_escaped().as_str() {
            "foo" => Some(FOO.get().into()),
            "bar" => Some(js_string!("named bar").into()),
            _ => None,
        })
    }

    fn names(_: &JsObject, _: &mut Context) -> JsResult<Vec<JsString>> {
        Ok(vec![js_string!("foo"), js_string!("bar")])
    }
}

/// `p`: like a form, `[LegacyOverrideBuiltIns]` and `[LegacyUnenumerableNamedProperties]`,
/// with an indexed setter like a select's.
struct Overriding;

impl LegacyPlatformObject for Overriding {
    const OVERRIDE_BUILTINS: bool = true;
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const INDEXED_SETTER: bool = true;
    const NAMED: bool = true;

    fn length(_: &JsObject, _: &mut Context) -> JsResult<u32> {
        Ok(1)
    }

    fn get_index(_: &JsObject, _: u32, _: &mut Context) -> JsResult<JsValue> {
        Ok(js_string!("first").into())
    }

    fn set_index(_: &JsObject, index: u32, value: JsValue, _: &mut Context) -> JsResult<()> {
        SET.with_borrow_mut(|set| set.push((index, value.display().to_string())));
        Ok(())
    }

    fn get_named(_: &JsObject, name: &JsString, _: &mut Context) -> JsResult<Option<JsValue>> {
        Ok((name.to_std_string_escaped() == "bar").then(|| js_string!("named bar").into()))
    }

    fn names(_: &JsObject, _: &mut Context) -> JsResult<Vec<JsString>> {
        Ok(vec![js_string!("bar")])
    }
}

fn install(context: &mut Context) {
    let object_prototype = context.intrinsics().constructors().object().prototype();
    let prototype = JsObject::with_object_proto_in(object_prototype, context.heap_mut());
    prototype
        .set(js_string!("bar"), js_string!("proto bar"), false, context)
        .expect("a fresh object takes a property");
    let plain = JsObject::from_proto_and_data_legacy_platform_in::<Plain, _, _>(
        prototype.clone(),
        (),
        context.heap_mut(),
    );
    let overriding = JsObject::from_proto_and_data_legacy_platform_in::<Overriding, _, _>(
        prototype,
        (),
        context.heap_mut(),
    );
    context
        .register_global_property(js_string!("o"), plain, Attribute::all())
        .expect("o is new");
    context
        .register_global_property(js_string!("p"), overriding, Attribute::all())
        .expect("p is new");
}

#[test]
fn indexed_and_named_properties_read_through() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::inspect_context(install),
        TestAction::assert_eq("o[0] + o[1]", js_string!("ab")),
        TestAction::assert_eq("o[2]", JsValue::undefined()),
        TestAction::assert_eq("o.foo", 1),
        TestAction::assert_eq("o['foo']", 1),
        TestAction::assert("'foo' in o && 0 in o && !(2 in o)"),
        // A named property the prototype chain also has is hidden by it, unless the interface
        // overrides built-ins.
        TestAction::assert_eq("o.bar", js_string!("proto bar")),
        TestAction::assert_eq("p.bar", js_string!("named bar")),
        TestAction::assert(r#"arrayEquals(Object.keys(o), ["0", "1", "foo"])"#),
        TestAction::assert(r#"arrayEquals(Object.getOwnPropertyNames(p), ["0", "bar"])"#),
        TestAction::assert(r#"arrayEquals(Object.keys(p), ["0"])"#),
        TestAction::assert(indoc! {r#"
            const d = Object.getOwnPropertyDescriptor(o, "foo");
            d.value === 1 && !d.writable && d.enumerable && d.configurable
        "#}),
    ]);
}

#[test]
fn reads_follow_the_host_without_inline_caches() {
    run_test_actions([
        TestAction::inspect_context(install),
        TestAction::run(indoc! {r#"
            function read() { return o.foo; }
            var seen = [];
            for (let i = 0; i < 4; i++) seen.push(read());
        "#}),
        TestAction::inspect_context(|_| FOO.set(7)),
        TestAction::run("for (let i = 0; i < 4; i++) seen.push(read());"),
        TestAction::assert_eq("seen.join()", js_string!("1,1,1,1,7,7,7,7")),
    ]);
}

#[test]
fn writes_deletes_and_definitions_follow_webidl() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::inspect_context(install),
        // No named setter: the property is read-only, and an own property cannot be made over it.
        TestAction::run("o.foo = 5"),
        TestAction::assert_eq("o.foo", 1),
        TestAction::assert("!Reflect.defineProperty(o, 'foo', { value: 5 })"),
        // A name that is not supported becomes an ordinary own property, which then hides a
        // named property of the same name.
        TestAction::run("o.baz = 3"),
        TestAction::assert_eq("o.baz", 3),
        // Indices: no setter on `o`, a setter on `p`.
        TestAction::run("o[0] = 'z'; p[3] = 'q'; p[0] = 'r'"),
        TestAction::assert_eq("o[0]", js_string!("a")),
        TestAction::assert("!Reflect.defineProperty(o, '5', { value: 1 })"),
        TestAction::assert("!delete o[0] && delete o[5] && !delete o.foo && delete o.baz"),
        TestAction::assert_eq("o.baz", JsValue::undefined()),
        TestAction::assert_native_error(
            "Object.preventExtensions(o)",
            crate::JsNativeErrorKind::Type,
            "cannot prevent extensions",
        ),
        TestAction::inspect_context(|_| {
            SET.with_borrow(|set| {
                assert_eq!(set, &[(3, "\"q\"".to_owned()), (0, "\"r\"".to_owned())]);
            });
        }),
    ]);
}
