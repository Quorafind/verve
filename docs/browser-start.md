# Verve Browser

[English](#english) · [简体中文](#简体中文) · [README](../README.md) · [中文首页](../README.zh-CN.md)

## English

Choose the x64 or arm64 package for your computer from [Browser releases](https://github.com/Quorafind/verve/releases?q=browser-v).
Check the download against `SHASUMS256.txt`. Starting with 0.2.4, all standard browser packages use Rune.

| Platform | Launch |
|---|---|
| Windows | Run the online or offline installer, or extract the ZIP and open `verve-browser.exe`. |
| macOS | Extract the archive and open `Verve Browser.app`. Versions through 0.2.2 used `./verve-browser`. |
| Linux | Extract the archive, then run `./verve-browser` in the extracted directory. |

Use `--in-memory` to keep a test session separate from your usual profile. With `verve-browser` on PATH, try these commands.

```sh
verve-browser --in-memory https://verve.rs
verve-browser --check verve://start --web-fonts --screenshot start.png
```

### Reports

Press **F12** (**⌥⌘I** on macOS) and choose **Performance** or **Perf**. **Refresh** updates the snapshot
without reloading the page. **Copy report** copies the displayed snapshot. It includes loading milestones,
input and frame delays, completed stages of at least 50 ms and available renderer exit details.

If the tab stalls or shows **This tab stopped unexpectedly**, press **Ctrl+Shift+P** (**⇧⌘P** on macOS)
before reloading. You can also choose **Library → Copy Feedback Report** or search for `>feedback`.
The report stays on your clipboard. It omits URLs, titles, typed text and console output.
Review the contents before sharing. [How to read a feedback report](browser-feedback.md)

To save two new visits in a fresh session, use a new output file. This command cannot recover a previous tab.

```sh
verve-browser --check https://example.org/ --web-fonts --feedback --repeat-once > feedback.txt
```

### Extensions

Pass a folder, ZIP or CRX file for each compatible Chrome Manifest V2 or V3 extension.
For example, from the extracted folder in Windows PowerShell, replace the example name with your own file.

```powershell
.\verve-browser.exe --load-extension ".\my-extension.zip"
```

[Extension support](browser-extensions.md) varies by API. Tests cover [Dark Reader themes](https://github.com/Quorafind/verve/blob/main/crates/verve-extensions/tests/darkreader_compat.rs),
[uBlock Origin Lite filtering and uBlock Origin startup](https://github.com/Quorafind/verve/blob/main/crates/verve-extensions/tests/ublock_compat.rs).

## 简体中文

从[浏览器发布页](https://github.com/Quorafind/verve/releases?q=browser-v)选择与设备匹配的 x64 或 arm64 包，用 `SHASUMS256.txt` 核对下载文件。
0.2.4 起，标准版已默认使用 Rune。

| 系统 | 启动方式 |
|---|---|
| Windows | 运行在线或离线安装器，也可解压 ZIP 后双击 `verve-browser.exe`。 |
| macOS | 解压后打开 `Verve Browser.app`。0.2.2 及更早版本在解压目录运行 `./verve-browser`。 |
| Linux | 解压后在对应目录运行 `./verve-browser`。 |

使用 `--in-memory` 可在临时会话中试用。将 `verve-browser` 加入 PATH 后，可直接打开网址或离线截取起始页。

```sh
verve-browser --in-memory https://verve.rs
verve-browser --check verve://start --web-fonts --screenshot start.png
```

### 卡顿和崩溃

按 **F12**（macOS 可用 **⌥⌘I**）选择 **Performance**，窄面板显示 **Perf**。
点 **Refresh** 更新快照，点 **Copy report** 复制当前快照。
若标签页已无响应或出现 **This tab stopped unexpectedly**，请在重新加载前先按 **Ctrl+Shift+P**，Mac 按 **⇧⌘P**。
也可选择 **Library → Copy Feedback Report**，或在命令栏搜索 `>feedback`。
报告仅复制到本地，分享前请先检查。详见[快速反馈与报告解读](browser-feedback.md)。

### 加载扩展

用 `--load-extension` 加载兼容的 Chrome Manifest V2 或 V3 扩展，支持解压目录、ZIP 和 CRX 文件。
在解压目录打开 PowerShell，把下面的文件名替换为你的扩展。

```powershell
.\verve-browser.exe --load-extension ".\my-extension.zip"
```

已验证的场景包括 Dark Reader 动态主题、uBlock Origin Lite 规则过滤和 uBlock Origin 后台启动。
各插件的兼容程度不同，详见[扩展兼容范围](https://github.com/Quorafind/verve/blob/main/docs/browser-extensions.md)。

## Earlier Mac downloads · 旧版 Mac 下载

The Mac archives for [Browser 0.2.3](https://github.com/Quorafind/verve/releases/tag/browser-v0.2.3) and
[Electron 39.2.0-verve.8](https://github.com/Quorafind/verve/releases/tag/electron-v39.2.0-verve.8)
were updated with Developer ID signing and Apple notarization. If you downloaded them earlier,
download the matching `darwin` archive again and verify the updated checksums. Files ending in `.bak` are earlier backups.

Browser 0.2.3 和 Electron 39.2.0-verve.8 的 macOS 包已补充 Developer ID 签名和 Apple 公证。
如曾下载旧包，请重新下载相应架构的 `darwin` 压缩包，并核对新版校验清单。`.bak` 结尾的是更新前的备份。
