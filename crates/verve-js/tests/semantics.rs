use verve_js::{Error, Limits, Program, Value};

fn eval(source: &str) -> Value {
    Program::compile(source)
        .and_then(|script| script.run(Limits::default()))
        .unwrap_or_else(|error| panic!("{source} 执行失败，{error}"))
}

#[test]
fn number_edges() {
    assert_eq!(eval("1 / -0"), Value::Number(f64::NEG_INFINITY));
    assert_eq!(eval("NaN === NaN"), Value::Boolean(false));
    assert_eq!(eval("!NaN && -0 === 0"), Value::Boolean(true));
    assert_eq!(
        eval("(-4294967297.5 | 0) + (Infinity & 42)"),
        Value::Number(-1.0)
    );
    assert_eq!(eval("true + null + false"), Value::Number(1.0));
    assert!(matches!(eval("undefined * 0"), Value::Number(n) if n.is_nan()));
}

#[test]
fn round_long_integer_literals_only_once() {
    // 2^64 + 2049 刚刚越过两个可表示数的中点。
    assert_eq!(
        eval("0x10000000000000801 - 0x10000000000000000"),
        Value::Number(4096.0)
    );
    assert_eq!(
        eval("0x1_0000_0000_0000_0800 - 0x10000000000000000"),
        Value::Number(0.0)
    );
}

#[test]
fn expressions_snapshot_values_before_later_writes() {
    assert_eq!(eval("let x=3; x += (x=9); x"), Value::Number(12.0));
    assert_eq!(
        eval("let x=true; x++ === 1 && x === 2"),
        Value::Boolean(true)
    );
    assert_eq!(
        eval("let x=0; false && x++; true || x++; ++x"),
        Value::Number(1.0)
    );
    assert_eq!(eval("let x=2; x + (x=3) * x"), Value::Number(11.0));
    assert_eq!(
        eval("let x=1; let o={ x, y: ++x }; o.x * 10 + o.y"),
        Value::Number(12.0)
    );
}

#[test]
fn lexical_bindings_and_completion_values() {
    assert_eq!(eval("'use strict'; let x=2; x+1"), Value::Number(3.0));
    assert_eq!(eval("let x=1; {let x=2; x+=3} x"), Value::Number(1.0));
    assert_eq!(eval("1; let x; {}"), Value::Number(1.0));
    assert_eq!(eval("1; if (false) { 2 }"), Value::Undefined);
    assert_eq!(eval("for(let i=0;i<3;i++) { i*5; }"), Value::Number(10.0));
    assert_eq!(
        eval("let i=2, last; while(i) { let x; last=x; x=i--; } last"),
        Value::Undefined
    );
}

#[test]
fn calls_have_private_frames_and_ordered_arguments() {
    assert_eq!(eval("f(4); function f(x){return x*x}"), Value::Number(16.0));
    assert_eq!(eval("function f(x,y){return y} f(1)"), Value::Undefined);
    assert_eq!(eval("function f(){1} f()"), Value::Undefined);
    assert_eq!(
        eval("function f(a,b){return a*10+b} let x=1; f(x++,x++,x++)+x"),
        Value::Number(16.0)
    );
    assert_eq!(
        eval("function f(n){return n?g(n-1):5} function g(n){return f(n)} f(8)"),
        Value::Number(5.0)
    );
}

#[test]
fn object_identity_and_missing_fields() {
    assert_eq!(
        eval("const a={}; const b={item:a}; b.item === a && a !== {}"),
        Value::Boolean(true)
    );
    assert_eq!(
        eval("({}).missing === undefined && null !== undefined"),
        Value::Boolean(true)
    );
    assert!(matches!(
        Program::compile("null.x")
            .expect("属性读")
            .run(Limits::default()),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        Program::compile("({})")
            .expect("对象")
            .run(Limits::default()),
        Err(Error::UnsupportedRuntime(_))
    ));
}

#[test]
fn reject_before_execution() {
    for source in [
        "let a = ;",
        "let a; let a;",
        "return 1;",
        "'use strict'; 077;",
    ] {
        assert!(
            matches!(Program::compile(source), Err(Error::Syntax(_))),
            "{source}"
        );
    }
    for source in [
        "if(false) { document.write(1) }",
        "const x=1; x=2",
        "let x=1; {let x=x}",
        "function f(){return outer} let outer=1; f()",
        "function f(x){return x} {const f=1; f(2)}",
        "({}).toString",
        "({__proto__:null})",
        "let a={x:1}; a.x=2;",
        "let a={x:1,x:2}; a.x;",
        "let x = [1,2]",
        "'use strict'; let x=1;",
        "0x1_00000000_00000000_00000000_00000000",
    ] {
        assert!(
            matches!(Program::compile(source), Err(Error::Unsupported { .. })),
            "{source}"
        );
    }
}
