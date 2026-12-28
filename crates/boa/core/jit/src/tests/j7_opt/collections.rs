//! T2 optimizing JIT tests: arrays, callbacks, or-of iterators, Map, and Set fast paths.

use boa_parser::Source;

use boa_core::{Context, vm::TierMode};

#[test]
fn t2_direct_callback_accelerates_array_sort_map_filter_reduce_safely() {
    let script = r#"
        function runPipeline(scale) {
            const arr = [];
            for (let i = 0; i < 200; i++) arr.push(((i * 73 + 19) % 200) - 100);
            arr.sort((a, b) => a - b);
            const mapped = arr.map((x) => x * scale + 1);
            const filtered = mapped.filter((x) => (x & 1) === 0);
            const total = filtered.reduce((acc, x) => acc + x, 0);
            // Mutation/hole edge cases mid-iteration must match spec identically.
            const holey = [1, 2, 3, 4, 5, 6];
            const hMap = holey.map((v, idx, a) => {
                if (idx === 1) delete a[3];
                return v * 10;
            });
            let errTag = "none";
            try {
                [3, 1, 2].sort((a, b) => {
                    if (a === 1 || b === 1) throw new Error("boom");
                    return a - b;
                });
            } catch (e) {
                errTag = e.message;
            }
            return [
                arr[0], arr[199], mapped.length, filtered.length, total,
                hMap.length, 3 in hMap, hMap[4], errTag
            ].join("|");
        }
        [runPipeline(3), runPipeline(5)].join("::")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0
        .eval(Source::from_bytes(script))
        .expect("t0 array direct eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default array direct eval");
    assert_eq!(got_def, expected);

    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    let got_gc = gc_ctx
        .eval(Source::from_bytes(script))
        .expect("gc array direct eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn o7_arrays_strings_rc_stores_push_pop_for_of_and_regex_bool_t2() {
    let script = r#"
        'use strict';

        // 1. StoreNewArray, StoreArrayLiteral, PushValueToArray, Array.prototype.{push,pop},
        //    StoreLiteral, String+Int32 Add, and RC object literal / fixed slot stores in T2.
        function buildAndDrain(n) {
            const stack = [];
            const cow = [1, 2, 3, 4];
            cow[0] = n;
            const dyn = [n, n + 1, "lit_" + n];
            let total = cow[0] + cow[3] + dyn.length;
            for (let i = 0; i < n; i++) {
                const item = { id: i, tag: "k" + i, rev: i + "_v", extra: "x" + "y" };
                item.tag = "m" + i;
                stack.push(item);
            }
            while (stack.length > 0) {
                const popped = stack.pop();
                total += popped.id + popped.tag.length + popped.rev.length + popped.extra.length;
            }
            const emptyPop = stack.pop();
            return total + (emptyPop === undefined ? 1 : 0);
        }

        // 2. Holey `new Array(N)` write + growth + COW + widening + out-of-bounds + custom proto setter.
        function fillHoley(n) {
            const a = new Array(n);
            for (let i = 0; i < n; i++) {
                a[i] = i * 2 + 1;
            }
            let sum = 0;
            for (let i = 0; i < a.length; i++) sum += a[i];
            a[n] = "tail";
            return sum + a.length + a[n].length;
        }
        function testCustomProtoSetter() {
            let hits = 0;
            const proto = { set 0(v) { hits += v; } };
            const a = new Array(3);
            Object.setPrototypeOf(a, proto);
            function setAt0(arr, v) { arr[0] = v; }
            const warm = [1, 2, 3];
            for (let i = 0; i < 40; i++) setAt0(warm, i);
            setAt0(a, 7);
            return hits + ":" + warm[0];
        }
        function testReadonlyLengthPushPop() {
            function doPush(a, v) { return a.push(v); }
            function doPop(a) { return a.pop(); }
            const w = [1, 2];
            for (let i = 0; i < 40; i++) {
                doPush(w, i);
                doPop(w);
            }
            const ro = [10, 20];
            Object.defineProperty(ro, "length", { writable: false });
            let errPush = 0, errPop = 0;
            try { doPush(ro, 30); } catch (e) { errPush = 1; }
            try { doPop(ro); } catch (e) { errPop = 1; }
            return errPush + ":" + errPop + ":" + ro.length;
        }

        // 3. Dead match-array elimination for `RegExp.prototype.exec` (`tokenize` pattern) vs live match.
        const TOK_RE = /[A-Za-z]+|\d+|\s+|[^\w\s]/y;
        function countTokens(text) {
            let count = 0;
            let pos = 0;
            while (pos < text.length) {
                TOK_RE.lastIndex = pos;
                const m = TOK_RE.exec(text);
                if (m === null) {
                    pos++;
                    continue;
                }
                pos = TOK_RE.lastIndex;
                count++;
            }
            return count;
        }
        function firstToken(text) {
            TOK_RE.lastIndex = 0;
            const m = TOK_RE.exec(text);
            return m === null ? "" : m[0];
        }

        // 4. OrderedMap / OrderedSet fast hasher + lazy lock + single-probe remove + iteration.
        function exerciseMapSet() {
            const m = new Map();
            const s = new Set();
            for (let i = 0; i < 120; i++) {
                m.set("k" + i, i * 3);
                s.add("k" + i);
            }
            for (let i = 0; i < 120; i += 2) {
                m.delete("k" + i);
                s.delete("k" + i);
            }
            let sum = 0;
            let seen = 0;
            for (const [k, v] of m) {
                if (seen === 5) m.delete("k13");
                if (s.has(k)) sum += v;
                seen++;
            }
            const emptyMap = new Map();
            emptyMap.set("a", 1);
            emptyMap.clear();
            return sum + ":" + m.size + ":" + s.size + ":" + emptyMap.size;
        }

        // 5. Allocation-free `for..of` on plain arrays (empty, dense, sparse, shrink, spread, custom return).
        function exerciseForOf() {
            let acc = 0;
            const empty = [];
            for (let r = 0; r < 50; r++) {
                for (const x of empty) acc += x;
            }
            const dense = [10, 20, 30, 40];
            for (const x of dense) acc += x;
            const sparse = new Array(3);
            sparse[1] = 5;
            for (const x of sparse) acc += (x === undefined ? 1 : x);
            const shrink = [1, 2, 3, 4];
            for (const x of shrink) {
                acc += x;
                if (x === 2) shrink.length = 2;
            }
            const spread = [...dense];
            acc += spread.length;
            let retCalled = 0;
            const proto = Object.getPrototypeOf([][Symbol.iterator]());
            for (const x of [1, 2, 3]) {
                if (x === 1) {
                    proto.return = function() { retCalled++; return { done: true }; };
                    break;
                }
            }
            delete proto.return;
            return acc + ":" + retCalled;
        }

        let r1 = 0;
        for (let r = 0; r < 40; r++) r1 += buildAndDrain(45);
        let r2 = 0;
        for (let r = 0; r < 40; r++) r2 += fillHoley(80);
        const r3 = testCustomProtoSetter();
        const r4 = testReadonlyLengthPushPop();
        const sample = "let x = 123 + foo(bar, 456); ".repeat(40);
        let r5 = 0;
        for (let r = 0; r < 40; r++) r5 += countTokens(sample);
        const r5Live = firstToken("hello world");
        const r6 = exerciseMapSet();
        const r7 = exerciseForOf();

        globalThis.__o7_buildAndDrain = buildAndDrain;
        globalThis.__o7_fillHoley = fillHoley;
        globalThis.__o7_countTokens = countTokens;

        r1 + "|" + r2 + "|" + r3 + "|" + r4 + "|" + r5 + "|" + r5Live + "|" + r6 + "|" + r7;
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o7 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o7 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    if def.jit_options().deopt_stress == boa_core::vm::DeoptStress::Off {
        for name in ["__o7_buildAndDrain", "__o7_fillHoley", "__o7_countTokens"] {
            let f = def
                .global_object()
                .get(boa_core::JsString::from(name), &mut def)
                .expect(name);
            let fobj = f.as_object().expect("fn obj");
            let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
                .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
                .expect("fn fb");
            let has_t2 = boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some()
                || boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some();
            let diag = boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
                .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(fb)));
            assert!(
                has_t2,
                "{name} must compile to T2 (inv={}, ticks={}, flags={:#x}, diag={diag:?})",
                boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
                boa_core::vm::feedback::FeedbackVector::profiler_ticks(fb),
                boa_core::vm::feedback::FeedbackVector::flags(fb),
            );
        }
    }

    // T2Eager + Moving-GC strict verification.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o7 eval");
    assert_eq!(got_eager, expected);

    // DeoptStress::First mode.
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o7 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o14_for_of_array_map_set_thin_helpers_and_moving_gc() {
    let script = r##"
        // 1. vdomDiff-shaped function: two sequential `for (const child of arr)` loops,
        // `new Map()`, `Map.set/get/has/delete`, string `!==`/`===`, and recursive self-call.
        function mkTree(round) {
            const root = { tag: "div", key: "root", text: "", children: [] };
            for (let s = 0; s < 5; s++) {
                const sec = { tag: "section", key: "s" + s, text: "", children: [] };
                for (let i = 0; i < 12; i++) {
                    const idx = s * 12 + i;
                    const chg = idx % 5 === 0 ? round : 0;
                    sec.children.push({
                        tag: "span",
                        key: "s" + s + "-" + i,
                        text: "item " + idx + "-" + chg,
                        children: [],
                    });
                }
                root.children.push(sec);
            }
            return root;
        }
        function diff(oldNode, newNode, path, patches) {
            if (oldNode.tag !== newNode.tag || oldNode.key !== newNode.key) {
                patches.push({ op: "replace", path });
                return;
            }
            if (oldNode.text !== newNode.text) {
                patches.push({ op: "text", path, value: newNode.text });
            }
            const oldByKey = new Map();
            for (const child of oldNode.children) {
                oldByKey.set(child.key, child);
            }
            for (const child of newNode.children) {
                const old = oldByKey.get(child.key);
                if (old === undefined) {
                    patches.push({ op: "insert", path: path + "/" + child.key });
                } else {
                    diff(old, child, path + "/" + child.key, patches);
                }
            }
        }
        let prev = mkTree(0);
        let totalPatches = 0;
        for (let r = 1; r <= 4; r++) {
            const next = mkTree(r);
            const ps = [];
            diff(prev, next, "", ps);
            totalPatches += ps.length;
            prev = next;
        }

        // 2. Nested `for-of`, dynamic push during iteration, holey array deopt fallback,
        // and non-array iterable fallback (Set).
        function sumNested(matrix) {
            let acc = 0;
            for (const row of matrix) {
                for (const v of row) {
                    acc += v === undefined ? 7 : v;
                }
            }
            return acc;
        }
        let nestedSum = 0;
        const mat = [[1, 2, 3], [4, 5], [], [6]];
        for (let i = 0; i < 30; i++) nestedSum += sumNested(mat);
        nestedSum += sumNested([[1, , 3], new Set([10, 20])]);

        function mutateDuringForOf() {
            const a = [1, 2];
            let s = 0;
            for (const x of a) {
                s += x;
                if (a.length < 4) a.push(x * 10);
            }
            return s;
        }
        let mutSum = 0;
        for (let i = 0; i < 25; i++) mutSum += mutateDuringForOf();

        // 3. `OrderedMap` / `OrderedSet` HashTable single-probe delete, `-0` == `+0`,
        // `StringCell` <-> static string lookup, and locked clear/delete during iteration.
        function mapSetStress(n) {
            const m = new Map();
            const s = new Set();
            m.set(-0, 99);
            s.add(-0);
            for (let i = 0; i < n; i++) {
                const k = "k" + i;
                m.set(k, i);
                s.add(k);
                s.add(i);
            }
            let delCount = 0;
            for (let i = 0; i < n; i += 2) {
                if (m.delete("k" + i)) delCount++;
                if (s.delete("k" + i)) delCount++;
                if (s.delete(i)) delCount++;
            }
            let sum = m.get(+0) + (m.has("k1") ? 1 : 0) + (m.has("k0") ? 100 : 0) + (s.has(+0) ? 5 : 0);
            for (const [k, v] of m) {
                if (k === "k3") m.delete("k5");
                sum += v;
            }
            return sum + delCount + m.size + s.size;
        }
        let msRes = 0;
        for (let r = 0; r < 15; r++) msRes += mapSetStress(120);

        // 4. `JSON.parse` nursery `StringCell` fast path + static-string zero-finalizer objects/arrays
        // under repeated Moving-GC (both object properties and array elements, plus reviver path).
        const jsonSrc = JSON.stringify(
            Array.from({ length: 120 }, (_, i) => ({
                id: i,
                name: "item_" + i,
                empty: "",
                ch: "a",
                tags: ["a", "tag_" + i, "b"],
                nested: { x: i * 2, y: "yy_" + i },
            }))
        );
        let jsonAcc = 0;
        for (let r = 0; r < 6; r++) {
            const parsed = JSON.parse(jsonSrc);
            for (let i = 0; i < parsed.length; i++) {
                const it = parsed[i];
                if (it.name === "item_" + i && it.tags[1] === "tag_" + i && it.nested.y === "yy_" + i) {
                    jsonAcc += it.id + it.tags.length;
                }
            }
            if (r === 5) {
                jsonAcc += JSON.stringify(parsed) === jsonSrc ? 1000 : -999999;
            }
        }
        const revived = JSON.parse('{"a":"hello","b":["x","world"]}', (k, v) =>
            k === "a" ? v + "!" : v
        );
        jsonAcc += revived.a === "hello!" && revived.b[1] === "world" ? 77 : -999999;

        globalThis.__o14_diff = diff;
        [totalPatches, nestedSum, mutSum, msRes, jsonAcc].join("|");
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o14 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o14 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Hard check: `diff` (containing two `for-of` loops with exception handlers) compiled to T2!
    let fval = def
        .global_object()
        .get(boa_core::js_string!("__o14_diff"), &mut def)
        .expect("global __o14_diff");
    let fobj = fval.as_object().expect("__o14_diff obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("__o14_diff fb");
    let opt_cell =
        boa_core::vm::feedback::FeedbackVector::optimized_code(fb).unwrap_or_else(|| {
            let func = fobj
                .downcast_ref::<boa_core::builtins::function::OrdinaryFunction>()
                .expect("ordinary fn");
            let cb = func.codeblock();
            let diag = crate::opt::diagnose_code_block(&mut def, cb, Some(fb));
            let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
            panic!("__o14_diff must install T2 OptCode (flags={flags:#x}, diag={diag:?})");
        });
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
    let has_for_of = unsafe { crate::opt::code::OptCode::from_cell(opt_cell).has_for_of_handlers };
    assert!(has_for_of, "__o14_diff must report has_for_of_handlers");

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o14 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o14 eval");
    assert_eq!(got_stress, expected);

    // 4. Spec edge case: mutating `%ArrayIteratorPrototype%.return` before throwing inside T2 `for-of`.
    let throw_script = r#"
        let closed = 0;
        function run(arr, mutate) {
            let s = 0;
            for (const x of arr) {
                s += x;
                if (mutate && x === 2) {
                    Object.getPrototypeOf([][Symbol.iterator]()).return = function () {
                        closed++;
                        return { done: true };
                    };
                    throw new Error("stop");
                }
            }
            return s;
        }
        let warm = 0;
        for (let i = 0; i < 30; i++) warm += run([1, 2, 3], false);
        let caught = "";
        try {
            run([1, 2, 3], true);
        } catch (e) {
            caught = e.message;
        }
        warm + ":" + caught + ":" + closed;
    "#;
    let mut t0_ctx = Context::default();
    t0_ctx.jit_options_mut().apply_tier(TierMode::T0);
    let t0_throw = t0_ctx
        .eval(Source::from_bytes(throw_script))
        .expect("t0 throw");
    let mut t2_ctx = Context::default();
    t2_ctx.jit_options_mut().apply_tier(TierMode::Default);
    t2_ctx.jit_options_mut().threshold = 10;
    let t2_throw = t2_ctx
        .eval(Source::from_bytes(throw_script))
        .expect("t2 throw");
    assert_eq!(t2_throw, t0_throw);
}

#[test]
fn o17_fast_self_lazy_map_and_generic_for_of_match_all() {
    let script = r#"
        // 1. Pure Int32 self-recursion (global + closure-scoped + float/overflow deopt).
        function __o17_fib(n) {
            if (n < 2) return n;
            return __o17_fib(n - 1) + __o17_fib(n - 2);
        }
        function __o17_closure_fib_driver(k) {
            function fib(n) {
                if (n < 2) return n;
                return fib(n - 1) + fib(n - 2);
            }
            let s = 0;
            for (let i = 0; i < 40; i++) s = fib(k);
            return s + fib(1.5);
        }
        (function () {
            'use strict';
            function __o17_cjs_fib(n) {
                return n < 2 ? n : __o17_cjs_fib(n - 1) + __o17_cjs_fib(n - 2);
            }
            for (let i = 0; i < 40; i++) __o17_cjs_fib(16);
            globalThis.__o17_cjs_fib = __o17_cjs_fib;
        })();

        // 2. Lazy MapObjectCell + T2 inline TLAB `new Map()` (empty & populated + GC survival).
        function __o17_lazy_maps(n) {
            let acc = 0;
            const keep = [];
            for (let i = 0; i < n; i++) {
                const m = new Map();
                if (m.has("k") || m.get("k") !== undefined || m.delete("k") || m.size !== 0) {
                    return -1;
                }
                if ((i & 7) === 0) {
                    const obj = { v: i };
                    m.set("k", obj);
                    m.set(i, i * 3);
                    keep.push(m);
                }
            }
            for (let i = 0; i < keep.length; i++) {
                const m = keep[i];
                const idx = i * 8;
                acc += m.get("k").v + m.get(idx);
                if (!m.has("k") || m.size !== 2) return -2;
                if (!m.delete(idx) || m.delete(idx)) return -3;
                acc += m.size;
            }
            return acc;
        }

        function __o17_new_map_hot(n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                const m = new Map();
                if (!m.has("a") && m.get("a") === undefined && !m.delete("a")) {
                    acc += 1;
                }
                if ((i & 3) === 0) {
                    m.set("a", i);
                    acc += m.get("a");
                    if (m.delete("a")) acc += 2;
                }
            }
            return acc;
        }

        // 3. Generic synchronous `for-of` in T2: matchAll + custom iterable + throw IteratorClose
        //    + nested array/matchAll mixed iteration.
        function __o17_match_all(text, re) {
            let count = 0;
            for (const m of text.matchAll(re)) {
                count += m[1].length + m[2].length;
            }
            return count;
        }
        function __o17_mixed_nested(arr, text, re) {
            let total = 0;
            for (const w of arr) {
                for (const m of text.matchAll(re)) {
                    total += w + m[1].length;
                }
            }
            return total;
        }
        function __o17_custom_close(iterable, shouldThrow) {
            let sum = 0;
            for (const x of iterable) {
                sum += x;
                if (shouldThrow && x === 2) {
                    throw new Error("boom");
                }
            }
            return sum;
        }

        let fib_res = 0;
        for (let i = 0; i < 40; i++) fib_res = __o17_fib(18);
        const cfib_res = __o17_closure_fib_driver(16);
        const map_res = __o17_lazy_maps(160);
        let map_hot = 0;
        for (let i = 0; i < 30; i++) map_hot = __o17_new_map_hot(32);

        let text = "";
        for (let i = 0; i < 12; i++) {
            text += "foo" + i + " user" + i + "@example.com baz 2024-01-" + ((i % 28) + 1) + "\n";
        }
        const emailRe = /(\w+)@(\w+)\.com/g;
        const dateRe = /(\d{4})-(\d\d)-(\d+)/g;
        let ma_sum = 0;
        for (let i = 0; i < 30; i++) {
            ma_sum = __o17_match_all(text, emailRe) + __o17_match_all(text, dateRe);
        }
        let nest_sum = 0;
        for (let i = 0; i < 30; i++) {
            nest_sum = __o17_mixed_nested([1, 2, 3], text, emailRe);
        }

        let closedCount = 0;
        const makeCustom = () => ({
            [Symbol.iterator]() {
                let cur = 0;
                return {
                    next() {
                        cur++;
                        if (cur <= 4) return { value: cur, done: false };
                        return { value: undefined, done: true };
                    },
                    return() {
                        closedCount++;
                        return { value: undefined, done: true };
                    },
                };
            },
        });
        let customOk = 0;
        for (let i = 0; i < 40; i++) customOk = __o17_custom_close(makeCustom(), false);
        let caught = 0;
        for (let i = 0; i < 5; i++) {
            try {
                __o17_custom_close(makeCustom(), true);
            } catch (e) {
                if (e.message === "boom") caught++;
            }
        }
        `${fib_res}|${cfib_res}|${map_res}|${map_hot}|${ma_sum}|${nest_sum}|${customOk}|${caught}|${closedCount}`;
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o17 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o17 eval");
    assert_eq!(got_def, expected);

    // Verify MIR: `__o17_lazy_maps` lowers `new Map()` to inline `Op::Allocate(_, 5)` (0 `NewMap` calls)
    // and `__o17_match_all` compiles cleanly in T2 with `GetSyncIter` + `IterStep`.
    let inspect = |ctx: &mut Context, name: &str| -> boa_mir::Func {
        let fobj = ctx
            .global_object()
            .get(boa_core::JsString::from(name), ctx)
            .expect("get fn")
            .as_object()
            .expect("fn object");
        let (cb, _, _) = boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .expect("inline info");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
        crate::opt::debug_optimized_mir_with_self(ctx, &cb, fb, Some(fobj.cell_ptr()))
            .expect("debug_optimized_mir_with_self must succeed")
    };

    let fib_mir = inspect(&mut def, "__o17_fib");
    assert!(
        boa_mir::lower::is_fast_self_eligible(&fib_mir),
        "__o17_fib must be eligible for fast_self:\n{fib_mir}"
    );
    let cjs_fib_mir = inspect(&mut def, "__o17_cjs_fib");
    assert!(
        boa_mir::lower::is_fast_self_eligible(&cjs_fib_mir),
        "__o17_cjs_fib must be eligible for fast_self:\n{cjs_fib_mir}"
    );

    let map_mir = inspect(&mut def, "__o17_new_map_hot");
    let new_map_calls = map_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                map_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::NewMap, _)
            )
        })
        .count();
    let inline_map_allocs = map_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| matches!(map_mir.insts[iid].op, boa_mir::Op::Allocate(_, 5)))
        .count();
    assert_eq!(
        new_map_calls, 0,
        "__o17_new_map_hot must inline `new Map()` via TLAB Op::Allocate"
    );
    assert!(
        inline_map_allocs >= 1,
        "__o17_new_map_hot must emit Op::Allocate(_, 5) for `new Map()`"
    );

    let ma_mir = inspect(&mut def, "__o17_match_all");
    let has_iter_step = ma_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .any(|&iid| {
            matches!(
                ma_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::IterStep, _)
            )
        });
    assert!(
        has_iter_step,
        "__o17_match_all must compile generic for-of with RuntimeFn::IterStep"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o17 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o17 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o30_t2_nested_for_of_break_does_not_corrupt_iterators() {
    let script = r#"
        const map = { 1: "tok-a", 2: "tok-b", 3: "tok-c" };
        const style = (e) => {
            let t = null;
            for (let n of e) {
                for (let x of n.set) {
                    let c = map[x.id];
                    if (c) {
                        t = t ? t + " " + c : c;
                        break;
                    }
                }
            }
            return t;
        };
        const miss = [{ set: [{ id: 9 }, { id: 8 }] }, { set: [{ id: 7 }] }];
        const hit = [{ set: [{ id: 9 }, { id: 1 }, { id: 2 }] }, { set: [{ id: 3 }, { id: 1 }] }];
        let out = "";
        for (let i = 0; i < 80; i++) {
            out = String(style(miss));
        }
        out += "|" + String(style(hit)) + "|" + String(style(hit));
        out
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o30");

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager.eval(Source::from_bytes(script)).expect("eager o30");
    assert_eq!(got_eager, expected);

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o30");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);
}

#[test]
fn o31_map_for_of_entry_both_live_and_deopt_fallback() {
    let script = r#"
        function diffMaps(prev, next, extra) {
            let sum = 0;
            let keys = 0;
            for (const [k, item] of prev) {
                const cur = next.get(k);
                if (cur === undefined) {
                    sum -= item.v;
                } else if (cur.v !== item.v) {
                    sum += cur.v - item.v;
                }
                keys += typeof k === 'string' ? k.length : (typeof k === 'symbol' ? 3 : 1);
            }
            // Nested [k, v] map loops exercise non-reentrant scratch slot handoff + GC pressure.
            for (const [k1, v1] of extra) {
                for (const [k2, v2] of extra) {
                    sum += (k1.length + k2.length) * (v1 + v2);
                }
            }
            return sum + keys;
        }

        function sumEntries(src) {
            let acc = 0;
            for (const [k, v] of src) {
                acc += (typeof k === 'string' ? k.length : k) * 10 + v;
            }
            return acc;
        }

        const sym = Symbol('s');
        const prev = new Map();
        const next = new Map();
        for (let i = 0; i < 60; i++) {
            const k = i === 5 ? sym : ('key_' + i + '_long_string_to_hit_rc_pin');
            prev.set(k, { v: i, pad: 'p' + i });
            if (i % 3 !== 0) {
                next.set(k, { v: i % 2 === 0 ? i + 7 : i, pad: 'q' + i });
            }
        }
        const extra = new Map([['aa', 2], ['bbb', 5], ['c', 1]]);

        let out = 0;
        for (let r = 0; r < 6; r++) {
            out += diffMaps(prev, next, extra);
        }

        // Warm on Map, then pass an Array of pairs + custom iterable to trigger entry-step deopt.
        const m = new Map([['a', 1], ['bb', 2], ['ccc', 3]]);
        for (let i = 0; i < 12; i++) {
            out += sumEntries(m);
        }
        out += sumEntries([[1, 4], [2, 5], ['dd', 6]]);
        const custom = {
            [Symbol.iterator]() {
                let i = 0;
                const rows = [['x', 9], ['yy', 8]];
                return {
                    next() {
                        return i < rows.length ? { value: rows[i++], done: false } : { value: undefined, done: true };
                    }
                };
            }
        };
        out += sumEntries(custom);
        out
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o31 map");

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager o31 map");
    assert_eq!(got_eager, expected);

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o31 map");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);
}

#[test]
fn map_entry_pair_survives_delete_and_moving_gc() {
    use boa_core::{NativeFunction, js_string};

    let script = r#"
        function visit(src) {
            let sum = 0;
            for (const [key, value] of src) {
                src.delete(key);
                moveHeap();
                sum += key.length + value.length;
            }
            return sum;
        }
        let result = 0;
        for (let i = 0; i < 8; ++i) {
            const entries = new Map();
            entries.set('K'.repeat(512) + i, 'V'.repeat(512) + i);
            entries.set('obj' + i, { length: i });
            result += visit(entries);
            if (entries.size !== 0) throw new Error('entry skipped');
        }
        result
    "#;
    for tier in [TierMode::T0, TierMode::T2Eager] {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        ctx.heap_mut().set_move_all(true);
        ctx.heap_mut().set_verify_on_gc(true);
        ctx.register_global_callable(
            js_string!("moveHeap"),
            0,
            NativeFunction::from_fn_ptr(|_, _, ctx| {
                ctx.collect_heap();
                Ok(boa_core::JsValue::undefined())
            }),
        )
        .expect("register moving GC callback");
        let result = ctx.eval(Source::from_bytes(script)).expect("Map iteration");
        assert_eq!(result.as_number(), Some(8268.0));
        if tier == TierMode::T2Eager {
            assert!(ctx.jit_stats().t2_entries > 0);
        }
    }
}

#[test]
fn o31_typeof_fusion_and_array_is_array_fast_paths() {
    let script = r#"
        function classify(x) {
            let mask = 0;
            if (typeof x === 'number') mask |= 1;
            if ('string' === typeof x) mask |= 2;
            if (typeof x === 'boolean') mask |= 4;
            if (typeof x === 'undefined') mask |= 8;
            if (typeof x === 'symbol') mask |= 16;
            if (typeof x === 'bigint') mask |= 32;
            if (typeof x === 'object') mask |= 64;
            if (typeof x === 'function') mask |= 128;
            if (typeof x !== 'string') mask |= 256;
            if (typeof x == 'object') mask |= 512;
            if (typeof x != 'number') mask |= 1024;
            if (typeof x === 'not_a_type') mask |= 2048;
            switch (typeof x) {
                case 'number': mask |= 4096; break;
                case 'object': mask |= 8192; break;
                case 'function': mask |= 16384; break;
                default: mask |= 32768; break;
            }
            return mask;
        }

        function checkArr(x) {
            const a = Array.isArray(x) ? 1 : 0;
            const b = Array.isArray() ? 2 : 0;
            const c = Array.isArray(x, 123) ? 4 : 0;
            return a | b | c;
        }

        function plainFn() {}
        const boundFn = plainFn.bind(null);
        const proxyArr = new Proxy([1, 2], {});
        const proxyObj = new Proxy({ a: 1 }, {});
        const proxyFn = new Proxy(plainFn, {});
        const samples = [
            0, 42, 3.5, NaN,
            '', 'abc', 'a'.repeat(40) + 'b'.repeat(40),
            true, false,
            undefined, null,
            Symbol('x'), 123n,
            {}, [1, 2], new Map(), new Uint8Array(4), new Date(0), /ab/,
            plainFn, boundFn, Math.abs, Array.isArray,
            proxyArr, proxyObj, proxyFn,
        ];

        let acc = '';
        for (let iter = 0; iter < 12; iter++) {
            let sum = 0;
            for (let i = 0; i < samples.length; i++) {
                sum += classify(samples[i]) * (i + 1);
                sum += checkArr(samples[i]) * (i + 3);
            }
            if (iter === 11) acc += String(sum);
        }

        // Revoked Proxy MUST still throw TypeError on Array.isArray.
        const rev = Proxy.revocable([1, 2, 3], {});
        const beforeRevoke = checkArr(rev.proxy);
        rev.revoke();
        let threw = 0;
        try {
            checkArr(rev.proxy);
        } catch (e) {
            if (e instanceof TypeError) threw = 1;
        }
        acc + '|' + beforeRevoke + '|' + threw
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o31 typeof");

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager o31 typeof");
    assert_eq!(got_eager, expected);

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("def o31 typeof");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);
}
