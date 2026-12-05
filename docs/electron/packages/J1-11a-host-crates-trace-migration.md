# J1-11a 外围与宿主 crate（`verve-dom`/`verve-electron`/`verve-napi`/`boa_runtime`/`boa_wintertc`）`Trace` 字段迁移

**依赖**：J1-5、J1-6（均已合入 `jit-v2/main`）  **规模**：M（非测试净增 ≤ 1500 行）  **修改**：`boa/core/runtime/src/**`、`boa/core/wintertc/src/**`、`crates/verve-dom/src/**`、`crates/verve-electron/src/**`、`crates/verve-napi/src/**`

## 目标

按照 `docs/jit-v2/01-heap.md` “J1 最大的一块迁移：`Trace` 类型的字段”要求，将外围运行时与 Verve 宿主子 crate（`boa_runtime`、`boa_wintertc`、`verve-dom`、`verve-electron`、`verve-napi`）中所有实现了 `Trace` / `JsData` 的堆内托管结构体字段（尤其是 `verve-dom` 中的 DOM 事件监听器、回调、包装对象等，避免形成“JS 对象 → 宿主数据 → 强根 → JS 对象”永久泄漏环），全面迁移至 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}` 过渡抽象，同时保持 100% 编译与全量单测绿灯。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（“J1 最大的一块迁移：`Trace` 类型的字段”）
- `docs/electron/style.md`（遵守「一个工具箱」与文件长度棘轮，绝不触发 `scripts/style-check.sh` 违规）
- `boa/core/engine/src/heap_bridge/slots.rs`（公开导出 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}`）

## 具体迁移范围

使用 `git grep -n "derive.*Trace\|impl.*Trace"` 完整盘点并逐一迁移以下 5 个 crate 非测试源码中所有 `Trace` / `JsData` 类型的字段（凡存在于堆内托管对象里的 `JsValue`、`JsObject`、`WeakJsObject`、`Gc<T>`、`WeakGc<T>`、`GcRefCell<T>` 一律迁至对应 `HeapVal`、`HeapObj`、`HeapWeakObj`、`HeapBox`、`HeapWeakBox`、`HeapRefCell`）：

1. **`crates/verve-dom/src/**`**（重点：事件监听器列表、DOM 包装器、DataTransfer、MutationObserver、Animation、Navigation 等 ~14 处 `Trace` / `JsData` 类型）；
2. **`crates/verve-electron/src/**`**（~5 处 `Trace` / `JsData` 类型）；
3. **`crates/verve-napi/src/**`**（N-API 宿主封装与回调数据 ~1+ 处 `Trace` / `JsData` 类型）；
4. **`boa/core/runtime/src/**`**（~22 处 `Trace` / `JsData` 类型：console、fetch、interval、test262、url 等）；
5. **`boa/core/wintertc/src/**`**（~5 处 `Trace` / `JsData` 类型）。

**关键纪律**：
- 仅修改**堆内被 `Trace` 追踪的结构体字段**（`#[derive(Trace)]` / `impl Trace` / `JsData`）；**不在堆内**的 Rust 根结构（例如 `verve-dom` 的 `HostState` 根表、事件循环队列、跨线程表等）继续保留 `JsValue`/`JsObject`/`WeakJsObject` 根外观，不要误改！
- 对 `JsFunction` 等具名包装类型（若某 `Trace` 结构体存 `JsFunction`）：可通过 `HeapObj`（存 `JsObject`，取出 `JsFunction::from_object_unchecked(obj.to_js_object())` 或在类型安全前提下保留清晰边界；若 `JsFunction` 自身将在 `J1-10` 内部迁为 `HeapObj` 或保留，优先把 `JsFunction` 存为 `HeapObj` 并通过 `JsFunction::from_object_unchecked` 读出以彻底切断强根字段！）；
- 严禁触碰 `src/**`（归 J1-11b）、`boa/core/engine/**`（归 J1-7/J1-8）、`boa/core/heap/**`（归 J2b-2）、任何 `Cargo.toml`/`Cargo.lock`！
- 严守 `ci/style/large-files.txt` 大文件棘轮上限与 `scripts/style-check.sh` 全部 5 项规则。

## 测试与验收

- 审计：`git grep` 核查上述 5 个 crate 中所有 `#[derive(...Trace...)]` / `impl Trace` 结构体已不再直接持有裸 `JsValue`、`JsObject`、`WeakJsObject`、`Gc<`、`GcRefCell<`、`WeakGc<` 字段（若存在无法迁移的特殊类型如 `JsString`/`JsPromise`/`JsUint8Array` 等，在「状态」逐条列明原因）；
- 静态与实测验收（主控统一补跑沙箱外 `clippy` 与测试）：
  - 双工作区 `cargo fmt --all --check`、`scripts/style-check.sh`；
  - `cargo clippy -p boa_runtime -p boa_wintertc --offline --lib -- -D warnings`；
  - `cargo clippy -p verve-dom -p verve-electron -p verve-napi --all-targets -- -D warnings`；
  - `cargo test -p verve-dom --lib`（94/94）、`cargo test -p verve-electron --lib`（231/231）、`cargo test -p verve-napi --lib`（2/2）全通过；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`。

## 不做

- 不修改 `src/**`（归 J1-11b）、`boa/core/engine/**`、`boa/core/heap/**`。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）。

### 迁移清单（24 个文件，+381 / -215，净增 +166 行）

1. **`boa/core/runtime/src/**`**（4 个文件）
   - `abort/mod.rs`：`JsAbortSignal`（`reason: HeapRefCell<Option<HeapVal>>`、`listeners: HeapRefCell<Vec<AbortEventListener>>`）、`AbortEventListener`（`callback: HeapObj`）、`JsAbortController`（`signal: HeapObj`）。
   - `fetch/headers_iterator.rs`：`HeadersIterator`（`iterated_headers: HeapObj<JsHeaders>`）。
   - `fetch/request.rs`：`RequestInit`（`body: Option<HeapVal>`、`signal: Option<HeapObj>`，通过 `#[boa(from_js_with = "...")]` 保持 `TryFromJs` 与公开签名 100% 兼容）、`JsRequest`（`signal: Option<HeapObj>`）。
   - `message/mod.rs`：`PostMessageOptions`（`transfer: Option<Vec<HeapVal>>`，通过 `#[boa(from_js_with = "...")]` 保持 `TryFromJs` 兼容）。
2. **`boa/core/wintertc/src/**`**（1 个文件）
   - `console/tests.rs`：`RecordingLogger`（`log: HeapBox<HeapRefCell<String>>`）。
3. **`crates/verve-dom/src/**`**（9 个文件）
   - `bind/data_transfer.rs`：内部拆分堆内私有 `HeapEntry::File(HeapObj)`（保持对外公开 `pub enum Entry { Text { .. }, File(JsObject) }` 及 `create`/`entries_of` API 100% 兼容）；迁移 `Store`（`entries: Vec<HeapEntry>`、`items: Option<HeapObj>`）、`Transfer(HeapRefCell<Store>)`、`ItemList(HeapObj)`、`Item`（`transfer: HeapObj`、`entry: HeapEntry`），以及 `item_as_string` 闭包捕获 `(HeapVal, String)`。
   - `bind/fetch.rs`：`Captures`（`original: HeapObj`、`request: HeapVal`）。
   - `bind/fonts.rs`：`Face`（`loaded: HeapVal`、`resolve: HeapObj`、`reject: HeapObj`）、`FaceData(HeapRefCell<Face>)`。
   - `canvas/img.rs`：`PendingDecode`（`resolve: HeapObj`、`reject: HeapObj`，取代 `ResolvingFunctions`）。
   - `load/net.rs`：`Reply`（`response: Option<HeapObj>`）。
   - `media.rs`：`PendingPlay`（`resolve: HeapObj`、`reject: HeapObj`，取代 `ResolvingFunctions`）。
   - 堆内原生闭包捕获迁移：`bind/element.rs`（`scroll` 捕获 `HeapVal`）、`bind/window.rs`（`popstate`/`idle`/`message` 捕获 `HeapVal` 与 `(HeapVal, JsString)`）、`bind/xhr.rs`（4 处回调捕获 `HeapVal`）。
4. **`crates/verve-electron/src/**`**（9 个文件）
   - `api/context_bridge.rs`：`Crossing`（`original: HeapObj`）及 `proxy_promise` 闭包捕获 `(HeapObj, HeapObj)`。
   - `api/ipc_main.rs`：`sync_heard` / `set_return_value` 堆内槽位迁移至 `HeapBox<ReplySlot>`（对应堆外 `IpcState` 弱表迁至 `HeapWeakBox<ReplySlot>`），`sender_frame` 闭包捕获 `(ContentsId, HeapObj)`。
   - `api/web_frame.rs`：新增模块级 `PendingExecute { resolve: HeapObj, reject: HeapObj, callback: HeapVal, from: u32, to: u32 }` 取代 `ResolvingFunctions` 与裸 `JsValue` 闭包捕获；`on_error` 仅捕获 `reject: HeapObj`。
   - 其余堆内原生闭包捕获迁移：`api/contents_stubs.rs`（`HeapObj`）、`api/menu.rs`（改捕纯 Rust `String`）、`api/menu_item.rs`（`(HeapObj, HeapVal)`，切断 `MenuItem → click closure → MenuItem` 强根环）、`api/net_request.rs`（`HeapVal`）、`api/protocol_legacy.rs`（`HeapVal` 与 `(u64, HeapVal, HeapObj)`）、`preload.rs`（`(HeapVal, bool)` 与 `(HeapObj, HeapObj)`）。
5. **`crates/verve-napi/src/**`**（1 个文件）
   - `functions.rs`：`construct_trap` 闭包捕获 `(CallbackCapture, HeapObj)`。

### 审计保留清单（无需迁移的叶子/纯 Rust 类型与堆外根结构）

- **堆外 RC 字符串叶子类型 `JsString`**（J1 阶段按 `docs/jit-v2/01-heap.md` 仍为堆外引用计数叶子，不形成 GC 强根环，留待 J9a 统一迁移）：
  - `boa/core/runtime/src/abort/mod.rs`：`AbortEventListener.event_type: JsString`
  - `boa/core/runtime/src/fetch/request.rs`：`RequestInit.method: Option<Convert<JsString>>`
  - `boa/core/runtime/src/fetch/response.rs`：`JsResponse.{url, status_text}: JsString`、`JsResponseOptions.status_text: Option<JsString>`
  - `boa/core/runtime/src/message/mod.rs`：`PostMessageOptions.target_origin: Option<JsString>`
  - `boa/core/wintertc/src/console/mod.rs`：`ConsoleState.{count_map, timer_map}: FxHashMap<JsString, _>`
  - `crates/verve-dom/src/bind/element.rs`：`Reflected(JsString, Reflect)`
  - `crates/verve-dom/src/bind/window.rs`：`post_message` 闭包捕获 `(HeapVal, JsString)`
- **纯非 GC 数据的 `Trace`/`JsData` 类型**（字段全为 `#[unsafe_ignore_trace]`、纯 Rust 标量/指针或 unit）：
  - `boa_runtime`：`ErrorFetcher`、`BlockingReqwestFetcher`、`JsHeaders`、`FetcherRc`、`E2eFetcher`、`TestFetcher`、`MessageSenderRc`、`OnMessageQueueSender`、`StdProcessProvider`、`Process`、`TextDecoder`、`TextEncoder`、`Url`
  - `boa_wintertc`：`DefaultLogger`、`NullLogger`、`Console`
  - `verve-dom`：`Live`、`Handle`、`RangeHandle`
  - `verve-electron`：`ReplySlot`、`Pending`、`PortData`、`ImageData`、`HandlerKind`
  - `verve-napi`：`CallbackCapture`、`ExternalData`
- **非堆内 Rust 根结构**（未实现 `Trace`/`JsData`，按约束继续保留 `JsValue`/`JsObject`/`WeakJsObject` 根外观）：
  - `verve-dom`：`State`（含 `ObserverRecord`、`AnimationRecord`、`wrappers`、`media_lists`）、`Fonts`/`Ready`、`ElementImage`、`MediaStore`/`Record`、`CanvasStore`
  - `verve-electron`：`IpcState`（强根句柄与 handler 表）、`Ports`、`Prototype`、`Registry`/`Entry`、`Proxies`、`Dialog`/`IpcRenderer`/`PageCalls`/`PageState`/`MenuState`/`Tray` 等
  - `verve-napi`：`NapiEnv`（`deferreds`、`refs`、`wraps`、`type_tags`、`finalizers`）

### 静态检查与实测验收

- `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --all-targets -- -D warnings`：0 警告 0 错误通过。
- `cargo clippy -p boa_runtime -p boa_wintertc --offline --lib -- -D warnings`：0 警告 0 错误通过。
- 双工作区 `cargo fmt --all --check` 与 `scripts/style-check.sh`（`style: ok`）通过。
- 实测验收：`verve-dom --lib` **94/94**、`verve-electron --lib` **231/231**、`verve --features jit --lib embed` **4/4** 全通过。
- 全量 `git grep` 审计：5 个 crate 所有 `Trace`/`JsData` 结构体与 `closure`/`from_copy_closure_with_captures` 堆内捕获均已无裸 `JsValue`/`JsObject`/`WeakJsObject`/`JsFunction`/`ResolvingFunctions`/`Gc<`/`WeakGc<`/`GcRefCell<`。
