//! 完整解析建立索引后，区间重解析应能跳过仍未调用的内层函数。
use boa_engine::parser::{
    DIRECT_METRICS, DIRECT_ON, INDEX_METRICS, INDEX_ON, PREPARSE_METRICS, PREPARSE_ON,
    RANGE_METRICS, RANGES_ON,
};
use boa_engine::{Context, Module, Source};

struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        INDEX_ON.set(false);
        RANGES_ON.set(false);
        PREPARSE_ON.set(false);
        DIRECT_ON.set(false);
    }
}

fn both_modes(test: impl Fn(&mut Context)) {
    for scan in [false, true] {
        let mut ctx = Context::default();
        let _reset = Reset;
        ctx.set_lazy_compile(true);
        DIRECT_METRICS.set([0; 8]);
        PREPARSE_METRICS.set([0; 6]);
        RANGE_METRICS.set([0; 2]);
        INDEX_METRICS.set([0; 4]);
        DIRECT_ON.set(true);
        PREPARSE_ON.set(scan);
        RANGES_ON.set(true);
        INDEX_ON.set(true);
        test(&mut ctx);
        released();
    }
}

#[track_caller]
fn released() {
    assert_eq!(PREPARSE_METRICS.get()[5], 0, "仍持有语法树");
    assert_eq!(DIRECT_METRICS.get()[7], 0, "调用了原解析器");
    if !PREPARSE_ON.get() {
        assert_eq!(PREPARSE_METRICS.get()[0], 0);
    }
}

#[track_caller]
fn check(ctx: &mut Context, src: &str) {
    let before = DIRECT_METRICS.get()[0];
    let scan = PREPARSE_ON.get();
    let result = ctx
        .eval(Source::from_bytes(src))
        .unwrap_or_else(|e| panic!("scan={scan}, {src}\n{e}"));
    assert_eq!(result.as_boolean(), Some(true), "scan={scan}, {src}");
    assert_eq!(DIRECT_METRICS.get()[0], before + 1, "{src}");
    released();
}

#[track_caller]
fn skipped_since(before: [u64; 4]) {
    let after = INDEX_METRICS.get();
    assert!(
        after[2] > before[2] && after[3] > before[3],
        "没有跳过冷函数，scan={}, {before:?} -> {after:?}",
        PREPARSE_ON.get()
    );
}

#[test]
fn nested_ranges_skip_cold_bodies_and_reuse_code_after_gc() {
    both_modes(|ctx| {
        // 外层默认值使预扫描让位于完整解析。子函数只在最深处读写外部变量。
        let src = String::from(
            "function factory(seed=4){
            let total=seed;
            function middle(step=1){
                function add(n){if(n>0){total+=step*n} return total}
                return add
            }
            return middle
        } typeof factory==='function'",
        );
        check(ctx, &src);
        drop(src);
        let built = INDEX_METRICS.get();
        assert!(built[0] > 0 && built[1] > 0, "未建立索引 {built:?}");
        assert_eq!(&built[2..], &[0, 0]);
        assert_eq!(RANGE_METRICS.get(), [1, 0]);
        ctx.collect_gc();
        check(ctx, "const mid=factory(); typeof mid==='function'");
        skipped_since(built);
        let first = INDEX_METRICS.get();
        ctx.collect_gc();
        check(ctx, "const inc=mid(3); typeof inc==='function'");
        skipped_since(first);
        ctx.collect_gc();
        check(ctx, "inc(2)===10 && inc(1)===13");
        let stats = INDEX_METRICS.get();
        let compiled = DIRECT_METRICS.get()[5];
        ctx.collect_gc();
        check(ctx, "inc(3)===22 && inc(0)===22");
        assert_eq!(INDEX_METRICS.get(), stats);
        assert_eq!(DIRECT_METRICS.get()[5], compiled);
    });
}

#[test]
fn siblings_share_mutable_binding_but_instances_are_independent() {
    both_modes(|ctx| {
        check(
            ctx,
            "function create({start}){
            let n=start;
            function write(v){n=v}
            function read(){return n}
            return {write,read}
        } true",
        );
        let before = INDEX_METRICS.get();
        check(ctx, "const a=create({start:2}), b=create({start:7}); true");
        skipped_since(before);
        check(ctx, "a.write(9); b.read()===7 && a.read()===9");
        ctx.collect_gc();
        check(ctx, "b.write(3); a.read()===9 && b.read()===3");
    });
}

#[test]
fn immediate_wrapper_does_not_index_unreachable_skip_targets() {
    both_modes(|ctx| {
        check(
            ctx,
            "const leaf=(function(){return function(x=1){return x+1}})(); typeof leaf==='function'",
        );
        assert_eq!(INDEX_METRICS.get(), [0; 4]);
        check(ctx, "leaf(3)===4 && leaf()===2");
        assert_eq!(INDEX_METRICS.get(), [0; 4]);
    });
}

#[test]
fn inherited_and_local_strictness_survive_reparse() {
    both_modes(|ctx| {
        check(
            ctx,
            "'use strict'; function make(x=2){
            function read(){return this===undefined && x===2}
            return read
        } true",
        );
        check(
            ctx,
            "function other(x=3){
            function strict(){'use strict';return this===undefined && x===3}
            function loose(){return this===globalThis}
            return [strict,loose]
        } true",
        );
        check(ctx, "const f=make(), [g,h]=other(); f() && g() && h()");
    });
}

#[test]
fn arrow_uses_enclosing_receiver_and_arguments() {
    both_modes(|ctx| {
        check(
            ctx,
            "function make(x=1){
            function method(v){return ()=>{return this.base+arguments[0]+x}}
            return method
        } true",
        );
        check(
            ctx,
            "const read=make().call({base:9},4); typeof read==='function'",
        );
        ctx.collect_gc();
        check(ctx, "read.call({base:0},5)===14 && read()===14");
    });
}

#[test]
fn concise_arrows_end_before_sibling_delimiters() {
    both_modes(|ctx| {
        check(
            ctx,
            r"let hits=0;
            function build(value=1){
                return [
                    x => `${this.prefix}:${arguments[0]}:${x}`,
                    x => (hits++, {value:x+value, ok:/^[a,b}]+$/.test(x)}),
                    x => /[,}]/.test(x),
                    x => /end$/
                ]
            } hits===0",
        );
        let before = INDEX_METRICS.get();
        check(
            ctx,
            "const [label,record,test,pattern]=build.call({prefix:'id'},7); hits===0",
        );
        skipped_since(before);
        ctx.collect_gc();
        check(
            ctx,
            "label.call({prefix:'wrong'},3)==='id:7:3' && test('}') && !test('a') && pattern().test('the end')",
        );
        check(
            ctx,
            "const entry=record('a,b'); entry.value==='a,b7' && entry.ok && hits===1",
        );
    });
}

#[test]
fn nested_function_alone_captures_recursive_expression_name() {
    both_modes(|ctx| {
        check(
            ctx,
            "let f=function factorial(n=1){
            function next(){return factorial(n-1)}
            return n>1 ? n*next() : 1
        };
        const run=f; f=null; typeof factorial==='undefined'",
        );
        let before = INDEX_METRICS.get();
        // 首次调用只编译外层，之后递归必须通过闭包找到原来的函数对象。
        check(ctx, "run()===1");
        skipped_since(before);
        ctx.collect_gc();
        check(
            ctx,
            "run(5)===120 && run(3)===6 && typeof factorial==='undefined'",
        );
    });
}

#[test]
fn nested_defaults_are_evaluated_only_when_needed() {
    both_modes(|ctx| {
        check(
            ctx,
            "let hits=0; function outer(x=++hits){
            function inner(y=++hits){function get(){return x+y} return get}
            return inner
        } hits===0",
        );
        check(ctx, "const inner=outer(); hits===1");
        check(ctx, "const one=inner(8),two=inner(); hits===2");
        ctx.collect_gc();
        check(ctx, "one()===9 && two()===3 && hits===2");
    });
}

#[test]
fn unicode_offsets_keep_neighboring_function_sources_distinct() {
    both_modes(|ctx| {
        let cold = "function 读(字){/*😀*/return 前缀+字}";
        let src = format!(
            "const emoji='😀';\r\nfunction wrap(前缀='汉'){{\r\n
            function left(){{return '😀'}}\r\n{cold}\r\n
            function right(){{return '尾'}} return [left,读,right]
        }} true"
        );
        check(ctx, &src);
        drop(src);
        check(
            ctx,
            &format!("const [a,b,c]=wrap(); b.toString()==='{cold}'"),
        );
        ctx.collect_gc();
        check(
            ctx,
            &format!("c()==='尾' && b('文')==='汉文' && a()==='😀' && b.toString()==='{cold}'"),
        );
    });
}

#[test]
fn method_and_class_retain_private_and_outer_bindings() {
    both_modes(|ctx| {
        check(
            ctx,
            "let keys=0; function make(base=3){
            class Box { #value=4; read(){return this.#value+base} }
            return {box:new Box(),[(++keys,'get')](){return this.box.read()}}
        } keys===0",
        );
        check(ctx, "const obj=make(); keys===1");
        ctx.collect_gc();
        check(ctx, "obj.get()===7 && obj.get()===7 && keys===1");
    });
}

#[test]
fn invalid_cold_bodies_prevent_top_level_effects() {
    both_modes(|ctx| {
        check(ctx, "let ran=false; true");
        for body in [
            "function bad(x){let x=1}",
            "function bad(){break;}",
            "function bad(){const x;}",
            "function bad(a,a){'use strict';return a}",
            "function bad(){function deep(){let x;var x}}",
        ] {
            let src = format!("ran=true; function outer(x=0){{ {body} return bad }}");
            let before = DIRECT_METRICS.get()[0];
            assert!(ctx.eval(Source::from_bytes(&src)).is_err(), "{src}");
            assert_eq!(DIRECT_METRICS.get()[0], before, "{src}");
            check(ctx, "ran===false");
        }
    });
}

#[test]
fn module_await_is_checked_before_deferring_or_indexing() {
    both_modes(|ctx| {
        // 局部声明会从自由变量集合中消失，不能只靠合成的引用发现模块保留字。
        for src in [
            "export function cold(){var await=1;return await}",
            "export function cold(){function inner(){let await=2} return inner}",
            r"export function cold(){var \u0061wait=1;return \u0061wait}",
        ] {
            let parsed = Module::parse(Source::from_bytes(src), None, ctx);
            assert!(parsed.is_err(), "应在导入前拒绝 {src}");
            released();
        }
        Module::parse(
            Source::from_bytes("export function cold(){return {await:42}.await}"),
            None,
            ctx,
        )
        .expect("模块中的属性名允许使用 await");
        check(
            ctx,
            "function normal(){var await=3;return await} normal()===3",
        );
    });
}
