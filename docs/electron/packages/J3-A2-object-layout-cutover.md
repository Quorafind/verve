# J3-A2 全引擎对象切入 32B `ObjectHeader`、4 内槽 `OrdinaryObjectCell` 与单轨 `ShapeCell`

**依赖**：J3-A1（`19a720a3f`，已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1,200 行，预计 +400 ~ +750 行）  **修改**：`boa/core/engine/src/{object/**,context/{mod.rs,intrinsics.rs},heap_bridge/{mod.rs,slots.rs,tests.rs,traced_tests.rs},builtins/{builder.rs,array/*,array_buffer/mod.rs,error/type.rs,function/mod.rs,iterable/entry_destructuring.rs,object/for_in_iterator.rs,regexp/mod.rs,typed_array/object.rs},interop/into_js_arguments.rs,value/display/object.rs,vm/{mod.rs,inline_cache/*,opcode/*,jit/{layout.rs,typed_elements.rs,typed_length.rs,helpers.rs,tests*.rs}}}`、`crates/verve-electron/tests/jit.rs`

## 目标

以**单轨统一、宿主业务源码 100% 零修改**的方式，将全引擎对象表示从 `ManagedCell<VTableObject<T>>` + `HeapRefCell<Object<T>>` + 旧双字 `Shape` 整体切换至 J3-A1 落位的 32B `ObjectHeader` + `HEAP_SHAPE_BIT` 1-word `ShapeCell` + 内槽位 + `SlotArrayCell`：
1. 普通对象落为严格 **64B（1 cache line）** `OrdinaryObjectCell`（32B `ObjectHeader` + 4 个 8B `TracedValue` 内槽，零堆外 `Vec` 解引用、零 `HeapRefCell`），原生/内建/宿主对象落为固定 **56B 非泛型** `NativeObjectCell`（32B `ObjectHeader` + `vtable` + `Box<dyn NativeCellData>`，全引擎仅 2 个 `CellKind`，彻底避免 `ShapeCell.instance_kind` TypeId 爆炸并天然同构 `02-objects.md` 终态 `HostObject`）；
2. 统一 `1 属性 = 1 槽位`（Accessor 存 1 个 `AccessorPairCell`，消灭 Data↔Accessor 移位与跨内/外槽边界），普通与原生对象共用同一套 `ShapeCell` + `SlotArrayCell` 具名属性引擎；
3. `ObjectGuard` / `ObjectGuardMut` + `PropertiesView` 过渡兼容外观覆盖全部宿主调用（`src/uncaught.rs:138,170` 与 ~240 处 `downcast_ref`/`downcast_mut`/`is::<T>` 100% 零改动）；
4. `Object::private_elements` 全量迁入 `Context::private_elements: boa_heap::HeapWeakMap`（含 3 处根追踪与 `PrivateElementsCell` 写屏障）；
5. 按 `docs/jit-v2/09-stages.md` 锁定决策，让旧 Cranelift `vm/jit/{layout,typed_elements,typed_length}` 自动退回 fast helpers，并完成 7 处 layout/inline-path 硬断言测试排雷（含 `crates/verve-electron/tests/jit.rs:159-162`）。

## 核心改动清单

### 1. 新对象堆单元与过渡兼容外观（`object/cell.rs`, `object/guard.rs`, `object/jsobject.rs`, `object/mod.rs`）
- **`boa/core/engine/src/object/cell.rs`**（新增）：
  - `OrdinaryObjectCell`（`#[repr(C)]`，64B：`header: ObjectHeader` + `inobject: [TracedValue; 4]`，编译期断言 `size_of == 64`、`offset_of!(inobject) == 32`）与 `ORDINARY_OBJECT_CELL_KIND`（`SizeRule::Fixed(64)`，trace `header` + `inobject[0..4]`，finalize 清理 `inobject[0..4]` 外部 RC 叶子）。
    - 无 `vtable` 字段：默认返回 `&ORDINARY_INTERNAL_METHODS`（将 `ORDINARY_INTERNAL_METHODS` 从 `const` 改为 `static` 保证地址唯一）；仅 `Object.prototype`（`context/intrinsics.rs:215`）置 `ObjectFlags::IMMUTABLE_PROTO` 返回 `&IMMUTABLE_PROTOTYPE_EXOTIC_INTERNAL_METHODS`。
    - 过渡态 `ObjectGuard` 借用计数复用 `ObjectHeader.flags` 高 16 位（0 额外字节，保留 `tests/reentrant.rs:137-143` 借用冲突语义，J3-D 清除）。
  - `NativeObjectCell`（`#[repr(C)]`，56B：`header: ObjectHeader` + `vtable: &'static InternalObjectMethods` + `data: Box<dyn NativeCellData>`）与 `NATIVE_OBJECT_CELL_KIND`（`SizeRule::Fixed(56)`，trace `header` + `data.trace(visitor)`，finalize 释放 `Box`）。
    - `is::<T>()` 比较 `data.type_id() == TypeId::of::<T>()`；`downcast_ref::<T>()` / `downcast_mut::<T>()` 向下转型为 `&HeapRefCell<T>` 返回标准 `Ref`/`RefMut`（`downcast_mut` 自动触发 `mark_dirty_cell(cell)`！）。
    - `downcast_ref::<OrdinaryObject>()` / `downcast_mut::<OrdinaryObject>()` 对 `OrdinaryObjectCell` 通过 ZST 静态 `RefCell<OrdinaryObject>` 保持 100% 兼容。
  - `AccessorPairCell`（`ManagedCell<AccessorPair { get: HeapVal, set: HeapVal }>`），与 `shape/v2.rs` 配合实现 `1 属性 = 1 槽位`（`PropertyKind::slot_width` 恒为 1）。
  - 空 `slots` 与空 `elements` 统一存 `RawValue::NULL`（避免无 `&Context` 构造函数向 `PermSpace` 泄漏空单例）。
  - 过渡态 `DictPropertiesCell`（有序哈希表，维护 String 先于 Symbol 顺序与单调 `version` / `property_count`，J3-C 原地换为堆内 `NameDictionaryCell`）与 `ElementsBoxCell`（包装 `HeapRefCell<IndexedProperties>`，J3-B 原地换为堆内变长 `ElementsCell`）。
  - 所有写点严格配齐 `boa_heap::mark_dirty_cell` 写屏障：`inobject[i]`、`SlotArrayCell[i]`、`DictPropertiesCell`、`ElementsBoxCell`、`ObjectHeader.{shape,slots,elements}`、`NativeObjectCell` 可变借用。
- **`boa/core/engine/src/object/guard.rs`**（新增）：
  - `ObjectGuard<'a, T>` / `ObjectGuardMut<'a, T>` 及 `PropertiesView<'a>` / `PropertiesViewMut<'a>`，完整承接既有 `borrow()` / `borrow_mut()` / `try_borrow()` / `try_borrow_mut()` / `properties()` 调用面。
- **`boa/core/engine/src/object/jsobject.rs` & `object/mod.rs`**：
  - 删除 `VTableObject<T>`、`VTABLE_OBJECT_OFFSETS`、`AsRef<RefCell<Object<T>>>`、`alloc_vtable_object`；
  - `JsObject` 构造按 `TypeId::of::<T>() == TypeId::of::<OrdinaryObject>()` 路由至 `OrdinaryObjectCell` 或 `NativeObjectCell`；
  - `identity_hash()` / `raw_identity_hash()` / `set_identity_hash_for_test()` 改读 `ObjectHeader.hash`；`RecursionLimiter` 改以 `cell_ptr().addr()` 标识对象；
  - `ConstructorBuilder` 不再在栈上构造旧 `Object<OrdinaryObject>`，改为直接持有堆上 `prototype: JsObject` 与属性清单。

### 2. 单轨接入 `ShapeCell`（`object/shape/v2.rs`, `object/shape/{mod.rs,root_shape.rs,shared_shape/template.rs}`）
- `shape/v2.rs`：
  - 将 `PropertyKind::slot_width()` 统一改为 `1`（1 属性 = 1 槽位）；
  - 补全 `transition_change_prototype_in`、`unique_in`（`ShapeFlags::DICTIONARY`）、`keys()`（严格先 String 后 Symbol 按插入序）、`collect_enumerable_string_keys()`、`has_enumerable_string_key()`；
  - 字典模式下删属性 / 改属性种类（Data↔Accessor）/ 改原型时分配新 `ShapeCell` 立即失效弱缓存；`set_heap_shape` 前 `debug_assert!` 校验 `instance_kind` 一致防止 `OrdinaryObjectCell` 与 `NativeObjectCell` 混用 Shape！
- `Shape`（对外 8B `RawGlobalSlot` 句柄）、`HeapShape`（堆内 8B `Cell<RawValue>`，实现 `Trace`）、`WeakShape`（8B `WeakSlot`）；`RootShape` 仅持有 `(ordinary: HeapShape, native: HeapShape)`；`ObjectTemplate` 绑定 `ordinary`/`native` 直接批量填充内槽与 `SlotArrayCell`。

### 3. `private_elements` 全量迁入 `Context::private_elements: HeapWeakMap`
- `context/mod.rs`：在 `Context`（字段顺序在 `heap` 之前）新增 `pub(crate) private_elements: boa_heap::HeapWeakMap`；
- `heap_bridge/mod.rs`：`trace_heap_roots` / `collect_heap_auto` / `collect_heap` 三处补 `Trace::trace(&self.private_elements, &mut visitor)`；
- `object/operations.rs` + `vm/opcode/{binary_ops/mod.rs,set/private.rs}`：全部 8 处私有元素读写迁至 `context.private_elements` + `PrivateElementsCell`（写入补 `mark_dirty_cell`；`private_set` 调用 setter 前先释放 `RefMut`）；删除 `Object::private_elements`。

### 4. 引擎内调用点机械适配 & 旧 `vm/jit/` 退回 + 7 处测试排雷
- 适配 `internal_methods/{mod.rs,string.rs}`、`context/intrinsics.rs`、`builtins/{builder.rs,array/*,array_buffer/mod.rs,error/type.rs,function/mod.rs,iterable/entry_destructuring.rs,object/for_in_iterator.rs,regexp/mod.rs,typed_array/object.rs}`、`interop/into_js_arguments.rs`、`value/display/object.rs`、`vm/{inline_cache/*,opcode/*}`、`heap_bridge/slots.rs`；
- `vm/jit/{layout.rs,typed_elements.rs}`：`compute()` 直接返回 `None` 并删除旧布局探测代码；`typed_length.rs` 退回安全解释快路径；`helpers.rs` 适配新槽位 API；
- 排雷全部 7 处旧 layout/inline-path 硬断言测试：
  1. `boa/core/engine/src/vm/jit/tests.rs:1085` (`object_layout_checks_out`)
  2. `boa/core/engine/src/vm/jit/tests.rs:1130` (`collections_invalidate_property_caches`)
  3. `boa/core/engine/src/vm/jit/tests_typed_elements.rs:74` (`the_layout_of_typed_arrays_checks_out`)
  4. `boa/core/engine/src/vm/jit/tests_typed_elements.rs:117` (`only_functions_that_saw_a_typed_array_get_the_inline_path`)
  5. `boa/core/engine/src/vm/jit/tests_typed_length.rs:267` (`typed_array_length_sites_fill_once_and_a_collection_costs_one_miss`)
  6-7. `crates/verve-electron/tests/jit.rs:159-162` (`assert_compiled` 取消 `layout_checked` 硬断言，改为验证 `!measured.layout_checked` 同时保留功能与编译条目断言)。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve-electron --test jit --features jit --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_engine --features jit --lib` 全量单测（含默认模式与 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full-every:64` 压力测试，0 `MissingWriteBarrier` 0 `DanglingReference`）；
  - `verve`、`verve-dom`、`verve-electron`（含 `tests/jit.rs`）、`verve-napi` 全量单测全绿；
  - `scripts/test262-diff.sh` 抽样高压（`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full-every:64`）0 差异 0 panic。

## 状态

已完成（非测试净减 `-44` 行、宿主业务源码 0 修改；`style: ok`、`boa_engine --features jit --lib` 1,385/1,385 全绿、`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231 + `tests/jit.rs` 3/3、`verve-napi` 2/2、`boa_wintertc` clippy 全绿；`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full-every:64` 下 `boa_engine` 0 `MissingWriteBarrier` 0 `DanglingReference` 及 `test262-diff.sh` 6 套 3,248 项 0 差异 0 panic）。
