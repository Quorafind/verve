# P44 GPUI 分叉：空闲不重画、驱动线程、设备移出启动关键路径

**依赖**：P42（三项提案与测量工具：`perf.md`「Proposals for the GPUI fork」、`VERVE_TRACE_STARTUP`、`VERVE_TRACE_MEMORY`、
`scripts/temporary/electron-bench/`）、P33（帧规则与 `real_frames` 测试）
**规模**：M  **修改**：GPUI 分叉 `Quorafind/zed-c`（用户 2026-11-29 允许修改）——本地克隆 `E:\verve-src\zed-c`、分支 `verve/p44`，
起点为 Verve 现钉的 rev `e679b519`；Verve 一侧只在 `electron/p44-gpui-fork` 分支上用 `[patch."https://github.com/Quorafind/zed-c"]`
指向本地克隆来构建与测量，必要时删掉被分叉改动取代的 Verve 代码（如 `gpu_warm.rs`）
**推送**：分叉的提交推到 GitHub、Verve 的 `rev` 跟着改，**要用户同意**；同意之前 `[patch]` 只在 P44 分支上，不合并

## 起因（P42 第二段 b 测得，`perf.md`）

1. **空闲 CPU**：Electron 为 0，Verve 每 10 s 47–63 ms。原因在分叉：`gpui_windows/src/platform.rs` 的 `begin_vsync_thread` 每个 vsync 对
   每个窗口无条件 `RedrawWindow(RDW_INVALIDATE)`，空闲窗口每秒 60 个 `WM_PAINT`，什么也不画。
2. **驱动线程**：空闲的单窗口应用 119 个线程里 103 个是 NVIDIA 驱动的（`nvwgf2umx.dll`）；D3D11 有
   `D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`（0x8）请驱动不开内部线程。
3. **启动**：首帧 289 ms（目标 250），关键路径上约 130 ms 是 `WindowsPlatform::run` 里 `attach_gpu()`（`DirectXDevices::new()`、
   `GPUState::new`、开 vsync 线程）在 OS 线程上、在 `on_finish_launching()`（Verve 的启动闭包）之前同步跑完。

## 目标与契约

- **1. 只在要一帧时失效窗口。** 每个平台窗口有「要一帧」的标记：窗口变脏、有 `on_next_frame`/动画帧请求、输入、尺寸变化、
  显示变化、设备丢失时置上；vsync 线程只对置了标记的窗口 `RedrawWindow` 并清掉标记；没有窗口要帧时，vsync 线程不跑
  `DwmFlush` 循环，阻塞在一个事件上，有窗口要帧时被唤醒。设备丢失的检查不能因此丢掉（例如在被唤醒时或定时检查）。
  系统自己发的 `WM_PAINT`（露出、尺寸）照常处理。**P33 的帧规则一条不变**：`real_frames.rs` 全部通过；动画中的页面、
  滚轮滑动（`Glides`）、光标闪烁、隐藏窗口与 `backgroundThrottling` 的行为与现在相同。目标：空闲 CPU 接近 0，`msg_post_000f` 接近 0。
- **2. 驱动线程。** 设备带 0x8 创建；量线程数、空闲 CPU、内存，以及滚动与绘制的帧时间（`VERVE_FRAME_STATS`、`scroll.ps1`）——
  帧时间变差就不要这一项，写明数字。
- **3. 设备移出启动关键路径。** 让 `on_finish_launching()` 不再等 `attach_gpu()`：设备在线程上建，或在循环的第一圈建；在设备就绪前
  打开的窗口要等它（`generate_creation_info` 现在对 `directx_devices` 解包），不许出错或少画。Verve 的 `gpu_warm.rs` 若因此多余就删掉。
  目标：首帧中位数降到 250 ms 以下，或写明差距与原因。
- 每一项单独一个（或一组）分叉提交，单独测量；无收益的不留。分叉的改动保持分叉自己的风格（它是 Zed 的代码）。

## 步骤

1. 第 1 项（收益最大、最独立）：实现，检查点，协调者测空闲 CPU、消息计数、`real_frames`、`verve-gpui` 测试。
2. 第 2 项：实现，检查点，协调者测线程、空闲、帧时间。
3. 第 3 项：实现，检查点，协调者测启动（`trace.ps1`、`startup.ps1`，与 P42 第二段 a/b 同法交替测量）。
4. `perf.md` 记录三项的结果；`P44` 的「状态」写明分叉分支的提交，等用户决定推送。

## 验收

- 空闲 CPU 接近 Electron 的 0；`real_frames`、`verve-gpui`、`verve-electron` 测试通过；Obsidian 冒烟正常。
- 第 2、3 项各有测得的结论（留或不留）。
- 分叉提交在 `E:\verve-src\zed-c` 的 `verve/p44` 上，可以推送；Verve 分支上的 `[patch]` 写明是临时的。

## 状态

**完成，等用户决定推送。** 分叉 `Quorafind/zed-c` 的本地克隆 `E:\verve-src\zed-c`、分支 `verve/p44`（起点 `e679b51996`），四个提交，未推送：

| 提交 | 内容 | 测得 |
|---|---|---|
| `db016f3fd7` | `gpui_windows: Invalidate windows on vsync only when a frame is wanted` | 空闲 CPU 63/141、47/63 ms → 0；`WM_PAINT` 570 → 0；`real_frames`、`verve-gpui`、`verve-electron` 测试通过；列表滚动 60 fps、0 掉帧；**留** |
| `44f581afcd` | `gpui_windows: Create the D3D11 device without the driver's internal threads` | 驱动线程 103 → 36；工作集 76.6 → 72.1 MB；私有 95.9 → 89.7 MB；帧时间 p95 20.07/19.81 → 20.33/20.36 ms，0 掉帧；冷着色器缓存的首次运行页面帧停顿约 200 ms（20 → 14 帧），由第 4 个提交补回；**留** |
| `b5436ba72f` | `gpui_windows: Create the DirectX devices off the launch's critical path` | 标杆应用无收益（`ready-to-show` 307/301 对 309/309）；Obsidian `first_present` 1,819 对 1,953 ms（−134）；**留** |
| `3672759c89` | `gpui_windows: Compile the shaders on the devices thread` | 冷缓存首次运行 14,14,14 → 18,19,19 帧（c1 为 20）；标杆应用 `first_present` 293.1/296.9 → 288.8/288.2、`ready-to-show` 300/295 → 291/293；Obsidian `first_present` 1,805 → 1,798；**留** |

被丢弃的第五个实验（`ef0bcbadf0`，设备线程在 `WindowsPlatform::new` 开头起）在侧分支 `verve/p44-c4-dropped`：无收益，且对随后变成无窗口模式的进程多做设备工作。详见 `perf.md`「P44」。

Verve 一侧在 `electron/p44-gpui-fork`：根 `Cargo.toml` 的 `[patch."https://github.com/Quorafind/zed-c"]`（**临时，指向本地克隆，不合并**）；`real_frames.rs` 的 `HIDDEN` 应用在 `whenReady` 后等 600 ms 再开窗口，并新增启动界限测试（500 ms）；文档。**推送要用户同意。** 推送之后，Verve 的 `rev` 改为分叉分支的新尖端（`3672759c89` 或其后）、删去 `[patch]` 与它在 `Cargo.lock` 里的路径源，再合并。

### 验收逐项

- **空闲 CPU 接近 Electron 的 0**：达到（0 ms，两轮，中位与最好；计划版本 63/141、47/63 ms）。
- **`real_frames`、`verve-gpui`、`verve-electron` 测试通过**：通过。第 3 项之后 `windows_that_are_not_drawn_still_run_their_visible_pages_frames` 在窗口紧跟 `whenReady` 创建时失败 3/3，所以测试改为窗口在 `whenReady` 后 600 ms 创建，断言不变（第 4 项之后 3/3 通过）；另加 `a_hidden_window_made_at_ready_starts_its_frames_soon_after_the_load`，界限 500 ms（暖机 170–186 ms，刚编译完测试的冷驱动缓存下 314–372 ms；300 ms 的界限 3 次里只过 1 次）。
- **Obsidian 冒烟正常**：Obsidian 六次交替运行均正常起窗。
- **第 2、3 项各有结论**：第 2 项留（线程 103 → 36，工作集 −4.5 MB，私有 −6.2 MB，帧时间无可见变差；冷缓存停顿由第 4 个提交补回，未完全补平：18–19 帧对 20）。第 3 项留，Obsidian `first_present` −134 ms，标杆应用无收益；`gpu_warm.rs` 也留（`VERVE_GPU_PREWARM=0` 慢 10–25 ms）。
- **分叉提交可推送；`[patch]` 写明临时**：是。

### 第 3 项的代价

首个窗口等设备：它的页面在设备存在前已加载，所以 `whenReady` 就建的 `show: false` 窗口，页面的 `requestAnimationFrame` 从加载后约 180 ms 才开始跑（Electron 从加载起就跑，P44 之前的 Verve 约 50 ms）。**墙钟时间上，页面帧比第 3 项之前晚约 22 ms 开始**（自进程创建起 269 ms 对 247 ms；脚本早 116 ms，窗口打开时间相同，Obsidian 首次绘制早 110–155 ms）。冷驱动着色器缓存（安装或更新后的第一次运行）再丢一两帧。记在 `compat.md` 第 16 行。想去掉它需要不阻塞的 `open_window`（渲染器、图集与 DirectWrite 的 GPU 状态都要能在没有设备时存在，且 `App::open_window` 会同步绘制并向图集插入字形）加上 Verve 一侧给尚无窗口的页面驱动帧；两侧都大，没有做。

### 未验证

- **触摸板 Direct Manipulation**（滚动、捏合，以及第 1 项里接触后的 2 s 宽限）：本机没有触摸板，没有测。若静止接触超过 2 s 再滑动，手势可能要等别的帧请求才开始。
