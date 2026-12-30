# 对照 Oxc 与 Verve 版 Boa

在 Windows 仓库根目录用 PowerShell 依次执行。需要 Python 3.10+、支持
`vm.SourceTextModule` 的 Node.js（本轮用 22）和 Verve 的 Rust 构建环境。
每条命令成功后再执行下一条。输入、冻结源码和结果放在 `target/js-front-v1/`。

## 首次准备

```powershell
$bench = 'scripts/js-frontend'
$lab = 'target/js-front-v1'
python -B "$bench/stage.py"
python -B "$bench/github.py" "$lab/github"
python -B "$bench/document.py"
python -B "$bench/frameworks.py" --fetch-vue
```

`stage.py` 冻结当前工作区源码（含未提交改动），在副本中添加懒解析开关和计数点。
已有快照时跳过此步。GitHub 采集器访问未登录首页和公开静态脚本，用 Node
读取静态依赖。中断后给同一条采集命令加 `--resume`，已完成的清单不可覆盖。
`document.py` 保留同次采集的 DOM 和内嵌 JSON，去掉自动执行的脚本和外部资源入口。

React 18.3.1、Scheduler 0.23.2 和 ReactDOM 18.3.1 使用仓库生产包及页面基准的
CommonJS 包装。Vue 3.5.13 缺失时才下载并校验 SHA-256，也可用
`--vue C:/path/to/vue.global.prod.js` 替代 `--fetch-vue`。已有完整输入时可离线复测。

## 构建两个 Release 程序

两次构建生成同名文件，先保存计时版，再构建开启分配统计的内存版。
要复查旧报告，请保留它对应的两份程序。

```powershell
cargo build --locked --release --manifest-path "$bench/Cargo.toml" --target-dir "$bench/target"
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$lab/front-time.exe"
cargo build --locked --release --manifest-path "$bench/Cargo.toml" --target-dir "$bench/target" --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$lab/front-memory.exe"
```

## 自检、采样和单模块诊断

```powershell
python -B -m unittest discover -s "$bench/tests"
$label = 'paired-01'
if (Test-Path "$lab/runs/$label") { $label = 'front-' + (Get-Date -Format 'yyyyMMdd-HHmmss') }
python -B "$bench/run.py" $label --parse 12 --execution 8 --memory 3
python -B "$bench/diagnostics/one_by_one.py" $label
```

每轮用新标签。每个样本独占新进程，限时 59 秒，按轮换序。查看
`runs/<标签>/` 下的 `inputs.json`、`raw.jsonl` 和 `summary.json`。
最后一条命令复用该标签，核对内存版和清单指纹，逐个解析可达模块并写入
`one-by-one.json`，不覆盖已有文件。逐模块进程的峰值不能相加。

## 如何读结果

- **解析**　`us` 单位为微秒。比较 `oxc` 的解析与语义检查、`lazy` 的 Boa
  懒预解析与作用域分析、`full` 的 Boa 完整解析与作用域分析。Oxc 的
  `syntax_us` 只含语法解析。排除文件读取和销毁，计量结束时同时保留整组 AST。
  `github` 包含所有静态可达模块，`github-entries` 为其入口子集，
  `github-preload-only` 单列静态不可达的预载及依赖。
- **首次执行**　初始对照使用同一套 Boa 运行时。模式前半段 `lazy/full` 控制
  函数体预解析，后半段 `lazy/eager` 控制字节码编译。看 `lazy_bodies`、
  `lazy_bytes`、`lazy_compiles` 与 `eval_deferred`，区分省下和推迟的工作。
  框架的 `us` 含解析、编译和首次求值，排除版本探针与组件挂载。GitHub 的
  `us` 累加五个入口共享模块缓存的离线导入时间，含依赖处理、链接、求值和微任务。
  `eval_us` 仅计同步求值。文档装载和运行时创建在计时前完成。
- **差值与内存**　计时取中位数。`paired_us` 是同轮相减后取中位数，
  解析以 `lazy`、执行以 `lazy-lazy` 为基准，负数表示更快。内存另测，
  `peak_mib` 和 `live_mib` 是相对阶段起点的 Rust 分配峰值增量与结束时净增量，
  不含线程栈、分配器碎片及单独映射的 JIT 页。`peak_ws_mib` 是 Windows
  记录的整个进程生命周期工作集峰值，包含初始化。

## 接入现有字节码编译器

在上述样本和快照基础上另建一次 `integration`。驱动用第一轮
`runs/paired-01/inputs.json` 核验输入。已有接入版双程序的工作区直接复用，
只运行最后一条命令并换用未使用的标签。

```powershell
python -B "$bench/diagnostics/prepare_bridge.py"
$bridge = "$lab/integration"
$config = @('--release', '--manifest-path', "$bridge/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config
if ($LASTEXITCODE -ne 0) { throw '接入版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$bridge/bridge-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$bridge/bridge-memory.exe"
cargo test @config --locked --test behavior -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '接入版行为检查失败' }
python -B "$bench/diagnostics/integrated.py" bridge-01 --rounds 8 --memory 3
```

所有模式使用同一个二进制。每次执行的最后一个 `-lazy` 表示保留懒编译。
这次关心预解析和前端转换的影响。切换只在待测脚本阶段生效，运行时初始化沿用原版。

| 前端模式 | 交给现有编译器的内容 |
|---|---|
| `lazy` | 改进版 Boa 的默认语法树，包含延迟函数体 |
| `full` | 原解析器生成的完整 Boa 语法树 |
| `via-lazy` | Oxc 完整解析。转换时复用 Boa 预解析器生成可推迟的函数体摘要 |
| `via-full` | Oxc 完整解析，逐节点转换，不调用 Boa 的函数体预解析器 |

两种 Oxc 方案都进行早期错误检查。它们调用相同的 Boa 作用域分析、字节码编译器、
堆、解释器及 JIT。每个顶层输入必须成功转换一次，缺少语法支持会让样本失败。
`via-lazy` 首次调用延迟函数时，现有字节码编译器会从该函数体的源码补解析。
要观察不含这项成本的运行，查看 `via-full-lazy`。它仍然推迟字节码生成。

`adapted` 要求框架为 1、可达图为 36，原版对照为 0。
前端记录中的 `oxc_us`、`convert_us`、`scope_us` 分别计入 Oxc 与语义检查、
转换和原引擎作用域分析。总耗时还包括分配区回收等工作。接入时每个模块的 Oxc
分配区在转换后释放，同时保留各模块交给后端的语法树。
在执行记录中优先比较 `us` 与 `eval_us`。完整结果见
[实验报告](../../.plans/js-frontend-bench.md)。

本目录只用于固定输入的离线对照。实验转换器尚未经过完整语言兼容性验证，
不进入浏览器正式构建。新抓取的页面如有不同数量的入口、其他脚本类型或未覆盖的
模块特性，采集或执行会显式失败，需先核实清单与测量范围。

## Oxc AST 直接生成 Boa 字节码

[直编器](direct/mod.rs)与上面的转换器分开构建。输入复用 `paired-01` 的脚本及
源代码快照。准备命令只在 `target/js-front-v1/direct` 首次创建时运行。
两批交错采样及内存分布见[直编实测报告](../../.plans/js-oxc-bytecode.md)。

```powershell
$bench = 'scripts/js-frontend'
$lab = 'target/js-front-v1'
$direct = "$lab/direct"
python -B "$bench/diagnostics/prepare_direct.py"
$config = @('--release', '--manifest-path', "$direct/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config
if ($LASTEXITCODE -ne 0) { throw '直编计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$direct/direct-time.exe"
cargo test @config --locked --test direct_tests -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '直编行为校验失败' }
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '直编内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$direct/direct-memory.exe"
python -B "$bench/diagnostics/compare_direct.py" direct-01 --rounds 12 --memory 3
python -B "$bench/diagnostics/compare_direct.py" direct-02 --rounds 12 --memory 0 --modes direct-lazy lazy-lazy
python -B "$bench/diagnostics/direct_summary.py" direct-01 direct-02
python -B "$bench/diagnostics/framework_checks.py"
```

已有计时版和内存版时，在仓库根目录设置 `$bench` 后运行最后四条命令。
重新采样须在两条采样命令和汇总命令中同步换用新标签。只复核原始数据时，
可直接运行汇总命令。框架行为检查独立执行，不计入启动耗时。
本次测试限定在已知的离线样本。未实现的语法会终止当前样本。实验入口未接入正式浏览器。

| 模式 | 解析与编译 |
|---|---|
| `lazy-lazy` | 现有 Boa，预解析函数体，首次调用生成字节码 |
| `direct-lazy` | Oxc 完整解析并做语义分析，按节点编号延迟生成函数字节码 |
| `direct-eager` | Oxc 完整解析并做语义分析，立即生成全部字节码 |
| `full-eager` | 现有 Boa 完整解析并立即编译 |

- 直编器单次扫描 Oxc 的语义信息，建立后端所需的作用域和捕获信息。它使用
  现有 `ByteCompiler` 的寄存器、常量池、跳转、反馈槽和字节码发射接口。
  同一份 Oxc 程序由尚未生成字节码的函数共享。只要存在这类函数，分配区就可能驻留。
- 顶层发射在直编入口内完成。对框架应合并考察解析与编译，对 GitHub 应合并考察
  模块装载与链接。跨路径优先比较 `us`。同步求值 `eval_us` 内已经包括当时需要的
  补编译。程序创建、读文件、环境准备和版本检查都排除在计时外。
- `direct_count` 统计实际直编的输入，`old_parser` 监测旧脚本、模块、延迟函数体
  解析入口。`oxc_us` 含语义检查，`setup_us` 为坐标和作用域辅助信息，
  `root_emit_us` 为初次编译。`deferred` 和 `materialized` 为生成的延迟函数及其
  实际编译次数。`lazy_emit_us` 是延迟编译调用的累计时长，可能有嵌套，不能另加到总计。
  `lazy_bodies` 只衡量 Boa 预解析，直编时应为零。

## 预解析函数体，释放模块语法树

输入使用最初的 `paired-01` 及其源码快照。Oxc 来自本机 Cargo 锁定版本。
[组装脚本](diagnostics/prepare_preparse.py)只在首次创建独立实验目录时运行。
本轮[预解析报告](../../.plans/js-oxc-preparse.md)记录环境、原始数据和测量限制。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/preparse'
python -B "$bench/diagnostics/prepare_preparse.py"
if ($LASTEXITCODE -ne 0) { throw '预解析工程组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw '测试构建失败' }
cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '预解析行为检查失败' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/preparse-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/preparse-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --preparse
python -B -m unittest discover -s "$bench/tests"
```

`direct-preparse` 在 Oxc 进入函数体前调用冻结副本的零 AST 预解析器。
只让外部引用摘要参与作用域分析。闭包持有已有源码、坐标索引和后端环境。
首次调用时按范围恢复函数，重建的局部树在发射字节码后释放。
未命中预解析的函数由 Oxc 当场解析并发射，内部仍允许按需处理子函数。

- `preparse_bodies` 和 `preparse_bytes` 统计所有成功跳过的函数体及其内容字节，
  包含补解析期间跳过的子函数。不同层的字节区间可能重叠。
- `reparse_count`、`reparse_bytes` 和 `reparse_us` 统计补解析的次数、包含函数头的
  源码字节及重解和语义分析的时间。该时间已计入实际发生的阶段。
- `live_units` 统计首次执行结束时仍持有 Oxc 语法树和语义表的编译单元数，
  在销毁上下文前读取。`old_parser` 只监测旧的脚本、模块和函数体完整解析入口。
  预解析扫描器复用了原版的词法分析和零 AST 校验逻辑。

本轮每组共 24 对计时和 6 对内存。已有两份预解析程序时可直接从下面开始。
重新采样要同时更新两个批次名和汇总输出名。只读复核可省略前两条命令和 `--out` 参数。

```powershell
python -B "$bench/diagnostics/compare_preparse.py" preparse-01 --rounds 12 --memory 3
python -B "$bench/diagnostics/compare_preparse.py" preparse-02 --rounds 12 --memory 3 --modes direct-preparse direct-lazy lazy-lazy
python -B "$bench/diagnostics/preparse_summary.py" preparse-01 preparse-02 --out "$work/paired.json"
```

## 完整解析后按源码区间延迟生成字节码

复用 `paired-01` 的冻结程序源码和输入。在新目录组装一次，已有计时和内存版
可直接采样。详细结果见[区间对照](../../.plans/js-oxc-ranges.md)。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/ranges'
python -B "$bench/diagnostics/prepare_ranges.py"
if ($LASTEXITCODE -ne 0) { throw '区间实验组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw '区间实验构建失败' }
cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '区间实验检查失败' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/ranges-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/ranges-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --ranges
python -B -m unittest discover -s "$bench/tests"
```

| 模式 | 原始解析 | 尚未编译的函数持有什么 |
|---|---|---|
| `lazy-lazy` | 现有 Boa | 现有函数体摘要或 Boa 节点 |
| `direct-lazy` | Oxc 完整解析 | 整个 Oxc 编译单元与节点编号 |
| `direct-preparse` | 零 AST 预扫描 + Oxc | 命中者保留源码区间，其他函数当场编译 |
| `direct-ranges` | 零 AST 预扫描 + Oxc | 预扫描和完整解析的函数都按区间保存 |
| `direct-slices` | Oxc 完整解析 | 全部按区间保存，不启用预扫描 |

两个新区间模式会在首次调用时重建函数，在语法树上能直接判断为立即调用的
完整函数表达式则就地编译。类定义和静态初始化保持原求值顺序。
`range_deferred`、`range_compiles` 只统计完整解析后按区间保存及补编译的函数。
`reparse_count` 还含预扫描命中后补编译的函数。补编译时间已包含在总时间中。

```powershell
python -B "$bench/diagnostics/compare_ranges.py" ranges-02 --rounds 10 --memory 5
python -B "$bench/diagnostics/compare_ranges.py" ranges-03 --rounds 10 --memory 0 --reverse
python -B "$bench/diagnostics/range_summary.py" ranges-02 ranges-03 --out "$work/paired.json"
```

两批采样交错顺序相反，每种模式和输入都有 20 次计时、5 次内存测量。
复核可只运行最后一条命令并去掉 `--out`。重采样时更换标签和输出文件。
在汇总的 `vs` 字段依次按候选、对照、指标检索。配对变化为同批同轮候选减对照。

## 补解析按索引跳过嵌套函数体

[本轮报告](../../.plans/js-oxc-index.md)继续使用上面五条路径，并增加两个一一配对的候选。
`direct-index` 在 `direct-ranges` 上增加共享函数边界和捕获信息。
`direct-index-full` 对应 `direct-slices`，首次完整解析时建表，不使用 Boa 预扫描。
两者均由 Oxc 直接生成改进版 Boa 后端使用的字节码，按需重建函数。

需要已有的 `paired-01` 冻结源码和输入。组装只运行一次，命令均在仓库根目录执行。
先单独构建测试，测试进程限时 59 秒。计时和分配跟踪分开构建并各保留一份程序。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/index'
python -B "$bench/diagnostics/prepare_index.py"
if ($LASTEXITCODE -ne 0) { throw '索引实验组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '5')
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw '测试构建失败' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '索引行为检查失败' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/index-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/index-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --index
python -B -c "import sys,subprocess;sys.exit(subprocess.call([sys.executable,'-B','-m','unittest','discover','-s','scripts/js-frontend/tests'],timeout=59))"
```

已有两份程序时可直接采样。每批轮换所有策略，第二批反向开始。重跑时使用新的标签和输出文件名。

```powershell
python -B "$bench/diagnostics/compare_index.py" index-03 --rounds 14 --memory 7
if ($LASTEXITCODE -ne 0) { throw '首批采样失败' }
python -B "$bench/diagnostics/compare_index.py" index-04 --rounds 14 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '反向采样失败' }
python -B "$bench/diagnostics/index_summary.py" index-03 index-04 --out "$work/final.json"
```

- `index_bodies` 和 `index_bytes` 为本次处理建立的函数体边界条数和表结构估计字节数，
  含稀疏表及引用计数。每个延迟条目上的指针、暂存容器和分配器的额外开销由独立内存测量覆盖。
- `reparse_bytes` 统计请求恢复的原文区间总长度，嵌套区间可重叠。`skip_bodies` 和
  `skip_bytes` 统计解析器最终采用的跳转次数和实际略过的字节，扣除了已读词和块体的括号。
  包装函数、复制片段、作用域处理和生成字节码的成本已包含在总耗时里。
- 两个索引模式的 `live_units` 和 `old_parser` 必须为零。与上轮相同，
  `old_parser` 指 Boa 的完整语法解析入口。首次预扫描使用的函数体扫描器单独计数。
  直接复核现有数据时去掉最后一行的 `--out` 和输出路径。

## 浏览器默认的 Oxc 直编与按需片段解析

[本轮结果与适用范围](../../.plans/js-oxc-fast.md)。浏览器的 `js` 功能启用
`verve/oxc-direct`。生产实现位于 [Boa 字节码编译器](../../crates/boa/core/core/src/bytecompiler/direct/mod.rs)
和[本地 Oxc 解析器](../../crates/boa/vendor/oxc_parser/VERVE.md)，浏览器不依赖实验目录。
Web 入口集成测试见 [oxc_web.rs](../../crates/verve/tests/oxc_web.rs)。

`direct-fast` 借用共享 UTF-8 源码，在每个片段内重建局部语义，沿用同源函数边界和作用域信息。
它与改进版 Boa、保留 AST、只存区间、上一轮完整解析建索引四条路径使用同一份冻结后端。
准备程序把生产直编代码复制到隔离工程，增加计数、计时并区分方法名。旧路径同样使用
新版源码容器。采样前校验冻结数据，采样后再核对源码、程序和记录。

在保留 `paired-01` 和初始快照的环境中首次组装。已存在 `fast` 工程和两份程序时，
直接运行采样或汇总步骤。重采样使用新的标签和输出文件名。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/fast'
python -B "$bench/diagnostics/prepare_fast.py"
if ($LASTEXITCODE -ne 0) { throw '片段解析实验组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '5')
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw '测试构建失败' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '片段解析测试失败' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/fast-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/fast-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --fast
python -B -c "import sys,subprocess;sys.exit(subprocess.call([sys.executable,'-B','-m','unittest','discover','-s','scripts/js-frontend/tests'],timeout=59))"
```

```powershell
python -B "$bench/diagnostics/compare_fast.py" fast-01 --rounds 10 --memory 5
if ($LASTEXITCODE -ne 0) { throw '首批采样失败' }
python -B "$bench/diagnostics/compare_fast.py" fast-02 --rounds 10 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '反向采样失败' }
python -B "$bench/diagnostics/fast_summary.py" fast-01 fast-02 --out "$work/paired.json"
```

- `borrowed_bytes` 是直接从 UTF-8 缓冲区借用的补解析请求字节，包含随后被索引跳过的区间。
  三个固定样本要求它与 `reparse_bytes` 相等。冷源码解压或只剩 UTF-16 时仍可能产生临时分配。
- `fragment_parse_us`、`fragment_semantic_us`、`fragment_setup_us` 依次统计局部解析、
  语义分析及发射前的准备工作。`reparse_us` 还含源码获取、旧版包装与根节点查找等成本。
  这些时间都已包含在启动耗时中。计时和内存数据来自独立进程。
- 用 `fast_summary.py fast-01 fast-02` 可从已有原始记录重新核算结果。每个对照只比较
  同批同轮、相同输入和测量种类，拒绝重复批次、错序和指纹不符。

## 补解析复用首次语义信息

[复测及边界](../../.plans/js-oxc-reuse.md)。先确认已有 `paired-01` 和初始快照。
新建独立的 `reuse` 工程。已组装和构建好时直接从采样或汇总步骤开始。
[组装器](diagnostics/prepare_reuse.py) 在冻结后端调用生产直编代码，插桩只改隔离副本。
`direct-fast` 和 `direct-reuse` 在同一个程序里运行，前者关闭语义摘要的创建和查找命中，
后者构建并使用摘要。两者都保留共享源码和嵌套函数跳转索引。控制组为 `lazy-lazy`
和历史保留 AST 的 `direct-lazy`。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/reuse'
python -B "$bench/diagnostics/prepare_reuse.py"
if ($LASTEXITCODE -ne 0) { throw '语义复用组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '6')
cargo build @config
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/reuse-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/reuse-memory.exe"
cargo build @config --locked --tests
if ($LASTEXITCODE -ne 0) { throw '测试构建失败' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '专项测试失败' }
python -B "$bench/diagnostics/framework_checks.py" --reuse
python -B "$bench/diagnostics/reuse_matrix.py"
python -B -c "import sys,subprocess;sys.exit(subprocess.call([sys.executable,'-B','-m','unittest','discover','-s','scripts/js-frontend/tests'],timeout=59))"
```

每个模式每份输入 24 轮计时、8 轮独立内存测量。重跑更换标签及结果文件名。
直接从已有数据复核时，只运行最后一条命令，去掉 `--out` 和输出路径。

```powershell
python -B "$bench/diagnostics/compare_reuse.py" reuse-01 --rounds 12 --memory 8
if ($LASTEXITCODE -ne 0) { throw '首批采样失败' }
python -B "$bench/diagnostics/compare_reuse.py" reuse-02 --rounds 12 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '反向采样失败' }
python -B "$bench/diagnostics/reuse_summary.py" reuse-01 reuse-02 --out "$work/paired.json"
```

- `reuse_count` 只统计成功跳过局部 `SemanticBuilder` 的片段数。汇总的 `reuse_pct`
  是逐次按 `reuse_count/reparse_count` 计算的覆盖率中位数。没有按片段大小加权。
- `reuse_bytes` 为函数条目和绑定数组的累计字节，未计容器、分配器的开销。
  `semantic_rebuilds` 是仍需局部语义分析的片段数。与旧版相同，所有补编译成本已计入启动耗时。
- `fragment_semantic_us` 包括根节点提取、摘要查询和未命中时的局部语义分析，
  启动初期构造摘要计入 `setup_us`。汇总器核对原始记录指纹并拒绝错序或重复批次。
  试跑使用单独标签，不加入正式汇总。

## 首轮语义、索引、顶层发射与立即调用

[结果和测量边界](../../.plans/js-oxc-start.md)。本轮沿用首次语义复用的计时点。
`direct-start` 在新程序里使用 `direct-reuse` 接口，`direct-reuse` 对照固定使用上轮的旧程序。
改进版 Boa 和保留 AST 两组运行在新程序中。两版使用同一个冻结后端和同一份依赖锁。
保留上轮 `reuse` 工程、两份程序及 `runs/reuse-01/inputs.json`，采样前后会检查其指纹。
缺少这些本机产物时，不能使用当前源码重新生成程序冒充上轮对照。

以下命令适用于已保留基准输入和上轮产物的环境。首次组装使用空的 `start` 目录位置。
已有程序时跳过构建。重跑时换用新的标签和输出路径，避免覆盖历史数据。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/start'
python -B "$bench/diagnostics/prepare_start.py"
if ($LASTEXITCODE -ne 0) { throw '启动对照组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '9')
cargo build @config
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/start-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/start-memory.exe"
cargo build @config --locked --tests
if ($LASTEXITCODE -ne 0) { throw '测试构建失败' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '专项测试失败' }
python -B "$bench/diagnostics/framework_checks.py" --start
python -B "$bench/diagnostics/reuse_matrix.py" --start
```

四组各取 24 轮计时、8 轮独立内存样本。另取 96 轮小框架交错计时，分开统计。
仅从现有数据复核时，运行两条带 `--start` 的汇总命令，去掉 `--out` 和输出路径。

```powershell
python -B scripts/js-frontend/diagnostics/compare_start.py start-01 --rounds 12 --memory 8
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/compare_start.py start-02 --rounds 12 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --start start-01 start-02 --out target/js-front-v1/start/paired.json
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/compare_start.py start-small-01 --cases react vue --rounds 48 --memory 0
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/compare_start.py start-small-02 --cases react vue --rounds 48 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --start start-small-01 start-small-02 --out target/js-front-v1/start/small-paired.json
```

`oxc_ms` 是首轮解析和 Oxc 语义检查的总时间，`setup_ms` 包含校验、作用域事实、
索引、语义摘要和源码坐标，`root_emit_ms` 含当场编译的函数。三段均包含在启动时间内。
立即执行识别可能将原先的补编译提前，应同时检查 `reparse_count`、`evaluate_ms` 和 `total_ms`。

## 首次执行衔接、作用域实例化与 GitHub 分配峰值

[本轮报告](../../.plans/js-oxc-entry.md)使用四路对照。
`direct-start` 来自 `start-01` 的原始程序，`direct-entry` 来自本轮程序。
两者调用各自的 `direct-reuse` 接口。改进版 Boa 和保留 AST 版在本轮程序中运行。
沿用冻结的后端、输入及依赖锁，只引入直编器和桩所需的源码信息接口。
保留 `target/js-front-v1/start` 和 `runs/start-01/inputs.json`。缺失原程序时无法还原上轮对照。

首次创建 `entry` 时执行以下构建，已有对应程序时跳过。复测改用新的批次名称与输出路径。

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/entry'
python -B "$bench/diagnostics/prepare_start.py" --entry
if ($LASTEXITCODE -ne 0) { throw '首次执行对照组装失败' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '9')
cargo build @config
if ($LASTEXITCODE -ne 0) { throw '计时版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/entry-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw '内存版构建失败' }
Copy-Item "$bench/target/release/js-front.exe" "$work/entry-memory.exe"
cargo build @config --locked --tests
if ($LASTEXITCODE -ne 0) { throw '测试构建失败' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw '专项测试失败' }
python -B "$bench/diagnostics/framework_checks.py" --entry
if ($LASTEXITCODE -ne 0) { throw '框架验证失败' }
python -B "$bench/diagnostics/reuse_matrix.py" --entry
if ($LASTEXITCODE -ne 0) { throw '作用域和求值语义验证失败' }
```

主样本分两批轮换次序，另对框架独立复核。每个进程只运行一条路径。
仅复查已有数据时，执行两条 `reuse_summary.py --entry` 并去掉 `--out` 和输出路径。
`total_ms` 是每次准备与首次求值的合计，已包含即时和延迟生成字节码的成本。
`peak_ws_mib` 为进程工作集峰值。Rust 的 `peak_mib` 和 `live_mib` 分别为分配跟踪区间的最大增量和结束净增量。

```powershell
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-01 --rounds 12 --memory 8
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-02 --rounds 12 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --entry entry-01 entry-02 --out target/js-front-v1/entry/paired.json
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-small-01 --cases react vue --rounds 48 --memory 0
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-small-02 --cases react vue --rounds 48 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw '采样或汇总失败' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --entry entry-small-01 entry-small-02 --out target/js-front-v1/entry/small-paired.json
if ($LASTEXITCODE -ne 0) { throw '汇总失败' }
```
