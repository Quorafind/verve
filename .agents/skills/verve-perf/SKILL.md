---
name: verve-perf
description: 在 Verve 仓库定位浏览器慢、首屏白屏、首访和复访差距、动画卡顿或 Chrome 更快的原因。用 Verve Console 采样、火焰图、同机 Chrome 和固定样本验证 CSS 预加载、React DOM、Vue、JS、TypeScript 产物、Map、同步布局、GC 和 WebGL。适合性能定位、优化前后复测和回退调查。纯功能开发、网页设计或一般 GitHub 使用问题无需调用。
---

# Verve 性能定位

先说清用户在等哪个画面或操作。**第一条证据是这段等待的起止时间。** 找出哪个环节阻止下一步，再决定改哪里。

## 选一条最短路径

- 只问「卡在哪几秒」时，先采一对首访和复访，看时间线和完整栈。已有可信的两版产物时可以直接用它们。
- 问「改了快多少」时，改动前后分别保留 Release 与离线结果，再交错运行无采样计时。需要原因时再采栈。
- 问「为什么 Chrome 快」时，先对齐页面内容、网络条件与完成点，再用相同本地输入拆分脚本和布局。读 [Chrome 对照](references/chrome.md)。
- 找到某段较慢后，读 [定位手册](references/diagnose.md) 对应分支。要拆栈、排查退优化或验证长帧时，读 [采样与干预](references/instrument.md)。

从仓库根目录执行。先看当前 [复测说明](../../../scripts/browser-bench/README.md) 和项目指令。每轮浏览器性能复测都保留未登录的 GitHub 公开首页、同一份本地样本和本轮专项。如果暂时无法联网，先运行带 `--offline` 的仓库基准，并标明线上两次访问均缺失。切勿拿登录资料、私有浏览器配置或访问令牌做对照。

## 1. 建立能复查的基线

PowerShell 示例使用 Python 3.10+，脚本只依赖标准库。每次换一个新标识。若工程已提供两套独立产物，跳过重编，核实配置和指纹。

```powershell
$skill = '.agents/skills/verve-perf/scripts'
$run = 'perf-' + (Get-Date -Format 'yyyyMMdd-HHmmss')
$dir = "target/browser-bench/$run"
python -B scripts/browser-bench/github_home.py --extended --target-dir "$dir/a" --label "$run-a"
```

等待上一步完成并核对 `target/browser-bench/github-home/runs/<标签>/summary.json`。改代码前冻结产物、源码差异和输入摘要。不要让其他任务覆盖产物。用 `--no-build` 复用时，`--target-dir` 指向含 release 的父目录，`--extended` 需要两个布局示例。整体构建不计入性能数据。

## 2. 两次导航和一张可读的火焰图

```powershell
python -B -X utf8 "$skill/capture.py" --release "$dir/a/release" --out "$dir/trace-a"
```

采集器从同目录启动 verve-console 和 verve-browser，访问公开首页两次。保持默认动效、网页字体、1280 × 800 视口、26 秒单次时限及 load 后 6.5 秒观察。JS 采样开关仅传给子进程。需要单次无采样自检时使用新目录并加 `--timing`。

先看 `triage.md`。它列出两次访问的最长完整阶段、渲染更新覆盖、缺失标记与下一项检查。它不把固定观察尾段算作白屏，也不会从 JS 样本猜出一段时间的全部原因。再核对原始记录。

1. `summary.json` 中的两次访问各自看 commit、首段文字、load、大字、门限原因、资源计数、错误和回调。核对 `repeat.png`，检查完整观察时长和沙箱状态。
2. `phases.json` 从 `timeline.json` 的真实标记切段。查看最长的一段内渲染更新、每次峰值、重算节点数和全量次数。缺少大字就记缺失。
3. `github.speedscope.json` 在本地 Speedscope 打开，分别看首访、复访。先看叶子自身，再向下查父调用。标准版是两份全程聚合栈，横向宽度代表采样权重，不保留先后次序。需要分段栈时按 [采样步骤](references/instrument.md) 另取累计快照。
4. `timing.log` 核对强制读取、累计工作量和计时账户。`console.txt` 用于查错误及停顿。原始日志与页面内容仅留本地，外发前检查路径、URL 参数、标识和栈名。

采样命令要求 devtools 与诊断功能、两次同进程顶层页面。若多进程或页面数不同，保留输出，按真实页面标识核对归属后再用 stacks.py，勿按文件修改时间分配。

要核算 load 前的微任务、编译、样式与布局，先按[分段计时方法](references/instrument.md)获取带累计账户的独立跟踪，再使用 `scripts/accounts.py`。普通时间线没有这些累计值。对 `--timings` 的缓存结论先核实[会话与磁盘策略](references/diagnose.md)。

## 3. 缩小原因、改动、复测

每个假设写一个可推翻的预期，例如「如果跨域握手占主因，同进程热连接时这一段应该缩短」。设计只改变一个条件的对照，先留下失败用例，再改底层共享路径。不能通过降低帧率、关闭动效、改变保护时间、跳过同步读取、绕过权限或按站点特判来取得好成绩。

```powershell
python -B scripts/browser-bench/github_home.py --extended --target-dir "$dir/b" --label "$run-b" --baseline "$run-a"
python -B -X utf8 "$skill/paired.py" --before "$dir/a/release" --after "$dir/b/release" --pairs 6 --out "$dir/paired"
python -B -X utf8 "$skill/capture.py" --release "$dir/b/release" --out "$dir/trace-b"
```

按 A/B、B/A 轮换。每个浏览器进程算一个样本，首访和复访分开。读 `paired/paired.json` 的 `visits`。a、b 是两个中位数，paired_delta 是逐对 B 减 A 后的中位数，lower 是 B 更小的对数。单位依字段而定。先查 missing_a、missing_b 和 n。检查负载、错误和资源差异，再判断是否补测。相邻轮并不保证独立。单轮、少数极值和仅有采样的数据不足以证明稳定收益。

例如复访更早出现文字，样式耗时却增加时，先看每对 `style_full_passes` 和 `style_full_visited`。若额外的一次全量重算总是多访问近似数量的节点，回到时间线查第一帧前后哪些非阻塞样式分批应用。再查 `style_incremental_visited`，避免只盯全量次数。

## 4. 交付定位结论

- 说明哪两个时间点之间最慢、哪条证据解释了其中多少时间、仍有哪些未解释部分。
- 列出基线与候选的首访、复访中位数、成对差、有效对数与波动。明确诊断图选的是哪一轮。
- 给出固定样本、专项校验、默认动效和错误结果。指出回退、未验证平台及未采用的尝试。
- 保留命令、构建和样本哈希、结果文件及可复查的调用栈。跨线程时间、内嵌计时和 JS 样本不能直接加总。

脚本自检可用 `python -B -m unittest discover -s .agents/skills/verve-perf/scripts`。依照项目指令，后台单元测试进程设最长 59 秒。
