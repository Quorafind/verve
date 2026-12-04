# 01 值、堆与 GC（`boa_heap`）

## 现状

`boa_gc` 的做法：

- 每个对象分配一次 `Box`，指针放进 `strongs`。
- `GcHeader { ref_count, non_root_count }` 记录引用。
- 回收分三遍，都走全部对象：
  1. `trace_non_roots`：算出每个对象有多少引用来自堆内。
  2. 标记：`ref_count > non_root_count` 的对象是根，从根开始标记。
  3. 清扫：逐个释放。

它不分代，不移动对象。每次复制一个 `Gc` 都要加减计数，JIT 每次 `Move` 一个对象也要内联加减。

`JsString`、`JsSymbol`、`JsBigInt` 是堆外的引用计数类型。

## 目标

- 分配走 bump 快路径（指针加法加一次比较），可以内联进 JIT 代码。
- 找根的代价是 O(根的数量)，不是 O(堆大小)。复制指针不用改计数。
- 分代：短命对象几乎免费。
- 能移动对象（整理碎片、幸存者紧凑），对象被固定时除外。
- 弱引用、ephemeron（`WeakMap`）、`FinalizationRegistry` 的语义不变。

## 值表示

`RawValue(u64)` 沿用 `value/inner/nan_boxed.rs` 的编码：int32、f64、布尔、`null`、`undefined` 的位不变，指针类值的标签也不变。两种值的区别在指针指向哪里：

| 类型 | 指针指向 | 用在哪里 |
|---|---|---|
| `RawValue` | **单元起始地址** | 堆内字段、JS 栈、JIT。只在 unsafe 模块里直接出现 |
| `JsValue`（兼容外观） | **`Global` 槽** | 宿主代码和尚未迁移的内建。`Clone` 是槽的计数加一，和今天的代价相同 |

增加一个特殊值 `RawValue::HOLE`：取一个不会与任何合法值冲突的 NaN 载荷。它在 TDZ 和稀疏 elements 中表示“空”，绝不能流到 JS 代码里。

字符串、Symbol、BigInt 的迁移分两步：

- **J1** 仍然是堆外的引用计数指针。堆把它们当作“叶子外部引用”：不追踪它们的内部，复制时照旧加减计数，JIT 照旧走 helper。
- **J9a** 把它们迁成堆单元（[07-runtime-extras.md](07-runtime-extras.md#字符串与原子)），之后它们和对象一样，复制零成本。

## 堆结构

每个 `Context` 一个 `Heap`，单 mutator 线程。分为四个空间：

| 空间 | 放什么 | 移动 |
|---|---|---|
| `ImmixSpace` | ≤ 8 KiB 的单元。块 32 KiB，行 256 B（都是可调常量） | 可移动（J2b 起），被固定的除外 |
| `LargeSpace` | > 8 KiB 的单元，按页分配 | 不移动 |
| `PermSpace` | 内部 shape、静态单元种类、启动快照里的只读数据 | 不移动，不回收 |
| 代码区 | 不在堆里。`CodeCell` 单元持有可执行内存区域的句柄，由 finalizer 释放 | — |

### 单元头

每个单元的第一个字是一个指向 shape 的 `NonNull`，**所有单元都有 shape**，包括环境、`BytecodeArray`、反馈向量这些内部单元。内部单元的 shape 是 `PermSpace` 里的静态 shape，种类信息在 shape 的 `cell_kind` 里：

```rust
pub struct CellKind {
    pub name: &'static str,
    pub size: SizeRule,                 // Fixed(bytes) | Dynamic(fn(CellRef<'_>) -> usize)
    pub trace: fn(CellRef<'_>, &mut Visitor),
    pub finalize: Option<fn(CellRef<'_>)>,
}
```

GC 读第一个字得到 shape，从 shape 得到 `cell_kind`，于是知道单元的大小和怎么追踪它。JS 对象的 shape 就是它的隐藏类（[02-objects.md](02-objects.md)），同一个字段两用。

GC 元数据放在每个块的**侧表**里，不占单元头：

- 标记位图（每 8 字节 1 位）
- 行标记（每行 1 字节）
- logged 位图（写屏障用）
- pinned 位图
- 带 finalizer 的单元列表

转发指针：搬迁时把新地址写进头字，最低位置 1 作标记（shape 指针 8 字节对齐，最低位本来是 0）。

### 分配

```rust
#[repr(C)]
pub struct Bump { pub cursor: usize, pub limit: usize }   // 在 JitContext 里，偏移固定
```

- **快路径**：按 8 字节对齐后，如果 `cursor + size <= limit` 就移动 `cursor`；否则走慢路径。
- **慢路径**：
  1. 在当前块里找下一段空闲行；
  2. 找不到就换一个空闲块或回收过的块；
  3. 还不行就按策略触发 GC。
- **公开 API 不返回未初始化内存**：
  - `context.alloc(scope, init: T) -> Local<'s, T>`：定长单元，传入完整的初始值，内部 `ptr.write(init)`。
  - `context.alloc_slice(scope, len, fill) -> Local<'s, Slice<E>>`：变长单元。
- JIT 的内联分配必须在下一个 safepoint 之前写完头字和所有字段（由 T1 模板和 MIR 的 `Allocate` 降级规则保证，见 [06-optimizer.md](06-optimizer.md)）。

## 句柄

句柄有四种，各管一种生命期：

| 类型 | 是不是根 | 能不能跨 GC 点 | 开销 | 用在哪里 |
|---|---|---|---|---|
| `Value<'g>`、`Gc<'g, T>` | 否 | **不能**（生命周期挡住） | 零 | 不触发 GC 的短窗口：读字段、比较、查 shape |
| `Local<'s, T>` | 是（作用域 arena 的槽） | 能 | 写一次槽 | 一般的 Rust 代码，内建的主体 |
| `Global<T>` | 是（全局表的槽，带计数） | 能 | 槽分配加计数 | 宿主长期持有；`JsValue`/`JsObject` 兼容外观的底层 |
| `Member<T>`、`HeapValue` | 否（由所属单元追踪） | — | 写屏障 | **堆单元内的字段** |

### `NoGc` 与 `Value<'g>`

```rust
impl Context {
    pub fn no_gc(&self) -> NoGc<'_>;                      // 借用 &Context
}
pub struct Gc<'g, T> { ptr: NonNull<T>, _no_gc: PhantomData<NoGc<'g>> }   // Copy
```

`Gc<'g, T>` 借用了 `&Context`。可能触发 GC 的函数都要 `&mut Context`，所以持有 `Gc<'g, T>` 时调用它们，借用检查器会报错。读字段的方法挂在 `Gc<'g, T>` 上，返回的值也带 `'g`。

### 作用域与 `Local`

```rust
impl Context {
    pub fn scope<R>(&mut self, f: impl for<'s> FnOnce(&mut Context, &Scope<'s>) -> R) -> R;
}
impl<'s> Scope<'s> {
    pub fn root<T>(&self, v: Gc<'_, T>) -> Local<'s, T>;
}
impl<'s, T> Local<'s, T> {
    pub fn get<'g>(self, no_gc: NoGc<'g>) -> Gc<'g, T>;
}
```

- arena 是 `Heap` 里按块增长的槽数组。`Scope` 只记住进入时的位置，退出时截回去。
- `Scope` 内部用裸指针指向 arena，不借用 `Context`，所以闭包里可以同时用 `&mut Context` 和 `Local`。
- `for<'s>` 让 `Local` 逃不出闭包。要把一个值带出去，用 `scope.escape(outer, local)` 在外层作用域另占一个槽。
- GC 移动对象时，会更新 arena 槽里的指针，`Local` 自然就指向新地址。

### `Global` 与兼容外观

- `GlobalTable` 是一个 slab，每个槽是 `{ value: Cell<RawValue>, count: Cell<u32> }`，槽之间用空闲链连起来。
- `Global<T>` 的 `Clone` 把计数加一，`Drop` 减一，减到 0 就把槽还回空闲链。
- `JsObject`、`JsValue`（指针类）、`JsString`（J9a 之后）都建在 `Global` 上，公开 API 不变，verve 宿主代码不用改。
- 代价：每次访问多一次间接寻址。热路径要逐步改用 `Local`/`Gc<'g>`，按性能数据决定改哪里。

### `Member` 与堆内字段

```rust
pub struct Member<T> { raw: Cell<RawValue>, _t: PhantomData<T> }
impl<T> Member<T> {
    pub fn get<'g>(&self, no_gc: NoGc<'g>) -> Gc<'g, T>;
    pub fn set(&self, owner: Gc<'_, impl Cell>, value: Gc<'_, T>, heap: &Heap);   // 带写屏障
}
```

- 字段私有，只能通过 `set` 写，所以写屏障不会被漏掉。
- `trace` 通过 `Visitor` 访问每个 `Member`；对象移动后，`Visitor` 把新地址写回字段。

### J1 最大的一块迁移：`Trace` 类型的字段

今天的 Boa 会**动态地**区分一个 `Gc` 是根还是堆内引用（靠 `non_root_count`）。新设计改成**按类型静态区分**：

- 实现了 `Trace` 的类型（engine 里 `derive(Trace)` 有 216 处，verve 里有 92 处），字段一律改成 `Member`/`HeapValue`/`WeakMember`。
- 只有**不在堆里**的 Rust 结构才持有 `Global`/`JsValue`。verve 的 `shared(context)` 状态、事件循环队列都属于这一类。
- 如果堆内类型的字段继续用 `JsValue`（也就是 `Global`），会出现“JS 对象 → 宿主数据 → Global → JS 对象”的环。这个环永远收不掉，形成泄漏。所以 verve-dom 的宿主数据（事件监听器列表等）必须一起迁移。
- 防止漏改：`Trace` 的 derive 宏拒绝 `JsValue`/`JsObject`/`Global` 类型的字段，编译期报错，并提示改用 `Member`。

## 根

GC 只从下面这些地方找根，不扫描 Rust 栈：

1. `GlobalTable` 里计数大于 0 的槽。
2. 所有 `Scope` arena 里正在用的槽。
3. JS 栈：沿帧链逐帧扫描帧头里的值字段和寄存器区（[03-frames.md](03-frames.md#js-栈与帧)）。
4. T2 的原生帧：从 `JitContext` 记录的“最后一次退出”开始，沿帧指针链走，用 stack map 找到每个 safepoint 上活着的引用槽（[06-optimizer.md](06-optimizer.md#safepoint-与-stack-map)）。
5. deopt 缓冲区（deopt 期间）。
6. `Context` 自身的根：当前 realm、作业队列、待抛出的异常。这些都通过一个 `Context::trace_roots(&mut Visitor)` 列出。

编译出来的代码不直接嵌入堆指针，要用的堆对象放在代码的常量池里。常量池是 `CodeCell` 的一部分，和普通单元一样被追踪、被更新。

## 回收

### J1：完整标记，不移动

1. 从根出发标记。用显式的标记栈（`Vec<RawValue>`），不递归。
2. ephemeron 不动点：值只有在键活着时才标记，反复处理直到不再变化。
3. 清空死掉的弱槽。为死掉的 `FinalizationRegistry` 目标排入清理作业（这里不运行 JS）。
4. 按行清扫：没有任何标记的行重新可用，整块空闲的块还回块池。
5. 对 finalizer 列表里死掉的单元调用 `finalize`，释放它们持有的堆外资源（`Vec` 缓冲区、`ArrayBuffer` 字节、宿主数据的 `Box`）。

### J2a：sticky 分代，不移动

- **young** 指上次 GC 以来新分配的单元（没有标记），**old** 指上次 GC 时被标记过的单元。
- **写屏障**：把指向单元的值写进 owner 时，如果 owner 是 old 且还没 logged，就设 logged 位，并把 owner 推进修改缓冲区。快路径是读一次侧表里的位，再测试一下。
- **minor GC**：从根和修改缓冲区里的 owner 出发，只标记 young 单元，不碰 old 单元。结束后清掉 logged 位，幸存者自然成为 old（标记位“粘住”）。
- **full GC**：先清掉所有标记，再从头标记。
- JIT 写堆字段时必须带写屏障。J2a 开始前，旧的 Cranelift baseline 里内联的 store 要么补上屏障，要么改走 helper。

### J2b：移动

- **full GC**：按碎片率挑选候选块。标记时，候选块里没被固定的单元复制到新块，在原位置留下转发指针，标记时访问到的引用槽当场改成新地址。
- **minor GC**：幸存的 young 单元复制到 old 块里，变得紧凑。指向 young 单元的引用只可能来自根、修改缓冲区和其他 young 单元，这些位置都能被访问到，所以可以搬。
- **固定**：Rust 代码需要裸地址时（极少；`ArrayBuffer` 的字节本来就在堆外），用 `heap.pin(local) -> PinGuard` 固定，`PinGuard` 析构时解除。
- **身份哈希**：`Map`、`Set`、`WeakMap` 不能用地址做哈希。对象头里有一个 `hash: Cell<u32>`（[02-objects.md](02-objects.md#对象头)），第一次需要时才生成。**这一项必须在 J2b 之前完成。**

### 触发策略

- **minor GC**：young 分配量达到 `young_budget` 就触发。初始值 8 MiB，按存活率在 4–64 MiB 之间自适应。
- **full GC**：old 大小达到上次存活量 × 增长因子（1.5–2.0）就触发。`ArrayBuffer` 等堆外字节计入压力。
- 统计：每次 GC 的停顿时长、回收的字节数和次数，通过 `Heap::stats()` 给出，供 `perf-js.md` 和 `process.memoryUsage` 使用。

### 以后（不在 J1–J2 范围内）

增量或并发标记，需要 SATB 屏障；压缩指针（32 位引用）。等前面的阶段有了数据再决定做不做。

## 与 JIT 的接口

`JitContext` 定义在 `boa_jit_abi` 里（`#[repr(C)]`），里面有：

- `Bump`
- young 的界限
- 侧表的基址和块掩码（写屏障的快路径要用）
- 栈限
- 待抛异常的标志
- 中断标志

各层与 GC 的关系：

- **T1**：活着的值全在 JS 栈上，任何运行时调用都可以是 GC 点，不需要 stack map。
- **T2**：每个调用点都是 safepoint。活着的引用由 stack map 描述（[06-optimizer.md](06-optimizer.md)）。

## MMTk spike（可选）

MMTk（`mmtk-core`，纯 Rust）提供 Immix、StickyImmix、GenImmix 等方案，有对象固定（`object_pinning` feature）和不移动模式。只有全部满足下面的标准，才改用它做 `boa_heap` 的后端：

1. 在 Windows x86-64 上能构建并稳定运行（MSVC 工具链）。
2. 分配快路径和写屏障快路径能由 T1 和 T2 内联，并且能用 `boa_jit_abi` 的偏移描述。
3. 能精确地枚举根：我们的 `Global` 表、`Scope` arena、JS 栈、stack map。
4. 能接 `CellKind` 的追踪方式和 ephemeron 语义。
5. release 二进制增量不超过 1.5 MB（对照 `docs/electron/size.md`）。

即使改用 MMTk，句柄 API（`Value<'g>`、`Local`、`Global`、`Member`）也不变。后端藏在 `boa_heap` 里面。
