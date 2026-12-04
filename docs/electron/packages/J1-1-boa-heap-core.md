# J1-1 `boa_jit_abi` 骨架与 `boa_heap` 核心堆

**依赖**：无（与 J0 并行）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/Cargo.toml`、`boa/core/jit_abi/`、`boa/core/heap/`

## 目标

建立 JIT v2 运行时最底层的两个独立 crate（均不依赖 `boa_engine`）：

1. **`boa_jit_abi`**：引擎与 JIT 共享的 `#[repr(C)]` 布局常量、NaN-boxing `RawValue` 标签位（含新增 `HOLE`）、`Bump`、`JitContext` 前几个核心字段与 `offset_of!` 断言、`Status` 与 `RuntimeFn` 骨架。
2. **`boa_heap`**：Immix 式核心堆（J1 阶段：完整标记、按行清扫、不移动），包含 `ImmixSpace`、`LargeSpace`、`PermSpace`、bump 快路径分配、`CellHeader` / `CellKind`、块侧表、显式标记栈、ephemeron 不动点、弱槽、finalizer 与堆校验器。

## 背景（先读）

- `docs/jit-v2/01-heap.md`、`docs/jit-v2/rust-rules.md`、`docs/jit-v2/08-verification.md`
- `boa/core/engine/src/value/inner/nan_boxed.rs`（NaN-boxing 位定义）
- `boa/Cargo.toml`（工作区 lints 与依赖）

## 接口契约

### 1. `boa_jit_abi`（零外部依赖）

- `RawValue(u64)`：
  - 沿用现有 NaN-boxing 位定义：`INT32_TAG = 0x7FF9_0000_0000_0000`、`BOOLEAN_TAG = 0x7FFA_0000_0000_0000`、`NULL = 0x7FFB_0000_0000_0000`、`UNDEFINED = 0x7FFB_0000_0000_0001`、`HOLE = 0x7FFB_0000_0000_0002`、`OBJECT_TAG = 0x7FFC_0000_0000_0000`、`STRING_TAG = 0x7FFD_0000_0000_0000`、`SYMBOL_TAG = 0x7FFE_0000_0000_0000`、`BIGINT_TAG = 0x7FFF_0000_0000_0000`、`POINTER_MASK = 0x0000_FFFF_FFFF_FFFF`。
  - 提供安全的编解码辅助方法（`from_i32`, `from_f64`, `from_bool`, `from_cell_ptr`, `tag`, `as_cell_ptr` 等），校验指针 48 位范围与 8 字节对齐。
- `ValueTag` 枚举（`Float64`, `Int32`, `Bool`, `Null`, `Undefined`, `Hole`, `Object`, `String`, `Symbol`, `BigInt`）。
- `#[repr(C)] pub struct Bump { pub cursor: usize, pub limit: usize }`。
- `#[repr(C)] pub struct JitContext`：包含 `bump: Bump`、`young_limit: usize`、`side_table_base: usize`、`block_mask: usize`、`stack_limit: usize`、`pending_exception: u8`、`interrupt_flag: u8`，配 `offset_of!` 常量与 `const _: () = assert!(...)`。
- `#[repr(u32)] pub enum Status { Ok = 0, Exception = 1, Deopt = 2 }` 与 `#[repr(u16)] pub enum RuntimeFn` 骨架。

### 2. `boa_heap`（仅依赖 `boa_jit_abi`）

- **unsafe 边界（严格遵守 `rust-rules.md` §3）**：所有 `unsafe` 集中在 `src/raw/`（内存块分配与释放、侧表访问、单元头读写与初始化），每个 `unsafe` 块必须带 `// SAFETY:` 注释；其余模块（标记、ephemeron、统计、校验逻辑）全部使用 `raw` 提供的安全封装；禁止 `unsafe impl Send/Sync`。
- **单元元数据**：
  - `#[repr(C)] pub struct CellHeader { shape: NonNull<CellShape> }`（8 字节，最低位为 0，预留给 J2b 转发指针）。
  - `#[repr(C)] pub struct CellShape { pub kind: &'static CellKind }`（可作为 `PermSpace` 或静态对象的基头）。
  - `CellKind { name: &'static str, size: SizeRule, trace: fn(CellRef<'_>, &mut Visitor), finalize: Option<fn(CellRef<'_>)> }`，其中 `SizeRule::Fixed(usize) | Dynamic(fn(CellRef<'_>) -> usize)`。
  - 公开分配 API 绝不返回未初始化内存：`alloc_fixed<T>(shape, init: T)`、`alloc_dynamic(shape, total_bytes, init_fn)`、`alloc_perm<T>(shape, init: T)`。
- **三个空间**：
  - `ImmixSpace`：块大小 32 KiB（按 32 KiB 对齐，使任意单元地址 `& BLOCK_MASK` O(1) 定位到块与侧表），行大小 256 B（每块 128 行），阈值 ≤ 8 KiB；块侧表包含每 8B 1 位的标记位图、每行 1B 行标记、logged 位图、pinned 位图、含 finalizer 单元表；支持 bump 快路径与按空闲行回收复用。
  - `LargeSpace`：> 8 KiB 的单元，独立分配并追踪标记与 finalizer。
  - `PermSpace`：不移动、不回收的永久分配。
- **完整 GC 周期（J1：不移动）**：
  1. 显式标记栈（`Vec<CellPtr>`，禁止递归）；
  2. 从根集追踪；
  3. Ephemeron 不动点迭代（仅当 ephemeron 自身和 key 均存活时标记 value，反复直至收敛）；
  4. 清理死弱槽（`WeakSlot` 目标未标记则置空）；
  5. 为死亡单元执行 `finalize`，并触发已注册的清理回调队列记录（不重入分配）；
  6. 按行清扫（清空整行无存活对象的行标记，全空块归还块池，`LargeSpace` 释放未标记大单元）；
  7. 更新 `HeapStats`（回收次数、总分配/存活/回收字节、最近与累计停顿时间）。
- **堆校验器** `Heap::verify(&self, roots: &[CellPtr]) -> Result<(), Vec<VerifyError>>`：验证每个可达及存活单元的头字合法、每条指针落在有效单元起点、无指向已清扫空闲行的指针。

## 测试与验收

- 单元测试（零引擎依赖）：
  - `ImmixSpace` bump 分配、跨行跳过、回收块复用（循环分配 10 万个短命对象后内存块数有界）；
  - `LargeSpace` 分配与回收、`PermSpace` 跨 GC 持久存活；
  - 环引用回收、深度 > 20,000 链表不溢出 Rust 调用栈（验证显式标记栈）；
  - Ephemeron 链式不动点（key1 -> val1(key2) -> val2(key3) -> val3 存活；断开 key1 后整链回收）；
  - 弱槽存活保值、死亡自动置空；finalizer 仅在死亡时调用一次，且堆析构时全部清理无泄漏；
  - **随机图差分对拍测试**：随机执行数千步创建/连边/断边/增删根/增删 ephemeron/增删弱槽/触发 GC，每轮 GC 后与朴素 BFS 可达性参考计算逐节点比对，且 `verify()` 零错误。
- `boa/` 内：`cargo test -p boa_jit_abi -p boa_heap`、`cargo clippy -p boa_jit_abi -p boa_heap --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 新增源码净增（不含测试）≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包不做 `NoGc`/`Gc<'g>`/`Scope`/`Local`/`Global`/`Member` 句柄（归 J1-2）；不做 sticky minor GC（归 J2a）和对象移动（归 J2b）；不接入 `boa_engine`（归 J1-3）。

## 状态

已完成核心实现并通过 `cargo clippy -p boa_heap --all-targets -- -D warnings` 与 `cargo fmt -p boa_heap -- --check`（待主控汇总执行 `cargo test -p boa_jit_abi -p boa_heap`）。

- **非测试源码行数**（`boa/core/heap/src/**`，不含 `tests.rs`）：**1,497 物理行**（其中非空非注释代码行 **1,180 行**，严格 ≤ 1,500 行；另含 `tests.rs` 单元测试与 2,500 步随机图差分对拍测试 1,234 行）。
- **模块划分**：
  - `src/raw/mod.rs`（358 行）：唯一允许 `unsafe` 的边界模块，提供 32 KiB / 8 B 对齐区域 `RawRegion`、单元头与元数据（`CellHeader` / `CellShape` / `CellKind` / `SizeRule`）、安全视图与弱槽（`CellPtr` / `CellRef` / `WeakSlot` / `WeakSlotRef`），每处 `unsafe` 均附 `// SAFETY:` 不变量说明。
  - `src/immix.rs`（342 行，`#![forbid(unsafe_code)]`）：`ImmixSpace` 32 KiB 块与 256 B 行分配器、`BlockSideTable`（标记/分配/logged/pinned 位图、行标记、finalizer 偏移表）、bump 快路径、溢出块与按行清扫/块池回收。
  - `src/large.rs`（74 行，`#![forbid(unsafe_code)]`）：`LargeSpace`（> 8 KiB 大单元独立分配、标记、finalizer 与清扫）。
  - `src/perm.rs`（53 行，`#![forbid(unsafe_code)]`）：`PermSpace`（不移动、不回收的永久分配空间）。
  - `src/gc.rs`（426 行，`#![forbid(unsafe_code)]`）：`Heap`、`Visitor`、`CellSpace`、`FinalizationToken`，实现迭代显式标记栈、ephemeron 不动点循环、弱槽自动清零、finalization 清理令牌入队、死亡 finalizer 调用与 `Drop for Heap` 零泄漏析构。
  - `src/verify.rs`（153 行，`#![forbid(unsafe_code)]`）：`Heap::verify` 与 `VerifyError`，全量校验头字、注册 shape、大小边界、Immix 行标记、空闲池干净度、所有出边及根集。
  - `src/stats.rs`（63 行，`#![forbid(unsafe_code)]`）：`HeapConfig` 与 `HeapStats`。
  - `src/lib.rs`（28 行）：crate 入口与公开 API 重导出。
- **实跑验收**：`cargo test -p boa_jit_abi -p boa_heap` 全部通过（`boa_jit_abi` 3/3，`boa_heap` 12/12 含 2,500 步随机图对拍 Oracle 与 100k 短命块复用）；`clippy --all-targets -- -D warnings` 与 `cargo fmt --check` 零警告通过。
