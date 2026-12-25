# CSS 兼容进度

更新时间：2026-12-25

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

### 4. 已知缺口

- 表单控件高度目前仍基于 Arial 测得的比例系数估算，尚未接入真实字体度量，非 Arial 字体可能存在约 1px 偏差。
- 竖排文本（`vertical-rl`/`vertical-lr`）的排版度量已到位，但绘制器与 reftest 渲染器仍将其横向绘制。
- Popover API 目前仅为最小桩实现（UA 样式与基础属性）。
- `content-visibility: hidden` 的子树跳过尺寸贡献，但绘制阶段尚未跳过其内容。

## 下一步候选（Tier 2 余项与已知缺口排期）

1. **表单与布局收尾**：表单控件真实字体度量高度；RTL / 竖排页面滚动；`:focus-visible` 默认焦点环；Grid / Subgrid 剩余边界（`auto-repeat`、垂直百分比、正交基线长尾）。
2. **已知渲染/行为缺口修复**：`content-visibility: hidden` 跳过子树绘制；竖排文本真正竖向绘制（含 reftest 渲染器）；Popover API 完整行为（`showPopover`/`hidePopover`/`togglePopover`、light-dismiss 与 top-layer 栈）。
3. **CSS Values 深化**：`sibling-index()`/`sibling-count()`、`calc()` typed arithmetic 与插值、数学函数序列化、`calc-size(flex-basis)`、`if()` 长尾（条件内环检测、`inherit`/`unset` 与 `@property` 注册类型比较）、`viewport-units` 滚动条占位与竖排 `vi`/`vb`。
4. **字体、选择器与容器查询**：`@font-face` 变体匹配/`format()`/`tech()`、文本整形接口传入 `lang`（`locl` 字形）；`:has()` 复杂增量失效、`@scope` 嵌套/Shadow 边界、`@container style()` 复用 `if_fn.rs` 类型比较引擎。
5. **动画、视觉与全量复测**：`KeyframeEffect` 构造器/`getKeyframes()`/`getAnimations()`、3D 变换合成与命中；现代视觉专项（`scrollbar-color`/`thin`、`color-scheme: dark` 原生控件、同文档 SVG `url(#id)`、`light-dark(<image>)`）；补跑全量 17 规范 WPT、视觉 reftest 与 Rust 1.95 CI 复查。
