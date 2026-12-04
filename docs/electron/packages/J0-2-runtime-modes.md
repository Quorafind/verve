# J0-2 运行模式框架与 test262 差分脚本

**依赖**：无  **规模**：M  **修改**：`boa/core/gc/src/lib.rs`、`boa/core/engine/src/vm/jit/mod.rs`、`boa/core/engine/src/vm/mod.rs`、`boa/core/engine/src/context/mod.rs`、`src/embed.rs`、`scripts/test262-diff.sh`、对应单元测试

## 目标

落成 JIT v2 统一的运行模式解析与配置结构（见 `docs/jit-v2/08-verification.md`「运行模式」），先接到现有引擎和 `boa_gc` 上能生效的部分，并提供按模式运行并对比 test262 结果的脚本，为 J1–J7 的差分门打好基础。

## 背景（先读）

- `docs/jit-v2/08-verification.md`、`docs/jit-v2/rust-rules.md`
- `boa/core/engine/src/vm/jit/mod.rs`（`JitOptions`）
- `boa/core/gc/src/lib.rs`（`Allocator::manage_state`、`BoaGc`）
- `boa/tests/tester/src/main.rs`（`boa_tester` CLI）
- `src/embed.rs`（`jit_from_env`）

## 接口契约

1. **强类型选项（遵守 `rust-rules.md` §1，禁用 bool 组合）**：
   - `TierMode`（解析 `BOA_TIER`）：`Default`、`T0`（`"t0"`）、`T1Eager`（`"t1-eager"`）、`T2Eager`（`"t2-eager"`）。
   - `DeoptStress`（解析 `BOA_DEOPT_STRESS`）：`Off`、`First`（`"first"`）、`Random { seed: u64, probability: f64 }`（`"random:<seed>:<p>"`，`p` 限制在 `0.0..=1.0`）。
   - `GcZeal`（解析 `BOA_GC_ZEAL`）：`Off`、`Alloc`（`"alloc"`）、`Safepoint`（`"safepoint"`）、`FullEvery(u32)`（`"full:<n>"`，`n >= 1`）。
   - `HeapOptions`（公开在 `boa_engine::vm` 及 `boa_gc` 对应配置）：`zeal: GcZeal`、`move_all: bool`（`BOA_GC_MOVE_ALL`）、`verify: bool`（`BOA_HEAP_VERIFY`），支持 `HeapOptions::from_env()`。
   - `JitOptions`（扩展现有 `boa_engine::vm::JitOptions`，保持已有公开字段源码兼容）：新增 `tier: TierMode`、`t2_sync: bool`（`BOA_T2_SYNC`）、`deopt_stress: DeoptStress`、`invalidate_stress: bool`（`BOA_INVALIDATE_STRESS`）。
2. **映射到现有引擎的行为**：
   - `BOA_TIER=t0` -> `enabled = false`；
   - `BOA_TIER=t1-eager` 或 `t2-eager` -> `enabled = true`、`threshold = 0`、`background = false`；
   - `BOA_T2_SYNC=1` -> `background = false`；
   - 未设 `BOA_TIER` 时，保持 `BOA_JIT` / `BOA_JIT_THRESHOLD` / `BOA_JIT_BACKGROUND` 及 `VERVE_JIT*` 原有语义完全兼容；
   - `boa_gc`：`GcZeal::Alloc` 每次分配触发一次回收，`GcZeal::FullEvery(n)` 每 `n` 次分配触发一次回收；默认 `Off` 时不改变原有阈值回收行为。提供线程局部的配置 API（`boa_gc::set_zeal` / `boa_gc::zeal`），并支持从 `BOA_GC_ZEAL` 自动初始化。
   - `Context` 暴露 `heap_options(&self)` / `heap_options_mut(&mut self)`（不破坏现有 `Context` API）。
3. **test262 模式差分脚本** `scripts/test262-diff.sh`：
   - 用法：`scripts/test262-diff.sh [--suite <rel-path>] [--test262 <dir>] [--mode-a <env>] [--mode-b <env>]`
   - 默认在 `E:\test262` 上对比 `BOA_TIER=t0` 与 `BOA_TIER=t1-eager`，分别运行 `boa_tester` 输出 JSON 结果，按测试套件逐条对比通过/失败/忽略状态；存在差异时列出差异条目并以非 0 退出码退出（单列已知计时波动白名单如 `Atomics.notify` 提示重跑确认）。

## 验收

- 单元测试覆盖：`TierMode`、`DeoptStress`、`GcZeal`、`HeapOptions`、`JitOptions` 的所有合法与非法环境变量解析；`BOA_TIER=t0` 不编译、`BOA_TIER=t1-eager` 立即同步编译；`boa_gc` 的 `GcZeal::Alloc` 与 `GcZeal::FullEvery(n)` 按预期增加 `collections` 计数。
- `boa/` 内：`cargo test -p boa_gc`、`cargo test -p boa_engine --features jit --lib` 相关测试通过、`cargo clippy -p boa_gc -p boa_engine --all-targets -- -D warnings`（含与不含 `jit`）通过。
- 根目录：`cargo check -p verve --tests --features jit`、`cargo fmt --all --check`、`bash scripts/style-check.sh` 通过。
- `bash scripts/test262-diff.sh --suite test/language/expressions/addition` 在 `E:\test262` 上实际跑通且 0 差异。

## 不做

不在旧 `boa_gc` 上实现对象移动或堆校验器本体（只接选项框架与 zeal 触发）；不改动旧 baseline 的代码生成逻辑。

## 状态

已完成全部实现、静态检查与实跑验收：
- 静态检查：`boa_gc` / `boa_engine` 含与不含 `jit` 双轮 `clippy -D warnings`、`verve --tests --features jit` `cargo check`、`rustfmt --check`、`style-check.sh`、`bash -n scripts/test262-diff.sh` 均通过。
- 单元测试：`boa_gc` 38/38、`boa_engine --features jit --lib vm::options` 5/5、`vm::jit::option_tests` 5/5、`verve --features jit --lib embed` 4/4 全通过。
- 端到端 test262 差分（`E:/test262`，`test/language/expressions/addition`，48 条）：`BOA_TIER=t0` vs `BOA_TIER=t1-eager` **0 差异**；`BOA_TIER=t0` vs `BOA_TIER=t0 BOA_GC_ZEAL=full:50` **0 差异**。
