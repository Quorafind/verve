# O-2 `boa_mir` 到 Cranelift CLIF 降级与真机执行验证

**依赖**：O-1、`boa_jit_abi`（已合入 `jit-v2/main`）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/core/mir/src/lower/**`、`boa/core/mir/tests/lower_exec.rs`

## 目标

实现 `boa_mir::lower`，把通过校验的 MIR `Func`（以及可选的 `Snapshot` 常量/依赖元数据）降级为 Cranelift IR（CLIF）并编译输出纯数据 `Send` 的 `CompiledFunction`，完整覆盖值表示、守卫与 deopt 出口块、调用与 user stack map、内联 bump 分配、写屏障与常量池读取，并用手写 `Func` 加测试用 `JitContext` / 运行时函数表在真机上执行验证。

## 背景（先读）

- `docs/jit-v2/06-optimizer.md`（降级到 Cranelift、Deopt、Safepoint 与 Stack Map）
- `docs/jit-v2/rust-rules.md`（§3 unsafe 边界、§4 边界状态码、§7 零堆依赖 `Send`）
- `boa/core/mir/src/ir.rs`、`boa/core/mir/src/snapshot.rs`、`boa/core/mir/src/verify.rs`
- `boa/core/jit_abi/src/lib.rs`（`RawValue`、`JitContext` 偏移、`RuntimeFn`、`Status`）
- `boa/core/engine/src/vm/jit/compiler.rs`（Cranelift 0.135.7 `settings` / `OwnedTargetIsa` / `FunctionBuilder` 用法参考）

## 接口契约

1. **零 `unsafe` 生产代码**：`boa_mir` 保持 `#![forbid(unsafe_code)]`，全部降级与编译逻辑纯安全 Rust；真机执行测试放在独立集成测试 `boa/core/mir/tests/lower_exec.rs`（测试内 `unsafe` 仅限映射并调用编译产物，带 `// SAFETY:`）。
2. **公开入口**（`boa/core/mir/src/lower/mod.rs`）：
   - `LowerError` 枚举：`VerifyFailed(Vec<VerifyError>)`、`UnsupportedOp(&'static str)`、`IsaUnavailable(String)`、`Cranelift(String)`（实现 `Display` + `Error`）。
   - `LowerOptions { pub verify_mir: bool, pub verify_clif: bool, pub opt_level: OptLevel }`（`Default` 在 debug 开启校验）。
   - `CompiledEntry` / `DeoptMeta`：在 `CompiledFunction` 基础上精确记录每个 deopt 出口的 `(deopt_id, FsId, DeoptReason, Vec<Repr>)`（若只需复用现有 `CompiledFunction` 字段，保持 `CompiledFunction` 现有字段兼容，可在 `lower` 导出 `LowerOutput { pub compiled: CompiledFunction, pub deopt_layouts: Vec<DeoptLayout> }`）。
   - `pub fn lower_and_compile(func: &Func, options: &LowerOptions) -> Result<LowerOutput, LowerError>`（先按需跑 `verify(func)`，再建 CLIF、编译、抽取机器码与 `user_stack_maps`）。
   - `pub fn lower_to_clif_text(func: &Func) -> Result<String, LowerError>`（供单元测试直接检查生成的 CLIF 文本结构）。
3. **统一测试与运行 ABI**：
   - 生成的机器码函数采用平台 C ABI：`extern "C" fn(jcx: *mut JitContext, args_ptr: *const u64, out_ret: *mut u64) -> u32`（返回 `Status as u32`：`Ok = 0`、`Exception = 1`、`Deopt = 2`；返回值写入 `*out_ret`）。
   - `Param(i)` 从 `args_ptr[i]` 读取 `i64`（`Tagged`）。
4. **核心降级规则（对照 `06-optimizer.md`）**：
   - **值表示**：`Tagged`/`Word` -> `I64`、`Int32` -> `I32`、`Float64` -> `F64`、`Bool` -> `I8`；MIR 块参数一对一映射为 CLIF 块参数。
   - **常量与常量池**：标量常量直接发 `iconst`/`f64const`；`ConstVal::Heap(HeapRef(idx))` 从 `[jcx + CONST_POOL]` 加载基址再读 `[pool + idx * 8]`（并在 `CompiledFunction::constants` 中登记 `HeapRef`）。
   - **表示转换与算术比较**：完整覆盖 `UnboxInt32`/`UnboxFloat64`/`BoxInt32`/`BoxFloat64`/`Int32ToFloat64`/`TruncateToInt32`、`AddI32`/`SubI32`/`MulI32`/`DivI32`/`ModI32`（`Wrap` 直接运算；`Deopt` 使用溢出/除零/`i32::MIN / -1` 检查并跳转 deopt 出口）、`BitOpI32`、`AddF64..DivF64`、`CmpI32`、`CmpF64`、`CmpTaggedIdentity`、`Intrinsic`（`MathAbsF64`/`MathSqrtF64`/`MathFloorF64` 等）。
   - **守卫与 Deopt 出口块**：
     - 覆盖 `GuardInt32`/`GuardNumber`/`GuardString`/`GuardObject`/`GuardBounds`/`GuardNotHole`/`GuardShape`/`GuardValidity`/`GuardProtector`/`GuardFunction` 及 `Terminator::Deopt`；
     - 守卫失败跳至对应冷出口块：把该守卫 `FsId` 关联 `FrameState` 中所有活 `FsValue::Value(v)` 依次写入 `[jcx + DEOPT_BUF]`（按 8 字节槽存 `i64` / `bitcast(f64)` / 扩展 `i32`/`i8`），随后通过 `[jcx + RUNTIME_TABLE]` 调用 `RuntimeFn::Deoptimize(jcx, deopt_id)` 并返回 `Status::Deopt`！
   - **调用、Safepoint 与 User Stack Map**：
     - `CallRuntime`（从 `[jcx + RUNTIME_TABLE]` 间接调用，遵循 `extern "C" fn(jcx, arg0..argN) -> u64` 或约定签名）、`CallJs`、`CallNative` 均为 safepoint；
     - 对活跃的 `Repr::Tagged` CLIF 值调用 `FunctionBuilder::declare_value_needs_stack_map(val)`；
     - 编译后从 Cranelift `CompiledCode::buffer.user_stack_maps()` 提取每个 safepoint 的 `(code_offset, stack_offsets)` 填入 `CompiledFunction::safepoints`；
     - 调用后检查 `[jcx + PENDING_EXCEPTION]`（非零返回 `Status::Exception`）及 `[jcx + CODE_INVALIDATED]`（指针非空且字节非零时走惰性 deopt 出口）。
   - **内存、内联分配与写屏障**：
     - `LoadField` / `StoreField` / `LoadElement` / `StoreElement` / `LoadTypedElement` / `StoreTypedElement` 按偏移读写；`StoreField` 当 `barrier == true` 时内联检查 `side_table_base != 0` 并在需要时调用 `RuntimeFn::WriteBarrier`；
     - `Allocate { shape, words }` 内联 bump 快路径（读 `jcx.bump.cursor`/`limit`，8 字节对齐，`cursor + bytes <= limit` 写回 `cursor` 并写头字，否则调用 `RuntimeFn::AllocSlow`）。

## 测试与验收

- 单元测试（`boa/core/mir/src/lower/tests.rs`）：验证 CLIF 生成文本、非法 MIR 被 `verify` 拦截、含 `CallRuntime` + 跨调用存活 `Tagged` 值时 `CompiledFunction::safepoints` 产出非空 user stack map 偏移。
- 端到端真机执行集成测试（`boa/core/mir/tests/lower_exec.rs`）：用测试用 `JitContext` + 真实 Rust `extern "C"` 运行时函数表，映射 `CompiledFunction.code` 为可执行内存并实际调用：
  1. 整数带溢出守卫循环求和（正常返回 `Status::Ok` 与精确结果；传大数触发溢出走 deopt 出口，验证 `RuntimeFn::Deoptimize` 被调用且 `deopt_buf` 中保存了精确的中间 SSA 状态值！）；
  2. `f64` 算术、`Intrinsic::MathAbsF64`/`MathSqrtF64`、装箱拆箱往返；
  3. 常量池读取（`ConstVal::Heap` 经 `JitContext::const_pool` 读回精确 `RawValue`）；
  4. `Allocate` 内联 bump 快路径推进 `bump.cursor` + 溢出触发 `AllocSlow` 回调；
  5. `CallRuntime` 跨调用保留 `Tagged` 值并校验 `safepoints` 非空，同时验证调用返回后 `pending_exception` 与 `code_invalidated` 触发正确状态/惰性 deopt！
- `boa/` 内：`cargo test -p boa_mir`、`cargo clippy -p boa_mir --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包不接入 `boa_engine` 快照构建与安装（归 J7-1）；不做逃逸物化 deoptimizer（归 J7-5）；不修改 `boa/core/mir/src/pass/`。

## 状态

已完成全部实现、静态检查与实跑验收（非测试源码净增 **1495 行** ≤ 1500 行，单函数均 ≤ 60 行，库代码零 `unsafe` / 零 `unwrap()` / 全穷尽 `match`；`cargo clippy -p boa_mir --all-targets -- -D warnings` 与 `cargo fmt --check` 零警告通过；`cargo test -p boa_mir` 全通过，含 lib 34/34 与 `tests/lower_exec.rs` 真机执行 5/5）：

- `boa/core/mir/src/lower/mod.rs`（518 行）：导出 `OptLevel`、`LowerOptions`、`LowerError`、`DeoptLayout`、`LowerOutput`（静态 `Send` 断言）、`lower_and_compile`、`lower_to_clif_text`；构建主机 64 位 ISA（含 `preserve_frame_pointers` + inline `probestack`），按 RPO 降级可达块与全部 `Terminator`，对所有 `Repr::Tagged` 值登记 Cranelift user stack maps 并抽取 `CompiledFunction::safepoints` 与去重常量池 `constants`。
- `boa/core/mir/src/lower/ops.rs`（342 行）：全穷尽降级常量、参数/OSR 寄存器读取、装箱/拆箱（含 `UnboxFloat64` 对 `Int32`/`Float64` 双路径及 `BoxFloat64` NaN 规范化）、checked/wrap `i32` 算术与防 `#DE` 除模、位运算、`f64` 算术、全套 `CmpI32`/`CmpF64`/`CmpTaggedIdentity` 与 6 种 `IntrinsicOp`。
- `boa/core/mir/src/lower/guards.rs`（315 行）：全穷尽降级 10 种守卫（含 `GuardValidity`/`GuardProtector` 依赖登记）、`LoadField`/`StoreField`（Fixed/Dynamic/Context）、`LoadElement`/`StoreElement`、全部 11 种 `TypedArrayKind` 读写，以及 `Allocate` 内联 bump 快路径与 `AllocSlow` 慢路径。
- `boa/core/mir/src/lower/calls.rs`（166 行）：降级 `CallRuntime`/`CallJs`/`CallNative`、写屏障 `WriteBarrier` 快慢路径检查、以及调用后 `pending_exception` 与 `code_invalidated` 惰性 deopt 检查。
- `boa/core/mir/src/lower/deopt.rs`（155 行）：收集 `FrameState`（含 `outer` 链与 `Materialize`）活值并记录 `DeoptLayout`，生成冷出口块顺序写入 `deopt_buf`、调用 `RuntimeFn::Deoptimize(jcx, deopt_id)` 并返回 `Status::Deopt`。
- `boa/core/mir/src/lower/tests.rs`（236 行）：CLIF 文本检查、非法 MIR 校验拦截、跨 `CallRuntime` 存活 `Tagged` 值生成非空 user stack map、常量池去重/依赖登记及全指令覆盖编译测试。
- `boa/core/mir/tests/lower_exec.rs`（499 行）：基于 `region` 映射可执行页的 5 大端到端真机执行测试（带溢出守卫循环求和与 `deopt_buf` 状态核对、`f64` 与 intrinsic 装箱往返、常量池读取、`Allocate` bump 快慢路径、`CallRuntime` stack map + `pending_exception` + `code_invalidated` 惰性 deopt）。
