# JIT v2：Verve 的 Rust 执行核心

本目录是 Verve JavaScript 执行核心第二版的设计。它覆盖：

- 堆、GC 与句柄
- 对象模型
- 函数、上下文与栈帧
- IC 与类型反馈
- 三层执行：T0 解释器、T1 baseline、T2 优化编译器

它取代 `docs/jit.md` 路线图里 phase 3 及以后的部分；`docs/jit.md` 继续作为现有 Cranelift baseline 的记录和测量档案。

**本文给实现者（agent）当任务依据。** 每一节写清楚四件事：要做成什么样、为什么这样、要守的不变量、怎么验证。本文只描述设计，不提供可以照搬的代码。实现的依据是：

- 本目录
- ECMAScript 规范
- 现有 Boa 代码

写法按 [Rust 写法约束](rust-rules.md)。不要移植、翻译或参照其他引擎（V8、SpiderMonkey、JavaScriptCore、Nova、Brimstone、QuickJS……）的源码。概念名可以借用，比如 shape、validity cell、frame state，但结构要用 Rust 的方式表达。

## 为什么要换运行时，而不只是加强 JIT

现有 baseline 已经做到 phase 2.5，又做了 P69–P84。`docs/jit.md` 反复得出同一个结论：剩下的时间花在运行时表示上，编译出来的代码执行的仍是同一套机制。

P60 套件，取最近一次记录（JIT 列，ms）：

| 测试 | Node | Verve JIT | 倍数 |
|---|---|---|---|
| `fib(30)` | 5.4 | ~209 | ~40× |
| `oo` | 2.9 | ~545 | ~190× |
| `closure` | ~20 | ~437 | ~22× |
| `typed` | 4.0 | 211 | ~50× |
| `alloc` | 9.3 | ~253 | ~27× |

单项成本：

- 一次 JS 调用编译后是 65 ns（P84 的 `zero()`）。
- `Math.abs(i)` 约 99 ns。
- `{}` 约 90 ns（phase 2 的探针）。
- 编译一个函数约 5 ms。

成熟引擎里，同样的调用通常会被内联掉，分配是一次指针加法。

Boa 的运行时有四个上限，任何 JIT 都绕不过去：

1. **GC**（旧版 `boa_gc`，当前实现见 [`boa_heap`](../../crates/boa/core/heap/)）
   - 每个对象一次 `Box::new`，记进 `strongs`。
   - 每次回收先对全部对象跑 `trace_non_roots` 算出根，再标记、再清扫。这是全堆、停顿式、不分代、不移动的回收。
   - `Gc` 每次 clone 或 drop 都要改 `GcHeader.ref_count`。
   - 后果：分配贵，短命对象贵，堆越大每次 GC 越慢。
2. **对象**（`object/jsobject.rs`、`object/property_map.rs`）
   - 对象是 `Gc<VTableObject { vtable, GcRefCell<Object<T>> }>`，属性放在 `PropertyMap` 的独立 `Vec` 里，没有对象内（in-object）槽位。
   - 每次访问都要查 borrow flag。
   - shape 不归 GC 管，所以站点缓存只能靠“回收次数”判断失效。
   - JIT 要“看真实对象”才能找到字段偏移。
3. **帧**（`vm/call_frame/mod.rs`）
   - `CallFrame` 放在 `Vec` 里，寄存器值放在会搬家的 `Vec<JsValue>` 里。
   - 环境是堆对象，调用要经过 Rust 的 `function_call`。
4. **内建函数**：原生调用走通用路径，优化器看不到 `map`、`forEach` 这些回调的内部。

如果在这个运行时上直接加优化层，它能内联 JS 调用，但去不掉分配、GC 和原生边界；deopt 的落点也还是这套帧。等运行时换掉，又要重写一遍。所以顺序是：**先换运行时，再加优化层**。

## 目标架构

```
                ┌───────────── 前端（保留 Boa） ─────────────┐
 源码 ──► boa_parser ──► AST ──► bytecompiler（改为字节码 v2）──► BytecodeArray + FeedbackMetadata
                                                                     │
 ┌──────────────────────────── 执行 ─────────────────────────────────┼─────────────────────┐
 │ T0 解释器（Rust）◄──── 预算触发升层 ────► T1 模板 JIT（boa_masm）──► T2 优化（boa_mir + Cranelift）│
 │      │  三层共用：帧布局、反馈向量、CacheIR stub、调用约定        ▲ deopt 回到 T0/T1 帧   │
 └──────┼───────────────────────────────────────────────────────────────────────────┘
        ▼
 运行时：boa_heap（Immix 式分代 GC、句柄）· 对象模型（shape、in-object 槽位、elements kinds、
        validity cell、protector）· context · JS 栈 · 内建（原生 ABI、intrinsic、自托管 JS）
```

三层的分工：

| 层 | 做什么 | 编译成本 | 什么时候用 |
|---|---|---|---|
| T0 | Rust 写的字节码解释器。它是语义参照，收集反馈，没有可执行内存的宿主上（Windows ACG、iOS）也能跑 | 无 | 所有代码先在这里跑 |
| T1 | 单遍模板 JIT：不做寄存器分配，在 T0 的帧上工作，IC 走 CacheIR stub | 目标：每函数几十微秒 | 跑过一次预算的函数 |
| T2 | SSA 优化编译器：投机加 deopt、内联、拆箱、逃逸分析，后端用 Cranelift，在后台线程编译 | 毫秒级 | 热函数、热循环（OSR） |

设计取向如下：

- **对象布局**：隐藏类加对象内槽位、elements kinds、protector。
- **IC**：用一种小 IR（CacheIR）描述 IC stub，三层共用。T2 直接把 stub 翻译成 MIR，不另做类型推断。
- **后台编译**：先在主线程拍一份 `Send` 的快照，再交给后台线程编译。这和 Rust 的所有权模型契合，编译器碰不到堆。
- **值表示**：保留现在的 NaN-boxing，double 不需要装箱。

## crate 布局

新 crate 放在 `crates/boa/core/` 下（Boa 工作区的 `core/*` 会自动收进来）：

| crate | 内容 | 依赖 |
|---|---|---|
| `boa_jit_abi` | 引擎和 JIT 共享的 `#[repr(C)]` 布局常量、标签位、运行时函数编号 | 无 |
| `boa_heap` | 堆、GC、句柄、`Trace`；替代 `boa_gc` | `boa_jit_abi` |
| `boa_masm` | x86-64 和 AArch64 汇编器，加上可移植的 `MacroAssembler` trait；也管可执行内存 | 无 |
| `boa_mir` | T2 的 IR、构图 API、pass、到 Cranelift 的降级 | `boa_jit_abi`、`cranelift-*` |
| `boa_engine` | 对象模型、帧、T0、反馈与 CacheIR、T1 模板、T2 快照/安装/deopt、内建 | 以上全部 |

编译器 crate（`boa_masm`、`boa_mir`）不依赖 `boa_engine`，也拿不到堆。这条边界是有意设的：后台线程上的代码在类型层面就碰不到 GC 对象。

## 文件

| 文件 | 内容 |
|---|---|
| [rust-rules.md](rust-rules.md) | Rust 写法约束，每个包都要遵守 |
| [01-heap.md](01-heap.md) | 值表示、堆、GC、句柄、写屏障、移动 |
| [02-objects.md](02-objects.md) | 对象布局、shape、elements、validity cell、protector、slack tracking、宿主对象 |
| [03-frames.md](03-frames.md) | SFI/JSFunction、context、JS 栈、帧、调用约定、字节码 v2、T0 解释器、升层预算 |
| [04-feedback.md](04-feedback.md) | 反馈向量、CacheIR、IC 状态机、超态缓存 |
| [05-baseline.md](05-baseline.md) | `boa_masm`、T1 模板 JIT、可执行内存、unwind |
| [06-optimizer.md](06-optimizer.md) | T2：快照、MIR、pass、降级、safepoint、deopt、依赖、OSR、后台编译 |
| [07-runtime-extras.md](07-runtime-extras.md) | 原生 ABI、intrinsic、自托管内建、字符串与原子、正则、启动快照 |
| [08-verification.md](08-verification.md) | 各层强制模式、deopt 压力、GC zeal、校验器、模糊测试、性能门 |
| [09-stages.md](09-stages.md) | 阶段 J0–J9、包的切分、依赖、验收 |

## 决定（默认值；要改就改这里，再改受影响的章节）

1. **硬分叉 Boa。** 从 J1 起，`crates/boa/SU.md` 里“rebase 到下一个上游 tag”的做法停止。上游的修复改为逐条挑选移植，parser 和规范层的内建最容易移植。
2. **GC 自研（`boa_heap`）。** MMTk 可以在 J1 之前做一次 spike，标准见 [01-heap.md](01-heap.md#mmtk-spike可选)；不满足就不用。
3. **宿主 API 保持源码兼容。** `boa_engine` 的公开类型（`JsValue`、`JsObject`、`JsString`、`Context`、`NativeFunction`……）做成兼容外观，verve 宿主代码基本不改。热路径逐步改用新句柄。
4. **先运行时，后编译器。** T2 的设计和 `boa_mir` 的独立部分可以提前做，但不在旧运行时上集成。
5. **平台顺序。** 先做 x86-64（Windows 优先，Linux 跟上），再做 AArch64（macOS、Linux）。拿不到可执行内存的宿主只跑 T0。
6. **J4 退役旧的 Cranelift baseline。** J4 到 J6 之间，数值循环会暂时变慢。这期间 Electron 发行版可以停在 J3 之后的提交上。

## 目标（是目标，不是预测）

全部做完后，P60 套件的 `fib`、`oo`、`closure`、`alloc`、`typed` 要进入 Node 的 2–5× 以内。每个阶段的中间目标写在各自的包里，在 `docs/electron/perf-js.md` 记录，做法和现在一样。
