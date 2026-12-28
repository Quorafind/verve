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

再加一个测量脚本 `scripts/temporary/electron-bench/obsidian-start.ps1`（参照 `E:\verve-test\p46\obsidian-start.ps1`：外部计时，Electron
与 Verve 交替，热身轮不计）。**协调者在安静的机器上测**，把结果写进 `perf.md` 新的 P46 一节，据此定第二阶段。

## 第二阶段（第一阶段之后定）

按归因的大小排序处理。可能的方向（未经测量，不预设）：渲染器脚本的代码缓存、引擎（JIT、解析）的热点、DOM 绑定的开销、
被迫排版的次数、GC 参数、启动时的同步 IPC、与 Electron 相比多做的事。

## 验收

- 第一阶段：追踪点与脚本合并；`perf.md` 有 Obsidian 启动的逐项归因与 Electron 对照。
- 全包：Obsidian 笔记打开中位数 < 1,000 ms（本机、安静、交替测量）。

## 状态

进行中。Obsidian 笔记打开中位数（本机、安静、交替 5 次，`scripts/temporary/electron-bench/obsidian-start.ps1`）：

| 阶段 | Verve | Electron 39.8.10 |
|---|---|---|
| 起点（P44、P45 之后） | 9,382 ms | 725–799 ms |
| 第一阶段（追踪）+ 2a 级联三轮 | 4,365 ms | |
| 2a（级联五轮）+ 2b（经典脚本代码缓存），计划 3a26a468d | 3,008 ms（窗口 1,175） | 790 ms（窗口 701） |
| 2a 第六轮（共享继承自定义属性）+ 3a（JS 分析器），计划 7f0bbc085 | 1,870 ms（窗口 930，最小 1,842） | 611 ms（窗口 226） |
| 3b（后台 JIT 编译），计划 4c608eafc | 1,449 ms（窗口 785，范围 1,442–1,479） | 669 ms（窗口 246） |
| 3c（`offsetParent` 去布局 + `scrollTop`/`scrollLeft` 零值快路径），计划 a282bb85b | 1,397 ms（窗口 767，范围 1,337–1,424） | 640 ms（窗口 241） |
| 3d（带全局声明的经典脚本代码缓存），计划 0a946b3c5 | 1,305 ms（窗口 693，最小 1,214，范围 1,214–1,879） | 650 ms（窗口 239） |
| 3e（DirectWrite 只读字体集合查询去刷新），计划 49379e7c7 | 1,121 ms（窗口 617，范围 1,088–1,139） | 597 ms（窗口 227） |
| 3f（增量级联加速 + transition 快路径 + `offsetParent` 干净前缀复用），计划 cad5281e5 | **1,012 ms**（窗口 630，最小 **1,000**，范围 1,000–1,056） | 595 ms（窗口 227） |
| 3g（非生成盒伪元素过滤 + 强制几何延迟 `DisplayList`/`svg::drawings` + `svg::Cache` 保留），计划 7f9f1e58d | 1,027 ms（窗口 638，最小 1,005，范围 1,005–1,040；背景负载较重时对照 Electron 625–699 ms） | 625–699 ms（窗口 224–240） |
| 3h（紧凑内联规则桶 + 零分配匹配与组合子快路径 + 跳过空 `<style>`/无翻转视口全量重算），计划 5ca48de0a | **977 ms**（窗口 654，最小 **966**，范围 966–980，**5/5 全部 < 1 s**） | 633 ms（窗口 239，范围 623–641） |
| 3i（布局建树早退 + 消灭热路径 `format!` + `Arc<Style>` 跨重建缓存 + 增量分类记忆化），计划 eb0b2c85e | 1,008 / 1,014 ms（两轮 5 次，窗口 675 / 688，最小 **962**，warm-up 968；布局账单实降 **−35–38 ms**，但同期未改动阶段与 Electron 同步上浮 +26–37 ms） | 659 / 670 ms（窗口 245 / 252，范围 638–750） |
| 3j（Canvas 系统字体真惰性扫描 + `boa_gc` 8 MiB/2x 阈值与去重 DFS 追踪栈），计划 740c74e47 | **842 ms**（窗口 **578**，最小 **837**，范围 837–882，warm-up 883；**5/5 全部 < 885 ms**） | 648 ms（窗口 252，范围 637–690） |
| 3k（代码缓存 v5 字符串池/delta `source_map`/惰性 UTF-8/认证按需校验 + `sha2`/`hmac` `opt-level=3`），计划 f16caa8f0 | **768 ms**（窗口 **501**，最小 **752**，范围 752–802，warm-up 810；首轮背景波动 `cc1` 835 ms / 最小 779 ms 对照 Electron 709 ms） | 683 ms（窗口 270，范围 678–696） |
| 3l（`RegExp` `Rc<Regex>` + 短 Latin-1 栈扩宽 + `flags`/`test`/`match`/`replace` 快路径 + `ForInIterator` 无结果对象 `Stepper::ForIn`），计划 01fab32c4 | **693 ms**（窗口 **424**，最小 **671**，范围 671–710，warm-up **736** < Electron 742） | 620 ms（窗口 238，范围 613–634） |
| 3m（`Customs` 持久化增量覆盖层 + 跨 refresh 弱引用 `CustomsPool` + `Touch::Style` 剪枝 + O(N) 精确兄弟失效 + `Memo` 复用），计划 b0f4e42a6 | **628 ms**（窗口 **464**，最小 **615**，范围 615–647，**5 轮 4 胜 1 平全面反超 Electron 32 ms**） | 660 ms（窗口 252，范围 647–672） |
| 3n（`Step::Patch` 原地补丁 + 跳过不可见移除 + 懒建 `State::located` + 按需单点 `BoxQueryProvider`），计划 870e25f93 | **608 ms**（窗口 **453**，最小 **599**，范围 599–615，**5/5 全胜 Electron，中位数领先 53 ms**） | 661 ms（窗口 254，范围 643–693） |
| 3o（Boa `Array.prototype.concat`/`slice`/`forEach` 与 `Function.prototype.apply` dense/`UnmappedArguments` 快路径），计划 a4623f91a | **609 ms**（窗口 **458** / 最小 **436**，范围 602–637，**5/5 全胜 Electron，中位数领先 52 ms**） | 661 ms（窗口 255，范围 644–681） |
| 3p（主脚本与 GPUI 启动并发重叠 + `fs.promises.writeFile` 后台 FIFO 异步写盘 + `boa_gc` 初始阈值 `24 MiB`），计划 f878acff3 | **573 ms**（窗口 **419** / 最小 **404**，范围 **557–593**，**5/5 全部 < 595 ms，领先 Electron 77 ms**） | 650 ms（窗口 254，范围 637–676） |
| 3q（`GpuiMeasurer` 惰性 `FontFallbacks` + 零拷贝 `resolve` 查表 + BFC 精确 float 标脏 + `atoms`/`ghosts` 去重排 + 隐藏无 `id` SVG/伪元素过滤与 SVG 子元素增量重绘），计划 621ea7125 | **562 ms**（窗口 **424** / 最小 **407**，范围 **546–564**，**5/5 全部 ≤ 564 ms，领先 Electron 106 ms**） | 668 ms（窗口 246，范围 653–801） |
| 3r（Boa `RegExp[@@replace]` 流式回调零堆分配快路径 + `hasOwnProperty`/`in` 免描述符直查 + `JsObject::call` 原生函数直调与同 Realm 零交换），计划 829738fa7 | **561 ms**（窗口 **420** / 最小 **403**，范围 **545–600**，**5/5 全胜 Electron，领先 107 ms**） | 668 ms（窗口 267，范围 654–683） |

- 第一阶段（追踪点、逐项归因、基准脚本）：已合并（228868376）。
- 2b 经典脚本代码缓存：已合并（92c829e5e）。`app.js` 读回 73–106 ms，原编译 764 ms；声明全局的脚本（pixi、vim、cm-addons、turndown）Boa
  不能缓存，仍编译约 101–109 ms。
- 2a 级联（一至五轮）：已合并（3a26a468d，clippy 修复 a4a011faa）。Obsidian 样式表上整树级联 4,000 → 320–370 ms，加 50 行 2.7 s → 48 ms。
- 2a 第六轮（`electron/p46-cascade2`，共享继承自定义属性）：已合并（1e0366973）。整树级联 320–370 → 52 ms。
- 3a JS 采样分析器（`electron/p46-js-profile`，`VERVE_JS_PROFILE`）：已合并（7f0bbc085）。
- 3b 后台 JIT 编译（`electron/p46-jit-bg`，`VERVE_JIT_BACKGROUND`）：已合并（4c608eafc）。Cranelift 编译移到独立 `boa-jit` 后台线程，`t2` 阶段微任务从 756 ms 降至 272 ms、顶层脚本从 334 ms 降至 271 ms；笔记打开中位数 1,870 → 1,449 ms（−421 ms，窗口 930 → 785 ms）。
- 3c 几何快路径（`electron/p46-geom-fast`）：已合并（a282bb85b）。`offsetParent` 改为按需沿祖先链计算样式不触发布局，`scrollTop`/`scrollLeft`/`window.scrollX`/`window.scrollY` 增加零值快路径；强制布局由 52 次（152 ms）降至 27 次（109 ms），笔记打开中位数 1,449 → 1,397 ms（最小 1,337 ms，窗口 785 → 767 ms）。
- 3d 经典脚本带全局声明代码缓存（`electron/p46-script-globals-cache`）：已合并（0a946b3c5）。Boa 代码缓存格式升级至 v4，支持顶层 `var`/`function`/`let`/`const`/`class` 进缓存（仅跳过非严格 Annex B.3.2.2 块级函数声明）并按语义标志校验全局作用域指纹、全量校验后原子写入词法绑定。Obsidian 全部 22 个渲染器脚本与 8 个主进程脚本 100% `cache=hit`（原 4 个 `cache=skip` 全局脚本合计编译由 101.7 ms 降至 13.2 ms，渲染器总编译由 188.6 ms 降至 99.9–112.3 ms）；笔记打开中位数 1,397 → 1,305 ms（run 2–5 为 1,266 / 1,328 / 1,305 / 1,214 ms，窗口 767 → 693 ms，最小 649 ms）。
- 3e DirectWrite 只读字体集合查询（`electron/p46-font-lookup`）：已合并（49379e7c7）。在 Windows 上通过独立只读 `DWRITE_FACTORY_TYPE_ISOLATED` 工厂获取 `IDWriteFontSet`（`checkForUpdates = FALSE`）并缓存缺失哨兵 `FontId`，消除 Obsidian 跨平台字体栈首次解析连续触发约 20 次全系统字体刷新的问题；`t2` 阶段 `layout_frame` 由 110.0 ms 骤降至 **36.3 ms**（−73.7 ms），笔记打开中位数 1,305 → **1,121 ms**（范围 1,088–1,139 ms，窗口 693 → **617 ms**）。
- 3f 增量级联与动画检测加速（`electron/p46-cascade-fast`）：已合并（cad5281e5）。`Computed::refresh` 跨所有 root 复用单个 `Pass`/`Walk` 与 `Arc<Style>` 继承；伪元素样式缓存 + 非生成盒伪元素（如全局 `::selection`）`Arc::ptr_eq` 短路；按 subject 形状精准过滤 `:has()`（含单段 `:not(:has(...))`）与 `:empty` 失效传播（拆出 `css/reach.rs`）；`cascade::styles_along` 复用干净祖先缓存前缀；`Style::eq` 复用 `OnceLock` 哈希快速否定并给 `absorb()` 复用 `Compared`；`AnimationStore::restart_transitions`/`restart_animations` 对无活动/无配置节点零分配短路且 `all` 仅扫 `Style::plain()`。`cascade_bench` 全量级联 48 → 25 ms、切 `body` 类 75 → 26.5 ms、加 50 行 17.5 → 2.3 ms、改单节点类 2.6 → 0.2 ms；Obsidian `t2` 合计样式耗时由 477 ms 降至 **315.7 ms**（−161.3 ms：`style_forced` 326 → 215.2 ms、`style_frame` 150 → 100.5 ms、`offsetParent` 38 → 10.4 ms），笔记打开中位数 1,121 → **1,012 ms**（−109 ms，5 轮 1,056 / 1,000 / 1,015 / 1,012 / 1,011 ms）。
- 3g 延迟绘制与非生成盒伪元素过滤（`electron/p46-layout-lazy`）：已合并（7f9f1e58d）。`Impact::between` 与 `paints_only` 仅扫描 `Style::plain()`，`generated_changes` 忽略 `::selection` 等非生成盒伪元素；`svg::Cache` 跨短暂隐藏有界保留（上限 1,024）；`LayoutEngine::update_geometry` + `verve_dom::Document::set_svg_provider` 在强制几何读取时延迟 `DisplayList` 与 `svg::drawings` 构建。`t2` 阶段 `layout_forced` 由 101.5 ms 降至 **87.2 ms**（`t1` 由 90.0 ms 降至 65.9–77.2 ms，−14–24 ms）、`layout_frame` 由 35.3 ms 降至 **31.5 ms**（另有 ~8 ms 真帧构建迁至 `turn`），净省约 10 ms；测量期间本机背景波动较大（对照 Electron 同期由 595 ms 升至 625–699 ms），Verve 两轮 5 次实测中位数分别为 1,031 / 1,027 ms（最小 1,005 ms）。
- 3h 样式匹配与多余全量重算专治（`electron/p46-style-match`）：已合并（5ca48de0a）。12 B 紧凑内联 `BucketEntry`（预存首祖先 Bloom 位坐标与标记）、`:root`/`[attr]`/最稀有类分桶、零分配候选遍历与 `&Bloom` 借用（`MatchCache` 拆分为 `MatchMemo` + `Ancestors`）、单回溯轴零分配选择器链快路径、单 selector 级 `:hover`/`:active` 探测、`Cow` 借用属性零克隆比较、`Sheet` 共享 `Arc<Rule>`、以及空 `<style>` 与无 `@media` 翻转视口/配色切换跳过整树 `style_full`。`cascade_bench` 构建 `Styler` 4.95 → **1.80 ms**、整树级联 25.0 → **14.81 ms**（`Matching` 17.3 → **6.71 ms**，−61%）、切 `body` 类 26.5 → **17.39 ms**；Obsidian `t2` 阶段 `style_full` 由 **5 → 3**、`style_forced` 207.6 → **178.7 ms**（−28.9 ms）、`style_frame` 101.5 → **77.2 ms**（−24.3 ms）、`turn` 46.4 → **32.8 ms**（−13.6 ms），合计减负 **66.8 ms**；5 轮交替实测笔记打开中位数压入 **`977 ms`**（977 / 966 / 974 / 980 / 980 ms，5/5 全部 < 980 ms，同期 Electron 633 ms）。
- 3i 布局建树与属性解析专治（`electron/p46-layout-build`）：已合并（eb0b2c85e）。`verve-dom` 暴露 `Computed::style_arc` 与 `Snapshot::node_style` / `node_style_arc`；`verve-layout` 新增有界 `LayoutCache`（上限 2,048，以 `Arc<Style>` 指针 + 防 ABA `Weak<Style>` 跨重建缓存可缓存的 `BoxProps` 与 `TextStyle`，随 `(viewport, root_font_size, fonts_gen)` 失效），在 `tree::visit` / `flow::element` 先用零分配 `effective_display` 对 `display: none` / `inline` / `contents` 与透明元素早退不建 `BoxProps`，新增行内专用 `Paint::read_span`，用静态属性表消灭 `props` / `paint_style` / `background` / `mask` / `inline` / `tree` 中每节点 40+ 次 `format!` 分配，非 Grid 容器跳过 grid 解析、无边框边跳过宽度和颜色解析，`incremental::classify` 记忆化可见性并改栈式早退 `holds_svg`。Obsidian `t2` 布局账单实降 **35–38 ms（−30%–33%）**：`layout_forced` 中位数 `85.7` → **`56.6–59.7 ms`**（−26–29 ms，27 次）、`layout_frame` 中位数 `31.3` → **`21.8–22.1 ms`**（−9.2–9.5 ms，12 次），布局总耗时 `117.0` → **`78.3–81.8 ms`**。两轮 5 次实测（`build1` / `build2`）期间本机单核负载偏高叠加 fat-LTO 全程序代码排布微移，未改动的 `script`（`258.6` → `273.1–273.6 ms`）、`micro`、`style_forced` 与对照 Electron（`633` → `659–670 ms`）同步上浮，墙钟中位数录得 1,014 / 1,008 ms，但最安静轮已创 **`962 ms`** 新低（`build2` warm-up `968 ms`）。
- 3j Canvas 惰性字体扫描与 `boa_gc` 调优（`electron/p46-gc-canvas-fast`）：已合并（740c74e47）。`verve-dom` 的 `CanvasStore` 将 `fontdb::Database::load_system_fonts()` 推迟到首次文本绘制/测量（`fillText`/`strokeText`/`measureText`），避免 `pixi.min.js` 等仅创建离屏 canvas 做特性探测时触发全系统字体扫描；`boa_gc` 将初始回收阈值由 1 MiB 提升至 8 MiB、回收后按 2x 增长、在迭代 DFS `Tracer` 中对已标记对象提前去重，并对严重稀疏的 `pointers` 向量回收多余容量。Obsidian `t2` 阶段 `pixi.min.js` 的 `run_us` 由 `55.5` 骤降至 **`10.7–11.1 ms`**（−44.5 ms），`gc_runs` 由 **`16` → `4`**，`script` 总耗时 `263.4` → **`188.1–190.7 ms`**（−73–75 ms：`moment.min.js` `48.3 → 38.0 ms`、`i18next.min.js` `4.26 → 0.39 ms`、`app.js` `145.3 → 130.3–133.0 ms`），`micro` 总耗时 `244.0` → **`180.4–185.5 ms`**（−58–64 ms），`script + micro` 合计骤降 ~134 ms；5 轮交替实测（`E:\verve-test\p46\gc1`）笔记打开中位数压至 **`842 ms`**（837 / 842 / 840 / 880 / 882 ms，最小 **`837 ms`**，窗口 **`578 ms`**，同期 Electron `648 ms`），`startup` 内存抽测 `peak_ws` 91.1 MiB / `ws_idle` 84.1 MiB 表现正常。
- 3k 代码缓存 v5 与哈希提速（`electron/p46-code-cache-fast`）：已合并（f16caa8f0）。`boa_engine` 将代码缓存升级至格式 v5，引入全局字符串去重池、delta+zigzag `source_map`、固定宽度小端 `u32` 字符串/作用域/函数偏移表、惰性 UTF-8 `SourceText`（`spanned_source_text.rs` 单遍流式 `source_digest_utf8`，仅在 `Function.prototype.toString()` 时转 UTF-16），并新增零拷贝 `Script::from_code_cache_authenticated` / `Module::from_code_cache_authenticated`（启动时 `O(1)` 校验 Header、段边界、元数据与顶层 `code[0]`，嵌套函数在首次调用时再完整运行 `verify_bytecode` / 表索引 / 全局绑定校验，同时保留 `from_code_cache` 全量校验契约不变）；`verve` 在 `Cargo.toml` 中为 `sha2`/`hmac`/`digest` 启用 `opt-level = 3`（使 LLVM 将 `sha2` x86 SHA-NI 的 `schedule` 内联入 `digest_blocks`），并在 `src/code_cache_load.rs` 通过 HMAC-SHA256 认证后零拷贝移交 `Vec<u8>`。渲染器 `.pack` 体积由 `21.34 MB` 缩减至 **`16.41 MB`**（−23.1%）；22 个脚本 `compile` 总耗时由 `99.7 ms` 暴降至 **`15.11 ms`**（−84.8% / 提速 6.6 倍：`app.js` `73.0 → 10.27 ms`、`pixi.min.js` `9.70 → 1.36 ms`、`moment.min.js` `3.98 → 0.73 ms`）；5 轮安静交替实测（`E:\verve-test\p46\cc2`）笔记打开中位数压至 **`768 ms`**（802 / 763 / 752 / 768 / 777 ms，最小 **`752 ms`**，窗口 **`501 ms`** / 最小 **`492 ms`**，同期 Electron `683 ms`，差距缩窄至仅 `85 ms`）。
- 3l JS 引擎 `RegExp` 与 `ForInIterator` 热路径（`electron/p46-js-hotpaths`）：已合并（01fab32c4）。`boa_engine` 为 `ForInIterator` 接入无结果对象 `Stepper::ForIn`（消除每次 `for..in` 的 `next` `NativeFunction` 与每键 `{ value, done }` 对象分配），增加基于 `Shape` 与 `unique_property_count` 守卫的普通对象快路径（含 JIT `advance_quietly`、跳过无枚举键末端原型、以及迭代中修改对象/原型时精确回退完整规范慢路径）；`RegExp` 改为 `Rc<Regex>` 共享编译正则、非 Unicode 编译零临时 `Vec` 分配、短 Latin-1（≤ 128 B）栈上扩宽避开 `Rc<[u16]>` 与 TLS 读写，并基于实例模板 `Shape` 与缓存的 `RegExp.prototype` 槽位守卫为 `get_flags`、`test`、`@@match`、`@@replace` 提供原生快路径（跳过临时 Match Array，字面替换单遍 `CommonJsStringBuilder` 保持 Latin-1，无匹配零分配直返原串，篡改任意 getter/`exec`/`lastIndex` 严格回退规范路径）。Obsidian `t2` 阶段 `script` 耗时由 `198.2 ms` 降至 **`154.9–156.4 ms`**（−42–43 ms：`app.js` `138.4 → 102.9–103.8 ms`、`moment.min.js` `39.1 → 33.1–33.6 ms`、`pixi.min.js` `11.1 → 9.78–10.07 ms`），`micro` 中位数轮降至 **`167.8 ms`**，`gc_runs` 由 `4` 进一步降至 **`3`**；5 轮安静交替实测（`E:\verve-test\p46\js1`）笔记打开中位数压至 **`693 ms`**（690 / 710 / 671 / 700 / 693 ms，最小 **`671 ms`**，warm-up **`736 ms`** 首次反超 Electron `742 ms`，窗口 **`424 ms`** / 最小 **`409 ms`**，同期 Electron `620 ms`，热启动差距压至仅 **`73 ms`**）。
- 3m 样式失效精确化与自定义属性持久化增量层（`electron/p46-style-reach`）：已合并（b0f4e42a6）。`verve-dom` 将 `Style` 自定义属性（`--*`）改为父指针持久化增量覆盖层（`Customs` overlay 链，最大深度 8，带 `OnceLock<(usize, u64)>` 增量摘要与 LCA/零分配比对）及跨 `refresh` 弱引用驻留池 `CustomsPool`（顶层祖先如 `body` 重算后 `--*` 未变直接复用旧 `Arc` 指针，所有子孙保持 `Arc::ptr_eq` O(1)）；新增 `Touch::Style` 与 `RootMode::StyleOnly`（无 `[style]` 选择器或 `content: attr(style)` 时行内样式改动不波及兄弟，非继承/非自定义/非显式 `inherit` 属性改动直接剪枝不进子节点）；按父节点 O(N) 合并 `reach::roots` 兄弟展开并用 `+`/`~` 右侧目标与 `>` 直接父级形状精准过滤后续兄弟（非结构变更且无 `:nth(of)` 跳过前序兄弟扫描）；跨 `refresh` 复用颜色/数学 `Memo` 并消除 `normalize_colors`/`compute_math`/`set_declared`/`is_rtl` 冗余字符串分配，短行内样式（≤ 4 条）纳入 `shared` 缓存；拆分 `css/post.rs` 与 `css/selector/visit.rs`。`cascade_bench` 全量级联 `14.13–15.48` → **`11.32–11.85 ms`**（`Declarations` `2.12 → 0.36 ms`、`Interning` `0.31 → 0.02 ms`、`Parts` `0.98 → 0.60 ms`）、单元素切 class `0.23 → 0.08 ms`、加 50 行 `cm-line` `2.04 → 0.80 ms`；Obsidian `t2` 阶段样式重算总耗时由 `254.7–267.4 ms` 暴降至 **`86.8 ms`**（−167.9 ms / −66%：`style_forced` `173.8 → 57.4 ms`、`style_frame` `80.9 → 29.4 ms`）；5 轮安静交替实测（`E:\verve-test\p46\p12-final`）笔记打开中位数压至 **`628 ms`**（638 / 615 / 619 / 647 / 628 ms，最小 **`615 ms`**，同期 Electron `660 ms` / 647–672 ms，**全面反超 Electron 32 ms**）。
- 3n 原地布局补丁、懒定位表与按需单点几何查询（`electron/p46-layout-inc`）：已合并（870e25f93）。`verve-layout` 新增编译期穷举字段的 `BoxProps::same_structure`、跳过不可见 `display: none` 节点移除、`Step::Patch` 原地合并 `Paint` / `Holders` / 拓扑不变容器 `Restyle`（`taffy.set_style` 原地标脏并还原 `settled` 样式，不拆建 `BoxTree`），并在 `State` 上新增 `placed_fresh` 守卫使 `lay_out`/`replace_deferred` 在无选区时不再急切构建 `Located`（`blocks`/`spans`/`rects`），`client_box`/`offset_box`/`scroll_extent`/`rect` 直读 `state.painted` 并新增 `bounding_rect` / `inline_fragments`；`verve-dom` 与 `verve-electron` 新增 `BoxQueryProvider` 与 `Layout::deferred_tables`，彻底消除每次布局跨 crate 拷贝与重建全树 `rects`/`scroll_extents`/`fragments` 3 张 `HashMap`，且 `client*`/`offset*` 按需单点查询不再互相白算。注：Obsidian 启动期的 33 次 `layout_full` 均为增量插入新 DOM 子树导致的盒树拓扑变化（`Step::Patch` 主要惠及运行期交互改尺寸/混合编辑），而懒建 `State::located` + 按需 `BoxQueryProvider` 实打实省去 40 次全树表构建与拷贝，`t2` 阶段 5 轮中位数 `layout_forced` `48.6 → 46.2 ms`、`micro` `180.4 → 177.6 ms`、`frames` `23.1 → 22.4 ms`；5 轮安静交替实测（`E:\verve-test\p46\p13-final`）笔记打开中位数再降至 **`608 ms`**（615 / **599** / 608 / 602 / 610 ms，首次跌破 `600 ms`，同期 Electron `661 ms` / 643–693 ms，**5 战全胜并领先 53 ms**）。
- 3o `boa_engine` `Array` 与 `Function.prototype.apply` dense 快路径（`electron/p46-boa-array-apply`）：已合并（a4623f91a）。新增 `boa/core/engine/src/builtins/array/fast.rs`，基于默认 `Array` / 严格模式 `UnmappedArguments` 模板 `Shape`、原型链无索引属性与原生 `%Array%[@@species]` / 无 `@@isConcatSpreadable` 守卫，为 `Array.prototype.concat`（批量 `extend_from_slice` 保持 `DenseI32` 与普通非数组单元素快路径）、`Array.prototype.slice`、`Array.prototype.forEach`（自有数据属性直读）以及 `Function.prototype.apply` / `CreateListFromArrayLike`（`0` 参数零分配、`≤ 8` 参数栈数组零堆分配、`> 8` 批量拷贝并支持严格模式 `arguments`）提供 100% 规范等价快路径，任何原型/species/稀疏/Proxy 篡改严格回退规范慢路径。5 轮安静交替实测（`E:\verve-test\p46\p14-final`）：`frames` 5 轮中位数由 `22.40 → 21.14 ms`（−1.26 ms）、正常轮 `micro` 压至 **`169.2–169.9 ms`**（run4/run5，run3 出现一次 211 ms 后台 JIT 波动）、窗口最快 **`436 ms`**；外部墙钟中位数 **`609 ms`**（637 / 605 / 612 / 602 / 609 ms，较 3n 持平于噪声内，**5/5 全胜 Electron `661 ms`，中位数领先 52 ms**），说明当前 JS 剩余耗时（`script + micro ≈ 330 ms`）已分散到长尾函数执行与 JIT 热点中，单个内置方法边际收益已很小。
- 3p 启动关键路径并发化、异步磁盘写与 `boa_gc` 初始阈值调优（`electron/p46-startup-async-gc`）：已合并（f878acff3）。`verve-electron`/`verve-gpui` 在 `Hub::start_isolate` 创建 main isolate 后立即并发执行主入口脚本（与 `gpui_platform::application()` 48.8 ms 并发重叠，`AppEvent::Ready` 仍待 `ShellReady` 并在其前同步写入 `Displays` 确保 `screen` 先就绪）；`verve` 新增 `src/fs/async_io.rs`，在宿主安装事件循环 waker 时将 `fs.promises.{writeFile,appendFile}` 与回调版写盘卸载至共享 FIFO 后台线程 `"verve-fs-io"`（参数/权限/overlay 校验保持同步，完成通过 waker 投递）；`boa_gc` 将初始自动回收阈值由 `8 MiB` 提至 `24 MiB`（保留 2x 增长与低谷回落）。40 点追踪实测 `main_script_start` `76.4 → 34.1 ms`（−42.3 ms）、`create_window` `103.6 → 72.7 ms`（−30.9 ms）、`first_present` `419.6 → 375.2 ms`（−44.4 ms）；`t2` 阶段 `gc_runs` 由 `3 → 1`、`script` 5 轮中位数 `164.6 → 135.7 ms`（−28.9 ms）；5 轮安静交替实测（`E:\verve-test\p46\p15-final`）笔记打开中位数骤降至 **`573 ms`**（593 / **557** / 573 / 565 / 589 ms，**5/5 全部 < 595 ms，窗口 419 ms / 最小 404 ms**，同期 Electron `650 ms` / 637–676 ms，**领先 77 ms**）；空闲内存 `ws_idle = 249.6 MiB` / `peak_ws = 406.1 MiB`（同条件 Electron 4 进程总计 `ws = 436.9 MiB` / `peak = 438.3 MiB`，Verve 空闲内存低 43%）。
- 3q 布局、文本回退与增量判定精炼（`electron/p46-layout-shape-fast`）：已合并（621ea7125）。`verve-gpui` 的 `GpuiMeasurer::resolve` 仅解析主字体（`fallbacks: None`），改为在 `shape()` 首次遇到主字体之外的 run 或 `.notdef`（`glyph_id == 0`）时才按需构建并缓存 `FontFallbacks`（高 32 位区分共享主字体的不同回退链，低 32 位保真 `FontId`），避免 DirectWrite 为每个从未用到回退链的字重/斜体重复构造多字体 Unicode 范围表（首次 `resolve` 由 `3.80 ms` 降至 **`0.47 ms`**，后续每次字重/斜体由 `~2.9 ms` 降至 `< 0.05 ms`），并消除 `Page::resolved` 命中时的 `families.to_vec()` 拷贝及 `register` 丢弃已安装系统字体缓存；`verve-layout` 新增按 BFC 隔离收集的 `float_bfc_nodes` 取代全树标脏、`atoms::compute` 从第 2 轮起无变化即早退、`resolve_percent_padding`/`follow_ghosts` 仅样式实变才 `set_style`、`shifted_children` 零分配短路、`decorations_of`/`propagated`/`glyph_order` 快速路径，并将 `incremental::classify` 精炼为跳过隐藏无 `id` `<svg>` 与隐藏元素伪元素、`<svg>` 子图形元素增量失效 `drawings` 重绘以及非 `hoisted` 的局部 float 场景开放增量更新。Obsidian `t2` 阶段布局账单直接腰斩（−49.2%）：`layout_forced` `44.7 → 21.96 ms`（−50.9%）、`layout_frame` `20.0 → 10.89 ms`（−45.6%）、合计 **`64.7 → 32.85 ms`**（−31.85 ms），`layout_full` `33 → 22`、`layout_nodes` `3,783 → 3,014`；5 轮安静交替实测（`E:\verve-test\p46\p16-final`）笔记打开中位数降至 **`562 ms`**（564 / **546** / 562 / 560 / 564 ms，首次跌破 `550 ms` 且极差仅 18 ms，同期 Electron `668 ms` / 653–801 ms，**5 战全胜大幅领先 106 ms**）。
- 3r `boa_engine` 正则回调替换、属性存在性检查与原生函数直调快路径（`electron/p46-js-replace-hasown`）：已合并（829738fa7）。`RegExp.prototype[@@replace]` 在 `collect_fast_matches` 后改为流式直写 `CommonJsStringBuilder`（省去中间 `replacements` 向量），无捕获组且无命名捕获组的函数替换直接使用 3 元素栈数组调用回调并跳过 `make_groups`，多匹配带捕获组复用单个参数/捕获向量；`PropertyMap::contains_key_with_slot` + `JsObject::has_own_property` + `ordinary_has_property` 在 `ORDINARY_INTERNAL_METHODS.__get_own_property__` 守卫下直接查表不构造 `PropertyDescriptor`、不克隆属性值（保留 `in` 内联缓存 slot 与 Proxy/exotic 慢路径，`Object.prototype.hasOwnProperty` 与 `Object.hasOwn` 严格保留规范求值顺序）；`native_function::call_native_direct` 避免 `JsObject::call` 对原生函数做 `vm.stack` 往返压栈/弹栈，并在目标 `Realm` 与当前一致时跳过 `Realm` 克隆与 `swap_realm`。Obsidian `t2` 阶段 `script` 5 轮中位数由 `135.16 ms` 降至 **`130.95 ms`**（−4.21 ms：`moment.min.js` `33.78 → 31.90 ms`、`app.js` `80.72 → 78.84 ms`）；5 轮安静交替实测（`E:\verve-test\p46\p17-final`）笔记打开中位数 **`561 ms`**（600 / 573 / 561 / 557 / **545** ms，窗口 **420 ms** / 最小 **403 ms**，同期 Electron `668 ms` / 654–683 ms，**5 战全胜大幅领先 107 ms**）。
- 3r 完成后的渲染器账单（计划 829738fa7，`E:\verve-test\p46\p17-final\obsidian-trace\verve-run3.txt` `t2`，该轮 `561 ms`）：
  - **JS 顶层脚本 131.0 ms + 微任务 177.9 ms = 308.8 ms**（`gc_runs = 1`）；
  - **样式重算合计 85 ms**（`style_full = 3`）；
  - **布局重算合计 35.3 ms**（`layout_forced` 23.4 ms / 27 次 + `layout_frame` 11.9 ms / 13 次，`layout_full = 22`）；
  - **单轮事件循环 / 出帧 `frames` 20.4 ms**。

