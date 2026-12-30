use verve_js::{Error, Limits, Program, Value};

fn check(source: &str, expected: i32) -> Result<(), Error> {
    let program = Program::compile(source)?;
    assert_eq!(
        program.run(Limits::default())?,
        Value::Number(expected.into())
    );
    Ok(())
}

#[test]
fn jit_probe_wraps_to_signed_int32() -> Result<(), Error> {
    check(include_str!("../fixtures/jit-probe.js"), -1_297_967_296)
}

#[test]
fn recursive_fibonacci() -> Result<(), Error> {
    check(include_str!("../fixtures/fib.js"), 6_765)
}

#[test]
fn sparse_component_props() -> Result<(), Error> {
    check(
        include_str!("../fixtures/props.js"),
        48 * (255 * 256 + 32 * 7),
    )
}
