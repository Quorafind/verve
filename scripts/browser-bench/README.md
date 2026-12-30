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
同一轮询还通过宿主进程句柄记录 `host_cpu_ms`、`host_user_ms`、`host_kernel_ms`。
宿主与 Job 的计数来源和时钟节拍不同。不要把两者的差值当成逐个渲染进程的实测值，
也不要把宿主 CPU 再加到整树上。旧记录及缺少有效分界的阶段无法拆分。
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

### 首屏样式等待

用两份独立渲染进程构建测试同一个回环页面。若基线是单进程，去掉
`--baseline-renderer-process`。每轮交替启动顺序，每次在同一宿主里连访两次。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_css.py --baseline target/desktop-before/release/verve-browser.exe --baseline-renderer-process --browser target/desktop-after/release/verve-browser.exe --rounds 3 --label css-ab --expect-release
```

慢表延迟 850 ms。正常生效的表仍应阻塞脚本，初始为 `print` 的表应放行。
另外两组在传输中改为 `media=print` 或切换 `href`。`--expect-release` 要求候选版
的脚本及首段文字在失效的慢表返回前出现，且新表生效后才能读到替换后的宽度。
复访同时核对像素、截图哈希及进程数。结果保存在
`target/renderer-process/css-ab/`，按访问分别看脚本和文字时刻，整树 CPU
和提交峰值覆盖两访。该用例测量失效链接的等待，不能推断公开站点有效样式的传输收益。

### Electron 多窗口内存

以下命令使用两个启用 `renderer-process` 的 Windows 可执行文件。若基线为线程版，
去掉 `--baseline-renderer-process`。每轮交替先后顺序，使用独立的用户数据目录。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_windows.py --baseline target/before/release/electron.exe --baseline-renderer-process --browser target/after/release/electron.exe --rounds 4 --label electron-windows
```

在同一个宿主中依次打开一窗、两窗、六窗，最后仅留原来的第一窗。
每个隐藏窗口保留默认的页面与绘制设置。脚本核对文档内容、窗口 PID、
Job 成员及退出状态。六窗和关回一窗时另取一次静置 2.8 秒后的读数，
这段时间不向页面派发测量脚本。阶段读数用进程专用提交和私有工作集，
全程以 Job 的 CPU 和同时提交峰值为准。若没有完整工作集计数，报告显示缺失。
结果在 `target/renderer-process/electron-windows/`。默认使用无头宿主。
Windows 下由 `BrowserJob` 启动的图形测试默认将本次宿主的顶层窗口置底并禁止激活，
重显时重新置底。它不改变日常启动的窗口、站点可见性事件和测试要求的显示或隐藏步骤。
遮挡可能影响合成调度，跨轮比较时分别记录前台和置底组。测试进程退出后解绑。

增加 `--graphical` 并更换 `--label` 可单独测 GPUI 宿主，窗口仍保持隐藏。
两种宿主分别比较，均不代表实际可见的业务窗口、显存或原生扩展。

报告分别给出宿主、渲染进程合计和整树的私有工作集。每个阶段的
`window_working` 按窗口序号保存对应渲染器的字节数。`per_added` 在每轮内
用六窗减一窗再除以五，最后取中位数。私有工作集只含独占的驻留页。
同一宿主内的线程窗口不分摊进程内存。

### 单页内存上限和存活窗口

在 Windows 独立渲染版上运行，保持独立的测试目录。驱动仅为测试子进程传入
`VERVE_RENDERER_MEMORY_MIB=128`，不用修改系统设置。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_memory.py --browser target/after/release/electron.exe --label page-limit
```

两页各保留 64 MiB 的数组，每 4 KiB 写入并验证一处。仅让第二页放弃引用，
等待 3.5 秒再取样。之后依次测试一次 192 MiB 申请、保留 64 MiB 后追加
80 MiB，并核对原始首窗的 PID 和数据。若单页退出，单独标出原因，不能当作
JS 拒绝后还能继续工作的证据。结果在 `target/renderer-process/page-limit/`。

独立的原生测试 `cargo test --locked -p verve-page --features renderer-process
native_limit_only_applies_to_the_renderer` 在专用测试子进程中直接调用
`VirtualAlloc`，绕过 JS 验证系统上限。Browser 的双页、冻结和卸载状态对照见
`cargo test --locked -p verve-browser --test renderer_process`。

### 多窗总额度和未保存草稿

在 Windows 上使用独立渲染版。第一项只为子进程配置单页 256 MiB、总计
192 MiB。A 保留 96 MiB 活数据与草稿时，B 再申请 96 MiB 必须收到
`RangeError`。核对 A 的原始状态后关闭它，要求 B 在同一进程重试成功。
原生层另用 `memory::job::tests::shared_commit_limit` 验证两个子进程和宿主。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_global_memory.py --browser target/after/release/electron.exe --label global-limit
python -B -X utf8 scripts/browser-bench/renderer_hibernate.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 4 --label hibernate
```

第二项会短暂显示五个小窗。每窗真实写入 16 MiB 易压缩数据，前四窗默认节流，
第五窗允许后台运行。每次隐藏 4 秒再显现，共两次。检查进程、草稿、选区、
事件闭包、应用撤销记录和数组视图，采样后逐块核对内容。五窗应答时间包括
显示与 IPC 等待。报告分列整树私有工作集、提交量与 CPU，避免把可压缩样本
的回收量外推到轻量、多媒体或高熵负载。保留 `renderer_windows.py` 六窗对照。

Browser 用无窗口测试宿主启动四个同版本 Release 渲染器。先准备测试宿主，
将下面的 `$harness` 设为 Cargo 输出中 `renderer_process` 的测试程序路径。
脚本单独为子进程指定 `VERVE_TEST_BROWSER_EXE`，核对四个 PID、工作集增量、
冻结确认、卸载保护和解冻后的选区与字节。只比较四个渲染器，原始记录保留
测试宿主，它不包含桌面图形界面。

```powershell
cargo test --locked -p verve-browser --test renderer_process --no-run
python -B -X utf8 scripts/browser-bench/renderer_frozen_tabs.py --browser target/after/release/verve-browser.exe --harness $harness --rounds 3 --label frozen-tabs
```

### 真实网页、多窗口与压力回收

Windows x64 上使用配套的独立渲染版程序。三窗联网负载分别访问未登录的 GitHub、
Python.org 和英文 Wikipedia 首页。使用新建测试配置，不发送表单。各阶段核对
网页正文、图片、PID、草稿与选区。联网首页会波动，应同时比较同轮显示至隐藏
回收量和各阶段的绝对值。脚本执行确认时间包含 IPC，与网页重新绘制完成时间不同。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_real_windows.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 4 --label real-windows
python -B -X utf8 scripts/browser-bench/renderer_real_windows.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 3 --keep-github --label mixed-windows
python -B -X utf8 scripts/browser-bench/renderer_frozen_tabs.py --real --browser target/after/release/verve-browser.exe --harness $harness --rounds 3 --label real-tabs
python -B -X utf8 scripts/browser-bench/renderer_heap.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 4 --label heap
python -B -X utf8 scripts/browser-bench/renderer_pressure.py --browser target/after/release/electron.exe --label pressure
```

Browser 的 `$harness` 取得方法见上一节。真实标签只统计已确认的冻结，保活页
允许拒绝。固定四窗用普通 JS 数组、对象引用、双色图片与未保存编辑内容，含一窗
不节流对照。另在五窗 `renderer_hibernate.py` 追加 `--pattern noise`，验证难压缩
的确定性数据与默认重复字节负载，分别保留不同标签。分级压力脚本仅给测试进程设置
256 MiB 总池、256 MiB 单页和 `VERVE_TRACE_RECLAIM=1`，核对原编辑页按序发生
Trim、Collect、Critical，另一页同时保持活引用。总提交量从测得的进程计数器取和。

### 同一份 GitHub 正文与逐帧诊断

需要分离网页变化和多窗口切换成本时，给 `renderer_switch_windows.py` 加
`--fixed-github`。三窗访问本机回环地址，分别请求一次同一份内联 CSS 的
GitHub 离线正文。每页附一张 1024 × 768 双色 PNG 和非执行 JSON 标签。
保留与联网组相同的切换顺序、草稿、选区、可见事件和新色块检查。
`<label>-inputs/fixture.json` 记录源文件与响应摘要、图片摘要和入口计数。
比较单进程时仍须显式加 `--baseline-single-process`。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_switch_windows.py --baseline target/one/release/electron.exe --browser target/multi/release/electron.exe --baseline-single-process --fixed-github --rounds 3 --label switch-fixed
```

- 单独诊断 CSS 动画与过渡时，可给固定组加 `--disable-css-animations`，
  换标签重跑。该组更改响应正文，不能代替默认动效验收。
- 给真实三窗或固定三窗加 `--no-capture` 可以复测日常切换的开销。
  这个选项跳过 `capturePage` 和颜色轮询，仍向页面写入色块，验证原文档、
  可见事件、图片、草稿和选区。它只记录脚本应答，无法验证最终画面。
  用不同标签保留默认的读图组。两组独立启动，不直接相减估算截图成本。
- 可单独以 `VERVE_FRAME_TRACE=1` 启动进程，在 `err.txt` 收集绘制数据。
  开启日志会扰动调度，正式计时另跑。Browser 和 Electron 都输出
  `verve_frame`。对照 `damage_w/h` 与 `grid_w/h` 判断实际光栅化范围。
  `full` 表示图块基线重置，`tiles=0` 仅说明没有像素增量。
- Electron 用 `(pid, seq)` 配对 `verve_electron_worker` 和
  `verve_electron_host`。每帧从最后一次发布到入槽并通知的近似微秒数为
  `queue_us + encode_us + (recv_us - send_us) + decode_us + notify_us`。
  跨进程差值依赖同一台机器的系统时钟。发送所在的 `write_us` 与传输重叠，
  不累加。该区间不含页面生成快照之前的工作、宿主消费及显示器呈现。

将单次启动的日志交给以下命令。输出整树和各进程的帧数、无像素增量的整屏重画数、
发布各段 P50、P95、最大值及未配对数量。退出时末帧可能尚未进入宿主。
`full_without_tiles_raster_us` 累计这些整屏重画的光栅化墙钟微秒数。
它是 `raster_sum_us` 的一部分，多个线程区间可能重叠，不能当作 CPU 时间。
只统计两端匹配且墙钟差非负的发布样本。遇到交错行应检查日志后重新采集。
`encode_sum_us` 累计渲染器编码墙钟，包含绘制和图块处理，含尚未收到的末帧。
每个 Electron 渲染器的发送序号从 1 连续递增、与编码帧数一致时，另给出
`by_pixels`，按是否有变化图块分别统计。发送记录缺失或乱序时不做这项归属。
带短回执标记的日志会给出 `repeat_known` 和 `repeat`，分别是有标记的帧数和
实际走短回执的帧数。旧日志缺少标记时保留缺失。无变化图块的帧仍可能需要
传递命中区域等交互状态，不能用其总数代替短回执数。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_frame_trace.py target/renderer-process/switch-trace/01-isolated/err.txt
```

### 按相近负载汇总真实三窗

保留每轮的原始配对和首次切回，不按网页大小跨轮重配。以下命令只接受同一应用、
同两份程序、同一基线模式的完整真实三站 `--no-capture` 结果目录。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_switch_cohorts.py target/renderer-process/switch-live-a target/renderer-process/switch-live-b
```

分别看全部配对、GitHub 脚本数与解码总像素一致、再加元素数一致、
三站这些计数均一致。先报告每组有效对数。相同计数不能保证资源内容、
定时器或动画阶段一致。正式结论应同时保留固定输入的测量。
真实三站的无截图模式还可添加 `--settle-ms 8000`，将全部页面 loadURL
返回后的等候从 3 秒延至 8 秒，再安装检查点。取值 3000 到 8000，
只改变前置等候，不根据网页计数选择开测时刻。两组应用指纹不同，须分开统计。

### 固定片段深睡恢复

复用 `github_home.py` 的内联片段，分别测没有改动和修改一个隐藏元素的类。
每次隐藏后清空布局、塑形及文档临时缓存。测量从准备重显开始，
样式段含可见性处理、可选类变更和文档更新。几何段包含字体选择及排版。
前两次用于预热，后八次输出微秒数、重新布局节点数和文字塑形次数。
每次都与原始绘制项和根区域比对。计时不含隐藏时的完整 GC。
使用固定字宽的无窗口测量器，不能替代真实平台字体、GPU 或网络测试。

```powershell
cargo run --release -p verve-layout --example resume_bench -- target/browser-bench/github-home/fixtures/github-home-v1.html.txt
```

### 可见粒子的固定三窗

在固定正文上替换原 CSS 动画，叠加六个错相运动的色块。两组只改一条动画声明，
不与 `--disable-css-animations` 合用。每步先记录脚本应答，再采两次计算样式、
动画时钟和视口位置。采样计入 CPU，报告保留实际区间。静态组校验无动画，
运动组要求六个时钟都推进且至少四个样式变化。此项不测物理呈现时间。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_switch_windows.py --baseline target/one/release/electron.exe --browser target/multi/release/electron.exe --baseline-single-process --fixed-github --no-capture --particles animated --rounds 3 --label switch-motion
python -B -X utf8 scripts/browser-bench/renderer_switch_windows.py --baseline target/one/release/electron.exe --browser target/multi/release/electron.exe --baseline-single-process --fixed-github --no-capture --particles static --rounds 3 --label switch-static
```

### 离屏透明度和回滚到可见区

两版均用独立渲染的 Electron。测试窗口加载本地页面，离屏时改变 30 次重叠色块的透明度，
检查组位置，再滚动进入视口、修改透明度、移出并再次返回。六个标记都会实际读取像素。
脚本只为子进程打开逐帧日志，用于检查空重画，不作正式 CPU 结果。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_offscreen.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --label opacity-scroll
```

`report.md` 统计离屏阶段编码帧、整屏绘制和变化图块，后两项在候选版应为零。
允许发布合并，帧数不必恰好等于 30。没有观察到编码帧、帧编号不连续或像素不符均视为失败。

### 首次切回的脚本等待

独立渲染的 Electron 三窗可另起一轮，在测试子进程启用
`VERVE_TRACE_RECLAIM=1` 和 `VERVE_FRAME_TRACE=1`，与正式计时分开。
保留 `renderer_switch_windows.py --no-capture` 的 `summary.json`，
从 `ready.pids` 区分宿主、GitHub、Python.org 和 Wikipedia，再读取单次启动的日志。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_resume_trace.py target/renderer-process/switch-trace/01-isolated/err.txt
```

- 每条记录对应一次收到显示输入后发生的真实可见性变化，时间从渲染器收到
  显示输入算起，单位为微秒。串行号 `serial` 可与快照日志中的 `applied` 对照。
- `shown_us` 和 `visibility_us` 分别是可见性处理结束的相对时间和自身耗时。
  `geometry` 记录首次建树或深睡恢复的布局，可能已包含在事件、观察器或脚本内。
  `resume_layout` 和 `resume_publish` 分别记录唤醒时处理事件与观察器、
  准备绘制清单和同步资源的耗时。各段不能直接相加。
- `script` 按同一进程、页面和调用编号匹配首个可见脚本，`received_us` 是到达时间，
  `wait_us` 是收到调用至开始执行的估计等待，`run_us` 是执行耗时，
  `end_us` 是执行结束的相对时间。缺项表示该区间无配对。
  这里不含宿主收到应答或读取像素，跨线程差依赖系统墙钟。

### 真实网页连续切换和大堆回收

Windows x64 上分别构建两份启用 JIT 和独立渲染进程的发布版。为每版保留独立的
Cargo 构建目录。先完成编译，再串行测量。结果写入 `target/renderer-process/<label>`，
重复运行请换新标签。窗口和标签使用上一节的三个公开首页和临时配置。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_switch_windows.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 4 --label switch-windows
python -B -X utf8 scripts/browser-bench/renderer_frozen_tabs.py --switch --browser target/after/release/verve-browser.exe --harness $harness --rounds 3 --label switch-tabs
python -B -X utf8 scripts/browser-bench/renderer_gc_heap.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 3 --label gc-heap
python -B -X utf8 scripts/browser-bench/renderer_gc_cost.py --baseline target/before/release --candidate target/after/release --rounds 6 --label gc-cost
python -B -X utf8 scripts/browser-bench/renderer_gc_cost.py --baseline target/before/release --candidate target/after/release --rounds 6 --feedback --label gc-feedback
python -B -X utf8 scripts/browser-bench/renderer_revisit_cost.py --baseline target/before/release/verve-browser.exe --browser target/after/release/verve-browser.exe --rounds 4 --label revisit-cost
python -B -X utf8 scripts/browser-bench/renderer_revisit_cost.py --baseline target/before/release/verve-browser.exe --browser target/after/release/verve-browser.exe --rounds 4 --label revisit-live --github-live
```

- Electron 从单窗可见开始，每约 650 ms 切到下一窗，共九次。每步先检查文档、
  模拟草稿和选区，再用 `capturePage` 读取本次可见事件更换的色块。耗时包含
  脚本、IPC 和轮询。它不能证明实际屏幕呈现时间或整页图片已解码。最后三窗
  隐藏 5 秒再同时恢复。驻留最高值只取自各切换标记。基线和候选交替先跑。
- Browser 的 `--switch` 自带真实页面负载，不强制冻结。用同一份
  `renderer_process` 测试程序分别驱动新旧发布版子进程，调用方法见上文。
  六次切换记录脚本应答和三渲染器私有工作集，整树 CPU 包含测试程序，不含图形宿主。
  要交替测量时用 `--rounds 1`，每次启动换标签并交换两个版本的先后顺序。
- `renderer_gc_heap.py` 用 60 万对象循环图，检查至少增加 48 MiB 私有驻留。
  比较首次隐藏 3 秒、再次隐藏 1.4 秒、隐藏 5 秒和断开引用后隐藏 5 秒。每次
  按步长 997 抽查对象和版本。窗口 CPU 计入事件、绘制和 IPC，单列渲染进程周期。
- `renderer_gc_cost.py` 需要含 `build/<crate>/<hash>/out` 的完整 release 目录，
  使用当前 rustc 链接其中的 Boa 核心、内置函数和 JIT，保存响应文件和 `runs.json`。
  每轮新建 12 万对象，依次在建图后、连续三次无脚本活动时、全量核对后和断开
  引用后调用 `release_idle_caches`。记录完整 GC 次数、当前线程周期、清理耗时、
  GC 累计停顿和活字节。时间单位为微秒。先取每次启动内部三次静置的中位数，
  再取跨轮中位数和同轮差值中位数。需要额外追踪图片和深度清理时，单独给
  诊断进程传入 `VERVE_IMAGE_TRACE=1` 和 `VERVE_TRACE_RECLAIM=1`，分开保存结果。

- `--feedback` 在 12 万对象图上使用保留的闭包、调用者和调用槽。初次和恢复后
  各执行 8192 次调用，核验发生 JIT 执行、反馈向量产生、清理后解绑及再次编译。
  `warm` 和 `rewarm` 只记录脚本预热。比较 `first`、`used` 与未开此选项的静置
  对照。不得用脚本预热耗时替代完整 GC 停顿。
- `renderer_revisit_cost.py` 默认用同一份 GitHub 清理样本做 Windows 逐进程
  诊断。加 `--github-live` 后每轮在同一个新宿主内双访未登录的 GitHub 公开首页。
  两组分别保存，核对两访 CSS 和脚本数。按 Job、映像、标签与进程创建时间
  核对身份，跟踪到退出。复访段可能
  同时包含首访渲染器的收尾，需同时读首次渲染器的尾段上下界和复访进程周期。
  从首次发现各渲染器起，复用 1 秒和 3 秒附近的采样分段，检查增长集中在
  启动还是后续时段。分段与 load 事件并不对齐，原始偏差见 `sample_ms`。
  `first_three` 是前 3 秒合计，`after_first` 是第 1 秒至复访完成标记前的合计。
  两者包含重叠时段。每个进程各段列出 CPU、用户态、内核态、周期和读写统计。
  读写涵盖进程的所有 I/O，缺失项及原因见 `summary.json` 中的 `io_errors`。
  Windows 短区间读数有取整，
  不能从零毫秒推断无系统调用。此轮保留额外句柄并提高采样频率，
  正式整树结果仍看 `renderer_table.py`。
- 诊断 Browser 长尾时，单独给 `--switch` 子进程传入 `VERVE_TRACE_RECLAIM=1`，
  保留各次 `err.txt` 中的 `[tab-job]` 排队、处理和回复时间，以及 `[tab-sweep]`
  的清理阶段和耗时。通过 PID 对应网页和显隐顺序。前台脚本读数不代表图形呈现。

### Electron 隐藏和恢复窗口

用两份 Windows GPUI 独立渲染版交替运行。测试会短暂显示色块窗，
不主动激活它。每次启动使用独立数据目录。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_visibility.py --baseline target/before/release/electron.exe --browser target/after/release/electron.exe --rounds 3 --label electron-visibility
```

首窗保持隐藏并允许后台绘制。第二窗按默认设置先隐藏，再显示、隐藏、原样恢复、
隐藏改色、改色恢复并关闭。驱动核对各阶段窗口对应的进程、宿主内存、整树内存
和关窗后的原始首窗。每次隐藏静置 3.5 秒，显示 650 ms 后读数，随后检查像素。
两窗隐藏时先核对 DOM 的最新颜色。默认节流窗口应能截到最后发布的帧，
允许后台绘制的窗口应能截到新帧。默认节流窗口恢复后必须显示新颜色。

每次启动须通过五次 `capturePage` 的 4 × 4 色块校验。软件截图与窗口实际呈现
分别计数。驱动只在确认测试窗口归属且采样点未被覆盖时读取该窗口客户区色点，
遮挡或合成器不提供有效像素时，报告会注明原生覆盖不足。此项不测首帧耗时。
原始读数和报告见 `target/renderer-process/electron-visibility/`。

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

### 真实三窗与单进程、图形资源对照

用相同版本、相同 JIT 选项各构建一份 Electron，分别关闭和开启
`renderer-process`。下列三个脚本默认要求两端都开启独立渲染。
加 `--baseline-single-process` 后只有基线使用单进程，候选仍逐窗核验渲染进程。
单进程窗口共享同一个 PID，整树只计一次，不能单列渲染器开销。

```powershell
python -B -X utf8 scripts/browser-bench/renderer_switch_windows.py --baseline target/one/release/electron.exe --browser target/multi/release/electron.exe --baseline-single-process --rounds 4 --label switch-single
python -B -X utf8 scripts/browser-bench/renderer_real_windows.py --baseline target/one/release/electron.exe --browser target/multi/release/electron.exe --baseline-single-process --rounds 3 --label show-single
python -B -X utf8 scripts/browser-bench/renderer_canvas_windows.py --baseline target/one/release/electron.exe --browser target/multi/release/electron.exe --baseline-single-process --rounds 3 --label canvas-single
```

- 第一组检查连续切换的新色块，第二组在长隐藏恢复后等待 1.5 秒，分别读各进程的 CPU。
  第三组在每窗保留 1920 × 1080 画布，隐藏 3.5 秒后核对绘制像素、未保存的草稿和选区。
  页面状态、请求时间及图像读取一起记录，`capturePage` 的耗时也计入新色块应答。
- 三个脚本均可另换标签加 `--gpu-memory`。各阶段在 `summary.json` 的 `gpu` 字段
  按 PID 存 Windows GPU Process Memory 的专用、共享及总提交计数。缺项查看
  `reason`。只在各阶段单独比较宿主同一项，不能与进程工作集相加。
  需要检查图集时，单独给启用 `compact-image-atlas` 的 D3D11 测试进程传入
  `VERVE_ATLAS_TRACE=1`。按 PID、图集、类型和槽位配对创建与释放。像素字节数
  只代表图集分配，不能推算物理显存。额外日志和 GPU 查询均与计时分开。
- Browser 的 WebGL2 另用 `renderer_table.py --scenario textures` 并按前文提供
  两份 Browser、轮数和标签。基线也为独立渲染时加 `--baseline-renderer-process`。
  每访保留四张 2048 × 2048 的 RGBA8 纹理，在帧缓冲中读回每张原图和第 11 层，
  全部通过才设置成功标题。标准 Electron 构建的 Canvas2D 与该项分开统计。

### Electron WebGL2 上传、绘制和可见帧诊断

单独构建两份带网页 WebGL 的 Electron，在各自的源码根目录执行下列命令，
分别传入不同的构建目录。常规 Electron 三窗对照仍用原功能集。

```powershell
cargo build --release --locked -p verve-gpui --bin electron --features oxc-direct,jit,renderer-process,verve-dom/gpu --target-dir <构建目录>
python -B scripts/browser-bench/renderer_webgl.py --baseline <旧版.exe> --browser <新版.exe> --rounds 3 --label <本轮标签>
```

Windows 下使用置底的 GPUI 窗口，按整棵进程树计时。先验证 Canvas2D
半透明像素的预乘与直通，再分阶段测量 512 次整图上传、512 次半幅更新和
2,048 次索引绘制。上传使用有非零字节偏移的视图，提交后立即清零原数组。
每批检查左右半幅像素及顺序，另由 Python 独立核对像素摘要。读回有同步成本，
这些数据与无截图三窗分开。

- 仅在单独的诊断进程设置 `VERVE_TRACE_ACTIVITY=1`。按
  `verve_resume` 中的 `contents` 和 `time_us` 对齐窗口与取样点。
  `activity_frame` 的动画段包括事件和微任务，回调段包括回调后的微任务。
  `activity_tick` 记录计时器、加载、懒加载几何和观察者。
  `activity_publish` 记录布局清单、图片同步和是否请求下一帧。
- 开启网页 WebGL 后，可用 `VERVE_TRACE_WEBGL=1` 追踪上传、绘制和画布提交读回。
  `verve_webgl` 中的 `bytes` 为输入视图或读回像素长度，不能代表显存或总线流量。
  以上耗时是单调时钟测得的墙钟微秒，可能包含等待，不能与整树 CPU 累加。
  三窗与 `VERVE_FRAME_TRACE=1` 联用时，按取样点切分时间，另报无跟踪主测。

在三窗脚本的诊断进程启用 `VERVE_FRAME_TRACE=1` 和 `VERVE_TRACE_ACTIVITY=1`，
再用 `python -B scripts/browser-bench/renderer_activity.py <无截图结果目录>`。
旧基线没有活动追踪时加 `--isolated-only`。仅接受已完成且带取样时间的三窗对照。
按结束时间取左开右闭区间，输出首回、后六次、两次交接前各 150 ms、
切回 GitHub、同时重显与截至重显的统计。各区间互相重叠，不能求和。
`frame_lazy_us` 和 `tick_lazy_us` 分开记录。为定位高开销阶段开始的时间，
`first_slow_frame_us` 只看第一帧延迟图片段超过 5 ms 的结束时刻相对区间起点的偏移，
不作帧率或通过标准。WebGL 记录无页面编号，同一 PID 承载多个网页时返回
`null`，该进程整份日志缺少此类记录也返回 `null`。仅区间内无操作时返回空对象。
