# Verve Browser 快速反馈与报告解读

从 0.2.4 起，标准版 `verve-browser` 默认打开 Rune 窗口。遇到卡顿或
**This tab stopped unexpectedly**，**先在出问题的标签页复制报告，再重新加载**。
浏览器会在打开网页时开始记录，复现问题前无需打开控制台。

## 直接从标签页取报告

1. 保持出问题的标签页处于选中状态。按 **Ctrl+Shift+P**，macOS 按 **⇧⌘P**。
   也可以点侧栏的 **Library → Copy Feedback Report**，或在命令栏里输入
   `>feedback` 并选择这条命令。
2. 将剪贴板中的文本粘贴到编辑器。第一行是 `Verve Browser feedback v1`。
   如需继续观察，按 **F12**（macOS 可按 **⌥⌘I**）打开 **Performance**（窄面板显示 **Perf**）。
   **Refresh** 更新快照并保留网页当前状态，**Copy report** 复制报告。
3. 检查内容后再分享。附上刚才的操作、预期结果、实际现象和大致等待时长。
   如果是公开页面且你愿意分享，可以另附去掉私人参数的网址。

报告由浏览器窗口根据已有记录生成，不需要等待网页响应。渲染进程异常退出时，
恢复页保留原文档的报告。新导航或重新加载会开始新一轮记录。
如果整个浏览器窗口也已退出，快捷键无法取回上一轮数据。

报告只在本地生成，Verve 不自动上传。它包含版本、操作系统、架构、视口和缩放信息，
可能包含渲染进程编号、错误码和退出码。它省略网址、标题、网页正文、输入内容、
Cookie、文件路径和控制台文本。请勿把登录凭据或私人内容另行贴进反馈。

## 怎样判断先查哪里

`backend` 标明运行模式。默认窗口显示 `rune`，命令行检查显示 `check`。
使用 `--console`、`--control` 或 `--control-file` 启动图形界面时会进入 GPUI 诊断模式。
对比性能时请使用相同的运行模式。

再看 `state`。若为 `renderer_exited`，先读退出信息。若页面仍在运行，
间隔几秒再取一份，比较同一标签页、同一 `generation` 的两份快照。
时间字段以毫秒为单位。`n/a` 表示没有对应的观测值。

| 现象 | 优先检查 | 如何理解 |
| --- | --- | --- |
| 打开后一直等 | `commit_ms`、`dom_content_loaded_ms`、`load_ms`、`load_error` | 前三项从本次导航起算，分别记录宿主观察到文档提交、DOM 就绪和加载结束的时刻。`navigation_ms` 是快照时的文档年龄，包含载入后的停留时间。 |
| 已加载但画面不动 | `frames_received`、`first_frame_ms`、`last_frame_ago_ms` | 宿主收到页面帧时计数。首帧可能还没有文字，也不保证已经显示到屏幕上。静态页面可以很久没有新帧。 |
| 动画或滚动不连贯 | `requested_intervals`、`max_interval_ms` | 统计可见页面上一次请求了下一帧时，两次收帧之间的间隔。最大间隔是本次导航的峰值，不能直接换算成平均帧率。 |
| 点击、键入或滚轮后迟迟没反应 | `input_to_frame` 下的 `samples`、`last_ms`、`max_ms`、`pending_ms` | 从宿主发出主文档输入到收到已处理该序号的页面帧。连续输入可能合并。若 `pending_ms` 还在增长，检查作业队列和已完成的慢阶段。 |
| 怀疑渲染进程积压 | `jobs_enqueued`、`jobs_applied`、`jobs_pending`、`jobs_in_flight` | 对照两次快照，看已处理序号是否推进、排队与在途作业是否持续增加。某一刻队列非空也可能只是正常工作。 |

### 慢阶段

`completed_slow_phases` 汇总已完成、耗时至少 50 毫秒且宿主已收到的阶段。
`longest` 和 `peak_ms` 标出峰值所在阶段及其时长。每一行的 `count` 是观测次数，
`max_ms` 是峰值，`last_ms` 是最近一次耗时，`received_ago_ms` 是距收到最近一次记录的时间。

| 阶段 | 对应工作 |
| --- | --- |
| `js::timers_and_microtasks` | 定时器、Worker 和微任务 |
| `dom::pump_loads` | 文档加载处理，包括响应处理、脚本编译与执行 |
| `dom::frame_or_animation` | 动画帧、动画回调和相关观察器 |
| `dom::input_dispatch` | 输入事件分发及网页处理函数 |
| `browser::layout` | 样式、排版及相关布局更新 |
| `browser::media` | 媒体解码和播放相关处理 |
| `browser::gc_sweep` | 垃圾回收和文档资源清理 |
| `browser::publish` | 准备并发布页面帧，同步图片和画布 |

例如，刚点击按钮后出现一次长等待，可以先看 `input_to_frame` 的最近一次耗时，
再看 `dom::input_dispatch` 或 `browser::layout` 是否刚收到新的慢阶段记录。
某阶段的历史峰值可能来自更早的一次操作。不同指标覆盖的时间可能重叠，不能直接相加。
尚未完成、退出前未送达或事件队列繁忙时省略的阶段可能缺失。
`none_observed` 只表示没有收到符合门槛的记录。此快照不含完整的调用栈或连续火焰图。

### 渲染进程退出

- `ipc_phase` 区分启动（`launch`）、握手（`handshake`）和已就绪（`ready`）。
  `ipc_source` 和 `ipc_error` 描述宿主最先发现异常的位置与错误类别。
  例如，接收时读到管道结束，仍需结合退出状态来判断进程发生了什么。
- `termination=observed` 表示宿主在请求终止前已取得进程状态。Windows 退出码用十六进制表示，
  Unix 平台还可能有 `signal`。若为 `host_requested`，当时宿主还没观察到进程自行退出。
  `unknown` 或 `unavailable` 表示缺少可靠的数值，不能据此断定内存不足或特定代码崩溃。
- 本地渲染的内置页没有独立渲染进程的通信记录。读取队列时若锁正忙，报告可能显示
  `queue=unavailable` 或 `inbox=unavailable`，以便窗口立即返回报告。

## 在命令行重新访问

命令行适合复测公开页面。它会新建内存会话，不读取当前窗口的登录状态。
登录后可见的页面可能在此处返回登录页或缺页提示。此时优先保留原标签页的反馈。
以下命令在同一个浏览器宿主中先后访问两次，按顺序把两份报告写进同一文件。
请选用新的输出文件名，避免覆盖原报告。

Windows PowerShell，在解压目录中运行

```powershell
.\verve-browser.exe --check "https://example.org/" --feedback --web-fonts --repeat-once > feedback.txt
```

Linux，在解压目录中运行

```sh
./verve-browser --check 'https://example.org/' --feedback --web-fonts --repeat-once > feedback.txt
```

macOS，在包含应用的目录中运行

```sh
"./Verve Browser.app/Contents/MacOS/verve-browser" --check 'https://example.org/' --feedback --web-fonts --repeat-once > feedback.txt
```

去掉 `--repeat-once` 只访问一次。去掉 `> feedback.txt` 可直接查看标准输出。
分享时只选取报告文本，保留标准错误和原始计时日志在本机。
`--timings` 提供另一套详细日志，可能包含网址和标题，请勿直接公开。
