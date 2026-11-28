# P33 增量渲染与帧调度

**依赖**：P30（P31、P32 合并后再做最后的基准）  **规模**：M  **修改**：`crates/verve-layout/src/incremental.rs`（新）、`shaping.rs`（新）、`place.rs`、`lib.rs`、`impact.rs`（新）、`trace.rs`（新）、`chunks.rs`（新）、`engine.rs`、`display_list.rs`、`props.rs`、`tree.rs`、`flow.rs`、`replaced.rs`、`paint.rs`；`crates/verve-dom/src/absorb.rs`（新）、`dom.rs`、`dom/marks.rs`、`state.rs`、`css/cascade.rs`、`css/styler.rs`、`css/selector.rs`、`animation.rs`、`css/animate.rs`（样式失效）；`crates/verve-gpui/src/dom_element.rs`、`dom_view.rs`、`plan.rs`、`bin/electron.rs`、`bench.rs`（新；任务书写的 `benches/` 改成了 `src/bench.rs`，见「状态」）、`frames.rs`（新）；`crates/verve-electron/src/renderer_guest.rs`（帧时钟）、`beat.rs`、`headless.rs`、`page_layout.rs`；`crates/verve-gpui/src/window.rs`、`shell.rs`、`screenshot.rs`（测试）；`crates/verve-dom/src/layout_provider.rs`、`window_state.rs`；测试 `crates/verve-layout/tests/incremental.rs`、`behavior.rs`、`crates/verve-gpui/tests/real_frames.rs`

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

- **现状（P41 起，本包之前）**：渲染器用 `FrameClock::Timer`，页面自己的 60 Hz 定时器出帧，`RendererGuest` 在这个时钟下**忽略** `ToRendererInput::Frame`。本包让 shell 发 `Frame` 的同一个改动里，把渲染器改回 `FrameClock::Host`，并去掉这个忽略与 Timer 时钟在渲染器里的用法（`verve-dom` 里的选项仍在，默认值）。
- 目标：渲染器用 `FrameClock::Host`：`requestAnimationFrame` 回调只在收到 `ToRendererInput::Frame { now }` 时跑。
- 渲染器发布的 `RendererView.wants_frame = document.wants_frame() && !document.is_hidden()`（有 rAF 回调、CSS 动画/过渡在跑，或 `Request::Frame`；页面不可见时没有）。`Request::Frame` 只给 verve-dom 的嵌入者，渲染器不把它转给主进程（每次 `requestAnimationFrame` 都发一条消息是浪费）。
- Shell：某窗口的 view `wants_frame` 为真时，用该窗口的 `on_next_frame`（**不是** `request_animation_frame`：它读 `Window::current_view()`，在视图之外调会 panic）要一帧，下一帧到来时给对应渲染器发 `Frame`，并画**当前**最新的显示列表（不等渲染器）。一次只要一帧，每个窗口一个令牌。
  `Frame.now` 不被读（shell 发 `0.`）：渲染器用自己的时钟（`verve::now`，即 `performance.now()` 的时钟）跑 `Document::frame`，所以没有 shell 与渲染器之间的时钟换算。
- **GPUI 不画的窗口**（Windows 不给不可见窗口 `WM_PAINT`，`on_next_frame` 的回调不跑）：`show: false` 且 `paintWhenInitiallyHidden` 为默认值的窗口、`backgroundThrottling: false` 的隐藏窗口、离屏页面，它们的页面可见，Electron 照常出帧。shell 在窗口不可见或最小化时，另用定时器发 `Frame`（`on_next_frame` 仍在，先到的拿令牌；窗口在等帧期间被隐藏时定时器接手）。速率照 Electron 39.8.10 的实测：`backgroundThrottling: false` 的页面 60 Hz、`document.hidden` 为假；`show: false` 从未显示过的窗口（`paintWhenInitiallyHidden` 默认）在首次绘制（加载后约 300 ms）前 60 Hz，之后每秒一帧，`document.hidden` 为假，显示后立即回到 60 Hz；显示过又隐藏的窗口页面是 hidden 的，没有帧。页面不要帧时两者都停，空闲 CPU ≈ 0。
- 渲染器收到 `Frame`：跑 rAF 回调 → 推进 CSS 动画（P22）→ `update` → 布局增量 → 发布。目标是在下一个 vsync 前发布；赶不上就画上一帧（不阻塞 GPUI）。
- 失焦/最小化窗口：GPUI 的 `inactive_frame_interval` 设为 `None`（它的「inactive」是没有焦点，Chromium 不节流可见但没焦点的窗口）。页面不可见（`backgroundThrottling` 开着时窗口最小化、`hide()` 或以 `paintWhenInitiallyHidden: false` 开始）：`document.visibilityState = 'hidden'`、`visibilitychange`、没有帧；`backgroundThrottling: false` 的页面不变（见上）。Chromium 只节流**脚本定时器**：不可见页面的 `setTimeout`/`setInterval` 每秒才跑一次（`HIDDEN_BEAT`），消息（`MessageChannel`、`postMessage`）、图片 `load`/`error`、`setImmediate`、`popstate`、`scroll` 事件、`requestIdleCallback` 与微任务照常跑（`Timer.throttle`，仅 `setTimeout`/`setInterval`/`AbortSignal.timeout`/`timers/promises` 置位）。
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

### 契约补充（第二阶段）

**文字与结构改动不再一律 `Full`：重读持有行内内容的块**（`incremental.rs` 的 `Step::Holders`，`LayoutEngine::update`）。引擎保留 `BoxTree` 与 taffy 树，只把「行内内容变了的块」的 `Ifc` 换掉，对它的祖先链 `mark_dirty`，再照 `Full` 的同一条路径走（`settle`、`place`、绘制器、分块），所以结果与从头布局是同一份，差别只在没有重建盒树、没有重读全部样式、没有重新塑形没变的文字。条件**全部**成立才走这一步，任何一条不成立都是 `Full`：
- 变了的节点只是：文字节点（数据变了、新来的、摘下的）；只有子节点列表变了的元素（属性、`draft`、`checked`、`selected` 都没变，也不是 shadow 宿主或 `<slot>`：扁平树的子节点就是 DOM 的子节点）；以及被重新计算样式、自己没有盒的元素（`color`、`font-*`、`text-decoration`、`display: inline` 的 `span` 的任何属性）。这些节点沿 DOM 的父链向上找到的第一个有盒的节点，就是要重读的块；
- 该块是「持有者」：自己的盒（不是匿名盒、不是原子行内盒），taffy 叶子上有 `Ifc`，没有子盒（没有原子行内盒、没有块子盒、没有脱离文档流的盒），不是表单控件（`draws_itself`），自己与祖先里没有 `select`/`option`/`optgroup`/`datalist`（`<select>` 的大小读选项的文字），祖先里也没有原子行内盒（行内块里的块：原子的大小是上一次量出来的，重读不会再量它，包着它的那一行就留着旧的高度；`holder_of` 沿 `parent` 链查）；
- 重读该块的 `BoxProps`（`read_props`）与旧的 `same_but_looks`：除外观外一个字段也不能变，否则（宽度、字号换算出的长度、`display`……）是 `Full`；
- 重读它的行内内容（与 `build_content` 同一段代码）仍然全是行内步骤（文字、行内元素、`<br>`、生成的文字），仍然有可画的内容；出现块、原子行内盒、脱离文档流的盒就是 `Full`；
- 整棵树里没有浮动（`BoxTree::floats`）：taffy 的缓存只按节点的输入记，不记它所在的浮动上下文，命中时跳过它里面浮动的摆放，所以没脏的块丢掉浮动、或留着旧的避让位置，有浮动一律 `Full`；
- 没有别的改动：同一次更新里有 `Paint`/`Composite` 级的改写、画布代变了、`images`/`base_url`/`focused`/伪元素变了，都是 `Full`（第一阶段的规则不变）。

`settle` 为百分比 `padding`、图片比例、幽灵定位改过的 taffy 样式，在重算之前先还原成 `props.style`（样式不同才还原，还原会让祖先链变脏），这样热启动的 taffy 与新建的 taffy 对同一份输入给同一个结果（上面的两条排除——原子行内盒的祖先、浮动——是这句话成立的前提；没有浮动时，taffy 的缓存只会命中输入完全相同的节点）。冷路径自己的后续几遍（原子行内盒的第 2 轮起、`settle` 的重算）也一样：有浮动时每遍都先把所有节点标脏，`layout_alone` 先把原子盒以下的节点标脏；原子盒只有在这一回没有跑过 `layout_alone` 时才沿用「同宽就不再量」的捷径（否则 `settle` 的第二遍会把原子盒留在最大内容宽度的布局上）。`UpdateStats.relayout_nodes` 是重读的块数加上它们的祖先链上的盒数。显示列表仍整张重画（`place` 与绘制器照旧整走一遍），靠块的 `revision` 沿用让下游只看到变了的块：**绘制器的增量留给以后**，目标「布局 < 2 ms」指的是 `LayoutEngine` 里 `build` 与塑形的那一段，不含 `place` 与绘制。

**塑形缓存**（`verve-layout/src/shaping.rs`）。`CachedMeasurer` 包着引擎拿到的 `TextMeasurer`：`(文本, FontKey, 字号)` → `Arc<ShapedRun>`，LRU 上限 8 MB（按文本字节与字形个数估算），超出时淘汰最久没用的一批。`letter-spacing` 与 `word-spacing` 不进键：塑形不读它们，加在 `stops_of` 里。`UpdateStats.shaped_runs` 是这次更新里没命中缓存、真正塑形的次数，`cache_hits` 是命中的次数。断行结果按 (块, 可用宽度) 缓存早已在 `Ifc.laid`（一个块的 `Ifc` 在它的内容没变时跨更新保留）。

**滚动偏移移出显示列表项**（P30 契约的变更）。`PaintItem::Scroller` 不再带 `offset`；`DisplayList` 新增 `scrolls: HashMap<NodeId, [f32; 2]>`，是每个「框」（`PushScroll` 的容器）的当前偏移，没有的按 `[0, 0]`。`PushScroll { node }` 的回放、`placed`、`resolved_scrollers`、`wheel`、命中测试都从这张表读，`offset_of`（shell 的预测）照旧优先。**一次纯滚动**（只有框的偏移变了，没有粘性定位的盒，变了的容器都是框；有选区也一样，选区的矩形相对它所在的块，由绘制器按盒的位置平移，与框的偏移无关，插入点也是选区，编辑器里总有一个）引擎不重走 `place` 与绘制器：新列表与旧列表共用同样的 `items`、`chunks`、`rasters`，只有 `scrolls` 与 `revision` 不同，`rebuilt_chunks == 0`、`relayout_nodes == 0`。`rects`、`spans`、`blocks`（几何查询读的、带滚动的坐标）改成第一次被问到才算（`OnceLock`），所以脚本不读几何的滚动一帧里一次 `place` 也不做。Electron 的渲染器走的是 `PageLayout::settle_scroll`：它不收集全部盒的矩形，只记下偏移、通知观察者，并把文档的**矩形**标成过期（`Document::invalidate_layout` 设 `rects_stale`，**不**丢掉 `laid`）。`laid` 留着，所以每个回合开头的 `Document::ensure_layout`（`publish`、`wheel`、`scroll`、`caret_rect`）在一次纯滚动之后什么也不做，布局提供者（整张 `Layout` 加五张表）不跑。只有读**矩形**的读者看 `rects_stale`：`getBoundingClientRect`、`getClientRects`（`painted`、`fragments_of`）、命中测试、IntersectionObserver，它们才让提供者重新放置（引擎在那时第一次 `place`）。与滚动无关的读者不看它：`scrollTop`/`scrollLeft`（`set_scroll_offsets` 已写进文档）、`scrollWidth`/`scrollHeight`、`client*`/`offset*`、ResizeObserver（只比宽高）、范围与插入点（引擎自己答，引擎自己惰性放置）。`client*`/`offset*` 经 `LayoutEngine::geometry`，它读粘性盒的偏移，所以它们在滚动后的第一次读会让**引擎**放置一次（提供者仍不跑）。`page_layout.rs` 的 `a_wheel_places_nothing_until_a_script_asks_where_a_box_is` 跑 `publish` 开头的 `ensure_layout` 与 `scrollTop`，再断言 `LayoutEngine::is_placed` 为假；`crates/verve-electron/tests/scroll_bench.rs` 量整条路径（`RendererGuest::input`、`tick`、`publish`）。有粘性盒、或非框的容器（`overflow: hidden` 被脚本滚动，偏移在项的位置里）仍走 `replace()`。

**第三阶段：滚动的剩余开销与插入点**。（1）`DisplayList` 的 `items`、`chunks`、`rasters`、`vectors` 是 `Arc<Vec<_>>`：一次纯滚动做出的新列表与旧列表共用它们（`Arc::ptr_eq`），不再按项克隆（两万项的页面上，克隆是滚动里最大的一块）；要改它们的人用 `Arc::make_mut`。（2）每次布局（`lay_out`）算一次 `Scrollers`（会滚动的盒的下标，加页面内容的范围），滚动、`place`、`apply_scroll` 只看这几个盒，不再为每次滚动走遍所有盒（`page_extent` 原来每次滚动整树走两遍）。（3）`DisplayList::wheel` 先只走点所在的块（`walk` 带窗口，`1 × 1` 的窗口会跳过不含这一点的块），且只放置命中盒与滚动器；只有这一遍找到了目标、并且目标本身（若它是框：命中盒是边框盒、滚动器是内边距盒，可以在不同的块里）、目标所在的每一层框与页面的滚动器都在这一遍里出现，才采信，否则（含「没有任何容器能再动」）整张列表重走一遍，所以结果与整走一遍相同（`incremental` 测试逐步比较）。（4）`PageImages::sync` 只在 `items` 变了时才看列表里有没有图片；没有图片的列表每次滚动不再整走两遍 `placed`。（5）**插入点不放置页面**：`LayoutEngine::range_rects` 对折叠的范围（插入点）只取它所在的块（沿扁平树（`flat_parent`，插槽的内容在插槽下排版）找到它上面第一个有盒的祖先，它必须是持有者、并且它的行里有这个文字节点的片段，否则（行内弹性盒、里面有块的行内块、没有找到）以及结果为空时走整张布局），块的屏幕位置由布局位置减去它上面各个盒的滚动偏移、加上它与祖先的 `transform` 平移得到（`place::screen_of`，与 `place` 同一条递推，只走这条链）；链上有粘性盒时返回 `None`，走整张布局。所以焦点在可编辑元素里、有（折叠的）选区时，每次滚动之后的 `caret_rect` 不再让引擎放置一次。非折叠的范围仍走整张布局：范围之间可能夹着别的块（原子盒、浮动里的文字），只看一个块会漏。`incremental.rs` 的两个测试把插入点与从头布局的结果逐值比较（嵌套滚动、`transform`、绝对与固定定位），`scroll_bench` 增加「有焦点的 contenteditable 与插入点」一栏。

### 契约补充（第四阶段）

真实窗口（总控在 list2000 上量）说明：`:hover` 变化在鼠标下要 ~300 ms，一次滚轮在鼠标停着时每刻都带一次 hover 更新，滚动就落后于 Electron；`text_edit_latency_with_atoms` 353 ms。原因是读代码找到的（没有运行）：（0）`:hover { background: #eee }` 用的是**简写**，样式里于是多出 `background`、`background-position`、`-size`、`-repeat`、`-origin`、`-clip` 这几个键（原来的样式没有它们），而影响表只认 `background-color`/`background-image`，其余全是 `Layout`，所以 `Impact::between` 说这次 hover 是 `Layout`，引擎 `Full`：重读全部盒的样式（~114 ms）加整页布局（~243 ms），与总控量到的两个数吻合。（1）`Step::Paint` 之后的 `replace()` 对整页 `place`、整页重画、再逐块比较，`:hover` 虽是 Paint 级，代价仍是一次整页重画；渲染器的布局提供者（`PageLayout`）每次文档变化又收集整张 `Layout`（`engine.rects()` 在滚动之后要整页放置一次）；`same_inputs` 把任何 `focused` 变化当 `Full`。（2）`holder_candidate` 要求持有者「没有子盒」，而原子行内盒是持有者的子盒（`flow.rs` 的 `fill` 把它们放进 `children`），所以旁边有一个行内块、图片或行内弹性盒的块永远不是持有者，每次编辑都是 `Full`；`reread_inline` 也只认纯行内步骤。

**步骤 1：`:hover` 与别的 Paint 级变化只重画自己所在的块。**
- **影响表**：只设置已在 `Paint` 里的东西的简写键也是 `Paint`：`background`、`background-{attachment,clip,origin,position,position-x,position-y,repeat,size}`、`border-color`、`border-radius`、`outline`（`border`、`border-width`、`border-style` 仍是 `Layout`）。表错了只会慢，不会错：`patches` 重读 `BoxProps`，除外观外任何字段不同仍是 `Full`。
- `Step::Paint` 经 `LayoutEngine::repaint`：改写盒的 `props` 后，若变化「平静」（`opacity`、`visibility` 没变，新旧都没有 `outline`：轮廓画在所在层叠上下文的末尾，不在盒自己的块里）且文档的滚动偏移就是盒摆放时的偏移，就只重画盒所在的块（chunk），其余块一项不动；否则就是原来的 `replace()`（整页）。结果与从头布局相同，由种子化测试逐步比较。
- 每个 `Chunk` 记下它开始处打开着的效果栈（`entry`：裁剪、滚动框），所以一个块可以单独重画：`paint::repaint_chunks` 用 `entry` 起一个绘制器，只做 `paint_box(块)` 与 `flow(块)`，且只在这些条件**全部**成立时才用它的结果：从该盒到「滚动容器或页面的直接子块」这一路上每个盒都在普通流里、不是浮动；这个块里没有滚动容器、表单控件；它上面没有 `opacity < 1` 的盒；没有浮动、没有待画的轮廓、没有渐变光栅或图片（新旧项里都没有）；画完时打开着的效果栈与下一块的 `entry` 相同。任何一条不成立就整页重画。块的位置用 `ChunkId { 盒, phase 0, ordinal 0 }` 找，新项与旧项相同的块保持旧的 `revision`。
- `UpdateStats.moved`：这次更新有没有可能动了盒、尺寸、范围或行。`lay_out`、`replace` 与真的动了东西的 `scroll` 置真；`Skip`、`repaint`、没有位移的滚动为假。`Layout` 新增 `kept`：渲染器的布局提供者在「`!moved` 且 `changes` 非空」时返回 `kept: true`，文档（`Document::lay_out`）就不读也不重建那几张表，`rects_stale` 也保持不变（滚动之后过期的矩形仍在下一次读矩形时重新取）；`changes` 为空是「读过期的矩形」，仍整张收集。
- `focused` 变化只在新旧焦点节点里有会自己画的盒（`draws_itself`：表单控件，画插入点与聚焦的样子）时才是 `Full`；没有盒或盒不自画的节点（`div[tabindex]`、链接），`:focus`/`:focus-within`/`:focus-visible` 只经重新计算的样式。`:active` 与改 class 本来就经 `changes.restyled`。
- `hover_latency` 与 `wheel_under_a_still_pointer` 两个基准（`bench.rs`），目标：list2000 上一次 hover 变化 < 2 ms。

**步骤 2：旁边有原子行内盒的编辑。** 持有者可以有子盒，只要它们全是原子行内盒（`holder_candidate`）；`reread_inline` 接受 `Step::Atomic`，并要求它们就是持有者现有的那些原子盒、同样的顺序（节点相同，个数相同），否则返回 `None`，回到 `Full`。`install` 把旧 `Ifc` 里每个原子的 `size`、`baseline`、`avail`、`min_width`、`max_width` 带到新的 `Ifc` 上，所以 `size_atoms`（`clean` 且 `atom_sized` 等于给它的空间）一个也不再量，`retarget_atoms` 只在块的宽度真变了时才改 `avail`。原子盒里面的编辑仍是 `Full`（`inside_an_atom`）：原子盒的大小是上一次量出来的，重读不会再量它。

- `DisplayList` 追加 `chunks`（P30 已预留字段）与上述 `Chunk` 结构。
- `RendererView.wants_frame` 语义如上；`ToRendererInput::Frame { now }` 的 `now` **不被渲染器读**（shell 发 `0.`，渲染器用自己的时钟）。
- `LayoutEngine::update` 返回 `UpdateStats { relayout_nodes, rebuilt_chunks, reused_chunks, shaped_runs, cache_hits }` 供 trace 使用。

### 契约补充（第四阶段，后半）

**滚动之后的第一次 hover 不放置页面。** 原因（读代码找到的，没有运行）：滚动只把 `State.located`（`rect`、`blocks`、`spans`、`rects`）清空，`repaint_chunks` 却从 `located().placed` 取绘制器要读的位置，第一次 hover 于是整页 `place` 一遍（~105 ms）。绘制器只读 `Placed` 的 `paint_rect`、`frame`、`content`，而一次只动框的滚动（`scroll()` 的快路径：没有粘性盒、没有非框容器动、框的集合没变）按定义不改变它们（`paint_rect` 是框内、各框取偏移 0 的坐标）。所以引擎另存 `State.painted: Arc<Placed>`：`lay_out` 与 `replace` 与 `located` 共用同一份，滚动不丢它；`located` 在滚动后第一次被问到时才另外放置一次。`painted` 里的 `rect`、`offset` 在滚动之后是旧的，只有绘制器读它，别的读者一律走 `located()`。

- `repaint_chunks` 读 `painted`；一次 hover 在滚动之后不再让 `LayoutEngine::is_placed` 变真。`incremental` 测试 `the_first_hover_after_a_scroll_places_nothing` 与 `bench.rs` 的 `hover_after_a_scroll_latency` 断言它，并断言这次更新是块的重画（`changed`、`!moved`、`rebuilt_chunks >= 1`）。

**一次文字编辑留在一帧里（`Step::Holders` 的就地路径）。** 以前 `Holders` 只省了「重建盒树与重读样式」，之后仍整页 `place`、`placements`、`rects_of`、整页绘制器、逐块比较，渲染器的布局提供者再把整张 `Layout` 收集一遍、文档重建五张表。现在重读的块装进去、`settle` 之后，引擎先比较新旧 `Laid`（稠密数组：`origin`、`size`、`border`、`padding`、`extent`）：
- **哪些盒动了**：`origin`/`size`/`border`/`padding` 有一项不同的盒（`moved`）；`extent` 不同而不是滚动容器的盒。`moved` 超过 256 个、有盒是滚动容器（包括页面）、页面内容的范围变了、有粘性盒而 `moved` 非空、有盒带内联 SVG 的绘图、文档的滚动偏移（按每个容器夹紧之后，与 `repaint_chunks` 同一个比较）与放置时的不同、选区不是空的（`None` 或两端相同），都回到原来的整页路径（`lay_out`）。一行文字变高、后面的盒都下移，就是这样回去的。
- **`moved` 为空**（块的高度没变，最常见）：`Placed` 原样沿用（`State.painted`），不 `place`。`moved` 非空但很小（块里原子行内盒被改了的行挤得移了位）：只 `place` 一遍，不 `placements`、不 `rects_of`；`located` 留空，谁问几何谁才算。
- **只重画受影响的块**（`paint::repaint` 加了文字）：受影响的盒（重读的块与 `moved`）各自找 `top_of`；每个这样的块 `top` 重画它的 `(top, 阶段 0)` 与 `(top, 阶段 2)` 两个块（文字在阶段 2：`inline_content` 在 `flow_with_floats` 里是在浮动之后、按块一段画的）。块里每个盒必须在普通流里且不是浮动（文字块的序号 0 才是流里的那一段：定位的后代的文字是同名的序号 1，而空块不占序号），其余条件同 hover 的重画；新旧项都为空则跳过，一边空一边不空就整页重画。`chunks::splice` 替换，`assemble` 不再整页逐项比较；`PaintItem::Glyphs` 的 `Arc<[PlacedGlyph]>` 比较先看指针（`PlacedGlyph` 补 `Eq`，标准库的 `Arc` 对 `Eq` 先比指针；塑形缓存给同一段文字同一个 `Arc`），整页重画时没变的块也快了。
- **提供者的表是补丁**：`UpdateStats.edited` 为真、`moved` 为假；`LayoutEngine::take_edits` 给出 `Edits { rects, scroll_extents, fragments, gone }`：`moved` 的盒与重读的块（及 `moved` 里的块）的行内元素的新矩形、片段，`extent` 变了的盒的新 `scrollWidth/Height`，以及不再有片段的行内元素。`Layout.kept` 的意思扩成「文档保留它的表，并把 `rects`、`scroll_extents`、`fragments` 里的项并进去，`gone` 里的节点从三张表里删掉」（hover 时这些都是空的）；`rects_stale` 照旧不动。`screen_of` 给每个块的屏幕位置，所以不放置页面；链上有粘性盒时 `screen_of` 为 `None`，回整页路径。
- **旧样式留在块外的东西**：重读的块的旧样式把轮廓（画在所在层叠上下文的末尾）、`opacity < 1` 的组（文字在 `(top, 2, 1)`）、`visibility`、裁剪盒的圆角放在这两个块之外，而 `install` 会覆盖样式，所以 `reread_blocks` 在 `install` 之前对每个被重读的盒做 `calm(旧, 新)`（hover 用的同一个规则），不成立就整页。`edits_of` 一次 `span_rects` 算所有受影响的块（行内元素的行跨块合并），任一块是匿名块（行内元素夹着块时，它的片段在两侧的匿名块里，另一侧可能不在集合里）就整页。
- `LayoutEngine::set_selection` 在新旧选区都为空（`None` 或两端相同的插入点）时只记下选区，不 `replace()`：空选区在列表里没有项（`selection_rects` 对它返回空），打字每按一个键插入点都动，以前每次都整页放置、整页重画。
- 测试：`incremental` 的种子化测试把页面的形状各放一份到 `<body>` 的直接子节点（它们各自是块的 `top`），断言「有些步骤走了就地路径」（`edited` 或 `!moved` 且 `relayout_nodes > 0`），并在每一步把「按 `Edits` 补过的表」与从头布局的表逐项比较；`verve-electron` 的 `page_layout` 测试经真提供者读 `getBoundingClientRect`、`getClientRects`、`scrollWidth` 与新建页面比较。基准 `text_edit_latency`、`text_edit_latency_with_atoms` 断言走了就地路径（`edited`），目标 p95 < 16 ms。

**鼠标滚轮的缓动（Chromium 的平滑滚轮）。** 真实窗口（Electron 39.8.10，Windows，10 格各 100 px、间隔 120 ms，每 ~60 ms 读一次 `scrollTop`）：27、70、122、165……1.38 s 到 1000，Verve 以前每格立刻跳 100。曲线是**按这组测量拟合的**，不是照抄 Chromium 的源码（源码里只有名字）：一段持续 `sqrt(距离) / 60` 秒（100 px 是 167 ms，一串格子的最后 200 px 是 235 ms），位置按三次 Hermite 缓动，起点速度是容器当时的速度（静止则为 0，终点速度为 0；起点斜率限在 [0, 3] 个距离/段内，所以不会冲过目标）；一格落在一段上，就从容器现在的位置、以现在的速度，向「旧目标加这一格」开始新的一段。`verve_layout::Smooth` 是这条曲线（纯函数，`at`、`retarget`），`verve_layout::Glides` 是容器的表（渲染器与 shell **共用这一个类型**，`aim`/`step`/`settle`/`landed`）。`ten_notches_follow_what_electron_measured` 冻结测量：输入比采样起点晚 50 ms，在 100、160、220、280 ms 上模型与测得的 27、70、122、165 差 ≤ 7 px（最大 6.3），结尾恰为 1000；模型比 Electron 早约 50 ms 到终点，真实窗口里加上帧与输入的延迟约在 1.40 s。
- **渲染器**：`ToRendererInput::Wheel.smooth` 是 `Option<Instant>`：鼠标滚轮的整格（GPUI 的 `ScrollDelta::Lines`）带 shell 看到这一格的时刻（shell 与渲染器同一进程，一个时钟，两边的曲线是同一个时间的函数，不会漂开又弹回）；触摸板的像素、`sendInputEvent`、macOS（Chromium 在那里不缓动鼠标滚轮）与系统关掉动画时（`verve_electron::scrolls_smoothly()`，读 `os::animations_enabled()`，也就是 `getAnimationSettings().scrollAnimationsEnabledBySystem`）为 `None`，照旧立刻滚。`PageLayout::wheel_smoothly` 用 `DisplayList::wheel` 找到容器与目标（正在滚动的容器以它的目标为底，所以一格叠加），在 `Glides` 里从那个时刻起记一段曲线，**不**立即走一步：页面在下一个 `Frame` 里听到 `scroll`（Chromium 的 `scroll` 也在帧的滚动步骤里）。每个 `Frame` 输入在页面的 `requestAnimationFrame` 回调**之前**调 `PageLayout::glide`：先 `settle`，容器的偏移不是上一步留下的值，就是别的东西滚过它（脚本的 `scrollTop`/`scrollTo`、`scrollIntoView`、焦点的显现、触摸板、CodeMirror 6 的滚动锚定、布局的夹紧），这一段滑动**结束**，别人设的偏移保留（Chromium 里程序化滚动也取消用户的滚动动画）；再 `step`，把每个容器移到曲线上此刻的位置（`ScrollRequest::To`，每个动画帧一个 `scroll` 事件，`scrollTop` 读的是动画中的值；`landed` 记下被夹紧的偏移，在页面听到这个 `scroll` 之前），到了就结束。一格的段起点不早于这条滑动上一次走的时刻，所以向一个方向转的滚轮，`scrollTop` 不会后退（一个隐藏头部的页面不会闪）。`RendererView.gliding` 列出还在缓动的容器；`wants_frame` 在有时为真。
- **shell**：预测与渲染器是同一条曲线，从同一个时刻开始（`DomState.glides` 是同一个 `Glides`），每一帧的 `prepaint` 把预测移到曲线上的位置并要下一帧，不等渲染器的列表（渲染器落后一两帧，用它的偏移会来回抖）；新的一格由 `list.wheel` 以目标为底。不再用偏移猜页面有没有阻止滚轮：页面跑完 shell 发过的每个滚轮（`applied >= predicted_job`）之后，`RendererView.gliding` 里没有的容器，shell 停止预测（页面 `preventDefault` 了，或别的东西滚了它），所以不会滑完再弹回；换了 isolate（`applied` 变小）则清空。
- 没做：`prefers-reduced-motion` 的媒体查询值（Verve 的媒体环境有它，但没有东西设它；滚轮自己读系统的动画开关，见上）；键盘与 `scrollBy({behavior: 'smooth'})` 的动画；**栓锁**（Chromium 把一次滚轮手势栓在手势开始时选的容器上，约 500 ms 内不换，也不在手势中途向外传）：这里每一格仍各自选容器，且选容器时内容是按滑动的**目标**位置放置的（比看到的超前 30–130 px），所以指针下方有一个嵌套面板时，下一格可能落在它将在而不是现在在的位置上的面板上。修法是 `DisplayList::wheel` 的两个闭包（放置用看到的偏移，目标只作选中容器的基数）加一个 ~500 ms 的栓锁，没放进这一轮。页面的 `scroll` 处理器若读矩形，缓动期间是每帧一次整页放置（以前每格一次）：`scroll_bench` 的 `glide_on_list_2000_with_a_scroll_handler_that_reads_a_rect` 量它。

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

GPU 合成层/离屏纹理缓存（GPUI 不提供）、多线程布局、`scroll-behavior: smooth` 与脚本的 smooth 滚动（仍即时；鼠标滚轮的缓动见「契约补充（第四阶段，后半）」）。

## 状态

### 第一阶段（步骤 1–4）：做了什么

- **步骤 1，追踪与基准**。`--trace=<file>`（`electron.exe` 的命令行，`bin/electron.rs` 取走它）写 Chrome Trace Event JSON：`renderer.update`、`layout`、`display_list`（`verve-layout`），`plan`、`shell.paint`、`frame`（间隔，微秒，`verve-gpui`）。写入器放在 `verve-layout/src/trace.rs` 而不是任务书写的 `verve-gpui/src/trace.rs`：渲染器线程（layout）和 shell 线程（paint）都要写，它们共有的最低一层是 verve-layout。`ipc` 事件、`VERVE_FPS` 叠加曲线**未做**。基准：`crates/verve-gpui/src/bench.rs`（`#[ignore]` 的单元测试 `first_display_list`、`list_2000_scroll`、`text_edit_latency`，打印数字、不断言时间；驱动的是一帧经过的代码：`LayoutEngine` 与 shell 的 `DomState::plan`，没有 GPUI 窗口）、`tests/idle_cpu.rs`（隐藏窗口的 `electron.exe` 空闲 10 秒的处理器时间）、夹具 `tests/electron/apps/list2000/`（2000 行，每行一个图标三个 span，自己滚 300 帧，`VERVE_FRAME_STATS=1` 给出真实窗口的帧时间）。
- **步骤 2，影响表与增量布局**。`verve-layout/src/impact.rs`（`Impact::of`，见上面「契约补充」）与 `incremental.rs`（`classify`、`UpdateStats`）。`LayoutEngine::update_with_stats` 返回 `UpdateStats`（`update` 仍返回 `bool`，已有测试断言它）；层级：无变化可见 → 跳过；只有外观变（背景、边框色、阴影、轮廓、`opacity`、`cursor`…）→ 不重排，改写那几个盒的 `props` 后重出显示列表；其余 → 全量。**文本改动、结构改动、`color`、`display`、尺寸等仍是全量**，所以「同一页面改一行文字，渲染器布局 < 2 ms」**没有达到**：taffy 树、`InlineLayout`（文字颜色也存在里面）、原子行内盒与 `settle` 的多遍修正彼此牵连，没有在不能跑测试的情况下做子树重排。下一步该做的是：以「持有行内内容的块」为单位重建 `Parts`/`InlineLayout`，对该叶子 `mark_dirty`，把 `settle` 改过的样式（百分比 padding、图片比例、幽灵定位）先还原为 `props.style` 再算。塑形缓存（LRU 8 MB）**未做**，`UpdateStats.shaped_runs`/`cache_hits` 恒为 0。
- **样式失效（verve-dom）**。规则见「契约补充」。`Computed::refresh` 对被改节点连同整棵子树重算（没有「样式没变就不往下」的剪枝：评审找到六种它会漏的情形，都有 `computed_cache.rs` 的用例）；有兄弟选择器时 DOM 兄弟也重算；`:has()`、`:empty`、`:active` 把可能的主体（被改节点的祖先、文本的父元素、被按元素的祖先）各自只重算自己，只有规则从它们所在的复合选择器继续往别处走（锚点能匹配）时才连同兄弟与整棵子树。`absorb` 不再每次克隆整份 `Computed`，改记被重算节点的旧样式。第一版的说法「每个祖先各自重算、样式变了才往下」是错的（`.a:has(.x) .y` 里 `.a` 自己的样式没变而 `.y` 变了），实现从来不是那样，现在文档与代码一致。代价见契约。`getComputedStyle` 读同一份缓存，所以它的答案由这套失效决定。
- **步骤 3，分块**。见「契约补充」：`DisplayList.chunks`、`Chunk`、`ChunkId`，块的 `revision` 在内容相等时沿用。**没有**块体的 `Arc<[PaintItem]>` 与块头的 `translate/opacity/clip`（原因见契约）；一次滚动重建 `Scroller` 项所在的那一个块，不是 0 个。
- **步骤 4，GPUI 视口裁剪（方案 A）**。`DisplayList::placed_within`（整块跳过在窗口与当前裁剪之外的 `cullable` 块）、`plan::plan_within`（`DomState::plan` 用窗口大小），`paint_command` 现在也跳过窗口外的 `Fill`/`Border`（原来只有文字与图片）。方案 B 没有做，要看基线与新数字再定。
- **正确性守卫**。两份。（1）`crates/verve-layout/tests/incremental.rs`：种子化的随机编辑（8 个种子，每个 60 步，每步 1–4 个编辑：背景、阴影、`opacity`、轮廓、`cursor`、宽度、`display`、文字、删节点、加节点、自定义属性、类切换、滚动、边框色、圆角、画布上画东西、隐藏图标精灵里的 `<symbol>` 改色与整个换掉），每步后把增量引擎与「新建引擎从头布局」比较显示列表、块的分区、盒、滚动偏移和片段；失败信息带种子、步数和脚本。它守的是**布局层级**：增量与从头两个引擎读同一份快照，样式是增量级联给的，所以它看不见样式失效的错。还有 `relayout_nodes`/`rebuilt_chunks` 的定向测试和 `placed_within` 的完备性测试（含命中盒）。（2）`crates/verve-dom/tests/restyle_oracle.rs`：守**样式失效**，见「契约补充」。
- **测试跑了哪些**。写第一阶段时（不能跑 `cargo test`）一个测试也没有跑过，只有 `cargo check`。总控第一轮：verve-dom（含 `computed_cache`）、verve-gpui、两份像素比较、clippy、linux-check、逐提交检查通过；`verve-layout --test incremental` 9 个里 4 个失败（背景/自定义属性改动都走了全量：`same_but_style` 把 DOM 为 `class`/`style` 留的空占位属性也比了，随机编辑测试里 `seed * 常数` 乘法溢出），`verve-electron --test images` 里画布那个失败（评审的 MUST 1）。修正轮同样不能跑测试，只有 `cargo check` 与一次整个工作区的 clippy，所有修正的测试由总控跑。

### 第一阶段修正轮

评审（7 个 MUST、6 个 SHOULD）与总控的运行之后：
- **画布**（MUST 1）：`same_inputs` 只比画布的个数，画布画了东西（`CanvasFrame.generation` 变）而节点没变，更新就是 `Skip`，画布停在第一帧。现在显示着的画布的像素代、尺寸变了就是 `Full`；`images` 按字节的 `Arc` 身份、`base_url` 也比（SHOULD 3）。
- **命中盒**（MUST 2）：`PaintItem::extent()` 包括 `Hitbox`，块的 `bounds` 因此覆盖它的命中盒；盒阴影按 3×blur（SHOULD 2）；文字范围取各字形 `x` 的最大值。
- **`:active`、`:empty`、剪枝、隐藏的 SVG**（MUST 3、4、5、6）：见「契约补充」。`Dom::set_active`/`Touch::Subject`；文本数据变了标父元素；去掉后代剪枝；`display: none` 里的 SVG 命名空间改动、`id` 变、带 SVG 的子树进出、重绘 `<use>` 目标都是 `Full`。`SHOULD 5`：兄弟读 DOM 兄弟。
- **样式预言**（MUST 7）：`verve-dom/tests/restyle_oracle.rs`，两份样式表，列出的编辑与种子化随机编辑；布局的随机编辑加了画布与隐藏精灵。
- **四个失败的 `incremental` 测试**：原因是 `same_but_style` 把 `class`/`style` 的空占位属性（DOM 的 `attrs` 里有，`style="…"` 设过一次就多一个）当成节点属性变了，每个有 `style`/`class` 改动的显示着的节点都走了全量；比较现在跳过这两个名字。随机编辑测试里的 `seed * 0x9E37…` 是 `u64` 乘法溢出，改成 `wrapping_mul`。预期值没有改。画布那个测试由画布的修正过。
- **`:has()`**（SHOULD 1）：见契约的代价说明。Obsidian 的 `app.css` 里 `:has()` 共 14 处（含嵌套），`:active` 79 处，`:empty` 十几处；其中非主体位置的有 `.callout:has(> .callout-title …)`（锚点 `.callout`）、`.cm-line.HyperMD-header + .cm-line:not(.HyperMD-header):has(>br:only-child) + .cm-line`（锚点 `.cm-line`）、`.annotationLayer section:has(div.annotationContent) canvas`（`section`）、`.popupContent:empty + .popupMeta`、`.workspace-tab-header:active .workspace-tab-header-inner-icon`。没有锚点是 `div`、`*` 或 `body` 的。一次改动的代价是被改节点的祖先链上各一次单元素级联，加上能匹配锚点的祖先（一行编辑器、一个 callout）整棵重算；**没有在 Obsidian 上量过**。
- **历史**（SHOULD 4）：契约段落（分块、`revision`、样式失效）并入第一个 `docs(electron)` 提交；「修改」列表补全；基准提交在优化之后（任务书要求「先量」，所以要量未优化的基线得挑出 `4974e47d8` 的内容放到 `ec710bf8a` 上，总控的基线就是这样量的）；基准在 `src/bench.rs`，不在 `benches/`。
- **滚动变慢**：渲染器的滚动 p50 7.9 → 9.7 ms。原因：第一阶段的 `replace()` 多做了三件与列表规模成正比的事：为分块建 `HashMap<ChunkId, &Chunk>`（几千项）、每块逐项比较 + 重新量 `extent`，然后又把两张 `items` 整个比一遍判断列表变没变。现在：块按位置先找（滚动时每块都在原位），找不到才建表；相等的块沿用旧的 `bounds`/`cullable`，不再量；`replace()` 用块的 `(id, revision)` 序列判断变没变，不再比两张 `items`。预期回到基线（7.9 ms）附近；**没有**做到「纯滚动重建 0 个块」：`Scroller` 项在块里，该块要重建，要 0 个得把偏移移出 `items`（P30 的契约），或让 `replace()` 对纯滚动就地改那一项，这样 `items` 要变成可就地改的（今天它在 `Arc<DisplayList>` 里与 shell 共享），留给第二阶段。基线 7.9 ms 的大头是 `place` 与整个绘制器再走一遍，只有不再整张重画才能低于它。
- **第三轮（总控的第二次运行之后）**：（1）布局随机测试的编辑删掉了 `#cv`/精灵再去画，是测试的错，现在删除前检查、画布与精灵不进删除集。（2）插槽的备用内容那条测试把规则写在文档样式里，shadow 树里的 `b` 吃不到它，测试的错，规则挪进 shadow 树的 `<style>`。（3）`option` 被删/插入/移动后选中项变了，`option:checked` 落到另一个 option 上，而 `select` 的 `selected` 下标没有标记任何节点：现在 `option`/`optgroup` 的改动、`select`/`optgroup` 子节点列表的改动都把所在的 `select` 整棵重算。其余「改了别的元素的状态」：单选组里同组其它按钮的 `checked` 由 `get_mut` 标记（已有）；`:placeholder-shown`、`:required`、`:disabled` 读节点自己与祖先（`fieldset`）的属性，被改节点整棵重算已覆盖；引擎不支持 `:default`、`:valid`、`:invalid`。（4）空闲页面的 trace 里启动之后没有任何事件，空闲时没有定时器或块的遍历在跑，16→31 ms 的差来自启动尾部与测量本身（PowerShell 取计数器），没有找到代码上的原因。（5）滚动剩下的约 1 ms：分块要为每块做一次 `(node, phase)` 的哈希、绘制器每个持有行内内容的盒向上找块、`replace()` 仍整个 `place` 与重走绘制器；预分配了容量，其余要等不再整张重画。
- **评审的 NIT**：死代码（`Dom::diff_roots`、`Refreshed` 的 `count`/`all`）已删，`dom.rs` 没有再长。留着的：trace 写入器的几处（每个事件 flush、零事件时的 `]`、`finish` 之后的 span、`--version` 不调 `finish`、`path_flag` 扫应用自己的参数）、`idle_cpu` 的默认目录、计划缓存的戳用异或、`absorb` 的模块名、事件里的脏数与块数、`replace()` 的统计；没有一条影响正确性。

### 第二阶段（步骤 1–3）：做了什么

没有跑任何测试（只有 `cargo check` 与整个工作区的一次 clippy），所有正确性靠总控跑 `incremental`（种子化比较）与 `restyle_oracle`。
- **步骤 1，重读块**（契约见「契约补充（第二阶段）」）。`Step::Holders`：文字节点的数据、子节点列表变了的行内内容、没有盒的行内元素的任何样式变化（`color`、`font-*`、`background` 在 `span` 上……）与持有该内容的块的 `Layout` 级样式变化（`color` 在块自己上），在条件全部满足时只重读那些块（`Builder::reread_inline`、`incremental::reread/install`），保留盒树与 taffy 树，沿祖先链 `mark_dirty`，再走与 `Full` 同一条 `lay_out`。**没有做**：块级结构（插入、删除、移动盒）仍是 `Full`，因为盒的下标是整个 `BoxTree`、`Laid`、`Placed`、`drawings` 的键，增删盒要整体重排下标，不能跑测试时不敢动；`place` 与绘制器仍整走一遍（所以目标「布局 < 2 ms」只去掉了 `build`（样式读取、盒树、塑形、taffy 树新建），没有去掉 `place`、`settle` 里对全部盒的读取与绘制器），**预期** `text_edit_latency` 渲染器一栏从 270 ms 降到几十毫秒，到不了 2 ms。绘制器的增量（只重出受影响的块）是下一步。
- **步骤 2，塑形缓存**。`verve-layout/src/shaping.rs`；键没有 `letter-spacing`（塑形不读它）；断行按 (块, 宽度) 缓存本来就在 `Ifc.laid`。GPUI 的 `TextMeasurer` 自己也有一层缓存，所以实机上这一层主要省的是跨页面共享的 `HeadlessMeasurer` 一类的路径与锁。
- **步骤 3，滚动不重建**。偏移移出 `Scroller` 项，进 `DisplayList.scrolls`；纯滚动（没有粘性盒、变了的都是框，选区不挡）新列表共用旧列表的项，`rebuilt_chunks == 0`，不 `place`、不跑绘制器；几何（`rects`、`spans`、`blocks`）改成第一次被问到才算。`visibility: hidden` 的滚动框原来没有 `Scroller` 项，它的 `PushScroll` 读不到偏移（按 0 回放），现在表里每个框都有。**没有做**：有粘性盒的页面（Obsidian 有）每次滚动仍是 `replace()`；列表本身每次滚动 `clone` 一次 `items`（`Vec`，约几千项，毫秒以内），要零拷贝得把 `items` 改成 `Arc<Vec<_>>`（~15 处使用要改）。
- **守卫**。`tests/incremental.rs` 的种子化编辑加了：文字节点的数据、`insertBefore`、移动、`color`、`font-size`、删子 `span`、追加文字节点、对三个滚动容器（含粘性与普通）的滚动（含横向）；`same()` 比较 `scrolls`；定向测试数 `relayout_nodes`、`shaped_runs`、`cache_hits`、`rebuilt_chunks == 0`。

### 第二阶段，步骤 4：帧时钟

渲染器用 `FrameClock::Host`。shell 在窗口的视图 `wants_frame` 为真时（每次收到视图时看一次）对该窗口 `on_next_frame`（**不**调 `request_animation_frame`：它读 `Window::current_view()`，只能在视图的 render/prepaint 里调，在 shell 的回调里调会 `unwrap` 一个 `None` 而中止进程；`on_next_frame` 在平台下一次帧请求时无论窗口脏不脏都会跑，并唤醒帧源），GPUI 的下一帧到来时给页面发 `Frame`（一次只要一个，`Window::ask_frame`）；渲染器收到后用**自己的时钟**（`verve::now`，即 `performance.now()` 那一个）跑 `Document::frame`，所以 `Frame.now` 不再被读（shell 的时钟与渲染器的不是同一个，换算没做）。页面还要帧时每个回合都发布视图，shell 才会要下一帧；没有动画也没有 rAF 时不发布、不要帧（空闲仍为 0）；`wants_frame` 一变（真变假、假变真）也发布一次，免得 shell 留着过期的「要」。页面不可见（`document.hidden`）时 `wants_frame` 为假，收到迟到的 `Frame` 也不跑。`inactive_frame_interval` 为 `None`（GPUI 的「inactive」是没有焦点，Chromium 不节流可见但没焦点的窗口，用 `showInactive()` 显示的窗口也是 60 Hz；中央运行里设成 1 s 时帧只有每秒一个）；页面不可见（`document.hidden`，`backgroundThrottling` 开着）时它的 `setTimeout`/`setInterval` 每秒才跑一次（`RendererGuest::tick` 与 `next_due` 里的 `HIDDEN_BEAT`），显示时的那一回合马上跑；其余的运行时定时器（`MessagePort`/`BroadcastChannel`、`postMessage`、图片 `load`/`error`、`toBlob`、`popstate`、脚本滚动的 `scroll`、`requestIdleCallback`、`setImmediate`）不节流，如 Chromium（它只节流脚本定时器，且把唤醒对齐到整秒，这里是上次跑过之后一秒）：`Timer.throttle` 只在 `set_timeout_as(.., true, ..)` 置位，`Runtime::run_due_free`/`next_due_held` 是它的读者；最小化、隐藏的窗口 GPUI 不画（Windows 不给它 `WM_PAINT`，`on_next_frame` 的回调不跑），但页面可见的那几种（`show: false` 且 `paintWhenInitiallyHidden` 默认、`backgroundThrottling: false` 的隐藏窗口）Electron 照常出帧，所以 `Window::ask_frame` 在窗口不可见或最小化时另起一个定时器发 `Frame`（不节流的页面 16 ms；从未显示的窗口前 300 ms 16 ms，之后每秒一次）（先到的拿令牌；窗口在等帧期间被隐藏时定时器接手）；`Visibility` 照旧让 `document.hidden`/`visibilitychange` 变。无头 shell（`headless.rs`）每 16 ms 给 `wants_frame` 的页面发一次 `Frame`（看页面自己说的可见与否，不看窗口：`show: false` 的窗口页面是可见的；没到 16 ms 时起一个线程睡到点再看，因为页面发布同一个视图不会再唤醒 shell，不然会停在第二帧），P41 的 `page_frames.rs` 因此仍成立（其中「忽略 Frame」那条改成「用渲染器自己的时钟」）。`backgroundThrottling: false` 且窗口被隐藏的页面也由那个定时器出帧。**没有做**：离屏页面（`webPreferences.offscreen`）没有自己的窗口，不在此列；verve-dom 里的 `FrameClock::Timer` 选项还在（默认值，许多 dom 测试用它），只是渲染器不再用。

### 基线与优化后数据

总控的运行（`p33g`，提交 7024b219f，release，`cargo test --release -p verve-gpui --features jit --lib bench:: -- --ignored --nocapture`），p50：

| | 基线 | 第一阶段后 | 第二阶段（7024b219f） |
|---|---|---|---|
| 文字编辑，渲染器（编辑、重算样式、布局、列表） | 270 ms | 271 ms | 16.8 ms（p95 25.3，最大 32.2）；从头布局一次 255.8 ms |
| 滚动，渲染器 | 7.9 ms | 8.5 ms（p95 10.5） | 0.44 ms（p95 1.28） |
| 滚动，渲染器 + shell 计划 | | | p50 0.58 ms，p95 1.62 ms |
| 滚动，shell 计划 | 1.05 ms | 0.37 ms | 0.13 ms |
| 第一张列表（布局与显示列表） | 240 ms | 248 ms | 262 ms（样式与快照 138.6 ms，脚本 38.2 ms） |
| 空闲，10 s 的 CPU | 16 ms | 16 ms | 0 ms |

体积：比计划分支多 53,248 字节（P33 共 150 KB 的预算）。测试：`incremental`（16 个种子化运行）、`computed_cache`、`restyle_oracle`、`page_frames`（5 个）、`images`、`jit`、`css_animation`、四个 crate 的全部测试、两个像素对比、clippy、linux-check、逐提交检查都过；Obsidian 的 release 构建 30 s 不崩（0 个 panic），12 s 时打开 Welcome，画面与之前一样。

第五轮（第二次审查之后）：下面的测试都还**没有跑**（只有 `cargo check` 与一次 clippy），总控要跑：`real_frames`（两个，其中 `windows_that_are_not_drawn_still_run_their_visible_pages_frames` 是新的）、`page_frames`（新增 `a_hidden_page_throttles_only_its_script_timers`）、`verve` 的 `a_host_that_holds_script_timers_still_runs_the_others`、`verve-electron` 库测试里的 `page_layout`、`incremental` 与 `behavior`（新增两个）、`restyle_oracle`，以及 `scroll_bench`（三个，release）。第二次审查的 MUST 1–3 与 SHOULD 1、2、5、6、7 在这一轮改了；SHOULD 3（原子盒每次 `compute` 三次 `layout_alone`）与 4（一个浮动就关掉热路径）**没有改**，见下。

**没有改的两条（第二次审查的 SHOULD 3、4），以及它们要什么。**
- 原子盒的 `layout_alone`：`compute` 每次把 `known` 清空，所以每个原子盒第 1 轮就在最小内容、最大内容与 `fit` 三个宽度各量一次，`settle` 最多跑四次 `compute`；taffy 每个节点只留一份终局缓存，三次宽度不同，每次都重排原子盒的整棵子树。热路径上没有原子盒变过，这是每次按键 O(原子盒子树之和) 的白费（`text_edit_latency` 的页面没有原子盒，16.8 ms 里看不到）。要做的：把 `known` 与每个原子盒上一次 `layout_alone` 的宽度留在 `BoxTree` 里；原子盒的 taffy 根没脏（`taffy.dirty(node)`：重读时的 `mark_dirty` 会一路标到它的根）且 `fit` 没变就跳过；`size_atom` 没解出任何东西时不要还原样式（那个 `set_style` 每次都把它标脏）；然后可以去掉 `inside_an_atom`，让种子化测试证明热路径；再在 bench 页上放原子盒。没有 bench 数字，没有跑。
- 一个浮动就关掉热路径：`tree.rs` 的 `floats` 对任何有 `float` 的盒置位，`Holders` 全部变 `Full`，之后每遍都把所有盒标脏；Obsidian 阅读视图的 `.list-bullet { float: left }` 就是。要做的：只有同一个块格式化上下文（BFC）里的节点才会因浮动而缓存命中出错，所以记下每个有自己浮动的 BFC 根的「在流后代，直到嵌套的 BFC 根」，只在持有者的祖先链穿过这样的区域时才升到 `Full`，后续各遍也只标脏这些区域；`context.blockify` 之后 flex/grid 的项上 `float` 不起作用，不要算。阅读视图的圆点在 `.markdown-preview-view`（`overflow: auto`，一个 BFC 根）里，不在编辑器的祖先链上。这要在 `BoxTree` 里加 BFC 根的划分与种子化测试里带浮动、嵌套 BFC 的页面来证明，改动面大于这一轮敢不跑测试就动的范围。

注意：滚动一栏的 bench 直接调 `apply_scroll`，它没经过 `PageLayout::settle_scroll` 与 `publish`。第二次审查发现，惰性之后 `publish` 开头的 `ensure_layout` 仍因 `laid` 被丢掉而跑一遍完整的布局提供者（比第一次审查之前还多）；现在 `laid` 留着，只有读矩形的才重放（见步骤 3）。走 `RendererGuest` 的 bench 是 `crates/verve-electron/tests/scroll_bench.rs`（三种 `scroll` 处理器：无、读 `scrollTop`、读 `getBoundingClientRect`），**结果待总控运行后填入**。若焦点在可编辑元素里且有选区，`caret_rect` 在每次滚动后会向引擎要范围的矩形，那一回合的引擎放置一次（没有选区或焦点在输入框里则不会）。文字编辑 16.8 ms 里 `place`、`placements`、`rects_of`、`list_for` 仍整树走一遍，是下一步。

`real_frames`（真窗口）的第一次运行失败：失焦的窗口每秒只有一帧（`inactive_frame_interval` 为 1 s），已改为 `None`；被隐藏页面的定时器现在每秒一次（Electron 同样）。数字见该测试，它与 Electron 39.8.10 跑同一份脚本。

### 第三阶段（`electron/p33-phase3`）

总控在检查点（f2bb6ee15）的运行，release，p50：渲染器里的滚轮（`scroll_bench` 无处理器 / 读 `scrollTop` / 有插入点）2.74 / 2.71 / – ms → 0.135 / 0.133 / 0.149 ms，读矩形 5.07 → 1.37 ms；引擎里的 `list_2000_scroll` 渲染器 0.39 → 0.001 ms（shell 计划 0.117 → 0.022）；`text_edit_latency` 18.9（p95 23.9）→ 17.8 ms（p95 20.5）。P33 体积 146,432 / 150 KB。

- **步骤 1（一根定时器线程）**：完成。`frame_timer.rs` 一根进程级线程、一个高分辨率可等待定时器、一个截止时间堆；事件创建失败时 `assert!`，等待失败时睡一小会，不空转。
- **步骤 2（滚轮剩下的 2.7 ms）**：完成，见上面「第三阶段」契约。滚轮的点窗口遍历要求命中的框本身（若是框）也出现了滚动器（审查 MUST 1）。`list_2000_scroll` 与 `scroll_bench` 每一步断言偏移确实动了，结束时断言列表与从头布局一致，所以空操作不可能「快」。
- **步骤 3（插入点不放置页面）**：完成。`block_of` 沿扁平树找第一个有盒的祖先，要求它是持有者并且它的行里有这个文字节点，否则以及结果为空时走整张布局（审查 MUST 2）。`incremental.rs` 的种子化运行每一步逐值比较每个文字节点上的插入点（`carets_agree`）。**没有做**：审查 SHOULD 3（`screen_of` 与 `place`、`block_of` 与 `placements` 共用一段代码）与 SHOULD 5（Chrome 回车后 contenteditable 第一行在匿名块里，永远走慢路径）。
- **步骤 4（文字编辑 < 1 帧）**：**部分**。做了：热路径（`Holders`）沿用上一次的「有粘性盒吗」与 `Scrollers`（会滚动的盒、计入页面内容的盒），只重算页面范围，少两遍整树的 `props` 遍历；`lay_out` 里加了 `settle`、`place`、`locate` 三个 trace 段，下一次测量能看到 17.8 ms 花在哪。**没做**：把 `place`、`placements`、`rects_of`、`list_for` 限制在被重读的块与移动了的盒上。它要的是（按花费估计的顺序）：（a）绘制器的增量：`paint::build` 是一个带「打开的效果栈」的顺序生成器，块的文字块（phase 2）不自成一体（块的收尾弹栈在下一个块的块里），要先让每个块记下它开始时的效果栈（含 `Opacity` 的所有者），才能单独重画被重读的块并把旧列表的其余块接上；（b）高度没变的块不动别的盒：比较新旧 `Laid` 的 `origin`/`size`（稠密数组，便宜），全相同则沿用旧的 `placed`、`scrollers`、`drawings`；高度变了就整条路径；（c）`chunks::assemble` 现在对每个块逐项比较新旧项，`PaintItem::Glyphs` 里的 `Arc<[PlacedGlyph]>` 因为 `f32` 不是 `Eq`，`Arc::ptr_eq` 的捷径不生效，是整页字形的深比较，应当先比 `Arc` 指针；（d）渲染器里 `PageLayout` 的布局提供者每次文档变化都收集整张 `Layout`（所有盒的矩形、范围、片段，再由文档建五张表），这是 O(盒数)，该让文档按需向引擎要。没有这几项，`text_edit_latency` 的 p95 < 16 ms 没有达到。
- **步骤 5（热路径上的浮动）**：**没做**。要的是：（a）`BoxTree` 里划分块格式化上下文：每个有自己浮动的 BFC 根（`overflow` 非 `visible`、`display: flow-root`、浮动、绝对定位、flex/grid 项、行内块、表格单元格等）记下它的在流后代，到嵌套 BFC 根为止；flex/grid 的项上 `float` 不起作用，不算；（b）`classify` 里持有者的祖先链穿过任何有浮动的 BFC 区域才升到 `Full`；（c）`compute_page` 与 `layout_alone` 的「有浮动就把所有节点标脏」改成只标这些区域，否则热路径一进 `compute` 就是一次整树冷布局（250 ms 级），收益全没了；（d）种子化页面里带浮动的嵌套 BFC（`overflow: hidden`、`flow-root`、flex 项、行内块）与「浮动在别的 BFC 里」的两类编辑，证明相等。Obsidian 阅读视图的 `.list-bullet { float: left }`（`app.css:11606` 附近，没有在这一轮重新核对行号）在 `.markdown-preview-view`（`overflow: auto`，BFC 根）里，不在编辑器的祖先链上。
- **步骤 6（原子盒的开销）**：做了前两项。`BoxTree.atom_sized` 记每个原子盒上一次量的时候被给的空间；taffy 根没脏（`taffy.dirty`）且给的空间相同就整个跳过（原子盒是自己的根，只有里面的编辑或样式会把它标脏）；有浮动时每遍都标脏，所以不跳过。`size_atom` 只在真的解出了百分比（样式变了）时才设置与还原样式。**没做**：去掉 `inside_an_atom`（原子盒里的编辑现在应当也能走热路径，因为里面的重读会把原子盒的根标脏；去掉它是一行改动，要看 `incremental` 的种子化运行），没有在 bench 前后对比：新增 `text_edit_latency_with_atoms`（500 行，每行一个行内块、一张图、一个行内弹性盒），总控跑它与改动前（95f7d4ed2）的数字作对比。

### 第四阶段（`electron/p33-phase4`），检查点：步骤 1、2

- **步骤 1（hover 只花 Paint 的代价）**：做了，没有运行。**原因**（读代码，不是量出来的）：`:hover { background: #eee }` 的简写让样式多出 `background`、`background-position`、`-size`、`-repeat`、`-origin`、`-clip` 几个键，影响表里没有它们，`Impact::between` 就判成 `Layout`，引擎走 `Full`（重读全部盒的样式 ~114 ms，整页布局 ~243 ms）。修法三层：（a）影响表认简写键；（b）`Step::Paint` 只重画盒所在的块（`LayoutEngine::repaint`，每个块记下开始处的效果栈，`paint/repaint.rs`），不再整页放置、整页重画；（c）`UpdateStats.moved` 与 `Layout.kept`：没有盒动过的更新，渲染器的布局提供者不再收集整张 `Layout`，文档也不重建五张表；另外 `focused` 变化只在新旧焦点节点里有自画的控件时才是 `Full`。基准：`bench.rs` 的 `hover_latency`（引擎），`scroll_bench.rs` 的 `hover_on_list_2000_through_the_renderer` 与 `wheel_under_a_still_pointer`（整条渲染器路径）。种子化测试：页面加了 `:hover` 规则，随机步骤里鼠标时而移到某个元素上，新增 `background`/`border-color`/`outline` 简写的随机改写。**没做 / 已知**：改 `outline` 的变化（`:focus` 的焦点环常是）仍整页重画（没有布局），因为轮廓画在所在层叠上下文的末尾，不在盒的块里；滚动之后的第一次 hover 要先放置一次整页（`located` 在滚动后是空的，重画要 `placed`）；重画仍克隆整张 `items`（两三万项，估计 1–2 ms），`hover` < 2 ms 的目标要看真机的数字。
- **步骤 2（原子盒旁边的编辑）**：做了，没有运行。**原因**：原子行内盒是持有者的子盒，`holder_candidate` 要求「没有子盒」，所以块旁边有一个行内块/图片/行内弹性盒就永远是 `Full`。修法：持有者可以有原子子盒，`reread_inline` 认原子步骤并要求它们就是现有的那些，`install` 带上旧原子的尺寸，不再量它们。测试：`an_edit_beside_atoms_…` 断言旁边的编辑 `relayout_nodes < 从头布局`，新增 `atoms_that_came_went_or_moved_…`，种子化页面加了一个带原子盒的块。原子盒**里面**的编辑仍是 `Full`。
- **步骤 3–5**：未做，见检查点报告。

### 第四阶段后半（`electron/p33-phase4b`），检查点：步骤 1、2

- **步骤 1（滚动之后的第一次 hover）**：做了，没有运行。**原因**（读代码）：滚动清空 `State.located`，块重画却从 `located().placed` 取位置，第一次 hover 于是整页 `place` + `placements` + `rects_of`（~105 ms）。修法见「契约补充（第四阶段，后半）」：`State.painted` 另存绘制器读的位置，一次只动框的滚动不改变它们。测试 `the_first_hover_after_a_scroll_places_nothing`；基准 `hover_after_a_scroll_latency`（`bench.rs`）断言 `!is_placed()`；`hover_latency` 现在断言 `changed` 与 `rebuilt_chunks >= 1`。评审的 MUST 1–3 在 be9573782 的代码里已经修了（读到：`repaint` 按列表顺序排序、`calm` 看圆角、`refresh_rects` 再问一次）；MUST 4（每个提交都能编译）这一轮没有重查。
- **步骤 2（文字编辑 < 1 帧）**：做了，没有运行，**没有量**：下面的估计是读代码得到的，不是 trace。`text_edit_latency` 原来的 17.7 ms 里，引擎之外是 JS、重算样式、`document.update()` 的快照（我没有它们的数字）；引擎之内按花费估计：`place`、`placements`、`span_rects`、`rects_of`（一万个盒的哈希表）、整页绘制器与 `assemble` 的逐块比较（字形的深比较）、提供者收集整张 `Layout`、文档重建五张哈希表。现在 `settle` 之后只做：`read` 之外的一遍 `Laid` 比较、`tree.inline` 的 `Arc` 比较、重画被重读的块所在块的两个 chunk、`splice`（仍克隆整张 `items`，估计 1 ms）。预期 `text_edit_latency` 的引擎部分从 ~12 ms 降到 3–4 ms；总控请用 `--trace` 的 `settle`、`in_place`、`display_list`、`place`、`locate` 各段确认。
  - 已知局限：（a）块一变高、后面的盒下移（`moved` > 256 或页面/滚动容器动）走整页；（b）块的 `top` 是没有自己 chunk 的容器（`text_edit_latency_with_atoms` 的 `#lines` 里 500 行共用一个 chunk）时，每次重画整个容器的两个 chunk；（c）选区非空（高亮着文字）时走整页，因为高亮的矩形要整页的 `blocks`；（d）最后一块的文字 chunk 后面没有下一个 chunk 时（没有滚动框，页面末尾什么也不画）走整页；（e）`splice` 克隆整张 `items`，要再快得把 `items` 拆成按块的 `Arc`，公共 API 要改，没做；（f）一个行内元素夹着块时，它的片段分在两侧的匿名块里：任一受影响的块是匿名块就整页（评审 MUST 2；以前按块各算一次，补丁只含一块的片段）。
  - 种子化测试多了「`<body>` 的直接子节点」一份形状（各自是块的 `top`）、表的补丁与从头布局逐项比较（`Tables`）、「有些步骤走了就地路径」的断言；`a_text_edit_that_moves_nothing_…`、`a_text_edit_that_moves_atoms_…` 两个定点测试；verve-electron 的 `what_a_script_reads_after_an_edit_in_place_…` 经真提供者读 `getBoundingClientRect`/`getClientRects`/`scrollWidth` 并与按标记新建的页面比较（这也是评审 SHOULD 3 的 `Layout.kept` 经真提供者的测试）；verve-dom 的 `a_kept_layout_patches_the_tables_it_names`。`text_edit_latency` 与 `_with_atoms` 两个基准断言走了就地路径（`edited && !moved`）。
- **步骤 3（评审的 SHOULD）**：做了 SHOULD 1 的一半（种子化页面有了 chunk 的 `top`，并统计就地路径；`repainted` 的计数没有再拆开）、SHOULD 3、SHOULD 5 的 `hover_latency`；SHOULD 2（百分比宽度的原子在收缩包裹的持有者里）在第二轮做了：弹性/网格项、浮动、脱离流的盒、单元格里的块，其中有百分比宽度的原子就整页（`reread`）。**没做** SHOULD 4 的 `pictured` 放宽（带图标的行的 hover 仍整页重画）。

### 第四阶段后半，第二轮（总控的运行与评审之后）

- **失败的 `the_first_hover_after_a_scroll_places_nothing`**：原因是测试，不是引擎。错误里 kept 有 285 项、从头布局只有 284，第 43 项是 `#r10` 的 hover 背景（`#def` 加 4 px 阴影），从头布局那一边没有它。`scrolled()` 返回的「fresh」已经用 hover **之前**的快照布局过一次，测试又用 `Changes::default()` 把 hover 之后的快照交给它；空的 `Changes` 对一个已有状态的引擎是「什么也没变」（`Step::Skip`），所以这个 fresh 根本没看到 hover。其他测试的 fresh 都是新的 `engine()`。改成新的引擎。（没有运行：这是读错误里的数字与 `bring_up_to_date` 得到的。）
- **~100 ms 的最大值**：没有找到证据说它是一条真实路径：三个基准的断言都证明走了重画路径（`!moved`、`relayout_nodes == 0`、`!is_placed()`），而一次整页放置正是 ~105 ms，所以最像第一次迭代的一次性开销（文档第一次增量重算样式，或引擎第一次 hover）。`report` 现在把**第一次迭代**单独印在后面（`first … ms`），总控看 `max` 与 `first` 是否相等即可定论；不等则是一条真实路径，需要 `--trace`。
- **评审 MUST 1**：`reread_blocks` 在 `install` 之前对每个重读的盒做 `calm(旧, 新)`，不成立就整页。测试 `a_block_that_loses_an_outline_or_a_group_of_opacity_with_its_text_is_laid_out_whole`（两个失败案例、反向、一个仍走就地的编辑）；种子化页面加了 `.err`（轮廓）与 `.dim`（`opacity`）两个类，生成器有一类「切换它们并在同一次更新里改文字」的编辑。
- **评审 MUST 2**：`edits_of` 一次 `span_rects`，任一受影响的块是匿名块就整页。测试 `an_edit_beside_an_inline_element_around_a_block_leaves_all_its_lines`，种子化页面加了「固定高度的块里放行内元素夹块」的形状。
- **评审 SHOULD 2**：`reread_blocks` 用夹紧后的偏移比较（`place::scrolling`，同 `repaint_chunks`），滚轮之后的第一次按键不再整页。**SHOULD 1**（提交顺序）：`Layout.gone` 的 verve-dom 提交在引擎提交之前，提供者的提交并进引擎提交；`set_selection` 的测试在它自己的提交里。**SHOULD 3**：verve-electron 的测试断言步骤 0–4 走了就地路径，并在步骤之间有 hover 与滚轮；种子化测试把「就地且有盒移动」与「就地且没动」分开计数，浮动页不计入；`Tables::follow` 的注释说明它是提供者规则的拷贝，真提供者由 electron 测试检查。**NIT**：`edits_of` 先于绘制器；空的新 chunk 回整页。
- **平滑滚轮**：见「契约补充（第四阶段，后半）」。曲线按 Electron 的测量拟合：段长 `sqrt(距离)/60` s，三次 Hermite，带速度地重定向；模型在 55/115/175/225 ms 给 ~26/78/127/168（测得 27/70/122/165），1.26 s 到 1000（测得 1.38 s，含输入延迟与 60 ms 的采样）。真实窗口里应该看到：第一个采样点在 20–30 左右而不是 100，之后每 60 ms 约 50，最后一格之后再滑 ~0.2 s，约 1.3–1.4 s 到 1000；`scroll` 事件每个动画帧一个。
- **浮动的暖路径**：没做，体积也放不下。需要：（1）`BoxTree` 为每个盒记它所在的 BFC 区域（最近的建立 BFC 的祖先：根、浮动、绝对/固定、行内块与原子、`overflow` 非 `visible`、弹性/网格项、单元格、`flow-root`）与每个区域有没有浮动，划分条件要与 taffy 在这个引擎里实际建立 BFC 的条件完全一致，否则判断就错；（2）`classify` 的 `if tree.floats { return Step::Full }` 改成：持有者往上的链经过的每个区域都没有浮动才走 `Holders`（嵌套 BFC 的根盒本身在外层区域里，它里面的布局不受外层浮动影响）；（3）链上的区域里有浮动时，只让这些区域整个脏；（4）种子化页面把 `FLOATS` 放进嵌套 BFC（`overflow: hidden` 的盒里有浮动、旁边没有），逐步与从头布局比较，因为 taffy 的缓存按节点的输入而不是按浮动上下文，命中会跳过浮动的放置（`BoxTree::floats` 的注释）。没有它，浮动页的文字编辑仍是整页。
- 体积：这一轮源码（不含测试）约 +11 KB，其中平滑滚轮约 8.8 KB，评审的修正约 2.2 KB，超出第四阶段剩下的 ~8.7 KiB。
- **没做**：`pictured` 放宽；`prefers-reduced-motion`；`scroll-behavior: smooth` 与键盘的动画。

### 第四阶段后半，第三轮（总控对 3fa0def69 的运行与第二次评审之后）

- **失败 1，`a_block_that_loses_an_outline_or_a_group_of_opacity_with_its_text_is_laid_out_whole`**：原因是测试：两个脚本在同一个领域里都有顶层 `const g`，`SyntaxError: duplicate lexical declaration`。两个都包进了块。其余测试脚本：同一页上重复顶层 `const`/`let` 的只有这两个（别处每页一次，种子化的脚本整个包在块里）。
- **失败 2，`text_edit_latency_with_atoms` 在自己的就地断言上 panic**（`relayout_nodes: 4, rebuilt_chunks: 2, moved: true, edited: false`）。怎么找到的（读代码，没有运行）：`relayout_nodes: 4` 是 `install` 的脏链（`p`、`#lines`、`body`、`html`），所以走了 `reread_blocks`，不是从头布局；`edited: false` 又说明 `edit_in_place` 返回了 `None`；第二轮加的、会在这里返回 `None` 的只有三处：`calm`（`p` 的新旧样式相同）、百分比宽度的原子（页面里没有）、匿名块的退出。页面的行里有 `display: inline-flex` 的原子，它里面的文字在一个**匿名**的弹性项里；原子随文字移动，匿名项也在 `changed.moved` 里，`edits_of` 见到任何匿名的持有者就退出（第二轮 MUST 2 的修法）。退出只在匿名块的行里有行内元素时才需要（一个 `<span>` 夹着块，它的片段在两边的匿名块里，其中一个可能不在集合里），所以现在只在这时退出；`a_text_edit_that_moves_atoms_…` 的页面加了一个行内弹性原子。**f94740dc8 上「走了就地」没有证据**：那时的断言是 `relayout_nodes > 0 || !changed`，不查 `edited`；15.5 ms 也是整页放置的数字。就地路径本身没有改，只改了退出条件，没有运行：请跑 `text_edit_latency_with_atoms`，若仍 panic，panic 信息里的 `UpdateStats` 与这里不同，看是哪一个退出。
- **评审 MUST 1（滑动撤销别的滚动）**：`verve_layout::Glides` 为每个滑动记下上一步留给容器的偏移；`PageLayout::glide` 与 `wheel_smoothly` 在 `ensure_layout` 之后先 `settle`：容器的偏移不是那个值（脚本、`scrollIntoView`、触摸板、CodeMirror 的锚定、被夹紧）就结束这段滑动，别人设的偏移保留；步之后用 `landed` 记下夹紧后的值，**在页面听到 `scroll` 之前**（处理器里的再次滚动不会被当成自己的）。shell 靠 `RendererView.gliding`（P02 的契约，文档先改）：页面跑完所有发出的滚轮后，不在其中的容器停止预测。测试：`page_layout` 的 `a_scroll_of_something_else_ends_the_glide_and_stays`（脚本、`scrollIntoView`、`scrollLeft`、触摸板的滚轮），shell 的 `a_glide_follows_its_curve_and_ends_when_the_renderer_does_not_ease_the_container`。
- **评审 MUST 2（第一帧后退）**：不再有「马上走一步」：曲线从 shell 给这一格盖的时刻起，页面在下一个 `Frame` 里听到 `scroll`；一格的段起点取 `max(戳, 这条滑动上一次走的时刻)`，所以 `scrollTop` 对向一个方向转的滚轮单调。测试 `a_mouse_wheel_eases_in_and_a_notch_on_the_way_adds_to_the_target`（戳早于已走的帧）与 `smooth.rs` 的 `a_notch_never_takes_a_container_back_…`。
- **SHOULD 1（戳）**：`Wheel.smooth: Option<Instant>`，两边同一个时钟，不再漂开又弹回；**阻止**不再靠比较偏移去猜，由 `gliding` 明说（预防：被页面阻止的滚轮渲染器不起滑动，所以 `gliding` 里没有它；`tests/input.rs` 的 `a_smooth_wheel_the_page_prevents_is_not_eased` 与 `scroll_bench.rs` 的 `a_smooth_wheel_wants_frames_until_it_arrives_and_a_prevented_one_wants_none`）。**SHOULD 2（减弱动效）**：`verve_electron::scrolls_smoothly()`（macOS 不缓动，系统关掉动画时不缓动，同 `scrollAnimationsEnabledBySystem`）；无头测试不能关系统设置，这条没有测试。**SHOULD 3（栓锁）**：没做，见上面「没做」。**SHOULD 4**：`shrinks` 沿着持有者往上走，直到有自己宽度的盒；弹性/网格项、浮动、脱离流、非块盒（单元格、行内块、表）都算收缩；测试多了 `<div>` 包着的、`<td><p>`、绝对定位盒里的 `<p>`。**SHOULD 5**：帧路径的测试（`tests/input.rs`：每帧一个 `scroll` 在该帧的 rAF 之前、偏移不后退、之后不再要帧；被阻止的滚轮不缓动），拟合测试冻结成测得的序列（见上）。**SHOULD 6**：`Glides` 一个类型。
- **NIT**：1（macOS）、2（缓动的第一个 `scroll` 在帧里）、3（没动的步不再让文档的矩形过期）、5（`restarted` 清掉 shell 的滑动）、8（这个提交的标题）做了；4（隐藏的页面）、6、7 没做。
- **缓动期间 `scroll` 处理器读矩形**：每帧一次整页放置（以前每格一次）。`scroll_bench.rs` 加了 `glide_on_list_2000_with_no_scroll_handler_work` 与 `…_that_reads_a_rect`（每 8 帧一格 100 px，报每格与每帧的 p50/p95）：**总控运行后填入**，判断要不要改：若每帧的读矩形开销接近 105 ms 的整页放置，缓动期间的 `scroll` 处理器会让帧掉；候选的办法是缓动期间只每隔几帧发 `scroll`，或让提供者在纯滚动后只平移已知的矩形。
- 体积：这一轮把渲染器与 shell 各自的一份曲线表、步进合成了 `Glides`，加上了戳、`gliding`、`settle`、`shrinks`、`scrolls_smoothly` 和匿名块的细化，源码的净变化约持平（估计，没有构建 release），第四阶段仍超出 40 KiB 约 17 KiB：这不是这一轮能靠删重复补上的，要么放宽预算，要么拿掉一个功能（上一轮记的平滑滚轮约 8.8 KB 是最大的一块，就地文字编辑的 `edit.rs`/`repaint.rs` 是另一块）。
