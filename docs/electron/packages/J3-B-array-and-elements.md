# J3-B 40B `ArrayObjectCell` 内联 `length` 与堆内变长 `ElementsCell`

**依赖**：J3-A2（`ad41b8187`，已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1,200 行，预计 +650 ~ +900 行）  **修改**：`boa/core/engine/src/{object/{elements.rs,cell.rs,guard.rs,property_map.rs,operations.rs,jsobject.rs,mod.rs,shape/{v2.rs,root_shape.rs,shared_shape/template.rs}},context/{mod.rs,intrinsics.rs},builtins/{array/{mod.rs,fast.rs,array_iterator.rs},function/{mod.rs,arguments.rs},object/for_in_iterator.rs},heap_bridge/{slots.rs,traced_tests.rs},vm/{opcode/{get/property.rs,set/property.rs,push/array.rs,call/mod.rs,environment/mod.rs,new/mod.rs},jit/helpers.rs}}`、`boa/cli/src/debug/object.rs`

## 目标

将数组和索引属性彻底迁入 JIT v2 扁平堆内模型（对照 `docs/jit-v2/02-objects.md`），彻底消灭堆外 `IndexedProperties`（5 变体枚举 + `new Array(n)` / `[1,,3]` 退化 `HashMap`）以及全引擎 11 处数组 `storage[0]` 硬编码：
1. 新增严格 **40B** `ArrayObjectCell`（`#[repr(C)] { header: ObjectHeader, length: Cell<u32>, array_flags: Cell<u32> }`，`inobject_capacity = 0`），直接对齐 `boa_jit_abi::ARRAY_LENGTH_OFFSET = 32` 与 `ARRAY_FLAGS_OFFSET = 36`；`Array.prototype` 与所有 JS 数组均分配为 `ArrayObjectCell`；
2. 新增堆内变长 `ElementsCell`（`#[repr(C)]`：`+0 CellHeader`, `+8 capacity: u32`, `+12 flags: Cell<u32>`, `+16.. [TracedValue; capacity]`，对齐 `boa_jit_abi::ELEMENTS_*`）与 `SparseElementsCell`（服务 `ElementsKind::Dictionary`）；
3. 实现 6 种密集态（`Packed/Holey × {Int32, Number, Any}`）共享 8B `RawValue`（含 `RawValue::HOLE` 空洞哨兵）的单调格升级（只切换 `ShapeCell.elements_kind`，**零元素拷贝**）、COW 标志位与稀疏退化规则（`idx >= len + 1024` 或大容量密度 `< 1/2` 或非默认描述符）；
4. 补齐 `ARRAY_EXOTIC_INTERNAL_METHODS` 全部 7 个方法（`__get_own_property__`/`__define_own_property__`/`__get__`/`__try_get__`/`__set__`/`__delete__`/`__own_property_keys__`）拦截内联 `"length"` 与索引属性，删除 `IndexedProperties` 与全引擎 11 处数组 `storage[0]` 硬编码，保持宿主源码 100% 零修改。

## 核心改动清单

### 1. 堆内变长 `ElementsCell` 与 `ElementsKind` 迁移引擎（`object/elements.rs`）
- **`boa/core/engine/src/object/elements.rs`**（新增）：
  - `ElementsHeader { header: CellHeader, capacity: u32, flags: Cell<u32> }`（编译期 `offset_of!` 对齐 `ELEMENTS_CAPACITY_OFFSET`/`ELEMENTS_FLAGS_OFFSET`/`ELEMENTS_DATA_OFFSET`）与 `ELEMENTS_CELL_KIND`（`SizeRule::Dynamic`，`trace` 扫描 `[TracedValue; capacity]` 跳过 `HOLE`，`finalize` 清理外部 RC 叶子且不 drop `HOLE`）；
  - `Elements` 句柄：`empty_in(heap)`（`PermSpace` `capacity = 0` 单例，按 `Context` 缓存；无 `&Context` 构造允许 `ObjectHeader.elements = RawValue::NULL` 与 `empty_elements` 语义等价）、`alloc_in(cap, heap)`（全填 `TracedValue::hole()`）、`from_slice_in`、`grow_in`（`TempRoot` 护旧 cell）、`ensure_writable_in`（遇 `ELEMENTS_COW` 标志先克隆再改）、`get_raw`/`set_raw`（维护 RC 叶子释放与 `mark_dirty_cell`）、`truncate(new_len)`（清空尾部 RC 叶子并写 `HOLE`）；
  - `SparseElements` / `SparseElementsCell`（`ManagedCell<HeapRefCell<FxHashMap<u32, SparseEntry>>>`，`SparseEntry::Value(TracedValue) | Descriptor(StoredPropertyDescriptor)`）承载 `ElementsKind::Dictionary`；
  - `join_elements_kind(cur, val, creates_hole)`：严格守卫 `-0.0`（`Float64` 不能进 `Int32`，升 `Number`）、`Packed → Holey`、`Int32 → Number → Any` 单调泛化；`should_transition_to_dictionary(len, idx, cap, non_hole)` 稀疏退化判定；
  - 完整单元测试：覆盖 6 密集态零拷贝升级、`-0.0`、`new Array(1_000_000)` 零预分配、`[1,,3]` 保持 `HoleyInt32`、COW 写入克隆、稀疏大索引退化、frozen/sealed 数组、moving+generational+`verify_on_gc` 压力测试！

### 2. 40B `ArrayObjectCell` 与 `RootShape.array`（`object/cell.rs`, `object/shape/*`, `object/jsobject.rs`）
- **`object/cell.rs`**：
  - 新增 `#[repr(C)] ArrayObjectCell { header: ObjectHeader, length: Cell<u32>, array_flags: Cell<u32> }`（40B，编译期断言 `size_of == 40`、`offset_of!(length) == 32`、`offset_of!(array_flags) == 36`）与 `ARRAY_OBJECT_CELL_KIND`（`SizeRule::Fixed(40)`，`trace` `header`，`finalize: None`）；
  - 定义 `ARRAY_LENGTH_WRITABLE` 标志（`array_flags` bit 0，默认置 1；过渡借用计数继续复用 `ObjectHeader.flags` 高 16 位）；
  - 删除过渡态 `ElementsBox` / `ElementsBoxCell`，`ObjectHeader.elements` 直接指向 `ElementsCell` / `SparseElementsCell` / `RawValue::NULL`；
  - `JsObject` 按 `TypeId::of::<Array>()` 路由至 `ArrayObjectCell`；`is_array()` 与 `is::<Array>()` 检查 `InstanceType::Array`（保留 `downcast_ref::<Array>()` 静态 ZST 兼容，若有调用）；
- **`object/shape/{v2.rs,root_shape.rs,shared_shape/template.rs}`**：
  - `RootShape` 新增 `array: HeapShape`（`ARRAY_OBJECT_CELL_KIND`, `InstanceType::Array`, `ElementsKind::Empty`, `inobject_start = 5`, `inobject_capacity = 0`）；
  - `ObjectTemplates::array` 基于 `root_shape.array`，**不再定义 `"length"` 具名槽**；提供直通数组构造辅助；
  - `ShapeCell::transition_elements_kind_in` 接入所有密集态零拷贝切换与字典切换。

### 3. `ARRAY_EXOTIC_INTERNAL_METHODS` 全拦截与彻底消灭 11 处 `storage[0]` & `IndexedProperties`
- **`builtins/array/{mod.rs,fast.rs,array_iterator.rs}` & `context/intrinsics.rs`**：
  - `Array.prototype`（`intrinsics.rs` & `Array::init`）直接分配为 `ArrayObjectCell`（内联 `length = 0`，删除 `.property(LENGTH, ...)`）；
  - `ARRAY_EXOTIC_INTERNAL_METHODS` 完整实现 7 个方法拦截内联 `"length"` 与密集索引（特别注意 `const sub = Object.create([1,2]); sub.length = 99` 的 `receiver != obj` 语义不能修改父数组内联 `length`！）；
  - `array_set_length`：更新内联 `length` 与 `ARRAY_LENGTH_WRITABLE`，密集态 O(Δ) 截断并清尾部 RC 叶子，字典态按降序删键并在不可配置元素处回滚 `length = failed_idx + 1`；
  - `fast.rs` / `push_dense` / `fill_dense` / `shift` / `concat_dense` / `slice_dense` / `advance_dense` 全部切到 `ArrayObjectCell::length()` + `ElementsCell`（保留 `UnmappedArguments` 读取具名 `length` 槽 + `ElementsCell` 的 `plain_dense_array_like` 分支！）；
- **删除 `IndexedProperties` 与消灭全部 11 处数组 `storage[0]` 硬编码**：
  - `object/property_map.rs` & `object/guard.rs`：删除 `IndexedProperties` 5 变体枚举（保留 `StoredPropertyDescriptor`），将 `PropertiesView`/`PropertiesViewMut` 索引接口统一桥接到 `Elements`/`SparseElements`；适配 `boa/cli/src/debug/object.rs:38`（输出 `ElementsKind` 名称）；
  - 消灭全部 11 处数组 `storage[0]`（`builtins/array/{mod.rs,fast.rs,array_iterator.rs}`、`object/operations.rs:689`、`vm/opcode/get/property.rs:22`、`vm/opcode/push/array.rs:58,62`、`vm/jit/helpers.rs:314,529`；**显式排除** `UnmappedArguments.length` / `RegExp.lastIndex` / `prototype.constructor`）；
  - `vm/opcode/push/array.rs:91-105`（`PushElisionToArray`）：升级为 `Holey*` 写 `RawValue::HOLE` 并 `length += 1`，彻底告别稀疏 `HashMap` 退化；
  - 适配 `vm/opcode/{get/property.rs,set/property.rs,call/mod.rs,environment/mod.rs,new/mod.rs}`、`builtins/function/{mod.rs,arguments.rs}`、`builtins/object/for_in_iterator.rs`、`vm/jit/helpers.rs`、`heap_bridge/traced_tests.rs`。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine -p boa_wintertc --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`（注意 `boa_wintertc` 分开跑 `--lib`）；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_engine --features jit --lib` 默认与 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full-every:64` 全绿（0 `MissingWriteBarrier` 0 `DanglingReference`）；
  - `verve`、`verve-dom`、`verve-electron`（含 `tests/jit.rs`）、`verve-napi` 全绿；
  - `scripts/test262-diff.sh` 在 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full-every:64` 下覆盖 `test/built-ins/Array`、`test/language/expressions/array`、`test/built-ins/TypedArray`、`test/built-ins/String`、`test/language/arguments-object` 全部 0 差异 0 panic。

## 状态

已完成（非测试净增 `+662` 行含 J3-B 核心，并顺带彻底修复 `IteratorRecord`/`IteratorResult`/`IteratorHelper`/`Array.fromAsync` 栈上移动 GC 根安全与 `boa_tester` `register_print_fn` 跨堆问题；宿主业务源码 0 修改；`style: ok`、`boa_engine --features jit --lib` 1,389/1,389 默认及 1,383/1,383 真·炼狱 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 全绿、`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231 + `tests/jit.rs` 3/3、`verve-napi` 2/2；`test262-diff.sh` 5 套 **6,066 项**（`Array` 3,082、`expressions/array` 52、`TypedArray` 1,446、`String` 1,223、`arguments-object` 263）在 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 下 0 差异 0 失败 0 panic）。
