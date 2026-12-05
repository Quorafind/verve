# O-3 `boa_mir` 核心优化 Pass（表示选择、GVN、常量折叠、DCE）

**依赖**：O-1（已合入 `jit-v2/main`）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/core/mir/src/pass/**`

## 目标

在独立于 `boa_engine` 的 `boa_mir` crate 中实现第一批核心中端优化 pass（见 `docs/jit-v2/06-optimizer.md`「Pass」与 `09-stages.md` O-3）：

1. **类型传播与表示选择（`repr_select`）**：前向数据流收敛每个 SSA 值与块参数的 `TypeSet`，并消除冗余的 `Box`/`Unbox` 往返（如 `UnboxInt32(BoxInt32(x)) -> x`、`UnboxFloat64(BoxFloat64(x)) -> x`、`GuardInt32(BoxInt32(x))` 等），收敛块参数类型。
2. **全局值编号（`gvn`）**：沿 `DomTree` 支配树前序遍历，对纯操作、守卫和只读内存操作做哈希合并；读操作只在支配路径上无相交 `AliasSet` 写入时合并；被支配的相同守卫直接消除（例如重复的 `GuardShape`/`GuardInt32`/`GuardProtector`）。
3. **常量折叠与控制流简化（`const_fold`）**：折叠编译期常量 `i32`/`f64`/位运算/比较/装拆箱（精确遵守 `OnOverflow::Deopt` 溢出不误折叠、`-0.0` 与 `NaN` 语义！）；折叠已知条件 `Branch`/`Switch` 为 `Jump`；将已知不会失败的常量守卫消除（如 `GuardInt32(Const(Int32))`、`GuardNotHole(Const(Int32))`）。
4. **死代码消除与不可达块清理（`dce`）**：清理不可达基本块、迭代消除无副作用（`!can_throw && !can_deopt && !can_gc && writes.is_empty()`）且未被指令、终结符或存活 `FrameState`/`VirtualObject` 引用的死指令，并清理未使用的块参数（同步更新所有入边实参）。

## 背景（先读）

- `docs/jit-v2/06-optimizer.md`（Pass 列表、GVN 别名规则、FrameState 约束）
- `docs/jit-v2/08-verification.md`（每个 pass 后跑 MIR 校验器）
- `docs/jit-v2/rust-rules.md`（§6 pass 是函数 `fn pass(func: &mut Func)`，零 `unsafe`，穷尽 `match`）
- `boa/core/mir/src/ir.rs`、`boa/core/mir/src/effects.rs`、`boa/core/mir/src/verify.rs`（`DomTree`、`verify`）

## 接口契约

- 全部放在 `boa/core/mir/src/pass/`，严守 `#![forbid(unsafe_code)]`，不修改 `boa/core/mir/src/lower/` 与 `lib.rs`：
  - `pub fn propagate_types_and_simplify_boxes(func: &mut Func) -> PassStats`（`src/pass/repr.rs`）
  - `pub fn gvn(func: &mut Func) -> PassStats`（`src/pass/gvn.rs`）
  - `pub fn const_fold(func: &mut Func) -> PassStats`（`src/pass/const_fold.rs`）
  - `pub fn dce(func: &mut Func) -> PassStats`（`src/pass/dce.rs`）
  - `pub fn run_default_pipeline(func: &mut Func) -> Result<PipelineStats, Vec<VerifyError>>`（`src/pass/mod.rs`）：按顺序跑 `repr -> const_fold -> gvn -> const_fold -> dce`，并在 debug 构建（或每次测试）中于**每个 pass 之后**自动调用 `verify(func)` 保证 SSA 支配性与类型不变量永远成立！
- 必须正确处理 `FrameState` 与 `VirtualObject`：
  - 替换 SSA 值（`old_val -> new_val`）时，必须同步替换块内指令操作数、终结符操作数、以及所有 `FrameState` 和 `VirtualObject` 里的 `FsValue::Value(old_val)`！
  - `dce` 标记活值时，必须把存活指令/终结符关联的 `FrameState`（含其 `outer` 链与 `Materialize` 指向的 `VirtualObject` 字段）引用的值也标记为活跃，绝不能删掉 deopt 需要的状态值！
- GVN 别名安全铁律：
  - 严格依据 `Op::effects()`（`reads` / `writes` / `AliasSet::intersects`），不硬编码具体内存 op；
  - 跨块进入非单前驱合流块（merge block）或遇到写入相交 `AliasSet`（含调用 `AliasSet::ANY`）时，必须使对应的读缓存/内存版本失效，绝不能跨写入错误复用旧读值！

## 测试与验收

- 单元测试（`boa/core/mir/src/pass/tests.rs`），每条测试都在 pass 前后断言 `verify(&func).is_ok()`：
  1. **表示选择与去装箱**：`UnboxInt32(BoxInt32(x))` 消除、`UnboxFloat64(BoxFloat64(x))` 消除、条件菱形与循环块参数 `TypeSet` 向前传播收敛；
  2. **常量折叠与分支折叠**：`AddI32(Wrap)` 折叠、`AddI32(Deopt)` 正常折叠但 `i32::MAX + 1` **不折叠**（保留溢出 deopt！）、`DivI32(Deopt)` 除零与 `i32::MIN / -1` **不折叠**、`CmpI32`/`CmpF64`（含 `NaN` 语义）折叠、`Branch(Const(Bool))` 折叠为 `Jump` 并清理不可达分支；
  3. **GVN**：支配树上重复纯运算消除、重复 `GuardShape`/`GuardInt32` 消除、同 `FixedSlot` 偏移连续两次 `LoadField` 在无相交写时合并、中间插入同偏移 `StoreField` 或 `CallJs` 后**禁止合并**、中间插入不同偏移 `FixedSlot` 写时仍可合并；
  4. **DCE**：无副作用死计算删除、带副作用/守卫/调用的指令保留、被 `FrameState` 或 `VirtualObject` 引用的纯指令**必须保留**、不可达基本块与无用块参数清理；
  5. **完整管线综合测试**：构造包含冗余装箱、重复守卫、常量分支、公共子表达式与死代码的复合函数，跑 `run_default_pipeline` 后验证指令数显著下降、语义等价且 `verify(&func)` 全过。
- `boa/` 内：`cargo test -p boa_mir`、`cargo clippy -p boa_mir --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包不做 LICM、范围分析、逃逸分析标量替换（归 J7-4 / J7-5）；不修改 `boa/core/mir/src/lower/`。

## 状态

已实现（待主控汇总执行 `cargo test -p boa_mir` 验证）。

- **非测试源码净增**：1483 行（共 6 个模块：`mod.rs` 110 行、`rewrite.rs` 305 行、`repr.rs` 308 行、`const_fold.rs` 342 行、`gvn.rs` 211 行、`dce.rs` 208 行；原有 `mod.rs` 1 行），单函数最大 76 行（≤ 80 行），保持 `#![forbid(unsafe_code)]` 与零非测试 `unwrap()`。
- **单元测试**：`boa/core/mir/src/pass/tests.rs`（741 行，11 项测试），覆盖表示选择与去装箱、菱形/循环块参数类型收敛、分支守卫隔离、常量折叠（含 `Deopt` 溢出/除零/`i32::MIN / -1` 不误折、IEEE-754 `-0.0`/`NaN`/位运算/比较/常量守卫/常量 `Branch` & `Switch` 折叠）、支配树 GVN（含交换律、守卫去重、同偏移合并、相交写/`CallJs`/合流块失效）、DCE（含 `FrameState` 链与嵌套 `VirtualObject` 保活、不可达块与无用块参数清理、OSR 入口重映射）以及默认管线端到端与幂等性验证。
- **静态与实跑验收**：`cargo clippy --manifest-path boa/Cargo.toml -p boa_mir --all-targets -- -D warnings` 与 `cargo fmt --manifest-path boa/Cargo.toml -p boa_mir -- --check` 全部零警告通过；`cargo test -p boa_mir` 全通过（含 `pass::tests` 11 项及全 crate 34/34 单测 + 5/5 集成测试）。
