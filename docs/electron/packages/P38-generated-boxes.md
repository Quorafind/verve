# P38 生成内容盒：`::before`/`::after` 按 `display`、`position` 与盒属性成盒

**依赖**：P30（盒与绘制）、P31（行内文本）、P33（增量渲染）、P37（`flow.rs` 的标记步骤与 `Plan::Generated`；P37 合并后再派）
**规模**：M  **修改**：`crates/verve-layout/`（`flow.rs` 的 `generated()`、`tree.rs` 的盒、绘制、命中测试、P33 的增量键）、必要时
`crates/verve-dom/src/css/`（伪元素的计算值）、`tests/electron/apps/pseudo-boxes/`（新）、`crates/verve-gpui/tests/`（像素对照）
**体积**：≤ 40 KiB

## 起因

P37 第二轮在真实窗口里比对列表页时发现：Obsidian 式的 `.list-bullet` 圆点画不出来，plan 版也画不出来。用变体页
（`E:\verve-test\p37\bullet\`，Verve 与 Electron 39.8.10 各截一张）定位到：**`::before`/`::after` 不成盒**。
`crates/verve-layout/src/flow.rs` 的 `generated()` 只把 `content` 的文字做成一段行内文字（`Plan::Generated`），
伪元素自己的 `display`、`position`、`float`、宽高、背景、边框、圆角都被忽略；`content: ''` 则什么都不生成。
同样样式的真实元素（`<span>`）画得出来。

这正是 P41 缺口 14 的主因：Obsidian 阅读视图与编辑视图的圆点都是 `.list-bullet:after`——
`.list-bullet { position: relative; display: inline-flex; justify-content: center; align-items: center }` 里一个
`position: absolute; content: '\200B'; width/height: var(--list-bullet-size) /* 0.3em */; border-radius: 50%;
background-color: var(--list-marker-color)` 的伪元素（悬停与折叠时再改 `background-color`、`box-shadow`，带
`transition: transform .15s, box-shadow .15s`）。P37 的标记对 Obsidian 只管有序列表；无序列表的点全靠本包。

Obsidian 的 `app.css` 里有 134 条 `::before`/`::after` 规则，约 50 条要成盒：
- `position: absolute`（约 40 条）：`.list-bullet:after`、缩进参考线 `.markdown-rendered.show-indentation-guide li > ul::before`、
  表格选中框 `.cm-table-widget th.is-selected::after`、`.drag-ghost-hidden:before`、`.metadata-properties-heading:before`……
- `display: block`：`.search-input-clear-button:after`、`.cm-scroller::before`……
- `display: inline-block`：`.messageBar .closeButton::before`、`.changelog-item:before`……

## 目标与契约（Chromium / Electron 39.8.10 的行为为准）

- **何时成盒**：`content` 的计算值不是 `none`/`normal`（空串 `''` 算）且 `display` 不是 `none`。
- **在哪里**：`::before` 是源元素的第一个子盒，`::after` 是最后一个；在源元素的内容里，所以源元素是 flex/grid 容器时它是一个
  flex/grid 项（`order` 照常）。源元素是替换元素（`img`、`input` 等）时按 Chromium 的实际行为（先观察：`input` 的 checkbox 在
  `appearance: none` 时 Chromium 画不画 `::before`）。
- **怎么成盒**：和一个同样样式的元素一样——
  - `display`：`inline`（行内盒，可带背景、边框、内边距）、`inline-block`、`block`、`flex`/`inline-flex`、`grid`、`list-item`；
  - `position`：`relative`、`absolute`（含无 inset 时的静态位置，**包括 flex 容器里按 `justify-content`/`align-items` 对齐的静态
    位置**——Obsidian 的圆点就靠这个居中）、`fixed`、`sticky`；`float`；`z-index` 与层叠上下文；
  - 盒属性：宽高与 min/max、`margin`/`padding`/`border`/`border-radius`、`background`（颜色、图片、渐变）、`box-shadow`、`opacity`、
    `transform`、`overflow`，以及元素已支持的 `mask-image` 等。
- **内容**：文字（`counter()`、引号、`attr()` 由 verve-dom 算好）在伪元素自己的盒里排；`url()` 图片按元素已有的图片能力，做不到就
  记下。
- **不是 DOM 节点**：命中测试落在伪元素盒上时，目标是源元素（`event.target`、`elementFromPoint`、`:hover` 都是源元素）；
  `pointer-events: none` 的伪元素不接命中。源元素的 `getBoundingClientRect` 与 `scrollWidth`/`scrollHeight` 包含流内的伪元素盒（与
  Chromium 同）。
- **动画**：伪元素上的 `transition`/`animation` 跟元素一样跑（如果元素的已支持）；做不到就直接跳到终值并记下。
- **增量（P33）**：伪元素盒按 (源元素, `Before`/`After`) 定身份；悬停改伪元素样式（Obsidian 的
  `.list-collapse-indicator:hover ~ .list-bullet:after`）只重画或只重排受影响的部分，不许退回整页重排；改 `content` 使伪元素
  出现或消失时正确增删盒。P33 的 oracle 要覆盖这几种变化。

## 步骤

1. **观察 Electron 39.8.10**：写夹具应用 `tests/electron/apps/pseudo-boxes/`，一格一种情形：
   - `inline-block` 的点（`content: ''`，有宽高、背景、圆角），`inline` 带背景与内边距的文字；
   - `block` 的 `::before`、`float` 的 `::before`；flex 容器里的伪元素项（带 `order`）；
   - `position: absolute` 的 `::after`：有 inset、无 inset（静态位置）、在 `inline-flex` 居中的容器里（**原样照抄 Obsidian 的
     `.list-bullet` 三条规则**，变量代入 `0.3em`、`50%`、`#999`），以及 `pointer-events: none`；
   - `content: ''`、`none`、`normal` 三者对比；`counter()`；渐变背景；`box-shadow`；
   - 一段脚本：记下几个点的 `elementFromPoint`、源元素的 `getBoundingClientRect`，写进 JSON。

   和一个截图脚本（参照 `E:\verve-test\p37\capture.js`）。**由协调者在 Electron 上运行**，得到 `expected-chromium.png` 与 JSON。
2. **实现**：盒树里的伪元素盒（身份、样式来源、在父盒子里的位置）、绝对定位与静态位置、绘制、命中测试、几何查询、P33 增量。
3. **测试**：verve-layout 的几何测试；P33 oracle 覆盖伪元素的出现、消失与悬停改样式；`verve-gpui` 的像素对照。
   **注意**：`--screenshot` 的图由软件画家画，**没有字体，不画任何文字**（见 `crates/verve-gpui/tests/forms.rs` 开头）。本包的
   情形大多是形状（点、条、框），按每格墨迹的外框比；带文字的格子不要按墨迹比。协调者另外用真实窗口截图
   （`E:\verve-test\p37\grab-window.ps1`）比对整页。
4. **Obsidian**：协调者在 Obsidian 的阅读视图与编辑视图截图，无序列表有圆点（与 P37 一起关闭 P41 缺口 14），缩进参考线在。

## 验收

- 夹具页与 Electron 39.8.10 的图在容差内一致（软件画家的形状格子 + 协调者的真实窗口整页对照）；命中与几何的 JSON 一致。
- `cargo test -p verve-layout`、`-p verve-dom`、`-p verve-gpui --features jit`（含 P33 oracle、`real_frames`）通过；体积 ≤ 40 KiB。
- Obsidian 两种视图的无序列表有圆点；P41 缺口 14 关闭。
- 盒变多不拖慢主题页：P42 的 list2000 与 Obsidian 启动的测量不退步（协调者测）。

## 不做

`::first-line`、`::first-letter`、`::backdrop`、`::placeholder`、`::selection` 的绘制；`content` 里的 `element()`、`leader()` 等少见
函数；伪元素上的 `contenteditable` 与选区。

## 状态

已实现，**没有跑任何测试**（只有 `cargo check`、`cargo fmt` 与风格检查），由总控跑；缺口 14 在总控看过 Obsidian 的两种视图之前保持「待验证」。

- **观察（步骤 1）**：夹具 `tests/electron/apps/pseudo-boxes/`（560 x 800，40 格，每格 132 x 68，四列，格 i 在 `(4 + 140 * ((i-1) % 4), 4 + 72 * ((i-1) / 4))`，形状黑色、文字红色），Electron 39.8.10 的图 `expected-chromium.png`，`E:\verve-test\p38\out2\pseudo.json` 与悬停的两张图（`ink.ps1` 量墨迹框，`ink.csv`）。从图上看到的、与直觉可能不同的几点：`content: none`/`normal` 没有盒，`''` 有；`display: list-item` 的 `::before` 有自己的标记，`::before::marker` 的样式生效；`display: contents` 的元素仍生成 `::before`；`position: absolute` 的伪元素没有 inset 时，在行内文字之后的静态位置是**同一行、文字之后**（格 12），在 `inline-flex` 里则居中（格 14、15，Obsidian 的圆点）；`pointer-events: none` 的伪元素照样画，只是不接命中（格 19），命中到伪元素时 `elementFromPoint` 答源元素（格 18、20），悬停到伪元素上，源元素 `:hover`，伪元素自己的 `:hover` 规则生效（格 33，34 的 `none` 则不）；`appearance: none` 的 checkbox 有 `::before`（格 32），`img` 没有。
- **dom**：伪元素盒有了**编号**，像元素一样被读：`verve_dom::dom::pseudo_node(元素, Before/After)` 给出一个编号，带着元素的槽位号和一个没有节点会用的代数（254、255；节点的最大代数改为 253），`Snapshot::style(编号, 属性)` 读伪元素盒的样式，`Snapshot::pseudo_source(编号)` 反查，`Snapshot::parent_of(编号)` 是源元素（继承用）。布局里所有「按节点读样式」的代码（`props::read`、`Paint::read`、行内的 `style::read`、`has_edges`、`edges_of`、`span_paint`）不改就能读伪元素；改的只有几处沿父链走的地方（`style.rs` 的 `weight_of`、`is_rtl`、`lang_of`、继承长度，`flow.rs` 的 `propagated`）改走 `parent_of`。`Dom::id_at(槽位)` 是反查要用的。
- **layout**：`flow.rs` 的 `generated()` 不再做一段行内文字，而是把伪元素当作源元素的子元素走 `element()`：`inline` 是一个行内元素（`Open`/文字/`Close`，可带背景、边框、内边距），`inline-block` 等是原子行内盒，`block`/`flex`/`grid`/`list-item` 是流内盒，浮动与绝对定位是 `Aside`（静态位置、flex 里的对齐都走元素已有的那条路）；`flatten()` 遇到伪元素编号就给出 `content` 的文字（`Plan::Generated`，文字的 `owner` 是源元素，样式是伪元素自己的）。`display: contents` 的元素现在也生成伪元素。`BoxNode::pseudo_of` 记着源元素，命中框（`Hitbox`）的节点是它：外壳的命中、`:hover`、事件目标都是源元素（第三轮起 JS 的 `elementFromPoint`、`elementsFromPoint` 与无目标的指针输入也是，见第三轮）；`pointer-events: none` 不画命中框。盒的 `node` 是伪元素编号，所以 `by_node` 是 (元素, 部件) 的身份，几何查询 `engine.rect(伪元素编号)` 可用。
- **P33 的增量**：`incremental.rs` 的 `marker_looks` 改为 `generated_changes`：`::before`/`::after` 的样式变了、`content` 没变，且变的只是画（背景、阴影、边框色、透明度：`Impact::Paint`/`Composite`）、伪元素有自己的盒，则是 `Step::Paint`（悬停改圆点颜色不重排）；伪元素没有盒（行内的）而变了，则源元素所在的块重读行（`Holders`）；有盒而变了布局（`Layout`）、`content` 变了、伪元素出现或消失，则是 `Full`（正确，但没有更细）。守卫：`verve-layout/tests/incremental_pseudo.rs`（种子化的编辑与悬停，对照从头布局；悬停只重画；类的出现与消失；文字改动只重读自己的块）。
- **测试**：`verve-layout/tests/pseudo_boxes.rs`（headless 度量下的几何：块、浮动、flex 项的 `order` 与 `gap`、绝对定位的 inset、Obsidian 的 `.list-bullet` 三条规则逐字抄入后圆点在 `inline-flex` 里居中（普通与阅读视图的浮动版）、命中目标、`content` 三者、行内伪元素的背景、源元素的 scroll 尺寸）、`verve-layout/tests/incremental_pseudo.rs`、`verve-gpui/tests/pseudo_boxes.rs`（`#[ignore]`，开真窗口；按每格形状的墨迹框比，1px；另有一个不开窗口的测试钉住图里哪些格有墨迹）。
- **没做 / 与 Chromium 不同**：
  - 格 16、17、37（阅读视图的 `float: inline-start`/`margin-inline-start`、缩进参考线的 `inset-inline-start`）等 **P39** 的逻辑属性，像素测试里列在 `LATER`；
  - 绝对定位的伪元素夹在行内文字之后、没有 inset（格 12）：静态位置是文字**之后同一行**，这里取块级静态位置（文字之下），行内静态位置没做；
  - `display: list-item` 的伪元素的标记（格 30、31）：`marker::read` 读 `(元素, Marker)`，层叠不给伪元素的伪元素（`::before::marker`）出样式，所以没有标记；
  - `input[type=checkbox|radio]` 与 `appearance: none` 的 `::before`（格 32）：`verve-dom` 的 `is_part_of` 把 `input` 排除在外，Chromium 对这类 `input` 生成；
  - `url()` 的 `content` 仍不画；伪元素上的 `transition`/`animation` 不跑（动画覆盖层按节点，伪元素没有），样式直接跳到终值；
  - 伪元素有自己的盒而布局属性变了，或 `content`、出现与消失：整页重排，没有只重排受影响的部分；
  - 伪元素的 `getClientRects` 与 `:hover` 里没有，`scrollWidth`/`scrollHeight` 按在流的盒算（测试里有）；
  - 溢出裁剪的伪元素（格 28）在 `Scroller` 里以伪元素编号出现，滚轮不会滚它。


### 第二轮（总控第一次中央跑之后）

中央跑：像素测试 34/40 格对，增量测试一条、几何测试一条失败。原因与处理：
- **格 7（`float: right` 的 `::after` 低了 15 px）**：`flow.rs` 的 `assemble` 把跟在文字之后的浮动（`Step::Aside`）放到那段文字的匿名盒**之后**（`flush` 的 `deferred`），所以浮动落在文字那一行的下面；Chromium 把它放在遇到它的那一行的顶上。现在 `flush` 把 `float` 的 aside 放在匿名盒**之前**（flex 容器里不动；绝对定位的仍在之后）。对一行的文字正确；**多行文字之后的浮动仍是已知缺口**：它在整段的顶而非最后一行的顶（格 7 因此仍在像素测试的 `LATER`；以前是整段之下，同样不对）。元素的浮动同理受益。这也是几何测试 `a_floated_list_bullet_of_the_reading_view…` 得到 `[35, 10, 5, 10]` 的原因：第一个圆点低了一行，把第二个挤到它右边。该测试的期望（22）本来对；现在拉出 0.8em 用 `margin-left`，不再依赖 P39 的 `margin-inline-start`。
- **格 39（`position: relative` 的 `left`/`top` 没生效）**：不是伪元素的问题，是 `layout.rs` 的 `read`：行内原子盒（`inline-block`）的位置由行给出，taffy 单独排它，它的相对偏移没加上。现在加上 `offset_of`（元素的 `inline-block` + `relative` 同受益）。
- **格 27（`transform: translate() scale(1.5)`）**：不是 P38 的：绘制只执行 `transform` 里的平移（`transform.rs` 开头：缩放、旋转、倾斜 P35 只画在图片上），盒按 (10, 6) 移了但没有以中心缩放，所以左边少 5 px、下边少 3 px。列入像素测试的 `LATER`。
- **格 12、30、31**：已知缺口，不小，列入 `LATER`，各带原因（行内静态位置；`::before::marker` 没有样式）。
- **增量测试 `moved`**：圆点是绝对定位，`repaint` 的分块重画只做流内的块（`top_of` 对非流盒给 `None`），回到 `replace()`，而 `replace()` 一律置 `stats.moved`。没有东西动：滚动偏移没变、布局没变（Paint/Composite 的变化不含 `transform`）。现在 `repaint` 在偏移未变时不让 `replace()` 置 `moved`（`changed`、重建的分块数照旧）。
- 没跑任何测试（只有 `cargo check`）；由总控跑。

### 第三轮（评审之后）

第二轮中央跑只剩格 7：浮动改到匿名盒之前后，跟在两行文字之后的浮动到了整段的顶，Chromium 在第二行。**这是已知缺口，没有修**：浮动要放在遇到它的那一行的顶，需要行内引擎自己放浮动（或在最后一个强制换行处拆开这段），不是本包的小改动。格 7 留在 `LATER`。评审（`p38-review.md`）之后：
- **M1（JS 的命中）**：`document.elementFromPoint`、`elementsFromPoint` 与 `sendInputEvent`、无头、拖放、右键菜单回退、检查器的指针输入走 `verve-dom` 的 `hit_test`，它扫 `state.rects`，伪元素编号的代数不是节点的代数，全被 `is_connected` 滤掉：命中落到源元素之下的元素（格 18 的 `u18`、格 33 的 `c33`），`:hover` 也不到 `s33`。现在 `Document::set_hit_provider`（`PageLayout::install` 装 `engine.hit_test`）：有提供者时用它的答案（它有伪元素盒的源元素、`pointer-events`、绘制顺序、裁剪），它答 `None`、或答的不是接通的元素时仍扫 `state.rects`（`tests/input.rs` 等用 `set_rects` 的没有提供者）。守卫：`verve-electron/tests/pseudo_hit.rs`（无头；格 18、19、33、34 的答案取自 `pseudo.json` 的 `hit`/`hover`：`s18 u18 u19 u19 s33 c34`，`elementsFromPoint` 在格 33 是 `s33 c33 HTML`，指针移过格 33 的 `::after` 后 `s33` 是 `:hover`）。
- **S3（`caretRangeFromPoint`、按下与拖选在带文字的伪元素盒上）**：`inline/query.rs` 的 `position_at` 取最上面的、含这个点的块，而 `inline-block`/块的伪元素现在自己是一个块，只有生成的文字，`?` 就给 `None`。现在取**第一个有可选文字的**块（`find_map`）。
- **S1 的缓解**：`flow.rs` 只对**在本段第一个 `<br>` 之前遇到的**浮动上提；`<br>` 之后的浮动留在整段之下（和旧序一样，Chromium 在第二行，所以仍低一行）。三种坏情形：不能与第一行并排的浮动（不变，仍在 y=0 并把文字推下去）；`<br>` 之后（改善为旧序）；长段落末尾（不变，仍太高）。`white-space: pre` 里保留的换行没有处理。几何测试钉住元素的情形：`text<span float:right>` 在文字的那一行，`<br>` 之后的在整段之下。
- **S5**：`State::forget_nodes` 也删被释放元素的 `::before`/`::after` 编号在 `rects`、`fragments`、`scroll_offsets`、`scroll_extents` 里的项。
- **S6**：增量 oracle 的 `.hv::after` 加了 `position: relative; left: 3px; top: 2px`（格 39 的情形）；新增 `a_hover_that_changes_an_inline_pseudo_element_rereads_only_its_block`（行内伪元素的悬停是 Holders 重读，不是 Full）。
- **NIT 已做**：`MAX_GENERATION` 的注释改英文；`pseudo_place`、`Dom::id_at` 改 `pub(crate)`；`is_pseudo_node` 用 `pseudo_place(id).is_some()`；本节的路径（`out2`）。
- **没做**：
  - **S2**（伪元素生成的文字用源元素的 `pointer-events` 与 `cursor`）：要把文字的 `owner` 改成伪元素编号，而 `owner` 还是文字片段的节点（选区、字形、`read_generated` 的样式来源），改了要连着改这些，没有测试跑就不动。症状：`pointer-events: none` 的绝对伪元素上有字时，字上仍指向源元素。
  - **S4**（Obsidian 勾选框的对勾）：`input` 的 `::after` 是 `is_part_of` 排除的，已在「没做」里。
  - 其余 NIT：`display: table` 的伪元素文字；检查器盒模型把伪元素命中框并入；`offset_of` 不算百分比、相对偏移不在 `scrollHeight`；`generated.anchors` 不按 `shown` 滤；`BoxNode::pseudo_of` 的 8 字节；行内相对定位源里的绝对伪元素的包含块；提交的 scope 名。都不是回归，留待。
  - `elementsFromPoint` 返回的是命中元素的祖先链，Electron 的栈含被盖住的兄弟（`[s18, u18, c18, HTML]`）：旧缺口，不是 M1 的一部分。
- **要 Electron 观察（请总控跑）**：
  1. 浮动放不进第一行：`<div style="width:100px;font:10px Arial">`，文字宽于 40px，后跟 `<span style="float:right;width:60px;height:10px;background:#000">`：浮动在第一行之下吗？文字在 y=0 吗？
  2. `<br>` 之后的浮动：`aa<br>bb<span style="float:left;width:20px;height:20px">`：浮动在第二行的顶吗？`aa` 不动吗？
  3. 三行段落末尾的浮动：在最后一行的顶，还是在它之下？
  4. `caretRangeFromPoint` 在带文字的 `inline-block` `::before` 上，与在块的 `::after` 上：容器与偏移是什么？
  5. `pointer-events: none` 的绝对 `::after` 盖在另一个元素上，指针在它的**文字**上：目标是下面的元素吗？（S2）光标呢？
  6. `appearance: none` 的 `<progress>`、`<meter>`、`<select>`、`<textarea>`、`<input type=radio|range|text>`：哪些生成 `::before`/`::after` 的盒？（格 32 只定了 checkbox 与 img。）
  7. `::after { content: 'x'; display: table }`：文字画出来吗（匿名单元格）？
  8. `elementsFromPoint` 在 `s18 pseudo`：栈是否含被盖住的兄弟（Electron：`[s18, u18, c18, HTML]`）？是否要把它并入命中提供者的答案？
- 没跑任何测试（只有 `cargo check`）；由总控跑。

### 第四轮（Electron 对评审问题的回答）

答案在 `E:erve-testeview-obsnswers.json`、`answers.png`。它们**取代**第三轮里浮动的缓解（「`<br>` 之前才上提」）与「要 Electron 观察」的 1–8 条。
- **浮动的规则（Q1–Q3）**：Electron：浮动放在锚点所在那一行的顶，若与那行的内容并排放得下；放不下，就放在那一行的正下方；之前的行不动。Q1（100 宽，文字 80.6，后跟 60 宽的 `float:right`）：文字在 y=0，浮动在 y=11；Q2（`aa<br>bb<float>`）：浮动在第 2 行的顶，`bb` 被推到它旁边，`aa` 不动；Q3（两行之后）：浮动在最后一行的顶、靠右。
  - **做了**：`layout.rs` 的 `hoist_floats`（在 `settle` 里，跟在 `follow_ghosts` 之后）：树里这种浮动仍在文字的匿名盒**之后**（`flow.rs` 的 `flush` 恢复为原序，第二、三轮的「上提」与「`<br>` 之前」撤掉）；行排好以后，若这段**只有一行**，且这一行与浮动（含像素的外边距）合起来放得下父盒的内容宽，才把它们在 taffy 的子序里挪到匿名盒之前（并排），否则留在之后（行的正下方）。只改 taffy 的子序，盒的顺序（绘制、命中）不动；每次 `settle` 按当前的行重新决定，文字变长放不下时会挪回。
  - **结果**：Q1 对了（几何测试 `a_float_that_does_not_fit_beside_the_line_it_is_met_on_goes_under_the_line`：浮动 `[40, 10, 60, 10]`）；一行的 UI 行（`Title<span float:right>badge</span>`）与 Obsidian 的阅读视图圆点仍在行上。
  - **仍是已知缺口**：Q2、Q3 与格 7（**跟在多行文字之后的浮动**）：这段不止一行，浮动在整段之下，比 Electron 低一行（Q2：y=22 对 11，`bb` 没被推开；Q3：y=22 对 11）。要对，须算出锚点在哪一行并在那一行处拆开这段（或由行内引擎自己放浮动），这不是小改动。格 7 留在像素测试的 `LATER`，几何测试把现在的位置（低一行）钉住并注明。多个紧跟着的浮动按一组一起决定；`white-space: pre` 的换行同样只按行数算。
- **Q4（`caretRangeFromPoint`）**：Electron：在 inline-block `::before` 的文字上是第一段真实文字的偏移 0（`real`, 0）；在块 `::after` 的文字上是它前面那段真实文字的末尾（`block`, 5）。`position_at` 第三轮只做了前者（下面的块答）；现在后者也有：点在一个只有生成文字的块上而没有别的块可答时，取在它之前的最近一个有可选文字的块的末尾。几何测试 `a_point_over_the_text_of_a_pseudo_element_is_a_text_position_of_the_real_text` 钉住两者。
- **Q5（S2）**：Electron：`pointer-events: none` 的绝对 `::after` 的文字上，命中的是下面的元素。做了：生成文字的 `owner`（片段的 `node`）现在是伪元素编号（`flow.rs` 的 `generated_text`），`gpui` 的 `work_out_text_cursor` 按它读 `pointer-events` 与 `cursor`，答案是它的源元素。**没有测试**跑（要真窗口的文字命中，无头的软件画家没有文字）；请总控在真窗口里看 cell 19 把 `::after` 加上文字的情形。
- **Q6（哪些元素生成 `::before`/`::after`）**：Electron：有：`progress`、`meter`、`input` 的 radio、checkbox（`appearance: none`）、range、`button`；没有：`select`、`textarea`、`input` 的 text。做了：`verve-dom` 的 `is_part_of` 对 `input` 只放 `checkbox`/`radio`/`range`；`flow.rs` 的 `build_content` 对 `Sort::Checkbox/Radio/Range/Progress/Meter`（自己画的控件）仍不做子元素，但做 `::before`、控件的文字、`::after`。几何测试 `the_controls_that_have_pseudo_element_boxes_are_the_ones_electron_gives_them`。这是 Obsidian 勾选框 `input[type=checkbox]:checked::after`（带 `appearance: none` 的对勾）的另一半，缺口 14；**没有在真窗口看过**，由总控看 Obsidian 的任务列表。未测：没有 `appearance: none` 的 radio/checkbox 是否也生成（这里生成，Chromium 应同）。
- **Q7（`display: table` 的伪元素的文字）**：Electron 画出文字（匿名单元格）。**没做**：`make_box` 把 table 交给 `visit_table`，它只读 DOM 子节点，伪元素没有；要给伪元素造一个匿名单元格，不是小改动。仍列在「没做」。
- **Q8（`elementsFromPoint` 的栈含被盖住的兄弟）**：旧缺口，不动。
- 没跑任何测试（只有 `cargo check`）；由总控跑。
