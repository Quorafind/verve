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

- **已做**：`css/logical.rs`（新）把 `margin`/`padding`/`inset`/`border` 的 `-inline`/`-block` 长写与简写（含 `border-*-width/style/color` 两值）、四个逻辑圆角、`inline-size`/`block-size` 与 `min-`/`max-` 按元素自己的 `direction` 换成物理声明；`cascade.rs` 的 `apply` 先定 `direction`（同一元素上最后一条 `direction` 声明，否则继承），再在原层叠位置换掉，所以先后、`!important`、方向都按 Chromium（Electron 的 `s1`–`s8` 逐条对过）。`getComputedStyle` 的逻辑名从物理值读回（`margin-inline` 为 `11px 12px`，`border-inline-start` 为 `3px solid rgb(…)`）。UA 表改成 `padding-inline-start`/`margin-inline`/`margin-block`，并加 `[dir=ltr i]`/`[dir=rtl i] { direction }`。`float`/`clear` 的 `inline-start`/`inline-end` 在样式里保持原样（与 Chromium 的计算值一致），由 `verve-layout/src/props.rs` 按元素的 `direction` 解读。P37 的 RTL 遮罩已去掉。
- **`el.style`**：本来就按原名存取，`style.marginInlineStart`、`setProperty('margin-inline-start')`、`cssText` 保留逻辑名都已成立；没做的是 Chromium 的 `cssText` 把两个长写合成简写（`margin-inline: 4px`）、拒绝非法值（`bogus` 不进）、`style.marginInline = '1px 2px'` 展开长写——物理属性同样没有，属 CSSOM 的一般问题。
- **`float: left; float: bogus`**：不认得的值不在解析时丢，后一条覆盖前一条；`verve-layout` 把所有不是 `none` 的值当向左浮动。所以 `float: right; float: bogus` 在 Verve 向左（Chromium 向右）。`verve-layout/tests/logical.rs` 把这个现状钉住，等「解析时丢弃」那一包再改成夹具的矩形。
- **没做**：`dir=auto` 与 `<bdi>` 按文本首个强字符定方向（保持继承来的方向）；`unicode-bidi`、`bdo` 的覆盖；`direction: var(…)` 在映射时尚未解析，按继承的方向映射；块与绝对定位在 RTL 下「过约束」的处理（`left` 与 `right` 与宽度同设时 Chromium 丢掉起始侧；定宽且外边距都定的块在 RTL 靠右），属 verve-layout 的方向支持（夹具 `u13-R`、`u19-R`）；行内块在 RTL 的排列（行 10）与文字行（17、23）未比对；逻辑属性的过渡/动画。
- **第二轮（中央第一次运行的三处失败）**：①`getComputedStyle` 根本不把相对长度算成像素（物理的 `margin-top: 1em` 也读出 `1em`，`tests/load.rs` 曾把它钉成了 `"1em"`），并非逻辑映射漏了一步；现在 `bind/computed.rs` 在读之前用 `css::computed_lengths` 把整张样式里由词与长度组成的值里的 `em/ex/ch/rem/pt/pc/in/cm/mm` 换成像素（`rem` 按根元素的字号，只在用到时才取；函数、字符串、自定义属性不动），逻辑名从换过的物理值读回，`css_logical.rs` 用作者与 UA 的值、LTR 与 RTL 钉住（外边距、内边距、inset、边框宽、圆角、尺寸）。层叠里存的仍是写下的值，布局自己按字号算，不受影响。②`verve-layout/tests/logical.rs` 的四处不符是测试自己的：夹具在同一格里重复用了 id（u21 的两个 `a`、u22 的两个 `li`），改名脚本让后者覆盖了表里的前者；现在同格里第二个同名的 id 加后缀 `2`，UA 表本身没错。③`verve-gpui/tests/logical.rs` 行 9：映射无误，是软件画笔 `screenshot.rs` 的 `rounded` 把每个圆角夹在短边的一半（15），而 `border-start-start-radius: 24px` 在 50×30 的盒子里按 CSS 就是 24（布局的 `Paint::radii` 本来就按规范缩放），改成按「角重叠」缩放；行 7 的虚线边在软件画笔里画成实线、拐角不画斜接，改按墨迹框（四边 ±1 px）与左、右、下三边中点的颜色比，不再比像素份额。这两处我没能运行，由中央确认。
- **第三轮（评审与 Electron 的回答，`E:\verve-test\review-obs\answers.json` 的 `p39`）**：
  - **M1**：`margin/padding/inset-inline|block` 与 `border-inline|block-width|style|color` 只收一个或两个值，三个及以上整条声明作废（`padding-left: 5px; padding-inline: 1px 2px 3px` 仍是 `5px / 0px`）；值里有 `var()` 时先把整段放进两边并打上待定标记，`var()` 读出后再按两值映射，不是一或二个值就当「计算值时无效」，所设的边 unset（Obsidian `app.css:11478` 的四值 `padding-inline` 得 `0 / 0`）。空白按 CSS 的（含制表符）切。
  - **S5**：`margin`、`padding`、`inset`、`border`、`border-top/right/bottom/left`、`border-width/style/color`、`border-radius`、`outline` 的值带 `var()` 时，各长写打上待定标记，`resolve_variables` 在替换后重新展开（与 `transition` 同一条路；其后声明的长写会摘掉标记，赢过它）；逻辑的 `border-inline-start: var(--b)` 经映射走同一条路，两值的逻辑简写（`margin-inline: var(--m)`）则记下声明，替换后再映射。已知缺口：同一元素上两条都带 `var()` 的简写、又落在同一长写上时（`margin-inline: var(--m); margin: var(--n)`），后者不一定赢。
  - **S1**：`float`/`clear` 的 `inline-start|end` 按包含块（扁平树的父元素）的 `direction`，不按自己的（Electron：`ltr` 的 `float:inline-start` 在 `rtl` 容器里靠右 x=320；`clear:inline-start` 清掉右浮动 y=220）。只有父元素的方向变时：父元素重新算样式、方向变了即布局影响，所在块重读内容；有浮动时增量布局本来就整体重排（`incremental.rs` 的 `tree.floats`），所以子元素的属性会重读（这是读代码所得，没有运行验证）。运行时翻转的测试在 verve-dom 一侧（`a_direction_changed_while_the_page_runs_maps_again`，含与从零层叠的对照），布局一侧没有「只改父方向」的增量测试。
  - **S4**：`line-height`、`letter-spacing`、`word-spacing`、`text-indent` 写成 `em/ex/ch/rem/pt…` 的，在声明它的元素上就算成像素（紧挨 `compute_math`，`absolutize_inherited_lengths`），`line-height` 的百分数同；纯数字 `line-height` 仍以数字继承。布局读的是同一个样式值，所以与 Electron 一致（`2em` 在 10px 上，子元素 20px 仍读 20px）。
  - **Q6**：`getComputedStyle` 读纯数字 `line-height` 得像素（`1.5` 在 12px 为 `18px`，在 20px 的子元素上为 `30px`，每个元素按自己的字号），`normal` 不动。
  - **S2**：`font` 简写里的字号换成元素算好的 `font-size`（`font: 2em Arial` 在 16px 下是 `32px Arial`，后代同）。
  - **S3**：`computed_lengths` 逐项转换逗号列表（`1em 2em, 3em 4em`）。
  - **Q3**：`el.style` 对已有属性再设值，把它移到末尾（CSSOM 的 set a CSS declaration）：`marginInlineStart='2px'; marginLeft='1px'; marginInlineStart='3px'` 得 `margin-left: 1px; margin-inline-start: 3px;`、`margin-left` 为 `3px`。值不变则不动。
  - **Q9 与大小写**：`direction: revert` 取 UA 层写的值（`dir=rtl` 的 `[dir=rtl i]`），UA 没写就是继承来的；`direction: RTL` 存成小写，`marker`、`getComputedStyle` 的逻辑名都按不分大小写读。
  - **S6**：行内布局的文字方向只读层叠出来的 `direction`（UA 表已把 `dir` 属性变成它），没有 `direction` 才回头找 `dir` 属性；作者的 `direction: ltr` 现在压过祖先的 `dir=rtl`。没有为此单写测试。
  - **S7**：新增 verve-dom 测试：运行时翻转方向（先后改祖先的 `dir`、元素的 `style.direction`、再都去掉，每步与从零层叠对照）、`inherit`/`initial`/`unset` 作用在逻辑名上、行内 `!important` 与 `direction !important` 的先后、`computed_lengths` 不该动的与该动的、`var()` 在逻辑与物理简写里；verve-layout 测试：`u10-L`（无字体）与 `u19-R` 的两个浮动、两个清除的 y 与高，以及 `float`/`clear` 按包含块。`lists.rs` 里 RTL 圆点的墨迹格没有加。
  - **没做，并列出**：Q8 `ex`/`ch`：Verve 取半个 em（Electron 在 Arial 12px 下 `10ex` 为 62.2188px、`10ch` 为 66.7344px，Verve 给 60px / 60px），要字体度量才能一致；`vw/vh/q` 在 `computed_lengths` 里不转换；GPU 路径（`shaders.hlsl` 的 `pick_corner_radius`）仍按象限取圆角半径，真窗口里第 9 行的 24px 圆角与软件画笔不同；`ring()` 的内圆角仍是圆形；评审 NIT 里的 `getComputedStyle().length`/枚举、`inset` 简写与已用的 `right`/`bottom`、`border-*-color` 的 `currentcolor` 初值、`CSS.supports`、`unicode-bidi` 的计算值；逻辑模块里 `bool` 组合改枚举。`f003da76f`（clippy 的一行）已并入它所修的 UA 表提交。
