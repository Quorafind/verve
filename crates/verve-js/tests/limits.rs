use std::sync::atomic::{AtomicBool, Ordering};
use verve_js::{Error, Limits, MAX_SOURCE_BYTES, Program, Value};

fn compile(source: &str) -> Program {
    Program::compile(source).expect("预算测试脚本应能编译")
}

#[test]
fn source_limit_is_in_bytes() {
    let mut script = " ".repeat(MAX_SOURCE_BYTES - 2);
    script.push_str("//");
    assert_eq!(
        compile(&script).run(Limits::default()),
        Ok(Value::Undefined)
    );
    script.push('界');
    assert!(matches!(Program::compile(&script), Err(Error::Limit(_))));
}

#[test]
fn empty_loop_spends_instructions() {
    let program = compile("while (true) {} 1;");
    let limits = Limits {
        instructions: 500,
        ..Limits::default()
    };
    assert!(matches!(program.run(limits), Err(Error::Limit(_))));
}

#[test]
fn sibling_calls_share_instructions_and_retry_starts_fresh() {
    // 单帧很短，整棵调用树的工作量远大于预算。
    let program = compile("function f(n) { return n < 1 ? 1 : f(n-1) + f(n-1); } f(10);");
    let limits = Limits {
        instructions: 500,
        ..Limits::default()
    };
    assert!(matches!(program.run(limits), Err(Error::Limit(_))));
    assert_eq!(program.run(Limits::default()), Ok(Value::Number(1024.0)));
}

#[test]
fn call_depth_counts_active_calls_only() {
    let limits = Limits {
        call_depth: 2,
        ..Limits::default()
    };
    let program = compile("function f(n) { return n < 1 ? 1 : f(n-1); } f(2);");
    assert!(matches!(program.run(limits), Err(Error::Limit(_))));
    let siblings = compile("function f() { return 1; } f() + f() + f();");
    assert_eq!(siblings.run(limits), Ok(Value::Number(3.0)));
    let script_only = Limits {
        call_depth: 0,
        ..limits
    };
    assert!(matches!(siblings.run(script_only), Err(Error::Limit(_))));
    assert_eq!(compile("1;").run(script_only), Ok(Value::Number(1.0)));
}

#[test]
fn empty_objects_cost_space_and_runs_have_separate_heaps() {
    let limits = Limits {
        heap_slots: 1,
        ..Limits::default()
    };
    let pair = compile("let a = {}; let b = {}; 1;");
    assert!(matches!(pair.run(limits), Err(Error::Limit(_))));
    let one = compile("let a = {}; let n = 0; n = n + 1; n;");
    for _ in 0..2 {
        assert_eq!(one.run(limits), Ok(Value::Number(1.0)));
    }
}

#[test]
fn preset_interrupt_is_owned_by_host() {
    let stop = AtomicBool::new(true);
    let program = compile("42;");
    let limits = Limits {
        interrupt: Some(&stop),
        ..Limits::default()
    };
    assert_eq!(program.run(limits), Err(Error::Interrupted));
    assert!(stop.load(Ordering::Relaxed));
    stop.store(false, Ordering::Relaxed);
    assert_eq!(program.run(limits), Ok(Value::Number(42.0)));
}
