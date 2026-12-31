# Verve CLI performance

[English](#english) · [简体中文](#简体中文) · [Back to README](README.md) · [返回中文主页](README.zh-CN.md)

## English

**Verve CLI v0.2.1 (JIT v2) and Node.js v22.21.1 (V8)** ran on Windows 10 x64 with a Ryzen 9 7950X.
The Verve build used Rust 1.95. Timings are medians of five runs. These historical results apply
to those builds and that machine. In this release, native JIT code generation targeted `x86_64`.
The `aarch64` build used the T0 interpreter.

### P60 JavaScript throughput

Verve took less time on **8 of 14** workloads and more on **6**. Each case runs once to warm up
and once for timing in a fresh process. The ratio divides Verve's elapsed time by Node's.
A value below 1 favors Verve. The script rounds to 0.1 ms, so small absolute gaps can produce
large ratios, especially for `template`.

| Case | Workload | Node (ms) | Verve (ms) | Verve / Node |
|---|---|---:|---:|---:|
| `oo` | 1 million method calls | 2.1 | 1.0 | 0.48× |
| `sort` | Sort 1 million numbers | 166.0 | 86.9 | 0.52× |
| `regex` | Match and replace across 5,000 lines | 1.3 | 0.8 | 0.62× |
| `closure` | Map, filter and reduce 1 million values | 18.5 | 15.7 | 0.85× |
| `json` | Parse and serialize 70,000 records (labeled 5.4 MB in the release table) | 124.6 | 107.2 | 0.86× |
| `tokenize` | Tokenize about 200 KB with sticky regular expressions | 2.9 | 2.5 | 0.86× |
| `fib` | Recursive `fib(30)` | 5.2 | 4.5 | 0.87× |
| `mapset` | Insert and remove entries in a 20,000-key Map and Set | 3.2 | 3.1 | 0.97× |
| `splitjoin` | Split and join 20,000 parts | 2.2 | 2.4 | 1.09× |
| `vdom` | Five diffs of roughly 2,000 nodes | 2.8 | 3.2 | 1.14× |
| `typed` | Five passes over 1 million Float64Array elements | 4.3 | 5.3 | 1.23× |
| `alloc` | Allocate 300,000 objects | 8.9 | 12.6 | 1.42× |
| `concat` | Append 20,000 strings | 0.4 | 0.6 | 1.50× |
| `template` | Render a 1,000-row HTML table | 0.1 | 0.3 | 3.00× |

### Showcase and Classic

Showcase measures cold start from process launch to exit. Node took 3.1 times as long to start
and 2.7 times as long on the crypto and gzip task. Verve's resident memory (RSS) was 44.5% lower
at the end of the workloads. Classic uses the same warm-up and timing protocol as P60.
Verve took less time on `splay` and more on the other four cases.

| Workload | Node | Verve | Verve / Node |
|---|---:|---:|---:|
| Showcase cold start (`-e 1+1`) | 101.11 ms | 32.70 ms | 0.32× |
| Showcase native crypto and gzip (about 256 KiB) | 1.93 ms | 0.71 ms | 0.37× |
| Showcase JSON (10,000 records) | 6.42 ms | 6.56 ms | 1.02× |
| Showcase RSS | 53.3 MiB | 29.6 MiB | 0.56× |
| Classic `splay` | 11.8 ms | 8.7 ms | 0.74× |
| Classic `navierstokes` | 3.9 ms | 4.5 ms | 1.15× |
| Classic `raytrace` | 5.1 ms | 19.6 ms | 3.84× |
| Classic `richards` | 10.1 ms | 42.5 ms | 4.21× |
| Classic `deltablue` | 5.7 ms | 50.0 ms | 8.77× |

### Distribution and runtime behavior

| Dimension | Node.js v22.21.1 | Verve CLI v0.2.1 |
|---|---|---|
| Windows x64 footprint | About 80 MiB or more, including npm | 32.81 MiB for one executable |
| TypeScript (`.ts`, `.mts`, `.cts`) | Type stripping and experimental transforms | `oxc` strips types and automatically transforms syntax that needs code generation |
| Package installation and permissions | Separate npm tool, lifecycle scripts allowed by default | Built-in `verve install` skips lifecycle scripts. Runtime access requires permissions. |
| `test262` differential check | — | `t0` and `t2-eager` agreed on 47,536 of 47,536 cases in `language` and `built-ins`, with zero panics |

The footprint comparison covers different package contents. The differential check measures
agreement between two Verve execution modes. Both can agree on a failing test.

### Sources and reproduction

The tables preserve the [README figures for CLI v0.2.1](https://github.com/Quorafind/verve/blob/d8e222d1a113cda5367a03afea87cc6110c5aa3c/README.md).
The [changelog](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/CHANGELOG.md) also reports the Showcase JSON result.
[JS performance notes](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/electron/perf-js.md) explain the method and include other builds.
For example, the `e9ec15893` run used `-e 0` for cold start and measured `sort` at 79.4 ms.
See the [CLI guide](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/verve-cli.md) and [JIT verification notes](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/jit-v2/08-verification.md)
for runtime behavior and differential testing.

From the repository root, use PowerShell with the specified `node` and JIT-enabled `verve`
executables on PATH. The following commands run [P60](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/scripts/js-bench/bench.js),
[Classic](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/scripts/js-bench/classic.js) and the [Showcase comparison](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/examples/showcase/node/05-bench-vs-node/compare.mjs).
[Showcase workloads](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/examples/showcase/node/05-bench-vs-node/bench.mjs) include additional cases
for which the release notes give no timings.

```powershell
foreach ($suite in 'scripts/js-bench/bench.js', 'scripts/js-bench/classic.js') {
    foreach ($case in (node $suite --list | ConvertFrom-Json)) {
        $nodeTimes = @()
        $verveTimes = @()
        foreach ($round in 1..5) {
            $nodeTimes += (node $suite $case | ConvertFrom-Json).$case
            $verveTimes += (verve run $suite $case | ConvertFrom-Json).$case
        }
        [pscustomobject]@{
            Case = $case
            Node_ms = ($nodeTimes | Sort-Object)[2]
            Verve_ms = ($verveTimes | Sort-Object)[2]
        }
    }
}
node examples/showcase/node/05-bench-vs-node/compare.mjs --runs 5
```

## 简体中文

**Verve CLI v0.2.1（JIT v2）与 Node.js v22.21.1（V8）** 在同一台 Windows 10 x64 电脑上测试，
处理器为 Ryzen 9 7950X，Verve 使用 Rust 1.95 构建。耗时取五轮中位数。
这些历史数据仅适用于对应版本和测试环境。该版 JIT 在 `x86_64` 上生成原生机器码，
`aarch64` 构建使用 T0 解释器。

### P60 JavaScript 吞吐量

14 项测试中，Verve 有 **8 项耗时较短，6 项耗时较长**。每轮为每项测试启动新进程，
先预热一次，再计时一次。比值为 Verve 耗时除以 Node 耗时，低于 1 表示 Verve 用时更少。
脚本将耗时四舍五入到 0.1 毫秒，因此 `template` 等短任务即使只差零点几毫秒，比值也可能很大。

| 测试项 | 工作负载 | Node（毫秒） | Verve（毫秒） | Verve / Node |
|---|---|---:|---:|---:|
| `oo` | 调用方法 100 万次 | 2.1 | 1.0 | 0.48× |
| `sort` | 排序 100 万个数字 | 166.0 | 86.9 | 0.52× |
| `regex` | 对 5,000 行文本进行正则匹配与替换 | 1.3 | 0.8 | 0.62× |
| `closure` | 对 100 万个值执行 map、filter 和 reduce | 18.5 | 15.7 | 0.85× |
| `json` | 解析并序列化 7 万条记录（发布表标注为 5.4 MB） | 124.6 | 107.2 | 0.86× |
| `tokenize` | 用粘性正则表达式对约 200 KB 源码分词 | 2.9 | 2.5 | 0.86× |
| `fib` | 递归计算 `fib(30)` | 5.2 | 4.5 | 0.87× |
| `mapset` | 在含 2 万个键的 Map 和 Set 中插入和删除条目 | 3.2 | 3.1 | 0.97× |
| `splitjoin` | 拆分并拼接 2 万段字符串 | 2.2 | 2.4 | 1.09× |
| `vdom` | 对约 2,000 个节点做 5 轮差异比较 | 2.8 | 3.2 | 1.14× |
| `typed` | 遍历含 100 万个元素的 Float64Array 共 5 轮 | 4.3 | 5.3 | 1.23× |
| `alloc` | 分配 30 万个对象 | 8.9 | 12.6 | 1.42× |
| `concat` | 追加字符串 2 万次 | 0.4 | 0.6 | 1.50× |
| `template` | 渲染 1,000 行 HTML 表格 | 0.1 | 0.3 | 3.00× |

### Showcase 与 Classic

Showcase 冷启动从启动进程计时到进程退出。Node 的冷启动耗时是 Verve 的 3.1 倍，
原生加密与 gzip 压缩耗时是 Verve 的 2.7 倍。完成各项任务后，Verve 的驻留内存（RSS）低 44.5%。
Classic 使用与 P60 相同的预热和计时方法。Verve 在 `splay` 上用时更少，其余四项用时更长。

| 工作负载 | Node | Verve | Verve / Node |
|---|---:|---:|---:|
| Showcase 冷启动（`-e 1+1`） | 101.11 ms | 32.70 ms | 0.32× |
| Showcase 原生加密与 gzip 压缩（约 256 KiB） | 1.93 ms | 0.71 ms | 0.37× |
| Showcase JSON（1 万条记录） | 6.42 ms | 6.56 ms | 1.02× |
| Showcase 驻留内存 | 53.3 MiB | 29.6 MiB | 0.56× |
| Classic `splay` | 11.8 ms | 8.7 ms | 0.74× |
| Classic `navierstokes` | 3.9 ms | 4.5 ms | 1.15× |
| Classic `raytrace` | 5.1 ms | 19.6 ms | 3.84× |
| Classic `richards` | 10.1 ms | 42.5 ms | 4.21× |
| Classic `deltablue` | 5.7 ms | 50.0 ms | 8.77× |

### 发行体积与运行时行为

| 维度 | Node.js v22.21.1 | Verve CLI v0.2.1 |
|---|---|---|
| Windows x64 体积 | 含 npm，约 80 MiB 或更多 | 单个可执行文件 32.81 MiB |
| TypeScript（`.ts`、`.mts`、`.cts`） | 支持类型擦除和实验性语法转换 | `oxc` 优先擦除类型，遇到需要生成代码的语法时自动转换 |
| 依赖安装与权限 | 独立的 npm 工具，默认允许运行生命周期脚本 | 内置 `verve install` 跳过生命周期脚本，运行时访问资源须有相应权限 |
| `test262` 差分检查 | — | `language` 和 `built-ins` 中的 47,536 项测试在 `t0` 与 `t2-eager` 下全部一致，零 panic |

两边统计的发行包内容不同。差分检查只衡量 Verve 两种执行模式的结果是否一致。
同一条测试在两种模式下都失败，也会计为一致。

### 数据来源与复现

表格保留了 [CLI v0.2.1 的 README 数据](https://github.com/Quorafind/verve/blob/d8e222d1a113cda5367a03afea87cc6110c5aa3c/README.md)，Showcase 的 JSON 成绩来自[更新日志](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/CHANGELOG.md)。
[JS 性能记录](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/electron/perf-js.md)说明了测试方法，也收录了其他构建的数据。
例如 `e9ec15893` 使用 `-e 0` 测试冷启动，`sort` 用时 79.4 毫秒。
运行时行为与差分测试分别见 [CLI 指南](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/verve-cli.md)和 [JIT 验证说明](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/docs/jit-v2/08-verification.md)。

请在仓库根目录打开 PowerShell，确保 PATH 中的 `node` 和启用 JIT 的 `verve` 均为上文所列版本。
以下命令依次运行 [P60](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/scripts/js-bench/bench.js)、[Classic](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/scripts/js-bench/classic.js)
和 [Showcase 对照测试](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/examples/showcase/node/05-bench-vs-node/compare.mjs)。
[Showcase 脚本](https://github.com/Quorafind/verve/blob/46006cd61ab0b2aa7a3a742a0e96450d7e485459/examples/showcase/node/05-bench-vs-node/bench.mjs)还包含发布记录中没有列出耗时的其他测试项。

```powershell
foreach ($suite in 'scripts/js-bench/bench.js', 'scripts/js-bench/classic.js') {
    foreach ($case in (node $suite --list | ConvertFrom-Json)) {
        $nodeTimes = @()
        $verveTimes = @()
        foreach ($round in 1..5) {
            $nodeTimes += (node $suite $case | ConvertFrom-Json).$case
            $verveTimes += (verve run $suite $case | ConvertFrom-Json).$case
        }
        [pscustomobject]@{
            Case = $case
            Node_ms = ($nodeTimes | Sort-Object)[2]
            Verve_ms = ($verveTimes | Sort-Object)[2]
        }
    }
}
node examples/showcase/node/05-bench-vs-node/compare.mjs --runs 5
```
