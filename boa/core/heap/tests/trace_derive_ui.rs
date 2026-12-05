//! Compile-fail UI tests verifying lifetime handle soundness and `#[derive(Trace)]` checks.

#![allow(unused_crate_dependencies)]

#[test]
fn handle_and_trace_ui_compile_fail() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/gc_across_mut_heap.rs");
    t.compile_fail("tests/ui/local_escape_scope.rs");
    t.compile_fail("tests/ui/trace_reject_js_value.rs");
    t.compile_fail("tests/ui/trace_reject_empty_js_value.rs");
    t.compile_fail("tests/ui/trace_reject_nested_global.rs");
}
