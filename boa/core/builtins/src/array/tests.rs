use super::Array;
use crate::{TestAction, run_test_actions};
use boa_core::{Context, JsNativeErrorKind, JsValue, builtins::Number, js_string};
use boa_macros::js_str;
use indoc::indoc;

#[test]
fn is_array() {
    run_test_actions([
        TestAction::assert("Array.isArray([])"),
        TestAction::assert("Array.isArray(new Array())"),
        TestAction::assert("Array.isArray(['a', 'b', 'c'])"),
        TestAction::assert("Array.isArray([1, 2, 3])"),
        TestAction::assert("!Array.isArray({})"),
        TestAction::assert("Array.isArray(new Array)"),
        TestAction::assert("!Array.isArray()"),
        TestAction::assert("!Array.isArray({ constructor: Array })"),
        TestAction::assert(
            "!Array.isArray({ push: Array.prototype.push, concat: Array.prototype.concat })",
        ),
        TestAction::assert("!Array.isArray(17)"),
        TestAction::assert("!Array.isArray({ __proto__: Array.prototype })"),
        TestAction::assert("!Array.isArray({ length: 0 })"),
    ]);
}

#[test]
fn of() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("arrayEquals(Array.of(1, 2, 3), [1, 2, 3])"),
        TestAction::assert(indoc! {r#"
            arrayEquals(
                Array.of(1, 'a', [], undefined, null),
                [1, 'a', [], undefined, null]
            )
            "#}),
        TestAction::assert("arrayEquals(Array.of(), [])"),
        TestAction::run("let a = Array.of.call(Date, 'a', undefined, 3);"),
        TestAction::assert("a instanceof Date"),
        TestAction::assert_eq("a[0]", js_str!("a")),
        TestAction::assert_eq("a[1]", JsValue::undefined()),
        TestAction::assert_eq("a[2]", 3),
        TestAction::assert_eq("a.length", 3),
    ]);
}

#[test]
fn concat() {
    run_test_actions([
        TestAction::run_harness(),
        // Empty ++ Empty
        TestAction::assert("arrayEquals([].concat([]), [])"),
        // Empty ++ NonEmpty
        TestAction::assert("arrayEquals([].concat([1]), [1])"),
        // NonEmpty ++ Empty
        TestAction::assert("arrayEquals([1].concat([]), [1])"),
        // NonEmpty ++ NonEmpty
        TestAction::assert("arrayEquals([1].concat([1]), [1, 1])"),
    ]);
}

#[test]
fn copy_within() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("arrayEquals([1,2,3,4,5].copyWithin(-2), [1,2,3,1,2])"),
        TestAction::assert("arrayEquals([1,2,3,4,5].copyWithin(0, 3), [4,5,3,4,5])"),
        TestAction::assert("arrayEquals([1,2,3,4,5].copyWithin(0, 3, 4), [4,2,3,4,5])"),
        TestAction::assert("arrayEquals([1,2,3,4,5].copyWithin(-2, -3, -1), [1,2,3,3,4])"),
    ]);
}

#[test]
fn join() {
    run_test_actions([
        TestAction::assert_eq("[].join('.')", js_string!()),
        TestAction::assert_eq("['a'].join('.')", js_str!("a")),
        TestAction::assert_eq("['a', 'b', 'c'].join('.')", js_str!("a.b.c")),
        TestAction::assert_eq("let a=[];a[0]=a;a[1]=a;a[2]=a;a.join()", js_str!(",,")),
    ]);
}

#[test]
fn to_string() {
    run_test_actions([
        TestAction::assert_eq("[].toString()", js_string!()),
        TestAction::assert_eq("['a'].toString()", js_str!("a")),
        TestAction::assert_eq("['a', 'b', 'c'].toString()", js_str!("a,b,c")),
    ]);
}

#[test]
fn every() {
    // taken from https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Array/every
    run_test_actions([
        TestAction::run(indoc! {r#"
                function appendingCallback(elem,index,arr) {
                    arr.push('new');
                    return elem !== "new";
                }
                function deletingCallback(elem,index,arr) {
                    arr.pop()
                    return elem < 3;
                }
            "#}),
        TestAction::assert("[11, 23, 45].every(e => e > 10)"),
        TestAction::assert("[].every(e => e < 10)"),
        TestAction::assert("![11, 23, 45].every(e => e < 10)"),
        TestAction::assert("[1,2,3,4].every(appendingCallback)"),
        TestAction::assert("[1,2,3,4].every(deletingCallback)"),
    ]);
}

#[test]
fn find() {
    run_test_actions([TestAction::assert_eq(
        "['a', 'b', 'c'].find(e => e == 'a')",
        js_str!("a"),
    )]);
}

#[test]
fn find_index() {
    run_test_actions([
        TestAction::assert_eq("[1, 2, 3].findIndex(e => e == 2)", 1),
        TestAction::assert_eq("[].findIndex(e => e == 2)", -1),
        TestAction::assert_eq("[4, 5, 6].findIndex(e => e == 2)", -1),
    ]);
}

#[test]
fn flat() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("arrayEquals( [[]].flat(), [] )"),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    ['a', ['b', 'c']].flat(),
                    ['a', 'b', 'c']
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    ['a', ['b', ['c'], 'd']].flat(2),
                    ['a', 'b', 'c', 'd']
                )
            "#}),
        TestAction::assert("arrayEquals( [[[[[['a']]]]]].flat(Infinity), ['a'] )"),
    ]);
}

#[test]
fn flat_map() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    [1, 2, 3].flatMap(i => [i * 2]),
                    [2, 4, 6]
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    ["it's Sunny", "in Cali"].flatMap(x => x.split(" ")),
                    ["it's", "Sunny", "in", "Cali"]
                )
            "#}),
    ]);
}

#[test]
fn flat_map_with_hole() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                var arr = [0, 1, 2];
                delete arr[1];
                arrayEquals(
                    arr.flatMap(i => [i * 2]),
                    [0, 4]
                )
            "#}),
    ]);
}

#[test]
fn flat_map_not_callable() {
    run_test_actions([TestAction::assert_native_error(
        indoc! {r#"
            var array = [1,2,3];
            array.flatMap("not a function");
        "#},
        JsNativeErrorKind::Type,
        "flatMap mapper function is not callable",
    )]);
}

#[test]
fn push() {
    run_test_actions([
        TestAction::run("var arr = [1, 2];"),
        TestAction::assert_eq("arr.push()", 2),
        TestAction::assert_eq("arr.push(3, 4)", 4),
        TestAction::assert_eq("arr[2]", 3),
        TestAction::assert_eq("arr[3]", 4),
    ]);
}

#[test]
fn pop() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                var one = [1];
                var many = [1, 2, 3, 4];
            "#}),
        TestAction::assert_eq("[].pop()", JsValue::undefined()),
        TestAction::assert_eq("one.pop()", 1),
        TestAction::assert("arrayEquals(one, [])"),
        TestAction::assert_eq("many.pop()", 4),
        TestAction::assert("arrayEquals(many, [1, 2, 3])"),
    ]);
}

#[test]
fn shift() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                var one = [1];
                var many = [1, 2, 3, 4];
            "#}),
        TestAction::assert_eq("[].shift()", JsValue::undefined()),
        TestAction::assert_eq("one.shift()", 1),
        TestAction::assert("arrayEquals(one, [])"),
        TestAction::assert_eq("many.shift()", 1),
        TestAction::assert("arrayEquals(many, [2, 3, 4])"),
    ]);
}

#[test]
fn unshift() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("var arr = [3, 4];"),
        TestAction::assert_eq("arr.unshift()", 2),
        TestAction::assert_eq("arr.unshift(1, 2)", 4),
        TestAction::assert("arrayEquals(arr, [1, 2, 3, 4])"),
    ]);
}

#[test]
fn reverse() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("var arr = [1, 2];"),
        TestAction::assert("arrayEquals(arr.reverse(), [2, 1])"),
        TestAction::assert("arrayEquals(arr, [2, 1])"),
    ]);
}

#[test]
fn index_of() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var one = ["a"];
                var many = ["a", "b", "c"];
                var duplicates = ["a", "b", "c", "a", "b"];
            "#}),
        // Empty
        TestAction::assert_eq("[].indexOf('a')", -1),
        // One
        TestAction::assert_eq("one.indexOf('a')", 0),
        // Missing from one
        TestAction::assert_eq("one.indexOf('b')", -1),
        // First in many
        TestAction::assert_eq("many.indexOf('a')", 0),
        // Second in many
        TestAction::assert_eq("many.indexOf('b')", 1),
        // First in duplicates
        TestAction::assert_eq("duplicates.indexOf('a')", 0),
        // Second in duplicates
        TestAction::assert_eq("duplicates.indexOf('b')", 1),
        // Positive fromIndex greater than array length
        TestAction::assert_eq("one.indexOf('a', 2)", -1),
        // Positive fromIndex missed match
        TestAction::assert_eq("many.indexOf('a', 1)", -1),
        // Positive fromIndex matched
        TestAction::assert_eq("many.indexOf('b', 1)", 1),
        // Positive fromIndex with duplicates
        TestAction::assert_eq("duplicates.indexOf('a', 1)", 3),
        // Negative fromIndex greater than array length
        TestAction::assert_eq("one.indexOf('a', -2)", 0),
        // Negative fromIndex missed match
        TestAction::assert_eq("many.indexOf('b', -1)", -1),
        // Negative fromIndex matched
        TestAction::assert_eq("many.indexOf('c', -1)", 2),
        // Negative fromIndex with duplicates
        TestAction::assert_eq("duplicates.indexOf('b', -2)", 4),
    ]);
}

#[test]
fn last_index_of() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var one = ["a"];
                var many = ["a", "b", "c"];
                var duplicates = ["a", "b", "c", "a", "b"];
            "#}),
        // Empty
        TestAction::assert_eq("[].lastIndexOf('a')", -1),
        // One
        TestAction::assert_eq("one.lastIndexOf('a')", 0),
        // Missing from one
        TestAction::assert_eq("one.lastIndexOf('b')", -1),
        // First in many
        TestAction::assert_eq("many.lastIndexOf('a')", 0),
        // Second in many
        TestAction::assert_eq("many.lastIndexOf('b')", 1),
        // 4th in duplicates
        TestAction::assert_eq("duplicates.lastIndexOf('a')", 3),
        // 5th in duplicates
        TestAction::assert_eq("duplicates.lastIndexOf('b')", 4),
        // Positive fromIndex greater than array length
        TestAction::assert_eq("one.lastIndexOf('a', 2)", 0),
        // Positive fromIndex missed match
        TestAction::assert_eq("many.lastIndexOf('c', 1)", -1),
        // Positive fromIndex matched
        TestAction::assert_eq("many.lastIndexOf('b', 1)", 1),
        // Positive fromIndex with duplicates
        TestAction::assert_eq("duplicates.lastIndexOf('a', 1)", 0),
        // Negative fromIndex greater than array length
        TestAction::assert_eq("one.lastIndexOf('a', -2)", -1),
        // Negative fromIndex missed match
        TestAction::assert_eq("many.lastIndexOf('c', -2)", -1),
        // Negative fromIndex matched
        TestAction::assert_eq("many.lastIndexOf('c', -1)", 2),
        // Negative fromIndex with duplicates
        TestAction::assert_eq("duplicates.lastIndexOf('b', -2)", 1),
    ]);
}

#[test]
fn fill_obj_ref() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                let obj = {};
                let a = new Array(3).fill(obj);
                obj.hi = 'hi'
            "#}),
        TestAction::assert_eq("a[2].hi", js_str!("hi")),
    ]);
}

#[test]
fn fill() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("var a = [1, 2, 3];"),
        TestAction::assert("arrayEquals(a.fill(4), [4, 4, 4])"),
        // make sure the array is modified
        TestAction::assert("arrayEquals(a, [4, 4, 4])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, '1'), [1, 4, 4])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, 1, 2), [1, 4, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, 1, 1), [1, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, 3, 3), [1, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, -3, -2), [4, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, NaN, NaN), [1, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, 3, 5), [1, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, '1.2', '2.5'), [1, 4, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, 'str'), [4, 4, 4])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, 'str', 'str'), [1, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, undefined, null), [1, 2, 3])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(4, undefined, undefined), [4, 4, 4])"),
        TestAction::assert("arrayEquals([1, 2, 3].fill(), [undefined, undefined, undefined])"),
    ]);
}

#[test]
fn includes_value() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var one = ["a"];
                var many = ["a", "b", "c"];
                var duplicates = ["a", "b", "c", "a", "b"];
            "#}),
        // Empty
        TestAction::assert("![].includes('a')"),
        // One
        TestAction::assert("one.includes('a')"),
        // Missing from one
        TestAction::assert("!one.includes('b')"),
        // In many
        TestAction::assert("many.includes('b')"),
        // Missing from many
        TestAction::assert("!many.includes('d')"),
        // In duplicates
        TestAction::assert("duplicates.includes('a')"),
        // Missing from duplicates
        TestAction::assert("!duplicates.includes('d')"),
    ]);
}

#[test]
fn map() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                var one = ["x"];
                var many = ["x", "y", "z"];
            "#}),
        // Empty
        TestAction::assert("arrayEquals([].map(v => v + '_'), [])"),
        // One
        TestAction::assert("arrayEquals(one.map(v => '_' + v), ['_x'])"),
        // Many
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    many.map(v => '_' + v + '_'),
                    ['_x_', '_y_', '_z_']
                )
            "#}),
        // assert the old arrays have not been modified
        TestAction::assert("arrayEquals(one, ['x'])"),
        TestAction::assert("arrayEquals(many, ['x', 'y', 'z'])"),
        // One but it uses `this` inside the callback
        TestAction::assert(indoc! {r#"
                var _this = { answer: 42 };

                function callback() {
                    return 'The answer to life is: ' + this.answer;
                }

                arrayEquals(
                    one.map(callback, _this),
                    ['The answer to life is: 42']
                )
            "#}),
    ]);
}

#[test]
fn slice() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("arrayEquals([].slice(), [])"),
        TestAction::assert("arrayEquals(['a'].slice(), ['a'])"),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    ["a", "b", "c", "d"].slice(1),
                    ["b", "c", "d"]
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    ["a", "b", "c", "d"].slice(2, 3),
                    ["c"]
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    ["a", "b", "c", "d"].slice(7),
                    []
                )
            "#}),
    ]);
}

#[test]
fn for_each() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var sum = 0;
                var indexSum = 0;
                var listLengthSum = 0;
                function callingCallback(item, index, list) {
                    sum += item;
                    indexSum += index;
                    listLengthSum += list.length;
                }
                [2, 3, 4, 5].forEach(callingCallback);
            "#}),
        TestAction::assert_eq("sum", 14),
        TestAction::assert_eq("indexSum", 6),
        TestAction::assert_eq("listLengthSum", 16),
    ]);
}

#[test]
fn for_each_push_value() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                var a = [1, 2, 3, 4];
                a.forEach((item, index, list) => list.push(item * 2));
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    a,
                    [1, 2, 3, 4, 2, 4, 6, 8]
                )
            "#}),
    ]);
}

#[test]
fn filter() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("var empty = [], one = ['1'], many = ['1', '0', '1'];"),
        // Empty
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    empty.filter(v => v === "1"),
                    []
                )
            "#}),
        // One filtered on "1"
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    one.filter(v => v === "1"),
                    ["1"]
                )
            "#}),
        //  One filtered on "0"
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    one.filter(v => v === "0"),
                    []
                )
            "#}),
        // Many filtered on "1"
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    many.filter(v => v === "1"),
                    ["1", "1"]
                )
            "#}),
        //  Many filtered on "0"
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    many.filter(v => v === "0"),
                    ["0"]
                )
            "#}),
        // assert the old arrays have not been modified
        TestAction::assert("arrayEquals(one, ['1'])"),
        TestAction::assert("arrayEquals(many, ['1', '0', '1'])"),
    ]);
}

#[test]
fn some() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("var array = [11, 23, 45];"),
        TestAction::assert("!array.some(e => e < 10)"),
        TestAction::assert("![].some(e => e < 10)"),
        TestAction::assert("array.some(e => e > 10)"),
        TestAction::assert(indoc! {r#"
                // Cases where callback mutates the array.
                var appendArray = [1,2,3,4];
                function appendingCallback(elem, index, arr) {
                    arr.push('new');
                    return elem !== "new";
                }

                appendArray.some(appendingCallback)
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    appendArray,
                    [1, 2, 3, 4, "new"]
                )
            "#}),
        TestAction::assert(indoc! {r#"
                var delArray = [1,2,3,4];
                function deletingCallback(elem,index,arr) {
                    arr.pop()
                    return elem < 3;
                }

                delArray.some(deletingCallback)
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    delArray,
                    [1, 2, 3]
                )
            "#}),
    ]);
}

#[test]
fn reduce() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var arr = [1, 2, 3, 4];
                function add(acc, x) {
                    return acc + x;
                }

                function addIdx(acc, _, idx) {
                    return acc + idx;
                }

                function addLen(acc, _x, _idx, arr) {
                    return acc + arr.length;
                }

                function addResize(acc, x, idx, arr) {
                    if(idx == 0) {
                        arr.length = 3;
                    }
                    return acc + x;
                }
                var delArray = [1, 2, 3, 4, 5];
                delete delArray[0];
                delete delArray[1];
                delete delArray[3];

            "#}),
        // empty array
        TestAction::assert_eq("[].reduce(add, 0)", 0),
        // simple with initial value
        TestAction::assert_eq("arr.reduce(add, 0)", 10),
        // without initial value
        TestAction::assert_eq("arr.reduce(add)", 10),
        // with some items missing
        TestAction::assert_eq("delArray.reduce(add, 0)", 8),
        // with index
        TestAction::assert_eq("arr.reduce(addIdx, 0)", 6),
        // with array
        TestAction::assert_eq("arr.reduce(addLen, 0)", 16),
        // resizing the array as reduce progresses
        TestAction::assert_eq("arr.reduce(addResize, 0)", 6),
        // Empty array
        TestAction::assert_native_error(
            "[].reduce((acc, x) => acc + x);",
            JsNativeErrorKind::Type,
            "Array.prototype.reduce: called on an empty array and with no initial value",
        ),
        // Array with no defined elements
        TestAction::assert_native_error(
            indoc! {r#"
                var deleteArr = [0, 1];
                delete deleteArr[0];
                delete deleteArr[1];
                deleteArr.reduce((acc, x) => acc + x);
            "#},
            JsNativeErrorKind::Type,
            "Array.prototype.reduce: called on an empty array and with no initial value",
        ),
        // No callback
        TestAction::assert_native_error(
            indoc! {r#"
                var someArr = [0, 1];
                someArr.reduce('');
            "#},
            JsNativeErrorKind::Type,
            "Array.prototype.reduce: callback function is not callable",
        ),
    ]);
}

#[test]
fn reduce_right() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var arr = [1, 2, 3, 4];
                function sub(acc, x) {
                    return acc - x;
                }

                function subIdx(acc, _, idx) {
                    return acc - idx;
                }

                function subLen(acc, _x, _idx, arr) {
                    return acc - arr.length;
                }

                function subResize(acc, x, idx, arr) {
                    if(idx == arr.length - 1) {
                        arr.length = 1;
                    }
                    return acc - x;
                }
                function subResize0(acc, x, idx, arr) {
                    if(idx == arr.length - 2) {
                        arr.length = 0;
                    }
                    return acc - x;
                }
                var delArray = [1, 2, 3, 4, 5];
                delete delArray[0];
                delete delArray[1];
                delete delArray[3];
            "#}),
        // empty array
        TestAction::assert_eq("[].reduceRight(sub, 0)", 0),
        // simple with initial value
        TestAction::assert_eq("arr.reduceRight(sub, 0)", -10),
        // without initial value
        TestAction::assert_eq("arr.reduceRight(sub)", -2),
        // with some items missing
        TestAction::assert_eq("delArray.reduceRight(sub, 0)", -8),
        // with index
        TestAction::assert_eq("arr.reduceRight(subIdx)", 1),
        // with array
        TestAction::assert_eq("arr.reduceRight(subLen)", -8),
        // resizing the array as reduce progresses
        TestAction::assert_eq("arr.reduceRight(subResize, 0)", -5),
        // reset array
        TestAction::run("arr = [1, 2, 3, 4];"),
        // resizing the array to 0 as reduce progresses
        TestAction::assert_eq("arr.reduceRight(subResize0, 0)", -7),
        // Empty array
        TestAction::assert_native_error(
            "[].reduceRight((acc, x) => acc + x);",
            JsNativeErrorKind::Type,
            "Array.prototype.reduceRight: called on an empty array and with no initial value",
        ),
        // Array with no defined elements
        TestAction::assert_native_error(
            indoc! {r#"
                var deleteArr = [0, 1];
                delete deleteArr[0];
                delete deleteArr[1];
                deleteArr.reduceRight((acc, x) => acc + x);
            "#},
            JsNativeErrorKind::Type,
            "Array.prototype.reduceRight: called on an empty array and with no initial value",
        ),
        // No callback
        TestAction::assert_native_error(
            indoc! {r#"
                var otherArr = [0, 1];
                otherArr.reduceRight("");
            "#},
            JsNativeErrorKind::Type,
            "Array.prototype.reduceRight: callback function is not callable",
        ),
    ]);
}

#[test]
fn call_array_constructor_with_one_argument() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("arrayEquals(new Array(0), [])"),
        TestAction::assert("arrayEquals(new Array(5), [,,,,,])"),
        TestAction::assert("arrayEquals(new Array('Hello, world!'), ['Hello, world!'])"),
    ]);
}

#[test]
fn array_values_simple() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Array.from([1, 2, 3].values()),
                    [1, 2, 3]
                )
            "#}),
    ]);
}

#[test]
fn array_keys_simple() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Array.from([1, 2, 3].keys()),
                    [0, 1, 2]
                )
            "#}),
    ]);
}

#[test]
fn array_entries_simple() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Array.from([1, 2, 3].entries()),
                    [
                        [0, 1],
                        [1, 2],
                        [2, 3]
                    ]
                )
            "#}),
    ]);
}

#[test]
fn array_values_empty() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Array.from([].values()),
                    []
                )
            "#}),
    ]);
}

#[test]
fn array_values_sparse() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                var array = Array();
                array[3] = 5;
                arrayEquals(
                    Array.from(array.values()),
                    [undefined, undefined, undefined, 5]
                )
            "#}),
    ]);
}

#[test]
fn array_symbol_iterator() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    Array.from([1, 2, 3][Symbol.iterator]()),
                    [1, 2, 3]
                )
            "#}),
    ]);
}

#[test]
fn array_values_symbol_iterator() {
    run_test_actions([TestAction::assert(indoc! {r#"
                var iterator = [1, 2, 3].values();
                iterator === iterator[Symbol.iterator]();
            "#})]);
}

#[test]
fn array_spread_arrays() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    [1, ...[2, 3]],
                    [1, 2, 3]
                )
            "#}),
    ]);
}

#[test]
fn array_spread_non_iterable() {
    run_test_actions([TestAction::assert_native_error(
        "const array2 = [...5];",
        JsNativeErrorKind::Type,
        "value with type `number` is not iterable",
    )]);
}

#[test]
fn get_relative_start() {
    #[track_caller]
    fn assert(context: &mut Context, arg: Option<&JsValue>, len: u64, expected: u64) {
        const UNDEFINED: &JsValue = &JsValue::undefined();
        let arg = arg.unwrap_or(UNDEFINED);
        assert_eq!(
            Array::get_relative_start(context, arg, len).unwrap(),
            expected
        );
    }
    run_test_actions([TestAction::inspect_context(|ctx| {
        assert(ctx, None, 10, 0);
        assert(ctx, Some(&JsValue::undefined()), 10, 0);
        assert(ctx, Some(&JsValue::new(f64::NEG_INFINITY)), 10, 0);
        assert(ctx, Some(&JsValue::new(f64::INFINITY)), 10, 10);
        assert(ctx, Some(&JsValue::new(-1)), 10, 9);
        assert(ctx, Some(&JsValue::new(1)), 10, 1);
        assert(ctx, Some(&JsValue::new(-11)), 10, 0);
        assert(ctx, Some(&JsValue::new(11)), 10, 10);
        assert(ctx, Some(&JsValue::new(f64::MIN)), 10, 0);
        assert(ctx, Some(&JsValue::new(Number::MIN_SAFE_INTEGER)), 10, 0);
        assert(ctx, Some(&JsValue::new(f64::MAX)), 10, 10);
        // This test is relevant only on 32-bit archs (where usize == u32 thus `len` is u32)
        assert(ctx, Some(&JsValue::new(Number::MAX_SAFE_INTEGER)), 10, 10);
    })]);
}

#[test]
fn get_relative_end() {
    #[track_caller]
    fn assert(context: &mut Context, arg: Option<&JsValue>, len: u64, expected: u64) {
        const UNDEFINED: &JsValue = &JsValue::undefined();
        let arg = arg.unwrap_or(UNDEFINED);
        assert_eq!(
            Array::get_relative_end(context, arg, len).unwrap(),
            expected
        );
    }
    run_test_actions([TestAction::inspect_context(|ctx| {
        assert(ctx, None, 10, 10);
        assert(ctx, Some(&JsValue::undefined()), 10, 10);
        assert(ctx, Some(&JsValue::new(f64::NEG_INFINITY)), 10, 0);
        assert(ctx, Some(&JsValue::new(f64::INFINITY)), 10, 10);
        assert(ctx, Some(&JsValue::new(-1)), 10, 9);
        assert(ctx, Some(&JsValue::new(1)), 10, 1);
        assert(ctx, Some(&JsValue::new(-11)), 10, 0);
        assert(ctx, Some(&JsValue::new(11)), 10, 10);
        assert(ctx, Some(&JsValue::new(f64::MIN)), 10, 0);
        assert(ctx, Some(&JsValue::new(Number::MIN_SAFE_INTEGER)), 10, 0);
        assert(ctx, Some(&JsValue::new(f64::MAX)), 10, 10);
        // This test is relevant only on 32-bit archs (where usize == u32 thus `len` is u32)
        assert(ctx, Some(&JsValue::new(Number::MAX_SAFE_INTEGER)), 10, 10);
    })]);
}

#[test]
fn array_length_is_not_enumerable() {
    run_test_actions([TestAction::assert(
        "!Object.getOwnPropertyDescriptor([], 'length').enumerable",
    )]);
}

#[test]
fn array_sort() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("let arr = ['80', '9', '700', 40, 1, 5, 200];"),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    arr.sort(),
                    [1, 200, 40, 5, "700", "80", "9"]
                )
            "#}),
        TestAction::assert(indoc! {r#"
                arrayEquals(
                    arr.sort((a, b) => a - b),
                    [1, 5, "9", 40, "80", 200, "700"]
                )
            "#}),
    ]);
}

#[test]
fn array_sort_with_an_inconsistent_comparator_does_not_panic() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            const big = Array.from({ length: 2000 }, (_, i) => (i * 7919) % 2003);
            const sorts = [
                () => Math.random() - 0.5,
                () => 1,
                () => -1,
                () => NaN,
                (a, b) => (a % 3 === 0 ? -1 : 1),
                (a, b) => (a < b ? 1 : -1) * (a % 2 ? 1 : -1),
            ];
            let count = 0;
            for (const cmp of sorts) {
                for (const len of [0, 1, 2, 15, 16, 17, 100, 2000]) {
                    const arr = big.slice(0, len);
                    const sorted = arr.slice().sort(cmp);
                    // The order is unspecified, but nothing is lost or duplicated.
                    if (sorted.length !== len) throw new Error("length");
                    if (sorted.slice().sort((a, b) => a - b).join() !== arr.slice().sort((a, b) => a - b).join()) {
                        throw new Error("contents");
                    }
                    arr.toSorted(cmp);
                    new Float64Array(arr).sort(cmp);
                    new Int32Array(arr).toSorted(cmp);
                    count++;
                }
            }
        "#}),
        TestAction::assert_eq("count", 48),
    ]);
}

#[test]
fn array_sort_is_stable_and_correct() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            let seed = 1;
            const rand = () => (seed = (seed * 16807) % 2147483647);
            const items = Array.from({ length: 5000 }, (_, i) => ({ key: rand() % 50, i }));
            const sorted = items.slice().sort((a, b) => a.key - b.key);
            let ok = sorted.length === items.length;
            for (let i = 1; i < sorted.length; i++) {
                const a = sorted[i - 1], b = sorted[i];
                if (a.key > b.key || (a.key === b.key && a.i > b.i)) ok = false;
            }
            const nums = Array.from({ length: 3000 }, rand);
            const asc = nums.slice().sort((a, b) => a - b);
            for (let i = 1; i < asc.length; i++) if (asc[i - 1] > asc[i]) ok = false;
            const desc = asc.slice().sort((a, b) => b - a);
            for (let i = 1; i < desc.length; i++) if (desc[i - 1] < desc[i]) ok = false;
            const holes = [3, , undefined, 1, , 2].sort();
        "#}),
        TestAction::assert("ok"),
        TestAction::assert_eq("holes.length", 6),
        TestAction::assert("holes[0] === 1 && holes[2] === 3 && holes[3] === undefined"),
        TestAction::assert("!(4 in holes) && !(5 in holes)"),
    ]);
}

#[test]
fn array_sort_stops_at_a_comparator_error() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            let calls = 0;
            let caught;
            try {
                Array.from({ length: 100 }, (_, i) => 100 - i).sort((a, b) => {
                    if (++calls === 30) throw new RangeError("stop");
                    return a - b;
                });
            } catch (e) {
                caught = e;
            }
        "#}),
        TestAction::assert("caught instanceof RangeError"),
        TestAction::assert_eq("calls", 30),
    ]);
}

#[test]
fn array_of_neg_zero() {
    run_test_actions([
        TestAction::run("let arr = [-0, -0, -0, -0];"),
        // Assert the parity of all items of the list.
        TestAction::assert("arr.every(x => (1/x) === -Infinity)"),
    ]);
}

#[test]
fn array_prototype_find_edge_cases() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("[].find(x => x === 1) === undefined"),
        TestAction::assert("[1, 2, 3].find(x => x === 99) === undefined"),
        TestAction::assert("[1, 2, 1].find(x => x === 1) === 1"),
        TestAction::assert(indoc! {r#"
            var obj = { name: "Alice" };
            [obj].find(x => x.name === "Alice") === obj
        "#}),
        TestAction::assert(indoc! {r#"
            var idx = -1;
            [10, 20, 30].find((v, i) => { idx = i; return v === 20; });
            idx === 1
        "#}),
        TestAction::assert(indoc! {r#"
            let arr = [1, , 3];
            arr.find(x => x === undefined) === undefined
        "#}),
    ]);
}

/// Finished proposals V8 ships, which Boa kept behind the `experimental` feature.
#[test]
fn shipped_proposals_are_available() {
    run_test_actions([
        TestAction::run(indoc! {r#"
            let fromAsync;
            Array.fromAsync([1, Promise.resolve(2), 3]).then((v) => { fromAsync = v; });

            const buffer = new ArrayBuffer(8);
            const moved = buffer.transfer(16);
            const fixed = moved.transferToFixedLength();
        "#}),
        TestAction::inspect_context(|context| {
            context.run_jobs().unwrap();
        }),
        TestAction::assert("Array.isArray(fromAsync) && fromAsync.join() === '1,2,3'"),
        TestAction::assert("buffer.detached && !fixed.detached && moved.detached"),
        TestAction::assert_eq("fixed.byteLength", 16),
        TestAction::assert("Error.isError(new TypeError()) && !Error.isError({})"),
        TestAction::assert_eq("typeof Atomics.pause", js_str!("function")),
    ]);
}

#[test]
fn array_iterator_may_be_stepped_again_from_a_length_trap() {
    // `next` reads the index, then `length`: a call from the `length` trap sees the old index.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            const a = [1, 2];
            let it, hit = false;
            const p = new Proxy(a, { get(t, k, r) {
              if (k === 'length' && !hit) { hit = true; log.push(JSON.stringify(it.next())); }
              return Reflect.get(t, k, r);
            } });
            it = Array.prototype.values.call(p);
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.join(' ');
        "#},
        js_str!(
            "{\"value\":1,\"done\":false} {\"value\":1,\"done\":false} {\"value\":2,\"done\":false} {\"done\":true}"
        ),
    )]);
}

#[test]
fn array_iterator_may_be_stepped_again_from_an_element_trap() {
    // The outer call has stored `index + 1` before it reads the element.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            let it, hit = false;
            const p = new Proxy([10, 20, 30], { get(t, k, r) {
              if (k === '0' && !hit) { hit = true; log.push(JSON.stringify(it.next())); }
              return Reflect.get(t, k, r);
            } });
            it = Array.prototype.values.call(p);
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.join(' ');
        "#},
        js_str!(
            "{\"value\":20,\"done\":false} {\"value\":10,\"done\":false} {\"value\":30,\"done\":false} {\"done\":true}"
        ),
    )]);
}

#[test]
fn array_iterator_may_be_drained_from_a_length_trap() {
    // A call that drains the iterator from the `length` trap does not stop the outer call.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            let it, hit = false;
            const p = new Proxy([1, 2, 3], { get(t, k, r) {
              if (k === 'length' && !hit) { hit = true; for (let i = 0; i < 5; i++) log.push(JSON.stringify(it.next())); }
              return Reflect.get(t, k, r);
            } });
            it = Array.prototype.entries.call(p);
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.join(' ');
        "#},
        js_str!(
            "{\"value\":[0,1],\"done\":false} {\"value\":[1,2],\"done\":false} {\"value\":[2,3],\"done\":false} {\"done\":true} {\"done\":true} {\"value\":[0,1],\"done\":false} {\"value\":[1,2],\"done\":false}"
        ),
    )]);
}

#[test]
fn array_iterator_may_be_stepped_past_the_end_from_an_element_trap() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            let it, hit = false;
            const p = new Proxy([1, 2], { get(t, k, r) {
              if (k === '1' && !hit) { hit = true; log.push(JSON.stringify(it.next())); log.push(JSON.stringify(it.next())); }
              return Reflect.get(t, k, r);
            } });
            it = Array.prototype.values.call(p);
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.join(' ');
        "#},
        js_str!(
            "{\"value\":1,\"done\":false} {\"done\":true} {\"done\":true} {\"value\":2,\"done\":false} {\"done\":true}"
        ),
    )]);
}

#[test]
fn array_iterator_may_be_stepped_again_from_a_length_getter() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            let it, hit = false;
            const o = { 0: 'a', 1: 'b', get length() { if (!hit) { hit = true; log.push(JSON.stringify(it.next())); } return 2; } };
            it = Array.prototype.values.call(o);
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.push(JSON.stringify(it.next()));
            log.join(' ');
        "#},
        js_str!(
            "{\"value\":\"a\",\"done\":false} {\"value\":\"a\",\"done\":false} {\"value\":\"b\",\"done\":false} {\"done\":true}"
        ),
    )]);
}

#[test]
fn array_iterator_may_iterate_itself() {
    // An array iterator over an array iterator has no elements.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const it = [1, 2][Symbol.iterator]();
            const self = Array.prototype.values.call(it);
            const log = [JSON.stringify(self.next()), JSON.stringify(self.next()), JSON.stringify(it.next()), typeof it.length];
            log.join(' ');
        "#},
        js_str!("{\"done\":true} {\"done\":true} {\"value\":1,\"done\":false} undefined"),
    )]);
}

#[test]
fn array_iterator_entries_may_iterate_itself() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const it = [1, 2].entries();
            const self = Array.prototype.entries.call(it);
            [JSON.stringify(self.next()), JSON.stringify(it.next())].join(" ");
        "#},
        js_str!("{\"done\":true} {\"value\":[0,1],\"done\":false}"),
    )]);
}

#[test]
fn concat_dense_fast_path_and_spec_edge_cases() {
    run_test_actions([
        TestAction::run_harness(),
        // Dense i32, f64, string, plain object, self-concat, and shallow clone.
        TestAction::assert("arrayEquals([1, 2].concat([3, 4], 5, []), [1, 2, 3, 4, 5])"),
        TestAction::assert("arrayEquals([1, 2].concat(), [1, 2])"),
        TestAction::assert(
            "(() => { const a = [1, 2]; return arrayEquals(a.concat(a), [1, 2, 1, 2]); })()",
        ),
        TestAction::assert(
            "arrayEquals([1.5, 2.5].concat([3], 'x', null, undefined), [1.5, 2.5, 3, 'x', null, undefined])",
        ),
        TestAction::assert(indoc! {r#"
            (() => {
                const o = { k: 1 };
                const r = ['a', 'b'].concat(['c'], o, Object.create(null));
                return r.length === 5 && r[0] === 'a' && r[2] === 'c' && r[3] === o;
            })()
        "#}),
        // Own Symbol.isConcatSpreadable on receiver, arg array, or plain object.
        TestAction::assert(indoc! {r#"
            (() => {
                const a = [1, 2];
                a[Symbol.isConcatSpreadable] = false;
                const r1 = [0].concat(a);
                const r2 = a.concat([3]);
                const spreadObj = { 0: 'x', 1: 'y', length: 2, [Symbol.isConcatSpreadable]: true };
                const r3 = ['w'].concat(spreadObj);
                return r1.length === 2 && r1[1] === a
                    && r2.length === 2 && r2[0] === a && r2[1] === 3
                    && arrayEquals(r3, ['w', 'x', 'y']);
            })()
        "#}),
        // Sparse arrays preserve holes and consult prototype elements.
        TestAction::assert(indoc! {r#"
            (() => {
                const sp = [1, , 3];
                const r = [0].concat(sp);
                return r.length === 4 && r[0] === 0 && r[1] === 1 && !(2 in r) && r[3] === 3;
            })()
        "#}),
        // Proxy traps are still invoked in spec order.
        TestAction::assert(indoc! {r#"
            (() => {
                const log = [];
                const p = new Proxy([10], {
                    get(t, k, r) { log.push(String(k)); return Reflect.get(t, k, r); }
                });
                const res = [1].concat(p);
                return arrayEquals(res, [1, 10]) && log.includes('Symbol(Symbol.isConcatSpreadable)');
            })()
        "#}),
        // Subclass / Symbol.species respected.
        TestAction::assert(indoc! {r#"
            (() => {
                class Sub extends Array {}
                const s = new Sub(1, 2);
                const r = s.concat([3]);
                return r instanceof Sub && arrayEquals(r, [1, 2, 3]);
            })()
        "#}),
        // Mutating Array.prototype[Symbol.isConcatSpreadable] deopts cleanly.
        TestAction::assert(indoc! {r#"
            (() => {
                Array.prototype[Symbol.isConcatSpreadable] = false;
                try {
                    const a = [1];
                    const b = [2];
                    const r = a.concat(b);
                    return r.length === 2 && r[0] === a && r[1] === b;
                } finally {
                    delete Array.prototype[Symbol.isConcatSpreadable];
                }
            })()
        "#}),
        // Mutating Array[Symbol.species] deopts cleanly.
        TestAction::assert(indoc! {r#"
            (() => {
                const orig = Object.getOwnPropertyDescriptor(Array, Symbol.species);
                let seen = 0;
                Object.defineProperty(Array, Symbol.species, {
                    configurable: true,
                    get() { seen++; return Array; }
                });
                try {
                    const r = [1].concat([2]);
                    return seen === 1 && arrayEquals(r, [1, 2]);
                } finally {
                    Object.defineProperty(Array, Symbol.species, orig);
                }
            })()
        "#}),
    ]);
}

#[test]
fn slice_and_for_each_dense_fast_path_edge_cases() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert("arrayEquals([10, 20, 30, 40].slice(1, 3), [20, 30])"),
        TestAction::assert("arrayEquals([1.5, 2.5, 3.5].slice(-2), [2.5, 3.5])"),
        TestAction::assert("arrayEquals(['a', 'b', 'c'].slice(2, 1), [])"),
        // Strict-mode arguments sliced via Array.prototype.slice.call(arguments, 1).
        TestAction::assert(indoc! {r#"
            (() => {
                'use strict';
                function f() { return Array.prototype.slice.call(arguments, 1); }
                return arrayEquals(f('drop', 'x', 'y'), ['x', 'y']);
            })()
        "#}),
        // Side effect in `start.valueOf()` mutating array before copy.
        TestAction::assert(indoc! {r#"
            (() => {
                const a = [1, 2, 3];
                const start = { valueOf() { delete a[1]; return 0; } };
                const r = a.slice(start);
                return r.length === 3 && r[0] === 1 && !(1 in r) && r[2] === 3;
            })()
        "#}),
        // forEach mutating elements mid-iteration (deleting / converting to getter).
        TestAction::assert(indoc! {r#"
            (() => {
                const a = [1, 2, 3, 4];
                const out = [];
                a.forEach((v, i) => {
                    out.push(v);
                    if (i === 0) delete a[2];
                    if (i === 1) Object.defineProperty(a, 3, { get() { return 40; } });
                });
                return arrayEquals(out, [1, 2, 40]);
            })()
        "#}),
    ]);
}
