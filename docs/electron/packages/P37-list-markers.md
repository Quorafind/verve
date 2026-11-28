# P37 列表标记：`::marker` 盒、`list-style`、`list-item` 计数器

**依赖**：P30（盒与绘制）、P31（行内文本）、P33（增量渲染）、verve-dom 已有的 `::marker` 伪元素与 CSS 计数器（`css/pseudo.rs`、`css/counters.rs`）
**规模**：M  **修改**：`crates/verve-layout/`（标记盒的生成、放置与绘制）、必要时 `crates/verve-dom/src/css/`（`list-style` 的取值、
`::marker` 的样式、`list-item` 计数）、`tests/electron/apps/lists/`（新）、`crates/verve-gpui/tests/`（像素对照）  **体积**：≤ 40 KiB

## 起因

P41 缺口 14：Obsidian 的阅读视图与编辑视图里，普通列表项前没有圆点。查下来不是 Obsidian 特有：**verve-layout 根本不生成标记盒**
（`display: list-item` 只被当成块）。verve-dom 已经认得 `::marker`、`list-style-type`（UA 样式表：`ul { list-style-type: disc }`、
`ol { list-style-type: decimal }`、`li { display: list-item }`）并会算计数器，但没有人把标记画出来。于是任何应用的 `<ul>`/`<ol>`
都没有圆点和序号。

Obsidian 的用法（`app.css`）两种都要：
- 普通列表用原生标记：`ul > li::marker { color: var(--list-marker-color) }`，嵌套的 `list-style-type: disc`，`ol` 的
  `list-style-type: var(--list-numbered-style)`；
- 它自己的圆点：`.markdown-rendered ul.has-list-bullet { list-style-type: '\200B' }`（零宽字符串标记），再用浮动的
  `.list-bullet`（`float: left; margin-inline-start: -0.8em`）和它的 `::after` 画点。

## 目标与契约（Chromium / Electron 39.8.10 的行为为准）

- **标记盒**：`display: list-item` 的元素有一个 `::marker` 盒，除非 `list-style-type: none` 且 `::marker` 没有 `content`。
  - `list-style-position: outside`（默认）：标记放在首行起点之外、与首行基线对齐，不占内容宽度，不影响列表项的布局；
    `inside`：标记是首行开头的一个行内盒。
  - 标记文字：`disc` `circle` `square` 用 Chromium 的符号加一个空格（`• `、`◦ `、`▪ `，以 Chromium 实际画法为准，先观察）；
    `decimal` 等序号型为「序号 + `. `」；`<string>`（如 `'\200B'`、`'- '`）原样；`::marker { content: … }` 覆盖它们。
  - 支持的 `list-style-type`：`none disc circle square decimal decimal-leading-zero lower-alpha upper-alpha lower-latin upper-latin
    lower-roman upper-roman lower-greek` 与 `<string>`；其余（以及 `list-style-image`）按 Chromium 的回退处理，写进「状态」。
  - `::marker` 能用的属性按 CSS Lists 3：`color`、`font-*`、`content`、`white-space`、`unicode-bidi`、`direction`；其余不生效。
- **计数**：`list-item` 计数器——`<ol start>`、`<ol reversed>`、`<li value>`、`counter-reset`/`counter-increment: list-item`；
  verve-dom 的计数器是唯一的来源，不另写一份。
- **增量（P33）**：插入、删除、重排列表项会改后面各项的序号；改 `list-style-*` 或 `::marker` 的样式要重画。P33 的影响分级与
  oracle 测试要覆盖这几种变化，不许因此退回整页重排。
- 查询：`getBoundingClientRect`/`getClientRects` 不含 outside 标记（与 Chromium 同）；标记不是 DOM 节点。

## 步骤

1. **观察 Electron 39.8.10**：写夹具应用 `tests/electron/apps/lists/`（各种 `list-style-type`、`inside`/`outside`、嵌套、`start`/
   `reversed`/`value`、`::marker` 改色改字号改 `content`、字符串标记 `'\200B'` 与 Obsidian 的 `.list-bullet` 浮动写法、RTL 一项），
   和一个用 `webContents.capturePage` 截图的脚本。**由协调者在 Electron 上运行**，得到 `expected-chromium.png` 与每项标记的位置
   （脚本用 `Range`/`getClientRects` 量不到标记时，就以截图为准）。
2. **实现**：标记盒的生成（verve-layout 的盒树）、放置（outside 的负偏移与基线对齐、inside 的行内盒）、文字（计数器与格式化）、
   绘制；P33 的增量路径。
3. **测试**：verve-layout 的单元测试（每种类型的文字、放置的几何）；P33 oracle 覆盖插入/删除列表项；`verve-gpui` 的像素对照
   （照 `tests/images.rs` 的 `the_picture_the_electron_binary_…`：`--screenshot` 出图，与 `expected-chromium.png` 比，容许少量边缘差）。
4. **Obsidian**：协调者在 Obsidian 的阅读视图截图，普通列表与任务列表的圆点在。

## 验收

- 夹具页与 Electron 39.8.10 的截图在容差内一致；每种支持的 `list-style-type` 的文字与位置与 Chromium 同。
- `cargo test -p verve-layout`、`-p verve-gpui --features jit`（含 P33 oracle、`real_frames`）通过；体积 ≤ 40 KiB。
- Obsidian 阅读视图的列表有圆点（P41 缺口 14 关闭）。

## 不做

`list-style-image` 的图片（回退到类型并记录）；`@counter-style` 自定义计数样式；`::marker` 上的动画与过渡。

## 状态

已实现，没有跑任何测试（只有 `cargo check` 与整个工作区的一次 clippy），由总控跑；缺口 14 在总控看过 Obsidian 的阅读视图之前保持「待验证」。

- **观察（步骤 1）**：夹具 `tests/electron/apps/lists/`（560 x 800，Arial），Electron 39.8.10 的图 `expected-chromium.png` 与 `E:\verve-test\p37\out\lists.json`。从图上量出的几何（14px Arial，ascent A = 13）：
  - `disc`/`circle`/`square` 不是字，是边长 `(A*2/3+1)/2`（整数除法，13 时为 4）的小方块/圆/方环，圆环是 1px 线、向外半像素；顶边在基线上方 `A - (A/2+1)`（6）；
  - outside：点的左边在内容起点左 `A+2`（15）；RTL 是镜像（内容右边之右 `A+2`，减去点宽）；
  - inside：点从行首起，整个标记在行里占 `A+6`（19），RTL 同样镜像；
  - 数字和字符串标记：文字为「序号 + `. `」，outside 时右端齐内容起点（RTL：从内容右端起，读成 ` .1`，句号在数字左边），`::marker { font-size }` 会撑高第一行（24px 时 li 高 23，不是 20）。
- **dom**：每个 `display: list-item` 的元素都有 `::marker` 盒（`css/cascade.rs` 在没有规则写 `::marker` 时也生成，同样式的项共用一个样式），盒里的文字由 `list-style-type` 算出（`css/pseudo.rs::marker_pieces`：字符串原样，序号型为 `counter(list-item, 类型)` 加 `. `，圆点与 `none` 没有文字，布局按类型画）。`list-item` 计数器（`css/counters.rs`）：`ol` 重置为 `start-1`（`reversed` 时为 `start+1`，缺省为项数），`li` 加一（`reversed` 减一）或取 `value`，页面写了 `list-item` 就按页面的。新增 `lower-greek`，`decimal-leading-zero` 的负数；UA 表补了 `ul ul`/`ul ul ul` 的 `circle`/`square`；`list-style` 简写展开成三个长属性。
- **layout**：新文件 `marker.rs`。`inside`：标记是项内容的第一个行内项（文字走 `Plan::Generated`，圆点是 `Plan::Bullet`：宽 `A+6`、没有字形、在 `TextFragment::bullet` 里由绘制器画点）。`outside`：不在布局里，`BoxTree::markers`（建树时按项的盒下标记下已塑形的文字或圆点），由项的盒在 `paint_box` 里画，放在项内容起点之外、第一行基线上（项里第一个在流的行，进到第一个块子盒里找）；它不占地方，所以 `getBoundingClientRect`/`getClientRects` 里没有它。标记的字体比正文大时第一行要变高：项的第一个行内运行里放一个零宽的 `Plan::Strut`（用 `::marker` 的样式），行高由它取最大。空的 `li` 有一行（零宽空格），与 Chromium 同。
- **P33 的增量**：块级结构（插入、删除、移动项）本来就是 `Full`（见 P33 「状态」），改后面各项的序号也落在这一条里：标记文字变了，`snapshot.pseudo` 就是另一个 `Arc`，`same_inputs` 的 `Arc::ptr_eq` 判 `Full`。项里的文字改动仍走 `Holders`：`reread_inline` 与 `build_content` 用同一段标记步骤，`BoxTree::markers` 的键（盒下标）不变。`list-style-*` 在 `impact.rs` 里没有登记，按未知属性算 `Layout`。守卫：`tests/incremental_lists.rs`（种子化的列表编辑，对照从头布局的显示列表、盒与片段；它另起一个文件，因为 `incremental.rs` 再加就超过 1500 行）。
- **测试**：`verve-dom/tests/css_marker.rs`（文字、计数、`start`/`reversed`/`value`、嵌套、各类型、`content`、插入后重编号、`list-style` 简写、嵌套默认符号）、`verve-layout/tests/markers.rs`（headless 度量下的几何：数字与圆点的位置、inside/outside、RTL、块在前的项、空项、较大的 `::marker` 字号、`start`/`reversed`/`value`）、`verve-layout/tests/incremental_lists.rs`、`verve-gpui/tests/lists.rs`（`#[ignore]`，开真窗口；`--screenshot` 的图由软件绘制器画，**软件绘制器没有字体，图里一个字也没有**，所以只比画出来的圆点：圆盘、圆环、方块、嵌套的 `ul`、inside 的圆点、`::marker` 的红色圆点，逐个比墨迹的包围盒，1px；整图的份额放在 6%，实测 5.20%，几乎全是 Chromium 画了而软件绘制器没画的文字，与不带标记的计划版（5.25%）分不出，只防页面什么都没画或画成乱码。数字、字符串、`content` 的标记和 `.list-bullet` 的格子都去掉了：前者的几何归 `verve-layout/tests/markers.rs`，真窗口的对照见下；后者等 P38）。
- **没做 / 与 Chromium 不同**：`list-style-image`（回退到类型）、`@counter-style`、`::marker` 的动画；`list-style-type` 里 Chromium 认得而这里不认得的（阿拉伯-印度数字、CJK 等）按十进制；块在前的项（`<li><p>…`）里标记不会撑高第一行；`ul`/`ol` 的缩进 UA 表写的是 `padding-left`，Chromium 是 `padding-inline-start`，RTL 的列表盒因此在另一侧（像素对照把 RTL 区域挖掉了，标记自己的镜像几何已按 Chromium 的图写）；outside 标记画在项的盒的阶段（背景之后、文字之前），Chromium 画在文字阶段，两者只在标记与别的盒重叠时才看得出；`::marker` 的 `white-space`、`unicode-bidi` 不读。
- **真窗口的对照（第二轮）**：总控在 P37 版里打开 lists 应用，把真窗口（GPUI 画、DirectWrite 字）从屏幕上抓下来（`E:\verve-test\p37\real-p37-lists.png`，计划版 `real-plan-lists.png`），按测试自己的公式（差超过 48 的像素份额，RTL 区域不算）与 `expected-chromium.png` 比：

  | 对 Chromium 的图 | 计划版 | P37 |
  |---|---|---|
  | `--screenshot`（软件绘制器，没有字） | 5.25% | 5.20% |
  | 真窗口（GPU，有字） | 2.42% | 1.22% |

  标记在真窗口里与 Chromium 的差在约一像素内，除了：
  - **RTL 的列表盒**在另一侧：`ul`/`ol` 的缩进没有逻辑属性，归 P39；
  - **`'\200B'` + `.list-bullet` 一节**：浮动的 `.list-bullet` 的 `::after` 圆点没画，计划版也没画。原因（用 `E:\verve-test\p37\bullet\` 的变体页查出）：写了 `display: inline-block` 加尺寸或背景的 `::before`/`::after` 没有盒，`flow.rs` 的 `generated()` 只用 `content` 做一段行内文字，不看伪元素的 `display` 与盒样式，`content: ''` 什么都不做。归 **P38（生成内容的盒）**，P37 不动；
  - **`::marker font-size 24px` 一节之后差 1px**：下一个标题（`::marker content`）在 Verve 的 y=585，Chromium 的 y=584，上面的都对。原因是行高的半行距：Chromium 的 `FontHeight::AddLeading` 把基线以上的半行距**向下取整**，基线以下是行高减去它（24px Arial 的 ascent 22、descent 5，行高 20，半行距 -3.5：上 18、下 2；正文的 strut 是 15 和 5；行高 23）；`extents()` 没取整，上 18.5、下 1.5，行高 23.5，两项共多出 1px。改为与 Chromium 同（`inline/vertical.rs`，外置标记的基线 `marker.rs` 也用它），几何测试 `markers.rs::half_of_the_leading_is_rounded_down_…`。这一改动在所有行高上生效（行高减内容高为奇数时，字落在整像素上，不再是半像素），整套 `verve-layout` 与像素测试要由总控跑一遍。
