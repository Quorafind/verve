# P39 逻辑属性：`*-inline-*`、`*-block-*`、`inset-inline`、逻辑圆角与 `float`/`clear` 的逻辑值

**依赖**：P22（层叠与计算值）、P30（布局读的物理属性）、P37（UA 样式表里列表的缩进；P37 合并后再派）
**规模**：M  **修改**：`crates/verve-dom/src/css/`（声明的展开、按方向映射、UA 样式表、`getComputedStyle` 与 `el.style`）、必要时
`crates/verve-layout/src/props.rs`（`float`/`clear` 的逻辑值）、`tests/electron/apps/logical/`（新）  **体积**：≤ 32 KiB

## 起因

P22 的优先级表第 7 项计划过「逻辑属性（v1 只做 `ltr` 横排）」，但 P22「状态」记的是**未做**，之后没有包接手。现在 Verve 把逻辑属性
**全部丢掉**（不认得的属性名不进计算值，布局只读物理属性）。

Obsidian 的 `app.css` 里有约 340 条逻辑属性声明：
`margin-inline-start` 59、`margin-inline-end` 50、`padding-inline-start` 39、`padding-inline-end` 40、`inset-inline-start` 48、
`inset-inline-end` 48、`border-inline-start` 13、`border-inline-end` 12、`margin-block-start` 7、`margin-block-end` 9、
`border-start-start-radius` 8、`border-start-end-radius` 5、`border-end-start-radius` 6、`border-end-end-radius` 4，以及简写
`margin-inline` 3、`padding-inline` 2、`margin-block` 1、`padding-block` 1、`inset-block` 1、`inset` 1。还有 `float: inline-start`
（`.list-bullet`）与 `text-align: start/end`。侧栏、文件树缩进、弹出层的定位、圆点的 `margin-inline-start: -0.8em` 都受影响。

另外两处同根：
- **UA 样式表写的是物理属性**：`ul, ol { padding-left: 40px }`、`blockquote, figure { margin-left/right: 40px }`、`dd { margin-left: 40px }`。
  Chromium 的 `html.css` 写的是 `padding-inline-start`、`margin-inline`。所以 RTL 列表的缩进在错的一边（P37 的像素测试为此遮掉了
  RTL 区域）。
- **`float` 的值没有校验**：`props.rs` 只认 `right`，其余都当 `left`；`float: left; float: inline-start` 这种「旧值兜底、新值覆盖」
  在 LTR 下碰巧对，RTL 下错。

## 目标与契约（Chromium / Electron 39.8.10 的行为为准）

只做横排（`writing-mode: horizontal-tb`），竖排不做。映射按**元素自己的计算 `direction`**：
- `inline-start` = `ltr` 时左、`rtl` 时右；`inline-end` 反之；`block-start` = 上，`block-end` = 下。
- 逻辑圆角：`border-start-start-radius` = 块首 + 行首（`ltr` 左上，`rtl` 右上），其余三角同理。

属性（长写与简写）：
- `margin-inline(-start|-end)`、`margin-block(-start|-end)`、`padding-…`、`inset-inline(-start|-end)`、`inset-block(-start|-end)`、
  `inset`（若还没有）；
- `border-inline(-start|-end)` 与 `-width`/`-style`/`-color` 各长写，`border-block…` 同；四个逻辑圆角；
- `inline-size`、`block-size` 与 `min-`/`max-`（Obsidian 没用，便宜，一起做）；
- `float: inline-start|inline-end`、`clear: inline-start|inline-end`；`text-align: start|end`（已支持则只验）。

**层叠**：逻辑属性与它映射到的物理属性在同一组里比先后——层叠顺序靠后的那条赢（`margin-left: 1px; margin-inline-start: 2px` 得 2px，
反过来得 1px）。实现上在层叠时就按该元素的方向把逻辑声明换成物理声明，保留它的层叠位置。`direction` 本身也可能在同一元素上设置，
所以先定 `direction` 再映射。

**CSSOM**：`getComputedStyle(el).marginInlineStart` 等逻辑名读得出值（Chromium 给的是映射后的物理值）；`el.style.marginInlineStart =`
与 `setProperty('margin-inline-start', …)` 能写；`el.style.cssText` 序列化保留逻辑名。

**UA 样式表**：照 Chromium 的 `html.css` 改成逻辑属性（`ul, ol, menu, dir { padding-inline-start: 40px; margin-block: 1em }`、
`blockquote, figure { margin-inline: 40px }`、`dd { margin-inline-start: 40px }` 等），并补 `[dir=rtl i] { direction: rtl }`、
`[dir=ltr i]`、`bdi`/`bdo` 等方向规则（先查现在 `dir` 属性怎么生效）。然后去掉 P37 像素测试对 RTL 区域的遮罩。

**无效值**：本包只管 `float`/`clear` 的这两个逻辑值。不认得的值在解析时丢掉（让兜底的旧值生效）是更大的问题，先观察 Verve 对
`float: left; float: bogus` 的行为，写进「状态」，另开包处理。

## 步骤

1. **观察 Electron 39.8.10**：写夹具应用 `tests/electron/apps/logical/`：每个属性 LTR 与 RTL 各一格（`dir="rtl"` 与 `direction: rtl`
   两种写法）；物理与逻辑先后两种顺序；方向继承；简写；`float`/`clear: inline-start`；一段脚本读 `getComputedStyle` 的逻辑与物理名、
   写 `el.style` 后读 `cssText`，写进 JSON。截图脚本参照 `E:\verve-test\p37\capture.js`。**由协调者在 Electron 上运行**。
2. **实现**：verve-dom 的展开与映射、UA 样式表、CSSOM；布局里 `float`/`clear` 的逻辑值。
3. **测试**：verve-dom 的层叠测试（映射、先后、方向、简写、CSSOM）；verve-layout 的几何测试（RTL 列表缩进、`inset-inline-start`
   定位）；`verve-gpui` 的像素对照：按形状与盒子的边比（`--screenshot` 不画文字，见 `forms.rs` 开头）；去掉 P37 的 RTL 遮罩。
4. **Obsidian**：协调者截图对比侧栏、文件树缩进、设置弹窗与列表圆点的位置。

## 验收

- 夹具页与 Electron 的图在容差内一致；JSON 的计算值一致。
- P37 的列表像素测试去掉 RTL 遮罩后仍通过。
- `cargo test -p verve-dom`、`-p verve-layout`、`-p verve-gpui --features jit` 通过；体积 ≤ 32 KiB。
- 主题页的层叠开销不退步（协调者用 P42 的追踪量 Obsidian 启动的样式时间）。

## 不做

竖排（`writing-mode` 的 `vertical-*`）及其映射；`text-orientation`；逻辑的 `scroll-margin`/`scroll-padding`/`overscroll-behavior`
（Obsidian 没用）；不认得的值在解析时丢弃的一般机制（见上，另开包）。

## 状态

（实现者完成后填写）
