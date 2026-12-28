# Verve 常见使用场景自测包指南

[English](README.md)

本套件提供 **Verve 浏览器**、**Verve Electron** 与 **Verve CLI** 的交互示例和自动化检查。

所有场景均**零外部 npm 依赖**，下载后几秒内即可跑通。

---

## 一、Verve 浏览器（`browser/`）

每个示例都是一份完整的 HTML，无需访问外网。以下命令在源码的 `examples/showcase/` 或自测包解压目录中执行。

- [蕨谷步道](browser/01-trail-guide/index.html) · 选择湖畔或山脊路线，再逐站浏览虚构的徒步地图。SVG 路径、站点标记、步行时间和沿途笔记会同步更新。
- [像素织机](browser/02-pixel-loom/index.html) · 选择线色后点按 Canvas 方格，切换镜像模式、撤销成对的针脚或恢复原图。聚焦画布后也可以用方向键移动、空格键落针。

浏览器沙箱限制直接访问 `file://`。手动体验时，只需在本机回环地址提供示例目录。

```sh
python -m http.server 8765 --bind 127.0.0.1 --directory browser
# 在另一个终端打开示例，需将 verve-browser 加入 PATH
verve-browser http://127.0.0.1:8765/01-trail-guide/
verve-browser http://127.0.0.1:8765/02-pixel-loom/
```

自动检查无需启动服务。脚本将两份文档作为 data URL 传给 `verve-browser --check`，验证切换路线与站点后的地图状态，以及落针和撤销后的像素值。

```sh
node browser/run-all.mjs verve-browser
```

如果浏览器不在 PATH 中，可以将 `verve-browser` 替换为可执行文件的路径。下文的 Electron 和 CLI 命令使用打包后的目录名。

---

## 二、Electron 替代常见场景（`electron-asar/`）

直接使用 Verve 的 `electron` 可执行文件运行任意 `.asar`，或直接将 `.asar` 拖放到 `electron.exe`（或其欢迎窗口）上即可启动：

```sh
./electron electron-asar/01-quick-start.asar
./electron electron-asar/02-spa-dashboard.asar
./electron electron-asar/03-list2000-scroll.asar
./electron electron-asar/04-cjk-markdown-files.asar
./electron electron-asar/06-browser-components.asar
```

| 场景包 | 验证内容 |
|---|---|
| `01-quick-start.asar` | `BrowserWindow`、`contextIsolation` + `preload` + `contextBridge`、版本信息展示，以及 500 次 `ipcRenderer.invoke` 延迟实时测速 |
| `02-spa-dashboard.asar` | 现代 SPA 工作台：CSS 自定义属性深浅主题切换、实时搜索过滤、批量新增 100 条 DOM 增量更新与耗时统计 |
| `03-list2000-scroll.asar` | 2,000 行大列表布局与 60 fps 平滑滚轮滚动，带实时 FPS 与 `scrollHeight` 监测 |
| `04-cjk-markdown-files.asar` | 中/日/韩/Emoji 混排、内联 SVG 图标、Markdown 实时预览、原生文件保存/打开对话框及后台非阻塞 `fs.promises` 读写 |
| `06-browser-components.asar` | Verve 色彩志。启用 `browser-components` 后可拖动左右面板、切换顶部标签、隐藏单个按钮。普通 Electron 和未启用特性的版本可离线翻阅画册。 |
| `replace-installed-app/` | 零风险 PowerShell 助手脚本：在独立沙盒**副本**中替换任意已安装 Electron 应用（如 Obsidian）的可执行文件，绝不触碰原安装目录与个人数据 |

### 一键自动回归与耗时对比

```sh
node electron-asar/run-all.mjs ./path/to/electron.exe
```

将参数换成本机官方 Electron 的 `electron.exe`，即可同口径对比两端启动耗时。

---

## 三、Node.js 替代常见场景（`node-scenarios/`）

使用 `verve` 一键运行全套场景，或单独运行任意场景：

```sh
# 一键运行全部 Node.js 替代自测场景
verve run -A node-scenarios/run-all.mjs ./path/to/verve

# 或逐个运行：
verve run --allow-net node-scenarios/01-http-api-server/server.mjs
verve run --allow-read=node-scenarios/02-typescript-esm-cjs node-scenarios/02-typescript-esm-cjs/main.ts
verve run --allow-read --allow-write node-scenarios/03-stream-crypto-zlib/pipeline.mjs
verve run node-scenarios/04-sandbox-permissions/sandbox-demo.mjs
verve run --allow-read=node-scenarios/04-sandbox-permissions node-scenarios/04-sandbox-permissions/sandbox-demo.mjs --expect-granted

# 一键与本机 Node.js 对比冷启动、原生计算与内存占用
verve run -A node-scenarios/05-bench-vs-node/compare.mjs --verve ./path/to/verve --node node
```

| 场景 | 验证内容 |
|---|---|
| `01-http-api-server` | 原生 `node:http` REST API 服务（`/health`、`/echo`、流式 `/stream`）+ 内置 `fetch` 客户端自测（加 `--serve` 可常驻监听） |
| `02-typescript-esm-cjs` | 零配置原生执行 `.ts`（基于 `oxc` 类型擦除 + `enum`/参数属性转译）+ ESM `.mts` 与 CJS `.cts` 互操作 |
| `03-stream-crypto-zlib` | `node:stream/promises` 管道（`fs` + `zlib` gzip/brotli 压缩解压）+ `node:crypto` SHA-256 与 AES-256-GCM 认证加解密 |
| `04-sandbox-permissions` | 默认零信任权限沙盒（无授权抛 `ERR_ACCESS_DENIED`）与 `--allow-read` 精确授权演示 |
| `05-bench-vs-node` | 一键同口径对比 `verve` 与本机 `node` 的冷启动时间、JSON/正则/Map、原生 Crypto+Gzip 与 RSS 内存 |

---

## 从源码重新打包自测包

在仓库根目录执行：

```sh
node examples/showcase/build-packs.mjs --out dist-showcase
# 或直接用 Verve 自身打包：
verve run -A examples/showcase/build-packs.mjs --out dist-showcase
```
