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

（实现者完成后填写）
