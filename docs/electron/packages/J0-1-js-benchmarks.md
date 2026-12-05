# J0-1 经典基准套件与基线记录

**依赖**：无  **规模**：S  **修改**：`scripts/js-bench/classic.js`、`scripts/js-bench/run.sh`、`docs/electron/perf-js.md`

## 目标

为 JIT v2 补齐跨阶段对比用的经典 JS 基准（见 `docs/jit-v2/08-verification.md`「性能门」与 `09-stages.md` J0-1），让 `scripts/js-bench/run.sh` 能一键运行并在现有引擎（`main` 基线）上记录初始数据，作为 J1–J9 的回归与提速参照。

现有 `scripts/js-bench/bench.js` 已含 14 项 P60 套件（其中包括 `json` 与 `vdom`）。本包新增 5 项经典基准：

- `richards`：OS 任务调度器模拟（对象、状态机、方法分派）
- `deltablue`：单向约束求解器（类层次、规划、方法调用）
- `raytrace`：标量浮点光线追踪（向量运算、短命对象分配）
- `navierstokes`：二维流体网格求解（稠密数组与密集浮点循环）
- `splay`：伸展树高频插入与删除（GC 分配与存活率压力）

## 背景（先读）

- `docs/jit-v2/08-verification.md`（性能门）与 `docs/jit-v2/09-stages.md`（J0）
- `scripts/js-bench/bench.js`、`scripts/js-bench/run.sh`
- `docs/electron/perf-js.md`（测量条件、负载采样与记录格式）

## 要做的事

1. 新增 `scripts/js-bench/classic.js`：
   - 遵循与 `bench.js` 相同的 CLI 约定：`--list` 输出 JSON 测试名数组；不带参数跑全部；传 `<test>` 跑单项并输出单行 JSON `{ "<name>": <ms> }`。
   - 5 项基准均为自行实现的清晰、确定性 JS 代码（不抄袭许可证受限源码），每项带结果校验（checksum/断言），保证 Node 22 与 Verve 算出相同结果。
   - 规模调整到在 Node 22 上单次约 1–30 ms、在现有 Verve 上单次在 20 ms–3 s 之间，不会触发 300 s 超时，且有足够区分度。
   - 每项预热 1 轮后再用 `performance.now()` 计时 1 轮，与 `bench.js` 一致。
2. 更新 `scripts/js-bench/run.sh`：
   - 新增 `--classic` 选项（与现有 `--scaling` 同级），切换到 `classic.js` 复用相同的多进程中位数/最好值与 Node 对比表格输出。
   - 不改变默认模式（P60 14 项）和 `--scaling` 的任何行为。
3. 在现有引擎上采集基线：
   - 用 `cargo build --release --bin verve --no-default-features --features wasm,jit` 构建。
   - 测量前后采集 5 次 `Get-Counter '\Processor(_Total)\% Processor Time'` CPU 负载。
   - 运行 `bash scripts/js-bench/run.sh --classic --runs 5 <verve.exe> node`，将基线表格与条件追加到 `docs/electron/perf-js.md`（新建「J0-1」一节）。

## 验收

- `node scripts/js-bench/classic.js --list` 列出 5 项测试；`node scripts/js-bench/classic.js` 与 `<verve.exe> run --no-code-cache scripts/js-bench/classic.js` 均成功退出（exit 0，所有校验通过）。
- `bash scripts/js-bench/run.sh --classic --runs 5 <verve.exe> node` 正常产出 Markdown 表格。
- `bash scripts/js-bench/run.sh --only template --runs 2 <verve.exe> node` 确认默认 P60 模式未受破坏。
- `docs/electron/perf-js.md` 已记录 J0-1 基线表与机器负载。
- `bash scripts/style-check.sh` 通过。

## 不做

不改动引擎代码；不改 `bench.js` 既有 14 项的测试体与规模；不实现 `J0-3`（Linux Fuzzilli）。

## 状态

基准实现已完成（`scripts/js-bench/classic.js` 与 `scripts/js-bench/run.sh --classic`）：

- `node scripts/js-bench/classic.js --list` 输出 `["richards","deltablue","raytrace","navierstokes","splay"]`。
- Node v22.21.1 实测全套 5 项均通过确定性结果断言（exit 0），单次耗时：`richards` 10.2 ms、`deltablue` 5.6 ms、`raytrace` 5.8 ms、`navierstokes` 3.9 ms、`splay` 9.1 ms（均落入 2–30 ms 目标区间）。
- `bash -n scripts/js-bench/run.sh` 语法检查通过，`--scaling` 与 `--classic` 互斥校验正常，`scripts/style-check.sh` 输出 `style: ok`。
- 已完成全部验收：release `verve.exe`（`--no-default-features --features wasm,jit`，24,991,232 字节）在低负载下（测前 CPU 5.9–12.2 %、测后 5.6–11.4 %）通过 `run.sh --classic --runs 5` 采集完整基线（`richards` 131×、`deltablue` 181×、`raytrace` 111×、`navierstokes` 26×、`splay` 21×），已写入 `docs/electron/perf-js.md`；`run.sh --only template --runs 2` 确认默认 P60 套件正常。
