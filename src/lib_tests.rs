use super::*;

fn fake_clock() -> (Rc<Cell<f64>>, Runtime) {
    let time = Rc::new(Cell::new(0.));
    let read = Rc::clone(&time);
    (time, Runtime::with_clock(move || read.get()))
}

#[cfg(feature = "node")]
#[test]
fn a_module_exports_through_module_exports_and_reads_a_builtin() {
    let (_, mut rt) = fake_clock();
    let builtin = rt.eval("({ greeting: 'hi' })").unwrap();
    rt.define_builtin("greeter", builtin);
    let exports = rt
        .load_module(
            Path::new("/plugins/a/main.js"),
            "var g = require('greeter'); module.exports = { said: g.greeting + ' ' + typeof __dirname };",
        )
        .unwrap();
    let said = exports
        .as_object()
        .unwrap()
        .get(js_string!("said"), rt.context())
        .unwrap();
    assert_eq!(print(&said), "hi string");
    let missing = rt.load_module(Path::new("/plugins/b/main.js"), "require('nope')");
    assert_eq!(missing.unwrap_err(), "Error: Cannot find module 'nope'");
}

#[test]
fn a_host_that_holds_script_timers_still_runs_the_others() {
    let (time, mut rt) = fake_clock();
    rt.eval(
        "var log = []; setTimeout(() => log.push('timeout'), 10);
         setInterval(() => log.push('interval'), 10);
         if (typeof setImmediate === 'function') setImmediate(() => log.push('immediate'));
         var c = new MessageChannel(); c.port1.onmessage = () => log.push('message');
         c.port2.postMessage(0);",
    )
    .unwrap();
    time.set(50.);
    // Held until 1000: the immediate and the message are due now, the script timers not.
    assert_eq!(rt.next_due_held(Some(1000.)), Some(0.));
    rt.run_due_free();
    assert_eq!(
        print(&rt.eval("log.join(',')").unwrap()),
        if cfg!(feature = "node") {
            "immediate,message"
        } else {
            "message"
        }
    );
    rt.run_due();
    assert_eq!(
        print(&rt.eval("log.join(',')").unwrap()),
        if cfg!(feature = "node") {
            "immediate,message,timeout,interval"
        } else {
            "message,timeout,interval"
        }
    );
}

#[test]
fn only_cross_thread_messaging_prevents_freezing_a_runtime() {
    let (_, mut runtime) = fake_clock();
    runtime
        .eval(
            "globalThis.local = new MessageChannel();
             local.port1.onmessage = () => {};
             local.port2.postMessage('hold until resumed');",
        )
        .expect("local channel");
    assert!(!runtime.has_background_freeze_blockers());

    runtime
        .eval("globalThis.broadcast = new BroadcastChannel('freeze-test');")
        .expect("open broadcast channel");
    assert!(runtime.has_background_freeze_blockers());
    runtime
        .eval("broadcast.close();")
        .expect("close broadcast channel");
    assert!(!runtime.has_background_freeze_blockers());
}

#[test]
fn timers_fire_on_the_hosts_clock_and_clear() {
    let (time, mut rt) = fake_clock();
    rt.eval(
        "var log = []; var t = setTimeout(() => log.push('once'), 100);
         var i = setInterval(() => log.push('tick'), 50);
         setTimeout(() => log.push('never'), 10); clearTimeout(t + 2);",
    )
    .unwrap();
    assert_eq!(rt.next_due(), Some(50.));
    time.set(60.);
    assert_eq!(rt.run_due(), 1);
    time.set(120.);
    rt.run_due();
    rt.eval("clearInterval(i)").unwrap();
    time.set(1000.);
    rt.run_due();
    assert_eq!(print(&rt.eval("log.join(',')").unwrap()), "tick,once,tick");
    assert_eq!(rt.timer_count(), 0);
}

#[test]
fn async_functions_settle_before_the_host_looks_again() {
    let (_, mut rt) = fake_clock();
    rt.eval(
        "var done = []; (async () => { await null; done.push(1); await Promise.resolve(); done.push(2); })();
         queueMicrotask(() => done.push('m'));
         if (typeof process !== 'undefined') process.nextTick(x => done.push(x), 't');",
    )
    .unwrap();
    let expected = if cfg!(feature = "node") {
        "t,1,m,2"
    } else {
        "1,m,2"
    };
    assert_eq!(print(&rt.eval("done.join(',')").unwrap()), expected);
}

#[test]
fn the_console_is_kept_for_the_host() {
    let (_, mut rt) = fake_clock();
    rt.eval("console.log('a', 1, {b: 2}); console.error('bad')")
        .unwrap();
    let lines = rt.take_console();
    assert_eq!(lines[0].level, Level::Log);
    assert!(lines[0].text.starts_with("a 1 "));
    assert_eq!(
        lines[1],
        ConsoleLine {
            level: Level::Error,
            text: "bad".into()
        }
    );
}

#[test]
fn an_error_in_a_timer_is_reported_and_the_loop_goes_on() {
    let (time, mut rt) = fake_clock();
    rt.eval(
        "var n = 0; setTimeout(() => { throw new TypeError('x') }, 1); setTimeout(() => n++, 2);",
    )
    .unwrap();
    time.set(5.);
    assert_eq!(rt.run_due(), 2);
    assert_eq!(print(&rt.eval("n").unwrap()), "1");
    assert!(rt.take_console()[0].text.contains("TypeError: x"));
}
