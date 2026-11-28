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

（实现者完成后填写）
