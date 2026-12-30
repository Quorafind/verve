//! 首次调用复用完整解析时的语义摘要。复杂作用域允许重新分析。
use boa_engine::parser::{
    DIRECT_METRICS, DIRECT_ON, FAST_ON, INDEX_METRICS, INDEX_ON, PREPARSE_METRICS, PREPARSE_ON,
    RANGE_METRICS, RANGES_ON, REUSE_METRICS, REUSE_ON,
};
use boa_engine::{Context, Source};

struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        REUSE_ON.set(false);
        FAST_ON.set(false);
        INDEX_ON.set(false);
        RANGES_ON.set(false);
        PREPARSE_ON.set(false);
        DIRECT_ON.set(false);
    }
}

fn experiment(test: impl FnOnce(&mut Context)) {
    let mut ctx = Context::default();
    let _reset = Reset;
    ctx.set_lazy_compile(true);
    DIRECT_METRICS.set([0; 8]);
    PREPARSE_METRICS.set([0; 6]);
    RANGE_METRICS.set([0; 2]);
    INDEX_METRICS.set([0; 4]);
    REUSE_METRICS.set([0; 2]);
    DIRECT_ON.set(true);
    PREPARSE_ON.set(false);
    RANGES_ON.set(true);
    INDEX_ON.set(true);
    FAST_ON.set(true);
    REUSE_ON.set(true);
    test(&mut ctx);
}

#[track_caller]
fn check(ctx: &mut Context, src: &str) {
    let before = DIRECT_METRICS.get()[0];
    let value = ctx
        .eval(Source::from_bytes(src))
        .unwrap_or_else(|e| panic!("{src}\n{e}"));
    assert_eq!(value.as_boolean(), Some(true), "{src}");
    assert_eq!(DIRECT_METRICS.get()[0], before + 1, "{src}");
    assert_eq!(DIRECT_METRICS.get()[7], 0, "调用了原解析器");
    assert_eq!(PREPARSE_METRICS.get()[0], 0, "意外使用预扫描");
    assert_eq!(PREPARSE_METRICS.get()[5], 0, "仍持有语法树");
}

fn first_call(definition: &str) {
    experiment(|ctx| {
        check(ctx, definition);
        assert_eq!(REUSE_METRICS.get()[0], 0);
        assert_eq!(DIRECT_METRICS.get()[5], 0);
        ctx.collect_gc();
        check(ctx, "sum(2,5)===7");
        let [hits, bytes] = REUSE_METRICS.get();
        assert!(
            hits > 0 && bytes > 0,
            "{definition}: hits={hits}, bytes={bytes}"
        );
        let compiled = DIRECT_METRICS.get()[5];
        ctx.collect_gc();
        check(ctx, "sum(9,4)===13 && sum(3,-3)===0");
        assert_eq!(REUSE_METRICS.get()[0], hits);
        assert_eq!(DIRECT_METRICS.get()[5], compiled);
    });
}

#[test]
fn simple_function_reuses_summary() {
    first_call("function sum(a,b){return a+b} sum.length===2");
}

#[test]
fn simple_arrow_reuses_summary() {
    first_call("const sum=(a,b)=>a+b; sum.length===2");
}

#[test]
fn replay_handles_hoisting_const_temporal_dead_zone_and_side_effect_order() {
    experiment(|ctx| {
        check(
            ctx,
            "function change(x) {
            var x;
            let z = (typeof later === 'undefined');
            var later = x + (x=2);
            const twice = 2 * later;
            return z && twice === 14 && x === 2
        }
        function early(){return value; let value=1}
        function write(){const fixed=4;fixed=5}
        change(5)",
        );
        assert_eq!(REUSE_METRICS.get()[0], 1);
        check(
            ctx,
            "let tdz=false, immutable=false;
          try{early()}catch(e){tdz=e instanceof ReferenceError}
          try{write()}catch(e){immutable=e instanceof TypeError}
          tdz && immutable",
        );
        assert_eq!(REUSE_METRICS.get()[0], 3);
    });
}

#[test]
fn dynamic_and_nested_lexical_scopes_use_the_local_analyzer() {
    experiment(|ctx| {
        check(
            ctx,
            "function dynamic(x){return eval('x+1')}
          function block(x){if(x>1){let y=x+2;return y}return 0}
          function escaped(\\u0078){return x}
          function named(x=4){return x}
          dynamic(2)===3 && block(4)===6 && escaped(9)===9 && named()===4",
        );
        assert_eq!(REUSE_METRICS.get()[0], 0);
    });
}

#[test]
fn replay_restores_local_vars_and_captured_bindings_across_skipped_bodies() {
    experiment(|ctx| {
        check(
            ctx,
            "function factory(seed){
            let count=seed;
            function update(step){return () => count+=step}
            return update
        }
        const make=factory(9); true",
        );
        assert_eq!(REUSE_METRICS.get()[0], 1);
        assert!(INDEX_METRICS.get()[2] > 0);
        ctx.collect_gc();
        check(
            ctx,
            "const inc=make(3), dec=make(-1); inc()===12 && dec()===11",
        );
        assert_eq!(REUSE_METRICS.get()[0], 3);
    });
}

#[test]
fn deep_closures_share_only_their_own_environment() {
    experiment(|ctx| {
        check(
            ctx,
            "function make(n){
            function step(k){function add(v){n+=k*v;return n} return add}
            return step
        } const a=make(1), b=make(10); true",
        );
        ctx.collect_gc();
        check(ctx, "const inc=a(2), dec=a(-1), other=b(3); true");
        ctx.collect_gc();
        check(
            ctx,
            "inc(4)===9 && other(2)===16 && dec(3)===6 && inc(1)===8",
        );
    });
}

#[test]
fn arrows_capture_outer_receiver_and_arguments() {
    experiment(|ctx| {
        check(
            ctx,
            "function make(x){return y=>z=>this.n+arguments[0]+y+z}
            const middle=make.call({n:7},2); true",
        );
        check(ctx, "const inner=middle.call({n:0},3); true");
        ctx.collect_gc();
        check(ctx, "inner.call({n:1},4)===16 && inner(1)===13");
    });
}

#[test]
fn unicode_spans_survive_source_release() {
    experiment(|ctx| {
        let function = "function 拼接(字){/*😀*/return 前缀+字}";
        let source = format!("const 前缀='汉😀';\r\n{function} true");
        check(ctx, &source);
        drop(source);
        ctx.collect_gc();
        check(
            ctx,
            &format!("拼接('文')==='汉😀文' && 拼接.toString()==='{function}'"),
        );
    });
}

#[test]
fn strictness_and_argument_aliasing_depend_on_definition() {
    experiment(|ctx| {
        check(
            ctx,
            "'use strict'; function strict(x){arguments[0]=8;return this===undefined && x===3} true",
        );
        check(
            ctx,
            "function loose(x){arguments[0]=8;return this===globalThis && x===8} true",
        );
        check(ctx, "strict(3)");
        check(ctx, "'use strict'; loose(3)");
    });
}

#[test]
fn default_parameter_closure_cannot_see_body_var() {
    experiment(|ctx| {
        check(
            ctx,
            "let n=3,hits=0;
            function make(read=()=>n, count=++hits){
                var n=20; return ()=>read()+count+n
            } hits===0",
        );
        check(ctx, "const a=make(), b=make(()=>5,2); hits===1");
        ctx.collect_gc();
        check(ctx, "n=7; a()===28 && b()===27 && hits===1");
    });
}

#[test]
fn with_resolves_dynamic_shadowing_after_creation() {
    experiment(|ctx| {
        check(
            ctx,
            "function read(obj,x){with(obj){return x}}
            const obj={x:9}; read(obj,2)===9",
        );
        check(ctx, "delete obj.x; read(obj,2)===2");
        check(ctx, "obj.x=4; read(obj,1)===4");
    });
}
