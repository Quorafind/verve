# J2a-1 `boa_heap` Sticky 分代 Minor GC、写屏障与修改缓冲区

**依赖**：J1-1、J1-2、J1-3（均已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/heap/src/**`

## 目标

在独立于引擎的 `boa_heap` crate 中实现 `docs/jit-v2/01-heap.md` 设计的 **J2a Sticky-Mark 分代回收**（不移动）、写屏障与修改缓冲区（remembered set）、自适应 young/old 触发预算及堆校验器写屏障不变量检查，使短命对象回收仅需扫描根与修改缓冲区而不遍历老年代，为 J1-12 翻闸后 Splay / Obsidian 启动停顿大幅缩短打下直接底座。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（“J2a：sticky 分代，不移动”与“触发策略”两节）
- `docs/jit-v2/rust-rules.md`（§3 `unsafe` 仅限 `boa_heap::raw`、§5 内部可变性、§7 无全局状态）
- `boa/core/heap/src/{lib,gc,immix,large,perm,member,weak_map,stats,verify}.rs`

## 接口契约

1. **Sticky 分代定义（兼容全部既有公开 API，零破坏 `boa_engine`）**：
   - 新分配的 `ImmixSpace` / `LargeSpace` 单元初始 `marked == false`（即 **young**）；
   - 经任意 GC（minor 或 full）存活下来的单元保持 `marked == true`（即 **old**，“标记位粘住”！`ImmixSpace::sweep` 与 `LargeSpace::sweep` 结束后不再清除幸存者的 mark 位！）；
   - `PermSpace` 单元视为永生 old。
   - **关键细节**：`ImmixSpace::mark_bitmap` 保持幸存者置位后，在 `ImmixSpace::alloc_with` 为新分配对象分配空间时，只置 `alloc_bitmap` 与 `line_marks`，**绝不置 `mark_bitmap`**，因此新对象天然是 `is_allocated && !is_marked`（young），老对象天然是 `is_allocated && is_marked`（old）！
2. **写屏障与修改缓冲区（Remembered Set）**：
   - 保持 `Heap::write_barrier(&self, owner: CellPtr, value: RawValue)` 签名完全不变（`&self` 内部可变性，零破坏 `Member::set` / `HeapValue::set` / `boa_engine` 调用！）；
   - 写屏障逻辑：
     - 若 `value` 不是对象指针（或指向 `PermSpace` 或目标已 `is_marked` 即 old），快路径直接返回；
     - 若 `owner` 已是 old（在 `ImmixSpace` 中 `is_marked(off)`、或在 `LargeSpace` 中 `is_marked`、或在 `PermSpace` 中）且尚未 `logged`：置 `owner` 的 `logged` 标志（`ImmixSpace` 用 `BlockSideTable::logged_bitmap`、`LargeSpace`/`PermSpace` 用对应 `logged` 标记），并将 `owner` 压入 `Heap` 的修改缓冲区 `remembered: RefCell<Vec<CellPtr>>`！
     - 为支持 `HeapWeakMap` / 含弱槽与 ephemeron 的容器在 old 代时指向 young 对象，在 `Heap` 维护弱容器跟踪或记录 `remembered` + `weak_owners: Vec<CellPtr>`（每次完整/增量追踪过程中凡调用了 `visit_weak_slot` / `visit_ephemeron_slots` / `visit_ephemeron_value` / `visit_ephemeron` 的单元自动登记进 `weak_owners`；minor GC 扫 `weak_owners` 保证 old 弱容器指向 dead young 时弱槽 100% 精确清零、ephemeron 100% 精确传导！）；
     - 同样确保 `HeapWeakMap::insert` 在写入新 `(key, value)` 时调用 `heap.write_barrier(owner, ...)`（或由 `weak_owners` 自动覆盖！提供安全封装避免漏记）。
3. **Minor GC 与 Full GC**：
   - 新增枚举 `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum GcKind { Minor, Full }`；
   - **`Heap::collect_minor(&mut self, roots: &[CellPtr])`** 与 **`Heap::collect_minor_auto(&mut self)`**：
     1. 保持已有 old 对象的 `mark_bitmap`、`line_marks` 与 `LargeCell::marked` 不动；清空当前 `bump`/`overflow_bump` 与 `recyclable_blocks`（准备清扫后重新收集可复用块）；
     2. 根集合 = `roots` + `ScopeArena` + `GlobalTable` + `GlobalSlab` + `remembered` 中所有 old `owner`（对 old `owner` 直接 trace 其出边，仅将指向 **young（`!marked`）** 的目标压入标记栈标活，遇到已标记的 old 目标立刻剪枝不向下遍历！）；
     3. 同时追踪 `weak_owners` 中的 ephemeron 边（若 key 已标活即 old 或新标活 young，则标活其 young value，跑至不动点）；
     4. 仅清除指向**死 young 对象**（`!marked`）的弱槽与 `finalization_regs`；
     5. 仅对**未标记的 young 对象**执行 finalizer 并从 `ImmixSpace` / `LargeSpace` 清扫回收（保留所有 `marked` 的 old 对象与其行标记，同时清理全空行/块并重算 `recyclable_blocks`）；
     6. 清空 `remembered` 缓冲区及全部 `logged` 位；新标活的 young 对象因 `mark_bitmap` 保持置位自动晋升为 old！
   - **`Heap::collect_full(&mut self, roots: &[CellPtr])`**（`Heap::collect` 保持全堆回收语义并委托 `collect_full`）：
     - 先清除所有 `mark_bitmap`、`line_marks`、`logged_bitmap`、`remembered` 与 `weak_owners`，全堆重新标记、重建 `weak_owners`、清弱槽、执行死对象 finalizer、清扫，并**保留**存活对象的 `mark_bitmap`（sticky！）供后续 minor GC 识别为 old！
   - **自适应触发策略与统计**：
     - `Heap::collect_recommended(&mut self, roots: &[CellPtr]) -> GcKind`：当 old 存活字节达到 full 阈值走 `Full`，否则走 `Minor`；
     - `Heap::should_collect_minor(&self) -> bool`、`Heap::should_collect_full(&self) -> bool`（`should_collect()` 兼容返回 `should_collect_minor() || should_collect_full()`）；
     - `Heap::is_young(&self, cell: CellPtr) -> bool`、`Heap::is_old(&self, cell: CellPtr) -> bool`、`Heap::remembered_len(&self) -> usize`（便于调试、测试与验证）；
     - `HeapStats` 新增 `minor_collections: u64`、`full_collections: u64`、`young_allocated_bytes: usize`、`old_live_bytes: usize`（`collections == minor_collections + full_collections`）；
     - 保持 `HeapConfig` 现有公开字段不变（绝不破坏外部构造 `HeapConfig { .. }`，如有新增阈值字段提供 `young_budget_bytes` 默认方法或新增 `with_young_budget` builder 保持向后兼容）。
4. **堆校验器写屏障不变量检查（`verify.rs`）**：
   - 在 `VerifyError` 新增 `MissingWriteBarrier { owner: CellPtr, target: CellPtr }`；
   - `verify_heap` 检查所有 old 对象（`is_old(owner)`）的强引用出边：若指向一个 `is_young(target)` 对象，则 `owner` **必须**已被 `logged`（位于 `remembered` 修改缓冲区中），否则报 `MissingWriteBarrier`！

## 测试与验收

- 新增 `boa/core/heap/src/generational_tests.rs` 全面单元测试：
  1. **Sticky 晋升与剪枝验证**：老年代存活对象图（带 trace 计数器！）在 `collect_minor` 期间**不被重新遍历**（trace 计数增量为 0），仅短命 young 垃圾被回收并精确调用 `Drop`；
  2. **写屏障 & Old→Young 保活**：通过 `Member::set` / `HeapValue::set` 将 young 对象写入 old 对象后，验证 `is_logged == true`、`remembered_len >= 1`，随后 `collect_minor` 精确保活该 young 及其子图并晋升为 old、清空 `remembered`、`verify` 零错误；
  3. **漏屏障捕获测试**：构造绕过 `write_barrier` 的 old→young 边，验证 `heap.verify()` 精确返回 `Err([VerifyError::MissingWriteBarrier { .. }])`；
  4. **Old 弱容器 + Young 目标**：old `WeakMember` / old `HeapWeakMap` / `FinalizationToken` 指向 young 对象时，young 死去在 `collect_minor` 后弱槽自动清 `None`、cleanup token 准确入队；young 存活经 ephemeron 链保活 young value；
  5. **LargeSpace & PermSpace 跨代边界**：old `LargeSpace` / `PermSpace` 对象指向 young `ImmixSpace` 对象经写屏障保活，未根 young `LargeSpace` 对象在 `collect_minor` 中被精确释放；
  6. **3,000 步随机图 Oracle 对拍（混合 minor + full + weak + ephemeron + finalizer）**：每步随机分配、改边（走写屏障）、改根、每 20 步跑 `collect_minor`、每 100 步跑 `collect_full`，每次 GC 前后跑 `verify` 零错误，存活集与参考图可达集 100% 精确一致！
- `boa/` 内：`cargo test -p boa_heap`（含原有 22 单元 + 4/4 `trybuild` UI + 新增分代测试）、`cargo clippy -p boa_heap --all-targets -- -D warnings`、`cargo fmt --all --check` 全通过；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，`unsafe` 仍严格仅限 `boa/core/heap/src/raw/`。

## 不做

- 不做对象移动与转发（归 `J2b`）；
- 不修改 `boa_engine` / `vm/jit`（旧 baseline 内联写屏障归 `J2a-2`）。

## 状态

已实现，待主控执行 `cargo test -p boa_heap` 验收。

- 非测试净增 +562 行（`gc.rs` +296、`immix.rs` +121、`large.rs` +51、`verify.rs` +38、`stats.rs` +35、`perm.rs` +18、`lib.rs` +2、`weak_map.rs` +1），新增单测 `generational_tests.rs`（7 组测试，含 3,000 步混合 minor+full+weak+ephemeron+finalizer 随机图 Oracle）。
- 所有修改文件单函数 ≤ 79 行（非测试最大 49 行），`unsafe` 严格限于 `boa/core/heap/src/raw/`，向后兼容全部既有公开 API。
- 实测验收（已提交至 `jit-v2/main`）：`cargo test -p boa_heap` **29/29 单元（含 3,000 步分代随机图 Oracle 对拍）+ 4/4 `trybuild` UI 测试全通过**；`cargo clippy -p boa_heap --all-targets -- -D warnings`、`cargo fmt --all --check` 与 `scripts/style-check.sh` 均零警告通过。
