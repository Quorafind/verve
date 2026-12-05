# J4-2 `SharedFunctionInfo`、扁平 `FunctionObjectCell` 与堆内无 `RefCell` `ContextCell`

**依赖**：`J4-1`（`8652530b0`）+ `R3-1`（`3c060a342`）  
**规模**：L（非测试净增 ≤ 1,200 行）  
**修改**：`boa/core/jit_abi/src/lib.rs`、`boa/core/engine/src/vm/{mod.rs,sfi.rs(新增),code_block.rs}`、`boa/core/engine/src/environments/{mod.rs,context_cell.rs(新增),runtime/declarative/{mod.rs,lexical.rs,function.rs}}`、`boa/core/engine/src/object/{cell.rs,guard.rs,jsobject.rs,shape/root_shape.rs,shape/shared_shape/template.rs}`、`boa/core/engine/src/builtins/function/mod.rs`、`boa/core/engine/src/context/intrinsics.rs`、`boa/core/engine/src/tests/{mod.rs,j4_sfi_context.rs(新增)}`

## 目标

按照 `docs/jit-v2/03-frames.md` 建立函数元数据、扁平函数对象与闭包环境的堆内固定 ABI 底座（宿主 `src/`、`crates/*`、`ci/style/large-files.txt` **0 行修改**），消除每个普通 JS 函数对象的外层 `Box` 与每个词法/函数环境的 `HeapRefCell<Vec<Option<HeapVal>>>` 堆外分配：

1. **`boa_jit_abi` 锁定全部函数与闭包上下文 ABI 常量**：
   - `TierState`（`#[repr(u8)]`: `Interpreted = 0, Baseline = 1, Optimized = 2, BaselineFailed = 3, OptimizedFailed = 4`）、`FunctionKind`（`#[repr(u8)]`: `Normal = 0, Arrow, Method, BaseConstructor, DerivedConstructor, Generator, Async, AsyncGenerator`）、`SfiFlags`（`define_u32_flags!`）；
   - `FUNCTION_{SFI,CONTEXT,FEEDBACK_CELL,ENTRY,INITIAL_SHAPE,HOME_OBJECT}_OFFSET`（`+32..+80`）与 `FUNCTION_FLAT_PREFIX_SIZE = 80`；
   - `SFI_{BYTECODE,FEEDBACK_METADATA,BASELINE_CODE,LENGTH,FORMAL_COUNT,EXPECTED_PROPERTIES,KIND,TIER,FLAGS,DEOPT_COUNT,OPT_ATTEMPTS}_OFFSET`；
   - `CONTEXT_{PARENT,LENGTH,FLAGS,SLOTS}_OFFSET`（`+8, +16, +20, +24`）与 `CONTEXT_FLAG_POISONED`；
   - 全部加 `const _` 静态偏移/大小/对齐断言。
2. **定长堆单元 `SharedFunctionInfo`（`vm/sfi.rs`）**：
   - `#[repr(C)] pub(crate) struct SharedFunctionInfo`（`SizeRule::Fixed`、`SFI_CELL_KIND`、`finalize: None`）：
     - `+0` `header: CellHeader`
     - `+8` `bytecode: Cell<RawValue>`（`ManagedCell<CodeBlock>`，懒编译后原地更新 + `mark_dirty_cell`）
     - `+16` `feedback_metadata: Cell<RawValue>`（J5 接入，初始 `RawValue::NULL`）
     - `+24` `baseline_code: Cell<RawValue>`（J6 接入，初始 `RawValue::NULL`）
     - `+32` `length: u16`、`+34` `formal_count: u16`、`+36` `expected_properties: u16`、`+38` `kind: FunctionKind`、`+39` `tier: Cell<TierState>`
     - `+40` `flags: Cell<SfiFlags>`、`+44` `deopt_count: Cell<u16>`、`+46` `opt_attempts: Cell<u16>`（总 48 字节，8B 对齐！）
   - 在 `CodeBlock` 上挂 `pub(crate) sfi: HeapOptCell`（由 `CodeBlock::shared_function_info(&self, owner_cell: CellPtr, heap: &mut Heap) -> CellPtr` 懒创建一次并缓存，同一函数字面量产生的所有闭包共享同一个 `SharedFunctionInfo` 单元；`compile_lazy_function` 替换 `CodeBlock` 时同步更新该 `SharedFunctionInfo.bytecode` 与 `flags`/`expected_properties`）；
   - 不改动 `code_cache.rs` 二进制格式（`sfi` 为运行时惰性绑定，反序列化初始化为 `HeapOptCell::none()`）。
3. **扁平固定布局 `FunctionObjectCell`（零外层 `Box`，沿用 J3-D `ArrayBufferObjectCell` 模式）**：
   - 在 `object/cell.rs` 新增 `FunctionObjectCell`（`#[repr(C)]`、`FUNCTION_OBJECT_CELL_KIND`、`SizeRule::Fixed`、`InstanceType::Function`）：
     - `+0..32` `header: ObjectHeader`
     - `+32..40` `sfi: Cell<RawValue>`
     - `+40..48` `context: Cell<RawValue>`（当前闭包顶层 `ContextCell`，无则为 `RawValue::NULL`）
     - `+48..56` `feedback_cell: Cell<RawValue>`（J5 接入，初始 `RawValue::NULL`）
     - `+56..64` `entry: Cell<usize>`（机器码入口，初始 `0` 表示 T0 解释器）
     - `+64..72` `initial_shape: Cell<RawValue>`（构造函数 slack tracking 初始 Shape，从 `OrdinaryFunction.initial_shape` 迁入此处！）
     - `+72..80` `home_object: Cell<RawValue>`（`[[HomeObject]]`，从 `OrdinaryFunction.home_object` 迁入此处！）
     - `+80..` 内联 `data: HeapRefCell<OrdinaryFunction>`（零外层 `Box`！`trace` 同步追踪前 80B 全部堆指针槽与 `data`，`finalize` 原地 `ptr::drop_in_place(&mut data)`）；
   - `cell_vtable` 对 `InstanceType::Function` 按 `FunctionObjectCell` 是否为构造函数（读 `sfi.flags` 或 `OrdinaryFunction.code.has_prototype_property()`）直接分发至 `&FUNCTION_INTERNAL_METHODS` / `&CONSTRUCTOR_INTERNAL_METHODS`；
   - `RootShape` 新增 `function: HeapShape`（`FUNCTION_OBJECT_CELL_KIND`、`InstanceType::Function`），`ObjectTemplates` 的普通函数模板（`function`, `function_with_prototype`, `async_function`, `generator_function`, `async_generator_function`, `function_without_proto`, `function_with_prototype_without_proto`）全部切换到 `root_shape.function()`！注意原生内建函数（`BuiltInFunctionObject`/`NativeFunctionObject`）仍保持 `NativeObjectCell`，只有 `OrdinaryFunction` 走 `FunctionObjectCell`（先核查 `ObjectTemplates` 中每个函数模板究竟用于 `OrdinaryFunction` 还是 `NativeFunctionObject`——绝不把 `NativeFunctionObject` 错放进 `FunctionObjectCell`！如果同一个模板既用于普通函数又用于内建函数，则按需拆开或由 `ObjectTemplate::create_in` 匹配 `TypeId::of::<OrdinaryFunction>()`！）；
   - `JsObject::is::<OrdinaryFunction>()`、`downcast_ref::<OrdinaryFunction>()`、`downcast_mut::<OrdinaryFunction>()`、`ObjectGuard` 100% 透明兼容；`set_home_object` / `get_home_object` / `initial_shape` 同步读写 `+64..80` 扁平字段并触发 `mark_dirty_cell`！
4. **堆内变长无 `RefCell` `ContextCell`（`environments/context_cell.rs`）**：
   - `#[repr(C)] pub(crate) struct ContextHeader { header: CellHeader, parent: Cell<RawValue>, length: u32, flags: Cell<u32> }`（严格 24 字节），后接 `length` 个 `TracedValue` 槽（全部初始化为 `TracedValue::hole()`）；
   - `CONTEXT_CELL_KIND`：`SizeRule::Dynamic(context_cell_size)`、`trace_context_cell`（精确扫描 `parent` 与全部 `length` 个 `TracedValue` 槽位）、`finalize_context_cell`（释放所有槽位的外置 RC 叶子）；
   - 提供 `ContextCellHandle`（8B `Cell<RawValue>`，`Trace`），支持 `alloc_in(parent, length, heap)`、`get(idx) -> Option<JsValue>`、`set(idx, val)`（写屏障 `mark_dirty_cell`）、`get_raw(idx) -> RawValue`、`set_raw(idx, TracedValue)`、`is_poisoned()`/`set_poisoned()`；
   - 将 `LexicalEnvironment` 与 `FunctionEnvironment` 的 `bindings` 从 `HeapRefCell<Vec<Option<HeapVal>>>` 整体替换为 `ContextCellHandle`（零 `RefCell`、零堆外 `Vec`、零 `Option` 包装；`FunctionEnvironment` 的 `poisoned` 态或动态新增绑定可通过 `ContextCell::grow_in` 原地扩容或保持 `FunctionEnvironment` 的 `eval` 动态追加槽位支持，确保直接 `eval` 动态向函数作用域追加 `var` 100% 语义不变！）。
5. **专项单测（`tests/j4_sfi_context.rs`）**：
   - 验证 `FunctionObjectCell` 扁平字段偏移对齐 `boa_jit_abi`、同函数字面量多闭包共享同一 `SharedFunctionInfo`、懒编译更新 `sfi.bytecode`、`initial_shape` 与 `home_object` 在 `move_all + zeal` 下移动安全、`ContextCell` 读写/TDZ `HOLE`/RC 叶子释放/跨 moving GC 指针更新与 `eval` 动态扩槽、`Heap::verify` 100% 通过。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` + 根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_jit_abi -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_wintertc --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_jit_abi`、`boa_engine --features jit --lib` 默认与真·炼狱（`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256`）全绿；
  - 宿主 4 crate + `verve-electron --test jit` 全绿；
  - `scripts/test262-diff.sh` 覆盖 `test/language/expressions/function`、`test/language/expressions/arrow-function`、`test/language/expressions/class`、`test/language/eval-code/direct`、`test/language/statements/let` 在真·炼狱模式下 0 差异 0 panic。

## 状态

已完成。实测验收全部通过：
- 静态与规范：双工作区 `cargo fmt --all --check`、3 条 `cargo clippy -- -D warnings` 全绿、`scripts/style-check.sh`（`style: ok`）；非测试净增 1,182 行，宿主 `src/`、`crates/*`、`ci/style/large-files.txt` **0 行修改**；
- 单元测试：`boa_jit_abi` **5/5**、`boa_engine --features jit --lib` 默认 **1,339/1,339**（1.17s）、真·炼狱（`BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256`）**1,333/1,333**（11.51s）；
- 宿主全套：`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231 + `tests/jit.rs` 3/3、`verve-napi` 2/2 全部通过；
- 真·炼狱 `test262-diff.sh` 5 套共 **5,097 项**（`expressions/function` 264/264 100%、`expressions/arrow-function` 343/343 100%、`expressions/class` 4,049/4,059 0 失败、`eval-code/direct` 286/286 100%、`statements/let` 145/145 100%）：全部 **0 差异、0 失败、0 panic**。
