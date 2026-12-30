//! 即使首次解析了整个函数，也只应留下源码区间，首次调用后复用字节码。
use boa_engine::parser::{
    DIRECT_METRICS, DIRECT_ON, PREPARSE_METRICS, PREPARSE_ON, RANGE_METRICS, RANGES_ON,
};
use boa_engine::{Context, JsValue, Module, Source, js_string};

struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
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
        DIRECT_ON.set(true);
        PREPARSE_ON.set(scan);
        RANGES_ON.set(true);
        test(&mut ctx);
        released();
    }
}

#[track_caller]
fn released() {
    let pre = PREPARSE_METRICS.get();
    assert_eq!(pre[5], 0, "仍持有语法树 {pre:?}");
    assert_eq!(DIRECT_METRICS.get()[7], 0, "调用了旧解析器");
    if !PREPARSE_ON.get() {
        assert_eq!(pre[0], 0, "仅区间模式不应跳过函数体");
    }
}

#[track_caller]
fn ranges(deferred: u64, compiled: u64) {
    released();
    assert_eq!(
        RANGE_METRICS.get(),
        [deferred, compiled],
        "预解析开关为 {}，直编统计 {:?}",
        PREPARSE_ON.get(),
        DIRECT_METRICS.get()
    );
}

#[track_caller]
fn check(ctx: &mut Context, script: &str) {
    let before = DIRECT_METRICS.get()[0];
    let result = ctx
        .eval(Source::from_bytes(script))
        .unwrap_or_else(|e| panic!("预解析开关为 {}，{script}\n{e}", PREPARSE_ON.get()));
    assert_eq!(result.as_boolean(), Some(true), "{script}");
    assert_eq!(DIRECT_METRICS.get()[0], before + 1, "{script}");
    released();
}

#[test]
fn expression_arrows_wait_for_first_call_even_after_gc() {
    both_modes(|ctx| {
        let arrow = "(字) => /*😀*/ ({value:字+base})";
        let src = format!(
            "const marker='汉😀';\r\nconst base=5, wrap={arrow}, cold=x=>x-1;
             wrap.length===1 && wrap.toString()==='{arrow}' && typeof cold==='function'"
        );
        check(ctx, &src);
        drop(src);
        ranges(2, 0);
        assert_eq!(DIRECT_METRICS.get()[5], 0);
        ctx.collect_gc();
        check(ctx, "wrap(3).value===8");
        ranges(2, 1);
        check(
            ctx,
            &format!("wrap(7).value===12 && wrap.toString()==='{arrow}'"),
        );
        ranges(2, 1);
        assert_eq!(DIRECT_METRICS.get()[5], 1);
        check(ctx, "cold(4)===3 && cold(7)===6");
        ranges(2, 2);
    });
}

#[test]
fn range_and_summary_counters_are_disjoint() {
    both_modes(|ctx| {
        check(
            ctx,
            "function inc(x){return x+1} const dec=x=>x-1; inc.length===1",
        );
        let summaries = u64::from(PREPARSE_ON.get());
        assert_eq!(PREPARSE_METRICS.get()[0], summaries);
        ranges(2 - summaries, 0);
        check(ctx, "inc(3)===4 && inc(8)===9");
        ranges(2 - summaries, 1 - summaries);
        check(ctx, "dec(5)===4 && dec(1)===0");
        ranges(2 - summaries, 2 - summaries);
        assert_eq!(DIRECT_METRICS.get()[5], 2);
    });
}

#[test]
fn destructured_and_rest_parameters_keep_their_slot_indices() {
    both_modes(|ctx| {
        check(
            ctx,
            "const extra=4; function sum({x},y=extra,...rest){return x+y+rest[0]+rest.length}
             sum.length===1",
        );
        ranges(1, 0);
        check(ctx, "sum({x:3},undefined,7,10)===16 && sum({x:2},3,4)===10");
        ranges(1, 1);
    });
}

#[test]
fn declarations_and_expressions_keep_distinct_name_bindings() {
    both_modes(|ctx| {
        check(
            ctx,
            "function declared(x=0){return declared}
             const alias=declared; declared=9;
             const expr=function local(n=0){return n ? local(n-1) : 42};
             typeof local==='undefined'",
        );
        ranges(2, 0);
        check(ctx, "alias()===9 && expr(3)===42");
        ranges(2, 2);
    });
}

#[test]
fn method_range_does_not_execute_computed_key_again() {
    both_modes(|ctx| {
        let method = "[(++hits,'read')](x){return this.base+x}";
        check(
            ctx,
            &format!("let hits=0; const obj={{base:4,{method}}}; hits===1 && obj.read.length===1"),
        );
        ranges(1, 0);
        check(ctx, "obj.read(2)===6 && obj.read(3)===7 && hits===1");
        ranges(1, 1);
        check(ctx, &format!("obj.read.toString()===\"{method}\""));
    });
}

#[test]
fn getter_and_setter_compile_independently() {
    both_modes(|ctx| {
        check(
            ctx,
            "const obj={n:1,get value(){return this.n},set value(v){this.n=v+1}}; obj.n===1",
        );
        ranges(2, 0);
        check(ctx, "obj.value=3; obj.n===4");
        ranges(2, 1);
        check(ctx, "obj.value===4 && obj.value===4");
        ranges(2, 2);
    });
}

#[test]
fn class_method_preserves_private_access_and_super() {
    both_modes(|ctx| {
        check(
            ctx,
            "class Base {read(){return 10}}
             class Child extends Base {#n=4; read(){return super.read()+this.#n}}
             const child=new Child(); typeof child.read==='function'",
        );
        // 构造器和字段初始化器可以在定义类时单独生成。这里只跟踪两个方法。
        let [deferred, compiled] = RANGE_METRICS.get();
        assert!(deferred >= compiled + 2);
        check(ctx, "child.read()===14 && child.read()===14");
        ranges(deferred, compiled + 2);
    });
}

#[test]
fn nested_arrows_keep_constructor_context_and_source() {
    both_modes(|ctx| {
        check(
            ctx,
            "function Box(v){this.v=v; this.make=()=>()=>new.target===Box ? this.v : -1}
             const box=new Box(42); typeof box.make==='function'",
        );
        let [deferred, compiled] = RANGE_METRICS.get();
        assert!(deferred > compiled);
        check(ctx, "const read=box.make(); typeof read==='function'");
        ranges(deferred + 1, compiled + 1);
        ctx.collect_gc();
        check(ctx, "read()===42 && read.call({v:1})===42");
        ranges(deferred + 1, compiled + 2);
    });
}

#[test]
fn range_recovers_definition_strictness() {
    both_modes(|ctx| {
        check(
            ctx,
            "'use strict'; function strict(x=0){return this===undefined} true",
        );
        check(ctx, "function loose(x=0){return this===globalThis} true");
        ranges(2, 0);
        check(ctx, "strict()");
        check(ctx, "'use strict'; loose()");
        ranges(2, 2);
    });
}

#[test]
fn generator_resumes_without_recompiling() {
    both_modes(|ctx| {
        check(
            ctx,
            "function* steps(n){yield n;return n+1} steps.length===1",
        );
        ranges(1, 0);
        check(ctx, "const iter=steps(3); iter.next().value===3");
        ranges(1, 1);
        check(
            ctx,
            "const end=iter.next(); end.done && end.value===4 && steps(7).next().value===7",
        );
        ranges(1, 1);
    });
}

#[test]
fn async_function_reuses_code_across_jobs() {
    both_modes(|ctx| {
        check(
            ctx,
            "let done=0; async function update(x){done=await x} update.length===1",
        );
        ranges(1, 0);
        check(ctx, "update(3); done===0");
        ranges(1, 1);
        ctx.run_jobs().expect("推进第一个异步调用");
        check(ctx, "done===3");
        check(ctx, "update(7); done===3");
        ctx.run_jobs().expect("推进第二个异步调用");
        check(ctx, "done===7");
        ranges(1, 1);
    });
}

#[test]
fn anonymous_default_export_keeps_live_module_binding() {
    both_modes(|ctx| {
        let module = Module::parse(
            Source::from_bytes(
                "let count=1; export default function(step=2){count+=step;return count}",
            ),
            None,
            ctx,
        )
        .expect("解析匿名默认导出");
        released();
        module.load_link_evaluate_sync(ctx).expect("初始化模块");
        let f = module.get_value(js_string!("default"), ctx).unwrap();
        ranges(1, 0);
        for expected in [3.0, 5.0] {
            let value = f
                .as_callable()
                .unwrap()
                .call(&JsValue::undefined(), &[], ctx)
                .unwrap();
            assert_eq!(value.as_number(), Some(expected));
            ranges(1, 1);
        }
    });
}

#[test]
fn explicit_constructor_keeps_class_text_and_defers_parameter_setup() {
    both_modes(|ctx| {
        // 只有显式构造器，没有字段、方法或静态块，计数能精确区分首次编译。
        let class =
            "class Box { constructor(x, y=++defaults, ...rest) { this.sum=x+y+rest.length } }";
        check(
            ctx,
            &format!(
                "let defaults=0; const marker='字😀';\r\n{class}
                 Box.length===1 && Box.name==='Box' && Box.toString()==='{class}' && defaults===0"
            ),
        );
        ranges(1, 0);
        ctx.collect_gc();
        check(ctx, "const one=new Box(4); one.sum===5 && defaults===1");
        ranges(1, 1);
        check(
            ctx,
            &format!(
                "new Box(2,7,3,4).sum===11 && new Box(3).sum===5 &&
                 defaults===2 && Box.toString()==='{class}'"
            ),
        );
        ranges(1, 1);
    });
}

#[test]
fn explicit_super_call_compiles_base_and_derived_once() {
    both_modes(|ctx| {
        check(
            ctx,
            "class Base {constructor(x){this.x=x}}
             class Child extends Base {constructor(x,y){super(x); this.sum=this.x+y}}
             Base.length===1 && Child.length===2",
        );
        ranges(2, 0);
        check(ctx, "const b=new Base(4); b.x===4");
        ranges(2, 1);
        check(
            ctx,
            "const c=new Child(5,6); c instanceof Base && c.sum===11",
        );
        ranges(2, 2);
        check(ctx, "new Child(2,3).sum===5 && new Base(8).x===8");
        ranges(2, 2);
    });
}

#[test]
fn derived_constructor_does_not_repeat_static_or_field_initialization() {
    both_modes(|ctx| {
        check(
            ctx,
            "let statics=0, fields=0, order='';
             class Parent {constructor(x){this.x=x; order+='B'}}
             class Child extends Parent {
                 static serial=++statics;
                 static {order+='S'}
                 #delta=(order+='F',++fields);
                 constructor(x){super(x); this.total=this.x+this.#delta; order+='C'}
             }
             statics===1 && Child.serial===1 && fields===0 && order==='S'",
        );
        // 合成的初始化器可有独立策略，只要求两个显式构造器都还冷。
        let [deferred, compiled] = RANGE_METRICS.get();
        assert!(deferred >= compiled + 2);
        ctx.collect_gc();
        check(
            ctx,
            "const a=new Child(10); a.total===11 && order==='SBFC' && fields===1 && statics===1",
        );
        let first = RANGE_METRICS.get();
        assert!(first[1] >= compiled + 2);
        check(
            ctx,
            "const b=new Child(20); b.total===22 && a.total===11 &&
             order==='SBFCBFC' && fields===2 && statics===1 && Child.serial===1",
        );
        ranges(first[0], first[1]);
    });
}

#[test]
fn cold_callbacks_are_not_confused_with_a_direct_call() {
    both_modes(|ctx| {
        check(
            ctx,
            "const keep = (cb => cb)(x => x+4); typeof keep === 'function'",
        );
        ranges(1, 0);
        ctx.collect_gc();
        check(ctx, "keep(3)===7 && keep(7)===11");
        ranges(1, 1);
    });
}

#[test]
fn thousands_of_cold_arrows_need_no_live_module_ast() {
    both_modes(|ctx| {
        let items = (0..2048)
            .map(|i| format!("x=>x+{i}"))
            .collect::<Vec<_>>()
            .join(",");
        check(ctx, &format!("const group=[{items}]; group.length===2048"));
        ranges(2048, 0);
        drop(items);
        ctx.collect_gc();
        check(
            ctx,
            "group[7](3)===10 && group[2047](1)===2048 && group[7](2)===9",
        );
        ranges(2048, 2);
    });
}
