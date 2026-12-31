# 浏览器 GUI 接入指南

从 0.2.4 起，标准程序 `verve-browser` 默认使用 Rune 创建工具栏、侧栏和窗口。
各平台的标准包都提供 Rune 界面，无需另找预览包。日常构建启用[独立网页渲染进程](renderer-process.zh-CN.md)。
离线截图和演示默认不写入用户会话。开发者仍可从源码单独构建 `verve-browser-rune`。

按 **F12** 打开 Verve Console。选择 **Elements** 查看 DOM 树和计算样式，选择
**Performance** 查看当前标签页的性能快照。遇到标签页异常退出时，先按 **Ctrl+Shift+P**
（macOS 为 **⇧⌘P**）复制[反馈报告](browser-feedback.md)，再重新加载网页。

在主窗口按 `Ctrl+Shift+U` 可调整双侧栏、顶部标签和各组按钮。
[自定义浏览器与 Electron 窗口](browser-components.zh-CN.md) 说明拖放、工作区恢复和可选的主进程 API。

## 使用 Windows 标准压缩包

解压后双击 `verve-browser.exe` 可直接使用。Windows 普通启动
只显示浏览器窗口。在解压目录打开 PowerShell 可运行以下命令，不需要 Rust、网络
或桌面点击。`| Out-Host` 让 PowerShell 等到图形程序退出，返回后可以直接读取图片。

```powershell
.\verve-browser.exe --demo --cpu --scale 1 --snap demo.png | Out-Host
.\verve-browser.exe --demo --cpu --scale 1 --script examples/rune-split.json --at 1.5 --snap split.png | Out-Host
.\verve-browser.exe --demo --cpu --scale 1 --script examples/rune-input.json --at 1.5 --snap input.png --tree input.json | Out-Host
```

第二条命令会在右侧打开设置，再点击左栏的网页。第三条命令检查网页输入，
成功后 `input.json` 中会包含 `page-title:Saved | Rune`。下文中的源码链接适用于仓库检出目录。

## 裁剪网页内核

只加载网页或渲染 HTML 时，用 `verve-render`，不需要窗口、标签页或 Electron。
从仓库根目录按需执行一条。两条命令默认生成同名程序，需同时保留时指定不同的 `--target-dir`。

```powershell
cargo build --locked --release -p verve-browser --no-default-features --features minimal --bin verve-render
'<p style="width:91px">Verve</p><script>document.title = String(document.querySelector("p").offsetWidth)</script>' | target/release/verve-render.exe -

cargo build --locked --release -p verve-browser --no-default-features --features minimal,png-output --bin verve-render
target/release/verve-render.exe example.com target/page.png
```

分发时优先体积，可将上述 `--release` 换成 `--profile small`，输出目录改为
`target/small`。例如只保留无窗口布局：

```powershell
cargo build --locked --profile small -p verve-browser --no-default-features --features minimal --bin verve-render
target/small/verve-render.exe example.com

cargo build --locked --profile small -p verve-browser --no-default-features --features minimal,png-output --bin verve-render
target/small/verve-render.exe example.com target/page.png
```

`small` 继承 Release 的 fat LTO、单代码生成单元、去符号和 panic 展开，
但将通用代码及 Boa 解释器、解析器、正则等改为 `opt-level = "z"`。
这可能降低脚本执行速度，不是默认桌面发布配置。

`-` 从标准输入读取 UTF-8 HTML，基准地址为 `about:blank`。地址模式支持裸域名、
本机端口、HTTP(S)、`data:` 和 `about:blank`，不把搜索词或文件路径发送给搜索服务。
无窗口宿主在加载完成后取一帧，不等待应用自定义的异步就绪条件。可在 Rust 中调用
`headless::render(Source::Html { base, html })` 指定外链资源的基准 URL。
脚本使用网页权限，不能读写本机文件；仍允许出站网络，不宜直接用于处理不可信的服务端 URL。

以 `--no-default-features` 为起点，开关按依赖关系叠加：

- 不加特性时只编译 `url_bar` 库（地址与搜索词识别）。不生成浏览器可执行文件。
- `js`：Verve 网页运行时；`dom` 再加 HTML、CSS 和网页脚本；
  `layout` 再加排版、JS 几何查询和绘制列表。当前 DOM 依赖 JS，不能单独关闭解释器。
- `render-core`：无窗口单页入口，支持标准输入、`data:` 和 `about:blank`。
  采用固定字宽估算，返回绘制列表，不生成像素。未选网络后端时不能加载 HTTP(S)。
- `minimal` = `render-core,net-service`：使用独立 `verve-net` 连接池和 HTTP(S)，
  保留 TLS 证书验证、权限与跨域检查，不引入运行时原生 socket 栈或 Node 模块工厂。
- `headless` = `render-core,native-http`：兼容原生 HTTP(S) 路径。
  `native-http` 会编入内部 `events/stream/net/tls/http/https` 工厂，不向网页开放 `require`。
- `web-crypto`、`indexeddb`、`web-worker`、`websocket`、`intl`、`url-pattern`、
  `compression-streams` 可以分别开启，`web-platform` 一次开启这七项。
  `websocket` 需要 `native-http`，与 `net-service` 同开时两套后端都会编入。
  `code-cache` 独立控制脚本磁盘缓存；不启用时直接解析源码。
- `image-png`、`image-jpeg`、`image-gif`、`image-webp`、`image-bmp`、`image-ico`
  选择图片格式；ICO 包含 BMP 和 PNG，`image-codecs` 开启全部。
- `svg` 启用 SVG 子元素几何测量、向量光栅化和 SVG 裁剪；`svg-images` 再支持 SVG 内嵌位图。
  关闭时保留外层 SVG 元素的 CSS 布局和绘制列表中的矢量源码，不提供内部几何测量和绘制。
- `canvas`：Canvas 2D；`paint` 加入软件绘制（需要 Canvas）。`png-output` 启用
  `render-core,paint,image-png`，复用 Playground 的四款内置字体，输出 1280×800 PNG。
  `svg-filters` 打开依赖 PNG 中间格式的 SVG 滤镜；基础 `paint` 不再强制启用 PNG。
  `png` 是 `headless,png-output,svg-filters` 的兼容组合。用 `minimal,png-output` 避免重复编入网络后端。
  内置字体不覆盖所有文字，可由宿主通过 `layout` 和 `paint` 提供字体。
- `wasm`、`jit`：网页 WebAssembly 与 JS 即时编译，互不依赖。
- `gpu`：网页 WebGL/WebGPU，需要 Canvas；`media`：系统媒体后端；
  `gpu-video`：GPUI 视频纹理通路，需要 `gpui` 和 `media`。单页命令行不播放视频。
- `shell`：多标签页、工作区、内置页和输入，包含 `paint,web-platform,image-codecs,code-cache`，
  不启用 `node-host`，不限定前端；
  `gpui` 或 `rune` 再加入桌面窗口。`renderer-process` 需要 `shell` 和 `net-service`。
- `web` 组合 `net-service,wasm,gpu,media`。默认编译 `gpui,web,gpu-video,devtools,renderer-process`。
  两个 Rune 别名都启用 `rune,web,devtools,renderer-process`，发布别名还启用 `jit`。

用 `cargo tree --locked -p verve-browser --no-default-features --features minimal -e normal,build`
确认依赖。不要用工作区全量构建或测试目录估算体积：其他成员可能合并 Cargo 特性，测试还会引入 GPUI。

`boa_engine` 指向仓库内的 [Boa 分叉](../crates/boa/core/engine/src/lib.rs)，
负责解析、编译和执行 JavaScript。`verve::Runtime` 通过 `ContextBuilder` 创建这个引擎的
上下文，接入任务队列、模块加载、定时器、网络、Worker 等宿主能力；`verve-dom` 再安装网页对象。
单独链接 Boa 的探针已经包含在运行时的功能范围内，不能把两种 EXE 大小相加。

根包 `verve` 关闭默认特性时，`Runtime::new()` 创建网页宿主，不编译 Node 模块表、
CommonJS 加载器、`process`、`child_process`、`worker_threads` 和 `node:vm`。
`node` 开启 Node 宿主及其原生 HTTP、WebCrypto、脚本缓存依赖，但不自动开启整套
`web-platform`。`npm`、`napi`、`sqlite`、`typescript` 需要 `node`。
普通 CLI 与 Electron 保留两组能力；精简 CLI 要显式传
`cargo build -p verve --no-default-features --features node --bin verve`。

浏览器始终优先 `Runtime::new_web()`，即使其他工作区成员合并了 `verve/node`。
只有浏览器特性 `node-host` 才改用 `Runtime::new()`，依然删除网页的 Node 全局并使用
Web 模块解析规则。运行时仍共享 Boa、任务队列、URL、字节处理与 Fetch 使用的 Web Streams；
并非两个独立的 JS 引擎。`minimal` 不适合依赖可选 Web API 或真实字体测量的页面。

## 从仓库根目录试用

```powershell
# 仅构建可复用的浏览器库
cargo check --locked -p verve-browser --no-default-features --features shell --lib

# 日常窗口检查。省略 --demo 打开起始页，省略 --snap 和路径打开交互窗口
cargo browser-window --demo --cpu --snap target/window.png

# 单独编译带 JIT 和本地控制台的 Rune 优化版
cargo browser-rune
target/release/verve-browser-rune.exe --demo

# 同时构建标准程序和独立 Rune 开发版本
cargo build --locked -p verve-browser --features rune --bin verve-browser --bin verve-browser-rune
```

两条 Cargo 别名定义在 [config.toml](../.cargo/config.toml)。
`browser-window` 会编译并运行调试版，后面的参数直接传给窗口。
`browser-rune` 只生成 `target/release/verve-browser-rune`（Windows 后缀为 `.exe`）。
两个别名都启用 `devtools`，可以按 F12 验证本地控制台。要测试精简的 Rune 宿主，
使用 `cargo build --locked -p verve-browser --no-default-features --features rune,renderer-process --bin verve-browser-rune`。
[浏览器发布工作流](../.github/workflows/browser-release.yml) 分发标准程序。
从 0.2.4 起，Windows x64 无需再下载单独的 Rune ZIP。

首次解析依赖时，Cargo 需要能访问
[Rune 源码](https://github.com/anomalyco/rune/tree/fe9b5cfd5409a32d66958d3ecad4645197ae2c75)
或有对应的本地缓存。Rune 的 CI 使用与上游一致的 Rust 1.99.1。
特性是叠加关系，单独启用 Rune 时要关闭默认特性。
验证实际产物依赖可用以下命令。原有 GPUI 窗口测试还需要开发依赖，
所以 `cargo test` 可能会额外编译 GPUI 的测试支持。

```powershell
cargo tree --locked -p verve-browser --no-default-features --features rune,renderer-process -e normal,build --prefix none | Select-String '^(gpui |gpui_platform |rune )'
```

## 新宿主需要实现什么

新建二进制或单独的 crate。单独引用时用
`verve-browser = { path = "../verve-browser", default-features = false, features = ["shell"] }`。
GUI 类型只出现在宿主一侧。Rune 的入口在
[main.rs](../crates/verve-browser/src/rune_ui/main.rs)，通过公共接口访问浏览器库。
要先跑通一个最小宿主，可以从[无窗口集成测试](../crates/verve-browser/tests/browser/shell.rs)
开始。它只通过公共接口加载内嵌网页、获取几何信息、发送点击，并检查新的页面标题。

```powershell
cargo test --locked -p verve-browser --no-default-features --features shell --test browser shell::
```

1. **创建会话**。用 `TabInit` 提供标签 ID、URL、逻辑视口、缩放、字体、
   当前 Profile 的 Cookie 和窗口唤醒回调。`TabInit::open` 应用工作区偏好及恢复策略。
   跨 Profile 必须使用对应的站点状态。休眠占位页仅在首次加载前允许重新绑定。
2. **接收更新**。页面线程只负责唤醒事件循环，窗口线程在 `TabSession::poll`
   取出视图和动作。打开或关闭标签的动作要延后到遍历结束再执行。
   同一轮返回 `DocumentChanged` 时，视图来自旧文档。清空旧文档的输入状态和帧请求，
   再使用新线程发布的画面。异步回调要核对标签 ID 和文档代次。
3. **显示和驱动帧**。用 `shell::surface::present` 把视图提交到 `PageSurface`。
   [GPUI](../crates/verve-browser/src/ui/surface.rs) 直接更新 `DomView`。
   [Rune](../crates/verve-browser/src/rune_ui/browser.rs) 用 `SoftwareSurface`
   保留最新快照、显示清单和媒体表，只绘制可见分栏和预览页。用 `FrameScheduler::observe`
   接收回执。有显示回调的宿主使用 `request` 和 `dispatch`，轮询宿主使用 `tick`。
4. **适配输入**。把平台事件转换成 `shell::keys::KeyInput` 或 `verve_page::PageInput`。
   可以复用 `UrlEditor`、`PaletteModel`、`PageMenu` 和 `verve_webview::popup::Popup`。
   指针使用页面局部逻辑像素，输入法选区使用 UTF-16 偏移。视口调整时等待布局匹配，
   焦点或文档变更时取消旧的输入和异步粘贴。
5. **组装界面**。标签实现 `TabInfo` 即可借用 `Tabs` 做切换、排序、作用域及分屏决策。
   实现 `CommandTab` 后可生成命令栏候选。`Navigation::apply` 统一处理地址提交、
   前进、后退、停止与刷新。`WindowLayout`、`BrowserTheme`、`ChromeIcon` 共用尺寸、
   颜色和图标。需要几何导出与历史截图时，可复用 `geometry::FrameSource`、
   `geometry::Frame` 和 `timeline::SnapshotFrame`。

## 工作台与操作

Rune 与 GPUI 通过 [shell](../crates/verve-browser/src/shell.rs) 共享工作台状态与操作。
新 GUI 可直接引用这些模块。应用层只需将操作结果转成各自的控件、焦点和窗口动作。

- 工作区支持多空间、独立账号、主题、收藏、固定标签与文件夹、Today、归档及恢复。
  `Ctrl+D` 切换固定，`Ctrl+Shift+D` 切换收藏，`Ctrl+Shift+T` 打开归档。
  双击已保存入口的固定标签可改名。`data:` 演示页可临时固定，但没有可恢复的网址，
  因此不会弹出改名框。导航到普通网页后，可从标签菜单设置固定网址。
- `Ctrl+T` 打开命令栏。可搜索、编辑地址、管理空间和账号、选择标签操作。
  `Ctrl+L` 聚焦地址栏，`Ctrl+Tab` 切换标签，`Ctrl+S` 折叠侧栏。
- `Ctrl+F` 查找当前网页。匹配与跳转由 `verve-layout` 的 `find` 完成，状态和计数来自 `shell::find`。
- `Ctrl+=`、`Ctrl+-`、`Ctrl+0` 缩放网页。比例由 `zoom::Zooms` 按 Profile 和主机名保存。
  换算只在独立渲染进程的边界进行，页面按放大后的像素比重新排版和绘制，
  宿主始终使用窗口坐标。关闭 `renderer-process` 的构建不支持缩放。
- 单行输入共用 `shell::line::LineEditor`，包括选区、撤销、剪贴板和输入法组合。
  编辑键由 `verve_dom::TextKey` 按平台解释，网页文本框和窗口控件的行为因此一致。
  GPUI 用 `ui::line_input` 绘制，Rune 用 `rune_ui::line` 绘制。
- 网页里的复制和粘贴带上 HTML、图片和文件。页面先收到粘贴键，再向宿主要剪贴板的内容。
  `page_guest::TabSession` 只回应刚转交过粘贴键的标签，网页脚本不能自行读取。
  GPUI 由 `verve_webview::clipboard` 存取，Rune 由 `rune_ui::clipboard` 转换字段。
- 外观来自 `appearance`，由 `Appearance::is_dark` 结合系统外观得出。GPUI 用 `follow_appearance` 应用，
  Rune 在绘制前读取 `cx.system_dark()`，再由 `sync_appearance` 通知网页和原生窗口。
  Rune 的截图和脚本不读系统外观，默认浅色，加 `--dark` 时按深色系统处理。
- 网站语言来自 `web_language`。系统语言由 `verve_page::languages` 改写成网站认识的标签，
  `verve::set_default_languages` 让页面、Worker 和请求头保持一致。Electron 复用同一入口。
- `Ctrl+Shift+=` 新建分栏，也可以拖放侧栏标签。拖动分隔条可调整比例。
  按住 Shift 点击网页中的 HTTP(S) 链接，或用右键菜单打开 Peek。
  可以将其保留为标签或移入分屏，Escape 返回来源页。
- `Ctrl+,` 打开设置。常规、防护、扩展、存储和实验复用同一份设置项。
  `verve://flag` 可切换紧凑收藏、最近标签切换器及折叠时悬停展开侧栏。
- `Ctrl+Shift+B` 编辑当前站点的 Boost，包括调色、字体、CSS、元素擦除和单个元素的样式。
  点选和样式编辑复用 `boosts::editor`，面板的内容、文案和按钮由 `boosts::panel` 给出，窗口只负责绘制并转发输入。
  网页右键菜单的 **Edit Element Style** 直接选中鼠标下的元素，菜单项由 `shell::context_menu` 提供。
  JavaScript 使用共享的脚本信任确认。历史、快照、站点规则均跟随当前账号。
- 在有存储目录的窗口中，`Ctrl+H` 查询访问记录，`Ctrl+Shift+S` 保存页面，
  `Ctrl+Shift+H` 查看快照。快照按钮可复制路径、显示所在文件夹或重新打开页面。
- 传入 `--little` 试用独立小窗。`--external URL` 只接收单个 HTTP(S) 链接，
  可转交给使用相同数据根目录的主窗口。小窗支持保留页面，批量链接依次创建。
  启动参数由 `shell::launch` 解析，来源账号和空间的匹配规则在 `shell::little`。
- `Ctrl+Shift+Delete`（macOS 为 `⇧⌘⌫`）打开设置的 Storage 清除数据。清除和 **Keep site data**
  的开关由 `shell::browsing_data` 在后台线程执行，两个前端只负责确认和显示结果。
  站点数据由 `cookies::persistence` 加密写入，Windows 使用 DPAPI，macOS 的密钥由
  `verve_browser_components::keychain` 保管。测试使用固定密钥，不读写用户的钥匙串。
- `Ctrl+J` 打开下载列表，标题栏按钮显示进度。列表和文案来自 `shell::downloads`，
  传输和落盘由 `downloads` 负责，存储位置沿用工作区设置。
  macOS 的程序坞图标由 `verve_browser_components::dock` 绘制总进度，Electron 也用它。
  每个 Profile 的列表写入自己目录下的 `downloads.json`，由 `downloads::journal` 读写。
- 启用 `devtools` 后，普通窗口支持 F12 或 `Ctrl+Shift+I` 打开底部控制台，
  包括日志过滤、清空、命令历史、活动页表达式和 `:tabs`、`:mem`、`:clear`、`:help`。
  日志按窗口和当前账号隔离，切换账号清空面板输入和历史。
  Rune 不启动 GPUI 的远程控制服务。表达式沿用既有同步求值接口，超时为 5 秒。

两个前端都自绘 36 逻辑像素高的标题栏，使用相同的 `TitlebarStyle`、`AddressStyle`
和空间配色。展开侧栏时，导航和地址栏位于左上角，网页标题占用上方的可拖动区域。
折叠后导航和地址栏移回顶栏，窄窗优先保留拖动区。Rune 通过 `Titlebar`、
`window_drag` 和 `chrome_insets` 适配各平台。窗口控制按钮的尺寸、次序和交互由
Rune 跟随平台处理，Windows 保留原生最大化按钮命中，macOS 保留交通灯。

## 会话、渲染与差异

- 常规启动会恢复上次的工作区。标准程序沿用浏览器的数据目录，单独编译的
  `verve-browser-rune` 使用同级的 `Browser-Rune`。不要指定另一个浏览器正在使用的目录。
  工作区被锁定时会提示并降级到内存。
- `--demo`、`--in-memory` 和 Rune 工具参数默认使用内存。显式传入 `--data-dir DIR`
  可用独立目录复测持久化，不能和 `--in-memory` 同时使用。
- [RuneFonts](../crates/verve-browser/src/rune_ui/fonts.rs) 在专用线程调用系统排版引擎。
  网页字体按文档注册，绘制和异步快照复用对应字形，不把网页字体注册给工具栏或其他页面。
  混合字体列表优先匹配已注册的网页字体，再交系统回退。Linux 上按 CSS 和语言候选
  补齐缺字，需要系统安装相应字体。macOS 使用 [mac_text](../crates/verve-browser/src/mac_text.rs)
  直接调用 CoreText，按字体内容去重，选用列表中第一个已安装的字体，并绘制彩色 emoji。可变网页字体按 CSS 和字体本身的范围选择
  `wght` 字重，排版、度量和绘制使用相同坐标。每条规则最多缓存 64 个字重，
  超过上限时尝试后续候选。其他变化轴仍用默认值，网页字体和其他平台的系统字体暂缺彩色字形。

## 网页合成与视频

默认构建由网页子进程完成栅格化，宿主复用图块。Rune 的 CPU 窗口也能复用这些图块。
Windows 顶层网页还可把视频和 WebGL、WebGL2、WebGPU 画布交给宿主 GPU 合成。
启动时由宿主协商能力。CPU 窗口、无头检查和跨进程子帧继续使用网页图块。

两个窗口后端按 [paint_steps](../crates/verve-webview/src/plan/steps.rs) 遍历同一份视口计划。
相邻的不透明填充和边框可以合并，滤镜、蒙版和组透明度保留边界。
[简单变换和透明度](../crates/verve-webview/src/plan/gpu.rs)、
[离屏缓存键](../crates/verve-webview/src/effect_key.rs) 和视频增量同步均由公共层处理。

- Rune 根据窗口当前渲染器切换。[GPU 场景](../crates/verve-browser/src/rune_ui/pixels/scene.rs)
  使用原生矩形、渐变、阴影、图片和裁剪层。文字、SVG、超过短边一半的非对称圆角
  和复杂效果由共享软件画笔生成局部纹理，下一帧按内容复用。
  背景滤镜和混合需要较早的绘制结果，先合成到最后一个
  依赖背景的命令组，再继续绘制其余层。
- [视频直通](../crates/verve-browser/src/rune_ui/video.rs) 按节点复用 `NativeSurface`。
  解码线程发布新帧后，UI 按帧序号更新表面，普通换帧无需重排或重绘整页。
  两端都向解码器报告裁剪前的显示物理尺寸。历史截图按需冻结当前帧。
  后台标签释放表面前会把已取走的暂停帧归还媒体通道，解码器已更新或移除的帧优先。
- Windows 两端共用 [Media Foundation 帧服务器](../crates/verve-page/src/media/windows/engine.rs)
  和 [D3D11 纹理池](../crates/verve-page/src/media/windows/texture.rs)。
  普通源和 MSE 优先协商 NV12。`TransferVideoFrame` 的目标就是窗口采样的共享纹理。
  每个播放器最多保留四个槽。窗口等就绪栅栏后绘制，归还帧引用且 GPU 完成读取后才可覆盖。
  窗口仍占用全部槽时跳过新帧，媒体线程继续处理音频和控制命令。
- Windows 的 [D3D12 画布](../crates/verve-gpu/src/dxgi.rs) 在 GPU 上转换为共享 BGRA8 纹理，
  保留原始绘制目标供截图和回退使用。宿主通过 DXGI 共享句柄打开纹理与读写栅栏。
  每个画布最多使用四个共享槽。槽满、导入失败或页面效果需要源像素时，改为发布带像素的图块。
  被遮挡的半透明画布即使只绘制一次，也会在回退时重新发布。
- [Rune](../crates/verve-browser/src/rune_video_interop.rs) 在呈现用的 D3D12 设备上
  打开双平面资源，交给 `NativeSurface::push_decoded`。
  [GPUI 的 D3D11 补丁](../patches/gpui_renderer_d3d11/README.md)
  从同一 NV12 纹理创建 Y、UV 两个视图，在原图像批次中完成采样和色彩转换。
  优先按流标记选 BT.601 或 BT.709，缺少标记时按原视频高度判定。
  两条路径都复用页面的裁剪、透明度和绘制顺序。
- 这里的零拷贝范围从 MF 输出纹理到窗口采样。MF 或驱动内部仍可能缩放、转色或使用软件解码。
  NV12 不可用时尝试共享 BGRA。GPUI 可直接采样 BGRA，Rune 的 `push_shared`
  兼容路径会做一次 GPU 内复制。跨适配器导入失败或设备不支持共享时改用软件帧。
  需要源像素的截图及离屏效果按需回读，同一帧只读一次。读取整窗合成结果不要求读取视频源。
- `--cpu` 使用软件合成。设备降级、纹理超预算和复杂效果可触发软件绘制。
  [PagePixels](../crates/verve-browser/src/rune_ui/pixels.rs) 使用逻辑坐标布局和命中，
  按设备比例绘制。每帧页面纹理预算 64 MiB，单边上限 8192 像素，视频表面单独管理。
  设备缩放导致超限时会降低采样率，逻辑视口本身超限时显示提示。

有 GPU 适配器时可单独运行以下整窗对照。Windows 视频用例还需要 Media Foundation
和带 libx264 的 ffmpeg，在临时目录生成无声测试片，检验换帧、色序、圆角和前景遮挡。

```powershell
cargo test --locked -p verve-browser --no-default-features --features rune,web,devtools,renderer-process --test rune composition:: -- --ignored --test-threads=1
cargo test --locked -p verve-browser --test gpu_video -- --ignored --test-threads=1
cargo test --locked -p verve-gpu --lib dxgi:: -- --ignored --test-threads=1
```

第一条命令核对独立渲染时的整窗像素、跨进程导入和释放。去掉 `,renderer-process`
可单测进程内视频。第二条命令测试 GPUI 离屏管线，第三条测试 D3D12 画布导出与 D3D11 读取。
设置 `VERVE_VIDEO_TRACE=1` 可跟踪共享纹理写入、两端绘制和释放信号。
独立渲染时可分别用 `VERVE_DIRECT_VIDEO_SURFACE=0` 和 `VERVE_DIRECT_GPU_SURFACE=0`
关闭视频和画布直通。
普通 NV12 播放应出现 `nv12` 或 `draw shared`，不应出现 `readback`、`software`
或 `shared-copy`。单独的快照和降级用例会主动触发这些路径。

## 离线复现与截图

```powershell
scripts/test.ps1 browser window
# Bash 等价命令
bash scripts/test.sh browser window

cargo browser-window --dark --cpu --snap target/home.png
cargo browser-window --demo --cpu --scale 1 --script crates/verve-browser/tests/fixtures/rune-input.json --snap target/rune-input.png --at 1.5
```

去掉 `--cpu` 可测试窗口 GPU 合成，加 `--dark` 可测试深色外观。
默认截图使用 1200 × 800 逻辑像素，包含标题栏、侧栏和网页。
单独使用 `--snap` 时，程序自动等待所有可见页面，加载等待上限为 30 秒。
HTTP(S) 启动页在加载完成后默认再等 350 毫秒，本地演示不增加等待。
可以在自动截图时传入 `--settle-ms 0` 截取首个就绪画面，或为载入后仍需执行
脚本和动画的页面增加等待时间。此延迟按页面线程的实际时间计算，并计入总等待预算。
可传入 `--tree target/window.json` 记录控件位置。用 `--scale 1` 固定为一倍设备像素。
传入 `--script` 时由脚本自行等待控件键或标题，无需 `--settle-ms`。
`--at` 是 Rune 的虚拟时间，单独固定它不能保证页面线程完成。

GPUI 窗口用离屏渲染器出图，锁屏或远程登录时也能运行。它依次打开 Boosts 各分区、查找栏、
命令栏、下载列表、主题菜单和设置页，把图片写入指定目录。默认测试会跳过它。

```bash
mkdir -p target/pictures
VERVE_PICTURES="$PWD/target/pictures" cargo test -p verve-browser --lib pictures -- --ignored
```

- `rune-wait.json` 等待页面加载和绘制，可用 `--at 0.3`。
- `rune-input.json` 点击收藏并输入文字，网页脚本把标题更新为 `Saved | Rune`。
- `rune-tabs.json` 验证地址提交、历史、切换和关闭标签。
- `rune-favorite.json` 将起始页加入收藏，离开该页后双击收藏回到原始网址。
- `rune-temporary-pin.json` 验证临时固定项保留操作菜单，双击不会误弹改名框。
- `rune-scroll.json` 检查网页收到滚轮且发生滚动。
- `rune-popups.json` 使用集成测试里的专用表单，验证下拉框跳过禁用选项和右键菜单。
- `rune-titlebar.json` 在 480 × 600 窄窗折叠侧栏后操作网页。
- `rune-split.json` 在右栏打开设置，然后直接点击左侧网页并核对标题。
- `rune-drag.json` 从侧栏拖出分屏，右移分隔线，再用独立测试目录重启核对两栏宽度。
- `rune-drop-page.json` 直接拖到网页右半区，`rune-drop-pane.json` 再拖到右栏的左半区。
  检查非目标栏宽度、整高视口、侧栏成员顺序、焦点和重启状态。
  `rune-drop-preview.json` 在 1.5 秒截取指针刚越过中线的帧，检查高亮框完整落在右半区。
- `rune-sidebar-group.json` 在五个测试网站里重排同一行的三个窗格，再调整网页分隔线。
  `rune-split-detach.json` 退出分屏后检查原有层级，`rune-sidebar-narrow.json` 在四层文件夹中检查四个窄栏图标的点击范围。
- `rune-nested-folder.json` 新建两层文件夹，把标签拖入子文件夹，重启检查归属。
- `rune-theme-opening.json` 在面板刚打开且滑块正在调整时检查网页字形是否透出。
  `rune-theme-apply.json` 检查确认后保留的主题、强度和颗粒。上述侧栏脚本使用 `tests/rune/sidebar.rs` 构造的初始工作区。
- `rune-workspace.json` 新建空间、文件夹和账号，测试用临时目录进行二次启动。
- `rune-experiments.json` 开启三项实验并在折叠后悬停，检查浮动侧栏。
- `rune-little.json` 验证小窗保留后把地址送回主窗口。
- `rune-console.json` 检查控制台输入和页面标题变化，需启用 `devtools`。
- `rune-pin.json` 验证双击固定标签后可用中文改名，页面原有标题保持不变。
- `rune-archive.json` 从临时工作区恢复过期的后台标签，验证新会话和选中状态。

固定标签、归档以及 `rune-peek.json`、`rune-boost.json`、`rune-snapshot.json` 由
  [本机测试页](../crates/verve-browser/tests/rune/site.rs) 提供 HTTP 来源。
  只访问 `127.0.0.1` 临时端口，无需互联网。受限环境需允许本机回环通信。

这些用例使用 Rune 离屏事件循环，保持桌面焦点不变。若需要观察平台窗口，
可配合 `--native --trace FILE --frames N --window-script FILE` 限帧录制。
原生回放按照实际时间派发输入，跳过等待键，离屏脚本的时序不能直接照搬。

脚本中模拟 Shift 点击时，先发 `{"hold":"shift"}`，再发点击和 `{"hold":""}`。
等待异步动作时优先使用 `wait_s` 配合 `page-title:…`、`page-ready` 或具体控件键。
页面输入节点跟随稳定的标签 ID。截图就绪标记独立存在，切换分栏时不会打断指针捕获。
