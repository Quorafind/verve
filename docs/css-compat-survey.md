# Verve 剩余 CSS 样式兼容预调研与攻坚路线图

> - **文档状态**：基于最新全量 WPT 结果与源码核查完成（可供后续 Agent 直接按梯队拆解施工）
> - **调研日期**：2026-12-25
> - **数据基线**：
> - 本地 17 规范全量 WPT 结果：`E:/verve-test/wpt-results/css-r3-final-17specs`（**80,183 / 89,851 = 89.24%**，全通过文件 **2,231 / 3,804**，剩余失分 **9,668**，0 crash / 0 hang）
> - 本地 `text-spacing-trim` Reftest 结果：`E:/verve-test/wpt-results/css-r3-final-reftest-tst`（**21 / 81**，剩余 60 失败）
> - 性能与热结构体门禁：`BoxProps <= 176 B`、`BoxNode <= 56 B`、`Paint <= 32 B`、`NodeData <= 176 B`、`Ifc <= 144 B`、`TextStyle <= 128 B`、`AlignItems <= 2 B`、`BoxItem <= 64 B`、`PaintItem <= 72 B`、`taffy::Style` 零膨胀；Obsidian `app.css` 级联基线 **10.33 ms**。

---

## 1. 核心结论与里程碑算术

> [!IMPORTANT]
> 扣除 17 规范中的纯实验性草案大户（`css-grid/grid-lanes` Masonry **1,324**、`css-values/random()` **426**、`text-decoration-inset` **89**、`class-prefix-selector` ~**40**、`reading-flow` **32**，合计约 **1,911**），**非实验标准规范实际剩余失分约 7,757，理论可及上限约 97.8%**。
> - 冲破 **92.0%**（82,663）需净增 **+2,480**；
> - 冲破 **94.0%**（84,460）需净增 **+4,277**；
> - 冲破 **95.0%**（85,359）需净增 **+5,176**。

---

## 2. 17 个核心 WPT CSS 规范失分全盘画像

### 2.1 分规范现状总表

| 规范名 | 通过 / 总数 | 通过率 | 剩余失败子测试 | 未全过文件（总 / 全过） | 异常（H-Err / H-TO / NoRep / Skip） |
|---|---:|---:|---:|---:|---|
| `css/css-grid` | 13,198 / 16,049 | 82.2% | **2,851** | 335（778 / 443） | 0 / 0 / 0 / 0 |
| `css/css-values` | 8,663 / 10,488 | 82.6% | **1,825** | 179（297 / 118） | 5 / 5 / 0 / 0 |
| `css/css-flexbox` | 4,107 / 4,941 | 83.1% | **834** | 163（393 / 230） | 0 / 0 / 0 / 0 |
| `css/css-fonts` | 8,050 / 8,636 | 93.2% | **586** | 84（179 / 95） | 1 / 1 / 0 / 0 |
| `css/css-sizing` | 6,200 / 6,759 | 91.7% | **559** | 122（264 / 142） | 3 / 16 / 0 / 0 |
| `css/selectors` | 5,434 / 5,984 | 90.8% | **550** | 128（400 / 272） | 1 / 1 / 3 / 79 |
| `css/css-transforms` | 5,039 / 5,416 | 93.0% | **377** | 42（109 / 67） | 1 / 0 / 0 / 3 |
| `css/css-text` | 5,511 / 5,862 | 94.0% | **351** | 77（386 / 309） | 1 / 0 / 0 / 1 |
| `css/css-animations` | 1,033 / 1,359 | 76.0% | **326** | 68（136 / 68） | 1 / 5 / 0 / 0 |
| `css/css-color` | 12,517 / 12,789 | 97.9% | **272** | 38（74 / 36） | 0 / 0 / 0 / 0 |
| `css/cssom` | 3,665 / 3,930 | 93.3% | **265** | 107（276 / 169） | 5 / 5 / 3 / 0 |
| `css/css-cascade` | 425 / 633 | 67.1% | **208** | 70（107 / 37） | **18** / 0 / 0 / 2 |
| `css/css-variables` | 404 / 594 | 68.0% | **190** | 31（65 / 34） | 0 / 0 / 0 / 0 |
| `css/css-transitions` | 3,185 / 3,366 | 94.6% | **181** | 61（128 / 67） | 1 / 5 / 0 / 2 |
| `css/css-position` | 1,427 / 1,605 | 88.9% | **178** | 36（121 / 85） | 0 / 0 / 0 / 1 |
| `css/css-display` | 385 / 458 | 84.1% | **73** | 18（38 / 20） | 0 / 0 / 0 / 4 |
| `css/css-box` | 940 / 982 | 95.7% | **42** | 14（53 / 39） | 0 / 0 / 0 / 0 |
| **合计** | **80,183 / 89,851** | **89.2%** | **9,668** | **1,573（3,804 / 2,231）** | **37 / 38 / 6 / 92** |

### 2.2 重点失分规范细拆

1. **`css/css-grid`（2,851）**：
   - 实验草案 **`grid-lanes`（Masonry / Grid 3）** 独占 **1,324（46.4%）**（96 文件：layout&sizing 859、`fit-tolerance-interpolation` 240、parsing 152、subgrid-to-grid-lanes 73）。
   - 剔除 `grid-lanes` 后，**Grid 1 仅剩 1,445、Grid 2 Subgrid 仅剩 82**：
     - baseline 残余 **450**（`baseline-alignment-affects-intrinsic-size-001..004` 144、`grid-align-baseline-flex-001..004` 64、垂直/正交/multicol/line-clamp 213）；
     - 隐式轨道与 `grid-template-*` resolved values / 序列化 **370+**（`resolved-values-001` 72、`computed-implicit-track` 48、`named-grid-lines-001` 42、`grid-layout-properties` 20）；
     - 非 baseline 对齐 **171**、`layout-algorithm`（minmax/fr/fit-content）**98**、`auto-repeat` **89**、`subgrid` **82**、垂直书写模式百分比 margin/padding **65**、`minimum-size` **61**、gutters **46**、`grid-template-areas` **41**。
2. **`css/css-values`（1,825）**：
   - `random()` **426**（实验草案）；
   - `calc()/min()/max()/clamp()` 简化/序列化/动画 **248** + `typed_arithmetic`（带单位乘除）**39** + `infinity/NaN` **37**；
   - `calc-mix()` **182**（`serialize` 117 + `computed` 53）；
   - 数学函数 `round/mod/rem/trig/pow/sign/abs` **163**（如 `round-mod-rem-computed` 37：`12ms` vs `0.012s` 及角度换算）；
   - 字体相对单位 **139**（`line-break-ch-unit.html` 独占 97/194）；
   - 视口单位 **133**（`iframe` 内 `100vw` 错按顶层 800px 求值）；
   - `sibling-index()`/`sibling-count()` **116**；`attr()` **96**；`calc-size()` **58**；`if()` 长尾 **53**；`url()` modifiers **52**；`ident()` **32**；`inherit()` **15**。
3. **`css/css-flexbox`（834）**：
   - baseline 残余 **232**；负方向溢出与最小尺寸 **179**（`negative-overflow-002/003/004` 占 136）；替换元素/`aspect-ratio`/内在尺寸 **125**；多行折行与对齐 **104**；abspos 与垂直/RTL **49**；百分比 **36**。
4. **`css/css-text`（351 testharness + 60 reftest 失败）**：
   - testharness：`i18n/{zh,ja}` `line-break: loose` **124**；`parsing/` **86**（含 `text-spacing` shorthand 16）；`white-space` **85**；`hyphenate-limit-chars-interpolation` **20**。
   - **`text-spacing-trim` reftest（21/81）精确拆解**：**55 / 60** 因参考页使用 `font-feature-settings: 'halt' 1, 'vhal' 1` 渲染但 Verve 尚未把该属性接入排版渲染；**5 / 60** 因未按 CSS Text 4 §8.2 在显式启用宽度类 OpenType 特性（`halt`/`hwid`/`palt`/`pwid`/`proportional-width`）时禁用自动修剪。
5. **其余 13 规范核心大户**：
   - `css-fonts` (586)：`at-font-face-font-matching` (98)、`font-weight-computed` (43) + `lighter-bolder` (22)、`format-specifiers-variations` (40)、`font-computed` (38)、`font-face-src-tech/local` (43)；
   - `css-sizing` (559 + 16 H-TO)：`keyword-sizes-on-*` 6 文件 + `intrinsic-contributions` 共 **202**；`parsing/` 82；`aspect-ratio` 57；`stretch` 56；`contain-intrinsic-size` 35；`responsive-iframe` 33（占全部 16 H-TO）；
   - `selectors` (550)：`:has()` invalidation **197**、`parsing/` **94**（`An+B` 24、`:is/:where` 20、`::part` 16）、`focus-visible-017-2` **37**；
   - `css-transforms` (377)：`transform-interpolation-computed-value` **82**（缺 Typed OM `computedStyleMap()`）、`rotate` 角度规范化与插值 **53**、`3d-point-mapping`/`preserve-3d` **71**、`transform-matrix-composition` **30**；
   - `css-animations` (326)：实验属性 `text-decoration-inset-auto` **89**、Web Animations API（`KeyframeEffect-getKeyframes` 27、`new KeyframeEffect` 报 `Illegal constructor`、`getAnimations` 25、`event-dispatch` 18）；
   - `css-cascade` (208 + **18 H-Err**)：`@scope` **75**、`@layer`+`@import` **82**，**18 个 H-Err 全在 `all-prop-revert(-layer)-noop.html`**（`CSSStyleDeclaration` 缺 `Symbol.iterator` 等脚本问题）；
   - `css-variables` (190)：`presentation-attribute` 25、`legal-values` 23、`reference-name-substitution` 20、`css-wide-keywords` 19、单空格 `" "` 被 trim 18；
   - `css-transitions` (181)：`event-dispatch` 24、`transition-delay/duration-001` **23**（`.0s`/`1000ms` 未规范化）；
   - `css-position` (178)：inline 垂直 WM abspos 40、`position-relative-015/016` 26、负 IMCB 24、`sticky` 22、`overlay` 17。

---

## 3. Top 10 高 ROI 特性簇源码级根因定位

| 排名 | 特性簇 | 预计净增 | 复杂度 | 热红线评估 | 精确源码位置与根因 |
|---:|---|---:|:---:|---|---|
| 1 | **Grid 隐式轨道 & resolved value 序列化** | **+220 ~ +260** | 低 | 零膨胀 / 0 回归 | `patches/taffy/src/compute/grid/mod.rs:1181-1220` 在 `explicit == 0` 写空 `Vec` 并用 `all_cols[start..end]` 截断隐式轨道；`crates/verve-dom/src/bind/computed.rs:716-795`（`format_grid_tracks`）对空轨道返 `"none"` 且未接 `neg_implicit` 偏移；透传见 `crates/verve-layout/src/{layout_tree.rs:1390,engine_query.rs:248}` |
| 2 | **Sizing `min/max-width` & `min/max-height` 内在尺寸关键字** | **+170 ~ +205** | 中低 | 零膨胀（位于稀疏 `BoxExtras`） | `crates/verve-layout/src/props.rs:270-285`（`IntrinsicLimits` 缺块轴 `min_height`/`max_height: Option<IntrinsicSize>`）；`props/taffy_style.rs:346-409`（`sizes` 丢弃块轴内在关键字返回 `auto()`）；`sizing.rs:190-270`（`resolve_intrinsic_sizes` 需补块轴回填） |
| 3 | **`font-weight` 计算值 + `<time>`/`<angle>` 规范化** | **+140 ~ +190** | 低 | 零膨胀 / 低风险 | `crates/verve-dom/src/css/values.rs:470-570` & `bind/computed.rs:230-465`（未解 `normal`/`bold`/`lighter`/`bolder` 与 `[1,1000]` clamp）；`css/serialize.rs:977-1024`（`rotate` 未将 `grad`/`rad`/`turn` 转 `deg`）；`css/{values,post,calc}.rs`（`.0s`/`1000ms` 未统一为 `s`，同步修复 `round-mod-rem-computed`） |
| 4 | **`css-text` `line-break: loose` 中日文标点放宽** | **+115 ~ +124** | 低 | 零膨胀 / 非 Loose 零开销 | `crates/verve-layout/src/inline/breaks.rs:50-85` & `chunks.rs:409-420`（`LineBreak::Loose` 仅复用 `is_cj_starter`，缺 CSS Text 3 §5.3 的 `CPM`/`PO`/`PR`/`IN`/`HY` 放宽字符表） |
| 5 | **`css-values` iframe 独立视口 `vw/vh` + `ch` 真实度量** | **+150 ~ +190** | 中 | 零膨胀 / 低风险 | `crates/verve-dom/src/css/cascade.rs:423,583` & `cascade/walk.rs`（`is_iframe_document_root` 未切 `Environment` 视口为 iframe 内容盒尺寸）；`css/calc.rs:427`（`"ex"|"ch"` 硬编码 `0.5 * font_size`）与 `verve-layout/src/value.rs:14-31`（未接入字体 `'0'` 实宽） |
| 6 | **`calc-mix()` 求值折叠 + `if()` 长尾收口** | **+200 ~ +230** | 低~中 | 零膨胀 / 0 回归 | `crates/verve-dom/src/css/{calc.rs:658-728,serialize/math.rs,grammar/productions.rs}` 缺 `calc-mix()`；`css/if_fn.rs:355-366`（`matches_value` 对 `inherit`/`unset` 做字面比较）且 `values.rs` 需把条件内自定义属性纳入环检测与 `@property` 类型比较 |
| 7 | **渲染侧 `font-feature-settings: 'halt'/'vhal'` + 禁用联动** | **+55 ~ +60 Reftest** | 低~中 | 须复用 padding 严守 `TextStyle <= 128 B` | `crates/verve-webview/src/ot_halt.rs` 已有解析；需在 `verve-layout/src/inline/{style.rs:163-196,spacing_trim.rs,finish.rs}` 与 `verve-webview/src/text_measurer.rs` 接通显式 `halt`/`vhal` 渲染并在显式宽度特性存在时禁用自动修剪 |
| 8 | **Flexbox 负方向溢出 `scrollWidth`/`scrollHeight` 与多行对齐** | **+120 ~ +180** | 中 | 零膨胀 | `patches/taffy/src/compute/flexbox.rs` 与 `crates/verve-layout/src/{place.rs:680-725,layout.rs:397}`（未按规范裁剪负 inline-start/block-start 溢出；多行交叉轴分配与 `column wrap` 对齐） |
| 9 | **Grid & Flex 垂直/正交基线与 intrinsic track sizing** | **+180 ~ +240** | 中~高 | 零膨胀 | `patches/taffy/src/compute/grid/track_sizing.rs:502-545`（`AbstractAxis::Inline` 未合成正交项水平基线与 intrinsic 列宽 shim）；`grid/mod.rs:1278` 返回 `Point { x: None, y: grid_first_baseline }` 致嵌套垂直/正交基线 `x` 缺失 |
| 10 | **`css-cascade` 18 H-Err + `@import layer()/supports()` + `css-variables` 空白与宽关键字** | **+120 ~ +170 + 18 H-Err** | 低~中 | 零膨胀 | `crates/verve-dom/src/bind/computed.rs:1032` 补 `CSSStyleDeclaration` `Symbol.iterator`；`css/{sheet,styler}.rs` 补 `@import layer()/supports()`；`css/{values,apply,attr_fn}.rs` 保留单空格 `" "` 并展开 CSS-wide 关键字 |

---

## 4. 真实现代 Web / Electron 应用高频视觉样式缺口矩阵

跳出 17 个 WPT testharness 规范，面向 **Obsidian、Tailwind v4、Shadcn/Radix UI 与现代文档/视频站** 的源码级视觉支持摸底：

| 类别 | 特性 | 当前状态 | 精确源码位置与现实痛点 |
|---|---|---|---|
| **现代颜色** | `color-mix()` | **已基本完整** | `crates/verve-dom/src/css/color_value/{parse,resolve,convert}.rs`，仅极少数嵌套 `currentColor`/相对 `calc()` 序列化边角 |
| | 相对颜色语法 `rgb/oklch(from ...)` | **已基本完整（98.3%）** | 1,128 / 1,147 通过，仅余 19 个 `calc()` 乘子顺序规范化 |
| | `light-dark()` | **部分支持** | `<color>` 已联动 `color-scheme`；**缺** `light-dark(<image>, <image>)` 与部分暗色 `system-color` |
| **视觉合成** | `backdrop-filter` | **部分支持（暗色有视觉瑕疵）** | `crates/verve-webview/src/effects_bake.rs:299` **硬编码 `bg.fill(Color::WHITE)`，Obsidian 暗色毛玻璃边缘会发灰露白**；CPU 软烘焙且不捕获跨层/视频/WebGL 底层，`filter_margin` 封顶 128px |
| | `mix-blend-mode` / `background-blend-mode` | **部分支持** | 全 16 种模式已接通（`background.rs:130`, `plan.rs:596`, `effects_bake.rs:357`）；**`bake_blend` 同上硬编码白底**，复杂 `isolation: isolate` 嵌套隔离不全 |
| | `clip-path` / `mask-image` | **部分支持** | 支持 `inset/polygon/circle/ellipse/path` 及多图层 `mask-image`/`mask-composite`/`luminance`；**缺** `xywh()`/`rect()`/reference-box 及同文档 SVG `url(#id)` 裁剪/遮罩 |
| | `filter` 滤镜链 | **部分支持** | 10 个标准 CSS 滤镜串联完备（`screenshot/filters.rs:42`）；**缺** `url(#svgFilter)` 文档内引用 |
| **过渡与选择器** | `@starting-style` / `allow-discrete` | **已基本完整** | `sheet.rs:540`/`cascade.rs:757`/`animate.rs:1113`，WPT 仅余极少量边角 |
| | `@scope` | **部分支持** | `cascade.rs:850` 已有 proximity；WPT 75 失败，缺 `<scope-end>` 内 `&`/隐式 `:scope` 与 Shadow DOM 边界 |
| | `@container style()` | **部分支持** | `media.rs:384` 仅做字符串精确比对，**未复用 `if_fn.rs` 的数值/长度/颜色类型比较与范围语法** |
| | `:has()` | **部分支持** | 静态匹配完备；复杂 `:is()/:not()`/`:host:has(...)` 增量失效 197 失败，缺 `:has-slotted()` |
| **布局/表单/滚动** | `position: sticky` | **部分支持** | `place.rs:730-925` 对 `top+bottom` 过约束未按规范保 start；**`thead`/`tr` 透明无盒导致粘性表头失效**；多层嵌套与 inline sticky 不全 |
| | `table` 布局 | **部分支持** | `table.rs` 用 Taffy Grid 模拟；`table-layout: auto` 复杂 `colspan`/百分比混排与 `thead`/`tr` 盒定位存在边界 |
| | `field-sizing: content` | **尚未支持** | 0 实现（现代自动增高 textarea / 自适应 input 高频需求） |
| | 滚动条样式 | **部分支持（仅隐藏）** | `props.rs:1300` 仅识别 `scrollbar-width != none`，`plan.rs:1128` 硬编码 `THUMB`/`THUMB_COLOR`，**完全忽略 `scrollbar-color`、`thin` 与 `::-webkit-scrollbar*` 绘制** |
| | 表单原生控件 | **部分支持** | 已有 `appearance: none`/`accent-color`/`caret-color`；**硬编码浅色常量未响应 `color-scheme: dark`**，未读 `::selection`，缺内部滑块伪元素 |
| | `<svg>` 样式联动 | **部分支持** | 内联 `<svg>` 继承 `currentColor` 良好（`svg.rs:28-76`）；**data-URI 背景/遮罩 SVG 不继承宿主 `currentColor`**，DOM `<svg><defs>` 不可被 CSS `url(#id)` 跨引用 |

---

## 5. 分梯队攻坚路线图（第四轮 & 第五轮推荐任务包）

```mermaid
flowchart LR
    Base["当前基线: 89.2% (80,183/89,851) · Reftest 21/81"]
    T1["Tier 1 第四轮（低风险高ROI包 T1-1..T1-9）: +1,330~+1,650 · 18 H-Err清零 · Reftest 95%+"]
    T2["Tier 2 第五轮（核心布局/动画+现代应用视觉专项）: 再 +1,800~+2,500 · 冲刺 94~95%"]
    T3["Tier 3 延后长尾（Masonry/random/Typed OM等 ~1,911 实验项）"]

    Base --> T1 --> T2 -.按需.-> T3
```

### Tier 1（第四轮首选 · 低风险高 ROI，稳步推向 91.5%–92.5%，Reftest 冲破 94%+）
1. **T1-1**：Grid 隐式轨道 & resolved value 序列化（**+220 ~ +260**）
2. **T1-2**：Sizing `min/max-width` & `min/max-height` 内在尺寸关键字（**+170 ~ +205**）
3. **T1-3**：`font-weight` 计算值 + `<time>`/`<angle>` 规范化（**+140 ~ +190**）
4. **T1-4**：`css-text` `line-break: loose` 中日文标点放宽 + `text-spacing` shorthand（**+130 ~ +145**）
5. **T1-5**：`calc-mix()` 折叠 + `if()` 长尾收口（**+200 ~ +230**）
6. **T1-6**：`css-values` iframe 独立视口 `vw/vh` + `ch` 真实字体度量（**+150 ~ +190**）
7. **T1-7**：渲染侧 `font-feature-settings: 'halt'/'vhal'` + `proportional-width` 禁用联动（**+55 ~ +60 Reftest**，严守 `TextStyle <= 128 B`）
8. **T1-8**：Cascade/Variables/Selectors 快赢包：`CSSStyleDeclaration` `Symbol.iterator`（清 18 H-Err）、`@import layer()/supports()`、`var()`/`attr()` 单空格与宽关键字、`:nth-child` `An+B` 严格解析（**+180 ~ +260** + 18 H-Err 恢复）
9. **T1-9**：Flexbox 负方向溢出 `scrollWidth`/`scrollHeight` + `sticky` 过约束 + **深色主题 `backdrop-filter`/`mix-blend-mode` 白底修复**（**+140 ~ +170** + Obsidian 深色模式视觉显著提升）

> [!TIP]
> 若第四轮计划一次性硬冲 **92.0%+**（净增 >= +2,480），可在 T1-1..T1-9 基础上从 Tier 2 前置引入“Grid/Flex 垂直与正交基线 + `baseline-alignment-affects-intrinsic-size`”。

### Tier 2（第五轮核心攻坚 · 再净增 +1,800 ~ +2,500，冲刺 94.0%–95.0%+）
- **布局深度包（+400 ~ +550）**：Grid/Flex 垂直与正交基线、`baseline-alignment-affects-intrinsic-size`、`auto-repeat`/`subgrid` 残余、垂直书写模式百分比、多行 Flex 对齐。
- **CSS Values 深化包（+350 ~ +480）**：`sibling-index()`/`sibling-count()`、`calc()` typed arithmetic & 插值、数学函数序列化、`calc-size(flex-basis)`。
- **字体与选择器包（+480 ~ +660）**：`@font-face` 变体权重匹配/`format()`/`tech()`/`font` shorthand 计算值；`:has()` 复杂增量失效、`@scope` 嵌套/Shadow、`:focus-visible` UA 规则、`@container style()` 复用 `if_fn.rs` 比较引擎。
- **动画与定位包（+260 ~ +360）**：`KeyframeEffect` 构造器/`getKeyframes()`/`getAnimations()`/事件、变换矩阵合成与 3D 命中、负 IMCB 与垂直内联 abspos。
- **现代 Web / Electron 视觉专项包**：`scrollbar-color`/`scrollbar-width: thin`/`::-webkit-scrollbar` 绘制、表单控件 `color-scheme: dark` 与 `field-sizing: content`、`table` 粘性 `thead`、同文档 SVG `url(#id)` 裁剪/遮罩/滤镜引用、`light-dark(<image>)`。

### Tier 3（延后 / 按需长尾）
- `css-grid/grid-lanes`（Masonry，1,324）、`css-values/random()`（426）与 `ident()`/`inherit()`（47）、完整 CSS Typed OM `computedStyleMap()`（~100）、`text-decoration-inset`（89）、`class-prefix-selector`（~40）、`reading-flow`（32）、`responsive-iframe`（33 + 16 H-TO）、Display-P3 广色域映射（36）、`margin-trim` 边角（40）、MathML `display: math`（16）。
