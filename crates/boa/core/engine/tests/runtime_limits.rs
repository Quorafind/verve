//! Integration tests for optional `RuntimeLimits::heap_size_limit` guardrails.

#![allow(unused_crate_dependencies)]

use std::rc::Rc;

use boa_engine::{Context, Source, context::HostHooks};

#[test]
fn heap_size_limit_rejects_unbounded_retention() {
    let mut ctx = Context::default();
    let baseline = ctx.heap().stats().live_bytes;
    // Allow 2 MiB above the freshly initialized realm baseline.
    ctx.runtime_limits_mut()
        .set_heap_size_limit(Some(baseline.saturating_add(2 * 1024 * 1024)));

    let err = ctx
        .eval(Source::from_bytes(
            r#"
            const keep = [];
            for (let i = 0; i < 200000; i++) {
                keep.push({ a: i, b: i + 1, c: "payload-" + i });
            }
            "#,
        ))
        .expect_err("retaining >2 MiB must hit heap_size_limit");

    assert!(
        err.to_string().contains("Heap memory limit exceeded"),
        "unexpected error: {err}"
    );
}

#[test]
fn heap_size_limit_reclaims_garbage_before_throwing() {
    let mut ctx = Context::default();
    let baseline = ctx.heap().stats().live_bytes;
    ctx.runtime_limits_mut()
        .set_heap_size_limit(Some(baseline.saturating_add(4 * 1024 * 1024)));

    let val = ctx
        .eval(Source::from_bytes(
            r#"
            let sum = 0;
            for (let i = 0; i < 50000; i++) {
                const tmp = { x: i, y: "short-" + i };
                sum += tmp.x;
            }
            sum
            "#,
        ))
        .expect("reclaimable garbage must be collected before throwing");

    assert_eq!(val.as_number(), Some(1_249_975_000.0));
}

#[test]
fn oversized_buffer_reservations_are_catchable_before_allocation() {
    let mut ctx = Context::default();
    let limit = ctx.heap().stats().live_bytes + 4 * 1024 * 1024;
    ctx.runtime_limits_mut().set_heap_size_limit(Some(limit));

    for allocation in [
        "new ArrayBuffer(n)",
        "new Uint8Array(n)",
        "new SharedArrayBuffer(n)",
        "new ArrayBuffer(1, {maxByteLength: n})",
        "new SharedArrayBuffer(1, {maxByteLength: n})",
    ] {
        let script = format!(
            r#"(() => {{
                const n = {};
                try {{ {allocation}; return false; }}
                catch (err) {{
                    return err instanceof RangeError && err.message === "Heap memory limit exceeded";
                }}
            }})()"#,
            limit + 1
        );
        let value = ctx.eval(Source::from_bytes(&script)).unwrap();
        assert_eq!(value.as_boolean(), Some(true), "{allocation}");
    }

    // 拒绝分配不应留下延迟异常或妨碍同一页面继续使用小缓冲区。
    let result = ctx
        .eval(Source::from_bytes(
            "new ArrayBuffer(8).byteLength + new SharedArrayBuffer(16).byteLength",
        ))
        .unwrap();
    assert_eq!(result.as_number(), Some(24.0));
}

#[test]
fn rejecting_buffer_transfer_preserves_the_source_and_its_views() {
    let mut ctx = Context::default();
    let limit = ctx.heap().stats().live_bytes + 4 * 1024 * 1024;
    ctx.runtime_limits_mut().set_heap_size_limit(Some(limit));
    for method in ["transfer", "transferToFixedLength"] {
        let script = format!(
            r#"(() => {{
                const buf = new ArrayBuffer(8);
                const view = new Uint8Array(buf);
                view[5] = 123;
                try {{ buf.{method}({}); return false; }}
                catch (err) {{
                    if (!(err instanceof RangeError) || buf.byteLength !== 8 || view[5] !== 123)
                        return false;
                }}
                const moved = buf.{method}(16);
                return buf.byteLength === 0 && moved.byteLength === 16 && new Uint8Array(moved)[5] === 123;
            }})()"#,
            limit + 1
        );
        let value = ctx.eval(Source::from_bytes(&script)).unwrap();
        assert_eq!(value.as_boolean(), Some(true), "{method}");
    }
}

#[test]
fn buffer_reservations_still_honor_the_host_with_or_without_a_heap_limit() {
    struct SmallBuffers;

    impl HostHooks for SmallBuffers {
        fn max_buffer_size(&self, _: &mut Context) -> u64 {
            64
        }
    }

    let mut ctx = Context::builder()
        .host_hooks(Rc::new(SmallBuffers))
        .build()
        .unwrap();
    assert_eq!(ctx.runtime_limits().heap_size_limit(), None);
    for limit in [None, Some(16 * 1024 * 1024)] {
        ctx.runtime_limits_mut().set_heap_size_limit(limit);
        for constructor in ["ArrayBuffer", "SharedArrayBuffer"] {
            let script = format!(
                r#"(() => {{
                    const buf = new {constructor}(1, {{maxByteLength: 64}});
                    try {{ new {constructor}(65); return false; }}
                    catch (err) {{ return err instanceof RangeError && buf.maxByteLength === 64; }}
                }})()"#
            );
            let value = ctx.eval(Source::from_bytes(&script)).unwrap();
            assert_eq!(value.as_boolean(), Some(true), "{constructor}, {limit:?}");
        }
    }
}
