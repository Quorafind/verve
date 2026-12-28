# 派发模板

把下面这段发给实现者（DeepSeek），只替换 `<PXX>` 和包文件名。

---

你在 Verve 仓库（`F:\dev\sandbox-v2\verve`，Rust，Boa 引擎上的 JS 运行时）里实现一个工作包。
项目目标：让 Verve 能直接替换 Electron——一切 Electron/Node/Web API 都是 Rust 原生函数，DOM 由
`crates/verve-dom` 持有，GPUI 负责布局绘制；最终二进制约 32 MB（含 JIT，硬上限 40 MB，2026-11-07 起）。

请按顺序阅读：
1. `docs/electron/README.md`（总体方案、原则、架构、里程碑）
2. `docs/electron/conventions.md`（分支、代码、测试、commit 约定——必须遵守）
   和 `docs/electron/style.md`（代码风格：一个工具箱、命名、文件结构、注释、规模上限——必须遵守）
3. `docs/electron/packages/P02-skeleton-and-contracts.md`（线程与消息契约）
4. `docs/electron/packages/<PXX-文件名>.md`（你的任务书）
5. 任务书「背景（先读）」里列出的每个源文件

然后：
- 从最新 `main` 切分支 `electron/<pxx-短名>`。
- 严格按任务书的「接口契约」实现；契约确需修改，先单独提交一个只改 `docs/electron/` 的 commit 并说明原因。
- 只改任务书「修改」一栏允许的范围。
- 完成「验收」里的每一条，贴出命令和输出；贴 `scripts/size-report` 的体积增量（P01 合并后）。
- 在任务书末尾「状态」一节写：完成了什么、没完成什么、已知问题、给其他包的备注。
- 代码必须精炼且与全仓库风格一致：遵守 `style.md` 与 `conventions.md`「精炼」；只用 `verve::native` 这一套工具，缺的加进去，不写副本。
- 结束前自查：`cargo fmt --all --check`、`bash scripts/style-check.sh`、`cargo clippy -p <crate> --all-targets -- -D warnings` 全部通过。合并前总控按 `review.md` 审查，不过的会退回。
- 不确定 Electron 的真实行为时，以 Electron 39 官方文档为准，并在 PR 里注明依据；拿不准就把问题列出来，不要猜着实现。

---

## 派发批次建议

| 批次 | 可同时派发 |
|---|---|
| 1 | P02、P01、P03、P22、P23、P25 |
| 2（P02 合并后） | P00、P10、P11、P12、P14、P17、P20、P34（P30 的 spike 已完成：可行） |
| 性能 A（与批次 2 同时） | P60、P61、P62、P63 |
| — | 小重构：批次 2 合并约 3 个后插入（如 P10+P12+P13 之后收拢 API 样板） |
| **R1** | M0+M1 重构关卡（通过后再派发批次 3 的渲染器部分） |
| 3 | P13、P21、P30、P24、P43 |
| 性能 B（P60、P61 合并后，与批次 3 同时） | P64、P65、P66（P66 的调用帧部分在 P65 合并后再合）；P67 在 P62 合并后即可派发 |
| 性能 C（P64–P67 合并后） | P68、P69、P70、P71、P72，之后 P73、P74、P75（P69 与 P70 都碰 `vm/call_frame/` 与 `vm/jit/`，P72 也碰 `vm/jit/`：按文件分开，冲突时后合并者 rebase） |
| 性能 D（P69、P75 合并后） | P76、P77、P78、P79（P76 与 P78 都碰 `vm/jit/` 与 `object/`：按文件分开，冲突时后合并者 rebase；P77 碰 `vm/opcode/`，在 P78 之前合并为宜） |
| 性能 E（P76–P79 合并后） | P80、P81、P82、P83（P81 与 P82 都可能碰 `vm/jit/compiler.rs`：按文件分开，冲突时后合并者 rebase） |
| 批次 2 续 + 性能 F（P80–P83 合并后，2026-11-05） | P00、P10、P84（P00 与 P10 都碰 `crates/verve-electron` 与 `electron` 二进制的参数：`--headless` 由 P00 先加最小的一处，P10 并进 `Launch`；冲突时后合并者 rebase。P84 只碰 `boa/`）；P41 等 P00、P10、P12、P13、P20、P21 合并后再开（L1 才有应用可跑） |
| 批次 2 续二（P00、P10、P84 合并后，2026-11-05） | P12、P20、P34（P12 与 P20 都碰 `renderer_guest.rs`，P34 与 P12、P20 都可能往 `msg.rs` 追加变体：按函数分开，冲突时后合并者 rebase。P03 没做的两个内核钩子由用到的包补：P12 补跨 isolate 的 `MessagePort`（`src/messaging.rs`），P20 补 `ModuleSource`/`ImportMap`（`src/esm.rs`），各自单独提交）；P13 在 P12 合并后，P21 在 P12、P20 合并后，P14 与 P34 都改 `verve-gpui/src/shell.rs`，P34 合并后再派 |
| 批次 2 续三（P12、P20、P34 合并后，2026-11-06） | P13、P14、P21（三者都只往 `msg.rs` 的枚举末尾追加变体、往 `api/mod.rs` 的 `require('electron')` 加模块，冲突时后合并者 rebase。P13 与 P21 都碰 `renderer_guest.rs` 与 `webPreferences`：P13 把解析搬进 `api/web_preferences.rs`，P21 只读已有的 `preload`/`sandbox`/`contextIsolation`，缺的字段加在原处。P13 分两段派：先 `BrowserWindow`（步骤 1–5），再 `webContents`（步骤 6–9）。P21 补 P03 没做的 `create_world`/`enter_world`（单独的 `feat(kernel)` 提交）；它属 M2 的渲染器部分，按续二的安排先于 R1 开。P13 合并后插入收拢 P10/P12/P13 API 样板的小重构；R1 在 M1 其余包之后） |
| **R2** | M2 重构关卡 |
| 4 | P31、P32、P33、P35、P15、P16 |
| 4 续（P32 第二部分前半合并后，2026-11-27） | P32 第二部分后半、P36（两者都可能碰 `page_layout.rs` 与 `tests/forms.rs`：按函数分开，冲突时后合并者 rebase）；P33 在 P32 合并后（P33 与 P32 的回显都改 `dom_element.rs` 与 `renderer_guest.rs`）；P40 提前与它们并行（只依赖 P10，改新目录 `crates/verve-electron-npm/`、`verve-gpui` 的 build.rs 与启动器读 fuse 的一处、发行工作流，与 M3 不重叠；用户 2026-11-27 同意它从 npm registry 下载、从 GitHub 克隆公开仓库，不发布任何东西）；P41 在 P33 之后 |
| 4 续二（P41 评审发现，2026-11-27） | P26（安全：worker 越过页面权限；P41 合并后立即派，碰 `src/worker.rs` 与渲染器的能力设置，排在 P33 之前） |
| **R3** | M3 重构关卡 |
| 5 | P40、P42、P41（持续）|
| 5 续（R3 通过后，2026-11-28；P40 已合并） | P42 分阶段派：第一阶段只做追踪点、`scripts/temporary/electron-bench/` 与 `perf.md` 第一版，协调者在 Verve 与 Electron 39.8.10 上集中测量，数字定第二阶段的目标；P27（P26 留下的三处缺口）与它并行（P27 碰内核 `src/world.rs`/`src/esm.rs`、verve-dom 的 `Options` 与渲染器的世界，P42 碰启动流程、`verve-gpui` 的帧时间戳与新目录，按文件分开，冲突时后合并者 rebase） |
| 5 续二（P27、P42 合并后，2026-11-29） | P37（列表标记，P41 缺口 14：verve-layout 不生成 `::marker` 盒，任何应用的列表都没有圆点与序号）；协调者在 Electron 39.8.10 上跑夹具截图、在 Obsidian 上验。之后：RP 性能复盘、R4 |
| 5 续三（用户 2026-11-29 允许改 GPUI 分叉） | P44（分叉的三项：空闲不重画、驱动线程、设备移出启动关键路径；本地克隆 `E:\verve-src\zed-c` 分支 `verve/p44`，Verve 分支用 `[patch]` 指向它测量；推送要用户同意）与 P37 并行（P37 只碰 verve-layout/verve-dom 与新夹具，P44 只碰分叉与 `verve-gpui` 的 `gpu_warm.rs`/`perf.md`） |
| 5 续四（P37 第二轮发现，2026-11-29；P37 合并后） | P38（生成内容盒：`::before`/`::after` 不成盒，Obsidian 的无序列表圆点与约 50 条伪元素规则画不出）与 P39（逻辑属性全被丢掉，Obsidian 约 340 条声明；UA 样式表改用逻辑属性）并行：P38 主要碰 verve-layout 的 `flow.rs`/`tree.rs`/绘制与命中，P39 主要碰 verve-dom 的层叠与 UA 样式表，两者都可能碰 `props.rs`（`float`）：按函数分开，冲突时后合并者 rebase |
| 5 续五（P37–P39 合并后看 Obsidian，2026-11-29） | P45（CSS 遮罩：画家不认 `mask-image`，Obsidian 已完成任务的勾与搜索框图标画不出；临时做法是被图片遮罩的盒不画，合并 d79bd183b） |
| 5 续六（用户 2026-11-30：Obsidian 要 1 秒内打开） | P46 第一阶段（只加追踪点与测量脚本；渲染器从取到文档到 `DOMContentLoaded` 约 1.5–1.9 s 是大头）；与 P45 并行（P45 碰绘制，P46 碰追踪与脚本加载的计时） |
| **RP** | 性能复盘：P41 跑起 L2 应用且 P64–P66 合并后（见 README「性能线」） |
| **R4** | 发布前全仓库重构 |
| 之后 | P50 |

同一批里改同一文件的包：P10/P13 都会碰 `crates/verve-electron/src/api/`，按模块分文件即可，冲突时后合并者 rebase。
P61、P64、P65、P66 都改 `boa/core`：范围已在各自任务书里按目录分开；都要追加 `boa/SU.md`，冲突时后合并者 rebase。
性能线的包要做 release 测量，同时派发时错开测量时段，避免互相干扰（见 `conventions.md`「构建纪律」）。

## 重构 PR 的派发模板

你在 Verve 仓库做一次**只重构、不加功能**的整理。范围：<区域/包列表>。先读 `docs/electron/conventions.md` 的「精炼」「重构节奏」。
要求：行为不变（现有测试不改，只可新增）；找出这些包之间的重复样板、不一致命名、过长函数和文件、死代码并收拢；
PR 描述给出删减行数、合并了哪些重复、`cargo test --workspace` 结果和 `scripts/size-report` 前后对比。分支 `electron/refactor-<区域>`。

---

## JIT v2 派发批次（分支 `jit-v2/main`）

| 批次 | 可同时派发 | 说明 |
|---|---|---|
| JIT-1 | J0-1、J0-2、J1-1、M-1、O-1 | 零耦合起步批次：`boa_jit_abi` 骨架先由主控落位；J0-1 经典基准、J0-2 运行模式与 test262 差分脚本、J1-1 `boa_heap` 核心堆、M-1 `boa_masm` x64 编码器、O-1 `boa_mir` 核心 IR 与校验器 |
| JIT-2 | J1-2、M-2、O-2、O-3 | J1-1 合并后开 J1-2 句柄与新 `Trace`；M-1 后开 M-2；O-1 后并行开 O-2/O-3 |
| JIT-3 | J1-3、R1（并行） | J1-3 引擎接入 `boa_heap`/`RawGlobalSlot`/`ManagedCell` 桥接，R1 独立线 `boa_regex` 编译器与双特化回溯 VM（已合并） |
| JIT-4 | J1-4、R2、O-4（并行） | J1-4 `boa_engine` 显式 `&mut Heap` 构造器与建堆顺序重构；R2 `boa_regex` x86-64 正则 JIT；O-4 `boa_mir` LICM、范围分析与逃逸分析/标量替换（已合并） |
| JIT-5 | J1-5、J1-6、J2a-1（并行） | J1-5 外部与宿主显式 `&mut Heap` 构造器及 `collect_gc` 收口；J1-6 零跨堆环过渡抽象底座（`TracedValue`/`HeapVal`/`HeapObj`/`HeapBox`）与 `boa_engine/src/object/` 迁移；J2a-1 `boa_heap` sticky 分代 minor GC 与写屏障（已合并） |
| JIT-6 | J1-7、J1-8、J1-11a、J2b-2（并行） | J1-7 `environments`/`realm`/`intrinsics`/`script`/`module` 迁移；J1-8 `vm`/`native_function`/`error` 迁移；J1-11a 外围与宿主 `verve-{dom,electron,napi}`/`boa_{runtime,wintertc}` `Trace` 迁移；J2b-2 `boa_heap` 移动压缩、转发指针与 `PinGuard`（已合并至 `main`） |
| JIT-7 | J1-9、J1-10、J1-11b（并行） | J1-9 `builtins/` 核心容器与异步内建迁移；J1-10 `builtins/` 其余内建与 `object/builtins/` 核查迁移；J1-11b `verve/src` 82 处 `Trace`/闭包捕获迁移与根 `tests/` 尾巴收口（已合并至 `main`） |
| JIT-8a | J1-11c、J2b-1（并行） | J1-11c 跨模块 5 处边界残留收口；J2b-1 对象惰性 32 位身份哈希与移动安全 `ForwardTransition`/`HeapWeakMap`（已合并至 `main`） |
| JIT-8b | J1-11d、J1-11e（并行） | J1-11d 翻闸前 `&mut Heap` 全链路透传、3 个 DST 延迟内化零 `unsafe`、`BufferObject`/`verve-napi` 与 107 处 `as_js_*` 收口；J1-11e `boa_jit_abi`/`boa_heap` 翻闸核心原语（`from_symbol_addr`、`TypeId`、`owner_slab`、`HeapWeakMap` drop 钩子、GC epoch）（已合并至 `main`） |
| JIT-8c | J1-12 → J1-z1 → J1-z2 | Phase J1 全部收官：`boa_heap` 全切、`boa/core/gc` 彻底删除（净减 5,886 行，0 `boa_gc` 残留，已合入 `main`） |
| JIT-9 | J2（单包收官） | Phase J2 全部收官：分代写屏障 `mark_dirty_cell`、sticky minor GC + 幸存者复制与 `GlobalSlab` O(1) 槽回收全面启用（2,906 项高压 test262 0 差异、`splay` JIT -11.1%，已合入 `main`）；下一步 J3 对象模型（J3-A1/A2/B/C/D）→ J4 固定栈帧 → J5–J7 |
