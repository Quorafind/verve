use crate::{TestAction, run_test_actions};
use boa_core::{JsNativeErrorKind, JsValue};
use boa_macros::js_str;
use indoc::indoc;

#[test]
fn descriptor_probe_template_target_proxy() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const key = Symbol('unique');
        const payload = {};
        const visits = [];
        const target = new Proxy({}, {
            defineProperty(t, k, d) {
                visits.push([k, d]);
                return Reflect.defineProperty(t, k, d);
            },
            set() {throw Error('unexpected Set')}
        });
        const attrs = {writable: true, value: payload, configurable: true, enumerable: false};
        Object.defineProperty(target, key, attrs);
        Object.defineProperty(target, 'partial', {value: 4});
        const full = visits[0][1];
        const partial = visits[1][1];
        visits.length === 2 && visits[0][0] === key && visits[1][0] === 'partial'
            && full !== attrs && Object.getPrototypeOf(full) === Object.prototype
            && Reflect.ownKeys(full).join() === 'value,writable,enumerable,configurable'
            && full.value === payload && full.writable && !full.enumerable && full.configurable
            && Reflect.ownKeys(partial).join() === 'value' && partial.value === 4
            && target[key] === payload && target.partial === 4
    "#})]);
}

#[test]
fn descriptor_probe_template_prototype_setter_and_unique_keys() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const source = Object.create(null);
        const keys = [Symbol('same'), Symbol('same'), '__proto__', '01', '1'];
        for (let i = 0; i < keys.length; ++i) source[keys[i]] = {i};
        let calls = 0;
        Object.defineProperty(Object.prototype, 'value', {
            configurable: true, set(v) {++calls}
        });
        let ok = true;
        try {
            const descs = Object.getOwnPropertyDescriptors(source);
            for (let i = 0; i < keys.length; ++i) {
                const k = keys[i];
                const d = descs[k];
                const other = Object.getOwnPropertyDescriptor(source, k);
                ok = ok && d !== other && d.value === source[k] && d.value.i === i
                    && Object.getPrototypeOf(d) === Object.prototype
                    && Object.keys(d).join() === 'value,writable,enumerable,configurable';
                d.value = null;
                ok = ok && other.value === source[k];
            }
        } finally {
            delete Object.prototype.value;
        }
        ok && calls === 0
    "#})]);
}

#[test]
fn descriptor_probe_fresh_ordered_objects() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const read = Object.getOwnPropertyDescriptor;
        const source = Object.create(null);
        const key = Symbol('field');
        Object.defineProperty(source, key, {value: undefined, configurable: true});
        const a = read(source, key);
        const b = read(source, key);
        a.value = 5;
        delete a.configurable;
        const accessor = {get x() {throw Error('unexpected read')}};
        const d = read(accessor, 'x');
        const names = Object.keys(b).join(',');
        const flags = Object.keys(b).every(k => {
            const p = read(b, k);
            return p.writable && p.enumerable && p.configurable;
        });
        a !== b && flags && Object.getPrototypeOf(b) === Object.prototype
            && names === 'value,writable,enumerable,configurable'
            && b.value === undefined && !b.writable && !b.enumerable && b.configurable
            && read(source, key).value === undefined && read(source, 'absent') === undefined
            && Object.keys(d).join(',') === 'get,set,enumerable,configurable'
            && typeof d.get === 'function' && d.set === undefined
    "#})]);
}

#[test]
fn descriptor_probe_data_and_observable_fallback() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const obj = Object.create(null);
        const define = d => Object.defineProperty(obj, 'x', d);
        const val = {};
        const d = {value: val, writable: 0, configurable: {}, enumerable: 'yes'};
        define(d);
        const p = Object.getOwnPropertyDescriptor(obj, 'x');
        let ok = p.value === val && !p.writable && p.configurable && p.enumerable;
        const log = [];
        Object.setPrototypeOf(d, {
            get get() {log.push('g'); return undefined},
            get set() {log.push('s'); return undefined}
        });
        try {define(d); ok = false} catch (e) {ok = ok && e instanceof TypeError}
        Object.setPrototypeOf(d, {get get() {throw val}, get set() {log.push('bad')}});
        try {define(d); ok = false} catch (e) {ok = ok && e === val}
        const inherited = {value: 42};
        const mixed = {
            __proto__: inherited,
            get enumerable() {delete this.value; log.push('e'); return false},
            configurable: true, value: 1, writable: true
        };
        define(mixed);
        ok && obj.x === 42 && log.join(',') === 'g,s,e'
    "#})]);
}

#[test]
fn descriptor_probe_proxy_order() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const log = [];
        const source = {enumerable:true, configurable:true, value:17, writable:true};
        const proxy = new Proxy(source, {
            has(t,k) {log.push('h'+k); return k in t},
            get(t,k) {log.push('g'+k); return t[k]}
        });
        const target = {};
        Object.defineProperty(target, 'x', proxy);
        const d = Object.getOwnPropertyDescriptor(new Proxy(target, {
            getOwnPropertyDescriptor(t,k) {log.push(k); return source}
        }), 'x');
        target.x === 17 && d.value === 17 && log.join(',') ===
            'henumerable,genumerable,hconfigurable,gconfigurable,hvalue,gvalue,hwritable,gwritable,hget,hset,x'
    "#})]);
}

#[test]
fn object_keys_enumerates_descriptors_in_creation_order_without_reading_values() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const proto = { inherited: true };
        const obj = {
            __proto__: proto,
            z: 1,
            [Symbol('hidden')]: 2,
            get a() { throw new Error('unexpected getter'); },
            '01': 3
        };
        Object.defineProperty(obj, 'hidden', { value: 4 });
        const first = Object.keys(obj);
        first[0] = 'changed';
        const prefix = Object.keys(obj).join(',') === 'z,a,01';
        obj.b = 5;
        delete obj.z;
        obj.z = 6;
        class Example { #private = 1; publicField = 2; }
        prefix && Object.keys(obj).join(',') === 'a,01,b,z'
            && Object.keys(new Example()).join(',') === 'publicField'
            && Object.keys(Object.create(null)).length === 0
    "#})]);
}

#[test]
fn object_keys_reads_only_the_receivers_descriptor_prefix() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const left = {}, right = {};
        left.row = right.row = {};
        right.extra = true;
        const short = Object.keys(left).join(',') === 'row';
        Object.defineProperty(left, 'row', { enumerable: false });
        short && Object.keys(left).length === 0
            && Object.keys(right).join(',') === 'row,extra'
    "#})]);
}

#[test]
fn object_keys_preserves_indices_exotics_and_proxy_traps() {
    run_test_actions([TestAction::assert(indoc! {r#"
        const obj = { last: 1, 10: 2, 2: 3, '01': 4 };
        const log = [];
        const proxy = new Proxy({ a: 1, b: 2 }, {
            ownKeys() { log.push('keys'); return ['b', Symbol(), 'a']; },
            getOwnPropertyDescriptor(target, key) {
                log.push(key);
                return Object.getOwnPropertyDescriptor(target, key);
            }
        });
        Object.keys(obj).join(',') === '2,10,last,01'
            && Object.keys(['x', , 'z']).join(',') === '0,2'
            && Object.keys(new String('ab')).join(',') === '0,1'
            && Object.keys(new Uint8Array(2)).join(',') === '0,1'
            && Object.keys(proxy).join(',') === 'b,a'
            && log.join(',') === 'keys,b,a'
    "#})]);
}

#[test]
fn object_create_length() {
    run_test_actions([TestAction::assert_eq("Object.create.length", 2)]);
}

#[test]
fn object_create_with_regular_object() {
    run_test_actions([TestAction::assert_eq("Object.create({ a: 5 }).a", 5)]);
}

#[test]
fn object_create_with_undefined() {
    run_test_actions([TestAction::assert_native_error(
        "Object.create()",
        JsNativeErrorKind::Type,
        "Object.create: expected 'proto' to be an Object or null, got `undefined`",
    )]);
}

#[test]
fn object_create_with_number() {
    run_test_actions([TestAction::assert_native_error(
        "Object.create(5)",
        JsNativeErrorKind::Type,
        "Object.create: expected 'proto' to be an Object or null, got `number`",
    )]);
}

#[test]
fn object_create_with_function() {
    run_test_actions([TestAction::assert(indoc! {r#"
            const x = function (){};
            const bar = Object.create(x);
            bar.__proto__ === x
        "#})]);
}

#[test]
fn object_is() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var foo = { a: 1};
                var bar = { a: 1};
            "#}),
        TestAction::assert("Object.is('foo', 'foo')"),
        TestAction::assert("!Object.is('foo', 'bar')"),
        TestAction::assert("!Object.is([], [])"),
        TestAction::assert("Object.is(foo, foo)"),
        TestAction::assert("!Object.is(foo, bar)"),
        TestAction::assert("Object.is(null, null)"),
        TestAction::assert("!Object.is(0, -0)"),
        TestAction::assert("Object.is(-0, -0)"),
        TestAction::assert("Object.is(NaN, 0/0)"),
        TestAction::assert("Object.is()"),
        TestAction::assert("Object.is(undefined)"),
    ]);
}

#[test]
fn object_has_own_property() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            let symA = Symbol('a');
            let symB = Symbol('b');

            let x = {
                undefinedProp: undefined,
                nullProp: null,
                someProp: 1,
                [symA]: 2,
                100: 3,
            };
        "#}),
        TestAction::assert("!x.hasOwnProperty('hasOwnProperty')"),
        TestAction::assert("x.hasOwnProperty('undefinedProp')"),
        TestAction::assert("x.hasOwnProperty('nullProp')"),
        TestAction::assert("x.hasOwnProperty('someProp')"),
        TestAction::assert("!x.hasOwnProperty(symB)"),
        TestAction::assert("x.hasOwnProperty(symA)"),
        TestAction::assert("!x.hasOwnProperty(1000)"),
        TestAction::assert("x.hasOwnProperty(100)"),
    ]);
}

#[test]
fn object_has_own() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            let symA = Symbol('a');
            let symB = Symbol('b');

            let x = {
                undefinedProp: undefined,
                nullProp: null,
                someProp: 1,
                [symA]: 2,
                100: 3,
            };
        "#}),
        TestAction::assert("!Object.hasOwn(x, 'hasOwnProperty')"),
        TestAction::assert("Object.hasOwn(x, 'undefinedProp')"),
        TestAction::assert("Object.hasOwn(x, 'nullProp')"),
        TestAction::assert("Object.hasOwn(x, 'someProp')"),
        TestAction::assert("!Object.hasOwn(x, symB)"),
        TestAction::assert("Object.hasOwn(x, symA)"),
        TestAction::assert("!Object.hasOwn(x, 1000)"),
        TestAction::assert("Object.hasOwn(x, 100)"),
    ]);
}

#[test]
fn object_property_is_enumerable() {
    run_test_actions([
        TestAction::run("let x = { enumerableProp: 'yes' };"),
        TestAction::assert("x.propertyIsEnumerable('enumerableProp')"),
        TestAction::assert("!x.propertyIsEnumerable('hasOwnProperty')"),
        TestAction::assert("!x.propertyIsEnumerable('not_here')"),
        TestAction::assert("!x.propertyIsEnumerable()"),
    ]);
}

#[test]
fn object_to_string() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                Array.prototype.toString = Object.prototype.toString;
                Function.prototype.toString = Object.prototype.toString;
                Error.prototype.toString = Object.prototype.toString;
                Boolean.prototype.toString = Object.prototype.toString;
                Number.prototype.toString = Object.prototype.toString;
                String.prototype.toString = Object.prototype.toString;
                Date.prototype.toString = Object.prototype.toString;
                RegExp.prototype.toString = Object.prototype.toString;
            "#}),
        TestAction::assert_eq(
            "Object.prototype.toString.call(undefined)",
            js_str!("[object Undefined]"),
        ),
        TestAction::assert_eq(
            "Object.prototype.toString.call(null)",
            js_str!("[object Null]"),
        ),
        TestAction::assert_eq("[].toString()", js_str!("[object Array]")),
        TestAction::assert_eq("(() => {}).toString()", js_str!("[object Function]")),
        TestAction::assert_eq("(new Error('')).toString()", js_str!("[object Error]")),
        TestAction::assert_eq("Boolean().toString()", js_str!("[object Boolean]")),
        TestAction::assert_eq("Number(42).toString()", js_str!("[object Number]")),
        TestAction::assert_eq("String('boa').toString()", js_str!("[object String]")),
        TestAction::assert_eq("(new Date()).toString()", js_str!("[object Date]")),
        TestAction::assert_eq("/boa/.toString()", js_str!("[object RegExp]")),
        TestAction::assert_eq("({}).toString()", js_str!("[object Object]")),
    ]);
}

#[test]
fn define_symbol_property() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                let obj = {};
                let sym = Symbol("key");
                Object.defineProperty(obj, sym, { value: "val" });
            "#}),
        TestAction::assert_eq("obj[sym]", js_str!("val")),
    ]);
}

#[test]
fn get_own_property_descriptor_1_arg_returns_undefined() {
    run_test_actions([TestAction::assert_eq(
        "Object.getOwnPropertyDescriptor({a: 2})",
        JsValue::undefined(),
    )]);
}

#[test]
fn get_own_property_descriptor() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                let obj = {a: 2};
                let prop = Object.getOwnPropertyDescriptor(obj, "a");
            "#}),
        TestAction::assert("prop.enumerable"),
        TestAction::assert("prop.writable"),
        TestAction::assert("prop.configurable"),
        TestAction::assert_eq("prop.value", 2),
    ]);
}

#[test]
fn get_own_property_descriptors() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                let obj = {a: 1, b: 2};
                let props = Object.getOwnPropertyDescriptors(obj);
            "#}),
        TestAction::assert("props.a.enumerable"),
        TestAction::assert("props.a.writable"),
        TestAction::assert("props.a.configurable"),
        TestAction::assert_eq("props.a.value", 1),
        TestAction::assert("props.b.enumerable"),
        TestAction::assert("props.b.writable"),
        TestAction::assert("props.b.configurable"),
        TestAction::assert_eq("props.b.value", 2),
    ]);
}

#[test]
fn object_define_properties() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                const obj = {};

                Object.defineProperties(obj, {
                    p: {
                        value: 42,
                        writable: true
                    }
                });

                const prop = Object.getOwnPropertyDescriptor(obj, 'p');
            "#}),
        TestAction::assert("!prop.enumerable"),
        TestAction::assert("prop.writable"),
        TestAction::assert("!prop.configurable"),
        TestAction::assert_eq("prop.value", 42),
    ]);
}

#[test]
fn object_is_prototype_of() {
    run_test_actions([TestAction::assert(
        "Object.prototype.isPrototypeOf(String.prototype)",
    )]);
}

#[test]
fn object_get_own_property_names_invalid_args() {
    const ERROR: &str = "cannot convert 'null' or 'undefined' to object";

    run_test_actions([
        TestAction::assert_native_error(
            "Object.getOwnPropertyNames()",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error(
            "Object.getOwnPropertyNames(null)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error(
            "Object.getOwnPropertyNames(undefined)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
    ]);
}

#[test]
fn object_get_own_property_names() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames(0),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames(false),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames(Symbol("a")),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames({}),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames(NaN),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames([1, 2, 3]),
                    ["0", "1", "2", "length"]
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertyNames({
                        "a": 1,
                        "b": 2,
                        [ Symbol("c") ]: 3,
                        [ Symbol("d") ]: 4,
                    }),
                    ["a", "b"]
                )
            "#}),
    ]);
}

#[test]
fn object_get_own_property_symbols_invalid_args() {
    const ERROR: &str = "cannot convert 'null' or 'undefined' to object";

    run_test_actions([
        TestAction::assert_native_error(
            "Object.getOwnPropertySymbols()",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error(
            "Object.getOwnPropertySymbols(null)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error(
            "Object.getOwnPropertySymbols(undefined)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
    ]);
}

#[test]
fn object_get_own_property_symbols() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertySymbols(0),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertySymbols(false),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertySymbols(Symbol("a")),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertySymbols({}),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertySymbols(NaN),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Object.getOwnPropertySymbols([1, 2, 3]),
                    []
                )
            "#}),
        TestAction::assert(indoc! {r#"
                let c = Symbol("c");
                let d = Symbol("d");
                arrayEquals(
                    Object.getOwnPropertySymbols({
                        "a": 1,
                        "b": 2,
                        [ c ]: 3,
                        [ d ]: 4,
                    }),
                    [c, d]
                )
            "#}),
    ]);
}

#[test]
fn object_from_entries_invalid_args() {
    const ERROR: &str = "cannot convert null or undefined to Object";

    run_test_actions([
        TestAction::assert_native_error("Object.fromEntries()", JsNativeErrorKind::Type, ERROR),
        TestAction::assert_native_error("Object.fromEntries(null)", JsNativeErrorKind::Type, ERROR),
        TestAction::assert_native_error(
            "Object.fromEntries(undefined)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
    ]);
}

#[test]
fn object_from_entries() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                let sym = Symbol("sym");
                let map = Object.fromEntries([
                    ["long key", 1],
                    ["short", 2],
                    [sym, 3],
                    [5, 4],
                ]);
            "#}),
        TestAction::assert_eq("map['long key']", 1),
        TestAction::assert_eq("map.short", 2),
        TestAction::assert_eq("map[sym]", 3),
        TestAction::assert_eq("map[5]", 4),
    ]);
}

#[test]
fn object_prototype_proto_accessor_properties() {
    run_test_actions([
        TestAction::run(
            "let desc = Object.getOwnPropertyDescriptor(Object.prototype, '__proto__');",
        ),
        TestAction::assert_eq("desc.get.length", 0),
        TestAction::assert_eq("desc.set.length", 1),
        TestAction::assert_eq("desc.get.name", js_str!("get __proto__")),
        TestAction::assert_eq("desc.set.name", js_str!("set __proto__")),
    ]);
}

#[test]
fn has_own_property_and_in_operator_fast_paths_preserve_spec() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            (() => {
                const proto = { inherited: 1 };
                const obj = Object.create(proto);
                let getterRan = false;
                Object.defineProperty(obj, 'acc', { get() { getterRan = true; return 42; } });
                const sym = Symbol('s');
                obj.own = 10;
                obj[sym] = 20;
                const sparse = [1, , 3];
                const out = [];
                // Ordinary object, prototype, accessor (getter must not run), symbol, sparse/dense array, String exotic.
                out.push(
                    Object.prototype.hasOwnProperty.call(obj, 'own'),
                    Object.prototype.hasOwnProperty.call(obj, 'inherited'),
                    Object.prototype.hasOwnProperty.call(obj, 'acc'),
                    Object.prototype.hasOwnProperty.call(obj, sym),
                    Object.hasOwn(sparse, 0),
                    Object.hasOwn(sparse, 1),
                    Object.hasOwn(sparse, 'length'),
                    Object.hasOwn('hi', 1),
                    Object.hasOwn('hi', 2),
                    'own' in obj,
                    'inherited' in obj,
                    'missing' in obj,
                    'acc' in obj,
                    getterRan
                );
                // Proxy getOwnPropertyDescriptor trap must still be invoked.
                let proxyTrapKey = '';
                const p = new Proxy({}, {
                    getOwnPropertyDescriptor(target, key) {
                        proxyTrapKey = String(key);
                        return { configurable: true, enumerable: true, value: 1 };
                    }
                });
                out.push(Object.prototype.hasOwnProperty.call(p, 'trapped'), proxyTrapKey);
                // Spec evaluation order: hasOwnProperty runs ToPropertyKey before ToObject; Object.hasOwn runs ToObject first.
                const bomb = { toString() { throw new RangeError('key-first'); } };
                let e1 = '', e2 = '';
                try { Object.prototype.hasOwnProperty.call(null, bomb); } catch (e) { e1 = e.name + ':' + e.message; }
                try { Object.hasOwn(null, bomb); } catch (e) { e2 = e.name; }
                // Nested Function.prototype.call direct native dispatch.
                const nested = Function.prototype.call.call(Object.prototype.hasOwnProperty, obj, 'own');
                out.push(e1, e2, nested);
                return out.join('|');
            })()
        "#},
        js_str!(
            "true|false|true|true|true|false|true|true|false|true|true|false|true|false|true|trapped|RangeError:key-first|TypeError|true"
        ),
    )]);
}
