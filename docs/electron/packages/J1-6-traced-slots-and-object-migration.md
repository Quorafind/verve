# J1-6 零跨堆环过渡抽象底座与 `boa_engine/src/object/` 迁移

**依赖**：J1-3、J1-4（均已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/heap_bridge/**`、`boa/core/engine/src/object/**`、`boa/core/engine/src/builtins/array/{fast,mod}.rs`、`boa/core/engine/src/vm/jit/layout.rs`，以及 14 个 `boa/core/engine/src/{builtins,vm}/` 中对 `PropertyMap::storage`（`ObjectStorage = Vec<HeapVal>`）的最小读写适配点（`builtins/{array/array_iterator,builder,function/mod,iterable/entry_destructuring,regexp/mod,typed_array/object}.rs`、`vm/{code_block,inline_cache/{mod,add},jit/{helpers,typed_length},opcode/{get/property,push/array,set/property}}.rs`）

## 目标

为整个 J1-6..J1-11 零跨堆环迁移建立统一的堆内字段过渡抽象层，并率先完成 `boa_engine` 最核心的 `object/` 目录（`PropertyMap`、`IndexedProperties`、`Shape`/`SharedShape`/`UniqueShape`、`ForwardTransition`、`PrivateElement`、`Object<T>`）向该抽象层的迁移，同时保持 `PropertyMap` / `IndexedProperties` / `Shape` 内存布局与原 `boa_gc` 100% 逐字节一致（旧 baseline JIT `layout.rs` 与全部现有测试零回归）。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（值表示、句柄、`Trace` 字段迁移、堆外 RC 叶子）
- `docs/electron/packages/J1-4-explicit-heap-constructors.md`（零跨堆环路线与 4 项前期调研硬约束）
- `boa/core/engine/src/heap_bridge/{mod,facade,tests}.rs`
- `boa/core/engine/src/object/{mod,property_map,datatypes,jsobject}.rs`、`boa/core/engine/src/object/shape/**`
- `boa/core/engine/src/vm/jit/layout.rs`（核查 `PropertyMap`/`IndexedProperties`/`Shape` 精确偏移假设）

## 接口契约

1. **8 字节 `TracedValue` 原型与堆外 RC 叶子 `Drop` 保障（`boa/core/engine/src/heap_bridge/traced.rs`）**：
   - `#[repr(transparent)] pub struct TracedValue(u64)`（编译期断言 `size_of == 8`、`align_of == 8`），为 J1-12 翻闸提供完整、经实测验证的 8 字节堆内值存储：
     - `OBJECT_TAG`：存裸 `CellPtr`（无计数，非 `RawGlobalSlot` 强根；实现 `boa_heap::Trace` 追踪对象指针，绝不形成自环泄漏！）；
     - `STRING_TAG` / `SYMBOL_TAG` / `BIGINT_TAG`（J1 堆外 RC 叶子，J9a 才入堆）：提供明确的 `Drop` 与 `Clone` 引用计数回调/钩子（或在过渡期内通过 `JsString`/`JsSymbol`/`JsBigInt` 外部 RC 计数完整实现与单测验证：覆写、删除、或所在 `ManagedCell` 被 GC finalizer 销毁时**零 RC 泄漏、零 double-free**！）；
     - 标量（`Int32`/`Float64`/`Bool`/`Null`/`Undefined`/`Hole`）：纯位复制，无 `Drop`。
   - 全部逻辑保持零 `unsafe`（若需与 `JsString`/`JsSymbol`/`JsBigInt` 指针转换，仅复用 `JsValue`/`NanBoxedValue` 已有安全 API 或通过枚举内部测试钩子，绝不在 `heap_bridge` 新增 `unsafe`！`heap_bridge` 必须保持 `#![forbid(unsafe_code)]`！）。
2. **零跨堆环过渡抽象家族（`boa/core/engine/src/heap_bridge/slots.rs`，`#![forbid(unsafe_code)]`）**：
   - 过渡期（J1-6..J1-11）底层封装 `boa_gc`（100% 零跨堆环，旧 JIT `layout.rs` 零破坏），**公开方法签名对齐 J1-12 翻闸终态**，全部 `#[repr(transparent)]` 并附编译期 `size_of` / `align_of` 断言：
     - `HeapVal`（过渡期 `#[repr(transparent)] pub struct HeapVal(JsValue)`，断言 `size_of::<HeapVal>() == size_of::<JsValue>()`）：
       - `from_js_value(v: JsValue) -> Self`、`to_js_value(&self) -> JsValue`、`into_js_value(self) -> JsValue`、`undefined()`、`null()`、`as_js_value(&self) -> &JsValue`（供过渡期只读检视，绝不隐式 `Deref` 暴露以免误导终态语义）；
       - 实现 `Clone`、`Debug`、`PartialEq`、`Eq`、`Default`、`boa_gc::Trace`、`boa_gc::Finalize`、`From<JsValue>`。
     - `HeapObj<T: NativeObject = ErasedObjectData>`（过渡期 `#[repr(transparent)] pub struct HeapObj<T>(JsObject<T>)`，断言 `size_of == size_of::<JsObject<T>>()`）：
       - `from_js_object(obj: JsObject<T>) -> Self`、`to_js_object(&self) -> JsObject<T>`、`into_js_object(self) -> JsObject<T>`、`as_js_object(&self) -> &JsObject<T>`、`ptr_eq(&self, other: &Self) -> bool`、`addr(&self) -> usize`；
       - 实现 `Clone`、`Debug`、`PartialEq`、`Eq`、`Hash`、`boa_gc::Trace`、`boa_gc::Finalize`、`From<JsObject<T>>`。
     - `HeapWeakObj<T: NativeObject = ErasedObjectData>`（过渡期 `#[repr(transparent)] pub struct HeapWeakObj<T>(WeakJsObject<T>)`）：
       - `from_js_object(obj: &JsObject<T>) -> Self`、`from_heap_obj(obj: &HeapObj<T>) -> Self`、`upgrade(&self) -> Option<JsObject<T>>`、`is_alive(&self) -> bool`；
     - `HeapBox<T: boa_gc::Trace + ?Sized>`（过渡期 `#[repr(transparent)] pub struct HeapBox<T>(boa_gc::Gc<T>)`，断言 `size_of == size_of::<boa_gc::Gc<T>>()`）：
       - `new(value: T) -> Self`、`as_ref(&self) -> &T`（+ `Deref<Target = T>`）、`ptr_eq(a: &Self, b: &Self) -> bool`、`downgrade(&self) -> HeapWeakBox<T>`；
     - `HeapWeakBox<T: boa_gc::Trace + ?Sized>`（过渡期 `#[repr(transparent)] pub struct HeapWeakBox<T>(boa_gc::WeakGc<T>)`）：
       - `upgrade(&self) -> Option<HeapBox<T>>`、`from_box(b: &HeapBox<T>) -> Self`；
     - `HeapRefCell<T: ?Sized>`（过渡期 `#[repr(transparent)] pub struct HeapRefCell<T>(boa_gc::GcRefCell<T>)`，断言 `size_of == size_of::<boa_gc::GcRefCell<T>>()`）：
       - `new(value: T) -> Self`、`borrow(&self)`、`borrow_mut(&self)`、`try_borrow(&self)`、`try_borrow_mut(&self)`、`into_inner(self)`。
   - **关键不变量**：`#[repr(transparent)]` 保证 `Vec<HeapVal>`、`ThinVec<HeapVal>`、`Shape`（双字）与原 `Vec<JsValue>`、`ThinVec<JsValue>`、`Shape` 内存布局 100% 一致，旧 baseline JIT `ObjectLayout::compute()` 100% 校验通过！
3. **迁移 `boa/core/engine/src/object/` 核心数据结构**：
   - `PropertyMap`（`object/property_map.rs`）：
     - `ObjectStorage`（`object/mod.rs:61`）切换为 `Vec<HeapVal>`；
     - `IndexedProperties::{DenseElement(ThinVec<HeapVal>), SparseElement(Box<FxHashMap<u32, HeapVal>>), SparseProperty(Box<FxHashMap<u32, PropertyDescriptor>>)}`（保持 `#[repr(u64)]` 变体顺序 0/1/2/3/4 严格不变！）；
     - 同步更新 `builtins/array/fast.rs`（7 处）、`builtins/array/mod.rs`（1 处）与 `vm/jit/layout.rs:241`（1 处）对 `DenseElement` 的少量访问，外部 `PropertyMap` 公开 API 返回 `JsValue` 保持兼容；
   - `PrivateElement`（`object/mod.rs`）：内部字段 `Field(HeapVal)`、`Method(HeapObj)`、`Accessor { getter: Option<HeapObj>, setter: Option<HeapObj> }`；
   - `Shape` / `SharedShape` / `UniqueShape` / `RootShape` / `PropertyTable` / `ForwardTransition`（`object/shape/**`）：
     - `SharedShape`、`UniqueShape`、`PropertyTable` 底层 `Gc<...>` / `GcRefCell<...>` / `WeakGc<...>` 全部切换为 `HeapBox` / `HeapRefCell` / `HeapWeakBox`；
     - `SharedShapeInner.prototype` / `UniqueShapeInner.prototype` 切换为 `Option<HeapObj>`；
     - **`ForwardTransition` 原型转换表（`object/shape/shared_shape/forward_transition.rs`）**：将 `prototypes` 键从强引用 `JsPrototype`（`Option<JsObject>`）改为**弱原型键**（`WeakProtoKey`: `None` 或 `(addr: usize, weak: HeapWeakObj)`，并在查找/插入时惰性清理失效弱键，根除 J1-12 翻闸后的原型→Shape 强引用泄露隐患！）；
   - `ObjectTemplate`（`object/shape/shared_shape/template.rs`）：保留现有 `*_in` API，内部存储对齐 `HeapVal` / `Shape`。

## 测试与验收

- 在 `boa/core/engine/src/heap_bridge/tests.rs`（或 `traced_tests.rs`）新增单元测试：
  1. `TracedValue` 8 字节布局、标量往返、自引用 `ManagedCell` 图经 `boa_heap` GC 正常回收零泄漏；
  2. `TracedValue` 持有堆外 RC 叶子（模拟或真实 `Arc`/`JsString` 计数校验）在覆写、删除、以及所在 `ManagedCell` 被 GC finalizer 回收时精确递减引用计数，零泄漏、零 double-free；
  3. `HeapVal`/`HeapObj`/`HeapWeakObj`/`HeapBox`/`HeapWeakBox`/`HeapRefCell` 编译期布局等长断言与基础语义测试；
  4. `ForwardTransition` 弱原型键测试：原型对象被回收后，再次查/插原型转换表不泄漏并自动清理死条目。
- 静态与回归验收：
  - `boa/`：`cargo clippy -p boa_engine --all-targets -- -D warnings`（不含与含 `jit` 及全特性）、`cargo fmt --all --check`；
  - `boa/`（主控统一跑）：`cargo test -p boa_engine --features jit --lib heap_bridge`、`object::`、`vm::jit::tests`（必须验证 `object_layout().is_some()` 100% 绿灯！）、`builtins::array::`；
  - 根工作区：`cargo test -p verve --features jit --lib embed`；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，`heap_bridge` 与 `object/shape` 零新增 `unsafe`。

## 不做

- 不修改 `verve`、`crates/*`、`boa/core/heap`、`boa/core/runtime`、`boa/core/wintertc`（与 J1-5 / J2a-1 并行零冲突）；
- 不修改 `JsObject` / `NanBoxedValue` 底层存储（留待 J1-12 原子翻闸）；
- 不迁移 `environments/`、`vm/`、`builtins/`（除 `builtins/array/{fast,mod}.rs` 8 处 `DenseElement` 联动）和 `module/`（分别归 J1-7..J1-10）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：
- **`TracedValue` 8 字节原型（`boa/core/engine/src/heap_bridge/traced.rs`，`#![forbid(unsafe_code)]`）**：实现 `#[repr(transparent)] pub struct TracedValue(Cell<RawValue>)`（编译期断言 `size_of == 8`、`align_of == 8`），`OBJECT_TAG` 存裸 `CellPtr` 并实现 `boa_heap::Trace` 追踪（零 `RawGlobalSlot`，允许自引用环被 GC 回收）；标量纯位复制无 `Drop`；堆外 RC 叶子（`JsString`/`JsSymbol`/`JsBigInt`）在 `Clone`、`set()` 覆写、`replace()`、`clear()`、`Drop` 及所在 `ManagedCell` 被 GC finalizer 销毁时精确维护引用计数（零泄漏、零 double-free），并在文档中明确 J1-12 切入 `nan_boxed` 的单点桥接契约。
- **零跨堆环过渡抽象家族（`boa/core/engine/src/heap_bridge/slots.rs`，`#![forbid(unsafe_code)]`）**：实现并从 `heap_bridge/mod.rs` 公开重导出 6 个 `#[repr(transparent)]` 过渡槽类型（`HeapVal` 无 `Deref`、`HeapObj<T>`、`HeapWeakObj<T>`、`HeapBox<T>`、`HeapWeakBox<T>`、`HeapRefCell<T>`），全部附编译期尺寸/对齐等长断言，并在 `object/datatypes.rs` 实现 `JsData`。
- **`boa/core/engine/src/object/` 与 `shape/**` 迁移**：
  - `object/mod.rs` / `object/operations.rs`：`ObjectStorage` 切换为 `Vec<HeapVal>`；保留 `pub enum PrivateElement` 公开 API 不变，新增模块私有 `StoredPrivateElement`（持有 `HeapVal`/`HeapObj`）作为 `Object<T>::private_elements` 的堆内存储；
  - `object/property_map.rs`：`IndexedProperties::{DenseElement(ThinVec<HeapVal>), SparseElement(Box<FxHashMap<u32, HeapVal>>)}` 严格保持 `#[repr(u64)]` 变体顺序 0/1/2/3/4 与 16 字节布局不变，外部公开 API 返回 `JsValue` / `PropertyDescriptor` 100% 兼容；
  - `object/shape/**`：`SharedShape` / `WeakSharedShape` / `UniqueShape` / `WeakUniqueShape` / `ForwardTransition` 全部迁至 `HeapBox` / `HeapWeakBox` / `HeapRefCell` / `Option<HeapObj>`（`Shape` 保持 16 字节不变；`PropertyTable` 现状为无 `boa_gc` 的 `Rc<RefCell<PropertyTableInner>>` 保持不动；`ObjectTemplate::create*` 参数保持 `Vec<JsValue>` 并在内部转为 `Vec<HeapVal>`）；
  - `object/shape/shared_shape/forward_transition.rs`：新增弱原型键 `WeakProtoKey`（`Null` 或 `Object { addr, weak: HeapWeakObj }`），索引键为不可变 `usize` 地址防 ABA 碰撞，并在 GC epoch 变化、地址碰撞及 256 周期时惰性清理已回收原型与死 Shape 条目，根除原型→Shape 强引用泄露；
  - 同步适配 `builtins/array/{fast,mod}.rs`、`vm/jit/layout.rs`（`vec_words`/`thin_vec_words`/`check`/`check_elements` 全量对齐 `HeapVal`），以及经批准的 14 个 `boa/core/engine/src/{builtins,vm}/` 中 `.storage` 最小读写适配点。
- **单元测试（`boa/core/engine/src/heap_bridge/traced_tests.rs`）**：新增 6 个测试覆盖全部 4 组验收项（`TracedValue` 8B 标量与自引用环回收、堆外 RC 叶子往返/覆写/`clear`/GC finalizer 零泄漏零 double-free、6 种过渡包装等长断言与语义、`ForwardTransition` 弱原型键回收与自动清理、以及 `ObjectStorage`/`IndexedProperties`/`PrivateElement` 端到端 JS 执行）。
- **指标与实测验收**：非测试代码净增 `+1,295` 行（`+1,525 / -230`，≤ 1,500 行上限）；新增非测试最大函数 35 行、测试最大函数 79 行（均 ≤ 80 行）；新增 `unsafe` 为 `0`，非测试新增 `.unwrap()` 为 `0`。实跑 `boa_engine --features jit` `heap_bridge` **14/14**、`object::` **54/54**、`builtins::array::` **60/60**、`vm::jit::` **82/84**（`object_layout().is_some()` 100% 绿灯；另 2 项 `tests_typed_elements` 为 `main` 基线提交 `dde980e91` 改 `ArrayBuffer.data: Option<BufferData>` 遗留，与本包无关）；三轮 `clippy -D warnings`、`cargo fmt --all --check` 与 `scripts/style-check.sh` 均通过。
