//! Integration tests for optional `RuntimeLimits::heap_size_limit` guardrails.

#![allow(unused_crate_dependencies)]

use boa_engine::{Context, Source};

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
