//! T2 optimizing JIT tests: strings, ropes, template literals, object literals, and regex fast paths.

use boa_parser::Source;

use boa_core::{Context, vm::TierMode};

#[test]
fn t2_o12_array_init_regexp_leaf_and_store_field_rc() {
    let script = r#"
        // 1. O12-1: `new Array(N)` index-0 dense preallocation + hole-free primitive map/filter.
        const n = 2048;
        const arr = new Array(n);
        for (let i = 0; i < n; i++) arr[i] = i;
        // Verify sparse/uninitialized array with write at index > 0 still preserves holes.
        const sparse = new Array(128);
        sparse[5] = 42;
        const sparseCheck = (0 in sparse) ? -1 : sparse[5];
        const mapped = arr.map((x) => x * 2 + 1);
        const filtered = mapped.filter((x) => (x & 3) === 1);
        const reduced = filtered.reduce((acc, x) => acc + x, 0);

        // 2. O12-2: Sticky tokenizer exec-bool zero-handle leaf path + matchAll 2-cap stack buffer
        // + short Latin-1 slice inlining + empty-match advance + non-empty repeat mark elision.
        const tokRe = /\s+|\/\/[^\n]*|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|\d+(?:\.\d+)?|[a-zA-Z_$]\w*|[{}()[\].,;:+\-*/=<>!&|?]/y;
        function tokenize(src) {
            let count = 0;
            tokRe.lastIndex = 0;
            while (tokRe.lastIndex < src.length) {
                const start = tokRe.lastIndex;
                if (!tokRe.exec(src)) break;
                const end = tokRe.lastIndex;
                if (end === start) break;
                count += end - start;
            }
            return count;
        }
        const sample = "let x = 'hi\\'there' + 123.45; // comment\nreturn x + foo_bar;";
        let tokSum = 0;
        for (let i = 0; i < 60; i++) tokSum += tokenize(sample);

        const capRe = /([a-z]+)=([0-9]+)/g;
        let capOut = 0;
        for (let r = 0; r < 5; r++) {
            for (const m of "a=12,bb=345,ccc=6789,longkey1234567890=9".matchAll(capRe)) {
                capOut += m[0].length + m[1].length * 10 + Number(m[2]);
            }
        }
        // Zero-width matchAll (must still advance correctly without infinite loop).
        let zwCount = 0;
        for (const m of "abcd".matchAll(/a*/g)) {
            zwCount += 1 + m[0].length;
        }
        // UTF-16 sticky exec-bool and matchAll.
        const u16Re = /[α-ω]+|\d+/y;
        u16Re.lastIndex = 0;
        let u16Hits = 0;
        const u16Src = "αβ12γδ34";
        while (u16Re.lastIndex < u16Src.length && u16Re.exec(u16Src)) u16Hits++;
        let u16Cap = "";
        for (const m of "α=1,β=2".matchAll(/([α-ω])=(\d)/g)) u16Cap += m[1] + m[2];

        // 3. O12-3: `StoreFieldRc` precise-alias store + deep small-leaf inlining (depth 6)
        // + `TypeSet::BOOL` return propagation + poly-inlined all-covered miss deopt.
        class Box {
            constructor(a, b) {
                this.kind = 1;
                this.a = a;
                this.b = b;
            }
            d6() { return this.a > 0; }
            d5() { return this.d6(); }
            d4() { return this.d5(); }
            d3() { return this.d4(); }
            d2() { return this.d3(); }
            d1() { return this.d2(); }
            tag() { return this.a + 1; }
        }
        class Box2 {
            constructor(a, b) {
                this.kind = 2;
                this.a = a;
                this.b = b;
            }
            tag() { return this.a + 2; }
        }
        const GLOBAL_BIAS = 3;
        function runO12Opt(items, labels) {
            let total = 0;
            for (let i = 0; i < items.length; i++) {
                const it = items[i];
                it.b = labels[i & 3];
                if (it.kind === 1 && it.d1()) {
                    total += it.tag() + GLOBAL_BIAS;
                } else {
                    total += it.tag();
                }
            }
            return total;
        }
        const items = [];
        for (let i = 0; i < 64; i++) {
            items.push((i & 1) === 0 ? new Box(i - 10, "init") : new Box2(i, "init"));
        }
        const labels = ["aa", "bbbb", "cccccc", "dddddddd"];
        let optSum = 0;
        for (let r = 0; r < 40; r++) optSum += runO12Opt(items, labels);
        // Verify string fields survived GC and hold exact values.
        const labelCheck = items[0].b + ":" + items[3].b;

        globalThis.__o12_tokenize = tokenize;
        globalThis.__o12_runO12Opt = runO12Opt;

        [
            sparseCheck,
            reduced,
            tokSum,
            capOut,
            zwCount,
            u16Hits,
            u16Cap,
            optSum,
            labelCheck,
        ].join('|');
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o12 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o12 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for name in ["__o12_tokenize", "__o12_runO12Opt"] {
        let fval = def
            .global_object()
            .get(boa_core::js_string!(name), &mut def)
            .expect("global fn");
        let fobj = fval.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::T2_FAILED,
            0,
            "{name} must not fail T2 compilation (flags={flags:#x})"
        );
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install T2 OptCode (flags={flags:#x})"
        );
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o12 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o12 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o13_string_cell_owned_rope_template_direct_batch_and_moving_gc() {
    let script = r##"
        // 1. Short dynamic `StringCell` allocation in nursery + in-object field store (no finalizer)
        // + Float64/Bool concatenation + JSON.stringify + Map/Set key equivalence & hashing.
        let objs = [];
        const map = new Map();
        for (let i = 0; i < 1500; i++) {
            const key = "k" + i;
            const flt = "f" + (i + 0.5);
            const flg = "b" + ((i & 1) === 0);
            const o = { id: i, k: key, f: flt, b: flg };
            objs.push(o);
            if (i < 200) map.set(key, i);
            if (objs.length > 400) objs = objs.slice(200);
        }
        // Verify cross-representation lookup (`StringCell` key inserted, literal/computed lookup).
        const mapHit = map.get("k0") + map.get("k199") + (map.has("k42") ? 10 : 0);
        const jsonLen = JSON.stringify(objs[objs.length - 1]).length;
        const boolEmpty = Boolean("" + "") ? 1 : 0;
        const boolNonEmpty = Boolean("k" + 7) ? 1 : 0;

        // 2. Uniquely-owned `Rope` in-place append (s += ...) + aliased counterexample safety.
        function buildOwned(n) {
            let s = "";
            for (let i = 0; i < n; i++) s += "ab" + i;
            return s.length + ":" + s.slice(0, 12) + ":" + s.slice(-8);
        }
        function buildAliased(n) {
            let s = "";
            let snap = "";
            for (let i = 0; i < n; i++) {
                s += "xy" + i;
                if (i === 50) snap = s;
            }
            return snap.length + ":" + s.length + ":" + snap.slice(-6) + ":" + s.slice(-6);
        }
        const ownedRes = buildOwned(400);
        const aliasedRes = buildAliased(120);

        // 3. `ConcatToString` in T2 + TLAB-backed `DirectT2Batch` in `Array.prototype.map`
        // (1,000 rows > 64 KiB, crossing multiple 32 KiB Immix TLAB blocks) + `.join('')`
        // + custom `toString()` object fallback + UTF-16 template fallback.
        const rows = new Array(1000);
        for (let i = 0; i < rows.length; i++) rows[i] = i;
        const tmplFn = (i) => `<tr><td>${i}</td><td>${i * 2}</td><td>item ${i}</td></tr>`;
        const html = "<table>" + rows.map(tmplFn).join("") + "</table>";
        const u16Html = [1, 2, 3].map((i) => `α${i}β`).join("|");
        const objToStr = [{ toString() { return "OBJ"; } }].map((x) => `[${x}]`).join("");

        // 4. `StringCell` inside RegExp `matchAll` captures and `.length` (`StringLength` intrinsic).
        let capLen = 0;
        for (const m of "foo@bar.com,baz@qux.com,hello@world.com".matchAll(/(\w+)@(\w+)\.com/g)) {
            capLen += m[0].length + m[1].length * 10 + m[2].length * 100;
        }
        function strLenSum(arr) {
            let total = 0;
            for (let i = 0; i < arr.length; i++) total += arr[i].length;
            return total;
        }
        const lenItems = [];
        for (let i = 0; i < 80; i++) lenItems.push((i & 1) === 0 ? "s" + i : "static_str");
        let lenSum = 0;
        for (let r = 0; r < 30; r++) lenSum += strLenSum(lenItems);

        globalThis.__o13_tmplFn = tmplFn;
        globalThis.__o13_strLenSum = strLenSum;

        [
            mapHit,
            jsonLen,
            boolEmpty,
            boolNonEmpty,
            ownedRes,
            aliasedRes,
            html.length,
            html.slice(0, 38),
            html.slice(-24),
            u16Html,
            objToStr,
            capLen,
            lenSum,
        ].join("#");
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o13 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o13 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Hard check: template callback compiled to T2 with `is_pure_alloc_string == true`.
    let fval = def
        .global_object()
        .get(boa_core::js_string!("__o13_tmplFn"), &mut def)
        .expect("global tmplFn");
    let fobj = fval.as_object().expect("tmplFn obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("tmplFn fb");
    let opt_cell = boa_core::vm::feedback::FeedbackVector::optimized_code(fb)
        .expect("tmplFn must install T2 OptCode");
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
    let is_pure_str =
        unsafe { crate::opt::code::OptCode::from_cell(opt_cell).is_pure_alloc_string };
    assert!(
        is_pure_str,
        "__o13_tmplFn must be marked is_pure_alloc_string"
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
        .expect("eager moving-gc o13 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o13 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o16_perm_strings_fused_add_chains_and_pre_eval_object_literals() {
    let script = r#"
        function __o16_make_obj(i) {
            return { tag: 'span', id: i, child: { x: i + 1, k: 'k' } };
        }
        function __o16_add_chain(a, i) {
            return 's' + a + '-' + i;
        }
        function __o16_append_chain(n) {
            let out = '';
            for (let i = 0; i < n; i++) {
                out += 'u_' + i + '@x ';
            }
            return out.length;
        }
        function __o16_grow_arr(n) {
            const a = [];
            for (let i = 0; i < n; i++) a.push(i);
            return a[0] + a[n - 1] + a.length;
        }
        let sum = 0;
        let last = '';
        for (let i = 0; i < 60; i++) {
            const o = __o16_make_obj(i);
            sum += o.id + o.child.x + o.tag.length + o.child.k.length;
            last = __o16_add_chain('v', i);
        }
        // Verify JS `+` ToPrimitive(default) semantics (`valueOf` before `toString`) on AddChain slow path.
        const custom = { valueOf() { return 7; }, toString() { return 'BAD'; } };
        const coerced = __o16_add_chain(custom, 9);
        let appLen = 0;
        for (let k = 0; k < 20; k++) appLen = __o16_append_chain(40);
        const arrRes = __o16_grow_arr(2048);
        sum + '|' + last + '|' + coerced + '|' + appLen + '|' + arrRes;
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o16 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o16 eval");
    assert_eq!(got_def, expected);
    assert_eq!(
        def.heap.stats().large_objects,
        0,
        "2048-slot dense array must stay in ImmixSpace"
    );

    let inspect = |ctx: &mut Context, name: &str| {
        let fval = ctx
            .global_object()
            .get(boa_core::js_string!(name), ctx)
            .expect(name);
        let fobj = fval.as_object().expect("obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let (cb, _, _) =
            boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("cb");
        crate::opt::debug_optimized_mir(ctx, &cb, fb)
            .unwrap_or_else(|e| panic!("build mir for {name} failed: {e}"))
    };

    let make_mir = inspect(&mut def, "__o16_make_obj");
    let rc_or_wb = make_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                make_mir.insts[iid].op,
                boa_mir::Op::StoreFieldRc(..)
                    | boa_mir::Op::StoreFieldChecked(..)
                    | boa_mir::Op::TestNotRc(..)
                    | boa_mir::Op::StoreField(_, _, _, _, true)
            )
        })
        .count();
    assert_eq!(
        rc_or_wb, 0,
        "__o16_make_obj with PermSpace string literals and pre-evaluated child must have 0 RC stores/tests and 0 write barriers"
    );

    let chain_mir = inspect(&mut def, "__o16_add_chain");
    let add_chains = chain_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                chain_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::AddChain, ref args)
                    if args.len() == 4
            )
        })
        .count();
    assert_eq!(
        add_chains, 1,
        "__o16_add_chain must fuse into 1 AddChain(4)"
    );

    let app_mir = inspect(&mut def, "__o16_append_chain");
    let app_chains = app_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                app_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::StringAppendChain, ref args)
                    if args.len() == 4
            )
        })
        .count();
    assert_eq!(
        app_chains, 1,
        "__o16_append_chain must fuse into 1 StringAppendChain(4)"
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
        .expect("eager moving-gc o16 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o16 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o21_fast_reg_sort_closure_regex_split_join_hash_and_map_entry_for_of() {
    let script = r##"
        // 1. O21-A: FastReg comparator + zero-copy in-place stable merge sort (incl. mid-sort deopt).
        function testSort() {
            const arr = new Array(1500);
            let s = 12345;
            for (let i = 0; i < arr.length; i++) {
                s = (s * 1103515245 + 12345) & 0x7fffffff;
                arr[i] = (s % 401) - 200;
            }
            const cmp = (a, b) => a - b;
            arr.sort(cmp);
            let acc = 0;
            for (let i = 1; i < arr.length; i++) {
                if (arr[i] < arr[i - 1]) return -999;
                acc += arr[i] * ((i & 7) + 1);
            }
            // Mid-sort deopt when comparator flips to floating/side-effecting mode.
            let flips = 0;
            const deoptArr = [9, 3, 7, 1, 8, 2, 6, 4, 5, 0, 12, 11, 10, -5, -1, 15, 14, 13, 19, 18,
                              17, 16, 25, 24, 23, 22, 21, 20, 31, 30, 29, 28, 27, 26, 35, 34, 33, 32];
            deoptArr.sort((a, b) => {
                flips++;
                if (flips === 40) return (a - b) + 0.5 - 0.5;
                return a - b;
            });
            for (let i = 1; i < deoptArr.length; i++) {
                if (deoptArr[i] < deoptArr[i - 1]) return -888;
            }
            globalThis.__o21_sort_cmp = cmp;
            return acc + deoptArr[0] + deoptArr[deoptArr.length - 1];
        }

        // 2. O21-A: FastReg map/filter/reduce chain with >= 1024 direct ElementsCell allocation
        // and dynamic Int32 -> Float64 / Object kind transitions.
        function testClosure(scale) {
            const data = new Array(1200);
            for (let i = 0; i < data.length; i++) data[i] = i;
            const mapFn = (v) => v * scale + 1;
            const fltFn = (v) => (v & 3) === 0;
            const redFn = (acc, v) => acc + v;
            const res = data.map(mapFn).filter(fltFn).reduce(redFn, 0);
            const mixed = data.map((v) => (v === 1050 ? v + 0.5 : v));
            const objs = data.map((v) => (v === 1100 ? { n: v } : v));
            globalThis.__o21_map_fn = mapFn;
            return res + Math.round(mixed[1050] * 10) + objs[1100].n;
        }

        // 3. O21-B: RegExp literal replace (Latin-1 incl. non-ASCII 0xE9, global + single + zero-width),
        // dead-value matchAll & live-value matchAll.
        function testRegex() {
            const hay = "caf\u00e9 123 foo 4567 bar 89 baz 01234";
            const r1 = hay.replace(/\d+/g, "D");
            const r2 = hay.replace(/\d+/, "X");
            const r3 = "abc".replace(/\d+/g, "Z");
            const r4 = "ab".replace(/(?:)/g, "|");
            const re = /[a-z]+/g;
            let deadCnt = 0;
            for (const _ of "alpha beta gamma delta epsilon".matchAll(re)) {
                deadCnt++;
            }
            let liveLen = 0;
            for (const m of "alpha beta gamma delta".matchAll(/[a-z]+/g)) {
                liveLen += m[0].length;
            }
            return r1 + "#" + r2 + "#" + r3 + "#" + r4 + "#" + deadCnt + "#" + liveLen;
        }

        // 4. O21-B: Single-byte Latin-1 split into nursery StringCells + Latin-1 join builder.
        function testSplitJoin() {
            const parts = [];
            for (let i = 0; i < 600; i++) parts.push("caf\u00e9_" + i);
            const s = parts.join("a");
            const split = s.split("a");
            const rejoined = split.join("-");
            const edge = "a,,b,".split(",").join("|");
            const longSeg = "x".repeat(300) + "," + "y".repeat(300);
            const longSplit = longSeg.split(",");
            return split.length + ":" + rejoined.length + ":" + edge + ":" + longSplit[0].length + ":" + longSplit[1].length;
        }

        // 5. O21-C: StringCell 31-bit hash parity with JsString, Map/Set raw ops, and T2 `for (const [k, v] of m)`.
        function __o21_map_sum_val(m) {
            let sum = 0;
            for (const [k, v] of m) {
                sum += v;
            }
            return sum;
        }
        function __o21_map_sum_key(m) {
            let len = 0;
            for (const [k, v] of m) {
                len += k.length;
            }
            return len;
        }
        function testMapSet() {
            const m = new Map();
            const s = new Set();
            for (let i = 0; i < 400; i++) {
                const k = "k" + i;
                m.set(k, i);
                s.add(k);
                s.add(i);
            }
            // Verify lookup parity between freshly constructed nursery StringCells and literal/sliced JsStrings.
            const longKey = "long_prefix_".repeat(30) + "end";
            m.set(longKey, 777);
            s.add(longKey);
            const utf16Key = "key_\u4e2d\u6587";
            m.set(utf16Key, 888);
            for (let i = 0; i < 400; i += 2) {
                m.delete("k" + i);
                s.delete(i);
            }
            let sumV = 0;
            let sumK = 0;
            for (let r = 0; r < 60; r++) {
                sumV += __o21_map_sum_val(m);
                sumK += __o21_map_sum_key(m);
            }
            // Non-Map iterable falling back cleanly via ITER_STEP_DEOPT_BITS -> loop_pc.
            const pairs = [[1, 10], [2, 20], [3, 30]];
            const nonMapSum = __o21_map_sum_val(pairs);
            let badThrew = 0;
            try {
                __o21_map_sum_val([123]);
            } catch (e) {
                if (e instanceof TypeError) badThrew = 1;
            }
            // Re-warm on `Map` after intentional non-Map deopt so T2 re-installs cleanly.
            for (let r = 0; r < 30; r++) {
                sumV += __o21_map_sum_val(m);
            }
            globalThis.__o21_map_sum_val = __o21_map_sum_val;
            globalThis.__o21_map_ref = m;
            return (
                sumV
                + ":" + sumK
                + ":" + nonMapSum
                + ":" + badThrew
                + ":" + m.get("k1")
                + ":" + m.get(longKey)
                + ":" + m.get(utf16Key)
                + ":" + s.has(longKey)
                + ":" + s.size
            );
        }

        let rSort = 0;
        let rCls = 0;
        let rReg = "";
        let rSj = "";
        for (let i = 0; i < 40; i++) {
            rSort = testSort();
            rCls = testClosure(3);
            rReg = testRegex();
            rSj = testSplitJoin();
        }
        const rMs = testMapSet();
        rSort + "|" + rCls + "|" + rReg + "|" + rSj + "|" + rMs;
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o21 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o21 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Verify `fast_reg_entry` compiled for comparator and closure callback, and `__o21_map_sum_val` compiled to T2.
    for fn_name in ["__o21_sort_cmp", "__o21_map_fn"] {
        let fobj = def
            .global_object()
            .get(boa_core::JsString::from(fn_name), &mut def)
            .expect(fn_name)
            .as_object()
            .expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        let opt_cell =
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).unwrap_or_else(|| {
                panic!(
                    "{fn_name} missing opt_code (flags={:#x}, inv={})",
                    boa_core::vm::feedback::FeedbackVector::flags(fb),
                    boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
                )
            });
        // SAFETY: `opt_cell` is a live `OptCode` cell rooted by `fb`.
        let has_fast_reg =
            unsafe { crate::opt::code::OptCode::from_cell(opt_cell).fast_reg_entry != 0 };
        assert!(has_fast_reg, "{fn_name} must compile a FastReg entry");
    }
    {
        let fobj = def
            .global_object()
            .get(boa_core::JsString::from("__o21_map_sum_val"), &mut def)
            .expect("map_sum_val")
            .as_object()
            .expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        if boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_none() {
            let (cb, _, _) =
                boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("cb");
            panic!(
                "__o21_map_sum_val must compile to T2 OptCode (flags={:#x}, inv={})\n{}",
                boa_core::vm::feedback::FeedbackVector::flags(fb),
                boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
                &*cb,
            );
        }
    }

    // Protector invalidation soundness: patching `Array.prototype[Symbol.iterator]` must deopt
    // `__o21_map_sum_val` and observe custom destructuring on Map entry arrays!
    let proto_script = r#"
        let calls = 0;
        const orig = Array.prototype[Symbol.iterator];
        Array.prototype[Symbol.iterator] = function() {
            calls++;
            return orig.call(this);
        };
        const m2 = new Map([["a", 10], ["b", 20]]);
        const s = __o21_map_sum_val(m2);
        Array.prototype[Symbol.iterator] = orig;
        s + ":" + calls;
    "#;
    let expected_proto = interp
        .eval(Source::from_bytes(proto_script))
        .expect("t0 o21 proto");
    let got_proto = def
        .eval(Source::from_bytes(proto_script))
        .expect("default o21 proto");
    assert_eq!(got_proto, expected_proto);

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o21 eval");
    assert_eq!(got_eager, expected);
    let got_eager_proto = eager
        .eval(Source::from_bytes(proto_script))
        .expect("eager moving-gc o21 proto");
    assert_eq!(got_eager_proto, expected_proto);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o21 eval");
    assert_eq!(got_stress, expected);
    let got_stress_proto = stress
        .eval(Source::from_bytes(proto_script))
        .expect("stress o21 proto");
    assert_eq!(got_stress_proto, expected_proto);
}

#[test]
fn t2_string_eq_short_latin1_fast_path_and_fallbacks() {
    let script = r#"
        function classify(v) {
            if (v === "") return 1;
            if (v === "e") return 2;
            if ("ab" === v) return 3;
            if (v === "M20") return 4;
            if (v === "LINK") return 5;
            if ("child" === v) return 6;
            if (v === "abcdef") return 7;
            if (v === "abcdefg") return 8;
            if ("function" === v) return 9;
            if (v !== "z") return 10;
            return 11;
        }
        // Build dynamically allocated StringCells & sliced Ropes that match every length 0..=8
        // without sharing the literal's pointer, plus UTF-16, long strings, and non-strings.
        let rope = "";
        for (let i = 0; i < 40; i++) rope += "abcdefg_";
        const inputs = [
            "" + "",
            String.fromCharCode(101),
            "a" + "b",
            "M" + 20,
            "LI" + "NK",
            "chi" + "ld",
            "abc" + "def",
            rope.slice(0, 7),
            "func" + "tion",
            "z" + "",
            "Z",
            "LIN",
            "LINK!",
            "functionX",
            "123456789",
            "α",
            "αβ",
            null,
            undefined,
            0,
            1,
            true,
            false,
            {},
            Symbol("x"),
        ];
        let acc = 0;
        for (let round = 0; round < 60; round++) {
            for (let i = 0; i < inputs.length; i++) {
                acc = (acc * 31 + classify(inputs[i]) + i) | 0;
            }
        }
        globalThis.__short_latin1_classify = classify;
        acc;
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 short latin1 eq");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("def short latin1 eq");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let fval = def
        .global_object()
        .get(boa_core::js_string!("__short_latin1_classify"), &mut def)
        .expect("global classify");
    let fobj = fval.as_object().expect("fn obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("fn fb");
    let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
    assert_eq!(
        flags & boa_jit_abi::feedback_flags::T2_FAILED,
        0,
        "classify must not fail T2 compilation (flags={flags:#x})"
    );
    assert!(
        boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
        "classify must install T2 OptCode (flags={flags:#x})"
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
        .expect("eager moving-gc short latin1 eq");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress short latin1 eq");
    assert_eq!(got_stress, expected);
}
