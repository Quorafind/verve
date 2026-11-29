# P45 CSS 遮罩：`mask-image` 及其长写

**依赖**：P30（盒与绘制）、P35（图片与 SVG 的解码与栅格化）、P38（生成内容盒：Obsidian 的遮罩多在伪元素上）
**规模**：M  **修改**：`crates/verve-dom/src/css/`（`mask` 简写与长写、`-webkit-` 别名的计算值）、`crates/verve-layout/`（绘制项：
遮罩层）、`crates/verve-gpui/`（GPU 路径与 `--screenshot` 的软件画家都要按遮罩画）、`tests/electron/apps/masks/`（新）
**体积**：≤ 40 KiB

## 起因

P37–P39 合并后看 Obsidian 的列表：已完成的任务没有勾。勾是 `input[type=checkbox]:checked:after`——一个白色的 `::after`，用
`-webkit-mask-image: url("data:image/svg+xml,…")` 遮成勾形，盖在复选框的强调色上。画家不认遮罩，不遮就画成白方块盖住整个
复选框，于是临时改成「被图片遮罩的盒不画」（合并 d79bd183b），复选框现在显示但没有勾。兼容矩阵缺口 17。

Obsidian 的 `app.css` 有 11 条遮罩规则：已完成任务的勾；搜索框的放大镜（`.search-input-container:before`）与清除按钮
（`.search-input-clear-button:after`）；消息栏的图标（`--message-bar-icon`、`--closing-button-icon`）；PDF 查找栏；Bases 表头的
排序箭头；移动端导航栏文字的渐隐（`linear-gradient`）。图标类都是 `url(data:image/svg+xml,…)`，在 `::before`/`::after` 上，配
`mask-size`（`cover`、`65%`）、`mask-position`（`52% 52%`）、`mask-repeat: no-repeat`。

## 目标与契约（Chromium / Electron 39.8.10 的行为为准）

- 属性：`mask-image`（`none`、`url()`、`linear-gradient()`/`radial-gradient()`，可多层）、`mask-size`、`mask-position`、`mask-repeat`、
  `mask-origin`、`mask-clip`、`mask-mode`（`alpha` 与 `luminance`；`url()` 的图片默认按 alpha）、`mask-composite`，以及 `mask` 简写；
  `-webkit-mask-*` 是同一组属性的别名（Chromium 两者共用计算值），`-webkit-mask-composite` 的旧关键字按 Chromium 映射。
- 绘制：遮罩作用于整个盒及其后代（与 `opacity` 一样建立层叠上下文），图层按 `background-*` 的同样规则铺放；`url()` 的 SVG
  按其固有尺寸或 `mask-size` 栅格化（复用 P35 的 SVG）；数据 URL 与相对 URL 都要支持。
- 命中测试不受遮罩影响（Chromium：遮罩不改变命中区域）。
- 去掉 d79bd183b 的临时做法（被图片遮罩的盒不画）。

## 步骤

1. **观察 Electron 39.8.10**：写夹具应用 `tests/electron/apps/masks/`（每格一种：图片遮罩的各种 `size`/`position`/`repeat`，渐变遮罩，
   多层与 `composite`，`luminance`，遮罩在伪元素上，**原样照抄 Obsidian 的勾、放大镜、清除按钮三条规则**），截图脚本参照
   `E:\verve-test\p38\capture-offscreen.js`。**由协调者在 Electron 上运行**。
2. **实现**：计算值、绘制项、GPU 与软件两条画法；P33 的增量（改遮罩只重画）。
3. **测试**：verve-dom 的计算值测试；verve-layout 的绘制项测试；`verve-gpui` 的像素对照（形状的墨迹，`--screenshot` 不画文字）。
4. **Obsidian**：协调者截图，已完成任务有勾，搜索框有放大镜。

## 验收

- 夹具页与 Electron 的图在容差内一致；Obsidian 的勾、放大镜、清除按钮在。
- 各套件与像素测试通过；体积 ≤ 40 KiB；兼容矩阵缺口 17 与缺口 14 关闭。

## 不做

`mask-border-*`；SVG 的 `<mask>` 元素作为 CSS `url(#id)` 引用（若成本高，记下）；`clip-path` 另说。

## 状态

（实现者完成后填写）
