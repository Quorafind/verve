# M-1 `boa_masm` x86-64 汇编器与标签回填

**依赖**：无（独立线，可与 J0/J1 并行）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/Cargo.toml`、`boa/core/masm/`

## 目标

新建零生产依赖的 `boa_masm` crate（放在 `boa/core/masm/`），实现泛型 `Arch` / `Assembler<A>` 框架、标签与 rel32 回填机制，以及依据 Intel SDM 自研编码的 x86-64 指令编码器，为后续 M-2（`MacroAssembler` + 可执行内存）、T1 模板 JIT、CacheIR stub 编译器和正则 JIT 打基础。

## 背景（先读）

- `docs/jit-v2/05-baseline.md`（`boa_masm` 一节）
- `docs/jit-v2/rust-rules.md`（§0 不移植别的引擎、§1 newtype 与穷尽 enum、§3 unsafe 边界、§9 交叉校验）
- `boa/Cargo.toml`

## 接口契约

1. **核心抽象**（`src/lib.rs`）：
   - `Label(u32)` newtype；
   - `Arch` trait：`type Gpr: Copy + Eq + fmt::Debug;`、`type Fpr: Copy + Eq + fmt::Debug;`、`type Cond: Copy + Eq + fmt::Debug;`；
   - `AsmError` 枚举（如 `UnboundLabel(Label)`、`DuplicateBind(Label)`、`DispOutOfRange`）；
   - `Assembler<A: Arch>`：维护 `buf: Vec<u8>`、标签状态（`Unbound(Vec<Fixup>) | Bound(usize)`）、创建标签 `new_label()`、绑定标签 `bind(label)`、查询当前偏移 `offset()`、完成输出 `finish() -> Result<Vec<u8>, AsmError>`（检查所有标签已绑定）。
2. **x86-64 编码器**（`src/x64/`，按 Intel SDM 编码表自行实现，不复制任何其他引擎源码）：
   - 寄存器：`Gpr`（`Rax..R15`）、`Xmm`（`Xmm0..Xmm15`）、`Cond`（16 个标准条件码）、`Scale`（`X1 | X2 | X4 | X8`）、`Mem`（基址+位移、基址+变址*比例+位移，正确处理 REX.W/R/X/B、`Rsp/R12` SIB、`Rbp/R13` disp8=0 特殊情况）。
   - 指令集（覆盖 T1 与 CacheIR 所需 ~60 种形式）：
     - 传送与扩展：`mov_rr`, `mov_rm`, `mov_mr`, `mov_ri64`, `mov_ri32`, `mov32_rr`, `mov32_rm`, `mov32_mr`, `mov32_ri`, `mov8_mr`, `movzx_rm8`, `movzx_rm16`, `movsx_rm8`, `movsx_rm16`, `movsxd_rr`, `lea`, `push_r`, `pop_r`, `xchg_rr`；
     - 整数运算与位操作：`add`, `sub`, `and`, `or`, `xor`, `cmp`（64 位与 32 位：`rr`, `rm`, `mr`, `ri`）、`test_rr`/`test_ri`/`test32_rr`/`test32_ri`、`imul_rr`/`imul_rri`/`imul32_rr`、`neg`/`not`、`shl`/`shr`/`sar`（`cl` 与 `imm8`，64 位与 32 位）、`cdq`/`cqo`、`idiv_r`/`idiv32_r`、`cmovcc_rr`、`setcc_r`；
     - 控制流：`jmp(Label)`, `jcc(Cond, Label)`, `jmp_r`, `call_r`, `call_rel(Label)`, `ret`, `nop`, `int3`, `ud2`；
     - SSE2 标量浮点：`movsd_rr/rm/mr`, `movq_gx/xg`, `addsd/subsd/mulsd/divsd/sqrtsd`, `ucomisd`, `cvtsi2sd_32/64`, `cvttsd2si_32/64`, `xorpd`, `andpd`。
   - **纯安全库代码**：`boa_masm` M-1 编码器模块本身零 `unsafe`（执行测试里的可执行内存映射仅限 `#[cfg(test)]` 并带 `// SAFETY:` 注释）。

## 测试与验收

- **已知精确字节向量测试**：覆盖每类指令的普通寄存器、高位扩展寄存器（`R8..R15`、`Xmm8..Xmm15`）、特殊编码寄存器（`Rsp`/`Rbp`/`R12`/`R13`）及边界立即数（`0`, `-1`, `127`, `-128`, `128`, `i32::MIN`, `i32::MAX`, `u64::MAX`）。
- **离线交叉反汇编校验**：测试中调用本机 `llvm-objdump`（`-D -b binary -m i386:x86-64 --x86-asm-syntax=intel`）对编码产出的全部指令形式进行反汇编交叉核对（若环境无 `llvm-objdump` 则给出清晰跳过提示，但本机已确认有 `llvm-objdump.exe` 必须实跑通过）。
- **标签与回填测试**：前向跳转、后向跳转、多处跳同一标签、嵌套循环、未绑定标签报错、重复绑定报错。
- **x86-64 真机执行测试**（`#[cfg(all(test, target_arch = "x86_64"))]`）：动态汇编并实际执行整数算术、条件分支迭代 `fib(n)`、SSE2 `f64` 运算与 `movq_gx/xg` 位传递、通过 `call_r` 调用 Rust `extern "C"` 函数，核对返回值完全一致。
- `boa/` 内：`cargo test -p boa_masm`、`cargo clippy -p boa_masm --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 新增源码净增（不含测试）≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包不做 `MacroAssembler` trait、不做生产用 `exec` 模块和 Windows unwind 注册（归 M-2）；不做 AArch64 编码器（归 M-3）；不引入 `iced-x86` 等外部网络新依赖（离线环境以 `llvm-objdump` + 字节向量 + 真机执行做三重校验）。

## 状态

已实现（待主控汇总执行 `cargo test -p boa_masm`）。

- **非测试源码行数**：共 1423 行（净增 1420 行，≤ 1500 行上限；单函数均 ≤ 80 行；库代码零外部依赖、零 `unsafe`、零 `unwrap()`）：
  - `boa/core/masm/src/lib.rs`（275 行）：`Label`、`Arch`、`AsmError`、`Assembler<A>`、标签状态机 `LabelState::Unbound(Vec<Fixup>) | Bound(usize)` 与 `rel32` 前/后向回填。
  - `boa/core/masm/src/x64/reg.rs`（332 行）：`X64`、`Gpr`、`Xmm`、`Cond`、`Scale`、`Mem`（`base` / `disp` / `indexed` / `try_indexed`，禁止 `Rsp` 作为 `SIB` 变址）。
  - `boa/core/masm/src/x64/encode.rs`（262 行）：Intel SDM `REX`（含 `spl`/`bpl`/`sil`/`dil` 空 `0x40` 强制前缀）、`ModR/M`、`SIB`（`Rsp`/`R12` 必发 `0x24`、`Rbp`/`R13` 零位移发 `mod=01 + disp8=0`）、ALU / Shift / SSE2 底层编码原语。
  - `boa/core/masm/src/x64/mod.rs`（554 行）：`Assembler<X64>` 全部 122 个公开指令方法，完整覆盖传送扩展、64/32 位 ALU、乘除移位单目、条件传送/置位、控制流及 SSE2 标量浮点。
- **三重验证测试**：`boa/core/masm/src/x64/tests.rs`（1265 行），包含精确字节向量测试、标签回填与报错测试、最小 ELF64 封装调用本机 `llvm-objdump -d --x86-asm-syntax=intel` 交叉反汇编校验，以及 `#[cfg(target_arch = "x86_64")]` W^X 真机执行测试（整数算术与内存、迭代 `fib(n)`、SSE2 `f64` 与 `movq_gx/xg`、跨 ABI `call_r` 间接调用 Rust `extern "C"` 回调）。
- **静态检查**：`cargo clippy --manifest-path boa/Cargo.toml -p boa_masm --all-targets -- -D warnings` 与 `cargo fmt --manifest-path boa/Cargo.toml -p boa_masm -- --check` 零警告通过。
- **实跑验收**：主控补上剥离 LLVM 22 `llvm-objdump` 行尾 `# ...` 注释后，`cargo test -p boa_masm` 20/20 全部通过（0.07 s），覆盖字节向量、标签回填、ELF64 `llvm-objdump` 反汇编交叉核对与 Windows x86-64 W^X 真机执行测试。
