# 05 `boa_masm` 与 T1 模板 JIT

## 为什么不再用 Cranelift 做 baseline

现有 baseline 用 Cranelift，编译一个函数约 5 ms（`docs/jit.md`），所以阈值只能设得很高（1000 次），还要做一道“值不值得编译”的判断。Electron 应用里大量是“温”代码，等不到这个阈值。

T1 是**单遍模板编译**：从字节码直接产生机器码，不做寄存器分配，不建 IR。目标是每个函数几十微秒，所以可以第一次耗尽预算就编。Cranelift 留给 T2，在那里它的优化值这个代价。

## `boa_masm`

这个 crate 不依赖引擎，T1、CacheIR stub 编译器、入口和出口跳板，以及以后的正则 JIT 都会用它。

### 结构

```rust
pub struct Label(u32);

pub trait Arch {
    type Gpr: Copy + Eq;
    type Fpr: Copy + Eq;
    type Cond: Copy;
}

pub struct Assembler<A: Arch> {
    buf: Vec<u8>,
    labels: Vec<LabelState>,   // Unbound(fixup list) | Bound(offset)
    fixups: Vec<Fixup>,
    _arch: PhantomData<A>,
}
```

- **两个架构**：`X64` 和 `Arm64`，各自在自己的模块里实现编码函数，比如 x64 的 `mov_rm`、`add_ri`、`cmp_rr`、`jcc`、`call_r`，arm64 的 `ldr`、`str`、`add`、`b_cond`、`blr`。只实现用得到的指令形式：x64 大约 60 种，arm64 大约 50 种。
- **编码是自己写的**，依据是 Intel SDM 和 Arm ARM 的编码表，不复制其他汇编器的代码。
- **校验**：单元测试把每种指令形式在边界寄存器和边界立即数上编码一遍，再用 `iced-x86`/`yaxpeax-arm`（只是 dev-dependency）解码，核对回来的指令一致。
- **标签与回填**：前向跳转先记一条 fixup，等标签绑定时回填。短跳转和长跳转要选对：x64 统一用 rel32，arm64 超出范围就报错（T1 生成的单个函数不会超过 ±1 MiB；超过时这个函数不编，留在 T0）。
- **不需要重定位**：调用运行时函数时，用寄存器装入绝对地址再间接调用；常量从数据区读。整段代码不依赖它被放在哪个地址，和现有 JIT 的规则一样。

### `MacroAssembler`

T1 的模板只写一份，写在这个可移植的 trait 上，按架构单态化：

```rust
pub trait MacroAssembler {
    type Arch: Arch;
    fn load64(&mut self, dst: Gpr<Self>, src: Mem<Self>);
    fn store64(&mut self, src: Gpr<Self>, dst: Mem<Self>);
    fn branch_tag(&mut self, v: Gpr<Self>, tag: ValueTag, cond: TagCond, target: Label);
    fn add32_overflow(&mut self, dst: Gpr<Self>, a: Gpr<Self>, b: Gpr<Self>, on_overflow: Label);
    fn call_runtime(&mut self, f: RuntimeFn);
    fn bump_alloc(&mut self, size: u32, dst: Gpr<Self>, slow: Label);
    fn write_barrier(&mut self, owner: Gpr<Self>, value: Gpr<Self>, scratch: Gpr<Self>);
    // ...
}
```

- `ValueTag`、`RuntimeFn` 和各种偏移都来自 `boa_jit_abi`。
- NaN-boxing 的装箱和拆箱都只在这里实现一次，例如：
  - `box_int32`、`unbox_int32`
  - `is_double`
  - `box_object`

### 可执行内存

- 继承现有的 `vm/jit/memory.rs`：W^X、按页分配、计数和上限，并把它搬进 `boa_masm::exec`。
- `CodeCell` 是堆单元，持有一个 `ExecRegion` 和这段代码的元数据：`pc` 映射表、处理器表、常量池、unwind 信息句柄。`CodeCell` 死了，finalizer 释放这段内存并注销 unwind 信息。
- **unwind 信息**：T1 的序言是固定的，所以每个架构只需要一份 unwind 模板。
  - Windows：`RtlAddFunctionTable`
  - 其他平台：`__register_frame`

  这一项在 `docs/jit.md` 的路线图上一直没做，T1 一开始就做。
- **不可信代码**（Code Mode）：保留常量致盲选项。T1 发出的立即数，凡是由程序选择的（`LoadInt32`、`LoadDouble` 等），在 `untrusted` 配置下与一个随机数异或后再还原。

## T1

### 寄存器约定

每个架构一张表，放在 `boa_jit_abi`：

| 角色 | 内容 |
|---|---|
| `FP` | 当前 JS 帧指针（JS 栈上） |
| `JCX` | `*mut JitContext`（bump 指针、栈限、异常标志、运行时表） |
| `ACC` | 一条指令内部的结果寄存器 |
| `S0..S3` | 临时寄存器 |
| `ARG0..` | 调用 stub 和运行时函数时的参数寄存器（遵循平台 C ABI） |

**值不在指令之间留在寄存器里**：每条指令从帧里读操作数，结果写回帧。这样做的好处：

- 任何一点都可以去 T0（异常、OSR 进出、deopt 落点）；
- GC 只需要扫描 JS 栈，T1 不需要 stack map。

### 编译过程

1. 第一遍扫描字节码，找出所有跳转目标、处理器入口和循环头，为它们建标签。
2. 写序言：检查栈限，写帧头的后半部分（[03-frames.md](03-frames.md#调用约定)）。
3. 逐条指令发出模板，并记录 `pc` → 机器码偏移的映射。
4. 写尾部：所有慢路径集中放在函数末尾，主路径保持紧凑。
5. 写入 `ExecRegion`，生成 `CodeCell`，把 `function.entry` 和 `sfi.baseline_code` 指向它。

### 指令模板

| 类别 | 机器码里做什么 | 慢路径 |
|---|---|---|
| 寄存器搬移、常量 | 读写帧槽（不改引用计数，v2 没有引用计数） | — |
| int32/f64 算术、比较、位运算 | 标签检查、运算（溢出时转去慢路径），然后 `OR` 反馈位 | `rt_<op>`：按 T0 的语义执行，并更新反馈 |
| 跳转、条件跳转 | 布尔或数字的快速判断 | `rt_to_boolean` |
| `JumpLoop` | 扣减预算，预算 ≤ 0 时调用 `rt_tiering_check`（可能 OSR 进 T2） | — |
| IC 指令 | 从反馈槽读链头 stub，把操作数放进参数寄存器，调用 stub | stub 链尾的 fallback |
| `Call`/`Construct` | 检查被调对象是不是 `FunctionObject`；在 JS 栈顶写参数和帧头前半部分；读 `entry`，`call`；返回后检查异常标志 | 被调对象不是函数、是代理或绑定函数时走 `rt_call_generic` |
| `Return` | 写返回值，恢复 `top` 和 `fp`，`ret` | — |
| 字面量、闭包创建 | 内联 bump 分配，然后写头字和字段 | `rt_alloc_*` |
| 其余 | 调用 `rt_<op>(jcx, fp, operands…) -> Status` | — |

- `rt_<op>` 由字节码定义表生成，一条指令对应一个函数，内部调用 T0 处理该指令的同一段 Rust 代码。这样 T0 和 T1 的语义来自同一处。
- 调用 `rt_*` 前先把当前 `pc` 写进帧头，异常、GC 和栈追踪都要读它。
- 生成器函数：在入口处按“恢复点编号”跳转到对应的恢复位置。恢复点就是 `Yield`/`Await` 之后的那条指令，它本来就是跳转目标。

### 进出 T1

- **T0 → T1**：函数入口处由 `entry` 直接进入；循环中途，T0 在 `JumpLoop` 发现这个函数已有 T1 代码时，通过 `pc` 映射跳到对应的机器码位置。因为帧完全相同，这一步不用转换任何状态。
- **T1 → T0**：被调用的函数只有 T0 时，经解释器入口跳板执行（[03-frames.md](03-frames.md#跨层的嵌套规则)）。T1 自己从不需要“退回” T0。
- **异常**：见 [03-frames.md](03-frames.md#异常)。

### 退役旧 baseline

J4 改了帧和调用约定，旧的 Cranelift baseline（`vm/jit/`）没法继续工作，所以在 J4 删除。J6 上线 T1 时，要拿 P60 套件对比旧 baseline 最后一次的数字。**T1 至少要追平旧 baseline**，追平之前 J6 不算完成。
