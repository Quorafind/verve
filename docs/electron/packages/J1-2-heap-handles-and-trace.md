# J1-2 句柄体系与新版 `Trace` derive

**依赖**：J1-1（已合入 `jit-v2/main`）  **规模**：L（≤ 1500 行净增，不含测试）  **修改**：`boa/core/macros/src/heap_trace.rs`、`boa/core/macros/src/lib.rs`、`boa/core/heap/src/**`、`boa/core/heap/tests/**`

## 目标

在 J1-1 核心堆之上构建编译期安全的四种 GC 句柄（`NoGc`/`Gc<'g, T>`/`Value<'g>`、`Scope`/`Local`/`LocalValue`、`GlobalTable`/`Global`/`GlobalValue`、`Member`/`HeapValue`/`WeakMember`），把活跃的 `Scope` 槽与 `GlobalTable` 活槽接入 `Heap` 精确根扫描，并在 `boa_macros` 中实现新版 `#[derive(HeapTrace)]`（由 `boa_heap` 重导出为 `Trace` derive），在编译期直接拒绝堆内类型持有 `JsValue`/`JsObject`/`Global`/`GlobalValue` 字段。

## 背景（先读）

- `docs/jit-v2/01-heap.md`（句柄、根、J1 最大的一块迁移）
- `docs/jit-v2/rust-rules.md`（§1 用类型表达不变量、§3 unsafe 边界、§5 可变性与 GC 的关系）
- `boa/core/heap/src/lib.rs`、`boa/core/heap/src/gc.rs`、`boa/core/heap/src/raw/mod.rs`
- `boa/core/macros/src/lib.rs`（保留原有 `boa_gc` 的 `#[derive(Trace)]` 不受破坏）

## 接口契约

### 1. 句柄与生命周期安全（`boa_heap`）

- **`NoGc<'g>` 与无根短窗口句柄**：
  - `Heap::no_gc(&self) -> NoGc<'_>`（借用 `&Heap`，使持有 `Gc<'g, T>` / `Value<'g>` 期间无法调用任何需要 `&mut Heap` 的分配或 GC 方法，由 Rust 借用检查器编译期拦截跨 GC 使用）。
  - `pub struct Gc<'g, T: HeapCell>`（`Copy`，封装 `CellPtr` + `PhantomData<(&'g NoGc<'g>, *const T)>`），提供 `as_ref(&self) -> &'g T`、`cell_ptr(self) -> CellPtr`、`to_raw_value(self) -> RawValue`。
  - `pub struct Value<'g>`（`Copy`，封装 `RawValue` + `PhantomData<NoGc<'g>>`），提供与标量及 `Gc<'g, T>` 的安全构造与读取。
- **作用域与 `Local`**：
  - `Heap::scope<R>(&mut self, f: impl for<'s> FnOnce(&mut Heap, &Scope<'s>) -> R) -> R`：进入时记下 `ScopeArena` 水位，退出时（含 panic 展开 via RAII guard）截断恢复；`for<'s>` 防止 `Local<'s, T>` 逃出闭包。
  - `Scope<'s>`：`root<T>(&self, v: Gc<'_, T>) -> Local<'s, T>`、`root_value(&self, v: Value<'_>) -> LocalValue<'s>`、`escape<'outer, T>(&self, outer: &Scope<'outer>, local: Local<'s, T>) -> Local<'outer, T>`、`escape_value`。
  - `Local<'s, T>`（`Copy`）：`get<'g>(self, no_gc: NoGc<'g>) -> Gc<'g, T>`、`cell_ptr(self) -> CellPtr`。
  - `Heap::alloc<'s, T: HeapCell>(&mut self, scope: &Scope<'s>, shape: &'static CellShape, init: T) -> Local<'s, T>`：安全分配并立即 root 到 `scope`。
  - `ScopeArena` 内部通过 `raw` 维护按块增长的 `Cell<RawValue>` 槽（永不因扩容重分配而使外层 `Scope` 指向悬垂），GC 自动扫描全部活跃槽并预留就地更新接口（供 J2b 移动）。
- **`GlobalTable` 与 `Global`（宿主与外观底座）**：
  - Slab 结构：每个槽 `{ value: Cell<RawValue>, count: Cell<u32> }`，空闲槽串成链表。
  - `Global<T>` / `GlobalValue`：`Clone` 计数加一，`Drop` 计数减一，归零归还空闲链；支持 `get<'g>(&self, no_gc: NoGc<'g>) -> Gc<'g, T>` 与 `Heap::make_global(&mut self, v: Gc<'_, T>) -> Global<T>`（同时提供 `GlobalTable::live_count()` 供测试与泄漏校验）。
  - `Heap::collect_auto(&mut self)`（及扩展 `Heap::collect(&mut self, extra_roots: &[CellPtr])`）：自动扫描 `ScopeArena` 活跃槽 + `GlobalTable` 计数 > 0 的槽 + `extra_roots`；`Heap::verify` 同步校验 `ScopeArena` 和 `GlobalTable` 全部活槽。
- **堆内字段 `Member`、`HeapValue`、`WeakMember`**：
  - `Member<T>`（`#[repr(transparent)]`，字段私有 `Cell<RawValue>`）：`new(v: Gc<'_, T>)`、`null()`、`get<'g>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>>`、`set(&self, owner: Gc<'_, impl HeapCell>, value: Gc<'_, T>, heap: &Heap)`（预留 J2a 写屏障入口）与 `clear()`、`trace(&self, v: &mut Visitor)`。
  - `HeapValue`（`#[repr(transparent)]`，封装 `Cell<RawValue>`）：`new(v: Value<'_>)`、`undefined()`、`get<'g>(&self, no_gc: NoGc<'g>) -> Value<'g>`、`set(&self, owner, value: Value<'_>, heap: &Heap)`、`trace(&self, v: &mut Visitor)`。
  - `WeakMember<T>`（封装 `WeakSlot`）：`new`、`empty`、`get<'g>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>>`、`set`、`trace(&self, v: &mut Visitor)`（GC 死亡自动清零）。
- **unsafe 边界（铁律）**：全部新增 `unsafe` 仍严格限定在 `boa/core/heap/src/raw/`，其余新模块全部 `#![forbid(unsafe_code)]`，禁止 `unsafe impl Send/Sync`。

### 2. 新版 `Trace` trait 与 `#[derive(HeapTrace)]`（`boa_macros` + `boa_heap`）

- `boa_heap::Trace` trait：`fn trace(&self, visitor: &mut Visitor);`，为基本标量、`Option<T>`、`Vec<T>`、`Box<T>`、`Cell<T>`、`Member<T>`、`HeapValue`、`WeakMember<T>`、`CellHeader` 等实现 `Trace`。
- `boa_macros` 新增独立 `#[proc_macro_derive(HeapTrace, attributes(boa_heap))]`（不修改原有 `boa_gc` 的 `#[derive(Trace)]`！），在 `boa_heap` 重导出为 `pub use boa_macros::HeapTrace as Trace;`。
- 支持 `#[boa_heap(ignore)]` 显式跳过不含 GC 引用的非追踪字段（或仅对明确允许类型，但对禁止类型即便加属性也拒绝！）。
- **编译期防环检查**：扫描所有结构体/枚举字段类型（递归穿透 `Option<…>`、`Vec<…>`、`Box<…>`、数组、元组、`Cell<…>`、`RefCell<…>` 等泛型参数），若发现末端路径名为 `JsValue`、`JsObject`、`Global`、`GlobalValue`、`JsString`（当标记禁用集合时至少必须拦截 `JsValue`、`JsObject`、`Global`、`GlobalValue`），立即产生清晰的 `compile_error!`，提示“heap-traced types must not hold rooted handles (`JsValue`/`JsObject`/`Global`); use `Member<T>`, `HeapValue`, or `WeakMember<T>` instead”。

## 测试与验收

- 单元测试：
  - `Scope` 嵌套、`escape` 跨作用域传出、退出作用域后未逃逸对象被 GC 回收；
  - `Global` / `GlobalValue` 跨多次 GC 存活、`Clone`/`Drop` 引用计数、全部释放后对象回收且槽复用；
  - `Member` / `HeapValue` / `WeakMember` 读写、追踪、弱引用死亡自动清零；
  - `#[derive(boa_heap::Trace)]` 正确追踪含 `Member`/`HeapValue`/`WeakMember`/`Vec`/`Option` 的结构体与枚举；
  - `trybuild` 编译失败 UI 测试（`boa/core/heap/tests/trace_derive_ui.rs`）：
    - `Gc<'g, T>` 跨 `&mut Heap`（GC/分配点）编译失败；
    - `Local<'s, T>` 逃出 `heap.scope` 闭包编译失败；
    - `#[derive(boa_heap::Trace)]` 包含 `JsValue`、`JsObject`、`Global<T>`、`Option<GlobalValue>`、`Vec<JsValue>` 字段全部编译失败并报出指定提示信息！
- `boa/` 内：`cargo test -p boa_macros -p boa_heap`、`cargo clippy -p boa_macros -p boa_heap --all-targets -- -D warnings`、`cargo fmt --all --check` 全部通过。
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行。

## 不做

本包不接入 `boa_engine`（归 J1-3）；不改动现有 `boa_gc::Trace`；不实现 J2a 写屏障记账与 J2b 搬迁指针更新本体（保留钩子）。

## 状态

已完成全部实现、静态检查与实跑验收：

- **非测试源码净增**：1492 行（≤ 1500 行上限；单函数最大 40 行）。
  - 新建：`boa/core/macros/src/heap_trace.rs`（249）、`boa/core/heap/src/raw/scope_arena.rs`（149）、`boa/core/heap/src/handle.rs`（200）、`boa/core/heap/src/scope.rs`（172）、`boa/core/heap/src/global.rs`（226）、`boa/core/heap/src/member.rs`（194）、`boa/core/heap/src/trace.rs`（82）。
  - 修改：`boa/core/macros/src/lib.rs`（+10）、`boa/core/heap/src/raw/mod.rs`（+31）、`boa/core/heap/src/gc.rs`（+141）、`boa/core/heap/src/verify.rs`（+18）、`boa/core/heap/src/lib.rs`（+20）。
- **测试文件**：`boa/core/heap/src/handle_tests.rs`（单元测试）、`boa/core/heap/tests/trace_derive_ui.rs` 及 `boa/core/heap/tests/ui/{gc_across_mut_heap,local_escape_scope,trace_reject_js_value,trace_reject_nested_global}.{rs,stderr}`。
- **实现摘要**：
  - 四种编译期安全句柄：`HeapCell` / `NoGc<'g>` / `Gc<'g, T>` / `Value<'g>`、`Scope<'s>` / `Local<'s, T>` / `LocalValue<'s>`（`raw::ScopeArena` 分块固定地址槽 + RAII panic-safe `ScopeGuard` + 嵌套跨层安全 `escape`）、`GlobalTable` / `Global<T>` / `GlobalValue`（零 `unsafe` `Rc` Slab + 空闲链槽复用）、`Member<T>` / `HeapValue` / `WeakMember<T>`（私有 `Cell` 字段 + J2a 写屏障钩子 + 弱槽自动清零）。
  - 精确根扫描与验证：`Heap::collect` / `Heap::collect_auto` 与 `Heap::verify` / `Heap::verify_auto` 自动纳入 `ScopeArena` 活跃槽与 `GlobalTable` 活槽；保留原有 `Heap::collect(&[CellPtr])` / `verify(&[CellPtr])` 兼容全部 J1-1 测试；通过 `TypeId` 注册表校验 `CellShape` 类型安全。
  - 新版 `Trace` 与 `#[derive(HeapTrace)]`：`boa_heap` 定义 `Trace` trait 与常见类型实现并重导出 `pub use boa_macros::HeapTrace as Trace;`；过程宏支持结构体（命名/元组/单元）与枚举、`#[boa_heap(ignore)]`，并递归穿透字段复合类型在编译期强制拦截 `JsValue` / `JsObject` / `Global` / `GlobalValue`（即使带 `ignore` 也拒绝），且完全不改动既有 `boa_gc::Trace` derive。
  - **静态与实跑验收**：`cargo clippy -p boa_macros -p boa_heap --all-targets -- -D warnings`、`cargo fmt --check` 零警告通过；`cargo test -p boa_macros -p boa_heap -p boa_gc` 全部通过（`boa_heap` 单测 18/18、`trace_derive_ui` 4/4 编译失败 UI 测试全部通过、`boa_macros` 20/20、`boa_gc` 38/38 无回归）；全部新增 `unsafe` 收敛在 `boa/core/heap/src/raw/`，其余新模块均 `#![forbid(unsafe_code)]`。
