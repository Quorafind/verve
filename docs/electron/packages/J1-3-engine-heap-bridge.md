# J1-3 引擎接入 `boa_heap`、`RawGlobalSlot` 外观底座与精确根桥接

**依赖**：J1-1、J1-2、J0-2（均已合入 `jit-v2/main`）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/core/heap/src/**`、`boa/core/engine/Cargo.toml`、`boa/core/engine/src/heap_bridge/**`、`boa/core/engine/src/lib.rs`、`boa/core/engine/src/context/mod.rs`、`boa/core/engine/src/vm/mod.rs`

## 目标

为 `J1-4..J1-n` 按目录渐进迁移 `boa_engine` 与 `verve` 类型铺好完整桥梁，使新堆 `boa_heap` 正式接入 `Context` 与 `Vm`，同时保持既有 `boa_engine`、`verve`、`test262` 测试 100% 绿灯无退步：

1. **在 `boa_heap` 补齐 8 字节 NaN-boxed 兼容外观底座与通用托管单元**：
   - 分块固定地址 `RawGlobalSlot`（8 字节对齐、`#[repr(C)]`、永不搬家、`count: Cell<u32>` 在偏移 0），每个 `RawGlobalSlot` 仅占 1 个 48 位对齐指针，可直接装入 8 字节 NaN-boxed `JsValue` / `JsObject` 外观；`clone_raw_slot` 与 `drop_raw_slot` 无需 `&mut Heap` 即可增减引用计数并在归零时释放槽位。
   - 通用托管单元 `ManagedCell<T: Trace + 'static>`：为任意 `T: boa_heap::Trace + 'static` 提供 per-type 静态 `CellShape`（自动追踪 + `drop_in_place` finalizer），免去为 355 个迁移类型手写 `CellKind` 样板。
   - 基于 ephemeron 的 `HeapWeakMap`（键为 `CellPtr`、值为 `RawValue`），供后续 `WeakMap` / `WeakSet` / `FinalizationRegistry` 迁出 `boa_gc`。
   - `Heap` 接入 `GcZeal` 与 `verify_on_gc` 选项（与 J0-2 的 `HeapOptions` 打通）。
2. **在 `boa_engine` 正式挂接 `boa_heap::Heap` 与精确根扫描**：
   - `Context` 持有 `heap: boa_heap::Heap`（遵守 `rust-rules.md` §7：每个 `Context` 独立持有，无全局 `static mut` / `Mutex`），同步 `HeapOptions`（`zeal`、`verify`）到 `Context::heap`。
   - `Context` 暴露 `heap()`, `heap_mut()`, `no_gc()`, `scope(|context, scope| ...)`, `collect_heap()`, `heap_stats()`，其中 `Context::scope` 允许闭包同时持有 `&mut Context` 和 `&Scope<'s>` 且 `for<'s>` 编译期阻断 `Local` 逃逸。
   - 建立 `boa_engine::heap`（`src/heap_bridge/`）：
     - 导出 `boa_heap` 全套句柄、`Trace`、`ManagedCell`、`RawGlobalSlot`、`HeapWeakMap`；
     - `Vm::trace_heap_roots(&self, visitor: &mut Visitor)`：将旧 `Vm::stack`（`Vec<JsValue>` 寄存器区）、`return_value`、`pending_exception`、`native_active_function`、`frames` 登记为精确根扫描入口；
     - `Context::trace_heap_roots(&self, visitor: &mut Visitor)`：汇总 VM 栈根 + `kept_alive` + `realm` 等 `Context` 根，在 `Context::collect_heap()` 中联合 `ScopeArena` 与 `GlobalTable` 执行精确 GC（启用 `HeapOptions::verify` 时在 GC 前后自动执行 `Heap::verify`）；
     - 兼容外观类型 `FacadeValue` / `FacadeObject` 演示并验证 8 字节 NaN-boxed `RawGlobalSlot` 外观与 `RawValue` 的零歧义互转，为下一包 `J1-4` 切换 `Object`/`PropertyMap`/`JsObject` 奠定稳定契约。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（值表示、句柄、根、兼容外观）
- `docs/jit-v2/rust-rules.md`（§3 unsafe 边界、§5 可变性与 GC、§7 线程与无全局状态）
- `boa/core/heap/src/lib.rs`、`boa/core/heap/src/global.rs`、`boa/core/heap/src/raw/scope_arena.rs`、`boa/core/heap/src/gc.rs`
- `boa/core/engine/src/context/mod.rs`、`boa/core/engine/src/vm/mod.rs`、`boa/core/engine/src/vm/options.rs`

## 接口契约

1. **`boa_heap` 新增能力**：
   - `raw/global_slab.rs`（`unsafe` 严格限定在 `boa/core/heap/src/raw/`，每块带 `// SAFETY:`）：
     - `#[repr(C)] pub struct GlobalSlotHeader { pub count: Cell<u32>, flags: Cell<u32>, value: Cell<RawValue> }`（8 字节对齐，分块 `Box<[GlobalSlot; 256]>` 固定地址存储，永不重分配移动）；
     - `RawGlobalSlot`（`Copy` 封装 `NonNull<GlobalSlot>`，8 字节对齐 48 位地址，可通过 `to_raw_object_bits() -> u64` 编码进 `0x7FFC` 标签）；
     - `Heap::alloc_raw_global(&mut self, value: RawValue) -> RawGlobalSlot`、`clone_raw_global(slot)`、`drop_raw_global(slot)`（减到 0 将 `value` 置 `RawValue::HOLE` 并标记空闲供回收复用）、`raw_global_value(slot) -> RawValue`、`GlobalTable` 扫描 `GlobalSlab` 全部 `count > 0` 槽并在分配/GC 时回收已归零槽进空闲链！
   - `managed.rs`（`unsafe` 仅委托 `raw`）：
     - `#[repr(C)] pub struct ManagedCell<T: Trace + 'static> { header: CellHeader, value: T }`，实现 `HeapCell` 与 `Trace`；
     - 为任意 `T: Trace + 'static` 提供 `managed_shape::<T>() -> &'static CellShape`（利用 `CellKind` 泛型单态化 `size_of::<ManagedCell<T>>()`、`trace_managed::<T>`、`finalize_managed::<T>`，支持自动注册到 `Heap`）；
     - `Heap::alloc_managed<'s, T: Trace + 'static>(&mut self, scope: &Scope<'s>, value: T) -> Local<'s, ManagedCell<T>>` 与 `Heap::alloc_managed_raw<T: Trace + 'static>(&mut self, value: T) -> CellPtr`。
   - `weak_map.rs`（`#![forbid(unsafe_code)]`）：`HeapWeakMap`（`#[repr(C)]` 托管单元，条目在 `trace` 时通过 `Visitor::visit_ephemeron_slots` 自动保活存活键对应的值并在键死亡后清零与惰性收缩）。
   - `Heap::set_zeal(&mut self, zeal_every: Option<u32>)` 与 `Heap::set_verify_on_gc(&mut self, enabled: bool)`，支持 `BOA_GC_ZEAL` 与 `BOA_HEAP_VERIFY`。
2. **`boa_engine::heap` 接入与 `Context` API**：
   - `Context::heap(&self) -> &boa_heap::Heap`、`Context::heap_mut(&mut self) -> &mut boa_heap::Heap`、`Context::no_gc(&self) -> boa_heap::NoGc<'_>`；
   - `Context::scope<R>(&mut self, f: impl for<'s> FnOnce(&mut Context, &boa_heap::Scope<'s>) -> R) -> R`（进入记水位，退出经 RAII guard 恢复；闭包内可同时持有 `&mut Context` 和 `&Scope<'s>`！）；
   - `Context::collect_heap(&mut self)`（先收集 `Context::trace_heap_roots` 根，再调用 `heap.collect(&roots)`；若 `heap_options.verify` 为真则在前后执行 `heap.verify(&roots)` 并在出错时 panic 暴露堆破坏！）；
   - `Context::heap_stats(&self) -> boa_heap::HeapStats`；
   - `Context::set_heap_options` / `HeapOptionsGuard::drop` 同步更新 `Context::heap` 的 zeal 与 verify 标志；
   - `Vm` 注册精确根扫描回调接口与 `Vm::trace_heap_roots`（扫描 `stack` 中的托管对象引用及扩展根槽），同时保持现有 `boa_gc` / `JsValue` / `JsObject` / 旧 baseline JIT 100% 正常工作。

## 测试与验收

- `boa_heap` 单元测试：
  - `RawGlobalSlot` 8 字节对齐与 48 位地址验证、`clone_raw_global`/`drop_raw_global` 计数与归零复用、GC 保活存活槽与回收归零槽、`verify` 校验；
  - `ManagedCell<T>` 带 `#[derive(boa_heap::Trace)]` 嵌套成员图、环引用回收、死亡精确调用 `Drop`（原子计数器验证零泄漏）；
  - `HeapWeakMap` 键存活保值、键死亡自动清除条目、ephemeron 链式传导；
  - `zeal` 与 `verify_on_gc` 自动触发验证。
- `boa_engine` 集成单元测试（`boa/core/engine/src/heap_bridge/tests.rs`）：
  - `Context::scope` 嵌套、`escape`、同时使用 `&mut Context`（执行 JS `eval` + `alloc_managed`）与 `&Scope<'s>`；
  - `Context::collect_heap()` 在 `BOA_HEAP_VERIFY` 开启下零错误，存活根保活、不可达托管单元释放且 `Drop` 触发；
  - `Vm` 栈根登记与 `RawGlobalSlot` 8 字节 NaN-boxed 外观往返测试；
  - 原有 `boa_engine` 测试与 `verve` 测试无任何回归。
- `boa/` 内：`cargo test -p boa_heap`、`cargo test -p boa_engine --features jit --lib heap_bridge`、`cargo clippy -p boa_heap -p boa_engine --features jit --all-targets -- -D warnings`（含与不含 `jit`）、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包尚不切换现有 `JsObject` 的 `Gc<VTableObject>` 底层（留待 `J1-4` 与 `PropertyMap`/`WeakRef`/`WeakMap` 一起安全切换，防止自引用对象泄漏破坏 `WeakRef` test262）；不删除 `boa_gc`（归 `J1-z`）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：

- **非测试源码净增**：1427 行（≤ 1500 行上限；已修改文件净增 +370 行，新增非测试文件 +1057 行；另新增单元测试 +656 行）。
- **实测验收**：
  - `cargo test -p boa_heap`：22/22 单元测试 + 4/4 `trybuild` 编译期 UI 测试通过；
  - `cargo test -p boa_engine --features jit --lib heap_bridge`：4/4 通过；
  - `cargo test -p boa_engine --features jit --lib vm::options`：5/5 通过；
  - `cargo test -p boa_engine --features jit --lib vm::jit::option_tests`：5/5 通过；
  - `cargo test -p verve --features jit --lib embed`：4/4 通过；
  - `cargo clippy --all-targets -- -D warnings`（含与不含 `jit`）、`cargo fmt --all --check` 与 `scripts/style-check.sh` 全量通过。
- **`boa_heap` 摘要**：
  - `raw/global_slab.rs`：实现 8 字节对齐 `#[repr(C)] GlobalSlot`（别名 `GlobalSlotHeader`）、分块固定地址 `GlobalSlab` 与 8 字节 `RawGlobalSlot`（`to_tagged_object_bits`/`from_tagged_object_bits`/`inc_ref`/`dec_ref`/`ref_count`/`get_raw`/`set_raw` 及 `clone_raw_global`/`drop_raw_global`/`raw_global_value`），集成至 `Heap::alloc_raw_global`/`live_raw_globals`/`raw_global_slot_count`、`Heap::collect` 与 `Heap::verify`。
  - `managed.rs`（`#![forbid(unsafe_code)]`）：实现 `ManagedCell<T: Trace + 'static>`、`managed_shape::<T>()` 静态单态 `CellShape`（自动追踪与按 `needs_drop::<T>()` 注册 `drop_in_place` finalizer），以及 `Heap::alloc_managed`/`alloc_managed_without_zeal`/`alloc_managed_raw`。
  - `weak_map.rs`（`#![forbid(unsafe_code)]`）：实现 ephemeron 驱动的 `HeapWeakMap`（键为 `CellPtr`、值为任意 `RawValue`），配合 `EphemeronValueSlot` 与 `Visitor::visit_ephemeron_value` 在 GC 时自动保活存活键对应值、清除死键条目并支持 `compact()`。
  - `gc.rs` / `handle.rs` / `verify.rs`：接入 `set_zeal`/`zeal`/`set_verify_on_gc`/`verify_on_gc`/`will_trigger_zeal`/`note_allocation_zeal`/`collect_with_verify`、`Heap::scope_with`（零 `unsafe` 供 `Context::scope` 复用）、`Value::from_raw_checked`/`from_raw_global`/`as_cell_ptr` 与 `Visitor::cells`。
- **`boa_engine` 摘要**：
  - `heap_bridge/`（导出为 `boa_engine::heap_bridge` 与 `boa_engine::heap`，`#![forbid(unsafe_code)]`）：re-export `boa_heap` 公开 API，实现 `FacadeValue` / `FacadeObject` 8 字节 NaN-boxed `RawGlobalSlot` 外观、`Vm::trace_heap_roots` 与 `Context::heap`/`heap_mut`/`no_gc`/`scope`/`alloc_managed`/`trace_heap_roots`/`collect_heap`/`verify_heap`/`heap_stats`/`push_vm_heap_root`/`pop_vm_heap_root`/`vm_heap_roots`。
  - `context/mod.rs` / `vm/mod.rs` / `vm/options.rs`：`Context` 独立持有 `boa_heap::Heap`，`ContextBuilder::build`、`Context::set_heap_options` 与 `HeapOptionsGuard::drop` 自动同步 `zeal` 与 `verify` 到 `Context::heap`；`Vm` 增加 `heap_roots` 与 `Stack::as_slice` 根扫描入口。
