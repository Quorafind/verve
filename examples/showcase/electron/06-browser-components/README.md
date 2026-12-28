# Verve 色彩志

用一个 Electron 窗口翻阅同一座灯塔的六种配色。页面中的海岸插画由本地 SVG 绘制，导航、左右面板和顶部标签栏由 Verve 原生控件绘制。无需联网、安装 npm 包或准备素材。

## 启动

在 Verve 仓库根目录执行以下命令。

```sh
cargo run --locked -p verve-gpui --bin electron --features browser-components -- examples/showcase/electron/06-browser-components
```

已有启用该特性的可执行文件时，直接运行 `electron examples/showcase/electron/06-browser-components`。普通 Electron 和未启用特性的 Verve Electron 会在画册内显示提示，仍可点击“下一幅”翻页。

## 现场演示

1. 启动时打开四个标签，顶部显示全部，右侧 **Today** 显示普通标签。点顶部的“白沙湾”，再点右侧的“北岬”。按加号打开下一幅尚未打开的作品。关闭当前标签后，点击后退可重新打开刚才的作品。
2. 点击页面上的“隐藏横向标签”，横向标签栏会收回，侧栏继续工作。点击“显示横向标签”恢复它。
3. 右键点击原生面板，选择 **Customize layout…**，或点页面里的“自定义布局”。把 **Favorites** 拖到右侧，把 **Today** 拖到左侧。拖动一侧栏的标题到对侧可以对调两栏。点 **Done** 应用，或按 Esc 取消未提交的调整。页面里的“还原布局”恢复双侧栏演示配置。
4. 点画笔切换配色，点分屏按钮打开对照。两幅图在宽屏左右并排，在窄屏上下排列。再点画笔会交换顺序，色板始终跟随第一幅。点相机收藏当前配色和对照状态，切换到其他标签再返回即可查看。
5. 地址栏可输入作品名或 `verve://coast/cape`。输入外部网址会得到画册内提示，应用不会请求该地址。

## 接入方式

- [main.js](main.js) 通过 `new BrowserWindow({ browserComponents: layout })` 为本窗口启用组件。`setBrowserComponentVisible` 控制单个组件，`setBrowserComponents` 恢复演示布局，`setBrowserCustomizing` 打开编辑器。
- 右键点击导航按钮可单独隐藏它。主进程也可用 `win.setBrowserControlVisible('home', false)` 隐藏主页按钮，用 `true` 恢复。当前隐藏的按钮保存在 `win.getBrowserComponents().hiddenControls` 中。
- `setBrowserTabs` 提供应用标签与活动 ID。`browser-component-action` 把选择、关闭、新增、地址和工具操作交给主进程。窗口用同一个 `WebContents` 和一份导航历史。通过 `protocol.handle` 将六个作品地址及两个静态资源映射到本地文件，地址栏显示 `verve://coast/mist` 这样的实际地址。布局与收藏仅保留在本次会话中。
- [preload.js](preload.js) 只公开四个操作和一个状态监听器。页面启用沙箱与上下文隔离，关闭 Node 集成。主进程拒绝页面发起的导航和弹窗，只从内置目录选定作品。
- [check.js](check.js) 通过真实主进程、页面和 IPC 验证显隐、恢复、导航、外部地址拦截、对照配色交换和收藏还原。标签和工具操作由测试注入应用事件，原生鼠标操作可按上面的步骤复核。

从仓库根目录运行无头检查。Windows 上可给可执行文件名加 `.exe`。

```sh
target/debug/electron --headless examples/showcase/electron/06-browser-components --check
```

测试未启用特性的程序时使用 `--check-disabled`。两项检查均会在 20 秒内自行结束，成功时打印 `Verve coast OK` 并返回 0。

打包器会生成 `electron-asar/06-browser-components.asar`。示例运行器用 `SHOWCASE_AUTO_EXIT=1` 触发快速检查，并用 `SHOWCASE_RESULT_FILE` 指定临时报告路径。启用组件时检查独立按钮和标签栏的显隐，其他版本检查降级提示与本地翻页。报告中的 `browserComponents` 表示实际启用状态。
