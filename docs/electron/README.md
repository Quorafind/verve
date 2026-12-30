# Verve Electron：可直接替换的 Electron

如需在应用中使用原生侧栏、地址栏和横向标签，请参阅[可选浏览器组件](../browser-components.zh-CN.md)。默认构建不启用该扩展。

## 打包时选择渲染模式

默认的 Electron 包已启用 `renderer-process`，图形窗口和 `--headless` 都通过同一个可执行文件启动独立文档子进程，无需另行分发浏览器程序。进程分离提供崩溃隔离，不提供操作系统权限沙箱。此选项与 `browser-components` 可以分别启用。需要回退到原单进程线程模式时，显式关闭默认特性即可。

以下命令从仓库根目录执行，以 Windows x64 为例。请为 `--out` 指定新的发行目录，已有的发行目录会被重新创建。

```powershell
# 默认：独立文档渲染进程版
cargo build --locked --release -p verve-gpui --bin electron --features jit
node crates/verve-electron-npm/scripts/assemble-dist.mjs --platform win32-x64 --binary target/release/electron.exe --out target/electron-renderer/dist
target/electron-renderer/dist/electron.exe --headless tests/electron/apps/renderer-process/main.js

# 回退选项：进程内单进程线程版
cargo build --locked --release -p verve-gpui --bin electron --no-default-features --features jit
```

上面的 `--headless` 命令确认页面通过 IPC 发回的 PID 与宿主不同，并与 `webContents.getOSProcessId()` 一致。`assemble-dist.mjs` 直接复制选定的可执行文件，将该 `dist` 交给应用打包工具即可。只更换 `app.asar` 或修改应用运行参数无法切换编译特性。

`oxc-direct` 可以单独启用，仅为未启用 Node 集成且没有窗口或会话预加载脚本的网页打开 Oxc 直编。主进程和带预加载的页面沿用原处理方式。

[Electron release](../../.github/workflows/electron-release.yml) 的版本标签构建启用 JIT 和默认独立渲染进程，关闭 Oxc 直编。手动运行时，`renderer_process` 默认勾选，`oxc_direct` 默认关闭。各平台使用同一组选项。

| `renderer_process` | `oxc_direct` | 本地构建参数 |
| --- | --- | --- |
| 开 | 关 | `--features jit` |
| 开 | 开 | `--features jit,oxc-direct` |
| 关 | 关 | `--no-default-features --features jit` |
| 关 | 开 | `--no-default-features --features jit,oxc-direct` |

手动运行只生成工作流产物。各配置沿用相同的平台文件名，例如 `electron-v39.2.0-verve.7-win32-x64.zip`，校验文件为 `SHASUMS256.txt`。请将不同构建的产物分目录保存。

### 接入与排错

- 应用主脚本只在宿主运行。创建新文档时会切换渲染进程，即使沿用同一个
  `webContents`，也应在导航完成后重新读取 PID。应用级的 IPC 路由继续使用
  `webContents.id`。会话、网络请求钩子和权限回调仍由宿主管理。
- 正常导航会等待旧文档关闭存储后再打开新文档。应用若要模拟崩溃，
  用 `forcefullyCrashRenderer()` 并监听 `render-process-gone`。
  强制结束进程时不能保证未写盘的数据得到保存。
- 通过私有管道传递控制消息、可转移的消息端口和图块。单条序列化消息上限为
  80 MiB。不要依赖跨进程共享原生视频纹理句柄。
- 在源代码目录运行 `cargo test --locked -p verve-gpui --features renderer-process --test renderer_process`，
  可验证双窗口故障隔离、预加载与 IPC、端口转移、协议和权限、IndexedDB 换页读回。

### 单页与全局内存预算

Browser 和 Electron 共用 [页面预算](../../crates/verve-page/src/memory.rs)。
独立渲染模式下每份文档有自己的进程。默认每页 1024 MiB，可在启动程序前以
`VERVE_RENDERER_MEMORY_MIB` 指定整数 MiB，最小 64。此值按文档进程分别生效，
例如六个窗口分别有自己的单页预算。Windows 独立渲染版另有一层总预算。
同一宿主创建的所有渲染器及其子进程共享 `VERVE_GLOBAL_MEMORY_MIB`，
64 位默认 4096 MiB，32 位默认 2048 MiB，最小 64 MiB。
宿主本身不占这个池。两层都限制提交量，配置须在启动前设置。

- JS 堆预算为配置值的 75%，默认 768 MiB。引擎在安全点对活对象和已登记的
  外部内存执行检查，超出时先完整回收，仍超出可抛出 `RangeError`。单次过大的
  `ArrayBuffer`、`SharedArrayBuffer` 及扩容预留会在分配前拒绝。
  仍被页面引用的对象必须由页面放弃，回收器不会主动删除它们。
- Windows 独立渲染进程读入文档之前加入新 Job，同时限制进程和该 Job 的累计
  在用提交量。限制包括同进程里的 Worker 和原生分配。内存不足时系统可拒绝分配，
  不可恢复的原生分配失败可能令该渲染进程退出。应用可监听 `render-process-gone`，
  不应依赖退出原因一定为 `oom`。配置无效或无法加入 Job 会拒绝启动该页。
- 线程版和其他平台只有文档 JS 预算。JS 预算不覆盖所有 Worker、图形资源或
  主进程中的数据。Windows Job 也不等于驻留内存上限，不追溯加入前的开销。
  应用持有的 IPC 副本、大图片、原生对象和未保存的编辑状态需要应用自身管理。

应用应在重要状态变化时保存草稿，避免把终止回调当作唯一保存时机。
[复测两页的内存隔离](../../scripts/browser-bench/README.md#单页内存上限和存活窗口)
可以核对活引用、清除引用和拒绝过大申请之后的行为。

Windows 上，真正隐藏、允许后台节流、空闲至少一秒且没有待处理工作的窗口，
可在等待消息时原址压缩可获益的独占大数组。窗口保留文档、脚本对象和提交额度。
下一个 IPC 请求或显示事件到来时先还原，再执行页面任务。设置
`backgroundThrottling: false`、活跃媒体、未完成的请求或计划中的定时器会阻止压缩。
只有 `show: false` 时，页面初始仍可绘制。若应用要求初始页面也隐藏，
使用 `paintWhenInitiallyHidden: false`。这种内存内恢复不能跨导航、卸载、崩溃或退出。

### 接近总额度时的回收顺序

Windows 独立渲染版在已有事件循环的安全点读取同一宿主全部渲染器的当前提交量，
每页最多每 500 ms 读取一次。读取不可用时，保留原有硬限额与常规空闲回收。

- 达到 70% 时，先归还可重建的视口外解码图、空闲堆块和分配器缓存。
- 达到 85% 时，优先对后台及空闲页面执行完整回收，提前清理隐藏页的可重建资源。
- 达到 93% 时，允许活动页在任务结束后回收。Browser 也会请求提前冻结符合条件
  的后台页。不会为此强制终止页面。各档退级留 5 个百分点余量，同档回收通常
  至少间隔 10 秒，临界档至少 3 秒。

正常隐藏约 1 秒后，允许节流的 Electron 页面在加载和媒体条件允许时会清理
布局、JIT、图片等缓存，有定时器的页面仍继续调度。Browser 和 Electron
共享快速切换策略。刚恢复可见且停留不足 2 秒又隐藏时，先清视口外可重建图片，
在本次隐藏满 2 秒后才安排深度清理。后台脚本不会延长这段时间。首次隐藏、
正常停留后隐藏仍沿用原来时限。观察到 70% 压力即取消宽限，达到 85% 时
符合条件的隐藏页可立即清理。显式冻结无需等待。

深度清理后可能需要从原始文档字节重新解码静态图。
无截止时间、可停止轮询的页面才进一步冷藏数组，适用范围包括
大块独占 ArrayBuffer 和普通 JS 数组中整页为相同标量的部分。两者都保留提交额度。
任何活对象都可能持续占用预算。单次突发分配仍可能先遇到系统硬限。

### 多窗口的内存与回收

Browser 和 Electron 都用 Boa 回收 JS 对象。共用的
[`IdleSweep`](../../crates/verve-page/src/idle.rs) 在页面没有加载、动画和滑动时安排一次空闲清理。
前台空闲期为两秒，后台可以提前回收。脚本需要的活对象仍然保留。
文档空闲清理在一次完整 GC 标记时解除 JIT 机器码与反馈向量的缓存引用。
挂起的生成器仍可保留必要的向量数据。需要把映射字节码重新绑定到惰性桩时，
迁移完成后还会再回收一次。普通运行时的 GC 不主动解绑这些热缓存。
应用主线程没有 DOM，使用同一计时逻辑清理运行时。
Browser 的标签休眠和冻结条件不应用于 Electron 的隐藏窗口。

Windows 独立渲染构建复用 Browser 的系统堆回收钩子和 MSVC 延迟导入规则。
每个文档仍有独立的地址空间、JS 堆和生命周期。应用若保留大量隐藏窗口，
请用[多窗口复测](../../scripts/browser-bench/README.md#electron-多窗口内存)分别检查
宿主和整树的专用提交、私有工作集以及关闭后的存量。无头运行和 GPUI 分开测量。

GPUI 版 Browser 和 Electron 共用 WebView 的窗口可见性处理。隐藏或最小化窗口时，
WebView 保留最新页面数据，释放可重建的绘制计划和页面纹理。Windows D3D11
还会把交换链和深度目标缩到 1×1，首次绘制或重新显示时按当前尺寸恢复。
失焦不会触发这套回收。应用设置的 `backgroundThrottling` 仍决定隐藏期间的页面更新。
要验证恢复后的内容，可运行[显隐循环](../../scripts/browser-bench/README.md#electron-隐藏和恢复窗口)。
在 Windows 上还可用原生窗口检查隐藏恢复和最小化期间更新的图块。

```powershell
cargo test --locked -p verve-gpui --features renderer-process --test window hidden_surface:: -- --ignored --test-threads=1
```

## 早期设计和交付计划

> 下文保留最初的线程架构和体积预算。当前默认构建及其回退方式见上方打包说明。

> 本目录是 **Verve 替换 Electron** 的总体方案和分包任务书。每个 `packages/Pxx-*.md` 是一个可独立交付的工作包，
> 写给实现者（DeepSeek）看：目标、要改的文件、接口契约、步骤、验收、不做什么。
> 动手前先读完本文和 [`conventions.md`](conventions.md)。

## 1. 目标

用户把项目里的 `electron` 依赖换成 Verve 的（`npm i -D electron@npm:@verve/electron`，或直接把
`node_modules/electron/dist` 换成 Verve 的发行目录），**不改一行应用代码**，`npx electron .`、
electron-builder / electron-forge 打包出来的应用照常运行。

| 指标 | 目标（Windows x64 release，strip 后） | 说明 |
|---|---|---|
| 运行时二进制 `electron.exe` | **≈ 32 MB，含 JIT**（硬上限 **40 MB**，2026-11-07 定，见下注） | Electron 本身约 180 MB |
| JavaScript 层 | **≈ 10 MB** | 应用自己的 `app.asar` + 代码缓存；**Verve 不内置任何 JS 垫片** |
| 冷启动到首帧（electron-quick-start，热代码缓存） | ≤ 250 ms | |
| 单窗口空闲内存 | ≤ 60 MB | Electron 约 150 MB |
| `ipcRenderer.invoke` 往返 p50 | ≤ 0.2 ms | 线程间通信，不跨进程 |
| 2000 行列表滚动 | 60 fps | GPUI 绘制 + 分区增量 |

**体积实测（2026-11-02，Windows x64，strip + fat LTO）**：

| 部分 | 实测 | 来源 |
|---|---:|---|
| Verve 核心（Electron 特性组合） | 17.8 MB | P01（35.8 MB → 17.8 MB） |
| GPUI（一个窗口画一行字的增量） | +6.1 MB | P30 spike |
| verve-dom | ≈ +2 MB | 估计，待 P02 接入后实测 |
| **合计（不含 JIT）** | **≈ 26 MB** | |
| JIT（可选） | +5.9 MB | P01；数值热循环快约 8 倍 |

**决定（2026-11-02，用户）：硬上限 34 MB，JIT 默认开启**——性能优先，约 32 MB，仍约为 Electron 的 1/5。原 20/24 MB 目标作废。
**决定（2026-11-07，用户）：硬上限提到 36 MB（`--max-bytes 37748736`）**，同时在 GPUI fork 里关掉 Verve 用不到的图片解码器（dds/exr/ff/hdr/pnm/qoi/tga/tiff/rayon，估计省 250–350 KB）。原因：布局批次（P15/P16/P30，之后 P31–P35）开工时只剩 1.03 MB。
**决定（2026-11-07 晚，用户）：硬上限再提到 40 MB（`--max-bytes 41943040`）**。原因：P15、P30、P43、P31、P16 合并后 `electron.exe` 为 36,822,016 字节，36 MB 下只剩 0.93 MB，而剩下的 P24、P32、P33、P35 与 P43 第二阶段估计要 2–3 MB（近几个包各 +0.46–0.72 MB）。压缩放到 R3/R4 重构关卡；GPUI fork 关解码器的计划不变。
继续压缩仍然是 P42 的工作（腾出余量）：`wasm` 关闭（−0.7 MB）、
依赖试 `opt-level = "z"`、归属 4.4 MiB 未归属的 `.rdata`。详见 [`size.md`](size.md)（P01 合并后可见）。

## 2. 原则（不可违反）

1. **一切都是 Rust 原生**。Electron 的每个模块、类、方法都是 Boa 上的原生函数，和 Verve 现有的 Node
   模块一样；不允许写一段 JavaScript 来"模拟" Electron 或浏览器（README 第一段的原则）。
2. **DOM 由 verve-dom 持有，布局由 verve-layout 在渲染器线程完成，GPUI 只负责绘制与文字整形**。没有 Chromium、没有 WebView。
   verve-dom 产出 `Snapshot` → `verve-layout`（taffy + 自研行内排版，文字度量走 GPUI 的 `TextSystem`）算出盒子并
   生成 `DisplayList` → GPUI 线程按序回放。布局在 JS 所在线程同步完成，所以脚本改完 DOM 立刻读
   `getBoundingClientRect`/`offsetHeight` 就是对的（CodeMirror 这类应用的硬性需求）。
   不用"每个 DOM 节点变一个 GPUI `Div`"的做法：GPUI 的样式缺 inline、fixed/sticky、z-index、多色边框、
   复杂 grid 轨道等，而且尺寸会晚一帧。
3. **早期设计使用一个进程和多个线程**。Electron 的主进程、每个渲染进程，在这里各是一个 `verve::isolate`
   （独立线程、独立 Boa 堆、互不阻塞、panic 只结束自己）。GPUI 占用操作系统主线程。
4. **对外表现与 Electron 39 一致**：`process.versions.electron === '39.2.0'`、事件顺序、错误信息、
   默认值都以 Electron 文档和真实 Electron 的行为为准；做不到的显式抛错（`ERR_NOT_SUPPORTED`
   风格），不静默吞掉。
5. **体积是功能**。每个包新增依赖都要在 PR 里写明 release 体积增量（`P01` 提供脚本）。

## 3. 线程回退构建的总体架构

```
electron.exe（crates/verve-gpui 的 bin）
│
├─ OS 主线程：GPUI Application ── crates/verve-gpui
│     Shell：每个 BrowserWindow 一个 GPUI Window，里面一个 DomView
│     DomView：读渲染器发布的 DisplayList → 自定义 GPUI 元素按序绘制（不做布局）
│              ← 鼠标/键盘/IME/滚轮 → Input 消息发给对应渲染器
│     菜单/托盘/全局快捷键（muda / tray-icon / global-hotkey）
│
├─ 线程 "electron-main"：isolate<MainGuest>
│     verve::Runtime + require('electron') 主进程版：
│     app, BrowserWindow, webContents, ipcMain, dialog, Menu, Tray, shell, clipboard,
│     nativeTheme, nativeImage, screen, protocol, session, net, Notification,
│     powerMonitor, safeStorage, globalShortcut, utilityProcess, systemPreferences …
│     Node 全部模块（含真实的 child_process，P17）
│
├─ 线程 "renderer-<id>"（每个 webContents 一个）：isolate<RendererGuest>
│     verve::Runtime + verve_dom::install(...) + verve-layout + require('electron') 渲染进程版：
│     DOM 变化 → 同步布局（taffy + 行内排版）→ DisplayList 放进 RendererView
│     ipcRenderer, contextBridge, webFrame, webUtils
│     页面加载管线（HTML、<script>、<link>、<img>、@font-face、ESM）
│     preload；contextIsolation=true 时 preload 在独立 Realm（P21）
│
└─ Hub（Arc，crates/verve-electron/src/hub/）
      所有线程间消息的路由表：WindowId ↔ ContentsId ↔ isolate 句柄 ↔ GPUI 窗口
```

线程与消息的**精确契约**在 [`P02`](packages/P02-skeleton-and-contracts.md) 里定义，所有包都按它通信。
关键规则：

- 主进程线程**永远不同步等待**渲染器或 Shell；只有渲染器可以同步等主进程（`ipcRenderer.sendSync`）。
  这条单向规则保证不会死锁。
- Shell（GPUI）线程不执行任何 JavaScript，只读快照、发消息。
- 跨线程传 JS 值一律用 Verve 的结构化克隆（`verve::clone::Cloned`，P03 开放），不传 JSON 字符串。

## 4. 代码布局

```
crates/
  verve/              Verve 内核：只允许 P03、P11、P12、P14、P17、P20、P21、P42、P62、P67、P68 修改（P12、P20 只补 P03 留下的跨 isolate `MessagePort` 与 `ModuleSource`/`ImportMap`；P21 只补 P03 留下的 `create_world`/`enter_world`、带宿主路径的 `File` 与跨 world 的监听器顺序；P14 只把 `crates/verve/src/crypto.rs` 的 AES 辅助函数经 `verve::crypto_primitives` 公开）（P42 还可改 crates/boa/core/gc；性能线 P61、P62、P64–P66、P68–P75 可改 crates/boa/core 的 engine 与 string；都需记入 crates/boa/SU.md）
  verve-dom/          已有：无头 DOM + CSS 层叠（P22–P25 补齐）
  verve-asar/         新：app.asar 读取器与 `verve::vfs::Overlay` 实现（P11），只依赖 verve
  verve-electron/     新：Electron API、Hub、主进程/渲染器 Guest、无头 Shell（依赖 verve-asar；纯逻辑库，无 bin）
  verve-layout/       新：布局引擎（taffy + 行内排版 + 层叠上下文 → DisplayList），不依赖 GPUI（P30/P31）
  verve-gpui/         新：`electron` 二进制（src/bin/electron.rs）、GPUI Shell、DomView（回放 DisplayList）、TextMeasurer 的 GPUI 实现、输入桥接、菜单托盘
  verve-electron-npm/ 新：npm 包模板与平台包脚本（P40，非 Rust）
docs/electron/        本方案
tests/electron/       夹具应用与无头验收（P00）
```

GPUI 版本：与 Rebon 实际使用的同一个 fork（`Quorafind/zed-c`，P30 调研时为 `e679b51`），在 workspace 里锁 rev，
由 P02 决定并写入 `Cargo.toml` 注释。渲染器线程用应用共享的 `Arc<TextSystem>` 与已公开的 `WindowTextSystem::layout_line`
整形文字，**无需补丁**（P30 spike 已验证，见 [`spikes/p30-text-measurement.md`](spikes/p30-text-measurement.md)）；
fork 只需两处一个字的可见性补丁：`Window::with_element_opacity`、`WindowTextSystem::finish_frame` 改 `pub`（P30 负责）。**verve 根 crate、verve-electron、verve-layout 都不得依赖 GPUI**；只有 `verve-gpui` 依赖。

## 5. 里程碑与依赖

```
M0 地基      P00 夹具/无头验收   P01 体积预算   P02 骨架与契约   P03 内核开放接口
               │                                 │                  │
M1 主进程    P10 启动器/app ─ P11 asar/VFS ─ P12 IPC ─ P13 BrowserWindow/webContents
             P14 系统集成A   P15 菜单托盘快捷键   P16 protocol/session/net   P17 child_process
               │
M2 渲染器    P20 页面加载管线 ─ P21 preload/contextBridge
             P22 CSS 补齐   P23 DOM 补齐   P24 编辑与输入法   P25 canvas/图片解码
               │
M3 布局/GPUI P34 Shell 窗口 ─ P30 盒模型布局与绘制 ─ P31 行内排版与文本 ─ P32 输入与表单控件
             P33 增量渲染与帧调度   P35 图片/SVG/canvas 表面   P36 元素几何
               │
M4 交付      P40 npm 包与发行布局   P41 兼容矩阵与真实应用   P42 性能与启动   P43 调试替代
后续         P50 N-API 原生模块

性能线（与批次 2 起并行，见下文「性能线」）
             P60 JS 基准与剖析 ─ P61 超线性内建   P62 CJS 代码缓存   P63 electron 可带 JIT
               │
             P64 字符串/正则/JSON   P65 对象/集合/类型化数组   P66 JIT 覆盖扩展   P67 CLI 默认开缓存
               │
             P68 评审积压修正   P69 调用与构造   P70 迭代器   P71 rope 字符串   P72 JIT 类型化数组 length
             P73 内建借用重入   P74 字符串后续   P75 原型内联缓存失效
               │
             P76 JIT 类型化数组元素   P77 vm/object 借用重入   P78 构造器初始形状   P79 两处小修
               │
             P80 整数转换与 TCP 测试   P81 JIT 类型化数组编译时间   P82 Map 条目解构   P83 UTF-16 rope 追加
               │
             P84 调用帧瘦身与编译代码直接调用 ─ RP 性能复盘
```

| 包 | 名称 | 依赖 | 可并行 | 规模 |
|---|---|---|---|---|
| [P00](packages/P00-fixtures-and-headless.md) | 夹具应用与无头验收 | P02 | ✓ | M |
| [P01](packages/P01-size-budget.md) | 体积预算与 release 配置 | — | ✓ | S |
| [P02](packages/P02-skeleton-and-contracts.md) | 骨架、线程与消息契约 | — | **先做** | M |
| [P03](packages/P03-kernel-hooks.md) | Verve 内核开放接口 | — | ✓ | M |
| [P10](packages/P10-launcher-and-app.md) | 启动器与 `app` 生命周期 | P02 | | M |
| [P11](packages/P11-asar-vfs.md) | asar 与虚拟文件系统 | P03 | ✓ | M |
| [P12](packages/P12-ipc.md) | IPC | P02 P03 | | M |
| [P13](packages/P13-browserwindow-webcontents.md) | `BrowserWindow` / `webContents` | P02 P12 | | L |
| [P14](packages/P14-system-a.md) | dialog/shell/clipboard/theme/screen/通知/safeStorage/nativeImage | P02 | ✓ | L |
| [P15](packages/P15-menu-tray-shortcut.md) | Menu / Tray / globalShortcut | P02 P34 | ✓ | M |
| [P16](packages/P16-protocol-session-net.md) | protocol / session / net | P20 | | M |
| [P17](packages/P17-child-process.md) | 真实 `child_process` 与 `utilityProcess` | P03 | ✓ | L |
| [P20](packages/P20-page-loading.md) | 渲染器 Realm 与页面加载管线 | P02 P03 | | L |
| [P21](packages/P21-preload-contextbridge.md) | preload / contextBridge / 隔离 | P20 P12 | | L |
| [P22](packages/P22-dom-css.md) | verve-dom CSS 补齐 | — | ✓ | L |
| [P23](packages/P23-dom-tree.md) | verve-dom DOM 补齐 | — | ✓ | L |
| [P24](packages/P24-editing-ime.md) | contenteditable、输入法、拖放 | P23 | ✓ | L |
| [P25](packages/P25-canvas-images.md) | canvas 2D 与图片解码 | — | ✓ | M |
| [P26](packages/P26-worker-confinement.md) | 渲染器隔离：worker 不得越过页面的权限 | P20 P21 P41 | ✓ | S–M |
| [P27](packages/P27-realm-grants.md) | 新 realm 的能力明说：verve-dom 的 worker 授权、编号世界的模块规则、`executeJavaScript` 的解析基准 | P26 | ✓ | S–M |
| [P30](packages/P30-gpui-boxes.md) | verve-layout 盒模型布局 + DomView 绘制 | P02（布局部分）P34（绘制部分）P23 | | L |
| [P31](packages/P31-gpui-inline-text.md) | 行内排版与文本 | P30 | | L |
| [P32](packages/P32-gpui-input-controls.md) | 输入桥接与表单控件 | P30 | | M |
| [P33](packages/P33-gpui-incremental.md) | 增量渲染与帧调度 | P30 | | M |
| [P34](packages/P34-gpui-shell.md) | Shell：窗口管理 | P02 | | M |
| [P35](packages/P35-gpui-media.md) | 图片 / SVG / canvas 表面 | P30 P25 | ✓ | M |
| [P36](packages/P36-element-geometry.md) | 元素几何：`client*`、`offset*`、`offsetParent` | P30 P31 | ✓ | S |
| [P37](packages/P37-list-markers.md) | 列表标记：`::marker` 盒、`list-style`、`list-item` 计数器 | P30 P31 P33 | ✓ | M |
| [P38](packages/P38-generated-boxes.md) | 生成内容盒：`::before`/`::after` 按 `display`、`position` 与盒属性成盒 | P30 P31 P33 P37 | ✓ | M |
| [P39](packages/P39-logical-properties.md) | 逻辑属性：`*-inline-*`、`*-block-*`、`inset-inline`、逻辑圆角、`float`/`clear` 的逻辑值 | P22 P30 P37 | ✓ | M |
| [P40](packages/P40-npm-dist.md) | npm 包与发行布局 | P10 | ✓ | M |
| [P41](packages/P41-compat-matrix.md) | 兼容矩阵与真实应用 | M1–M3 | 持续 | 持续 |
| [P42](packages/P42-perf-startup.md) | 性能与启动 | M1–M3 | ✓ | M |
| [P43](packages/P43-devtools.md) | 调试替代 | P13 | ✓ | S |
| [P44](packages/P44-gpui-fork.md) | GPUI 分叉：空闲不重画、驱动线程、设备移出启动关键路径 | P42 P33 | ✓ | M |
| [P45](packages/P45-css-masks.md) | CSS 遮罩：`mask-image` 及其长写（Obsidian 已完成任务的勾、搜索框图标） | P30 P35 P38 | ✓ | M |
| [P46](packages/P46-obsidian-1s.md) | Obsidian 一秒内打开（先测量归因，再按归因优化） | P42 P44 | | L |
| [P50](packages/P50-napi.md) | N-API 原生模块（v2） | M4 | | XL |
| [P60](packages/P60-js-bench.md) | JS 基准与剖析方法 | — | ✓ | S |
| [P61](packages/P61-superlinear-builtins.md) | 超线性内建修复（`split`、`Map`/`Set` 删除、正则扫描） | — | ✓ | S |
| [P62](packages/P62-cjs-code-cache.md) | CommonJS 进代码缓存 | — | ✓ | M |
| [P63](packages/P63-electron-jit.md) | `electron` 二进制可带 JIT | P02 | ✓ | S |
| [P64](packages/P64-strings-regex-json.md) | 字符串、正则与 JSON 热路径 | P60 P61 | ✓ | L |
| [P65](packages/P65-objects-typed-arrays.md) | 对象、集合与类型化数组热路径（解释器） | P60 P61 | ✓ | L |
| [P66](packages/P66-jit-coverage.md) | JIT 覆盖扩展 | P60 P63 | | L |
| [P67](packages/P67-code-cache-default.md) | `verve run` 默认开代码缓存 | P62 | | M |
| [P68](packages/P68-correctness-backlog.md) | 评审积压的三处语义修正（`super[k]=v`、reviver 孤立代理项、模块解析的权限错误） | P64 P65 P67 | ✓ | S |
| [P69](packages/P69-call-cost.md) | 调用与构造的固定成本（帧、`new`、原生回调） | P65 P66 | ✓ | L |
| [P70](packages/P70-iterators.md) | 迭代器结果不分配对象（`for…of`、展开、解构） | P65 P66 | ✓ | M |
| [P71](packages/P71-rope-strings.md) | 字符串 `+=` 线性化（rope） | P64 | ✓ | M |
| [P72](packages/P72-jit-typed-length.md) | JIT：类型化数组 `length` 的站点缓存 | P65 P66 | ✓ | S |
| [P73](packages/P73-reentrant-borrows.md) | 内建对象调用用户代码时仍借用着自身（重入 panic） | P70 | ✓ | S |
| [P74](packages/P74-string-followups.md) | 字符串后续：数字转字符串、rope 叶子合并、字符串迭代 | P70 P71 | ✓ | S–M |
| [P75](packages/P75-prototype-inline-cache.md) | 原型属性的内联缓存在原型变化后不失效（读到旧槽、越界 panic） | P70 P72 | ✓ | S–M |
| [P76](packages/P76-jit-typed-elements.md) | JIT：类型化数组元素读写内联 | P72 P75 | ✓ | M |
| [P77](packages/P77-reentrant-borrows-vm.md) | 借用重入排查：`vm/`、`object/`、`environments/` | P73 P75 | ✓ | S–M |
| [P78](packages/P78-constructor-initial-shape.md) | `new` 出来的对象直接用构造器的最终形状 | P69 P75 | ✓ | M |
| [P79](packages/P79-small-fixes.md) | 两处小修：`worker::wait` 漏等、`matchAll` 迭代器抛错后不结束 | P69 P73 | ✓ | S |
| [P80](packages/P80-int-conversions-and-tcp-flake.md) | 两处小修：小整数转换在大浮点数上饱和、TCP 测试并发时 `EIO` | P76 | ✓ | S |
| [P81](packages/P81-jit-typed-compile-time.md) | JIT：类型化数组元素内联的编译时间 | P76 | ✓ | S–M |
| [P82](packages/P82-map-entry-destructuring.md) | `for (const [k, v] of map)` 不再为每个条目新建数组 | P70 | ✓ | M |
| [P83](packages/P83-utf16-rope-appends.md) | rope 的 UTF-16 追加也走缓冲 | P74 | ✓ | S |
| [P84](packages/P84-call-frame.md) | 更瘦的调用帧与编译代码之间的直接调用 | P69 P75 P78 | ✓ | L |

### 重构关卡

每个里程碑结束时做一次只重构、不加功能的关卡；关卡通过后才派发下一里程碑。要求见 [`conventions.md`](conventions.md)「精炼」「重构节奏」。

| 关卡 | 时机 | 重点 |
|---|---|---|
| R1 | M0 + M1 合并后 | `verve-electron` 的 API 定义方式统一（方法表/宏）、Hub 与两个 Guest 的消息分发去重、P03 内核钩子的命名与文档；公开 `verve::encoding`（base64、data: URL 解析、percent-decode），删除 `esm.rs`、`network/fetch.rs`、`verve-dom/src/canvas/mod.rs` 里各自手写的副本；把根 crate 各模块与 verve-dom `bind/mod.rs` 的工具箱副本迁到 `verve::native`，`ci/style/toolkit-copies.txt` 清空 |
| R2 | M2 合并后 | 页面加载管线、preload/world、verve-dom 新增部分的模块边界；拆分 `ci/style/large-files.txt` 里的 verve-dom 文件；`verve-dom` 接入 `[lints] workspace = true` |
| R3 | M3 合并后 | verve-layout 的样式解析与 verve-dom 的 CSS 值解析合并为一处；DisplayList 与 GPUI 回放的边界；输入翻译表 |
| R4 | M4 前 | 全仓库：死代码、未用的 feature 与公开 API、依赖与体积复查；拆分根 crate 的超长文件，`verve` 接入 `[lints] workspace = true` |

此外每合并约 3 个功能 PR，插一个同区域的小重构 PR（见 `DISPATCH.md`）。

### 性能线

[`perf-baseline.md`](perf-baseline.md)（2026-11-03）测得：启动、内存、体积都远好于 Electron，但**纯 JS 吞吐比 V8 慢 15–850 倍**（典型 30–300 倍），
JIT 在这组测试上几乎没有收益，三个内建是平方级的，大 CJS 包不走代码缓存（`require('typescript')` 是 Node 的 17 倍时间、3.9 倍内存）。
对 React 式 UI 与编辑器类应用，这是本方案最大的风险。所以性能不等到 M4，单开一条线与功能包并行：

1. **立即可做（与批次 2 并行）**：P60 把基准搬进仓库并给出剖析方法；P61 修三个超线性内建并扫一遍同类问题；
   P62 让 CJS 进代码缓存（原 P42 第 2 节）；P63 让 `electron` 二进制能带 JIT（默认开不开仍由 P42 第 5 节定）。
2. **剖析驱动（P60、P61 合并后，与批次 3 并行）**：P64 字符串/正则/JSON，P65 对象/集合/类型化数组（解释器），P66 JIT 覆盖；P67 让 `verve run` 默认开代码缓存（P62 合并后即可派发，含首次运行成本、旧缓存淘汰与并发写）。
   这三个包的目标先写成「参考目标」，第一次剖析后由实现者提出、总控确认，才开始大改。
   **第二轮（P64–P67 合并后，2026-11-04）**：P68 修评审积压的三处语义偏差；P69 调用与构造的固定成本，P70 迭代器结果不装箱，P71 rope，P72 JIT 类型化数组 `length`——都来自 P64–P66 的「状态」里留下的差距。
3. **RP 性能复盘**：P41 能跑起 L2 应用（Vite/React）后、P64–P66 与 P69–P72 合并后，用真实应用（React 1000 行表格渲染、L3 编辑器的输入延迟、
   主进程大 CJS 包启动）测 Verve 与 Electron 39，按剖析决定下一步：继续调内建与解释器，做 JIT 第 3 阶段（类型反馈），
   还是把差距作为已知限制写进兼容矩阵。

预期：这条线能把差距缩小几倍到几十倍，**达不到 V8 的水平**；它的价值是先把"慢到不能用"的地方（超线性、无缓存、JIT 不生效）清掉，
再让复盘基于真实应用而不是微基准。性能线的包可以改 `boa/core` 的 engine 与 string（单独 commit，记 `boa/SU.md`）；
做测量的包允许 release 构建，见 `conventions.md`「构建纪律」。

规模：S ≈ 1–2 天，M ≈ 3–5 天，L ≈ 1–2 周，XL ≈ 1 月以上（以一个实现者计）。

**建议的派发顺序**：第一批并行 `P02`、`P01`、`P03`、`P22`、`P23`、`P25`；
P02 合并后并行 `P00`、`P10`、`P11`、`P12`、`P14`、`P17`、`P20`、`P34`；
之后 `P13`、`P21`、`P30` → `P31`/`P32`/`P33`/`P35`、`P15`、`P16`；最后 M4。

## 6. 兼容等级（P41 维护，用来衡量进度）

| 等级 | 能跑的东西 |
|---|---|
| L0 | `electron -e`/纯主进程脚本：`app.whenReady`、Node 模块、`child_process` |
| L1 | electron-quick-start：窗口、HTML+CSS 静态页、preload、`process.versions` 显示 |
| L2 | IPC 示例、多窗口、对话框、菜单、托盘、`app://` 协议加载的 Vite/React 应用 |
| L3 | 带 contextIsolation 的中型应用（如待办/Markdown 编辑器），electron-builder 打包产物替换后可用 |
| L4 | 大型真实应用（编辑器类、CodeMirror 6 / Monaco 级别的布局测量依赖） |

## 7. v1 明确不做

N-API 原生模块（`.node`，放到 P50）；WebGL/WebGPU；WebRTC；打印与 `printToPDF`；
`desktopCapturer`；Chrome 扩展；`<webview>` 标签与 `BrowserView`/`WebContentsView`（v2）；
拼写检查；Chrome DevTools 协议（P43 只做替代品）；Widevine/DRM；自动更新的真实实现（`autoUpdater` 只发 `error`）。
遇到这些 API：对象存在、调用抛 `Error('… is not supported by Verve')`，并在 P41 的矩阵登记。
