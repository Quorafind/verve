use crate::{
    JsNativeErrorKind, JsValue, TestAction, js_string, native_function::NativeFunctionObject,
    run_test_actions,
};
use boa_macros::js_str;
use indoc::indoc;

#[test]
fn constructors() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var constructed = new RegExp("[0-9]+(\\.[0-9]+)?");
                var literal = /[0-9]+(\.[0-9]+)?/;
                var ctor_literal = new RegExp(/[0-9]+(\.[0-9]+)?/);
            "#}),
        TestAction::assert("constructed.test('1.0')"),
        TestAction::assert("literal.test('1.0')"),
        TestAction::assert("ctor_literal.test('1.0')"),
    ]);
}

#[test]
fn species() {
    run_test_actions([
        TestAction::run(indoc! {r#"
        var descriptor = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
        var accessor = descriptor.get;
        var name = Object.getOwnPropertyDescriptor(accessor, "name");
        var length = Object.getOwnPropertyDescriptor(accessor, "length");
        var thisVal = {};
        "#}),
        // length
        TestAction::assert_eq("length.value", 0),
        TestAction::assert("!length.enumerable"),
        TestAction::assert("!length.writable"),
        TestAction::assert("length.configurable"),
        // return-value
        TestAction::assert("Object.is(accessor.call(thisVal), thisVal)"),
        // symbol-species-name
        TestAction::assert_eq("name.value", js_str!("get [Symbol.species]")),
        TestAction::assert("!name.enumerable"),
        TestAction::assert("!name.writable"),
        TestAction::assert("name.configurable"),
        // symbol-species
        TestAction::assert_eq("descriptor.set", JsValue::undefined()),
        TestAction::assert_with_op("accessor", |v, _| {
            v.as_object()
                .is_some_and(|o| o.is::<NativeFunctionObject>())
        }),
        TestAction::assert("!descriptor.enumerable"),
        TestAction::assert("descriptor.configurable"),
    ]);
}

#[test]
fn flags() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                var re_gi = /test/gi;
                var re_sm = /test/sm;
                var re_u = /test/u;
            "#}),
        TestAction::assert("re_gi.global"),
        TestAction::assert("re_gi.ignoreCase"),
        TestAction::assert("!re_gi.multiline"),
        TestAction::assert("!re_gi.dotAll"),
        TestAction::assert("!re_gi.unicode"),
        TestAction::assert("!re_gi.sticky"),
        TestAction::assert_eq("re_gi.flags", js_str!("gi")),
        //
        TestAction::assert("!re_sm.global"),
        TestAction::assert("!re_sm.ignoreCase"),
        TestAction::assert("re_sm.multiline"),
        TestAction::assert("re_sm.dotAll"),
        TestAction::assert("!re_sm.unicode"),
        TestAction::assert("!re_sm.sticky"),
        TestAction::assert_eq("re_sm.flags", js_str!("ms")),
        //
        TestAction::assert("!re_u.global"),
        TestAction::assert("!re_u.ignoreCase"),
        TestAction::assert("!re_u.multiline"),
        TestAction::assert("!re_u.dotAll"),
        TestAction::assert("re_u.unicode"),
        TestAction::assert("!re_u.sticky"),
        TestAction::assert_eq("re_u.flags", js_str!("u")),
    ]);
}

#[test]
fn escape() {
    run_test_actions([
        TestAction::assert_eq(
            r"RegExp.escape('The Quick Brown Fox')",
            js_str!("\\x54he\\x20Quick\\x20Brown\\x20Fox"),
        ),
        TestAction::assert_eq(
            r"RegExp.escape('Buy it. use it. break it. fix it.')",
            js_str!("\\x42uy\\x20it\\.\\x20use\\x20it\\.\\x20break\\x20it\\.\\x20fix\\x20it\\."),
        ),
        TestAction::assert_eq(r"RegExp.escape('(*.*)')", js_str!("\\(\\*\\.\\*\\)")),
        TestAction::assert_eq(r"RegExp.escape('｡^･ｪ･^｡')", js_str!("｡\\^･ｪ･\\^｡")),
        TestAction::assert_eq(
            r"RegExp.escape('😊 *_* +_+ ... 👍')",
            js_str!("😊\\x20\\*_\\*\\x20\\+_\\+\\x20\\.\\.\\.\\x20👍"),
        ),
        TestAction::assert_eq(
            r"RegExp.escape('\\d \\D (?:)')",
            js_str!("\\\\d\\x20\\\\D\\x20\\(\\?\\x3a\\)"),
        ),
        TestAction::assert_native_error(
            "RegExp.escape(1)",
            JsNativeErrorKind::Type,
            "RegExp.escape requires a string argument",
        ),
    ]);
}

#[test]
fn last_index() {
    run_test_actions([
        TestAction::run(r"var regex = /[0-9]+(\.[0-9]+)?/g;"),
        TestAction::assert_eq("regex.lastIndex", 0),
        TestAction::assert("regex.test('1.0foo')"),
        TestAction::assert_eq("regex.lastIndex", 3),
        TestAction::assert("!regex.test('1.0foo')"),
        TestAction::assert_eq("regex.lastIndex", 0),
    ]);
}

#[test]
fn exec() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r"
                var re = /quick\s(brown).+?(jumps)/ig;
                var result = re.exec('The Quick Brown Fox Jumps Over The Lazy Dog');
            "}),
        TestAction::assert(indoc! {r#"
            arrayEquals(
                result,
                ["Quick Brown Fox Jumps", "Brown", "Jumps"]
            )
        "#}),
        TestAction::assert_eq("result.index", 4),
        TestAction::assert_eq(
            "result.input",
            js_str!("The Quick Brown Fox Jumps Over The Lazy Dog"),
        ),
    ]);
}

#[test]
fn no_panic_on_parse_fail() {
    run_test_actions([
        TestAction::assert_native_error(
            r"var re = /]/u;",
            JsNativeErrorKind::Syntax,
            "Invalid regular expression literal: Invalid atom character at line 1, col 10",
        ),
        TestAction::assert_native_error(
            r"var re = /a{/u;",
            JsNativeErrorKind::Syntax,
            "Invalid regular expression literal: Invalid quantifier at line 1, col 10",
        ),
    ]);
}

#[test]
fn to_string() {
    run_test_actions([
        TestAction::assert_eq("(new RegExp('a+b+c')).toString()", js_str!("/a+b+c/")),
        TestAction::assert_eq("(new RegExp('bar', 'g')).toString()", js_str!("/bar/g")),
        TestAction::assert_eq(r"(new RegExp('\\n', 'g')).toString()", js_string!(r"/\n/g")),
        TestAction::assert_eq(r"/\n/g.toString()", js_string!(r"/\n/g")),
        TestAction::assert_eq(r"/,\;/.toString()", js_string!(r"/,\;/")),
    ]);
}
#[test]
fn search() {
    const ERROR: &str = "RegExp.prototype[Symbol.search] method called on incompatible value";
    run_test_actions([
        TestAction::run(indoc! {r#"
                var search = Object.getOwnPropertyDescriptor(RegExp.prototype, Symbol.search);
                var length = Object.getOwnPropertyDescriptor(search.value, 'length');
                var name = Object.getOwnPropertyDescriptor(search.value, 'name');
            "#}),
        // prop-desc
        TestAction::assert("!search.enumerable"),
        TestAction::assert("search.writable"),
        TestAction::assert("search.configurable"),
        // length
        TestAction::assert_eq("length.value", 1),
        TestAction::assert("!length.enumerable"),
        TestAction::assert("!length.writable"),
        TestAction::assert("length.configurable"),
        // name
        TestAction::assert_eq("name.value", js_str!("[Symbol.search]")),
        TestAction::assert("!name.enumerable"),
        TestAction::assert("!name.writable"),
        TestAction::assert("name.configurable"),
        // success-return-val
        TestAction::assert_eq("/a/[Symbol.search]('abc')", 0),
        TestAction::assert_eq("/b/[Symbol.search]('abc')", 1),
        TestAction::assert_eq("/c/[Symbol.search]('abc')", 2),
        // failure-return-val
        TestAction::assert_eq("/z/[Symbol.search]('a')", -1),
        // coerce-string
        TestAction::assert_eq(
            indoc! {r#"
                /ring/[Symbol.search]({
                    toString: function() {
                        return 'toString value';
                    }
                });
            "#},
            4,
        ),
        // this-val-non-obj
        TestAction::assert_native_error("search.value.call()", JsNativeErrorKind::Type, ERROR),
        TestAction::assert_native_error(
            "search.value.call(undefined)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error("search.value.call(null)", JsNativeErrorKind::Type, ERROR),
        TestAction::assert_native_error("search.value.call(true)", JsNativeErrorKind::Type, ERROR),
        TestAction::assert_native_error(
            "search.value.call('string')",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error(
            "search.value.call(Symbol.search)",
            JsNativeErrorKind::Type,
            ERROR,
        ),
        TestAction::assert_native_error("search.value.call(86)", JsNativeErrorKind::Type, ERROR),
        // u-lastindex-advance
        TestAction::assert_eq(r"/\udf06/u[Symbol.search]('\ud834\udf06')", -1),
        TestAction::assert_eq("/a/[Symbol.search](\"a\")", 0),
        TestAction::assert_eq("/a/[Symbol.search](\"ba\")", 1),
        TestAction::assert_eq("/a/[Symbol.search](\"bb\")", -1),
        TestAction::assert_eq("/u/[Symbol.search](null)", 1),
        TestAction::assert_eq("/d/[Symbol.search](undefined)", 2),
    ]);
}

#[test]
fn regular_expression_construction_independent_of_global_reg_exp() {
    let regex = "/abc/";
    run_test_actions([
        TestAction::run(regex),
        TestAction::run("RegExp = null"),
        TestAction::run(regex),
    ]);
}

#[test]
fn regexp_no_panic_on_empty_class_quantifier() {
    // Regression test for https://github.com/boa-dev/boa/issues/2718
    // `/[]*1/u.exec()` previously caused a panic in the regress crate.
    // It should return null without panicking.
    run_test_actions([TestAction::assert_eq("/[]*1/u.exec()", JsValue::null())]);
}

#[test]
fn match_all_over_a_latin1_subject_keeps_the_last_index_and_input() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                const subject = "2026-11-03 INFO a\n2026-11-04 WARN b\n";
                const re = /(\d{4})-(\d\d)-(\d\d) (\w+) (\w)/g;
                const matches = [];
                for (const m of subject.matchAll(re)) {
                    matches.push([m[0], m[1], m[4], m.index, m.input === subject]);
                }
            "#}),
        // Node 22.21.1 prints `[["2026-11-03 INFO a","2026","INFO",0,true],["2026-11-04 WARN b","2026","WARN",18,true]]`.
        TestAction::assert(indoc! {r#"
                matches.length === 2 &&
                matches[0][0] === "2026-11-03 INFO a" &&
                matches[0][1] === "2026" &&
                matches[0][2] === "INFO" &&
                matches[0][3] === 0 &&
                matches[0][4] === true &&
                matches[1][0] === "2026-11-04 WARN b" &&
                matches[1][3] === 18 &&
                matches[1][4] === true
            "#}),
    ]);
}

#[test]
fn replace_over_a_latin1_subject_replaces_every_match() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                const subject = "2026-11-03 INFO a\n2026-11-04 WARN b\n";
                const re = /(\d{4})-(\d\d)-(\d\d) (\w+) (\w)/g;
                const replaced = subject.replace(re, "$4-$5");
                const wide = "2026-11-03 信息 行 7\n2026-11-04 警告 行 8\n";
                const wideRe = /(\d{4})-(\d\d)-(\d\d) (\S+) \S+ (\d)/g;
                const wideReplaced = wide.replace(wideRe, "$4-$5");
            "#}),
        // Both strings come from Node 22.21.1.
        TestAction::assert_eq("replaced", js_str!("INFO-a\nWARN-b\n")),
        TestAction::assert_eq("wideReplaced", js_str!("信息-7\n警告-8\n")),
    ]);
}

#[test]
fn exec_loop_over_a_latin1_subject_advances_once_per_match() {
    run_test_actions([
        TestAction::run(indoc! {r#"
                const subject = "a1 b2 c3";
                const re = /[a-z](\d)/g;
                const seen = [];
                let m;
                while ((m = re.exec(subject)) !== null) {
                    seen.push([m[0], m[1], m.index, re.lastIndex]);
                }
                const after = re.lastIndex;
                const again = re.exec(subject);
            "#}),
        // Node 22.21.1 prints `[["a1","1",0,2],["b2","2",3,5],["c3","3",6,8]] 0 a1`.
        TestAction::assert(indoc! {r#"
                seen.length === 3 &&
                seen[0][0] === "a1" && seen[0][1] === "1" && seen[0][2] === 0 && seen[0][3] === 2 &&
                seen[1][0] === "b2" && seen[1][2] === 3 && seen[1][3] === 5 &&
                seen[2][0] === "c3" && seen[2][2] === 6 && seen[2][3] === 8 &&
                after === 0 && again !== null && again[0] === "a1"
            "#}),
    ]);
}

#[test]
fn split_on_a_latin1_subject_captures_groups() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::assert(
            "arrayEquals('a1b2c3'.split(/(\\d)/), ['a', '1', 'b', '2', 'c', '3', ''])",
        ),
        TestAction::assert("arrayEquals('a1b2c3'.split(/(\\d)/, 3), ['a', '1', 'b'])"),
    ]);
}

/// One pattern scanning two different Latin-1 subjects in turn: the widened copy belongs to the
/// subject it was made from, so neither scan sees the other's code units.
#[test]
fn one_pattern_scans_two_latin1_subjects_in_turn() {
    run_test_actions([
        TestAction::run_harness(),
        TestAction::run(indoc! {r#"
                const re = /\d/g;
                const first = "a1 b2 c3";
                const second = "d4 e5";
                const indexes = (subject) => Array.from(subject.matchAll(re), (m) => m.index);
                const firstAgain = indexes(first);
                const secondIndexes = indexes(second);
                const firstThird = indexes(first);
            "#}),
        // Node 22.21.1 prints `[1,4,7] [1,4] [1,4,7]` for this program.
        TestAction::assert("arrayEquals(firstAgain, [1, 4, 7])"),
        TestAction::assert("arrayEquals(secondIndexes, [1, 4])"),
        TestAction::assert("arrayEquals(firstThird, [1, 4, 7])"),
    ]);
}

/// The widened Latin-1 subject is kept for the matches that follow within one `regress` scan and
/// dropped at its end, while `boa_regex` (`Fast`) scans Latin-1 directly without ever widening.
#[test]
fn a_scan_keeps_the_widened_subject_only_while_it_runs() {
    fn widened(_: &mut crate::Context) -> bool {
        super::WIDENED.with_borrow(Option::is_some)
    }

    run_test_actions([
        // Fast-backend regexes scan long Latin-1 subjects directly without populating WIDENED.
        TestAction::run("const fastRe = /a/g; const subject = 'a' + 'X'.repeat(200) + 'aY';"),
        TestAction::assert("fastRe.exec(subject) !== null && fastRe.lastIndex === 1"),
        TestAction::inspect_context(|context| {
            assert!(
                !widened(context),
                "fast backend scans Latin-1 without widening"
            );
        }),
        TestAction::assert("fastRe.exec(subject) !== null && fastRe.lastIndex === 202"),
        TestAction::assert("fastRe.exec(subject) === null"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "fast backend never populates WIDENED");
        }),
        // Short Latin-1 subjects (<= STACK_WIDEN_MAX) on `regress` widen on the stack.
        TestAction::run("const shortRe = /(?<ch>a)/g; const shortSubject = 'aXaY';"),
        TestAction::assert("shortRe.exec(shortSubject) !== null && shortRe.lastIndex === 1"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "short Latin-1 widens on the stack");
        }),
        // Longer Latin-1 subjects on `regress` keep the widening during a global scan and drop it at the end.
        TestAction::run("const re = /(?<ch>a)/g;"),
        TestAction::assert("re.exec(subject) !== null && re.lastIndex === 1"),
        TestAction::inspect_context(|context| assert!(widened(context), "a running scan keeps it")),
        TestAction::assert("re.exec(subject) !== null && re.lastIndex === 202"),
        TestAction::assert("re.exec(subject) === null"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "a finished scan drops it");
        }),
        // A non-global, non-sticky `regress` search has one match and drops the widening immediately.
        TestAction::assert("/(?<ch>a)/.test(subject)"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "a single search drops it");
        }),
    ]);
}

/// `split` probes the subject with a sticky splitter and keeps the widening between probes, so
/// the split itself has to drop it — including on the `limit` returns and the empty-subject path.
#[test]
fn a_split_drops_the_widened_subject_at_every_exit() {
    fn widened(_: &mut crate::Context) -> bool {
        super::WIDENED.with_borrow(Option::is_some)
    }

    run_test_actions([
        TestAction::run_harness(),
        TestAction::run("const subject = 'a,b,c';"),
        TestAction::assert("arrayEquals(subject.split(/,/), ['a', 'b', 'c'])"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "a finished split drops it");
        }),
        // Node 22.21.1 prints `[a,b]` for a limit of 2.
        TestAction::assert("arrayEquals('a,b,c'.split(/,/, 2), ['a', 'b'])"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "a split stopped by its limit drops it");
        }),
        TestAction::assert("arrayEquals(''.split(/,/), [''])"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "a split of an empty subject drops it");
        }),
        // A search runs one `exec`, which keeps the widening for a next match that never comes.
        TestAction::assert("/b/g.test(subject) && 'a,b'.search(/b/g) === 2"),
        TestAction::inspect_context(|context| {
            assert!(!widened(context), "a search drops it");
        }),
        // A getter that throws leaves the same way.
        TestAction::run(indoc! {r#"
                const bad = /,/;
                Object.defineProperty(bad, "flags", {
                    get() { throw new Error("nope"); },
                });
            "#}),
        TestAction::assert(
            "(function () { try { 'a,b'.split(bad); return false; } catch (e) { return e.message === 'nope'; } })()",
        ),
        TestAction::inspect_context(|context| {
            assert!(
                !widened(context),
                "a split that threw on the way out drops it"
            );
        }),
    ]);
}

#[test]
fn match_result_carries_groups_and_indices_as_node_does() {
    // Expected values are Node 22.21.1's own output, frozen here.
    run_test_actions([
        // Without the `d` flag the result has no `indices`, and its `groups` is undefined
        // when the pattern has no named group.
        TestAction::assert("!('indices' in /a/.exec('a'))"),
        TestAction::assert("/a/.exec('a').groups === undefined"),
        TestAction::assert(
            "Reflect.ownKeys(/a/.exec('a')).join() === '0,length,index,input,groups'",
        ),
        // With `d` the indices array exists, with the whole match at [0] and one entry per group.
        TestAction::assert("'indices' in /a/d.exec('a')"),
        TestAction::assert("/a/d.exec('a').indices[0].join() === '0,1'"),
        // A group that did not participate is undefined in both arrays, not a pair.
        TestAction::assert("/a(b)?c/d.exec('ac')[1] === undefined"),
        TestAction::assert("/a(b)?c/d.exec('ac').indices[1] === undefined"),
        // A named group is reachable by name in `groups` and in `indices.groups`, and the
        // unmatched one stays undefined in both.
        TestAction::assert("/(?<x>a)/d.exec('a').groups.x === 'a'"),
        TestAction::assert("/(?<x>a)/d.exec('a').indices.groups.x.join() === '0,1'"),
        TestAction::assert("/(?<x>a)?b/.exec('b').groups.x === undefined"),
        TestAction::assert(
            "Object.keys(/(?<x>a)(?<y>b)?/d.exec('a').indices.groups).join() === 'x,y'",
        ),
        TestAction::assert("/(?<x>a)(?<y>b)?/d.exec('a').indices.groups.y === undefined"),
        TestAction::assert("/(?<x>a)(?<y>b)?/d.exec('a').indices.length === 3"),
        // Without `d` a named-group match still has `groups` but no indices object.
        TestAction::assert("/(?<x>a)/.exec('a').groups.x === 'a'"),
        TestAction::assert("!('indices' in /(?<x>a)/.exec('a'))"),
    ]);
}

#[test]
fn regexp_string_iterator_may_be_stepped_again_from_exec() {
    // `exec` calls `next` on the iterator that is running it.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            const orig = RegExp.prototype.exec;
            let it, hit = false;
            RegExp.prototype.exec = function (s) {
              if (!hit) { hit = true; try { log.push(JSON.stringify(it.next())); } catch (e) { log.push(e.constructor.name + ': ' + e.message); } }
              return orig.call(this, s);
            };
            it = 'aaa'.matchAll(/a/g);
            try { log.push(JSON.stringify(it.next())); } catch (e) { log.push('outer ' + e.constructor.name); }
            RegExp.prototype.exec = orig;
            log.join(' | ');
        "#},
        js_str!("{\"value\":[\"a\"],\"done\":false} | {\"value\":[\"a\"],\"done\":false}"),
    )]);
}

#[test]
fn regexp_string_iterator_steps_in_order_when_exec_steps_it() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            const orig = RegExp.prototype.exec;
            let it, hit = false;
            RegExp.prototype.exec = function (s) {
              const m = orig.call(this, s);
              if (m && !hit) { hit = true; const inner = it.next(); log.push('inner ' + inner.value.index + ' ' + inner.done); }
              return m;
            };
            it = 'aaa'.matchAll(/a/g);
            const outer = it.next();
            log.push('outer ' + outer.value.index);
            log.push(JSON.stringify(it.next().value.index));
            RegExp.prototype.exec = orig;
            log.join(' | ');
        "#},
        js_str!("inner 1 false | outer 0 | 2"),
    )]);
}

#[test]
fn regexp_string_iterator_completed_by_a_nested_step() {
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            const log = [];
            const orig = RegExp.prototype.exec;
            let it, hit = false;
            RegExp.prototype.exec = function (s) {
              if (!hit) { hit = true; log.push(JSON.stringify(it.next().done)); }
              return orig.call(this, s);
            };
            it = 'a'.matchAll(/a/g);
            log.push(JSON.stringify(it.next().done), JSON.stringify(it.next().done));
            RegExp.prototype.exec = orig;
            log.join(' ');
        "#},
        js_str!("false true true"),
    )]);
}

#[test]
fn regexp_string_iterator_is_completed_when_exec_throws() {
    // The specification's closure ends at the throw, so every later `next` is done. Node 22
    // keeps stepping after the throw instead.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            class R extends RegExp { n = 0; exec(s) { if (this.n++ === 1) throw new Error('E'); return super.exec(s); } }
            const it = 'aaa'.matchAll(new R('a', 'g'));
            const log = [];
            for (let i = 0; i < 4; i++) {
              try { log.push(JSON.stringify(it.next())); } catch (e) { log.push('threw'); }
            }
            log.join(' | ');
        "#},
        js_str!("{\"value\":[\"a\"],\"done\":false} | threw | {\"done\":true} | {\"done\":true}"),
    )]);
}

#[test]
fn regexp_string_iterator_is_completed_when_to_string_throws() {
    // The specification's closure ends at the throw, so every later `next` is done. Node 22
    // keeps stepping after the throw instead.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            class R extends RegExp { n = 0; exec(s) { const m = super.exec(s); if (this.n++ === 1) return { 0: { toString() { throw new Error('E'); } }, index: 0 }; return m; } }
            const it = 'aaa'.matchAll(new R('a', 'g'));
            const log = [];
            for (let i = 0; i < 4; i++) {
              try { log.push(JSON.stringify(it.next())); } catch (e) { log.push('threw'); }
            }
            log.join(' | ');
        "#},
        js_str!("{\"value\":[\"a\"],\"done\":false} | threw | {\"done\":true} | {\"done\":true}"),
    )]);
}

#[test]
fn regexp_string_iterator_is_completed_when_last_index_read_throws() {
    // The specification's closure ends at the throw, so every later `next` is done. Node 22
    // keeps stepping after the throw instead.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            class R extends RegExp { n = 0; exec(s) { const m = super.exec(s); if (this.n++ === 0) this.lastIndex = { valueOf() { throw new Error('E'); } }; return m; } }
            const it = 'abc'.matchAll(new R('', 'g'));
            const log = [];
            for (let i = 0; i < 4; i++) {
              try { log.push(JSON.stringify(it.next())); } catch (e) { log.push('threw'); }
            }
            log.join(' | ');
        "#},
        js_str!("threw | {\"done\":true} | {\"done\":true} | {\"done\":true}"),
    )]);
}

#[test]
fn regexp_string_iterator_is_completed_when_last_index_write_throws() {
    // The specification's closure ends at the throw, so every later `next` is done. Node 22
    // keeps stepping after the throw instead.
    run_test_actions([TestAction::assert_eq(
        indoc! {r#"
            class R extends RegExp { n = 0; exec(s) { const m = super.exec(s); if (this.n++ === 0) Object.defineProperty(this, 'lastIndex', { writable: false }); return m; } }
            const it = 'abc'.matchAll(new R('', 'g'));
            const log = [];
            for (let i = 0; i < 4; i++) {
              try { log.push(JSON.stringify(it.next())); } catch (e) { log.push('threw'); }
            }
            log.join(' | ');
        "#},
        js_str!("threw | {\"done\":true} | {\"done\":true} | {\"done\":true}"),
    )]);
}

#[test]
fn regexp_fast_paths_match_spec_and_deopt_on_tampering() {
    run_test_actions([
        // Sorted flags even when constructed unsorted; deopt on instance override or prototype getter patch.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const out = [];
                    out.push(new RegExp('a', 'ig').flags);
                    const r = /a/gi;
                    out.push(r.flags);
                    Object.defineProperty(r, 'global', { value: false });
                    out.push(r.flags);
                    const r2 = /a/g;
                    const orig = Object.getOwnPropertyDescriptor(RegExp.prototype, 'global');
                    Object.defineProperty(RegExp.prototype, 'global', { get() { return false; }, configurable: true });
                    out.push(r2.flags);
                    Object.defineProperty(RegExp.prototype, 'global', orig);
                    out.push(r2.flags);
                    return out.join('|');
                })()
            "#},
            js_str!("gi|gi|i||g"),
        ),
        // test() with g / y / gy / short & long Latin-1 / UTF-16 / lastIndex valueOf side-effect / exec override.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const log = [];
                    const ry = /ab/y;
                    ry.lastIndex = 2;
                    log.push(ry.test('xxab'), ry.lastIndex, ry.test('xxab'), ry.lastIndex);
                    const longStr = 'x'.repeat(200) + 'needle';
                    log.push(/needle/.test(longStr), /absent/.test(longStr));
                    log.push(/😀/u.test('a😀b'));
                    let touched = 0;
                    const rSide = /a/;
                    rSide.lastIndex = { valueOf() { touched++; return 0; } };
                    log.push(rSide.test('a'), touched);
                    const origExec = RegExp.prototype.exec;
                    RegExp.prototype.exec = function() { return ['custom']; };
                    log.push(/never/.test('zzz'));
                    RegExp.prototype.exec = origExec;
                    return log.join(',');
                })()
            "#},
            js_str!("true,4,false,0,true,false,true,true,1,true"),
        ),
        // match() with g / empty match / unicode surrogate advance / exec override.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const a = 'a😀b'.match(/(?:)/gu).length;
                    const b = 'ab'.match(/a*/g).join('|');
                    const c = 'xyz'.match(/a/g);
                    const origExec = RegExp.prototype.exec;
                    let calls = 0;
                    RegExp.prototype.exec = function(s) { calls++; return calls === 1 ? ['hit'] : null; };
                    const d = 'xyz'.match(/a/g).join(',');
                    RegExp.prototype.exec = origExec;
                    return `${a};${b};${c};${d}`;
                })()
            "#},
            js_str!("4;a||;null;hit"),
        ),
        // replace() literal, no-match, sticky, `$` substitutions, named groups, functional replace, and ToString side-effect.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const out = [];
                    out.push('hello world'.replace(/z+/g, 'X'));
                    out.push('ab'.replace(/a*/gy, 'X'));
                    const sy = /b/y;
                    sy.lastIndex = 1;
                    out.push('abc'.replace(sy, 'B') + ':' + sy.lastIndex);
                    out.push('abc'.replace(sy, 'B') + ':' + sy.lastIndex);
                    out.push('a1b2'.replace(/(?<k>[a-z])(\d)/g, '$<k>[$2]=$&'));
                    const rf = /a/g;
                    rf.lastIndex = 99;
                    let seenLastIndex = -1;
                    out.push('bab'.replace(rf, (m, off) => { seenLastIndex = rf.lastIndex; return m.toUpperCase() + off; }));
                    out.push(String(seenLastIndex));
                    // Side effect in ToString(replaceValue) overrides exec before matching begins.
                    const origExec = RegExp.prototype.exec;
                    let customRan = false;
                    const badRepl = { toString() { RegExp.prototype.exec = function() { customRan = true; return null; }; return 'Z'; } };
                    out.push('aaa'.replace(/a/g, badRepl) + ':' + customRan);
                    RegExp.prototype.exec = origExec;
                    return out.join('|');
                })()
            "#},
            js_str!("hello world|XXbX|aBc:2|abc:0|a[1]=a1b[2]=b2|bA1b|0|aaa:true"),
        ),
        // Streaming functional replace fast path: 0 captures, repeated captures reuse, named groups,
        // lastIndex mutation inside callback, and callback throw propagation.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const out = [];
                    const re0 = /[A-Z]/g;
                    let argLens = [];
                    out.push('fooBarBaz'.replace(re0, function(m, off, s) {
                        argLens.push(arguments.length + ':' + off + ':' + (s === 'fooBarBaz'));
                        re0.lastIndex = 999;
                        return '-' + m.toLowerCase();
                    }));
                    out.push(argLens.join(','));
                    // Optional capture group reused across matches must not leak prior values.
                    out.push('a1b'.replace(/([a-z])(\d)?/g, (m, c1, c2, off) => `${c1}:${c2 === undefined ? '_' : c2}@${off};`));
                    // Named groups with multiple matches.
                    out.push('x1y2'.replace(/(?<ch>[a-z])(?<n>\d)/g, (m, c1, c2, off, s, g) => `${g.ch}=${g.n}`));
                    // `$` template with repeated captures and missing optional capture.
                    out.push('a1b'.replace(/([a-z])(\d)?/g, '[$1|$2]'));
                    // Exception thrown mid-replacement propagates cleanly.
                    let threw = '';
                    try {
                        'AB'.replace(/[A-Z]/g, (m) => { if (m === 'B') throw new Error('stop'); return m.toLowerCase(); });
                    } catch (e) {
                        threw = e.message;
                    }
                    out.push(threw);
                    return out.join('|');
                })()
            "#},
            js_str!("foo-bar-baz|3:3:true,3:6:true|a:1@0;b:_@2;|x=1y=2|[a|1][b|]|stop"),
        ),
    ]);
}

#[test]
fn dual_backend_routing_and_lazy_r2_jit() {
    use boa_parser::lexer::regex::RegExpFlags;

    use super::matcher::CompiledMatcher;

    let fast_jit_cases: &[(&str, RegExpFlags)] = &[
        (
            r#"//[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|===|!==|=>|&&|\|\||[+\-*/%<>=!?:;,.(){}\[\]]"#,
            RegExpFlags::STICKY,
        ),
        (r"(\w+)@(\w+)\.com", RegExpFlags::GLOBAL),
        (r"\d{4}-\d\d-\d+", RegExpFlags::GLOBAL),
        (
            r"https?://[\w.-]+(?:/[^\s]*)?",
            RegExpFlags::GLOBAL | RegExpFlags::IGNORE_CASE,
        ),
        (r"[\u4e00-\u9fff]+", RegExpFlags::GLOBAL),
        (r"^foo$", RegExpFlags::MULTILINE),
        (r"a.b", RegExpFlags::DOT_ALL | RegExpFlags::HAS_INDICES),
    ];

    for &(pat, flags) in fast_jit_cases {
        let matcher = CompiledMatcher::compile(&js_string!(pat), flags).unwrap();
        assert!(matcher.is_fast(), "expected Fast backend for /{pat}/");
        assert!(matcher.can_jit(), "expected can_jit() == true for /{pat}/");
        assert!(!matcher.has_jit(), "JIT must stay lazy before 2nd hit");

        let subject = js_string!("foo bar@example.com 2024-01-19 https://a.b/c 你好 a\nb");
        let sticky = flags.contains(RegExpFlags::STICKY);
        drop(matcher.find_next(&subject, 0, sticky, false, false));
        assert!(!matcher.has_jit(), "JIT must not trigger on 1st hit");

        drop(matcher.find_next(&subject, 0, sticky, false, false));
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert!(
            matcher.has_jit(),
            "expected lazy R2 JIT on 2nd hit for /{pat}/"
        );
    }

    let regress_cases: &[(&str, RegExpFlags)] = &[
        (r"[a-z]", RegExpFlags::UNICODE),
        (r"[a-z]", RegExpFlags::UNICODE_SETS),
        (r"(?<name>\w+)", RegExpFlags::empty()),
        (r"(?<=foo)bar", RegExpFlags::empty()),
        (r"(\w+)-\1", RegExpFlags::empty()),
        (r"[\1]", RegExpFlags::empty()),
        (r"\u{41}", RegExpFlags::empty()),
        (r"[é]", RegExpFlags::IGNORE_CASE),
        (r"[\u00E0-\u02FF]", RegExpFlags::IGNORE_CASE),
        (r"[\d-a]", RegExpFlags::empty()),
        (r"\p{Letter}", RegExpFlags::UNICODE),
        (r"\k<x>", RegExpFlags::empty()),
    ];

    for &(pat, flags) in regress_cases {
        let matcher = CompiledMatcher::compile(&js_string!(pat), flags).unwrap();
        assert!(
            !matcher.is_fast(),
            "expected Regress fallback for /{pat}/ ({flags:?})"
        );
    }
}

#[test]
fn fast_backend_ecmascript_edge_cases() {
    run_test_actions([
        // `^` anchor with non-zero start must match index 0 or line start, never `start`.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const r = /^a/g;
                    r.lastIndex = 1;
                    const first = r.exec('ba');
                    const rm = /^a/my;
                    rm.lastIndex = 2;
                    const second = rm.exec('x\na');
                    return `${first}:${second ? second.index : 'null'}`;
                })()
            "#},
            js_str!("null:2"),
        ),
        // Non-Unicode `i` over ASCII must NOT match Kelvin sign (U+212A) or long s (U+017F);
        // Unicode `iu`, octal escapes, and non-ASCII case ranges fall back to `regress`.
        TestAction::assert_eq(
            indoc! {r#"
                [
                    /k/i.test('\u212A'),
                    /s/i.test('\u017F'),
                    /k/iu.test('\u212A'),
                    /s/iu.test('\u017F'),
                    /[\1]/.test('\x01'),
                    /[\1]/.test('1'),
                    /[\u00E0-\u02FF]/i.test('\u00C0'),
                ].join(',')
            "#},
            js_str!("false,false,true,true,true,false,true"),
        ),
        // Sticky boundary at and past input.len() plus repeated JIT calls.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const r = /[a-z]+/y;
                    const s = 'ab cd';
                    const out = [];
                    for (const idx of [0, 2, 3, 5, 99]) {
                        r.lastIndex = idx;
                        const m = r.exec(s);
                        out.push(`${m ? m[0] : 'null'}@${r.lastIndex}`);
                    }
                    return out.join('|');
                })()
            "#},
            js_str!("ab@2|null@0|cd@5|null@0|null@0"),
        ),
    ]);
}

#[test]
fn search_split_match_all_fast_paths_and_protector_deopt() {
    run_test_actions([
        // @@search: preserves lastIndex (including non-integer / throwing valueOf), respects sticky,
        // rejects non-writable non-zero lastIndex, and deopts on RegExp.prototype.exec override.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const out = [];
                    const r = /foo/g;
                    r.lastIndex = 99;
                    out.push('xxfoo'.search(r), r.lastIndex);
                    const badIdx = { valueOf() { throw new Error('must not coerce'); } };
                    r.lastIndex = badIdx;
                    out.push('xxfoo'.search(r), r.lastIndex === badIdx);
                    out.push('ab'.search(/b/y), 'ba'.search(/b/y));
                    const nw = /a/;
                    Object.defineProperty(nw, 'lastIndex', { value: 5, writable: false });
                    let threw = false;
                    try { 'a'.search(nw); } catch (e) { threw = e instanceof TypeError; }
                    out.push(threw);
                    const origExec = RegExp.prototype.exec;
                    RegExp.prototype.exec = function() { return { index: 42 }; };
                    out.push('abc'.search(/z/));
                    RegExp.prototype.exec = origExec;
                    return out.join('|');
                })()
            "#},
            js_str!("2|99|2|true|-1|0|true|42"),
        ),
        // @@split: empty subject, empty matches, end anchor, sticky flag, limit=0, captures,
        // Symbol.species override, exec override, and limit.valueOf() mutating RegExp.prototype.exec.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const out = [];
                    out.push(JSON.stringify(''.split(/a/)));
                    out.push(JSON.stringify(''.split(/(?:)/)));
                    out.push(JSON.stringify('ab'.split(/(?:)/)));
                    out.push(JSON.stringify('a'.split(/$/)));
                    out.push(JSON.stringify('a,b,c'.split(/,/y)));
                    out.push(JSON.stringify('a,b,c'.split(/,/, 0)));
                    out.push(JSON.stringify('a1b2'.split(/(\d)/, 3)));
                    const origExec = RegExp.prototype.exec;
                    let limitReads = 0;
                    let customCalls = 0;
                    const sneakyLimit = {
                        valueOf() {
                            limitReads++;
                            RegExp.prototype.exec = function() {
                                customCalls++;
                                return null;
                            };
                            return 2;
                        }
                    };
                    out.push(JSON.stringify('a,b'.split(/,/, sneakyLimit)), limitReads, customCalls > 0);
                    RegExp.prototype.exec = origExec;
                    return out.join('|');
                })()
            "#},
            js_str!(r#"[""]|[]|["a","b"]|["a"]|["a","b","c"]|[]|["a","1","b"]|["a,b"]|1|true"#),
        ),
        // @@split deopts when RegExp[Symbol.species] is customized.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const origSpecies = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
                    let speciesHit = 0;
                    Object.defineProperty(RegExp, Symbol.species, {
                        get() {
                            speciesHit++;
                            return RegExp;
                        },
                        configurable: true,
                    });
                    const res = 'a,b'.split(/,/).join('-');
                    Object.defineProperty(RegExp, Symbol.species, origSpecies);
                    return `${res}:${speciesHit}`;
                })()
            "#},
            js_str!("a-b:1"),
        ),
        // @@matchAll + RegExpStringIterator fast path: global, non-global, empty match advance,
        // indices, original lastIndex preservation, Symbol.species deopt, and post-creation exec override.
        TestAction::assert_eq(
            indoc! {r#"
                (() => {
                    const out = [];
                    const re = /(\w+)@(\w+)\.com/dg;
                    re.lastIndex = 0;
                    const found = [...'a@b.com c@d.com'.matchAll(re)];
                    out.push(found.length, found[0][1], found[1][2], found[1].indices[0].join(','), re.lastIndex);
                    const empty = [...'ab'.matchAll(/(?:)/g)].map((m) => m.index);
                    out.push(empty.join(','));
                    const nonGlobal = [.../a/[Symbol.matchAll]('aaa')].map((m) => m.index);
                    out.push(nonGlobal.join(','));
                    // Mutating RegExp.prototype.exec after iterator creation must be observed on next().
                    const it = 'aa'.matchAll(/a/g);
                    const first = it.next().value[0];
                    const origExec = RegExp.prototype.exec;
                    let patched = 0;
                    RegExp.prototype.exec = function(s) {
                        patched++;
                        return origExec.call(this, s);
                    };
                    const second = it.next().value[0];
                    RegExp.prototype.exec = origExec;
                    out.push(first, second, patched);
                    return out.join('|');
                })()
            "#},
            js_str!("2|a|d|8,15|0|0,1,2|0|a|a|1"),
        ),
    ]);
}
