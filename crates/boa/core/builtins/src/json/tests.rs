use boa_macros::js_str;
use indoc::indoc;

use crate::{TestAction, json::Json, run_test_actions};
use boa_core::{
    JsNativeErrorKind, JsObject, JsSymbol, JsValue, JsVariant, js_string, value::TryIntoJs,
};

#[test]
fn symbol_hidden_in_stringify() {
    let mut context = boa_core::Context::default();
    let symbol = JsSymbol::new(None).unwrap();
    let test_obj = JsObject::with_object_proto(context.intrinsics());
    test_obj
        .set(symbol, js_str!("This won't show up"), false, &mut context)
        .unwrap();
    let json = test_obj
        .try_into_js(&mut context)
        .expect("try_into_js() failed");
    let json_str = Json::stringify(&JsValue::from(0), &[json], &mut context)
        .expect("Json::stringify() failed")
        .as_string()
        .expect("Json::stringify() did not return string");
    assert_eq!(js_str!("{}"), json_str);
}

#[test]
fn json_sanity() {
    run_test_actions([
        TestAction::assert_eq(r#"JSON.parse('{"aaa":"bbb"}').aaa"#, js_str!("bbb")),
        TestAction::assert_eq(
            r#"JSON.stringify({aaa: 'bbb'})"#,
            js_string!(r#"{"aaa":"bbb"}"#),
        ),
    ]);
}

#[test]
fn json_stringify_remove_undefined_values_from_objects() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({ aaa: undefined, bbb: 'ccc' })"#,
        js_string!(r#"{"bbb":"ccc"}"#),
    )]);
}

#[test]
fn json_stringify_remove_function_values_from_objects() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({ aaa: () => {}, bbb: 'ccc' })"#,
        js_string!(r#"{"bbb":"ccc"}"#),
    )]);
}

#[test]
fn json_stringify_remove_symbols_from_objects() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({ aaa: Symbol(), bbb: 'ccc' })"#,
        js_string!(r#"{"bbb":"ccc"}"#),
    )]);
}

#[test]
fn json_stringify_replacer_array_strings() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({aaa: 'bbb', bbb: 'ccc', ccc: 'ddd'}, ['aaa', 'bbb'])"#,
        js_string!(r#"{"aaa":"bbb","bbb":"ccc"}"#),
    )]);
}

#[test]
fn json_stringify_replacer_array_numbers() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({ 0: 'aaa', 1: 'bbb', 2: 'ccc'}, [1, 2])"#,
        js_string!(r#"{"1":"bbb","2":"ccc"}"#),
    )]);
}

#[test]
fn json_stringify_replacer_function() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            JSON.stringify({ aaa: 1, bbb: 2}, (key, value) => {
                if (key === 'aaa') {
                    return undefined;
                }

                return value;
            })
        "#},
        js_string!(r#"{"bbb":2}"#),
    )]);
}

#[test]
fn json_stringify_arrays() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify(['a', 'b'])",
        js_string!(r#"["a","b"]"#),
    )]);
}

#[test]
fn json_stringify_object_array() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify([{a: 'b'}, {b: 'c'}])",
        js_string!(r#"[{"a":"b"},{"b":"c"}]"#),
    )]);
}

#[test]
fn json_stringify_array_converts_undefined_to_null() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify([undefined])",
        js_str!("[null]"),
    )]);
}

#[test]
fn json_stringify_array_converts_function_to_null() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify([() => {}])",
        js_str!("[null]"),
    )]);
}

#[test]
fn json_stringify_array_converts_symbol_to_null() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify([Symbol()])",
        js_str!("[null]"),
    )]);
}
#[test]
fn json_stringify_function_replacer_propagate_error() {
    run_test_actions([TestAction::assert_opaque_error(
        "JSON.stringify({x: 1}, (key, value) => { throw 1 })",
        1,
    )]);
}

#[test]
fn json_stringify_function() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify(() => {})",
        JsValue::undefined(),
    )]);
}

#[test]
fn json_stringify_undefined() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify(undefined)",
        JsValue::undefined(),
    )]);
}

#[test]
fn json_stringify_symbol() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify(Symbol())",
        JsValue::undefined(),
    )]);
}

#[test]
fn json_stringify_no_args() {
    run_test_actions([TestAction::assert_eq(
        "JSON.stringify()",
        JsValue::undefined(),
    )]);
}

#[test]
fn json_stringify_fractional_numbers() {
    run_test_actions([TestAction::assert_eq("JSON.stringify(1.2)", js_str!("1.2"))]);
}

#[test]
fn json_stringify_pretty_print() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, 4)"#,
        js_string!(indoc! {r#"
            {
                "a": "b",
                "b": "c"
            }"#
        }),
    )]);
}

#[test]
fn json_stringify_pretty_print_four_spaces() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, 4.3)"#,
        js_string!(indoc! {r#"
            {
                "a": "b",
                "b": "c"
            }"#
        }),
    )]);
}

#[test]
fn json_stringify_pretty_print_twenty_spaces() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, 20)"#,
        js_string!(indoc! {r#"
            {
                      "a": "b",
                      "b": "c"
            }"#
        }),
    )]);
}

#[test]
fn json_stringify_pretty_print_with_number_object() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, new Number(10))"#,
        js_string!(indoc! {r#"
            {
                      "a": "b",
                      "b": "c"
            }"#
        }),
    )]);
}

#[test]
fn json_stringify_pretty_print_bad_space_argument() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, [])"#,
        js_string!(r#"{"a":"b","b":"c"}"#),
    )]);
}

#[test]
fn json_stringify_pretty_print_with_too_long_string() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, "abcdefghijklmn")"#,
        js_string!(indoc! {r#"
            {
            abcdefghij"a": "b",
            abcdefghij"b": "c"
            }"#
        }),
    )]);
}

#[test]
fn json_stringify_pretty_print_with_string_object() {
    run_test_actions([TestAction::assert_eq(
        r#"JSON.stringify({a: "b", b: "c"}, undefined, new String("abcd"))"#,
        js_string!(indoc! {r#"
            {
            abcd"a": "b",
            abcd"b": "c"
            }"#
        }),
    )]);
}

#[test]
fn json_parse_array_with_reviver() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                function reviver(k, v){
                    if (typeof v == 'number') {
                        return v * 2;
                    } else {
                        return v;
                    }
                }
            "#}),
        TestAction::assert("arrayEquals(JSON.parse('[1,2,3,4]', reviver), [2,4,6,8])"),
    ]);
}

#[test]
fn json_parse_object_with_reviver() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var jsonString = JSON.stringify({
                    firstname: "boa",
                    lastname: "snake"
                });

                function dataReviver(key, value) {
                    if (key == 'lastname') {
                        return 'interpreter';
                    } else {
                        return value;
                    }
                }

                var jsonObj = JSON.parse(jsonString, dataReviver);
            "#}),
        TestAction::assert_eq("jsonObj.firstname", js_str!("boa")),
        TestAction::assert_eq("jsonObj.lastname", js_str!("interpreter")),
    ]);
}

#[test]
fn json_parse_sets_prototypes() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                const jsonString = "{\"ob\":{\"ject\":1},\"arr\": [0,1]}";
                const jsonObj = JSON.parse(jsonString);
            "#}),
        TestAction::assert("Object.getPrototypeOf(jsonObj.ob) === Object.prototype"),
        TestAction::assert("Object.getPrototypeOf(jsonObj.arr) === Array.prototype"),
    ]);
}

#[test]
fn json_fields_should_be_enumerable() {
    run_test_actions([
        TestAction::assert(indoc! {r#"
                var a = JSON.parse('{"x":0}');
                a.propertyIsEnumerable('x')
            "#}),
        TestAction::assert(indoc! {r#"
                var b = JSON.parse('[0, 1]');
                b.propertyIsEnumerable('0');
            "#}),
    ]);
}

#[test]
fn json_parse_with_no_args_throws_syntax_error() {
    // `JSON.parse()` is `JSON.parse(undefined)`, which Node answers with this message.
    run_test_actions([TestAction::assert_native_error(
        "JSON.parse();",
        JsNativeErrorKind::Syntax,
        "\"undefined\" is not valid JSON",
    )]);
}

#[test]
fn json_stringify_cyclic_object_throws_type_error() {
    run_test_actions([TestAction::assert_native_error(
        "var a = {}; a.a = a; JSON.stringify(a);",
        JsNativeErrorKind::Type,
        "cyclic object value",
    )]);
}

#[test]
fn json_stringify_cyclic_array_throws_type_error() {
    run_test_actions([TestAction::assert_native_error(
        "var a = []; a[0] = a; JSON.stringify(a);",
        JsNativeErrorKind::Type,
        "cyclic object value",
    )]);
}

#[test]
fn json_stringify_cyclic_nested_object_throws_type_error() {
    run_test_actions([TestAction::assert_native_error(
        "var a = {}; var b = { a }; a.b = b; JSON.stringify(a);",
        JsNativeErrorKind::Type,
        "cyclic object value",
    )]);
}

#[test]
fn json_stringify_builds_the_same_text_the_spec_path_did() {
    // Expected values are Node 22.21.1's own output, frozen here. Every case is one the
    // serializer has to fall back for, or one whose text the single-allocation assembly must
    // keep exactly.
    run_test_actions([
        // Gaps: the separator, the indent and the closing line feed are assembled separately.
        TestAction::assert(
            r#"JSON.stringify({a:1,b:[1,2]}, null, 2) === '{\n  "a": 1,\n  "b": [\n    1,\n    2\n  ]\n}'"#,
        ),
        TestAction::assert(
            r#"JSON.stringify({a:{b:{c:1}}}, null, 1) === '{\n "a": {\n  "b": {\n   "c": 1\n  }\n }\n}'"#,
        ),
        TestAction::assert(r#"JSON.stringify({a:1}, null, '\t') === '{\n\t"a": 1\n}'"#),
        // A `toJSON` method, an accessor and a proxy all go through the ordinary path.
        TestAction::assert(r#"JSON.stringify({a:{toJSON(){return 'T';}}}) === '{"a":"T"}'"#),
        TestAction::assert(r#"JSON.stringify({get a(){return 1;}}) === '{"a":1}'"#),
        TestAction::assert(
            r#"JSON.stringify(new Proxy({a:1},{ownKeys(){return ['a'];},getOwnPropertyDescriptor(){return {value:1,enumerable:true,configurable:true};},get(t,k){return k==='a'?1:undefined;}})) === '{"a":1}'"#,
        ),
        // A replacer function and a replacer array.
        TestAction::assert(
            r#"JSON.stringify({a:1,b:2}, (k,v) => typeof v === 'number' ? v*2 : v) === '{"a":2,"b":4}'"#,
        ),
        TestAction::assert(r#"JSON.stringify({a:1,b:2,c:3}, ['a','c']) === '{"a":1,"c":3}'"#),
        // A skipped member must not leave its separator behind.
        TestAction::assert(r#"JSON.stringify({a:undefined,b:1}) === '{"b":1}'"#),
        TestAction::assert(r#"JSON.stringify({a:function(){},b:1}) === '{"b":1}'"#),
        TestAction::assert(
            r#"JSON.stringify(Object.defineProperty({a:1},'b',{value:2,enumerable:false})) === '{"a":1}'"#,
        ),
        TestAction::assert(r#"JSON.stringify([1,,3]) === '[1,null,3]'"#),
        TestAction::assert(r#"JSON.stringify({}) === '{}'"#),
        TestAction::assert(r#"JSON.stringify([]) === '[]'"#),
        TestAction::assert(r#"JSON.stringify(Object.create(null)) === '{}'"#),
        // The three branches of QuoteJSONString: a control character, a quote and a backslash,
        // and a character outside Latin-1.
        TestAction::assert(r#"JSON.stringify('a\u0001b') === '"a\\u0001b"'"#),
        TestAction::assert(r#"JSON.stringify('a"b\\c') === '"a\\"b\\\\c"'"#),
        TestAction::assert(r#"JSON.stringify('日') === '"日"'"#),
    ]);
}

#[test]
fn json_parse_reads_a_lone_surrogate_as_node_does() {
    run_test_actions([
        // An escaped lone surrogate is the single code unit it names, not an error: it used to
        // reach the value through `String::from_utf16`, which rejects one.
        TestAction::assert(r#"JSON.parse('"\\ud800"').charCodeAt(0) === 55296"#),
        TestAction::assert(r#"JSON.parse('"\\ud800"').length === 1"#),
        // A lone surrogate that is not escaped is kept as the code unit it is.
        TestAction::assert(r#"JSON.parse('"\ud800"').charCodeAt(0) === 55296"#),
        // A pair stays a pair: two code units, one code point.
        TestAction::assert(r#"JSON.parse('"\\ud83d\\ude00"').length === 2"#),
        TestAction::assert(r#"JSON.parse('"\\ud83d\\ude00"').codePointAt(0) === 128512"#),
        // `\u0000` and `\u0001` are code units like any other.
        TestAction::assert(r#"JSON.parse('"\\u0000"').length === 1"#),
        TestAction::assert(r#"JSON.parse('"a\\u0001b"').length === 3"#),
    ]);
}

#[test]
fn json_parse_reads_nesting_deeper_than_the_script_parser_allows() {
    // The reader keeps its containers on a heap stack, so nesting costs memory rather than Rust
    // stack: the script parser this used to go through gave up at 128 levels.
    run_test_actions([
        TestAction::assert(r#"JSON.parse('['.repeat(10000) + ']'.repeat(10000)).length === 1"#),
        TestAction::assert(
            r#"(function () {
                   let v = JSON.parse('{"a":'.repeat(10000) + '1' + '}'.repeat(10000));
                   for (let i = 0; i < 10000; i++) {
                       v = v.a;
                   }
                   return v === 1;
               })()"#,
        ),
        // A number, a string and a literal close their container on their own.
        TestAction::assert(r#"JSON.parse('[[[1]]]')[0][0][0] === 1"#),
        TestAction::assert(r#"JSON.parse('{"a":{"b":{"c":true}}}').a.b.c === true"#),
        TestAction::assert(r#"JSON.parse('[{"a":[]},[],{}]').length === 3"#),
    ]);
}

#[test]
fn json_parse_reports_errors_the_way_node_does() {
    // Every message here is Node 22.21.1's own, and the position and line it names are too.
    run_test_actions([
        TestAction::assert_native_error(
            "JSON.parse('');",
            JsNativeErrorKind::Syntax,
            "Unexpected end of JSON input",
        ),
        TestAction::assert_native_error(
            "JSON.parse('   ');",
            JsNativeErrorKind::Syntax,
            "Unexpected end of JSON input",
        ),
        TestAction::assert_native_error(
            r#"JSON.parse("'a'");"#,
            JsNativeErrorKind::Syntax,
            "Unexpected token ''', \"'a'\" is not valid JSON",
        ),
        TestAction::assert_native_error(
            "JSON.parse('{\"a\":1,}');",
            JsNativeErrorKind::Syntax,
            "Expected double-quoted property name in JSON at position 7 (line 1 column 8)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('[1,]');",
            JsNativeErrorKind::Syntax,
            "Unexpected token ']', \"[1,]\" is not valid JSON",
        ),
        TestAction::assert_native_error(
            "JSON.parse('[1,2');",
            JsNativeErrorKind::Syntax,
            "Expected ',' or ']' after array element in JSON at position 4 (line 1 column 5)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('{\"a\":1 \"b\":2}');",
            JsNativeErrorKind::Syntax,
            "Expected ',' or '}' after property value in JSON at position 7 (line 1 column 8)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('[1] x');",
            JsNativeErrorKind::Syntax,
            "Unexpected non-whitespace character after JSON at position 4 (line 1 column 5)",
        ),
        TestAction::assert_native_error(
            r#"JSON.parse('"abc');"#,
            JsNativeErrorKind::Syntax,
            "Unterminated string in JSON at position 4 (line 1 column 5)",
        ),
        TestAction::assert_native_error(
            r#"JSON.parse('"a\\qb"');"#,
            JsNativeErrorKind::Syntax,
            "Bad escaped character in JSON at position 3 (line 1 column 4)",
        ),
        TestAction::assert_native_error(
            r#"JSON.parse('"\\u00zz"');"#,
            JsNativeErrorKind::Syntax,
            "Bad Unicode escape in JSON at position 5 (line 1 column 6)",
        ),
        TestAction::assert_native_error(
            r#"JSON.parse('"a\tb"');"#,
            JsNativeErrorKind::Syntax,
            "Bad control character in string literal in JSON at position 2 (line 1 column 3)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('-');",
            JsNativeErrorKind::Syntax,
            "No number after minus sign in JSON at position 1 (line 1 column 2)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('01');",
            JsNativeErrorKind::Syntax,
            "Unexpected number in JSON at position 1 (line 1 column 2)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('1.');",
            JsNativeErrorKind::Syntax,
            "Unterminated fractional number in JSON at position 2 (line 1 column 3)",
        ),
        TestAction::assert_native_error(
            "JSON.parse('1e');",
            JsNativeErrorKind::Syntax,
            "Exponent part is missing a number in JSON at position 2 (line 1 column 3)",
        ),
        // A text that is only one of the names JSON has no value for is quoted by itself.
        TestAction::assert_native_error(
            "JSON.parse('NaN');",
            JsNativeErrorKind::Syntax,
            "\"NaN\" is not valid JSON",
        ),
        TestAction::assert_native_error(
            "JSON.parse('Infinity');",
            JsNativeErrorKind::Syntax,
            "\"Infinity\" is not valid JSON",
        ),
        // A short text is quoted whole, a long one only up to the token.
        TestAction::assert(
            r#"(function () { try { JSON.parse("x".repeat(20)); } catch (e) { return e.message; } })() === 'Unexpected token ' + String.fromCharCode(39) + 'x' + String.fromCharCode(39) + ', "xxxxxxxxxxxxxxxxxxxx" is not valid JSON'"#,
        ),
        TestAction::assert(
            r#"(function () { try { JSON.parse("x".repeat(21)); } catch (e) { return e.message; } })() === 'Unexpected token ' + String.fromCharCode(39) + 'x' + String.fromCharCode(39) + ', "xxxxxxxxxx"... is not valid JSON'"#,
        ),
    ]);
}

#[test]
fn json_parse_answers_the_numbers_and_keys_node_does() {
    run_test_actions([
        // Numbers are read by `str::parse`, so they round the way every other double does.
        TestAction::assert("JSON.parse('-0') === 0"),
        TestAction::assert("Object.is(JSON.parse('-0'), -0)"),
        TestAction::assert("JSON.parse('1e400') === Infinity"),
        TestAction::assert("JSON.parse('12345678901234567890') === 12345678901234567890"),
        TestAction::assert("JSON.parse(' 1.5e-3 ') === 0.0015"),
        // A repeated key keeps the first position and the last value.
        TestAction::assert(
            r#"JSON.stringify(JSON.parse('{"a":1,"b":2,"a":3}')) === '{"a":3,"b":2}'"#,
        ),
        // `__proto__` is an own property of the object, not its prototype.
        TestAction::assert(
            r#"Object.getPrototypeOf(JSON.parse('{"__proto__":{"x":1}}')) === Object.prototype"#,
        ),
        TestAction::assert(
            r#"Object.prototype.hasOwnProperty.call(JSON.parse('{"__proto__":{"x":1}}'), '__proto__')"#,
        ),
        // A text that is one value inside a container nests as deep as it says.
        TestAction::assert(r#"JSON.parse('{"a":[{"b":[1]}]}').a[0].b[0] === 1"#),
    ]);
}

#[test]
fn json_parse_reads_a_whole_number_as_an_integer_value() {
    run_test_actions([
        TestAction::run("var parsed = JSON.parse('[0,123,-7,2147483647,2147483648,1.0,1e2,-0]');"),
        TestAction::inspect_context(|context| {
            let parsed = context
                .global_object()
                .get(js_string!("parsed"), context)
                .unwrap();
            let parsed = parsed.as_object().unwrap();
            let kinds: Vec<_> = (0..8_u32)
                .map(|index| {
                    matches!(
                        parsed.get(index, context).unwrap().variant(),
                        JsVariant::Integer32(_)
                    )
                })
                .collect();
            assert_eq!(kinds, [true, true, true, true, false, false, false, false]);
        }),
    ]);
}

#[test]
fn json_parse_with_a_reviver_throws_the_same_messages() {
    run_test_actions([TestAction::assert(
        r#"(function () {
                for (const text of ['{', '[1,]', '', '{"a" 1}', 'nul']) {
                    let plain, revived;
                    try { JSON.parse(text); } catch (e) { plain = e.message; }
                    try { JSON.parse(text, (k, v) => v); } catch (e) { revived = e.message; }
                    if (plain === undefined || plain !== revived) return false;
                }
                return true;
            })()"#,
    )]);
}

#[test]
fn json_parse_with_a_reviver_keeps_a_lone_surrogate() {
    // The values are built by the same reader with and without a reviver, so a lone surrogate,
    // escaped or raw, is the one code unit it is either way.
    run_test_actions([
        TestAction::assert(r#"JSON.parse('"\ud800"', (k, v) => v).length === 1"#),
        TestAction::assert(r#"JSON.parse('"\ud800"', (k, v) => v).charCodeAt(0) === 0xd800"#),
        TestAction::assert(r#"JSON.parse('"\ud800"', (k, v) => v).charCodeAt(0) === 0xd800"#),
        TestAction::assert(r#"JSON.parse('"\udc00"', (k, v) => v).charCodeAt(0) === 0xdc00"#),
        // A pair stays a pair; the same two units in the other order are two lone surrogates.
        TestAction::assert(r#"JSON.parse('"\ud83d\ude00"', (k, v) => v).length === 2"#),
        TestAction::assert(
            r#"JSON.parse('"\ud83d\ude00"', (k, v) => v).codePointAt(0) === 0x1f600"#,
        ),
        TestAction::assert(
            r#"(() => { const s = JSON.parse('"\ude00\ud83d"', (k, v) => v);
                         return s.length === 2 && s.codePointAt(0) === 0xde00 && s.codePointAt(1) === 0xd83d; })()"#,
        ),
        // Inside containers, as a key and as a value.
        TestAction::assert(
            r#"(() => { const o = JSON.parse('{"a\ud800":["\udfff",{"b":"\ud800x"}]}', (k, v) => v);
                         const [key] = Object.keys(o);
                         return key === 'a\ud800' && o[key][0] === '\udfff' && o[key][1].b === '\ud800x'; })()"#,
        ),
        // The reviver sees the text each primitive came from, lone surrogates included.
        TestAction::assert(
            r#"(() => { const seen = [];
                         JSON.parse('["\ud800", "\ud800", 1.50, -0, true, null]', (k, v, { source }) => { seen.push(source); return v; });
                         return seen.join('|') === '"\ud800"|"\ud800"|1.50|-0|true|null|'; })()"#,
        ),
        // A value the reviver replaced no longer has a source, and a key it added has none.
        TestAction::assert(
            r#"(() => { const seen = [];
                         JSON.parse('{"a":"\ud800","b":2}', function (k, v, c) {
                             if (k === 'a') { this.b = 3; }
                             seen.push(k + ':' + c.source);
                             return v;
                         });
                         return seen.join('|') === 'a:"\ud800"|b:undefined|:undefined'; })()"#,
        ),
        // Duplicate keys: the last one's source goes with the last one's value.
        TestAction::assert(
            r#"(() => { let source;
                         JSON.parse('{"a":1,"a":2}', (k, v, c) => { if (k === 'a') { source = c.source; } return v; });
                         return source === '2'; })()"#,
        ),
    ]);
}

#[test]
fn json_parse_with_a_reviver_reads_nesting_and_gives_up_before_the_stack_does() {
    // The reader nests as deep as memory allows, but the reviver's walk recurses on the native
    // stack: a depth it can take is revived, one it cannot throws a `RangeError` as V8 does.
    run_test_actions([
        TestAction::assert(
            r#"(() => { let n = 0;
                         JSON.parse('['.repeat(1000) + ']'.repeat(1000), (k, v) => { n++; return v; });
                         return n === 1000; })()"#,
        ),
        TestAction::assert(
            r#"(() => { try { JSON.parse('['.repeat(1000000) + ']'.repeat(1000000), (k, v) => v); }
                         catch (e) { return e instanceof RangeError; } })()"#,
        ),
    ]);
}

#[test]
fn json_parse_with_a_reviver_finds_each_keys_source_in_constant_time() {
    // A walk that searched the members of an object for each key would make 100,000 keys cost
    // billions of comparisons; this finishes in well under the bound if the lookup is by key.
    run_test_actions([TestAction::assert(
        r#"(() => {
               const text = '{' + Array.from({ length: 100000 }, (_, i) => '"k' + i + '":' + i).join(',') + '}';
               const start = Date.now();
               let sources = 0;
               JSON.parse(text, (k, v, { source }) => { if (source !== undefined) { sources++; } return v; });
               return sources === 100000 && Date.now() - start < 10000;
           })()"#,
    )]);
}

#[test]
fn o10_json_parse_shared_shape_proto_dups_indices_numbers_and_escapes() {
    run_test_actions([
        // `__proto__` must be created as an own data property, not mutate [[Prototype]].
        TestAction::assert(indoc! {r#"
            (() => {
                const o = JSON.parse('{"__proto__":{"polluted":1},"a":2}');
                return Object.getPrototypeOf(o) === Object.prototype
                    && Object.prototype.hasOwnProperty.call(o, '__proto__')
                    && o.__proto__.polluted === 1
                    && o.a === 2
                    && !('polluted' in o);
            })()
        "#}),
        // Duplicate keys overwrite in place while preserving first-seen key order.
        TestAction::assert(indoc! {r#"
            (() => {
                const o = JSON.parse('{"a":1,"b":2,"a":3,"c":4}');
                return o.a === 3 && o.b === 2 && o.c === 4 && Object.keys(o).join(',') === 'a,b,c';
            })()
        "#}),
        // Array-index keys sort before string keys per OrdinaryOwnPropertyKeys.
        TestAction::assert(indoc! {r#"
            (() => {
                const o = JSON.parse('{"b":1,"2":2,"0":3,"a":4}');
                return Object.keys(o).join(',') === '0,2,b,a' && o[0] === 3 && o[2] === 2;
            })()
        "#}),
        // Homogeneous objects share layout + out-of-range numbers + -0 + i32 bounds + escapes.
        TestAction::assert(indoc! {r#"
            (() => {
                const arr = JSON.parse('[{"id":0,"neg":-0,"min":-2147483648,"max":2147483647,"big":2147483648,"f":1.5,"s":"hi\\n\\"there\\"\\u0041"},{"id":1,"neg":-0,"min":-2147483648,"max":2147483647,"big":-2147483649,"f":1e309,"s":"ok\\u4e2d"}]');
                return arr.length === 2
                    && Object.is(arr[0].neg, -0)
                    && arr[0].min === -2147483648
                    && arr[0].max === 2147483647
                    && arr[0].big === 2147483648
                    && arr[0].s === 'hi\n"there"A'
                    && arr[1].big === -2147483649
                    && arr[1].f === Infinity
                    && arr[1].s === 'ok中';
            })()
        "#}),
        // Objects with > 64 properties and > 64 distinct shapes fall back cleanly.
        TestAction::assert(indoc! {r#"
            (() => {
                const parts = [];
                for (let i = 0; i < 80; i++) parts.push('"k' + i + '":' + i);
                const wide = JSON.parse('{' + parts.join(',') + '}');
                let ok = wide.k0 === 0 && wide.k79 === 79 && Object.keys(wide).length === 80;
                for (let i = 0; i < 80; i++) {
                    const branch = JSON.parse('{"b_' + i + '":' + i + '}');
                    if (branch['b_' + i] !== i) ok = false;
                }
                return ok;
            })()
        "#}),
    ]);
}

#[test]
fn o10_json_stringify_fast_and_spec_fallbacks() {
    run_test_actions([
        // Fast path: nested plain objects (including >4 out-of-object props), dense arrays,
        // holes, numbers, escapes, valid surrogate pairs, unpaired surrogates, non-enumerables.
        TestAction::assert(indoc! {r#"
            (() => {
                const obj = { a: 1, b: -2147483648, c: 3.5, d: NaN, e: Infinity, f: true, g: false, h: null, u: undefined, sym: Symbol('x') };
                Object.defineProperty(obj, 'hidden', { value: 99, enumerable: false });
                const arr = [1, , undefined, Symbol('y'), "a\"b\\c\n\u0001\uD83D\uDE00\uD800", obj];
                const out = JSON.stringify(arr);
                return out === '[1,null,null,null,"a\\"b\\\\c\\n\\u0001\uD83D\uDE00\\ud800",{"a":1,"b":-2147483648,"c":3.5,"d":null,"e":null,"f":true,"g":false,"h":null}]';
            })()
        "#}),
        // Cycle detection in fast path throws TypeError.
        TestAction::assert(indoc! {r#"
            (() => {
                const a = { x: 1 };
                a.self = a;
                try { JSON.stringify(a); return false; } catch (e) { return e instanceof TypeError; }
            })()
        "#}),
        // Non-enumerable own `toJSON` and prototype `toJSON` must still be invoked.
        TestAction::assert(indoc! {r#"
            (() => {
                const o = { a: 1 };
                Object.defineProperty(o, 'toJSON', { value() { return 42; }, enumerable: false });
                if (JSON.stringify({ x: o }) !== '{"x":42}') return false;
                Object.prototype.toJSON = function() { return 'proto'; };
                const res = JSON.stringify({ a: 1 });
                delete Object.prototype.toJSON;
                return res === '"proto"';
            })()
        "#}),
        // Getters, BigInt.prototype.toJSON, RawJson, indexed plain objects, deep nesting (>128).
        TestAction::assert(indoc! {r#"
            (() => {
                let hits = 0;
                const withGetter = { get a() { hits++; return 7; } };
                if (JSON.stringify(withGetter) !== '{"a":7}' || hits !== 1) return false;
                BigInt.prototype.toJSON = function() { return this.toString(); };
                const bi = JSON.stringify({ n: 123n });
                delete BigInt.prototype.toJSON;
                if (bi !== '{"n":"123"}') return false;
                if (JSON.stringify({ r: JSON.rawJSON('1.00') }) !== '{"r":1.00}') return false;
                if (JSON.stringify({ b: 1, 0: 2 }) !== '{"0":2,"b":1}') return false;
                let deep = { v: 1 };
                for (let i = 0; i < 150; i++) deep = { n: deep };
                return JSON.stringify(deep).endsWith('{"v":1}' + '}'.repeat(150));
            })()
        "#}),
    ]);
}

#[test]
fn o10_dense_array_join_and_latin1_string_split() {
    run_test_actions([
        // Dense Array.prototype.join fast path (Latin-1 & UTF-16 & holes & scalars) + fallbacks.
        TestAction::assert(indoc! {r#"
            (() => {
                const a = ['a', 1, -42, 2.5, true, false, null, undefined, , 'z'];
                if (a.join(',') !== 'a,1,-42,2.5,true,false,,,,z') return false;
                if (['你好', 1, '世界'].join('-') !== '你好-1-世界') return false;
                if ([].join(',') !== '') return false;
                const cyc = [1];
                cyc.push(cyc);
                if (cyc.join(',') !== '1,') return false;
                const custom = [{ toString() { return 'obj'; } }, 2];
                return custom.join(':') === 'obj:2';
            })()
        "#}),
        // Latin-1 single-byte String.prototype.split SWAR fast path (short/long/limit/edges).
        TestAction::assert(indoc! {r#"
            (() => {
                const longSeg = '0123456789abcdefghij';
                const s = ',' + longSeg + ',a,,bb,ccc,';
                const parts = s.split(',');
                if (parts.length !== 7 || parts[0] !== '' || parts[1] !== longSeg || parts[3] !== '' || parts[6] !== '') {
                    return false;
                }
                const limited = s.split(',', 3);
                if (limited.length !== 3 || limited[2] !== 'a') return false;
                if ('no-sep-here'.split(',').join('|') !== 'no-sep-here') return false;
                return '中,文,测,试'.split(',').join('-') === '中-文-测-试';
            })()
        "#}),
    ]);
}

#[test]
fn json_parse_fast_object_shape_cache_does_not_evict_active_parent() {
    run_test_actions([TestAction::assert(indoc! {r#"
        (() => {
            const items = [];
            for (let i = 0; i < 40; i++) {
                const cond = {};
                cond['k' + i] = i;
                cond['m' + (i % 7)] = 'v' + i;
                cond.regexFilter = '^https://example.test/' + i;
                items.push({
                    action: { type: 'block' },
                    condition: cond,
                    id: i + 1,
                    priority: 10,
                });
            }
            const parsed = JSON.parse(JSON.stringify(items));
            if (parsed.length !== 40) return false;
            for (let i = 0; i < 40; i++) {
                const r = parsed[i];
                if (!r || !r.action || r.action.type !== 'block') return false;
                if (!r.condition || r.condition.regexFilter !== '^https://example.test/' + i) return false;
                if (r.id !== i + 1 || r.priority !== 10) return false;
            }
            return true;
        })()
    "#})]);
}
