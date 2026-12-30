# verve-js

Verve 自研的 Rust 寄存器字节码编译器与解释器。只运行可信的本地小脚本。
本目录是独立 Cargo 工作区，无 Boa、DOM、Node 或 GUI 依赖。
浏览器沿用原有引擎。[迁移计划与验收记录](../../.plans/js-engine.md)

## 从仓库根目录运行

```powershell
$manifest = 'crates/verve-js/Cargo.toml'
cargo run --release --locked --manifest-path $manifest -- -p "function twice(x) { return x * 2 } twice(21)"
cargo run --release --locked --manifest-path $manifest -- --measure crates/verve-js/fixtures/props.js
cargo test --locked --manifest-path $manifest
cargo clippy --locked --manifest-path $manifest --all-targets -- -D warnings
cargo fmt --manifest-path $manifest --check
```

两条运行命令分别输出 `42` 和 `3144192`。也可直接传入 UTF-8 文件路径。
标准输出写标量结果。出错返回非零状态，原因写到标准错误。
`--measure` 将读文件排除在外，分别报告解析到字节码生成、首次执行、
同一字节码再运行九次的中位数，单位为微秒。每次运行有独立状态，并核对结果。

使用支持 `-p` 的本机程序交叉验证。第二个及之后的参数是参考引擎，
可只传一个。下面的路径适用于 Windows 上已有 Verve 调试版的工作区。

```powershell
python -B crates/verve-js/compare.py crates/verve-js/target/release/verve-js.exe target/debug/verve.exe node
```

每行依次为用例名、规范化为 LF 后的源码 SHA-256 前 12 位、各引擎一致的输出。
仅比较固定样本的标量输出。任一进程失败、超时、缺失结果或结果有差异即失败。

## 嵌入实验

```rust
use verve_js::{Error, Limits, Program, Value};

fn main() -> Result<(), Error> {
    let script = Program::compile("const row = { id: 21 }; row.id * 2")?;
    let limits = Limits { instructions: 1000, ..Limits::default() };
    assert_eq!(script.run(limits)?, Value::Number(42.0));
    Ok(())
}
```

- Oxc 0.146 负责经典脚本解析、早期错误检查和符号绑定。
  编译器按符号编号分配局部寄存器。函数与静态属性名编译为索引。
- 支持数字、布尔、`null`、`undefined`、`let`、`const`、块作用域、
  条件与短路、`for`、`while`、顶层普通函数的直接调用与递归。
  数值运算包括四则、余数、位与和位或，比较支持大小关系和严格相等或不等。
- 对象仅支持静态标识符键的数据属性初始化与点读。缺失的普通键返回
  `undefined`。原型内置键、属性写入、计算键和访问器会被拒绝。
  对象按本次执行中的存储位置区分身份，结束后统一释放，只有标量能传回宿主。
- 语法错误、未实现的语法或绑定、未支持的运行时操作、类型错误、超限、
  中断分别返回 `Error`。字符串值、数组、闭包、异常处理、标准库、模块、
  Promise、DOM、长期对象回收和 JIT 尚未实现。顶层 `"use strict"` 需要
  脚本以表达式语句结束。非十进制整数原文最多支持 128 位有效值。
- 源码限 16 KiB。默认每次执行最多一亿条指令、256 层函数调用、262,144 个对象槽，
  栈寄存器硬上限 1,048,576 个。中断标志在 VM 入口和每 256 条指令检查。
  这些预算不覆盖递归解析和编译，不能作为执行不可信网页的安全边界。
