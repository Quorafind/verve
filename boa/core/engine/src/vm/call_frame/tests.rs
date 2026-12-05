//! Tests of what a call frame reaches through its callee: the code block, script or module,
//! realm and environments the frame lends from the function. Every scenario runs in the
//! interpreter under both the default heap configuration and `move_all` GC compaction.

use std::fmt::Write;

use crate::{Context, JsValue, NativeFunction, Source, js_string};

/// Shows a value so that what `String()` hides is visible: `-0`, the type of a string or a
/// bigint, the elements of arrays and the properties of objects.
const SHOW: &str = r#"
function show(v) {
  switch (typeof v) {
    case 'number': return Object.is(v, -0) ? '-0' : String(v);
    case 'bigint': return v + 'n';
    case 'string': return JSON.stringify(v);
    case 'symbol': return v.toString();
    case 'function': return 'fn ' + v.name;
    case 'object':
      if (v === null) return 'null';
      if (Array.isArray(v)) return '[' + v.map(show).join(',') + ']';
      return '{' + Object.keys(v).map(k => k + ':' + show(v[k])).join(',') + '}';
    default: return String(v);
  }
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeapMode {
    Default,
    MoveAll,
}

/// A context with `collect()`, which runs the garbage collector, as a global.
fn context_with_collect(mode: HeapMode) -> Context {
    let mut context = Context::default();
    if mode == HeapMode::MoveAll {
        context.heap_options_mut().move_all = true;
    }
    let collect = NativeFunction::from_fn_ptr(|_, _, context| {
        context.collect_gc();
        Ok(JsValue::undefined())
    });
    context
        .register_global_callable(js_string!("collect"), 0, collect)
        .expect("registers");
    context
}

fn format_eval_result(result: crate::JsResult<JsValue>) -> String {
    match result {
        Ok(value) => match value.as_string() {
            Some(string) => string.to_std_string_escaped(),
            None => value.display().to_string(),
        },
        Err(error) => format!("uncaught {error}"),
    }
}

fn run_in(source: &str, mode: HeapMode) -> String {
    let mut context = context_with_collect(mode);
    let script = format!("{SHOW}\n{source}");
    format_eval_result(context.eval(Source::from_bytes(&script)))
}

/// Runs `source` under default GC and `move_all` GC, asserts identical results, and returns it.
#[track_caller]
fn same_across_heap_modes(source: &str) -> String {
    let default_out = run_in(source, HeapMode::Default);
    let move_all_out = run_in(source, HeapMode::MoveAll);
    assert_eq!(
        default_out, move_all_out,
        "move_all differs from default heap mode for:\n{source}"
    );
    default_out
}

/// Runs `source`, drains the job queue, then evaluates `result` under both heap modes.
#[track_caller]
fn same_after_jobs_across_heap_modes(source: &str, result: &str) -> String {
    let run = |mode: HeapMode| {
        let mut context = context_with_collect(mode);
        let script = format!("{SHOW}\n{source}");
        let mut out = match context.eval(Source::from_bytes(&script)) {
            Ok(_) => String::new(),
            Err(error) => format!("uncaught {error}; "),
        };
        if let Err(error) = context.run_jobs() {
            let _ = write!(out, "job error {error}; ");
        }
        match context.eval(Source::from_bytes(result)) {
            Ok(value) => out.push_str(&value.display().to_string()),
            Err(error) => {
                let _ = write!(out, "uncaught {error}");
            }
        }
        out
    };
    let default_out = run(HeapMode::Default);
    let move_all_out = run(HeapMode::MoveAll);
    assert_eq!(
        default_out, move_all_out,
        "move_all differs after jobs for:\n{source}"
    );
    default_out
}

/// Every kind of call, deep and mutual recursion, and the depth at which the limit is hit.
#[test]
fn calls_of_every_kind_match_under_move_all() {
    let out = same_across_heap_modes(
        "function fact(n) { return n <= 1 ? 1 : n * fact(n - 1); }
         function even(n) { return n === 0 ? true : odd(n - 1); }
         function odd(n) { return n === 0 ? false : even(n - 1); }
         function tail(n, acc) { return n === 0 ? acc : tail(n - 1, acc + n); }
         function depth() { let d = 0; function r() { d++; r(); } try { r(); } catch (e) { return e.constructor.name + ':' + d; } }
         class P { constructor(x) { this.x = x; } get() { return this.x; } get g() { return () => this.x; } }
         class Q extends P { get() { return super.get() + 1; } }
         const o = { m() { return this === o; }, get h() { return function () { return this === o; }; } };
         function who(a, b) { return typeof this + a + b; }
         const bnd = who.bind('x', 1);
         const prx = new Proxy(who, { apply(t, th, args) { return 'P' + Reflect.apply(t, th, args); }, construct(t, args) { return { c: args.length }; } });
         const out = [];
         for (let i = 0; i < 40; i++) {
           out.push(fact(10), even(i), odd(i), tail(100, 0), new P(i).get(), new Q(i).get(), new P(i).g(), o.m(), o.h());
           out.push(bnd(i), prx(i, 2), new prx(1, 2).c, Reflect.apply(who, null, [1, 2]), who.call(7, 1, 2), who.apply(undefined, [3, 4]));
         }
         out.push(depth(), depth());
         out.map(show).join(' ')",
    );
    assert!(out.contains("3628800"), "{out}");
    assert!(out.contains("RangeError:"), "{out}");
}

/// Generators move their frame off the stack and back while GC runs between yields.
#[test]
fn moved_generator_frame_survives_collections() {
    let source = "
        function mk(n) { return function* (a) { const t = this; let s = n; for (let i = 0; i < 4; i++) { s += (yield [t === o, arguments.length, s]) || 0; collect(); } return s; }; }
        const o = {};
        const g = mk(100).call(o, 1, 2);
        const log = [];
        for (let i = 0; i < 6; i++) log.push(JSON.stringify(g.next(i)));
        log.join('|')";
    assert_eq!(
        same_across_heap_modes(source),
        "{\"value\":[true,2,100],\"done\":false}|{\"value\":[true,2,101],\"done\":false}|\
         {\"value\":[true,2,103],\"done\":false}|{\"value\":[true,2,106],\"done\":false}|\
         {\"value\":110,\"done\":true}|{\"done\":true}"
    );
}

/// Frames of generators and async functions are moved off the stack and back: `this`, closed-over
/// variables, `arguments` and `new.target` survive any number of suspensions.
#[test]
fn moved_frames_keep_their_function() {
    let out = same_after_jobs_across_heap_modes(
        "function mk(n) { return function* (a) { const t = this; let s = n; for (let i = 0; i < 4; i++) { s += (yield [t === o, arguments.length, s, new.target === undefined]) || 0; } return s; }; }
         const o = {}, g = mk(100).call(o, 1, 2);
         const log = [];
         for (let i = 0; i < 6; i++) log.push(g.next(i));
         async function af(n) { let t = 0; for (let i = 0; i < 3; i++) { t += await Promise.resolve(n + i); } return [t, arguments.length, this === o]; }
         for (let i = 0; i < 20; i++) af.call(o, i, 0).then((v) => log.push(v));
         class A { async m() { await null; return new.target === undefined; } *it() { yield this === a; } }
         const a = new A(); a.m().then((v) => log.push(v)); log.push([...a.it()]);
         globalThis.result = log;
         0",
        "result.map(show).join(' ')",
    );
    assert!(out.contains("value:110,done:true"), "{out}");
    assert!(out.contains("[60,2,true]"), "{out}");
}

/// The collector runs in the middle of calls, between a function's call and its return.
#[test]
fn collections_in_the_middle_of_calls() {
    let source = "
        function garbage(n) { let junk = []; for (let i = 0; i < n; i++) junk.push({ i, s: 'x' + i }); return junk.length; }
        function make(k) { return function inner(a) { collect(); const r = garbage(2000) + a + k; collect(); return r; }; }
        const out = [];
        for (let i = 0; i < 20; i++) {
          out.push(make(i)(1));
          out.push([1, 2].map(make(i)).join());
          out.push((function* () { collect(); yield make(i)(3); })().next().value);
        }
        out.map(show).join(' ')";
    let out = same_across_heap_modes(source);
    assert!(out.contains("2001"), "{out}");
    assert!(out.contains("2022"), "{out}");
}

/// A proxy without a trap leaves itself in the frame's function slot while its target runs;
/// revoking the proxy in the middle of the call leaves the running function referred to by
/// nothing but the call, and its frame must not read what the collector frees. The target is
/// anonymous (a named function expression keeps itself alive through its own binding) and made
/// in a helper.
#[test]
fn a_revoked_proxy_does_not_free_the_running_function() {
    const SETUP: &str = "
        let revoke;
        function setup(target) { const r = Proxy.revocable(target, {}); revoke = r.revoke; return r.proxy; }
        function make() { let x = 41; return function () { revoke(); collect(); collect(); return x + 1; }; }
        function makeCtor() { let x = 41; return function () { revoke(); collect(); collect(); this.v = x + 1; }; }
        function build() { return Function('revoke(); collect(); collect(); return 42'); }
        function buildCtor() { return Function('revoke(); collect(); collect(); this.v = 42'); }
    ";
    for call in [
        "setup(make())()",
        "new (setup(makeCtor()))().v",
        "class B extends (setup(makeCtor())) {} new B().v",
        "[0].map(setup(make())).join()",
        "setup(build())()",
        "new (setup(buildCtor()))().v",
    ] {
        let source = format!("{SETUP} {call}");
        for mode in [HeapMode::Default, HeapMode::MoveAll] {
            for _ in 0..3 {
                assert_eq!(run_in(&source, mode), "42", "{mode:?}: {call}");
            }
        }
    }
}

/// A bound function leaves itself in the function slot as well.
#[test]
fn a_bound_function_runs_its_target() {
    let source = "
        function make() { let x = 41; return function () { collect(); return x + this.d; }; }
        make().bind({ d: 1 })()";
    assert_eq!(same_across_heap_modes(source), "42");
}

/// A function of another realm runs in its own realm, whoever calls it: directly, as a callback
/// of a built-in, as a getter, and when it calls back.
#[test]
fn functions_of_another_realm_run_in_their_own() {
    const OTHER: &str = "
        globalThis.marker = 'B';
        globalThis.read = function (x) { return marker + ':' + (this === undefined ? 'u' : typeof this) + ':' + (Array.isArray([]) ? 'a' : '?') + x; };
        globalThis.arrayOfB = Array;
        globalThis.viaCallback = function (f) { return [1, 2].map(f).join(); };
        globalThis.getterObject = { get g() { return marker; } };
        globalThis.makeGen = function* () { yield marker; yield typeof Array; };
        globalThis.fails = function () { return undefinedVariable; };";
    let mut results = Vec::new();
    for mode in [HeapMode::Default, HeapMode::MoveAll] {
        let mut context = context_with_collect(mode);
        let other = context.create_realm().expect("a second realm");
        let this_realm = context.enter_realm(other);
        context.eval(Source::from_bytes(OTHER)).expect("sets up");
        let global = context.global_object();
        let mut exported = Vec::new();
        for name in [
            "read",
            "arrayOfB",
            "viaCallback",
            "getterObject",
            "makeGen",
            "fails",
        ] {
            exported.push((
                name,
                global
                    .get(js_string!(name), &mut context)
                    .expect("exported"),
            ));
        }
        context.enter_realm(this_realm);
        for (name, value) in exported {
            context
                .global_object()
                .set(js_string!(name), value, true, &mut context)
                .expect("imports");
        }
        let value = context
            .eval(Source::from_bytes(&format!(
                "{SHOW}
                 globalThis.marker = 'A';
                 const out = [];
                 const local = (x) => marker + x;
                 for (let i = 0; i < 30; i++) {{
                   out.push(read(i), read.call(5, i), [i].map(read).join(), viaCallback(read), viaCallback(local), getterObject.g);
                   out.push(arrayOfB === Array, [...makeGen()].join(), Reflect.apply(read, undefined, [i]));
                   try {{ fails(); }} catch (e) {{ out.push(e.name, e.constructor === ReferenceError); }}
                 }}
                 out.map(show).join(' ')"
            )))
            .expect("runs");
        results.push(value.display().to_string());
    }
    assert_eq!(results[0], results[1]);
    assert!(results[0].contains("B:object:a0"), "{}", results[0]);
}

/// `error.stack` through a callback of a built-in and a proxy.
#[test]
fn stacks_through_calls_are_the_same() {
    let source = "
        function c() { return new Error('boom').stack; }
        function b() { return [0].map(function inner() { return c(); })[0]; }
        const p = new Proxy(b, {});
        p()";
    let stack = same_across_heap_modes(source);
    let lines: Vec<&str> = stack.lines().collect();
    assert!(lines[0].ends_with("boom"), "{stack}");
    assert!(lines[1].contains("at c ("), "{stack}");
    assert!(lines[2].contains("at inner ("), "{stack}");
    assert!(lines[3].contains("at map (native)"), "{stack}");
    assert!(lines[4].contains("at b ("), "{stack}");
}

/// `error.stack` and `Error.captureStackTrace` through calls of every kind.
#[test]
fn stacks_through_every_kind_of_call_match_under_move_all() {
    let out = same_across_heap_modes(
        "function c(n) { return new Error('boom ' + n).stack; }
         function b(n) { return [n].map(function inner(x) { return c(x); })[0]; }
         function a(n) { return b(n + 1); }
         function d() { const o = {}; Error.captureStackTrace(o); return o.stack; }
         function e() { const o = {}; Error.captureStackTrace(o, e); return o.stack; }
         class K { constructor() { this.s = new Error('k').stack; } m() { return d(); } }
         function* gen() { yield new Error('gen').stack; yield d(); }
         const out = [];
         for (let i = 0; i < 20; i++) {
           out.push(a(i), d(), e(), new K().s, new K().m(), gen().next().value, [...gen()][1]);
           try { null.x; } catch (x) { out.push(x.stack); }
           out.push((function () { return new Error('bound').stack; }).bind(null)(), Reflect.apply(c, null, [1]));
         }
         out.join('|')",
    );
    assert!(out.contains("at inner"), "{out}");
    assert!(out.contains("at map (native)"), "{out}");
}

/// An interrupt that arrives while nested functions are running stops execution, and the
/// context runs again afterwards.
#[test]
fn interrupts_stop_nested_calls() {
    for mode in [HeapMode::Default, HeapMode::MoveAll] {
        let mut context = context_with_collect(mode);
        let handle = context.interrupt_handle();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            handle.interrupt();
        });
        let result = context.eval(Source::from_bytes(
            "function spin(n) { let i = 0; while (true) { i = (i + 1) | 0; } }
             function middle(n) { return spin(n) + 1; }
             function outer(n) { return middle(n) + 1; }
             outer(1)",
        ));
        stopper.join().expect("the thread ends");
        assert!(result.is_err(), "{mode:?}: the loop stops");
        let value = context
            .eval(Source::from_bytes(
                "function add(a, b) { return a + b; } let t = 0; for (let i = 0; i < 10; i++) t = add(t, i); t",
            ))
            .expect("runs");
        assert_eq!(value.as_number(), Some(45.0), "{mode:?}");
    }
}

/// Deep call chains return the expected values and throw from the same depth under both heap modes.
#[test]
fn deep_call_chains_return_and_throw_consistently() {
    let out = same_across_heap_modes(
        "function down(n) { return n === 0 ? 0 : down(n - 1) + 1; }
         function thrower(n) { if (n === 0) throw new RangeError('bottom'); return thrower(n - 1) + 1; }
         const out = [];
         for (let i = 0; i < 6; i++) {
           out.push(down(10), down(100), down(3000));
           try { thrower(200); } catch (e) { out.push(e.message); }
         }
         out.map(show).join(' ')",
    );
    assert!(out.contains("3000"), "{out}");
    assert!(out.contains("bottom"), "{out}");
}
