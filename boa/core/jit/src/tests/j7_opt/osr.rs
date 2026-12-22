//! T2 optimizing JIT tests: on-stack replacement (OSR), retry caps, and real-world parser workloads.

use boa_parser::Source;

use boa_core::{Context, JsValue, vm::TierMode};

#[test]
fn t2_osr_enters_hot_top_level_and_function_loops_with_exact_deopt() {
    let script = r#"
        function singleShotLoop(n, triggerOverflow) {
            const arr = new Float64Array(32);
            for (let k = 0; k < 32; k++) arr[k] = k + 0.5;
            let acc = 0;
            let bump = 1;
            for (let i = 0; i < n; i++) {
                if (triggerOverflow && i === 12000) {
                    acc = 2147483640;
                    bump = 100;
                }
                acc = acc + bump;
                arr[i & 31] = arr[i & 31] + 0.25;
            }
            return acc + arr[0] + arr[31];
        }
        const a = singleShotLoop(20000, false);
        const b = singleShotLoop(20000, true);
        const buf = new Int32Array(16);
        let topSum = 0;
        for (let i = 0; i < 30000; i++) {
            buf[i & 15] = (buf[i & 15] + i) | 0;
            topSum = (topSum + buf[i & 15]) | 0;
        }
        [a, b, topSum].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 osr eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default osr eval");
    assert_eq!(got_def, expected);

    let pure_script = r#"
        function hotOnce(n) {
            const ta = new Float64Array(16);
            let s = 0.0;
            for (let i = 0; i < n; i++) {
                ta[i & 15] = i * 0.5;
                s += ta[i & 15];
            }
            return s;
        }
        hotOnce(40000)
    "#;
    let r_def = def
        .eval(Source::from_bytes(pure_script))
        .expect("hotOnce default");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    let r_t0 = t0
        .eval(Source::from_bytes(pure_script))
        .expect("hotOnce t0");
    assert_eq!(r_def, r_t0);
    let hf = def
        .global_object()
        .get(boa_core::JsString::from("hotOnce"), &mut def)
        .expect("hotOnce");
    let hobj = hf.as_object().expect("hotOnce obj");
    let hfb = boa_core::object::cell::cell_function_feedback_cell(hobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("hotOnce fb");
    assert!(
        boa_core::vm::feedback::FeedbackVector::osr_code(hfb).is_some(),
        "hotOnce should install live T2 OSR OptCode on a single call (fb flags={:#x})",
        boa_core::vm::feedback::FeedbackVector::flags(hfb)
    );

    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    let got_gc = gc_ctx
        .eval(Source::from_bytes(script))
        .expect("gc osr eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn o1_holey_shift_regexp_match_template_and_osr_retry_cap() {
    let script = r#"
        // 1. Holey dense array shift with strings, holes, and length decrement.
        const a = new Array(8);
        a[0] = "alpha";
        a[2] = "gamma";
        a[5] = { x: 42 };
        const s0 = a.shift();
        const s1 = a.shift();
        const s2 = a.shift();

        // 2. Custom prototype setter must NOT be bypassed by holey shift.
        const proto = Object.create(Array.prototype);
        let protoReads = 0;
        Object.defineProperty(proto, 0, {
            get() { protoReads++; return "fromProto"; },
            configurable: true,
        });
        const custom = new Array(3);
        Object.setPrototypeOf(custom, proto);
        custom[2] = "tail";
        const sc = custom.shift();

        // 3. RegExp match array template preserves exact properties and descriptors.
        const re = /(foo)(\d+)/;
        const m = re.exec("xxfoo99yy");
        const desc = Object.getOwnPropertyDescriptor(m, "index");
        const keys = Object.keys(m).join(",");

        // 4. Loop calling Array.prototype.push now compiles directly to OSR T2 (since O7),
        //    while an unsupported loop (e.g. `delete`) caps OSR retries and sets `OSR_FAILED`.
        var pushLoop = function () {
            let out = [];
            for (let i = 0; i < 4000; i++) {
                out.push(i);
                if (out.length > 200) out = [];
            }
            return out.length;
        };
        const pLen = pushLoop();
        var osrCapLoop = function () {
            const tmp = { k: 1 };
            let s = 0;
            for (let i = 0; i < 4000; i++) {
                delete tmp.z;
                s += i & 1;
            }
            return s;
        };
        const capSum = osrCapLoop();

        [
            s0, String(s1), s2, a.length, 0 in a, a[2].x,
            sc, protoReads,
            m[0], m[1], m[2], m.index, m.input, String(m.groups),
            desc.writable, desc.enumerable, desc.configurable, keys,
            pLen, capSum,
        ].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o1 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o1 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let pf = def
        .global_object()
        .get(boa_core::JsString::from("pushLoop"), &mut def)
        .expect("pushLoop");
    let pobj = pf.as_object().expect("pushLoop obj");
    let pfb = boa_core::object::cell::cell_function_feedback_cell(pobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("pushLoop fb");
    let pdiag = boa_core::object::cell::cell_function_inline_info(pobj.cell_ptr())
        .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(pfb)));
    let psfi = boa_core::object::cell::cell_function_inline_info(pobj.cell_ptr())
        .and_then(|(cb, _, _)| cb.sfi.get());
    let (p_deopts, p_attempts) = psfi.map_or((0, 0), |s| {
        let r = boa_core::vm::sfi::SharedFunctionInfo::from_cell(s);
        (r.deopt_count.get(), r.opt_attempts.get())
    });
    assert!(
        boa_core::vm::feedback::FeedbackVector::osr_code(pfb).is_some(),
        "pushLoop should compile directly to OSR T2 (ticks={}, flags={:#x}, deopts={p_deopts}, attempts={p_attempts}, diag={pdiag:?})",
        boa_core::vm::feedback::FeedbackVector::profiler_ticks(pfb),
        boa_core::vm::feedback::FeedbackVector::flags(pfb),
    );

    let cf = def
        .global_object()
        .get(boa_core::JsString::from("osrCapLoop"), &mut def)
        .expect("osrCapLoop");
    let cobj = cf.as_object().expect("osrCapLoop obj");
    let cfb = boa_core::object::cell::cell_function_feedback_cell(cobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("osrCapLoop fb");
    let c_rejected_pcs = boa_core::object::cell::cell_function_inline_info(cobj.cell_ptr())
        .map_or([0; 4], |(cb, _, _)| cb.osr_rejected_pcs.get());
    let has_per_loop_rejection = c_rejected_pcs.iter().any(|&pc| pc != 0);
    let has_osr_failed = (boa_core::vm::feedback::FeedbackVector::flags(cfb)
        & boa_jit_abi::feedback_flags::OSR_FAILED)
        != 0;
    assert!(
        has_per_loop_rejection || has_osr_failed,
        "osrCapLoop must record per-loop OSR rejection or set OSR_FAILED instead of spinning (rejected={c_rejected_pcs:?})"
    );

    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc o1 eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn o4_navierstokes_multi_loop_osr_and_float_bitop_t2() {
    let script = r#"
        (function () {
            class FluidSolver {
                constructor(n) {
                    this.n = n; this.row = n + 2; const size = this.row * this.row;
                    this.size = size; this.dt = 0.1; this.iterations = 4;
                    this.u = new Float64Array(size); this.v = new Float64Array(size);
                    this.uPrev = new Float64Array(size); this.vPrev = new Float64Array(size);
                    this.dens = new Float64Array(size); this.densPrev = new Float64Array(size);
                    for (let i = 0; i < size; i++) {
                        this.u[i] = (i % 7) * 0.1;
                        this.v[i] = (i % 5) * 0.1;
                        this.densPrev[i] = (i % 11) * 0.05;
                    }
                }
                setBnd(b, x) {
                    const n = this.n, row = this.row;
                    for (let i = 1; i <= n; i++) {
                        x[i] = b === 2 ? -x[i + row] : x[i + row];
                        x[i + (n + 1) * row] = b === 2 ? -x[i + n * row] : x[i + n * row];
                        x[i * row] = b === 1 ? -x[1 + i * row] : x[1 + i * row];
                        x[n + 1 + i * row] = b === 1 ? -x[n + i * row] : x[n + i * row];
                    }
                    x[0] = 0.5 * (x[1] + x[row]);
                    x[(n + 1) * row] = 0.5 * (x[1 + (n + 1) * row] + x[n * row]);
                    x[n + 1] = 0.5 * (x[n] + x[n + 1 + row]);
                    x[n + 1 + (n + 1) * row] = 0.5 * (x[n + (n + 1) * row] + x[n + 1 + n * row]);
                }
                linSolve(b, x, x0, a, c) {
                    const n = this.n, row = this.row, invC = 1.0 / c, iters = this.iterations;
                    for (let k = 0; k < iters; k++) {
                        for (let j = 1; j <= n; j++) {
                            let idx = j * row + 1;
                            for (let i = 1; i <= n; i++) {
                                x[idx] = (x0[idx] + a * (x[idx - 1] + x[idx + 1] + x[idx - row] + x[idx + row])) * invC;
                                idx++;
                            }
                        }
                        this.setBnd(b, x);
                    }
                }
                advect(b, d, d0, u, v, dt) {
                    const n = this.n, row = this.row, dt0 = dt * n, limit = n + 0.5;
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            let x = i - dt0 * u[idx], y = j - dt0 * v[idx];
                            if (x < 0.5) x = 0.5; else if (x > limit) x = limit;
                            if (y < 0.5) y = 0.5; else if (y > limit) y = limit;
                            const i0 = x | 0, i1 = i0 + 1, j0 = y | 0, j1 = j0 + 1;
                            const s1 = x - i0, s0 = 1.0 - s1, t1 = y - j0, t0 = 1.0 - t1;
                            const base0 = j0 * row, base1 = j1 * row;
                            d[idx] = s0 * (t0 * d0[base0 + i0] + t1 * d0[base1 + i0]) + s1 * (t0 * d0[base0 + i1] + t1 * d0[base1 + i1]);
                            idx++;
                        }
                    }
                    this.setBnd(b, d);
                }
                project(u, v, p, div) {
                    const n = this.n, row = this.row, h = -0.5 / n;
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            div[idx] = h * (u[idx + 1] - u[idx - 1] + v[idx + row] - v[idx - row]);
                            p[idx] = 0.0;
                            idx++;
                        }
                    }
                    this.setBnd(0, div); this.setBnd(0, p);
                    this.linSolve(0, p, div, 1.0, 4.0);
                    const halfN = 0.5 * n;
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            u[idx] -= halfN * (p[idx + 1] - p[idx - 1]);
                            v[idx] -= halfN * (p[idx + row] - p[idx - row]);
                            idx++;
                        }
                    }
                    this.setBnd(1, u); this.setBnd(2, v);
                }
            }
            const s = new FluidSolver(12);
            for (let k = 0; k < 25; k++) {
                s.linSolve(1, s.u, s.uPrev, 0.02, 1.08);
                s.project(s.u, s.v, s.uPrev, s.vPrev);
                s.advect(0, s.dens, s.densPrev, s.u, s.v, 0.1);
            }
            // Edge cases for float bitwise ToInt32: huge float, NaN, negative fractional.
            function floatOrZero(v) { return v | 0; }
            let edgeAcc = 0;
            for (let i = 0; i < 60; i++) edgeAcc += floatOrZero(i * 1.75 - 10.25);
            const hugeBit = floatOrZero(1e20) + floatOrZero(NaN) + floatOrZero(3e9);

            globalThis.__ns_linSolve = FluidSolver.prototype.linSolve;
            globalThis.__ns_project = FluidSolver.prototype.project;
            globalThis.__ns_advect = FluidSolver.prototype.advect;
            globalThis.__ns_setBnd = FluidSolver.prototype.setBnd;

            let sum = 0;
            for (let i = 0; i < s.size; i++) sum += s.u[i] + s.v[i] + s.dens[i];
            return Math.round(sum * 1e6) + "|" + edgeAcc + "|" + hugeBit;
        })()
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 ns eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def ns eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for name in [
        "__ns_linSolve",
        "__ns_project",
        "__ns_advect",
        "__ns_setBnd",
    ] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must have live T2 OptCode (inv={}, ticks={}, flags={:#x})",
            boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
            boa_core::vm::feedback::FeedbackVector::profiler_ticks(fb),
            boa_core::vm::feedback::FeedbackVector::flags(fb),
        );
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager ns eval");
    assert_eq!(got_eager, expected);
}

#[test]
fn o24_real_svg_pathdata_parser_osr_and_builtins() {
    let script = r#"
        const Ce = {
            CLOSE_PATH: 1, MOVE_TO: 2, HORIZ_LINE_TO: 4, VERT_LINE_TO: 8,
            LINE_TO: 16, CURVE_TO: 32, SMOOTH_CURVE_TO: 64, QUAD_TO: 128,
            SMOOTH_QUAD_TO: 256, ARC: 512,
        };
        const AP = {};
        AP[1] = 0; AP[2] = 2; AP[4] = 1; AP[8] = 1; AP[16] = 2;
        AP[32] = 6; AP[64] = 4; AP[128] = 4; AP[256] = 2; AP[512] = 7;

        const mP = function(e) { return e === " " || e === "\t" || e === "\r" || e === "\n"; };
        const Xv = function(e) { return 48 <= e.charCodeAt(0) && e.charCodeAt(0) <= 57; };

        function Parser() {
            this.curNumber = "";
            this.curCommandType = -1;
            this.curCommandRelative = false;
            this.canParseCommandOrComma = true;
            this.curNumberHasExp = false;
            this.curNumberHasExpDigits = false;
            this.curNumberHasDecimal = false;
            this.curArgs = [];
        }
        Parser.prototype.parse = function(n) {
            for (var r = this, i = arguments.length > 1 && arguments[1] !== void 0 ? arguments[1] : [], a = function(d) {
                i.push(d), r.curArgs.length = 0, r.canParseCommandOrComma = !0;
            }, o = 0; o < n.length; o++) {
                var s = n[o],
                    c = !(this.curCommandType !== Ce.ARC || this.curArgs.length !== 3 && this.curArgs.length !== 4 || this.curNumber.length !== 1 || this.curNumber !== "0" && this.curNumber !== "1"),
                    l = Xv(s) && (this.curNumber === "0" && s === "0" || c);
                if (!Xv(s) || l)
                    if (s !== "e" && s !== "E")
                        if (s !== "-" && s !== "+" || !this.curNumberHasExp || this.curNumberHasExpDigits)
                            if (s !== "." || this.curNumberHasExp || this.curNumberHasDecimal || c) {
                                if (this.curNumber && this.curCommandType !== -1) {
                                    var u = Number(this.curNumber);
                                    if (isNaN(u)) throw new SyntaxError("Invalid number ending at " + o);
                                    if (this.curCommandType === Ce.ARC) {
                                        if (this.curArgs.length === 0 || this.curArgs.length === 1) {
                                            if (0 > u) throw new SyntaxError("Expected positive");
                                        } else if ((this.curArgs.length === 3 || this.curArgs.length === 4) && this.curNumber !== "0" && this.curNumber !== "1") {
                                            throw new SyntaxError("Expected flag");
                                        }
                                    }
                                    this.curArgs.push(u), this.curArgs.length === AP[this.curCommandType] && (
                                        Ce.HORIZ_LINE_TO === this.curCommandType ? a({ type: Ce.HORIZ_LINE_TO, relative: this.curCommandRelative, x: u }) :
                                        Ce.VERT_LINE_TO === this.curCommandType ? a({ type: Ce.VERT_LINE_TO, relative: this.curCommandRelative, y: u }) :
                                        this.curCommandType === Ce.MOVE_TO || this.curCommandType === Ce.LINE_TO || this.curCommandType === Ce.SMOOTH_QUAD_TO ? (
                                            a({ type: this.curCommandType, relative: this.curCommandRelative, x: this.curArgs[0], y: this.curArgs[1] }),
                                            Ce.MOVE_TO === this.curCommandType && (this.curCommandType = Ce.LINE_TO)
                                        ) :
                                        this.curCommandType === Ce.CURVE_TO ? a({ type: Ce.CURVE_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x2: this.curArgs[2], y2: this.curArgs[3], x: this.curArgs[4], y: this.curArgs[5] }) :
                                        this.curCommandType === Ce.SMOOTH_CURVE_TO ? a({ type: Ce.SMOOTH_CURVE_TO, relative: this.curCommandRelative, x2: this.curArgs[0], y2: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.QUAD_TO ? a({ type: Ce.QUAD_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.ARC && a({ type: Ce.ARC, relative: this.curCommandRelative, rX: this.curArgs[0], rY: this.curArgs[1], xRot: this.curArgs[2], lArcFlag: this.curArgs[3], sweepFlag: this.curArgs[4], x: this.curArgs[5], y: this.curArgs[6] })
                                    ), this.curNumber = "", this.curNumberHasExpDigits = !1, this.curNumberHasExp = !1, this.curNumberHasDecimal = !1, this.canParseCommandOrComma = !0;
                                }
                                if (!mP(s))
                                    if (s === "," && this.canParseCommandOrComma) this.canParseCommandOrComma = !1;
                                    else if (s !== "+" && s !== "-" && s !== ".")
                                        if (l) this.curNumber = s, this.curNumberHasDecimal = !1;
                                        else {
                                            if (this.curArgs.length !== 0) throw new SyntaxError("Unterminated");
                                            if (!this.canParseCommandOrComma) throw new SyntaxError("Unexpected");
                                            if (this.canParseCommandOrComma = !1, s !== "z" && s !== "Z")
                                                if (s === "h" || s === "H") this.curCommandType = Ce.HORIZ_LINE_TO, this.curCommandRelative = s === "h";
                                                else if (s === "v" || s === "V") this.curCommandType = Ce.VERT_LINE_TO, this.curCommandRelative = s === "v";
                                                else if (s === "m" || s === "M") this.curCommandType = Ce.MOVE_TO, this.curCommandRelative = s === "m";
                                                else if (s === "l" || s === "L") this.curCommandType = Ce.LINE_TO, this.curCommandRelative = s === "l";
                                                else if (s === "c" || s === "C") this.curCommandType = Ce.CURVE_TO, this.curCommandRelative = s === "c";
                                                else if (s === "s" || s === "S") this.curCommandType = Ce.SMOOTH_CURVE_TO, this.curCommandRelative = s === "s";
                                                else if (s === "q" || s === "Q") this.curCommandType = Ce.QUAD_TO, this.curCommandRelative = s === "q";
                                                else if (s === "t" || s === "T") this.curCommandType = Ce.SMOOTH_QUAD_TO, this.curCommandRelative = s === "t";
                                                else {
                                                    if (s !== "a" && s !== "A") throw new SyntaxError("Unexpected char");
                                                    this.curCommandType = Ce.ARC, this.curCommandRelative = s === "a";
                                                }
                                            else i.push({ type: Ce.CLOSE_PATH }), this.canParseCommandOrComma = !0, this.curCommandType = -1;
                                        }
                                    else this.curNumber = s, this.curNumberHasDecimal = s === ".";
                            } else this.curNumber += s, this.curNumberHasDecimal = !0;
                        else this.curNumber += s;
                    else this.curNumber += s, this.curNumberHasExp = !0;
                else this.curNumber += s, this.curNumberHasExpDigits = this.curNumberHasExp;
            }
            return i;
        };
        globalThis.__o24_parse = Parser.prototype.parse;

        const d = "M12.5 3.25C15.1 3.25 18.75 6.4 18.75 10.5S15.2 17.8 11.4 17.8L4.2 17.8Q2.1 14.5 3.5 10.2T9.8 4.1H14.5V9.2A3 3 0 0 1 17 12Z ".repeat(10);
        let total = 0;
        let lastSum = 0;
        for (let k = 0; k < 5; k++) {
            const cmds = new Parser().parse(d);
            total += cmds.length;
            lastSum = cmds.reduce((acc, c) => acc + c.type + (c.x || 0) + (c.y || 0), 0);
        }

        // Number(x), isNaN(x), dictionary keyed access, and megamorphic named get/set checks.
        function numAndNan(xs) {
            let acc = 0;
            for (let i = 0; i < xs.length; i++) {
                const v = Number(xs[i]);
                if (!isNaN(v)) acc += v;
            }
            return acc;
        }
        const mix = ["1.5", "-0", "42", "bad", " 3.25 ", "", null, true, false, undefined, 7];
        let nn = 0;
        for (let r = 0; r < 50; r++) nn += numAndNan(mix);

        function megaReadWrite(objs, dict, keys) {
            let sum = 0;
            for (let i = 0; i < objs.length; i++) {
                const o = objs[i];
                const k = keys[i % keys.length];
                o.v = (o.v || 0) + (dict[k] || 0);
                sum += o.v;
            }
            return sum;
        }
        const megaObjs = [
            { a: 1, v: 1 },
            { b: 1, v: 2 },
            { c: 1, v: 3 },
            { d: 1, v: 4 },
            { e: 1, v: 5 },
            { f: 1, v: 6 },
        ];
        const strDict = { alpha: 3, beta: 5, gamma: 7 };
        const dictKeys = ["alpha", "beta", "gamma"];
        let megaSum = 0;
        for (let r = 0; r < 60; r++) megaSum += megaReadWrite(megaObjs, strDict, dictKeys);
        globalThis.__o24_mega = megaReadWrite;
        globalThis.__o24_num = numAndNan;

        // Cold throw inside compiled T2 function still throws properly when triggered.
        let threwMsg = "";
        try {
            new Parser().parse("M12.5!");
        } catch (e) {
            threwMsg = e.name;
        }

        [
            total,
            Math.round(lastSum * 100),
            Math.round(nn * 100),
            Object.is(Number("-0"), -0),
            megaSum,
            threwMsg,
        ].join("|");
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o24 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o24 eval");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let f = def
        .global_object()
        .get(boa_core::JsString::from("__o24_parse"), &mut def)
        .expect("__o24_parse");
    let fobj = f.as_object().expect("fn obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("fn fb");
    let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
    assert!(
        boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
        "real SVGPathDataParser.parse must compile and stay in OSR T2 (flags={flags:#x})"
    );
    assert_eq!(
        flags
            & (boa_jit_abi::feedback_flags::OSR_FAILED
                | boa_jit_abi::feedback_flags::NO_SPECULATION),
        0,
        "real SVGPathDataParser.parse must not bail out (flags={flags:#x})"
    );

    for name in ["__o24_mega", "__o24_num"] {
        let mf = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let mobj = mf.as_object().expect("fn obj");
        let mfb = boa_core::object::cell::cell_function_feedback_cell(mobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(mfb).is_some(),
            "{name} must compile to T2 despite megamorphic/dictionary/Number/isNaN ops"
        );
    }

    // Strict Moving-GC verification across all newly added safepoint-backed fallbacks & ToBool(STRING_TAG).
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    {
        let mut heap_opts = gc_ctx.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_gc = gc_ctx
        .eval(Source::from_bytes(script))
        .expect("moving-gc o24 eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn o25_es_module_t2_and_svg_parser_osr() {
    let module_src = r#"
        var Ce = {
            CLOSE_PATH: 1, MOVE_TO: 2, HORIZ_LINE_TO: 4, VERT_LINE_TO: 8,
            LINE_TO: 16, CURVE_TO: 32, SMOOTH_CURVE_TO: 64, QUAD_TO: 128,
            SMOOTH_QUAD_TO: 256, ARC: 512,
        };
        var AP = {};
        AP[1] = 0; AP[2] = 2; AP[4] = 1; AP[8] = 1; AP[16] = 2;
        AP[32] = 6; AP[64] = 4; AP[128] = 4; AP[256] = 2; AP[512] = 7;
        var mP = function(e) { return e === " " || e === "\t" || e === "\r" || e === "\n"; };
        var Xv = function(e) { return 48 <= e.charCodeAt(0) && e.charCodeAt(0) <= 57; };

        let modBias = 1;
        function readModBindings(x) {
            return x + modBias + AP[2];
        }
        function Parser() {
            this.curNumber = "";
            this.curCommandType = -1;
            this.curCommandRelative = false;
            this.canParseCommandOrComma = true;
            this.curNumberHasExp = false;
            this.curNumberHasExpDigits = false;
            this.curNumberHasDecimal = false;
            this.curArgs = [];
        }
        Parser.prototype.parse = function(n) {
            for (var r = this, i = arguments.length > 1 && arguments[1] !== void 0 ? arguments[1] : [], a = function(d) {
                i.push(d), r.curArgs.length = 0, r.canParseCommandOrComma = !0;
            }, o = 0; o < n.length; o++) {
                var s = n[o],
                    c = !(this.curCommandType !== Ce.ARC || this.curArgs.length !== 3 && this.curArgs.length !== 4 || this.curNumber.length !== 1 || this.curNumber !== "0" && this.curNumber !== "1"),
                    l = Xv(s) && (this.curNumber === "0" && s === "0" || c);
                if (!Xv(s) || l)
                    if (s !== "e" && s !== "E")
                        if (s !== "-" && s !== "+" || !this.curNumberHasExp || this.curNumberHasExpDigits)
                            if (s !== "." || this.curNumberHasExp || this.curNumberHasDecimal || c) {
                                if (this.curNumber && this.curCommandType !== -1) {
                                    var u = Number(this.curNumber);
                                    if (isNaN(u)) throw new SyntaxError("Invalid number ending at ".concat(o));
                                    if (this.curCommandType === Ce.ARC) {
                                        if (this.curArgs.length === 0 || this.curArgs.length === 1) {
                                            if (0 > u) throw new SyntaxError("Expected positive");
                                        } else if ((this.curArgs.length === 3 || this.curArgs.length === 4) && this.curNumber !== "0" && this.curNumber !== "1") {
                                            throw new SyntaxError("Expected flag");
                                        }
                                    }
                                    this.curArgs.push(u), this.curArgs.length === AP[this.curCommandType] && (
                                        Ce.HORIZ_LINE_TO === this.curCommandType ? a({ type: Ce.HORIZ_LINE_TO, relative: this.curCommandRelative, x: u }) :
                                        Ce.VERT_LINE_TO === this.curCommandType ? a({ type: Ce.VERT_LINE_TO, relative: this.curCommandRelative, y: u }) :
                                        this.curCommandType === Ce.MOVE_TO || this.curCommandType === Ce.LINE_TO || this.curCommandType === Ce.SMOOTH_QUAD_TO ? (
                                            a({ type: this.curCommandType, relative: this.curCommandRelative, x: this.curArgs[0], y: this.curArgs[1] }),
                                            Ce.MOVE_TO === this.curCommandType && (this.curCommandType = Ce.LINE_TO)
                                        ) :
                                        this.curCommandType === Ce.CURVE_TO ? a({ type: Ce.CURVE_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x2: this.curArgs[2], y2: this.curArgs[3], x: this.curArgs[4], y: this.curArgs[5] }) :
                                        this.curCommandType === Ce.SMOOTH_CURVE_TO ? a({ type: Ce.SMOOTH_CURVE_TO, relative: this.curCommandRelative, x2: this.curArgs[0], y2: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.QUAD_TO ? a({ type: Ce.QUAD_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.ARC && a({ type: Ce.ARC, relative: this.curCommandRelative, rX: this.curArgs[0], rY: this.curArgs[1], xRot: this.curArgs[2], lArcFlag: this.curArgs[3], sweepFlag: this.curArgs[4], x: this.curArgs[5], y: this.curArgs[6] })
                                    ), this.curNumber = "", this.curNumberHasExpDigits = !1, this.curNumberHasExp = !1, this.curNumberHasDecimal = !1, this.canParseCommandOrComma = !0;
                                }
                                if (!mP(s))
                                    if (s === "," && this.canParseCommandOrComma) this.canParseCommandOrComma = !1;
                                    else if (s !== "+" && s !== "-" && s !== ".")
                                        if (l) this.curNumber = s, this.curNumberHasDecimal = !1;
                                        else {
                                            if (this.curArgs.length !== 0) throw new SyntaxError("Unterminated");
                                            if (!this.canParseCommandOrComma) throw new SyntaxError("Unexpected");
                                            if (this.canParseCommandOrComma = !1, s !== "z" && s !== "Z")
                                                if (s === "h" || s === "H") this.curCommandType = Ce.HORIZ_LINE_TO, this.curCommandRelative = s === "h";
                                                else if (s === "v" || s === "V") this.curCommandType = Ce.VERT_LINE_TO, this.curCommandRelative = s === "v";
                                                else if (s === "m" || s === "M") this.curCommandType = Ce.MOVE_TO, this.curCommandRelative = s === "m";
                                                else if (s === "l" || s === "L") this.curCommandType = Ce.LINE_TO, this.curCommandRelative = s === "l";
                                                else if (s === "c" || s === "C") this.curCommandType = Ce.CURVE_TO, this.curCommandRelative = s === "c";
                                                else if (s === "s" || s === "S") this.curCommandType = Ce.SMOOTH_CURVE_TO, this.curCommandRelative = s === "s";
                                                else if (s === "q" || s === "Q") this.curCommandType = Ce.QUAD_TO, this.curCommandRelative = s === "q";
                                                else if (s === "t" || s === "T") this.curCommandType = Ce.SMOOTH_QUAD_TO, this.curCommandRelative = s === "t";
                                                else {
                                                    if (s !== "a" && s !== "A") throw new SyntaxError("Unexpected char");
                                                    this.curCommandType = Ce.ARC, this.curCommandRelative = s === "a";
                                                }
                                            else i.push({ type: Ce.CLOSE_PATH }), this.canParseCommandOrComma = !0, this.curCommandType = -1;
                                        }
                                    else this.curNumber = s, this.curNumberHasDecimal = s === ".";
                            } else this.curNumber += s, this.curNumberHasDecimal = !0;
                        else this.curNumber += s;
                    else this.curNumber += s, this.curNumberHasExp = !0;
                else this.curNumber += s, this.curNumberHasExpDigits = this.curNumberHasExp;
            }
            return i;
        };

        const d = "M12.5 3.25C15.1 3.25 18.75 6.4 18.75 10.5S15.2 17.8 11.4 17.8L4.2 17.8Q2.1 14.5 3.5 10.2T9.8 4.1H14.5V9.2A3 3 0 0 1 17 12Z ".repeat(10);
        let total = 0;
        for (let k = 0; k < 5; k++) total += new Parser().parse(d).length;

        let b1 = 0;
        for (let k = 0; k < 50; k++) b1 += readModBindings(k);
        modBias = 10;
        let b2 = 0;
        for (let k = 0; k < 60; k++) b2 += readModBindings(k);

        globalThis.__o25_parse = Parser.prototype.parse;
        globalThis.__o25_read = readModBindings;
        globalThis.__o25_out = `${total}|${b1}|${b2}`;
    "#;

    let run_mod = |tier: TierMode, moving_gc: bool| -> (Context, JsValue) {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        if moving_gc {
            let mut heap_opts = ctx.heap_options_mut();
            heap_opts.move_all = true;
            heap_opts.verify = true;
        }
        let m = boa_core::Module::parse(Source::from_bytes(module_src), None, &mut ctx)
            .expect("parse esm");
        let p = m.load_link_evaluate(&mut ctx);
        ctx.run_jobs().expect("run jobs");
        assert!(
            p.state().as_fulfilled().is_some(),
            "module eval failed: {:?}",
            p.state()
        );
        let out = ctx
            .global_object()
            .get(boa_core::JsString::from("__o25_out"), &mut ctx)
            .expect("__o25_out");
        (ctx, out)
    };

    let (_, expected) = run_mod(TierMode::T0, false);
    let (mut def, got_def) = run_mod(TierMode::Default, false);
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let f = def
        .global_object()
        .get(boa_core::JsString::from("__o25_parse"), &mut def)
        .expect("__o25_parse");
    let fobj = f.as_object().expect("fn obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("fn fb");
    let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
    assert!(
        boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
        "ES module SVGPathDataParser.parse must compile and stay in OSR T2 (flags={flags:#x})"
    );

    let rf = def
        .global_object()
        .get(boa_core::JsString::from("__o25_read"), &mut def)
        .expect("__o25_read");
    let robj = rf.as_object().expect("read fn obj");
    // Under heavy parallel test load on 2-core CI runners, the first background T2 job enqueued
    // before `modBias = 10` may finish only during `wait_bg_compiles_for_test` above and be
    // discarded/deopted due to the invalidated `ValidityCell`. Drive a post-mutation hot call
    // burst and wait once more so steady-state T2 compilation is deterministic.
    let mut rfb = boa_core::object::cell::cell_function_feedback_cell(robj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("read fb");
    if boa_core::vm::feedback::FeedbackVector::optimized_code(rfb).is_none() {
        let v = def
            .eval(Source::from_bytes(
                "(() => { let s = 0; for (let k = 0; k < 120; k++) s += __o25_read(k); return s; })()",
            ))
            .expect("post-mutation readModBindings");
        assert_eq!(
            v.as_number().expect("number") as i64,
            (0..120i64).map(|k| k + 10 + 2).sum::<i64>()
        );
        crate::opt::bg::wait_bg_compiles_for_test(&mut def);
        let rf_after = def
            .global_object()
            .get(boa_core::JsString::from("__o25_read"), &mut def)
            .expect("__o25_read after");
        let robj_after = rf_after.as_object().expect("read fn obj after");
        rfb = boa_core::object::cell::cell_function_feedback_cell(robj_after.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("read fb after");
    }
    assert!(
        boa_core::vm::feedback::FeedbackVector::optimized_code(rfb).is_some(),
        "ES module function reading mutable + immutable module bindings must compile to T2"
    );

    let (_, got_gc) = run_mod(TierMode::Default, true);
    assert_eq!(got_gc, expected);
}

#[test]
fn osr_per_loop_rejection_and_multi_closure_top_ctx_direct_call() {
    // Models `eventBus`: setup loop creates per-iteration closures (OSR-unsupported at loop 1),
    // followed by a hot dispatch loop invoking 255 distinct closures sharing one `OptCode` via
    // `OPT_FAST_TOP_CTX` without falling back, plus an `eval` poisoning safety check.
    let script = r#"
        function runBus() {
            const nodes = [];
            const root = { id: 0, parent: null, cap: null, bub: (e) => { e.hits++; } };
            nodes.push(root);
            for (let i = 1; i < 512; i++) {
                const parent = nodes[(i - 1) >> 1];
                nodes.push({
                    id: i,
                    parent,
                    cap: (i & 3) === 0 ? (e) => { e.hits += 2; } : null,
                    bub: (i & 1) === 0 ? (e) => { e.hits += 1; if (e.stopAt === i) e.stopped = true; } : null,
                });
            }
            let total = 0;
            const path = [];
            for (let r = 0; r < 6000; r++) {
                let cur = nodes[256 + (r & 255)];
                path.length = 0;
                while (cur !== null) {
                    path.push(cur);
                    cur = cur.parent;
                }
                const ev = { hits: 0, stopped: false, stopAt: (r & 15) === 0 ? 3 : -1 };
                for (let i = path.length - 1; i >= 0 && !ev.stopped; i--) {
                    const fn = path[i].cap;
                    if (fn !== null) fn(ev);
                }
                for (let i = 0; i < path.length && !ev.stopped; i++) {
                    const fn = path[i].bub;
                    if (fn !== null) fn(ev);
                }
                total += ev.hits;
            }
            return total;
        }
        globalThis.__bus_fn = runBus;
        const a = runBus();

        // Verify `OPT_FAST_TOP_CTX` respects per-closure `CONTEXT_FLAG_POISONED` via direct eval.
        function makePoisonable(k, doPoison) {
            let x = k;
            const get = () => x;
            if (doPoison) eval("x = k * 100");
            return get;
        }
        const fns = [];
        for (let i = 0; i < 64; i++) fns.push(makePoisonable(i, i === 60));
        function callAll(arr) {
            let s = 0;
            for (let r = 0; r < 80; r++) {
                for (let i = 0; i < arr.length; i++) s += arr[i]();
            }
            return s;
        }
        const b = callAll(fns);
        `${a}|${b}`;
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 eval");

    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::Default);
    ctx.jit_options_mut().t2_sync = true;
    let got = ctx.eval(Source::from_bytes(script)).expect("t2 eval");
    assert_eq!(got, expected);

    let f = ctx
        .global_object()
        .get(boa_core::JsString::from("__bus_fn"), &mut ctx)
        .expect("__bus_fn");
    let fobj = f.as_object().expect("fn obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("fn fb");
    assert!(
        boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
        "second hot loop in runBus must compile via OSR despite setup loop rejection"
    );

    // Moving-GC verification across multi-closure `OPT_FAST_TOP_CTX` direct calls.
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.jit_options_mut().t2_sync = true;
    {
        let mut heap_opts = gc_ctx.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn j7_fast_top_ctx_fast_reg_this_and_string_regexp_direct_paths() {
    let script = r###"
        // 1. Multi-closure OPT_FAST_TOP_CTX (must actually set OPT_FAST_TOP_CTX bit).
        function makeClosures() {
            const list = [];
            for (let i = 0; i < 32; i++) {
                const limit = i + 1;
                const fn = (e) => {
                    e.hits++;
                    if (e.hits >= limit) e.stopped = true;
                };
                list.push(fn);
            }
            return list;
        }
        const closures = makeClosures();
        globalThis.__top_ctx_fn = closures[0];
        let busSum = 0;
        for (let r = 0; r < 120; r++) {
            const ev = { hits: 0, stopped: false };
            for (let i = 0; i < closures.length && !ev.stopped; i++) {
                closures[i](ev);
            }
            busSum += ev.hits;
        }

        // 2. Method using `this` + non-WB StoreField after all guards (eligible for OPT_FAST_REG_THIS).
        class Counter {
            constructor(v) { this.state = v; }
            bump(d) { this.state = (this.state | 0) + (d | 0); return this.state; }
            // Method with StoreField BEFORE a deopt-capable guard (must NOT duplicate side effects).
            bumpThenCheck(other) {
                this.state = (this.state | 0) + 1;
                return other.x + this.state;
            }
        }
        class Alt1 { constructor(v) { this.state = v; } bump(d) { this.state = (this.state | 0) + (d | 0) + 1; return this.state; } }
        class Alt2 { constructor(v) { this.state = v; } bump(d) { this.state = (this.state | 0) + (d | 0) + 2; return this.state; } }
        class Alt3 { constructor(v) { this.state = v; } bump(d) { this.state = (this.state | 0) + (d | 0) + 3; return this.state; } }
        class Alt4 { constructor(v) { this.state = v; } bump(d) { this.state = (this.state | 0) + (d | 0) + 4; return this.state; } }
        globalThis.__bump_fn = Counter.prototype.bump;
        const objs = [new Counter(0), new Alt1(0), new Alt2(0), new Alt3(0), new Alt4(0)];
        let cSum = 0;
        // Megamorphic receiver prevents inlining so `Counter.prototype.bump` compiles
        // standalone to T2 and executes through the `OPT_FAST_REG_THIS` trampoline path.
        for (let i = 0; i < 400; i++) {
            cSum += objs[i % 5].bump(i & 3);
        }
        // Trigger deopt after first StoreField in `bumpThenCheck` by switching `other` shape.
        let deoptSum = 0;
        const good = { x: 10 };
        const diff = { y: 1, x: 20 };
        const c2 = new Counter(0);
        for (let i = 0; i < 120; i++) {
            deoptSum += c2.bumpThenCheck(i === 100 ? diff : good);
        }

        // 3. Direct String.{startsWith, endsWith, slice} + RegExp.exec on HeapStrings & UTF-16.
        const rawDoc = [
            "# Heading One",
            "## Sub heading with **bold** and `code` and [link](https://example.com)",
            "Plain text line with no markers at all",
            "Another *italic* line with emoji 🚀 and `x` end",
            "> quote line",
        ].join("\n");
        const inlineRe = /\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`|\[([^\]]+)\]\(([^)]+)\)/g;
        function parseMini(doc) {
            const lines = doc.split("\n");
            let score = 0;
            for (let i = 0; i < lines.length; i++) {
                const line = lines[i];
                let body = line;
                if (line.startsWith("## ")) {
                    body = line.slice(3);
                    score += 20;
                } else if (line.startsWith("# ")) {
                    body = line.slice(2);
                    score += 10;
                } else if (line.startsWith("> ")) {
                    body = line.slice(2);
                    score += 5;
                }
                if (body.endsWith("end")) score += 7;
                if (body.slice(-3) === "end") score += 3;
                if (body.slice(0) === body) score += 1;
                if (body.slice(10, 2) === "") score += 1;
                inlineRe.lastIndex = 0;
                let m;
                let last = 0;
                while ((m = inlineRe.exec(body)) !== null) {
                    const pre = body.slice(last, m.index);
                    score += pre.length + m[0].length + m.input.length;
                    if (m[1]) score += m[1].length * 2;
                    if (m[2]) score += m[2].length * 3;
                    if (m[3]) score += m[3].length * 5;
                    if (m[4]) score += m[4].length * 7 + m[5].length;
                    last = inlineRe.lastIndex;
                }
            }
            return score;
        }
        let mdSum = 0;
        for (let r = 0; r < 80; r++) mdSum += parseMini(rawDoc);

        `${busSum}|${cSum}|${c2.state}|${deoptSum}|${mdSum}`;
    "###;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 eval");

    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::Default);
    ctx.jit_options_mut().t2_sync = true;
    let got = ctx.eval(Source::from_bytes(script)).expect("t2 eval");
    assert_eq!(got, expected);

    // Assert OPT_FAST_TOP_CTX is actually enabled on the multi-closure function (no deadlock).
    let top_fn = ctx
        .global_object()
        .get(boa_core::JsString::from("__top_ctx_fn"), &mut ctx)
        .expect("__top_ctx_fn")
        .as_object()
        .expect("top fn obj");
    let top_opt = boa_core::object::cell::cell_function_feedback_cell(top_fn.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .and_then(boa_core::vm::feedback::FeedbackVector::optimized_code)
        .expect("top_ctx_fn must compile to T2");
    let top_flags = unsafe { crate::opt::code::OptCode::from_cell(top_opt).fast.flags };
    assert_ne!(
        top_flags & crate::opt::code::OPT_FAST_TOP_CTX,
        0,
        "OPT_FAST_TOP_CTX must be set on single-level captured closures (flags={top_flags:#x})"
    );

    // Assert OPT_FAST_REG + OPT_FAST_REG_THIS is enabled on Counter.prototype.bump.
    let bump_fn = ctx
        .global_object()
        .get(boa_core::JsString::from("__bump_fn"), &mut ctx)
        .expect("__bump_fn")
        .as_object()
        .expect("bump fn obj");
    let bump_opt = boa_core::object::cell::cell_function_feedback_cell(bump_fn.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .and_then(boa_core::vm::feedback::FeedbackVector::optimized_code)
        .expect("bump_fn must compile to T2");
    let bump_flags = unsafe { crate::opt::code::OptCode::from_cell(bump_opt).fast.flags };
    assert_ne!(
        bump_flags & crate::opt::code::OPT_FAST_REG,
        0,
        "OPT_FAST_REG must be set on safe `this`-mutating leaf method (flags={bump_flags:#x})"
    );
    assert_ne!(
        bump_flags & crate::opt::code::OPT_FAST_REG_THIS,
        0,
        "OPT_FAST_REG_THIS must be set on safe `this`-mutating leaf method (flags={bump_flags:#x})"
    );

    // Moving-GC + heap verification stress across all new fast paths.
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.jit_options_mut().t2_sync = true;
    {
        let mut heap_opts = gc_ctx.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn t2_osr_nested_for_of_and_post_deopt_string_proto_fast_path() {
    let script = r###"
        // 1. Nested `for (const [k, v] of map)` inside an outer hot loop (`stateDiff` shape):
        //    must enter OSR cleanly on the outer loop without handler rejection or `needs_fb` spin.
        function runStateDiffMini() {
            const prev = new Map();
            for (let i = 0; i < 400; i++) {
                prev.set("id_" + i, {
                    id: i,
                    group: i % 16,
                    active: (i & 1) === 0,
                    score: (i * 17) % 1000,
                });
            }
            let changed = 0;
            let totalScore = 0;
            for (let round = 0; round < 20; round++) {
                const next = new Map();
                const byGroup = new Array(16);
                for (let g = 0; g < 16; g++) byGroup[g] = 0;
                for (const [k, item] of prev) {
                    let cur = item;
                    if ((item.id + round) % 7 === 0) {
                        cur = {
                            id: item.id,
                            group: item.group,
                            active: !item.active,
                            score: (item.score + round * 3) % 1000,
                        };
                        changed++;
                    }
                    next.set(k, cur);
                    if (cur.active) byGroup[cur.group] += cur.score;
                }
                for (let g = 0; g < 16; g++) totalScore += byGroup[g];
            }
            return changed + totalScore;
        }

        // 2. Function with an unrelated deopt (`deopt_count >= 1`) followed by hot
        //    `String.prototype.startsWith` / `.slice` calls + post-loop `blocks.length` OSR tail.
        function parseAfterDeopt(lines, flip) {
            const blocks = [];
            let bonus = 0;
            if (flip) bonus += flip.x;
            for (let i = 0; i < lines.length; i++) {
                const line = lines[i];
                if (line.length === 0) continue;
                if (line.startsWith("## ")) {
                    blocks.push(line.slice(3));
                } else if (line.startsWith("- ")) {
                    blocks.push(line.slice(2));
                } else {
                    blocks.push(line);
                }
            }
            return blocks.length + bonus;
        }
        const lines = [];
        for (let i = 0; i < 300; i++) {
            lines.push(i % 3 === 0 ? "## Head " + i : (i % 3 === 1 ? "- item " + i : "body " + i));
        }
        let pSum = 0;
        for (let r = 0; r < 12; r++) {
            // Trigger one ShapeMismatch on `flip.x` mid-run to exercise `can_generic_miss` + `string_slot`.
            pSum += parseAfterDeopt(lines, r < 6 ? { x: 1 } : { y: 2, x: 3 });
        }

        `${runStateDiffMini()}|${runStateDiffMini()}|${pSum}`;
    "###;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 eval");

    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::Default);
    ctx.jit_options_mut().t2_sync = true;
    let got = ctx.eval(Source::from_bytes(script)).expect("t2 eval");
    assert_eq!(got, expected);

    // Moving-GC + heap verification across OSR nested `for-of` and post-deopt `TestTypeTag(String)`.
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.jit_options_mut().t2_sync = true;
    {
        let mut heap_opts = gc_ctx.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc eval");
    assert_eq!(got_gc, expected);
}
