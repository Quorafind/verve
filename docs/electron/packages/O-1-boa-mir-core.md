# O-1 `boa_mir` SSA IR、构图 API、校验器与文本打印

**依赖**：`boa_jit_abi`（独立线，不依赖 `boa_engine`）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/Cargo.toml`、`boa/core/mir/`

## 目标

新建独立于 `boa_engine` 的 T2 优化编译器 IR crate `boa_mir`（放在 `boa/core/mir/`），完成块参数 SSA 数据结构、纯数据 `Send` 快照边界类型、`Effects` / `AliasSet`、构图 API、支配树与完整 MIR 校验器、以及调试用文本打印器，使后续 O-2（CLIF 降级）和 O-3（优化 pass）无需依赖引擎即可开发和测试。

## 背景（先读）

- `docs/jit-v2/06-optimizer.md`（快照、MIR、Frame state、依赖）
- `docs/jit-v2/08-verification.md`（MIR 校验器）
- `docs/jit-v2/rust-rules.md`（§1 newtype 与穷尽 enum、§6 arena 图、§7 纯数据 `Send`）
- `boa/core/jit_abi/`（`RuntimeFn`、`RawValue` 等共享 ABI 类型）

## 接口契约

1. **Arena 与 Newtype 索引**（零 `Rc`/`RefCell`/`Box` 节点链，零 `unsafe`）：
   - `IndexVec<K, V>` 轻量封装；
   - `BlockId(u32)`、`InstId(u32)`、`ValueId(u32)`、`FsId(u32)`、`AllocId(u32)`、`HeapRef(u32)`、`Reg(u16)`、`FunctionRef(u32)`。
2. **核心 IR 数据结构**（对照 `06-optimizer.md`）：
   - `Func { blocks, insts, values, frame_states, allocations, entry: BlockId, osr_entry: Option<(BlockId, u32)> }`；
   - `Block { params: Vec<ValueId>, insts: Vec<InstId>, term: Terminator }`；
   - `Inst { op: Op, result: Option<ValueId>, fs: Option<FsId> }`；
   - `ValueData { repr: Repr, ty: TypeSet, def: Def }`，其中 `Def::Inst(InstId) | Def::Param(BlockId, u16)`；
   - `Repr`（`Tagged | Int32 | Float64 | Bool | Word`）与 `TypeSet`（`bitflags`：`UNDEFINED | NULL | BOOL | INT32 | DOUBLE | STRING | SYMBOL | BIGINT | OBJECT | HOLE`）；
   - `Op` 完整枚举：常量/参数/`LoadFrameReg`、全部守卫（`GuardShape`/`GuardInt32`/`GuardNumber`/`GuardString`/`GuardObject`/`GuardBounds`/`GuardNotHole`/`GuardFunction`/`GuardValidity`/`GuardProtector`）、表示转换（`UnboxInt32`/`UnboxFloat64`/`BoxInt32`/`BoxFloat64`/`Int32ToFloat64`/`TruncateToInt32`）、算术与比较（`AddI32`/`SubI32`/`MulI32`/`DivI32`/`ModI32`/`BitOpI32`/`AddF64`..`CmpI32`/`CmpF64`/`CmpTaggedIdentity`）、内存与分配（`LoadField`/`StoreField`/`LoadElement`/`StoreElement`/`LoadTypedElement`/`StoreTypedElement`/`Allocate`）、调用与 intrinsic（`CallJs`/`CallRuntime`/`CallNative`/`Intrinsic`）；
   - `Terminator`（`Jump`、`Branch`、`Switch`、`Return`、`Deopt`），其中分支与跳转均显式携带目标块实参；
   - `FrameState` 与 `FsValue`（`Value(ValueId) | Const(ConstVal) | Materialize(AllocId) | Undefined | OptimizedOut`），含 `outer: Option<FsId>` 与 `after_call: Option<Reg>`；
   - `Effects { reads: AliasSet, writes: AliasSet, can_gc: bool, can_throw: bool, can_deopt: bool }` 与 `AliasSet`（`FixedSlot`/`DynamicSlot`/`Elements`/`ArrayLength`/`TypedData`/`ContextSlot`/`Global`/`Any` + 槽偏移细分），通过 `Op::effects(&self)` 穷尽 `match` 计算。
3. **后台编译边界纯数据类型**（`src/snapshot.rs`）：
   - `Snapshot`、`FunctionSnap`、`ShapeSnap`、`ConstSnap`、`SlotSnap`、`IcSnap`、`Dependency`、`CompiledFunction` 骨架，全部带静态断言确认实现 `Send`（不含任何 `unsafe impl Send`）。
4. **构图 API**（`FuncBuilder`）：
   - 创建块、添加块参数、定位当前插入块、发射指令（自动创建 `ValueData` 与合法默认 `Repr`）、创建 `FrameState`、设置终结符与 OSR 入口。
5. **MIR 校验器**（`src/verify.rs`，`verify(&Func) -> Result<(), Vec<VerifyError>>`）：
   - 基于 Cooper-Harvey-Kennedy 算法计算支配树；
   - 验证 SSA 支配关系（指令操作数、终结符操作数、`FrameState` 引用的所有 `ValueId` 在使用点必须被定义支配）；
   - 验证每条跳转边的实参个数与 `Repr` 与目标块参数完全一致；
   - 验证每条 `Op` 输入/输出 `Repr` 与规范一致（不把 `Int32` 当 `Tagged` 等）；
   - 验证每个守卫和调用（`can_deopt` / `can_gc`）指令都带 `fs: Some(FsId)`；
   - 验证 `FrameState` 的 `outer` 链无环，所有引用 ID 有效。
6. **文本打印器**（`src/print.rs`）：
   - `Display` / `format_func(&Func) -> String`，清晰打印块、块参数、值编号与 `Repr`、`Op`、终结符和 `FrameState` 表。

## 测试与验收

- 手写多种合法 `Func`（条件分支、带循环回边块参数的循环、内联 `FrameState` 链、守卫与 deopt、逃逸物化分配），验证 `verify(&func)` 通过且文本打印稳定可读。
- 负例测试：对每一类校验规则构造精确违规 IR（跨支未支配使用、块参数个数/类型不匹配、`Int32`/`Tagged` 混用、守卫缺 `fs`、调用缺 `fs`、`FrameState` 引用未支配值、`FrameState::outer` 环、悬空 `BlockId`/`ValueId`），验证校验器全部捕获并返回对应 `VerifyError`。
- 静态编译期断言验证 `Snapshot` 与 `CompiledFunction` 满足 `Send`。
- `boa/` 内：`cargo test -p boa_mir`、`cargo clippy -p boa_mir --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 新增源码净增（不含测试）≤ 1500 行，单函数 ≤ 80 行，crate 内零 `unsafe`。

## 不做

本包不做 Cranelift CLIF 降级（归 O-2）；不做 GVN/LICM/逃逸分析等优化 pass（归 O-3）；不接入 `boa_engine`（归 J7-1）。

## 状态

已实现（待主控汇总执行 `cargo test -p boa_mir`）。

- **非测试源码行数**：共 1466 行（原占位 `lib.rs` 3 行，净增 1463 行，≤ 1500 行上限；单函数最长 52 行 ≤ 80 行；全 crate `#![forbid(unsafe_code)]`、非测试 `#![cfg_attr(not(test), forbid(clippy::unwrap_used))]`、零 `boa_engine` 依赖、所有 `Op` 与状态机 `match` 穷尽无 `_ =>` 兜底）：
  - `boa/core/mir/src/lib.rs`（31 行）：crate 根配置、模块组织与顶层 re-export。
  - `boa/core/mir/src/index.rs`（103 行）：`Idx` trait、11 个强类型 newtype 索引（`BlockId`/`InstId`/`ValueId`/`FsId`/`AllocId`/`HeapRef`/`FunctionRef`/`AtomId`/`Reg`/`ProtectorId`/`BuiltinId`）与泛型 arena 容器 `IndexVec<K, V>`。
  - `boa/core/mir/src/ir.rs`（367 行）：`Func`/`Block`/`Inst`/`ValueData`/`Def`/`Repr`/`TypeSet`/`OpSignature`/`OperandRepr`/`Terminator`/`FrameState`/`FsValue`/`VirtualObject` 及经单一 opcode 表宏 `define_ops!` 穷尽展开的完整 44 变体 `Op`（含 `expected_signature`、`default_type`、`effects`、`visit_operands`）。
  - `boa/core/mir/src/effects.rs`（127 行）：`AliasKinds`（`bitflags`）、`AliasSet`（粗粒度区域 + 单槽偏移细分，`intersects`/`union`）与 `Effects`（`PURE`/`DEOPT`/`CALL`/`read`/`write`/`requires_frame_state`/`is_pure`）。
  - `boa/core/mir/src/snapshot.rs`（136 行）：后台编译纯数据边界类型（`Snapshot`/`FunctionSnap`/`HandlerSnap`/`ShapeSnap`/`PropertyDetailsSnap`/`ConstSnap`/`SlotSnap`/`IcSnap`/`StubSnap`/`StubField`/`Dependency`/`DependencyEpochs`/`CompiledFunction` 等），含零 `unsafe` 编译期 `Send` 静态断言。
  - `boa/core/mir/src/builder.rs`（127 行）：`FuncBuilder` SSA 构图 API（建块、添块参数、切插入点、设 OSR 入口、建 `FrameState`/`VirtualObject`、`emit`/`emit_val`/`emit_void` 自动推导并注册 `ValueData`、`terminate`/`finish`）。
  - `boa/core/mir/src/verify.rs`（409 行）：迭代 Cooper-Harvey-Kennedy `DomTree`（`compute`/`rpo`/`is_reachable`/`idom`/`dominates`/`strictly_dominates`）、19 变体 `VerifyError` 与完整 `verify(&Func) -> Result<(), Vec<VerifyError>>`（覆盖入口/OSR/ID 越界与指令唯一性、定义双向一致、边实参个数与 `Repr`、指令输入/输出与终结符 `Repr`、守卫/调用/GC/Deopt 必带 `fs`、SSA 与 `FrameState`/`outer`/`Materialize` 支配性、`outer` 链与 `VirtualObject` 无环）。
  - `boa/core/mir/src/print.rs`（166 行）：`format_func(&Func)` 及 `Func`/`ConstVal`/`FsValue` 的 `Display` 实现，清晰输出函数头、OSR、块参数、SSA 指令与 `@fs` 注解、终结符、`frame_states` 与 `allocations` 表。
- **单元测试**：`boa/core/mir/src/tests.rs`（638 行，16 个单测），覆盖 5 类合法 IR（菱形 CFG 与 `DomTree`、带回边块参数循环、2 层内联 `FrameState` 链与嵌套 `Materialize`、OSR 入口 `LoadFrameReg` 与元素/TypedArray、`Switch`/分配/字段/调用）、8 类精确负例校验、`AliasSet`/`Op::effects` 语义及 `Send` 静态断言。
- **静态检查**：`cargo clippy --manifest-path boa/Cargo.toml -p boa_mir --all-targets -- -D warnings` 与 `cargo fmt --manifest-path boa/Cargo.toml -p boa_mir -- --check` 均零警告通过。
- **实跑验收**：`cargo test -p boa_mir` 16/16 全部通过（0.00 s），覆盖全部 5 类合法 IR、8 类负例精确校验、`AliasSet`/`Op::effects` 与编译期 `Send` 断言。
