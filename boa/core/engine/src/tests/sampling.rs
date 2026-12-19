//! A host sampling the stack of what a context runs ([`Context::sample_handle`]).

use std::cell::RefCell;

use crate::{
    Context, JsResult, JsValue, NativeFunction, Source, js_string,
    vm::{ProfileSnapshot, SampleHandle},
};

thread_local! {
    /// The handle `ask()` requests a sample with.
    static HANDLE: RefCell<Option<SampleHandle>> = const { RefCell::new(None) };
}

/// `ask()`: a native that asks for a sample, which is taken as it returns.
#[allow(clippy::unnecessary_wraps)]
fn ask(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow().as_ref() {
            handle.request();
        }
    });
    Ok(JsValue::undefined())
}

fn context_with_ask() -> Context {
    let mut context = Context::default();
    let handle = context.sample_handle();
    HANDLE.with(|slot| *slot.borrow_mut() = Some(handle));
    context
        .register_global_callable(js_string!("ask"), 0, NativeFunction::from_fn_ptr(ask))
        .expect("ask is defined");
    context
}

/// Each stack as its labels, outermost first.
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

#[test]
fn a_sample_asked_for_in_a_native_is_the_stack_with_the_native_on_top() {
    let mut context = context_with_ask();
    let profile = context.start_js_profile();
    context
        .eval(Source::from_bytes(
            "function outer() { return inner() }\nfunction inner() { ask(); return 1 }\nouter()",
        ))
        .expect("the script runs");
    let snapshot = profile.snapshot();
    assert_eq!(snapshot.samples, 1);
    let stacks = stacks(&snapshot);
    assert_eq!(stacks.len(), 1, "{stacks:?}");
    let (labels, count) = &stacks[0];
    assert_eq!(*count, 1);
    let names: Vec<&str> = labels
        .iter()
        .map(|label| label.split(' ').next().unwrap_or_default())
        .collect();
    assert_eq!(
        names,
        ["(anonymous)", "outer", "inner", "ask"],
        "{labels:?}"
    );
    assert_eq!(labels[3], "ask (native)");
    assert!(labels[2].starts_with("inner (unknown:2:"), "{labels:?}");
}

#[test]
fn without_a_profile_a_request_does_nothing() {
    let mut context = context_with_ask();
    let value = context
        .eval(Source::from_bytes(
            "function f(n) { ask(); let s = 0; for (let i = 0; i < n; i++) s += i; return s } f(100)",
        ))
        .expect("the script runs");
    assert_eq!(value.as_number(), Some(4950.));
    assert!(context.stop_js_profile().is_none());
    // Started afterwards, the profile has nothing from before.
    let profile = context.start_js_profile();
    context
        .eval(Source::from_bytes("f(10)"))
        .expect("the script runs");
    assert_eq!(profile.samples(), 1);
}

#[test]
fn a_request_made_while_nothing_runs_is_idle() {
    let mut context = Context::default();
    let handle = context.sample_handle();
    let profile = context.start_js_profile();
    handle.request();
    handle.request();
    context
        .eval(Source::from_bytes("function g() { return 1 } g()"))
        .expect("the script runs");
    let snapshot = profile.snapshot();
    assert_eq!((snapshot.samples, snapshot.idle), (0, 2));
}

#[test]
fn an_interrupt_asked_with_a_sample_still_stops_the_script() {
    let mut context = Context::default();
    let handle = context.sample_handle();
    let interrupt = context.interrupt_handle();
    let profile = context.start_js_profile();
    let asker = std::thread::spawn(move || {
        for _ in 0..20 {
            handle.request();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        interrupt.interrupt();
    });
    let result = context.eval(Source::from_bytes(
        "function spin() { while (true) {} }\nspin()",
    ));
    asker.join().expect("the asking thread ends");
    assert!(result.is_err(), "the loop was stopped");
    // The loop's back-edge took the samples asked for while it ran, in `spin`.
    let snapshot = profile.snapshot();
    let in_spin: u64 = stacks(&snapshot)
        .into_iter()
        .filter(|(labels, _)| {
            labels
                .last()
                .is_some_and(|leaf| leaf.starts_with("spin (unknown:1:"))
        })
        .map(|(_, count)| count)
        .sum();
    assert!(in_spin >= 1, "{snapshot:?}");
    assert!(in_spin + 1 >= snapshot.samples, "{snapshot:?}");
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
fn samples_tag_active_execution_tier() {
    use crate::vm::options::TierMode;

    for (tier, expected_suffix) in [(TierMode::T0, " [T0]"), (TierMode::T1Eager, " [T1]")] {
        let mut context = context_with_ask();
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
