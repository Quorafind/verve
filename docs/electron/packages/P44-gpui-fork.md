# P44 GPUI 分叉：空闲不重画、驱动线程、设备移出启动关键路径

**依赖**：P42（三项提案与测量工具：`perf.md`「Proposals for the GPUI fork」、`VERVE_TRACE_STARTUP`、`VERVE_TRACE_MEMORY`、
`scripts/electron-bench/`）、P33（帧规则与 `real_frames` 测试）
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

（实现者完成后填写）
