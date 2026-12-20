//! The globals of a fresh realm: timers, `queueMicrotask`, the console, and what each web and
//! Node module installs.

use std::sync::OnceLock;

#[cfg(feature = "wasm")]
use crate::wasm;
use crate::{
    Level, clear_timer_native, console_group, console_label, console_line, console_time, crypto,
    dom_events, encoding, fetch, indexeddb, intl, log, messaging, microtask, navigator, origin,
    process, set_timer, shared, streams, url, url_pattern, web, worker, zlib,
};
use boa_engine::{
    Context, JsNativeError, JsResult, JsString, JsValue, NativeFunction, js_string,
    object::ObjectInitializer, property::Attribute,
};

pub(super) fn trace_init_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("VERVE_TRACE_INIT").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

pub(super) fn install(context: &mut Context) -> JsResult<()> {
    let trace = trace_init_enabled();
    let t0 = trace.then(web_time::Instant::now);
    let global = context.global_object();
    context.register_global_property(js_string!("global"), global.clone(), Attribute::all())?;

    // Timers.
    let functions: [(
        &str,
        usize,
        boa_engine::native_function::NativeFunctionPointer,
    ); 6] = [
        ("setTimeout", 2, |_, args, context| {
            set_timer(args, false, true, context)
        }),
        ("setInterval", 2, |_, args, context| {
            set_timer(args, true, true, context)
        }),
        ("setImmediate", 1, |_, args, context| {
            let mut with_zero = vec![args.first().cloned().unwrap_or_default(), 0.into()];
            with_zero.extend(args.iter().skip(1).cloned());
            set_timer(&with_zero, false, false, context)
        }),
        ("clearTimeout", 1, clear_timer_native),
        ("clearInterval", 1, clear_timer_native),
        ("clearImmediate", 1, clear_timer_native),
    ];
    for (name, length, function) in functions {
        context.register_global_callable(
            JsString::from(name),
            length,
            NativeFunction::from_fn_ptr(function),
        )?;
    }
    context.register_global_callable(
        js_string!("queueMicrotask"),
        1,
        NativeFunction::from_fn_ptr(|_, args, context| {
            let callback = args.first().cloned().unwrap_or_default();
            if !callback.is_callable() {
                return Err(JsNativeError::typ()
                    .with_message("queueMicrotask: callback is not a function")
                    .into());
            }
            microtask(context, callback, Vec::new());
            Ok(JsValue::undefined())
        }),
    )?;

    // The console.
    let mut console = ObjectInitializer::new(context);
    let levels: [(&str, boa_engine::native_function::NativeFunctionPointer); 6] = [
        ("log", |_, args, context| log(Level::Log, args, context)),
        ("info", |_, args, context| log(Level::Info, args, context)),
        ("warn", |_, args, context| log(Level::Warn, args, context)),
        ("error", |_, args, context| log(Level::Error, args, context)),
        ("debug", |_, args, context| log(Level::Debug, args, context)),
        ("trace", |_, args, context| log(Level::Debug, args, context)),
    ];
    for (name, function) in levels {
        console.function(
            NativeFunction::from_fn_ptr(function),
            JsString::from(name),
            0,
        );
    }
    let more: [(&str, boa_engine::native_function::NativeFunctionPointer); 12] = [
        ("dir", |_, args, context| {
            log(Level::Log, &args[..args.len().min(1)], context)
        }),
        ("table", |_, args, context| log(Level::Log, args, context)),
        ("assert", |_, args, context| {
            if args.first().is_some_and(JsValue::to_boolean) {
                return Ok(JsValue::undefined());
            }
            let mut rest = vec![JsValue::from(js_string!("Assertion failed:"))];
            rest.extend(args.iter().skip(1).cloned());
            log(Level::Error, &rest, context)
        }),
        ("time", |_, args, context| {
            let label = console_label(args, context)?;
            let state = shared(context);
            let now = (state.clock)();
            state.console_timers.borrow_mut().insert(label, now);
            Ok(JsValue::undefined())
        }),
        ("timeLog", |_, args, context| {
            console_time(args, context, false)
        }),
        ("timeEnd", |_, args, context| {
            console_time(args, context, true)
        }),
        ("count", |_, args, context| {
            let label = console_label(args, context)?;
            let count = {
                let state = shared(context);
                let mut counts = state.console_counts.borrow_mut();
                let count = counts.entry(label.clone()).or_default();
                *count += 1;
                *count
            };
            console_line(context, Level::Log, format!("{label}: {count}"));
            Ok(JsValue::undefined())
        }),
        ("countReset", |_, args, context| {
            let label = console_label(args, context)?;
            shared(context).console_counts.borrow_mut().remove(&label);
            Ok(JsValue::undefined())
        }),
        ("group", |_, args, context| console_group(args, context)),
        ("groupCollapsed", |_, args, context| {
            console_group(args, context)
        }),
        ("groupEnd", |_, _, context| {
            let state = shared(context);
            state
                .console_depth
                .set(state.console_depth.get().saturating_sub(1));
            Ok(JsValue::undefined())
        }),
        ("clear", |_, _, _| Ok(JsValue::undefined())),
    ];
    for (name, function) in more {
        console.function(
            NativeFunction::from_fn_ptr(function),
            JsString::from(name),
            0,
        );
    }
    let console = console.build();
    context.register_global_property(
        js_string!("console"),
        console,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;

    // Node's own modules, which Electron gives a desktop plugin, are made when first required;
    // `process` is a global too, and an `EventEmitter`.
    type ModuleInstaller = fn(&mut Context) -> JsResult<()>;
    let installers: &[(&str, ModuleInstaller)] = &[
        ("intl", intl::install),
        ("encoding", encoding::install),
        ("url", url::install),
        ("origin", origin::install),
        ("url_pattern", url_pattern::install),
        ("web", web::install),
        ("crypto", crypto::install),
        ("streams", streams::install),
        ("fetch", fetch::install),
        ("zlib", zlib::install),
        ("dom_events", dom_events::install),
        ("messaging", messaging::install),
        ("navigator", navigator::install),
        ("worker", worker::install),
        ("indexeddb", indexeddb::install),
        #[cfg(feature = "wasm")]
        ("wasm", wasm::install),
        ("process", process::install),
    ];

    if !trace {
        for &(_, install) in installers {
            install(context)?;
        }
        return Ok(());
    }

    let mut line = format!(
        "verve-init globals core_us={}",
        t0.map_or(0, |t| t.elapsed().as_micros())
    );
    for &(name, install) in installers {
        let s = web_time::Instant::now();
        install(context)?;
        let _ = std::fmt::Write::write_fmt(
            &mut line,
            format_args!(" {name}={}", s.elapsed().as_micros()),
        );
    }
    eprintln!(
        "{line} total_us={}",
        t0.map_or(0, |t| t.elapsed().as_micros())
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::Runtime;

    #[test]
    fn heavy_host_globals_are_lazy_until_first_access() {
        let mut rt = Runtime::new();
        // Before touching Intl / crypto / indexedDB / WebAssembly, their global descriptors
        // should still be accessor properties (lazy getters) rather than eagerly built objects.
        for name in [
            "Intl",
            "crypto",
            "Crypto",
            "SubtleCrypto",
            "indexedDB",
            "IDBFactory",
        ] {
            let desc_kind = rt
                .eval(&format!(
                    "(() => {{ const d = Object.getOwnPropertyDescriptor(globalThis, '{name}'); return typeof d?.get === 'function' ? 'lazy' : 'eager'; }})()"
                ))
                .expect("descriptor check")
                .as_string()
                .expect("string")
                .to_std_string_escaped();
            assert_eq!(desc_kind, "lazy", "{name} should start as a lazy getter");
        }
        #[cfg(feature = "wasm")]
        {
            let desc_kind = rt
                .eval("typeof Object.getOwnPropertyDescriptor(globalThis, 'WebAssembly')?.get")
                .expect("wasm descriptor")
                .as_string()
                .expect("string")
                .to_std_string_escaped();
            assert_eq!(
                desc_kind, "function",
                "WebAssembly should start as a lazy getter"
            );
        }

        // Before reading them, none of the heavy globals are materialised in `lazy_values`.
        {
            let state = crate::shared(rt.context());
            let values = state.lazy_values.borrow();
            for name in [
                "Intl",
                "crypto",
                "Crypto",
                "SubtleCrypto",
                "indexedDB",
                "IDBFactory",
            ] {
                assert!(
                    !values.contains_key(name),
                    "{name} should not be materialised before first read"
                );
            }
        }
        // `process.env` and `process.report` should also start as lazy accessors on `process`.
        let lazy_proc = rt
            .eval(
                "typeof Object.getOwnPropertyDescriptor(process, 'env')?.get === 'function' \
                 && typeof Object.getOwnPropertyDescriptor(process, 'report')?.get === 'function'",
            )
            .expect("process lazy descriptors")
            .to_boolean();
        assert!(
            lazy_proc,
            "process.env and process.report should start lazy"
        );

        // First access materialises each global once and caches the exact same object identity.
        let ok = rt
            .eval(
                "typeof Intl.NumberFormat === 'function' \
                 && Intl === Intl \
                 && typeof crypto.randomUUID() === 'string' \
                 && crypto === crypto \
                 && typeof indexedDB.open === 'function' \
                 && indexedDB === indexedDB \
                 && typeof process.env === 'object' \
                 && typeof Object.getOwnPropertyDescriptor(process, 'env').value === 'object' \
                 && typeof process.report.getReport === 'function' \
                 && process.report === process.report \
                 && typeof Object.getOwnPropertyDescriptor(process, 'report').value === 'object'",
            )
            .expect("materialised globals")
            .to_boolean();
        assert!(
            ok,
            "lazy globals should materialise and preserve identity on first read"
        );
        {
            let state = crate::shared(rt.context());
            let values = state.lazy_values.borrow();
            for name in ["Intl", "crypto", "indexedDB"] {
                assert!(
                    values.contains_key(name),
                    "{name} should be cached in lazy_values after first read"
                );
            }
        }
    }

    #[test]
    fn warmed_realm_snapshot_restores_runtime_worlds_and_vm_contexts() {
        crate::warm_realm_snapshot().expect("warm_realm_snapshot succeeds");
        let mut rt = Runtime::new();
        let w1 = rt.create_world().expect("world restored from snapshot");
        let prev = rt.enter_world(w1);
        let world_ok = rt
            .eval(
                "[1, 2, 3].map(x => x * 10).join(',') === '10,20,30' \
                 && Buffer.from('hi').toString('hex') === '6869' \
                 && typeof process.stdout.write === 'function'",
            )
            .expect("world eval")
            .to_boolean();
        rt.enter_world(prev);
        assert!(world_ok);

        // Verify `vm.createContext` (Proxy global object) restores cleanly from snapshot too.
        let vm_mod = crate::modules::node_module(rt.context(), "vm").expect("load vm module");
        crate::native::define_global(rt.context(), "__vm", vm_mod).expect("expose vm");
        let vm_ok = rt
            .eval(
                "const sb = { x: 21 }; \
                 __vm.createContext(sb); \
                 __vm.runInContext('x = x * 2; [1,2].map(n => n + x).join(\",\")', sb) === '43,44' \
                 && sb.x === 42",
            )
            .expect("vm context from snapshot")
            .to_boolean();
        assert!(vm_ok);
    }

    #[test]
    fn trim_idle_memory_reclaims_garbage_and_drains_free_pools() {
        let mut rt = Runtime::new();
        rt.eval("let junk = []; for (let i = 0; i < 40000; i++) junk.push({ a: i, b: 'x' + i }); junk = null;")
            .expect("allocate garbage");
        let before = rt.heap_stats().immix_blocks;
        rt.trim_idle_memory();
        let after = rt.heap_stats().immix_blocks;
        assert!(
            after < before,
            "trim_idle_memory should shrink immix_blocks after reclaiming garbage: before={before}, after={after}"
        );
    }
}
