# 09 阶段与包

每个阶段拆成若干个包，每个包的净增代码不超过约 1500 行（`docs/electron/style.md` §9）。包的任务书沿用 `docs/electron/packages/` 的格式（依赖、规模、修改范围、目标、验收），文件名用 `J<阶段>-<序号>-<名字>.md`。下面列出每个包要做什么、依赖什么、怎么验收，细节由各包的任务书在动手前补全。

## 总图

```
J0 ─► J1 ─► J2a ─► J2b
       │      └──────────► J3 ─► J4 ─► J5 ─► J6 ─► J7 ─► J8b
       │                                  │            └─► J8c
       └─(句柄 API)──────────────────────► J8a（原生 ABI，J4 之后）
独立的线：M（boa_masm，随时可以开始）─► J6；R（正则，在 J6 之后接 R2）
          O（boa_mir 的独立部分，随时可以开始）─► J7
          S（启动快照，J2b 和 J8b 之后）
```

可以和主线并行的：

- `boa_masm` 的编码器（M）
- `boa_mir` 的 IR、pass 和降级（O，用手写快照测试）
- 正则编译器的前端（R1）
- 测试和基准设施（J0）

## J0 安全网与基准

| 包 | 内容 | 验收 |
|---|---|---|
| J0-1 | 经典基准程序（[08-verification.md](08-verification.md#性能门)）放进 `scripts/js-bench/`，`run.sh` 能跑；在现有引擎上记录一次基线 | 表格进 `perf-js.md` |
| J0-2 | 运行模式的框架：`BOA_TIER`、`BOA_GC_ZEAL`、`BOA_HEAP_VERIFY` 等变量的解析和 `Options` 结构，先接到现有引擎上能接的部分（旧 baseline 的强制编译、GC 的强制回收） | 各模式能设置，test262 脚本能按模式跑并对比 |
| J0-3 | Fuzzilli 的 REPRL 外壳（Linux） | 能跑一小时不崩，发现的问题记成 issue |

## J1 堆与句柄

| 包 | 内容 | 依赖 |
|---|---|---|
| J1-1 | `boa_jit_abi` 骨架（标签、`JitContext` 的前几个字段）；`boa_heap` crate：`ImmixSpace`、`LargeSpace`、`PermSpace`、bump 分配、`CellKind`、侧表、完整标记加按行清扫、ephemeron、弱槽、finalizer。不依赖引擎，自带单元测试 | J0 |
| J1-2 | 句柄：`NoGc`、`Gc<'g, T>`、`Scope`/`Local`、`GlobalTable`/`Global`、`Member`/`WeakMember`；`Trace` 的新 derive（拒绝 `JsValue`/`JsObject` 类型的字段） | J1-1 |
| J1-3 | 引擎接上新堆：`JsValue`/`JsObject` 改成 `Global` 外观；`Context` 根；把 JS 栈之前的 `Vec<JsValue>` 寄存器登记为精确根区域（帧在 J4 才换，这里先让旧结构可被精确扫描） | J1-2 |
| J1-4 … J1-n | `Trace` 类型字段的迁移，按目录分包：`builtins/` 的各个子目录、`environments/`、`vm/`、`object/`、`module/`，以及 verve 的 `src/` 和 `crates/verve-dom/`。每个包只改字段类型和访问点 | J1-3 |
| J1-z | 删除 `boa_gc`，`trace_non_roots` 消失；旧 baseline 的内联引用计数改为直接读写（v2 没有计数） | 所有 J1 迁移包 |

验收：

- test262 在 `t0` 加 GC zeal 下 0 差异。
- Verve 全套测试通过。
- 用 Splay 和 Obsidian 启动对比 GC 停顿，必须比 `boa_gc` 短。
- P60 套件不退步超过 5%。句柄外观的额外间接可能带来小的退步，如果出现，在包里说明。

## J2 分代与移动

| 包 | 内容 |
|---|---|
| J2a-1 | sticky 标记的 minor GC，修改缓冲区，`Member::set` 里的写屏障，触发策略，`Heap::stats()` |
| J2a-2 | 旧 baseline 的内联写入补上写屏障，或者改走 helper |
| J2b-1 | 对象身份哈希（[02-objects.md](02-objects.md#对象头)）；`Map`、`Set`、`WeakMap` 和所有按地址哈希的地方改用身份哈希。**必须先于 J2b-2** |
| J2b-2 | full GC 的碎片整理；转发；所有根位置的更新；`PinGuard` |
| J2b-3 | minor GC 的幸存者复制 |

验收：

- 在 `BOA_GC_MOVE_ALL`、`BOA_GC_ZEAL=alloc` 下，test262 0 差异，Verve 全套通过。
- `alloc`、Splay 的数字和 GC 停顿进 `perf-js.md`。

## J3 对象模型

| 包 | 内容 |
|---|---|
| J3-1 | `Shape`、`DescriptorArray`（前缀共享）、`Transitions`、`InstanceType`、`ObjectHeader`、对象内槽位；`ordinary` 的内部方法改到新布局上（只做普通对象） |
| J3-2 | `ArrayObject`、elements kinds、写时复制、分配站点的数据结构（反馈槽在 J5 接上） |
| J3-3 | 函数类对象改为固定布局（先保留旧的调用路径，J4 再换）；绑定函数；`arguments` |
| J3-4 | `TypedArray`、`ArrayBuffer`、`DataView` 改为固定布局 |
| J3-5 | `Map`/`Set`（`OrderedTable`）、各种迭代器、`Promise`、生成器对象、`Error`、包装对象、`Date`、`RegExp` 改为固定布局 |
| J3-6 | 原型 shape、`ProtoInfo`、validity cell；protector 及 `WATCHED`；现有快路径（`push`/`fill`、P70 的迭代器）改为检查 protector |
| J3-7 | 字典模式、`NameDictionary`；全局对象 |
| J3-8 | slack tracking；对象字面量和数组字面量的模板（`CreateObjectLiteral` 等新指令，在旧字节码上先加） |
| J3-9 | 宿主对象（`HostObject`、`HostCell`），以及 verve 侧 `NativeObject` 的适配；删除 `GcRefCell` |
| J3-10 | 现有 `InlineCache`、`AddCache` 改到新 shape 上（CacheIR 在 J5 接手，这里只求能用） |

验收：

- test262 在 `t0`、旧 baseline 强制编译模式下 0 差异。旧 baseline 的 `layout.rs` 校验会因为布局变了而不过，于是退回 helper，这是预期的。
- P60 套件里属性、构造、字面量相关的测试（`oo`、`alloc`、`vdom`）在解释器下要有提升，目标写在包里。

## J4 函数、上下文、帧、调用约定

| 包 | 内容 |
|---|---|
| J4-1 | `SharedFunctionInfo` 和 `FunctionObject` 的拆分；`FeedbackCell` 的位置（向量本身在 J5） |
| J4-2 | `ContextCell`；bytecompiler 只为被捕获的绑定建 context；context 操作码 |
| J4-3 | `JsStack`、帧头、`FrameView`；GC 改为扫描 JS 栈帧 |
| J4-4 | 字节码 v2 的调用指令和参数区，删除值栈；序言和参数补齐；解释器跳板 |
| J4-5 | 新的 T0 循环（`vm/interp/`），按主题拆模块；升层预算的骨架（不升层，只做中断检查）；删除每条指令前的 `jit.pending` 检查 |
| J4-6 | 生成器、异步函数在新帧上挂起和恢复 |
| J4-7 | 异常处理器表；栈追踪和 `error.stack` 在新帧上，P84 的逐字节对比测试要通过 |
| J4-8 | 删除旧的 `vm/jit/`（Cranelift baseline）和 `CallFrame` |

验收：

- test262 在 `t0` 下 0 差异；Verve 全套通过。
- `fib`、`oo`、`closure` 在**解释器**下的调用成本进 `perf-js.md`，目标是解释执行的 `zero()` 从约 90 ns 降到 30 ns 以下。
- 数值循环相对旧 baseline 的退步，记下数字，等 J6 收回。

## J5 反馈与 CacheIR

| 包 | 内容 |
|---|---|
| J5-1 | `FeedbackVector`、`FeedbackMetadata`、bytecompiler 登记槽；二元运算和比较的反馈 |
| J5-2 | CacheIR：操作定义表、写入器、解码器、校验器、T0 的 stub 解释器、`FastStub` |
| J5-3 | `attach_get_named`、`attach_set_named`、`attach_define_named`、全局 IC |
| J5-4 | 键控 IC（数组元素、typed array、字符串下标）、`HasProperty`、`InstanceOf` |
| J5-5 | 调用反馈、`GetIterator`/`IteratorNext` IC、`ForIn` 缓存 |
| J5-6 | 超态缓存；删除旧的 `vm/inline_cache` |

验收：test262 在 `t0` 下 0 差异；CacheIR 用例全部通过；属性访问的微基准在解释器下不退步。

## M、J6 baseline

| 包 | 内容 | 依赖 |
|---|---|---|
| M-1 | `boa_masm`：x64 编码器、标签、交叉校验测试 | 无 |
| M-2 | `MacroAssembler` 的 x64 实现、`exec`（从 `vm/jit/memory.rs` 迁过来）、unwind 注册（Windows） | M-1 |
| J6-1 | T1 编译框架：扫描、标签、序言、`pc` 映射、`CodeCell`、进入和退出 | J5、M-2 |
| J6-2 | 算术、比较、跳转的模板，以及反馈更新 | J6-1 |
| J6-3 | CacheIR stub 编译器和 stub 代码表；IC 指令的模板 | J6-1 |
| J6-4 | 调用、返回、内联分配、异常、生成器恢复点 | J6-2 |
| J6-5 | 升层策略接上，`t1-eager` 模式 | J6-4 |
| M-3、J6-6 | AArch64 的编码器和 `MacroAssembler`；T1 在 AArch64 上跑通（macOS、Linux） | J6-5 |

验收：

- test262 在 `t1-eager` 下 0 差异。
- P60 套件全部达到或超过旧 baseline 最后一次的数字（`perf-js.md` P84 那一节）。
- 记录每个函数的编译时间，目标中位数在 50 µs 以内。

## O、J7 优化编译器

| 包 | 内容 | 依赖 |
|---|---|---|
| O-1 | `boa_mir`：IR 数据结构、构建 API、校验器、文本打印（调试用） | 无 |
| O-2 | 降级到 CLIF：值、守卫与 deopt 出口、调用与 user stack map、分配、写屏障、常量池；输出 `CompiledFunction`。用手写的 `Func` 和测试用的运行时函数表执行验证 | O-1 |
| O-3 | GVN、DCE、常量折叠、表示选择（不依赖引擎，手写 IR 测试） | O-1 |
| J7-1 | 引擎侧：快照、安装、`rt_deoptimize`（不支持物化）、deopt 表、stack map 接入 GC；从字节码构图（不内联，覆盖算术、属性 IC 的翻译、调用）；`t2-eager` 模式 | J6、O-2 |
| J7-2 | 依赖登记与失效；调用后检查 `invalidated`；按纪元校验后安装 | J7-1 |
| J7-3 | 内联（单态、多态）、frame state 链、栈追踪按内联展开 | J7-2 |
| J7-4 | LICM、范围分析、边界和溢出检查消除 | J7-3、O-3 |
| J7-5 | 逃逸分析和标量替换；deoptimizer 的物化 | J7-3 |
| J7-6 | OSR | J7-2 |
| J7-7 | 后台编译线程、取消、`BOA_T2_SYNC` | J7-2 |
| J7-8 | deopt 计数和退避；“不要投机”标记 | J7-2 |

验收：

- test262 在 `t2-eager`、`BOA_DEOPT_STRESS=first`、`BOA_INVALIDATE_STRESS` 下都 0 差异，并且和 GC 的压力模式组合起来跑。
- Fuzzilli 跑 24 小时不崩。
- P60 套件的目标按 [README.md](README.md#目标是目标不是预测) 逐步写进各包。

## J8 内建

| 包 | 内容 | 依赖 |
|---|---|---|
| J8a | 原生调用 ABI：`BuiltinFn`、`CallArgs`、thunk 生成、原生帧标记；verve 的 `NativeFunction` 适配 | J4 |
| J8b | 自托管：parser 的 intrinsic 语法、`CallIntrinsic`、`SELF_HOSTED`；第一批数组方法；按目录对 test262 做差分 | J5（T2 内联在 J7-3 之后才有收益） |
| J8c | T2 的 intrinsic（`Math`、`push`/`pop`、`charCodeAt`、`call`/`apply`、`Map`/`Set`） | J7-3 |

## J9 字符串、正则、启动快照（独立的线）

| 包 | 内容 | 依赖 |
|---|---|---|
| J9a-1 … | 字符串迁为堆单元：表示形式、原子表、`JsString` 外观、rope 和快路径迁移、Symbol 和 BigInt 一起迁 | J2b |
| R1 | 正则编译器与 Rust 回溯执行器 | 无（引擎侧在 J3 之后接入） |
| R2 | 正则 JIT | R1、J6（`boa_masm` 稳定后） |
| R3 | `replace`、`split`、`matchAll` 的快路径加 protector | R1、J3-6 |
| S-1 … | 启动快照：序列化、注册表、加载与重定位、确定性检查 | J2b、J8b |

## 每个包都要附上的东西

- 改了什么、为什么，对应本目录哪一节。如果改动偏离了本目录的设计，先改设计文档，在包里说明。
- 测试：新增的单元测试和差分测试，以及按 [08-verification.md](08-verification.md#差分门) 需要跑的模式和结果。
- 性能：前后两组数字，记录格式按 `perf-js.md`。
- 体积：release 二进制前后的大小（`verve.exe`、`electron`）。
