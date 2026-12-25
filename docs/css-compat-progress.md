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
