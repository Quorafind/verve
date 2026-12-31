# Verve Electron performance

[English](#english) · [简体中文](#简体中文) · [README](README.md) · [中文 README](README.zh-CN.md)

## English

These Windows x64 results come from the [historical README](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/README.md). Only the **50.89 MiB** executable was measured for `39.2.0-verve.5`, which enabled a separate renderer process per document by default. The remaining Verve figures cover earlier in-process renderer threads (Rust 1.95). No measurements here cover `39.2.0-verve.8`.

### Runtime size and application benchmarks

| Metric | Verve Electron | Electron 39.8.10 | Comparison |
|---|---:|---:|---|
| Runtime on disk | 50.89 MiB (.5) / 44.79 MiB (v2 threads) | 325.63 MiB (74 files) | Electron occupied 6.4× / 7.3× as much space |
| Obsidian 1.9.14, whole application | 65.80 MiB | 353.06 MiB | −81.4% (5.4× ratio) |
| Obsidian launch to note ready, median of 5 | 561 ms (best 545 ms) | 668 ms | −16.0% |
| Obsidian idle working set | 249.6 MiB | 436.9 MiB | −43% |
| Single-window `ipcRenderer.invoke`, empty payload, p50 | 0.070 ms | ~0.1 ms | Verve used in-process IPC |
| Scrolling 2,000 rows over 5 s | 60 fps, 0 dropped | 60 fps, 0 dropped | Both presented 300 frames |

The [changelog](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/CHANGELOG.md) records 53,358,080 bytes for the .5 executable. Its earlier .1 entry lists a different Obsidian package size (65.2 vs 353.1 MiB). The table retains the README numbers. The records do not explain the difference.

### Launch to ready by application

| Application | Verve (threads) | Electron 39.8.10 | Time comparison |
|---|---:|---:|---:|
| Minimal launcher (`src.asar`) | 95 ms | 446 ms | 4.7× |
| Quick Start (`quick-start.asar`) | 365 ms | 504 ms | −27.6% |
| React + Vite SPA (`react-vite.asar`) | 367 ms | 532 ms | −31.0% |
| CJK, emoji, SVG and async I/O (`cjk-js-stress.asar`) | 378 ms | 542 ms | −30.3% |
| 2,000-row DOM list (`list2000.asar`) | 502 ms | 558 ms | −10.0% |

The first ratio is Electron time divided by Verve time. Percentages show the change in elapsed time relative to Electron. The original summary does not specify cache state or an identical ready event across all five apps.

### Repeating the tests

Follow the [measurement guide](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/docs/electron/perf.md#reproducing) with a release build and unpacked Electron 39.8.10 on an idle machine. Run `ipc.ps1` and `scroll.ps1` separately for each runtime. For Obsidian, use [the P46 procedure](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/docs/electron/perf.md#p46-where-obsidians-start-up-goes) and `obsidian-start.ps1` on a copy. Record the build, renderer mode and ready event. The [early P02 baseline](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/docs/electron/perf-baseline.md#2-app-startup-to-a-window) timed different events on each runtime and cannot validate the five launch times above.

## 简体中文

以下 Windows x64 数据来自[历史 README](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/README.zh-CN.md)。其中只有 **50.89 MiB** 是 `39.2.0-verve.5` 的可执行文件体积。该版默认每个文档使用独立渲染进程。其余 Verve 数据来自早期进程内渲染线程模式（Rust 1.95）。这里没有 `39.2.0-verve.8` 的实测结果。

### 运行时体积与应用实测

| 指标 | Verve Electron | Electron 39.8.10 | 对比 |
|---|---:|---:|---|
| 运行时磁盘占用 | 50.89 MiB（.5）/ 44.79 MiB（v2 线程版） | 325.63 MiB（74 个文件） | Electron 占用分别为 Verve 的 6.4 倍和 7.3 倍 |
| Obsidian 1.9.14 整包体积 | 65.80 MiB | 353.06 MiB | −81.4%（相差 5.4 倍） |
| Obsidian 启动到笔记就绪，5 轮中位数 | 561 ms（最快 545 ms） | 668 ms | −16.0% |
| Obsidian 空闲工作集 | 249.6 MiB | 436.9 MiB | −43% |
| 单窗口 `ipcRenderer.invoke` 空载往返延迟 p50 | 0.070 ms | 约 0.1 ms | Verve 使用进程内通信 |
| 2,000 行列表滚动 5 秒 | 60 fps，0 掉帧 | 60 fps，0 掉帧 | 均呈现 300 帧 |

[更新日志](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/CHANGELOG.md)记录的 .5 可执行文件体积为 53,358,080 字节。较早的 .1 条目给出的 Obsidian 整包体积为 65.2 MiB 和 353.1 MiB。上表保留 README 原值，现有记录未说明差异原因。

### 各应用从启动到就绪的耗时

| 应用 | Verve（线程版） | Electron 39.8.10 | 耗时对比 |
|---|---:|---:|---:|
| 极简启动器 (`src.asar`) | 95 ms | 446 ms | 4.7× |
| Quick Start (`quick-start.asar`) | 365 ms | 504 ms | −27.6% |
| React + Vite 单页应用 (`react-vite.asar`) | 367 ms | 532 ms | −31.0% |
| 中日韩文字、Emoji、SVG 与异步 I/O 压测 (`cjk-js-stress.asar`) | 378 ms | 542 ms | −30.3% |
| 2,000 行 DOM 列表 (`list2000.asar`) | 502 ms | 558 ms | −10.0% |

首行倍数为 Electron 耗时除以 Verve 耗时。百分比以 Electron 耗时为基准。原汇总未说明缓存状态，也未说明五款应用是否使用相同的就绪事件。

### 如何复测

按[测量指南](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/docs/electron/perf.md#reproducing)在空闲机器上准备 Verve 发布构建和解压后的 Electron 39.8.10，分别对两个运行时单独执行 `ipc.ps1` 和 `scroll.ps1`。测 Obsidian 时按 [P46 步骤](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/docs/electron/perf.md#p46-where-obsidians-start-up-goes)在副本上运行 `obsidian-start.ps1`。记录构建版本、渲染模式和就绪事件。[早期 P02 基线](https://github.com/Quorafind/verve/blob/f05a02e71230b5a30cd445d4bf3ddb99f93a8e14/docs/electron/perf-baseline.md#2-app-startup-to-a-window)在两个运行时采用了不同的计时终点，无法用来验证上表五款应用的启动耗时。
