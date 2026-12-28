# 07 内建、字符串、正则与启动

## 原生调用 ABI

### 现状

调用一个原生函数要经过 `native_function_call`：shadow stack、切换 realm、把参数收集成切片。`Math.abs(i)` 一次约 99 ns。

### v2

内建函数按“签名”和“入口”分开：

```rust
/// What a builtin's author writes.
pub type BuiltinFn = for<'s> fn(&mut Context, &Scope<'s>, CallArgs<'_, 's>) -> JsResult<Local<'s, Value>>;

pub struct CallArgs<'f, 's> { frame: FrameView<'f>, argc: u32, _s: PhantomData<&'s ()> }
impl<'s> CallArgs<'_, 's> {
    pub fn this(&self) -> Local<'s, Value>;
    pub fn get(&self, i: usize) -> Local<'s, Value>;     // undefined past argc
    pub fn new_target(&self) -> Option<Local<'s, Object>>;
    pub fn len(&self) -> usize;
}
```

- **参数不复制**：`CallArgs` 直接指向 JS 栈上的参数区。参数区是 GC 根，对象移动时这些槽会被更新，所以 `get` 返回的 `Local` 可以直接指向槽本身，不用另占一个槽。
- **机器码入口是生成的**：每个内建有一个 `extern "C" fn thunk(jcx, fp, argc) -> Status`，由一个泛型函数 `builtin_thunk::<F>()` 单态化出来，不用手写。thunk 做的事：
  1. 建立作用域；
  2. 调用 `BuiltinFn`；
  3. 把 `JsResult` 转换成 `Status` 和返回值，异常放进 `JitContext`。
- **对 JIT 而言，内建也是一种 `FunctionObject`**，有自己的 `entry`。三层调用内建的方式和调用 JS 函数一样：写参数、读 `entry`、调用。只是内建不压完整的 JS 帧，只写一个“原生帧”标记，栈追踪靠它显示 `at Math.abs (native)`。
- **realm 切换**：只有当被调内建的 realm 和当前 realm 不同时才切换。P84 已经对同一 realm 跳过了切换，v2 保持这一点。
- **宿主函数**：verve 的 `NativeFunction` 闭包包装在 `BuiltinFn` 之上，宿主代码不用改。

## Intrinsic

```rust
#[repr(u16)]
pub enum Intrinsic {
    MathAbs, MathFloor, MathCeil, MathRound, MathTrunc, MathSqrt, MathMin, MathMax, MathImul, MathClz32, /* ... */
    ArrayPush, ArrayPop, ArrayIsArray,
    StringCharCodeAt, StringCharAt, StringCodePointAt,
    ObjectHasOwn, ObjectIs,
    FunctionCall, FunctionApply,
    MapGet, MapHas, MapSet, SetHas, SetAdd,
    TypedArraySubarray, /* ... */
}
```

- `BuiltinId` 到 `Intrinsic` 的映射写在内建定义表里。
- T2 遇到“调用目标是带 intrinsic 的内建”的单态调用时，先插入 `GuardFunction`，再把调用展开成内联的 MIR。例如：
  - `MathAbs` 对 int32 操作数展开成取绝对值，`i32::MIN` 时 deopt；
  - `ArrayPush` 对 packed 数组、且容量足够时，展开成写元素加改长度。
- 每个 intrinsic 只覆盖它的快路径；条件不满足时，仍然调用这个内建本身。
- T1 遇到这类调用时，CacheIR 的 `CallNative` 会直接调用 thunk，跳过通用的调用路径。

## 自托管内建

### 为什么

`closure` 测试的时间主要花在“原生代码回调 JS”上，大约 90 ns 一次。只要 `map`、`forEach` 是 Rust 写的，优化器就看不进去，回调永远是一次完整的调用。改用 JS 写，T2 就能把回调内联进循环，一个元素只要几纳秒。

### 做法

- 原设计将自托管源码放在 `boa_engine` 的 `builtins/selfhost/*.js` 下，按规范的步骤写。当前内建函数位于 [`crates/boa/core/builtins/`](../../crates/boa/core/builtins/)。
- **intrinsic 调用**：源码里写 `%ToObject(x)`、`%ToLength(x)`、`%IsCallable(f)`、`%ThrowTypeError(msgId)`、`%CreateDataProperty(o, k, v)` 这样的形式。
  - 自托管模式下的 parser 认这种语法，在普通代码里它是语法错误。
  - bytecompiler 把它们编译成 `CallIntrinsic`。
- **不受用户篡改影响**：自托管代码里所有可能被用户改掉的操作，都写成 intrinsic，例如 `%Call(f, thisArg, ...)`，不写 `f.call(...)`。规范里本来就可观察的操作照规范写，例如对 `length` 做 `[[Get]]`。
- **SFI 标记 `SELF_HOSTED`**：
  - 在栈追踪里显示为原生函数（和 Node 一致）；
  - 不暴露 `arguments.callee`；
  - `Function.prototype.toString` 返回 `function map() { [native code] }`。
- **编译时机**：realm 创建时编译，或者从启动快照加载。属于每个 realm，但字节码共享。
- **第一批**：
  - `Array.prototype` 上的 `map`、`filter`、`forEach`、`reduce`、`reduceRight`、`some`、`every`、`find`、`findIndex`、`findLast`、`findLastIndex`、`flatMap`
  - typed array 上对应的这些方法
- `sort` 的比较函数路径可以放在第二批，先测量再决定。
- **验收**：test262 中这些内建的目录，原 Rust 实现和自托管实现逐条对比，0 差异。

## 字符串与原子

字符串迁成堆单元，在 J9a 做，见 [01-heap.md](01-heap.md#值表示)。

```rust
pub enum StringRepr {           // the cell kind, chosen by the shape
    SeqLatin1,                  // inline bytes
    SeqUtf16,                   // inline u16
    Rope,                       // left, right, length, depth; flattened on demand
    Slice,                      // parent, start, length; for substrings of 13 code units or more
    External,                   // host-owned buffer (Arc<[u8]> / Arc<[u16]>), zero-copy from the host
}
```

- **头部缓存**：每个字符串单元的头部缓存哈希值和“是不是数组下标”。
- **原子**：`Context` 上有一张原子表，从字符串内容映射到原子单元，对原子是弱引用。属性键、标识符和字面量键都是原子，比较按指针。
- **短字符串缓存**：数字转字符串的缓存，单字符和两字符字符串的常量表。
- **`JsString` 兼容外观**：改为 `Global` 句柄，原有 API（`to_std_string`、迭代、`len`）都保持。宿主传进来的大字符串用 `External`，不复制。
- 现有的 rope 和字符串快路径（P71、P74、P83）要原样迁过去，它们的测试继续通过。

## 正则

- **现状**：`regress`（回溯解释器）。P64 之后 `tokenize` 仍是 Node 的 65×。
- **R1 编译器**：在引擎内自己写一个正则编译器，把正则 AST（可以复用 `regress` 的 parser，也可以自己写）编译成线性的正则字节码，同时做这些优化：
  - 字面量前缀、首字符集合预过滤；
  - 锚点优化；
  - 单字符的贪婪循环不入回溯栈；
  - Latin1 和 UTF-16 分别特化。

  然后用一个 Rust 写的回溯执行器执行。
- **R2 JIT**：用 `boa_masm` 把正则字节码编译成机器码，回溯栈是显式的。sticky 和 global 的 `lastIndex` 处理放在快路径里。
- **R3 内建快路径**：`replace`、`split`、`matchAll` 在 `RegExpExec` protector 完好时，不经过可观察的 `exec` 协议。
- 每一步都按 test262 的 `RegExp` 目录做差分验收。

## 启动快照

- **现状**：`verve run -e 0` 约 105 ms，主要花在建全局对象和内建上。
- **做法**：
  1. **构建时**：跑一遍 realm 初始化，包括自托管代码编译和所有内建对象，把堆序列化成一个快照文件。
     - 单元按空间连续排列，指针改写成“空间 + 偏移”；
     - 指向 Rust 的东西（内建的 `BuiltinId`、静态 `CellKind`、原生函数入口）改写成注册表下标。注册表在构建时由内建定义表生成，是一个 `static` 数组。
  2. **启动时**：把快照映射或复制进 `PermSpace` 和 old 空间，逐个重定位指针，跳过初始化。
- **前提**：
  - 堆能移动；
  - 根是显式的；
  - 内建初始化是确定性的，不读环境变量，不读时间，不依赖哈希种子。哈希种子在快照里固定，启动后不重新生成，由测试核对这一点。
- **verve 侧**：宿主模块（`node:*`、DOM 绑定）也可以分层进入快照，在 verve 的启动工作里单独立包。
- **验收**：启动时间写进 `docs/electron/perf.md`；快照启动和冷启动跑同一套测试，0 差异。
