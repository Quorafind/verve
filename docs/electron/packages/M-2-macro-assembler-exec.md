# M-2 `MacroAssembler` x64 实现、`boa_masm::exec` 与 Windows Unwind

**依赖**：M-1、`boa_jit_abi`（已合入 `jit-v2/main`）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/core/masm/src/**`

## 目标

在 M-1 的 x86-64 编码器之上构建：

1. **可移植 `MacroAssembler` trait**（`src/macro_asm/mod.rs`）与 **x86-64 实现**（`src/macro_asm/x64.rs`），把 NaN-boxing 装拆箱、标签分支、溢出算术、bump 分配、写屏障骨架、运行时调用与常量致盲全部收敛在单一位置，供 T1 模板与 CacheIR stub 编译器按泛型单态化复用。
2. **可执行内存与 Unwind 管理**（`src/exec/mod.rs` 与 `src/exec/unwind.rs`），承载 W^X 映射、`LiveCode` 计数与上限控制、macOS `MAP_JIT` / 非 x86-64 icache 刷新，以及 Windows x86-64 固定序言的 `RtlAddFunctionTable` / `RtlDeleteFunctionTable` 栈展开信息注册与注销。

## 背景（先读）

- `docs/jit-v2/05-baseline.md`（`MacroAssembler`、可执行内存、unwind、常量致盲、寄存器约定）
- `docs/jit-v2/rust-rules.md`（§2 泛型单态化不用 `dyn`、§3 unsafe 仅在 `boa_masm::exec`）
- `boa/core/masm/src/lib.rs`、`boa/core/masm/src/x64/mod.rs`
- `boa/core/jit_abi/src/lib.rs`（`RawValue` 标签位、`JitContext` 偏移、`RuntimeFn`）
- `boa/core/engine/src/vm/jit/memory.rs`（现有 W^X 映射与 `LiveCode` 参考）

## 接口契约

### 1. `MacroAssembler`（`src/macro_asm/`，`#![forbid(unsafe_code)]`）

- 寄存器角色与跨平台约定（`src/macro_asm/x64.rs`）：明确固定寄存器表（`FP`, `JCX`, `ACC`, `S0..S3`, `ARG0..ARG3`，区分 Windows x64 `Rcx/Rdx/R8/R9` 与 SysV `Rdi/Rsi/Rdx/Rcx`）。
- 常量致盲配置：`BlindingMode { Disabled, Enabled { key: u64 } }`，开启时对程序提供的 64 位/32 位立即数以异或 `key` 加载后再异或还原。
- 可移植寻址与比较枚举：`BaseMem<R> { pub base: R, pub disp: i32 }`、`TagCond { Equal, NotEqual }`、`IntCond { Eq, Ne, Lt, Le, Gt, Ge }`。
- `pub trait MacroAssembler`（全部用泛型单态化，不用 `dyn`）：
  - 基础数据与控制：`new_label`、`bind`、`jump`、`ret`、`load64`、`store64`、`load32`、`store32`、`move_reg`、`load_imm64`、`load_imm32`（遵循 `BlindingMode`）；
  - NaN-boxing 装拆箱与标签分支：`branch_tag(v, tag: ValueTag, cond: TagCond, target)`、`branch_is_double(v, cond: TagCond, target)`、`box_int32(dst, src)`、`unbox_int32(dst, src)`、`box_object(dst, src)`、`unbox_pointer(dst, src)`；
  - 整数算术与比较：`add32_overflow(dst, a, b, on_overflow)`、`sub32_overflow(dst, a, b, on_overflow)`、`branch_int32(lhs, rhs, cond, target)`；
  - 运行时与 GC 接口（全部使用 `boa_jit_abi::jit_context_offsets` 与 `RuntimeFn` 常量，禁止魔数偏移）：
    - `call_runtime(f: RuntimeFn)`（从 `[JCX + RUNTIME_TABLE]` 查表并间接调用，自动遵守平台 ABI 栈对齐与 Windows 32 字节 shadow space）；
    - `bump_alloc(size: u32, dst, scratch, slow: Label)`（8 字节对齐、`cursor + size <= limit` 快路径写回 `cursor`，溢出跳 `slow`）；
    - `write_barrier(owner, value, scratch)`（J1 阶段预留低成本骨架：若 `side_table_base == 0` 直接跳过，否则预留进入慢路径 `RuntimeFn::WriteBarrier` 的钩子）；
  - 固定 T1 序言与尾声：`emit_fixed_prologue(frame_bytes: u32)` / `emit_fixed_epilogue(frame_bytes: u32)`（与 Windows unwind 模板严格匹配的固定栈帧大小，确保栈指针 16 字节对齐）。

### 2. `boa_masm::exec`（本 crate 唯一允许 `unsafe` 的模块，每处 `// SAFETY:`）

- `LiveCode`：追踪当前映射的页对齐总字节数与活跃区域数，支持 `CodeLimits { max_live_bytes, max_total_bytes }` 检查。
- `ExecError`：`EmptyCode`、`LimitExceeded`、`MapFailed(String)`、`UnwindRegisterFailed`。
- `UnwindSpec`：描述固定序言的栈帧分配字节数与非易失寄存器保存布局（`FixedPrologue { prologue_size: u8, stack_alloc: u32, saved_rbp: bool }`）。
- `ExecRegion`：
  - `ExecRegion::new(code: &[u8], live: &Rc<LiveCode>, unwind: Option<UnwindSpec>) -> Result<Self, ExecError>`；
  - 严格 W^X（先 RW 写入机器码，再切 RX；非 x86-64 清 icache）；
  - Windows x86-64 下若传入 `UnwindSpec`，在页内代码后附带对齐的 `RUNTIME_FUNCTION` + `UNWIND_INFO` 结构并调用 `RtlAddFunctionTable` 注册；`Drop` 时先 `RtlDeleteFunctionTable` 注销，再释放页面并归还 `LiveCode` 计数！
  - 提供 `as_ptr(&self) -> *const u8`、`code_len(&self) -> usize`、`mapped_len(&self) -> usize`、`has_unwind(&self) -> bool`；
  - `#[cfg(test)]` 注入拒绝映射开关，验证 ACG/受限宿主失败路径优雅返回 `Err(ExecError::MapFailed(..))`。

## 测试与验收

- 泛型测试函数 `fn emit_add_boxed<M: MacroAssembler>(m: &mut M)` 证明不依赖具体架构的单态化可用。
- Windows x86-64 真机执行测试（通过 `ExecRegion` 映射并实际调用）：
  1. NaN-boxed `box_int32`/`unbox_int32`/`branch_tag`/`branch_is_double`/`box_object`/`unbox_pointer` 覆盖所有标签（含 `HOLE`、`NaN`、指针、`Int32`）；
  2. `add32_overflow`/`sub32_overflow` 正常与溢出（`i32::MAX + 1`、`i32::MIN - 1`）分支；
  3. `bump_alloc` 快路径推进 `JitContext::bump.cursor` 与溢出跳 `slow` 分支；
  4. `call_runtime` 经真实 `JitContext::runtime_table` 回调 Rust `extern "C"` 函数并核对返回值；
  5. `BlindingMode::Enabled` 加载敏感 64 位立即数，确认机器码字节中不出现原始立即数且执行结果精确还原；
  6. `ExecRegion` 配合 `UnwindSpec` 在 Windows x64 上成功注册并注销 `RtlAddFunctionTable`，`LiveCode` 计数归零，映射上限与拒绝映射错误路径全部覆盖。
- `boa/` 内：`cargo test -p boa_masm`、`cargo clippy -p boa_masm --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包不做 AArch64 编码器与实现（归 M-3）；不删除旧 `boa_engine/src/vm/jit/memory.rs`（旧 baseline 留到 J4-8 删除）；不接入 `boa_engine`（归 J6-1）。

## 状态

已完成全部实现、静态检查与实跑验收：

- **非测试源码净增**：+1435 行（`src/macro_asm/mod.rs` 241、`src/macro_asm/x64.rs` 511、`src/exec/mod.rs` 458、`src/exec/unwind.rs` 213，以及 `src/lib.rs` / `src/x64/{mod,encode}.rs` 净增 12 行；所有非测试函数 ≤ 60 行，测试源码 774 行）。
- **`unsafe` 边界**：`src/lib.rs` 非测试代码 `deny(unsafe_code)`（零 `unsafe`），`src/x64/` 与 `src/macro_asm/` 维持 `forbid(unsafe_code)`，仅 `boa_masm::exec`（`src/exec/`）允许 `unsafe` 且每处均带 `// SAFETY:` 注释，无 `unsafe impl Send/Sync`，非测试零 `unwrap()`。
- **核心交付**：
  1. `boa_masm::macro_asm`：`BaseMem<R>`、`TagCond`、`IntCond`、`BlindingMode`、`RegRoles<R>`、`MacroAssembler` trait（静态泛型单态化，无 `dyn`）及 `X64Regs` / `X64MacroAssembler`（含全 10 种 `ValueTag` 穷尽分支、`box_int32`/`unbox_int32`/`box_object`/`unbox_pointer`、溢出算术、5 指令无 scratch 64 位常量致盲、`call_runtime` 平台 ABI 与 Windows 32B shadow space、`bump_alloc` 8B 对齐快慢路径、`write_barrier` 过渡骨架、固定 T1 序言/尾声；并为 `Assembler<X64>` 补充 `ror` 编码）。
  2. `boa_masm::exec`：`CodeLimits`、`LiveCode`、`ExecError`、`UnwindSpec`（`for_fixed_prologue` 与 `emit_fixed_prologue` 字节级精确对应）、`ExecRegion`（严格 W^X、macOS `MAP_JIT` 回退、非 x86-64 icache 刷新、Windows x64 页内 `UNWIND_INFO`/`RUNTIME_FUNCTION` + `RtlAddFunctionTable`/`RtlDeleteFunctionTable` 全生命周期管理、测试用 `fail_next_map_for_test` 开关）。
  3. 单元测试：覆盖泛型 `emit_add_boxed<M: MacroAssembler>` 单态化、常量致盲机器码检查与真机还原、全 10 种 `ValueTag` 与 `branch_is_double`（含 `-0.0`、`NaN`、`HOLE`、指针）、溢出算术/比较、`bump_alloc`、`call_runtime`/`write_barrier` 真实 C ABI 回调、`UnwindSpec` 字节编码与 Windows x64 `RtlAddFunctionTable` 注册/执行/注销、`CodeLimits`/`MapFailed` 错误路径。
- **静态与实跑验收**：`cargo clippy -p boa_masm --all-targets -- -D warnings` 与 `cargo fmt -p boa_masm -- --check` 零警告通过；`cargo test -p boa_masm` 36/36 全部通过（0.07 s）。
