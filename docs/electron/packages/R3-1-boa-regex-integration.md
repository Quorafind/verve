# R3-1 接入 `boa_regex`（R1 字节码 VM + 惰性 R2 x86-64 JIT）双后端与 `RegExpExec` 快路径

**依赖**：Phase J3-C（`ProtectorKind::RegExpExec`）+ 已合入 `boa_regex`（R1/R2）+ `J4-1`（`8652530b0`）  
**规模**：M（非测试净增 ≤ 800 行，主要新增独立模块 `builtins/regexp/matcher.rs`）  
**修改**：`boa/core/regex/src/{vm.rs,jit/mod.rs}`、`boa/core/engine/Cargo.toml`、`boa/core/engine/src/builtins/regexp/{mod.rs,matcher.rs(新增),regexp_string_iterator.rs,tests.rs}`

## 目标

将已合入的零耦合正则引擎 `boa_regex`（R1 线性字节码 VM + R2 `boa_masm` x86-64 JIT）正式接入 `boa_engine`，消除 Latin-1 字符串正则匹配时的 UTF-16 加宽复制开销，并补齐 `@@search` / `@@split` / `@@matchAll` / `RegExpStringIterator` 的 `RegExpExec` protector 快路径，在 **100% 保持 test262 `RegExp` 零回归**的前提下大幅拉升 `tokenize`、`regex` 等正则基准性能（宿主 `src/` 与 `crates/*` **0 行修改**）：

1. **修复 `boa_regex` Unicode 代理对推进细节**：
   - 在 `boa/core/regex/src/vm.rs`（`Input` trait 新增 `advance(&self, pos: usize, uni: bool) -> usize`）及 `boa/core/regex/src/jit/mod.rs`（`JitInput` / `search_with_bt_cap` 与 `find_all`）中，当 `Flags::UNICODE` 启用且 UTF-16 切片当前位置为合法代理对（`0xD800..=0xDBFF` 后接 `0xDC00..=0xDFFF`）时，失败推进和空匹配推进步进 `2` 而非 `1`，防止搜索游标落入代理对中间。
2. **新增 `builtins/regexp/matcher.rs`（零回归双后端 `CompiledMatcher`）**：
   - `boa/core/engine/Cargo.toml` 引入 `boa_regex.workspace = true`、`boa_masm.workspace = true`（仅使用 `boa_masm::exec::LiveCode` 管理每线程正则 JIT 可执行代码池，默认 32 MiB 预算）；
   - 新增 `CompiledMatcher`：
     - `Fast { vm: boa_regex::CompiledRegex, jit: OnceCell<Option<boa_regex::JitRegex>>, hits: Cell<u8> }`；
     - `Regress(regress::Regex)`；
   - **零回归编译路由策略**：先由 `regress` 完成标准 ECMAScript 语法校验（确保所有非法语法报错与 Annex B 宽容语法与 test262 100% 一致）；仅当满足 `boa_regex` 语义 100% 等价子集条件（非 `v` flag、无命名捕获组 `(?<`、非 `u` 模式下需非 ASCII Unicode 大小写折叠的 `i+u` 组合、无 `\p`/`\P`、模式为有效 UTF-8 且 `boa_regex::CompiledRegex::compile` 成功，并仔细核查 `boa_regex` parser/compiler 对边界特性如 `\b`/`\B`、`^`/`$`、反向引用、lookbehind、量词空迭代、字符类等与 ES 规范的一致性）时走 `Fast` 后端，其余自动回退 `Regress`；
   - **Latin-1 零加宽直扫 + 惰性 R2 JIT**：`Fast` 后端对 `JsStrVariant::Latin1(bytes)` 直接调用 `find_latin1`（零 UTF-16 加宽、零 `WIDENED` TLS 拷贝！）；命中第 2 次且 `vm.can_jit()` 时惰性编译 `JitRegex` 存入 `OnceCell`（若 `StepLimitExceeded` 或不可 JIT 则透明退回 R1 VM）；
   - 提供统一匹配接口：`find_next_match`（返回轻量 `RegexMatch { start, end, captures }`，支持 `JsString` 直接传入避免 Latin-1 加宽）、`named_groups` 迭代（仅 `Regress` 路径存在）、以及测试诊断辅助（验证命中 `Fast` / `JitRegex` 路径）。
3. **接入 `builtins/regexp/mod.rs` 并补齐 `RegExpExec` protector 快路径**：
   - 将 `RegExp.matcher` 与线程局部 `COMPILED` 缓存切换为 `Rc<CompiledMatcher>`，所有 `exec`/`test`/`@@match`/`@@replace` 热路径全面享受到 Latin-1 零加宽 + R2 JIT；
   - 补齐 `RegExp::search`（`fast_regexp_for_exec` 命中时直接查首个匹配下标，无须修改/读回 `lastIndex` 外层协议）、`RegExp::split`（在 `RegExpExec` protector 完好、实例为默认 `RegExp` 形状且 `constructor` 未篡改时直扫拆分）、`RegExp::match_all` 与 `RegExpStringIterator::step`（在 `fast_regexp_for_exec` 命中时直接执行 matcher 构造结果数组并更新 `lastIndex`，跳过可观察 `exec` 查找与调用）；
   - 严控 `builtins/regexp/mod.rs` 行数，尽量保持净减或持平（新逻辑放 `matcher.rs`）。
4. **单元测试**：
   - 在 `boa/core/regex/src/tests.rs` 新增 Unicode 代理对失败推进测试；
   - 在 `boa/core/engine/src/builtins/regexp/tests.rs` 新增双后端路由、Latin-1 零加宽 R2 JIT 触发、回退 `regress`、`RegExpExec` protector 失效回退（`search`/`split`/`matchAll` 覆写 `RegExp.prototype.exec` 必须可观察！）专项测试。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` + 根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_regex -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_regex`、`boa_engine --features jit --lib` 默认与真·炼狱 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 全绿；
  - `scripts/test262-diff.sh` 完整覆盖 `test/built-ins/RegExp`（1,879 项）与 `test/built-ins/String/prototype/replace`、`split`、`match`、`matchAll`、`search` 0 差异 0 回归！

## 状态

已完成。实测验收全部通过：
- 静态与规范：双工作区 `cargo fmt --all --check`、2 条 `cargo clippy -- -D warnings` 全绿、`scripts/style-check.sh`（`style: ok`）；宿主 `src/`、`crates/*`、`ci/style/large-files.txt` **0 行修改**，`builtins/regexp/mod.rs` 净减约 80 行；
- 单元测试：`boa_regex` **18/18**（含 Unicode 代理对推进专项）、`boa_engine --features jit --lib` 默认 **1,334/1,334**（1.12s，含双后端路由 + 惰性 R2 x86-64 JIT 触发 + `search`/`split`/`matchAll` protector 失效回退测试）、真·炼狱（`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256`）**1,328/1,328**（10.53s）；
- 宿主全套：`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231、`verve-napi` 2/2 全部通过；
- 真·炼狱 `test262-diff.sh` 6 套共 **2,173 项**（`RegExp` 1,865/1,879 与基线完全一致，`prototype` 485/487 0 失败、`Symbol.search` 23/23、`Symbol.split` 44/44、`Symbol.match` 53/53、`Symbol.matchAll` 26/26、`Symbol.replace` 70/70、`String.prototype.replace` 55/55、`split` 120/120、`match` 49/51、`matchAll` 25/25、`search` 43/43）：全部 **0 差异、0 回归、0 panic**。
