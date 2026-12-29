# 用 GitHub 首页复测 Verve

每轮浏览器性能复测都包含 [GitHub 公开首页](https://github.com/)。它能同时触发复杂的 CSS 匹配、DOM 变更、字体加载和入场动画。滚动、视频、分屏和宿主窗口仍需各自的专项测试。

## 从仓库根目录开始

需要 Python 3.10 或更新版本、Rust 和 Verve 的正常构建环境。脚本只用 Python 标准库。

```powershell
python -B scripts/browser-bench/github_home.py
```

这条命令用锁定依赖构建 Release，默认开启独立渲染进程和 JIT，DOM、布局和 WebView 使用三级优化。然后顺序执行以下测试。

1. **联网首页**启动三个无头 Verve 进程。每个使用全新内存 Profile，按 1280 × 800 CSS 像素、系统文本和网页字体连续访问两次。采样延续到加载结束后 6.5 秒。记录文档提交、首段文字、加载结束、大字出现、微任务、样式、布局，以及 CSS、脚本和节点处理计数。保留每组重复访问的截图。
2. **离线缩放**使用同一份固定 HTML 和内联样式，分别改变宽度、高度、宽高，并在 740 和 975 CSS 像素间反复跨断点。校验时另跑七个尺寸，对照完整级联和新的布局引擎，检查绘制项、滚动信息与根节点。
3. **离线 DOM 变更**固定在 960 × 660。选择一个与视口相交、有布局且不在全透明祖先中的普通元素，切换类名、改变背景色和改变最小高度。每项都测试修改与还原，共六次完整对照。预热检查实际绘制变化和尺寸，目标不满足条件时报告失败。它不判断元素是否被其他元素遮挡。

七个计时场景各预热两步，再采样 32 步。每项单独计算中位数和 P95。完整校验与计时分进程运行。每个测试进程最多运行 59 秒，构建时间另计。

## 跨断点和位置变化

调整 CSS 匹配、继承、坐标或布局缓存时，在常规复测上加 `--extended`。这会额外构建 `position_bench`。额外两组测试可独立跟踪首次经过断点和仅移动一个元素的代价。

```powershell
python -B scripts/browser-bench/github_home.py --extended
```

- **视口扫描**用两份独立文档执行相同路线。先采时间，另开计数器采级联元素数，避免分析开销混入时间。另一个进程逐步对照完整级联和全新布局。覆盖 768、1012、1280 CSS 像素附近的首次和返回尺寸，另起页面直接在 740 与 975 之间往返。共 28 步，单步数据不能当成分位数。
- **单轴移动**使用包含 400 个无关兄弟元素的测试页。绝对定位、相对定位、`translate`、`transform: translate()`、SVG 图元的 x 和 y 共 10 组。每组先校验移动和复原，计时时预热 2 步再采 32 步。坐标变化仍要维护命中、滚动范围和显示列表。
- `sweep.out` 中 `full` 表示整页样式重算，`elements` 统计进入级联的元素，含共享命中。同步继承变量表时仍可访问更多节点。`layout_full` 和 `relayout_nodes` 分别表示是否完整布局及重排节点数。`positions.out` 的 `full` 指完整布局，节点数为中位数和 P95。计时的阶段与工作量均写入 `summary.json`。

如只需调试单项，可在完成构建后运行以下命令。去掉 `--verify` 可计时。请保留常规联网首页复测。

```powershell
$fixture = 'target/browser-bench/github-home/fixtures/github-home-v1.html.txt'
target/release/examples/viewport_bench.exe $fixture --sweep --verify
target/release/examples/position_bench.exe --verify

# 通过无头浏览器执行网页脚本，同帧移动三张卡片并立即读取几何和命中
cargo test --locked -p verve-browser --test check synchronous_geometry_reads
```

## 对比两次代码改动

```powershell
python -B scripts/browser-bench/github_home.py --label before
# 修改源码后重新构建并复测
python -B scripts/browser-bench/github_home.py --label after --baseline before
```

默认在 `target/browser-bench/github-home/runs/<名称>/` 新建结果目录。名称缺省时取 UTC 时间。显式名称不可复用。首次完成的测量可以直接作为下次的基线。

- 打开 `report.md` 查看每个联网样本、分组中位数、离线 P95 和基线差值。正数表示耗时增加。首段文字和可见大字取自绘制列表，不等于物理上屏、FCP 或 LCP。
- `summary.json` 保存原始指标、测试条件、二进制文件和离线片段的 SHA-256。每个阶段另留标准输出和错误日志。联网检查要求公开首页地址、GitHub 标题、非空绘制和完整的两轮时序。大字未出现会标记为缺失，受影响的中位数不参与比较。
- 省略 `--baseline` 时，联网复测寻找最近成功且动效偏好、渲染进程模式都相同的完整运行。显式指定名称可跨模式对照，旧报告未记录的模式会标为未知。单独离线复测可使用最近一次成功的离线或完整运行。遇到失败、缺字段或损坏的历史报告会继续向前查找。未完成的测量返回非零状态，已取得的数据仍留在磁盘上。
- 平台或架构不同会停用差值。样本指纹改变时停用离线差值，变更目标不同则只停用三项 DOM 变更的差值。资源数量有变化时单独提醒。统计相同也不能证明线上内容没有改变。
- 比较时尽量使用同一台机器，避开并行编译和其他高负载工作。先看离线结果和工作量，再核对实网的单次分布、截图和阶段耗时。不要把某次网络抖动当成引擎回退。引擎问题需要修复对应底层模块，再用同一入口复测。

## 固定样本和隐私

第一次运行需要访问公开首页及其静态 CSS。采集器只请求 `https://github.com/` 和 `https://github.githubassets.com/assets/` 下匹配的 CSS 文件，直接使用 HTTPS，不读取登录资料、Cookie 或代理凭据。按地址复用下载结果，按原顺序保留重复样式节点。移除网站脚本、外部资源和表单目标。网页原文不纳入源码仓库。

离线片段保存在 `fixtures/github-home-v1.html.txt`。后续运行直接复用。它仅供基准程序通过 `innerHTML` 设置内容，不要把它当作可安全打开的网页。离线测试不导航、不运行网站脚本，使用无头文字测量器。真实浏览器还会处理网页脚本、字体、容器测量反馈、GPU 和系统合成。

- 用 `--data-dir <目录>` 单独保存样本和各轮报告。长期对比建议选择独立于 Cargo 构建目录的位置，两次运行使用相同目录。
- 如果需要采集新版首页，用新的 `--data-dir` 建立一条新的基线。也可用 `--fixture <路径>` 指定已有的可信内联 HTML。更换样本后需用同一新样本重测对照版本。
- `--offline` 仅执行离线部分，不采集样本，构建也禁止联网。缺少样本时会明确失败。离线结果不能代替完整的 GitHub 复测。
- `--no-build` 使用现有 Release 程序。使用前确认浏览器和所选基准程序均来自同一版代码。`--target-dir` 可指定 Cargo 产物根目录。
- `--rounds 1` 适合快速排查。`--reduce-motion` 用于单独比较网站的低动效路径，仍需保留默认动效的正式结果。

## 独立渲染进程

在 Windows 10 或更高版本上用同一份离线样本比较两个版本。日常调优两边都使用默认的独立渲染进程，保留两版产物。为每组换一个新标签，避免覆盖结果。

```powershell
python -B scripts/browser-bench/github_home.py --process-samples --label before-sampled --target-dir target/desktop-before
# 修改源码后再运行以下命令
python -B scripts/browser-bench/github_home.py --process-samples --label after-sampled --baseline before-sampled --target-dir target/desktop-after
python -B scripts/browser-bench/renderer_budget.py --github-pair before-sampled after-sampled --all
python -B scripts/browser-bench/renderer_table.py --baseline-renderer-process --baseline target/desktop-before/release/verve-browser.exe --browser target/desktop-after/release/verve-browser.exe --scenario github-inline --rounds 3 --label inline-pair
python -B scripts/browser-bench/renderer_budget.py inline-pair --all
```

`renderer_table.py` 和 Rune 的 `renderer_workload.py` 比较两个独立渲染版本时加 `--baseline-renderer-process`，两版都按独立模式核验。省略该参数时，对照程序必须为单进程。预算报告从测量记录读取模式。

仅在需要测隔离本身的成本时，固定源码和其他编译配置，显式构建单进程对照。

```powershell
python -B scripts/browser-bench/github_home.py --single-process --process-stats --label local --target-dir target/desktop-local
python -B scripts/browser-bench/github_home.py --renderer-process --process-stats --label isolated --baseline local --target-dir target/desktop-isolated
```

`--renderer-process` 显式选择默认模式。`--no-build` 复用已有单进程程序时也要指定 `--single-process`。加上 `--process-stats` 或 `--process-samples` 才会核验整组累计进程数。单进程版必须为 1，独立版两访合计必须为 3。

`--process-stats` 在创建联网检查程序时将其加入无资源限制的匿名 Windows Job。每次访问的时间点分别显示，CPU 和同时提交峰值覆盖首访、同宿主复访和最终截图的全过程，包含已经退出的渲染进程。两次访问使用同一个浏览器宿主，独立渲染版的文档进程会更换，进程私有的字体缓存也会重新建立。CPU 以用户态加内核态毫秒计，Job 和单进程计数器的计时粒度可能产生微小差值。离线引擎基准不启动窗口，不能推断跨进程成本。

需要拆分同一轮内的首访、复访和截图阶段时，两条命令都加 `--process-samples`。
这个选项包含 `--process-stats`，额外约每 40 ms 读取整组累计 CPU 时间和各进程私有内存。
以 `[check] pass=1`、`pass=2` 输出前最近的样本分段，首段包括启动，复访段含前一页收尾。
同次 Job 查询也记录 `job_faults`，按首访、复访、截图及退出分段，整程包括全部后代。缺页包含软缺页，不能推断磁盘读取，不参与资源预算判定。旧记录或缺少分界显示缺失，计数回退单列，不补零。
分段只用于定位高开销阶段。报告保留实际采样间隔，缺失项标为不可估。
静态报告中的分段内存为同一轮采样之和的峰值，可能漏掉短峰。分段内存采样截至宿主退出。两次访问的分界可用时，收尾 CPU 为整组退出后的总值扣除两次访问，包含后代的退出开销。整次运行仍用操作系统的 Job 峰值。

Windows 的 [Job 累计时间](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_accounting_information) 包含已经退出的子进程。
[Job 峰值](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_extended_limit_information) 与单进程峰值是两个独立计数器。
采样器核对 [Job 成员](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_process_id_list) 后读取[专用提交和私有工作集](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2)，成员有变动时跳过该轮内存读数。

### Rune 进程树与故障复现

只使用 Python 标准库和本地回环测试数据。以下示例保留独立产物，两条构建命令仅切换进程特性。

对比首击和进程创建时，尽量将两个程序放入同深度的独立目录，使用相同文件名。
保留两版 SHA-256 和路径，交替启动。Windows 上改名留档会给短测带来额外变数，
必要时以同名副本复核，分别报告创建进程和首击耗时。

```powershell
$benchProfile = @(
    '--config', 'profile.release.package.verve-dom.opt-level=3',
    '--config', 'profile.release.package.verve-layout.opt-level=3',
    '--config', 'profile.release.package.verve-webview.opt-level=3'
)
cargo build @benchProfile --release --locked -p verve-browser --bin verve-browser-rune --no-default-features --features rune,web,devtools,jit --target-dir target/rune-local
cargo build @benchProfile --release --locked -p verve-browser --bin verve-browser-rune --no-default-features --features rune,web,devtools,jit,renderer-process --target-dir target/rune-isolated

$local = 'target/rune-local/release/verve-browser-rune.exe'
$isolated = 'target/rune-isolated/release/verve-browser-rune.exe'
python -B scripts/browser-bench/renderer_process.py --baseline $local --browser $isolated --label recovery --parent-exit
python -B scripts/browser-bench/renderer_workload.py --baseline $local --browser $isolated --tabs 1 2 4 --rounds 3 --label cards
python -B scripts/browser-bench/renderer_workload.py --baseline $local --browser $isolated --tabs 2 4 --rounds 3 --long-idle --label rune-rest
python -B scripts/browser-bench/renderer_workload.py --baseline $local --browser $isolated --tabs 1 2 4 --rounds 3 --scenario gallery --label gallery
python -B scripts/browser-bench/renderer_workload.py --baseline $local --browser $isolated --tabs 1 2 4 --rounds 3 --scenario gallery --image-stats --label rune-images
```

- **故障复现** 记录单页、双页和关闭第二页后的进程。独立渲染版在临时窗口核对父子关系、程序路径、标签号和代次，结束测试页的渲染进程。单进程版用 UI 关页。脚本随后检查第一页仍能响应点击，保留最终整窗和控件树。`--parent-exit` 另启测试窗口，结束该临时宿主并检查两个子进程退出。这组按直接子进程取快照，可能遗漏短命进程，且请求正在等待应答。使用下方负载对照来判断静置和整组消耗。
- **负载对照** 每个标签数独立启动 1200 × 800 Rune CPU 离屏整窗，逐轮交换先后。卡片页含 108 张卡片，图片页含 9 张固定 PNG。最后一个页面完成 120 次动画回调，再通过点击核对最终宽度和截图指定像素。回调次数不等于显示器上实际显示的帧数。操作中包含真实的新标签起始页。若已有后台策略回收了较早的标签，在 `retired_tabs` 中列出，累计 CPU 仍包含该页。用 `threads_start`、`threads_end` 核对静置期间的文档线程与代次，配对时比较 `live_documents`。标签数量包含丢弃页。
- **计量口径** 负载脚本在 3.5 秒等待期后取 2.25 秒静置段，保留启动至静置末、动画和整次运行的 CPU 时间。内存同时看专用提交、私有工作集和 Job 全程提交峰值。按 PID 保留的总工作集含共享页，不能直接累加当作独占内存。动画区间峰值是离散采样，可能漏掉短峰。Rune 首帧日志是窗口指标，首个脚本点击还包含等待与自动化开销。
- **结果** 见 `target/renderer-process/<名称>/` 中的 `summary.json`、整窗和日志。负载对照另写 `report.md`。保留二进制及样本指纹。仅在截图、脚本握手、进程数量和退出检查均通过后比较结果。

### GPUI 实际窗口

前面的两次 `github_home.py` 构建会在每个浏览器旁生成 `verve-console.exe`。用同一批产物测试实际窗口。窗口会短暂出现在桌面上，运行期间请避免向它输入内容。

```powershell
python -B scripts/browser-bench/renderer_desktop.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --tabs 1 2 4 --rounds 3 --normal-close --label desktop
python -B scripts/browser-bench/renderer_desktop.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --tabs 2 4 --rounds 1 --label desktop-recovery
python -B scripts/browser-bench/renderer_desktop.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --tabs 2 4 --rounds 3 --normal-close --long-idle --label desktop-rest
python -B scripts/browser-bench/renderer_desktop.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --tabs 1 2 4 --scenario gallery --rounds 3 --normal-close --image-stats --gpu-stats --label desktop-memory
```

脚本通过临时本地控制通道查询标签并点击测试按钮。用 `--normal-close` 比较正常使用，两版通过同一浏览器命令关页。故障组省略该参数，隔离版只强制结束已核验的最后一页渲染进程，对照版正常关页。两组都会核对幸存标签和上一页的脚本计数。强制结束会跳过部分清理工作，故障组的全程 CPU 只用来排查异常退出。

进程树包含测试浏览器和其全部后代，外部控制台、回环服务器和驱动程序不计入。每轮的结果写入 `target/renderer-process/<名称>/summary.json` 和 `report.md`。用 `close_method` 区分关闭方式。`retired_pages` 记录静置前后、幸存页交互和关页后采样时已回收的页面序号。两版存活页面不一致时，报告保留原始值，取消配对差。不要将控制文件或其中的令牌写入报告。

- 首击确认包括控制台启动、查询按钮、发送输入和复查 DOM。只读查询可限时重试。检查 `controller` 的各次耗时与状态、`page_1.probe_timeouts` 的超时数。所有页面都校验视口和缩放，避免不同像素负载互比。
- 短测在最后一次首击确认后等待 3.5 秒，采样 2.25 秒。加 `--long-idle` 等待 35 秒再采样 12 秒，给既有后台冻结、丢弃策略留下时间。多标签时在幸存页二次点击后立即读取内存，再等 6 秒取一组，核对幸存标签和回收状态。在这两组之间不发页面输入。
- 两种等待时长各自对照。每个进程记录用户态、内核态、两者之和以及累计时间。关页前校验、退出前校验和实际操作分别计时。GPU 或映像查询另起诊断轮，扫描时间不并进静置与交互，整轮耗时仍受诊断影响。

两个窗口脚本都拆分整组用户态和内核态 CPU，并单列系统分页池和非分页池。每个进程的总工作集与共享提交可能包含相同映射，不能直接相加作为整组物理内存。系统不提供的扩展计数显示为缺失。专用提交、私有工作集、系统池分别报告。它们也不包含完整的独立显卡显存统计。

- `--image-stats` 适用于两个窗口脚本。使用 [QueryWorkingSetEx](https://learn.microsoft.com/en-us/windows/win32/api/psapi/nf-psapi-queryworkingsetex) 查询目标 PID 已加载的 PE 映像。仅统计[有效且可共享的页](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-psapi_working_set_ex_block)，按文件身份和映像内相对页偏移去重。`union_bytes` 为并集，`shared_bytes` 是至少两个目标进程都有驻留的子集，`mapped_bytes` 保留用来识别重复计数的各 PID 之和。它们不能当作整机物理用量或 PSS。加载器记录不完整时保留缺失原因。
- GPUI 的 `--gpu-stats` 在创建测试窗口前预热 [PDH](https://learn.microsoft.com/en-us/windows/win32/api/pdh/nf-pdh-pdhgetformattedcounterarrayw)。静置、交互、关页后的专用显存、共享显存和 GPU 提交均为时点读数。报告列宿主，JSON 保留各个进程。无计数实例标为缺失，真实零值保留。不要跨 PID 相加，也不要和工作集或 Job 提交相加。

### 同一页面负载与动态表格

用 `--scenario cards` 或 `--scenario gallery` 比较 GPUI 和 Rune 各自的两种构建。GPUI 等卡片就绪，图集还要等九幅图片核对尺寸，再触发动画。脚本检查末页 120 次回调和最终进度条宽度。GPUI 与 Rune 窗口布局、驱动方式不同，不能直接拿两个前端互作基线。

```powershell
python -B scripts/browser-bench/renderer_desktop.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --tabs 1 2 4 --scenario cards --rounds 3 --normal-close --label desktop-cards
python -B scripts/browser-bench/renderer_desktop.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --tabs 1 2 4 --scenario gallery --rounds 3 --normal-close --label desktop-gallery
python -B scripts/browser-bench/renderer_table.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --rows 768 --rounds 3 --label desktop-table
python -B scripts/browser-bench/renderer_table.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --scenario github-inline --rounds 3 --label desktop-inline
python -B scripts/browser-bench/renderer_table.py --baseline target/desktop-local/release/verve-browser.exe --browser target/desktop-isolated/release/verve-browser.exe --scenario modules --rounds 3 --label desktop-modules
```

表格用本机回环服务提供固定 HTML、360 条动态样式规则、排序脚本和强制布局。每轮每版各启动一个新的内存 Profile，在同一宿主中连续访问两次。首访计入启动，复访计入上一文档收尾，独立模式下新文档会换渲染进程。程序对每次访问的 18 次更新、记录数、布局校验值和标题进行核对，并比较每轮复访的截图哈希。任一核验失败都返回非零，已有记录保存在 `summary.json`，失败样本不能纳入对照。

三种回环场景都按 1280 × 800 运行。每次访问分别核对完成标题、非空绘制、`sandbox_clean` 和加载后 3600 ms 观察期。任何一条 `[check]` 记录缺字段、重复或被其他进程的输出打断，都应保留失败证据并重跑。复访 PNG 在同一环境内按原始哈希比较。校验失败时先定位内容和像素差异。

- `github-inline` 使用 `github_home.py` 保存并清理过的同一份 HTML 与内联 CSS，以原始字节提供两次。样本缺失、重新清理后字节有变化，或两访绘制项数不同即失败。与引擎离线基准分开记录，该用例经过完整浏览器进程边界，不执行原站资源。
- `modules` 提供固定 HTML、经典脚本、ES 模块入口和依赖、动态注入脚本。每个资源请求两次，每次访问独立检查四个阶段按顺序计算出的最终标题。384 个独立函数的调用次数分为 48、192、384 和 1536 次。保存各响应的摘要，逐轮核对两访绘制项和复访截图。

报告中的 CPU 为全进程累计时间。用户态和内核态之和已经包含在全程 CPU 中，动画是交互的一部分。采样峰值可能遗漏短时分配，整段提交峰值以 Job 记录为准。配对差先按轮相减再取中位数，可能和两列中位数相减不同。只在相同输入、工作量和编译选项下判断改动效果。

### 核对每轮的 CPU 和内存

```powershell
python -B scripts/browser-bench/renderer_budget.py desktop-cards desktop-gallery desktop-table desktop-inline desktop-modules --all --check
python -B scripts/browser-bench/renderer_budget.py --github-pair local-sampled isolated-sampled --all --check
```

传入已测量的目录名，每个目录至少需要三轮完整配对。也支持 Rune 的双版本窗口结果。

带 `--image-stats` 或 `--gpu-stats` 的结果用单独的诊断模式核对，同样每组至少三对。

```powershell
python -B scripts/browser-bench/renderer_budget.py --diagnostics desktop-memory rune-images --all --check
```

诊断模式只比较映像去重驻留与宿主显存。它核对各阶段 Job，显存采样还要核对进程集合与宿主 PID。缺失项单列。多进程共享页是去重驻留的子集，详见原始报告。不把明细逐进程相加，不将诊断轮的 CPU 或 Job 峰值混入普通轮。GPUI 普通轮还分别核对静置、交互后、关页后及延迟回收后的分页池和非分页池。

Rune 和 GPUI 的 `--long-idle` 都在最后一页首次点击后等待 35 秒，采样 12 秒。Rune 的测试动画定时器顺延到 47.75 秒，静置结束后再开始 120 次回调。长短两组分开比较。
默认只列出增量与缺失项，`--all` 同时显示持平与降低项。未完成的测量、故障注入、额外显存或映像采集、存活文档不同以及两访截图不一致的记录不能用于正常对照。

- GPUI 保存控制台报告的各标签活动、冻结和回收等状态，按打开顺序与同轮配对。Rune 记录截图对应的实测视口和采样像素，并比对存活文档和代次。Rune 的存活记录不能证明被冻结。旧记录没有上述新增字段时，仅能核验原有信息。
- 成对运行 Rune 时，在两个 Job 结束后逐行解码窗口截图。按实际视口裁去地址栏等窗口控件，逐像素比较 RGB，各通道允许最多 3 个色阶的栅格舍入差。记录总像素数、差异像素数、最大通道差和超出容差的像素数。出现任一超限像素就保留现场并标记未完成。
- 核验 Job 进程数、用户态与内核态 CPU 的合计、连续阶段的 CPU 之和，以及动画开始前的间隔和动画结束累计值。分别核对动画开始和结束时累计的 Job 提交峰值。GPUI 还核对静置、关页校验、延迟回收和退出前校验各自的 CPU。只有正常关页数据可比较关闭成本。每段的用户态、内核态计数取自同轮读取。旧记录缺这些分类时，严格核对会标记相应指标不可比。
- 两次访问分别记录有效内存样本数、丢样数、首尾未覆盖时长和最长有效采样间隔。每次访问至少需要两个有效样本，最长间隔（含首尾）不超过 120 ms，即标称轮询间隔的三倍。超出时该段内存峰值不可比，CPU 和 Job 全程提交峰值仍可用。该规则无法捕获采样间的尖峰。首访从请求启动宿主开始计时。记录中的 `spawn_ms` 是创建宿主到取得进程句柄的耗时，包含在首端盲区内，不能从盲区中减掉。
- 每轮轮询同时读取 Windows Job 的累计提交峰值，使用分界标记前最后一次读数。它能覆盖取得宿主句柄前的启动期，复访末也包含首访。截图及退出阶段采用整个 Job 排空后的最终值。该列与按进程定时采集的私有提交和私有工作集分开判定。 GPUI 窗口还单列每个页面从打开到首次点击结束时的 Job 累计峰值。

`--check` 以配对差中位数严格大于零为增量，有任一增量返回 1。缺少计数或输入无效返回 2。计时粒度内的一次增加需要复测。
公开首页用 `--github-pair` 指定两个 `github_home.py --process-samples` 的结果名，先基线、后独立渲染候选。基线可以是单进程或独立渲染版，必须记录模式。两版都要使用默认动效和相同轮数，至少三轮。核对平台、离线样本摘要、变更目标和 13 项验证，再按联网轮号计算同序差。两组联网请求可能取得不同内容，差额只用于排查。结合各自 `report.md` 的首访、复访、资源计数和固定输入复核，不能只凭联网增量判断退化。

## 继续定位问题

[启动、CPU 与窗口测量](../../docs/browser-performance.md)介绍如何在 Windows 将进程 CPU 采样与页面计时对齐、生成布局跟踪及测量可见窗口。[Windows 实测报告](../../docs/browser-performance.zh-CN.md)记录本轮引擎优化与旧样本的测量。固定样本以其自身指纹为准，不能混用两份不同的 HTML。

只运行复测工具本身的离线单元测试可用下列命令。

```powershell
python -B -m unittest discover -s scripts/browser-bench
```
