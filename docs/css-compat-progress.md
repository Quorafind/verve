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

### 1. CSS Grid 基线对齐（约 413 个 WPT 子测试）

- **`patches/taffy`**：
  - 在 `AlignItemsKeyword` / `AlignItems` 新增 `LastBaseline`，支持 `first baseline` / `last baseline` 解析并保持 `AlignItems <= 2 B`；
  - `LayoutOutput` 新增 `last_baselines: Point<Option<f32>>`，`compute/leaf.rs` 新增 `LeafOutput` 与 `compute_leaf_layout_with_baselines` 将叶节点 content-box 首/末基线透传至网格与弹性容器，`compute/block.rs` 与 `compute/flexbox.rs` 同步导出 `last_baseline`；
  - 重构 `compute/grid/{track_sizing.rs, alignment.rs, mod.rs, types/grid_item.rs}`：按 `(BaselineMode::{First, Last}, start/end track)` 建立基线共享组，排除该轴含 `auto` margin 的子项，非 baseline 兄弟不再污染 `max_ascent` / `max_descent`；移除此前把 `baseline_shim` 误写入 `Layout.margin` 导致污染 CSSOM `marginTop` 的问题；在 Step 8 最终网格区域确定后二次精化 shim；按 CSS Grid 1 §10.8 导出网格容器自身的首/末基线。
- **`crates/verve-layout`**：
  - `props/taffy_style.rs` 完整解析 `first baseline` / `last baseline`（双词任意顺序）并拒绝 `safe`/`unsafe` 修饰符与 `baseline` 组合；
  - `inline/ifc.rs`、`layout_tree.rs`、`atoms.rs` 仅在 `RunMode::PerformLayout` 下导出 IFC 首/末基线（保留 `ComputeSize` 与 `simple_single_text` 快通道），并在 `BoxTree::baseline_of` 对 `Grid`/`InlineGrid`/`Flex`/`InlineFlex` 改为读取 Taffy 导出的真实首基线。

### 2. CSS Grid 垂直书写模式（约 280 个 WPT 子测试）

- **`patches/taffy`**：
  - `style/mod.rs` 新增 1 字节 `WritingMode::{HorizontalTb, VerticalRl, VerticalLr, SidewaysLr}` 与 `CoreStyle::writing_mode`（复用结构体 padding，`Style` 体积不变）；
  - `compute/grid/{implicit_grid.rs, placement.rs, track_sizing.rs, alignment.rs, mod.rs, types/grid_item.rs}` 全链路升级为双物理轴方向 `axis_dirs: InBothAbsAxis<Direction>`：支持 `vertical-rl` / `vertical-lr` / `sideways-lr` 与 `direction: ltr/rtl` 的行列双向镜像与反向轴多轨稀疏游标、先 CSS inline（物理 Y）后 CSS block（物理 X）的轨道 sizing 与级联重跑、跨书写模式 `self-start`/`self-end`、垂直容器百分比 padding/border/margin 基数（取内联高度）、abspos 行/列线双向镜像，以及写回 CSSOM `set_grid_track_sizes` 时的逻辑轴转置与顺序还原。
- **`crates/verve-layout`**：
  - 引入 `GridContext::{None, Horizontal, Vertical}` 隔离 `LayoutCache`（`props.rs`、`cache.rs`、`tree.rs`、`flow.rs`、`incremental*.rs`）；
  - `props/taffy_style.rs` 与 `grid.rs` 在垂直网格容器与子项上完成轨道/线名/`grid-template-areas`/gap/`grid-auto-flow`/对齐轴转置（含垂直 `justify-*` 中 `left`/`right` 归并为 `start`，`subgrid` 按物理轴映射兼容正交子网格）；
  - `props.rs` 新增 `WRITING_VERTICAL_RL` 标志位，`atoms.rs::settle_inline_range` 对垂直 IFC 使用 `content_height`，`sizing.rs::grid_item_track_extent` 对齐垂直网格轨道轴。

### 3. CSS Text 4 `text-spacing-trim`（约 968 个 WPT 子测试）

- **OpenType `halt` / `vhal` 解析与双通道缓存（`crates/verve-layout` + `crates/verve-webview`）**：
  - `verve-layout/src/measure.rs` 与 `shaping.rs` 新增 `GlyphHalt` 与 `TextMeasurer::glyph_halt` 默认方法；
  - 新建 `crates/verve-webview/src/ot_halt.rs`：零依赖解析 `head`/`hhea`/`hmtx`/`vhea`/`vmtx`、`GPOS` SinglePos（LookupType 1 Format 1/2 及 Noto Sans CJK 等大字体使用的 LookupType 9 Extension Positioning）与 `GSUB` SingleSubst 回退（LookupType 1 及 LookupType 7 Extension Substitution）；
  - `crates/verve-webview/src/glyph_raster.rs` 复用 DirectWrite `IDWriteFontFace::TryGetFontTable`（含动态 CJK fallback 字体解析与 RAII 表释放），接入 `text_measurer.rs` 按 `FontId` 缓存 Web Fonts 与系统字体 `halt`/`vhal` 表。
- **行内排版修剪引擎（`crates/verve-layout/src/inline/`）**：
  - `style.rs` 新增 1 字节 `TextSpacingTrim::{Normal, SpaceAll, SpaceFirst, TrimStart, TrimBoth, TrimAll}`；
  - 新建 `spacing_trim.rs` 并接入 `ifc.rs`、`lines.rs`、`finish.rs`：纯 ASCII 或无 CJK 标点段落通过 `Ifc::has_cjk_punct` 零开销短路；按 `>= 0.85em` 全宽门禁过滤比例弯引号与非全宽字形；完整实现 CSS Text 4 §8.2 的段内相邻对（`Open + Open`、`Colon/MiddleDot + Open`、`Close + Close/MiddleDot/Open`）、跨零宽 `<span>` 穿透与非零边盒阻断、行首规则（段首/`<br>` 强制换行 vs 软换行续行）、行尾规则（`trim-both`/`trim-all` 无条件修剪与 `normal`/`space-first`/`trim-start` 防换行挤入半宽）、`min_content`/`max_content` 同步缩减，以及 `finish.rs` 的字形替换、墨迹偏移与显式逻辑 `FragmentExtras::stops`。

### 本轮验证与性能复测

- `rustfmt --edition 2024`（本次修改/新增文件）与 `git diff --check -- patches/taffy crates/verve-dom crates/verve-layout crates/verve-webview`：通过；全部修改/新增的 workspace 文件均 `<= 1,500` 行。
- `cargo test --locked -p verve-layout --lib`：**131 passed，0 failed**（含 `Ifc <= 144 B`、`TextStyle <= 128 B`、`PackedGlyph == 8 B` 等全部内存体积断言）。
- `cargo test --locked -p verve-layout --test css_features`：**22 passed，0 failed**（新增 `grid_first_and_last_baseline_alignment_and_isolation`、`grid_vertical_writing_modes_track_transpose_and_placement`、`text_spacing_trim_modes_pairs_spans_and_line_edges`）。
- `cargo test --locked -p verve-webview --lib ot_halt`：**2 passed，0 failed**（合成 SFNT `GPOS` LookupType 9 Extension 与 `GSUB` + `hmtx` 单元测试）。
- `pwsh -File scripts/test.ps1 dom css`：**211 passed，0 failed，5 ignored**。
- Release 性能复测（`cargo test --locked --release -p verve-dom --test css perf_cd_bench -- --ignored --nocapture --test-threads=1`，Windows x64）：
  - `bench_c1_revert_2000_rows`：**1.15 ms**；`bench_c1_sibling_cards`：**1.95 ms**。
  - `bench_c2_dom_bindings_hot_paths`：`el.style` **5.06 ms**、`classList` **4.81 ms**、`getElementById` **5.01 ms**、`querySelector` **1.95 ms**（与前两轮基线处于同一量级，无性能回归）。
- 待复跑说明：执行全量 `scripts/test.ps1 layout`、`scripts/test.ps1 webview`、Obsidian 级联基准与 `verve-wpt` 子集比对时，工作区并行修改中的 `boa/core/builtins`（与本次 CSS/Layout 改动无关）正处于临时未编译状态，待并行修改稳定后可一键复跑上述全量门禁与 WPT 子集比对。

## 下一步候选

1. 补齐 `if()` 长尾（约 54 个子测试）：条件里的循环检测、`inherit` / `unset` 比较、注册类型（`@property`）比较、`attr()` 安全与 `else` 分支语法校验。
2. `calc-mix()` 与 `random()`（约 182 + 417 个子测试）：前者可先在数学求值中折叠，后者需要按元素缓存的随机值语义。
3. 待工作区 `boa_builtins` 并行修改稳定后，对本轮三项特性补跑 `scripts/test.ps1 layout`、`scripts/test.ps1 webview` 与 `verve-wpt`（`css-grid` 基线/垂直书写模式及 `css-text/text-spacing-trim`）实测通过率并回填精确 WPT 增量。
