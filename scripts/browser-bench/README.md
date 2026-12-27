# 用 GitHub 首页复测 Verve

每轮浏览器性能复测都包含 [GitHub 公开首页](https://github.com/)。它能同时触发复杂的 CSS 匹配、DOM 变更、字体加载和入场动画。滚动、视频、分屏和宿主窗口仍需各自的专项测试。

## 从仓库根目录开始

需要 Python 3.10 或更新版本、Rust 和 Verve 的正常构建环境。脚本只用 Python 标准库。

```powershell
python -B scripts/browser-bench/github_home.py
```

这条命令用锁定依赖构建 Release，开启 JIT，DOM、布局和 WebView 使用三级优化。然后顺序执行以下测试。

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
- 省略 `--baseline` 时，联网复测寻找最近成功且动效偏好相同的完整运行。单独离线复测可使用最近一次成功的离线或完整运行。遇到失败、缺字段或损坏的历史报告会继续向前查找。未完成的测量返回非零状态，已取得的数据仍留在磁盘上。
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

## 继续定位问题

[启动、CPU 与窗口测量](../../docs/browser-performance.md)介绍如何在 Windows 将进程 CPU 采样与页面计时对齐、生成布局跟踪及测量可见窗口。[Windows 实测报告](../../docs/browser-performance.zh-CN.md)记录本轮引擎优化与旧样本的测量。固定样本以其自身指纹为准，不能混用两份不同的 HTML。

只运行复测工具本身的离线单元测试可用下列命令。

```powershell
python -B -m unittest discover -s scripts/browser-bench
```
