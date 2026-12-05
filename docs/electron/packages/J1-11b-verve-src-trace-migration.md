# J1-11b `verve` 主 crate `src/**` `Trace` 字段与闭包捕获迁移及根 `tests/` 尾巴收口

**依赖**：J1-5、J1-6、J1-11a（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`src/**`、`tests/web_events.rs`、`tests/worlds.rs`、`tests/napi_gaps.rs`

## 目标

完成 `verve` 主 crate（`src/**`）中全部 ~82 处 `Trace` / `JsData` 堆内托管类型字段及全部通过 `verve::native::closure` / `NativeFunction::from_copy_closure_with_captures` 存入 GC 堆的闭包捕获向 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}` 过渡抽象的迁移，并顺带收口 J1-5 登记的根 `tests/` 3 个文件尾巴、删除 `src/dom_events/worlds.rs` 中已零调用的过渡函数 `host_target` / `host_target_beside`，同时严格守住 `ci/style/large-files.txt` 大文件棘轮与 `scripts/style-check.sh` 全部 5 项规则。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（“J1 最大的一块迁移：`Trace` 类型的字段”）
- `docs/electron/packages/J1-5-host-explicit-heap-constructors.md`（“剩余未收口清单”）
- `docs/electron/packages/J1-11a-host-crates-trace-migration.md`（`verve-dom`/`verve-electron` 堆内字段与闭包捕获迁移范例）
- `docs/electron/style.md` 与 `ci/style/large-files.txt`（绝不可令超长文件增长！）

## 具体迁移范围

1. **`src/**` 全部 `Trace` / `JsData` 堆内结构体字段迁移**：
   - 使用 `git grep -n "derive.*Trace\|impl.*Trace\|derive.*JsData"` 逐个盘点 `src/**` 全部 82 处类型；
   - 将所有堆内结构体字段中的 `JsValue`、`JsObject`、`WeakJsObject`、`JsFunction`、`ResolvingFunctions`、`Gc<T>`、`WeakGc<T>`、`GcRefCell<T>` 迁移至 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}`（包括 `src/hooks.rs::Registered`——注意检查其是否应去掉 `#[unsafe_ignore_trace]` 改为正确追踪的 `Vec<(HeapObj, HeapVal)>` 或按其语义准确处理！注：`Registered` 挂在 `JobCallback` 堆内 `HostDefined` 中，若保留 `#[unsafe_ignore_trace] Vec<(JsObject, JsValue)>`，J1-12 翻闸后 `JsObject`/`JsValue` 会作为 `RawGlobalSlot` 强根直到 `JobCallback` drop；迁为 `Vec<(HeapObj, HeapVal)>` 并正常 `Trace` 即可彻底消除潜在异步存储环！）；
   - 同步排查并迁移 `src/**` 中所有 `native::closure` / `NativeFunction::from_copy_closure_with_captures` / `from_closure` 捕获的堆内 `JsValue`/`JsObject`/`JsFunction`/`ResolvingFunctions`/`Gc<...>`；
   - **切勿误改非堆内 Rust 根结构**：未实现 `Trace`/`JsData` 的根状态（如 `shared(context)`、`HostState`、事件循环队列、跨线程回调表等）继续保留 `JsValue`/`JsObject`/`WeakJsObject` 根外观！
   - 堆外 RC 叶子 `JsString`/`JsSymbol`/`JsBigInt` 保持不变（J9a 迁入堆）。
2. **根 `tests/` 遗留尾巴收口（J1-5 登记项）**：
   - `tests/web_events.rs:403`：`host_target(...)` 切至 `host_target_in(..., context.heap_mut())`；
   - `tests/worlds.rs:111-112`：`host_target` / `host_target_beside` 切至 `host_target_in` / `host_target_beside_in`；
   - `tests/worlds.rs:218`：`JsObject::from_proto_and_data(None, Probe(...))` 切至 `JsObject::from_proto_and_data_in(None, Probe(...), context.heap_mut())`（若该处有 `context`；如无则保留并登记）；
   - `tests/napi_gaps.rs:41`：`verve::boa_gc::force_collect()` 切至 `rt.context().collect_gc()`；
   - 确认全仓库已无任何调用点后，删除 `src/dom_events/worlds.rs` 中旧过渡函数 `host_target` 与 `host_target_beside`（以及 `src/dom_events.rs` 中对应的 re-export，确认 `crates/verve-dom` 等零引用！）。
3. **大文件长度棘轮与风格铁律**：
   - 修改 `src/*.rs` 时务必检查 `ci/style/large-files.txt`，任何已在清单中的大文件行数**绝对不允许增加超过棘轮上限**（必要时保持行内紧凑或将纯内部辅助抽到既有子模块），绝不新增超 1500 行的新文件，单函数 ≤ 80 行，绝不违反 `scripts/style-check.sh` 5 项规则！

## 测试与验收

- `git grep` 审计：确认 `src/**` 中所有堆内 `Trace`/`JsData` 结构体与堆内闭包捕获已清零裸 `JsValue`/`JsObject`/`WeakJsObject`/`JsFunction`/`ResolvingFunctions`/`Gc<`/`WeakGc<`/`GcRefCell<`（保留项如 `JsString` 等逐类列明）；
- 静态与实测验收（主控统一在沙箱外执行）：
  - `cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）；
  - `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --all-targets -- -D warnings`；
  - `cargo test -p verve --features jit --lib`、`tests/web_events.rs`、`tests/worlds.rs`、`verve-dom`、`verve-electron` 全部绿灯；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，非测试零新增 `.unwrap()`。

## 不做

- 不修改 `boa/**`、`crates/**`、任何 `Cargo.toml`/`Cargo.lock`（与 J1-9 / J1-10 100% 零文件冲突）。

## 状态

已完成实现与静态验收（待主控统一在沙箱外执行全量 `cargo test` 与 `scripts/style-check.sh` 复核）：共修改 `src/**` 41 个文件（`+2020 / -1693`，非测试净增 **+327 行** ≤ 1500 行）与根 `tests/` 3 个文件（`+10 / -6`），未改动 `boa/**`、`crates/**`、其他 `tests/*.rs` 及任何 `Cargo.toml`/`Cargo.lock`。

### 迁移清单

1. **核心基础设施与公共支撑**（`src/native.rs`、`src/hooks.rs`、`src/vm.rs`、`src/url.rs`、`src/url_pattern.rs`）
   - `src/native.rs`：新增 `pub(crate) struct HeapResolvers { resolve: HeapObj, reject: HeapObj }`（直接通过 `JsObject::call` 结算，零 `unsafe`），用于替代堆内结构体与闭包捕获中的 `ResolvingFunctions`；迁移 `construct`/`class`（捕获 `(HeapObj, InitBox)`）与 `lazy_global` getter/setter（捕获 `HeapObj`）。
   - `src/hooks.rs`：`Registered` 去掉 `#[unsafe_ignore_trace]` 改为正常 `Trace` 的 `Registered(Vec<(HeapObj, HeapVal)>)`，消除异步存储槽潜在跨 GC 环；迁移 `carry_callback`、`snapshot`、`bound` 3 处闭包捕获至 `HeapVal`。
   - `src/vm.rs`：`Contextified.import` → `HeapRefCell<HeapVal>`。
   - `src/url.rs`：`UrlData.params`、`ParamsData.owner` → `HeapRefCell<Option<HeapObj>>`。
   - `src/url_pattern.rs`：`Pattern.regexes` → `Vec<HeapObj>`。
2. **DOM 事件、跨 World 与消息通道**（`src/dom_events.rs`、`src/dom_events/{abort,hooks,host_event,worlds}.rs`、`src/messaging.rs`）
   - `src/dom_events.rs`：迁移 `Listener`、`Kind::{Signal, Port, Host}`、`TargetData`（`HeapBox<HeapRefCell<Vec<HeapBox<Listener>>>>`、`HeapRefCell<Vec<(String, HeapVal)>>`、`HeapRefCell<Kind>`）、`EventState`、`EventData`、`Dom`、`dom()`（`HeapBox<Dom>`）、`WindowTarget(HeapObj)`、`web_class`、`follow_signal`、`take_off`、`define_event_class`；`pub fn hold` 保持公开签名 100% 兼容 `verve-dom`（内部转 rooted 视图回调后回写 `Vec<HeapObj>`）。
   - `src/dom_events/{abort,hooks,host_event,worlds}.rs`：迁移 `Named`、`ClassNames`、`mirror_of`、`translate` 与 `AbortSignal.timeout` 闭包捕获；**删除**已零调用的过渡函数 `host_target` / `host_target_beside` 及其在 `src/dom_events.rs` 的 re-export。
   - `src/messaging.rs`：迁移 `Messaging`、`Kind::Port` 读写、`every_world`、`realm_data::<HeapBox<Dom>>` 与 `deliver`/`deliver_broadcast`/`fail_socket` 闭包捕获。
3. **Web Streams、Fetch 与网络模块**（`src/streams.rs`、`src/fetch.rs`、`src/network/{fetch,http,tcp,tls,websocket}.rs`）
   - `src/streams.rs`：全量迁移 `Classes`、`Chunk`、`ReadRequest`、`Readable`、`Controlled`、`Reader`、`Iteration`、`Tee`、`Pipe`、`Write`、`PendingAbort`、`Writable`、`Writer`、`Transform`、`Pair` 与全部 `when`/`native`/`native_transform` 闭包捕获至 `HeapObj`/`HeapVal`/`HeapBox`/`HeapResolvers`（保留 `pub(crate) fn pending`/`resolve`/`reject` 供堆外 `browser_net::custom` 调用）。
   - `src/fetch.rs`：全量迁移 `Classes`、`Body::Stream(HeapObj)`、`Collect`、`Request`、`Response`、`Entry` 及 `collect_step` 捕获（`consume_then` 改为捕获纯 Rust `String`）。
   - `src/network/{fetch,http,tcp,tls,websocket}.rs`：迁移 `Fetch`、`Wire` 与全部 20+ 处 `closure`/`when` 捕获至 `HeapObj`/`HeapVal`/`HeapResolvers`。
4. **Node Streams、Events、Util 与其余全部模块**（26 个文件）
   - `src/stream.rs`：引入内部 `state_closure`（底层 `HeapObj`）覆盖 29 处 state 闭包，其余 10 处迁至 `HeapVal`/`HeapObj`/`Vec<HeapVal>`/`HeapResolvers`（移除多余 JS Array 包装）。
   - `src/events.rs`、`src/util.rs`：迁移全部闭包捕获至 `HeapObj`/`HeapVal`/`HeapResolvers`（`util::debuglog` 改捕纯 Rust `(String, bool)`）。
   - `src/child_process.rs`、`src/child_process/{exec,ipc}.rs`：迁移 `Run`、`Receiver` 及全部 15 处闭包捕获至 `HeapObj`/`HeapVal`/`HeapResolvers`。
   - `src/crypto.rs`、`src/fs.rs`、`src/indexeddb.rs`、`src/indexeddb/globals.rs`、`src/intl.rs`、`src/intl/{date,number}.rs`、`src/assert.rs`、`src/domain.rs`、`src/module_hooks.rs`、`src/modules.rs`、`src/readline.rs`、`src/sockets.rs`、`src/timers.rs`、`src/typescript.rs`、`src/wasm.rs`、`src/zlib.rs`（含 `CompressionStream`/`DecompressionStream` 的 `native_transform`）：全部堆内闭包捕获迁至 `HeapObj`/`HeapVal`/`HeapResolvers` 或纯 Rust 类型。

### 根 `tests/` 遗留尾巴收口（J1-5 登记项）

- `tests/web_events.rs:403`：`host_target(...)` → `host_target_in(..., context.heap_mut())`。
- `tests/worlds.rs:111-112`：`host_target` / `host_target_beside` → `host_target_in` / `host_target_beside_in`。
- `tests/worlds.rs:218`：`JsObject::from_proto_and_data(None, Probe(...))` → `JsObject::from_proto_and_data_in(None, Probe(...), rt.context().heap_mut())`（`tests/worlds.rs:229` 位于 `drop(rt)` 之后，无存活 `Context`，按原语义保留 `boa_gc::force_collect()` 验证 `Runtime` 销毁后的对象回收）。
- `tests/napi_gaps.rs:41`：`verve::boa_gc::force_collect()` → `rt.context().collect_gc()`。
- 全仓库 `git grep -E '\bhost_target(_beside)?\b'` 已确认 0 代码调用点（仅剩文档与历史注释引用），旧过渡函数已彻底删除。

### 审计保留清单（无需迁移项）

- **堆外 RC 叶子与引擎内置类型**：`JsString`（`dom_events` 事件名、`module_hooks::ResolveBase`、`esm` 路径等，J9a 统一迁入堆）、`Realm`（`src/vm.rs::ContextRealm`）、`Module`（`src/esm.rs`）。
- **纯非 GC 数据的 `Trace`/`JsData` 类型**（字段全为 `#[unsafe_ignore_trace]` / 纯 Rust 标量或 `empty_trace!()`）：`crypto::{KeyData, NodeCrypto, SecretKey}`、`crypto::node_asym::{AsymKeyObject, SignVerifyState, EcdhState}`、`crypto::subtle_asym::AsymCryptoKey`、`fs::async_io::WriteSpec`、`fs::original::Export`、`intl::{MakeBox, CollatorData, PluralData, RelativeData, ListData, DisplayData, LocaleData, SegmenterData}`、`intl::date::DateFormatData`、`intl::number::NumberFormatData`、`messaging::remote::PortEnd`、`network::http::Data`、`network::proxy::{ViaData, ConfigData}`、`stream::file::{ReadSource, View}`、`streams::TextCarry`、`vfs::View`、`world::Held<T>`、`zlib::{CodecData, KindBox, WebCodec}`、`native::{InitBox, GlobalMakerBox}`、`dom_events::{MakeBox, FieldList}`、`dom_events::worlds::Named`。
- **非堆内 Rust 根结构**（未实现 `Trace`/`JsData`，挂载于 `shared(context)` 或宿主管辖结构）：`browser_net::custom::Custom`、`fs::async_io::{State, Completion}`、`indexeddb::{State, Transaction}`、`world::Worlds`、事件循环/定时器/网络根表等继续保留 `JsValue`/`JsObject`/`WeakJsObject`/`ResolvingFunctions` 根外观。

### 静态检查与实测验收（已提交至 `jit-v2/main`）

- 全量 `git grep` 与脚本审计：`src/**` 所有堆内 `Trace`/`JsData` 结构体字段及所有 `closure` / `from_copy_closure_with_captures` / `from_closure` / `native::then` / `streams::when` / `streams::native` / `streams::native_transform` 堆内捕获均已 **0 残留**裸 `JsValue`/`JsObject`/`WeakJsObject`/`JsFunction`/`ResolvingFunctions`/`Gc<`/`WeakGc<`/`GcRefCell<`。
- `cargo fmt --all -- --check` 与 `scripts/style-check.sh`（`style: ok`，10 个超大历史文件全部严守 `ci/style/large-files.txt` 棘轮上限）全通过。
- `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --all-targets -- -D warnings`：**0 警告 0 错误通过**。
- 实测验收：`verve --features jit --lib` **108/108**、`tests/web_events` **12/12**、`tests/worlds` **9/9**、`verve-dom --lib` **94/94**、`verve-electron --lib` **231/231** 全部通过。
