# R2 `boa_regex` x86-64 正则 JIT 编译器与执行跳板

**依赖**：R1（`boa_regex`）、M-1/M-2（`boa_masm` x64 + W^X `ExecRegion` + Windows unwind）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/regex/Cargo.toml`、`boa/core/regex/src/lib.rs`、`boa/core/regex/src/vm.rs`、`boa/core/regex/src/jit/**`

## 目标

基于已合入的 `boa_regex` 线性字节码（R1）与 `boa_masm`（M-1/M-2），实现面向 x86-64 的正则机器码编译器（JIT）与显式回溯栈执行跳板，使常见正则模式（包括 `scripts/js-bench/bench.js` 的 `TOKEN_PATTERN` sticky 词法扫描与 `regex` 邮箱/日期模式）可由 W^X 原生机器码直接执行，复杂模式透明回退 R1 VM，且语义与 R1 VM / Node v22 冻结结果 100% 逐位一致。

## 背景（先读）

- `docs/jit-v2/07-runtime-extras.md`（正则 R2 一节）
- `docs/jit-v2/rust-rules.md`（§0 不参考其他引擎源码、§1 newtype 与穷尽 enum、§3 unsafe 仅允许出现在 `trampoline.rs` 且带 `// SAFETY:`、`offset_of!` 常量断言）
- `boa/core/regex/src/ir.rs`、`boa/core/regex/src/char_class.rs`、`boa/core/regex/src/vm.rs`、`boa/core/regex/src/tests.rs`
- `boa/core/masm/src/x64/mod.rs`、`boa/core/masm/src/exec/mod.rs`

## 接口契约

1. **依赖与安全边界**：
   - `boa/core/regex/Cargo.toml` 仅新增 workspace 内 `boa_masm.workspace = true`（零新增外部 crate、零额外二进制依赖）。
   - `boa/core/regex/src/jit/compile.rs` 与其他全部模块均保持 `#![forbid(unsafe_code)]`；
   - **唯一允许 `unsafe` 的模块**为 `boa/core/regex/src/jit/trampoline.rs`（仅包含 1 处 `unsafe` 入口调用 `ExecRegion::as_ptr()` 转换后的 `extern "C" fn(*mut JitMatchState) -> u32`，并附完整 `// SAFETY:` 注释），严格遵守 `rust-rules.md` §3。
2. **统一 ABI 状态结构（`#[repr(C)]`，`const` `offset_of!` 断言）**：
   - `JitMatchState` 仅作为唯一指针参数传入机器码（Windows x64 经 `rcx`、SysV x64 经 `rdi`），字段偏移由 `core::mem::offset_of!` 静态断言导出：
     - `input_ptr: *const u8`（Latin-1 按 `u8`、UTF-16 按 `u16` 首地址）
     - `input_len: usize`（码元数）
     - `start_pos: usize`
     - `match_start: usize`、`match_end: usize`
     - `captures_ptr: *mut i64`（`2 * capture_count` 槽，`-1` 表示未参与捕获；与 `Match::captures` 双向转换）
     - `capture_slots: usize`
     - `bt_stack_ptr: *mut u64`、`bt_cap: usize`、`bt_sp: usize`（显式堆外回溯栈，每帧固定槽位记录 `choice_pc`/`pos`/range 边界或 undo 信息；溢出即返回 `JitStatus::StackOverflow` 触发透明回退 R1 VM，绝不栈溢出）
     - `marks_ptr: *mut i64`、`mark_count: usize`（`SetMark` / `CheckProgress` 零宽防死循环槽）
     - `steps_left: u64`（步数保护，归零返回 `JitStatus::StepLimit` 对应 `RegexError::StepLimitExceeded`）
     - `status: u32`（`JitStatus`: `NoMatch = 0`、`Matched = 1`、`StepLimit = 2`、`StackOverflow = 3`）
3. **JIT 可编译子集判定与双宽单态化编译（`src/jit/compile.rs`）**：
   - `can_jit(program: &Program) -> bool`：判定是否为 JIT 支持子集：
     - 完整支持：`MatchChar`、`MatchCharNoCase`（ASCII 折叠）、`MatchLiteral`（含忽略大小写 ASCII）、`MatchAny`（`dot_all` / 非 `dot_all` 跳过 `\n`/`\r`/`\u{2028}`/`\u{2029}`）、`MatchClass`（ASCII 128 位位图快路径 + 非 ASCII 范围列表）、`RepeatCharGreedy`、`RepeatClassGreedy`、`RepeatAnyGreedy`（紧凑原地循环，推进时不压每步回溯帧，仅在循环后压 1 条范围回溯帧！）、`AnchorStart`、`AnchorEnd`（含 `multiline`）、`WordBoundary`（`\b`/`\B`）、`Split`、`Jump`、`SaveStart`、`SaveEnd`、`ClearCaptures`、`SetMark`、`CheckProgress`、`Match`；
     - 遇到 `Backref`、`Lookaround`、或开启 `Flags::UNICODE`（需要代理对解码）时返回 `false`，透明回退 R1 VM。
   - 按 `ElemWidth { Latin1, Utf16 }` 参数化生成两份 x86-64 机器码（或按需编译，共享同一编译逻辑），Latin-1 读 `u8` 零拷贝、UTF-16 读 `u16`；
   - 序言保存非易失寄存器（Windows x64 与 SysV x64 按 `#[cfg(windows)]` 严格对齐 16 字节栈并生成 `boa_masm::exec::UnwindSpec`），绑定 `ExecRegion::new(&code, live, Some(unwind))`；
   - 支持 `Prefilter`（`StartAnchor`、`LiteralPrefix`、`AsciiStartBitmap`）与 `STICKY` 严格锚定搜索外壳。
4. **公开 API（`boa_regex` 重导出）**：
   - `JitRegex`：
     - `CompiledRegex::can_jit(&self) -> bool`
     - `CompiledRegex::compile_jit(&self, live: &Rc<LiveCode>) -> Option<JitRegex>`（不支持模式或非 x86-64 目标或 `ExecRegion` 预算耗尽时返回 `None`）
     - `JitRegex::code_len_latin1(&self) -> usize`、`code_len_utf16(&self) -> usize`
     - `JitRegex::find_latin1(&self, input: &[u8], start: usize) -> Option<Match>`
     - `JitRegex::find_utf16(&self, input: &[u16], start: usize) -> Option<Match>`
     - `JitRegex::find_str(&self, input: &str, start_utf16: usize) -> Option<Match>`
     - `JitRegex::find_latin1_with_limit(&self, input: &[u8], start: usize, max_steps: u64) -> Result<Option<Match>, RegexError>`
     - `JitRegex::find_utf16_with_limit(&self, input: &[u16], start: usize, max_steps: u64) -> Result<Option<Match>, RegexError>`
     - `JitRegex::find_all_latin1(&self, input: &[u8]) -> Vec<Match>`
     - `JitRegex::find_all_utf16(&self, input: &[u16]) -> Vec<Match>`
     - `JitRegex::is_match_latin1(&self, input: &[u8]) -> bool`、`is_match_utf16(&self, input: &[u16]) -> bool`
   - 若 JIT 运行时遭遇 `JitStatus::StackOverflow`（例如极深回溯超出预分配缓冲），自动回退到内置 R1 VM 完成精确求值，调用方零感知。

## 测试与验收

- 全面差分单元测试（`boa/core/regex/src/jit/tests.rs`）：
  1. **R2 JIT vs R1 VM 逐位差分矩阵**：覆盖字面量、忽略大小写、`^`/`$`/`m`、`.`/`s`、`\b`/`\B`、字符类（含取反与非 ASCII UTF-16 范围）、交替最左优先（`a|ab`）、贪婪与懒惰量词、嵌套捕获组清空（`(?:(a)|(b))+`）、零宽重复防死循环（`(?:a*)*`、`(?:)+`）、`y` sticky 标志，在 Latin-1 与 UTF-16 上均与 R1 VM 100% 逐位一致；
  2. **真实基准模式差分**：`TOKEN_PATTERN`（518B / 294 tokens，`y` 标志全量扫描）与 `regex` 基准（`(\w+)@(\w+)\.com` 20 邮箱、`\d{4}-\d\d-\d+` 20 日期替换）均确认走 JIT 编译成功（`compile_jit().is_some()`）且输出与 R1 VM 及 Node v22 冻结结果 100% 一致；
  3. **保护与回退专项**：
     - 灾难性回溯 `(a+)+b` 在 `max_steps` 截断下准确返回 `Err(RegexError::StepLimitExceeded)`；
     - 极小 `bt_cap` 测试钩子验证 `StackOverflow` 透明回退 R1 VM 仍返回精确匹配；
     - 不支持模式（`Backref`、`Lookaround`、`u` 模式）确认 `can_jit() == false` 且 `compile_jit().is_none()`；
     - `CodeLimits` 预算不足时 `compile_jit()` 优雅返回 `None` 不 panic；
     - Windows x64 `ExecRegion` 启用 `UnwindSpec` 校验注册成功且析构后 `LiveCode::live_bytes() == 0`。
- `boa/` 内：`cargo test -p boa_regex`、`cargo clippy -p boa_regex --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，`unsafe` 仅限 `jit/trampoline.rs`。

## 不做

- 不修改 `boa_engine/src/builtins/regexp/`（引擎接入归 R3 / J3 之后）；
- 不做 AArch64 机器码后端（先按决定 5 完成 x86-64，非 x86-64 目标 `compile_jit()` 返回 `None`）；
- 不把 `Backref` / `Lookaround` / `Unicode` 代理对硬塞进第一版 JIT（透明回退 R1 VM）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：
- 新增 `boa/core/regex/src/jit/{abi,trampoline,compile,mod,tests}.rs`，更新 `lib.rs`、`char_class.rs`、`vm.rs` 及原有模块 `#![forbid(unsafe_code)]` 安全边界（`unsafe` 唯一收口在 `jit/trampoline.rs` 的 1 处 `extern "C"` 入口调用，附完整 `// SAFETY:` 注释）。
- 实现 `#[repr(C)] JitMatchState`（`core::mem::offset_of!` 编译期断言）、纯叶函数双宽（Latin-1 / UTF-16）x86-64 机器码编译器（支持 Win64/SysV callee-saved 寄存器保存、16 字节对齐固定栈帧与 `UnwindSpec::for_fixed_prologue`）、显式堆外回溯栈（`TAG_CHOICE` / `TAG_RANGE` / `TAG_UNDO_CAP` / `TAG_UNDO_MARK` + 二分派发）、步数保护（`StepLimitExceeded`）与 `StackOverflow` 透明回退 R1 VM。
- 非测试净增 1,437 行（≤ 1,500 行），R2 新增/修改非测试函数最大 71 行（≤ 80 行）；实测 `cargo test -p boa_regex` **17/17 通过**（含 R2 x64 JIT vs R1 VM / Node v22 黄金值逐位差分、`TOKEN_PATTERN` 294 tokens、`regex` 20 邮箱 & 20 日期替换、步数保护、栈溢出透明回退与 Windows unwind 析构 `LiveCode::live_bytes() == 0`）；`cargo fmt --all --check`、`cargo clippy -p boa_regex --all-targets -- -D warnings` 与 `scripts/style-check.sh` 均零警告通过。
