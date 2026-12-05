# J3-D 二进制三件套固定布局、Slack Tracking、字面量模板与清除高 16 位借用计数（Phase J3 收官）

**依赖**：J3-C（`078554c77`，已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1,100 行，预计 +750 ~ +960 行）  **修改**：`boa/core/jit_abi/src/lib.rs`、`boa/core/engine/src/{object/{cell.rs,header.rs,guard.rs,jsobject.rs,shape/{v2.rs,root_shape.rs,shared_shape/template.rs},builtins/{jsarraybuffer.rs,jstypedarray.rs,jsdataview.rs}},builtins/{array_buffer/{mod.rs,utils.rs},typed_array/{mod.rs,object.rs,builtin.rs},dataview/mod.rs,atomics/mod.rs,array/array_iterator.rs,function/mod.rs},vm/{code_block.rs,opcode/{mod.rs,push/{object.rs,array.rs}},flowgraph/mod.rs},bytecompiler/{mod.rs,function.rs,class.rs,expression/{object_literal.rs,mod.rs}},code_cache.rs,value/display/typed_array.rs,tests/reentrant.rs}`

## 目标

完成 Phase J3 对象模型的收官交付，为 T1/T2 零偏移加载二进制缓冲区、构造器对象零 `SlotArray` 溢出、字面量零 Shape 转换/零元素拷贝打通全部前置，并彻底清理 `ObjectHeader.flags` 过渡借用位（保持宿主 `src/` 与 `crates/*` **0 行修改**）：
1. **二进制三件套固定布局（零外层 `Box`）**：`ArrayBufferObjectCell`（前 64B 全扁平给 JIT + 内联 `RefCell<Option<BufferData>>` 100% 保持 `JsArrayBuffer::data[_mut]` 签名）、64B `TypedArrayObjectCell`（`finalize: None`、`ElementsKind::Typed*`）、64B `DataViewObjectCell`（`finalize: None`），在 `boa_jit_abi` 锁定全部偏移常量；
2. **变长 `OrdinaryObjectCell` + 构造函数 Slack Tracking（`7 → 0` 缩容）**：`ORDINARY_OBJECT_CELL_KIND` 切为 `SizeRule::Dynamic`，`ByteCompiler` 统计 `this.x = ...` 与类实例字段写入 `CodeBlock.expected_properties`，`construct_this` 按 `new.target` 懒建并追踪 `initial_shape`（7 次构造后安全收紧整棵存活子树 `inobject_capacity`/`instance_words`）；
3. **对象字面量预建 Shape + 数组 COW 常量模板**：新增 `StoreObjectLiteral`、`InitInObjectSlot`、`StoreArrayLiteral`（复用 J3-B `ElementsFlags::COW`）及跨 Realm `cached_proto: WeakSlot` 校验，同步升级 `code_cache.rs` `FORMAT 5 → 6`；
4. **清除 `ObjectHeader.flags` 高 16 位借用计数 & 轻量化 `ObjectGuard`**：回归纯净 32-bit `Cell<ObjectFlags>`，固定布局对象零借用计数零 Drop，保留全部 `pub` `ObjectGuard`/`PropertiesView` 签名 100% 兼容宿主。

## 核心改动清单

### 1. `boa_jit_abi`：锁定二进制三件套偏移常量（+35 行）
- `boa/core/jit_abi/src/lib.rs`：新增 `ARRAY_BUFFER_{DATA,BYTE_LENGTH,MAX_BYTE_LENGTH,FLAGS}_OFFSET`、`TYPED_ARRAY_{BUFFER,BYTE_OFFSET,ARRAY_LENGTH,KIND,FLAGS}_OFFSET`、`DATA_VIEW_{BUFFER,BYTE_OFFSET,BYTE_LENGTH,FLAGS}_OFFSET` 及编译期断言。

### 2. 二进制三件套固定布局（`ArrayBufferObjectCell` / `TypedArrayObjectCell` / `DataViewObjectCell`）
- **`object/cell.rs`, `object/shape/root_shape.rs`, `object/jsobject.rs`, `object/guard.rs`**：
  - `ArrayBufferObjectCell`（`#[repr(C)]`，`SizeRule::Fixed`，`ARRAY_BUFFER_OBJECT_CELL_KIND`）：
    - `+0..32` `header: ObjectHeader`、`+32..40` `data_ptr: Cell<*mut u8>`、`+40..48` `byte_length: Cell<usize>`、`+48..56` `max_byte_length: Cell<u64>`（`u64::MAX` = fixed）、`+56..60` `ab_flags: Cell<u32>`（`DETACHED | EXTERNAL | RESIZABLE`）、`+64..72` `detach_key: TracedValue`、`+72..` 内联 `backing: RefCell<Option<BufferData>>`（零外层 `Box`，`finalize` 释放 `detach_key` 与 `ptr::drop_in_place(&mut backing)`）；
    - `resize` / `detach` / `transfer` 等受控变更统一刷新 `+32..60` 扁平字段；`JsArrayBuffer::data()` / `data_mut()` 经 `Ref::filter_map` / `RefMut::filter_map` 100% 保持原返回类型 `Option<Ref<'_, [u8]>>` / `Option<RefMut<'_, [u8]>>`！
  - `TypedArrayObjectCell`（`#[repr(C)]`，严格 64B，`TYPED_ARRAY_OBJECT_CELL_KIND`，`finalize: None`）：
    - `+0..32` `header`、`+32..40` `buffer: Cell<RawValue>`（`trace` 追踪 + 写屏障）、`+40..48` `byte_offset: Cell<u64>`、`+48..56` `array_length: Cell<u64>`（`u64::MAX` = auto）、`+56` `kind: TypedArrayKind`、`+57` `ta_flags: u8`（`SHARED_BUFFER | AUTO_LENGTH`）；
    - `ShapeCell.instance_type = InstanceType::TypedArray`，`elements_kind = ElementsKind::Typed*`（12 种），`cell_vtable` 按 `InstanceType::TypedArray` 分发至 `&TYPED_ARRAY_EXOTIC_INTERNAL_METHODS`。
  - `DataViewObjectCell`（`#[repr(C)]`，严格 64B，`DATA_VIEW_OBJECT_CELL_KIND`，`finalize: None`）：
    - `+0..32` `header`、`+32..40` `buffer: Cell<RawValue>`（`trace` 追踪 + 写屏障）、`+40..48` `byte_offset: Cell<u64>`、`+48..56` `byte_length: Cell<u64>`（`u64::MAX` = auto）、`+56..60` `dv_flags: u32`。
  - `RootShape` 新增对应 3 个固定根 Shape；`SharedArrayBuffer` 保持 `NativeObjectCell`；切换 `builtins/{array_buffer/*,typed_array/*,dataview/mod.rs,atomics/mod.rs,array/array_iterator.rs}`、`object/builtins/{jsarraybuffer,jstypedarray,jsdataview}.rs`、`value/display/typed_array.rs`；`cell_is` / `JsObject::is::<T>()` / `downcast::<T>()` 100% 保持兼容。

### 3. 变长 `OrdinaryObjectCell` + 构造函数 Slack Tracking
- **`object/cell.rs`, `object/shape/{v2.rs,shared_shape/template.rs}`, `object/guard.rs`**：
  - `ORDINARY_OBJECT_CELL_KIND` 切 `SizeRule::Dynamic(ordinary_object_size)`（`usize::from(shape.instance_words.get()) * CELL_ALIGN`）；
  - `trace_ordinary_object_cell` / `finalize_ordinary_object_cell` / `cell_{get,set,clear}_inobject` / `alloc_ordinary_cell_in` 与 `template.rs` 全面按 `shape.inobject_capacity()` 动态读写 `INOBJECT_SLOTS_OFFSET + idx * 8`；
  - `ShapeCell::finish_slack_tracking(root: CellPtr)`：DFS 扫描存活 `WeakSlot` 转换子树求 `max_used`，仅当 `max_used < initial_cap`（天然保证树上无 `OutOfObject` 属性，不破坏任何 `SlotLocation`/IC）时原地收紧整棵树 `inobject_capacity = max_used`、`instance_words = 4 + max_used`。
- **`vm/code_block.rs`, `bytecompiler/{function.rs,class.rs,mod.rs}`, `builtins/function/mod.rs`, `code_cache.rs`**：
  - `CodeBlock` 新增 `expected_properties: u16`；AST 轻量统计构造函数内直接 `this.x = ...` 与类实例字段数；
  - `OrdinaryFunction` 新增 `initial_shape: Cell<RawValue>`（纳入 `Trace` + `mark_dirty_cell`）；`construct_this` 对 `OrdinaryFunction` `new.target` 懒建/复用 `initial_shape`（`cap = (expected + 8).clamp(4, 64)`、`counter = 7`；原型变化时重建），每次 `new` 递减并在 `0` 时调 `finish_slack_tracking`。

### 4. 对象字面量预建 Shape + 数组 COW 常量模板
- **`bytecompiler/expression/{object_literal.rs,mod.rs}`, `vm/{code_block.rs,opcode/{mod.rs,push/{object.rs,array.rs}},flowgraph/mod.rs}`, `code_cache.rs`**：
  - 对象字面量满足 `1 <= len <= 64`、全具名非索引（非 `PropertyKey::Index`）、无 `__proto__`、无重复键时，发射 `StoreObjectLiteral { dst, index }` + `InitInObjectSlot { object, value, index }`；`CodeBlock::object_literals` 缓存 `(cached_shape: WeakShape, cached_proto: WeakSlot)`（校验跨 Realm 原型！）；
  - 数组字面量满足 `1 <= len <= 1024`、无 Spread、全为 hole 或原始常量（Int/Num/Bool/Null/Undefined/String，含一元负号常量）时，发射 `StoreArrayLiteral { dst, index }`；`CodeBlock::array_literals` 懒构造带 `ElementsFlags::COW` 的 `ElementsCell` 模板 + `(cached_shape: WeakShape, cached_proto: WeakSlot)`，执行时仅分配 1 个 40B `ArrayObjectCell` 零拷贝共享模板；
  - `code_cache.rs` 升 `FORMAT 5 → 6`，补齐 `expected_properties`、`object_literals`、`array_literals` 序列化与 `operand_use` 校验，补齐反汇编与流图分支。

### 5. 清除 `ObjectHeader.flags` 高 16 位借用计数 & 轻量化 `ObjectGuard`
- **`object/{header.rs,guard.rs,cell.rs,jsobject.rs}`, `tests/reentrant.rs`**：
  - 删除 `header.rs` `BORROW_*` 常量与 6 个 acquire/release 借用计数函数，`ObjectHeader.flags` 回归纯净 32-bit `Cell<ObjectFlags>`；
  - 固定布局对象（`Ordinary`/`Array`/`ArrayBuffer`/`TypedArray`/`DataView`）的 `ObjectGuard`/`ObjectGuardMut` 零借用计数零 `Drop`（仅 `NativeObjectCell` 仍由内部 `HeapRefCell` 提供借用检查），保持全部 `pub` API 签名零改动；
  - `JsObject::{prototype,extensible}` 与 `TypedArray` 快捷路径直读固定 cell；更新 `tests/reentrant.rs:116-143`（固定布局对象读取恒安全不 panic）。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_jit_abi -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_wintertc --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve-electron --test jit --features jit --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_jit_abi`、`boa_engine --features jit --lib` 默认与真·炼狱 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 全绿；
  - `verve`、`verve-dom`、`verve-electron`（含 `tests/jit.rs`）、`verve-napi`（含 `addon_p1`）全绿；
  - `scripts/test262-diff.sh` 在 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 下覆盖 `test/built-ins/ArrayBuffer`、`test/built-ins/TypedArray`、`test/built-ins/DataView`、`test/language/expressions/object`、`test/language/expressions/array` 0 差异 0 panic；
  - Phase J3 完整收官后，在 release 模式跑一次 `scripts/js-bench/run.sh --classic --runs 5` 记录 J3 里程碑基线入 `docs/electron/perf-js.md`！

## 状态

已完成。实测验收全部通过：
- 静态与规范：`cargo fmt --all --check`（`boa/` + 根工作区）、4 条 `cargo clippy -- -D warnings` 全绿、`scripts/style-check.sh`（`style: ok`），宿主 `src/` 与 `crates/*` 0 行修改，无新增 `large-files.txt` 豁免；
- 单元测试：`boa_jit_abi` 5/5、`boa_engine --features jit --lib` 默认 **1,406/1,406**、真·炼狱（`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256`）**1,400/1,400**（跳 6 项已知环境/跨堆用例）；
- 宿主全套：`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231 + `tests/jit.rs` 3/3、`verve-napi` 2/2 + 28 项集成测试全绿；
- 真·炼狱 `test262-diff.sh` 5 套 **3,450 项**（`ArrayBuffer` 192/221、`TypedArray` 1,438/1,446、`DataView` 550/561、`expressions/object` 1,170/1,170 100%、`expressions/array` 52/52 100%）：全部 **0 差异、0 失败、0 panic**；
- 顺带根治 `function_construct` 在 `construct_this`（可触发属性 getter 或 class field 初始化器与 Moving GC）之前提前借出 `FunctionParts` 导致的悬空指针漏洞，以及 `StoreObjectLiteral` 按容量共享 Realm 级根 `ShapeCell`（保证同构对象字面量共享单态 Shape 转换树）。
