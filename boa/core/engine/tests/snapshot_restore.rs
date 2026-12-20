//! End-to-end equivalence, semantics, multi-realm isolation, and startup benchmark tests for
//! `RealmSnapshot` v2 + `CompiledRealmSnapshot` fast restoration.

#![allow(unused_crate_dependencies)]

use std::rc::Rc;
use std::time::Instant;

use boa_engine::{
    Context, JsObject, Source,
    context::{
        ContextBuilder,
        snapshot::{CompiledRealmSnapshot, RealmSnapshot},
    },
    js_string,
};

#[test]
fn snapshot_restored_context_matches_fresh_context_structurally_and_semantically() {
    // 1. Capture from a fresh Context, serialize to bytes, decode, and compile.
    let mut fresh = Context::default();
    let (snap_fresh, fn_table) = fresh.capture_realm_snapshot();
    let raw_bytes = snap_fresh.to_bytes();
    let decoded = RealmSnapshot::from_bytes(&raw_bytes).expect("v2 snapshot decodes cleanly");
    assert_eq!(decoded, snap_fresh);

    let compiled = Rc::new(
        CompiledRealmSnapshot::compile(&decoded, &fn_table)
            .expect("snapshot compiles into blueprint"),
    );

    // 2. Restore a brand-new Context from the compiled blueprint and verify exact graph parity.
    let mut restored = ContextBuilder::new()
        .snapshot(Rc::clone(&compiled))
        .build()
        .expect("restoring Context from snapshot succeeds");
    let (snap_restored, fn_table_restored) = restored.capture_realm_snapshot();

    let diffs = snap_fresh.diff(&snap_restored);
    assert!(
        diffs.is_empty(),
        "restored realm must match fresh realm identically, diffs: {diffs:?}"
    );
    assert_eq!(fn_table.len(), fn_table_restored.len());

    // Mutating a global binding must be detected cleanly by `diff`.
    fresh
        .register_global_property(
            js_string!("__snapProbe"),
            boa_engine::JsValue::new(123),
            boa_engine::property::Attribute::all(),
        )
        .expect("define probe");
    let (snap_mut, _) = fresh.capture_realm_snapshot();
    assert!(
        !snap_fresh.diff(&snap_mut).is_empty(),
        "diff must detect mutated global bindings"
    );

    // 3. Execute broad ECMAScript built-in, prototype, protector, and invariant checks.
    let result = restored
        .eval(Source::from_bytes(
            r#"
            (function() {
                // Core intrinsics, prototype chains, and exotic prototypes.
                if (Object.getPrototypeOf(Object.prototype) !== null) throw new Error('Object.prototype proto');
                let protoImmutable = false;
                try { Object.setPrototypeOf(Object.prototype, {}); } catch (e) { protoImmutable = e instanceof TypeError; }
                if (!protoImmutable) throw new Error('Object.prototype must be immutable proto');
                if (!Array.isArray(Array.prototype)) throw new Error('Array.prototype must be Array');
                if (typeof Function.prototype !== 'function') throw new Error('Function.prototype callable');
                if (Object.prototype.toString.call(Number.prototype) !== '[object Number]') throw new Error('Number.prototype');
                if (Object.prototype.toString.call(Boolean.prototype) !== '[object Boolean]') throw new Error('Boolean.prototype');
                if (Object.prototype.toString.call(String.prototype) !== '[object String]') throw new Error('String.prototype');

                // Collections, RegExp, TypedArray, JSON, Math, Symbol, BigInt, Iterator helpers.
                const m = new Map([['a', 1], ['b', 2]]);
                const s = new Set([1, 2, 3]);
                const arr = [1, 2, 3].map(x => x * 2);
                const u8 = new Uint8Array([10, 20, 30]);
                const re = /(\w+)-(\d+)/g;
                const match = re.exec('verve-42');
                const iterSum = [1, 2, 3, 4].values().filter(x => x % 2 === 0).map(x => x * 10).reduce((a, b) => a + b, 0);
                const parsed = JSON.parse(JSON.stringify({ ok: true, n: 7 }));
                const bi = BigInt('12345678901234567890') + 1n;

                // Error & Promise microtasks.
                let errOk = false;
                try { JSON.parse('{'); } catch (e) { errOk = e instanceof SyntaxError; }
                let resolved = 0;
                Promise.resolve(21).then(v => { resolved = v * 2; });

                // %ThrowTypeError% must remain non-extensible.
                const tte = Object.getOwnPropertyDescriptor(Function.prototype, 'caller')?.get;
                if (tte && Object.isExtensible(tte)) throw new Error('%ThrowTypeError% must be non-extensible');

                globalThis.__check = () => resolved;
                return [
                    m.get('b'),
                    s.size,
                    arr.join(','),
                    u8[1],
                    match[1],
                    match[2],
                    iterSum,
                    parsed.n,
                    bi.toString(),
                    errOk,
                    Math.imul(6, 7),
                    globalThis === globalThis.globalThis,
                ].join('|');
            })()
            "#,
        ))
        .expect("ECMAScript smoke suite succeeds on restored realm");
    restored.run_jobs().expect("promise jobs drain cleanly");
    let promise_val = restored
        .eval(Source::from_bytes("globalThis.__check()"))
        .expect("check resolved promise");

    assert_eq!(
        result.as_string().map(|s| s.to_std_string_escaped()),
        Some("2|3|2,4,6|20|verve|42|60|7|12345678901234567891|true|42|true".to_owned())
    );
    assert_eq!(promise_val.as_number(), Some(42.0));
}

#[test]
fn snapshot_multi_realm_isolation_and_custom_global_this() {
    let blueprint = CompiledRealmSnapshot::default_realm().expect("default_realm blueprint builds");
    let mut ctx = ContextBuilder::new()
        .snapshot(Rc::clone(&blueprint))
        .build()
        .expect("primary context builds from snapshot");

    // Mutate primary realm's Array.prototype and globalThis.
    ctx.eval(Source::from_bytes(
        "globalThis.tag = 'main'; Array.prototype.__marker = 1;",
    ))
    .expect("mutate main realm");

    // Create an isolated secondary realm with a custom `global_this` proxy-like object.
    let custom_this = JsObject::with_null_proto_in(ctx.heap_mut());
    custom_this
        .set(js_string!("customFlag"), 99, false, &mut ctx)
        .expect("set customFlag");
    let sub_realm = ctx
        .create_realm_from_snapshot(&blueprint, Some(custom_this))
        .expect("secondary realm restores from snapshot");

    let prev = ctx.enter_realm(sub_realm);
    let check = ctx
        .eval(Source::from_bytes(
            "[typeof globalThis.tag, typeof Array.prototype.__marker, globalThis.customFlag, [1,2].map(x => x + 1).join(',')].join('|')",
        ))
        .expect("secondary realm executes cleanly");
    ctx.enter_realm(prev);

    assert_eq!(
        check.as_string().map(|s| s.to_std_string_escaped()),
        Some("undefined|undefined|99|2,3".to_owned())
    );
}

#[test]
fn snapshot_restore_startup_benchmark() {
    // Measure one-time capture & compile cost on a fresh context.
    let mut seed_ctx = Context::default();
    let t_cap = Instant::now();
    let (snap, fn_table) = seed_ctx.capture_realm_snapshot();
    let capture_us = t_cap.elapsed().as_micros();

    let t_comp = Instant::now();
    let blueprint = Rc::new(CompiledRealmSnapshot::compile(&snap, &fn_table).expect("compile"));
    let compile_us = t_comp.elapsed().as_micros();

    const N: u32 = 20;
    let t_fresh_ctx = Instant::now();
    for _ in 0..N {
        let _ctx = Context::default();
    }
    let fresh_ctx_us = t_fresh_ctx.elapsed().as_micros() / u128::from(N);

    let t_snap_ctx = Instant::now();
    for _ in 0..N {
        let _ctx = ContextBuilder::new()
            .snapshot(Rc::clone(&blueprint))
            .build()
            .expect("snapshot restore");
    }
    let snap_ctx_us = t_snap_ctx.elapsed().as_micros() / u128::from(N);

    // Measure same-Context multi-realm creation (excludes Heap/RootShape allocation).
    let mut host_ctx = Context::default();
    let t_fresh_realm = Instant::now();
    for _ in 0..N {
        let _r = host_ctx.create_realm().expect("fresh realm");
    }
    let fresh_realm_us = t_fresh_realm.elapsed().as_micros() / u128::from(N);

    let mut host_ctx2 = Context::default();
    let t_snap_realm = Instant::now();
    for _ in 0..N {
        let _r = host_ctx2
            .create_realm_from_snapshot(&blueprint, None)
            .expect("snapshot realm");
    }
    let snap_realm_us = t_snap_realm.elapsed().as_micros() / u128::from(N);

    eprintln!(
        "snapshot-bench (avg over {N}): capture_us={capture_us} compile_us={compile_us} | \
         ctx: fresh_us={fresh_ctx_us} snap_us={snap_ctx_us} | \
         realm: fresh_us={fresh_realm_us} snap_us={snap_realm_us} | \
         blueprint={blueprint:?}"
    );
}
