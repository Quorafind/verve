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

## 下一步候选

1. 补齐 `if()` 长尾（约 54 个子测试）：条件里的循环检测、`inherit` / `unset` 比较、注册类型（`@property`）比较、`attr()` 安全与 `else` 分支语法校验。
2. CSS Grid 基线对齐（约 413 个子测试）：`align-items: baseline` 在行内的最终对齐目前按 start 处理。
3. Grid 垂直书写模式（约 280 个子测试）：`vertical-rl` / `vertical-lr` 下行列与对齐轴尚未转置。
4. `text-spacing-trim`（约 968 个子测试）：需要按字体 `halt`/`vhal` 半宽字形与行首行尾规则调整字符前进宽度。
5. `calc-mix()` 与 `random()`（约 182 + 417 个子测试）：前者可先在数学求值中折叠，后者需要按元素缓存的随机值语义。
