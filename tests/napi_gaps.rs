//! Integration tests for the remaining N-API ecosystem gaps:
//! `WeakRef`/`FinalizationRegistry`, CJS native filenames, `worker_threads.Worker` with
//! `SharedArrayBuffer`, `async_hooks`, `process.nextTick` ordering, `domain`, `process.report`,
//! and non-enumerable `globalThis.console`.

use std::time::{Duration, Instant};

use verve::{Permissions, Runtime};

fn pump_workers_until(rt: &mut Runtime, expr: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        rt.run_due();
        rt.run_workers();
        rt.run_microtasks();
        if verve::print(&rt.eval(expr).unwrap()) == "true" {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {expr}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn weak_ref_clears_across_turns_and_finalization_registry_runs() {
    let mut rt = Runtime::new();
    rt.eval(
        r#"
        globalThis.cleaned = [];
        globalThis.fr = new FinalizationRegistry((held) => cleaned.push(held));
        let obj = { tag: 'ephemeral' };
        globalThis.wr = new WeakRef(obj);
        fr.register(obj, 'token-1');
        globalThis.sameTurnAlive = wr.deref() !== undefined;
        obj = null;
        "#,
    )
    .unwrap();
    rt.run_microtasks();
    // After the microtask checkpoint, kept objects are cleared so GC can collect `obj`.
    verve::boa_gc::force_collect();
    rt.run_microtasks();
    assert_eq!(
        verve::print(
            &rt.eval("[sameTurnAlive, wr.deref() === undefined, cleaned.join(',')].join('|')")
                .unwrap()
        ),
        "true|true|token-1"
    );
}

#[test]
fn cjs_call_site_filename_is_native_path_not_file_url() {
    let dir = std::env::temp_dir().join(format!("verve-cjs-fname-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("probe.js");
    std::fs::write(
        &entry,
        r#"
        const util = require('util');
        const sites = util.getCallSites();
        const first = sites.find(s => s.scriptName && s.scriptName.endsWith('probe.js'));
        globalThis.check = [
            Boolean(first),
            first ? first.scriptName === __filename : false,
            first ? !first.scriptName.startsWith('file://') : false,
        ].join('|');
        "#,
    )
    .unwrap();
    let mut rt = Runtime::new();
    rt.set_permissions(Permissions::all());
    rt.load_module(&entry, &std::fs::read_to_string(&entry).unwrap())
        .unwrap();
    assert_eq!(
        verve::print(&rt.eval("globalThis.check").unwrap()),
        "true|true|true"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn worker_threads_supports_eval_sab_messages_exit_and_terminate() {
    let mut rt = Runtime::new();
    rt.set_permissions(Permissions::all());
    rt.set_worker_permissions(Permissions::all());
    rt.load_module(
        &std::env::temp_dir().join("worker-threads-test.js"),
        r#"
        const { Worker } = require('worker_threads');
        const sab = new SharedArrayBuffer(4);
        const view = new Int32Array(sab);
        globalThis.results = [];
        globalThis.done = false;
        const w = new Worker(
            `const { parentPort, workerData, isMainThread, threadId } = require('worker_threads');
             const arr = new Int32Array(workerData.sab);
             Atomics.store(arr, 0, 77);
             parentPort.on('message', (msg) => {
               parentPort.postMessage({ echo: msg, isMainThread, hasId: threadId > 0 });
               process.exit(5);
             });`,
            { eval: true, workerData: { sab } }
        );
        w.on('message', (m) => {
            results.push(`${m.echo}|${m.isMainThread}|${m.hasId}|${Atomics.load(view, 0)}`);
        });
        w.on('exit', (code) => {
            results.push(`exit:${code}`);
            const w2 = new Worker('while (true) {}', { eval: true });
            w2.on('online', () => {
                w2.terminate().then((tc) => {
                    results.push(`term:${tc}`);
                    globalThis.done = true;
                });
            });
        });
        w.postMessage('ping');
        "#,
    )
    .unwrap();
    pump_workers_until(&mut rt, "globalThis.done === true", Duration::from_secs(10));
    assert_eq!(
        verve::print(&rt.eval("results.join(',')").unwrap()),
        "ping|false|true|77,exit:5,term:1"
    );
}

#[test]
fn async_hooks_domain_next_tick_and_report_work() {
    let mut rt = Runtime::new();
    rt.set_permissions(Permissions::all());
    rt.load_module(
        &std::env::temp_dir().join("hooks-domain-test.js"),
        r#"
        const async_hooks = require('async_hooks');
        const domain = require('domain');

        // async_hooks AsyncResource lifecycle
        globalThis.events = [];
        globalThis.hook = async_hooks.createHook({
            init(id, type) { events.push(`init:${type}:${id > 0}`); },
            before(id) { events.push(`before:${id === async_hooks.executionAsyncId()}`); },
            after(id) { events.push(`after:${id === async_hooks.executionAsyncId()}`); },
            destroy(id) { events.push(`destroy:${id > 0}`); },
        }).enable();
        const res = new async_hooks.AsyncResource('TestRes');
        globalThis.hookRes = res.runInAsyncScope(() => {
            events.push(`res:${async_hooks.executionAsyncResource() === res}`);
            return 99;
        });
        res.emitDestroy();

        // process.nextTick runs before Promise microtasks
        globalThis.order = [];
        Promise.resolve().then(() => order.push('promise'));
        process.nextTick(() => order.push('nextTick'));

        // domain error capture (run + bind)
        const d = domain.create();
        let caught = null;
        d.on('error', (e) => { caught = e.message; });
        const ran = d.run(() => process.domain === d);
        const bound = d.bind(() => {
            if (process.domain !== d) throw new Error('missing domain');
            throw new Error('boom-domain');
        });
        bound();
        globalThis.domainOut = `${ran}|${caught}|${process.domain === null}`;

        // process.report + console non-enumerable
        const rep = process.report.getReport();
        const consoleDesc = Object.getOwnPropertyDescriptor(globalThis, 'console');
        globalThis.metaOut = [
            rep.header.reportVersion,
            rep.header.nodejsVersion === process.version,
            consoleDesc.enumerable,
        ].join('|');
        "#,
    )
    .unwrap();
    rt.run_due();
    rt.run_microtasks();
    assert_eq!(
        verve::print(
            &rt.eval("hook.disable(); hookRes + '|' + events.join(',')")
                .unwrap()
        ),
        "99|init:TestRes:true,before:true,res:true,after:true,destroy:true"
    );
    assert_eq!(
        verve::print(&rt.eval("order.join(',')").unwrap()),
        "nextTick,promise"
    );
    assert_eq!(
        verve::print(&rt.eval("globalThis.domainOut").unwrap()),
        "true|boom-domain|true"
    );
    assert_eq!(
        verve::print(&rt.eval("globalThis.metaOut").unwrap()),
        "5|true|false"
    );
}
