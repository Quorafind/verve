//! The JIT (`--features jit`): hot code runs compiled, gives what the interpreter gives, and can
//! be switched off — per runtime, and for `verve run` by `VERVE_JIT=0`.
#![cfg(feature = "jit")]

use std::process::Command;

use verve::Runtime;

const VERVE: &str = env!("CARGO_BIN_EXE_verve");

/// A script that does some of everything: numbers, strings, objects, closures, exceptions,
/// generators, promises and timers.
const SCRIPT: &str = r#"
function mix(n) {
  let s = 0, f = 0.5, text = '';
  for (let i = 0; i < n; i++) {
    s = (s + i * 31) | 0;
    f = f * 1.0001 + (i % 7) / 3;
    if (i % 1000 === 0) text += String.fromCharCode(97 + (i / 1000) % 26);
  }
  return [s, f.toFixed(6), text];
}
function* gen(n) { for (let i = 0; i < n; i++) yield i * i; }
class Acc { constructor() { this.total = 0; } add(x) { this.total += x; return this; } }
const acc = new Acc();
for (const v of gen(2000)) acc.add(v);
let caught = [];
for (let i = 0; i < 300; i++) {
  try { if (i % 100 === 99) throw new TypeError('t' + i); } catch (e) { caught.push(e.message); }
}
const result = { mix: mix(200000), total: acc.total, caught };
JSON.stringify(result)
"#;

fn eval(runtime: &mut Runtime) -> String {
    let value = runtime.eval(SCRIPT).expect("the script runs");
    verve::print(&value)
}

#[test]
fn compiled_and_interpreted_runs_agree() {
    let mut interpreted = Runtime::new();
    interpreted.set_jit_enabled(false);
    assert!(!interpreted.jit_enabled());
    // Making a runtime runs some JavaScript, which `VERVE_JIT_THRESHOLD=0` compiles.
    let before = interpreted.jit_stats();
    let expected = eval(&mut interpreted);
    let after = interpreted.jit_stats();
    assert_eq!(
        (after.compiled, after.entries),
        (before.compiled, before.entries)
    );

    let expected_mix = verve::print(&interpreted.eval("mix(10000)").expect("mix runs"));

    for threshold in [0, 50, 1000] {
        let mut compiled = Runtime::new();
        compiled.set_jit_enabled(true);
        compiled.jit_options_mut().threshold = threshold;
        assert_eq!(eval(&mut compiled), expected, "threshold {threshold}");
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while compiled.jit_stats().entries == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
                let value = compiled.eval("mix(10000)").expect("mix runs");
                assert_eq!(verve::print(&value), expected_mix, "threshold {threshold}");
            }
            let stats = compiled.jit_stats();
            assert!(
                stats.compiled >= 1 && stats.entries >= 1,
                "threshold {threshold}: {stats:?}"
            );
        }
    }
}

#[test]
fn switching_off_stops_compiled_code() {
    let mut runtime = Runtime::new();
    runtime.set_jit_enabled(true);
    runtime.jit_options_mut().threshold = 0;
    runtime
        .eval("function f(n) { let s = 0; for (let i = 0; i < n; i++) s += i; return s } f(10)")
        .expect("runs");
    let entries = runtime.jit_stats().entries;
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        assert!(entries > 0);
    }
    runtime.set_jit_enabled(false);
    let value = runtime.eval("f(100)").expect("runs");
    assert_eq!(verve::print(&value), "4950");
    assert_eq!(runtime.jit_stats().entries, entries);
}

#[test]
fn verve_run_obeys_the_environment() {
    let dir = std::env::temp_dir().join(format!("verve-jit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    let script = dir.join("jit.js");
    let source = format!("{SCRIPT};\nconsole.log(JSON.stringify(result))");
    std::fs::write(&script, source).expect("the script is written");
    let run = |vars: &[(&str, &str)]| {
        let mut command = Command::new(VERVE);
        command.arg("run").arg(&script);
        command
            .env_remove("VERVE_JIT")
            .env_remove("VERVE_JIT_THRESHOLD");
        command
            .env_remove("BOA_JIT")
            .env_remove("BOA_JIT_THRESHOLD");
        // A code cache would put compiled code between this test and the JIT it measures.
        command.env("VERVE_CODE_CACHE", "0");
        for (name, value) in vars {
            command.env(name, value);
        }
        let output = command.output().expect("verve runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("UTF-8")
    };
    let off = run(&[("VERVE_JIT", "0")]);
    assert_eq!(run(&[]), off);
    assert_eq!(run(&[("VERVE_JIT_THRESHOLD", "0")]), off);
    assert_eq!(run(&[("VERVE_JIT_BACKGROUND", "0")]), off);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn background_jit_compiles_without_blocking_and_agrees() {
    let mut rt = Runtime::new();
    rt.set_jit_enabled(true);
    rt.jit_options_mut().threshold = 50;
    rt.jit_options_mut().background = true;
    rt.eval(
        "function work(n) { let s = 0; for (let i = 0; i < n; i++) s = (s + i * 3) | 0; return s; }",
    )
    .expect("defines work");
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.jit_stats().entries == 0 && std::time::Instant::now() < deadline {
            let v = rt.eval("work(400)").expect("runs");
            assert_eq!(verve::print(&v), "239400");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let stats = rt.jit_stats();
        assert!(
            stats.compiled >= 1 && stats.entries >= 1,
            "background JIT should compile and enter hot function: {stats:?}"
        );
    } else {
        let v = rt.eval("work(400)").expect("runs");
        assert_eq!(verve::print(&v), "239400");
    }
}

#[test]
fn background_jit_does_not_leak_in_flight_slots_for_one_shot_functions() {
    let mut rt = Runtime::new();
    rt.set_jit_enabled(true);
    rt.jit_options_mut().threshold = 50;
    rt.jit_options_mut().background = true;
    // Trigger more than MAX_IN_FLIGHT (16) one-shot hot functions that are never called again.
    for i in 0..24 {
        let code = format!(
            "function once_{i}(n) {{ let s = 0; for (let k = 0; k < n; k++) s = (s + k + {i}) | 0; return s; }} once_{i}(60);"
        );
        rt.eval(&code).expect("one-shot hot function runs");
    }
    rt.eval(
        "function tail(n) { let s = 0; for (let i = 0; i < n; i++) s = (s + i * 5) | 0; return s; }",
    )
    .expect("defines tail");
    let before = rt.jit_stats().entries;
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.jit_stats().entries == before && std::time::Instant::now() < deadline {
            let v = rt.eval("tail(400)").expect("runs tail");
            assert_eq!(verve::print(&v), "399000");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            rt.jit_stats().entries > before,
            "tail should still compile after unpolled one-shot functions: {:?}",
            rt.jit_stats()
        );
    } else {
        let v = rt.eval("tail(400)").expect("runs tail");
        assert_eq!(verve::print(&v), "399000");
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_compiles_and_interrupts_loop_when_interrupt_handle_is_attached() {
    use verve::boa_engine::Source;
    use verve::boa_engine::error::{EngineError, RuntimeLimitError};

    let mut rt = Runtime::new();
    rt.set_jit_enabled(true);
    let handle = rt.interrupt_handle();
    let before = rt.jit_stats().compiled;

    rt.eval(
        "function spin(forever) {
            let s = 0;
            for (let i = 0; forever || i < 200; i++) {
                s = (s + i) | 0;
            }
            return s;
        }
        let total = 0;
        for (let k = 0; k < 40; k++) total = (total + spin(false)) | 0;
        total",
    )
    .expect("warmup runs");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut compiled_delta = rt.jit_stats().compiled - before;
    while compiled_delta < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
        rt.eval("spin(false)").expect("warmup poll runs");
        compiled_delta = rt.jit_stats().compiled - before;
    }
    assert!(
        compiled_delta >= 2,
        "spin must tier up past T1 into T2 even with an interrupt handle attached (compiled_delta={compiled_delta})"
    );

    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(40));
        handle.interrupt();
    });
    let err = rt
        .context()
        .eval(Source::from_bytes(
            "try { spin(true); } catch (e) { 'caught'; }",
        ))
        .expect_err("T2 endless loop must be interrupted");
    stopper.join().expect("stopper thread joins");
    assert_eq!(
        err.as_engine(),
        Some(&EngineError::RuntimeLimit(RuntimeLimitError::Interrupted))
    );

    let resumed = rt.eval("spin(false)").expect("resumes after interrupt");
    assert_eq!(verve::print(&resumed), "19900");
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_fast_self_recursion_is_interruptible() {
    use verve::boa_engine::Source;
    use verve::boa_engine::error::{EngineError, RuntimeLimitError};

    let mut rt = Runtime::new();
    rt.set_jit_enabled(true);
    let handle = rt.interrupt_handle();
    let before = rt.jit_stats().compiled;

    let warm = rt
        .eval(
            "function fib(n) {
                if (n < 2) return n;
                return (fib(n - 1) + fib(n - 2)) | 0;
            }
            let out = 0;
            for (let i = 0; i < 40; i++) out = fib(15);
            out",
        )
        .expect("fib warmup runs");
    assert_eq!(verve::print(&warm), "610");
    assert!(
        rt.jit_stats().compiled - before >= 2,
        "fib must compile to T2 fast_self with interrupt handle attached"
    );

    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(40));
        handle.interrupt();
    });
    let err = rt
        .context()
        .eval(Source::from_bytes("fib(44)"))
        .expect_err("deep T2 fast_self recursion must be interrupted");
    stopper.join().expect("stopper thread joins");
    assert_eq!(
        err.as_engine(),
        Some(&EngineError::RuntimeLimit(RuntimeLimitError::Interrupted))
    );

    let ok = rt.eval("fib(20)").expect("fib works after interrupt");
    assert_eq!(verve::print(&ok), "6765");
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_direct_callback_and_native_calls_respect_interrupt_and_sample() {
    use verve::boa_engine::Source;
    use verve::boa_engine::error::{EngineError, RuntimeLimitError};

    let mut rt = Runtime::new();
    rt.set_jit_enabled(true);
    let handle = rt.interrupt_handle();
    let sampler = rt.context().sample_handle();
    let profile = rt.context().start_js_profile();

    // Warm both a mutual-recursion pair (T2-to-T2 native trampoline) and a DirectT2Callback.
    let val = rt
        .eval(
            "function a(n) { return n <= 0 ? 1 : b(n - 1); }
             function b(n) { return n <= 0 ? 1 : a(n - 1); }
             function cb(x) {
                 let s = x | 0;
                 for (let i = 0; i < 20; i++) s = (s + i) | 0;
                 return s;
             }
             let arr = [1, 2, 3, 4, 5, 6, 7, 8];
             let sum = 0;
             for (let k = 0; k < 50; k++) {
                 sum += a(12) + arr.map(cb)[0];
             }
             sum",
        )
        .expect("warmup runs");
    assert_eq!(verve::print(&val), "9600");

    // Sample while DirectT2Callback runs a tight loop; then interrupt a spin inside map callback.
    rt.eval(
        "function cbSpin(x) {
            let s = x | 0;
            for (let i = 0; x < 0 || i < 50; i++) s = (s + i) | 0;
            return s;
        }
        let warmArr = [1, 2, 3, 4, 5, 6, 7, 8];
        for (let k = 0; k < 50; k++) warmArr.map(cbSpin);",
    )
    .expect("cbSpin warmup runs");

    let stopper = std::thread::spawn(move || {
        for _ in 0..8 {
            sampler.request();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        handle.interrupt();
    });
    let err = rt
        .context()
        .eval(Source::from_bytes("[-1].map(cbSpin)"))
        .expect_err("DirectT2Callback endless loop must be interrupted");
    stopper.join().expect("stopper thread joins");
    assert_eq!(
        err.as_engine(),
        Some(&EngineError::RuntimeLimit(RuntimeLimitError::Interrupted))
    );
    assert!(
        profile.samples() >= 1,
        "sampler must capture samples during T2 execution"
    );
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_string_indexing_switch_cmp_parse_float_and_char_code_at_match_t0() {
    let script = r#"
        function scan(s, extraIdx) {
            let digits = 0, cmd = 0, punct = 0, ccSum = 0;
            for (let i = 0; i < s.length; i++) {
                const c = s[i];
                ccSum += s.charCodeAt(i);
                if (c >= '0' && c <= '9') {
                    digits++;
                } else if (c === ' ' || c === ',' || c === '.' || c === '-') {
                    punct++;
                } else {
                    switch (c) {
                        case 'M': case 'm': cmd += 1; break;
                        case 'L': case 'l': cmd += 2; break;
                        case 'C': case 'c': cmd += 3; break;
                        case 'Z': case 'z': cmd += 4; break;
                        default: cmd += 5; break;
                    }
                }
            }
            const oob = s[extraIdx];
            const oobCc = s.charCodeAt(extraIdx);
            const fallback = oob ?? 'X';
            return `${digits}:${cmd}:${punct}:${ccSum}:${fallback}:${Number.isNaN(oobCc)}`;
        }

        function parseNums(arr) {
            let acc = 0;
            let negZero = false;
            for (let i = 0; i < arr.length; i++) {
                const v = parseFloat(arr[i]);
                if (Object.is(v, -0)) negZero = true;
                else if (!Number.isNaN(v)) acc += v;
            }
            return `${acc.toFixed(4)}:${negZero}`;
        }

        function cmpStrings(a, b) {
            return (a < b ? 1 : 0) | (a <= b ? 2 : 0) | (a > b ? 4 : 0) | (a >= b ? 8 : 0);
        }

        const seq = 'M10.5,-20.25L30,40C1,2 3,4 5,6z';
        const sliced = ('xxx' + seq + 'yyy').slice(3, 3 + seq.length);
        let rope = '';
        for (let k = 0; k < 20; k++) rope += 'M1,2L3,4z';
        const utf16Ascii = ('M12z\u4e2d').slice(0, 4);
        const utf16Wide = 'M1\u4e2dz';

        const out = [];
        for (let w = 0; w < 45; w++) {
            out.push(scan(seq, seq.length));
        }
        out.push(scan(sliced, -1));
        out.push(scan(rope, 10000));
        out.push(scan(utf16Ascii, 4));
        out.push(scan(utf16Wide, 99));

        const numInputs = [
            '12.5', '  -3.25e1', '\u00a0+42px', '-0', 'Infinity', '-Infinity',
            'NaN', 'abc', 7, -0.0, { toString() { return '1.5'; } },
        ];
        for (let w = 0; w < 45; w++) {
            parseNums(['10.5', '-2.5', '1e2', '0']);
        }
        out.push(parseNums(numInputs));

        let cmpAcc = 0;
        const pairs = [
            ['0', '9'], ['9', '0'], ['5', '5'], ['abc', 'abd'], ['ab', 'abc'],
            ['\u00ff', '\u0100'], ['\u4e2d', 'a'], ['', 'a'],
        ];
        for (let w = 0; w < 45; w++) {
            for (let p = 0; p < pairs.length; p++) {
                cmpAcc += cmpStrings(pairs[p][0], pairs[p][1]);
            }
        }
        out.push(String(cmpAcc));
        out.join('|');
    "#;

    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt.eval(script).expect("T0 eval succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt.eval(script).expect("JIT eval succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
    assert!(
        jit_rt.jit_stats().compiled >= 4,
        "expected hot string/switch/parseFloat helpers to compile to T1/T2: {:?}",
        jit_rt.jit_stats()
    );
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_nested_closure_parent_hops_and_set_name_match_t0() {
    let script = r#"
        (function moduleWrapper() {
            const STEP_A = 3;
            const STEP_B = 7;
            const CONST_OBJ = { bonus: 11 };

            function runParser(str) {
                const out = [];
                let mode = -1;
                let rel = false;
                let acc = 0;

                function flush() {
                    if (mode === -1) return;
                    if (mode === STEP_A) {
                        out.push(rel ? acc + CONST_OBJ.bonus : acc);
                    } else if (mode === STEP_B) {
                        out.push(rel ? acc * 2 : acc + 1);
                    }
                    acc = 0;
                }

                for (let i = 0; i < str.length; i++) {
                    const c = str[i];
                    if (c >= '0' && c <= '9') {
                        acc = acc * 10 + (c.charCodeAt(0) - 48);
                        continue;
                    }
                    flush();
                    switch (c) {
                        case 'a': case 'A': mode = STEP_A; rel = c === 'a'; break;
                        case 'b': case 'B': mode = STEP_B; rel = c === 'b'; break;
                        default: mode = -1; break;
                    }
                }
                flush();
                let sum = 0;
                for (let k = 0; k < out.length; k++) sum += out[k];
                return sum;
            }

            const sample = 'A12b34a5B6A78b9'.repeat(20);
            let total = 0;
            for (let r = 0; r < 35; r++) total += runParser(sample);
            return total;
        })();
    "#;

    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt.eval(script).expect("T0 nested closure eval succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt
        .eval(script)
        .expect("JIT nested closure eval succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_dict_keyed_megamorphic_number_isnan_and_throw_match_t0() {
    let script = r#"
        (function () {
            const table = {};
            table[1] = 10; table[2] = 20; table[4] = 40; table[8] = 80;
            const keys = [1, 2, 4, 8, 99];
            const strs = ["12.5", "-0", " 3.5 ", "", "nope", "0x10", "Infinity", null, true, false, undefined];

            function hotKernel(arr, dict, objects, failAt) {
                let total = 0;
                for (let i = 0; i < arr.length; i++) {
                    if (i === failAt) throw new SyntaxError("boom:" + i);
                    const s = arr[i];
                    const n = Number(s);
                    if (!isNaN(n)) total += n;
                    const k = keys[i % keys.length];
                    const tv = dict[k];
                    if (tv) total += tv;
                    const obj = objects[i % objects.length];
                    obj.acc = (obj.acc || 0) + (s ? 1 : 0);
                    total += obj.acc;
                }
                return total;
            }

            const objs = [
                { a: 1, acc: 0 }, { b: 1, acc: 0 }, { c: 1, acc: 0 },
                { d: 1, acc: 0 }, { e: 1, acc: 0 }, { f: 1, acc: 0 },
            ];
            let sum = 0;
            for (let r = 0; r < 60; r++) {
                sum += hotKernel(strs, table, objs, -1);
            }
            let caught = "";
            try {
                hotKernel(strs, table, objs, 3);
            } catch (e) {
                caught = e.name + ":" + e.message;
            }
            return `${sum}:${Object.is(Number("-0"), -0)}:${caught}`;
        })();
    "#;

    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt.eval(script).expect("T0 eval succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt.eval(script).expect("JIT eval succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_round4_buffer_length_regexp_sfi_url_and_events_match_t0() {
    let script = r#"
        module.exports = (function () {
            const { EventEmitter } = require('events');

            // 1. Buffer.length subclass TypedArrayLength IC + own/prototype override invalidation.
            function readLen(b) { return b.length; }
            const buf = Buffer.alloc(64);
            let blen = 0;
            for (let i = 0; i < 200; i++) blen += readLen(buf);
            const buf2 = Buffer.alloc(32);
            Object.defineProperty(buf2, 'length', { value: 777, configurable: true });
            const ownOverride = readLen(buf2);
            const origBufProtoDesc = Object.getOwnPropertyDescriptor(Buffer.prototype, 'length');
            Object.defineProperty(Buffer.prototype, 'length', { value: 999, configurable: true });
            const protoOverride = readLen(buf);
            if (origBufProtoDesc) Object.defineProperty(Buffer.prototype, 'length', origBufProtoDesc);
            else delete Buffer.prototype.length;
            const restoredLen = readLen(buf);

            // 2. RegExp.exec / RegExp.test / String.startsWith / endsWith / slice across ASCII,
            // UTF-16, long captures (>256B), empty matches, and hasIndices.
            const inlineRe = /\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`/g;
            const lines = [
                '## **bold** and *em* and `code`',
                '- plain line without markup',
                '**' + 'x'.repeat(300) + '**',
                '中文 **加粗** 和 *斜体*',
            ];
            let rxAcc = 0;
            let testAcc = 0;
            for (let r = 0; r < 80; r++) {
                for (let i = 0; i < lines.length; i++) {
                    const line = lines[i];
                    const body = line.startsWith('## ') ? line.slice(3)
                        : line.startsWith('- ') ? line.slice(2) : line;
                    if (body.endsWith('markup')) rxAcc += 1;
                    inlineRe.lastIndex = 0;
                    let m;
                    while ((m = inlineRe.exec(body)) !== null) {
                        rxAcc += m.index + m[0].length + (m[1] ? m[1].length : m[2] ? m[2].length : m[3].length);
                    }
                    inlineRe.lastIndex = 0;
                    while (inlineRe.test(body)) testAcc++;
                }
            }
            const dRe = /(a+)/d;
            const dm = dRe.exec('baaac');
            const hasIdxOk = dm !== null && dm.indices[1][0] === 1 && dm.indices[1][1] === 4;

            // 3. MONOMORPHIC_SFI multi-closure inlining with independent captured slots + mid-flight deopt.
            const closures = [];
            for (let i = 0; i < 16; i++) {
                const factor = i + 1;
                closures.push((box) => {
                    box.sum += factor;
                    if (box.trigger === factor) box.hit = factor;
                    return box.sum;
                });
            }
            function runClosures(fns, box, n) {
                let last = 0;
                for (let k = 0; k < n; k++) {
                    last = fns[k & 15](box);
                }
                return last;
            }
            const box = { sum: 0, trigger: 9, hit: 0 };
            const sfiSum = runClosures(closures, box, 400);
            // Force a shape-mismatch deopt inside an SFI-inlined closure and verify captured `factor`.
            const deoptBox = { extra: 1, sum: 100, trigger: 13, hit: 0 };
            const afterDeopt = runClosures(closures, deoptBox, 16);

            // 4. URL lazy searchParams + inline/heap spill (>4 pairs) + search sync + encoding.
            const u = new URL('https://example.com/p?a=1&b=two%20words&c=3+4');
            const sp = u.searchParams;
            const lazyGet = `${sp.get('a')}|${sp.get('b')}|${sp.get('c')}|${sp.has('b', 'two words')}|${sp.size}|${sp.toString()}`;
            u.search = '?x=10&y=20';
            const afterSearch = `${sp.get('a')}|${sp.get('x')}|${sp.size}`;
            sp.append('z', '30');
            sp.append('w', '40');
            sp.append('v', '50');
            sp.set('x', '99');
            const afterMutate = `${u.search}|${sp.size}|${sp.get('v')}`;
            const sp2 = new URLSearchParams('k1=v1&k2=v2&k3=v3');
            sp2.append('k4', 'v4');
            sp2.append('k5', 'v5');
            sp2.delete('k2');
            const sp2Out = `${sp2.size}|${sp2.toString()}`;

            // 5. EventEmitter dictionary-version IC invalidation on add/remove during emit.
            const ee = new EventEmitter();
            let evCount = 0;
            const l1 = (x) => { evCount += x; };
            const l2 = (x) => { evCount += x * 10; };
            ee.on('tick', l1);
            for (let i = 0; i < 120; i++) ee.emit('tick', 1);
            ee.on('tick', l2);
            for (let i = 0; i < 120; i++) ee.emit('tick', 1);
            ee.off('tick', l1);
            for (let i = 0; i < 120; i++) ee.emit('tick', 1);
            ee.off('tick', l2);
            const emittedAfterOff = ee.emit('tick', 1);

            return JSON.stringify({
                blen, ownOverride, protoOverride, restoredLen,
                rxAcc, testAcc, hasIdxOk,
                sfiSum, hit: box.hit, afterDeopt, deoptHit: deoptBox.hit,
                lazyGet, afterSearch, afterMutate, sp2Out,
                evCount, emittedAfterOff,
            });
        })();
    "#;

    let path = std::env::temp_dir().join(format!("verve-round4-jit-{}.js", std::process::id()));
    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt
        .load_module(&path, script)
        .expect("T0 round4 module succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt
        .load_module(&path, script)
        .expect("JIT round4 module succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_round5_osr_fn_call_poly_sfi_events_url_and_schema_match_t0() {
    let script = r#"
        module.exports = (function () {
            'use strict';
            const { EventEmitter } = require('events');

            // 1. Nested-loop OSR promotion + post-loop tail with `new Ctor()` (`ConstructReg`).
            function Box(v) { this.v = v; }
            function nestedWithTailCtor(outerN, innerN) {
                let acc = 0;
                for (let o = 0; o < outerN; o++) {
                    for (let i = 0; i < innerN; i++) {
                        acc += (o + i) & 7;
                    }
                }
                const b = new Box(acc);
                return 'box:' + b.v + ':ok';
            }
            const osrTailOut = nestedWithTailCtor(80, 120);

            // 2. Function.prototype.call T2 lowering (ordinary, arrow, native, non-callable, override).
            function addWithThis(x, y) { return this.base + x + y; }
            const arrowAdd = (x, y) => x * 2 + y;
            function callHot(fn, self, n) {
                let s = 0;
                for (let i = 0; i < n; i++) s += fn.call(self, i & 7, 1);
                return s;
            }
            const ctxObj = { base: 10 };
            const callOrd = callHot(addWithThis, ctxObj, 200);
            const callArrow = callHot(arrowAdd, null, 200);
            let callNative = 0;
            for (let i = 0; i < 200; i++) callNative += Math.max.call(null, i & 7, 3);
            let nonCallableErr = '';
            try { Function.prototype.call.call(42, null); } catch (e) { nonCallableErr = e.name; }
            const origCall = Function.prototype.call;
            let overrideCount = 0;
            Function.prototype.call = function (thisArg, a, b) {
                overrideCount++;
                return Reflect.apply(this, thisArg, [a, b]) + 100;
            };
            const callAfterOverride = callHot(addWithThis, ctxObj, 5);
            Function.prototype.call = origCall;
            const callRestored = callHot(addWithThis, ctxObj, 10);

            // 3. POLYMORPHIC 2-3 way Call-SFI inlining + 4th-target megamorphic transition + try/catch.
            function makeAdder(k) { return (o) => { o.v += k; }; }
            function makeMul(k) { return (o) => { o.v = o.v * k + 1; }; }
            function makeSub(k) { return (o) => { o.v -= k; }; }
            function makeXor(k) { return (o) => { o.v ^= k; }; }
            const polyFns3 = [makeAdder(3), makeMul(2), makeSub(1)];
            function dispatchPoly(fns, n) {
                const o = { v: 1 };
                for (let i = 0; i < n; i++) fns[i % fns.length](o);
                return o.v;
            }
            const poly3 = dispatchPoly(polyFns3, 180);
            const polyFns4 = [makeAdder(3), makeMul(2), makeSub(1), makeXor(5)];
            const poly4 = dispatchPoly(polyFns4, 180);
            const throwFns = [
                (x) => x + 1,
                (x) => { if (x === 99) throw new Error('boom'); return x + 2; },
            ];
            function dispatchTry(fns, n) {
                let s = 0, caught = 0;
                for (let i = 0; i < n; i++) {
                    try { s += fns[i & 1](i === n - 1 ? 99 : (i & 7)); }
                    catch (e) { if (e.message === 'boom') caught++; }
                }
                return `${s}|${caught}`;
            }
            const polyTry = dispatchTry(throwFns, 120);

            // 4. EventEmitter JS emit fast path (0/1/2/3+ listeners, 0/1/2/3/4 args, explicit undefined,
            // error + errorMonitor, mutation snapshot semantics, emit.length, null receiver).
            const ee = new EventEmitter();
            const emitLen = EventEmitter.prototype.emit.length;
            const nullEmit = EventEmitter.prototype.emit.call(null, 'x');
            const emptyEmit = ee.emit('none', 1);
            let argLog = [];
            const recArgs = function () { argLog.push(arguments.length); };
            ee.on('a', recArgs);
            for (let i = 0; i < 60; i++) ee.emit('a', i);
            argLog.length = 0;
            ee.emit('a');
            ee.emit('a', undefined);
            ee.emit('a', undefined, undefined);
            ee.emit('a', 1, 2, 3);
            ee.on('undefined', function () { argLog.push(100 + arguments.length); });
            ee.emit();
            let snapSum = 0;
            const l2a = (v) => { snapSum += v; ee.off('snap', l2b); };
            const l2b = (v) => { snapSum += v * 10; };
            ee.on('snap', l2a);
            ee.on('snap', l2b);
            ee.emit('snap', 2); // snapshot must still invoke l2b -> +22
            ee.emit('snap', 2); // now only l2a -> +2
            let threeSum = 0;
            ee.on('three', (x, y) => { threeSum += x + y; });
            ee.on('three', (x, y) => { threeSum += x * 2 + y; });
            ee.on('three', (x, y) => { threeSum += x * 3 + y; });
            for (let i = 0; i < 60; i++) ee.emit('three', 1, 2);
            let monSeen = 0, errSeen = 0;
            ee.on(EventEmitter.errorMonitor, () => { monSeen++; });
            ee.on('error', (e) => { if (e.message === 'e1') errSeen++; });
            ee.emit('error', new Error('e1'));

            // 5. FastAsciiUrl + CompactInlineParams (default ports, IPv4, dot-segments, unicode,
            // lazy setter upgrade, 8-pair inline vs 9-pair heap spill, URL.canParse).
            const u1 = new URL('https://Example.COM:443/a/b/c?k1=v1&k2=v2#frag');
            const u1Snap = `${u1.href}|${u1.host}|${u1.port}|${u1.pathname}|${u1.search}|${u1.hash}`;
            u1.pathname = '/x/y';
            const u1After = `${u1.href}|${u1.searchParams.get('k2')}`;
            const u2 = new URL('http://127.0.0.1:80/a/../b/./c?q=1');
            const u2Snap = `${u2.href}|${u2.pathname}|${u2.port}`;
            const u3 = new URL('https://example.com/路径?a=中文');
            const u3Snap = `${u3.pathname}|${u3.searchParams.get('a')}`;
            const canParseRes = `${URL.canParse('https://example.com/ok')}|${URL.canParse('not a url')}`;
            const p8 = new URLSearchParams('a=1&b=2&c=3&d=4&e=5&f=6&g=7');
            p8.set('h', '8');
            const p8Snap = `${p8.size}|${p8.get('h')}|${p8.toString()}`;
            p8.append('i', '9');
            p8.delete('b');
            const p9Snap = `${p8.size}|${p8.get('i')}|${p8.toString()}`;

            // 6. typeof / Array.isArray guard-deopt + revoked Proxy TypeError + schema validation.
            function checkObjAndArr(x) {
                const isObj = typeof x === 'object' && x !== null;
                const isFn = typeof x === 'function';
                const isArr = Array.isArray(x);
                return (isObj ? 1 : 0) | (isFn ? 2 : 0) | (isArr ? 4 : 0);
            }
            let maskSum = 0;
            const samples = [{ a: 1 }, [1, 2], null, 42, 'hi', () => 1];
            for (let i = 0; i < 200; i++) maskSum += checkObjAndArr(samples[i % samples.length]);
            const proxyArr = new Proxy([1, 2], {});
            const proxyMask = checkObjAndArr(proxyArr);
            const rev = Proxy.revocable([1], {});
            rev.revoke();
            let revokedErr = '';
            try { checkObjAndArr(rev.proxy); } catch (e) { revokedErr = e.name; }

            return JSON.stringify({
                osrTailOut,
                callOrd, callArrow, callNative, nonCallableErr,
                overrideCount, callAfterOverride, callRestored,
                poly3, poly4, polyTry,
                emitLen, nullEmit, emptyEmit,
                argLog: argLog.join(','), snapSum, threeSum, monSeen, errSeen,
                u1Snap, u1After, u2Snap, u3Snap, canParseRes, p8Snap, p9Snap,
                maskSum, proxyMask, revokedErr,
            });
        })();
    "#;

    let path = std::env::temp_dir().join(format!("verve-round5-jit-{}.js", std::process::id()));
    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt
        .load_module(&path, script)
        .expect("T0 round5 module succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt
        .load_module(&path, script)
        .expect("JIT round5 module succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_round6_immix_pool_string_slice_url_auth_and_dict_lookup_match_t0() {
    let script = r#"
        module.exports = (function () {
            'use strict';
            const { EventEmitter } = require('events');

            // 1. High-churn object + array allocation across TLAB flushes (tests Immix young pool
            // retention and 2-entry `commit_jit_bump` header-size cache + word-coalesced bitmap).
            function churnAlloc(n) {
                let a = [];
                let sum = 0;
                for (let i = 0; i < n; i++) {
                    const inner = { v: i & 255 };
                    a.push({ i, s: 'k' + (i & 63), n: inner });
                    if (a.length > 500) {
                        sum += a[a.length - 1].n.v + a[0].s.length;
                        a = [];
                    }
                }
                return sum + a.length;
            }
            const churnRes = churnAlloc(6000);

            // 2. Inline TLAB `String.prototype.slice` across Latin-1 StringCell, external JsString,
            // 1-arg / 2-arg, 0/1/2..8/9..256/>256 byte lengths, negative indices, clamping, UTF-16.
            const ascii = 'abcdefghijklmnopqrstuvwxyz0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ';
            const longAscii = 'x'.repeat(300) + 'TAIL';
            const utf16 = '中文测试_Hello_世界!';
            function sliceHot(s, longS, u16) {
                let acc = 0;
                let samples = '';
                for (let i = 0; i < 120; i++) {
                    const a = s.slice(0, 0);          // empty
                    const b = s.slice(5, 6);          // 1-byte perm char
                    const c = s.slice(2, 5);          // 3 bytes (< 8)
                    const d = s.slice(4, 12);         // 8 bytes (exact word)
                    const e = s.slice(3, 14);         // 11 bytes (word + tail)
                    const f = s.slice(10);            // 1-arg to end
                    const g = s.slice(50, 999);       // end > len clamp
                    const h = s.slice(-4);            // negative index fallback
                    const j = s.slice(20, 10);        // start > end empty
                    const k = longS.slice(2, 290);    // > 256B fallback
                    const m = u16.slice(1, 5);        // UTF-16 fallback
                    acc += a.length + b.length + c.length + d.length + e.length
                         + f.length + g.length + h.length + j.length + k.length + m.length;
                    if (i === 119) {
                        samples = [a, b, c, d, e, f, g, h, j, k.slice(-6), m].join('|');
                    }
                }
                return `${acc}::${samples}`;
            }
            const sliceRes = sliceHot(ascii, longAscii, utf16);

            // 3. FastAsciiUrl userinfo (`user:pass@`, `user@`, `user:@`, `:@`, `origin` stripping,
            // lazy setter upgrade) + 6-pair inline -> 7+ heap spill URLSearchParams.
            let urlAcc = 0;
            let authSnap = '';
            for (let i = 0; i < 120; i++) {
                const u = new URL('https://user:pass@example.com:8443/api/v2/items?foo=bar&n=' + i + '#sec');
                urlAcc += u.pathname.length + u.username.length + u.password.length + u.searchParams.get('foo').length;
                if (i === 119) {
                    authSnap = `${u.href}|${u.origin}|${u.username}|${u.password}|${u.host}|${u.hostname}|${u.port}`;
                    u.username = 'bob';
                    authSnap += `|${u.href}`;
                }
            }
            const uOnlyUser = new URL('https://alice@example.com/p');
            const uEmptyPass = new URL('https://alice:@example.com/p');
            const uEmptyBoth = new URL('https://:@example.com/p');
            const authEdges = `${uOnlyUser.username}:${uOnlyUser.password}:${uOnlyUser.origin}|${uEmptyPass.href}|${uEmptyBoth.href}`;

            const p = new URLSearchParams('a=1&b=2&c=3&d=4&e=5');
            p.set('f', '6'); // stays within 6-pair inline storage
            const p6 = `${p.size}|${p.get('a')}|${p.toString()}`;
            p.set('g', '7'); // spills 7th pair to heap
            p.delete('b');
            const p7 = `${p.size}|${p.get('g')}|${p.toString()}`;

            // 4. Tiny-dict (<=4 entries) & hashed-dict (>4 entries) EventEmitter + tombstone + Symbol key.
            const ee = new EventEmitter();
            let s1 = 0, s2 = 0;
            const fnA = (x) => { s1 += x; };
            const fnB = (x) => { s1 += x * 2; };
            ee.on('a', fnA);
            ee.on('b', fnB);
            for (let i = 0; i < 120; i++) { ee.emit('a', 1); ee.emit('b', 2); }
            ee.off('a', fnA); // tombstone in tiny dict
            const afterTomb = ee.emit('a', 1);
            for (let k = 0; k < 8; k++) ee.on('ev' + k, (x) => { s2 += x + k; });
            for (let i = 0; i < 80; i++) ee.emit('ev5', i & 3);
            const kSym = Symbol('secret');
            const symObj = { [kSym]: 42, x: 1 };
            let symSum = 0;
            for (let i = 0; i < 120; i++) symSum += symObj[kSym];

            return JSON.stringify({
                churnRes, sliceRes, urlAcc, authSnap, authEdges, p6, p7,
                s1, s2, afterTomb, symSum,
            });
        })();
    "#;

    let path = std::env::temp_dir().join(format!("verve-round6-jit-{}.js", std::process::id()));
    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt
        .load_module(&path, script)
        .expect("T0 round6 module succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt
        .load_module(&path, script)
        .expect("JIT round6 module succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_round7_for_of_direct_indexof_dict_inline_and_push_tlab_match_t0() {
    let script = r#"
        module.exports = (function () {
            'use strict';
            const { EventEmitter } = require('events');

            // 1. Recursive `for-of` via OPT_FAST_OK native trampoline + generic-iterator deopt +
            // throw-time `IteratorClose` (both custom iterator and invalidated ArrayIterator).
            function sumTree(node) {
                let total = node.v;
                for (const c of node.children) {
                    total += sumTree(c);
                }
                return total;
            }
            function makeTree(depth, seed) {
                if (depth === 0) return { v: seed, children: [] };
                return {
                    v: seed,
                    children: [makeTree(depth - 1, seed + 1), makeTree(depth - 1, seed + 2)],
                };
            }
            const tree = makeTree(5, 1);
            let treeAcc = 0;
            for (let i = 0; i < 80; i++) treeAcc += sumTree(tree);

            let customClosed = 0;
            const customIterable = {
                [Symbol.iterator]() {
                    let k = 0;
                    return {
                        next() {
                            if (k < 3) return { value: { v: ++k, children: [] }, done: false };
                            return { value: undefined, done: true };
                        },
                        return() { customClosed++; return { done: true }; },
                    };
                },
            };
            function sumWithThrow(node, boom) {
                let s = 0;
                for (const c of node.children) {
                    if (boom && c.v === 2) throw new Error('stop_iter');
                    s += c.v;
                }
                return s;
            }
            for (let i = 0; i < 80; i++) sumWithThrow(tree, false);
            const customSum = sumWithThrow({ v: 0, children: customIterable }, false);
            let customErr = '';
            try { sumWithThrow({ v: 0, children: customIterable }, true); }
            catch (e) { customErr = e.message; }

            // Wrap in outer T2 caller to exercise native-trampoline generic-iter deopt + unwind.
            function outerWrap(node, boom) {
                return sumWithThrow(node, boom);
            }
            for (let i = 0; i < 80; i++) outerWrap(tree, false);
            const nestedCustomSum = outerWrap({ v: 0, children: customIterable }, false);
            let nestedCustomErr = '';
            try { outerWrap({ v: 0, children: customIterable }, true); }
            catch (e) { nestedCustomErr = e.message; }

            const arrIterProto = Object.getPrototypeOf([][Symbol.iterator]());
            let arrIterRetCalls = 0;
            arrIterProto.return = function () { arrIterRetCalls++; return { done: true }; };
            let arrThrowMsg = '';
            try {
                outerWrap({ v: 0, children: [{ v: 1 }, { v: 2 }, { v: 3 }] }, true);
            } catch (e) {
                arrThrowMsg = e.message;
            }
            delete arrIterProto.return;

            // 2. `String.prototype.indexOf` & `includes` (inline 1-byte Latin-1, StaticString
            // needle, multi-byte, UTF-16, clamped/negative/NaN pos, empty needle, RegExp arg).
            const url = 'https://example.com:8080/api/v1/items?a=1&b=2&c=3&foo=bar&d=4';
            const u16 = 'prefix_中文_🌍_end';
            function strSearchHot(s, u) {
                let acc = 0;
                for (let i = 0; i < 120; i++) {
                    acc += s.indexOf('&', 38);
                    acc += s.indexOf('z', 0);
                    acc += s.indexOf('items', 0);
                    acc += s.indexOf('items', 40);
                    acc += s.indexOf('', 5);
                    acc += s.indexOf('', 999);
                    acc += s.indexOf('h', -10);
                    acc += s.includes('&', 38) ? 1 : 0;
                    acc += s.includes('items', 10) ? 2 : 0;
                    acc += s.includes('nope') ? 4 : 0;
                    acc += u.indexOf('🌍');
                    acc += u.includes('中文', 5) ? 8 : 0;
                }
                return acc;
            }
            const strSearchAcc = strSearchHot(url, u16);
            const idxRegex = 'a/b/c'.indexOf(/b/);
            let incRegexErr = '';
            try { 'abc'.includes(/b/); } catch (e) { incRegexErr = e.name; }
            const idxNaN = 'abc'.indexOf('b', NaN);
            const idxFloat = 'abc'.indexOf('b', 1.9);

            // 3. Inline small-dictionary `obj[key]` (empty null-proto, 1..4 keys, tombstone,
            // StaticString/Latin1Sequence/HeapString keys, digit key, getter, proto fallback, RC).
            const emptyDict = Object.create(null);
            const smallDict = Object.create(null);
            smallDict.a = 10;
            smallDict.data = 20;
            delete smallDict.a; // tombstone at entry 0
            smallDict.b = 30;
            smallDict['0'] = 40;
            Object.defineProperty(smallDict, 'g', { get() { return 99; } });
            const protoDict = Object.create({ inherited: 777 });
            protoDict.x = 1; protoDict.y = 2; delete protoDict.x;
            const rcDict = Object.create(null);
            rcDict.big = 'ext_'.repeat(80);
            function getKeyHot(o, k) { return o[k]; }
            let dictAcc = 0;
            const dynData = ('da' + 'ta').slice(0);
            const dynB = ('xb').slice(1);
            for (let i = 0; i < 120; i++) {
                dictAcc += (getKeyHot(smallDict, 'b') || 0)
                    + (getKeyHot(smallDict, dynB) || 0)
                    + (getKeyHot(smallDict, 'data') || 0)
                    + (getKeyHot(smallDict, dynData) || 0)
                    + (getKeyHot(smallDict, 'miss') === undefined ? 1 : 0)
                    + (getKeyHot(emptyDict, 'd') === undefined ? 1 : 0);
            }
            const dictEdges = [
                getKeyHot(smallDict, 'a'),
                getKeyHot(smallDict, '0'),
                getKeyHot(smallDict, 'g'),
                getKeyHot(protoDict, 'inherited'),
                getKeyHot(rcDict, 'big').length,
            ].join('|');

            const ee = new EventEmitter();
            let eeSum = 0;
            ee.on('d', (x) => { eeSum += x; });
            ee.on('d', (x) => { eeSum += x * 3; });
            for (let i = 0; i < 120; i++) ee.emit('d', i & 7);

            // 4. TLAB dense array push growth (`0->4->8->...->512`, ElementsKind widening,
            // non-extensible fallback) + 1-byte RegExp capture / slice PermSpace strings.
            function growAndMatch(n) {
                let acc = 0;
                const re = /\*([^*]+)\*/g;
                for (let r = 0; r < n; r++) {
                    const nums = [];
                    for (let i = 0; i < 30; i++) nums.push(i);
                    nums.push(1.5); // PackedInt32 -> PackedNumber
                    nums.push({ v: r }); // PackedNumber -> PackedAny
                    const big = [];
                    for (let i = 0; i < 300; i++) big.push({ i });
                    re.lastIndex = 0;
                    let m;
                    const line = 'x *a* y *bb* z *c*';
                    const toks = [];
                    while ((m = re.exec(line)) !== null) {
                        toks.push({ k: line.slice(m.index, m.index + 1), v: m[1] });
                    }
                    acc += nums.length + big.length + toks.length + toks[0].v.length + toks[0].k.length;
                }
                return acc;
            }
            const growRes = growAndMatch(60);
            const frozen = Object.freeze([1, 2]);
            let frozenErr = '';
            try { frozen.push(3); } catch (e) { frozenErr = e.name; }

            return JSON.stringify({
                treeAcc, customSum, customErr, nestedCustomSum, nestedCustomErr,
                customClosed, arrIterRetCalls, arrThrowMsg,
                strSearchAcc, idxRegex, incRegexErr, idxNaN, idxFloat,
                dictAcc, dictEdges, eeSum, growRes, frozenErr,
            });
        })();
    "#;

    let path = std::env::temp_dir().join(format!("verve-round7-jit-{}.js", std::process::id()));
    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt
        .load_module(&path, script)
        .expect("T0 round7 module succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt
        .load_module(&path, script)
        .expect("JIT round7 module succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_round8_wb_cyclic_sra_tonumber_megapoly_map_and_fastreg_match_t0() {
    let script = r#"
        module.exports = (function () {
            'use strict';

            // 1. Generational write barrier (`old -> old` inline filter + `old -> young` survival
            // across Minor GCs) on both fixed object slots and dense array elements.
            const oldHolder = { a: null, b: null, n: 0 };
            const oldArr = new Array(16);
            const oldTargets = [];
            for (let i = 0; i < 16; i++) {
                oldTargets.push({ id: i + 100, tag: 'old_' + i });
                oldArr[i] = oldTargets[i];
            }
            // Churn nursery allocations to promote `oldHolder`, `oldArr`, and `oldTargets`.
            let churnSink = 0;
            for (let g = 0; g < 8000; g++) {
                const tmp = { x: g, y: g + 1, s: 'tmp_' + (g & 31) };
                churnSink += tmp.x;
            }
            function writeBarrierMix(holder, arr, olds, rounds) {
                let sum = 0;
                for (let r = 0; r < rounds; r++) {
                    // Repeated old -> old writes (filtered inline without C-ABI WB calls).
                    const o1 = olds[r & 15];
                    const o2 = olds[(r + 5) & 15];
                    holder.a = o1;
                    holder.b = o2;
                    arr[r & 15] = o1;
                    sum += holder.a.id + arr[r & 15].id;
                }
                // Immediately follow old -> old writes with old -> young writes (must log `owner`).
                const freshA = { id: 7777, tag: 'young_a' };
                const freshB = { id: 8888, tag: 'young_b' };
                holder.a = freshA;
                arr[3] = freshB;
                // Trigger nursery collections to verify young targets survive via remembered set.
                for (let g = 0; g < 8000; g++) {
                    const junk = { p: g, q: 'junk_' + (g & 15) };
                    sum += junk.p & 1;
                }
                return `${sum}|${holder.a.id}:${holder.a.tag}|${arr[3].id}:${arr[3].tag}`;
            }
            const wbRes = writeBarrierMix(oldHolder, oldArr, oldTargets, 400);

            // 2. Dominated inner-loop SRA (`ev` mutated across inner loops) + `representative_fv`
            // multi-closure SFI feedback sharing + mid-flight deopt materialization.
            function runCyclicSra(extraDeopt) {
                const nodes = [];
                nodes.push({ id: 0, parent: null, cap: null, bub: (e) => { e.hits++; } });
                for (let i = 1; i < 64; i++) {
                    nodes.push({
                        id: i,
                        parent: nodes[(i - 1) >> 1],
                        cap: (i & 3) === 0 ? (e) => { e.hits += 2; } : null,
                        bub: (i & 1) === 0 ? (e) => {
                            e.hits += 1;
                            if (e.stopAt === i) e.stopped = true;
                        } : null,
                    });
                }
                let total = 0;
                const path = [];
                for (let r = 0; r < 1200; r++) {
                    let cur = nodes[32 + (r & 31)];
                    path.length = 0;
                    while (cur !== null) {
                        path.push(cur);
                        cur = cur.parent;
                    }
                    const ev = { hits: 0, stopped: false, stopAt: (r & 7) === 0 ? 4 : -1 };
                    for (let i = path.length - 1; i >= 0 && !ev.stopped; i--) {
                        const fn = path[i].cap;
                        if (fn !== null) fn(ev);
                    }
                    for (let i = 0; i < path.length && !ev.stopped; i++) {
                        const fn = path[i].bub;
                        if (fn !== null) fn(ev);
                    }
                    if (extraDeopt && r === 1199) {
                        ev.extra = 42;
                        total += ev.extra;
                    }
                    total += ev.hits;
                }
                return total;
            }
            const cyclicSraRes = `${runCyclicSra(false)}|${runCyclicSra(true)}`;

            // 3. Inline `ToNumber` (1..=8 digit Latin-1 HeapString + Int32 passthrough + all slow
            // fallbacks) & stateful T2 `RegExp.prototype.replace` + `Latin1StartsWithConst`.
            function toNumHot(arr) {
                let sum = 0;
                let negZeroCount = 0;
                let nanCount = 0;
                for (let r = 0; r < 40; r++) {
                    for (let i = 0; i < arr.length; i++) {
                        const v = Number(arr[i]);
                        if (Number.isNaN(v)) nanCount++;
                        else if (Object.is(v, -0)) negZeroCount++;
                        else sum += v;
                    }
                }
                return `${sum}|${negZeroCount}|${nanCount}`;
            }
            const numInputs = [
                0, 42, '0', '007', '9', '12345', '99999999', '100000000',
                '', '-0', '-1', '+5', ' 42 ', '3.14', '1e3', '0x10', '12a',
                '１２', null, true, false, undefined, { valueOf() { return 17; } },
            ];
            const toNumRes = toNumHot(numInputs);

            const rxLines = Array.from(
                { length: 200 },
                (_, i) => `2026-12-25 INFO worker-${i % 8} processed=${i * 7}`,
            ).join('\n');
            let rxCount = 0;
            const rxReplaced = rxLines.replace(/worker-(\d+) processed=(\d+)/g, (_, w, p) => {
                rxCount += Number(w) + Number(p);
                return `${w}:${p}`;
            });
            function startsHot(xs) {
                let bits = 0;
                for (let r = 0; r < 60; r++) {
                    for (let i = 0; i < xs.length; i++) {
                        const s = xs[i];
                        if (s.startsWith('```')) bits += 1;
                        if (s.startsWith('## ')) bits += 2;
                        if (s.startsWith('abcdefgh')) bits += 4;
                        if (s.startsWith('中文')) bits += 8;
                    }
                }
                return bits;
            }
            const startsRes = startsHot(['```js', '## title', 'abcdefghijk', 'abcdefg', '中文前缀', 'plain']);

            // 4. `OrderedMap::entry()` single-probe insert/update/delete/compaction + locked iter.
            function mapChurn() {
                const m = new Map();
                for (let i = 0; i < 600; i++) m.set('k_' + i, i);
                for (let i = 0; i < 600; i += 3) m.set('k_' + i, i * 2);
                m.set(-0, 111);
                m.set(+0, 222);
                m.set(NaN, 333);
                m.set(NaN, 444);
                let iterSum = 0;
                for (const [k, v] of m) {
                    iterSum += v;
                    if (k === 'k_10') m.delete('k_11');
                    if (k === 'k_12') m.set('k_extra', 555);
                }
                for (let i = 0; i < 450; i++) m.delete('k_' + i);
                return `${m.size}|${m.get(0)}|${m.get(NaN)}|${m.get('k_500')}|${m.get('k_extra')}|${iterSum}`;
            }
            const mapRes = mapChurn();

            // 5. `MegaPoly` 6 subclasses (< 8 deopt-clean) -> dynamic 7..9 subclass expansion +
            // `FastRegExtra::EnvAndThis` CJS closure class 0..1-arg methods.
            const MULTIPLIER = 3;
            class Base {
                constructor(v) { this.val = v; }
                getVal() { return this.val; }
                scaled(k) { return (this.val + k) * MULTIPLIER; }
                compute(x) {
                    let s = this.val + x;
                    for (let i = 0; i < 3; i++) s += i * MULTIPLIER;
                    return s;
                }
            }
            class Sub1 extends Base { constructor(v) { super(v); this.a = 1; } getVal() { return this.val + 1; } }
            class Sub2 extends Base { constructor(v) { super(v); this.b = 2; } getVal() { return this.val + 2; } }
            class Sub3 extends Base { constructor(v) { super(v); this.c = 3; } getVal() { return this.val + 3; } }
            class Sub4 extends Base { constructor(v) { super(v); this.d = 4; } getVal() { return this.val + 4; } }
            class Sub5 extends Base { constructor(v) { super(v); this.e = 5; } getVal() { return this.val + 5; } }
            class Sub6 extends Base { constructor(v) { super(v); this.f = 6; } getVal() { return this.val + 6; } }
            class Sub7 extends Base { constructor(v) { super(v); this.g = 7; } getVal() { return this.val + 7; } }
            class Sub8 extends Base { constructor(v) { super(v); this.h = 8; } getVal() { return this.val + 8; } }
            class Sub9 extends Base { constructor(v) { super(v); this.j = 9; } getVal() { return this.val + 9; } }
            const group6 = [new Sub1(1), new Sub2(2), new Sub3(3), new Sub4(4), new Sub5(5), new Sub6(6)];
            const group9 = [...group6, new Sub7(7), new Sub8(8), new Sub9(9)];
            function runMega(items, rounds) {
                let acc = 0;
                for (let r = 0; r < rounds; r++) {
                    const obj = items[r % items.length];
                    obj.val = obj.val + 1;
                    acc += obj.getVal() + obj.scaled(r & 3) + obj.compute(1);
                }
                return acc;
            }
            const mega6 = runMega(group6, 300);
            const mega9 = runMega(group9, 300);

            return JSON.stringify({
                churnSink: churnSink & 1023,
                wbRes,
                cyclicSraRes,
                toNumRes,
                rxCount,
                rxLen: rxReplaced.length,
                startsRes,
                mapRes,
                mega6,
                mega9,
            });
        })();
    "#;

    let path = std::env::temp_dir().join(format!("verve-round8-jit-{}.js", std::process::id()));
    let mut t0_rt = Runtime::new();
    t0_rt.set_jit_enabled(false);
    let expected = t0_rt
        .load_module(&path, script)
        .expect("T0 round8 module succeeds");

    let mut jit_rt = Runtime::new();
    jit_rt.set_jit_enabled(true);
    let actual = jit_rt
        .load_module(&path, script)
        .expect("JIT round8 module succeeds");
    assert_eq!(verve::print(&actual), verve::print(&expected));
}
