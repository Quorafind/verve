# J1-z1 `boa_heap::Trace` 基础设施补齐与遗漏堆内根封口

**依赖**：J1-12（已合入 `jit-v2/main` 与本地 `main`）  **规模**：S/M（非测试净增 ≤ 600 行）  **修改**：`boa/core/heap/Cargo.toml`、`boa/core/heap/src/{trace.rs,raw/mod.rs,lib.rs,cutover_tests.rs}`、`boa/core/macros/src/{heap_trace.rs,lib.rs,class.rs,module.rs}`、`boa/core/engine/Cargo.toml`、`boa/core/engine/src/{heap_bridge/slots.rs,job.rs,object/property_map.rs,object/mod.rs,builtins/map/map_iterator.rs}` 及对应直接调用点

## 目标

为紧接着的 `J1-z2`（全仓切 `#[derive(boa_heap::Trace)]` 并彻底删除 `boa_gc`）扫清所有底层能力缺口与隐藏的堆内 rooted handle：
1. 修复 `boa_heap` 中 `Cell<T>` 在 moving GC 下的栈悬垂写 UB 隐患，改为 STW 原地 trace；
2. 补齐 `boa_heap::Trace` 所需的 std 与可选外部 crate 实现，升级 `boa_macros::HeapTrace`（容器级 `#[boa_heap(empty)]` + 关联类型 `where` 约束）；
3. 封口全仓仅剩的 2 处堆内 rooted handle（`JobCallback` 与 `IndexedProperties::SparseProperty`）和 `MapIteratorLock` 词法误杀，并为全部 `heap_bridge` 槽位族直接实现 `boa_heap::Trace`；
4. 将 `boa_macros` 中 `TryIntoJs`/`boa_class`/`boa_module` 6 处隐式 fallback heap 调用切至 `*_in(..., context.heap_mut())`。

## 改动清单

### 1. `boa_heap` 补齐 `Trace` 与修复 `Cell<T>` 原地 trace
- **`boa/core/heap/src/raw/mod.rs` & `trace.rs`**：
  - 修复 `impl<T: Trace> Trace for Cell<T>`：不再使用 `self.get().trace(visitor)`（按值拷贝到栈临时变量会导致 moving GC 将重定位地址回写到悬垂栈帧），改为通过 `boa_heap::raw` 中的受控辅助（附完整 `// SAFETY:`，仅在 STW GC 期间原地借用 `&*cell.as_ptr()`）原地 trace，并移除 `T: Copy` 限制；
  - 在 `cutover_tests.rs` 新增 moving-GC（`move_all=true`）单元测试，验证包含 `Cell<RawValue>` / 槽位的 `ManagedCell` 在全移动后堆字段被正确重定位，无悬垂/陈旧指针；
  - 在 `trace.rs` 补全 std `Trace` 实现：
    - `str`、`Cow<'static, T>`（`T: ToOwned + ?Sized, T::Owned: Trace`）、`core::any::TypeId`、`std::path::Path`、`std::path::PathBuf`、`&'static T`（替换 `&'static str`）；
    - `NonZero*`（12 个）、`Atomic*`（按 `target_has_atomic`）、`OnceCell<T>`、`std::time::{Instant, SystemTime, Duration}`、`BinaryHeap<T>`、`LinkedList<T>`、`Rc<str>`、9–12 元组、0–12 参 `fn(...) -> Ret`；
    - 刻意不为泛型 `Rc<T>` / `Arc<T>` 实现 `Trace`（防止跨 RC/GC 环）。
- **`boa/core/heap/Cargo.toml` & `trace.rs`**：
  - 新增可选依赖与 feature：`thin-vec`（`thin_vec::ThinVec<T>`）、`arrayvec`（`arrayvec::ArrayVec<T, N>`）、`boa_string`（`boa_string::JsString`）、`icu`（`icu_locale_core::{Locale, LanguageIdentifier}`）、`either`（`either::Either<L, R>`）；
  - 在 `boa/core/engine/Cargo.toml` 为 `boa_heap` 启用 `["thin-vec", "boa_string", "arrayvec"]`，并将 `either` / `intl` feature 同步转发至 `boa_heap/either` 与 `boa_heap/icu`（暂保留 `boa_gc` 直到 `J1-z2` 删除）。

### 2. `boa_macros::HeapTrace` 升级
- **`boa/core/macros/src/heap_trace.rs`**：
  - 支持容器级属性 `#[boa_heap(empty)]`：跳过字段 trace 调用（生成空 `fn trace(&self, _visitor: &mut ::boa_heap::Visitor) {}`），但**依然必须执行 `FORBIDDEN_TYPES` 黑名单检查**，确保无法用 `#[boa_heap(empty)]` 将 `JsValue`/`JsObject`/`Global`/`GlobalValue` 藏进堆对象；
  - 修复 `mentions` 对关联类型（如 `T::Assoc`）的判断：当路径首段匹配泛型参数名（不论 `path.segments.len()`）即视为提及该泛型参数，自动生成精确的 `where` 约束；
  - 补充 `boa/core/heap/tests/ui/` UI 测试（如 `trace_reject_empty_jsvalue.rs`）与单元测试验证 `#[boa_heap(empty)]` 既允许合法类型又拒绝黑名单字段。

### 3. `boa_engine` 2 处堆内 rooted 封口与 `heap_bridge` 直接实现 `boa_heap::Trace`
- **`boa/core/engine/src/job.rs`（`JobCallback`）**：
  - `callback` 字段由 `JsFunction` 改为 `HeapObj`；
  - `JobCallback::new(callback: JsFunction, host_defined: HostDefined)` 内部转 `HeapObj::from_js_object(callback.into())`；
  - `callback(&self) -> JsFunction` 返回 `JsFunction::from_object_unchecked(self.callback.to_js_object())`（保持既有方法语义与最小调用点改动）；
  - 为 `JobCallback` / `HostDefined` 等调整相应调用点。
- **`boa/core/engine/src/object/property_map.rs`（`IndexedProperties::SparseProperty`）**：
  - 引入私有堆内镜像 `StoredPropertyDescriptor`（内部 `StoredDescriptorKind` 存 `Option<HeapVal>` 与 `Option<HeapObj>`，或 `HeapVal`），替换 `IndexedProperties::SparseProperty(Box<FxHashMap<u32, PropertyDescriptor>>)` 中的 `PropertyDescriptor`；
  - 所有读写入口按 `PropertyDescriptor <-> StoredPropertyDescriptor` 零语义差转换，保持 `PropertyMap` 公开 API 100% 兼容。
- **`boa/core/engine/src/builtins/map/map_iterator.rs`**：
  - 用内部类型别名（如 `type JsOrderedMap = OrderedMap<JsValue>;`）替换 `MapIteratorLock` 字段上的 `Option<HeapObj<OrderedMap<JsValue>>>`，消除 `HeapTrace` 词法黑名单误杀。
- **`boa/core/engine/src/heap_bridge/slots.rs`**：
  - 在 `#![forbid(unsafe_code)]` 模块内为 `HeapVal`、`HeapObj<T>`、`HeapWeakObj<T>`、`HeapBox<T>`、`HeapWeakBox<T>`、`HeapRefCell<T>`、`RootedBox<T>` 直接实现 safe `boa_heap::Trace`（同时暂保留 `object/jsobject.rs` 中的 `boa_gc::Trace` 桥接，待 `J1-z2` 整体切换时一并删除）。
- **`boa/core/macros/src/{lib.rs,class.rs,module.rs}`**：
  - 将 6 处使用 `JsObject::default()` / `FunctionObjectBuilder::build()` 的宏生成代码改为 `JsObject::default_in(context.heap_mut())` / `.build_in(context.heap_mut())`（确认 `context` 在宏展开作用域内可用）。

## 验收

- `cargo fmt --all --check`（`boa/` 与根工作区）与 `scripts/style-check.sh`（`style: ok`）；
- `cargo clippy -p boa_heap --all-features --all-targets -- -D warnings`；
- `cargo clippy -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either -- -D warnings`；
- `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib -- -D warnings`；
- 实测全绿：`boa_heap`（含新增 `Cell` moving-GC 单测与 `trybuild` UI 测试）、`boa_engine --features jit --lib -- --skip vm::jit::tests_typed_elements`（1,373+ 全绿）、`verve --features jit --lib`（108/108）。

## 状态

已完成实现、实测验收并提交合入 `jit-v2/main` 与本地 `main`：

- **核心完成项**：
  - `boa_heap` 修复 `Cell<T>` moving-GC 原地 trace（经 `raw::trace_cell_in_place` 移除 `T: Copy` 限制），补全 std `Trace` 实现及 `thin-vec`/`arrayvec`/`boa_string`/`icu`/`either` 5 个 optional features；
  - `boa_macros::HeapTrace` 新增容器级 `#[boa_heap(empty)]`（依然强制执行 `FORBIDDEN_TYPES` 黑名单检查）并修复 `T::Assoc` 关联类型 `where` 约束，同时将 `TryIntoJs`/`boa_class`/`boa_module` 6 处隐式 fallback heap 切至 `*_in(..., context.heap_mut())`；
  - 封口 2 处堆内 rooted handle 与堆外移动 GC 隐患：`IndexedProperties::SparseProperty` 引入 `StoredPropertyDescriptor`（`HeapVal`）；`JobCallback` 保持对外 rooted `JsFunction`（不再实现 `Trace`）并新增堆内镜像 `StoredJobCallback`（`HeapObj`），同时在 `new_promise_reaction_job` 与 `FinalizationRegistry::cleanup` 离开堆内前统一升级为 rooted `PromiseCapability`/`JobCallback`；`MapIteratorLock` 引入 `type JsOrderedMap` 消除词法误杀；`heap_bridge/slots.rs` 为 7 个槽位直接实现 safe `boa_heap::Trace`。
- **实测验收**：
  - `cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）、6 组全特性组合 `clippy -D warnings --offline` 全绿；
  - `boa_macros --lib`：**21/21 通过**；
  - `boa_heap --all-features`：**50/50 单元 + 5/5 `trybuild` UI（含 `trace_reject_empty_js_value.rs`）通过**；
  - `boa_engine --features jit --lib -- --skip vm::jit::tests_typed_elements`：**1,375/1,375 通过（0 失败）**；
  - `verve --features jit --lib`：**108/108 通过**。
