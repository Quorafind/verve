//! 每个脚本都在三个独立 realm 中核对同一条语义断言。
use boa_engine::parser::{DIRECT_METRICS, DIRECT_ON};
use boa_engine::{Context, Source};

struct ResetDirect;
impl Drop for ResetDirect {
    fn drop(&mut self) {
        DIRECT_ON.set(false);
    }
}

#[track_caller]
fn check(source: &str, direct: bool, lazy: bool) -> [u64; 8] {
    DIRECT_ON.set(false);
    let mut ctx = Context::default();
    ctx.set_lazy_compile(lazy);
    DIRECT_METRICS.set([0; 8]);
    let result = {
        let _reset = ResetDirect;
        DIRECT_ON.set(direct);
        ctx.eval(Source::from_bytes(source))
    };
    let m = DIRECT_METRICS.get();
    let info = format!("direct={direct}, lazy={lazy}, metrics={m:?}, {source}");
    let value = result.unwrap_or_else(|e| panic!("{info}: {e}"));
    assert_eq!(value.as_boolean(), Some(true), "{info}");
    assert_eq!(m[0], u64::from(direct), "{info}");
    if direct {
        assert_eq!(m[7], 0, "意外使用原解析器，{info}");
        if !lazy {
            assert_eq!((m[4], m[5]), (0, 0), "{info}");
        }
    }
    m
}

#[track_caller]
fn compare(source: &str) -> [u64; 8] {
    check(source, false, true);
    check(source, true, false);
    check(source, true, true)
}

#[test]
fn compile_only_on_first_call() {
    let m = compare(
        "function twice(x){return x+x} function cold(x){return x-1} twice(2)+twice(3)===10",
    );
    assert_eq!((m[4], m[5]), (2, 1), "{m:?}");
}

macro_rules! case {
    ($name:ident, $source:literal) => {
        #[test]
        fn $name() {
            compare($source);
        }
    };
}

case!(
    independent_closures,
    r"
    function counter(n){return () => ++n}
    const a=counter(1), b=counter(5);
    a()===2 && b()===6 && a()===3"
);
case!(
    named_recursion,
    r"
    let f=function fact(n){return n ? n*fact(n-1) : 1};
    const alias=f; f=null; alias(5)===120 && typeof fact==='undefined'"
);
case!(
    private_field,
    r"
    class Counter { #n=1; inc(){return ++this.#n} get value(){return this.#n} }
    const c=new Counter(); c.inc()===2 && c.value===2"
);
case!(
    derived_method,
    r"
    class A {constructor(n){this.n=n} read(){return this.n}}
    class B extends A {constructor(){super(3)} read(){return super.read()+1}}
    new B().read()===4"
);
case!(
    block_tdz,
    r"
    let x=5, name=''; {try {void x} catch(e){name=e.name} let x=1}
    x===5 && name==='ReferenceError'"
);
case!(
    iteration_bindings,
    r"
    const f=[]; for(let i=0;i<3;i++) f.push(()=>i);
    f[0]()===0 && f[1]()===1 && f[2]()===2"
);
case!(
    for_of_pairs,
    r"
    let s=''; for(const [key,value] of Object.entries({a:1,b:2})) s+=key+value;
    s==='a1b2'"
);
case!(
    for_in_props,
    r"
    const props=Object.create({hidden:1}); props.id=3; let n=0;
    for(const k in props) if(Object.prototype.hasOwnProperty.call(props,k)) n+=props[k];
    n===3"
);
case!(
    switch_continue,
    r"
    let n=0; outer: for(let i=0;i<4;i++){
        switch(i){case 1:continue outer; case 2:n+=10;break; default:n++} n++
    } n===15"
);
case!(
    finally_on_return,
    r"
    let log=''; function f(){try{throw 4}catch(e){return e+1}finally{log+='!'}}
    f()===5 && log==='!'"
);
case!(
    computed_update,
    r"
    let calls=0; const o={...{a:1,b:3},b:2}; function key(){calls++;return 'a'}
    o[key()]+=o.b; calls===1 && o.a===3"
);
case!(
    destructure_props,
    r"
    function render({id=1,...props},[first,,...tail]){return [id,props.x,first,...tail].join(',')}
    render({x:2},[3,0,4,5])==='1,2,3,4,5'"
);
case!(
    optional_receiver,
    r"
    const o={x:4,read(n){return this.x+n}}; let n=0;
    (o.missing?.(++n)??7)===7 && n===0 && o.read?.(2)===6"
);
case!(
    arrow_arguments,
    r"
    function f(n){return (x=2)=>arguments[0]+this.offset+x}
    f.call({offset:3},4)()===9"
);
case!(
    strict_this,
    r"
    function f(){'use strict';return this===undefined} f()"
);
// 仅检查同名局部绑定，不调用宿主动态代码。
case!(
    shadowed_eval,
    r"
    function run(eval){return eval(2)} run(x=>x+1)===3"
);
case!(
    feature_detection,
    r"
    const ok=typeof absent==='undefined' || absent.active;
    let n=0; let x=0; x??=++n; x||=7; ok && n===0 && x===7"
);
case!(
    sparse_render_list,
    r"
    const children=[{id:1},,{id:3}];
    children.map(({id})=>id*2).reduce((sum,x)=>sum+x,0)===8"
);
case!(
    proxy_state,
    r"
    let writes=0; const state=new Proxy({n:1},{
        get(t,k){return t[k]}, set(t,k,v){writes++;t[k]=v;return true}
    }); state.n++; state.n===2 && writes===1"
);
case!(
    regexp_and_unicode,
    r"
    const s='\ud800😀'; s.length===3 && s.charCodeAt(0)===55296 && /^.$/u.test(s.slice(1))"
);
case!(
    function_source,
    "const marker='😀';\r\nconst f=function xy(){return '中文'}; f.toString()===\"function xy(){return '中文'}\""
);
case!(
    raw_template,
    r"const tag=(s,x)=>s.raw[0]+x; tag`a\n${3}`==='a\\n3'"
);
case!(bigint_math, r"(2n**64n+3n)%16n===3n");

#[test]
fn module_exports_and_closures() {
    use boa_engine::{Module, js_string};
    for (direct, lazy) in [(false, true), (true, false), (true, true)] {
        let mut ctx = Context::default();
        ctx.set_lazy_compile(lazy);
        let _reset = ResetDirect;
        DIRECT_METRICS.set([0; 8]);
        DIRECT_ON.set(direct);
        let source = "export let count = 1; export function step(){ return ++count }
            export const read = () => count; export default step() + read();";
        let module = Module::parse(Source::from_bytes(source), None, &mut ctx).expect("模块解析");
        module.load_link_evaluate_sync(&mut ctx).expect("模块执行");
        let count = module
            .get_value(js_string!("count"), &mut ctx)
            .expect("可变导出");
        let sum = module
            .get_value(js_string!("default"), &mut ctx)
            .expect("默认导出");
        assert_eq!(count.as_number(), Some(2.));
        assert_eq!(sum.as_number(), Some(4.));
        let counters = DIRECT_METRICS.get();
        assert_eq!(counters[0], u64::from(direct));
        assert_eq!(counters[7], 0);
    }
}

#[test]
fn invalid_program_never_reaches_emitter() {
    let mut ctx = Context::default();
    let _reset = ResetDirect;
    DIRECT_ON.set(true);
    DIRECT_METRICS.set([0; 8]);
    for source in ["let x; let x;", "return 1;", "function nope(){ const a; }"] {
        assert!(ctx.eval(Source::from_bytes(source)).is_err(), "{source}");
    }
    assert_eq!(DIRECT_METRICS.get()[0], 0);
    assert_eq!(DIRECT_METRICS.get()[7], 0);
}

case!(
    mapped_arguments,
    "function f(a){arguments[0]=4; if(a!==4)return false; a=7; return arguments[0]===7} f(1)"
);
case!(
    default_capture,
    "let x=7;function f(a=()=>x){var x=42; return a()} f()===7"
);
#[test]
fn read_before_write() {
    // 本轮原编译器把 n 的寄存器复用为左操作数，右侧写 n 后错误地得到 40。
    // 以 JS 从左到右的取值顺序和独立 Node 对照验证直编结果，不能把 40 当作期望值。
    let src = "let x=2; function f(n){return n+(n=20)} x+(x=5)===7 && f(3)===23";
    check(src, true, false);
    check(src, true, true);
}
