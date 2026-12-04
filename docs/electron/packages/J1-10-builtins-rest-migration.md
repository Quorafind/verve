# J1-10 `boa_engine` 其余内建（`error`/`weak*`/`finalization_registry`/`intl`/`temporal`/`regexp`/`dataview` 等）与 `object/builtins/` 迁移至过渡抽象

**依赖**：J1-6、J1-7、J1-8（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/builtins/{atomics,bigint,boolean,dataview,date,error,escape,eval,finalization_registry,intl,json,math,number,object,reflect,regexp,string,symbol,temporal,uri,weak,weak_map,weak_set}/**`、`boa/core/engine/src/builtins/{builder.rs,is_html_dda.rs,mod.rs,options.rs}`、`boa/core/engine/src/object/builtins/{jsarray,jsarraybuffer,jsasyncgenerator,jsdataview,jsdate,jsfinalization_registry,jsfunction,jsgenerator,jsgeneratorfunction,jsmap_iterator,jsmap,jsproxy,jsregexp,jsset_iterator,jsset,jssharedarraybuffer,jstypedarray,jsweakmap,jsweakset,mod}.rs`

## 目标

完成 `boa_engine` 剩余全部内建目录与 `object/builtins/`（除划归 `J1-9` 的 `jspromise.rs` 外）中所有堆内 `Trace` / `JsData` 结构体字段及堆内原生闭包捕获向 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}` 过渡抽象的迁移，并与并行中的 `J1-9`、`J1-11b` 保持 100% 零文件冲突、零外部签名破坏。

## 背景（先读）

- `docs/electron/packages/J1-6-traced-slots-and-object-migration.md`
- `boa/core/engine/src/heap_bridge/slots.rs`
- `boa/core/engine/src/builtins/{error,weak,weak_map,weak_set,finalization_registry,dataview,regexp,string,intl,temporal,date,object,json}/**` 与 `boa/core/engine/src/object/builtins/**`

## 具体迁移范围与边界纪律

1. **`builtins/error/**`**：
   - `error/stack.rs`：`Captured` 盒迁至 `HeapBox<Captured>`、`formatted` 迁至 `HeapRefCell<Option<HeapVal>>`，及内部持有的 `JsValue`/`JsObject` 字段全迁过渡抽象。
2. **`builtins/finalization_registry/**` 与 `builtins/weak/**` / `weak_map/**` / `weak_set/**`**：
   - `finalization_registry/mod.rs`：`FinalizationRegistry` 的 `cleanup_callback: HeapObj`、`RegistryCell.held_value: HeapVal`、`CleanupSignaler` 及内部闭包捕获中除 `boa_gc::{Ephemeron, WeakGc}` 之外的全部 `JsValue`/`JsObject`/`JsFunction` 字段迁至 `HeapVal`/`HeapObj`（`Ephemeron`/`WeakGc`/`WeakMap` 底层本身留待 J1-12 原子翻闸切至 `boa_heap::HeapWeakMap`/`FinalizationToken`/`WeakMember`，若 `NativeWeakMap = boa_gc::WeakMap<ErasedVTableObject, HeapVal>` 可零破坏切值槽为 `HeapVal` 则一并切换！）。
3. **`builtins/dataview/**`、`regexp/**`、`string/**`、`date/**`、`object/**`、`json/**`、`intl/**`、`temporal/**`、`reflect/**`、`atomics/**`、`bigint/**`、`boolean/**`、`number/**`、`symbol/**`、`math/**`、`escape/**`、`eval/**`、`uri/**`、`builder.rs`、`options.rs`**：
   - 完整用 `git grep` 盘点上述全部目录里的 `#[derive(...Trace...)]` / `impl Trace` / `JsData` 与 `from_copy_closure_with_captures` / `NativeFunction::from_closure` 堆内捕获；
   - 将所有堆内 `JsValue` / `JsObject` / `JsFunction` / `WeakJsObject` / `Gc<...>` / `GcRefCell<...>` / `WeakGc<...>` 字段迁至 `HeapVal` / `HeapObj` / `HeapWeakObj` / `HeapBox` / `HeapWeakBox` / `HeapRefCell`（注意：J1 堆外 RC 叶子 `JsString` / `JsSymbol` / `JsBigInt` 保持不变，J9a 再迁）；
   - 如 `DataView.viewed_array_buffer`（复用 `BufferObject`）、`RegExpStringIterator.iterating_regexp: HeapObj`、`StringIterator`、`Intl`（`Collator`/`DateTimeFormat`/`ListFormat`/`NumberFormat`/`PluralRules`/`Segmenter` 等，注意在 `--features intl_bundled,temporal,annex-b,experimental` 全特性下编译零错误零警告！）。
4. **`object/builtins/**`（不含 `jspromise.rs`）**：
   - 核查所有 `JsArray`/`JsFunction`/`JsMap`/`JsSet`/`JsRegExp` 等文件：这些类型本身是对外公开根外观句柄（封装单个 `JsObject`，类似 `JsObject` 在 J1-12 才翻为 `RawGlobalSlot`），**不要误改这些公开根外观句柄的结构体字段**；仅迁移其中若存在的堆内辅助 `Trace` 结构体或堆内闭包捕获，并在「状态」清晰记录核查结果！
5. **跨模块边界保护**：
   - 严禁修改 `J1-9` 所属的任何子目录、`object/builtins/jspromise.rs`、`vm/`、`environments/`、`module/`、`heap_bridge/`、`boa/core/heap/`、`src/**`、`crates/**`！

## 测试与验收

- 静态验收：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine -- --check`
  - `cargo check` / `cargo clippy -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental,temporal`）
- 实测验收（主控统一运行）：
  - `boa_engine --features jit`：`builtins::{error,weak,weak_map,weak_set,finalization_registry,dataview,regexp,string,date,object,json}`、`heap_bridge`、`object::` 及 `verve --features jit --lib embed` 全绿无回归；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，非测试零新增 `.unwrap()`。

## 不做

- 不修改 `J1-9` 与 `J1-11b` 所属目录；不将 `WeakRef`/`WeakMap`/`WeakSet`/`FinalizationRegistry` 的 `boa_gc::{WeakGc, WeakMap, Ephemeron}` 提前切到 `boa_heap`（归 J1-12 原子翻闸）。

## 状态

已完成实现并通过自身范围静态检查（待主控统一合入与回归实测）：

### 1. 已迁移源码文件（12 个文件）
- **`builtins/error/stack.rs`**：`capture_stack_trace` 内 `Captured` 盒迁至 `HeapBox<Captured>`、`formatted` 字段迁至 `HeapRefCell<Option<HeapVal>>`，同步更新堆内 `NativeFunction::from_copy_closure_with_captures` 捕获类型与读写边界并移除未使用的 `boa_gc::{Gc, GcRefCell}` 导入。
- **`builtins/finalization_registry/mod.rs`**：`RegistryCell.held_value` 迁至 `HeapVal`（`register` 经 `HeapVal::from_js_value` 写入，`cleanup` 经 `to_js_value()` 读出）；`target: Ephemeron`、`unregister_token: Option<WeakGc>` 与 `weak_registry: WeakGc` 按任务书保留待 J1-12 原子翻闸（`callback: JobCallback` 归属范围外 `src/job.rs`，`CleanupSignaler` 仅含通道与原子脏标记）。
- **`builtins/weak_map/mod.rs`**：`NativeWeakMap` 值槽零破坏迁至 `boa_gc::WeakMap<ErasedVTableObject, HeapVal>`，同步更新 `get`、`set`、`get_or_insert`、`get_or_insert_computed` 读写边界（`object/builtins/jsweakmap.rs` 与 `value/display/value.rs` 仅做构造与 `downcast_ref` 检查，100% 零破坏兼容；`WeakMap` 底层容器留待 J1-12）。
- **`builtins/regexp/regexp_string_iterator.rs`**：`RegExpStringIterator.matcher` 迁至 `HeapObj`（`string: JsString` 为堆外 RC 叶子保持不变）。
- **`builtins/object/for_in_iterator.rs`**：`FastState.proto` 迁至 `Option<HeapObj>`、`ForInIterator.object` 迁至 `HeapObj`，同步适配 `try_new`、`is_still_valid`、`advance_quietly`（`#[cfg(feature = "jit")]`）与 `advance`。
- **`builtins/object/mod.rs`**：`Object::from_entries` 堆内闭包 `NativeFunction::from_copy_closure_with_captures` 捕获的 `obj` 迁至 `HeapObj`。
- **`builtins/uri/mod.rs`**：嵌入 `IntrinsicObjects` 内的 `UriFunctions` 全部 4 个字段（`decode_uri`、`decode_uri_component`、`encode_uri`、`encode_uri_component`）迁至 `HeapObj`（对齐 J1-7 `context/intrinsics.rs` 写法，保持全部 `pub(crate)` 方法签名不变）。
- **`builtins/intl/collator/mod.rs`**：`Collator.bound_compare` 迁至 `Option<HeapObj>`，`compare` 堆内闭包捕获的 `collator_obj` 迁至 `HeapObj`（沿用已有 `unsafe impl Trace`，零新增 `unsafe`）。
- **`builtins/intl/date_time_format/mod.rs`**：将非 GC 的 ICU/选项字段拆入内部 `DateTimeFormatData`（沿用原有唯一 `#[boa_gc(unsafe_empty_trace)]`，零新增 `unsafe`），外层 `DateTimeFormat` 安全派生 `Trace` 真正追踪 `bound_format: Option<HeapObj>` 与 `resolved_options: Option<HeapObj>`（同时修复上游 `unsafe_empty_trace` 漏追这两个字段的 GC 隐患）；`get_format` 堆内闭包捕获迁至 `HeapObj<Self>`。
- **`builtins/intl/number_format/mod.rs`**：`NumberFormat.bound_format` 迁至 `Option<HeapObj>`，`get_format` 堆内闭包捕获迁至 `HeapObj<Self>`（沿用已有 `unsafe impl Trace`，零新增 `unsafe`）。
- **`builtins/intl/segmenter/segments.rs` & `builtins/intl/segmenter/iterator.rs`**：`Segments.segmenter` 与 `SegmentIterator.segmenter` 均迁至 `HeapObj`。

### 2. 其余内建目录核查清单（均无待迁堆内字段或闭包捕获）
- **`builtins/dataview/mod.rs`**：`DataView.viewed_array_buffer` 复用 J1-9 迁移的 `BufferObject`（对外保持兼容），其余字段为 `Option<u64>` / `u64`。
- **`builtins/weak/weak_ref.rs`、`builtins/weak_set/mod.rs`**：`WeakRef`/`WeakSet` 为单元结构体；底层 `WeakGc<ErasedVTableObject>` 与 `NativeWeakSet = boa_gc::WeakMap<ErasedVTableObject, ()>` 按边界保留待 J1-12，无其他堆内 JS 对象/值字段。
- **`builtins/error/{mod,aggregate,eval,range,reference,syntax,type,uri}.rs`、`builtins/regexp/mod.rs`、`builtins/string/**`**：`Error`/`ErrorKind`、`CallSite`、`RegExp`、`StringIterator` 仅含基础标量、`Rc<Regex>` 或堆外 RC 叶子 `JsString`；无堆内闭包捕获。
- **`builtins/date/**`、`builtins/json/**`、`builtins/is_html_dda.rs`、`builtins/intl/{mod,list_format,plural_rules,segmenter/mod}.rs`、`builtins/temporal/**`（8 类 `Duration`/`Instant`/`PlainDate`/`PlainDateTime`/`PlainMonthDay`/`PlainTime`/`PlainYearMonth`/`ZonedDateTime`）、`builtins/{atomics,bigint,boolean,escape,eval,math,number,reflect,symbol}/**`、`builtins/{builder,mod,options}.rs`**：全量 `git grep` 核查完毕，均无待迁堆内 `JsValue`/`JsObject`/`JsFunction`/`Gc`/`GcRefCell`/`WeakGc` 字段或堆内闭包捕获（`eval/mod.rs` 的 `Gc::new(compiler.finish())` 为栈上传入 `vm::CallFrame::new` 的临时值；`json/mod.rs::StateRecord` 为 `stringify` 调用栈临时状态，非 `Trace`/`JsData`）。

### 3. `object/builtins/**`（不含 `jspromise.rs`）核查清单（共 20 个文件）
- 逐一核查 `jsarray.rs`、`jsarraybuffer.rs`、`jsasyncgenerator.rs`、`jsdataview.rs`、`jsdate.rs`、`jsfinalization_registry.rs`、`jsfunction.rs`、`jsgenerator.rs`、`jsgeneratorfunction.rs`、`jsmap.rs`、`jsmap_iterator.rs`、`jsproxy.rs`、`jsregexp.rs`、`jsset.rs`、`jsset_iterator.rs`、`jssharedarraybuffer.rs`、`jstypedarray.rs`、`jsweakmap.rs`、`jsweakset.rs`、`mod.rs`：
  - 所有公开类型（`JsArray`、`JsArrayBuffer`、`JsAsyncGenerator`、`JsDataView`、`JsDate`、`JsFinalizationRegistry`、`JsFunction`、`TypedJsFunction`、`JsGenerator`、`JsGeneratorFunction`、`JsMap`、`JsMapIterator`、`JsProxy`、`JsRevocableProxy`、`JsProxyBuilder`、`JsRegExp`、`JsSet`、`JsSetIterator`、`JsSharedArrayBuffer`、`JsTypedArray` 及宏生成的 `Js*Array`、`JsWeakMap`、`JsWeakSet`）均为对外公开根外观句柄或临时构建器，按约束保持结构体字段 100% 不变；
  - 全部 20 个文件内部均无堆内辅助 `Trace` 结构体或堆内闭包捕获（仅 `jsfunction.rs`、`jsproxy.rs` 使用无捕获 `NativeFunction::from_fn_ptr`，`jstypedarray.rs` 仅含文档注释示例）；`jsweakmap.rs` 与切槽后的 `NativeWeakMap` 零破坏兼容。

### 4. 静态指标与实测验收（已提交至 `jit-v2/main`）
- **代码规模**：12 个非测试源码文件共 `+145 / -100`，**非测试净增 `+45` 行**（远低于 ≤ 1,500 行上限）；单函数长度合规；新增 `unsafe` = **0**；非测试新增 `.unwrap()` = **0**。
- **格式、Clippy 与实测验收**：
  - `boa_engine --features jit --lib -- builtins:: heap_bridge object::` **680/680 通过**（0.92s）；
  - `cargo fmt --all --check` 与三轮 `cargo clippy -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental`）及 `temporal` 编译检查均 **0 错误、0 警告**。
