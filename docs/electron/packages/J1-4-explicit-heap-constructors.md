# J1-4 `boa_engine` 显式 `&mut Heap` 构造器与初始化顺序重构

**依赖**：J1-3（已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/**`、`boa/core/engine/benches/full.rs`

## 背景与前期调研结论

前期对 `boa_engine` 与 `verve` 全仓测绘发现，若在 J1-4 直接切换 `JsObject` 底层至 `boa_heap`，会同时撞上四个硬约束：
1. **357 处无 `Context` 的 `JsObject` 构造器调用**（`boa_engine` 204、`verve` 102、`verve-napi` 24、`verve-dom` 11、`verve-electron` 6、`boa_runtime`/`boa_wintertc` 5）+ **372 处 `BuiltInBuilder`/`FunctionObjectBuilder`**，且 `ContextBuilder::build` 当前先调用 `Realm::create` 再创建 `boa_heap::Heap`。使用全局/TLS `CURRENT_HEAP` 单例违背 `docs/jit-v2/rust-rules.md` §7，并在同线程多 `Context` / 多 World 下产生错堆风险。
2. **跨堆死环**：共存期内若 `JsObject` 在 `boa_heap` 而 `DeclarativeEnvironment`/`Shape`/`Realm`/`Map`/`verve-dom` 仍在 `boa_gc`，闭包环、原型环、Realm 环会形成两套 GC 互认根的永久泄漏。
3. **堆外 RC 叶子 `Drop`**：J1 期间 `JsString`/`JsSymbol`/`JsBigInt` 仍为堆外引用计数指针，需通过 8 字节 `TracedValue` 过渡抽象统一处理 `Drop`。
4. **旧 baseline JIT 偏移适配**：`vm/jit/` 的 `strict_equals`、`store`/`count_reference`、`typed_length`、`layout.rs` 需与 `RawGlobalSlot` 原子翻闸同步适配。

因此 J1 采取**零跨堆环渐进切换路线**：先铺平显式 `&mut Heap` 构造器（J1-4 `boa_engine` → J1-5 宿主与外围 crate），再在 `boa_gc` 绿灯下按目录迁完全部 350 处 `Trace` 到零成本过渡抽象（J1-6..J1-11），最后在 J1-12 一次性原子翻闸将 `JsObject`/`JsValue`/过渡抽象/`Weak*`/`vm/jit/` 切入 `boa_heap`，J1-z 移除 `boa_gc`。

## 目标

在不改变任何运行时行为、保持 `boa_engine` 与 `verve` 全套测试 100% 绿灯的前提下，将 `boa_engine` 内部全部对象构造与 Realm/Intrinsic 初始化路径显式接通 `&mut Heap`：

1. **反转 `ContextBuilder::build` 建堆顺序并统一 GC 入口**：
   - `ContextBuilder::build` 先创建并配置 `boa_heap::Heap`（同步 `HeapOptions`），再调用 `Realm::create_in(host_hooks.as_ref(), &root_shape, &mut heap)` 创建初始 `Realm`；
   - `Context::create_realm(&mut self)` 改为调用 `Realm::create_in(self.host_hooks.as_ref(), &self.root_shape, &mut self.heap)`；
   - `Context::collect_gc(&mut self)`：过渡期同时回收 `boa_gc::force_collect()` 与 `self.collect_heap()`（供后续 J1-5 收口全仓 15 处 `force_collect` 并在 J1-12 原子切至仅 `collect_heap`）。
2. **`HostHooks` 兼容扩展（零破坏 `verve/src/hooks.rs`）**：
   - 在 `HostHooks` trait 上新增默认方法 `create_global_object_in(&self, intrinsics: &Intrinsics, _heap: &mut Heap) -> JsObject`（默认委派 `self.create_global_object(intrinsics)`）与 `create_global_this_in(&self, intrinsics: &Intrinsics, _heap: &mut Heap) -> Option<JsObject>`（默认委派 `self.create_global_this(intrinsics)`）；
   - `DefaultHooks` 重写 `create_global_object_in` 使用 `JsObject::with_object_proto_in(..., heap)`；`Realm::create_in` 统一调用 `*_in`。
3. **`JsObject` 显式 `&mut Heap` 构造器族**：
   - 在 `boa/core/engine/src/object/jsobject.rs` 新增显式接收 `heap: &mut Heap` 的构造器族（过渡期内部仍调用现有 `boa_gc` 分配，零行为变化）：
     - `JsObject::from_object_and_vtable_in(object, vtable, heap)`
     - `JsObject::with_object_proto_in(proto, heap)`
     - `JsObject::with_null_proto_in(heap)`
     - `JsObject::from_proto_and_data_in(prototype, data, heap)`
     - `JsObject::from_proto_and_data_with_shared_shape_in(root_shape, prototype, data, heap)`
     - `JsObject::new_in(root_shape, prototype, data, heap)`
     - `JsObject::new_unique_in(prototype, data, heap)`
   - **暂时保留**旧无 `Heap` 构造器方法（确保 `verve` / `verve-dom` / `verve-electron` / `verve-napi` / `boa_runtime` / `boa_wintertc` 在 J1-5 之前零破坏继续编译运行）。
4. **`Realm`、`Intrinsics`、`BuiltInBuilder`、`FunctionObjectBuilder`、`ObjectTemplate` 全线透传 `&mut Heap`**：
   - `Realm::create_in(hooks, root_shape, heap)` 与 `Realm::initialize(&self, heap: &mut Heap)`（同时保留 `Realm::create` 过渡包装并更新 `benches/full.rs`）；
   - `Intrinsics::uninit(root_shape, heap)`、`StandardConstructors` / `IntrinsicObjects` 构造与 `JsFunction::empty_intrinsic_function_in(heap)` 全程接收 `heap: &mut Heap`；
   - `IntrinsicObject::init(realm: &Realm, heap: &mut Heap)` 与 `BuiltInBuilder` / `BuiltInConstructor` 显式持有/传递 `&mut Heap`；
   - `FunctionObjectBuilder::build_in(&self, heap: &mut Heap)`（暂保留旧 `build(&self)` 给外部 32 处调用至 J1-5）、`ObjectInitializer` / `ConstructorBuilder` 内部切换至 `*_in(context.heap_mut())`；
   - `ObjectTemplate::create_in(root_shape, storage, heap)` / `create_with_indexed_properties_in(...)` 接入 `heap: &mut Heap`。
5. **清零 `boa/core/engine/src/**` 内部无 `Heap` 对象构造调用**：
   - 将 `boa/core/engine/src/**`（`builtins/`、`object/`、`vm/`、`module/`、`environments/`、`context/`、`error/` 等）所有非测试源码中对旧无 `Heap` `JsObject` 构造器及 `FunctionObjectBuilder::build()` 的调用切到 `*_in(heap)` / `*_in(context.heap_mut())`（仅保留 `vm/jit/layout.rs`、`vm/jit/typed_elements.rs` 静态探针及旧兼容方法自身委派体）。

## 背景（先读）

- `docs/jit-v2/01-heap.md`、`docs/jit-v2/rust-rules.md`（尤其 §5、§7）
- `boa/core/engine/src/context/mod.rs`、`boa/core/engine/src/context/hooks.rs`、`boa/core/engine/src/context/intrinsics.rs`
- `boa/core/engine/src/realm.rs`、`boa/core/engine/src/object/jsobject.rs`、`boa/core/engine/src/object/mod.rs`
- `boa/core/engine/src/builtins/mod.rs`、`boa/core/engine/src/builtins/builder.rs`、`boa/core/engine/src/object/shape/shared_shape/template.rs`

## 测试与验收

- 在 `boa/core/engine/src/heap_bridge/tests.rs` 新增单元测试，覆盖：
  1. `ContextBuilder::build` 先初始化 `Heap` 再建 `Realm`（含 `HeapOptions::verify` 生效）；
  2. `Context::create_realm` 走 `Realm::create_in` 成功创建第二 Realm 且互不干扰；
  3. `Context::collect_gc` 同时回收 `boa_heap` 与 `boa_gc` 对象并触发 `Drop`；
  4. `JsObject::*_in` 全部 7 个显式构造器与 `DefaultHooks::create_global_object_in` 正常工作。
- 静态与回归验收：
  - `boa/`：`cargo clippy -p boa_engine --all-targets -- -D warnings`（不含与含 `jit` 双轮）、`cargo fmt --all --check`；
  - `boa/`：`cargo test -p boa_engine --features jit --lib heap_bridge`、`vm::options`、`vm::jit::option_tests`、`object::` 核心测试；
  - 根工作区：`cargo test -p verve --features jit --lib embed` 零破坏通过；
  - `git grep` 确认 `boa/core/engine/src/` 中除旧兼容方法定义体与 `vm/jit/{layout,typed_elements}.rs` 探针外，非测试源码对无 `Heap` 构造器调用清零；
  - 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，`boa_engine` 不新增任何 `unsafe`。

## 不做

- 不修改 `verve/`、`crates/*`、`boa_runtime`、`boa_wintertc`（归 `J1-5`）；
- 不删除旧无 `Heap` `JsObject` 构造器与 `FunctionObjectBuilder::build`（归 `J1-5` 迁完外部调用后删除）；
- 不切换 `JsObject` / `PropertyMap` / `Weak*` 的底层存储（按零跨堆环路线分别归 `J1-6..J1-12`）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：
- `ContextBuilder::build` 已反转建堆顺序（先创建并同步 `HeapOptions` 至 `boa_heap::Heap`，再调用 `Realm::create_in`）；新增 `ContextBuilder::heap_options` 以便测试与宿主显式配置初始堆选项；`Context::create_realm` 切换至 `Realm::create_in(..., &mut self.heap)`；`heap_bridge` 新增 `Context::collect_gc(&mut self)`（先 `boa_gc::force_collect()` 再 `self.collect_heap()`）。
- `HostHooks` 新增零破坏兼容默认方法 `create_global_object_in` 与 `create_global_this_in`，`DefaultHooks` 重写 `create_global_object_in` 走 `JsObject::with_object_proto_in(..., heap)`，`Realm::create_in` 统一调用 `*_in`。
- `JsObject` 新增全部 7 个显式 `&mut Heap` 构造器（`from_object_and_vtable_in`、`with_object_proto_in`、`with_null_proto_in`、`from_proto_and_data_in`、`from_proto_and_data_with_shared_shape_in`、`new_in`、`new_unique_in`），暂保留旧公开无 `Heap` 构造器供外部 crate 过渡至 J1-5；同步新增 `FunctionObjectBuilder::build_in`、`NativeFunction::to_js_function_in`、`JsProxy::from_target_and_handler_in`、`JsFunction::empty_intrinsic_function_in`、`ObjectTemplate::{create_in, create_with_indexed_properties_in}`。
- `Realm::create_in`、`Realm::initialize`、`Intrinsics::uninit`、`StandardConstructor(s)::uninit`、`IntrinsicObjects::uninit`、`IteratorPrototypes::uninit`、`UriFunctions::uninit`、`IntrinsicObject::init`、`BuiltInBuilder` / `BuiltInConstructorWithPrototype` / `BuiltInCallable` 全线透传 `&mut Heap`，并更新 `benches/full.rs`。
- `boa/core/engine/src/**` 内部非测试源码的无 `Heap` 对象构造与 `FunctionObjectBuilder::build()` 调用已清零（仅保留旧兼容方法自身委派体及 `vm/jit/{layout,typed_elements}.rs` 两个探针），非测试代码净增 +459 行（122 files, +1738 / -1279），0 新增 `unsafe`，0 新增非测试 `.unwrap()`。
- 实测验收：`boa_engine --features jit` `heap_bridge` 8/8、`object::` 54/54、`vm::options` 5/5、`vm::jit::option_tests` 5/5、`verve --features jit` `embed` 4/4 全通过；`cargo fmt --all --check`、三轮 `cargo clippy --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental`）与 `scripts/style-check.sh` 均零警告通过。
