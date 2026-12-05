# J4-1 退役旧 Cranelift Baseline JIT（`vm/jit/`）并保留兼容外壳

**依赖**：Phase J3 收官（`0a4d346fe`，已合入本地 `main`）  
**规模**：M（净减约 −9,400 行，卸除 `boa_engine` 对 Cranelift / `region` / `wasmtime-internal-jit-icache-coherence` 依赖）  
**修改**：`boa/core/engine/Cargo.toml`、`boa/core/engine/src/vm/{mod.rs,jit/**(删除),jit_compat.rs(新增),code_block.rs,inline_cache/mod.rs,call_frame/tests.rs,opcode/{get/property.rs,set/property.rs,iteration/loop_ops.rs}}`、`boa/core/engine/src/{bytecompiler/mod.rs,code_cache.rs,object/jsobject.rs,value/{mod.rs,inner/nan_boxed.rs},builtins/{array/array_iterator.rs,iterable/mod.rs,object/for_in_iterator.rs},tests/{lazy.rs,reentrant.rs}}`、`crates/verve-electron/tests/jit.rs`

## 目标

按照 `docs/jit-v2/README.md` 锁定决定 #6 与 `03-frames.md`，在重构调用帧（`J4-2..4`）与接入新 T1/T2 JIT（`J6..7`）前彻底退役旧 Cranelift baseline `vm/jit/`，消除每条指令前的 `vm.jit.pending` 检查、卸除旧 Cranelift 编译依赖并显著加快后续迭代编译速度，同时保持宿主 `src/` / `crates/verve-dom` / `crates/verve-napi` / `examples/` **0 行修改**：

1. **删除旧 Cranelift 实现与依赖**：
   - 删除 `boa/core/engine/src/vm/jit/` 目录全部 22 个文件（约 9,600 行）；
   - `boa/core/engine/Cargo.toml`：`jit = []` 留空 feature，移除 `[dependencies]` 与 target dependencies 中仅旧 `vm/jit` 使用的 `cranelift-codegen`、`cranelift-frontend`、`cranelift-native`、`region`、`wasmtime-internal-jit-icache-coherence`、`libc`（核查 `boa_engine` 其他代码无直接使用；若 `boa/Cargo.toml` workspace 仍被 `boa_mir`/`boa_masm` 使用则保留 workspace 依赖，仅卸 `boa_engine` 自身依赖）；
2. **保留轻量兼容外壳（`vm/jit_compat.rs`）**：
   - 保留 `pub struct JitOptions`（原全部字段、`Default`、`from_env`、`apply_tier`、`from_lookup`）、`pub struct JitStats`（全 0 默认值）、`pub enum JitUnavailable`、`pub fn jit_unavailable() -> Option<JitUnavailable>`（返回 `None`）、`pub fn object_layout_checked() -> bool`（返回 `false`）；
   - `Vm` 仅保留 `#[cfg(feature = "jit")] pub(crate) jit_options: JitOptions`，提供 `Context::jit_options_mut()` 与 `Context::jit_stats()` 原签名；
   - 清除 `CodeBlock.jit`、`Vm::run_loop` 逐指令 `self.vm.jit.pending` 分支、`Vm::try_jit`、`push_frame`/`pop_frame`/`loop_ops`/`get/property.rs`/`set/property.rs` 中的旧 JIT 触发钩子，以及仅服务旧 Cranelift 的 `#[cfg(feature = "jit")]` 内部辅助方法（核查每个点，保留有测试覆盖或公共 API 所需者）；
3. **保留通用调用帧回归用例**：
   - 将原 `vm/jit/tests_call_frame.rs` 的 8 个通用调用帧/生成器/撤销 Proxy/跨 Realm/GC/异常栈回归用例（去掉旧 JIT 强制分支，改为在默认与 `BOA_GC_MOVE_ALL` 解释器下断言）迁入 `boa/core/engine/src/vm/call_frame/tests.rs`；
   - 更新 `boa/core/engine/src/tests/lazy.rs`（移除旧 Cranelift 强制编译断言或保留解释器惰性编译断言）、`boa/core/engine/src/tests/reentrant.rs`、`crates/verve-electron/tests/jit.rs`（过渡期断言 `HOT` 正确求值、`!layout_checked`、`compiled == 0`，注明 J6 T1 上线后恢复 `compiled > 0 && entries > 0`）。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` + 根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --lib --offline -- -D warnings`（验证不带 `jit` feature 也零警告）；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve-electron --test jit --features jit --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml --example jit_probe --features jit --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_engine --features jit --lib` 默认与真·炼狱 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 全绿；
  - `verve`、`verve-dom`、`verve-electron`（含 `tests/jit.rs`）、`verve-napi` 全绿。

## 状态

已完成。实测验收全部通过：
- 规模与约束：删除 `boa/core/engine/src/vm/jit/` 全部 30 个文件（−9,536 行），新增 `vm/jit_compat.rs`（+320 行），纯代码净减 **−9,341 行**（含 lockfile −9,567 行）；宿主 `src/`、`crates/verve-dom/`、`crates/verve-napi/`、`examples/`、`ci/style/large-files.txt` **0 行修改**；
- 静态与规范：双工作区 `cargo fmt --all --check`、5 条 `cargo clippy -- -D warnings`（含不带 `jit` feature 及 `jit_probe` example）全绿、`scripts/style-check.sh`（`style: ok`）；
- 单元测试：`boa_engine --features jit --lib` 默认 **1,331/1,331**（1.20s，含迁入 `vm/call_frame/tests.rs` 的全部 8 个通用调用帧回归用例）、真·炼狱（`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256`）**1,325/1,325**（15.42s，0 失败）；
- 宿主全套：`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231 + `tests/jit.rs` 3/3、`verve-napi` 2/2 全部通过。
