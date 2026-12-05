# J1-8 `boa_engine` VM、原生函数、作业、错误与类迁移至过渡抽象

**依赖**：J1-6（已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/vm/**`、`boa/core/engine/src/native_function/**`、`boa/core/engine/src/job.rs`、`boa/core/engine/src/error/**`、`boa/core/engine/src/class.rs`

## 目标

将 `boa_engine` 中运行时执行栈、字节码块、内联缓存、原生函数闭包、作业记录、异常错误与宿主类构建器内的全部堆内 `Trace` 字段，迁移至 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}` 过渡抽象，确保与并行中的 `J1-7`（`environments`/`realm`/`intrinsics`/`script`/`module`）及 `J1-11a`（外围宿主 crate）100% 零文件冲突、零外部签名破坏、旧 baseline JIT `object_layout().is_some()` 持续绿灯。

## 背景（先读）

- `docs/electron/packages/J1-6-traced-slots-and-object-migration.md`
- `boa/core/engine/src/heap_bridge/slots.rs`（含 `HeapBox::from_gc`/`to_gc`/`as_gc`、`HeapRefCell::as_gc_ref_cell` 等跨边界桥接）
- `boa/core/engine/src/vm/**`、`native_function/**`、`job.rs`、`error/**`、`class.rs`

## 具体迁移范围与边界纪律

1. **`boa/core/engine/src/vm/**`**：
   - `vm/code_block.rs`：`Constant`（`Value(HeapVal)`、`Function(HeapBox<CodeBlock>)`、`Scope` 等）、`CodeBlock` 内部 `Gc` 字段；
   - `vm/call_frame/mod.rs` & `vm/call_frame/abrupt_record.rs`：`CallFrame` 内部 `code_block: HeapBox<CodeBlock>`、`environments`、`active_runnable` 等（保持面向 `context/`/`builtins/`/`module/` 的外部构造与访问方法签名不变，必要处用 `HeapBox::from_gc`/`to_gc` 零成本过渡）；
   - `vm/inline_cache/**`：`InlineCache`、`AddCache` 等内部 `WeakGc`/`Gc`/`Shape` 关联字段切为过渡抽象（注意保持 `vm/jit/` 偏移/访问 100% 兼容！）；
   - `vm/mod.rs` & `vm/stack.rs`：`Vm`、`ActiveRunnable`（`Script`/`Module`）、`Vm::return_value` / `native_active_function` 与 `Stack` 内部存储（注意：`vm/stack.rs` 的 `as_slice()` 若被 `vm/jit/` 或 `heap_bridge/mod.rs:89` 以 `&[JsValue]` 读取，保持 `Stack::as_slice(&self) -> &[JsValue]` 或保持 `Stack` 公开/crate 签名不变，绝不破坏 `heap_bridge/mod.rs`！）；
   - `vm/flowgraph/**`、`vm/opcode/**`：仅做适配本目录内结构字段变更的最小联动。
2. **`boa/core/engine/src/native_function/**`**：
   - `NativeFunction` / `NativeFunctionObject` / `NativeFunctionPointer`（含 `Gc<dyn TraceableClosure>` 经 `HeapBox::from_gc` 封装！），保留 `NativeFunction` 全部公开构造与调用 API 100% 兼容 `verve` 宿主代码；
3. **`boa/core/engine/src/job.rs`**：
   - `PromiseJob`、`AsyncJob`、`TimeoutJob`、`GenericJob`、`JobCallback`、`NativeAsyncJob` 等内部 `JsValue` / `JsObject` / `JsFunction` / `Gc<dyn ...>` 字段迁至 `HeapVal` / `HeapObj` / `HeapBox`（保持全部公开构造/执行签名不变，零破坏 `verve/src/hooks.rs` 与 `verve` 事件循环）；
4. **`boa/core/engine/src/error/**`**：
   - `JsError`、`JsNativeError`、`ErrorKind` 等内部持有的 `JsValue` / `JsObject` / `Gc` 字段迁至 `HeapVal` / `HeapObj` / `HeapBox`（保持 `JsError::as_opaque(&self) -> Option<&JsValue>` 等全部公开 API 不变！）；
5. **`boa/core/engine/src/class.rs`**：
   - `ClassBuilder` 等内部过渡结构及私有 `Trace` 类型迁至过渡抽象（保持 `Class` trait 与 `ClassBuilder` 公开 API 100% 兼容 `verve`）。

## 跨模块边界保护（防与 J1-7 / J1-11a 冲突）

- 严禁修改 `environments/**`、`realm.rs`、`context/**`、`script.rs`、`module/**`、`builtins/**`、`object/**`、`heap_bridge/**`、`boa/core/heap/**`、`src/**`、`crates/**`！
- 若某类型（如 `CodeBlock`、`NativeFunction`、`CallFrame`、`JsError`、`JobCallback`）有面向上述目录的 `pub` / `pub(crate)` 字段或函数签名（如 `Gc<CodeBlock>` 返回/参数、`&[JsValue]`、`Option<&JsValue>`），保持外部方法签名兼容，在边界做零成本 `HeapBox::from_gc`/`to_gc`/`as_js_value` 转换！

## 测试与验收

- 静态验收：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine -- --check`
  - `cargo clippy --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental` 三轮）
- 实测验收（主控统一运行）：
  - `boa_engine --features jit`：`vm::`（含 `vm::call_frame`、`vm::options`、`vm::jit`）、`error::`、`job`、`native_function`、`heap_bridge` 与 `verve --features jit --lib embed` 全绿无回归；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，零越界改动。

## 不做

- 不修改 `J1-7`、`J1-11a`、`J2b-2` 所属的任何目录；不改动 `vm/jit/typed_elements.rs` 基线遗留问题。

## 状态

已完成实现与沙箱静态验证（非测试净增 **+30 行**，+57/-27，共改动 9 个源码文件，零新增 `unsafe`、零新增非测试 `.unwrap()`、零越界改动）。

- **已迁移至过渡抽象**：
  - `boa/core/engine/src/vm/code_block.rs`：`LazyCode::compiled` 迁至 `HeapRefCell<Option<HeapBox<CodeBlock>>>`，保留 `CodeBlock::compiled`/`compiled_eagerly`/`read_back`/`resolved`/`constant_function` 等对外 `Gc<CodeBlock>` 签名不变；
  - `boa/core/engine/src/vm/call_frame/mod.rs` & `vm/mod.rs`：`CallFrame::code_block` 迁至 `Lent<HeapBox<CodeBlock>>` 并附加编译期大小/对齐等价断言；保留 `CallFrame::code_block(&self) -> &Gc<CodeBlock>`、`CallFrame::new`、`CallFrame::with_handles` 全部既有跨模块签名不变，同步适配 `#[cfg(feature = "trace")]` 的 `frame.code_block()` 输出；
  - `boa/core/engine/src/vm/inline_cache/mod.rs` & `add.rs`：`InlineCache::entries` 迁至 `HeapRefCell<ArrayVec<CacheEntry, PIC_CAPACITY>>`，`AddCache::entries` 迁至 `HeapRefCell<Vec<AddEntry>>`（关联 `WeakShape` 已在 J1-6 迁至 `HeapWeakBox`）；
  - `boa/core/engine/src/vm/opcode/await/mod.rs`：`Await` 异步恢复捕获容器由 `Gc::new(Cell::new(...))` 迁至 `HeapBox::new(Cell::new(...))`；
  - `boa/core/engine/src/native_function/mod.rs` & `continuation.rs`：`NativeFunction` 内部 `Inner::Closure` 迁至 `HeapBox<dyn TraceableClosure>`，`NativeCoroutine::inner` 迁至 `HeapBox<dyn TraceableCoroutine>`（经 `HeapBox::from_gc` 封装，零新增 `unsafe`，全部公开构造/调用 API 不变）；
  - `boa/core/engine/src/error/mod.rs`：`JsError` 内部 `Repr::Opaque` 迁至 `HeapVal`，`JsError::as_opaque(&self) -> Option<&JsValue>` 保持 `const fn` 公开签名不变。
- **跨边界与无堆字段项盘点说明**：
  - `vm/code_block.rs` 中 `Constant::Function(Gc<CodeBlock>)` 因被允许范围外的 `bytecompiler/mod.rs` 与 `code_cache.rs` 直接以枚举变体构造/可变模式匹配，为保持零越界与编译兼容暂保留原类型，待后续 `bytecompiler`/`code_cache` 批次联动切换；
  - `vm/mod.rs` 中 `Vm`（`stack`/`return_value`/`pending_exception`/`native_active_function`）属根容器且由 `heap_bridge/mod.rs:89-112` 与 baseline JIT 直接按 `&[JsValue]`/`*mut Vec<JsValue>` 读取，保持原根类型不变；`vm/completion_record.rs` 的 `CompletionRecord` 枚举变体由 `builtins/` 直接构造/匹配，保持不变；
  - `job.rs` 各 Job 类型均为非 `Trace` 根容器且不直接持有 `JsValue`/`JsObject`/`Gc` 字段，唯一 `Trace` 类型 `JobCallback` 受公开 `pub const fn callback(&self) -> &JsFunction` 与 `pub fn host_defined_mut(&mut self) -> &mut dyn NativeObject` 签名约束（`JsFunction` 定义于允许范围外的 `object/builtins/jsfunction.rs`），保持零破坏不变；
  - `class.rs` 仅含 `Class` trait 与 `ClassBuilder<'ctx>`，无 `Trace` 结构体或堆内字段，无需改动。
- **验证结果（已提交至 `jit-v2/main`）**：
  - `boa_engine --features jit` `heap_bridge`/`environments::`/`module::`/`vm::call_frame`/`vm::options`/`error::`/`object::` **116/116 通过**；
  - `boa_engine` 全特性（`jit,intl_bundled,annex-b,experimental`）`clippy --all-targets -- -D warnings`、四轮 `cargo check`（含 `trace,flowgraph`）、`cargo fmt --all --check` 与 `scripts/style-check.sh` 均零警告通过。
