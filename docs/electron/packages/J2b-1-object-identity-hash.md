# J2b-1 对象惰性身份哈希（`IdentityHash`）与移动安全哈希表

**依赖**：J2b-2（已合入 `jit-v2/main` 与本地 `main`）  **规模**：M（非测试净增 ≤ 1500 行）  **修改**：`boa/core/heap/src/{weak_map.rs,moving_tests.rs}`、`boa/core/engine/src/object/jsobject.rs`、`boa/core/engine/src/object/shape/shared_shape/forward_transition.rs`、`boa/core/engine/src/heap_bridge/{slots.rs,traced_tests.rs}`

## 目标

按照 `docs/jit-v2/01-heap.md` 与 `docs/jit-v2/02-objects.md` 的硬性前置要求（“**这一项必须在 J2b 移动启用之前完成**”），消除 `Map`、`Set`、`WeakMap`、`ForwardTransition` 与 `JsObject`/`JsValue`/`HeapObj` 对对象内存地址的哈希依赖：

1. **对象惰性 32 位身份哈希（`boa/core/engine/src/object/jsobject.rs`、`heap_bridge/slots.rs`）**：
   - 在 `VTableObject<T>` 中新增 `#[unsafe_ignore_trace] identity_hash: Cell<u32>`（放在 `vtable` 与 `object` 之间，确保 `?Sized` 的 `object` 仍在末尾，且 `VTABLE_OBJECT_OFFSETS` 通过 `offset_of!` 自动同步偏移，旧 baseline JIT `ObjectLayout::compute()` 100% 透明兼容！）；
   - 新增 `JsObject<T>::identity_hash(&self) -> u32`（无需借用 `GcRefCell<Object<T>>`，即使对象正处于 `borrow_mut()` 中也能零冲突调用！）：
     - 初始值为 `0`（零分配开销，从未被哈希的对象不付任何成本）；
     - 首次读取为 `0` 时，用线程局部状态（xorshift32，绝不返回 `0`，保证单线程无锁、遵循 `rust-rules.md` §7 无全局跨线程 `Mutex`）生成稳定非零 `u32` 并写入 `Cell<u32>`；
     - 同一对象的 `upcast` / `downcast` 视图共享同一个 `VTableObject` 分配，返回完全一致的 `identity_hash`；
   - 将 `impl<T: NativeObject> Hash for JsObject<T>` 从 `std::ptr::hash(self.as_ref(), state)` 彻底改为 `self.identity_hash().hash(state)`！（`JsValue` 的 `Hash` 对 `Object` 分支委托 `JsObject::hash`，因此 JS `Map`、`Set` 立即 100% 脱离内存地址哈希！）；
   - 在 `HeapObj<T>`（`heap_bridge/slots.rs`）新增 `pub fn identity_hash(&self) -> u32`，同步让 `impl Hash for HeapObj<T>` 走 `identity_hash()`。
2. **原型转换表 `ForwardTransition` 免疫对象移动（`boa/core/engine/src/object/shape/shared_shape/forward_transition.rs`）**：
   - 将 `prototypes` 表键从内存地址 `usize`（`obj.addr()`）改造为按稳定 `identity_hash: u32` 分桶（例如 `FxHashMap<u32, SmallVec<[ProtoBucketEntry; 1]>>` 或 `Vec`，其中每个条目存 `weak_proto: HeapWeakObj` 与 `shape: WeakSharedShape`，通过 `JsObject::equals` / `HeapObj::ptr_eq` 处理极罕见 32 位哈希碰撞）；
   - 保持 null 原型的独立槽位与按 GC epoch / 周期惰性清理死弱键行为，彻底根除对象移动后原型地址改变导致的原型转换缓存失配或重复建树！
3. **`boa_heap::HeapWeakMap` 移动安全 O(1) 身份哈希索引（`boa/core/heap/src/weak_map.rs`）**：
   - 保留现有 `insert` / `get` / `contains_key` / `remove` 100% 向后兼容；
   - 新增基于调用方提供的稳定非零身份哈希（`hash: u32`）的 O(1) 哈希索引 API：
     - `insert_hashed(&self, key: CellPtr, hash: u32, value: RawValue) -> Option<RawValue>`
     - `get_hashed(&self, key: CellPtr, hash: u32) -> Option<RawValue>`
     - `contains_key_hashed(&self, key: CellPtr, hash: u32) -> bool`
     - `remove_hashed(&self, key: CellPtr, hash: u32) -> Option<RawValue>`
   - **设计要点**：
     - 小表（如 `<= 16` 槽）保持零哈希索引分配的线性扫描快路径；超过阈值时自动建立以稳定 `u32` 哈希为键的桶表（`HashMap<u32, Vec<usize>>` 或开放寻址表，映射 `hash -> entries` 下标）；
     - 每个 `WeakMapEntry` 同时保存 `hash: u32`；在 J2b-2 移动 GC 把 `key` 搬迁到新 `CellPtr` 时，`WeakSlot` 被原地更新为新 `CellPtr`，而 `hash: u32` 与 `entries` 下标保持恒定不变，因此**对象搬迁后无需任何 rehash 即可 O(1) 精确命中**！
     - 当 `compact()` 或 `remove_hashed` 压缩 `entries` 时同步维护或惰性重建索引。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（“J2b：移动 — 身份哈希”）
- `docs/jit-v2/02-objects.md`（“对象头 — `hash: Cell<u32>`”）
- `boa/core/heap/src/weak_map.rs`、`boa/core/heap/src/moving_tests.rs`
- `boa/core/engine/src/object/jsobject.rs`、`boa/core/engine/src/object/shape/shared_shape/forward_transition.rs`、`boa/core/engine/src/heap_bridge/slots.rs`

## 测试与验收

- `boa_heap` 新增单元测试（`boa/core/heap/src/moving_tests.rs`）：
  1. `HeapWeakMap` 大表（200+ 条目，含刻意构造的 32 位哈希碰撞键！）使用 `insert_hashed` / `get_hashed` / `remove_hashed`，在 `set_move_all(true)` 下经历多次 full GC 与 minor GC 对象全面搬迁后，全部存活键以新 `CellPtr` + 原稳定 `u32` 哈希 100% O(1) 命中，死键自动清除，`compact()` 后表尺寸精确收缩且碰撞键仍正确命中！
- `boa_engine` 新增单元测试（`boa/core/engine/src/heap_bridge/traced_tests.rs`）：
  1. `JsObject::identity_hash()` 惰性分配（首次前为 0 / 首次后非零且稳定）、`upcast`/`downcast` 返回同哈希、`borrow_mut()` 期间安全调用不 panic、`Hash for JsObject` / `JsValue` / `HeapObj` 与地址无关；
  2. `Map` / `Set` 多对象插入查询与 `ForwardTransition` 稳定 `identity_hash` 分桶（含同原型复用、原型回收后惰性清理、以及 32 位哈希碰撞分桶共存不串扰测试）；
- 静态与回归验收：
  - `boa/`：`cargo test -p boa_heap`、`cargo test -p boa_engine --features jit --lib -- heap_bridge object:: vm::jit::tests`（确认 `VTableObject` 增加 `identity_hash` 后 `object_layout().is_some()` 100% 绿灯！）；
  - `cargo clippy -p boa_heap -p boa_engine --features boa_engine/jit --all-targets -- -D warnings`、`cargo fmt --all --check`；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，非测试零新增 `.unwrap()`。

## 不做

- 不修改 `J1-11c` 所属任何文件（`builtins/`、`vm/`、`bytecompiler/`、`code_cache.rs`、`module/`、`value/display/`、`job.rs`）；
- 不修改 `src/**`、`crates/**`、任何 `Cargo.toml`/`Cargo.lock`。

## 状态

已完成并实测验收（2026-12-04）：
- `boa/core/engine/src/object/jsobject.rs` & `boa/core/engine/src/heap_bridge/slots.rs`：`VTableObject<T>` 改为 `#[repr(C)]` 并新增 `#[unsafe_ignore_trace] identity_hash: Cell<u32>`，实现无锁线程局部 xorshift32 非零生成器与 `JsObject::identity_hash()` / `HeapObj::identity_hash()`；`Hash for JsObject<T>` 与 `Hash for HeapObj<T>` 已全面脱离内存地址改走稳定身份哈希。
- `boa/core/engine/src/object/shape/shared_shape/forward_transition.rs`：原型转换表已改造为按稳定 `identity_hash: u32` 分桶（`FxHashMap<u32, Vec<ProtoEntry>>`）加独立 `null_transition` 槽，完整支持 32 位哈希碰撞与 GC epoch / 256 周期死弱键及空桶清理。
- `boa/core/heap/src/weak_map.rs`：保留全部旧 API 向后兼容，新增 `insert_hashed` / `get_hashed` / `contains_key_hashed` / `remove_hashed` 移动安全 O(1) 哈希索引（小表 `<= 16` 保持零分配线性扫描，超阈值自动建立 `HashMap<u32, Vec<usize>>` 索引，搬迁后无需 rehash，支持空闲槽复用与 `compact()` 收缩/重建）。
- 规模与实测验收：非测试源码净增 `+401` 行（`+540 / -139`），测试净增 `+449` 行，零新增 `unsafe`、非测试零新增 `.unwrap()`；`cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）、`cargo clippy -p boa_heap -p boa_engine --features boa_engine/jit --all-targets -- -D warnings` 全部 0 警告通过；`cargo test -p boa_heap` **36/36 单元 + 4/4 `trybuild` UI 测试通过**；`cargo test -p boa_engine --features jit --lib` 目标子集 **164/164 通过**、`vm::jit::tests` **77/77 非 `tests_typed_elements` 通过**（`object_layout().is_some()` 绿灯）；`verve`（108/108）、`verve-dom`（94/94）、`verve-electron`（231/231）零回归。
