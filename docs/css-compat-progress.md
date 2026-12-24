# CSS 兼容进度

更新时间：2026-12-25

## 当前基线

- `verve-browser` 已发布 `v0.1.4`，发布标签为 `browser-v0.1.4`。
- 上一批 CSS 兼容改动已合入 `main`，覆盖 `verve-dom`、`verve-layout` 和 patched Taffy。
- 公开记录的 WPT CSS 覆盖率基线为 17 个核心 CSS 规范 **72,145/89,849（80.3%）**。

## 本轮完成：Box Alignment 安全对齐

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

## 下一步候选

1. 用同一套 WPT 结果集重新跑 CSS 覆盖率，确认 Box Alignment 相关失败项减少且没有负向变化。
2. 继续处理 Taffy 中已明确标注的 Grid baseline 对齐缺口。
3. 评估 `visibility: collapse` 的 Flexbox strut 语义，补齐布局与回归测试后再纳入下一批。
