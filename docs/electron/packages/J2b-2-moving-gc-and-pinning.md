# J2b-2 `boa_heap` 对象移动、转发指针、重定位与 `PinGuard`

**依赖**：J2a-1（已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/heap/src/**`

## 目标

在独立于引擎的 `boa_heap` crate 中实现 `docs/jit-v2/01-heap.md` 设计的 **J2b 移动与压缩整理垃圾回收**：支持头字低位转发指针、`PinGuard` 对象固定（固定期间绝不搬迁）、可重定位槽位追踪（`RawValueSlotRef`）、full GC 碎片整理与 minor GC 幸存者紧凑搬迁、全部根与堆内边（`Scope` / `Global` / `RawGlobalSlot` / `Member` / `HeapValue` / `WeakSlot` / ephemeron / `finalization_regs`）原地重定位，以及 `move_all`（对应 `BOA_GC_MOVE_ALL`）全移动压力测试模式，并保持对既有 `boa_engine` 与全部 29 个单元测试 + 4 个 UI 测试 100% 向后兼容。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（“单元头：转发指针”与“J2b：移动”两节）
- `docs/jit-v2/rust-rules.md`（§3 `unsafe` 严格限定在 `boa/core/heap/src/raw/`、每块带 `// SAFETY:`）
- `boa/core/heap/src/{lib,gc,immix,large,perm,member,handle,scope,global,weak_map,verify,raw/mod.rs,raw/global_slab.rs,raw/scope_arena.rs}`

## 接口契约

1. **可重定位槽句柄与转发指针原语（`boa/core/heap/src/raw/mod.rs`，唯一允许 `unsafe` 的目录）**：
   - **`RawValueSlotRef`**：与 `WeakSlotRef` / `EphemeronValueSlotRef` 同构的 `Copy` 句柄，封装 `NonNull<Cell<RawValue>>`；提供 `raw_value_slot_ref(&Cell<RawValue>) -> RawValueSlotRef`、`get(&self) -> RawValue`、`set(&self, val: RawValue)`；
   - **头字转发指针（`CellHeader` 低位 1 标志）**：
     - 正常 `CellHeader` 存 8 字节对齐的 `&'static CellShape` 指针（最低位为 `0`）；
     - 对象搬迁至 `new_ptr: CellPtr` 后，在原地址头字写入 `(new_ptr.addr() | 1)` 作为转发指针；
     - 在 `raw/mod.rs` 提供受控方法：`install_forwarding(old: CellPtr, new: CellPtr)`、`read_forwarding(cell: CellPtr) -> Option<CellPtr>`、`relocate_cell_bytes(old: CellPtr, dst: &mut RawRegion, dst_off: usize, size: usize) -> CellPtr`（按 `size` 逐字节 `copy_nonoverlapping` 复制到新块、验证目标头字对齐、立即在旧位置安装转发指针；**注意**：`ManagedCell<T>` 移动时是按位搬迁，Rust 中移动前提与安全契约在 `// SAFETY:` 明确注明，不调用 `Drop`，旧位置仅留转发指针不再运行 finalizer！）；
   - **`WeakSlotRef::update(&self, new_ptr: CellPtr)`** 与 **`EphemeronValueSlotRef::update_object(&self, new_ptr: CellPtr)`**：用于在对象搬迁后原地更新弱槽与 ephemeron 值槽！
2. **可重定位 `Visitor` 与 `Member` / `HeapValue` 升级（零破坏既有 API）**：
   - `Visitor` 新增 `visit_raw_value_slot(&mut self, slot: RawValueSlotRef)`（保留既有 `visit_cell` 与 `visit_raw_value` 给只读校验与旧低级非移动测试兼容！）；
   - `HeapValue::trace(&self, visitor: &mut Visitor)`（连带 `Member<T>::trace`）改为调用 `visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0))`！
   - **自动防误搬迁保护（兼容旧低级测试）**：若某对象通过不可原地更新的只读 `extra_roots: &[CellPtr]` 或仅经旧 `visit_cell(CellPtr)` 被引用，本次 GC 自动将该对象（或其所在块）视为不可搬迁（隐式临时 pin），确保既有 `tests.rs` 29/29 测试 100% 绿灯无任何悬挂指针！
3. **对象固定（`PinGuard`）与块级固定位图**：
   - 利用 `ImmixSpace` 已预留的 `BlockSideTable::pinned_bitmap`（改造为内部可变 `[Cell<u64>; BITMAP_WORDS]` 或引用计数 `pin_counts: HashMap<usize, u32>` 支持同一对象多次重叠固定！）：
   - `Heap::pin<'a, T: HeapCell>(&self, local: Local<'_, T>) -> PinGuard<'_>`（以及 `Heap::pin_cell(&self, cell: CellPtr) -> PinGuard<'_>`、`Heap::is_pinned(&self, cell: CellPtr) -> bool`）；
   - `PinGuard` 析构时精确递减该对象的固定计数，归零时清除 `pinned_bitmap` 位；固定期间该对象地址在任意 minor / full / `move_all` GC 中**绝对保持不变**！
4. **移动收集算法（Full GC 碎片整理 + Minor GC 幸存者复制 + `move_all` 模式）**：
   - `Heap::set_move_all(&mut self, enabled: bool)` 与 `Heap::move_all(&self) -> bool`（对应 `BOA_GC_MOVE_ALL`）；
   - **候选块挑选**：
     - **Full GC 碎片整理**：`move_all == true` 时把所有含活对象的 `ImmixSpace` 块均列为疏散候选块（每块内未 pin 且未仅被只读根引用的单元全部搬到新分配的目标块！）；正常模式下按碎片率（例如已占用行数占总行数低且空洞分散，或可配置碎片阈值）挑选候选块进行压缩整理；`LargeSpace` 与 `PermSpace` 绝不移动；
     - **Minor GC 幸存者复制（疏散年轻代）**：`move_all == true` 或启用年轻代疏散时，将幸存且未 pin 的 young `ImmixSpace` 单元紧凑复制到老年代目标块，原 young 块/行立即整体回收复用，新复制过去的单元标为 `old`（sticky）！
   - **重定位阶段（保证所有引用 100% 同步指向新地址）**：
     - 标记/疏散阶段为每个进入疏散候选块的未 pin 活对象分配新位置、复制字节、记录搬迁表并写入转发指针（若目标对象已有转发指针则直接返回新地址，避免重复复制！）；
     - 同步更新全部可重定位引用：
       1. `ScopeArena` 所有活跃 `Local` / `LocalValue` 槽；
       2. `GlobalTable` 所有活跃 `Global` / `GlobalValue` 槽；
       3. `GlobalSlab` 所有活跃 `RawGlobalSlot` 槽；
       4. 所有已追踪对象内的 `RawValueSlotRef`（`Member` / `HeapValue`）；
       5. 所有存活弱槽 `WeakSlotRef` 与 ephemeron `WeakSlotRef` / `EphemeronValueSlotRef`；
       6. `finalization_regs`、`weak_owners` 与目标块的 `finalizers` 偏移列表（从原块移除已搬迁对象的 finalizer 偏移，写入新块对应的新偏移，确保最终只析构一次且在新地址析构！）。
     - 在 `HeapStats` 新增 `moved_objects: u64` 与 `moved_bytes: usize` 统计！
5. **与 `verify_heap` 联动**：
   - 搬迁结束后 `verify_heap` 检查没有任何活单元保留转发头字（低位必为 0）、没有任何活槽指向旧疏散块、全部 `finalizers` 与 `line_marks` 100% 一致！

## 测试与验收

- 新增 `boa/core/heap/src/moving_tests.rs` 全面单元测试：
  1. **`move_all` 全移动 + 全句柄重定位**：在 `set_move_all(true)` + `set_verify_on_gc(true)` 下，验证 `Local`、`LocalValue`、`Global`、`GlobalValue`、`RawGlobalSlot`、`Member` 环形链表、`HeapValue`、`WeakMember`、`HeapWeakMap`（ephemeron 链）与 `FinalizationToken` 在连续多次 full GC 与 minor GC 后**对象地址确实发生搬迁（`moved_objects > 0`）**，所有句柄解引用内容 100% 正确，Drop 仅触发一次且无泄漏；
  2. **`PinGuard` 固定与重入测试**：验证 `pin` / 嵌套重复 `pin` 期间对象地址在 `move_all` full/minor GC 后严格不变，释放全部 `PinGuard` 后下次 `move_all` GC 可正常搬迁；
  3. **Full GC 碎片整理块压缩**：分配交错长/短命对象制造高碎片块，释放一半后触发 full GC，验证活对象被压缩至更少块且空块归还块池/OS，`moved_objects > 0` 且 `verify` 零错误；
  4. **Minor GC 幸存者紧凑搬迁**：验证存活的 young 对象在 minor GC 中被搬迁并晋升为 old，old→young 经写屏障保活的边也被准确重定位到新地址；
  5. **3,000 步全移动随机图 Oracle 对拍**：`set_move_all(true)` 下混合 minor GC + full GC + `PinGuard` + `Local`/`Global`/`RawGlobalSlot` + `WeakMember` + `HeapWeakMap` + finalizer，每次 GC 前后 `verify` 零错误，存活图结构、节点 payload 与可达性 100% 匹配参考 Oracle！
- `boa/` 内：`cargo test -p boa_heap`（原有 29 单元 + 4 UI + 新增全部移动单测）、`cargo clippy -p boa_heap --all-targets -- -D warnings`、`cargo fmt --all --check` 全通过；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，`unsafe` 仍严格仅限 `boa/core/heap/src/raw/`。

## 不做

- 不修改 `boa_engine`（`BOA_GC_MOVE_ALL` 同步到 `Context::heap` 与 J2b-1 对象身份哈希留待引擎接入包）；
- 不改变 `LargeSpace` / `PermSpace` 不移动的策略。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：
- **修改范围**：仅限 `.worktrees/jit-v2/boa/core/heap/src/{raw/mod.rs,immix.rs,stats.rs,member.rs,scope.rs,moving.rs,gc.rs,verify.rs,lib.rs,moving_tests.rs,generational_tests.rs}` 与本文档状态节；
- **规模指标**：非测试净增 **1,001 行**（≤ 1,500），最大非测试函数 **56 行**（≤ 80），最大测试函数 **73 行**（≤ 80），`unsafe` 严格限定在 `boa/core/heap/src/raw/` 且每块带 `// SAFETY:`；
- **实测验收**：`cargo test -p boa_heap` **35/35 单元（含 3,000 步分代随机图 Oracle 与 3,000 步全移动随机图 Oracle）+ 4/4 `trybuild` UI 测试全通过**（注：同步为 J2a-1 旧 `GenOracle` 节点补充 `PinGuard` 匹配其缓存裸 `CellPtr` 的非移动测试前提）；`cargo clippy -p boa_heap --all-targets -- -D warnings` 与 `cargo fmt --all --check` 零警告通过。
