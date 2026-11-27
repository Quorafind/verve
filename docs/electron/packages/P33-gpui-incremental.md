# P33 增量渲染与帧调度

**依赖**：P30（P31、P32 合并后再做最后的基准）  **规模**：M  **修改**：`crates/verve-layout/src/incremental.rs`（新）、`impact.rs`（新）、`trace.rs`（新）、`chunks.rs`（新）、`engine.rs`、`display_list.rs`、`props.rs`、`tree.rs`、`flow.rs`、`replaced.rs`、`paint.rs`；`crates/verve-dom/src/absorb.rs`（新）、`dom.rs`、`dom/marks.rs`、`state.rs`、`css/cascade.rs`、`css/styler.rs`、`css/selector.rs`、`animation.rs`、`css/animate.rs`（样式失效）；`crates/verve-gpui/src/dom_element.rs`、`dom_view.rs`、`plan.rs`、`bin/electron.rs`、`bench.rs`（新；任务书写的 `benches/` 改成了 `src/bench.rs`，见「状态」）、`frames.rs`（新）；`crates/verve-electron/src/renderer_guest.rs`（帧时钟）

## 目标

让 P30/P31 的"每次全量布局、全量出显示列表、全量回放"变成按变化增量进行，并把 `requestAnimationFrame` 的节奏
与显示器刷新对齐，达到：

| 场景（release，Windows，1080p，DPR 1.5） | 目标 |
|---|---|
| 2000 行列表（每行 3 个 span + 1 图标）滚动 | 60 fps，GPUI 帧时间 p95 < 8 ms，无掉帧 |
| 同一页面改一行文字（React setState） | 输入到上屏 < 16 ms，渲染器布局 < 2 ms |
| electron-quick-start 首帧 | 渲染器从 `Load` 到首个显示列表 < 40 ms（不含进程启动，P42 管总时间） |
| 空闲 | 两个线程 CPU ≈ 0（无动画、无定时器时不出帧） |

## 背景（先读）

- verve-dom：`Changes`（`nodes`、`restyled`、`partitions`、`removed`、`restyled_all`）、`Document::set_partition`、
  `FrameClock::Host`、`Document::frame(runtime, now)`、`Document::wants_frame()`、`Request::Frame`、`Snapshot`（`Arc`，克隆便宜）。
  verve-dom README 的 "Partitions" 一节：su-editor 用分区只重画设置页的一行。
- 参考（只读）：su-editor `view.rs` 末尾的 `DomView`（一个分区一个 GPUI view，`dirty` 标记，未变化时复用上一帧）。
- GPUI：`view.rs` 的 `AnyView::cached(style)` / `Entity::cached`（视图级缓存：未 `notify` 的视图复用上一帧的布局与绘制）、
  `window.rs` 的 `request_animation_frame`、`on_next_frame`、`refresh`；`WindowOptions.inactive_frame_interval`（失焦窗口降帧）。
- taffy：`TaffyTree::mark_dirty`、布局缓存（只重算脏节点祖先链）。

## 设计

### 1. 布局增量（渲染器线程）

- `LayoutEngine` 持久保留 taffy 树和 `NodeId ↔ taffy::NodeId` 映射（P30 已建）。
- 每次 `update(snapshot, changes)`：
  - `changes.removed`：删 taffy 节点与缓存。
  - `changes.nodes`（子节点变化或自身属性/文本变化）：重建该节点的 taffy 子节点列表；文本变化只使该块的
    `InlineLayout` 缓存失效。
  - `changes.restyled`：只把**影响布局**的属性变化（`display/position/width/margin/font-*/…`）转成 taffy `mark_dirty`；
    纯绘制属性（`color/background/opacity/box-shadow/visibility/cursor/outline/transform: translate`）**不重排**，只重出该节点的绘制项。
    建一张"属性 → 影响层级"表：`Layout` / `Paint` / `Composite`（opacity、translate 只改合成参数）。
  - `restyled_all`：保留树结构，所有节点重新取样式、全量标脏。
- **样式失效（P41 留给本包的决定）**：级联的粒度是「被改节点的父节点的子树」，在这之上的祖先不会重算。`:focus-within` 已由焦点切换处理（样式表里有这种规则时，只标焦点离开与到达的两条祖先链里不共有的祖先）；**`:has()` 没有处理**：某个后代变了，以它为条件的祖先样式保持旧值，直到本包做失效（对被改节点，找出能因它而变的 `:has()` 主体，重算这些主体的子树，而不是整份文档）。`getComputedStyle` 读的是同一份缓存（连接着的节点），所以本包的失效决定了它的答案。钉住这个缺口的测试是 `crates/verve-dom/tests/computed_cache.rs::a_has_rule_restyles_the_subject_when_something_inside_it_changes`（`#[ignore = "P33: :has() invalidation"]`，写着 Chromium 的答案）；本包让它通过时去掉 `ignore`。
- 塑形缓存：`(文本, FontKey, 字号, letter-spacing)` → `Arc<ShapedRun>`，LRU 上限 8 MB。断行结果按 (块, 可用宽度) 缓存。

### 2. 显示列表分块（Chunk）

- `DisplayList.chunks: Vec<Chunk>`，`Chunk { id: ChunkId, revision: u64, range: Range<usize> /* items 下标 */, bounds: Rect, translate: [f32; 2], opacity: f32, clip: Option<Rect> }`。
- 一个块 = 一个层叠上下文，或一个分区（`set_partition` 标记的子树），或一个滚动容器的内容。块内容只有在其节点有 Layout/Paint 级变化时才
  重生成并 `revision += 1`；只有 `Composite` 级变化时只改块头的 `translate/opacity`。
- 滚动容器内容是独立块：滚动只改块的 `translate`，不重生成项（滚动不触发布局、不触发重出显示列表）。P30 的契约是 `PushScroll { node }`/`PopScroll` 包住帧里的项（项按偏移为 0 摆放），
  偏移只在 `Scroller` 项里：块的 `translate` 就是 −offset(node)，块里的项在滚动时一个字节不变。
- 跨线程传递：`Arc<DisplayList>` 内的每个块的 items 也是 `Arc<[PaintItem]>`，新列表复用未变块的 `Arc`（零拷贝）。

### 3. GPUI 侧回放

- `DomElement` 为每个 `ChunkId` 保留一个缓存记录：上次的 `revision` 与（可选）GPUI 的视图实体。
- 方案 A（先做）：每帧全量回放所有可见块的 items（裁剪到视口外的块整块跳过：`bounds` 与可视区不相交就不画）。GPUI 的 `paint_quad/paint_glyph`
  只是往 scene 里压图元，几千个图元 < 1 ms。
- 方案 B（A 达不到目标时）：每个块对应一个 `Entity<ChunkView>`，用 `AnyView::cached(...)` 包起来；`revision` 变了才 `cx.notify()` 该实体，
  未变的块 GPUI 直接复用上一帧图元（su-editor 分区的做法）。块的平移/透明度用外层包装元素实现，不使 `ChunkView` 失效。
- 长列表：不需要特殊 API —— 视口裁剪 + 块缓存即可。页面自己做虚拟列表（react-window 等）时只有少量节点。

### 4. 帧调度

- **现状（P41 起）**：渲染器用 `FrameClock::Timer`，页面自己的 60 Hz 定时器出帧（窗口不绘制时不出），`RendererGuest` 在这个时钟下**忽略** `ToRendererInput::Frame`，所以shell 提前发 `Frame` 也不会重复出帧。本包让 shell 发 `Frame` 的同一个改动里，把渲染器改回 `FrameClock::Host`，并去掉这个忽略。
- 目标：渲染器用 `FrameClock::Host`：`requestAnimationFrame` 回调只在收到 `ToRendererInput::Frame { now }` 时跑。
- 渲染器发布的 `RendererView.wants_frame = document.wants_frame()`（有 rAF 回调、CSS 动画/过渡在跑、或 `Request::Frame`）。
- Shell：某窗口的 view `wants_frame` 为真时，在该窗口 `window.request_animation_frame()`；在 GPUI 的帧回调（`on_next_frame`）里给对应渲染器发
  `Frame { now }`（`now` 用 `performance.now()` 同一时钟：渲染器 Runtime 的时钟，Hub 提供换算），并画**当前**最新的显示列表（不等渲染器）。
- 渲染器收到 `Frame`：跑 rAF 回调 → 推进 CSS 动画（P22）→ `update` → 布局增量 → 发布。目标是在下一个 vsync 前发布；赶不上就画上一帧（不阻塞 GPUI）。
- 失焦/最小化窗口：GPUI `inactive_frame_interval` 设 1 s（与 Chromium 后台节流相近）；最小化或 `hide()` 时停止发 `Frame`，
  `document.visibilityState = 'hidden'`、`visibilitychange`（P13 的 `backgroundThrottling: false` 时不节流）。
- 没有任何变化与动画时两边都不出帧（空闲 CPU ≈ 0）：Hub 的 `set_shell_waker` 只在有新 view 时唤醒 GPUI。

### 5. 测量与追踪

- `--trace=<file>`（electron 可执行的命令行开关，P10 负责解析，本包负责写）：输出 Chrome Trace Event JSON（可用 `chrome://tracing` / Perfetto 打开），
  事件：`renderer.update`（快照）、`layout`（含脏节点数）、`display_list`（重生成块数）、`shell.paint`（图元数）、`frame`（vsync 间隔）、`ipc`（P12 可接入）。
- `VERVE_FPS=1`：窗口角落叠加帧时间曲线（GPUI `deferred` 绘制）。
- 基准 `crates/verve-gpui/benches/`（criterion 不引入，避免体积，用简单的 `#[test] #[ignore]` 计时）：
  `list_2000_scroll`（模拟 300 帧滚动，统计 p50/p95/max 帧时间）、`text_edit_latency`、`first_display_list`。

### 契约补充（第一阶段，实现时定下）

**属性影响表**（`verve-layout/src/impact.rs`，`Impact::of(property)`）。三级，取最高：

| 级别 | 属性 | 引擎怎么做 |
|---|---|---|
| `Composite` | `opacity` | 不重排；该盒的绘制项重出（`PushOpacity` 是显示列表里的一项，块头的 `opacity` 字段留给 GPUI 方案 B） |
| `Paint` | `background-color`、`background-image`、`border-{top,right,bottom,left}-color`、`box-shadow`、`outline-color`、`outline-style`、`outline-width`、`outline-offset`、`cursor`、`pointer-events`、`border-*-radius` | 不重排；只重出绘制项 |
| `Layout` | 其余所有属性（包括 `color`、`visibility`、`text-*`、`font-*`：行内内容的绘制数据存在 `InlineLayout` 里，改它们要重收集行） | 全量布局 |
| 无 | 自定义属性 `--*`（`var()` 已在级联里代入，值已体现在真正的属性上） | 不做任何事 |

引擎的判据是两层：先用这张表看改了哪些属性，再把该盒的 `BoxProps` 重读一遍，**除了 `paint`、`opacity`、`input` 之外任何字段不同就退回全量**。所以表错了只会慢，不会错。没有盒的节点（`display: none`、行内元素、文本节点）有 `Paint` 级变化也走全量，行内元素的外观存在父块的 `InlineLayout` 里。

除盒与样式之外引擎还读快照里的几样东西，它们变了也是 `Full`，不是靠改动的节点名出来的：`<canvas>` 的像素代（`CanvasFrame.generation`，只看显示着的画布；画布上画了东西节点本身没变）、`images`（按字节的 `Arc` 身份与尺寸，不是个数）、`base_url`、`image_sources`、`focused`、伪元素盒。`display: none` 里的改动只在下面都不成立时才 `Skip`：节点不在 SVG 命名空间、它的 `id` 没变、进出的子树里没有 SVG；因为绘图会从文档里任何位置拷贝 `<use>`、渐变、pattern 的目标（隐藏的图标精灵里的 `<symbol>`），那里的改动要出现在绘图里。

`LayoutEngine::update` 的层级：`Skip`（没有任何能到达盒的变化：`display: none` 子树里的改动、只改自定义属性）、`Replace`（只有滚动偏移变了，今天的 `replace()`）、`Paint`（上表）、`Full`（今天的全量）。`UpdateStats.relayout_nodes` 在 `Skip`/`Replace`/`Paint` 下为 0。**文本改动与结构改动（`changes.nodes`）仍是 `Full`**：taffy 树、`InlineLayout`、原子行内盒与 `settle` 的多遍修正（百分比 padding、图片比例、幽灵定位）彼此牵连，没有在不能跑测试的情况下做安全的子树重排；这条在「状态」里列为未完成。

**显示列表分块**。`DisplayList.items` 保持扁平（~130 处使用，其他包的测试也读它），`chunks: Vec<Chunk>` 是它的一个分区：`Chunk { id: ChunkId { node, phase, ordinal }, revision: u64, range: Range<usize>, bounds: Option<Rect>, cullable: bool }`。绘制器在「滚动容器或 `<body>` 的每个流内子块」处、每个这样的子块里文字开始处、以及这些循环结束处打切点（`phase` 0：该块的背景，1：块之后，2：该块的文字，3：文字之后）；`ordinal` 区分同一 (node, phase) 的多次出现。`revision` 在块的项与上一个列表里同 `id` 的块完全相等时沿用（`PartialEq` 比较，不是靠记账），不等才取新号。`bounds` 是块内各项 `PaintItem::extent()` 的并集（项所在 frame 的坐标）；`extent()` 包括 `Hitbox`（没有可画的东西的盒照样接指针，块被整块跳过就没了命中），盒阴影按 GPUI 的画法算（`blur_radius` 是偏差，画到 3 倍），所以 `bounds` 对「可见」是完备的（`tests/incremental.rs` 的完备性测试守着）；`cullable` 表示块里的 `Push*`/`Pop*` 自成配对且没有滚动 frame，GPUI 只整块跳过 `cullable` 且在视口与当前裁剪之外的块（`DisplayList::placed_within`，`plan::plan_within`）。**与本文「Arc 复用」「translate/opacity/clip」的出入**：块体不另存一份 `Arc<[PaintItem]>`，因为 `items` 仍是扁平的唯一一份；复用靠块的 `revision` 稳定，由 shell 的按块缓存用。块头没有 `translate`/`opacity`/`clip`：滚动的平移由回放按 `Scroller` 项和 shell 自己的偏移算（P30 的契约不变）。**因此一次滚动重建的块不是 0 个而是装着该容器 `Scroller` 项的那一个**（`Scroller.offset` 在项里）：那块的 `revision` 变，其余的不变。

**`revision` 的含义（方案 B 要用它之前先读）**。它只说「这一块的项与同名的上一块相等」。它**不**包含：块之前打开、块里才关的效果（`PushOpacity`/`PushClip`/`PushScroll` 在更早的块里；`<body>` 设了 `opacity: .5`，每个子块都保留原来的 revision）；块在列表里的位置（块前面插进一块，后面的块 `range` 变而 `revision` 不变）。`DisplayList::with_frames`（动画图片）给每个块重新取号，引擎自己的下一个列表又是原来的号：不能拿这两种列表的 revision 互相比。所以按 revision 缓存的东西（方案 B 的块纹理）键必须是 `(revision, 块开头处所处的 Under：裁剪、滚动、不透明度、frame)`，并且只在同一来源的列表之间比。现在没有任何缓存按它取值，引擎自己只用块的 `(id, revision)` 序列判断列表有没有变（`replace()` 不再把两张 `items` 整个比一遍）。

**样式失效**（`verve-dom`，`Computed::refresh`）。一个被改的节点不再重算它父节点的整棵子树，而是**自己连同它的整棵子树**：不因为「某节点的样式重算出来没变」就不往下走。后代的样式不只是父节点样式的函数，它读别处：`fieldset:disabled` 之下的输入框、`:read-write`、`:root` 的字号（`rem`）、`select` 选中的 `option`、`<slot>` 的备用内容、摘下来改过又放回去的子树。`Changes.nodes` 里的节点都是这样的「被改」节点，只有下面的例外。
- 兄弟：样式表里有 `+`、`~`、`:nth-*`、`:first-child` 等时，被改**元素**在 DOM 里的兄弟（不是扁平树里的：`+`、`~`、`:nth-*` 读 DOM 兄弟，不读插槽里的相邻）也连同整棵子树重算；子节点列表变了（`Dom::mark_children`，`Touch::Children`）的节点，它的各子元素也重算。`:has()` 参数里面的兄弟选择器不算（它们只让主体的匹配变，主体走下面的祖先链）。
- 祖先、`:has()`：样式表里有 `:has()` 时，被改节点的每个祖先（DOM 的链与扁平树的链并起来）都可能是某条规则的主体，**各自只重算自己，样式变了才往下**（`Reached.own`，一条链，深度级别的量）。有 `:has(+ x)`/`:has(~ x)` 时，被改节点和各祖先前面的兄弟也是主体。
- 规则**从 `:has()` 所在的复合选择器继续往别处走**（`.callout:has(.x) > .title`、`.a:has(.x) + .b`，`:has()` 不在最右的复合选择器里）时，主体变了，它的子树与兄弟跟着变，所以这样的祖先要连同兄弟和整棵子树重算。`Styler` 记下这类复合选择器（去掉伪类，只剩标签、`id`、类、属性：`Features::anchors`），祖先能匹配其中之一才按整棵算；否则只算自己。`:empty`、`:active` 一样处理。**所以样式表里 `:has()` 的代价取决于它们的锚点能匹配多少元素**：锚点是 `.callout`、`.cm-line`、`section` 这样的，只有那些元素整棵重算；是 `div` 或 `*` 这样的，则任何改动都让文档整棵重算。
- `:empty`：文本节点的数据变了（`.data`、`appendData`），或子节点列表变了，它的父元素按主体重算（见上）。
- `:active`：按下与松开（`Dom::set_active`）时，被按元素本身被改，它的每个祖先按 `Touch::Subject` 重算（`:active` 对它们也成立）。只在样式表里有 `:active` 规则时才标祖先。
- shadow 宿主：被改节点的父节点有 shadow 树、或被改的是子节点列表变了的宿主时，宿主连同它的 shadow 树整棵重算（节点被分到哪个插槽、插槽空了显示备用内容，都跟着变）。
- `:focus-within` 照旧由焦点切换处理。
- 守卫：`tests/restyle_oracle.rs` 在种子化的随机编辑与列出的编辑（上面每一条）之后，把每个节点缓存的样式与「从头级联一遍」比较（`Document::restyle_disagreements`），用两份样式表：一份有组合器、`:has()`、`:nth-child(of)`、`:empty`、`:active`、属性选择器、`:not(.a .b)`、`::before` 的 `attr()`；一份没有组合器。

## 接口契约

- `DisplayList` 追加 `chunks`（P30 已预留字段）与上述 `Chunk` 结构。
- `RendererView.wants_frame` 语义如上；`ToRendererInput::Frame { now }` 的 `now` 是渲染器时钟的毫秒。
- `LayoutEngine::update` 返回 `UpdateStats { relayout_nodes, rebuilt_chunks, reused_chunks, shaped_runs, cache_hits }` 供 trace 使用。

## 步骤

1. 先做 trace 和基准（没有测量不做优化），记录 P30/P31 全量版本的基线数据写进本文"状态"。
2. 属性影响层级表 + 布局增量。
3. 显示列表分块与 `Arc` 复用；滚动只改平移。
4. GPUI 侧视口裁剪（方案 A），测；不达标再做方案 B。
5. 帧时钟：`wants_frame`、`request_animation_frame`/`on_next_frame`、后台节流、`visibilitychange`。
6. 复测并把结果表填进"状态"。

## 验收

- `cargo test -p verve-layout --test incremental`：改一个节点的 `color` → `relayout_nodes == 0`、只重建一个块；改 `width` → 只有其祖先链重排；
  滚动容器滚动 → `rebuilt_chunks == 0`。
- `cargo test -p verve-gpui -- --ignored list_2000_scroll` 在 release 下 p95 < 8 ms；结果写入 PR。
- 夹具 `tests/electron/apps/list2000/`：手动滚动无可见卡顿；`--trace` 输出可被 Perfetto 打开。
- 空闲页面 10 秒内 GPUI 线程与渲染器线程 CPU 时间 < 50 ms（用 trace 或系统计数器测）。

## 不做

GPU 合成层/离屏纹理缓存（GPUI 不提供）、多线程布局、平滑滚动动画（v1 滚轮即时滚动；`scroll-behavior: smooth` 由渲染器在多帧内插值 `apply_scroll` 实现，可选）。

## 状态

（实现者完成后填写：基线数据、优化后数据）
