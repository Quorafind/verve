# 04 反馈向量与 CacheIR

## 为什么用 CacheIR

今天每个 IC 有三份实现：

1. 解释器的 `InlineCache`（最多 4 个 shape）；
2. 编译代码的站点缓存（只记 1 个 shape）；
3. fast helper 里又一份判断。

三份都要证明自己和规范一致，`docs/jit.md` 的“风险”一节记了它们互相不一致时出过的问题。

v2 只用**一种表示**：每个 IC stub 是一小段线性的 CacheIR。attach 逻辑（决定生成什么 stub）只写一份，三层各自消费它：

- T0 解释执行 stub；
- T1 把 stub 编译成机器码；
- T2 把 stub 翻译成 MIR。

正确性只需要证明一次：**stub 里的守卫足以保证它的动作就是规范的结果。**

## 反馈向量

```rust
#[repr(C)]
pub struct FeedbackVector {
    header: CellHeader,
    sfi: Member<SharedFunctionInfo>,
    budget: Cell<i32>,
    profiler_ticks: Cell<u16>,
    invocation_count: Cell<u32>,
    flags: Cell<FeedbackFlags>,          // T2_QUEUED | T2_FAILED | NO_SPECULATION ...
    optimized: WeakMember<CodeCell>,     // installed T2 code, if any
    osr: WeakMember<CodeCell>,
    slots: [FeedbackSlotCell],           // kinds from the SFI's FeedbackMetadata
}
```

槽的种类在 `FeedbackMetadata` 里，由 bytecompiler 在生成字节码时登记：

| 种类 | 内容 | 谁写 |
|---|---|---|
| `BinaryOp` | 见过的操作数类型位：`Int32`、`Double`、`String`、`BigInt`、`Other`，以及 `Int32Overflowed` | T0、T1 每次执行时 `OR` 进去 |
| `Compare` | `Int32`、`Number`、`Atom`、`String`、`Symbol`、`Receiver`、`Nullish`、`Other` | 同上 |
| `Call` | 单态目标（`WeakMember<FunctionObject>`，或者只记 SFI：同一字面量的不同闭包）、调用次数、超态标记、`speculation_allowed` | 调用指令 |
| `Ic` | `IcState`，加上 stub 链 | IC 的 attach 逻辑 |
| `Literal` | 分配站点：字面量 shape、elements kind、是否预晋升到 old | 字面量指令 |
| `ForIn` | 枚举缓存的 shape 和键数组 | `for-in` |
| `TypeOf` | 见过的结果种类 | `typeof` |

```rust
pub enum IcState { Uninitialized, Monomorphic, Polymorphic, Megamorphic }
```

- 一条 stub 链最多 4 个 stub。超过 4 个，或者 attach 失败太多次，就转成 `Megamorphic`，改走全局的超态缓存。
- 反馈可能被 T2 用来投机，所以**只能单调变化**：类型位只增不减，`IcState` 不回退，只有 deopt 太多时才把整个反馈向量重置（并记下原因）。

## CacheIR

### 操作数与写入器

```rust
pub struct ValueId(u16);  pub struct ObjId(u16);  pub struct Int32Id(u16);
pub struct NumberId(u16); pub struct StrId(u16);  pub struct SymId(u16);  pub struct BoolId(u16);
pub struct FieldIdx(u16);              // index into the stub's data area

pub struct CacheIrWriter { ops: Vec<u8>, fields: Vec<StubField>, next_operand: u16 }
impl CacheIrWriter {
    pub fn guard_to_object(&mut self, v: ValueId) -> ObjId;
    pub fn guard_shape(&mut self, obj: ObjId, shape: Gc<'_, Shape>);
    pub fn load_fixed_slot(&mut self, obj: ObjId, offset: u16) -> ValueId;
    // ...
}
```

- 写入器的方法以带类型的操作数为输入和输出。例如 `guard_to_object` 才能产生 `ObjId`，而 `load_fixed_slot` 只接受 `ObjId`。所以“在没检查是不是对象的值上读槽位”这种 stub 根本写不出来。
- **常量不放进操作字节流**。shape、槽位偏移、函数、atom 都放在 `fields` 里，每项是 `StubField::Shape | Offset | Function | Atom | Cell | Int`。这样两个站点只要操作字节相同，就能共享 T1 编出的机器码，各自只是数据区不同。
- 操作字节的编码：操作码一个字节，后面跟操作数编号和 `FieldIdx`。解码器和写入器由同一张定义表用宏生成。

### 操作（第一批）

| 类别 | 操作 |
|---|---|
| 守卫：类型 | `GuardToObject`、`GuardIsInt32`、`GuardIsNumber`、`GuardIsString`、`GuardIsSymbol`、`GuardIsNullOrUndefined`、`GuardIsBoolean` |
| 守卫：结构 | `GuardShape`、`GuardInstanceType`、`GuardProto`、`GuardValidity`、`GuardProtector`、`GuardFunctionIs`、`GuardSfiIs`、`GuardElementsKind`、`GuardNotDetached` |
| 守卫：值 | `GuardIndexInBounds`、`GuardNotHole`、`GuardSpecificAtom`、`GuardSpecificSymbol` |
| 读 | `LoadFixedSlot`、`LoadDynamicSlot`、`LoadDenseElement`、`LoadTypedElement(kind)`、`LoadArrayLength`、`LoadTypedLength`、`LoadStringLength`、`LoadStringCharCode`、`LoadPrototype`、`LoadConstant`、`LoadUndefined` |
| 写 | `StoreFixedSlot`、`StoreDynamicSlot`、`AddSlotAndChangeShape`（可能扩容对象外槽位数组）、`StoreDenseElement { append_ok }`、`StoreTypedElement(kind)`、`SetArrayLength` |
| 调用 | `CallScriptedGetter`、`CallNativeGetter`、`CallScriptedSetter`、`CallNativeSetter`、`CallScripted`、`CallNative`、`CallBound` |
| 运算 | `Int32Add/Sub/Mul/Div/Mod`（溢出就是守卫失败）、`Int32BitOp`、`Int32Shift`、`DoubleAdd/Sub/Mul/Div/Mod`、`Int32ToDouble`、`CompareInt32`、`CompareDouble`、`CompareAtoms`、`CompareStrings`、`CompareObjectIdentity`、`ConcatStrings` |
| 结束 | `ReturnValue(ValueId)`、`ReturnBool(BoolId)`、`ReturnUndefined` |

写操作是否需要写屏障，由 T1 编译和 T2 降级时根据操作数自动加上，CacheIR 里不显式写屏障。

### attach 逻辑

每种 IC 一个模块，模块里有一个入口函数，按顺序尝试几种策略，第一个成功的就生成 stub：

```rust
pub(crate) enum Attach { Attached, NotAttached, Megamorphic }

pub(crate) fn attach_get_named(context: &Context, no_gc: NoGc<'_>, receiver: Value<'_>,
                               key: PropertyKey, w: &mut CacheIrWriter) -> Attach {
    // order: own data slot → prototype data slot (validity cell) → scripted getter → native getter
    //        → array/typed-array/string length → module namespace → primitive wrapper prototypes
}
```

需要的 IC 种类：

- 属性：`GetNamed`、`SetNamed`、`DefineNamed`、`GetKeyed`、`SetKeyed`、`HasProperty`
- 全局：`GetGlobal`、`SetGlobal`（全局对象是字典模式，单独用一种属性单元缓存）
- 运算：`BinaryArith`、`Compare`、`ToBool`、`TypeOf`
- 对象：`InstanceOf`、`GetIterator`、`IteratorNext`
- 调用：`Call`、`Construct`

每种都有自己的 `attach_*`。

**attach 的正确性规则**：

1. **先求值，后记录。** 慢路径按规范算出结果之后，才根据这次查找走过的路径生成 stub。如果慢路径途中运行过用户代码（比如 getter），生成 stub 前要重新做一次不触发 GC 的查找，确认结论没变，不一致就不生成。这条规则沿用 `docs/jit.md` 里“缓存条目在建立时校验”的做法。
2. **守卫要充分。** stub 的动作只能依赖守卫保证过的事实：
   - shape 保证了接收者自有属性的布局和它的原型；
   - validity cell 保证了原型链；
   - protector 保证了内建是原装的；
   - typed array 的分离和越界每次都要实际读字段检查。
3. **不缓存会被超出守卫范围的写入改变的结果。** 例如 typed array 的长度（缓冲区可能被分离）不缓存，每次都读。

### T0 怎么执行 stub

- 一个 CacheIR 解释器：`fn run_stub(stub, operands, context) -> StubOutcome { Hit(Value), Miss }`。它按顺序执行每个操作，任何一个守卫失败就返回 `Miss`，然后试链上的下一个 stub。全部 miss 时走通用路径并调用 attach。
- 最常见的几种模式在 attach 时额外算出一个 `FastStub` 枚举，T0 先试这个，不用逐条解释：
  - 自有对象内槽位
  - 自有对象外槽位
  - 原型上的槽位加 validity cell
  - 稠密数组元素
  - 数组 `length`
- 带调用的 stub（getter、setter、`Call`）在 T0 里先执行守卫，然后按正常的 JS 调用压帧。

### T1 怎么用 stub

- **按 `(IC 种类, 操作字节)` 编译一次**，结果缓存在 `Context` 的 stub 代码表里，所有站点共享。
- stub 机器码的调用约定：
  - 输入：操作数在固定寄存器，stub 数据区指针在一个固定寄存器；
  - 命中：返回值在返回寄存器；
  - 未命中：跳到链上的下一个 stub，链尾是 fallback。
- **fallback** 是 Rust 的 `ic_miss_<kind>`：走通用路径，attach 新的 stub，再把新 stub 挂到槽里。
- T1 的 IC 站点只做一件事：从反馈槽读出链头 stub，然后调用它。

### T2 怎么用 stub

把站点上的 stub 链翻译成 MIR（[06-optimizer.md](06-optimizer.md#cacheir-翻译)）：

- 单态：一串守卫，后面跟动作。
- 多态：按 shape 分派到各分支，最后合并。

每个守卫都带上这个站点的 frame state。T2 不重新推导 IC 的正确性，它信任 stub 的守卫。

## 超态缓存

- 每个 `Context` 一张固定大小的哈希表，键是 `(shape.id, key atom)`，值是 `(持有者类别, 槽位位置, 属性细节)`。只缓存数据属性。
- 用 `shape.id` 而不用地址做键，所以对象移动不影响它。每次 full GC 都清空这张表，这样死掉的 shape 不会留在表里。
- 超态 stub 只有一条操作 `MegamorphicLoad`/`MegamorphicStore`。T0 和 T1 直接查表，T2 生成一次运行时调用。

## 和今天的代码怎么对应

| 今天 | v2 |
|---|---|
| `vm/inline_cache` 的 `InlineCache`（4 个 shape）、`AddCache` | 反馈槽加 CacheIR stub 链；`AddSlotAndChangeShape` |
| 编译代码的站点缓存加“回收次数” | 不需要了：shape 是堆单元，stub 数据区引用它们（弱引用，GC 时清掉失效的 stub） |
| `typed_length.rs` 的三层守卫 | `GuardProtector(TypedArrayLength)` 加 `LoadTypedLength` |
| P70/P82 的迭代器快路径 | `GetIterator`/`IteratorNext` IC，加上对应的 protector |
| P81 的“遇到过 typed array 才编 typed 路径” | 由反馈自然决定：stub 里有 `LoadTypedElement` 才编 |
