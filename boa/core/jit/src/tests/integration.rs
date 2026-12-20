//! End-to-end JIT integration tests for stats, lazy compilation, and profiler tier tagging.

use std::cell::RefCell;

use boa_core::{
    Context, JsResult, JsValue, NativeFunction, js_string,
    vm::{
        JitOptions, JitStats, ProfileSnapshot, SampleHandle, TierMode, jit_unavailable,
        object_layout_checked,
    },
};
use boa_parser::Source;
use indoc::indoc;

#[test]
fn compat_shell_evaluates_and_reports_stats_by_tier() {
    let source = "function add(a, b) { return a + b; } add(20, 22)";

    for tier in ["t0", "t1-eager"] {
        let mut context = Context::default();
        *context.jit_options_mut() =
            JitOptions::from_lookup(|key| (key == "BOA_TIER").then(|| tier.to_string()));
        let value = context.eval(Source::from_bytes(source)).expect("evaluates");
        assert_eq!(value.as_number(), Some(42.0));
        if tier == "t0" || !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            assert_eq!(context.jit_stats(), JitStats::default());
        } else {
            let stats = context.jit_stats();
            assert!(stats.compiled > 0, "t1-eager should compile: {stats:?}");
            assert!(stats.entries > 0, "t1-eager should enter T1: {stats:?}");
        }
        assert_eq!(context.jit_options().enabled, tier != "t0");
    }
    assert_eq!(jit_unavailable(), None);
    assert_eq!(
        object_layout_checked(),
        cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
    );
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_stats_track_tiers_and_deopt_reasons() {
    let mut context = Context::default();
    *context.jit_options_mut() = JitOptions::from_lookup(|key| match key {
        "BOA_TIER" => Some("t2-eager".to_string()),
        "BOA_T2_SYNC" => Some("1".to_string()),
        _ => None,
    });
    let value = context
        .eval(Source::from_bytes(
            "function readX(o) { return o.x; }
             let sum = 0;
             for (let i = 0; i < 64; i++) sum += readX({ x: i });
             sum += readX({ y: 1, x: 10 });
             sum",
        ))
        .expect("evaluates");
    assert_eq!(value.as_number(), Some(2026.0));
    let stats = context.jit_stats();
    assert!(stats.t1_compiled > 0, "expected T1 compiles: {stats:?}");
    assert!(stats.t2_compiled > 0, "expected T2 compiles: {stats:?}");
    assert!(stats.t2_entries > 0, "expected T2 entries: {stats:?}");
    assert!(stats.deopts > 0, "expected shape deopt: {stats:?}");
    assert_eq!(
        stats.deopts_by_reason.iter().sum::<u64>(),
        stats.deopts,
        "reason buckets must sum to total deopts: {stats:?}"
    );
    let summary = stats.format_summary();
    assert!(summary.contains("[jit-stats]"), "{summary}");
    assert!(summary.contains("reasons={"), "{summary}");
}

#[test]
fn jit_options_with_lazily_compiled_functions() {
    let source = indoc! {r#"
        function sum(n) { let s = 0; for (let i = 0; i < n; i++) s = (s + i * 3) | 0; return s; }
        function outer(n) { const inner = (k) => sum(k) + 1; return inner(n); }
        outer(1000) + sum(10)
    "#};
    let mut results = Vec::new();
    for lazy in [false, true] {
        let mut context = Context::default();
        context.set_lazy_compile(lazy);
        context.jit_options_mut().threshold = 0;
        let value = context.eval(Source::from_bytes(source)).unwrap();
        results.push(
            value
                .to_string(&mut context)
                .unwrap()
                .to_std_string_escaped(),
        );
        assert_eq!(jit_unavailable(), None);
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            let stats = context.jit_stats();
            assert!(stats.compiled > 0, "lazy: {lazy}, stats: {stats:?}");
            assert!(stats.entries > 0, "lazy: {lazy}, stats: {stats:?}");
        }
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0], "1498636");
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn samples_tag_active_execution_tier() {
    thread_local! {
        static HANDLE: RefCell<Option<SampleHandle>> = const { RefCell::new(None) };
    }

    #[allow(clippy::unnecessary_wraps)]
    fn ask(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        HANDLE.with(|handle| {
            if let Some(handle) = handle.borrow().as_ref() {
                handle.request();
            }
        });
        Ok(JsValue::undefined())
    }

    fn stacks(snapshot: &ProfileSnapshot) -> Vec<(Vec<String>, u64)> {
        snapshot
            .stacks
            .iter()
            .map(|(stack, count)| {
                let labels = stack
                    .iter()
                    .map(|id| snapshot.labels[*id as usize].to_string())
                    .collect();
                (labels, *count)
            })
            .collect()
    }

    for (tier, expected_suffix) in [(TierMode::T0, " [T0]"), (TierMode::T1Eager, " [T1]")] {
        let mut context = Context::default();
        let handle = context.sample_handle();
        HANDLE.with(|slot| *slot.borrow_mut() = Some(handle));
        context
            .register_global_callable(js_string!("ask"), 0, NativeFunction::from_fn_ptr(ask))
            .expect("ask is defined");
        context.jit_options_mut().apply_tier(tier);
        let profile = context.start_js_profile();
        context
            .eval(Source::from_bytes(
                "function probe() { ask(); return 1 } probe()",
            ))
            .expect("script runs");
        let snapshot = profile.snapshot();
        let all = stacks(&snapshot);
        assert_eq!(all.len(), 1, "{all:?}");
        let labels = &all[0].0;
        let probe = labels
            .iter()
            .find(|l| l.starts_with("probe ("))
            .expect("probe frame sampled");
        assert!(
            probe.ends_with(expected_suffix),
            "tier={tier:?} expected suffix {expected_suffix:?}, got {probe:?}"
        );
    }
}
