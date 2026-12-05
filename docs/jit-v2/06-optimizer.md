# 06 T2 优化编译器（`boa_mir` 与引擎侧）

## 范围

T2 编译的条件：函数热，反馈稳定，函数里没有 `with`，也没有非严格模式的直接 `eval`。

第一版不编译生成器和异步函数，这两类留在 T1；以后再加，需要先设计“挂起点的 frame state”。

`try`/`catch` 可以出现在 T2 函数里：catch 时不在机器码里处理，而是在抛出点做惰性 deopt（[03-frames.md](03-frames.md#异常)）。

## 流程

```
主线程                                   后台线程（boa_mir，拿不到堆）
tiering_check 决定编 T2
  └─ build_snapshot(sfi, feedback) ──► Snapshot（Send）
                                          ├─ build_graph（含内联、CacheIR 翻译）
                                          ├─ passes
                                          ├─ lower_to_clif → Cranelift 编译
                                          └─ CompiledFunction（机器码 + 各种表，Send）
install(result) ◄───────────────────────┘
  ├─ 校验依赖仍然成立（按纪元）
  ├─ 建 CodeCell、登记依赖
  └─ function.entry / feedback.optimized 指向新代码
```

- 后台线程只有一个，任务排成一个队列，每个任务都有取消标志。主线程在每次 `tiering_check` 时查看有没有完成的结果，有就安装。
- `BOA_T2_SYNC=1` 在主线程上同步编译，供测试使用，结果必须和后台编译完全一样。

## 快照

快照是主线程拍下的一份纯数据，里面没有任何 `Gc`、`Local`、`Global`：

```rust
pub struct Snapshot {
    pub root: FunctionSnap,
    pub functions: Vec<FunctionSnap>,     // inlining candidates, reachable from call feedback
    pub shapes: Vec<ShapeSnap>,
    pub constants: Vec<ConstSnap>,        // atoms, numbers, known objects
    pub heap_refs: u32,                   // count of HeapRef ids handed out
    pub epochs: DependencyEpochs,         // validity cells / protectors / shapes read, with their state
    pub layout: &'static TargetLayout,    // from boa_jit_abi
}
pub struct HeapRef(u32);                  // index into a Vec<Global<Value>> the main thread keeps for this job
pub struct FunctionSnap { pub sfi: HeapRef, pub bytecode: Box<[u8]>, pub handlers: Box<[HandlerSnap]>,
                          pub feedback: Box<[SlotSnap]>, pub register_count: u16, pub formal_count: u16, pub flags: SfiFlags }
pub struct ShapeSnap { pub id: u32, pub r#ref: HeapRef, pub instance_type: InstanceType, pub inobject_start: u16,
                       pub properties: Box<[(AtomId, PropertyDetails)]>, pub prototype: Option<HeapRef>, pub stable: bool }
pub enum SlotSnap { BinaryOp(TypeBits), Compare(CompareBits), Call(CallSnap), Ic(IcSnap), Literal(SiteSnap), Other }
pub struct IcSnap { pub state: IcState, pub stubs: Box<[StubSnap]> }   // CacheIR bytes + resolved fields
```

- **主线程保留对象**：主线程为这次任务保留一个 `Vec<Global<Value>>`，`HeapRef` 是它的下标。这些对象在编译期间保持存活；对象被移动时，`Global` 会被更新。
- **生成代码不直接嵌地址**：代码需要的堆对象放进 `CodeCell` 的常量池，代码从常量池里读，所以对象移动不影响已编好的代码。
- **反馈可能已经变了**：快照拍下之后，主线程还在继续跑，反馈可能又变化了。这没关系：T2 投机的依据是快照里的反馈，投机错了就 deopt。会让代码直接出错的变化（validity cell 失效、protector 失效、shape 不再稳定），由安装时按纪元做的校验拦住，见“依赖与失效”。
- **内联候选的范围**：从根函数的单态调用反馈开始，递归收集。限制为：
  - 深度 ≤ 4；
  - 每个被内联的函数字节码 ≤ 400 字节；
  - 总共 ≤ 3000 字节。

  三个都是可调常量。

## MIR

```rust
pub struct Func {
    pub blocks: IndexVec<BlockId, Block>,
    pub insts: IndexVec<InstId, Inst>,
    pub frame_states: IndexVec<FsId, FrameState>,
    pub entry: BlockId,
    pub osr_entry: Option<(BlockId, u32)>,          // (block, bytecode offset of the loop header)
}
pub struct Block { pub params: Vec<ValueId>, pub insts: Vec<InstId>, pub term: Terminator }
pub struct Inst  { pub op: Op, pub result: Option<ValueId>, pub fs: Option<FsId> }
pub struct ValueData { pub repr: Repr, pub ty: TypeSet, pub def: Def }   // Def::Inst(InstId) | Def::Param(BlockId, u16)

pub enum Repr { Tagged, Int32, Float64, Bool, Word }
pub struct TypeSet(u16);   // bits: Undefined Null Bool Int32 Double String Symbol BigInt Object Hole
```

- **SSA 用块参数**，不用 phi 指令：跳转时把实参传给目标块。
- **`Op` 是一个 enum**，按类别分组：
  - 常量与参数：`Const(ConstVal)`、`Param(u16)`、`LoadFrameReg(Reg)`（仅 OSR 入口）
  - 守卫：`GuardShape`、`GuardInt32`、`GuardNumber`、`GuardString`、`GuardObject`、`GuardBounds`、`GuardNotHole`、`GuardFunction`、`GuardValidity`、`GuardProtector`。每个守卫都必须带 `fs`。
  - 表示转换：`UnboxInt32`、`UnboxFloat64`、`BoxInt32`、`BoxFloat64`、`Int32ToFloat64`、`TruncateToInt32`
  - 算术：`AddI32 { overflow: OnOverflow::Deopt | OnOverflow::Wrap }`、`AddF64`……；比较：`CmpI32`、`CmpF64`、`CmpTaggedIdentity`
  - 内存：`LoadField { obj, offset, repr }`、`StoreField { obj, offset, value, barrier }`、`LoadElement`、`StoreElement`、`LoadTypedElement(kind)`、`StoreTypedElement(kind)`、`Allocate { shape, words }`
  - 调用：`CallJs { target: CallTarget, args, fs }`、`CallRuntime { f: RuntimeFn, args, fs }`、`CallNative { builtin, args, fs }`、`Intrinsic(IntrinsicOp)`
  - 控制在 `Terminator` 里：`Jump`、`Branch`、`Switch`、`Return`、`Deopt { fs, reason }`
- **每个 `Op` 都有 `effects()`**，返回 `Effects { reads: AliasSet, writes: AliasSet, can_gc: bool, can_throw: bool, can_deopt: bool }`。`AliasSet` 是位集合：
  - `FixedSlot`、`DynamicSlot`、`Elements`、`ArrayLength`、`TypedData`、`ContextSlot`、`Global`、`Any`
  - `FixedSlot` 和 `ContextSlot` 再按偏移细分。

  GVN、LICM 和转发只看 `effects()`，不认具体的 `Op`。

### Frame state

```rust
pub struct FrameState {
    pub function: FunctionRef,            // which (possibly inlined) function
    pub bytecode_offset: u32,             // resume here in T0/T1
    pub outer: Option<FsId>,              // the caller's state when inlined
    pub this: FsValue,
    pub args: Vec<FsValue>,
    pub registers: Vec<FsValue>,
    pub context: FsValue,
    pub after_call: Option<Reg>,          // lazy-deopt states: where the call's result goes
}
pub enum FsValue { Value(ValueId), Const(ConstVal), Materialize(AllocId), Undefined, OptimizedOut }
```

`Materialize` 指向逃逸分析标量替换掉的一次分配。deopt 时要把这个对象重新分配出来，并按描述填好字段。

## 构图

- **对字节码做抽象解释**：一个虚拟寄存器文件把每个字节码寄存器映射到一个 `ValueId`。
  - 每个跳转目标对应一个 MIR 块，入口处的寄存器映射作为块参数。
  - 循环头预先为循环里会被写的寄存器建好块参数，循环体建完后再补上回边传来的实参。
- **每条可能 deopt 或调用的字节码**，记下它执行**前**的 frame state。调用指令还要记一份执行**后**的 frame state（`after_call`），给惰性 deopt 用。
- **二元运算和比较**按反馈选择形式：
  - 只见过 `Int32`：`GuardInt32` 两个操作数，然后 `AddI32 { overflow: Deopt }`；
  - 见过 `Double`：走 Float64；
  - 见过 `String`：调用拼接的运行时函数或 intrinsic；
  - 其余：通用的 `CallRuntime`。
- **调用**按调用反馈处理：
  - 单态，且目标是可内联的 JS 函数：内联。具体做法是插入 `GuardFunction`（同一字面量的闭包则用 `GuardSfi`，再把 context 作为参数），然后在当前图里递归构建被调函数，参数直接映射过去，被调函数的 frame state 以调用方的 frame state 为 `outer`。
  - 目标是带 intrinsic 的内建：插入守卫，然后生成 `Intrinsic`。
  - 多态（≤ 4 个目标）：按函数身份分派到各分支，每个分支可以单独内联，最后合并。
  - 其余：`CallJs`，目标未知。
- **context 槽**：如果闭包的 context 在当前图中已知（内联时就是这样），可以直接对槽做 `LoadField`/`StoreField`。

### CacheIR 翻译

- 把站点上 stub 链里的每个 stub 逐条翻译。
- 守卫变成 MIR 守卫，它的 `fs` 是这个站点执行前的状态；动作变成对应的 MIR 操作。
- 多态时，第一个守卫换成分支，不再是 deopt 出口：先依次比较各个 shape，最后一个仍不匹配才 deopt。
- 翻译完成后，结果值的类型就是 stub 动作的类型。例如 `LoadFixedSlot` 的结果类型，取自 shape 快照里这个字段的 `FieldRepr`。

## Pass（按顺序执行）

| 顺序 | pass | 内容 |
|---|---|---|
| 1 | 类型与表示 | 向前数据流计算每个值的 `TypeSet`。int32 运算的输入都是 Int32 时，结果选 `Repr::Int32`，数字运算选 `Float64`，其余选 `Tagged`。块参数取各个入边的并集。只在需要的地方插入装箱和拆箱 |
| 2 | GVN | 按支配树遍历，对纯操作和读操作做哈希合并。读操作只在两者之间没有写入相交 `AliasSet` 的操作时才合并。守卫也参与合并：被支配的同一守卫直接删掉 |
| 3 | LICM | 把循环不变的纯操作和读操作提到预头。**守卫**只有在支配循环回边（每次迭代都会执行）时才能外提；外提后，它的 `fs` 换成循环入口前的状态。理由：这个守卫在第一次迭代就会失败，提前在循环前 deopt，T0 会从循环开头重新执行，语义相同 |
| 4 | 范围分析 | 计算 int32 值的区间（从常量、`length`、比较分支推出来）。证明不会溢出的 `AddI32` 把 `overflow` 改成 `Wrap`；证明在界内的 `GuardBounds` 删掉 |
| 5 | 逃逸分析与标量替换 | `Allocate` 产生的对象，如果只被读写字段、只出现在 frame state 里，就不分配，字段换成 SSA 值，frame state 里的引用换成 `Materialize`。重点覆盖：迭代器结果、`arguments`、短命的字面量、被内联掉的闭包的 context |
| 6 | 转发与死写删除 | 在块内，用 `AliasSet` 把读转发成前面的写，删掉被覆盖的写 |
| 7 | DCE、常量折叠、分支折叠、合并块 | 常量折叠包括已知对象上的 `Const` 字段和已知 shape 的守卫（记为依赖） |

- 第 2 到 7 步可以按需要重复一轮，第一版跑一轮即可。
- 每个 pass 之后，debug 构建都跑 MIR 校验器（[08-verification.md](08-verification.md#校验器)）。

## 降级到 Cranelift

- **值**：`Tagged`、`Word` 用 `i64`，`Int32` 用 `i32`，`Float64` 用 `f64`，`Bool` 用 `i8`。
- **守卫**：`brif` 跳到这个守卫自己的 deopt 出口块。出口块做两件事：
  1. 把 frame state 里引用到的所有值存进 `JitContext` 的 deopt 缓冲区，按 frame state 的顺序依次写入 `i64`/`f64`，同时记下每个值的表示；
  2. 调用 `rt_deoptimize(jcx, deopt_id)`，这个调用不会返回到这里。

  这样 Cranelift 会正常分配寄存器，我们也不需要知道某个值此刻在哪个物理寄存器里。代价只在 deopt 时付。
- **调用与 safepoint**：每个 `CallJs`、`CallRuntime`、`CallNative` 都是 safepoint。对 `Tagged` 类型的值调用 `FunctionBuilder::declare_value_needs_stack_map`；`cranelift-frontend` 会在 safepoint 前把它们溢出到栈槽，并生成 user stack map。编译结果里，每个返回地址都对应一份 stack map，记下栈上哪些偏移是活着的引用。GC 扫描这些槽，对象移动时原地更新，调用返回后再从槽里重新读回（[01-heap.md](01-heap.md#根)）。
- **调用之后**，依次检查：
  1. 异常标志：置位时，当前字节码范围有处理器就走惰性 deopt 出口，没有就返回 `Exception`；
  2. 失效标志：`code.invalidated`，置位时走这个调用点的惰性 deopt 出口，frame state 用 `after_call`。

  检查失效只需要读一次加判断一次，不需要去改返回地址。
- **分配**：bump 快路径内联，失败时调用 `rt_alloc_slow`（这是 safepoint）。分配之后、下一个 safepoint 之前，必须把头字和所有字段写完。降级时把 `Allocate` 和紧随其后的初始化写放在一起，保证中间没有 safepoint。
- **写屏障**：`StoreField { barrier: true }` 内联快路径，慢路径是 `rt_write_barrier`。逃逸分析证明对象是刚分配的 young 对象时，屏障可以去掉。
- **常量**：堆对象从 `CodeCell` 的常量池读：常量池的基址通过 `JitContext` 加 `CodeCell` 指针算出来，下标在编译时确定。数字常量直接作为立即数。
- **入口**：普通入口的签名和 T1 相同，参数和 `this` 都在 JS 栈上，所以调用方不用关心被调用的是哪一层。T2 在原生栈上建自己的帧，但 JS 栈上仍为这次调用保留帧头。帧头里有 `function` 和 `pc`，栈追踪和 `error.stack` 都要用，而 `pc` 只在 safepoint 处写入。
- **栈追踪**：被内联的函数不会出现在 JS 栈上。生成 `error.stack` 时，遇到 T2 帧，就用当前 safepoint 的 frame state 链展开出内联的各层。这样输出和 T0 完全一致，并有测试核对。

## Deopt

### deoptimizer

`rt_deoptimize(jcx, deopt_id)` 用 Rust 实现，在 `vm/opt/deopt.rs`：

1. **定位**：从 `CodeCell` 的 deopt 表取出 `deopt_id` 对应的 frame state 链（外层在前）和缓冲区布局。
2. **把缓冲区登记为根**：后面的物化可能触发 GC。
3. **物化**：按 `Materialize` 描述分配对象并填字段，有嵌套时按依赖顺序；装箱 `Int32`/`Float64`。
4. **重建帧**：对链上每一层，在 JS 栈上建一个 T0 帧，包括参数、`this`、帧头和寄存器。最外层复用 T2 那次调用在 JS 栈上保留的帧头，内层的 `caller_fp` 逐层指向外层，`return_pc` 取外层 frame state 的 `bytecode_offset`。
5. **弹出原生帧**：T2 的原生帧通过出口跳板展开。T2 帧里不会有需要析构的 Rust 对象，这个“展开”只是恢复 `sp`。
6. **恢复执行**：在最内层帧的 `bytecode_offset` 继续。这个函数有 T1 代码时，经 `pc` 映射进入 T1，否则进入 T0。
7. **记账**：在 `SfiCounters` 里记一次 deopt 和原因，在反馈槽里记下失败的守卫种类（下文）。

### 防止 deopt 循环

- 同一个站点的同一种守卫失败两次以上，这个站点的反馈就标上“不要投机”，下次编译时生成通用操作。
- 一个函数 deopt 的总次数超过 N 次，就停止编译 T2，退避时间按指数增长；超过上限就永久停止，并在 `jit_stats` 里报告。

### 依赖与失效

`CodeCell` 记录一份 `Vec<Dependency>`：

```rust
pub enum Dependency {
    Validity(HeapRef),           // a ValidityCell
    Protector(ProtectorId),
    StableShape(HeapRef),        // no transition away from this shape
    FieldRepr(HeapRef, u32),     // shape, descriptor index
    FieldConst(HeapRef, u32),
    InitialShape(HeapRef),       // a constructor's initial shape (slack tracking completion)
}
```

- **登记**：每个被依赖的对象（cell、protector、shape）有一个 `DependentCode` 弱列表。安装代码时，把代码登记进这些列表。
- **触发**：依赖失效时，把列表里的每个代码标记为 `invalidated`，再把对应函数的 `entry` 改回 T1 或 T0。
- **正在栈上的 T2 帧**：控制流回到它们时，在调用点检查失效标志，然后惰性 deopt（见上文“降级到 Cranelift”）。依赖只可能在调用期间失效：T2 自己写原型对象时，写的是 `WATCHED` 或 `PROTOTYPE_SHAPE` 对象，这类写必然是运行时调用。所以“调用后检查”就足够了。
- **安装时的校验**：快照记下了读到的每个依赖当时的纪元（cell 有效、protector 完好、shape 稳定）。安装前逐个重新检查，有任何一个变了，就丢弃这次的编译结果，下次重新排队。

## OSR

- **进入**：T0 或 T1 在 `JumpLoop` 上决定 OSR 时，为这个循环头编一个 OSR 版本，这个函数没有在编的才编，编译结果缓存在 `feedback.osr` 里，按循环头的偏移区分。
- **入口块**：OSR 版本的入口块用 `LoadFrameReg` 读出循环头处活着的寄存器，按快照里的类型做守卫和拆箱（失败就 deopt 回原帧），然后跳进循环。
- **之后**：OSR 代码接管 JS 栈上的这一帧，函数返回时像普通 T2 代码一样返回。

## 后台编译

- **线程**：只有一个编译线程，在 `Context` 创建时按需启动，在 `Context` 销毁时取消剩余任务并 join。
- **输入输出**：
  - 输入：`Snapshot`
  - 输出：`CompiledFunction { code: Vec<u8>, deopt_table, safepoints, handlers, constants: Vec<HeapRef>, dependencies }`

  两者都是 `Send` 的，由 `boa_mir` 定义，不含任何引擎类型。
- `boa_mir` 的单元测试可以直接手写 `Snapshot` 和 `Func`，不需要引擎。所以 MIR、各个 pass 和降级可以在引擎集成之前开发和测试（[09-stages.md](09-stages.md)）。
