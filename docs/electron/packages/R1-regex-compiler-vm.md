# R1 自研 ECMAScript 正则编译器与 Rust 回溯执行器

**依赖**：无（独立线，不依赖 `boa_engine`；引擎接入在 J3 之后）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/core/regex/src/**`

## 目标

新建零引擎依赖的 `boa_regex` crate（放在 `boa/core/regex/`），实现 ECMAScript 正则表达式的解析器、线性字节码编译器、预过滤优化（字面量前缀、首字符集合、锚点、单字符贪婪循环无回溯栈）以及双特化（Latin1 `&[u8]` 与 UTF-16 `&[u16]`）显式栈回溯执行器，为后续 R2 正则 JIT（`boa_masm`）和 R3 内建快路径打底，彻底解决现有 `regress` 在 `tokenize` 与 `regex` 基准上的瓶颈。

## 背景（先读）

- `docs/jit-v2/07-runtime-extras.md`（正则一节）
- `docs/jit-v2/09-stages.md`（R1–R3）
- `docs/jit-v2/rust-rules.md`（§0 不复制其他引擎源码、§1 newtype 与穷尽 enum、§6 arena/表驱动、零 `unsafe`）
- `scripts/js-bench/bench.js`（查看 `tokenize` 与 `regex` 两个基准用到的真实正则模式）

## 接口契约

- 全 crate `#![forbid(unsafe_code)]`，非测试 `#![cfg_attr(not(test), forbid(clippy::unwrap_used))]`，仅依赖 `bitflags`（零外部正则 crate 依赖）。
- **标志位**（`bitflags`）：`Flags`：`GLOBAL (g)`、`IGNORE_CASE (i)`、`MULTILINE (m)`、`DOT_ALL (s)`、`UNICODE (u)`、`STICKY (y)`、`INDICES (d)`。
- **错误类型**：`RegexError { Syntax { pos: usize, message: &'static str }, Unsupported(&'static str), TooComplex, StepLimitExceeded }`（`Display` + `Error`）。
- **解析与 AST（`src/parser.rs`）**：
  - 按 ECMAScript 规范支持：字面量字符、`.`、转义（`\d \D \w \W \s \S \n \r \t \f \v \0 \xHH \uHHHH \u{H+} \cX` 与身份转义）、字符类 `[abc]` / `[^a-z0-9]` / 范围与类内简写、锚点 `^ $ \b \B`、交替 `a|b`、捕获组 `(...)`、非捕获组 `(?:...)`、命名捕获组 `(?<name>...)`、数字反向引用 `\1..\99`、正负前瞻 `(?=...)` / `(?!...)`、正负后顾 `(?<=...)` / `(?<!...)`、量词 `* + ? {n} {n,} {n,m}` 及其懒惰形式 `*? +? ?? {n,m}?`。
- **字节码与优化编译（`src/ir.rs` & `src/compiler.rs`）**：
  - 线性字节码 `Program`（`Vec<Inst>` + `CharClassTable` + 捕获组计数 + 命名捕获映射 + 预过滤元数据 `Prefilter`）：
    - `Prefilter::None | LiteralPrefix(Vec<u16>) | AsciiStartBitmap([u64; 2]) | StartAnchor`；
    - 编译期优化：
      1. 合并连续字面量字符为 `MatchLiteral`（支持区分/忽略大小写）；
      2. 自动提取确定性字面量前缀或 128 位 ASCII 首字符位图（`AsciiStartBitmap`）加速无锚点搜索跳跃；
      3. 单字符/单字符类的贪婪量词（如 `\s+`、`[A-Za-z0-9_]+`、`\d+`、`[^\n]*`）编译为专用紧凑指令 `RepeatCharGreedy` / `RepeatClassGreedy`（循环推进时不向回溯栈压每一步帧，仅记 `[min_pos, cur_pos]` 范围，极大降低回溯栈分配与 `tokenize` 扫描成本！）；
      4. 空匹配防死循环保护（ECMAScript 规范 RepeatMatcher 零宽度进度检查指令 `ResetMark` / `CheckProgress`）。
- **双特化显式栈执行器（`src/vm.rs`）**：
  - 统一 `Input` trait 单态化 `Latin1Input(&[u8])` 与 `Utf16Input(&[u16])`（零拷贝扫描 Latin1，无需像 `regress` 那样把 Latin1 扩成 UTF-16！）；
  - 显式回溯栈（绝不 Rust 递归，防止恶意正则栈溢出），支持可配置步数保护（`max_steps`）防止灾难性回溯卡死；
  - `CompiledRegex` 公开 API：
    - `CompiledRegex::compile(pattern: &str, flags: Flags) -> Result<Self, RegexError>`
    - `find_latin1(&self, input: &[u8], start: usize) -> Option<Match>`
    - `find_utf16(&self, input: &[u16], start: usize) -> Option<Match>`
    - `find_str(&self, input: &str, start_utf16: usize) -> Option<Match>`
    - `is_match_latin1` / `is_match_utf16`
    - `sticky`（`y` 标志）只在 `start` 精确尝试，不向后滑窗搜索！
    - `Match { pub range: (usize, usize), pub captures: Vec<Option<(usize, usize)>> }`，提供 `group(&self, index: usize)` 与 `named_group(&self, regex: &CompiledRegex, name: &str)`。

## 测试与验收

- 全面单元测试（`src/tests.rs`）：
  1. 全部语法与标志：`g`/`i`/`m`/`s`/`y`、交替优先级（ECMAScript 最左优先，不是最长优先！）、贪婪与懒惰量词、嵌套捕获组（重复迭代时内层捕获按规范清空！）、命名捕获、反向引用（含未参与捕获的 `\1` 匹配空串）、前瞻/后顾、边界 `\b`/`\B`、零宽重复（`(?:a*)*`、`/(?:)+/` 不死循环！）；
  2. 优化路径专项验证：确认字面量前缀、ASCII 首字符位图、单字符/类贪婪循环指令被实际生成且与无优化语义 100% 一致；
  3. Latin1 与 UTF-16 双特化一致性测试（同一批 ASCII 字符串在 `find_latin1` 与 `find_utf16` 上结果逐位一致；含中文/代理对 UTF-16 文本精确匹配）；
  4. **真实基准模式差分测试**：直接测试 `scripts/js-bench/bench.js` 中的 `TOKEN_PATTERN`（sticky `y` 标志全量扫描）与 `(\w+)@(\w+)\.com` / `\d{4}-\d\d-\d+`，结果与 Node v22 冻结输出 100% 一致！
  5. 语法错误与恶意回溯保护测试：非法正则返回 `Err(RegexError::Syntax)`，不 panic。
- `boa/` 内：`cargo test -p boa_regex`、`cargo clippy -p boa_regex --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零 `unsafe`。

## 不做

本包不修改 `boa_engine/src/builtins/regexp/`（引擎接入归后续包）；不做机器码 JIT（归 R2）；不覆盖 Unicode Property Escapes `\p{...}`（可先返回 `RegexError::Unsupported`，后续接入 `icu_properties`）。

## 状态

**已完成**（仅修改 `boa/core/regex/src/**` 与本任务书；零外部正则 crate 依赖，全 crate `#![forbid(unsafe_code)]`，非测试 `#![cfg_attr(not(test), forbid(clippy::unwrap_used))]`）。

### 模块结构与行数统计（`cargo fmt` 后）

| 模块文件 | 行数 | 最大函数长度 | 职责摘要 |
| --- | ---: | ---: | --- |
| `boa/core/regex/src/lib.rs` | 55 | 10 (`fmt`) | crate 属性、`RegexError`（`Display` + `Error`）与全部公开重导出 |
| `boa/core/regex/src/flags.rs` | 50 | 20 (`parse`) | `Flags`（`g/i/m/s/u/y/d`）与 `Flags::parse` |
| `boa/core/regex/src/ir.rs` | 176 | 3 (`is_positive`) | 强类型 ID、`LookaroundKind`、21 条紧凑指令 `Inst`、`Prefilter`、`Program` |
| `boa/core/regex/src/char_class.rs` | 140 | 27 (`add_shorthand`) | 128 位 ASCII 位图 + 非 ASCII 区间字符类、`canonicalize`、`\d/\w/\s` 简写 |
| `boa/core/regex/src/compiler.rs` | 233 | 69 (`apply_quant`) | `MatchLiteral` 字面量合并、贪婪单原子循环指令生成、零宽进度与清捕获、`Prefilter` 提取 |
| `boa/core/regex/src/parser.rs` | 383 | 54 (`group`) | 单趟递归下降 ECMAScript 正则解析与字节码直编（含嵌套深度上限、逆向后顾、命名捕获查重） |
| `boa/core/regex/src/vm.rs` | 463 | 63 (`step_inst`) | `[u8]` Latin-1 与 `[u16]` UTF-16 双静态单态化显式栈回溯 VM、增量 undo 日志、步数上限保护 |
| **非测试合计** | **1,500** | **69 (≤ 80)** | **相对原 `lib.rs`（4 行）净增 +1,496 行（≤ 1,500 行红线）** |
| `boa/core/regex/src/tests.rs` | 452 | 65 | 全面单元测试 + Node `v22.21.1` 冻结黄金对照（`TOKEN_PATTERN` 518B/294 tokens、`regex` 基准 20 邮箱 + 20 日期） |

### 公开 API 与验证结果

- 公开类型与方法：`Flags`（`parse`）、`RegexError`、`CharClass`（`new`/`ascii_only_bitmap`/`matches_u8`/`matches_u32`）、`Pc`/`ClassId`/`MarkId`/`GroupId`/`SubProgramId`/`LookaroundKind`/`Inst`/`Prefilter`、`DEFAULT_MAX_STEPS`、`Match`（`group`/`named_group`）、`CompiledRegex`（`compile`/`flags`/`capture_count`/`named_groups`/`prefilter`/`instructions`/`find_latin1`/`find_utf16`/`find_str`/`find_latin1_with_limit`/`find_utf16_with_limit`/`is_match_latin1`/`is_match_utf16`/`find_all_latin1`/`find_all_utf16`）。
- 验证：`cargo test -p boa_regex` 11/11 通过（含 Node `v22.21.1` 冻结 `TOKEN_PATTERN` 与 `regex` 基准对照）；`cargo fmt --all --check`、`cargo clippy -p boa_regex --all-targets -- -D warnings` 与 `scripts/style-check.sh` 均 0 警告 0 错误通过（已提交至 `jit-v2/main`）。
