# Verve Browser performance

[English](#english) · [简体中文](#简体中文) · [README](README.md) · [中文 README](README.zh-CN.md)

## English

### GitHub homepage on Windows x64

On December 31, 2026, we compared local benchmark builds of [0.2.3](https://github.com/Quorafind/verve/commit/a6b5a82512f9ef86e858079b9ae0e46d6b7d2ce3)
and [0.2.4](https://github.com/Quorafind/verve/commit/46006cd61ab0b2aa7a3a742a0e96450d7e485459).
Median load times differed by 28 ms on the first visit and 24 ms on the repeat visit.
Both gaps were smaller than the variation between runs. Three rounds provide little evidence of a change in speed.

| Elapsed time from navigation | 0.2.3 first | 0.2.4 first | 0.2.3 repeat | 0.2.4 repeat |
|---|---:|---:|---:|---:|
| Document commit | 928 ms | 900 ms | 459 ms | 451 ms |
| First text in the display list | 2,466 ms | 2,414 ms | 890 ms | 872 ms |
| Load complete | 4,569 ms | 4,541 ms | 1,867 ms | 1,843 ms |
| Load times by round (ms) | 5,058 / 4,420 / 4,569 | 4,541 / 4,854 / 4,524 | 1,734 / 1,943 / 1,867 | 2,043 / 1,832 / 1,843 |

Each round started a new host and loaded the public, signed-out [GitHub homepage](https://github.com/)
twice at 1280 × 800, with web fonts and default motion. We counted three processes per round,
one host plus a separate renderer per visit. Median peak committed memory for the whole process tree
was 490.09 MiB in 0.2.3 and 494.00 MiB in 0.2.4. This measures committed memory, which can differ from resident memory.

The benchmark runs `--check` with JIT enabled and builds `verve-dom`, `verve-layout` and
`verve-webview` at `opt-level=3`. These figures describe the headless benchmark builds.
The benchmark does not time opening the Rune window, screen presentation or the packaged app.

### Offline DOM and CSS

Both runs passed **13/13** comparisons against a full recomputation on the same saved page.
The layout benchmark executable was identical in the two runs. Timing differences here illustrate
run-to-run variation. Each timed scenario had 2 warm-up steps and 32 measured steps.

| Median per step | 0.2.3 run | 0.2.4 run |
|---|---:|---:|
| Change width | 8.11 ms | 7.98 ms |
| Change height | 2.20 ms | 2.26 ms |
| Change both dimensions | 8.29 ms | 8.24 ms |
| Cross a global breakpoint | 17.47 ms | 15.86 ms |
| Toggle a class | 0.18 ms | 0.18 ms |
| Paint-only change | 0.84 ms | 0.85 ms |
| Change element geometry | 2.00 ms | 1.99 ms |

### Historical measurements for Browser 0.2.0

The [0.2.0 results](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/CHANGELOG.md) used Windows x64, a Ryzen 9 7950X, JIT v2 and per-document
renderer processes. The release binaries used `opt-level="s"`. The different build settings and
live page content limit comparisons with the newer benchmark above.

| Workload | Result |
|---|---|
| GPUI and standalone Rune executables | 54.74 MiB and 77.88 MiB respectively |
| Minimal headless kernel, `small` profile | 18.20 MiB (7.10 MiB ZIP), or 20.15 MiB (7.98 MiB ZIP) with PNG output |
| GitHub first visit, median of 3 | Commit 1,087 ms, first text 2,637 ms, load 5,554 ms. The paired `opt-level=3` run loaded in 4,730 ms. |
| GitHub revisit in the same host | Commit 333 ms, first text 832 ms, load 1,984 ms. The paired `opt-level=3` run loaded in 1,718 ms. |
| Process-tree peak commit | Median 518.62 MiB across the two visits per round |
| Offline GitHub DOM and CSS | 13/13 checks passed with no full-tree rebuilds. Width 11.16 ms, height 2.80 ms, breakpoint 20.74 ms, class toggle 0.23 ms. |
| Four-tab GPUI window, separate renderers vs one process | Idle commit fell by 23–33 MiB and peak commit by 29–44 MiB. Startup and revisits used more CPU. |
| Offline framework updates with Boa T2, paired AB/BA runs | React took 34.5% less time (140.31 → 91.86 ms), hydration 19.7–34.8% less and Vue 7.6–9.1% less. The changes covered `for...in`, strict read-only `arguments` and `hasOwnProperty`. |

See [how to repeat the measurements](#reproduction-复测方法) below.

## 简体中文

### Windows x64 上的 GitHub 首页

2026 年 12 月 31 日，我们在同一台机器上对比了 [0.2.3](https://github.com/Quorafind/verve/commit/a6b5a82512f9ef86e858079b9ae0e46d6b7d2ce3)
和 [0.2.4](https://github.com/Quorafind/verve/commit/46006cd61ab0b2aa7a3a742a0e96450d7e485459)
的本地基准构建。首次加载完成时间的中位数相差 28 毫秒，复访相差 24 毫秒。
两者都小于每轮测量之间的波动，三轮结果不足以说明速度有明显变化。

| 从导航开始计时 | 0.2.3 首访 | 0.2.4 首访 | 0.2.3 复访 | 0.2.4 复访 |
|---|---:|---:|---:|---:|
| 文档提交 | 928 ms | 900 ms | 459 ms | 451 ms |
| 绘制列表出现首段文字 | 2,466 ms | 2,414 ms | 890 ms | 872 ms |
| 加载完成 | 4,569 ms | 4,541 ms | 1,867 ms | 1,843 ms |
| 三轮加载完成时间（毫秒） | 5,058 / 4,420 / 4,569 | 4,541 / 4,854 / 4,524 | 1,734 / 1,943 / 1,867 | 2,043 / 1,832 / 1,843 |

每轮新建一个宿主进程，连续两次访问未登录的 [GitHub 公开首页](https://github.com/)，
视口为 1280 × 800，启用网页字体并保留默认动效。每轮共观测到 3 个进程，包含一个宿主和每次访问各自的渲染进程。
两次访问合计的进程树峰值提交量中位数分别为 490.09 MiB 和 494.00 MiB。提交量与实际驻留内存的统计口径不同。

基准使用启用 JIT 的 `--check` 无窗口模式，`verve-dom`、`verve-layout` 和 `verve-webview`
采用 `opt-level=3`。以上数据只反映基准构建的加载过程，不涵盖 Rune 窗口启动、实际画面上屏或正式安装包启动耗时。

### 离线 DOM 与 CSS

两次测试使用同一份离线样本和完全相同的布局基准程序，均通过 **13/13** 组全量重算对照。
下表可用来观察重复测量间的波动。每个计时场景预热 2 步，测量 32 步。

| 每步耗时中位数 | 0.2.3 测量轮次 | 0.2.4 测量轮次 |
|---|---:|---:|
| 改宽 | 8.11 ms | 7.98 ms |
| 改高 | 2.20 ms | 2.26 ms |
| 宽高同变 | 8.29 ms | 8.24 ms |
| 跨全局断点 | 17.47 ms | 15.86 ms |
| 切换类名 | 0.18 ms | 0.18 ms |
| 仅改外观 | 0.84 ms | 0.85 ms |
| 改变元素尺寸 | 2.00 ms | 1.99 ms |

### Browser 0.2.0 历史数据

[0.2.0 的测试](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/CHANGELOG.md)使用 Windows x64、Ryzen 9 7950X、JIT v2 和独立文档渲染进程。
发行版使用 `opt-level="s"`。编译参数和在线页面内容与上面的基准有差异，跨版本比较时需分开看。

| 测试项目 | 实测结果 |
|---|---|
| GPUI 与独立 Rune 可执行文件 | 分别为 54.74 MiB 和 77.88 MiB |
| 最小无窗口内核，`small` 配置 | 18.20 MiB（ZIP 7.10 MiB），启用 PNG 输出后为 20.15 MiB（ZIP 7.98 MiB） |
| GitHub 首页首访，三轮中位数 | 提交 1,087 ms，首段文字 2,637 ms，加载完成 5,554 ms。配对测试的 `opt-level=3` 版本为 4,730 ms。 |
| GitHub 首页同进程复访 | 提交 333 ms，首段文字 832 ms，加载完成 1,984 ms。配对测试的 `opt-level=3` 版本为 1,718 ms。 |
| 进程树峰值提交量 | 每轮覆盖两次访问，中位数为 518.62 MiB |
| GitHub 离线 DOM 与 CSS | 全量对照通过 13/13 组，整树重建 0 次。改宽 11.16 ms，改高 2.80 ms，跨断点 20.74 ms，切换类名 0.23 ms。 |
| 四标签 GPUI 窗口，独立进程对比单进程 | 静置提交量减少 23–33 MiB，峰值提交量减少 29–44 MiB。启动和复访会消耗更多 CPU。 |
| Boa T2 离线框架更新，AB/BA 配对测试 | React 耗时减少 34.5%（140.31 → 91.86 ms），水合减少 19.7%–34.8%，Vue 减少 7.6%–9.1%。优化涉及 `for...in`、严格模式只读 `arguments` 和 `hasOwnProperty`。 |

## Reproduction 复测方法

Run the first command on the baseline revision and the second on the candidate revision.
Share the same benchmark data directory and fixture. Give each run a fresh label.

分别在基线和候选版本的仓库根目录执行对应命令。两次运行共用同一份数据目录和离线样本，每次使用新标签。

```sh
python -B scripts/browser-bench/github_home.py --renderer-process --process-stats --rounds 3 --label browser-before
python -B scripts/browser-bench/github_home.py --renderer-process --process-stats --rounds 3 --label browser-after --baseline browser-before
```

Fixture / 离线样本 SHA-256 `efe3f5c12490d1baca88b1b0c75d9414a0653fa9f0a6a464720df01475d70dbc`.

[Benchmark guide](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/scripts/browser-bench/README.md) · [Page loading](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/browser-performance.md) · [网页加载指南](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/browser-performance.zh-CN.md) · [进程隔离实测](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/renderer-process-performance.zh-CN.md) · [Framework tests](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/scripts/browser-bench/frameworks/README.md)
