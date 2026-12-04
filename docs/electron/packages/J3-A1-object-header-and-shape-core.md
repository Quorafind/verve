# J3-A1 32B 扁平 `ObjectHeader`、`HEAP_SHAPE_BIT` 与 1-word 堆单元 `ShapeCell` / `SlotArrayCell` 底座

**依赖**：J2（`0d5fe144c`，已合入 `jit-v2/main` 与本地 `main`）  **规模**：M（非测试净增 ≤ 900 行）  **修改**：`boa/core/heap/src/{raw/mod.rs,gc.rs,moving.rs,verify.rs,lib.rs,cutover_tests.rs}`、`boa/core/jit_abi/src/lib.rs`、`boa/core/engine/src/object/{mod.rs,header.rs,slots.rs,shape/v2.rs,shape/mod.rs}`

## 目标

以**零破坏、独立可验证**的方式落位 JIT v2 对象模型底座（对照 `docs/jit-v2/02-objects.md`），为紧接着的 `J3-A2`（引擎对象全面切入 32B `ObjectHeader` + 对象内槽位）与 `J3-B`（堆内 `ElementsCell` + `ArrayObjectCell`）打牢铜墙铁壁的底层协议：
1. 在 `boa_heap` 利用 `CellHeader` 空闲的 `bit 2`（`HEAP_SHAPE_BIT = 0x4`）支持**堆单元 `Shape` 直接作对象头 `+0` 字**，并在 mark / minor GC / moving GC / verify 全链路自动追踪、原地重定位与写屏障校验；
2. 在 `boa_jit_abi` 导出全部 J3 对象布局常量与编译期布局断言（32B `ObjectHeader`、`SlotArrayCell`、`ShapeCell`、`ArrayObjectCell`、`ElementsCell`、`ElementsKind`、`InstanceType`、`ObjectFlags`、`ShapeFlags`）；
3. 在 `boa_engine/src/object/` 落位新模块 `header.rs`、`slots.rs`（`SlotArrayCell` + `PermSpace` 空单例 + 动态扩容）与 `shape/v2.rs`（1-word 堆单元 `ShapeCell`、前缀共享 `DescriptorArray`、线性/哈希查找、`Transitions`、`SlotLocation`），通过覆盖 moving GC + 分代写屏障 + `BOA_HEAP_VERIFY=1` 的完整单元测试验证！

## 核心改动清单

### 1. `boa_heap`：`HEAP_SHAPE_BIT = 0x4`、堆形态对象分配与全链路 GC 支持
- **`boa/core/heap/src/raw/mod.rs` & `lib.rs`**：
  - 定义 `pub const HEAP_SHAPE_BIT: usize = 0x4;` 与 `HEADER_FLAGS_MASK: usize = FORWARDING_BIT | PREFIX_SLAB_BIT | HEAP_SHAPE_BIT;`（即 `0x7`，与 `CELL_ALIGN = 8` 对齐）；
  - 约定堆形态单元（`ShapeCell`）协议：`#[repr(C)]`，`+0` 为静态 `CellHeader(&SHAPE_CELL_KIND)`，`+8` 为 `pub instance_kind: &'static CellKind`（描述持有该 Shape 的 JS 对象的 `size`/`trace`/`finalize`/`type_id`）；
  - `CellRef::kind(self)`：若 `(header_word & HEAP_SHAPE_BIT) != 0`，取 `shape_addr = header_word & !HEADER_FLAGS_MASK` → 跟随一次可能的 forwarding 指针（moving GC 期间 shape 可能已先被撤离！）→ 读取 `*(shape_addr + 8)` 得到 `&'static CellKind`；
  - 新增 `CellRef::heap_shape(self) -> Option<CellPtr>` 与 `raw::relocate_heap_shape_header(cell: CellPtr)`（保留 `PREFIX_SLAB_BIT | HEAP_SHAPE_BIT` 低位标志，仅更新高位 `shape_addr`）；
  - 新增 `Heap::alloc_heap_shaped_raw(&mut self, shape: CellPtr, total_bytes: usize, init: impl FnOnce(*mut u8)) -> CellPtr`（按 `SizeRule::Dynamic` 语义在 Immix / Large 分配 `total_bytes`，自动将 `+0` 字初始化为 `shape.addr() | HEAP_SHAPE_BIT [| PREFIX_SLAB_BIT]`，然后调用 `init` 填充 `+8..total_bytes`）；
  - 新增 `pub fn set_heap_shape(owner: CellPtr, new_shape: CellPtr)`（保留低位标志更新 `+0` 字，并自动调用 `mark_dirty_cell(owner)` 触发分代写屏障！）；
  - 新增 `Heap::alloc_dynamic_raw(&mut self, kind: &'static CellKind, total_bytes: usize, init: impl FnOnce(*mut u8)) -> CellPtr`（供 `SlotArrayCell` / `ElementsCell` 等变长堆单元直接在 Immix / Large 分配，同时支持 `alloc_perm_dynamic_raw` 在 `PermSpace` 分配空单例！）。
- **`boa/core/heap/src/gc.rs` & `moving.rs` & `verify.rs`**：
  - **mark 阶段**（full GC 与 minor GC）：扫描任意细胞 `cell` 时，若 `let Some(shape) = cell.heap_shape()`，立即将 `shape` 作为隐式强边压入 mark worklist；
  - **moving GC 重定位阶段**：重定位活细胞字段时，若细胞带 `HEAP_SHAPE_BIT` 且其 `shape` 已转发，原地更新 `+0` 字中的 `shape` 地址（保留低 3 位标志）！注意：撤离 `evacuate_immix_cells` 阶段复制对象字节前读取 `cell_size` 时，若 `shape` 已被本轮先撤离，`CellRef::kind` 通过跟一次 forwarding 指针安全读出 `instance_kind` 而不出错！
  - **verify 阶段**：校验 `HEAP_SHAPE_BIT` 指向有效且存活的 `Shape` 细胞（且非转发态），在分代模式下若 `owner` 为老年代且 `shape` 为年轻代则校验 `owner` 必须已 logged（否则报 `VerifyError::MissingWriteBarrier`）！
- **`boa/core/heap/src/cutover_tests.rs`**：
  - 新增完整单元测试：
    1. 分配带 `HEAP_SHAPE_BIT` 的 64B 模拟 JS 对象（32B 头 + 4 个内槽位 `RawValue`），验证 `size`、字段读写、升级 `set_heap_shape`（老年代对象切换至年轻代新 Shape 触发写屏障）；
    2. 在 `set_generational(true)` + `set_move_all(true)` + `verify_on_gc(true)` 下执行多轮 minor GC 与 full GC，验证对象与 `ShapeCell` 同时被撤离移动、`+0` 字 `shape` 指针与 4 个内槽位均正确重定位且 `verify()` 0 错误；
    3. 验证 `alloc_dynamic_raw` 与 `alloc_perm_dynamic_raw` 分配变长槽位数组并在 `move_all=true` 下正确移动与回收。

### 2. `boa_jit_abi`：导出 J3 全部 ABI 常量与标志类型
- **`boa/core/jit_abi/src/lib.rs`**：
  - 定义 `#[repr(u8)] pub enum InstanceType`（`Ordinary`, `Array`, `Function`, `BoundFunction`, `TypedArray`, `ArrayBuffer`, `DataView`, `StringObject`, `RegExp`, `Date`, `Map`, `Set`, `Promise`, `Generator`, `Proxy`, `Host`, `Boxed`）；
  - 定义 `#[repr(u8)] pub enum ElementsKind`（`Empty`, `PackedInt32`, `HoleyInt32`, `PackedNumber`, `HoleyNumber`, `PackedAny`, `HoleyAny`, `Dictionary`, `TypedInt8..TypedBigUint64`）；
  - 定义 `ObjectFlags` (`u32`)、`ShapeFlags` (`u32`)；
  - 定义并导出布局偏移常量：`OBJECT_HEADER_SIZE = 32`、`OBJECT_SHAPE_OFFSET = 0`、`OBJECT_SLOTS_OFFSET = 8`、`OBJECT_ELEMENTS_OFFSET = 16`、`OBJECT_HASH_OFFSET = 24`、`OBJECT_FLAGS_OFFSET = 28`、`INOBJECT_SLOTS_OFFSET = 32`、`SLOT_ARRAY_CAPACITY_OFFSET = 8`、`SLOT_ARRAY_USED_OFFSET = 12`、`SLOT_ARRAY_DATA_OFFSET = 16`、`ARRAY_LENGTH_OFFSET = 32`、`ARRAY_FLAGS_OFFSET = 36`、`ELEMENTS_CAPACITY_OFFSET = 8`、`ELEMENTS_FLAGS_OFFSET = 12`、`ELEMENTS_DATA_OFFSET = 16`、`SHAPE_INSTANCE_KIND_OFFSET = 8`。

### 3. `boa_engine/src/object/`：独立新底座模块（零破坏旧对象）
- **`boa/core/engine/src/object/header.rs`**（32B `ObjectHeader`）：
  - `#[repr(C)] pub(crate) struct ObjectHeader { pub shape: Cell<usize>, pub slots: Cell<RawValue>, pub elements: Cell<RawValue>, pub hash: Cell<u32>, pub flags: Cell<u32> }`，带 `const { assert!(size_of::<ObjectHeader>() == boa_jit_abi::OBJECT_HEADER_SIZE); }` 与全部 `offset_of!` 编译期断言！
  - 提供零开销访问：`shape_ptr()`, `set_shape(owner, new_shape)`, `slots_raw()`, `set_slots(owner, new_slots)`, `elements_raw()`, `set_elements(owner, new_elements)`, `identity_hash()`, `flags()`, `is_extensible()`。
- **`boa/core/engine/src/object/slots.rs`**（堆内变长 `SlotArrayCell`）：
  - `#[repr(C)]` 堆内变长单元（`+0` `CellHeader`、`+8` `capacity: u32`、`+12` `used: Cell<u32>`、`+16..` `[TracedValue; capacity]`）；
  - `SlotArray::empty_in(heap)`（在 `PermSpace` 分配 `capacity = 0` 单例，按 `Context` 缓存）、`SlotArray::alloc_in(capacity, heap)`、`get(idx)`、`set(owner_cell, idx, val)`（自动写屏障 + 正确管理 `TracedValue` RC 叶子释放）、`grow_in(old, min_cap, heap)`（4 → 8 → 16 → 2×），带 `finalize` 精确释放外部 RC 叶子；
- **`boa/core/engine/src/object/shape/v2.rs`**（1-word 堆单元 `ShapeCell` + 前缀共享 `DescriptorArray`）：
  - `#[repr(C)] pub(crate) struct ShapeCell`：`+0` `CellHeader`、`+8` `instance_kind: &'static CellKind`（匹配 `boa_heap` `HEAP_SHAPE_BIT` 协议！）、`instance_type`、`elements_kind`、`flags`、`inobject_start`、`inobject_capacity`、`instance_words`、`property_count`、`prototype: Cell<RawValue>`、`parent: Cell<RawValue>`、`descriptors: Cell<RawValue>`、`transitions: Cell<RawValue>`、`id: u32`、`construction_counter: Cell<u8>`；
  - `SlotLocation`（`InObject(u16)` / `OutOfObject(u32)`）、`DescriptorEntry`、`DescriptorArrayCell`（前缀共享，≤ 8 线性扫、> 8 懒哈希查找）、`ShapeCell::root_in` / `transition_add_property_in` / `transition_change_attributes_in` / `transition_elements_kind_in` / `lookup(key)`；
  - 完整单测验证：64B `OrdinaryObject`（32B 头 + 4 内槽）连续添加 8 个属性（前 4 进内槽、后 4 进 `SlotArrayCell`）、Shape 树共享转换命中、在 `set_generational(true)` + `set_move_all(true)` + `verify_on_gc(true)` 下经多轮 minor + full GC 后全部属性读写正确且 `verify_heap()` 0 错误！

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_jit_abi -p boa_heap --all-features --all-targets --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`；
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_jit_abi`、`boa_heap --all-features`、`boa_engine --features jit --lib`、`verve --features jit --lib` 全部通过（含新增 `HEAP_SHAPE_BIT` + `ObjectHeader` + `ShapeCell` + `SlotArrayCell` moving/generational/verify 全量单测）。

## 状态

已完成（`style: ok`，`boa_jit_abi` 5/5、`boa_heap --all-features` 55/55 + 5/5 UI、`boa_engine object::` 57/57、`verve` 108/108 全绿）。
