# P46 Obsidian 一秒内打开

**依赖**：P42（启动追踪 `VERVE_TRACE_STARTUP`、内存追踪、代码缓存）、P44（GPU 设备移出启动关键路径）
**规模**：L（分阶段）  **修改**：第一阶段只加追踪点与测量脚本；第二阶段按测量结果定
**体积**：第一阶段 ≤ 8 KiB（追踪点默认编进去，与 P42 一样）

## 起因（用户 2026-11-30）

「接下来就是压缩 verve 打开的速度了，理论上要控制到 1s 内打开 obsidian 才是 rust 应该有的速度。」

本机现状（草稿库 `E:\verve-test\obsidian\vault`，Obsidian 1.9.14 的资源副本，外部计时：从 Start-Process 到窗口标题变成
`Welcome - vault - Obsidian`，即笔记已打开）：

- **Electron 39.8.10 跑同一份 asar**（`E:\verve-test\obsidian-electron`）：窗口 882 ms，笔记打开 963 ms（单次，机器有负载）。
- **Verve**（计划分支 64dc09413，未含 P44）的 `VERVE_TRACE_STARTUP`：主脚本 211 ms、渲染器取到文档 231 ms、窗口打开 268 ms、
  **`DOMContentLoaded` 2,147 ms**、首帧内容 2,270 ms（有负载；安静时首帧约 1,800 ms，P44 再早约 120 ms）。

几乎所有时间在**渲染器取到文档之后、`DOMContentLoaded` 之前**：Obsidian 的脚本在 Verve 的 JS 引擎里加载、编译、执行，
期间建 DOM、算样式、可能被迫排版。代码缓存只报了主进程（`cjs_hits=8`），渲染器的脚本有没有进缓存未知。

## 目标

本机安静时，Obsidian 草稿库「笔记打开」（外部计时，同上）的中位数 **< 1,000 ms**，并与 Electron 同法测量对照；
不以牺牲正确性为代价（各套件、像素测试、Obsidian 冒烟照常通过）。

## 第一阶段：测量与归因（只加追踪点，不改行为）

在 `VERVE_TRACE_STARTUP` 下多写几类行（关掉时零开销或近零）：

- **每个脚本**（经典脚本、模块、`require` 的 CommonJS，渲染器与主进程）：URL、字节数、代码缓存命中/未命中/拒绝、
  解析与编译毫秒、执行毫秒（顶层求值，不含之后的回调）。
- **渲染器的时间线**：从文档取到 `DOMContentLoaded`、到首帧内容，按「JS 执行 / 宿主调用（DOM 绑定）/ 样式重算 / 排版 /
  垃圾回收 / 等 IPC / 等磁盘 / 空闲」累计毫秒与次数；样式重算与排版要分「脚本读几何被迫的」与「帧里的」。
- **同步 IPC 与文件读取**：次数、总等待毫秒、最慢的几个（通道名与路径）。
- **垃圾回收**：次数、总暂停毫秒、最大一次。
- **定时器与微任务**：`DOMContentLoaded` 前跑了多少、各花多少。

再加一个测量脚本 `scripts/electron-bench/obsidian-start.ps1`（参照 `E:\verve-test\p46\obsidian-start.ps1`：外部计时，Electron
与 Verve 交替，热身轮不计）。**协调者在安静的机器上测**，把结果写进 `perf.md` 新的 P46 一节，据此定第二阶段。

## 第二阶段（第一阶段之后定）

按归因的大小排序处理。可能的方向（未经测量，不预设）：渲染器脚本的代码缓存、引擎（JIT、解析）的热点、DOM 绑定的开销、
被迫排版的次数、GC 参数、启动时的同步 IPC、与 Electron 相比多做的事。

## 验收

- 第一阶段：追踪点与脚本合并；`perf.md` 有 Obsidian 启动的逐项归因与 Electron 对照。
- 全包：Obsidian 笔记打开中位数 < 1,000 ms（本机、安静、交替测量）。

## 状态

进行中。Obsidian 笔记打开中位数（本机、安静、交替 5 次，`scripts/electron-bench/obsidian-start.ps1`）：

| 阶段 | Verve | Electron 39.8.10 |
|---|---|---|
| 起点（P44、P45 之后） | 9,382 ms | 725–799 ms |
| 第一阶段（追踪）+ 2a 级联三轮 | 4,365 ms | |
| 2a（级联五轮）+ 2b（经典脚本代码缓存），计划 3a26a468d | 3,008 ms（窗口 1,175） | 790 ms（窗口 701） |
| 2a 第六轮（共享继承自定义属性）+ 3a（JS 分析器），计划 7f0bbc085 | 1,870 ms（窗口 930，最小 1,842） | 611 ms（窗口 226） |
| 3b（后台 JIT 编译），计划 4c608eafc | 1,449 ms（窗口 785，范围 1,442–1,479） | 669 ms（窗口 246） |
| 3c（`offsetParent` 去布局 + `scrollTop`/`scrollLeft` 零值快路径），计划 a282bb85b | **1,397 ms**（窗口 767，范围 1,337–1,424） | 640 ms（窗口 241） |

- 第一阶段（追踪点、逐项归因、基准脚本）：已合并（228868376）。
- 2b 经典脚本代码缓存：已合并（92c829e5e）。`app.js` 读回 73–106 ms，原编译 764 ms；声明全局的脚本（pixi、vim、cm-addons、turndown）Boa
  不能缓存，仍编译约 101–109 ms。
- 2a 级联（一至五轮）：已合并（3a26a468d，clippy 修复 a4a011faa）。Obsidian 样式表上整树级联 4,000 → 320–370 ms，加 50 行 2.7 s → 48 ms。
- 2a 第六轮（`electron/p46-cascade2`，共享继承自定义属性）：已合并（1e0366973）。整树级联 320–370 → 52 ms。
- 3a JS 采样分析器（`electron/p46-js-profile`，`VERVE_JS_PROFILE`）：已合并（7f0bbc085）。
- 3b 后台 JIT 编译（`electron/p46-jit-bg`，`VERVE_JIT_BACKGROUND`）：已合并（4c608eafc）。Cranelift 编译移到独立 `boa-jit` 后台线程，`t2` 阶段微任务从 756 ms 降至 272 ms、顶层脚本从 334 ms 降至 271 ms；笔记打开中位数 1,870 → 1,449 ms（−421 ms，窗口 930 → 785 ms）。
- 3c 几何快路径（`electron/p46-geom-fast`）：已合并（a282bb85b）。`offsetParent` 改为按需沿祖先链计算样式不触发布局，`scrollTop`/`scrollLeft`/`window.scrollX`/`window.scrollY` 增加零值快路径；强制布局由 52 次（152 ms）降至 27 次（109 ms），笔记打开中位数 1,449 → **1,397 ms**（最小 1,337 ms，窗口 785 → 767 ms）。
- 1.40 s 时渲染器的账（计划 a282bb85b，`E:\verve-test\p46\geom1\obsidian-trace\verve-run4.txt` `t2`）：强制样式 356 ms（`client*` 169 ms、`offset*` 107 ms、`offsetParent` 按需 40 ms、`scrollWidth`/`scrollHeight` 25 ms），微任务 281 ms，顶层脚本 267 ms，编译 189 ms（4 个未缓存全局脚本占 102 ms），帧内样式 148 ms，帧内布局 136 ms，强制布局 109 ms。
- 下一步：
  - 包 3：经典脚本带全局声明进代码缓存（目标省 ~95–100 ms 编译）；
  - 查为何启动期仍有 `style_full=5`、`style_forced=356 ms` + `style_frame=148 ms`（合计 ~504 ms 级联）以及 `styles_along` 单次耗时 ~2 ms；
  - 查 `layout_frame=136 ms` + `layout_forced=109 ms` 及窗口出现仍比 Electron 晚约 526 ms（767 vs 241 ms）。

