# O-4 `boa_mir` 自然循环 LICM、区间范围分析与逃逸分析/标量替换

**依赖**：O-1、O-2、O-3（均已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/mir/src/pass/**`、`boa/core/mir/src/lib.rs`、`boa/core/mir/tests/**`

## 目标

补齐 `docs/jit-v2/06-optimizer.md` 中第 3–6 项核心 SSA 优化 pass，使 `boa_mir` 在脱离引擎的独立阶段即具备完整的循环优化、检查消除与标量替换能力，并经由 Cranelift 降级（O-2）在真机上完成“优化前 vs 优化后”等价执行验证：

1. **自然循环识别与 LICM（`src/pass/licm.rs`）**：
   - 基于支配树识别所有自然循环（header、back-edges、loop body 块集、循环嵌套层次，从内到外处理）；
   - 汇总循环体内的写副作用集合（`writes: AliasSet`、`has_gc`、`has_throw`、`has_unknown_write`）；
   - 识别或自动构造/复用循环 preheader（当 header 存在单个支配全部循环体的外部前驱直接复用，否则拆分外部边插入 preheader 块并更新块参数与外部前驱终止符）；
   - 将满足以下条件的操作外提至 preheader：
     - 所有 SSA 操作数均定义在循环之外（递归不动点外提）；
     - 纯操作（`Effects::PURE`，无写/无 GC/无异常/无 deopt）直接外提；
     - 纯读操作（`!can_write && !can_gc && !can_throw && !can_deopt`）且其 `reads` 与循环体总写集合 `loop_writes` 不相交（`!reads.intersects(loop_writes)`）时外提；
     - **循环不变守卫**（`can_deopt && !can_throw && !can_gc && writes.is_empty()` 且 `!reads.intersects(loop_writes)`）：仅当该守卫所在块**支配循环的所有回边**（保证首次迭代必执行）且存在循环入口前的合法 `FrameState`（由 preheader 末尾已有守卫或 header 入口前状态提供）时外提，并按 `06-optimizer.md` 规则将其 `fs` 替换为循环入口前的 `FrameState`！
2. **区间范围分析与溢出/越界消除（`src/pass/range.rs`）**：
   - 定义 `IntRange { min: i64, max: i64 }`（闭区间，饱和在 `[i32::MIN as i64, i32::MAX as i64]` 或扩展 `i64` 以便准确判定 `i32` 溢出）与 `join` / `intersect` / `add` / `sub` / `mul` / `is_i32_exact`；
   - 沿支配树前序传播已知 `Int32` 值的范围：
     - `Const(ConstVal::Int32(k))` → `[k, k]`；
     - `Intrinsic(ArrayLength(_) | StringLength(_))` → `[0, i32::MAX]`；
     - `BitOpI32(And, x, Const(m))`（`m >= 0`）→ `[0, m]`；`Ushr` 非零移位 → `[0, i32::MAX]`；
     - `AddI32` / `SubI32` / `MulI32` 依据操作数区间计算精确结果区间；
     - **分支敏感收窄**：当块以 `Branch { cond, then_target, else_target }` 结束且 `cond` 为 `CmpI32(pred, a, b)` 时，对由 `then_target`（单前驱）或 `else_target`（单前驱）支配的子树，按 `pred` 与其反条件收窄 `a`/`b` 的范围，同时记录支配子树内已知的符号不等式关系（`a < b`、`a <= b`、`a >= 0`）；
   - **检查消除**：
     - 对 `AddI32` / `SubI32` / `MulI32` 且 `OnOverflow::Deopt`：若按操作数范围算得的数学结果严格包含于 `[i32::MIN, i32::MAX]`，降级为 `OnOverflow::Wrap` 并清除冗余 `fs`；
     - 对 `GuardBounds(idx, len)`：若已知 `idx.min >= 0` 且（`idx.max < len.min` 或存在支配关系 `idx < len`），直接消除 `GuardBounds`！
3. **逃逸分析、标量替换与块内转发/死写消除（`src/pass/escape.rs`）**：
   - **逃逸分析**：收集所有 `Op::Allocate(shape, words)` 产出的对象 `ValueId`；若该值的所有 SSA 使用**仅限**于：
     - `LoadField(obj, FieldKind::Fixed, off, _)`（作为 `obj`）
     - `StoreField(obj, FieldKind::Fixed, off, val, _)`（作为 `obj`，且 `val != obj`）
     - `GuardShape(obj, s)`（且 `s == shape`）
     - `FrameState`（`this`/`args`/`registers`/`context`）
     且不流出块参数、调用、返回值、非 `Fixed` 字段/元素存储或其他指令，则判定为**不逃逸**（且仅在同块或支配关系清晰、无跨循环回边写冲突的固定槽上标量替换）。
   - **标量替换（SRA）**：
     - 对每个可标量替换的 `Allocate(shape, words)`，按当前活跃字段状态追踪每个 `Fixed` 偏移对应的 `FsValue`（初始为 `FsValue::Undefined`）；
     - 遇到 `StoreField(obj, Fixed, off, val, _)`：更新槽映射为 `FsValue::Value(val)` 并标记删除该写指令；
     - 遇到 `LoadField(obj, Fixed, off, repr)`：若当前槽已有匹配 `repr` 的 SSA `ValueId`，直接用 `replace_uses` 替换为该 SSA 值并删除读指令；
     - 遇到 `GuardShape(obj, s)`（`s == shape`）：直接删除；
     - 遇到使用该 `obj` 的 `FrameState`：在 `func.allocations` 新增 `VirtualObject { shape, fields }`（按当前点各偏移快照填充），并将 `FrameState` 中对该 `obj` 的引用替换为 `FsValue::Materialize(alloc_id)`（注意若多处 deopt 点字段状态不同，各自生成对应的 `VirtualObject` 快照）；
     - 全部字段读写替换完毕后删除原 `Op::Allocate` 指令。
   - **新分配对象写屏障消除**：对逃逸但仍在当前块内刚由 `Op::Allocate` 分配、且与 `StoreField(obj, ..., wb: true)` 之间不存在任何 `can_gc` 指令的对象，将 `wb` 降为 `false`。
   - **块内读写转发与死写消除（Load Forwarding & DSE）**：
     - 块内单趟基于 `AliasSet`：记录最近对 `(obj, FieldKind, off)` 的 `StoreField` 值，在无相交 `AliasSet` 写入或 GC 干扰前，后续同 `(obj, FieldKind, off)` 且 `Repr` 匹配的 `LoadField` 直接转发为写入值；
     - 若对同一 `(obj, FieldKind, off)` 连续两次 `StoreField` 之间无任何相交 `reads`、`can_deopt`、`can_throw` 或 `can_gc`，删除前一条被完全覆盖的死写。
4. **接入默认管线与公开导出**：
   - `boa_mir::pass` 新增公开导出 `licm`、`eliminate_ranges`（或 `range_analysis`）、`escape_and_forward`；
   - 更新 `PipelineStats` 与 `run_default_pipeline` / `run_default_pipeline_checked` 串联顺序：
     `repr -> const_fold -> gvn -> licm -> range -> escape -> const_fold -> dce`（每步之后校验 `verify(func)`）。

## 背景（先读）

- `docs/jit-v2/06-optimizer.md`（Pass 表第 3–6 项、FrameState `Materialize`、LICM 守卫外提规则）
- `docs/jit-v2/rust-rules.md`（全 crate `#![forbid(unsafe_code)]`、arena + newtype、每 pass 后 `verify`）
- `boa/core/mir/src/ir.rs`、`boa/core/mir/src/effects.rs`、`boa/core/mir/src/verify.rs`
- `boa/core/mir/src/pass/mod.rs`、`boa/core/mir/src/pass/gvn.rs`、`boa/core/mir/src/pass/rewrite.rs`、`boa/core/mir/tests/lower_exec.rs`

## 测试与验收

- 单元测试（`boa/core/mir/src/pass/opt_tests.rs`）：
  1. **LICM**：纯计算外提、无别名冲突的 `LoadField` 外提、有循环写冲突的 `LoadField` **不**外提、支配回边的 `GuardInt32`/`GuardShape` 外提并替换为入口前 `FrameState`、仅在循环条件分支内（不支配回边）的守卫**不**外提、自动插入 preheader 后 `verify` 通过；
  2. **范围分析**：`0 <= i < len` 消除 `GuardBounds`；已知 `[0, 100]` 范围 `AddI32`/`SubI32`/`MulI32` 将 `OnOverflow::Deopt` 降级为 `OnOverflow::Wrap`；可能溢出的大范围保持 `OnOverflow::Deopt` 不误删；分支 `then`/`else` 分别收窄区间；
  3. **逃逸分析与标量替换**：不逃逸对象 `{ x, y }` 分配+读写+返回 `x + y` 完全消除 `Allocate`/`StoreField`/`LoadField`/`GuardShape`；含 deopt `FrameState` 的不逃逸对象精确生成 `VirtualObject` 并改写为 `FsValue::Materialize(alloc_id)`；逃逸到返回/调用/另一对象字段的 `Allocate` 保留且不误删；年轻对象写屏障消除；
  4. **块内转发与 DSE**：写后读转发、中间有别名写阻断转发、连续同槽死写删除、中间有 `can_deopt` 阻断死写删除；
  5. **`run_default_pipeline_checked` 端到端组合**：循环 + 范围 + 不逃逸对象 + GVN + DCE 一次跑通且每步 `verify` 零错误。
- **真机执行等价验证（`boa/core/mir/tests/lower_exec.rs`）**：
  - 对含自然循环累加+外提、范围消除 `GuardBounds` + `AddI32` 去溢出、不逃逸临时对象字段读写（标量替换）以及块内转发的 MIR 函数，分别在“优化前”与“经 `run_default_pipeline_checked` 优化后”降级到 Cranelift 机器码并真机执行，断言返回值、deopt 行为与内存副作用 100% 一致！
- `boa/` 内：`cargo test -p boa_mir`、`cargo clippy -p boa_mir --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 全库代码 `#![forbid(unsafe_code)]`，非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行。

## 不做

- 不修改 `boa_engine`（引擎构图与 deoptimizer 物化归 J7）；
- 不做过程间逃逸分析或循环展开（留待 J7 之后按基准驱动）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：
- `boa/core/mir/src/pass/licm.rs`（413 行）：自然循环识别（内到外顺序）、按槽精确写集合汇总、惰性复用/新建 preheader（完整块参数转发）、不动点外提纯操作 / 别名安全读操作 / 支配回边守卫（替换循环入口前合法 `FrameState`）。
- `boa/core/mir/src/pass/range.rs`（578 行）：`IntRange` 64 位精确区间算术、支配树+RPO 前序传播、单调递增归纳变量下/上界推导、单前驱 `CmpI32` 分支区间收窄与符号不等式传递证明、安全 `AddI32`/`SubI32`/`MulI32` 降级 `OnOverflow::Wrap` 与 `GuardBounds` 消除。
- `boa/core/mir/src/pass/escape.rs`（461 行）：不逃逸 `Allocate` 判定与两阶段（Dry-Run + Commit）标量替换（多 deopt 点独立 `VirtualObject` 快照与 `FrameState` 链 `Materialize` 改写）、年轻对象写屏障消除、块内基于 `AliasSet` 的写后读转发与死写消除（遵守 `can_deopt`/`can_throw`/`can_gc`/读屏障）。
- `boa/core/mir/src/pass/mod.rs`（+35/-3）、`boa/core/mir/src/lib.rs`（+5/-0）：导出新 pass 并接入 `run_default_pipeline` / `run_default_pipeline_checked`（`repr -> const_fold -> gvn -> licm -> range -> escape -> const_fold -> dce`）。
- 实测验收：`cargo test -p boa_mir` **46/46 单元 + 9/9 Cranelift 真机执行等价集成测试全通过**；`cargo fmt --all --check`、`cargo clippy -p boa_mir --all-targets -- -D warnings` 与 `scripts/style-check.sh` 均零警告通过；非测试净增 1,489 行（≤ 1,500），最大函数 74 行（≤ 80），全库零 `unsafe`、零非测试 `.unwrap()`。
