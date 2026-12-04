# J1-11e `boa_jit_abi` 与 `boa_heap` 原子翻闸核心原语补齐

**依赖**：J2a-1、J2b-1、J2b-2（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：S/M（非测试净增 ≤ 1500 行）  **修改**：`boa/core/jit_abi/src/**`、`boa/core/heap/src/**`

## 目标

在不触碰 `boa_engine` 及宿主代码（与并行中的 `J1-11d` 保持 **100% 零文件冲突**）的前提下，补齐 J1-12 原子翻闸所需的最后 5 项底层原语并做满单测覆盖：

1. **`boa_jit_abi`：放宽 `RawValue::from_symbol_addr` 对齐检查以兼容 well-known `Tagged` 符号**：
   - `boa_engine` 的 well-known `JsSymbol` 使用 `tag_ptr::Tagged`（低位非 0，不满足 8 字节对齐）；
   - 将 `boa/core/jit_abi/src/lib.rs` 的 `RawValue::from_symbol_addr(addr: usize)` 改为只要求 `addr != 0 && (addr as u64) <= POINTER_MASK`（不强制 8B 对齐，保持 `from_object_addr` / `from_string_addr` / `from_bigint_addr` 的 8B 对齐检查不变；若 `as_pointer_addr()` 对 Symbol 也应无损还原该 48 位值，一并核实并加单测验证低位为 `1`/`3`/`5`/`7` 的符号地址往返无损！）。
2. **`boa_heap`：`CellKind` 增加跨 CGU 稳定的 `TypeId` 与零 `&Heap` 类型检查**：
   - 在 `CellKind` 新增 `pub type_id: fn() -> core::any::TypeId`（提供辅助默认函数如 `pub fn untyped_cell_type_id() -> TypeId { TypeId::of::<()>() }` 或在 `ManagedShapeSpec` 中填 `TypeId::of::<T>`；同步更新 `boa_heap` 内部所有测试中的 `CellKind { ... }` 构造点）；
   - 新增 `CellPtr::is_managed<T: Trace + 'static>(self) -> bool`（检查 `(self.as_cell_ref().kind().type_id)() == TypeId::of::<T>()`，解决跨 crate/CGU 下 `const` 引用地址不唯一问题）。
3. **`boa_heap`：`ImmixBlock` / `LargeSpace` / `PermSpace` 挂载 `owner_slab` 实现 O(1) 零 TLS `raw_global_from_cell` 与受控 `CellPtr` 读取原语**：
   - 将 `Heap.global_slab` 改为 `Box<GlobalSlab>`，并在 `struct Heap` 中声明在 `immix` / `large` / `perm` **之后**（Rust 按字段声明顺序 drop，确保所有 cell/block 终结和释放完成后才销毁 `global_slab`，且 `Heap` 在栈/堆上 move 后 `GlobalSlab` 地址 100% 永恒不变！）；
   - 在 `boa/core/heap/src/raw/mod.rs` 定义 `PREFIX_SLAB_BIT: usize = 0x2`（利用 `CellHeader` 低 3 位空闲的 bit 1；`bit 0` 仍为 `FORWARDING_BIT`）：
     - `CellHeader::shape(self)` 屏蔽低两位 `!(FORWARDING_BIT | PREFIX_SLAB_BIT)`；
     - `CellHeader::with_prefix_slab(self)` / `has_prefix_slab(self)`；
   - **Immix 块（99.99% 分配）**：每个 32 KB 对齐的 `ImmixBlock` 在 `offset 0..CELL_ALIGN` 固定写入 `owner_slab: NonNull<GlobalSlab>`；所有 Immix 分配路径（常规 bump 分配、行复用 `find_free_lines`、J2b 搬迁 `evacuate`）当游标起始偏移为 `0` 时自动跳过前 `CELL_ALIGN`（8 字节）从 `offset 8` 开始分配，绝不覆写 offset 0！（同步检查 `BlockSideTable`、`verify.rs`、`moving.rs` 确保不把 offset 0 误认为 cell，且 `ImmixBlock` 重用时 offset 0 完好无损）；
   - **LargeSpace & PermSpace（0.01% 分配）**：在每个大对象/永久对象前置 8 字节写入 `owner_slab: NonNull<GlobalSlab>`，cell 起始于 `+CELL_ALIGN`，并对其 `CellHeader` 置 `PREFIX_SLAB_BIT`（`bit 1`）；
   - 暴露引擎翻闸所需最小受控原语（全部 `unsafe` 严格封装在 `boa_heap::raw` 唯一模块内，附精确 `// SAFETY:`）：
     - `pub fn raw_global_from_cell(cell: CellPtr) -> RawGlobalSlot`：读取 `cell` 的 header word，若 `PREFIX_SLAB_BIT` 置位读 `*(cell.addr() - CELL_ALIGN)`，否则读 `*(cell.addr() & BLOCK_MASK)` 拿到所属 `Heap` 的 `&GlobalSlab`，调用 `slab.alloc(cell.to_raw_value())` 返回新的 `RawGlobalSlot`；
     - `pub fn raw_global_equals(a: RawGlobalSlot, b: RawGlobalSlot) -> bool`：`a == b || a.get_raw() == b.get_raw()`；
     - `pub fn raw_global_cell_ptr(slot: RawGlobalSlot) -> Option<CellPtr>`；
     - `pub fn cell_ptr_from_raw_value(raw: RawValue) -> Option<CellPtr>`；
     - `pub unsafe fn managed_payload_ref<'a, T: Trace + 'static>(cell: CellPtr) -> &'a T`（要求 `cell` 存活、未转发且 `is_managed::<T>()`，供 `JsObject` / `HeapObj` / `HeapBox` 零 `&Heap` 访问内部 payload，并附详尽 `# Safety` 契约）；
     - `pub unsafe fn cell_header_payload_offset<T: Trace + 'static>() -> usize`（返回 `offset_of!(ManagedCell<T>, value)`，供 `vm/jit/layout.rs` 使用）。
4. **`boa_heap`：`HeapWeakMap` 外部 RC 叶子析构回调（消除 `JsString`/`JsSymbol`/`JsBigInt` 泄漏）**：
   - 在 `HeapWeakMap` 新增可选回调构造器 `HeapWeakMap::with_value_drop(on_drop: fn(RawValue))`（保留 `HeapWeakMap::new()` 100% 兼容，默认 `None`）；
   - 在 `boa/core/heap/src/gc.rs` 清理死键（`ephemeron_value_slots` 清除处）前先取旧 `RawValue` 再清为 `RawValue::HOLE` 并触发对应 `on_drop`（可在 `Visitor::visit_ephemeron_value_slot` 或 `EphemeronValueSlotRef` 附带 `Option<fn(RawValue)>`，保持零堆分配！）；
   - 为 `HeapWeakMap` 实现 `Drop`，遍历所有仍存活条目（`key.get().is_some()`）并对非 `HOLE` 的 `value.get()` 触发 `on_drop`；
   - 核实 `insert` / `insert_hashed` / `remove` / `remove_hashed` 返回被覆盖/移除的旧 `Option<RawValue>` 交由调用方负责释放（不重复调用 `on_drop`！）。
5. **`boa_heap`：单调 GC epoch 与自动触发阈值接口**：
   - 维护轻量级单调递增的线程局部（或原子）`GLOBAL_COLLECTION_EPOCH: Cell<u64>`（每次 `Heap` 完成 minor/full GC 时递增 1），并暴露 `pub fn collection_epoch() -> u64` 与 `pub fn collection_epoch_ptr() -> *const Cell<u64>`（供 `ForwardTransition` 与旧 baseline JIT `SiteCache` 替代 `boa_gc::raw::collections()`）；
   - 在 `Heap` 暴露 `pub fn should_collect(&self) -> bool`（结合已分配字节与 `HeapConfig` 阈值以及 `will_trigger_zeal()`，供 `Context` 在 safepoint/分配路径触发自动 GC）。

## 背景（先读）

- `boa/core/jit_abi/src/lib.rs`
- `boa/core/heap/src/{lib.rs,raw/mod.rs,raw/global_slab.rs,managed.rs,immix.rs,large.rs,perm.rs,gc.rs,moving.rs,verify.rs,weak_map.rs}`
- `docs/jit-v2/rust-rules.md`（严守 §3：`unsafe` 只许出现在 `boa/core/heap/src/raw/`，其余文件保持 `#![forbid(unsafe_code)]`）

## 测试与验收

- 新增单元测试覆盖全部 5 项原语：
  1. `boa_jit_abi`：`RawValue::from_symbol_addr` 对非 8B 对齐低位非零（`0x...1`, `0x...3`, `0x...7`）地址往返无损，而 `from_object_addr` 仍拒绝非对齐地址；
  2. `boa_heap`：**双 `Heap` 同线程并存 + `Heap` move 后**，`ImmixSpace`、`LargeSpace`、`PermSpace` 三类空间的 cell 调用 `raw_global_from_cell` 均精确归属各自 `Heap` 的 `GlobalSlab`（各自 `global_slab_live_count` 独立准确、无跨堆污染）；
  3. `boa_heap`：Immix 块填满、回收复用、以及 `set_move_all(true)` 多次搬迁后，`offset 0` 的 `owner_slab` 100% 完好、`Heap::verify` 零错误；
  4. `boa_heap`：`CellPtr::is_managed::<A>()` vs `is_managed::<B>()` 与 `managed_payload_ref` 精确校验；
  5. `boa_heap`：`HeapWeakMap::with_value_drop` 覆盖死键 GC 清理、`HeapWeakMap` 自身被 GC 回收触发 `Drop`、以及 `insert`/`remove` 不重复触发回调（用计数探针精确断言触发次数）；
  6. `boa_heap`：`collection_epoch()` / `collection_epoch_ptr()` 单调递增与 `should_collect()` 阈值测试。
- 静态与实测验收：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_jit_abi -p boa_heap -- --check`
  - `cargo clippy --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_jit_abi -p boa_heap --all-targets -- -D warnings`
  - `cargo test --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_jit_abi -p boa_heap`（含全部原有 36 单元 + 4 `trybuild` UI + 新增单测，主控运行）；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，`boa_heap` 除 `raw/` 外保持 `#![forbid(unsafe_code)]`，非测试零 `.unwrap()`。

## 不做

- **绝不修改** `boa/core/engine/**`、`src/**`、`crates/**`、任何 `Cargo.toml` / `Cargo.lock`（与 `J1-11d` 100% 零文件冲突）。

## 状态

已完成实现与静态检查（待主控运行 `cargo test` 实测验收）：

- **改动文件**（仅限 `.worktrees/jit-v2` 下 `boa/core/jit_abi/**`、`boa/core/heap/**` 及本任务书，与 `J1-11d` 零冲突）：
  - `boa/core/jit_abi/src/lib.rs`（`+39 / -2`，其中非测试 `+10 / -2`）
  - `boa/core/heap/src/raw/global_slab.rs`（`+59 / -7`）
  - `boa/core/heap/src/raw/mod.rs`（`+502 / -13`，其中非测试 `+282 / -13`，内嵌单测 `+220`）
  - `boa/core/heap/src/managed.rs`（`+10 / -2`）
  - `boa/core/heap/src/immix.rs`（`+51 / -25`）
  - `boa/core/heap/src/large.rs`（`+9 / -3`）
  - `boa/core/heap/src/perm.rs`（`+10 / -3`）
  - `boa/core/heap/src/moving.rs`（`+15 / -9`）
  - `boa/core/heap/src/verify.rs`（`+39 / -10`）
  - `boa/core/heap/src/weak_map.rs`（`+39 / -2`）
  - `boa/core/heap/src/gc.rs`（`+77 / -14`）
  - `boa/core/heap/src/lib.rs`（`+10 / -3`）
  - 既有测试同步更新：`tests.rs`（`+11 / -4`）、`generational_tests.rs`（`+7 / -1`）、`handle_tests.rs`（`+5 / -1`）、`moving_tests.rs`（`+3 / -1`）、`tests/ui/{gc_across_mut_heap,local_escape_scope}.rs`（各 `+1 / -1`，行号不变、`.stderr` 零改动）
  - 新增测试文件：`boa/core/heap/src/cutover_tests.rs`（`+523` 行）
- **规模统计**：已追踪文件 `git diff --numstat` 合计 `+888 / -102`（净增 `+786` 行），含新增 `cutover_tests.rs` 总计 `+1411 / -102`；**非测试源码净增 `+516` 行**（`+609 / -93`，远低于 ≤ 1500 行上限）；全量单函数 ≤ 80 行，`boa_heap` 除 `raw/` 外 100% 保持 `#![forbid(unsafe_code)]`，零 `unsafe impl Send/Sync`，非测试零 `.unwrap()`。
- **完成项**：
  1. `RawValue::from_symbol_addr` 放宽 8B 对齐限制（保留非 0 与 48 位校验），`from_object_addr`/`from_string_addr`/`from_bigint_addr` 保持 8B 对齐；
  2. `CellKind::type_id: fn() -> TypeId`、`untyped_cell_type_id()`、`CellPtr::is_managed::<T>()` 跨 CGU 稳定校验（`ManagedShapeSpec` 返回 `TypeId::of::<ManagedCell<T>>()`，避免与 `()` 或裸 `HeapCell` 碰撞）；
  3. `Heap.global_slab: Box<GlobalSlab>`（`!Unpin` 且声明在 `immix`/`large`/`perm` 之后），`PREFIX_SLAB_BIT = 0x2` 与 `CellHeader::{with_prefix_slab, has_prefix_slab, shape}`，Immix 块 `offset 0` 保护（覆盖常规 bump、`find_free_lines` 256B 行边界、overflow、搬迁 `EvacBump` 与 `Heap::verify` 校验），`LargeSpace`/`PermSpace` 前置 8B `owner_slab` + `PREFIX_SLAB_BIT`，导出 `raw_global_from_cell`、`raw_global_equals`、`raw_global_cell_ptr`、`cell_ptr_from_raw_value`、`managed_payload_ref`、`cell_payload_prefix_ref`（供 `JsObject<ErasedObjectData>` 等 `#[repr(C)]` 前缀读取）、`cell_header_payload_offset`（纯 `const fn`）；
  4. `HeapWeakMap::with_value_drop(fn(RawValue))`、`Visitor::visit_ephemeron_value_with_drop`（零堆分配）、GC 死键清理先清 `HOLE` 再回调与 `Drop` 析构存活条目，`insert`/`insert_hashed`/`remove`/`remove_hashed` 归还旧值不重复触发；
  5. `GLOBAL_COLLECTION_EPOCH`、`collection_epoch()`、`collection_epoch_ptr()` 与整合 `will_trigger_zeal()` 的 `Heap::should_collect()`。
- **静态与实测验收结果（全绿）**：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_jit_abi -p boa_heap -- --check`：通过（exit 0）
  - `cargo clippy --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_jit_abi -p boa_heap --all-targets -- -D warnings`：通过（exit 0，零错误零告警）
  - `cargo test --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_jit_abi -p boa_heap`：**`boa_jit_abi` 4/4 通过、`boa_heap` 46/46 单元 + 4/4 `trybuild` UI 测试全部通过**（已同步补强 `immix_offset_zero_survives_line_reuse_and_overflow` 精准命中 `overflow_bump` 路径）
