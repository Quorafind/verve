# CSS 兼容进度

更新时间：2026-12-26

## 当前基线

- `verve-browser` 已发布 `v0.1.4`，发布标签为 `browser-v0.1.4`。
- 上一批 CSS 兼容改动已合入 `main`，覆盖 `verve-dom`、`verve-layout` 和 patched Taffy。
- 公开记录的 WPT CSS 覆盖率基线为 17 个核心 CSS 规范 **72,145/89,849（80.3%）**。

## 第一轮：Box Alignment 安全对齐

`crates/verve-layout/src/props/taffy_style.rs` 之前只读取对齐值的最后一个单词，因此 `safe center` 会退化成 `center`，丢失 CSS Box Alignment 的溢出回退语义。

本轮已完成：

- 保留 `safe` / `unsafe` 到 Taffy 的 `AlignmentSafety`，覆盖 `align-items`、`align-self`、`justify-items`、`justify-self`、`align-content` 和 `justify-content`。
- 保留 `legacy` 对齐语法的兼容行为。
- 拒绝不适用于安全修饰符的 `safe baseline`、`safe stretch` 和安全分布值，让声明回到 CSS 的无效值处理路径。
- 新增 `safe_alignment_falls_back_to_start_when_items_overflow` 回归测试，覆盖交叉轴与主轴的 `safe center` / `unsafe center` 差异。

## 验证结果

- `cargo fmt --all -- --check`：通过。
- `git diff --check`：通过。
- `cargo test -p verve-layout --test css_features`：**19 passed，0 failed**。
- `cargo test -p verve-dom --test css`：**210 passed，0 failed，5 ignored**。
- CSS grammar 定向测试：通过。

## 性能复测

测试使用 Windows x64、本地 release 构建、同一工作区和既有 CSS 基准，结果用于回归观察，不与不同机器的历史数字直接比较。

### 前端 C 与 DOM 热路径

命令：

```text
cargo test --locked --release -p verve-dom --test css perf_cd_bench -- --ignored --nocapture --test-threads=1
```

结果：

- `bench_c1_revert_2000_rows`：**1.12 ms**。
- `bench_c1_sibling_cards`：**1.87 ms**。
- `bench_c2_dom_bindings_hot_paths`：`el.style` **4.98 ms**、`classList` **4.75 ms**、`getElementById` **4.66 ms**、`querySelector` **1.82 ms**。

### Obsidian CSS 级联

输入：`E:/verve-test/obsidian/obsidian-src/app.css`（540,731 bytes，2,030 个元素）。

命令：

```text
VERVE_BENCH_CSS=E:/verve-test/obsidian/obsidian-src/app.css cargo test --locked --release -p verve-dom --test css cascade_on_an_obsidian_shaped_page -- --ignored --nocapture
```

结果：

- 构建 Styler：**1.53 ms**。
- 全量级联三轮：**10.42 / 9.85 / 9.83 ms**，最佳 **9.83 ms**。
- 首次文档 restyle：**15.31 ms**。
- 单元素 class 变更：**0.24 / 0.15 / 0.15 ms**。
- body class 切换：**14.75 / 14.81 / 14.60 ms**。
- 增加 50 个 `.cm-line`：**1.13 / 1.14 / 1.21 ms**。

本轮只改布局侧对齐映射，DOM/CSS 级联基准保持在同一量级；当前没有观察到性能回归。

## 第二轮：CSS Values 5 `if()`

`if(<test>: <value>; …; else: <value>)` 之前只被语法层当作待替换函数，计算值阶段不会求值。

本轮已完成：

- `crates/verve-dom/src/css/if_fn.rs`：`if()` 的条件求值与分支选择。测试可为 `style()`、`media()`、`supports()`，支持 `and` / `or` / `not` 与嵌套括号；无法判断的测试视为不成立，而不是让整个声明失效。
- `style()` 条件支持自定义属性的存在、相等与范围比较；比较按类型匹配数字、长度/百分比、角度、时间、分辨率与颜色，`calc()` 数值表达式参与比较，`0 = 0px` 成立。
- `media()` 接受裸特性与范围（`media(min-width: 1px)`、`media(height <= 600px)`），`supports()` 接受裸声明（`supports(display: table-cell)`）。
- `values.rs`：`var()` 与 `if()` 在同一替换通道中处理；含 `if()` 的自定义属性在其它自定义属性之后分阶段求值，只读被选中的分支，未选分支里的循环不算循环。
- 新增 `inline_if_tests_choose_a_branch_and_cycles_invalidate` 回归测试，覆盖分支选择、`media()`/`supports()`、嵌套 `if()`、自引用循环与无分支失效。

### WPT 结果

- 17 个核心规范：**78,110/89,851（86.9%）→ 78,311/89,849（87.2%）**，全通过文件 **2,091 → 2,095**，净 **+201** 个子测试。
- `css/css-values/if-conditionals.html`：**0/203 → 172/203**。
- `css/css-values/if-cycle.html`：**7/46 → 28/46**（文件净 +21；另有 5 个此前“原样保留即通过”的循环用例改为真实求值后失败，属预期取舍）。
- `css/css-values/attr-security-if.html`：**12/20 → 15/20**。
- 其余 16 个规范前后完全一致，没有负向变化。

## 本轮性能复测

空载、Windows x64、release：

- `bench_c1_revert_2000_rows`：**1.10 ms**；`bench_c1_sibling_cards`：**1.81 ms**。
- `bench_c2_dom_bindings_hot_paths`：`el.style` **4.93 ms**、`classList` **4.75 ms**、`getElementById` **4.78 ms**、`querySelector` **1.82 ms**。
- Obsidian `app.css`：构建 Styler **2.28 ms**，全量级联 **10.56 / 10.20 / 10.09 ms**，首次 restyle **15.23 ms**，单元素 class 变更 **0.15–0.23 ms**，body class 切换 **15.08–15.26 ms**，增加 50 行 **1.10–1.14 ms**。

`if()` 只在值中含 `if(` 时进入新路径，现有页面与基准没有出现实质回归。

## 第三轮：Grid 基线对齐、Grid 垂直书写模式与 `text-spacing-trim`

本轮集中落地原“下一步候选”中收益最高的 3 项布局与排版特性（预计覆盖约 413 + 280 + 968 个 WPT 子测试），同时严格保持 `taffy::Style`、`Ifc`（`<= 144 B`）、`TextStyle`（`<= 128 B`）等热结构体体积零膨胀及 ASCII 路径零开销。

### 1. CSS Grid 基线对齐（与 Flexbox `last baseline` 对齐补齐）

- **`patches/taffy`**：
  - 在 `AlignItemsKeyword` / `AlignItems` 新增 `LastBaseline`，支持 `first baseline` / `last baseline` 解析并保持 `AlignItems <= 2 B`；
  - `LayoutOutput` 新增 `last_baselines: Point<Option<f32>>`，`compute/leaf.rs` 新增 `LeafOutput` 与 `compute_leaf_layout_with_baselines` 将叶节点 content-box 首/末基线透传至网格与弹性容器，`compute/block.rs` 与 `compute/flexbox.rs` 同步导出真实首/末基线；
  - 重构 `compute/grid/{track_sizing.rs, alignment.rs, mod.rs, types/grid_item.rs}`：按 `(BaselineMode::{First, Last}, start/end track)` 建立基线共享组，排除该轴含 `auto` margin 的子项，非 baseline 兄弟不再污染 `max_ascent` / `max_descent`；移除此前把 `baseline_shim` 误写入 `Layout.margin` 导致污染 CSSOM `marginTop` 的问题；在 Step 8 最终网格区域确定后二次精化 shim；按 CSS Grid 1 §10.8 导出网格容器自身的首/末基线；
  - `compute/flexbox.rs` 补齐水平弹性容器的 `LastBaseline` 基线共享组测量、行高扩充、跨轴对齐与末基线导出。
- **`crates/verve-layout`**：
  - `props/taffy_style.rs` 完整解析 `first baseline` / `last baseline`（双词任意顺序）并拒绝 `safe`/`unsafe` 修饰符与 `baseline` 组合；
  - `inline/ifc.rs`、`layout_tree.rs`、`atoms.rs` 仅在 `RunMode::PerformLayout` 下导出 IFC 首/末基线（保留 `ComputeSize` 与 `simple_single_text` 快通道），并在 `BoxTree::baseline_of` 对 `Grid`/`InlineGrid`/`Flex`/`InlineFlex` 改为读取 Taffy 导出的真实首基线。

### 2. CSS Grid 垂直书写模式

- **`patches/taffy`**：
  - `style/mod.rs` 新增 1 字节 `WritingMode::{HorizontalTb, VerticalRl, VerticalLr, SidewaysLr}` 与 `CoreStyle::writing_mode`（复用结构体 padding，`Style` 体积不变）；
  - `compute/grid/{implicit_grid.rs, placement.rs, track_sizing.rs, alignment.rs, mod.rs, types/grid_item.rs}` 全链路升级为双物理轴方向 `axis_dirs: InBothAbsAxis<Direction>`：支持 `vertical-rl` / `vertical-lr` / `sideways-lr` 与 `direction: ltr/rtl` 的行列双向镜像与反向轴多轨稀疏游标、先 CSS inline（物理 Y）后 CSS block（物理 X）的轨道 sizing 与级联重跑、CSS block 轴 `min-content` 按 `auto` 求值（CSS Grid 1 §11.1）、跨书写模式 `self-start`/`self-end`、垂直容器百分比 padding/border/margin 基数（取内联高度）、abspos 行/列线双向镜像，以及写回 CSSOM `set_grid_track_sizes` 时的逻辑轴转置与顺序还原。
- **`crates/verve-layout`**：
  - 引入 `GridContext::{None, Horizontal, Vertical}` 隔离 `LayoutCache`（`props.rs`、`cache.rs`、`tree.rs`、`flow.rs`、`incremental*.rs`）；
  - `props/taffy_style.rs` 与 `grid.rs` 在垂直网格容器与子项上完成轨道/线名/`grid-template-areas`/gap/`grid-auto-flow`/对齐轴转置（含垂直 `justify-*` 中 `left`/`right` 归并为 `start`，`subgrid` 按物理轴映射兼容正交子网格）；
  - `props.rs` 新增 `WRITING_VERTICAL_RL` 标志位并将 `intrinsic_height` 升级为 1 字节 `Option<IntrinsicSize>`（零体积增长），`atoms.rs::layout_alone_size` 与 `sizing.rs::measure_intrinsic_height_vertical` 支持垂直书写模式的内联高度 `min-content`/`max-content`/`fit-content`，`atoms.rs::settle_inline_range` 对垂直 IFC 使用 `content_height`，`sizing.rs::grid_item_track_extent` 对齐垂直网格轨道轴。

### 3. CSS Text 4 `text-spacing-trim`

- **OpenType `halt` / `vhal` 解析与双通道缓存（`crates/verve-layout` + `crates/verve-webview`）**：
  - `verve-layout/src/measure.rs` 与 `shaping.rs` 新增 `GlyphHalt` 与 `TextMeasurer::glyph_halt` 默认方法；
  - 新建 `crates/verve-webview/src/ot_halt.rs`：零依赖解析 `head`/`hhea`/`hmtx`/`vhea`/`vmtx`、`GPOS` SinglePos（LookupType 1 Format 1/2 及 Noto Sans CJK 等大字体使用的 LookupType 9 Extension Positioning）与 `GSUB` SingleSubst 回退（LookupType 1 及 LookupType 7 Extension Substitution）；
  - `crates/verve-webview/src/glyph_raster.rs` 复用 DirectWrite `IDWriteFontFace::TryGetFontTable`（含动态 CJK fallback 字体解析与 RAII 表释放），接入 `text_measurer.rs` 按 `FontId` 缓存 Web Fonts 与系统字体 `halt`/`vhal` 表。
- **行内排版修剪引擎与竖排 Range 几何（`crates/verve-layout/src/inline/`）**：
  - `style.rs` 新增 1 字节 `TextSpacingTrim::{Normal, SpaceAll, SpaceFirst, TrimStart, TrimBoth, TrimAll}`；
  - 新建 `spacing_trim.rs` 并接入 `ifc.rs`、`lines.rs`、`finish.rs`：纯 ASCII 或无 CJK 标点段落通过 `Ifc::has_cjk_punct` 零开销短路；按 `>= 0.85em` 全宽门禁过滤比例弯引号与非全宽字形；完整实现 CSS Text 4 §8.2 的段内相邻对（`Open | Close | Colon | MiddleDot/U+3000 + Open` 修剪后一个 `Open`，`Close + Close | Colon | MiddleDot/U+3000` 修剪前一个 `Close`）、跨零宽 `<span>` 穿透与非零边盒阻断、行首规则（段首/`<br>` 强制换行 vs 软换行续行）、行尾规则（`trim-both`/`trim-all` 无条件修剪与 `normal`/`space-first`/`trim-start` 防换行挤入半宽）、`min_content`/`max_content` 同步缩减，以及 `finish.rs` 的字形替换、墨迹偏移与显式逻辑 `FragmentExtras::stops`；
  - `inline/query.rs`（`Placement::shifted`）与 `engine_helpers.rs` / `edit.rs` 补齐垂直书写模式（`vertical-lr` / `vertical-rl`）下的坐标转置，使 `Range::getBoundingClientRect()` 在竖排下返回真实物理步进。

### WPT 实测结果（Release `verve-wpt`，`--web-fonts --install-fonts`）

对比第二轮基线 `css-if-final`：

- **17 个核心 CSS 规范总计**：**78,311/89,849（87.2%）→ 80,183/89,851（89.2%）**，全通过文件 **2,095 → 2,231（+136）**，得分 **69.0% → 72.2%**，0 crash/hang（其中本次涉及的 `css-grid`、`css-text`、`css-flexbox` 三项净 **+1,876**）。
- **`css/css-grid`**：**12,306/16,049（76.7%，all 328）→ 13,198/16,049（82.2%，all 443）**，净 **+892**（all-pass **+115**）；
  - 含 `baseline` 文件：**120/856 → 330/856（+210）**；
  - 含 `vertical` / `writing-mode` / `orthogonal` / `sideways`（不含 baseline）：**1,762/2,299 → 2,215/2,299（+453）**，`grid-container-sizing-constraints-001.html` 达 **15/15** 全通过；
  - 其余受益文件（如 `grid-self-alignment.html`、`grid-minimum-size-grid-items-*` 等）：**+229**。
- **`css/css-text`**：**4,543/5,862（77.5%，all 299）→ 5,511/5,862（94.0%，all 309）**，净 **+968**（all-pass **+10**）；
  - `css/css-text/text-spacing-trim/` testharness 全部 10 个横/竖排组合变体：**72/1,040 → 1,040/1,040（100.0%，+968）**；
  - `css/css-text/text-spacing-trim/` reftest（81 个变体）：**21/81（25.9%）** 通过，0 crash/timeout（其余失败主因参考页依赖 `font-feature-settings: 'halt' 1, 'vhal' 1` 渲染）。
- **`css/css-flexbox`**：**4,091/4,941（82.8%，all 218）→ 4,107/4,941（83.1%，all 230）**，净 **+16**（all-pass **+12**）。
- **`css/css-cascade/layer-font-face-override.html` 竞态已根治**：复测时出现的 `-4`（`expected "80px" but got "38.516px"`）与 `40311f0e7`/`44b16c9c3` 无关，系既有 `@font-face` 未按 `@layer` 层叠排序且异步字体加载后到者盲目覆盖所致（早在 `css-2b63a6b5d` 即有同款复现）；已在 `verve-dom` 中补齐 `FontFaceRule` 的 `@layer` 排序与高优先级已加载字体重放，彻底消除该竞态。

### 本轮验证与性能复测

- `rustfmt --edition 2024`（本次修改/新增文件）与 `git diff --check -- patches/taffy crates/verve-layout crates/verve-webview docs/css-compat-progress.md`：通过；全部修改/新增的 workspace 文件均 `<= 1,500` 行。
- `pwsh -File scripts/test.ps1 layout`：全部通过（`--lib` **131**、`flow` **163**、`incremental` **59**、`css_feature_matrix` **9**、`behavior` **66**，**0 failed**；含全部内存体积断言）。
- `cargo test --locked -p verve-layout --test css_features --test memory_budget`：**22 + 1 passed，0 failed**。
- `pwsh -File scripts/test.ps1 webview`：**162 passed，0 failed，6 ignored**（含 `ot_halt` 合成 SFNT 单测）。
- `pwsh -File scripts/test.ps1 dom css`：**211 passed，0 failed，5 ignored**。
- `cargo clippy --locked --no-deps -p verve-webview --all-targets -- -A clippy::too_many_lines -D warnings`：**0 warnings**；`verve-layout` 本次新增/修改代码 **0 warnings**（仅余仓库既有代码 10 处 lint）。
- Release 性能复测（Windows x64，空载）：
  - `perf_cd_bench`：`bench_c1_revert_2000_rows` **1.15 ms**、`bench_c1_sibling_cards` **1.95 ms**、`el.style` **5.06 ms**、`classList` **4.81 ms**、`getElementById` **5.01 ms**、`querySelector` **1.95 ms**。
  - Obsidian `app.css`（540,731 B，2,030 元素）：构建 Styler **2.63 ms**，全量级联 **10.81 / 10.33 / 10.56 ms**（最佳 **10.33 ms**），首次 restyle **16.37 ms**，单元素 class 变更 **0.16–0.28 ms**，body class 切换 **15.53–15.79 ms**，增加 50 行 **1.14–1.19 ms**（与前两轮基线处于同一量级，无实质回归）。

## 第四轮：路线图 Tier 1（T1-1 … T1-9）

按 [`css-compat-survey.md`](css-compat-survey.md) 的 Tier 1 施工，对标 Chromium 142。以下数字均为同一台机器上「未改动的 `main` 对本轮」的同环境对比。

### 1. 完成内容

- **T1-1 Grid 隐式轨道与 resolved value**：Taffy 的网格信息带上起始侧/末尾侧隐式轨道数，`getComputedStyle().gridTemplate{Rows,Columns}` 按 CSS Grid 1 §7.2.1 列出全部已用轨道，行名按显式网格的偏移对齐。
- **T1-2 `min/max-width`、`min/max-height` 内在尺寸关键字**：`IntrinsicLimits` 补齐块轴与 `fit-content()` 参数；测量时去掉盒子自身在该轴的尺寸，并以盒子实际宽度测内容高度。子项的百分比高度仍按盒子自己的 `height` 求值，不会因为限制值尚未求出而塌成 0。
- **T1-3 `font-weight` 计算值、`<time>` / `<angle>` 规范化**：`bold`/`lighter`/`bolder` 求为数值，时间统一为 `s`、角度统一为 `deg`。
- **T1-4 `line-break: loose` 与 `text-spacing` 简写**。
- **T1-5 `calc-mix()`**：解析、类型检查、折叠与序列化；`if(media(…))` 在窗口尺寸或配色变化时重新求值。
- **T1-6 iframe 视口单位与字体单位**：iframe 内的 `vw`/`vh`/`vi`/`vb`/`vmin`/`vmax` 按 iframe 内容盒求值，`@keyframes` 与 `element.animate()` 中的长度同样如此，并随窗口变化更新（此前固定按 1280×800 求值）。`ch`/`ex`/`cap`/`ic` 及其 `r*` 版本取真实字体度量（`Document::set_font_unit_provider`）；`min(65ch, 100%)` 这类保留百分比的函数也用真实度量。
- **T1-7 显式 `halt` / `vhal`**：`font-feature-settings` 打开时按字体给出的半宽字形排版；其他改变字宽的特性（`palt`、`vpal`、`valt`、`hwid`、`pwid`、`qwid`、`twid`，以及 `font-variant-east-asian: proportional-width`）打开时停用自动修剪。半宽括号与引号也参与相邻判断（`）)` 修剪前者，`(（` 修剪后者）。
- **T1-8 Cascade / Variables / Selectors**：`CSSStyleDeclaration` 可迭代，且按长属性列出（`margin` 列为四个边）；`@import` 支持 `layer()`/`supports()`/媒体条件；`var()` 的空白、宽关键字与回退值；`An+B` 严格解析。
- **T1-9 滚动范围、`sticky` 与白底**：反向容器（`rtl`、`row-reverse`、`column-reverse`、`wrap-reverse`）可滚到起点之前，脚本可读写负的 `scrollLeft`/`scrollTop`；末端 padding 计入滚动范围；空盒不撑大滚动范围（规则与 Chromium 的 `scrollable_overflow_calculator` 一致）；`sticky` 过约束时保起始侧；`backdrop-filter` 与 `mix-blend-mode` 不再以白色为底。

### 2. WPT 结果

Release `verve-wpt`，macOS arm64，`--web-fonts --install-fonts`；左为未改动的 `60a6022e`，右为本轮。本机基线与前几轮的 Windows 数字不可直接比较。

- **17 个核心 CSS 规范合计**：**81,000/91,267（88.8%）→ 83,095/91,766（90.6%）**，净 **+2,095**（分母变大是因为以前中途报错的文件现在能跑完）。

| 规范 | 基线 | 本轮 | 净增 |
|---|---:|---:|---:|
| `css-cascade` | 465 | 1,205 / 1,398 | +740 |
| `css-values` | 8,713 | 9,152 / 10,587 | +439 |
| `css-grid` | 13,197 | 13,391 / 16,052 | +194 |
| `css-sizing` | 6,205 | 6,372 / 6,770 | +167 |
| `css-flexbox` | 4,112 | 4,265 / 4,946 | +153 |
| `css-text` | 5,519 | 5,630 / 5,874 | +111 |
| `css-variables` | 404 | 505 / 594 | +101 |
| `css-fonts` | 8,076 | 8,150 / 8,732 | +74 |
| `css-transitions` | 3,273 | 3,305 / 3,474 | +32 |
| `selectors` | 5,523 | 5,553 / 6,107 | +30 |
| `css-transforms` | 5,039 | 5,060 / 5,423 | +21 |
| `cssom` | 4,051 | 4,065 / 4,438 | +14 |
| `css-position` | 1,430 | 1,443 / 1,610 | +13 |
| `css-animations` | 1,129 | 1,135 / 1,466 | +6 |
| `css-color`、`css-display`、`css-box` | — | — | 0 |

- **17 规范之外**：`css-overflow` 379 → 440（+61），`cssom-view` 1,084 → 1,623（+539）；另外 28 个相邻目录（`CSS2`、`css-conditional`、`css-ui` 等）合计 25,982 → 26,093（+111），4 个文件各丢 1 项。这一项与 `backdrop-filter` reftest 测于最后一批改动（`text-spacing-trim` 规则与级联函数拆分）之前，之后未重跑。
- **`text-spacing-trim` reftest**：30 → 45 / 81。`backdrop-filter` reftest 另增 4 项。
  - 剩余 36 项中：26 项为竖排，reftest 渲染器仍把竖排文字画成横排；8 项需要按 `lang` 选字形（`locl`），文本整形接口尚未传入语言；2 项是 `trim-all-001`，测试页本身没有设置 `trim-all`。

### 3. 已知的下降项

均已逐项核对，不是待修的回归，除非注明：

- `grid-template-columns-rows-resolved-values-001.tentative.html` 与其 inline 版共 **−72**：与同名非 tentative 文件的期望相反，两者只能取一；后者现为 38/38。
- `scrollWidthHeight-contain-layout.html` **−24**：Chromium 142 自己也不通过这 24 项。
- `single-axis-scroll-apis-programmatic.html` **−1**：测试描述的是比 Chromium 142 更新的单轴滚动规则。
- `scroll-markers-computed.html` **−1**：长属性枚举不再包含未实现的 `scroll-marker-group`。
- `text-spacing-trim` reftest 中 13 项由过转败：以前 `halt` 不生效，测试页与参考页同样未修剪而碰巧一致。
- **已知缺口**：`negative-overflow-004-no-padding.html` 4 项（竖排 + `rtl` + `nowrap`，该文件净 +8）；`variable-reference-name-substitution-attr-taint.html` 2 项；脚本删除 `@import` 之前的 `@layer` 语句后，层序不更新（1 项）；媒体查询里的 `ex` 仍按 0.5em 估算（1 项）。

另外，`text-spacing-trim: normal` 不再在软换行后的行首修剪开括号。上一轮的测试按「会修剪」断言，而 Chromium 142 的 `ShouldTrimStartOfWrappedLine` 只对 `space-first` 与 `trim-start` 成立，已改正。

### 4. 验证

- 单元测试：`verve-dom` + `verve-layout` **1,423 passed，0 failed**；`verve-page` **64 passed**；`verve-webview` **161 passed，6 ignored**；内存体积断言全部通过。
- `scripts/style-check.sh`：通过。clippy（Rust 1.99）：`verve-dom`、`verve-layout`、`verve-page` 相对 `main` 无新增告警，总数 105 → 102；`main` 本身在该版本下就不是零告警。未用 CI 固定的 1.95 复查，Windows 与 Linux 未在本机构建。
- 性能（release，同机交替运行，合成的 529 KB 主题样式表 + 2,030 个元素；本机没有 Obsidian 的 `app.css`）：全量级联 5.42 → 5.60 ms，首次 restyle 9.50 → 9.72 ms，单元素改 class 0.15 → 0.15 ms，`body` 切换 class 5.56 → 5.71 ms，解析样式表 20.29 → 21.13 ms。各项变化在 −2% ~ +4% 之间。

macOS 本地构建备注：没有安装 Metal toolchain 时，webview 测试需加 `--features gpui_platform/runtime_shaders`。

## 第五轮：Tier 2 前段（布局基线/垂直书写、解析序列化、表单渲染与 Quirks Mode）

本轮推进 Tier 2 布局、CSS 语法/序列化/动画端点与 HTML 表单渲染基础能力，补齐一批影响真实页面和 WPT `html/rendering` 的核心差异。

### 1. 完成内容

- **垂直书写模式与正交基线（`patches/taffy` + `verve-layout`）**：
  - `patches/taffy` 新增 `compute/common/{baseline.rs,turned.rs}`，统一物理轴基线共享组与垂直块/弹性/网格树的转置布局路径；`verve-layout` 新增 `inline/axes.rs` 与 `props/display.rs`、`layout_tree/natural.rs`（百分比高度替换元素的布局期自然尺寸求值）、`layout/anchor.rs`（`anchor()` 定位边）、`fieldset.rs` / `layout_tree/fieldset.rs`（`<fieldset>` + `<legend>` 边框穿插布局）及 `tree/tables.rs` 拆分。
  - 修复 `patches/taffy/src/compute/grid/placement.rs` 单测中遗留的 `InBothAbsAxis` 签名失配并清除 Taffy 全部编译告警。
- **CSS 语法、别名、序列化与动画端点（`verve-dom`）**：
  - 新增 `css/aliases.rs`（`-webkit-*` / `grid-gap` 等旧别名在解析阶段归一到规范属性名）、`css/layers.rs`（`background`/`mask` 多图层拆分与回写）、`css/grammar/{painting.rs,svg_path.rs}`、`css/serialize/{names.rs,painting.rs,strings.rs}`（梯度、滤镜、形状、路径、URL 相对解析与字符串转义）、`css/interpolate/endpoints.rs`、`cssom/parse/font_face.rs`（`@font-face` / `@font-palette-values` 描述符校验）及 `cssom/shorthand/groups.rs`。
  - **`font: inherit`**：移除 `apply.rs` 中滞后的 `Font` 延迟展开路径，按钮与输入框声明 `font: inherit` 时即使父元素仅使用长属性（`font-size`/`font-weight`/`font-style`/`font-family`）也能正确继承。
- **表单控件、基线、Quirks Mode 与 iframe 包含块（`verve-dom` + `verve-layout` + `verve-webview`）**：
  - **高按钮内容居中**：`<button>` 内容在高度大于单行时垂直居中，不再贴顶。
  - **Quirks Mode**：无 doctype 或触发怪异模式的文档记录 `quirky` 状态，`document.compatMode` 返回 `"BackCompat"`，并注入对标 Chromium 142 的 `QUIRKS_SHEET`（`table` 字体/对齐重置、`input`/`textarea` `border-box`、`form` 底部外边距等）。
  - **`field-sizing: content`**：支持 `<input>`、`<textarea>` 与 `<select>`（下拉框随选中项收缩、列表框按选项行数自适应），同时在 `controls.rs` 中接入 `cis_skips()` 尺寸遏制判断，保证 `contain: size` 与 `field-sizing: content` 共存时 `<select>` 按无子项宽度求值，修复该回归子测试。
  - **表单基线对齐**：`<button>`、`<input type=color>`（按 `4px + border-bottom + padding-bottom`）与 `appearance: none` 复选框/单选框（按 margin-box 底部）与周围行内文字基线对齐。
  - **iframe 包含块**：`<iframe>` 自身建立 `contains_fixed` 边界，其子文档中的 `position: fixed` 与 `position: absolute` 盒相对于 iframe 内容盒而非外层窗口定位。
- **新增回归单测与风格整理**：
  - `crates/verve-dom/tests/css/styles.rs` 新增 `font: inherit` 与 Quirks Mode 单测；`crates/verve-layout/tests/flow/controls.rs` 新增 `field-sizing: content`（含 `contain: size` 组合）、高按钮垂直居中与表单基线对齐单测；`crates/verve-layout/tests/behavior.rs` 新增 iframe `fixed`/`absolute` 定位单测。
  - 将 `crates/verve-dom/src/dom.rs` 内联单元测试拆至 `dom/tests.rs`（使 `dom.rs` 保持 1,500 行以内），并将 `css/serialize/painting.rs` 的本地辅助函数改名为 `call_parts`。

### 2. WPT 实测记录

- `html/rendering`：**7,944 → 9,492** 个通过子测试（本轮后段修复前测得；`contain: size` + `field-sizing: content` 下拉框丢分项已于提交前修复）。
- 布局套件保持 **43,707** 通过，未受最新表单/iframe/quirks 修复影响。
- **尚未重跑**：全量 17 规范 WPT 与视觉 reftest（待下一轮基线重测统一补齐）。

### 3. 验证

- `bash scripts/style-check.sh`、`git diff --check`、`rustfmt --edition 2024 --check`（全部修改/新增 workspace `.rs` 文件）：全部通过。
- `verve-dom`：`--lib` **230**、`css` **220**（5 ignored）、`dom` **97**、`events` **131**（3 ignored）、`canvas_media` **69**；`loading` 非本地回环端口用例 **143**、`web_apis` 非本地回环端口用例 **49**（均 0 failed；`stream::` 5 项与 `cors::`/`xhr::` 33 项因沙盒禁止绑定 `127.0.0.1` 未运行）。
- `verve-layout`：**460 passed，0 failed，2 ignored**（`--lib` 132、`flow` 166、`behavior` 70、`incremental` 59、`css_features` 21、`css_feature_matrix` 9、`text_spacing_trim` 2、`memory_budget` 1，内存体积断言全部通过）。
- `verve-page`：非本地回环端口用例 **61 passed，0 failed**（`--lib` 47、`page` 14；3 项本地 HTTP 206/200 流测试受沙盒端口限制未运行）。
- `verve-webview`（`--features gpui_platform/runtime_shaders`）：**161 passed，0 failed，6 ignored**。
- `patches/taffy`（`--offline --lib`）：**117 passed，0 failed**，0 warnings。
- `cargo clippy`（Rust 1.99，`--no-deps --all-targets`）：已修复本轮新增代码中的 `painting.rs`、`inline/style.rs`、`table.rs` 告警；除 `too_many_lines` 外 `verve-dom`、`verve-layout`、`verve-page`、`verve-webview` 无新增 clippy 告警。未用 CI 固定的 Rust 1.95、Windows 与 Linux 环境复查（已人工核对本轮 diff 未使用 1.95 之后才稳定的标准库 API）。

### 4. 已知缺口（均已于第六轮收口）

- ~~表单控件高度目前仍基于 Arial 测得的比例系数估算，尚未接入真实字体度量，非 Arial 字体可能存在约 1px 偏差。~~（**已完成**：第六轮 Batch A `dda7d278` 已接入 `TextMeasurer::metrics` 真实字体度量。）
- ~~竖排文本（`vertical-rl`/`vertical-lr`）的排版度量已到位，但绘制器与 reftest 渲染器仍将其横向绘制。~~（**已完成**：第六轮 Batch B `010b004e` 已通过 `GlyphOrientation` 在 `plan.rs`/`dom_element.rs`/`screenshot.rs` 实现真实竖向绘制。）
- ~~Popover API 目前仅为最小桩实现（UA 样式与基础属性）。~~（**已完成**：第六轮 Batch D `5efa5caf` 已补齐完整 API、top-layer 栈、事件与 light-dismiss。）
- ~~`content-visibility: hidden` 的子树跳过尺寸贡献，但绘制阶段尚未跳过其内容。~~（**已完成**：第六轮 Batch A `dda7d278` 已跳过子树绘制与命中测试，仅绘制并命中自身盒。）

## 第六轮：Tier 2 全面收口（Batch A–E）

本轮基于第五轮基线 `1bf7caf7` 在分支 `css-compat-round-4` 上按 5 个独立批次连续推进并合入（`dda7d278` .. `010b004e`），清零第五轮遗留的 4 项已知渲染/行为缺口，并集中落地路线图 Tier 2 的剩余核心能力；全程严守热结构体体积红线（`BoxProps <= 176 B`、`BoxNode <= 56 B`、`Paint <= 32 B`、`NodeData <= 176 B`、`Ifc <= 144 B`、`TextStyle <= 128 B`、`AlignItems <= 2 B`、`BoxItem <= 64 B`、`PaintItem <= 72 B`、`taffy::Style` 零膨胀）与单文件 1,500 行规范。

### 1. 第五轮本机基线复核与环境阻塞（`1bf7caf7`）

开干前先对基线 `1bf7caf7` 做了只读全量复核（`CARGO_INCREMENTAL=0`）：

- **代码风格与格式**：`bash scripts/style-check.sh`（`style: ok`）、`git diff --check`、`cargo fmt --all -- --check` 全部通过。
- **5 个 Rust 套件基线总计**：**1,738 passed，41 failed（全部因沙盒禁止绑定 `127.0.0.1` 回环端口报 `EACCES`，0 代码回归），19 ignored（共 1,798）**，与第五轮记录一致：
  - `verve-dom`：**939 passed，38 failed，11 ignored**（`lib` 230、`css` 220/5i、`dom` 97、`events` 131/3i、`canvas_media` 69、`loading` 143/3i + 5 项 `stream::*` 端口阻塞、`web_apis` 49 + 10 项 `cors::*` / 23 项 `xhr::*` 端口阻塞）。
  - `verve-layout`：**460 passed，0 failed，2 ignored**（`lib` 132、`flow` 166/1i、`behavior` 70、`incremental` 59/1i、`css_features` 21、`css_feature_matrix` 9、`text_spacing_trim` 2、`memory_budget` 1）。
  - `verve-page`：**61 passed，3 failed，0 ignored**（3 项本地 HTTP 206/200 流测试受端口阻塞）。
  - `verve-webview`（`--features gpui_platform/runtime_shaders`）：**161 passed，0 failed，6 ignored**。
  - `patches/taffy`（`--offline --lib`）：**117 passed，0 failed，0 ignored**（0 warnings）。
- **本机环境阻塞项**：
  - **WPT 与视觉 reftest**：本机无本地 WPT 仓库 / `wpt` CLI / `MANIFEST.json`，`target/` 中未构建 `verve-wpt` 二进制，且离线沙盒禁止 `127.0.0.1` 回环 HTTP（`wpt serve`）。
  - **Rust 1.95 CI 复查**：本机未安装 `1.95-aarch64-apple-darwin` 工具链（离线沙盒无法拉取；当前激活为 Homebrew `rustc 1.99.0`，rustup 仅有 `1.88.0`/`1.97.1`/`1.99.0`/`1.99.1`/`nightly`），且本地缺少 Windows / Linux 构建目标。

### 2. 完成内容（5 批合入）

- **Batch A（`dda7d278`）——`content-visibility: hidden` 子树绘制/命中跳过与表单控件真实字体度量**：
  - `props.rs` 新增 `WRITING_CONTENT_HIDDEN` 标志位与 `BoxProps::hides_content()`，`content-visibility: hidden | auto` 建立 layout/style/paint containment；`paint.rs`、`paint/repaint.rs`、`paint/text.rs` 跳过隐藏子树后代、行内内容、浮动、定位/top-layer 后代、滚动条、替换图、控件、列表标记与分栏线，仅绘制自身背景/边框/阴影/轮廓并保留自身命中框。
  - `controls.rs` 移除硬编码 Arial 行高比例，改用 `TextMeasurer::metrics`（`ascent + descent + line_gap`，异常值回退），并贯穿 `flow.rs`、`paint/control.rs`、`paint/text.rs` 与 `engine_query.rs`。
- **Batch D（`5efa5caf`）——Web Animations API、3D 变换与负 IMCB 定位、Popover API**：
  - **Web Animations**：实现 `new KeyframeEffect(target, keyframes, options)`（含拷贝构造）、`new Animation(effect, timeline)`、按 Web Animations §5.3 实现的 `getKeyframes()`（`offset`/`computedOffset`/`cssFloat`/`cssOffset`/`--*` 及偏移校验）、`target`/`pseudoElement`/`composite`/`iterationComposite`、`Element.getAnimations({ subtree })` 与 `Document.getAnimations()` 复合顺序排序，以及动画/过渡生命周期事件守卫（`combined duration <= 0` 与起止边界防误发 `cancel`）；拆出 `css/animate/timing.rs` 与 `bind/animation/effect.rs`。
  - **3D 变换与绝对定位 IMCB**：`css/transform.rs` 与 `verve-layout/src/{transform.rs, place.rs}` 升级为 4×4 `Mat4` 合成（`matrix3d`/`rotate3d`/`rotateX/Y/Z`/`translate3d/Z`/`scale3d/Z`/`perspective`/3D `transform-origin`/`preserve-3d` 与 `flat` 展平、投影/反投影、背面检测与 3D 命中测试）；新增 `layout/abspos.rs` 实现负 IMCB 钳制（CSS Position 3 §3.4 按书写模式与方向放宽终止边）、竖排 `auto` 外边距钳制及垂直/RTL 静态位置修正。
  - **Popover API**：新增 `dom/popover.rs` 与 `bind/element/popover.rs`，实现完整 `showPopover`/`hidePopover`/`togglePopover`、`popover` 属性反射与断链清理、`:popover-open`（修正 `:modal` 不再误匹配非模态 popover）、top-layer 栈与 `auto` 嵌套祖先链、可取消 `beforetoggle` + `toggle`（`ToggleEvent`）、`popovertarget` 触发及外部点击 / `Escape` light-dismiss。
- **Batch C（`f0ba8fb5`）——CSS Values 5 深化、`@font-face`/`lang` 整形、`:has()`、`@scope` 与 `@container style()`**：
  - **CSS Values 5**：实现 `sibling-index()`/`sibling-count()`（含兄弟结构变更增量失效）；`calc()` 新增 `DimPowers` 量纲指数乘除消去、特殊角三角函数、符号保留 `mod`/`rem`/`abs(-0)` 与声明值化简序列化；`sizing.rs` 接入 `calc-size()` 于 `flex-basis`；`if()` 收口条件与 `var()` 间按需 DFS 环检测（不误报未选分支）、CSS 宽关键字比较、`@property` 注册类型校验与比较及链式范围；视口单位 `vi`/`vb` 按根元素书写模式求值并响应根 `scrollbar-gutter`/`scrollbar-width` 占位。
  - **`@font-face` 与 `lang` 整形**：增强 `font-weight`/`font-style` `calc()` 解析与 `format()`/`tech()` 过滤，修正 CSS Fonts 4 §5.2 `slant_rank` 排序；`FontRequest` 增加 4 字节 OpenType `lang` 标签（支持 `lang`/`xml:lang`/`font-language-override`，`TextStyle`/`Ifc` 零膨胀），并在 `GpuiMeasurer` 中向字形整形透传 `locl` 与 CJK 变体特性。
  - **`:has()`、`@scope` 与 `@container style()`**：修复 `:has(+/~)` 兄弟移除失效与 `:host:has(...)` Shadow 边界；修复 `@scope` Shadow DOM 树封装、嵌套作用域回溯与 `<scope-end>` 内 `&`/隐式 `:scope`；`@container style()` 改为复用 `if_fn::eval_container_style` 类型与范围比较引擎。
- **Batch E（`5f0b9da5`）——现代 Web / Electron 视觉专项**：
  - **自定义滚动条**：支持 `scrollbar-color`（含 `light-dark()`/`currentcolor`）、`scrollbar-width`（`auto`/`thin`/`none`）与 `::-webkit-scrollbar{,-thumb,-track}` 样式解析，在 `plan.rs` 与 `screenshot.rs` 绘制自定义轨道、细宽度、圆角与暗色默认滑块。
  - **暗色原生控件与 `::selection`**：通过 `ControlLook::dark` 传递 `color-scheme: dark` 至复选框、单选框、滑块、下拉/列表框、进度/计量条、文件按钮、日期图标与音频条绘制；`paint/text.rs` 读取作者 `::selection` 的 `background-color` 与 `color`（覆盖全选与局部选区）。
  - **粘性表格头**：`tree/tables.rs` 与 `place.rs` 通过 `BoxExtras::sticky_group` 将 `<tr>`/`<thead>`/`<tbody>`/`<tfoot>` 的 `position: sticky`、偏移与 `z-index` 传播至单元格盒，支持单行与多行表头联动吸顶且不重叠。
  - **同文档 SVG `url(#id)` 与 `light-dark(<image>)`**：解析同文档 `<svg><defs>` 中的 `<clipPath>`、`<mask>`（支持传递引用与 `mask-mode`）及 `<filter>`（经 `resvg` 烘焙）供 `clip-path`/`mask-image`/`filter`/`backdrop-filter` 使用；`post.rs` 按当前 `color-scheme` 解析 `light-dark(<image>, <image>)`。
- **Batch B（`010b004e`）——RTL/竖排滚动、`:focus-visible` 默认焦点环、Grid/Subgrid 余项与竖排文本真实绘制**：
  - **RTL 与竖排滚动**：`patches/taffy` 新增 `flex_overflow_reversed_in` 并泛化 `flexbox.rs::is_rtl_cross()`，原生支持 `vertical-rl` + `rtl` + `column` + `nowrap` 双轴负向溢出滚动（收口第四轮遗留的 `negative-overflow-004-no-padding.html`）；补齐根元素 RTL/竖排负向滚动及书写模式感知的 `scrollIntoView`。
  - **`:focus-visible` 默认焦点环**：新增 UA 规则 `:focus-visible { outline: auto 1px }` 与 `outline: auto` / `outline-style: auto` / `outline-color: auto` 解析，在 `paint_style.rs` / `paint.rs` / `paint/text.rs` 绘制明暗双色圆角焦点环（含行内 span 轮廓，可被作者 `outline: none`/`0` 覆盖）。
  - **Grid / Subgrid 余项**：修复 `auto-repeat` 零轨道 NaN 防护与浮点适配、RTL/`vertical-rl` `auto-fit` 折叠间距同步、竖排网格子项百分比外边距与父级百分比内边距；拆出 `subgrid.rs` 实现命名线/区域切片合并、显式 `gap: 0px` 保留与二次轨道精化，并补齐正交中线基线合成与竖排 `MinContent`/`MaxContent` 基线测量。
  - **竖排文本真实竖向绘制**：复用 `PaintItem::Glyphs` 既有填充字节新增 1 字节 `GlyphOrientation`（`Horizontal`/`VerticalUpright`/`VerticalSideways`/`SidewaysLr`，`PaintItem <= 72 B` 零膨胀），`paint/text.rs` 通过 `LineAxes` 映射竖排行/选区/装饰/字形坐标，`plan.rs`、`dom_element.rs` 与 `screenshot.rs`（软件/reftest 渲染器）实现直立与 ±90° 侧排文本的真实竖向绘制。

### 3. 最终集成验证（`010b004e`）

在合并全部 5 个批次后的主工作区 `HEAD 010b004e` 上执行只读集成复核（`CARGO_INCREMENTAL=0`）：

- **代码规范与格式**：`bash scripts/style-check.sh`（`style: ok`）、`git diff --check 1bf7caf7..010b004e`、`cargo fmt --all -- --check` 全部通过；全部热结构体体积与 `memory_budget` 断言通过。
- **`verve-dom`**（`--lib --test css --test dom --test events --test canvas_media`）：**770 passed，0 failed，8 ignored**（`lib` 237、`canvas_media` 69、`css` 232/5i、`dom` 101、`events` 131/3i）。
- **`verve-layout`**（`--lib --test flow --test behavior --test incremental --test css_features --test css_feature_matrix --test text_spacing_trim --test memory_budget`）：**471 passed，0 failed，2 ignored**（`lib` 134、`behavior` 75、`css_feature_matrix` 9、`css_features` 24、`flow` 167/1i、`incremental` 59/1i、`memory_budget` 1、`text_spacing_trim` 2）。
- **`verve-page`**（`--test page -- layout::`）：**8 passed，0 failed，0 ignored**。
- **`verve-webview`**（`--lib --features gpui_platform/runtime_shaders`）：**170 passed，0 failed，6 ignored**（含自定义滚动条、暗色控件、`::selection`、粘性表头、SVG `url(#id)`、`light-dark(<image>)`、`:focus-visible` 焦点环与竖排文本绘制的端到端截图断言）。
- **`patches/taffy`**（`--offline --lib`）：**117 passed，0 failed，0 ignored**。
- **合并总计**：**1,536 passed，0 failed，16 ignored（共 1,552）**，`verve-dom`/`verve-layout`/`verve-page`/`verve-webview`/`taffy` 均为 **0 warnings**。

## 下一步候选（已完成项与剩余待办）

### 已完成（第六轮 Batch A–E 全部收口）

- [x] `content-visibility: hidden` 子树绘制与命中跳过、表单控件真实字体度量高度（Batch A `dda7d278`）。
- [x] Web Animations API（`KeyframeEffect`/`getKeyframes()`/`getAnimations()`/事件守卫）、3D 变换合成与命中、负 IMCB 定位与完整 Popover API（Batch D `5efa5caf`）。
- [x] CSS Values 5（`sibling-index()`/`sibling-count()`、`calc()` 量纲算术与数学函数序列化、`calc-size(flex-basis)`、`if()` 长尾、竖排 `vi`/`vb` 与 `scrollbar-gutter`）、`@font-face` 变体匹配与 `lang`/`locl` 整形、`:has()` 增量失效、`@scope` 嵌套/Shadow 边界、`@container style()` 复用类型比较引擎（Batch C `f0ba8fb5`）。
- [x] 现代视觉专项：自定义滚动条（`scrollbar-color`/`scrollbar-width`/`::-webkit-scrollbar*`）、`color-scheme: dark` 原生控件与 `::selection`、表格粘性 `thead`/`tr`、同文档 SVG `url(#id)` 裁剪/遮罩/滤镜引用、`light-dark(<image>)`（Batch E `5f0b9da5`）。
- [x] RTL/竖排滚动（含 `negative-overflow-004-no-padding.html`）、`:focus-visible` 默认焦点环、Grid/Subgrid 余项与竖排文本真实竖向绘制（Batch B `010b004e`）。

### 剩余待办（环境门禁与 Tier 3 长尾）

1. **全量 WPT 与视觉 Reftest 复测（环境门禁）**：在具备本地 WPT 仓库、`verve-wpt` 二进制与 `127.0.0.1` 回环 HTTP 权限的环境，重跑 17 个核心 CSS 规范、`html/rendering`、`text-spacing-trim`（验证竖排绘制与 `lang`/`locl` 收益）及 `backdrop-filter` 视觉 reftest；同时补跑 `verve-dom`（38 项）与 `verve-page`（3 项）本地回环 HTTP 集成测试。
2. **Rust 1.95 CI 与跨平台验证（环境门禁）**：在 CI 固定的 Rust 1.95 工具链及 Windows / Linux 环境下完成全量构建、clippy 与回归验证。
3. **第四轮零星残余边角**：`variable-reference-name-substitution-attr-taint.html`（2 项）、脚本删除 `@import` 之前的 `@layer` 语句后层序刷新（1 项）、媒体查询内 `ex` 单位真实字体度量（1 项）。
4. **Tier 3 延后长尾（按需排期）**：`css-grid/grid-lanes`（Masonry）、`css-values/random()` / `ident()` / `inherit()`、完整 CSS Typed OM `computedStyleMap()`、`text-decoration-inset`、`class-prefix-selector`、`reading-flow`、`responsive-iframe`、Display-P3 广色域映射、`margin-trim` 边角与 MathML `display: math`。

## 第七轮：稳定 CSS 行为与同口径回归

基于 `97b4c18e4` 与本机 WPT `3847dd98`。先用旧 release runner 建立同口径
基线，再使用同一检出、回环服务和字体设置运行新 release runner。记录与后续任务见
[`css-compat-r7.md`](../.plans/css-compat-r7.md)。本轮不实现实验提案，不新增跳过规则。

- **布局与文本**：修复 Flex 反向轴绝对定位重挂载时遗漏的占位尺寸、Grid 区域的
  矩形校验与大小写、中日文宽前缀断行和双向控制符附近的空白折叠。
- **CSS 值**：区分字体简写中 `calc()` 的权重与长度类型，修正权重钳制、字号、
  行高继承、斜角和 OpenType 语言标签；修正系统色、颜色数学与透明度序列化。
- **选择器与级联**：修复 `:has()` 内部兄弟依赖和宿主/影子树边界，完善
  `::part()`、`::slotted()`、`:lang()`、`@scope` 及容错分支的 CSSOM 序列化。
- **视口与 SVG**：对强制滚动条和稳定占位分别扣减轴尺寸，隔离 iframe 的根状态；
  让 SVG 展示属性参与级联，并将描边、标记等层叠后的值传给绘制端。

### 验证

- `verve-dom` 786 通过/8 忽略，`verve-layout` 475 通过/2 忽略，
  `verve-webview` 172 通过/6 忽略；受影响 crate 编译及格式、样式检查通过。
- **17 组 CSS（相同 3,804 个 URL）**：83,345/90,392（92.2%）→
  **84,137/90,412（93.1%）**，净增 **792** 项通过；全过文件 2,489 → 2,531。
  同名子测试 771 项转通过、1 项由通过转失败；另有 22 项新增通过、2 项原失败未上报。
  两轮均为 33 harness error、35 harness timeout、4 无报告、92 跳过，
  无 runner 崩溃或挂起。历史 89.24% 不是本轮的增量基线。
- **定向用例**：反向定位两个 Flex 文件共 528/528（+352），`font-computed` 315/315
  （+38）、`font-shorthand` 22/22（+13）、系统色 62/62（+29）、SVG 展示属性
  36/48（+11）、视口单位滚动条 26/34（+26）。德语和无语言的 48 项通过保持不变；
  唯一丢失的通过项为实验性 `:is(.foo-*)`，严格探测不再将容错分支误报为支持。
- **HTML 与视觉**：`html/rendering` 9,324/9,773，Flex/Grid 视觉 66/74
  （HTML-only 53/61），`text-spacing-trim` 38/81；逐 URL 通过状态均不变。
  两个已失败的实验性 `flex-abspos-align-self-safe-outer-cb` 用例像素差扩大，
  明细见共享计划。竖排标点视觉仍有缺口。
- 稀疏检出缺少 `/html/resources/common.js`，导致 16 个既有级联 harness error；
  缺少 `css/filter-effects/`，本轮用仓库内深色 backdrop 像素断言补充验证，
  不将其当作外部 WPT reftest 通过。

下一批优先处理 Grid 正交基线与轨道内在尺寸、动态 `@font-face` 注册和匹配、
竖排标点视觉。对未检出的稳定规范另建基线，不用这 17 组替代全部稳定 CSS 覆盖率。

## 第八轮：Grid 正交基线、动态字体与竖排标点

- **Grid**：继承 `text-orientation`，在子项的行内轴上测量基线。弹性轨道的
  最大内容贡献包含外边距和基线补偿；仅在多项共享远端合成基线时抵消
  行内尺寸的增量，避免孤立项被压到最小内容尺寸。
- **字体**：未加载和不可用的字体族回退到默认字体，避免布局在字体真正加载前
  发生不必要的变化。按 CSS Fonts 4 区分 `normal` 与显式 `oblique 0deg`
  的匹配顺序。相同描述符换源后失效布局和塑形缓存。
- **竖排标点**：直立竖排先选 `vert` / `vrt2` 替代字形，再查询 `vhal`；
  将 `YPlacement` 转为向下为正的布局坐标。首末字形、光标矩形和合成半宽
  分别验证，不改变横排共享缓存。
- **单独基线**：同版 WPT 的 `css-logical`、`css-overflow`、`css-pseudo`、
  `css-scrollbars`、`css-shadow`、`css-writing-modes` 和 `cssom-view`。
  `css-shadow/part` 覆盖 Shadow Parts；该版无独立 `css-scoping` 目录，
  已纳入原样本的 `css-cascade/scope-*` 不重复计数。补充结果不与原 17 组混报。

### 验证

- **原 17 组**：同一批 3,804 个 URL，84,137/90,412 → **84,396/90,412（93.3%）**。
  259 项转通过，无原通过项丢失；全过文件 2,531 → 2,552。既有 harness error、
  timeout、无报告和跳过数不变，无 runner 崩溃或挂起。这不是全部稳定 CSS 覆盖率。
- **本地与定向**：1,441 项通过、16 项忽略。动态字体匹配 107/107，Grid 正交内在
  尺寸 96/96；`html/rendering`（9,324/9,773）和 Flex/Grid 视觉（66/74）不变。
  `text-spacing-trim` 38 → 52/81，无原通过项丢失。
- **补充七组**：718 个 testharness URL，4,373/6,418 → 4,374/6,418，含
  20 个 `tentative` URL；一项 iframe 滚动表面下降经重复验证为时序抖动。
  2,356 个视觉 URL 中，797 → 794 通过，9 未完成、0 崩溃。确认 3 个
  `text-orientation` 视觉用例转失败，定向 A/B 复跑为 6/6 → 3/6。

完整结果见[第八轮记录](../.plans/css-compat-r8.md)。[第九轮计划](../.plans/css-compat-r9.md)
先修三处竖排视觉回归，再补跨元素 `locl` 与 `trim-all`。滚动条、逻辑属性和
`filter-effects` 在各自独立样本中推进。

## 第九轮：竖排方向、语言字形与独立滤镜基线

- 显式直立的 ASCII 字符也使用 `vert`。沿 `vertical-lr` 排行时，单文本
  快速路径与普通行盒对齐翻转后的基线。原六个方向用例恢复至 6/6，
  两个 Grid 正交基线文件保持 96/96。
- 中文引号按字体 LangSys 一致地选字形并调整推进量，跨行内元素不再依赖同段
  邻居的文字。定向标点视觉从 52/81 到 64/81，无原通过项丢失。显式 `trim-all`
  另有横竖排跨元素测试，覆盖间隔号、冒号和表意空格，不改变 `normal`。
- `filter-effects` 用同版 WPT 单建基线：39 个 testharness URL，
  2,587/2,795；375 个视觉 URL，190 通过、184 失败、1 个可复现的既有崩溃。
  与原 17 组及第八轮补充样本分开统计。复测入口和分项见
  [第九轮计划](../.plans/css-compat-r9.md)。
- Release 原 17 组总通过数保持 **84,396**（分母 90,412 → 90,414，
  四舍五入仍为 93.3%）；字体匹配和 CSSOM 差异的重复结果已记录。
  `html/rendering` 与 Flex/Grid 视觉不变，补充七组视觉
  **794 → 804/2,356**，同一批通过项无丢失。

### 第九轮续批：滚动条与逻辑属性

- **滚动条**：补齐颜色继承、双颜色 CSSOM 序列化和透明绘制。
  已定制的标准滚动条按可滚动轴占位，同一结果用于 `client*`、实际滚动范围、
  内容裁剪和绘制；未定制滚动条保留覆盖式行为。子测试 **53/83 → 83/83**，
  视觉 **29/31 → 31/31**。裁剪外沿伸出的后代内容也计入祖先滚动范围，
  不让没有溢出内容的裁剪盒产生滚动条。
- **逻辑属性**：区分 `sideways-lr` 的行内起边，在变量或层回退确定轴向后
  按原级联顺序重新映射，并从实际包含块取得逻辑 float / clear 的方向。
  CSSOM 补列逻辑长属性，不暴露实例内部槽。子测试 **1,246/1,366 → 1,340/1,366**。
- **守门**：方向 **6/6**、Grid **96/96**、标点 **64/81**，标点通过项逐一保留。
  `filter-effects` 独立复跑仍为 **2,587/2,795** 和 **190/375**，不并入原 17 组。
- **补充七组**：testharness **4,499/6,418**，视觉 **819/2,356**。
  `overflow-clip-margin-002.html` 恢复，另有 11 个裁剪外沿视觉项转通过。
  动态 iframe 尺寸用例的 5,000 像素差在旧 runner 的交替复跑中也有复现。
- **17 组同口径回归**：最终 **84,493/90,508（93.4%）**，2,555 文件全过，
  相较续批前无原通过项丢失。XML 根尺寸旧缺口新增两个逻辑属性失败断言；
  字体匹配和链接事件的交替复跑数据见[第九轮计划](../.plans/css-compat-r9.md)。
  原 17 组不是全部稳定 CSS 的覆盖率。

## 第十轮：经典双边槽、根滚动条方向与 XML 根尺寸

- 经典滚动条的 `stable both-edges` 在行内轴两端预留空间，实际轨道只画一次。
  根横排 RTL、竖排及 `sideways-lr` 使用对应物理边，固定定位、裁剪和滚动
  共用扣槽后的视口。默认覆盖式滚动条不占位。固定 gutter 视觉 **17 → 18/22**，
  `dynamic-003` 转通过，另有 3 失败、1 超时。
- 级联、布局和 CSSOM 使用同一文档根判定，XML 根按实际盒子取尺寸。
  `all-prop-initial-xml.html` **324 → 331/331**，包含四项尺寸、`display`
  和两个原点。HTML iframe 区分标准模式与怪异模式。
- 方向 **6/6**、Grid **96/96**、标点 **64/81**、滚动条 **83/83** 和
  视觉 **31/31** 均保持。补充七组 **4,502/6,418**、视觉 **822/2,356**，
  未丢失原通过项。独立 `filter-effects` 仍为 **2,587/2,795**、**190/375**，
  一例既有崩溃；不并入其他组。
- 原 17 组 **84,498/90,510**，仅作同口径回归。XML 新过七项，字体和链接事件
  有两项单次下降，另有两项失败重新上报。交替复跑、尚未通过的 gutter 样本和
  `body` 传播视觉差异见[第十轮记录](../.plans/css-compat-r10.md#最终验收)。

## 第十一轮：溢出传播、滚动槽与竖排标点

- HTML 首个直属 `body` 向视口传播溢出时，源盒不再独立裁剪；隐藏的首个
  `body` 不让后继接替。连同 `about:blank` 参考 URL 修复，传播视觉从
  **10 → 16/16**，默认覆盖式和经典模式均通过。
- 等待 `TestRendered` 的动态 gutter 用例不再超时。滚动槽视觉由
  **18 → 20/22**，其余两项参考依赖经典占槽；显式 `--classic-scrollbars`
  下 **22/22**，计算值及传播补测 **67/67**。默认覆盖式没有改成经典模式。
- 竖排混合方向修正拉丁字符的方向、中央基线和不换行空格；补齐中日文标点
  的字形选择与软换行。原标点集 **64 → 77/81**，无原通过项丢失。剩余
  四项未显式请求 `trim-all`，参考用字体特性构造半宽效果；本地显式
  声明对照 **4/4**，不计入 WPT 成绩。
- Release 守门保持方向 **6/6**、Grid **96/96**、滚动条 **83/83**、
  视觉 **31/31**、裁剪 **1/1**、XML **331/331**。定向对照及既有视口
  单位差异见[第十一轮记录](../.plans/css-compat-r11.md#定向验收)。
- 原 17 组 **84,497/90,510（93.4%）**，比第十轮少一项；链接事件增加
  一项、动态字体减少两项，空闲时交替复跑字体文件两版均 **6/8**。
  补充七组 **4,510/6,418**、视觉 **1,002/2,356**，无旧通过项丢失。
  两套基线各自统计，原 17 组不是全部稳定 CSS 的覆盖率。
- `filter-effects` 独立复测仍为 **2,587/2,795**、视觉 **190/375**。
  非等比变换触发 `resvg 0.46.0` 位移滤镜位图宽度断言，定位未修复；
  一例崩溃不并入原 17 组或补充七组。

## 第十二轮：视口单位扣槽与独立位移滤镜修复

- 默认覆盖式不占滚动槽时，根视口单位也不再扣槽。级联和布局共用经典
  滚动条厚度和 gutter 解析，保留实际占槽时的扣减。八个定向 WPT
  子测试默认 **2 → 8/8**，经典 **8/8** 不变。
- 完成滚动条前置回归后，核对剩余四个标点变体：根、容器和行元素均
  计算为 `normal`；仅在临时副本补 `trim-all`，两种字体、横竖排
  均匹配同一参考。显式声明对照 **4/4**，原用例仍失败，标点组
  **77/81**。未修改默认排版、外部测试或分母。
- 本地 `resvg 0.46.0` 补丁统一位图坐标域，限制在图层内，并避免
  `feDisplacementMap` 重复乘位移量。独立 Release 原崩溃用例转通过，
  视觉 **190 → 206/375**、**0 崩溃**，testharness **2,587/2,795**
  不变。滤镜不并入其他组。
- Release 守门逐项保留：方向 **6/6**、Grid **96/96**、标点 **77/81**、
  滚动条 **83/83**、视觉 **31/31**、XML **331/331**，gutter 默认
  **20/22**、经典 **22/22**。原 17 组默认 **84,477/90,510**；
  其中两文件写死经典槽宽，在默认模式少 27 个旧通过，经典模式
  新旧 **27/35**、逐项一致。补充七组 **4,509/6,418**，视觉
  **1,002/2,356**；一项 iframe 时序差异在两版均可复现。
  复现、分组口径和交替复跑见[第十二轮记录](../.plans/css-compat-r12.md)。

## 第十三轮：声明优先级、尺寸、弹性与网格布局、样式表生命周期

- 原 17 组 Release 同口径整文件 **2,560 → 2,664/3,804（70.03%）**，新增 104，
  原全过文件全部保留，超出 2,620 目标 44 个。子测试 **84,477 → 84,723/90,510**
  **（93.61%）**，净增 246。33 个 harness 错误、30 个 harness 超时、4 个无报告、
  92 个跳过，0 崩溃。原 17 组不代表全部稳定 CSS。
- 修正空白、注释分隔的 `!important` 及非负计算值；Flexbox 区分静态位置的
  `auto` 与 `normal`，替换元素按分配后的尺寸传递比例；Grid 在拉伸后补比例，
  按实际轨道数合并重复片段的命名线。链接关联、备用表启用和异步 load 事件
  分开处理，五个 `HTMLLinkElement-disabled-*` 超时消除。
- 新全过：Selectors 与 Flexbox 各 **32**，Grid **24**、CSSOM **9**、
  Sizing **5**、Animations 与 Color 各 **1**。子测新增 247、丢失 1；
  单次转差的动态字体断言此前也曾失败，交替复跑该断言新旧各 **5/5**。
- 双模式守住方向 **6/6**、Grid **96/96**、标点 **77/81**、滚动条 **83/83**、
  视觉 **31/31**、XML **331/331**、传播 **16/16** 和视口单位 **8/8**。
  gutter 默认 **20/22**、经典 **22/22**。补充七组 **4,514/6,418**，视觉
  **1,002/2,356**，没有旧通过项丢失。
- `filter-effects` 仍独立：**21 → 27/39** 全过，子测 **2,587 → 2,606/2,795**，
  视觉 **206/375**、0 崩溃。三个 `flood-opacity` SVG 未请求 harness 脚本，
  HTML 诊断对照不计分。逐项差异、测试范围及 Taffy 结构体尺寸断言见
  [第十三轮验收记录](../.plans/css-compat-r13.md#release-验收)。

## 第十四轮：稳定 Grid 轨道、作用域导入和字体匹配

- 原 17 组 Release **2,664 → 2,724/3,804（71.61%）** 页全过，超过
  2,720 目标 4 页；子项 **84,723 → 84,905/90,508（93.81%）**。
  新增 60 页、182 项，原通过集零损失。URL 清单不变，有一页仍报 harness
  错误、少报两条原本失败的断言。原 17 组不代表全部稳定 CSS。
- Grid 修复自动最小尺寸贡献、跨轨增长上限、百分比轨道二次定轨、
  `fit-content(calc())` 和竖排项目的盒边百分比，**560 → 610/778** 页全过。
  `@import … scope()` 保留并应用嵌套边界，解析器插入的样式表在导入完成前
  阻塞后续脚本，定向 **7/7** 页全过。动态 `@font-face` 复用同文档已校验的
  来源，新规则独立匹配；最终 A/B 全过轮次为基线 **9/10**、候选 **10/10**。
- 两种滚动条模式均守住方向 **6/6**、Grid **96/96**、标点 **77/81**、
  滚动条 **83/83**、视觉 **31/31**、XML **331/331**。补充七组 **363/718、
  4,513/6,418**，仅一个既有 iframe 时序子项波动，交替复跑新旧均 **2/6**。
  补充视觉 **1,002/2,356**，宽 SVG 根的 RTL 视口滚动条已恢复。
- 顶层 SVG 按 XML 加载脚本，并以实际 XML 根参加布局；SVG 图片仍不执行脚本。
  `filter-effects` 独立 **27 → 30/39** 页全过、子项 **2,606/2,795 →
  2,623/2,812**，新增 17 项由三个原始 `flood-opacity` SVG 报告。视觉
  **206/375**、0 崩溃，不并入原 17 组或补充七组。
  [验收记录](../.plans/css-compat-r14.md#最终-release-验收)包含 runner 校验值和逐项对比。

## 第十五轮：CSSOM 标题与加载时序、Grid 自动重复

- 修复样式表加载失败事件语义：资源 `error` 不再冒泡、不可取消且不
  composed；HTTP 404 样式响应保留空表并触发 `error`，但不解析错误页，
  网络失败仍不关联样式表。由此恢复标题页及两个外部加载时序原页，
  无需补 WPT 缺失资源。
- 首选样式表在首次加入时确定首选名称，不随后续树序或移除重选；
  无标题持久表持续参与级联，备用表显式启用语义保持。`document.styleSheets`
  和影子根 `styleSheets` 改为实时列表，非渲染文档也能暴露关联样式表；
  同时修复 `StyleSheet.disabled` 未真正影响级联的问题。
- CSSOM 完整回归由 **191 → 201/276、3,731 → 3,773/3,974**；
  Cascade **51 → 52/107、1,151 → 1,152/1,275**，旧通过集均零损失。
  DOM/CSS/加载集成测试分别为 **105/105**、**252 通过 5 忽略**、
  **156 通过 3 忽略**。
- Grid 的内在宽度测量现在携带包含块百分比尺寸，自动重复的百分比上下限
  能在已知高度后重新解析；行内网格收缩后按最终使用宽度重算重复轨道，
  auto-fit 折叠槽两侧的绝对定位边界分别寻找相邻非折叠轨道。
  全 Grid **610 → 614/778、14,325 → 14,330/16,049**，旧通过集零损失。
- 正式 Release 原 17 组由 **2,724 → 2,744/3,804** 页全过，
  **84,905 → 85,099/90,698** 子项通过；新增 20 页，旧全过页和旧通过项
  均零损失。主集剩余 harness error **21**、harness timeout **30**、
  普通 timeout **2**、skipped **92**，0 crash/hang。分母增加来自异常页
  恢复报告，并非改变固定 URL 清单。
- 默认与经典两套守门全部保持：方向 **6/6**、Grid **96/96**、标点
  **77/81**、滚动条 **83/83**、滚动条视觉 **31/31**、XML **331/331**、
  视口 **8/8**、body **16/16**、裁剪 **1/1**；默认 gutter **20/22**、
  经典 **22/22**。
- 补充七组保持 **363/718、4,513/6,418**。补充视觉
  **1,002 → 1,003/2,356**，新增 `shadow-disabled-sheet-001.html`，
  没有旧通过页丢失。
- `filter-effects` 继续独立：**30/39、2,623/2,812**，视觉 **206/375**，
  0 崩溃。背景模糊边缘探针定位到参考页普通 `filter: blur()` 与祖先裁剪
  的次序差异，本轮未据此修改 backdrop 采样或默认行为。
- 正式 runner SHA-256 为
  `E2423D83472C14CD0D5DAE8AAED40DCF2114CD10CBB5781016183CD89AB`。
  完整逐项记录见[第十五轮验收](../.plans/css-compat-r15.md#最终-release-验收)。
  **2,744/3,804 仍只代表固定原 17 组，不是全部稳定 CSS 覆盖率。**
