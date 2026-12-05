# Rust 写法约束

JIT v2 的每个包都要遵守本文。仓库已有的规则仍然有效：[`docs/electron/style.md`](../electron/style.md) 规定了命名、文件结构、注释语言、规模上限（函数 80 行、新文件 1500 行、PR 净增约 1500 行），Boa 工作区的 lint 也照常检查。本文补充的是执行核心特有的东西。

## 0. 不移植别的引擎

- 不从 V8、SpiderMonkey、JavaScriptCore、Nova、Brimstone、QuickJS、Hermes 等引擎复制、翻译或“照着改写”源码，测试的期望值除外（见第 9 条）。
- 依据只有三样：本目录、ECMAScript 规范、现有 Boa 代码。本文没写清楚的，先在包的任务书里补设计，再写代码。
- 概念名可以借用（shape、validity cell、frame state、deopt），类型怎么组织由 Rust 决定。

## 1. 用类型表达不变量

| 要表达的 | 写法 |
|---|---|
| 各种编号（块、指令、寄存器、反馈槽、标签、运行时函数） | newtype：`BlockId(u32)`、`InstId(u32)`、`Reg(u16)`、`FeedbackSlot(u32)`、`Label(u32)`、`RuntimeFn`（enum）。不要裸 `u32`/`usize` 混着传 |
| 状态机（IC 状态、层级、elements kind、GC 阶段） | `enum`，`match` 写穷尽，不写 `_ =>` 兜底，新增的状态由编译器提醒 |
| 不能跨 GC 点的指针 | 带生命周期的 `Value<'g>` / `Gc<'g, T>`（[01-heap.md](01-heap.md#句柄)），由借用检查器挡住 |
| 能跨 GC 点的引用 | `Local<'s, T>`（作用域句柄）或 `Global<T>`（持久句柄） |
| 构造中途不能被看到的对象 | 分配 API 接收完整的初始值（`init: T`）或初始化闭包，不返回未初始化内存 |
| 类型正确的 IR | 构建器返回带类型的操作数，例如 CacheIR 的 `ObjId`、`Int32Id`，MIR 的 `ValueId` 加 `Repr`。错误组合在编译期不能写出来 |
| 位标志 | 小 enum 的集合用 `bitflags`（Boa 已有依赖），不用 `u32` 常量做位运算 |

## 2. 不模拟继承

- 堆对象不用 `Deref` 链去模拟“子类”，也不用 trait object 做多态。
- 写法：每种对象是一个 `#[repr(C)]` 结构，以 `ObjectHeader` 开头；种类由 shape 里的 `InstanceType` 标签决定。向下转型是 `Gc<'g, Object>::downcast::<ArrayObject>() -> Option<Gc<'g, ArrayObject>>`，按标签检查。
- 内部方法（`[[Get]]`、`[[DefineOwnProperty]]`……）用 `match instance_type` 分发。只有**宿主对象**（verve 的 DOM 等）通过 trait object（`dyn HostClass`）扩展，因为它们的种类在引擎编译时不知道。
- IR、pass 和指令模板不写类层级：用 enum 加 `match`；需要按架构复用代码时，用泛型 trait 单态化（`fn emit<M: MacroAssembler>(m: &mut M, ..)`），不用 `dyn`。

## 3. unsafe 的边界

- `unsafe` 只出现在这些模块：
  - `boa_heap::raw`（单元布局、侧表、复制与转发）
  - 对象字段访问器（`object/layout.rs` 这类模块）
  - `vm/frame/view.rs`（JS 栈读写）
  - `boa_masm::exec`（可执行内存）
  - JIT 入口与出口的跳板
  - deoptimizer 写帧的部分
- 其余代码只用这些模块提供的安全 API。
- 每个 `unsafe` 块前写 `// SAFETY:`，说明它依赖哪条不变量、谁保证这条不变量。
- 字段偏移由 `core::mem::offset_of!` 得出，集中定义在 `boa_jit_abi`，再用 `const _: () = assert!(..)` 和引擎里的结构体互相核对。不要在运行时“看真实对象”去找偏移（现在的 `layout.rs` 是这么做的，v2 不再这样）。
- `unsafe impl Send/Sync` 一律禁止。后台线程要用的数据必须本身就是 `Send` 的（见第 7 条）。

## 4. 错误与异常

- 运行时 API 返回 `JsResult<T>`，用 `?` 传播。不用哨兵值表示异常，也不用“返回 null 再查一个全局标志”的写法。
- 只有 JIT 的 ABI 边界上使用状态码：机器码调用的 `extern "C"` 函数返回 `Status`，异常值存在 `JitContext` 里。转换只写在生成的 thunk 里，一处完成。
- panic 是 bug，不能拿来做控制流。panic 不能穿过 JIT 帧，沿用 `docs/jit.md` 里 `catch_unwind` 的规则。

## 5. 可变性与 GC 的关系

- 堆对象的字段用 `Cell` 或 `Member<T>`（见 [01-heap.md](01-heap.md)），这是内部可变性，不用 `RefCell` 那种运行时借用标志。
- 签名表达语义：
  - `&mut Context` 表示“这个函数可能触发 GC 或运行 JS”。
  - `&Context`、`NoGc<'g>` 表示“这个函数不会触发 GC”。
- 持有 `Value<'g>` 时调用一个取 `&mut Context` 的函数，借用检查器会报错。正确的写法是先 root（`scope.root(v)`），调用完再取回值。不要用 `unsafe` 或复制裸指针去绕过这个限制。

## 6. IR 与图

- 节点存在 arena 里（`Vec` 加 newtype 索引），不用 `Rc<RefCell<Node>>` 那样的指针图，也不用 `Box` 链。
- 一个 pass 就是一个函数 `fn pass(func: &mut Func)`，或者带着自身状态的 `struct`。遍历用迭代器和 `match`，不写访问者类层级。
- 每个 pass 后面都可以跑校验器（[08-verification.md](08-verification.md)），debug 构建默认开启。

## 7. 线程

- JS 线程只有一个（每个 `Context` 一个 mutator），GC 在这个线程上运行。
- T2 的后台编译：输入是快照，输出是机器码字节加各种表，两者都是纯数据，都是 `Send` 的，用 `std::sync::mpsc` 或 `crossbeam-channel` 传递。编译器 crate 不依赖引擎，所以在类型层面拿不到 `Gc`/`Local`/`Global`。
- 不用全局可变状态（`static mut`、全局 `Mutex` 单例）。每个 `Context` 的状态挂在 `Context` 或 `Heap` 上。

## 8. 宏

- 宏只用来生成**表**：opcode 定义表、运行时函数表、CacheIR 操作定义、内建函数表。
- 宏不用来写控制流，也不用来模拟模板元编程。能用泛型和 trait 表达的，就用泛型和 trait。

## 9. 依赖与测试

- 新增依赖写进包的任务书，并说明二进制体积的影响（`docs/electron/size.md`）。不引入 C/C++ 依赖。纯 Rust 的 `cranelift-*`、`bitflags`、`smallvec` 可以用；`iced-x86`、`yaxpeax-arm` 只作为 dev-dependency，给汇编器做交叉校验。
- 每个新模块都要有单元测试；行为测试用差分方式（[08-verification.md](08-verification.md)）。期望值取自真实的 Node，冻结在测试里并注明版本，这是允许的“参照别的引擎”的唯一形式。
- 实现者只跑 `cargo check`，测试由主会话逐个跑，规则见 `docs/electron/DISPATCH.md`。

## 对照表：C++ 风味与本项目写法

| 不要这样写 | 要这样写 |
|---|---|
| 基类 `HeapObject` 加虚函数，子类继承 | `#[repr(C)]` 结构以 `ObjectHeader` 开头，`InstanceType` 标签，`match` 分发 |
| 手动 `HandleScope` 的 push/pop | `context.scope(\|context, scope\| …)`，`Local<'s, T>` 不能逃出闭包 |
| 裸指针在 GC 点之后继续使用 | `Value<'g>` 的生命周期让这种代码编译不过 |
| `Node*` 指针图，`new Node` | arena 加 `InstId`，`func.push_inst(..)` |
| 返回 `nullptr`、`-1` 或空句柄表示异常 | `JsResult<T>` 或 `Option<T>` |
| `reinterpret_cast` 读字段，魔数偏移 | 字段访问器，`offset_of!` 常量，`const` 断言 |
| 用宏拼控制流或模拟模板特化 | 泛型加 trait 单态化 |
| 全局单例（`Isolate::Current()`） | 显式传 `&mut Context` |
| `friend`、到处都是公开字段 | 模块私有，加上窄 API |
| out 参数（`bool Foo(..., T* out)`） | 返回值、元组或结构体 |
| 多个 bool 组合出状态 | 一个 enum |
| `switch` 写 `default:` 兜底 | 穷尽的 `match` |
