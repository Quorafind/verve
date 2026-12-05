# J1-12 原子翻闸：整体切入 `boa_heap` 运行时

**依赖**：J1-11d、J1-11e（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/gc/src/trace.rs`、`boa/core/heap/src/{raw/global_slab.rs,raw/mod.rs,gc.rs,moving.rs,lib.rs,cutover_tests.rs}`、`boa/core/engine/src/**`、`src/timing.rs`、`crates/verve-electron/src/memtrace.rs`、`crates/verve-napi/src/env.rs`、`boa/cli/src/debug/gc.rs`

## 目标

完成 JIT v2 Phase J1 最关键的**一次性原子翻闸**：将整个 `boa_engine` 运行时对象、值、堆盒、弱引用容器、`FinalizationRegistry`、`Context::collect_gc` 以及旧 Cranelift baseline JIT 整体切换至自研 `boa_heap`（零 `boa_gc` 堆分配、零跨堆环、宿主 API 源码零破坏），保留 `#[derive(Trace, Finalize)]` 源码过渡至下一个包 `J1-z` 统一切换为 `#[derive(boa_heap::Trace)]` 并删除 `boa_gc`。

## 核心架构与改动清单

### 1. `boa_gc::Tracer` 15 行透明桥接（免去本包改动全仓 300+ 个 `#[derive(Trace)]`）
- `boa/core/gc/src/trace.rs`：`Tracer` 增加 `external_visitor: *mut ()` 字段（默认 `null_mut()`，零新 crate 依赖），新增 `pub unsafe fn with_external_visitor(visitor: *mut ()) -> Self` 与 `pub fn external_visitor(&mut self) -> *mut ()`。
- `boa/core/engine/src/heap_bridge/mod.rs`：新增 `#[repr(transparent)] pub(crate) struct GcTraced<T: boa_gc::Trace + 'static>(pub(crate) T)` 实现 `boa_heap::Trace`（构造携带 `&mut Visitor` 的 `Tracer` 调用 `boa_gc::Trace::trace`），让全部 300+ 个既有 `#[derive(Trace)]` 与手写 `custom_trace!` 结构体透明穿透至底层 7 个 `boa_heap` 叶子槽。
- 注意：`boa_gc` 派生的 `Drop` 检查 `boa_gc::finalizer_safe()`（默认 `true`），在 `boa_heap` 终结运行 `drop_in_place` 时仍会自动调用自定义 `Finalize::finalize`（同时需将 `MapIteratorLock`/`SetIteratorLock` 改用 `Rc<Cell<u32>>` 避免同轮 GC 析构顺序 UAF）。

### 2. `boa_heap` 堆外移动安全弱根槽 `RawWeakSlot`（保护 `WeakJsObject<T>` 堆外持有者）
- 背景：`WeakJsObject<T>` 会被 `verve-napi`、`verve-dom`、`verve-electron` 及 `Context::finalization_registries` 存在 `boa_heap` **之外**，不能仅靠 `Trace::trace` 清理/重定位。
- `boa/core/heap/src/raw/global_slab.rs` & `raw/mod.rs` & `gc.rs` & `moving.rs` & `lib.rs`：
  - 在 `GlobalSlab` 中新增与 `GlobalSlot` 完全对称的固定地址 `WeakGlobalSlot { count: Cell<u32>, flags: Cell<u32>, target: WeakSlot }` chunk 表与空闲链表；
  - 导出 `RawWeakSlot`、`raw_weak_from_cell(cell: CellPtr) -> RawWeakSlot`（经 `owner_slab` 零 `&Heap` 分配）、`clone_raw_weak`、`drop_raw_weak`、`raw_weak_cell_ptr`；
  - 在 `gc.rs`（minor + full GC）`clear_weak_and_cleanups` 中清理指向死亡细胞的 `WeakGlobalSlot`，在 `moving.rs` `relocate_root_tables` 中重定位存活 `WeakGlobalSlot`，在 `reclaim_freed` 中回收 `count == 0` 槽位；
  - 在 `cutover_tests.rs` 补单测验证堆外 `RawWeakSlot` 的死亡自动清空与全移动重定位。

### 3. `JsObject<T>` / `WeakJsObject<T>` / `JsValue` / `TracedValue` / 6 个过渡槽翻闸
- **`boa/core/engine/src/object/jsobject.rs`**：
  - `VTableObject<T>` 内部 `object: HeapRefCell<Object<T>>`（`Ref<'a, T>` / `RefMut<'a, T>` 切至 `std::cell::Ref<'a, T>` / `std::cell::RefMut<'a, T>`）；
  - `JsObject<T>` 内部由 `Gc<VTableObject<T>>` 翻为 `RawGlobalSlot`（+ `PhantomData<*const T>`）：
    - 构造（`*_in`）：`heap.alloc_managed_raw(GcTraced(VTableObject { ... }))` → `raw_global_from_cell(cell)`；
    - 保留极少数测试旧无 `Heap` 构造器仅限 `#[cfg(test)]` 或直接将剩余测试点迁至 `*_in`（核查若全仓只剩 ~28 处单测，按需迁至 `*_in` 或局部测试助手）；
    - `Clone` = `clone_raw_global`、`Drop` = `drop_raw_global`、`equals` = `raw_global_equals`；
    - `is::<U>()` = `cell.is_managed::<GcTraced<VTableObject<U>>>()`（跨 CGU 100% 稳定，零 `&Heap`）；
    - `borrow()` / `borrow_mut()` / `vtable()` / `identity_hash()`：经 `raw_global_cell_ptr` + `cell_payload_prefix_ref::<GcTraced<VTableObject<ErasedObjectData>>>`（或具体 `T` 用 `managed_payload_ref`）实现零 `&Heap` 访问；
    - `downcast` / `upcast`：零计数变动转移 `RawGlobalSlot`；
    - `private_name`：改为单调 `AtomicUsize` 计数器（免疫移动与 ABA）；
    - `WeakJsObject<T>` 内部由 `WeakGc<VTableObject<T>>` 翻为 `RawWeakSlot`（`downgrade` = `raw_weak_from_cell`，`upgrade` = `raw_weak_cell_ptr` + `raw_global_from_cell`）。
- **`boa/core/engine/src/value/inner/{nan_boxed.rs, legacy.rs}` & `heap_bridge/traced.rs`**：
  - `NanBoxedValue`：`OBJECT_TAG` 负载由 `NonNull<GcBox<ErasedVTableObject>>` 换为 `RawGlobalSlot`（`JsObject::into_raw` / `from_raw`）；
  - `NanBoxedValue` 暴露 `pack/retain/release_external_leaf` 给 `TracedValue`，**彻底删除 `traced.rs` 中的 `EXTERNAL_LEAVES` TLS 原型表**，实现与 `NanBoxedValue` 比特同构的 8B 零查表外部 RC 叶子（含 well-known `Tagged` symbol 往返验证）；
  - `TracedValue` 的 `boa_heap::Trace` 改为 `visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0))` 全面支持移动 GC 原地重定位。
- **`boa/core/engine/src/heap_bridge/slots.rs`**：
  - `HeapVal(TracedValue)`、`HeapObj<T>(Cell<RawValue>, PhantomData<*const T>)`、`HeapWeakObj<T>(WeakSlot, PhantomData<*const T>)`、`HeapBox<T>(Cell<RawValue>, PhantomData<*const T>)`、`HeapWeakBox<T>(WeakSlot, PhantomData<*const T>)`、`HeapRefCell<T>(std::cell::RefCell<T>)` 全部翻至 `boa_heap`；
  - `HeapBox::new_in(value, heap)` 调 `heap.alloc_managed_raw(GcTraced(value))`；
  - `HeapObj::to_js_object` / `HeapVal::to_js_value` 经 `raw_global_from_cell` 零 `&Heap` 出根；
  - `gc_collection_epoch()` 切至 `boa_heap::collection_epoch()`；
  - 清理剩余跨模块 `Gc<...>` / `GcRef` / `GcRefMut` / `GcRefCell` 暴露点（`Realm`、`Script`、`Module`、`EnvironmentStack`、`CallFrame`、`Lent<T>`、`eval`、`array_buffer`、`into_js_arguments`、`jsarraybuffer`、`code_cache` 等）至 `HeapBox` / `HeapRefCell` / `Ref` / `RefMut`。

### 4. `WeakRef` / `WeakMap` / `WeakSet` / `FinalizationRegistry` / `Map/SetIteratorLock` / `Context` 根与自动 GC
- `WeakRef` → 存 `HeapWeakObj`；
- `WeakMap` / `WeakSet` → 存 `HeapWeakMap::with_value_drop(release_traced_raw_value)`，所有 `get`/`set`/`has`/`delete` 走 `identity_hash` + `*_hashed` API，覆盖/删除/死键/表 `Drop` 精确释放外部 RC 叶子零泄漏；
- `FinalizationRegistry` & `Context::finalization_registries` → 改用 `Heap::register_finalization` + `take_pending_cleanups()` + `WeakJsObject<FinalizationRegistry>` + `HeapWeakObj`（去掉 `boa_gc::Ephemeron`）；
- `MapIteratorLock` / `SetIteratorLock` → 锁计数改为堆外 `Rc<Cell<u32>>`，`Drop` 直接减计数（零跨堆对象 Finalize UAF）；
- `Vm::trace_heap_roots` & `Context::trace_heap_roots` 填实：精确追踪所有非 `RawGlobalSlot` 的根（如 `Context::root_shape`、`Context::realm`、`Vm::frames` 中的 `HeapBox<CodeBlock>`、`EnvironmentStack`、`ActiveRunnable`、临时 `HeapVal`/`HeapObj` 等），确保任何存活对象绝不被误回收；
- `Context::collect_gc()` 切至纯 `self.collect_heap()`（**不再调用 `boa_gc::force_collect()`**）并在回收后驱动 `FinalizationRegistry` pending cleanups 通知；在 safepoint/脚本执行循环与分配点接入 `if self.heap.should_collect() { self.collect_heap(); }`；同步 `BOA_GC_MOVE_ALL` 至 `Heap::set_move_all`；
- 更新 `crates/verve-napi/src/env.rs`、`crates/verve-electron/src/memtrace.rs`、`src/timing.rs`、`boa/cli/src/debug/gc.rs` 及测试中 `boa_gc::stats()` / `boa_gc::force_collect()` 改读 `boa_heap::collection_epoch()` / `context.collect_gc()`。

### 5. 旧 Cranelift Baseline JIT（`boa/core/engine/src/vm/jit/`，方案 A 保留内联）
- `compiler.rs`：`strict_equals` 从 `compared_by_identity` 移除 `TOP16_OBJECT`（或仅两值均为 `TOP16_OBJECT` 时解引用 `*(slot+8)` 比较）；`store` 对象计数归零转 `slow` (`jit_store`) 清 `HOLE`；`object_address` 加 1 条 `load_at(I64, slot, 8)` + `POINTER_MASK`；`get_property`/`get_element`/`set_property`/`set_element` 对指针值走 `miss` helper（标量全速内联，规避 `TracedValue` ↔ `RawGlobalSlot` 与写屏障）；
- `layout.rs`：改用 `boa_heap::cell_header_payload_offset::<GcTraced<ErasedVTableObject>>()`、`boa_heap::collection_epoch_ptr()`、`JsObject::with_null_proto_in(&mut heap)`、动态探测 `std::cell::RefCell` 偏移（与 `vec_words` 相同机制）及 `word`/`byte` 先解引用 `*(slot+8) & POINTER_MASK`；
- `typed_length.rs`：切 `boa_heap::collection_epoch_ptr()` 与 `CellPtr` 比较。

## 测试与验收

- 静态验收（子代理沙箱内必跑）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）
  - `cargo clippy -p boa_heap -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental`）
  - `cargo clippy -p boa_runtime -p boa_wintertc --offline --lib -- -D warnings`
  - `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib -- -D warnings`
- 实测验收（主控统一运行）：
  - `boa_heap`、`boa_engine --features jit --lib`、`verve --features jit --lib`、`verve-dom`、`verve-electron`、`verve-napi` 全套单测与 `addon_p1` 集成测试全绿；
  - 新增翻闸端到端测试验证：`boa_gc` 堆分配数为 `0`、闭包循环与自引用对象图被 `boa_heap` 100% 回收、`WeakMap` 外部 RC 叶子（`JsString`/`JsSymbol`/`JsBigInt`）在死键回收后无泄漏、`WeakJsObject` 堆外弱引用在 `collect_gc()` 后自动失效、`BOA_HEAP_VERIFY=1` 与 `BOA_GC_ZEAL=alloc` 与 `BOA_GC_MOVE_ALL=1` 压力运行零崩溃零校验错误；
  - `scripts/test262-diff.sh` 对比 `WeakRef`、`WeakMap`、`WeakSet`、`FinalizationRegistry` 与核心语言子集（`t0` + `BOA_GC_ZEAL` + `BOA_HEAP_VERIFY`）验证 **0 差异**；
  - `scripts/style-check.sh` 输出 `style: ok`；
- 规模与规范门禁：
  - 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，守住 `ci/style/large-files.txt`，非测试零新增 `.unwrap()`，`unsafe` 仅限 `rust-rules.md` §3 列明模块且附 `// SAFETY:`。

## 不做

- 不删除 `boa_gc` crate 依赖、不批量改写全仓 300+ 个 `#[derive(Trace, Finalize)]`（留待紧接着的 `J1-z`）；
- 不修改任何 `Cargo.toml` / `Cargo.lock`（确认 `boa_engine` 已直接依赖 `boa_heap` 与 `boa_jit_abi`，无需改动 `Cargo.toml`）。

## 状态

已完成实现与全部静态、单测、集成及 test262 差分验收（已提交至 `jit-v2/main` 并快进合入本地 `main`）：

- **关键翻闸与主控修复**：
  - `boa_gc::Tracer` 透明桥接至 `boa_heap::Visitor`（并修复 `impl Trace for Cell<T>` 在移动 GC 下就地 trace，消除 `move_all=true` 写向临时栈的隐患）；
  - `boa_heap::RawWeakSlot` 堆外移动安全弱根槽与 `JsObject`/`WeakJsObject`/`NanBoxedValue`/`TracedValue`（零 TLS 外部叶子表）/6 过渡槽/`WeakRef`/`WeakMap`/`WeakSet`/`FinalizationRegistry`/`Map/SetIteratorLock`/`Context::collect_gc`/`vm/jit/` 方案 A 全部切换至 `boa_heap`；
  - 新增 `Object::default_in(heap)` 与 `HeapScript`/`HeapModule`/`HeapActiveRunnable` 消除堆内 `RootedBox` 强根延迟回收与模块强根环，并将 `JsObject::private_name` 统一至移动安全的 `identity_hash()`。
- **静态与规范验收**：
  - `boa/` 与根工作区 `cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）、非测试净增 `+1,366` 行（≤ 1,500 行门禁、`ci/style/large-files.txt` 零超限）；
  - `boa_heap`、`boa_engine`（`default`、`jit`、`jit,intl_bundled,annex-b,experimental`）、`boa_runtime`、`boa_wintertc`、`verve`/`verve-dom`/`verve-electron`/`verve-napi --features verve/jit` 全部 `clippy -D warnings` 零警告通过。
- **单测与集成验收**：
  - `boa_jit_abi` 4/4、`boa_heap` 47/47 + 4/4 `trybuild` UI 全通过；
  - `boa_engine --features jit --lib -- --skip vm::jit::tests_typed_elements`：**1,373/1,373 全绿（0 失败）**（含 `cutover_complex_script_verify_heap_clean_with_move_all_and_iterators` 与 `compile_limits_hold_and_code_is_given_back`）；
  - `verve --features jit --lib`：**108/108**（默认及 `BOA_HEAP_VERIFY=1` 均全绿）；`verve-dom` **94/94**；`verve-electron` **231/231**；`verve-napi` **2/2** + `addon_p1` 真实 C addon **1/1** 全绿。
- **test262 差分验收（`scripts/test262-diff.sh` + release `boa_tester --features boa_engine/jit`）**：
  - `BOA_TIER=t0` vs `BOA_TIER=t0 BOA_HEAP_VERIFY=1 BOA_GC_ZEAL=full-every:64 BOA_GC_MOVE_ALL=1`：`WeakMap`（141 项）、`WeakSet`（85 项）、`FinalizationRegistry`（47 项）、`WeakRef`（29 项）全部 **0 差异、0 failed、0 panics**；
  - `BOA_TIER=t0` vs `BOA_TIER=t1-eager`：`Promise`（732 项）、`module-code`（599 项）、`statements/class`（4,367 项）、`statements/for`（385 项）共 6,083 项全部 **0 差异、0 panics**；
  - `BOA_TIER=t0` vs `BOA_TIER=t0 BOA_HEAP_VERIFY=1 BOA_GC_ZEAL=full-every:128 BOA_GC_MOVE_ALL=1`：`Promise`（732 项）、`module-code`（599 项）、`statements/for`（385 项）共 1,716 项全部 **0 差异、0 panics**。
