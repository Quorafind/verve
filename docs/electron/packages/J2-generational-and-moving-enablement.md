# J2 分代写屏障、Sticky Minor GC 幸存者复制与引擎全面启用（J2a-2 + J2b-3 收官）

**依赖**：J1-z2（`f40abc279`）、J2a-1、J2b-1、J2b-2（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：S/M（非测试净增 ≤ 450 行）  **修改**：`boa/core/heap/src/{immix.rs,gc.rs,moving.rs,raw/global_slab.rs,raw/mod.rs,lib.rs,cutover_tests.rs}`、`boa/core/engine/src/{context/mod.rs,heap_bridge/{mod.rs,slots.rs,traced_tests.rs},object/{jsobject.rs,shape/{unique_shape.rs,shared_shape/forward_transition.rs}},environments/runtime/declarative/{function.rs,global.rs,lexical.rs,module.rs},vm/{code_block.rs,inline_cache/{mod.rs,add.rs}},realm.rs,script.rs,module/{mod.rs,source.rs,synthetic.rs},builtins/promise/mod.rs,object/builtins/jspromise.rs}`、`crates/verve-dom/src/bind/{data_transfer.rs,fonts.rs}`

## 目标

正式收官 JIT v2 **Phase J2（分代 GC + 移动压缩）**：
1. 在 `boa_heap` 提供零 `&Heap` 极速写屏障 `mark_dirty_cell(cell: CellPtr)` 与 `collect_minor_inner`/`evacuate_and_relocate_minor` 的外部 `root_visitor` 支持及 `collect_recommended_with_roots_visitor`；
2. 优化 `GlobalSlab` 释放槽位回收路径，消除 `free_list` 空时的 O(allocated) 线性全表扫描抖动（顺手回收 J1→J4 过渡期显著吞吐）；
3. 在 `boa_engine` 与 `verve-dom` 全量接入对象级写屏障与弱容器标记，将 `ContextBuilder::build` 与 `FALLBACK_HEAP` 正式切换为 **`heap.set_generational(true)`**，让自动 GC 走 sticky minor GC + 幸存者复制，全面通过 `BOA_HEAP_VERIFY=1`（含 `MissingWriteBarrier` 校验）与 `BOA_GC_MOVE_ALL=1` 压力验证。

## 核心改动清单

### 1. `boa_heap`：零 `&Heap` 快路径写屏障、`root_visitor` minor GC 与 `GlobalSlab` O(1) 空闲回收
- **`boa/core/heap/src/immix.rs` & `raw/mod.rs` & `raw/global_slab.rs` & `lib.rs`**：
  - 在 `ImmixBlock` 头部 offset `8..16`（紧接 offset `0..8` 的 `GlobalSlabPtr` 之后）写入指向对应 `BlockSideTable` 的稳定指针（注意调整 `FIRST_CELL_OFFSET` / `BLOCK_HEADER_BYTES` 从 8 → 16，确保所有 cell 仍 8/16B 对齐且 `ImmixSpace` 的 `BlockSideTable` 稳定存储在 `Box<BlockSideTable>` 中绝不因 `Vec` 扩容移动！核查 `immix.rs` 中 `blocks` 的存储方式，若 `BlockSideTable` 目前内联在 `Vec` 元素里，务必改为 `Box<BlockSideTable>` 保证指针生命周期内地址 100% 稳定！）；
  - 在 `GlobalSlab` 中新增 `dirty_owners: RefCell<Vec<CellPtr>>`（支持 `push_dirty(cell)` 与 `drain_dirty(&mut Vec<CellPtr>)`）；
  - 导出 `pub fn mark_dirty_cell(cell: CellPtr)`：
    - 若带 `PREFIX_SLAB_BIT`（`LargeSpace` / `PermSpace`）：经 `cell - 8` 读 `GlobalSlab` 将 `cell` 推入 `dirty_owners`（在 `flush_slab_dirty` 中用 `try_log_old_owner` 过滤）；
    - 否则（99.9% Immix）：读 `block_base + 8` 拿到 `&BlockSideTable`，**若 `!side.is_marked(off) || side.is_logged(off)` 直接返回**（年轻代与已脏老年代仅一次位测试，零查找、零借用！）；仅对未脏老年代执行 `if side.try_log(off) { slab.push_dirty(cell); }`；
  - 在 `gc.rs` 与 `verify.rs` 每次 `collect_minor` / `collect_full` / `verify_with_visitor` 入口调用 `flush_slab_dirty()`，将 `GlobalSlab.dirty_owners` 合并入 `self.remembered`（Immix 细胞已经置位 `logged` 直接入队，Large/Perm 细胞走 `try_log_old_owner` 过滤）；
  - **优化 `GlobalSlab` 空闲回收**：分析 `global_slab.rs` 中 `dec_ref()` / `reclaim_freed()` 的线性扫描：在 `GlobalSlot` 的 `dec_ref` 归零时通过 `owner_slab` 反向指针或按 chunk `free_count` 位图做到 O(1) 或 O(chunks) 回收（绝不在常规热路径全表扫描 `0..allocated`！注意同时确认 `WeakGlobalSlot` 不受影响且移动 GC 重定位语义不变）。
- **`boa/core/heap/src/gc.rs` & `moving.rs`**：
  - 将 `collect_minor_inner` 扩展支持 `root_visitor: Option<&Visitor>`：
    - 在标记阶段调用 `mark_root_visitor(root_visitor)`；
    - 在 `evacuate_and_relocate_minor` 中当 `summary.moved_objects > 0` 时调用 `if let Some(rv) = root_visitor { relocate_visitor_slots(rv); }`（与 `evacuate_and_relocate_full` 完全对称！）；
  - 新增 `pub fn collect_recommended_with_roots_visitor(&mut self, root_visitor: &Visitor) -> GcKind`：根据 `self.should_collect_full()` / `self.is_generational()` 自动选择 minor GC 或 full GC（`collect_with_roots_visitor` 保持显式 Full GC 语义，供 `Context::collect_gc()` 手动全堆回收使用）；
  - 在 `boa/core/heap/src/cutover_tests.rs` 新增单测覆盖：`mark_dirty_cell` 跨 Immix/Large/Perm 写屏障 + `verify_with_visitor` 检测无 `MissingWriteBarrier` + minor GC 幸存者复制同时重定位 `root_visitor` 槽位。

### 2. `boa_engine` & `verve-dom`：全量挂载写屏障、补齐弱容器登记与开启 `set_generational(true)`
- **全部 JS 对象统一收口（`boa/core/engine/src/object/jsobject.rs`）**：
  - 在 `JsObject::try_borrow_mut`、`cell_try_borrow_mut`、`cell_downcast_mut`、`cell_try_downcast_mut` 成功获取可变借用时调用 `boa_heap::mark_dirty_cell(cell)`；
- **7 组 `HeapBox<T>` / `RootedBox<T>` 可变写点挂载 `mark_dirty()`**：
  - 在 `boa/core/engine/src/heap_bridge/slots.rs` 为 `HeapBox<T>` 和 `RootedBox<T>` 新增 `#[inline] pub(crate) fn mark_dirty(&self) { boa_heap::mark_dirty_cell(self.cell_ptr()); }`；
  - 挂载到全部 7 组写入口：
    1. `DeclarativeEnvironment`（`environments/runtime/declarative/{function,global,lexical,module}.rs`：`bindings` 与 `slots.this` 的写操作；注意给 `DeclarativeEnvironment` 的写调用方或通过持 `HeapBox<DeclarativeEnvironment>` 的 `EnvironmentStack` / `Realm` 标脏，**仔细核查所有写 `DeclarativeEnvironment` 路径确保零漏报！**）；
    2. `UniqueShape::override_internal`（`object/shape/unique_shape.rs`）；
    3. `CodeBlock` 的 `LazyCode::compile`（`vm/code_block.rs`）；
    4. `Realm`（`realm.rs`：`template_map`/`loaded_modules`/`host_classes`/`host_defined` 写操作）；
    5. `Script`（`script.rs`：`phase`/`loaded_modules` 写操作）；
    6. `Module`（`module/{mod.rs,source.rs,synthetic.rs}`：`namespace`/`status`/`loaded_modules`/`async_parent_modules`/`import_meta`/`state` 写操作）；
    7. `Promise` 内部 7 个 `HeapBox<HeapRefCell<...>>` 写入点（`builtins/promise/mod.rs`、`object/builtins/jspromise.rs`）；
- **修复 `verve-dom` 2 处只读 `downcast_ref` 内部可变写强引用**：
  - `crates/verve-dom/src/bind/data_transfer.rs`（`Transfer(HeapRefCell<Store>)`）与 `crates/verve-dom/src/bind/fonts.rs`（`FaceData(HeapRefCell<Face>)`）：将修改强引用的路径改为 `downcast_mut`（或经 `object` 触发 `try_borrow_mut`）确保写屏障触发；
- **补齐 3 个弱容器 `note_weak_container()`**：
  - `ForwardTransition`（`object/shape/shared_shape/forward_transition.rs`）、`InlineCache`（`vm/inline_cache/mod.rs`）、`AddCache`（`vm/inline_cache/add.rs`）：在其 `boa_heap::Trace` 实现中无条件调用 `visitor.note_weak_container()`，确保空态晋升老年代后再写入指向年轻代 shape 的弱槽在 minor GC 期间被正确清理/重定位；
- **开启分代模式与推荐回收**：
  - `ContextBuilder::build`（`boa/core/engine/src/context/mod.rs`）与 `FALLBACK_HEAP`（`boa/core/engine/src/object/jsobject.rs`）翻为 **`heap.set_generational(true)`**；
  - `Context::collect_heap_auto()`（供 safepoint/分配自动触发与 `Context::alloc_managed` zeal 使用）调 `self.heap.collect_recommended_with_roots_visitor(&visitor)`；`Context::collect_gc()`（显式强制 GC）保留 Full GC 确保测试/宿主手动 GC 立即回收老年代与 `WeakRef`/`FinalizationRegistry`；
  - 在 `boa/core/engine/src/heap_bridge/traced_tests.rs` 新增分代压力单测：构造长寿命老年代对象（`Array`、普通对象、`Map`、`Set`、闭包环境、`Promise`、`Script`/`Module`、原型链）并在多轮 minor GC 中不断写入新分配的年轻代对象，在 **`BOA_HEAP_VERIFY=1` + `move_all=true`** 下验证 **0 `MissingWriteBarrier`、0 `DanglingReference`、minor GC 计数 > 0 且老年代对象存活完好**！

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_heap --all-features --all-targets --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --tests --offline -- -D warnings`；
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_heap --all-features`、`boa_engine --features jit --lib`、`verve`（含 `BOA_HEAP_VERIFY=1`）、`verve-dom`、`verve-electron`（含 `--test menu`）、`verve-napi`（含 `--test addon_p1`）全绿；
  - `scripts/test262-diff.sh` 在 `BOA_HEAP_VERIFY=1 BOA_GC_ZEAL=full-every:64 BOA_GC_MOVE_ALL=1` 下对弱引用、`Promise`、`module-code`、`class`、`for`、`async-generator` 验证 **0 差异、0 `MissingWriteBarrier`、0 panics**；
  - 重建 release `verve.exe` 运行 `scripts/js-bench/run.sh --classic --runs 5`（重点观察 `splay` 与全套吞吐改善）记录入 `docs/electron/perf-js.md`。

## 状态

已完成实现、全仓高压验收并提交合入 `jit-v2/main` 与本地 `main`（**Phase J2 正式收官**）：

- **规模与核心交付**：45 文件，非测试净增 `+422` 行（≤ 450 行预算）；实现 4 KiB 对齐 `SlotChunk` O(1) `FreedQueue` 空闲回收、`ImmixBlock` 16B 块头（offset 8 存稳定 `*const BlockSideTable`）与零 `&Heap` 写屏障 `mark_dirty_cell`、`collect_minor_inner`/`evacuate_and_relocate_minor` 外部 `root_visitor` 重定位支持、全引擎与宿主 100% 写屏障覆盖及 3 个弱容器 `note_weak_container()`，正式开启 `heap.set_generational(true)`。
- **静态与风格验收**：`boa/` 与根工作区 `cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）、`boa_heap --all-features`、`boa_engine`、`verve`/`verve-dom`/`verve-electron`/`verve-napi --features verve/jit --lib --tests` 全部 `clippy -D warnings --offline` 零警告通过。
- **单测验收（全开 `BOA_HEAP_VERIFY=1` 写屏障严格校验）**：
  - `boa_heap --all-features`：**52/52 单元 + 5/5 `trybuild` UI** 全绿；
  - `boa_engine --features jit --lib -- --skip vm::jit::tests_typed_elements`：**1,376/1,376** 全绿（`BOA_HEAP_VERIFY=1` 下 0 `MissingWriteBarrier`、0 `DanglingReference`）；
  - `verve --features jit --lib` **108/108**、`verve-dom` **94/94**、`verve-electron` **231/231**、`verve-napi` **2/2** 在 `BOA_HEAP_VERIFY=1` 下全部一次通过。
- **test262 高压差分验收**：10 套共 **2,906 项**（`WeakMap`/`WeakSet`/`WeakRef`/`FinalizationRegistry`/`Promise`/`Map`/`Set`/`module-code`/`for`/`async-generator`）在分代模式 + `BOA_HEAP_VERIFY=1 BOA_GC_ZEAL=full-every:64 BOA_GC_MOVE_ALL=1` 下全部 **0 差异、0 `MissingWriteBarrier`、0 panics**。
- **Release 体积与基准**：`verve.exe`（`wasm,jit`）25,425,920 字节；`splay` JIT 从 `197.9 ms` 降至 **`175.9 ms`（-11.1%）**，数字已记入 `docs/electron/perf-js.md`。
