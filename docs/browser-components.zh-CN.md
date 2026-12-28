# 自定义 Verve 浏览器与 Electron 窗口

Verve 浏览器的 GPUI 和 Rune 主窗口共用一套布局规则。第一次打开时仍显示左侧纵向标签。
Verve Electron 可以按窗口加载同一组原生控件，默认窗口保持原来的页面布局。

## 先试一遍

在仓库根目录启动[离线色彩志](../examples/showcase/electron/06-browser-components/README.md)。

```sh
cargo run --locked -p verve-gpui --features browser-components --bin electron -- examples/showcase/electron/06-browser-components
```

1. 点击顶部的“白沙湾”，再点击右栏的“北岬”。顶部显示全部已打开的标签，右侧 **Today** 只显示普通标签。两处的选中状态保持同步。
2. 右击地址栏，选择 **Move to right sidebar**。右击导航中的按钮，取消勾选 **Home button**。同组其余按钮仍然可用。
3. 按 **Ctrl+Shift+U** 打开 **Customize layout**。macOS 使用 **⌘⇧U**。也可以点击布局图标，或从组件右键菜单进入。
4. 在左栏、顶部、右栏与隐藏区之间拖动卡片。拖到另一张卡片上半部可插到它之前，下半部可插到它之后。拖动左右分区的标题到对侧，或点击 **Swap sides**，可连同宽度和折叠状态对调两栏。
5. **Done** 或回车提交。**Esc** 先关闭当前菜单，再按一次丢弃草稿。编辑器外的右键操作和拖动侧栏内沿调宽即时生效。
6. 想回到浏览器的初始布局可用 **Restore defaults**。色彩志页面的“还原布局”会恢复示例自己的双侧栏和顶部标签。

编辑器也可只用键盘。Tab 和 Shift+Tab 选卡片，左右方向键换区域，上下方向键调顺序，空格切换显隐。全部隐藏后仍可用布局快捷键找回。若主进程已经卸载整个组件层，需要先重新启用。

## 可移动的面板

| 组件 ID | 作用 | 可单独隐藏的按钮 ID |
| --- | --- | --- |
| `navigation` | 页面导航 | `back`、`forward`、`reload`、`home` |
| `address` | 地址输入 | |
| `favorites` | 收藏 | |
| `pinned` | 固定标签和浏览器目录 | |
| `tabs` | Today，普通标签 | |
| `spaces` | 空间切换 | `library`、`create` |
| `tools` | 快照、Boost、分屏、隐私防护 | `saveSnapshot`、`editBoost`、`splitView`、`privacyShield` |
| `tabBar` | 横向标签，包含收藏、固定和普通标签 | |

- 单个按钮的选择跟随所属面板。隐藏最后一个工具按钮后，整组让出空间。可以从 **Hidden** 拉回工具组，或在同组菜单中恢复某个按钮。
- 侧栏折叠、面板隐藏和按钮隐藏分别保存。空栏不占宽度。屏幕变窄时先临时收起右栏，加宽后按原配置恢复。每侧默认宽 244，范围为 196 到 360 个逻辑像素。
- 浏览器自动保存到当前工作区。离线演示和没有数据目录的窗口只保留本次状态。横向栏操作当前空间的真实标签，原有的标签右键、拖入分屏、网页菜单仍独立工作。隐藏地址栏后，可在浏览器用 Ctrl+L 临时输入。
- 自定义范围为主窗口的常驻面板。网页、系统窗口按钮、权限提示和临时弹层各自管理输入。浏览器全屏和 Little 窗口使用专用界面。

## 在主进程接入

`browser-components` 是 **Verve Electron 的可选扩展**。由 `verve-gpui` 开启特性并传给 `verve-electron`。
未启用时不安装这些方法。兼容普通 Electron 的应用可用 `typeof win.getBrowserComponents === 'function'` 检测。

```js
const { app, BrowserWindow } = require('electron')

app.whenReady().then(async () => {
  const win = new BrowserWindow({
    width: 1220,
    height: 780,
    browserComponents: {
      left: ['navigation', 'address', 'favorites', 'pinned', 'spaces'],
      right: ['tools', 'tabs'],
      top: ['tabBar'],
      hiddenControls: ['home', 'editBoost'],
      leftWidth: 220,
      rightWidth: 208
    },
    webPreferences: { sandbox: true, contextIsolation: true, nodeIntegration: false }
  })

  await win.loadFile('index.html')
  if (typeof win.getBrowserComponents !== 'function') return
  win.setBrowserControlVisible('home', true)
  win.setBrowserComponentVisible('tabBar', true)
  win.on('browser-components-changed', (_event, layout) => {
    console.log('用户已提交布局', layout)
  })
})
```

`browserComponents` 可省略或设为 `false`。设为 `true` 时采用浏览器默认布局。传对象时，只要给出 `left`、`top`、`right` 中的任意一项，就只显示列出的组件，并按数组顺序装配。未列出的组件会在默认区域保留隐藏位置。只想要顶部标签栏可传 `{ top: ['tabBar'] }`。

`hidden` 是额外隐藏的面板，`hiddenControls` 是独立隐藏的按钮。`leftOpen`、`rightOpen` 控制侧栏开合。每项只能在一个区域出现。面板与按钮 ID 区分大小写，不接受未知或重复 ID。

| 窗口方法 | 行为 |
| --- | --- |
| `getBrowserComponents()` | 返回规范化的布局副本。未挂载时返回 `false` |
| `setBrowserComponents(layout)` | 整体替换。可传布局对象、`true` 或 `false`。卸载后网页重新占用客户区 |
| `setBrowserComponentVisible(id, on)` | 显示或隐藏一组，重新显示时展开所在栏 |
| `setBrowserControlVisible(id, on)` | 独立切换按钮，保留父面板的显隐选择 |
| `setBrowserCustomizing(on)` | 进入编辑或取消当前草稿。由用户按完成提交 |
| `setBrowserTabs(tabs, activeId)` | 用稳定字符串 ID 替换应用标签列表，省略活动 ID 时选择首项 |

只有已挂载的窗口才能设置面板、按钮、编辑器和应用标签。主进程替换配置会结束正在进行的布局编辑。
重复设置同一个显隐值不会清空用户的编辑草稿。若面板原来在已收起的侧栏中，主动显示它会展开侧栏。
如需跨重启保存，在 `browser-components-changed` 中存储布局，下次创建窗口时再传入。脚本设置布局不会回发同名事件。

### 用同一个窗口演示不同布局

把以下函数分别绑定到应用菜单，即可在同一个窗口切换布局。先保存用户正在使用的布局，演示结束后可恢复。切换期间保留原有的 `WebContents` 和页面历史。

```js
const previous = win.getBrowserComponents()
const showTabs = () => win.setBrowserComponents({ top: ['tabBar'] })
function editBothSides() {
  win.setBrowserComponents({
    left: ['navigation', 'address', 'favorites', 'spaces'],
    top: ['tabBar'],
    right: ['tools', 'pinned', 'tabs']
  })
  win.setBrowserCustomizing(true)
}
const restore = () => win.setBrowserComponents(previous)
```

要临时让网页占满窗口，调用 `win.setBrowserComponents(false)`。卸载会清空宿主侧的应用标签列表。
重新挂载后再次调用 `setBrowserTabs`，即可恢复主进程持有的应用标签。

## 连接应用标签与命令

一个窗口继续使用它原来的 `WebContents`。组件不会另开浏览器配置目录，也不会自动为每个应用标签分配页面。主进程决定如何装载内容、切换和持久化。新建或关闭应用标签后，再调用 `setBrowserTabs` 同步列表。

```js
win.setBrowserTabs([
  { id: 'cover', title: '封面', favorite: true },
  { id: 'notes', title: '笔记', pinned: true },
  { id: 'draft', title: '草稿', url: 'app://draft' }
], 'draft')
```

标签的 `id` 必须非空且唯一。`favorite` 优先于 `pinned`。没有提供列表或传空数组时，Today 与横向栏展示当前页面。默认的后退、前进和刷新使用该窗口的导航历史。

通过 `win.on('browser-component-action', (_event, action) => { … })` 接收其余意图。

- `type: 'navigate'` 带 `url`，内容是用户输入。应用应按自己的策略验证后再加载。色彩志只识别目录内的作品名和内部地址。
- `type: 'select-tab'` 或 `'close-tab'` 带 `id`，`'new-tab'` 请求创建标签。
- `type: 'command'` 带 `command`。值为 `home`、`library`、`spaces`、`create`、`save-snapshot`、`edit-boost`、`split-view` 或 `privacy-shield`。未提供应用标签时关闭当前页发出 `close`。

应用自行实现这些命令。避免把任意 URL、文件路径或整个窗口对象交给网页。示例中的 [main.js](../examples/showcase/electron/06-browser-components/main.js) 和 [preload.js](../examples/showcase/electron/06-browser-components/preload.js) 展示了逐项授权的做法。

## 验证

在仓库根目录用 `scripts/test.ps1 browser components` 或 `bash scripts/test.sh browser components` 运行组件专项。它覆盖无界面布局模型、两个浏览器宿主，以及 Electron 开启与关闭特性的行为。

也可以分别运行以下命令。Windows 可在可执行文件名后加 `.exe`。

```sh
cargo test --locked -p verve-browser-components
cargo test --locked -p verve-browser --lib components
cargo test --locked -p verve-browser --no-default-features --features rune,devtools --test rune components::
cargo test --locked -p verve-electron --features browser-components --test app browser_components
cargo test --locked -p verve-gpui --features browser-components --lib components
cargo run --locked -p verve-gpui --features browser-components --bin electron -- --headless examples/showcase/electron/06-browser-components --check
```

Windows 真窗测试会创建临时窗口。另有 GPUI 离屏渲染测试可复用画册页面和预置首帧数据，在 `target` 下输出普通与编辑状态的整窗 PNG。

```sh
cargo test --locked -p verve-gpui --features browser-components --test window browser_components -- --ignored --test-threads=1
cargo test --locked -p verve-gpui --features browser-components --lib browser_components_window_snapshots -- --ignored --test-threads=1
```

## 准备 Windows 离线演示

在 Windows x64 仓库根目录执行以下命令。用一个新的输出目录，使打包的示例与日常开发用的 Electron 宿主分开。目录内的 `resources/app.asar` 会在双击时自动加载。

```powershell
cargo build --locked --release -p verve-gpui --bin electron --features browser-components
if ($LASTEXITCODE -ne 0) { throw '构建失败' }
$demo = New-Item -ItemType Directory -Path target/coast-demo -ErrorAction Stop
Copy-Item -LiteralPath target/release/electron.exe -Destination "$demo/VerveCoast.exe"
Copy-Item -LiteralPath LICENSE-MIT, LICENSE-APACHE -Destination $demo
Copy-Item -LiteralPath crates/verve-electron-npm/electron/LICENSE -Destination $demo
node --input-type=module -e "import { packFolder } from './crates/verve-electron-npm/scripts/asar-pack.mjs'; packFolder('examples/showcase/electron/06-browser-components', 'target/coast-demo/resources/app.asar')"
if ($LASTEXITCODE -ne 0) { throw '打包失败' }
& "$demo/VerveCoast.exe" --headless --check | Out-Host
```

成功时会输出 `Verve coast OK, browser components: true`。保留整个目录及其相对路径即可离线试用。源码构建不会为演示程序签名。

常规构建需要 x64 版 Visual C++ 运行库。需要静态链接时，在构建之前创建 `target/coast-static.toml`，内容如下。

```toml
[target.x86_64-pc-windows-msvc]
rustflags = ["-C", "target-feature=+crt-static"]
```

用下面的命令替换上面的构建命令，复制时取 `target/x86_64-pc-windows-msvc/release/electron.exe`。配置只对这次构建生效。

```powershell
cargo build --locked --release -p verve-gpui --bin electron --features browser-components --target x86_64-pc-windows-msvc --config target/coast-static.toml
```

## 录制浏览器布局演示

[Rune 操作脚本](../examples/showcase/browser/layout-tour.json) 从内置的 Verve Garden 页面开始。它会打开设置作为第二个标签，右键进入自定义模式，拖出双侧栏和顶部标签栏，再切换标签、对调两栏并隐藏主页按钮。它使用控件键定位，无需联网或访问个人工作区。

在能运行 `ffmpeg` 的终端中，从仓库根目录执行以下命令。录制对象是 Rune 浏览器主窗口。上面的 Electron 色彩志可以独立打开。

```sh
cargo run --locked -p verve-browser --no-default-features --features rune,devtools,rune/keys-overlay --bin verve-browser-rune -- --demo --cpu --scale 1.33333333 --size 1440x810 --script examples/showcase/browser/layout-tour.json --start mark:opening --fps 30 --frames 690 --crf 15 --pointer --keys bottom-left --keys-theme light --video target/verve-layout-tour.mp4
```

输出为 23 秒、1920 × 1080、30 帧/秒的无声视频。可在播放器或剪辑软件中导入配套的 [Windows 简体中文字幕](../examples/showcase/browser/layout-tour.zh-CN.srt)。
