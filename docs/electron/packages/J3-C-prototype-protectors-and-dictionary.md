# J3-C 原型 `ValidityCell` 级联失效、全局 `ProtectorCell`、堆内 `NameDictionaryCell` 与 2-cmp 新 IC

**依赖**：J3-B（`224f713be`，已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1,200 行，预计 +750 ~ +1,050 行）  **修改**：`boa/core/engine/src/{object/{prototype.rs,protectors.rs,dictionary.rs,cell.rs,guard.rs,mod.rs,shape/v2.rs,internal_methods/mod.rs},context/{mod.rs,intrinsics.rs},realm/mod.rs,builtins/{array/{mod.rs,fast.rs},iterable/entry_destructuring.rs,object/for_in_iterator.rs,regexp/mod.rs,typed_array/object.rs},vm/{inline_cache/{mod.rs,add.rs,tests.rs},opcode/{get/property.rs,set/property.rs,define/own_property.rs,push/array.rs},jit/{helpers.rs,typed_length.rs}}}`

## 目标

完成 JIT v2 对象模型最关键的性能杠杆——原型失效、全局守卫与堆内字典（对照 `docs/jit-v2/02-objects.md`），让任意深度原型链属性查/加、内建快路径（`RegExp` / `ArrayIterator` / `NoElements` / `ArraySpecies` / `TypedArrayLength`）全部降至 O(1) 常数比较，同时用堆内变长开放寻址 `NameDictionaryCell` 替换过渡态 `DictProperties`：
1. **原型 `PROTOTYPE_SHAPE` / `ProtoInfo` / `ValidityCell` 零分配级联失效**：首次成为 `[[Prototype]]` 时幂等升级为专属 `PROTOTYPE_SHAPE` + `ProtoInfoCell`，原型链任何结构性改动执行 0 分配迭代级联置 `valid = 0`（防环 + 批改短路）；
2. **10 项按 Realm 隔离的 `ProtectorCell` & `WATCHED` 封堵全仓 8 处直接写旁路**：覆盖 `NoElements`/`ArraySpecies`/`ArrayIterator`/`TypedArrayLength`/`RegExpExec`/`StringIterator`/`MapIterator`/`SetIterator`/`PromiseThen`/`PromiseResolve`，并直接替换 `RegExp` `PROTO_SLOTS`、`entry_destructuring`、`Array` `NoElements`/`ArraySpecies`、`TypedArray.length` 的手工原型遍历；
3. **堆内变长开放寻址 `NameDictionaryCell`**：直接分配在 `Immix`/`Large`（零堆外 `FxHashMap + Vec`），保持「先 String 后 Symbol 按插入序」、75% 负载 rehash+compact、落地 4 个字典切换条件（非尾删 / 属性 > 1020 / 单 shape 转换 > 64 / 非原型 Data↔Accessor），彻底删除过渡态 `DictProperties`；
4. **2-cmp 新 `InlineCache` & `AddCache` & `ForInIterator`**：`receiver_shape == cached` + `proto_validity.is_valid()` 覆盖任意深度原型链（移除 1 层限制与 `AddCache` 的 `Stamp`/`chain_holds`），拒绝 `PROTOTYPE_SHAPE | WATCHED` 绕过。

## 核心改动清单

### 1. 原型 `ValidityCell` 与零分配级联失效（`object/prototype.rs`）
- **`boa/core/engine/src/object/prototype.rs`**（新增，~220 行）：
  - `ValidityCell`（16B 固定堆单元：`CellHeader` + `valid: Cell<u8>`，`finalize: None`，供未来 T2 登记依赖）与 `ProtoInfo`（`ManagedCell<ProtoInfo { validity: Cell<RawValue>, users: RefCell<Vec<WeakSlot>> }>`，`Trace` 中调 `visitor.note_weak_container()` + 追踪 `validity` 与所有 `users` 弱槽）；
  - `ensure_prototype_object(proto: CellPtr, heap: &mut Heap)`：幂等给 `proto` 打 `ObjectFlags::IS_PROTOTYPE`（单调永不清除），升级为 `ShapeFlags::PROTOTYPE_SHAPE` 专属 `ShapeCell` + 挂 `ProtoInfoCell`，并向父原型登记 `users`（注意跨分配 `TempRoot` 与写屏障 `mark_dirty_cell`）；
  - `ensure_valid_cell(proto: CellPtr, heap: &mut Heap) -> CellPtr`：若已有 `valid == 1` 的 `ValidityCell` 直接复用，否则分配新 `ValidityCell(1)` 写入 `ProtoInfo.validity` 并调 `mark_dirty_cell(proto_info_cell)`！
  - `invalidate_prototype_chain(proto: CellPtr)`：**全程 0 堆分配、无需 `&mut Heap`**：迭代工作队列把当前 `ValidityCell.valid` 置 `0`（已为 `0` 则 O(1) 短路剪枝，天然防环），清理已死弱槽并仅沿当前真实 `user.prototype() == Some(cur)` 的活子原型传播。

### 2. 10 项全局 `ProtectorCell` 与 `WATCHED` 拦截（`object/protectors.rs`, `context/intrinsics.rs`, `realm/mod.rs`）
- **`boa/core/engine/src/object/protectors.rs`**（新增，~240 行）：
  - `ProtectorKind`（10 项：`NoElements`, `ArraySpecies`, `ArrayIterator`, `TypedArrayLength`, `RegExpExec`, `StringIterator`, `MapIterator`, `SetIterator`, `PromiseThen`, `PromiseResolve`）与 16B `ProtectorCell { header: CellHeader, intact: Cell<u8> }`；
  - `Protectors`（实现 `Trace`，挂在 `Intrinsics` 上按 Realm 独立隔离，通过 `Context::protectors()` O(1) 访问）；
  - `arm_watched_intrinsics(intrinsics: &Intrinsics, heap: &mut Heap)`：在 `Realm::initialize` **全部内建初始化与 `ObjectTemplates::new` 完成后的最后一步**调用，给受看守对象打 `ObjectFlags::WATCHED`（及同步 `ShapeFlags::WATCHED`）：
    - `Object.prototype`、`Array.prototype`、`Array` 构造函数、`ArrayIteratorPrototype`、`TypedArray.prototype`、`RegExp.prototype`、`String.prototype`、`StringIteratorPrototype`、`Map.prototype`、`MapIteratorPrototype`、`Set.prototype`、`SetIteratorPrototype`、`Promise` 构造函数、`Promise.prototype`；
  - `notify_watched_mutation(obj_cell: CellPtr, mutation: WatchedMutation, context: &Context)`（`Property(key)` / `Index` / `Prototype` / `Elements`）按对象与变更精准置对应 `ProtectorCell.intact = 0`（不可逆）。
- **封堵全部 8 处绕过内部方法的直接写旁路**：
  - `vm/opcode/define/own_property.rs`、`vm/opcode/set/property.rs`（`set_new_own_property`、`cached_set`、密集写 `SetPropertyByValue`）、`vm/inline_cache/add.rs`、`vm/opcode/push/array.rs`、`builtins/array/mod.rs`（`push_dense`/`fill_dense`/`shift`）、`vm/jit/helpers.rs`（`jit_set_property`/`jit_set_element`/`append_element`）：热路径单次检查 `flags.intersects(IS_PROTOTYPE | WATCHED)`（1 条位测试）→ 命中即回退慢路径，确保绝不漏掉原型级联失效或 `WATCHED` 改已有数据槽（如 `RegExp.prototype.exec = fn`、`Array.prototype[0] = 1`、`Array[Symbol.species]` 改 getter）。

### 3. 堆内变长开放寻址 `NameDictionaryCell`（`object/dictionary.rs`, `object/cell.rs`, `object/guard.rs`, `object/shape/v2.rs`）
- **`boa/core/engine/src/object/dictionary.rs`**（新增，~340 行）：
  - `#[repr(C)] NameDictionaryHeader { header: CellHeader, bucket_cap: u32, entry_cap: u32, len: Cell<u32>, live_count: Cell<u32>, version: Cell<u32> }` + 开放寻址桶 `[Cell<u32>; bucket_cap]`（`EMPTY = u32::MAX`, `TOMBSTONE = u32::MAX - 1`）+ 有序条目 `[NameDictEntry; entry_cap]`（`key: DictKey`, `value: TracedValue`, `hash: u32`, `attributes: Cell<u32>`，其中 `hash` 基于字符串内容 / Symbol 稳定哈希，**绝不用裸指针地址**，100% 免疫 moving GC！）；
  - `NAME_DICTIONARY_CELL_KIND`（`SizeRule::Dynamic`、`trace` 仅扫存活条目 `TracedValue`、`finalize` 释放存活条目 `key` 与 `value` 外部 RC 叶子，墓碑槽清空绝不双释放）；
  - 负载因子 `>= 75%` 或 `len == entry_cap` 触发 `rehash_in`（`TempRoot` 护旧表，压缩墓碑、保持插入序）；`keys()` 严格先 String 后 Symbol 按插入序；写入对象值自动调 `mark_dirty_cell(dict_cell)`；
  - 彻底删除过渡态 `DictProperties` / `DictPropertiesInner` / `DictEntry`。
- **`object/shape/v2.rs` & `object/guard.rs`**：
  - `ShapeCell` 新增 `proto_info: Cell<RawValue>`（纳入 `trace_shape_cell` 与写屏障）与子转换计数（单 shape 分叉 > 64 触发字典模式；同时落地 4 条完整切换规则：非尾删 / 属性数 > 1020 / 单 shape 转换数 > 64 / 非原型对象 `Data ↔ Accessor`；尾删则安全回退 `parent` 并清空该槽位！）；
  - 保持原型对象不轻易退化共享树污染：原型增删改属性与原型切换一律触发 `invalidate_prototype_chain`（即便已切字典也保留 `IS_PROTOTYPE` / `PROTOTYPE_SHAPE` 与 `proto_info`）。

### 4. 2-cmp 新 `InlineCache` / `AddCache` / `ForInIterator` 与 5 处快路径接 Protector
- **`vm/inline_cache/{mod.rs,add.rs}` & `object/internal_methods/mod.rs`**：
  - `InlineCache` 升级为 2-cmp（`receiver_shape == cached` + `proto_validity.is_valid()`）+ `holder: Option<WeakSlot>`（支持任意深度原型链，移除 `set_not_cacheable_if_already_prototype()` 1 层限制；`for_set` 拒绝 `IS_PROTOTYPE | WATCHED`）；
  - `AddCache` 升级为 2-cmp（`from` + `to` + `proto_validity` + `location`），彻底删除旧 `Stamp` / `chain_of` / `chain_holds`；拒绝 `DICTIONARY | PROTOTYPE_SHAPE | WATCHED`；
  - `InlineCache` / `AddCache` 所有 `WeakSlot` 均在 `Trace` 中调用 `note_weak_container()` + `visit_weak_slot`。
- **5 处快路径换接 Protector / ValidityCell（净删 ~200+ 行旧手工校验！）**：
  - `builtins/regexp/mod.rs`：删除 `PROTO_SLOTS` 等手工原型槽检查，`proto_is_untouched` 改查 `context.protectors().regexp_exec_intact()`（配合验证 receiver 原型为当前 Realm `RegExp.prototype`）；
  - `builtins/iterable/entry_destructuring.rs`：简化为检查 `context.protectors().array_iterator_intact()` + 校验接收者原型；
  - `builtins/array/{fast.rs,mod.rs}`：接入 `NoElements` 与 `ArraySpecies` protector（配合检查当前 Realm `Array.prototype`）；
  - `builtins/typed_array/object.rs` & `vm/jit/typed_length.rs`：接入 `TypedArrayLength` protector；
  - `builtins/object/for_in_iterator.rs`：`FastState` 升级为 `receiver_shape` + `proto_validity` 2-cmp。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_wintertc --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve-electron --test jit --features jit --offline -- -D warnings`。
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_engine --features jit --lib` 默认与真·炼狱 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 全绿（含新增原型级联/环防呆/`WATCHED` 改值/`Array.prototype[0] = 1`/跨 Realm 隔离/`NameDictionaryCell` rehash+moving GC 专项单测）；
  - `verve`、`verve-dom`、`verve-electron`（含 `tests/jit.rs`）、`verve-napi` 全绿；
  - `scripts/test262-diff.sh` 在 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 下覆盖 `test/built-ins/Object`、`test/built-ins/Array`、`test/built-ins/RegExp`、`test/built-ins/TypedArray`、`test/language/statements/for-in` 0 差异 0 panic。

## 状态

已完成（非测试净增 `+1,173` 行、宿主业务源码 0 修改；`style: ok`、`boa_engine --features jit --lib` 默认 1,401/1,401 与真·炼狱 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 1,395/1,395 一次全绿、`verve` 108/108、`verve-dom` 94/94、`verve-electron` 231/231 + `tests/jit.rs` 3/3、`verve-napi` 2/2；`test262-diff.sh` 5 套（`Object`/`Array`/`RegExp`/`TypedArray`/`for-in`）在 `BOA_HEAP_VERIFY=1 BOA_GC_MOVE_ALL=1 BOA_GC_ZEAL=full:256` 下全部 0 差异 0 panic）。
