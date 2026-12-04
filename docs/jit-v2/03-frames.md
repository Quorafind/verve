# 03 函数、上下文、帧、调用约定与 T0

## 现状

`CallFrame` 放在 `Vec<CallFrame>` 里，寄存器放在 `Vec<JsValue>` 里，环境是 `Gc` 对象。调用要经过：

1. `function_call`
2. `push_frame`
3. 解释器循环
4. `handle_return`

P84 把能借的句柄都借过来以后，一次编译过的调用仍要 65 ns。解释器每条指令前还要检查一次 `vm.jit.pending`。

## SharedFunctionInfo 与 FunctionObject

同一个函数字面量产生的所有闭包共享一个 SFI，SFI 是内部单元：

```rust
#[repr(C)]
pub struct SharedFunctionInfo {
    header: CellHeader,
    name: Member<Value>,
    length: u16,
    formal_count: u16,
    kind: FunctionKind,                  // Normal | Arrow | Method | ClassConstructor(Base|Derived) | Generator | Async | AsyncGenerator
    flags: SfiFlags,                     // STRICT | USES_THIS | USES_ARGUMENTS | HAS_REST | NEEDS_FUNCTION_CONTEXT | SELF_HOSTED | HAS_SIMPLE_PARAMETERS ...
    scope_info: Member<ScopeInfo>,       // context slot count and names (debugging, eval)
    bytecode: Member<BytecodeArray>,     // null until compiled (lazy compilation, as today)
    feedback_metadata: Member<FeedbackMetadata>,
    source: SourceRange,
    expected_properties: u16,            // for slack tracking
    tier: Cell<TierState>,               // per SFI: Interpreted | Baseline | Optimized | ...
    baseline_code: Member<CodeCell>,     // T1 code, shared by every closure
    counters: SfiCounters,               // deopt count, opt attempts, back-off
}

#[repr(C)]
pub struct FunctionObject {
    header: ObjectHeader,
    sfi: Member<SharedFunctionInfo>,
    context: Member<ContextCell>,
    feedback_cell: Member<FeedbackCell>, // holds the FeedbackVector, shared by closures made at one site
    entry: Cell<CodeEntry>,              // the machine entry: interpreter trampoline, T1 or T2
    initial_shape: Member<Shape>,        // constructors, lazily
    home_object: Member<Object>,         // methods using `super`
}
```

- **升层就是换 `entry`**。一次调用总是“读 `entry`，跳过去”，不需要分支判断当前是哪一层。
- **反馈向量放在 `FeedbackCell` 里**，同一个创建站点产生的闭包共用一个。所以 `map(x => …)` 这种每次都新建的箭头函数，也能积累反馈。
- **内建函数**是 `InstanceType::Builtin`，带一个 `BuiltinId`。`BuiltinId` 决定原生入口和 intrinsic 编号（[07-runtime-extras.md](07-runtime-extras.md#原生调用-abi)）。

## Context（闭包环境）

```rust
#[repr(C)]
pub struct ContextCell {
    header: CellHeader,
    parent: Member<ContextCell>,
    scope_info: Member<ScopeInfo>,
    slots: [Cell<RawValue>],             // dynamically sized
}
```

- bytecompiler 的作用域分析（Boa 已有）决定哪些绑定会被闭包捕获。**只有被捕获的绑定才放进 context**，其他绑定都是寄存器。
- 新的操作码：
  - 函数级：`CreateFunctionContext { slots }`
  - 块级：`CreateBlockContext { scope_info }`
  - 进出：`PushContext`、`PopContext`
  - 读写：`LdaContextSlot { depth, index }`、`StaContextSlot { depth, index }`
- **TDZ**：槽和寄存器初始化为 `RawValue::HOLE`，读的时候配一条 `ThrowIfHole`。T2 能证明已经初始化时，可以删掉这条检查。
- **`with` 和非严格模式的直接 `eval`**：受影响的作用域保留现有的动态查找路径（`GetName` 一族的慢路径）。这类函数不进 T2。
- P69 修的“类构造函数总是建函数环境”问题，在这里自然消失：没有被捕获的绑定，就不建 context。

## JS 栈与帧

### JS 栈

```rust
pub struct JsStack {
    base: NonNull<RawValue>,
    limit: NonNull<RawValue>,
    top: Cell<NonNull<RawValue>>,
}
```

- 一段预留的连续虚拟内存（默认 8 MiB，可配置），末端有保护页。Windows 用 `VirtualAlloc` 先保留再按需提交，其他平台用 `mmap`。这段内存**不会搬家**，所以 JIT 拿到帧指针后不用在每次 helper 调用后重新读一遍（今天 `docs/jit.md` 里写的“栈可能移动”的问题消失了）。
- 只有 T0 和 T1 的帧放在这里。T2 的帧在原生栈上（[06-optimizer.md](06-optimizer.md)）。

### 帧布局

所有偏移都在 `boa_jit_abi` 里，以字（8 字节）为单位，相对于帧指针 `fp`：

```
 fp - 1 - argc     ... args[argc-1]
 fp - 2            args[0]
 fp - 1            this
 fp + 0  FrameHeader {
           caller_fp:   *const RawValue (the caller's fp; null at an entry frame)
           return_pc:   u32 bytecode offset in the caller to resume at (T0) | 0 when the caller is native
           argc:        u32
           function:    RawValue (FunctionObject)
           context:     RawValue (ContextCell)
           new_target:  RawValue (undefined when not a construct call)
           feedback:    RawValue (FeedbackVector)
           bytecode:    RawValue (BytecodeArray)
           pc:          u32 current bytecode offset (written before anything that can throw, GC or call)
           flags:       u32 (CONSTRUCT | ENTRY | BASELINE ...)
         }
 fp + H            registers[0 .. register_count]
```

- GC 沿 `caller_fp` 链遍历帧。每一帧扫描帧头里类型为 `RawValue` 的字段、参数区和寄存器区，并原地更新指针。整数字段不会被当成值。
- **`argc` 小于形参个数时**，由被调用方的序言用 `undefined` 补齐。补齐后，参数区的实际长度是 `max(argc, formal_count)`。多余的实参留在原地，供 `arguments` 和剩余参数读取。
- **生成器和异步函数**：挂起时，把寄存器、`pc` 和 `context` 拷进生成器对象（`registers: Member<FixedArray>`），然后弹出帧；恢复时重新压帧，把内容拷回去。

### 帧视图

所有对 JS 栈的读写都经过 `FrameView`，它是 `unsafe` 集中的地方：

```rust
pub(crate) struct FrameView<'f> { fp: NonNull<RawValue>, _f: PhantomData<&'f JsStack> }
impl FrameView<'_> {
    pub fn reg<'g>(&self, r: Reg, no_gc: NoGc<'g>) -> Value<'g>;
    pub fn set_reg(&self, r: Reg, v: Value<'_>);
    pub fn arg<'g>(&self, i: u32, no_gc: NoGc<'g>) -> Value<'g>;
    pub fn header(&self) -> &FrameHeader;
}
```

寄存器下标在字节码加载时已经由校验器检查过（下文），所以 `reg` 不用每次再做边界检查。

## 调用约定

### JS 调用 JS（T0、T1、T2 共用）

1. **调用方**：在自己的寄存器里算好被调用的函数、`this` 和参数，然后在 JS 栈顶依次写入 `args`、`this` 和帧头的前半部分（`caller_fp`、`return_pc`、`argc`、`function`、`new_target`）。参数如果正好是调用方寄存器区末尾的一段连续寄存器，以后可以让新帧直接覆盖那一段，省掉复制。第一版先复制。
2. **被调用方的入口**：读 `function.entry` 跳转过去。
   - **解释器跳板**：T0 循环直接在同一个 Rust 调用里接着执行新帧，没有 Rust 递归。
   - **T1/T2 入口**：执行机器码。
3. **序言**依次做这些事：
   1. 检查 JS 栈限和原生栈限；
   2. 补齐参数；
   3. 写帧头的后半部分（`context`、`feedback`、`bytecode`）；
   4. 把寄存器清成 `undefined`；
   5. 按需创建 context、`arguments` 和剩余参数。
4. **返回值**放在约定的返回寄存器里（T0 中是 `Context` 里的一个字段）。返回时把 `top` 恢复到参数区之前，`fp` 恢复为 `caller_fp`。

### 跨层的嵌套规则

- T0 调用 T0：在同一个 Rust 循环里完成，不递归。
- T0 调用 JIT 函数：原生调用 JIT 入口（经过跳板），返回后循环继续。
- JIT 代码调用 T0 函数：调用“解释器入口跳板”。跳板启动一个嵌套的 T0 循环，执行这个被调函数以及它的解释执行的被调函数，直到它返回。
- 嵌套深度受 JS 递归上限和原生栈限约束，限值和报错方式与今天相同（`Maximum call stack size exceeded`）。原生栈的余量要能容纳所有可能的嵌套，JS 线程的栈大小在 `verve` 里配置。

### 异常

- **T0**：抛出时在当前帧的处理器表里查当前 `pc`。查到就跳到处理器；查不到就弹出这一帧，到调用方继续查。
- **T1**：运行时调用返回 `Status::Exception` 之后，先按帧头里的 `pc` 查处理器表：有处理器，就跳到 T1 中对应的机器地址（用 T1 的 `pc` → 机器码映射）；没有，就弹出这一帧，把 `Exception` 返回给调用方。
- **T2**：被调用的函数抛出异常，而当前字节码范围里有处理器时，T2 在这个调用点**惰性 deopt**，把帧交还 T0，由 T0 跳到处理器。第一版 T2 不直接在机器码里处理 catch。
- 原生 Rust 栈不会被 unwind 穿过；panic 规则同 [rust-rules.md](rust-rules.md#4-错误与异常)。

## 字节码 v2

bytecompiler 保留 Boa 的结构，改的是指令集：

| 变化 | 内容 |
|---|---|
| 反馈槽 | 每个带 IC 或带类型反馈的指令都多一个 `FeedbackSlot` 操作数，槽的种类登记在 `FeedbackMetadata` 里 |
| 调用 | `Call { dst, callee, this, args: RegRange, slot }`、`CallProperty`、`CallUndefinedReceiver`、`Construct { dst, callee, new_target, args, slot }`、`CallWithSpread`、`ConstructWithSpread`。删除值栈操作（`PushFromRegister`、`PopIntoRegister` 等），参数放在连续寄存器里 |
| context | 见上文 |
| 字面量 | `CreateObjectLiteral`、`InitInObjectSlot`、`CreateArrayLiteral`、`CreateClosure { dst, sfi, slot }` |
| 循环 | `JumpLoop { target, loop_depth, slot }` 扣减升层预算，同时是 OSR 的入口点 |
| 属性 | `GetNamed { dst, obj, key: Atom, slot }`、`SetNamed`、`DefineNamed`、`GetKeyed`、`SetKeyed`、`GetGlobal`、`SetGlobal`、`HasProperty`、`InstanceOf`，都带 IC 槽 |
| 运算 | `Add { dst, lhs, rhs, slot }` 等二元和比较运算带类型反馈槽 |
| 其他 | `ThrowIfHole`、`CallIntrinsic { id, args }`（只在自托管代码里出现） |

- **编码**：操作码一个字节；操作数按宽度前缀分为 1/2/4 字节三种（Boa 现有的方案）。
- **定义**：每条指令的操作数、名字、是否可能抛出、是否可能触发 GC、是否带反馈槽，写在一张表里，由宏生成解码器、T0 分发、T1 模板表和 `rt_<op>` 运行时函数表（[rust-rules.md](rust-rules.md#8-宏) 允许的用法）。
- **校验器**：`BytecodeArray` 加载时校验一次：
  - 跳转目标都落在指令起点；
  - 寄存器下标小于寄存器数；
  - 反馈槽下标在范围内，种类匹配；
  - 处理器表有序。

  校验通过后，T0、T1 和 T2 都不再重复这些检查。代码缓存（P62/P67）里读回来的字节码同样要过这一遍。

## T0 解释器

```rust
pub(crate) fn run(context: &mut Context, entry: FrameRef) -> JsResult<Value<'_>>;
```

- 一个循环，读操作码，`match` 分发到各个 `#[inline(always)] fn op_*`，每个处理函数放在 `vm/interp/` 下按主题划分的模块里。
- 处理函数的写法：
  1. 从 `FrameView` 读出操作数，得到 `Value<'g>`；
  2. 不触发 GC 的部分直接算；
  3. 需要调用可能触发 GC 的函数时，传寄存器编号或 `Local`，**不把 `Value<'g>` 带过调用**（借用检查器会拦住）；
  4. 调用返回后，从帧里重新读。
- 带 IC 的指令先查反馈槽里的 CacheIR stub（[04-feedback.md](04-feedback.md#t0-怎么执行-stub)），未命中时走通用路径，并调用 attach 逻辑。
- 二元运算和比较在每次执行时更新反馈槽里的类型位，只做一次 `OR`。
- **不再在每条指令前检查标志。** 只有 `JumpLoop` 和返回时扣减预算；预算用完时进入 `tiering_check`，同时检查中断（终止、GC 请求、调试器）。

### 升层预算

- 每个 `FeedbackVector` 有一个 `budget: Cell<i32>`。`JumpLoop` 按回跳的字节码长度扣减，返回时按函数长度扣减。
- 预算 ≤ 0 时进入 `tiering_check(context, frame)`：
  1. 把 `profiler_ticks` 加一；
  2. 决定要不要编 T1：通常第一次耗尽就编，T1 很便宜；
  3. 决定要不要排队编 T2：在 T1 中耗尽 N 次，且热点 IC 槽都已经初始化；
  4. 在 `JumpLoop` 上，根据循环深度决定要不要 OSR；
  5. 检查后台编好的 T2 代码能不能安装；
  6. 重置预算。
- 阈值和预算是 `TieringOptions` 里的常量，J0 之后用基准数据调整。`BOA_TIER` 等强制模式（[08-verification.md](08-verification.md)）绕过这套策略。
