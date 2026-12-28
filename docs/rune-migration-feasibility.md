# Verve 从 GPUI 迁移至 Rune (`anomalyco/rune`) 可行性与工程难度评估

> 本文保留初期评估的背景。当前已接入可选的 `verve-browser-rune`，
> 共享交互层、网页 GPU 合成、Windows NV12 纹理直出和软件回退见[浏览器 GUI 接入指南](browser-gui.zh-CN.md)。

> - **文档状态**：源码级预调研完成（可供后续 Agent 直接接手执行 Stage 0 / Stage 1 PoC）
> - **调研日期**：2026-12-25
> - **核查基线**：
> - **Verve 仓库**：`F:/dev/sandbox-v2/verve`（当前 GPUI 绑定 `Quorafind/gpui` `0.3.0`，`rev = 156ab9d44f90f732703f4a99cee0c07a3ac12875`）
> - **Rune 仓库**：`https://github.com/anomalyco/rune`（默认分支 `dev`，`HEAD = fe9b5cfd5409a32d66958d3ecad4645197ae2c75`，MIT 许可）

---

## 1. 核心结论

> [!IMPORTANT]
> **现阶段不建议全量替换 GPUI；应保持 GPUI 作为生产主线，基于 `crates/verve-webview` 已有的 optional feature 边界，以并行实验特性（Stage 0 → Stage 1/2 PoC）推进验证，优先探索 `verve-browser` 的 Arc 级弹簧动效外壳与 `NativeSurface` 零拷贝视频合成。**

源码级深度比对揭示了两个关键事实（颠覆了社区早期博客对 Rune 的过时认知）：

1. **核心红利超预期**：`anomalyco/rune` 最新 `dev` 分支并非 `wgpu` + `taffy` + `winit` + `parley` 的薄封装，而是一个 **96 个自研 Crate、432 万行 Rust 代码**的原生跨端 UI 引擎。它在 **Analytic Spring 闭式物理动效**、**120Hz 零重绘动画推进**、**GPU 离屏合成与高斯毛玻璃（`KIND_LAYER` / `KIND_BACKDROP_BLUR`）**、**全平台视频硬解零拷贝（`NativeSurface`）**、**六端原生覆盖（含完整 iOS / Android）**、**Headless Agent 测试工具链** 以及 **Electron 桌面壳原生能力（如 Linux 托盘/全局快捷键/XDG 对话框）** 上均显著领先当前 GPUI。
2. **现阶段卡死生产切换的 5 大硬阻塞**：
   - **进程级 `@font-face` 注册表只增不减**：公开 API `rune_text::add_font` 写入全局 `ARRIVED` 且无卸载接口（但底层 `FontCollection` 实际已有 `unregister_font` 可突破）；
   - **纯 Rust 文本栈的 WPT 布局回归风险**：切离 Windows DirectWrite（`GpuiMeasurer`）到自研 `rune-font`（且 `TextSystem` 为 `!Send`）可能导致现有 17 规范 **89.2% WPT CSS** 通过率出现大面积字宽/行高/回退漂移；
   - **自绘 WebView 高级 IME 能力降级**：`App::on_ime` + `El::ime_cursor()` 可支持基础组合输入与候选框定位，但未向外部 WebView 开放 `ImeText` 上下文提供与 `character_index_for_point` 反向查询；
   - **无法与 `verve-gpu` 合并为单一 `wgpu` 栈**：Rune 已彻底退役 `wgpu` 与 `naga`，改为自研 `rune-gpu` + `rune-wgsl`，引入后仍为双图形栈并存（但可通过平台共享句柄实现零拷贝互通）；
   - **上游治理与工具链风险**：Rune 仍处 `0.0.1` 高频迭代期，README 明确 **不接受外部 PR**（仅接收 Issue），且 `rust-toolchain.toml` 锁定 **Rust `1.99.1`**（Verve 当前绑定 `1.95` / `oxc 0.146`）。

---

## 2. 架构边界对比

Verve 全仓 13 个核心工作区 Crate 中，**引擎层 100% 零 GPUI 依赖**（`verve`、`boa/*`、`verve-dom`、`verve-layout`、`verve-page`、`verve-net`、`verve-http1`、`verve-gpu`、`verve-asar`、`verve-napi`、`verve-electron` 均无需改动），仅最外层 **3 个宿主/桥接 Crate** 耦合 GPUI：

```mermaid
flowchart LR
    subgraph Engine["零 GUI 依赖核心层（100% 复用）"]
        Verve["verve / boa JIT v2"]
        DOM["verve-dom / verve-layout / verve-page"]
        Net["verve-net / verve-gpu (wgpu 29)"]
        ElecCore["verve-electron / verve-asar / verve-napi"]
    end

    subgraph Bridge["GUI 桥接层（可选 Feature 隔离）"]
        WVCore["verve-webview 核心（plan / masked / effects_bake / ot_halt / screenshot）"]
        WVGPUI["feature = gpui（当前生产主线，16.3k LOC）"]
        WVRune["feature = rune（规划并行 PoC）"]
    end

    subgraph Shells["宿主外壳层"]
        BrowserGPUI["verve-browser（GPUI 版）"]
        BrowserRune["verve-browser-rune（Arc 弹簧动效实验版）"]
        ElectronGPUI["verve-gpui（Electron 生产宿主）"]
    end

    Engine --> WVCore
    WVCore --> WVGPUI
    WVCore --> WVRune
    WVGPUI --> BrowserGPUI
    WVGPUI --> ElectronGPUI
    WVRune --> BrowserRune
```

---

## 3. `anomalyco/rune` 源码级真实架构摸底

> [!NOTE]
> `anomalyco/rune` 的 `README.md` 与 `ARCHITECTURE.md` 部分描述已滞后于最新 `dev` 代码。以下结论全部经由 `HEAD = fe9b5cfd` 源码直接核实。

### 3.1 规模、工具链与自研全栈现状

| 维度 | 源码核实结果 | 关键源码路径（Rune 仓库内） |
|---|---|---|
| **代码规模** | **96 crates** / 10,341 `.rs` 文件 / **4,325,905 LOC**；外部依赖极精简（`Cargo.lock` 仅 176 个 crate） | `Cargo.toml`, `Cargo.lock` |
| **Rust 工具链** | `edition = "2024"`，锁定 **`channel = "1.99.1"`** | `Cargo.toml:230`, `rust-toolchain.toml:2` |
| **GPU 与着色器** | 已退役 `wgpu` / `wgpu-hal` / `naga`；自研 `rune-gpu`（138k 行，直调 DX12/Metal/Vulkan/WebGPU）+ `rune-wgsl`（45k 行）+ 预编译 `.dxbc`/`.metallib`/`.spv` | `crates/rune-gpu/Cargo.toml:12,48` |
| **布局引擎** | 已退役 `taffy`；自研 `#![forbid(unsafe_code)]` SoA 布局引擎 `rune-layout`（33k 行，Flex/Grid/Block） | `crates/rune-layout/Cargo.toml:6` |
| **窗口与外壳** | 已退役 `winit`、`muda`、`tray-icon`、`global-hotkey`、`rfd`、`arboard`、`accesskit`；自研 `rune-window`（67k 行）、`rune-shell`（91k 行）、`rune-a11y`（62k 行）、`rune-dbus` | `crates/rune-window/Cargo.toml`, `crates/rune/src/lib.rs:20` |
| **文本与多媒体** | 已退役 `parley`、`skrifa`、`harfrust`、`resvg`、`image`；自研 `rune-font`（47k 行，`#![no_std]` OpenType/GSUB/GPOS/Variable/COLR）、`rune-text`（206k 行）、`rune-svg`、`rune-image`（106k 行）、`rune-media-av`（141k 行） | `crates/rune-font/`, `crates/rune-text/`, `crates/rune-image/` |

### 3.2 动画引擎、线程模型与渲染扩展口

1. **Analytic Spring 闭式物理弹簧**（`crates/rune-motion/src/spring.rs:19-243`）：
   - 对齐 SwiftUI 的 `Spring::new(duration, bounce)`，任意时刻闭式求解位置与速度，SoA 轨道零分配采样；
   - 中途打断自动保留速度平滑重定向（retargeting）；颜色在预乘 OKLab 空间插值；支持按边布局动画（`LayoutAnim`）与元素卸载离场滞留（`Transition` + `Scene`）。
2. **线程模型澄清**：
   - `ARCHITECTURE.md:72-78` 明确说明 **Rune 目前尚无通用的独立渲染线程**——输入、布局与默认动画推进仍在 UI 主线程；
   - **真正不卡顿的原因**：动画推进只跑 `RuntimeCore::step_motion`（`crates/rune/src/runtime/frame/motion.rs`）更新呈现参数与 `Live<T>` 绑定，**不重新调用 `view()`**；另已落地 Android Vulkan 独立提交线程、macOS Metal 独占单层 `PoseOnly` 呈现租约（`MetalSurfaceLease`）及 `El::retained_layer`。
   - 静息时 **0 帧渲染**，闲置默认 2s–10s 自动释放闲置图集与 GPU 目标（`WindowOptions::rest_after` / `App::on_rest`）。
3. **底层扩展渲染口**：
   - **128 字节 Uber-Quad `Instance`**（`crates/rune-paint/src/instance.rs:24-252`）：单管线涵盖圆角、内外阴影、斜线性/径向/圆锥渐变、虚线/波浪装饰、真 GPU 离屏合成层 `KIND_LAYER`（透明度/混合模式/模糊/2D 仿射/3×3 透视/遮罩）与真 GPU `KIND_BACKDROP_BLUR`；
   - **`Compositor<S>`**（`crates/rune-host/src/compose.rs:64-213`, `compose/paint.rs:144`）：支持 `Frame::prepare_ui_lists(&[&[Instance]])` 提交外部图元列表，以及在 `El::effect(mark)` 中获取 `rune_gpu::RenderPass` 与 `EffectSite`；
   - **`Pixels` + `NativeSurface`**：提供跨线程局部脏矩形纹理更新（含 `RgbaGpuOnly` 零 CPU 驻留模式）与全平台 GPU 零拷贝导入。

### 3.3 六平台实装完成度

| 平台 | 完成度 | 源码实证 | 已知限制 |
|---|---|---|---|
| **macOS** | 生产级一等 | `rune-window/src/macos`（12k 行）+ `rune-gpu/src/metal`（27k 行）+ `IOSurface` + `NSGlassEffectView` | Dock 进度条待补；忽略 `TransientParent` |
| **Windows** | 生产级一等 | `rune-window/src/win32`（17k 行）+ `rune-gpu/src/dx12`（35k 行）+ `D3D11/D3D12` 互操作 + `CpuFirst` | 自定义标题栏无 Win32 菜单栏；忽略 `TransientParent` |
| **Linux (Wayland/X11)** | 高度可用 | `rune-window/src/unix`（23k 行）+ `rune-gpu/src/vulkan`（37k 行）+ `dmabuf` + `zwp_text_input_v3` + GPU CSD | 原生应用菜单与 PopupMenu 为 `Unsupported`；无 `El::native_view` |
| **iOS** | 完整可用（非 Stub） | `crates/rune/src/platform/ios`（**45,959 行**），`CAMetalLayer` + `CADisplayLink` + `UITextInput` + VoiceOver | 依赖 Apple `metal-backend` |
| **Android** | 完整可用（非 Stub） | `crates/rune/src/platform/android`（**42,797 行**）+ 无 AndroidX Kotlin 宿主 + Vulkan + `AHardwareBuffer` | 需 NDK + `kotlinc` + `aapt2`/`d8` |
| **Web (`wasm32`)** | 实验性可用 | `crates/rune/src/platform/web`（**19,807 行**）+ WebGPU / `CpuPainter` 回退 | 已退役 WebGL2；默认 `jspi` 特性不兼容 Safari/Firefox |

### 3.4 Agent-First Headless 测试能力

`crates/rune-devtools/src/tooling.rs` 与 `tooling/headless/*` 脱离显示服务器以确定性虚拟时钟驱动真实 `Runtime` + `Renderer`（无 GPU 时自动回退 `CpuPainter`），支持 `--snap`、`--tree`、`--script`、`--crop`、`--strip`、`--video`、`--until-idle`、`--inspect-socket`，单元测试可直接用 `App::headless_runtime` 断言布局与无障碍树，与 Verve 的 `--check --screenshot` / `--control` 理念高度契合。

---

## 4. Verve 三大 GPUI 耦合模块逐项深度对比

### 4.1 `crates/verve-webview`（核心难点 · 难度：⭐⭐⭐⭐⭐ 极高）

- **现状规模**：共 45 个 `.rs` 文件 / **21,332 行**，其中 **31 文件 / 16,334 行（76.6%）直接引用 GPUI**。
- **可 100% 复用的后端无关资产**：`plan.rs`（1,141 行）、`masked.rs`（612 行）、`effects_bake.rs`（961 行）、`raster.rs`（254 行）、`controls.rs`（692 行）、`ot_halt.rs`（634 行）、`screenshot/*`（2,911 行），且 `crates/verve-webview/Cargo.toml:9-11` 已将 `gpui` 设为 optional feature。

| 核心子系统 | Verve 现状与 `Quorafind/gpui` 依赖 | Rune 对应能力与缺口 | 应对策略 |
|---|---|---|---|
| **DisplayList 图元与离屏特效** | `dom_element.rs` / `effects.rs` 为弥补 GPUI 无离屏层而在 `masked.rs` / `effects_bake.rs` 做大量 CPU `tiny-skia` 烘焙；缺 `with_element_opacity` 致半透明 emoji 降级 | 128B `Instance` 原生支持圆角/阴影/渐变/虚线/`KIND_LAYER`（opacity/blend/blur/2D&3D 变换/遮罩）/`KIND_BACKDROP_BLUR`；**但 `KIND_GLYPH`/`KIND_IMAGE` 绑定私有图集槽位，未提供 GPUI `paint_glyph` 级公开直绘口** | 短期走 `Pixels::set_gpu_only` 软绘画布 + `NativeSurface` 视频层；生产级需推动上游开放 `Compositor` 自定义字形/图集提交 API 或自建 `El::effect` 子管线 |
| **动态纹理 / 60fps 视频 / 显存预算** | `pictures.rs` 用 `RenderImage`（BGRA8）+ `release_surface` / `trim_idle_caches` 守住 `<500MB` 单视频红线 | **全面超越 GPUI**：`Pixels::set_gpu_only` 上传即丢弃 CPU 副本；`ImageAtlas` 硬顶 12 页 / 48 MiB / 3072 槽 + 90 帧宽限 + `GpuBudget` O(log N) LRU 淘汰；`NativeSurface` 原生支持 60fps 硬解零拷贝 | 仅需将 Verve `ImageTable`/`VideoFrame` 的 BGRA8 切换或适配为 RGBA8（反可省去 `raster.rs`/`masked.rs` 的 R/B swap） |
| **文本测量与 CJK `text-spacing-trim`** | `text_measurer.rs`（`GpuiMeasurer`：`Send + Sync`）依赖 DirectWrite 对齐 Chromium 142 指标；`ot_halt.rs` 配合 `glyph_raster.rs` 读 DirectWrite 字表 | `rune_text::TextSystem` 为 **`!Send`**（含 `Rc<BrokenParagraph>`），跨线程依赖 `thread_local! MEASURER`；`rune-font` 无内置 `halt`/`vhal`（可从 `FontCollection::blob_by_id()` 取原始字库字节直接复用 Verve `ot_halt.rs`） | **最大质量风险**：切离 DirectWrite 极易触发大量 WPT 布局行高/字宽回归，必须建立 WPT 布局差异比对门禁并逐项校准 `RuneMeasurer` |
| **`@font-face` 动态字体卸载（硬阻塞）** | 依赖 `Quorafind/gpui` 定制补丁：`add_fonts_scoped` / `CustomFontBatch` / `remove_fonts` + `WindowTextSystem::finish_frame()` | 公开 API `rune_text::add_font` 写入全局 append-only `static ARRIVED`，**无卸载接口**；但底层 `FontCollection` 实际已实现 `unregister_font` / `retain_retired_blobs` / `clear_retired_blobs`（`collection/mod.rs:577,794,810`） | 必须向 Rune 提 Issue 请求公开分文档 `FontCollection` 或 `remove_font`（或在受控 fork 中暴露该 3 个既有底层方法） |
| **OS IME 输入法同步** | `ime.rs` 完整实现 `EntityInputHandler`（含 `text_for_range`、`bounds_for_range`、`character_index_for_point`） | `App::on_ime` + 0px 定位锚点 `El::ime_cursor()` 可支持全平台组合输入与候选框定位；**但 `ImeText` 与反向查询仅内置 `TextEdit` 可用，未对自绘 WebView 开放** | 基础 CJK 输入可用；需向上游申请开放 `App::on_ime` 自定义文本查询回调，否则丢失重转换、macOS 查词与精准听写替换 |

### 4.2 `crates/verve-browser`（浏览器外壳 · 难度：⭐⭐⭐☆☆ 中等，动画收益极高）

- **现状规模**：共 34 文件 / **12,238 行**，其中 **17 文件 / 7,901 行**涉 GPUI；`page_guest/*`、`net.rs`、`cookies.rs`、`history.rs`、`discard.rs`、`url_bar.rs`（~4,337 行）100% 零改动复用。
- **外壳映射无硬阻塞**：
  - **CSD 标题栏与缩放**：`App::titlebar(Titlebar::new(h).controls(false).own_frame(true))` + `El::window_drag()` + `El::window_resize(edge)` + `Cx::chrome_insets()` 原生保活 **Windows 11 Snap Layout** 与 Wayland 圆角帧（比目前 `app/render.rs` 手绘 8 条 Linux 边句柄更简洁）；
  - **Tab 拖拽重排**：`El::draggable` / `on_drag_payload` + `El::drag_preview` + `El::on_payload_hover` + `El::on_payload_drop` 直接对应现有垂直 Tab 拖拽；
  - **SVG / 剪贴板 / 全屏 / 异步**：`rune::icon`、`Tx::copy_rich`、`WindowHandle`、`rune::task::spawn` + `AppHandle::update` + `Tx::wake_after` 全部原生覆盖；
  - **地址栏**：可复用 `UrlEditor` 或直接切换为 Rune 原生 `text_input(&TextEdit)`（直接白嫖完整原生 IME、Undo、选区与右键菜单）。
- **Arc Browser 独有动画跃升**：
  1. `Ctrl+S` 侧边栏折叠/展开挂 `El::motion(Spring::SNAPPY)`，连按打断保持速度平滑回弹；
  2. 垂直 Tab 拖拽悬停改用 `El::growth(GrowthSpec)` 实现上下卡片物理弹簧让位，新建/关闭带 `Transition` 进退场；
  3. `Ctrl+L` 地址栏通过 `Scene` Matched Geometry 弹性变形为居中浮动 Command Bar，叠加真 GPU `El::backdrop_blur` 或系统原生毛玻璃（`NSGlassEffectView` / Win11 Mica）；
  4. 明暗主题、Tab 激活态与 Hover Pill 在 OKLab 空间连续平滑过渡。

### 4.3 `crates/verve-gpui`（`verve-electron` 宿主 · 难度：⭐⭐⭐⭐☆ 高）

- **现状规模**：26 文件 / **7,302 行**（19 文件 / 5,684 行涉 GPUI，含 2,800+ 行 `inspector/*` 以及 1,600+ 行 Win32/macOS/muda/tray/hotkey 平台桥接）。
- **Rune 覆盖约 80%（并已在 Linux 托盘、Linux 全局快捷键、系统文件对话框上超越现状）**，但存在 **3 个 Electron 兼容硬缺口**：
  1. **父子窗口（`parent`）与模态阻塞（`modal`）**：`TransientSpec`（`crates/rune-host/src/window/spec/transient.rs:14,196`）仅实现 Linux，**Windows 与 macOS 明确忽略并返回 `Unsupported`**；
  2. **运行时动态修改窗口属性**：Electron 要求运行时调用 `SetResizable` / `SetMinSize` / `SetMaxSize` / `SetClosable` / `SetMovable` / `SetSkipTaskbar` / `SetIcon` / `SetEnabled` / `Blur`，Rune 多项仅支持创建期配置；
  3. **原生句柄逃生口未公开**：`WindowHandle::native_window` 为 `#[doc(hidden)]`，阻碍用 OS API 自行补位；另 Windows 自定义标题栏下无法挂载原生 Win32 菜单栏。

---

## 5. 系统级约束：依赖、体积、内存与跨端协同

### 5.1 依赖与零拷贝合成真相

| 检查项 | 核查结论 |
|---|---|
| **`wgpu` / `naga`** | Verve `verve-gpu` 用 `wgpu 29.0.4` + `naga 29.0.4`，Rune 已移除 `wgpu` 改用自研 `rune-gpu` + `rune-wgsl`。**零版本冲突，但无法合并为单图形栈**（需关闭 Rune `wgsl-compiler` 特性减少双编译器开销）。不过 `rune-gpu/src/d3d11_interop.rs` 与 `NativeSurface` 原生暴露同 LUID 共享句柄 / `IOSurface` / `dmabuf`，**视频硬解零拷贝开箱即用**，WebGL/WebGPU `<canvas>` 亦可通过 `wgpu::Texture::as_hal` 导出共享句柄实现零拷贝合成。 |
| **`taffy`** | Verve 本地 patch `taffy = 0.13.0`（`patches/taffy`），Rune 已移除 `taffy` 改用 `rune-layout`。**零版本冲突**。 |
| **编解码器与 SVG 重复** | Verve 已链接 `image 0.25` + `resvg 0.46` + `tiny-skia 0.11`，Rune 全自研替代品。集成时必须对 Rune 开启 **`default-features = false`**，关闭其 `png`/`jpeg`/`gif`/`webp`/`bmp`/`ico`/`svg`/`media`/`embedded-fonts`/`hunspell`/`math`（避免双 `wasmi` 与双编解码器膨胀）。 |
| **Rust 工具链** | Rune 锁定 **`1.99.1`**（且标注 aarch64 `opt-level=1` 存在编译器 bug），升级 Verve 全仓工具链前必须专项回归验证 `boa` / `oxc 0.146` / `windows-sys 0.61`。 |

### 5.2 二进制体积与内存红线预警

> [!WARNING]
> **Windows 独显工作集基线警示**：根据 Rune 官方同机实测（`examples/hello-floor/README.md:32-65`）：
> - **Intel Iris Xe 核显**：Rune DX12 **22.2 MB** vs GPUI D3D11 **37.5 MB**（Rune 省 15.3 MB）；
> - **NVIDIA RTX 3080 Ti 独显**：Rune DX12 **69.6 MB** vs GPUI D3D11 **31.9 MB**（Rune 高 **+37.7 MB**，其中 60.2 MB 系 NVIDIA 驱动创建裸 DX12 设备/队列/交换链的固定驱动开销，Rune 自身仅占 9.4 MB）。
>
> 评估 Verve Browser 在独显 Windows 设备上的冷启动内存目标时必须将该硬件驱动基线计入预算。

- **Electron `56 MiB` 单二进制门禁**：当前 `electron.exe --features jit` 为 **44.69 MiB**（距红线剩 11.3 MiB）。
  - 直接启用 Rune `default` 特性（含 `tooling` +3.48 MiB、`rune-media-av`、全套编解码与内嵌字体）预计净增 **+6 ~ +12 MiB**，会触发超限风险；
  - 开启 `default-features = false` 精细裁剪，同时剥离 `gpui` + `muda` + `tray-icon` + `global-hotkey` 及其拖入的冗余 `image` 解码器后，预计净体积变化可控制在 **-2 MiB ~ +3 MiB（总计 ~43–48 MiB）**，可守住 `56 MiB` 门禁。
- **冷启动速度**：Rune Windows/Linux 默认 `CpuFirst::Auto`（CPU 首帧瞬出、后台初始化 DX12/Vulkan）+ 预编译着色器，可直接淘汰 `gpu_warm.rs` 并进一步压缩首屏冷启动延迟。

### 5.3 跨项目生态协同价值

Rune 已将 **iOS（4.6 万行）与 Android（4.3 万行）** 完整落地到原生金属/Vulkan 管线与系统输入/无障碍体系。对同样以 Rust + GPUI 构建、正面临移动端深度自研投入的 **Verve Browser 移动版** 与 **Thino 原生多端（`thino-desktop` / `thino-mobile`）** 而言，在 Verve 侧通过低风险 PoC 验证 Rune 的真实编译成本、API 演进稳定度与裁剪后体积，可直接为整个生态的长期跨端 GUI 选型沉淀一手工程依据。

---

## 6. 分模块难度评级与给后续 Agent 的分阶段实施蓝图

### 6.1 分模块难度总览

| 模块 | 难度 | 预计重写/新增规模 | 预估工期 | 关键前置依赖 |
|---|---|---|---|---|
| `crates/verve-webview` | **极高（⭐⭐⭐⭐⭐）** | ~10,000–13,000 行 | 6–10 周 | 字体卸载接口、`RuneMeasurer` WPT 校准、字形/图元提交桥、IME 上下文回调 |
| `crates/verve-browser` | **中等（⭐⭐⭐☆☆）** | ~4,000–5,500 行 | 2–4 周 | `verve-webview` 支持 `feature = "rune"`、Rust 1.99+ 工具链 |
| `crates/verve-gpui` (Electron) | **高（⭐⭐⭐⭐☆）** | ~5,500 行 | 4–6 周 | `verve-webview` 稳定、Win/macOS `parent`/`modal` 与动态窗口属性补齐、`56 MiB` 门禁实测 |

### 6.2 分阶段施工路线图（交接执行清单）

```mermaid
flowchart TD
    S0["Stage 0: 工具链 / 裁剪体积探针 / 上游 Issue（1-2周）"]
    G0{"Exit Gate 0: Rust 1.99 编译绿 & 净体积 < +5MiB & 字体卸载方案明确"}
    S1["Stage 1: verve-webview 新增 feature=rune 并行后端 PoC（3-5周）"]
    G1{"Exit Gate 1: WPT 布局回归 < 2% & 视频内存 <= 500MB & 字体零泄漏"}
    S2["Stage 2: verve-browser-rune Arc 弹簧动画版落地（2-3周）"]
    G2{"Exit Gate 2: 三端冷启动 / 120Hz / 核显+独显内存横评达标"}
    S3["Stage 3: 评估 verve-gpui (Electron) 迁移（待上游补齐 parent/modal 后）"]

    S0 --> G0
    G0 -- 通过 --> S1
    S1 --> G1
    G1 -- 通过 --> S2
    S2 --> G2
    G2 -- 满足全部4项前提 --> S3
```

#### Stage 0：前置探针与零侵入验证（1–2 周）
后续接手 Agent **首先执行以下 3 项验证，不改动主干生产代码**：
1. **工具链试编译**：在隔离分支安装/切换 Rust `1.99.1`，验证 Verve workspace（重点 `boa`、`oxc 0.146`、`patches/taffy`）全量编译与核心测试是否通过；
2. **最小裁剪体积与冷编译耗时探针**：新建独立实验样例引入 `rune`（`default-features = false`，仅启用 `full-runtime`、`uber-shaders`、`layer-effects`、`native-surface`、`desktop-shell`），实测 Windows Release 增量体积（要求 `< +5 MiB`）与单次增量编译时长；
3. **上游能力确认（向 `anomalyco/rune` 提交 Issue）**：明确确认 ① 公开可卸载文档级 `FontCollection` / `remove_font`；② 为 `App::on_ime` 开放自定义 `ImeText` 与 `character_index_for_point`；③ 公开 `WindowHandle` 的 `raw-window-handle` 及 `Compositor` 自定义字形提交口（若上游排期不匹配，再评估维护最小化 `Quorafind/rune` 补丁分支的成本）。

#### Stage 1：`crates/verve-webview` 后端抽象与 `feature = "rune"` PoC（3–5 周）
1. 保持 `default = ["gpui"]` 生产链路零破坏，在 `crates/verve-webview` 新增 `rune` optional feature，复用现有后端无关模块（`plan.rs`、`masked.rs`、`effects_bake.rs`、`controls.rs`、`ot_halt.rs`、`screenshot/*`）；
2. **Stage 1a（快速跑通）**：基于 `Pixels::set_gpu_only` + `NativeSurface`（视频零拷贝）+ 现有光栅链路跑通事件/滚轮/基础 IME 闭环；
3. **Stage 1b（生产级 GPU 管线）**：通过 `Compositor` + `Frame::prepare_ui_lists` 将 `plan::Plan` 下发为 Rune 128B `Instance`（直接把阴影/圆角/渐变/`KIND_LAYER`/`KIND_BACKDROP_BLUR` 卸载至 GPU），实现 `RuneMeasurer`（接入 `FontCollection::blob_by_id()` 复用 `ot_halt.rs`）并跑 17 规范 WPT 布局回归对比（门槛：回归 `< 2%`、连续导航 50 个 `@font-face` 页无内存泄漏、单视频 Tab `<= 500 MB`）。

#### Stage 2：`verve-browser-rune` Arc 动效版并行验证（2–3 周）
1. 100% 复用 `crates/verve-browser/src/{page_guest,net,cookies,history,discard,url_bar}.rs`，仅用 Rune 重写外壳 UI；
2. 落地 Arc 核心物理动效：弹簧侧边栏（`Ctrl+S`）、Tab 拖拽物理让位（`El::growth`）、Matched Geometry 居中浮动 Command Bar、Win11 Snap Layout 原生 `Titlebar`，并接入 Rune Headless `--snap`/`--script` UI 回归测试；
3. 完成 Windows（核显 + NVIDIA 独显）、macOS、Linux 三端启动速度、120Hz 流畅度、内存工作集与体积横评。

#### Stage 3：`verve-gpui`（Electron 宿主）切换决策门（延后执行）
仅当以下 **4 项条件全部满足** 时再启动 `verve-gpui` 替换，此前继续维护 GPUI 版 `electron`：
1. `verve-browser-rune` 三端稳定运行且无体验/兼容性回归；
2. Rune 脱离 `0.0.1` 高频破坏性变更期（或 Verve 明确接受维护定制 fork）；
3. Windows / macOS 的 `parent` / `modal` 窗口与 Electron 动态窗口属性接口齐备；
4. 裁剪后的 `electron.exe` 严格低于 `56 MiB` 体积门禁并通过全部 Electron 兼容回归测试。
