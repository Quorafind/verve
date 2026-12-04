# 08 验证

现在的 JIT 一直用差分方法守住语义：test262 在解释执行和强制编译两种模式下逐条对比，0 差异；3000 个生成程序；Node 的输出冻结在测试里。v2 沿用这套方法，并为新增的机制（多层执行、投机、移动式 GC）补上各自的压力模式。

## 运行模式（环境变量和 `JitOptions`/`HeapOptions` 两种方式都能设）

| 变量 | 取值 | 作用 |
|---|---|---|
| `BOA_TIER` | `t0` | 只用解释器 |
| | `t1-eager` | 每个函数第一次调用就编 T1 |
| | `t2-eager` | 每个函数调用两次后就编 T2（第一次收集反馈），同步编译 |
| | 默认 | 正常的升层策略 |
| `BOA_T2_SYNC` | `1` | T2 在主线程同步编译 |
| `BOA_DEOPT_STRESS` | `first` | 每个守卫第一次执行时都当作失败，deopt 一次 |
| | `random:<seed>:<p>` | 守卫以概率 p 失败，种子可以复现 |
| `BOA_INVALIDATE_STRESS` | `1` | 每次调用返回后，都把当前函数的 T2 代码标记为失效（走惰性 deopt） |
| `BOA_GC_ZEAL` | `alloc` | 每次分配都触发一次 minor GC |
| | `safepoint` | 每个 safepoint 都触发 GC |
| | `full:<n>` | 每 n 次分配触发一次 full GC |
| `BOA_GC_MOVE_ALL` | `1` | 每次 GC 都移动所有能移动的单元（检验每个指针是否都被正确更新） |
| `BOA_HEAP_VERIFY` | `1` | 每次 GC 前后都校验堆（下文） |

压力模式在 debug 和 release 构建下都能用，release 默认关闭。

## 差分门

每个阶段合并前，都要在“这个阶段涉及到的模式”下跑完下面这些：

1. **test262**：除 `staging` 外的所有目录。以 `BOA_TIER=t0` 的结果为基准，逐条对比，**0 差异**。已知的计时类用例（`Atomics.notify`）单独列出，按现有做法单独重跑确认。
2. **boa_engine 测试**：各模式全部通过。
3. **生成程序**：3000 个生成程序各模式输出一致；生成器要补上对象形状变化、原型修改、getter、`arguments`、闭包和异常的用例，让投机和失效都能被触发。
4. **Verve 全套测试**：在默认模式、`t1-eager`、`t2-eager` 下都要通过，并带上 GC zeal 跑一遍。
5. **Obsidian 真实库**：只启动、观察，规则见 `obsidian-verve-real-vault` 的记忆，不改库里的任何东西。启动时间和内存记进 `docs/electron/perf.md`。

各阶段涉及的模式：

| 阶段 | 至少要跑的模式 |
|---|---|
| J1–J2 | `t0` 加 `BOA_GC_ZEAL`、`BOA_HEAP_VERIFY`；J2b 加 `BOA_GC_MOVE_ALL` |
| J3–J5 | 加上旧 baseline 的强制编译模式，到 J4 删除为止 |
| J6 | 加 `t1-eager` |
| J7 | 加 `t2-eager`、`BOA_DEOPT_STRESS`、`BOA_INVALIDATE_STRESS`，和 GC 的压力模式组合起来跑 |

## 校验器

| 校验器 | 查什么 | 什么时候跑 |
|---|---|---|
| 堆校验 | 每个单元的头字都指向一个合法 shape；每个指针都落在某个单元的起点；没有指向已释放行的指针；minor GC 前，每个 old → young 的指针，它的 owner 都在修改缓冲区里；转发指针都已解析掉 | `BOA_HEAP_VERIFY` |
| 字节码校验 | 见 [03-frames.md](03-frames.md#字节码-v2) | 加载字节码时，始终开启 |
| CacheIR 校验 | 操作数的类型匹配；每个读写之前都有足够的守卫（例如 `LoadFixedSlot` 之前必须有对同一对象的 `GuardShape`）；字段下标都在范围内 | debug 构建，每次 attach |
| MIR 校验 | SSA 的支配关系；块参数个数和类型；`Repr` 一致（不把 `Int32` 当 `Tagged` 用）；每个守卫和调用都有 `fs`；frame state 里的值在那一点支配可用；`effects()` 声明可能触发 GC 的操作，降级后一定是 safepoint | debug 构建，每个 pass 之后 |
| stack map 校验 | GC 时，每个 stack map 槽里的值必须是合法的 `RawValue`，指针类的值指向某个单元的起点 | `BOA_HEAP_VERIFY` |
| deopt 校验 | 每次 deopt 重建出来的帧，用 `t0` 单独执行时，结果应该一致。做法是在 `BOA_DEOPT_STRESS` 下比较输出 | 压力模式 |

## 单元测试的重点

- **`boa_heap`**：不依赖引擎，用一个测试用的单元种类（链表、树、带 ephemeron 的表）做随机图的增删，再和一个朴素的可达性计算对比。
- **`boa_masm`**：编码交叉校验（[05-baseline.md](05-baseline.md#boa_masm)）；再把小段代码真正执行一遍，例如加法、条件跳转和调用。
- **`boa_mir`**：直接手写 `Func`，跑各个 pass，检查输出的结构；手写 `Snapshot`，跑完整的编译流程并执行生成的代码（用测试用的运行时函数表）。
- **CacheIR**：每个 `attach_*` 的每条策略都要有一个用例，再加一个“改动守卫所依赖的东西之后必须不命中”的用例。用例的写法沿用 `tests_prototype_cache.rs` 那 45 个场景，对照 Node。

## 模糊测试

- **Fuzzilli**：通过 REPRL 协议接入，要写一个小的 REPRL 外壳二进制，在 Linux 上运行。目标是 `t2-eager` 加 `BOA_DEOPT_STRESS=random`，以及差分模式（`t0` 和默认模式的输出对比）。
- **现有生成器**：照常每个阶段都跑。

## 性能门

- **基准**：P60 套件，加上 J0 新增的经典程序：
  - Richards、DeltaBlue：对象和调用；
  - RayTrace：对象分配和浮点；
  - NavierStokes：数组和浮点；
  - Splay：GC 压力；
  - 一个 JSON 往返；
  - 一个 vdom diff。

  程序要么自己写，要么用许可证允许的版本，放在 `scripts/js-bench/`。
- **每个阶段**：在包的任务书里写出目标；合并前按 `docs/electron/perf-js.md` 的格式记录前后两组数字，两个二进制交替运行，同时记下机器负载，做法和现在一样。
- **退步规则**：J4 到 J6 之间，数值循环可以暂时退步（[README.md](README.md#决定默认值要改就改这里再改受影响的章节)）。除此之外，其他测试退步超过 5% 必须解释原因，或者在合并前修掉。
- **GC 指标**：Splay 和 Obsidian 启动时的最大停顿、总停顿和峰值内存，从 J2 开始记录。
