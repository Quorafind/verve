"""在同一冻结后端验证函数形式、局部绑定与动态环境的交叉组合。"""
import argparse
import json
from pathlib import Path
import tempfile

from compare_reuse import REUSE, WORK, run


BODIES = (
    "var x; {var y} return x===7 && y===undefined",
    "let y=x+(x=2); return y===9 && x===2",
    "let y=x; const inc=()=>++y; return inc()===8 && inc()===9",
    "const alias=fn; return fn(3)()===4; function fn(n){return ()=>eval('n+1')}",
    "const obj={read(){return x}}; return obj.read()===7",
    "class C{#v=x; read(){return this.#v}} return new C().read()===7",
    "try{throw x}catch(e){let x=2;return x+e===9}",
    "if(x){let x=1; if(x!==1)return false} return x===7",
    "let fn=function self(n){return ()=>self===alias&&++n===8};"
    "const alias=fn;fn=null;return alias(7)()",
    "const get=()=>new.target;return get()===undefined",
    "const rows=[];for(let i=0;i<2;i++){rows.push(()=>i+x)}return rows[1]()===8",
    "var n; var n=x; return n===7 && ((y)=>y+1)(x)===8",
    "let value; try {value=cold} catch(e) {return e instanceof ReferenceError} const cold=1",
    "function read(){return arguments[0]} return read(x)===7",
    "let y=x; function a(){return ()=>++y} return a()()===8 && a()()===9",
    "const \\u0079=x; return y===7",
)


START_BODIES = (
    "const v=(0,()=>x+1)();return v===8",
    "return (function(y){return this.v+y}).call({v:1},x)===8",
    "return (function(y){return this.v+y}).apply({v:1},[x])===8",
    "const obj=new (function(a){this.y=()=>a})(x);return obj.y()===7",
    "return (function(f){return f(2)})(y=>x+y)===9",
    "return (f=>()=>f(3))(y=>x+y)()===10",
    "return (function(f){return f();function f(){return 9}})(()=>x)===9",
    "const v=()=>y;let y=x;const z=v();return z===7",
    "const obj={a:x,b:x,c:x,d:x,e:x,f:x,g:x,a:4};return obj.g===7 && obj.a===4",
    "const a=x; const b=a+1; const c=b+1;return (()=>a+b+c)()===24",
)


ENTRY_BODIES = (
    "function g(a=3,r=()=>a){var a,b,c,d;let read=()=>[b,c];a=5;"
    "return r()===3&&read().every(v=>v===undefined)&&d===undefined}return g()",
    "function h(a,b=a,c){var a,b,c,x,y,z;let r=()=>[a,b,c,x,y];"
    "return z===undefined&&r().join('|')==='1|1|3||'}return h(1,undefined,3)",
    "function C(v){this.x=v;if(v===2)return {x:9};return 0}"
    "function make(v){return new C(v)}return make(1).x===1&&make(2).x===9",
    "function nat(x){return Math.abs(x)}function go(f){return f(2,f=()=>3,nat(-4))}"
    "return go((a,b,c)=>a+b()+c)===9",
    "let n=0;function bump(){n++}0&&bump();1||bump();0??bump();null??bump();"
    "!void (0?bump():bump());if(!!!n)bump();return n===2",
    "function loop(i){if(i===0)return x;return loop(i-1)}return loop(9)===7",
    "const y=x;let n=0;function get(){n++;return y}y&&(y?get():get());"
    "if(!!y)get();return n===2",
    "function f(a,...r){arguments[0]=9;return a===7&&r.length===2}return f(x,1,2)",
    "let log='';try{void(true&&missingName)}catch(e){if(e instanceof ReferenceError)log+='U'}"
    "try{!void(null??later);let later=1}catch(e){if(e instanceof ReferenceError)log+='T'}"
    "0&&missingName;0??missingName;return log==='UT'",
)

SLOPPY_BODIES = (
    "function f(a,a){arguments[0]=9;let n=a;arguments[1]=7;return n===2&&a===7}return f(1,2)",
    "const o={x:9,read(){return this.x}};with(o){return read()===9}",
)

# 让返回调用和返回构造跨过 JIT 阈值，覆盖运行时移走 callee 后写回同一槽的情况。
HOT_RETURNS = """
function Box(x){this.x=x;if(x&1)return {x:x+1}}
function construct(x){return new Box(x)}
function invoke(f,x){return f(x)}
function plus(x){return x+1}
function abs(x){return Math.abs(x)}
function method(o,x){return o.add(x)}
const receiver={v:3,add(x){return x+this.v}};
for(let i=0;i<4096;i++){
    if(construct(i).x!==i+(i&1)||invoke(plus,i)!==i+1||abs(-i)!==i||method(receiver,i)!==i+3){
        failed.push('hot-'+i);
        break;
    }
}
"""


def fixture(strict, start=False, entry=False):
    lines = ['"use strict"' if strict else "", "const failed=[]"]
    bodies = BODIES + (START_BODIES if start or entry else ())
    if entry:
        bodies += ENTRY_BODIES + (() if strict else SLOPPY_BODIES)
    count = 0
    for kind in ("declaration", "expression", "named", "arrow", "method"):
        for body in bodies:
            if kind == "arrow" and "new.target" in body:
                continue
            name = f"check{count}"
            head = {
                "declaration": f"function {name}(x)",
                "expression": f"const {name}=function(x)",
                "named": f"const {name}=function inner(x)",
                "arrow": f"const {name}=x=>",
                "method": f"const {name}={{method(x)",
            }[kind]
            tail = "}.method" if kind == "method" else ""
            lines.extend((head + "{" + body + "}" + tail,
                          f"if({name}(7)!==true) failed.push({count})"))
            count += 1
    if entry:
        lines.append(HOT_RETURNS)
    return ";\n".join(lines), count


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    group = cli.add_mutually_exclusive_group()
    group.add_argument("--start", action="store_true", help="包含启动优化并保留上轮程序")
    group.add_argument("--entry", action="store_true", help="增加首次执行与作用域实例化边界")
    args = cli.parse_args()
    work = WORK
    if args.entry:
        from compare_entry import ENTRY, START, WORK as work, program
        modes = ("direct-lazy", START, ENTRY)
    elif args.start:
        from compare_start import START, program
        modes = ("direct-lazy", REUSE, START)
    else:
        modes = ("direct-lazy", "direct-fast", REUSE)
    for strict in (False, True):
        source, count = fixture(strict, args.start, args.entry)
        with tempfile.TemporaryDirectory(dir=work) as tmp:
            root = Path(tmp)
            (root / "react.js").write_text(source, encoding="utf-8")
            entry = dict(name="react", probe="failed.join(',')", expected="")
            (root / "manifest.json").write_text(json.dumps(dict(scripts=[entry])), encoding="utf-8")
            for mode in modes:
                exe, command = program(mode, False) if args.entry or args.start else (WORK / "reuse-time.exe", mode)
                row = run.execute(exe, "react", command, [root], False)
                if not row["ok"] or row["old_parser"] or row["direct_count"] != 1:
                    raise ValueError(f"{strict=} {mode} 失败用例 {row['version']}")
                if command == REUSE and (row["live_units"] or not 0 < row["reuse_count"] < row["reparse_count"]):
                    raise ValueError("必须同时覆盖语义复用与重建，且不能保留 AST")
                print(f"{strict=} {mode} {count} cases, reuse={row['reuse_count']}/{row['reparse_count']}, jit={row['jit']}")


if __name__ == "__main__":
    main()
